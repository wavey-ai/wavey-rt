//! For the tests: integers that are ranges. Each operation gives a range that holds
//! every result for any operands within the ranges of its operands, or panics if one
//! of them could overflow or go below zero.
//!
//! The arithmetic of `field.rs`, `tens.rs` and `fives.rs` is compiled once more in the
//! tests with these in the place of the integers; given the largest ranges that the
//! types allow, what comes out is the proof that the limits hold and that nothing
//! overflows, for all numbers at once.

use core::ops::{Add, BitAnd, Mul, Shl, Shr, Sub};

/// A range of integers of 64 bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct R {
    pub(crate) lo: u64,
    pub(crate) hi: u64,
}

/// A range of integers of 128 bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct R128 {
    pub(crate) lo: u128,
    pub(crate) hi: u128,
}

impl R {
    pub(crate) const fn new(lo: u64, hi: u64) -> Self {
        assert!(lo <= hi);
        Self { lo, hi }
    }

    /// From 0 to `hi`.
    pub(crate) const fn upto(hi: u64) -> Self {
        Self { lo: 0, hi }
    }

    /// Every value of either.
    pub(crate) fn union(self, other: Self) -> Self {
        Self::new(self.lo.min(other.lo), self.hi.max(other.hi))
    }

    /// The whole product, as the multiplication of 64 by 64 bits gives it.
    pub(crate) fn wide(self, other: impl Into<R>) -> R128 {
        let other = other.into();
        R128 {
            lo: u128::from(self.lo) * u128::from(other.lo),
            hi: u128::from(self.hi) * u128::from(other.hi),
        }
    }
}

impl From<u64> for R {
    fn from(x: u64) -> Self {
        Self::new(x, x)
    }
}

impl Add for R {
    type Output = Self;
    #[track_caller]
    fn add(self, other: Self) -> Self {
        Self::new(
            self.lo + other.lo,
            self.hi.checked_add(other.hi).expect("overflow"),
        )
    }
}

impl Add<u64> for R {
    type Output = Self;
    #[track_caller]
    fn add(self, other: u64) -> Self {
        self + R::from(other)
    }
}

impl Sub for R {
    type Output = Self;
    #[track_caller]
    fn sub(self, other: Self) -> Self {
        Self::new(
            self.lo.checked_sub(other.hi).expect("below zero"),
            self.hi - other.lo,
        )
    }
}

impl Mul<u64> for R {
    type Output = Self;
    #[track_caller]
    fn mul(self, by: u64) -> Self {
        Self::new(self.lo * by, self.hi.checked_mul(by).expect("overflow"))
    }
}

impl Shl<u32> for R {
    type Output = Self;
    #[track_caller]
    fn shl(self, bits: u32) -> Self {
        assert!(self.hi.leading_zeros() >= bits, "overflow");
        Self::new(self.lo << bits, self.hi << bits)
    }
}

impl Shr<u32> for R {
    type Output = Self;
    fn shr(self, bits: u32) -> Self {
        Self::new(self.lo >> bits, self.hi >> bits)
    }
}

/// With a mask of ones at the bottom only.
impl BitAnd<u64> for R {
    type Output = Self;
    #[track_caller]
    fn bitand(self, mask: u64) -> Self {
        assert_eq!(mask & mask.wrapping_add(1), 0, "not a mask of low bits");
        if self.hi <= mask {
            self
        } else {
            Self::new(0, mask)
        }
    }
}

impl Add for R128 {
    type Output = Self;
    #[track_caller]
    fn add(self, other: Self) -> Self {
        Self {
            lo: self.lo + other.lo,
            hi: self.hi.checked_add(other.hi).expect("overflow"),
        }
    }
}

impl R128 {
    /// The lowest 64 bits.
    pub(crate) fn low_word(self) -> R {
        if self.hi <= u128::from(u64::MAX) {
            R::new(self.lo as u64, self.hi as u64)
        } else {
            R::upto(u64::MAX)
        }
    }

