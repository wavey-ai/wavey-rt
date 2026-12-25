//! Receive-path regression benchmark.
//!
//! Records the exact datagram / timer-tick stream a receiver sees in a
//! simulated lossy link, then replays it into fresh receive sessions so only
//! `Session` receive work is timed (no sender, no simulator, no clock reads
//! inside the loop).
//!
//! ```text
//! cargo run --release -p wavey-rt-core --example rx_replay
//!   ONLY=i      run only case i            REPS=n   repeats, minimum reported (20)
//!   SECS=n      stream seconds (4)         RING=n   ring slots (65,536)
//!   PAY=n       max payload bytes          MBPS=x   bitrate of case 0
//!   PERPKT=1    after each delivered packet also call has_buffered_media +
//!               next_timeout_us, as an engine that refreshes per packet does
//!   BATCH=n     drain with recv_batch_with(n) instead of recv_packet_with
//!   MULTI=n     replay round-robin into n sessions (cold-state cost);
//!               PATHCHK=1 adds an engine's per-datagram path-table calls
//!   RSS=n       resident memory per session with n receive sessions
//!   STALL=n     time of the first datagram on each of n new sessions
//!   HOT=n       n events (datagrams, ticks) at a time: their datagrams are
//!               copied into a warm buffer first, outside the clock, as a
//!               socket read leaves them; each group counts with its fastest
//!               repetition. Without it about half of the time of a clean
//!               stream is the recorded trace arriving from memory.
//! ```

use std::collections::BinaryHeap;
use std::time::Instant;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, PacketType};
use wavey_rt_core::{
    EphemeralKeypair, FecMode, Priority, Session, SessionConfig, DEFAULT_MTU_PAYLOAD as MTU,
};

fn env<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

struct Rng(u64);
impl Rng {
    #[inline]
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[derive(Clone, Copy)]
struct Case {
    label: &'static str,
    rtt_ms: u64,
    latency_ms: u64,
    loss_pct: f64,
    rate_mbps: f64,
    encrypted: bool,
}

#[derive(Eq, PartialEq)]
struct InFlight {
    arrive_us: u64,
    order: u64,
    to_rx: bool,
    data: Vec<u8>,
}

impl Ord for InFlight {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .arrive_us
            .cmp(&self.arrive_us)
            .then_with(|| other.order.cmp(&self.order))
    }
}
impl PartialOrd for InFlight {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// What the receiver saw: datagrams and timer ticks in order.
struct Trace {
    bytes: Vec<u8>,
    /// `(now_us, offset, len)`; `len == usize::MAX` marks a timer tick.
    evs: Vec<(u64, usize, usize)>,
    rx_cfg: SessionConfig,
    rtt_us: u64,
    pkts: u64,
}

const TICK: usize = usize::MAX;

impl Trace {
    fn is_source(&self, off: usize, len: usize) -> bool {
        len != TICK
            && CommonHeader::decode(&self.bytes[off..off + len])
                .is_some_and(|h| h.pkt_type == PacketType::SourceData)
    }
}

fn record(c: &Case, seed: u64) -> Trace {
    let (tx_crypto, rx_crypto) = if c.encrypted {
        let a = EphemeralKeypair::generate();
        let b = EphemeralKeypair::generate();
        (
            Some(a.derive_session(&b.public_bytes(), Some(b"lab-psk"), true)),
            Some(b.derive_session(&a.public_bytes(), Some(b"lab-psk"), false)),
        )
    } else {
        (None, None)
    };
    let pay = env::<usize>("PAY").unwrap_or(MTU);
    let base_cfg = SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        latency_us: c.latency_ms * 1_000,
        max_payload: pay,
        max_bw_bps: 125_000_000,
        pacer_quantum_us: 350,
        ring_slots: env("RING").unwrap_or(65_536),
        fec_mode: FecMode::Adaptive,
        fec_window: 32,
        protect_critical_frames: true,
        ..SessionConfig::default()
    };
    let mut tx_cfg = base_cfg.clone();
    tx_cfg.crypto = tx_crypto;
    let mut rx_cfg = base_cfg;
    rx_cfg.local_conn_id = 2;
    rx_cfg.peer_conn_id = 1;
    rx_cfg.crypto = rx_crypto;
    let mut tx = Session::new(tx_cfg);
    let mut rx = Session::new(rx_cfg.clone());
    tx.seed_rtt_us(c.rtt_ms * 1_000);
    rx.seed_rtt_us(c.rtt_ms * 1_000);

