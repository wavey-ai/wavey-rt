//! Exact rational integer pacer (no floating-point on the hot path).
//!
//! Incorporates the two critical pacing lessons from `srt-rs` and `av-rs`:
//! 1. **Bounded batching quantum** (`350 µs`, up to 64 packets for `sendmmsg(64)`)
//!    without ever resetting the timeline while `ideal > now_us` (avoiding
//!    frame-burst latency inflation at 160–320 Mbit/s).
//! 2. **Zero-quantum wake-up for urgent repairs** (`earliest_send_us`), so
//!    retransmissions and coded repairs never wait behind a 350 µs quantum.

/// Default pacing quantum (µs) for batching source packets into `sendmmsg(64)`.
pub const DEFAULT_QUANTUM_US: u64 = 350;
/// Maximum packets released in a single burst.
pub const MAX_BURST: u32 = 64;

#[derive(Clone, Copy, Debug)]
pub struct Pacer {
    /// Target pacing rate in bytes per second (0 = unpaced).
    rate_bps: u64,
    /// Pacing quantum in microseconds.
    quantum_us: u64,
    /// Ideal next departure time in nanoseconds (monotonic µs × 1000).
    ideal_ns: Option<u64>,
    last_us: u64,
    burst: u32,
}

impl Pacer {
    pub const fn new(rate_bps: u64, quantum_us: u64) -> Self {
        Self {
            rate_bps,
            quantum_us,
            ideal_ns: None,
            last_us: 0,
            burst: 0,
        }
    }

    #[inline]
    pub fn set_rate_bps(&mut self, rate_bps: u64) {
        self.rate_bps = rate_bps;
    }

    #[inline]
    pub fn rate_bps(&self) -> u64 {
        self.rate_bps
    }

    /// Maximum lead ahead of `ideal_ns` allowed for batching (`quantum_us`
    /// clamped by `MAX_BURST` packets of ~1360 bytes).
    #[inline]
    fn max_lead_ns(&self) -> u64 {
        if self.rate_bps == 0 || self.quantum_us == 0 {
            return 0;
        }
        let max_burst_ns =
            (MAX_BURST as u128 * 1360 * 1_000_000_000 / self.rate_bps as u128) as u64;
        (self.quantum_us * 1_000).min(max_burst_ns)
    }

    /// `true` if a packet may leave at `now_us`.
    #[inline]
    pub fn can_send(&self, now_us: u64) -> bool {
        if self.rate_bps == 0 {
            return true;
        }
        if self.last_us == now_us && self.burst >= MAX_BURST {
            return false;
        }
        let Some(ideal) = self.ideal_ns else {
            return true;
        };
        let now_ns = now_us.saturating_mul(1_000);
        let earliest = ideal.saturating_sub(self.max_lead_ns());
        now_ns >= earliest
    }

    /// Records a packet of `wire_bytes` leaving at `now_us`.
    #[inline]
    pub fn on_sent(&mut self, now_us: u64, wire_bytes: usize) {
        if self.rate_bps == 0 {
            return;
        }
        let now_ns = now_us.saturating_mul(1_000);
        let step_ns = ((wire_bytes as u128) * 1_000_000_000 / self.rate_bps as u128) as u64;
        if now_us != self.last_us {
            self.burst = 0;
            self.last_us = now_us;
        }
        self.burst += 1;
        // Preserve a bounded amount of credit when a timer wakes late.
        // A zero quantum never borrows from the previous burst.
        let lead = self.max_lead_ns();
        let base = match self.ideal_ns {
            Some(ideal) if lead != 0 => ideal.max(now_ns.saturating_sub(lead)),
            Some(ideal) => ideal.max(now_ns),
            None => now_ns,
        };
        self.ideal_ns = Some(base.saturating_add(step_ns.max(1)));
    }

    /// Called when the send queue runs dry: keeps `ideal_ns` if it is still in
    /// the future (the `31a8797` fix!) so chunked frame queueing never bursts
    /// unpaced.
    #[inline]
    pub fn on_idle(&mut self, now_us: u64) {
        if let Some(ideal) = self.ideal_ns {
            if ideal <= now_us.saturating_mul(1_000) {
                self.ideal_ns = None;
            }
        }
    }

    /// Next wake time (µs) for normal source traffic (waits until `ideal` so
    /// the next wake sends a full quantum batch).
    #[inline]
    pub fn next_send_us(&self, now_us: u64) -> u64 {
        if self.rate_bps == 0 {
            return now_us;
        }
        let now_us =
            now_us.saturating_add(u64::from(self.last_us == now_us && self.burst >= MAX_BURST));
        match self.ideal_ns {
            None => now_us,
            Some(ideal) => ideal.div_ceil(1_000).max(now_us),
        }
    }

    /// Earliest wake time (µs) for urgent repairs / coded ARQ (never waits
    /// for a full pacing quantum).
    #[inline]
    pub fn earliest_send_us(&self, now_us: u64) -> u64 {
        if self.rate_bps == 0 {
            return now_us;
        }
        let now_us =
            now_us.saturating_add(u64::from(self.last_us == now_us && self.burst >= MAX_BURST));
        match self.ideal_ns {
            None => now_us,
            Some(ideal) => ideal
                .saturating_sub(self.max_lead_ns())
                .div_ceil(1_000)
                .max(now_us),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_idle_preserves_future_timeline() {
        // 1 Gbit/s = 125_000_000 B/s.
        let mut p = Pacer::new(125_000_000, 350);
        // Send 32 packets at t=0 -> ideal moves ~350 µs ahead.
        for _ in 0..32 {
            assert!(p.can_send(0));
            p.on_sent(0, 1360);
        }
        // Queue runs dry at t=0: ideal must NOT be reset!
        p.on_idle(0);
        assert!(p.next_send_us(0) > 300);
    }

    #[test]
    fn late_wake_never_releases_more_than_one_batch() {
        let mut p = Pacer::new(500_000_000, 100);
        p.on_sent(0, 1000);
        for _ in 0..MAX_BURST {
            assert!(p.can_send(10_000));
            p.on_sent(10_000, 200);
        }
        assert!(!p.can_send(10_000));
        assert!(p.next_send_us(10_000) > 10_000);
        assert!(p.earliest_send_us(10_000) > 10_000);
    }
}
