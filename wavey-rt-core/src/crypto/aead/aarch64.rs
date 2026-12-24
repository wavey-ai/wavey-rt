//! AES-256-GCM primitives for AArch64: ARMv8 AES (`AESE` / `AESMC`) and the
//! 64-bit polynomial multiply (`PMULL`), with `EOR3` (three-way XOR, FEAT_SHA3)
//! where the CPU has it.
//!
//! Two kernels share this code:
//!
//! | kernel          | needs                          |
//! |-----------------|--------------------------------|
//! | `neon-aes`      | NEON, FEAT_AES, FEAT_PMULL     |
//! | `neon-aes-eor3` | the same and FEAT_SHA3         |
//!
//! (rustc's `aes` target feature on AArch64 is FEAT_AES and FEAT_PMULL together.)
//!
//! `neon-aes-eor3` replaces pairs of `EOR` by one `EOR3` in the GHASH sums and
//! in the last AES round. On an Apple M4 it measured within 1% of `neon-aes`
//! at every size (1316 bytes: 154 ns against 156 ns to seal, 147 ns against
//! 147 ns to open, minima of six interleaved runs whose spread was 20%), which
//! is no difference. `neon-aes` is therefore the automatic choice, and
//! `WAVEY_RT_AEAD=neon-aes-eor3` selects the other for a CPU where it helps.
//!
//! GHASH-domain register layout: lane 0 holds the *high* limb of `phi(a)` and
//! lane 1 the low limb. That is what `REV64` makes of a block as loaded, so
//! converting a block costs one instruction. `PMULL` / `PMULL2` multiply
//! lane 0 by lane 0 or lane 1 by lane 1; the table keeps each power a second
//! time with its limbs exchanged (`KeyData::hsw`) so that the two cross
//! products are like-lane multiplications too. Carry-less products are plain
//! 128-bit integers: lane 0 low, lane 1 high.

use super::gcm::{self, Backend, KeyData, POLY};
use core::arch::aarch64::*;

/// Two `u64` lanes at the alignment of a vector register.
#[repr(C, align(16))]
struct Lanes([u64; 2]);

/// The reduction constant as a vector: `POLY` in lane 0.
static POLY_V: Lanes = Lanes([POLY, 0]);

/// Loads two `u64` lanes from `p` as a vector that stays a vector.
///
/// The load is volatile on purpose. `PMULL` takes its operands from vector
/// registers, but its intrinsic is typed on 64-bit scalars, and LLVM narrows
/// an ordinary vector load whose lanes are only extracted into scalar loads
/// in *general-purpose* registers, hoists them out of the loop, and then moves
/// them back into vector registers (`FMOV` / `DUP`) for every multiplication:
/// some thirty register-file crossings per 128-byte chunk, measured at about
/// 15% of the kernel's time on an Apple M4. A volatile load is performed as
/// written, 16 bytes into a vector register.
///
/// # Safety
///
/// `p` must point to 16 readable bytes at a 16-byte aligned address (a
/// volatile read needs the alignment of the type it reads, here a vector).
#[inline(always)]
unsafe fn load_lanes(p: *const [u64; 2]) -> poly64x2_t {
    // SAFETY: the caller guarantees a readable `[u64; 2]` aligned to 16
    // bytes; `uint64x2_t` is 16 bytes of plain data with that alignment.
    unsafe { vreinterpretq_p64_u64(core::ptr::read_volatile(p.cast::<uint64x2_t>())) }
}

// `load_lanes` needs every table entry at a 16-byte aligned address.
const _: () = {
    assert!(core::mem::align_of::<KeyData>() == 16);
    assert!(core::mem::offset_of!(KeyData, h) % 16 == 0);
    assert!(core::mem::offset_of!(KeyData, hsw) % 16 == 0);
};

/// NEON backend; `EOR3` selects the three-way XOR instruction.
pub(super) struct Neon<const EOR3: bool>;

