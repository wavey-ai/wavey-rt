//! AES-256-GCM primitives for x86_64.
//!
//! Four kernels share this code:
//!
//! | kernel                 | needs                                | chunk                  | GHASH multiply |
//! |------------------------|--------------------------------------|------------------------|----------------|
//! | `vaes-vpclmulqdq-avx2` | AVX2, VAES, VPCLMULQDQ and the below | 256 B, 8 x 256-bit AES | 256-bit        |
//! | `vaes-avx2`            | AVX2, VAES and the below             | 256 B, 8 x 256-bit AES | 128-bit        |
//! | `aesni-avx`            | AVX and the below                    | 128 B, 8 x 128-bit AES | 128-bit        |
//! | `aesni`                | AES-NI, PCLMULQDQ, SSSE3, SSE4.1     | 128 B, 8 x 128-bit AES | 128-bit        |
//!
//! `vaes-vpclmulqdq-avx2` is the kernel for AMD Zen 3 and later and for Intel
//! from Ice Lake and Alder Lake on. No processor is known to have VAES without
//! VPCLMULQDQ; `vaes-avx2` is for an emulator or hypervisor that offers only
//! the first (QEMU's user mode does), and lets the VAES code be tested there.
//! `aesni` and `aesni-avx` are the same Rust code compiled twice; VEX's
//! three-operand forms save the register copies of the SSE encoding. Both
//! `vaes` kernels use the 128-bit code for the last 127 bytes.
//!
//! # Why the chunk looks the way it does
//!
//! On Zen 3 an AES round instruction has a latency of 4 cycles and two start
//! per cycle at either vector width, so eight states must be in flight to keep
//! the units busy; a carry-less multiplication starts every other cycle, also
//! at either width. Hence:
//!
//! * eight vectors per chunk, which with 256-bit vectors is 16 blocks;
//! * Karatsuba: three multiplications per vector instead of four, for two
//!   cheap instructions (the sums of the key powers' halves are in the table);
//! * AES rounds and GHASH steps alternate in program order, so that both are
//!   always within the window from which the processor issues;
//! * the ciphertext to hash comes from memory and not from registers: eight
//!   states, a round key, three sums, two temporaries and the byte-order mask
//!   already take 15 of the 16 registers.
//!
//! The compiler does not reach that ideal. Per 256 bytes sealed / opened, the
//! `vaes-vpclmulqdq-avx2` loop makes 22 / 18 stores (retired, counted on Zen
//! 3), 8 of them the output and 3 for the two opaque values (`fresh`, the turn
//! count); the others put an AES state, a product or an operand on the stack
//! and fetch it back. `aesni-avx` makes 38 / 42, of which 16 are output. What
//! must not be put there is a copy of the key: neither a round key nor a power
//! of the hash key was found in the dead stack after a call of any of the four
//! kernels (nor of `neon-aes`). That is a property of the compiled code, not of this source; look
//! again when the compiler changes.
//!
//! GHASH-domain register layout: the block with all 16 bytes reversed, i.e.
//! `phi(a)` as a plain little-endian 128-bit integer (low limb in the low
//! quadword). Carry-less products have the same layout.

use super::gcm::{self, fresh, Backend, KeyData, Nonce, POLY, POWERS};
use core::arch::x86_64::*;

/// `PSHUFB` mask that reverses the 16 bytes of a block.
///
/// # Safety
///
/// SSE2 (always present on x86_64).
#[inline(always)]
unsafe fn bswap128() -> __m128i {
    // SAFETY: register-only, SSE2.
    unsafe { _mm_set_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15) }
}

/// Where `KeyData::hx` keeps the entry of table index `i`: the middle two of
/// every four entries change places. A 256-bit vector of `h` holds entries
/// `2j` and `2j + 1`, one per 128-bit lane, and a multiplication can take
/// either quadword of a lane, so in this order one 256-bit load of `hx` serves
/// two such vectors: `[4m, 4m + 2 | 4m + 1, 4m + 3]`.
#[inline(always)]
const fn hx_index(i: usize) -> usize {
    (i & !3) | ((i & 1) << 1) | ((i >> 1) & 1)
}

// The kernels load whole vectors from the two tables: both must start at a
// 32-byte boundary so that no load crosses a cache line.
const _: () = {
    assert!(POWERS == 16);
    assert!(core::mem::align_of::<KeyData>() == 32);
    assert!(core::mem::offset_of!(KeyData, h) % 32 == 0);
    assert!(core::mem::offset_of!(KeyData, hx) % 32 == 0);
};

