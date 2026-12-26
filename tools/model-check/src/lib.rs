//! Exhaustive interleaving checks of the code that hands things to and from
//! I/O threads without a lock: `wavey-rt-mio/src/{queue,jobs}.rs` and
//! `wavey-rt/src/{wake,stats_cell}.rs`, as they are in the library (see
//! `build.rs`).
//! (`tools/async-check` has the mailboxes, the tasks and the budget.)
//!
//! ```text
//! cd tools/model-check
//! cargo test                          # loads may return old values
//! cargo test --features every-order   # every order of the operations
//! ```
//!
//! loom runs each test body again and again, with another order of its
//! threads' atomic operations or another of the values that the memory
//! model allows a load to return. Both commands are needed: loom remembers
//! only the last access to an atomic, so it misses that a store could have
//! come before another thread's load when the storing thread has loaded the
//! same atomic in between (as a queue's sender does with a stamp). With
//! `every-order` loads and stores are read-modify-writes. loom then misses
//! no order, but a load always returns the newest value.
//! A thread that parks and is never woken is reported as a
//! deadlock, so a lost wake-up fails a test without any time-out. Most
//! cases have too many orders to run them all; there a run interrupts
//! running threads at most three or four times (`up_to_preemptions`).
#![cfg(test)]
#![allow(dead_code)]

/// What the library files use, from loom.
mod sync {
    #[cfg(not(feature = "every-order"))]
    pub use loom::sync::atomic;
    pub use loom::sync::Arc;
    pub use std::sync::PoisonError;

    #[cfg(feature = "every-order")]
    pub mod atomic {
        use loom::sync::atomic as real;
        pub use real::{fence, Ordering};

        macro_rules! atomic {
            ($name:ident, $value:ty, $load:expr) => {
                #[derive(Default)]
                pub struct $name(real::$name);

                impl $name {
                    pub fn new(value: $value) -> Self {
                        Self(real::$name::new(value))
                    }

                    pub fn load(&self, order: Ordering) -> $value {
                        ($load)(&self.0, order)
                    }

                    pub fn store(&self, value: $value, order: Ordering) {
                        // Not `AcqRel`: a store acquires nothing.
                        let order = match order {
                            Ordering::SeqCst => Ordering::Release,
                            order => order,
                        };
                        self.0.swap(value, order);
                    }
                }

                /// For everything else.
                impl std::ops::Deref for $name {
                    type Target = real::$name;
                    fn deref(&self) -> &real::$name {
                        &self.0
                    }
                }
            };
        }
        atomic!(AtomicBool, bool, |a: &real::AtomicBool, o| a.fetch_or(false, o));
        atomic!(AtomicUsize, usize, |a: &real::AtomicUsize, o| a.fetch_add(0, o));
        atomic!(AtomicU32, u32, |a: &real::AtomicU32, o| a.fetch_add(0, o));
        atomic!(AtomicU64, u64, |a: &real::AtomicU64, o| a.fetch_add(0, o));
    }

    /// Not a lock at all: `queue` says that its locks are always free,
    /// because something else already gives one thread at a time the value. loom fails the check if two uses are not in a
    /// happens-before order without any help from here.
    pub struct Mutex<T>(loom::cell::UnsafeCell<T>);

    pub struct MutexGuard<'a, T>(loom::cell::MutPtr<T>, std::marker::PhantomData<&'a T>);

    // SAFETY: loom checks every access.
    unsafe impl<T: Send> Send for Mutex<T> {}
    // SAFETY: as above.
    unsafe impl<T: Send> Sync for Mutex<T> {}

    impl<T> Mutex<T> {
        pub fn new(value: T) -> Self {
            Self(loom::cell::UnsafeCell::new(value))
        }

        pub fn lock(&self) -> std::sync::LockResult<MutexGuard<'_, T>> {
            Ok(MutexGuard(self.0.get_mut(), std::marker::PhantomData))
        }
    }

    impl<T> std::ops::Deref for MutexGuard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            // SAFETY: loom has checked that this use is exclusive.
            unsafe { self.0.deref() }
        }
    }

    impl<T> std::ops::DerefMut for MutexGuard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            // SAFETY: as above.
            unsafe { self.0.deref() }
        }
    }

    /// The poll's waker: a wake-up is kept until the poll takes it.
    pub struct Waker(loom::sync::Notify);

    impl Waker {
        pub fn new() -> Self {
            Self(loom::sync::Notify::new())
        }

        pub fn wake(&self) -> std::io::Result<()> {
            self.0.notify();
            Ok(())
        }

        /// The poll, with no time-out.
        pub fn poll(&self) {
            self.0.wait();
        }
    }
}

/// For `jobs`, whose workers do wait for each other.
mod contended {
    pub use loom::sync::{Arc, Mutex};
    pub use std::sync::{OnceLock, PoisonError};
}

/// Parking with a token per thread. (loom's own `unpark` also releases a
/// thread that waits for something else, such as a lock.)
mod thread {
    use loom::sync::{Arc, Notify};
    pub use loom::thread::{yield_now, Builder};

    #[derive(Clone)]
    pub struct Thread(Arc<Notify>);

