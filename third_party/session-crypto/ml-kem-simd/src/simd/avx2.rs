//! Sixteen coefficients at a time, with AVX2.

use super::{Backend, Compress, Poly, Prepared, Simd, BLOCK};
use crate::field::{Factor, NoiseTable, Zetas, N, Q, Q_INVERSE};
use crate::kernels;
use core::arch::x86_64::*;

/// The proof that the processor has AVX2 and `popcnt`: there is no other way to get
/// one than [`Avx2::detect`].
#[derive(Clone, Copy)]
pub(crate) struct Avx2(());

impl Avx2 {
    #[inline]
    pub(crate) fn detect() -> Option<Self> {
        (is_x86_feature_detected!("avx2") && is_x86_feature_detected!("popcnt")).then_some(Self(()))
    }
}

/// Table for `sample`: for each set of eight coefficients to be kept, the numbers of
/// their low bytes.
static KEEP: [[u8; 8]; 256] = {
    let mut table = [[0x80; 8]; 256];
    let mut set = 0;
    while set < 256 {
        let (mut i, mut n) = (0, 0);
        while i < 8 {
            if set >> i & 1 == 1 {
                table[set][n] = 2 * i as u8;
                n += 1;
            }
            i += 1;
        }
        set += 1;
    }
    table
};

/// Vector number `i` of `from`.
#[inline(always)]
fn load(_: Avx2, from: &[i16], i: usize) -> __m256i {
    let from = &from[16 * i..16 * i + 16];
    // SAFETY: those are 32 bytes, and the token proves that there is AVX2.
    unsafe { _mm256_loadu_si256(from.as_ptr().cast()) }
}

