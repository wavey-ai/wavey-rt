//! For processors without a kernel of their own: vectors are arrays, of which the
//! compiler makes what it can.
//!
//! No comparison of secrets here, only arithmetic, so that there is nothing for the
//! compiler to make a branch of.

use super::{separate, Backend, Compress, Poly, Prepared, Simd, BLOCK};
use crate::field::{Factor, NoiseTable, Zetas, N, Q, Q_INVERSE};
use crate::kernels;
use core::array::from_fn;
use secret_bytes::Mask;

/// Nothing to prove.
#[derive(Clone, Copy)]
pub(crate) struct Portable;

/// The product with a [`Factor`].
#[inline(always)]
fn mul(a: i16, [w, w_round]: [i16; 2]) -> i16 {
    let t = (i32::from(a) * i32::from(w_round) + (1 << 14)) >> 15;
    a.wrapping_mul(w).wrapping_sub((t as i16).wrapping_mul(Q))
}

/// Vector number `i` of `from`.
#[inline(always)]
fn load(_: Portable, from: &[i16], i: usize) -> [i16; 8] {
    from[8 * i..8 * i + 8].try_into().expect("8 of them")
}

impl Simd for Portable {
    type V = [i16; 8];
    const LANES: usize = 8;
    const ZETAS: &'static Zetas = {
        static ZETAS: Zetas = Zetas::new(8);
        &ZETAS
    };

    #[inline(always)]
    fn load(self, from: &[i16; N], i: usize) -> [i16; 8] {
        load(self, from, i)
    }
    #[inline(always)]
    fn constant(self, from: &'static [i16], i: usize) -> [i16; 8] {
        load(self, from, i)
    }
    #[inline(always)]
    fn store(self, to: &mut [i16; N], i: usize, v: [i16; 8]) {
        to[8 * i..8 * i + 8].copy_from_slice(&v);
    }
    #[inline(always)]
    fn splat(self, x: i16) -> [i16; 8] {
        [x; 8]
    }
    #[inline(always)]
    fn add(self, a: [i16; 8], b: [i16; 8]) -> [i16; 8] {
        from_fn(|k| a[k].wrapping_add(b[k]))
    }
    #[inline(always)]
    fn sub(self, a: [i16; 8], b: [i16; 8]) -> [i16; 8] {
        from_fn(|k| a[k].wrapping_sub(b[k]))
    }
    #[inline(always)]
    fn mul(self, a: [i16; 8], f: [[i16; 8]; 2]) -> [i16; 8] {
        from_fn(|k| mul(a[k], [f[0][k], f[1][k]]))
    }
    #[inline(always)]
    fn trn<const LEN: usize>(self, a: [i16; 8], b: [i16; 8]) -> ([i16; 8], [i16; 8]) {
        (
            from_fn(|k| if k & LEN == 0 { a[k] } else { b[k - LEN] }),
            from_fn(|k| if k & LEN == 0 { a[k + LEN] } else { b[k] }),
        )
    }
    #[inline(always)]
    fn swap(self, a: [i16; 8]) -> [i16; 8] {
        from_fn(|k| a[k ^ 1])
    }
    #[inline(always)]
    fn dot(self, a: [[i16; 8]; 3], twisted: [[i16; 8]; 3], swapped: [[i16; 8]; 3]) -> [i16; 8] {
        from_fn(|k| {
            let b = if k & 1 == 0 { &twisted } else { &swapped };
            let k = k & !1;
            let mut sum = 0i32;
            for (a, b) in a.iter().zip(b) {
                sum += i32::from(a[k]) * i32::from(b[k]);
                sum += i32::from(a[k + 1]) * i32::from(b[k + 1]);
            }
            let t = (sum as i16).wrapping_mul(Q_INVERSE);
            // The low halves are the same, so that this is exact.
            ((sum - i32::from(t) * i32::from(Q)) >> 16) as i16
        })
    }
}

fn sample(_: Portable, block: &[u8; BLOCK], to: &mut Poly, mut count: usize) -> usize {
    for [a, b, c] in block[..168].as_chunks::<3>().0 {
        let (a, b, c) = (i16::from(*a), i16::from(*b), i16::from(*c));
        for x in [a | (b & 15) << 8, b >> 4 | c << 4] {
            if x < Q {
                to.0[count] = x;
                count += 1;
                if count == N {
                    return N;
                }
            }
        }
    }
    count
}

fn noise(_: Portable, bytes: &[u8; 128], table: &NoiseTable, to: &mut Poly) {
    // The table is not read at a secret place: its entries are `b0 + b1 - b2 - b3`
    // times a constant, which is entry 1.
    let factor = table.words[1];
    for (byte, to) in bytes.iter().zip(to.0.as_chunks_mut::<2>().0) {
        // Two bits each, and then the difference.
        let sums = (byte & 0x55) + (byte >> 1 & 0x55);
        for (k, to) in to.iter_mut().enumerate() {
            let x = i16::from(sums >> (4 * k) & 3) - i16::from(sums >> (4 * k + 2) & 3);
            // At most twice the constant.
            *to = x * factor;
        }
    }
}

