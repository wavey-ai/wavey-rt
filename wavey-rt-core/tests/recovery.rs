use wavey_rt_core::{
    session::MAX_DATAGRAM_LEN,
    wire::{CommonHeader, PacketType},
    *,
};

fn pair() -> (Session, Session) {
    let cfg = SessionConfig {
        ring_slots: 64,
        max_bw_bps: 0,
        ..SessionConfig::mesh_audio(30_000)
    };
    (Session::new(cfg.clone()), Session::new(cfg))
}
fn packet(tx: &mut Session, t: u64) -> Vec<u8> {
    let mut buf = [0; MAX_DATAGRAM_LEN];
    let (_, n) = tx.poll_transmit(t, &mut buf).unwrap();
    buf[..n].to_vec()
}
fn send(tx: &mut Session, i: u32, t: u64) -> Vec<u8> {
    tx.send_unit(t, i, 0, 1, Priority::Audio, &[i as u8; 80])
        .unwrap();
    packet(tx, t)
}
fn recv(rx: &mut Session, t: u64) -> Option<u32> {
    rx.recv_packet_with(t, |m, _| m.seq)
}

#[test]
fn ack_while_repair_waits_preserves_source_and_metadata() {
    for enc in [false, true] {
        let cfg = SessionConfig {
            fec_mode: FecMode::FixedPpm(333_334),
            ..SessionConfig::mesh_audio(30_000)
        };
        let (mut a, mut b) = (cfg.clone(), cfg);
        if enc {
            a.crypto = Some(SessionCrypto::from_keys([1; 32], [2; 32]));
            b.crypto = Some(SessionCrypto::from_keys([2; 32], [1; 32]));
        }
        let (mut tx, mut rx) = (Session::new(a), Session::new(b));
        assert!(rx.on_datagram(11500, &mut send(&mut tx, 0, 9000)));
        assert_eq!(recv(&mut rx, 11500), Some(0));
        rx.on_timer(11500);
        let mut ack = packet(&mut rx, 11500);
        tx.send_unit(11500, 1, 0, 1, Priority::Audio, &[2; 160])
            .unwrap();
        let _lost = packet(&mut tx, 11500);
        let mut last = send(&mut tx, 2, 14000);
        assert!(tx.on_datagram(14001, &mut ack));
        let mut repair = packet(&mut tx, 14004);
        if CommonHeader::decode(&repair).unwrap().pkt_type == PacketType::PathProbe {
            repair = packet(&mut tx, 14004);
        }
        assert!(rx.on_datagram(16500, &mut last));
        assert!(rx.on_datagram(16504, &mut repair));
        rx.recv_packet_with(16504, |m, p| {
            assert_eq!(
                (
                    m.frame_id,
                    m.frag_idx,
                    m.frag_count,
                    m.priority,
                    m.sender_ts_us
                ),
                (1, 0, 1, Priority::Audio, 11500)
            );
            assert!(m.recovered_by_fec);
            assert_eq!(p, [2; 160]);
        })
        .unwrap();
        assert_eq!(recv(&mut rx, 16504), Some(2));
    }
}

