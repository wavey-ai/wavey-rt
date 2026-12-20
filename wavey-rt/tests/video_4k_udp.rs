//! Real local UDP + real `ffmpeg` 4K MPEG-TS integration tests with an
//! in-process UDP network impairment proxy (real sockets, RTT, jitter, loss, GE bursts).
//!
//! Run with:
//! `WAVEY_4K24_TS=/path/to/clip_4k24_150m.ts WAVEY_4K24_IDX=/path/to/clip_4k24_150m.ts.idx cargo test --release -p wavey-rt --test video_4k_udp -- --ignored --nocapture`

use mio::{Events, Poll, Token};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrd};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use wavey_rt::client::{ClientConfig, Listener, Sender};
use wavey_rt::mesh::{FrameReassembler, MediaLane, MeshRelay};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, SessionConfig};
use wavey_rt_mio::{poll_deadline, Engine};

struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)
    }
    fn next_normal(&mut self) -> f64 {
        let u1 = self.next_f64().max(1e-12);
        let u2 = self.next_f64();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}

struct Loss {
    rng: Rng,
    bad: bool,
    p_gb: f64,
    p_bg: f64,
}
impl Loss {
    fn new(seed: u64, pct: f64, burst: f64) -> Self {
        let p = pct / 100.0;
        if p <= 0.0 {
            return Self {
                rng: Rng(seed),
                bad: false,
                p_gb: 0.0,
                p_bg: 1.0,
            };
        }
        let p_bg = 1.0 / burst.max(1.0);
        let p_gb = (p * p_bg) / (1.0 - p).max(1e-6);
        Self {
            rng: Rng(seed),
            bad: false,
            p_gb,
            p_bg,
        }
    }
    fn drop(&mut self) -> bool {
        if self.p_gb == 0.0 {
            return false;
        }
        if self.p_bg >= 0.999 {
            return self.rng.next_f64() < self.p_gb / (1.0 + self.p_gb);
        }
        if self.bad {
            if self.rng.next_f64() < self.p_bg {
                self.bad = false;
            }
        } else if self.rng.next_f64() < self.p_gb {
            self.bad = true;
        }
        self.bad
    }
}

