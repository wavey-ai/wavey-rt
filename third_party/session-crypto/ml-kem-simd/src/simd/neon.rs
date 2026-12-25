//! Eight coefficients at a time, with NEON, which every AArch64 processor has that
//! this is compiled for.

use super::{Backend, Compress, Poly, Prepared, Simd, BLOCK};
use crate::field::{Factor, NoiseTable, Zetas, N, Q, Q_INVERSE};
use crate::kernels;
use core::arch::aarch64::*;

/// Nothing to prove: this module is only there if the compiler was told that every
/// processor that will run the program has NEON.
#[derive(Clone, Copy)]
pub(crate) struct Neon;

/// Table for `sample`: for each set of eight coefficients to be kept, the numbers of
/// their bytes.
static KEEP: [[u8; 16]; 256] = {
    let mut table = [[0xFF; 16]; 256];
    let mut set = 0;
    while set < 256 {
        let (mut i, mut n) = (0, 0);
        while i < 8 {
            if set >> i & 1 == 1 {
                table[set][n] = 2 * i as u8;
                table[set][n + 1] = 2 * i as u8 + 1;
                n += 2;
            }
            i += 1;
        }
        set += 1;
    }
    table
};

#[inline]
#[target_feature(enable = "neon")]
fn load_16(from: &[u8; 16]) -> uint8x16_t {
    // SAFETY: 16 bytes.
    unsafe { vld1q_u8(from.as_ptr()) }
}

#[inline]
#[target_feature(enable = "neon")]
fn store_16(to: &mut [u8; 16], v: uint8x16_t) {
    // SAFETY: 16 bytes.
    unsafe { vst1q_u8(to.as_mut_ptr(), v) }
}

#[inline]
#[target_feature(enable = "neon")]
fn load_8(from: [i16; 8]) -> int16x8_t {
    // SAFETY: 16 bytes.
    unsafe { vld1q_s16(from.as_ptr()) }
}

/// Vector number `i` of `from`.
#[inline(always)]
fn load(_: Neon, from: &[i16], i: usize) -> int16x8_t {
    let from = &from[8 * i..8 * i + 8];
    // SAFETY: those are 16 bytes.
    unsafe { vld1q_s16(from.as_ptr()) }
}

