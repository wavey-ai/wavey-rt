//! Multiples of the base point, from a table: the public key.
//!
//! The work is done on the twisted Edwards curve -x² + y² = 1 + d·x²·y², which is
//! the same group as Curve25519 written another way: the point (x, y) is the point
//! with u = (1 + y)/(1 - y) there (RFC 7748, section 4.1). Its additions are faster
//! than those of the ladder, and complete: one formula for all points, the neutral
//! point and doublings included.
//!
//! * The formulas, in extended coordinates (X : Y : Z : T) with x = X/Z, y = Y/Z
//!   and x·y = T/Z: H. Hisil, K. K.-H. Wong, G. Carter and E. Dawson, "Twisted
//!   Edwards curves revisited" (ASIACRYPT 2008), sections 3.1 and 3.3, for a = -1.
//! * The table and the signed digits: section 4 of D. J. Bernstein, N. Duif, T.
//!   Lange, P. Schwabe and B.-Y. Yang, "High-speed high-security signatures" (CHES
//!   2011). The scalar is written as Σ e[i]·16^i with -8 <= e[i] <= 8; row j of
//!   the table has m·16^(2j)·B for m = 1 to 8, as (y + x, y - x, 2d·x·y), of which
//!   one is read in constant time for each digit.
//!
//! The compiler makes the table, from the base point and the arithmetic of
//! [`crate::field`].

use crate::field::{Fe, Loose};
use secret_bytes::Mask;

/// 2·d, with d = -121665/121666.
const D2: Fe = Fe::from_words(&[
    0xebd6_9b94_26b2_f159,
    0x00e0_149a_8283_b156,
    0x198e_80f2_eef3_d130,
    0x2406_d9dc_56df_fce7,
]);

/// The base point: y = 4/5, and x the even one of its two (RFC 7748, section 4.1).
const BASE_X: Fe = Fe::from_words(&[
    0xc956_2d60_8f25_d51a,
    0x692c_c760_9525_a7b2,
    0xc0a4_e231_fdd6_dc5c,
    0x2169_36d3_cd6e_53fe,
]);
const BASE_Y: Fe = Fe::from_words(&[
    0x6666_6666_6666_6658,
    0x6666_6666_6666_6666,
    0x6666_6666_6666_6666,
    0x6666_6666_6666_6666,
]);

/// A point in extended coordinates.
#[derive(Clone, Copy)]
struct Point {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

/// A point with z = 1, as (y + x, y - x, 2d·x·y). In the table every limb is below
/// 2^51, which is what [`Entry::negate_if`] needs.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct Entry([[u64; 5]; 3]);

impl Point {
    const NEUTRAL: Self = Self {
        x: Fe::ZERO,
        y: Fe::ONE,
        z: Fe::ONE,
        t: Fe::ZERO,
    };

    /// `self + e`: 7 multiplications (Hisil and others, section 3.1, with k = 2d).
    #[inline(always)]
    const fn add(&self, e: &Loose3) -> Self {
        let a = self.y.sub(&self.x).mul(&e.0[1]);
        let b = self.y.add(&self.x).mul(&e.0[0]);
        let c = self.t.loose().mul(&e.0[2]);
        let d = self.z.double();
        let (e_, f, g, h) = (b.sub(&a), d.sub(&c), d.add(&c), b.add(&a));
        Self {
            x: e_.mul(&f),
            y: g.mul(&h),
            z: f.mul(&g),
            t: e_.mul(&h),
        }
    }

    /// The point of an entry, with Z = 4: (2·E, 2·H, 4, E·H) with E = 2x and H = 2y,
    /// which is what `NEUTRAL.add(entry)` gives, for one multiplication instead of 7.
    /// The first two numbers of an entry are below 2^51 also when it is negated.
    #[inline(always)]
    fn of_entry(e: &Entry) -> Self {
        let (plus, minus) = (Fe(e.0[0]), Fe(e.0[1]));
        let (e_, h) = (plus.sub(&minus), plus.add(&minus));
        Self {
            x: e_.tight().double(),
            y: h.tight().double(),
            z: Fe([4, 0, 0, 0, 0]),
            t: e_.mul(&h),
        }
    }

    /// `2·self`: 4 multiplications and 4 squarings (section 3.3, for a = -1), or 3
    /// and 4 without T if `T` is false, when the next is a doubling too, which does
    /// not read it. All four of E, F, G and H are the negatives of those of the paper,
    /// so that their products are the same and no sum of three numbers is needed.
    #[inline(always)]
    const fn double<const T: bool>(&self) -> Self {
        let a = self.x.squared();
        let b = self.y.squared();
        let c = self.z.squared().double();
        let s = self.x.add(&self.y).square();
        let h = a.add(&b);
        let e = h.tight().sub(&s);
        let g = a.sub(&b);
        let f = c.add(&g.tight());
        Self {
            x: e.mul(&f),
            y: g.mul(&h),
            z: f.mul(&g),
            t: if T { e.mul(&h) } else { Fe::ZERO },
        }
    }

