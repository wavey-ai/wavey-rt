//! Shows that no sum overflows, for every input: the code of `kem.rs` and `kernels.rs`
//! on intervals instead of numbers.
//!
//! [`Intervals`] is a [`Backend`] like the others, so that the algorithms run on it as
//! they are in `kem.rs`, and none of their steps is written down here once more. Lane `k`
//! of a vector is an interval that has all values which lane `k` can have there. Sums
//! and differences are exact for intervals. For a product with a constant, every number
//! of the interval is tried. An operation of which a result does not fit panics.
//!
//! The operations that every processor has its own code for are here the interval that
//! their results are in, and what they demand of their inputs; that the code keeps to
//! that is tested in `tests/arithmetic.rs`, for all inputs where there are few enough.

use super::{Backend, Poly, Prepared, Simd, BLOCK, COMPRESS_LIMIT};
use crate::field::{Factor, NoiseTable, Zetas, N, Q};
use crate::kem::Public;
use crate::kernels;
use crate::tests::files::Kem;
use crate::tests::vectors::With;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

type Interval = (i32, i32);

/// Vectors of `L` intervals.
#[derive(Clone, Copy)]
struct Intervals<const L: usize>;

struct Memory {
    /// Polynomials have room for an `i16` only, which is a number in this list. Number 0
    /// is zero, so that a polynomial that is all zeroes is that here too.
    seen: Vec<Interval>,
    products: HashMap<(Interval, [i32; 2]), Interval>,
    /// The largest results of each kind.
    largest: BTreeMap<&'static str, Interval>,
}

thread_local!(static MEMORY: RefCell<Memory> = RefCell::new(Memory {
    seen: vec![(0, 0)],
    products: HashMap::new(),
    largest: BTreeMap::new(),
}));

fn number(x: Interval) -> i16 {
    MEMORY.with_borrow_mut(|m| {
        let i = m.seen.iter().position(|y| *y == x).unwrap_or_else(|| {
            m.seen.push(x);
            m.seen.len() - 1
        });
        i.try_into().expect("not that many")
    })
}

fn interval(i: i16) -> Interval {
    MEMORY.with_borrow(|m| m.seen[i as usize])
}

fn fits((low, high): Interval) -> Interval {
    assert!(
        low <= high && low >= -32768 && high <= 32767,
        "{low}..={high} overflows"
    );
    (low, high)
}

fn product(x: Interval, w: [Interval; 2]) -> Interval {
    let [w, w_round] = w.map(|(low, high)| {
        assert_eq!(low, high, "not a constant");
        low
    });
    if let Some(y) = MEMORY.with_borrow(|m| m.products.get(&(x, [w, w_round])).copied()) {
        return y;
    }
    let y = (x.0..=x.1)
        .map(|a| a * w - ((a * w_round + (1 << 14)) >> 15) * 3329)
        .fold((i32::MAX, i32::MIN), |(low, high), r| {
            (low.min(r), high.max(r))
        });
    MEMORY.with_borrow_mut(|m| m.products.insert((x, [w, w_round]), fits(y)));
    y
}

/// The largest size of a sum of products, and where Montgomery's reduction takes it.
fn reduced(pairs: impl Iterator<Item = (Interval, Interval)>) -> Interval {
    let size = |(low, high): Interval| i64::from(low.abs().max(high.abs()));
    // More than any partial sum, in whatever order.
    let sum: i64 = pairs.map(|(a, b)| size(a) * size(b)).sum();
    let largest = sum + 32768 * 3329;
    assert!(largest <= i64::from(i32::MAX), "{largest} overflows");
    let r = (largest >> 16) as i32 + 1;
    fits((-r, r))
}

impl<const L: usize> Simd for Intervals<L> {
    type V = [Interval; L];
    const LANES: usize = L;
    const ZETAS: &'static Zetas = &Zetas::new(L);