    let owd_us = (c.rtt_ms * 1_000) / 2;
    let frame_interval_us = 41_667u64;
    let frame_bytes = (((c.rate_mbps * 1_000_000.0 / 8.0) / 24.0).round() as usize) * pay / MTU;
    let total_frames = env::<u64>("SECS").unwrap_or(4) * 24;
    let end_us =
        total_frames * frame_interval_us + c.latency_ms * 1_000 + c.rtt_ms * 2_000 + 200_000;
    let mut wire: BinaryHeap<InFlight> = BinaryHeap::with_capacity(1024);
    let mut order = 0u64;
    let p_loss = c.loss_pct / 100.0;
    let mut fwd = Rng(seed ^ 0x1111);
    let mut rev = Rng(seed ^ 0x2222);
    let mut next_frame_id = 0u32;
    let mut next_frame_us = 0u64;
    let frame: Vec<u8> = (0..frame_bytes)
        .map(|i| ((i * 37 + i / 7) % 251) as u8)
        .collect();
    let mut buf = vec![0u8; MAX_DATAGRAM_LEN];
    let mut tr = Trace {
        bytes: Vec::new(),
        evs: Vec::new(),
        rx_cfg,
        rtt_us: c.rtt_ms * 1_000,
        pkts: 0,
    };
    let mut now_us = 0u64;
    while now_us <= end_us {
        while (next_frame_id as u64) < total_frames && next_frame_us <= now_us {
            let prio = if next_frame_id % 24 == 0 {
                Priority::Idr
            } else {
                Priority::Ref
            };
            tx.send_frame(now_us, next_frame_id, prio, &frame)
                .expect("send ring room");
            next_frame_id += 1;
            next_frame_us = (next_frame_id as u64) * frame_interval_us;
        }
        while wire.peek().is_some_and(|p| p.arrive_us <= now_us) {
            let mut pkt = wire.pop().unwrap();
            if pkt.to_rx {
                let off = tr.bytes.len();
                tr.bytes.extend_from_slice(&pkt.data);
                tr.evs.push((now_us, off, pkt.data.len()));
                tr.pkts += 1;
                rx.on_datagram(now_us, &mut pkt.data);
            } else {
                tx.on_datagram(now_us, &mut pkt.data);
            }
        }
        tx.on_timer(now_us);
        rx.on_timer(now_us);
        tr.evs.push((now_us, 0, TICK));
        while rx.recv_packet_with(now_us, |_, _| ()).is_some() {}
        while let Some((_p, n)) = tx.poll_transmit(now_us, &mut buf) {
            if p_loss <= 0.0 || fwd.unit() >= p_loss {
                order += 1;
                wire.push(InFlight {
                    arrive_us: now_us + owd_us,
                    order,
                    to_rx: true,
                    data: buf[..n].to_vec(),
                });
            }
        }
        while let Some((_p, n)) = rx.poll_transmit(now_us, &mut buf) {
            if p_loss <= 0.0 || rev.unit() >= p_loss {
                order += 1;
                wire.push(InFlight {
                    arrive_us: now_us + owd_us,
                    order,
                    to_rx: false,
                    data: buf[..n].to_vec(),
                });
            }
        }
        let mut next = end_us + 1;
        if (next_frame_id as u64) < total_frames {
            next = next.min(next_frame_us);
        }
        if let Some(p) = wire.peek() {
            next = next.min(p.arrive_us);
        }
        if let Some(t) = tx.next_timeout_us(now_us) {
            next = next.min(t);
        }
        if let Some(t) = rx.next_timeout_us(now_us) {
            next = next.min(t);
        }
        now_us = if next <= now_us { now_us + 1 } else { next };
    }
    tr
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Full receive path.
    Rx,
    /// Only the trace copy the harness itself does (subtracted as overhead).
    CopyOnly,
}

struct Opts {
    perpkt: bool,
    batch: Option<usize>,
}

