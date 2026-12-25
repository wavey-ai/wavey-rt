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
//! Consumers are threads, blocked on a condition variable
//! ([`pop_wait`](Mailbox::pop_wait)), or tasks of some executor, waiting in
//! a [`WaitList`] ([`pop`](Mailbox::pop)), or both at once. The producer
//! wakes one consumer per item, and only when one is actually waiting, so a
//! frame delivered to a busy or polling consumer costs no system call.
//!
//! # Why no wake-up is lost
//!
//! Queue, wait list and the count of blocked threads are under one lock, so
//! a consumer is either registered before a push (and woken by it) or finds
//! the item. Beyond that one rule keeps every item covered: **while items
//! are queued and a task is waiting, some consumer has been woken and has
//! not acted yet**. A push establishes it (it wakes a thread or takes a
//! waker); a woken consumer that takes an item and leaves others behind
//! wakes the next task; a task that is dropped after it was woken does the
//! same. (Threads need no such chain among themselves: a push signals the
//! condition variable once per item while any thread is counted as blocked.)

use crate::sync::{
    self, spin_loop, Arc, AtomicBool, AtomicU64, AtomicUsize, Condvar, Mutex, MutexGuard, Ordering,
    TryLockError, TRY_LOCK_SPINS,
};
use crate::tasks::{Left, Ticket, WaitList};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

struct Inner<T> {
    queue: VecDeque<(T, usize)>,
    bytes: usize,
    /// Consumers blocked in `pop_wait` right now.
    waiting: u32,
    /// Tasks waiting in [`Pop`] futures.
    tasks: WaitList,
    /// The producer is gone: consumers drain what is queued, then stop.
    closed: bool,
}

impl<T> Inner<T> {
    /// After a push: whom to wake. A blocked thread, or else a task.
    #[inline]
    fn after_push(&mut self) -> (bool, Option<Waker>) {
        match self.waiting {
            0 => (false, self.tasks.next()),
            _ => (true, None),
        }
    }

    /// After a consumer took an item, saw the end, or gave up although it was
    /// woken: the task to wake for the items it leaves behind, or for the end.
    #[inline]
    fn pass_on(&mut self) -> Option<Waker> {
        match self.queue.is_empty() && !self.closed {
            true => None,
            false => self.tasks.next(),
        }
    }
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

/// Most places that [`Mailbox::owned_by_consumer`] reserves.
const MAX_RESERVED: usize = 4_096;

impl<T> Mailbox<T> {
    /// A mailbox for a consumer that also creates and frees it: with storage
    /// for `max_items` items (up to 4,096), which the producer therefore
    /// does not have to allocate in its `push`. Memory that one side
    /// allocates and the other frees makes them share a heap, and its lock
    /// (see `lent`).
    pub(crate) fn owned_by_consumer(max_items: usize) -> Self {
        let mailbox = Self::new(max_items, usize::MAX);
        let reserved = mailbox.max_items.min(MAX_RESERVED);
        mailbox.consumer_lock().queue.reserve_exact(reserved);
        mailbox
    }

