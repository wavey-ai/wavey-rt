//! AES-256-GCM (NIST SP 800-38D, 96-bit nonce, 128-bit tag) written once,
//! generically over a [`Backend`] of SIMD primitives. `aarch64.rs` and
//! `x86.rs` supply the backends and the `#[target_feature]` entry points that
//! this code is inlined into.
//!
//! # Shape
//!
//! * **Counter mode** runs eight vectors wide: eight AES states are in flight
//!   per chunk, so the AES units stay busy instead of waiting on one state's 14
//!   rounds. A chunk is 8 blocks (128 bytes) with 128-bit vectors and 16
//!   blocks (256 bytes) with VAES.
//! * **GHASH** multiplies by precomputed powers of `H` and reduces once per
//!   chunk (aggregated, or deferred, reduction): the products are independent,
//!   and the serial dependency from one chunk to the next is one
//!   multiplication and one reduction long.
//! * **Sealing is stitched**: each chunk is encrypted and hashed in one pass.
//!   The hash of a chunk needs that chunk's ciphertext, so the loop hashes the
//!   previous chunk's ciphertext next to the AES rounds of the current chunk:
//!   the two are independent and run side by side. (NEON has registers enough
//!   to keep the previous chunk; x86 reads it back from the output.)
//! * **Opening is one pass too.** GHASH is over the ciphertext, which is the
//!   input, so the hash and the AES rounds of the same chunk are independent
//!   and need no lag. The plaintext is therefore written before the tag is
//!   known; if the tag then fails, the output is taken back before the call
//!   returns: an in-place open re-applies the keystream, which restores the
//!   ciphertext bit for bit (what an implementation that verifies before it
//!   decrypts, as `portable` does, leaves there), and an open into a separate
//!   buffer zeroes that buffer.
//! * **A forged packet costs more than a genuine one**: it is hashed and
//!   decrypted like any other, and in place also encrypted again, where
//!   RustCrypto `aes-gcm`, wavey-rt's fallback when this was measured for
//!   e054991, stops after the hash. For 1316 bytes opened in place on Zen 3
//!   that is 2727 instructions with `vaes-vpclmulqdq-avx2`, 4959 with
//!   `aesni-avx` and 5474 with `aesni`, against 3568 for RustCrypto: more only
//!   on a CPU without VAES. (Genuine, into another buffer: 1718, 3105 and 3457,
//!   against 6576.)
//! * **Short inputs and tails**: what is left after the last full chunk (and
//!   that is the whole payload of a small packet) takes a 128-byte step where a
//!   chunk is 256 bytes, a 64-byte step, and a last batch of at most 64 bytes
//!   in which the counter block that masks the tag rides along, so that it
//!   never costs an AES latency of its own. The bytes of a last partial block
//!   are picked up and put down in two overlapping pieces that lie inside it:
//!   nothing is read or written outside the caller's slices. The length block
//!   is folded into the last GHASH group.
//!
//! # Constant time
//!
//! Every data-dependent step is an AES round instruction, a carry-less
//! multiplication, or an XOR / shuffle / shift of a register. Branches, shift
//! counts and table indices depend only on lengths, which are public; the one branch
//! on secret-derived data is "does the tag match", whose outcome is the
//! function's result. The tag comparison itself is constant-time.
//!
//! # What may go to the stack
//!
//! Nothing overwrites the stack after a call: it would cost every packet 26 to
//! 42 instructions. So nothing that was made from the key may be put there: no
//! round key and no power of `H`, but no AES state either (one round key away
//! from a counter block, which anybody knows) and no GHASH sum. Which values go
//! to the stack is the compiler's choice. Left to itself it moves loads away
//! from where they are used, joins two loads of one address, reorders the steps,
//! and then has more in its hands than there are registers.
//!
//! (On 32-bit x86 there are eight vector registers and not sixteen, too few for
//! the eight AES states alone. There the stack is overwritten after each call:
//! `CLEANED` in `mod.rs`.)
//!
//! [`Backend::x_pin`] and [`fresh`] leave it no such choice. Each is an `asm!`
//! block without an instruction: it tells the compiler that a value has to be in
//! a register here, and that memory, the key's too, may have changed. The code
//! between two of them needs fewer registers than there are. That costs nothing
//! and saves what the stack traffic cost.
//!
//! Plaintext may not go there either, which nobody but the caller has. It is
//! loaded as late as the last AES round (`chunk_crypt` in `aarch64.rs`), or else
//! right before a batch of so few blocks that all of it stays in registers.
//!
//! What is still put there is public: the counter, the length block, ciphertext
//! on its way through an open, lengths and addresses. All of it is in pieces of
//! at most 16 bytes, because Rust aligns a frame to no more: a value of 32 bytes
//! could lie across two pages, and at those positions of the caller's stack each
//! message took up to twice as long.
//!
//! All this is about the compiled code, not about this source.
//! `tests/residue.rs` looks at the stack after every operation, and
//! `scripts/stack_moves.sh` at the instructions of x86-64. Two scripts list the
//! builds in which all this was found to hold, and look at each:
//!
//! * `scripts/x86_64_builds.sh`, with the pinned compiler and with the oldest one
//!   that the workspace allows;
//! * `scripts/aarch64_linux.sh`, with the pinned compiler.
//!
//! They try `opt-level` 3 and 2 with thin LTO, full LTO and none, with one codegen
//! unit and with Cargo's 16, and several target CPUs; not every combination of
//! those, but the ones that are in their lists. It does **not** hold at
//! `opt-level` 1, `"s"` or `"z"`, nor with `lto = "off"` and more than one codegen
//! unit. (`lto = false` is something else: the units of one crate still get thin
//! LTO. All this is about the kernels of this module; those without AES
//! instructions overwrite the stack that they used, and pass the test there too:
//! `soft/mod.rs`.) And built for
//! `znver3`, which cannot run it, the AVX-512 open moves 64 bytes of the
//! received ciphertext over the stack: no secret, but they can lie across two
//! pages. About any other build only the test can tell. Run both scripts when
//! the compiler changes.
//!
//! # GHASH arithmetic
//!
//! GHASH works in GF(2^128) with the bits of each byte reflected. Loading a
//! block as a big-endian 128-bit integer `phi(a)` turns the field's `x` into
//! `y^-1` modulo the reflected polynomial
//! `P = y^128 + y^127 + y^126 + y^121 + 1`, and then
//! `phi(a * b) = phi(a) * phi(b) * y^-127 (mod P)`. A Montgomery reduction
//! computes `T * y^-128 (mod P)` from a 256-bit carry-less product `T` with two
//! multiplications by the constant `0xC2 << 56`, so the table holds
//! `phi(H^k) * y` and `reduce(clmul(phi(a), phi(H^k) * y)) = phi(a * H^k)`.

