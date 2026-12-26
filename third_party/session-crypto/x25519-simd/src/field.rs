//! Numbers modulo p = 2^255 - 19, in five limbs of 51 bits, with the multiplication
//! of 64 by 64 bits that every 64-bit processor has.
//!
//! A number is `l[0] + l[1]·2^51 + l[2]·2^102 + l[3]·2^153 + l[4]·2^204`, and there
//! is more than one way to write the same one: the limbs may be a little longer than
//! 51 bits. How much longer is what the two types say:
//!
//! * [`Fe`], what a multiplication gives: every limb is at most [`TIGHT`].
//! * [`Loose`], what a multiplication takes: every limb is at most [`LOOSE`]. The sum
//!   or the difference of two `Fe` is of this kind.
//!
//! So no carries are needed between a sum and a multiplication, and the compiler
//! refuses a sum of sums. That the limits hold, and that nothing overflows on the
//! way, is proved in `field/tests.rs`: there the same source text is compiled once
//! more, with ranges in the place of the integers.
//!
//! The way of writing the numbers, in limbs of 51 bits, is that of D. J. Bernstein,
//! N. Duif, T. Lange, P. Schwabe and B.-Y. Yang, "High-speed high-security
//! signatures" (CHES 2011), section 2.
//!
//! Everything here is a `const fn`, because the compiler makes the table of
//! [`crate::edwards`] with it.

/// The lowest 51 bits.
const MASK: u64 = (1 << 51) - 1;

/// The largest limb of an [`Fe`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TIGHT: u64 = (1 << 51) + (1 << 13);

/// The largest limb of a [`Loose`]: [`TIGHT`] plus a limb of 2·p. Times 19·2^7 it
/// still fits into 64 bits, as [`Loose::mul`] needs.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const LOOSE: u64 = 3 * (1 << 51) + (1 << 13);

/// 2·p, in limbs that are all at least [`TIGHT`].
const TWO_P: [u64; 5] = [2 * (MASK - 18), 2 * MASK, 2 * MASK, 2 * MASK, 2 * MASK];

/// (486662 - 2) / 4, of the curve v² = u³ + 486662·u² + u (RFC 7748, section 4.1).
const A24: u64 = 121_665;

/// The product of two integers, whole.
#[inline(always)]
const fn wide(a: u64, b: u64) -> u128 {
    a as u128 * b as u128
}

/// The lowest 51 bits of a product, of which the factors were 2^13 times as large.
#[inline(always)]
const fn low(x: u128) -> u64 {
    x as u64 >> 13
}

/// All of it above the lowest 51 bits, the same.
#[inline(always)]
const fn high(x: u128) -> u64 {
    (x >> 64) as u64
}

