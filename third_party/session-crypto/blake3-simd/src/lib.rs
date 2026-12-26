//! BLAKE3: the hash, the keyed hash and the derivation of keys. **Not audited.**
//!
//! ```
//! use blake3_simd::{hash, keyed_hash, DeriveKey, Hasher};
//!
//! let mut out = [0; 32];
//! hash(b"some bytes", &mut out);
//! keyed_hash(&[7; 32], b"a message", &mut out);
//!
//! // The context is hashed by the compiler.
//! const SESSION: DeriveKey = DeriveKey::new("example.org 2026-12-25 session key");
//! SESSION.derive(b"key material", &mut out);
//! let mut two_keys = [0; 64];
//! SESSION.derive_parts(&[b"a shared secret", b"a transcript"], &mut two_keys);
//!
//! let mut hasher = Hasher::new();
//! hasher.update(b"some ").update(b"bytes");
//! let mut more = [0; 100];
//! hasher.finalize(&mut more);
//! ```
//!
//! # Kernels
//!
//! BLAKE3 cuts its input into chunks of 1024 bytes, which can be hashed side by side, and
//! those into blocks of 64, which cannot: each depends on the one before. There are kernels
//! for both, for SSE4.1, AVX2, AVX-512 and NEON, and one in general registers, which is the
//! fastest for a single chunk on Zen 5. Which one is used is found out once, at run time.
//! See the README.
//!
//! # Secrets
//!
//! No branch, index or other instruction whose time could differ depends on a key or on what
//! is hashed; lengths are public. When a function returns, nothing of either is left on its
//! stack or in the registers. A [`Hasher`] is wiped when it is dropped.

use core::mem::MaybeUninit;
use kernels::Kernel;
use portable::{chaining_value, compress, IV_BYTES};
use secret_bytes::{wipe_registers, wipe_slice, with_clean_stack};
use tree::Nodes;

mod hasher;
#[doc(hidden)]
pub mod kernels;
mod portable;
#[cfg(test)]
mod tests;
mod tree;

pub use hasher::Hasher;

/// A chaining value: what a chunk or a node of the tree comes to. A key is one, too.
type Cv = [u8; 32];

const BLOCK_LEN: usize = 64;
const CHUNK_LEN: usize = 1024;

/// What the hash is for: a flag that all blocks have.
#[derive(Clone, Copy, Debug)]
struct Mode {
    flags: u8,
}

impl Mode {
    const HASH: Self = Self { flags: 0 };
    const KEYED_HASH: Self = Self { flags: 1 << 4 };
    const DERIVE_KEY_CONTEXT: Self = Self { flags: 1 << 5 };
    const DERIVE_KEY_MATERIAL: Self = Self { flags: 1 << 6 };
}

/// How many bytes of the stack are wiped after an operation: more than it can need, also in
/// a build for size, which needs up to twice as many as one for speed. `tests/residue.rs`
/// looks whether it is enough.
struct Stack {
    /// Blocks one after the other.
    one: usize,
    /// Up to [`FEW`] chunks.
    few: usize,
    /// Up to [`SOME`].
    some: usize,
    /// Any number of them.
    many: usize,
}
const STACK: Stack = Stack {
    one: 2048,
    few: 5120,
    some: 10_240,
    many: 18_432,
};

/// For so many chunks there is less to be wiped.
const FEW: usize = 4;
const SOME: usize = 16;

/// The hash of `input`.
#[inline(never)]
pub fn hash(input: &[u8], out: &mut [u8; 32]) {
    one_shot(Kernel::detected(), &IV_BYTES, Mode::HASH, input, out);
}

/// The hash of `input` under a key of 32 bytes: a MAC, and a pseudorandom function.
///
/// To check a tag, compare in constant time, with `secret_bytes::Mask::equal_bytes`.
#[inline(never)]
pub fn keyed_hash(key: &[u8; 32], input: &[u8], out: &mut [u8; 32]) {
    one_shot(Kernel::detected(), key, Mode::KEYED_HASH, input, out);
}