    loom::thread_local! {
        static ME: Thread = Thread(Arc::new(Notify::new()));
    }

    pub fn current() -> Thread {
        ME.with(Clone::clone)
    }

    pub fn park() {
        current().0.wait();
    }

    impl Thread {
        pub fn unpark(&self) {
            self.0.notify();
        }
    }

    /// There is no time in the model: any wait may be over at once.
    pub fn park_timeout(_: std::time::Duration) {
        yield_now();
    }
}

mod queue {
    include!(concat!(env!("OUT_DIR"), "/queue.rs"));
}
mod wake {
    include!(concat!(env!("OUT_DIR"), "/wake.rs"));
}
mod jobs {
    include!(concat!(env!("OUT_DIR"), "/jobs.rs"));
}
mod stats_cell {
    include!(concat!(env!("OUT_DIR"), "/stats_cell.rs"));
}

/// Statistics of two words that belong together.
mod figures {
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct SessionStats(pub u64, pub u64);

    pub fn pack(s: &SessionStats) -> [u64; 2] {
        [s.0, s.1]
    }

    pub fn unpack(words: &[u64; 2]) -> SessionStats {
        SessionStats(words[0], words[1])
    }
}

use loom::sync::Arc;
use std::sync::mpsc::TrySendError;

fn up_to_preemptions(bound: usize, check: impl Fn() + Send + Sync + 'static) {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(bound);
    model.check(check);
}

/// The models do reach the cases they are about: with one place and two
/// messages, a look finds nothing, the first or, after it, the second.
#[test]
#[cfg(feature = "every-order")]
fn every_outcome_is_reached() {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let all = seen.clone();
    loom::model(move || {
        let (tx, mut rx) = queue::bounded::<u32>(1);
        let sender =
            loom::thread::spawn(move || [1, 2].map(|message| tx.try_send(message).is_ok()));
        let looks = [rx.try_recv(), rx.try_recv()];
        let sent = sender.join().unwrap();
        seen.lock().unwrap().insert((sent, looks));
    });
    let want = [
        ([true, false], [None, None]),
        ([true, false], [None, Some(1)]),
        ([true, false], [Some(1), None]),
        ([true, true], [None, Some(1)]),
        ([true, true], [Some(1), None]),
        ([true, true], [Some(1), Some(2)]),
    ];
    assert_eq!(*all.lock().unwrap(), want.into());
}

/// Two senders and a consumer that looks at any time, on queues smaller
/// than what is sent: nothing is lost, doubled or reordered, a refusal is
/// only given by a full queue, and no lock is ever found taken.
fn senders_and_a_consumer(capacity: usize, each: u32, looks: usize) {
    up_to_preemptions(4, move || {
        let (tx, mut rx) = queue::bounded::<(u32, u32)>(capacity);
        let senders: Vec<_> = (0..2)
            .map(|who| {
                let tx = tx.clone();
                loom::thread::spawn(move || {
                    (0..each)
                        .filter(|&i| match tx.try_send((who, i)) {
                            Ok(()) => true,
                            Err(TrySendError::Full(back)) => {
                                assert_eq!(back, (who, i));
                                assert!(capacity < 2 * each as usize, "never that full");
                                false
                            }
                            Err(_) => panic!("closed"),
                        })
                        .collect::<Vec<u32>>()
                })
            })
            .collect();
        let mut got: [Vec<u32>; 2] = Default::default();
        let mut take = |rx: &mut queue::Receiver<(u32, u32)>| {
            let message = rx.try_recv();
            if let Some((who, i)) = message {
                got[who as usize].push(i);
            }
            message.is_some()
        };
        for _ in 0..looks {
            take(&mut rx);
        }
        let sent: Vec<Vec<u32>> = senders.into_iter().map(|t| t.join().unwrap()).collect();
        while take(&mut rx) {}
        assert_eq!(got.as_slice(), sent);
        assert!(tx.try_send((0, 9)).is_ok(), "an empty queue has room");
    });
}

#[test]
fn queue_of_one() {
    senders_and_a_consumer(1, 2, 2);
}

#[test]
fn queue_of_two() {
    senders_and_a_consumer(2, 2, 2);
}

#[test]
fn queue_with_room_for_all() {
    senders_and_a_consumer(4, 2, 2);
}

/// The protocol of the shard forwarding and the handshake answers: a
/// consumer that sleeps until the bell's waker fires gets everything,
/// though an unfinished message may hide a finished one from it.
#[test]
fn doorbell_loses_no_wake_up() {
    up_to_preemptions(3, || {
        let (tx, mut rx) = queue::bounded::<u32>(2);
        let shared = Arc::new((queue::Doorbell::new(), sync::Waker::new()));
        for who in 0..2 {
            let (tx, shared) = (tx.clone(), shared.clone());
            loom::thread::spawn(move || {
                tx.try_send(who).unwrap();
                if shared.0.ring() {
                    shared.1.wake().unwrap();
                }
            });
        }
        let mut got = 0;
        while got < 2 {
            if shared.0.answer() {
                while rx.try_recv().is_some() {
                    got += 1;
                }
            } else {
                shared.1.poll();
            }
        }
    });
}

