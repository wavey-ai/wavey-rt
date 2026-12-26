//! AES-256-GCM for x86_64 with 512-bit vectors: VAES and VPCLMULQDQ on `zmm`
//! registers, and AVX-512BW byte masks for whatever is not a whole vector.
//!
//! One kernel, `vaes-vpclmulqdq-avx512`: AMD Zen 4 and later, Intel server
//! cores from Ice Lake on. Key setup and the taking back of a failed open are
//! the generic code of `gcm.rs` on the 256-bit back end; the pass over a
//! message ([`pass`]) is this file's own, because masks and wide lanes change
//! what is best, above all for a small packet:
//!
//! * **A short message is one GHASH group**: associated data, ciphertext and
//!   the block of lengths, together at most 16 blocks, share a single
//!   reduction. With the wire's 24 bytes of associated data that is every
//!   payload up to 208 bytes. A 48-byte payload takes one vector of AES and
//!   two of GHASH.
//! * **The counter block that masks the tag rides in the last vector**, in the
//!   lane after the last three data blocks. It costs a vector of its own only
//!   if the data fills that lane too.
//! * **The block of lengths rides in an empty lane** as well.
//! * **Partial vectors are loaded and stored with a byte mask.** The processor
//!   does not access the bytes that the mask leaves out, not even to fault on
//!   them (tested against inaccessible pages). It is slow, though, if the
//!   64 bytes reach into a page that it could not have accessed: one that is
//!   not mapped, or not present because nothing has touched it yet, or, for a
//!   store, one that has not been written yet or is read-only. That costs
//!   hundreds of cycles for each such load or store on Zen 5, and again on the
//!   next call, because the masked access does not bring the page in. It takes
//!   a buffer that ends less than 64 bytes before such a page: at the end of a
//!   mapping, or in fresh memory of which the next page is still unused. An empty
//!   slice, which may point to no memory, is not accessed at all.
//!
//!   A load also waits, some 30 cycles, if it covers several stores that are
//!   still in flight: bytes copied into place just before the call. Loading 48
//!   bytes or less as three blocks avoids that if the length is a multiple of
//!   16, and costs every other message four cycles. The session seals and opens
//!   its media from a buffer written earlier, so there is one load.
//!
//! # Long messages
//!
//! Chunks are eight vectors (512 bytes): on Zen 5 two AES rounds start per
//! cycle with a latency of four, so eight states keep the units busy.
//!
//! A carry-less multiplication is the expensive instruction there: one starts
//! every other cycle, whatever the vector width, and it takes several of the
//! four vector pipes with it (measured on an EPYC 9845). Hence Karatsuba,
//! three multiplications per vector instead of four, and one reduction, two
//! multiplications, per chunk.
//!
//! **The GHASH state between chunks is four lanes that are not added up.**
//! With `y = y0 + y1 * H^-1 + y2 * H^-2 + y3 * H^-3`, adding the state to the
//! next four blocks, whose powers are `H^p, H^(p-1), H^(p-2), H^(p-3)`, gives
//! `y * H^p`; and a vector that is followed by `m` more blocks contributes
//! to that state its product with `H^m` in every lane, for `m` a multiple of
//! four. So the loop needs neither the horizontal XOR nor 32 different powers
//! but the eight `H^4, H^8, .. H^32`.
//!
//! GHASH-domain register layout: as in `x86.rs`, each 128-bit lane by itself.

use super::gcm::{self, fresh, Backend, KeyData, POLY, POWERS};
use super::x86::{load_halves, pin_zmm, square, Vaes256};
use crate::kernel::{bit_lengths, Imp, Nonce, Ops, Store};
use core::arch::x86_64::*;

/// The back end of the generic code this kernel uses: key setup and counter
/// mode. (Not GHASH: this kernel keeps something else in `KeyData::hx`.)
type Generic = Vaes256<true>;

/// Compiles functions with this kernel's CPU features. Every other function in
/// this file is `#[inline(always)]` and so becomes a part of one of them. One
/// that is neither, or a closure that works on wide vectors, may stay on its
/// own and without the features: then each intrinsic in it is a call with its
/// operands in memory, powers of the hash key included.
macro_rules! with_features {
    ($($function:item)*) => {$(
        #[target_feature(enable = "sse2,ssse3,sse4.1,aes,pclmulqdq,avx,avx2,bmi2")]
        #[target_feature(enable = "avx512f,avx512bw,avx512vl,vaes,vpclmulqdq")]
        $function
    )*};
}

/// Blocks per vector.
const LANES: usize = 4;
/// Bytes per vector.
const BYTES: usize = 64;
/// Vectors per chunk.
const VECTORS: usize = 8;
/// Bytes per chunk.
pub(crate) const CHUNK: usize = VECTORS * BYTES;
/// Vectors of a group whose powers are the table `KeyData::h`.
const GROUP: usize = POWERS / LANES;
/// The most data that [`last`] takes, 560 bytes: nine vectors less the lane of
/// the tag's counter block. A longer message gives a chunk to the loop and
/// keeps more than 48 bytes, at least four blocks, for the end: the GHASH
/// state after a chunk needs that many (see `ghash`).
pub(crate) const LAST: usize = CHUNK + BYTES - 16;

