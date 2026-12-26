//! AES-256-GCM primitives for x86-64 and, the two kernels with 128-bit vectors,
//! for 32-bit x86.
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
//! The two loops of a kernel store nothing but the output, in eight vectors, and
//! the counter block. `Simd::pin` is what holds the compiler to that ("What may
//! go to the stack" in `gcm.rs`): between any two steps of a loop the states and
//! the sums are pinned to registers.
//!
//! GHASH-domain register layout: the block with all 16 bytes reversed, i.e.
//! `phi(a)` as a plain little-endian 128-bit integer (low limb in the low
//! quadword). Carry-less products have the same layout.

use super::gcm::{self, in_memory, Backend, Between, KeyData, POLY, POWERS};
use super::{has, kernel};
use crate::kernel::Nonce;
#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

/// `PSHUFB` mask that reverses the 16 bytes of a block.
///
/// # Safety
///
/// SSE2 (always present where this is compiled).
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
    assert!(core::mem::offset_of!(KeyData, rk) % 16 == 0);
    assert!(core::mem::offset_of!(KeyData, poly) % 16 == 0);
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
    /// The same from a `p` that is a multiple of `BYTES`: the SSE encoding can
    /// then make the load a part of the instruction that uses it.
    unsafe fn load_aligned(p: *const u8) -> Self::V;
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
    /// See [`Backend::x_pin`].
    unsafe fn pin(v: Self::V) -> Self::V;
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
    unsafe fn load_aligned(p: *const u8) -> __m128i {
        // SAFETY: the caller guarantees 16 readable, aligned bytes.
        unsafe { _mm_load_si128(p.cast()) }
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
    #[inline(always)]
    unsafe fn pin(v: __m128i) -> __m128i {
        // SAFETY: the kernels that use this type enable the feature.
        unsafe { pin_xmm(v) }
    }
}

/// 256-bit vectors: AVX2, VAES and (for `clmul` only) VPCLMULQDQ.
#[cfg(target_arch = "x86_64")]
struct Ymm;

// SAFETY: exactly the instruction sets named above; the kernels that use this
// type enable them after run-time detection, and `clmul` is only reached from
// the kernel that enables VPCLMULQDQ. Memory accesses are the 32 bytes `load`
// and `store` document.
#[cfg(target_arch = "x86_64")]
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
    unsafe fn load_aligned(p: *const u8) -> __m256i {
        // SAFETY: the caller guarantees 32 readable, aligned bytes.
        unsafe { _mm256_load_si256(p.cast()) }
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
    #[inline(always)]
    unsafe fn pin(v: __m256i) -> __m256i {
        // SAFETY: the kernels that use this type enable the feature.
        unsafe { pin_ymm(v) }
    }
}

macro_rules! define_pin {
    ($name:ident, $v:ty, $reg:ident, $feature:literal) => {
        /// See [`Simd::pin`].
        ///
        /// # Safety
        ///
        /// The CPU feature.
        #[inline]
        #[target_feature(enable = $feature)]
        pub(super) unsafe fn $name(mut v: $v) -> $v {
            if cfg!(miri) {
                return v; // Miri has no `asm!`, not even an empty one.
            }
            // SAFETY: there is no instruction in it: `v` goes in and comes out
            // in the same register.
            unsafe {
                core::arch::asm!("/* {0} */", inout($reg) v, options(nostack, preserves_flags));
            }
            v
        }
    };
}
define_pin!(pin_xmm, __m128i, xmm_reg, "sse2");
#[cfg(target_arch = "x86_64")]
define_pin!(pin_ymm, __m256i, ymm_reg, "avx");
#[cfg(target_arch = "x86_64")]
define_pin!(pin_zmm, __m512i, zmm_reg, "avx512f");

/// Loads the 16 bytes at `p` as two times eight: see [`Backend::x_load_header`].
/// Without the pin the compiler makes one load of the two.
///
/// # Safety
///
/// SSE2; `p` valid for reads of 16 bytes.
#[inline(always)]
pub(super) unsafe fn load_halves(p: *const u8) -> __m128i {
    // SAFETY: the bytes `p .. p + 8` and `p + 8 .. p + 16`, at any alignment.
    unsafe {
        let low = pin_xmm(_mm_loadl_epi64(p.cast()));
        _mm_castpd_si128(_mm_loadh_pd(_mm_castsi128_pd(low), p.add(8).cast()))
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
    unsafe { S::splat(_mm_load_si128(k.rk[r].as_ptr().cast())) }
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
/// Each product loads its power itself: with VEX that is no instruction of its
/// own, and no register.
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
        let h = k.h.as_ptr().add(i).cast();
        sums.lo = S::pin(S::xor(sums.lo, S::clmul::<0x00>(x, S::load_aligned(h))));
        sums.hi = S::pin(S::xor(sums.hi, S::clmul::<0x11>(x, S::load_aligned(h))));
        let t = S::xor(S::swap(x), x);
        sums.mid = S::pin(S::xor(sums.mid, S::mul_sums(t, k, hx_index(i))));
    }
}