impl Simd for Neon {
    type V = int16x8_t;
    const LANES: usize = 8;
    const ZETAS: &'static Zetas = {
        static ZETAS: Zetas = Zetas::new(8);
        &ZETAS
    };

    #[inline(always)]
    fn load(self, from: &[i16; N], i: usize) -> int16x8_t {
        load(self, from, i)
    }
    #[inline(always)]
    fn constant(self, from: &'static [i16], i: usize) -> int16x8_t {
        load(self, from, i)
    }
    #[inline(always)]
    fn store(self, to: &mut [i16; N], i: usize, v: int16x8_t) {
        let to = &mut to[8 * i..8 * i + 8];
        // SAFETY: those are 16 bytes.
        unsafe { vst1q_s16(to.as_mut_ptr(), v) }
    }
    #[inline(always)]
    fn splat(self, x: i16) -> int16x8_t {
        // SAFETY: there is NEON.
        unsafe { vdupq_n_s16(x) }
    }
    #[inline(always)]
    fn add(self, a: int16x8_t, b: int16x8_t) -> int16x8_t {
        // SAFETY: there is NEON.
        unsafe { vaddq_s16(a, b) }
    }
    #[inline(always)]
    fn sub(self, a: int16x8_t, b: int16x8_t) -> int16x8_t {
        // SAFETY: there is NEON.
        unsafe { vsubq_s16(a, b) }
    }
    #[inline(always)]
    fn mul(self, a: int16x8_t, [w, w_round]: [int16x8_t; 2]) -> int16x8_t {
        // SAFETY: there is NEON.
        unsafe {
            let t = vqrdmulhq_s16(a, w_round);
            vmlsq_s16(vmulq_s16(a, w), t, vdupq_n_s16(Q))
        }
    }
    #[inline(always)]
    fn trn<const LEN: usize>(self, a: int16x8_t, b: int16x8_t) -> (int16x8_t, int16x8_t) {
        // SAFETY: there is NEON.
        unsafe {
            match LEN {
                4 => {
                    let (a, b) = (vreinterpretq_s64_s16(a), vreinterpretq_s64_s16(b));
                    (
                        vreinterpretq_s16_s64(vtrn1q_s64(a, b)),
                        vreinterpretq_s16_s64(vtrn2q_s64(a, b)),
                    )
                }
                2 => {
                    let (a, b) = (vreinterpretq_s32_s16(a), vreinterpretq_s32_s16(b));
                    (
                        vreinterpretq_s16_s32(vtrn1q_s32(a, b)),
                        vreinterpretq_s16_s32(vtrn2q_s32(a, b)),
                    )
                }
                _ => unreachable!(),
            }
        }
    }
    #[inline(always)]
    fn swap(self, a: int16x8_t) -> int16x8_t {
        // SAFETY: there is NEON.
        unsafe { vrev32q_s16(a) }
    }
    #[inline(always)]
    fn dot(self, a: [int16x8_t; 3], twisted: [int16x8_t; 3], swapped: [int16x8_t; 3]) -> int16x8_t {
        // SAFETY: there is NEON.
        unsafe {
            let sum = |b: [int16x8_t; 3]| {
                let low = vmull_s16(vget_low_s16(a[0]), vget_low_s16(b[0]));
                let low = vmlal_s16(low, vget_low_s16(a[1]), vget_low_s16(b[1]));
                let low = vmlal_s16(low, vget_low_s16(a[2]), vget_low_s16(b[2]));
                let high = vmull_high_s16(a[0], b[0]);
                let high = vmlal_high_s16(high, a[1], b[1]);
                let high = vmlal_high_s16(high, a[2], b[2]);
                vpaddq_s32(low, high)
            };
            let (even, odd) = (sum(twisted), sum(swapped));
            let low = vuzp1q_s16(vreinterpretq_s16_s32(even), vreinterpretq_s16_s32(odd));
            // Montgomery's reduction: the low halves of `sum` and `t q` are the same.
            let t = vmulq_s16(low, vdupq_n_s16(Q_INVERSE));
            let q = vdupq_n_s16(Q);
            let even = vmlsl_s16(even, vget_low_s16(t), vget_low_s16(q));
            let odd = vmlsl_high_s16(odd, t, q);
            vtrn2q_s16(vreinterpretq_s16_s32(even), vreinterpretq_s16_s32(odd))
        }
    }
}

/// Two by two words are transposed at a time.
#[inline]
#[target_feature(enable = "neon")]
fn separate<const W: usize>(words: &[[u64; W]; 25], to: &mut [[u8; BLOCK]; W]) {
    if W % 2 != 0 {
        return super::separate(words, to);
    }
    for (l, [first, second]) in to.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        for (k, words) in words.as_chunks::<2>().0.iter().enumerate() {
            let [a, b] = [0, 1].map(|i| {
                let row: &[u64; 2] = &words[i].as_chunks().0[l];
                // SAFETY: 16 bytes.
                unsafe { vld1q_u64(row.as_ptr()) }
            });
            store_16(
                &mut first.as_chunks_mut().0[k],
                vreinterpretq_u8_u64(vtrn1q_u64(a, b)),
            );
            store_16(
                &mut second.as_chunks_mut().0[k],
                vreinterpretq_u8_u64(vtrn2q_u64(a, b)),
            );
        }
    }
}

/// Eight numbers of 12 bits, given the places of the bytes in which they are.
#[inline]
#[target_feature(enable = "neon")]
fn twelve_bits(x: uint8x16_t, place: uint8x16_t) -> int16x8_t {
    let x = vreinterpretq_u16_u8(vqtbl1q_u8(x, place));
    let x = vshlq_u16(x, load_8([0, -4, 0, -4, 0, -4, 0, -4]));
    vreinterpretq_s16_u16(vandq_u16(x, vdupq_n_u16(0xFFF)))
}

