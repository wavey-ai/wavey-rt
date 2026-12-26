//! Receive-path unit tests that need access to session internals.

use super::*;
use crate::crypto::EphemeralKeypair;

fn pair(mut cfg: SessionConfig, encrypted: bool) -> (Session, Session) {
    let (tx_crypto, rx_crypto) = if encrypted {
        let a = EphemeralKeypair::generate();
        let b = EphemeralKeypair::generate();
        (
            Some(a.derive_session(&b.public_bytes(), Some(b"t"), true)),
            Some(b.derive_session(&a.public_bytes(), Some(b"t"), false)),
        )
    } else {
        (None, None)
    };
    cfg.local_conn_id = 1;
    cfg.peer_conn_id = 2;
    let mut tx_cfg = cfg.clone();
    tx_cfg.crypto = tx_crypto;
    let mut rx_cfg = cfg;
    rx_cfg.local_conn_id = 2;
    rx_cfg.peer_conn_id = 1;
    rx_cfg.crypto = rx_crypto;
    (Session::new(tx_cfg), Session::new(rx_cfg))
}

/// Everything the sender emits for `frames` frames of `frags` fragments, as
/// `(packet type, seq, datagram)` in emission order.
fn emit(tx: &mut Session, frames: u32, frags: usize) -> Vec<(PacketType, u32, Vec<u8>)> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; MAX_DATAGRAM_LEN];
    let payload = vec![0xA5u8; tx.cfg.max_payload * frags];
    let mut now = 1_000u64;
    for fid in 0..frames {
        tx.send_frame(now, fid, Priority::Ref, &payload).unwrap();
        for _ in 0..10_000 {
            now += 50;
            tx.on_timer(now);
            while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
                let h = CommonHeader::decode(&buf[..n]).unwrap();
                out.push((h.pkt_type, h.seq, buf[..n].to_vec()));
            }
            if tx.snd_next_new == tx.snd_next_seq && tx.snd_proactive_repairs.is_empty() {
                break;
            }
        }
    }
    out
}

#[test]
fn forged_source_data_does_not_create_receive_ring() {
    let (mut tx, mut rx) = pair(SessionConfig::default(), true);
    let pkts = emit(&mut tx, 1, 3);
    let (_, _, genuine) = pkts
        .iter()
        .find(|p| p.0 == PacketType::SourceData)
        .unwrap();

    // Right connection id, right shape, wrong tag: must be rejected before
    // the session allocates anything for the receive direction.
    let mut forged = genuine.clone();
    let last = forged.len() - 1;
    forged[last] ^= 0x55;
    assert!(!rx.on_datagram(5_000, &mut forged));
    assert!(!rx.rcv.is_init());
    assert!(!rx.rcv_init);

    let mut ok = genuine.clone();
    assert!(rx.on_datagram(5_000, &mut ok));
    assert!(rx.rcv.is_init());
    assert!(rx.rcv_init);
    assert_eq!(rx.stats().pkts_recv, 1);
    // The first packet went through the copy path; the second decrypts
    // straight into the slab (ring now exists).
    let (_, _, second) = pkts
        .iter()
        .filter(|p| p.0 == PacketType::SourceData)
        .nth(1)
        .unwrap();
    assert!(rx.on_datagram(5_010, &mut second.clone()));
    let mut got = Vec::new();
    while rx
        .recv_packet_with(10_000_000, |m, d| got.push((m.seq, d.to_vec())))
        .is_some()
    {}
    assert_eq!(got.len(), 2);
    assert!(got.iter().all(|(_, d)| d.iter().all(|&b| b == 0xA5)));
}

#[test]
fn new_receive_store_holds_no_slots() {
    let (_, mut rx) = pair(
        SessionConfig {
            ring_slots: 4_096,
            ..SessionConfig::default()
        },
        false,
    );
    assert!(!rx.rcv.is_init());
    rx.prealloc_rx();
    assert!(rx.rcv.is_init());
    // Storage for 256 packets is set aside, none of it in use.
    assert_eq!(rx.rcv.in_use(), (0, 0));
    assert_eq!(rx.rcv.parked(), (5, 256usize.div_ceil(12) + 1));
    assert!((0..5_000).all(|seq| rx.rcv.slot(seq).is_none() && !rx.rcv.present(seq)));
    assert!(rx.credits.is_empty() && rx.credits.capacity() >= PREALLOC_CREDITS);
}

