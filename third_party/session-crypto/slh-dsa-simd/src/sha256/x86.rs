//! The engines for x86-64.
//!
//! In the build for `tests/memcheck.rs` two of them use other functions with the names
//! of those of `core::arch`, as valgrind lacks the instructions: see `stand_in.rs`.

use super::lanes::Words;
use super::native::Instructions;
use super::{lanes, native, Chains, Engine, Lanes};
use core::arch::x86_64::*;

#[cfg(secret_bytes_memcheck)]
use super::stand_in::{
    __m512i, _mm512_add_epi32, _mm512_and_si512, _mm512_loadu_si512, _mm512_or_si512,
    _mm512_set1_epi32, _mm512_sll_epi32, _mm512_srl_epi32, _mm512_storeu_si512, _mm512_xor_si512,
    _mm_sha256msg1_epu32, _mm_sha256msg2_epu32, _mm_sha256rnds2_epu32,
};

/// Proof that the processor has AVX2: only [`Avx2::detect`] makes one.
#[derive(Clone, Copy, Debug)]
pub struct Avx2(());

/// Proof that the processor has AVX-512F: only [`Avx512::detect`] makes one.
#[derive(Clone, Copy, Debug)]
pub struct Avx512(());

/// Proof that the processor has SHA-NI, SSE4.1 and SSSE3: only [`ShaNi::detect`]
/// makes one.
#[derive(Clone, Copy, Debug)]
pub struct ShaNi(());

impl Avx2 {
    pub fn detect() -> Option<Self> {
        is_x86_feature_detected!("avx2").then_some(Self(()))
    }
}

impl Avx512 {
    pub fn detect() -> Option<Self> {
        (is_x86_feature_detected!("avx512f")
            || cfg!(secret_bytes_memcheck) && is_x86_feature_detected!("avx2"))
        .then_some(Self(()))
    }
}

impl ShaNi {
    pub fn detect() -> Option<Self> {
        ((is_x86_feature_detected!("sha") || cfg!(secret_bytes_memcheck))
            && is_x86_feature_detected!("sse4.1")
            && is_x86_feature_detected!("ssse3"))
        .then_some(Self(()))
    }
}

/// Defines the methods of [`Engine`], which are compiled for the instructions of
/// the engine, or for those that stand in for them in the build for valgrind.
macro_rules! engine {
    ($engine:ident, $lanes:literal, $features:literal, $stand_in:literal, $compress:expr, $chain:expr, $($one:expr)?) => {
        impl Engine<$lanes> for $engine {
            fn compress(self, state: &mut Lanes<$lanes, 8>, block: &Lanes<$lanes, 16>) {
                #[cfg_attr(not(secret_bytes_memcheck), target_feature(enable = $features))]
                #[cfg_attr(secret_bytes_memcheck, target_feature(enable = $stand_in))]
                fn inner(e: $engine, state: &mut Lanes<$lanes, 8>, block: &Lanes<$lanes, 16>) {
                    $compress(e, state, block);
                }
                // SAFETY: `self` is proof that the processor has them.
                unsafe { inner(self, state, block) }
            }

            fn chain(self, seed: &[u32; 8], chains: &mut Chains<$lanes>, steps: u32) {
                #[cfg_attr(not(secret_bytes_memcheck), target_feature(enable = $features))]
                #[cfg_attr(secret_bytes_memcheck, target_feature(enable = $stand_in))]
                fn inner(e: $engine, seed: &[u32; 8], chains: &mut Chains<$lanes>, steps: u32) {
                    $chain(e, seed, chains, steps);
                }
                // SAFETY: `self` is proof that the processor has them.
                unsafe { inner(self, seed, chains, steps) }
            }

            $(fn compress_one(self, state: &mut [u32; 8], block: &[u32; 16]) {
                #[cfg_attr(not(secret_bytes_memcheck), target_feature(enable = $features))]
                #[cfg_attr(secret_bytes_memcheck, target_feature(enable = $stand_in))]
                fn inner(e: $engine, state: &mut [u32; 8], block: &[u32; 16]) {
                    $one(e, state, block);
                }
                // SAFETY: `self` is proof that the processor has them.
                unsafe { inner(self, state, block) }
            })?
        }
    };
}
engine!(
    Avx2,
    8,
    "avx2",
    "avx2",
    lanes::compress::<Of8, 8>,
    lanes::chain::<Of8, 8>,
);
engine!(
    Avx512,
    16,
    "avx512f",
    "avx2",
    lanes::compress::<Of16, 16>,
    lanes::chain::<Of16, 16>,
);
engine!(
    ShaNi,
    2,
    "sha,sse4.1,ssse3",
    "sse4.1,ssse3",
    native::compress,
    native::chain,
    native::compress_one
);

