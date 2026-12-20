//! Realistic 4K VBR GOP (24fps & 60fps, 155M–324M) & 2-Hop Cut-Through stress suite.
//!
//! Run with:
//! `cargo test --release -p wavey-rt-core --test video_4k_stress -- --ignored --nocapture`

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::path::Path;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{DeliveryMode, FecMode, Priority, Session, SessionConfig};

#[derive(Clone)]
struct WirePkt {
    arrive_us: u64,
    order: u64,
    to_rx: bool,
    data: Vec<u8>,
}
impl PartialEq for WirePkt {
    fn eq(&self, other: &Self) -> bool {
        self.arrive_us == other.arrive_us && self.order == other.order
    }
}
impl Eq for WirePkt {}
impl PartialOrd for WirePkt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for WirePkt {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .arrive_us
            .cmp(&self.arrive_us)
            .then_with(|| other.order.cmp(&self.order))
    }
}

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

struct LossModel {
    rng: Rng,
    bad: bool,
    p_gb: f64,
    p_bg: f64,
}
impl LossModel {
    fn new(seed: u64, pct: f64, burst_len: f64) -> Self {
        let p = pct / 100.0;
        if p <= 0.0 {
            return Self {
                rng: Rng(seed),
                bad: false,
                p_gb: 0.0,
                p_bg: 1.0,
            };
        }
        let b = burst_len.max(1.0);
        let p_bg = 1.0 / b;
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

#[derive(Clone, Copy)]
struct FrameSpec {
    bytes: usize,
    prio: Priority,
}

/// Loads real ffmpeg `ffprobe` VBR frame sizes (`frame_no pos size is_kf`) if present,
/// or generates a realistic matching VBR I/P/B 4K GOP trace.
fn load_or_synth_trace(
    idx_path: Option<&str>,
    fps: u64,
    avg_mbps: f64,
    secs: u64,
) -> Vec<FrameSpec> {
    let total = (fps * secs) as usize;
    if let Some(p) = idx_path {
        if Path::new(p).exists() {
            if let Ok(text) = std::fs::read_to_string(p) {
                let base: Vec<FrameSpec> = text
                    .lines()
                    .filter_map(|l| {
                        let mut it = l.split_whitespace();
                        let _n: usize = it.next()?.parse().ok()?;
                        let _pos: usize = it.next()?.parse().ok()?;
                        let size: usize = it.next()?.parse().ok()?;
                        let kf: u8 = it.next()?.parse().ok()?;
                        let prio = if kf != 0 {
                            Priority::Idr
                        } else if size < 250_000 {
                            Priority::NonRef
                        } else {
                            Priority::Ref
                        };
                        Some(FrameSpec {
                            bytes: size.max(1316),
                            prio,
                        })
                    })
                    .collect();
                if !base.is_empty() {
                    return (0..total).map(|i| base[i % base.len()]).collect();
                }
            }
        }
    }

    // Realistic VBR 4K GOP: 1s GOP with 3.5x IDR keyframe, 1.15x P-frames, 0.55x B-frames.
    let avg_bytes = (avg_mbps * 1_000_000.0 / 8.0 / fps as f64) as usize;
    let gop = fps as usize;
    let mut out = Vec::with_capacity(total);
    for i in 0..total {
        let pos = i % gop;
        let (mult, prio) = if pos == 0 {
            (3.5, Priority::Idr)
        } else if pos.is_multiple_of(3) {
            (1.15, Priority::Ref)
        } else {
            (0.60, Priority::NonRef)
        };
        out.push(FrameSpec {
            bytes: ((avg_bytes as f64 * mult) as usize).max(1316),
            prio,
        });
    }
    out
}

struct VbrCase<'a> {
    label: &'a str,
    mode: DeliveryMode,
    fps: u64,
    rtt_ms: u64,
    jitter_ms: f64,
    latency_ms: u64,
    fwd_loss_pct: f64,
    rev_loss_pct: f64,
    burst_len: f64,
    max_bw_bps: u64,
    ring_slots: usize,
    trace: &'a [FrameSpec],
}

fn run_vbr_single_hop(c: &VbrCase<'_>, seed: u64) {
    let owd_us = c.rtt_ms * 500;
    let mut tx_cfg = SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        delivery_mode: c.mode,
        latency_us: c.latency_ms * 1_000,
        fec_mode: FecMode::Adaptive,
        fec_window: 64,
        max_bw_bps: c.max_bw_bps,
        pacer_quantum_us: 100,
        ring_slots: c.ring_slots,
        protect_critical_frames: true,
        ..SessionConfig::default()
    };
    let mut rx_cfg = tx_cfg.clone();
    rx_cfg.local_conn_id = 2;
    rx_cfg.peer_conn_id = 1;
    tx_cfg.local_conn_id = 1;

