//! Bounded hand-off from an I/O thread to application threads, and a
//! lock-free published snapshot of session statistics.
//!
//! # [`Mailbox`]
//!
//! One producer (the I/O thread), any number of consumers. The producer
//! never blocks: it takes the lock with a bounded number of `try_lock`
//! attempts and, if a consumer was descheduled inside its few-instruction
//! critical section, gets the item back to try again on its next pass. The
//! queue has a limit in items and in bytes; what happens at the limit is the
//! producer's choice per call:
//!
//! * [`push_evicting`](Mailbox::push_evicting) drops the **oldest** queued
//!   items to make room and counts them (media: the newest frame is the one
//!   worth having);
//! * [`push_or_refuse`](Mailbox::push_or_refuse) keeps what is queued and
//!   hands the new item back (accepted connections).
//!
//! Consumers block on a condition variable. The producer signals it only
//! when a consumer is actually waiting, so a frame delivered to a busy or
//! polling consumer costs no system call.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

/// `try_lock` attempts before the producer gives up for this pass. A
/// consumer holds the lock for a pop (tens of nanoseconds), so a few dozen
/// spins outlast every holder that is actually running.
const PRODUCER_SPINS: u32 = 64;

struct Inner<T> {
    queue: VecDeque<(T, usize)>,
    bytes: usize,
    /// Consumers blocked in `pop_wait` right now.
    waiting: u32,
    /// The producer is gone: consumers drain what is queued, then stop.
    closed: bool,
}

pub(crate) struct Mailbox<T> {
    inner: Mutex<Inner<T>>,
    ready: Condvar,
    max_items: usize,
    max_bytes: usize,
    /// Items queued, written under the lock after every change, so the
    /// producer can tell without the lock whether there is room.
    queued: AtomicUsize,
    /// Items dropped by `push_evicting` (or by the producer on its behalf).
    dropped: AtomicU64,
    /// The consuming handle was dropped: the producer should stop.
    abandoned: AtomicBool,
}

/// Why a consumer got nothing.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Empty {
    /// Nothing arrived in time.
    Timeout,
    /// The producer is gone and the queue is drained.
    Closed,
}

/// Why `push_or_refuse` handed the item back.
pub(crate) enum Refused<T> {
    /// The queue is at its limit.
    Full(T),
    /// The lock was held; try again next pass.
    Busy(T),
}