impl Simd for Avx2 {
    type V = __m256i;
    const LANES: usize = 16;
    const ZETAS: &'static Zetas = {
        static ZETAS: Zetas = Zetas::new(16);
        &ZETAS
    };

    #[inline(always)]
    fn load(self, from: &[i16; N], i: usize) -> __m256i {
        load(self, from, i)
    }
    #[inline(always)]
    fn constant(self, from: &'static [i16], i: usize) -> __m256i {
        load(self, from, i)
    }
    #[inline(always)]
    fn store(self, to: &mut [i16; N], i: usize, v: __m256i) {
        let to = &mut to[16 * i..16 * i + 16];
        // SAFETY: as in `load`.
        unsafe { _mm256_storeu_si256(to.as_mut_ptr().cast(), v) }
    }
    #[inline(always)]
    fn splat(self, x: i16) -> __m256i {
        // SAFETY: `self` proves that there is AVX2.
        unsafe { _mm256_set1_epi16(x) }
    }
    #[inline(always)]
    fn add(self, a: __m256i, b: __m256i) -> __m256i {
        // SAFETY: `self` proves that there is AVX2.
        unsafe { _mm256_add_epi16(a, b) }
    }
    #[inline(always)]
    fn sub(self, a: __m256i, b: __m256i) -> __m256i {
        // SAFETY: `self` proves that there is AVX2.
        unsafe { _mm256_sub_epi16(a, b) }
    }
    #[inline(always)]
    fn mul(self, a: __m256i, [w, w_round]: [__m256i; 2]) -> __m256i {
        // SAFETY: `self` proves that there is AVX2.
        unsafe {
            let t = _mm256_mulhrs_epi16(a, w_round);
            let tq = _mm256_mullo_epi16(t, _mm256_set1_epi16(Q));
            _mm256_sub_epi16(_mm256_mullo_epi16(a, w), tq)
        }
    }
    #[inline(always)]
    fn trn<const LEN: usize>(self, a: __m256i, b: __m256i) -> (__m256i, __m256i) {
        // SAFETY: `self` proves that there is AVX2.
        unsafe {
            match LEN {
                8 => (
                    _mm256_permute2x128_si256(a, b, 0x20),
                    _mm256_permute2x128_si256(a, b, 0x31),
                ),
                4 => (_mm256_unpacklo_epi64(a, b), _mm256_unpackhi_epi64(a, b)),
                2 => (
                    _mm256_blend_epi32(a, _mm256_slli_epi64(b, 32), 0b1010_1010),
                    _mm256_blend_epi32(_mm256_srli_epi64(a, 32), b, 0b1010_1010),
                ),
                _ => unreachable!(),
            }
        }
    }
    #[inline(always)]
    fn swap(self, a: __m256i) -> __m256i {
        // SAFETY: `self` proves that there is AVX2.
        unsafe { _mm256_or_si256(_mm256_slli_epi32(a, 16), _mm256_srli_epi32(a, 16)) }
    }
    #[inline(always)]
    fn dot(self, a: [__m256i; 3], twisted: [__m256i; 3], swapped: [__m256i; 3]) -> __m256i {
        // SAFETY: `self` proves that there is AVX2.
        unsafe {
            let sum = |b: [__m256i; 3]| {
                let first = _mm256_madd_epi16(a[0], b[0]);
                let second = _mm256_madd_epi16(a[1], b[1]);
                let third = _mm256_madd_epi16(a[2], b[2]);
                _mm256_add_epi32(_mm256_add_epi32(first, second), third)
            };
            let (even, odd) = (sum(twisted), sum(swapped));
            let low = _mm256_blend_epi16(even, _mm256_slli_epi32(odd, 16), 0b1010_1010);
            let high = _mm256_blend_epi16(_mm256_srli_epi32(even, 16), odd, 0b1010_1010);
            // Montgomery's reduction: the low halves of `sum` and `t q` are the same.
            let t = _mm256_mullo_epi16(low, _mm256_set1_epi16(Q_INVERSE));
            _mm256_sub_epi16(high, _mm256_mulhi_epi16(t, _mm256_set1_epi16(Q)))
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn load_16(from: &[u8; 16]) -> __m128i {
    // SAFETY: 16 bytes.
    unsafe { _mm_loadu_si128(from.as_ptr().cast()) }
}

#[inline]
#[target_feature(enable = "avx2")]
fn load_32(from: &[u8; 32]) -> __m256i {
    // SAFETY: 32 bytes.
    unsafe { _mm256_loadu_si256(from.as_ptr().cast()) }
}

#[inline]
#[target_feature(enable = "avx2")]
fn store_16(to: &mut [u8; 16], v: __m128i) {
    // SAFETY: 16 bytes.
    unsafe { _mm_storeu_si128(to.as_mut_ptr().cast(), v) }
}

#[inline]
#[target_feature(enable = "avx2")]
fn store_32(to: &mut [u8; 32], v: __m256i) {
    // SAFETY: 32 bytes.
    unsafe { _mm256_storeu_si256(to.as_mut_ptr().cast(), v) }
}

/// The same 16 bytes in both halves.
#[inline]
#[target_feature(enable = "avx2")]
fn both(x: [i8; 16]) -> __m256i {
    // SAFETY: 16 bytes.
    _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(x.as_ptr().cast()) })
}

/// Sixteen numbers of 12 bits.
#[inline]
#[target_feature(enable = "avx2")]
fn twelve_bits(from: &[u8; 24]) -> __m256i {
    let (first, last) = (from.first_chunk().unwrap(), from.last_chunk().unwrap());
    let x = _mm256_set_m128i(load_16(last), load_16(first));
    // The two bytes that each is in. The upper half of `x` starts with byte 8.
    #[rustfmt::skip]
    let place = _mm256_setr_epi8(
        0, 1, 1, 2, 3, 4, 4, 5, 6, 7, 7, 8, 9, 10, 10, 11,
        4, 5, 5, 6, 7, 8, 8, 9, 10, 11, 11, 12, 13, 14, 14, 15,
    );
    let x = _mm256_shuffle_epi8(x, place);
    let x = _mm256_blend_epi16(x, _mm256_srli_epi16(x, 4), 0b1010_1010);
    _mm256_and_si256(x, _mm256_set1_epi16(0xFFF))
}

