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
//! in the last AES round. Whether that helps is not known. On macOS the two
//! kernels cannot tell: FEAT_SHA3 is part of the `aarch64-apple-darwin`
//! baseline, so the compiler forms `EOR3` in `neon-aes` too, nearly as many.
//! On `aarch64-unknown-linux-gnu`, where it is not, `neon-aes` has none, and
//! the comparison has not been made there. Until it is, `neon-aes` is the
//! automatic choice and `Kernel::from_name("neon-aes-eor3")` names the other.
//!
//! GHASH-domain register layout: lane 0 holds the *high* limb of `phi(a)` and
//! lane 1 the low limb. That is what `REV64` makes of a block as loaded, so
//! converting a block costs one instruction. `PMULL` / `PMULL2` multiply
//! lane 0 by lane 0 or lane 1 by lane 1; the table keeps each power a second
//! time with its limbs exchanged (`KeyData::hsw`) so that the two cross
//! products are like-lane multiplications too. Carry-less products are plain
//! 128-bit integers: lane 0 low, lane 1 high.

use super::gcm::{self, Backend, Between, KeyData, POLY, POWERS};
use super::{has, kernel};
use crate::kernel::Nonce;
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
/// some thirty register-file crossings per 128-byte chunk. A volatile load is
/// performed as written, 16 bytes into a vector register.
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
    assert!(POWERS == 8);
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

    /// The last AES round of the first `count` blocks and the XOR with `data`.
    ///
    /// # Safety
    ///
    /// As [`Backend`].
    #[inline(always)]
    unsafe fn last_round(k: &KeyData, s: &mut [uint8x16_t], data: &[uint8x16_t], count: usize) {
        // SAFETY: two loads of 16-byte round keys; the rest is register-only.
        // The last round is AESE with key 13, and key 14 is xored in at the end,
        // together with the data.
        unsafe {
            let k13 = vld1q_u8(k.rk[13].as_ptr());
            let k14 = vld1q_u8(k.rk[14].as_ptr());
            for (b, d) in s.iter_mut().zip(data).take(count) {
                *b = Self::xor3(vaeseq_u8(*b, k13), k14, *d);
            }
        }
    }
}

/// The first 13 AES rounds of the first `count` blocks, side by side, and
/// `between` them.
///
/// # Safety
///
/// NEON and FEAT_AES, and what `between` needs.
#[inline(always)]
unsafe fn rounds(k: &KeyData, s: &mut [uint8x16_t], count: usize, between: &mut impl Between) {
    // Written out: the compiler does not unroll a loop with pins in it.
    macro_rules! rounds {
        ($($r:literal)*) => {$(
            let rk = vld1q_u8(k.rk[$r].as_ptr());
            for b in s.iter_mut().take(count) {
                *b = vaesmcq_u8(vaeseq_u8(*b, rk));
            }
            between.after($r + 1);
        )*};
    }
    // SAFETY: each load reads one 16-byte round key from `k.rk`; the rest is
    // register-only. AESE xors the round key in *before* SubBytes and ShiftRows,
    // so these rounds are AESE + AESMC with keys 0 to 12.
    unsafe {
        rounds!(0 1 2 3 4 5 6 7 8 9 10 11 12);
    }
}

// SAFETY: every method uses only NEON, FEAT_AES and FEAT_PMULL instructions
// (and FEAT_SHA3's EOR3 when `EOR3` is true); the entry points below enable
// exactly those features and are only called after run-time detection.
// Memory accesses are the bytes each method documents.
unsafe impl<const EOR3: bool> Backend for Neon<EOR3> {
    type X = uint8x16_t;
    /// The next counter block (as four `u32` lanes; the counter is lane 3,
    /// big-endian on the wire), and its counter value as an integer.
    type Ctr = (uint32x4_t, u32);
    /// The eight blocks, as loaded or stored.
    type Held = [uint8x16_t; 8];
    const CHUNK: usize = 128;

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
    unsafe fn x_store_power(k: &mut KeyData, p: usize, x: uint8x16_t) {
        let i = POWERS - p;
        // SAFETY: writes the 16 bytes of one entry of each table (indices
        // checked by the slice accesses).
        unsafe {
            vst1q_u8(k.h[i].as_mut_ptr().cast(), x);
            vst1q_u8(k.hsw[i].as_mut_ptr().cast(), vextq_u8::<8>(x, x));
        }
    }

