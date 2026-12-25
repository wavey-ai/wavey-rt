//! x86: SSSE3, AVX2, and GFNI on 256-bit (two encodings) and 512-bit vectors.

use crate::field::{nib, GF_AFFINE};
use crate::kernel::*;

pub(crate) mod backends {
    use super::*;
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;

    /// Four sources need eight table registers plus mask, accumulators and
    /// temporaries: 16 vector registers on x86-64, only 8 on 32-bit x86.
    const TABLE_BATCH: usize = if cfg!(target_arch = "x86_64") { 4 } else { 2 };
    /// One matrix register per source.
    const AFFINE_BATCH: usize = if cfg!(target_arch = "x86_64") { 8 } else { 4 };

    /// Split-nibble `pshufb` lookups on 16-byte vectors.
    pub(crate) struct Ssse3;
    impl Backend for Ssse3 {
        type V = __m128i;
        type K = (__m128i, __m128i);
        const WIDTH: usize = 16;
        const BATCH: usize = TABLE_BATCH;

        #[inline(always)]
        unsafe fn konst(c: u8) -> Self::K {
            let t = nib(c).as_ptr();
            (
                _mm_loadu_si128(t as *const __m128i),
                _mm_loadu_si128(t.add(16) as *const __m128i),
            )
        }
        #[inline(always)]
        unsafe fn load(p: *const u8) -> Self::V {
            _mm_loadu_si128(p as *const __m128i)
        }
        #[inline(always)]
        unsafe fn store(p: *mut u8, v: Self::V) {
            _mm_storeu_si128(p as *mut __m128i, v)
        }
        #[inline(always)]
        unsafe fn zero() -> Self::V {
            _mm_setzero_si128()
        }
        #[inline(always)]
        unsafe fn xor(a: Self::V, b: Self::V) -> Self::V {
            _mm_xor_si128(a, b)
        }
        #[inline(always)]
        unsafe fn mul(k: Self::K, v: Self::V) -> Self::V {
            let mask = _mm_set1_epi8(0x0F);
            _mm_xor_si128(
                _mm_shuffle_epi8(k.0, _mm_and_si128(v, mask)),
                _mm_shuffle_epi8(k.1, _mm_and_si128(_mm_srli_epi16(v, 4), mask)),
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

    /// Split-nibble `vpshufb` lookups on 32-byte vectors; the last 16..31
    /// bytes reuse the low table halves through [`Ssse3`] (VEX-encoded here).
    pub(crate) struct Avx2;
    impl Backend for Avx2 {
        type V = __m256i;
        type K = (__m256i, __m256i);
        const WIDTH: usize = 32;
        const BATCH: usize = TABLE_BATCH;

        #[inline(always)]
        unsafe fn konst(c: u8) -> Self::K {
            let t = nib(c).as_ptr();
            (
                _mm256_broadcastsi128_si256(_mm_loadu_si128(t as *const __m128i)),
                _mm256_broadcastsi128_si256(_mm_loadu_si128(t.add(16) as *const __m128i)),
            )
        }
        #[inline(always)]
        unsafe fn load(p: *const u8) -> Self::V {
            _mm256_loadu_si256(p as *const __m256i)
        }
        #[inline(always)]
        unsafe fn store(p: *mut u8, v: Self::V) {
            _mm256_storeu_si256(p as *mut __m256i, v)
        }
        #[inline(always)]
        unsafe fn zero() -> Self::V {
            _mm256_setzero_si256()
        }
        #[inline(always)]
        unsafe fn xor(a: Self::V, b: Self::V) -> Self::V {
            _mm256_xor_si256(a, b)
        }
        #[inline(always)]
        unsafe fn mul(k: Self::K, v: Self::V) -> Self::V {
            let mask = _mm256_set1_epi8(0x0F);
            _mm256_xor_si256(
                _mm256_shuffle_epi8(k.0, _mm256_and_si256(v, mask)),
                _mm256_shuffle_epi8(k.1, _mm256_and_si256(_mm256_srli_epi16(v, 4), mask)),
            )
        }
        type Pre = __m128i;
        #[inline(always)]
        unsafe fn pre<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: &[*const u8; N],
            k: &[Self::K; N],
            len: usize,
        ) -> Self::Pre {
            pre128::<Ssse3, N, COPY>(dst, s, &Self::halves(k), len)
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
            tail128::<Ssse3, N, COPY>(dst, s, &Self::halves(k), c, i, len, pre)
        }
    }
    impl Avx2 {
        /// The low halves of the broadcast tables: the SSSE3 tables.
        ///
        /// # Safety
        /// The CPU must support AVX2.
        #[inline(always)]
        unsafe fn halves<const N: usize>(k: &[(__m256i, __m256i); N]) -> [(__m128i, __m128i); N] {
            let mut k128 = [(_mm_setzero_si128(), _mm_setzero_si128()); N];
            let mut j = 0;
            while j < N {
                k128[j] = (
                    _mm256_castsi256_si128(k[j].0),
                    _mm256_castsi256_si128(k[j].1),
                );
                j += 1;
            }
            k128
        }
    }

    /// `gf2p8affineqb` on 16-byte vectors (prefix and tails of the GFNI levels).
    pub(crate) struct Gfni128;
    impl Backend for Gfni128 {
        type V = __m128i;
        type K = __m128i;
        const WIDTH: usize = 16;
        const BATCH: usize = AFFINE_BATCH;

        #[inline(always)]
        unsafe fn konst(c: u8) -> Self::K {
            _mm_set1_epi64x(GF_AFFINE[c as usize] as i64)
        }
        #[inline(always)]
        unsafe fn load(p: *const u8) -> Self::V {
            _mm_loadu_si128(p as *const __m128i)
        }
        #[inline(always)]
        unsafe fn store(p: *mut u8, v: Self::V) {
            _mm_storeu_si128(p as *mut __m128i, v)
        }
        #[inline(always)]
        unsafe fn zero() -> Self::V {
            _mm_setzero_si128()
        }
        #[inline(always)]
        unsafe fn xor(a: Self::V, b: Self::V) -> Self::V {
            _mm_xor_si128(a, b)
        }
        #[inline(always)]
        unsafe fn mul(k: Self::K, v: Self::V) -> Self::V {
            _mm_gf2p8affine_epi64_epi8::<0>(v, k)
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

    /// `vgf2p8affineqb` on 32-byte vectors: one instruction per source vector.
    pub(crate) struct Gfni256;
    impl Backend for Gfni256 {
        type V = __m256i;
        type K = __m256i;
        const WIDTH: usize = 32;
        const BATCH: usize = AFFINE_BATCH;
        const ALIGN: bool = true;

        #[inline(always)]
        unsafe fn konst(c: u8) -> Self::K {
            _mm256_set1_epi64x(GF_AFFINE[c as usize] as i64)
        }
        #[inline(always)]
        unsafe fn load(p: *const u8) -> Self::V {
            _mm256_loadu_si256(p as *const __m256i)
        }
        #[inline(always)]
        unsafe fn store(p: *mut u8, v: Self::V) {
            _mm256_storeu_si256(p as *mut __m256i, v)
        }
        #[inline(always)]
        unsafe fn zero() -> Self::V {
            _mm256_setzero_si256()
        }
        #[inline(always)]
        unsafe fn xor(a: Self::V, b: Self::V) -> Self::V {
            _mm256_xor_si256(a, b)
        }
        #[inline(always)]
        unsafe fn mul(k: Self::K, v: Self::V) -> Self::V {
            _mm256_gf2p8affine_epi64_epi8::<0>(v, k)
        }
        type Pre = __m128i;
        #[inline(always)]
        unsafe fn pre<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: &[*const u8; N],
            k: &[Self::K; N],
            len: usize,
        ) -> Self::Pre {
            pre128::<Gfni128, N, COPY>(dst, s, &Self::halves(k), len)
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
            tail128::<Gfni128, N, COPY>(dst, s, &Self::halves(k), c, i, len, pre)
        }
    }
    impl Gfni256 {
        /// The low halves of the broadcast matrices.
        ///
        /// # Safety
        /// The CPU must support AVX2.
        #[inline(always)]
        unsafe fn halves<const N: usize>(k: &[__m256i; N]) -> [__m128i; N] {
            let mut k128 = [_mm_setzero_si128(); N];
            let mut j = 0;
            while j < N {
                k128[j] = _mm256_castsi256_si128(k[j]);
                j += 1;
            }
            k128
        }
    }

    /// [`Gfni256`] with the AVX-512VL encodings: three-input XOR and a single
    /// masked vector for any tail, still on 32-byte vectors.
    pub(crate) struct GfniVl;
    impl Backend for GfniVl {
        type V = __m256i;
        type K = __m256i;
        const WIDTH: usize = 32;
        const BATCH: usize = AFFINE_BATCH;
        const ALIGN: bool = true;
        const XOR3: bool = true;

        #[inline(always)]
        unsafe fn konst(c: u8) -> Self::K {
            Gfni256::konst(c)
        }
        #[inline(always)]
        unsafe fn load(p: *const u8) -> Self::V {
            Gfni256::load(p)
        }
        #[inline(always)]
        unsafe fn store(p: *mut u8, v: Self::V) {
            Gfni256::store(p, v)
        }
        #[inline(always)]
        unsafe fn zero() -> Self::V {
            Gfni256::zero()
        }
        #[inline(always)]
        unsafe fn xor(a: Self::V, b: Self::V) -> Self::V {
            Gfni256::xor(a, b)
        }
        #[inline(always)]
        unsafe fn xor3(a: Self::V, b: Self::V, c: Self::V) -> Self::V {
            _mm256_ternarylogic_epi64::<0x96>(a, b, c)
        }
        #[inline(always)]
        unsafe fn mul(k: Self::K, v: Self::V) -> Self::V {
            Gfni256::mul(k, v)
        }
        // The masked tail reads only bytes the loops never touch.
        type Pre = ();
        #[inline(always)]
        unsafe fn pre<const N: usize, const COPY: bool>(
            _dst: *mut u8,
            _s: &[*const u8; N],
            _k: &[Self::K; N],
            _len: usize,
        ) {
        }
        #[inline(always)]
        unsafe fn tail<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: &[*const u8; N],
            k: &[Self::K; N],
            _c: &[u8; N],
            i: usize,
            len: usize,
            _pre: (),
        ) {
            let r = len - i;
            if r == 0 {
                return;
            }
            // As in [`Gfni512`]: `kern` leaves fewer than 32 bytes, and the
            // masked-off bytes past `len` are neither read nor written.
            let m: __mmask32 = (1u32 << r) - 1;
            let mut d = if COPY {
                _mm256_setzero_si256()
            } else {
                _mm256_maskz_loadu_epi8(m, dst.add(i) as *const i8)
            };
            let load = |j: usize| _mm256_maskz_loadu_epi8(m, s[j].add(i) as *const i8);
            let mut j = 0;
            while j + 2 <= N {
                d = Self::xor3(
                    d,
                    Self::mul(k[j], load(j)),
                    Self::mul(k[j + 1], load(j + 1)),
                );
                j += 2;
            }
            if j < N {
                d = Self::xor(d, Self::mul(k[j], load(j)));
            }
            _mm256_mask_storeu_epi8(dst.add(i) as *mut i8, m, d);
        }
    }

    /// `vgf2p8affineqb` on 64-byte vectors, three-input XOR (`vpternlogq`)
    /// and a single masked vector for any tail.
    pub(crate) struct Gfni512;
    impl Backend for Gfni512 {
        type V = __m512i;
        type K = __m512i;
        const WIDTH: usize = 64;
        const BATCH: usize = AFFINE_BATCH;
        const ALIGN: bool = true;
        const XOR3: bool = true;

        #[inline(always)]
        unsafe fn konst(c: u8) -> Self::K {
            _mm512_set1_epi64(GF_AFFINE[c as usize] as i64)
        }
        #[inline(always)]
        unsafe fn load(p: *const u8) -> Self::V {
            _mm512_loadu_si512(p as *const _)
        }
        #[inline(always)]
        unsafe fn store(p: *mut u8, v: Self::V) {
            _mm512_storeu_si512(p as *mut _, v)
        }
        #[inline(always)]
        unsafe fn zero() -> Self::V {
            _mm512_setzero_si512()
        }
        #[inline(always)]
        unsafe fn xor(a: Self::V, b: Self::V) -> Self::V {
            _mm512_xor_si512(a, b)
        }
        #[inline(always)]
        unsafe fn xor3(a: Self::V, b: Self::V, c: Self::V) -> Self::V {
            _mm512_ternarylogic_epi64::<0x96>(a, b, c)
        }
        #[inline(always)]
        unsafe fn mul(k: Self::K, v: Self::V) -> Self::V {
            _mm512_gf2p8affine_epi64_epi8::<0>(v, k)
        }
        // The masked tail reads only bytes the loops never touch.
        type Pre = ();
        #[inline(always)]
        unsafe fn pre<const N: usize, const COPY: bool>(
            _dst: *mut u8,
            _s: &[*const u8; N],
            _k: &[Self::K; N],
            _len: usize,
        ) {
        }
        #[inline(always)]
        unsafe fn tail<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: &[*const u8; N],
            k: &[Self::K; N],
            _c: &[u8; N],
            i: usize,
            len: usize,
            _pre: (),
        ) {
            let r = len - i;
            if r == 0 {
                return;
            }
            // `kern` leaves fewer than 64 bytes. Masked loads and stores
            // neither read nor write (nor fault on) the masked-off bytes
            // past `len`. Reading the source before the store also keeps the
            // in-place form correct.
            let m: __mmask64 = (1u64 << r) - 1;
            let mut d = if COPY {
                _mm512_setzero_si512()
            } else {
                _mm512_maskz_loadu_epi8(m, dst.add(i) as *const i8)
            };
            let load = |j: usize| _mm512_maskz_loadu_epi8(m, s[j].add(i) as *const i8);
            let mut j = 0;
            while j + 2 <= N {
                d = Self::xor3(
                    d,
                    Self::mul(k[j], load(j)),
                    Self::mul(k[j + 1], load(j + 1)),
                );
                j += 2;
            }
            if j < N {
                d = Self::xor(d, Self::mul(k[j], load(j)));
            }
            _mm512_mask_storeu_epi8(dst.add(i) as *mut i8, m, d);
        }
    }
}

vector_level!(ssse3, "ssse3", backends::Ssse3, backends::Ssse3);
vector_level!(avx2, "avx2", backends::Avx2, backends::Ssse3, direct true);
vector_level!(gfni, "avx2,gfni", backends::Gfni256, backends::Gfni128, direct true);
/// [`backends::GfniVl`]'s kernels under a window driver that is compiled
/// without AVX-512, which is why this level is not one [`vector_level!`] line.
///
/// The kernels ask for 256-bit vectors by name, but the code around them is
/// plain, and allowed AVX-512 the compiler widens it: the driver's length scan
/// and staging arrays, and the whole XOR loop, became 512-bit instructions,
/// which this level exists to avoid. So the driver has AVX2 only and calls the
/// kernels out of line (3.5% more instructions for 16 or more sources of 1316
/// bytes, 13% for 16 of 188), and the two loops that gain nothing from
/// AVX-512VL are those of [`gfni`]. The test `narrow_levels_have_no_512_bit_instruction` reads
/// the machine code.
pub(crate) mod gfni_vl {
    use super::*;

