//! Two states, one in each lane of a 128-bit register, with the SHA-3
//! instructions of Armv8.2 (FEAT_SHA3), which are made for Keccak: `eor3` is the
//! parity of three lanes, `rax1` all of theta's `c ^ d.rotate_left(1)`, `xar` a
//! lane of theta and rho in one, and `bcax` a lane of chi.

use super::clear::after_neon as clear_registers;
use super::{cast, lanes, set_lanes, AnyBits, PI, RHO, ROUND_CONSTANTS};
use core::arch::aarch64::*;

type V = uint64x2_t;

// SAFETY: a vector of integers.
unsafe impl AnyBits for V {}

#[target_feature(enable = "neon,sha3")]
#[inline]
fn xor(a: V, b: V) -> V {
    veorq_u64(a, b)
}

#[target_feature(enable = "neon,sha3")]
#[inline]
fn xor5(a: V, b: V, c: V, d: V, e: V) -> V {
    veor3q_u64(veor3q_u64(a, b, c), d, e)
}

/// Not measured on Arm: as it was, with `rax1` for theta.
const REORDERED: bool = false;

#[target_feature(enable = "neon,sha3")]
#[inline]
fn theta(c: V, d: V) -> V {
    vrax1q_u64(c, d)
}

/// Only for the form of the round that is not used here.
#[target_feature(enable = "neon,sha3")]
#[inline]
fn rol1(d: V) -> V {
    vrax1q_u64(vdupq_n_u64(0), d)
}

/// `xar` rotates to the right, by `L`.
#[target_feature(enable = "neon,sha3")]
#[inline]
fn xor_rol<const R: i32, const L: i32>(a: V, d: V) -> V {
    vxarq_u64::<L>(a, d)
}

/// `bcax(a, b, c)` is `a ^ (b & !c)`.
#[target_feature(enable = "neon,sha3")]
#[inline]
fn chi(a: V, b: V, c: V) -> V {
    vbcaxq_u64(a, c, b)
}

#[target_feature(enable = "neon,sha3")]
#[inline]
fn splat(rc: u64) -> V {
    vdupq_n_u64(rc)
}

/// Permutes states `j..j + USED`, of at most 2.
#[target_feature(enable = "neon,sha3")]
#[inline(never)]
pub(super) fn x2<const USED: usize>(flat: &mut [u64], stride: usize, j: usize) {
    kernel!(2, USED, splat, flat, stride, j);
}
