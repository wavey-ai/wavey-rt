//! aarch64: NEON table lookups and the carry-less many-source kernel.

use crate::field::nib;
use crate::kernel::*;

pub(crate) mod arm {
    use super::*;
    use core::arch::aarch64::*;

    /// Split-nibble `tbl` lookups on 16-byte vectors.
    pub(crate) struct Neon;
    impl Backend for Neon {
        type V = uint8x16_t;
        type K = (uint8x16_t, uint8x16_t);
        const WIDTH: usize = 16;
        const BATCH: usize = 4;
        // The 4 bytes left by 1316- and 564-byte MPEG-TS payloads stay on the
        // byte loop: with the vector they measured 0.985-0.994x at 1316 B and
        // 0.96-0.98x at 564 B on Apple M4.
        const TAIL_VEC_MIN: usize = 8;

        #[inline(always)]
        unsafe fn konst(c: u8) -> Self::K {
            let t = nib(c).as_ptr();
            (vld1q_u8(t), vld1q_u8(t.add(16)))
        }
        #[inline(always)]
        unsafe fn load(p: *const u8) -> Self::V {
            vld1q_u8(p)
        }
        #[inline(always)]
        unsafe fn store(p: *mut u8, v: Self::V) {
            vst1q_u8(p, v)
        }
        #[inline(always)]
        unsafe fn zero() -> Self::V {
            vdupq_n_u8(0)
        }
        #[inline(always)]
        unsafe fn xor(a: Self::V, b: Self::V) -> Self::V {
            veorq_u8(a, b)
        }
        #[inline(always)]
        unsafe fn mul(k: Self::K, v: Self::V) -> Self::V {
            veorq_u8(
                vqtbl1q_u8(k.0, vandq_u8(v, vdupq_n_u8(0x0F))),
                vqtbl1q_u8(k.1, vshrq_n_u8(v, 4)),
            )
        }
        type Pre = Self::V;
        #[inline(always)]
        unsafe fn pre<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: &[*const u8; N],
            k: &[Self::K; N],
            len: usize,
        ) -> Self::Pre {
            pre128::<Self, N, COPY>(dst, s, k, len)
        }
        #[inline(always)]
        unsafe fn tail<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: &[*const u8; N],
            k: &[Self::K; N],
            c: &[u8; N],
            i: usize,
            len: usize,
            pre: Self::Pre,
        ) {
            tail128::<Self, N, COPY>(dst, s, k, c, i, len, pre)
        }
    }

    /// Many-source kernel by carry-less multiply with deferred reduction:
    /// `dst[..len] (= | ^=) sum_j c[j] * s[j][..len]`.
    ///
    /// Each source costs two `pmull` and two `eor` per 16 bytes (against six
    /// operations for the table lookup), accumulating unreduced 15-bit
    /// products in 16-bit lanes; the sum is reduced once per output vector as
    /// `lo ^ 0x1D * hi` (`x^8 = 0x1D` modulo the field polynomial). The 8-bit
    /// polynomial multiply is baseline NEON (no `aes` / `pmull` feature).
    ///
    /// # Safety
    /// `1 <= s.len() == c.len() <= WIDE_CAP`, `len >= 16`; `dst` valid for
    /// `len` bytes of writes (and reads unless `COPY`), every source valid
    /// for `len` bytes of reads and not overlapping `dst`.
    #[inline(always)]
    pub(crate) unsafe fn clmul_sum<const COPY: bool>(
        dst: *mut u8,
        s: &[*const u8],
        c: &[u8],
        len: usize,
    ) {
        debug_assert!(len >= 16 && s.len() == c.len() && s.len() <= WIDE_CAP);
        let n = s.len().min(c.len()).min(WIDE_CAP);
        // Sources are taken four at a time (an inner loop over single
        // sources measured 1.2x slower), then the last `n % 4` singly.
        let n4 = n - n % 4;
        let mut cv = [vdupq_n_p8(0); WIDE_CAP];
        for (v, &c) in cv[..n].iter_mut().zip(c) {
            *v = vdupq_n_p8(c);
        }
        let red = Neon::konst(0x1D);
        // Sum of products of 16 bytes at `off`, reduced.
        macro_rules! one {
            ($off:expr) => {{
                let mut a = vdupq_n_u16(0);
                let mut b = vdupq_n_u16(0);
                for k in 0..n {
                    let v = vreinterpretq_p8_u8(vld1q_u8((*s.get_unchecked(k)).add($off)));
                    let cc = *cv.get_unchecked(k);
                    a = veorq_u16(
                        a,
                        vreinterpretq_u16_p16(vmull_p8(vget_low_p8(v), vget_low_p8(cc))),
                    );
                    b = veorq_u16(b, vreinterpretq_u16_p16(vmull_high_p8(v, cc)));
                }
                reduce(a, b, red)
            }};
        }
        /// # Safety
        /// None beyond the types: NEON is baseline here.
        #[inline(always)]
        unsafe fn reduce(
            a: uint16x8_t,
            b: uint16x8_t,
            red: (uint8x16_t, uint8x16_t),
        ) -> uint8x16_t {
            let (a8, b8) = (vreinterpretq_u8_u16(a), vreinterpretq_u8_u16(b));
            veorq_u8(vuzp1q_u8(a8, b8), Neon::mul(red, vuzp2q_u8(a8, b8)))
        }
        // The last 16 bytes are computed first (while `dst` still holds
        // its old value there) and stored last, over whatever the whole
        // vector steps wrote.
        let toff = len - 16;
        let ragged = len % 16 != 0;
        let mut tail = vdupq_n_u8(0);
        if ragged {
            tail = one!(toff);
            if !COPY {
                tail = veorq_u8(tail, vld1q_u8(dst.add(toff)));
            }
        }
        let mut i = 0usize;
        let end2 = len - len % 32;
        while i < end2 {
            let mut a0 = vdupq_n_u16(0);
            let mut b0 = vdupq_n_u16(0);
            let mut a1 = vdupq_n_u16(0);
            let mut b1 = vdupq_n_u16(0);
            macro_rules! acc {
                ($k:expr) => {{
                    let p = (*s.get_unchecked($k)).add(i);
                    let v0 = vreinterpretq_p8_u8(vld1q_u8(p));
                    let v1 = vreinterpretq_p8_u8(vld1q_u8(p.add(16)));
                    let cc = *cv.get_unchecked($k);
                    let cl = vget_low_p8(cc);
                    a0 = veorq_u16(a0, vreinterpretq_u16_p16(vmull_p8(vget_low_p8(v0), cl)));
                    b0 = veorq_u16(b0, vreinterpretq_u16_p16(vmull_high_p8(v0, cc)));
                    a1 = veorq_u16(a1, vreinterpretq_u16_p16(vmull_p8(vget_low_p8(v1), cl)));
                    b1 = veorq_u16(b1, vreinterpretq_u16_p16(vmull_high_p8(v1, cc)));
                }};
            }
            let mut k = 0;
            while k < n4 {
                acc!(k);
                acc!(k + 1);
                acc!(k + 2);
                acc!(k + 3);
                k += 4;
            }
            while k < n {
                acc!(k);
                k += 1;
            }
            let mut r0 = reduce(a0, b0, red);
            let mut r1 = reduce(a1, b1, red);
            if !COPY {
                r0 = veorq_u8(r0, vld1q_u8(dst.add(i)));
                r1 = veorq_u8(r1, vld1q_u8(dst.add(i + 16)));
            }
            vst1q_u8(dst.add(i), r0);
            vst1q_u8(dst.add(i + 16), r1);
            i += 32;
        }
        if i + 16 <= len {
            let mut r = one!(i);
            if !COPY {
                r = veorq_u8(r, vld1q_u8(dst.add(i)));
            }
            vst1q_u8(dst.add(i), r);
        }
        if ragged {
            vst1q_u8(dst.add(toff), tail);
        }
    }
}

