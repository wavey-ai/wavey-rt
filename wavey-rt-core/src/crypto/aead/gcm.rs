//! AES-256-GCM (NIST SP 800-38D, 96-bit nonce, 128-bit tag) written once,
//! generically over a [`Backend`] of SIMD primitives. `aarch64.rs` and
//! `x86.rs` supply the backends and the `#[target_feature]` entry points that
//! this code is inlined into.
//!
//! # Shape
//!
//! * **Counter mode** runs eight blocks wide: eight AES states are in flight
//!   per 128-byte chunk (eight 128-bit vectors, or four 256-bit vectors with
//!   VAES), so the AES units stay busy instead of waiting on one block's 14
//!   rounds.
//! * **GHASH** multiplies by precomputed powers `H^8 .. H^1` and reduces once
//!   per group of up to eight blocks (aggregated, or deferred, reduction): the
//!   eight products are independent, and the serial dependency from one group
//!   to the next is one multiplication and one reduction long.
//! * **Sealing is stitched**: each chunk is encrypted and hashed in one pass
//!   while it is in registers. The hash of a chunk needs that chunk's
//!   ciphertext, so the loop hashes the previous chunk's ciphertext (still in
//!   registers) next to the AES rounds of the current chunk: the two are
//!   independent and run side by side.
//! * **Opening is one pass too.** GHASH is over the ciphertext, which is the
//!   input, so the hash and the AES rounds of the same chunk are independent
//!   and need no lag. The plaintext is therefore written before the tag is
//!   known; if the tag then fails, the output is taken back before the call
//!   returns: an in-place open re-applies the keystream, which restores the
//!   ciphertext bit for bit (what RustCrypto, which verifies before it
//!   decrypts, leaves there), and an open into a separate buffer zeroes that
//!   buffer. (Verifying first and decrypting second was measured: both halves
//!   eight wide, it is a third slower at 1316 bytes on an Apple M4, 215 ns
//!   against 162 ns.)
//! * **Short inputs and tails**: what is left after the last full chunk (and
//!   that is the whole payload below 128 bytes) is at most 127 bytes. It takes
//!   at most two AES batches, and the counter block that masks the tag rides
//!   in the last of them, so it never costs an AES latency of its own. The
//!   last partial block is copied through a 16-byte stack buffer: nothing is
//!   read or written outside the caller's slices. The length block is folded
//!   into the last GHASH group.
//!
//! # Constant time
//!
//! Every data-dependent step is an AES round instruction, a carry-less
//! multiplication, or an XOR / shuffle / shift on a vector register. Branches
//! and table indices depend only on lengths, which are public; the one branch
//! on secret-derived data is "does the tag match", whose outcome is the
//! function's result. The tag comparison itself is constant-time.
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

use super::Zeroize;

/// AES-256: 14 rounds, 15 round keys.
const ROUND_KEYS: usize = 15;

/// Blocks per wide chunk, and the number of powers of `H` kept.
pub(super) const CHUNK_BLOCKS: usize = 8;
const CHUNK: usize = CHUNK_BLOCKS * 16;

/// GCM's limit on the plaintext (SP 800-38D §5.2.1.1): `2^39 - 256` bits,
/// which is `2^32 - 2` blocks. With a 96-bit nonce the counter block of the
/// tag is 1 and the data uses 2, 3, ..., so the last block of a maximal
/// plaintext has counter `2^32 - 1`: up to this limit the 32-bit counter never
/// wraps, and the callers in `mod.rs` refuse anything longer (as `aes-gcm`
/// does). A datagram payload is at most 65507 bytes, 4095 blocks.
///
/// The counter generators nevertheless wrap modulo 2^32 without carrying into
/// the nonce, as GCM's `inc32` does (tested), so there is no input for which
/// they could repeat a block under a different nonce.
pub(super) const P_MAX: u64 = (1 << 36) - 32;

/// GCM's limit on the associated data: `2^64 - 1` bits. `aes-gcm` enforces
/// `2^36` bytes; this code enforces the same so that the two agree everywhere.
pub(super) const A_MAX: u64 = 1 << 36;

/// The low limb of the reflected polynomial, as the Montgomery reduction uses it.
pub(super) const POLY: u64 = 0xC200_0000_0000_0000;

