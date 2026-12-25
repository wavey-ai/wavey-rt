//! Unit tests for the sender half of [`Session`](super::Session): the chunked
//! slot ring, slot packing, acknowledgement and reclaim.

use super::*;
use crate::wire::{CommonHeader, Feedback, PacketType, COMMON_HDR_LEN};

/// Deterministic test RNG (SplitMix64).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn clear_cfg(ring: usize) -> SessionConfig {
    SessionConfig {
        local_conn_id: 9,
        peer_conn_id: 9,
        ring_slots: ring,
        max_bw_bps: 0,
        fec_mode: FecMode::Off,
        ..SessionConfig::default()
    }
}

/// A cleartext feedback datagram for connection 9.
fn feedback(fseq: u32, now_us: u64, ack_seq: u32, echo: u32, naks: &[(u32, u32)]) -> Vec<u8> {
    let mut buf = vec![0u8; COMMON_HDR_LEN + 28 + naks.len() * 8];
    let blen = Feedback::encode_parts(
        ack_seq,
        echo,
        0,
        0,
        0,
        256,
        1000,
        naks,
        &mut buf[COMMON_HDR_LEN..],
    )
    .unwrap();
    CommonHeader {
        pkt_type: PacketType::Feedback,
        flags: 0,
        path_id: 0,
        payload_len: blen as u16,
        conn_id: 9,
        seq: fseq,
        timestamp_us: now_us as u32,
    }
    .encode(&mut buf);
    buf
}

fn drain(s: &mut Session, now_us: u64) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    while let Some((_, n)) = s.poll_transmit(now_us, &mut buf) {
        out.push(buf[..n].to_vec());
    }
    out
}

/// Live slot blocks and payload chunks currently held by the ring.
fn live_storage(s: &Session) -> (usize, usize) {
    (
        s.snd.chunks.iter().filter(|c| c.slots.is_some()).count(),
        s.snd.chunks.iter().filter(|c| c.data.is_some()).count(),
    )
}

#[test]
fn session_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<Session>();
}

#[test]
fn slot_packing_round_trips_every_field() {
    for prio in [
        Priority::NonRef,
        Priority::Ref,
        Priority::Idr,
        Priority::Audio,
    ] {
        for len in [0usize, 1, 188, 1316, MAX_PAYLOAD_LEN] {
            let mut s = SndSlot::fresh(0xDEAD_BEEF, 0x1_2345_6789, 77, 3, 9, len, prio);
            assert_eq!(s.len(), len);
            assert_eq!(s.priority(), prio);
            assert!(!s.rexmitted() && !s.rexmit_queued());
            assert_eq!(s.last_tx_us, 0);
            assert_eq!(
                s.meta(),
                SourceMeta {
                    payload_len: len as u16,
                    frame_id: 77,
                    frag_idx: 3,
                    frag_count: 9,
                    timestamp_us: 0x2345_6789,
                    flags: prio.to_flags(false),
                }
            );
            s.set_rexmit_queued(true);
            assert!(s.rexmit_queued() && !s.rexmitted());
            s.mark_rexmitted();
            s.set_rexmit_queued(false);
            assert!(s.rexmitted() && !s.rexmit_queued());
            // Flag bits never disturb length or priority.
            assert_eq!((s.len(), s.priority()), (len, prio));
        }
    }
}

#[test]
fn snd_ring_matches_a_flat_model_under_random_put_clear_and_range_release() {
    for &slots in &[64usize, 256, 1024] {
        let mask = slots - 1;
        let mut ring = SndRing::new();
        assert!(!ring.is_init());
        // Every accessor tolerates the uninitialised ring.
        assert!(ring.get(5).is_none() && ring.payload(5, 1).is_none());
        ring.clear(5);
        ring.init(slots);
        let mut model: Vec<Option<(u32, Vec<u8>)>> = vec![None; slots];
        let mut rng = Rng(slots as u64);
        for step in 0..20_000u32 {
            match rng.below(10) {
                0..=5 => {
                    let idx = rng.below(slots as u64) as usize;
                    let len = rng.below(1457) as usize;
                    let data = vec![(step % 251) as u8; len];
                    let slot = SndSlot::fresh(step, step as u64, step, 0, 1, len, Priority::Ref);
                    ring.put_copy(idx, slot, &data);
                    model[idx] = Some((step, data));
                }
                6..=7 => {
                    let idx = rng.below(slots as u64) as usize;
                    ring.clear(idx);
                    model[idx] = None;
                }
                _ => {
                    // Range release that may wrap and may span several chunks.
                    let first = rng.below(slots as u64 * 3) as usize;
                    let count = rng.below(slots as u64 + 1) as usize;
                    ring.clear_range(first, count, mask);
                    for k in 0..count {
                        model[(first + k) & mask] = None;
                    }
                }
            }
            if step % 97 == 0 {
                for (idx, want) in model.iter().enumerate() {
                    match (ring.get(idx), want) {
                        (None, None) => {}
                        (Some(slot), Some((seq, data))) => {
                            assert_eq!(slot.seq, *seq);
                            assert_eq!(ring.payload(idx, slot.len()).unwrap(), &data[..]);
                        }
                        (got, _) => panic!("slot {idx}: occupied={}", got.is_some()),
                    }
                }
                // A span with no occupied slot holds no storage.
                for (ci, chunk) in ring.chunks.iter().enumerate() {
                    let any = model[ci * 64..(ci + 1) * 64].iter().any(Option::is_some);
                    assert_eq!(chunk.slots.is_some(), any, "chunk {ci}");
                    assert_eq!(chunk.data.is_some(), any, "chunk {ci}");
                }
            }
        }
        ring.clear_range(0, slots, mask);
        assert!(ring.occ.iter().all(|&w| w == 0));
        assert!(ring.block_pool.len() <= SND_BLOCK_POOL_MAX);
    }
}

#[test]
fn send_ring_storage_follows_the_live_window_across_many_wraps() {
    let mut s = Session::new(clear_cfg(64));
    assert_eq!(live_storage(&s), (0, 0));
    // Start just below the 32-bit sequence wrap as well as the ring wrap.
    let base = u32::MAX - 100;
    s.snd_first = base;
    s.snd_next_new = base;
    s.snd_next_seq = base;
    let mut now = 1_000u64;
    let mut seq = base;
    for frame in 0..400u32 {
        let payload: Vec<u8> = (0..(1 + frame % 40) * 100).map(|i| (i ^ frame) as u8).collect();
        let frags = s.send_frame(now, frame, Priority::Ref, &payload).unwrap();
        let pkts = drain(&mut s, now);
        assert_eq!(pkts.len(), frags);
        for (i, p) in pkts.iter().enumerate() {
            let h = CommonHeader::decode(p).unwrap();
            assert_eq!(h.seq, seq.wrapping_add(i as u32));
            let body = &p[MEDIA_HDR_LEN..];
            let start = i * DEFAULT_MTU_PAYLOAD;
            assert_eq!(body, &payload[start..start + body.len()]);
        }
        seq = seq.wrapping_add(frags as u32);
        now += 5_000;
        // Leave the newest packet unacknowledged on odd frames.
        let ack = if frame % 2 == 1 { seq.wrapping_sub(1) } else { seq };
        let mut fb = feedback(frame + 1, now, ack, ack.wrapping_sub(1), &[]);
        assert!(s.on_datagram(now, &mut fb));
        assert_eq!(s.snd_first, ack);
        let live = seq.wrapping_sub(ack) as usize;
        let (blocks, data) = live_storage(&s);
        assert_eq!((blocks, data), (live, live), "frame {frame}");
        drain(&mut s, now);
    }
}

#[test]
fn cumulative_ack_stops_at_first_unsent_and_ignores_stale_acks() {
    let mut s = Session::new(clear_cfg(256));
    for f in 0..10u32 {
        s.send_unit(10, f, 0, 1, Priority::Ref, &[f as u8; 100]).unwrap();
    }
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    for _ in 0..6 {
        s.poll_transmit(10, &mut buf).unwrap();
    }
    // Sequences 0..6 are on the wire, 6..10 are queued and unsent.
    assert_eq!((s.snd_first, s.snd_next_new, s.snd_next_seq), (0, 6, 10));
    let mut fb = feedback(1, 20, 4, 3, &[]);
    assert!(s.on_datagram(20, &mut fb));
    assert_eq!(s.snd_first, 4);
    assert!(s.snd.get(3).is_none() && s.snd.get(4).is_some());
    // An ACK behind the floor changes nothing.
    let mut fb = feedback(2, 21, 2, 1, &[]);
    assert!(s.on_datagram(21, &mut fb));
    assert_eq!(s.snd_first, 4);
    // An ACK beyond what was sent releases only what was sent.
    let mut fb = feedback(3, 22, 1_000, 5, &[]);
    assert!(s.on_datagram(22, &mut fb));
    assert_eq!(s.snd_first, 6);
    assert!(!s.snd_tail_open);
    for idx in 6..10 {
        assert_eq!(s.snd.get(idx).unwrap().seq, idx as u32);
    }
    // The unsent packets still go out intact.
    let rest = drain(&mut s, 23);
    assert_eq!(rest.len(), 4);
    assert_eq!(&rest[0][MEDIA_HDR_LEN..], &[6u8; 100]);
}

#[test]
fn full_ring_refuses_then_reclaims_by_age() {
    let mut s = Session::new(SessionConfig {
        latency_us: 100_000,
        ..clear_cfg(64)
    });
    let mut sent = 0u32;
    while s.try_send_unit(0, sent, 0, 1, Priority::Ref, &[1; 10]).is_ok() {
        sent += 1;
    }
    assert_eq!(sent, 63);
    assert_eq!(
        s.try_send_unit(0, 99, 0, 1, Priority::Ref, &[1; 10]),
        Err(SendError::Full)
    );
    drain(&mut s, 0);
    // Younger than max(2 x latency, 500 ms): still refused.
    assert_eq!(
        s.try_send_unit(400_000, 99, 0, 1, Priority::Ref, &[1; 10]),
        Err(SendError::Full)
    );
    // Older: the whole ring is reclaimed and its storage released.
    assert_eq!(
        s.try_send_unit(500_001, 99, 0, 1, Priority::Ref, &[2; 10]),
        Ok(63)
    );
    assert_eq!(s.snd_first, 63);
    assert_eq!(live_storage(&s), (1, 1));
}

