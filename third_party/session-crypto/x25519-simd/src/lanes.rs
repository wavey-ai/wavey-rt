//! Four numbers side by side in vector registers: what [`crate::tens`] and
//! [`crate::fives`] need of the processor. Everything unsafe about AVX2 and AVX-512 is
//! in here.

use secret_bytes::Mask;

/// Four numbers in lanes 0 to 3, which the multiplication takes as 32 bits.
///
/// The numbers never overflow and never go below zero: that is for the caller to
/// see to, and proved in `tens/tests.rs`, with an implementation that has ranges in
/// its lanes.
pub(crate) trait Lanes: Copy {
    /// Shows that the processor has the instructions: there is no other way to get a
    /// first `Lanes`, and all others are made from one.
    type Cpu: Copy;
    /// Four numbers of 64 bits.
    type Wide: Wide<Narrow = Self, Cpu = Self::Cpu>;

    /// The same number in all lanes.
    fn all(cpu: Self::Cpu, x: u32) -> Self;
    fn add(self, other: Self) -> Self;
    fn sub(self, other: Self) -> Self;
    /// `self · by`, where that fits into 32 bits.
    fn scaled(self, by: Self) -> Self;
    /// `self · other`, whole.
    fn times(self, other: Self) -> Self::Wide;
    /// Lanes 1, 0, 3, 2.
    fn swap_pairs(self) -> Self;
    /// Lanes 1, 1, 3, 3.
    fn odd(self) -> Self;
    /// Lanes 2, 3, 0, 1.
    fn swap_halves(self) -> Self;
    /// Lanes 0 and 1 of `self`, 2 and 3 of `other`.
    fn low_high(self, other: Self) -> Self;
    /// Lanes 0 and 2 of `self`, 1 and 3 of `other`.
    fn alternate(self, other: Self) -> Self;
    /// Lane `P >> 2·i & 3` in lane i: any choice of lanes (`vpermq`).
    fn permute<const P: i32>(self) -> Self;
    /// Lane i of `other` where bits 2·i and 2·i + 1 of `M` are set, of `self` where both
    /// are clear (`vpblendd`, of which a lane of 64 bits takes two bits).
    fn blend<const M: i32>(self, other: Self) -> Self;
    /// All ones in all lanes for yes, all zeroes for no.
    fn mask(cpu: Self::Cpu, mask: Mask) -> Self;
    /// `yes` where `mask` has ones, `self` where it has zeroes.
    fn or_if(self, yes: Self, mask: Self) -> Self;
    /// The same numbers, as the wide kind.
    fn wide(self) -> Self::Wide;
    /// Row `index` of `table`, or zeroes if there is none: all of the table is read.
    fn select_row(cpu: Self::Cpu, table: &[[u64; 12]; 8], index: u64) -> [u64; 12];
}

/// Four numbers of 64 bits.
pub(crate) trait Wide: Copy {
    type Cpu: Copy;
    type Narrow: Copy;

    fn new(cpu: Self::Cpu, x: [u64; 4]) -> Self;
    fn array(self) -> [u64; 4];
    fn add(self, other: Self) -> Self;
    fn and(self, other: Self) -> Self;
    fn up<const BITS: i32>(self) -> Self;
    fn down<const BITS: i32>(self) -> Self;
    /// `self + a·b`
    fn plus(self, a: Self::Narrow, b: Self::Narrow) -> Self;
    /// The same numbers, which fit into 32 bits.
    fn narrow(self) -> Self::Narrow;
}

/// Four numbers of 64 bits that can be multiplied 52 by 52 bits, for
/// [`crate::fives`].
pub(crate) trait Words: Copy {
    /// Shows that the processor has the instructions, as with [`Lanes`].
    type Cpu: Copy;

