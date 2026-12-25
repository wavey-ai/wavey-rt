//! Comprehensive multi-regime local stress & benchmark matrix for `wavey-rt`.
//!
//! Exercises stable, jittery, light/moderate/extreme loss, burst loss,
//! outages, ultra-tight/tight/relaxed latency budgets, Immediate/Tsbpd/Auto
//! modes, audio + 4K video, 2-hop relays, and dynamic clean<->lossy
//! transitions, reporting exact recovery, latency (p50/p99/max), and overhead
//! breakdown (proactive FEC, coded ARQ, direct rexmit, control).

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::time::Instant;
use wavey_rt_core::fec::{encode_repair, FecDecoder, SourceMeta, MAX_SYMBOL_LEN};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{DeliveryMode, FecMode, Priority, Session, SessionConfig};

#[derive(Clone)]
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Approximate normal N(0, 1) via Irwin-Hall (sum of 6 uniforms - 3, scaled).
    fn normal(&mut self) -> f64 {
        let mut s = 0.0;
        for _ in 0..6 {
            s += self.unit();
        }
        (s - 3.0) * std::f64::consts::SQRT_2
    }
}

struct LossModel {
    rng: Rng,
    p_loss: f64,
    burst_len: f64,
    in_burst: bool,
}

impl LossModel {
    fn new(seed: u64, loss_pct: f64, burst_len: f64) -> Self {
        Self {
            rng: Rng(seed),
            p_loss: loss_pct / 100.0,
            burst_len: burst_len.max(1.0),
            in_burst: false,
        }
    }

    fn set_loss(&mut self, loss_pct: f64, burst_len: f64) {
        self.p_loss = loss_pct / 100.0;
        self.burst_len = burst_len.max(1.0);
        if self.p_loss <= 0.0 {
            self.in_burst = false;
        }
    }

    fn drop(&mut self) -> bool {
        if self.p_loss <= 0.0 {
            return false;
        }
        if self.burst_len <= 1.0 {
            return self.rng.unit() < self.p_loss;
        }
        let p_leave = 1.0 / self.burst_len;
        let p_enter = (self.p_loss * p_leave) / (1.0 - self.p_loss).max(1e-6);
        if self.in_burst {
            if self.rng.unit() < p_leave {
                self.in_burst = false;
            }
        } else if self.rng.unit() < p_enter {
            self.in_burst = true;
        }
        self.in_burst
    }
}

#[derive(Eq, PartialEq)]
struct WirePkt {
    arrive_us: u64,
    order: u64,
    to_rx: bool,
    data: Vec<u8>,
}

impl Ord for WirePkt {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .arrive_us
            .cmp(&self.arrive_us)
            .then_with(|| other.order.cmp(&self.order))
    }
}
impl PartialOrd for WirePkt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Copy)]
struct VideoScenario {
    label: &'static str,
    mode: DeliveryMode,
    rtt_ms: u64,
    jitter_ms: f64, // 1-sigma per-direction jitter (allows reordering!)
    latency_ms: u64,
    fwd_loss_pct: f64,
    rev_loss_pct: f64,
    burst_len: f64,
    rate_mbps: f64,
    secs: u64,
    fec_window: u16,
    max_bw_bps: u64,
    pacer_quantum_us: u64,
}

#[derive(Debug)]
struct VideoResult {
    frames_total: u64,
    frames_lost: u64,
    steady_lost: u64,
    pro_fec: u64,
    carq: u64,
    rexmit: u64,
    fec_rec: u64,
    ovh_pct: f64,
    p50_ms: f64,
    p99_ms: f64,
    steady_p99_ms: f64,
}

fn jitter_delay(rng: &mut Rng, base_owd_us: u64, jitter_ms: f64) -> u64 {
    if jitter_ms <= 0.0 {
        return base_owd_us;
    }
    let delta =
        (rng.normal() * jitter_ms * 1000.0).clamp(-(base_owd_us as f64 * 0.8), jitter_ms * 4000.0);
    (base_owd_us as f64 + delta).max(100.0) as u64
}

