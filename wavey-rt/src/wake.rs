//! Coalesced wake-ups for an I/O thread that parks in a poll.
//!
//! Application threads hand work to an I/O thread through a queue and must
//! get it out of its poll. Writing the poll's waker for every item costs a
//! system call per item (an eventfd write on Linux, a kevent on macOS), even
//! when the thread is already running. A [`WakeGate`] makes that at most one
//! system call per sleep of the I/O thread, however many items and producer
//! threads there are, and none at all while it is awake.
//!
//! # Protocol
//!
//! The I/O thread, before it blocks:
//!
//! 1. [`arm`](WakeGate::arm): `sleeping = true`, then a full fence;
//! 2. looks at its queues once more; if it finds work it
//!    [`disarm`](WakeGate::disarm)s and does not block;
//! 3. blocks in the poll, and calls `disarm` when the poll returns.
//!
//! A producer, after its item is in the queue:
//!
//! 1. a full fence;
//! 2. [`notify`](WakeGate::notify): if `sleeping` is set, clear it and write
//!    the waker.
//!
//! # Why no wake-up is lost
//!
//! Take one item and the sleep that could miss it. Both sides do "write, full
//! fence, read": the producer writes the queue and reads `sleeping`; the I/O
//! thread writes `sleeping` and reads the queue. With a full fence between
//! each side's write and its read, the two reads cannot both see the old
//! state (the store-buffering outcome is exactly what the fence forbids,
//! whatever orderings the queue itself uses for its own words). So either
//!
//! * the producer sees `sleeping == true`: it writes the waker. The poll
//!   then returns at once or is cut short; a waker written before the thread
//!   blocks stays pending, so the order of the write and the block does not
//!   matter; or
//! * the I/O thread's second look finds the item and it does not block.
//!
//! A push that is still in progress when the I/O thread looks belongs to a
//! producer that has not reached its fence yet; it will run `notify`
//! afterwards and falls under the first case. That covers the items such a
//! push hides as well ([`wavey_rt_mio::queue`]: finished ones behind an
//! unfinished one are not found by a look): they come into view with the
//! push that hid them, and the thread is told of that one.
//!
//! Only one producer per sleep can turn `sleeping` from true to false (it is
//! a swap), so a sleep costs at most one waker write. A producer that finds
//! `sleeping == false` after the thread woke for another reason is fine as
//! well: the thread is awake and looks at the queue (step 2) before any
//! later block.
//!
//! The opposite error, a wake-up nobody needed, is possible and harmless: a
//! producer can clear the flag and write the waker just as the thread's
//! second look finds the item. The next poll then returns immediately once.

