//! AES-256-GCM primitives for x86_64.
//!
//! Four kernels share this code:
//!
//! | kernel                 | needs                                | AES width   | GHASH multiply |
//! |------------------------|--------------------------------------|-------------|----------------|
//! | `aesni`                | AES-NI, PCLMULQDQ, SSSE3, SSE4.1     | 8 x 128-bit | 128-bit        |
//! | `aesni-avx`            | the same and AVX                     | 8 x 128-bit | 128-bit        |
//! | `vaes-avx2`            | the same and AVX2, VAES              | 4 x 256-bit | 128-bit        |
//! | `vaes-vpclmulqdq-avx2` | the same and VPCLMULQDQ              | 4 x 256-bit | 256-bit        |
//!
//! `aesni` and `aesni-avx` are the same Rust code compiled twice; VEX's
//! three-operand forms save the register copies of the SSE encoding. The two
//! `vaes` kernels run the AES rounds of a chunk two blocks per instruction and
//! use the 128-bit code for what is left after the last full chunk; they
//! differ only in how a chunk is hashed. AES is seven eighths of the
//! instructions of a chunk, so `vaes-avx2` already has most of what wider
//! vectors can give.
//!
//! `vaes-vpclmulqdq-avx2` has never been executed: the emulator this code was
//! tested under (QEMU user mode; 10.0 and 11.1 were tried) implements VAES
//! but not VPCLMULQDQ, and no x86 hardware was available. It is therefore never chosen automatically;
//! `WAVEY_RT_AEAD=vaes-vpclmulqdq-avx2` selects it, and then only if it passes
//! the known-answer self-test on that machine.
//!
//! GHASH-domain register layout: the block with all 16 bytes reversed, i.e.
//! `phi(a)` as a plain little-endian 128-bit integer (low limb in the low
//! quadword). Carry-less products have the same layout.

use super::gcm::{self, Backend, KeyData, POLY};
use core::arch::x86_64::*;

/// `PSHUFB` mask that reverses the 16 bytes of a block.
///
/// # Safety
///
/// SSE2 (always present on x86_64).
#[inline(always)]
unsafe fn bswap128() -> __m128i {
    // SAFETY: register-only, SSE2.
    unsafe { _mm_set_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15) }
}

/// 128-bit backend: AES-NI, PCLMULQDQ, SSSE3 (`PSHUFB`), SSE4.1 (`PEXTRQ`).
pub(super) struct Sse;

// SAFETY: every method uses only SSE2, SSSE3, SSE4.1, AES-NI and PCLMULQDQ
// instructions; the entry points below enable exactly those (plus AVX for the
// VEX-encoded build) and are only called after run-time detection. Memory
// accesses are the 16 bytes each method documents.
unsafe impl Backend for Sse {
    type X = __m128i;
    type V = __m128i;
    /// The next counter block with its 16 bytes reversed: the 32-bit counter
    /// is then the low doubleword, in native byte order.
    type Ctr = __m128i;
    const VECS: usize = 8;

    #[inline(always)]
    unsafe fn sub_word(w: u32) -> u32 {
        // SAFETY: register-only. AESENCLAST is ShiftRows, SubBytes,
        // AddRoundKey. With the word in all four columns every row of the
        // state is one repeated byte, so ShiftRows changes nothing, and the
        // round key is zero: each column comes out as SubWord(w).
        unsafe {
            let s = _mm_aesenclast_si128(_mm_set1_epi32(w as i32), _mm_setzero_si128());
            _mm_cvtsi128_si32(s) as u32
        }
    }

    #[inline(always)]
    unsafe fn clmul64(a: u64, b: u64) -> u128 {
        // SAFETY: register-only.
        unsafe {
            let r = _mm_clmulepi64_si128::<0x00>(
                _mm_cvtsi64_si128(a as i64),
                _mm_cvtsi64_si128(b as i64),
            );
            let lo = _mm_cvtsi128_si64(r) as u64;
            let hi = _mm_extract_epi64::<1>(r) as u64;
            (u128::from(hi) << 64) | u128::from(lo)
        }
    }

    #[inline(always)]
    fn store_power(k: &mut KeyData, i: usize, hi: u64, lo: u64) {
        k.h[i] = [lo, hi];
    }

