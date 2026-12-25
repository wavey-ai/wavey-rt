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

    /// The value from `lo` to `hi` that agrees best with the estimate: a
    /// sample known only to lie in that range. `hi` while there is no estimate.
    #[inline]
    pub fn nearest(&self, lo_us: u64, hi_us: u64) -> u64 {
        if self.measured && lo_us < hi_us {
            u64::from(self.srtt).clamp(lo_us, hi_us)
        } else {
            hi_us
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

/// TSBPD playout clock with 1-second minimum-delay crystal skew tracking.
///
/// Tracks `local_us - unwrapped_sender_ts_us` over 1-second buckets: taking
/// the minimum offset in each bucket isolates true crystal clock drift from
/// queuing jitter, keeping ±50 ppm crystal skew below 1 ms over multi-hour
/// broadcasts without chasing latency spikes.
#[derive(Clone, Copy, Debug)]
pub struct PlayoutClock {
    latency_us: u64,
    initialized: bool,
    /// Unwrapped 64-bit sender timestamp reference.
    last_ts32: u32,
    wrap_high: u64,
    /// `local_us - sender_ts64_us` baseline at session start (including OWD).
    base_offset: i64,
    /// Accumulated crystal drift correction (µs).
    drift_us: i64,
    /// Number of initial `frag_idx == 0` warmup observations used to lock
    /// `base_offset` to the exact symmetric mean OWD (0 serialization bias).
    warmup_samples: u8,
    /// How much earlier than `base_offset + drift_us` the stream plays (µs,
    /// never positive): the lead that `late_start_us` found in the warm-up,
    /// less what the drift tracking has made up or taken back since.
    ahead_us: i32,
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
            last_ts32: 0,
            wrap_high: 0,
            base_offset: 0,
            drift_us: 0,
            warmup_samples: 0,
            ahead_us: 0,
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

    /// Unwraps a 32-bit sender microsecond timestamp to monotonic 64-bit µs.
    #[inline]
    fn unwrap_ts(&mut self, ts32: u32) -> u64 {
        if !self.initialized {
            self.last_ts32 = ts32;
            self.wrap_high = 0;
            return ts32 as u64;
        }
        let diff = ts32.wrapping_sub(self.last_ts32) as i32;
        if diff >= 0 {
            if ts32 < self.last_ts32 {
                self.wrap_high += 1u64 << 32;
            }
            self.last_ts32 = ts32;
            self.wrap_high + ts32 as u64
        } else {
            // Reordered older timestamp across wrap boundary.
            if ts32 > self.last_ts32 && self.wrap_high >= (1u64 << 32) {
                (self.wrap_high - (1u64 << 32)) + ts32 as u64
            } else {
                self.wrap_high + ts32 as u64
            }
        }
    }

    /// Observes a frame-start (`frag_idx == 0`) packet arriving at `local_us`
    /// with sender timestamp `ts32`.
    pub fn observe(&mut self, local_us: u64, ts32: u32) {
        let ts64 = self.unwrap_ts(ts32);
        let offset = local_us as i64 - ts64 as i64;
        if !self.initialized {
            self.initialized = true;
            self.base_offset = offset;
            self.warmup_samples = 1;
            self.bucket_start_us = local_us;
            self.bucket_min_delta = i64::MAX;
            self.bucket_max_delta = i64::MIN;
            self.bucket_sum_delta = 0;
            self.bucket_samples = 0;
            return;
        }
        let delta = offset - (self.base_offset + self.drift_us);
        // Because `observe` is invoked on `frag_idx == 0` (0.0 ms serialization
        // delay even on 3 MB VBR 4K IDRs), collect the first 16 frame starts:
        // - Clean link or one-sided VBR pacer queuing (deltas >= 0): keep exact
        //   minimum OWD (`base_offset` untouched, 0.0 ms latency creep).
        // - Startup queuing spike draining down (min < -500, no positive spread):
        //   pull `base_offset` down to true OWD.
        // - Symmetric ±jitter (both min < -500 and max > 500): lock `base_offset`
        //   to the unbiased arithmetic mean of the 16 samples so -3σ outliers
        //   never steal playout recovery budget.
        // - The first frame start was later than others, and they agree: the
        //   minimum, without waiting for the 16th. See `late_start_us`.
        if self.warmup_samples < 16 && delta.abs() < 50_000 {
            if delta < self.bucket_min_delta {
                self.bucket_min_delta = delta;
            }
            if delta > self.bucket_max_delta {
                self.bucket_max_delta = delta;
            }
            self.bucket_sum_delta = self.bucket_sum_delta.saturating_add(delta);
            self.warmup_samples += 1;
            // A lead once taken is kept: with jitter it proves too long, but
            // to take it back at once would play the next frame that much
            // later than its turn.
            let mut ahead = i64::from(self.ahead_us).min(self.late_start_us());
            if self.warmup_samples == 16 {
                if self.bucket_min_delta < -500 || self.bucket_min_delta > 1_000 {
                    // Either symmetric ±jitter (any sample #0 outlier, early or
                    // late) or a draining startup queue spike: the arithmetic
                    // mean of all 16 `frag_idx == 0` arrivals is unbiased under
                    // jitter and removes 15/16 of any single-frame startup
                    // spike, while clean links & one-sided VBR pacer queuing
                    // (which return to `delta == 0` -> `min == 0`) stay at exact OWD.
                    let shift = self.bucket_sum_delta / 16;
                    self.base_offset += shift;
                    // The baseline moves, not the frames: a stream with a
                    // lead goes on from where it plays, unless the mean is
                    // earlier still.
                    if ahead < 0 {
                        ahead = (ahead - shift).min(0);
                    }
                }
                self.bucket_start_us = local_us;
                self.bucket_min_delta = i64::MAX;
                self.bucket_max_delta = i64::MIN;
                self.bucket_sum_delta = 0;
                self.bucket_samples = 0;
            }
            self.ahead_us = ahead as i32;
            return;
        }
        // Reject wild outliers (> 500 ms jump).
        if delta.abs() < 500_000 {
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
                let err = if self.bucket_min_delta < -1_000 && self.bucket_max_delta > 1_000 {
                    self.bucket_sum_delta / self.bucket_samples as i64
                } else {
                    self.bucket_min_delta
                };
                let toward = |err: i64| (err / 8).clamp(-250, 250);
                let step = toward(err);
                self.drift_us += step;
                // The lead heads for the same place by the same steps, so it
                // ends there with the baseline and never plays later.
                let ahead = i64::from(self.ahead_us);
                self.ahead_us = (ahead + toward(err - ahead) - step).min(0) as i32;
            }
            self.bucket_start_us = local_us;
            self.bucket_min_delta = i64::MAX;
            self.bucket_max_delta = i64::MIN;
            self.bucket_sum_delta = 0;
            self.bucket_samples = 0;
        }
    }

    /// How much earlier than the first frame start said the stream should play,
    /// judged by the warm-up's samples so far: 0 or a negative number of µs.
    ///
    /// `base_offset` is the first frame start's delay, and the drift tracking
    /// takes only an eighth of an error a second off it. That one delay is
    /// often a long one: the first frame finds caches cold and memory
    /// untouched, and of many streams that start together some come last. A
    /// first frame 0.2 ms late made the first seconds of the stream play
    /// late, by 0.2 ms at the start: that was all of the p95 and the p99 of
    /// an 8 s stream.
    ///
    /// So the warm-up goes where the drift tracking is heading, at once:
    ///
    /// - to the smallest delay, if the later frame starts lie within
    ///   `JITTER_US` of each other (what the drift tracking calls jitter spans
    ///   more), but by no more than `CLEAN_US` until there are three of them;
    /// - no further, if they do not: only the mean of all 16 tells then.
    ///
    /// Never positive: a stream is not played later on the word of a few
    /// frames. Nor earlier than before and then later again: `observe` keeps
    /// the lead a stream has taken, and gives it back by at most 250 us a
    /// second where the drift tracking settles later than that.
    fn late_start_us(&self) -> i64 {
        const CLEAN_US: i64 = 500;
        const JITTER_US: i64 = 2_000;
        let (min, max) = (self.bucket_min_delta.min(0), self.bucket_max_delta);
        if min >= -CLEAN_US {
            min
        } else if max - min > JITTER_US {
            0
        } else if self.warmup_samples > 3 {
            min
        } else {
            -CLEAN_US
        }
    }

    /// Computes local playout deadline (µs) for sender timestamp `ts32`.
    #[inline]
    pub fn delivery_time_us(&self, ts32: u32) -> i64 {
        let ts64 = if !self.initialized {
            ts32 as u64
        } else {
            let diff = ts32.wrapping_sub(self.last_ts32) as i32;
            if diff < 0 && ts32 > self.last_ts32 && self.wrap_high >= (1u64 << 32) {
                (self.wrap_high - (1u64 << 32)) + ts32 as u64
            } else if diff > 0 && ts32 < self.last_ts32 {
                self.wrap_high + (1u64 << 32) + ts32 as u64
            } else {
                self.wrap_high + ts32 as u64
            }
        };
        let base = self.base_offset + i64::from(self.ahead_us);
        ts64 as i64 + base + self.drift_us + self.latency_us as i64
    }

    /// Estimated local origin time (`local_us` when packet was sent + OWD).
    #[inline]
    pub fn origin_arrival_us(&self, ts32: u32) -> i64 {
        self.delivery_time_us(ts32) - self.latency_us as i64
    }
}