/// Sliding mask: 16 bytes loaded at offset `16 - n` have their first `n` bytes set.
static MASK: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// One direction's key: the AES-256 encryption schedule and the GHASH key
/// powers. Plain data, no pointers; wiped by its owner when dropped.
#[repr(C, align(16))]
pub(super) struct KeyData {
    /// Round keys 0..=14 in FIPS 197 byte order.
    pub(super) rk: [[u8; 16]; ROUND_KEYS],
    /// `h[i] = phi(H^(8 - i)) * y`, highest power first, so that the blocks of
    /// a group and their powers sit in the same order in memory. Limb order
    /// within an entry is the backend's choice (`Backend::store_power`).
    pub(super) h: [[u64; 2]; CHUNK_BLOCKS],
    /// The same entries with the two limbs exchanged (NEON only: `PMULL`
    /// multiplies like-numbered lanes, and this saves a shuffle per block).
    #[cfg(target_arch = "aarch64")]
    pub(super) hsw: [[u64; 2]; CHUNK_BLOCKS],
}

impl KeyData {
    const fn zeroed() -> Self {
        Self {
            rk: [[0; 16]; ROUND_KEYS],
            h: [[0; 2]; CHUNK_BLOCKS],
            #[cfg(target_arch = "aarch64")]
            hsw: [[0; 2]; CHUNK_BLOCKS],
        }
    }
}

/// SIMD primitives for one instruction set.
///
/// `X` is one 16-byte block. `V` is a wide vector of `16 * 8 / VECS` bytes
/// (one or two blocks); a 128-byte chunk is `VECS` of them, held in the first
/// `VECS` slots of a `[V; 8]`.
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
/// bytes each method states.
pub(super) unsafe trait Backend {
    type X: Copy;
    type V: Copy;
    /// Counter-block generator state.
    type Ctr;
    /// Wide vectors per 128-byte chunk: 8 (one block each) or 4 (two blocks each).
    const VECS: usize;
    /// Bytes per wide vector.
    const VBYTES: usize = CHUNK / Self::VECS;

    // --- key setup (scalar) -------------------------------------------------

    /// FIPS 197 `SubWord`: the AES S-box on each byte of `w`.
    unsafe fn sub_word(w: u32) -> u32;
    /// 64 x 64 -> 128-bit carry-less multiplication.
    unsafe fn clmul64(a: u64, b: u64) -> u128;
    /// Writes table entry `i` from the limbs of `phi(H^(8 - i)) * y`.
    fn store_power(k: &mut KeyData, i: usize, hi: u64, lo: u64);

    // --- one block ----------------------------------------------------------

    unsafe fn x_zero() -> Self::X;
    /// Loads 16 bytes from `p` (any alignment).
    unsafe fn x_load(p: *const u8) -> Self::X;
    /// Stores 16 bytes to `p` (any alignment).
    unsafe fn x_store(p: *mut u8, x: Self::X);
    unsafe fn x_xor(a: Self::X, b: Self::X) -> Self::X;
    unsafe fn x_and(a: Self::X, b: Self::X) -> Self::X;
    /// A block as loaded -> its GHASH-domain form.
    unsafe fn x_to_ghash(x: Self::X) -> Self::X;
    /// GHASH-domain form -> the block's bytes.
    unsafe fn x_from_ghash(x: Self::X) -> Self::X;
    /// The GCM length block `[len(A)]_64 || [len(C)]_64` (in bits), GHASH domain.
    unsafe fn x_lengths(aad_bits: u64, data_bits: u64) -> Self::X;
    /// `acc += x * table[i]` as an unreduced 256-bit product; `acc` is
    /// `[low, middle, high]` partial sums.
    unsafe fn x_mul_acc(acc: &mut [Self::X; 3], x: Self::X, k: &KeyData, i: usize);
    /// Montgomery reduction of an accumulator to a GHASH-domain block.
    unsafe fn x_reduce(acc: &[Self::X; 3]) -> Self::X;
    /// `data[i] ^ AES_K(blocks[i])` for `N` blocks side by side.
    unsafe fn x_aes_xor<const N: usize>(
        k: &KeyData,
        blocks: &[Self::X; N],
        data: &[Self::X; N],
    ) -> [Self::X; N];

    // --- counter blocks -----------------------------------------------------

    /// Generator positioned at `nonce || 1` (the block that masks the tag).
    unsafe fn ctr_init(nonce: &[u8; 12]) -> Self::Ctr;
    /// The next `N` counter blocks.
    unsafe fn x_ctrs<const N: usize>(c: &mut Self::Ctr) -> [Self::X; N];
    /// The next eight counter blocks as `VECS` wide vectors.
    unsafe fn v_ctrs(c: &mut Self::Ctr) -> [Self::V; 8];