#[test]
fn startup_waits_for_zero_and_accepts_early_repairs() {
    let (mut tx, mut rx) = pair();
    tx.send_frame(1000, 0, Priority::Idr, &[8; 2000]).unwrap();
    let mut first = packet(&mut tx, 1000);
    let mut last = packet(&mut tx, 1000);
    rx.on_datagram(2000, &mut last);
    assert_eq!(recv(&mut rx, 2000), None);
    rx.on_datagram(2010, &mut first);
    assert_eq!(recv(&mut rx, 2010), Some(0));
    assert_eq!(recv(&mut rx, 2010), Some(1));

    let mut tx = Session::new(SessionConfig {
        max_bw_bps: 0,
        fec_mode: FecMode::FixedPpm(400_000),
        ..SessionConfig::mesh_audio(30_000)
    });
    let mut rx = pair().1;
    let _lost = send(&mut tx, 0, 1000);
    let mut b = send(&mut tx, 1, 2000);
    let mut c = send(&mut tx, 2, 3000);
    rx.on_datagram(4000, &mut packet(&mut tx, 3000));
    rx.on_datagram(4010, &mut b);
    rx.on_datagram(4020, &mut c);
    assert_eq!(
        rx.recv_packet_with(4020, |m, p| (m.seq, m.recovered_by_fec, p.len())),
        Some((0, true, 80))
    );
}
#[test]
fn gaps_cross_the_ring_without_losing_fresh_packets() {
    for gap in [63, 64, 65] {
        let (mut tx, mut rx) = pair();
        for i in 0..=gap + 10 {
            let t = i as u64 * 10_000;
            let mut d = send(&mut tx, i, t);
            if i == 0 || i > gap {
                rx.on_datagram(t + 500, &mut d);
                assert_eq!(recv(&mut rx, t + 500), Some(i));
            }
        }
        assert_eq!(rx.stats().pkts_dropped, gap as u64);
    }
}
#[test]
fn early_jump_does_not_discard_queued_media() {
    let (mut tx, mut rx) = pair();
    let mut p = send(&mut tx, 0, 1000);
    rx.on_datagram(2000, &mut p);
    let mut next = send(&mut tx, 1, 2000);
    next[8..12].copy_from_slice(&70u32.to_be_bytes());
    rx.on_datagram(50000, &mut next);
    assert_eq!(recv(&mut rx, 50000), Some(0));
    assert_eq!(rx.stats().out_of_window, 1);
}
#[test]
fn tail_expires_once_and_poll_can_sleep() {
    let (mut tx, mut rx) = pair();
    tx.send_frame(1000, 1, Priority::Ref, &[5; 2000]).unwrap();
    rx.on_datagram(2000, &mut packet(&mut tx, 1000));
    assert_eq!(recv(&mut rx, 2000), Some(0));
    for t in [6000, 32000, 32001, 72000] {
        rx.on_timer(t);
        while rx.poll_transmit(t, &mut [0; MAX_DATAGRAM_LEN]).is_some() {}
        assert_eq!(recv(&mut rx, t), None);
        assert!(rx.next_timeout_us(t).is_none_or(|due| due > t));
    }
    assert_eq!(rx.stats().pkts_dropped, 1);
}
#[test]
fn invalid_units_do_not_consume_sequences() {
    for mtu in [80, 1316, 1456] {
        let mut s = Session::new(SessionConfig {
            max_payload: mtu,
            ring_slots: 64,
            ..SessionConfig::default()
        });
        assert_eq!(
            s.try_send_unit(0, 1, 0, 1, Priority::Audio, &vec![0; mtu + 1]),
            Err(SendError::TooLarge)
        );
        assert_eq!(
            s.try_send_unit(0, 1, 1, 1, Priority::Audio, &[]),
            Err(SendError::InvalidFragment)
        );
        assert_eq!(
            s.try_send_unit(0, 1, 0, 1, Priority::Audio, &vec![0; mtu]),
            Ok(0)
        );
    }
}
#[test]
fn duplicate_paths_carry_valid_encrypted_copies() {
    let mut tx = Session::new(SessionConfig {
        path_policy: PathPolicy::FullDuplicate,
        crypto: Some(SessionCrypto::from_keys([1; 32], [2; 32])),
        ..SessionConfig::mesh_audio(30_000)
    });
    let mut rx = Session::new(SessionConfig {
        crypto: Some(SessionCrypto::from_keys([2; 32], [1; 32])),
        ..SessionConfig::mesh_audio(30_000)
    });
    for id in 0..2 {
        tx.paths_mut()
            .add_or_update(id, format!("127.0.0.1:900{id}").parse().unwrap(), 0);
    }
    tx.send_unit(1000, 0, 0, 1, Priority::Audio, &[42; 80])
        .unwrap();
    for id in 0..2 {
        let mut buf = [0; MAX_DATAGRAM_LEN];
        let (path, n) = tx.poll_transmit(1000 + id as u64 * 5, &mut buf).unwrap();
        assert_eq!((path, buf[1]), (id, id));
        assert!(rx.on_datagram(2000 + id as u64, &mut buf[..n]));
    }
    assert_eq!(recv(&mut rx, 3000), Some(0));
    assert_eq!(recv(&mut rx, 3000), None);
    assert_eq!(rx.stats().pkts_dup, 1);
}
/// The associated data of a repair is made of its header, once for each path, and
/// not read back from the datagram: the receiver has to take both copies.
#[test]
fn duplicate_paths_carry_valid_encrypted_repairs() {
    let mut tx = Session::new(SessionConfig {
        max_bw_bps: 0,
        path_policy: PathPolicy::FullDuplicate,
        fec_mode: FecMode::FixedPpm(400_000),
        crypto: Some(SessionCrypto::from_keys([1; 32], [2; 32])),
        ..SessionConfig::mesh_audio(30_000)
    });
    // One receiver for each path, so that both need the repair.
    let mut rx = [0, 1].map(|_| {
        Session::new(SessionConfig {
            crypto: Some(SessionCrypto::from_keys([2; 32], [1; 32])),
            ..SessionConfig::mesh_audio(30_000)
        })
    });
    for id in 0..2 {
        tx.paths_mut()
            .add_or_update(id, format!("127.0.0.1:900{id}").parse().unwrap(), 0);
    }
    let mut repairs = [0; 2];
    for i in 0..3 {
        let t = 1000 * (i as u64 + 1);
        tx.send_unit(t, i, 0, 1, Priority::Audio, &[i as u8; 80])
            .unwrap();
        for k in 0..20 {
            let mut buf = [0; MAX_DATAGRAM_LEN];
            let Some((path, n)) = tx.poll_transmit(t + k, &mut buf) else {
                continue;
            };
            assert_eq!(buf[1], path);
            let common = CommonHeader::decode(&buf[..n]).unwrap();
            // The first packet is lost on both paths.
            if common.pkt_type == PacketType::SourceData && common.seq == 0 {
                continue;
            }
            repairs[path as usize] += usize::from(common.pkt_type == PacketType::CodedRepair);
            let taken = rx[path as usize].on_datagram(t + 1000, &mut buf[..n]);
            assert!(taken, "{:?} on path {path}", common.pkt_type);
        }
    }
    assert_eq!(repairs, [1, 1]);
    for rx in &mut rx {
        assert_eq!(
            rx.recv_packet_with(4020, |m, p| (m.seq, m.recovered_by_fec, p.to_vec())),
            Some((0, true, vec![0; 80]))
        );
    }
}
#[test]
fn receiver_wraps_and_reports_the_right_gap() {
    let (mut tx, mut rx) = pair();
    rx.start_receiver_at(u32::MAX - 1);
    for seq in [u32::MAX - 1, 0, u32::MAX] {
        let mut data = send(&mut tx, 1, 1000);
        data[8..12].copy_from_slice(&seq.to_be_bytes());
        rx.on_datagram(2000, &mut data);
    }
    for seq in [u32::MAX - 1, u32::MAX, 0] {
        assert_eq!(recv(&mut rx, 3000), Some(seq));
    }
    let mut first = send(&mut tx, 4, 90000);
    first[8..12].copy_from_slice(&66u32.to_be_bytes());
    rx.on_datagram(91000, &mut first);
    assert_eq!(recv(&mut rx, 91000), Some(66));
    assert_eq!(rx.stats().pkts_dropped, 65);
}