vector_level!(neon, "neon", arm::Neon, arm::Neon);

/// NEON with the carry-less many-source kernel for large windows; everything
/// else is the [`neon`] level's code.
pub(crate) mod neon_clmul {
    pub(crate) use super::neon::{k, prefix, small, xor};
    use super::*;

    // Where the thresholds come from: measurements on one Apple M4 laptop
    // during development, not on a dedicated machine. `mul_sum_copy` plus a
    // 16-byte header sum with this kernel against the 4-way table kernel of
    // the same build (in-process A/B alternating the level, min of 41 batches;
    // a ratio above 1 means this kernel is faster). W is the number of
    // sources, all 1316 B unless noted:
    //
    //   W                          9    12    16    18    20    24    32    64
    //   performance core, L1    1.18  1.25  1.29  1.27  1.33  1.35  1.36  1.36
    //   performance core, L2    1.16  1.23  1.27    -   1.31  1.30  1.27  1.23
    //   performance core, DRAM  1.01  0.86  0.87  0.91  0.98  1.04  1.11  1.14
    //   efficiency core, L1     0.92  0.95  0.99  1.01  1.02  1.05  1.07  1.01
    //   one 564 B source in 7:
    //   performance core, L1    1.12  1.20  1.18    -   1.23  1.24  1.28  1.26
    //   efficiency core, L1       -     -   0.97    -   1.01  1.03  1.06  0.99
    //   564 B sources:
    //   performance core, L1    1.09  1.16  1.18    -   1.20  1.22  1.23    -
    //   efficiency core, L1       -   0.99  1.02    -   1.04  1.05  1.08    -
    //
    // "L2" takes each window from a 2 MiB ring, "DRAM" from a 192 MiB arena
    // (a sender with thousands of streams); efficiency cores were reached
    // with `taskpolicy -b`. Below 20 sources the kernel loses on efficiency
    // cores (up to 9% at 9-12 sources) and with sources that are not in
    // cache (up to 15% at 12-18), where its many parallel streams read worse
    // than four at a time. From 20 on the worst measured cases are uncached
    // sources at 20-22 (0.97-1.00 over five runs) and efficiency cores at 48
    // and 64 sources, two passes (0.99-1.01); everything else gains. An
    // earlier threshold of 8 was chosen from the performance-core L1 row
    // alone. At 188 B the table kernel is faster for any window.
    /// Fewest full-length sources that go through [`arm::clmul_sum`].
    pub(crate) const MIN_SOURCES: usize = 20;
    /// Shortest destination that goes through [`arm::clmul_sum`].
    pub(crate) const MIN_LEN: usize = 512;