struct DelayedPkt {
    due: Instant,
    seq: u64,
    to_b: bool,
    data: Vec<u8>,
}
impl PartialEq for DelayedPkt {
    fn eq(&self, o: &Self) -> bool {
        self.due == o.due && self.seq == o.seq
    }
}
impl Eq for DelayedPkt {}
impl PartialOrd for DelayedPkt {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for DelayedPkt {
    fn cmp(&self, o: &Self) -> Ordering {
        o.due.cmp(&self.due).then_with(|| o.seq.cmp(&self.seq))
    }
}

/// Real local UDP impairment proxy injecting RTT, Gaussian jitter, and random/GE loss.
struct UdpProxy {
    entry_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<(u64, u64)>>,
}

impl UdpProxy {
    fn start(target: SocketAddr, rtt_ms: u64, jitter_ms: f64, loss_pct: f64, burst: f64) -> Self {
        let a_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        a_sock.set_nonblocking(true).unwrap();
        b_sock.set_nonblocking(true).unwrap();
        for s in [&a_sock, &b_sock] {
            let s2 = socket2::SockRef::from(s);
            for sz in [
                16 * 1024 * 1024,
                8 * 1024 * 1024,
                6 * 1024 * 1024,
                4 * 1024 * 1024,
                2 * 1024 * 1024,
            ] {
                if s2.set_recv_buffer_size(sz).is_ok() {
                    break;
                }
            }
            for sz in [
                16 * 1024 * 1024,
                8 * 1024 * 1024,
                6 * 1024 * 1024,
                4 * 1024 * 1024,
                2 * 1024 * 1024,
            ] {
                if s2.set_send_buffer_size(sz).is_ok() {
                    break;
                }
            }
        }
        let entry_addr = a_sock.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let t_stop = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("udp-impair-proxy".into())
            .spawn(move || {
                let mut poll = Poll::new().unwrap();
                let mut events = Events::with_capacity(16);
                let mut a_mio = mio::net::UdpSocket::from_std(a_sock);
                let mut b_mio = mio::net::UdpSocket::from_std(b_sock);
                poll.registry()
                    .register(&mut a_mio, Token(1), mio::Interest::READABLE)
                    .unwrap();
                poll.registry()
                    .register(&mut b_mio, Token(2), mio::Interest::READABLE)
                    .unwrap();

                let owd = Duration::from_micros(rtt_ms * 500);
                let mut fwd = Loss::new(0x9911 ^ rtt_ms, loss_pct, burst);
                let mut rev = Loss::new(0x9922 ^ rtt_ms, loss_pct, burst);
                let mut jrng = Rng(0x9933 ^ rtt_ms);
                let mut heap = BinaryHeap::<DelayedPkt>::new();
                let mut client_addr: Option<SocketAddr> = None;
                let mut buf = [0u8; 2048];
                let mut seq = 0u64;
                let mut fwd_cnt = 0u64;
                let mut drop_cnt = 0u64;

                while !t_stop.load(AtomicOrd::Relaxed) {
                    let now = Instant::now();
                    // Drain A -> B completely to WouldBlock (mio is edge-triggered!).
                    while let Ok((n, src)) = a_mio.recv_from(&mut buf) {
                        client_addr = Some(src);
                        let ptype = (buf[0] >> 3) & 7;
                        if ptype != 3 && fwd.drop() {
                            drop_cnt += 1;
                            continue;
                        }
                        fwd_cnt += 1;
                        let d = if jitter_ms > 0.0 && ptype != 3 {
                            let j = (jrng.next_normal() * jitter_ms * 1000.0)
                                .clamp(-(owd.as_micros() as f64 * 0.7), 30_000.0);
                            Duration::from_micros((owd.as_micros() as f64 + j).max(0.0) as u64)
                        } else {
                            owd
                        };
                        seq += 1;
                        if d.is_zero() {
                            let _ = b_mio.send_to(&buf[..n], target);
                        } else {
                            heap.push(DelayedPkt {
                                due: now + d,
                                seq,
                                to_b: true,
                                data: buf[..n].to_vec(),
                            });
                        }
                    }
                    // Drain B -> A completely to WouldBlock.
                    while let Ok((n, _)) = b_mio.recv_from(&mut buf) {
                        let ptype = (buf[0] >> 3) & 7;
                        if ptype != 3 && rev.drop() {
                            drop_cnt += 1;
                            continue;
                        }
                        let d = if jitter_ms > 0.0 && ptype != 3 {
                            let j = (jrng.next_normal() * jitter_ms * 1000.0)
                                .clamp(-(owd.as_micros() as f64 * 0.7), 30_000.0);
                            Duration::from_micros((owd.as_micros() as f64 + j).max(0.0) as u64)
                        } else {
                            owd
                        };
                        seq += 1;
                        if d.is_zero() {
                            if let Some(c) = client_addr {
                                let _ = a_mio.send_to(&buf[..n], c);
                            }
                        } else {
                            heap.push(DelayedPkt {
                                due: now + d,
                                seq,
                                to_b: false,
                                data: buf[..n].to_vec(),
                            });
                        }
                    }
                    // Emit due delayed packets
                    let now2 = Instant::now();
                    while heap.peek().is_some_and(|p| p.due <= now2) {
                        let pkt = heap.pop().unwrap();
                        if pkt.to_b {
                            let _ = b_mio.send_to(&pkt.data, target);
                        } else if let Some(c) = client_addr {
                            let _ = a_mio.send_to(&pkt.data, c);
                        }
                    }
                    let wait = heap
                        .peek()
                        .map(|p| p.due.saturating_duration_since(Instant::now()))
                        .unwrap_or(Duration::from_millis(5))
                        .min(Duration::from_millis(5));
                    if !wait.is_zero() {
                        let _ = poll_deadline(&mut poll, &mut events, wait);
                    }
                }
                (fwd_cnt, drop_cnt)
            })
            .unwrap();

        Self {
            entry_addr,
            stop,
            handle: Some(handle),
        }
    }

