//! Fast slice arithmetic over `GF(2^8)`, the byte field of most erasure codes.
//!
//! The field is `GF(2)[x] / (x^8 + x^4 + x^3 + x^2 + 1)`, polynomial `0x11D`,
//! generator `0x02`: the one used by RaptorQ (RFC 6330), RAID-6, ISA-L and most
//! Reed-Solomon libraries. It is not the AES field (`0x11B`).
//!
//! The central operation is a sum of scaled sources, the inner loop of
//! Reed-Solomon, RLNC and fountain codes:
//!
//! ```
//! use gf256_simd::{mul, mul_sum_copy};
//!
//! let a = [1u8, 2, 3, 4];
//! let b = [5u8, 6, 7]; // shorter sources count as zero-padded
//! let mut out = [0u8; 4];
//! mul_sum_copy(&mut out, &[&a, &b], &[7, 9]);
//!
//! assert_eq!(out[0], mul(1, 7) ^ mul(5, 9));
//! assert_eq!(out[3], mul(4, 7));
//! ```
//!
//! # Which function
//!
//! | operation | function |
//! |---|---|
//! | `dst  = c[0]*s[0] + c[1]*s[1] + ...` | [`mul_sum_copy`] |
//! | `dst += c[0]*s[0] + c[1]*s[1] + ...` | [`mul_sum_add`] |
//! | `dst += c * src` | [`mul_add`] |
//! | `dst  = c * src` | [`mul_copy`] |
//! | `dst  = c * dst` | [`mul_assign`] |
//! | `dst += src` | [`xor_slice`] |
//! | the same sums over 16-byte headers | [`mul_add_16_sum`], [`mul_add_16`] |
//! | single elements | [`mul`], [`div`], [`inv`] |
//!
//! Prefer the `mul_sum` functions to a loop over [`mul_add`]: they apply four
//! (table kernels), eight (GFNI) or up to 32 (carry-less NEON) sources per pass
//! over `dst`, so `dst` is loaded and stored far less often.
//!
//! # Instruction sets
//!
//! One generic kernel is instantiated for each [`Level`]: portable tables,
//! SSSE3, AVX2, GFNI with 256- or 512-bit vectors, and NEON. The level is
//! detected on first use and cached ([`level()`]), can be changed with
//! [`set_level`], and is only ever one that reproduced a fixed set of reference
//! results on this very CPU ([`self_test`]). All levels give identical bytes.
//!
//! No kernel allocates, locks or panics.
//!
//! # Not constant time
//!
//! The table lookups in [`mul`], [`inv`] and the portable level depend on the
//! data, and coefficients 0 and 1 take shortcuts. Do not use this crate on
//! secrets, for example for Shamir secret sharing.

#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod aarch64;
mod dispatch;
mod field;
// Targets with only the portable level use little of it.
#[cfg_attr(
    not(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(
            any(target_arch = "x86", target_arch = "x86_64"),
            target_feature = "sse2"
        )
    )),
    allow(dead_code, unused_imports)
)]
mod kernel;
mod level;
mod scalar;
mod selftest;
#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    target_feature = "sse2"
))]
mod x86;

#[cfg(test)]
mod tests;

/// Compiles and runs the example in the README with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExample;

use dispatch::*;
use kernel::xor_short;

pub use field::{div, inv, mul};
pub use level::{detect, level, level_resolved, set_level, supported_levels, Level};
pub use selftest::self_test;

/// `dst[i] ^= coeff * src[i]` for every `i` below the shorter length.
///
/// Bytes of `dst` past `src.len()` stay as they are, as if `src` were
/// zero-padded.
#[inline]
pub fn mul_add(dst: &mut [u8], src: &[u8], coeff: u8) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_add_lv(level(), dst, src, coeff) }
}

/// `dst[i] = coeff * dst[i]`, in place.
#[inline]
pub fn mul_assign(dst: &mut [u8], coeff: u8) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_assign_lv(level(), dst, coeff) }
}