// What this kernel keeps in a key besides the round keys:
//
//   h         H^16 .. H^1, as the other kernels do
//   hx[0..8]  H^32, H^28, H^24, H^20, two limbs each
//   hx[8..16] the sums of the two limbs of H^32, H^16, H^28, H^12, H^24, H^8,
//             H^20, H^4
//
// `powers` reads four entries from any index of `h` below `POWERS`: up to
// three past its end, which must still be inside the key.
const _: () = {
    assert!(POWERS == 16);
    assert!(core::mem::offset_of!(KeyData, h) == 0);
    assert!(core::mem::size_of::<KeyData>() >= 16 * (POWERS + LANES - 1));
};

// ---------------------------------------------------------------------------
// Vectors
// ---------------------------------------------------------------------------

/// `x` in every lane.
///
/// # Safety
///
/// AVX-512F.
#[inline(always)]
unsafe fn splat(x: __m128i) -> __m512i {
    // SAFETY: register-only.
    unsafe { _mm512_broadcast_i32x4(x) }
}

/// Reverses the 16 bytes of each lane.
///
/// # Safety
///
/// AVX-512BW.
#[inline(always)]
unsafe fn reverse(v: __m512i) -> __m512i {
    // SAFETY: register-only.
    unsafe {
        let order = _mm_set_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
        _mm512_shuffle_epi8(v, splat(order))
    }
}

/// Exchanges the two quadwords of each lane.
///
/// # Safety
///
/// AVX-512F.
#[inline(always)]
unsafe fn swap(v: __m512i) -> __m512i {
    // SAFETY: register-only.
    unsafe { _mm512_shuffle_epi32::<0x4E>(v) }
}

/// # Safety
///
/// AVX-512F.
#[inline(always)]
unsafe fn xor(a: __m512i, b: __m512i) -> __m512i {
    // SAFETY: register-only.
    unsafe { _mm512_xor_si512(a, b) }
}

/// `a ^ b ^ c` (one instruction).
///
/// # Safety
///
/// AVX-512F.
#[inline(always)]
unsafe fn xor3(a: __m512i, b: __m512i, c: __m512i) -> __m512i {
    // SAFETY: register-only.
    unsafe { _mm512_ternarylogic_epi64::<0x96>(a, b, c) }
}

/// A mask of the first `n` bytes of a vector; all of them if `n >= 64`
/// (`n < 256`).
///
/// # Safety
///
/// BMI2.
#[inline(always)]
unsafe fn first_bytes(n: usize) -> __mmask64 {
    debug_assert!(n < 256);
    // SAFETY: register-only. BZHI looks at the low 8 bits of the index and
    // leaves its operand as it is from 64 on.
    unsafe { _bzhi_u64(!0, n as u32) }
}

/// Loads the first `n` bytes at `p`, `n <= 64`, of associated data, followed by
/// zeroes.
///
/// A header of 16 or 24 bytes, as wavey-rt has them, is loaded eight bytes at a
/// time: the masked load would wait if the caller has only just written it, with
/// more than one store ([`Backend::x_load_header`]). An empty slice need not point
/// to memory, and a load of which the mask takes nothing would still look for the
/// page: hundreds of cycles if there is none.
///
/// # Safety
///
/// AVX-512F, AVX-512BW, BMI2; `p` valid for reads of `n` bytes.
#[inline(always)]
unsafe fn load_header(p: *const u8, n: usize) -> __m512i {
    debug_assert!(n <= BYTES);
    // SAFETY: 24 or 16 bytes from `p` if `n` is that; the mask covers `n` bytes
    // and nothing else.
    unsafe {
        match n {
            24 => _mm512_zextsi256_si512(_mm256_inserti128_si256::<1>(
                _mm256_zextsi128_si256(load_halves(p)),
                _mm_loadl_epi64(p.add(16).cast()),
            )),
            16 => _mm512_zextsi128_si512(load_halves(p)),
            0 => _mm512_setzero_si512(),
            _ => _mm512_maskz_loadu_epi8(first_bytes(n), p.cast()),
        }
    }
}

/// Loads `V` vectors.
///
/// # Safety
///
/// AVX-512F; `p` valid for reads of `64 * V` bytes.
#[inline(always)]
unsafe fn load<const V: usize>(p: *const u8) -> [__m512i; V] {
    // SAFETY: vector `j < V` is at `64 * j`.
    unsafe {
        let mut v = [_mm512_setzero_si512(); V];
        for (j, v) in v.iter_mut().enumerate() {
            *v = _mm512_loadu_si512(p.add(BYTES * j).cast());
        }
        v
    }
}

/// Stores `V` vectors.
///
/// # Safety
///
/// AVX-512F; `p` valid for writes of `64 * V` bytes.
#[inline(always)]
unsafe fn store<const V: usize>(p: *mut u8, v: &[__m512i; V]) {
    // SAFETY: vector `j < V` is at `64 * j`.
    unsafe {
        for (j, v) in v.iter().enumerate() {
            _mm512_storeu_si512(p.add(BYTES * j).cast(), *v);
        }
    }
}

// ---------------------------------------------------------------------------
// GHASH
// ---------------------------------------------------------------------------

/// `[H^p, H^(p-1), H^(p-2), H^(p-3)]`, `1 <= p <= 16`. Below `H^1` a lane holds
/// other parts of the key: only a zero lane may be multiplied by it.
///
/// # Safety
///
/// AVX-512F.
#[inline(always)]
unsafe fn powers(k: &KeyData, p: usize) -> __m512i {
    debug_assert!((1..=POWERS).contains(&p));
    // SAFETY: 64 bytes from `16 * (POWERS - p)`, at most `16 * (POWERS + 3)`:
    // inside `KeyData` (asserted above), through a pointer to all of it, and
    // all of it is initialised plain data.
    unsafe {
        let table = core::ptr::from_ref(k).cast::<u8>();
        _mm512_loadu_si512(table.add(16 * (POWERS - p)).cast())
    }
}

