//! One answer from an I/O thread to the application thread that waits for
//! it. The I/O side stores the answer, raises a flag and unparks the other
//! thread: it takes no lock that anybody else can hold (the value's own is
//! free, because the waiting side touches it only once the flag is up).
//!
//! That includes the allocator's locks. Memory goes back to the heap it
//! came from, and glibc's `free` then takes the lock of that heap, which
//! the application thread may be holding when it is stopped. So the side
//! that waits, which allocated the shared block, also frees it.

use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

struct Shared<T> {
    value: Mutex<Option<T>>,
    /// The answer is in `value`, or none will come.
    done: AtomicBool,
}

/// The I/O side. Dropped unused, it tells the other side that no answer
/// will come.
pub(crate) struct Reply<T> {
    shared: Arc<Shared<T>>,
    waiter: Thread,
}

/// The side that waits: the thread that called [`reply`], and no other.
pub(crate) struct Answer<T> {
    shared: Arc<Shared<T>>,
    /// Not `Send`: `Reply` unparks the thread this was made on.
    here: PhantomData<*const ()>,
}

pub(crate) fn reply<T>() -> (Reply<T>, Answer<T>) {
    let shared = Arc::new(Shared {
        value: Mutex::new(None),
        done: AtomicBool::new(false),
    });
    let reply = Reply {
        shared: Arc::clone(&shared),
        waiter: thread::current(),
    };
    (
        reply,
        Answer {
            shared,
            here: PhantomData,
        },
    )
}

impl<T> Reply<T> {
    /// Never waits.
    pub(crate) fn send(self, value: T) {
        *self.shared.value.lock().unwrap_or_else(PoisonError::into_inner) = Some(value);
        // Dropping `self` says that it is there.
    }
}

impl<T> Drop for Reply<T> {
    fn drop(&mut self) {
        self.shared.done.store(true, Ordering::Release);
        self.waiter.unpark();
    }
}

impl<T> Answer<T> {
    /// Waits for the answer, for `timeout` at most (`None`, or longer than
    /// the clock can count: without limit).
    pub(crate) fn wait(self, timeout: Option<Duration>) -> Result<T, RecvTimeoutError> {
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        while !self.shared.done.load(Ordering::Acquire) {
            match deadline {
                None => thread::park(),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(RecvTimeoutError::Timeout);
                    }
                    thread::park_timeout(left);
                }
            }
        }
        // The other side is about to let go of the block; the last one out
        // frees it, and that is to be this thread.
        while Arc::strong_count(&self.shared) != 1 {
            thread::yield_now();
        }
        let mut value = self.shared.value.lock().unwrap_or_else(PoisonError::into_inner);
        value.take().ok_or(RecvTimeoutError::Disconnected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_arrives_whoever_is_first() {
        for early in [false, true] {
            let (tx, rx) = reply();
            let io = thread::spawn(move || {
                if !early {
                    thread::sleep(Duration::from_millis(20));
                }
                tx.send(7);
            });
            if early {
                io.join().unwrap();
                assert_eq!(rx.wait(Some(Duration::ZERO)), Ok(7));
            } else {
                assert_eq!(rx.wait(Some(Duration::MAX)), Ok(7));
                io.join().unwrap();
            }
        }
    }

    #[test]
    fn no_answer_is_told_from_a_late_one() {
        let (tx, rx) = reply::<u8>();
        assert_eq!(
            rx.wait(Some(Duration::from_millis(5))),
            Err(RecvTimeoutError::Timeout)
        );
        // Nobody waits any more: harmless.
        tx.send(1);
        let (tx, rx) = reply::<u8>();
        let io = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            drop(tx);
        });
        assert_eq!(rx.wait(None), Err(RecvTimeoutError::Disconnected));
        io.join().unwrap();
    }
}