    // --- one chunk (eight blocks) -------------------------------------------

    unsafe fn v_zero() -> Self::V;
    /// Loads `VBYTES` bytes from `p` (any alignment).
    unsafe fn v_load(p: *const u8) -> Self::V;
    /// Stores `VBYTES` bytes to `p` (any alignment).
    unsafe fn v_store(p: *mut u8, v: Self::V);
    /// `data[j] ^ AES_K(blocks[j])` for the `VECS` vectors of a chunk.
    unsafe fn v_aes_xor(k: &KeyData, blocks: &[Self::V; 8], data: &[Self::V; 8]) -> [Self::V; 8];
    /// GHASH of one chunk: `(y ^ B0) * H^8 ^ B1 * H^7 ^ .. ^ B7 * H`, reduced.
    /// `data` holds the eight blocks as loaded (byte order).
    unsafe fn v_ghash_chunk(k: &KeyData, y: Self::X, data: &[Self::V; 8]) -> Self::X;
}

// ---------------------------------------------------------------------------
// Key setup
// ---------------------------------------------------------------------------

/// `a * b * y^-128 (mod P)` on `(high, low)` limb pairs.
///
/// # Safety
///
/// The CPU must support backend `B` (see [`Backend`]).
#[inline(always)]
unsafe fn mont_mul<B: Backend>(a: (u64, u64), b: (u64, u64)) -> (u64, u64) {
    // SAFETY: the caller guarantees the backend's CPU features; `clmul64`
    // takes plain integers.
    let (ll, hh, m1, m2) = unsafe {
        (
            B::clmul64(a.1, b.1),
            B::clmul64(a.0, b.0),
            B::clmul64(a.0, b.1),
            B::clmul64(a.1, b.0),
        )
    };
    let mid = m1 ^ m2;
    // T = hh * 2^128 ^ mid * 2^64 ^ ll, as limbs t3..t0.
    let t0 = ll as u64;
    let mut t1 = (ll >> 64) as u64 ^ mid as u64;
    let mut t2 = hh as u64 ^ (mid >> 64) as u64;
    let mut t3 = (hh >> 64) as u64;
    // Montgomery: adding t0 * P cancels limb 0 (P = 2^128 + POLY * 2^64 + 1),
    // then the same for the new limb 1. The result is limbs 3 and 2.
    // SAFETY: as above.
    let v = unsafe { B::clmul64(t0, POLY) };
    t1 ^= v as u64;
    t2 ^= (v >> 64) as u64 ^ t0;
    // SAFETY: as above.
    let w = unsafe { B::clmul64(t1, POLY) };
    t2 ^= w as u64;
    t3 ^= (w >> 64) as u64 ^ t1;
    (t3, t2)
}