    #[inline(always)]
    unsafe fn x_zero() -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_setzero_si128() }
    }

    #[inline(always)]
    unsafe fn x_load(p: *const u8) -> __m128i {
        // SAFETY: the caller guarantees 16 readable bytes; unaligned load.
        unsafe { _mm_loadu_si128(p.cast()) }
    }

    #[inline(always)]
    unsafe fn x_store(p: *mut u8, x: __m128i) {
        // SAFETY: the caller guarantees 16 writable bytes; unaligned store.
        unsafe { _mm_storeu_si128(p.cast(), x) }
    }

    #[inline(always)]
    unsafe fn x_xor(a: __m128i, b: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_xor_si128(a, b) }
    }

    #[inline(always)]
    unsafe fn x_and(a: __m128i, b: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_and_si128(a, b) }
    }

    #[inline(always)]
    unsafe fn x_to_ghash(x: __m128i) -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_shuffle_epi8(x, bswap128()) }
    }

    #[inline(always)]
    unsafe fn x_from_ghash(x: __m128i) -> __m128i {
        // SAFETY: register-only; the byte reversal is its own inverse.
        unsafe { _mm_shuffle_epi8(x, bswap128()) }
    }

    #[inline(always)]
    unsafe fn x_lengths(aad_bits: u64, data_bits: u64) -> __m128i {
        // SAFETY: register-only. The block is `aad_bits || data_bits`
        // big-endian: the AAD length is the high limb.
        unsafe { _mm_set_epi64x(aad_bits as i64, data_bits as i64) }
    }

    #[inline(always)]
    unsafe fn x_mul_acc(acc: &mut [__m128i; 3], x: __m128i, k: &KeyData, i: usize) {
        // SAFETY: the load reads the 16 bytes of table entry `i` (index
        // checked by the slice access); the rest is register-only. The
        // immediate picks the quadwords: bit 0 for `x`, bit 4 for `h`.
        unsafe {
            let h = _mm_loadu_si128(k.h[i].as_ptr().cast());
            acc[0] = _mm_xor_si128(acc[0], _mm_clmulepi64_si128::<0x00>(x, h));
            acc[1] = _mm_xor_si128(
                acc[1],
                _mm_xor_si128(
                    _mm_clmulepi64_si128::<0x01>(x, h),
                    _mm_clmulepi64_si128::<0x10>(x, h),
                ),
            );
            acc[2] = _mm_xor_si128(acc[2], _mm_clmulepi64_si128::<0x11>(x, h));
        }
    }

    #[inline(always)]
    unsafe fn x_reduce(acc: &[__m128i; 3]) -> __m128i {
        // SAFETY: register-only.
        unsafe {
            // T = hi * 2^128 ^ mid * 2^64 ^ lo.
            let lo = _mm_xor_si128(acc[0], _mm_slli_si128::<8>(acc[1]));
            let hi = _mm_xor_si128(acc[2], _mm_srli_si128::<8>(acc[1]));
            // Montgomery reduction, two folds by POLY (see `gcm::mont_mul`):
            //   v = t0 * POLY;  x = [t1 ^ v.lo, t0 ^ v.hi]
            //   w = x.low * POLY;  result = hi ^ swap(x) ^ w
            let poly = _mm_set_epi64x(0, POLY as i64);
            let v = _mm_clmulepi64_si128::<0x00>(lo, poly);
            let x = _mm_xor_si128(_mm_shuffle_epi32::<0x4E>(lo), v);
            let w = _mm_clmulepi64_si128::<0x00>(x, poly);
            _mm_xor_si128(_mm_xor_si128(hi, _mm_shuffle_epi32::<0x4E>(x)), w)
        }
    }

    #[inline(always)]
    unsafe fn x_aes_xor<const N: usize>(
        k: &KeyData,
        blocks: &[__m128i; N],
        data: &[__m128i; N],
    ) -> [__m128i; N] {
        // SAFETY: each load reads one 16-byte round key from `k.rk`; the rest
        // is register-only. AESENCLAST ends with AddRoundKey, so handing it
        // `key14 ^ data` yields `data ^ AES(block)` with no extra XOR on the
        // AES path.
        unsafe {
            let mut s = *blocks;
            let k0 = _mm_loadu_si128(k.rk[0].as_ptr().cast());
            for b in s.iter_mut() {
                *b = _mm_xor_si128(*b, k0);
            }
            for rk in &k.rk[1..14] {
                let rk = _mm_loadu_si128(rk.as_ptr().cast());
                for b in s.iter_mut() {
                    *b = _mm_aesenc_si128(*b, rk);
                }
            }
            let k14 = _mm_loadu_si128(k.rk[14].as_ptr().cast());
            for (b, d) in s.iter_mut().zip(data) {
                *b = _mm_aesenclast_si128(*b, _mm_xor_si128(k14, *d));
            }
            s
        }
    }

    #[inline(always)]
    unsafe fn ctr_init(nonce: &[u8; 12]) -> __m128i {
        let mut block = [0u8; 16];
        block[..12].copy_from_slice(nonce);
        block[15] = 1;
        // SAFETY: loads the 16-byte array just built; the shuffle is
        // register-only.
        unsafe { _mm_shuffle_epi8(_mm_loadu_si128(block.as_ptr().cast()), bswap128()) }
    }

    #[inline(always)]
    unsafe fn x_ctrs<const N: usize>(c: &mut __m128i) -> [__m128i; N] {
        // SAFETY: register-only. PADDD adds to the low doubleword only (the
        // other three get zero), so the counter wraps modulo 2^32 as GCM's
        // inc32 does and never carries into the nonce.
        unsafe {
            let mut out = [_mm_setzero_si128(); N];
            for (i, block) in out.iter_mut().enumerate() {
                let n = _mm_add_epi32(*c, _mm_cvtsi32_si128(i as i32));
                *block = _mm_shuffle_epi8(n, bswap128());
            }
            *c = _mm_add_epi32(*c, _mm_cvtsi32_si128(N as i32));
            out
        }
    }

    #[inline(always)]
    unsafe fn v_ctrs(c: &mut __m128i) -> [__m128i; 8] {
        // SAFETY: as `x_ctrs`.
        unsafe { Self::x_ctrs::<8>(c) }
    }

    #[inline(always)]
    unsafe fn v_zero() -> __m128i {
        // SAFETY: register-only.
        unsafe { _mm_setzero_si128() }
    }

    #[inline(always)]
    unsafe fn v_load(p: *const u8) -> __m128i {
        // SAFETY: the caller guarantees `VBYTES` = 16 readable bytes.
        unsafe { _mm_loadu_si128(p.cast()) }
    }

    #[inline(always)]
    unsafe fn v_store(p: *mut u8, v: __m128i) {
        // SAFETY: the caller guarantees `VBYTES` = 16 writable bytes.
        unsafe { _mm_storeu_si128(p.cast(), v) }
    }

    #[inline(always)]
    unsafe fn v_aes_xor(k: &KeyData, blocks: &[__m128i; 8], data: &[__m128i; 8]) -> [__m128i; 8] {
        // SAFETY: as `x_aes_xor`.
        unsafe { Self::x_aes_xor::<8>(k, blocks, data) }
    }

    #[inline(always)]
    unsafe fn v_ghash_chunk(k: &KeyData, y: __m128i, data: &[__m128i; 8]) -> __m128i {
        // SAFETY: register-only apart from the table loads in `x_mul_acc`
        // (entries 0..8).
        unsafe {
            let mut acc = [_mm_setzero_si128(); 3];
            for (i, block) in data.iter().enumerate() {
                let mut x = _mm_shuffle_epi8(*block, bswap128());
                if i == 0 {
                    x = _mm_xor_si128(x, y);
                }
                Self::x_mul_acc(&mut acc, x, k, i);
            }
            Self::x_reduce(&acc)
        }
    }
}