    /// (y + x, y - x, 2d·x·y) of the point, given 1/z.
    const fn entry(&self, z_inverse: &Fe) -> Entry {
        let x = self.x.times(z_inverse);
        let y = self.y.times(z_inverse);
        let xy2d = x.times(&y).times(&D2);
        Entry([
            Fe::from_words(&y.add(&x).tight().to_words()).0,
            Fe::from_words(&y.sub(&x).tight().to_words()).0,
            Fe::from_words(&xy2d.to_words()).0,
        ])
    }
}

/// An entry as factors of a multiplication.
#[derive(Clone, Copy)]
struct Loose3([Loose; 3]);

impl Entry {
    #[inline(always)]
    const fn loose(&self) -> Loose3 {
        Loose3([Loose(self.0[0]), Loose(self.0[1]), Loose(self.0[2])])
    }

    /// The negative of the point if `negative`: (y - x, y + x, -2d·x·y).
    #[inline(always)]
    fn negate_if(&self, negative: Mask) -> Entry {
        let mut e = *self;
        let [plus, minus, xy2d] = &mut e.0;
        negative.swap(plus, minus);
        // Below 2^51 each, so that 2·p minus them is below LOOSE.
        let negated = Fe::ZERO.sub(&Fe(*xy2d));
        negative.assign(xy2d, &negated.0);
        e
    }
}

/// The table: `TABLE[j][m - 1]` is m·16^(2j)·B, as the limbs of (y + x, y - x,
/// 2d·x·y), each below 2^51.
static TABLE: [[[u64; 15]; 8]; 32] = table();

/// Makes [`TABLE`]: the points in extended coordinates, then all their z inverted
/// at once, with one inversion (P. L. Montgomery, "Speeding the Pollard and elliptic
/// curve methods of factorization", Mathematics of Computation 48, 1987, section
/// 10.3.1), which keeps the work of the compiler small.
const fn table() -> [[[u64; 15]; 8]; 32] {
    let mut points = [[Point::NEUTRAL; 8]; 32];
    let mut row = Point {
        x: BASE_X,
        y: BASE_Y,
        z: Fe::ONE,
        t: BASE_X.times(&BASE_Y),
    };
    let mut j = 0;
    while j < 32 {
        let first = Point::entry(&row, &Fe::ONE).loose();
        points[j][0] = row;
        let mut m = 1;
        while m < 8 {
            points[j][m] = points[j][m - 1].add(&first);
            m += 1;
        }
        // 16^2 times as much for the next row.
        let mut i = 0;
        while i < 8 {
            row = row.double::<false>();
            i += 1;
        }
        // `double` does not compute T, so z is made 1 again.
        row = {
            let z = row.z.invert();
            let (x, y) = (row.x.times(&z), row.y.times(&z));
            Point {
                x,
                y,
                z: Fe::ONE,
                t: x.times(&y),
            }
        };
        j += 1;
    }
    // products[i] is the product of the z of points 0 to i.
    let mut products = [Fe::ONE; 256];
    let mut product = Fe::ONE;
    let mut i = 0;
    while i < 256 {
        product = product.times(&points[i / 8][i % 8].z);
        products[i] = product;
        i += 1;
    }
    let mut inverse = product.invert();
    let mut table = [[[0; 15]; 8]; 32];
    let mut i = 256;
    while i > 0 {
        i -= 1;
        let point = &points[i / 8][i % 8];
        let z_inverse = if i == 0 {
            inverse
        } else {
            inverse.times(&products[i - 1])
        };
        inverse = inverse.times(&point.z);
        let entry = point.entry(&z_inverse).0;
        let mut k = 0;
        while k < 15 {
            table[i / 8][i % 8][k] = entry[k / 5][k % 5];
            k += 1;
        }
    }
    table
}

/// The signed digits of a scalar below 2^255: Σ e[i]·16^i, -8 <= e[i] <= 8.
#[inline(always)]
fn digits(scalar: &[u8; 32]) -> [i8; 64] {
    let mut e = [0i8; 64];
    for (i, b) in scalar.iter().enumerate() {
        e[2 * i] = (b & 15) as i8;
        e[2 * i + 1] = (b >> 4) as i8;
    }
    // Each digit from 8 on gives 16 to the next. The top one gets at most 1, and is
    // below 8 before, as the scalar is below 2^255.
    let mut carry = 0;
    for d in &mut e[..63] {
        *d += carry;
        carry = (*d + 8) >> 4;
        *d -= carry << 4;
    }
    e[63] += carry;
    e
}

/// `e·16^(2j)·B`, from row j of the table, without a branch or an address that
/// depends on e: all eight entries of the row are read.
#[inline(always)]
fn look_up(j: usize, e: i8) -> Entry {
    let negative = Mask::from_bit((e as u8 >> 7).into());
    let magnitude = u64::from(negative.select(e.wrapping_neg(), e) as u8);
    // For 0 no entry is taken, and the row stays all zero; the neutral point is
    // (1, 1, 0).
    let mut row = [0u64; 15];
    Mask::look_up(&TABLE[j], magnitude.wrapping_sub(1), &mut row);
    let one = Mask::is_zero(magnitude).select(1, 0);
    row[0] |= one;
    row[5] |= one;
    let numbers = <[[u64; 5]; 3]>::try_from(row.as_chunks::<5>().0).expect("three numbers");
    Entry(numbers).negate_if(negative)
}

/// The u-coordinate of scalar·B, in words. The scalar is clamped: a multiple of 8,
/// below 2^255.
#[inline(always)]
pub(crate) fn base_multiple(scalar: &[u8; 32]) -> [u64; 4] {
    let e = digits(scalar);
    // Σ over the odd digits, times 16, plus Σ over the even ones.
    let mut sum = Point::of_entry(&look_up(0, e[1]));
    for j in 1..32 {
        sum = sum.add(&look_up(j, e[2 * j + 1]).loose());
    }
    sum = sum
        .double::<false>()
        .double::<false>()
        .double::<false>()
        .double::<true>();
    for j in 0..32 {
        sum = sum.add(&look_up(j, e[2 * j]).loose());
    }
    // u = (1 + y)/(1 - y) = (Z + Y)/(Z - Y). Never a division by zero: y = 1 only
    // for the neutral point, and scalar·B is not that, as B has a prime order of
    // more than 2^252 and the scalar is a multiple of 8, not of it, and not zero.
    let numerator = sum.z.add(&sum.y);
    let denominator = sum.z.sub(&sum.y).tight();
    numerator.mul(&denominator.invert().loose()).to_words()
}

#[cfg(test)]
mod tests {
    use super::{digits, Fe, TABLE};
    use crate::reference;