    fn stop(mut self) -> (u64, u64) {
        self.stop.store(true, AtomicOrd::Relaxed);
        self.handle.take().unwrap().join().unwrap()
    }
}

struct TsFrame {
    data: Vec<u8>,
    is_kf: bool,
}

fn load_ts_frames(ts_path: &str, idx_path: &str, max_frames: usize) -> Vec<TsFrame> {
    let raw = std::fs::read(ts_path).expect("read 4K .ts file");
    let idx = std::fs::read_to_string(idx_path).expect("read 4K .ts.idx file");
    let entries: Vec<(usize, bool)> = idx
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let _n: usize = it.next()?.parse().ok()?;
            let pos: usize = it.next()?.parse().ok()?;
            let _sz: usize = it.next()?.parse().ok()?;
            let kf: u8 = it.next()?.parse().ok()?;
            Some((pos, kf != 0))
        })
        .collect();
    let mut frames = Vec::new();
    for (i, &(pos, is_kf)) in entries.iter().take(max_frames).enumerate() {
        let start = if i == 0 { 0 } else { pos };
        let end = entries.get(i + 1).map(|e| e.0).unwrap_or(raw.len());
        if end > start {
            frames.push(TsFrame {
                data: raw[start..end].to_vec(),
                is_kf,
            });
        }
    }
    frames
}

