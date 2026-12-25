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

/// A frame on both clocks: how long it took, and when it plays after its
/// sending (less the latency) by this clock and by the one before.
struct Frame {
    took: i64,
    plays: i64,
    played: i64,
}

fn both(frames: i64, mut took: impl FnMut(i64) -> i64) -> Vec<Frame> {
    let (mut new, mut old) = (PlayoutClock::new(LATENCY), Before::default());
    let mut one = |i| {
        let (ts, took) = (i * FRAME as i64, took(i));
        new.observe((ts + took) as u64, ts as u32);
        old.observe(ts + took, ts);
        Frame {
            took,
            plays: new.delivery_time_us(ts as u32) - ts - LATENCY as i64,
            played: old.base + old.drift,
        }
    };
    (0..frames).map(&mut one).collect()
}

/// Numbers from 0 to `n`, spread evenly or as a bell.
fn random() -> impl FnMut(i64, bool) -> i64 {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut even = move |n: i64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 1) as i64 % n
    };
    move |n, bell| match bell {
        false => even(n),
        true => (0..6).map(|_| even(n)).sum::<i64>() / 6,
    }
}

/// Over a thousand streams, quiet and jittery: no frame is played later than
/// before, nor, in the warm-up, more than half a millisecond before the
/// fastest frame so far.
#[test]
fn nothing_plays_later_than_it_did() {
    let mut rnd = random();
    let mut earlier = 0;
    for run in 0..1_200 {
        let spread = [20, 200, 450, 900, 3_000, 12_000][run % 6];
        let first = [0, 300, 1_500, 9_000][run / 6 % 4];
        let bell = run / 24 % 2 == 1;
        let late = |i| if i == 0 { first } else { 0 };
        let mut fastest = i64::MAX;
        for (i, f) in both(480, |i| OWD + rnd(spread, bell) + late(i))
            .iter()
            .enumerate()
        {
            let what = format!("run {run}, frame {i}: {} {}", f.plays, f.played);
            assert!(f.plays <= f.played, "{what}");
            fastest = fastest.min(f.took);
            assert!(i >= 16 || f.plays >= fastest.min(f.played), "{what}");
            earlier += u32::from(f.plays < f.played);
        }
    }
    assert!(earlier > 100_000, "{earlier}");
}

/// With 2 to 9 ms of jitter the lead of the first frames proves too long. It
/// is given back as the drift is followed, a little every second: playout never
/// jumps later while there is a lead. (A stream without one is played as
/// before, and that clock did jump, once at the end of the warm-up, if the
/// first frame was a fast one.)
#[test]
fn a_lead_is_given_back_slowly() {
    const JUMP: i64 = 400;
    let mut rnd = random();
    for spread in [2_100, 2_500, 3_000, 4_000, 5_000, 6_000, 9_000] {
        for bell in [false, true] {
            let (mut before, mut now, mut both_ways) = (0, 0, 0);
            for run in 0..500 {
                let s = both(1_440, |_| OWD + rnd(spread, bell));
                let (mut later, mut earlier, mut was) = (false, false, false);
                for (a, b) in s.iter().zip(&s[1..]) {
                    let (step, old) = (b.plays - a.plays, b.played - a.played);
                    let what = format!("{spread} {bell} run {run}: {step} us, before {old}");
                    if a.plays < a.played {
                        assert!(step <= 250, "{what}");
                    } else {
                        assert!(step <= old.max(0), "{what}");
                    }
                    later |= step > JUMP;
                    earlier |= step < -JUMP;
                    was |= old > JUMP;
                }
                before += u32::from(was);
                now += u32::from(later);
                both_ways += u32::from(later && earlier);
                // A minute later there is no lead left worth the name.
                let end = s.last().unwrap();
                assert!(end.played - end.plays < 20, "{spread} {bell} run {run}");
            }
            println!("{spread} us, bell {bell}: {now} of 500 streams jump, before {before}");
            assert!(
                now <= before && both_ways == 0,
                "{now} {before} {both_ways}"
            );
        }
    }
}
