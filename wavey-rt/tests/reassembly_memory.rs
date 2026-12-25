//! The reassembler's memory follows the bytes it received, not the fragment
//! count a header claims, and an ordinary frame still takes one allocation.

#[path = "../../wavey-rt-core/tests/support/hostile.rs"]
mod hostile;

use hostile::{alloc_calls, live, noise};
use wavey_rt::client::ClientConfig;
use wavey_rt::mesh::FrameReassembler;
use wavey_rt::SessionLimits;
use wavey_rt_core::{DeliveredPacket, Priority};

#[global_allocator]
static ALLOC: hostile::Counting = hostile::Counting;

fn meta(frame_id: u32, frag_idx: u16, frag_count: u16, len: usize) -> DeliveredPacket {
    DeliveredPacket {
        conn_id: 1,
        seq: 0,
        frame_id,
        frag_idx,
        frag_count,
        priority: Priority::Ref,
        len,
        sender_ts_us: 0,
        delivery_us: 0,
        recovered_by_fec: false,
        retransmitted: false,
    }
}

/// A few small fragments of frames that claim 65,535 of them, for as many
/// frames as the client keeps: in order, with a gap, and with fragments of
/// different sizes.
#[test]
fn a_claimed_fragment_count_sizes_nothing() {
    let frames = ClientConfig::default().max_reassembly_frames as u32;
    for idx in [
        &[0u16][..],
        &[0, 2],
        &[0, 1, 2],
        &[65_534, 0],
        &[0, 1, 5, 3],
    ] {
        for len in [1usize, 65, 1_316] {
            let mut r = FrameReassembler::new(frames as usize);
            let before = live();
            let mut wire = 0;
            // Three times over: what an evicted frame held must not stay.
            for frame in 0..3 * frames {
                for (n, &i) in idx.iter().enumerate() {
                    let len = (len >> n).max(1);
                    assert!(r
                        .push(meta(frame, i, u16::MAX, len), &vec![0; len])
                        .is_none());
                    wire += 24 + len;
                }
            }
            let held = (live() - before) as usize;
            println!("fragments {idx:?} of {len} bytes: {wire} bytes sent, {held} held");
            assert!(held <= (5 << 20) + 4 * wire, "{held} bytes for {wire}");
        }
    }
}

/// A frame whose first fragment promises megabytes and whose others are one
/// byte each does not keep the megabytes in the application's queue.
#[test]
fn a_finished_frame_is_no_larger_than_its_bytes_warrant() {
    let mut r = FrameReassembler::new(4);
    let before = live();
    let mut frames = Vec::new();
    for frame in 0..8 {
        for i in 0..3_000u16 {
            let len = if i == 0 { 1_316 } else { 1 };
            frames.extend(r.push(meta(frame, i, 3_000, len), &vec![0; len]));
        }
    }
    assert_eq!(frames.len(), 8);
    let held = live() - before;
    assert!(held <= 2 << 20, "{held} bytes for 8 frames of 4,315");
}

/// Ordinary frames in order: one allocation each, as large as the frame. So
/// it stays while large frames of other connections are half received.
#[test]
fn an_ordinary_frame_takes_one_allocation() {
    let mut r = FrameReassembler::new(128);
    let data = [7u8; 1_316];
    for conn in 2..5u32 {
        let mut m = meta(0, 0, 1_520, data.len());
        m.conn_id = conn;
        for i in 0..760 {
            m.frag_idx = i;
            assert!(r.push(m, &data).is_none());
        }
    }
    // The first frame also sizes the table of active ones.
    for (frame, frags) in [(1, 16u16), (2, 90), (3, 1_520), (4, 3_000), (5, 90)] {
        let before = alloc_calls();
        let mut done = None;
        for i in 0..frags {
            let len = if i == frags - 1 { 400 } else { data.len() };
            done = done.or(r.push(meta(frame, i, frags, len), &data[..len]));
        }
        let calls = alloc_calls() - before;
        let done = done.expect("complete");
        assert_eq!(done.payload.len(), (frags as usize - 1) * 1_316 + 400);
        assert!(done.payload.capacity() <= frags as usize * 1_316);
        assert!(
            calls <= 1 + u64::from(frame == 1),
            "{calls} allocations for {frags} fragments"
        );
    }
}

/// The first half of a frame of `frags` whole fragments of `conn_id`.
fn half(r: &mut FrameReassembler, conn_id: u32, frame: u32, frags: u16) {
    for i in 0..frags / 2 {
        let mut m = meta(frame, i, frags, 1_316);
        m.conn_id = conn_id;
        assert!(r.push(m, &[7; 1_316]).is_none());
    }
}

