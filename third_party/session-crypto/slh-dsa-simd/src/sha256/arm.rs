//! The engine for AArch64 with the SHA-2 instructions.

use super::native::{self, Instructions};
use super::{Chains, Engine, Lanes};
use core::arch::aarch64::*;

/// Proof that the processor has the SHA-256 instructions: only [`ArmSha2::detect`]
/// makes one.
#[derive(Clone, Copy, Debug)]
pub struct ArmSha2(());

impl ArmSha2 {
    pub fn detect() -> Option<Self> {
        // The order of the bytes in a register matters where a value is moved by 16
        // bits.
        (cfg!(target_endian = "little")
            && std::arch::is_aarch64_feature_detected!("neon")
            && std::arch::is_aarch64_feature_detected!("sha2"))
        .then_some(Self(()))
    }
}

impl Engine<2> for ArmSha2 {
    fn compress(self, state: &mut Lanes<2, 8>, block: &Lanes<2, 16>) {
        #[target_feature(enable = "neon,sha2")]
        fn inner(e: ArmSha2, state: &mut Lanes<2, 8>, block: &Lanes<2, 16>) {
            native::compress(e, state, block);
        }
        // SAFETY: `self` is proof that the processor has them.
        unsafe { inner(self, state, block) }
    }

    fn chain(self, seed: &[u32; 8], chains: &mut Chains<2>, steps: u32) {
        #[target_feature(enable = "neon,sha2")]
        fn inner(e: ArmSha2, seed: &[u32; 8], chains: &mut Chains<2>, steps: u32) {
            native::chain(e, seed, chains, steps);
        }
        // SAFETY: `self` is proof that the processor has them.
        unsafe { inner(self, seed, chains, steps) }
    }

    fn compress_one(self, state: &mut [u32; 8], block: &[u32; 16]) {
        #[target_feature(enable = "neon,sha2")]
        fn inner(e: ArmSha2, state: &mut [u32; 8], block: &[u32; 16]) {
            native::compress_one(e, state, block);
        }
        // SAFETY: `self` is proof that the processor has them.
        unsafe { inner(self, state, block) }
    }
}

impl Instructions for ArmSha2 {
    type Four = uint32x4_t;
    /// `a b c d` and `e f g h`.
    type State = [uint32x4_t; 2];

    #[inline(always)]
    fn load(self, from: &[u32; 4]) -> uint32x4_t {
        // SAFETY: `self` is proof of NEON, and there are four words to read.
        unsafe { vld1q_u32(from.as_ptr()) }
    }
    #[inline(always)]
    fn store(self, from: uint32x4_t, to: &mut [u32; 4]) {
        // SAFETY: `self` is proof of NEON, and there is room for four words.
        unsafe { vst1q_u32(to.as_mut_ptr(), from) }
    }
    #[inline(always)]
    fn plus(self, a: uint32x4_t, b: uint32x4_t) -> uint32x4_t {
        // SAFETY: `self` is proof of NEON.
        unsafe { vaddq_u32(a, b) }
    }
    #[inline(always)]
    fn or(self, a: uint32x4_t, b: uint32x4_t) -> uint32x4_t {
        // SAFETY: `self` is proof of NEON.
        unsafe { vorrq_u32(a, b) }
    }
    #[inline(always)]
    fn pick(self, a: uint32x4_t, which: &[u8; 16]) -> uint32x4_t {
        // SAFETY: `self` is proof of NEON, and there are 16 bytes to read.
        unsafe {
            vreinterpretq_u32_u8(vqtbl1q_u8(
                vreinterpretq_u8_u32(a),
                vld1q_u8(which.as_ptr()),
            ))
        }
    }
    #[inline(always)]
    fn apart(self, a: uint32x4_t, b: uint32x4_t) -> [uint32x4_t; 2] {
        // SAFETY: `self` is proof of NEON.
        unsafe { [vuzp1q_u32(a, b), vuzp2q_u32(a, b)] }
    }
    #[inline(always)]
    fn together(self, a: uint32x4_t, b: uint32x4_t) -> [uint32x4_t; 2] {
        // SAFETY: `self` is proof of NEON.
        unsafe { [vzip1q_u32(a, b), vzip2q_u32(a, b)] }
    }

    #[inline(always)]
    fn state(self, abcd: uint32x4_t, efgh: uint32x4_t) -> [uint32x4_t; 2] {
        [abcd, efgh]
    }
    #[inline(always)]
    fn abcd(self, state: [uint32x4_t; 2]) -> uint32x4_t {
        state[0]
    }
    #[inline(always)]
    fn efgh(self, state: [uint32x4_t; 2]) -> uint32x4_t {
        state[1]
    }
    #[inline(always)]
    fn add_states(self, a: [uint32x4_t; 2], b: [uint32x4_t; 2]) -> [uint32x4_t; 2] {
        [self.plus(a[0], b[0]), self.plus(a[1], b[1])]
    }
    #[inline(always)]
    fn rounds(self, [abcd, efgh]: [uint32x4_t; 2], wk: uint32x4_t) -> [uint32x4_t; 2] {
        // SAFETY: `self` is proof of the SHA-256 instructions.
        unsafe {
            [
                vsha256hq_u32(abcd, efgh, wk),
                vsha256h2q_u32(efgh, abcd, wk),
            ]
        }
    }
    #[inline(always)]
    fn schedule(self, [w0, w4, w8, w12]: [uint32x4_t; 4]) -> uint32x4_t {
        // SAFETY: `self` is proof of the SHA-256 instructions.
        unsafe { vsha256su1q_u32(vsha256su0q_u32(w0, w4), w8, w12) }
    }
}
