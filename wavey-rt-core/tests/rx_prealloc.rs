//! `Session::prealloc_rx` moves the receive direction's first-use
//! allocations off the path that handles datagrams. This counts allocator
//! calls made by the receiver while it takes a lossy stream.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use wavey_rt_core::{
    session::MAX_DATAGRAM_LEN,
    wire::{CommonHeader, PacketType},
    FecMode, Priority, Session, SessionConfig,
};

thread_local! {
    /// Allocator calls (alloc, zeroed alloc, realloc) made by this thread.
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: every method forwards its arguments unchanged to `System`, which
// upholds the `GlobalAlloc` contract; the only addition is a thread-local
// counter with a `const` initialiser and no destructor, so touching it
// neither allocates nor runs code after thread-local teardown.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        // SAFETY: the caller's `layout` is passed through as received.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        // SAFETY: as above.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        // SAFETY: `ptr` came from this allocator, which only hands out
        // `System` blocks, and is passed with the layout it was given.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: as for `realloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocs() -> u64 {
    ALLOCS.with(Cell::get)
}

fn config(fec: FecMode) -> SessionConfig {
    SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        fec_mode: fec,
        fec_window: 8,
        max_bw_bps: 0,
        latency_us: 120_000,
        ..SessionConfig::default()
    }
}

/// Everything a sender emits for `frames` frames of 8 fragments.
fn stream(fec: FecMode, frames: u32) -> Vec<(PacketType, u32, Vec<u8>)> {
    let mut tx = Session::new(config(fec));
    let mut out = Vec::new();
    let mut buf = vec![0u8; MAX_DATAGRAM_LEN];
    let payload = vec![0x5Au8; 1_200 * 8];
    let mut now = 1_000u64;
    for fid in 0..frames {
        tx.send_frame(now, fid, Priority::Ref, &payload).unwrap();
        for _ in 0..64 {
            now += 50;
            tx.on_timer(now);
            while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
                let h = CommonHeader::decode(&buf[..n]).unwrap();
                out.push((h.pkt_type, h.seq, buf[..n].to_vec()));
            }
        }
    }
    out
}

struct Outcome {
    /// Allocator calls inside the receiver's own calls.
    allocs: u64,
    delivered: usize,
    fec_recovered: u64,
    naks_sent: usize,
}

/// Feeds `pkts` to a receiver, dropping the source packets in `lost`, with
/// timers, feedback and delivery running as an engine would run them.
fn receive(
    mut rx: Session,
    pkts: &[(PacketType, u32, Vec<u8>)],
    lost: &[u32],
) -> Outcome {
    // Buffers of the harness itself are created before counting starts.
    let mut dgrams: Vec<Vec<u8>> = pkts
        .iter()
        .filter(|(ty, seq, _)| !(*ty == PacketType::SourceData && lost.contains(seq)))
        .map(|(_, _, d)| d.clone())
        .collect();
    let mut buf = vec![0u8; MAX_DATAGRAM_LEN];
    let (mut delivered, mut naks_sent) = (0usize, 0usize);
    let mut now = 50_000u64;
    let before = allocs();
    for d in &mut dgrams {
        now += 150;
        assert!(rx.on_datagram(now, d));
        rx.on_timer(now);
        while rx.recv_packet_with(now, |_, _| ()).is_some() {
            delivered += 1;
        }
        while let Some((_, n)) = rx.poll_transmit(now, &mut buf) {
            // Fixed feedback body is 28 bytes; NAK ranges follow it.
            naks_sent += (n - 16 - 28) / 8;
        }
    }
    // Run the clock out so every hole is NAKed again, expires and the rest
    // is delivered.
    for _ in 0..400 {
        now += 1_000;
        rx.on_timer(now);
        while rx.recv_packet_with(now, |_, _| ()).is_some() {
            delivered += 1;
        }
        while let Some((_, n)) = rx.poll_transmit(now, &mut buf) {
            naks_sent += (n - 16 - 28) / 8;
        }
    }
    let allocs = allocs() - before;
    Outcome {
        allocs,
        delivered,
        fec_recovered: rx.stats().pkts_fec_recovered,
        naks_sent,
    }
}

/// After `prealloc_rx` a receiver takes a stream with losses (NAKed holes,
/// hole expiry, feedback) and an FEC recovery that is credited as a loss
/// without calling the allocator once.
#[test]
fn prealloc_rx_receives_a_lossy_stream_without_allocating() {
    // No FEC: 200 packets, 30 of them lost in ones, twos and a burst.
    let lost: Vec<u32> = (0..200u32)
        .filter(|s| s % 17 == 3 || s % 29 == 11 || s % 29 == 12 || (120..132).contains(s))
        .collect();
    let pkts = stream(FecMode::Off, 25);
    assert_eq!(pkts.len(), 200);
    let mut rx = Session::new(SessionConfig {
        local_conn_id: 2,
        peer_conn_id: 1,
        ..config(FecMode::Off)
    });
    rx.prealloc_rx();
    let o = receive(rx, &pkts, &lost);
    assert_eq!(o.delivered, 200 - lost.len());
    assert!(o.naks_sent >= 20, "only {} NAK ranges sent", o.naks_sent);
    assert_eq!(o.allocs, 0, "allocator calls on the receive path under loss");

    // FEC on, one packet lost and recovered by the next repair.
    let pkts = stream(FecMode::FixedPpm(500_000), 12);
    assert!(pkts.iter().any(|p| p.0 == PacketType::CodedRepair));
    let mut rx = Session::new(SessionConfig {
        local_conn_id: 2,
        peer_conn_id: 1,
        ..config(FecMode::FixedPpm(500_000))
    });
    rx.prealloc_rx();
    let o = receive(rx, &pkts, &[21]);
    assert_eq!(o.fec_recovered, 1);
    assert_eq!(o.delivered, 96);
    assert_eq!(o.allocs, 0, "allocator calls on the receive path with FEC");
}

/// Without the opt-in the same streams are received just the same; the
/// memory is taken on first use instead.
#[test]
fn without_prealloc_rx_the_same_stream_allocates_on_first_use() {
    let pkts = stream(FecMode::FixedPpm(500_000), 12);
    let rx = Session::new(SessionConfig {
        local_conn_id: 2,
        peer_conn_id: 1,
        ..config(FecMode::FixedPpm(500_000))
    });
    let o = receive(rx, &pkts, &[21]);
    assert_eq!((o.fec_recovered, o.delivered), (1, 96));
    assert!(o.allocs > 0);
}
