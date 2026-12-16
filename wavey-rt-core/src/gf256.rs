//! SIMD-accelerated arithmetic over `GF(2^8)` (primitive polynomial `0x11D`:
//! `x^8 + x^4 + x^3 + x^2 + 1`, generator `0x02`).
//!
//! Uses split-nibble 16-byte lookup tables (8 KiB total, resident in L1d)
//! driven by:
//! - ARM NEON `vqtbl1q_u8` (64 bytes/iteration, 4× unrolled) on `aarch64`;
//! - AVX2 `_mm256_shuffle_epi8` (64 bytes/iteration) or SSSE3
//!   `_mm_shuffle_epi8` (32 bytes/iteration) on `x86_64`;
//! - Branchless split-nibble scalar fallback elsewhere.

/// Primitive polynomial `x^8 + x^4 + x^3 + x^2 + 1`.
const POLY: u16 = 0x11D;

const fn build_exp_log() -> ([u8; 512], [u8; 256], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut inv = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0usize;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= POLY;
        }
        i += 1;
    }
    exp[510] = exp[0];
    exp[511] = exp[1];

    let mut a = 1usize;
    while a < 256 {
        inv[a] = exp[255 - log[a] as usize];
        a += 1;
    }
    (exp, log, inv)
}

const TABLES: ([u8; 512], [u8; 256], [u8; 256]) = build_exp_log();
const EXP: [u8; 512] = TABLES.0;
const LOG: [u8; 256] = TABLES.1;
const INV: [u8; 256] = TABLES.2;

/// Scalar multiply in `GF(2^8)`.
#[inline]
pub const fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        EXP[LOG[a as usize] as usize + LOG[b as usize] as usize]
    }
}

/// Multiplicative inverse in `GF(2^8)` (`inv(0) == 0`).
#[inline]
pub const fn inv(a: u8) -> u8 {
    INV[a as usize]
}

/// Division `a / b` in `GF(2^8)` (panics in debug if `b == 0`).
#[inline]
pub const fn div(a: u8, b: u8) -> u8 {
    debug_assert!(b != 0);
    mul(a, inv(b))
}

const fn build_nibble_tables() -> ([[u8; 16]; 256], [[u8; 16]; 256]) {
    let mut lo = [[0u8; 16]; 256];
    let mut hi = [[0u8; 16]; 256];
    let mut c = 0usize;
    while c < 256 {
        let mut n = 0usize;
        while n < 16 {
            lo[c][n] = mul(c as u8, n as u8);
            hi[c][n] = mul(c as u8, (n as u8) << 4);
            n += 1;
        }
        c += 1;
    }
    (lo, hi)
}

const NIBBLE_TABLES: ([[u8; 16]; 256], [[u8; 16]; 256]) = build_nibble_tables();
const MUL_LO: [[u8; 16]; 256] = NIBBLE_TABLES.0;
const MUL_HI: [[u8; 16]; 256] = NIBBLE_TABLES.1;

/// Computes `dst[i] ^= gf_mul(src[i], coeff)` for every `i < dst.len().min(src.len())`.
#[inline]
pub fn mul_add(dst: &mut [u8], src: &[u8], coeff: u8) {
    let len = dst.len().min(src.len());
    if len == 0 || coeff == 0 {
        return;
    }
    let dst = &mut dst[..len];
    let src = &src[..len];
    if coeff == 1 {
        xor_slice(dst, src);
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is mandatory on all aarch64 targets.
        unsafe { mul_add_neon(dst, src, coeff) };
        return;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 checked at runtime.
            unsafe { mul_add_avx2(dst, src, coeff) };
            return;
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            // SAFETY: SSSE3 checked at runtime.
            unsafe { mul_add_ssse3(dst, src, coeff) };
            return;
        }
    }
    #[allow(unreachable_code)]
    mul_add_scalar(dst, src, coeff);
}

/// Computes `dst[i] = gf_mul(dst[i], coeff)` in place.
#[inline]
pub fn mul_assign(dst: &mut [u8], coeff: u8) {
    if dst.is_empty() || coeff == 1 {
        return;
    }
    if coeff == 0 {
        dst.fill(0);
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is mandatory on all aarch64 targets.
        unsafe { mul_assign_neon(dst, coeff) };
        return;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 checked at runtime.
            unsafe { mul_assign_avx2(dst, coeff) };
            return;
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            // SAFETY: SSSE3 checked at runtime.
            unsafe { mul_assign_ssse3(dst, coeff) };
            return;
        }
    }
    #[allow(unreachable_code)]
    mul_assign_scalar(dst, coeff);
}