#[test]
fn idle_receiver_sleeps_after_ack_and_replies_to_a_lost_ack_probe() {
    let (mut tx, mut rx) = pair();
    let mut original = send(&mut tx, 0, 1_000);
    assert!(rx.on_datagram(2_000, &mut original));
    assert_eq!(recv(&mut rx, 2_000), Some(0));
    rx.on_timer(12_000);
    let _lost = packet(&mut rx, 12_000);
    for t in [22_000, 32_000, 42_000, 52_000] {
        rx.on_timer(t);
        while rx.poll_transmit(t, &mut [0; MAX_DATAGRAM_LEN]).is_some() {}
    }
    assert_eq!(rx.next_timeout_us(52_000), None);
    assert!(rx.on_datagram(70_000, &mut original));
    rx.on_timer(70_000);
    let ack = packet(&mut rx, 70_000);
    assert_eq!(
        CommonHeader::decode(&ack).unwrap().pkt_type,
        PacketType::Feedback
    );
    assert_eq!(rx.next_timeout_us(70_000), None);
}

#[test]
fn auto_mode_delivers_immediately_when_clean_and_holds_under_loss() {
    use wavey_rt_core::OptimizeFor;
    let base = SessionConfig {
        latency_us: 100_000,
        pacer_quantum_us: 0,
        ..SessionConfig::default()
    }
    .with_optimize_for(OptimizeFor::Auto);
    let mut tx = Session::new(base.clone());
    let mut rx = Session::new(base);

    // Clean link: packet 0 arrives at t=10ms and delivers immediately (well before 100ms TSBPD).
    tx.send_unit(0, 0, 0, 1, Priority::Idr, b"clean").unwrap();
    let mut p0 = packet(&mut tx, 0);
    assert!(rx.on_datagram(10_000, &mut p0));
    let got = rx.recv_packet_with(10_000, |m, d| (m.seq, d.to_vec()));
    assert_eq!(got, Some((0, b"clean".to_vec())));

    // Introduce a hole (packet 1 lost, packet 2 arrives): Auto holds packet 2 until packet 1 recovers.
    tx.send_unit(10_000, 1, 0, 1, Priority::Ref, b"lost")
        .unwrap();
    let mut p1 = packet(&mut tx, 10_000);
    tx.send_unit(12_000, 2, 0, 1, Priority::Ref, b"after")
        .unwrap();
    let mut p2 = packet(&mut tx, 12_000);
    assert!(rx.on_datagram(22_000, &mut p2));
    assert!(rx.recv_packet_with(22_000, |_, _| ()).is_none());

    // Once packet 1 arrives, both recover in order.
    assert!(rx.on_datagram(30_000, &mut p1));
    let r1 = rx.recv_packet_with(135_000, |m, d| (m.seq, d.to_vec()));
    let r2 = rx.recv_packet_with(135_000, |m, d| (m.seq, d.to_vec()));
    assert_eq!(r1, Some((1, b"lost".to_vec())));
    assert_eq!(r2, Some((2, b"after".to_vec())));
}