/// Expands `key` into the round keys and the GHASH key powers.
///
/// # Safety
///
/// The CPU must support backend `B` (see [`Backend`]).
#[inline(always)]
pub(super) unsafe fn key_setup<B: Backend>(key: &[u8; 32]) -> KeyData {
    let mut k = KeyData::zeroed();

    // FIPS 197 §5.2 key expansion for Nk = 8, on little-endian words: the
    // first byte of a word is its low byte, so RotWord is a right rotation
    // and Rcon lands in the low byte.
    let mut w = [0u32; 4 * ROUND_KEYS];
    for (word, bytes) in w.iter_mut().zip(key.chunks_exact(4)) {
        *word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    }
    let mut rcon = 1u32;
    for i in 8..4 * ROUND_KEYS {
        let mut t = w[i - 1];
        if i % 8 == 0 {
            // SAFETY: the caller guarantees the backend's CPU features.
            t = unsafe { B::sub_word(t.rotate_right(8)) } ^ rcon;
            rcon <<= 1;
        } else if i % 8 == 4 {
            // SAFETY: as above.
            t = unsafe { B::sub_word(t) };
        }
        w[i] = w[i - 8] ^ t;
    }
    for (rk, words) in k.rk.iter_mut().zip(w.chunks_exact(4)) {
        for (dst, word) in rk.chunks_exact_mut(4).zip(words) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
    }
    w.zeroize();

    // H = AES_K(0^128).
    let mut hb = [0u8; 16];
    // SAFETY: the caller guarantees the backend's CPU features; `hb` is 16
    // writable bytes.
    unsafe {
        let zero = B::x_zero();
        let [h] = B::x_aes_xor::<1>(&k, &[zero], &[zero]);
        B::x_store(hb.as_mut_ptr(), h);
    }
    let mut hi = u64::from_be_bytes([hb[0], hb[1], hb[2], hb[3], hb[4], hb[5], hb[6], hb[7]]);
    let mut lo = u64::from_be_bytes([hb[8], hb[9], hb[10], hb[11], hb[12], hb[13], hb[14], hb[15]]);
    hb.zeroize();
    // phi(H) * y (mod P): shift left by one; the bit shifted out is reduced
    // with P's low 128 bits, selected by a mask and not by a branch.
    let carry = 0u64.wrapping_sub(hi >> 63);
    hi = (hi << 1) | (lo >> 63);
    lo <<= 1;
    hi ^= carry & POLY;
    lo ^= carry & 1;

    let h1 = (hi, lo);
    let mut power = h1;
    B::store_power(&mut k, CHUNK_BLOCKS - 1, power.0, power.1);
    for i in (0..CHUNK_BLOCKS - 1).rev() {
        // SAFETY: the caller guarantees the backend's CPU features.
        power = unsafe { mont_mul::<B>(power, h1) };
        B::store_power(&mut k, i, power.0, power.1);
    }
    // The limb copies are plain integers on this frame; overwrite them.
    hi.zeroize();
    lo.zeroize();
    let (mut a, mut b) = (h1, power);
    a.0.zeroize();
    a.1.zeroize();
    b.0.zeroize();
    b.1.zeroize();
    k
}

// ---------------------------------------------------------------------------
// GHASH over a byte string
// ---------------------------------------------------------------------------

/// Loads `VECS` wide vectors (128 bytes) from `p`.
///
/// # Safety
///
/// Backend CPU features; `p` valid for reads of 128 bytes.
#[inline(always)]
unsafe fn load_chunk<B: Backend>(p: *const u8) -> [B::V; 8] {
    // SAFETY: the caller guarantees the features and 128 readable bytes;
    // vector `j` covers bytes `j * VBYTES .. (j + 1) * VBYTES`, and
    // `VECS * VBYTES = 128`.
    unsafe {
        let mut d = [B::v_zero(); 8];
        for (j, slot) in d.iter_mut().enumerate().take(B::VECS) {
            *slot = B::v_load(p.add(j * B::VBYTES));
        }
        d
    }
}

/// Stores the `VECS` wide vectors of a chunk (128 bytes) to `p`.
///
/// # Safety
///
/// Backend CPU features; `p` valid for writes of 128 bytes.
#[inline(always)]
unsafe fn store_chunk<B: Backend>(p: *mut u8, v: &[B::V; 8]) {
    // SAFETY: as in `load_chunk`, for writes.
    unsafe {
        for (j, vec) in v.iter().enumerate().take(B::VECS) {
            B::v_store(p.add(j * B::VBYTES), *vec);
        }
    }
}

/// Loads the block at `p` if `avail >= 16`, else the `avail` bytes there
/// followed by zeroes (through a stack buffer: no read past `p + avail`).
///
/// # Safety
///
/// Backend CPU features; `p` valid for reads of `min(avail, 16)` bytes;
/// `avail > 0`.
#[inline(always)]
unsafe fn load_padded<B: Backend>(p: *const u8, avail: usize) -> B::X {
    // SAFETY: a full block is read only when at least 16 bytes are readable;
    // otherwise exactly `avail` (< 16) bytes are copied into a 16-byte buffer.
    unsafe {
        if avail >= 16 {
            B::x_load(p)
        } else {
            let mut buf = [0u8; 16];
            core::ptr::copy_nonoverlapping(p, buf.as_mut_ptr(), avail);
            B::x_load(buf.as_ptr())
        }
    }
}