/// FEC fills a never-NAKed hole (loss credited), then the original turns up:
/// the credit is undone and the measured reorder delay comes from the hole's
/// detection time, which the credit remembers.
#[test]
fn reordered_original_after_fec_recovery_undoes_loss_credit() {
    let cfg = SessionConfig {
        fec_mode: FecMode::FixedPpm(500_000),
        fec_window: 8,
        max_bw_bps: 0,
        latency_us: 400_000,
        ..SessionConfig::default()
    };
    let (mut tx, mut rx) = pair(cfg, false);
    let pkts = emit(&mut tx, 6, 8);
    assert!(pkts.iter().any(|p| p.0 == PacketType::CodedRepair));

    // Hold back one source packet that has a proactive repair both before it
    // (so the first NAK is held for in-band FEC) and after it (to recover it).
    let first_repair = pkts
        .iter()
        .position(|p| p.0 == PacketType::CodedRepair)
        .unwrap();
    let held_at = (first_repair + 1..pkts.len())
        .find(|&i| {
            pkts[i].0 == PacketType::SourceData
                && pkts[i + 1..].iter().any(|p| p.0 == PacketType::CodedRepair)
        })
        .unwrap();
    let held_seq = pkts[held_at].1;
    let idx = rx.rcv_index(held_seq);

    let mut now = 100_000u64;
    let mut detected_at = None;
    for (i, (_, _, d)) in pkts.iter().enumerate() {
        if i == held_at {
            continue;
        }
        now += 100;
        let had_hole = !rx.holes.is_empty();
        rx.on_datagram(now, &mut d.clone());
        if detected_at.is_none() && !had_hole && !rx.holes.is_empty() {
            detected_at = Some(now);
        }
        if rx.stats().pkts_fec_recovered == 1 {
            break;
        }
    }
    let detected_at = detected_at.expect("gap seen");
    assert_eq!(rx.stats().pkts_fec_recovered, 1, "FEC recovered the held packet");
    assert!(rx.rcv.get(held_seq).unwrap().fec_recovered());
    assert_eq!(rx.credits.len(), 1);
    assert_eq!(
        rx.credits.get(idx),
        Some(Credit {
            detected_us: detected_at,
            seq: held_seq,
            confirmed: true,
        })
    );
    assert_eq!(rx.observed_reorder_us, 0);
    let lost_before = rx.win_net_lost;

    // The original arrives 3 ms after the gap was noticed.
    let arrive = detected_at + 3_000;
    rx.on_datagram(arrive, &mut pkts[held_at].2.clone());
    assert_eq!(rx.observed_reorder_us, 3_000);
    assert_eq!(rx.win_net_lost, lost_before - 1);
    assert_eq!(rx.win_false_lost, 1);
    assert!(rx.rcv.get(held_seq).unwrap().fec_recovered());
    assert!(rx.credits.is_empty());
    assert_eq!(rx.stats().pkts_dup, 1);
}

/// The receive direction takes its memory on first use; `prealloc_rx` is the
/// opt-in that takes it up front (block table, slots and pages, FEC decoder
/// rows, FEC credit table, hole table, NAK-copy queue, feedback buffers). The
/// allocator-call count under loss is checked in `tests/rx_prealloc.rs`.
#[test]
fn receive_side_memory_is_taken_by_use_or_by_prealloc_rx() {
    let (_, mut rx) = pair(SessionConfig::default(), false);
    assert!(!rx.rcv.is_init());
    assert_eq!(rx.credits.capacity(), 0);
    assert!(rx.holes.is_empty());
    assert_eq!(rx.holes.capacity(), 0);
    // `warm_up` makes four control buffers; `prealloc_rx` keeps them and
    // tops the pool up to eight.
    rx.warm_up();
    let warm = rx.ctrl_spare.len();
    rx.prealloc_rx();
    let parked = rx.rcv.parked();
    assert!(rx.rcv.is_init() && parked.0 >= 5 && parked.1 >= 23);
    assert!(rx.credits.capacity() >= PREALLOC_CREDITS);
    assert!(rx.holes.capacity() >= PREALLOC_HOLES);
    assert!(rx.nak_copies.capacity() >= 256);
    assert_eq!((warm, rx.ctrl_spare.len()), (WARM_CTRL_BUFS, 8));
    assert_eq!(MAX_FEEDBACK_DGRAM_LEN, 572);
    // Idempotent: a second call keeps what is stored, and counts it.
    rx.rcv.store(7, SourceMeta::default(), &[], false, false);
    rx.prealloc_rx();
    assert!(rx.rcv.present(7));
    assert_eq!(rx.rcv.in_use(), (1, 1));
    assert_eq!(rx.rcv.parked(), (parked.0 - 1, parked.1 - 1));

    // Without `warm_up` it provides the feedback buffers itself.
    let (_, mut rx) = pair(SessionConfig::default(), false);
    rx.prealloc_rx();
    assert_eq!(rx.ctrl_spare.len(), 8);
    assert!(rx.ctrl_spare.iter().all(|b| b.capacity() >= MAX_FEEDBACK_DGRAM_LEN));

    // A session that never calls it still receives and recovers with FEC.
    let cfg = SessionConfig {
        fec_mode: FecMode::FixedPpm(500_000),
        fec_window: 8,
        max_bw_bps: 0,
        ..SessionConfig::default()
    };
    let (mut tx, mut rx) = pair(cfg, false);
    let pkts = emit(&mut tx, 4, 8);
    let skip = pkts
        .iter()
        .position(|p| p.0 == PacketType::SourceData && p.1 == 5)
        .unwrap();
    let mut now = 50_000;
    for (i, (_, _, d)) in pkts.iter().enumerate() {
        if i != skip {
            now += 100;
            rx.on_datagram(now, &mut d.clone());
        }
    }
    assert_eq!(rx.stats().pkts_fec_recovered, 1);
    let mut n = 0;
    while rx.recv_packet_with(10_000_000, |_, _| n += 1).is_some() {}
    assert_eq!(n, 32);
}

/// Drops everything the session has queued to send.
fn drain(s: &mut Session, now: u64) {
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    while s.poll_transmit(now, &mut buf).is_some() {}
}

/// The next queued datagram, which must be a feedback (decoded when clear).
fn pop_feedback(rx: &mut Session, now: u64) -> (Vec<u8>, Option<Feedback>) {
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    let (_, n) = rx.poll_transmit(now, &mut buf).expect("a feedback datagram");
    let h = CommonHeader::decode(&buf[..n]).unwrap();
    assert_eq!(h.pkt_type, PacketType::Feedback);
    let fb = (!rx.is_encrypted()).then(|| {
        Feedback::decode(&buf[COMMON_HDR_LEN..COMMON_HDR_LEN + h.payload_len as usize]).unwrap()
    });
    (buf[..n].to_vec(), fb)
}