fn run_video(sc: &VideoScenario, seed: u64) -> VideoResult {
    let base_cfg = SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        latency_us: sc.latency_ms * 1_000,
        max_payload: 1316,
        max_bw_bps: sc.max_bw_bps,
        pacer_quantum_us: sc.pacer_quantum_us,
        ring_slots: 32_768,
        delivery_mode: sc.mode,
        fec_mode: FecMode::Adaptive,
        fec_window: sc.fec_window,
        protect_critical_frames: true,
        ..SessionConfig::default()
    };
    let tx_cfg = base_cfg.clone();
    let mut rx_cfg = base_cfg;
    rx_cfg.local_conn_id = 2;
    rx_cfg.peer_conn_id = 1;

    let mut tx = Session::new(tx_cfg);
    let mut rx = Session::new(rx_cfg);
    tx.warm_up();
    rx.warm_up();
    tx.seed_rtt_us(sc.rtt_ms * 1_000);
    rx.seed_rtt_us(sc.rtt_ms * 1_000);

    let owd_us = (sc.rtt_ms * 1_000) / 2;
    let frame_interval_us = 41_667u64;
    let frame_bytes = ((sc.rate_mbps * 1_000_000.0 / 8.0) / 24.0).round() as usize;
    let total_frames = sc.secs * 24;
    let end_us =
        total_frames * frame_interval_us + sc.latency_ms * 1_000 + sc.rtt_ms * 2_000 + 250_000;

    let mut wire = BinaryHeap::<WirePkt>::new();
    let mut order = 0u64;
    let mut fwd_loss = LossModel::new(seed ^ 0x1111, sc.fwd_loss_pct, sc.burst_len);
    let mut rev_loss = LossModel::new(seed ^ 0x2222, sc.rev_loss_pct, sc.burst_len);
    let mut jrng = Rng(seed ^ 0x3333);

    let mut next_fid = 0u32;
    let mut next_frame_us = 0u64;
    let payload = vec![0x47u8; frame_bytes];
    let mut tx_buf = vec![0u8; MAX_DATAGRAM_LEN];
    let mut sent_at: HashMap<u32, (u64, u16)> = HashMap::new();
    let mut rx_done: HashMap<u32, (u16, u64)> = HashMap::new();

    let mut now_us = 0u64;
    while now_us <= end_us {
        while (next_fid as u64) < total_frames && next_frame_us <= now_us {
            let prio = if next_fid.is_multiple_of(24) {
                Priority::Idr
            } else {
                Priority::Ref
            };
            let frags = tx.send_frame(now_us, next_fid, prio, &payload).unwrap();
            sent_at.insert(next_fid, (now_us, frags as u16));
            next_fid += 1;
            next_frame_us = (next_fid as u64) * frame_interval_us;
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
            if !fwd_loss.drop() {
                order += 1;
                let d = jitter_delay(&mut jrng, owd_us, sc.jitter_ms);
                wire.push(WirePkt {
                    arrive_us: now_us + d,
                    order,
                    to_rx: true,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }
        while let Some((_, n)) = rx.poll_transmit(now_us, &mut tx_buf) {
            if !rev_loss.drop() {
                order += 1;
                let d = jitter_delay(&mut jrng, owd_us, sc.jitter_ms);
                wire.push(WirePkt {
                    arrive_us: now_us + d,
                    order,
                    to_rx: false,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }
        let mut next = end_us + 1;
        if (next_fid as u64) < total_frames {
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

    let cold_frames = ((sc.rtt_ms * 2) / 41 + 2).max(4) as u32;
    let mut lats = Vec::with_capacity(total_frames as usize);
    let mut steady_lats = Vec::with_capacity(total_frames as usize);
    let mut lost = 0u64;
    let mut steady_lost = 0u64;
    for fid in 0..total_frames as u32 {
        let (t0, want) = sent_at[&fid];
        match rx_done.get(&fid) {
            Some(&(got, done)) if got == want => {
                let lat = done.saturating_sub(t0);
                lats.push(lat);
                if fid >= cold_frames {
                    steady_lats.push(lat);
                }
            }
            _ => {
                lost += 1;
                if fid >= cold_frames {
                    steady_lost += 1;
                }
            }
        }
    }
    lats.sort_unstable();
    steady_lats.sort_unstable();
    let p50 = lats.get(lats.len() / 2).copied().unwrap_or(0) as f64 / 1000.0;
    let p99 = lats.get(lats.len() * 99 / 100).copied().unwrap_or(0) as f64 / 1000.0;
    let steady_p99 = steady_lats
        .get(steady_lats.len() * 99 / 100)
        .copied()
        .unwrap_or(0) as f64
        / 1000.0;
    let st = tx.stats();
    let sr = rx.stats();
    let extra = st.pkts_rexmit + st.repairs_proactive_sent + st.repairs_coded_arq_sent;
    VideoResult {
        frames_total: total_frames,
        frames_lost: lost,
        steady_lost,
        pro_fec: st.repairs_proactive_sent,
        carq: st.repairs_coded_arq_sent,
        rexmit: st.pkts_rexmit,
        fec_rec: sr.pkts_fec_recovered,
        ovh_pct: 100.0 * extra as f64 / st.pkts_sent.max(1) as f64,
        p50_ms: p50,
        p99_ms: p99,
        steady_p99_ms: steady_p99,
    }
}

#[derive(Clone, Copy)]
struct AudioScenario {
    label: &'static str,
    rtt_ms: u64,
    jitter_ms: f64,
    loss_pct: f64,
    burst_len: f64,
    interval_us: u64,
    payload_bytes: usize,
    secs: u64,
    max_recovery_ms: u64,
}

fn run_audio(c: &AudioScenario, seed: u64) {
    let owd_us = c.rtt_ms * 500;
    let mut tx_cfg = SessionConfig::mesh_audio(c.max_recovery_ms * 1_000);
    tx_cfg.local_conn_id = 1;
    tx_cfg.peer_conn_id = 2;
    let mut rx_cfg = SessionConfig::mesh_audio(c.max_recovery_ms * 1_000);
    rx_cfg.local_conn_id = 2;
    rx_cfg.peer_conn_id = 1;

    let mut tx = Session::new(tx_cfg);
    let mut rx = Session::new(rx_cfg);
    tx.warm_up();
    rx.warm_up();
    tx.seed_rtt_us(c.rtt_ms * 1_000);
    rx.seed_rtt_us(c.rtt_ms * 1_000);

    let mut wire = BinaryHeap::<WirePkt>::new();
    let mut fwd = LossModel::new(seed ^ 0xA11D_0001, c.loss_pct, c.burst_len);
    let mut rev = LossModel::new(seed ^ 0xA11D_0002, c.loss_pct, c.burst_len);
    let mut jrng = Rng(seed ^ 0xA11D_0003);
    let payload = vec![0x5Au8; c.payload_bytes];
    let total_pkts = c.secs * 1_000_000 / c.interval_us;
    let end_us = c.secs * 1_000_000 + c.max_recovery_ms * 1_000 + c.rtt_ms * 1_000 + 20_000;

    let mut now_us = 0u64;
    let mut next_pkt_us = 0u64;
    let mut next_fid = 0u32;
    let mut order = 0u64;
    let mut sent_at: HashMap<u32, u64> = HashMap::new();
    let mut lats_us: Vec<u64> = Vec::with_capacity(total_pkts as usize);
    let mut tx_buf = vec![0u8; MAX_DATAGRAM_LEN];

    while now_us <= end_us {
        if (next_fid as u64) < total_pkts && now_us >= next_pkt_us {
            tx.send_unit(now_us, next_fid, 0, 1, Priority::Audio, &payload)
                .unwrap();
            sent_at.insert(next_fid, now_us);
            next_fid += 1;
            next_pkt_us += c.interval_us;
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
        while rx
            .recv_packet_with(now_us, |m, _| {
                if let Some(t0) = sent_at.remove(&m.frame_id) {
                    lats_us.push(now_us.saturating_sub(t0));
                }
            })
            .is_some()
        {}
        while let Some((_, n)) = tx.poll_transmit(now_us, &mut tx_buf) {
            if !fwd.drop() {
                order += 1;
                let d = jitter_delay(&mut jrng, owd_us, c.jitter_ms);
                wire.push(WirePkt {
                    arrive_us: now_us + d,
                    order,
                    to_rx: true,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }
        while let Some((_, n)) = rx.poll_transmit(now_us, &mut tx_buf) {
            if !rev.drop() {
                order += 1;
                let d = jitter_delay(&mut jrng, owd_us, c.jitter_ms);
                wire.push(WirePkt {
                    arrive_us: now_us + d,
                    order,
                    to_rx: false,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }
        let mut next = end_us + 1;
        if (next_fid as u64) < total_pkts {
            next = next.min(next_pkt_us);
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

    let lost = total_pkts.saturating_sub(lats_us.len() as u64);
    lats_us.sort_unstable();
    let p50 = lats_us.get(lats_us.len() / 2).copied().unwrap_or(0) as f64 / 1000.0;
    let p99 = lats_us.get(lats_us.len() * 99 / 100).copied().unwrap_or(0) as f64 / 1000.0;
    let max = lats_us.last().copied().unwrap_or(0) as f64 / 1000.0;
    let st = tx.stats();
    let sr = rx.stats();
    let extra = st.pkts_rexmit + st.repairs_proactive_sent + st.repairs_coded_arq_sent;
    let ovh = 100.0 * extra as f64 / st.pkts_sent.max(1) as f64;
    println!(
        "{:<46} lost {:>4}/{:<5} ovh {:>6.2}% (pro {:>4} carq {:>3} rxm {:>4} fec {:>4}) p50 {:>6.2} p99 {:>6.2} max {:>6.2} ms",
        c.label,
        lost,
        total_pkts,
        ovh,
        st.repairs_proactive_sent,
        st.repairs_coded_arq_sent,
        st.pkts_rexmit,
        sr.pkts_fec_recovered,
        p50,
        p99,
        max
    );
}

fn run_transition(label: &str, mode: DeliveryMode, rtt_ms: u64, latency_ms: u64, is_audio: bool) {
    let owd_us = rtt_ms * 500;
    let mut cfg = if is_audio {
        SessionConfig::mesh_audio(latency_ms * 1_000)
    } else {
        SessionConfig {
            delivery_mode: mode,
            latency_us: latency_ms * 1_000,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
            ring_slots: 32_768,
            ..SessionConfig::default()
        }
    };
    cfg.local_conn_id = 1;
    cfg.peer_conn_id = 2;
    let mut rx_cfg = cfg.clone();
    rx_cfg.local_conn_id = 2;
    rx_cfg.peer_conn_id = 1;

    let mut tx = Session::new(cfg);
    let mut rx = Session::new(rx_cfg);
    tx.warm_up();
    rx.warm_up();
    tx.seed_rtt_us(rtt_ms * 1_000);
    rx.seed_rtt_us(rtt_ms * 1_000);

    // Phases: [0..2s) clean, [2..6s) 10% loss (audio 5%), [6..12s) clean
    let loss_peak = if is_audio { 5.0 } else { 10.0 };
    let mut fwd = LossModel::new(0x7777, 0.0, 1.0);
    let mut rev = LossModel::new(0x8888, 0.0, 1.0);
    let mut wire = BinaryHeap::<WirePkt>::new();
    let mut order = 0u64;
    let mut tx_buf = vec![0u8; MAX_DATAGRAM_LEN];

    let interval_us = if is_audio { 1_000u64 } else { 41_667u64 };
    let payload = if is_audio {
        vec![0xAAu8; 80]
    } else {
        vec![0x47u8; (80_000_000.0 / 8.0 / 24.0) as usize]
    };
    let total_objs = 12_000_000 / interval_us;
    let end_us = 12_500_000u64;

    let mut now_us = 0u64;
    let mut next_obj_us = 0u64;
    let mut next_fid = 0u32;
    let mut sent_at: HashMap<u32, (u64, u16)> = HashMap::new();
    let mut rx_done: HashMap<u32, (u16, u64)> = HashMap::new();

    // Per-second snapshots of proactive repairs & latency
    let mut sec_pro_prev = 0u64;
    let mut sec_sent_prev = 0u64;
    let mut next_snap_us = 1_000_000u64;
    let mut phase = 0u8;
    let mut clean_tail_ovh = Vec::new();

    while now_us <= end_us {
        let new_phase = if now_us < 2_000_000 {
            0
        } else if now_us < 6_000_000 {
            1
        } else {
            2
        };
        if new_phase != phase {
            phase = new_phase;
            let p = if phase == 1 { loss_peak } else { 0.0 };
            fwd.set_loss(p, 1.0);
            rev.set_loss(p, 1.0);
        }

        if now_us >= next_snap_us {
            let st = tx.stats();
            let d_pro = st.repairs_proactive_sent - sec_pro_prev;
            let d_sent = (st.pkts_sent - sec_sent_prev).max(1);
            let sec = next_snap_us / 1_000_000;
            if (7..=12).contains(&sec) {
                clean_tail_ovh.push(100.0 * d_pro as f64 / d_sent as f64);
            }
            sec_pro_prev = st.repairs_proactive_sent;
            sec_sent_prev = st.pkts_sent;
            next_snap_us += 1_000_000;
        }

        while (next_fid as u64) < total_objs && next_obj_us <= now_us {
            let prio = if is_audio {
                Priority::Audio
            } else if next_fid.is_multiple_of(24) {
                Priority::Idr
            } else {
                Priority::Ref
            };
            let n = if is_audio {
                tx.send_unit(now_us, next_fid, 0, 1, prio, &payload)
                    .unwrap();
                1
            } else {
                tx.send_frame(now_us, next_fid, prio, &payload).unwrap()
            };
            sent_at.insert(next_fid, (now_us, n as u16));
            next_fid += 1;
            next_obj_us = (next_fid as u64) * interval_us;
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
        if (next_fid as u64) < total_objs {
            next = next.min(next_obj_us);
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

    // Score each phase separately: phase 0 (0-2s), phase 1 (2-6s), phase 2 (8-12s settled clean)
    let mut phase_lost = [0u64; 3];
    let mut phase_lats: [Vec<u64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for fid in 0..total_objs as u32 {
        let (t0, want) = sent_at[&fid];
        let p = if t0 < 2_000_000 {
            0
        } else if t0 < 6_000_000 {
            1
        } else if t0 >= 8_000_000 {
            2
        } else {
            continue;
        };
        match rx_done.get(&fid) {
            Some(&(got, done)) if got == want => phase_lats[p].push(done.saturating_sub(t0)),
            _ => phase_lost[p] += 1,
        }
    }
    let p99 = |v: &mut Vec<u64>| {
        v.sort_unstable();
        v.get(v.len() * 99 / 100).copied().unwrap_or(0) as f64 / 1000.0
    };
    let tail_str: Vec<String> = clean_tail_ovh.iter().map(|x| format!("{x:.1}%")).collect();
    println!(
        "{:<42} lost(c/L/c2) {:>2}/{:>3}/{:>2}  p99(c/L/c2) {:>5.1}/{:>5.1}/{:>5.1}ms  pro-FEC s7..s12: [{}]",
        label,
        phase_lost[0],
        phase_lost[1],
        phase_lost[2],
        p99(&mut phase_lats[0]),
        p99(&mut phase_lats[1]),
        p99(&mut phase_lats[2]),
        tail_str.join(", ")
    );
}

#[test]
#[ignore]
fn full_stress_matrix() {
    println!("\n================ 1. STABLE, JITTER & REORDERING (VIDEO 4K) ================");
    let stable_cases = [
        VideoScenario {
            label: "Clean LAN 1ms · Immediate · 160M",
            mode: DeliveryMode::Immediate,
            rtt_ms: 1,
            jitter_ms: 0.0,
            latency_ms: 40,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            rate_mbps: 160.0,
            secs: 4,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Clean WAN 70ms · Immediate · 152M",
            mode: DeliveryMode::Immediate,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 4,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Clean WAN 70ms · Auto · 152M",
            mode: DeliveryMode::Auto,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 4,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Clean WAN 70ms · TSBPD · 152M",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 4,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Jitter ±5ms 0% · TSBPD 70ms/105ms 152M",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 5.0,
            latency_ms: 105,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 5,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Jitter ±5ms 0% · Auto 70ms/105ms 152M",
            mode: DeliveryMode::Auto,
            rtt_ms: 70,
            jitter_ms: 5.0,
            latency_ms: 105,
            fwd_loss_pct: 0.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 5,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Jitter ±5ms 1% (Set E) · TSBPD 30/90ms",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 30,
            jitter_ms: 5.0,
            latency_ms: 90,
            fwd_loss_pct: 1.0,
            rev_loss_pct: 1.0,
            burst_len: 1.0,
            rate_mbps: 160.0,
            secs: 5,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Jitter ±5ms 5% · TSBPD 70ms/105ms 152M",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 5.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 5,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
    ];
    for c in &stable_cases {
        let r = run_video(c, 0xCAFE_0001);
        println!(
            "{:<42} lost {:>2}({:>2})/{:<3} ovh {:>6.2}% (pro {:>5} carq {:>4} rxm {:>5} fec {:>5}) p50 {:>5.1} p99 {:>5.1} ss99 {:>5.1} ms",
            c.label, r.frames_lost, r.steady_lost, r.frames_total, r.ovh_pct, r.pro_fec, r.carq, r.rexmit, r.fec_rec, r.p50_ms, r.p99_ms, r.steady_p99_ms
        );
    }

    println!(
        "\n================ 2. LOSSY VIDEO: ULTRA-TIGHT, TIGHT, RELAXED & EXTREME ================"
    );
    let lossy_cases = [
        VideoScenario {
            label: "Ultra-tight 1.0x 70/70ms · 1% · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 70,
            fwd_loss_pct: 1.0,
            rev_loss_pct: 1.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Ultra-tight 1.0x 70/70ms · 5% · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 70,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Tight 1.5x 70/105ms · 1% · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 1.0,
            rev_loss_pct: 1.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Tight 1.5x 70/105ms · 5% · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Tight 1.5x 70/105ms · 10% · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 10.0,
            rev_loss_pct: 10.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Tight 1.5x 70/105ms · 20% · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 20.0,
            rev_loss_pct: 20.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Tight 1.5x 70/105ms · 35% · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 35.0,
            rev_loss_pct: 35.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Tight 1.5x 70/105ms · 2% GE-4 · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 2.0,
            rev_loss_pct: 2.0,
            burst_len: 4.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Tight 1.5x 70/105ms · 5% GE-4 · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 4.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Tight 1.5x 70/105ms · 5% GE-8 · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 8.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Immediate 70/105ms · 1% · Mesh4K",
            mode: DeliveryMode::Immediate,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 1.0,
            rev_loss_pct: 1.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Immediate 70/105ms · 5% · Mesh4K",
            mode: DeliveryMode::Immediate,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Immediate 70/105ms · 2% GE-4 · Mesh4K",
            mode: DeliveryMode::Immediate,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 2.0,
            rev_loss_pct: 2.0,
            burst_len: 4.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Immediate 70/105ms · 15% · Mesh4K",
            mode: DeliveryMode::Immediate,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 15.0,
            rev_loss_pct: 15.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Auto 70/105ms · 1% · 152M",
            mode: DeliveryMode::Auto,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 1.0,
            rev_loss_pct: 1.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Auto 70/105ms · 5% · 152M",
            mode: DeliveryMode::Auto,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Relaxed 2.5x 70/175ms · 5% · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 175,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Relaxed 2.5x 70/175ms · 5% GE-4 · TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 175,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 5.0,
            burst_len: 4.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Relaxed 3.0x 30/90ms · 1% · 324M TSBPD",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 30,
            jitter_ms: 0.0,
            latency_ms: 90,
            fwd_loss_pct: 1.0,
            rev_loss_pct: 1.0,
            burst_len: 1.0,
            rate_mbps: 324.0,
            secs: 4,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Asymmetric fwd 10% / rev 0% · 70/105ms",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 10.0,
            rev_loss_pct: 0.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
        VideoScenario {
            label: "Asymmetric fwd 5% / rev 20% · 70/105ms",
            mode: DeliveryMode::Tsbpd,
            rtt_ms: 70,
            jitter_ms: 0.0,
            latency_ms: 105,
            fwd_loss_pct: 5.0,
            rev_loss_pct: 20.0,
            burst_len: 1.0,
            rate_mbps: 152.0,
            secs: 6,
            fec_window: 64,
            max_bw_bps: 500_000_000,
            pacer_quantum_us: 100,
        },
    ];
    for c in &lossy_cases {
        let r = run_video(c, 0xBEEF_0002);
        println!(
            "{:<42} lost {:>2}({:>2})/{:<3} ovh {:>6.2}% (pro {:>5} carq {:>4} rxm {:>5} fec {:>5}) p50 {:>5.1} p99 {:>5.1} ss99 {:>5.1} ms",
            c.label, r.frames_lost, r.steady_lost, r.frames_total, r.ovh_pct, r.pro_fec, r.carq, r.rexmit, r.fec_rec, r.p50_ms, r.p99_ms, r.steady_p99_ms
        );
    }

    println!("\n================ 3. AUDIO (1ms OPUS, 2.5ms OPUS, 24-bit PCM) ================");
    let audio_cases = [
        AudioScenario {
            label: "Opus 1ms · LAN 1ms · clean",
            rtt_ms: 1,
            jitter_ms: 0.0,
            loss_pct: 0.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioScenario {
            label: "Opus 1ms · LAN 4ms · 1% loss · 20ms",
            rtt_ms: 4,
            jitter_ms: 0.0,
            loss_pct: 1.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioScenario {
            label: "Opus 1ms · NY 70ms · ±2ms jit · clean",
            rtt_ms: 70,
            jitter_ms: 2.0,
            loss_pct: 0.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioScenario {
            label: "Opus 1ms · NY 70ms · 1% loss · 20ms",
            rtt_ms: 70,
            jitter_ms: 0.0,
            loss_pct: 1.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioScenario {
            label: "Opus 1ms · NY 70ms · 5% loss · 20ms",
            rtt_ms: 70,
            jitter_ms: 0.0,
            loss_pct: 5.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioScenario {
            label: "Opus 1ms · NY 70ms · 10% loss · 25ms",
            rtt_ms: 70,
            jitter_ms: 0.0,
            loss_pct: 10.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 25,
        },
        AudioScenario {
            label: "Opus 1ms · Tokyo 230ms · 1% loss · 20ms",
            rtt_ms: 230,
            jitter_ms: 0.0,
            loss_pct: 1.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioScenario {
            label: "Opus 1ms · Tokyo 230ms · 2% GE-4 · 30ms",
            rtt_ms: 230,
            jitter_ms: 0.0,
            loss_pct: 2.0,
            burst_len: 4.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 30,
        },
        AudioScenario {
            label: "Opus 1ms · Tokyo 230ms · 5% GE-4 · 30ms",
            rtt_ms: 230,
            jitter_ms: 0.0,
            loss_pct: 5.0,
            burst_len: 4.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 30,
        },
        AudioScenario {
            label: "Opus 2.5ms · Tokyo 230ms · 1% · 30ms",
            rtt_ms: 230,
            jitter_ms: 0.0,
            loss_pct: 1.0,
            burst_len: 1.0,
            interval_us: 2_500,
            payload_bytes: 160,
            secs: 5,
            max_recovery_ms: 30,
        },
        AudioScenario {
            label: "Opus 2.5ms · Tokyo 230ms · 5% · 30ms",
            rtt_ms: 230,
            jitter_ms: 0.0,
            loss_pct: 5.0,
            burst_len: 1.0,
            interval_us: 2_500,
            payload_bytes: 160,
            secs: 5,
            max_recovery_ms: 30,
        },
        AudioScenario {
            label: "Opus 2.5ms · Tokyo 230ms · 2% GE-4 · 30ms",
            rtt_ms: 230,
            jitter_ms: 0.0,
            loss_pct: 2.0,
            burst_len: 4.0,
            interval_us: 2_500,
            payload_bytes: 160,
            secs: 5,
            max_recovery_ms: 30,
        },
    ];
    for c in &audio_cases {
        run_audio(c, 0xFACE_0003);
    }

    println!("\n================ 4. DYNAMIC TRANSITIONS (CLEAN -> LOSS -> CLEAN) ================");
    run_transition(
        "Video 80M · TSBPD 70/105ms (0->10->0%)",
        DeliveryMode::Tsbpd,
        70,
        105,
        false,
    );
    run_transition(
        "Video 80M · Immed 70/105ms (0->10->0%)",
        DeliveryMode::Immediate,
        70,
        105,
        false,
    );
    run_transition(
        "Video 80M · Auto  70/105ms (0->10->0%)",
        DeliveryMode::Auto,
        70,
        105,
        false,
    );
    run_transition(
        "Audio 1ms · Immed 70/20ms  (0->5->0%)",
        DeliveryMode::Immediate,
        70,
        20,
        true,
    );

    println!("\n================ 5. FEC BURST-8 MATRIX & ENCODE W=64 BENCH ================");
    let pkts: Vec<(SourceMeta, Vec<u8>)> = (0..64)
        .map(|i| {
            (
                SourceMeta {
                    payload_len: 1316,
                    frame_id: 1,
                    frag_idx: i as u16,
                    frag_count: 64,
                    timestamp_us: i as u32 * 100,
                    flags: Priority::Ref.to_flags(false),
                },
                vec![(i * 17 + 3) as u8; 1316],
            )
        })
        .collect();
    let mut syms = vec![[0u8; MAX_SYMBOL_LEN]; 10];
    let mut sym_lens = [0usize; 10];
    let t0 = Instant::now();
    let iters = 2_000;
    for it in 0..iters {
        for s in 0..8 {
            sym_lens[s] = encode_repair(
                0,
                64,
                ((it * 8 + s + 1) & 0xFFFF).max(1) as u16,
                |seq| pkts.get(seq as usize).map(|(m, p)| (*m, p.as_slice())),
                &mut syms[s],
            )
            .unwrap();
        }
    }
    let enc64_us = t0.elapsed().as_nanos() as f64 / (iters * 8) as f64 / 1000.0;

    let mut dec = FecDecoder::new();
    dec.warm_up();
    let t1 = Instant::now();
    for _ in 0..iters {
        dec.clear();
        let mut recovered = 0usize;
        for s in 0..8 {
            recovered += dec.on_repair(
                0,
                64,
                ((iters - 1) * 8 + s + 1) as u16,
                &syms[s][..sym_lens[s]],
                |seq| {
                    if (20..28).contains(&seq) {
                        None
                    } else {
                        pkts.get(seq as usize).map(|(m, p)| (*m, p.as_slice()))
                    }
                },
                |_| false,
                |_, _, _| {},
            );
        }
        assert_eq!(recovered, 8);
    }
    let burst8_us = t1.elapsed().as_nanos() as f64 / iters as f64 / 1000.0;
    println!("RLNC encode_repair (W=64, 1316 B):     {enc64_us:>6.2} µs/sym");
    println!("RLNC decode 8-pkt burst (W=64, 1316 B): {burst8_us:>6.2} µs/burst");
}

#[test]
#[ignore]
fn debug_relaxed_25x() {
    let sc = VideoScenario {
        label: "Relaxed 2.5x 70/175ms · 5% · TSBPD",
        mode: DeliveryMode::Tsbpd,
        rtt_ms: 70,
        jitter_ms: 0.0,
        latency_ms: 175,
        fwd_loss_pct: 5.0,
        rev_loss_pct: 5.0,
        burst_len: 1.0,
        rate_mbps: 152.0,
        secs: 6,
        fec_window: 64,
        max_bw_bps: 500_000_000,
        pacer_quantum_us: 100,
    };
    let r = run_video(&sc, 0xBEEF_0002);
    println!("{r:?}");
    // Run across 10 seeds to measure statistical mean vs single-seed luck!
    let mut tot_lost = 0;
    let mut tot_ovh = 0.0;
    for s in 0..10u64 {
        let r = run_video(&sc, 0xBEEF_0002 ^ (s * 0x9E37_79B9));
        tot_lost += r.frames_lost;
        tot_ovh += r.ovh_pct;
        println!(
            "  seed {s}: lost {:>2}/144 ovh {:.2}% (carq {:>4} rxm {:>4} fec {:>4})",
            r.frames_lost, r.ovh_pct, r.carq, r.rexmit, r.fec_rec
        );
    }
    println!(
        "10-seed avg lost: {:.2}/144  avg ovh: {:.2}%",
        tot_lost as f64 / 10.0,
        tot_ovh / 10.0
    );
}

#[test]
#[ignore]
fn bench_gf256_ab() {
    use std::hint::black_box;
    use wavey_rt_core::gf256;

    // Applies `WAVEY_RT_GF256`, which the kernels do not read.
    let _ = gf256::level();
    let s0 = vec![0xA1u8; 1316];
    let s1 = vec![0xB2u8; 1316];
    let s2 = vec![0xC3u8; 1316];
    let s3 = vec![0xD4u8; 1316];
    let mut dst = vec![0x55u8; 1316];

    let rounds = 40;
    let iters = 2_000u64;
    let mut best_1x = f64::MAX;
    let mut best_4x = f64::MAX;
    let mut best_copy4 = f64::MAX;
    for _ in 0..rounds {
        let t0 = Instant::now();
        for i in 0..iters {
            let c = ((i % 250) + 2) as u8;
            gf256::mul_add(&mut dst, &s0, c);
            gf256::mul_add(&mut dst, &s1, c.wrapping_add(1).max(2));
            gf256::mul_add(&mut dst, &s2, c.wrapping_add(2).max(2));
            gf256::mul_add(&mut dst, &s3, c.wrapping_add(3).max(2));
        }
        black_box(&dst);
        best_1x = best_1x.min(t0.elapsed().as_nanos() as f64 / (iters * 4) as f64);

        let t1 = Instant::now();
        for i in 0..iters {
            let c = ((i % 250) + 2) as u8;
            gf256::mul_add_4(
                &mut dst,
                &s0,
                c,
                &s1,
                c.wrapping_add(1).max(2),
                &s2,
                c.wrapping_add(2).max(2),
                &s3,
                c.wrapping_add(3).max(2),
            );
        }
        black_box(&dst);
        best_4x = best_4x.min(t1.elapsed().as_nanos() as f64 / (iters * 4) as f64);

        let t2 = Instant::now();
        for i in 0..iters {
            let c = ((i % 250) + 2) as u8;
            gf256::mul_copy_4(
                &mut dst,
                &s0,
                c,
                &s1,
                c.wrapping_add(1).max(2),
                &s2,
                c.wrapping_add(2).max(2),
                &s3,
                c.wrapping_add(3).max(2),
            );
        }
        black_box(&dst);
        best_copy4 = best_copy4.min(t2.elapsed().as_nanos() as f64 / (iters * 4) as f64);
    }
    println!(
        "GF(256) best-of-{rounds}: 1-way mul_add = {best_1x:.1} ns/src ({:.1} Gbit/s) | 4-way mul_add_4 = {best_4x:.1} ns/src ({:.1} Gbit/s, {:.2}x) | 4-way mul_copy_4 = {best_copy4:.1} ns/src ({:.1} Gbit/s, {:.2}x)",
        1316.0 * 8.0 / best_1x,
        1316.0 * 8.0 / best_4x,
        best_1x / best_4x,
        1316.0 * 8.0 / best_copy4,
        best_1x / best_copy4,
    );

    // Best-of-20 for RLNC encode W=32 / W=64, 1-loss decode W=32, burst-8 decode W=64
    let pkts: Vec<(SourceMeta, Vec<u8>)> = (0..64)
        .map(|i| {
            (
                SourceMeta {
                    payload_len: 1316,
                    frame_id: 1,
                    frag_idx: i as u16,
                    frag_count: 64,
                    timestamp_us: i as u32 * 100,
                    flags: Priority::Ref.to_flags(false),
                },
                vec![(i * 17 + 3) as u8; 1316],
            )
        })
        .collect();
    let mut sym = [0u8; MAX_SYMBOL_LEN];
    let mut best_enc32 = f64::MAX;
    let mut best_enc64 = f64::MAX;
    let mut best_dec32 = f64::MAX;
    let mut best_burst8 = f64::MAX;

    let mut syms = vec![[0u8; MAX_SYMBOL_LEN]; 8];
    let mut sym_lens = [0usize; 8];
    for s in 0..8 {
        sym_lens[s] = encode_repair(
            0,
            64,
            (s + 1) as u16,
            |seq| pkts.get(seq as usize).map(|(m, p)| (*m, p.as_slice())),
            &mut syms[s],
        )
        .unwrap();
    }
    let mut sym32 = [0u8; MAX_SYMBOL_LEN];
    let sym32_len = encode_repair(
        0,
        32,
        7,
        |seq| pkts.get(seq as usize).map(|(m, p)| (*m, p.as_slice())),
        &mut sym32,
    )
    .unwrap();
    let mut dec = FecDecoder::new();
    dec.warm_up();

    for _ in 0..25 {
        let t = Instant::now();
        for i in 0..500u64 {
            let n = encode_repair(
                0,
                32,
                (i as u16).wrapping_add(1),
                |s| pkts.get(s as usize).map(|(m, p)| (*m, p.as_slice())),
                &mut sym,
            )
            .unwrap();
            black_box(n);
        }
        best_enc32 = best_enc32.min(t.elapsed().as_nanos() as f64 / 500.0 / 1000.0);

        let t = Instant::now();
        for i in 0..500u64 {
            let n = encode_repair(
                0,
                64,
                (i as u16).wrapping_add(1),
                |s| pkts.get(s as usize).map(|(m, p)| (*m, p.as_slice())),
                &mut sym,
            )
            .unwrap();
            black_box(n);
        }
        best_enc64 = best_enc64.min(t.elapsed().as_nanos() as f64 / 500.0 / 1000.0);

        let t = Instant::now();
        for _ in 0..500 {
            let r = dec.on_repair(
                0,
                32,
                7,
                &sym32[..sym32_len],
                |s| {
                    if s == 15 {
                        None
                    } else {
                        pkts.get(s as usize).map(|(m, p)| (*m, p.as_slice()))
                    }
                },
                |_| false,
                |_, _, p| {
                    black_box(p.len());
                },
            );
            assert_eq!(r, 1);
        }
        best_dec32 = best_dec32.min(t.elapsed().as_nanos() as f64 / 500.0 / 1000.0);

        let t = Instant::now();
        for _ in 0..200 {
            dec.clear();
            let mut rec = 0;
            for s in 0..8 {
                rec += dec.on_repair(
                    0,
                    64,
                    (s + 1) as u16,
                    &syms[s][..sym_lens[s]],
                    |seq| {
                        if (20..28).contains(&seq) {
                            None
                        } else {
                            pkts.get(seq as usize).map(|(m, p)| (*m, p.as_slice()))
                        }
                    },
                    |_| false,
                    |_, _, _| {},
                );
            }
            assert_eq!(rec, 8);
        }
        best_burst8 = best_burst8.min(t.elapsed().as_nanos() as f64 / 200.0 / 1000.0);
    }
    println!(
        "RLNC best-of-25: enc W=32 {best_enc32:.2} µs ({:.1} Gbit/s @ 5% FEC) | enc W=64 {best_enc64:.2} µs | dec 1-loss W=32 {best_dec32:.2} µs | dec burst-8 W=64 {best_burst8:.2} µs",
        (1316.0 * 8.0) / (best_enc32 * 1000.0 / 20.0)
    );
}