/// Puts `H^1` into the last lane of `h`.
///
/// # Safety
///
/// AVX-512F.
#[inline(always)]
unsafe fn with_h1(h: __m512i, k: &KeyData) -> __m512i {
    // SAFETY: reads the 16 bytes of the last entry (checked index).
    unsafe { _mm512_inserti32x4::<3>(h, _mm_loadu_si128(k.h[POWERS - 1].as_ptr().cast())) }
}

/// Partial sums of a GHASH group in Karatsuba form, as in `x86.rs`.
#[derive(Clone, Copy)]
struct Sums {
    lo: __m512i,
    mid: __m512i,
    hi: __m512i,
}

impl Sums {
    /// # Safety
    ///
    /// AVX-512F.
    #[inline(always)]
    unsafe fn zero() -> Self {
        // SAFETY: register-only.
        let z = unsafe { _mm512_setzero_si512() };
        Self {
            lo: z,
            mid: z,
            hi: z,
        }
    }

    /// Adds the products of `x`'s lanes with `h`'s; `sums` holds the two limbs
    /// of each of `h`'s lanes XORed together, in the low quadword.
    ///
    /// # Safety
    ///
    /// AVX-512F, VPCLMULQDQ.
    #[inline(always)]
    unsafe fn add(&mut self, x: __m512i, h: __m512i, sums: __m512i) {
        // SAFETY: register-only.
        unsafe {
            let t = xor(x, swap(x));
            self.lo = xor(self.lo, _mm512_clmulepi64_epi128::<0x00>(x, h));
            self.hi = xor(self.hi, _mm512_clmulepi64_epi128::<0x11>(x, h));
            self.mid = xor(self.mid, _mm512_clmulepi64_epi128::<0x00>(t, sums));
        }
    }

    /// Adds the products of `x`'s lanes with `h`'s.
    ///
    /// # Safety
    ///
    /// AVX-512F, VPCLMULQDQ.
    #[inline(always)]
    unsafe fn mul(&mut self, x: __m512i, h: __m512i) {
        // SAFETY: register-only.
        unsafe { self.add(x, h, xor(h, swap(h))) }
    }

    /// Adds the products of all of `x`'s lanes with `H^(4 * m)`,
    /// `1 <= m <= 8`.
    ///
    /// # Safety
    ///
    /// AVX-512F, VPCLMULQDQ.
    #[inline(always)]
    unsafe fn mul_all(&mut self, x: __m512i, k: &KeyData, m: usize) {
        debug_assert!((1..=VECTORS).contains(&m));
        // SAFETY: reads two elements of `hx[0..8]` (`j < 4`) or one entry of
        // `h`, and one element of `hx[8..16]`: see the layout above.
        unsafe {
            let j = VECTORS - m;
            let (h, sum): (*const __m128i, usize) = if j < GROUP {
                (k.hx.as_ptr().add(2 * j).cast(), 2 * j)
            } else {
                let i = j - GROUP;
                (k.h.as_ptr().add(LANES * i).cast(), 2 * i + 1)
            };
            let sums = _mm512_set1_epi64(k.hx[8 + sum] as i64);
            self.add(x, splat(_mm_loadu_si128(h)), sums);
        }
    }

    /// The same sums; see `Backend::x_pin`.
    ///
    /// # Safety
    ///
    /// AVX-512F.
    #[inline(always)]
    unsafe fn pin(self) -> Self {
        // SAFETY: register-only.
        unsafe {
            Self {
                lo: pin_zmm(self.lo),
                mid: pin_zmm(self.mid),
                hi: pin_zmm(self.hi),
            }
        }
    }

    /// Montgomery reduction (see `gcm.rs`), each lane by itself.
    ///
    /// # Safety
    ///
    /// AVX-512F, VPCLMULQDQ.
    #[inline(always)]
    unsafe fn reduce(&self) -> __m512i {
        // SAFETY: register-only.
        unsafe {
            let poly = _mm512_set1_epi64(POLY as i64);
            // T = hi * 2^128 ^ mid * 2^64 ^ lo.
            let mid = xor3(self.mid, self.lo, self.hi);
            // Adding `lo.low * P` clears limb 0 (`P = 2^128 + POLY * 2^64 + 1`)
            // and leaves limb 1 of `lo`, `lo.low * POLY` and `lo.low` itself
            // to be added to `mid`; the same again clears limb 1.
            let v = _mm512_clmulepi64_epi128::<0x00>(self.lo, poly);
            let mid = xor3(mid, swap(self.lo), v);
            let w = _mm512_clmulepi64_epi128::<0x00>(mid, poly);
            xor3(self.hi, swap(mid), w)
        }
    }

    /// The reduced sum of the four lanes.
    ///
    /// # Safety
    ///
    /// AVX-512F, VPCLMULQDQ.
    #[inline(always)]
    unsafe fn total(&self) -> __m128i {
        // SAFETY: register-only.
        unsafe {
            // The three extractions do not wait for each other; halving twice
            // would.
            let v = self.reduce();
            let a = _mm512_castsi512_si128(v);
            let b = _mm256_extracti128_si256::<1>(_mm512_castsi512_si256(v));
            let c = _mm512_extracti32x4_epi32::<2>(v);
            let d = _mm512_extracti32x4_epi32::<3>(v);
            _mm_xor_si128(_mm_ternarylogic_epi64::<0x96>(b, c, d), a)
        }
    }
}