    fn load(self, from: &[i16; N], i: usize) -> [Interval; L] {
        std::array::from_fn(|k| interval(from[L * i + k]))
    }
    fn constant(self, from: &'static [i16], i: usize) -> [Interval; L] {
        std::array::from_fn(|k| (from[L * i + k].into(), from[L * i + k].into()))
    }
    fn store(self, to: &mut [i16; N], i: usize, v: [Interval; L]) {
        to[L * i..L * (i + 1)].copy_from_slice(&v.map(number));
    }
    fn splat(self, x: i16) -> [Interval; L] {
        [(x.into(), x.into()); L]
    }
    fn add(self, a: [Interval; L], b: [Interval; L]) -> [Interval; L] {
        std::array::from_fn(|k| fits((a[k].0 + b[k].0, a[k].1 + b[k].1)))
    }
    fn sub(self, a: [Interval; L], b: [Interval; L]) -> [Interval; L] {
        std::array::from_fn(|k| fits((a[k].0 - b[k].1, a[k].1 - b[k].0)))
    }
    fn mul(self, a: [Interval; L], f: [[Interval; L]; 2]) -> [Interval; L] {
        std::array::from_fn(|k| product(a[k], [f[0][k], f[1][k]]))
    }
    fn trn<const LEN: usize>(self, a: Self::V, b: Self::V) -> (Self::V, Self::V) {
        (
            std::array::from_fn(|k| if k & LEN == 0 { a[k] } else { b[k - LEN] }),
            std::array::from_fn(|k| if k & LEN == 0 { a[k + LEN] } else { b[k] }),
        )
    }
    fn swap(self, a: [Interval; L]) -> [Interval; L] {
        std::array::from_fn(|k| a[k ^ 1])
    }
    fn dot(self, a: [Self::V; 3], twisted: [Self::V; 3], swapped: [Self::V; 3]) -> Self::V {
        std::array::from_fn(|k| {
            let (b, k) = ([&twisted, &swapped][k % 2], k & !1);
            reduced((0..6).map(|i| (a[i / 2][k + i % 2], b[i / 2][k + i % 2])))
        })
    }
}

fn all(low: i32, high: i32) -> Poly {
    Poly([number((low, high)); N])
}

/// The interval that contains all coefficients.
fn hull(p: &Poly) -> Interval {
    p.0.iter()
        .map(|i| interval(*i))
        .fold((0, 0), |(l, h), (low, high)| (l.min(low), h.max(high)))
}

fn hull_of_sum(p: &Poly, e: &Poly) -> Interval {
    let ((a, b), (c, d)) = (hull(p), hull(e));
    (a + c, b + d)
}

/// Something that is claimed of every number in the interval.
fn within(what: &'static str, (low, high): Interval, limit: i32) {
    assert!(
        -limit <= low && high <= limit,
        "{what}: {low}..={high} is not within {limit}"
    );
    MEMORY.with_borrow_mut(|m| {
        let largest = m.largest.entry(what).or_insert((low, high));
        *largest = (largest.0.min(low), largest.1.max(high));
    });
}

/// What the functions of a processor do with whole polynomials. The bytes that they write
/// are zeroes, or stay as they are.
impl<const L: usize> Backend for Intervals<L> {
    // 2, 4 and 8.
    const KEY_LANES: usize = L / 4;
    const MATRIX_LANES: usize = L / 4;
    const REJECTION_LANES: usize = L / 4;
    const NOISE_LANES: usize = 8;
    const NAME: &'static str = "intervals";