#[allow(clippy::too_many_arguments)]
fn run_real_udp_4k_case(
    label: &str,
    frames: &[TsFrame],
    fps: u64,
    mode: DeliveryMode,
    rtt_ms: u64,
    jitter_ms: f64,
    latency_ms: u64,
    loss_pct: f64,
    burst: f64,
    verify_ffmpeg_out: Option<&str>,
) {
    let mut rx_poll = Poll::new().unwrap();
    let mut rx_events = Events::with_capacity(64);
    let mut rx_eng = Engine::bind(
        rx_poll.registry(),
        Token(1),
        "127.0.0.1:0".parse().unwrap(),
        false,
    )
    .unwrap();
    let cfg = SessionConfig {
        delivery_mode: mode,
        latency_us: latency_ms * 1_000,
        fec_mode: FecMode::Adaptive,
        fec_window: 64,
        max_bw_bps: 500_000_000,
        pacer_quantum_us: 100,
        ring_slots: 32_768,
        protect_critical_frames: true,
        ..SessionConfig::default()
    };
    rx_eng.set_single_listener(cfg.clone());
    let rx_addr = rx_eng.local_addr();

    let proxy = UdpProxy::start(rx_addr, rtt_ms, jitter_ms, loss_pct, burst);
    let proxy_addr = proxy.entry_addr;

    let mut tx_poll = Poll::new().unwrap();
    let mut tx_events = Events::with_capacity(64);
    let mut tx_eng = Engine::bind(
        tx_poll.registry(),
        Token(2),
        "127.0.0.1:0".parse().unwrap(),
        false,
    )
    .unwrap();
    let tx_cid = tx_eng.connect(Instant::now(), proxy_addr, cfg);

    // Separate threads for TX and RX so real kernel UDP + mio scheduling runs concurrently.
    let stop_rx = Arc::new(AtomicBool::new(false));
    let t_stop_rx = Arc::clone(&stop_rx);
    let total_frames = frames.len();
    let rx_thread = thread::spawn(move || {
        let mut reasm = FrameReassembler::new(64);
        let mut received: Vec<(u32, Instant, Vec<u8>)> = Vec::with_capacity(total_frames);
        let mut accepted_cid = None;
        while !t_stop_rx.load(AtomicOrd::Relaxed) {
            let now = Instant::now();
            let _ = rx_eng.service(now);
            if let Some(cid) = rx_eng.pop_accepted() {
                accepted_cid = Some(cid);
            }
            while rx_eng
                .recv_any_with(Instant::now(), |_cid, meta, data| {
                    if let Some(obj) = reasm.push(meta, data) {
                        received.push((obj.frame_id, Instant::now(), obj.payload));
                    }
                })
                .is_some()
            {}
            let wait = rx_eng
                .next_timeout(Instant::now())
                .unwrap_or(Duration::from_millis(5))
                .min(Duration::from_millis(5));
            if !wait.is_zero() {
                let _ = poll_deadline(&mut rx_poll, &mut rx_events, wait);
            }
        }
        let stats = accepted_cid.and_then(|c| rx_eng.stats(c));
        (received, stats, reasm.evicted_incomplete)
    });

    // Wait for 1-RTT PQC handshake
    let hs_deadline = Instant::now() + Duration::from_secs(3);
    while !tx_eng.is_connected(tx_cid) && Instant::now() < hs_deadline {
        let _ = tx_eng.service(Instant::now());
        let _ = poll_deadline(&mut tx_poll, &mut tx_events, Duration::from_millis(2));
    }
    assert!(tx_eng.is_connected(tx_cid), "handshake failed for {label}");

    // Pace frames at real-time fps
    let t0 = Instant::now();
    let mut sent_times = Vec::with_capacity(frames.len());
    let mut rejected = 0u32;
    for (fid, f) in frames.iter().enumerate() {
        let due = t0 + Duration::from_nanos(fid as u64 * 1_000_000_000 / fps);
        while Instant::now() < due {
            let _ = tx_eng.service(Instant::now());
            let left = due.saturating_duration_since(Instant::now());
            let wait = tx_eng
                .next_timeout(Instant::now())
                .unwrap_or(left)
                .min(left);
            if !wait.is_zero() {
                let _ = poll_deadline(&mut tx_poll, &mut tx_events, wait);
            }
        }
        let send_now = Instant::now();
        let prio = if f.is_kf {
            Priority::Idr
        } else {
            Priority::Ref
        };
        let mut queued = false;
        for _retry in 0..50 {
            if tx_eng
                .send_frame(Instant::now(), tx_cid, fid as u32, prio, &f.data)
                .is_some()
            {
                queued = true;
                break;
            }
            let _ = tx_eng.service(Instant::now());
            let _ = poll_deadline(&mut tx_poll, &mut tx_events, Duration::from_micros(500));
        }
        if !queued {
            rejected += 1;
        }
        sent_times.push(send_now);
        // Drain all immediately paceable packets for this frame (do not cap at
        // 1 service() turn if wall clock slightly passed `due` under CPU load).
        loop {
            let _ = tx_eng.service(Instant::now());
            if tx_eng
                .next_timeout(Instant::now())
                .is_some_and(|w| w.is_zero())
            {
                continue;
            }
            break;
        }
    }

    // Linger for in-flight recovery + playout
    let linger_end = Instant::now() + Duration::from_millis(latency_ms + rtt_ms + 500);
    while Instant::now() < linger_end {
        let _ = tx_eng.service(Instant::now());
        let wait = tx_eng
            .next_timeout(Instant::now())
            .unwrap_or(Duration::from_millis(2))
            .min(Duration::from_millis(2));
        if !wait.is_zero() {
            let _ = poll_deadline(&mut tx_poll, &mut tx_events, wait);
        }
    }

    let tx_stats = tx_eng.stats(tx_cid).unwrap();
    stop_rx.store(true, AtomicOrd::Relaxed);
    let (received, rx_stats, evicted) = rx_thread.join().unwrap();
    let (_fwd_cnt, _drop_cnt) = proxy.stop();

    let mut exact = 0usize;
    let mut corrupt = 0usize;
    let mut lats_ms = Vec::new();
    let mut ordered_out: Vec<Option<&[u8]>> = vec![None; frames.len()];
    for (fid, recv_at, data) in &received {
        let i = *fid as usize;
        if i < frames.len() {
            if data == &frames[i].data {
                exact += 1;
                ordered_out[i] = Some(data.as_slice());
            } else {
                corrupt += 1;
            }
            lats_ms.push(
                recv_at
                    .saturating_duration_since(sent_times[i])
                    .as_secs_f64()
                    * 1000.0,
            );
        }
    }
    lats_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = lats_ms.get(lats_ms.len() / 2).copied().unwrap_or(0.0);
    let p99 = lats_ms
        .get(lats_ms.len() * 99 / 100)
        .copied()
        .unwrap_or(0.0);
    let extra =
        tx_stats.pkts_rexmit + tx_stats.repairs_proactive_sent + tx_stats.repairs_coded_arq_sent;
    let ovh = 100.0 * extra as f64 / tx_stats.pkts_sent.max(1) as f64;
    let fec_rec = rx_stats.map_or(0, |s| s.pkts_fec_recovered);
    let rtt_meas = tx_stats.srtt_us as f64 / 1000.0;
    println!(
        "{:<42} exact {:>3}/{:<3} corrupt {:>1} evict {:>2} rej {:>1} wire_drop {:>3} ovh {:>6.2}% (pro {:>5} carq {:>4} rxm {:>5} fec {:>5}) rtt {:>5.1} p50 {:>5.1} p99 {:>5.1}ms",
        label,
        exact,
        frames.len(),
        corrupt,
        evicted,
        rejected,
        tx_stats.wire_dropped,
        ovh,
        tx_stats.repairs_proactive_sent,
        tx_stats.repairs_coded_arq_sent,
        tx_stats.pkts_rexmit,
        fec_rec,
        rtt_meas,
        p50,
        p99
    );
    assert_eq!(
        corrupt, 0,
        "{label}: byte mismatch in reassembled 4K frame!"
    );

    if let Some(out_path) = verify_ffmpeg_out {
        let mut flat = Vec::new();
        for f in ordered_out.into_iter().flatten() {
            flat.extend_from_slice(f);
        }
        std::fs::write(out_path, &flat).unwrap();
    }
}