/// 256-bit backend for the chunk loop: VAES on AVX2, two blocks per vector,
/// and GHASH with VPCLMULQDQ (`VPCLMUL`) or, block by block, with PCLMULQDQ.
/// Everything on single blocks is [`Sse`]'s code (VEX-encoded here, because
/// the entry points enable AVX).
pub(super) struct Vaes256<const VPCLMUL: bool>;

// SAFETY: the single-block methods forward to `Sse` (same contract); the wide
// ones use AVX, AVX2 and VAES instructions and, only if `VPCLMUL`, VPCLMULQDQ.
// The entry point of each instantiation enables exactly its set and is only
// called after run-time detection. Memory accesses are the bytes each method
// documents.
unsafe impl<const VPCLMUL: bool> Backend for Vaes256<VPCLMUL> {
    type X = __m128i;
    type V = __m256i;
    type Ctr = __m128i;
    const VECS: usize = 4;

    #[inline(always)]
    unsafe fn sub_word(w: u32) -> u32 {
        // SAFETY: forwarded contract.
        unsafe { Sse::sub_word(w) }
    }

    #[inline(always)]
    unsafe fn clmul64(a: u64, b: u64) -> u128 {
        // SAFETY: forwarded contract.
        unsafe { Sse::clmul64(a, b) }
    }

    #[inline(always)]
    fn store_power(k: &mut KeyData, i: usize, hi: u64, lo: u64) {
        Sse::store_power(k, i, hi, lo);
    }

