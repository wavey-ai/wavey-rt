//! Asymmetric RTT estimation and 1-second min-delay crystal clock-drift
//! tracking (combining `rist-rs`'s `RtpClock` drift design and asymmetric
//! `for_renack` / `for_spacing` readouts).

/// Default initial RTT guess before the handshake/first sample (40 ms).
pub const INITIAL_RTT_US: u32 = 40_000;

/// Asymmetric RTT estimator.
///
/// Receiver re-NAK timers use [`srtt_for_renack`](Self::srtt_for_renack)
/// (`max(srtt, last_sample)`) while sender holdoff uses
/// [`srtt_for_holdoff`](Self::srtt_for_holdoff) (`min(srtt, last_sample)`),
/// preventing transient RTT spikes from deadlocking recovery.
#[derive(Clone, Copy, Debug)]
pub struct RttEstimator {
    srtt: u32,
    rttvar: u32,
    min_rtt: u32,
    last_sample: u32,
    measured: bool,
}

impl Default for RttEstimator {
    fn default() -> Self {
        Self::new()
    }
}

impl RttEstimator {
    pub const fn new() -> Self {
        Self {
            srtt: INITIAL_RTT_US,
            rttvar: INITIAL_RTT_US / 4,
            min_rtt: u32::MAX,
            last_sample: INITIAL_RTT_US,
            measured: false,
        }
    }

    /// Seeds RTT from the 1-RTT handshake so tight-latency timers and FEC
    /// decisions are accurate from packet 1.
    pub fn seed(&mut self, sample_us: u64) {
        let s = sample_us.clamp(50, 10_000_000) as u32;
        self.srtt = s;
        self.rttvar = (s / 16).clamp(200, 5_000);
        self.min_rtt = s;
        self.last_sample = s;
        self.measured = true;
    }

    pub fn update(&mut self, sample_us: u64) {
        let s = sample_us.clamp(50, 10_000_000) as u32;
        self.last_sample = s;
        if !self.measured {
            self.srtt = s;
            self.rttvar = (s / 4).max(200);
            self.min_rtt = s;
            self.measured = true;
        } else {
            let err = self.srtt.abs_diff(s);
            self.rttvar = ((self.rttvar as u64 * 3 + err as u64) / 4) as u32;
            // Fast downward convergence if an initial handshake sample was
            // inflated by startup scheduling jitter, smooth 7/8 otherwise.
            self.srtt = if s < self.srtt / 2 {
                ((self.srtt as u64 + s as u64) / 2) as u32
            } else {
                ((self.srtt as u64 * 7 + s as u64) / 8) as u32
            };
            self.min_rtt = self.min_rtt.min(s);
        }
    }

    /// Syncs smoothed RTT and RTT variance reported by the peer's `PathProbe`.
    pub fn sync_from_peer(&mut self, srtt_us: u64, rttvar_us: u64) {
        let was_measured = self.measured;
        self.update(srtt_us);
        if rttvar_us > 0 {
            let v = rttvar_us.min(5_000_000);
            self.rttvar = if was_measured {
                ((self.rttvar as u64 * 3 + v) / 4) as u32
            } else {
                v as u32
            };
        }
    }

    #[inline]
    pub fn is_measured(&self) -> bool {
        self.measured
    }

    #[inline]
    pub fn srtt_us(&self) -> u32 {
        self.srtt
    }

    #[inline]
    pub fn rttvar_us(&self) -> u32 {
        self.rttvar
    }

    #[inline]
    pub fn min_rtt_us(&self) -> u32 {
        if self.measured {
            self.min_rtt
        } else {
            self.srtt
        }
    }

    /// The newest sample, before smoothing.
    #[inline]
    pub fn last_sample_us(&self) -> u32 {
        self.last_sample
    }

    #[inline]
    pub fn srtt_for_renack(&self) -> u32 {
        if self.measured {
            self.srtt.max(self.last_sample)
        } else {
            self.srtt
        }
    }

    #[inline]
    pub fn srtt_for_holdoff(&self) -> u32 {
        if self.measured {
            self.srtt.min(self.last_sample)
        } else {
            self.srtt
        }
    }
}

