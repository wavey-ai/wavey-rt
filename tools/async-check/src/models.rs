//! See the crate's documentation. Each function is one model.

use crate::budget::{Budget, MAX_QUEUED_BYTES};
use crate::mailbox::{answer, Mailbox, Refused};
use crate::sync::{Arc, AtomicUsize, Mutex, Ordering};
use crate::tasks::{Admission, TaskGate};
use loom::future::block_on;
use loom::thread;
use std::future::Future;
use std::pin::{pin, Pin};
use std::task::{Context, Poll, Waker};

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    // Three forced switches at any points find every bug that needs no
    // more; LOOM_MAX_PREEMPTIONS sets another bound.
    builder.preemption_bound.get_or_insert(3);
    builder.check(f);
}

/// The I/O thread's contract with a busy mailbox: come back.
fn push(m: &Mailbox<u32>, mut item: u32) {
    while let Err(refused) = m.push_or_refuse(item) {
        let (Refused::Busy(back) | Refused::Full(back)) = refused;
        item = back;
        thread::yield_now();
    }
}

fn push_evicting(m: &Mailbox<u32>, mut item: u32) {
    let mut evicted = Vec::new();
    while let Err(back) = m.push_evicting(item, 1, &mut evicted) {
        item = back;
        thread::yield_now();
    }
    assert!(evicted.is_empty());
}

/// Polls once with the task's waker, then drops the future: a `select!`
/// branch that lost, at every point of the producer's progress.
struct PollOnce<F>(Option<F>);

impl<F: Future + Unpin> Future for PollOnce<F> {
    type Output = Option<F::Output>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut f = self.0.take().expect("polled once");
        match Pin::new(&mut f).poll(cx) {
            Poll::Ready(v) => Poll::Ready(Some(v)),
            Poll::Pending => {
                // Let the wake-up arrive, or not, before the drop.
                thread::yield_now();
                Poll::Ready(None)
            }
        }
    }
}

/// Two tasks, two items: both get one.
pub fn two_tasks_two_items() {
    model(|| {
        let m = Arc::new(Mailbox::new(4, usize::MAX));
        let tasks: Vec<_> = (0..2)
            .map(|_| {
                let m = m.clone();
                thread::spawn(move || block_on(m.pop()).unwrap())
            })
            .collect();
        push(&m, 1);
        push_evicting(&m, 2);
        let mut got: Vec<u32> = tasks.into_iter().map(|t| t.join().unwrap()).collect();
        got.sort_unstable();
        assert_eq!(got, [1, 2]);
    });
}

/// A thread in `pop_wait` and a task in `pop`, two items.
pub fn a_thread_and_a_task_share_a_mailbox() {
    model(|| {
        let m = Arc::new(Mailbox::new(4, usize::MAX));
        let (a, b) = (m.clone(), m.clone());
        let thread = thread::spawn(move || a.pop_wait(None).unwrap());
        let task = thread::spawn(move || block_on(b.pop()).unwrap());
        push(&m, 1);
        push(&m, 2);
        let mut got = [thread.join().unwrap(), task.join().unwrap()];
        got.sort_unstable();
        assert_eq!(got, [1, 2]);
    });
}

/// One task gives up at any moment; the item goes to the other.
pub fn a_cancelled_pop_passes_its_wake_up_on() {
    model(|| {
        let m = Arc::new(Mailbox::new(4, usize::MAX));
        let (a, b) = (m.clone(), m.clone());
        let quitter = thread::spawn(move || block_on(PollOnce(Some(a.pop()))).flatten());
        let stayer = thread::spawn(move || block_on(b.pop()));
        push(&m, 1);
        match quitter.join().unwrap() {
            // It had the item in its one poll; the other needs its own.
            Some(1) => push(&m, 2),
            Some(_) => unreachable!(),
            None => {}
        }
        assert!(stayer.join().unwrap().is_some());
    });
}

/// The producer closes while a task goes to sleep: what is queued is
/// delivered, then the end.
pub fn a_close_reaches_a_waiting_task() {
    model(|| {
        let m = Arc::new(Mailbox::new(4, usize::MAX));
        let t = m.clone();
        let task = thread::spawn(move || {
            let mut got = Vec::new();
            while let Some(v) = block_on(t.pop()) {
                got.push(v);
            }
            got
        });
        push(&m, 1);
        m.close();
        assert_eq!(task.join().unwrap(), [1]);
    });
}