use crate::kernel::{bit_lengths, Nonce};

/// AES-256: 14 rounds, 15 round keys.
pub(super) const ROUND_KEYS: usize = 15;

/// Powers of `H` in a key's table: one per block of the widest chunk.
pub(super) const POWERS: usize = if cfg!(any(target_arch = "x86", target_arch = "x86_64")) {
    16
} else {
    8
};

/// The step between a 256-byte chunk and the tail.
const HALF: usize = 128;

/// The low limb of the reflected polynomial, as the Montgomery reduction uses it.
pub(super) const POLY: u64 = 0xC200_0000_0000_0000;

/// Sliding mask: 16 bytes loaded at offset `16 - n` have their first `n` bytes set.
static MASK: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// One direction's key: the GHASH key powers and the AES-256 encryption
/// schedule. Plain data, no pointers; wiped by its owner when dropped. All
/// zeroes is a valid value (of no use as a key).
///
/// The tables come first so that they start at the struct's alignment.
#[cfg_attr(any(target_arch = "x86", target_arch = "x86_64"), repr(C, align(32)))]
#[cfg_attr(target_arch = "aarch64", repr(C, align(16)))]
#[derive(Clone, Copy)]
pub(crate) struct KeyData {
    /// `phi(H^p) * y` at index `POWERS - p`, highest power first, so that the
    /// blocks of a group and their powers sit in the same order in memory.
    /// Limb order within an entry is the backend's register layout.
    pub(super) h: [[u64; 2]; POWERS],
    /// The same entries with the two limbs exchanged (NEON only: `PMULL`
    /// multiplies like-numbered lanes, and this saves a shuffle per block).
    #[cfg(target_arch = "aarch64")]
    pub(super) hsw: [[u64; 2]; POWERS],
    /// The two limbs of each entry XORed together, for Karatsuba's middle
    /// product (x86 only; the order is `x86::hx_index`).
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    pub(super) hx: [u64; POWERS],
    /// Round keys 0..=14 in FIPS 197 byte order.
    pub(super) rk: [[u8; 16]; ROUND_KEYS],
    /// `[POLY, 0]`, which is no secret (x86 only, see `x86::poly`). This would
    /// be padding otherwise.
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    pub(super) poly: [u64; 2],
}

/// What [`Backend::x_aes_xor`] does between the AES rounds.
///
/// A trait and not a closure, because a closure cannot be `#[inline(always)]`. If
/// the compiler makes a function of one, that is compiled for a CPU without the
/// backend's features: each carry-less multiplication in it is a call, and the
/// sums and the AES states are in memory meanwhile.
///
/// # Safety
///
/// Implementations may use the backend's CPU instructions: as for [`Backend`],
/// the method is `#[inline(always)]` and called only where they are enabled.
pub(super) unsafe trait Between {
    /// Called once for each `r` in `1..14`, in that order, after round `r`.
    unsafe fn after(&mut self, r: usize);
}

// SAFETY: there are no instructions in it.
unsafe impl Between for () {
    #[inline(always)]
    unsafe fn after(&mut self, _r: usize) {}
}

/// SIMD primitives for one instruction set.
///
/// `X` is one 16-byte block. A chunk is `CHUNK` bytes, 128 or 256.
///
/// GHASH values (`y`, the accumulators, the result of `x_to_ghash`) are in the
/// backend's own register layout of `phi(..)`; only the backend looks inside.
///
/// # Safety
///
/// Implementations use CPU instructions beyond the target's baseline. Every
/// method must only be called on a CPU that supports the backend's features
/// (the backend documents them), and the methods are `#[inline(always)]` so
/// that they are compiled inside a caller that enables those features with
/// `#[target_feature]`. Pointer arguments must be valid for the number of
/// bytes each method states; a `src` and `dst` pair is identical or disjoint.
pub(super) unsafe trait Backend {
    type X: Copy;
    /// Counter-block generator state.
    type Ctr: Copy;
    /// A chunk of ciphertext that is still to be hashed: its blocks in
    /// registers, or a pointer to it.
    type Held: Copy;
    /// Bytes per chunk: 128, or 256 (then `half_seal` and `half_open` exist).
    const CHUNK: usize;
    /// Powers of `H` this backend multiplies by (at most the table's size).
    const POWERS_USED: usize = Self::CHUNK / 16;

    // --- key setup ----------------------------------------------------------

    /// FIPS 197 `SubWord`: the AES S-box on each byte of `w`.
    unsafe fn sub_word(w: u32) -> u32;
    /// The fifteen round keys of `key` (FIPS 197 §5.2).
    #[inline(always)]
    unsafe fn round_keys(key: &[u8; 32], rk: &mut [[u8; 16]; ROUND_KEYS]) {
        // SAFETY: the caller's contract.
        unsafe { round_keys_by_words::<Self>(key, rk) }
    }
    /// Writes the table entry of `H^p` from `x = phi(H^p) * y`.
    unsafe fn x_store_power(k: &mut KeyData, p: usize, x: Self::X);
    /// Reads it back.
    unsafe fn x_power(k: &KeyData, p: usize) -> Self::X;
    /// Fills the table of powers from `one`, the entry of `H` itself.
    #[inline(always)]
    unsafe fn powers(k: &mut KeyData, one: Self::X) {
        // SAFETY: the caller's contract.
        unsafe { powers_one_by_one::<Self>(k, one) }
    }

    // --- one block ----------------------------------------------------------