    pub(crate) use super::gfni::{prefix, xor};

    pub(crate) struct Ks;
    impl KernelSet for Ks {
        const BATCH: usize = <backends::GfniVl as Backend>::BATCH;
        const DIRECT: bool = true;
        #[inline(always)]
        unsafe fn k<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: [*const u8; N],
            c: [u8; N],
            len: usize,
        ) {
            k::<N, COPY>(dst, s, c, len)
        }
        /// Not expanded in place: the driver lacks the kernels' features.
        #[inline(always)]
        unsafe fn k_inline<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: [*const u8; N],
            c: [u8; N],
            len: usize,
        ) {
            k::<N, COPY>(dst, s, c, len)
        }
    }

    /// # Safety
    /// See [`kern`]; the CPU must support this level.
    #[target_feature(enable = "avx512f,avx512bw,avx512vl,avx2,gfni")]
    pub(crate) unsafe fn k<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    ) {
        kern::<backends::GfniVl, N, COPY>(dst, s, c, len)
    }
    /// A whole window of `N` full-length sources (see [`kn`]).
    ///
    /// # Safety
    /// See [`kn`]; the CPU must support this level.
    #[target_feature(enable = "avx512f,avx512bw,avx512vl,avx2,gfni")]
    pub(crate) unsafe fn small<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    ) {
        kn::<Ks, N, COPY>(dst, s, c, len)
    }
    /// # Safety
    /// The CPU must support this level.
    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn win_add(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
        window::<Ks, false>(dst, srcs, coeffs)
    }
    /// # Safety
    /// The CPU must support this level.
    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn win_copy(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
        window::<Ks, true>(dst, srcs, coeffs)
    }
}
vector_level!(
    gfni512,
    "avx512f,avx512bw,avx512vl,avx2,gfni",
    backends::Gfni512,
    backends::Gfni128,
    direct true
);