    let mut tx = Session::new(tx_cfg);
    let mut rx = Session::new(rx_cfg);
    tx.warm_up();
    rx.warm_up();
    tx.seed_rtt_us(c.rtt_ms * 1_000);
    rx.seed_rtt_us(c.rtt_ms * 1_000);

    let mut fwd = LossModel::new(seed ^ 0x1010, c.fwd_loss_pct, c.burst_len);
    let mut rev = LossModel::new(seed ^ 0x2020, c.rev_loss_pct, c.burst_len);
    let mut jrng = Rng(seed ^ 0x3030);
    let mut wire = BinaryHeap::<WirePkt>::new();
    let mut order = 0u64;
    let mut tx_buf = vec![0u8; MAX_DATAGRAM_LEN];

    let max_frame_bytes = c.trace.iter().map(|f| f.bytes).max().unwrap_or(1316);
    let frame_buf = vec![0x47u8; max_frame_bytes];

    let total_frames = c.trace.len() as u32;
    let secs = (total_frames as u64).div_ceil(c.fps);
    let end_us = secs * 1_000_000 + c.latency_ms * 1_000 + c.rtt_ms * 1_000 + 300_000;

    let mut now_us = 0u64;
    let mut next_frame_us = 0u64;
    let mut next_fid = 0u32;
    let mut enqueue_rejected = 0u32;
    let mut sent_at: HashMap<u32, (u64, u16, Priority)> = HashMap::new();
    let mut rx_done: HashMap<u32, (u16, u64)> = HashMap::new();