/// One answer, or none when the asked side goes away; the asker may be gone.
pub fn an_answer_or_its_absence_arrives() {
    model(|| {
        let (mut asked, asker) = answer::<u32>();
        let task = thread::spawn(move || block_on(asker.answer()));
        while asked.answer(5).is_err() {
            thread::yield_now();
        }
        drop(asked);
        assert_eq!(task.join().unwrap(), Some(5));
    });
    model(|| {
        let (asked, asker) = answer::<u32>();
        let task = thread::spawn(move || block_on(asker.answer()));
        drop(asked);
        assert_eq!(task.join().unwrap(), None);
    });
}

/// A bounded lock-free queue reduced to what the gate's proof may rely on:
/// a count changed by relaxed atomics, which order nothing by themselves.
/// The fences of the gate have to do it.
struct Queue {
    len: AtomicUsize,
    max: usize,
}

impl Queue {
    fn full(max: usize) -> Self {
        Self {
            len: AtomicUsize::new(max),
            max,
        }
    }

    fn try_send(&self) -> Option<()> {
        let mut n = self.len.load(Ordering::Relaxed);
        while n < self.max {
            match self
                .len
                .compare_exchange(n, n + 1, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return Some(()),
                Err(now) => n = now,
            }
        }
        None
    }

    fn try_recv(&self) -> bool {
        let mut n = self.len.load(Ordering::Relaxed);
        while n != 0 {
            match self
                .len
                .compare_exchange(n, n - 1, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(now) => n = now,
            }
        }
        false
    }
}

/// The I/O thread takes one item from a full queue, announces the place and
/// never looks again: only the fences stand between the task and an endless
/// sleep.
pub fn a_place_made_once_is_never_missed() {
    model(|| {
        let s = Arc::new((Queue::full(1), TaskGate::new()));
        let t = s.clone();
        let task = thread::spawn(move || block_on(Admission::new(&t.1, || t.0.try_send())));
        assert!(s.0.try_recv());
        let mut places = 1;
        while places != 0 {
            places = s.1.made_room(places);
            thread::yield_now();
        }
        task.join().unwrap();
    });
}

/// Two tasks want into a queue of one place that starts full. The I/O thread
/// goes on taking until both are through.
pub fn two_tasks_wait_for_one_place() {
    model(|| {
        let s = Arc::new((Queue::full(1), TaskGate::new()));
        let tasks: Vec<_> = (0..2)
            .map(|_| {
                let t = s.clone();
                thread::spawn(move || block_on(Admission::new(&t.1, || t.0.try_send())))
            })
            .collect();
        // The first item was there; the first task's is taken as well, so
        // that there is a place for the second.
        let (mut taken, mut places) = (0, 0);
        while taken < 2 || places != 0 {
            if taken < 2 && s.0.try_recv() {
                taken += 1;
                places += 1;
            }
            places = s.1.made_room(places);
            thread::yield_now();
        }
        for t in tasks {
            t.join().unwrap();
        }
    });
}

/// Of two waiting tasks one gives up at any moment. One place is made, once.
pub fn a_cancelled_admission_passes_its_wake_up_on() {
    model(|| {
        let s = Arc::new((Queue::full(1), TaskGate::new()));
        let (a, b) = (s.clone(), s.clone());
        let quitter =
            thread::spawn(move || block_on(PollOnce(Some(Admission::new(&a.1, || a.0.try_send())))));
        let stayer = thread::spawn(move || block_on(Admission::new(&b.1, || b.0.try_send())));
        assert!(s.0.try_recv());
        let mut places = 1;
        while places != 0 {
            places = s.1.made_room(places);
            thread::yield_now();
        }
        if quitter.join().unwrap().is_some() {
            // It got the place: another one for the other task.
            assert!(s.0.try_recv());
            let mut places = 1;
            while places != 0 {
                places = s.1.made_room(places);
                thread::yield_now();
            }
        }
        stayer.join().unwrap();
    });
}

/// A shard's queue with its real [`Budget`]: one place (`sync::MAX_COMMANDS`)
/// and 32 MiB. The commands are their sizes.
struct Shard {
    budget: Budget,
    queue: Mutex<Vec<usize>>,
    room: TaskGate,
}