use std::sync::atomic::{fence, AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::TrySendError;
use std::sync::Arc;
use wavey_rt_mio::{queue, Waker};

/// Keeps a value on cache lines of its own (two lines: adjacent-line
/// prefetchers pull the neighbour in as well).
#[derive(Default)]
#[repr(align(128))]
pub(crate) struct CachePadded<T>(pub T);

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

/// See the module documentation.
pub(crate) struct WakeGate {
    /// Read by every producer on every send, written by the I/O thread
    /// twice per sleep and by one producer per sleep.
    sleeping: CachePadded<AtomicBool>,
    waker: Arc<Waker>,
    /// Waker system calls issued by [`notify`](Self::notify).
    wakes: AtomicU64,
}

impl WakeGate {
    pub(crate) fn new(waker: Arc<Waker>) -> Self {
        Self {
            sleeping: CachePadded(AtomicBool::new(false)),
            waker,
            wakes: AtomicU64::new(0),
        }
    }

    /// Producer side: call after the item is in the queue.
    #[inline]
    pub(crate) fn notify(&self) {
        fence(Ordering::SeqCst);
        // The plain load keeps the line shared between producers while the
        // I/O thread is awake; only the one that wins the swap writes.
        if self.sleeping.load(Ordering::Relaxed) && self.sleeping.swap(false, Ordering::SeqCst) {
            self.wakes.fetch_add(1, Ordering::Relaxed);
            let _ = self.waker.wake();
        }
    }

    /// Producer side: puts `item` into the I/O thread's queue and tells the
    /// thread. `Ok(false)`: the thread ended just now. It may not have seen
    /// the item, which then lies in the queue for good, so nobody must wait
    /// for an answer to it. An `item` that was refused comes back.
    #[inline]
    pub(crate) fn send<T>(
        &self,
        queue: &queue::Sender<T>,
        item: T,
    ) -> Result<bool, TrySendError<T>> {
        queue.try_send(item)?;
        // (With the fence that `is_closed` asks for.)
        self.notify();
        Ok(!queue.is_closed())
    }

    /// Wakes the I/O thread whatever its state (shutdown).
    pub(crate) fn wake_now(&self) {
        let _ = self.waker.wake();
    }

    /// I/O thread: announce the intent to block. The caller must look at
    /// its queues again after this and before blocking.
    #[inline]
    pub(crate) fn arm(&self) {
        self.sleeping.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// I/O thread: it is running again (or decided not to block).
    #[inline]
    pub(crate) fn disarm(&self) {
        self.sleeping.store(false, Ordering::SeqCst);
    }

    /// Waker system calls issued so far.
    pub(crate) fn wakes(&self) -> u64 {
        self.wakes.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wavey_rt_mio::{Events, Poll, Token};
    use std::sync::mpsc::TrySendError;
    use std::time::{Duration, Instant};

    /// Eight producers, 10,000 items, a consumer that parks with no timeout
    /// whenever its queue is empty: a single lost wake-up leaves an item in
    /// the queue for good and the test times out. Producers pause at random
    /// so the consumer really goes to sleep thousands of times, which is
    /// where the race window is.
    #[test]
    fn no_wake_up_is_lost_under_contention_and_sleeps_cost_one_wake_each() {
        const PRODUCERS: u64 = 8;
        const PER: u64 = if cfg!(miri) { 40 } else { 1_250 };
        let mut poll = Poll::new().unwrap();
        let gate = Arc::new(WakeGate::new(Arc::new(
            Waker::new(poll.registry(), Token(0)).unwrap(),
        )));
        let (tx, mut rx) = wavey_rt_mio::queue::bounded::<(u64, Instant)>(64);
        let mut handles = Vec::new();
        for p in 0..PRODUCERS {
            let (tx, gate) = (tx.clone(), gate.clone());
            handles.push(std::thread::spawn(move || {
                let mut rng = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(p + 1);
                for i in 0..PER {
                    let mut item = (p * PER + i, Instant::now());
                    loop {
                        match tx.try_send(item) {
                            Ok(()) => break,
                            Err(TrySendError::Full(back)) => {
                                item = back;
                                std::thread::yield_now();
                            }
                            Err(_) => return,
                        }
                    }
                    gate.notify();
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    match rng % 8 {
                        0 => std::thread::sleep(Duration::from_micros(rng % 300)),
                        1..=3 => std::thread::yield_now(),
                        _ => {}
                    }
                }
            }));
        }
        drop(tx);

        let mut events = Events::with_capacity(8);
        let mut seen = vec![false; (PRODUCERS * PER) as usize];
        let mut got = 0u64;
        let mut arms = 0u64;
        let mut parks = 0u64;
        let mut worst = Duration::ZERO;
        let deadline = Instant::now() + Duration::from_secs(60);
        while got < PRODUCERS * PER {
            assert!(Instant::now() < deadline, "stalled with {got} items: a wake-up was lost");
            let mut take = |(id, at): (u64, Instant)| {
                assert!(!std::mem::replace(&mut seen[id as usize], true));
                worst = worst.max(at.elapsed());
                got += 1;
            };
            while let Some(item) = rx.try_recv() {
                take(item);
            }
            gate.arm();
            arms += 1;
            if let Some(item) = rx.try_recv() {
                gate.disarm();
                take(item);
                continue;
            }
            if got == PRODUCERS * PER {
                gate.disarm();
                break;
            }
            // Long enough that a lost wake-up shows as a stall, short enough
            // that the assertion above reports it instead of a hung test.
            poll.poll(&mut events, Some(Duration::from_secs(5))).unwrap();
            assert!(
                !events.is_empty(),
                "parked with {got} items and nobody woke the consumer"
            );
            parks += 1;
            gate.disarm();
        }
        for h in handles {
            h.join().unwrap();
        }
        // One producer at most clears the flag each time it is set.
        assert!(
            gate.wakes() <= arms,
            "{} waker writes for {arms} sleeps",
            gate.wakes()
        );
        assert!(
            parks > 0 || cfg!(miri),
            "the consumer never slept: the test did not test"
        );
        assert!(
            worst < Duration::from_secs(5),
            "an item waited {worst:?}"
        );
    }

    /// Nothing is written to the waker while the consumer is awake.
    #[test]
    fn an_awake_consumer_is_never_woken() {
        let poll = Poll::new().unwrap();
        let gate = WakeGate::new(Arc::new(Waker::new(poll.registry(), Token(0)).unwrap()));
        for _ in 0..1_000 {
            gate.notify();
        }
        assert_eq!(gate.wakes(), 0);
        gate.arm();
        for _ in 0..1_000 {
            gate.notify();
        }
        assert_eq!(gate.wakes(), 1);
    }
}
