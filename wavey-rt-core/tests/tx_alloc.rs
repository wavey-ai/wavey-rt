//! Allocation accounting for the send path: what a session costs before it is
//! used, and that the steady-state send / acknowledge / retransmit loop does
//! not touch the allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{Mutex, MutexGuard, PoisonError};
use wavey_rt_core::session::{mapped_chunks, MAX_DATAGRAM_LEN};
use wavey_rt_core::wire::{CommonHeader, Feedback, PacketType, COMMON_HDR_LEN};
use wavey_rt_core::{FecMode, Priority, Session, SessionConfig, SharedPayload};

thread_local! {
    // Per-thread so tests running in parallel do not see each other.
    static CALLS: Cell<usize> = const { Cell::new(0) };
    static BYTES: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

fn note(bytes: usize) {
    // `try_with`: the allocator can run while a thread's locals are torn down.
    let _ = CALLS.try_with(|c| c.set(c.get() + 1));
    let _ = BYTES.try_with(|b| b.set(b.get() + bytes));
}

// SAFETY: every call is forwarded unchanged to the system allocator; the
// thread-local counters are plain `Cell`s with no destructor and never
// influence the memory returned.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(l.size());
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        note(l.size());
        System.alloc_zeroed(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        note(n.saturating_sub(l.size()));
        System.realloc(p, l, n)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Bytes of a payload chunk. On 64-bit Linux each has a memory mapping of its
/// own, which counts here as a call and its bytes. They are counted for the whole
/// process, so the tests run one at a time ([`alone`]).
const CHUNK: usize = 94_208;

fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `(allocator calls, bytes requested)` made by `f` on this thread.
///
/// The GF(256) level is resolved first. The first session of a process does
/// that, once, and with `WAVEY_RT_GF256` set the standard library hands the
/// variable's value over in a fresh `String`: a cost of the process, which
/// would otherwise be charged to whichever test happens to run first.
fn counted<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    let _ = wavey_rt_core::gf256::level();
    let (c0, b0, m0) = (CALLS.with(Cell::get), BYTES.with(Cell::get), mapped_chunks());
    let r = f();
    let mapped = mapped_chunks() - m0;
    (r, CALLS.with(Cell::get) - c0 + mapped, BYTES.with(Cell::get) - b0 + mapped * CHUNK)
}

fn cfg(ring: usize) -> SessionConfig {
    SessionConfig {
        local_conn_id: 5,
        peer_conn_id: 5,
        ring_slots: ring,
        latency_us: 120_000,
        fec_mode: FecMode::Adaptive,
        ..SessionConfig::default()
    }
}

fn feedback(buf: &mut [u8], fseq: u32, now_us: u64, ack_seq: u32, naks: &[(u32, u32)]) -> usize {
    let blen = Feedback::encode_parts(
        ack_seq,
        ack_seq.wrapping_sub(1),
        0,
        0,
        20_000,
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
        conn_id: 5,
        seq: fseq,
        timestamp_us: now_us as u32,
    }
    .encode(buf);
    COMMON_HDR_LEN + blen
}

#[test]
fn a_new_session_allocates_next_to_nothing_and_warm_up_only_control_buffers() {
    let _alone = alone();
    for ring in [1024usize, 16_384, 65_536] {
        let (mut s, calls, bytes) = counted(|| Session::new(cfg(ring)));
        // Nothing for either direction; the only heap use left is the path
        // table's two-entry reservation (192 B, `PathManager::new`).
        assert!(
            calls <= 1 && bytes <= 256,
            "Session::new, ring {ring}: {calls} calls, {bytes} B"
        );
        let (_, calls, bytes) = counted(|| s.warm_up());
        assert!(calls <= 6 && bytes <= 4096, "warm_up: {calls} calls, {bytes} B");
        // Idempotent.
        let (_, calls, _) = counted(|| s.warm_up());
        assert_eq!(calls, 0);
    }
}

#[test]
fn first_send_cost_does_not_grow_with_the_ring_and_builds_no_receive_state() {
    let _alone = alone();
    let mut per_ring = Vec::new();
    for ring in [1024usize, 8192, 32_768] {
        let mut s = Session::new(cfg(ring));
        s.warm_up();
        let mut out = [0u8; MAX_DATAGRAM_LEN];
        let (_, calls, bytes) = counted(|| {
            s.send_frame(0, 0, Priority::Ref, &[7u8; 1200]).unwrap();
            s.poll_transmit(0, &mut out).unwrap();
        });
        // One 92 KiB payload chunk, one 2 KiB slot block, the per-span tables
        // (24 B per 64 slots) and five small queues: nothing ring-sized.
        let tables = (ring / 64) * 24;
        assert!(
            bytes <= 94_208 + 2_048 + tables + 2_048,
            "ring {ring}: first send allocated {bytes} B in {calls} calls"
        );
        per_ring.push(bytes);
    }
    // 32x the ring costs only the larger pointer tables.
    assert!(per_ring[2] - per_ring[0] <= (32_768 - 1024) / 64 * 24);
}

#[test]
fn acknowledged_sending_is_allocation_free_after_prealloc() {
    let _alone = alone();
    let mut s = Session::new(SessionConfig {
        fec_mode: FecMode::FixedPpm(100_000),
        ..cfg(4096)
    });
    s.warm_up();
    s.prealloc_tx();
    s.seed_rtt_us(20_000);
    let frame = vec![3u8; 40 * 1316];
    let mut out = [0u8; MAX_DATAGRAM_LEN];
    let mut fb = [0u8; 256];
    let mut now = 1_000u64;
    let mut sent = 0u32;
    let mut steady = 0usize;
    for f in 0..600u32 {
        let (_, calls, _) = counted(|| {
            if f > 0 {
                let n = feedback(&mut fb, f, now, sent, &[]);
                assert!(s.on_datagram(now, &mut fb[..n]));
            }
            s.on_timer(now);
            sent = sent.wrapping_add(s.send_frame(now, f, Priority::Ref, &frame).unwrap() as u32);
            let mut t = now;
            loop {
                while s.poll_transmit(t, &mut out).is_some() {}
                match s.next_timeout_us(t) {
                    Some(nx) if nx > t && nx < now + 30_000 => {
                        t = nx;
                        s.on_timer(t);
                    }
                    _ => break,
                }
            }
        });
        // The first frames size the pools; after that nothing may allocate.
        if f >= 8 {
            steady += calls;
        }
        now += 33_333;
    }
    assert_eq!(steady, 0, "steady-state allocator calls");
    assert!(s.stats().repairs_proactive_sent > 0, "FEC path was exercised");
}

#[test]
fn nak_bearing_feedback_and_recovery_are_allocation_free_after_prealloc() {
    let _alone = alone();
    let mut s = Session::new(cfg(4096));
    s.warm_up();
    s.prealloc_tx();
    s.seed_rtt_us(20_000);
    let frame = vec![3u8; 40 * 1316];
    let mut out = [0u8; MAX_DATAGRAM_LEN];
    let mut fb = [0u8; 28 + 28 + 64 * 8];
    let mut now = 1_000u64;
    let mut base = 0u32;
    let (mut steady, mut fb_calls) = (0usize, 0usize);
    // A NAK list of the largest size, mostly outside the window.
    let mut big = [(0u32, 0u32); 64];
    for f in 0..600u32 {
        let (_, calls, _) = counted(|| {
            s.on_timer(now);
            assert_eq!(s.send_frame(now, f, Priority::Ref, &frame), Some(40));
            while s.poll_transmit(now, &mut out).is_some() {}
            // 25 ms later the receiver acknowledges up to this frame and
            // reports an isolated loss and a burst of four inside it.
            let t = now + 25_000;
            let n = feedback(&mut fb, f * 3 + 1, t, base, &[(base + 3, base + 3), (base + 10, base + 13)]);
            let (ok, c, _) = counted(|| s.on_datagram(t, &mut fb[..n]));
            assert!(ok);
            fb_calls += if f >= 8 { c } else { 0 };
            while s.poll_transmit(t, &mut out).is_some() {}
            // A repeat NAK for the burst with 25 ms of its budget left (a
            // last-chance round: fresh coded symbols), then a maximal list.
            let t = now + 95_000;
            let n = feedback(&mut fb, f * 3 + 2, t, base, &[(base + 10, base + 13)]);
            assert!(s.on_datagram(t, &mut fb[..n]));
            for (i, r) in big.iter_mut().enumerate() {
                let lo = base.wrapping_add(20).wrapping_add(i as u32 * 3_000);
                *r = (lo, lo.wrapping_add(2_047));
            }
            let n = feedback(&mut fb, f * 3 + 3, t, base, &big);
            let (ok, c, _) = counted(|| s.on_datagram(t, &mut fb[..n]));
            assert!(ok);
            fb_calls += if f >= 8 { c } else { 0 };
            let mut cur = t;
            loop {
                while s.poll_transmit(cur, &mut out).is_some() {}
                match s.next_timeout_us(cur) {
                    Some(nx) if nx > cur && nx < t + 10_000 => {
                        cur = nx;
                        s.on_timer(cur);
                    }
                    _ => break,
                }
            }
        });
        if f >= 8 {
            steady += calls;
        }
        base = base.wrapping_add(40);
        now += 133_333;
    }
    let st = s.stats();
    assert!(st.pkts_rexmit > 1_000, "retransmits: {}", st.pkts_rexmit);
    assert!(st.repairs_coded_arq_sent > 100, "coded ARQ: {}", st.repairs_coded_arq_sent);
    assert_eq!(fb_calls, 0, "allocator calls inside on_datagram");
    assert_eq!(steady, 0, "steady-state allocator calls");
}

/// Allocator calls and bytes on a receiver's packet path after its first
/// datagram, for a stream that loses two packets in nine and is repaired by
/// 30 % FEC. `prealloc` chooses `prealloc_rx` over `warm_up` alone.
fn lossy_receive_allocations(prealloc: bool) -> (usize, usize, u64) {
    let tcfg = SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        latency_us: 60_000,
        fec_mode: FecMode::FixedPpm(300_000),
        ring_slots: 1024,
        ..SessionConfig::default()
    };
    let rcfg = SessionConfig {
        local_conn_id: 2,
        peer_conn_id: 1,
        ..tcfg.clone()
    };
    let mut tx = Session::new(tcfg);
    let mut rx = Session::new(rcfg);
    tx.warm_up();
    rx.warm_up();
    if prealloc {
        rx.prealloc_rx();
    }
    let mut buf = vec![0u8; MAX_DATAGRAM_LEN];
    let frame = vec![5u8; 1316 * 20];
    let (mut now, mut n, mut calls, mut bytes) = (0u64, 0u64, 0usize, 0usize);
    for f in 0..200u32 {
        tx.on_timer(now);
        tx.send_frame(now, f, Priority::Ref, &frame).unwrap();
        while let Some((_, len)) = tx.poll_transmit(now, &mut buf) {
            n += 1;
            if n % 9 <= 1 {
                continue; // lost
            }
            let (_, c, b) = counted(|| rx.on_datagram(now, &mut buf[..len]));
            if n > 2 {
                calls += c;
                bytes += b;
            }
        }
        let (_, c, b) = counted(|| {
            rx.on_timer(now);
            while rx.recv_packet_with(now, |_, _| ()).is_some() {}
            while rx.poll_transmit(now, &mut buf).is_some() {}
        });
        calls += c;
        bytes += b;
        now += 20_000;
    }
    (calls, bytes, rx.stats().pkts_fec_recovered)
}