    /// Every entry of the table is the multiple that it should be: its u-coordinate is
    /// what the ladder gives for that scalar, and its third number is 2d·x·y.
    #[test]
    fn table() {
        for (j, row) in TABLE.iter().enumerate() {
            for (m, entry) in row.iter().enumerate() {
                let limbs = |i: usize| Fe(entry[5 * i..5 * i + 5].try_into().unwrap());
                assert!(entry.iter().all(|l| *l < 1 << 51));
                let (plus, minus, xy2d) = (limbs(0), limbs(1), limbs(2));
                let half = Fe::from_words(&[2, 0, 0, 0]).invert();
                let y = plus.add(&minus).tight().times(&half);
                let x = plus.sub(&minus).tight().times(&half);
                let u = Fe::ONE
                    .add(&y)
                    .tight()
                    .times(&Fe::ONE.sub(&y).tight().invert());
                // (m + 1)·2^(8j)
                let mut scalar = [0u64; 4];
                scalar[j / 8] = (m as u64 + 1) << (8 * (j % 8));
                let want = crate::ladder::scalar(&scalar, &[9, 0, 0, 0]);
                assert_eq!(u.to_words(), want, "{j} {m}");
                assert_eq!(x.times(&y).times(&super::D2).to_words(), xy2d.to_words());
            }
        }
    }

    /// Σ e[i]·16^i is the scalar, and every digit is within -8 to 8.
    #[test]
    fn digits_are_right() {
        let mut state = 3;
        let mut scalars = vec![[0u8; 32], [0xff; 32], [0x88; 32], [0x77; 32], [0x08; 32]];
        for _ in 0..2000 {
            scalars.push(core::array::from_fn(|_| reference::next(&mut state) as u8));
        }
        for mut s in scalars {
            s[31] &= 0x7f;
            let e = digits(&s);
            assert!(e.iter().all(|d| (-8..=8).contains(d)));
            // From the top: v = 16·v + e[i], modulo p, against the bytes.
            let mut v = [0u64; 4];
            for d in e.iter().rev() {
                v = reference::mul(&v, &[16, 0, 0, 0]);
                let magnitude = [u64::from(d.unsigned_abs()), 0, 0, 0];
                v = if *d < 0 {
                    reference::sub(&v, &magnitude)
                } else {
                    reference::add(&v, &magnitude)
                };
            }
            assert_eq!(v, reference::reduce(&crate::field::words(&s)));
        }
    }
}
