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
