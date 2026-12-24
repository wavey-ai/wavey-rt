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
fn slab_ring_builds_its_tables_on_first_write_only() {
    let mut slab = SlabRing::new(1024);
    assert!(slab.chunks.is_empty() && slab.live.is_empty() && slab.pool.capacity() == 0);
    // Releasing or clearing an untouched slab is a no-op.
    slab.release(700);
    slab.clear_all();
    assert!(slab.chunks.is_empty());
    slab.write(700, &[9, 8, 7], false);
    assert_eq!(slab.chunks.len(), 16);
    assert_eq!(slab.slice(700, 3), &[9, 8, 7]);
    slab.prepare_slot_mut(701, 2).copy_from_slice(&[1, 2]);
    slab.mark_live(701);
    assert_eq!(slab.live[700 >> 6], 2);
    slab.release(700);
    assert!(!slab.chunks[700 >> 6].is_empty());
    slab.release(701);
    assert!(slab.chunks[700 >> 6].is_empty() && slab.pool.len() == 1);

    // `prepare_slot_mut` and `prealloc` build the tables as well.
    let mut b = SlabRing::new(64);
    b.prepare_slot_mut(3, 4).fill(1);
    assert_eq!(b.chunks.len(), 1);
    let mut c = SlabRing::new(256);
    c.prealloc(8);
    assert_eq!((c.chunks.len(), c.pool.len()), (4, 4));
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
    s.on_timer(t0 + 499_000);
    assert_eq!(h.handle_count(), 2, "still inside the keep window");
    assert!(window(&s) >= 4);
    s.on_timer(t0 + 500_001);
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
    assert!(s.ctrl_queue.is_empty() && s.snd_rexmit.is_empty());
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
    assert!(!s.ctrl_queue.is_empty() && s.has_tx_work());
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
        (5, 4),                                         // span 2^32: ignored
        (floor, floor.wrapping_add(2_048)),             // span 2049: ignored
    ];
    // What the per-sequence rule selects, in wire order (FEC off: every
    // eligible sequence is retransmitted directly, repeats included).
    let mut want = Vec::new();
    for &(lo, hi) in &naks {
        let span = hi.wrapping_sub(lo).wrapping_add(1);
        if span == 0 || span > 2048 {
            continue;
        }
        for off in 0..span {
            let seq = lo.wrapping_add(off);
            if !seq_lt(seq, floor) && seq_lt(seq, top) {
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
