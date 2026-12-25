//! Thirty-two coefficients at a time, with AVX-512 as Ice Lake and Zen 4 have it.

use super::{avx2, Backend, Compress, Poly, Prepared, Simd, BLOCK};
use crate::field::{transposed, Factor, NoiseTable, Zetas, N, Q, Q_INVERSE};
use crate::kernels;
use core::arch::x86_64::*;

/// The proof that the processor has the features: there is no other way to get one
/// than [`Avx512::detect`].
#[derive(Clone, Copy)]
pub(crate) struct Avx512(());

impl Avx512 {
    #[inline]
    pub(crate) fn detect() -> Option<Self> {
        (is_x86_feature_detected!("avx512f")
            && is_x86_feature_detected!("avx512bw")
            && is_x86_feature_detected!("avx512vl")
            && is_x86_feature_detected!("avx512vbmi")
            && is_x86_feature_detected!("avx512vbmi2")
            && is_x86_feature_detected!("avx512vnni")
            && is_x86_feature_detected!("popcnt"))
        .then_some(Self(()))
    }
}

/// Indices into two vectors of 32-bit lanes, for the two results of a permutation of
/// two vectors that keeps the pairs of coefficients: `trn` with `len`, or all of
/// them, down to 2 or back.
const fn indices(len: usize, last: usize) -> [[i32; 16]; 2] {
    let mut at = [[0; 32]; 2];
    let mut k = 0;
    while k < 32 {
        at[0][k] = k;
        at[1][k] = 32 + k;
        k += 1;
    }
    let mut len = len;
    loop {
        at = transposed(at, 32, len);
        if len == last {
            break;
        }
        len = if last < len { len / 2 } else { len * 2 };
    }
    let mut to = [[0; 16]; 2];
    let mut k = 0;
    while k < 16 {
        to[0][k] = (at[0][2 * k] / 2) as i32;
        to[1][k] = (at[1][2 * k] / 2) as i32;
        k += 1;
    }
    to
}

impl Avx512 {
    /// Two permutations of the 32-bit lanes of `a` and `b`.
    #[inline(always)]
    fn permute(self, a: __m512i, b: __m512i, at: &'static [[i32; 16]; 2]) -> (__m512i, __m512i) {
        // SAFETY: `self` proves that there is AVX-512; 64 bytes each.
        unsafe {
            let first = _mm512_loadu_si512(at[0].as_ptr().cast());
            let second = _mm512_loadu_si512(at[1].as_ptr().cast());
            (
                _mm512_permutex2var_epi32(a, first, b),
                _mm512_permutex2var_epi32(a, second, b),
            )
        }
    }
}

/// Vector number `i` of `from`.
#[inline(always)]
fn load(_: Avx512, from: &[i16], i: usize) -> __m512i {
    let from = &from[32 * i..32 * i + 32];
    // SAFETY: those are 64 bytes, and the token proves that there is AVX-512.
    unsafe { _mm512_loadu_si512(from.as_ptr().cast()) }
}