/// Absorbs `len` bytes at `p` into the GHASH state `y`; a final partial block
/// is zero-padded (as GCM pads both the associated data and the ciphertext).
///
/// # Safety
///
/// Backend CPU features; `p` valid for reads of `len` bytes.
#[inline(always)]
unsafe fn ghash_bytes<B: Backend>(k: &KeyData, y: B::X, p: *const u8, len: usize) -> B::X {
    let (mut y, mut p, mut rem) = (y, p, len);
    // SAFETY: the loop reads 128 bytes at `p` only while `rem >= 128` bytes
    // remain; the tail reads block `i` with exactly the bytes that remain
    // after `16 * i` (`load_padded`), all inside `p .. p + len`. Table index
    // `8 - t + i` is in `0..8` because `1 <= t <= 8` and `i < t`.
    unsafe {
        while rem >= CHUNK {
            y = B::v_ghash_chunk(k, y, &load_chunk::<B>(p));
            p = p.add(CHUNK);
            rem -= CHUNK;
        }
        if rem > 0 {
            // 1..=8 blocks, the last possibly partial: one aggregated group.
            let t = rem.div_ceil(16);
            let mut acc = [B::x_zero(); 3];
            for i in 0..t {
                let mut x = B::x_to_ghash(load_padded::<B>(p.add(16 * i), rem - 16 * i));
                if i == 0 {
                    x = B::x_xor(x, y);
                }
                B::x_mul_acc(&mut acc, x, k, CHUNK_BLOCKS - t + i);
            }
            y = B::x_reduce(&acc);
        }
    }
    y
}

// ---------------------------------------------------------------------------
// Counter mode
// ---------------------------------------------------------------------------

/// One chunk of counter mode: `dst[..128] = src[..128] ^ keystream`. Returns
/// what was written, still in registers. `src == dst` is allowed.
///
/// # Safety
///
/// Backend CPU features; `src` valid for reads and `dst` for writes of 128
/// bytes; the two ranges are identical or disjoint.
#[inline(always)]
unsafe fn crypt_chunk<B: Backend>(
    k: &KeyData,
    ctr: &mut B::Ctr,
    src: *const u8,
    dst: *mut u8,
) -> [B::V; 8] {
    // SAFETY: features and 128 readable / writable bytes are the caller's
    // contract. All of `src` is loaded before any of `dst` is stored, so an
    // in-place call reads only original bytes.
    unsafe {
        let blocks = B::v_ctrs(ctr);
        let data = load_chunk::<B>(src);
        let out = B::v_aes_xor(k, &blocks, &data);
        store_chunk::<B>(dst, &out);
        out
    }
}

/// Counter mode over at most 64 bytes plus, in the same AES batch, the
/// encryption of `extra` (the caller passes the tag's counter block, or any
/// block if it does not need one).
///
/// Returns `(input, output, n, AES_K(extra))`: the `n <= 4` blocks that were
/// read and the blocks that were written, both as full 16-byte registers.
/// A final partial input block is zero-padded; the matching output block
/// holds keystream after the payload's last byte (only the payload's bytes
/// are stored), which a caller that hashes it must mask off.
///
/// # Safety
///
/// Backend CPU features; `rem <= 64`; `src` valid for reads and `dst` for
/// writes of `rem` bytes; the two ranges are identical or disjoint.
#[inline(always)]
unsafe fn crypt_short<B: Backend>(
    k: &KeyData,
    ctr: &mut B::Ctr,
    extra: B::X,
    src: *const u8,
    dst: *mut u8,
    rem: usize,
) -> ([B::X; 4], [B::X; 4], usize, B::X) {
    debug_assert!(rem <= 64);
    let nb = rem / 16;
    let pb = rem % 16;
    let n = nb + usize::from(pb > 0);
    // SAFETY: features are the caller's contract. Full block `i < nb` lies at
    // `16 * i .. 16 * i + 16 <= rem`; the partial block's `pb` bytes are
    // copied through a 16-byte stack buffer in both directions, so no access
    // goes past `src + rem` or `dst + rem`. Every load happens before the
    // first store (in-place safe). `n <= 4`, so the array indices are in
    // range.
    unsafe {
        let zero = B::x_zero();
        let mut data = [zero; 4];
        for (i, slot) in data.iter_mut().enumerate().take(nb) {
            *slot = B::x_load(src.add(16 * i));
        }
        let mut buf = [0u8; 16];
        if pb > 0 {
            core::ptr::copy_nonoverlapping(src.add(16 * nb), buf.as_mut_ptr(), pb);
            data[nb] = B::x_load(buf.as_ptr());
        }
        // Two batch sizes: a payload that ends on (or one block past) a chunk
        // boundary pays for two AES blocks, not five.
        let (out, extra_out) = if n <= 1 {
            let [c0] = B::x_ctrs::<1>(ctr);
            let [o0, e] = B::x_aes_xor::<2>(k, &[c0, extra], &[data[0], zero]);
            ([o0, zero, zero, zero], e)
        } else {
            let c = B::x_ctrs::<4>(ctr);
            let [o0, o1, o2, o3, e] = B::x_aes_xor::<5>(
                k,
                &[c[0], c[1], c[2], c[3], extra],
                &[data[0], data[1], data[2], data[3], zero],
            );
            ([o0, o1, o2, o3], e)
        };
        for (i, block) in out.iter().enumerate().take(nb) {
            B::x_store(dst.add(16 * i), *block);
        }
        if pb > 0 {
            B::x_store(buf.as_mut_ptr(), out[nb]);
            core::ptr::copy_nonoverlapping(buf.as_ptr(), dst.add(16 * nb), pb);
        }
        (data, out, n, extra_out)
    }
}

