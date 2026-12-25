//! What every crate of this workspace needs to handle secrets. **Not audited.**
//!
//! * [`Mask`]: a yes or no that may be secret, made by comparing and used to
//!   select, assign and swap, without a branch or an index on it.
//! * [`wipe`], [`Secret`], [`Wiping`], [`with_clean_stack`], [`wipe_registers`]:
//!   overwriting secrets that are no longer needed.
//! * [`fill_random`]: random bytes from the operating system, or an error.
//! * [`memcheck`]: tells valgrind which memory is secret, so that it reports a
//!   branch or an index on it. Empty functions but in builds made for that.
//!
//! # Rules this crate cannot enforce
//!
//! * The *lengths* of slices are public everywhere.
//! * Moving or copying a [`Secret`] leaves the bytes it had where it was. Make it
//!   where it is to stay, [`Secret::zeroed`], and have functions fill it through
//!   `&mut`. A key that has to move goes on the heap: `Box<Secret<T>>`.
//! * [`wipe`] is about the memory it is given. It knows nothing of what a function put
//!   on the stack because it ran out of registers, for which there is
//!   [`with_clean_stack`], nor of the registers, for which there is [`wipe_registers`].
//!   Call that last: `with_clean_stack` does not.

mod ct;
pub mod memcheck;
mod random;
mod registers;
mod wipe;

pub use ct::{opaque, Mask, Word};
pub use random::{fill_random, RandomError};
pub use registers::wipe_registers;
pub use wipe::{wipe, wipe_slice, wipe_stack, with_clean_stack, Plain, Secret, Wiping};