impl<const EOR3: bool> Neon<EOR3> {
    /// `a ^ b ^ c`.
    ///
    /// # Safety
    ///
    /// NEON, and FEAT_SHA3 if `EOR3` (see [`Backend`]).
    #[inline(always)]
    unsafe fn xor3(a: uint8x16_t, b: uint8x16_t, c: uint8x16_t) -> uint8x16_t {
        // SAFETY: register-only instructions; the features are the caller's
        // contract, and `veor3q_u8` is only reached when `EOR3` says the
        // caller enabled `sha3`.
        unsafe {
            if EOR3 {
                veor3q_u8(a, b, c)
            } else {
                veorq_u8(veorq_u8(a, b), c)
            }
        }
    }
}

// SAFETY: every method uses only NEON, FEAT_AES and FEAT_PMULL instructions
// (and FEAT_SHA3's EOR3 when `EOR3` is true); the entry points below enable
// exactly those features and are only called after run-time detection.
// Memory accesses are the 16 bytes each method documents.
unsafe impl<const EOR3: bool> Backend for Neon<EOR3> {
    type X = uint8x16_t;
    type V = uint8x16_t;
    /// The next counter block (as four `u32` lanes; the counter is lane 3,
    /// big-endian on the wire), and its counter value as an integer.
    type Ctr = (uint32x4_t, u32);
    const VECS: usize = 8;

    #[inline(always)]
    unsafe fn sub_word(w: u32) -> u32 {
        // SAFETY: register-only. AESE is AddRoundKey, SubBytes, ShiftRows.
        // With a zero round key and the word in all four columns, every row
        // of the state is one repeated byte, so ShiftRows changes nothing and
        // each column comes out as SubWord(w).
        unsafe {
            let v = vreinterpretq_u8_u32(vdupq_n_u32(w));
            let s = vaeseq_u8(v, vdupq_n_u8(0));
            vgetq_lane_u32::<0>(vreinterpretq_u32_u8(s))
        }
    }

    #[inline(always)]
    fn store_power(k: &mut KeyData, i: usize, hi: u64, lo: u64) {
        k.h[i] = [hi, lo];
        k.hsw[i] = [lo, hi];
    }

    #[inline(always)]
    unsafe fn x_zero() -> uint8x16_t {
        // SAFETY: register-only.
        unsafe { vdupq_n_u8(0) }
    }

    #[inline(always)]
    unsafe fn x_load(p: *const u8) -> uint8x16_t {
        // SAFETY: the caller guarantees 16 readable bytes; no alignment needed.
        unsafe { vld1q_u8(p) }
    }

    #[inline(always)]
    unsafe fn x_store(p: *mut u8, x: uint8x16_t) {
        // SAFETY: the caller guarantees 16 writable bytes; no alignment needed.
        unsafe { vst1q_u8(p, x) }
    }

    #[inline(always)]
    unsafe fn x_xor(a: uint8x16_t, b: uint8x16_t) -> uint8x16_t {
        // SAFETY: register-only.
        unsafe { veorq_u8(a, b) }
    }

    #[inline(always)]
    unsafe fn x_and(a: uint8x16_t, b: uint8x16_t) -> uint8x16_t {
        // SAFETY: register-only.
        unsafe { vandq_u8(a, b) }
    }

    #[inline(always)]
    unsafe fn x_to_ghash(x: uint8x16_t) -> uint8x16_t {
        // SAFETY: register-only. Reversing the bytes of each half makes lane 0
        // the big-endian value of bytes 0..8 (the high limb) and lane 1 that
        // of bytes 8..16.
        unsafe { vrev64q_u8(x) }
    }

    #[inline(always)]
    unsafe fn x_from_ghash(x: uint8x16_t) -> uint8x16_t {
        // SAFETY: register-only; the conversion is its own inverse.
        unsafe { vrev64q_u8(x) }
    }

    #[inline(always)]
    unsafe fn x_lengths(aad_bits: u64, data_bits: u64) -> uint8x16_t {
        // SAFETY: register-only. The block is `aad_bits || data_bits`
        // big-endian: high limb (lane 0) the AAD length, low limb the data's.
        unsafe { vreinterpretq_u8_u64(vcombine_u64(vcreate_u64(aad_bits), vcreate_u64(data_bits))) }
    }

