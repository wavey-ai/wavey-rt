//! The sleep of an engine that waits in its ring, and its deadline.
//!
//! A timeout given to `io_uring_enter` is a kernel timer for that one sleep,
//! started before it and cancelled after it. An engine that hears from many
//! sessions sleeps many times before the same deadline, so it keeps the
//! deadline in a timer that the ring watches, as the epoll backend does in one
//! that its poll watches: see [`alarm`](crate::alarm), whose rule decides here
//! too which deadlines are worth it.

use super::*;

/// How late the kept deadline may be: what a thread that holds media allows
/// (`punctual`). The timeouts of a ring have no slack at all, so a thread's
/// usual 50 µs would make some deadlines later than they were.
#[cfg(all(target_pointer_width = "64", not(wavey_rt_scan)))]
const LATE: Duration = Duration::from_micros(5);

#[derive(Default)]
#[cfg_attr(
    not(all(target_pointer_width = "64", not(wavey_rt_scan))),
    allow(dead_code)
)]
pub(super) struct Sleep {
    #[cfg(all(target_pointer_width = "64", not(wavey_rt_scan)))]
    alarm: Option<crate::alarm::Alarm>,
    /// When the wait of the sleep to come was reckoned.
    from: Option<Instant>,
    /// Calls that set the timer.
    #[cfg(test)]
    pub calls: u64,
}

#[cfg(all(target_pointer_width = "64", not(wavey_rt_scan)))]
impl Sleep {
    /// The alarm's name for the ring, which is the only poll it is used with.
    const RING: RawFd = -1;

    /// Has `ring` watch a timer. Without one (no descriptor left, say) every
    /// sleep has its own timeout.
    pub fn new(ring: &mut Ring) -> Self {
        let alarm = crate::alarm::Alarm::new(Self::RING, |_| Ok(())).ok();
        if let Some(alarm) = &alarm {
            ring.watch_alarm(alarm.timer());
        }
        Self {
            alarm: alarm.map(|a| a.sharper(LATE)),
            ..Self::default()
        }
    }

    /// The next sleep's wait counts from `now`, and not from its own start.
    pub fn from(&mut self, now: Instant) {
        self.from = Some(now);
    }

    /// Submits and sleeps for `wait`, or until something comes.
    pub fn sleep(&mut self, ring: &mut Ring, wait: Option<Duration>) -> io::Result<usize> {
        let mut timeout = wait;
        if let Some(alarm) = self.alarm.as_mut() {
            let now = *self.from.get_or_insert_with(Instant::now);
            if ring.take_alarm() {
                alarm.fired();
            }
            let _calls;
            (timeout, _calls) =
                alarm.prepare(Self::RING, now, wait.and_then(|w| now.checked_add(w)));
            #[cfg(test)]
            {
                self.calls += _calls;
            }
        }
        ring.submit_and_wait(1, timeout)
    }

    /// What the sleep brought has been taken; `events`: more than the end of
    /// its time.
    pub fn woke(&mut self, ring: &mut Ring, events: bool) {
        if let (Some(alarm), Some(from)) = (self.alarm.as_mut(), self.from.take()) {
            if ring.take_alarm() {
                alarm.fired();
            } else if events {
                alarm.woken(from);
            }
        }
    }
}

#[cfg(not(all(target_pointer_width = "64", not(wavey_rt_scan))))]
impl Sleep {
    pub fn new(_: &mut Ring) -> Self {
        Self::default()
    }
    pub fn from(&mut self, _: Instant) {}
    pub fn sleep(&mut self, ring: &mut Ring, wait: Option<Duration>) -> io::Result<usize> {
        ring.submit_and_wait(1, wait)
    }
    pub fn woke(&mut self, _: &mut Ring, _: bool) {}
}