const FIRST_TWELVE: [u8; 16] = [0, 1, 1, 2, 3, 4, 4, 5, 6, 7, 7, 8, 9, 10, 10, 11];
const LAST_TWELVE: [u8; 16] = [4, 5, 5, 6, 7, 8, 8, 9, 10, 11, 11, 12, 13, 14, 14, 15];

#[target_feature(enable = "neon")]
fn sample(_: Neon, block: &[u8; BLOCK], to: &mut Poly, mut count: usize) -> usize {
    let (first, last) = (load_16(&FIRST_TWELVE), load_16(&LAST_TWELVE));
    let q = vdupq_n_s16(Q);
    let bits = vreinterpretq_u16_s16(load_8([1, 2, 4, 8, 16, 32, 64, 128]));
    for bytes in block[..168].as_chunks::<24>().0 {
        for (bytes, place) in [
            (bytes.first_chunk().unwrap(), first),
            (bytes.last_chunk().unwrap(), last),
        ] {
            let x = twelve_bits(load_16(bytes), place);
            let keep = vaddvq_u16(vandq_u16(vcltq_s16(x, q), bits));
            let kept = vqtbl1q_u8(
                vreinterpretq_u8_s16(x),
                load_16(&KEEP[keep as usize & 0xFF]),
            );
            let kept = vreinterpretq_s16_u8(kept);
            if let Some(to) = to.0[count..].first_chunk_mut::<8>() {
                // SAFETY: 16 bytes.
                unsafe { vst1q_s16(to.as_mut_ptr(), kept) };
            } else {
                let mut last = [0i16; 8];
                // SAFETY: 16 bytes.
                unsafe { vst1q_s16(last.as_mut_ptr(), kept) };
                let room = N - count;
                to.0[count..].copy_from_slice(&last[..room]);
            }
            count += keep.count_ones() as usize;
            if count >= N {
                return N;
            }
        }
    }
    count
}

#[target_feature(enable = "neon")]
fn noise(s: Neon, bytes: &[u8; 128], table: &NoiseTable, to: &mut Poly) {
    let (low, high) = (load_16(&table.low), load_16(&table.high));
    for (i, bytes) in bytes.as_chunks::<16>().0.iter().enumerate() {
        let x = load_16(bytes);
        let (even, odd) = (vandq_u8(x, vdupq_n_u8(15)), vshrq_n_u8(x, 4));
        for (j, x) in [vzip1q_u8(even, odd), vzip2q_u8(even, odd)]
            .into_iter()
            .enumerate()
        {
            let (low, high) = (vqtbl1q_u8(low, x), vqtbl1q_u8(high, x));
            let at = 4 * i + 2 * j;
            s.store(&mut to.0, at, vreinterpretq_s16_u8(vzip1q_u8(low, high)));
            s.store(
                &mut to.0,
                at + 1,
                vreinterpretq_s16_u8(vzip2q_u8(low, high)),
            );
        }
    }
}

#[target_feature(enable = "neon")]
fn encode(s: Neon, p: &Poly, f: Factor, to: &mut [u8; 384]) {
    let (f, q) = (s.factor(f), vdupq_n_s16(Q));
    let first = load_16(&[0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, 16, 17, 18, 20]);
    let last = load_16(&[
        5, 6, 8, 9, 10, 12, 13, 14, 255, 255, 255, 255, 255, 255, 255, 255,
    ]);
    // Eight coefficients, in each 32 bits 24 of them.
    let four = |i| {
        let x = s.mul(s.load(&p.0, i), f);
        // As numbers without a sign, the negative ones are the larger ones.
        let more = vreinterpretq_u16_s16(vaddq_s16(x, q));
        let x = vreinterpretq_u32_u16(vminq_u16(vreinterpretq_u16_s16(x), more));
        vreinterpretq_u8_u32(vsliq_n_u32(x, vshrq_n_u32(x, 16), 12))
    };
    for (i, to) in to.as_chunks_mut::<24>().0.iter_mut().enumerate() {
        let x = uint8x16x2_t(four(2 * i), four(2 * i + 1));
        store_16(to.first_chunk_mut().unwrap(), vqtbl2q_u8(x, first));
        let x = vget_low_u8(vqtbl1q_u8(x.1, last));
        let to: &mut [u8; 8] = to.last_chunk_mut().unwrap();
        // SAFETY: 8 bytes.
        unsafe { vst1_u8(to.as_mut_ptr(), x) };
    }
}

