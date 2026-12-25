//! The transforms and products of FIPS 203, section 4.3, on vectors of any width.
//!
//! Sums are not reduced until they have to be. `simd/bounds.rs` runs this code on
//! intervals and shows that nothing overflows, for every input.

use crate::field::{level, Factor, N};
use crate::simd::{Poly, Prepared, Simd};

/// The butterfly of algorithm 9.
#[inline(always)]
fn forward<S: Simd>(s: S, a: S::V, b: S::V, zeta: [S::V; 2]) -> (S::V, S::V) {
    let t = s.mul(b, zeta);
    (s.add(a, t), s.sub(a, t))
}

/// The butterfly of algorithm 10.
#[inline(always)]
fn backward<S: Simd>(s: S, a: S::V, b: S::V, zeta: [S::V; 2]) -> (S::V, S::V) {
    (s.add(a, b), s.mul(s.sub(b, a), zeta))
}

/// Pair `i` of a table for the layers within vectors.
#[inline(always)]
fn inner<S: Simd>(s: S, table: &'static [[[i16; 128]; 2]; 4], len: usize, i: usize) -> [S::V; 2] {
    let [w, w_round] = &table[level(len)];
    [s.constant(w, i), s.constant(w_round, i)]
}

/// A layer between vectors, with this number of blocks. Loops with constant bounds, one
/// function for each layer, so that the compiler unrolls all of it.
#[inline(always)]
fn forward_layer<S: Simd, const H: usize, const BLOCKS: usize>(s: S, v: &mut [S::V; H]) {
    let len = H / BLOCKS / 2;
    for block in 0..BLOCKS {
        let zeta = s.factor(S::ZETAS.forward[BLOCKS + block]);
        for k in 0..len {
            let at = 2 * len * block + k;
            (v[at], v[at + len]) = forward(s, v[at], v[at + len], zeta);
        }
    }
}

/// The layers between vectors that are more than one apart, on `H` vectors, every
/// other one of the polynomial.
#[inline(always)]
fn forward_outer<S: Simd, const H: usize>(s: S, p: &mut [i16; N]) {
    for column in 0..2 {
        let mut v = [s.splat(0); H];
        for (k, v) in v.iter_mut().enumerate() {
            *v = s.load(p, 2 * k + column);
        }
        forward_layer::<S, H, 1>(s, &mut v);
        forward_layer::<S, H, 2>(s, &mut v);
        if H >= 8 {
            forward_layer::<S, H, 4>(s, &mut v);
        }
        if H >= 16 {
            forward_layer::<S, H, 8>(s, &mut v);
        }
        for (k, v) in v.iter().enumerate() {
            s.store(p, 2 * k + column, *v);
        }
    }
}

/// Algorithm 9: see [`Backend::ntt`](crate::simd::Backend::ntt).
#[inline(always)]
pub(crate) fn ntt<S: Simd>(s: S, p: &mut Poly) {
    let p = &mut p.0;
    match S::LANES {
        8 => forward_outer::<S, 16>(s, p),
        16 => forward_outer::<S, 8>(s, p),
        _ => forward_outer::<S, 4>(s, p),
    }
    let zetas = &S::ZETAS.inner_forward;
    let pairs = N / S::LANES / 2;
    for i in 0..pairs {
        let (a, b) = (s.load(p, 2 * i), s.load(p, 2 * i + 1));
        let zeta = s.factor(S::ZETAS.forward[pairs + i]);
        let (mut a, mut b) = forward(s, a, b, zeta);
        if S::LANES == 32 {
            (a, b) = s.trn::<16>(a, b);
            (a, b) = forward(s, a, b, inner(s, zetas, 16, i));
        }
        if S::LANES >= 16 {
            (a, b) = s.trn::<8>(a, b);
            (a, b) = forward(s, a, b, inner(s, zetas, 8, i));
        }
        (a, b) = s.trn::<4>(a, b);
        (a, b) = forward(s, a, b, inner(s, zetas, 4, i));
        (a, b) = s.trn::<2>(a, b);
        (a, b) = forward(s, a, b, inner(s, zetas, 2, i));
        (a, b) = s.untranspose(a, b);
        s.store(p, 2 * i, a);
        s.store(p, 2 * i + 1, b);
    }
}

/// The counterpart of `forward_layer`.
#[inline(always)]
fn backward_layer<S: Simd, const H: usize, const BLOCKS: usize>(s: S, v: &mut [S::V; H]) {
    let one = s.factor(Factor::ONE);
    let len = H / BLOCKS / 2;
    for block in 0..BLOCKS {
        let zeta = s.factor(S::ZETAS.inverse[BLOCKS + block]);
        for k in 0..len {
            let at = 2 * len * block + k;
            (v[at], v[at + len]) = backward(s, v[at], v[at + len], zeta);
            if BLOCKS == 4 {
                // The layer of block length 32: see `inverse_ntt`.
                v[at] = s.mul(v[at], one);
            }
        }
    }
}

