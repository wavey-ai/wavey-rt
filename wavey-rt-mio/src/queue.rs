//! A bounded queue into an I/O thread, which must never wait.
//!
//! `std::sync::mpsc::sync_channel` makes it wait: `try_recv` spins while a
//! sender that has claimed a slot has not finished writing it (for as long
//! as the scheduler keeps that sender off its core), `try_send` spins
//! behind a receiver in the same way, and both take a lock when a thread
//! sleeps at the other end. Here an unfinished slot reads as empty, a slot
//! not yet emptied reads as full, and nobody can sleep in the queue: a
//! consumer that sleeps does so somewhere else and is woken by a
//! [`Doorbell`] or by a gate of its own.
//!
//! # Design
//!
//! Dmitry Vyukov's bounded queue with one consumer. A sender claims the
//! position at the tail with a compare-and-swap, writes its message into
//! the position's slot and marks the slot full; the consumer owns the head
//! and marks a slot empty for the position one lap ahead. The mark, or
//! stamp, is `2 * position` for "empty, for the sender of `position`" and
//! `2 * position + 1` for "holds the message of `position`", so it says
//! which thread may touch the slot, and that is one thread at a time. The
//! message itself sits in a `Mutex` that is therefore always free: locking
//! it is one uncontended atomic exchange, never a wait, and it is what
//! keeps this module free of `unsafe`. (`tools/model-check` runs this file
//! through the interleavings of small cases, without the mutex, and fails
//! if two threads can touch a message at once.)
//!
//! # Guarantees
//!
//! * Neither end ever waits for a thread that is not running. A sender
//!   tries again only when another sender's claim succeeded meanwhile.
//! * Each sender's messages arrive in the order it sent them, each once.
//! * Memory is the slots, allocated once.
//! * A message can be **hidden**: [`Receiver::try_recv`] says "empty" while
//!   the oldest claimed position is unfinished, also when later ones are
//!   finished. So a sender must tell the consumer *after* its message is
//!   in the queue (ring, notify). The sender that hides the others has yet
//!   to do that, so the consumer is told again when they come into view.

use std::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::TrySendError;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// On cache lines of its own: every sender writes it.
#[repr(align(128))]
struct Tail(AtomicUsize);

struct Slot<T> {
    stamp: AtomicUsize,
    message: Mutex<Option<T>>,
}

impl<T> Slot<T> {
    /// For the thread the stamp gives the slot to, so the lock is free.
    #[inline]
    fn message(&self) -> MutexGuard<'_, Option<T>> {
        self.message.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Shared<T> {
    tail: Tail,
    /// The consumer is gone.
    closed: AtomicBool,
    /// A power of two of them.
    slots: Box<[Slot<T>]>,
}

impl<T> Shared<T> {
    #[inline]
    fn slot(&self, position: usize) -> &Slot<T> {
        &self.slots[position & (self.slots.len() - 1)]
    }
}

/// The stamp of a slot that is empty and waits for `position`.
#[inline]
fn empty(position: usize) -> usize {
    position.wrapping_mul(2)
}

/// The stamp of a slot that holds the message of `position`.
#[inline]
fn full(position: usize) -> usize {
    empty(position) | 1
}

/// A queue of `capacity` messages, rounded up to a power of two.
pub fn bounded<T>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        tail: Tail(AtomicUsize::new(0)),
        closed: AtomicBool::new(false),
        slots: (0..capacity.max(1).next_power_of_two())
            .map(|position| Slot {
                stamp: AtomicUsize::new(empty(position)),
                message: Mutex::new(None),
            })
            .collect(),
    });
    (Sender(Arc::clone(&shared)), Receiver { shared, head: 0 })
}