#[test]
fn clean_wan_zero_overhead_no_spurious_tail_probes() {
    use std::cmp::Ordering;
    use std::collections::BinaryHeap;
    #[derive(Clone, Eq, PartialEq)]
    struct Pkt {
        t: u64,
        ord: u64,
        to_rx: bool,
        data: Vec<u8>,
    }
    impl Ord for Pkt {
        fn cmp(&self, o: &Self) -> Ordering {
            o.t.cmp(&self.t).then_with(|| o.ord.cmp(&self.ord))
        }
    }
    impl PartialOrd for Pkt {
        fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
            Some(self.cmp(o))
        }
    }

    let owd = 35_000u64; // 70ms RTT WAN
    let mut cfg = SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        delivery_mode: DeliveryMode::Immediate,
        latency_us: 105_000,
        ring_slots: 8192,
        ..SessionConfig::default()
    };
    let mut tx = Session::new(cfg.clone());
    cfg.local_conn_id = 2;
    cfg.peer_conn_id = 1;
    let mut rx = Session::new(cfg);
    tx.seed_rtt_us(owd * 2);
    rx.seed_rtt_us(owd * 2);

    let frame = vec![0x47u8; 40_000];
    let mut wire = BinaryHeap::new();
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    let mut now = 0u64;
    let mut ord = 0u64;
    let mut fid = 0u32;
    let mut delivered = 0u64;
    let end = 1_200_000u64;

    while now <= end {
        if fid < 24 && now >= fid as u64 * 41_667 {
            tx.send_frame(now, fid, Priority::Ref, &frame).unwrap();
            fid += 1;
        }
        while wire.peek().is_some_and(|p: &Pkt| p.t <= now) {
            let mut p = wire.pop().unwrap();
            if p.to_rx {
                rx.on_datagram(now, &mut p.data);
            } else {
                tx.on_datagram(now, &mut p.data);
            }
        }
        tx.on_timer(now);
        rx.on_timer(now);
        while rx.recv_packet_with(now, |_, _| ()).is_some() {
            delivered += 1;
        }
        while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
            ord += 1;
            wire.push(Pkt {
                t: now + owd,
                ord,
                to_rx: true,
                data: buf[..n].to_vec(),
            });
        }
        while let Some((_, n)) = rx.poll_transmit(now, &mut buf) {
            ord += 1;
            wire.push(Pkt {
                t: now + owd,
                ord,
                to_rx: false,
                data: buf[..n].to_vec(),
            });
        }
        let mut next = end + 1;
        if fid < 24 {
            next = next.min(fid as u64 * 41_667);
        }
        if let Some(p) = wire.peek() {
            next = next.min(p.t);
        }
        if let Some(t) = tx.next_timeout_us(now) {
            next = next.min(t);
        }
        if let Some(t) = rx.next_timeout_us(now) {
            next = next.min(t);
        }
        now = if next <= now { now + 1 } else { next };
    }
    let st = tx.stats();
    assert_eq!(delivered, st.pkts_sent);
    assert_eq!(st.pkts_rexmit, 0, "clean WAN fired spurious tail probes");
    assert_eq!(st.repairs_proactive_sent, 0);
    assert_eq!(st.repairs_coded_arq_sent, 0);
}

