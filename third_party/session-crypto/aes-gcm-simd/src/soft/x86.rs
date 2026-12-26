//! The kernels without AES instructions for x86-64 processors that have more than
//! SSE2: the bitsliced AES of `aes.rs` on SSSE3 or AVX2 registers, and GHASH
//! with the integer products of `ghash.rs` on four lanes (AVX2), or with
//! `PCLMULQDQ` where the processor has that but no AES instructions (as some
//! virtual machines, and Intel's Pentium and Celeron of 2010 to 2017).
//!
//! Each kernel is one [`Engine`](super::Engine): its AES of 16 or 8 blocks and its
//! product of a group of blocks are functions of their own, compiled with the
//! kernel's features, and the rest of a call, which uses no instruction beyond
//! SSE2, is `super::seal` and `super::open`.

use super::aes::{self, avx2::W, ssse3, Native, RoundKeys};
use super::ghash::{
    self, first_entry, halves, reduce, reduce_halves, reduce_sums, Lanes, Powers, Sums,
};
use super::{single, Engine};
use core::arch::x86_64::*;
use core::ops::{BitAnd, BitOr, BitXor};

/// Four lanes of 64 bits in an AVX2 register, for the products of `ghash.rs`.
///
/// Private to this module: every function here that makes or uses one is
/// compiled with AVX2 or inlined only into such a function.
#[derive(Clone, Copy)]
struct Quad(__m256i);

impl BitXor for Quad {
    type Output = Self;
    #[inline(always)]
    fn bitxor(self, o: Self) -> Self {
        // SAFETY: AVX2, which every user of this type has (see `Quad`).
        unsafe { Quad(_mm256_xor_si256(self.0, o.0)) }
    }
}

impl BitAnd for Quad {
    type Output = Self;
    #[inline(always)]
    fn bitand(self, o: Self) -> Self {
        // SAFETY: as above.
        unsafe { Quad(_mm256_and_si256(self.0, o.0)) }
    }
}

impl BitOr for Quad {
    type Output = Self;
    #[inline(always)]
    fn bitor(self, o: Self) -> Self {
        // SAFETY: as above.
        unsafe { Quad(_mm256_or_si256(self.0, o.0)) }
    }
}

impl Lanes for Quad {
    #[inline(always)]
    fn splat(a: u64) -> Self {
        // SAFETY: as above.
        unsafe { Quad(_mm256_set1_epi64x(a as i64)) }
    }
    #[inline(always)]
    fn mul(self, o: Self) -> Self {
        // SAFETY: as above.
        unsafe { Quad(_mm256_mul_epu32(self.0, o.0)) }
    }
    #[inline(always)]
    fn up(self) -> Self {
        // SAFETY: as above.
        unsafe { Quad(_mm256_slli_epi64::<32>(self.0)) }
    }
    #[inline(always)]
    fn down(self) -> Self {
        // SAFETY: as above.
        unsafe { Quad(_mm256_srli_epi64::<32>(self.0)) }
    }
    #[inline(always)]
    fn fold(self) -> u64 {
        // SAFETY: as above.
        unsafe {
            let x = _mm_xor_si128(
                _mm256_castsi256_si128(self.0),
                _mm256_extracti128_si256::<1>(self.0),
            );
            _mm_cvtsi128_si64(_mm_xor_si128(x, _mm_unpackhi_epi64(x, x))) as u64
        }
    }
}

/// 32 bytes aligned to 32. One on the stack of a function makes the compiler
/// align that function's frame to 32 bytes, and with it the places to which it
/// moves 256-bit values for want of registers. Rust aligns a frame to 16 bytes
/// only, and a 256-bit value there could lie across two pages: at those positions
/// of the caller's stack every call would take longer (see `accel/gcm.rs`, "What
/// may go to the stack"). `scripts/stack_moves.sh` looks at the instructions.
#[repr(C, align(32))]
struct Aligned([u8; 32]);

