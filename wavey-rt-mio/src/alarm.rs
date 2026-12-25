//! A deadline that outlives the wait it was given for ([`Alarm`]).
//!
//! A thread that serves many sessions sleeps and wakes thousands of times a
//! second and names the same deadline each time: the next sweep, the next
//! feedback of one session. Given to `epoll_pwait2` as a timeout it is a
//! kernel timer of its own for every one of those sleeps, started before the
//! sleep and cancelled after it. Either may have to set the processor's timer
//! anew, and in a virtual machine that is an exit to the host (about 4 µs
//! each on the lab's Linodes, one in three sleeps). With 64 viewers a shard
//! that was a sixth of a fan-out server's CPU time.
//!
//! An [`Alarm`] is one timer (a `timerfd`) that is registered with the poll
//! like a socket. It is set when the deadline changes and left alone while it
//! does not; the sleeps in between have no timeout.

use std::ffi::{c_int, c_long};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

/// The clock of [`Instant`].
const CLOCK_MONOTONIC: c_int = 1;
/// (SPARC has another number: there the kernel refuses this one, and the
/// waits go on without an alarm.)
const TFD_CLOEXEC: c_int = 0o2_000_000;

/// `struct itimerspec` on 64-bit systems.
#[repr(C)]
struct TimerSpec {
    interval_s: c_long,
    interval_ns: c_long,
    value_s: c_long,
    value_ns: c_long,
}

extern "C" {
    fn timerfd_create(clock: c_int, flags: c_int) -> c_int;
    fn timerfd_settime(
        fd: c_int,
        flags: c_int,
        new: *const TimerSpec,
        old: *mut TimerSpec,
    ) -> c_int;
}

/// What a wait has to do about its deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Give it to the wait as its timeout (`None`: no limit).
    Timeout(Option<Duration>),
    /// Nothing: the timer is set for it.
    Keep,
    /// Set the timer to fire in so long.
    Set(Duration),
    /// Stop the timer, whose deadline no longer holds and would end this wait
    /// too soon, and go on as with `Timeout`.
    Stop(Option<Duration>),
}

/// Decides which waits use the timer. Setting it is a system call, so it
/// takes a second wait for the same deadline to make it worth while. A
/// deadline that is new gets the timer at once if the one before it had
/// several waits, and an ordinary timeout if it had one: a paced sender,
/// whose every sleep ends at a deadline of its own, waits as it did without
/// an alarm.
#[derive(Debug, Default)]
struct Rule {
    /// The deadline the timer is set for, until it is seen to fire.
    set_for: Option<Instant>,
    /// The deadline of the last wait, and how many waits it has had.
    last: Option<Instant>,
    waits: u32,
    /// The deadline before `last` had several.
    several: bool,
}

/// Deadlines less than this apart are one: a caller that counts whole
/// microseconds on a clock of its own names the same deadline a little
/// differently each time.
const SAME: Duration = Duration::from_micros(2);

/// With less than this left a wait takes what is left as its timeout: few
/// more will share it.
const SHORT: Duration = Duration::from_micros(50);

fn same(a: Option<Instant>, b: Instant) -> bool {
    a.is_some_and(|a| a.max(b).duration_since(a.min(b)) < SAME)
}

impl Rule {
    #[inline]
    fn step(&mut self, now: Instant, deadline: Option<Instant>) -> Step {
        let Some(deadline) = deadline else {
            return match self.set_for.take() {
                Some(_) => Step::Stop(None),
                None => Step::Timeout(None),
            };
        };
        let left = deadline.saturating_duration_since(now);
        if left.is_zero() {
            // A look, not a sleep: it needs no timer.
            return Step::Timeout(Some(left));
        }
        if same(self.last, deadline) {
            self.waits = self.waits.saturating_add(1);
        } else {
            self.several = self.waits > 1;
            self.last = Some(deadline);
            self.waits = 1;
        }
        if same(self.set_for, deadline) {
            return Step::Keep;
        }
        if left >= SHORT && (self.waits > 1 || self.several) {
            self.set_for = Some(deadline);
            return Step::Set(left);
        }
        if self.set_for.is_some_and(|at| at < deadline) {
            self.set_for = None;
            return Step::Stop(Some(left));
        }
        Step::Timeout(Some(left))
    }