    unsafe fn x_zero() -> Self::X;
    /// Loads 16 bytes from `p` (any alignment).
    unsafe fn x_load(p: *const u8) -> Self::X;
    /// The same for associated data, as a rule a header that the caller has only
    /// just written. A processor passes a store that is still on its way to the
    /// cache on to a load if that one store covers all that is loaded; if not, the
    /// load waits, on Zen 5 long enough to cost a small packet as much again. So
    /// x86 loads two times eight bytes: a header written in words of eight bytes, or
    /// copied in larger pieces, does not make it wait. (Not measured on AArch64,
    /// where `STP` writes 16 bytes with one store.)
    #[inline(always)]
    unsafe fn x_load_header(p: *const u8) -> Self::X {
        // SAFETY: the caller's contract.
        unsafe { Self::x_load(p) }
    }
    /// Stores 16 bytes to `p` (any alignment).
    unsafe fn x_store(p: *mut u8, x: Self::X);
    unsafe fn x_xor(a: Self::X, b: Self::X) -> Self::X;
    unsafe fn x_and(a: Self::X, b: Self::X) -> Self::X;
    /// A block as loaded -> its GHASH-domain form.
    unsafe fn x_to_ghash(x: Self::X) -> Self::X;
    /// GHASH-domain form -> the block's bytes.
    unsafe fn x_from_ghash(x: Self::X) -> Self::X;
    /// The GHASH-domain form of the 128-bit integer `hi * 2^64 + lo`.
    unsafe fn x_from_limbs(hi: u64, lo: u64) -> Self::X;
    /// The inverse of `x_from_limbs`: `(hi, lo)`.
    unsafe fn x_limbs(x: Self::X) -> (u64, u64);
    /// `acc += x * H^p` as an unreduced product, `1 <= p <= 8`; `acc` holds the
    /// backend's partial sums `[low, middle, high]`.
    unsafe fn x_mul_acc(acc: &mut [Self::X; 3], x: Self::X, k: &KeyData, p: usize);
    /// Montgomery reduction of an accumulator to a GHASH-domain block.
    unsafe fn x_reduce(acc: &[Self::X; 3]) -> Self::X;
    /// Returns `x`. To the compiler it is a new value, made in a register from
    /// `x` and from all memory, which this may also have written to: it does not
    /// move loads, or what `x` was made of, from one side to the other. There is
    /// no instruction in it.
    unsafe fn x_pin(x: Self::X) -> Self::X;
    /// `data[i] ^ AES_K(blocks[i])` for the first `count` of `N` blocks, side
    /// by side; the other results are unspecified. (`count` is a constant at
    /// every call once this is inlined.) `between` is work that does not depend
    /// on the AES states.
    unsafe fn x_aes_xor<const N: usize>(
        k: &KeyData,
        blocks: &[Self::X; N],
        data: &[Self::X; N],
        count: usize,
        between: &mut impl Between,
    ) -> [Self::X; N];

    // --- counter blocks -----------------------------------------------------

    /// Generator positioned at `nonce || 1` (the block that masks the tag).
    unsafe fn ctr_init(nonce: Nonce) -> Self::Ctr;
    /// The next `N` counter blocks.
    unsafe fn x_ctrs<const N: usize>(c: &mut Self::Ctr) -> [Self::X; N];

    // --- one chunk ----------------------------------------------------------

    /// Holds the `CHUNK` bytes at `p` for hashing. They must stay readable and
    /// unchanged until the call that takes the result has returned, except
    /// that `chunk_crypt_ghash` may itself overwrite them.
    unsafe fn chunk_hold(p: *const u8) -> Self::Held;
    /// Counter mode over one chunk, `dst = src ^ keystream`; holds the output.
    unsafe fn chunk_crypt(
        k: &KeyData,
        c: &mut Self::Ctr,
        src: *const u8,
        dst: *mut u8,
    ) -> Self::Held;
    /// GHASH of one chunk of `n` blocks,
    /// `(y ^ B0) * H^n ^ B1 * H^(n-1) ^ .. ^ B(n-1) * H`, reduced.
    unsafe fn chunk_ghash(k: &KeyData, y: Self::X, held: Self::Held) -> Self::X;
    /// `chunk_ghash` of `held` and `chunk_crypt` from `src` to `dst` side by
    /// side. Everything is read before anything is written, so `held` may be
    /// the chunk at `src`, and `src` may be `dst`. `OPEN` says that `held` is the
    /// chunk at `src`.
    unsafe fn chunk_crypt_ghash<const OPEN: bool>(
        k: &KeyData,
        c: &mut Self::Ctr,
        y: Self::X,
        held: Self::Held,
        src: *const u8,
        dst: *mut u8,
    ) -> (Self::X, Self::Held);

    // --- 128 bytes, where a chunk is 256 ------------------------------------

    /// Counter mode over 128 bytes and GHASH of the output.
    unsafe fn half_seal(
        _k: &KeyData,
        _c: &mut Self::Ctr,
        _y: Self::X,
        _src: *const u8,
        _dst: *mut u8,
    ) -> Self::X {
        unreachable!("CHUNK is 128")
    }
    /// GHASH of 128 bytes of input and counter mode over them.
    unsafe fn half_open(
        _k: &KeyData,
        _c: &mut Self::Ctr,
        _y: Self::X,
        _src: *const u8,
        _dst: *mut u8,
    ) -> Self::X {
        unreachable!("CHUNK is 128")
    }
}

// ---------------------------------------------------------------------------
// Key setup
// ---------------------------------------------------------------------------

/// FIPS 197 §5.2 key expansion for Nk = 8, a word at a time with the backend's
/// `SubWord`: what [`Backend::round_keys`] does unless the backend has a way of
/// its own.
///
/// # Safety
///
/// The CPU must support backend `B` (see [`Backend`]).
#[inline(always)]
pub(super) unsafe fn round_keys_by_words<B: Backend + ?Sized>(
    key: &[u8; 32],
    rk: &mut [[u8; 16]; ROUND_KEYS],
) {
    // On little-endian words: the first byte of a word is its low byte, so
    // RotWord is a right rotation and Rcon lands in the low byte. `w` holds the last
    // eight words, which is as far back as the recurrence
    // `w[i] = w[i - 8] ^ f(w[i - 1])` looks.
    let mut w = [0u32; 8];
    // Fixed-size chunks: `chunks_exact` has a division by its chunk size in
    // the copy that the compiler keeps out of line (`tools/no_division.sh`).
    for (word, bytes) in w.iter_mut().zip(key.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*bytes);
    }
    let store = |rk: &mut [u8; 16], words: &[u32]| {
        for (dst, word) in rk.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *dst = word.to_le_bytes();
        }
    };
    store(&mut rk[0], &w[..4]);
    store(&mut rk[1], &w[4..]);
    let mut rcon = 1u32;
    for r in 2..ROUND_KEYS {
        // Round keys come from the two halves in turn; the word before the
        // first of a half is the last of the other.
        let (new, before) = if r % 2 == 0 { (0, 7) } else { (4, 3) };
        // SAFETY: the caller guarantees the backend's CPU features.
        let mut t = unsafe {
            if new == 0 {
                B::sub_word(w[before].rotate_right(8)) ^ rcon
            } else {
                B::sub_word(w[before])
            }
        };
        for word in &mut w[new..new + 4] {
            t ^= *word;
            *word = t;
        }
        if new == 0 {
            rcon <<= 1;
        }
        store(&mut rk[r], &w[new..new + 4]);
    }
    secret_bytes::wipe(&mut w);
}

/// What [`Backend::powers`] does unless the backend has a way of its own.
///
/// The product of two entries, reduced, is the entry of the summed exponent:
/// `(phi(H^a) * y) * (phi(H^b) * y) * y^-128 = phi(H^a) * phi(H^b) * y^-127 * y
/// = phi(H^(a+b)) * y`. Each power is made from two of half its exponent, so the
/// longest chain of dependent multiplications is log2(POWERS_USED).
///
/// # Safety
///
/// The CPU must support backend `B` (see [`Backend`]).
#[inline(always)]
unsafe fn powers_one_by_one<B: Backend + ?Sized>(k: &mut KeyData, one: B::X) {
    // SAFETY: the caller guarantees the backend's CPU features; every power read
    // (`p / 2` and `p - p / 2`, both in `1..p` and at most 8) has been written
    // before.
    unsafe {
        B::x_store_power(k, 1, one);
        for p in 2..=B::POWERS_USED {
            let mut acc = [B::x_zero(); 3];
            B::x_mul_acc(&mut acc, B::x_power(k, p / 2), k, p - p / 2);
            B::x_store_power(k, p, B::x_reduce(&acc));
        }
    }
}

