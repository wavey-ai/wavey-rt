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
        let s = sample_us.clamp(200, 10_000_000) as u32;
        self.srtt = s;
        self.rttvar = (s / 8).max(500);
        self.min_rtt = s;
        self.last_sample = s;
        self.measured = true;
    }

    pub fn update(&mut self, sample_us: u64) {
        let s = sample_us.clamp(200, 10_000_000) as u32;
        self.last_sample = s;
        if !self.measured {
            self.srtt = s;
            self.rttvar = (s / 4).max(500);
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
    /// Current 1-second min-delay sampling window.
    bucket_start_us: u64,
    bucket_min_delta: i64,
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
            bucket_start_us: 0,
            bucket_min_delta: i64::MAX,
            bucket_samples: 0,
        }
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

    /// Observes a packet arriving at `local_us` with sender timestamp `ts32`.
    pub fn observe(&mut self, local_us: u64, ts32: u32) {
        let ts64 = self.unwrap_ts(ts32);
        let offset = local_us as i64 - ts64 as i64;
        if !self.initialized {
            self.initialized = true;
            self.base_offset = offset;
            self.bucket_start_us = local_us;
            self.bucket_min_delta = 0;
            self.bucket_samples = 1;
            return;
        }
        let delta = offset - (self.base_offset + self.drift_us);
        // During initial 64-packet warmup, pull `base_offset` gently downward if an
        // earlier-than-initial packet arrives, capped to -4 ms per sample so a
        // single early normal-jitter outlier cannot under-anchor TSBPD playout.
        if self.drift_us == 0 && self.bucket_samples < 64 && delta < 0 && delta > -50_000 {
            let pull = (delta / 2).max(-4_000);
            self.base_offset += pull;
            self.bucket_min_delta = 0;
            self.bucket_samples += 1;
            return;
        }
        // Reject wild outliers (> 500 ms jump).
        if delta.abs() < 500_000 {
            if delta < self.bucket_min_delta {
                self.bucket_min_delta = delta;
            }
            self.bucket_samples += 1;
        }
        if local_us.saturating_sub(self.bucket_start_us) >= 1_000_000 {
            if self.bucket_samples >= 4 && self.bucket_min_delta != i64::MAX {
                // Smoothly slew drift (1/8 IIR, capped at ±2 ms/sec).
                let step = (self.bucket_min_delta / 8).clamp(-2_000, 2_000);
                self.drift_us += step;
            }
            self.bucket_start_us = local_us;
            self.bucket_min_delta = i64::MAX;
            self.bucket_samples = 0;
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
        ts64 as i64 + self.base_offset + self.drift_us + self.latency_us as i64
    }

    /// Estimated local origin time (`local_us` when packet was sent + OWD).
    #[inline]
    pub fn origin_arrival_us(&self, ts32: u32) -> i64 {
        self.delivery_time_us(ts32) - self.latency_us as i64
    }
}
