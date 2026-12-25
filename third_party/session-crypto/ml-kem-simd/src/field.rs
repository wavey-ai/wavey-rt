//! Arithmetic modulo `q = 3329` and the tables of the number-theoretic transform.
//!
//! Coefficients are `i16`, any representative of the residue class that fits.
//! There are two ways of getting smaller ones, and both are exact for *every*
//! input, which the tests check for all 65,536:
//!
//! * [`Factor`]: the product with a constant, by the rounding multiplication that
//!   Becker, Hwang, Kannwischer, Yang and Yang call Barrett multiplication
//!   ("Neon NTT: Faster Dilithium, Kyber, and Saber on Cortex-A72 and Apple M1",
//!   TCHES 2022). The result is within `q / 2 + |a| q / 2^16` of zero.
//! * Montgomery's reduction of 32-bit sums of products, in `Simd::dot`, which
//!   divides by 2^16; other constants make up for that.

/// The modulus.
pub(crate) const Q: i16 = 3329;
/// `q^-1` modulo 2^16.
pub(crate) const Q_INVERSE: i16 = -3327;
/// Coefficients in a polynomial.
pub(crate) const N: usize = 256;

/// `a^e` modulo `q`.
const fn power(a: i32, mut e: u32) -> i32 {
    let (mut result, mut square) = (1, a);
    while e > 0 {
        if e & 1 == 1 {
            result = result * square % 3329;
        }
        square = square * square % 3329;
        e >>= 1;
    }
    result
}

/// `a^-1` modulo `q`.
const fn inverse(a: i32) -> i32 {
    power(a, 3327)
}

/// A constant `w` to multiply by: `[w, w']` with `w` in `-q/2..q/2` and `w'` the
/// integer closest to `w 2^15 / q`.
///
/// Then `a w - round(a w' / 2^15) q` is congruent to `a w`, and it fits an `i16`,
/// so that it can be computed modulo 2^16.
#[derive(Clone, Copy)]
pub(crate) struct Factor(pub [i16; 2]);

impl Factor {
    /// Multiplication by `w`, `0 <= w < q`.
    pub(crate) const fn new(w: i32) -> Self {
        assert!(0 <= w && w < 3329);
        let w = if w > 1664 { w - 3329 } else { w };
        // Rounded down, also for a negative `w`: hence `+ q` and `- 2^15`.
        let round = ((w + 3329) * 65536 + 3329) / (2 * 3329) - 32768;
        Self([w as i16, round as i16])
    }

    /// Multiplication by one: a plain reduction.
    pub(crate) const ONE: Self = Self::new(1);
    /// `2^16 / 128`. A sum of products is divided by 2^16
    /// ([`Simd::dot`](crate::simd::Simd::dot)), and the inverse transform comes out
    /// 128 times too large. If one of the factors is multiplied by this, no
    /// multiplication is needed for either.
    const SCALE: i32 = 65536 % 3329 * inverse(128) % 3329;
    /// Multiplication by `2^16 / 128`.
    pub(crate) const SCALED: Self = Self::new(Self::SCALE);
    /// And back.
    pub(crate) const UNSCALED: Self = Self::new(inverse(Self::SCALE));
    /// Multiplication by 128.
    pub(crate) const TIMES_128: Self = Self::new(128);
}

/// The coefficients that the four bits of `SamplePolyCBD_2` (FIPS 203, algorithm
/// 8) stand for, as numbers and as low and high bytes: `b0 + b1 - b2 - b3`, times
/// a constant.
#[repr(C, align(64))]
pub(crate) struct NoiseTable {
    pub words: [i16; 32],
    pub low: [u8; 16],
    pub high: [u8; 16],
}

impl NoiseTable {
    const fn new(factor: i32) -> Self {
        let mut t = Self {
            words: [0; 32],
            low: [0; 16],
            high: [0; 16],
        };
        let mut i = 0;
        while i < 16 {
            let x = (i & 1) + (i >> 1 & 1) - (i >> 2 & 1) - (i >> 3);
            let x = (x * factor + 2 * 3329) % 3329;
            let x = if x > 1664 { x - 3329 } else { x };
            t.words[i as usize] = x as i16;
            t.words[i as usize + 16] = x as i16;
            t.low[i as usize] = x as u8;
            t.high[i as usize] = (x >> 8) as u8;
            i += 1;
        }
        t
    }