#[test]
fn directions_are_built_on_first_use() {
    let mut s = Session::new(clear_cfg(1024));
    s.warm_up();
    assert!(!s.snd.is_init());
    assert_eq!(s.ctrl_spare.len(), WARM_CTRL_BUFS);
    assert_eq!(s.snd_rexmit.capacity() + s.snd_proactive_repairs.capacity(), 0);
    s.send_unit(0, 0, 0, 1, Priority::Ref, &[1; 10]).unwrap();
    assert!(s.snd.is_init());
    assert!(s.snd_rexmit.capacity() >= 16 && s.eligible_scratch.capacity() >= 16);

    let mut t = Session::new(clear_cfg(1024));
    t.prealloc_tx();
    assert!(t.snd.is_init() && t.snd.data_pool.len() == 4);
    assert!(t.snd_rexmit.capacity() >= 128 && t.snd_copies.capacity() >= 128);

    // The eager receive option still warms the decoder pool and scratch.
    let mut r = Session::new(clear_cfg(1024));
    r.prealloc_rx();
    assert!(r.naks_scratch.capacity() >= MAX_FEEDBACK_NAKS);
    assert!(r.fec_recovered_slab.capacity() >= 4 * MAX_PAYLOAD_LEN);
    assert!(!r.snd.is_init());
}

// ---------------------------------------------------------------------------
// Shared-payload slots
// ---------------------------------------------------------------------------

fn payload_bytes(d: &[u8]) -> &[u8] {
    &d[MEDIA_HDR_LEN..]
}

#[test]
fn a_shared_frame_takes_one_handle_and_no_payload_chunk() {
    let mut s = Session::new(clear_cfg(1024));
    let bytes: Vec<u8> = (0..10 * 1316 + 5).map(|i| (i % 253) as u8).collect();
    let h = SharedPayload::from_vec(bytes.clone());
    assert_eq!(s.send_frame_shared(7, 1, Priority::Idr, &h), Some(11));
    assert_eq!(h.handle_count(), 2, "one clone for 11 fragments");
    assert_eq!(s.snd.runs.len(), 1);
    assert_eq!(live_storage(&s), (1, 0), "slot block only, no payload chunk");
    let pkts = drain(&mut s, 7);
    assert_eq!(pkts.len(), 11);
    for (i, p) in pkts.iter().enumerate() {
        let lo = i * 1316;
        assert_eq!(payload_bytes(p), &bytes[lo..(lo + 1316).min(bytes.len())]);
    }
    // Partial ACK keeps the handle; the full ACK releases it.
    let mut fb = feedback(1, 100, 10, 9, &[]);
    assert!(s.on_datagram(100, &mut fb));
    assert_eq!(h.handle_count(), 2);
    let mut fb = feedback(2, 200, 11, 10, &[]);
    assert!(s.on_datagram(200, &mut fb));
    assert_eq!(h.handle_count(), 1);
    assert!(s.snd.runs.is_empty());
    assert_eq!(live_storage(&s), (0, 0));
}

#[test]
fn back_to_back_units_share_one_run_and_others_open_their_own() {
    let mut s = Session::new(clear_cfg(1024));
    let batch = SharedPayload::from_vec((0..6000u32).map(|i| i as u8).collect());
    let unit = |s: &mut Session, r: Range<usize>| {
        s.try_send_unit_shared(0, 0, 0, 1, Priority::Ref, &batch, r).unwrap()
    };
    // Three full units and a short tail, back to back: one run.
    unit(&mut s, 0..1000);
    unit(&mut s, 1000..2000);
    unit(&mut s, 2000..3000);
    unit(&mut s, 3000..3400);
    assert_eq!((s.snd.runs.len(), batch.handle_count()), (1, 2));
    // The short unit closed the run: the next contiguous unit opens another.
    unit(&mut s, 3400..4400);
    assert_eq!(s.snd.runs.len(), 2);
    // A gap, a longer unit, and a rewind each open a run.
    unit(&mut s, 4500..5500);
    assert_eq!(s.snd.runs.len(), 3);
    unit(&mut s, 0..1200);
    assert_eq!(s.snd.runs.len(), 4);
    unit(&mut s, 1200..2400);
    assert_eq!(s.snd.runs.len(), 4, "continues the 1200-byte run");
    // A different handle to the same bytes is a different run.
    let other = SharedPayload::from_vec(batch.as_slice().to_vec());
    s.try_send_unit_shared(0, 0, 0, 1, Priority::Ref, &other, 2400..3600)
        .unwrap();
    assert_eq!(s.snd.runs.len(), 5);
    // A copied unit in between breaks continuity too.
    s.try_send_unit(0, 0, 0, 1, Priority::Ref, &[0xAA; 64]).unwrap();
    s.try_send_unit_shared(0, 0, 0, 1, Priority::Ref, &other, 3600..4800)
        .unwrap();
    assert_eq!(s.snd.runs.len(), 6);
    // Zero-length units are legal and coalesce among themselves.
    unit(&mut s, 10..10);
    unit(&mut s, 10..10);
    assert_eq!(s.snd.runs.len(), 7);

    let want: Vec<Range<usize>> = vec![
        0..1000,
        1000..2000,
        2000..3000,
        3000..3400,
        3400..4400,
        4500..5500,
        0..1200,
        1200..2400,
        2400..3600,
    ];
    let pkts = drain(&mut s, 0);
    assert_eq!(pkts.len(), 13);
    for (p, r) in pkts.iter().zip(&want) {
        assert_eq!(payload_bytes(p), &batch.as_slice()[r.clone()]);
    }
    assert_eq!(payload_bytes(&pkts[9]), &[0xAA; 64]);
    assert_eq!(payload_bytes(&pkts[10]), &batch.as_slice()[3600..4800]);
    assert!(payload_bytes(&pkts[11]).is_empty() && payload_bytes(&pkts[12]).is_empty());

    let mut fb = feedback(1, 50, 13, 12, &[]);
    assert!(s.on_datagram(50, &mut fb));
    assert_eq!((batch.handle_count(), other.handle_count()), (1, 1));
}

#[test]
fn run_tags_wrap_without_mixing_up_buffers() {
    let mut s = Session::new(clear_cfg(256));
    s.ensure_snd_init();
    // Park the cyclic tag just below its wrap point.
    s.snd.run_front_tag = (RUN_TAGS - 3) as u16;
    let mut now = 10u64;
    let mut acked = 0u32;
    let mut live: VecDeque<(SharedPayload, Vec<u8>)> = VecDeque::new();
    for f in 0..40u32 {
        let bytes: Vec<u8> = (0..2 * 1316 + 9).map(|i| (i as u32 ^ (f * 131)) as u8).collect();
        let h = SharedPayload::from_vec(bytes.clone());
        assert_eq!(s.send_frame_shared(now, f, Priority::Ref, &h), Some(3));
        live.push_back((h, bytes));
        let pkts = drain(&mut s, now);
        let (_, newest) = live.back().unwrap();
        // (An RTT-sync probe may precede the media, so look at the last one.)
        assert_eq!(payload_bytes(pkts.last().unwrap()), &newest[2632..]);
        // Keep four frames unacknowledged so several runs are live at the wrap.
        if live.len() > 4 {
            acked += 3;
            let mut fb = feedback(f + 1, now, acked, acked.wrapping_sub(1), &[]);
            assert!(s.on_datagram(now, &mut fb));
            let (h, _) = live.pop_front().unwrap();
            assert_eq!(h.handle_count(), 1);
        }
        // Every live frame is still retransmitted from its own buffer.
        for (k, (h, bytes)) in live.iter().enumerate() {
            assert_eq!(h.handle_count(), 2);
            let seq = acked + k as u32 * 3 + 1;
            let mut buf = [0u8; MAX_DATAGRAM_LEN];
            let (_, n) = s.emit_source(now, seq, true, Priority::Ref, &mut buf).unwrap();
            assert_eq!(payload_bytes(&buf[..n]), &bytes[1316..2632]);
        }
        now += 1_000;
    }
    assert!((s.snd.run_front_tag as u32) < 64, "tag wrapped: {}", s.snd.run_front_tag);
}

#[test]
fn shared_sends_fall_back_to_copying_when_the_run_table_is_full() {
    let mut s = Session::new(clear_cfg(131_072));
    let mut handles = Vec::new();
    // One distinct handle per unit: every unit opens a run.
    for i in 0..MAX_SHARED_RUNS as u32 {
        let h = SharedPayload::from_vec(vec![i as u8; 3]);
        s.try_send_unit_shared(0, i, 0, 1, Priority::Ref, &h, 0..3).unwrap();
        handles.push(h);
    }
    assert_eq!(s.snd.runs.len(), MAX_SHARED_RUNS);
    let extra = SharedPayload::from_vec(vec![0xC3; 2000]);
    let seq = s
        .try_send_unit_shared(0, 9, 0, 1, Priority::Ref, &extra, 100..400)
        .unwrap();
    assert_eq!(s.send_frame_shared(0, 10, Priority::Ref, &extra), Some(2));
    assert_eq!(extra.handle_count(), 1, "copied, not referenced");
    assert_eq!(s.snd.runs.len(), MAX_SHARED_RUNS);
    let slot = *s.snd.get(seq as usize).unwrap();
    assert_eq!(slot.run, 0);
    assert_eq!(s.snd.payload_of(seq as usize, slot.run, seq, 300).unwrap(), &[0xC3; 300]);
    // The last shared unit and the copied ones all read back correctly.
    let last = MAX_SHARED_RUNS as u32 - 1;
    let slot = *s.snd.get(last as usize).unwrap();
    assert_eq!(
        s.snd.payload_of(last as usize, slot.run, last, 3).unwrap(),
        &[last as u8; 3]
    );
    drop(s);
    assert!(handles.iter().all(|h| h.handle_count() == 1));
}