/// Puts the 256-bit product of the sums, `hi * 2^128 ^ mid * 2^64 ^ lo` with
/// Karatsuba's middle, into `hi` and `lo` alone.
///
/// # Safety
///
/// `S`'s CPU features.
#[inline(always)]
unsafe fn join<S: Simd>(sums: &mut Sums<S::V>) {
    // SAFETY: register-only.
    unsafe {
        // The two cross products are `mid ^ lo ^ hi`.
        let mid = S::xor(sums.mid, S::xor(sums.lo, sums.hi));
        sums.lo = S::xor(sums.lo, S::left8(mid));
        sums.hi = S::xor(sums.hi, S::right8(mid));
    }
}

/// One of the two folds of the Montgomery reduction. The reduction adds
/// `t0 * P` to cancel limb 0, then the same for the new limb 1
/// (`P = 2^128 + POLY * 2^64 + 1`); what is left is limbs 3 and 2:
///
/// ```text
/// v = t0 * POLY;       x = [t1 ^ v.lo, t0 ^ v.hi]    = fold(lo)
/// w = x.low * POLY;    result = hi ^ swap(x) ^ w     = hi ^ fold(x)
/// ```
///
/// # Safety
///
/// `S`'s CPU features; `poly` is `POLY` in the low quadword of each lane.
#[inline(always)]
unsafe fn fold<S: Simd>(v: S::V, poly: S::V) -> S::V {
    // SAFETY: register-only.
    unsafe { S::xor(S::swap(v), S::clmul::<0x00>(v, poly)) }
}

/// Montgomery reduction of the sums, each lane by itself, to a GHASH-domain
/// block per lane.
///
/// # Safety
///
/// `S`'s CPU features; `poly` as for `fold`.
#[inline(always)]
unsafe fn reduce<S: Simd>(mut sums: Sums<S::V>, poly: S::V) -> S::V {
    // SAFETY: register-only.
    unsafe {
        join::<S>(&mut sums);
        S::xor(sums.hi, fold::<S>(fold::<S>(sums.lo, poly), poly))
    }
}

/// The reduced product of two table entries in each lane: the entries of the summed
/// exponents.
///
/// # Safety
///
/// `S`'s CPU features; `poly` as for `fold`.
#[inline(always)]
unsafe fn product<S: Simd>(a: S::V, b: S::V, poly: S::V) -> S::V {
    // SAFETY: register-only.
    unsafe {
        let sums = Sums {
            lo: S::clmul::<0x00>(a, b),
            mid: S::clmul::<0x00>(S::xor(a, S::swap(a)), S::xor(b, S::swap(b))),
            hi: S::clmul::<0x11>(a, b),
        };
        reduce::<S>(sums, poly)
    }
}

/// The entry of `H^2p` from that of `H^p`. The two mixed products of a square are the
/// same and cancel out.
///
/// # Safety
///
/// SSE2, PCLMULQDQ; `poly` as for `fold`.
#[inline(always)]
pub(super) unsafe fn square(a: __m128i, poly: __m128i) -> __m128i {
    // SAFETY: register-only.
    unsafe {
        let (lo, hi) = (Xmm::clmul::<0x00>(a, a), Xmm::clmul::<0x11>(a, a));
        Xmm::xor(hi, fold::<Xmm>(fold::<Xmm>(lo, poly), poly))
    }
}

