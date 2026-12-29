//! Timed 12-case 4K netsim benchmark for Rust `wavey-rt-core` (mirroring
//! `wavey-rt-core/tests/netsim.rs` and `experiments/blood/netsim_lab.blood`
//! bit-for-bit so Rust vs Blood delivery, recovery, and CPU speed are strictly
//! apples-to-apples).
//!
//! # What is timed
//!
//! - `wall`: one whole `simulate()` call (session setup, simulator, payload
//!   checks, protocol and the per-call timers themselves).
//! - `proto`: the sum of the time spent inside protocol calls (`send_frame`,
//!   `on_datagram`, `on_timer`, `recv_packet_with` minus the payload check,
//!   `poll_transmit`, `next_timeout_us`), each bracketed by a pair of clock
//!   reads, exactly the regions `netsim_lab.blood` brackets with
//!   `std.perf.now_ns()`.
//!
//! A 12-case run makes about 10.6 million clock reads, so the cost of one read
//! is part of both figures. The default clock is therefore the primitive
//! Blood's `std.perf.now_ns` is documented to read
//! (`clock_gettime_nsec_np(CLOCK_UPTIME_RAW)` on macOS,
//! `clock_gettime(CLOCK_MONOTONIC)` on Linux) and not `std::time::Instant`,
//! whose `now()`/`elapsed()` pairs cost about twice as much on macOS.
//!
//! # Options (environment variables; all default to the plain one-pass run)
//!
//! - `NETSIM_REPEAT=N`: run the 12 cases N times, print the lines of the pass
//!   with the lowest total wall, then one `TOTAL 12-case 4K netsim (rust)
//!   REPEAT xN` line with min / median / max of the per-pass totals and the
//!   mode. The counters must be identical in every pass.
//! - `NETSIM_CLOCK=raw|ticks|instant|off`: per-call timer. `raw` (default) is
//!   Blood's primitive; `ticks` is the cheapest raw counter (`mach_absolute_time`
//!   on macOS, same as `raw` elsewhere); `instant` is the `std::time::Instant`
//!   pair this harness used before; `off` takes no per-call reads at all, so
//!   `wall` is free of timer overhead and `proto` prints as 0.
//! - `NETSIM_WIRE=heap|fifo`: in-flight packet queue. `heap` (default) is the
//!   original `BinaryHeap` with one `Vec` allocation and copy per datagram,
//!   which is what `netsim_lab.blood` does (`WireHeap`, and for each datagram
//!   `Vec.with_capacity_u8` then `push_bytes`). `fifo` is a FIFO over a
//!   recycled fixed-stride arena that the sessions write datagrams straight
//!   into: less simulator work, so a lower `wall`, but not comparable with
//!   Blood (below). Both deliver exactly the same packets at the same
//!   simulated times (see `fifo_wire_matches_heap_wire`).
//! - `NETSIM_CHECK=1|0`: `0` skips the full-payload compare of every delivered
//!   packet (headers, ordering and the 8-byte stamp are still checked).
//! - `NETSIM_RX_WARM=0|1`: `1` reads one byte of every cache line of a datagram
//!   just before `on_datagram` is timed, which is the state a kernel receive
//!   copy leaves it in. By default a datagram is delivered as cold as its time
//!   on the simulated wire left it (as in `netsim_lab.blood`), and part of
//!   `on_datagram`'s measured time is waiting for those bytes.
//!
//! # Comparing with the Blood harness
//!
//! The plain run (no `NETSIM_*` variable set) is the one that is like for like
//! with `netsim_lab.blood` as it stands, for both figures: the same clock
//! primitive around the same regions, and the same simulator work per datagram
//! (a heap push and pop, an allocation and a copy). Every other mode measures
//! something Blood's harness does not, so its figures must not be put beside
//! Blood's. In particular with `NETSIM_WIRE=fifo`, `wall` is lower because the
//! simulator does less work, and `proto` reads a few percent higher: popping
//! the heap overlaps, outside the timed region, the first cache misses on the
//! cold datagram that `on_datagram` otherwise waits for inside it. `proto` is
//! that sensitive to what the harness executes just before a clock read, in
//! either language. `fifo` becomes the right default only once
//! `netsim_lab.blood` has the same queue.
//!
//! # Output
//!
//! Everything is printed on stdout and nothing on stderr (except an option
//! parse error, which exits with status 2). The plain run prints exactly the
//! lines it always has. A run in any other mode says so at the end of its
//! `TOTAL 12-case` line (` | clock=.. wire=.. check=.. rx_warm=..`), so a
//! captured log shows what was measured; a `TOTAL 12-case` line with no such
//! suffix is the like-for-like mode. The only lines the options add to or
//! change start with `TOTAL 12-case`; every other line is the same in every
//! mode up to its ` | wall=` timings, so a counter check that drops the
//! `TOTAL 12-case` lines and the timings gives the same answer whatever
//! `NETSIM_*` variables are exported.

use std::collections::{BinaryHeap, VecDeque};
use std::time::Instant;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{
    DeliveredPacket, EphemeralKeypair, FecMode, Priority, Session, SessionConfig,
    DEFAULT_MTU_PAYLOAD as MTU,
};

