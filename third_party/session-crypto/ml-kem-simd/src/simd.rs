//! What the algorithms need from a processor.
//!
//! [`Simd`] has the few operations on vectors of `i16` from which `kernels.rs`
//! builds the transforms, the same code for every width. A value of a type that
//! implements it is the proof that the processor has the instructions, so that
//! its methods are safe. [`Backend`] has the operations on whole polynomials.

use crate::field::{Factor, NoiseTable, Zetas, N};
use secret_bytes::Plain;

/// Implements [`Backend`] for a processor: the transforms from `kernels.rs`, and all
/// else from functions of the module that uses it. Each becomes one function,
/// compiled for a processor with the features. The numbers are the four constants.
macro_rules! backend {
    ($token:ty, $name:literal, [$($features:literal)?], [$key:literal, $matrix:literal, $rejection:literal, $noise:literal]) => {
        impl Backend for $token {
            const KEY_LANES: usize = $key;
            const MATRIX_LANES: usize = $matrix;
            const REJECTION_LANES: usize = $rejection;
            const NOISE_LANES: usize = $noise;
            const NAME: &'static str = $name;
            super::backend! { $token, [$($features)?],
                ntt(p: &mut Poly) = kernels::ntt;
                inverse_ntt(p: &mut Poly) = kernels::inverse_ntt;
                scale(p: &mut Poly, f: Factor) = kernels::scale;
                add(p: &mut Poly, e: &Poly) = kernels::add;
                prepare(p: &Poly, to: &mut Prepared) = kernels::prepare;
                dot(a: [&Poly; 3], b: &[Prepared; 3], to: &mut Poly) = kernels::dot;
                sample(block: &[u8; BLOCK], to: &mut Poly, count: usize) -> usize = sample;
                noise(bytes: &[u8; 128], table: &NoiseTable, to: &mut Poly) = noise;
                encode(p: &Poly, f: Factor, to: &mut [u8; 384]) = encode;
                decode(bytes: &[u8; 384], to: &mut Poly) -> bool = decode;
                compress_10(p: &Poly, e: &Poly, to: &mut [u8; 320]) = compress_10;
                decompress_10(bytes: &[u8; 320], to: &mut Poly) = decompress_10;
                compress_4(p: &Poly, e: &Poly, to: &mut [u8; 128]) = compress_4;
                decompress_4(bytes: &[u8; 128], to: &mut Poly) = decompress_4;
                add_message(message: &[u8; 32], to: &mut Poly) = add_message;
                message(v: &Poly, w: &Poly, to: &mut [u8; 32]) = message;
            }
            super::backend! { $token, [$($features)?], separate }
        }
    };
    ($token:ty, [$features:literal], separate) => {
        #[inline(always)]
        fn separate<const W: usize>(self, words: &[[u64; W]; 25], to: &mut [[u8; BLOCK]; W]) {
            #[target_feature(enable = $features)]
            fn compiled<const W: usize>(words: &[[u64; W]; 25], to: &mut [[u8; BLOCK]; W]) {
                separate(words, to)
            }
            // SAFETY: `self` proves that the processor has these features.
            unsafe { compiled(words, to) }
        }
    };
    ($token:ty, [], separate) => {
        #[inline(never)]
        fn separate<const W: usize>(self, words: &[[u64; W]; 25], to: &mut [[u8; BLOCK]; W]) {
            separate(words, to)
        }
    };
    ($token:ty, [$features:literal],
     $($name:ident($($arg:ident: $t:ty),*) $(-> $result:ty)? = $body:path;)*) => {$(
        #[inline(always)]
        fn $name(self, $($arg: $t),*) $(-> $result)? {
            #[target_feature(enable = $features)]
            fn compiled(s: $token, $($arg: $t),*) $(-> $result)? {
                $body(s, $($arg),*)
            }
            // SAFETY: `self` proves that the processor has these features.
            unsafe { compiled(self, $($arg),*) }
        }
    )*};
    ($token:ty, [],
     $($name:ident($($arg:ident: $t:ty),*) $(-> $result:ty)? = $body:path;)*) => {$(
        #[inline(never)]
        fn $name(self, $($arg: $t),*) $(-> $result)? {
            $body(self, $($arg),*)
        }
    )*};
}
pub(crate) use backend;

