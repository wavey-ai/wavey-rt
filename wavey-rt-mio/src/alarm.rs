//! A deadline that outlives the wait it was given for ([`Alarm`]).
//!
//! A thread that serves many sessions sleeps and wakes thousands of times a
//! second and names the same deadline each time: the next sweep, the next
//! feedback of one session. Given to `epoll_pwait2` as a timeout it is a
//! kernel timer of its own for every one of those sleeps, started before the
//! sleep and cancelled after it. Either may have to set the processor's timer
//! anew, and in a virtual machine that is an exit to the host (about 4 µs
//! each on the lab's Linodes, one in three sleeps).
//!
//! An [`Alarm`] is one timer (a `timerfd`) that is registered with the poll
//! like a socket. It is set when the deadline changes and left alone while it
//! does not; the sleeps in between have no timeout.
//!
//! What it saves, with 64 viewers a shard on the lab's 8 processors: 12 to
//! 15% of the time that the kernel charges to the server's threads. That is
//! not 15% of the machine: interrupts are not in that figure, and part of the
//! work only moves out of the thread. Of what the server takes from a machine
//! with other work to do it is about 10%, of the cycles of an idle one 2%.
//! What it costs: about 0.1 µs for a wait that it does nothing for, 1% of
//! the thread's time in a server with two viewers.
//!
//! The timer has the slack that the timeout had ([`slack`]). A sharper one
//! ends sleeps 50 µs earlier, and the thread that wakes so early finds fewer
//! datagrams and sleeps once more for the rest: 1% more CPU for an engine
//! with 256 sessions, and nothing delivered sooner.

use crate::punctual::slack_changes;
use std::ffi::{c_int, c_long};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

/// The clock of [`Instant`].
const CLOCK_MONOTONIC: c_int = 1;
/// (SPARC has another number: there the kernel refuses this one, and the
/// waits go on without an alarm.)
const TFD_CLOEXEC: c_int = 0o2_000_000;
const PR_GET_TIMERSLACK: c_int = 30;
/// `SCHED_FIFO`, `SCHED_RR` and `SCHED_DEADLINE`.
const REAL_TIME: [c_int; 3] = [1, 2, 6];
/// May be added to the number of a policy.
const SCHED_RESET_ON_FORK: c_int = 0x4000_0000;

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
    fn prctl(option: c_int, ...) -> c_int;
    fn sched_getscheduler(pid: c_int) -> c_int;
}