// ---------------------------------------------------------------------------
// Per-call timers
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod sys {
    /// `CLOCK_UPTIME_RAW` from `<time.h>`.
    pub const CLOCK_UPTIME_RAW: u32 = 8;

    #[repr(C)]
    pub struct MachTimebaseInfo {
        pub numer: u32,
        pub denom: u32,
    }

    extern "C" {
        pub fn clock_gettime_nsec_np(clock_id: u32) -> u64;
        pub fn mach_absolute_time() -> u64;
        pub fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod sys {
    /// `CLOCK_MONOTONIC` from `<time.h>`.
    pub const CLOCK_MONOTONIC: i32 = 1;

    /// `struct timespec` on every 64-bit Linux ABI (glibc and musl).
    #[repr(C)]
    pub struct Timespec {
        pub tv_sec: i64,
        pub tv_nsec: i64,
    }

    extern "C" {
        pub fn clock_gettime(clock_id: i32, ts: *mut Timespec) -> i32;
    }
}

/// Monotonic nanoseconds from the same primitive as Blood's `std.perf.now_ns`:
/// `clock_gettime_nsec_np(CLOCK_UPTIME_RAW)` on macOS.
#[cfg(target_os = "macos")]
#[inline(always)]
pub fn raw_now_ns() -> u64 {
    // SAFETY: the function takes a clock id by value and has no other
    // preconditions; `CLOCK_UPTIME_RAW` exists on every macOS since 10.12.
    unsafe { sys::clock_gettime_nsec_np(sys::CLOCK_UPTIME_RAW) }
}

/// Monotonic nanoseconds from the same primitive as Blood's `std.perf.now_ns`:
/// `clock_gettime(CLOCK_MONOTONIC)` (a vDSO call) on Linux.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[inline(always)]
pub fn raw_now_ns() -> u64 {
    let mut ts = sys::Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a live, writable `struct timespec` with the layout every
    // 64-bit Linux libc uses (two 64-bit fields), and `CLOCK_MONOTONIC` is
    // always available, so the call only writes those 16 bytes.
    let rc = unsafe { sys::clock_gettime(sys::CLOCK_MONOTONIC, &mut ts) };
    debug_assert_eq!(rc, 0);
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

/// Portable fallback: nanoseconds since the first call, from `Instant`.
#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", target_pointer_width = "64")
)))]
#[inline(always)]
pub fn raw_now_ns() -> u64 {
    static ANCHOR: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    ANCHOR.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// The pair of reads that brackets one protocol call.
pub trait Clock {
    type Stamp: Copy;
    fn now() -> Self::Stamp;
    /// Clock units elapsed since `t0`.
    fn since(t0: Self::Stamp) -> u64;
    /// Converts a sum of `since` values to nanoseconds.
    #[inline]
    fn to_ns(units: u64) -> u64 {
        units
    }
}

/// Blood's `std.perf.now_ns` primitive (the default).
pub struct RawClock;
impl Clock for RawClock {
    type Stamp = u64;
    #[inline(always)]
    fn now() -> u64 {
        raw_now_ns()
    }
    #[inline(always)]
    fn since(t0: u64) -> u64 {
        raw_now_ns() - t0
    }
}

/// The cheapest raw monotonic counter: `mach_absolute_time` ticks on macOS,
/// scaled to nanoseconds once per case with `mach_timebase_info`. It is the
/// counter `CLOCK_UPTIME_RAW` is derived from. Elsewhere it is `RawClock`.
pub struct TickClock;
#[cfg(target_os = "macos")]
impl Clock for TickClock {
    type Stamp = u64;
    #[inline(always)]
    fn now() -> u64 {
        // SAFETY: no arguments and no preconditions.
        unsafe { sys::mach_absolute_time() }
    }
    #[inline(always)]
    fn since(t0: u64) -> u64 {
        Self::now() - t0
    }
    fn to_ns(units: u64) -> u64 {
        let mut tb = sys::MachTimebaseInfo { numer: 0, denom: 0 };
        // SAFETY: `tb` is a live, writable `mach_timebase_info_data_t` (two
        // `u32`), which is all the call writes.
        let rc = unsafe { sys::mach_timebase_info(&mut tb) };
        assert!(rc == 0 && tb.denom != 0, "mach_timebase_info failed");
        (u128::from(units) * u128::from(tb.numer) / u128::from(tb.denom)) as u64
    }
}
#[cfg(not(target_os = "macos"))]
impl Clock for TickClock {
    type Stamp = u64;
    #[inline(always)]
    fn now() -> u64 {
        raw_now_ns()
    }
    #[inline(always)]
    fn since(t0: u64) -> u64 {
        raw_now_ns() - t0
    }
}

/// `std::time::Instant` pairs, as this harness timed before.
pub struct InstantClock;
impl Clock for InstantClock {
    type Stamp = Instant;
    #[inline(always)]
    fn now() -> Instant {
        Instant::now()
    }
    #[inline(always)]
    fn since(t0: Instant) -> u64 {
        t0.elapsed().as_nanos() as u64
    }
}

/// No per-call reads: `proto` is reported as 0 and `wall` carries no timer cost.
pub struct NoClock;
impl Clock for NoClock {
    type Stamp = ();
    #[inline(always)]
    fn now() {}
    #[inline(always)]
    fn since(_: ()) -> u64 {
        0
    }
}

#[derive(Clone)]
struct Rng(u64);
impl Rng {
    #[inline]
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    #[inline]
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[derive(Clone, Copy)]
pub struct SimCase {
    label: &'static str,
    rtt_ms: u64,
    latency_ms: u64,
    loss_pct: f64,
    burst_len: f64,
    outage_ms: u64,
    outage_every_ms: u64,
    rate_mbps: f64,
    secs: u64,
    encrypted: bool,
    fec_mode: FecMode,
}

#[derive(Clone, Debug)]
pub struct SimOutcome {
    frames_total: u64,
    frames_bad: u64,
    pkts_rexmit: u64,
    repairs_pro: u64,
    repairs_arq: u64,
    pkts_fec_recovered: u64,
    tail_naks: u64,
    overhead_pct: f64,
    p50_ms: f64,
    p99_ms: f64,
    wall_ms: f64,
    proto_ms: f64,
}

impl SimOutcome {
    /// Every deterministic field (all but the two timings), floats by bit pattern.
    pub fn counters(&self) -> [u64; 10] {
        [
            self.frames_total,
            self.frames_bad,
            self.pkts_rexmit,
            self.repairs_pro,
            self.repairs_arq,
            self.pkts_fec_recovered,
            self.tail_naks,
            self.overhead_pct.to_bits(),
            self.p50_ms.to_bits(),
            self.p99_ms.to_bits(),
        ]
    }
}

// ---------------------------------------------------------------------------
// Simulated wire (in-flight datagrams)
// ---------------------------------------------------------------------------

/// Packets in flight, delivered in `(arrive_us, order)` order.
pub trait Wire {
    fn new() -> Self;
    /// Arrival time of the next packet to deliver.
    fn next_arrival_us(&self) -> Option<u64>;
    /// The buffer (`MAX_DATAGRAM_LEN` bytes) the next datagram is written to.
    /// It stays the same buffer until `commit` takes it.
    fn tx_buf(&mut self) -> &mut [u8];
    /// Queues the first `len` bytes of `tx_buf()`. `order` breaks ties between
    /// equal arrival times.
    fn commit(&mut self, arrive_us: u64, order: u64, to_rx: bool, len: usize);
    /// If the next packet has arrived by `now_us`, hands it to `f` (direction,
    /// mutable datagram bytes), releases it and returns true.
    fn deliver_due(&mut self, now_us: u64, f: impl FnOnce(bool, &mut [u8])) -> bool;
}

#[derive(Eq, PartialEq)]
struct InFlight {
    arrive_us: u64,
    order: u64,
    to_rx: bool,
    data: Vec<u8>,
}

impl Ord for InFlight {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .arrive_us
            .cmp(&self.arrive_us)
            .then_with(|| other.order.cmp(&self.order))
    }
}
impl PartialOrd for InFlight {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The original queue: one transmit buffer, a min-heap on `(arrive_us, order)`
/// and one heap allocation plus copy per datagram (what `netsim_lab.blood`
/// does).
pub struct HeapWire {
    heap: BinaryHeap<InFlight>,
    tx_buf: Vec<u8>,
}

impl Wire for HeapWire {
    fn new() -> Self {
        Self {
            heap: BinaryHeap::with_capacity(1024),
            tx_buf: vec![0u8; MAX_DATAGRAM_LEN],
        }
    }

    #[inline]
    fn next_arrival_us(&self) -> Option<u64> {
        self.heap.peek().map(|p| p.arrive_us)
    }

    #[inline]
    fn tx_buf(&mut self) -> &mut [u8] {
        &mut self.tx_buf
    }

    #[inline]
    fn commit(&mut self, arrive_us: u64, order: u64, to_rx: bool, len: usize) {
        self.heap.push(InFlight {
            arrive_us,
            order,
            to_rx,
            data: self.tx_buf[..len].to_vec(),
        });
    }

    #[inline]
    fn deliver_due(&mut self, now_us: u64, f: impl FnOnce(bool, &mut [u8])) -> bool {
        if !self.heap.peek().is_some_and(|p| p.arrive_us <= now_us) {
            return false;
        }
        let mut pkt = self.heap.pop().unwrap();
        f(pkt.to_rx, &mut pkt.data);
        true
    }
}

/// Arena slot size: one maximum datagram, rounded up to whole cache lines.
const WIRE_STRIDE: usize = (MAX_DATAGRAM_LEN + 63) & !63;

#[derive(Clone, Copy)]
struct FifoEntry {
    arrive_us: u64,
    slot: u32,
    len: u16,
    to_rx: bool,
}

/// FIFO queue over a recycled fixed-stride arena: no allocation and no copy
/// per datagram, and O(1) push/pop. The session writes each datagram straight
/// into a free arena slot, and `commit` just queues that slot.
///
/// Both directions have the same constant one-way delay and simulated time
/// never goes back, so packets are pushed in non-decreasing `arrive_us` with a
/// strictly increasing `order`: commit order is already the heap's pop order.
/// `commit` asserts that, so a simulator change that breaks it fails loudly
/// instead of silently reordering deliveries.
pub struct FifoWire {
    queue: VecDeque<FifoEntry>,
    /// `slots * WIRE_STRIDE` bytes; grows to the peak number of packets in flight.
    arena: Vec<u8>,
    /// Released slots, reused last-in first-out so the hot ones stay cached.
    free: Vec<u32>,
    /// The slot `tx_buf` handed out and `commit` has not queued yet.
    pending: Option<u32>,
    last_arrive_us: u64,
    last_order: u64,
}

impl FifoWire {
    /// Slots the arena has grown to (the peak number of packets in flight).
    pub fn slots(&self) -> usize {
        self.arena.len() / WIRE_STRIDE
    }
}

impl Wire for FifoWire {
    fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(1024),
            arena: Vec::new(),
            free: Vec::new(),
            pending: None,
            last_arrive_us: 0,
            last_order: 0,
        }
    }

    #[inline]
    fn next_arrival_us(&self) -> Option<u64> {
        self.queue.front().map(|e| e.arrive_us)
    }

    #[inline]
    fn tx_buf(&mut self) -> &mut [u8] {
        let slot = match self.pending {
            Some(slot) => slot,
            None => {
                let slot = match self.free.pop() {
                    Some(slot) => slot,
                    None => {
                        // Zero-filling touches the new pages here, outside
                        // any timed protocol call.
                        let slot = self.slots();
                        self.arena.resize((slot + 1) * WIRE_STRIDE, 0);
                        slot as u32
                    }
                };
                self.pending = Some(slot);
                slot
            }
        };
        let start = slot as usize * WIRE_STRIDE;
        &mut self.arena[start..start + MAX_DATAGRAM_LEN]
    }

    #[inline]
    fn commit(&mut self, arrive_us: u64, order: u64, to_rx: bool, len: usize) {
        assert!(
            self.queue.is_empty() || (arrive_us, order) > (self.last_arrive_us, self.last_order),
            "FifoWire needs commits in increasing (arrive_us, order)"
        );
        assert!(len <= MAX_DATAGRAM_LEN);
        let slot = self.pending.take().expect("commit without tx_buf");
        self.last_arrive_us = arrive_us;
        self.last_order = order;
        self.queue.push_back(FifoEntry {
            arrive_us,
            slot,
            len: len as u16,
            to_rx,
        });
    }

    #[inline]
    fn deliver_due(&mut self, now_us: u64, f: impl FnOnce(bool, &mut [u8])) -> bool {
        let Some(&e) = self.queue.front() else {
            return false;
        };
        if e.arrive_us > now_us {
            return false;
        }
        self.queue.pop_front();
        let start = e.slot as usize * WIRE_STRIDE;
        f(e.to_rx, &mut self.arena[start..start + e.len as usize]);
        self.free.push(e.slot);
        true
    }
}