/// Fast XOR: `dst[i] ^= src[i]`.
#[inline]
pub fn xor_slice(dst: &mut [u8], src: &[u8]) {
    let len = dst.len().min(src.len());
    let mut i = 0;
    while i + 16 <= len {
        let a = u128::from_ne_bytes(dst[i..i + 16].try_into().unwrap());
        let b = u128::from_ne_bytes(src[i..i + 16].try_into().unwrap());
        dst[i..i + 16].copy_from_slice(&(a ^ b).to_ne_bytes());
        i += 16;
    }
    while i < len {
        dst[i] ^= src[i];
        i += 1;
    }
}

#[inline]
fn mul_add_scalar(dst: &mut [u8], src: &[u8], coeff: u8) {
    let lo = &MUL_LO[coeff as usize];
    let hi = &MUL_HI[coeff as usize];
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d ^= lo[(s & 0x0F) as usize] ^ hi[(s >> 4) as usize];
    }
}

#[inline]
fn mul_assign_scalar(dst: &mut [u8], coeff: u8) {
    let lo = &MUL_LO[coeff as usize];
    let hi = &MUL_HI[coeff as usize];
    for d in dst.iter_mut() {
        let s = *d;
        *d = lo[(s & 0x0F) as usize] ^ hi[(s >> 4) as usize];
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn mul_add_neon(dst: &mut [u8], src: &[u8], coeff: u8) {
    use std::arch::aarch64::*;
    let len = dst.len();
    let lo_tbl = vld1q_u8(MUL_LO[coeff as usize].as_ptr());
    let hi_tbl = vld1q_u8(MUL_HI[coeff as usize].as_ptr());
    let mask = vdupq_n_u8(0x0F);

    let mut dp = dst.as_mut_ptr();
    let mut sp = src.as_ptr();
    let mut i = 0usize;

    while i + 64 <= len {
        let s0 = vld1q_u8(sp);
        let s1 = vld1q_u8(sp.add(16));
        let s2 = vld1q_u8(sp.add(32));
        let s3 = vld1q_u8(sp.add(48));

        let d0 = vld1q_u8(dp);
        let d1 = vld1q_u8(dp.add(16));
        let d2 = vld1q_u8(dp.add(32));
        let d3 = vld1q_u8(dp.add(48));

        let p0 = veorq_u8(
            vqtbl1q_u8(lo_tbl, vandq_u8(s0, mask)),
            vqtbl1q_u8(hi_tbl, vshrq_n_u8(s0, 4)),
        );
        let p1 = veorq_u8(
            vqtbl1q_u8(lo_tbl, vandq_u8(s1, mask)),
            vqtbl1q_u8(hi_tbl, vshrq_n_u8(s1, 4)),
        );
        let p2 = veorq_u8(
            vqtbl1q_u8(lo_tbl, vandq_u8(s2, mask)),
            vqtbl1q_u8(hi_tbl, vshrq_n_u8(s2, 4)),
        );
        let p3 = veorq_u8(
            vqtbl1q_u8(lo_tbl, vandq_u8(s3, mask)),
            vqtbl1q_u8(hi_tbl, vshrq_n_u8(s3, 4)),
        );

        vst1q_u8(dp, veorq_u8(d0, p0));
        vst1q_u8(dp.add(16), veorq_u8(d1, p1));
        vst1q_u8(dp.add(32), veorq_u8(d2, p2));
        vst1q_u8(dp.add(48), veorq_u8(d3, p3));

        dp = dp.add(64);
        sp = sp.add(64);
        i += 64;
    }

    while i + 16 <= len {
        let s = vld1q_u8(sp);
        let d = vld1q_u8(dp);
        let p = veorq_u8(
            vqtbl1q_u8(lo_tbl, vandq_u8(s, mask)),
            vqtbl1q_u8(hi_tbl, vshrq_n_u8(s, 4)),
        );
        vst1q_u8(dp, veorq_u8(d, p));
        dp = dp.add(16);
        sp = sp.add(16);
        i += 16;
    }

    if i < len {
        mul_add_scalar(&mut dst[i..], &src[i..], coeff);
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn mul_assign_neon(dst: &mut [u8], coeff: u8) {
    use std::arch::aarch64::*;
    let len = dst.len();
    let lo_tbl = vld1q_u8(MUL_LO[coeff as usize].as_ptr());
    let hi_tbl = vld1q_u8(MUL_HI[coeff as usize].as_ptr());
    let mask = vdupq_n_u8(0x0F);

    let mut dp = dst.as_mut_ptr();
    let mut i = 0usize;

    while i + 64 <= len {
        let s0 = vld1q_u8(dp);
        let s1 = vld1q_u8(dp.add(16));
        let s2 = vld1q_u8(dp.add(32));
        let s3 = vld1q_u8(dp.add(48));

        vst1q_u8(
            dp,
            veorq_u8(
                vqtbl1q_u8(lo_tbl, vandq_u8(s0, mask)),
                vqtbl1q_u8(hi_tbl, vshrq_n_u8(s0, 4)),
            ),
        );
        vst1q_u8(
            dp.add(16),
            veorq_u8(
                vqtbl1q_u8(lo_tbl, vandq_u8(s1, mask)),
                vqtbl1q_u8(hi_tbl, vshrq_n_u8(s1, 4)),
            ),
        );
        vst1q_u8(
            dp.add(32),
            veorq_u8(
                vqtbl1q_u8(lo_tbl, vandq_u8(s2, mask)),
                vqtbl1q_u8(hi_tbl, vshrq_n_u8(s2, 4)),
            ),
        );
        vst1q_u8(
            dp.add(48),
            veorq_u8(
                vqtbl1q_u8(lo_tbl, vandq_u8(s3, mask)),
                vqtbl1q_u8(hi_tbl, vshrq_n_u8(s3, 4)),
            ),
        );

        dp = dp.add(64);
        i += 64;
    }

    while i + 16 <= len {
        let s = vld1q_u8(dp);
        let p = veorq_u8(
            vqtbl1q_u8(lo_tbl, vandq_u8(s, mask)),
            vqtbl1q_u8(hi_tbl, vshrq_n_u8(s, 4)),
        );
        vst1q_u8(dp, p);
        dp = dp.add(16);
        i += 16;
    }

    if i < len {
        mul_assign_scalar(&mut dst[i..], coeff);
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn mul_add_avx2(dst: &mut [u8], src: &[u8], coeff: u8) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let len = dst.len();
    let lo128 = _mm_loadu_si128(MUL_LO[coeff as usize].as_ptr() as *const __m128i);
    let hi128 = _mm_loadu_si128(MUL_HI[coeff as usize].as_ptr() as *const __m128i);
    let lo_tbl = _mm256_broadcastsi128_si256(lo128);
    let hi_tbl = _mm256_broadcastsi128_si256(hi128);
    let mask = _mm256_set1_epi8(0x0F);

    let mut dp = dst.as_mut_ptr();
    let mut sp = src.as_ptr();
    let mut i = 0usize;

    while i + 64 <= len {
        let s0 = _mm256_loadu_si256(sp as *const __m256i);
        let s1 = _mm256_loadu_si256(sp.add(32) as *const __m256i);
        let d0 = _mm256_loadu_si256(dp as *const __m256i);
        let d1 = _mm256_loadu_si256(dp.add(32) as *const __m256i);

        let p0 = _mm256_xor_si256(
            _mm256_shuffle_epi8(lo_tbl, _mm256_and_si256(s0, mask)),
            _mm256_shuffle_epi8(hi_tbl, _mm256_and_si256(_mm256_srli_epi16(s0, 4), mask)),
        );
        let p1 = _mm256_xor_si256(
            _mm256_shuffle_epi8(lo_tbl, _mm256_and_si256(s1, mask)),
            _mm256_shuffle_epi8(hi_tbl, _mm256_and_si256(_mm256_srli_epi16(s1, 4), mask)),
        );

        _mm256_storeu_si256(dp as *mut __m256i, _mm256_xor_si256(d0, p0));
        _mm256_storeu_si256(dp.add(32) as *mut __m256i, _mm256_xor_si256(d1, p1));

        dp = dp.add(64);
        sp = sp.add(64);
        i += 64;
    }

    while i + 32 <= len {
        let s = _mm256_loadu_si256(sp as *const __m256i);
        let d = _mm256_loadu_si256(dp as *const __m256i);
        let p = _mm256_xor_si256(
            _mm256_shuffle_epi8(lo_tbl, _mm256_and_si256(s, mask)),
            _mm256_shuffle_epi8(hi_tbl, _mm256_and_si256(_mm256_srli_epi16(s, 4), mask)),
        );
        _mm256_storeu_si256(dp as *mut __m256i, _mm256_xor_si256(d, p));
        dp = dp.add(32);
        sp = sp.add(32);
        i += 32;
    }

    if i < len {
        mul_add_scalar(&mut dst[i..], &src[i..], coeff);
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn mul_assign_avx2(dst: &mut [u8], coeff: u8) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let len = dst.len();
    let lo128 = _mm_loadu_si128(MUL_LO[coeff as usize].as_ptr() as *const __m128i);
    let hi128 = _mm_loadu_si128(MUL_HI[coeff as usize].as_ptr() as *const __m128i);
    let lo_tbl = _mm256_broadcastsi128_si256(lo128);
    let hi_tbl = _mm256_broadcastsi128_si256(hi128);
    let mask = _mm256_set1_epi8(0x0F);

    let mut dp = dst.as_mut_ptr();
    let mut i = 0usize;

    while i + 32 <= len {
        let s = _mm256_loadu_si256(dp as *const __m256i);
        let p = _mm256_xor_si256(
            _mm256_shuffle_epi8(lo_tbl, _mm256_and_si256(s, mask)),
            _mm256_shuffle_epi8(hi_tbl, _mm256_and_si256(_mm256_srli_epi16(s, 4), mask)),
        );
        _mm256_storeu_si256(dp as *mut __m256i, p);
        dp = dp.add(32);
        i += 32;
    }

    if i < len {
        mul_assign_scalar(&mut dst[i..], coeff);
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "ssse3")]
unsafe fn mul_add_ssse3(dst: &mut [u8], src: &[u8], coeff: u8) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let len = dst.len();
    let lo_tbl = _mm_loadu_si128(MUL_LO[coeff as usize].as_ptr() as *const __m128i);
    let hi_tbl = _mm_loadu_si128(MUL_HI[coeff as usize].as_ptr() as *const __m128i);
    let mask = _mm_set1_epi8(0x0F);

    let mut dp = dst.as_mut_ptr();
    let mut sp = src.as_ptr();
    let mut i = 0usize;

    while i + 16 <= len {
        let s = _mm_loadu_si128(sp as *const __m128i);
        let d = _mm_loadu_si128(dp as *const __m128i);
        let p = _mm_xor_si128(
            _mm_shuffle_epi8(lo_tbl, _mm_and_si128(s, mask)),
            _mm_shuffle_epi8(hi_tbl, _mm_and_si128(_mm_srli_epi16(s, 4), mask)),
        );
        _mm_storeu_si128(dp as *mut __m128i, _mm_xor_si128(d, p));
        dp = dp.add(16);
        sp = sp.add(16);
        i += 16;
    }

    if i < len {
        mul_add_scalar(&mut dst[i..], &src[i..], coeff);
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "ssse3")]
unsafe fn mul_assign_ssse3(dst: &mut [u8], coeff: u8) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let len = dst.len();
    let lo_tbl = _mm_loadu_si128(MUL_LO[coeff as usize].as_ptr() as *const __m128i);
    let hi_tbl = _mm_loadu_si128(MUL_HI[coeff as usize].as_ptr() as *const __m128i);
    let mask = _mm_set1_epi8(0x0F);

    let mut dp = dst.as_mut_ptr();
    let mut i = 0usize;

    while i + 16 <= len {
        let s = _mm_loadu_si128(dp as *const __m128i);
        let p = _mm_xor_si128(
            _mm_shuffle_epi8(lo_tbl, _mm_and_si128(s, mask)),
            _mm_shuffle_epi8(hi_tbl, _mm_and_si128(_mm_srli_epi16(s, 4), mask)),
        );
        _mm_storeu_si128(dp as *mut __m128i, p);
        dp = dp.add(16);
        i += 16;
    }

    if i < len {
        mul_assign_scalar(&mut dst[i..], coeff);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_axioms() {
        for a in 1u8..=255 {
            assert_eq!(mul(a, inv(a)), 1, "inv failed for {a}");
            assert_eq!(mul(a, 1), a);
            assert_eq!(mul(a, 0), 0);
            assert_eq!(div(a, a), 1);
        }
        for a in [1u8, 2, 7, 19, 127, 200, 255] {
            for b in [1u8, 3, 13, 88, 173, 254] {
                assert_eq!(mul(a, b), mul(b, a));
                assert_eq!(div(mul(a, b), b), a);
            }
        }
    }

    #[test]
    fn simd_matches_scalar_all_coeffs_and_lengths() {
        for len in [0usize, 1, 7, 15, 16, 17, 31, 32, 63, 64, 65, 1316, 1331] {
            let src: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(73) ^ 0xA5) as u8)
                .collect();
            let base: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(37) ^ 0x5A) as u8)
                .collect();
            for c in [0u8, 1, 2, 3, 17, 128, 255] {
                let mut a = base.clone();
                let mut b = base.clone();
                mul_add(&mut a, &src, c);
                mul_add_scalar(&mut b, &src, c);
                assert_eq!(a, b, "mul_add mismatch len={len} c={c}");

                let mut x = src.clone();
                let mut y = src.clone();
                mul_assign(&mut x, c);
                mul_assign_scalar(&mut y, c);
                assert_eq!(x, y, "mul_assign mismatch len={len} c={c}");
            }
        }
    }
}