/// The counterpart of `forward_outer`.
#[inline(always)]
fn backward_outer<S: Simd, const H: usize>(s: S, p: &mut [i16; N]) {
    for column in 0..2 {
        let mut v = [s.splat(0); H];
        for (k, v) in v.iter_mut().enumerate() {
            *v = s.load(p, 2 * k + column);
        }
        if H >= 16 {
            backward_layer::<S, H, 8>(s, &mut v);
        }
        if H >= 8 {
            backward_layer::<S, H, 4>(s, &mut v);
        }
        backward_layer::<S, H, 2>(s, &mut v);
        backward_layer::<S, H, 1>(s, &mut v);
        for (k, v) in v.iter().enumerate() {
            s.store(p, 2 * k + column, *v);
        }
    }
}

/// Algorithm 10 without its last line: see
/// [`Backend::inverse_ntt`](crate::simd::Backend::inverse_ntt).
///
/// The sums double in each layer. They are reduced after the layers of block length
/// 4 and 32, the differences by the multiplication.
#[inline(always)]
pub(crate) fn inverse_ntt<S: Simd>(s: S, p: &mut Poly) {
    let p = &mut p.0;
    let one = s.factor(Factor::ONE);
    let zetas = &S::ZETAS.inner_inverse;
    let pairs = N / S::LANES / 2;
    for i in 0..pairs {
        let (a, b) = (s.load(p, 2 * i), s.load(p, 2 * i + 1));
        let (a, b) = s.transpose(a, b);
        let (a, b) = backward(s, a, b, inner(s, zetas, 2, i));
        let (a, b) = s.trn::<2>(a, b);
        let (a, b) = backward(s, a, b, inner(s, zetas, 4, i));
        let a = s.mul(a, one);
        let (mut a, mut b) = s.trn::<4>(a, b);
        if S::LANES >= 16 {
            (a, b) = backward(s, a, b, inner(s, zetas, 8, i));
            (a, b) = s.trn::<8>(a, b);
        }
        if S::LANES == 32 {
            (a, b) = backward(s, a, b, inner(s, zetas, 16, i));
            (a, b) = s.trn::<16>(a, b);
        }
        let zeta = s.factor(S::ZETAS.inverse[pairs + i]);
        (a, b) = backward(s, a, b, zeta);
        if S::LANES == 32 {
            a = s.mul(a, one);
        }
        s.store(p, 2 * i, a);
        s.store(p, 2 * i + 1, b);
    }
    match S::LANES {
        8 => backward_outer::<S, 16>(s, p),
        16 => backward_outer::<S, 8>(s, p),
        _ => backward_outer::<S, 4>(s, p),
    }
}

/// See [`Backend::scale`](crate::simd::Backend::scale).
#[inline(always)]
pub(crate) fn scale<S: Simd>(s: S, p: &mut Poly, f: Factor) {
    let f = s.factor(f);
    for i in 0..N / S::LANES {
        let x = s.load(&p.0, i);
        s.store(&mut p.0, i, s.mul(x, f));
    }
}

/// See [`Backend::add`](crate::simd::Backend::add).
#[inline(always)]
pub(crate) fn add<S: Simd>(s: S, p: &mut Poly, e: &Poly) {
    for i in 0..N / S::LANES {
        let x = s.add(s.load(&p.0, i), s.load(&e.0, i));
        s.store(&mut p.0, i, x);
    }
}

/// See [`Prepared`].
#[inline(always)]
pub(crate) fn prepare<S: Simd>(s: S, p: &Poly, to: &mut Prepared) {
    let [gamma, gamma_round] = &S::ZETAS.gamma;
    for i in 0..N / S::LANES {
        let x = s.load(&p.0, i);
        let gamma = [s.constant(gamma, i), s.constant(gamma_round, i)];
        s.store(&mut to.twisted.0, i, s.mul(x, gamma));
        s.store(&mut to.swapped.0, i, s.swap(x));
    }
}

/// The three products of algorithm 11 and their sum, reduced once.
#[inline(always)]
pub(crate) fn dot<S: Simd>(s: S, a: [&Poly; 3], b: &[Prepared; 3], to: &mut Poly) {
    // Written out: closures for `map` do not always become a part of this.
    let ([a0, a1, a2], [b0, b1, b2]) = (a, b);
    for i in 0..N / S::LANES {
        let load = |p: &Poly| s.load(&p.0, i);
        let a = [load(a0), load(a1), load(a2)];
        let twisted = [load(&b0.twisted), load(&b1.twisted), load(&b2.twisted)];
        let swapped = [load(&b0.swapped), load(&b1.swapped), load(&b2.swapped)];
        s.store(&mut to.0, i, s.dot(a, twisted, swapped));
    }
}
