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
//! [`crate::field`]. It holds words below p, 24 KiB, 384 lines of 64 bytes, and every
//! kernel reads all of it twice, a row at a time (as the Ed25519 of Blood does, whose
//! table has the same shape); a 30 KiB one of 51-bit limbs came before.
//!
//! With AVX2 or AVX-512 IFMA (`base_multiple_four`), a point is (Y, X, Z, T) in four
//! lanes, and an addition or a doubling is two multiplications of four numbers. The
//! sum starts from the neutral point, to which the first entry is added like the
//! others, so that there is one loop.

use crate::field::{Fe, Loose};
#[cfg(any(target_arch = "x86_64", test))]
use crate::four::Four;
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

/// A point with z = 1, as (y + x, y - x, 2d·x·y), in limbs below 2^51.
#[derive(Clone, Copy)]
struct Entry([Fe; 3]);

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
    #[inline(always)]
    fn of_entry(e: &Entry) -> Self {
        let [plus, minus, _] = e.0;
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

    /// (y + x, y - x, 2d·x·y) of the point, given 1/z, in words below p.
    const fn entry(&self, z_inverse: &Fe) -> [u64; 12] {
        let x = self.x.times(z_inverse);
        let y = self.y.times(z_inverse);
        let plus = y.add(&x).tight().to_words();
        let minus = y.sub(&x).tight().to_words();
        let xy2d = x.times(&y).times(&D2).to_words();
        let mut words = [0; 12];
        let mut i = 0;
        while i < 4 {
            words[i] = plus[i];
            words[4 + i] = minus[i];
            words[8 + i] = xy2d[i];
            i += 1;
        }
        words
    }
}

/// An entry as factors of a multiplication.
#[derive(Clone, Copy)]
struct Loose3([Loose; 3]);

impl Entry {
    /// The three numbers of [`look_up`]. Each is below 2^255, so that its limbs are
    /// below 2^51.
    #[inline(always)]
    const fn of_words(w: &[[u64; 4]; 3]) -> Self {
        Self([
            Fe::from_words(&w[0]),
            Fe::from_words(&w[1]),
            Fe::from_words(&w[2]),
        ])
    }

    #[inline(always)]
    const fn loose(&self) -> Loose3 {
        Loose3([self.0[0].loose(), self.0[1].loose(), self.0[2].loose()])
    }
}

/// The table: `TABLE[j][m - 1]` is m·16^(2j)·B, as the words of (y + x, y - x,
/// 2d·x·y), each below p: 96 bytes an entry, 768 a row, 24 KiB in all. One table
/// for every kernel, in the shortest form, as a server that makes one key now and
/// then finds it in no cache; each kernel puts the entry that it has chosen into its
/// own form.
static TABLE: [[[u64; 12]; 8]; 32] = table();