#[test]
fn jitter_reordering_does_not_trigger_fec_spiral() {
    use std::cmp::Ordering;
    use std::collections::BinaryHeap;
    #[derive(Clone, Eq, PartialEq)]
    struct Pkt {
        t: u64,
        ord: u64,
        to_rx: bool,
        data: Vec<u8>,
    }
    impl Ord for Pkt {
        fn cmp(&self, o: &Self) -> Ordering {
            o.t.cmp(&self.t).then_with(|| o.ord.cmp(&self.ord))
        }
    }
    impl PartialOrd for Pkt {
        fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
            Some(self.cmp(o))
        }
    }

    let owd = 35_000u64;
    let mut cfg = SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        delivery_mode: DeliveryMode::Tsbpd,
        latency_us: 105_000,
        fec_window: 64,
        ring_slots: 16_384,
        ..SessionConfig::default()
    };
    let mut tx = Session::new(cfg.clone());
    cfg.local_conn_id = 2;
    cfg.peer_conn_id = 1;
    let mut rx = Session::new(cfg);
    tx.seed_rtt_us(owd * 2);
    rx.seed_rtt_us(owd * 2);

    let frame = vec![0x5Au8; 100_000];
    let mut wire = BinaryHeap::new();
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    let mut now = 0u64;
    let mut ord = 0u64;
    let mut fid = 0u32;
    let mut delivered = 0u64;
    let mut rng = 0xCAFE_1234u64;
    let mut next_jit = || -> i64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        // Deterministic ±8ms symmetric uniform jitter causing heavy reordering
        ((rng % 16_001) as i64) - 8_000
    };
    let end = 2_300_000u64;

    while now <= end {
        if fid < 48 && now >= fid as u64 * 41_667 {
            tx.send_frame(now, fid, Priority::Ref, &frame).unwrap();
            fid += 1;
        }
        while wire.peek().is_some_and(|p: &Pkt| p.t <= now) {
            let mut p = wire.pop().unwrap();
            if p.to_rx {
                rx.on_datagram(now, &mut p.data);
            } else {
                tx.on_datagram(now, &mut p.data);
            }
        }
        tx.on_timer(now);
        rx.on_timer(now);
        while rx.recv_packet_with(now, |_, _| ()).is_some() {
            delivered += 1;
        }
        while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
            ord += 1;
            let t = (now as i64 + owd as i64 + next_jit()).max(now as i64) as u64;
            wire.push(Pkt {
                t,
                ord,
                to_rx: true,
                data: buf[..n].to_vec(),
            });
        }
        while let Some((_, n)) = rx.poll_transmit(now, &mut buf) {
            ord += 1;
            let t = (now as i64 + owd as i64 + next_jit()).max(now as i64) as u64;
            wire.push(Pkt {
                t,
                ord,
                to_rx: false,
                data: buf[..n].to_vec(),
            });
        }
        let mut next = end + 1;
        if fid < 48 {
            next = next.min(fid as u64 * 41_667);
        }
        if let Some(p) = wire.peek() {
            next = next.min(p.t);
        }
        if let Some(t) = tx.next_timeout_us(now) {
            next = next.min(t);
        }
        if let Some(t) = rx.next_timeout_us(now) {
            next = next.min(t);
        }
        now = if next <= now { now + 1 } else { next };
    }
    let st = tx.stats();
    assert_eq!(delivered, st.pkts_sent);
    assert_eq!(
        st.repairs_proactive_sent, 0,
        "0%-loss jitter link triggered proactive FEC spiral!"
    );
    let extra = st.pkts_rexmit + st.repairs_coded_arq_sent;
    assert!(
        extra * 100 <= st.pkts_sent * 5,
        "jitter overhead too high: {extra}/{}",
        st.pkts_sent
    );
}

