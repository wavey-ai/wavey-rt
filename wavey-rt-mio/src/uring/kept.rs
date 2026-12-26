//! A deadline that several waits share is set once.
//!
//! The timeout of an `io_uring_enter` is a kernel timer for that one sleep,
//! started before it and cancelled after it. A loop that receives between two
//! ticks sleeps many times before the same deadline, and each time both may
//! set the processor's timer anew, which in a virtual machine is an exit to
//! the host. So the ring keeps such a deadline in a timer that it watches
//! itself, as the epoll backend does in one that its poll watches: see
//! [`alarm`](crate::alarm), whose rule decides here too which deadlines are
//! worth it. The ring's own timeouts have no slack, so this timer has none:
//! a deadline must not come later because it is kept.

use super::*;

#[cfg(all(target_pointer_width = "64", not(wavey_rt_scan)))]
use crate::alarm::Alarm;
#[cfg(not(all(target_pointer_width = "64", not(wavey_rt_scan))))]
use none::Alarm;

/// The alarm's name for the ring, the only poll it is used with.
const RING: RawFd = -1;

#[derive(Default)]
pub(super) struct Kept {
    alarm: Option<Box<Alarm>>,
    /// There is one, or none can be had.
    tried: bool,
    /// The deadline of the last wait. The timer is made when a second wait
    /// has the same: most loops that only send never need one.
    last: Option<Instant>,
    /// The wait that is about to start has no other end than the timer.
    pub(super) relied_on: bool,
}

impl Ring {
    /// Prepares a wait for one completion that is to end at `deadline`.
    /// `true`: the timer sees to that, and the wait needs no timeout.
    #[inline]
    fn keep(&mut self, now: Instant, deadline: Option<Instant>) -> bool {
        if !self.kept.tried {
            let again = deadline.is_some() && self.kept.last == deadline;
            self.kept.last = deadline;
            if !again {
                return false;
            }
            self.open_alarm();
        }
        if self.rx.alarm.is_none() {
            // Its poll has failed.
            self.kept.alarm = None;
        }
        let Some(alarm) = self.kept.alarm.as_mut() else {
            return false;
        };
        if std::mem::take(&mut self.rx.alarm_rang) {
            alarm.fired();
        }
        let (timeout, calls) = alarm.prepare(RING, now, deadline);
        self.other_syscalls += calls;
        deadline.is_some() && timeout.is_none()
    }

    #[cold]
    fn open_alarm(&mut self) {
        self.kept.tried = true;
        self.other_syscalls += 1;
        if let Ok(alarm) = Alarm::new(RING, |_| Ok(())) {
            self.rx.alarm = Some(alarm.timer());
            self.rx.has_alarm = true;
            self.rx.hk = true;
            self.kept.alarm = Some(Box::new(alarm.punctual()));
        }
    }

    /// After such a wait, prepared at `since`, which left `ready` completions.
    #[inline]
    fn kept(&mut self, since: Instant, ready: usize) -> usize {
        if let Some(alarm) = self.kept.alarm.as_mut() {
            if std::mem::take(&mut self.rx.alarm_rang) {
                alarm.fired();
            } else if ready != 0 {
                alarm.woken(since);
            }
        }
        ready
    }

    /// Before a wait that has nothing to do with the kept deadline: the timer
    /// is stopped. (It may have gone off by then, unheard: see
    /// [`Ring::wait_alone`].)
    fn forget_deadline(&mut self) {
        if let Some(alarm) = self.kept.alarm.as_mut() {
            if std::mem::take(&mut self.rx.alarm_rang) {
                alarm.fired();
            }
            if alarm.is_set() {
                let (_, calls) = alarm.prepare(RING, Instant::now(), None);
                self.other_syscalls += calls;
            }
        }
    }

    /// [`Ring::submit_and_wait`] on a ring that has the timer.
    // (Not inlined: a thread that wakes up finds its caches cold, and most
    // rings have none.)
    #[inline(never)]
    pub(super) fn wait_without_alarm(
        &mut self,
        min: u32,
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        self.forget_deadline();
        let since = timeout.map(|_| Instant::now());
        self.wait_alone(min, |ring, min, again| {
            let left = match (timeout, since) {
                (Some(t), Some(since)) if again => Some(t.saturating_sub(since.elapsed())),
                _ => timeout,
            };
            ring.submit_wait(min, left, 0)
        })
    }