/// Offset change that counts as a clock step. Drift tracking covers less.
const STEP_US: i64 = 500_000;
/// Early limit in the first packets of a stream and after a step. These packets
/// can carry queue delay, so a packet this much earlier gives a better offset.
const SETTLE_US: i64 = 50_000;
/// First transmissions of frame starts that set the time base.
const WARMUP_PACKETS: u32 = 16;
/// Time and packets that confirm a step to a later offset. A queue that
/// drains gives a run of late packets that ends sooner.
const LATE_RUN_US: u64 = 500_000;
const LATE_RUN_PACKETS: u32 = 4;
/// Half of the time that the recent offset covers. A gap in the arrivals of
/// twice this value discards the older offsets.
const RECENT_US: u64 = 50_000;
/// Late packets that show a change of less than 500 ms. A few copies that took
/// a slow path in an outage are no change.
const RECENT_PACKETS: u32 = 4;
/// Smallest offset and number of packets of an empty time.
const NO_OFFSETS: (i64, u32) = (i64::MAX, 0);
/// How far `delivery_time_us` looks ahead of the newest packet. Sender time
/// rises with the sequence number, so other packets in the ring are older.
const AHEAD_US: u32 = 1 << 28;

/// TSBPD playout clock with 1-second minimum-delay crystal skew tracking.
///
/// Tracks `local_us - unwrapped_sender_ts_us` over 1-second buckets: taking
/// the minimum offset in each bucket isolates true crystal clock drift from
/// queuing jitter, keeping ±50 ppm crystal skew below 1 ms over multi-hour
/// broadcasts without chasing latency spikes.
///
/// [`accept`](Self::accept) handles clock steps. Such a step occurs when one
/// host sleeps, because its monotonic clock stops.
#[derive(Clone, Copy, Debug)]
pub struct PlayoutClock {
    latency_us: u64,
    initialized: bool,
    /// Newest unwrapped sender timestamp.
    newest_ts: i64,
    /// Set after the first step.
    stepped: bool,
    /// Current run of packets that are at least `STEP_US` late.
    late_packets: u32,
    late_since_us: u64,
    /// Smallest offset and number of packets in the current part of the recent
    /// time, and in the part before it.
    recent: [(i64, u32); 2],
    recent_since_us: u64,
    /// `local_us - sender_ts64_us` baseline at session start (including OWD).
    base_offset: i64,
    /// Accumulated crystal drift correction (µs).
    drift_us: i64,
    /// On a path with jitter, `base_offset` is a mean. The earliest packets are
    /// this much ahead of it.
    early_us: i64,
    /// Number of initial `frag_idx == 0` warmup observations used to lock
    /// `base_offset` to the exact symmetric mean OWD (0 serialization bias).
    warmup_samples: u32,
    warmup_min_delta: i64,
    warmup_sum_delta: i64,
    /// Current 1-second crystal drift sampling window.
    bucket_start_us: u64,
    bucket_min_delta: i64,
    bucket_max_delta: i64,
    bucket_sum_delta: i64,
    bucket_samples: u32,
}

impl PlayoutClock {
    pub const fn new(latency_us: u64) -> Self {
        Self {
            latency_us,
            initialized: false,
            newest_ts: 0,
            stepped: false,
            late_packets: 0,
            late_since_us: 0,
            recent: [NO_OFFSETS; 2],
            recent_since_us: 0,
            base_offset: 0,
            drift_us: 0,
            early_us: 0,
            warmup_samples: 0,
            warmup_min_delta: i64::MAX,
            warmup_sum_delta: 0,
            bucket_start_us: 0,
            bucket_min_delta: i64::MAX,
            bucket_max_delta: i64::MIN,
            bucket_sum_delta: 0,
            bucket_samples: 0,
        }
    }

    #[inline]
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    #[inline]
    pub fn latency_us(&self) -> u64 {
        self.latency_us
    }

    #[inline]
    pub fn set_latency_us(&mut self, latency_us: u64) {
        self.latency_us = latency_us;
    }

    /// Unwraps a 32-bit sender timestamp to the 64-bit value nearest to the
    /// one that the local clock predicts. A pause of any length is correct.
    #[inline]
    fn unwrap_at(&self, local_us: u64, ts32: u32) -> i64 {
        if !self.initialized {
            return i64::from(ts32);
        }
        let expected = local_us as i64 - self.base_offset - self.drift_us;
        expected + i64::from(ts32.wrapping_sub(expected as u32) as i32)
    }