/// GHASH of the associated data (zero-padded to whole blocks), in the first
/// lane.
///
/// # Safety
///
/// AVX-512F, AVX-512BW, BMI2, VPCLMULQDQ.
#[inline(always)]
unsafe fn ghash_aad(k: &KeyData, aad: &[u8]) -> __m512i {
    // SAFETY: loads the bytes that are left and nothing else. Lanes past the last
    // block are zero.
    unsafe {
        let (mut p, mut rem) = (aad.as_ptr(), aad.len());
        let mut y = _mm512_setzero_si512();
        // More than one vector is rare: the wire has 24 bytes.
        while rem > 0 {
            let n = rem.min(BYTES);
            let x = reverse(load_header(p, n));
            let mut sums = Sums::zero();
            sums.mul(xor(x, y), powers(k, n.div_ceil(16)));
            y = _mm512_zextsi128_si512(sums.total());
            p = p.add(n);
            rem -= n;
        }
        y
    }
}

/// GHASH of at most 8 whole vectors. The state that comes out is the one of
/// four lanes that the module documentation describes. It stands for a block
/// only together with at least four blocks after it (`H^p` to `H^(p-3)`, all
/// of them powers that exist).
///
/// If `OPEN`, `v` is needed again, for the cipher.
///
/// # Safety
///
/// AVX-512F, AVX-512BW, VPCLMULQDQ; `v.len() <= 8`, a constant once this is
/// inlined.
#[inline(always)]
unsafe fn ghash<const OPEN: bool>(k: &KeyData, y: __m512i, v: &[__m512i]) -> __m512i {
    let mut sums;
    // Written out: the compiler does not unroll a loop with a pin in it.
    macro_rules! add {
        ($($j:literal)*) => {$(
            if $j < v.len() {
                let x = reverse(v[$j]);
                sums.mul_all(if $j == 0 { xor(x, y) } else { x }, k, v.len() - $j);
                if OPEN && $j == GROUP - 1 {
                    // The second half of the powers is loaded, and the AES
                    // rounds begin, after this. With everything at once there
                    // are not enough registers in some builds, and vectors of
                    // the input go to the stack.
                    sums = sums.pin();
                }
            }
        )*};
    }
    // SAFETY: register-only apart from the key.
    unsafe {
        sums = Sums::zero();
        add!(0 1 2 3 4 5 6 7);
        sums.reduce()
    }
}

// ---------------------------------------------------------------------------
// AES
// ---------------------------------------------------------------------------

/// Round key `r` in every lane.
///
/// # Safety
///
/// AVX-512F.
#[inline(always)]
unsafe fn round_key(k: &KeyData, r: usize) -> __m512i {
    // SAFETY: reads the 16 bytes of round key `r` (checked index).
    unsafe { splat(_mm_loadu_si128(k.rk[r].as_ptr().cast())) }
}

/// AES rounds `FROM..TO` of all states.
///
/// # Safety
///
/// AVX-512F, VAES.
#[inline(always)]
unsafe fn rounds<const V: usize>(k: &KeyData, s: &mut [__m512i; V], from: usize, to: usize) {
    // SAFETY: register-only apart from the round keys.
    unsafe {
        for r in from..to {
            let rk = round_key(k, r);
            for v in s.iter_mut() {
                *v = _mm512_aesenc_epi128(*v, rk);
            }
        }
    }
}

/// The last round and the XOR with `data`. AESENCLAST ends with AddRoundKey,
/// so handing it `key14 ^ data` yields `data ^ AES(block)`.
///
/// # Safety
///
/// AVX-512F, VAES.
#[inline(always)]
unsafe fn last_round<const V: usize>(k: &KeyData, s: &mut [__m512i; V], data: &[__m512i; V]) {
    // SAFETY: register-only apart from the round key.
    unsafe {
        let k14 = round_key(k, 14);
        for (v, d) in s.iter_mut().zip(data) {
            *v = _mm512_aesenclast_epi128(*v, xor(k14, *d));
        }
    }
}

/// The next `4 * V` counter blocks. `c` is the next block with its 16 bytes
/// reversed: PADDD adds to the low doubleword of each lane only (the others get
/// zero), so the counter wraps modulo 2^32 as GCM's inc32 does and never carries
/// into the nonce.
///
/// # Safety
///
/// AVX-512F, AVX-512BW.
#[inline(always)]
unsafe fn counters<const V: usize>(c: &mut __m128i) -> [__m512i; V] {
    // SAFETY: register-only.
    unsafe {
        let mut s = [splat(*c); V];
        for (j, v) in s.iter_mut().enumerate() {
            let i = (LANES * j) as i32;
            let n = _mm512_set_epi32(0, 0, 0, i + 3, 0, 0, 0, i + 2, 0, 0, 0, i + 1, 0, 0, 0, i);
            *v = reverse(_mm512_add_epi32(*v, n));
        }
        *c = _mm_add_epi32(*c, _mm_cvtsi32_si128((LANES * V) as i32));
        s
    }
}

/// Adds round key 0.
///
/// # Safety
///
/// AVX-512F.
#[inline(always)]
unsafe fn first_key<const V: usize>(k: &KeyData, s: &mut [__m512i; V]) {
    // SAFETY: register-only apart from the round key.
    unsafe {
        let k0 = round_key(k, 0);
        for v in s.iter_mut() {
            *v = xor(*v, k0);
        }
    }
}