#[test]
fn copied_and_shared_slots_share_a_span_and_release_together() {
    let mut s = Session::new(clear_cfg(64));
    let h = SharedPayload::from_vec(vec![0x11; 700]);
    let mut seq = 0u32;
    // 300 packets through a 64-slot ring, alternating APIs every packet.
    for round in 0..100u32 {
        s.try_send_unit(round as u64, round, 0, 1, Priority::Ref, &[round as u8; 90])
            .unwrap();
        s.try_send_unit_shared(round as u64, round, 0, 1, Priority::Ref, &h, 100..300)
            .unwrap();
        s.send_frame(round as u64, round, Priority::Ref, &[0x77; 50]).unwrap();
        let pkts = drain(&mut s, round as u64);
        assert_eq!(payload_bytes(&pkts[0]), &[round as u8; 90]);
        assert_eq!(payload_bytes(&pkts[1]), &[0x11; 200]);
        assert_eq!(payload_bytes(&pkts[2]), &[0x77; 50]);
        // While anything in a span is live it holds one block and one chunk.
        let (blocks, data) = live_storage(&s);
        assert!(blocks >= 1 && data >= 1 && blocks <= 2 && data <= 2);
        assert_eq!(h.handle_count(), 2);
        seq += 3;
        let mut fb = feedback(round + 1, round as u64, seq, seq - 1, &[]);
        assert!(s.on_datagram(round as u64, &mut fb));
        assert_eq!(live_storage(&s), (0, 0));
        assert_eq!(h.handle_count(), 1);
        drain(&mut s, round as u64);
    }
}

#[test]
fn coded_repairs_read_shared_and_copied_sources_alike() {
    // The same five packets queued three ways give the same repair symbol.
    let data: Vec<u8> = (0..5 * 200).map(|i| (i * 7) as u8).collect();
    let mut symbols = Vec::new();
    for mode in 0..3 {
        let mut s = Session::new(SessionConfig {
            max_payload: 200,
            ..clear_cfg(64)
        });
        let h = SharedPayload::from_vec(data.clone());
        match mode {
            0 => assert_eq!(s.send_frame(5, 3, Priority::Ref, &data), Some(5)),
            1 => assert_eq!(s.send_frame_shared(5, 3, Priority::Ref, &h), Some(5)),
            _ => {
                for i in 0..5u16 {
                    let r = i as usize * 200..(i as usize + 1) * 200;
                    if i % 2 == 0 {
                        s.try_send_unit_shared(5, 3, i, 5, Priority::Ref, &h, r).unwrap();
                    } else {
                        s.try_send_unit(5, 3, i, 5, Priority::Ref, &data[r]).unwrap();
                    }
                }
            }
        }
        drain(&mut s, 5);
        let job = PendingRepair {
            due_us: 6,
            win_base: 0,
            win_len: 5,
            seed: 99,
            reactive: true,
            priority: Priority::Ref,
        };
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        let (_, n) = s.emit_repair(6, job, &mut buf).unwrap();
        symbols.push(buf[..n].to_vec());
    }
    assert_eq!(symbols[0], symbols[1]);
    assert_eq!(symbols[0], symbols[2]);
}

// ---------------------------------------------------------------------------
// Reclaim by age
// ---------------------------------------------------------------------------

/// Packets outstanding in the send window.
fn window(s: &Session) -> u32 {
    s.snd_next_new.wrapping_sub(s.snd_first)
}

#[test]
fn a_silent_receiver_pins_only_the_keep_window() {
    // 250 packets/s for 20 s, no feedback at all, timers running.
    let run = |latency_us: u64, seed_rtt: Option<u64>| {
        let mut s = Session::new(SessionConfig {
            latency_us,
            ..clear_cfg(8192)
        });
        if let Some(r) = seed_rtt {
            s.seed_rtt_us(r);
        }
        let mut peak = (0u32, 0usize);
        for i in 0..5_000u64 {
            let now = 1_000 + i * 4_000;
            s.on_timer(now);
            s.try_send_unit(now, i as u32, 0, 1, Priority::Ref, &[i as u8; 1200])
                .unwrap();
            drain(&mut s, now);
            peak = (peak.0.max(window(&s)), peak.1.max(live_storage(&s).1));
        }
        peak
    };
    // Seeded RTT 30 ms, latency 120 ms: keep = 500 ms = 125 packets.
    let (w, chunks) = run(120_000, Some(30_000));
    assert!((125..=127).contains(&w), "window {w}");
    assert!(chunks <= 3, "payload chunks {chunks}");
    // Latency 400 ms: keep = 2 x latency = 800 ms = 200 packets.
    let (w, _) = run(400_000, Some(30_000));
    assert!((200..=202).contains(&w), "window {w}");
    // RTT never measured: the 3 s echo allowance = 750 packets.
    let (w, _) = run(120_000, None);
    assert!((750..=752).contains(&w), "window {w}");
    // No latency bound: left to the ring-full path, as before.
    let (w, chunks) = run(0, Some(30_000));
    assert_eq!(w, 5_000);
    assert_eq!(chunks, 5_000usize.div_ceil(64));
}

#[test]
fn age_reclaim_runs_from_the_send_path_and_from_the_timer_alone() {
    // Send path only: a caller that never runs timers still sheds old packets.
    let mut s = Session::new(SessionConfig {
        latency_us: 100_000,
        ..clear_cfg(4096)
    });
    s.seed_rtt_us(20_000);
    for i in 0..2_000u64 {
        let now = 1_000 + i * 5_000;
        s.send_frame(now, i as u32, Priority::Ref, &[1; 100]).unwrap();
        drain(&mut s, now);
        assert!(window(&s) <= 102, "window {} at {i}", window(&s));
    }
    // Timer only: an idle sender lets go of everything, shared buffers too.
    let h = SharedPayload::from_vec(vec![5; 4000]);
    let t0 = 20_000_000u64;
    s.send_frame_shared(t0, 9_999, Priority::Ref, &h).unwrap();
    drain(&mut s, t0);
    assert_eq!(h.handle_count(), 2);
    // The engine wakes for the tail-loss probes; the last one is the frame's
    // last transmission, and the keep time counts from there.
    let (mut last_tx, mut probes) = (t0, 0);
    while let Some(due) = s.snd_tail_probe_due_us() {
        last_tx = last_tx.max(due);
        probes += drain(&mut s, last_tx).len();
    }
    assert!(probes >= 1 && last_tx > t0 + 1_000 && last_tx < t0 + 100_000);
    s.on_timer(last_tx + 499_000);
    assert_eq!(h.handle_count(), 2, "still inside the keep window");
    assert!(window(&s) >= 1);
    s.on_timer(last_tx + 500_001);
    assert_eq!(h.handle_count(), 1);
    assert_eq!(window(&s), 0);
    assert_eq!(live_storage(&s), (0, 0));
    assert!(s.snd.runs.is_empty());
    // Unsent packets are never reclaimed by age.
    let mut s = Session::new(SessionConfig {
        latency_us: 100_000,
        ..clear_cfg(256)
    });
    s.seed_rtt_us(20_000);
    s.send_frame(0, 1, Priority::Ref, &[1; 5000]).unwrap();
    s.on_timer(10_000_000);
    assert_eq!((s.snd_first, s.snd_next_seq), (0, 4));
    drain(&mut s, 10_000_000);
    assert_eq!((s.snd_first, s.snd_next_new), (0, 4), "all four were sent");
}

#[test]
fn rtt_is_still_measured_when_the_round_trip_exceeds_the_keep_floor() {
    // RTT 600 ms against latency 250 ms (floor: max(2 x 250, 500) = 500 ms),
    // estimator unseeded. The echo for a packet arrives 600 ms after it left;
    // its slot must still be there for the first sample and for later ones
    // (the round trip then grows to 700 ms and the estimate must follow).
    let mut s = Session::new(SessionConfig {
        latency_us: 250_000,
        ..clear_cfg(1024)
    });
    let mut fseq = 0u32;
    for i in 0..1_500u64 {
        let now = 1_000 + i * 10_000;
        s.on_timer(now);
        s.try_send_unit(now, i as u32, 0, 1, Priority::Ref, &[3; 500]).unwrap();
        drain(&mut s, now);
        // Feedback for the packet sent one round trip ago (10 ms cadence).
        let back = if i < 500 { 60 } else { 70 };
        if i >= back {
            let echo = (i - back) as u32;
            fseq += 1;
            let mut fb = feedback(fseq, now, echo + 1, echo, &[]);
            assert!(s.on_datagram(now, &mut fb));
            drain(&mut s, now);
            assert!(s.rtt.is_measured(), "echo {echo} found no slot");
            // (The step from 600 to 700 ms replays ten already-acked echoes.)
            assert!((60..=70).contains(&window(&s)), "window {}", window(&s));
        }
        if i == 499 {
            assert_eq!(s.rtt.srtt_us(), 600_000);
        }
    }
    assert!(s.rtt.srtt_us().abs_diff(700_000) < 1_000, "srtt {}", s.rtt.srtt_us());
    // The receiver then goes quiet: the window is shed after
    // 2 x srtt + 4 x rttvar + 50 ms, not held for the whole ring.
    let t0 = 1_000 + 1_500 * 10_000;
    for i in 0..400u64 {
        let now = t0 + i * 10_000;
        s.on_timer(now);
        s.try_send_unit(now, i as u32, 0, 1, Priority::Ref, &[3; 500]).unwrap();
        drain(&mut s, now);
    }
    let keep = 2 * s.rtt.srtt_us() as u64 + 4 * s.rtt.rttvar_us() as u64 + 50_000;
    let w = window(&s) as u64;
    assert!(w >= keep / 10_000 && w <= keep / 10_000 + 2, "window {w}, keep {keep}");
}

/// `next_wake_us` counts the repairs that adaptive FEC adds at the loss the
/// peer reports, those that close a frame included (up to four after bursts):
/// the last datagram is out no later than for a caller that sleeps by
/// `next_timeout_us`, after no more wakes. (`tests/next_wake.rs` has the rest.)
#[test]
fn a_wake_counts_the_repairs_of_adaptive_fec() {
    let (mut earlier, mut repairs) = (0, 0);
    for mode in [DeliveryMode::Immediate, DeliveryMode::Tsbpd] {
        for loss in [20_000, 100_000, 150_000, 300_000] {
            for burst in [256, 512, 1_024] {
                for bytes in (2_000..150_000).step_by(3_333) {
                    let send = |wake: fn(&Session, u64) -> Option<u64>| {
                        let mut s = Session::new(SessionConfig {
                            delivery_mode: mode,
                            latency_us: 40_000,
                            max_bw_bps: 125_000_000,
                            fec_mode: FecMode::Adaptive,
                            ..SessionConfig::default()
                        });
                        s.seed_rtt_us(30_000);
                        (s.peer_loss_ppm, s.peer_burst_fp8) = (loss, burst);
                        s.send_frame(1_000, 0, Priority::Ref, &vec![5; bytes])
                            .unwrap();
                        let mut buf = [0; MAX_DATAGRAM_LEN];
                        let (mut now, mut done, mut wakes) = (1_000, 0, 0);
                        loop {
                            while s.poll_transmit(now, &mut buf).is_some() {
                                done = now;
                            }
                            if !s.next_timeout_us(now).is_some_and(|t| t < now + 1_000) {
                                return (done, wakes, s.stats.repairs_proactive_sent);
                            }
                            now = wake(&s, now).unwrap();
                            wakes += 1;
                        }
                    };
                    let old = send(|s, now| s.next_timeout_us(now));
                    let new = send(|s, now| s.next_wake_us(now));
                    let what = format!("{mode:?} {loss} {burst} {bytes}: {new:?} {old:?}");
                    assert!(new.0 <= old.0 && new.1 <= old.1 && new.2 == old.2, "{what}");
                    earlier += u32::from(new.0 < old.0);
                    repairs += new.2;
                }
            }
        }
    }
    assert!(earlier > 500, "{earlier} of 1,080 frames");
    assert!(repairs > 5_000, "{repairs}");
}