#[test]
fn single_outage_does_not_trigger_proactive_fec_explosion() {
    use std::cmp::Ordering;
    use std::collections::BinaryHeap;
    #[derive(Clone, Eq, PartialEq)]
    struct Pkt {
        t: u64,
        ord: u64,
        to_rx: bool,
        data: Vec<u8>,
    }
    impl Ord for Pkt {
        fn cmp(&self, o: &Self) -> Ordering {
            o.t.cmp(&self.t).then_with(|| o.ord.cmp(&self.ord))
        }
    }
    impl PartialOrd for Pkt {
        fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
            Some(self.cmp(o))
        }
    }

    let owd = 25_000u64; // 50ms RTT, 200ms (4x RTT) budget
    let mut cfg = SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        delivery_mode: DeliveryMode::Tsbpd,
        latency_us: 200_000,
        fec_window: 64,
        ring_slots: 16_384,
        ..SessionConfig::default()
    };
    let mut tx = Session::new(cfg.clone());
    cfg.local_conn_id = 2;
    cfg.peer_conn_id = 1;
    let mut rx = Session::new(cfg);
    tx.seed_rtt_us(owd * 2);
    rx.seed_rtt_us(owd * 2);

    let frame = vec![0x33u8; 200_000]; // ~152 pkts/frame (> fec_window=64)
    let mut wire = BinaryHeap::new();
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    let mut now = 0u64;
    let mut ord = 0u64;
    let mut fid = 0u32;
    let mut delivered = 0u64;
    let end = 1_500_000u64;

    while now <= end {
        if fid < 24 && now >= fid as u64 * 41_667 {
            tx.send_frame(now, fid, Priority::Ref, &frame).unwrap();
            fid += 1;
        }
        while wire.peek().is_some_and(|p: &Pkt| p.t <= now) {
            let mut p = wire.pop().unwrap();
            if p.to_rx {
                rx.on_datagram(now, &mut p.data);
            } else {
                tx.on_datagram(now, &mut p.data);
            }
        }
        tx.on_timer(now);
        rx.on_timer(now);
        while rx.recv_packet_with(now, |_, _| ()).is_some() {
            delivered += 1;
        }
        while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
            // Drop a 40ms blackout window [400ms..440ms) (~152 contiguous pkts)
            if !(400_000..440_000).contains(&now) {
                ord += 1;
                wire.push(Pkt {
                    t: now + owd,
                    ord,
                    to_rx: true,
                    data: buf[..n].to_vec(),
                });
            }
        }
        while let Some((_, n)) = rx.poll_transmit(now, &mut buf) {
            ord += 1;
            wire.push(Pkt {
                t: now + owd,
                ord,
                to_rx: false,
                data: buf[..n].to_vec(),
            });
        }
        let mut next = end + 1;
        if fid < 24 {
            next = next.min(fid as u64 * 41_667);
        }
        if let Some(p) = wire.peek() {
            next = next.min(p.t);
        }
        if let Some(t) = tx.next_timeout_us(now) {
            next = next.min(t);
        }
        if let Some(t) = rx.next_timeout_us(now) {
            next = next.min(t);
        }
        now = if next <= now { now + 1 } else { next };
    }
    let st = tx.stats();
    assert_eq!(delivered, st.pkts_sent, "outage did not recover 100%");
    assert_eq!(
        st.repairs_proactive_sent, 0,
        "contiguous blackout triggered proactive FEC explosion"
    );
}

