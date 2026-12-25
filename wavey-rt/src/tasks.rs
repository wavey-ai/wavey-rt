//! Waiting without a thread, for the `*_async` methods: tasks of any
//! executor leave a [`Waker`] where an I/O thread finds it. Nothing here
//! knows an executor, a timer or a reactor.
//!
//! * [`WaitList`]: the wakers, oldest first. Plain data, guarded by the lock
//!   of whoever owns it ([`Mailbox`](crate::mailbox::Mailbox) keeps one next
//!   to its queue, [`TaskGate`] one under a lock of its own).
//! * [`TaskGate`]: tasks waiting for an I/O thread to make room in a
//!   lock-free queue. The mirror image of [`wake::WakeGate`](crate::wake).
//!
//! # A wake-up is a token
//!
//! One item, or one free place, wakes one task, not all of them. Taking a
//! waker out of the list hands that task a token, and a token must not get
//! lost:
//!
//! * the task is polled, takes the item or the place: the token is spent;
//! * the task had already found a place by itself, but was still in the list
//!   when the next place was made: that token is one too many for it, and it
//!   passes it to the next task;
//! * the task's future is dropped before that (a timeout, a `select!`):
//!   its `Drop` finds itself no longer in the list and passes the token to
//!   the next task;
//! * the task is polled and finds nothing (somebody else was faster): it
//!   goes back into the list. Whoever was faster owes the next token: for an
//!   item, nothing is left to wake for; for a place, the queue is full
//!   again, so the I/O thread will take from it and make room again.
//!
//! # Whose code runs where
//!
//! `Waker::clone`, `wake` and `drop` are the executor's code. None of them
//! runs while a lock of this crate is held, so an executor that polls from
//! inside `wake` cannot deadlock here, and one with a slow `clone` cannot
//! make an I/O thread wait. An I/O thread does call `wake`: that is what
//! waking a task from another thread costs in the application's executor
//! (as a rule a queue push, and a system call if a worker has to be woken).
//! A `wake` that panics does not end the I/O thread (`sync::wake`); its task
//! keeps the token and passes it on when it is dropped.

use crate::sync::{
    self, fence, spin_loop, AtomicBool, AtomicUsize, Mutex, MutexGuard, Ordering, TryLockError, TRY_LOCK_SPINS,
};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

/// A task's place in a [`WaitList`], kept in its future. `Some` from the
/// first registration until the future has its answer, also while the waker
/// is out of the list because the task has been given a token.
pub(crate) type Ticket = Option<u64>;