/// Eight words. There is one only where there was an [`Avx2`].
#[derive(Clone, Copy)]
struct Of8(__m256i);

/// Sixteen words. There is one only where there was an [`Avx512`].
#[derive(Clone, Copy)]
struct Of16(__m512i);

impl Words<8> for Of8 {
    type Proof = Avx2;

    #[inline(always)]
    fn all(_: Avx2, word: u32) -> Self {
        // SAFETY: the argument is proof of AVX2.
        Self(unsafe { _mm256_set1_epi32(word as i32) })
    }
    #[inline(always)]
    fn load(_: Avx2, from: &[u32; 8]) -> Self {
        // SAFETY: the argument is proof of AVX2, and there are 32 bytes to read.
        Self(unsafe { _mm256_loadu_si256(from.as_ptr().cast()) })
    }
    #[inline(always)]
    fn store(self, to: &mut [u32; 8]) {
        // SAFETY: `self` is proof of AVX2, and there is room for 32 bytes.
        unsafe { _mm256_storeu_si256(to.as_mut_ptr().cast(), self.0) }
    }
    #[inline(always)]
    fn plus(self, other: Self) -> Self {
        // SAFETY: `self` is proof of AVX2.
        Self(unsafe { _mm256_add_epi32(self.0, other.0) })
    }
    #[inline(always)]
    fn and(self, other: Self) -> Self {
        // SAFETY: `self` is proof of AVX2.
        Self(unsafe { _mm256_and_si256(self.0, other.0) })
    }
    #[inline(always)]
    fn or(self, other: Self) -> Self {
        // SAFETY: `self` is proof of AVX2.
        Self(unsafe { _mm256_or_si256(self.0, other.0) })
    }
    #[inline(always)]
    fn xor(self, other: Self) -> Self {
        // SAFETY: `self` is proof of AVX2.
        Self(unsafe { _mm256_xor_si256(self.0, other.0) })
    }
    #[inline(always)]
    fn left(self, n: u32) -> Self {
        // SAFETY: `self` is proof of AVX2.
        Self(unsafe { _mm256_sll_epi32(self.0, _mm_cvtsi32_si128(n as i32)) })
    }
    #[inline(always)]
    fn right(self, n: u32) -> Self {
        // SAFETY: `self` is proof of AVX2.
        Self(unsafe { _mm256_srl_epi32(self.0, _mm_cvtsi32_si128(n as i32)) })
    }
}

impl Words<16> for Of16 {
    type Proof = Avx512;

