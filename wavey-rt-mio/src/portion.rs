//! Reports to many peers, and the datagrams that arrive while they are made.
//!
//! A session that receives reports to its peer every 10 ms, counted from the
//! pass that made its last report. So sessions that one pass has served are
//! due together from then on, and as a pass takes whatever is due, one that
//! comes a little late takes more of them in. In an engine that receives for
//! 64 sessions one pass often makes the reports of most of them. That is good:
//! it saves wake-ups and system calls. But it takes 0.1 to 0.4 ms, and a
//! datagram that arrived meanwhile lay in the socket until the last report was
//! made. For an engine that sends back what it receives these were nearly all
//! of its slowest packets.
//!
//! With [`Engine::set_arrivals_among_reports`] a pass serves the sessions
//! whose deadline has come in portions, the earliest first. If those of a
//! portion had nothing to do but report and there are more, it looks whether
//! something has arrived. If not, it goes on: nothing is different then but
//! for the look, which is one short system call for [`PORTION`] reports or
//! more. If so, it ends and leaves the others where they are. The next pass
//! follows without a sleep, reads the datagram and leaves them once more, so
//! that the application has it at once. The one after that goes on with the
//! reports.
//!
//! It is not the default because the smaller batches cost thread time where
//! packets are sent back: about half of what the kept timer (see `alarm`)
//! saves there.
//!
//! Who is served later by that: the sessions behind a portion that only
//! reported, by the time it takes to read and handle what has arrived. Once
//! one of a portion had media to send or holds some, the pass serves everybody
//! without a look, as it always did: the viewers of a server share full
//! batches that way, and none of them waits for what its engine receives. The
//! same if somebody is late by more than [`PUT_OFF_US`], or the kernel takes
//! no datagrams at the moment. So an engine that cannot keep up, or whose
//! application takes long between two passes, serves as many as before.
//!
//! An engine on io_uring does none of this. What arrives there need not show
//! in the socket, and to ask the ring is to send what is ready.

use crate::Engine;
use std::io;

/// At least so many reports are made before the socket is looked at: some
/// 30 µs.
const PORTION: usize = 8;

/// The sessions of an engine are at most so many portions, or little more. Each
/// time a pass ends early the reports leave in a smaller batch, and what has
/// arrived is read by itself. With 512 sessions of audio, for which a datagram
/// arrives every 40 µs, portions of 8 took the thread a third more time.
const PORTIONS: usize = 8;

/// Nobody who is later than this (µs) is left to another pass.
const PUT_OFF_US: u64 = 1_000;

impl Engine {
    /// Whether a datagram that arrives while this engine makes the reports of
    /// many sessions is read among them (`true`) or after the last one
    /// (`false`, the default). A choice between the slowest packets and the
    /// processor; without effect on io_uring.
    ///
    /// Measured on two Zen 5 servers over loopback, both ends in one process
    /// on epoll and with this setting, medians of the paired differences with
    /// 95% intervals. 64 sessions whose packets are sent back, 12,800
    /// packets/s: 5.0% more thread time (3.5 to 7.3), p99 of the delay 7 µs
    /// earlier (1 to 18), p99.9 45 µs earlier (24 to 92). (In a later
    /// comparison 3.8%, 41 µs and 102 µs, and with only the engine that sends
    /// back set to it 3.9%, 29 µs and 84 µs.) At the same packet rate it does
    /// nothing with 8 sessions, and with 256 the p99.9 of 1.05 ms is 0.34 ms
    /// earlier (0.01 to 0.79). 512 sessions of audio: no more thread
    /// time (-3.5 to +6.4%), and the p99 stays below 0.8 ms (96 runs of 3 s).
    /// Without it that is so in little more than half of the runs; in 57 of
    /// 128 it was 1.2 to 3.1 ms. An engine that hands what it receives to an
    /// application (`erecv`) gains nothing: p99.9 was 10 µs later (3 to 50) in
    /// one comparison and no different in others. Nor does a server's fan-out.
    pub fn set_arrivals_among_reports(&mut self, on: bool) {
        self.portions = on;
        self.left &= on;
    }

    /// How many of the sessions whose deadline has come a pass serves first.
    #[inline]
    pub(crate) fn first_portion(&mut self) -> usize {
        if !self.portions || self.ring_mode {
            usize::MAX
        } else if std::mem::take(&mut self.left) {
            0
        } else {
            self.portion()
        }
    }

    #[inline]
    fn portion(&self) -> usize {
        // (Nearly every session has a deadline.)
        PORTION.max(self.deadlines.len() / PORTIONS)
    }

    /// Before its turn: session `idx`, whose deadline has come, has no media
    /// to send and holds none. (Then it reports, asks for a lost packet or
    /// lets its peer know that it is there.)
    #[inline]
    pub(crate) fn only_reports(&self, idx: usize) -> bool {
        let e = &self.slots[idx];
        let s = e.session.as_deref();
        !e.unsettled && s.is_none_or(|s| !s.has_unsent_media() && !s.has_buffered_media())
    }

    /// The pass at `now` has served `portion` sessions that only reported, and
    /// there are more: how many it serves next. `None`: it ends without them.
    /// (They stay in `Engine::deadlines`, so `next_timeout` is zero.)
    pub(crate) fn next_portion(&mut self, now: u64, portion: usize) -> Option<usize> {
        let &(due, _) = self.deadlines.first()?;
        if self.blocked || now.saturating_sub(due) > PUT_OFF_US {
            return Some(usize::MAX);
        }
        if portion != 0 {
            if !self.something_arrived() {
                return Some(self.portion());
            }
            // The next pass reads it, also if the caller does not poll for a
            // wait of zero.
            self.rx_ready = true;
            self.left = true;
        }
        self.held.pass_leaves(due);
        None
    }

    fn something_arrived(&mut self) -> bool {
        if self.read_again {
            return true;
        }
        match self.sock.peek_from(&mut [0]) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
            // (Windows: the datagram is longer than that.)
            #[cfg(not(windows))]
            Err(e) => {
                // Whoever reads next does not see it again.
                self.send_error.get_or_insert(e);
                true
            }
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests;
