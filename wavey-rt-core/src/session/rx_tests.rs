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
    assert!(rx.rcv_ring.is_empty());
    assert!(!rx.rcv_init);

    let mut ok = genuine.clone();
    assert!(rx.on_datagram(5_000, &mut ok));
    assert_eq!(rx.rcv_ring.len(), rx.ring_slots);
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
fn new_receive_ring_is_all_empty_slots() {
    let (_, mut rx) = pair(
        SessionConfig {
            ring_slots: 4_096,
            ..SessionConfig::default()
        },
        false,
    );
    assert!(rx.rcv_ring.is_empty());
    rx.prealloc_rx();
    assert_eq!(rx.rcv_ring.len(), 4_096);
    assert!(rx
        .rcv_ring
        .iter()
        .all(|s| !s.occupied() && !s.has_payload() && s.seq() == 0));
    // The FEC credit side table is only created by an FEC recovery.
    assert!(rx.rcv_fec_detected_us.is_empty());
}

/// FEC fills a never-NAKed hole (loss credited), then the original turns up:
/// the credit is undone and the measured reorder delay comes from the hole's
/// detection time, which lives in the lazily created side table.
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
    let idx = (held_seq as usize) & rx.rcv_mask;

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
    let slot = rx.rcv_ring[idx];
    assert!(slot.holds(held_seq) && slot.fec_recovered());
    assert!(slot.fec_loss_confirmed() && !slot.fec_credit_pending());
    assert_eq!(rx.rcv_fec_detected_us.len(), rx.rcv_ring.len());
    assert_eq!(rx.rcv_fec_detected_us[idx], detected_at);
    assert_eq!(rx.observed_reorder_us, 0);
    let lost_before = rx.win_net_lost;

    // The original arrives 3 ms after the gap was noticed.
    let arrive = detected_at + 3_000;
    rx.on_datagram(arrive, &mut pkts[held_at].2.clone());
    assert_eq!(rx.observed_reorder_us, 3_000);
    assert_eq!(rx.win_net_lost, lost_before - 1);
    assert_eq!(rx.win_false_lost, 1);
    let slot = rx.rcv_ring[idx];
    assert!(slot.holds(held_seq) && slot.fec_recovered());
    assert!(!slot.fec_loss_confirmed() && !slot.fec_credit_pending());
    assert_eq!(rx.stats().pkts_dup, 1);
}

/// The receive direction takes its memory on first use; `prealloc_rx` is the
/// opt-in that takes it up front (ring, slab chunks, FEC decoder rows).
#[test]
fn receive_side_memory_is_taken_by_use_or_by_prealloc_rx() {
    let (_, mut rx) = pair(SessionConfig::default(), false);
    assert!(rx.rcv_ring.is_empty());
    assert!(rx.rcv_fec_detected_us.is_empty());
    assert!(rx.holes.is_empty());
    rx.prealloc_rx();
    assert_eq!(rx.rcv_ring.len(), DEFAULT_RING_SLOTS);
    // Idempotent: a second call keeps the ring.
    rx.rcv_ring[7].store(7, SourceMeta::default(), false, false);
    rx.prealloc_rx();
    assert!(rx.rcv_ring[7].holds(7));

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