/// Counter mode over `V` vectors.
///
/// # Safety
///
/// AVX-512F, AVX-512BW, VAES.
#[inline(always)]
unsafe fn crypt<const V: usize>(k: &KeyData, c: &mut __m128i, data: &[__m512i; V]) -> [__m512i; V] {
    // SAFETY: register-only apart from the key.
    unsafe {
        let mut s = counters(c);
        first_key(k, &mut s);
        rounds(k, &mut s, 1, 14);
        last_round(k, &mut s, data);
        s
    }
}

// ---------------------------------------------------------------------------
// The pass over a message
// ---------------------------------------------------------------------------

with_features! {
    /// The GHASH half of [`last_vectors`]: takes its vectors as `hashed`, the
    /// ciphertext with zeroes after it, and returns the hash. Not
    /// `#[inline(always)]`: the compiler inlines it by itself, and forcing it to
    /// made the code for 500 bytes and more longer.
    ///
    /// # Safety
    ///
    /// All of the kernel's features; `V`, `n`, `y` and `sums` as in
    /// `last_vectors`.
    #[inline]
    unsafe fn last_hash<const V: usize, const OPEN: bool, const WHOLE: bool>(
        k: &KeyData,
        hashed: &[__m512i; V],
        mut y: __m512i,
        mut sums: Sums,
        lengths: __m128i,
        n: usize,
    ) -> __m128i {
        // SAFETY: register-only apart from the key. Vectors before the last four
        // are a group of their own. Vector `j` of the others starts
        // `n + 1 - 4 * j` blocks before the end, at most 16 and at least
        // `n % 4 + 1`. The lanes past `H^1` meet blocks after the data, which are
        // zero.
        unsafe {
            let first = V.saturating_sub(GROUP);
            if V > GROUP {
                y = ghash::<OPEN>(k, y, &hashed[..first]);
            }
            for (j, v) in hashed.iter().enumerate() {
                if j < first {
                    continue;
                }
                let mut x = reverse(*v);
                let mut h = powers(k, n + 1 - LANES * j);
                if WHOLE {
                    // Not `is_multiple_of`: its copy out of line divides.
                    if j + 1 == V && n & (LANES - 1) == 0 {
                        break;
                    }
                } else {
                    if j == first {
                        x = xor(x, y);
                    }
                    if j + 1 == V {
                        x = _mm512_inserti32x4::<3>(x, lengths);
                        h = with_h1(h, k);
                    }
                }
                sums.mul(x, h);
            }
            sums.total()
        }
    }
}

/// The end of a message, or all of it (`WHOLE`): `rem` bytes, which are
/// `n = rem.div_ceil(16)` blocks, with the tag's counter block and, unless
/// `WHOLE`, the block of lengths. Returns the tag.
///
/// The `V = n / 4 + 1` vectors hold the data from the first byte on, and the
/// tag's counter block in the last lane of the last vector. That lane is free
/// because the last vector has only `n % 4` data blocks.
///
/// `s` are the counter blocks. If `WHOLE`, round key 0 has been added to them,
/// and `sums` has the products of the associated data and of the lengths;
/// otherwise `sums` is empty and `y` is the GHASH state.
///
/// # Safety
///
/// All of the kernel's features; `V == n / 4 + 1 <= 9`, and `V <= 4` if
/// `WHOLE`; `src` valid for reads and `dst` for writes of `rem` bytes,
/// identical or disjoint.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn last_vectors<const V: usize, const OPEN: bool, const WHOLE: bool>(
    k: &KeyData,
    mut s: [__m512i; V],
    y: __m512i,
    sums: Sums,
    lengths: __m128i,
    src: *const u8,
    dst: *mut u8,
    rem: usize,
) -> __m128i {
    let n = rem.div_ceil(16);
    debug_assert!(V == n / LANES + 1 && V <= if WHOLE { GROUP } else { VECTORS + 1 });
    // SAFETY: vectors before the last two are whole, because the last two hold
    // more than 48 bytes together if `V >= 2`. The masks of the last two leave
    // out every byte from `rem` on, and masked loads and stores do not access
    // what is left out; the pointers are made with `wrapping_add` because the
    // last vector may start up to 15 bytes after `rem`. All loads come before
    // the first store. Of an empty message, which need not point to memory, there
    // is neither: the masks would keep them from a fault, but not from the
    // hundreds of cycles it takes to find that there is no page.
    unsafe {
        let last_at = BYTES * (V - 1);
        let last_mask = first_bytes(rem.saturating_sub(last_at));
        // Not used if `V == 1`.
        let prev_mask = first_bytes(rem + BYTES - last_at);
        let empty = V == 1 && rem == 0;

        let mut data = [_mm512_setzero_si512(); V];
        for (j, d) in data.iter_mut().enumerate() {
            let p = src.wrapping_add(BYTES * j);
            *d = if empty {
                _mm512_setzero_si512()
            } else if j + 1 == V {
                _mm512_maskz_loadu_epi8(last_mask, p.cast())
            } else if j + 2 == V {
                _mm512_maskz_loadu_epi8(prev_mask, p.cast())
            } else {
                _mm512_loadu_si512(p.cast())
            };
        }

        let mut tag = _mm_setzero_si128();
        if OPEN {
            tag = last_hash::<V, OPEN, WHOLE>(k, &data, y, sums, lengths, n);
            if V > GROUP {
                // First the hash and then the cipher. For both at once there are
                // not enough registers; and until here there is no AES state,
                // only counter blocks, which are public.
                tag = Generic::x_pin(tag);
            }
        }
        if !WHOLE {
            first_key(k, &mut s);
        }
        rounds(k, &mut s, 1, 14);
        last_round(k, &mut s, &data);
        let mask = _mm512_extracti32x4_epi32::<3>(s[V - 1]);
        for (j, v) in s.iter_mut().enumerate() {
            let p = dst.wrapping_add(BYTES * j);
            if j + 2 < V {
                _mm512_storeu_si512(p.cast(), *v);
            } else {
                let m = if j + 1 == V { last_mask } else { prev_mask };
                if !empty {
                    _mm512_mask_storeu_epi8(p.cast(), m, *v);
                }
                // GHASH pads the ciphertext with zeroes.
                *v = _mm512_maskz_mov_epi8(m, *v);
            }
        }
        if !OPEN {
            tag = last_hash::<V, OPEN, WHOLE>(k, &s, y, sums, lengths, n);
        }
        _mm_xor_si128(Generic::x_from_ghash(tag), mask)
    }
}