/// The SACK scan stops at the highest sequence seen; the bitmap must equal a
/// scan of the full 64-sequence window. (No window retire here: see
/// `sack_after_backward_retire_reports_only_stored_packets`.)
#[test]
fn sack_bitmap_matches_full_window_scan() {
    let cfg = SessionConfig {
        fec_mode: FecMode::Off,
        max_bw_bps: 0,
        latency_us: 30_000_000,
        ring_slots: 1_024,
        ..SessionConfig::default()
    };
    let (mut tx, mut rx) = pair(cfg, false);
    let pkts = emit(&mut tx, 40, 10);
    let mut rng = 0x1234_5678_9abc_def1u64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mut now = 10_000u64;
    let mut held: Vec<Vec<u8>> = Vec::new();
    let mut with_gaps = 0;
    for (ty, _, d) in &pkts {
        assert_eq!(*ty, PacketType::SourceData);
        match next() % 10 {
            0 | 1 => continue,           // lost
            2 => held.push(d.clone()),   // late
            _ => {
                now += 20;
                rx.on_datagram(now, &mut d.clone());
            }
        }
        if next() % 7 == 0 {
            if let Some(mut d) = held.pop() {
                now += 20;
                rx.on_datagram(now, &mut d);
            }
        }
        drain(&mut rx, now);
        rx.queue_feedback_packet(now, &[]);
        let fb = pop_feedback(&mut rx, now).1.unwrap();
        let mut want = 0u64;
        for bit in 0..64u32 {
            let seq = rx.rcv_contig.wrapping_add(1 + bit);
            if rx.rcv.slot(seq).is_some_and(|s| s.occupied() && s.seq() == seq) {
                want |= 1 << bit;
            }
        }
        assert_eq!(fb.sack_bits, want);
        assert_eq!(fb.ack_seq, rx.rcv_contig);
        with_gaps += u32::from(want != 0);
    }
    assert!(with_gaps > 100, "only {with_gaps} feedbacks carried SACK bits");
}

#[test]
fn feedback_datagram_is_exactly_sized_and_accepted() {
    for encrypted in [false, true] {
        let cfg = SessionConfig {
            max_bw_bps: 0,
            ..SessionConfig::default()
        };
        let (mut tx, mut rx) = pair(cfg, encrypted);
        let pkts = emit(&mut tx, 1, 4);
        for (_, _, d) in &pkts {
            rx.on_datagram(2_000, &mut d.clone());
        }
        let tag = if encrypted { AEAD_TAG_LEN } else { 0 };
        for count in [0usize, 1, 5, 64, 70] {
            let naks: Vec<(u32, u32)> = (0..count as u32).map(|i| (1000 + i * 3, 1001 + i * 3)).collect();
            drain(&mut rx, 3_000);
            // Fresh buffers and recycled ones (longer and shorter than needed).
            for spare in [None, Some(vec![0xEEu8; 600]), Some(vec![0xEEu8; 20])] {
                rx.ctrl_spare.clear();
                rx.ctrl_spare.extend(spare);
                rx.queue_feedback_packet(3_000, &naks);
                let (buf, fb) = pop_feedback(&mut rx, 3_000);
                let sent = count.min(MAX_FEEDBACK_NAKS);
                assert_eq!(buf.len(), COMMON_HDR_LEN + 28 + sent * 8 + tag);
                if let Some(fb) = fb {
                    assert_eq!(fb.naks, naks[..sent]);
                    assert_eq!(fb.ack_seq, rx.rcv_contig);
                } else {
                    let before = tx.stats().feedback_recv;
                    assert!(tx.on_datagram(4_000, &mut buf.clone()));
                    assert_eq!(tx.stats().feedback_recv, before + 1);
                }
            }
        }
    }
}

#[test]
fn loss_window_still_closes_and_reacts_after_fast_exit() {
    let (_, mut rx) = pair(SessionConfig::default(), false);
    // Clean packets: nothing happens until the 128-packet window closes.
    for i in 1..128u64 {
        rx.record_loss_stats(i * 100, 1, 0);
        assert_eq!(rx.win_expected, i as u32);
    }
    assert_eq!(rx.clean_windows, 0);
    rx.record_loss_stats(20_000, 1, 0);
    assert_eq!((rx.win_expected, rx.win_start_us, rx.clean_windows), (0, 20_000, 1));

    // Undo credit (net lost below zero) takes the fast exit and is kept.
    rx.win_net_lost = -3;
    rx.record_loss_stats(20_100, 10, 0);
    assert_eq!((rx.win_expected, rx.win_net_lost), (10, -3));

    // First confirmed loss: the cold-start reaction still fires.
    rx.win_net_lost = 0;
    rx.record_loss_stats(25_000, 30, 0);
    assert_eq!(rx.rcv_loss_ppm, 0);
    rx.record_loss_stats(25_100, 1, 1);
    assert_eq!(rx.rcv_loss_ppm, 1_000_000 / 41);
    assert!(rx.fb_pending_immediate);
}