/// Defines the arithmetic for a type of 64 bits and one of 128. `const` is left out
/// where the types are not integers, in the tests.
///
/// The factors of a product are shifted to the left by 13 bits in all, 6 and 7, so
/// that the 51 bits that stay in a limb are the top of the lower word of 64 bits and
/// what goes to the next limb is the upper word: no shift of a pair of words is
/// needed. The idea of having the product come out aligned is an old one; on x86-64
/// it saves an instruction for each limb.
macro_rules! arithmetic {
    ([$($const:ident)?] $word:ty, $double:ty) => {
        /// A number whose limbs are at most `TIGHT`.
        #[derive(Clone, Copy)]
        #[repr(transparent)]
        pub(crate) struct Fe(pub(crate) [$word; 5]);

        /// A number whose limbs are at most `LOOSE`.
        #[derive(Clone, Copy)]
        #[repr(transparent)]
        pub(crate) struct Loose(pub(crate) [$word; 5]);

        impl Fe {
            /// The same number.
            #[inline(always)]
            pub(crate) $($const)? fn loose(&self) -> Loose {
                Loose(self.0)
            }

            /// `self + other`
            #[inline(always)]
            pub(crate) $($const)? fn add(&self, other: &Fe) -> Loose {
                let (a, b) = (&self.0, &other.0);
                Loose([a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3], a[4] + b[4]])
            }

            /// `self - other`, plus 2·p, so that no limb is below zero.
            #[inline(always)]
            pub(crate) $($const)? fn sub(&self, other: &Fe) -> Loose {
                let (a, b) = (&self.0, &other.0);
                Loose([
                    a[0] + TWO_P[0] - b[0],
                    a[1] + TWO_P[1] - b[1],
                    a[2] + TWO_P[2] - b[2],
                    a[3] + TWO_P[3] - b[3],
                    a[4] + TWO_P[4] - b[4],
                ])
            }

            /// `self + 121665·e`
            #[inline(always)]
            pub(crate) $($const)? fn add_a24_times(&self, e: &Loose) -> Loose {
                let (a, e) = (&self.0, &e.0);
                let (c0, c1, c2, c3, c4) = (
                    wide(e[0], A24 << 13),
                    wide(e[1], A24 << 13),
                    wide(e[2], A24 << 13),
                    wide(e[3], A24 << 13),
                    wide(e[4], A24 << 13),
                );
                // What is above the 51 bits is short, and goes to the next limb.
                Loose([
                    a[0] + low(c0) + high(c4) * 19,
                    a[1] + low(c1) + high(c0),
                    a[2] + low(c2) + high(c1),
                    a[3] + low(c3) + high(c2),
                    a[4] + low(c4) + high(c3),
                ])
            }

            /// Two rounds of carries. In a round every limb gives what it has above 51
            /// bits to the next, and the highest gives it to the lowest, 19 times
            /// (2^255 = 19). All at once, not one after the other: there is less to
            /// wait for.
            #[inline(always)]
            $($const)? fn carry(c0: $double, c1: $double, c2: $double, c3: $double, c4: $double) -> Fe {
                let (d0, d1, d2, d3, d4) = (
                    low(c0) + high(c4) * 19,
                    low(c1) + high(c0),
                    low(c2) + high(c1),
                    low(c3) + high(c2),
                    low(c4) + high(c3),
                );
                Fe([
                    (d0 & MASK) + (d4 >> 51) * 19,
                    (d1 & MASK) + (d0 >> 51),
                    (d2 & MASK) + (d1 >> 51),
                    (d3 & MASK) + (d2 >> 51),
                    (d4 & MASK) + (d3 >> 51),
                ])
            }
        }

        impl Loose {
            /// The same number as an [`Fe`], after one round of carries.
            #[inline(always)]
            pub(crate) $($const)? fn tight(&self) -> Fe {
                let a = &self.0;
                Fe([
                    (a[0] & MASK) + (a[4] >> 51) * 19,
                    (a[1] & MASK) + (a[0] >> 51),
                    (a[2] & MASK) + (a[1] >> 51),
                    (a[3] & MASK) + (a[2] >> 51),
                    (a[4] & MASK) + (a[3] >> 51),
                ])
            }

            /// `self · other`
            #[inline(always)]
            pub(crate) $($const)? fn mul(&self, other: &Loose) -> Fe {
                let (a, b) = (&self.0, &other.0);
                let a = [a[0] << 6, a[1] << 6, a[2] << 6, a[3] << 6, a[4] << 6];
                let b = [b[0] << 7, b[1] << 7, b[2] << 7, b[3] << 7, b[4] << 7];
                // 2^255 = 19: what belongs above limb 4 is added at the bottom, 19 times.
                let (b1, b2, b3, b4) = (b[1] * 19, b[2] * 19, b[3] * 19, b[4] * 19);
                Fe::carry(
                    wide(a[0], b[0]) + wide(a[1], b4) + wide(a[2], b3) + wide(a[3], b2) + wide(a[4], b1),
                    wide(a[0], b[1]) + wide(a[1], b[0]) + wide(a[2], b4) + wide(a[3], b3) + wide(a[4], b2),
                    wide(a[0], b[2]) + wide(a[1], b[1]) + wide(a[2], b[0]) + wide(a[3], b4) + wide(a[4], b3),
                    wide(a[0], b[3]) + wide(a[1], b[2]) + wide(a[2], b[1]) + wide(a[3], b[0]) + wide(a[4], b4),
                    wide(a[0], b[4]) + wide(a[1], b[3]) + wide(a[2], b[2]) + wide(a[3], b[1]) + wide(a[4], b[0]),
                )
            }

            /// `self · self`
            #[inline(always)]
            pub(crate) $($const)? fn square(&self) -> Fe {
                let r = &self.0;
                let a = [r[0] << 6, r[1] << 6, r[2] << 6, r[3] << 6, r[4] << 6];
                // Twice as much: the product of two different limbs is there twice.
                let b = [r[0] << 7, r[1] << 7, r[2] << 7, r[3] << 7, r[4] << 7];
                let (b3, b4) = (b[3] * 19, b[4] * 19);
                Fe::carry(
                    wide(a[0], b[0]) + wide(b[1], b4) + wide(b[2], b3),
                    wide(b[0], b[1]) + wide(b[2], b4) + wide(a[3], b3),
                    wide(b[0], b[2]) + wide(a[1], b[1]) + wide(b[3], b4),
                    wide(b[0], b[3]) + wide(b[1], b[2]) + wide(a[4], b4),
                    wide(b[0], b[4]) + wide(b[1], b[3]) + wide(a[2], b[2]),
                )
            }
        }
    };
}
arithmetic!([const] u64, u128);

#[cfg(test)]
pub(crate) mod tests;

impl Fe {
    pub(crate) const ZERO: Self = Self([0; 5]);
    pub(crate) const ONE: Self = Self([1, 0, 0, 0, 0]);