/// Makes the frame of the function that calls it aligned to 32 bytes: see
/// [`Aligned`].
#[inline(always)]
fn align_frame() {
    let mut aligned = Aligned([0; 32]);
    core::hint::black_box(&mut aligned);
}

/// `v` as a little-endian number.
#[inline(always)]
fn wide(v: __m128i) -> u128 {
    // SAFETY: SSE2, which every x86-64 processor has.
    unsafe {
        let low = _mm_cvtsi128_si64(v) as u64;
        let high = _mm_cvtsi128_si64(_mm_unpackhi_epi64(v, v)) as u64;
        u128::from(high) << 64 | u128::from(low)
    }
}

/// `PSHUFB` index that reverses the bytes of each half of a block: a block is then
/// the high and the low half of `phi` (see `ghash.rs`), in that order.
const HALVES: [u8; 16] = [7, 6, 5, 4, 3, 2, 1, 0, 15, 14, 13, 12, 11, 10, 9, 8];

/// `PSHUFB` index that reverses all 16 bytes: a block is then `phi` as a
/// little-endian number.
const REVERSED: [u8; 16] = [15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0];

/// [`ghash::group`] four blocks at a time: the first `count` blocks, `1 <= count
/// <= 8`, absorbed into `y`. If they are not a multiple of four, blocks of zeroes
/// come first, with the powers before those of the group, which the table has.
///
/// # Safety
///
/// AVX2.
#[inline(always)]
unsafe fn group_quad(powers: &Powers, y: u128, blocks: &[[u8; 16]; 8], count: usize) -> u128 {
    debug_assert!((1..=8).contains(&count));
    let pad = count.wrapping_neg() & 3;
    let lanes = count + pad;
    // SAFETY: the caller's AVX2. Block `j - pad` is read for lane `j >= pad`, which
    // is below `count`; the powers are read at `8 - lanes + 4g ..` plus four, at
    // most 8.
    unsafe {
        let halves = _mm256_broadcastsi128_si256(_mm_loadu_si128(HALVES.as_ptr().cast()));
        let block = |j: usize| {
            if j < pad {
                _mm_setzero_si128()
            } else {
                _mm_loadu_si128(blocks[j - pad].as_ptr().cast())
            }
        };
        let mut sums = [Sums::<Quad>::new(); 3];
        // (Not with `step_by`, which divides by its step.)
        let mut g = 0;
        while g < lanes {
            // Lanes g, g + 2 in one register and g + 1, g + 3 in the other, so that
            // the unpacking below puts them in order.
            let a = _mm256_shuffle_epi8(_mm256_set_m128i(block(g + 2), block(g)), halves);
            let b = _mm256_shuffle_epi8(_mm256_set_m128i(block(g + 3), block(g + 1)), halves);
            let mut lo = _mm256_unpackhi_epi64(a, b);
            let mut hi = _mm256_unpacklo_epi64(a, b);
            if g == 0 {
                // The state goes into the first block of the group, lane `pad`.
                let mut l = [0u64; 4];
                let mut h = [0u64; 4];
                l[pad] = y as u64;
                h[pad] = (y >> 64) as u64;
                lo = _mm256_xor_si256(lo, _mm256_loadu_si256(l.as_ptr().cast()));
                hi = _mm256_xor_si256(hi, _mm256_loadu_si256(h.as_ptr().cast()));
            }
            let at = 8 - lanes + g;
            let power =
                |half: usize| Quad(_mm256_loadu_si256(powers.0[half][at..].as_ptr().cast()));
            sums[0].add(Quad(lo), power(0));
            sums[1].add(Quad(hi), power(1));
            sums[2].add(Quad(_mm256_xor_si256(lo, hi)), power(2));
            g += 4;
        }
        reduce_sums(&sums)
    }
}