/// Expands `key` into the round keys and the GHASH key powers, in place: the
/// tables are only ever written where they stay. A `KeyData` returned by value
/// would be copied from one stack frame to the next, and nothing wipes those
/// copies.
///
/// # Safety
///
/// The CPU must support backend `B` (see [`Backend`]).
#[inline(always)]
pub(super) unsafe fn key_setup<B: Backend>(k: &mut KeyData, key: &[u8; 32]) {
    // SAFETY: forwarded contract.
    unsafe {
        let one = keys_and_first_power::<B>(k, key);
        B::powers(k, one);
    }
}

/// The first part of [`key_setup`]: writes the round keys, and returns the table's
/// entry of `H` itself, `phi(H) * y`.
///
/// # Safety
///
/// The CPU must support backend `B` (see [`Backend`]).
#[inline(always)]
pub(super) unsafe fn keys_and_first_power<B: Backend>(k: &mut KeyData, key: &[u8; 32]) -> B::X {
    // SAFETY: the caller guarantees the backend's CPU features.
    unsafe { B::round_keys(key, &mut k.rk) };
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        k.poly = [POLY, 0];
    }

    // H = AES_K(0^128), as the limbs of phi(H).
    // SAFETY: the caller guarantees the backend's CPU features.
    let (mut hi, mut lo) = unsafe {
        let zero = B::x_zero();
        let [h] = B::x_aes_xor::<1>(k, &[zero], &[zero], 1, &mut ());
        B::x_limbs(B::x_to_ghash(h))
    };
    // phi(H) * y (mod P): shift left by one; the bit shifted out is reduced
    // with P's low 128 bits, selected by a mask and not by a branch.
    let carry = 0u64.wrapping_sub(hi >> 63);
    hi = (hi << 1) | (lo >> 63);
    lo <<= 1;
    hi ^= carry & POLY;
    lo ^= carry & 1;

    // SAFETY: as above.
    unsafe { B::x_from_limbs(hi, lo) }
}

// ---------------------------------------------------------------------------
// GHASH over a byte string
// ---------------------------------------------------------------------------

/// Loads the `n` bytes at `p`, `1 <= n <= 15`, followed by zeroes.
///
/// Two loads of the same power-of-two size, one from each end, cover any
/// length without a `memcpy` call and without a byte outside `p .. p + n`.
/// Branches depend on the length only.
///
/// # Safety
///
/// Backend CPU features; `p` valid for reads of `n` bytes; `1 <= n <= 15`.
#[inline(always)]
unsafe fn load_partial<B: Backend>(p: *const u8, n: usize) -> B::X {
    debug_assert!((1..16).contains(&n));
    // SAFETY: every access lies in `p .. p + n`: `W` bytes at offset 0 and at
    // offset `n - W`, for `W` = 8, 4 only when `n >= W`; and single bytes at
    // offsets 0, `n / 2` and `n - 1`. The result goes through a 16-byte array.
    unsafe {
        let (lo, hi);
        if n >= 8 {
            lo = u64::from_le_bytes(p.cast::<[u8; 8]>().read());
            let end = u64::from_le_bytes(p.add(n - 8).cast::<[u8; 8]>().read());
            // The top `n - 8` bytes of `end`; the shift is split because it
            // is 64 when `n` is 8.
            hi = (end >> 1) >> (8 * (16 - n) - 1);
        } else if n >= 4 {
            let start = u32::from_le_bytes(p.cast::<[u8; 4]>().read());
            let end = u32::from_le_bytes(p.add(n - 4).cast::<[u8; 4]>().read());
            lo = u64::from(start) | (u64::from(end) << (8 * (n - 4)));
            hi = 0;
        } else {
            lo = u64::from(p.read())
                | (u64::from(p.add(n / 2).read()) << (8 * (n / 2)))
                | (u64::from(p.add(n - 1).read()) << (8 * (n - 1)));
            hi = 0;
        }
        let bytes = (u128::from(lo) | (u128::from(hi) << 64)).to_le_bytes();
        B::x_load(bytes.as_ptr())
    }
}

/// Stores the first `n` bytes of `x` at `p`, `1 <= n <= 15`; the mirror image
/// of [`load_partial`].
///
/// # Safety
///
/// Backend CPU features; `p` valid for writes of `n` bytes; `1 <= n <= 15`.
#[inline(always)]
unsafe fn store_partial<B: Backend>(p: *mut u8, x: B::X, n: usize) {
    debug_assert!((1..16).contains(&n));
    // SAFETY: the accesses are those of `load_partial`, as writes.
    unsafe {
        let mut bytes = [0u8; 16];
        B::x_store(bytes.as_mut_ptr(), x);
        let v = u128::from_le_bytes(bytes);
        let lo = v as u64;
        if n >= 8 {
            p.cast::<[u8; 8]>().write(lo.to_le_bytes());
            let end = (v >> (8 * (n - 8))) as u64;
            p.add(n - 8).cast::<[u8; 8]>().write(end.to_le_bytes());
        } else if n >= 4 {
            p.cast::<[u8; 4]>().write((lo as u32).to_le_bytes());
            let end = (lo >> (8 * (n - 4))) as u32;
            p.add(n - 4).cast::<[u8; 4]>().write(end.to_le_bytes());
        } else {
            p.write(lo as u8);
            p.add(n / 2).write((lo >> (8 * (n / 2))) as u8);
            p.add(n - 1).write((lo >> (8 * (n - 1))) as u8);
        }
    }
}

/// One GHASH group of associated data: the `rem` bytes at `p` as `t` blocks,
/// `1 <= t <= 8`, the last zero-padded if it is partial. Any bytes after `16 * t`
/// are ignored.
///
/// # Safety
///
/// Backend CPU features; `p` valid for reads of `rem` bytes;
/// `16 * (t - 1) < rem`.
#[inline(always)]
unsafe fn ghash_group<B: Backend>(
    k: &KeyData,
    y: B::X,
    p: *const u8,
    rem: usize,
    t: usize,
) -> B::X {
    // SAFETY: block `i < t` is read whole if 16 bytes remain after `16 * i`,
    // and otherwise with exactly the bytes that remain (at least one, because
    // `16 * (t - 1) < rem`): all of it is inside `p .. p + rem`. The powers
    // `t - i` are in `1..=8`.
    unsafe {
        let mut acc = [B::x_zero(); 3];
        for i in 0..t {
            let left = rem - 16 * i;
            let block = if left >= 16 {
                B::x_load_header(p.add(16 * i))
            } else {
                load_partial::<B>(p.add(16 * i), left)
            };
            let mut x = B::x_to_ghash(block);
            if i == 0 {
                x = B::x_xor(x, y);
            }
            B::x_mul_acc(&mut acc, x, k, t - i);
        }
        B::x_reduce(&acc)
    }
}