    #[inline(always)]
    unsafe fn x_power(k: &KeyData, p: usize) -> uint8x16_t {
        // SAFETY: reads the 16 bytes of one entry (index checked).
        unsafe { vld1q_u8(k.h[POWERS - p].as_ptr().cast()) }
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
    unsafe fn x_from_limbs(hi: u64, lo: u64) -> uint8x16_t {
        // SAFETY: register-only; the high limb is lane 0.
        unsafe { vreinterpretq_u8_u64(vcombine_u64(vcreate_u64(hi), vcreate_u64(lo))) }
    }

    #[inline(always)]
    unsafe fn x_limbs(x: uint8x16_t) -> (u64, u64) {
        // SAFETY: register-only; the high limb is lane 0.
        unsafe {
            let x = vreinterpretq_u64_u8(x);
            (vgetq_lane_u64::<0>(x), vgetq_lane_u64::<1>(x))
        }
    }

    #[inline(always)]
    unsafe fn x_mul_acc(acc: &mut [uint8x16_t; 3], x: uint8x16_t, k: &KeyData, p: usize) {
        let i = POWERS - p;
        // SAFETY: the two loads read one `[u64; 2]` table entry each (index
        // checked by the slice access). Every entry is 16-byte aligned:
        // `KeyData` is, and `h` and `hsw` start at multiples of 16 (checked at
        // compile time above). The rest is register-only.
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
            // The powers of the blocks to come are loaded behind this: all of
            // them at once are more than there are registers for.
            for x in acc {
                *x = Self::x_pin(*x);
            }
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
    unsafe fn x_pin(mut x: uint8x16_t) -> uint8x16_t {
        if cfg!(miri) {
            return x; // Miri has no `asm!`, not even an empty one.
        }
        // SAFETY: there is no instruction in it: `x` goes in and comes out in
        // the same register.
        unsafe {
            core::arch::asm!("/* {0:v} */", inout(vreg) x, options(nostack, preserves_flags));
        }
        x
    }

    #[inline(always)]
    unsafe fn x_aes_xor<const N: usize>(
        k: &KeyData,
        blocks: &[uint8x16_t; N],
        data: &[uint8x16_t; N],
        count: usize,
        between: &mut impl Between,
    ) -> [uint8x16_t; N] {
        // SAFETY: register-only apart from the round keys.
        unsafe {
            let mut s = *blocks;
            rounds(k, &mut s, count, between);
            Self::last_round(k, &mut s, data, count);
            s
        }
    }

    #[inline(always)]
    unsafe fn ctr_init(nonce: Nonce) -> (uint32x4_t, u32) {
        // Bytes 12..16 are the counter, 1, big-endian.
        let high = u64::from(nonce.1) | (1 << 56);
        // SAFETY: register-only.
        let block = unsafe { vcombine_u64(vcreate_u64(nonce.0), vcreate_u64(high)) };
        // SAFETY: register-only.
        (unsafe { vreinterpretq_u32_u64(block) }, 1)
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
    unsafe fn chunk_hold(p: *const u8) -> [uint8x16_t; 8] {
        // SAFETY: the caller guarantees 128 readable bytes; block `i` is at
        // `16 * i`.
        unsafe {
            let mut blocks = [vdupq_n_u8(0); 8];
            for (i, block) in blocks.iter_mut().enumerate() {
                *block = vld1q_u8(p.add(16 * i));
            }
            blocks
        }
    }

    #[inline(always)]
    unsafe fn chunk_crypt(
        k: &KeyData,
        c: &mut (uint32x4_t, u32),
        src: *const u8,
        dst: *mut u8,
    ) -> [uint8x16_t; 8] {
        // SAFETY: forwarded contract.
        unsafe { chunk_crypt::<EOR3>(k, c, None, src, dst, &mut ()) }
    }

    #[inline(always)]
    unsafe fn chunk_ghash(k: &KeyData, y: uint8x16_t, held: [uint8x16_t; 8]) -> uint8x16_t {
        let mut hash = ChunkHash::<EOR3>::new(k, y, held);
        // Written out, or the sums are in memory at `opt-level` 2.
        macro_rules! steps {
            ($($i:literal)*) => {$( hash.step($i); )*};
        }
        // SAFETY: the steps in their order.
        unsafe {
            steps!(0 1 2 3 4 5 6 7 8);
        }
        hash.y
    }

    #[inline(always)]
    unsafe fn chunk_crypt_ghash<const OPEN: bool>(
        k: &KeyData,
        c: &mut (uint32x4_t, u32),
        y: uint8x16_t,
        held: [uint8x16_t; 8],
        src: *const u8,
        dst: *mut u8,
    ) -> (uint8x16_t, [uint8x16_t; 8]) {
        let mut hash = ChunkHash::<EOR3>::new(k, y, held);
        // SAFETY: forwarded contract. `held` is in registers, so nothing the
        // cipher writes can change what is hashed.
        let input = if OPEN { Some(held) } else { None };
        // SAFETY: as above.
        let out = unsafe { chunk_crypt::<EOR3>(k, c, input, src, dst, &mut hash) };
        (hash.y, out)
    }
}

/// GHASH of a chunk in steps, to be taken between AES rounds.
struct ChunkHash<'a, const EOR3: bool> {
    k: &'a KeyData,
    held: [uint8x16_t; 8],
    acc: [uint8x16_t; 3],
    /// The state before the chunk, and after the last step the one after it.
    y: uint8x16_t,
}

impl<'a, const EOR3: bool> ChunkHash<'a, EOR3> {
    #[inline(always)]
    fn new(k: &'a KeyData, y: uint8x16_t, held: [uint8x16_t; 8]) -> Self {
        // SAFETY: register-only, NEON (always present on this target).
        let acc = unsafe { [vdupq_n_u8(0); 3] };
        Self { k, held, acc, y }
    }

    /// Step `i`: 0 to 7 are the products of the blocks, 8 is the reduction, and
    /// there is nothing to do after it.
    ///
    /// # Safety
    ///
    /// `Neon<EOR3>`'s CPU features.
    #[inline(always)]
    unsafe fn step(&mut self, i: usize) {
        // SAFETY: register-only apart from the table loads in `x_mul_acc`
        // (powers 8 down to 1).
        unsafe {
            if i < 8 {
                let x = vrev64q_u8(self.held[i]);
                let x = if i == 0 { veorq_u8(x, self.y) } else { x };
                Neon::<EOR3>::x_mul_acc(&mut self.acc, x, self.k, 8 - i);
            } else if i == 8 {
                self.y = Neon::<EOR3>::x_pin(Neon::<EOR3>::x_reduce(&self.acc));
            }
        }
    }
}

// SAFETY: the instructions are those of `Neon<EOR3>`.
unsafe impl<const EOR3: bool> Between for ChunkHash<'_, EOR3> {
    #[inline(always)]
    unsafe fn after(&mut self, r: usize) {
        // SAFETY: the caller's contract; the steps in their order.
        unsafe { self.step(r - 1) };
    }
}

/// Counter mode over 128 bytes, `between` as for [`Backend::x_aes_xor`].
/// Returns the output. `input` is what is at `src`, if that is in registers
/// already: the ciphertext of an open, which is hashed meanwhile.
///
/// The plaintext of a seal is loaded after the rounds and not before them. With
/// the hash of another chunk between the rounds there are not registers enough,
/// and a part of it would be left on the stack. For the ciphertext of an open
/// there are not enough either; that is no secret, but it takes fewer
/// instructions to load the first four blocks again than to put as many as do
/// not fit on the stack.
///
/// # Safety
///
/// `Neon<EOR3>`'s CPU features; `src` valid for reads and `dst` for writes of
/// 128 bytes, identical or disjoint.
#[inline(always)]
unsafe fn chunk_crypt<const EOR3: bool>(
    k: &KeyData,
    c: &mut (uint32x4_t, u32),
    input: Option<[uint8x16_t; 8]>,
    src: *const u8,
    dst: *mut u8,
    between: &mut impl Between,
) -> [uint8x16_t; 8] {
    // SAFETY: all of the input is loaded before any output is stored; block `i`
    // is at `16 * i`.
    unsafe {
        let mut out = Neon::<EOR3>::x_ctrs::<8>(c);
        rounds(k, &mut out, 8, between);
        let mut data = Neon::<EOR3>::chunk_hold(src);
        if let Some(input) = input {
            data[4..].copy_from_slice(&input[4..]);
        }
        Neon::<EOR3>::last_round(k, &mut out, &data, 8);
        for (i, block) in out.iter().enumerate() {
            vst1q_u8(dst.add(16 * i), *block);
        }
        out
    }
}

kernel! {
    neon_aes, "neon-aes", automatic if true, Neon<false>,
    enable ["neon", "aes"], detect ["pmull"]
}
kernel! {
    neon_aes_eor3, "neon-aes-eor3", automatic if false, Neon<true>,
    enable ["neon", "aes", "sha3"], detect ["pmull"]
}
