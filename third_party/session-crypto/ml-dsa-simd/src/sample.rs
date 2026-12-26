//! Polynomials from seeds (FIPS 204, 7.3).

use crate::encode::unpack;
use crate::ring::{candidates, in_place, split, Poly, HALVES, N, Q};
use crate::{CHALLENGE_LEN, ETA, GAMMA1, K, L, TAU};
use keccak_simd::{Shake128Batch, Shake256, Shake256Batch, SHAKE128_RATE, SHAKE256_RATE};
use secret_bytes::memcheck::mark_public;
use secret_bytes::Secret;

/// `ExpandA` (Algorithms 32, 30 and 14): the matrix, as transforms. All of it is
/// public.
pub fn expand_a(rho: &[u8; 32], matrix: &mut [[Poly; L]; K]) {
    expand_a_below::<Q>(rho, matrix);
}

/// Takes the candidates below `LIMIT`, which is `Q` but for the test: with that, five
/// blocks are nearly always enough, and what comes after them would not be tested.
fn expand_a_below<const LIMIT: i32>(rho: &[u8; 32], matrix: &mut [[Poly; L]; K]) {
    let mut last = [[0; 2]; K * L];
    for (r, last) in last.as_chunks_mut::<L>().0.iter_mut().enumerate() {
        for (s, last) in last.iter_mut().enumerate() {
            *last = [s as u8, r as u8];
        }
    }
    let mut streams = Shake128Batch::<{ K * L }>::new();
    streams.start_seeded(rho, &last);
    let mut blocks = [[0; SHAKE128_RATE]; K * L];
    let mut counts = [0; K * L];
    // Five blocks have 280 candidates, and nearly all of them are taken.
    while counts.iter().any(|count| *count < N) {
        streams.squeeze(blocks.each_mut());
        let polys = matrix.as_flattened_mut().iter_mut();
        for ((a, block), count) in polys.zip(&blocks).zip(&mut counts) {
            let (mut found, mut len) = ([0; SHAKE128_RATE / 3], SHAKE128_RATE / 3);
            if !candidates(block, LIMIT, &mut found) {
                // One block in twenty. The others move up, without a branch that the
                // processor would have to guess.
                len = 0;
                for i in 0..found.len() {
                    let z = found[i];
                    found[len] = z;
                    len += usize::from(z < LIMIT);
                }
            }
            let len = len.min(N - *count);
            a[*count..][..len].copy_from_slice(&found[..len]);
            *count += len;
        }
    }
    matrix.as_flattened_mut().iter_mut().for_each(in_place);
}

/// `ExpandS` (Algorithms 33, 31 and 15): the secret polynomials, with coefficients
/// from -4 to 4.
pub fn expand_s(rho: &[u8; 64], s1: &mut [Poly; L], s2: &mut [Poly; K]) {
    expand_s_below::<9>(rho, s1, s2);
}

/// Takes the half-bytes below `LIMIT`, which is 9 but for the test: see
/// [`expand_a_below`].
fn expand_s_below<const LIMIT: u8>(rho: &[u8; 64], s1: &mut [Poly; L], s2: &mut [Poly; K]) {
    let mut last = [[0; 2]; L + K];
    for (r, last) in last.iter_mut().enumerate() {
        *last = [r as u8, 0];
    }
    let mut streams = Shake256Batch::<{ L + K }>::new();
    streams.start_seeded(rho, &last);
    let mut blocks = Secret::<[[u8; SHAKE256_RATE]; L + K]>::zeroed();
    let mut counts = [0; L + K];
    let mut halves = Secret::<[u8; HALVES]>::zeroed();
    let mut below = [0; HALVES];
    while counts.iter().any(|count| *count < N) {
        streams.squeeze(blocks.each_mut());
        let polys = s1.iter_mut().chain(&mut *s2);
        for ((a, block), count) in polys.zip(&*blocks).zip(&mut counts) {
            split(block, LIMIT, &mut halves, &mut below);
            // Which of the halves are taken is not secret: it says that one is below 9,
            // which all that are taken are, and nothing about them; those that are not
            // taken are not used for anything.
            mark_public(&mut below);
            // So their places may be addresses. A branch for each half would be guessed
            // wrong for a third of them.
            let below = below.as_chunks::<64>().0;
            for (halves, below) in halves.as_chunks::<64>().0.iter().zip(below) {
                let mut taken = bits(below);
                while taken != 0 && *count < N {
                    let half = halves[taken.trailing_zeros() as usize];
                    a[*count] = ETA - i32::from(half);
                    *count += 1;
                    taken &= taken - 1;
                }
            }
        }
    }
}

/// A bit for each byte, which are 0 or 1; the lowest for the first.
fn bits(bytes: &[u8; 64]) -> u64 {
    let eights = bytes.as_chunks::<8>().0.iter().enumerate();
    eights.fold(0, |bits, (i, eight)| {
        // Byte `k` times the bit `56 - 7 * k` of the factor is bit `56 + k`, and no two
        // products meet.
        let eight = u64::from_le_bytes(*eight).wrapping_mul(0x0102_0408_1020_4080) >> 56;
        bits | eight << (8 * i)
    })
}