#[test]
fn acknowledged_streams_never_take_the_age_path() {
    // With feedback flowing the head is always young: the floor only moves on
    // ACKs, exactly as far as the ACK says.
    let mut s = Session::new(SessionConfig {
        latency_us: 120_000,
        ..clear_cfg(1024)
    });
    s.seed_rtt_us(30_000);
    let mut acked = 0u32;
    for i in 0..3_000u64 {
        let now = 1_000 + i * 2_000;
        s.on_timer(now);
        s.try_send_unit(now, i as u32, 0, 1, Priority::Ref, &[3; 500]).unwrap();
        drain(&mut s, now);
        // ACKs arrive 100 ms behind, in bursts of 10 packets.
        if i >= 50 && i % 10 == 0 {
            acked = (i - 50) as u32;
            let mut fb = feedback(i as u32, now, acked, acked.wrapping_sub(1), &[]);
            assert!(s.on_datagram(now, &mut fb));
            drain(&mut s, now);
        }
        assert_eq!(s.snd_first, acked, "floor moved without an ACK at {i}");
    }
}

// ---------------------------------------------------------------------------
// has_tx_work
// ---------------------------------------------------------------------------

#[test]
fn has_tx_work_follows_queues_unsent_data_and_the_open_tail() {
    let mut s = Session::new(SessionConfig {
        latency_us: 120_000,
        ..clear_cfg(256)
    });
    s.seed_rtt_us(20_000);
    let mut out = [0u8; MAX_DATAGRAM_LEN];
    assert!(!s.has_tx_work(), "a new session is idle");
    assert!(s.poll_transmit(0, &mut out).is_none());

    // Unsent data.
    s.send_frame(1_000, 1, Priority::Ref, &[1; 3000]).unwrap();
    assert!(s.has_tx_work());
    drain(&mut s, 1_000);
    // Everything is on the wire but unacknowledged: only the tail probe is
    // left, and it must keep the session visible or the probe never fires.
    assert!(!s.has_ctrl() && s.snd_rexmit.is_empty());
    assert_eq!(s.snd_next_new, s.snd_next_seq);
    assert!(s.has_tx_work(), "open tail");
    let due = s.snd_tail_probe_due_us().expect("tail probe armed");
    assert!(s.poll_transmit(due, &mut out).is_some(), "the probe it was waiting for");

    // A NAK queues a retransmission.
    let mut fb = feedback(1, due + 1_000, 0, 0, &[(1, 1)]);
    assert!(s.on_datagram(due + 1_000, &mut fb));
    assert!(!s.snd_rexmit.is_empty() && s.has_tx_work());
    drain(&mut s, due + 1_000);

    // Fully acknowledged: idle again, and stays silent however long we wait.
    let mut fb = feedback(2, due + 2_000, 3, 2, &[]);
    assert!(s.on_datagram(due + 2_000, &mut fb));
    drain(&mut s, due + 2_000);
    assert!(!s.has_tx_work());
    for dt in [0u64, 1_000, 100_000, 10_000_000] {
        assert!(s.poll_transmit(due + 2_000 + dt, &mut out).is_none());
    }

    // A queued control packet (here the RTT sync a timer emits) counts.
    s.rtt_sync_pending = true;
    s.on_timer(due + 3_000_000);
    assert!(s.has_ctrl() && s.has_tx_work());
    assert!(s.poll_transmit(due + 3_000_000, &mut out).is_some());
    assert!(!s.has_tx_work());
}

#[test]
fn an_idle_verdict_is_never_wrong_under_random_traffic() {
    // Whenever has_tx_work() says no, poll_transmit must return nothing, now
    // and later, until the session is touched again.
    for (seed, fec) in [(1u64, FecMode::Adaptive), (2, FecMode::FixedPpm(200_000)), (3, FecMode::Off)] {
        let mut rng = Rng(seed);
        let mut s = Session::new(SessionConfig {
            latency_us: 80_000,
            fec_mode: fec,
            max_bw_bps: 20_000_000,
            ..clear_cfg(1024)
        });
        s.seed_rtt_us(15_000);
        let mut out = [0u8; MAX_DATAGRAM_LEN];
        let (mut now, mut fseq, mut acked) = (1_000u64, 0u32, 0u32);
        let (mut idle_checks, mut busy) = (0u32, 0u32);
        for step in 0..20_000u32 {
            now += rng.below(3_000);
            match rng.below(10) {
                0..=2 => {
                    let len = rng.below(6_000) as usize;
                    let _ = s.send_frame(now, step, Priority::Ref, &vec![step as u8; len]);
                }
                3..=4 if s.snd_next_new != acked => {
                    // Feedback: advance the ACK, sometimes NAK what is left.
                    let sent = s.snd_next_new.wrapping_sub(acked);
                    acked = acked.wrapping_add(rng.below(sent as u64 + 1) as u32);
                    let naks: Vec<(u32, u32)> = if rng.below(3) == 0 && s.snd_next_new != acked {
                        let lo = acked.wrapping_add(rng.below(4) as u32);
                        vec![(lo, lo.wrapping_add(rng.below(3) as u32))]
                    } else {
                        Vec::new()
                    };
                    fseq += 1;
                    let mut fb = feedback(fseq, now, acked, acked.wrapping_sub(1), &naks);
                    s.on_datagram(now, &mut fb);
                }
                5 => s.on_timer(now),
                _ => {
                    // A bounded flush, as an I/O loop would do.
                    for _ in 0..rng.below(8) {
                        if s.poll_transmit(now, &mut out).is_none() {
                            break;
                        }
                    }
                }
            }
            if s.has_tx_work() {
                busy += 1;
            } else {
                idle_checks += 1;
                for dt in [0u64, 500, 50_000, 5_000_000] {
                    assert!(
                        s.poll_transmit(now + dt, &mut out).is_none(),
                        "seed {seed} step {step}: idle verdict but a datagram came out at +{dt}"
                    );
                }
            }
        }
        assert!(idle_checks > 100 && busy > 500, "seed {seed}: {idle_checks} idle, {busy} busy");
    }
}

// ---------------------------------------------------------------------------
// NAK handling
// ---------------------------------------------------------------------------

#[test]
fn clipped_nak_offsets_equal_the_per_sequence_window_test() {
    let naive = |lo: u32, span: u32, first: u32, n: u32| -> Vec<u32> {
        let next = first.wrapping_add(n);
        (0..span)
            .filter(|&off| {
                let seq = lo.wrapping_add(off);
                !seq_lt(seq, first) && seq_lt(seq, next)
            })
            .collect()
    };
    let mut rng = Rng(77);
    let firsts = [0u32, 1, 2047, 2048, 0x7fff_ffff, 0x8000_0000, u32::MAX - 2048, u32::MAX - 1, u32::MAX];
    let windows = [0u32, 1, 2, 63, 64, 2047, 2048, 2049, 16_384, 1 << 20, (1 << 31) - 1];
    let mut hits = 0usize;
    for round in 0..200_000u32 {
        let first = if round % 2 == 0 {
            firsts[rng.below(firsts.len() as u64) as usize]
        } else {
            rng.next() as u32
        };
        let n = if round % 3 == 0 {
            rng.below(5_000) as u32
        } else {
            windows[rng.below(windows.len() as u64) as usize]
        };
        // Ranges near the floor, near the top of the window, or anywhere.
        let lo = match rng.below(4) {
            0 => first.wrapping_sub(rng.below(2_100) as u32),
            1 => first.wrapping_add(n).wrapping_sub(rng.below(2_100) as u32),
            2 => first.wrapping_add(rng.below(n as u64 + 1) as u32),
            _ => rng.next() as u32,
        };
        let span = 1 + rng.below(2_048) as u32;
        let got: Vec<u32> = nak_offsets_in_window(lo, span, first, n).collect();
        let want = naive(lo, span, first, n);
        assert_eq!(got, want, "lo {lo} span {span} first {first} window {n}");
        hits += usize::from(!want.is_empty());
    }
    assert!(hits > 50_000, "{hits} overlapping cases");
}

#[test]
fn naks_straddling_the_floor_and_the_sequence_wrap_queue_the_same_retransmissions() {
    // A window that crosses 2^32: sequences base .. base + 40, floor at base + 8.
    let base = u32::MAX - 20;
    let mut s = Session::new(SessionConfig {
        latency_us: 200_000,
        ..clear_cfg(256)
    });
    s.seed_rtt_us(20_000);
    s.ensure_snd_init();
    s.snd_first = base;
    s.snd_next_new = base;
    s.snd_next_seq = base;
    for i in 0..40u32 {
        s.try_send_unit(1_000, i, 0, 1, Priority::Ref, &[i as u8; 100]).unwrap();
    }
    drain(&mut s, 1_000);
    let floor = base.wrapping_add(8);
    let top = base.wrapping_add(40);
    let naks = [
        (base.wrapping_sub(30), base.wrapping_add(10)), // starts below the floor
        (u32::MAX - 2, 3),                              // crosses the wrap inside the window
        (top.wrapping_sub(2), top.wrapping_add(500)),   // runs past the newest packet
        (1_000_000, 1_002_047),                         // nowhere near
        (top.wrapping_add(1), top.wrapping_add(9)),     // just past the window
        (floor.wrapping_sub(2_047), floor),             // ends exactly on the floor
        (floor, floor),                                 // the floor a third time
        (5, 4),                                         // span 2^32: ignored
        (floor, floor.wrapping_add(2_048)),             // span 2049: ignored
    ];
    // What the per-sequence rule selects, in wire order (FEC off: every
    // eligible sequence is retransmitted directly, repeats included, but no
    // packet more than twice).
    let mut want = Vec::new();
    for &(lo, hi) in &naks {
        let span = hi.wrapping_sub(lo).wrapping_add(1);
        if span == 0 || span > 2048 {
            continue;
        }
        for off in 0..span {
            let seq = lo.wrapping_add(off);
            let before = want.iter().filter(|&&s| s == seq).count();
            if !seq_lt(seq, floor) && seq_lt(seq, top) && before < 2 {
                want.push(seq);
            }
        }
    }
    assert_eq!(want.len(), 3 + 7 + 2 + 1);
    let mut fb = feedback(1, 30_000, floor, floor.wrapping_sub(1), &naks);
    assert!(s.on_datagram(30_000, &mut fb));
    assert_eq!(s.snd_first, floor);
    let got: Vec<u32> = s.snd_rexmit.iter().map(|&(_, seq, _)| seq).collect();
    assert_eq!(got, want);
    assert_eq!(s.snd_tail_last_us, 30_000, "a NAK postpones the tail probe");

    // A plain ACK leaves the tail-probe clock alone and queues nothing.
    drain(&mut s, 30_000);
    let mut fb = feedback(2, 40_000, floor, floor.wrapping_sub(1), &[]);
    assert!(s.on_datagram(40_000, &mut fb));
    assert!(s.snd_rexmit.is_empty());
    assert_ne!(s.snd_tail_last_us, 40_000);
}

