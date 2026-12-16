//! Multi-media & global intercontinental mesh verification for `wavey-rt`:
//! - 1 ms Opus Custom (1,000 pkt/s, 80 B/pkt)
//! - 2.5 ms Opus (400 pkt/s, 160 B/pkt)
//! - 48 kHz 24-bit Stereo PCM (1,000 pkt/s, 288 B/pkt = 2.304 Mbit/s)
//! - 4K 160 Mbit/s Inter-Mesh Video (`DeliveryMode::Immediate`)
//! - 2-Hop Intercontinental Cut-Through Forwarding (`London -> Newark -> Tokyo`)

mod support;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{DeliveryMode, FecMode, Priority, Session, SessionConfig};

#[derive(Clone)]
struct Pkt {
    arrive_us: u64,
    order: u64,
    to_rx: bool,
    data: Vec<u8>,
}
impl PartialEq for Pkt {
    fn eq(&self, other: &Self) -> bool {
        self.arrive_us == other.arrive_us && self.order == other.order
    }
}
impl Eq for Pkt {}
impl PartialOrd for Pkt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Pkt {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .arrive_us
            .cmp(&self.arrive_us)
            .then_with(|| other.order.cmp(&self.order))
    }
}

struct Rng(u64);
impl Rng {
    fn next_f64(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        ((x >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

struct Loss {
    rng: Rng,
    bad: bool,
    p_gb: f64,
    p_bg: f64,
}
impl Loss {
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

struct AudioCase {
    label: &'static str,
    rtt_ms: u64,
    loss_pct: f64,
    burst_len: f64,
    interval_us: u64,
    payload_bytes: usize,
    secs: u64,
    max_recovery_ms: u64,
}

fn sim_audio(c: &AudioCase) {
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

    let mut wire = BinaryHeap::<Pkt>::new();
    let mut fwd = Loss::new(0xA11D_0001 ^ c.rtt_ms, c.loss_pct, c.burst_len);
    let mut rev = Loss::new(0xA11D_0002 ^ c.rtt_ms, c.loss_pct, c.burst_len);
    let mut payload = vec![0; c.payload_bytes];
    let total_pkts = c.secs * 1_000_000 / c.interval_us;
    let end_us = c.secs * 1_000_000 + c.max_recovery_ms * 1_000 + c.rtt_ms * 1_000 + 20_000;

    let mut now_us = 0u64;
    let mut next_pkt_us = 0u64;
    let mut next_fid = 0u32;
    let mut order = 0u64;
    let mut sent_at: HashMap<u32, u64> = HashMap::new();
    let mut lats_us: Vec<u64> = Vec::with_capacity(total_pkts as usize);
    let mut tx_buf = vec![0u8; MAX_DATAGRAM_LEN + 64];

    while now_us <= end_us {
        if (next_fid as u64) < total_pkts && now_us >= next_pkt_us {
            for (idx, b) in payload.iter_mut().enumerate() {
                *b = (idx as u8).wrapping_add(next_fid as u8);
            }
            tx.send_unit(now_us, next_fid, 0, 1, Priority::Audio, &payload)
                .unwrap();
            sent_at.insert(next_fid, now_us);
            next_fid += 1;
            next_pkt_us += c.interval_us;
        }
        while let Some(p) = wire.peek() {
            if p.arrive_us > now_us {
                break;
            }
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
            .recv_packet_with(now_us, |m, data| {
                let t0 = sent_at.remove(&m.frame_id).expect("unique audio frame");
                assert_eq!(
                    (m.seq, m.frag_idx, m.frag_count, m.priority, m.sender_ts_us),
                    (m.frame_id, 0, 1, Priority::Audio, t0 as u32)
                );
                assert_eq!(data.len(), c.payload_bytes);
                assert!(data
                    .iter()
                    .enumerate()
                    .all(|(idx, &b)| b == (idx as u8).wrapping_add(m.frame_id as u8)));
                lats_us.push(now_us.saturating_sub(t0));
            })
            .is_some()
        {}

        while let Some((_, n)) = tx.poll_transmit(now_us, &mut tx_buf) {
            if !fwd.drop() {
                order += 1;
                wire.push(Pkt {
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
                wire.push(Pkt {
                    arrive_us: now_us + owd_us,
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
    let st = tx.stats();
    let sr = rx.stats();
    let extra = st.pkts_rexmit + st.repairs_proactive_sent + st.repairs_coded_arq_sent;
    let ovh = 100.0 * extra as f64 / st.pkts_sent.max(1) as f64;
    println!(
        "{:<48} lost {:>3}/{}  ovh {:>5.2}% (fec_rec {:>3})  p50 {:>6.2} ms  p99 {:>6.2} ms  (OWD {:.1}ms)",
        c.label,
        lost,
        total_pkts,
        ovh,
        sr.pkts_fec_recovered,
        p50,
        p99,
        owd_us as f64 / 1000.0,
    );
    assert!(
        lost * 100 <= total_pkts,
        "{} lost {lost}/{total_pkts}",
        c.label
    );
    assert!(
        p99 <= owd_us as f64 / 1000.0 + c.max_recovery_ms as f64,
        "{} p99 {p99}",
        c.label
    );
    if c.loss_pct == 0.0 {
        assert_eq!(lost, 0);
        assert_eq!(ovh, 0.0);
        assert!(
            p99 <= owd_us as f64 / 1000.0 + 0.5,
            "clean audio p99 too high: {p99}"
        );
    }
}

#[test]
fn global_mesh_audio_opus1ms_opus25ms_and_pcm24() {
    println!("\n=== wavey-rt Global Mesh Audio (1ms Opus, 2.5ms Opus, 48kHz 24-bit PCM) ===");
    let cases = [
        AudioCase {
            label: "Opus 1ms · London 1ms · clean",
            rtt_ms: 1,
            loss_pct: 0.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioCase {
            label: "Opus 1ms · NY 70ms · clean",
            rtt_ms: 70,
            loss_pct: 0.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioCase {
            label: "Opus 1ms · Tokyo 230ms · clean",
            rtt_ms: 230,
            loss_pct: 0.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioCase {
            label: "Opus 1ms · Sydney 260ms · clean",
            rtt_ms: 260,
            loss_pct: 0.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioCase {
            label: "Opus 1ms · NY 70ms · 1% loss",
            rtt_ms: 70,
            loss_pct: 1.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioCase {
            label: "Opus 1ms · Tokyo 230ms · 1% loss",
            rtt_ms: 230,
            loss_pct: 1.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioCase {
            label: "Opus 1ms · Tokyo 230ms · 2% GE burst-4",
            rtt_ms: 230,
            loss_pct: 2.0,
            burst_len: 4.0,
            interval_us: 1_000,
            payload_bytes: 80,
            secs: 5,
            max_recovery_ms: 30,
        },
        AudioCase {
            label: "Opus 2.5ms · Tokyo 230ms · 1% loss",
            rtt_ms: 230,
            loss_pct: 1.0,
            burst_len: 1.0,
            interval_us: 2_500,
            payload_bytes: 160,
            secs: 5,
            max_recovery_ms: 30,
        },
        AudioCase {
            label: "PCM 48k/24b · NY 70ms · 1% loss",
            rtt_ms: 70,
            loss_pct: 1.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 288,
            secs: 5,
            max_recovery_ms: 20,
        },
        AudioCase {
            label: "PCM 48k/24b · Tokyo 230ms · 1% loss",
            rtt_ms: 230,
            loss_pct: 1.0,
            burst_len: 1.0,
            interval_us: 1_000,
            payload_bytes: 288,
            secs: 5,
            max_recovery_ms: 20,
        },
    ];
    for c in &cases {
        sim_audio(c);
    }
}

#[test]
fn global_mesh_4k_immediate_and_two_hop_cut_through() {
    println!("\n=== wavey-rt Global Mesh 4K (Immediate Zero-TSBPD & 2-Hop Cut-Through) ===");
    // 2-hop intercontinental relay: London -> Newark (70ms RTT) -> Tokyo (160ms RTT) = 230ms total RTT (115ms OWD)!
    // 160 Mbit/s 4K @ 24 fps with 1% loss on BOTH hops!
    let owd1 = 35_000u64;
    let owd2 = 80_000u64;
    let mut s1_tx = Session::new(SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        ..SessionConfig::mesh_video(200_000)
    });
    let mut s1_rx = Session::new(SessionConfig {
        local_conn_id: 2,
        peer_conn_id: 1,
        ..SessionConfig::mesh_video(200_000)
    });
    let mut s2_tx = Session::new(SessionConfig {
        local_conn_id: 3,
        peer_conn_id: 4,
        ..SessionConfig::mesh_video(300_000)
    });
    let mut s2_rx = Session::new(SessionConfig {
        local_conn_id: 4,
        peer_conn_id: 3,
        ..SessionConfig::mesh_video(300_000)
    });
    for s in [&mut s1_tx, &mut s1_rx] {
        s.warm_up();
        s.seed_rtt_us(owd1 * 2);
    }
    for s in [&mut s2_tx, &mut s2_rx] {
        s.warm_up();
        s.seed_rtt_us(owd2 * 2);
    }

    let mut wire1 = BinaryHeap::<Pkt>::new();
    let mut wire2 = BinaryHeap::<Pkt>::new();
    let mut l1f = Loss::new(0x1111, 1.0, 1.0);
    let mut l1r = Loss::new(0x1112, 1.0, 1.0);
    let mut l2f = Loss::new(0x2221, 1.0, 1.0);
    let mut l2r = Loss::new(0x2222, 1.0, 1.0);

    let frame_bytes = (160_000_000.0 / 8.0 / 24.0) as usize;
    let mut frame: Vec<_> = (0..frame_bytes)
        .map(|i| ((i * 37 + i / 7) % 251) as u8)
        .collect();
    let mut relay_sent = HashMap::new();
    let total_frames = 72u32; // 3 seconds of 160 Mbit/s 4K
    let end_us = 3_800_000u64;
    let mut now_us = 0u64;
    let mut next_frame_us = 0u64;
    let mut next_fid = 0u32;
    let mut order = 0u64;
    let mut sent_at: HashMap<u32, (u64, u16)> = HashMap::new();
    let mut rx_done: HashMap<u32, (u16, u64)> = HashMap::new();
    let mut tx_buf = vec![0u8; MAX_DATAGRAM_LEN + 64];

    while now_us <= end_us {
        if next_fid < total_frames && now_us >= next_frame_us {
            support::stamp(&mut frame, next_fid);
            let n = s1_tx
                .send_frame(
                    now_us,
                    next_fid,
                    if next_fid.is_multiple_of(24) {
                        Priority::Idr
                    } else {
                        Priority::Ref
                    },
                    &frame,
                )
                .unwrap();
            sent_at.insert(next_fid, (now_us, n as u16));
            next_fid += 1;
            next_frame_us = (next_fid as u64 * 1_000_000) / 24;
        }
        while let Some(p) = wire1.peek() {
            if p.arrive_us > now_us {
                break;
            }
            let mut pkt = wire1.pop().unwrap();
            if pkt.to_rx {
                s1_rx.on_datagram(now_us, &mut pkt.data);
            } else {
                s1_tx.on_datagram(now_us, &mut pkt.data);
            }
        }
        while let Some(p) = wire2.peek() {
            if p.arrive_us > now_us {
                break;
            }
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

        // Cut-through relay at Newark: forward every delivered packet immediately onto Hop 2!
        while s1_rx
            .recv_packet_with(now_us, |m, data| {
                support::check_video(m, data, &frame, sent_at[&m.frame_id]);
                let seq = s2_tx
                    .send_unit(
                        now_us,
                        m.frame_id,
                        m.frag_idx,
                        m.frag_count,
                        m.priority,
                        data,
                    )
                    .unwrap();
                assert_eq!(seq, m.seq);
                relay_sent.insert(seq, now_us);
            })
            .is_some()
        {}

        // Final Edge delivery at Tokyo!
        while s2_rx
            .recv_packet_with(now_us, |m, data| {
                let ts = relay_sent.remove(&m.seq).expect("unique relay packet");
                support::check_video(m, data, &frame, (ts, sent_at[&m.frame_id].1));
                let e = rx_done.entry(m.frame_id).or_insert((0, 0));
                e.0 += 1;
                e.1 = now_us;
            })
            .is_some()
        {}

        while let Some((_, n)) = s1_tx.poll_transmit(now_us, &mut tx_buf) {
            if !l1f.drop() {
                order += 1;
                wire1.push(Pkt {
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
                wire1.push(Pkt {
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
                wire2.push(Pkt {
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
                wire2.push(Pkt {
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

    let mut lost = 0u32;
    let mut lats = Vec::new();
    for fid in 0..total_frames {
        let (t0, want) = sent_at[&fid];
        match rx_done.get(&fid) {
            Some(&(got, done)) if got == want => lats.push(done.saturating_sub(t0)),
            _ => lost += 1,
        }
    }
    lats.sort_unstable();
    let p50 = lats.get(lats.len() / 2).copied().unwrap_or(0) as f64 / 1000.0;
    let p99 = lats.get(lats.len() * 99 / 100).copied().unwrap_or(0) as f64 / 1000.0;
    let st1 = s1_tx.stats();
    let st2 = s2_tx.stats();
    let ovh1 = 100.0
        * (st1.pkts_rexmit + st1.repairs_proactive_sent + st1.repairs_coded_arq_sent) as f64
        / st1.pkts_sent.max(1) as f64;
    let ovh2 = 100.0
        * (st2.pkts_rexmit + st2.repairs_proactive_sent + st2.repairs_coded_arq_sent) as f64
        / st2.pkts_sent.max(1) as f64;
    println!(
        "2-Hop 4K 160M London->NY->Tokyo (1%+1% loss, OWD 115ms): lost {}/{}  p50 {:.2}ms  p99 {:.2}ms  ovh hop1 {:.2}% / hop2 {:.2}%",
        lost, total_frames, p50, p99, ovh1, ovh2
    );
    assert_eq!(lost, 0);
    let budget_us = owd1 + owd2 + s1_rx.latency_us() + s2_rx.latency_us();
    assert!(p99 <= budget_us as f64 / 1000.0, "two-hop p99 {p99} ms");
    assert!(
        p50 < 130.0,
        "expected cut-through p50 near 115ms OWD + serial, got {p50:.2}ms"
    );
    let _ = (DeliveryMode::Immediate, FecMode::Adaptive);
}