/// Feeds the same datagrams to two receivers and drains one per packet and
/// one in batches: same packets, same metadata, same payloads, same state.
#[test]
fn batch_delivery_equals_per_packet_delivery() {
    for mode in [DeliveryMode::Tsbpd, DeliveryMode::Immediate, DeliveryMode::Auto] {
        let cfg = SessionConfig {
            fec_mode: FecMode::Off,
            max_bw_bps: 0,
            latency_us: 20_000,
            delivery_mode: mode,
            ring_slots: 256,
            ..SessionConfig::default()
        };
        let (mut tx, mut a) = pair(cfg.clone(), false);
        let (_, mut b) = pair(cfg, false);
        let pkts = emit(&mut tx, 12, 9);
        let mut now = 10_000u64;
        let (mut got_a, mut got_b) = (Vec::new(), Vec::new());
        let mut batches = Vec::new();
        for (i, (_, seq, d)) in pkts.iter().enumerate() {
            now += 700;
            // Lose a few, so head holes block and later expire.
            if *seq % 13 != 5 {
                a.on_datagram(now, &mut d.clone());
                b.on_datagram(now, &mut d.clone());
            }
            if i % 4 == 3 || i + 1 == pkts.len() {
                let t = if i + 1 == pkts.len() { now + 1_000_000 } else { now };
                a.on_timer(t);
                b.on_timer(t);
                while let Some(x) = a.recv_packet_with(t, |m, d| (m, d.to_vec())) {
                    got_a.push(x);
                }
                loop {
                    let n = b.recv_batch_with(t, 5, |m, d| got_b.push((m, d.to_vec())));
                    batches.push(n);
                    if n < 5 {
                        break;
                    }
                }
                assert_eq!(got_a, got_b, "{mode:?} at packet {i}");
                assert_eq!(a.next_timeout_us(t), b.next_timeout_us(t));
                assert_eq!((a.rcv_start, a.rcv_contig, a.buffered), (b.rcv_start, b.rcv_contig, b.buffered));
                assert_eq!((a.rcv.floor(), a.rcv.in_use()), (b.rcv.floor(), b.rcv.in_use()));
                let (sa, sb) = (a.stats(), b.stats());
                assert_eq!((sa.pkts_dropped, sa.pkts_recv), (sb.pkts_dropped, sb.pkts_recv));
                drain(&mut a, t);
                drain(&mut b, t);
            }
        }
        assert!(got_a.len() > 90, "{mode:?}: {} delivered", got_a.len());
        assert!(a.stats().pkts_dropped > 0);
        assert!(batches.contains(&5), "the cap was never hit");
        assert_eq!(b.recv_batch_with(now + 2_000_000, 0, |_, _| panic!("max 0")), 0);
    }
}

#[test]
fn batch_delivery_respects_tsbpd_release_time() {
    let cfg = SessionConfig {
        fec_mode: FecMode::Off,
        max_bw_bps: 0,
        latency_us: 50_000,
        ..SessionConfig::default()
    };
    let (mut tx, mut rx) = pair(cfg, false);
    // Nothing received yet.
    assert_eq!(rx.recv_batch_with(1, 64, |_, _| panic!("nothing to deliver")), 0);
    let pkts = emit(&mut tx, 2, 6);
    for (_, _, d) in &pkts {
        rx.on_datagram(10_000, &mut d.clone());
    }
    let release = |rx: &Session, seq: u32| {
        let s = rx.rcv.get(seq).unwrap();
        rx.playout.delivery_time_us(s.timestamp_us()) as u64
    };
    let due = release(&rx, 0);
    assert!(due > 10_000);
    assert_eq!(rx.recv_batch_with(due - 1, 64, |_, _| panic!("early")), 0);
    // The whole first frame is released together at its deadline...
    let mut seen = Vec::new();
    let n = rx.recv_batch_with(due, 64, |m, d| {
        assert_eq!(m.delivery_us, due as i64);
        assert_eq!(d.len(), m.len);
        seen.push((m.frame_id, m.frag_idx));
    });
    assert_eq!(n, 6);
    assert_eq!(seen, (0..6).map(|i| (0, i)).collect::<Vec<_>>());
    // ...and the second frame at its own, later one.
    let due2 = release(&rx, 6);
    assert!(due2 > due);
    assert_eq!(rx.recv_batch_with(due2 - 1, 4, |_, _| panic!("early")), 0);
    assert_eq!(rx.recv_batch_with(due2, 4, |_, _| ()), 4);
    assert_eq!(rx.recv_batch_with(due2, 4, |_, _| ()), 2);
    assert!(!rx.has_buffered_media());
}

/// A cleartext single-fragment source datagram for connection 2, built by
/// hand so a test can pick any sequence number.
fn source_dgram(seq: u32, ts: u32, fill: u8, len: usize) -> Vec<u8> {
    let mut d = vec![fill; MEDIA_HDR_LEN + len];
    SourceHeader {
        common: CommonHeader {
            pkt_type: PacketType::SourceData,
            flags: 0,
            path_id: 0,
            payload_len: len as u16,
            conn_id: 2,
            seq,
            timestamp_us: ts,
        },
        frame_id: seq,
        frag_idx: 0,
        frag_count: 1,
    }
    .encode(&mut d)
    .unwrap();
    d
}

/// Delivers everything ready at `now` as `(seq, payload)`.
fn drain_media(rx: &mut Session, now: u64) -> Vec<(u32, Vec<u8>)> {
    let mut got = Vec::new();
    rx.on_timer(now);
    while rx
        .recv_packet_with(now, |m, d| got.push((m.seq, d.to_vec())))
        .is_some()
    {}
    drain(rx, now);
    got
}

