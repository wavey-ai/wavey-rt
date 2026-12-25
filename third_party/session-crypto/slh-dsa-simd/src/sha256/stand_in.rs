//! SHA-NI and AVX-512F for valgrind, which has neither: the functions of
//! `core::arch` that `x86.rs` uses, under the same names, made of u32 arithmetic and
//! of two registers of AVX2.
//!
//! Only in the build for `tests/memcheck.rs`. Without them valgrind would tell the
//! program that the processor lacks the instructions, and the two engines that sign on
//! most servers would be left out. With them it sees all that is around the
//! instructions, from the same source as in a normal build. What it does not see is
//! the instructions themselves, and how the compiler has arranged them: that is for
//! `tools/kernels.py`.

use core::arch::x86_64::*;

fn words(x: __m128i) -> [u32; 4] {
    let mut words = [0; 4];
    // SAFETY: SSE2 is in every x86-64, and there is room for 16 bytes.
    unsafe { _mm_storeu_si128(words.as_mut_ptr().cast(), x) };
    words
}

fn register(words: [u32; 4]) -> __m128i {
    // SAFETY: SSE2 is in every x86-64, and there are 16 bytes to read.
    unsafe { _mm_loadu_si128(words.as_ptr().cast()) }
}

/// Two rounds: SHA256RNDS2 in Intel's manual. The lowest word is the first here.
#[inline]
#[target_feature(enable = "ssse3")]
pub fn _mm_sha256rnds2_epu32(hgdc: __m128i, feba: __m128i, wk: __m128i) -> __m128i {
    let [mut h, mut g, mut d, mut c] = words(hgdc);
    let [mut f, mut e, mut b, mut a] = words(feba);
    for wk in &words(wk)[..2] {
        let sum = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let one = h.wrapping_add(*wk).wrapping_add(sum);
        let one = one.wrapping_add(g ^ (e & (f ^ g)));
        let sum = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let two = sum.wrapping_add((a & b) | (c & (a | b)));
        [h, g, f, e] = [g, f, e, d.wrapping_add(one)];
        [d, c, b, a] = [c, b, a, one.wrapping_add(two)];
    }
    register([f, e, b, a])
}

/// The first half of the message schedule: SHA256MSG1.
#[inline]
#[target_feature(enable = "ssse3")]
pub fn _mm_sha256msg1_epu32(w0: __m128i, w4: __m128i) -> __m128i {
    let ([a, b, c, d], [e, ..]) = (words(w0), words(w4));
    let add = |w: u32, x: u32| w.wrapping_add(x.rotate_right(7) ^ x.rotate_right(18) ^ x >> 3);
    register([add(a, b), add(b, c), add(c, d), add(d, e)])
}

/// The second half: SHA256MSG2.
#[inline]
#[target_feature(enable = "ssse3")]
pub fn _mm_sha256msg2_epu32(sum: __m128i, w12: __m128i) -> __m128i {
    let ([a, b, c, d], [.., y, z]) = (words(sum), words(w12));
    let add = |w: u32, x: u32| w.wrapping_add(x.rotate_right(17) ^ x.rotate_right(19) ^ x >> 10);
    let (a, b) = (add(a, y), add(b, z));
    register([a, b, add(c, a), add(d, b)])
}

/// Sixteen words.
#[allow(non_camel_case_types)]
#[derive(Clone, Copy)]
#[repr(C, align(64))]
pub struct __m512i([__m256i; 2]);

#[inline]
#[target_feature(enable = "avx2")]
pub fn _mm512_set1_epi32(word: i32) -> __m512i {
    __m512i([_mm256_set1_epi32(word); 2])
}

/// # Safety
///
/// There must be 64 bytes to read.
#[inline]
#[target_feature(enable = "avx2")]
pub unsafe fn _mm512_loadu_si512(from: *const __m512i) -> __m512i {
    let from = from.cast::<__m256i>();
    // SAFETY: the caller vouches for the memory.
    unsafe { __m512i([_mm256_loadu_si256(from), _mm256_loadu_si256(from.add(1))]) }
}

/// # Safety
///
/// There must be room for 64 bytes.
#[inline]
#[target_feature(enable = "avx2")]
pub unsafe fn _mm512_storeu_si512(to: *mut __m512i, from: __m512i) {
    let to = to.cast::<__m256i>();
    // SAFETY: the caller vouches for the memory.
    unsafe {
        _mm256_storeu_si256(to, from.0[0]);
        _mm256_storeu_si256(to.add(1), from.0[1]);
    }
}

macro_rules! of_two_registers {
    ($($name:ident: $half:ident)*) => {$(
        #[inline]
        #[target_feature(enable = "avx2")]
        pub fn $name(__m512i(a): __m512i, __m512i(b): __m512i) -> __m512i {
            __m512i([$half(a[0], b[0]), $half(a[1], b[1])])
        }
    )*};
}
of_two_registers! {
    _mm512_add_epi32: _mm256_add_epi32
    _mm512_and_si512: _mm256_and_si256
    _mm512_or_si512: _mm256_or_si256
    _mm512_xor_si512: _mm256_xor_si256
}

#[inline]
#[target_feature(enable = "avx2")]
pub fn _mm512_sll_epi32(__m512i(a): __m512i, n: __m128i) -> __m512i {
    __m512i([_mm256_sll_epi32(a[0], n), _mm256_sll_epi32(a[1], n)])
}

#[inline]
#[target_feature(enable = "avx2")]
pub fn _mm512_srl_epi32(__m512i(a): __m512i, n: __m128i) -> __m512i {
    __m512i([_mm256_srl_epi32(a[0], n), _mm256_srl_epi32(a[1], n)])
}