/// The vector instructions of a stitched chunk, at one width.
///
/// # Safety
///
/// As [`Backend`]: the CPU must have the instructions, and the methods are
/// inlined into callers that enable them.
unsafe trait Simd {
    type V: Copy;
    /// Blocks per vector: 1 or 2.
    const LANES: usize;
    const BYTES: usize = 16 * Self::LANES;

    unsafe fn zero() -> Self::V;
    /// Loads `BYTES` bytes from `p` (any alignment).
    unsafe fn load(p: *const u8) -> Self::V;
    /// Stores `BYTES` bytes to `p` (any alignment).
    unsafe fn store(p: *mut u8, v: Self::V);
    /// `x` in every lane.
    unsafe fn splat(x: __m128i) -> Self::V;
    /// `x` in the lowest lane, zero in the others.
    unsafe fn first(x: __m128i) -> Self::V;
    /// XOR of all lanes.
    unsafe fn fold(v: Self::V) -> __m128i;
    unsafe fn xor(a: Self::V, b: Self::V) -> Self::V;
    /// `PSHUFB` in each lane.
    unsafe fn shuffle(v: Self::V, mask: Self::V) -> Self::V;
    /// Exchanges the two quadwords of each lane.
    unsafe fn swap(v: Self::V) -> Self::V;
    /// Shifts each lane left / right by 8 bytes.
    unsafe fn left8(v: Self::V) -> Self::V;
    unsafe fn right8(v: Self::V) -> Self::V;
    unsafe fn aesenc(s: Self::V, rk: Self::V) -> Self::V;
    unsafe fn aesenclast(s: Self::V, rk: Self::V) -> Self::V;
    /// Carry-less product of one quadword of each lane: bit 0 of `IMM` picks
    /// `a`'s, bit 4 `b`'s.
    unsafe fn clmul<const IMM: i32>(a: Self::V, b: Self::V) -> Self::V;
    /// The product of `t`'s low quadword(s) with entry `hx` of the table of
    /// limb sums (`hx_index` of the first block) and, with two lanes, the entry
    /// that belongs to the block after it. `hx < POWERS`, and with two lanes
    /// `hx % 4 < 2`.
    unsafe fn mul_sums(t: Self::V, k: &KeyData, hx: usize) -> Self::V;
    /// Counter offsets `j * LANES + lane` in the low doubleword of each lane.
    unsafe fn offsets(j: usize) -> Self::V;
    /// Lane-wise 32-bit addition.
    unsafe fn add32(a: Self::V, b: Self::V) -> Self::V;
}

/// 128-bit vectors: SSE2, SSSE3, AES-NI, PCLMULQDQ.
struct Xmm;

// SAFETY: exactly the instruction sets named above; the kernels that use this
// type enable them after run-time detection. Memory accesses are the 16 bytes
// `load` and `store` document.
unsafe impl Simd for Xmm {
    type V = __m128i;
    const LANES: usize = 1;

    #[inline(always)]
    unsafe fn zero() -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_setzero_si128() }
    }
    #[inline(always)]
    unsafe fn load(p: *const u8) -> __m128i {
        // SAFETY: the caller guarantees 16 readable bytes; unaligned load.
        unsafe { _mm_loadu_si128(p.cast()) }
    }
    #[inline(always)]
    unsafe fn store(p: *mut u8, v: __m128i) {
        // SAFETY: the caller guarantees 16 writable bytes; unaligned store.
        unsafe { _mm_storeu_si128(p.cast(), v) }
    }
    #[inline(always)]
    unsafe fn splat(x: __m128i) -> __m128i {
        x
    }
    #[inline(always)]
    unsafe fn first(x: __m128i) -> __m128i {
        x
    }
    #[inline(always)]
    unsafe fn fold(v: __m128i) -> __m128i {
        v
    }
    #[inline(always)]
    unsafe fn xor(a: __m128i, b: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_xor_si128(a, b) }
    }
    #[inline(always)]
    unsafe fn shuffle(v: __m128i, mask: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_shuffle_epi8(v, mask) }
    }
    #[inline(always)]
    unsafe fn swap(v: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_shuffle_epi32::<0x4E>(v) }
    }
    #[inline(always)]
    unsafe fn left8(v: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_slli_si128::<8>(v) }
    }
    #[inline(always)]
    unsafe fn right8(v: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_srli_si128::<8>(v) }
    }
    #[inline(always)]
    unsafe fn aesenc(s: __m128i, rk: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_aesenc_si128(s, rk) }
    }
    #[inline(always)]
    unsafe fn aesenclast(s: __m128i, rk: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_aesenclast_si128(s, rk) }
    }
    #[inline(always)]
    unsafe fn clmul<const IMM: i32>(a: __m128i, b: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_clmulepi64_si128::<IMM>(a, b) }
    }
    #[inline(always)]
    unsafe fn mul_sums(t: __m128i, k: &KeyData, hx: usize) -> __m128i {
        debug_assert!(hx < POWERS);
        // SAFETY: reads the 8 bytes of element `hx < POWERS`.
        unsafe { _mm_clmulepi64_si128::<0x00>(t, _mm_loadl_epi64(k.hx.as_ptr().add(hx).cast())) }
    }
    #[inline(always)]
    unsafe fn offsets(j: usize) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_cvtsi32_si128(j as i32) }
    }
    #[inline(always)]
    unsafe fn add32(a: __m128i, b: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_add_epi32(a, b) }
    }
}