/// Absorbs `len` bytes at `p` into the GHASH state `y`; a final partial block
/// is zero-padded (as GCM pads the associated data).
///
/// # Safety
///
/// Backend CPU features; `p` valid for reads of `len` bytes.
#[inline(always)]
unsafe fn ghash_bytes<B: Backend>(k: &KeyData, y: B::X, p: *const u8, len: usize) -> B::X {
    let (mut y, mut p, mut rem) = (y, p, len);
    // SAFETY: the first loop takes `CHUNK` bytes at `p` only while that many
    // remain; then each group is as many of the remaining blocks as fit in
    // eight, so its last block starts before the end.
    unsafe {
        if rem > 16 && rem <= 32 {
            // The media header: two blocks, written out for the compiler.
            return ghash_group::<B>(k, y, p, rem, 2);
        }
        while rem >= B::CHUNK {
            y = B::chunk_ghash(k, y, B::chunk_hold(p));
            p = p.add(B::CHUNK);
            rem -= B::CHUNK;
        }
        while rem > 0 {
            let t = rem.div_ceil(16).min(8);
            y = ghash_group::<B>(k, y, p, rem, t);
            let taken = rem.min(16 * t);
            p = p.add(taken);
            rem -= taken;
        }
    }
    y
}

// ---------------------------------------------------------------------------
// Counter mode
// ---------------------------------------------------------------------------

/// Counter mode over `len` bytes with the generator `ctr` (already past the
/// tag's block). `src == dst` is allowed. Only the failed in-place open uses
/// it, so the tail takes no trouble to be fast.
///
/// # Safety
///
/// Backend CPU features; `src` valid for reads and `dst` for writes of `len`
/// bytes; the two ranges are identical or disjoint.
#[inline(always)]
unsafe fn ctr_xor<B: Backend>(
    k: &KeyData,
    ctr: &mut B::Ctr,
    src: *const u8,
    dst: *mut u8,
    len: usize,
) {
    let (mut src, mut dst, mut rem) = (src, dst, len);
    // SAFETY: each step reads and then writes exactly the bytes it consumes: a
    // chunk while one remains, 64 bytes while they remain, and then one block
    // at a time, the last with only the bytes that remain (`1..=15`).
    unsafe {
        while rem >= B::CHUNK {
            B::chunk_crypt(k, ctr, src, dst);
            src = src.add(B::CHUNK);
            dst = dst.add(B::CHUNK);
            rem -= B::CHUNK;
        }
        while rem >= 64 {
            let ctrs = B::x_ctrs::<4>(ctr);
            let out = B::x_aes_xor::<4>(k, &ctrs, &load_four::<B>(src), 4, &mut ());
            store_four::<B>(dst, &out);
            src = src.add(64);
            dst = dst.add(64);
            rem -= 64;
        }
        while rem > 0 {
            let ctrs = B::x_ctrs::<1>(ctr);
            let n = rem.min(16);
            let data = if n == 16 {
                B::x_load(src)
            } else {
                load_partial::<B>(src, n)
            };
            let [out] = B::x_aes_xor::<1>(k, &ctrs, &[data], 1, &mut ());
            if n == 16 {
                B::x_store(dst, out);
            } else {
                store_partial::<B>(dst, out, n);
            }
            src = src.add(n);
            dst = dst.add(n);
            rem -= n;
        }
    }
}

/// The same key, behind a pointer the compiler knows nothing about.
///
/// It knows that what a shared reference points to does not change, not even in
/// an `asm!` block. Of this one it does not know that it is one, so that each
/// [`Backend::x_pin`] keeps the loads of the key on their side of it.
#[expect(
    clippy::pointers_in_nomem_asm_block,
    reason = "nothing is loaded through it there"
)]
#[inline(always)]
pub(super) fn fresh(k: &KeyData) -> &KeyData {
    if cfg!(miri) {
        return k; // Miri has no `asm!`, not even an empty one.
    }
    let mut p: *const KeyData = k;
    // SAFETY: there is no instruction in it: `p` goes in and comes out in the
    // same register.
    unsafe {
        core::arch::asm!("/* {0} */", inout(reg) p, options(nomem, nostack, preserves_flags));
        &*p
    }
}

/// The same nonce, for the same reason: the compiler finds that a vector is made
/// of it a second time, and otherwise keeps the first, on the stack.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn fresh_nonce(nonce: Nonce) -> Nonce {
    if cfg!(miri) {
        return nonce;
    }
    let (mut low, mut high) = (nonce.0, u64::from(nonce.1));
    // SAFETY: as in `fresh`.
    unsafe {
        core::arch::asm!(
            "/* {0} {1} */",
            inout(reg) low,
            inout(reg) high,
            options(nomem, nostack, preserves_flags)
        );
    }
    (low, high as u32)
}

/// The same for a counter. In a loop that needs all registers it lives in
/// memory, in 16 bytes: the compiler would do that too, but with the 32-byte
/// register that it has made of it.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[expect(
    clippy::pointers_in_nomem_asm_block,
    reason = "nothing is loaded through it there"
)]
#[inline(always)]
pub(super) fn in_memory<T>(x: &mut T) -> &mut T {
    if cfg!(miri) {
        return x;
    }
    let mut p: *mut T = x;
    // SAFETY: as in `fresh`.
    unsafe {
        core::arch::asm!("/* {0} */", inout(reg) p, options(nomem, nostack, preserves_flags));
        &mut *p
    }
}

/// Loads four blocks.
///
/// # Safety
///
/// Backend CPU features; `p` valid for reads of 64 bytes.
#[inline(always)]
unsafe fn load_four<B: Backend>(p: *const u8) -> [B::X; 4] {
    // SAFETY: block `i` is at `16 * i`, `i < 4`.
    unsafe {
        [
            B::x_load(p),
            B::x_load(p.add(16)),
            B::x_load(p.add(32)),
            B::x_load(p.add(48)),
        ]
    }
}

/// Stores four blocks.
///
/// # Safety
///
/// Backend CPU features; `p` valid for writes of 64 bytes.
#[inline(always)]
unsafe fn store_four<B: Backend>(p: *mut u8, blocks: &[B::X; 4]) {
    // SAFETY: block `i` is at `16 * i`, `i < 4`.
    unsafe {
        for (i, block) in blocks.iter().enumerate() {
            B::x_store(p.add(16 * i), *block);
        }
    }
}

