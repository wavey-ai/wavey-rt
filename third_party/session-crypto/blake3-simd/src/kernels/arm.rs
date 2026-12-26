//! NEON: four chains side by side, see `columns.rs`. A single chain is left to the portable
//! code: most AArch64 processors have more units for general registers than for vectors, and
//! need fewer cycles for an instruction there.

use super::clear::after_neon;
use super::columns::columns;
use super::Lanes;
use crate::{Cv, BLOCK_LEN};
use core::arch::aarch64::*;

frames! {
    four(lanes: &Lanes, out: &mut [Cv]) = in_four_columns;
}

columns!(#[target_feature(enable = "neon")] in_four_columns, uint32x4_t, 4,
    vaddq_u32 veorq_u32 ror bytes_by_8 vdupq_n_u32 from blocks split after_neon, rounds);

/// The mask with which `tbl` rotates each word right by 8 bits; twice, as the others have two.
#[inline]
#[target_feature(enable = "neon")]
fn bytes_by_8() -> [uint32x4_t; 2] {
    const MASK: [u8; 16] = [1, 2, 3, 0, 5, 6, 7, 4, 9, 10, 11, 8, 13, 14, 15, 12];
    // SAFETY: 16 bytes can be read there.
    [vreinterpretq_u32_u8(unsafe { vld1q_u8(MASK.as_ptr()) }); 2]
}

/// Rotates every word to the right by `R` bits, which is to the left by `L`.
#[inline]
#[target_feature(enable = "neon")]
fn ror<const R: i32, const L: i32>(x: uint32x4_t, by: &[uint32x4_t; 2]) -> uint32x4_t {
    const { assert!(R + L == 32) };
    match R {
        16 => vreinterpretq_u32_u16(vrev32q_u16(vreinterpretq_u16_u32(x))),
        8 => vreinterpretq_u32_u8(vqtbl1q_u8(
            vreinterpretq_u8_u32(x),
            vreinterpretq_u8_u32(by[0]),
        )),
        // The one half by a shift, and the other put into its place.
        _ => vsriq_n_u32::<R>(vshlq_n_u32::<L>(x), x),
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn from(words: [u32; 4]) -> uint32x4_t {
    // SAFETY: 16 bytes can be read there.
    unsafe { vld1q_u32(words.as_ptr()) }
}

/// Rows and columns exchanged.
#[inline]
#[target_feature(enable = "neon")]
fn transpose([a, b, c, d]: [uint32x4_t; 4]) -> [uint32x4_t; 4] {
    let (even_ab, odd_ab) = (vtrn1q_u32(a, b), vtrn2q_u32(a, b));
    let (even_cd, odd_cd) = (vtrn1q_u32(c, d), vtrn2q_u32(c, d));
    let low = |x, y| {
        vreinterpretq_u32_u64(vtrn1q_u64(
            vreinterpretq_u64_u32(x),
            vreinterpretq_u64_u32(y),
        ))
    };
    let high = |x, y| {
        vreinterpretq_u32_u64(vtrn2q_u64(
            vreinterpretq_u64_u32(x),
            vreinterpretq_u64_u32(y),
        ))
    };
    [
        low(even_ab, even_cd),
        low(odd_ab, odd_cd),
        high(even_ab, even_cd),
        high(odd_ab, odd_cd),
    ]
}

#[inline]
#[target_feature(enable = "neon")]
fn blocks(blocks: [&[u8; BLOCK_LEN]; 4]) -> [uint32x4_t; 16] {
    let mut m = [vdupq_n_u32(0); 16];
    for (q, m) in m.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let mut rows = *m;
        for (row, block) in rows.iter_mut().zip(blocks) {
            let quarter = &block.as_chunks::<16>().0[q];
            // SAFETY: 16 bytes can be read there.
            *row = vreinterpretq_u32_u8(unsafe { vld1q_u8(quarter.as_ptr()) });
        }
        *m = transpose(rows);
    }
    m
}

/// The chaining value of every lane, from a vector for each of its words, as many as `out`
/// has room for.
#[inline]
#[target_feature(enable = "neon")]
fn split(h: &[uint32x4_t; 8], out: &mut [Cv]) {
    let first = transpose([h[0], h[1], h[2], h[3]]);
    let second = transpose([h[4], h[5], h[6], h[7]]);
    for (out, (first, second)) in out.iter_mut().zip(first.into_iter().zip(second)) {
        let (low, high) = out.split_at_mut(16);
        // SAFETY: each half has room for 16 bytes.
        unsafe {
            vst1q_u8(low.as_mut_ptr(), vreinterpretq_u8_u32(first));
            vst1q_u8(high.as_mut_ptr(), vreinterpretq_u8_u32(second));
        }
    }
}