    /// [`Ring::wait_timed`], which the timer does not end.
    fn wait_timed_alone(&mut self, min: u32, now: Instant, deadline: Instant) -> io::Result<usize> {
        self.wait_alone(min, |ring, min, again| {
            let now = if again { Instant::now() } else { now };
            ring.wait_timed(min, now, deadline)
        })
    }

    /// Does `wait`, for `min` completions, again if the timer, or the end of its
    /// poll, was one of those that ended it. The kernel hands over that the timer has gone off only as
    /// the next wait begins, and it does so also when the timer has been
    /// stopped or set anew in between. (With no time left `wait` does not
    /// sleep, and nothing new is found.)
    #[inline]
    fn wait_alone(
        &mut self,
        min: u32,
        mut wait: impl FnMut(&mut Self, u32, bool) -> io::Result<usize>,
    ) -> io::Result<usize> {
        let mut behind = self.alarms_behind(min);
        let mut again = false;
        loop {
            let watched = self.rx.alarm.is_some();
            let ready = wait(self, min.saturating_add(behind), again)?;
            let rang = std::mem::take(&mut self.rx.alarm_rang);
            if rang {
                if let Some(alarm) = self.kept.alarm.as_mut() {
                    alarm.fired();
                }
            }
            let now_behind = self.alarms_behind(min);
            let news = rang || now_behind != behind || watched != self.rx.alarm.is_some();
            if !news || ready >= min.saturating_add(now_behind) as usize {
                return Ok(ready);
            }
            behind = now_behind;
            again = true;
        }
    }

    /// The timer's completions that lie behind others in the queue, for a wait
    /// that counts more than one. (Those at its head are taken from it.)
    #[inline]
    fn alarms_behind(&mut self, min: u32) -> u32 {
        if min < 2 || !self.rx.has_alarm {
            return 0;
        }
        self.rx.alarms_queued()
    }

    /// Takes the timer's completions from the head of the queue: they are
    /// nothing to report. (One behind others is skipped when it is reached.)
    #[inline(always)]
    pub(super) fn skip_alarm(&mut self) {
        if self.rx.has_alarm
            && self.rx.refresh_tail() != 0
            && self.rx.head().user_data >> 56 == K_ALARM
        {
            self.skip_alarm_now();
        }
    }

    #[inline(never)]
    fn skip_alarm_now(&mut self) {
        while self.rx.refresh_tail() != 0 {
            let Cqe {
                user_data,
                res,
                flags,
            } = self.rx.head();
            if user_data >> 56 != K_ALARM {
                return;
            }
            self.rx.cq_head = self.rx.cq_head.wrapping_add(1);
            self.rx.cqes_reaped += 1;
            self.rx.alarm_fired(res, flags);
        }
    }

    /// Whether the timer has gone off, or cannot any more, since the wait that
    /// relies on it was prepared: such a wait must not sleep.
    #[inline]
    pub(super) fn alarm_is_over(&self) -> bool {
        self.rx.has_alarm && self.kept.relied_on && (self.rx.alarm_rang || self.rx.alarm.is_none())
    }

    /// Waits for one completion, or for the timer.
    #[inline(always)]
    fn wait_kept(&mut self) -> io::Result<usize> {
        self.kept.relied_on = true;
        let ready = self.submit_wait(1, None, 0);
        self.kept.relied_on = false;
        ready
    }

    pub(super) fn wait_until(&mut self, min: u32, deadline: Instant) -> io::Result<usize> {
        // Most waits of a deadline that is kept: nothing to set and nothing to
        // learn, so there is no need to know the time.
        if min == 1
            && !self.rx.alarm_rang
            && self.rx.alarm.is_some()
            && (self.kept.alarm.as_mut()).is_some_and(|a| a.keeps(deadline))
        {
            let ready = self.wait_kept()?;
            if ready != 0 || !(self.rx.alarm_rang || self.rx.alarm.is_none()) {
                return Ok(ready);
            }
            return self.rang_early(deadline);
        }
        self.wait_until_known(min, deadline)
    }

