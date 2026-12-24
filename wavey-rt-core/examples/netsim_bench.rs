//! Timed 12-case 4K netsim benchmark for Rust `wavey-rt-core` (mirroring
//! `wavey-rt-core/tests/netsim.rs` and `wavey-rt-blood/netsim_lab.blood`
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
//!   with the lowest total wall, then one `REPEAT` line with min / median / max
//!   of the per-pass totals. The counters must be identical in every pass.
//! - `NETSIM_CLOCK=raw|ticks|instant|off`: per-call timer. `raw` (default) is
//!   Blood's primitive; `ticks` is the cheapest raw counter (`mach_absolute_time`
//!   on macOS, same as `raw` elsewhere); `instant` is the `std::time::Instant`
//!   pair this harness used before; `off` takes no per-call reads at all, so
//!   `wall` is free of timer overhead and `proto` prints as 0.
//!
//! The simulator itself (one `Vec` per datagram in a `BinaryHeap`, a full
//! payload compare per delivered packet) is the same as `netsim_lab.blood`'s,
//! so with the default clock both figures are like for like with Blood's.

use std::collections::BinaryHeap;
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
fn check_video(m: DeliveredPacket, data: &[u8], frame: &[u8], sent_ts: u64, sent_count: u16) {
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
    assert_eq!(&data[n..], &part[n..]);
}

