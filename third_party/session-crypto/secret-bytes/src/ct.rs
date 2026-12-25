//! Comparing and selecting in constant time.
//!
//! The danger is the optimiser. Told that a value is zero or all ones, it may
//! turn `mask & a | !mask & b` back into a branch. So every [`Mask`] is passed
//! through [`opaque`] once it is made, and from then on it is a number of which
//! the compiler knows nothing.

use crate::{memcheck, Plain};
use core::ops::{BitAnd, BitOr, BitXor, Not};

/// Returns `x`, and the compiler does not know that.
///
/// On processors with 64-bit registers and on x86 and Arm with 32 it is an empty
/// `asm!` block, which keeps the value in its register.
/// `core::hint::black_box` promises nothing, and what it does today is to store
/// the value on the stack, where a secret would be left behind; it is what the
/// other processors and Miri get.
#[inline(always)]
#[must_use]
pub fn opaque(x: u64) -> u64 {
    #[cfg(all(
        not(miri),
        target_pointer_width = "64",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x"
        )
    ))]
    {
        let mut x = x;
        // SAFETY: there is no instruction in it, only a comment.
        unsafe {
            core::arch::asm!("/* {0} */", inout(reg) x, options(pure, nomem, nostack, preserves_flags));
        }
        x
    }
    #[cfg(all(not(miri), any(target_arch = "x86", target_arch = "arm")))]
    {
        let (mut low, mut high) = (x as u32, (x >> 32) as u32);
        // SAFETY: there is no instruction in it, only a comment.
        unsafe {
            core::arch::asm!("/* {0} {1} */", inout(reg) low, inout(reg) high,
                options(pure, nomem, nostack, preserves_flags));
        }
        u64::from(low) | u64::from(high) << 32
    }
    #[cfg(not(any(
        all(
            not(miri),
            target_pointer_width = "64",
            any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "riscv64",
                target_arch = "loongarch64",
                target_arch = "s390x"
            )
        ),
        all(not(miri), any(target_arch = "x86", target_arch = "arm"))
    )))]
    {
        core::hint::black_box(x)
    }
}

mod sealed {
    pub trait Sealed {}
}

/// The integers that a [`Mask`] can select: all of 8 to 64 bits, and `usize` and
/// `isize`.
pub trait Word:
    Plain
    + BitAnd<Output = Self>
    + BitOr<Output = Self>
    + BitXor<Output = Self>
    + Default
    + sealed::Sealed
{
    /// The low bits of a mask, which are all alike.
    #[doc(hidden)]
    fn of_mask(mask: u64) -> Self;
}

macro_rules! words {
    ($($t:ty)*) => {$(
        impl sealed::Sealed for $t {}
        impl Word for $t {
            #[inline(always)]
            fn of_mask(mask: u64) -> Self {
                mask as $t
            }
        }
    )*};
}
words!(u8 u16 u32 u64 usize i8 i16 i32 i64 isize);

/// A yes or no that may be secret: 64 ones or 64 zeroes, and the compiler does
/// not know that it is one of the two.
///
/// Combine them with `&`, `|` and `!`. There is no `if` on a mask;
/// [`Mask::declassify`] is the only way to a `bool`, and it says that the answer
/// is not secret (any longer).
#[derive(Clone, Copy)]
#[must_use]
pub struct Mask(u64);

impl Mask {
    /// Yes.
    pub const YES: Self = Self(u64::MAX);
    /// No.
    pub const NO: Self = Self(0);

    /// Yes if the lowest bit of `bit` is set; the other bits do not matter.
    #[inline(always)]
    pub fn from_bit(bit: u64) -> Self {
        Self(opaque((bit & 1).wrapping_neg()))
    }

    /// Whether `x` is zero.
    #[inline(always)]
    pub fn is_zero(x: u64) -> Self {
        // The top bit of `x | -x` is set for every `x` but zero.
        Self::from_bit(!(x | x.wrapping_neg()) >> 63)
    }