    /// What is above the lowest `bits` bits.
    pub(crate) fn above(self, bits: u32) -> R {
        let (lo, hi) = (self.lo >> bits, self.hi >> bits);
        R::new(
            u64::try_from(lo).expect("overflow"),
            u64::try_from(hi).expect("overflow"),
        )
    }
}

/// Four lanes of ranges, for the vector arithmetic: [`crate::lanes::Lanes`] and
/// [`crate::lanes::Wide`] as AVX2 does them (lanes of 64 bits, of which the
/// multiplication takes the lowest 32), and [`crate::lanes::Words`] as AVX-512 IFMA
/// does them (lanes of 64 bits, of which the multiplication takes the lowest 52).
/// A selection by a mask, which is not known, gives every value of either.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Four(pub(crate) [R; 4]);

impl Four {
    fn map(self, f: impl Fn(R) -> R) -> Self {
        Self(self.0.map(f))
    }
    fn zip(self, other: Self, f: impl Fn(R, R) -> R) -> Self {
        Self(core::array::from_fn(|i| f(self.0[i], other.0[i])))
    }
    fn lanes(self, order: [usize; 4]) -> Self {
        Self(order.map(|i| self.0[i]))
    }
    fn pick(self, other: Self, from_other: [bool; 4]) -> Self {
        Self(core::array::from_fn(|i| {
            if from_other[i] {
                other.0[i]
            } else {
                self.0[i]
            }
        }))
    }
    /// `vpermq`: lane `p >> 2·i & 3` in lane i.
    fn permuted(self, p: i32) -> Self {
        assert!((0..256).contains(&p));
        self.lanes(core::array::from_fn(|i| (p >> (2 * i) & 3) as usize))
    }
    /// `vpblendd` on lanes of 64 bits: both bits of a lane set or both clear.
    fn blended(self, other: Self, m: i32) -> Self {
        assert!((0..256).contains(&m));
        self.pick(
            other,
            core::array::from_fn(|i| {
                let bits = m >> (2 * i) & 3;
                assert!(bits == 0 || bits == 3, "half a lane of 64 bits");
                bits == 3
            }),
        )
    }
    /// A shift to the left by `bits` in each lane, in which the bits above 64 are
    /// lost, as with the instructions: if that can happen, any value can come out.
    fn up(self, bits: u32) -> Self {
        self.map(|a| {
            if a.hi.leading_zeros() >= bits {
                a << bits
            } else {
                R::upto(u64::MAX)
            }
        })
    }
    /// The lowest `bits` bits of the product, all of it if it is shorter.
    fn product(a: R, b: R, bits: u32) -> R {
        assert!(
            a.hi >> bits == 0 && b.hi >> bits == 0,
            "a factor is too long: {a:?} {b:?}"
        );
        a.wide(b).low_word()
    }
}

mod lanes_of_ranges {
    use super::{Four, R};
    use crate::lanes::{Lanes, Wide, Words};
    use secret_bytes::Mask;

    impl Lanes for Four {
        type Cpu = ();
        type Wide = Four;
        fn all((): (), x: u32) -> Self {
            Self([R::from(u64::from(x)); 4])
        }
        fn add(self, other: Self) -> Self {
            self.zip(other, |a, b| a + b)
        }
        fn sub(self, other: Self) -> Self {
            self.zip(other, |a, b| a - b)
        }
        fn scaled(self, by: Self) -> Self {
            self.times(by)
        }
        fn times(self, other: Self) -> Self {
            self.zip(other, |a, b| Four::product(a, b, 32))
        }
        fn swap_pairs(self) -> Self {
            self.lanes([1, 0, 3, 2])
        }
        fn odd(self) -> Self {
            self.lanes([1, 1, 3, 3])
        }
        fn swap_halves(self) -> Self {
            self.lanes([2, 3, 0, 1])
        }
        fn low_high(self, other: Self) -> Self {
            self.pick(other, [false, false, true, true])
        }
        fn alternate(self, other: Self) -> Self {
            self.pick(other, [false, true, false, true])
        }
        fn permute<const P: i32>(self) -> Self {
            self.permuted(P)
        }
        fn blend<const M: i32>(self, other: Self) -> Self {
            self.blended(other, M)
        }
        fn mask((): (), _: Mask) -> Self {
            Self([R::upto(u64::MAX); 4])
        }
        fn or_if(self, yes: Self, _: Self) -> Self {
            self.zip(yes, R::union)
        }
        fn wide(self) -> Self {
            self
        }
        fn select_row((): (), _: &[[u64; 12]; 8], _: u64) -> [u64; 12] {
            panic!("not for ranges")
        }
    }