#[cfg(target_arch = "x86_64")]
pub(crate) mod avx2;
#[cfg(target_arch = "x86_64")]
pub(crate) mod avx512;
#[cfg(all(test, not(miri)))]
pub(crate) mod bounds;
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
pub(crate) mod neon;
#[cfg(any(
    test,
    not(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))
))]
pub(crate) mod portable;

/// A polynomial, or its transform.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub(crate) struct Poly(pub [i16; N]);

// SAFETY: all zeroes are a value, and it owns nothing.
unsafe impl Plain for Poly {}

impl Poly {
    pub(crate) const ZERO: Self = Self([0; N]);
}

/// A transform `b` that other transforms are multiplied by, `b[2i] + b[2i + 1] X`
/// modulo `X^2 - γi`: the "asymmetric multiplication" of the paper on the NTT that
/// `field.rs` names.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Prepared {
    /// `b[2i], γi b[2i + 1]`, reduced.
    pub twisted: Poly,
    /// `b[2i + 1], b[2i]`, as they were.
    pub swapped: Poly,
}

// SAFETY: as above.
unsafe impl Plain for Prepared {}

/// Bytes of a block of SHAKE128, and 24 more, for loads and stores of whole vectors.
pub(crate) const BLOCK: usize = 192;

/// [`Backend::separate`] word by word, for a `W` that a processor has nothing better for.
#[inline(always)]
fn separate<const W: usize>(words: &[[u64; W]; 25], to: &mut [[u8; BLOCK]; W]) {
    for (l, to) in to.iter_mut().enumerate() {
        for (to, w) in to.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            *to = w[l].to_le_bytes();
        }
    }
}

/// Vectors of `i16`. Sums and differences wrap; that they never do is shown by
/// `bounds.rs`, which runs the same code on intervals.
pub(crate) trait Simd: Copy {
    type V: Copy;
    /// Coefficients in a vector: 8, 16 or 32.
    const LANES: usize;
    const ZETAS: &'static Zetas;

    /// Vector number `i` of a polynomial.
    fn load(self, from: &[i16; N], i: usize) -> Self::V;
    /// Vector number `i` of a table.
    fn constant(self, from: &'static [i16], i: usize) -> Self::V;
    fn store(self, to: &mut [i16; N], i: usize, v: Self::V);
    fn splat(self, x: i16) -> Self::V;
    fn add(self, a: Self::V, b: Self::V) -> Self::V;
    fn sub(self, a: Self::V, b: Self::V) -> Self::V;
    /// The product with a [`Factor`], in each lane its own.
    fn mul(self, a: Self::V, f: [Self::V; 2]) -> Self::V;
    /// With blocks of `LEN` lanes: the even ones of `a` and `b`, and the odd ones.
    /// Its own inverse.
    fn trn<const LEN: usize>(self, a: Self::V, b: Self::V) -> (Self::V, Self::V);
    /// `trn` with `LEN` from half a vector down to 2.
    #[inline(always)]
    fn transpose(self, mut a: Self::V, mut b: Self::V) -> (Self::V, Self::V) {
        if Self::LANES == 32 {
            (a, b) = self.trn::<16>(a, b);
        }
        if Self::LANES >= 16 {
            (a, b) = self.trn::<8>(a, b);
        }
        (a, b) = self.trn::<4>(a, b);
        self.trn::<2>(a, b)
    }
    /// The inverse of `transpose`.
    #[inline(always)]
    fn untranspose(self, mut a: Self::V, mut b: Self::V) -> (Self::V, Self::V) {
        (a, b) = self.trn::<2>(a, b);
        (a, b) = self.trn::<4>(a, b);
        if Self::LANES >= 16 {
            (a, b) = self.trn::<8>(a, b);
        }
        if Self::LANES == 32 {
            (a, b) = self.trn::<16>(a, b);
        }
        (a, b)
    }
    /// Lanes 1, 0, 3, 2 and so on.
    fn swap(self, a: Self::V) -> Self::V;
    /// In lane `2i` the sum of `a[2i] twisted[2i] + a[2i + 1] twisted[2i + 1]` over
    /// the three, and in lane `2i + 1` the same with `swapped`, both divided by 2^16
    /// modulo `q`: a result within `|sum| / 2^16 + q / 2` of zero.
    fn dot(self, a: [Self::V; 3], twisted: [Self::V; 3], swapped: [Self::V; 3]) -> Self::V;

    /// The same factor in every lane.
    #[inline(always)]
    fn factor(self, f: Factor) -> [Self::V; 2] {
        [self.splat(f.0[0]), self.splat(f.0[1])]
    }
}

/// Operations on polynomials. Unless something else is said, coefficients may be
/// any `i16`; what is within `±n` is so for `n` as large as the tests show.
pub(crate) trait Backend: Copy + Send + Sync + 'static {
    /// How many states of Keccak to permute at once, 2, 4 or 8, while the other
    /// lanes wait for a long hash: in the generation of a key,
    const KEY_LANES: usize;
    /// for the matrix alone,
    const MATRIX_LANES: usize;
    /// and in a decapsulation.
    const REJECTION_LANES: usize;
    /// For seven inputs and no long hash, 7 or 8.
    const NOISE_LANES: usize;
    /// For people.
    const NAME: &'static str;