    /// The timer ended a wait for `deadline` with nothing to report. It may
    /// have rung for the deadline before this one, and rings a moment ahead of
    /// its own.
    fn rang_early(&mut self, deadline: Instant) -> io::Result<usize> {
        if let Some(alarm) = self.kept.alarm.as_mut() {
            if std::mem::take(&mut self.rx.alarm_rang) {
                alarm.fired();
            }
        }
        let now = Instant::now();
        if now < deadline {
            return self.wait_timed_alone(1, now, deadline);
        }
        Ok(0)
    }

    #[inline(never)]
    fn wait_until_known(&mut self, min: u32, deadline: Instant) -> io::Result<usize> {
        let now = Instant::now();
        if min != 1 {
            if min != 0 {
                self.forget_deadline();
            }
            return self.wait_timed_alone(min, now, deadline);
        }
        if !self.keep(now, Some(deadline)) {
            let ready = self.wait_timed_alone(1, now, deadline)?;
            return Ok(self.kept(now, ready));
        }
        let ready = self.wait_kept()?;
        let over = self.rx.alarm_rang || self.rx.alarm.is_none();
        let ready = self.kept(now, ready);
        if ready == 0 && over {
            return self.rang_early(deadline);
        }
        Ok(ready)
    }

    /// As [`Ring::submit_and_wait`]`(1, wait)`, with `wait` counted from `now`
    /// and kept in the timer if other waits have ended before the same time.
    /// (It may end early with nothing, as a wait may that a signal ends.)
    pub(crate) fn submit_and_wait_from(
        &mut self,
        now: Instant,
        wait: Option<Duration>,
    ) -> io::Result<usize> {
        let ready = if self.keep(now, wait.and_then(|w| now.checked_add(w))) {
            self.wait_kept()?
        } else {
            self.submit_wait_apart(1, wait, 0)?
        };
        Ok(self.kept(now, ready))
    }

    /// Queues the poll of the timer; there is room in the queue. It reports
    /// each time the timer goes off. (Nobody has to read the timer: to set it
    /// anew takes back that it has.)
    pub(super) fn push_alarm(&mut self, timer: RawFd) {
        self.tx.push_sqe(Sqe {
            opcode: sys::OP_POLL_ADD,
            flags: 0,
            ioprio: 0,
            fd: timer,
            off: 0,
            addr: 0,
            len: sys::POLL_ADD_MULTI,
            op_flags: libc::POLLIN as u32,
            user_data: ud(K_ALARM, 0, 0, 0),
            buf_group: 0,
            personality: 0,
            addr_len: 0,
            addr3: 0,
            pad2: 0,
        });
        self.rx.alarm_armed = true;
        self.rx.multishots += 1;
    }
}

impl RxState {
    /// The first completion of a queue that is not empty.
    #[inline(always)]
    fn head(&self) -> Cqe {
        debug_assert!(self.cq_tail != self.cq_head);
        // SAFETY: the index is masked into the array. (And the kernel has
        // published the entry, as the queue is not empty.)
        unsafe { *self.cqes.add((self.cq_head & self.cq_mask) as usize) }
    }

    #[cold]
    fn alarms_queued(&mut self) -> u32 {
        let ready = self.refresh_tail();
        let at = |k: u32| (self.cq_head.wrapping_add(k) & self.cq_mask) as usize;
        // SAFETY: the index is masked into the array, and the kernel has
        // published every entry before the tail.
        let of_alarm = |k: &u32| unsafe { (*self.cqes.add(at(*k))).user_data >> 56 == K_ALARM };
        (0..ready).filter(of_alarm).count() as u32
    }

    /// A completion of the timer's poll.
    pub(super) fn alarm_fired(&mut self, res: i32, flags: u32) {
        if flags & sys::CQE_F_MORE == 0 {
            // (Armed again by the next submit, and if the timer has gone off
            // by then the new poll reports it at once.)
            self.multishots = self.multishots.saturating_sub(1);
            self.alarm_armed = false;
            self.hk = true;
        }
        self.alarm_rang |= res >= 0;
        if res < 0 {
            // From now on every wait has its own timeout.
            self.alarm = None;
        }
    }
}

/// Where `alarm` is not built every wait has its own timeout.
#[cfg(not(all(target_pointer_width = "64", not(wavey_rt_scan))))]
mod none {
    use super::*;

    pub struct Alarm;