/// Any number of threads send, each through its own clone or a shared one.
pub struct Sender<T>(Arc<Shared<T>>);

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Sender<T> {
    /// Queues `message`, or hands it back when the queue is full or its
    /// consumer gone. Never waits. The caller then tells the consumer.
    ///
    /// A message accepted while the consumer goes away is dropped with the
    /// queue, like those the consumer left in it; see
    /// [`is_closed`](Self::is_closed).
    #[inline]
    pub fn try_send(&self, message: T) -> Result<(), TrySendError<T>> {
        let shared = &*self.0;
        if self.is_closed() {
            return Err(TrySendError::Disconnected(message));
        }
        let mut position = shared.tail.0.load(Ordering::Relaxed);
        loop {
            let slot = shared.slot(position);
            let stamp = slot.stamp.load(Ordering::Acquire);
            let ahead = stamp.wrapping_sub(empty(position)) as isize;
            if ahead < 0 {
                // Still the message of one lap ago: not taken, or being
                // taken or written at this moment.
                return Err(TrySendError::Full(message));
            }
            if ahead > 0 {
                // Another sender has this position by now.
                position = shared.tail.0.load(Ordering::Relaxed);
                continue;
            }
            // The exchange only shares out positions: messages are handed
            // over by the stamps.
            match shared.tail.0.compare_exchange_weak(
                position,
                position.wrapping_add(1),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    *slot.message() = Some(message);
                    slot.stamp.store(full(position), Ordering::Release);
                    return Ok(());
                }
                Err(current) => position = current,
            }
        }
    }

    /// True once the consumer is gone. A sender that puts a `SeqCst` fence
    /// between a successful [`try_send`](Self::try_send) and this call and
    /// gets `false` knows that its message is taken or dropped, not left
    /// lying in the queue.
    #[inline]
    pub fn is_closed(&self) -> bool {
        self.0.closed.load(Ordering::Relaxed)
    }

    /// Messages the queue holds at most.
    pub fn capacity(&self) -> usize {
        self.0.slots.len()
    }
}

/// The one consumer. Dropping it closes the queue and drops what is in it.
pub struct Receiver<T> {
    shared: Arc<Shared<T>>,
    /// Position of the next message.
    head: usize,
}

impl<T> Receiver<T> {
    /// Messages the queue holds at most.
    pub fn capacity(&self) -> usize {
        self.shared.slots.len()
    }

    /// The next message; `None` when there is none, or when its sender has
    /// not finished writing it (and has therefore yet to tell this thread).
    /// Never waits.
    #[inline]
    pub fn try_recv(&mut self) -> Option<T> {
        if self.is_empty() {
            return None;
        }
        let slot = self.shared.slot(self.head);
        let message = slot.message().take();
        let next_lap = self.head.wrapping_add(self.shared.slots.len());
        slot.stamp.store(empty(next_lap), Ordering::Release);
        self.head = self.head.wrapping_add(1);
        message
    }

    /// True when [`try_recv`](Self::try_recv) would return `None` now.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.shared.slot(self.head).stamp.load(Ordering::Acquire) != full(self.head)
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Relaxed);
        // With the fence in `is_closed`'s contract: either the sender sees
        // the queue closed, or its message is seen (and dropped) here.
        fence(Ordering::SeqCst);
        // One lap, past the unfinished ones: they must not hide the rest.
        for _ in 0..self.shared.slots.len() {
            if self.try_recv().is_none() {
                self.head = self.head.wrapping_add(1);
            }
        }
    }
}

/// Tells a consumer that sleeps elsewhere that its queue has something, at
/// one wake-up for all messages that arrive before it looks.
///
/// The order of the calls is what loses no wake-up. A sender queues its
/// message and then [`ring`](Self::ring)s; the consumer
/// [`answer`](Self::answer)s and then empties the queue. If the sender
/// finds the bell ringing, the consumer has yet to answer, and the message
/// is visible to it when it does; otherwise the sender wakes it.
#[derive(Default)]
pub struct Doorbell(AtomicBool);

impl Doorbell {
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Sender, once its message is queued. True: wake the consumer.
    #[inline]
    #[must_use = "true means the consumer has to be woken"]
    pub fn ring(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }

    /// Consumer, before it empties the queue. False: nobody rang since the
    /// last answer, so there is nothing new. (A ring that this plain load
    /// just misses comes with a wake-up.)
    #[inline]
    pub fn answer(&self) -> bool {
        self.0.load(Ordering::Relaxed) && self.0.swap(false, Ordering::AcqRel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_its_capacity_and_keeps_the_order() {
        for (asked, holds) in [(0, 1), (1, 1), (2, 2), (3, 4), (256, 256)] {
            let (tx, mut rx) = bounded(asked);
            assert_eq!(tx.capacity(), holds);
            let mut next = 0u32;
            for lap in 0..5u32 {
                assert!(rx.is_empty() && rx.try_recv().is_none());
                // Part of a lap, so every slot sees every use.
                for i in 0..holds as u32 {
                    tx.try_send(lap * 1_000 + i).unwrap();
                }
                assert!(matches!(tx.try_send(9), Err(TrySendError::Full(9))));
                for i in 0..holds as u32 {
                    assert!(!rx.is_empty());
                    assert_eq!(rx.try_recv(), Some(lap * 1_000 + i));
                }
                for _ in 0..=lap {
                    tx.try_send(next).unwrap();
                    assert_eq!(rx.try_recv(), Some(next));
                    next += 1;
                }
            }
        }
    }

    /// The case the queue exists for, set up by hand: a sender is stopped
    /// between its claim and its message.
    #[test]
    fn an_unfinished_slot_reads_as_empty_and_hides_only_until_it_is_finished() {
        let (tx, mut rx) = bounded(2);
        // The claim of position 0, as `try_send` makes it.
        assert_eq!(tx.0.tail.0.fetch_add(1, Ordering::Relaxed), 0);
        assert_eq!(rx.try_recv(), None);
        tx.try_send("later").unwrap();
        assert_eq!(rx.try_recv(), None, "the finished message is behind it");
        // The queue is full: another sender is told so, it does not wait.
        assert!(matches!(tx.try_send("more"), Err(TrySendError::Full(_))));
        // The stopped sender goes on.
        *tx.0.slot(0).message() = Some("first");
        tx.0.slot(0).stamp.store(full(0), Ordering::Release);
        assert_eq!((rx.try_recv(), rx.try_recv()), (Some("first"), Some("later")));
        assert_eq!(rx.try_recv(), None);
    }

    #[test]
    fn positions_may_wrap_around() {
        let (tx, mut rx) = bounded(4);
        let start = usize::MAX - 5;
        rx.head = start;
        tx.0.tail.0.store(start, Ordering::Relaxed);
        for i in 0..4 {
            let at = start.wrapping_add(i);
            tx.0.slot(at).stamp.store(empty(at), Ordering::Relaxed);
        }
        for i in 0..40 {
            tx.try_send(i).unwrap();
            tx.try_send(i + 100).unwrap();
            assert_eq!((rx.try_recv(), rx.try_recv()), (Some(i), Some(i + 100)));
        }
    }

    #[test]
    fn a_dropped_receiver_drops_the_messages_and_closes() {
        let (tx, mut rx) = bounded(4);
        let token = Arc::new(());
        for _ in 0..4 {
            tx.try_send(token.clone()).unwrap();
        }
        drop(rx.try_recv());
        // An unfinished slot (position 4) in front of a finished one.
        assert_eq!(tx.0.tail.0.fetch_add(1, Ordering::Relaxed), 4);
        assert_eq!(Arc::strong_count(&token), 4);
        assert!(!tx.is_closed());
        drop(rx);
        assert_eq!(Arc::strong_count(&token), 1);
        assert!(tx.is_closed());
        let refused = tx.try_send(token.clone());
        assert!(matches!(refused, Err(TrySendError::Disconnected(_))));
        // What a sender finishes after that goes when the senders go.
        *tx.0.slot(4).message() = Some(token.clone());
        drop((refused, tx));
        assert_eq!(Arc::strong_count(&token), 1);
    }

    /// Eight senders through a queue much smaller than what they send.
    #[test]
    fn every_message_arrives_once_and_in_its_senders_order() {
        const SENDERS: u32 = 8;
        const EACH: u32 = if cfg!(miri) { 60 } else { 40_000 };
        let (tx, mut rx) = bounded(16);
        let bell = Arc::new(Doorbell::new());
        std::thread::scope(|s| {
            for who in 0..SENDERS {
                let (tx, bell) = (tx.clone(), bell.clone());
                let me = std::thread::current();
                s.spawn(move || {
                    for i in 0..EACH {
                        let mut message = (who, i, Box::new(i));
                        while let Err(e) = tx.try_send(message) {
                            let TrySendError::Full(back) = e else {
                                panic!("closed");
                            };
                            message = back;
                            std::thread::yield_now();
                        }
                        if bell.ring() {
                            me.unpark();
                        }
                    }
                });
            }
            let mut next = [0u32; SENDERS as usize];
            let mut left = SENDERS * EACH;
            while left != 0 {
                // Sleeps without a limit: a lost wake-up hangs the test.
                while !bell.answer() {
                    std::thread::park();
                }
                while let Some((who, i, copy)) = rx.try_recv() {
                    assert_eq!((i, *copy), (next[who as usize], i), "sender {who}");
                    next[who as usize] += 1;
                    left -= 1;
                }
            }
        });
        assert!(rx.is_empty());
    }
}