/// A receiver that delivered sequences 0..=9, was then pulled 2^31 ahead by
/// one stray datagram and came back to sequence 4: `rcv_start == 4`, nothing
/// buffered, and nothing left of the delivered 5..=9.
fn receiver_retired_back_to_4() -> Session {
    let cfg = SessionConfig {
        fec_mode: FecMode::Off,
        max_bw_bps: 0,
        latency_us: 20_000,
        ring_slots: 64,
        ..SessionConfig::default()
    };
    let (_, mut rx) = pair(cfg, false);
    for seq in 0..10u32 {
        assert!(rx.on_datagram(10_000, &mut source_dgram(seq, 1_000, seq as u8 + 1, 100)));
    }
    let got = drain_media(&mut rx, 1_000_000);
    assert_eq!(got.len(), 10);
    assert_eq!((rx.rcv_start, rx.buffered), (10, 0));

    // The window is idle, so a sequence half the number space ahead retires
    // it forward (a forged datagram, or an old one with a flipped top bit).
    // 2^31 - 6 ahead of 10 is the furthest "ahead" that still leaves 4 ahead
    // of it in turn.
    assert!(rx.on_datagram(2_000_000, &mut source_dgram(0x8000_0004, 2_000_000, 0xEE, 100)));
    assert_eq!(rx.rcv_start, 0x8000_0004);
    assert_eq!(drain_media(&mut rx, 3_000_000).len(), 1);
    assert_eq!(rx.buffered, 0);

    // A real retransmission now looks 2^31 ahead again: the window retires
    // back, below sequences that were stored before the excursion.
    assert!(rx.on_datagram(4_000_000, &mut source_dgram(4, 4_000_000, 0x44, 100)));
    assert_eq!(rx.rcv_start, 4);
    for seq in 5..10u32 {
        assert!(!rx.rcv.present(seq), "slot {seq} is stale");
    }
    rx
}

/// Slots left over from before a window restart must not count as stored:
/// base delivered them (a slice panic, or `buffered` underflow and stale slab
/// bytes) and rejected the real packets for those sequences as duplicates.
#[test]
fn backward_window_retire_does_not_resurrect_delivered_slots() {
    let mut rx = receiver_retired_back_to_4();
    // The packet that retired the window was stored, not dropped as a
    // duplicate of the stale slot.
    assert_eq!((rx.buffered, rx.stats().pkts_dup), (1, 0));
    assert_eq!(rx.rcv_contig, 5, "stale slots 5..=9 are not acknowledged");
    assert_eq!(rx.next_timeout_us(4_000_000), Some(4_000_000), "feedback due");
    drain(&mut rx, 4_000_000);

    // Only sequence 4 is deliverable; the stale 5..=9 are not.
    let got = drain_media(&mut rx, 5_000_000);
    assert_eq!(got, vec![(4, vec![0x44; 100])]);
    assert_eq!((rx.rcv_start, rx.buffered), (5, 0));
    assert!(!rx.has_buffered_media());
    assert_eq!(rx.next_timeout_us(5_000_000), None, "no phantom head packet");

    // The sender retransmits 5..=9 with new contents: every one is accepted
    // and delivered as sent.
    for seq in 5..10u32 {
        let mut d = source_dgram(seq, 5_000_000, 0x50 + seq as u8, 60 + seq as usize);
        assert!(rx.on_datagram(5_000_100, &mut d));
    }
    assert_eq!((rx.buffered, rx.stats().pkts_dup), (5, 0));
    assert_eq!(rx.rcv_contig, 10);
    let got = drain_media(&mut rx, 6_000_000);
    let want: Vec<(u32, Vec<u8>)> = (5..10u32)
        .map(|seq| (seq, vec![0x50 + seq as u8; 60 + seq as usize]))
        .collect();
    assert_eq!(got, want);
    assert_eq!((rx.rcv_start, rx.buffered), (10, 0));
}

/// The sequence space wraps onto a slot that was never rewritten (every
/// packet for that ring index was lost for 2^32 sequences; no window retire
/// involved): the old packet must not be delivered a second time.
/// `cargo test --release -p wavey-rt-core --lib wrap_onto -- --ignored`
#[test]
#[ignore = "walks 2^32 sequences (67 million steps)"]
fn sequence_wrap_onto_a_never_rewritten_slot_is_not_delivered_again() {
    let cfg = SessionConfig {
        fec_mode: FecMode::Off,
        max_bw_bps: 0,
        latency_us: 1_000,
        ring_slots: 64,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    };
    let (_, mut rx) = pair(cfg, false);
    let mut now = 10_000u64;
    for seq in 0..6u32 {
        assert!(rx.on_datagram(now, &mut source_dgram(seq, now as u32, 0x11, 50)));
    }
    assert_eq!(drain_media(&mut rx, now).len(), 6);
    // From here only ring index 4 is ever written; index 5 keeps sequence 5.
    let mut seq = rx.rcv_start.wrapping_add(62);
    let mut delivered = 6u64;
    loop {
        now += 5_000;
        assert_eq!(seq & 63, 4);
        assert!(rx.on_datagram(now, &mut source_dgram(seq, now as u32, 0x22, 50)));
        now += 5_000;
        // The 62 or 63 sequences below it expire, then it is delivered.
        for (s, d) in drain_media(&mut rx, now) {
            assert_eq!((s, d.len(), d[0]), (seq, 50, 0x22), "old packet delivered again");
            delivered += 1;
        }
        assert_eq!(rx.buffered, 0);
        assert_eq!(rx.rcv_start, seq.wrapping_add(1));
        if seq == 4 {
            break;
        }
        seq = seq.wrapping_add(64);
    }
    // Back at sequence 5 after a full wrap: its slot still says "5", but the
    // payload went when 5 fell out of use the first time.
    assert_eq!(rx.rcv_start, 5);
    assert!(rx.rcv.slot(5).is_some_and(|s| s.occupied() && s.seq() == 5));
    assert!(!rx.rcv.present(5));
    assert!(drain_media(&mut rx, now + 1_000_000).is_empty());
    assert_eq!(delivered, 6 + (1u64 << 32) / 64);
    assert_eq!((rx.rcv_start, rx.buffered, rx.stats().pkts_dup), (5, 0, 0));
}

