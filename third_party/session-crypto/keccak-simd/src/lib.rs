//! SHA3-256, SHA3-512, SHAKE128 and SHAKE256 (FIPS 202), for one input or for
//! several of equal length at once. **Not audited.**
//!
//! # One input
//!
//! ```
//! use keccak_simd::{sha3_256, Shake256};
//!
//! let mut hash = [0; 32];
//! sha3_256(&[b"in one part ", b"or in several"], &mut hash);
//!
//! let mut xof = Shake256::new();
//! xof.absorb(b"in one part ");
//! xof.absorb(b"or in several");
//! let mut out = [0; 100];
//! xof.squeeze(&mut out[..60]);
//! xof.squeeze(&mut out[60..]);
//! ```
//!
//! # `N` inputs at once
//!
//! [`Shake128Batch`] and [`Shake256Batch`] are for the samplers of ML-KEM and
//! ML-DSA: `N` streams from a common seed, each with its own last bytes. `N` is
//! how many are *needed*, any number from 1, and not how wide a register is: the
//! library shares them out among what the processor has.
//!
//! ```
//! use keccak_simd::Shake128Batch;
//!
//! // Three entries of a matrix, as in FIPS 203.
//! let rho = [7u8; 32];
//! let mut streams = Shake128Batch::<3>::new();
//! streams.start_seeded(&rho, &[[0, 0], [1, 0], [2, 0]]);
//! let mut blocks = [[0u8; 3 * 168]; 3];
//! streams.squeeze(blocks.each_mut());
//! ```
//!
//! [`State`] is the permutation by itself, for who wants to mix functions in one
//! batch.
//!
//! # Kernels
//!
//! The permutation has kernels for general registers, AVX2 (4 states), AVX-512
//! (8, 4 and 2) and the SHA-3 instructions of AArch64 (2); which ones the
//! processor has is found out once, at run time. See the README.
//!
//! # Secrets
//!
//! No branch, index or other instruction whose time could differ depends on what
//! is hashed; the lengths are public. States are wiped when dropped, and what an
//! operation needed of the stack when it is done. That does not include what a caller
//! does with [`State::words`], and words of the last input or output that was copied
//! stay in registers: see the README.

mod batch;
mod kernels;
mod permutation;
mod sponge;

pub use batch::{
    sha3_256_batch, sha3_512_batch, shake128_batch, shake256_batch, Shake128Batch, Shake256Batch,
    XofBatch,
};
pub use permutation::State;
pub use sponge::{
    sha3_256, sha3_512, shake128, shake256, Hash, Sha3_256, Sha3_512, Shake128, Shake256, Xof,
};

/// The rate of SHAKE128 in bytes: what one permutation takes in or gives out.
pub const SHAKE128_RATE: usize = 168;
/// The rate of SHAKE256 in bytes.
pub const SHAKE256_RATE: usize = 136;
/// The rate of SHA3-256 in bytes.
pub const SHA3_256_RATE: usize = 136;
/// The rate of SHA3-512 in bytes.
pub const SHA3_512_RATE: usize = 72;

/// The bits that FIPS 202 appends to a message for SHA3 (01) and for SHAKE (1111),
/// and the first 1 of the padding, lowest bit first.
const SHA3: u8 = 0b110;
const SHAKE: u8 = 0b1_1111;