/// A message that is one GHASH group: `a` blocks of associated data and `n`
/// blocks of payload, `a <= 3` and `V = n / 4 + 1 <= 4`, `a + n <= 15`.
///
/// # Safety
///
/// As [`pass`], with these limits.
#[inline(always)]
unsafe fn short<const V: usize, const OPEN: bool>(
    k: &KeyData,
    nonce: Nonce,
    aad: &[u8],
    src: *const u8,
    dst: *mut u8,
    len: usize,
) -> __m128i {
    // SAFETY: `aad` is at most 48 bytes. Its first block is `a + n + 1 <= 16` blocks
    // from the end; the fourth lane is free for the lengths, with `H^1`.
    unsafe {
        let (aad_bits, bits) = bit_lengths(aad.len(), len);
        let lengths = Generic::x_from_limbs(aad_bits, bits);
        let blocks = aad.len().div_ceil(16) + len.div_ceil(16) + 1;
        // Without the pin the compiler puts what follows into each branch of
        // `load_header` in some builds (full LTO for Zen 5), and a seal of 160 bytes
        // takes 5 to 8 cycles more.
        let x = pin_zmm(reverse(load_header(aad.as_ptr(), aad.len())));
        let mut sums = Sums::zero();
        sums.mul(
            _mm512_inserti32x4::<3>(x, lengths),
            with_h1(powers(k, blocks), k),
        );

        // The counters are all below 256, so as big-endian numbers they are
        // one byte, the last of the block: no arithmetic, no byte order.
        let k0 = round_key(k, 0);
        let nonce = _mm512_mask_set1_epi64(
            _mm512_set1_epi64(nonce.0 as i64),
            0b1010_1010,
            i64::from(nonce.1),
        );
        let mut s = [nonce; V];
        for (j, v) in s.iter_mut().enumerate() {
            // The data uses 2, 3, ..; the tag 1.
            let c = |lane: usize| {
                let tag = j + 1 == V && lane + 1 == LANES;
                (if tag { 1 } else { 2 + LANES * j + lane } as i64) << 56
            };
            let c = _mm512_set_epi64(c(3), 0, c(2), 0, c(1), 0, c(0), 0);
            *v = xor3(*v, c, k0);
        }
        let y = _mm512_setzero_si512();
        last_vectors::<V, OPEN, true>(k, s, y, sums, lengths, src, dst, len)
    }
}

/// The end of a longer message, [`last_vectors`] after `V` vectors of counter
/// blocks from `c`, with the tag's counter block `j0` in the last lane.
///
/// # Safety
///
/// As `last_vectors`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn last<const V: usize, const OPEN: bool>(
    k: &KeyData,
    mut c: __m128i,
    j0: __m128i,
    y: __m512i,
    lengths: __m128i,
    src: *const u8,
    dst: *mut u8,
    rem: usize,
) -> __m128i {
    // SAFETY: the caller's contract.
    unsafe {
        let mut s = counters::<V>(&mut c);
        s[V - 1] = _mm512_inserti32x4::<3>(s[V - 1], j0);
        last_vectors::<V, OPEN, false>(k, s, y, Sums::zero(), lengths, src, dst, rem)
    }
}