    fn new(cpu: Self::Cpu, x: [u64; 4]) -> Self;
    fn array(self) -> [u64; 4];
    fn add(self, other: Self) -> Self;
    fn sub(self, other: Self) -> Self;
    fn and(self, other: Self) -> Self;
    fn or(self, other: Self) -> Self;
    fn up<const BITS: i32>(self) -> Self;
    fn down<const BITS: i32>(self) -> Self;
    /// `self` + the lowest 52 bits of `a·b`, both below 2^52.
    fn plus_low(self, a: Self, b: Self) -> Self;
    /// `self` + what is above the lowest 52 bits of `a·b`, both below 2^52.
    fn plus_high(self, a: Self, b: Self) -> Self;
    /// These are as in [`Lanes`].
    fn swap_pairs(self) -> Self;
    fn odd(self) -> Self;
    fn swap_halves(self) -> Self;
    fn low_high(self, other: Self) -> Self;
    fn alternate(self, other: Self) -> Self;
    fn permute<const P: i32>(self) -> Self;
    fn blend<const M: i32>(self, other: Self) -> Self;
    fn mask(cpu: Self::Cpu, mask: Mask) -> Self;
    fn or_if(self, yes: Self, mask: Self) -> Self;
    fn select_row(cpu: Self::Cpu, table: &[[u64; 12]; 8], index: u64) -> [u64; 12];
}

/// Row `index` of `table`, or zeroes if there is none (an index from 8 on), with SSE2,
/// which every x86-64 has: for each row a mask of whether it is the one, made in a
/// general register by [`Mask::equal`] and copied into a vector register, and with that
/// an AND of all of the row, ORed into the result. No address and no branch depends on
/// the index.
///
/// The mask is not made by a vector comparison: where the build allows AVX-512 for all
/// code (`-C target-cpu=x86-64-v4`), the compiler puts the result of one into a mask
/// register, k0 among them, which `wipe_registers` cannot reach (an `asm!` block cannot
/// ask for a value in k0), and `tests/residue.rs` found the mask there.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn select_row_sse2(table: &[[u64; 12]; 8], index: u64) -> [u64; 12] {
    use core::arch::x86_64::*;
    // SAFETY: SSE2 is part of every x86-64, the target of this build; the loads and
    // stores are of 16 bytes within a row of 96.
    unsafe {
        let mut row = [_mm_setzero_si128(); 6];
        for (i, candidate) in table.iter().enumerate() {
            let mask = _mm_set1_epi64x(Mask::equal(i as u64, index).to_bits() as i64);
            for (k, r) in row.iter_mut().enumerate() {
                let words = _mm_loadu_si128(candidate.as_ptr().add(2 * k).cast());
                *r = _mm_or_si128(*r, _mm_and_si128(mask, words));
            }
        }
        let mut out = [0u64; 12];
        for (k, r) in row.iter().enumerate() {
            _mm_storeu_si128(out.as_mut_ptr().add(2 * k).cast(), *r);
        }
        out
    }
}

