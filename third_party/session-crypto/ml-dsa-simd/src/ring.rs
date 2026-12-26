//! Arithmetic modulo q, on polynomials of 256 coefficients (FIPS 204, 2.3 to 2.5,
//! 7.4 to 7.6 and Appendix A).
//!
//! # Constant time
//!
//! All of this may be given secrets. There is no branch, no index and no division
//! on a coefficient in the source, but that is not enough: a compiler that sees
//! `(x >> 31) & Q` may make a branch of it, and has done so in other libraries
//! (RUSTSEC-2026-0707, RUSTSEC-2026-0710). So what could be taken for a yes or no
//! goes through [`hide`], after which the compiler does not know that it is one;
//! the rest is additions, multiplications and shifts.
//!
//! # Vectors
//!
//! There are no intrinsics. The loops are written so that the compiler makes
//! vector code of them, over rows of 16 coefficients, and [`vectorised`] has it do
//! so twice on x86-64: once for every processor, once for those with AVX2. It is
//! the same source, and the same tests are about it.

use core::hint::black_box;
use keccak_simd::{SHAKE128_RATE, SHAKE256_RATE};
use secret_bytes::Mask;

/// Coefficients of a polynomial.
pub const N: usize = 256;

/// The modulus, 2^23 - 2^13 + 1.
pub const Q: i32 = 8_380_417;

/// Bits that are dropped from t.
pub const D: u32 = 13;

/// The low-order rounding range for ML-DSA-65: (q - 1) / 32.
pub const GAMMA2: i32 = (Q - 1) / 32;

/// The coefficients of a polynomial, or of its number-theoretic transform; those
/// of a transform are in the order that [`in_place`] gives.
pub type Poly = [i32; N];

/// Room for the halves of the bytes of a block of SHAKE256, in whole pieces of 64.
pub const HALVES: usize = (2 * SHAKE256_RATE).next_multiple_of(64);

/// How many coefficients the loops take at a time.
const ROW: usize = 16;
type Row = [i32; ROW];