#[target_feature(enable = "neon")]
fn decode(s: Neon, bytes: &[u8; 384], to: &mut Poly) -> bool {
    let (first, last) = (load_16(&FIRST_TWELVE), load_16(&LAST_TWELVE));
    let mut largest = vdupq_n_s16(0);
    for (i, bytes) in bytes.as_chunks::<24>().0.iter().enumerate() {
        let a = twelve_bits(load_16(bytes.first_chunk().unwrap()), first);
        let b = twelve_bits(load_16(bytes.last_chunk().unwrap()), last);
        largest = vmaxq_s16(largest, vmaxq_s16(a, b));
        s.store(&mut to.0, 2 * i, a);
        s.store(&mut to.0, 2 * i + 1, b);
    }
    vmaxvq_s16(largest) < Q
}

/// See [`Compress`].
#[inline]
#[target_feature(enable = "neon")]
fn compress<const D: u32>(x: int16x8_t) -> int16x8_t {
    let bias = vdupq_n_s16(Compress::<D>::BIAS);
    let scale = vdupq_n_s16(Compress::<D>::SCALE);
    let t = vqrdmulhq_s16(vsubq_s16(x, bias), scale);
    let rest = vmlsq_s16(vshlq_s16(x, vdupq_n_s16(D as i16)), t, vdupq_n_s16(Q));
    let more = vcgtq_s16(rest, vdupq_n_s16(Q / 2));
    let t = vsubq_s16(t, vreinterpretq_s16_u16(more));
    vandq_s16(t, vdupq_n_s16(Compress::<D>::MASK))
}

#[target_feature(enable = "neon")]
fn compress_10(s: Neon, p: &Poly, e: &Poly, to: &mut [u8; 320]) {
    let first = load_16(&[0, 1, 2, 3, 4, 8, 9, 10, 11, 12, 16, 17, 18, 19, 20, 24]);
    let last = load_16(&[
        9, 10, 11, 12, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
    ]);
    // Eight coefficients, in each 64 bits 40 of them.
    let eight = |i| {
        let x = compress::<10>(vaddq_s16(s.load(&p.0, i), s.load(&e.0, i)));
        let x = vreinterpretq_u32_s16(x);
        let x = vreinterpretq_u64_u32(vsliq_n_u32(x, vshrq_n_u32(x, 16), 10));
        vreinterpretq_u8_u64(vsliq_n_u64(x, vshrq_n_u64(x, 32), 20))
    };
    for (i, to) in to.as_chunks_mut::<20>().0.iter_mut().enumerate() {
        let x = uint8x16x2_t(eight(2 * i), eight(2 * i + 1));
        store_16(to.first_chunk_mut().unwrap(), vqtbl2q_u8(x, first));
        let x = vgetq_lane_u32(vreinterpretq_u32_u8(vqtbl1q_u8(x.1, last)), 0);
        to[16..].copy_from_slice(&x.to_le_bytes());
    }
}

#[target_feature(enable = "neon")]
fn decompress_10(s: Neon, bytes: &[u8; 320], to: &mut Poly) {
    let first = load_16(&[0, 1, 1, 2, 2, 3, 3, 4, 5, 6, 6, 7, 7, 8, 8, 9]);
    let last = load_16(&[6, 7, 7, 8, 8, 9, 9, 10, 11, 12, 12, 13, 13, 14, 14, 15]);
    let to_top = load_8([6, 4, 2, 0, 6, 4, 2, 0]);
    let (mask, q) = (vdupq_n_s16(1023 << 5), vdupq_n_s16(Q));
    for (i, bytes) in bytes.as_chunks::<20>().0.iter().enumerate() {
        for (j, x) in [
            vqtbl1q_u8(load_16(bytes.first_chunk().unwrap()), first),
            vqtbl1q_u8(load_16(bytes.last_chunk().unwrap()), last),
        ]
        .into_iter()
        .enumerate()
        {
            let x = vshrq_n_u16(vshlq_u16(vreinterpretq_u16_u8(x), to_top), 1);
            // `(2^5 y q + 2^14) / 2^15`.
            let x = vqrdmulhq_s16(vandq_s16(vreinterpretq_s16_u16(x), mask), q);
            s.store(&mut to.0, 2 * i + j, x);
        }
    }
}