impl Simd for Avx512 {
    type V = __m512i;
    const LANES: usize = 32;
    const ZETAS: &'static Zetas = {
        static ZETAS: Zetas = Zetas::new(32);
        &ZETAS
    };

    #[inline(always)]
    fn load(self, from: &[i16; N], i: usize) -> __m512i {
        load(self, from, i)
    }
    #[inline(always)]
    fn constant(self, from: &'static [i16], i: usize) -> __m512i {
        load(self, from, i)
    }
    #[inline(always)]
    fn store(self, to: &mut [i16; N], i: usize, v: __m512i) {
        let to = &mut to[32 * i..32 * i + 32];
        // SAFETY: as in `load`.
        unsafe { _mm512_storeu_si512(to.as_mut_ptr().cast(), v) }
    }
    #[inline(always)]
    fn splat(self, x: i16) -> __m512i {
        // SAFETY: `self` proves that there is AVX-512.
        unsafe { _mm512_set1_epi16(x) }
    }
    #[inline(always)]
    fn add(self, a: __m512i, b: __m512i) -> __m512i {
        // SAFETY: `self` proves that there is AVX-512.
        unsafe { _mm512_add_epi16(a, b) }
    }
    #[inline(always)]
    fn sub(self, a: __m512i, b: __m512i) -> __m512i {
        // SAFETY: `self` proves that there is AVX-512.
        unsafe { _mm512_sub_epi16(a, b) }
    }
    #[inline(always)]
    fn mul(self, a: __m512i, [w, w_round]: [__m512i; 2]) -> __m512i {
        // SAFETY: `self` proves that there is AVX-512.
        unsafe {
            let t = _mm512_mulhrs_epi16(a, w_round);
            let tq = _mm512_mullo_epi16(t, _mm512_set1_epi16(Q));
            _mm512_sub_epi16(_mm512_mullo_epi16(a, w), tq)
        }
    }
    #[inline(always)]
    fn trn<const LEN: usize>(self, a: __m512i, b: __m512i) -> (__m512i, __m512i) {
        // SAFETY: `self` proves that there is AVX-512.
        unsafe {
            match LEN {
                16 => (
                    _mm512_shuffle_i64x2(a, b, 0b01_00_01_00),
                    _mm512_shuffle_i64x2(a, b, 0b11_10_11_10),
                ),
                8 => {
                    static AT: [[i32; 16]; 2] = indices(8, 8);
                    self.permute(a, b, &AT)
                }
                4 => (_mm512_unpacklo_epi64(a, b), _mm512_unpackhi_epi64(a, b)),
                2 => (
                    _mm512_mask_shuffle_epi32(a, 0xAAAA, b, 0b10_10_00_00),
                    _mm512_mask_shuffle_epi32(b, 0x5555, a, 0b11_11_01_01),
                ),
                _ => unreachable!(),
            }
        }
    }
    #[inline(always)]
    fn transpose(self, a: __m512i, b: __m512i) -> (__m512i, __m512i) {
        static AT: [[i32; 16]; 2] = indices(16, 2);
        self.permute(a, b, &AT)
    }
    #[inline(always)]
    fn untranspose(self, a: __m512i, b: __m512i) -> (__m512i, __m512i) {
        static AT: [[i32; 16]; 2] = indices(2, 16);
        self.permute(a, b, &AT)
    }
    #[inline(always)]
    fn swap(self, a: __m512i) -> __m512i {
        // SAFETY: `self` proves that there is AVX-512.
        unsafe { _mm512_rol_epi32(a, 16) }
    }
    #[inline(always)]
    fn dot(self, a: [__m512i; 3], twisted: [__m512i; 3], swapped: [__m512i; 3]) -> __m512i {
        // SAFETY: `self` proves that there is AVX-512.
        unsafe {
            let sum = |b: [__m512i; 3]| {
                let first = _mm512_madd_epi16(a[0], b[0]);
                let two = _mm512_dpwssd_epi32(first, a[1], b[1]);
                _mm512_dpwssd_epi32(two, a[2], b[2])
            };
            let (even, odd) = (sum(twisted), sum(swapped));
            let low = _mm512_mask_blend_epi16(0xAAAA_AAAA, even, _mm512_slli_epi32(odd, 16));
            let high = _mm512_mask_blend_epi16(0xAAAA_AAAA, _mm512_srli_epi32(even, 16), odd);
            // Montgomery's reduction: the low halves of `sum` and `t q` are the same.
            let t = _mm512_mullo_epi16(low, _mm512_set1_epi16(Q_INVERSE));
            _mm512_sub_epi16(high, _mm512_mulhi_epi16(t, _mm512_set1_epi16(Q)))
        }
    }
}

/// `table[i]` for each `i`, as indices of bytes.
const fn bytes<const PER_GROUP: usize>(group: usize, at: &[u8; PER_GROUP]) -> [u8; 64] {
    let mut table = [0; 64];
    let mut i = 0;
    while i < 64 {
        table[i] = (i / PER_GROUP * group) as u8 + at[i % PER_GROUP];
        i += 1;
    }
    table
}

#[inline]
#[target_feature(enable = "avx512f")]
fn constant(from: &'static [u8; 64]) -> __m512i {
    // SAFETY: 64 bytes.
    unsafe { _mm512_loadu_si512(from.as_ptr().cast()) }
}