/// What [`WaitList::leave`] found.
pub(crate) enum Left {
    /// Not registered, or still waiting: no token. The waker, if any, is
    /// for the caller to drop after its lock.
    Quietly(#[allow(dead_code)] Option<Waker>),
    /// The task had been given a token.
    WithToken,
}

/// Wakers of waiting tasks, oldest first.
pub(crate) struct WaitList {
    /// Ticket numbers only grow, so this is sorted by ticket.
    tasks: VecDeque<(u64, Waker)>,
    next_ticket: u64,
}

impl WaitList {
    pub(crate) fn new() -> Self {
        Self {
            tasks: VecDeque::new(),
            next_ticket: 0,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.tasks.len()
    }

    fn position(&self, ticket: Ticket) -> Option<usize> {
        let ticket = ticket?;
        self.tasks.binary_search_by_key(&ticket, |t| t.0).ok()
    }

    /// True when `ticket` is waiting here and `waker` wakes its task.
    pub(crate) fn is_waiting(&self, ticket: Ticket, waker: &Waker) -> bool {
        self.position(ticket)
            .is_some_and(|at| self.tasks[at].1.will_wake(waker))
    }

    /// Puts `waker` in the list: in the place of the one `ticket` has
    /// there (returned, for the caller to drop after its lock), or at the
    /// end under a new ticket.
    pub(crate) fn enter(&mut self, ticket: &mut Ticket, waker: Waker) -> Option<Waker> {
        if let Some(at) = self.position(*ticket) {
            return Some(std::mem::replace(&mut self.tasks[at].1, waker));
        }
        *ticket = Some(self.next_ticket);
        self.tasks.push_back((self.next_ticket, waker));
        self.next_ticket += 1;
        None
    }

    /// The task has its answer or gives up.
    pub(crate) fn leave(&mut self, ticket: &mut Ticket) -> Left {
        let at = self.position(*ticket);
        match (at, ticket.take()) {
            (Some(at), _) => Left::Quietly(self.tasks.remove(at).map(|t| t.1)),
            (None, None) => Left::Quietly(None),
            (None, Some(_)) => Left::WithToken,
        }
    }

    /// Gives the task that has waited longest a token: the caller drops
    /// its lock and wakes it.
    #[inline]
    pub(crate) fn next(&mut self) -> Option<Waker> {
        self.tasks.pop_front().map(|t| t.1)
    }

    pub(crate) fn take_all(&mut self) -> VecDeque<(u64, Waker)> {
        std::mem::take(&mut self.tasks)
    }
}

/// Tasks waiting for an I/O thread to take something from a bounded queue.
///
/// # Why no wake-up is lost
///
/// The argument of [`wake`](crate::wake) with the roles exchanged. Both
/// sides do "write, full fence, read". The I/O thread takes from the queue,
/// then (`made_room`) a full fence, then reads `waiting`. A task enters the
/// list and writes `waiting`, then a full fence, then tries the queue once
/// more ([`Admission`]). The two reads cannot both see the old state: either
/// the task's second attempt finds the room, or the I/O thread sees the task
/// and wakes it.
pub(crate) struct TaskGate {
    /// Tasks in the list; written under the lock, read without it.
    waiting: AtomicUsize,
    /// The I/O thread is gone: there will be no more room. Written under
    /// the lock, so a task that enters the list after `close` has emptied
    /// it is told.
    closed: AtomicBool,
    list: Mutex<WaitList>,
}

impl TaskGate {
    pub(crate) fn new() -> Self {
        Self {
            waiting: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            list: Mutex::new(WaitList::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, WaitList> {
        self.list.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// I/O thread, after it has taken `places` items from the queue: wakes
    /// as many waiting tasks. Returns the places it could not announce
    /// because a task was descheduled inside the lock: the caller comes back
    /// with them shortly. Never blocks; one fence and one load when nobody
    /// waits.
    #[inline]
    #[must_use]
    pub(crate) fn made_room(&self, places: usize) -> usize {
        if places == 0 {
            return 0;
        }
        fence(Ordering::SeqCst);
        if self.waiting.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        self.wake_tasks(places)
    }

    #[cold]
    fn wake_tasks(&self, mut places: usize) -> usize {
        while places != 0 {
            let Some(mut list) = self.try_lock() else {
                return places;
            };
            let Some(waker) = list.next() else {
                return 0;
            };
            self.waiting.store(list.len(), Ordering::SeqCst);
            drop(list);
            sync::wake(waker);
            places -= 1;
        }
        0
    }

    /// Test seam: a task is inside the lock while this lives.
    #[cfg(test)]
    pub(crate) fn hold(&self) -> impl Drop + '_ {
        self.lock()
    }

    /// Tasks waiting now.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    fn try_lock(&self) -> Option<MutexGuard<'_, WaitList>> {
        for _ in 0..TRY_LOCK_SPINS {
            match self.list.try_lock() {
                Ok(guard) => return Some(guard),
                Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
                Err(TryLockError::WouldBlock) => spin_loop(),
            }
        }
        None
    }

    /// The I/O thread ends (may block briefly): everybody tries once more
    /// and finds the queue disconnected.
    pub(crate) fn close(&self) {
        let mut list = self.lock();
        self.closed.store(true, Ordering::Release);
        let tasks = list.take_all();
        self.waiting.store(0, Ordering::SeqCst);
        drop(list);
        for (_, waker) in tasks {
            sync::wake(waker);
        }
    }

    /// The I/O thread is gone. For an attempt that finds no room: what the
    /// thread left in the queue is never taken out, so there will be none.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Task: makes sure its waker is in the list. False when it was there
    /// all along, or when the gate is closed; true when the queue must be
    /// tried once more before sleeping.
    fn enter(&self, ticket: &mut Ticket, waker: &Waker) -> bool {
        let mut clone = None;
        loop {
            let mut list = self.lock();
            if self.is_closed() {
                return true;
            }
            if list.is_waiting(*ticket, waker) {
                return false;
            }
            let Some(waker) = clone.take() else {
                drop(list);
                clone = Some(waker.clone());
                continue;
            };
            let old = list.enter(ticket, waker);
            self.waiting.store(list.len(), Ordering::SeqCst);
            drop(list);
            drop(old);
            fence(Ordering::SeqCst);
            return true;
        }
    }

    /// Task: it has been woken and has not yet done anything about it.
    fn has_token(&self, ticket: Ticket) -> bool {
        ticket.is_some() && self.lock().position(ticket).is_none()
    }

    /// Task: out of the list. `spent`: a token it may have been given went
    /// into the place it got.
    fn leave(&self, ticket: &mut Ticket, spent: bool) {
        if ticket.is_none() {
            return;
        }
        let mut list = self.lock();
        let left = list.leave(ticket);
        let next = match left {
            Left::WithToken if !spent => list.next(),
            _ => None,
        };
        self.waiting.store(list.len(), Ordering::SeqCst);
        drop(list);
        drop(left);
        if let Some(waker) = next {
            sync::wake(waker);
        }
    }
}

/// Repeats `attempt` until it gives a value, asleep in `gate` while it gives
/// none. `attempt` must fail only because of something the I/O thread has yet
/// to be done with (so that `made_room` will be called), never because of a
/// producer that holds room for a moment and then does without (see
/// [`budget`](crate::budget)), and must give a value (an error) once the I/O
/// thread is gone and [`is_closed`](TaskGate::is_closed) says so.
///
/// An attempt that succeeds on the first poll touches neither the gate's
/// lock nor its counter. Dropping the future at any time leaves nothing
/// behind: either `attempt` has succeeded and its value was returned, or it
/// has not.
pub(crate) struct Admission<'a, F> {
    gate: &'a TaskGate,
    ticket: Ticket,
    attempt: F,
}

impl<'a, T, F: FnMut() -> Option<T>> Admission<'a, F> {
    pub(crate) fn new(gate: &'a TaskGate, attempt: F) -> Self {
        Self {
            gate,
            ticket: None,
            attempt,
        }
    }
}

impl<T, F: FnMut() -> Option<T> + Unpin> Future for Admission<'_, F> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let this = &mut *self;
        // Asked before the attempt. A token that arrives after it is for a
        // place made since, not for the one this attempt may find: spending
        // it here would leave that place unannounced.
        let mut token = this.gate.has_token(this.ticket);
        let mut got = (this.attempt)();
        if got.is_none() && this.gate.enter(&mut this.ticket, cx.waker()) {
            token = false;
            got = (this.attempt)();
        }
        match got {
            Some(value) => {
                this.gate.leave(&mut this.ticket, token);
                Poll::Ready(value)
            }
            None => Poll::Pending,
        }
    }
}

impl<F> Drop for Admission<'_, F> {
    fn drop(&mut self) {
        self.gate.leave(&mut self.ticket, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_tasks::{poll, Woken as Counter};
    use std::sync::atomic::AtomicU32;
    use std::sync::Arc;

    /// Free places, taken by the tasks and freed by "the I/O thread".
    fn attempt(free: &AtomicUsize) -> Option<()> {
        let n = free.load(Ordering::SeqCst);
        free.store(n.saturating_sub(1), Ordering::SeqCst);
        (n != 0).then_some(())
    }

    #[test]
    fn a_free_place_wakes_one_task_the_oldest_first() {
        let (gate, free) = (TaskGate::new(), AtomicUsize::new(0));
        let tasks: Vec<Arc<Counter>> = (0..3).map(|_| Arc::default()).collect();
        let mut waits: Vec<_> = (0..3)
            .map(|_| Admission::new(&gate, || attempt(&free)))
            .collect();
        for (w, t) in waits.iter_mut().zip(&tasks) {
            assert!(poll(w, t).is_pending());
            assert!(poll(w, t).is_pending(), "polled again for nothing");
        }
        assert_eq!(gate.waiting(), 3);

        free.store(1, Ordering::SeqCst);
        assert_eq!(gate.made_room(1), 0);
        assert_eq!([tasks[0].count(), tasks[1].count(), tasks[2].count()], [1, 0, 0]);
        assert!(poll(&mut waits[0], &tasks[0]).is_ready());

        // The second gives up while it waits, the third while it holds a
        // token: nobody is woken for nothing, and no token is lost.
        drop(waits.remove(1));
        assert_eq!(tasks[2].count(), 0);
        free.store(1, Ordering::SeqCst);
        assert_eq!(gate.made_room(1), 0);
        assert_eq!(tasks[2].count(), 1);
        let late: Arc<Counter> = Arc::default();
        let mut last = Admission::new(&gate, || None::<()>);
        assert!(poll(&mut last, &late).is_pending());
        drop(waits.remove(1));
        assert_eq!(late.count(), 1, "the token went to the next task");
    }

    /// A task finds a place by itself while it is in the list; the I/O
    /// thread takes what it queued there and announces the new place before
    /// the task has left the list. That token is for the next task. (Found
    /// by loom: `two_tasks_wait_for_one_place` in `tools/async-check`.)
    #[test]
    fn a_token_that_comes_too_late_for_its_task_is_passed_on() {
        let gate = TaskGate::new();
        let (first, second): (Arc<Counter>, Arc<Counter>) = Default::default();
        let looks = AtomicU32::new(0);
        let mut a = Admission::new(&gate, || {
            (looks.fetch_add(1, Ordering::SeqCst) == 2).then(|| {
                assert_eq!(gate.made_room(1), 0);
            })
        });
        let mut b = Admission::new(&gate, || None::<()>);
        assert!(poll(&mut a, &first).is_pending());
        assert!(poll(&mut b, &second).is_pending());
        assert!(poll(&mut a, &first).is_ready());
        assert_eq!((first.count(), second.count()), (1, 1));
    }

    #[test]
    fn an_io_thread_does_not_wait_for_the_lock_and_owes_the_wake_up() {
        let (gate, free) = (TaskGate::new(), AtomicUsize::new(0));
        let task: Arc<Counter> = Arc::default();
        let mut wait = Admission::new(&gate, || attempt(&free));
        assert!(poll(&mut wait, &task).is_pending());
        let guard = gate.lock();
        assert_eq!(gate.made_room(2), 2, "both places are still to be announced");
        drop(guard);
        assert_eq!(task.count(), 0);
        assert_eq!(gate.made_room(2), 0);
        assert_eq!(task.count(), 1);
    }

    #[test]
    fn a_task_that_moved_to_another_waker_is_woken_through_the_new_one() {
        let (gate, free) = (TaskGate::new(), AtomicUsize::new(0));
        let (a, b): (Arc<Counter>, Arc<Counter>) = Default::default();
        let mut wait = Admission::new(&gate, || attempt(&free));
        assert!(poll(&mut wait, &a).is_pending());
        assert!(poll(&mut wait, &b).is_pending());
        assert_eq!(gate.made_room(8), 0);
        assert_eq!((a.count(), b.count()), (0, 1), "one entry, the latest waker");
    }

    #[test]
    fn closing_wakes_everybody_and_nobody_sleeps_after_it() {
        let gate = TaskGate::new();
        let open = AtomicUsize::new(1);
        let gone = || (open.load(Ordering::SeqCst) == 0).then_some("gone");
        let tasks: Vec<Arc<Counter>> = (0..3).map(|_| Arc::default()).collect();
        let mut waits: Vec<_> = (0..3).map(|_| Admission::new(&gate, gone)).collect();
        for (w, t) in waits.iter_mut().zip(&tasks) {
            assert!(poll(w, t).is_pending());
        }
        open.store(0, Ordering::SeqCst);
        gate.close();
        for (w, t) in waits.iter_mut().zip(&tasks) {
            assert_eq!(t.count(), 1);
            assert_eq!(poll(w, t), Poll::Ready("gone"));
        }
        assert_eq!(poll(&mut Admission::new(&gate, gone), &tasks[0]), Poll::Ready("gone"));
    }

    /// The executor's `wake` panics: the I/O thread goes on and the next
    /// task is served. The first keeps its token until it is dropped.
    #[test]
    fn a_waker_that_panics_does_not_end_the_io_thread() {
        struct Broken;
        impl std::task::Wake for Broken {
            fn wake(self: Arc<Self>) {
                panic!("a waker that panics, on purpose");
            }
        }
        let gate = TaskGate::new();
        let mut first = Admission::new(&gate, || None::<()>);
        let broken = Waker::from(Arc::new(Broken));
        assert!(Pin::new(&mut first).poll(&mut Context::from_waker(&broken)).is_pending());
        let tasks: Vec<Arc<Counter>> = (0..2).map(|_| Arc::default()).collect();
        let mut waits: Vec<_> = (0..2).map(|_| Admission::new(&gate, || None::<()>)).collect();
        for (w, t) in waits.iter_mut().zip(&tasks) {
            assert!(poll(w, t).is_pending());
        }
        assert_eq!(gate.made_room(2), 0);
        assert_eq!((tasks[0].count(), tasks[1].count()), (1, 0));
        drop(first);
        assert_eq!((tasks[0].count(), tasks[1].count()), (1, 1));
    }
}