fn encode(_: Portable, p: &Poly, f: Factor, to: &mut [u8; 384]) {
    for (x, to) in p.0.as_chunks::<2>().0.iter().zip(to.as_chunks_mut::<3>().0) {
        let [a, b] = x.map(|x| {
            let x = mul(x, f.0);
            x + (Q & x >> 15)
        });
        *to = [a as u8, (a >> 8 | b << 4) as u8, (b >> 4) as u8];
    }
}

fn decode(_: Portable, bytes: &[u8; 384], to: &mut Poly) -> bool {
    let mut too_large = 0;
    for ([a, b, c], to) in bytes
        .as_chunks::<3>()
        .0
        .iter()
        .zip(to.0.as_chunks_mut::<2>().0)
    {
        let (a, b, c) = (i16::from(*a), i16::from(*b), i16::from(*c));
        *to = [a | (b & 15) << 8, b >> 4 | c << 4];
        too_large |= (Q - 1 - to[0]) | (Q - 1 - to[1]);
    }
    too_large >= 0
}

/// See [`Compress`].
#[inline(always)]
fn compress<const D: u32>(x: i16) -> i16 {
    let x_less = i32::from(x.wrapping_sub(Compress::<D>::BIAS));
    let t = ((x_less * i32::from(Compress::<D>::SCALE) + (1 << 14)) >> 15) as i16;
    let rest = (x << D).wrapping_sub(t.wrapping_mul(Q));
    // Minus one if `rest` is more than `q / 2`.
    let more = (Q / 2 - rest) >> 15;
    t.wrapping_sub(more) & Compress::<D>::MASK
}

fn compress_10(_: Portable, p: &Poly, e: &Poly, to: &mut [u8; 320]) {
    let (p, e) = (p.0.as_chunks::<4>().0, e.0.as_chunks::<4>().0);
    for ((p, e), to) in p.iter().zip(e).zip(to.as_chunks_mut::<5>().0) {
        let mut bits = 0;
        for k in 0..4 {
            bits |= (compress::<10>(p[k].wrapping_add(e[k])) as u64) << (10 * k);
        }
        for (k, to) in to.iter_mut().enumerate() {
            *to = (bits >> (8 * k)) as u8;
        }
    }
}

fn decompress_10(_: Portable, bytes: &[u8; 320], to: &mut Poly) {
    for (bytes, to) in bytes
        .as_chunks::<5>()
        .0
        .iter()
        .zip(to.0.as_chunks_mut::<4>().0)
    {
        let bits = bytes.iter().rev().fold(0, |x, b| x << 8 | u64::from(*b));
        *to = from_fn(|k| {
            let y = (bits >> (10 * k) & 1023) as i32;
            ((y * i32::from(Q) + 512) >> 10) as i16
        });
    }
}

fn compress_4(_: Portable, p: &Poly, e: &Poly, to: &mut [u8; 128]) {
    let (p, e) = (p.0.as_chunks::<2>().0, e.0.as_chunks::<2>().0);
    for ((p, e), to) in p.iter().zip(e).zip(to) {
        let [a, b] = [0, 1].map(|k| compress::<4>(p[k].wrapping_add(e[k])));
        *to = (a | b << 4) as u8;
    }
}

fn decompress_4(_: Portable, bytes: &[u8; 128], to: &mut Poly) {
    for (byte, to) in bytes.iter().zip(to.0.as_chunks_mut::<2>().0) {
        *to = [byte & 15, byte >> 4].map(|y| ((i32::from(y) * i32::from(Q) + 8) >> 4) as i16);
    }
}

fn add_message(_: Portable, message: &[u8; 32], to: &mut Poly) {
    for (byte, to) in message.iter().zip(to.0.as_chunks_mut::<8>().0) {
        for (k, to) in to.iter_mut().enumerate() {
            // Compilers have made a branch on the bit out of this, so it goes through
            // a `Mask`, which they do not see through.
            let half = Mask::from_bit(u64::from(byte >> k)).select(Q / 2 + 1, 0);
            *to = to.wrapping_add(half);
        }
    }
}

fn message(_: Portable, v: &Poly, w: &Poly, to: &mut [u8; 32]) {
    let (v, w) = (v.0.as_chunks::<8>().0, w.0.as_chunks::<8>().0);
    for ((v, w), to) in v.iter().zip(w).zip(to) {
        *to = 0;
        for k in 0..8 {
            let x = mul(v[k].wrapping_sub(w[k]), Factor::ONE.0);
            let sign = x >> 15;
            let size = (x ^ sign) - sign;
            // One if it is more than a quarter of `q`.
            *to |= (((Q / 4 - size) >> 15 & 1) << k) as u8;
        }
    }
}

#[cfg(not(secret_bytes_memcheck))]
super::backend!(Portable, "portable", [], [4, 4, 2, 7]);
// So that valgrind sees the code of `lanes.rs` with the lanes of AVX-512 too.
#[cfg(secret_bytes_memcheck)]
super::backend!(Portable, "portable", [], [8, 4, 8, 8]);
