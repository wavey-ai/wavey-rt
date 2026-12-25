//! The playout clock when the first frame of a stream was late: it is the one
//! that finds caches cold, memory untouched and a receiver still setting up.

use wavey_rt_core::rtt::PlayoutClock;

const LATENCY: u64 = 60_000;
const OWD: i64 = 6_500;
const FRAME: u64 = 41_667;

/// Plays frame starts that took `OWD + extra[i]` µs, and says after each one
/// how long after its sending a frame would now be played (less latency and
/// delay on the way).
fn play(extra: impl IntoIterator<Item = i64>) -> Vec<i64> {
    let mut c = PlayoutClock::new(LATENCY);
    let after = |(i, x): (usize, i64)| {
        let ts = i as u64 * FRAME;
        c.observe((ts as i64 + OWD + x) as u64, ts as u32);
        c.delivery_time_us(ts as u32) - ts as i64 - LATENCY as i64 - OWD
    };
    extra.into_iter().enumerate().map(after).collect()
}

/// Small differences between frames, as on a quiet link.
fn quiet(i: usize) -> i64 {
    [30, 0, 45, 10, 25, 5, 60][i % 7]
}

#[test]
fn a_late_first_frame_does_not_delay_the_stream() {
    // By up to half a millisecond: right with the second frame.
    for late in [80, 200, 330, 480] {
        let p = play((0..240).map(|i| if i == 0 { late } else { quiet(i) }));
        assert_eq!(p[0], late);
        assert!(
            p[1..].iter().all(|&x| (0..=60).contains(&x)),
            "{late}: {p:?}"
        );
    }
    // By more: half a millisecond at once, the rest with the fourth.
    for late in [700, 1_300, 5_000, 20_000] {
        let p = play((0..240).map(|i| if i == 0 { late } else { quiet(i) }));
        assert_eq!((p[1], p[2]), (late - 500, late - 500));
        assert!(
            p[3..].iter().all(|&x| (0..=60).contains(&x)),
            "{late}: {p:?}"
        );
    }
}

/// Sixteen streams that start together share a socket at either end, and the
/// first frame of each comes somewhere within a millisecond.
#[test]
fn a_stream_among_many_starts_at_its_smallest_delay() {
    let shared = [900, 300, 700, 80, 1_050, 410, 220, 640];
    let p = play((0..240).map(|i| shared[i % 8]));
    assert_eq!(p[..4], [900, 400, 400, 80]);
    assert!(p[4..].iter().all(|&x| x == 80), "{p:?}");
}

/// What the clock did before it looked at the warm-up's frames one by one.
#[derive(Default)]
struct Before {
    base: i64,
    drift: i64,
    seen: u32,
    start: i64,
    min: i64,
    max: i64,
    sum: i64,
    n: i64,
}

impl Before {
    fn clear(&mut self, at: i64) {
        (self.start, self.min, self.max) = (at, i64::MAX, i64::MIN);
        (self.sum, self.n) = (0, 0);
    }
    fn note(&mut self, delta: i64) {
        self.min = self.min.min(delta);
        self.max = self.max.max(delta);
        self.sum += delta;
    }
    fn observe(&mut self, at: i64, ts: i64) {
        if self.seen == 0 {
            (self.base, self.seen) = (at - ts, 1);
            return self.clear(at);
        }
        let delta = at - ts - self.base - self.drift;
        if self.seen < 16 && delta.abs() < 50_000 {
            self.note(delta);
            self.seen += 1;
            if self.seen == 16 {
                if self.min < -500 || self.min > 1_000 {
                    self.base += self.sum / 16;
                }
                self.clear(at);
            }
            return;
        }
        if delta.abs() < 500_000 {
            self.note(delta);
            self.n += 1;
        }
        if at - self.start >= 1_000_000 {
            if self.n >= 4 {
                let two_sided = self.min < -1_000 && self.max > 1_000;
                let err = if two_sided {
                    self.sum / self.n
                } else {
                    self.min
                };
                self.drift += (err / 8).clamp(-250, 250);
            }
            self.clear(at);
        }
    }
}

/// Over a thousand streams, quiet and jittery: during the warm-up no frame is
/// played later than before, nor more than half a millisecond before the
/// fastest frame so far, and the warm-up ends where it did or earlier.
#[test]
fn nothing_plays_later_than_it_did() {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = move |n: i64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 1) as i64 % n
    };
    let mut earlier = 0;
    for run in 0..1_000 {
        let spread = [20, 200, 450, 900, 3_000, 12_000][run % 6];
        let first = [0, 300, 1_500, 9_000][run / 6 % 4];
        let (mut new, mut old) = (PlayoutClock::new(LATENCY), Before::default());
        let mut fastest = i64::MAX;
        for i in 0..16 {
            let ts = i * FRAME as i64;
            let took = OWD + rnd(spread) + if i == 0 { first } else { 0 };
            fastest = fastest.min(took);
            new.observe((ts + took) as u64, ts as u32);
            old.observe(ts + took, ts);
            let plays = new.delivery_time_us(ts as u32) - ts - LATENCY as i64;
            let played = old.base + old.drift;
            assert!(plays <= played, "run {run}, frame {i}: {plays} > {played}");
            assert!(
                plays >= fastest.min(played),
                "run {run}, frame {i}: {plays}"
            );
            earlier += i32::from(plays < played);
        }
    }
    assert!(earlier > 1_000, "{earlier}");
}