/// Four by four words are transposed at a time.
#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn separate<const W: usize>(words: &[[u64; W]; 25], to: &mut [[u8; BLOCK]; W]) {
    if W % 4 != 0 {
        return super::separate(words, to);
    }
    for (l, to) in to.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        for (k, words) in words.as_chunks::<4>().0.iter().enumerate() {
            let row = |i: usize| {
                let row: &[u64; 4] = &words[i].as_chunks().0[l];
                // SAFETY: 32 bytes.
                unsafe { _mm256_loadu_si256(row.as_ptr().cast()) }
            };
            let (a, b, c, d) = (row(0), row(1), row(2), row(3));
            let (even, odd) = (_mm256_unpacklo_epi64(a, b), _mm256_unpackhi_epi64(a, b));
            let (even_2, odd_2) = (_mm256_unpacklo_epi64(c, d), _mm256_unpackhi_epi64(c, d));
            let lanes = [
                _mm256_permute2x128_si256(even, even_2, 0x20),
                _mm256_permute2x128_si256(odd, odd_2, 0x20),
                _mm256_permute2x128_si256(even, even_2, 0x31),
                _mm256_permute2x128_si256(odd, odd_2, 0x31),
            ];
            for (to, lane) in to.iter_mut().zip(lanes) {
                store_32(&mut to.as_chunks_mut().0[k], lane);
            }
        }
    }
}

/// Writes the coefficients of `x` that are in `set`, from place `count` on, as many as
/// there is room for, and returns the new count. What is behind them may change too.
#[inline]
#[target_feature(enable = "avx2,popcnt")]
fn append(to: &mut Poly, count: usize, x: __m128i, set: u8) -> usize {
    // To the front.
    // SAFETY: 8 bytes.
    let low = unsafe { _mm_loadl_epi64(KEEP[usize::from(set)].as_ptr().cast()) };
    let high = _mm_add_epi8(low, _mm_set1_epi8(1));
    let x = _mm_shuffle_epi8(x, _mm_unpacklo_epi8(low, high));
    let to_16 = |to: &mut [i16; 8], x| {
        // SAFETY: 16 bytes.
        unsafe { _mm_storeu_si128(to.as_mut_ptr().cast(), x) }
    };
    if count <= N - 8 {
        to_16(to.0[count..count + 8].first_chunk_mut().unwrap(), x);
    } else {
        // Behind the last of those that are there already.
        static SHIFT: [u8; 32] = {
            let mut places = [0x80; 32];
            let mut i = 0;
            while i < 16 {
                places[16 + i] = i as u8;
                i += 1;
            }
            places
        };
        let to: &mut [i16; 8] = to.0.last_chunk_mut().unwrap();
        let shift = load_16(SHIFT[2 * (N - count)..].first_chunk().unwrap());
        // SAFETY: 16 bytes.
        let before = unsafe { _mm_loadu_si128(to.as_ptr().cast()) };
        to_16(
            to,
            _mm_blendv_epi8(_mm_shuffle_epi8(x, shift), before, shift),
        );
    }
    (count + set.count_ones() as usize).min(N)
}

