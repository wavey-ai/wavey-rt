//! Waking up in time for media.
//!
//! An engine that holds media for a playout time sleeps until the first of
//! it is due, and two things make that sleep end late:
//!
//! - Linux ends the timeout of a poll up to 50 µs late, so that one wake-up
//!   may serve several timers (the *timer slack* of the thread). The timer of
//!   an `io_uring` has none.
//! - To fall asleep and wake up takes several microseconds. A sleep that is
//!   to last less than that is over too late, and costs as much processor time
//!   as it saves.
//!
//! An engine that visits every session with media is busy for so long that
//! much of it falls due before it comes to sleep. Now that it does not (see
//! `held`), [`Engine::prepare_wait`] sees to both. Only for an engine that
//! holds media: a server that sends to many waits as it always did.
//!
//! It takes both. With less slack alone the thread wakes up for one packet
//! after the other, which with few sessions costs more processor time than the
//! visits did; and with the look alone every packet that a sleep is for is
//! 50 µs late. (Measured on a Zen 5; the commit that added this file has the
//! figures.)
//!
//! An engine whose sessions all deliver at once keeps its slack. What it holds
//! waits behind a missing packet, and nobody asked for the moment at which that
//! wait ends. With less slack its thread woke up more often and took fewer
//! packets each time: without it a receiver of 64 sessions with 5% loss takes
//! 13 to 17% less processor time, and its p99 stays the same (a Zen 5, 26
//! December 2026).

use crate::Engine;
use std::time::Duration;

/// With less than this left there is no sleep but a look at the sockets, and
/// another pass: at most this long for each deadline, which is what the sleep
/// would have cost. (A peer that chooses its playout times so that there is
/// always so little left has to send 100,000 packets a second for it.)
const LOOK: Duration = Duration::from_micros(10);

/// An engine's part in the timer slack of the thread that drives it. (The
/// slack goes back to what it was when the engine is dropped on that thread.)
#[derive(Default)]
pub(crate) struct Punctual {
    #[cfg(target_os = "linux")]
    changed: bool,
}

impl Engine {
    /// Call it right before the thread sleeps in a poll, with the timeout it
    /// is going to use ([`next_timeout`](Self::next_timeout), or less), and
    /// sleep for what it returns: media held for its playout time is then
    /// delivered within a few microseconds of it. [`turn`](Self::turn) does
    /// this itself.
    ///
    /// If no session holds media it does nothing and returns `timeout`. If
    /// one does, it returns zero for a timeout of less than 10 µs, which is
    /// too short to sleep. And on Linux it sets the calling thread's timer
    /// slack, the time by which its sleeps may end late, from the 50 µs that
    /// are the kernel's default to 5 µs, unless all sessions deliver at once
    /// ([`Immediate`](wavey_rt_core::DeliveryMode::Immediate)): what they hold
    /// waits for a missing packet, not for a time (`PR_SET_TIMERSLACK`; no privilege is
    /// needed). It stays so until the engine is dropped on that thread, and a
    /// thread started from it in the meantime has the same. A thread with any
    /// other slack than the default, as one that has chosen its own, keeps it.
    #[inline]
    pub fn prepare_wait(&mut self, timeout: Option<Duration>) -> Option<Duration> {
        if !self.held.any() {
            return timeout;
        }
        #[cfg(target_os = "linux")]
        if self.held.for_playout() {
            self.punctual.see_to_slack();
        }
        timeout.map(|t| if t < LOOK { Duration::ZERO } else { t })
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
pub(crate) use slack::changes as slack_changes;

#[cfg(target_os = "linux")]
mod slack {
    use super::Punctual;
    use crate::os::libc;
    use std::cell::Cell;
    use std::ffi::{c_int, c_ulong};

    /// The kernel's default (ns).
    pub const DEFAULT: c_int = 50_000;
    pub const OURS: c_int = 5_000;

    thread_local! {
        /// An engine has set this thread's slack, or found that it is not to.
        static SEEN_TO: Cell<bool> = const { Cell::new(false) };
        /// How often this module has changed it.
        static CHANGES: Cell<u32> = const { Cell::new(0) };
    }

    /// A number that is another one after an engine has changed the calling
    /// thread's slack: for whoever keeps the slack (`alarm`).
    #[cfg_attr(not(target_pointer_width = "64"), allow(dead_code))]
    #[cfg_attr(wavey_rt_scan, allow(dead_code))]
    pub(crate) fn changes() -> u32 {
        CHANGES.get()
    }

    /// The calling thread's. (Zero for one with a real-time priority, which
    /// has none.)
    pub fn get() -> c_int {
        const NONE: c_ulong = 0;
        // SAFETY: the call reads a number that belongs to the calling thread.
        unsafe { libc::prctl(libc::PR_GET_TIMERSLACK, NONE, NONE, NONE, NONE) }
    }

    pub fn set(ns: c_int) -> bool {
        const NONE: c_ulong = 0;
        CHANGES.set(CHANGES.get().wrapping_add(1));
        // SAFETY: the call changes nothing but a number that belongs to the
        // calling thread.
        unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, ns as c_ulong, NONE, NONE, NONE) == 0 }
    }

    impl Punctual {
        #[inline(always)]
        pub fn see_to_slack(&mut self) {
            if !SEEN_TO.get() {
                self.see_to_it_now();
            }
        }

        #[cold]
        fn see_to_it_now(&mut self) {
            SEEN_TO.set(true);
            self.changed |= get() == DEFAULT && set(OURS);
        }
    }

    impl Drop for Punctual {
        fn drop(&mut self) {
            // (On another thread than the engine's own that one keeps it.)
            if self.changed && SEEN_TO.replace(false) && get() == OURS {
                set(DEFAULT);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