    #[inline(always)]
    unsafe fn x_zero() -> __m128i {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_zero() }
    }

    #[inline(always)]
    unsafe fn x_load(p: *const u8) -> __m128i {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_load(p) }
    }

    #[inline(always)]
    unsafe fn x_store(p: *mut u8, x: __m128i) {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_store(p, x) }
    }

    #[inline(always)]
    unsafe fn x_xor(a: __m128i, b: __m128i) -> __m128i {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_xor(a, b) }
    }

    #[inline(always)]
    unsafe fn x_and(a: __m128i, b: __m128i) -> __m128i {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_and(a, b) }
    }

    #[inline(always)]
    unsafe fn x_to_ghash(x: __m128i) -> __m128i {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_to_ghash(x) }
    }

    #[inline(always)]
    unsafe fn x_from_ghash(x: __m128i) -> __m128i {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_from_ghash(x) }
    }

    #[inline(always)]
    unsafe fn x_lengths(aad_bits: u64, data_bits: u64) -> __m128i {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_lengths(aad_bits, data_bits) }
    }

    #[inline(always)]
    unsafe fn x_mul_acc(acc: &mut [__m128i; 3], x: __m128i, k: &KeyData, i: usize) {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_mul_acc(acc, x, k, i) }
    }

    #[inline(always)]
    unsafe fn x_reduce(acc: &[__m128i; 3]) -> __m128i {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_reduce(acc) }
    }

    #[inline(always)]
    unsafe fn x_aes_xor<const N: usize>(
        k: &KeyData,
        blocks: &[__m128i; N],
        data: &[__m128i; N],
    ) -> [__m128i; N] {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_aes_xor::<N>(k, blocks, data) }
    }

    #[inline(always)]
    unsafe fn ctr_init(nonce: &[u8; 12]) -> __m128i {
        // SAFETY: forwarded contract.
        unsafe { Sse::ctr_init(nonce) }
    }

    #[inline(always)]
    unsafe fn x_ctrs<const N: usize>(c: &mut __m128i) -> [__m128i; N] {
        // SAFETY: forwarded contract.
        unsafe { Sse::x_ctrs::<N>(c) }
    }

    #[inline(always)]
    unsafe fn v_ctrs(c: &mut __m128i) -> [__m256i; 8] {
        // SAFETY: register-only. Vector `j` holds counters `2j` (low lane) and
        // `2j + 1` (high lane) past the current one; as in `x_ctrs`, only the
        // low doubleword of each lane is added to.
        unsafe {
            let base = _mm256_broadcastsi128_si256(*c);
            let rev = _mm256_broadcastsi128_si256(bswap128());
            let mut out = [_mm256_setzero_si256(); 8];
            for (j, v) in out.iter_mut().enumerate().take(4) {
                let j = j as i32;
                let add = _mm256_set_epi32(0, 0, 0, 2 * j + 1, 0, 0, 0, 2 * j);
                *v = _mm256_shuffle_epi8(_mm256_add_epi32(base, add), rev);
            }
            *c = _mm_add_epi32(*c, _mm_cvtsi32_si128(8));
            out
        }
    }

    #[inline(always)]
    unsafe fn v_zero() -> __m256i {
        // SAFETY: register-only.
        unsafe { _mm256_setzero_si256() }
    }

    #[inline(always)]
    unsafe fn v_load(p: *const u8) -> __m256i {
        // SAFETY: the caller guarantees `VBYTES` = 32 readable bytes; unaligned.
        unsafe { _mm256_loadu_si256(p.cast()) }
    }

    #[inline(always)]
    unsafe fn v_store(p: *mut u8, v: __m256i) {
        // SAFETY: the caller guarantees `VBYTES` = 32 writable bytes; unaligned.
        unsafe { _mm256_storeu_si256(p.cast(), v) }
    }

    #[inline(always)]
    unsafe fn v_aes_xor(k: &KeyData, blocks: &[__m256i; 8], data: &[__m256i; 8]) -> [__m256i; 8] {
        // SAFETY: each load reads one 16-byte round key from `k.rk` and
        // broadcasts it to both lanes; the rest is register-only. The last
        // round takes `key14 ^ data`, as in `Sse::x_aes_xor`. Only the first
        // four slots (`VECS`) of the arrays are used.
        unsafe {
            let mut s = [blocks[0], blocks[1], blocks[2], blocks[3]];
            let k0 = _mm256_broadcastsi128_si256(_mm_loadu_si128(k.rk[0].as_ptr().cast()));
            for b in s.iter_mut() {
                *b = _mm256_xor_si256(*b, k0);
            }
            for rk in &k.rk[1..14] {
                let rk = _mm256_broadcastsi128_si256(_mm_loadu_si128(rk.as_ptr().cast()));
                for b in s.iter_mut() {
                    *b = _mm256_aesenc_epi128(*b, rk);
                }
            }
            let k14 = _mm256_broadcastsi128_si256(_mm_loadu_si128(k.rk[14].as_ptr().cast()));
            let mut out = [_mm256_setzero_si256(); 8];
            for j in 0..4 {
                out[j] = _mm256_aesenclast_epi128(s[j], _mm256_xor_si256(k14, data[j]));
            }
            out
        }
    }

    #[inline(always)]
    unsafe fn v_ghash_chunk(k: &KeyData, y: __m128i, data: &[__m256i; 8]) -> __m128i {
        if !VPCLMUL {
            // SAFETY: register-only apart from the table loads in
            // `Sse::x_mul_acc` (entries `2j` and `2j + 1`, `j < 4`). Each
            // vector is byte-reversed per lane and split into its two blocks.
            return unsafe {
                let rev = _mm256_broadcastsi128_si256(bswap128());
                let mut acc = [_mm_setzero_si128(); 3];
                for (j, block) in data.iter().enumerate().take(4) {
                    let x = _mm256_shuffle_epi8(*block, rev);
                    let mut x0 = _mm256_castsi256_si128(x);
                    let x1 = _mm256_extracti128_si256::<1>(x);
                    if j == 0 {
                        x0 = _mm_xor_si128(x0, y);
                    }
                    Sse::x_mul_acc(&mut acc, x0, k, 2 * j);
                    Sse::x_mul_acc(&mut acc, x1, k, 2 * j + 1);
                }
                Sse::x_reduce(&acc)
            };
        }
        // SAFETY: vector `j` is multiplied by table entries `2j` and `2j + 1`:
        // the load reads 32 bytes at byte offset `32 * j` of `k.h`, which is
        // 128 contiguous bytes (`[[u64; 2]; 8]`), through a pointer to the
        // whole array, so `j < 4` stays inside it. The rest is register-only.
        // The two lanes of each accumulator are independent sums; they are
        // added together before the single reduction.
        unsafe {
            let rev = _mm256_broadcastsi128_si256(bswap128());
            let table = k.h.as_ptr().cast::<u8>();
            let (mut lo, mut mid, mut hi) = (
                _mm256_setzero_si256(),
                _mm256_setzero_si256(),
                _mm256_setzero_si256(),
            );
            for (j, block) in data.iter().enumerate().take(4) {
                let mut x = _mm256_shuffle_epi8(*block, rev);
                if j == 0 {
                    // `y` joins the first block, which is the low lane.
                    x = _mm256_xor_si256(x, _mm256_zextsi128_si256(y));
                }
                let h = _mm256_loadu_si256(table.add(32 * j).cast());
                lo = _mm256_xor_si256(lo, _mm256_clmulepi64_epi128::<0x00>(x, h));
                mid = _mm256_xor_si256(
                    mid,
                    _mm256_xor_si256(
                        _mm256_clmulepi64_epi128::<0x01>(x, h),
                        _mm256_clmulepi64_epi128::<0x10>(x, h),
                    ),
                );
                hi = _mm256_xor_si256(hi, _mm256_clmulepi64_epi128::<0x11>(x, h));
            }
            let lo = _mm_xor_si128(
                _mm256_castsi256_si128(lo),
                _mm256_extracti128_si256::<1>(lo),
            );
            let mid = _mm_xor_si128(
                _mm256_castsi256_si128(mid),
                _mm256_extracti128_si256::<1>(mid),
            );
            let hi = _mm_xor_si128(
                _mm256_castsi256_si128(hi),
                _mm256_extracti128_si256::<1>(hi),
            );
            Sse::x_reduce(&[lo, mid, hi])
        }
    }
}

kernel!(aesni, Sse, "sse2,ssse3,sse4.1,aes,pclmulqdq");
kernel!(aesni_avx, Sse, "sse2,ssse3,sse4.1,aes,pclmulqdq,avx");
kernel!(
    vaes_avx2,
    Vaes256<false>,
    "sse2,ssse3,sse4.1,aes,pclmulqdq,avx,avx2,vaes"
);
kernel!(
    vaes_vpclmul_avx2,
    Vaes256<true>,
    "sse2,ssse3,sse4.1,aes,pclmulqdq,avx,avx2,vaes,vpclmulqdq"
);
