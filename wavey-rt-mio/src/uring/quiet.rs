//! A wait that arriving datagrams do not end ([`Ring::submit_and_wait_quiet`]).
//!
//! `io_uring_enter` cannot do this: it counts completions and does not tell a
//! datagram from a wake-up. So the thread sleeps in an epoll of its own that
//! holds nothing but the waker's eventfd. That works because a ring with
//! `DEFER_TASKRUN` receives only inside an enter of its thread: a datagram
//! that arrives meanwhile is noted by the kernel, which wakes nobody as no
//! thread waits in the ring, and the enter that follows the sleep takes all
//! of them at once.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::Ring;

/// The same number on every architecture (Linux 5.11).
const SYS_EPOLL_PWAIT2: libc::c_long = 441;
const EPOLL_CLOEXEC: libc::c_int = 0o2_000_000;
const EPOLL_CTL_ADD: libc::c_int = 1;
const EPOLLIN: u32 = 1;
const EPOLLET: u32 = 1 << 31;

/// More than a waker needs from waking the sleeper to telling the ring.
const WAKE_LAG: Duration = Duration::from_micros(200);

/// Where a ring's thread sleeps in quiet waits.
#[derive(Default)]
pub(super) enum Quiet {
    /// Not asked for yet.
    #[default]
    Unused,
    /// An epoll with the waker's eventfd, edge-triggered: nobody reads the
    /// eventfd (the ring polls it), so its level would stay up for good.
    Ready(OwnedFd),
    /// The kernel or a seccomp filter refuses it.
    Refused,
}

fn open(waker: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: no pointers; the result is checked and then owned.
    let ep = unsafe { libc::epoll_create1(EPOLL_CLOEXEC) };
    if ep < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `ep` is a fresh descriptor nobody else owns.
    let ep = unsafe { OwnedFd::from_raw_fd(ep) };
    let mut ev = libc::epoll_event {
        events: EPOLLIN | EPOLLET,
        u64: 0,
    };
    // SAFETY: both descriptors are open, `ev` lives through the call.
    if unsafe { libc::epoll_ctl(ep.as_raw_fd(), EPOLL_CTL_ADD, waker, &mut ev) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ep)
}

/// Sleeps until `ep` reports something, a signal comes or `timeout` passes.
fn sleep(ep: RawFd, timeout: Duration) -> io::Result<()> {
    // `struct __kernel_timespec`: two 64-bit fields on every architecture.
    let ts: [i64; 2] = [
        i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
        i64::from(timeout.subsec_nanos()),
    ];
    let mut ev = libc::epoll_event { events: 0, u64: 0 };
    // SAFETY: `ev` has room for the one event asked for, `ts` is a kernel
    // timespec, both outlive the call; no signal mask is passed.
    let n = unsafe {
        libc::syscall(
            SYS_EPOLL_PWAIT2,
            ep,
            &raw mut ev,
            1 as libc::c_int,
            ts.as_ptr(),
            ptr::null::<libc::c_void>(),
            8usize,
        )
    };
    if n >= 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.kind() {
        io::ErrorKind::Interrupted => Ok(()),
        _ => Err(e),
    }
}