    fn separate<const W: usize>(self, _: &[[u64; W]; 25], _: &mut [[u8; BLOCK]; W]) {}
    fn ntt(self, p: &mut Poly) {
        kernels::ntt(self, p);
        within("transform", hull(p), 20_000);
    }
    fn inverse_ntt(self, p: &mut Poly) {
        kernels::inverse_ntt(self, p);
        within("inverse transform", hull(p), 14_000);
    }
    fn scale(self, p: &mut Poly, f: Factor) {
        kernels::scale(self, p, f);
        within("product with a constant", hull(p), Q.into());
    }
    fn add(self, p: &mut Poly, e: &Poly) {
        kernels::add(self, p, e);
    }
    fn prepare(self, p: &Poly, to: &mut Prepared) {
        kernels::prepare(self, p, to);
    }
    fn dot(self, a: [&Poly; 3], b: &[Prepared; 3], to: &mut Poly) {
        kernels::dot(self, a, b, to);
        within("sum of three products", hull(to), 14_000);
    }
    /// All of them at once.
    fn sample(self, _: &[u8; BLOCK], to: &mut Poly, _: usize) -> usize {
        *to = all(0, 3328);
        N
    }
    fn noise(self, _: &[u8; 128], table: &NoiseTable, to: &mut Poly) {
        let t = table.words.map(i32::from);
        *to = all(*t.iter().min().unwrap(), *t.iter().max().unwrap());
    }
    /// Any `i16` will do.
    fn encode(self, p: &Poly, _: Factor, to: &mut [u8; 384]) {
        fits(hull(p));
        *to = [0; 384];
    }
    /// Also what is not less than `q`: only `EncapsulationKey::new` looks at the answer.
    fn decode(self, _: &[u8; 384], to: &mut Poly) -> bool {
        *to = all(0, 4095);
        true
    }
    fn compress_10(self, p: &Poly, e: &Poly, to: &mut [u8; 320]) {
        within("before compression", hull_of_sum(p, e), COMPRESS_LIMIT);
        *to = [0; 320];
    }
    fn decompress_10(self, _: &[u8; 320], to: &mut Poly) {
        *to = all(0, 3326);
    }
    fn compress_4(self, p: &Poly, e: &Poly, to: &mut [u8; 128]) {
        within("before compression", hull_of_sum(p, e), COMPRESS_LIMIT);
        *to = [0; 128];
    }
    fn decompress_4(self, _: &[u8; 128], to: &mut Poly) {
        *to = all(0, 3121);
    }
    fn add_message(self, _: &[u8; 32], to: &mut Poly) {
        for x in &mut to.0 {
            let (low, high) = interval(*x);
            *x = number(fits((low, high + 1665)));
        }
    }
    fn message(self, v: &Poly, w: &Poly, to: &mut [u8; 32]) {
        let ((a, b), (c, d)) = (hull(v), hull(w));
        within("before the message", (a - d, b - c), COMPRESS_LIMIT);
        *to = [0; 32];
    }
}

/// The largest numbers that decompression gives, as `decompress_10` and `decompress_4`
/// here say.
#[test]
fn largest_decompressed() {
    let largest = |d: u32| (((1 << d) - 1) * 2 * 3329 + (1 << d)) >> (d + 1);
    assert_eq!([largest(10), largest(4)], [3326, 3121]);
}

/// Every operation of `lib.rs`: with a key that was made here, with one that was read, and
/// with one that was expanded.
fn whole_algorithms<const L: usize>() {
    let b = With(Intervals::<L>);
    let key = b.key_from_seed(&[1; 64]);
    let (c, _) = b.encapsulate_to(&key.public, &[2; 32]);
    b.decapsulate_with(&key, &c);
    assert!(b.encapsulate(&key.ek, &[2; 32]).is_some());
    assert!(b.decapsulate(&b.write(&key), &c).is_some());
    assert!(Public::is_valid(b.0, &key.ek));
    let largest = MEMORY.with_borrow_mut(|m| std::mem::take(&mut m.largest));
    println!("{L} lanes: {largest:?}");
    // They have all been there.
    assert_eq!(largest.len(), 6);
}

#[test]
fn no_sum_overflows() {
    whole_algorithms::<8>();
    whole_algorithms::<16>();
    whole_algorithms::<32>();
}

/// Why `kem.rs` reduces the transform of `s` when it makes a key: without that, a
/// decapsulation can overflow, which random numbers would hardly ever show.
#[test]
#[should_panic(expected = "overflows")]
fn a_key_that_is_not_reduced() {
    let b = Intervals::<16>;
    let mut s = Poly::ZERO;
    b.noise(&[0; 128], NoiseTable::SCALED, &mut s);
    b.ntt(&mut s);
    let mut key = [Prepared {
        twisted: Poly::ZERO,
        swapped: Poly::ZERO,
    }; 3];
    for key in &mut key {
        b.prepare(&s, key);
    }
    let mut u = Poly::ZERO;
    b.decompress_10(&[0; 320], &mut u);
    b.ntt(&mut u);
    let mut w = Poly::ZERO;
    kernels::dot(b, [&u; 3], &key, &mut w);
    b.inverse_ntt(&mut w);
}

/// The comment at `Backend::ntt` says ±4095.
#[test]
fn transform_of_any_decoded_polynomial() {
    let mut p = all(-4095, 4095);
    kernels::ntt(Intervals::<16>, &mut p);
    within("transform", hull(&p), 20_500);
}

/// That the check does find an overflow.
#[test]
#[should_panic(expected = "overflows")]
fn too_large() {
    let mut p = all(-20_000, 20_000);
    kernels::ntt(Intervals::<16>, &mut p);
}
