//! Kernels for x86-64: AVX2, and AVX-512 F with VL.

use super::AnyBits;
use core::arch::x86_64::{__m128i, __m256i, __m512i};

// SAFETY: vectors of integers.
unsafe impl AnyBits for __m128i {}
// SAFETY: as above.
unsafe impl AnyBits for __m256i {}
// SAFETY: as above.
unsafe impl AnyBits for __m512i {}

/// Four states, one in each 64-bit lane of a 256-bit register.
pub(super) mod avx2 {
    use super::super::clear::after_avx2 as clear_registers;
    use super::super::{cast, lanes, set_lanes, PI, RHO, ROUND_CONSTANTS};
    use core::arch::x86_64::*;

    type V = __m256i;

    #[target_feature(enable = "avx2")]
    #[inline]
    fn xor(a: V, b: V) -> V {
        _mm256_xor_si256(a, b)
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn xor5(a: V, b: V, c: V, d: V, e: V) -> V {
        xor(xor(xor(a, b), xor(c, d)), e)
    }

    /// There is no rotation in AVX2: two shifts, and an or. By 8 and by 56 bits,
    /// which move whole bytes, a byte shuffle does it in one instruction.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn rol<const R: i32, const L: i32>(a: V) -> V {
        if R == 8 {
            let bytes = _mm256_setr_epi8(
                7, 0, 1, 2, 3, 4, 5, 6, 15, 8, 9, 10, 11, 12, 13, 14, //
                7, 0, 1, 2, 3, 4, 5, 6, 15, 8, 9, 10, 11, 12, 13, 14,
            );
            _mm256_shuffle_epi8(a, bytes)
        } else if R == 56 {
            let bytes = _mm256_setr_epi8(
                1, 2, 3, 4, 5, 6, 7, 0, 9, 10, 11, 12, 13, 14, 15, 8, //
                1, 2, 3, 4, 5, 6, 7, 0, 9, 10, 11, 12, 13, 14, 15, 8,
            );
            _mm256_shuffle_epi8(a, bytes)
        } else if R == 0 {
            a
        } else {
            _mm256_or_si256(_mm256_slli_epi64::<R>(a), _mm256_srli_epi64::<L>(a))
        }
    }

    /// The rotated parities first, and iota last: as for AVX-512 below.
    const REORDERED: bool = true;

