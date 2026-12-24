//! The BLAKE3 compression function on 128-bit vectors, for x86_64 with AVX.
//!
//! The 4 x 4 state is held as four row vectors, so one `G` works on all four
//! columns, and after rotating three of the rows against the fourth on all four
//! diagonals. The message words are brought into place by shuffles instead of
//! by index: each round applies the same permutation to the order of the round
//! before, so the message stays in four registers and nothing is spilled.
//!
//! None of it needs more than SSE4.1. It is compiled for AVX because the
//! three-operand encoding saves the register copies: an eighth of all the
//! instructions, and every x86_64 server CPU since 2011 has it. (Any other gets
//! the scalar code.)
//!
//! The arrangement (which row stays put, which shuffles make up the
//! permutation) is that of the BLAKE3 team's `rust_sse41.rs` (CC0 / Apache-2.0),
//! after Samuel Neves' BLAKE2 code.

use super::{compress_blocks_scalar, compress_xof_scalar, Block, Words, IV};
use core::arch::x86_64::*;
use std::sync::atomic::{AtomicU8, Ordering};

/// 0: not known yet; 1: the scalar code; 2: this code.
static CHOICE: AtomicU8 = AtomicU8::new(0);

/// Whether to use this module: the CPU has AVX and, checked once per
/// process, this code computes on it what the scalar code computes.
#[inline]
pub(super) fn usable() -> bool {
    match CHOICE.load(Ordering::Relaxed) {
        0 => choose(),
        choice => choice == 2,
    }
}

#[cold]
fn choose() -> bool {
    let ok = std::arch::is_x86_feature_detected!("avx") && {
        // SAFETY: AVX has just been detected.
        unsafe { self_test() }
    };
    // Two threads may get here at once; both find the same answer.
    CHOICE.store(1 + u8::from(ok), Ordering::Relaxed);
    ok
}

/// Two blocks and an extended output, against the scalar code.
///
/// # Safety
///
/// The CPU must support AVX.
unsafe fn self_test() -> bool {
    let blocks: [Block; 2] =
        core::array::from_fn(|b| core::array::from_fn(|i| (i * 37 + b * 101 + 11) as u8));
    let (counter, len, flags, first) = (0x0123_4567_89AB_CDEF, 61, 0x52, 1);
    let (mut got, mut want) = (IV, IV);
    let (mut got_out, mut want_out) = ([0u8; 64], [0u8; 64]);
    // SAFETY: the caller guarantees AVX.
    unsafe {
        compress_blocks(&mut got, &blocks, counter, len, flags, first);
        compress_xof(&got, &blocks[0], counter, len, flags, &mut got_out);
    }
    compress_blocks_scalar(&mut want, &blocks, counter, len, flags, first);
    compress_xof_scalar(&want, &blocks[0], counter, len, flags, &mut want_out);
    got == want && got_out == want_out
}

/// The state's rows.
type Rows = [__m128i; 4];

/// Lane order for `_mm_shuffle_epi32` / `_mm_shuffle_ps`: result lane 0 first.
const fn lanes(a: i32, b: i32, c: i32, d: i32) -> i32 {
    a | b << 2 | c << 4 | d << 6
}

/// `x` rotated right by `R` bits in each lane; `L` is `32 - R`. (The compiler
/// makes one byte shuffle of it where `R` is 16 or 8.)
#[inline]
#[target_feature(enable = "avx")]
fn rotate<const R: i32, const L: i32>(x: __m128i) -> __m128i {
    const { assert!(R + L == 32) }
    _mm_or_si128(_mm_srli_epi32::<R>(x), _mm_slli_epi32::<L>(x))
}

/// Lanes `I` of two vectors: two from `a`, then two from `b`.
#[inline]
#[target_feature(enable = "avx")]
fn pick<const I: i32>(a: __m128i, b: __m128i) -> __m128i {
    _mm_castps_si128(_mm_shuffle_ps::<I>(_mm_castsi128_ps(a), _mm_castsi128_ps(b)))
}

/// Half of `G` on all four columns: the first half with rotations 16 and 12,
/// the second with 8 and 7.
#[inline]
#[target_feature(enable = "avx")]
fn half_g<const D: i32, const DL: i32, const B: i32, const BL: i32>(s: &mut Rows, m: __m128i) {
    s[0] = _mm_add_epi32(_mm_add_epi32(s[0], m), s[1]);
    s[3] = rotate::<D, DL>(_mm_xor_si128(s[3], s[0]));
    s[2] = _mm_add_epi32(s[2], s[3]);
    s[1] = rotate::<B, BL>(_mm_xor_si128(s[1], s[2]));
}

/// One round on the message words in `m`, which are already in this round's
/// order: `m[0]` and `m[1]` for the columns, `m[2]` and `m[3]` for the
/// diagonals (turned by one lane, because row 1 is the one that stays put).
#[inline]
#[target_feature(enable = "avx")]
fn round(s: &mut Rows, m: &Rows) {
    half_g::<16, 16, 12, 20>(s, m[0]);
    half_g::<8, 24, 7, 25>(s, m[1]);
    s[0] = _mm_shuffle_epi32::<{ lanes(3, 0, 1, 2) }>(s[0]);
    s[3] = _mm_shuffle_epi32::<{ lanes(2, 3, 0, 1) }>(s[3]);
    s[2] = _mm_shuffle_epi32::<{ lanes(1, 2, 3, 0) }>(s[2]);
    half_g::<16, 16, 12, 20>(s, m[2]);
    half_g::<8, 24, 7, 25>(s, m[3]);
    s[0] = _mm_shuffle_epi32::<{ lanes(1, 2, 3, 0) }>(s[0]);
    s[3] = _mm_shuffle_epi32::<{ lanes(2, 3, 0, 1) }>(s[3]);
    s[2] = _mm_shuffle_epi32::<{ lanes(3, 0, 1, 2) }>(s[2]);
}