/// The protocol of the runtime's and the clients' command queues: arm, look
/// once more, sleep.
fn gate(senders: u32, each: u32) {
    up_to_preemptions(if senders == 1 { 4 } else { 3 }, move || {
        let (tx, mut rx) = queue::bounded::<u32>(4);
        let waker = Arc::new(sync::Waker::new());
        let gate = Arc::new(wake::WakeGate::new(waker.clone()));
        for _ in 0..senders {
            let (tx, gate) = (tx.clone(), gate.clone());
            loom::thread::spawn(move || {
                for i in 0..each {
                    assert!(gate.send(&tx, i).is_ok());
                }
            });
        }
        let mut got = 0;
        let mut sleeps = 0;
        while got < senders * each {
            while rx.try_recv().is_some() {
                got += 1;
            }
            gate.arm();
            sleeps += 1;
            if rx.try_recv().is_some() {
                got += 1;
            } else if got < senders * each {
                waker.poll();
            }
            gate.disarm();
        }
        assert!(gate.wakes() <= sleeps, "one wake-up a sleep at most");
    });
}

#[test]
fn wake_gate_loses_no_wake_up_with_one_sender() {
    gate(1, 2);
}

#[test]
fn wake_gate_loses_no_wake_up_with_two_senders() {
    gate(2, 1);
}

/// A shard's thread ends (by a panic; `Runtime` joins it otherwise) while
/// one thread sends a frame and another waits for an answer: the one that
/// waits is told, whatever the first left unfinished in front of its
/// command.
#[test]
fn a_waiting_caller_learns_that_the_consumer_is_gone() {
    /// Tells the caller when it is dropped, answered or not.
    struct Asked(Arc<loom::sync::Notify>);
    impl Drop for Asked {
        fn drop(&mut self) {
            self.0.notify();
        }
    }
    enum Cmd {
        Frame,
        Query(#[allow(dead_code)] Asked),
    }
    up_to_preemptions(3, || {
        let (tx, mut rx) = queue::bounded::<Cmd>(2);
        let gate = Arc::new(wake::WakeGate::new(Arc::new(sync::Waker::new())));
        let (frames, theirs) = (tx.clone(), gate.clone());
        loom::thread::spawn(move || {
            let _ = theirs.send(&frames, Cmd::Frame);
        });
        loom::thread::spawn(move || {
            drop(rx.try_recv());
            drop(rx);
        });
        let told = Arc::new(loom::sync::Notify::new());
        // As in `ShardHandle::push`.
        if let Ok(true) = gate.send(&tx, Cmd::Query(Asked(told.clone()))) {
            told.wait();
        }
    });
}

/// Every job is done before the pool is let go, without a later one to push
/// it along, and the workers end when the handle is dropped (loom reports
/// threads that are still parked).
fn pool(io_threads: usize, workers: usize) {
    use loom::sync::atomic::{AtomicUsize, Ordering};
    struct Done(AtomicUsize, sync::Waker);
    up_to_preemptions(3, move || {
        let done = Arc::new(Done(AtomicUsize::new(0), sync::Waker::new()));
        let jobs = Arc::new(
            jobs::Jobs::<Arc<Done>>::spawn("model", workers, 2, || (), |done| {
                done.0.fetch_add(1, Ordering::AcqRel);
                done.1.wake().unwrap();
            })
            .unwrap(),
        );
        let other = (io_threads == 2).then(|| {
            let (jobs, done) = (jobs.clone(), done.clone());
            loom::thread::spawn(move || {
                assert!(jobs.submit(done).is_ok());
            })
        });
        assert!(jobs.submit(done.clone()).is_ok());
        while done.0.load(Ordering::Acquire) < io_threads {
            done.1.poll();
        }
        if let Some(other) = other {
            other.join().unwrap();
        }
    });
}

#[test]
fn one_io_thread_and_one_worker() {
    pool(1, 1);
}

#[test]
fn two_io_threads_and_one_worker() {
    pool(2, 1);
}

#[test]
fn one_io_thread_and_two_workers() {
    pool(1, 2);
}

/// Statistics are read while they are published again and again: what a
/// reader gets is one publication and not parts of two, and never an older
/// one than it had before. (Three more after the first, because the third
/// goes where the first was.)
#[test]
fn a_snapshot_is_whole_and_the_next_one_no_older() {
    use figures::SessionStats;
    let nth = |n| SessionStats(n, 10 * n);
    up_to_preemptions(4, move || {
        let cell = Arc::new(stats_cell::StatsCell::with(Some(nth(1))));
        let writer = cell.clone();
        let io = loom::thread::spawn(move || (2..=4).for_each(|n| writer.publish(&nth(n))));
        let mut last = 1;
        for _ in 0..2 {
            let seen = cell.read().expect("there was one from the start");
            assert_eq!(seen, nth(seen.0), "parts of two publications");
            assert!(seen.0 >= last, "{} after {last}", seen.0);
            last = seen.0;
        }
        io.join().unwrap();
        assert_eq!(cell.read(), Some(nth(4)));
    });
}