/// Makes [`TABLE`]: the points in extended coordinates, then all their z inverted
/// at once, with one inversion (P. L. Montgomery, "Speeding the Pollard and elliptic
/// curve methods of factorization", Mathematics of Computation 48, 1987, section
/// 10.3.1), which keeps the work of the compiler small.
const fn table() -> [[[u64; 12]; 8]; 32] {
    let mut points = [[Point::NEUTRAL; 8]; 32];
    let mut row = Point {
        x: BASE_X,
        y: BASE_Y,
        z: Fe::ONE,
        t: BASE_X.times(&BASE_Y),
    };
    let mut j = 0;
    while j < 32 {
        let w = Point::entry(&row, &Fe::ONE);
        let first = Entry::of_words(&[
            [w[0], w[1], w[2], w[3]],
            [w[4], w[5], w[6], w[7]],
            [w[8], w[9], w[10], w[11]],
        ])
        .loose();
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
    let mut table = [[[0; 12]; 8]; 32];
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
        table[i / 8][i % 8] = point.entry(&z_inverse);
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

/// p = 2^255 - 19, in words.
const P: [u64; 4] = [0xffff_ffff_ffff_ffed, u64::MAX, u64::MAX, u64::MAX >> 1];

/// How a row of the table is read: every entry of it, whatever the index.
trait Rows: Copy {
    /// Row `index` of `table`, or zeroes if there is none.
    fn select_row(self, table: &[[u64; 12]; 8], index: u64) -> [u64; 12];
}

/// With what every processor of its kind has: SSE2 on x86-64, where the compiler
/// leaves the loop of [`Mask::look_up`] as it is, else that loop.
#[derive(Clone, Copy)]
struct Portable;

impl Rows for Portable {
    #[inline(always)]
    fn select_row(self, table: &[[u64; 12]; 8], index: u64) -> [u64; 12] {
        #[cfg(target_arch = "x86_64")]
        {
            crate::lanes::select_row_sse2(table, index)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let mut row = [0; 12];
            Mask::look_up(table, index, &mut row);
            row
        }
    }
}

#[cfg(any(target_arch = "x86_64", test))]
impl<F: Four> Rows for F {
    #[inline(always)]
    fn select_row(self, table: &[[u64; 12]; 8], index: u64) -> [u64; 12] {
        Four::select_row(self, table, index)
    }
}

/// `e·16^(2j)·B` as (y + x, y - x, 2d·x·y), in words below 2^255, from row j of the
/// table, without a branch or an address that depends on e: all eight entries of
/// the row are read. Its negative is (y - x, y + x, p - 2d·x·y).
#[inline(always)]
fn look_up<S: Rows>(s: S, j: usize, e: i8) -> [[u64; 4]; 3] {
    let negative = Mask::from_bit((e as u8 >> 7).into());
    let magnitude = u64::from(negative.select(e.wrapping_neg(), e) as u8);
    // For 0 no entry is taken, and the row stays all zero; the neutral point is
    // (1, 1, 0).
    let mut row = s.select_row(&TABLE[j], magnitude.wrapping_sub(1));
    let one = Mask::is_zero(magnitude).select(1, 0);
    row[0] |= one;
    row[4] |= one;
    let [mut plus, mut minus, mut xy2d] =
        <[[u64; 4]; 3]>::try_from(row.as_chunks::<4>().0).expect("three numbers");
    negative.swap(&mut plus, &mut minus);
    // p - 2d·x·y: 2d·x·y is below p, so this is from 1 to p, below 2^255.
    let mut negated = [0u64; 4];
    let mut borrow = 0;
    for i in 0..4 {
        let (d, b1) = P[i].overflowing_sub(xy2d[i]);
        let (d, b2) = d.overflowing_sub(borrow);
        negated[i] = d;
        borrow = u64::from(b1 | b2);
    }
    negative.assign(&mut xy2d, &negated);
    [plus, minus, xy2d]
}

/// u = (1 + y)/(1 - y) = (Z + Y)/(Z - Y), in words. Never a division by zero: y = 1
/// only for the neutral point, and scalar·B is not that, as B has a prime order of
/// more than 2^252 and the scalar is a multiple of 8, not of it, and not zero.
#[inline(always)]
fn u_of(y: &Fe, z: &Fe) -> [u64; 4] {
    let numerator = z.add(y);
    let denominator = z.sub(y).tight();
    numerator.mul(&denominator.inverse().loose()).to_words()
}

/// The u-coordinate of scalar·B, in words. The scalar is clamped: a multiple of 8,
/// below 2^255.
#[inline(always)]
pub(crate) fn base_multiple(scalar: &[u8; 32]) -> [u64; 4] {
    let e = digits(scalar);
    let entry = |j: usize, e: i8| Entry::of_words(&look_up(Portable, j, e));
    // Σ over the odd digits, times 16, plus Σ over the even ones.
    let mut sum = Point::of_entry(&entry(0, e[1]));
    for j in 1..32 {
        sum = sum.add(&entry(j, e[2 * j + 1]).loose());
    }
    sum = sum
        .double::<false>()
        .double::<false>()
        .double::<false>()
        .double::<true>();
    for j in 0..32 {
        sum = sum.add(&entry(j, e[2 * j]).loose());
    }
    u_of(&sum.y, &sum.z)
}

/// The order of lanes `l` as the immediate of [`Four::permute`].
#[cfg(any(target_arch = "x86_64", test))]
const fn order(l: [i32; 4]) -> i32 {
    l[0] | l[1] << 2 | l[2] << 4 | l[3] << 6
}

/// The immediate of [`Four::blend`] that takes the lanes `l` from the second.
#[cfg(any(target_arch = "x86_64", test))]
const fn second(l: [bool; 4]) -> i32 {
    let mut m = 0;
    let mut i = 0;
    while i < 4 {
        if l[i] {
            m |= 0b11 << (2 * i);
        }
        i += 1;
    }
    m
}

/// The same with four numbers side by side: a point is (Y, X, Z, T) in the lanes, and
/// an addition is two multiplications of four numbers, the second of the products of
/// the first. That the formulas of Hisil and others go four ways is in their paper
/// (section 4); the lanes here are our own.
#[cfg(any(target_arch = "x86_64", test))]
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
#[inline(always)]
pub(crate) fn base_multiple_four<F: Four>(f: F, scalar: &[u8; 32]) -> [u64; 4] {
    let e = digits(scalar);
    let one = [1, 0, 0, 0];
    // The neutral point, to which the first entry is added like the others.
    let mut sum = f.load(&[one, [0; 4], one, [0; 4]]);
    for j in 0..32 {
        sum = add_four(f, sum, entry_four(f, j, e[2 * j + 1]));
    }
    for _ in 0..4 {
        sum = double_four(f, sum);
    }
    for j in 0..32 {
        sum = add_four(f, sum, entry_four(f, j, e[2 * j]));
    }
    let [y, _, z, _] = f.to_scalars(sum);
    u_of(&y.tight(), &z.tight())
}

/// The entry for `e` in row j as the factors of the first multiplication of
/// [`add_four`]: (y + x, y - x, 2, 2d·x·y).
#[cfg(any(target_arch = "x86_64", test))]
#[inline(always)]
fn entry_four<F: Four>(f: F, j: usize, e: i8) -> F::Loose {
    let [plus, minus, xy2d] = look_up(f, j, e);
    f.loose(f.load(&[plus, minus, [2, 0, 0, 0], xy2d]))
}

/// `p + q`, p = (Y, X, Z, T) and q from [`entry_four`]: [`Point::add`] four ways.
#[cfg(any(target_arch = "x86_64", test))]
#[inline(always)]
pub(crate) fn add_four<F: Four>(f: F, p: F::Tight, q: F::Loose) -> F::Tight {
    // (Y + X, Y - X, Z, T)
    let s = f.low_high(f.sums_and_differences(p), f.loose(p));
    // (B, A, D, C) of `Point::add`
    let products = f.mul(s, q);
    // (H, E, G, F)
    let u = f.sums_and_differences(products);
    // (G·H, E·F, F·G, E·H) = (Y, X, Z, T)
    f.mul(
        f.permute::<{ order([2, 1, 3, 1]) }>(u),
        f.permute::<{ order([0, 3, 2, 0]) }>(u),
    )
}

/// `2·p`, p = (Y, X, Z, T): [`Point::double`] four ways, with T.
#[cfg(any(target_arch = "x86_64", test))]
#[inline(always)]
pub(crate) fn double_four<F: Four>(f: F, p: F::Tight) -> F::Tight {
    // (X, Y, Z, Z) and (Y + X, Y - X, 2·Z, 0)
    let a = f.loose(f.permute_tight::<{ order([1, 0, 2, 2]) }>(p));
    let s = f.sums_and_differences(f.permute_tight::<{ order([0, 1, 2, 2]) }>(p));
    // (X, Y, X + Y, Z) and (X, Y, X + Y, 2·Z)
    let v = f.blend::<{ second([false, false, true, false]) }>(a, f.permute::<0>(s));
    let w = f.blend::<{ second([false, false, false, true]) }>(
        v,
        f.permute::<{ order([0, 0, 0, 2]) }>(s),
    );
    // (a, b, s, c) of `Point::double`: (X², Y², (X + Y)², 2·Z²)
    let squares = f.mul(v, w);
    // (h, g) = (a + b, a - b) in lanes 0 and 1
    let t = f.tight(f.sums_and_differences(squares));
    // (h, s, c, g), and then e = h - s and f = c + g in lanes 1 and 2
    let z = f.blend_tight::<{ second([false, true, true, false]) }>(
        f.permute_tight::<{ order([0, 0, 0, 1]) }>(t),
        f.permute_tight::<{ order([0, 2, 3, 0]) }>(squares),
    );
    let q = f.sums_and_differences(z);
    // (g·h, e·f, f·g, e·h) = (Y, X, Z, T)
    let t = f.loose(t);
    f.mul(
        f.blend::<{ second([false, true, true, true]) }>(
            f.permute::<{ order([1, 0, 0, 0]) }>(t),
            f.permute::<{ order([0, 1, 2, 1]) }>(q),
        ),
        f.blend::<{ second([false, true, false, false]) }>(
            f.permute::<{ order([0, 0, 1, 0]) }>(t),
            f.permute::<{ order([0, 2, 0, 0]) }>(q),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::{base_multiple, digits, look_up, Fe, Portable, P, TABLE};
    use crate::reference;

    /// Every entry of the table is the multiple that it should be: its u-coordinate is
    /// what the ladder gives for that scalar, and its third number is 2d·x·y. Every
    /// number is below p.
    #[test]
    fn table() {
        let below_p = |w: &[u64]| reference::reduce(w) == w;
        for (j, row) in TABLE.iter().enumerate() {
            for (m, entry) in row.iter().enumerate() {
                let words = |i: usize| -> [u64; 4] { entry[4 * i..4 * i + 4].try_into().unwrap() };
                assert!((0..3).all(|i| below_p(&words(i))), "{j} {m}");
                let (plus, minus, xy2d) = (
                    Fe::from_words(&words(0)),
                    Fe::from_words(&words(1)),
                    Fe::from_words(&words(2)),
                );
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

    /// The look-up gives the entry, its negative, or the neutral point (1, 1, 0).
    #[test]
    fn look_up_of_every_digit() {
        for (j, row) in TABLE.iter().enumerate() {
            assert_eq!(
                look_up(Portable, j, 0),
                [[1, 0, 0, 0], [1, 0, 0, 0], [0; 4]]
            );
            for e in 1..=8i8 {
                let entry = &row[e as usize - 1];
                let words = |i: usize| -> [u64; 4] { entry[4 * i..4 * i + 4].try_into().unwrap() };
                assert_eq!(look_up(Portable, j, e), [words(0), words(1), words(2)]);
                let negative = look_up(Portable, j, -e);
                assert_eq!([negative[0], negative[1]], [words(1), words(0)]);
                // -2d·x·y, from 1 to p.
                assert_eq!(reference::add(&negative[2], &words(2)), [0; 4]);
                let below_p = reference::reduce(&negative[2]) == negative[2];
                assert!((below_p && negative[2] != [0; 4]) || negative[2] == P);
            }
        }
    }

    /// Scalars for the kernels to agree on: clamped ones, and some whose digits are
    /// all 8, all -8 or have runs of zeroes.
    pub(crate) fn scalars() -> Vec<[u8; 32]> {
        let mut state = 11;
        let mut all = vec![
            [0u8; 32], [0xff; 32], [0x88; 32], [0x77; 32], [0x08; 32], [0x80; 32], [0xf8; 32],
        ];
        let mut sparse = [0u8; 32];
        sparse[16] = 0x10;
        all.push(sparse);
        for _ in 0..2000 {
            all.push(core::array::from_fn(|_| reference::next(&mut state) as u8));
        }
        for s in &mut all {
            s[0] &= 248;
            s[31] &= 127;
            s[31] |= 64;
        }
        all
    }

    /// The fixed base agrees with the ladder.
    #[test]
    fn base_multiple_is_x25519_of_9() {
        for (i, s) in scalars().iter().enumerate().take(300) {
            let k = crate::field::words(s);
            assert_eq!(
                base_multiple(s),
                crate::ladder::scalar(&k, &[9, 0, 0, 0]),
                "{i}"
            );
        }
    }

    /// Every kernel of the fixed base gives what the scalar one gives.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn kernels_agree() {
        use crate::lanes::{avx2, ifma};
        let avx2 = avx2::Cpu::detect();
        let ifma = ifma::Cpu::detect();
        if avx2.is_none() {
            eprintln!("SKIPPED: no AVX2 here");
        }
        if ifma.is_none() {
            eprintln!("SKIPPED: no AVX-512 IFMA here");
        }
        for s in scalars() {
            let want = base_multiple(&s);
            if let Some(cpu) = avx2 {
                // SAFETY: `cpu` shows that the processor has AVX2.
                let got = unsafe { crate::kernel::base_multiple_avx2(cpu, &s) };
                assert_eq!(got, want, "{s:02x?}");
            }
            if let Some(cpu) = ifma {
                // SAFETY: `cpu` shows that the processor has what is enabled.
                let got = unsafe { crate::kernel::base_multiple_ifma(cpu, &s) };
                assert_eq!(got, want, "{s:02x?}");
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