/// [`ghash::group`] with `PCLMULQDQ`: Karatsuba's three products of each block with
/// the halves of its power, summed, and one reduction.
///
/// # Safety
///
/// SSSE3 and PCLMULQDQ.
#[inline(always)]
unsafe fn group_clmul(powers: &Powers, y: u128, blocks: &[[u8; 16]; 8], count: usize) -> u128 {
    debug_assert!((1..=8).contains(&count));
    // SAFETY: the caller's features; block `i < count` is read, and the powers at
    // `8 - count + i`, which is below 8.
    unsafe {
        let reversed = _mm_loadu_si128(REVERSED.as_ptr().cast());
        let (mut lo, mut mid, mut hi) = (
            _mm_setzero_si128(),
            _mm_setzero_si128(),
            _mm_setzero_si128(),
        );
        for (i, block) in blocks.iter().enumerate().take(count) {
            let mut x = _mm_shuffle_epi8(_mm_loadu_si128(block.as_ptr().cast()), reversed);
            if i == 0 {
                x = _mm_xor_si128(x, _mm_set_epi64x((y >> 64) as i64, y as i64));
            }
            let at = 8 - count + i;
            let half = |h: usize| _mm_loadl_epi64((&raw const powers.0[h][at]).cast());
            lo = _mm_xor_si128(lo, _mm_clmulepi64_si128::<0x00>(x, half(0)));
            hi = _mm_xor_si128(hi, _mm_clmulepi64_si128::<0x01>(x, half(1)));
            let both = _mm_xor_si128(x, _mm_shuffle_epi32::<0x4E>(x));
            mid = _mm_xor_si128(mid, _mm_clmulepi64_si128::<0x00>(both, half(2)));
        }
        reduce_halves(wide(lo), wide(mid), wide(hi))
    }
}

/// The reduced product of two entries of the table, `a * b * y^-128`, with
/// `PCLMULQDQ`: the entry of the summed exponent.
///
/// # Safety
///
/// PCLMULQDQ.
#[inline(always)]
unsafe fn product_clmul(a: u128, b: u128) -> u128 {
    // SAFETY: the caller's PCLMULQDQ; SSE2.
    unsafe {
        let v = |x: u128| _mm_set_epi64x((x >> 64) as i64, x as i64);
        let (a, b) = (v(a), v(b));
        let sum = |x: __m128i| _mm_xor_si128(x, _mm_shuffle_epi32::<0x4E>(x));
        let lo = _mm_clmulepi64_si128::<0x00>(a, b);
        let hi = _mm_clmulepi64_si128::<0x11>(a, b);
        let mid = _mm_clmulepi64_si128::<0x00>(sum(a), sum(b));
        reduce_halves(wide(lo), wide(mid), wide(hi))
    }
}

/// [`ghash::square`] with `PCLMULQDQ`: the products of the halves with themselves.
///
/// # Safety
///
/// PCLMULQDQ.
#[inline(always)]
unsafe fn square_clmul(a: u128) -> u128 {
    // SAFETY: the caller's PCLMULQDQ; SSE2.
    unsafe {
        let a = _mm_set_epi64x((a >> 64) as i64, a as i64);
        reduce(
            wide(_mm_clmulepi64_si128::<0x11>(a, a)),
            wide(_mm_clmulepi64_si128::<0x00>(a, a)),
        )
    }
}

/// [`ghash::square`] with `PSHUFB`: the bits of each half of a byte set apart by a
/// table of 16 bytes, which is a register.
///
/// # Safety
///
/// SSSE3.
#[inline(always)]
unsafe fn square_shuffle(a: u128) -> u128 {
    // SAFETY: the caller's SSSE3; the load is of 16 bytes.
    unsafe {
        const APART: [u8; 16] = [
            0x00, 0x01, 0x04, 0x05, 0x10, 0x11, 0x14, 0x15, 0x40, 0x41, 0x44, 0x45, 0x50, 0x51,
            0x54, 0x55,
        ];
        let table = _mm_loadu_si128(APART.as_ptr().cast());
        let nibble = _mm_set1_epi8(0x0F);
        let a = _mm_set_epi64x((a >> 64) as i64, a as i64);
        let low = _mm_shuffle_epi8(table, _mm_and_si128(a, nibble));
        let high = _mm_shuffle_epi8(table, _mm_and_si128(_mm_srli_epi16::<4>(a), nibble));
        reduce(
            wide(_mm_unpackhi_epi8(low, high)),
            wide(_mm_unpacklo_epi8(low, high)),
        )
    }
}