/// Allocations for a frame of 1,000 whole fragments of `conn_id`.
fn allocations(r: &mut FrameReassembler, conn_id: u32, frame: u32) -> u64 {
    let before = alloc_calls();
    let mut done = false;
    for i in 0..1_000 {
        let mut m = meta(frame, i, 1_000, 1_316);
        m.conn_id = conn_id;
        done |= r.push(m, &[7; 1_316]).is_some();
    }
    assert!(done);
    alloc_calls() - before
}

/// One reassembler for many connections: frames of all of them in step take
/// one allocation each, and one that announces all it can does not change
/// that for the others.
#[test]
fn each_connection_has_its_own_reserve() {
    for (conns, frags) in [(4u32, 1_292u16), (16, 380), (64, 99)] {
        let mut r = FrameReassembler::new(128);
        for frame in 0..32 {
            let mut m = meta(frame, 0, u16::MAX, 1_316);
            m.conn_id = 999;
            assert!(r.push(m, &[7; 1_316]).is_none());
        }
        let mut calls = 0;
        for frame in 0..4 {
            let before = alloc_calls();
            for i in 0..frags {
                for c in 0..conns {
                    let mut m = meta(frame, i, frags, 1_316);
                    m.conn_id = c;
                    assert_eq!(r.push(m, &[7; 1_316]).is_some(), i + 1 == frags);
                }
            }
            // The first also size the tables.
            calls += if frame == 0 { 0 } else { alloc_calls() - before };
        }
        let each = calls as f64 / f64::from(3 * conns);
        println!("{conns} connections of {frags} fragments: {each:.2} allocations a frame");
        assert!(each < 1.4, "{conns} {frags}: {each}");
    }
}

/// Frames that are never finished give their part of the reserve back when
/// they are pushed out, and when their connection closes.
#[test]
fn what_unfinished_frames_reserved_is_given_back() {
    let mut r = FrameReassembler::new(3);
    for frame in 0..50 {
        half(&mut r, 1, frame, 3_000);
    }
    for frame in 50..53 {
        half(&mut r, 1, frame, 4);
    }
    // Each of these pushes a small one out, or finds the table empty.
    assert!(allocations(&mut r, 1, 100) <= 2);
    for round in 0..20 {
        half(&mut r, 1, 200 + round, 3_000);
        half(&mut r, 1, 300 + round, 3_000);
        r.clear_connection(1);
    }
    assert!(allocations(&mut r, 1, 400) <= 2);
}

/// Frames come out byte for byte whatever order their fragments come in and
/// however often each is repeated.
#[test]
fn shuffled_and_repeated_fragments_reassemble() {
    for round in 0..300u64 {
        let r = &mut FrameReassembler::new(8);
        let rnd = noise(round * 2 + 1, 4_096);
        let count = 2 + (rnd[0] as usize * 7) % 200;
        let frags: Vec<Vec<u8>> = (0..count)
            .map(|i| noise((round << 32) + i as u64, 1 + rnd[i + 1] as usize * 5))
            .collect();
        // From "in order" (round 0) to "anything goes".
        let mut order: Vec<usize> = (0..count).collect();
        for s in 0..(round as usize * count) / 100 {
            let (a, b) = (
                rnd[2 * s % 4_096] as usize,
                rnd[(2 * s + 1) % 4_096] as usize,
            );
            order.swap(a % count, b % count);
        }
        let mut done = Vec::new();
        for (n, &i) in order.iter().enumerate() {
            let m = meta(9, i as u16, count as u16, frags[i].len());
            done.extend(r.push(m, &frags[i]));
            if n + 1 < count && rnd[n % 4_096] % 3 == 0 {
                // A fragment that was already taken, with other bytes.
                let j = order[rnd[(n + 7) % 4_096] as usize % (n + 1)];
                let m = meta(9, j as u16, count as u16, frags[j].len());
                assert!(r.push(m, &vec![0xEE; frags[j].len()]).is_none());
            }
        }
        assert_eq!(done.len(), 1, "round {round}");
        assert_eq!(done[0].payload, frags.concat(), "round {round}");
    }
}

/// Without a reserve a frame's buffer only follows its bytes; the client's
/// settings reach the reassembler and the session.
#[test]
fn the_bounds_can_be_set() {
    let mut r = FrameReassembler::new(128).with_reserve(0);
    let before = live();
    for frame in 0..128 {
        assert!(r.push(meta(frame, 0, u16::MAX, 65), &[0; 65]).is_none());
    }
    let held = live() - before;
    assert!(held < 128 << 10, "{held} bytes for 8,320");

    let limits = SessionLimits {
        decoder_rows_per_ms: 4_096,
        ..SessionLimits::default()
    };
    let cfg = ClientConfig::default()
        .with_reassembly_reserve(1 << 20)
        .with_session_limits(limits);
    assert_eq!(cfg.reassembly_reserve_bytes, 1 << 20);
    assert_eq!(cfg.to_session_config().limits, limits);
}