impl Ring {
    /// As [`Ring::submit_and_wait`]`(1, Some(timeout))`, but datagrams that
    /// arrive do not end the wait: only this ring's [`Waker`](super::Waker)
    /// and the timeout do. Everything that arrived meanwhile is among the
    /// completions when it returns.
    ///
    /// For a thread that sends to many peers and hears from each of them all
    /// the time (acknowledgements, loss reports): it reads what they said when
    /// it has something else to do, or after `timeout` at the latest, instead
    /// of being woken for every report. What arrives waits that long in the
    /// sockets' receive buffers, so these must hold it.
    ///
    /// What is queued is submitted before the sleep, and a datagram that such
    /// a submit happens to bring waits for the end of the sleep too. If one of
    /// the sends failed there is no sleep, as in the ordinary wait: a full
    /// socket is to be offered its datagrams again soon. A wake that is
    /// already pending is not slept through either.
    /// ([`Event::Wake`](super::Event::Wake) itself may come with the next
    /// call, which then does not sleep.)
    ///
    /// A signal ends the wait early, as it does the ordinary one.
    ///
    /// Two system calls where the ordinary wait has one, or three with sends
    /// queued. It pays when it saves several wake-ups: see
    /// [`FeedbackWait`](crate::FeedbackWait).
    ///
    /// On a ring without [`Ring::defer_taskrun`] (before Linux 6.1), without a
    /// [`Ring::waker`], or where the kernel refuses the epoll this needs, it
    /// is the ordinary wait, which datagrams end.
    pub fn submit_and_wait_quiet(&mut self, timeout: Duration) -> io::Result<usize> {
        let Some(wake) = self
            .rx
            .wake
            .as_ref()
            .filter(|_| self.defer_taskrun && !self.shut)
        else {
            return self.submit_and_wait(1, Some(timeout));
        };
        if let Quiet::Unused = self.quiet {
            self.other_syscalls += 2;
            self.quiet = open(wake.fd.as_raw_fd()).map_or(Quiet::Refused, Quiet::Ready);
        }
        if let Quiet::Refused = self.quiet {
            return self.submit_and_wait(1, Some(timeout));
        }
        // (Not enabled yet: the submit does that, and arms the receives.)
        if !self.live || self.wants_submit() {
            let ready = self.submit()?;
            if self.tx.sq_pending() != 0 {
                // The kernel takes no more before completions are reaped.
                return Ok(ready);
            }
        }
        let mut failed = false;
        self.failed_sends(|_, _| failed = true);
        if failed {
            return Ok(self.ready());
        }
        let pending = |w: &super::WakeShared| w.pending.load(Ordering::Acquire);
        let crowded = self.rx.refresh_tail() > self.rx.cq_entries / 2;
        if let (Quiet::Ready(ep), Some(wake), false) = (&self.quiet, &self.rx.wake, crowded) {
            // A wake that comes after this look finds the epoll armed.
            if !pending(wake) && !timeout.is_zero() {
                if let Err(e) = sleep(ep.as_raw_fd(), timeout) {
                    match e.raw_os_error() {
                        Some(libc::ENOSYS | libc::EPERM) => self.quiet = Quiet::Refused,
                        _ => return Err(e),
                    }
                    return self.submit_and_wait(1, Some(timeout));
                }
                self.quiet_waits += 1;
            }
        }
        // Not `submit`: with completions from before the sleep at hand that
        // would leave what came during it to the kernel.
        let woken = self.rx.wake.as_ref().is_some_and(|w| pending(w));
        if self.kernel_has_work() || woken {
            self.rx.publish();
            // The write that woke this thread may still be on its way to the
            // ring: with nothing else to report, that is waited for.
            let min = u32::from(woken && self.rx.refresh_tail() == 0);
            let rc = self.enter(0, min, Some(WAKE_LAG));
            self.after_enter(rc)?;
        }
        Ok(self.rx.refresh_tail() as usize)
    }

    /// Sleeps made by [`Ring::submit_and_wait_quiet`] that datagrams could not
    /// end, each one system call that [`Stats::enters`](super::Stats::enters)
    /// does not count.
    pub fn quiet_waits(&self) -> u64 {
        self.quiet_waits
    }

    /// `false` where datagrams end every wait of this ring's thread: they do
    /// without `DEFER_TASKRUN`, and once the kernel has refused the epoll.
    pub(crate) fn can_be_quiet(&self) -> bool {
        self.defer_taskrun && !matches!(self.quiet, Quiet::Refused)
    }

    /// As if the kernel had refused the epoll.
    #[cfg(test)]
    pub(crate) fn refuse_quiet(&mut self) {
        self.quiet = Quiet::Refused;
    }
}