/// Seals or opens `len` bytes from `src` to `dst` in one pass and returns the
/// tag over `aad` and the ciphertext. `src == dst` is allowed.
///
/// # Safety
///
/// As `gcm::seal`: this kernel's CPU features; `src` valid for reads and `dst`
/// for writes of `len` bytes, identical or disjoint; the length limits.
#[inline(always)]
unsafe fn pass<const OPEN: bool>(
    k: &KeyData,
    nonce: Nonce,
    aad: &[u8],
    src: *const u8,
    dst: *mut u8,
    len: usize,
) -> __m128i {
    // SAFETY: features and buffer validity are the caller's contract. The
    // chunk loop takes 512 bytes while more than 560 remain, and `last` gets
    // at most 560, 35 blocks; each arm has the `V` of its block count. Every
    // step reads its input before it writes its output, so an in-place open
    // hashes and decrypts only original ciphertext.
    unsafe {
        let (a, n) = (aad.len().div_ceil(16), len.div_ceil(16));
        if a < LANES && a + n < POWERS {
            return match n / LANES {
                0 => short::<1, OPEN>(k, nonce, aad, src, dst, len),
                1 => short::<2, OPEN>(k, nonce, aad, src, dst, len),
                2 => short::<3, OPEN>(k, nonce, aad, src, dst, len),
                _ => short::<4, OPEN>(k, nonce, aad, src, dst, len),
            };
        }

        // The pins below keep the loads of the key on their side.
        let k = fresh(k);
        let (mut src, mut dst, mut rem) = (src, dst, len);
        let mut c = Generic::ctr_init(nonce);
        let [j0] = Generic::x_ctrs::<1>(&mut c);
        let (aad_bits, bits) = bit_lengths(aad.len(), len);
        let lengths = Generic::x_from_limbs(aad_bits, bits);

        let mut y = ghash_aad(k, aad);
        while rem > LAST {
            let data = load::<VECTORS>(src);
            if OPEN {
                y = ghash::<OPEN>(k, y, &data);
            }
            let out = crypt(k, &mut c, &data);
            store(dst, &out);
            if !OPEN {
                y = pin_zmm(ghash::<OPEN>(k, y, &out));
            }
            src = src.add(CHUNK);
            dst = dst.add(CHUNK);
            rem -= CHUNK;
        }
        match rem.div_ceil(16) / LANES {
            0 => last::<1, OPEN>(k, c, j0, y, lengths, src, dst, rem),
            1 => last::<2, OPEN>(k, c, j0, y, lengths, src, dst, rem),
            2 => last::<3, OPEN>(k, c, j0, y, lengths, src, dst, rem),
            3 => last::<4, OPEN>(k, c, j0, y, lengths, src, dst, rem),
            4 => last::<5, OPEN>(k, c, j0, y, lengths, src, dst, rem),
            5 => last::<6, OPEN>(k, c, j0, y, lengths, src, dst, rem),
            6 => last::<7, OPEN>(k, c, j0, y, lengths, src, dst, rem),
            7 => last::<8, OPEN>(k, c, j0, y, lengths, src, dst, rem),
            _ => last::<9, OPEN>(k, c, j0, y, lengths, src, dst, rem),
        }
    }
}

// ---------------------------------------------------------------------------
// Key setup and entry points
// ---------------------------------------------------------------------------

/// The reduced product of the entries in each lane of `a` and of `b`.
///
/// # Safety
///
/// AVX-512F, VPCLMULQDQ.
#[inline(always)]
unsafe fn product(a: __m512i, b: __m512i) -> __m512i {
    // SAFETY: register-only.
    unsafe {
        let mut sums = Sums::zero();
        sums.mul(a, b);
        sums.reduce()
    }
}

/// The lowest lane of `v` in every lane.
///
/// # Safety
///
/// AVX-512F.
#[inline(always)]
unsafe fn first(v: __m512i) -> __m512i {
    // SAFETY: register-only.
    unsafe { _mm512_shuffle_i32x4::<0>(v, v) }
}

/// Fills the tables with the powers of `H` from `one`, the entry of `H` itself: two
/// products of two lanes for `H^2` to `H^4`, three of four lanes for `H^5` to `H^16`
/// and one for `H^20` to `H^32`.
///
/// # Safety
///
/// All of the kernel's features.
#[inline(always)]
unsafe fn powers_of_h(k: &mut KeyData, one: __m128i) {
    // SAFETY: writes the 256 bytes of `h` and the 128 bytes of `hx`.
    unsafe {
        // The product of two entries is the entry of the summed exponent.
        let two = square(one, _mm_set_epi64x(0, POLY as i64));
        // The highest power in the lowest lane, as in the table.
        let p2 = _mm512_inserti32x4::<1>(_mm512_castsi128_si512(two), one);
        let p4 = _mm512_shuffle_i64x2::<0b01_00_01_00>(product(p2, splat(two)), p2);
        let four = first(p4);
        let p8 = product(p4, four);
        let eight = first(p8);
        let p12 = product(p4, eight);
        let p16 = product(p8, eight);
        store(k.h.as_mut_ptr().cast(), &[p16, p12, p8, p4]);
        // `[H^16, H^12, H^8, H^4]`.
        let near = _mm512_shuffle_i64x2::<0b10_00_10_00>(
            _mm512_shuffle_i64x2::<0>(p16, p12),
            _mm512_shuffle_i64x2::<0>(p8, p4),
        );
        let far = product(near, first(p16));
        let limbs = _mm512_unpacklo_epi64(xor(far, swap(far)), xor(near, swap(near)));
        store(k.hx.as_mut_ptr().cast(), &[far, limbs]);
    }
}

/// Test support: appends the keystream of [`last`] for the most blocks that
/// `V` vectors take, and advances `c` past them.
///
/// # Safety
///
/// All of the kernel's features.
#[cfg(test)]
#[inline(always)]
unsafe fn end_keystream<const V: usize>(
    k: &KeyData,
    c: &mut __m128i,
    j0: __m128i,
    got: &mut Vec<[u8; 16]>,
) {
    let n = LANES * V - 1;
    let mut out = vec![[0u8; 16]; n];
    let p = out.as_mut_ptr().cast::<u8>();
    // SAFETY: `out` is `16 * n` bytes, and `V` is the one of `n` blocks.
    unsafe {
        let (y, lengths) = (_mm512_setzero_si512(), _mm_setzero_si128());
        let _ = last::<V, false>(k, *c, j0, y, lengths, p, p, 16 * n);
        for _ in 0..n {
            let _ = Generic::x_ctrs::<1>(c);
        }
    }
    got.append(&mut out);
}