    /// # Safety
    /// None beyond the types: NEON is baseline here.
    #[target_feature(enable = "neon")]
    pub(crate) unsafe fn win_add(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
        if dst.len() >= MIN_LEN && srcs.len().min(coeffs.len()) >= MIN_SOURCES {
            return large::<false>(dst, srcs, coeffs);
        }
        neon::win_add(dst, srcs, coeffs)
    }
    /// # Safety
    /// None beyond the types: NEON is baseline here.
    #[target_feature(enable = "neon")]
    pub(crate) unsafe fn win_copy(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
        if dst.len() >= MIN_LEN && srcs.len().min(coeffs.len()) >= MIN_SOURCES {
            return large::<true>(dst, srcs, coeffs);
        }
        neon::win_copy(dst, srcs, coeffs)
    }

    /// A window that may qualify: every source covering all of `dst` goes
    /// through the carry-less kernel in as few, evenly sized passes as
    /// possible (33 sources are 17 + 16, not 32 + 1); shorter ones follow as
    /// the usual table-kernel staircase.
    ///
    /// # Safety
    /// `dst.len() >= 16`.
    #[target_feature(enable = "neon")]
    #[inline(never)]
    unsafe fn large<const COPY: bool>(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
        let len = dst.len();
        let n = srcs.len().min(coeffs.len());
        let full = srcs[..n].iter().filter(|s| s.len() >= len).count();
        if full < MIN_SOURCES {
            return if COPY {
                neon::win_copy(dst, srcs, coeffs)
            } else {
                neon::win_add(dst, srcs, coeffs)
            };
        }
        let dp = dst.as_mut_ptr();
        let per = full.div_ceil(full.div_ceil(WIDE_CAP));
        let mut ws = [core::ptr::null::<u8>(); WIDE_CAP];
        let mut wc = [0u8; WIDE_CAP];
        let (mut wn, mut left) = (0usize, full);
        let mut init = COPY;
        for (s, &c) in srcs.iter().zip(coeffs) {
            if s.len() < len {
                continue;
            }
            ws[wn] = s.as_ptr();
            wc[wn] = c;
            wn += 1;
            left -= 1;
            if wn == per || left == 0 {
                // SAFETY: `wn <= WIDE_CAP` sources of at least `len` bytes,
                // none overlapping `dst` (`&` versus `&mut`), and `len >= 16`.
                if init {
                    arm::clmul_sum::<true>(dp, &ws[..wn], &wc[..wn], len);
                    init = false;
                } else {
                    arm::clmul_sum::<false>(dp, &ws[..wn], &wc[..wn], len);
                }
                wn = 0;
            }
        }
        if full < n {
            // SAFETY: `dst` is initialised (at least one pass ran above).
            window_from::<neon::Ks, false>(dst, srcs, coeffs, true);
        }
    }
}