/// Compiles functions twice on x86-64, the second time with AVX2, and calls that
/// one if the processor has it. This is the only `unsafe` of the crate.
macro_rules! vectorised {
    ($($(#[$attribute:meta])* pub fn $name:ident($($arg:ident: $t:ty),* $(,)?) $(-> $r:ty)? $body:block)*) => {$(
        $(#[$attribute])*
        pub fn $name($($arg: $t),*) $(-> $r)? {
            #[inline(always)]
            fn everywhere($($arg: $t),*) $(-> $r)? $body

            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2")]
                fn with_avx2($($arg: $t),*) $(-> $r)? {
                    everywhere($($arg),*)
                }
                if std::arch::is_x86_feature_detected!("avx2") && !as_if_there_was_no_avx2() {
                    // SAFETY: the processor has AVX2, and that is all it needs.
                    return unsafe { with_avx2($($arg),*) };
                }
            }
            everywhere($($arg),*)
        }
    )*};
}

#[cfg(any(test, secret_bytes_memcheck))]
std::thread_local! {
    /// For the tests of the code for every processor, on one that has more.
    pub static WITHOUT_AVX2: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Never, outside of tests.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn as_if_there_was_no_avx2() -> bool {
    #[cfg(any(test, secret_bytes_memcheck))]
    return WITHOUT_AVX2.get();
    #[cfg(not(any(test, secret_bytes_memcheck)))]
    false
}

// ---------------------------------------------------------------------------
// Numbers
// ---------------------------------------------------------------------------

/// q^-1 modulo 2^32, by Newton's iteration: each step doubles the bits that are
/// right, of which there are 3 at first, as Q * Q = 1 modulo 8.
const Q_INVERSE: i32 = {
    let mut x = Q;
    let mut i = 0;
    while i < 4 {
        x = x.wrapping_mul(2i32.wrapping_sub(Q.wrapping_mul(x)));
        i += 1;
    }
    assert!(Q.wrapping_mul(x) == 1);
    x
};

/// The upper half of a product.
#[inline(always)]
const fn high(a: i32, b: i32) -> i32 {
    ((a as i64 * b as i64) >> 32) as i32
}

/// What [`multiply`] needs besides `b`.
#[inline(always)]
const fn low(b: i32) -> i32 {
    b.wrapping_mul(Q_INVERSE)
}

/// `a * b / 2^32` modulo q, between -q and q, if `a * b` is at most `2^31 * q` in
/// absolute value; `b_low` is `low(b)`.
///
/// Montgomery's reduction with signed numbers, in the form of Seiler ("Faster AVX2
/// optimized NTT multiplication for Ring-LWE lattice cryptography", 2018): `t` is
/// `a * b / q` modulo 2^32, so `a * b` and `t * q` have the same lower half, and
/// the difference of the upper halves is `(a * b - t * q) / 2^32`, without a
/// borrow.
#[inline(always)]
const fn multiply(a: i32, b: i32, b_low: i32) -> i32 {
    let t = a.wrapping_mul(b_low);
    high(a, b) - high(t, Q)
}

/// Congruent to `a`, and small: at most `2^22 + 8191 * |a / 2^23|` rounded up, in
/// absolute value, which is below 6.3 million for every `a` below `2^31 - 2^22`.
///
/// `a / q`, rounded, with 2^23 for q, which is q + 8191: as `reduce32` in the
/// reference implementation of CRYSTALS-Dilithium does it.
#[inline(always)]
const fn reduce(a: i32) -> i32 {
    let t = (a + (1 << 22)) >> 23;
    a - t * Q
}

/// Afterwards the compiler does not know what is in `x`, nor from what it was made.
/// The address is given away, so that anything may have been written there, but the
/// vectors stay vectors.
#[inline(always)]
fn hide(x: &mut Row) {
    black_box(x);
}

/// All ones for the negative ones of `x`, else zero; and the compiler does not
/// know that it is one of the two.
#[inline(always)]
fn negative(x: &mut Row) {
    for x in x.iter_mut() {
        *x >>= 31;
    }
    hide(x);
}

/// Congruent to `x`, from 0 to q - 1, for `x` as [`reduce`] takes it.
#[inline(always)]
fn canonical_row(x: &mut Row) {
    for x in x.iter_mut() {
        *x = reduce(*x);
    }
    let mut mask = *x;
    negative(&mut mask);
    for (x, mask) in x.iter_mut().zip(&mask) {
        *x += mask & Q;
    }
}

/// How often `2 * gamma2` goes into a number from 0 to q - 1, to the nearest, and
/// down from half-way: from 0 to 16, where 16 is for those that are so close to q
/// that they count as negative (Algorithm 36, line 3).
///
/// That is `r + gamma2 - 1` divided by `2 * gamma2`, rounded down. There is no
/// division (RUSTSEC-2025-0144): `2 * gamma2` is 1023 * 2^9, and dividing by one
/// less than a power of 2 takes two shifts. With `x = 1023 * a + b`, `b` below 1023
/// and `a` no more than 1023, `x >> 10` is `a`, or `a - 1` if `b` is less than `a`;
/// so `x + (x >> 10) + 1` is `1024 * a + b + 1`, or `1024 * a + b`, and in both cases
/// `a` is what is left of it after a shift by 10. A test looks at each of the q
/// numbers.
#[inline(always)]
const fn quotient(r: i32) -> i32 {
    const { assert!(2 * GAMMA2 == 1023 << 9) };
    let x = (r + GAMMA2 - 1) >> 9;
    (x + (x >> 10) + 1) >> 10
}

/// `r1` of `Decompose` (Algorithm 36), given the [`quotient`].
#[inline(always)]
const fn high_part(quotient: i32) -> i32 {
    quotient & 15
}

/// `r0` of `Decompose`, given `r` and its [`quotient`]: one less if that is 16.
#[inline(always)]
const fn low_part(r: i32, quotient: i32) -> i32 {
    r - quotient * (2 * GAMMA2) - (quotient >> 4)
}

// ---------------------------------------------------------------------------
// The number-theoretic transform
// ---------------------------------------------------------------------------

/// Factors for the butterflies of four layers. Group `g` of the layer that has
/// `m` = 1, 2, 4 or 8 groups takes row `m + g`; row 0 is not used.
struct Factors {
    value: [Row; ROW],
    /// `low(value)`.
    low: [Row; ROW],
}

/// The array `zetas` of Appendix B, `1753^BitRev8(k)`, times 2^32 for
/// [`multiply`], modulo q and closest to zero.
const ZETAS: [i32; N] = {
    const fn times(a: i64, b: i64) -> i64 {
        a * b % Q as i64
    }
    let mut zetas = [0; N];
    let mut k = 0;
    while k < N {
        let mut z = (1 << 32) % Q as i64;
        let mut power = 1753;
        let mut bit = 8;
        while bit > 0 {
            bit -= 1;
            if (k >> bit) & 1 == 1 {
                z = times(z, power);
            }
            power = times(power, power);
        }
        zetas[k] = if z > Q as i64 / 2 { z - Q as i64 } else { z } as i32;
        k += 1;
    }
    zetas
};

/// For the layers in which the groups are whole rows (`columns` is false), or lie
/// within what was a row before [`transpose`] (`columns` is true).
///
/// Counted through all of the 256 coefficients, group `g` of a layer with `m`
/// groups takes `zetas[m + g]` going forward (Algorithm 41) and
/// `-zetas[2 * m - 1 - g]` going back (Algorithm 42).
const fn factors(columns: bool, back: bool) -> Factors {
    let mut f = Factors {
        value: [[0; ROW]; ROW],
        low: [[0; ROW]; ROW],
    };
    let mut m = 1;
    while m < ROW {
        let mut g = 0;
        while g < m {
            let mut column = 0;
            while column < ROW {
                let (m_all, g_all) = if columns {
                    (ROW * m, column * m + g)
                } else {
                    (m, g)
                };
                let z = if back {
                    -ZETAS[2 * m_all - 1 - g_all]
                } else {
                    ZETAS[m_all + g_all]
                };
                f.value[m + g][column] = z;
                f.low[m + g][column] = low(z);
                column += 1;
            }
            g += 1;
        }
        m *= 2;
    }
    f
}

static ROWS: Factors = factors(false, false);
static COLUMNS: Factors = factors(true, false);
static ROWS_BACK: Factors = factors(false, true);
static COLUMNS_BACK: Factors = factors(true, true);

/// Where coefficient `i` of a transform, as the standard counts, is in a [`Poly`]: what
/// [`in_place`] should do.
#[cfg(test)]
pub const fn place(i: usize) -> usize {
    (i % ROW) * ROW + i / ROW
}

/// Rows to columns.
#[inline(always)]
fn transpose(a: &mut [Row; ROW]) {
    for i in 1..ROW {
        let (above, below) = a.split_at_mut(i);
        for (j, above) in above.iter_mut().enumerate() {
            core::mem::swap(&mut above[i], &mut below[0][j]);
        }
    }
}

/// Keeps the compiler from taking several rows at once in place of the numbers of a row: with
/// AVX-512 it did so, with gathers and scatters, and a transform took five times as long.
#[inline(always)]
fn one_row_after_the_other() {
    black_box(());
}

/// One layer of Algorithm 41, on groups of twice `LEN` rows.
#[inline(always)]
fn layer<const LEN: usize>(a: &mut [Row; ROW], f: &Factors) {
    let m = ROW / (2 * LEN);
    for g in 0..m {
        let (z, z_low) = (&f.value[m + g], &f.low[m + g]);
        let (x, y) = a[2 * LEN * g..][..2 * LEN].split_at_mut(LEN);
        for (x, y) in x.iter_mut().zip(y) {
            one_row_after_the_other();
            for i in 0..ROW {
                let t = multiply(y[i], z[i], z_low[i]);
                y[i] = x[i] - t;
                x[i] += t;
            }
        }
    }
}

/// One layer of Algorithm 42, on groups of twice `LEN` rows.
#[inline(always)]
fn layer_back<const LEN: usize>(a: &mut [Row; ROW], f: &Factors) {
    let m = ROW / (2 * LEN);
    for g in 0..m {
        let (z, z_low) = (&f.value[m + g], &f.low[m + g]);
        let (x, y) = a[2 * LEN * g..][..2 * LEN].split_at_mut(LEN);
        for (x, y) in x.iter_mut().zip(y) {
            one_row_after_the_other();
            for i in 0..ROW {
                let t = x[i] - y[i];
                x[i] += y[i];
                y[i] = multiply(t, z[i], z_low[i]);
            }
        }
    }
}

/// The polynomial as 16 rows of 16.
#[inline(always)]
fn rows(a: &mut Poly) -> &mut [Row; ROW] {
    let (rows, _) = a.as_chunks_mut::<ROW>();
    rows.try_into().expect("16 times 16 is 256")
}

vectorised! {
    /// The transform (Algorithm 41), in the order of [`in_place`]. Each layer adds less
    /// than q to the absolute value of a coefficient: up to `2^31 - 8 * q` may come
    /// in, and what comes out is less than 8 * q more.
    pub fn ntt(a: &mut Poly) {
        let a = rows(a);
        layer::<8>(a, &ROWS);
        layer::<4>(a, &ROWS);
        layer::<2>(a, &ROWS);
        layer::<1>(a, &ROWS);
        transpose(a);
        layer::<8>(a, &COLUMNS);
        layer::<4>(a, &COLUMNS);
        layer::<2>(a, &COLUMNS);
        layer::<1>(a, &COLUMNS);
    }

    /// The inverse of [`ntt`] (Algorithm 42), and times 2^32: that is what one
    /// [`add_product`] has divided by. Comes out between `-q/2 - 2^15` and
    /// `q/2 + 2^15`; so if the true coefficients are small, this gives them, and not
    /// something congruent.
    ///
    /// The sums double in each of the eight layers, so that nothing larger than
    /// `2^31 / 256` may go into the first. [`reduce`] sees to it, here and not in
    /// the callers (RUSTSEC-2026-0126, RUSTSEC-2026-0682); it takes everything below
    /// `2^31 - 2^22`.
    pub fn ntt_back(a: &mut Poly) {
        for a in a.iter_mut() {
            *a = reduce(*a);
        }
        let rows = rows(a);
        layer_back::<1>(rows, &COLUMNS_BACK);
        layer_back::<2>(rows, &COLUMNS_BACK);
        layer_back::<4>(rows, &COLUMNS_BACK);
        layer_back::<8>(rows, &COLUMNS_BACK);
        transpose(rows);
        layer_back::<1>(rows, &ROWS_BACK);
        layer_back::<2>(rows, &ROWS_BACK);
        layer_back::<4>(rows, &ROWS_BACK);
        layer_back::<8>(rows, &ROWS_BACK);
        // 2^64 / 256, of which `multiply` takes away 2^32.
        const LAST: i32 = ((1 << 56) % Q as i64) as i32;
        for a in a.iter_mut() {
            *a = multiply(*a, LAST, low(LAST));
        }
    }

    /// Takes the coefficients of a transform in the order of the standard, and puts them
    /// in the order of this crate, which is that of rows and columns exchanged. Products do
    /// not depend on it, so that nobody has to know but who samples a transform, which is
    /// `ExpandA`.
    pub fn in_place(a: &mut Poly) {
        transpose(rows(a));
    }

    /// The candidates for coefficients of a transform (Algorithm 14, `CoeffFromThreeBytes`)
    /// in a block of SHAKE128, and whether all of them are below `limit`. They are public.
    pub fn candidates(
        block: &[u8; SHAKE128_RATE],
        limit: i32,
        out: &mut [i32; SHAKE128_RATE / 3],
    ) -> bool {
        let mut most = 0;
        for (z, b) in out.iter_mut().zip(block.as_chunks::<3>().0) {
            *z = i32::from(b[0]) | i32::from(b[1]) << 8 | i32::from(b[2] & 127) << 16;
            most = most.max(*z);
        }
        most < limit
    }

    /// The halves of each byte of a block of SHAKE256, the lower one first, and for each a
    /// one if it is below `limit`, or else a zero. For the secret polynomials (Algorithm
    /// 15, `CoeffFromHalfByte`). What is after the halves of the block stays as it is.
    pub fn split(
        block: &[u8; SHAKE256_RATE],
        limit: u8,
        halves: &mut [u8; HALVES],
        below: &mut [u8; HALVES],
    ) {
        for (halves, byte) in halves.as_chunks_mut::<2>().0.iter_mut().zip(block) {
            *halves = [byte & 15, byte >> 4];
        }
        for (below, half) in below[..2 * SHAKE256_RATE].iter_mut().zip(halves) {
            // The upper bit of the difference: both are less than 128.
            *below = half.wrapping_sub(limit) >> 7;
        }
    }

    /// Adds the product of two transforms, divided by 2^32: less than q in absolute
    /// value, if the product of two coefficients is at most `2^31 * q`.
    pub fn add_product(sum: &mut Poly, a: &Poly, b: &Poly) {
        for ((sum, a), b) in sum.iter_mut().zip(a).zip(b) {
            *sum += multiply(*a, *b, low(*b));
        }
    }

    /// Subtracts the product of two transforms: see [`add_product`].
    pub fn subtract_product(sum: &mut Poly, a: &Poly, b: &Poly) {
        for ((sum, a), b) in sum.iter_mut().zip(a).zip(b) {
            *sum -= multiply(*a, *b, low(*b));
        }
    }

    /// Adds `b` to `a`.
    pub fn add(a: &mut Poly, b: &Poly) {
        for (a, b) in a.iter_mut().zip(b) {
            *a += *b;
        }
    }

    /// Subtracts `b` from `a`.
    pub fn subtract(a: &mut Poly, b: &Poly) {
        for (a, b) in a.iter_mut().zip(b) {
            *a -= *b;
        }
    }

    /// Congruent, and from 0 to q - 1.
    pub fn canonical(a: &mut Poly) {
        for a in a.as_chunks_mut::<ROW>().0 {
            canonical_row(a);
        }
    }

    /// `Power2Round` (Algorithm 35) of numbers from 0 to q - 1: `r = r1 * 2^13 + r0`,
    /// `r0` from -4095 to 4096.
    pub fn power2round(r: &Poly, r1: &mut Poly, r0: &mut Poly) {
        for ((r, r1), r0) in r.iter().zip(r1).zip(r0) {
            *r1 = (*r + (1 << (D - 1)) - 1) >> D;
            *r0 = *r - (*r1 << D);
        }
    }

    /// `HighBits` (Algorithm 37) of numbers from 0 to q - 1.
    pub fn high_bits(r: &Poly, r1: &mut Poly) {
        for (r, r1) in r.iter().zip(r1) {
            *r1 = high_part(quotient(*r));
        }
    }

    /// `LowBits` (Algorithm 38) of numbers from 0 to q - 1.
    pub fn low_bits(r: &Poly, r0: &mut Poly) {
        for (r, r0) in r.iter().zip(r0) {
            *r0 = low_part(*r, quotient(*r));
        }
    }

    /// Whether the high bits of `r` and `s` differ, 1 or 0 for each coefficient, and
    /// how many do. Both from 0 to q - 1. This is `MakeHint(s - r, r)`
    /// (Algorithm 39).
    pub fn make_hint(r: &Poly, s: &Poly, hint: &mut Poly) -> i32 {
        let mut count = 0;
        let rows = r.as_chunks::<ROW>().0.iter().zip(s.as_chunks::<ROW>().0);
        for ((r, s), hint) in rows.zip(hint.as_chunks_mut::<ROW>().0) {
            let mut differ = [0; ROW];
            for i in 0..ROW {
                differ[i] = high_part(quotient(r[i])) ^ high_part(quotient(s[i]));
            }
            hide(&mut differ);
            for i in 0..ROW {
                // From 0 to 15, and zero if they are equal.
                hint[i] = (differ[i] + 15) >> 4;
                count += hint[i];
            }
        }
        count
    }

    /// `UseHint` (Algorithm 40) of numbers from 0 to q - 1, to which it writes. Not
    /// for secrets.
    pub fn use_hint(hint: &Poly, r: &mut Poly) {
        for (r, hint) in r.iter_mut().zip(hint) {
            let quotient = quotient(*r);
            // Zero goes down: line 4 says r0 <= 0 (RUSTSEC-2026-0125).
            let step = if low_part(*r, quotient) > 0 { *hint } else { -*hint };
            *r = high_part(quotient + step);
        }
    }

    /// Whether any coefficient is `bound` or more in absolute value. Looks at all of
    /// them, which are to be below `2^31 - bound`.
    pub fn any_reaches(a: &Poly, bound: i32) -> Mask {
        // Negative if any of the numbers put into it is.
        let mut any = 0;
        for a in a {
            any |= (bound - 1 - *a) | (bound - 1 + *a);
        }
        Mask::from_bit(u64::from(any as u32 >> 31))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modulo(a: i64) -> i32 {
        a.rem_euclid(i64::from(Q)) as i32
    }

    fn power(base: i64, exponent: usize) -> i64 {
        (0..exponent).fold(1, |x, _| x * base % i64::from(Q))
    }

    /// Numbers that look random, any of 32 bits.
    fn numbers(seed: &[u8]) -> impl Iterator<Item = i32> {
        let mut xof = keccak_simd::Shake128::new();
        xof.absorb(seed);
        core::iter::repeat_with(move || {
            let mut b = [0; 4];
            xof.squeeze(&mut b);
            i32::from_le_bytes(b)
        })
    }

    fn poly(seed: &[u8]) -> Poly {
        let mut n = numbers(seed);
        core::array::from_fn(|_| n.next().unwrap())
    }

    /// `mod+-` of 2.3.
    fn centred(r: i32, alpha: i32) -> i32 {
        let r = r.rem_euclid(alpha);
        if r > alpha / 2 {
            r - alpha
        } else {
            r
        }
    }

    /// Algorithm 36 as it is written, for either `gamma2`.
    fn decompose(r: i32, gamma2: i32) -> (i32, i32) {
        let r0 = centred(r, 2 * gamma2);
        if r - r0 == Q - 1 {
            (0, r0 - 1)
        } else {
            ((r - r0) / (2 * gamma2), r0)
        }
    }

    /// Algorithm 40 as it is written.
    fn use_hint_simply(h: bool, r: i32, gamma2: i32) -> i32 {
        let m = (Q - 1) / (2 * gamma2);
        let (r1, r0) = decompose(r, gamma2);
        if h && r0 > 0 {
            return (r1 + 1).rem_euclid(m);
        }
        if h && r0 <= 0 {
            return (r1 - 1).rem_euclid(m);
        }
        r1
    }

    #[test]
    fn products() {
        let mut n = numbers(b"products");
        let extremes = [0, 1, -1, Q - 1, 1 - Q, i32::MAX, i32::MIN];
        let check = |a: i32, b: i32| {
            // Within what `multiply` takes.
            let b = b % Q;
            let c = multiply(a, b, low(b));
            assert!(c.abs() < Q);
            assert_eq!(
                modulo(i64::from(c) * ((1 << 32) % i64::from(Q))),
                modulo(i64::from(a) * i64::from(b)),
                "{a} {b}"
            );
        };
        for a in extremes {
            for b in extremes {
                check(a, b);
            }
        }
        for _ in 0..1_000_000 {
            check(n.next().unwrap(), n.next().unwrap());
        }
    }

    #[test]
    fn reductions() {
        let largest = i32::MAX - (1 << 22);
        let check = |a: i32| {
            let r = reduce(a);
            assert_eq!(modulo(r.into()), modulo(a.into()));
            assert!(r.abs() < i32::MAX / 256, "{a}: {r}");
        };
        (0..1000).for_each(|i| {
            check(largest - i);
            check(i32::MIN + i);
            check(i - 500);
        });
        numbers(b"reduce")
            .take(1_000_000)
            .filter(|a| *a <= largest)
            .for_each(check);
        let mut a = poly(b"canonical").map(|a| a.min(largest));
        let before = a;
        canonical(&mut a);
        assert_eq!(a, before.map(|a| modulo(a.into())));
    }

    /// The whole of the transform, as it is linear: every power of X, against the
    /// definition in 2.5. That sums do not overflow is shown by the bounds that are
    /// given for it, and by the next test.
    #[test]
    fn the_transform_is_as_defined() {
        for i in 0..N {
            let mut a = [0; N];
            a[i] = 1;
            ntt(&mut a);
            for j in 0..N {
                let root = 2 * (j as u8).reverse_bits() as usize + 1;
                let expected = power(1753, root * i % 512);
                assert_eq!(modulo(a[place(j)].into()), expected as i32, "{i} {j}");
            }
            ntt_back(&mut a);
            // Times 2^32.
            let expected = centred(modulo((1 << 32) % i64::from(Q)), Q);
            assert!((0..N).all(|j| a[j] == if i == j { expected } else { 0 }));
        }
    }

    /// With the largest numbers that may come in, of all signs that make some
    /// coefficient largest. A sum that overflows panics in a build with checks.
    #[test]
    fn the_transform_does_not_overflow() {
        let largest = i32::MAX - 8 * Q;
        for i in 0..N {
            // The signs of the factors of output `i`, by the inverse transform.
            let mut signs = [0; N];
            signs[i] = 1;
            ntt_back(&mut signs);
            for sign in [1, -1] {
                let mut a = signs.map(|s| if s < 0 { -sign } else { sign } * largest);
                ntt(&mut a);

                let mut signs = [0; N];
                signs[i] = 1;
                ntt(&mut signs);
                for size in [i32::MAX - (1 << 22), (1 << 22) - 1, 6 * Q] {
                    let mut a = signs.map(|s| if s < 0 { -sign } else { sign } * size);
                    ntt_back(&mut a);
                    assert!(a.iter().all(|a| a.abs() < Q / 2 + (1 << 15)));
                    let mut a = [sign * size; N];
                    ntt_back(&mut a);
                    assert!(a.iter().all(|a| a.abs() < Q / 2 + (1 << 15)));
                }
            }
        }
    }

    #[test]
    fn products_of_polynomials() {
        for round in 0..20u8 {
            let a = poly(&[round, 0]).map(|a| a % Q);
            let b = poly(&[round, 1]).map(|b| b % (1 << 19));
            let mut expected = [0i64; N];
            for i in 0..N {
                for j in 0..N {
                    let product = i64::from(a[i]) * i64::from(b[j]) % i64::from(Q);
                    let sign = if i + j < N { 1 } else { -1 };
                    expected[(i + j) % N] += sign * product;
                }
            }
            let (mut x, mut y, mut sum) = (a, b, [0; N]);
            ntt(&mut x);
            ntt(&mut y);
            add_product(&mut sum, &x, &y);
            add_product(&mut sum, &x, &y);
            subtract_product(&mut sum, &x, &y);
            ntt_back(&mut sum);
            canonical(&mut sum);
            assert_eq!(sum, expected.map(modulo));
        }
    }

    /// Every number modulo q: the functions of 7.4 against their definitions, and
    /// the definitions against a hash of all their results, from C2SP's CCTV
    /// (ML-DSA/accumulated/README.md, at b88c4b20).
    #[test]
    fn rounding_of_every_number() {
        use std::fmt::Write;
        let mut all = keccak_simd::Shake128::new();
        let mut text = String::new();
        let mut r = 0;
        while r < Q {
            // The last one goes on from zero.
            let a: Poly = core::array::from_fn(|i| (r + i as i32) % Q);
            let (mut t1, mut t0) = ([0; N], [0; N]);
            power2round(&a, &mut t1, &mut t0);
            let (mut r1, mut r0) = ([0; N], [0; N]);
            high_bits(&a, &mut r1);
            low_bits(&a, &mut r0);
            let (mut up, mut same) = (a, a);
            use_hint(&[1; N], &mut up);
            use_hint(&[0; N], &mut same);
            for i in 0..N.min((Q - r) as usize) {
                let a = a[i];
                let zero = centred(a, Q);
                let low = centred(a, 1 << D);
                let (high65, low65) = decompose(a, GAMMA2);
                let hinted65 = use_hint_simply(true, a, GAMMA2);
                assert_eq!([t1[i], t0[i]], [(a - low) / (1 << D), low], "{a}");
                assert_eq!([r1[i], r0[i], same[i]], [high65, low65, high65], "{a}");
                assert_eq!(up[i], hinted65, "{a}");
                let gamma44 = (Q - 1) / 88;
                let (high44, low44) = decompose(a, gamma44);
                let hinted44 = use_hint_simply(true, a, gamma44);
                for n in [
                    zero,
                    zero.abs(),
                    t1[i],
                    modulo(low.into()),
                    high44,
                    hinted44,
                    low44,
                    low44.abs(),
                    high65,
                    hinted65,
                    low65,
                    low65.abs(),
                ] {
                    writeln!(text, "{n}").unwrap();
                }
            }
            all.absorb(text.as_bytes());
            text.clear();
            r += N as i32;
        }
        let mut hash = [0; 32];
        all.squeeze(&mut hash);
        assert_eq!(
            test_support::hex(&hash),
            "f930663417278156ab05d940294a77210a809c924d8ab63ec72f4526247602c7"
        );
    }

    /// The tests of the functions that there are twice, with the code for processors
    /// without AVX2.
    #[test]
    fn without_avx2() {
        WITHOUT_AVX2.set(true);
        reductions();
        the_transform_is_as_defined();
        the_transform_does_not_overflow();
        products_of_polynomials();
        rounding_of_every_number();
        hints();
        the_largest_coefficient_counts();
    }

    #[test]
    fn hints() {
        for round in 0..200u8 {
            let r = poly(&[round, 2]).map(|r| r.rem_euclid(Q));
            // Neighbours, and those a rounding step apart.
            let z = poly(&[round, 3]).map(|z| z % [2, GAMMA2, 2 * GAMMA2][round as usize % 3]);
            let s = core::array::from_fn(|i| (r[i] + z[i]).rem_euclid(Q));
            let mut hint = [0; N];
            let count = make_hint(&r, &s, &mut hint);
            for i in 0..N {
                let differ = decompose(r[i], GAMMA2).0 != decompose(s[i], GAMMA2).0;
                assert_eq!(hint[i], i32::from(differ));
            }
            assert_eq!(count, hint.iter().sum::<i32>());
            // Lemma 1 of the Dilithium specification: the hint gives the high bits
            // of the other number.
            let mut used = r;
            use_hint(&hint, &mut used);
            let mut expected = [0; N];
            high_bits(&s, &mut expected);
            for i in 0..N {
                if z[i].abs() <= GAMMA2 {
                    assert_eq!(used[i], expected[i]);
                }
            }
        }
    }

    #[test]
    fn the_largest_coefficient_counts() {
        for (bound, i) in [(1, 0), (524_092, 255), (261_692, 17), (GAMMA2, 128)] {
            for (value, reaches) in [
                (bound - 1, false),
                (1 - bound, false),
                (bound, true),
                (-bound, true),
                (2 * Q, true),
                (-2 * Q, true),
            ] {
                let mut a = [0; N];
                a[i] = value;
                assert_eq!(any_reaches(&a, bound).declassify(), reaches);
            }
        }
    }
}
