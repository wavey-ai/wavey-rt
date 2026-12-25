//! Every operation of a [`Backend`] against its definition in FIPS 203, written down
//! once more with ordinary numbers; where there are few enough inputs, for all of
//! them.

use super::{for_each_backend, ForEach, Numbers};
use crate::field::{Factor, NoiseTable, Zetas, N};
use crate::simd::{Backend, Poly, Prepared, BLOCK, COMPRESS_LIMIT};
use std::array::from_fn;

const Q: i32 = 3329;

fn canonical(x: i16) -> i32 {
    i32::from(x).rem_euclid(Q)
}

fn power(base: i32, e: u32) -> i32 {
    (0..e).fold(1, |x, _| x * base % Q)
}

fn reversed(i: usize) -> u32 {
    (0..7).fold(0, |x, k| x << 1 | (i as u32 >> k & 1))
}

/// All values of an `i16`, 256 at a time.
fn all_values() -> impl Iterator<Item = Poly> {
    (0..256).map(|i| Poly(from_fn(|k| (i << 8 | k as i32) as i16)))
}

/// `Compress_d` as in section 4.2.1, for any representative.
fn compress(x: i32, d: u32) -> i32 {
    let x = x.rem_euclid(Q);
    // round(a / b) = floor((2 a + b) / 2 b); a half does not occur, `q` is odd.
    (2 * (x << d) + Q) / (2 * Q) % (1 << d)
}

fn decompress(y: i32, d: u32) -> i32 {
    (2 * y * Q + (1 << d)) >> (d + 1)
}

/// `ByteEncode_d`.
fn encoded(x: &[i32], d: usize) -> Vec<u8> {
    let bits: Vec<u8> = x
        .iter()
        .flat_map(|x| (0..d).map(move |k| (x >> k & 1) as u8))
        .collect();
    bits.chunks(8)
        .map(|b| b.iter().rev().fold(0, |x, b| x << 1 | b))
        .collect()
}

struct Factors;
impl ForEach for Factors {
    fn run<B: Backend>(&self, _: &str, b: B) {
        let zetas = &Zetas::new(8);
        let mut factors = vec![
            Factor::ONE,
            Factor::SCALED,
            Factor::UNSCALED,
            Factor::TIMES_128,
        ];
        factors.extend(&zetas.forward);
        factors.extend(&zetas.inverse[1..]);
        for p in all_values() {
            for f in &factors {
                let mut to = p;
                b.scale(&mut to, *f);
                for (a, r) in p.0.iter().zip(to.0) {
                    let (a, r, w) = (i32::from(*a), i32::from(r), i32::from(f.0[0]));
                    assert_eq!((a * w - r) % Q, 0, "{a} {w}");
                    // The bound that is claimed in `field.rs`.
                    assert!((r.abs() - Q / 2 - 1) << 16 <= a.abs() * Q, "{a} {w} {r}");
                    assert!(r.abs() <= Q);
                }
            }
        }
        // `γ`, by way of `prepare`.
        for p in all_values() {
            let mut to = Prepared {
                twisted: Poly::ZERO,
                swapped: Poly::ZERO,
            };
            b.prepare(&p, &mut to);
            for i in 0..N / 2 {
                let (x, y) = (p.0[2 * i], p.0[2 * i + 1]);
                let gamma = power(17, 2 * reversed(i) + 1);
                assert_eq!(canonical(to.twisted.0[2 * i]), canonical(x));
                assert_eq!(canonical(to.twisted.0[2 * i + 1]), canonical(y) * gamma % Q);
                assert_eq!([to.swapped.0[2 * i], to.swapped.0[2 * i + 1]], [y, x]);
            }
        }
    }
}

#[test]
fn products_with_constants() {
    let constant = |f: Factor| canonical(f.0[0]);
    assert_eq!(constant(Factor::SCALED) * 128 % Q, 65536 % Q);
    assert_eq!(constant(Factor::SCALED) * constant(Factor::UNSCALED) % Q, 1);
    let zetas = Zetas::new(8);
    for (i, zeta) in zetas.forward[..128].iter().enumerate() {
        assert_eq!(constant(*zeta), power(17, reversed(i)));
    }
    for_each_backend(&Factors);
}