#[test]
fn clean_spell_ramps_down_proactive_fec_to_zero() {
    let mut cfg = SessionConfig::mesh_audio(20_000);
    cfg.local_conn_id = 1;
    cfg.peer_conn_id = 2;
    let mut tx = Session::new(cfg.clone());
    cfg.local_conn_id = 2;
    cfg.peer_conn_id = 1;
    let mut rx = Session::new(cfg);
    tx.seed_rtt_us(70_000);
    rx.seed_rtt_us(70_000);

    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    let mut pro_before_clean = 0u64;
    let mut pro_at_s3 = 0u64;
    // 1ms audio: 0..1s 5% loss, 1..4s clean -> proactive FEC must reach 0 by s3!
    for ms in 0..4_000u64 {
        let now = ms * 1_000;
        tx.send_unit(now, ms as u32, 0, 1, Priority::Audio, &[0xAA; 80])
            .unwrap();
        while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
            let drop = ms < 1_000 && ms % 20 == 10;
            if !drop {
                rx.on_datagram(now + 35_000, &mut buf[..n]);
            }
        }
        tx.on_timer(now);
        rx.on_timer(now + 35_000);
        while let Some((_, n)) = rx.poll_transmit(now + 35_000, &mut buf) {
            tx.on_datagram(now + 70_000, &mut buf[..n]);
        }
        while rx.recv_packet_with(now + 35_000, |_, _| ()).is_some() {}
        if ms == 1_000 {
            pro_before_clean = tx.stats().repairs_proactive_sent;
        }
        if ms == 3_000 {
            pro_at_s3 = tx.stats().repairs_proactive_sent;
        }
    }
    let pro_final = tx.stats().repairs_proactive_sent;
    assert!(pro_before_clean > 50, "FEC should activate during 5% loss");
    assert_eq!(
        pro_final, pro_at_s3,
        "proactive FEC did not shed to 0% after 2s clean spell"
    );
}

#[test]
fn rtt_and_playout_clock_handle_lan_vbr_and_symmetric_jitter() {
    use wavey_rt_core::rtt::{PlayoutClock, RttEstimator};

    // 1. Seeded rttvar cap + 50us LAN support + peer sync.
    let mut rtt = RttEstimator::new();
    rtt.seed(250_000);
    assert!(rtt.rttvar_us() <= 5_000);
    let mut lan = RttEstimator::new();
    lan.update(80);
    assert_eq!(lan.srtt_us(), 80);
    let mut peer = RttEstimator::new();
    peer.sync_from_peer(70_000, 4_200);
    assert_eq!(peer.rttvar_us(), 4_200);

    // 2. PlayoutClock ignores one-sided +12ms VBR pacer queuing on clean links.
    let mut clk = PlayoutClock::new(105_000);
    let owd = 35_000u64;
    let queue_delays = [
        0, 7_000, 11_000, 12_000, 8_000, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    for (i, &q) in queue_delays.iter().enumerate() {
        let ts = i as u64 * 41_667;
        clk.observe(ts + owd + q, ts as u32);
    }
    let ts_check = 20 * 41_667u32;
    let dlv = clk.delivery_time_us(ts_check) - ts_check as i64;
    assert_eq!(dlv, 140_000, "VBR pacer queue shifted clean playout clock");

    // 3. PlayoutClock converges to exact OWD under symmetric ±5ms jitter regardless
    //    of whether sample #0 is an early (-12ms), neutral (0), or late (+12ms) outlier.
    let jitter_seq: [i64; 15] = [
        -4_000, 5_000, -2_000, 3_000, -6_000, 4_000, 1_000, -3_000, 2_000, -1_000, 6_000, -5_000,
        3_000, -2_000, -1_000,
    ];
    for first_jit in [-12_000i64, 0, 12_000] {
        let mut jc = PlayoutClock::new(105_000);
        jc.observe((owd as i64 + first_jit) as u64, 0);
        for (i, &j) in jitter_seq.iter().enumerate() {
            let ts = (i as u64 + 1) * 41_667;
            jc.observe((ts as i64 + owd as i64 + j) as u64, ts as u32);
        }
        let dlv = jc.delivery_time_us(1_000_000) - 1_000_000;
        assert!(
            (138_500..=141_500).contains(&dlv),
            "jitter clock biased for first_jit={first_jit}: dlv={dlv}"
        );
    }
}