/// The SACK scan stops at `rcv_highest`. That is only right if no packet is
/// stored above it, which must also hold after the window was retired back
/// below slots that were filled earlier: those are leftovers, not packets,
/// and must not be reported whether they lie below or above `rcv_highest`.
#[test]
fn sack_after_backward_retire_reports_only_stored_packets() {
    let mut rx = receiver_retired_back_to_4();
    drain(&mut rx, 4_000_000);
    // The delivered 5..=9 lie above rcv_highest (4).
    assert_eq!((rx.rcv_contig, rx.rcv_highest), (5, 4));
    rx.queue_feedback_packet(4_000_000, &[]);
    let fb = pop_feedback(&mut rx, 4_000_000).1.unwrap();
    assert_eq!((fb.ack_seq, fb.sack_bits), (5, 0));

    // 7 arrives: 5 and 6 are missing again, 8 and 9 were delivered once.
    assert!(rx.on_datagram(4_000_100, &mut source_dgram(7, 4_000_000, 0x77, 100)));
    drain(&mut rx, 4_000_100);
    assert_eq!((rx.rcv_contig, rx.rcv_highest), (5, 7));
    rx.queue_feedback_packet(4_000_100, &[]);
    let fb = pop_feedback(&mut rx, 4_000_100).1.unwrap();
    // Bit 0 is sequence 6, bit 1 is sequence 7.
    assert_eq!((fb.ack_seq, fb.sack_bits), (5, 0b10));

    // The bounded scan equals a scan of all 64 sequences for stored packets.
    let mut full = 0u64;
    for bit in 0..64u32 {
        let seq = rx.rcv_contig.wrapping_add(1 + bit);
        if rx.rcv.present(seq) {
            full |= 1 << bit;
        }
    }
    assert_eq!(fb.sack_bits, full);
}

/// Loss credits take memory by use: one entry per credited packet, wherever
/// in the ring it lies, none allocated on the way (room is taken with the
/// receive store). The receiver joins midstream so the credits land deep in
/// the ring.
#[test]
fn fec_credits_are_kept_by_ring_index() {
    const OFF: u32 = 9_000;
    let cfg = SessionConfig {
        fec_mode: FecMode::FixedPpm(500_000),
        fec_window: 8,
        max_bw_bps: 0,
        latency_us: 400_000,
        ..SessionConfig::default()
    };
    for prealloc in [false, true] {
        let (mut tx, mut rx) = pair(cfg.clone(), false);
        assert!(rx.start_receiver_at(OFF));
        assert_eq!(rx.credits.capacity(), 0);
        if prealloc {
            rx.prealloc_rx();
        }
        // Shift every sequence number by OFF, as a sender that started
        // earlier would have them.
        let pkts: Vec<(PacketType, u32, Vec<u8>)> = emit(&mut tx, 12, 8)
            .into_iter()
            .map(|(ty, seq, mut d)| {
                let at = if ty == PacketType::SourceData { 8 } else { 16 };
                let v = u32::from_be_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]]) + OFF;
                d[at..at + 4].copy_from_slice(&v.to_be_bytes());
                (ty, if ty == PacketType::SourceData { seq + OFF } else { seq }, d)
            })
            .collect();
        // Two losses, each healed by the repair that follows it.
        let lost = [OFF + 21, OFF + 53];
        let mut now = 100_000u64;
        let mut room = None;
        for (ty, seq, d) in &pkts {
            if *ty == PacketType::SourceData && lost.contains(seq) {
                continue;
            }
            now += 100;
            rx.on_datagram(now, &mut d.clone());
            let cap = *room.get_or_insert(rx.credits.capacity());
            assert!(cap >= if prealloc { PREALLOC_CREDITS } else { WARM_CREDITS });
            assert_eq!(rx.credits.capacity(), cap);
        }
        assert_eq!(rx.stats().pkts_fec_recovered, 2);
        assert_eq!(rx.credits.len(), 2);
        let mut last = 100_000;
        for seq in lost {
            assert!(rx.rcv.get(seq).unwrap().fec_recovered());
            let c = rx.credits.get(rx.rcv_index(seq)).unwrap();
            assert!(c.seq == seq && c.confirmed && c.detected_us > last);
            last = c.detected_us;
        }
        // The originals turn up late: both credits are undone.
        for (_, _, d) in pkts.iter().filter(|p| p.0 == PacketType::SourceData && lost.contains(&p.1)) {
            rx.on_datagram(now + 2_000, &mut d.clone());
        }
        assert_eq!(rx.win_false_lost, 2);
        assert!(rx.credits.is_empty());
        assert!(rx.observed_reorder_us >= 2_000);
    }
}