    impl Wide for Four {
        type Cpu = ();
        type Narrow = Four;
        fn new((): (), x: [u64; 4]) -> Self {
            Self(x.map(R::from))
        }
        fn array(self) -> [u64; 4] {
            panic!("not for ranges")
        }
        fn add(self, other: Self) -> Self {
            Lanes::add(self, other)
        }
        fn and(self, other: Self) -> Self {
            self.zip(other, |a, m| {
                assert_eq!(m.lo, m.hi);
                a & m.lo
            })
        }
        fn up<const BITS: i32>(self) -> Self {
            Four::up(self, BITS as u32)
        }
        fn down<const BITS: i32>(self) -> Self {
            self.map(|a| a >> BITS as u32)
        }
        fn plus(self, a: Self, b: Self) -> Self {
            Lanes::add(self, a.times(b))
        }
        fn narrow(self) -> Self {
            self
        }
    }

    impl Words for Four {
        type Cpu = ();
        fn new((): (), x: [u64; 4]) -> Self {
            Self(x.map(R::from))
        }
        fn array(self) -> [u64; 4] {
            panic!("not for ranges")
        }
        fn add(self, other: Self) -> Self {
            self.zip(other, |a, b| a + b)
        }
        fn sub(self, other: Self) -> Self {
            self.zip(other, |a, b| a - b)
        }
        fn and(self, other: Self) -> Self {
            <Self as Wide>::and(self, other)
        }
        fn or(self, other: Self) -> Self {
            // No more bits than the longer of the two.
            self.zip(other, |a, b| {
                let longer = a.hi.max(b.hi);
                R::new(
                    a.lo.max(b.lo),
                    if longer == 0 {
                        0
                    } else {
                        u64::MAX >> longer.leading_zeros()
                    },
                )
            })
        }
        fn up<const BITS: i32>(self) -> Self {
            Four::up(self, BITS as u32)
        }
        fn down<const BITS: i32>(self) -> Self {
            self.map(|a| a >> BITS as u32)
        }
        fn plus_low(self, a: Self, b: Self) -> Self {
            let low = a.zip(b, |a, b| {
                let p = Four::product(a, b, 52);
                if p.hi >> 52 == 0 {
                    p
                } else {
                    R::upto((1 << 52) - 1)
                }
            });
            Words::add(self, low)
        }
        fn plus_high(self, a: Self, b: Self) -> Self {
            let high = a.zip(b, |a, b| {
                assert!(a.hi >> 52 == 0 && b.hi >> 52 == 0, "a factor is too long");
                a.wide(b).above(52)
            });
            Words::add(self, high)
        }
        fn swap_pairs(self) -> Self {
            self.lanes([1, 0, 3, 2])
        }
        fn odd(self) -> Self {
            self.lanes([1, 1, 3, 3])
        }
        fn swap_halves(self) -> Self {
            self.lanes([2, 3, 0, 1])
        }
        fn low_high(self, other: Self) -> Self {
            self.pick(other, [false, false, true, true])
        }
        fn alternate(self, other: Self) -> Self {
            self.pick(other, [false, true, false, true])
        }
        fn permute<const P: i32>(self) -> Self {
            self.permuted(P)
        }
        fn blend<const M: i32>(self, other: Self) -> Self {
            self.blended(other, M)
        }
        fn mask((): (), _: Mask) -> Self {
            Self([R::upto(u64::MAX); 4])
        }
        fn or_if(self, yes: Self, _: Self) -> Self {
            self.zip(yes, R::union)
        }
        fn select_row((): (), _: &[[u64; 12]; 8], _: u64) -> [u64; 12] {
            panic!("not for ranges")
        }
    }
}