    pub(crate) fn new(max_items: usize, max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                queue: VecDeque::new(),
                bytes: 0,
                waiting: 0,
                tasks: WaitList::new(),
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
        for _ in 0..TRY_LOCK_SPINS {
            match self.inner.try_lock() {
                Ok(guard) => return Some(guard),
                Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
                Err(TryLockError::WouldBlock) => spin_loop(),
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
        let wake = inner.after_push();
        drop(inner);
        let n = (evicted.len() - before) as u64;
        if n != 0 {
            self.dropped.fetch_add(n, Ordering::Relaxed);
        }
        self.wake(wake);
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
        let wake = inner.after_push();
        drop(inner);
        self.wake(wake);
        Ok(())
    }

    #[inline]
    fn wake(&self, (thread, task): (bool, Option<Waker>)) {
        if thread {
            self.ready.notify_one();
        }
        if let Some(waker) = task {
            sync::wake(waker);
        }
    }

    /// Producer: count items it dropped itself on this mailbox's behalf.
    pub(crate) fn count_dropped(&self, n: u64) {
        self.dropped.fetch_add(n, Ordering::Relaxed);
    }

    /// No more items will come. For the thread that has seen the producer
    /// end, not for the producer: it waits for the lock.
    pub(crate) fn close(&self) {
        let mut inner = self.consumer_lock();
        inner.closed = true;
        let tasks = inner.tasks.take_all();
        drop(inner);
        self.ready.notify_all();
        for (_, waker) in tasks {
            sync::wake(waker);
        }
    }

    /// [`close`](Self::close) for the producer: false, and nothing done, when
    /// a consumer is inside the lock and does not let go within the spin
    /// budget. Wakes every blocked thread but only one task: each that sees
    /// the end passes the wake-up on, so the list of tasks, the consumers'
    /// memory, is not freed here.
    pub(crate) fn try_close(&self) -> bool {
        let Some(mut inner) = self.producer_lock() else {
            return false;
        };
        inner.closed = true;
        let task = inner.tasks.next();
        drop(inner);
        self.ready.notify_all();
        self.wake((false, task));
        true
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

    /// Consumer, its last act: takes out what is queued, and frees what
    /// waiting tasks have allocated here. The rest is the producer's memory.
    pub(crate) fn leave(&self) -> impl Iterator<Item = T> {
        self.abandon();
        let mut inner = self.consumer_lock();
        inner.bytes = 0;
        self.queued.store(0, Ordering::SeqCst);
        let tasks = std::mem::replace(&mut inner.tasks, WaitList::new());
        let items: Vec<_> = inner.queue.drain(..).collect();
        drop(inner);
        drop(tasks);
        items.into_iter().map(|(item, _)| item)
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

    /// True when nothing is queued. Lock-free: exact for a producer whose
    /// consumer does not know the mailbox yet.
    pub(crate) fn is_empty(&self) -> bool {
        self.queued.load(Ordering::Relaxed) == 0
    }

    /// True when `push_or_refuse` would find room. Lock-free; a pop that
    /// has returned is seen by a later call (`SeqCst`, see `wake`).
    #[inline]
    pub(crate) fn has_room(&self) -> bool {
        self.queued.load(Ordering::SeqCst) < self.max_items
    }

    #[inline]
    fn take(&self, inner: &mut Inner<T>) -> Option<T> {
        let (item, w) = inner.queue.pop_front()?;
        inner.bytes -= w;
        self.queued.store(inner.queue.len(), Ordering::SeqCst);
        Some(item)
    }

    /// Consumer: the next item, if one is queued.
    pub(crate) fn try_pop(&self) -> Option<T> {
        self.take(&mut self.consumer_lock())
    }

    /// Consumer: the next item, for a task to await; `None` when the
    /// producer is gone and the queue is drained.
    pub(crate) fn pop(&self) -> Pop<'_, T> {
        Pop {
            mailbox: self,
            ticket: None,
        }
    }

    /// Consumer: the next item, waiting up to `timeout` (`None`, or longer
    /// than the clock can count: without limit) for one to arrive.
    pub(crate) fn pop_wait(&self, timeout: Option<Duration>) -> Result<T, Empty> {
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        let mut inner = self.consumer_lock();
        loop {
            if let Some(item) = self.take(&mut inner) {
                let next = inner.pass_on();
                drop(inner);
                self.wake((false, next));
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

/// The next item of a [`Mailbox`]. An item leaves the queue only in the poll
/// that returns it: dropping the future at any time loses nothing.
pub(crate) struct Pop<'a, T> {
    mailbox: &'a Mailbox<T>,
    ticket: Ticket,
}

impl<T> Future for Pop<'_, T> {
    type Output = Option<T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let this = &mut *self;
        // Wakers are cloned and dropped outside the lock (see `tasks`).
        let mut clone = None;
        loop {
            let mut inner = this.mailbox.consumer_lock();
            let item = this.mailbox.take(&mut inner);
            if item.is_some() || inner.closed {
                let left = inner.tasks.leave(&mut this.ticket);
                let next = inner.pass_on();
                drop(inner);
                drop(left);
                this.mailbox.wake((false, next));
                return Poll::Ready(item);
            }
            if inner.tasks.is_waiting(this.ticket, cx.waker()) {
                return Poll::Pending;
            }
            if let Some(waker) = clone.take() {
                let old = inner.tasks.enter(&mut this.ticket, waker);
                drop(inner);
                drop(old);
                return Poll::Pending;
            }
            drop(inner);
            clone = Some(cx.waker().clone());
        }
    }
}

impl<T> Drop for Pop<'_, T> {
    fn drop(&mut self) {
        if self.ticket.is_none() {
            return;
        }
        let mut inner = self.mailbox.consumer_lock();
        let left = inner.tasks.leave(&mut self.ticket);
        let next = match left {
            Left::WithToken => inner.pass_on(),
            Left::Quietly(_) => None,
        };
        drop(inner);
        drop(left);
        self.mailbox.wake((false, next));
    }
}

/// One answer from an I/O thread to whoever asked, a thread or a task: a
/// mailbox for a single item that closes when the asked side is dropped
/// without having answered.
///
/// The asking side allocates it and has to free it: with many allocators an
/// I/O thread that did would wait for a thread stopped inside its `malloc`
/// (see `lent`). [`Asker::settled`] says when that is possible.
pub(crate) fn answer<T>() -> (Asked<T>, Asker<T>) {
    let mailbox = Arc::new(Mailbox::owned_by_consumer(1));
    (Asked(Some(Arc::clone(&mailbox))), Asker(mailbox))
}

/// The I/O thread's side of [`answer`].
pub(crate) struct Asked<T>(Option<Arc<Mailbox<T>>>);

impl<T> Asked<T> {
    /// Answers without blocking. `Err`: the asker is inside the lock; try
    /// again shortly.
    pub(crate) fn answer(&mut self, value: T) -> Result<(), T> {
        let Some(mailbox) = &self.0 else {
            return Ok(());
        };
        match mailbox.push_or_refuse(value) {
            Err(Refused::Busy(value)) => Err(value),
            // Full: answered before; there is one answer.
            Ok(()) | Err(Refused::Full(_)) => {
                self.0 = None;
                Ok(())
            }
        }
    }

    /// Nobody waits for the answer any more.
    #[cfg(test)]
    pub(crate) fn is_abandoned(&self) -> bool {
        self.0.as_ref().is_none_or(|m| m.is_abandoned())
    }
}

/// Closing waits for the lock, so an I/O thread answers before it drops this,
/// also those who no longer listen.
impl<T> Drop for Asked<T> {
    fn drop(&mut self) {
        if let Some(mailbox) = &self.0 {
            mailbox.close();
        }
    }
}

/// The asking side of [`answer`].
pub(crate) struct Asker<T>(Arc<Mailbox<T>>);

impl<T> Asker<T> {
    /// Test seam: the asker is inside the lock while this lives.
    #[cfg(test)]
    pub(crate) fn hold(&self) -> impl Drop + '_ {
        self.0.hold()
    }

    /// The asked side is gone from the memory they share: dropping this
    /// frees it.
    pub(crate) fn settled(&self) -> bool {
        Arc::strong_count(&self.0) == 1
    }

    /// The answer is not wanted any more.
    pub(crate) fn abandon(&self) {
        self.0.abandon();
    }

    pub(crate) fn wait(&self, timeout: Option<Duration>) -> Result<T, Empty> {
        self.0.pop_wait(timeout)
    }

    pub(crate) async fn answer(&self) -> Option<T> {
        self.0.pop().await
    }
}

impl<T> Drop for Asker<T> {
    fn drop(&mut self) {
        self.abandon();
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

    /// The producer finds the storage there: it would otherwise allocate in
    /// `push` what the consumer frees.
    #[test]
    fn a_consumers_mailbox_has_its_storage_before_the_first_push() {
        for items in [1, 5, 64] {
            let m = Mailbox::owned_by_consumer(items);
            let storage = |m: &Mailbox<usize>| {
                let queue = &m.consumer_lock().queue;
                (queue.as_slices().0.as_ptr(), queue.capacity())
            };
            let before = storage(&m);
            assert!(before.1 >= items);
            for i in 0..items {
                assert!(m.push_or_refuse(i).is_ok());
            }
            assert!(matches!(m.push_or_refuse(0), Err(Refused::Full(0))));
            assert_eq!(storage(&m), before);
        }
        let m = Mailbox::<u64>::owned_by_consumer(usize::MAX);
        assert!(m.consumer_lock().queue.capacity() >= MAX_RESERVED);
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

    /// The producer's close never waits. It wakes the threads itself and one
    /// task; each task that sees the end wakes the next, a dropped one too.
    #[test]
    fn a_producers_close_reaches_everybody_and_waits_for_nobody() {
        let m = Arc::new(Mailbox::new(4, usize::MAX));
        let held = m.hold();
        assert!(!m.try_close());
        drop(held);
        let threads: Vec<_> = (0..3)
            .map(|_| {
                let m = Arc::clone(&m);
                std::thread::spawn(move || m.pop_wait(None))
            })
            .collect();
        while m.consumer_lock().waiting != 3 {
            std::thread::yield_now();
        }
        let tasks: Vec<_> = (0..4).map(|_| Arc::new(Task::default())).collect();
        let mut pops: Vec<_> = tasks.iter().map(|_| m.pop()).collect();
        for (pop, task) in pops.iter_mut().zip(&tasks) {
            assert!(poll(pop, task).is_pending());
        }
        assert!(m.is_empty() && m.try_close());
        for t in threads {
            assert_eq!(t.join().unwrap(), Err::<u32, _>(Empty::Closed));
        }
        assert_eq!(woken(&tasks), [1, 0, 0, 0]);
        assert_eq!(poll(&mut pops[0], &tasks[0]), Poll::Ready(None));
        assert_eq!(woken(&tasks), [1, 1, 0, 0]);
        drop(pops.remove(1));
        assert_eq!(woken(&tasks), [1, 1, 1, 0]);
        assert_eq!(poll(&mut pops[1], &tasks[2]), Poll::Ready(None));
        assert_eq!(woken(&tasks), [1, 1, 1, 1]);
        assert_eq!(poll(&mut pops[2], &tasks[3]), Poll::Ready(None));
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

    /// Counts its wake-ups.
    #[derive(Default)]
    struct Task(AtomicUsize);

    impl std::task::Wake for Task {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn poll<T>(pop: &mut Pop<'_, T>, task: &Arc<Task>) -> Poll<Option<T>> {
        let waker = Waker::from(Arc::clone(task));
        Pin::new(pop).poll(&mut Context::from_waker(&waker))
    }

    fn woken(tasks: &[Arc<Task>]) -> Vec<usize> {
        tasks.iter().map(|t| t.0.load(Ordering::SeqCst)).collect()
    }

    #[test]
    fn an_item_wakes_one_task_and_a_dropped_task_passes_it_on() {
        let m = Mailbox::new(8, usize::MAX);
        let tasks: Vec<Arc<Task>> = (0..3).map(|_| Arc::default()).collect();
        let mut pops: Vec<_> = (0..3).map(|_| m.pop()).collect();
        for (p, t) in pops.iter_mut().zip(&tasks) {
            assert!(poll(p, t).is_pending());
        }
        m.push_or_refuse(1).ok().unwrap();
        assert_eq!(woken(&tasks), [1, 0, 0], "one item, one task, the oldest");
        // It gives up instead of taking the item.
        drop(pops.remove(0));
        assert_eq!(woken(&tasks), [1, 1, 0]);
        // One that gives up while it waits passes nothing on.
        drop(pops.remove(1));
        assert_eq!(woken(&tasks), [1, 1, 0]);
        assert_eq!(poll(&mut pops[0], &tasks[1]), Poll::Ready(Some(1)));
        assert_eq!(m.len(), 0);
    }

    #[test]
    fn a_task_that_finds_its_item_gone_waits_again() {
        let m = Mailbox::new(8, usize::MAX);
        let task: Arc<Task> = Arc::default();
        let mut pop = m.pop();
        assert!(poll(&mut pop, &task).is_pending());
        m.push_or_refuse(1).ok().unwrap();
        assert_eq!(m.try_pop(), Some(1));
        assert!(poll(&mut pop, &task).is_pending());
        m.push_or_refuse(2).ok().unwrap();
        assert_eq!(woken(std::slice::from_ref(&task)), [2]);
        assert_eq!(poll(&mut pop, &task), Poll::Ready(Some(2)));
        // Polled through another waker: the latest one counts.
        let (other, mut pop) = (Arc::<Task>::default(), m.pop());
        assert!(poll(&mut pop, &task).is_pending());
        assert!(poll(&mut pop, &other).is_pending());
        m.close();
        assert_eq!(woken(&[task, other.clone()]), [2, 1]);
        assert_eq!(poll(&mut pop, &other), Poll::Ready(None));
    }

    /// A thread and a task wait on one mailbox and two items arrive before
    /// the thread runs: both signals go to the thread, which takes one item
    /// and wakes the task for the other.
    #[test]
    fn a_thread_that_leaves_items_behind_wakes_a_task() {
        let m = Arc::new(Mailbox::new(8, usize::MAX));
        let task: Arc<Task> = Arc::default();
        let mut pop = m.pop();
        assert!(poll(&mut pop, &task).is_pending());
        let thread = {
            let m = m.clone();
            std::thread::spawn(move || m.pop_wait(Some(Duration::from_secs(20))))
        };
        while m.consumer_lock().waiting == 0 {
            std::thread::yield_now();
        }
        {
            let mut inner = m.consumer_lock();
            inner.queue.extend([(1, 0), (2, 0)]);
        }
        m.ready.notify_one();
        assert_eq!(thread.join().unwrap(), Ok(1));
        assert_eq!(woken(std::slice::from_ref(&task)), [1]);
        assert_eq!(poll(&mut pop, &task), Poll::Ready(Some(2)));
    }

    #[test]
    fn an_answer_reaches_its_asker_or_says_there_will_be_none() {
        let (mut asked, asker) = answer();
        assert!(!asked.is_abandoned());
        assert_eq!(asker.wait(Some(Duration::ZERO)), Err(Empty::Timeout));
        assert_eq!(asked.answer(7), Ok(()));
        assert_eq!(asker.wait(None), Ok(7));

        let (asked, asker) = answer::<u8>();
        drop(asked);
        assert_eq!(asker.wait(None), Err(Empty::Closed));

        let (mut asked, asker) = answer::<u8>();
        let guard = asker.hold();
        assert_eq!(asked.answer(7), Err(7), "never blocks on the asker");
        drop(guard);
        asker.abandon();
        assert!(asked.is_abandoned() && !asker.settled());
        assert_eq!(asked.answer(7), Ok(()));
        assert!(asker.settled(), "answered, it is the asker's to free");
    }
}
