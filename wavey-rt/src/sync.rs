//! The synchronisation primitives of [`mailbox`](crate::mailbox) and
//! [`tasks`](crate::tasks), named in one place: `tools/async-check` compiles
//! the same two files against loom's and explores their interleavings.

pub(crate) use std::hint::spin_loop;
pub(crate) use std::sync::atomic::{fence, AtomicBool, AtomicU64, AtomicUsize, Ordering};
pub(crate) use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};

/// `try_lock` attempts before an I/O thread gives up for this pass. A
/// consumer holds the lock for a pop (tens of nanoseconds), so a few dozen
/// spins outlast every holder that is actually running.
pub(crate) const TRY_LOCK_SPINS: u32 = 64;