/// The message in the order of the next round.
#[inline]
#[target_feature(enable = "avx")]
fn permute(m: &Rows) -> Rows {
    let a = pick::<{ lanes(2, 1, 1, 3) }>(m[0], m[1]);
    let b = pick::<{ lanes(2, 2, 3, 3) }>(m[2], m[3]);
    let c = _mm_unpacklo_epi64(m[3], m[1]);
    let d = _mm_unpacklo_epi32(m[2], _mm_unpackhi_epi32(m[1], m[3]));
    [
        _mm_shuffle_epi32::<{ lanes(1, 2, 3, 0) }>(a),
        _mm_blend_epi16::<0xCC>(_mm_shuffle_epi32::<{ lanes(3, 3, 0, 0) }>(m[0]), b),
        _mm_shuffle_epi32::<{ lanes(0, 2, 3, 1) }>(_mm_blend_epi16::<0xC0>(c, m[2])),
        _mm_shuffle_epi32::<{ lanes(2, 3, 1, 0) }>(d),
    ]
}

/// The seven rounds; the caller folds the halves of the state together.
#[inline]
#[target_feature(enable = "avx")]
fn rounds(cv: &[__m128i; 2], block: &Block, counter: u64, block_len: u32, flags: u32) -> Rows {
    let (parts, _) = block.as_chunks::<16>();
    let word = |i: usize| load(&parts[i]);
    let (m0, m1, m2, m3) = (word(0), word(1), word(2), word(3));
    let mut m = [
        pick::<{ lanes(0, 2, 0, 2) }>(m0, m1),
        pick::<{ lanes(1, 3, 1, 3) }>(m0, m1),
        _mm_shuffle_epi32::<{ lanes(3, 0, 1, 2) }>(pick::<{ lanes(0, 2, 0, 2) }>(m2, m3)),
        _mm_shuffle_epi32::<{ lanes(3, 0, 1, 2) }>(pick::<{ lanes(1, 3, 1, 3) }>(m2, m3)),
    ];
    let mut s = [
        cv[0],
        cv[1],
        _mm_setr_epi32(IV[0] as i32, IV[1] as i32, IV[2] as i32, IV[3] as i32),
        _mm_setr_epi32(
            counter as i32,
            (counter >> 32) as i32,
            block_len as i32,
            flags as i32,
        ),
    ];
    round(&mut s, &m);
    for _ in 1..7 {
        m = permute(&m);
        round(&mut s, &m);
    }
    s
}

#[inline]
#[target_feature(enable = "avx")]
fn load(bytes: &[u8; 16]) -> __m128i {
    // SAFETY: reads the 16 bytes of `bytes`; any alignment.
    unsafe { _mm_loadu_si128(bytes.as_ptr().cast()) }
}

#[inline]
#[target_feature(enable = "avx")]
fn load_words(cv: &Words) -> [__m128i; 2] {
    // SAFETY: reads words 0..4 and 4..8 of `cv`; any alignment.
    unsafe {
        [
            _mm_loadu_si128(cv.as_ptr().cast()),
            _mm_loadu_si128(cv.as_ptr().add(4).cast()),
        ]
    }
}

/// See [`super::compress_blocks`]. The chaining value stays in registers from
/// block to block.
#[target_feature(enable = "avx")]
pub(super) fn compress_blocks(
    cv: &mut Words,
    blocks: &[Block],
    counter: u64,
    block_len: u32,
    flags: u32,
    mut first: u32,
) {
    let mut h = load_words(cv);
    for block in blocks {
        let s = rounds(&h, block, counter, block_len, flags | first);
        h = [_mm_xor_si128(s[0], s[2]), _mm_xor_si128(s[1], s[3])];
        first = 0;
    }
    // SAFETY: writes words 0..4 and 4..8 of `cv`; any alignment.
    unsafe {
        _mm_storeu_si128(cv.as_mut_ptr().cast(), h[0]);
        _mm_storeu_si128(cv.as_mut_ptr().add(4).cast(), h[1]);
    }
}

/// See [`super::compress_xof`].
#[target_feature(enable = "avx")]
pub(super) fn compress_xof(
    cv: &Words,
    block: &Block,
    counter: u64,
    block_len: u32,
    flags: u32,
    out: &mut Block,
) {
    let h = load_words(cv);
    let s = rounds(&h, block, counter, block_len, flags);
    let words = [
        _mm_xor_si128(s[0], s[2]),
        _mm_xor_si128(s[1], s[3]),
        _mm_xor_si128(s[2], h[0]),
        _mm_xor_si128(s[3], h[1]),
    ];
    let (parts, _) = out.as_chunks_mut::<16>();
    for (part, word) in parts.iter_mut().zip(words) {
        // SAFETY: writes the 16 bytes of `part`; any alignment.
        unsafe { _mm_storeu_si128(part.as_mut_ptr().cast(), word) };
    }
}