/// `dst[i] = coeff * src[i]` for every `i` below the shorter length.
///
/// Unlike [`mul_sum_copy`], bytes of `dst` past `src.len()` are not written:
///
/// ```
/// let mut dst = [9u8; 4];
/// gf256_simd::mul_copy(&mut dst, &[1, 2], 1);
/// assert_eq!(dst, [1, 2, 9, 9]);
///
/// gf256_simd::mul_sum_copy(&mut dst, &[&[1, 2]], &[1]);
/// assert_eq!(dst, [1, 2, 0, 0]);
/// ```
#[inline]
pub fn mul_copy(dst: &mut [u8], src: &[u8], coeff: u8) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_copy_lv(level(), dst, src, coeff) }
}

/// Accumulates a whole sum: `dst[i] ^= coeffs[0] * srcs[0][i] ^ coeffs[1] *
/// srcs[1][i] ^ ...`.
///
/// A source shorter than `dst` counts as zero-padded, a longer one is cut to
/// `dst.len()`. `srcs` and `coeffs` are paired up to the shorter of the two;
/// extra entries of either are ignored.
///
/// ```
/// use gf256_simd::{mul, mul_sum_add};
///
/// let mut dst = [0xFFu8; 3];
/// mul_sum_add(&mut dst, &[&[1, 2, 3], &[4]], &[2, 3]);
/// assert_eq!(dst, [0xFF ^ mul(1, 2) ^ mul(4, 3), 0xFF ^ mul(2, 2), 0xFF ^ mul(3, 2)]);
/// ```
#[inline]
pub fn mul_sum_add(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_sum_add_lv(level(), dst, srcs, coeffs) }
}

/// Computes a whole sum: `dst[i] = coeffs[0] * srcs[0][i] ^ coeffs[1] *
/// srcs[1][i] ^ ...`.
///
/// Lengths are handled as in [`mul_sum_add`]. Writes all of `dst` and never
/// reads it; with no sources `dst` becomes zero.
#[inline]
pub fn mul_sum_copy(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_sum_copy_lv(level(), dst, srcs, coeffs) }
}

/// [`mul_add`] for one 16-byte block.
#[inline]
pub fn mul_add_16(dst: &mut [u8; 16], src: &[u8; 16], coeff: u8) {
    if coeff == 0 {
        return;
    }
    if coeff == 1 {
        let a = u128::from_ne_bytes(*dst);
        let b = u128::from_ne_bytes(*src);
        *dst = (a ^ b).to_ne_bytes();
        return;
    }
    mul_add_16_sum(dst, core::iter::once((coeff, *src)));
}

/// `acc ^= coeff * block`, summed over every `(coeff, block)` that `terms`
/// yields.
///
/// For codes that carry a small header or coefficient vector beside each
/// payload: the accumulator stays in a vector register for the whole sum, and
/// the blocks can be built on the fly.
///
/// ```
/// use gf256_simd::{mul, mul_add_16_sum};
///
/// let mut acc = [0u8; 16];
/// mul_add_16_sum(&mut acc, (1..=3).map(|k| (k, [k * 10; 16])));
/// assert_eq!(acc, [mul(1, 10) ^ mul(2, 20) ^ mul(3, 30); 16]);
/// ```
#[inline]
pub fn mul_add_16_sum<I: IntoIterator<Item = (u8, [u8; 16])>>(acc: &mut [u8; 16], terms: I) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_add_16_sum_lv(level(), acc, terms.into_iter()) }
}

/// `dst[i] ^= src[i]` for every `i` below the shorter length: addition (and
/// subtraction) in the field.
///
/// Fewer than 128 bytes are handled in place, without the active level.
#[inline]
pub fn xor_slice(dst: &mut [u8], src: &[u8]) {
    let len = dst.len().min(src.len());
    if len < XOR_LEVEL_MIN {
        // SAFETY: both slices have `len` bytes and cannot overlap.
        unsafe { xor_short(dst.as_mut_ptr(), src.as_ptr(), len) }
    } else {
        xor_by_level(dst, src)
    }
}

/// Out of line, so that short XORs do not save registers for its sake.
#[inline(never)]
fn xor_by_level(dst: &mut [u8], src: &[u8]) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { xor_lv(level(), dst, src) }
}
