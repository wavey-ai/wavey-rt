//! When a thread that serves many viewers may sleep while their feedback
//! arrives ([`FeedbackWait`]), and the engine's use of that
//! ([`EngineConfig::feedback_wait_us`](crate::EngineConfig::feedback_wait_us)).

use crate::{Engine, EngineConfig, Waiter};
use mio::{Interest, Registry, Token};
use std::io;
use std::time::{Duration, Instant};

/// Decides, wait by wait, whether arriving datagrams are to end the sleep
/// of a thread that mostly sends.
///
/// Every viewer reports about 100 times a second. A thread that serves 64 of
/// them and wakes for each report wakes 6,400 times a second to do next to
/// nothing, and on a virtual machine the wake-up costs many times what
/// handling the report does. A *closed* wait leaves the reports in the
/// sockets: it ends for new work (a waker), for the caller's deadline or
/// after `cap`, whichever comes first, and the thread then reads all of them
/// at once.
///
/// The price is that a report may wait up to `cap`, and with it the repair of
/// what it says is missing. And while next to nothing arrives a closed wait
/// saves nothing: the thread would wake every `cap` to find nothing. So a
/// wait is closed only while datagrams arrive at [`FeedbackWait::PER_CAP`]
/// per `cap` or more, averaged over [`FeedbackWait::MEMORY_US`]; otherwise
/// the thread sleeps as it would without this, and wakes for each datagram.
#[derive(Clone, Copy, Debug)]
pub struct FeedbackWait {
    cap_us: u64,
    /// Datagrams per `cap`, averaged, in 1/65,536.
    rate: u64,
    /// When [`looked`](Self::looked) was last told (µs).
    at_us: u64,
}

impl FeedbackWait {
    /// Datagrams per `cap` from which on a wait is closed: with one per `cap`
    /// a closed wait makes as many wake-ups as an open one.
    pub const PER_CAP: u64 = 2;
    /// Time over which the rate is averaged (µs). Viewers report every 10 ms,
    /// and frames, which make them report at once, come every 20 to 40 ms.
    pub const MEMORY_US: u64 = 40_000;

    /// Far above any rate that matters, and small enough to multiply.
    const MAX_RATE: u64 = 1 << 40;
    /// Longest `cap` (µs).
    const MAX_CAP_US: u32 = 1_000_000;

    /// `cap_us`: longest time a datagram may be left waiting (µs); 0 leaves
    /// none, every wait is open. More than a second is taken as a second.
    pub fn new(cap_us: u32) -> Self {
        Self {
            cap_us: u64::from(cap_us.min(Self::MAX_CAP_US)),
            rate: 0,
            at_us: 0,
        }
    }

    /// The longest the next wait may last without a look at the sockets (µs)
    /// if it is to be closed; `None` if arriving datagrams are to end it.
    #[inline]
    pub fn closed_us(&self) -> Option<u64> {
        (self.cap_us != 0 && self.rate >= Self::PER_CAP << 16).then_some(self.cap_us)
    }

    /// Tells the rule that the sockets were read at `now_us`, and how many
    /// datagrams they held. Call it after every wait, also with 0.
    #[inline]
    pub fn looked(&mut self, now_us: u64, datagrams: usize) {
        if self.cap_us == 0 {
            return;
        }
        let past = now_us.saturating_sub(self.at_us).min(Self::MEMORY_US);
        self.at_us = now_us;
        self.rate -= self.rate * past / Self::MEMORY_US;
        let came = (datagrams.min(1 << 14) as u64) << 16;
        self.rate = (self.rate + came * self.cap_us / Self::MEMORY_US).min(Self::MAX_RATE);
    }
}

/// A poll with nothing but a thread's waker in it, nested in the poll that
/// also has its engine's socket: a wait on this one is not ended by datagrams,
/// a wait on the other is ended by both.
///
/// Shared with `wavey-rt`, whose shards wait in polls of their own; not part
/// of the public interface.
#[doc(hidden)]
pub struct Gate {
    poll: mio::Poll,
    waiter: Waiter,
}

impl Gate {
    /// `None` if `config` does not ask for closed waits, and on systems whose
    /// polls do not nest: every wait is open then, and the waker belongs in
    /// `all`. Otherwise it belongs in [`registry`](Self::registry), and `all`
    /// reports it under `token`.
    pub fn new(all: &mio::Poll, token: Token, config: &EngineConfig) -> io::Result<Option<Self>> {
        if config.feedback_wait_us == 0 {
            return Ok(None);
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::fd::AsRawFd;
            let poll = mio::Poll::new()?;
            let fd = poll.as_raw_fd();
            let mut source = mio::unix::SourceFd(&fd);
            all.registry()
                .register(&mut source, token, Interest::READABLE)?;
            Ok(Some(Self {
                poll,
                waiter: Waiter::new(1),
            }))
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = (all, token, Interest::READABLE);
            Ok(None)
        }
    }

    /// Where the waker is to be registered.
    pub fn registry(&self) -> &Registry {
        self.poll.registry()
    }