#[target_feature(enable = "neon")]
fn compress_4(s: Neon, p: &Poly, e: &Poly, to: &mut [u8; 128]) {
    // Sixteen coefficients as bytes.
    let sixteen = |i| {
        let [a, b] = [i, i + 1].map(|i| {
            let x = compress::<4>(vaddq_s16(s.load(&p.0, i), s.load(&e.0, i)));
            vreinterpretq_u8_s16(x)
        });
        vreinterpretq_u16_u8(vuzp1q_u8(a, b))
    };
    for (i, to) in to.as_chunks_mut::<16>().0.iter_mut().enumerate() {
        let [a, b] = [4 * i, 4 * i + 2].map(|i| {
            let x = sixteen(i);
            vreinterpretq_u8_u16(vsraq_n_u16(x, x, 4))
        });
        store_16(to, vuzp1q_u8(a, b));
    }
}

#[target_feature(enable = "neon")]
fn decompress_4(s: Neon, bytes: &[u8; 128], to: &mut Poly) {
    let (zero, q) = (vdupq_n_u8(0), vdupq_n_s16(Q));
    for (i, bytes) in bytes.as_chunks::<16>().0.iter().enumerate() {
        let x = load_16(bytes);
        let even = vandq_u8(vshlq_n_u8(x, 3), vdupq_n_u8(15 << 3));
        let odd = vandq_u8(vshrq_n_u8(x, 1), vdupq_n_u8(15 << 3));
        let (a, b) = (vzip1q_u8(even, odd), vzip2q_u8(even, odd));
        for (j, x) in [
            vzip1q_u8(zero, a),
            vzip2q_u8(zero, a),
            vzip1q_u8(zero, b),
            vzip2q_u8(zero, b),
        ]
        .into_iter()
        .enumerate()
        {
            // `(2^11 y q + 2^14) / 2^15`.
            s.store(
                &mut to.0,
                4 * i + j,
                vqrdmulhq_s16(vreinterpretq_s16_u8(x), q),
            );
        }
    }
}

#[target_feature(enable = "neon")]
fn add_message(s: Neon, message: &[u8; 32], to: &mut Poly) {
    let bits = load_8([1, 2, 4, 8, 16, 32, 64, 128]);
    let half = vdupq_n_s16(Q / 2 + 1);
    for (i, byte) in message.iter().enumerate() {
        let is_one = vtstq_s16(vdupq_n_s16(i16::from(*byte)), bits);
        let x = vandq_s16(vreinterpretq_s16_u16(is_one), half);
        let x = vaddq_s16(s.load(&to.0, i), x);
        s.store(&mut to.0, i, x);
    }
}

#[target_feature(enable = "neon")]
fn message(s: Neon, v: &Poly, w: &Poly, to: &mut [u8; 32]) {
    let (one, quarter) = (s.factor(Factor::ONE), vdupq_n_s16(Q / 4));
    let bits = vreinterpretq_u16_s16(load_8([1, 2, 4, 8, 16, 32, 64, 128]));
    for (i, to) in to.iter_mut().enumerate() {
        let x = s.mul(vsubq_s16(s.load(&v.0, i), s.load(&w.0, i)), one);
        let is_one = vcgtq_s16(vabsq_s16(x), quarter);
        *to = vaddvq_u16(vandq_u16(is_one, bits)) as u8;
    }
}

super::backend!(Neon, "NEON", ["neon"], [4, 4, 2, 8]);