    /// The number that four words of 64 bits stand for, the lowest first. The highest
    /// bit is ignored, and p and what is above it are taken for what they are modulo
    /// p, as RFC 7748 wants it for a u-coordinate.
    #[inline(always)]
    pub(crate) const fn from_words(w: &[u64; 4]) -> Self {
        Self([
            w[0] & MASK,
            (w[0] >> 51 | w[1] << 13) & MASK,
            (w[1] >> 38 | w[2] << 26) & MASK,
            (w[2] >> 25 | w[3] << 39) & MASK,
            (w[3] >> 12) & MASK,
        ])
    }

    /// The number, below p, in four words of 64 bits, the lowest first.
    #[inline(always)]
    pub(crate) const fn to_words(self) -> [u64; 4] {
        let mut l = self.0;
        // After this, limbs 1 to 4 have 51 bits, and limb 0 has at most 19 more than
        // that: the number is below 2^255 + 19, less than 2·p.
        let mut carry = 0;
        let mut i = 0;
        while i < 5 {
            l[i] += carry;
            carry = l[i] >> 51;
            l[i] &= MASK;
            i += 1;
        }
        l[0] += carry * 19;
        // Whether it is p or more: whether 19 more gives a carry out of bit 254. If
        // so, 19 more without that bit is p less.
        let mut q = 19;
        let mut i = 0;
        while i < 5 {
            q = (l[i] + q) >> 51;
            i += 1;
        }
        let mut carry = q * 19;
        let mut i = 0;
        while i < 5 {
            l[i] += carry;
            carry = l[i] >> 51;
            l[i] &= MASK;
            i += 1;
        }
        [
            l[0] | l[1] << 51,
            l[1] >> 13 | l[2] << 38,
            l[2] >> 26 | l[3] << 25,
            l[3] >> 39 | l[4] << 12,
        ]
    }

    /// `self · other`
    #[inline(always)]
    pub(crate) const fn times(&self, other: &Self) -> Self {
        self.loose().mul(&other.loose())
    }

    /// `self²`
    #[inline(always)]
    pub(crate) const fn squared(&self) -> Self {
        self.loose().square()
    }

    /// `2·self`
    #[inline(always)]
    pub(crate) const fn double(&self) -> Self {
        self.add(self).tight()
    }

    /// `self` squared `times` times, once at least.
    #[inline(always)]
    const fn square_times(&self, times: u32) -> Self {
        let mut x = self.squared();
        let mut i = 1;
        while i < times {
            x = x.squared();
            i += 1;
        }
        x
    }

    /// 1/self, and zero for zero, in constant time, by the division steps of
    /// `inverse.rs`: less time than [`Fe::invert`] on Zen 3 and Zen 5, and fewer
    /// instructions on those and on AArch64 (25 December 2026; the time on an ARM
    /// processor was not measured). [`Fe::invert`] is a `const fn`, for the table.
    #[inline(always)]
    pub(crate) fn inverse(&self) -> Self {
        Self::from_words(&crate::inverse::invert(&self.to_words()))
    }

    /// 1/self, and zero for zero: self^(p - 2), with p - 2 = 2^255 - 21.
    ///
    /// The chain of squarings and multiplications is the usual one for this p, as in
    /// D. J. Bernstein, "Curve25519: new Diffie-Hellman speed records" (PKC 2006):
    /// 254 squarings and 11 multiplications.
    pub(crate) const fn invert(&self) -> Self {
        // `xn` is self^(2^n - 1).
        let x1 = self;
        let e2 = x1.squared();
        let e9 = e2.square_times(2).times(x1);
        let e11 = e9.times(&e2);
        let x5 = e11.squared().times(&e9);
        let x10 = x5.square_times(5).times(&x5);
        let x20 = x10.square_times(10).times(&x10);
        let x40 = x20.square_times(20).times(&x20);
        let x50 = x40.square_times(10).times(&x10);
        let x100 = x50.square_times(50).times(&x50);
        let x200 = x100.square_times(100).times(&x100);
        let x250 = x200.square_times(50).times(&x50);
        // (2^250 - 1)·2^5 + 11
        x250.square_times(5).times(&e11)
    }
}

/// Four words of 64 bits, the lowest first.
#[inline(always)]
pub(crate) const fn words(bytes: &[u8; 32]) -> [u64; 4] {
    let mut words = [0; 4];
    let mut i = 0;
    while i < 32 {
        words[i / 8] |= (bytes[i] as u64) << (8 * (i % 8));
        i += 1;
    }
    words
}

/// The bytes of four words of 64 bits, the lowest first.
#[inline(always)]
pub(crate) fn bytes(words: &[u64; 4], out: &mut [u8; 32]) {
    for (out, word) in out.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *out = word.to_le_bytes();
    }
}