    /// The wait reported nothing: it was over, or a moment early by the clock
    /// of [`Instant`] (as they are now and then in a virtual machine), or
    /// interrupted by a signal or the work of an `io_uring`. That is no sign
    /// that events will share the deadline.
    fn uncount(&mut self) {
        self.waits = self.waits.saturating_sub(1);
    }
}

/// A timer in a poll.
#[derive(Debug)]
pub(crate) struct Alarm {
    timer: OwnedFd,
    /// The poll it is registered with.
    poll: RawFd,
    rule: Rule,
}

impl Alarm {
    /// What its events carry in place of a token ("alarm" and a number that
    /// nobody counts up to).
    pub const DATA: u64 = 0x616c_6172_6d5f_9e37;

    /// `register` adds the timer to `poll`: under [`DATA`](Self::DATA), for
    /// reading and edge-triggered, so that nobody has to read it.
    pub fn new(poll: RawFd, register: impl FnOnce(&OwnedFd) -> io::Result<()>) -> io::Result<Self> {
        // SAFETY: no memory is passed; the call makes a descriptor, which
        // nothing else owns.
        let timer = unsafe {
            let fd = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            OwnedFd::from_raw_fd(fd)
        };
        register(&timer)?;
        Ok(Self {
            timer,
            poll,
            rule: Rule::default(),
        })
    }

    /// Prepares a wait on `poll` that is to end at `deadline` (`None`: has no
    /// limit). Returns the timeout to give it, and how many system calls this
    /// took.
    #[inline]
    pub fn prepare(
        &mut self,
        poll: RawFd,
        now: Instant,
        deadline: Option<Instant>,
    ) -> (Option<Duration>, u64) {
        let timeout = || deadline.map(|d| d.saturating_duration_since(now));
        if poll != self.poll {
            return (timeout(), 0);
        }
        match self.rule.step(now, deadline) {
            Step::Timeout(t) => (t, 0),
            Step::Keep => (None, 0),
            Step::Set(left) => {
                if self.set(left) {
                    return (None, 1);
                }
                self.rule.set_for = None;
                (timeout(), 1)
            }
            Step::Stop(t) => {
                self.set(Duration::ZERO);
                (t, 1)
            }
        }
    }

    /// Has the timer fire once, in `left`; never if that is zero. What it did
    /// before is forgotten, also that it has fired.
    fn set(&self, left: Duration) -> bool {
        let new = TimerSpec {
            interval_s: 0,
            interval_ns: 0,
            value_s: left.as_secs().try_into().unwrap_or(c_long::MAX),
            value_ns: left.subsec_nanos().into(),
        };
        // SAFETY: the descriptor is open, `new` is live for the call and laid
        // out as the kernel's, and the old setting is not asked for.
        let rc = unsafe {
            timerfd_settime(
                self.timer.as_raw_fd(),
                0,
                &raw const new,
                std::ptr::null_mut(),
            )
        };
        rc == 0
    }

    /// The wait reported the timer.
    #[inline]
    pub fn fired(&mut self) {
        self.rule.set_for = None;
    }