// ---------------------------------------------------------------------------
// Seal and open
// ---------------------------------------------------------------------------

/// GHASH of a group of `N` blocks a step at a time, of which the first is a
/// block of the message. With `END` the group ends with one more block, and is
/// the last of the message.
struct GroupHash<'a, B: Backend, const N: usize, const END: bool> {
    k: &'a KeyData,
    /// The state before the group.
    y: B::X,
    /// The last block, if `END`, in GHASH-domain form.
    end: B::X,
    acc: [B::X; 3],
    /// After the last step, the state after the group; if `END`, its bytes.
    sum: B::X,
}

impl<'a, B: Backend, const N: usize, const END: bool> GroupHash<'a, B, N, END> {
    /// # Safety
    ///
    /// Backend CPU features.
    #[inline(always)]
    unsafe fn new(k: &'a KeyData, y: B::X, end: B::X) -> Self {
        // SAFETY: the caller's contract.
        let zero = unsafe { B::x_zero() };
        let acc = [zero; 3];
        Self {
            k,
            y,
            end,
            acc,
            sum: zero,
        }
    }

    /// The steps there are: a product for each block, and the reduction.
    const STEPS: usize = N + END as usize + 1;

    /// Step `i`, the steps in their order; past the last there is nothing to do.
    ///
    /// # Safety
    ///
    /// Backend CPU features; `STEPS <= 9`. `text` starts with the `N` blocks.
    #[inline(always)]
    unsafe fn step(&mut self, text: &[B::X], i: usize) {
        let blocks = Self::STEPS - 1;
        // SAFETY: the powers are `blocks` down to 1.
        unsafe {
            if i < blocks {
                let x = if i < N {
                    B::x_to_ghash(text[i])
                } else {
                    self.end
                };
                let x = if i == 0 { B::x_xor(x, self.y) } else { x };
                B::x_mul_acc(&mut self.acc, x, self.k, blocks - i);
            } else if i == blocks {
                let sum = B::x_reduce(&self.acc);
                self.sum = B::x_pin(if END { B::x_from_ghash(sum) } else { sum });
            }
        }
    }

    /// All steps, of a group of at most four blocks and the last one.
    ///
    /// Written out: if the compiler leaves a loop here, as it does at `opt-level`
    /// 2 with full LTO, then `text` is an array on the stack, and next to it in
    /// the caller's array the block that masks the tag.
    ///
    /// # Safety
    ///
    /// As `step`.
    #[inline(always)]
    unsafe fn all(&mut self, text: &[B::X]) {
        const { assert!(Self::STEPS <= 6) };
        macro_rules! steps {
            ($($i:literal)*) => {$( self.step(text, $i); )*};
        }
        // SAFETY: the caller's contract; the steps in their order, and past the
        // last there is nothing to do.
        unsafe {
            steps!(0 1 2 3 4 5);
        }
    }
}

/// A [`GroupHash`] between the AES rounds, if `OPEN`: the input can be hashed
/// there, the output only after them.
struct OfInput<'h, 'a, B: Backend, const N: usize, const END: bool, const OPEN: bool> {
    hash: &'h mut GroupHash<'a, B, N, END>,
    text: &'h [B::X],
}

// SAFETY: the instructions are the backend's.
unsafe impl<B: Backend, const N: usize, const END: bool, const OPEN: bool> Between
    for OfInput<'_, '_, B, N, END, OPEN>
{
    #[inline(always)]
    unsafe fn after(&mut self, r: usize) {
        if OPEN {
            // SAFETY: the caller's contract; the steps in their order.
            unsafe { self.hash.step(self.text, r - 1) };
        }
    }
}

/// Four blocks of counter mode and their GHASH (of the output when sealing, of
/// the input when opening).
///
/// # Safety
///
/// Backend CPU features; `src` valid for reads and `dst` for writes of 64
/// bytes; the two ranges are identical or disjoint.
#[inline(always)]
unsafe fn four_blocks<B: Backend, const OPEN: bool>(
    k: &KeyData,
    ctr: &mut B::Ctr,
    y: B::X,
    src: *const u8,
    dst: *mut u8,
) -> B::X {
    // SAFETY: 64 bytes are read, then 64 written. The powers are 4 down to 1.
    unsafe {
        let ctrs = B::x_ctrs::<4>(ctr);
        let data = load_four::<B>(src);
        let mut hash = GroupHash::<B, 4, false>::new(k, y, y);
        let mut of_input = OfInput::<_, 4, false, OPEN> {
            hash: &mut hash,
            text: &data,
        };
        let out = B::x_aes_xor::<4>(k, &ctrs, &data, 4, &mut of_input);
        store_four::<B>(dst, &out);
        if !OPEN {
            hash.all(&out);
        }
        hash.sum
    }
}

/// The end of a message: its last `N <= 4` blocks, `rem` bytes, of which the
/// last block may be partial. The tag's counter block is encrypted in the same
/// AES batch and the length block is hashed in the same GHASH group. Returns
/// the tag.
///
/// One instance per block count: the blocks then live in registers, not in
/// arrays on the stack that are indexed at run time.
///
/// # Safety
///
/// Backend CPU features; `N <= 4` and `N == rem.div_ceil(16)`; `src` valid for
/// reads and `dst` for writes of `rem` bytes, identical or disjoint.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn last_blocks<B: Backend, const N: usize, const OPEN: bool>(
    k: &KeyData,
    ctr: &mut B::Ctr,
    j0: B::X,
    y: B::X,
    lengths: B::X,
    src: *const u8,
    dst: *mut u8,
    rem: usize,
) -> B::X {
    debug_assert!(N <= 4 && N == rem.div_ceil(16));
    // Bytes in the last block, 1..=16 (not used if there is none).
    let last = rem.wrapping_sub(16 * N).wrapping_add(16);
    // SAFETY: block `i < N - 1` is whole and lies at `16 * i`; block `N - 1` is
    // the `last` bytes from there to `rem`. Every load happens before the
    // first store. The mask is 16 bytes at offset `16 - last` (`0..=15`) of
    // the 32-byte `MASK`. The powers `N + 1 - i` are in `1..=5`.
    unsafe {
        let zero = B::x_zero();
        let ctrs = B::x_ctrs::<4>(ctr);
        // Slot 0 is the tag's.
        let mut blocks = [j0; 5];
        let mut data = [zero; 5];
        for i in 0..N {
            blocks[i + 1] = ctrs[i];
            data[i + 1] = if i + 1 < N || last == 16 {
                B::x_load(src.add(16 * i))
            } else {
                load_partial::<B>(src.add(16 * i), last)
            };
        }
        let mut hash = GroupHash::<B, N, true>::new(k, y, lengths);
        let mut of_input = OfInput::<_, N, true, OPEN> {
            hash: &mut hash,
            text: &data[1..],
        };
        let mut out = B::x_aes_xor::<5>(k, &blocks, &data, N + 1, &mut of_input);
        for i in 0..N {
            if i + 1 < N || last == 16 {
                B::x_store(dst.add(16 * i), out[i + 1]);
            } else {
                store_partial::<B>(dst.add(16 * i), out[i + 1], last);
            }
        }
        if !OPEN {
            let mac = out[0];
            if N > 0 {
                // GHASH pads the ciphertext with zeroes; the register holds
                // keystream after its first `last` bytes. (An input block was
                // padded when it was loaded.)
                out[N] = B::x_and(out[N], B::x_load(MASK.as_ptr().add(16 - last)));
            }
            hash.all(&out[1..]);
            return B::x_xor(hash.sum, mac);
        }
        B::x_xor(hash.sum, out[0])
    }
}