    /// Sleeps until the waker fires or `timeout` passes. (A wake that ended a
    /// wait on the outer poll is reported here once more.)
    fn wait(&mut self, timeout: Duration) -> io::Result<()> {
        self.waiter.wait(&mut self.poll, Some(timeout)).map(drop)
    }

    /// System calls made here so far.
    pub(crate) fn syscalls(&self) -> u64 {
        self.waiter.stats().syscalls
    }
}

/// An engine's [`FeedbackWait`] and what it needs to know.
pub(crate) struct Quiet {
    pub rule: FeedbackWait,
    /// Datagrams read from the socket up to the last look.
    read: u64,
    /// How long the datagrams that are being read may have lain in the
    /// socket because the engine slept on (µs).
    pub waited_us: u64,
    /// Closed waits so far.
    pub waits: u64,
}

impl Quiet {
    pub fn new(cap_us: u32) -> Self {
        Self {
            rule: FeedbackWait::new(cap_us),
            read: 0,
            waited_us: 0,
            waits: 0,
        }
    }

    /// The engine woke from a closed wait it began at `from`. Not for a wait
    /// that was to be closed and could not be: nothing lay in the socket.
    #[inline]
    pub fn woke(&mut self, from: Instant) {
        self.waits += 1;
        self.waited_us = from.elapsed().as_micros() as u64;
    }
}

impl Engine {
    /// `wait` as a closed wait, if it is to be one: at most as long as
    /// datagrams may be left waiting.
    #[inline]
    pub(crate) fn quiet_wait(&self, wait: Option<Duration>) -> Option<Duration> {
        let cap = Duration::from_micros(self.quiet.rule.closed_us()?);
        // (While the socket is full the wait stays open: it is the poll that
        // tells when there is room. What a sleeping ring submits may find it
        // full as well: `Ring::submit_and_wait_quiet` does not sleep then.)
        if self.blocked || wait == Some(Duration::ZERO) || !self.can_be_quiet() {
            return None;
        }
        Some(wait.map_or(cap, |w| w.min(cap)))
    }

    #[cfg(not(target_os = "linux"))]
    fn can_be_quiet(&self) -> bool {
        true
    }

    /// Sleeps in `gate`, for at most `wait`, if this wait is to be closed.
    /// `false`: it is not, nothing was done, and the caller waits in the poll
    /// that has the socket. After `true` the next `service` reads the socket;
    /// there is nothing to [`observe`](Engine::observe).
    ///
    /// For `wavey-rt`, as [`Gate`] is.
    #[doc(hidden)]
    pub fn sleep_quiet(&mut self, gate: &mut Gate, wait: Option<Duration>) -> io::Result<bool> {
        let Some(wait) = self.quiet_wait(wait) else {
            return Ok(false);
        };
        let from = Instant::now();
        gate.wait(wait)?;
        // Only a read tells what has arrived.
        self.rx_ready = true;
        self.quiet.woke(from);
        Ok(true)
    }

    /// The socket has been read; `read` datagrams in all since the engine
    /// was built.
    #[inline]
    pub(crate) fn note_look(&mut self, now: Instant, read: u64) {
        let now_us = self.now_us(now);
        let q = &mut self.quiet;
        q.rule.looked(now_us, (read - q.read) as usize);
        q.read = read;
        q.waited_us = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::FeedbackWait;

    /// Runs the rule for a second with `viewers` reporting every 10 ms, evenly
    /// spread, and returns the share of the second half spent in closed waits.
    fn closed_share(cap_us: u32, viewers: u64) -> f64 {
        let mut fw = FeedbackWait::new(cap_us);
        let gap = 10_000 / viewers;
        let (mut now, mut next, mut closed) = (0u64, gap, 0u64);
        while now < 1_000_000 {
            let from = now;
            now = match fw.closed_us() {
                Some(us) => now + us,
                None => next,
            };
            if fw.closed_us().is_some() && from >= 500_000 {
                closed += now - from;
            }
            let mut n = 0;
            while next <= now {
                n += 1;
                next += gap;
            }
            fw.looked(now, n);
        }
        closed as f64 / 500_000.0
    }

    #[test]
    fn waits_are_closed_only_while_enough_arrives() {
        assert_eq!(closed_share(1_000, 1), 0.0);
        assert_eq!(closed_share(1_000, 10), 0.0);
        assert!(closed_share(1_000, 30) > 0.99);
        assert!(closed_share(1_000, 1_000) > 0.99);
        assert_eq!(closed_share(0, 1_000), 0.0);
    }

    #[test]
    fn a_silence_opens_the_wait_again() {
        let mut fw = FeedbackWait::new(1_000);
        for ms in 1..200 {
            fw.looked(ms * 1_000, 10);
        }
        assert_eq!(fw.closed_us(), Some(1_000));
        fw.looked(400_000, 0);
        assert_eq!(fw.closed_us(), None);
    }

    /// A clock that stands still or a burst of any size breaks nothing.
    #[test]
    fn odd_clocks_and_bursts() {
        let mut fw = FeedbackWait::new(u32::MAX);
        fw.looked(5, usize::MAX >> 34);
        fw.looked(5, 0);
        fw.looked(1, 1);
        fw.looked(u64::MAX, 0);
        assert_eq!(fw.rate, 0);
    }
}
