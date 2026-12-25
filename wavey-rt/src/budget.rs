//! What a shard's command queue may hold: a number of commands, a number of
//! payload bytes and a number of broadcasts, counted in **one** atomic word.
//!
//! A producer reserves all of it in one step or nothing at all, and only then
//! puts the command into the queue, which has a slot for every reservation.
//! So a refused producer has never held anything, not even for a moment, and
//! a task that finds no room (see [`TaskGate`](crate::tasks::TaskGate)) may
//! rely on this: whatever stands in its way belongs to a command the shard
//! has yet to finish with, and the shard says so when it has.
//!
//! With a counter for each limit that was not so. A thread that had reserved
//! 31 MiB, found the queue full and was descheduled before it gave them back
//! made the budget look full to a task; the shard emptied the queue
//! meanwhile, the task went to sleep, and nobody woke it when the bytes came
//! back (`a_refused_thread_hides_no_room_from_a_task` in `tools/async-check`).

use crate::sync::{AtomicU64, Ordering, MAX_COMMANDS};

/// Payload bytes a shard holds for its sessions at most.
pub(crate) const MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;

const BYTES_BITS: u32 = 26;
const COMMAND_BITS: u32 = 10;
const BYTES: u64 = (1 << BYTES_BITS) - 1;
const COMMAND: u64 = 1 << BYTES_BITS;
const COMMANDS: u64 = ((1 << COMMAND_BITS) - 1) << BYTES_BITS;
const BROADCAST: u64 = 1 << (BYTES_BITS + COMMAND_BITS);
/// More broadcasts than this are not counted apart; no limit is larger.
pub(crate) const MAX_BROADCASTS: usize = (u64::MAX / BROADCAST) as usize;

const _: () = assert!(MAX_QUEUED_BYTES as u64 <= BYTES);
const _: () = assert!(MAX_COMMANDS < 1 << COMMAND_BITS);

/// Low to high: payload bytes, commands in the queue, broadcasts queued or
/// part-way through the shard's sessions.
#[derive(Default)]
pub(crate) struct Budget(AtomicU64);

impl Budget {
    /// Room for one command with `bytes` of payload, taken if there is any.
    /// `broadcasts`: the command is a broadcast and so many may be pending
    /// (at most [`MAX_BROADCASTS`]).
    #[inline]
    pub(crate) fn reserve(&self, bytes: usize, broadcasts: Option<usize>) -> bool {
        let mut held = self.0.load(Ordering::Relaxed);
        loop {
            let room = held & COMMANDS < (MAX_COMMANDS as u64) << BYTES_BITS
                && bytes <= MAX_QUEUED_BYTES - (held & BYTES) as usize
                && broadcasts.is_none_or(|most| held / BROADCAST < most as u64);
            if !room {
                return false;
            }
            let more = COMMAND + bytes as u64 + if broadcasts.is_some() { BROADCAST } else { 0 };
            // Acquire, with the shard's Release: the queue's slot that goes
            // with this place is seen to be free.
            match self.0.compare_exchange_weak(
                held,
                held + more,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(now) => held = now,
            }
        }
    }

    /// Shard: it took a command out of the queue and is done with `bytes`
    /// of it (none yet for a broadcast, see [`retire`](Self::retire)).
    #[inline]
    pub(crate) fn taken(&self, bytes: usize) {
        self.0.fetch_sub(COMMAND + bytes as u64, Ordering::Release);
    }

    /// Shard: it is done with a broadcast of `bytes`, sent to every session
    /// or dropped.
    #[inline]
    pub(crate) fn retire(&self, bytes: usize) {
        self.0.fetch_sub(BROADCAST + bytes as u64, Ordering::Release);
    }

    pub(crate) fn broadcasts(&self) -> usize {
        (self.0.load(Ordering::Relaxed) / BROADCAST) as usize
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        (self.0.load(Ordering::Relaxed) & BYTES) as usize
    }

    #[cfg(test)]
    pub(crate) fn commands(&self) -> usize {
        ((self.0.load(Ordering::Relaxed) & COMMANDS) >> BYTES_BITS) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_limit_holds_by_itself_and_a_refusal_takes_nothing() {
        let b = Budget::default();
        let held = |b: &Budget| (b.commands(), b.bytes(), b.broadcasts());

        // Bytes, to the last one.
        assert!(!b.reserve(MAX_QUEUED_BYTES + 1, None) && !b.reserve(usize::MAX, None));
        assert!(b.reserve(MAX_QUEUED_BYTES - 1, None));
        assert!(!b.reserve(2, None) && !b.reserve(2, Some(9)));
        assert_eq!(held(&b), (1, MAX_QUEUED_BYTES - 1, 0));
        assert!(b.reserve(1, Some(9)));
        assert!(!b.reserve(1, None) && b.reserve(0, None));
        assert_eq!(held(&b), (3, MAX_QUEUED_BYTES, 1));

        // A broadcast's bytes outlast its place in the queue.
        b.taken(MAX_QUEUED_BYTES - 1);
        b.taken(0);
        b.taken(0);
        assert_eq!(held(&b), (0, 1, 1));
        b.retire(1);
        assert_eq!(held(&b), (0, 0, 0));

        // Commands.
        for _ in 0..MAX_COMMANDS {
            assert!(b.reserve(3, None));
        }
        assert!(!b.reserve(0, None) && !b.reserve(0, Some(9)));
        assert_eq!(held(&b), (MAX_COMMANDS, 3 * MAX_COMMANDS, 0));
        for _ in 0..MAX_COMMANDS {
            b.taken(3);
        }

        // Broadcasts, which stay after they were taken from the queue.
        for _ in 0..1_000 {
            assert!(b.reserve(0, Some(1_000)));
            b.taken(0);
        }
        assert!(!b.reserve(0, Some(1_000)) && b.reserve(0, None));
        assert_eq!(held(&b), (1, 0, 1_000));
    }
}