/// Most of what is hashed is short, and most of what comes out are 32 bytes. That has a way
/// of its own, without the detours of the others.
#[inline]
fn one_shot(kernel: Kernel, key: &Cv, mode: Mode, input: &[u8], out: &mut [u8]) {
    if input.len() <= CHUNK_LEN {
        if let Ok(out) = <&mut Cv>::try_from(&mut *out) {
            let flags = tree::only_chunk_flags(mode, true);
            // The kernel is a function by itself, and what it leaves is below this one's frame.
            kernel.chain(key, input, 0, flags, out);
            return kernel.wipe_stack();
        }
    }
    longer(kernel, key, mode, input, out);
}

#[inline(never)]
fn longer(kernel: Kernel, key: &Cv, mode: Mode, input: &[u8], out: &mut [u8]) {
    if input.len() <= CHUNK_LEN {
        with_clean_stack::<{ STACK.one }, _>(|| one_chunk(kernel, key, mode, input, out));
    } else if input.len() <= FEW * CHUNK_LEN {
        with_clean_stack::<{ STACK.few }, _>(|| {
            some_chunks::<{ 2 * FEW }>(kernel, key, mode, input, out);
        });
    } else if input.len() <= SOME * CHUNK_LEN {
        with_clean_stack::<{ STACK.some }, _>(|| {
            some_chunks::<{ 2 * SOME }>(kernel, key, mode, input, out);
        });
    } else {
        with_clean_stack::<{ STACK.many }, _>(|| many_chunks(kernel, key, mode, input, out));
    }
    // The kernels have cleared those that they use, but there is `memcpy` too.
    wipe_registers();
}

/// The hash of up to [`CHUNK_LEN`] bytes.
#[inline(always)]
fn one_chunk(kernel: Kernel, key: &Cv, mode: Mode, input: &[u8], out: &mut [u8]) {
    let flags = tree::only_chunk_flags(mode, true);
    if let Ok(out) = <&mut Cv>::try_from(&mut *out) {
        return kernel.chain(key, input, 0, flags, out);
    }
    // The output comes from the last block, and that alone.
    let before = input.len().saturating_sub(1) / BLOCK_LEN * BLOCK_LEN;
    let (before, last) = input.split_at(before);
    if before.is_empty() {
        return tree::output(kernel, key, last, flags, out);
    }
    let mut cv = [0; 32];
    kernel.chain(
        key,
        before,
        0,
        tree::chunk_flags(mode, true, false),
        &mut cv,
    );
    tree::output(kernel, &cv, last, tree::only_chunk_flags(mode, false), out);
}

/// Two chunks to `N / 2`.
#[inline(always)]
fn some_chunks<const N: usize>(kernel: Kernel, key: &Cv, mode: Mode, input: &[u8], out: &mut [u8]) {
    let mut nodes = Nodes::<N>::EMPTY;
    let top = tree::below_top(kernel, key, mode, input, 0, &mut nodes);
    tree::root(kernel, key, mode, top, out);
}

/// Two chunks or more.
fn many_chunks(kernel: Kernel, key: &Cv, mode: Mode, input: &[u8], out: &mut [u8]) {
    const ALL: usize = tree::MOST * CHUNK_LEN;
    if input.len() <= ALL {
        some_chunks::<{ 2 * tree::MOST }>(kernel, key, mode, input, out);
    } else {
        Hasher::with(key, mode).all(kernel, input, out);
    }
}

/// The output for the parts of `input`, one behind the other.
fn parts(key: &Cv, mode: Mode, input: &[&[u8]], out: &mut [u8]) {
    {
        // To copy them costs much less than side by side saves.
        let mut all = Gathered {
            bytes: [const { MaybeUninit::uninit() }; FEW * CHUNK_LEN],
            len: 0,
        };
        if input.iter().all(|part| all.add(part)) {
            one_shot(Kernel::detected(), key, mode, all.bytes(), out);
        } else {
            long_parts(key, mode, input, out);
        }
    }
    wipe_registers();
}

/// The same for more than [`FEW`] chunks. By itself, so that [`parts`] need not make room on
/// the stack for a [`Hasher`].
#[inline(never)]
fn long_parts(key: &Cv, mode: Mode, input: &[&[u8]], out: &mut [u8]) {
    let mut hasher = Hasher::with(key, mode);
    for part in input {
        hasher.update(part);
    }
    hasher.finalize(out);
}