struct LossModel {
    rng: Rng,
    p_loss: f64,
    burst_len: f64,
    in_burst: bool,
}

impl LossModel {
    fn new(seed: u64, loss_pct: f64, burst_len: f64) -> Self {
        Self {
            rng: Rng(seed),
            p_loss: loss_pct / 100.0,
            burst_len: burst_len.max(1.0),
            in_burst: false,
        }
    }

    #[inline]
    fn drop(&mut self) -> bool {
        if self.p_loss <= 0.0 {
            return false;
        }
        if self.burst_len <= 1.0 {
            return self.rng.unit() < self.p_loss;
        }
        let p_leave = 1.0 / self.burst_len;
        let p_enter = (self.p_loss * p_leave) / (1.0 - self.p_loss).max(1e-6);
        if self.in_burst {
            if self.rng.unit() < p_leave {
                self.in_burst = false;
            }
        } else if self.rng.unit() < p_enter {
            self.in_burst = true;
        }
        self.in_burst
    }
}

#[inline]
fn stamp(frame: &mut [u8], fid: u32) {
    for (idx, part) in frame.chunks_mut(MTU).enumerate() {
        let id = (u64::from(fid) << 16) | idx as u64;
        for (dst, byte) in part.iter_mut().zip(id.to_le_bytes()) {
            *dst = byte;
        }
    }
}

#[inline]
fn check_video(
    m: DeliveredPacket,
    data: &[u8],
    frame: &[u8],
    sent_ts: u64,
    sent_count: u16,
    check_payload: bool,
) {
    assert_eq!(m.frag_count, sent_count);
    assert!(m.frag_idx < sent_count);
    assert_eq!(
        m.seq,
        m.frame_id * u32::from(sent_count) + u32::from(m.frag_idx)
    );
    assert_eq!(m.sender_ts_us, sent_ts as u32);
    assert_eq!(
        m.priority,
        if m.frame_id % 24 == 0 {
            Priority::Idr
        } else {
            Priority::Ref
        }
    );
    let start = m.frag_idx as usize * MTU;
    let part = &frame[start..frame.len().min(start + MTU)];
    assert_eq!(data.len(), part.len());
    let n = part.len().min(8);
    let id = (u64::from(m.frame_id) << 16) | u64::from(m.frag_idx);
    assert_eq!(&data[..n], &id.to_le_bytes()[..n]);
    if check_payload {
        assert_eq!(&data[n..], &part[n..]);
    }
}

/// Reads one byte of every cache line of `data`, so that all of it is in the
/// nearest cache (as after a kernel receive copy) when the caller goes on.
#[inline]
fn warm(data: &[u8]) {
    let mut acc = data.last().copied().unwrap_or(0);
    for b in data.iter().step_by(64) {
        acc ^= *b;
    }
    std::hint::black_box(acc);
}

