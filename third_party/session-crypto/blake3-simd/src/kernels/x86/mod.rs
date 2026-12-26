//! The kernels for x86-64.
//!
//! A chain of blocks is either in general registers, `scalar.rs`, or has the state as four
//! rows of four words in vectors, `rows.rs`. The same rows, with 2 or 4 chains side by side
//! in wider registers, take a few chunks; for many the state is turned round, a vector for
//! each word with one lane for each chunk, `columns.rs`.

use super::{clear, Flags, Lanes};
use crate::{Cv, BLOCK_LEN};
use core::arch::x86_64::{
    __m128i, _mm_cvtsi64_si128, _mm_loadu_si128, _mm_set_epi64x, _mm_setzero_si128,
};
use core::mem::MaybeUninit;

mod columns;
mod rows;
mod scalar;

/// See [`super::Kernel::wipe_stack`].
#[inline]
#[target_feature(enable = "avx2")]
fn wipe_by_ymm() {
    super::wipe_below();
}
/// The same.
#[inline]
#[target_feature(enable = "avx512f")]
fn wipe_by_zmm() {
    super::wipe_below();
}

frames! {
    chain_scalar(cv: &Cv, input: &[u8], counter: u64, flags: Flags, out: *mut u8) = scalar::chain;
    chain_sse41(cv: &Cv, input: &[u8], counter: u64, flags: Flags, out: *mut u8)
        = rows::chain_sse41;
    chain_avx512(cv: &Cv, input: &[u8], counter: u64, flags: Flags, out: *mut u8)
        = rows::chain_avx512;
    two_blocks_avx2(key: &Cv, blocks: [&[u8; BLOCK_LEN]; 2], flags: Flags, out: [&mut Cv; 2])
        = rows::two_blocks_avx2;
    two_blocks_avx512(key: &Cv, blocks: [&[u8; BLOCK_LEN]; 2], flags: Flags, out: [&mut Cv; 2])
        = rows::two_blocks_avx512;
    few_avx2<S>(lanes: &Lanes, out: &mut [Cv]) = rows::few_avx2::<S>;
    few_avx512<S>(lanes: &Lanes, out: &mut [Cv]) = rows::few_avx512::<S>;
    four(lanes: &Lanes, out: &mut [Cv]) = columns::four;
    eight(lanes: &Lanes, out: &mut [Cv]) = columns::eight;
    sixteen(lanes: &Lanes, out: &mut [Cv]) = columns::sixteen;
    wipe_stack_by_ymm() = wipe_by_ymm;
    wipe_stack_by_zmm() = wipe_by_zmm;
}

/// The masks with which `pshufb` rotates each word right by 16 and by 8 bits.
///
/// They are read in such a way that the compiler does not know what they are. If it does, it
/// takes `pshufb(a ^ d)` apart into `pshufb(a) ^ pshufb(d)`, which is twice the work.
#[repr(align(16))]
struct Rotations([[u8; 16]; 2]);
static ROTATIONS: Rotations = Rotations([
    [2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13],
    [1, 2, 3, 0, 5, 6, 7, 4, 9, 10, 11, 8, 13, 14, 15, 12],
]);

#[inline]
#[target_feature(enable = "sse2")]
fn rotations() -> [__m128i; 2] {
    let at = (&raw const ROTATIONS.0).cast::<__m128i>();
    // SAFETY: it is 32 bytes and aligned to 16.
    unsafe { [at.read_volatile(), at.add(1).read_volatile()] }
}

/// The 16 bytes at `at`.
#[inline]
#[target_feature(enable = "sse2")]
fn load(bytes: &[u8; 16]) -> __m128i {
    // SAFETY: 16 bytes can be read there.
    unsafe { _mm_loadu_si128(bytes.as_ptr().cast()) }
}

/// A block, or a chaining value, or both halves of an output.
#[inline(always)]
fn quarters<const N: usize>(bytes: &[u8]) -> &[[u8; 16]; N] {
    let (parts, _) = bytes.as_chunks::<16>();
    parts.first_chunk().expect("long enough")
}

/// Room for the last block of a chain, if it is not a whole one.
#[repr(align(16))]
struct Tail(MaybeUninit<[__m128i; 4]>);

impl Tail {
    /// What is behind the whole blocks of `input`, with zeroes up to a whole block; that is
    /// all zeroes if `input` is empty. If nothing is behind them, what is returned must not be
    /// needed: it is some other block.
    #[inline(always)]
    fn of<'a>(&'a mut self, input: &'a [u8]) -> &'a [u8; BLOCK_LEN] {
        let (blocks, rest) = input.as_chunks::<BLOCK_LEN>();
        match blocks {
            [block, ..] if rest.is_empty() => block,
            _ => {
                // SAFETY: every x86-64 processor has SSE2.
                unsafe { pad(rest, &mut self.0) };
                // SAFETY: it has just been written, and is as long as a block.
                unsafe { &*self.0.as_ptr().cast() }
            }
        }
    }
}

/// Fewer bytes than a block has, and zeroes.
///
/// They are read as numbers of eight bytes, the last two of which overlap. To copy them to
/// a block of zeroes first would be simpler, but the words would then be read before the
/// copy of their halves has reached the cache, for which the processor has to wait. It is
/// not part of the kernels, which have better uses for their registers.
#[inline(never)]
#[target_feature(enable = "sse2")]
fn pad(bytes: &[u8], block: &mut MaybeUninit<[__m128i; 4]>) {
    let (whole, rest) = bytes.as_chunks::<16>();
    let (rest, zero) = (short(rest), _mm_setzero_si128());
    block.write(match whole {
        [] => [rest, zero, zero, zero],
        [a] => [load(a), rest, zero, zero],
        [a, b] => [load(a), load(b), rest, zero],
        [a, b, c, ..] => [load(a), load(b), load(c), rest],
    });
}

/// At most 15 bytes, and zeroes.
#[inline]
#[target_feature(enable = "sse2")]
fn short(bytes: &[u8]) -> __m128i {
    let n = bytes.len();
    if let (Some(first), Some(last)) = (bytes.first_chunk(), bytes.last_chunk()) {
        // 8 to 15: the last eight bytes without those that are in the first.
        let above = u64::from_le_bytes(*last) as u128 >> (8 * (16 - n));
        return _mm_set_epi64x(above as i64, i64::from_le_bytes(*first));
    }
    let low = if let (Some(first), Some(last)) = (bytes.first_chunk(), bytes.last_chunk()) {
        // 4 to 7.
        u64::from(u32::from_le_bytes(*first))
            | u64::from(u32::from_le_bytes(*last)) << (8 * (n - 4))
    } else if n == 0 {
        0
    } else {
        // 1 to 3: the first, the middle and the last, which may be the same.
        u64::from(bytes[0])
            | u64::from(bytes[n / 2]) << (8 * (n / 2))
            | u64::from(bytes[n - 1]) << (8 * (n - 1))
    };
    _mm_cvtsi64_si128(low as i64)
}

/// The last row of the state before the first round.
#[inline]
#[target_feature(enable = "sse2")]
fn last_row(counter: u64, len: u32, flags: u32) -> __m128i {
    _mm_set_epi64x(
        (u64::from(len) | u64::from(flags) << 32) as i64,
        counter as i64,
    )
}