/// A few chunks of input in one piece. What has been written is wiped, and no more.
struct Gathered {
    bytes: [MaybeUninit<u8>; FEW * CHUNK_LEN],
    len: usize,
}

impl Gathered {
    /// Whether there was room for `part`.
    #[inline]
    fn add(&mut self, part: &[u8]) -> bool {
        let Some(room) = self.bytes[self.len..].get_mut(..part.len()) else {
            return false;
        };
        // SAFETY: there is room for as many bytes, and it is not where `part` is.
        unsafe {
            room.as_mut_ptr()
                .cast::<u8>()
                .copy_from_nonoverlapping(part.as_ptr(), part.len())
        };
        self.len += part.len();
        true
    }

    #[inline]
    fn bytes(&self) -> &[u8] {
        let written = &self.bytes[..self.len];
        // SAFETY: `add` has written all of them.
        unsafe { core::slice::from_raw_parts(written.as_ptr().cast(), written.len()) }
    }
}

impl Drop for Gathered {
    #[inline]
    fn drop(&mut self) {
        wipe_slice(&mut self.bytes[..self.len]);
    }
}

/// Two keys from two pieces of material of one block each.
fn two(kernel: Kernel, key: &Cv, material: [&[u8; BLOCK_LEN]; 2], keys: [&mut Cv; 2]) {
    let flags = tree::only_chunk_flags(Mode::DERIVE_KEY_MATERIAL, true);
    kernel.two_blocks(key, material, flags, keys);
    kernel.wipe_stack();
}

/// The derivation of keys for one use, which the context names: a string that is written in
/// the program, and nowhere else in the world.
///
/// To make one is a `const fn`, so that it costs nothing when the program runs:
///
/// ```
/// use blake3_simd::DeriveKey;
/// const HEADERS: DeriveKey = DeriveKey::new("example.org 2026-12-25 header key");
/// ```
#[derive(Clone, Copy)]
pub struct DeriveKey(Cv);

impl DeriveKey {
    /// # Panics
    ///
    /// If `context` has more than 1024 bytes. In a `const` that is an error of the compiler.
    #[must_use]
    pub const fn new(context: &str) -> Self {
        let input = context.as_bytes();
        assert!(input.len() <= CHUNK_LEN);
        let mut cv = IV_BYTES;
        let mut at = 0;
        loop {
            let left = input.len() - at;
            let last = left <= BLOCK_LEN;
            let len = if last { left } else { BLOCK_LEN };
            let mut block = [0; BLOCK_LEN];
            let mut i = 0;
            while i < len {
                block[i] = input[at + i];
                i += 1;
            }
            let flags = tree::context_flags(at == 0, last);
            cv = chaining_value(&compress(&cv, &block, 0, len as u32, flags));
            if last {
                return Self(cv);
            }
            at += BLOCK_LEN;
        }
    }

    /// A key from `material`, which should be hard to guess, as a whole, and not be used
    /// for anything else.
    #[inline(never)]
    pub fn derive(&self, material: &[u8], key: &mut [u8; 32]) {
        one_shot(
            Kernel::detected(),
            &self.0,
            Mode::DERIVE_KEY_MATERIAL,
            material,
            key,
        );
    }

    /// The same with the material in several parts, one behind the other, and as many bytes
    /// for keys as `keys` has.
    pub fn derive_parts(&self, material: &[&[u8]], keys: &mut [u8]) {
        parts(&self.0, Mode::DERIVE_KEY_MATERIAL, material, keys);
    }

    /// Two keys from two pieces of material, of one block each. Where the processor has AVX2
    /// that takes less time than one after the other.
    #[inline(never)]
    pub fn derive_two(&self, material: [&[u8; 64]; 2], keys: [&mut [u8; 32]; 2]) {
        two(Kernel::detected(), &self.0, material, keys);
    }

    /// The same for material that comes little by little.
    #[must_use]
    pub fn hasher(&self) -> Hasher {
        Hasher::with(&self.0, Mode::DERIVE_KEY_MATERIAL)
    }
}
