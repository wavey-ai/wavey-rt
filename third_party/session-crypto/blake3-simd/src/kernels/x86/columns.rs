//! 4, 8 or 16 chains, by the width of the registers: see `kernels/columns.rs`.

use super::clear::{after_xmm, after_ymm, after_zmm};
use super::rows::{
    both_ymm, join_ymm, quarters_zmm, ror_xmm, ror_ymm, store_ymm, store_zmm, turn_zmm, vprord_zmm,
};
use super::{load, quarters, rotations};
use crate::kernels::columns::columns;
use crate::kernels::Lanes;
use crate::{Cv, BLOCK_LEN};
use core::arch::x86_64::*;

columns!(#[target_feature(enable = "sse4.1")] four, __m128i, 4,
    _mm_add_epi32 _mm_xor_si128 ror_xmm rotations set_xmm from_xmm blocks_xmm split_xmm after_xmm,
    rounds_in_16);
columns!(#[target_feature(enable = "avx2")] eight, __m256i, 8,
    _mm256_add_epi32 _mm256_xor_si256 ror_ymm rotations_ymm set_ymm from_ymm blocks_ymm split_ymm
    after_ymm, rounds_in_16);
columns!(#[target_feature(enable = "avx512f,avx2")] sixteen, __m512i, 16,
    _mm512_add_epi32 _mm512_xor_si512 vprord_zmm no_masks set_zmm from_zmm blocks_zmm split_zmm
    after_zmm, rounds);

macro_rules! words {
    ($feature:literal, $V:ident, $width:literal, $set:ident $from:ident, $all:ident) => {
        #[inline]
        #[target_feature(enable = $feature)]
        fn $set(word: u32) -> $V {
            $all(word as i32)
        }
        #[inline]
        #[target_feature(enable = $feature)]
        fn $from(words: [u32; $width]) -> $V {
            // SAFETY: of the same size, and any bits are a vector.
            unsafe { core::mem::transmute(words) }
        }
    };
}
words!("sse4.1", __m128i, 4, set_xmm from_xmm, _mm_set1_epi32);
words!("avx2", __m256i, 8, set_ymm from_ymm, _mm256_set1_epi32);
words!("avx512f", __m512i, 16, set_zmm from_zmm, _mm512_set1_epi32);

#[inline]
#[target_feature(enable = "avx2")]
fn rotations_ymm() -> [__m256i; 2] {
    rotations().map(|x| _mm256_broadcastsi128_si256(x))
}
/// `vprord` needs none.
#[inline]
#[target_feature(enable = "avx512f")]
fn no_masks() -> [__m512i; 2] {
    [_mm512_setzero_si512(); 2]
}

/// Rows and columns exchanged, in each 128 bits, of four words in four vectors.
macro_rules! transpose {
    ($name:ident, $feature:literal, $V:ident,
     $low32:ident $high32:ident $low64:ident $high64:ident) => {
        #[inline]
        #[target_feature(enable = $feature)]
        fn $name([a, b, c, d]: [$V; 4]) -> [$V; 4] {
            let (ab, cd) = ($low32(a, b), $low32(c, d));
            let (upper_ab, upper_cd) = ($high32(a, b), $high32(c, d));
            [
                $low64(ab, cd),
                $high64(ab, cd),
                $low64(upper_ab, upper_cd),
                $high64(upper_ab, upper_cd),
            ]
        }
    };
}
transpose!(transpose_xmm, "sse4.1", __m128i,
    _mm_unpacklo_epi32 _mm_unpackhi_epi32 _mm_unpacklo_epi64 _mm_unpackhi_epi64);
transpose!(transpose_ymm, "avx2", __m256i,
    _mm256_unpacklo_epi32 _mm256_unpackhi_epi32 _mm256_unpacklo_epi64 _mm256_unpackhi_epi64);
transpose!(transpose_zmm, "avx512f", __m512i,
    _mm512_unpacklo_epi32 _mm512_unpackhi_epi32 _mm512_unpacklo_epi64 _mm512_unpackhi_epi64);

#[inline]
#[target_feature(enable = "sse4.1")]
fn blocks_xmm(blocks: [&[u8; BLOCK_LEN]; 4]) -> [__m128i; 16] {
    let mut m = [_mm_setzero_si128(); 16];
    let blocks = blocks.map(|block| quarters::<4>(block));
    for (q, m) in m.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *m = transpose_xmm(blocks.map(|block| load(&block[q])));
    }
    m
}

#[inline]
#[target_feature(enable = "avx2")]
fn blocks_ymm(blocks: [&[u8; BLOCK_LEN]; 8]) -> [__m256i; 16] {
    let mut m = [_mm256_setzero_si256(); 16];
    let blocks = blocks.map(|block| quarters::<4>(block));
    for (q, m) in m.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let two = |j: usize| join_ymm([load(&blocks[j][q]), load(&blocks[j + 4][q])]);
        *m = transpose_ymm([two(0), two(1), two(2), two(3)]);
    }
    m
}

#[inline]
#[target_feature(enable = "avx512f")]
fn blocks_zmm(blocks: [&[u8; BLOCK_LEN]; 16]) -> [__m512i; 16] {
    // Quarter q of blocks j, j + 4, j + 8 and j + 12.
    let four = |j: usize| quarters_zmm([blocks[j], blocks[j + 4], blocks[j + 8], blocks[j + 12]]);
    let all = [four(0), four(1), four(2), four(3)];
    let mut m = [_mm512_setzero_si512(); 16];
    for (q, m) in m.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *m = transpose_zmm([all[0][q], all[1][q], all[2][q], all[3][q]]);
    }
    m
}

/// The chaining value of every lane, from a vector for each of its words, as many as `out`
/// has room for.
#[inline]
#[target_feature(enable = "sse4.1")]
fn split_xmm(h: &[__m128i; 8], out: &mut [Cv]) {
    let first = transpose_xmm([h[0], h[1], h[2], h[3]]);
    let second = transpose_xmm([h[4], h[5], h[6], h[7]]);
    for (out, both) in out.iter_mut().zip(first.into_iter().zip(second)) {
        let both: [__m128i; 2] = both.into();
        // SAFETY: a chaining value is 32 bytes.
        unsafe {
            out.as_mut_ptr()
                .cast::<[__m128i; 2]>()
                .write_unaligned(both)
        };
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn split_ymm(h: &[__m256i; 8], out: &mut [Cv]) {
    // Lane i in the lower half of vector i, and i + 4 in the upper.
    let first = transpose_ymm([h[0], h[1], h[2], h[3]]);
    let second = transpose_ymm([h[4], h[5], h[6], h[7]]);
    let mut all = [h[0]; 8];
    for i in 0..4 {
        [all[i], all[i + 4]] = both_ymm(first[i], second[i]);
    }
    store_ymm(all, out);
}

#[inline]
#[target_feature(enable = "avx512f")]
fn split_zmm(h: &[__m512i; 8], out: &mut [Cv]) {
    // Lane i in the lowest quarter of vector i, and i + 4, i + 8, i + 12 above it.
    let first = transpose_zmm([h[0], h[1], h[2], h[3]]);
    let second = transpose_zmm([h[4], h[5], h[6], h[7]]);
    let mut all = [h[0]; 8];
    for i in [0, 1] {
        let two = [
            first[2 * i],
            second[2 * i],
            first[2 * i + 1],
            second[2 * i + 1],
        ];
        [all[i], all[i + 2], all[i + 4], all[i + 6]] = turn_zmm(two);
    }
    store_zmm(all, out);
}