/// The same with AVX2, a row of 96 bytes in three registers, and the mask made the same
/// way, for the same reason.
///
/// # Safety
///
/// The processor must have AVX2.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn select_row_avx2(table: &[[u64; 12]; 8], index: u64) -> [u64; 12] {
    use core::arch::x86_64::*;
    // SAFETY: the caller vouches for AVX2; the loads and stores are of 32 bytes within
    // a row of 96.
    unsafe {
        let mut row = [_mm256_setzero_si256(); 3];
        for (i, candidate) in table.iter().enumerate() {
            let mask = _mm256_set1_epi64x(Mask::equal(i as u64, index).to_bits() as i64);
            for (k, r) in row.iter_mut().enumerate() {
                let words = _mm256_loadu_si256(candidate.as_ptr().add(4 * k).cast());
                *r = _mm256_or_si256(*r, _mm256_and_si256(mask, words));
            }
        }
        let mut out = [0u64; 12];
        for (k, r) in row.iter().enumerate() {
            _mm256_storeu_si256(out.as_mut_ptr().add(4 * k).cast(), *r);
        }
        out
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) mod avx2 {
    use super::{Lanes, Mask, Wide};
    use core::arch::x86_64::*;

    /// The processor has AVX2.
    #[derive(Clone, Copy)]
    pub(crate) struct Cpu(());

    impl Cpu {
        pub(crate) fn detect() -> Option<Self> {
            std::is_x86_feature_detected!("avx2").then_some(Self(()))
        }
    }

    /// Each number has 64 bits of room. There is one only if there is a [`Cpu`].
    #[derive(Clone, Copy)]
    #[repr(transparent)]
    pub(crate) struct Avx2(__m256i);

    /// Wraps instructions that do nothing but compute.
    macro_rules! compute {
        ($e:expr) => {
            // SAFETY: the instructions are those of AVX2, which the processor has:
            // there is a `Cpu` or an `Avx2` at hand. They have no other condition.
            Avx2(unsafe { $e })
        };
    }

    impl Lanes for Avx2 {
        type Cpu = Cpu;
        type Wide = Self;

        #[inline(always)]
        fn all(_: Cpu, x: u32) -> Self {
            compute!(_mm256_set1_epi64x(i64::from(x)))
        }
        #[inline(always)]
        fn add(self, other: Self) -> Self {
            compute!(_mm256_add_epi64(self.0, other.0))
        }
        #[inline(always)]
        fn sub(self, other: Self) -> Self {
            compute!(_mm256_sub_epi64(self.0, other.0))
        }
        #[inline(always)]
        fn scaled(self, by: Self) -> Self {
            self.times(by)
        }
        #[inline(always)]
        fn times(self, other: Self) -> Self {
            compute!(_mm256_mul_epu32(self.0, other.0))
        }
        #[inline(always)]
        fn swap_pairs(self) -> Self {
            compute!(_mm256_shuffle_epi32::<0b01_00_11_10>(self.0))
        }
        #[inline(always)]
        fn odd(self) -> Self {
            compute!(_mm256_shuffle_epi32::<0b11_10_11_10>(self.0))
        }
        #[inline(always)]
        fn swap_halves(self) -> Self {
            compute!(_mm256_permute2x128_si256::<0x01>(self.0, self.0))
        }
        #[inline(always)]
        fn low_high(self, other: Self) -> Self {
            compute!(_mm256_blend_epi32::<0b1111_0000>(self.0, other.0))
        }
        #[inline(always)]
        fn alternate(self, other: Self) -> Self {
            compute!(_mm256_blend_epi32::<0b1100_1100>(self.0, other.0))
        }
        #[inline(always)]
        fn permute<const P: i32>(self) -> Self {
            compute!(_mm256_permute4x64_epi64::<P>(self.0))
        }
        #[inline(always)]
        fn blend<const M: i32>(self, other: Self) -> Self {
            compute!(_mm256_blend_epi32::<M>(self.0, other.0))
        }
        #[inline(always)]
        fn mask(_: Cpu, mask: Mask) -> Self {
            compute!(_mm256_set1_epi64x(mask.to_bits() as i64))
        }
        #[inline(always)]
        fn or_if(self, yes: Self, mask: Self) -> Self {
            compute!(_mm256_blendv_epi8(self.0, yes.0, mask.0))
        }
        #[inline(always)]
        fn wide(self) -> Self {
            self
        }
        #[inline(always)]
        fn select_row(_: Cpu, table: &[[u64; 12]; 8], index: u64) -> [u64; 12] {
            // SAFETY: there is a `Cpu`: the processor has AVX2.
            unsafe { super::select_row_avx2(table, index) }
        }
    }

    impl Wide for Avx2 {
        type Cpu = Cpu;
        type Narrow = Self;

        #[inline(always)]
        fn new(_: Cpu, x: [u64; 4]) -> Self {
            // SAFETY: as in `compute`, and the 32 bytes may be read.
            Self(unsafe { _mm256_loadu_si256(x.as_ptr().cast()) })
        }
        #[inline(always)]
        fn array(self) -> [u64; 4] {
            let mut x = [0; 4];
            // SAFETY: as in `compute`, and the 32 bytes may be written.
            unsafe { _mm256_storeu_si256(x.as_mut_ptr().cast(), self.0) };
            x
        }
        #[inline(always)]
        fn add(self, other: Self) -> Self {
            Lanes::add(self, other)
        }
        #[inline(always)]
        fn and(self, other: Self) -> Self {
            compute!(_mm256_and_si256(self.0, other.0))
        }
        #[inline(always)]
        fn up<const BITS: i32>(self) -> Self {
            compute!(_mm256_slli_epi64::<BITS>(self.0))
        }
        #[inline(always)]
        fn down<const BITS: i32>(self) -> Self {
            compute!(_mm256_srli_epi64::<BITS>(self.0))
        }
        #[inline(always)]
        fn plus(self, a: Self, b: Self) -> Self {
            Lanes::add(self, a.times(b))
        }
        #[inline(always)]
        fn narrow(self) -> Self {
            self
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) mod ifma {
    use super::{Mask, Words};
    use core::arch::x86_64::*;

    /// The processor has AVX2, and AVX-512 with F, VL and IFMA.
    #[derive(Clone, Copy)]
    pub(crate) struct Cpu(());

    impl Cpu {
        pub(crate) fn detect() -> Option<Self> {
            (std::is_x86_feature_detected!("avx2")
                && std::is_x86_feature_detected!("avx512f")
                && std::is_x86_feature_detected!("avx512vl")
                && std::is_x86_feature_detected!("avx512ifma"))
            .then_some(Self(()))
        }
    }

    /// There is one only if there is a [`Cpu`].
    #[derive(Clone, Copy)]
    #[repr(transparent)]
    pub(crate) struct Ifma(__m256i);

    /// Wraps instructions that do nothing but compute.
    macro_rules! compute {
        ($e:expr) => {
            // SAFETY: the instructions are those that `Cpu` stands for, and the
            // processor has them: there is a `Cpu` or an `Ifma` at hand. They have no
            // other condition.
            Ifma(unsafe { $e })
        };
    }

    impl Words for Ifma {
        type Cpu = Cpu;

        #[inline(always)]
        fn new(_: Cpu, x: [u64; 4]) -> Self {
            // SAFETY: as in `compute`, and the 32 bytes may be read.
            Self(unsafe { _mm256_loadu_si256(x.as_ptr().cast()) })
        }
        #[inline(always)]
        fn array(self) -> [u64; 4] {
            let mut x = [0; 4];
            // SAFETY: as in `compute`, and the 32 bytes may be written.
            unsafe { _mm256_storeu_si256(x.as_mut_ptr().cast(), self.0) };
            x
        }
        #[inline(always)]
        fn add(self, other: Self) -> Self {
            compute!(_mm256_add_epi64(self.0, other.0))
        }
        #[inline(always)]
        fn sub(self, other: Self) -> Self {
            compute!(_mm256_sub_epi64(self.0, other.0))
        }
        #[inline(always)]
        fn and(self, other: Self) -> Self {
            compute!(_mm256_and_si256(self.0, other.0))
        }
        #[inline(always)]
        fn or(self, other: Self) -> Self {
            compute!(_mm256_or_si256(self.0, other.0))
        }
        #[inline(always)]
        fn up<const BITS: i32>(self) -> Self {
            compute!(_mm256_slli_epi64::<BITS>(self.0))
        }
        #[inline(always)]
        fn down<const BITS: i32>(self) -> Self {
            compute!(_mm256_srli_epi64::<BITS>(self.0))
        }
        #[inline(always)]
        fn plus_low(self, a: Self, b: Self) -> Self {
            compute!(_mm256_madd52lo_epu64(self.0, a.0, b.0))
        }
        #[inline(always)]
        fn plus_high(self, a: Self, b: Self) -> Self {
            compute!(_mm256_madd52hi_epu64(self.0, a.0, b.0))
        }
        #[inline(always)]
        fn swap_pairs(self) -> Self {
            compute!(_mm256_shuffle_epi32::<0b01_00_11_10>(self.0))
        }
        #[inline(always)]
        fn odd(self) -> Self {
            compute!(_mm256_shuffle_epi32::<0b11_10_11_10>(self.0))
        }
        #[inline(always)]
        fn swap_halves(self) -> Self {
            compute!(_mm256_permute2x128_si256::<0x01>(self.0, self.0))
        }
        #[inline(always)]
        fn low_high(self, other: Self) -> Self {
            compute!(_mm256_blend_epi32::<0b1111_0000>(self.0, other.0))
        }
        #[inline(always)]
        fn alternate(self, other: Self) -> Self {
            compute!(_mm256_blend_epi32::<0b1100_1100>(self.0, other.0))
        }
        #[inline(always)]
        fn permute<const P: i32>(self) -> Self {
            compute!(_mm256_permute4x64_epi64::<P>(self.0))
        }
        #[inline(always)]
        fn blend<const M: i32>(self, other: Self) -> Self {
            compute!(_mm256_blend_epi32::<M>(self.0, other.0))
        }
        #[inline(always)]
        fn mask(_: Cpu, mask: Mask) -> Self {
            compute!(_mm256_set1_epi64x(mask.to_bits() as i64))
        }
        #[inline(always)]
        fn or_if(self, yes: Self, mask: Self) -> Self {
            compute!(_mm256_blendv_epi8(self.0, yes.0, mask.0))
        }
        #[inline(always)]
        fn select_row(_: Cpu, table: &[[u64; 12]; 8], index: u64) -> [u64; 12] {
            // SAFETY: there is a `Cpu`: the processor has AVX2.
            unsafe { super::select_row_avx2(table, index) }
        }
    }
}