    /// The wait, one with a timeout or without limit, reported nothing.
    #[inline]
    pub fn nothing(&mut self) {
        self.rule.uncount();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const US: Duration = Duration::from_micros(1);

    /// The waits of one deadline: which of them did what.
    fn steps(rule: &mut Rule, from: Instant, deadline: Instant, waits: u32) -> Vec<Step> {
        (0..waits)
            .map(|i| rule.step(from + i * 100 * US, Some(deadline)))
            .collect()
    }

    #[test]
    fn a_deadline_with_several_waits_is_set_once() {
        let (mut rule, t) = (Rule::default(), Instant::now());
        // Nothing is known yet: the second wait shows that it is worth while.
        assert_eq!(
            steps(&mut rule, t, t + 2 * MS, 4),
            [
                Step::Timeout(Some(2 * MS)),
                Step::Set(1_900 * US),
                Step::Keep,
                Step::Keep
            ]
        );
        rule.set_for = None; // fired
        let t = t + 2 * MS;
        assert_eq!(
            steps(&mut rule, t, t + 2 * MS, 3),
            [Step::Set(2 * MS), Step::Keep, Step::Keep]
        );
    }

    #[test]
    fn deadlines_with_one_wait_each_never_touch_the_timer() {
        let (mut rule, mut t) = (Rule::default(), Instant::now());
        for i in 1..50 {
            let next = t + i * 10 * US;
            assert_eq!(rule.step(t, Some(next)), Step::Timeout(Some(next - t)));
            t = next;
        }
    }

    /// One long deadline does not make the rule set the timer for the short
    /// ones that follow for longer than one of them.
    #[test]
    fn the_rule_goes_back_to_timeouts() {
        let (mut rule, t) = (Rule::default(), Instant::now());
        steps(&mut rule, t, t + 2 * MS, 5);
        rule.set_for = None;
        let t = t + 2 * MS;
        assert_eq!(rule.step(t, Some(t + MS)), Step::Set(MS));
        rule.set_for = None;
        let t = t + MS;
        assert_eq!(rule.step(t, Some(t + MS)), Step::Timeout(Some(MS)));
    }

    /// Set for an earlier deadline the timer would end the wait too soon, set
    /// for a later one it does no harm.
    #[test]
    fn a_timer_set_for_another_deadline_is_stopped_only_if_it_is_in_the_way() {
        let (mut rule, t) = (Rule::default(), Instant::now());
        rule.set_for = Some(t + 5 * MS);
        assert_eq!(rule.step(t, Some(t + MS)), Step::Timeout(Some(MS)));
        assert_eq!(rule.set_for, Some(t + 5 * MS));
        // A deadline that moves away with every wait: one call, not one each.
        assert_eq!(
            rule.step(t + MS, Some(t + 9 * MS)),
            Step::Stop(Some(8 * MS))
        );
        assert_eq!(
            rule.step(t + 2 * MS, Some(t + 10 * MS)),
            Step::Timeout(Some(8 * MS))
        );
    }

    #[test]
    fn without_a_deadline_the_timer_is_stopped_once() {
        let (mut rule, t) = (Rule::default(), Instant::now());
        assert_eq!(rule.step(t, None), Step::Timeout(None));
        steps(&mut rule, t, t + MS, 2);
        assert_eq!(rule.step(t, None), Step::Stop(None));
        assert_eq!(rule.step(t, None), Step::Timeout(None));
    }

    /// The deadline is over: the wait only looks what is ready, and the timer
    /// is moved when the next one is known.
    #[test]
    fn a_deadline_that_has_passed_is_no_sleep() {
        let (mut rule, t) = (Rule::default(), Instant::now());
        steps(&mut rule, t, t + MS, 2);
        assert_eq!(
            rule.step(t + MS, Some(t + MS)),
            Step::Timeout(Some(Duration::ZERO))
        );
        assert_eq!(
            rule.step(t + 3 * MS, Some(t + MS)),
            Step::Timeout(Some(Duration::ZERO))
        );
        assert_eq!(rule.step(t + 3 * MS, Some(t + 4 * MS)), Step::Set(MS));
    }

    /// A wait that ended a moment early or was interrupted is repeated as it
    /// was: only waits that end with an event make a timer worth while.
    #[test]
    fn waits_that_bring_nothing_do_not_count() {
        let (mut rule, t) = (Rule::default(), Instant::now());
        for i in 0..5 {
            let deadline = t + (i + 1) * MS;
            for left in [MS, 600 * US, 5 * US] {
                let step = rule.step(deadline - left, Some(deadline));
                assert_eq!(step, Step::Timeout(Some(left)));
                rule.uncount();
            }
        }
    }

    #[test]
    fn the_last_microseconds_are_not_worth_a_timer() {
        let (mut rule, t) = (Rule::default(), Instant::now());
        rule.step(t, Some(t + MS));
        let late = rule.step(t + 960 * US, Some(t + MS));
        assert_eq!(late, Step::Timeout(Some(40 * US)));
        // Set for an earlier deadline the timer is in the way all the same.
        rule.set_for = Some(t);
        let late = rule.step(t + 970 * US, Some(t + MS));
        assert_eq!(late, Step::Stop(Some(30 * US)));
    }

    /// Counted in whole microseconds from another clock reading, the same
    /// deadline comes out up to a microsecond later or earlier.
    #[test]
    fn a_deadline_named_a_little_differently_is_the_same() {
        let (mut rule, t) = (Rule::default(), Instant::now());
        let d = t + 2 * MS;
        rule.step(t, Some(d));
        assert_eq!(rule.step(t + MS, Some(d + US)), Step::Set(MS + US));
        for off in [0, 300, 999, 1_700] {
            assert_eq!(
                rule.step(t + MS, Some(d + Duration::from_nanos(off))),
                Step::Keep
            );
        }
        assert_ne!(rule.step(t + MS, Some(d + 4 * US)), Step::Keep);
    }
}