/// 256-bit vectors: AVX2, VAES and (for `clmul` only) VPCLMULQDQ.
struct Ymm;

// SAFETY: exactly the instruction sets named above; the kernels that use this
// type enable them after run-time detection, and `clmul` is only reached from
// the kernel that enables VPCLMULQDQ. Memory accesses are the 32 bytes `load`
// and `store` document.
unsafe impl Simd for Ymm {
    type V = __m256i;
    const LANES: usize = 2;

    #[inline(always)]
    unsafe fn zero() -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_setzero_si256() }
    }
    #[inline(always)]
    unsafe fn load(p: *const u8) -> __m256i {
        // SAFETY: the caller guarantees 32 readable bytes; unaligned load.
        unsafe { _mm256_loadu_si256(p.cast()) }
    }
    #[inline(always)]
    unsafe fn store(p: *mut u8, v: __m256i) {
        // SAFETY: the caller guarantees 32 writable bytes; unaligned store.
        unsafe { _mm256_storeu_si256(p.cast(), v) }
    }
    #[inline(always)]
    unsafe fn splat(x: __m128i) -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_broadcastsi128_si256(x) }
    }
    #[inline(always)]
    unsafe fn first(x: __m128i) -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_zextsi128_si256(x) }
    }
    #[inline(always)]
    unsafe fn fold(v: __m256i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_xor_si128(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v)) }
    }
    #[inline(always)]
    unsafe fn xor(a: __m256i, b: __m256i) -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_xor_si256(a, b) }
    }
    #[inline(always)]
    unsafe fn shuffle(v: __m256i, mask: __m256i) -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_shuffle_epi8(v, mask) }
    }
    #[inline(always)]
    unsafe fn swap(v: __m256i) -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_shuffle_epi32::<0x4E>(v) }
    }
    #[inline(always)]
    unsafe fn left8(v: __m256i) -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_slli_si256::<8>(v) }
    }
    #[inline(always)]
    unsafe fn right8(v: __m256i) -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_srli_si256::<8>(v) }
    }
    #[inline(always)]
    unsafe fn aesenc(s: __m256i, rk: __m256i) -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_aesenc_epi128(s, rk) }
    }
    #[inline(always)]
    unsafe fn aesenclast(s: __m256i, rk: __m256i) -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_aesenclast_epi128(s, rk) }
    }
    #[inline(always)]
    unsafe fn clmul<const IMM: i32>(a: __m256i, b: __m256i) -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_clmulepi64_epi128::<IMM>(a, b) }
    }
    #[inline(always)]
    unsafe fn mul_sums(t: __m256i, k: &KeyData, hx: usize) -> __m256i {
        // Entries `hx` and `hx + 2`: the same quadword of both lanes of the
        // vector that starts at the multiple of four at or below `hx`.
        debug_assert!(hx < POWERS && hx % 4 < 2);
        // SAFETY: reads elements `m .. m + 4` with `m = 4 * (hx / 4)`, inside
        // the 16-element table because `hx < POWERS`; the rest is
        // register-only.
        unsafe {
            let sums = _mm256_loadu_si256(k.hx.as_ptr().add(hx & !3).cast());
            if hx & 1 == 0 {
                Self::clmul::<0x00>(t, sums)
            } else {
                Self::clmul::<0x10>(t, sums)
            }
        }
    }
    #[inline(always)]
    unsafe fn offsets(j: usize) -> __m256i {
        let first = 2 * j as i32;
        // SAFETY: register-only.
        unsafe { _mm256_set_epi32(0, 0, 0, first + 1, 0, 0, 0, first) }
    }
    #[inline(always)]
    unsafe fn add32(a: __m256i, b: __m256i) -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_add_epi32(a, b) }
    }
}