struct Coding;
impl ForEach for Coding {
    fn run<B: Backend>(&self, _: &str, b: B) {
        for p in all_values() {
            for (f, w) in [(Factor::ONE, 1), (Factor::TIMES_128, 128)] {
                let mut to = [0; 384];
                b.encode(&p, f, &mut to);
                assert_eq!(to[..], encoded(&p.0.map(|x| canonical(x) * w % Q), 12));
            }
        }
        // Compression, of all sums that the comment in `simd.rs` allows.
        let mut numbers = Numbers(5);
        for first in (-COMPRESS_LIMIT..=COMPRESS_LIMIT).step_by(N) {
            let sums: [i32; N] = from_fn(|k| (first + k as i32).min(COMPRESS_LIMIT));
            let e = Poly(from_fn(|_| (numbers.below(3333) - 1666) as i16));
            let p = Poly(from_fn(|k| (sums[k] - i32::from(e.0[k])) as i16));
            let (mut ten, mut four, mut one) = ([0; 320], [0; 128], [0; 32]);
            b.compress_10(&p, &e, &mut ten);
            assert_eq!(
                ten[..],
                encoded(&sums.map(|x| compress(x, 10)), 10),
                "{first}"
            );
            b.compress_4(&p, &e, &mut four);
            assert_eq!(
                four[..],
                encoded(&sums.map(|x| compress(x, 4)), 4),
                "{first}"
            );
            let minus = Poly(e.0.map(|e| -e));
            b.message(&p, &minus, &mut one);
            assert_eq!(
                one[..],
                encoded(&sums.map(|x| compress(x, 1)), 1),
                "{first}"
            );
        }
        // And back: every number in every place.
        for i in 0..1024 {
            let y: [i32; N] = from_fn(|k| (i + k as i32) % 1024);
            let mut to = Poly::ZERO;
            b.decompress_10(&encoded(&y, 10).try_into().unwrap(), &mut to);
            assert_eq!(to.0.map(i32::from), y.map(|y| decompress(y, 10)));
            let y = y.map(|y| y % 16);
            b.decompress_4(&encoded(&y, 4).try_into().unwrap(), &mut to);
            assert_eq!(to.0.map(i32::from), y.map(|y| decompress(y, 4)));
        }
        for i in 0..4096 {
            let y: [i32; N] = from_fn(|k| (i + k as i32) % 4096);
            let mut to = Poly::ZERO;
            let valid = b.decode(&encoded(&y, 12).try_into().unwrap(), &mut to);
            assert_eq!(to.0.map(i32::from), y);
            assert_eq!(valid, y.iter().all(|y| *y < Q));
        }
        // One that is too large, in every place.
        for k in 0..N {
            for x in [Q, Q + 1, 4095] {
                let mut y = [Q - 1; N];
                let mut to = Poly::ZERO;
                assert!(b.decode(&encoded(&y, 12).try_into().unwrap(), &mut to));
                y[k] = x;
                assert!(!b.decode(&encoded(&y, 12).try_into().unwrap(), &mut to));
            }
        }
        // Each bit of a message.
        for i in 0..256 {
            let mut bits = [0; N];
            bits[i] = 1;
            for flip in [0, 1] {
                let bits = bits.map(|b| b ^ flip);
                let before = Poly(from_fn(|k| k as i16 - 99));
                let mut to = before;
                b.add_message(&encoded(&bits, 1).try_into().unwrap(), &mut to);
                assert_eq!(to.0, from_fn(|k| before.0[k] + (bits[k] * 1665) as i16));
            }
        }
    }
}

#[test]
fn encoding_and_compression() {
    for_each_backend(&Coding);
}

struct Sampling;
impl ForEach for Sampling {
    fn run<B: Backend>(&self, _: &str, b: B) {
        // Algorithm 8, with every byte in every place.
        for (table, factor) in [
            (NoiseTable::PLAIN, 1),
            (NoiseTable::SCALED, canonical(Factor::SCALED.0[0])),
            (NoiseTable::OVER_128, 3303),
        ] {
            assert_eq!(3303 * 128 % Q, 1);
            for i in 0..256 {
                let bytes: [u8; 128] = from_fn(|k| (i + 3 * k) as u8);
                let mut to = Poly::ZERO;
                b.noise(&bytes, table, &mut to);
                for (k, x) in to.0.iter().enumerate() {
                    let bit = |j: usize| i32::from(bytes[j / 8] >> (j % 8) & 1);
                    let y = bit(4 * k) + bit(4 * k + 1) - bit(4 * k + 2) - bit(4 * k + 3);
                    assert_eq!(canonical(*x), (y * factor).rem_euclid(Q));
                    assert!(i32::from(*x).abs() <= 2 * Q / 2);
                    if factor == 1 {
                        assert_eq!(i32::from(*x), y);
                    }
                }
            }
        }
        // Algorithm 7, from every number of coefficients on, with few, many and all
        // candidates that are too large.
        let mut numbers = Numbers(6);
        for count in 0..256 {
            for limit in [1, 2000, 3329, 3330, 4096] {
                let from = if limit == 1 { 4095 } else { 0 };
                let candidates: [i32; 112] = from_fn(|_| match numbers.below(8) {
                    0 => 3328,
                    1 => 3329 * i32::from(limit > 3329),
                    _ => from + numbers.below(limit),
                });
                let mut block = [0; BLOCK];
                block[..168].copy_from_slice(&encoded(&candidates, 12));
                // What comes after the block is not a part of it.
                block[168..].fill([0, 0x11, 0xFF][count % 3]);
                let start = Poly(from_fn(|k| k as i16 - 300));
                let mut to = start;
                let new = b.sample(&block, &mut to, count);
                let kept: Vec<_> = candidates.into_iter().filter(|x| *x < Q).collect();
                assert_eq!(new, 256.min(count + kept.len()));
                assert_eq!(to.0[..count], start.0[..count]);
                for (x, y) in to.0[count..new].iter().zip(kept) {
                    assert_eq!(i32::from(*x), y);
                }
            }
        }
    }
}