    /// As in the standard.
    pub(crate) const PLAIN: &'static Self = {
        static TABLE: NoiseTable = NoiseTable::new(1);
        &TABLE
    };
    /// Times `2^16 / 128`, as in [`Factor::SCALED`].
    pub(crate) const SCALED: &'static Self = {
        static TABLE: NoiseTable = NoiseTable::new(Factor::SCALE);
        &TABLE
    };
    /// Divided by 128, to be added to a product of something scaled.
    pub(crate) const OVER_128: &'static Self = {
        static TABLE: NoiseTable = NoiseTable::new(inverse(128));
        &TABLE
    };
}

/// Seven bits, the other way round.
const fn reversed(i: usize) -> u32 {
    (i as u32).reverse_bits() >> 25
}

/// `log2` of the block length of a layer within a vector, minus one.
pub(crate) const fn level(len: usize) -> usize {
    len.trailing_zeros() as usize - 1
}

/// The powers of `ζ = 17`, as vectors of `lanes` coefficients want them.
#[repr(C, align(64))]
pub(crate) struct Zetas {
    /// For the layers between whole vectors: the factor of block `b` in the layer
    /// of block length `len` is number `128 / len + b`, as in algorithm 9.
    pub forward: [Factor; 128],
    /// The same for algorithm 10.
    pub inverse: [Factor; 128],
    /// For the layers within vectors, of block length `2 << l`: lane `k` of pair
    /// `p` is number `lanes * p + k`, in the order in which `Simd::trn` leaves the
    /// lanes.
    pub inner_forward: [[[i16; 128]; 2]; 4],
    /// The same for algorithm 10.
    pub inner_inverse: [[[i16; 128]; 2]; 4],
    /// `1, γ0, 1, γ1, ...`, the `γ` of algorithm 11.
    pub gamma: [[i16; 256]; 2],
}

impl Zetas {
    /// For 8, 16 or 32 lanes. Like all of these it runs only when this is compiled, and
    /// it is written without divisions for the sake of `tools/no_division.sh`.
    pub(crate) const fn new(lanes: usize) -> Self {
        let mut z = Self {
            forward: [Factor([0; 2]); 128],
            inverse: [Factor([0; 2]); 128],
            inner_forward: [[[0; 128]; 2]; 4],
            inner_inverse: [[[0; 128]; 2]; 4],
            gamma: [[0; 256]; 2],
        };
        let mut i = 0;
        while i < 128 {
            z.forward[i] = Factor::new(power(17, reversed(i)));
            let gamma = Factor::new(power(17, 2 * reversed(i) + 1)).0;
            z.gamma[0][2 * i] = Factor::ONE.0[0];
            z.gamma[1][2 * i] = Factor::ONE.0[1];
            z.gamma[0][2 * i + 1] = gamma[0];
            z.gamma[1][2 * i + 1] = gamma[1];
            i += 1;
        }
        let mut m = 1;
        while m < 128 {
            let mut b = 0;
            while b < m {
                // Algorithm 10 takes the powers from the last to the first.
                z.inverse[m + b] = z.forward[2 * m - 1 - b];
                b += 1;
            }
            m *= 2;
        }
        // Which coefficient is in which lane of a pair of vectors.
        let mut at = [[0; 32]; 2];
        let mut k = 0;
        while k < lanes {
            at[0][k] = k;
            at[1][k] = lanes + k;
            k += 1;
        }
        let mut len = lanes / 2;
        while len >= 2 {
            at = transposed(at, lanes, len);
            let mut pair = 0;
            while lanes * pair < 128 {
                let mut k = 0;
                while k < lanes {
                    let log_len = len.trailing_zeros();
                    let block = (2 * lanes * pair + at[1][k]) >> (log_len + 1);
                    let zeta = (128 >> log_len) + block;
                    let (f, i) = (z.forward[zeta], z.inverse[zeta]);
                    let mut half = 0;
                    while half < 2 {
                        z.inner_forward[level(len)][half][lanes * pair + k] = f.0[half];
                        z.inner_inverse[level(len)][half][lanes * pair + k] = i.0[half];
                        half += 1;
                    }
                    k += 1;
                }
                pair += 1;
            }
            len /= 2;
        }
        z
    }
}

/// What `Simd::trn` does, on numbers of lanes: with blocks of `len` lanes, the
/// even ones of both and the odd ones of both.
pub(crate) const fn transposed(x: [[usize; 32]; 2], lanes: usize, len: usize) -> [[usize; 32]; 2] {
    let mut y = [[0; 32]; 2];
    let mut k = 0;
    while k < lanes {
        let odd = (k & len != 0) as usize;
        y[0][k] = x[odd][k & !len];
        y[1][k] = x[odd][k | len];
        k += 1;
    }
    y
}