/// The first `LEN` bytes, the others zero.
#[inline]
#[target_feature(enable = "avx512f,avx512bw")]
fn load_bytes<const LEN: usize>(from: &[u8; LEN]) -> __m512i {
    const { assert!(LEN < 64) };
    // SAFETY: bytes outside of the mask are not read.
    unsafe { _mm512_maskz_loadu_epi8((1 << LEN) - 1, from.as_ptr().cast()) }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw")]
fn store_bytes<const LEN: usize>(to: &mut [u8; LEN], v: __m512i) {
    const { assert!(LEN < 64) };
    // SAFETY: bytes outside of the mask are not written.
    unsafe { _mm512_mask_storeu_epi8(to.as_mut_ptr().cast(), (1 << LEN) - 1, v) }
}

/// Thirty-two numbers of 12 bits from the first 48 bytes.
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
fn twelve_bits(x: __m512i) -> __m512i {
    static PLACE: [u8; 64] = bytes(3, &[0, 1, 1, 2]);
    let x = _mm512_permutexvar_epi8(constant(&PLACE), x);
    let x = _mm512_srlv_epi16(x, _mm512_set1_epi32(4 << 16));
    _mm512_and_si512(x, _mm512_set1_epi16(0xFFF))
}

/// Eight by eight words are transposed at a time.
#[inline]
#[target_feature(enable = "avx512f")]
fn separate<const W: usize>(words: &[[u64; W]; 25], to: &mut [[u8; BLOCK]; W]) {
    if W != 8 {
        return avx2::separate(words, to);
    }
    for (k, words) in words.as_chunks::<8>().0.iter().enumerate() {
        // The even or the odd lanes of two rows, the pairs next to each other.
        let two = |i: usize| {
            // SAFETY: 64 bytes each, with `W = 8`.
            let (a, b) = unsafe {
                (
                    _mm512_loadu_si512(words[i].as_ptr().cast()),
                    _mm512_loadu_si512(words[i + 1].as_ptr().cast()),
                )
            };
            [_mm512_unpacklo_epi64(a, b), _mm512_unpackhi_epi64(a, b)]
        };
        let (a, b, c, d) = (two(0), two(2), two(4), two(6));
        for odd in 0..2 {
            let (first, first_2) = (
                _mm512_shuffle_i64x2(a[odd], b[odd], 0b10_00_10_00),
                _mm512_shuffle_i64x2(c[odd], d[odd], 0b10_00_10_00),
            );
            let (second, second_2) = (
                _mm512_shuffle_i64x2(a[odd], b[odd], 0b11_01_11_01),
                _mm512_shuffle_i64x2(c[odd], d[odd], 0b11_01_11_01),
            );
            let lanes = [
                _mm512_shuffle_i64x2(first, first_2, 0b10_00_10_00),
                _mm512_shuffle_i64x2(second, second_2, 0b10_00_10_00),
                _mm512_shuffle_i64x2(first, first_2, 0b11_01_11_01),
                _mm512_shuffle_i64x2(second, second_2, 0b11_01_11_01),
            ];
            for (l, lane) in lanes.into_iter().enumerate() {
                let to: &mut [u8; 64] = &mut to[2 * l + odd].as_chunks_mut().0[k];
                // SAFETY: 64 bytes.
                unsafe { _mm512_storeu_si512(to.as_mut_ptr().cast(), lane) };
            }
        }
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,avx512vbmi2,popcnt")]
fn sample(_: Avx512, block: &[u8; BLOCK], to: &mut Poly, mut count: usize) -> usize {
    let q = _mm512_set1_epi16(Q);
    // The sets first: see `avx2.rs`.
    let mut kept = [(_mm512_setzero_si512(), 0); 4];
    for (i, kept) in kept.iter_mut().enumerate() {
        // Of the last 48 bytes, 24 are of the block: 16 numbers.
        let candidates = if i == 3 { 0xFFFF } else { u32::MAX };
        let x = twelve_bits(load_bytes::<48>(&block.as_chunks().0[i]));
        let set = _mm512_mask_cmplt_epi16_mask(candidates, x, q);
        *kept = (_mm512_maskz_compress_epi16(set, x), set.count_ones());
    }
    for (kept, n) in kept {
        if count <= N - 32 {
            let to = &mut to.0[count..count + 32];
            // SAFETY: 64 bytes.
            unsafe { _mm512_storeu_si512(to.as_mut_ptr().cast(), kept) };
        } else {
            let to = &mut to.0[count..];
            // SAFETY: fewer than 32 lanes, as many as there is room for.
            unsafe { _mm512_mask_storeu_epi16(to.as_mut_ptr(), (1 << to.len()) - 1, kept) };
        }
        count = (count + n as usize).min(N);
    }
    count
}

#[target_feature(enable = "avx512f,avx512bw")]
fn noise(s: Avx512, bytes: &[u8; 128], table: &NoiseTable, to: &mut Poly) {
    let table = load(s, &table.words, 0);
    let nibble = _mm512_set1_epi16(15);
    for (i, bytes) in bytes.as_chunks::<16>().0.iter().enumerate() {
        // SAFETY: 16 bytes.
        let x = _mm512_cvtepu8_epi32(unsafe { _mm_loadu_si128(bytes.as_ptr().cast()) });
        let x = _mm512_or_si512(x, _mm512_slli_epi32(x, 12));
        let x = _mm512_and_si512(x, nibble);
        s.store(&mut to.0, i, _mm512_permutexvar_epi16(x, table));
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
fn encode(s: Avx512, p: &Poly, f: Factor, to: &mut [u8; 384]) {
    static PACK: [u8; 64] = bytes(4, &[0, 1, 2]);
    let (f, q) = (s.factor(f), _mm512_set1_epi16(Q));
    let merge = _mm512_set1_epi32(1 | 1 << 28);
    for (i, to) in to.as_chunks_mut::<48>().0.iter_mut().enumerate() {
        let x = s.mul(s.load(&p.0, i), f);
        // As numbers without a sign, the negative ones are the larger ones.
        let x = _mm512_min_epu16(x, _mm512_add_epi16(x, q));
        let x = _mm512_madd_epi16(x, merge);
        store_bytes(to, _mm512_permutexvar_epi8(constant(&PACK), x));
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
fn decode(s: Avx512, bytes: &[u8; 384], to: &mut Poly) -> bool {
    let mut largest = _mm512_setzero_si512();
    for (i, bytes) in bytes.as_chunks::<48>().0.iter().enumerate() {
        let x = twelve_bits(load_bytes(bytes));
        largest = _mm512_max_epi16(largest, x);
        s.store(&mut to.0, i, x);
    }
    _mm512_cmpge_epi16_mask(largest, _mm512_set1_epi16(Q)) == 0
}

/// See [`Compress`].
#[inline]
#[target_feature(enable = "avx512f,avx512bw")]
fn compress<const D: u32>(x: __m512i) -> __m512i {
    let bias = _mm512_set1_epi16(Compress::<D>::BIAS);
    let scale = _mm512_set1_epi16(Compress::<D>::SCALE);
    let t = _mm512_mulhrs_epi16(_mm512_sub_epi16(x, bias), scale);
    let shifted = _mm512_slli_epi16::<D>(x);
    let rest = _mm512_sub_epi16(shifted, _mm512_mullo_epi16(t, _mm512_set1_epi16(Q)));
    let more = _mm512_cmpgt_epi16_mask(rest, _mm512_set1_epi16(Q / 2));
    let t = _mm512_mask_add_epi16(t, more, t, _mm512_set1_epi16(1));
    _mm512_and_si512(t, _mm512_set1_epi16(Compress::<D>::MASK))
}

#[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
fn compress_10(s: Avx512, p: &Poly, e: &Poly, to: &mut [u8; 320]) {
    static PACK: [u8; 64] = bytes(8, &[0, 1, 2, 3, 4]);
    let merge = _mm512_set1_epi32(1 | 1 << 26);
    let shift = _mm512_set1_epi64(12);
    for (i, to) in to.as_chunks_mut::<40>().0.iter_mut().enumerate() {
        let x = compress::<10>(_mm512_add_epi16(s.load(&p.0, i), s.load(&e.0, i)));
        // Two, and then four, next to each other.
        let x = _mm512_madd_epi16(x, merge);
        let x = _mm512_srli_epi64(_mm512_sllv_epi32(x, shift), 12);
        store_bytes(to, _mm512_permutexvar_epi8(constant(&PACK), x));
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
fn decompress_10(s: Avx512, bytes: &[u8; 320], to: &mut Poly) {
    static PLACE: [u8; 64] = self::bytes(5, &[0, 1, 1, 2, 2, 3, 3, 4]);
    let to_top = _mm512_set1_epi64(6 | 4 << 16 | 2 << 32);
    let (mask, q) = (_mm512_set1_epi16(1023 << 5), _mm512_set1_epi16(Q));
    for (i, bytes) in bytes.as_chunks::<40>().0.iter().enumerate() {
        let x = _mm512_permutexvar_epi8(constant(&PLACE), load_bytes(bytes));
        let x = _mm512_srli_epi16(_mm512_sllv_epi16(x, to_top), 1);
        // `(2^5 y q + 2^14) / 2^15`.
        let x = _mm512_mulhrs_epi16(_mm512_and_si512(x, mask), q);
        s.store(&mut to.0, i, x);
    }
}

#[target_feature(enable = "avx512f,avx512bw")]
fn compress_4(s: Avx512, p: &Poly, e: &Poly, to: &mut [u8; 128]) {
    for (i, to) in to.as_chunks_mut::<16>().0.iter_mut().enumerate() {
        let x = compress::<4>(_mm512_add_epi16(s.load(&p.0, i), s.load(&e.0, i)));
        let x = _mm512_or_si512(x, _mm512_srli_epi32(x, 12));
        // SAFETY: 16 bytes.
        unsafe { _mm_storeu_si128(to.as_mut_ptr().cast(), _mm512_cvtepi32_epi8(x)) };
    }
}

#[target_feature(enable = "avx512f,avx512bw")]
fn decompress_4(s: Avx512, bytes: &[u8; 128], to: &mut Poly) {
    let (mask, q) = (_mm512_set1_epi16(15 << 11), _mm512_set1_epi16(Q));
    for (i, bytes) in bytes.as_chunks::<16>().0.iter().enumerate() {
        // SAFETY: 16 bytes.
        let x = _mm512_cvtepu8_epi32(unsafe { _mm_loadu_si128(bytes.as_ptr().cast()) });
        let x = _mm512_or_si512(_mm512_slli_epi32(x, 11), _mm512_slli_epi32(x, 23));
        // `(2^11 y q + 2^14) / 2^15`.
        let x = _mm512_mulhrs_epi16(_mm512_and_si512(x, mask), q);
        s.store(&mut to.0, i, x);
    }
}

#[target_feature(enable = "avx512f,avx512bw")]
fn add_message(s: Avx512, message: &[u8; 32], to: &mut Poly) {
    let half = _mm512_set1_epi16(Q / 2 + 1);
    for (i, bits) in message.as_chunks::<4>().0.iter().enumerate() {
        let x = s.load(&to.0, i);
        let x = _mm512_mask_add_epi16(x, u32::from_le_bytes(*bits), x, half);
        s.store(&mut to.0, i, x);
    }
}

#[target_feature(enable = "avx512f,avx512bw")]
fn message(s: Avx512, v: &Poly, w: &Poly, to: &mut [u8; 32]) {
    let (one, quarter) = (s.factor(Factor::ONE), _mm512_set1_epi16(Q / 4));
    for (i, to) in to.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = s.mul(_mm512_sub_epi16(s.load(&v.0, i), s.load(&w.0, i)), one);
        *to = _mm512_cmpgt_epi16_mask(_mm512_abs_epi16(x), quarter).to_le_bytes();
    }
}

super::backend!(
    Avx512,
    "AVX-512",
    ["avx512f,avx512bw,avx512vl,avx512vbmi,avx512vbmi2,avx512vnni,popcnt"],
    [8, 4, 8, 8]
);
