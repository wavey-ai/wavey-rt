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
    /// `max_lead_ns()` for the current rate and quantum. It only changes in
    /// `set_rate_bps`, so the division is done there, not per packet.
    lead_ns: u64,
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
            lead_ns: Self::lead_ns_for(rate_bps, quantum_us),
            ideal_ns: None,
            last_us: 0,
            burst: 0,
        }
    }

    #[inline]
    pub fn set_rate_bps(&mut self, rate_bps: u64) {
        self.rate_bps = rate_bps;
        self.lead_ns = Self::lead_ns_for(rate_bps, self.quantum_us);
    }

    #[inline]
    pub fn rate_bps(&self) -> u64 {
        self.rate_bps
    }

    /// Maximum lead ahead of `ideal_ns` allowed for batching (`quantum_us`
    /// clamped by `MAX_BURST` packets of ~1360 bytes).
    #[inline]
    fn max_lead_ns(&self) -> u64 {
        self.lead_ns
    }

    /// The lead for a rate and quantum: `quantum_us` in nanoseconds, capped at
    /// the time `MAX_BURST` packets of 1360 bytes take at `rate_bps`.
    const fn lead_ns_for(rate_bps: u64, quantum_us: u64) -> u64 {
        if rate_bps == 0 || quantum_us == 0 {
            return 0;
        }
        // 64 x 1360 x 1e9 = 8.704e13 fits in 64 bits.
        let max_burst_ns = MAX_BURST as u64 * 1360 * 1_000_000_000 / rate_bps;
        let quantum_ns = quantum_us.wrapping_mul(1_000);
        if quantum_ns < max_burst_ns {
            quantum_ns
        } else {
            max_burst_ns
        }
    }

    /// Nanoseconds `wire_bytes` take at `rate_bps` (non-zero), rounded down.
    /// A datagram's size times 1e9 fits in 64 bits, so the usual case is one
    /// 64-bit division; the 128-bit form is kept for sizes that would not fit.
    #[inline]
    fn step_ns(rate_bps: u64, wire_bytes: usize) -> u64 {
        if wire_bytes <= u32::MAX as usize {
            wire_bytes as u64 * 1_000_000_000 / rate_bps
        } else {
            ((wire_bytes as u128) * 1_000_000_000 / rate_bps as u128) as u64
        }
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
        let step_ns = Self::step_ns(self.rate_bps, wire_bytes);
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

    /// No timeline runs: the next packet begins one, as the first ever did.
    #[inline]
    pub fn is_idle(&self) -> bool {
        self.ideal_ns.is_none()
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

    /// Next wake time (µs) for normal source traffic of which at most
    /// `wire_bytes` are left: as [`next_send_us`](Self::next_send_us), but no
    /// later than the moment all of it may leave in one batch.
    ///
    /// The wait for `ideal` is worth its delay because the next batch is then
    /// a full one. The last batch of a frame does not get fuller by waiting:
    /// it would leave up to a whole quantum after the pacer allowed it, and
    /// the frame is complete only with it. The number of wakes is the same.
    #[inline]
    pub fn next_send_all_us(&self, now_us: u64, wire_bytes: usize) -> u64 {
        let at = self.next_send_us(now_us);
        let Some(ideal) = self.ideal_ns else {
            return at;
        };
        if at <= now_us || self.rate_bps == 0 {
            return at;
        }
        let spare = self
            .max_lead_ns()
            .saturating_sub(Self::step_ns(self.rate_bps, wire_bytes));
        ideal
            .saturating_sub(spare)
            .div_ceil(1_000)
            .max(self.earliest_send_us(now_us))
            .min(at)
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

    /// Sends `n` packets of `len` bytes, woken by `wake` and `late` µs after
    /// it every time: when the last one left, and the number of wakes.
    fn frame(
        n: usize,
        len: usize,
        late: u64,
        wake: impl Fn(&Pacer, u64, usize) -> u64,
    ) -> (u64, u32) {
        let mut p = Pacer::new(125_000_000, 350);
        let (mut now, mut left, mut wakes) = (1_000, n, 1);
        loop {
            while left > 0 && p.can_send(now) {
                p.on_sent(now, len);
                left -= 1;
            }
            if left == 0 {
                return (now, wakes);
            }
            let at = wake(&p, now, left * len);
            assert!(at > now);
            now = at + late;
            wakes += 1;
        }
    }

    #[test]
    fn the_last_batch_of_a_frame_leaves_when_all_of_it_may() {
        let mut saved = 0;
        for late in [0, 20, 70, 200] {
            for n in 1..1_300 {
                let before = frame(n, 1_360, late, |p, now, _| p.next_send_us(now));
                let after = frame(n, 1_360, late, |p, now, left| p.next_send_all_us(now, left));
                let what = format!("{n} packets, {late} us late: {after:?} {before:?}");
                assert!(after.0 <= before.0 && after.1 <= before.1, "{what}");
                saved += before.0 - after.0;
            }
        }
        // Half a quantum of 350 us on average.
        let mean = saved / (4 * 1_299);
        assert!((120..230).contains(&mean), "{mean}");
    }

    /// The pacer as it was before the lead was cached and the step narrowed
    /// to 64 bits: every value recomputed per call with the original
    /// expressions.
    #[derive(Clone, Copy)]
    struct Reference {
        rate_bps: u64,
        quantum_us: u64,
        ideal_ns: Option<u64>,
        last_us: u64,
        burst: u32,
    }

    impl Reference {
        fn max_lead_ns(&self) -> u64 {
            if self.rate_bps == 0 || self.quantum_us == 0 {
                return 0;
            }
            let max_burst_ns =
                (MAX_BURST as u128 * 1360 * 1_000_000_000 / self.rate_bps as u128) as u64;
            (self.quantum_us * 1_000).min(max_burst_ns)
        }
        fn can_send(&self, now_us: u64) -> bool {
            if self.rate_bps == 0 {
                return true;
            }
            if self.last_us == now_us && self.burst >= MAX_BURST {
                return false;
            }
            let Some(ideal) = self.ideal_ns else {
                return true;
            };
            now_us.saturating_mul(1_000) >= ideal.saturating_sub(self.max_lead_ns())
        }
        fn on_sent(&mut self, now_us: u64, wire_bytes: usize) {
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
            let lead = self.max_lead_ns();
            let base = match self.ideal_ns {
                Some(ideal) if lead != 0 => ideal.max(now_ns.saturating_sub(lead)),
                Some(ideal) => ideal.max(now_ns),
                None => now_ns,
            };
            self.ideal_ns = Some(base.saturating_add(step_ns.max(1)));
        }
        fn earliest_send_us(&self, now_us: u64) -> u64 {
            if self.rate_bps == 0 {
                return now_us;
            }
            let now_us = now_us
                .saturating_add(u64::from(self.last_us == now_us && self.burst >= MAX_BURST));
            match self.ideal_ns {
                None => now_us,
                Some(ideal) => ideal
                    .saturating_sub(self.max_lead_ns())
                    .div_ceil(1_000)
                    .max(now_us),
            }
        }
    }

    fn splitmix(x: &mut u64) -> u64 {
        *x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    #[test]
    fn cached_lead_and_narrow_step_match_the_original_arithmetic() {
        let mut r = 0x5eed_u64;
        // Rates from 1 byte/s to far beyond any link, quanta from 0 to 1 s,
        // rate changes mid-stream, sizes from 0 to jumbo.
        let rates = [
            0u64,
            1,
            7,
            999,
            500_000,
            125_000_000,
            500_000_000,
            87_040_000_000_000,
            87_040_000_000_001,
            u64::MAX / 3,
            u64::MAX,
        ];
        for round in 0..400 {
            let quantum = match round % 5 {
                0 => 0,
                1 => 350,
                2 => 2_000,
                3 => splitmix(&mut r) % 1_000_000,
                _ => splitmix(&mut r) % 64,
            };
            let pick = |r: &mut u64| {
                if splitmix(r).is_multiple_of(3) {
                    splitmix(r) >> (splitmix(r) % 64)
                } else {
                    rates[(splitmix(r) % rates.len() as u64) as usize]
                }
            };
            let rate = pick(&mut r);
            let mut p = Pacer::new(rate, quantum);
            let mut q = Reference {
                rate_bps: rate,
                quantum_us: quantum,
                ideal_ns: None,
                last_us: 0,
                burst: 0,
            };
            let mut now = splitmix(&mut r) % 1_000_000;
            for step in 0..2_000 {
                assert_eq!(p.max_lead_ns(), q.max_lead_ns());
                assert_eq!(p.can_send(now), q.can_send(now));
                assert_eq!(p.earliest_send_us(now), q.earliest_send_us(now));
                if p.can_send(now) {
                    let bytes = match splitmix(&mut r) % 8 {
                        0 => 0,
                        1 => 1,
                        2 => 65_535,
                        3 => (splitmix(&mut r) % 9_000) as usize,
                        _ => 1_360,
                    };
                    p.on_sent(now, bytes);
                    q.on_sent(now, bytes);
                } else {
                    now = p.next_send_us(now).min(now + 50_000);
                }
                assert_eq!(p.ideal_ns, q.ideal_ns);
                assert_eq!((p.last_us, p.burst), (q.last_us, q.burst));
                if step % 97 == 96 {
                    let rate = pick(&mut r);
                    p.set_rate_bps(rate);
                    q.rate_bps = rate;
                    assert_eq!(p.rate_bps(), rate);
                }
                now += splitmix(&mut r) % 300;
            }
        }
    }

    #[test]
    fn step_matches_the_128_bit_form_at_the_edges() {
        let wide = |rate: u64, bytes: usize| ((bytes as u128) * 1_000_000_000 / rate as u128) as u64;
        let mut r = 7u64;
        #[cfg_attr(not(target_pointer_width = "64"), allow(unused_mut))]
        let mut sizes = vec![0usize, 1, 1_360, 65_535, u32::MAX as usize - 1, u32::MAX as usize];
        #[cfg(target_pointer_width = "64")]
        sizes.extend([u32::MAX as usize + 1, 1 << 40, usize::MAX / 1_000_000_007]);
        for &bytes in &sizes {
            for _ in 0..2_000 {
                let rate = (splitmix(&mut r) >> (splitmix(&mut r) % 64)).max(1);
                assert_eq!(Pacer::step_ns(rate, bytes), wide(rate, bytes), "{bytes} B at {rate}");
            }
        }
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