impl<T> Mailbox<T> {
    pub(crate) fn new(max_items: usize, max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                queue: VecDeque::new(),
                bytes: 0,
                waiting: 0,
                closed: false,
            }),
            ready: Condvar::new(),
            max_items: max_items.max(1),
            max_bytes,
            queued: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
            abandoned: AtomicBool::new(false),
        }
    }

    /// Producer: the lock, or `None` when a consumer holds it and does not
    /// let go within the spin budget. A poisoned lock (a consumer panicked)
    /// is taken as it is: the queue is still consistent, every critical
    /// section here leaves it so.
    #[inline]
    fn producer_lock(&self) -> Option<MutexGuard<'_, Inner<T>>> {
        for _ in 0..PRODUCER_SPINS {
            match self.inner.try_lock() {
                Ok(guard) => return Some(guard),
                Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
                Err(TryLockError::WouldBlock) => std::hint::spin_loop(),
            }
        }
        None
    }

    fn consumer_lock(&self) -> MutexGuard<'_, Inner<T>> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Producer: queue `item` (`weight` bytes), dropping the oldest queued
    /// items into `evicted` while the queue is over its item or byte limit.
    /// The newest item is always kept, whatever its size. `Err` returns the
    /// item when the lock could not be had without blocking.
    pub(crate) fn push_evicting(
        &self,
        item: T,
        weight: usize,
        evicted: &mut Vec<T>,
    ) -> Result<(), T> {
        let Some(mut inner) = self.producer_lock() else {
            return Err(item);
        };
        let before = evicted.len();
        while !inner.queue.is_empty()
            && (inner.queue.len() >= self.max_items
                || inner.bytes.saturating_add(weight) > self.max_bytes)
        {
            let (old, w) = inner.queue.pop_front().expect("checked non-empty");
            inner.bytes -= w;
            evicted.push(old);
        }
        inner.queue.push_back((item, weight));
        inner.bytes += weight;
        self.queued.store(inner.queue.len(), Ordering::SeqCst);
        let wake = inner.waiting != 0;
        drop(inner);
        let n = (evicted.len() - before) as u64;
        if n != 0 {
            self.dropped.fetch_add(n, Ordering::Relaxed);
        }
        if wake {
            self.ready.notify_one();
        }
        Ok(())
    }

    /// Producer: queue `item` unless the queue is at its item limit.
    pub(crate) fn push_or_refuse(&self, item: T) -> Result<(), Refused<T>> {
        let Some(mut inner) = self.producer_lock() else {
            return Err(Refused::Busy(item));
        };
        if inner.queue.len() >= self.max_items {
            return Err(Refused::Full(item));
        }
        inner.queue.push_back((item, 0));
        self.queued.store(inner.queue.len(), Ordering::SeqCst);
        let wake = inner.waiting != 0;
        drop(inner);
        if wake {
            self.ready.notify_one();
        }
        Ok(())
    }

    /// Producer: count items it dropped itself on this mailbox's behalf.
    pub(crate) fn count_dropped(&self, n: u64) {
        self.dropped.fetch_add(n, Ordering::Relaxed);
    }

    /// No more items will come. For the thread that has seen the producer
    /// end, not for the producer: it waits for the lock.
    pub(crate) fn close(&self) {
        self.consumer_lock().closed = true;
        self.ready.notify_all();
    }

    /// Consumer side went away (set by the handle's `Drop`).
    pub(crate) fn abandon(&self) {
        self.abandoned.store(true, Ordering::Release);
    }

    #[inline]
    pub(crate) fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Relaxed)
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Keeps everybody else out, as a consumer stopped inside does.
    #[cfg(test)]
    pub(crate) fn hold(&self) -> impl Drop + '_ {
        self.consumer_lock()
    }

    /// Items queued right now.
    pub(crate) fn len(&self) -> usize {
        self.consumer_lock().queue.len()
    }

    /// True when `push_or_refuse` would find room. Lock-free; a pop that
    /// has returned is seen by a later call (`SeqCst`, see `wake`).
    #[inline]
    pub(crate) fn has_room(&self) -> bool {
        self.queued.load(Ordering::SeqCst) < self.max_items
    }

    /// Consumer: the next item, if one is queued.
    pub(crate) fn try_pop(&self) -> Option<T> {
        let mut inner = self.consumer_lock();
        let (item, w) = inner.queue.pop_front()?;
        inner.bytes -= w;
        self.queued.store(inner.queue.len(), Ordering::SeqCst);
        Some(item)
    }

    /// Consumer: the next item, waiting up to `timeout` (`None`, or longer
    /// than the clock can count: without limit) for one to arrive.
    pub(crate) fn pop_wait(&self, timeout: Option<Duration>) -> Result<T, Empty> {
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        let mut inner = self.consumer_lock();
        loop {
            if let Some((item, w)) = inner.queue.pop_front() {
                inner.bytes -= w;
                self.queued.store(inner.queue.len(), Ordering::SeqCst);
                return Ok(item);
            }
            if inner.closed {
                return Err(Empty::Closed);
            }
            inner.waiting += 1;
            inner = match deadline {
                None => self.ready.wait(inner).unwrap_or_else(|p| p.into_inner()),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        inner.waiting -= 1;
                        return Err(Empty::Timeout);
                    }
                    self.ready
                        .wait_timeout(inner, left)
                        .unwrap_or_else(|p| p.into_inner())
                        .0
                }
            };
            inner.waiting -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn evicts_the_oldest_by_count_and_by_bytes_and_counts_them() {
        let m = Mailbox::new(3, 100);
        let mut out = Vec::new();
        for i in 0..5u32 {
            m.push_evicting(i, 10, &mut out).unwrap();
        }
        assert_eq!(out, [0, 1]);
        assert_eq!(m.dropped(), 2);
        // 3 x 10 bytes queued; a 90-byte item leaves room for one of them.
        m.push_evicting(9, 90, &mut out).unwrap();
        assert_eq!(out, [0, 1, 2, 3]);
        assert_eq!((m.try_pop(), m.try_pop(), m.try_pop()), (Some(4), Some(9), None));
        // An item over the byte limit on its own is still kept.
        m.push_evicting(7, 1_000, &mut out).unwrap();
        assert_eq!(m.try_pop(), Some(7));
        assert_eq!(m.dropped(), 4);
    }

    #[test]
    fn refuses_the_newest_when_asked_to() {
        let m = Mailbox::new(2, usize::MAX);
        assert!(m.push_or_refuse(1).is_ok());
        assert!(m.has_room());
        assert!(m.push_or_refuse(2).is_ok());
        assert!(!m.has_room());
        assert!(matches!(m.push_or_refuse(3), Err(Refused::Full(3))));
        assert_eq!(m.len(), 2);
        assert_eq!(m.dropped(), 0);
        assert_eq!(m.try_pop(), Some(1));
        assert!(m.has_room());
        assert_eq!(m.pop_wait(Some(Duration::ZERO)), Ok(2));
        assert!(m.has_room() && m.push_or_refuse(3).is_ok());
    }

    #[test]
    fn the_producer_does_not_block_on_a_held_lock() {
        let m = Mailbox::new(4, usize::MAX);
        let guard = m.inner.lock().unwrap();
        let t = Instant::now();
        assert!(matches!(m.push_evicting(1, 0, &mut Vec::new()), Err(1)));
        assert!(matches!(m.push_or_refuse(2), Err(Refused::Busy(2))));
        assert!(t.elapsed() < Duration::from_secs(1));
        drop(guard);
        assert!(m.push_evicting(1, 0, &mut Vec::new()).is_ok());
    }

    #[test]
    fn waiting_consumers_get_every_item_then_the_close() {
        let m = Arc::new(Mailbox::new(1_000_000, usize::MAX));
        let consumers: Vec<_> = (0..4)
            .map(|_| {
                let m = m.clone();
                std::thread::spawn(move || {
                    let mut got = Vec::new();
                    loop {
                        match m.pop_wait(Some(Duration::from_secs(20))) {
                            Ok(v) => got.push(v),
                            Err(Empty::Closed) => return got,
                            Err(Empty::Timeout) => panic!("a consumer was never woken"),
                        }
                    }
                })
            })
            .collect();
        let mut evicted = Vec::new();
        for i in 0..20_000u32 {
            let mut item = i;
            // The producer's contract: on a busy lock, come back.
            while let Err(back) = m.push_evicting(item, 1, &mut evicted) {
                item = back;
                std::thread::yield_now();
            }
            if i % 64 == 0 {
                std::thread::yield_now();
            }
        }
        m.close();
        let mut all: Vec<u32> = consumers
            .into_iter()
            .flat_map(|c| c.join().unwrap())
            .collect();
        all.sort_unstable();
        assert!(evicted.is_empty());
        assert_eq!(all, (0..20_000).collect::<Vec<_>>());
        assert_eq!(m.pop_wait(Some(Duration::ZERO)), Err(Empty::Closed));
    }

    #[test]
    fn a_timed_wait_ends_and_an_abandoned_mailbox_says_so() {
        let m = Mailbox::<u8>::new(1, 1);
        let t = Instant::now();
        assert_eq!(m.pop_wait(Some(Duration::from_millis(20))), Err(Empty::Timeout));
        assert!(t.elapsed() >= Duration::from_millis(20));
        assert!(!m.is_abandoned());
        m.abandon();
        assert!(m.is_abandoned());
    }
}