/// `Backend::powers` for `H` to `H^8`: four squares and three products.
///
/// # Safety
///
/// `Sse`'s CPU features; `k.poly` is there.
#[inline(always)]
unsafe fn eight_powers(k: &mut KeyData, one: __m128i) {
    // SAFETY: the caller's features.
    unsafe {
        let poly = poly::<Xmm>(k);
        let two = square(one, poly);
        let three = product::<Xmm>(one, two, poly);
        let four = square(two, poly);
        let five = product::<Xmm>(one, four, poly);
        let six = square(three, poly);
        let seven = product::<Xmm>(three, four, poly);
        let eight = square(four, poly);
        Sse::x_store_power(k, 1, one);
        Sse::x_store_power(k, 2, two);
        Sse::x_store_power(k, 3, three);
        Sse::x_store_power(k, 4, four);
        Sse::x_store_power(k, 5, five);
        Sse::x_store_power(k, 6, six);
        Sse::x_store_power(k, 7, seven);
        Sse::x_store_power(k, 8, eight);
    }
}

/// Writes the entries `4m` to `4m + 3` of both tables, `m < 4`, from two registers.
///
/// # Safety
///
/// `Ymm`'s CPU features.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn store_four(k: &mut KeyData, m: usize, a: __m256i, b: __m256i) {
    debug_assert!(m < 4);
    // SAFETY: the stores are of 32 bytes: two entries of `h` from index `4m` and from
    // `4m + 2`, four of `hx` from `4m`.
    unsafe {
        Ymm::store(k.h.as_mut_ptr().add(4 * m).cast(), a);
        Ymm::store(k.h.as_mut_ptr().add(4 * m + 2).cast(), b);
        // The order of `hx_index`.
        let (a, b) = (Ymm::xor(a, Ymm::swap(a)), Ymm::xor(b, Ymm::swap(b)));
        let sums = _mm256_unpacklo_epi64(a, b);
        Ymm::store(k.hx.as_mut_ptr().add(4 * m).cast(), sums);
    }
}

/// `Backend::powers` for `H` to `H^16`, two in a register: one square and seven
/// products, and the longest chain is four of them. (One by one it was 15 products
/// for these kernels, and most of what their new key cost more than that of the
/// others.)
///
/// # Safety
///
/// `Ymm`'s CPU features, VPCLMULQDQ; `k.poly` is there.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn sixteen_powers(k: &mut KeyData, one: __m128i) {
    // SAFETY: the caller's features. Each four is stored as soon as it is there, so that
    // no register has to go to the stack.
    unsafe {
        let two = square(one, poly::<Xmm>(k));
        let poly = poly::<Ymm>(k);
        // The higher power in the lower lane, as in the table.
        let p2 = _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(two), one);
        let p4 = product::<Ymm>(p2, Ymm::splat(two), poly);
        store_four(k, 3, p4, p2);
        let four = Ymm::splat(_mm256_castsi256_si128(p4));
        let p6 = product::<Ymm>(p2, four, poly);
        let p8 = product::<Ymm>(p4, four, poly);
        store_four(k, 2, p8, p6);
        let eight = Ymm::splat(_mm256_castsi256_si128(p8));
        store_four(
            k,
            1,
            product::<Ymm>(p4, eight, poly),
            product::<Ymm>(p2, eight, poly),
        );
        store_four(
            k,
            0,
            product::<Ymm>(p8, eight, poly),
            product::<Ymm>(p6, eight, poly),
        );
    }
}

/// `POLY` in the low quadword of each lane, from the key's own memory. The
/// compiler loads a constant once, before a loop, and puts it on the stack when
/// the loop needs the register; this one stays where it is used.
///
/// # Safety
///
/// `S`'s CPU features.
#[inline(always)]
unsafe fn poly<S: Simd>(k: &KeyData) -> S::V {
    // SAFETY: reads the 16 bytes of `poly`, which are aligned (checked above).
    unsafe { S::splat(_mm_load_si128(k.poly.as_ptr().cast())) }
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
        let rev = S::splat(bswap128());
        let z = S::zero();
        let mut sums = Sums {
            lo: z,
            mid: z,
            hi: z,
        };
        // Written out: `count` is a constant wherever this is called, but not every
        // build unrolls a loop over it.
        macro_rules! products {
            ($($j:literal)*) => {$(
                if $j < count {
                    let mut x = S::shuffle(S::load(p.add($j * S::BYTES)), rev);
                    if $j == 0 {
                        x = S::xor(x, S::first(y));
                    }
                    mul_vector::<S>(&mut sums, x, k, count, $j);
                }
            )*};
        }
        products!(0 1 2 3 4 5 6 7);
        S::fold(reduce::<S>(sums, poly::<S>(k)))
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
        // With a pin of its own the counter stays a value of 16 bytes. If the
        // broadcast were made of the counter's own register, that would count as
        // one of 32, and would go to the stack as such.
        let base = S::splat(if S::LANES == 1 { *c } else { pin_xmm(*c) });
        *c = _mm_add_epi32(*c, _mm_cvtsi32_si128((count * S::LANES) as i32));
        let mut s = counters::<S>(k, base, count);
        // Written out. For x86-64-v3 at `opt-level` 2 the compiler kept a loop here,
        // with too few registers for what lives across it, and put the hash on the
        // stack: with the ciphertext, that gives the hash key.
        macro_rules! rounds {
            ($($r:literal)*) => {$(
                let rk = round_key::<S>(k, $r);
                for v in s.iter_mut().take(count) {
                    *v = S::aesenc(*v, rk);
                }
            )*};
        }
        rounds!(1 2 3 4 5 6 7 8 9 10 11 12 13);
        last_round::<S>(k, &mut s, src, dst, count);
    }
}