// ---------------------------------------------------------------------------
// Age reclaim against the reference: a sender that releases slots only on
// ACKs and when the ring is full, as every sender did before age reclaim
// ---------------------------------------------------------------------------

/// One simulated stream: a sender and a receiver joined by a fixed-delay
/// link and driven on a fixed clock, so two runs see the same times whatever
/// their timers ask for.
#[derive(Clone, Debug)]
struct Duplex {
    cfg: SessionConfig,
    owd_us: u64,
    /// The one-way delay becomes `.1` from time `.0` on.
    owd_step: Option<(u64, u64)>,
    frame_len: usize,
    frame_iv_us: u64,
    offer_until_us: u64,
    run_until_us: u64,
    tick_us: u64,
    /// Forward loss per thousand datagrams (seeded), plus every `.1`-th.
    loss: (u64, u64),
    /// `(start, length, direction)`: 0 both ways, 1 forward, 2 feedback.
    outages: Vec<(u64, u64, u8)>,
    /// Feedback sent from this time on never arrives.
    feedback_dies_at_us: u64,
    seed: u64,
}

impl Duplex {
    /// The reviewer's backlog reproducer: 1.2 Mbit/s offered against an
    /// 800 kbit/s ceiling for 6 s, so the queue delay reaches about 2 s,
    /// four times the 500 ms keep time, while the receiver acknowledges.
    fn backlogged() -> Self {
        Self {
            cfg: SessionConfig {
                local_conn_id: 1,
                peer_conn_id: 2,
                latency_us: 100_000,
                max_bw_bps: 100_000,
                ring_slots: 4096,
                delivery_mode: DeliveryMode::Immediate,
                fec_mode: FecMode::FixedPpm(200_000),
                fec_window: 8,
                ..SessionConfig::default()
            },
            owd_us: 10_000,
            owd_step: None,
            frame_len: 1316 * 4,
            frame_iv_us: 35_000,
            offer_until_us: 6_000_000,
            run_until_us: 12_000_000,
            tick_us: 500,
            loss: (0, 0),
            outages: Vec::new(),
            feedback_dies_at_us: u64::MAX,
            seed: 1,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    /// `(time, packet type, length, hash)` of every datagram the sender
    /// emitted, in order.
    sent: Vec<(u64, PacketType, usize, u64)>,
    /// Hash of every feedback datagram the receiver emitted, with its time.
    feedback: u64,
    delivered: u64,
    /// `pkts_sent, pkts_rexmit, repairs_proactive_sent, repairs_coded_arq_sent,
    /// feedback_recv, srtt_us, rttvar_us` of the sender.
    tx: [u64; 7],
    /// Largest send window seen, in packets.
    peak_window: u32,
    /// Frames the sender refused.
    refused: u32,
    /// Ticks on which the sender's floor moved without an ACK or a full ring.
    age_released: u32,
}

fn fnv(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Runs `d`. With `age_reclaim` off the sender's age gate is parked, which
/// leaves exactly the reference behaviour (ACK release and ring-full reclaim).
fn run_duplex(d: &Duplex, age_reclaim: bool) -> Outcome {
    const FNV0: u64 = 0xcbf2_9ce4_8422_2325;
    let mut rcfg = d.cfg.clone();
    rcfg.local_conn_id = d.cfg.peer_conn_id;
    rcfg.peer_conn_id = d.cfg.local_conn_id;
    let mut tx = Session::new(d.cfg.clone());
    let mut rx = Session::new(rcfg);
    if !age_reclaim {
        tx.snd_reclaim_at_us = u64::MAX;
    }
    let mut fwd: VecDeque<(u64, Vec<u8>)> = VecDeque::new();
    let mut rev: VecDeque<(u64, Vec<u8>)> = VecDeque::new();
    let mut buf = vec![0u8; MAX_DATAGRAM_LEN];
    let mut frame = vec![0u8; d.frame_len];
    let mut rng = Rng(d.seed);
    let mut out = Outcome {
        sent: Vec::new(),
        feedback: FNV0,
        delivered: 0,
        tx: [0; 7],
        peak_window: 0,
        refused: 0,
        age_released: 0,
    };
    let down = |t: u64, dir: u8| {
        d.outages
            .iter()
            .any(|&(st, len, o)| (o == 0 || o == dir) && t >= st && t < st + len)
    };
    let (mut now, mut fid, mut n_fwd) = (0u64, 0u32, 0u64);
    while now <= d.run_until_us {
        if now < d.offer_until_us && now % d.frame_iv_us == 0 {
            frame.iter_mut().enumerate().for_each(|(i, b)| *b = (i as u32 ^ fid) as u8);
            out.refused += u32::from(tx.send_frame(now, fid, Priority::Ref, &frame).is_none());
            fid += 1;
        }
        let owd = match d.owd_step {
            Some((at, owd)) if now > at => owd,
            _ => d.owd_us,
        };
        while fwd.front().is_some_and(|p| p.0 <= now) {
            let mut p = fwd.pop_front().unwrap();
            rx.on_datagram(now, &mut p.1);
        }
        while rev.front().is_some_and(|p| p.0 <= now) {
            let mut p = rev.pop_front().unwrap();
            tx.on_datagram(now, &mut p.1);
        }
        let floor = tx.snd_first;
        tx.on_timer(now);
        out.age_released += u32::from(tx.snd_first != floor);
        // The reclaim deadline is always ahead of the timer that just ran
        // (an engine that sleeps until it must not spin).
        if age_reclaim {
            let due = tx.next_send_reclaim_us();
            assert!(due.is_none_or(|t| t > now), "reclaim due {due:?} at {now}\n{d:?}");
            assert_eq!(due.is_none(), window(&tx) == 0 && tx.snd_echo_memo.is_empty() || d.cfg.latency_us == 0);
        }
        rx.on_timer(now);
        while rx.recv_packet_with(now, |_, _| ()).is_some() {
            out.delivered += 1;
        }
        while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
            let kind = CommonHeader::decode(&buf[..n]).unwrap().pkt_type;
            out.sent.push((now, kind, n, fnv(FNV0, &buf[..n])));
            n_fwd += 1;
            let lost = (d.loss.0 != 0 && rng.below(1000) < d.loss.0)
                || (d.loss.1 != 0 && n_fwd % d.loss.1 == 0)
                || down(now, 1);
            if !lost {
                fwd.push_back((now + owd, buf[..n].to_vec()));
            }
        }
        while let Some((_, n)) = rx.poll_transmit(now, &mut buf) {
            out.feedback = fnv(out.feedback ^ now, &buf[..n]);
            if now < d.feedback_dies_at_us && !down(now, 2) {
                rev.push_back((now + owd, buf[..n].to_vec()));
            }
        }
        out.peak_window = out.peak_window.max(window(&tx));
        now += d.tick_us;
    }
    let st = tx.stats();
    out.tx = [
        st.pkts_sent,
        st.pkts_rexmit,
        st.repairs_proactive_sent,
        st.repairs_coded_arq_sent,
        st.feedback_recv,
        st.srtt_us as u64,
        st.rttvar_us as u64,
    ];
    out
}

/// Index of the first datagram the two senders do not have in common.
fn first_difference(a: &Outcome, b: &Outcome) -> Option<usize> {
    (0..a.sent.len().max(b.sent.len())).find(|&i| a.sent.get(i) != b.sent.get(i))
}

/// Asserts that age reclaim changes nothing either side puts on the wire.
fn assert_same_wire(d: &Duplex) -> Outcome {
    let with = run_duplex(d, true);
    let reference = run_duplex(d, false);
    if let Some(i) = first_difference(&with, &reference) {
        panic!(
            "datagram {i} differs: with age reclaim {:?}, reference {:?}\n\
             counters {:?} vs {:?}\n{d:?}",
            with.sent.get(i),
            reference.sent.get(i),
            with.tx,
            reference.tx
        );
    }
    assert_eq!(with.feedback, reference.feedback, "feedback differs\n{d:?}");
    assert_eq!(with.delivered, reference.delivered, "{d:?}");
    assert_eq!(with.tx, reference.tx, "{d:?}");
    assert_eq!(with.refused, reference.refused, "{d:?}");
    with
}

/// A random stream. `blackouts` adds outages of up to 3.5 s and receivers
/// whose feedback stops for good; without it outages stay under the 500 ms
/// keep floor, so feedback never stays away longer than a packet is kept.
fn random_duplex(n: u64, blackouts: bool) -> Duplex {
    let mut r = Rng(0x5EED ^ n.wrapping_mul(0x9E37_79B9));
    let mut pick = |xs: &[u64]| xs[r.below(xs.len() as u64) as usize];
    let latency_us = pick(&[20_000, 100_000, 100_000, 400_000, 1_500_000]);
    let fec_mode = match pick(&[0, 1, 2, 3]) {
        0 => FecMode::Off,
        1 => FecMode::Adaptive,
        2 => FecMode::FixedPpm(100_000),
        _ => FecMode::FixedPpm(400_000),
    };
    let mut outages = Vec::new();
    for _ in 0..pick(&[0, 0, 1, 2]) {
        let len = if blackouts {
            pick(&[30_000, 700_000, 1_500_000, 3_500_000])
        } else {
            pick(&[30_000, 120_000, 250_000])
        };
        let start = 300_000 + pick(&[0, 700_000, 2_100_000, 3_300_000]);
        outages.push((start, len, pick(&[0, 1, 2]) as u8));
    }
    let feedback_dies_at_us = if blackouts && pick(&[0, 1, 2, 3]) == 0 {
        pick(&[0, 1_000_000, 2_500_000])
    } else {
        u64::MAX
    };
    Duplex {
        cfg: SessionConfig {
            local_conn_id: 1,
            peer_conn_id: 2,
            latency_us,
            max_bw_bps: pick(&[20_000, 100_000, 100_000, 200_000, 2_000_000, 0]),
            ring_slots: pick(&[64, 512, 4096]) as usize,
            delivery_mode: if pick(&[0, 1]) == 0 {
                DeliveryMode::Tsbpd
            } else {
                DeliveryMode::Immediate
            },
            fec_mode,
            fec_window: pick(&[1, 8, 32, 64]) as u16,
            ..SessionConfig::default()
        },
        owd_us: pick(&[500, 5_000, 20_000, 75_000, 150_000]),
        owd_step: None,
        frame_len: pick(&[200, 1316, 1316 * 4, 1316 * 24]) as usize,
        frame_iv_us: pick(&[2_000, 10_000, 20_000, 35_000, 250_000]),
        offer_until_us: 4_000_000,
        run_until_us: 8_000_000,
        tick_us: pick(&[500, 1_000]),
        loss: (pick(&[0, 0, 10, 50, 150]), 0),
        outages,
        feedback_dies_at_us,
        seed: n,
    }
}

/// Cases per fuzz test: `WAVEY_RECLAIM_FUZZ_CASES`, else `default` (a quarter
/// of it in unoptimised builds, which run these about 20 times slower).
fn fuzz_cases(default: u64) -> u64 {
    std::env::var("WAVEY_RECLAIM_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(if cfg!(debug_assertions) { default / 4 } else { default })
}

#[test]
fn a_backlogged_sender_with_a_live_receiver_sends_what_the_reference_sends() {
    // Queue delay (about 2 s) far beyond the keep time (500 ms): measured
    // from enqueue, every packet would already be "expired" when first sent,
    // and its proactive repair and RTT echo would be lost.
    let base = Duplex::backlogged();
    for (loss_every, owd_step) in [(0, None), (0, Some((3_000_000, 60_000))), (15, None), (15, Some((3_000_000, 60_000)))] {
        let d = Duplex {
            loss: (0, loss_every),
            owd_step,
            ..base.clone()
        };
        let o = assert_same_wire(&d);
        // The scenario is the one intended: backlogged, repaired, measured.
        assert!(o.tx[0] > 300 && o.tx[2] > 50, "{:?}", o.tx);
        assert!(o.sent.last().unwrap().0 > 7_000_000, "the queue outlived the offer");
    }
}

#[test]
fn whatever_is_queued_or_armed_holds_its_packets_past_the_keep_time() {
    // Ten packets sent at t = 1 ms, never acknowledged; keep = 500 ms. `arm`
    // queues something for later, then the timer runs alone at 3 s and the
    // queued item gets its turn at 5 s. Returns the floor after the 3 s
    // timer and what went out at 5 s.
    fn run(age_reclaim: bool, arm: &dyn Fn(&mut Session)) -> (u32, Vec<Vec<u8>>, Session) {
        let mut s = Session::new(SessionConfig {
            latency_us: 100_000,
            ..clear_cfg(256)
        });
        s.seed_rtt_us(20_000);
        if !age_reclaim {
            s.snd_reclaim_at_us = u64::MAX;
        }
        for i in 0..10u32 {
            s.try_send_unit(1_000, i, 0, 1, Priority::Ref, &[i as u8; 300]).unwrap();
        }
        assert_eq!(drain(&mut s, 1_000).len(), 10);
        s.snd_tail_open = false;
        arm(&mut s);
        s.on_timer(3_000_000);
        let floor = s.snd_first;
        let out = drain(&mut s, 5_000_000);
        (floor, out, s)
    }
    let repair = |win_base: u32, win_len: u16| PendingRepair {
        due_us: 5_000_000,
        win_base,
        win_len,
        seed: 7,
        reactive: false,
        priority: Priority::Ref,
    };
    type Arm = Box<dyn Fn(&mut Session)>;
    // (what is queued, the floor it must hold, datagrams it then sends)
    let cases: Vec<(&str, Arm, u32, usize)> = vec![
        ("nothing", Box::new(|_| {}), 10, 0),
        ("retransmission", Box::new(|s| s.snd_rexmit.push_back((5_000_000, 6, Priority::Ref))), 6, 1),
        ("last-chance copy", Box::new(|s| s.snd_copies.push_back((5_000_000, 2, Priority::Ref))), 2, 1),
        ("proactive repair", Box::new(move |s| s.snd_proactive_repairs.push_back(repair(4, 3))), 4, 1),
        ("reactive repair", Box::new(move |s| s.snd_reactive_repairs.push_back(repair(8, 2))), 8, 1),
        (
            "repair reaching back below the floor",
            Box::new(move |s| {
                let mut fb = feedback(1, 2_000, 5, 4, &[]);
                assert!(s.on_datagram(2_000, &mut fb));
                s.snd_proactive_repairs.push_back(repair(3, 4));
            }),
            5,
            1,
        ),
        (
            "repair wholly below the floor",
            Box::new(move |s| {
                let mut fb = feedback(1, 2_000, 5, 4, &[]);
                assert!(s.on_datagram(2_000, &mut fb));
                s.snd_proactive_repairs.push_back(repair(0, 3));
            }),
            10,
            0,
        ),
        (
            "the oldest of several",
            Box::new(move |s| {
                s.snd_rexmit.push_back((5_000_000, 9, Priority::Ref));
                s.snd_reactive_repairs.push_back(repair(7, 2));
                s.snd_copies.push_back((5_000_000, 3, Priority::Ref));
            }),
            3,
            3,
        ),
        // Nobody polled, so the tail-loss probe is still armed for the newest.
        ("tail-loss probe", Box::new(|s| s.snd_tail_open = true), 9, 1),
    ];
    for (name, arm, floor, datagrams) in cases {
        let (got_floor, sent, mut s) = run(true, &*arm);
        let (ref_floor, ref_sent, _) = run(false, &*arm);
        assert_eq!(got_floor, floor, "{name}: floor after the timer");
        assert!(ref_floor == 0 || ref_floor == 5, "{name}: the reference only moves on ACKs");
        assert_eq!(sent, ref_sent, "{name}: datagrams differ from the reference");
        // (Besides the media there may be an RTT-sync control packet.)
        let media = sent
            .iter()
            .filter(|d| {
                let t = CommonHeader::decode(d).unwrap().pkt_type;
                t == PacketType::SourceData || t == PacketType::CodedRepair
            })
            .count();
        assert_eq!(media, datagrams, "{name}");
        // Once it has gone out nothing holds the window any more.
        s.on_timer(5_020_000);
        s.on_timer(5_600_000);
        drain(&mut s, 5_600_000);
        s.on_timer(6_200_000);
        assert_eq!(window(&s), 0, "{name}: released in the end");
        assert_eq!(live_storage(&s), (0, 0), "{name}");
    }
}

#[test]
fn age_reclaim_is_invisible_on_the_wire_while_feedback_flows() {
    // Random streams with a live receiver: slow and fast pacers, queue delays
    // on both sides of the keep time, loss, short outages either way, every
    // FEC policy. The sender with age reclaim must emit, byte for byte and
    // tick for tick, what the reference sender emits.
    let cases = fuzz_cases(120);
    let (mut backlogged, mut repaired, mut rexmitted) = (0u32, 0u32, 0u32);
    // Seed 4507 always runs: a 250 ms outage swallows the last frame and its
    // ACKs, and the tail probe's feedback echoes a packet sent 905 ms before.
    for n in (0..cases).chain([4507]) {
        let d = random_duplex(n, false);
        let o = assert_same_wire(&d);
        let last_sent = o.sent.last().map_or(0, |s| s.0);
        backlogged += u32::from(last_sent > d.offer_until_us + 600_000);
        repaired += u32::from(o.tx[2] + o.tx[3] > 0);
        rexmitted += u32::from(o.tx[1] > 0);
    }
    if cases >= 120 {
        assert!(
            backlogged >= 15 && repaired >= 40 && rexmitted >= 30,
            "{backlogged} {repaired} {rexmitted}"
        );
    }
}

#[test]
fn blackouts_silent_receivers_and_full_rings_do_not_show_age_reclaim_on_the_wire() {
    // Outages of up to 3.5 s and receivers that stop answering: ACKs stay
    // away for longer than a packet is kept, so packets really are released
    // by age, rings fill, and feedback returns echoing packets that are
    // gone. Still nothing either side sends may differ from the reference.
    let cases = fuzz_cases(240);
    let (mut released, mut filled) = (0u32, 0u32);
    let (mut dead, mut window_with, mut window_ref) = (0u32, 0u64, 0u64);
    // Seed 362 always runs: a backlogged sender, a silent receiver and a
    // full ring, where ring-full reclaim must run at the reference's calls.
    for n in (0..cases).chain([362]) {
        let d = random_duplex(n, true);
        let with = assert_same_wire(&d);
        released += u32::from(with.age_released != 0);
        filled += u32::from(with.age_released != 0 && with.refused != 0);
        if d.feedback_dies_at_us == 0 {
            dead += 1;
            window_with += with.peak_window as u64;
            window_ref += run_duplex(&d, false).peak_window as u64;
        }
    }
    println!(
        "{cases} blackout cases identical: {released} released packets by age, {filled} of \
         those also refused frames on a full ring; peak windows of the {dead} silent \
         receivers sum to {window_with} packets against {window_ref}"
    );
    if cases >= 240 {
        assert!(released >= 80 && filled >= 20 && dead >= 10, "{released} {filled} {dead}");
        // What it is for: a silent receiver pins less than the reference
        // (4 s of stream here, against a 3 s keep while RTT is unmeasured).
        assert!(window_with < window_ref, "{window_with} vs {window_ref} packets");
    }
}

#[test]
fn a_late_echo_for_a_packet_released_by_age_still_gives_its_rtt_sample() {
    // Ten packets leave at 1 ms and their ACKs are lost. 900 ms later (keep
    // is 800 ms) feedback arrives that echoes packet 7, held 600 ms by the
    // receiver: a 300 ms round trip. The reference still has the slot.
    let run = |age_reclaim: bool| {
        let mut s = Session::new(SessionConfig {
            latency_us: 400_000,
            ..clear_cfg(64)
        });
        s.seed_rtt_us(300_000);
        if !age_reclaim {
            s.snd_reclaim_at_us = u64::MAX;
        }
        for i in 0..10u32 {
            s.try_send_unit(1_000, i, 0, 1, Priority::Ref, &[i as u8; 300]).unwrap();
        }
        s.on_timer(1_000);
        let mut wire = drain(&mut s, 1_000);
        s.snd_tail_open = false;
        s.on_timer(880_000);
        assert_eq!(window(&s), if age_reclaim { 0 } else { 10 });
        assert_eq!(s.snd_echo_memo.len(), if age_reclaim { 10 } else { 0 });
        // Echo of packet 7 with a 600 ms hold, nothing acknowledged yet.
        let mut buf = vec![0u8; COMMON_HDR_LEN + 28];
        let blen = Feedback::encode_parts(0, 7, 600_000, 0, 0, 256, 1000, &[], &mut buf[COMMON_HDR_LEN..]).unwrap();
        CommonHeader {
            pkt_type: PacketType::Feedback,
            flags: 0,
            path_id: 0,
            payload_len: blen as u16,
            conn_id: 9,
            seq: 1,
            timestamp_us: 901_000,
        }
        .encode(&mut buf);
        assert!(s.on_datagram(901_000, &mut buf));
        wire.extend(drain(&mut s, 901_000));
        // The same echo again, then one that acknowledges up to packet 8:
        // packet 7 is forgotten with the ACK, packet 9 is not.
        let mut fb = feedback(2, 950_000, 8, 7, &[]);
        assert!(s.on_datagram(950_000, &mut fb));
        wire.extend(drain(&mut s, 950_000));
        let after_ack = s.snd_echo_memo.runs.clone();
        let mut fb = feedback(3, 1_200_000, 8, 7, &[]);
        assert!(s.on_datagram(1_200_000, &mut fb));
        wire.extend(drain(&mut s, 1_200_000));
        (s.rtt.srtt_us(), s.rtt.rttvar_us(), wire, after_ack, s)
    };
    let (srtt, rttvar, wire, after_ack, mut s) = run(true);
    let (ref_srtt, ref_rttvar, ref_wire, _, _) = run(false);
    assert_eq!((srtt, rttvar), (ref_srtt, ref_rttvar));
    assert_ne!(srtt, 300_000, "the echo was a sample");
    assert_eq!(wire, ref_wire, "RTT syncs included");
    assert_eq!(after_ack, [(8, 2, 1_000)], "one run: packets 8 and 9, sent at 1 ms");
    // An echo is no sample after 10 s; the memo lets go then, and it never
    // holds more than a ring's worth.
    assert!(run(false).3.is_empty());
    s.on_timer(10_000_999);
    assert_eq!(s.snd_echo_memo.len(), 2);
    s.on_timer(10_600_000);
    assert!(s.snd_echo_memo.is_empty());
    let mut s = Session::new(SessionConfig {
        latency_us: 100_000,
        ..clear_cfg(64)
    });
    s.seed_rtt_us(20_000);
    // 20 ms apart with a 500 ms keep: about 25 packets stay in the window.
    // The released ones still count against the 64-slot ring, so it fills
    // every 64 packets, and the ring-full path, where the reference would
    // release them, forgets them and their echo times.
    let (mut peak, mut resets, mut aged) = (0usize, 0u32, 0u32);
    for i in 0..1_000u64 {
        let now = 1_000 + i * 20_000;
        s.on_timer(now);
        s.try_send_unit(now, i as u32, 0, 1, Priority::Ref, &[1; 100]).unwrap();
        drain(&mut s, now);
        assert!(window(&s) <= 27 && (s.snd_aged + window(&s)) < 64);
        assert!(s.snd_echo_memo.len() <= s.snd_aged as usize);
        peak = peak.max(s.snd_echo_memo.len());
        resets += u32::from(s.snd_aged < aged);
        if s.snd_aged < aged {
            assert!(s.snd_aged == 0 && s.snd_echo_memo.is_empty());
        }
        aged = s.snd_aged;
    }
    assert!(peak >= 30 && resets >= 10, "peak {peak}, {resets} resets");
}

#[test]
fn echo_memo_matches_a_per_packet_model() {
    // Random pushes (bursts sharing a time, gaps for retransmitted packets),
    // ACKs, expiry and lookups against a plain list of `(seq, tx_us)`.
    for (seed, start, span) in [(1u64, 0u32, 64u32), (2, u32::MAX - 300, 64), (3, 77, 4096), (4, u32::MAX - 5, 1)] {
        let mut rng = Rng(seed);
        let mut memo = EchoMemo::new();
        let mut model: VecDeque<(u32, u64)> = VecDeque::new();
        let (mut seq, mut now) = (start, 1_000u64);
        for step in 0..20_000u32 {
            match rng.below(10) {
                0..=5 => {
                    // A burst leaving at one instant, sometimes skipping one.
                    now += rng.below(3) * 700;
                    for _ in 0..1 + rng.below(6) {
                        if rng.below(8) != 0 {
                            memo.push(seq, now, span);
                            model.push_back((seq, now));
                            while model.front().is_some_and(|m| seq.wrapping_sub(m.0) >= span) {
                                model.pop_front();
                            }
                        }
                        seq = seq.wrapping_add(1);
                    }
                }
                6 => {
                    let floor = seq.wrapping_sub(rng.below(span as u64 + 8) as u32);
                    memo.drop_below(floor);
                    while model.front().is_some_and(|m| seq_lt(m.0, floor)) {
                        model.pop_front();
                    }
                }
                7 => {
                    let max_age = 2_000 + rng.below(30_000);
                    memo.expire(now, max_age);
                    while model.front().is_some_and(|m| now - m.1 >= max_age) {
                        model.pop_front();
                    }
                }
                8 if rng.below(40) == 0 => {
                    memo.clear();
                    model.clear();
                }
                _ => {}
            }
            assert_eq!(memo.len(), model.len(), "seed {seed} step {step}");
            assert_eq!(memo.is_empty(), model.is_empty());
            for _ in 0..4 {
                let probe = seq.wrapping_sub(rng.below(span as u64 + 40) as u32).wrapping_add(3);
                let want = model.iter().find(|m| m.0 == probe).map(|m| m.1);
                assert_eq!(memo.tx_us(probe), want, "seed {seed} step {step} seq {probe}");
            }
            if let (Some(a), Some(b)) = (model.front(), model.back()) {
                assert_eq!(memo.tx_us(a.0), Some(a.1));
                assert_eq!(memo.tx_us(b.0), Some(b.1));
                assert!(memo.runs.len() <= model.len());
            }
        }
        assert!(seq.wrapping_sub(start) > 30_000, "the sequence space was walked");
    }
}

#[test]
fn a_latency_set_after_the_first_send_turns_age_reclaim_on() {
    // An engine builds the session before the handshake and sets the
    // negotiated latency afterwards. With no latency bound the first send
    // parks the age gate; the new latency must un-park it.
    let mut s = Session::new(SessionConfig {
        latency_us: 0,
        ..clear_cfg(8192)
    });
    s.seed_rtt_us(30_000);
    s.send_frame(1_000, 0, Priority::Ref, &[1; 100]).unwrap();
    drain(&mut s, 1_000);
    assert_eq!(s.snd_reclaim_at_us, u64::MAX, "no latency bound: left to the ring-full path");
    s.set_latency_us(120_000);
    // 250 packets/s for 10 s to a receiver that never answers.
    for i in 1..2_500u64 {
        let now = 1_000 + i * 4_000;
        s.on_timer(now);
        s.try_send_unit(now, i as u32, 0, 1, Priority::Ref, &[i as u8; 1200]).unwrap();
        drain(&mut s, now);
    }
    // keep = 500 ms = 125 packets, as for a session built with that latency.
    assert!((125..=127).contains(&window(&s)), "window {}", window(&s));
    assert!(live_storage(&s).1 <= 3);
    // And back: without a bound nothing is released by age any more.
    s.set_latency_us(0);
    let floor = s.snd_first;
    for i in 2_500..3_000u64 {
        let now = 1_000 + i * 4_000;
        s.on_timer(now);
        s.try_send_unit(now, i as u32, 0, 1, Priority::Ref, &[i as u8; 1200]).unwrap();
        drain(&mut s, now);
    }
    assert_eq!(s.snd_first, floor);
}

#[test]
fn the_age_gate_does_not_overflow_on_an_unbounded_latency_or_a_far_clock() {
    // "No deadline" written as the largest latency: sends and timers past
    // the 500 ms floor reach the age pass, which must not overflow (a panic
    // in builds with overflow checks) and must release nothing.
    let mut s = Session::new(SessionConfig {
        latency_us: u64::MAX,
        ..clear_cfg(256)
    });
    for (i, now) in [0u64, 600_000, 1_200_000, 60_000_000].into_iter().enumerate() {
        s.on_timer(now);
        s.send_frame(now, i as u32, Priority::Ref, &[1; 100]).unwrap();
        drain(&mut s, now);
    }
    assert_eq!(window(&s), 4);
    assert_eq!(s.snd_reclaim_at_us, u64::MAX, "the oldest packet never ages out");
    // The pass itself at the end of the clock, with and without a window.
    for latency_us in [120_000, u64::MAX - 1] {
        let mut s = Session::new(SessionConfig {
            latency_us,
            ..clear_cfg(256)
        });
        s.ensure_snd_init();
        s.reclaim_send_by_age(u64::MAX - 5);
        assert_eq!(s.snd_reclaim_at_us, u64::MAX);
        s.send_frame(1_000, 0, Priority::Ref, &[1; 100]).unwrap();
        drain(&mut s, 1_000);
        s.snd_tail_open = false;
        s.snd_rexmit.push_back((u64::MAX, 0, Priority::Ref));
        s.reclaim_send_by_age(u64::MAX - 5);
        assert_eq!(window(&s), 1, "held by the queued retransmission");
        assert_eq!(s.snd_reclaim_at_us, u64::MAX);
    }
}

#[test]
fn a_viewer_that_never_acknowledges_stops_counting_as_transmit_work() {
    // 250 packets/s for 2 s to a receiver that never answers, then timers
    // and flushes only. Once every packet has aged out nothing can leave the
    // session any more, and has_tx_work must say so: these are the sessions
    // an engine most wants to skip.
    let mut s = Session::new(SessionConfig {
        latency_us: 100_000,
        ..clear_cfg(8192)
    });
    s.seed_rtt_us(30_000);
    let mut now = 1_000u64;
    for i in 0..500u32 {
        s.on_timer(now);
        s.try_send_unit(now, i, 0, 1, Priority::Ref, &[i as u8; 1200]).unwrap();
        drain(&mut s, now);
        now += 4_000;
    }
    assert!(s.has_tx_work(), "the tail-loss probe is still to come");
    let mut probes = 0;
    for _ in 0..100 {
        now += 20_000;
        s.on_timer(now);
        probes += drain(&mut s, now).len();
    }
    assert!(probes >= 1, "the probes were sent");
    assert_eq!(window(&s), 0, "everything aged out");
    assert!(!s.has_tx_work(), "an empty window has no tail to probe");
    let mut out = [0u8; MAX_DATAGRAM_LEN];
    for dt in [0u64, 1_000, 500_000, 60_000_000] {
        assert!(s.poll_transmit(now + dt, &mut out).is_none());
    }
    // The next packet opens a new tail.
    s.try_send_unit(now, 500, 0, 1, Priority::Ref, &[7; 1200]).unwrap();
    assert_eq!(drain(&mut s, now).len(), 1);
    assert!(s.has_tx_work() && s.snd_tail_probe_due_us().is_some());

    // The same when the ring-full path empties the window: 63 packets fill a
    // 64-slot ring, and 600 ms later a frame that needs the room releases
    // them all. Nothing is left to probe; the new frame is the only work.
    let mut s = Session::new(SessionConfig {
        latency_us: 0,
        ..clear_cfg(64)
    });
    for i in 0..63u32 {
        s.try_send_unit(1_000, i, 0, 1, Priority::Ref, &[1; 100]).unwrap();
    }
    assert_eq!(drain(&mut s, 1_000).len(), 63);
    assert!(s.snd_tail_open);
    s.try_send_unit(601_001, 63, 0, 1, Priority::Ref, &[1; 100]).unwrap();
    assert_eq!((window(&s), s.snd_tail_open), (0, false));
    assert!(s.has_tx_work(), "the unsent packet");
    assert_eq!(drain(&mut s, 601_001).len(), 1);
    assert!(s.snd_tail_open && s.has_tx_work());
}

#[test]
fn an_engine_that_sleeps_until_the_reclaim_deadline_frees_a_silent_peers_packets() {
    // A stream to a viewer that never answers pauses. `timers` is what the
    // engine sleeps on; it calls on_timer and flushes at each deadline, for
    // five minutes. Returns handles on the shared frame, packets still held,
    // echo times still held, and how often the engine woke.
    let run = |with_reclaim_deadline: bool| {
        let mut s = Session::new(SessionConfig {
            latency_us: 100_000,
            ..clear_cfg(1024)
        });
        s.seed_rtt_us(30_000);
        let frame = SharedPayload::from_vec(vec![7; 40_000]);
        let mut now = 1_000u64;
        for i in 0..20u32 {
            s.on_timer(now);
            s.send_frame_shared(now, i, Priority::Ref, &frame).unwrap();
            drain(&mut s, now);
            now += 20_000;
        }
        assert_eq!(frame.handle_count(), 21);
        let mut wakes = 0u32;
        while now < 300_000_000 {
            let mut due = s.next_timeout_us(now);
            if with_reclaim_deadline {
                due = match (due, s.next_send_reclaim_us()) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
            let Some(due) = due else { break };
            assert!(due > now || wakes == 0, "deadline {due} not after {now}");
            now = now.max(due);
            s.on_timer(now);
            drain(&mut s, now);
            wakes += 1;
        }
        (frame.handle_count(), window(&s), s.snd_echo_memo.len(), wakes, now)
    };
    // Timers alone: once the tail-loss probes are spent nothing wakes the
    // session, and it keeps what the last pass could not yet release.
    let (handles, held, _, _, stopped) = run(false);
    assert!(handles > 1 && held > 0, "{handles} handles, {held} packets");
    assert!(stopped < 1_000_000, "the engine went to sleep for good at {stopped}");
    // With the reclaim deadline: everything is returned, in a handful of
    // wake-ups, the last of them when the echo times expire after 10 s.
    let (handles, held, echoes, wakes, stopped) = run(true);
    assert_eq!((handles, held, echoes), (1, 0, 0));
    assert!(wakes <= 40, "{wakes} wake-ups");
    assert!((10_000_000..12_000_000).contains(&stopped), "stopped at {stopped}");
}

#[test]
fn a_latency_raised_after_a_release_does_not_bring_released_packets_back() {
    // The one place age reclaim shows on the wire against a session without
    // it (found by differential fuzzing, 2 cases in 4,000): packets go
    // unacknowledged through a pause longer than their keep time and are
    // released, and only then the latency is raised (here to 0, no bound).
    // Under the new latency a session that still held them would use them
    // again: with no bound the FEC window has no age limit, so the first
    // repair after the pause reaches back over them. They stay released.
    // Returns the source datagrams and each repair's (first packet, count).
    let run = |age_reclaim: bool| {
        let mut s = Session::new(SessionConfig {
            latency_us: 40_000,
            fec_mode: FecMode::FixedPpm(500_000),
            fec_window: 8,
            ..clear_cfg(64)
        });
        s.seed_rtt_us(20_000);
        let park = |s: &mut Session| {
            if !age_reclaim {
                s.snd_reclaim_at_us = u64::MAX;
            }
        };
        park(&mut s);
        let (mut sources, mut repairs) = (Vec::new(), Vec::new());
        let mut flush = |s: &mut Session, now: u64| {
            for d in drain(s, now) {
                match CommonHeader::decode(&d).unwrap().pkt_type {
                    PacketType::SourceData => sources.push(d),
                    PacketType::CodedRepair => repairs.push((
                        u32::from_be_bytes([d[16], d[17], d[18], d[19]]),
                        u16::from_be_bytes([d[20], d[21]]),
                    )),
                    _ => {}
                }
            }
        };
        let mut now = 1_000u64;
        for f in 0..4u32 {
            s.on_timer(now);
            s.send_frame(now, f, Priority::Ref, &[f as u8; 60]).unwrap();
            flush(&mut s, now);
            now += 10_000;
        }
        // Four seconds of silence in both directions; the timer keeps running.
        while now < 4_000_000 {
            s.on_timer(now);
            flush(&mut s, now);
            now += 10_000;
        }
        let held = window(&s);
        s.set_latency_us(0);
        park(&mut s);
        for f in 4..10u32 {
            s.on_timer(now);
            s.send_frame(now, f, Priority::Ref, &[f as u8; 60]).unwrap();
            flush(&mut s, now);
            now += 10_000;
        }
        (held, sources, repairs)
    };
    let (ref_held, ref_sources, ref_repairs) = run(false);
    let (held, sources, repairs) = run(true);
    assert_eq!((ref_held, held), (4, 0), "packets held through the pause");
    // Every source packet and retransmission is the same, and as many
    // repairs are sent at the same places in the stream.
    assert_eq!(sources, ref_sources);
    assert_eq!(repairs.len(), ref_repairs.len());
    assert!(repairs.len() >= 4, "{repairs:?}");
    // The reference's repairs after the pause start in the four old
    // packets; with age reclaim they start at the first packet still held
    // and end at the same packet.
    let after: Vec<_> = repairs.iter().zip(&ref_repairs).filter(|(a, b)| a != b).collect();
    assert!(!after.is_empty(), "{repairs:?} against {ref_repairs:?}");
    for (&(base, len), &(ref_base, ref_len)) in after {
        assert!(ref_base < 4 && base >= 4, "{repairs:?} against {ref_repairs:?}");
        assert_eq!(base + u32::from(len), ref_base + u32::from(ref_len));
    }
}

/// Feedback that lay in the socket until a thread that wakes every
/// millisecond read it: told how long it may have lain, the session finds
/// the path's own round trip; not told, it adds the wait.
#[test]
fn the_wait_of_feedback_in_the_socket_is_not_round_trip() {
    const LOOK_US: u64 = 1_000;
    let run = |path_us: u64, told: bool| {
        let mut s = Session::new(clear_cfg(1024));
        let mut rng = Rng(7);
        let mut now = 1_000_000u64;
        let (mut worst, mut fseq) = (0u32, 0u32);
        for i in 0..400u32 {
            s.try_send_unit(now, i, 0, 1, Priority::Ref, &[1; 100]).unwrap();
            let sent = drain(&mut s, now);
            assert_eq!(sent.len(), 1);
            let arrived = now + path_us;
            // The looks fall anywhere: up to `LOOK_US` after the arrival.
            let read = arrived + rng.below(LOOK_US);
            let seq = CommonHeader::decode(&sent[0]).unwrap().seq;
            let mut fb = feedback(fseq, read, seq + 1, seq, &[]);
            fseq += 1;
            assert!(if told {
                s.on_datagram_waited(read, LOOK_US, &mut fb)
            } else {
                s.on_datagram(read, &mut fb)
            });
            drain(&mut s, read);
            if i >= 200 {
                worst = worst.max(s.stats().srtt_us);
            }
            now += 10_000;
        }
        (worst, s.stats().rttvar_us)
    };
    for path_us in [300, 4_000, 80_000] {
        let (told, told_var) = run(path_us, true);
        let (untold, _) = run(path_us, false);
        assert!(told.abs_diff(path_us as u32) <= 100, "{path_us}: {told}");
        assert!(told_var <= 100, "{path_us}: +-{told_var}");
        assert!(untold > path_us as u32 + 400, "{path_us}: {untold}");
    }
}

/// A path that really gets longer or shorter is followed.
#[test]
fn a_waited_sample_outside_the_range_moves_the_estimate() {
    let mut r = crate::rtt::RttEstimator::new();
    // Nothing to agree with yet.
    assert_eq!(r.nearest(4_000, 5_000), 5_000);
    r.update(5_000);
    assert_eq!(r.nearest(4_500, 5_500), 5_000);
    assert_eq!(r.nearest(7_000, 8_000), 7_000);
    assert_eq!(r.nearest(2_000, 3_000), 3_000);
    assert_eq!(r.nearest(3_000, 3_000), 3_000);
}