#[test]
fn a_receiver_that_only_warmed_up_does_not_allocate_its_recovery_scratch_under_loss() {
    let _alone = alone();
    // An engine calls warm_up() on every session and does not know which
    // will receive. The first media datagram must set up what loss recovery
    // needs (FEC decoder rows, NAK and recovery scratch), as prealloc_rx
    // does, so the recovery path itself finds it ready. What is left to it is
    // storage as the buffer grows (prealloc_rx parks 256 packets' worth: 23
    // pages of 16 KiB and 5 blocks of slots) and the doublings of the credit
    // table from 14 to the 224 entries prealloc_rx takes (4).
    let (lazy_calls, lazy_bytes, lazy_recovered) = lossy_receive_allocations(false);
    let (pre_calls, pre_bytes, pre_recovered) = lossy_receive_allocations(true);
    assert_eq!(lazy_recovered, pre_recovered);
    assert!(lazy_recovered > 500, "FEC repaired {lazy_recovered} packets");
    assert!(
        lazy_calls <= pre_calls + 23 + 5 + 4,
        "warm_up only: {lazy_calls} calls / {lazy_bytes} B after the first datagram; \
         prealloc_rx: {pre_calls} calls / {pre_bytes} B"
    );
}

#[test]
fn the_first_frames_after_prealloc_tx_do_not_allocate() {
    let _alone = alone();
    // A caller preallocates to keep the allocator off its first packets.
    // A 190-fragment frame touches at most four 64-slot spans wherever it
    // starts, so the four payload chunks prealloc_tx parks are enough; the
    // 2 KiB slot blocks for those spans, and room in the pools to take both
    // back, must be parked too. Counted from the very first frame.
    let mut s = Session::new(SessionConfig {
        fec_mode: FecMode::FixedPpm(100_000),
        ..cfg(4096)
    });
    s.warm_up();
    s.prealloc_tx();
    s.seed_rtt_us(20_000);
    let frame = vec![3u8; 190 * 1316];
    let mut out = [0u8; MAX_DATAGRAM_LEN];
    let mut fb = [0u8; 256];
    let (mut now, mut sent, mut packets) = (1_000u64, 0u32, 0u32);
    let (_, calls, bytes) = counted(|| {
        for f in 0..40u32 {
            if f > 0 {
                let n = feedback(&mut fb, f, now, sent, &[]);
                assert!(s.on_datagram(now, &mut fb[..n]));
            }
            s.on_timer(now);
            sent = sent.wrapping_add(s.send_frame(now, f, Priority::Ref, &frame).unwrap() as u32);
            let mut t = now;
            loop {
                while s.poll_transmit(t, &mut out).is_some() {
                    packets += 1;
                }
                match s.next_timeout_us(t) {
                    Some(nx) if nx > t && nx < now + 30_000 => {
                        t = nx;
                        s.on_timer(t);
                    }
                    _ => break,
                }
            }
            now += 33_333;
        }
    });
    assert!(packets >= 40 * 190 && s.stats().repairs_proactive_sent > 0);
    assert_eq!(calls, 0, "{calls} allocator calls ({bytes} B) in the first 40 frames");
}