    /// Starts a new time base in which a packet with `offset` is on time.
    fn anchor(&mut self, local_us: u64, ts64: i64, offset: i64) {
        self.initialized = true;
        self.newest_ts = ts64;
        self.base_offset = offset;
        self.drift_us = 0;
        self.early_us = 0;
        self.warmup_samples = 1;
        self.warmup_min_delta = i64::MAX;
        self.warmup_sum_delta = 0;
        self.late_packets = 0;
        self.recent = [(offset, 1), NO_OFFSETS];
        self.recent_since_us = local_us;
        self.bucket_start_us = local_us;
        self.bucket_min_delta = i64::MAX;
        self.bucket_max_delta = i64::MIN;
        self.bucket_sum_delta = 0;
        self.bucket_samples = 0;
    }

    /// How late a packet is relative to the current time base (µs).
    #[inline]
    fn delta_at(&self, local_us: u64, ts32: u32) -> i64 {
        local_us as i64 - self.unwrap_at(local_us, ts32) - self.base_offset - self.drift_us
    }

    /// True if a packet arrives so early that the time base must be wrong.
    #[inline]
    pub fn is_early_step(&self, local_us: u64, ts32: u32) -> bool {
        let limit = if self.stepped || self.warmup_samples < WARMUP_PACKETS {
            SETTLE_US
        } else {
            STEP_US
        };
        self.initialized && self.delta_at(local_us, ts32) <= -limit
    }

    /// Finds clock steps. Call this for each packet that the receiver accepts,
    /// and only for those: an attacker can send an old packet again, and its
    /// timestamp is then wrong.
    ///
    /// Network delay cannot make a packet early, so one early packet moves the
    /// time base. A late packet can come from a queue. The time base moves
    /// later after 500 ms of late packets, to the least late one of the last
    /// 100 ms. Set `on_time` for a first transmission that starts a frame.
    pub fn accept(&mut self, local_us: u64, ts32: u32, on_time: bool) {
        if !self.initialized {
            return;
        }
        let ts64 = self.unwrap_at(local_us, ts32);
        let offset = local_us as i64 - ts64;
        if self.is_early_step(local_us, ts32) {
            self.anchor(local_us, ts64, offset);
            self.stepped = true;
            return;
        }
        if on_time {
            self.note_recent(local_us, offset);
        }
        let late = offset - self.base_offset - self.drift_us >= STEP_US;
        if !late || !on_time {
            self.newest_ts = self.newest_ts.max(ts64);
            if on_time {
                self.late_packets = 0;
            }
            return;
        }
        // The step can cross the timestamp wrap, so the value can be lower.
        self.newest_ts = ts64;
        if self.late_packets == 0 {
            self.late_since_us = local_us;
        }
        self.late_packets += 1;
        if self.late_packets >= LATE_RUN_PACKETS
            && local_us.saturating_sub(self.late_since_us) >= LATE_RUN_US
        {
            // A second step can follow the first one inside the run, so an
            // older offset of the run can be wrong.
            self.anchor(local_us, ts64, self.recent().0);
            self.stepped = true;
        }
    }

    fn note_recent(&mut self, local_us: u64, offset: i64) {
        let age = local_us.saturating_sub(self.recent_since_us);
        if age >= RECENT_US {
            let is_old = age >= 2 * RECENT_US;
            self.recent[1] = if is_old { NO_OFFSETS } else { self.recent[0] };
            self.recent[0] = NO_OFFSETS;
            self.recent_since_us = local_us;
        }
        let (low, count) = self.recent[0];
        self.recent[0] = (low.min(offset), count.saturating_add(1));
    }

    /// The same values for the last 100 ms.
    #[inline]
    fn recent(&self) -> (i64, u32) {
        let [(a, n), (b, k)] = self.recent;
        (a.min(b), n.saturating_add(k))
    }