/// Counter mode over `len` bytes with the generator `ctr` (already past the
/// tag's block). `src == dst` is allowed.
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
    // SAFETY: each step consumes exactly the bytes it is given: 128 while at
    // least 128 remain, then 64 while more than 64 remain, then the rest
    // (<= 64) through `crypt_short`. Pointers advance by what was consumed.
    unsafe {
        while rem >= CHUNK {
            crypt_chunk::<B>(k, ctr, src, dst);
            src = src.add(CHUNK);
            dst = dst.add(CHUNK);
            rem -= CHUNK;
        }
        if rem > 64 {
            let c = B::x_ctrs::<4>(ctr);
            let d = [
                B::x_load(src),
                B::x_load(src.add(16)),
                B::x_load(src.add(32)),
                B::x_load(src.add(48)),
            ];
            let o = B::x_aes_xor::<4>(k, &c, &d);
            for (i, block) in o.iter().enumerate() {
                B::x_store(dst.add(16 * i), *block);
            }
            src = src.add(64);
            dst = dst.add(64);
            rem -= 64;
        }
        if rem > 0 {
            crypt_short::<B>(k, ctr, B::x_zero(), src, dst, rem);
        }
    }
}

// ---------------------------------------------------------------------------
// Seal and open
// ---------------------------------------------------------------------------

/// Encrypts `len` bytes from `src` to `dst` and returns the tag over `aad`
/// and the ciphertext. One pass; `src == dst` is allowed.
///
/// # Safety
///
/// Backend CPU features; `src` valid for reads and `dst` for writes of `len`
/// bytes; the two ranges are identical or disjoint; `len <= P_MAX` and
/// `aad.len() <= A_MAX`.
#[inline(always)]
pub(super) unsafe fn seal<B: Backend>(
    k: &KeyData,
    nonce: &[u8; 12],
    aad: &[u8],
    src: *const u8,
    dst: *mut u8,
    len: usize,
) -> [u8; 16] {
    let mut tag = [0u8; 16];
    let (mut src, mut dst, mut rem) = (src, dst, len);
    // SAFETY: features and buffer validity are the caller's contract. The
    // chunk loop consumes 128 bytes while at least 128 remain; the four-block
    // step consumes 64 while more than 64 remain; `crypt_short` gets the rest
    // (<= 64). The partial block's mask is 16 bytes at offset `16 - pb` of the
    // 32-byte `MASK` with `1 <= pb <= 15`. Table indices: see each comment.
    unsafe {
        let mut ctr = B::ctr_init(nonce);
        let [j0] = B::x_ctrs::<1>(&mut ctr);
        let mut y = ghash_bytes::<B>(k, B::x_zero(), aad.as_ptr(), aad.len());

        if rem >= CHUNK {
            // The hash runs one chunk behind the cipher: inside the loop the
            // GHASH of the previous chunk's ciphertext (in registers) and the
            // AES rounds of the current chunk do not depend on each other.
            let mut prev = crypt_chunk::<B>(k, &mut ctr, src, dst);
            src = src.add(CHUNK);
            dst = dst.add(CHUNK);
            rem -= CHUNK;
            while rem >= CHUNK {
                y = B::v_ghash_chunk(k, y, &prev);
                prev = crypt_chunk::<B>(k, &mut ctr, src, dst);
                src = src.add(CHUNK);
                dst = dst.add(CHUNK);
                rem -= CHUNK;
            }
            y = B::v_ghash_chunk(k, y, &prev);
        }

        if rem > 64 {
            // Five to eight blocks left: four full ones now.
            let c = B::x_ctrs::<4>(&mut ctr);
            let d = [
                B::x_load(src),
                B::x_load(src.add(16)),
                B::x_load(src.add(32)),
                B::x_load(src.add(48)),
            ];
            let o = B::x_aes_xor::<4>(k, &c, &d);
            let mut acc = [B::x_zero(); 3];
            for (i, block) in o.iter().enumerate() {
                B::x_store(dst.add(16 * i), *block);
                let mut x = B::x_to_ghash(*block);
                if i == 0 {
                    x = B::x_xor(x, y);
                }
                // Powers H^4 .. H^1: entries 4..8.
                B::x_mul_acc(&mut acc, x, k, CHUNK_BLOCKS - 4 + i);
            }
            y = B::x_reduce(&acc);
            src = src.add(64);
            dst = dst.add(64);
            rem -= 64;
        }

        // Zero to four blocks left, the tag's counter block in the same AES
        // batch, and the length block in the same GHASH group.
        let pb = rem % 16;
        let (_, mut out, n, ek_j0) = crypt_short::<B>(k, &mut ctr, j0, src, dst, rem);
        if pb > 0 {
            // GHASH pads the ciphertext with zeroes; `out[n - 1]` holds
            // keystream after its first `pb` bytes.
            out[n - 1] = B::x_and(out[n - 1], B::x_load(MASK.as_ptr().add(16 - pb)));
        }
        let s = ghash_final::<B>(k, y, &out, n, aad.len(), len);
        B::x_store(tag.as_mut_ptr(), B::x_xor(B::x_from_ghash(s), ek_j0));
    }
    tag
}