#[cfg(all(test, target_pointer_width = "64", not(wavey_rt_scan)))]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn ring() -> Option<(Ring, uring::Waker, Sleep)> {
        if let Err(e) = uring::probe() {
            eprintln!("SKIP: {e}");
            return None;
        }
        let mut ring = Ring::new(&uring::Config::default()).unwrap();
        let waker = ring.waker().unwrap();
        let sleep = Sleep::new(&mut ring);
        assert!(sleep.alarm.is_some());
        Some((ring, waker, sleep))
    }

    /// One sleep until `end`. Returns whether a wake ended it.
    fn one(ring: &mut Ring, sleep: &mut Sleep, end: Option<Instant>) -> bool {
        let now = Instant::now();
        sleep.from(now);
        sleep
            .sleep(ring, end.map(|e| e.saturating_duration_since(now)))
            .unwrap();
        let mut woken = false;
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            assert!(matches!(ev, Event::Wake), "{ev:?}");
            woken = true;
        }
        drop(cq);
        sleep.woke(ring, woken);
        woken
    }

    /// Sleeps that a waker ends, again and again before one deadline: the
    /// timer is set once for them all, and ends the last one in time.
    #[test]
    fn a_deadline_that_sleeps_share_is_set_once_and_kept() {
        let Some((mut ring, waker, mut sleep)) = ring() else {
            return;
        };
        for round in 1..=3 {
            let before = sleep.calls;
            let from = Instant::now();
            let end = from + 60 * MS;
            let ticker = std::thread::spawn({
                let waker = waker.clone();
                move || {
                    for _ in 0..12 {
                        std::thread::sleep(MS);
                        waker.wake();
                    }
                }
            });
            let mut wakes = 0;
            while Instant::now() < end {
                assert!(
                    from.elapsed() < Duration::from_secs(20),
                    "the deadline was missed"
                );
                wakes += u32::from(one(&mut ring, &mut sleep, Some(end)));
            }
            ticker.join().unwrap();
            assert!(wakes >= 1);
            // (A machine that is busy elsewhere may bring the wakes together,
            // and too few sleeps are not worth the timer.)
            // Besides, the timer may have to be stopped first: it is still set
            // for a sleep below that a wake ended.
            let calls = sleep.calls - before;
            if wakes >= 8 {
                assert!((1..=2).contains(&calls), "round {round}: {calls} calls");
            }
            // Whatever the wakes left behind.
            while one(&mut ring, &mut sleep, Some(Instant::now() + 2 * MS)) {}
        }
    }

    /// A timer that is still set for a deadline that no longer holds ends no
    /// sleep, and one that went off unseen keeps none from ending.
    #[test]
    fn a_kept_deadline_that_changes_ends_no_later_sleep_too_soon() {
        let Some((mut ring, waker, mut sleep)) = ring() else {
            return;
        };
        let soon = Instant::now() + 40 * MS;
        while sleep.calls == 0 {
            if Instant::now() > soon {
                eprintln!("SKIP: too busy a machine");
                return;
            }
            let waker = waker.clone();
            let t = std::thread::spawn(move || {
                std::thread::sleep(MS);
                waker.wake();
            });
            one(&mut ring, &mut sleep, Some(soon));
            t.join().unwrap();
        }
        // Set for `soon`. Now a later one.
        while one(&mut ring, &mut sleep, Some(Instant::now() + MS)) {}
        let from = Instant::now();
        let later = from + 150 * MS;
        while Instant::now() < later {
            assert!(from.elapsed() < Duration::from_secs(20));
            one(&mut ring, &mut sleep, Some(later));
        }
        // And none at all: only the waker ends it.
        let t = std::thread::spawn(move || {
            std::thread::sleep(50 * MS);
            waker.wake();
        });
        let from = Instant::now();
        while !one(&mut ring, &mut sleep, None) {}
        assert!(from.elapsed() >= 40 * MS);
        t.join().unwrap();
        // The poll of the timer does not keep the ring from ending.
        ring.shutdown().unwrap();
    }
}