    #[inline(always)]
    fn all(_: Avx512, word: u32) -> Self {
        // SAFETY: the argument is proof of AVX-512F.
        Self(unsafe { _mm512_set1_epi32(word as i32) })
    }
    #[inline(always)]
    fn load(_: Avx512, from: &[u32; 16]) -> Self {
        // SAFETY: the argument is proof of AVX-512F, and there are 64 bytes to read.
        Self(unsafe { _mm512_loadu_si512(from.as_ptr().cast()) })
    }
    #[inline(always)]
    fn store(self, to: &mut [u32; 16]) {
        // SAFETY: `self` is proof of AVX-512F, and there is room for 64 bytes.
        unsafe { _mm512_storeu_si512(to.as_mut_ptr().cast(), self.0) }
    }
    #[inline(always)]
    fn plus(self, other: Self) -> Self {
        // SAFETY: `self` is proof of AVX-512F.
        Self(unsafe { _mm512_add_epi32(self.0, other.0) })
    }
    #[inline(always)]
    fn and(self, other: Self) -> Self {
        // SAFETY: `self` is proof of AVX-512F.
        Self(unsafe { _mm512_and_si512(self.0, other.0) })
    }
    #[inline(always)]
    fn or(self, other: Self) -> Self {
        // SAFETY: `self` is proof of AVX-512F.
        Self(unsafe { _mm512_or_si512(self.0, other.0) })
    }
    #[inline(always)]
    fn xor(self, other: Self) -> Self {
        // SAFETY: `self` is proof of AVX-512F.
        Self(unsafe { _mm512_xor_si512(self.0, other.0) })
    }
    #[inline(always)]
    fn left(self, n: u32) -> Self {
        // SAFETY: `self` is proof of AVX-512F.
        Self(unsafe { _mm512_sll_epi32(self.0, _mm_cvtsi32_si128(n as i32)) })
    }
    #[inline(always)]
    fn right(self, n: u32) -> Self {
        // SAFETY: `self` is proof of AVX-512F.
        Self(unsafe { _mm512_srl_epi32(self.0, _mm_cvtsi32_si128(n as i32)) })
    }

    #[cfg(not(secret_bytes_memcheck))]
    #[inline(always)]
    fn so_far(self) -> Self {
        #[target_feature(enable = "avx512f")]
        #[inline]
        fn opaque(mut x: __m512i) -> __m512i {
            // SAFETY: there is no instruction in it, only a comment.
            unsafe {
                core::arch::asm!("/* {0} */", inout(zmm_reg) x,
                    options(pure, nomem, nostack, preserves_flags));
            }
            x
        }
        // SAFETY: `self` is proof of AVX-512F.
        Self(unsafe { opaque(self.0) })
    }

    // Any function of three bits is one instruction here. The number is the column
    // of results in its table, for `self` 11110000, `b` 11001100 and `c` 10101010.
    #[cfg(not(secret_bytes_memcheck))]
    #[inline(always)]
    fn xor3(self, b: Self, c: Self) -> Self {
        // SAFETY: `self` is proof of AVX-512F.
        Self(unsafe { _mm512_ternarylogic_epi32::<0b1001_0110>(self.0, b.0, c.0) })
    }
    #[cfg(not(secret_bytes_memcheck))]
    #[inline(always)]
    fn choose(self, yes: Self, no: Self) -> Self {
        // SAFETY: `self` is proof of AVX-512F.
        Self(unsafe { _mm512_ternarylogic_epi32::<0b1100_1010>(self.0, yes.0, no.0) })
    }
    #[cfg(not(secret_bytes_memcheck))]
    #[inline(always)]
    fn majority(self, b: Self, c: Self) -> Self {
        // SAFETY: `self` is proof of AVX-512F.
        Self(unsafe { _mm512_ternarylogic_epi32::<0b1110_1000>(self.0, b.0, c.0) })
    }
}

impl Instructions for ShaNi {
    type Four = __m128i;
    /// From the lowest word on: `f e b a` and `h g d c`.
    type State = [__m128i; 2];

