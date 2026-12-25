//! Which sessions to look at for media, and when.
//!
//! Media for delivery at a playout time lies in its session until then, with
//! most sessions most of the time. To visit them all whenever the application
//! asks for media costs more than everything else an engine does: with 2,048
//! sessions and one datagram each, 64 visits a datagram.
//!
//! No new index is needed to visit only those that have something. The
//! engine's own (`Engine::deadlines`) has the time at which each session next
//! needs a turn, and the playout time of its next packet, or the end of the
//! wait for a missing one, is among what that is made from
//! (`Session::next_timeout_us`). So as long as this deadline is ahead there is
//! nothing to deliver, whatever it is for, and the session [`Waits`]. What can
//! end that:
//!
//! - The deadline comes. A pass serves the session and [`Held::place`]
//!   finds it due or gives it its next deadline. For an application that asks
//!   later than the last pass, or never makes one, [`Engine::queue_due_media`]
//!   takes the sessions whose deadline has passed out of the index.
//! - Something happens to the session: a datagram (one that fills a gap, comes
//!   before the packet that was next, or moves the clock), a new latency,
//!   media to send. All of it asks for a turn on the next pass
//!   (`Engine::schedule`), which decides anew. If the application asks for
//!   media before that pass, the session is visited: it is [`Stirred`].
//! - The application asks for an earlier time than before. Everybody is
//!   visited then, as the sessions it visited before have deadlines that were
//!   worked out for the later time. (The playout times among them are right
//!   for any time. The time to ask for a lost packet again may not be.)
//!
//! Whoever is not known to wait is visited, as every session with media once
//! was. A peer cannot make this dearer than that: its datagrams and timers move
//! its session between these states, each move costs the same however many
//! sessions there are, and an entry of the index is looked at once.
//!
//! [`Waits`]: Media::Waits
//! [`Stirred`]: Media::Stirred

use super::{Engine, SlotEntry};
use std::collections::VecDeque;

/// Where a session with received media is listed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Media {
    /// Nowhere: it has none.
    #[default]
    None,
    /// In `Engine::ready`: the next `drain_ready` visits it.
    Queued,
    /// In `Engine::deadlines`, at `SlotEntry::due`: nothing is due before.
    /// (While a pass serves the session, it is only in the pass's list.)
    Waits,
    /// In `Engine::due_now`: it waited, and something has happened since.
    Stirred,
}

impl Media {
    /// It has media and is not in `Engine::ready`.
    #[inline(always)]
    pub(crate) fn is_held(self) -> bool {
        matches!(self, Self::Waits | Self::Stirred)
    }
}

/// The sessions with media that are not in `Engine::ready`.
///
/// (With few branches: an engine of one session runs all of this from a cold
/// start for each datagram, and every one of them is mispredicted.)
#[derive(Default)]
pub(crate) struct Held {
    count: usize,
    /// No session that waits has an earlier deadline.
    from: u64,
    /// At least as many sessions as are `Stirred` and in `Engine::due_now`.
    stirred: usize,
    /// When the application last asked for media.
    asked: u64,
    /// Queue every session that has media, as the engine did before there was
    /// this module.
    #[cfg(test)]
    visit_all: bool,
}

impl Held {
    /// Lists the settled session of `e`, slot `idx`, which has media and is
    /// not in `ready`. `due` is the deadline it is about to be given.
    #[inline(always)]
    pub(crate) fn place(
        &mut self,
        e: &mut SlotEntry,
        idx: usize,
        due: Option<u64>,
        ready: &mut VecDeque<usize>,
    ) {
        let waits = due.filter(|&d| d != 0);
        #[cfg(test)]
        let waits = waits.filter(|_| !self.visit_all);
        let Some(d) = waits else {
            return self.queue(e, idx, ready);
        };
        self.count += usize::from(e.media == Media::None);
        e.media = Media::Waits;
        self.from = self.from.min(d);
    }

    /// Something has happened to the session of `e`, and it gets a turn on
    /// the next pass.
    #[inline(always)]
    pub(crate) fn stir(&mut self, e: &mut SlotEntry) {
        let held = e.media.is_held();
        e.media = if held { Media::Stirred } else { e.media };
        self.stirred += usize::from(held);
    }

    /// A pass takes over whatever is in `Engine::due_now` or has a deadline
    /// up to `now`. (A session that it does not get to asks again.)
    #[inline(always)]
    pub(crate) fn pass_begins(&mut self, now: u64) {
        self.stirred = 0;
        self.from = self.from.max(now.saturating_add(1));
    }

    /// Puts that session into `ready`.
    #[inline(always)]
    pub(crate) fn queue(&mut self, e: &mut SlotEntry, idx: usize, ready: &mut VecDeque<usize>) {
        self.count -= usize::from(e.media.is_held());
        e.media = Media::Queued;
        ready.push_back(idx);
    }
}

impl Engine {
    /// Some session holds received media, due or not.
    #[inline(always)]
    pub(crate) fn holds_media(&self) -> bool {
        !self.ready.is_empty() || self.held.count != 0
    }

    /// Session `idx` is asked for its media out of turn. It is in line for a
    /// visit as well from then on, also if that leaves it with none.
    #[inline(always)]
    pub(crate) fn unhold_media(&mut self, idx: usize) {
        let e = &mut self.slots[idx];
        if e.media.is_held() {
            self.held.queue(e, idx, &mut self.ready);
        }
    }

    /// Before the sessions in `ready` are visited at `now`: puts those there
    /// that may have media due by then.
    #[inline(always)]
    pub(crate) fn queue_due_media(&mut self, now: u64) {
        let back = now < std::mem::replace(&mut self.held.asked, now);
        let held = &mut self.held;
        let some = held.count != 0;
        held.from = if some { held.from } else { now.saturating_add(1) };
        if some & (back | (now >= held.from) | (held.stirred != 0)) {
            self.queue_due_media_now(now, back);
        }
    }

    /// `back`: the last call was for a later time, so everybody is visited.
    #[cold]
    #[inline(never)]
    fn queue_due_media_now(&mut self, now: u64, back: bool) {
        let (slots, held) = (&mut self.slots, &mut self.held);
        let mut stirred = std::mem::take(&mut held.stirred);
        for &idx in &self.due_now {
            if stirred == 0 {
                break;
            }
            let e = &mut slots[idx];
            if e.media == Media::Stirred {
                held.queue(e, idx, &mut self.ready);
                stirred -= 1;
            }
        }
        let until = if back { u64::MAX } else { now };
        if until < held.from {
            return;
        }
        // From here on whatever has a deadline up to `now` is in `ready`, or
        // has nothing. Those entries stay in the index for the next pass, but
        // are not looked at again.
        let from = std::mem::replace(&mut held.from, now.saturating_add(1));
        let mut look = |idx: usize| {
            let e = &mut slots[idx];
            if e.media == Media::Waits {
                held.queue(e, idx, &mut self.ready);
            }
        };
        match self.deadlines.first() {
            Some(&(d, idx)) if d <= until => look(idx),
            _ => return,
        }
        if self.deadlines.len() != 1 {
            let due = self.deadlines.range((from, 0)..=(until, usize::MAX));
            due.for_each(|&(_, idx)| look(idx));
        }
    }

    /// Session `idx` is removed.
    pub(crate) fn forget_media(&mut self, idx: usize) {
        match std::mem::take(&mut self.slots[idx].media) {
            Media::None => {}
            Media::Queued => self.ready.retain(|&i| i != idx),
            Media::Waits | Media::Stirred => self.held.count -= 1,
        }
    }
}

#[cfg(test)]
mod tests;