/// Runs one case. `C` brackets every protocol call (the sum is `proto_ms`) and
/// `W` carries the datagrams in flight; of `o` only `check_payload` and
/// `rx_warm` are used. None of these changes what the sessions are fed or
/// when, so the counters are the same for all.
pub fn simulate<C: Clock, W: Wire>(c: &SimCase, seed: u64, o: &Opts) -> SimOutcome {
    let check_payload = o.check_payload;
    let rx_warm = o.rx_warm;
    let t_wall0 = Instant::now();
    // In `C` units; converted once at the end.
    let mut proto_units = 0u64;

    let (tx_crypto, rx_crypto) = if c.encrypted {
        let a = EphemeralKeypair::generate();
        let b = EphemeralKeypair::generate();
        (
            Some(a.derive_session(&b.public_bytes(), Some(b"lab-psk"), true)),
            Some(b.derive_session(&a.public_bytes(), Some(b"lab-psk"), false)),
        )
    } else {
        (None, None)
    };

    let base_cfg = SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        latency_us: c.latency_ms * 1_000,
        max_payload: MTU,
        max_bw_bps: 125_000_000,
        pacer_quantum_us: 350,
        ring_slots: 32_768,
        fec_mode: c.fec_mode,
        fec_window: 32,
        protect_critical_frames: true,
        ..SessionConfig::default()
    };
    let mut tx_cfg = base_cfg.clone();
    tx_cfg.crypto = tx_crypto;
    let mut rx_cfg = base_cfg;
    rx_cfg.local_conn_id = 2;
    rx_cfg.peer_conn_id = 1;
    rx_cfg.crypto = rx_crypto;

    let mut tx = Session::new(tx_cfg);
    let mut rx = Session::new(rx_cfg);
    tx.seed_rtt_us(c.rtt_ms * 1_000);
    rx.seed_rtt_us(c.rtt_ms * 1_000);

    let owd_us = (c.rtt_ms * 1_000) / 2;
    let frame_interval_us = 41_667u64;
    let frame_bytes = ((c.rate_mbps * 1_000_000.0 / 8.0) / 24.0).round() as usize;
    let total_frames = c.secs * 24;
    let end_us =
        total_frames * frame_interval_us + c.latency_ms * 1_000 + c.rtt_ms * 2_000 + 200_000;

    let mut wire = W::new();
    let mut order = 0u64;
    let mut fwd_loss = LossModel::new(seed ^ 0x1111, c.loss_pct, c.burst_len);
    let mut rev_loss = LossModel::new(seed ^ 0x2222, c.loss_pct, c.burst_len);

    let mut next_frame_id = 0u32;
    let mut next_frame_us = 0u64;
    let mut frame_payload: Vec<_> = (0..frame_bytes)
        .map(|i| ((i * 37 + i / 7) % 251) as u8)
        .collect();
    let mut last_seq = None;

    let mut frame_sent_ts = vec![0u64; total_frames as usize];
    let mut frame_sent_frags = vec![0u16; total_frames as usize];
    let mut frame_rx_got = vec![0u16; total_frames as usize];
    let mut frame_rx_done = vec![0u64; total_frames as usize];

    let in_outage = |t: u64| -> bool {
        if c.outage_ms == 0 || c.outage_every_ms == 0 || t < 2_000_000 {
            return false;
        }
        let phase = (t - 2_000_000) % (c.outage_every_ms * 1_000);
        phase < c.outage_ms * 1_000
    };

    let mut now_us = 0u64;
    while now_us <= end_us {
        while (next_frame_id as u64) < total_frames && next_frame_us <= now_us {
            let prio = if next_frame_id % 24 == 0 {
                Priority::Idr
            } else {
                Priority::Ref
            };
            stamp(&mut frame_payload, next_frame_id);
            let tp0 = C::now();
            let frags = tx
                .send_frame(now_us, next_frame_id, prio, &frame_payload)
                .expect("send ring room");
            proto_units += C::since(tp0);
            let fid = next_frame_id as usize;
            frame_sent_ts[fid] = now_us;
            frame_sent_frags[fid] = frags as u16;
            next_frame_id += 1;
            next_frame_us = (next_frame_id as u64) * frame_interval_us;
        }

        while wire.deliver_due(now_us, |to_rx, data| {
            if rx_warm {
                warm(data);
            }
            let tp0 = C::now();
            if to_rx {
                rx.on_datagram(now_us, data);
            } else {
                tx.on_datagram(now_us, data);
            }
            proto_units += C::since(tp0);
        }) {}

        let tp1 = C::now();
        tx.on_timer(now_us);
        rx.on_timer(now_us);
        proto_units += C::since(tp1);

        loop {
            let tp2 = C::now();
            let mut check_units = 0u64;
            let got = rx.recv_packet_with(now_us, |m, data| {
                let tc0 = C::now();
                let fidx = m.frame_id as usize;
                check_video(
                    m,
                    data,
                    &frame_payload,
                    frame_sent_ts[fidx],
                    frame_sent_frags[fidx],
                    check_payload,
                );
                assert!(last_seq.is_none_or(|last| m.seq > last));
                last_seq = Some(m.seq);
                check_units = C::since(tc0);
                m.frame_id
            });
            proto_units += C::since(tp2).saturating_sub(check_units);
            let Some(fid) = got else { break };
            let fidx = fid as usize;
            frame_rx_got[fidx] += 1;
            frame_rx_done[fidx] = now_us;
        }

        loop {
            let tx_buf = wire.tx_buf();
            let tp3 = C::now();
            let res = tx.poll_transmit(now_us, tx_buf);
            proto_units += C::since(tp3);
            let Some((_path, n)) = res else { break };
            if !in_outage(now_us) && !fwd_loss.drop() {
                order += 1;
                wire.commit(now_us + owd_us, order, true, n);
            }
        }

        loop {
            let tx_buf = wire.tx_buf();
            let tp4 = C::now();
            let res = rx.poll_transmit(now_us, tx_buf);
            proto_units += C::since(tp4);
            let Some((_path, n)) = res else { break };
            if !in_outage(now_us) && !rev_loss.drop() {
                order += 1;
                wire.commit(now_us + owd_us, order, false, n);
            }
        }

        let mut next = end_us + 1;
        if (next_frame_id as u64) < total_frames {
            next = next.min(next_frame_us);
        }
        if let Some(arrive_us) = wire.next_arrival_us() {
            next = next.min(arrive_us);
        }
        let tp5 = C::now();
        if let Some(t) = tx.next_timeout_us(now_us) {
            next = next.min(t);
        }
        if let Some(t) = rx.next_timeout_us(now_us) {
            next = next.min(t);
        }
        proto_units += C::since(tp5);
        if next <= now_us {
            now_us += 1;
        } else {
            now_us = next;
        }
    }

    let wall_ms = t_wall0.elapsed().as_secs_f64() * 1000.0;
    let scored = total_frames;
    let mut bad = 0u64;
    let mut lats_us: Vec<u64> = Vec::with_capacity(scored as usize);
    let serial_us = (frame_bytes as u64 * 1_000_000) / 125_000_000;
    let late_limit_us = owd_us + c.latency_ms * 1_000 + serial_us + 10_000;

    for fid in 0..scored as usize {
        let sent_at = frame_sent_ts[fid];
        let expected = frame_sent_frags[fid];
        if frame_rx_got[fid] == expected {
            let lat = frame_rx_done[fid].saturating_sub(sent_at);
            lats_us.push(lat);
            if lat > late_limit_us {
                bad += 1;
            }
        } else {
            bad += 1;
        }
    }
    lats_us.sort_unstable();
    let p50 = lats_us.get(lats_us.len() / 2).copied().unwrap_or(0) as f64 / 1000.0;
    let p99 = lats_us
        .get((lats_us.len() * 99) / 100)
        .copied()
        .unwrap_or(0) as f64
        / 1000.0;

    let st = tx.stats();
    let sr = rx.stats();
    let total_extra = st.pkts_rexmit + st.repairs_proactive_sent + st.repairs_coded_arq_sent;
    let ovh = 100.0 * total_extra as f64 / st.pkts_sent.max(1) as f64;
    SimOutcome {
        frames_total: scored,
        frames_bad: bad,
        pkts_rexmit: st.pkts_rexmit,
        repairs_pro: st.repairs_proactive_sent,
        repairs_arq: st.repairs_coded_arq_sent,
        pkts_fec_recovered: sr.pkts_fec_recovered,
        tail_naks: sr.tail_naks_triggered,
        overhead_pct: ovh,
        p50_ms: p50,
        p99_ms: p99,
        wall_ms,
        proto_ms: C::to_ns(proto_units) as f64 / 1_000_000.0,
    }
}