/// The next `count * LANES` counter blocks with round key 0 added.
///
/// # Safety
///
/// `S`'s CPU features; `count <= 8`.
#[inline(always)]
unsafe fn counters<S: Simd>(k: &KeyData, base: S::V, count: usize) -> [S::V; 8] {
    // SAFETY: register-only apart from the round key. PADDD adds to the low
    // doubleword of each lane only (the others get zero), so the counter wraps
    // modulo 2^32 as GCM's inc32 does and never carries into the nonce.
    unsafe {
        let rev = S::splat(bswap128());
        let k0 = round_key::<S>(k, 0);
        let mut s = [S::zero(); 8];
        for (j, v) in s.iter_mut().enumerate().take(count) {
            *v = S::xor(S::shuffle(S::add32(base, S::offsets(j)), rev), k0);
        }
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
        let c = in_memory(c);
        let base = S::splat(*c);
        *c = _mm_add_epi32(*c, _mm_cvtsi32_si128(8 * S::LANES as i32));
        let mut s = counters::<S>(k, base, 8);
        let rev = S::splat(bswap128());
        let mut y = S::first(y);

        // Pins the AES states, and the values of the hash that are named.
        macro_rules! pin {
            ($($v:expr),*) => {
                for v in s.iter_mut() {
                    *v = S::pin(*v);
                }
                $($v = S::pin($v);)*
            };
        }
        // An AES round between two pins. Written out, as is the rest: the
        // compiler does not unroll a loop with pins in it.
        macro_rules! round {
            ($r:literal: $($v:expr),*) => {
                pin!($($v),*);
                let rk = round_key::<S>(k, $r);
                for v in s.iter_mut() {
                    *v = S::aesenc(*v, rk);
                }
                pin!($($v),*);
            };
        }
        round!(1: y);
        let z = S::zero();
        let mut sums = Sums {
            lo: z,
            mid: z,
            hi: z,
        };
        let x = S::xor(S::shuffle(S::load(held), rev), y);
        mul_vector::<S>(&mut sums, x, k, 8, 0);
        macro_rules! round_and_hash {
            ($($r:literal $j:literal),*) => {$(
                round!($r: sums.lo, sums.mid, sums.hi);
                let x = S::shuffle(S::load(held.add($j * S::BYTES)), rev);
                mul_vector::<S>(&mut sums, x, k, 8, $j);
            )*};
        }
        round_and_hash!(2 1, 3 2, 4 3, 5 4, 6 5, 7 6, 8 7);
        // The steps of `reduce`.
        round!(9: sums.lo, sums.mid, sums.hi);
        join::<S>(&mut sums);
        round!(10: sums.lo, sums.hi);
        sums.lo = fold::<S>(sums.lo, poly::<S>(k));
        round!(11: sums.lo, sums.hi);
        y = S::xor(sums.hi, fold::<S>(sums.lo, poly::<S>(k)));
        round!(12: y);
        round!(13: y);
        last_round::<S>(k, &mut s, src, dst, 8);
        S::fold(y)
    }
}