    /// Observes a frame-start (`frag_idx == 0`) packet arriving at `local_us`
    /// with sender timestamp `ts32`.
    pub fn observe(&mut self, local_us: u64, ts32: u32) {
        let ts64 = self.unwrap_at(local_us, ts32);
        let offset = local_us as i64 - ts64;
        if !self.initialized {
            self.anchor(local_us, ts64, offset);
            return;
        }
        let delta = offset - (self.base_offset + self.drift_us);
        if delta.abs() < STEP_US {
            self.newest_ts = self.newest_ts.max(ts64);
        }
        // Because `observe` is invoked on `frag_idx == 0` (0.0 ms serialization
        // delay even on 3 MB VBR 4K IDRs), collect the first 16 frame starts:
        // - Clean link or one-sided VBR pacer queuing (deltas >= 0): keep exact
        //   minimum OWD (`base_offset` untouched, 0.0 ms latency creep).
        // - Startup queuing spike draining down (min < -500, no positive spread):
        //   pull `base_offset` down to true OWD.
        // - Symmetric ±jitter (both min < -500 and max > 500): lock `base_offset`
        //   to the unbiased arithmetic mean of the 16 samples so -3σ outliers
        //   never steal playout recovery budget.
        // The samples have their own sum. The drift window also holds packets
        // outside of the 50 ms limit.
        if self.warmup_samples < WARMUP_PACKETS && delta.abs() < SETTLE_US {
            self.warmup_min_delta = self.warmup_min_delta.min(delta);
            self.warmup_sum_delta += delta;
            self.warmup_samples += 1;
            if self.warmup_samples == WARMUP_PACKETS {
                if self.warmup_min_delta < -500 || self.warmup_min_delta > 1_000 {
                    // Either symmetric ±jitter (any sample #0 outlier, early or
                    // late) or a draining startup queue spike: the arithmetic
                    // mean of all 16 `frag_idx == 0` arrivals is unbiased under
                    // jitter and removes 15/16 of any single-frame startup
                    // spike, while clean links & one-sided VBR pacer queuing
                    // (which return to `delta == 0` -> `min == 0`) stay at exact OWD.
                    let mean = self.warmup_sum_delta / i64::from(WARMUP_PACKETS);
                    self.base_offset += mean;
                    // The first packet is not in the sum, so the mean can be below the minimum.
                    self.early_us = (mean - self.warmup_min_delta).max(0);
                }
                self.bucket_start_us = local_us;
                self.bucket_min_delta = i64::MAX;
                self.bucket_max_delta = i64::MIN;
                self.bucket_sum_delta = 0;
                self.bucket_samples = 0;
            }
            return;
        }
        // Larger changes are steps. `accept` handles them.
        if delta.abs() < STEP_US {
            if delta < self.bucket_min_delta {
                self.bucket_min_delta = delta;
            }
            if delta > self.bucket_max_delta {
                self.bucket_max_delta = delta;
            }
            self.bucket_sum_delta = self.bucket_sum_delta.saturating_add(delta);
            self.bucket_samples += 1;
        }
        if local_us.saturating_sub(self.bucket_start_us) >= 1_000_000 {
            if self.bucket_samples >= 4 && self.bucket_min_delta != i64::MAX {
                // On symmetric-jitter paths (both negative & positive deltas
                // spanning > 2 ms around zero), track crystal drift via the
                // unbiased bucket mean so -3σ early jitter outliers never drag
                // playout down. On clean or one-sided queuing paths, track the
                // minimum delay so bufferbloat spikes are completely ignored.
                let is_mean = self.bucket_min_delta < -1_000 && self.bucket_max_delta > 1_000;
                let err = if is_mean {
                    self.bucket_sum_delta / self.bucket_samples as i64
                } else {
                    self.bucket_min_delta
                };
                let step = (err / 8).clamp(-250, 250);
                self.drift_us += step;
                if !is_mean {
                    // The time base moves to the earliest packets.
                    self.early_us = (self.early_us + step.min(0)).max(0);
                }
            }
            self.bucket_start_us = local_us;
            self.bucket_min_delta = i64::MAX;
            self.bucket_max_delta = i64::MIN;
            self.bucket_sum_delta = 0;
            self.bucket_samples = 0;
        }
    }

    /// Computes local playout deadline (µs) for sender timestamp `ts32`.
    #[inline]
    pub fn delivery_time_us(&self, ts32: u32) -> i64 {
        let ahead = ts32.wrapping_sub(self.newest_ts as u32);
        let ts64 = if !self.initialized {
            i64::from(ts32)
        } else if ahead < AHEAD_US {
            self.newest_ts + i64::from(ahead)
        } else {
            self.newest_ts - i64::from(ahead.wrapping_neg())
        };
        ts64 + self.base_offset + self.drift_us + self.latency_us as i64
    }