/// A credit outlives the packet's storage, and ends when another packet is
/// stored at its ring index: the original arriving after that undoes nothing.
#[test]
fn fec_credit_ends_with_the_next_packet_at_its_index() {
    let cfg = SessionConfig {
        fec_mode: FecMode::Off,
        max_bw_bps: 0,
        latency_us: 1_000,
        ring_slots: 256,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    };
    for lap in [false, true] {
        let (_, mut rx) = pair(cfg.clone(), false);
        let mut now = 10_000u64;
        let upto = if lap { 256 + 3 } else { 255 };
        for seq in 0..=upto {
            now += 100;
            assert!(rx.on_datagram(now, &mut source_dgram(seq, now as u32, 1, 50)));
            drain_media(&mut rx, now);
            if seq == 3 {
                rx.credits.set(
                    3,
                    Credit {
                        detected_us: now,
                        seq: 3,
                        confirmed: true,
                    },
                );
                rx.lossy = true;
                rx.win_net_lost += 1;
            }
        }
        assert!(!rx.rcv.present(3) || rx.rcv.floor() > 3);
        assert_eq!(rx.credits.len(), usize::from(!lap));
        let (lost, false_lost) = (rx.win_net_lost, rx.win_false_lost);
        rx.on_datagram(now + 10, &mut source_dgram(3, 10_400, 1, 50));
        let undone = u32::from(!lap);
        assert_eq!(rx.win_false_lost, false_lost + undone);
        assert_eq!(rx.win_net_lost, lost - undone as i32);
    }
}

fn repair_header(d: &[u8]) -> RepairHeader {
    RepairHeader::decode_with_common(CommonHeader::decode(d).unwrap(), d).unwrap()
}

/// A repair that came before the last two sources of its window, `x` and
/// `x + 1`: a receiver that has everything older and that repair, with no hole
/// noted, and the datagrams of `x` and `x + 1`.
fn receiver_with_an_early_repair(encrypted: bool) -> (Session, u64, u32, [Vec<u8>; 2]) {
    let cfg = SessionConfig {
        fec_mode: FecMode::FixedPpm(200_000),
        fec_window: 16,
        max_bw_bps: 0,
        latency_us: 200_000,
        ..SessionConfig::default()
    };
    let (mut tx, mut rx) = pair(cfg, encrypted);
    let pkts = emit(&mut tx, 1, 30);
    let (at, end) = pkts
        .iter()
        .enumerate()
        .filter(|(_, p)| p.0 == PacketType::CodedRepair)
        .find_map(|(i, p)| {
            let h = repair_header(&p.2);
            (h.win_len >= 4).then(|| (i, h.win_base + u32::from(h.win_len)))
        })
        .expect("a repair");
    let x = end - 2;
    let source = |seq| {
        let is = |p: &&(PacketType, u32, Vec<u8>)| p.0 == PacketType::SourceData && p.1 == seq;
        pkts.iter().find(is).unwrap().2.clone()
    };
    let mut now = 50_000;
    for seq in 0..x {
        now += 10;
        assert!(rx.on_datagram(now, &mut source(seq)));
    }
    assert!(!rx.lossy);
    now += 10;
    assert!(rx.on_datagram(now, &mut pkts[at].2.clone()));
    assert_eq!((rx.fec_dec.active_pivots(), rx.holes.is_empty()), (1, true));
    assert_eq!((rx.rcv_highest, rx.stats().pkts_fec_recovered), (x - 1, 0));
    (rx, now, x, [source(x), source(x + 1)])
}

/// The equation a repair leaves behind is used although nothing was missing
/// when it came: one of the two sources it overtook brings back the other.
#[test]
fn a_repair_that_overtook_two_sources_recovers_one_from_the_other() {
    for encrypted in [false, true] {
        for with_timer in [false, true] {
            for (first, other) in [(0usize, 1usize), (1, 0)] {
                let (mut rx, mut now, x, mut late) = receiver_with_an_early_repair(encrypted);
                let what = format!("enc {encrypted} timer {with_timer} first {first}");
                assert!(rx.lossy, "{what}: a pending equation is loss-recovery state");
                if with_timer {
                    // Must not forget the equation while it finds no hole.
                    for _ in 0..3 {
                        now += 20;
                        rx.on_timer(now);
                    }
                    assert!(rx.holes.is_empty() && rx.lossy, "{what}");
                }
                now += 10;
                assert!(rx.on_datagram(now, &mut late[first]));
                let back = x + other as u32;
                assert_eq!(rx.stats().pkts_fec_recovered, 1, "{what}");
                let slot = *rx.rcv.get(back).unwrap_or_else(|| panic!("{what}: {back}"));
                assert!(slot.fec_recovered());
                assert_eq!(rx.rcv.payload(&slot), vec![0xA5; rx.cfg.max_payload]);
                assert_eq!((rx.fec_dec.active_pivots(), rx.holes.is_empty()), (0, true));
                // `x` was a hole for a moment, and is remembered as a loss that
                // was healed. Without that nothing is pending any more, which
                // the next timer finds out.
                assert_eq!(rx.credits.is_empty(), other == 1);
                rx.on_timer(now + 10);
                assert_eq!(rx.lossy, other == 0, "{what}");
                // Everything up to the recovered packet is delivered.
                let got = drain_media(&mut rx, now + 1_000_000);
                assert_eq!(got.len() as u32, x + 2, "{what}");
                assert!(got.iter().zip(0u32..).all(|(g, seq)| g.0 == seq));
            }
        }
    }
}