#[test]
#[ignore]
fn real_udp_4k_mpegts_end_to_end() {
    let ts24 = std::env::var("WAVEY_4K24_TS").unwrap_or_default();
    let idx24 = std::env::var("WAVEY_4K24_IDX").unwrap_or_default();
    if ts24.is_empty() || !Path::new(&ts24).exists() {
        eprintln!("Set WAVEY_4K24_TS and WAVEY_4K24_IDX to run real_udp_4k_mpegts_end_to_end");
        return;
    }
    let frames24 = load_ts_frames(&ts24, &idx24, 96);
    let total_mb: f64 = frames24.iter().map(|f| f.data.len()).sum::<usize>() as f64 / 1e6;
    println!(
        "\n=== REAL LOCAL UDP + ffmpeg 4K H.264 MPEG-TS ({} frames, {:.1} MB @ 24fps, ~155 Mbit/s VBR) ===",
        frames24.len(),
        total_mb
    );

    // 1. Clean LAN loopback (Immediate)
    run_real_udp_4k_case(
        "RealUDP 4K24 · Clean LAN 0ms · Immed",
        &frames24,
        24,
        DeliveryMode::Immediate,
        0,
        0.0,
        40,
        0.0,
        1.0,
        None,
    );
    // 2. Clean WAN 40ms (Immediate)
    run_real_udp_4k_case(
        "RealUDP 4K24 · Clean WAN 40ms · Immed",
        &frames24,
        24,
        DeliveryMode::Immediate,
        40,
        0.0,
        60,
        0.0,
        1.0,
        None,
    );
    // 3. Jitter ±5ms 0% (TSBPD 40/80ms)
    run_real_udp_4k_case(
        "RealUDP 4K24 · Jitter ±5ms 0% · TSBPD",
        &frames24,
        24,
        DeliveryMode::Tsbpd,
        40,
        5.0,
        80,
        0.0,
        1.0,
        None,
    );
    // 4. Tight 1.5x 70/105ms · 5% loss (transatlantic 4K24 — dump recovered .ts for ffmpeg decode check!)
    let out_ts = std::env::var("WAVEY_4K24_OUT").ok();
    run_real_udp_4k_case(
        "RealUDP 4K24 · Tight 1.5x 70/105ms · 5%",
        &frames24,
        24,
        DeliveryMode::Tsbpd,
        70,
        0.0,
        105,
        5.0,
        1.0,
        out_ts.as_deref(),
    );
    // 5. Tight 1.5x 40/60ms · 5% loss
    run_real_udp_4k_case(
        "RealUDP 4K24 · Tight 1.5x 40/60ms · 5%",
        &frames24,
        24,
        DeliveryMode::Tsbpd,
        40,
        0.0,
        60,
        5.0,
        1.0,
        None,
    );
    // 6. Immediate Mesh4K 70/105ms · 5% loss
    run_real_udp_4k_case(
        "RealUDP 4K24 · Immed 70/105ms · 5%",
        &frames24,
        24,
        DeliveryMode::Immediate,
        70,
        0.0,
        105,
        5.0,
        1.0,
        None,
    );
    // 7. Tight 1.5x 70/105ms · 5% GE-4 burst
    run_real_udp_4k_case(
        "RealUDP 4K24 · Tight 1.5x 70/105ms · 5% GE-4",
        &frames24,
        24,
        DeliveryMode::Tsbpd,
        70,
        0.0,
        105,
        5.0,
        4.0,
        None,
    );

    // 7. High-level Client SDK (Sender + Listener) + MeshRelay 2-hop real UDP test with real 4K frames!
    let ts60 = std::env::var("WAVEY_4K60_TS").unwrap_or_default();
    let idx60 = std::env::var("WAVEY_4K60_IDX").unwrap_or_default();
    if !ts60.is_empty() && Path::new(&ts60).exists() {
        let frames60 = load_ts_frames(&ts60, &idx60, 120);
        println!(
            "\n=== REAL LOCAL UDP + ffmpeg 4K60 H.264 MPEG-TS ({} frames @ 60fps, ~156 Mbit/s VBR) ===",
            frames60.len()
        );
        run_real_udp_4k_case(
            "RealUDP 4K60 · Clean WAN 40ms · Immed",
            &frames60,
            60,
            DeliveryMode::Immediate,
            40,
            0.0,
            60,
            0.0,
            1.0,
            None,
        );
        run_real_udp_4k_case(
            "RealUDP 4K60 · Tight 1.5x 40/60ms · 5%",
            &frames60,
            60,
            DeliveryMode::Tsbpd,
            40,
            0.0,
            60,
            5.0,
            1.0,
            None,
        );
    }

    // 8. Client SDK + MeshRelay smoke test with real 4K frames (first 24 frames = 1s of 155M 4K!)
    let listener = Listener::bind(
        "127.0.0.1:0".parse().unwrap(),
        ClientConfig::for_lane(MediaLane::Video4k, 100),
    )
    .unwrap();
    let mut relay = MeshRelay::bind(
        "127.0.0.1:0".parse().unwrap(),
        &[listener.local_addr()],
        MediaLane::Video4k,
        100,
    )
    .unwrap();
    let relay_addr = relay.listen_addr();
    let stop_relay = Arc::new(AtomicBool::new(false));
    let t_stop = Arc::clone(&stop_relay);
    let relay_t = thread::spawn(move || {
        while !t_stop.load(AtomicOrd::Relaxed) {
            let _ = relay.step(Duration::from_millis(2));
        }
        relay.forwarded_pkts()
    });
    let sender =
        Sender::connect(relay_addr, ClientConfig::for_lane(MediaLane::Video4k, 100)).unwrap();
    let receiver = listener.accept().unwrap();
    let n_sdk = 24.min(frames24.len());
    let t_sdk = Instant::now();
    for (i, f) in frames24[..n_sdk].iter().enumerate() {
        let due = t_sdk + Duration::from_nanos(i as u64 * 1_000_000_000 / 24);
        while Instant::now() < due {
            thread::sleep(Duration::from_millis(1));
        }
        sender.send_video(f.data.clone(), f.is_kf).unwrap();
    }
    let mut sdk_exact = 0usize;
    let deadline = Instant::now() + Duration::from_secs(3);
    while sdk_exact < n_sdk && Instant::now() < deadline {
        if let Ok(Some(obj)) = receiver.recv_frame_timeout(Duration::from_millis(50)) {
            if obj.payload == frames24[obj.frame_id as usize].data {
                sdk_exact += 1;
            }
        }
    }
    stop_relay.store(true, AtomicOrd::Relaxed);
    let fwd_pkts = relay_t.join().unwrap();
    println!(
        "RealUDP SDK+MeshRelay 2-Hop 4K24 155M: exact {sdk_exact}/{n_sdk} frames (relay forwarded {fwd_pkts} pkts)"
    );
    sender.close();
    listener.close();
}
