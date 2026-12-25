//! The BLAKE3 compression function on 128-bit vectors, for x86_64 with AVX, and on
//! two blocks at once on 256-bit vectors, with AVX2.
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
//! AVX2 does nearly everything to each half of a vector by itself, so that two blocks
//! that do not depend on each other take the same instructions, on wider registers, and
//! about the time of one. A new session has two such, its hello keys.
//!
//! The arrangement (which row stays put, which shuffles make up the
//! permutation) is that of the BLAKE3 team's `rust_sse41.rs` (CC0 / Apache-2.0),
//! after Samuel Neves' BLAKE2 code.

use super::{compress_blocks_scalar, compress_xof_scalar, Block, Words, IV, OUT_LEN};
use core::arch::x86_64::*;
use std::sync::atomic::{AtomicU8, Ordering};

/// 0: not known yet; 1: the scalar code; 2: this code; 3: also for two blocks at once.
static CHOICE: AtomicU8 = AtomicU8::new(0);

/// Whether to use this module: the CPU has AVX and, checked once per
/// process, this code computes on it what the scalar code computes.
#[inline]
pub(super) fn usable() -> bool {
    choice() >= 2
}

/// Whether to use [`compress_two`]: the same for AVX2.
#[inline]
pub(super) fn two_usable() -> bool {
    choice() == 3
}

#[inline]
fn choice() -> u8 {
    match CHOICE.load(Ordering::Relaxed) {
        0 => choose(),
        choice => choice,
    }
}

