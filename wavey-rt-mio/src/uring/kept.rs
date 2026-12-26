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
    pub(super) fn open_alarm(&mut self) {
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
        self.heard();
        if let Some(alarm) = self.kept.alarm.as_mut().filter(|a| a.is_set()) {
            let (_, calls) = alarm.prepare(RING, Instant::now(), None);
            self.other_syscalls += calls;
        }
    }

    /// Whether the timer has gone off since this was last asked.
    #[inline]
    fn heard(&mut self) -> bool {
        let rang = std::mem::take(&mut self.rx.alarm_rang);
        if rang {
            if let Some(alarm) = self.kept.alarm.as_mut() {
                alarm.fired();
            }
        }
        rang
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
        if !self.rx.has_alarm {
            return self.wait_timed(min, now, deadline);
        }
        self.wait_alone(min, |ring, min, again| {
            let now = if again { Instant::now() } else { now };
            ring.wait_timed(min, now, deadline)
        })
    }

    /// Does `wait`, for `min` completions, again if it would not have ended
    /// without the timer, or without the end of the timer's poll. The kernel
    /// hands over that the timer has gone off only as the next wait begins, and
    /// it does so also when the timer has been stopped or set anew in between.
    fn wait_alone(
        &mut self,
        min: u32,
        mut wait: impl FnMut(&mut Self, u32, bool) -> io::Result<usize>,
    ) -> io::Result<usize> {
        let mut behind = self.alarms_behind(min);
        let mut again = false;
        loop {
            self.heard();
            let (head, asked) = (self.rx.cq_head, min.saturating_add(behind));
            wait(self, asked, again)?;
            behind = self.alarms_behind(min);
            let ready = self.ready();
            let all = ready + self.rx.cq_head.wrapping_sub(head) as usize;
            // With less than it asked for, the wait was ended by its timeout or
            // by a signal. (The kernel does not say which when anything lies in
            // the queue.)
            if all < asked as usize || ready >= min.saturating_add(behind) as usize {
                self.heard();
                return Ok(ready);
            }
            again = true;
        }
    }

    /// Takes the timer's completions from the head of the queue, and counts
    /// those that lie behind others, for a wait that asks for more than one.
    #[inline]
    fn alarms_behind(&mut self, min: u32) -> u32 {
        self.skip_alarm();
        if min < 2 {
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

    /// The timer's completions in the queue, as far as it has been looked at.
    #[cold]
    pub(super) fn alarms_queued(&self) -> u32 {
        let ready = self.cq_tail.wrapping_sub(self.cq_head);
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
    use super::super::arming::wait_for;
    use super::*;
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, AtomicU32};

    const MS: Duration = Duration::from_millis(1);

    fn ring() -> Option<(Ring, Waker)> {
        ring_with(&Config::default())
    }

    /// Where the kernel posts completions only inside an enter of the ring's
    /// thread, and where it does so at any time.
    fn both() -> [Config; 2] {
        [true, false].map(|defer_taskrun| Config {
            defer_taskrun,
            ..Config::default()
        })
    }

    fn ring_with(cfg: &Config) -> Option<(Ring, Waker)> {
        if let Err(e) = probe() {
            eprintln!("SKIP: {e}");
            return None;
        }
        let mut ring = Ring::new(cfg).unwrap();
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
    /// kept for it. Returns the deadline, `within` from now or more, and at
    /// least half of that is left: a busy machine gets a later one. Nothing is
    /// left to report. (There, a wake comes now and then after the sleep that it
    /// was to end.)
    fn set_within(ring: &mut Ring, waker: &Waker, mut within: Duration) -> Option<Instant> {
        let from = Instant::now();
        while from.elapsed() < Duration::from_secs(60) {
            let end = Instant::now() + within;
            while Instant::now() + within / 2 < end {
                if (ring.kept.alarm.as_mut()).is_some_and(|a| a.keeps(end)) {
                    events(ring);
                    return Some(end);
                }
                let t = wake_in(waker, MS);
                one(ring, Some(end));
                t.join().unwrap();
            }
            within *= 2;
        }
        eprintln!("SKIP: too busy a machine");
        None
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
            // (A machine that is busy elsewhere may bring the wakes together,
            // and too few sleeps are not worth the timer.)
            // Besides, the timer may have to be stopped first: it is still set
            // for a sleep below that a wake ended. And it is made in round 1.
            let calls = ring.other_syscalls - before - u64::from(round == 1);
            if wakes >= 8 {
                assert!((1..=2).contains(&calls), "round {round}: {calls} calls");
            }
            // Whatever the wakes left behind. (That may be all of them.)
            while one(&mut ring, Some(Instant::now() + 2 * MS)) {
                wakes += 1;
            }
            assert!(wakes >= 1);
        }
    }

    /// A wait that relies on the timer does not sleep over the rest of a train,
    /// and what is sent out of the caller's memory meanwhile leaves with it.
    #[test]
    fn a_kept_deadline_does_not_sleep_over_a_train() {
        let Some((mut ring, waker)) = ring() else {
            return;
        };
        let Some(end) = set_within(&mut ring, &waker, 1_000 * MS) else {
            return;
        };
        let bind = || std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let (peer, sock) = (bind(), bind());
        let to = peer.local_addr().unwrap();
        peer.set_read_timeout(Some(5_000 * MS)).unwrap();
        let id = ring.register_socket(&sock, 0).unwrap();
        if !ring.arm_recv_trains(id, &sock).unwrap() {
            eprintln!("SKIP: no trains on this kernel");
            return;
        }
        ring.submit().unwrap();
        // One send of 400 bytes: four datagrams that arrive as one message.
        let seg: libc::c_int = 100;
        let (fd, value) = (peer.as_raw_fd(), (&raw const seg).cast());
        // SAFETY: plain setsockopt with a live int.
        let rc = unsafe { libc::setsockopt(fd, sys::SOL_UDP, sys::UDP_SEGMENT, value, 4) };
        assert_eq!(rc, 0);
        peer.send_to(&[7; 400], sock.local_addr().unwrap()).unwrap();
        let block = [9; 1_000];
        for left in (0..4).rev() {
            let kept = ring.kept.alarm.as_mut().unwrap().keeps(end);
            if Instant::now() > end - 200 * MS {
                eprintln!("SKIP: too busy a machine");
                return;
            }
            assert!(kept, "the timer is not set for this deadline");
            // SAFETY: `block` never changes and is sent by the wait below.
            unsafe { ring.push_in_place(id, to, &block, 500) }.unwrap();
            assert_eq!(ring.submit_and_wait_until(1, end).unwrap(), 1);
            assert!(Instant::now() < end, "slept with {left} and one left");
            assert_eq!((ring.pending_sqes(), ring.tx.lent.len()), (0, 0));
            match ring.completions().next() {
                Some(Event::Recv { data, .. }) => assert_eq!(data, [7; 100]),
                e => panic!("{e:?}"),
            }
            assert_eq!(ring.ready(), usize::from(left != 0));
        }
        assert_eq!(ring.trains(), (1, 4));
        // Now there is nothing left, and it sleeps until the deadline.
        assert_eq!(ring.submit_and_wait_until(1, end).unwrap(), 0);
        assert!(Instant::now() >= end);
        for _ in 0..8 {
            assert_eq!(peer.recv(&mut [0; 2_048]).unwrap(), 500);
        }
    }

    /// A timer that is still set for a deadline that no longer holds ends no
    /// sleep, and one that went off unseen keeps none from ending.
    #[test]
    fn a_kept_deadline_that_changes_ends_no_later_sleep_too_soon() {
        let Some((mut ring, waker)) = ring() else {
            return;
        };
        let Some(_soon) = set_within(&mut ring, &waker, 40 * MS) else {
            return;
        };
        // Set for that. Now a later one.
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
        let Some(end) = set_within(&mut ring, &waker, 40 * MS) else {
            return;
        };
        assert!(ring.keep(Instant::now(), Some(end)) || Instant::now() >= end);
        std::thread::sleep(rest(end) + 20 * MS);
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
            let Some(end) = set_within(&mut ring, &waker, 60 * MS) else {
                return;
            };
            while Instant::now() < end + 20 * MS {
                let from = Instant::now();
                let quiet = ring.quiet_waits();
                let long = rest(end) + 50 * MS;
                assert_eq!(ring.submit_and_wait_quiet(long).unwrap(), 0);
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

    /// How many events the ring has to report, those included that the kernel
    /// has yet to hand over.
    fn events(ring: &mut Ring) -> usize {
        assert!(ring.enter(0, 0, None) >= 0);
        let mut n = 0;
        let mut cq = ring.completions();
        while cq.next().is_some() {
            n += 1;
        }
        n
    }

    /// How long until then.
    fn rest(until: Instant) -> Duration {
        until.saturating_duration_since(Instant::now())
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
            let Some(end) = set_within(&mut ring, &waker, 60 * MS) else {
                return;
            };
            assert_eq!(ring.ready(), 0);
            let long = rest(end) + 60 * MS;
            let from = Instant::now();
            let t = wake_in(&waker, long);
            if timed {
                // One wake is not two completions, nor is it with the timer.
                let until = from + long + 80 * MS;
                ring.submit_and_wait_until(2, until).unwrap();
                assert!(Instant::now() >= until, "after {:?}", from.elapsed());
            } else {
                let ready = ring.submit_and_wait(1, None).unwrap();
                assert!(from.elapsed() >= long, "after {:?}", from.elapsed());
                assert_eq!(ready, 1);
            }
            t.join().unwrap();
            // (On a busy machine the wake may come after the wait.)
            assert_eq!(events(&mut ring), 1);
        }
    }

    /// The same with a timer that has gone off before the wait, while the
    /// thread was busy elsewhere: the ring hears of it only as the wait begins.
    #[test]
    fn a_timer_that_went_off_unheard_ends_no_other_wait() {
        const LIMIT: Duration = Duration::from_millis(200);
        type Wait = fn(&mut Ring) -> io::Result<usize>;
        let one_in_time: Wait = |r| r.submit_and_wait(1, Some(50 * LIMIT));
        let two_in_time: Wait = |r| r.submit_and_wait(2, Some(LIMIT));
        let two_until: Wait = |r| r.submit_and_wait_until(2, Instant::now() + LIMIT);
        // What is waited for; whether a wake lies in the queue by then, so that
        // the timer's completion comes behind it.
        let waits: [(&str, bool, bool, Wait); 6] = [
            ("one", false, false, |r| r.submit_and_wait(1, None)),
            ("one, timeout", false, false, one_in_time),
            ("two, timeout", true, false, two_in_time),
            ("two, deadline", true, false, two_until),
            ("two, timeout, one there", true, true, two_in_time),
            ("two, deadline, one there", true, true, two_until),
        ];
        let each = both().map(|cfg| waits.map(|w| (cfg.clone(), w)));
        for (cfg, (what, two, there, wait)) in each.into_iter().flatten() {
            let what = format!("{what}, {}", cfg.defer_taskrun);
            let Some((mut ring, waker)) = ring_with(&cfg) else {
                return;
            };
            let Some(old) = went_off_unheard(&mut ring, &waker, there) else {
                return;
            };
            assert!(Instant::now() > old && !ring.rx.alarm_rang, "{what}");
            let from = Instant::now();
            // (One wake is never two completions: those waits last.)
            let wake = (!there).then(|| wake_in(&waker, 60 * MS));
            let ready = wait(&mut ring).unwrap();
            let took = from.elapsed();
            let least = if two { LIMIT } else { 60 * MS };
            assert!(took >= least, "{what}: {ready} after {took:?}");
            if let Some(wake) = wake {
                wake.join().unwrap();
            }
            assert_eq!(events(&mut ring), 1, "{what}");
        }
    }

    /// A wait that goes on after an old timer has the rest of its time, not all
    /// of it again.
    #[test]
    fn a_wait_that_goes_on_is_not_longer() {
        let (limit, old) = (200 * MS, 60 * MS);
        for cfg in both() {
            for min in [1, 2] {
                let Some((mut ring, _waker)) = ring_with(&cfg) else {
                    return;
                };
                ring.open_alarm();
                ring.submit().unwrap();
                ring.waits = Default::default();
                let from = Instant::now();
                set_off(&ring, old);
                assert_eq!(ring.submit_and_wait(min, Some(limit)).unwrap(), 0);
                assert!(from.elapsed() >= limit);
                // (On a busy machine the timer may ring as the time ends.)
                if ring.waits.total > limit {
                    assert!(ring.waits.last <= limit - old, "{:?}", ring.waits);
                }
            }
        }
    }

    /// Lets the timer go off with nobody looking, `there`: behind a wake that
    /// lies in the queue. Returns the deadline that it was set for.
    fn went_off_unheard(ring: &mut Ring, waker: &Waker, there: bool) -> Option<Instant> {
        let mut within = 40 * MS;
        loop {
            let old = set_within(ring, waker, within)?;
            if there {
                waker.wake();
                assert!(ring.enter(0, 1, None) >= 0);
            }
            // (If not, that enter may have found the timer.)
            if Instant::now() < old {
                assert_eq!(ring.rx.refresh_tail(), u32::from(there));
                std::thread::sleep(rest(old) + 20 * MS);
                return Some(old);
            }
            events(ring);
            within *= 2;
        }
    }

    /// Two sockets, armed, and what sends to each.
    fn sockets(ring: &mut Ring) -> [(UdpSocket, UdpSocket); 2] {
        [0, 1].map(|k| {
            let [to, from] = [(); 2].map(|()| UdpSocket::bind("127.0.0.1:0").unwrap());
            to.connect(from.local_addr().unwrap()).unwrap();
            from.connect(to.local_addr().unwrap()).unwrap();
            let id = ring.register_socket(&to, k).unwrap();
            ring.arm_recv(id).unwrap();
            (to, from)
        })
    }

    /// The caller has taken what lay before the timer's completion and no more:
    /// that is taken from the queue then, and a wait for two waits for two.
    #[test]
    fn a_timer_at_the_head_of_the_queue_is_not_waited_for() {
        let waits: [fn(&mut Ring) -> io::Result<usize>; 3] = [
            |r| wait_for(r, 2),
            |r| r.submit_and_wait(2, Some(20_000 * MS)),
            |r| r.submit_and_wait_until(2, Instant::now() + 20_000 * MS),
        ];
        let each = both().map(|cfg| waits.map(|w| (cfg.clone(), w)));
        for (k, (cfg, wait)) in each.into_iter().flatten().enumerate() {
            let Some((mut ring, waker)) = ring_with(&cfg) else {
                return;
            };
            let socks = sockets(&mut ring);
            if went_off_unheard(&mut ring, &waker, true).is_none() {
                return;
            }
            assert!(ring.enter(0, 0, None) >= 0);
            assert_eq!(ring.rx.refresh_tail(), 2, "a wake and the timer");
            assert!(matches!(ring.completions().next(), Some(Event::Wake)));
            let done = Arc::new(AtomicBool::new(false));
            let sender = std::thread::spawn({
                let done = done.clone();
                move || {
                    std::thread::sleep(20 * MS);
                    socks
                        .iter()
                        .for_each(|(_, s)| assert!(s.send(b"x").is_ok()));
                    // (Ends the test where the wait does not end.)
                    let sent = Instant::now();
                    while !done.load(Ordering::Relaxed) && sent.elapsed() < 10_000 * MS {
                        std::thread::sleep(MS);
                    }
                    waker.wake();
                    sent.elapsed()
                }
            });
            assert!(wait(&mut ring).unwrap() >= 2);
            done.store(true, Ordering::Relaxed);
            let took = sender.join().unwrap();
            assert!(took < 5_000 * MS, "wait {k} asked for one more");
        }
    }

    /// One signal ends a wait, also one that has the timer's completion, one
    /// without a timeout, and one that has a part of what it waits for.
    #[test]
    fn a_signal_ends_a_wait_that_an_old_timer_did_not() {
        extern "C" {
            fn signal(sig: i32, handler: usize) -> usize;
            fn pthread_self() -> usize;
            fn pthread_kill(thread: usize, sig: i32) -> i32;
        }
        extern "C" fn nothing(_: i32) {}
        const SIGUSR1: i32 = 10;
        let handler: extern "C" fn(i32) = nothing;
        // SAFETY: a handler that does nothing, for a signal nobody else uses.
        unsafe { signal(SIGUSR1, handler as usize) };
        let long = Some(20_000 * MS);
        let waits = [
            (1, long, 0),
            (2, long, 0),
            (2, long, 1),
            (1, None, 0),
            (3, None, 2),
        ];
        let each = both().map(|cfg| waits.map(|w| (cfg.clone(), w)));
        for (cfg, (min, timeout, there)) in each.into_iter().flatten() {
            let Some((mut ring, waker)) = ring_with(&cfg) else {
                return;
            };
            let socks = sockets(&mut ring);
            if went_off_unheard(&mut ring, &waker, false).is_none() {
                return;
            }
            for (_, from) in &socks[..there] {
                from.send(b"x").unwrap();
            }
            if timeout.is_none() {
                // (What is not in the queue yet would end the wait: it is more
                // than there was.)
                assert!(ring.enter(0, 0, None) >= 0);
                assert!(ring.rx.refresh_tail() >= there as u32);
            }
            // SAFETY: this thread waits below until the other one has ended.
            let me = unsafe { pthread_self() };
            let task = std::fs::read_link("/proc/thread-self").unwrap();
            let stat = std::path::Path::new("/proc").join(task).join("stat");
            let asleep = move || {
                let stat = std::fs::read_to_string(&stat).unwrap();
                stat.rsplit(')')
                    .next()
                    .unwrap()
                    .trim_start()
                    .starts_with('S')
            };
            let step = Arc::new(AtomicU32::new(0));
            let other = std::thread::spawn({
                let step = step.clone();
                move || {
                    // Until it has slept in the wait for a while.
                    let mut seen = 0;
                    while seen < 20 {
                        std::thread::sleep(MS);
                        if step.load(Ordering::SeqCst) == 2 {
                            return false; // it did not even wait
                        }
                        let waits = step.load(Ordering::SeqCst) == 1 && asleep();
                        seen = if waits { seen + 1 } else { 0 };
                    }
                    // SAFETY: the thread is there, see above.
                    assert_eq!(unsafe { pthread_kill(me, SIGUSR1) }, 0);
                    let sent = Instant::now();
                    while step.load(Ordering::SeqCst) == 1 && sent.elapsed() < 5_000 * MS {
                        std::thread::sleep(MS);
                    }
                    let ended = step.load(Ordering::SeqCst) == 2;
                    // (Ends the test where the signal does not.)
                    for k in 0..6 {
                        socks[k % 2].1.send(b"x").unwrap();
                        std::thread::sleep(MS);
                    }
                    ended
                }
            });
            step.store(1, Ordering::SeqCst);
            let ready = ring.submit_and_wait(min, timeout).unwrap();
            step.store(2, Ordering::SeqCst);
            assert!(
                other.join().unwrap(),
                "the signal did not end a wait for {min}, {timeout:?}, {cfg:?}"
            );
            assert_eq!(ready, there);
        }
    }

    /// Lets the ring's timer go off after so long, whatever the ring knows of
    /// it: as if an old deadline had been set.
    fn set_off(ring: &Ring, after: Duration) {
        let alarm = ring.kept.alarm.as_ref().expect("the timer");
        assert!(alarm.set(after.max(Duration::from_nanos(1))));
    }

    /// Waits for 1 to 4 datagrams of which some are there and some come later,
    /// with an old timer that goes off before, during or after them, and now
    /// and then with the rest of a train at hand. None ends too soon, and none
    /// sleeps on once it has what it waits for. (But for one: a wait for several
    /// with a timeout may use it up where the kernel counts wake-ups.)
    #[test]
    fn any_wait_lasts_as_long_as_it_should() {
        const LONG: Duration = Duration::from_secs(20);
        let seeds = std::env::var("WAVEY_RT_SEEDS").map_or(12, |s| s.parse().unwrap());
        for seed in 0..seeds {
            let mut x = (seed + 1u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut rnd = move |n: u64| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 8) % n
            };
            let cfg = Config {
                defer_taskrun: seed % 2 == 0,
                // (Four are enough for every wait, and then they run out.)
                recv_buffers: [4, 256][rnd(2) as usize],
                ..Config::default()
            };
            let Some((mut ring, waker)) = ring_with(&cfg) else {
                return;
            };
            let bind = || UdpSocket::bind("127.0.0.1:0").unwrap();
            let (sock, wide, from) = (bind(), bind(), Arc::new(bind()));
            let id = ring.register_socket(&sock, 0).unwrap();
            ring.arm_recv_from(id).unwrap();
            let id = ring.register_socket(&wide, 1).unwrap();
            let trains = ring.arm_recv_trains(id, &wide).unwrap();
            let to = sock.local_addr().unwrap();
            ring.open_alarm();
            ring.submit().unwrap();
            for round in 0..25 {
                let us = Duration::from_micros;
                let (min, there) = (1 + rnd(4), rnd(6));
                let later: Vec<_> = (0..rnd(6)).map(|_| us(rnd(600))).collect();
                let total = there + later.len() as u64;
                let half = trains && rnd(5) == 0;
                if half {
                    let peer = bind();
                    let seg: libc::c_int = 100;
                    let (fd, value) = (peer.as_raw_fd(), (&raw const seg).cast());
                    // SAFETY: plain setsockopt with a live int.
                    let rc =
                        unsafe { libc::setsockopt(fd, sys::SOL_UDP, sys::UDP_SEGMENT, value, 4) };
                    assert_eq!(rc, 0);
                    peer.send_to(&[7; 400], wide.local_addr().unwrap()).unwrap();
                    while ring.submit_and_wait(1, Some(LONG)).unwrap() == 0 {}
                    let first = ring.completions().next().is_some();
                    assert!(first && ring.rx.train_begun());
                }
                // The timer goes off before those that are there, behind them,
                // or during the wait; or not at all.
                let when = rnd(4);
                let look = |ring: &mut Ring| assert!(ring.enter(0, 0, None) >= 0);
                if when == 0 {
                    set_off(&ring, us(1));
                    std::thread::sleep(us(100));
                    look(&mut ring);
                }
                (0..there).for_each(|_| assert!(from.send_to(b"x", to).is_ok()));
                if rnd(2) == 0 {
                    look(&mut ring);
                }
                match when {
                    1 => {
                        set_off(&ring, us(1));
                        std::thread::sleep(us(100));
                    }
                    2 => set_off(&ring, us(rnd(3_000))),
                    _ => {}
                }
                let enough = half || total >= min;
                let kind = rnd(3);
                let counts = min > 1 && !half && cfg.defer_taskrun && kind != 1;
                let time = if enough && !counts {
                    LONG
                } else {
                    us(500 + rnd(3_000))
                };
                let what = format!(
                    "seed {seed}, round {round}: {min} of {there} and {later:?}, \
                     timer {when}, train {half}, {time:?}, {cfg:?}"
                );
                let start = Instant::now();
                let (done, end) = std::sync::mpsc::channel::<()>();
                let sender = std::thread::spawn({
                    let (from, waker) = (from.clone(), waker.clone());
                    move || {
                        for after in later {
                            std::thread::sleep(after);
                            from.send_to(b"x", to).unwrap();
                        }
                        // (Ends the test where the wait does not end.)
                        while end.recv_timeout(LONG).is_err() {
                            waker.wake();
                            from.send_to(b"x", to).unwrap();
                        }
                    }
                });
                match kind {
                    0 => ring.submit_and_wait_until(min as u32, start + time),
                    1 if enough => wait_for(&mut ring, min as u32),
                    _ => ring.submit_and_wait(min as u32, Some(time)),
                }
                .unwrap();
                let took = start.elapsed();
                done.send(()).unwrap();
                let mut got = 0;
                let rest = if half { 3 } else { 0 };
                let mut take = |ring: &mut Ring| {
                    let mut cq = ring.completions();
                    while let Some(ev) = cq.next() {
                        assert!(matches!(ev, Event::Recv { .. }), "{what}: {ev:?}");
                        got += 1;
                    }
                    got
                };
                assert!(took < LONG / 2, "{what}: slept {took:?}");
                let n = take(&mut ring);
                assert!(
                    half || n >= min || (time < LONG && took >= time),
                    "{what}: ended after {took:?} with {n}"
                );
                sender.join().unwrap();
                let end = Instant::now() + LONG;
                while take(&mut ring) < total + rest {
                    assert!(Instant::now() < end, "{what}: lost some");
                    ring.submit().unwrap();
                }
                ring.submit().unwrap();
                assert_eq!(take(&mut ring), total + rest, "{what}");
            }
        }
    }

    /// A full completion queue with the timer's completion in the middle ends
    /// any wait, also one for more than it can hold.
    #[test]
    fn a_full_queue_ends_a_wait_for_more_than_it_holds() {
        for cfg in both() {
            for min in [127, 128, 129, 1_000, u32::MAX] {
                let cfg = Config {
                    sq_entries: 128,
                    cq_entries: 128,
                    recv_buffers: 512,
                    ..cfg.clone()
                };
                let Some((mut ring, waker)) = ring_with(&cfg) else {
                    return;
                };
                assert_eq!(ring.rx.cq_entries, 128);
                let [(sock, from), _other] = sockets(&mut ring);
                ring.open_alarm();
                ring.submit().unwrap();
                let send = |n| (0..n).for_each(|_| assert!(from.send(b"x").is_ok()));
                send(60);
                assert!(ring.enter(0, 0, None) >= 0);
                set_off(&ring, Duration::from_nanos(1));
                std::thread::sleep(MS);
                assert!(ring.enter(0, 0, None) >= 0);
                send(100);
                // (Ends the test where the wait does not end.)
                let (done, end) = std::sync::mpsc::channel::<()>();
                let late = std::thread::spawn(move || {
                    let slept = end.recv_timeout(5_000 * MS).is_err();
                    waker.wake();
                    slept
                });
                let ready = wait_for(&mut ring, min).unwrap();
                done.send(()).unwrap();
                assert!(!late.join().unwrap(), "{min}, {cfg:?}: slept");
                assert_eq!(ready, 127, "{min}, {cfg:?}");
                assert_eq!(ring.ready(), 128, "and the timer's: {min}, {cfg:?}");
                drop(sock);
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
        let Some(old) = set_within(&mut ring, &waker, 40 * MS) else {
            return;
        };
        std::thread::sleep(rest(old) + 20 * MS);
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
        let Some(end) = set_within(&mut ring, &waker, 200 * MS) else {
            return;
        };
        // It leaves with the wait.
        cancel_poll(&mut ring);
        // (Ends the test where the wait relies on a poll that is not there.)
        let late = wake_in(&waker, rest(end) + 1300 * MS);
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
            if set_within(&mut ring, &waker, 60 * MS).is_none() {
                return;
            }
            cancel_poll(&mut ring);
            let from = Instant::now();
            let wake = wake_in(&waker, 100 * MS);
            if timed {
                ring.submit_and_wait(2, Some(200 * MS)).unwrap();
            } else {
                assert_eq!(ring.submit_and_wait(1, None).unwrap(), 1);
            }
            let least = if timed { 200 * MS } else { 100 * MS };
            assert!(from.elapsed() >= least, "after {:?}", from.elapsed());
            assert!(ring.rx.alarm.is_none(), "the poll has failed");
            wake.join().unwrap();
            assert_eq!(events(&mut ring), 1);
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
            if set_within(&mut ring, &waker, 60 * MS).is_none() {
                return;
            }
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