    /// Whether `a == b`.
    #[inline(always)]
    pub fn equal(a: u64, b: u64) -> Self {
        Self::is_zero(a ^ b)
    }

    /// Whether `a < b`.
    #[inline(always)]
    pub fn less(a: u64, b: u64) -> Self {
        // The borrow out of the top bit of `a - b`.
        Self::from_bit(((!a & b) | ((!a | b) & a.wrapping_sub(b))) >> 63)
    }

    /// Whether `a` and `b` are the same bytes. No if they are not of the same
    /// length, which is public.
    #[inline]
    pub fn equal_bytes(a: &[u8], b: &[u8]) -> Self {
        if a.len() != b.len() {
            return Self::NO;
        }
        let ((a, a_rest), (b, b_rest)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
        let mut different = 0;
        for (a, b) in a.iter().zip(b) {
            different |= u64::from_ne_bytes(*a) ^ u64::from_ne_bytes(*b);
        }
        for (a, b) in a_rest.iter().zip(b_rest) {
            different |= u64::from(a ^ b);
        }
        Self::is_zero(different)
    }

    /// Whether all of `bytes` are zero.
    #[inline]
    pub fn all_zero(bytes: &[u8]) -> Self {
        let (words, rest) = bytes.as_chunks::<8>();
        let mut any = words.iter().fold(0, |any, w| any | u64::from_ne_bytes(*w));
        any |= rest.iter().fold(0, |any, b| any | u64::from(*b));
        Self::is_zero(any)
    }

    /// `yes` or `no`.
    #[inline(always)]
    #[must_use]
    pub fn select<W: Word>(self, yes: W, no: W) -> W {
        no ^ (W::of_mask(self.0) & (yes ^ no))
    }

    /// If yes, copies `from` over `to`. If no, writes to `to` what is there.
    ///
    /// # Panics
    ///
    /// If the two are not of the same length.
    #[inline]
    pub fn assign<W: Word>(self, to: &mut [W], from: &[W]) {
        assert_eq!(to.len(), from.len());
        for (to, from) in to.iter_mut().zip(from) {
            *to = self.select(*from, *to);
        }
    }

    /// If yes, swaps `a` and `b`. If no, writes to each what is there.
    ///
    /// # Panics
    ///
    /// If the two are not of the same length.
    #[inline]
    pub fn swap<W: Word>(self, a: &mut [W], b: &mut [W]) {
        assert_eq!(a.len(), b.len());
        for (a, b) in a.iter_mut().zip(b) {
            let change = W::of_mask(self.0) & (*a ^ *b);
            *a = *a ^ change;
            *b = *b ^ change;
        }
    }

    /// Copies row `index` of `table` to `row`, and reads all of the table to do
    /// it. If there is no such row, `row` is all zeroes.
    #[inline]
    pub fn look_up<W: Word, const N: usize>(table: &[[W; N]], index: u64, row: &mut [W; N]) {
        *row = [W::default(); N];
        for (i, candidate) in table.iter().enumerate() {
            let mask = W::of_mask(Self::equal(i as u64, index).0);
            for (to, from) in row.iter_mut().zip(candidate) {
                *to = *to | (mask & *from);
            }
        }
    }

    /// 64 ones for yes and 64 zeroes for no, for a vector register.
    #[inline(always)]
    #[must_use]
    pub fn to_bits(self) -> u64 {
        self.0
    }

    /// The answer, which is public from here on: the caller may branch on it.
    /// Write next to the call why it is not secret.
    #[inline(always)]
    #[must_use]
    pub fn declassify(self) -> bool {
        memcheck::public(self.0) != 0
    }
}

impl BitAnd for Mask {
    type Output = Self;
    #[inline(always)]
    fn bitand(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl BitOr for Mask {
    type Output = Self;
    #[inline(always)]
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl Not for Mask {
    type Output = Self;
    #[inline(always)]
    fn not(self) -> Self {
        Self(!self.0)
    }
}

/// Does not say which.
impl core::fmt::Debug for Mask {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Mask(..)")
    }
}