/// How much later than asked the kernel may end the timeouts of this thread,
/// so that one interrupt can end several: its timer slack, 50 µs unless
/// somebody changed it (`PR_SET_TIMERSLACK`), and none for a real-time
/// thread. A `timerfd` has no slack of its own.
fn slack() -> Duration {
    // SAFETY: neither call is given or returns memory.
    let (policy, ns) = unsafe { (sched_getscheduler(0), prctl(PR_GET_TIMERSLACK)) };
    if policy >= 0 && REAL_TIME.contains(&(policy & !SCHED_RESET_ON_FORK)) {
        return Duration::ZERO;
    }
    // (It cannot fail. If it did: the slack that threads start with.)
    Duration::from_nanos(u64::try_from(ns).unwrap_or(50_000))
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

/// Decides which waits use the timer. That is worth while for a deadline that
/// several sleeps share: setting the timer is a system call, it brings an
/// interrupt of its own, and both have the processor's timer set anew. One
/// sleep without a timeout does not save that much. And a wait that finds
/// events ready saves nothing, because the kernel starts no timer for it: in
/// an engine that receives for 256 sessions that is nine waits in ten.
///
/// So the rule counts the waits that slept and were woken, from the second
/// one of a deadline on, and wants [`ENOUGH`] of them. A new deadline gets
/// the timer at once if the one before it had enough, and ordinary timeouts
/// if not: a paced sender, whose every sleep ends at a deadline of its own,
/// waits as it did without an alarm.
///
/// (A thread that wakes up finds the processor's caches and its memory of
/// branches cold. So this is small, and a wait with a deadline of its own
/// takes one branch here.)
#[derive(Debug)]
struct Rule {
    /// Deadlines are nanoseconds since [`START`] before this. None is 0.
    base: Instant,
    /// The deadline the timer is set for, until it is seen to fire.
    set_for: u64,
    /// The deadline of the last wait, and how many sleeps it has had.
    last: u64,
    sleeps: u32,
    /// The deadline before `last` had enough.
    several: bool,
    /// The wait that was just prepared counts if it sleeps.
    counts: bool,
}

/// So many sleeps after the first wait make a deadline worth the timer.
const ENOUGH: u32 = 3;

/// A wait that took this long has slept: one that finds events ready is over
/// sooner, and a sleep with the way in and out takes longer.
const SLEEP: Duration = Duration::from_micros(5);

const START: u64 = 1 << 20;

/// Deadlines less than this apart are one: a caller that counts whole
/// microseconds on a clock of its own names the same deadline a little
/// differently each time.
const SAME_NS: u64 = 2_000;

/// With less than this left a wait takes what is left as its timeout: few
/// more will share it.
const SHORT: Duration = Duration::from_micros(50);

/// A timer that a poll reports ends a sleep about this much later than the
/// sleep's own timeout does. Where nothing may come later it is set so much
/// earlier, and a wait that it ends before its deadline goes on. (Less than
/// [`SHORT`], which is the least that the timer is set for.)
const AHEAD: Duration = Duration::from_micros(1);

impl Rule {
    fn new(base: Instant) -> Self {
        Self {
            base,
            set_for: 0,
            last: 0,
            sleeps: 0,
            several: false,
            counts: false,
        }
    }

    #[inline]
    fn step(&mut self, now: Instant, deadline: Option<Instant>) -> Step {
        let Some(deadline) = deadline else {
            return self.without();
        };
        let left = deadline.saturating_duration_since(now);
        if left.is_zero() {
            // A look, not a sleep: it needs no timer.
            self.counts = false;
            return Step::Timeout(Some(left));
        }
        let at = self.at(deadline);
        let again = self.last.abs_diff(at) < SAME_NS;
        let enough = self.sleeps >= ENOUGH;
        self.several = if again { self.several } else { enough };
        self.last = if again { self.last } else { at };
        self.sleeps = if again { self.sleeps } else { 0 };
        self.counts = again & !enough;
        if self.several | enough | (self.set_for != 0) {
            return self.shared(at, left);
        }
        Step::Timeout(Some(left))
    }

    /// How a deadline is noted down.
    #[inline]
    fn at(&self, deadline: Instant) -> u64 {
        let at = deadline.saturating_duration_since(self.base);
        let at = u64::try_from(at.as_nanos()).unwrap_or(u64::MAX);
        at.saturating_add(START)
    }

    /// The timer is set for `deadline`, which has had enough sleeps: a step
    /// would be [`Step::Keep`] and leave all as it is.
    #[inline]
    fn keeps(&mut self, deadline: Instant) -> bool {
        let at = self.at(deadline);
        let kept = self.sleeps >= ENOUGH
            && self.set_for.abs_diff(at) < SAME_NS
            && self.last.abs_diff(at) < SAME_NS;
        self.counts &= !kept;
        kept
    }

    /// The timer is set, or may be worth setting.
    fn shared(&mut self, at: u64, left: Duration) -> Step {
        if self.set_for.abs_diff(at) < SAME_NS {
            return Step::Keep;
        }
        if left >= SHORT && (self.sleeps >= ENOUGH || self.several) {
            self.set_for = at;
            return Step::Set(left);
        }
        if self.set_for != 0 && self.set_for < at {
            self.set_for = 0;
            return Step::Stop(Some(left));
        }
        Step::Timeout(Some(left))
    }

    fn without(&mut self) -> Step {
        self.counts = false;
        match std::mem::take(&mut self.set_for) {
            0 => Step::Timeout(None),
            _ => Step::Stop(None),
        }
    }

    /// An event ended the wait, which was prepared at `since`. (One that
    /// reported nothing does not count. It was over, or a moment early by the
    /// clock of [`Instant`], as they are now and then in a virtual machine,
    /// or interrupted by a signal or the work of an `io_uring`: no sign that
    /// events will share the deadline.)
    #[inline]
    fn woken(&mut self, since: Instant) {
        // (The clock is read only while the answer matters.)
        if self.counts && since.elapsed() >= SLEEP {
            self.sleeps += 1;
        }
    }
}

/// A timer in a poll.
#[derive(Debug)]
pub(crate) struct Alarm {
    timer: OwnedFd,
    /// The poll it is registered with.
    poll: RawFd,
    rule: Rule,
    /// Of the thread that waits, and the [`slack_changes`] it was read at. Asked
    /// for when the thread first sets the timer, and again after an engine has
    /// changed it, which it does once it holds media for a playout time.
    slack: Option<(u32, Duration)>,
    /// See [`punctual`](Self::punctual).
    punctual: bool,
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
            rule: Rule::new(Instant::now()),
            slack: None,
            punctual: false,
        })
    }

    /// For a wait whose own timeouts have no slack: the timer has none either,
    /// whatever the thread's is, and it is set [`AHEAD`] of the deadline.
    pub fn punctual(mut self) -> Self {
        self.punctual = true;
        self
    }

    /// The timer, for whoever watches it by other means than the poll.
    pub fn timer(&self) -> RawFd {
        self.timer.as_raw_fd()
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
            self.rule.counts = false;
            return (timeout(), 0);
        }
        match self.rule.step(now, deadline) {
            Step::Timeout(t) => (t, 0),
            Step::Keep => (None, 0),
            Step::Set(left) => {
                let left = if self.punctual {
                    left - AHEAD
                } else {
                    left.saturating_add(self.slack())
                };
                if self.set(left) {
                    return (None, 1);
                }
                self.rule.set_for = 0;
                (timeout(), 1)
            }
            Step::Stop(t) => {
                self.set(Duration::ZERO);
                (t, 1)
            }
        }
    }

    fn slack(&mut self) -> Duration {
        let changes = slack_changes();
        match self.slack {
            Some((at, slack)) if at == changes => slack,
            _ => self.slack.insert((changes, slack())).1,
        }
    }

    /// Has the timer fire once, in `left`; never if that is zero. What it did
    /// before is forgotten, also that it has fired.
    pub(crate) fn set(&self, left: Duration) -> bool {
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

    /// Whether the timer is set for `deadline`, and enough is known about it:
    /// [`prepare`](Self::prepare) would do nothing for one more wait.
    #[inline]
    pub fn keeps(&mut self, deadline: Instant) -> bool {
        self.rule.keeps(deadline)
    }

    /// Whether the timer is set. If not, no wait reports it.
    #[inline]
    pub fn is_set(&self) -> bool {
        self.rule.set_for != 0
    }

    /// The wait reported the timer.
    #[inline]
    pub fn fired(&mut self) {
        self.rule.set_for = 0;
    }

    /// The wait, prepared at `since`, reported events and not the timer.
    #[inline]
    pub fn woken(&mut self, since: Instant) {
        self.rule.woken(since);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const US: Duration = Duration::from_micros(1);

    fn rule() -> (Rule, Instant) {
        let t = Instant::now();
        (Rule::new(t), t)
    }

    /// As the rule notes a deadline down.
    fn at(rule: &Rule, deadline: Instant) -> u64 {
        START + deadline.duration_since(rule.base).as_nanos() as u64
    }

    /// The wait slept for a millisecond and an event ended it.
    fn slept(rule: &mut Rule) {
        rule.woken(Instant::now() - MS);
    }

    /// The waits of one deadline, all of them sleeps that an event ended:
    /// which of them did what.
    fn steps(rule: &mut Rule, from: Instant, deadline: Instant, waits: u32) -> Vec<Step> {
        (0..waits)
            .map(|i| {
                let step = rule.step(from + i * 100 * US, Some(deadline));
                slept(rule);
                step
            })
            .collect()
    }

    #[test]
    fn a_deadline_with_several_waits_is_set_once() {
        let (mut rule, t) = rule();
        // Nothing is known yet: the first sleeps show that it is worth while.
        assert_eq!(
            steps(&mut rule, t, t + 2 * MS, 7),
            [
                Step::Timeout(Some(2 * MS)),
                Step::Timeout(Some(1_900 * US)),
                Step::Timeout(Some(1_800 * US)),
                Step::Timeout(Some(1_700 * US)),
                Step::Set(1_600 * US),
                Step::Keep,
                Step::Keep
            ]
        );
        rule.set_for = 0; // fired
        let t = t + 2 * MS;
        assert_eq!(
            steps(&mut rule, t, t + 2 * MS, 3),
            [Step::Set(2 * MS), Step::Keep, Step::Keep]
        );
    }

    #[test]
    fn deadlines_with_one_wait_each_never_touch_the_timer() {
        let (mut rule, mut t) = rule();
        for i in 1..50 {
            let next = t + i * 10 * US;
            assert_eq!(rule.step(t, Some(next)), Step::Timeout(Some(next - t)));
            slept(&mut rule);
            t = next;
        }
    }

    /// Nor do deadlines with a few sleeps each, however many there are.
    #[test]
    fn a_few_sleeps_are_not_worth_a_timer() {
        let (mut rule, mut t) = rule();
        for waits in [2, 1, 3, 3, 1, 3, 2].repeat(5) {
            for step in steps(&mut rule, t, t + 2 * MS, waits) {
                assert!(matches!(step, Step::Timeout(_)), "{waits}: {step:?}");
            }
            t += 2 * MS;
        }
    }

    /// A wait that finds events ready starts no timer in the kernel: there is
    /// nothing to save, and it does not count.
    #[test]
    fn waits_that_do_not_sleep_never_touch_the_timer() {
        let (mut rule, t) = rule();
        for i in 0..50 {
            let step = rule.step(t + i * 10 * US, Some(t + 9 * MS));
            assert!(matches!(step, Step::Timeout(_)), "{i}: {step:?}");
            // (On its way: no time has passed.)
            rule.woken(Instant::now() + MS);
        }
    }

    /// One long deadline does not make the rule set the timer for the short
    /// ones that follow for longer than one of them.
    #[test]
    fn the_rule_goes_back_to_timeouts() {
        let (mut rule, t) = rule();
        steps(&mut rule, t, t + 2 * MS, 5);
        rule.set_for = 0;
        let t = t + 2 * MS;
        assert_eq!(rule.step(t, Some(t + MS)), Step::Set(MS));
        rule.set_for = 0;
        let t = t + MS;
        assert_eq!(rule.step(t, Some(t + MS)), Step::Timeout(Some(MS)));
    }

    /// Set for an earlier deadline the timer would end the wait too soon, set
    /// for a later one it does no harm.
    #[test]
    fn a_timer_set_for_another_deadline_is_stopped_only_if_it_is_in_the_way() {
        let (mut rule, t) = rule();
        rule.set_for = at(&rule, t + 5 * MS);
        assert_eq!(rule.step(t, Some(t + MS)), Step::Timeout(Some(MS)));
        assert_eq!(rule.set_for, at(&rule, t + 5 * MS));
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
        let (mut rule, t) = rule();
        assert_eq!(rule.step(t, None), Step::Timeout(None));
        steps(&mut rule, t, t + MS, 5);
        assert_eq!(rule.step(t, None), Step::Stop(None));
        assert_eq!(rule.step(t, None), Step::Timeout(None));
    }

    /// The deadline is over: the wait only looks what is ready, and the timer
    /// is moved when the next one is known.
    #[test]
    fn a_deadline_that_has_passed_is_no_sleep() {
        let (mut rule, t) = rule();
        steps(&mut rule, t, t + MS, 5);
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

    /// Deadlines of before the rule was made, and those that no clock will
    /// reach, are deadlines like others.
    #[test]
    fn any_deadline_will_do() {
        let (_, t) = rule();
        let mut rule = Rule::new(t + 9 * MS);
        assert_eq!(
            steps(&mut rule, t, t + MS, 6)[4..],
            [Step::Set(600 * US), Step::Keep]
        );
        assert!(rule.set_for != 0);
        let far = Duration::from_secs(1 << 40);
        let steps = steps(&mut rule, t, t + far, 6);
        assert_eq!(steps[5], Step::Keep, "{steps:?}");
    }

    /// A wait that ended a moment early or was interrupted is repeated as it
    /// was, without `woken`: only waits that end with an event make a timer
    /// worth while.
    #[test]
    fn waits_that_bring_nothing_do_not_count() {
        let (mut rule, t) = rule();
        for i in 0..5 {
            let deadline = t + (i + 1) * MS;
            for left in [MS, 600 * US, 5 * US] {
                let step = rule.step(deadline - left, Some(deadline));
                assert_eq!(step, Step::Timeout(Some(left)));
            }
        }
    }

    #[test]
    fn the_last_microseconds_are_not_worth_a_timer() {
        let (mut rule, t) = rule();
        steps(&mut rule, t, t + MS, 4);
        let late = rule.step(t + 960 * US, Some(t + MS));
        assert_eq!(late, Step::Timeout(Some(40 * US)));
        // Set for an earlier deadline the timer is in the way all the same.
        rule.set_for = at(&rule, t);
        let late = rule.step(t + 970 * US, Some(t + MS));
        assert_eq!(late, Step::Stop(Some(30 * US)));
    }

    /// If the timer cannot be set, the wait has its timeout as before.
    #[test]
    fn a_timer_that_is_refused_leaves_the_timeout() {
        let t = Instant::now();
        let mut alarm = Alarm {
            timer: std::fs::File::open("/dev/null").unwrap().into(),
            poll: 7,
            rule: Rule::new(t),
            slack: None,
            punctual: false,
        };
        for calls in [0, 0, 0, 0, 1, 1] {
            let wait = alarm.prepare(7, t, Some(t + MS));
            alarm.woken(t - MS);
            assert_eq!(wait, (Some(MS), calls));
            assert!(!alarm.is_set());
        }
    }

    #[test]
    fn the_slack_is_that_of_the_thread() {
        const PR_SET_TIMERSLACK: c_int = 29;
        std::thread::spawn(|| {
            for ns in [1, 123_456, 7_000_000] {
                // SAFETY: the call takes a number and changes this thread.
                let rc = unsafe { prctl(PR_SET_TIMERSLACK, ns as std::ffi::c_ulong) };
                assert_eq!(rc, 0);
                assert_eq!(slack(), Duration::from_nanos(ns));
            }
        })
        .join()
        .unwrap();
    }

    /// The engine asks for more punctual sleeps when it first holds media,
    /// long after the first wait. The timer must not go on with what it read
    /// then: all media would come up to 50 µs late from there on.
    #[test]
    fn an_engine_that_changes_the_slack_changes_the_timer() {
        use crate::{AsPoll, Poll, Waiter};
        std::thread::spawn(|| {
            let mut poll = Poll::new().unwrap();
            let mut waiter = Waiter::for_poll(&poll, 8);
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let fd = OwnedFd::from(sock.try_clone().unwrap());
            crate::os::watch(poll.handle(), &fd, crate::Token(1)).unwrap();
            let to = sock.local_addr().unwrap();
            // Waits that share a deadline, until the timer is set for it.
            // (A busy machine may let one pass: then the next is shared.)
            let mut share = |waiter: &mut Waiter| {
                let mut deadline = Instant::now() + 100 * MS;
                for _ in 0..400 {
                    let poke = std::thread::scope(|s| {
                        s.spawn(|| {
                            std::thread::sleep(300 * US);
                            peer.send_to(&[0], to).unwrap();
                        });
                        let now = Instant::now();
                        waiter.wait_until(&mut poll, now, Some(deadline)).unwrap()
                    });
                    sock.recv(&mut [0]).unwrap();
                    if poke == 0 {
                        assert!(Instant::now() >= deadline, "a wait ended early");
                        deadline = Instant::now() + 100 * MS;
                    } else if waiter.alarm().is_set() {
                        break;
                    }
                }
                waiter.alarm().slack.expect("the timer was set").1
            };
            assert_eq!(share(&mut waiter), 50 * US);
            let mut eng = crate::punctual::tests::engine_with_media();
            eng.prepare_wait(None);
            assert_eq!(share(&mut waiter), 5 * US);
            drop(eng);
            assert_eq!(share(&mut waiter), 50 * US);
        })
        .join()
        .unwrap();
    }

    /// Counted in whole microseconds from another clock reading, the same
    /// deadline comes out up to a microsecond later or earlier.
    #[test]
    fn a_deadline_named_a_little_differently_is_the_same() {
        let (mut rule, t) = rule();
        let d = t + 2 * MS;
        steps(&mut rule, t, d, 4);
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