/// What is left after the chunks: at most 127 bytes. Returns the tag.
///
/// # Safety
///
/// Backend CPU features; `rem < 128`; `src` valid for reads and `dst` for
/// writes of `rem` bytes, identical or disjoint.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn tail<B: Backend, const OPEN: bool>(
    k: &KeyData,
    ctr: &mut B::Ctr,
    j0: B::X,
    y: B::X,
    lengths: B::X,
    src: *const u8,
    dst: *mut u8,
    rem: usize,
) -> B::X {
    debug_assert!(rem < HALF);
    let (mut y, mut src, mut dst, mut rem) = (y, src, dst, rem);
    // SAFETY: the four-block step takes 64 bytes if more than 64 remain, which
    // leaves at most 63 for `last_blocks`; otherwise it gets at most 64. Its
    // block count is `rem.div_ceil(16)` in every arm.
    unsafe {
        if rem > 64 {
            y = four_blocks::<B, OPEN>(k, ctr, y, src, dst);
            src = src.add(64);
            dst = dst.add(64);
            rem -= 64;
        }
        match rem.div_ceil(16) {
            0 => last_blocks::<B, 0, OPEN>(k, ctr, j0, y, lengths, src, dst, rem),
            1 => last_blocks::<B, 1, OPEN>(k, ctr, j0, y, lengths, src, dst, rem),
            2 => last_blocks::<B, 2, OPEN>(k, ctr, j0, y, lengths, src, dst, rem),
            3 => last_blocks::<B, 3, OPEN>(k, ctr, j0, y, lengths, src, dst, rem),
            _ => last_blocks::<B, 4, OPEN>(k, ctr, j0, y, lengths, src, dst, rem),
        }
    }
}

/// Encrypts `len` bytes from `src` to `dst` and returns the tag over `aad`
/// and the ciphertext. One pass; `src == dst` is allowed.
///
/// # Safety
///
/// Backend CPU features; `src` valid for reads and `dst` for writes of `len`
/// bytes; the two ranges are identical or disjoint; `len` and `aad.len()` within
/// GCM's limits ([`crate::MAX_PLAINTEXT_LEN`], [`crate::MAX_AAD_LEN`]).
#[inline(always)]
pub(super) unsafe fn seal<B: Backend>(
    k: &KeyData,
    nonce: Nonce,
    aad: &[u8],
    src: *const u8,
    dst: *mut u8,
    len: usize,
) -> [u8; 16] {
    let mut tag = [0u8; 16];
    let (mut src, mut dst, mut rem) = (src, dst, len);
    // SAFETY: features and buffer validity are the caller's contract. The
    // chunk loop consumes `CHUNK` bytes while that many remain, the half step
    // 128 if they remain, and `tail` gets the rest (< 128). What `held` stands
    // for is output already written, which nothing writes again.
    unsafe {
        let k = fresh(k);
        let mut ctr = B::ctr_init(nonce);
        let [j0] = B::x_ctrs::<1>(&mut ctr);
        let mut y = ghash_bytes::<B>(k, B::x_zero(), aad.as_ptr(), aad.len());

        if rem >= B::CHUNK {
            // The loop has a counter of its own, which may live in memory, so
            // that the end of a short message has it in a register.
            let mut c = ctr;
            // The hash runs one chunk behind the cipher: inside the loop the
            // GHASH of the previous chunk's ciphertext and the AES rounds of
            // the current chunk do not depend on each other.
            let mut held = B::chunk_crypt(k, &mut c, src, dst);
            src = src.add(B::CHUNK);
            dst = dst.add(B::CHUNK);
            rem -= B::CHUNK;
            while rem >= B::CHUNK {
                (y, held) = B::chunk_crypt_ghash::<false>(k, &mut c, y, held, src, dst);
                src = src.add(B::CHUNK);
                dst = dst.add(B::CHUNK);
                rem -= B::CHUNK;
            }
            y = B::chunk_ghash(k, y, held);
            ctr = c;
        }
        if B::CHUNK > HALF && rem >= HALF {
            y = B::half_seal(k, &mut ctr, y, src, dst);
            src = src.add(HALF);
            dst = dst.add(HALF);
            rem -= HALF;
        }

        let (aad_bits, bits) = bit_lengths(aad.len(), len);
        let lengths = B::x_from_limbs(aad_bits, bits);
        let t = tail::<B, false>(k, &mut ctr, j0, y, lengths, src, dst, rem);
        B::x_store(tag.as_mut_ptr(), t);
    }
    tag
}

