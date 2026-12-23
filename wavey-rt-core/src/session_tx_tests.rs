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