#[target_feature(enable = "avx2,popcnt")]
fn sample(_: Avx2, block: &[u8; BLOCK], to: &mut Poly, mut count: usize) -> usize {
    // The sets are all made before the first of them is used. Where a store goes depends
    // on the sets before, and a processor may let no load pass a store that it does not
    // know the place of: then each step of a single loop waits for the one before (Zen 3
    // took three times as long).
    let mut x = [_mm256_setzero_si256(); 7];
    for (i, x) in x.iter_mut().enumerate() {
        *x = twelve_bits(&block.as_chunks().0[i]);
    }
    let sets = |a, b| {
        let q = _mm256_set1_epi16(Q);
        let small = _mm256_packs_epi16(_mm256_cmpgt_epi16(q, a), _mm256_cmpgt_epi16(q, b));
        _mm256_movemask_epi8(small) as u32
    };
    let [a, b, c, d, e, f, g] = x;
    let last = sets(g, g);
    for ([a, b], sets) in [
        ([a, b], sets(a, b)),
        ([c, d], sets(c, d)),
        ([e, f], sets(e, f)),
    ] {
        count = append(to, count, _mm256_castsi256_si128(a), sets as u8);
        count = append(
            to,
            count,
            _mm256_extracti128_si256(a, 1),
            (sets >> 16) as u8,
        );
        count = append(to, count, _mm256_castsi256_si128(b), (sets >> 8) as u8);
        count = append(
            to,
            count,
            _mm256_extracti128_si256(b, 1),
            (sets >> 24) as u8,
        );
    }
    count = append(to, count, _mm256_castsi256_si128(g), last as u8);
    append(
        to,
        count,
        _mm256_extracti128_si256(g, 1),
        (last >> 16) as u8,
    )
}

#[target_feature(enable = "avx2")]
fn noise(s: Avx2, bytes: &[u8; 128], table: &NoiseTable, to: &mut Poly) {
    let low = _mm256_broadcastsi128_si256(load_16(&table.low));
    let high = _mm256_broadcastsi128_si256(load_16(&table.high));
    let nibble = _mm256_set1_epi8(15);
    // So that the bytes of each pair of unpacked vectors end up in order.
    let order = _mm256_setr_epi32(0, 2, 4, 6, 1, 3, 5, 7);
    for (i, bytes) in bytes.as_chunks::<32>().0.iter().enumerate() {
        let x = _mm256_permutevar8x32_epi32(load_32(bytes), order);
        let even = _mm256_and_si256(x, nibble);
        let odd = _mm256_and_si256(_mm256_srli_epi16(x, 4), nibble);
        for (j, x) in [
            _mm256_unpacklo_epi8(even, odd),
            _mm256_unpackhi_epi8(even, odd),
        ]
        .into_iter()
        .enumerate()
        {
            let (low, high) = (_mm256_shuffle_epi8(low, x), _mm256_shuffle_epi8(high, x));
            s.store(&mut to.0, 4 * i + 2 * j, _mm256_unpacklo_epi8(low, high));
            s.store(
                &mut to.0,
                4 * i + 2 * j + 1,
                _mm256_unpackhi_epi8(low, high),
            );
        }
    }
}

#[target_feature(enable = "avx2")]
fn encode(s: Avx2, p: &Poly, f: Factor, to: &mut [u8; 384]) {
    let (f, q) = (s.factor(f), _mm256_set1_epi16(Q));
    let merge = _mm256_set1_epi32(1 | 1 << 28);
    let pack = both([0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, -1, -1, -1, -1]);
    let join = _mm256_setr_epi32(0, 1, 2, 4, 5, 6, 3, 7);
    for (i, to) in to.as_chunks_mut::<24>().0.iter_mut().enumerate() {
        let x = s.mul(s.load(&p.0, i), f);
        // As numbers without a sign, the negative ones are the larger ones.
        let x = _mm256_min_epu16(x, _mm256_add_epi16(x, q));
        let x = _mm256_shuffle_epi8(_mm256_madd_epi16(x, merge), pack);
        let x = _mm256_permutevar8x32_epi32(x, join);
        store_16(to.first_chunk_mut().unwrap(), _mm256_castsi256_si128(x));
        let last: &mut [u8; 8] = to.last_chunk_mut().unwrap();
        // SAFETY: 8 bytes.
        unsafe { _mm_storel_epi64(last.as_mut_ptr().cast(), _mm256_extracti128_si256(x, 1)) };
    }
}