/// Decrypts `len` bytes from `src` to `dst` and verifies `tag` over `aad` and
/// the ciphertext, in one pass. `src == dst` is allowed.
///
/// One pass means the plaintext is written before the tag is known. If the
/// tag then does not match, the output is taken back before this returns
/// `false`: an in-place call gets its ciphertext back bit for bit (the
/// keystream is applied a second time), a separate `dst` is zeroed. The
/// caller never sees unauthenticated plaintext. That path is cold.
///
/// # Safety
///
/// Backend CPU features; `src` valid for reads and `dst` for writes of `len`
/// bytes; the two ranges are identical or disjoint; `len` and `aad.len()` within
/// GCM's limits ([`crate::MAX_PLAINTEXT_LEN`], [`crate::MAX_AAD_LEN`]).
#[inline(always)]
pub(super) unsafe fn open<B: Backend>(
    k: &KeyData,
    nonce: Nonce,
    aad: &[u8],
    src: *const u8,
    dst: *mut u8,
    len: usize,
    tag: &[u8; 16],
) -> bool {
    let mut expected = [0u8; 16];
    let (mut s, mut d, mut rem) = (src, dst, len);
    // SAFETY: features and buffer validity are the caller's contract. The
    // steps consume the input exactly as in `seal`, and each step reads all of
    // its input, for the hash and for the cipher, before it stores any output,
    // so an in-place call hashes and decrypts only original ciphertext.
    unsafe {
        let k = fresh(k);
        let mut ctr = B::ctr_init(nonce);
        let [j0] = B::x_ctrs::<1>(&mut ctr);
        let mut y = ghash_bytes::<B>(k, B::x_zero(), aad.as_ptr(), aad.len());

        // The hash is over the ciphertext, which is the input: GHASH and the
        // AES rounds of the same chunk do not depend on each other.
        if rem >= B::CHUNK {
            // As in `seal`.
            let mut c = ctr;
            while rem >= B::CHUNK {
                (y, _) = B::chunk_crypt_ghash::<true>(k, &mut c, y, B::chunk_hold(s), s, d);
                s = s.add(B::CHUNK);
                d = d.add(B::CHUNK);
                rem -= B::CHUNK;
            }
            ctr = c;
        }
        if B::CHUNK > HALF && rem >= HALF {
            y = B::half_open(k, &mut ctr, y, s, d);
            s = s.add(HALF);
            d = d.add(HALF);
            rem -= HALF;
        }

        let (aad_bits, bits) = bit_lengths(aad.len(), len);
        let lengths = B::x_from_limbs(aad_bits, bits);
        let t = tail::<B, true>(k, &mut ctr, j0, y, lengths, s, d, rem);
        B::x_store(expected.as_mut_ptr(), t);
        conclude_open::<B>(k, nonce, src, dst, len, &expected, tag)
    }
}

/// The end of an open: whether the message's `tag` is the `expected` one. If
/// not, the output is taken back as [`open`] describes.
///
/// # Safety
///
/// Backend CPU features; `src` valid for reads and `dst` for writes of `len`
/// bytes, identical or disjoint; `dst` holds the output for that input.
#[inline(always)]
pub(super) unsafe fn conclude_open<B: Backend>(
    k: &KeyData,
    nonce: Nonce,
    src: *const u8,
    dst: *mut u8,
    len: usize,
    expected: &[u8; 16],
    tag: &[u8; 16],
) -> bool {
    if tags_equal(expected, tag) {
        return true;
    }
    // SAFETY: `dst` is writable for `len` bytes (caller's contract). In place,
    // `ctr_xor` reads and writes those same bytes; the counter restarts at
    // the first data block, so the same keystream is applied again and the
    // plaintext just written turns back into the ciphertext.
    unsafe {
        if core::ptr::eq(src, dst.cast_const()) {
            // What the pass over the message has loaded and what this needs may
            // be the same: round keys, and the vector with the nonce. For the
            // sake of this branch, which is all but never taken, they would go
            // to the stack in every call. The nonce is no secret, and it takes
            // the AVX-512 kernel to need that; on AArch64 it would cost three
            // instructions a chunk.
            let k = fresh(k);
            #[cfg(target_arch = "x86_64")]
            let nonce = fresh_nonce(nonce);
            let mut ctr = B::ctr_init(nonce);
            let _ = B::x_ctrs::<1>(&mut ctr);
            ctr_xor::<B>(k, &mut ctr, dst, dst, len);
        } else {
            core::ptr::write_bytes(dst, 0, len);
        }
    }
    false
}

/// Constant-time comparison of two tags: the differences of all 16 bytes are
/// folded into one word, and only "is that word zero" is turned into a `bool`
/// (through `secret_bytes::Mask`, which hides the value from the optimiser).
#[inline(always)]
fn tags_equal(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let diff = u128::from_le_bytes(*a) ^ u128::from_le_bytes(*b);
    let folded = (diff as u64) | ((diff >> 64) as u64);
    // Whether the message is authentic is the answer of `open`.
    secret_bytes::Mask::is_zero(folded).declassify()
}

/// Test support: draws the tag's counter block, `singles` blocks one at a time
/// and `eights` groups of eight from the generator, and returns the keystream
/// blocks that every route through the kernel makes from there: a chunk, the
/// 128-byte step where there is one, a group of four, four single blocks, and
/// then a stitched chunk. Block `j` must be
/// `AES_K(nonce || be32(2 + singles + 8 * eights + j))`, modulo 2^32.
///
/// # Safety
///
/// The CPU must support backend `B` (see [`Backend`]).
#[cfg(test)]
#[inline(always)]
pub(super) unsafe fn keystream<B: Backend>(
    k: &KeyData,
    nonce: Nonce,
    singles: usize,
    eights: u64,
) -> Vec<[u8; 16]> {
    let half = if B::CHUNK > HALF { HALF } else { 0 };
    let zeroes = [0u8; 256];
    let mut out = vec![[0u8; 16]; (2 * B::CHUNK + half) / 16 + 8];
    // SAFETY: features are the caller's contract. The steps write `CHUNK`,
    // `half`, 64, 4 x 16 and `CHUNK` bytes one after the other, which is the
    // length of `out`, and read as many (at most 256 at a time) from `zeroes`.
    unsafe {
        let mut ctr = B::ctr_init(nonce);
        let _ = B::x_ctrs::<1>(&mut ctr);
        for _ in 0..singles {
            let _ = B::x_ctrs::<1>(&mut ctr);
        }
        for _ in 0..eights {
            let _ = B::x_ctrs::<8>(&mut ctr);
        }
        let zero = B::x_zero();
        let mut d = out.as_mut_ptr().cast::<u8>();
        let held = B::chunk_crypt(k, &mut ctr, zeroes.as_ptr(), d);
        d = d.add(B::CHUNK);
        if half > 0 {
            let _ = B::half_seal(k, &mut ctr, zero, zeroes.as_ptr(), d);
            d = d.add(half);
        }
        ctr_xor::<B>(k, &mut ctr, zeroes.as_ptr(), d, 64);
        d = d.add(64);
        for _ in 0..4 {
            ctr_xor::<B>(k, &mut ctr, zeroes.as_ptr(), d, 16);
            d = d.add(16);
        }
        let _ = B::chunk_crypt_ghash::<false>(k, &mut ctr, zero, held, zeroes.as_ptr(), d);
    }
    out
}

/// Test support: `AES_K` of each block.
///
/// # Safety
///
/// The CPU must support backend `B` (see [`Backend`]).
#[cfg(test)]
#[inline(always)]
pub(super) unsafe fn encrypt_blocks<B: Backend>(k: &KeyData, blocks: &mut [[u8; 16]]) {
    for block in blocks {
        // SAFETY: features are the caller's contract; one 16-byte block is
        // read and written.
        unsafe {
            let [x] =
                B::x_aes_xor::<1>(k, &[B::x_load(block.as_ptr())], &[B::x_zero()], 1, &mut ());
            B::x_store(block.as_mut_ptr(), x);
        }
    }
}