#[cold]
fn choose() -> u8 {
    use std::arch::is_x86_feature_detected as has;
    let one = has!("avx") && {
        // SAFETY: AVX has just been detected.
        unsafe { self_test() }
    };
    let two = one && has!("avx2") && {
        // SAFETY: AVX2 has just been detected.
        unsafe { self_test_of_two() }
    };
    let choice = 1 + u8::from(one) + u8::from(two);
    // Two threads may get here at once; both find the same answer.
    CHOICE.store(choice, Ordering::Relaxed);
    choice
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

/// Two different blocks, against the scalar code.
///
/// # Safety
///
/// The CPU must support AVX2.
unsafe fn self_test_of_two() -> bool {
    let blocks: [Block; 2] =
        core::array::from_fn(|b| core::array::from_fn(|i| (i * 41 + b * 97 + 5) as u8));
    let [mut a, mut b] = [[0; OUT_LEN]; 2];
    // SAFETY: the caller guarantees AVX2.
    unsafe { compress_two(&IV, [&blocks[0], &blocks[1]], 59, 0x4B, [&mut a, &mut b]) };
    let mut want = [[0u8; 64]; 2];
    for (block, want) in blocks.iter().zip(&mut want) {
        compress_xof_scalar(&IV, block, 0, 59, 0x4B, want);
    }
    a == want[0][..OUT_LEN] && b == want[1][..OUT_LEN]
}

/// Lane order for `_mm_shuffle_epi32` / `_mm_shuffle_ps`: result lane 0 first.
const fn lanes(a: i32, b: i32, c: i32, d: i32) -> i32 {
    a | b << 2 | c << 4 | d << 6
}

/// The rounds, for a vector of four words or of two times four. The instructions on the
/// left are named after those for four.
macro_rules! rounds_on {
    (
        $width:ident, $vector:ident, $feature:literal,
        $add:ident $xor:ident $or:ident $srli:ident $slli:ident
        $to_ps:ident $from_ps:ident $shuffle_ps:ident $shuffle:ident $blend:ident
        $unpacklo_epi64:ident $unpacklo_epi32:ident $unpackhi_epi32:ident
    ) => {
        mod $width {
            use super::*;

            /// The state's rows.
            pub(super) type Rows = [$vector; 4];

            /// `x` rotated right by `R` bits in each lane; `L` is `32 - R`. (The compiler
            /// makes one byte shuffle of it where `R` is 16 or 8.)
            #[inline]
            #[target_feature(enable = $feature)]
            fn rotate<const R: i32, const L: i32>(x: $vector) -> $vector {
                const { assert!(R + L == 32) }
                $or($srli::<R>(x), $slli::<L>(x))
            }

            /// Lanes `I` of two vectors: two from `a`, then two from `b`.
            #[inline]
            #[target_feature(enable = $feature)]
            fn pick<const I: i32>(a: $vector, b: $vector) -> $vector {
                $from_ps($shuffle_ps::<I>($to_ps(a), $to_ps(b)))
            }

            /// Half of `G` on all four columns: the first half with rotations 16 and 12,
            /// the second with 8 and 7.
            #[inline]
            #[target_feature(enable = $feature)]
            fn half_g<const D: i32, const DL: i32, const B: i32, const BL: i32>(
                s: &mut Rows,
                m: $vector,
            ) {
                s[0] = $add($add(s[0], m), s[1]);
                s[3] = rotate::<D, DL>($xor(s[3], s[0]));
                s[2] = $add(s[2], s[3]);
                s[1] = rotate::<B, BL>($xor(s[1], s[2]));
            }

            /// One round on the message words in `m`, which are already in this round's
            /// order: `m[0]` and `m[1]` for the columns, `m[2]` and `m[3]` for the
            /// diagonals (turned by one lane, because row 1 is the one that stays put).
            #[inline]
            #[target_feature(enable = $feature)]
            fn round(s: &mut Rows, m: &Rows) {
                half_g::<16, 16, 12, 20>(s, m[0]);
                half_g::<8, 24, 7, 25>(s, m[1]);
                s[0] = $shuffle::<{ lanes(3, 0, 1, 2) }>(s[0]);
                s[3] = $shuffle::<{ lanes(2, 3, 0, 1) }>(s[3]);
                s[2] = $shuffle::<{ lanes(1, 2, 3, 0) }>(s[2]);
                half_g::<16, 16, 12, 20>(s, m[2]);
                half_g::<8, 24, 7, 25>(s, m[3]);
                s[0] = $shuffle::<{ lanes(1, 2, 3, 0) }>(s[0]);
                s[3] = $shuffle::<{ lanes(2, 3, 0, 1) }>(s[3]);
                s[2] = $shuffle::<{ lanes(3, 0, 1, 2) }>(s[2]);
            }

            /// The message in the order of the next round.
            #[inline]
            #[target_feature(enable = $feature)]
            fn permute(m: &Rows) -> Rows {
                let a = pick::<{ lanes(2, 1, 1, 3) }>(m[0], m[1]);
                let b = pick::<{ lanes(2, 2, 3, 3) }>(m[2], m[3]);
                let c = $unpacklo_epi64(m[3], m[1]);
                let d = $unpacklo_epi32(m[2], $unpackhi_epi32(m[1], m[3]));
                [
                    $shuffle::<{ lanes(1, 2, 3, 0) }>(a),
                    $blend::<0xCC>($shuffle::<{ lanes(3, 3, 0, 0) }>(m[0]), b),
                    $shuffle::<{ lanes(0, 2, 3, 1) }>($blend::<0xC0>(c, m[2])),
                    $shuffle::<{ lanes(2, 3, 1, 0) }>(d),
                ]
            }

            /// The seven rounds on the message `w`, in the order in which it lies in memory;
            /// the caller folds the halves of the state together.
            #[inline]
            #[target_feature(enable = $feature)]
            pub(super) fn rounds(mut s: Rows, w: &Rows) -> Rows {
                let mut m = [
                    pick::<{ lanes(0, 2, 0, 2) }>(w[0], w[1]),
                    pick::<{ lanes(1, 3, 1, 3) }>(w[0], w[1]),
                    $shuffle::<{ lanes(3, 0, 1, 2) }>(pick::<{ lanes(0, 2, 0, 2) }>(w[2], w[3])),
                    $shuffle::<{ lanes(3, 0, 1, 2) }>(pick::<{ lanes(1, 3, 1, 3) }>(w[2], w[3])),
                ];
                round(&mut s, &m);
                for _ in 1..7 {
                    m = permute(&m);
                    round(&mut s, &m);
                }
                s
            }
        }
    };
}
rounds_on!(
    one, __m128i, "avx",
    _mm_add_epi32 _mm_xor_si128 _mm_or_si128 _mm_srli_epi32 _mm_slli_epi32
    _mm_castsi128_ps _mm_castps_si128 _mm_shuffle_ps _mm_shuffle_epi32 _mm_blend_epi16
    _mm_unpacklo_epi64 _mm_unpacklo_epi32 _mm_unpackhi_epi32
);
rounds_on!(
    two, __m256i, "avx2",
    _mm256_add_epi32 _mm256_xor_si256 _mm256_or_si256 _mm256_srli_epi32 _mm256_slli_epi32
    _mm256_castsi256_ps _mm256_castps_si256 _mm256_shuffle_ps _mm256_shuffle_epi32
    _mm256_blend_epi16 _mm256_unpacklo_epi64 _mm256_unpacklo_epi32 _mm256_unpackhi_epi32
);

/// The rows that a compression starts with, but for the chaining value.
#[inline]
#[target_feature(enable = "avx")]
fn lower_rows(counter: u64, block_len: u32, flags: u32) -> [__m128i; 2] {
    let (low, high) = (counter as i32, (counter >> 32) as i32);
    [
        _mm_setr_epi32(IV[0] as i32, IV[1] as i32, IV[2] as i32, IV[3] as i32),
        _mm_setr_epi32(low, high, block_len as i32, flags as i32),
    ]
}

#[inline]
#[target_feature(enable = "avx")]
fn load_block(block: &Block) -> one::Rows {
    let (parts, _) = block.as_chunks::<16>();
    [
        load(&parts[0]),
        load(&parts[1]),
        load(&parts[2]),
        load(&parts[3]),
    ]
}

/// The seven rounds; the caller folds the halves of the state together.
#[inline]
#[target_feature(enable = "avx")]
fn rounds(cv: &[__m128i; 2], block: &Block, counter: u64, block_len: u32, flags: u32) -> one::Rows {
    let [c, d] = lower_rows(counter, block_len, flags);
    one::rounds([cv[0], cv[1], c, d], &load_block(block))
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

/// The first 32 bytes that come of each of two blocks, both of `block_len` bytes of input,
/// with the same chaining value and flags and counter 0.
#[target_feature(enable = "avx2")]
pub(super) fn compress_two(
    cv: &Words,
    blocks: [&Block; 2],
    block_len: u32,
    flags: u32,
    out: [&mut [u8; OUT_LEN]; 2],
) {
    let [a, b] = load_words(cv);
    let [c, d] = lower_rows(0, block_len, flags);
    let [x, y] = [load_block(blocks[0]), load_block(blocks[1])];
    let both = _mm256_broadcastsi128_si256;
    let beside = _mm256_set_m128i;
    let w = [
        beside(y[0], x[0]),
        beside(y[1], x[1]),
        beside(y[2], x[2]),
        beside(y[3], x[3]),
    ];
    let s = two::rounds([both(a), both(b), both(c), both(d)], &w);
    let (ab, cd) = (_mm256_xor_si256(s[0], s[2]), _mm256_xor_si256(s[1], s[3]));
    let [first, second] = out;
    // SAFETY: each writes the 32 bytes of an array; any alignment.
    unsafe {
        let first = first.as_mut_ptr().cast();
        _mm256_storeu_si256(first, _mm256_permute2x128_si256::<0x20>(ab, cd));
        let second = second.as_mut_ptr().cast();
        _mm256_storeu_si256(second, _mm256_permute2x128_si256::<0x31>(ab, cd));
    }
}