#[target_feature(enable = "avx2")]
fn decode(s: Avx2, bytes: &[u8; 384], to: &mut Poly) -> bool {
    let mut largest = _mm256_setzero_si256();
    for (i, bytes) in bytes.as_chunks::<24>().0.iter().enumerate() {
        let x = twelve_bits(bytes);
        largest = _mm256_max_epi16(largest, x);
        s.store(&mut to.0, i, x);
    }
    let too_large = _mm256_cmpgt_epi16(largest, _mm256_set1_epi16(Q - 1));
    _mm256_movemask_epi8(too_large) == 0
}

/// See [`Compress`].
#[inline]
#[target_feature(enable = "avx2")]
fn compress<const D: u32>(x: __m256i) -> __m256i {
    let bias = _mm256_set1_epi16(Compress::<D>::BIAS);
    let scale = _mm256_set1_epi16(Compress::<D>::SCALE);
    let t = _mm256_mulhrs_epi16(_mm256_sub_epi16(x, bias), scale);
    let shifted = _mm256_sll_epi16(x, _mm_cvtsi32_si128(D as i32));
    let rest = _mm256_sub_epi16(shifted, _mm256_mullo_epi16(t, _mm256_set1_epi16(Q)));
    let more = _mm256_cmpgt_epi16(rest, _mm256_set1_epi16(Q / 2));
    let t = _mm256_sub_epi16(t, more);
    _mm256_and_si256(t, _mm256_set1_epi16(Compress::<D>::MASK))
}

#[target_feature(enable = "avx2")]
fn compress_10(s: Avx2, p: &Poly, e: &Poly, to: &mut [u8; 320]) {
    let merge = _mm256_set1_epi32(1 | 1 << 26);
    let shift = _mm256_setr_epi32(12, 0, 12, 0, 12, 0, 12, 0);
    #[rustfmt::skip]
    let pack = _mm256_setr_epi8(
        0, 1, 2, 3, 4, 8, 9, 10, 11, 12, -1, -1, -1, -1, -1, -1,
        9, 10, 11, 12, -1, -1, -1, -1, -1, -1, 0, 1, 2, 3, 4, 8,
    );
    for (i, to) in to.as_chunks_mut::<20>().0.iter_mut().enumerate() {
        let x = compress::<10>(_mm256_add_epi16(s.load(&p.0, i), s.load(&e.0, i)));
        // Two, and then four, next to each other.
        let x = _mm256_madd_epi16(x, merge);
        let x = _mm256_srli_epi64(_mm256_sllv_epi32(x, shift), 12);
        let x = _mm256_shuffle_epi8(x, pack);
        let (low, high) = (_mm256_castsi256_si128(x), _mm256_extracti128_si256(x, 1));
        store_16(
            to.first_chunk_mut().unwrap(),
            _mm_blend_epi16(low, high, 0b1110_0000),
        );
        to[16..].copy_from_slice(&_mm_cvtsi128_si32(high).to_le_bytes());
    }
}

#[target_feature(enable = "avx2")]
fn decompress_10(s: Avx2, bytes: &[u8; 320], to: &mut Poly) {
    #[rustfmt::skip]
    let place = _mm256_setr_epi8(
        0, 1, 1, 2, 2, 3, 3, 4, 5, 6, 6, 7, 7, 8, 8, 9,
        6, 7, 7, 8, 8, 9, 9, 10, 11, 12, 12, 13, 13, 14, 14, 15,
    );
    let to_top = _mm256_set1_epi64x(64 | 16 << 16 | 4 << 32 | 1 << 48);
    let (mask, q) = (_mm256_set1_epi16(1023 << 5), _mm256_set1_epi16(Q));
    for (i, bytes) in bytes.as_chunks::<20>().0.iter().enumerate() {
        let (first, last) = (bytes.first_chunk().unwrap(), bytes.last_chunk().unwrap());
        let x = _mm256_set_m128i(load_16(last), load_16(first));
        let x = _mm256_mullo_epi16(_mm256_shuffle_epi8(x, place), to_top);
        let x = _mm256_and_si256(_mm256_srli_epi16(x, 1), mask);
        // `(2^5 y q + 2^14) / 2^15`.
        s.store(&mut to.0, i, _mm256_mulhrs_epi16(x, q));
    }
}