/// Returns `(delivered, checksum, feedback datagrams, fec recovered)`.
#[inline(never)]
fn replay(tr: &Trace, mode: Mode, o: &Opts) -> (u64, u64, u64, u64) {
    let mut rx = Session::new(tr.rx_cfg.clone());
    rx.seed_rtt_us(tr.rtt_us);
    let mut scratch = vec![0u8; MAX_DATAGRAM_LEN];
    let mut out = vec![0u8; MAX_DATAGRAM_LEN];
    let (mut delivered, mut sum, mut fb, mut tmo) = (0u64, 0u64, 0u64, 0u64);
    for &(now, off, len) in &tr.evs {
        if len != TICK {
            scratch[..len].copy_from_slice(&tr.bytes[off..off + len]);
            if mode == Mode::Rx {
                rx.on_datagram(now, &mut scratch[..len]);
            } else {
                sum += scratch[len - 1] as u64;
            }
        } else if mode == Mode::Rx {
            rx.on_timer(now);
            if let Some(max) = o.batch {
                loop {
                    let n = rx.recv_batch_with(now, max, |m, d| {
                        sum += m.frame_id as u64 + d[0] as u64;
                    });
                    delivered += n as u64;
                    if n < max {
                        break;
                    }
                }
            } else {
                while let Some(x) =
                    rx.recv_packet_with(now, |m, d| m.frame_id as u64 + d[0] as u64)
                {
                    delivered += 1;
                    sum += x;
                    if o.perpkt {
                        if rx.has_buffered_media() {
                            sum = sum.wrapping_add(1);
                        }
                        if let Some(t) = rx.next_timeout_us(now) {
                            tmo = tmo.wrapping_add(t);
                        }
                    }
                }
            }
            while rx.poll_transmit(now, &mut out).is_some() {
                fb += 1;
            }
            if let Some(t) = rx.next_timeout_us(now) {
                tmo = tmo.wrapping_add(t);
            }
        }
    }
    (delivered, sum ^ tmo, fb, rx.stats().pkts_fec_recovered)
}

/// One repetition of `HOT=n`: lowers `best` (ns, per group of events) to this
/// one's times. Returns `(delivered, checksum)`.
#[inline(never)]
fn replay_hot(tr: &Trace, n: usize, hot: &mut [u8], best: &mut [u64]) -> (u64, u64) {
    let mut rx = new_rx(tr);
    let mut out = vec![0u8; MAX_DATAGRAM_LEN];
    let (mut delivered, mut sum) = (0u64, 0u64);
    for (evs, best) in tr.evs.chunks(n).zip(best) {
        for (&(_, off, len), b) in evs.iter().zip(hot.chunks_exact_mut(HOT_STRIDE)) {
            if len != TICK {
                b[..len].copy_from_slice(&tr.bytes[off..off + len]);
            }
        }
        let t = Instant::now();
        for (&(now, _, len), b) in evs.iter().zip(hot.chunks_exact_mut(HOT_STRIDE)) {
            if len != TICK {
                rx.on_datagram(now, &mut b[..len]);
                continue;
            }
            rx.on_timer(now);
            while let Some(x) = rx.recv_packet_with(now, |m, d| m.frame_id as u64 + d[0] as u64) {
                delivered += 1;
                sum += x;
            }
            while rx.poll_transmit(now, &mut out).is_some() {
                sum += 1;
            }
            sum = sum.wrapping_add(rx.next_timeout_us(now).unwrap_or(0));
        }
        *best = (*best).min(t.elapsed().as_nanos() as u64);
    }
    (delivered, sum)
}

/// Not a power of two: buffers then differ in their place within a 4 KiB page.
const HOT_STRIDE: usize = 1_600;

fn new_rx(tr: &Trace) -> Session {
    let mut s = Session::new(tr.rx_cfg.clone());
    s.seed_rtt_us(tr.rtt_us);
    s.warm_up();
    s
}