    #[inline(always)]
    unsafe fn x_mul_acc(acc: &mut [uint8x16_t; 3], x: uint8x16_t, k: &KeyData, i: usize) {
        // SAFETY: the two loads read one `[u64; 2]` table entry each (index
        // checked by the slice access). Every entry is 16-byte aligned:
        // `KeyData` is `repr(C, align(16))` and `h` and `hsw` start at
        // offsets 240 and 368 (checked at compile time below). The rest is
        // register-only.
        unsafe {
            let x = vreinterpretq_p64_u8(x);
            let h = load_lanes(&k.h[i]);
            let hs = load_lanes(&k.hsw[i]);
            // x = [x.hi, x.lo], h = [h.hi, h.lo], hs = [h.lo, h.hi].
            let hh = vmull_p64(vgetq_lane_p64::<0>(x), vgetq_lane_p64::<0>(h));
            let ll = vmull_high_p64(x, h);
            let m1 = vmull_p64(vgetq_lane_p64::<0>(x), vgetq_lane_p64::<0>(hs));
            let m2 = vmull_high_p64(x, hs);
            acc[0] = veorq_u8(acc[0], vreinterpretq_u8_p128(ll));
            acc[1] = Self::xor3(acc[1], vreinterpretq_u8_p128(m1), vreinterpretq_u8_p128(m2));
            acc[2] = veorq_u8(acc[2], vreinterpretq_u8_p128(hh));
        }
    }

    #[inline(always)]
    unsafe fn x_reduce(acc: &[uint8x16_t; 3]) -> uint8x16_t {
        // SAFETY: one load of the static `POLY_V` (16-byte aligned by its
        // type); the rest is register-only.
        unsafe {
            let zero = vdupq_n_u8(0);
            let poly = load_lanes(&POLY_V.0);
            // T = hi * 2^128 ^ mid * 2^64 ^ lo.
            let lo = veorq_u8(acc[0], vextq_u8::<8>(zero, acc[1]));
            let hi = veorq_u8(acc[2], vextq_u8::<8>(acc[1], zero));
            // Montgomery reduction: add `t0 * P` to cancel limb 0, then the
            // same for the new limb 1 (`P = 2^128 + POLY * 2^64 + 1`); what is
            // left is limbs 3 and 2. As two folds by POLY:
            //   v = t0 * POLY;  x = [t1 ^ v.lo, t0 ^ v.hi]
            //   w = x.lane0 * POLY;  result = hi ^ [x.lane1, x.lane0] ^ w
            let v = vmull_p64(
                vgetq_lane_p64::<0>(vreinterpretq_p64_u8(lo)),
                vgetq_lane_p64::<0>(poly),
            );
            let x = veorq_u8(vextq_u8::<8>(lo, lo), vreinterpretq_u8_p128(v));
            let w = vmull_p64(
                vgetq_lane_p64::<0>(vreinterpretq_p64_u8(x)),
                vgetq_lane_p64::<0>(poly),
            );
            let r = Self::xor3(hi, vextq_u8::<8>(x, x), vreinterpretq_u8_p128(w));
            // `r` is a plain integer (lane 0 low); the GHASH layout wants the
            // high limb in lane 0.
            vextq_u8::<8>(r, r)
        }
    }

    #[inline(always)]
    unsafe fn x_aes_xor<const N: usize>(
        k: &KeyData,
        blocks: &[uint8x16_t; N],
        data: &[uint8x16_t; N],
    ) -> [uint8x16_t; N] {
        // SAFETY: each load reads one 16-byte round key from `k.rk`; the rest
        // is register-only. AESE xors the round key in *before* SubBytes and
        // ShiftRows, so rounds 0..=12 are AESE + AESMC with keys 0..=12, the
        // last round is AESE with key 13, and key 14 is xored in at the end,
        // together with the data.
        unsafe {
            let mut s = *blocks;
            for rk in &k.rk[..13] {
                let rk = vld1q_u8(rk.as_ptr());
                for b in s.iter_mut() {
                    *b = vaesmcq_u8(vaeseq_u8(*b, rk));
                }
            }
            let k13 = vld1q_u8(k.rk[13].as_ptr());
            let k14 = vld1q_u8(k.rk[14].as_ptr());
            for (b, d) in s.iter_mut().zip(data) {
                *b = Self::xor3(vaeseq_u8(*b, k13), k14, *d);
            }
            s
        }
    }