#[target_feature(enable = "avx2")]
fn compress_4(s: Avx2, p: &Poly, e: &Poly, to: &mut [u8; 128]) {
    let merge = _mm256_set1_epi16(1 | 16 << 8);
    let order = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
    let four_bits = |i| {
        let sum = _mm256_add_epi16(s.load(&p.0, i), s.load(&e.0, i));
        compress::<4>(sum)
    };
    for (i, to) in to.as_chunks_mut::<32>().0.iter_mut().enumerate() {
        let a = _mm256_packus_epi16(four_bits(4 * i), four_bits(4 * i + 1));
        let b = _mm256_packus_epi16(four_bits(4 * i + 2), four_bits(4 * i + 3));
        let (a, b) = (
            _mm256_maddubs_epi16(a, merge),
            _mm256_maddubs_epi16(b, merge),
        );
        let x = _mm256_packus_epi16(a, b);
        store_32(to, _mm256_permutevar8x32_epi32(x, order));
    }
}

#[target_feature(enable = "avx2")]
fn decompress_4(s: Avx2, bytes: &[u8; 128], to: &mut Poly) {
    #[rustfmt::skip]
    let place = _mm256_setr_epi8(
        0, -1, 0, -1, 1, -1, 1, -1, 2, -1, 2, -1, 3, -1, 3, -1,
        4, -1, 4, -1, 5, -1, 5, -1, 6, -1, 6, -1, 7, -1, 7, -1,
    );
    let to_place = _mm256_set1_epi32(1 << 11 | 1 << 23);
    let (mask, q) = (_mm256_set1_epi16(15 << 11), _mm256_set1_epi16(Q));
    for (i, bytes) in bytes.as_chunks::<8>().0.iter().enumerate() {
        let x = _mm256_set1_epi64x(i64::from_le_bytes(*bytes));
        let x = _mm256_mullo_epi16(_mm256_shuffle_epi8(x, place), to_place);
        // `(2^11 y q + 2^14) / 2^15`.
        s.store(
            &mut to.0,
            i,
            _mm256_mulhrs_epi16(_mm256_and_si256(x, mask), q),
        );
    }
}

#[target_feature(enable = "avx2")]
fn add_message(s: Avx2, message: &[u8; 32], to: &mut Poly) {
    let bits: [i16; 16] = core::array::from_fn(|i| (1u16 << i) as i16);
    let (bits, half) = (load(s, &bits, 0), _mm256_set1_epi16(Q / 2 + 1));
    for (i, bytes) in message.as_chunks::<2>().0.iter().enumerate() {
        let x = _mm256_and_si256(_mm256_set1_epi16(i16::from_le_bytes(*bytes)), bits);
        let x = _mm256_and_si256(_mm256_cmpeq_epi16(x, bits), half);
        let x = _mm256_add_epi16(s.load(&to.0, i), x);
        s.store(&mut to.0, i, x);
    }
}

#[target_feature(enable = "avx2")]
fn message(s: Avx2, v: &Poly, w: &Poly, to: &mut [u8; 32]) {
    let (one, quarter) = (s.factor(Factor::ONE), _mm256_set1_epi16(Q / 4));
    let is_one = |i| {
        let x = s.mul(_mm256_sub_epi16(s.load(&v.0, i), s.load(&w.0, i)), one);
        _mm256_cmpgt_epi16(_mm256_abs_epi16(x), quarter)
    };
    for (i, to) in to.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = _mm256_packs_epi16(is_one(2 * i), is_one(2 * i + 1));
        let x = _mm256_permute4x64_epi64(x, 0b11_01_10_00);
        *to = _mm256_movemask_epi8(x).to_le_bytes();
    }
}

super::backend!(Avx2, "AVX2", ["avx2,popcnt"], [4, 4, 4, 8]);