/// The 12 lab cases: Set C (seed `0xCAFE_BABE`) and Set A / B / D / AES (seed
/// `0x1234_5678`).
pub fn cases() -> ([SimCase; 6], [SimCase; 6]) {
    let set_c = [
        SimCase {
            label: "Set C: RTT 30, 1%, 1.5x (45ms) 80M@24fps",
            rtt_ms: 30,
            latency_ms: 45,
            loss_pct: 1.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C: RTT 30, 5%, 1.5x (45ms) 80M@24fps",
            rtt_ms: 30,
            latency_ms: 45,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C: RTT 30, 5%, 2.5x (75ms) 80M@24fps",
            rtt_ms: 30,
            latency_ms: 75,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C: RTT 250, 1%, 1.5x (375ms) 80M@24fps",
            rtt_ms: 250,
            latency_ms: 375,
            loss_pct: 1.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C: RTT 250, 5%, 1.5x (375ms) 80M@24fps",
            rtt_ms: 250,
            latency_ms: 375,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C: RTT 250, 5%, 2.5x (625ms) 80M@24fps",
            rtt_ms: 250,
            latency_ms: 625,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 15,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
    ];
    let set_ab = [
        SimCase {
            label: "Set A: RTT 1, 5%, 40ms 160M@24fps (tails)",
            rtt_ms: 1,
            latency_ms: 40,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 160.0,
            secs: 5,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set A: RTT 1, 20ms outage/2s, 40ms 25M@24fps",
            rtt_ms: 1,
            latency_ms: 40,
            loss_pct: 0.0,
            burst_len: 1.0,
            outage_ms: 20,
            outage_every_ms: 2000,
            rate_mbps: 25.0,
            secs: 8,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set D: RTT 100, 50ms outage/7s, 400ms 80M@24fps",
            rtt_ms: 100,
            latency_ms: 400,
            loss_pct: 0.0,
            burst_len: 1.0,
            outage_ms: 50,
            outage_every_ms: 7000,
            rate_mbps: 80.0,
            secs: 10,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set A: RTT 30, 2% GE burst-4, 120ms 160M@24fps",
            rtt_ms: 30,
            latency_ms: 120,
            loss_pct: 2.0,
            burst_len: 4.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 160.0,
            secs: 5,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set B: RTT 1, 0% clean, 40ms 320M@24fps",
            rtt_ms: 1,
            latency_ms: 40,
            loss_pct: 0.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 320.0,
            secs: 3,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
        },
        SimCase {
            label: "Set C AES-256-GCM: RTT 30, 5%, 45ms 80M@24fps",
            rtt_ms: 30,
            latency_ms: 45,
            loss_pct: 5.0,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps: 80.0,
            secs: 5,
            encrypted: true,
            fec_mode: FecMode::Adaptive,
        },
    ];

    (set_c, set_ab)
}

pub const SET_C_SEED: u64 = 0xCAFE_BABE;
pub const SET_AB_SEED: u64 = 0x1234_5678;

// ---------------------------------------------------------------------------
// Options and reporting
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockKind {
    Raw,
    Ticks,
    Instant,
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireKind {
    Fifo,
    Heap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opts {
    pub repeat: usize,
    pub clock: ClockKind,
    pub wire: WireKind,
    pub check_payload: bool,
    pub rx_warm: bool,
}

impl Default for Opts {
    /// The mode that is like for like with `netsim_lab.blood`: Blood's clock
    /// primitive and Blood's wire queue (see the module docs).
    fn default() -> Self {
        Self {
            repeat: 1,
            clock: ClockKind::Raw,
            wire: WireKind::Heap,
            check_payload: true,
            rx_warm: false,
        }
    }
}

impl Opts {
    /// Reads the `NETSIM_*` variables through `var`. An unknown value is an
    /// error: a silently ignored option would mean measuring the wrong thing.
    pub fn parse(var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let mut o = Self::default();
        if let Some(v) = var("NETSIM_REPEAT") {
            o.repeat = match v.trim().parse::<usize>() {
                Ok(n) if n >= 1 => n,
                _ => return Err(format!("NETSIM_REPEAT={v}: expected an integer >= 1")),
            };
        }
        if let Some(v) = var("NETSIM_CLOCK") {
            o.clock = match v.trim() {
                "raw" => ClockKind::Raw,
                "ticks" => ClockKind::Ticks,
                "instant" => ClockKind::Instant,
                "off" => ClockKind::Off,
                _ => return Err(format!("NETSIM_CLOCK={v}: expected raw|ticks|instant|off")),
            };
        }
        if let Some(v) = var("NETSIM_WIRE") {
            o.wire = match v.trim() {
                "fifo" => WireKind::Fifo,
                "heap" => WireKind::Heap,
                _ => return Err(format!("NETSIM_WIRE={v}: expected heap|fifo")),
            };
        }
        if let Some(v) = var("NETSIM_CHECK") {
            o.check_payload = match v.trim() {
                "1" => true,
                "0" => false,
                _ => return Err(format!("NETSIM_CHECK={v}: expected 1|0")),
            };
        }
        if let Some(v) = var("NETSIM_RX_WARM") {
            o.rx_warm = match v.trim() {
                "1" => true,
                "0" => false,
                _ => return Err(format!("NETSIM_RX_WARM={v}: expected 0|1")),
            };
        }
        Ok(o)
    }

    /// True when only `repeat` may differ from the default: the mode that is
    /// like for like with `netsim_lab.blood`.
    pub fn is_default_mode(&self) -> bool {
        Self { repeat: 1, ..*self } == Self::default()
    }

    /// The mode as `clock=.. wire=.. check=.. rx_warm=..`.
    fn describe(&self) -> String {
        let clock = match self.clock {
            ClockKind::Raw => "raw",
            ClockKind::Ticks => "ticks",
            ClockKind::Instant => "instant",
            ClockKind::Off => "off",
        };
        let wire = match self.wire {
            WireKind::Fifo => "fifo",
            WireKind::Heap => "heap",
        };
        let check = u8::from(self.check_payload);
        let rx_warm = u8::from(self.rx_warm);
        format!("clock={clock} wire={wire} check={check} rx_warm={rx_warm}")
    }
}

/// `simulate` with the clock and wire the options select.
pub fn run_case(c: &SimCase, seed: u64, o: &Opts) -> SimOutcome {
    match (o.clock, o.wire) {
        (ClockKind::Raw, WireKind::Fifo) => simulate::<RawClock, FifoWire>(c, seed, o),
        (ClockKind::Raw, WireKind::Heap) => simulate::<RawClock, HeapWire>(c, seed, o),
        (ClockKind::Ticks, WireKind::Fifo) => simulate::<TickClock, FifoWire>(c, seed, o),
        (ClockKind::Ticks, WireKind::Heap) => simulate::<TickClock, HeapWire>(c, seed, o),
        (ClockKind::Instant, WireKind::Fifo) => simulate::<InstantClock, FifoWire>(c, seed, o),
        (ClockKind::Instant, WireKind::Heap) => simulate::<InstantClock, HeapWire>(c, seed, o),
        (ClockKind::Off, WireKind::Fifo) => simulate::<NoClock, FifoWire>(c, seed, o),
        (ClockKind::Off, WireKind::Heap) => simulate::<NoClock, HeapWire>(c, seed, o),
    }
}

/// Totals of one pass over the 12 cases.
#[derive(Clone, Copy, Debug)]
pub struct PassTotals {
    pub wall_ms: f64,
    pub proto_ms: f64,
}

/// Runs the given Set C and Set A / B / D cases once, handing every output
/// line except the final `TOTAL 12-case` line to `emit` as soon as its case
/// finishes.
pub fn run_pass_on(
    set_c: &[SimCase],
    set_ab: &[SimCase],
    o: &Opts,
    emit: &mut dyn FnMut(String),
) -> PassTotals {
    let mut total_wall = 0.0;
    let mut total_proto = 0.0;
    let mut set_c_bad = 0u64;

    emit("=== wavey-rt-rust Set C (80 Mbit/s @ 24 fps, 15s = 360 frames) ===".to_string());
    for c in set_c {
        let o = run_case(c, SET_C_SEED, o);
        set_c_bad += o.frames_bad;
        total_wall += o.wall_ms;
        total_proto += o.proto_ms;
        emit(format!(
            "{} | bad={}/{} ovh={:.2}% (pro={} carq={} rxm={}) fec_rec={} p50={:.1} p99={:.1}ms | wall={:.2}ms proto={:.2}ms",
            c.label, o.frames_bad, o.frames_total, o.overhead_pct,
            o.repairs_pro, o.repairs_arq, o.pkts_rexmit, o.pkts_fec_recovered,
            o.p50_ms, o.p99_ms, o.wall_ms, o.proto_ms
        ));
    }
    emit(format!("TOTAL Set C bad frames (rust): {set_c_bad}"));
    emit(String::new());
    emit("=== wavey-rt-rust Set A / B / D / AES-256-GCM 4K Cases ===".to_string());
    for c in set_ab {
        let o = run_case(c, SET_AB_SEED, o);
        total_wall += o.wall_ms;
        total_proto += o.proto_ms;
        emit(format!(
            "{} | bad={}/{} ovh={:.2}% (pro={} carq={} rxm={}) tails={} p50={:.1} p99={:.1}ms | wall={:.2}ms proto={:.2}ms",
            c.label, o.frames_bad, o.frames_total, o.overhead_pct,
            o.repairs_pro, o.repairs_arq, o.pkts_rexmit, o.tail_naks,
            o.p50_ms, o.p99_ms, o.wall_ms, o.proto_ms
        ));
    }
    emit(String::new());
    PassTotals {
        wall_ms: total_wall,
        proto_ms: total_proto,
    }
}

/// The `TOTAL 12-case` line of a pass. In the default mode it is the line this
/// benchmark has always printed; in any other mode the mode is appended, so a
/// captured log cannot be mistaken for a like-for-like run.
fn total_line(t: PassTotals, o: &Opts) -> String {
    let mut line = format!(
        "TOTAL 12-case 4K netsim (rust): wall={:.2}ms proto={:.2}ms",
        t.wall_ms, t.proto_ms
    );
    if !o.is_default_mode() {
        line.push_str(" | ");
        line.push_str(&o.describe());
    }
    line
}

/// The deterministic part of an output line: everything before the timings.
pub fn counters_of(line: &str) -> &str {
    line.split(" | wall=").next().unwrap_or(line)
}

/// (min, median, max); the median of an even count is the mean of the middle two.
pub fn min_median_max(values: &[f64]) -> (f64, f64, f64) {
    assert!(!values.is_empty());
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let mid = v.len() / 2;
    let median = if v.len() % 2 == 1 {
        v[mid]
    } else {
        (v[mid - 1] + v[mid]) / 2.0
    };
    (v[0], median, v[v.len() - 1])
}

/// `NETSIM_REPEAT` mode: runs `o.repeat` passes and returns the lines to print:
/// the fastest pass (by total wall) in the usual format, then a
/// `TOTAL 12-case 4K netsim (rust) REPEAT xN` line. That line starts like the
/// pass total so that whatever drops or collects the `TOTAL 12-case` lines
/// treats both alike, and has no `wall=` / `proto=` field a parser of the pass
/// total could take for one.
pub fn run_repeated_on(set_c: &[SimCase], set_ab: &[SimCase], o: &Opts) -> Vec<String> {
    let mut best: Option<(PassTotals, Vec<String>)> = None;
    let mut walls = Vec::with_capacity(o.repeat);
    let mut protos = Vec::with_capacity(o.repeat);
    for pass in 0..o.repeat {
        let mut lines = Vec::new();
        let t = run_pass_on(set_c, set_ab, o, &mut |l| lines.push(l));
        walls.push(t.wall_ms);
        protos.push(t.proto_ms);
        if let Some((best_t, best_lines)) = &best {
            assert!(
                lines.len() == best_lines.len()
                    && lines
                        .iter()
                        .zip(best_lines)
                        .all(|(a, b)| counters_of(a) == counters_of(b)),
                "pass {pass} produced different counters: the simulation is not deterministic"
            );
            if t.wall_ms >= best_t.wall_ms {
                continue;
            }
        }
        best = Some((t, lines));
    }
    let (best_t, mut lines) = best.expect("repeat >= 1");
    lines.push(total_line(best_t, o));
    let (w_min, w_med, w_max) = min_median_max(&walls);
    let (p_min, p_med, p_max) = min_median_max(&protos);
    lines.push(format!(
        "TOTAL 12-case 4K netsim (rust) REPEAT x{}: wall min={w_min:.2}ms median={w_med:.2}ms max={w_max:.2}ms | proto min={p_min:.2}ms median={p_med:.2}ms max={p_max:.2}ms | {}",
        o.repeat,
        o.describe()
    ));
    lines
}

/// A whole run over the given cases: every line it prints goes to `emit`, one
/// call per line, and nothing is written anywhere else.
pub fn run_on(set_c: &[SimCase], set_ab: &[SimCase], o: &Opts, emit: &mut dyn FnMut(String)) {
    if o.repeat == 1 {
        // One pass, printed case by case.
        let t = run_pass_on(set_c, set_ab, o, emit);
        emit(total_line(t, o));
    } else {
        for l in run_repeated_on(set_c, set_ab, o) {
            emit(l);
        }
    }
}

fn main() {
    let o = match Opts::parse(|k| std::env::var(k).ok()) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("netsim_bench: {e}");
            std::process::exit(2);
        }
    };
    let (set_c, set_ab) = cases();
    run_on(&set_c, &set_ab, &o, &mut |l| println!("{l}"));
}

// Run by `cargo test` through `tests/netsim_harness.rs` (cargo builds examples
// but does not run the tests inside them).
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn short(mut c: SimCase, secs: u64) -> SimCase {
        c.secs = secs;
        c
    }

    /// `short` at a lower bit rate. These tests compare the harness's modes
    /// with each other, never with the lab's figures, and the work of a case
    /// is proportional to rate x seconds: an unoptimised build spends roughly
    /// 15 ms of CPU per simulated megabit.
    fn small(c: SimCase, secs: u64, rate_mbps: f64) -> SimCase {
        SimCase {
            rate_mbps,
            ..short(c, secs)
        }
    }

    /// Short versions, at the lab's 4K rates, of four cases that between them
    /// use random loss, burst loss, outages (which start at 2 s of simulated
    /// time), ARQ, FEC and AES.
    fn short_cases() -> Vec<(SimCase, u64)> {
        let (set_c, set_ab) = cases();
        vec![
            (short(set_c[1], 1), SET_C_SEED),
            (short(set_ab[1], 3), SET_AB_SEED),
            (short(set_ab[3], 1), SET_AB_SEED),
            (short(set_ab[5], 1), SET_AB_SEED),
        ]
    }

    /// The same four cases at a fraction of the rate (90 simulated megabits in
    /// all against 395), cheap enough for an unoptimised build.
    fn small_cases() -> Vec<(SimCase, u64)> {
        let (set_c, set_ab) = cases();
        vec![
            (small(set_c[1], 1, 20.0), SET_C_SEED),
            (small(set_ab[1], 3, 10.0), SET_AB_SEED),
            (small(set_ab[3], 1, 20.0), SET_AB_SEED),
            (small(set_ab[5], 1, 20.0), SET_AB_SEED),
        ]
    }

    /// One plain and one encrypted second at 5 Mbit/s with 5% loss, for the
    /// tests that are about what a run prints.
    fn tiny_sets() -> ([SimCase; 1], [SimCase; 1]) {
        let (set_c, set_ab) = cases();
        ([small(set_c[1], 1, 5.0)], [small(set_ab[5], 1, 5.0)])
    }

    fn recovery_traffic(o: &SimOutcome) -> u64 {
        o.pkts_rexmit + o.repairs_pro + o.repairs_arq
    }

    #[test]
    fn raw_clock_is_monotonic_and_measures_real_time() {
        let mut prev = raw_now_ns();
        for _ in 0..10_000 {
            let t = raw_now_ns();
            assert!(t >= prev);
            prev = t;
        }
        // Instant reads bracket the raw reads, so the raw span cannot be longer.
        let i0 = Instant::now();
        let r0 = RawClock::now();
        std::thread::sleep(Duration::from_millis(20));
        let raw_ns = RawClock::to_ns(RawClock::since(r0));
        let instant_ns = i0.elapsed().as_nanos() as u64;
        assert!(raw_ns >= 19_000_000, "raw clock ran slow: {raw_ns} ns");
        assert!(
            raw_ns <= instant_ns + 1_000_000,
            "raw {raw_ns} ns > Instant {instant_ns} ns"
        );
    }

    #[test]
    fn tick_clock_converts_ticks_to_nanoseconds() {
        let mut prev = TickClock::now();
        for _ in 0..10_000 {
            let t = TickClock::now();
            assert!(t >= prev);
            prev = t;
        }
        let i0 = Instant::now();
        let t0 = TickClock::now();
        std::thread::sleep(Duration::from_millis(20));
        let tick_ns = TickClock::to_ns(TickClock::since(t0));
        let instant_ns = i0.elapsed().as_nanos() as u64;
        assert!(tick_ns >= 19_000_000, "tick clock ran slow: {tick_ns} ns");
        assert!(
            tick_ns <= instant_ns + 1_000_000,
            "ticks {tick_ns} ns > Instant {instant_ns} ns"
        );
        assert_eq!(TickClock::to_ns(0), 0);
    }

    #[test]
    fn instant_and_no_clock() {
        let t0 = InstantClock::now();
        std::thread::sleep(Duration::from_millis(5));
        assert!(InstantClock::to_ns(InstantClock::since(t0)) >= 5_000_000);
        NoClock::now();
        assert_eq!(NoClock::since(()), 0);
    }

    /// Drives a wire with a random schedule that has the simulator's shape
    /// (time never goes back, constant delay, increasing order) and records
    /// every delivery as (time, direction, bytes).
    fn drive<W: Wire>(seed: u64) -> Vec<(u64, bool, Vec<u8>)> {
        let mut rng = Rng(seed);
        let mut wire = W::new();
        let mut out = Vec::new();
        let delay_us = 1 + rng.next() % 5_000;
        let mut now_us = 0u64;
        let mut order = 0u64;
        for step in 0..4_000u64 {
            // Several steps at the same instant exercise the order tie-break.
            if rng.next() % 4 != 0 {
                now_us += rng.next() % 700;
            }
            while wire.deliver_due(now_us, |to_rx, data| {
                // The receiver may decrypt in place: mutate the buffer.
                data[0] ^= 0xFF;
                out.push((now_us, to_rx, data.to_vec()));
            }) {}
            for _ in 0..rng.next() % 4 {
                let len = 1 + (rng.next() as usize) % MAX_DATAGRAM_LEN;
                let buf = wire.tx_buf();
                assert_eq!(buf.len(), MAX_DATAGRAM_LEN);
                for (i, b) in buf[..len].iter_mut().enumerate() {
                    *b = (order as usize + 1 + i * 7) as u8;
                }
                // Like a datagram the loss model drops: written, never queued.
                if rng.next() % 5 == 0 {
                    continue;
                }
                order += 1;
                wire.commit(now_us + delay_us, order, rng.next() % 3 != 0, len);
            }
            let next = wire.next_arrival_us();
            assert_eq!(next.is_none(), order as usize == out.len(), "step {step}");
            assert!(next.is_none_or(|t| t > now_us));
        }
        now_us += delay_us;
        while wire.deliver_due(now_us, |to_rx, data| {
            data[0] ^= 0xFF;
            out.push((now_us, to_rx, data.to_vec()));
        }) {}
        assert_eq!(out.len(), order as usize);
        assert!(wire.next_arrival_us().is_none());
        out
    }

    #[test]
    fn fifo_wire_matches_heap_wire() {
        for seed in 1..=20u64 {
            let heap = drive::<HeapWire>(seed);
            let fifo = drive::<FifoWire>(seed);
            assert!(heap.len() > 1_000);
            assert!(heap == fifo, "seed {seed}: delivery differs");
        }
    }

    #[test]
    fn fifo_wire_recycles_slots() {
        let mut wire = FifoWire::new();
        let mut order = 0u64;
        // Never more than 3 in flight plus the buffer being written, so the
        // arena never needs a 5th slot.
        for now_us in 0..10_000u64 {
            for _ in 0..3 {
                order += 1;
                let len = 1 + (order as usize % MAX_DATAGRAM_LEN);
                wire.tx_buf()[..len].fill(order as u8);
                // An uncommitted buffer is handed out again, not leaked.
                wire.tx_buf()[len - 1] = !(order as u8);
                wire.commit(now_us + 1, order, true, len);
            }
            let mut got = 0;
            while wire.deliver_due(now_us + 1, |to_rx, data| {
                got += 1;
                let sent = order - 3 + got;
                assert!(to_rx);
                assert_eq!(data.len(), 1 + (sent as usize % MAX_DATAGRAM_LEN));
                let (last, body) = data.split_last().unwrap();
                assert!(body.iter().all(|&b| b == sent as u8));
                assert_eq!(*last, !(sent as u8));
            }) {}
            assert_eq!(got, 3);
        }
        assert!(wire.slots() <= 4, "arena grew to {} slots", wire.slots());
        // A full-size datagram fits in a slot.
        wire.tx_buf().fill(0xA5);
        wire.commit(20_000, order + 1, false, MAX_DATAGRAM_LEN);
        assert!(wire.deliver_due(20_000, |to_rx, data| {
            assert!(!to_rx);
            assert_eq!(data.len(), MAX_DATAGRAM_LEN);
            assert!(data.iter().all(|&b| b == 0xA5));
        }));
        assert!(!wire.deliver_due(u64::MAX, |_, _| unreachable!()));
    }

    #[test]
    #[should_panic(expected = "increasing (arrive_us, order)")]
    fn fifo_wire_rejects_an_earlier_arrival() {
        let mut wire = FifoWire::new();
        wire.tx_buf()[0] = 1;
        wire.commit(100, 1, true, 1);
        wire.tx_buf()[0] = 2;
        wire.commit(99, 2, true, 1);
    }

    #[test]
    #[should_panic(expected = "increasing (arrive_us, order)")]
    fn fifo_wire_rejects_a_repeated_order() {
        let mut wire = FifoWire::new();
        wire.tx_buf()[0] = 1;
        wire.commit(100, 5, true, 1);
        wire.tx_buf()[0] = 2;
        wire.commit(100, 5, true, 1);
    }

    #[test]
    #[should_panic(expected = "commit without tx_buf")]
    fn fifo_wire_rejects_a_commit_without_a_buffer() {
        let mut wire = FifoWire::new();
        wire.commit(100, 1, true, 1);
    }

    /// The harness as it was at ce92d12: `Instant` pairs, `BinaryHeap`, full
    /// payload compare.
    fn old_harness(c: &SimCase, seed: u64) -> SimOutcome {
        let o = simulate::<InstantClock, HeapWire>(c, seed, &Opts::default());
        assert_eq!(o.frames_total, c.secs * 24);
        // The case really exercises loss recovery.
        assert!(recovery_traffic(&o) > 0, "{}: no recovery traffic", c.label);
        o
    }

    fn assert_same_counters(c: &SimCase, seed: u64, o: &Opts, reference: &SimOutcome) {
        let got = run_case(c, seed, o);
        assert_eq!(
            got.counters(),
            reference.counters(),
            "{}: {}",
            c.label,
            o.describe()
        );
        assert!(got.wall_ms > 0.0);
        assert_eq!(got.proto_ms == 0.0, o.clock == ClockKind::Off);
        assert!(got.proto_ms <= got.wall_ms);
    }

    /// Every clock on every wire (all eight `run_case` arms), and the payload
    /// compare and receive warm-up switched once each on each wire, against
    /// the old harness on one case.
    #[test]
    fn every_clock_wire_and_check_mode_gives_the_same_counters() {
        let (c, seed) = small_cases()[0];
        let reference = old_harness(&c, seed);
        let d = Opts::default();
        let mut modes = Vec::new();
        for wire in [WireKind::Heap, WireKind::Fifo] {
            for clock in [
                ClockKind::Raw,
                ClockKind::Ticks,
                ClockKind::Instant,
                ClockKind::Off,
            ] {
                modes.push(Opts { clock, wire, ..d });
            }
            modes.push(Opts {
                wire,
                check_payload: false,
                ..d
            });
            modes.push(Opts {
                wire,
                rx_warm: true,
                ..d
            });
        }
        assert_eq!(modes.len(), 12);
        for o in modes {
            assert_same_counters(&c, seed, &o, &reference);
        }
    }

    /// Both wires against the old harness for every kind of loss (random,
    /// outage, burst) and with AES.
    #[test]
    fn both_wires_give_the_same_counters_in_every_kind_of_case() {
        let d = Opts::default();
        for (c, seed) in small_cases() {
            let reference = old_harness(&c, seed);
            for wire in [WireKind::Heap, WireKind::Fifo] {
                assert_same_counters(&c, seed, &Opts { wire, ..d }, &reference);
            }
        }
    }

    /// The same at the lab's 4K rates, where far more datagrams are in flight
    /// at once. About 0.3 s optimised, but minutes of CPU without, so it only
    /// runs in an optimised build (`cargo test --release`).
    #[test]
    #[cfg_attr(debug_assertions, ignore = "slow without optimisation")]
    fn both_wires_give_the_same_counters_at_4k_rates() {
        let d = Opts::default();
        for (c, seed) in short_cases() {
            let reference = old_harness(&c, seed);
            for wire in [WireKind::Heap, WireKind::Fifo] {
                assert_same_counters(&c, seed, &Opts { wire, ..d }, &reference);
            }
        }
    }

    /// The plain run must be the mode `netsim_lab.blood` runs in: its clock
    /// primitive, and its wire (a heap, with an allocation and a copy per
    /// datagram), because the plain command is the one documented beside
    /// Blood's and its `TOTAL` line is the published cross-language figure.
    #[test]
    fn plain_run_is_the_mode_netsim_lab_blood_runs_in() {
        let plain = Opts::parse(|_| None).unwrap();
        assert_eq!(plain, Opts::default());
        assert_eq!(plain.repeat, 1);
        assert_eq!(plain.clock, ClockKind::Raw);
        assert_eq!(plain.wire, WireKind::Heap);
        assert!(plain.check_payload);
        assert!(!plain.rx_warm);
    }

    #[test]
    fn opts_parse_defaults_values_and_errors() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(Opts::parse(env(&[])).unwrap(), Opts::default());
        assert_eq!(
            Opts::default(),
            Opts {
                repeat: 1,
                clock: ClockKind::Raw,
                wire: WireKind::Heap,
                check_payload: true,
                rx_warm: false
            }
        );
        assert_eq!(
            Opts::default().describe(),
            "clock=raw wire=heap check=1 rx_warm=0"
        );
        let o = Opts::parse(env(&[
            ("NETSIM_REPEAT", "7"),
            ("NETSIM_CLOCK", "off"),
            ("NETSIM_WIRE", "heap"),
            ("NETSIM_CHECK", "0"),
            ("NETSIM_RX_WARM", "1"),
        ]))
        .unwrap();
        assert_eq!(
            o,
            Opts {
                repeat: 7,
                clock: ClockKind::Off,
                wire: WireKind::Heap,
                check_payload: false,
                rx_warm: true
            }
        );
        assert_eq!(o.describe(), "clock=off wire=heap check=0 rx_warm=1");
        for (v, k) in [
            ("raw", ClockKind::Raw),
            ("ticks", ClockKind::Ticks),
            ("instant", ClockKind::Instant),
        ] {
            let got = Opts::parse(|name| (name == "NETSIM_CLOCK").then(|| v.to_string())).unwrap();
            assert_eq!(got.clock, k);
        }
        for (v, k) in [("heap", WireKind::Heap), ("fifo", WireKind::Fifo)] {
            let got = Opts::parse(|name| (name == "NETSIM_WIRE").then(|| v.to_string())).unwrap();
            assert_eq!(got.wire, k);
            assert_eq!(
                got.describe(),
                format!("clock=raw wire={v} check=1 rx_warm=0")
            );
        }
        for bad in [
            &[("NETSIM_REPEAT", "0")],
            &[("NETSIM_REPEAT", "x")],
            &[("NETSIM_CLOCK", "rdtsc")],
            &[("NETSIM_WIRE", "ring")],
            &[("NETSIM_CHECK", "yes")],
            &[("NETSIM_RX_WARM", "hot")],
        ] {
            assert!(Opts::parse(env(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn warm_accepts_any_length() {
        // Empty, shorter than a line, exactly on and just past a line boundary.
        for len in [0usize, 1, 63, 64, 65, 128, 129, MAX_DATAGRAM_LEN] {
            warm(&vec![0x5Au8; len]);
        }
    }

    #[test]
    fn min_median_max_of_odd_and_even_counts() {
        assert_eq!(min_median_max(&[3.0]), (3.0, 3.0, 3.0));
        assert_eq!(min_median_max(&[5.0, 1.0, 9.0]), (1.0, 5.0, 9.0));
        assert_eq!(min_median_max(&[4.0, 1.0, 9.0, 2.0]), (1.0, 3.0, 9.0));
    }

    #[test]
    fn counters_of_strips_only_the_timings() {
        let line = "Set B: x | bad=0/72 ovh=0.00% (pro=0 carq=0 rxm=0) tails=0 p50=40.5 p99=40.5ms | wall=26.98ms proto=13.97ms";
        assert_eq!(
            counters_of(line),
            "Set B: x | bad=0/72 ovh=0.00% (pro=0 carq=0 rxm=0) tails=0 p50=40.5 p99=40.5ms"
        );
        assert_eq!(counters_of("no timings here"), "no timings here");
    }

    /// What `check_netsim.sh` compares with the baseline, as its `sed` leaves
    /// it: no `TOTAL 12-case` line, and nothing from ` | wall=` on.
    fn checked(lines: &[String]) -> Vec<&str> {
        lines
            .iter()
            .filter(|l| !l.starts_with("TOTAL 12-case"))
            .map(|l| counters_of(l))
            .collect()
    }

    fn run_lines(set_c: &[SimCase], set_ab: &[SimCase], o: &Opts) -> Vec<String> {
        let mut lines = Vec::new();
        run_on(set_c, set_ab, o, &mut |l| lines.push(l));
        lines
    }

    /// Exporting a `NETSIM_*` option must not make the bit-exact counter check
    /// report a mismatch: whatever the mode adds to the output is on a
    /// `TOTAL 12-case` line, which the check drops.
    #[test]
    fn no_option_changes_what_the_counter_check_compares() {
        let (set_c, set_ab) = tiny_sets();
        let plain = run_lines(&set_c, &set_ab, &Opts::default());
        // Header, case, Set C total, blank, header, case, blank, TOTAL.
        assert_eq!(plain.len(), 8);
        assert_eq!(checked(&plain).len(), 7);
        let d = Opts::default();
        for o in [
            Opts {
                wire: WireKind::Fifo,
                ..d
            },
            Opts {
                clock: ClockKind::Ticks,
                ..d
            },
            Opts {
                clock: ClockKind::Off,
                ..d
            },
            Opts {
                check_payload: false,
                ..d
            },
            Opts { rx_warm: true, ..d },
            Opts { repeat: 2, ..d },
            Opts {
                repeat: 2,
                wire: WireKind::Fifo,
                ..d
            },
        ] {
            let got = run_lines(&set_c, &set_ab, &o);
            assert_eq!(checked(&got), checked(&plain), "{o:?}");
        }
    }

    #[test]
    fn single_pass_and_repeat_print_the_same_lines() {
        let cases = small_cases();
        let set_c = [tiny_sets().0[0]];
        let set_ab = [cases[1].0, tiny_sets().1[0]];
        let one = Opts::default();
        let mut single = Vec::new();
        let totals = run_pass_on(&set_c, &set_ab, &one, &mut |l| single.push(l));
        // Header, one line per case, the Set C total and the two blank lines.
        assert_eq!(single.len(), 8);
        assert!(single[0].starts_with("=== wavey-rt-rust Set C"));
        assert!(single[1].starts_with(set_c[0].label) && single[1].contains(" fec_rec="));
        assert!(single[2].starts_with("TOTAL Set C bad frames (rust): "));
        assert!(single[3].is_empty() && single[7].is_empty());
        assert!(single[5].starts_with(set_ab[0].label) && single[5].contains(" tails="));
        for i in [1, 5, 6] {
            let timings = single[i].split(" | wall=").nth(1).expect("timings");
            assert!(timings.contains("ms proto=") && timings.ends_with("ms"));
        }
        assert!(totals.wall_ms > 0.0 && totals.proto_ms > 0.0);
        let fixed = PassTotals {
            wall_ms: 458.456,
            proto_ms: 263.4,
        };
        // The plain run's total is the line the scripts have always parsed.
        assert_eq!(
            total_line(fixed, &one),
            "TOTAL 12-case 4K netsim (rust): wall=458.46ms proto=263.40ms"
        );

        let three = Opts {
            repeat: 3,
            ..Opts::default()
        };
        let repeated = run_repeated_on(&set_c, &set_ab, &three);
        assert_eq!(repeated.len(), single.len() + 2);
        for (a, b) in single.iter().zip(&repeated) {
            assert_eq!(counters_of(a), counters_of(b));
        }
        // Default mode: the best pass's total has no suffix.
        assert!(repeated[8].starts_with("TOTAL 12-case 4K netsim (rust): wall="));
        assert!(repeated[8].ends_with("ms") && !repeated[8].contains("clock="));
        assert!(repeated[9].starts_with("TOTAL 12-case 4K netsim (rust) REPEAT x3: wall min="));
        assert!(repeated[9].contains(" | proto min=") && repeated[9].contains(" median="));
        assert!(repeated[9].ends_with("ms | clock=raw wire=heap check=1 rx_warm=0"));
        // A parser of the pass total (`wall=..ms proto=..ms`) finds nothing here.
        assert!(!repeated[9].contains("wall=") && !repeated[9].contains("proto="));
    }

    /// A run in any mode but the default names the mode on its `TOTAL 12-case`
    /// line, so a captured log shows what was measured.
    #[test]
    fn non_default_modes_are_named_on_the_total_line() {
        let t = PassTotals {
            wall_ms: 332.5,
            proto_ms: 254.1,
        };
        let d = Opts::default();
        assert!(d.is_default_mode());
        assert!(Opts { repeat: 9, ..d }.is_default_mode());
        assert_eq!(
            total_line(t, &Opts { repeat: 9, ..d }),
            "TOTAL 12-case 4K netsim (rust): wall=332.50ms proto=254.10ms"
        );
        for (o, mode) in [
            (
                Opts {
                    wire: WireKind::Fifo,
                    ..d
                },
                "clock=raw wire=fifo check=1 rx_warm=0",
            ),
            (
                Opts {
                    clock: ClockKind::Instant,
                    ..d
                },
                "clock=instant wire=heap check=1 rx_warm=0",
            ),
            (
                Opts {
                    check_payload: false,
                    ..d
                },
                "clock=raw wire=heap check=0 rx_warm=0",
            ),
            (
                Opts {
                    rx_warm: true,
                    repeat: 3,
                    ..d
                },
                "clock=raw wire=heap check=1 rx_warm=1",
            ),
        ] {
            assert!(!o.is_default_mode());
            assert_eq!(
                total_line(t, &o),
                format!("TOTAL 12-case 4K netsim (rust): wall=332.50ms proto=254.10ms | {mode}")
            );
        }
        // The same through a whole run, single pass and repeated.
        let (set_c, set_ab) = tiny_sets();
        let fifo = Opts {
            wire: WireKind::Fifo,
            ..d
        };
        let single = run_lines(&set_c, &set_ab, &fifo);
        assert!(single[7].starts_with("TOTAL 12-case 4K netsim (rust): wall="));
        assert!(single[7].ends_with("ms | clock=raw wire=fifo check=1 rx_warm=0"));
        let repeated = run_lines(&set_c, &set_ab, &Opts { repeat: 2, ..fifo });
        assert_eq!(repeated.len(), 9);
        assert!(repeated[7].ends_with("ms | clock=raw wire=fifo check=1 rx_warm=0"));
        assert!(repeated[8].starts_with("TOTAL 12-case 4K netsim (rust) REPEAT x2: wall min="));
        assert!(repeated[8].ends_with("ms | clock=raw wire=fifo check=1 rx_warm=0"));
    }
}