/// `Powers::fill` with `PCLMULQDQ`: four squares and three products.
///
/// # Safety
///
/// PCLMULQDQ.
#[inline(always)]
unsafe fn powers_clmul(powers: &mut Powers, h: u128) {
    // SAFETY: the caller's PCLMULQDQ.
    unsafe {
        let one = first_entry(h);
        let two = square_clmul(one);
        let three = product_clmul(one, two);
        let four = square_clmul(two);
        let five = product_clmul(one, four);
        let six = square_clmul(three);
        let seven = product_clmul(three, four);
        powers.set_all([one, two, three, four, five, six, seven, square_clmul(four)]);
    }
}

/// Four carry-less products of 64 by 64 bits.
///
/// # Safety
///
/// AVX2.
#[inline(always)]
unsafe fn products_quad(x: [u64; 4], y: [u64; 4]) -> [u128; 4] {
    #[repr(C, align(32))]
    struct Four([u64; 4]);
    let (x, y) = (Four(x), Four(y));
    let (mut lo, mut hi) = (Four([0; 4]), Four([0; 4]));
    // SAFETY: the caller's AVX2; loads and stores are of 32 bytes that are aligned to
    // 32.
    unsafe {
        let x = Quad(_mm256_load_si256(x.0.as_ptr().cast()));
        let y = Quad(_mm256_load_si256(y.0.as_ptr().cast()));
        let mut sums = Sums::<Quad>::new();
        sums.add(x, y);
        let (l, h) = sums.halves();
        _mm256_store_si256(lo.0.as_mut_ptr().cast(), l.0);
        _mm256_store_si256(hi.0.as_mut_ptr().cast(), h.0);
    }
    core::array::from_fn(|i| u128::from(hi.0[i]) << 64 | u128::from(lo.0[i]))
}

/// `Powers::fill` on four lanes (AVX2): four squares, and the nine 64-bit products
/// of Karatsuba for `H^3`, `H^5` and `H^7` in three registers.
///
/// # Safety
///
/// AVX2.
#[inline(always)]
unsafe fn powers_quad(powers: &mut Powers, h: u128) {
    // SAFETY: the caller's AVX2, which no processor has without SSSE3.
    unsafe {
        let one = first_entry(h);
        let two = square_shuffle(one);
        let four = square_shuffle(two);
        let ([a, b, c], h2, h4) = (halves(one), halves(two), halves(four));
        // `H^3 = H * H^2` and `H^5 = H * H^4`.
        let [lo3, hi3, mid3, lo5] = products_quad([a, b, c, a], [h2[0], h2[1], h2[2], h4[0]]);
        let [hi5, mid5, _, _] = products_quad([b, c, 0, 0], [h4[1], h4[2], 0, 0]);
        let three = reduce_halves(lo3, mid3, hi3);
        let five = reduce_halves(lo5, mid5, hi5);
        // `H^7 = H^3 * H^4`.
        let [a, b, c] = halves(three);
        let [lo, hi, mid, _] = products_quad([a, b, c, 0], [h4[0], h4[1], h4[2], 0]);
        let seven = reduce_halves(lo, mid, hi);
        let (six, eight) = (square_shuffle(three), square_shuffle(four));
        powers.set_all([one, two, three, four, five, six, seven, eight]);
    }
}

