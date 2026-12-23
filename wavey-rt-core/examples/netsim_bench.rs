//! Timed 12-case 4K netsim benchmark for Rust `wavey-rt-core` (mirroring
//! `wavey-rt-core/tests/netsim.rs` and `wavey-rt-blood/netsim_lab.blood`
//! bit-for-bit so Rust vs Blood delivery, recovery, and CPU speed are strictly
//! apples-to-apples).

use std::collections::BinaryHeap;
use std::time::Instant;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{
    DeliveredPacket, EphemeralKeypair, FecMode, Priority, Session, SessionConfig,
    DEFAULT_MTU_PAYLOAD as MTU,
};

#[derive(Clone)]
struct Rng(u64);
impl Rng {
    #[inline]
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    #[inline]
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[derive(Clone, Copy)]
struct SimCase {
    label: &'static str,
    rtt_ms: u64,
    latency_ms: u64,
    loss_pct: f64,
    burst_len: f64,
    outage_ms: u64,
    outage_every_ms: u64,
    rate_mbps: f64,
    secs: u64,
    encrypted: bool,
    fec_mode: FecMode,
}

struct SimOutcome {
    frames_total: u64,
    frames_bad: u64,
    pkts_rexmit: u64,
    repairs_pro: u64,
    repairs_arq: u64,
    pkts_fec_recovered: u64,
    tail_naks: u64,
    overhead_pct: f64,
    p50_ms: f64,
    p99_ms: f64,
    wall_ms: f64,
    proto_ms: f64,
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