#[inline(never)]
fn replay_multi(tr: &Trace, n: usize) -> u64 {
    // PATHCHK=1 adds the two path-table calls an engine makes per datagram
    // (peer check before authentication, touch after).
    let pathchk = std::env::var_os("PATHCHK").is_some();
    let peer: std::net::SocketAddr = "10.0.0.2:5000".parse().unwrap();
    let mut ss: Vec<Session> = (0..n)
        .map(|_| {
            let mut s = new_rx(tr);
            s.prealloc_rx();
            s.paths_mut().add_or_update(0, peer, 0);
            s
        })
        .collect();
    let mut scratch = vec![0u8; MAX_DATAGRAM_LEN];
    let mut out = vec![0u8; MAX_DATAGRAM_LEN];
    let mut sum = 0u64;
    let t = Instant::now();
    for &(now, off, len) in &tr.evs {
        for rx in ss.iter_mut() {
            if len != TICK {
                scratch[..len].copy_from_slice(&tr.bytes[off..off + len]);
                if pathchk {
                    let from = std::hint::black_box(peer);
                    if rx.paths_mut().peer_of(0) != Some(from) {
                        continue;
                    }
                    if rx.on_datagram(now, &mut scratch[..len]) {
                        rx.paths_mut().on_rx(0, from, now);
                    }
                } else {
                    rx.on_datagram(now, &mut scratch[..len]);
                }
            } else {
                rx.on_timer(now);
                while let Some(x) =
                    rx.recv_packet_with(now, |m, d| m.frame_id as u64 + d[0] as u64)
                {
                    sum += x;
                }
                while rx.poll_transmit(now, &mut out).is_some() {}
                if let Some(t) = rx.next_timeout_us(now) {
                    sum = sum.wrapping_add(t);
                }
            }
        }
    }
    let ns = t.elapsed().as_nanos() as u64;
    std::hint::black_box(sum);
    ns
}

fn rss_mb() -> f64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .expect("rss")
        / 1024.0
}

/// Resident memory per receive session: after construction, after the first
/// datagram, and at the end of the stream. `PREALLOC=1` also calls
/// `prealloc_rx` (the engine does not).
fn rss_report(tr: &Trace, n: usize) {
    let prealloc = env::<u32>("PREALLOC").is_some();
    let r0 = rss_mb();
    let mut ss: Vec<Session> = (0..n)
        .map(|_| {
            let mut s = new_rx(tr);
            if prealloc {
                s.prealloc_rx();
            }
            s
        })
        .collect();
    let r1 = rss_mb();
    let mut scratch = vec![0u8; MAX_DATAGRAM_LEN];
    let mut out = vec![0u8; MAX_DATAGRAM_LEN];
    let mut r2 = None;
    for &(now, off, len) in &tr.evs {
        if len != TICK {
            for rx in ss.iter_mut() {
                scratch[..len].copy_from_slice(&tr.bytes[off..off + len]);
                rx.on_datagram(now, &mut scratch[..len]);
            }
            if r2.is_none() && tr.is_source(off, len) {
                r2 = Some(rss_mb());
            }
        } else {
            for rx in ss.iter_mut() {
                rx.on_timer(now);
                while rx.recv_packet_with(now, |_, _| ()).is_some() {}
                while rx.poll_transmit(now, &mut out).is_some() {}
            }
        }
    }
    let r3 = rss_mb();
    let per = |r: f64| (r - r0) * 1024.0 / n as f64;
    println!(
        "{n} rx sessions, ring {} slots, {} pkts each: resident per session: new {:.0} KiB | first packet {:.0} KiB | end {:.0} KiB (process {:.1} -> {:.1} MB)",
        tr.rx_cfg.ring_slots.max(64).next_power_of_two(),
        tr.pkts,
        per(r1),
        per(r2.unwrap_or(r1)),
        per(r3),
        r0,
        r3
    );
}

/// Time of the first media datagram on each of `n` new sessions (the receive
/// ring is created there unless the caller pre-allocates).
fn stall_report(tr: &Trace, n: usize) {
    let &(now, off, len) = tr
        .evs
        .iter()
        .find(|e| tr.is_source(e.1, e.2))
        .expect("a source datagram");
    let mut ss: Vec<Session> = (0..n).map(|_| new_rx(tr)).collect();
    let mut scratch = vec![0u8; MAX_DATAGRAM_LEN];
    let mut ns: Vec<u64> = Vec::with_capacity(n);
    for rx in ss.iter_mut() {
        scratch[..len].copy_from_slice(&tr.bytes[off..off + len]);
        let t = Instant::now();
        rx.on_datagram(now, &mut scratch[..len]);
        ns.push(t.elapsed().as_nanos() as u64);
    }
    ns.sort_unstable();
    println!(
        "{n} new rx sessions, ring {} slots: first media datagram min {:.1} us | p50 {:.1} us | p99 {:.1} us | max {:.1} us",
        tr.rx_cfg.ring_slots.max(64).next_power_of_two(),
        ns[0] as f64 / 1e3,
        ns[n / 2] as f64 / 1e3,
        ns[(n * 99) / 100] as f64 / 1e3,
        ns[n - 1] as f64 / 1e3
    );
}