impl Shard {
    /// With one command of `bytes` queued, so the queue is full.
    fn full(bytes: usize) -> Arc<Self> {
        let s = Self {
            budget: Budget::default(),
            queue: Mutex::new(Vec::new()),
            room: TaskGate::new(),
        };
        assert!(s.offer(bytes).is_some());
        Arc::new(s)
    }

    /// The two steps of `ShardHandle::offer`: the reservation, then the
    /// queue, which has a slot for whoever has one.
    fn offer(&self, bytes: usize) -> Option<()> {
        self.budget.reserve(bytes, None).then(|| self.queue.lock().unwrap().push(bytes))
    }

    /// Takes `n` commands, one at a time, and announces each place once.
    fn take(&self, n: usize) {
        for _ in 0..n {
            let bytes = loop {
                if let Some(bytes) = self.queue.lock().unwrap().pop() {
                    break bytes;
                }
                thread::yield_now();
            };
            self.budget.taken(bytes);
            let mut places = 1;
            while places != 0 {
                places = self.room.made_room(places);
                thread::yield_now();
            }
        }
    }
}

const MIB: usize = 1 << 20;

/// A thread (`try_send_frame`) with a frame nearly as large as the budget is
/// refused, or not, while a task wants in and the shard empties the queue.
/// Whatever the thread was doing at any moment, the task gets its place: a
/// refused thread has never held bytes the task then misses.
pub fn a_refused_thread_hides_no_room_from_a_task() {
    model(|| {
        let s = Shard::full(1);
        let (a, b) = (s.clone(), s.clone());
        let thread = thread::spawn(move || a.offer(31 * MIB).is_some());
        let task = thread::spawn(move || {
            block_on(Admission::new(&b.room, || b.offer(2 * MIB)));
        });
        s.take(1);
        // What the thread queued is taken as well; nothing else happens.
        if thread.join().unwrap() {
            s.take(1);
        }
        task.join().unwrap();
        assert!(!s.budget.reserve(MAX_QUEUED_BYTES, None), "the task's frame is in the queue");
    });
}

/// The same with two tasks, the second attempt of each included: neither
/// hides room from the other.
pub fn two_tasks_with_large_frames_both_get_in() {
    model(|| {
        let s = Shard::full(1);
        let tasks: Vec<_> = [31 * MIB, 2 * MIB]
            .into_iter()
            .map(|bytes| {
                let s = s.clone();
                thread::spawn(move || {
                    block_on(Admission::new(&s.room, || s.offer(bytes)));
                })
            })
            .collect();
        s.take(2);
        for t in tasks {
            t.join().unwrap();
        }
    });
}

/// The I/O thread ends while a task goes to sleep before a full queue, and
/// what was in the queue stays there: the task finds no room and has to
/// learn from the gate that there will be none.
pub fn a_full_queue_that_nobody_empties_lets_nobody_sleep() {
    model(|| {
        let s = Shard::full(MAX_QUEUED_BYTES);
        let t = s.clone();
        let task = thread::spawn(move || {
            block_on(Admission::new(&t.room, || match t.offer(1) {
                Some(()) => Some(true),
                None => t.room.is_closed().then_some(false),
            }))
        });
        s.room.close();
        assert!(!task.join().unwrap());
    });
}

/// The I/O thread ends while a task goes to sleep before a full queue.
pub fn a_closed_gate_lets_nobody_sleep() {
    model(|| {
        let s = Arc::new((AtomicUsize::new(0), TaskGate::new()));
        let t = s.clone();
        let task = thread::spawn(move || {
            block_on(Admission::new(&t.1, || {
                (t.0.load(Ordering::Acquire) == 1).then_some(())
            }))
        });
        s.0.store(1, Ordering::Release);
        s.1.close();
        task.join().unwrap();
    });
}

/// The task is polled again through another waker while the item arrives.
pub fn a_moved_task_is_woken_through_its_last_waker() {
    model(|| {
        let m = Arc::new(Mailbox::new(4, usize::MAX));
        let t = m.clone();
        let task = thread::spawn(move || {
            let mut pop = pin!(t.pop());
            let first = pop.as_mut().poll(&mut Context::from_waker(Waker::noop()));
            match first {
                Poll::Ready(v) => v,
                Poll::Pending => block_on(pop),
            }
        });
        push(&m, 1);
        assert_eq!(task.join().unwrap(), Some(1));
    });
}
