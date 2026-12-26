//! One state, in general registers.

use super::{lanes, set_lanes, PI, RHO, ROUND_CONSTANTS};

#[inline(always)]
fn xor5(a: u64, b: u64, c: u64, d: u64, e: u64) -> u64 {
    (a ^ b) ^ (c ^ d) ^ e
}

#[inline(always)]
fn theta(c: u64, d: u64) -> u64 {
    c ^ d.rotate_left(1)
}

#[inline(always)]
fn xor_rol<const R: i32, const L: i32>(a: u64, d: u64) -> u64 {
    (a ^ d).rotate_left(R as u32)
}

#[inline(always)]
fn chi(a: u64, b: u64, c: u64) -> u64 {
    a ^ (!b & c)
}

#[inline(always)]
fn xor(a: u64, b: u64) -> u64 {
    a ^ b
}

/// The kernel; `PLACED` for a stride and a place that are only known when it runs,
/// as for [`kernel!`].
#[inline(always)]
fn body<const PLACED: bool>(flat: &mut [u64], stride: usize, j: usize) {
    type V = u64;
    let mut a: [V; 25] = each_lane!(|i| lanes::<1, 1>(flat, stride, i, j)[0]);
    rounds_with_parity!(a, |rc| rc);
    let (flat, stride, j) = if PLACED {
        super::forget_place((flat, stride, j))
    } else {
        (flat, stride, j)
    };
    let _: [(); 25] = each_lane!(|i: usize| {
        // SAFETY: `lanes` took the same lanes before the rounds, from the same `flat`,
        // `stride` and `j`: `forget_place` returns what it is given.
        unsafe { set_lanes::<1, 1>(flat, stride, i, j, [a[i]]) }
    });
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    super::clear::after_scalar();
}

/// Permutes state `j`; `USED` is 1.
#[inline(never)]
pub(super) fn x1<const USED: usize>(flat: &mut [u64], stride: usize, j: usize) {
    body::<true>(flat, stride, j);
}

/// Permutes a state that is stored by itself.
#[inline(never)]
pub(super) fn x1_one(state: &mut [u64; 25]) {
    body::<false>(state, 1, 0);
}

/// The same, where `andn` saves the complement in chi and `rorx` the copy before
/// a rotation.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "bmi1,bmi2")]
#[inline(never)]
pub(super) fn x1_bmi<const USED: usize>(flat: &mut [u64], stride: usize, j: usize) {
    body::<true>(flat, stride, j);
}

/// The same for a state that is stored by itself.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "bmi1,bmi2")]
#[inline(never)]
pub(super) fn x1_bmi_one(state: &mut [u64; 25]) {
    body::<false>(state, 1, 0);
}
