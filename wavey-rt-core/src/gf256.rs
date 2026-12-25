//! SIMD-accelerated arithmetic over `GF(2^8)` (primitive polynomial `0x11D`:
//! `x^8 + x^4 + x^3 + x^2 + 1`, generator `0x02`).
//!
//! The kernels are the `gf256-simd` crate. This module adds the
//! `WAVEY_RT_GF256` environment variable and the four-source functions.

pub use gf256_simd::{
    detect, div, inv, level_resolved, mul, mul_add, mul_add_16, mul_add_16_sum, mul_assign,
    mul_copy, mul_sum_add, mul_sum_copy, self_test, set_level, supported_levels, xor_slice, Level,
};

/// The level every kernel in this module currently dispatches to.
///
/// The first call in a process, unless [`set_level`] or a kernel came before
/// it, applies the `WAVEY_RT_GF256` environment variable if that names a
/// [`Level`] that works on this CPU, and otherwise [`detect`]. Each call
/// afterwards is one relaxed atomic load.
///
/// That first call reads the environment and runs [`self_test`], some
/// microseconds. [`FecDecoder::new`](crate::fec::FecDecoder::new) makes it, so
/// every session has paid it before its first packet. Code that uses this
/// module or [`encode_repair`](crate::fec::encode_repair) without a decoder
/// has to call `level()` at start-up for the variable to have an effect: the
/// kernels themselves do not read it.
#[inline]
pub fn level() -> Level {
    if !level_resolved() {
        apply_override();
    }
    gf256_simd::level()
}

#[cold]
#[inline(never)]
fn apply_override() {
    let name = std::env::var("WAVEY_RT_GF256").ok();
    if let Some(l) = name.and_then(|n| Level::from_name(n.trim())) {
        // Refused, and so ignored, if this CPU cannot run it correctly.
        set_level(l);
    }
}

/// Computes `dst[i] ^= sum_{k=0..4} gf_mul(src[k][i], coeff[k])` in a single
/// pass over `dst`, up to the shortest of the five slices.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn mul_add_4(
    dst: &mut [u8],
    s0: &[u8],
    c0: u8,
    s1: &[u8],
    c1: u8,
    s2: &[u8],
    c2: u8,
    s3: &[u8],
    c3: u8,
) {
    let s = [s0, s1, s2, s3];
    let len = s.iter().fold(dst.len(), |l, s| l.min(s.len()));
    mul_sum_add(&mut dst[..len], &s, &[c0, c1, c2, c3]);
}

/// Computes `dst[i] = sum_{k=0..4} gf_mul(src[k][i], coeff[k])` in a single
/// write-only pass over `dst`, up to the shortest of the five slices.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn mul_copy_4(
    dst: &mut [u8],
    s0: &[u8],
    c0: u8,
    s1: &[u8],
    c1: u8,
    s2: &[u8],
    c2: u8,
    s3: &[u8],
    c3: u8,
) {
    let s = [s0, s1, s2, s3];
    let len = s.iter().fold(dst.len(), |l, s| l.min(s.len()));
    mul_sum_copy(&mut dst[..len], &s, &[c0, c1, c2, c3]);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both functions against sums made with [`mul`], at every length around a
    /// vector, with four different coefficients, and with each of the five
    /// slices in turn being the shortest.
    #[test]
    fn four_sources_match_reference() {
        const C: [u8; 4] = [7, 131, 1, 254];
        const PAST: usize = 5;
        let bytes = |k: usize| -> Vec<u8> {
            (0..200)
                .map(|i| (i * [37, 19, 41, 97, 53][k] + 11 * k + (i >> 3)) as u8)
                .collect()
        };
        let src: [Vec<u8>; 4] = core::array::from_fn(bytes);
        let old = bytes(4);
        for len in (0..=130).chain([188]) {
            for shortest in 0..5 {
                let s: [&[u8]; 4] =
                    core::array::from_fn(|k| &src[k][..len + if k == shortest { 0 } else { PAST }]);
                let end = len + if shortest == 4 { 0 } else { PAST };
                let want = |add: bool| -> Vec<u8> {
                    let mut d = old[..end].to_vec();
                    for i in 0..len {
                        let sum = (0..4).fold(0, |x, k| x ^ mul(src[k][i], C[k]));
                        d[i] = sum ^ if add { old[i] } else { 0 };
                    }
                    d
                };
                let what = format!("len {len}, shortest {shortest}");

                let mut d = old[..end].to_vec();
                mul_add_4(&mut d, s[0], C[0], s[1], C[1], s[2], C[2], s[3], C[3]);
                assert_eq!(d, want(true), "mul_add_4, {what}");

                let mut d = old[..end].to_vec();
                mul_copy_4(&mut d, s[0], C[0], s[1], C[1], s[2], C[2], s[3], C[3]);
                assert_eq!(d, want(false), "mul_copy_4, {what}");
            }
        }
    }
}