/// `ExpandMask` (Algorithm 34): coefficients from `-gamma1 + 1` to `gamma1`.
pub fn expand_mask(rho: &[u8; 64], kappa: u16, y: &mut [Poly; L]) {
    let mut last = [[0; 2]; L];
    for (r, last) in (kappa..).zip(&mut last) {
        *last = r.to_le_bytes();
    }
    let mut streams = Shake256Batch::<L>::new();
    streams.start_seeded(rho, &last);
    let mut bytes = Secret::<[[u8; 640]; L]>::zeroed();
    streams.squeeze(bytes.each_mut());
    for (y, bytes) in y.iter_mut().zip(&*bytes) {
        unpack::<20>(bytes, GAMMA1, y);
    }
}

/// `SampleInBall` (Algorithm 29): 49 coefficients are 1 or -1, the others zero.
/// The seed must be public, as indices and branches depend on it.
pub fn sample_in_ball(seed: &[u8; CHALLENGE_LEN], c: &mut Poly) {
    let mut stream = Shake256::new();
    stream.absorb(seed);
    let mut signs = [0; 8];
    stream.squeeze(&mut signs);
    let signs = u64::from_le_bytes(signs);
    c.fill(0);
    for (bit, i) in (N - TAU..N).enumerate() {
        let j = loop {
            let mut j = [0];
            stream.squeeze(&mut j);
            if usize::from(j[0]) <= i {
                break usize::from(j[0]);
            }
        };
        c[i] = c[j];
        c[j] = 1 - 2 * (signs >> bit & 1) as i32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::place;
    use keccak_simd::Shake128;

    /// The first 256 numbers that `next` accepts, from a stream of its own, and after
    /// how many calls.
    fn accepted(mut next: impl FnMut() -> Option<i32>) -> (Poly, usize) {
        let (mut a, mut calls) = ([0; N], 0);
        for a in &mut a {
            *a = loop {
                calls += 1;
                if let Some(z) = next() {
                    break z;
                }
            };
        }
        (a, calls)
    }

    #[test]
    fn a_bit_for_each_byte() {
        for i in 0..64 {
            let bytes: [u8; 64] = core::array::from_fn(|j| u8::from(i == j));
            assert_eq!(bits(&bytes), 1 << i);
            assert_eq!(bits(&bytes.map(|b| 1 - b)), !(1 << i));
        }
    }

    /// Against Algorithm 30 as it is written, one stream after the other. Returns the
    /// most blocks that one of them needed.
    fn matrix_blocks<const LIMIT: i32>(rho: &[u8; 32]) -> usize {
        let mut matrix = [[[0; N]; L]; K];
        expand_a_below::<LIMIT>(rho, &mut matrix);
        let mut most = 0;
        for (r, row) in matrix.iter().enumerate() {
            for (s, a) in row.iter().enumerate() {
                let mut stream = Shake128::new();
                stream.absorb(rho);
                stream.absorb(&[s as u8, r as u8]);
                let (expected, calls) = accepted(|| {
                    let mut b = [0; 3];
                    stream.squeeze(&mut b);
                    let z = i32::from_le_bytes([b[0], b[1], b[2] & 127, 0]);
                    (z < LIMIT).then_some(z)
                });
                assert!((0..N).all(|i| a[place(i)] == expected[i]), "{r} {s}");
                most = most.max((3 * calls).div_ceil(SHAKE128_RATE));
            }
        }
        most
    }

    /// The same for Algorithm 31.
    fn secret_blocks<const LIMIT: u8>(rho: &[u8; 64]) -> usize {
        let (mut s1, mut s2) = ([[0; N]; L], [[0; N]; K]);
        expand_s_below::<LIMIT>(rho, &mut s1, &mut s2);
        let mut most = 0;
        for (r, a) in s1.iter().chain(&s2).enumerate() {
            let mut stream = Shake256::new();
            stream.absorb(rho);
            stream.absorb(&[r as u8, 0]);
            let mut upper = None;
            let (expected, calls) = accepted(|| {
                let half = upper.take().unwrap_or_else(|| {
                    let mut b = [0];
                    stream.squeeze(&mut b);
                    upper = Some(b[0] >> 4);
                    b[0] & 15
                });
                (half < LIMIT).then_some(4 - i32::from(half))
            });
            assert_eq!(*a, expected, "{r}");
            most = most.max(calls.div_ceil(2 * SHAKE256_RATE));
        }
        most
    }

    /// With the real limits, for some seeds; and with lower ones, which take many more
    /// blocks than the real ones do for any seed that somebody will find.
    #[test]
    fn as_many_blocks_as_it_takes() {
        for i in 0..20 {
            assert_eq!(matrix_blocks::<Q>(&[i; 32]), 5);
            assert!((2..=3).contains(&secret_blocks::<9>(&[i; 64])));
        }
        assert!(matrix_blocks::<{ Q / 2 }>(&[1; 32]) > 8);
        assert!(matrix_blocks::<{ Q / 9 }>(&[2; 32]) > 40);
        assert!(secret_blocks::<5>(&[3; 64]) > 3);
        assert!(secret_blocks::<1>(&[4; 64]) > 15);
    }
}