    while now_us <= end_us {
        if next_fid < total_frames && now_us >= next_frame_us {
            let spec = c.trace[next_fid as usize];
            if let Some(n) = tx.send_frame(now_us, next_fid, spec.prio, &frame_buf[..spec.bytes]) {
                sent_at.insert(next_fid, (now_us, n as u16, spec.prio));
            } else {
                enqueue_rejected += 1;
            }
            next_fid += 1;
            next_frame_us = (next_fid as u64 * 1_000_000) / c.fps;
        }

        while wire.peek().is_some_and(|p| p.arrive_us <= now_us) {
            let mut pkt = wire.pop().unwrap();
            if pkt.to_rx {
                rx.on_datagram(now_us, &mut pkt.data);
            } else {
                tx.on_datagram(now_us, &mut pkt.data);
            }
        }
        tx.on_timer(now_us);
        rx.on_timer(now_us);
        while let Some(fid) = rx.recv_packet_with(now_us, |m, _| m.frame_id) {
            let e = rx_done.entry(fid).or_insert((0, 0));
            e.0 += 1;
            e.1 = now_us;
        }
        while let Some((_, n)) = tx.poll_transmit(now_us, &mut tx_buf) {
            if !fwd.drop() {
                order += 1;
                let jit = if c.jitter_ms > 0.0 {
                    (jrng.next_normal() * c.jitter_ms * 1000.0)
                        .clamp(-(owd_us as f64 * 0.8), 40_000.0)
                } else {
                    0.0
                };
                wire.push(WirePkt {
                    arrive_us: (now_us as f64 + owd_us as f64 + jit).max(now_us as f64) as u64,
                    order,
                    to_rx: true,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }
        while let Some((_, n)) = rx.poll_transmit(now_us, &mut tx_buf) {
            if !rev.drop() {
                order += 1;
                let jit = if c.jitter_ms > 0.0 {
                    (jrng.next_normal() * c.jitter_ms * 1000.0)
                        .clamp(-(owd_us as f64 * 0.8), 40_000.0)
                } else {
                    0.0
                };
                wire.push(WirePkt {
                    arrive_us: (now_us as f64 + owd_us as f64 + jit).max(now_us as f64) as u64,
                    order,
                    to_rx: false,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }

        let mut next = end_us + 1;
        if next_fid < total_frames {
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

    let warmup = (c.fps / 2).max(12) as u32;
    let mut lost_total = 0u32;
    let mut lost_steady = 0u32;
    let mut lost_idr = 0u32;
    let mut lats = Vec::new();
    let mut ss_lats = Vec::new();
    for fid in 0..total_frames {
        let Some(&(t0, want, prio)) = sent_at.get(&fid) else {
            lost_total += 1;
            continue;
        };
        match rx_done.get(&fid) {
            Some(&(got, done)) if got == want => {
                let dt = done.saturating_sub(t0);
                lats.push(dt);
                if fid >= warmup {
                    ss_lats.push(dt);
                }
            }
            _ => {
                lost_total += 1;
                if fid >= warmup {
                    lost_steady += 1;
                }
                if prio == Priority::Idr {
                    lost_idr += 1;
                }
            }
        }
    }
    lats.sort_unstable();
    ss_lats.sort_unstable();
    let p50 = lats.get(lats.len() / 2).copied().unwrap_or(0) as f64 / 1000.0;
    let p99 = lats.get(lats.len() * 99 / 100).copied().unwrap_or(0) as f64 / 1000.0;
    let ss99 = ss_lats.get(ss_lats.len() * 99 / 100).copied().unwrap_or(0) as f64 / 1000.0;
    let st = tx.stats();
    let sr = rx.stats();
    let extra = st.pkts_rexmit + st.repairs_proactive_sent + st.repairs_coded_arq_sent;
    let ovh = 100.0 * extra as f64 / st.pkts_sent.max(1) as f64;
    println!(
        "{:<46} lost {:>2}({:>2}s/{:>1}I)/{:<3} rej {:>2} ovh {:>6.2}% (pro {:>5} carq {:>4} rxm {:>5} fec {:>5}) p50 {:>5.1} p99 {:>5.1} ss99 {:>5.1}ms",
        c.label,
        lost_total,
        lost_steady,
        lost_idr,
        total_frames,
        enqueue_rejected,
        ovh,
        st.repairs_proactive_sent,
        st.repairs_coded_arq_sent,
        st.pkts_rexmit,
        sr.pkts_fec_recovered,
        p50,
        p99,
        ss99
    );
}

fn run_vbr_two_hop(
    label: &str,
    loss1_pct: f64,
    loss2_pct: f64,
    burst_len: f64,
    fps: u64,
    trace: &[FrameSpec],
) {
    let owd1 = 35_000u64; // London -> NY (70ms RTT)
    let owd2 = 80_000u64; // NY -> Tokyo (160ms RTT) -> 115ms total OWD
    let mk = |l: u32, p: u32, lat_us: u64| SessionConfig {
        local_conn_id: l,
        peer_conn_id: p,
        ring_slots: 32_768,
        ..SessionConfig::mesh_video(lat_us)
    };
    let mut s1_tx = Session::new(mk(1, 2, 200_000));
    let mut s1_rx = Session::new(mk(2, 1, 200_000));
    let mut s2_tx = Session::new(mk(3, 4, 300_000));
    let mut s2_rx = Session::new(mk(4, 3, 300_000));
    for s in [&mut s1_tx, &mut s1_rx] {
        s.warm_up();
        s.seed_rtt_us(owd1 * 2);
    }
    for s in [&mut s2_tx, &mut s2_rx] {
        s.warm_up();
        s.seed_rtt_us(owd2 * 2);
    }

    let mut wire1 = BinaryHeap::<WirePkt>::new();
    let mut wire2 = BinaryHeap::<WirePkt>::new();
    let mut l1f = LossModel::new(0x1111, loss1_pct, burst_len);
    let mut l1r = LossModel::new(0x1112, loss1_pct, burst_len);
    let mut l2f = LossModel::new(0x2221, loss2_pct, burst_len);
    let mut l2r = LossModel::new(0x2222, loss2_pct, burst_len);

    let max_bytes = trace.iter().map(|f| f.bytes).max().unwrap_or(1316);
    let frame_buf = vec![0x47u8; max_bytes];
    let total_frames = trace.len() as u32;
    let secs = (total_frames as u64).div_ceil(fps);
    let end_us = secs * 1_000_000 + 800_000;

    let mut now_us = 0u64;
    let mut next_frame_us = 0u64;
    let mut next_fid = 0u32;
    let mut order = 0u64;
    let mut sent_at: HashMap<u32, (u64, u16)> = HashMap::new();
    let mut rx_done: HashMap<u32, (u16, u64)> = HashMap::new();
    let mut tx_buf = vec![0u8; MAX_DATAGRAM_LEN];

    while now_us <= end_us {
        if next_fid < total_frames && now_us >= next_frame_us {
            let spec = trace[next_fid as usize];
            if let Some(n) = s1_tx.send_frame(now_us, next_fid, spec.prio, &frame_buf[..spec.bytes])
            {
                sent_at.insert(next_fid, (now_us, n as u16));
            }
            next_fid += 1;
            next_frame_us = (next_fid as u64 * 1_000_000) / fps;
        }
        while wire1.peek().is_some_and(|p| p.arrive_us <= now_us) {
            let mut pkt = wire1.pop().unwrap();
            if pkt.to_rx {
                s1_rx.on_datagram(now_us, &mut pkt.data);
            } else {
                s1_tx.on_datagram(now_us, &mut pkt.data);
            }
        }
        while wire2.peek().is_some_and(|p| p.arrive_us <= now_us) {
            let mut pkt = wire2.pop().unwrap();
            if pkt.to_rx {
                s2_rx.on_datagram(now_us, &mut pkt.data);
            } else {
                s2_tx.on_datagram(now_us, &mut pkt.data);
            }
        }
        s1_tx.on_timer(now_us);
        s1_rx.on_timer(now_us);
        s2_tx.on_timer(now_us);
        s2_rx.on_timer(now_us);

        while s1_rx
            .recv_packet_with(now_us, |m, data| {
                let _ = s2_tx.send_unit(
                    now_us,
                    m.frame_id,
                    m.frag_idx,
                    m.frag_count,
                    m.priority,
                    data,
                );
            })
            .is_some()
        {}
        while s2_rx
            .recv_packet_with(now_us, |m, _| {
                let e = rx_done.entry(m.frame_id).or_insert((0, 0));
                e.0 += 1;
                e.1 = now_us;
            })
            .is_some()
        {}

        while let Some((_, n)) = s1_tx.poll_transmit(now_us, &mut tx_buf) {
            if !l1f.drop() {
                order += 1;
                wire1.push(WirePkt {
                    arrive_us: now_us + owd1,
                    order,
                    to_rx: true,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }
        while let Some((_, n)) = s1_rx.poll_transmit(now_us, &mut tx_buf) {
            if !l1r.drop() {
                order += 1;
                wire1.push(WirePkt {
                    arrive_us: now_us + owd1,
                    order,
                    to_rx: false,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }
        while let Some((_, n)) = s2_tx.poll_transmit(now_us, &mut tx_buf) {
            if !l2f.drop() {
                order += 1;
                wire2.push(WirePkt {
                    arrive_us: now_us + owd2,
                    order,
                    to_rx: true,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }
        while let Some((_, n)) = s2_rx.poll_transmit(now_us, &mut tx_buf) {
            if !l2r.drop() {
                order += 1;
                wire2.push(WirePkt {
                    arrive_us: now_us + owd2,
                    order,
                    to_rx: false,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }

        let mut next = end_us + 1;
        if next_fid < total_frames {
            next = next.min(next_frame_us);
        }
        if let Some(p) = wire1.peek() {
            next = next.min(p.arrive_us);
        }
        if let Some(p) = wire2.peek() {
            next = next.min(p.arrive_us);
        }
        for s in [&s1_tx, &s1_rx, &s2_tx, &s2_rx] {
            if let Some(t) = s.next_timeout_us(now_us) {
                next = next.min(t);
            }
        }
        now_us = if next <= now_us { now_us + 1 } else { next };
    }

    let warmup = (fps / 2).max(12) as u32;
    let mut lost = 0u32;
    let mut ss_lost = 0u32;
    let mut lats = Vec::new();
    let mut ss_lats = Vec::new();
    let mut worst_fids: Vec<(u64, u32)> = Vec::new();
    for fid in 0..total_frames {
        let Some(&(t0, want)) = sent_at.get(&fid) else {
            lost += 1;
            continue;
        };
        match rx_done.get(&fid) {
            Some(&(got, done)) if got == want => {
                let dt = done.saturating_sub(t0);
                lats.push(dt);
                worst_fids.push((dt, fid));
                if fid >= warmup {
                    ss_lats.push(dt);
                }
            }
            _ => {
                lost += 1;
                if fid >= warmup {
                    ss_lost += 1;
                }
            }
        }
    }
    lats.sort_unstable();
    ss_lats.sort_unstable();
    worst_fids.sort_unstable();
    let top3: Vec<String> = worst_fids
        .iter()
        .rev()
        .take(3)
        .map(|&(dt, f)| format!("f{f}:{:.1}ms", dt as f64 / 1000.0))
        .collect();
    let p50 = lats.get(lats.len() / 2).copied().unwrap_or(0) as f64 / 1000.0;
    let p99 = lats.get(lats.len() * 99 / 100).copied().unwrap_or(0) as f64 / 1000.0;
    let ss99 = ss_lats.get(ss_lats.len() * 99 / 100).copied().unwrap_or(0) as f64 / 1000.0;
    let st1 = s1_tx.stats();
    let st2 = s2_tx.stats();
    let ovh1 = 100.0
        * (st1.pkts_rexmit + st1.repairs_proactive_sent + st1.repairs_coded_arq_sent) as f64
        / st1.pkts_sent.max(1) as f64;
    let ovh2 = 100.0
        * (st2.pkts_rexmit + st2.repairs_proactive_sent + st2.repairs_coded_arq_sent) as f64
        / st2.pkts_sent.max(1) as f64;
    println!(
        "{:<46} lost {:>2}({:>2}s)/{:<3} ovh {:>5.2}%/{:>5.2}%  p50 {:>5.1} p99 {:>5.1} ss99 {:>5.1}ms  top3=[{}]",
        label,
        lost,
        ss_lost,
        total_frames,
        ovh1,
        ovh2,
        p50,
        p99,
        ss99,
        top3.join(", ")
    );
}

#[test]
#[ignore]
fn vbr_4k_stress_matrix() {
    let idx24 = std::env::var("WAVEY_4K24_IDX").ok();
    let idx60 = std::env::var("WAVEY_4K60_IDX").ok();
    let trace_24_155 = load_or_synth_trace(idx24.as_deref(), 24, 155.0, 6);
    let trace_60_156 = load_or_synth_trace(idx60.as_deref(), 60, 156.0, 5);
    let trace_60_324 = load_or_synth_trace(None, 60, 324.0, 4);

    println!(
        "\n================ 1. REAL 4K24 VBR 155M (3.0MB IDRs, 70KB-3MB frames) ================"
    );
    let cases_24 = [
        VbrCase {
            label: "4K24 VBR 155M · Clean WAN 70ms Immed (4G)",
            mode: DeliveryMode::Immediate,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Clean WAN 70ms TSBPD (4G)",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Clean WAN 70ms TSBPD (500M)",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            max_bw_bps: 62_500_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Jitter ±5ms 0% 70/105ms",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 5.0,
            latency_ms: 105,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Jitter ±5ms 1% 30/90ms",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 30,
            jitter_ms: 5.0,
            latency_ms: 90,
            fwd_loss_pct: 1.0,
            rev_loss_pct: 1.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Tight 1.5x 70/105ms · 1%",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 1.0,
            rev_loss_pct: 1.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Tight 1.5x 70/105ms · 5%",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Tight 1.5x (500M cap) · 5%",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            max_bw_bps: 62_500_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Tight 1.5x 70/105ms · 15%",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 15.0,
            rev_loss_pct: 15.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Tight 1.5x · 5% GE-4",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 4.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Tight 1.5x · 5% GE-8",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 8.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Immed 70/105ms · 1%",
            mode: DeliveryMode::Immediate,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 1.0,
            rev_loss_pct: 1.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Immed 70/105ms · 5%",
            mode: DeliveryMode::Immediate,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Immed 70/105ms · 2% GE-4",
            mode: DeliveryMode::Immediate,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 2.0,
            rev_loss_pct: 2.0,
            burst_len: 4.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Relaxed 2.5x 70/175 · 5%",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 175,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
        VbrCase {
            label: "4K24 VBR 155M · Relaxed 2.5x · 5% GE-4",
            mode: DeliveryMode::Tsbpd,
            fps: 24,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 175,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 4.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_24_155,
        },
    ];
    for c in &cases_24 {
        run_vbr_single_hop(c, 0x4B24_0001);
    }

    println!("\n================ 2. REAL 4K60 VBR 156M & 324M (16.67ms cadence!) ================");
    let cases_60 = [
        VbrCase {
            label: "4K60 VBR 156M · Clean WAN 70ms Immed",
            mode: DeliveryMode::Immediate,
            fps: 60,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_60_156,
        },
        VbrCase {
            label: "4K60 VBR 156M · Tight 1.5x 70/105ms · 1%",
            mode: DeliveryMode::Tsbpd,
            fps: 60,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 1.0,
            rev_loss_pct: 1.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_60_156,
        },
        VbrCase {
            label: "4K60 VBR 156M · Tight 1.5x 70/105ms · 5%",
            mode: DeliveryMode::Tsbpd,
            fps: 60,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_60_156,
        },
        VbrCase {
            label: "4K60 VBR 156M · Immed 70/105ms · 5%",
            mode: DeliveryMode::Immediate,
            fps: 60,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_60_156,
        },
        VbrCase {
            label: "4K60 VBR 156M · Tight 1.5x · 5% GE-4",
            mode: DeliveryMode::Tsbpd,
            fps: 60,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 4.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_60_156,
        },
        VbrCase {
            label: "4K60 VBR 156M · Jitter ±5ms 1% 30/90ms",
            mode: DeliveryMode::Tsbpd,
            fps: 60,
            rtt_ms: 30,
            jitter_ms: 5.0,
            latency_ms: 90,
            fwd_loss_pct: 1.0,
            rev_loss_pct: 1.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_60_156,
        },
        VbrCase {
            label: "4K60 VBR 324M · Clean LAN 1ms Immed",
            mode: DeliveryMode::Immediate,
            fps: 60,
            rtt_ms: 1,
            jitter_ms: 0.0,
            latency_ms: 40,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_60_324,
        },
        VbrCase {
            label: "4K60 VBR 324M · Tight 1.5x 30/45ms · 5%",
            mode: DeliveryMode::Tsbpd,
            fps: 60,
            rtt_ms: 30,
            jitter_ms: 0.0,
            latency_ms: 45,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_60_324,
        },
        VbrCase {
            label: "4K60 VBR 324M · Relaxed 2.5x 30/75ms · 5%",
            mode: DeliveryMode::Tsbpd,
            fps: 60,
            rtt_ms: 30,
            jitter_ms: 0.0,
            latency_ms: 75,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            max_bw_bps: 500_000_000,
            ring_slots: 32_768,
            trace: &trace_60_324,
        },
    ];
    for c in &cases_60 {
        run_vbr_single_hop(c, 0x4B60_0002);
    }

    println!("\n================ 3. 2-HOP CUT-THROUGH 4K VBR (London->NY->Tokyo, 115ms OWD) ================");
    run_vbr_two_hop(
        "2-Hop 4K24 VBR 155M · 0% + 0% clean",
        0.0,
        0.0,
        1.0,
        24,
        &trace_24_155,
    );
    run_vbr_two_hop(
        "2-Hop 4K24 VBR 155M · 1% + 1%",
        1.0,
        1.0,
        1.0,
        24,
        &trace_24_155,
    );
    run_vbr_two_hop(
        "2-Hop 4K24 VBR 155M · 5% + 5%",
        5.0,
        5.0,
        1.0,
        24,
        &trace_24_155,
    );
    run_vbr_two_hop(
        "2-Hop 4K24 VBR 155M · 2% GE-4 + 2% GE-4",
        2.0,
        2.0,
        4.0,
        24,
        &trace_24_155,
    );
    run_vbr_two_hop(
        "2-Hop 4K60 VBR 156M · 1% + 1%",
        1.0,
        1.0,
        1.0,
        60,
        &trace_60_156,
    );
}

#[test]
#[ignore]
fn diag_ge_and_jitter() {
    // 10-seed statistical evaluation of bursty GE-4 / GE-8 & 0%-loss jitter steady-state overhead.
    let trace_cbr: Vec<FrameSpec> = (0..144)
        .map(|i| FrameSpec {
            bytes: (152_000_000.0 / 8.0 / 24.0) as usize,
            prio: if i % 24 == 0 {
                Priority::Idr
            } else {
                Priority::Ref
            },
        })
        .collect();

    for &(label, lat_ms, pct, burst) in &[
        ("Tight 1.5x 70/105ms · 2% GE-4", 105u64, 2.0f64, 4.0f64),
        ("Tight 1.5x 70/105ms · 5% GE-4", 105, 5.0, 4.0),
        ("Tight 1.5x 70/105ms · 5% GE-8", 105, 5.0, 8.0),
        ("Relaxed 2.5x 70/175ms · 5% GE-4", 175, 5.0, 4.0),
    ] {
        let mut tot_lost = 0u32;
        let mut tot_steady = 0u32;
        let mut tot_ovh = 0.0f64;
        let mut tot_pro = 0u64;
        let mut tot_carq = 0u64;
        let mut tot_rxm = 0u64;
        let mut per_seed = Vec::new();
        for s in 0..10u64 {
            let seed = 0xBEEF_0002 ^ (s.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let owd_us = 35_000u64;
            let mut tx = Session::new(SessionConfig {
                local_conn_id: 1,
                peer_conn_id: 2,
                delivery_mode: DeliveryMode::Tsbpd,
                latency_us: lat_ms * 1_000,
                fec_mode: FecMode::Adaptive,
                fec_window: 64,
                max_bw_bps: 500_000_000,
                pacer_quantum_us: 100,
                ring_slots: 32_768,
                protect_critical_frames: true,
                ..SessionConfig::default()
            });
            let mut rx = Session::new(SessionConfig {
                local_conn_id: 2,
                peer_conn_id: 1,
                delivery_mode: DeliveryMode::Tsbpd,
                latency_us: lat_ms * 1_000,
                fec_mode: FecMode::Adaptive,
                fec_window: 64,
                max_bw_bps: 500_000_000,
                pacer_quantum_us: 100,
                ring_slots: 32_768,
                protect_critical_frames: true,
                ..SessionConfig::default()
            });
            tx.warm_up();
            rx.warm_up();
            tx.seed_rtt_us(70_000);
            rx.seed_rtt_us(70_000);
            let mut fwd = LossModel::new(seed ^ 0x1010, pct, burst);
            let mut rev = LossModel::new(seed ^ 0x2020, pct, burst);
            let mut wire = BinaryHeap::<WirePkt>::new();
            let mut order = 0u64;
            let mut tx_buf = vec![0u8; MAX_DATAGRAM_LEN];
            let frame_buf = vec![0x47u8; trace_cbr[0].bytes];
            let end_us = 6_400_000u64;
            let mut now_us = 0u64;
            let mut next_frame_us = 0u64;
            let mut next_fid = 0u32;
            let mut sent_at: HashMap<u32, u16> = HashMap::new();
            let mut rx_done: HashMap<u32, u16> = HashMap::new();
            while now_us <= end_us {
                if (next_fid as usize) < trace_cbr.len() && now_us >= next_frame_us {
                    let n = tx
                        .send_frame(
                            now_us,
                            next_fid,
                            trace_cbr[next_fid as usize].prio,
                            &frame_buf,
                        )
                        .unwrap();
                    sent_at.insert(next_fid, n as u16);
                    next_fid += 1;
                    next_frame_us = (next_fid as u64 * 1_000_000) / 24;
                }
                while wire.peek().is_some_and(|p| p.arrive_us <= now_us) {
                    let mut pkt = wire.pop().unwrap();
                    if pkt.to_rx {
                        rx.on_datagram(now_us, &mut pkt.data);
                    } else {
                        tx.on_datagram(now_us, &mut pkt.data);
                    }
                }
                tx.on_timer(now_us);
                rx.on_timer(now_us);
                while let Some(fid) = rx.recv_packet_with(now_us, |m, _| m.frame_id) {
                    *rx_done.entry(fid).or_insert(0) += 1;
                }
                while let Some((_, n)) = tx.poll_transmit(now_us, &mut tx_buf) {
                    if !fwd.drop() {
                        order += 1;
                        wire.push(WirePkt {
                            arrive_us: now_us + owd_us,
                            order,
                            to_rx: true,
                            data: tx_buf[..n].to_vec(),
                        });
                    }
                }
                while let Some((_, n)) = rx.poll_transmit(now_us, &mut tx_buf) {
                    if !rev.drop() {
                        order += 1;
                        wire.push(WirePkt {
                            arrive_us: now_us + owd_us,
                            order,
                            to_rx: false,
                            data: tx_buf[..n].to_vec(),
                        });
                    }
                }
                let mut next = end_us + 1;
                if (next_fid as usize) < trace_cbr.len() {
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
            let mut lost = 0u32;
            let mut steady = 0u32;
            for fid in 0..trace_cbr.len() as u32 {
                if rx_done.get(&fid).copied().unwrap_or(0) != sent_at[&fid] {
                    lost += 1;
                    if fid >= 12 {
                        steady += 1;
                    }
                }
            }
            let st = tx.stats();
            let extra = st.pkts_rexmit + st.repairs_proactive_sent + st.repairs_coded_arq_sent;
            let ovh = 100.0 * extra as f64 / st.pkts_sent.max(1) as f64;
            tot_lost += lost;
            tot_steady += steady;
            tot_ovh += ovh;
            tot_pro += st.repairs_proactive_sent;
            tot_carq += st.repairs_coded_arq_sent;
            tot_rxm += st.pkts_rexmit;
            per_seed.push(format!("{lost}({steady}s)"));
        }
        println!(
            "{:<34} 10-seed avg lost {:.2} ({:.2}s)/144  ovh {:>5.2}% (pro {:>5} carq {:>4} rxm {:>4})  seeds=[{}]",
            label,
            tot_lost as f64 / 10.0,
            tot_steady as f64 / 10.0,
            tot_ovh / 10.0,
            tot_pro / 10,
            tot_carq / 10,
            tot_rxm / 10,
            per_seed.join(",")
        );
    }
}
