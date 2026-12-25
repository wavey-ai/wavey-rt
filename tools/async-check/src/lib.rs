//! wavey-rt's `mailbox.rs` and `tasks.rs`, the files themselves, compiled
//! against loom's primitives, and the models `tests/loom.rs` runs on them.
//!
//! A model fails when any explored interleaving loses a wake-up (loom reports
//! the deadlock), loses or duplicates an item, or takes a lock twice.

// Not everything the runtime uses appears in a model.
#![allow(dead_code)]

/// Stands in for `wavey-rt/src/sync.rs`.
mod sync {
    pub(crate) use loom::hint::spin_loop;
    pub(crate) use loom::sync::atomic::{fence, AtomicBool, AtomicU64, AtomicUsize, Ordering};
    pub(crate) use loom::sync::{Arc, Condvar, Mutex, MutexGuard};
    pub(crate) use std::sync::TryLockError;

    /// One attempt: every state in which more attempts would fail is
    /// reached, without exploring each spin.
    pub(crate) const TRY_LOCK_SPINS: u32 = 1;
}

#[path = "../../../wavey-rt/src/mailbox.rs"]
mod mailbox;
#[path = "../../../wavey-rt/src/tasks.rs"]
mod tasks;

pub mod models;
