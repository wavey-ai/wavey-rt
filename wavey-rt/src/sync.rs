//! The synchronisation primitives of [`mailbox`](crate::mailbox),
//! [`tasks`](crate::tasks) and [`budget`](crate::budget), named in one place:
//! `tools/async-check` compiles the same three files against loom's and
//! explores their interleavings.

pub(crate) use std::hint::spin_loop;
pub(crate) use std::sync::atomic::{fence, AtomicBool, AtomicU64, AtomicUsize, Ordering};
pub(crate) use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};

/// `try_lock` attempts before an I/O thread gives up for this pass. A
/// consumer holds the lock for a pop (tens of nanoseconds), so a few dozen
/// spins outlast every holder that is actually running.
pub(crate) const TRY_LOCK_SPINS: u32 = 64;

/// Commands a shard's queue has slots for.
pub(crate) const MAX_COMMANDS: usize = 256;

/// Wakes a task. What runs here is the executor's code, as a rule on an I/O
/// thread that serves many other sessions and tasks: a panic in it ends
/// here (the panic hook has reported it) and not that thread.
pub(crate) fn wake(waker: std::task::Waker) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| waker.wake()));
}