/// `stats()` reports the counters that are kept with the receive state.
#[test]
fn stats_report_datagrams_bytes_and_feedback() {
    let cfg = SessionConfig {
        fec_mode: FecMode::Off,
        max_bw_bps: 0,
        latency_us: 20_000,
        ring_slots: 64,
        ..SessionConfig::default()
    };
    let (_, mut rx) = pair(cfg, false);
    assert_eq!((rx.stats().pkts_recv, rx.stats().feedback_sent), (0, 0));
    let mut buf = vec![0u8; MAX_DATAGRAM_LEN];
    let (mut now, mut feedback, mut bytes) = (10_000u64, 0u64, 0u64);
    for seq in 0..200u32 {
        now += 1_000;
        let len = 10 + seq as usize % 300;
        assert!(rx.on_datagram(now, &mut source_dgram(seq, now as u32, 1, len)));
        bytes += len as u64;
        rx.on_timer(now);
        while rx.recv_packet_with(now, |_, _| ()).is_some() {}
        while let Some((_, n)) = rx.poll_transmit(now, &mut buf) {
            let h = CommonHeader::decode(&buf[..n]).unwrap();
            feedback += u64::from(h.pkt_type == PacketType::Feedback);
        }
    }
    // Duplicates and belated packets are received packets too; one that is
    // not for this session is not.
    for seq in [199u32, 0] {
        assert!(rx.on_datagram(now, &mut source_dgram(seq, now as u32, 1, 40)));
        bytes += 40;
    }
    let mut other = source_dgram(200, now as u32, 1, 40);
    other[4] ^= 0x10;
    assert!(!rx.on_datagram(now, &mut other));
    let s = rx.stats();
    assert_eq!((s.pkts_recv, s.bytes_recv), (202, bytes));
    assert!(feedback >= 10, "{feedback}");
    assert_eq!(s.feedback_sent, feedback);
    assert_eq!((s.pkts_dup, s.pkts_belated), (1, 1));
}

/// Packets stay available to the decoder for a while beyond the FEC window: a
/// repair that reaches further back than `fec_window` still heals the head.
#[test]
fn a_repair_reaching_past_the_fec_window_behind_the_head_is_used() {
    // The peer codes over 16 packets, this side is set to 4.
    let cfg = |fec_window| SessionConfig {
        fec_mode: FecMode::FixedPpm(200_000),
        fec_window,
        max_bw_bps: 0,
        latency_us: 200_000,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    };
    let (mut tx, _) = pair(cfg(16), false);
    let (_, mut rx) = pair(cfg(4), false);
    let pkts = emit(&mut tx, 2, 30);
    // The first repair over a full window, and the last packet it covers.
    let (at, base, lost) = pkts
        .iter()
        .enumerate()
        .filter(|(_, p)| p.0 == PacketType::CodedRepair)
        .find_map(|(i, p)| {
            let h = repair_header(&p.2);
            (h.win_len == 16).then(|| (i, h.win_base, h.win_base + 15))
        })
        .expect("a repair over 16 packets");
    let mut now = 50_000;
    let mut got = Vec::new();
    for (ty, seq, d) in &pkts[..at] {
        if *ty == PacketType::SourceData && *seq != lost {
            now += 10;
            assert!(rx.on_datagram(now, &mut d.clone()));
            got.extend(drain_media(&mut rx, now));
        }
    }
    assert_eq!((rx.rcv_start, got.len() as u32), (lost, lost));
    // The window starts 15 behind the head: past the FEC window and within
    // what is kept beyond it.
    assert!(rx.rcv_start - base > rx.fec_keep_back() as u32);
    assert!(rx.rcv_start - base <= (rx.fec_keep_back() + RCV_KEEP_EXTRA) as u32);
    assert!(rx.on_datagram(now + 10, &mut pkts[at].2.clone()));
    assert_eq!(rx.stats().pkts_fec_recovered, 1);
    got.extend(drain_media(&mut rx, now + 10));
    let healed = got.iter().find(|g| g.0 == lost).expect("the lost packet");
    assert_eq!(healed.1, vec![0xA5; rx.cfg.max_payload]);
}

/// The last packets of a frame come one by one over a slow link, after the
/// receiver has given them up: they are late, and the next tail is waited for
/// longer. But nothing overtook them, so the first request for a packet that
/// is missing does not wait. (It waited for up to 20 ms, for 10 s after a link
/// had been too narrow.) Where a packet was overtaken it does.
#[test]
fn a_slow_tail_is_not_reordering() {
    let cfg = SessionConfig {
        fec_mode: FecMode::Off,
        ..SessionConfig::mesh_video(200_000)
    };
    // The order in which the last three of six packets arrive, 5 ms apart, and
    // whether one of them was overtaken.
    for (order, overtaken) in [
        ([3, 4, 5], false),
        ([3, 5, 4], true),
        ([4, 3, 5], true),
        ([5, 4, 3], true),
    ] {
        let (mut tx, mut rx) = pair(cfg.clone(), false);
        rx.seed_rtt_us(20_000);
        let pkts = emit(&mut tx, 2, 6);
        let mut now = 100_000;
        let mut arrive = |rx: &mut Session, i: usize, after_us: u64| {
            // Timers fire on the way.
            for _ in 0..after_us / 100 {
                now += 100;
                rx.on_timer(now);
                drain(rx, now);
            }
            assert!(rx.on_datagram(now, &mut pkts[i].2.clone()));
            now
        };
        for i in 0..3 {
            arrive(&mut rx, i, 100);
        }
        for i in order {
            arrive(&mut rx, i, 5_000);
        }
        let id = format!("{order:?}");
        assert!(rx.observed_reorder_us > 0, "{id}: waits longer for a tail");
        assert_eq!(rx.overtaken_us > 0, overtaken, "{id}");
        assert!(!rx.has_holes(), "{id}");
        // Of the next frame the second packet is lost.
        arrive(&mut rx, 6, 5_000);
        let at = arrive(&mut rx, 8, 100);
        rx.on_timer(at);
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        let asked = rx.poll_transmit(at, &mut buf).is_some_and(|(_, n)| {
            Feedback::decode(&buf[COMMON_HDR_LEN..n]).is_some_and(|f| f.naks == [(7, 7)])
        });
        assert_eq!(asked, !overtaken, "{id}: asked for at once");
    }
}