/// `Powers::fill` with the signature of `powers_clmul`.
///
/// # Safety
///
/// None.
#[inline(always)]
unsafe fn powers_integer(powers: &mut Powers, h: u128) {
    powers.fill(h);
}

/// [`ghash::group`] on two lanes (SSE2), with the signature of the others.
///
/// # Safety
///
/// None beyond the others': `1 <= count <= 8`, which is checked in a test build.
#[inline(always)]
unsafe fn group_pair(powers: &Powers, y: u128, blocks: &[[u8; 16]; 8], count: usize) -> u128 {
    ghash::group(powers, y, blocks, count)
}

/// Defines a kernel: its [`Engine`], the functions of it that use the kernel's
/// features, and its entry for the table. `stack` is how many bytes of the stack a
/// call overwrites before it returns (see `super::STACK`).
macro_rules! kernel {
    (
        $module:ident, $name:literal, [$($feature:tt),+],
        wide: $wide:ty, narrow: $narrow:ty, single: $single:ty,
        group: $group:path, powers: $powers:path,
        stack: $stack:literal
    ) => {
        pub(crate) mod $module {
            use super::*;
            use crate::kernel::{Imp, Nonce, Ops, Store};

            pub(crate) static KERNEL: Imp = Imp {
                name: $name,
                automatic: || true,
                supported: || $(std::arch::is_x86_feature_detected!($feature))&&+,
                ops: Ops {
                    setup: super::super::setup::<E>,
                    used: size_of::<super::super::KeyData>(),
                    seal,
                    open,
                    #[cfg(test)]
                    keystream: super::super::tests::keystream::<E>,
                },
            };

            /// The engine; its methods may only be called on a processor with
            /// the kernel's features.
            pub(crate) struct E;

            /// Never inlined, so that each has a frame of its own. The attribute is here, and
            /// not on the functions below: Rust 1.92 loses it next to `#[target_feature]`, and
            /// does inline those where the whole program is built for their instructions.
            impl Engine for E {
                const WIDE: bool = <$wide as aes::Plane>::BLOCKS == 16;
                #[inline(never)]
                unsafe fn wide(keys: &RoundKeys<Native>, blocks: &mut [[u8; 16]; 16]) {
                    // SAFETY: the caller's contract.
                    unsafe { wide(keys, blocks) }
                }
                #[inline(never)]
                unsafe fn narrow(keys: &RoundKeys<Native>, blocks: &mut [[u8; 16]; 8]) {
                    // SAFETY: the caller's contract.
                    unsafe { narrow(keys, blocks) }
                }
                #[inline(never)]
                unsafe fn group(
                    powers: &Powers,
                    y: u128,
                    blocks: &[[u8; 16]; 8],
                    count: usize,
                ) -> u128 {
                    // SAFETY: the caller's contract.
                    unsafe { group(powers, y, blocks, count) }
                }
                #[inline(never)]
                unsafe fn keys(key: &[u8; 32], expanded: &mut RoundKeys<Native>) -> [u8; 16] {
                    let mut round_keys = [[0u8; 16]; 15];
                    // SAFETY: the caller's contract.
                    let h = unsafe { first(key, &mut round_keys) };
                    aes::expand(&round_keys, expanded);
                    h
                }
                #[inline(never)]
                unsafe fn powers(powers: &mut Powers, h: u128) {
                    // SAFETY: the caller's contract.
                    unsafe { fill(powers, h) }
                }
            }

            /// # Safety
            ///
            /// The kernel's features.
            #[inline]
            $(#[target_feature(enable = $feature)])+
            unsafe fn first(key: &[u8; 32], round_keys: &mut [[u8; 16]; 15]) -> [u8; 16] {
                align_frame();
                // SAFETY: the features are enabled here.
                unsafe { single::keys_and_zero::<$single>(key, round_keys) }
            }

            /// # Safety
            ///
            /// The kernel's features.
            #[inline]
            $(#[target_feature(enable = $feature)])+
            unsafe fn fill(powers: &mut Powers, h: u128) {
                align_frame();
                // SAFETY: the features are enabled here.
                unsafe { $powers(powers, h) }
            }

            /// # Safety
            ///
            /// The kernel's features.
            #[inline]
            $(#[target_feature(enable = $feature)])+
            unsafe fn wide(keys: &RoundKeys<Native>, blocks: &mut [[u8; 16]; 16]) {
                if <$wide as aes::Plane>::BLOCKS == 16 {
                    align_frame();
                    // SAFETY: the features are enabled here.
                    unsafe { aes::encrypt::<$wide>(keys, blocks) }
                }
            }

            /// # Safety
            ///
            /// The kernel's features.
            #[inline]
            $(#[target_feature(enable = $feature)])+
            unsafe fn narrow(keys: &RoundKeys<Native>, blocks: &mut [[u8; 16]; 8]) {
                // SAFETY: the features are enabled here.
                unsafe { aes::encrypt::<$narrow>(keys, blocks) }
            }

            /// # Safety
            ///
            /// The kernel's features; `1 <= count <= 8`.
            #[inline]
            $(#[target_feature(enable = $feature)])+
            unsafe fn group(
                powers: &Powers,
                y: u128,
                blocks: &[[u8; 16]; 8],
                count: usize,
            ) -> u128 {
                align_frame();
                // SAFETY: the features are enabled here.
                unsafe { $group(powers, y, blocks, count) }
            }

            /// # Safety
            ///
            /// As `Ops::seal`, with a store that `setup` made, on a processor with
            /// the kernel's features.
            unsafe fn seal(
                store: &Store,
                nonce: Nonce,
                aad: &[u8],
                src: *const u8,
                dst: *mut u8,
                len: usize,
            ) -> [u8; 16] {
                // SAFETY: the caller's contract.
                unsafe { super::super::seal::<E, $stack>(store, nonce, aad, src, dst, len) }
            }

            /// # Safety
            ///
            /// As `Ops::open`, with a store that `setup` made, on a processor with
            /// the kernel's features.
            unsafe fn open(
                store: &Store,
                nonce: Nonce,
                aad: &[u8],
                src: *const u8,
                dst: *mut u8,
                len: usize,
                tag: &[u8; 16],
            ) -> bool {
                // SAFETY: the caller's contract.
                unsafe { super::super::open::<E, $stack>(store, nonce, aad, src, dst, len, tag) }
            }
        }
    };
}

kernel! {
    avx2_clmul, "bitsliced-avx2-pclmulqdq", ["avx2", "pclmulqdq"],
    wide: W, narrow: ssse3::V, single: single::x86::TwoRows,
    group: group_clmul, powers: powers_clmul,
    stack: 5120
}
kernel! {
    avx2_only, "bitsliced-avx2", ["avx2"],
    wide: W, narrow: ssse3::V, single: single::x86::TwoRows,
    group: group_quad, powers: powers_quad,
    stack: 5120
}
kernel! {
    ssse3_clmul, "bitsliced-ssse3-pclmulqdq", ["ssse3", "pclmulqdq"],
    wide: ssse3::V, narrow: ssse3::V, single: single::x86::OneRow,
    group: group_clmul, powers: powers_clmul,
    stack: 4096
}
kernel! {
    ssse3_only, "bitsliced-ssse3", ["ssse3"],
    wide: ssse3::V, narrow: ssse3::V, single: single::x86::OneRow,
    group: group_pair, powers: powers_integer,
    stack: 4096
}

/// The kernels of this module, in the order of preference.
pub(crate) static KERNELS: [&crate::kernel::Imp; 4] = [
    &avx2_clmul::KERNEL,
    &avx2_only::KERNEL,
    &ssse3_clmul::KERNEL,
    &ssse3_only::KERNEL,
];