    #[inline(always)]
    unsafe fn ctr_init(nonce: &[u8; 12]) -> (uint32x4_t, u32) {
        let mut block = [0u8; 16];
        block[..12].copy_from_slice(nonce);
        block[15] = 1;
        // SAFETY: loads the 16-byte array just built.
        (unsafe { vreinterpretq_u32_u8(vld1q_u8(block.as_ptr())) }, 1)
    }

    #[inline(always)]
    unsafe fn x_ctrs<const N: usize>(c: &mut (uint32x4_t, u32)) -> [uint8x16_t; N] {
        // `c.0` is the next counter block and `c.1` its counter value. Lane 3
        // is bytes 12..16, where the counter is big-endian: its low byte is
        // the lane's top byte, so adding `i << 24` to the lane adds `i` to the
        // counter as long as the low byte does not carry. That holds for every
        // datagram (a counter that starts at 1 reaches 256 after 4 KB); when
        // it does not, each block's lane is set from the byte-swapped integer.
        // Either way the counter wraps modulo 2^32 as GCM's inc32 does (and
        // the length limit keeps it from wrapping at all).
        //
        // SAFETY: register-only.
        unsafe {
            let mut out = [vdupq_n_u8(0); N];
            if (c.1 & 0xff) as usize + N <= 0xff {
                for (i, block) in out.iter_mut().enumerate() {
                    let step = vsetq_lane_u32::<3>((i as u32) << 24, vdupq_n_u32(0));
                    *block = vreinterpretq_u8_u32(vaddq_u32(c.0, step));
                }
                c.0 = vaddq_u32(c.0, vsetq_lane_u32::<3>((N as u32) << 24, vdupq_n_u32(0)));
                c.1 = c.1.wrapping_add(N as u32);
            } else {
                for block in out.iter_mut() {
                    *block = vreinterpretq_u8_u32(c.0);
                    c.1 = c.1.wrapping_add(1);
                    c.0 = vsetq_lane_u32::<3>(c.1.swap_bytes(), c.0);
                }
            }
            out
        }
    }

    #[inline(always)]
    unsafe fn v_ctrs(c: &mut (uint32x4_t, u32)) -> [uint8x16_t; 8] {
        // SAFETY: as `x_ctrs`.
        unsafe { Self::x_ctrs::<8>(c) }
    }

    #[inline(always)]
    unsafe fn v_zero() -> uint8x16_t {
        // SAFETY: register-only.
        unsafe { vdupq_n_u8(0) }
    }

    #[inline(always)]
    unsafe fn v_load(p: *const u8) -> uint8x16_t {
        // SAFETY: the caller guarantees `VBYTES` = 16 readable bytes.
        unsafe { vld1q_u8(p) }
    }

    #[inline(always)]
    unsafe fn v_store(p: *mut u8, v: uint8x16_t) {
        // SAFETY: the caller guarantees `VBYTES` = 16 writable bytes.
        unsafe { vst1q_u8(p, v) }
    }

    #[inline(always)]
    unsafe fn v_aes_xor(
        k: &KeyData,
        blocks: &[uint8x16_t; 8],
        data: &[uint8x16_t; 8],
    ) -> [uint8x16_t; 8] {
        // SAFETY: as `x_aes_xor`.
        unsafe { Self::x_aes_xor::<8>(k, blocks, data) }
    }

    #[inline(always)]
    unsafe fn v_ghash_chunk(k: &KeyData, y: uint8x16_t, data: &[uint8x16_t; 8]) -> uint8x16_t {
        // SAFETY: register-only apart from the table loads in `x_mul_acc`
        // (entries 0..8).
        unsafe {
            let mut acc = [vdupq_n_u8(0); 3];
            for (i, block) in data.iter().enumerate() {
                let mut x = vrev64q_u8(*block);
                if i == 0 {
                    x = veorq_u8(x, y);
                }
                Self::x_mul_acc(&mut acc, x, k, i);
            }
            Self::x_reduce(&acc)
        }
    }
}

kernel!(neon_aes, Neon<false>, "neon,aes");
kernel!(neon_aes_eor3, Neon<true>, "neon,aes,sha3");