    #[target_feature(enable = "avx2")]
    #[inline]
    fn rol1(d: V) -> V {
        rol::<1, 63>(d)
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn theta(c: V, d: V) -> V {
        xor(c, rol1(d))
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn xor_rol<const R: i32, const L: i32>(a: V, d: V) -> V {
        rol::<R, L>(xor(a, d))
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn chi(a: V, b: V, c: V) -> V {
        xor(a, _mm256_andnot_si256(b, c))
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn splat(rc: u64) -> V {
        _mm256_set1_epi64x(rc as i64)
    }

    /// Permutes states `j..j + USED`, of at most 4.
    #[target_feature(enable = "avx2")]
    #[inline(never)]
    pub(in super::super) fn x4<const USED: usize>(flat: &mut [u64], stride: usize, j: usize) {
        kernel!(4, USED, splat, flat, stride, j, super::super::forget_place);
    }

    /// Permutes four states that are stored by themselves, as in a `State<4>`.
    #[target_feature(enable = "avx2")]
    #[inline(never)]
    pub(in super::super) fn x4_whole(states: &mut [u64; 100]) {
        kernel!(4, 4, splat, states, 4, 0);
    }
}

/// A kernel with AVX-512: `vprolq` rotates, and `vpternlogq` computes any
/// function of three bits, which is the parity of three lanes in theta and all of
/// chi for a lane.
macro_rules! avx512 {
    ($name:ident, $features:literal, $v:ty, $w:literal,
     $ternlog:ident, $rol:ident, $xor:ident, $splat:ident $(, $one:ident)?) => {
        #[doc = concat!(stringify!($w), " states with AVX-512.")]
        pub(super) mod $name {
            use super::super::clear::after_avx512 as clear_registers;
            use super::super::{cast, lanes, set_lanes, PI, RHO, ROUND_CONSTANTS};
            use core::arch::x86_64::*;

            type V = $v;

            /// What `vpternlogq` computes, for `a`, `b`, `c` of the instruction:
            /// bit `4a + 2b + c` of it.
            const XOR3: i32 = 0x96;
            const A_XOR_NOT_B_AND_C: i32 = 0xD2;

            #[target_feature(enable = $features)]
            #[inline]
            fn xor(a: V, b: V) -> V {
                $xor(a, b)
            }

            /// The first two lanes by themselves: they are made first, and the
            /// parity is then ready sooner. On Zen 5, in kernels written out in
            /// full, one value after the other, that was 1.5 to 3% faster than two
            /// `vpternlogq` (765 against 788 cycles for a lone state in 128-bit
            /// registers, 782 against 794 in 512-bit ones), with as many
            /// instructions.
            #[target_feature(enable = $features)]
            #[inline]
            fn xor5(a: V, b: V, c: V, d: V, e: V) -> V {
                xor($ternlog::<XOR3>(xor(a, b), c, d), e)
            }

            /// The rotated parities first, and iota last: the same instructions,
            /// in an order that a build for Zen 5 (`-C target-cpu=native`)
            /// scheduled better. The kernel of a lone state took 791 cycles so
            /// against 816, that of four 794 against 817, while in a build for any
            /// x86-64 they stayed at 767 and 768. Found by comparison with kernels
            /// written out in full, one value after the other.
            const REORDERED: bool = true;

            #[target_feature(enable = $features)]
            #[inline]
            fn rol1(d: V) -> V {
                $rol::<1>(d)
            }

            #[target_feature(enable = $features)]
            #[inline]
            fn theta(c: V, d: V) -> V {
                xor(c, rol1(d))
            }

            #[target_feature(enable = $features)]
            #[inline]
            fn xor_rol<const R: i32, const L: i32>(a: V, d: V) -> V {
                if R == 0 {
                    xor(a, d)
                } else {
                    $rol::<R>(xor(a, d))
                }
            }

            #[target_feature(enable = $features)]
            #[inline]
            fn chi(a: V, b: V, c: V) -> V {
                $ternlog::<A_XOR_NOT_B_AND_C>(a, b, c)
            }

            #[target_feature(enable = $features)]
            #[inline]
            fn splat(rc: u64) -> V {
                $splat(rc as i64)
            }

            #[doc = concat!("Permutes states `j..j + USED`, of at most ", stringify!($w), ".")]
            #[target_feature(enable = $features)]
            #[inline(never)]
            pub(in super::super) fn permute<const USED: usize>(
                flat: &mut [u64],
                stride: usize,
                j: usize,
            ) {
                kernel!($w, USED, splat, flat, stride, j, super::super::forget_place);
            }

            #[doc = concat!("Permutes ", stringify!($w), " states that are stored by themselves, as in a `State<", stringify!($w), ">`.")]
            #[target_feature(enable = $features)]
            #[inline(never)]
            pub(in super::super) fn whole(states: &mut [u64; 25 * $w]) {
                kernel!($w, $w, splat, states, $w, 0);
            }

            $(
                /// Permutes a state that is stored by itself, in the first lanes.
                #[target_feature(enable = $features)]
                #[inline(never)]
                pub(in super::super) fn $one(state: &mut [u64; 25]) {
                    kernel!($w, 1, splat, state, 1, 0);
                }
            )?
        }
    };
}

avx512!(
    avx512_x8,
    "avx512f",
    __m512i,
    8,
    _mm512_ternarylogic_epi64,
    _mm512_rol_epi64,
    _mm512_xor_si512,
    _mm512_set1_epi64
);
avx512!(
    avx512_x4,
    "avx512f,avx512vl",
    __m256i,
    4,
    _mm256_ternarylogic_epi64,
    _mm256_rol_epi64,
    _mm256_xor_si256,
    _mm256_set1_epi64x
);
avx512!(
    avx512_x2,
    "avx512f,avx512vl",
    __m128i,
    2,
    _mm_ternarylogic_epi64,
    _mm_rol_epi64,
    _mm_xor_si128,
    _mm_set1_epi64x,
    permute_one
);