/// This kernel's entry for the table of kernels.
pub(crate) static KERNEL: Imp = Imp {
    name: "vaes-vpclmulqdq-avx512",
    automatic: || super::measured_with_avx512(super::processor()),
    supported: || {
        use std::arch::is_x86_feature_detected as has;
        has!("sse2")
            && has!("ssse3")
            && has!("sse4.1")
            && has!("aes")
            && has!("pclmulqdq")
            && has!("avx")
            && has!("avx2")
            && has!("bmi2")
            && has!("avx512f")
            && has!("avx512bw")
            && has!("avx512vl")
            && has!("vaes")
            && has!("vpclmulqdq")
    },
    ops: Ops {
        setup,
        used: size_of::<KeyData>(),
        seal,
        open,
        #[cfg(test)]
        keystream,
    },
};

/// `setup_here`, and nothing of it left on the stack.
///
/// # Safety
///
/// As `setup_here`.
unsafe fn setup(store: *mut Store, key: &[u8; 32]) {
    secret_bytes::with_clean_stack::<{ super::SETUP_STACK }, _>(|| {
        // SAFETY: the caller's contract.
        unsafe { setup_here(store, key) }
    });
}

// The entry points, as the `kernel!` macro makes them for the other kernels.
with_features! {
    /// # Safety
    ///
    /// The CPU must support this kernel's features; `store` is valid for writes
    /// of a whole `Store` and holds zeroes.
    unsafe fn setup_here(store: *mut Store, key: &[u8; 32]) {
        // SAFETY: the features are enabled here and present per the caller's
        // contract; all zeroes is a valid `KeyData`, and the store is the
        // caller's alone.
        unsafe {
            let k = &mut *store.cast::<KeyData>();
            let one = gcm::keys_and_first_power::<Generic>(k, key);
            powers_of_h(k, one);
        }
    }

    /// # Safety
    ///
    /// As `gcm::seal`, on a CPU with this kernel's features, with a `store` set
    /// up by this kernel.
    unsafe fn seal(
        store: &Store,
        nonce: Nonce,
        aad: &[u8],
        src: *const u8,
        dst: *mut u8,
        len: usize,
    ) -> [u8; 16] {
        let mut tag = [0u8; 16];
        // SAFETY: forwarded contract; `tag` is 16 writable bytes; `fast` is the
        // field that `setup` made.
        unsafe {
            let t = pass::<false>(&store.fast, nonce, aad, src, dst, len);
            Generic::x_store(tag.as_mut_ptr(), t);
        }
        tag
    }

    /// # Safety
    ///
    /// As `gcm::open`, on a CPU with this kernel's features, with a `store` set
    /// up by this kernel.
    unsafe fn open(
        store: &Store,
        nonce: Nonce,
        aad: &[u8],
        src: *const u8,
        dst: *mut u8,
        len: usize,
        tag: &[u8; 16],
    ) -> bool {
        let mut expected = [0u8; 16];
        // SAFETY: forwarded contract; `expected` is 16 writable bytes; `fast` is
        // the field that `setup` made.
        unsafe {
            let k = &store.fast;
            let t = pass::<true>(k, nonce, aad, src, dst, len);
            Generic::x_store(expected.as_mut_ptr(), t);
            gcm::conclude_open::<Generic>(k, nonce, src, dst, len, &expected, tag)
        }
    }

    /// Test support, as in the `kernel!` macro: the keystream that this
    /// kernel's own steps make from there (the end of a message in one to
    /// nine vectors, then a chunk), and `AES_K` of the blocks in `want`.
    ///
    /// # Safety
    ///
    /// The CPU must support this kernel's features.
    #[cfg(test)]
    unsafe fn keystream(
        key: &Store,
        nonce: Nonce,
        singles: usize,
        eights: u64,
        want: &mut Vec<[u8; 16]>,
    ) -> Vec<[u8; 16]> {
        let mut got = Vec::new();
        // SAFETY: the features are enabled here and present per the
        // caller's contract; `out` has room for what each step writes.
        unsafe {
            let k = &key.fast;
            let mut c = Generic::ctr_init(nonce);
            let [j0] = Generic::x_ctrs::<1>(&mut c);
            for _ in 0..singles {
                let _ = Generic::x_ctrs::<1>(&mut c);
            }
            for _ in 0..eights {
                let _ = Generic::x_ctrs::<8>(&mut c);
            }
            end_keystream::<1>(k, &mut c, j0, &mut got);
            end_keystream::<2>(k, &mut c, j0, &mut got);
            end_keystream::<3>(k, &mut c, j0, &mut got);
            end_keystream::<4>(k, &mut c, j0, &mut got);
            end_keystream::<5>(k, &mut c, j0, &mut got);
            end_keystream::<6>(k, &mut c, j0, &mut got);
            end_keystream::<7>(k, &mut c, j0, &mut got);
            end_keystream::<8>(k, &mut c, j0, &mut got);
            end_keystream::<9>(k, &mut c, j0, &mut got);
            let mut out = [[0u8; 16]; LANES * VECTORS];
            let zero = [_mm512_setzero_si512(); VECTORS];
            store(out.as_mut_ptr().cast(), &crypt(k, &mut c, &zero));
            got.extend_from_slice(&out);
            want.truncate(got.len());
            gcm::encrypt_blocks::<Generic>(k, want);
        }
        got
    }
}