fn main() {
    let reps: usize = env("REPS").unwrap_or(20);
    let only: Option<usize> = env("ONLY");
    let opts = Opts {
        perpkt: std::env::var_os("PERPKT").is_some(),
        batch: env("BATCH"),
    };
    let mk = |label, rtt_ms, latency_ms, loss_pct, rate_mbps, encrypted| Case {
        label,
        rtt_ms,
        latency_ms,
        loss_pct,
        rate_mbps,
        encrypted,
    };
    let cases = [
        mk(
            "clean 80M clear rtt30 lat120",
            30,
            120,
            0.0,
            env("MBPS").unwrap_or(80.0),
            false,
        ),
        mk("5% 80M clear rtt30 lat45 (FEC)", 30, 45, 5.0, 80.0, false),
        mk("5% 80M clear rtt250 lat625 (ARQ)", 250, 625, 5.0, 80.0, false),
        mk("clean 80M AES rtt30 lat120", 30, 120, 0.0, 80.0, true),
        mk("5% 80M AES rtt30 lat45 (FEC)", 30, 45, 5.0, 80.0, true),
        mk("5% 80M AES rtt250 lat625 (ARQ)", 250, 625, 5.0, 80.0, true),
        mk("5% 320M clear rtt250 lat625 (ARQ)", 250, 625, 5.0, 320.0, false),
        mk("5% 320M clear rtt30 lat120 (ARQ)", 30, 120, 5.0, 320.0, false),
        mk("10% 160M clear rtt250 lat625 (ARQ)", 250, 625, 10.0, 160.0, false),
        mk("1% 80M clear rtt250 lat625 (ARQ)", 250, 625, 1.0, 80.0, false),
    ];
    for (ci, c) in cases.iter().enumerate() {
        if only.is_some_and(|o| o != ci) {
            continue;
        }
        let tr = record(c, 0xCAFE_BABE);
        if let Some(n) = env::<usize>("RSS") {
            rss_report(&tr, n);
            continue;
        }
        if let Some(n) = env::<usize>("STALL") {
            stall_report(&tr, n);
            continue;
        }
        if let Some(n) = env::<usize>("MULTI") {
            let best = (0..reps).map(|_| replay_multi(&tr, n)).min().unwrap();
            println!(
                "{:36} sessions={} rx {:.1} ns/pkt",
                c.label,
                n,
                best as f64 / (tr.pkts * n as u64) as f64
            );
            continue;
        }
        if let Some(n) = env::<usize>("HOT") {
            let n = n.max(1);
            let mut hot = vec![0u8; n * HOT_STRIDE];
            let mut best = vec![u64::MAX; tr.evs.len().div_ceil(n)];
            let first = replay_hot(&tr, n, &mut hot, &mut best);
            for _ in 1..reps {
                assert_eq!(replay_hot(&tr, n, &mut hot, &mut best), first);
            }
            println!(
                "{:36} pkts={} delivered={} sum={:x} | warm input {:.2} ns/pkt",
                c.label,
                tr.pkts,
                first.0,
                first.1,
                best.iter().sum::<u64>() as f64 / tr.pkts as f64
            );
            continue;
        }
        let ticks = tr.evs.len() as u64 - tr.pkts;
        let base = replay(&tr, Mode::Rx, &opts);
        let (mut best, mut best_copy) = (u64::MAX, u64::MAX);
        for _ in 0..reps {
            let t = Instant::now();
            let r = replay(&tr, Mode::Rx, &opts);
            best = best.min(t.elapsed().as_nanos() as u64);
            assert_eq!(r, base);
            let t = Instant::now();
            std::hint::black_box(replay(&tr, Mode::CopyOnly, &opts));
            best_copy = best_copy.min(t.elapsed().as_nanos() as u64);
        }
        println!(
            "{:36} pkts={} ticks={} delivered={} fb={} fec_rec={} | rx {:.1} ns/pkt (copy-only {:.1} ns/pkt) net {:.1}",
            c.label,
            tr.pkts,
            ticks,
            base.0,
            base.2,
            base.3,
            best as f64 / tr.pkts as f64,
            best_copy as f64 / tr.pkts as f64,
            (best - best_copy.min(best)) as f64 / tr.pkts as f64
        );
    }
}