    /// Repair deadline (µs) for a packet with sender timestamp `ts32`.
    ///
    /// This is the playout deadline while the packets arrive on time. The time
    /// base follows a change of less than 500 ms slowly, so the deadline uses
    /// the earliest packet of the last 100 ms after a larger change:
    ///
    /// - With `timed` delivery, when the packets arrive after their playout
    ///   time. A smaller delay uses a part of the latency.
    /// - Without it, when the change is a quarter of the latency more than the
    ///   jitter, in both directions.
    pub fn repair_deadline_us(&self, ts32: u32, timed: bool) -> i64 {
        let playout = self.delivery_time_us(ts32);
        let (low, count) = self.recent();
        if count == 0 {
            return playout;
        }
        let latency = self.latency_us as i64;
        let late = low - self.base_offset - self.drift_us;
        let (change, limit) = if timed {
            (late, latency)
        } else {
            (late + self.early_us, latency / 4 + self.early_us)
        };
        let is_later = change >= limit && (count >= RECENT_PACKETS || change >= STEP_US);
        let is_earlier = !timed && change <= -limit;
        playout + if is_later || is_earlier { change } else { 0 }
    }

    /// Estimated local origin time (`local_us` when packet was sent + OWD).
    #[inline]
    pub fn origin_arrival_us(&self, ts32: u32) -> i64 {
        self.delivery_time_us(ts32) - self.latency_us as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The path delay rises directly after the first packet and stays there.
    #[test]
    fn a_rise_after_the_first_packet_keeps_the_clock_correct() {
        for rise in [1_001, 1_070, 2_000, 5_000, 20_000, 49_999] {
            let mut clock = PlayoutClock::new(40_000);
            for i in 0..2_000u64 {
                let sender = i * 4_000;
                let local = 1_000_000 + sender + if i == 0 { 0 } else { rise };
                clock.observe(local, sender as u32);
                clock.accept(local, sender as u32, true);
                let wait = clock.repair_deadline_us(sender as u32, false) - local as i64;
                // The clock knows the new path after the first 16 packets.
                let least = if i < 16 { 40_000 - rise as i64 } else { 0 };
                let correct = (least..=40_000).contains(&wait);
                assert!(correct, "rise {rise}, packet {i}: {wait}");
            }
            assert!(clock.early_us >= 0);
        }
    }

    /// Any clock epochs, pauses, and steps give a deadline near the arrival.
    #[test]
    fn deadlines_stay_near_the_arrival_after_any_step() {
        const LATENCY: i64 = 100_000;
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut rng = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        const DAY: u64 = 86_400_000_000;
        for _ in 0..200 {
            let mut clock = PlayoutClock::new(LATENCY as u64);
            let (mut local, mut sender) = (rng(DAY), rng(DAY));
            for _ in 0..12 {
                // Each host loses up to 3 h, and both then run for up to 3 h.
                let both = rng(DAY / 8);
                local += both + if rng(2) == 0 { rng(DAY / 8) } else { 0 };
                sender += both + if rng(2) == 0 { rng(DAY / 8) } else { 0 };
                for i in 0..400 {
                    local += 4_000;
                    sender += 4_000;
                    let ts = sender as u32;
                    clock.observe(local, ts);
                    clock.accept(local, ts, true);
                    let wait = clock.repair_deadline_us(ts, false) - local as i64;
                    let timed = clock.repair_deadline_us(ts, true) - local as i64;
                    let play = clock.delivery_time_us(ts) - local as i64;
                    // Drift tracking covers a change of less than 500 ms.
                    assert!((-400_000..=600_000).contains(&timed), "repair {timed}");
                    assert!((75_000..=125_000).contains(&wait), "repair {wait}");
                    assert!(play <= 600_000, "playout {play}");
                    if i > 200 {
                        assert!(play >= -400_000, "playout {play}");
                    }
                    let old = clock.delivery_time_us(ts.wrapping_sub(3_000_000_000));
                    assert!(old < clock.delivery_time_us(ts));
                }
            }
        }
    }

    #[test]
    fn a_short_run_of_late_packets_keeps_the_time_base() {
        let mut clock = PlayoutClock::new(100_000);
        let mut step = |local: u64, ts: u32| {
            clock.observe(local, ts);
            clock.accept(local, ts, true);
            clock.delivery_time_us(ts) - i64::from(ts)
        };
        for i in 0..100 {
            assert_eq!(step(u64::from(i) * 4_000 + 5_000, i * 4_000), 105_000);
        }
        // 499 ms of late packets, then a packet on time.
        for i in 100..224 {
            let playout = step(u64::from(i) * 4_000 + 900_000, i * 4_000);
            assert_eq!(playout, 105_000, "packet {i}");
        }
        assert_eq!(step(224 * 4_000 + 5_000, 224 * 4_000), 105_000);
        // A longer run moves the time base to the least late packet.
        for i in 225..360 {
            step(u64::from(i) * 4_000 + 900_000 - u64::from(i), i * 4_000);
        }
        let now = step(360 * 4_000 + 900_000 - 360, 360 * 4_000);
        assert!((999_000..=1_000_000).contains(&now), "{now}");
        // One early packet moves it back.
        assert_eq!(step(361 * 4_000 + 5_000, 361 * 4_000), 105_000);
    }

    #[test]
    fn a_queue_at_the_time_of_the_step_leaves_no_extra_delay() {
        let mut clock = PlayoutClock::new(100_000);
        let mut step = |i: u32, late: u64| {
            let (local, ts) = (u64::from(i) * 4_000 + late, i * 4_000);
            clock.observe(local, ts);
            clock.accept(local, ts, true);
            clock.delivery_time_us(ts) - i64::from(ts)
        };
        for i in 0..100 {
            step(i, 5_000);
        }
        // The sender sleeps for 9 s. A 200 ms queue covers the run that
        // confirms the step.
        for i in 100..300 {
            step(i, 9_205_000);
        }
        assert_eq!(step(300, 9_205_000), 9_305_000);
        assert_eq!(step(301, 9_005_000), 9_105_000);
    }

    /// Sends `count` packets, 4 ms apart, with a constant offset.
    fn run(clock: &mut PlayoutClock, ts: &mut u32, count: u32, offset: i64) {
        for _ in 0..count {
            let local = (i64::from(*ts) + offset) as u64;
            clock.observe(local, *ts);
            clock.accept(local, *ts, true);
            *ts += 4_000;
        }
    }

    #[test]
    fn repair_deadlines_follow_a_step_below_the_step_limit() {
        for change in [40_000, 60_000, 200_000, 450_000, 499_000] {
            let mut clock = PlayoutClock::new(40_000);
            let mut ts = 1_000_000;
            run(&mut clock, &mut ts, 300, 1_000_000);
            // Two steps in a row.
            for i in 1..=2 {
                run(&mut clock, &mut ts, 30, 1_000_000 + i * change);
                let want = i64::from(ts) + 1_000_000 + i * change + 40_000;
                for timed in [false, true] {
                    let got = clock.repair_deadline_us(ts, timed);
                    assert!(got.abs_diff(want) <= 2, "{change} {timed}: {got}, {want}");
                }
            }
        }
        // The receiver slept. Timed delivery keeps the playout time.
        let mut clock = PlayoutClock::new(40_000);
        let mut ts = 1_000_000;
        run(&mut clock, &mut ts, 300, 1_000_000);
        run(&mut clock, &mut ts, 30, 800_000);
        assert!((clock.repair_deadline_us(ts, false) - i64::from(ts) - 840_000).abs() <= 2);
        assert_eq!(
            clock.repair_deadline_us(ts, true),
            clock.delivery_time_us(ts)
        );
    }

    #[test]
    fn jitter_leaves_the_repair_deadline() {
        // Each packet has a delay of 1 to 31 ms. The time base is the mean.
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut clock = PlayoutClock::new(37_500);
        for i in 0..20_000u32 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let ts = i * 4_000;
            let local = u64::from(ts) + 1_000 + state % 30_000;
            clock.observe(local, ts);
            clock.accept(local, ts, true);
            if i >= 16 {
                let playout = clock.delivery_time_us(ts);
                assert_eq!(clock.repair_deadline_us(ts, false), playout, "packet {i}");
                assert_eq!(clock.repair_deadline_us(ts, true), playout, "packet {i}");
            }
        }
    }

    #[test]
    fn a_stall_of_the_first_packets_leaves_the_time_base_correct() {
        // The first packets wait `stall` in the receiver and arrive together.
        for stall in (0..=480_000).step_by(1_000) {
            let mut clock = PlayoutClock::new(40_000);
            for i in 0..200u32 {
                let ts = i * 4_000;
                let local = u64::from(ts).max(stall) + 5_000;
                clock.observe(local, ts);
                clock.accept(local, ts, true);
            }
            let base = clock.origin_arrival_us(800_000) - 805_000;
            // The mean of 16 packets covers a stall below 50 ms.
            assert!((-1_000..=25_000).contains(&base), "{stall}: {base}");
            if stall >= 64_000 {
                assert!(base.abs() <= 25_000, "{stall}: {base}");
            }
        }
    }
}
