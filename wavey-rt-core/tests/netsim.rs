//! Deterministic virtual-time 4K broadcast network simulator for `wavey-rt`.
//!
//! Mirrors the exact Linode lab 4K H.264 24 fps test cases (Sets A, B, C) so
//! `wavey-rt` can be compared directly against `libsrt`, `av-rs`, `srt-rs`,
//! and `rist-rs` on frame loss, repair overhead, and latency.

mod support;
use std::collections::{BinaryHeap, HashMap};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{EphemeralKeypair, FecMode, Priority, Session, SessionConfig};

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

#[derive(Debug)]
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

    fn drop(&mut self) -> bool {
        if self.p_loss <= 0.0 {
            return false;
        }
        if self.burst_len <= 1.0 {
            return self.rng.unit() < self.p_loss;
        }
        // 2-state Gilbert-Elliott Markov chain matching mean burst length and avg loss.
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

fn simulate(c: &SimCase, seed: u64) -> SimOutcome {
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
        max_payload: 1316,
        max_bw_bps: 125_000_000, // 1 Gbit/s pacing (same as libsrt maxbw=-1)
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
    // 1-RTT handshake seeds exact RTT on both sides from packet 1!
    tx.seed_rtt_us(c.rtt_ms * 1_000);
    rx.seed_rtt_us(c.rtt_ms * 1_000);

    let owd_us = (c.rtt_ms * 1_000) / 2;
    let frame_interval_us = 41_667u64; // 24 fps
    let frame_bytes = ((c.rate_mbps * 1_000_000.0 / 8.0) / 24.0).round() as usize;
    let total_frames = c.secs * 24;
    let end_us =
        total_frames * frame_interval_us + c.latency_ms * 1_000 + c.rtt_ms * 2_000 + 200_000;

    let mut wire: BinaryHeap<InFlight> = BinaryHeap::new();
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

    // Track per-frame expected fragments, send time, received fragments, completion time.
    let mut frame_sent_at: HashMap<u32, (u64, u16)> = HashMap::new();
    let mut frame_rx_count: HashMap<u32, (u16, u64)> = HashMap::new();

    let in_outage = |t: u64| -> bool {
        if c.outage_ms == 0 || c.outage_every_ms == 0 || t < 2_000_000 {
            return false;
        }
        let phase = (t - 2_000_000) % (c.outage_every_ms * 1_000);
        phase < c.outage_ms * 1_000
    };

    let mut now_us = 0u64;
    while now_us <= end_us {
        // 1. Feed new video frame if due.
        while (next_frame_id as u64) < total_frames && next_frame_us <= now_us {
            let prio = if next_frame_id.is_multiple_of(24) {
                Priority::Idr
            } else {
                Priority::Ref
            };
            support::stamp(&mut frame_payload, next_frame_id);
            let frags = tx
                .send_frame(now_us, next_frame_id, prio, &frame_payload)
                .expect("send ring room");
            frame_sent_at.insert(next_frame_id, (now_us, frags as u16));
            next_frame_id += 1;
            next_frame_us = (next_frame_id as u64) * frame_interval_us;
        }

        // 2. Deliver arriving packets on wire.
        while wire.peek().is_some_and(|p| p.arrive_us <= now_us) {
            let mut pkt = wire.pop().unwrap();
            if pkt.to_rx {
                rx.on_datagram(now_us, &mut pkt.data);
            } else {
                tx.on_datagram(now_us, &mut pkt.data);
            }
        }

        // 3. Run timers on both ends.
        tx.on_timer(now_us);
        rx.on_timer(now_us);

        // 4. Drain deliverable packets from receiver (zero-copy!).
        while let Some(fid) = rx.recv_packet_with(now_us, |m, data| {
            support::check_video(m, data, &frame_payload, frame_sent_at[&m.frame_id]);
            assert!(last_seq.is_none_or(|last| m.seq > last));
            last_seq = Some(m.seq);
            m.frame_id
        }) {
            let e = frame_rx_count.entry(fid).or_insert((0, 0));
            e.0 += 1;
            e.1 = now_us;
        }

        // 5. Transmit from tx -> rx.
        while let Some((_path, n)) = tx.poll_transmit(now_us, &mut tx_buf) {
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

        // 6. Transmit from rx -> tx (Feedback).
        while let Some((_path, n)) = rx.poll_transmit(now_us, &mut tx_buf) {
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

        // 7. Advance virtual clock to earliest next event.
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
        if next <= now_us {
            now_us += 1;
        } else {
            now_us = next;
        }
    }

    // The simulation includes a drain interval after the last frame.
    let scored = total_frames;
    let mut bad = 0u64;
    let mut lats_us: Vec<u64> = Vec::with_capacity(scored as usize);
    // Late threshold matches transport-bench: owd + L + frame_serial_us + 10 ms.
    let serial_us = (frame_bytes as u64 * 1_000_000) / 125_000_000;
    let late_limit_us = owd_us + c.latency_ms * 1_000 + serial_us + 10_000;

    for fid in 0..scored as u32 {
        let (sent_at, expected) = frame_sent_at[&fid];
        match frame_rx_count.get(&fid) {
            Some(&(got, done_at)) if got == expected => {
                let lat = done_at.saturating_sub(sent_at);
                lats_us.push(lat);
                if lat > late_limit_us {
                    bad += 1;
                }
            }
            _ => {
                bad += 1;
            }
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
    }
}

#[test]
fn set_c_tight_latency_crushes_srt_and_rist() {
    let cases = [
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

    println!("\n=== wavey-rt Set C (80 Mbit/s @ 24 fps, 15s = 360 frames) ===");
    let mut total_bad = 0u64;
    for c in &cases {
        let o = simulate(c, 0xCAFE_BABE);
        total_bad += o.frames_bad;
        println!(
            "{:<45} bad {:>3}/{}  ovh {:>5.2}% (pro {:>5}, carq {:>4}, rxm {:>4}) fec_rec {:>5} p50 {:>5.1} p99 {:>5.1}ms",
            c.label,
            o.frames_bad,
            o.frames_total,
            o.overhead_pct,
            o.repairs_pro,
            o.repairs_arq,
            o.pkts_rexmit,
            o.pkts_fec_recovered,
            o.p50_ms,
            o.p99_ms
        );
    }
    println!(
        "TOTAL Set C bad frames (wavey-rt): {total_bad} (vs libsrt ~583, av-rs ~66, srt-rs ~52)"
    );
    assert!(
        total_bad <= 15,
        "wavey-rt Set C total bad frames {total_bad} exceeded world-class bar <= 15"
    );
}

#[test]
fn set_a_and_b_tails_bursts_and_clean_320m() {
    let cases = [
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
            label: "Set C AES-128-GCM: RTT 30, 5%, 45ms 80M@24fps",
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

    println!("\n=== wavey-rt Set A / B / Encrypted 4K Cases ===");
    for c in &cases {
        let o = simulate(c, 0x1234_5678);
        println!(
            "{:<47} bad {:>2}/{}  ovh {:>5.2}% (pro {:>4}, carq {:>4}, rxm {:>4}) tails {:>3} p50 {:>5.1} p99 {:>5.1}ms",
            c.label,
            o.frames_bad,
            o.frames_total,
            o.overhead_pct,
            o.repairs_pro,
            o.repairs_arq,
            o.pkts_rexmit,
            o.tail_naks,
            o.p50_ms,
            o.p99_ms
        );
        if c.loss_pct == 0.0 && c.outage_ms == 0 {
            assert_eq!(o.frames_bad, 0);
            assert_eq!(o.overhead_pct, 0.0);
        } else if c.latency_ms >= c.rtt_ms * 4 {
            assert_eq!(o.frames_bad, 0, "expected 0 bad frames in {}", c.label);
        } else {
            assert!(
                o.frames_bad <= 5,
                "too many bad frames in {}: {}",
                c.label,
                o.frames_bad
            );
        }
    }
}