    #[inline]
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

#[inline]
fn stamp(frame: &mut [u8], fid: u32) {
    for (idx, part) in frame.chunks_mut(MTU).enumerate() {
        let id = (u64::from(fid) << 16) | idx as u64;
        for (dst, byte) in part.iter_mut().zip(id.to_le_bytes()) {
            *dst = byte;
        }
    }
}

#[inline]
fn check_video(m: DeliveredPacket, data: &[u8], frame: &[u8], sent_ts: u64, sent_count: u16) {
    assert_eq!(m.frag_count, sent_count);
    assert!(m.frag_idx < sent_count);
    assert_eq!(
        m.seq,
        m.frame_id * u32::from(sent_count) + u32::from(m.frag_idx)
    );
    assert_eq!(m.sender_ts_us, sent_ts as u32);
    assert_eq!(
        m.priority,
        if m.frame_id % 24 == 0 {
            Priority::Idr
        } else {
            Priority::Ref
        }
    );
    let start = m.frag_idx as usize * MTU;
    let part = &frame[start..frame.len().min(start + MTU)];
    assert_eq!(data.len(), part.len());
    let n = part.len().min(8);
    let id = (u64::from(m.frame_id) << 16) | u64::from(m.frag_idx);
    assert_eq!(&data[..n], &id.to_le_bytes()[..n]);
    assert_eq!(&data[n..], &part[n..]);
}

fn simulate(c: &SimCase, seed: u64) -> SimOutcome {
    let t_wall0 = Instant::now();
    let mut proto_ns = 0u64;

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

    let base_cfg = SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        latency_us: c.latency_ms * 1_000,
        max_payload: MTU,
        max_bw_bps: 125_000_000,
        pacer_quantum_us: 350,
        ring_slots: 32_768,
        fec_mode: c.fec_mode,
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
    let mut rx = Session::new(rx_cfg);
    tx.seed_rtt_us(c.rtt_ms * 1_000);
    rx.seed_rtt_us(c.rtt_ms * 1_000);

    let owd_us = (c.rtt_ms * 1_000) / 2;
    let frame_interval_us = 41_667u64;
    let frame_bytes = ((c.rate_mbps * 1_000_000.0 / 8.0) / 24.0).round() as usize;
    let total_frames = c.secs * 24;
    let end_us =
        total_frames * frame_interval_us + c.latency_ms * 1_000 + c.rtt_ms * 2_000 + 200_000;

    let mut wire: BinaryHeap<InFlight> = BinaryHeap::with_capacity(1024);
    let mut order = 0u64;
    let mut fwd_loss = LossModel::new(seed ^ 0x1111, c.loss_pct, c.burst_len);
    let mut rev_loss = LossModel::new(seed ^ 0x2222, c.loss_pct, c.burst_len);

    let mut next_frame_id = 0u32;
    let mut next_frame_us = 0u64;
    let mut frame_payload: Vec<_> = (0..frame_bytes)
        .map(|i| ((i * 37 + i / 7) % 251) as u8)
        .collect();
    let mut last_seq = None;
    let mut tx_buf = vec![0u8; MAX_DATAGRAM_LEN];

    let mut frame_sent_ts = vec![0u64; total_frames as usize];
    let mut frame_sent_frags = vec![0u16; total_frames as usize];
    let mut frame_rx_got = vec![0u16; total_frames as usize];
    let mut frame_rx_done = vec![0u64; total_frames as usize];

    let in_outage = |t: u64| -> bool {
        if c.outage_ms == 0 || c.outage_every_ms == 0 || t < 2_000_000 {
            return false;
        }
        let phase = (t - 2_000_000) % (c.outage_every_ms * 1_000);
        phase < c.outage_ms * 1_000
    };

    let mut now_us = 0u64;
    while now_us <= end_us {
        while (next_frame_id as u64) < total_frames && next_frame_us <= now_us {
            let prio = if next_frame_id % 24 == 0 {
                Priority::Idr
            } else {
                Priority::Ref
            };
            stamp(&mut frame_payload, next_frame_id);
            let tp0 = Instant::now();
            let frags = tx
                .send_frame(now_us, next_frame_id, prio, &frame_payload)
                .expect("send ring room");
            proto_ns += tp0.elapsed().as_nanos() as u64;
            let fid = next_frame_id as usize;
            frame_sent_ts[fid] = now_us;
            frame_sent_frags[fid] = frags as u16;
            next_frame_id += 1;
            next_frame_us = (next_frame_id as u64) * frame_interval_us;
        }

        while wire.peek().is_some_and(|p| p.arrive_us <= now_us) {
            let mut pkt = wire.pop().unwrap();
            let tp0 = Instant::now();
            if pkt.to_rx {
                rx.on_datagram(now_us, &mut pkt.data);
            } else {
                tx.on_datagram(now_us, &mut pkt.data);
            }
            proto_ns += tp0.elapsed().as_nanos() as u64;
        }

        let tp1 = Instant::now();
        tx.on_timer(now_us);
        rx.on_timer(now_us);
        proto_ns += tp1.elapsed().as_nanos() as u64;

        loop {
            let tp2 = Instant::now();
            let mut check_ns = 0u64;
            let got = rx.recv_packet_with(now_us, |m, data| {
                let tc0 = Instant::now();
                let fidx = m.frame_id as usize;
                check_video(
                    m,
                    data,
                    &frame_payload,
                    frame_sent_ts[fidx],
                    frame_sent_frags[fidx],
                );
                assert!(last_seq.is_none_or(|last| m.seq > last));
                last_seq = Some(m.seq);
                check_ns = tc0.elapsed().as_nanos() as u64;
                m.frame_id
            });
            proto_ns += (tp2.elapsed().as_nanos() as u64).saturating_sub(check_ns);
            let Some(fid) = got else { break };
            let fidx = fid as usize;
            frame_rx_got[fidx] += 1;
            frame_rx_done[fidx] = now_us;
        }

        loop {
            let tp3 = Instant::now();
            let res = tx.poll_transmit(now_us, &mut tx_buf);
            proto_ns += tp3.elapsed().as_nanos() as u64;
            let Some((_path, n)) = res else { break };
            if !in_outage(now_us) && !fwd_loss.drop() {
                order += 1;
                wire.push(InFlight {
                    arrive_us: now_us + owd_us,
                    order,
                    to_rx: true,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }

        loop {
            let tp4 = Instant::now();
            let res = rx.poll_transmit(now_us, &mut tx_buf);
            proto_ns += tp4.elapsed().as_nanos() as u64;
            let Some((_path, n)) = res else { break };
            if !in_outage(now_us) && !rev_loss.drop() {
                order += 1;
                wire.push(InFlight {
                    arrive_us: now_us + owd_us,
                    order,
                    to_rx: false,
                    data: tx_buf[..n].to_vec(),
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
        let tp5 = Instant::now();
        if let Some(t) = tx.next_timeout_us(now_us) {
            next = next.min(t);
        }
        if let Some(t) = rx.next_timeout_us(now_us) {
            next = next.min(t);
        }
        proto_ns += tp5.elapsed().as_nanos() as u64;
        if next <= now_us {
            now_us += 1;
        } else {
            now_us = next;
        }
    }

    let wall_ms = t_wall0.elapsed().as_secs_f64() * 1000.0;
    let scored = total_frames;
    let mut bad = 0u64;
    let mut lats_us: Vec<u64> = Vec::with_capacity(scored as usize);
    let serial_us = (frame_bytes as u64 * 1_000_000) / 125_000_000;
    let late_limit_us = owd_us + c.latency_ms * 1_000 + serial_us + 10_000;

    for fid in 0..scored as usize {
        let sent_at = frame_sent_ts[fid];
        let expected = frame_sent_frags[fid];
        if frame_rx_got[fid] == expected {
            let lat = frame_rx_done[fid].saturating_sub(sent_at);
            lats_us.push(lat);
            if lat > late_limit_us {
                bad += 1;
            }
        } else {
            bad += 1;
        }
    }
    lats_us.sort_unstable();
    let p50 = lats_us.get(lats_us.len() / 2).copied().unwrap_or(0) as f64 / 1000.0;
    let p99 = lats_us
        .get((lats_us.len() * 99) / 100)
        .copied()
        .unwrap_or(0) as f64
        / 1000.0;

    let st = tx.stats();
    let sr = rx.stats();
    let total_extra = st.pkts_rexmit + st.repairs_proactive_sent + st.repairs_coded_arq_sent;
    let ovh = 100.0 * total_extra as f64 / st.pkts_sent.max(1) as f64;
    SimOutcome {
        frames_total: scored,
        frames_bad: bad,
        pkts_rexmit: st.pkts_rexmit,
        repairs_pro: st.repairs_proactive_sent,
        repairs_arq: st.repairs_coded_arq_sent,
        pkts_fec_recovered: sr.pkts_fec_recovered,
        tail_naks: sr.tail_naks_triggered,
        overhead_pct: ovh,
        p50_ms: p50,
        p99_ms: p99,
        wall_ms,
        proto_ms: proto_ns as f64 / 1_000_000.0,
    }
}

fn main() {
    let set_c = [
        SimCase {
            label: "Set C: RTT 30, 1%, 1.5x (45ms) 80M@24fps",
            rtt_ms: 30,
            latency_ms: 45,
            loss_pct: 1.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C: RTT 30, 5%, 1.5x (45ms) 80M@24fps",
            rtt_ms: 30,
            latency_ms: 45,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C: RTT 30, 5%, 2.5x (75ms) 80M@24fps",
            rtt_ms: 30,
            latency_ms: 75,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C: RTT 250, 1%, 1.5x (375ms) 80M@24fps",
            rtt_ms: 250,
            latency_ms: 375,
            loss_pct: 1.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C: RTT 250, 5%, 1.5x (375ms) 80M@24fps",
            rtt_ms: 250,
            latency_ms: 375,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C: RTT 250, 5%, 2.5x (625ms) 80M@24fps",
            rtt_ms: 250,
            latency_ms: 625,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
    ];
    let set_ab = [
        SimCase {
            label: "Set A: RTT 1, 5%, 40ms 160M@24fps (tails)",
            rtt_ms: 1,
            latency_ms: 40,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 160.0,
            secs: 5,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set A: RTT 1, 20ms outage/2s, 40ms 25M@24fps",
            rtt_ms: 1,
            latency_ms: 40,
            loss_pct: 0.0,
            burst_len: 1.0,
            outage_ms: 20,
            outage_every_ms: 2000,
            rate_mbps: 25.0,
            secs: 8,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set D: RTT 100, 50ms outage/7s, 400ms 80M@24fps",
            rtt_ms: 100,
            latency_ms: 400,
            loss_pct: 0.0,
            burst_len: 1.0,
            outage_ms: 50,
            outage_every_ms: 7000,
            rate_mbps: 80.0,
            secs: 10,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set A: RTT 30, 2% GE burst-4, 120ms 160M@24fps",
            rtt_ms: 30,
            latency_ms: 120,
            loss_pct: 2.0,
            burst_len: 4.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 160.0,
            secs: 5,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set B: RTT 1, 0% clean, 40ms 320M@24fps",
            rtt_ms: 1,
            latency_ms: 40,
            loss_pct: 0.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 320.0,
            secs: 3,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C AES-256-GCM: RTT 30, 5%, 45ms 80M@24fps",
            rtt_ms: 30,
            latency_ms: 45,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 5,
            encrypted: true,
            fec_mode: FecMode::Adaptive,
        },
    ];

    let mut total_wall = 0.0;
    let mut total_proto = 0.0;
    let mut set_c_bad = 0u64;

    println!("=== wavey-rt-rust Set C (80 Mbit/s @ 24 fps, 15s = 360 frames) ===");
    for c in &set_c {
        let o = simulate(c, 0xCAFE_BABE);
        set_c_bad += o.frames_bad;
        total_wall += o.wall_ms;
        total_proto += o.proto_ms;
        println!(
            "{} | bad={}/{} ovh={:.2}% (pro={} carq={} rxm={}) fec_rec={} p50={:.1} p99={:.1}ms | wall={:.2}ms proto={:.2}ms",
            c.label, o.frames_bad, o.frames_total, o.overhead_pct,
            o.repairs_pro, o.repairs_arq, o.pkts_rexmit, o.pkts_fec_recovered,
            o.p50_ms, o.p99_ms, o.wall_ms, o.proto_ms
        );
    }
    println!("TOTAL Set C bad frames (rust): {set_c_bad}");
    println!();
    println!("=== wavey-rt-rust Set A / B / D / AES-256-GCM 4K Cases ===");
    for c in &set_ab {
        let o = simulate(c, 0x1234_5678);
        total_wall += o.wall_ms;
        total_proto += o.proto_ms;
        println!(
            "{} | bad={}/{} ovh={:.2}% (pro={} carq={} rxm={}) tails={} p50={:.1} p99={:.1}ms | wall={:.2}ms proto={:.2}ms",
            c.label, o.frames_bad, o.frames_total, o.overhead_pct,
            o.repairs_pro, o.repairs_arq, o.pkts_rexmit, o.tail_naks,
            o.p50_ms, o.p99_ms, o.wall_ms, o.proto_ms
        );
    }
    println!();
    println!("TOTAL 12-case 4K netsim (rust): wall={total_wall:.2}ms proto={total_proto:.2}ms");
}