/// Round key `r` in every lane.
///
/// # Safety
///
/// `S`'s CPU features.
#[inline(always)]
unsafe fn round_key<S: Simd>(k: &KeyData, r: usize) -> S::V {
    // SAFETY: reads the 16 bytes of round key `r` (index checked by the slice
    // access).
    unsafe { S::splat(_mm_loadu_si128(k.rk[r].as_ptr().cast())) }
}

/// The order of the loads before and after this is the order in the program.
/// It is no instruction, and no cost by itself.
#[inline(always)]
fn step() {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// The partial sums of a GHASH group in Karatsuba form: products of the low
/// limbs, of the limbs' sums, and of the high limbs.
#[derive(Clone, Copy)]
struct Sums<V> {
    lo: V,
    mid: V,
    hi: V,
}

/// Adds the products of vector `j` of a group that ends with `H^1` and is
/// `count` vectors long: `x * [H^p, H^(p-1)..]` for the powers that belong to
/// that vector. `x` is in GHASH-domain form.
///
/// # Safety
///
/// `S`'s CPU features; `j < count <= 16 / S::LANES`.
#[inline(always)]
unsafe fn mul_vector<S: Simd>(sums: &mut Sums<S::V>, x: S::V, k: &KeyData, count: usize, j: usize) {
    // The table index of the vector's first block.
    debug_assert!(j < count && S::LANES * count <= POWERS);
    let i = POWERS - S::LANES * (count - j);
    // SAFETY: by the caller's contract `i + LANES <= POWERS`: the load reads
    // `16 * LANES` bytes inside `h`, through a pointer to the whole array. The
    // rest is register-only.
    unsafe {
        let h = S::load(k.h.as_ptr().add(i).cast());
        let t = S::xor(S::swap(x), x);
        sums.lo = S::xor(sums.lo, S::clmul::<0x00>(x, h));
        sums.hi = S::xor(sums.hi, S::clmul::<0x11>(x, h));
        sums.mid = S::xor(sums.mid, S::mul_sums(t, k, hx_index(i)));
    }
}

/// Montgomery reduction of the sums, each lane by itself, to a GHASH-domain
/// block per lane.
///
/// # Safety
///
/// `S`'s CPU features.
#[inline(always)]
unsafe fn reduce<S: Simd>(sums: &Sums<S::V>) -> S::V {
    // SAFETY: register-only.
    unsafe {
        // Karatsuba: the two cross products are `mid ^ lo ^ hi`.
        let mid = S::xor(sums.mid, S::xor(sums.lo, sums.hi));
        // T = hi * 2^128 ^ mid * 2^64 ^ lo.
        let lo = S::xor(sums.lo, S::left8(mid));
        let hi = S::xor(sums.hi, S::right8(mid));
        // Montgomery reduction: add `t0 * P` to cancel limb 0, then the
        // same for the new limb 1 (`P = 2^128 + POLY * 2^64 + 1`); what is
        // left is limbs 3 and 2. As two folds by POLY:
        //   v = t0 * POLY;  x = [t1 ^ v.lo, t0 ^ v.hi]
        //   w = x.low * POLY;  result = hi ^ swap(x) ^ w
        let poly = S::splat(_mm_set_epi64x(0, POLY as i64));
        let v = S::clmul::<0x00>(lo, poly);
        let x = S::xor(S::swap(lo), v);
        let w = S::clmul::<0x00>(x, poly);
        S::xor(S::xor(hi, S::swap(x)), w)
    }
}

/// GHASH of `count` vectors at `p` (the group's powers end with `H^1`).
///
/// # Safety
///
/// `S`'s CPU features; `p` valid for reads of `count * S::BYTES` bytes;
/// `1 <= count <= 8`.
#[inline(always)]
unsafe fn ghash_vectors<S: Simd>(k: &KeyData, y: __m128i, p: *const u8, count: usize) -> __m128i {
    // SAFETY: vector `j < count` is read at `j * BYTES`; `mul_vector`'s bounds
    // hold because `count * LANES <= 16`.
    unsafe {
        let k = fresh(k);
        let rev = S::splat(bswap128());
        let z = S::zero();
        let mut sums = Sums {
            lo: z,
            mid: z,
            hi: z,
        };
        // Eight vectors of one block come in two halves, the second hidden from
        // the compiler, for the reason given in `stitched`. (With two blocks
        // per vector the powers need no register of their own.)
        let split = if S::LANES == 1 && count == 8 { 4 } else { count };
        for j in 0..split {
            let mut x = S::shuffle(S::load(p.add(j * S::BYTES)), rev);
            if j == 0 {
                x = S::xor(x, S::first(y));
            }
            mul_vector::<S>(&mut sums, x, k, count, j);
        }
        if split < count {
            for pair in 2..core::hint::black_box(4usize) {
                for j in [2 * pair, 2 * pair + 1] {
                    let x = S::shuffle(S::load(p.add(j * S::BYTES)), rev);
                    mul_vector::<S>(&mut sums, x, k, count, j);
                }
            }
        }
        S::fold(reduce::<S>(&sums))
    }
}

/// Counter mode over `count` vectors, `dst = src ^ keystream`.
///
/// # Safety
///
/// `S`'s CPU features; `src` valid for reads and `dst` for writes of
/// `count * S::BYTES` bytes, identical or disjoint; `count <= 8`.
#[inline(always)]
unsafe fn crypt_vectors<S: Simd>(
    k: &KeyData,
    c: &mut __m128i,
    src: *const u8,
    dst: *mut u8,
    count: usize,
) {
    // SAFETY: vector `j < count` is read and written at `j * BYTES`; every
    // vector is read before the first is written.
    unsafe {
        let k = fresh(k);
        let mut s = counters::<S>(k, c, count);
        for r in 1..14 {
            let rk = round_key::<S>(k, r);
            for v in s.iter_mut().take(count) {
                *v = S::aesenc(*v, rk);
            }
        }
        last_round::<S>(k, &mut s, src, dst, count);
    }
}

/// The next `count * LANES` counter blocks with round key 0 added.
///
/// # Safety
///
/// `S`'s CPU features; `count <= 8`.
#[inline(always)]
unsafe fn counters<S: Simd>(k: &KeyData, c: &mut __m128i, count: usize) -> [S::V; 8] {
    // SAFETY: register-only apart from the round key. PADDD adds to the low
    // doubleword of each lane only (the others get zero), so the counter wraps
    // modulo 2^32 as GCM's inc32 does and never carries into the nonce.
    unsafe {
        let base = S::splat(*c);
        let rev = S::splat(bswap128());
        let k0 = round_key::<S>(k, 0);
        let mut s = [S::zero(); 8];
        for (j, v) in s.iter_mut().enumerate().take(count) {
            *v = S::xor(S::shuffle(S::add32(base, S::offsets(j)), rev), k0);
        }
        *c = _mm_add_epi32(*c, _mm_cvtsi32_si128((count * S::LANES) as i32));
        s
    }
}

/// The last AES round and the XOR with the data. AESENCLAST ends with
/// AddRoundKey, so handing it `key14 ^ data` yields `data ^ AES(block)`.
///
/// # Safety
///
/// As `crypt_vectors`.
#[inline(always)]
unsafe fn last_round<S: Simd>(
    k: &KeyData,
    s: &mut [S::V; 8],
    src: *const u8,
    dst: *mut u8,
    count: usize,
) {
    // SAFETY: as `crypt_vectors`: all loads, then all stores.
    unsafe {
        let k14 = round_key::<S>(k, 14);
        for (j, v) in s.iter_mut().enumerate().take(count) {
            *v = S::aesenclast(*v, S::xor(k14, S::load(src.add(j * S::BYTES))));
        }
        for (j, v) in s.iter().enumerate().take(count) {
            S::store(dst.add(j * S::BYTES), *v);
        }
    }
}

/// Eight vectors of counter mode from `src` to `dst` and, between the AES
/// rounds, GHASH of the eight vectors at `held`.
///
/// # Safety
///
/// `S`'s CPU features; `held` and `src` valid for reads and `dst` for writes
/// of `8 * S::BYTES` bytes; `dst` identical to or disjoint from each of the
/// other two.
#[inline(always)]
unsafe fn stitched<S: Simd>(
    k: &KeyData,
    c: &mut __m128i,
    y: __m128i,
    held: *const u8,
    src: *const u8,
    dst: *mut u8,
) -> __m128i {
    // SAFETY: `held` and `src` are read at `j * BYTES` for `j < 8`, all of it
    // before `last_round` writes `dst` at the same offsets. `mul_vector`'s
    // bounds hold because `8 * LANES <= 16`.
    unsafe {
        let k = fresh(k);
        let mut s = counters::<S>(k, c, 8);
        let rev = S::splat(bswap128());
        let z = S::zero();
        let mut sums = Sums {
            lo: z,
            mid: z,
            hi: z,
        };
        macro_rules! round {
            ($r:expr) => {
                step();
                let rk = round_key::<S>(k, $r);
                for v in s.iter_mut() {
                    *v = S::aesenc(*v, rk);
                }
            };
        }
        macro_rules! hash {
            ($j:expr, $first:expr) => {
                step();
                let x = S::shuffle(S::load(held.add($j * S::BYTES)), rev);
                mul_vector::<S>(&mut sums, S::xor(x, $first), k, 8, $j);
            };
        }
        round!(1);
        hash!(0, S::first(y));
        round!(2);
        hash!(1, z);
        // Rounds 3 to 8 and vectors 2 to 7, two of each per turn. The number of
        // turns is hidden from the compiler: in one straight piece of code it
        // adds the products up in a different order, for which it has to keep
        // most of them until the end.
        for pair in 1..core::hint::black_box(4usize) {
            round!(2 * pair + 1);
            hash!(2 * pair, z);
            round!(2 * pair + 2);
            hash!(2 * pair + 1, z);
        }
        round!(9);
        round!(10);
        let y = reduce::<S>(&sums);
        round!(11);
        round!(12);
        round!(13);
        step();
        last_round::<S>(k, &mut s, src, dst, 8);
        S::fold(y)
    }
}

/// The operations on single blocks, the same for every kernel: AES-NI,
/// PCLMULQDQ, SSSE3 (`PSHUFB`). SSE4.1, which every CPU with AES-NI has, is
/// enabled too so that the compiler may use it to move integers in and out of
/// vector registers.
macro_rules! block_methods {
    () => {
        type X = __m128i;
        /// The next counter block with its 16 bytes reversed: the 32-bit
        /// counter is then the low doubleword, in native byte order.
        type Ctr = __m128i;
        /// Where the chunk is in memory.
        type Held = *const u8;

        #[inline(always)]
        unsafe fn sub_word(w: u32) -> u32 {
            // SAFETY: register-only. AESENCLAST is ShiftRows, SubBytes,
            // AddRoundKey. With the word in all four columns every row of the
            // state is one repeated byte, so ShiftRows changes nothing, and
            // the round key is zero: each column comes out as SubWord(w).
            unsafe {
                let s = _mm_aesenclast_si128(_mm_set1_epi32(w as i32), _mm_setzero_si128());
                _mm_cvtsi128_si32(s) as u32
            }
        }

        #[inline(always)]
        unsafe fn x_store_power(k: &mut KeyData, p: usize, x: __m128i) {
            let i = POWERS - p;
            // SAFETY: writes the 16 bytes of `h[i]` and the 8 bytes of one
            // element of `hx` (indices checked by the slice accesses).
            unsafe {
                _mm_storeu_si128(k.h[i].as_mut_ptr().cast(), x);
                let sum = _mm_xor_si128(x, _mm_shuffle_epi32::<0x4E>(x));
                _mm_storel_epi64((&raw mut k.hx[hx_index(i)]).cast(), sum);
            }
        }

        #[inline(always)]
        unsafe fn x_power(k: &KeyData, p: usize) -> __m128i {
            // SAFETY: reads the 16 bytes of one entry (index checked).
            unsafe { _mm_loadu_si128(k.h[POWERS - p].as_ptr().cast()) }
        }

        #[inline(always)]
        unsafe fn x_zero() -> __m128i {
            // SAFETY: register-only.
            unsafe { _mm_setzero_si128() }
        }

        #[inline(always)]
        unsafe fn x_load(p: *const u8) -> __m128i {
            // SAFETY: the caller guarantees 16 readable bytes; unaligned load.
            unsafe { _mm_loadu_si128(p.cast()) }
        }

        #[inline(always)]
        unsafe fn x_store(p: *mut u8, x: __m128i) {
            // SAFETY: the caller guarantees 16 writable bytes; unaligned store.
            unsafe { _mm_storeu_si128(p.cast(), x) }
        }

        #[inline(always)]
        unsafe fn x_xor(a: __m128i, b: __m128i) -> __m128i {
            // SAFETY: register-only.
            unsafe { _mm_xor_si128(a, b) }
        }

        #[inline(always)]
        unsafe fn x_and(a: __m128i, b: __m128i) -> __m128i {
            // SAFETY: register-only.
            unsafe { _mm_and_si128(a, b) }
        }

        #[inline(always)]
        unsafe fn x_to_ghash(x: __m128i) -> __m128i {
            // SAFETY: register-only.
            unsafe { _mm_shuffle_epi8(x, bswap128()) }
        }

        #[inline(always)]
        unsafe fn x_from_ghash(x: __m128i) -> __m128i {
            // SAFETY: register-only; the byte reversal is its own inverse.
            unsafe { _mm_shuffle_epi8(x, bswap128()) }
        }

        #[inline(always)]
        unsafe fn x_from_limbs(hi: u64, lo: u64) -> __m128i {
            // SAFETY: register-only.
            unsafe { _mm_set_epi64x(hi as i64, lo as i64) }
        }

        #[inline(always)]
        unsafe fn x_limbs(x: __m128i) -> (u64, u64) {
            // SAFETY: register-only; the low limb is the low quadword.
            unsafe {
                (
                    _mm_cvtsi128_si64(_mm_unpackhi_epi64(x, x)) as u64,
                    _mm_cvtsi128_si64(x) as u64,
                )
            }
        }

        #[inline(always)]
        unsafe fn x_mul_acc(acc: &mut [__m128i; 3], x: __m128i, k: &KeyData, p: usize) {
            let mut sums = Sums {
                lo: acc[0],
                mid: acc[1],
                hi: acc[2],
            };
            // SAFETY: one vector of a group of `p`; `mul_vector` checks the
            // table bounds.
            unsafe { mul_vector::<Xmm>(&mut sums, x, k, p, 0) };
            *acc = [sums.lo, sums.mid, sums.hi];
        }

        #[inline(always)]
        unsafe fn x_reduce(acc: &[__m128i; 3]) -> __m128i {
            // SAFETY: register-only.
            unsafe {
                reduce::<Xmm>(&Sums {
                    lo: acc[0],
                    mid: acc[1],
                    hi: acc[2],
                })
            }
        }

        #[inline(always)]
        unsafe fn x_aes_xor<const N: usize>(
            k: &KeyData,
            blocks: &[__m128i; N],
            data: &[__m128i; N],
            count: usize,
        ) -> [__m128i; N] {
            // SAFETY: register-only apart from the round keys. The last round
            // takes `key14 ^ data`, as in `last_round`.
            unsafe {
                let k = fresh(k);
                let mut s = *blocks;
                let k0 = round_key::<Xmm>(k, 0);
                for b in s.iter_mut().take(count) {
                    *b = _mm_xor_si128(*b, k0);
                }
                for r in 1..14 {
                    let rk = round_key::<Xmm>(k, r);
                    for b in s.iter_mut().take(count) {
                        *b = _mm_aesenc_si128(*b, rk);
                    }
                }
                let k14 = round_key::<Xmm>(k, 14);
                for (b, d) in s.iter_mut().zip(data).take(count) {
                    *b = _mm_aesenclast_si128(*b, _mm_xor_si128(k14, *d));
                }
                s
            }
        }

        #[inline(always)]
        unsafe fn ctr_init(nonce: Nonce) -> __m128i {
            // Bytes 12..16 are the counter, 1, big-endian.
            let high = u64::from(nonce.1) | (1 << 56);
            // SAFETY: register-only.
            unsafe { _mm_shuffle_epi8(_mm_set_epi64x(high as i64, nonce.0 as i64), bswap128()) }
        }

        #[inline(always)]
        unsafe fn x_ctrs<const N: usize>(c: &mut __m128i) -> [__m128i; N] {
            // SAFETY: register-only; the additions are those of `counters`.
            unsafe {
                let mut out = [_mm_setzero_si128(); N];
                for (i, block) in out.iter_mut().enumerate() {
                    let n = _mm_add_epi32(*c, _mm_cvtsi32_si128(i as i32));
                    *block = _mm_shuffle_epi8(n, bswap128());
                }
                *c = _mm_add_epi32(*c, _mm_cvtsi32_si128(N as i32));
                out
            }
        }

        #[inline(always)]
        unsafe fn chunk_hold(p: *const u8) -> *const u8 {
            p
        }
    };
}

/// 128-byte chunks of 128-bit vectors.
pub(super) struct Sse;

// SAFETY: every method uses only SSE2, SSSE3, SSE4.1, AES-NI and PCLMULQDQ
// instructions; the entry points below enable exactly those (plus AVX for the
// VEX-encoded build) and are only called after run-time detection. Memory
// accesses are the bytes each method documents.
unsafe impl Backend for Sse {
    const CHUNK: usize = 128;
    block_methods!();

    #[inline(always)]
    unsafe fn chunk_crypt(k: &KeyData, c: &mut __m128i, src: *const u8, dst: *mut u8) -> *const u8 {
        // SAFETY: forwarded contract, 8 x 16 bytes.
        unsafe { crypt_vectors::<Xmm>(k, c, src, dst, 8) };
        dst
    }

    #[inline(always)]
    unsafe fn chunk_ghash(k: &KeyData, y: __m128i, held: *const u8) -> __m128i {
        // SAFETY: `held` points to 128 readable bytes (`chunk_hold`).
        unsafe { ghash_vectors::<Xmm>(k, y, held, 8) }
    }

    #[inline(always)]
    unsafe fn chunk_crypt_ghash(
        k: &KeyData,
        c: &mut __m128i,
        y: __m128i,
        held: *const u8,
        src: *const u8,
        dst: *mut u8,
    ) -> (__m128i, *const u8) {
        // SAFETY: forwarded contract, 8 x 16 bytes each.
        (unsafe { stitched::<Xmm>(k, c, y, held, src, dst) }, dst)
    }
}

/// 256-byte chunks with VAES on 256-bit vectors, and GHASH on 256-bit vectors
/// (`VPCLMUL`) or, after the AES rounds and not between them, on 128-bit ones.
pub(super) struct Vaes256<const VPCLMUL: bool>;

// SAFETY: beyond `Sse`'s instructions the methods use AVX, AVX2 and VAES and,
// only if `VPCLMUL`, VPCLMULQDQ. The entry point of each instantiation enables
// exactly its set and is only called after run-time detection. Memory accesses
// are the bytes each method documents.
unsafe impl<const VPCLMUL: bool> Backend for Vaes256<VPCLMUL> {
    const CHUNK: usize = 256;
    const POWERS_USED: usize = if VPCLMUL { 16 } else { 8 };
    block_methods!();

    #[inline(always)]
    unsafe fn chunk_crypt(k: &KeyData, c: &mut __m128i, src: *const u8, dst: *mut u8) -> *const u8 {
        // SAFETY: forwarded contract, 8 x 32 bytes.
        unsafe { crypt_vectors::<Ymm>(k, c, src, dst, 8) };
        dst
    }

    #[inline(always)]
    unsafe fn chunk_ghash(k: &KeyData, y: __m128i, held: *const u8) -> __m128i {
        // SAFETY: `held` points to 256 readable bytes (`chunk_hold`): one
        // group of 16 blocks, or two of 8.
        unsafe {
            if VPCLMUL {
                ghash_vectors::<Ymm>(k, y, held, 8)
            } else {
                let y = ghash_vectors::<Xmm>(k, y, held, 8);
                ghash_vectors::<Xmm>(k, y, held.add(128), 8)
            }
        }
    }

    #[inline(always)]
    unsafe fn chunk_crypt_ghash(
        k: &KeyData,
        c: &mut __m128i,
        y: __m128i,
        held: *const u8,
        src: *const u8,
        dst: *mut u8,
    ) -> (__m128i, *const u8) {
        // SAFETY: forwarded contract, 8 x 32 bytes each; `held` is read before
        // `dst`, which it may be, is written.
        unsafe {
            if VPCLMUL {
                (stitched::<Ymm>(k, c, y, held, src, dst), dst)
            } else {
                let y = Self::chunk_ghash(k, y, held);
                (y, Self::chunk_crypt(k, c, src, dst))
            }
        }
    }

    #[inline(always)]
    unsafe fn half_seal(
        k: &KeyData,
        c: &mut __m128i,
        y: __m128i,
        src: *const u8,
        dst: *mut u8,
    ) -> __m128i {
        // SAFETY: forwarded contract: 4 x 32 (or 8 x 16) bytes each. The hash
        // reads what was just written.
        unsafe {
            crypt_vectors::<Ymm>(k, c, src, dst, 4);
            if VPCLMUL {
                ghash_vectors::<Ymm>(k, y, dst, 4)
            } else {
                ghash_vectors::<Xmm>(k, y, dst, 8)
            }
        }
    }

    #[inline(always)]
    unsafe fn half_open(
        k: &KeyData,
        c: &mut __m128i,
        y: __m128i,
        src: *const u8,
        dst: *mut u8,
    ) -> __m128i {
        // SAFETY: as `half_seal`; the hash reads the input before the cipher
        // may overwrite it.
        unsafe {
            let y = if VPCLMUL {
                ghash_vectors::<Ymm>(k, y, src, 4)
            } else {
                ghash_vectors::<Xmm>(k, y, src, 8)
            };
            crypt_vectors::<Ymm>(k, c, src, dst, 4);
            y
        }
    }
}

kernel!(aesni, Sse, "sse2,ssse3,sse4.1,aes,pclmulqdq");
kernel!(aesni_avx, Sse, "sse2,ssse3,sse4.1,aes,pclmulqdq,avx");
kernel!(
    vaes_avx2,
    Vaes256<false>,
    "sse2,ssse3,sse4.1,aes,pclmulqdq,avx,avx2,vaes"
);
kernel!(
    vaes_vpclmul_avx2,
    Vaes256<true>,
    "sse2,ssse3,sse4.1,aes,pclmulqdq,avx,avx2,vaes,vpclmulqdq"
);