    #[inline(always)]
    fn load(self, from: &[u32; 4]) -> __m128i {
        // SAFETY: SSE2 is in every x86-64, and there are 16 bytes to read.
        unsafe { _mm_loadu_si128(from.as_ptr().cast()) }
    }
    #[inline(always)]
    fn store(self, from: __m128i, to: &mut [u32; 4]) {
        // SAFETY: SSE2 is in every x86-64, and there is room for 16 bytes.
        unsafe { _mm_storeu_si128(to.as_mut_ptr().cast(), from) }
    }
    #[inline(always)]
    fn plus(self, a: __m128i, b: __m128i) -> __m128i {
        // SAFETY: SSE2 is in every x86-64.
        unsafe { _mm_add_epi32(a, b) }
    }
    #[inline(always)]
    fn or(self, a: __m128i, b: __m128i) -> __m128i {
        // SAFETY: SSE2 is in every x86-64.
        unsafe { _mm_or_si128(a, b) }
    }
    #[inline(always)]
    fn pick(self, a: __m128i, which: &[u8; 16]) -> __m128i {
        // SAFETY: `self` is proof of SSSE3, and there are 16 bytes to read.
        unsafe { _mm_shuffle_epi8(a, _mm_loadu_si128(which.as_ptr().cast())) }
    }
    #[inline(always)]
    fn apart(self, a: __m128i, b: __m128i) -> [__m128i; 2] {
        [
            two_and_two::<0b10_00_10_00>(a, b),
            two_and_two::<0b11_01_11_01>(a, b),
        ]
    }
    #[inline(always)]
    fn together(self, a: __m128i, b: __m128i) -> [__m128i; 2] {
        // SAFETY: SSE2 is in every x86-64.
        unsafe { [_mm_unpacklo_epi32(a, b), _mm_unpackhi_epi32(a, b)] }
    }

    #[inline(always)]
    fn state(self, abcd: __m128i, efgh: __m128i) -> [__m128i; 2] {
        [
            two_and_two::<0b00_01_00_01>(efgh, abcd),
            two_and_two::<0b10_11_10_11>(efgh, abcd),
        ]
    }
    #[inline(always)]
    fn abcd(self, [feba, hgdc]: [__m128i; 2]) -> __m128i {
        two_and_two::<0b10_11_10_11>(feba, hgdc)
    }
    #[inline(always)]
    fn efgh(self, [feba, hgdc]: [__m128i; 2]) -> __m128i {
        two_and_two::<0b00_01_00_01>(feba, hgdc)
    }
    #[inline(always)]
    fn add_states(self, a: [__m128i; 2], b: [__m128i; 2]) -> [__m128i; 2] {
        [self.plus(a[0], b[0]), self.plus(a[1], b[1])]
    }
    #[inline(always)]
    fn rounds(self, [feba, hgdc]: [__m128i; 2], wk: __m128i) -> [__m128i; 2] {
        // SAFETY: `self` is proof of SHA-NI.
        unsafe {
            // Two rounds turn a, b, e, f into c, d, g, h.
            let hgdc = _mm_sha256rnds2_epu32(hgdc, feba, wk);
            let wk = _mm_shuffle_epi32::<0b11_10>(wk);
            [_mm_sha256rnds2_epu32(feba, hgdc, wk), hgdc]
        }
    }
    #[inline(always)]
    fn schedule(self, [w0, w4, w8, w12]: [__m128i; 4]) -> __m128i {
        // SAFETY: `self` is proof of SHA-NI and SSSE3.
        unsafe {
            let w9 = _mm_alignr_epi8::<4>(w12, w8);
            let sum = _mm_add_epi32(_mm_sha256msg1_epu32(w0, w4), w9);
            _mm_sha256msg2_epu32(sum, w12)
        }
    }
}

/// Two words of `a` and two of `b`: which, from the lowest bits on.
#[inline(always)]
fn two_and_two<const WHICH: i32>(a: __m128i, b: __m128i) -> __m128i {
    // SAFETY: SSE2 is in every x86-64.
    unsafe {
        _mm_castps_si128(_mm_shuffle_ps::<WHICH>(
            _mm_castsi128_ps(a),
            _mm_castsi128_ps(b),
        ))
    }
}