    impl Alarm {
        pub fn new(_: RawFd, _: impl FnOnce(&OwnedFd) -> io::Result<()>) -> io::Result<Self> {
            Err(io::ErrorKind::Unsupported.into())
        }
        pub fn punctual(self) -> Self {
            self
        }
        pub fn timer(&self) -> RawFd {
            -1
        }
        pub fn prepare(
            &mut self,
            _: RawFd,
            now: Instant,
            deadline: Option<Instant>,
        ) -> (Option<Duration>, u64) {
            (deadline.map(|d| d.saturating_duration_since(now)), 0)
        }
        pub fn is_set(&self) -> bool {
            false
        }
        pub fn keeps(&mut self, _: Instant) -> bool {
            false
        }
        pub fn fired(&mut self) {}
        pub fn woken(&mut self, _: Instant) {}
    }
}

#[cfg(all(test, target_pointer_width = "64", not(wavey_rt_scan)))]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    const MS: Duration = Duration::from_millis(1);

    fn ring() -> Option<(Ring, Waker)> {
        if let Err(e) = probe() {
            eprintln!("SKIP: {e}");
            return None;
        }
        let mut ring = Ring::new(&Config::default()).unwrap();
        let waker = ring.waker().unwrap();
        ring.submit().unwrap();
        Some((ring, waker))
    }

    /// One sleep until `end`. Returns whether a wake ended it.
    fn one(ring: &mut Ring, end: Option<Instant>) -> bool {
        match end {
            Some(end) => ring.submit_and_wait_until(1, end),
            None => ring.submit_and_wait(1, None),
        }
        .unwrap();
        let mut woken = false;
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            assert!(matches!(ev, Event::Wake), "{ev:?}");
            woken = true;
        }
        woken
    }

    /// Sleeps before one deadline, each ended by a wake, until the timer is
    /// set for it. `false`: too busy a machine.
    fn set_for(ring: &mut Ring, waker: &Waker, end: Instant) -> bool {
        while !ring.kept.alarm.as_ref().is_some_and(|a| a.is_set()) {
            if Instant::now() > end {
                eprintln!("SKIP: too busy a machine");
                return false;
            }
            let waker = waker.clone();
            let t = std::thread::spawn(move || {
                std::thread::sleep(MS);
                waker.wake();
            });
            one(ring, Some(end));
            t.join().unwrap();
        }
        true
    }

    /// Sleeps that a waker ends, again and again before one deadline: the
    /// timer is set once for them all, and ends the last one in time.
    #[test]
    fn a_deadline_that_sleeps_share_is_set_once_and_kept() {
        let Some((mut ring, waker)) = ring() else {
            return;
        };
        for round in 1..=3 {
            let before = ring.other_syscalls;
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
                wakes += u32::from(one(&mut ring, Some(end)));
            }
            ticker.join().unwrap();
            assert!(wakes >= 1);
            // (A machine that is busy elsewhere may bring the wakes together,
            // and too few sleeps are not worth the timer.)
            // Besides, the timer may have to be stopped first: it is still set
            // for a sleep below that a wake ended. And it is made in round 1.
            let calls = ring.other_syscalls - before - u64::from(round == 1);
            if wakes >= 8 {
                assert!((1..=2).contains(&calls), "round {round}: {calls} calls");
            }
            // Whatever the wakes left behind.
            while one(&mut ring, Some(Instant::now() + 2 * MS)) {}
        }
    }

    /// A timer that is still set for a deadline that no longer holds ends no
    /// sleep, and one that went off unseen keeps none from ending.
    #[test]
    fn a_kept_deadline_that_changes_ends_no_later_sleep_too_soon() {
        let Some((mut ring, waker)) = ring() else {
            return;
        };
        let soon = Instant::now() + 40 * MS;
        if !set_for(&mut ring, &waker, soon) {
            return;
        }
        // Set for `soon`. Now a later one.
        while one(&mut ring, Some(Instant::now() + MS)) {}
        let from = Instant::now();
        let later = from + 150 * MS;
        while !one(&mut ring, Some(later)) && Instant::now() < later {
            assert!(from.elapsed() < Duration::from_secs(20));
        }
        // And none at all: only the waker ends it.
        let t = std::thread::spawn(move || {
            std::thread::sleep(50 * MS);
            waker.wake();
        });
        let from = Instant::now();
        while !one(&mut ring, None) {}
        assert!(from.elapsed() >= 40 * MS);
        t.join().unwrap();
        // The poll of the timer does not keep the ring from ending.
        ring.shutdown().unwrap();
    }

    /// The timer rings after a wait was prepared and before it sleeps, and the
    /// completion is taken by then (as any enter in between may do): the wait
    /// has no other end, so it must not sleep.
    #[test]
    fn a_timer_that_rings_before_the_sleep_ends_the_wait() {
        let Some((mut ring, waker)) = ring() else {
            return;
        };
        let end = Instant::now() + 40 * MS;
        if !set_for(&mut ring, &waker, end) {
            return;
        }
        assert!(ring.keep(Instant::now(), Some(end)) || Instant::now() >= end);
        std::thread::sleep(60 * MS);
        ring.submit_wait(0, None, 0).unwrap();
        assert!(ring.rx.alarm_rang, "taken before the wait");
        // (Ends the test where the wait does sleep.)
        let late = std::thread::spawn(move || {
            std::thread::sleep(1000 * MS);
            waker.wake();
        });
        let from = Instant::now();
        assert_eq!(ring.wait_kept().unwrap(), 0);
        assert!(from.elapsed() < 500 * MS, "slept past the deadline");
        late.join().unwrap();
    }

    /// A timer that goes off during a quiet wait neither ends it nor counts
    /// among what it brought.
    #[test]
    fn a_quiet_wait_does_not_count_the_timer() {
        let Some((mut ring, waker)) = ring() else {
            return;
        };
        // (The first quiet waits after a wake may end early, with a timer or
        // without. One has to last from before the timer to well after it.)
        let mut outlasted = false;
        for _ in 0..10 {
            let end = Instant::now() + 60 * MS;
            if !set_for(&mut ring, &waker, end) {
                return;
            }
            while Instant::now() < end + 20 * MS {
                let from = Instant::now();
                let quiet = ring.quiet_waits();
                assert_eq!(ring.submit_and_wait_quiet(100 * MS).unwrap(), 0);
                if ring.quiet_waits() == quiet {
                    eprintln!("SKIP: no quiet waits here");
                    return;
                }
                outlasted |= from < end && Instant::now() > end + 20 * MS;
            }
            // The next deadline is met as ever.
            let next = Instant::now() + 5 * MS;
            while Instant::now() < next {
                assert!(!one(&mut ring, Some(next)));
            }
            assert!(next.elapsed() < Duration::from_secs(5));
            if outlasted {
                return;
            }
        }
        panic!("the timer ended every quiet wait");
    }

    /// Wakes the ring in so long, from another thread.
    fn wake_in(waker: &Waker, after: Duration) -> std::thread::JoinHandle<()> {
        let waker = waker.clone();
        std::thread::spawn(move || {
            std::thread::sleep(after);
            waker.wake();
        })
    }

    /// How many events the ring has to report.
    fn events(ring: &mut Ring) -> usize {
        let mut n = 0;
        let mut cq = ring.completions();
        while cq.next().is_some() {
            n += 1;
        }
        n
    }

    /// Waits that name no deadline, or one and more than one completion, have
    /// nothing to do with the timer: it does not end them, not even with
    /// nothing to report. (Each is one wait: a caller need not ask twice.)
    #[test]
    fn a_timer_left_set_ends_no_other_wait() {
        for timed in [false, true] {
            let Some((mut ring, waker)) = ring() else {
                return;
            };
            let end = Instant::now() + 60 * MS;
            if !set_for(&mut ring, &waker, end) {
                return;
            }
            events(&mut ring);
            assert_eq!(ring.ready(), 0);
            let t = wake_in(&waker, 120 * MS);
            let from = Instant::now();
            if timed {
                // One wake is not two completions, nor is it with the timer.
                let until = from + 200 * MS;
                ring.submit_and_wait_until(2, until).unwrap();
                assert!(Instant::now() >= until, "after {:?}", from.elapsed());
            } else {
                let ready = ring.submit_and_wait(1, None).unwrap();
                assert!(from.elapsed() >= 100 * MS, "after {:?}", from.elapsed());
                assert_eq!(ready, 1);
            }
            assert_eq!(events(&mut ring), 1);
            t.join().unwrap();
        }
    }

    /// The same with a timer that has gone off before the wait, while the
    /// thread was busy elsewhere: the ring hears of it only as the wait begins.
    #[test]
    fn a_timer_that_went_off_unheard_ends_no_other_wait() {
        const LIMIT: Duration = Duration::from_millis(200);
        type Wait = fn(&mut Ring) -> io::Result<usize>;
        let until_two: Wait = |r| r.submit_and_wait_until(2, Instant::now() + LIMIT);
        // What is waited for; whether a wake lies in the queue by then, so that
        // the timer's completion comes behind it.
        let waits: [(&str, bool, bool, Wait); 6] = [
            ("one", false, false, |r| r.submit_and_wait(1, None)),
            ("one, timeout", false, false, |r| {
                r.submit_and_wait(1, Some(LIMIT))
            }),
            ("two, timeout", true, false, |r| {
                r.submit_and_wait(2, Some(LIMIT))
            }),
            ("two, deadline", true, false, until_two),
            ("two, timeout, one there", true, true, |r| {
                r.submit_and_wait(2, Some(LIMIT))
            }),
            ("two, deadline, one there", true, true, until_two),
        ];
        for (what, two, there, wait) in waits {
            let Some((mut ring, waker)) = ring() else {
                return;
            };
            let old = Instant::now() + 40 * MS;
            if !set_for(&mut ring, &waker, old) {
                return;
            }
            events(&mut ring);
            if there {
                waker.wake();
                assert!(ring.enter(0, 1, None) >= 0);
                assert_eq!(ring.rx.refresh_tail(), 1, "{what}");
            }
            std::thread::sleep(old.saturating_duration_since(Instant::now()) + 20 * MS);
            assert!(!ring.rx.alarm_rang, "{what}: heard of already");
            let from = Instant::now();
            // (One wake is never two completions: those waits last.)
            let wake = (!there).then(|| wake_in(&waker, 60 * MS));
            let ready = wait(&mut ring).unwrap();
            let took = from.elapsed();
            let least = if two { LIMIT } else { 50 * MS };
            assert!(took >= least, "{what}: {ready} after {took:?}");
            assert_eq!(events(&mut ring), 1, "{what}");
            if let Some(wake) = wake {
                wake.join().unwrap();
            }
        }
    }

    /// The timer rang for a deadline that nobody waited for, and the ring
    /// comes upon that as it starts to wait for the next one.
    #[test]
    fn a_ring_for_an_older_deadline_does_not_end_the_wait_for_the_next() {
        let Some((mut ring, waker)) = ring() else {
            return;
        };
        let old = Instant::now() + 40 * MS;
        if !set_for(&mut ring, &waker, old) {
            return;
        }
        std::thread::sleep(60 * MS);
        // (An enter of the ring's own, which looks at no completions.)
        assert_eq!(ring.enter(0, 0, None), 0);
        assert!(!ring.rx.alarm_rang);
        let next = Instant::now() + 80 * MS;
        assert_eq!(ring.submit_and_wait_until(1, next).unwrap(), 0);
        assert!(Instant::now() >= next, "the old one ended it");
    }

    /// The timer has no slack, however much the thread has: the ring's own
    /// timeouts have none either.
    #[test]
    fn a_kept_deadline_has_no_slack() {
        // SAFETY: the call takes a number.
        let slack = |ns: libc::c_ulong| unsafe { libc::prctl(29, ns) }; // PR_SET_TIMERSLACK
        let Some((mut ring, waker)) = ring() else {
            return;
        };
        // (The test has this thread to itself, and the other one starts with
        // the slack of this one.)
        let done = Arc::new(AtomicBool::new(false));
        let ticker = std::thread::spawn({
            let done = done.clone();
            move || {
                while !done.load(Ordering::Relaxed) {
                    std::thread::sleep(MS);
                    waker.wake();
                }
            }
        });
        assert_eq!(slack(2_000_000_000), 0);
        let end = Instant::now() + 300 * MS;
        let mut set = false;
        while !set && Instant::now() < end {
            one(&mut ring, Some(end));
            set = ring.kept.alarm.as_ref().is_some_and(|a| a.is_set());
        }
        done.store(true, Ordering::Relaxed);
        ticker.join().unwrap();
        if !set {
            return eprintln!("SKIP: too busy a machine");
        }
        while one(&mut ring, Some(end)) {}
        let now = Instant::now();
        assert!(now >= end, "ended early with nothing");
        assert!(now < end + 1000 * MS, "{:?} late", now - end);
    }

    /// Queues a request that ends the timer's poll with an error.
    fn cancel_poll(ring: &mut Ring) {
        ring.tx.push_sqe(Sqe {
            opcode: sys::OP_ASYNC_CANCEL,
            flags: sys::IOSQE_CQE_SKIP_SUCCESS,
            ioprio: 0,
            fd: -1,
            off: 0,
            addr: ud(K_ALARM, 0, 0, 0),
            len: 0,
            op_flags: 0,
            user_data: ud(K_INTERNAL, 0, 0, 1),
            buf_group: 0,
            personality: 0,
            addr_len: 0,
            addr3: 0,
            pad2: 0,
        });
    }

    /// The poll fails under a wait that relies on it, in one more wait for a
    /// deadline that is kept already: that wait ends no earlier either.
    #[test]
    fn a_poll_that_fails_under_a_wait_does_not_end_it() {
        let Some((mut ring, waker)) = ring() else {
            return;
        };
        let end = Instant::now() + 200 * MS;
        while !(ring.kept.alarm.as_mut()).is_some_and(|a| a.keeps(end)) {
            if Instant::now() > end {
                return eprintln!("SKIP: too busy a machine");
            }
            let t = wake_in(&waker, MS);
            one(&mut ring, Some(end));
            t.join().unwrap();
        }
        events(&mut ring);
        // It leaves with the wait.
        cancel_poll(&mut ring);
        // (Ends the test where the wait relies on a poll that is not there.)
        let late = wake_in(&waker, 1500 * MS);
        assert_eq!(ring.submit_and_wait_until(1, end).unwrap(), 0);
        let now = Instant::now();
        assert!(now >= end, "ended {:?} early", end - now);
        assert!(now < end + 500 * MS, "the deadline was missed");
        // (And the wait did go that way.)
        assert!(!ring.rx.alarm_armed);
        late.join().unwrap();
    }

    /// The same in a wait that has nothing to do with the timer.
    #[test]
    fn a_poll_that_fails_ends_no_other_wait() {
        for timed in [false, true] {
            let Some((mut ring, waker)) = ring() else {
                return;
            };
            if !set_for(&mut ring, &waker, Instant::now() + 60 * MS) {
                return;
            }
            events(&mut ring);
            cancel_poll(&mut ring);
            let from = Instant::now();
            let wake = wake_in(&waker, 100 * MS);
            if timed {
                ring.submit_and_wait(2, Some(200 * MS)).unwrap();
            } else {
                assert_eq!(ring.submit_and_wait(1, None).unwrap(), 1);
            }
            let least = if timed { 200 * MS } else { 90 * MS };
            assert!(from.elapsed() >= least, "after {:?}", from.elapsed());
            assert_eq!(events(&mut ring), 1);
            assert!(ring.rx.alarm.is_none(), "the poll has failed");
            wake.join().unwrap();
        }
    }

    /// The kernel may end the timer's poll. If the timer was ready, the poll is
    /// armed again and the next deadline is met; if it failed, every wait has
    /// its own timeout from then on.
    #[test]
    fn the_timer_outlives_its_poll() {
        for failed in [false, true] {
            let Some((mut ring, waker)) = ring() else {
                return;
            };
            let end = Instant::now() + 60 * MS;
            if !set_for(&mut ring, &waker, end) {
                return;
            }
            events(&mut ring);
            cancel_poll(&mut ring);
            assert_eq!(ring.enter(1, 0, None), 1);
            ring.enter(0, 1, Some(100 * MS));
            assert_eq!(ring.rx.refresh_tail(), 1, "the poll was cancelled");
            if !failed {
                // In place of that: it ended with the timer ready.
                ring.rx.cq_head = ring.rx.cq_head.wrapping_add(1);
                ring.rx.alarm_fired(libc::POLLIN.into(), 0);
            }
            // (Ends the test where a wait relies on a poll that is not there.)
            let late = wake_in(&waker, 1500 * MS);
            for k in 1..=3 {
                let end = Instant::now() + 60 * MS;
                assert_eq!(ring.submit_and_wait_until(1, end).unwrap(), 0);
                let now = Instant::now();
                assert!(now >= end, "deadline {k} ended early");
                assert!(now < end + 500 * MS, "deadline {k} was missed");
            }
            assert_eq!(ring.kept.alarm.is_none(), failed);
            assert_eq!(ring.rx.alarm_armed, !failed);
            late.join().unwrap();
        }
    }
}