/// Runs one case. `C` brackets every protocol call (the sum is `proto_ms`); it
/// does not change what the sessions are fed or when, so the counters are the
/// same for every clock.
pub fn simulate<C: Clock>(c: &SimCase, seed: u64) -> SimOutcome {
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

    let mut wire: BinaryHeap<InFlight> = BinaryHeap::with_capacity(1024);
    let mut order = 0u64;
    let mut fwd_loss = LossModel::new(seed ^ 0x1111, c.loss_pct, c.burst_len);
    let mut rev_loss = LossModel::new(seed ^ 0x2222, c.loss_pct, c.burst_len);

    let mut next_frame_id = 0u32;
    let mut next_frame_us = 0u64;
    let mut frame_payload: Vec<_> = (0..frame_bytes)
        .map(|i| ((i * 37 + i / 7) % 251) as u8)
        .collect();
    let mut last_seq = None;
    let mut tx_buf = vec![0u8; MAX_DATAGRAM_LEN];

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

        while wire.peek().is_some_and(|p| p.arrive_us <= now_us) {
            let mut pkt = wire.pop().unwrap();
            let tp0 = C::now();
            if pkt.to_rx {
                rx.on_datagram(now_us, &mut pkt.data);
            } else {
                tx.on_datagram(now_us, &mut pkt.data);
            }
            proto_units += C::since(tp0);
        }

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
            let tp3 = C::now();
            let res = tx.poll_transmit(now_us, &mut tx_buf);
            proto_units += C::since(tp3);
            let Some((_path, n)) = res else { break };
            if !in_outage(now_us) && !fwd_loss.drop() {
                order += 1;
                wire.push(InFlight {
                    arrive_us: now_us + owd_us,
                    order,
                    to_rx: true,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }

        loop {
            let tp4 = C::now();
            let res = rx.poll_transmit(now_us, &mut tx_buf);
            proto_units += C::since(tp4);
            let Some((_path, n)) = res else { break };
            if !in_outage(now_us) && !rev_loss.drop() {
                order += 1;
                wire.push(InFlight {
                    arrive_us: now_us + owd_us,
                    order,
                    to_rx: false,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }

        let mut next = end_us + 1;
        if (next_frame_id as u64) < total_frames {
            next = next.min(next_frame_us);
        }
        if let Some(p) = wire.peek() {
            next = next.min(p.arrive_us);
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
pub struct Opts {
    pub repeat: usize,
    pub clock: ClockKind,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            repeat: 1,
            clock: ClockKind::Raw,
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
        Ok(o)
    }

    fn describe(&self) -> String {
        let clock = match self.clock {
            ClockKind::Raw => "raw",
            ClockKind::Ticks => "ticks",
            ClockKind::Instant => "instant",
            ClockKind::Off => "off",
        };
        format!("clock={clock}")
    }
}

/// `simulate` with the clock the options select.
pub fn run_case(c: &SimCase, seed: u64, o: &Opts) -> SimOutcome {
    match o.clock {
        ClockKind::Raw => simulate::<RawClock>(c, seed),
        ClockKind::Ticks => simulate::<TickClock>(c, seed),
        ClockKind::Instant => simulate::<InstantClock>(c, seed),
        ClockKind::Off => simulate::<NoClock>(c, seed),
    }
}

/// Totals of one pass over the 12 cases.
#[derive(Clone, Copy, Debug)]
pub struct PassTotals {
    pub wall_ms: f64,
    pub proto_ms: f64,
}

/// Runs the 12 cases once, handing every output line except the final
/// `TOTAL 12-case` line to `emit` as soon as its case finishes.
pub fn run_pass(o: &Opts, emit: &mut dyn FnMut(String)) -> PassTotals {
    let (set_c, set_ab) = cases();
    run_pass_on(&set_c, &set_ab, o, emit)
}

/// `run_pass` over the given Set C and Set A / B / D cases.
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

fn total_line(t: PassTotals) -> String {
    format!(
        "TOTAL 12-case 4K netsim (rust): wall={:.2}ms proto={:.2}ms",
        t.wall_ms, t.proto_ms
    )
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
/// the fastest pass (by total wall) in the usual format, then a `REPEAT` line.
pub fn run_repeated(o: &Opts) -> Vec<String> {
    let (set_c, set_ab) = cases();
    run_repeated_on(&set_c, &set_ab, o)
}

/// `run_repeated` over the given Set C and Set A / B / D cases.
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
    lines.push(total_line(best_t));
    let (w_min, w_med, w_max) = min_median_max(&walls);
    let (p_min, p_med, p_max) = min_median_max(&protos);
    lines.push(format!(
        "REPEAT x{} ({}): wall min={w_min:.2}ms median={w_med:.2}ms max={w_max:.2}ms | proto min={p_min:.2}ms median={p_med:.2}ms max={p_max:.2}ms",
        o.repeat,
        o.describe()
    ));
    lines
}

fn main() {
    let o = match Opts::parse(|k| std::env::var(k).ok()) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("netsim_bench: {e}");
            std::process::exit(2);
        }
    };
    if o.repeat == 1 {
        // One pass, printed case by case: the default output, unchanged.
        if o != Opts::default() {
            eprintln!("netsim_bench: {}", o.describe());
        }
        let t = run_pass(&o, &mut |l| println!("{l}"));
        println!("{}", total_line(t));
    } else {
        for l in run_repeated(&o) {
            println!("{l}");
        }
    }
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

    /// Short versions of four cases that between them use random loss, burst
    /// loss, outages (which start at 2 s of simulated time), ARQ, FEC and AES.
    fn short_cases() -> Vec<(SimCase, u64)> {
        let (set_c, set_ab) = cases();
        vec![
            (short(set_c[1], 1), SET_C_SEED),
            (short(set_ab[1], 3), SET_AB_SEED),
            (short(set_ab[3], 1), SET_AB_SEED),
            (short(set_ab[5], 1), SET_AB_SEED),
        ]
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

    #[test]
    fn every_clock_gives_the_same_counters() {
        for (c, seed) in short_cases() {
            // The harness as it was: Instant pairs.
            let reference = simulate::<InstantClock>(&c, seed);
            assert_eq!(reference.frames_total, c.secs * 24);
            let extra = reference.pkts_rexmit + reference.repairs_pro + reference.repairs_arq;
            // Each short case really exercises loss recovery.
            assert!(extra > 0, "{}: no recovery traffic", c.label);
            for clock in [
                ClockKind::Raw,
                ClockKind::Ticks,
                ClockKind::Instant,
                ClockKind::Off,
            ] {
                let o = Opts { repeat: 1, clock };
                let got = run_case(&c, seed, &o);
                assert_eq!(
                    got.counters(),
                    reference.counters(),
                    "{}: {}",
                    c.label,
                    o.describe()
                );
                assert!(got.wall_ms > 0.0);
                assert_eq!(got.proto_ms == 0.0, clock == ClockKind::Off);
                assert!(got.proto_ms <= got.wall_ms);
            }
        }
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
                clock: ClockKind::Raw
            }
        );
        assert_eq!(Opts::default().describe(), "clock=raw");
        let o = Opts::parse(env(&[("NETSIM_REPEAT", "7"), ("NETSIM_CLOCK", "off")])).unwrap();
        assert_eq!(
            o,
            Opts {
                repeat: 7,
                clock: ClockKind::Off
            }
        );
        assert_eq!(o.describe(), "clock=off");
        for (v, k) in [
            ("raw", ClockKind::Raw),
            ("ticks", ClockKind::Ticks),
            ("instant", ClockKind::Instant),
        ] {
            let got = Opts::parse(|name| (name == "NETSIM_CLOCK").then(|| v.to_string())).unwrap();
            assert_eq!(got.clock, k);
        }
        for bad in [
            &[("NETSIM_REPEAT", "0")],
            &[("NETSIM_REPEAT", "x")],
            &[("NETSIM_CLOCK", "rdtsc")],
        ] {
            assert!(Opts::parse(env(bad)).is_err(), "{bad:?}");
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

    #[test]
    fn single_pass_and_repeat_print_the_same_lines() {
        let cases = short_cases();
        let set_c = [cases[0].0];
        let set_ab = [cases[1].0, cases[3].0];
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
        assert!(
            total_line(totals).starts_with("TOTAL 12-case 4K netsim (rust): wall=")
                && total_line(totals).contains("ms proto=")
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
        assert!(repeated[8].starts_with("TOTAL 12-case 4K netsim (rust): wall="));
        assert!(repeated[9]
            .starts_with("REPEAT x3 (clock=raw): wall min="));
        assert!(repeated[9].contains(" | proto min=") && repeated[9].contains(" median="));
    }
}