/// AES rounds 1 to 13 of the first `count` blocks, side by side, and `between`
/// them.
///
/// Each instruction loads its round key itself: that is one load a round per
/// block, of which the processor can do more than it can do rounds, and it
/// takes no instruction and no register.
///
/// # Safety
///
/// AES-NI, and what `between` needs.
#[inline(always)]
unsafe fn rounds(k: &KeyData, s: &mut [__m128i], count: usize, between: &mut impl Between) {
    macro_rules! rounds {
        ($($r:literal)*) => {$(
            for b in s.iter_mut().take(count) {
                *b = pin_xmm(_mm_aesenc_si128(*b, round_key::<Xmm>(k, $r)));
            }
            between.after($r);
        )*};
    }
    // SAFETY: register-only apart from the round keys.
    unsafe {
        rounds!(1 2 3 4 5 6 7 8 9 10 11 12 13);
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

        /// With `AESKEYGENASSIST`, as in Gueron's white paper ("Intel Advanced
        /// Encryption Standard (AES) New Instructions Set", 2010, §5.3): each
        /// round key in a vector register, the words before the new one added
        /// with two shifts. The word loop takes values in and out of vector
        /// registers for each `SubWord`, one after the other: on Zen 5 the key
        /// schedule was the longest part of a new key and a short seal.
        #[inline(always)]
        unsafe fn round_keys(key: &[u8; 32], rk: &mut [[u8; 16]; gcm::ROUND_KEYS]) {
            // SAFETY: AES-NI and SSE2, which every kernel here has; the loads
            // and stores are of the two halves of `key` and of whole round keys.
            unsafe {
                // `x ^ x << 32 ^ x << 64 ^ x << 96`: word `i` is the sum of words
                // `0..=i`.
                let spread = |x: __m128i| {
                    let x = _mm_xor_si128(x, _mm_slli_si128::<4>(x));
                    _mm_xor_si128(x, _mm_slli_si128::<8>(x))
                };
                let mut a = _mm_loadu_si128(key.as_ptr().cast());
                let mut b = _mm_loadu_si128(key[16..].as_ptr().cast());
                _mm_storeu_si128(rk[0].as_mut_ptr().cast(), a);
                _mm_storeu_si128(rk[1].as_mut_ptr().cast(), b);
                // An even round key: RotWord, SubWord and Rcon of the last word of
                // the odd one before it (word 3 of the assist).
                macro_rules! even {
                    ($r:literal, $rcon:literal) => {
                        let t = _mm_shuffle_epi32::<0xFF>(_mm_aeskeygenassist_si128::<$rcon>(b));
                        a = _mm_xor_si128(spread(a), t);
                        _mm_storeu_si128(rk[$r].as_mut_ptr().cast(), a);
                    };
                }
                // An odd one: SubWord alone (word 2 of the assist).
                macro_rules! odd {
                    ($r:literal) => {
                        let t = _mm_shuffle_epi32::<0xAA>(_mm_aeskeygenassist_si128::<0>(a));
                        b = _mm_xor_si128(spread(b), t);
                        _mm_storeu_si128(rk[$r].as_mut_ptr().cast(), b);
                    };
                }
                even!(2, 0x01);
                odd!(3);
                even!(4, 0x02);
                odd!(5);
                even!(6, 0x04);
                odd!(7);
                even!(8, 0x08);
                odd!(9);
                even!(10, 0x10);
                odd!(11);
                even!(12, 0x20);
                odd!(13);
                even!(14, 0x40);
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
        unsafe fn x_load_header(p: *const u8) -> __m128i {
            // SAFETY: the caller guarantees 16 readable bytes.
            unsafe { load_halves(p) }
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
            #[cfg(target_arch = "x86_64")]
            // SAFETY: register-only; the low limb is the low quadword.
            unsafe {
                (
                    _mm_cvtsi128_si64(_mm_unpackhi_epi64(x, x)) as u64,
                    _mm_cvtsi128_si64(x) as u64,
                )
            }
            #[cfg(target_arch = "x86")]
            {
                let mut limbs = [0u64; 2];
                // SAFETY: the store is of the 16 bytes of `limbs`.
                unsafe { _mm_storeu_si128(limbs.as_mut_ptr().cast(), x) };
                (limbs[1], limbs[0])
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
            let [lo, mid, hi] = *acc;
            // SAFETY: register-only.
            unsafe { reduce::<Xmm>(Sums { lo, mid, hi }, _mm_set_epi64x(0, POLY as i64)) }
        }

        #[inline(always)]
        unsafe fn x_pin(x: __m128i) -> __m128i {
            // SAFETY: SSE2.
            unsafe { pin_xmm(x) }
        }

        #[inline(always)]
        unsafe fn x_aes_xor<const N: usize>(
            k: &KeyData,
            blocks: &[__m128i; N],
            data: &[__m128i; N],
            count: usize,
            between: &mut impl Between,
        ) -> [__m128i; N] {
            // SAFETY: register-only apart from the round keys. The last round
            // takes `key14 ^ data`, as in `last_round`.
            unsafe {
                let mut s = *blocks;
                for b in s.iter_mut().take(count) {
                    *b = pin_xmm(_mm_xor_si128(*b, round_key::<Xmm>(k, 0)));
                }
                rounds(k, &mut s, count, between);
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
    unsafe fn powers(k: &mut KeyData, one: __m128i) {
        // SAFETY: the caller's features; `key_setup` has written `poly`.
        unsafe { eight_powers(k, one) }
    }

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
    unsafe fn chunk_crypt_ghash<const OPEN: bool>(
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
#[cfg(target_arch = "x86_64")]
pub(super) struct Vaes256<const VPCLMUL: bool>;

// SAFETY: beyond `Sse`'s instructions the methods use AVX, AVX2 and VAES and,
// only if `VPCLMUL`, VPCLMULQDQ. The entry point of each instantiation enables
// exactly its set and is only called after run-time detection. Memory accesses
// are the bytes each method documents.
#[cfg(target_arch = "x86_64")]
unsafe impl<const VPCLMUL: bool> Backend for Vaes256<VPCLMUL> {
    const CHUNK: usize = 256;
    const POWERS_USED: usize = if VPCLMUL { 16 } else { 8 };
    block_methods!();

    #[inline(always)]
    unsafe fn powers(k: &mut KeyData, one: __m128i) {
        // SAFETY: the caller's features; `key_setup` has written `poly`.
        unsafe {
            if VPCLMUL {
                sixteen_powers(k, one)
            } else {
                eight_powers(k, one)
            }
        }
    }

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
    unsafe fn chunk_crypt_ghash<const OPEN: bool>(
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
                // Pinned, or the compiler puts the reduction behind the cipher,
                // which needs the registers of the sums.
                let y = pin_xmm(Self::chunk_ghash(k, y, held));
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

/// The make and the family of this processor, from CPUID leaves 0 and 1: what
/// Linux shows as `vendor_id` and `cpu family`.
#[cfg(target_arch = "x86_64")]
pub(crate) fn processor() -> ([u8; 12], u32) {
    #[allow(unused_unsafe)] // The minimum Rust version still asks for `unsafe`.
    // SAFETY: every x86_64 processor has the instruction and these two leaves.
    let (id, version) = unsafe { (__cpuid(0), __cpuid(1).eax) };
    let mut vendor = [0u8; 12];
    let words = [id.ebx, id.edx, id.ecx];
    for (bytes, word) in vendor.as_chunks_mut().0.iter_mut().zip(words) {
        *bytes = word.to_le_bytes();
    }
    let (mut family, extended) = ((version >> 8) & 0xF, (version >> 20) & 0xFF);
    if family == 0xF {
        family += extended;
    }
    (vendor, family)
}

/// The processors on which `vaes-vpclmulqdq-avx512` has been measured against
/// `vaes-vpclmulqdq-avx2` and is the automatic choice: AMD family 0x1A, Zen 5.
/// Zen 4, which splits 512-bit vectors in two, and Intel, where some cores lower
/// their clock for everything that runs on them while such vectors are in use,
/// are to be measured first.
#[cfg(target_arch = "x86_64")]
pub(crate) fn measured_with_avx512(processor: ([u8; 12], u32)) -> bool {
    processor == (*b"AuthenticAMD", 0x1A)
}

kernel! {
    aesni, "aesni", automatic if true, Sse,
    enable ["sse2", "ssse3", "sse4.1", "aes", "pclmulqdq"], detect []
}
kernel! {
    aesni_avx, "aesni-avx", automatic if true, Sse,
    enable ["sse2", "ssse3", "sse4.1", "aes", "pclmulqdq", "avx"], detect []
}
#[cfg(target_arch = "x86_64")]
kernel! {
    vaes_avx2, "vaes-avx2", automatic if true, Vaes256<false>,
    enable ["sse2", "ssse3", "sse4.1", "aes", "pclmulqdq", "avx", "avx2", "vaes"], detect []
}
#[cfg(target_arch = "x86_64")]
kernel! {
    vaes_vpclmul_avx2, "vaes-vpclmulqdq-avx2", automatic if true, Vaes256<true>,
    enable [
        "sse2", "ssse3", "sse4.1", "aes", "pclmulqdq", "avx", "avx2", "vaes", "vpclmulqdq"
    ], detect []
}