/// The last GHASH group: `n <= 4` blocks (as bytes, already zero-padded) and
/// the length block, reduced once.
///
/// # Safety
///
/// Backend CPU features; `n <= 4`.
#[inline(always)]
unsafe fn ghash_final<B: Backend>(
    k: &KeyData,
    y: B::X,
    blocks: &[B::X; 4],
    n: usize,
    aad_len: usize,
    data_len: usize,
) -> B::X {
    debug_assert!(n <= 4);
    // SAFETY: features are the caller's contract. The group has `n + 1 <= 5`
    // blocks with powers `H^(n+1) .. H^1`, i.e. table entries
    // `8 - (n + 1) + i` for `i <= n`, all in `0..8`.
    unsafe {
        let lengths = B::x_lengths((aad_len as u64) * 8, (data_len as u64) * 8);
        let mut acc = [B::x_zero(); 3];
        if n == 0 {
            B::x_mul_acc(&mut acc, B::x_xor(lengths, y), k, CHUNK_BLOCKS - 1);
        } else {
            for (i, block) in blocks.iter().enumerate().take(n) {
                let mut x = B::x_to_ghash(*block);
                if i == 0 {
                    x = B::x_xor(x, y);
                }
                B::x_mul_acc(&mut acc, x, k, CHUNK_BLOCKS - (n + 1) + i);
            }
            B::x_mul_acc(&mut acc, lengths, k, CHUNK_BLOCKS - 1);
        }
        B::x_reduce(&acc)
    }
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
/// bytes; the two ranges are identical or disjoint; `len <= P_MAX` and
/// `aad.len() <= A_MAX`.
#[inline(always)]
pub(super) unsafe fn open<B: Backend>(
    k: &KeyData,
    nonce: &[u8; 12],
    aad: &[u8],
    src: *const u8,
    dst: *mut u8,
    len: usize,
    tag: &[u8; 16],
) -> bool {
    let mut expected = [0u8; 16];
    let (mut s, mut d, mut rem) = (src, dst, len);
    // SAFETY: features and buffer validity are the caller's contract. The
    // steps consume the input exactly as in `seal` (128 bytes while at least
    // 128 remain, 64 while more than 64 remain, then the rest), and each step
    // loads all of its input before it stores any output, so an in-place call
    // hashes and decrypts only original ciphertext.
    unsafe {
        let mut ctr = B::ctr_init(nonce);
        let [j0] = B::x_ctrs::<1>(&mut ctr);
        let mut y = ghash_bytes::<B>(k, B::x_zero(), aad.as_ptr(), aad.len());

        // The hash is over the ciphertext, which is the input: GHASH and the
        // AES rounds of the same chunk do not depend on each other.
        while rem >= CHUNK {
            let blocks = B::v_ctrs(&mut ctr);
            let data = load_chunk::<B>(s);
            y = B::v_ghash_chunk(k, y, &data);
            let out = B::v_aes_xor(k, &blocks, &data);
            store_chunk::<B>(d, &out);
            s = s.add(CHUNK);
            d = d.add(CHUNK);
            rem -= CHUNK;
        }

        if rem > 64 {
            // Five to eight blocks left: four full ones now.
            let c = B::x_ctrs::<4>(&mut ctr);
            let data = [
                B::x_load(s),
                B::x_load(s.add(16)),
                B::x_load(s.add(32)),
                B::x_load(s.add(48)),
            ];
            let out = B::x_aes_xor::<4>(k, &c, &data);
            let mut acc = [B::x_zero(); 3];
            for (i, block) in data.iter().enumerate() {
                let mut x = B::x_to_ghash(*block);
                if i == 0 {
                    x = B::x_xor(x, y);
                }
                // Powers H^4 .. H^1: entries 4..8.
                B::x_mul_acc(&mut acc, x, k, CHUNK_BLOCKS - 4 + i);
            }
            for (i, block) in out.iter().enumerate() {
                B::x_store(d.add(16 * i), *block);
            }
            y = B::x_reduce(&acc);
            s = s.add(64);
            d = d.add(64);
            rem -= 64;
        }

        // `data` comes back zero-padded, which is how GHASH wants the last
        // ciphertext block.
        let (data, _, n, ek_j0) = crypt_short::<B>(k, &mut ctr, j0, s, d, rem);
        let sum = ghash_final::<B>(k, y, &data, n, aad.len(), len);
        B::x_store(expected.as_mut_ptr(), B::x_xor(B::x_from_ghash(sum), ek_j0));
    }

    if tags_equal(&expected, tag) {
        return true;
    }
    // SAFETY: `dst` is writable for `len` bytes (caller's contract). In place,
    // `ctr_xor` reads and writes those same bytes; the counter restarts at
    // the first data block, so the same keystream is applied again and the
    // plaintext just written turns back into the ciphertext.
    unsafe {
        if core::ptr::eq(src, dst.cast_const()) {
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
/// (through `subtle`, which hides the value from the optimiser).
#[inline(always)]
fn tags_equal(a: &[u8; 16], b: &[u8; 16]) -> bool {
    use subtle::ConstantTimeEq;
    let diff = u128::from_le_bytes(*a) ^ u128::from_le_bytes(*b);
    let folded = (diff as u64) | ((diff >> 64) as u64);
    folded.ct_eq(&0).into()
}

/// Test support: draws the tag's counter block, `singles` blocks one at a
/// time and `chunks` eight-block steps from the generator, and returns the 16
/// blocks that follow: eight as one chunk, four as a group, four one at a
/// time. Block `j` must be `nonce || be32(2 + singles + 8 * chunks + j)`,
/// modulo 2^32.
///
/// # Safety
///
/// The CPU must support backend `B` (see [`Backend`]).
#[cfg(test)]
#[inline(always)]
pub(super) unsafe fn counter_blocks<B: Backend>(
    nonce: &[u8; 12],
    singles: usize,
    chunks: u64,
) -> [[u8; 16]; 16] {
    let mut out = [[0u8; 16]; 16];
    let mut wide = [0u8; CHUNK];
    // SAFETY: features are the caller's contract; the stores write 128 bytes
    // to `wide` and 16 bytes to one element of `out` each.
    unsafe {
        let mut ctr = B::ctr_init(nonce);
        let _ = B::x_ctrs::<1>(&mut ctr);
        for _ in 0..singles {
            let _ = B::x_ctrs::<1>(&mut ctr);
        }
        for _ in 0..chunks {
            let _ = B::v_ctrs(&mut ctr);
        }
        store_chunk::<B>(wide.as_mut_ptr(), &B::v_ctrs(&mut ctr));
        for (block, bytes) in out.iter_mut().zip(wide.chunks_exact(16)) {
            block.copy_from_slice(bytes);
        }
        let four = B::x_ctrs::<4>(&mut ctr);
        for (block, x) in out[8..12].iter_mut().zip(four) {
            B::x_store(block.as_mut_ptr(), x);
        }
        for block in out[12..].iter_mut() {
            let [x] = B::x_ctrs::<1>(&mut ctr);
            B::x_store(block.as_mut_ptr(), x);
        }
    }
    out
}