#[test]
fn sampling() {
    for_each_backend(&Sampling);
}

/// The transform as section 4.3 defines it: the rests modulo `X^2 - γi`.
fn transform(f: &[i32; N]) -> [i32; N] {
    let mut to = [0; N];
    for i in 0..128 {
        let gamma = power(17, 2 * reversed(i) + 1);
        let mut x = 1;
        for j in 0..128 {
            to[2 * i] = (to[2 * i] + f[2 * j] * x) % Q;
            to[2 * i + 1] = (to[2 * i + 1] + f[2 * j + 1] * x) % Q;
            x = x * gamma % Q;
        }
    }
    to
}

/// Algorithm 11.
fn product(f: &[i32; N], g: &[i32; N]) -> [i32; N] {
    from_fn(|k| {
        let i = k / 2;
        let gamma = power(17, 2 * reversed(i) + 1);
        let ([a, b], [c, d]) = ([f[2 * i], f[2 * i + 1]], [g[2 * i], g[2 * i + 1]]);
        if k % 2 == 0 {
            (a * c + b * d % Q * gamma) % Q
        } else {
            (a * d + b * c) % Q
        }
    })
}

/// The product of polynomials modulo `X^256 + 1`.
fn schoolbook(f: &[i32; N], g: &[i32; N]) -> [i32; N] {
    let mut to = [0; N];
    for (i, f) in f.iter().enumerate() {
        for (j, g) in g.iter().enumerate() {
            let sign = if i + j < N { 1 } else { Q - 1 };
            let to = &mut to[(i + j) % N];
            *to = (*to + f * g % Q * sign) % Q;
        }
    }
    to
}

struct Transforms;
impl ForEach for Transforms {
    fn run<B: Backend>(&self, _: &str, b: B) {
        let mut numbers = Numbers(7);
        let mut inputs: Vec<Poly> = (0..N)
            .map(|k| Poly(from_fn(|i| i16::from(i == k))))
            .collect();
        inputs.extend([4095, -4095].map(|x| Poly([x; N])));
        inputs.extend(
            [3, 64, 77].map(|n| Poly(from_fn(|i| if i / n % 2 == 0 { 4095 } else { -4095 }))),
        );
        inputs.extend((0..100).map(|_| Poly(from_fn(|_| (numbers.below(8191) - 4095) as i16))));
        for p in &inputs {
            let mut to = *p;
            b.ntt(&mut to);
            assert_eq!(to.0.map(canonical), transform(&p.0.map(canonical)));
            assert!(to.0.iter().all(|x| x.abs() < 20_500));
        }
        // Sums of three products, and back.
        for n in 0..40 {
            let limit = [4096, 3329, 3, 1][n % 4];
            let f: [Poly; 3] = from_fn(|_| Poly(from_fn(|_| (4095 - numbers.below(limit)) as i16)));
            let g: [Poly; 3] =
                from_fn(|_| Poly(from_fn(|_| (1664 - numbers.below(limit).min(3328)) as i16)));
            let (mut f_ntt, mut g_ntt) = (f, g);
            f_ntt.iter_mut().for_each(|f| b.scale(f, Factor::SCALED));
            f_ntt.iter_mut().chain(&mut g_ntt).for_each(|p| b.ntt(p));
            let mut ready = [Prepared {
                twisted: Poly::ZERO,
                swapped: Poly::ZERO,
            }; 3];
            for (to, g) in ready.iter_mut().zip(&g_ntt) {
                b.prepare(g, to);
            }
            let mut to = Poly([1; N]);
            b.dot(f_ntt.each_ref(), &ready, &mut to);
            let mut expected = [0; N];
            for (f, g) in f_ntt.iter().zip(&g_ntt) {
                let product = product(&f.0.map(canonical), &g.0.map(canonical));
                expected = from_fn(|k| (expected[k] + product[k]) % Q);
            }
            // Divided by 2^16.
            assert_eq!(to.0.map(|x| canonical(x) * (65536 % Q) % Q), expected);

            b.inverse_ntt(&mut to);
            let mut expected = [0; N];
            for (f, g) in f.iter().zip(&g) {
                let product = schoolbook(&f.0.map(canonical), &g.0.map(canonical));
                expected = from_fn(|k| (expected[k] + product[k]) % Q);
            }
            assert_eq!(to.0.map(canonical), expected);
            assert!(to.0.iter().all(|x| x.abs() < 14_000));
        }
        // Sums.
        let mut to = inputs[7];
        b.add(&mut to, &inputs[300]);
        assert_eq!(to.0, from_fn(|k| inputs[7].0[k] + inputs[300].0[k]));
    }
}

#[test]
fn transforms() {
    for_each_backend(&Transforms);
}