    fn name(self) -> &'static str {
        Self::NAME
    }

    /// The first [`BLOCK`] bytes of each of `W` states of Keccak.
    fn separate<const W: usize>(self, words: &[[u64; W]; 25], to: &mut [[u8; BLOCK]; W]);
    /// Algorithm 9. Coefficients within ±4095 give a result within ±20,000.
    fn ntt(self, p: &mut Poly);
    /// Algorithm 10 without the last multiplication by `128^-1`, of the result of
    /// [`Backend::dot`]. The result is within ±14,000.
    fn inverse_ntt(self, p: &mut Poly);
    /// Multiplies by a constant. The result is within ±3329.
    fn scale(self, p: &mut Poly, f: Factor);
    /// Adds `e` to `p`.
    fn add(self, p: &mut Poly, e: &Poly);
    /// Makes ready to multiply by `p`.
    fn prepare(self, p: &Poly, to: &mut Prepared);
    /// The sum of the three products of transforms (algorithm 11), divided by 2^16.
    fn dot(self, a: [&Poly; 3], b: &[Prepared; 3], to: &mut Poly);
    /// Algorithm 7, for one block of the stream: writes to `to` from `count` on, and
    /// returns the new count, which is 256 when it is done.
    fn sample(self, block: &[u8; BLOCK], to: &mut Poly, count: usize) -> usize;
    /// Algorithm 8 with `η = 2`.
    fn noise(self, bytes: &[u8; 128], table: &NoiseTable, to: &mut Poly);
    /// `ByteEncode_12` of the coefficients times a factor.
    fn encode(self, p: &Poly, f: Factor, to: &mut [u8; 384]);
    /// `ByteDecode_12` without the reduction modulo `q`, and whether that would
    /// have changed nothing.
    fn decode(self, bytes: &[u8; 384], to: &mut Poly) -> bool;
    /// `ByteEncode_10(Compress_10(p + e))`, with sums within ±28,000.
    fn compress_10(self, p: &Poly, e: &Poly, to: &mut [u8; 320]);
    /// `Decompress_10(ByteDecode_10(..))`.
    fn decompress_10(self, bytes: &[u8; 320], to: &mut Poly);
    /// `ByteEncode_4(Compress_4(p + e))`, with sums within ±28,000.
    fn compress_4(self, p: &Poly, e: &Poly, to: &mut [u8; 128]);
    /// `Decompress_4(ByteDecode_4(..))`.
    fn decompress_4(self, bytes: &[u8; 128], to: &mut Poly);
    /// Adds `Decompress_1(ByteDecode_1(message))`.
    fn add_message(self, message: &[u8; 32], to: &mut Poly);
    /// `ByteEncode_1(Compress_1(v - w))`.
    fn message(self, v: &Poly, w: &Poly, to: &mut [u8; 32]);
}

/// `x -> round(2^d x / q)` modulo `2^d` for any representative of `x`, without a
/// division (KyberSlash) and without reducing `x` first:
///
/// * `t = round((x - BIAS) SCALE / 2^15)`, with `SCALE` a little less than
///   `2^(d + 15) / q`, is the result or one less. `BIAS` puts the error in the
///   middle of that.
/// * `2^d x - t q` is then at most `q / 2`, or it is more, and `t` is one too small.
pub(crate) struct Compress<const D: u32>;

impl<const D: u32> Compress<D> {
    pub(crate) const SCALE: i16 = ((1 << (D + 15)) / 3329) as i16;
    pub(crate) const BIAS: i16 = ((3329 / 2) >> D) as i16 + 1;
    pub(crate) const MASK: i16 = (1 << D) - 1;
}

/// Bounds of the tests, and of the comments above.
#[cfg(test)]
pub(crate) const COMPRESS_LIMIT: i32 = 28_000;
