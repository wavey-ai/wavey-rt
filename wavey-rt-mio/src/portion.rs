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
//! With [`BY_ITSELF`] sessions or more, or if it is told to by
//! [`Engine::set_arrivals_among_reports`], a pass serves the sessions whose
//! deadline has come in portions, the earliest first. If those of a
//! portion had nothing to do but report and there are more, it looks whether
//! something has arrived. If not, it goes on: nothing is different then but
//! for the look, which is one short system call for [`PORTION`] reports or
//! more. If so, it ends and leaves the others where they are. The next pass
//! follows without a sleep, reads the datagram and leaves them once more, so
//! that the application has it at once. The one after that goes on with the
//! reports.
//!
//! With fewer sessions it is not the default because the smaller batches cost
//! thread time: where packets are sent back, about half of what the kept timer
//! (see `alarm`) saves there.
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

/// From so many sessions on an engine does it without being told: the smallest
/// of the numbers that were measured (64, 128, 192, 256, 384, 448, 512 and more)
/// from which on the tail gains and no cost was found. The tail gains from 192 on,
/// but with 384 sessions of audio that took the thread 6 to 7% more time and with
/// 448 3%. (From 512 on up to 4% is not excluded.)
const BY_ITSELF: usize = 512;

/// Nobody who is later than this (µs) is left to another pass.
const PUT_OFF_US: u64 = 1_000;

impl Engine {
    /// Whether a datagram that arrives while this engine makes the reports of
    /// many sessions is read among them (`Some(true)`) or after the last one
    /// (`Some(false)`). A choice between the slowest packets and the processor;
    /// without effect on io_uring. `None`, the default, leaves it to the
    /// engine: among them while it has 512 sessions or more.
    ///
    /// Measured on two Zen 5 servers over loopback, both ends in one process
    /// on epoll, medians of the paired differences with 95% intervals. Without
    /// it the p99 of the delay has two levels from 192 sessions on: whether
    /// their reports come together differs from run to run. 512 sessions of
    /// audio, 50 packets/s each: in 24 of 68 runs of 3 s the p99 was above
    /// 0.8 ms (up to 3.1), with it in none, for no more thread time (+0.2%, -2.6
    /// to +4.8). If they send back what they receive, in 37 of 68 and in 17,
    /// p99 0.33 ms earlier (0.03 to 0.60), thread time +0.7% (-3.4 to +4.3).
    /// With more it matters more: 1,024 of audio p99 2.3 ms earlier (2.0 to
    /// 2.6), thread time +2.1% (-1.9 to +6.7); 768 that send back p99 1.8 ms
    /// earlier (1.2 to 2.5), +2.2% (-0.6 to +3.5). Fan-out to 1,024 viewers of
    /// one engine, 24 frames/s of 10 kB (`engine_fan`) and 50 of 160 B
    /// (`runtime_fan`): no difference outside chance in the server's thread time
    /// (-1.3%, -4.6 to +3.6; +1.2%, -2.6 to +4.5) or in the p99.
    ///
    /// With fewer sessions it is worth asking for if the slowest packets count
    /// more than the processor. Audio, runs with a p99 above 0.8 ms without and
    /// with it, and thread time: 192 sessions 4 and 0 of 32, +3.8% (-1.7 to
    /// +12.7); 256 sessions 14 and 0 of 32, +3.8% (-2.0 to +7.5); 384 sessions
    /// 29 and 0 of 68, +6.1% (+1.7 to +11.3). (Again, 96 pairs each: 384 sessions
    /// 78 and 0, +6.9%, +1.7 to +10.4; 448 sessions 83 and 0, p99 1.6 ms earlier,
    /// +3.4%, +1.0 to +7.5.) Sent back: 256 sessions 9 and 0
    /// of 32, +5.7% (+0.1 to +9.0); 64 sessions with 12,800 packets/s in all,
    /// p99 29 µs and p99.9 84 µs earlier, +3.9%. With 8 it does nothing. An
    /// engine that hands what it receives from 64 sessions to an application
    /// gains nothing.
    pub fn set_arrivals_among_reports(&mut self, on: Option<bool>) {
        self.portions = on;
        self.left &= self.among_reports();
    }

    /// What was asked for, or else whether there are [`BY_ITSELF`] sessions. (That
    /// count only moves when one comes or goes, and to change over is free.)
    #[inline]
    fn among_reports(&self) -> bool {
        let sessions = self.slots.len() - self.free.len();
        self.portions.unwrap_or(sessions >= BY_ITSELF)
    }

    /// How many of the sessions whose deadline has come a pass serves first.
    #[inline]
    pub(crate) fn first_portion(&mut self) -> usize {
        let left = std::mem::take(&mut self.left);
        if self.ring_mode || !self.among_reports() {
            usize::MAX
        } else if left {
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