/// What the fan-out server does for every viewer: a session that only sends
/// from shared buffers. Its preallocation holds no payload chunk, and with it
/// the first frames (and copies of the handle, repairs, feedback) still do
/// not touch the allocator.
#[test]
fn prealloc_tx_shared_takes_no_payload_chunks_and_covers_the_first_shared_frames() {
    let _alone = alone();
    let new = || {
        let mut s = Session::new(SessionConfig {
            fec_mode: FecMode::FixedPpm(100_000),
            ..cfg(1024)
        });
        s.warm_up();
        s.seed_rtt_us(20_000);
        s
    };
    let mut copying = new();
    let (_, _, copying_bytes) = counted(|| copying.prealloc_tx());
    let mut s = new();
    let (_, _, bytes) = counted(|| s.prealloc_tx_shared());
    assert!(bytes < 40_000, "prealloc_tx_shared took {bytes} B");
    assert!(copying_bytes > bytes + 4 * 64 * 1316, "prealloc_tx took {copying_bytes} B");
    let (_, calls, _) = counted(|| s.prealloc_tx_shared());
    assert_eq!(calls, 0, "idempotent");

    let frames: Vec<SharedPayload> = (0..40u8).map(|f| SharedPayload::from_vec(vec![f; 100 * 1316])).collect();
    let mut out = [0u8; MAX_DATAGRAM_LEN];
    let mut fb = [0u8; 256];
    let (mut now, mut sent, mut packets) = (1_000u64, 0u32, 0u32);
    let (_, calls, bytes) = counted(|| {
        for (f, frame) in frames.iter().enumerate() {
            if f > 0 {
                let n = feedback(&mut fb, f as u32, now, sent, &[]);
                assert!(s.on_datagram(now, &mut fb[..n]));
            }
            s.on_timer(now);
            sent += s.send_frame_shared(now, f as u32, Priority::Ref, frame).unwrap() as u32;
            let mut t = now;
            loop {
                while s.poll_transmit(t, &mut out).is_some() {
                    packets += 1;
                }
                match s.next_timeout_us(t) {
                    Some(nx) if nx > t && nx < now + 30_000 => {
                        t = nx;
                        s.on_timer(t);
                    }
                    _ => break,
                }
            }
            now += 33_333;
        }
    });
    assert!(packets >= 40 * 100 && s.stats().repairs_proactive_sent > 0);
    assert_eq!(calls, 0, "{calls} allocator calls ({bytes} B) in the first 40 frames");

    // It is a preallocation, not a mode: a copying send still works.
    assert!(s.send_frame(now, 40, Priority::Ref, &[9u8; 3_000]).is_some());
    assert!(s.poll_transmit(now, &mut out).is_some());
}
