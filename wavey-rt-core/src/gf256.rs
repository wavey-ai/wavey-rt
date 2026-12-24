//! SIMD-accelerated arithmetic over `GF(2^8)` (primitive polynomial `0x11D`:
//! `x^8 + x^4 + x^3 + x^2 + 1`, generator `0x02`).
//!
//! One generic kernel (`dst (= | ^=) sum_j c_j * src_j`, up to four sources
//! per pass over `dst`) is instantiated for every instruction set:
//! - aarch64 NEON: split-nibble `tbl` lookups, 32 bytes per iteration, four
//!   sources in one pass;
//! - x86 SSSE3 / AVX2: split-nibble `pshufb` / `vpshufb`, 32 / 64 bytes per
//!   iteration, four sources in one pass;
//! - a branchless split-nibble scalar fallback everywhere else.
//!
//! The implementation ([`Level`]) is detected once and cached. The window
//! entry points [`mul_sum_copy`], [`mul_sum_add`] and [`mul_add_16_sum`]
//! dispatch once per repair symbol instead of once per kernel call; all
//! levels are bit-identical.
//!
//! `std::simd` was evaluated for these kernels and not adopted: with the
//! prebuilt standard library `Simd::swizzle_dyn` compiles to a per-byte
//! extract/insert loop on x86-64 (its `pshufb` path is selected by `cfg` when
//! `core` is built, not by the caller's target features), and its 32-lane form
//! is 20-30% slower than the 16-lane intrinsics on Apple M4.

use std::sync::atomic::{AtomicU8, Ordering};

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

/// Split-nibble product tables: row `c` holds `c * n` for the 16 low-nibble
/// values `n` in bytes `0..16` and `c * (n << 4)` in bytes `16..32`, so one
/// coefficient's two lookup tables share a single cache line.
const fn build_nibble_tables() -> [[u8; 32]; 256] {
    let mut t = [[0u8; 32]; 256];
    let mut c = 0usize;
    while c < 256 {
        let mut n = 0usize;
        while n < 16 {
            t[c][n] = mul(c as u8, n as u8);
            t[c][16 + n] = mul(c as u8, (n as u8) << 4);
            n += 1;
        }
        c += 1;
    }
    t
}

#[repr(C, align(64))]
struct NibbleTables([[u8; 32]; 256]);
static NIB: NibbleTables = NibbleTables(build_nibble_tables());

#[inline(always)]
fn nib(c: u8) -> &'static [u8; 32] {
    &NIB.0[c as usize]
}

// ---------------------------------------------------------------------------
// Implementation levels and one-time runtime detection
// ---------------------------------------------------------------------------

/// A kernel implementation. Every level computes byte-identical results; they
/// differ only in speed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
#[non_exhaustive]
pub enum Level {
    /// Portable split-nibble table code, one byte at a time.
    Scalar = 1,
    /// aarch64 NEON `tbl` kernels (baseline on every aarch64 target).
    Neon = 2,
    /// x86 SSSE3 `pshufb` kernels, 16 bytes per vector.
    Ssse3 = 3,
    /// x86 AVX2 `vpshufb` kernels, 32 bytes per vector.
    Avx2 = 4,
}

impl Level {
    /// Every level, slowest first.
    pub const ALL: [Level; 4] = [Level::Scalar, Level::Neon, Level::Ssse3, Level::Avx2];

    /// Lower-case name, as accepted by [`Level::from_name`] and the
    /// `WAVEY_RT_GF256` environment variable.
    pub const fn name(self) -> &'static str {
        match self {
            Level::Scalar => "scalar",
            Level::Neon => "neon",
            Level::Ssse3 => "ssse3",
            Level::Avx2 => "avx2",
        }
    }

    /// Parses a name produced by [`Level::name`].
    pub fn from_name(name: &str) -> Option<Level> {
        Level::ALL.into_iter().find(|l| l.name() == name)
    }

    /// Whether this CPU (and operating system) can run the level.
    pub fn is_supported(self) -> bool {
        match self {
            Level::Scalar => true,
            Level::Neon => cfg!(target_arch = "aarch64"),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::Ssse3 => std::arch::is_x86_feature_detected!("ssse3"),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::Avx2 => std::arch::is_x86_feature_detected!("avx2"),
            #[allow(unreachable_patterns)]
            _ => false,
        }
    }

    #[inline(always)]
    fn from_u8(v: u8) -> Level {
        match v {
            2 => Level::Neon,
            3 => Level::Ssse3,
            4 => Level::Avx2,
            _ => Level::Scalar,
        }
    }
}

/// The levels this CPU supports, slowest first.
pub fn supported_levels() -> impl Iterator<Item = Level> {
    Level::ALL.into_iter().filter(|l| l.is_supported())
}

/// The level chosen for this CPU when nothing overrides it: the fastest
/// supported one that also passes [`self_test`].
pub fn detect() -> Level {
    [Level::Avx2, Level::Ssse3, Level::Neon]
        .into_iter()
        .find(|&l| l.is_supported() && self_test(l))
        .unwrap_or(Level::Scalar)
}

/// Runs `level`'s kernels against the scalar ones on a small fixed workload
/// (every coefficient, every kernel shape, vector and scalar tails) and
/// reports whether all bytes agree. Returns `false` for unsupported levels.
///
/// This is the guard that lets a level be selected on hardware it was never
/// run on before: a level that disagrees with the scalar code on this CPU is
/// never activated. Takes a few microseconds; called once per level change.
#[cold]
pub fn self_test(level: Level) -> bool {
    if !level.is_supported() {
        return false;
    }
    if level == Level::Scalar {
        return true;
    }
    const N: usize = 9;
    const LEN: usize = 203;
    let mut src = [[0u8; LEN]; N];
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    for row in src.iter_mut() {
        for b in row.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x >> 32) as u8;
        }
    }
    let coeffs: [u8; N] = [2, 3, 29, 76, 142, 173, 200, 254, 255];
    let mut ok = true;
    // SAFETY (every block below): `level` is supported (checked above) and
    // `Level::Scalar` always is.
    // Windows of nine sources (a full batch plus a remainder at every level).
    // 203 bytes ends in an 11-byte vector tail, 150 in a 16-byte step and a
    // 6-byte scalar tail, 7 is scalar only; the ragged case adds a staircase.
    for len in [LEN, 150, 7] {
        let full: [&[u8]; N] = std::array::from_fn(|k| &src[k][..len]);
        let ragged: [&[u8]; N] = std::array::from_fn(|k| &src[k][..len - (k * len) / 16]);
        for srcs in [full, ragged] {
            let (mut a, mut b) = ([0x5Au8; LEN], [0x5Au8; LEN]);
            unsafe {
                mul_sum_add_lv(level, &mut a[..len], &srcs, &coeffs);
                mul_sum_add_lv(Level::Scalar, &mut b[..len], &srcs, &coeffs);
            }
            ok &= a == b;
            unsafe {
                mul_sum_copy_lv(level, &mut a[..len], &srcs, &coeffs);
                mul_sum_copy_lv(Level::Scalar, &mut b[..len], &srcs, &coeffs);
            }
            ok &= a == b;
        }
    }
    // Every coefficient through the single-source and in-place kernels and
    // the 16-byte prefix kernel.
    let (mut a, mut b) = ([0xA5u8; LEN], [0xA5u8; LEN]);
    let (mut pa, mut pb) = ([0u8; 16], [0u8; 16]);
    let block: [u8; 16] = std::array::from_fn(|i| src[1][i]);
    for c in 0..=255u8 {
        unsafe {
            mul_add_lv(level, &mut a, &src[0], c);
            mul_add_lv(Level::Scalar, &mut b, &src[0], c);
            mul_assign_lv(level, &mut a[..90], c | 1);
            mul_assign_lv(Level::Scalar, &mut b[..90], c | 1);
            mul_add_16_sum_lv(level, &mut pa, std::iter::once((c, block)));
            mul_add_16_sum_lv(Level::Scalar, &mut pb, std::iter::once((c, block)));
        }
    }
    ok &= a == b && pa == pb;
    unsafe {
        mul_add_4_lv(level, &mut a, [&src[1], &src[2], &src[3], &src[4]], [7, 131, 1, 254]);
        mul_add_4_lv(Level::Scalar, &mut b, [&src[1], &src[2], &src[3], &src[4]], [7, 131, 1, 254]);
    }
    ok &= a == b;
    unsafe {
        mul_copy_4_lv(level, &mut a, [&src[5], &src[6], &src[7], &src[8]], [9, 0, 77, 213]);
        mul_copy_4_lv(Level::Scalar, &mut b, [&src[5], &src[6], &src[7], &src[8]], [9, 0, 77, 213]);
    }
    ok && a == b
}

/// Active level; `0` until the first use.
static LEVEL: AtomicU8 = AtomicU8::new(0);

#[cold]
#[inline(never)]
fn init_level() -> Level {
    // Operator / test override, read once. Unknown names, and levels this CPU
    // cannot run correctly, are ignored.
    let forced = std::env::var("WAVEY_RT_GF256")
        .ok()
        .and_then(|name| Level::from_name(name.trim()))
        .filter(|&l| self_test(l));
    let lv = forced.unwrap_or_else(detect);
    // A concurrent `set_level` wins over auto-detection.
    match LEVEL.compare_exchange(0, lv as u8, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => lv,
        Err(cur) => Level::from_u8(cur),
    }
}

/// The level every kernel in this module currently dispatches to.
///
/// Chosen once on first use and cached: the `WAVEY_RT_GF256` environment
/// variable if it names a [`Level`] that works on this CPU, otherwise
/// [`detect`]. Each call afterwards is one relaxed atomic load.
#[inline(always)]
pub fn level() -> Level {
    let v = LEVEL.load(Ordering::Relaxed);
    if v == 0 {
        return init_level();
    }
    Level::from_u8(v)
}

/// Forces the level used from now on by every thread. Returns `false`, and
/// changes nothing, if this CPU does not support `level` or the level fails
/// [`self_test`] on it.
///
/// Safe to call at any time: all levels produce identical bytes.
pub fn set_level(level: Level) -> bool {
    if !self_test(level) {
        return false;
    }
    LEVEL.store(level as u8, Ordering::Relaxed);
    true
}

// ---------------------------------------------------------------------------
// Scalar reference kernels
// ---------------------------------------------------------------------------

#[inline]
fn mul_copy_scalar(dst: &mut [u8], src: &[u8], coeff: u8) {
    let t = nib(coeff);
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = t[(s & 0x0F) as usize] ^ t[16 + (s >> 4) as usize];
    }
}

#[inline]
fn mul_add_scalar(dst: &mut [u8], src: &[u8], coeff: u8) {
    let t = nib(coeff);
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d ^= t[(s & 0x0F) as usize] ^ t[16 + (s >> 4) as usize];
    }
}

#[inline]
fn mul_assign_scalar(dst: &mut [u8], coeff: u8) {
    let t = nib(coeff);
    for d in dst.iter_mut() {
        let s = *d;
        *d = t[(s & 0x0F) as usize] ^ t[16 + (s >> 4) as usize];
    }
}

// ---------------------------------------------------------------------------
// Generic vector kernels
// ---------------------------------------------------------------------------

/// One SIMD flavour: how to load, store, combine and multiply byte vectors.
///
/// Every method is `#[inline(always)]` and is only ever instantiated inside a
/// `#[target_feature]` function of the matching level, which is what makes the
/// intrinsic calls sound and lets them inline.
trait Backend {
    /// A vector of `WIDTH` bytes.
    type V: Copy;
    /// Per-coefficient multiplier state (the two nibble tables).
    type K: Copy;
    const WIDTH: usize;
    /// Sources fused per pass over `dst` (bounded by the register file).
    const BATCH: usize;

    unsafe fn konst(c: u8) -> Self::K;
    unsafe fn load(p: *const u8) -> Self::V;
    unsafe fn store(p: *mut u8, v: Self::V);
    unsafe fn zero() -> Self::V;
    unsafe fn xor(a: Self::V, b: Self::V) -> Self::V;
    unsafe fn and(a: Self::V, b: Self::V) -> Self::V;
    /// `c * v` in every byte lane.
    unsafe fn mul(k: Self::K, v: Self::V) -> Self::V;
    /// Finishes bytes `i..len` (fewer than `2 * WIDTH`) of [`kern`].
    unsafe fn tail<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: &[*const u8; N],
        k: &[Self::K; N],
        c: &[u8; N],
        i: usize,
        len: usize,
    );
}

/// `d ^ sum_j k[j] * s[j][off..off + WIDTH]`.
#[inline(always)]
unsafe fn fold<B: Backend, const N: usize>(
    mut d: B::V,
    s: &[*const u8; N],
    k: &[B::K; N],
    off: usize,
) -> B::V {
    let mut j = 0;
    while j < N {
        d = B::xor(d, B::mul(k[j], B::load(s[j].add(off))));
        j += 1;
    }
    d
}

/// [`fold`] for two adjacent vectors at once, source by source, so each
/// source's loads and lookups stay together in the instruction stream.
#[inline(always)]
unsafe fn fold2<B: Backend, const N: usize>(
    mut d0: B::V,
    mut d1: B::V,
    s: &[*const u8; N],
    k: &[B::K; N],
    off: usize,
) -> (B::V, B::V) {
    let w = B::WIDTH;
    let mut j = 0;
    while j < N {
        d0 = B::xor(d0, B::mul(k[j], B::load(s[j].add(off))));
        d1 = B::xor(d1, B::mul(k[j], B::load(s[j].add(off + w))));
        j += 1;
    }
    (d0, d1)
}

/// The one kernel behind every vector level:
/// `dst[..len] (= | ^=) sum_j c[j] * s[j][..len]` in a single pass over `dst`
/// (`COPY` selects `=`, which never reads `dst`).
///
/// # Safety
/// - `dst` must be valid for writes (and reads unless `COPY`) of `len` bytes
///   and every `s[j]` valid for reads of `len` bytes.
/// - No source may overlap `dst`, except that with `N == 1 && COPY` the source
///   may be exactly `dst` (in-place multiply).
/// - The CPU must support `B`'s instruction set.
#[inline(always)]
unsafe fn kern<B: Backend, const N: usize, const COPY: bool>(
    dst: *mut u8,
    s: [*const u8; N],
    c: [u8; N],
    len: usize,
) {
    let mut k = [B::konst(0); N];
    let mut j = 0;
    while j < N {
        k[j] = B::konst(c[j]);
        j += 1;
    }
    let w = B::WIDTH;
    let mut i = 0usize;
    // A single source leaves the 16-byte backends short of work per
    // iteration: take four vectors at a time.
    // Loop bounds are computed up front so each loop is a plain
    // `add / cmp / jne` on the index (no extra address arithmetic competing
    // with the vector ports).
    let end4 = if N == 1 && w == 16 { len - len % 64 } else { 0 };
    while i < end4 {
        // All four results are computed before the first store, so the
        // in-place form reads every byte before it is overwritten.
        let mut d = [B::zero(); 4];
        let mut u = 0;
        while u < 4 {
            if !COPY {
                d[u] = B::load(dst.add(i + 16 * u));
            }
            d[u] = fold::<B, N>(d[u], &s, &k, i + 16 * u);
            u += 1;
        }
        u = 0;
        while u < 4 {
            B::store(dst.add(i + 16 * u), d[u]);
            u += 1;
        }
        i += 64;
    }
    let end2 = len - (len - i) % (2 * w);
    while i < end2 {
        let (d0, d1) = if COPY {
            (B::zero(), B::zero())
        } else {
            (B::load(dst.add(i)), B::load(dst.add(i + w)))
        };
        let (d0, d1) = fold2::<B, N>(d0, d1, &s, &k, i);
        B::store(dst.add(i), d0);
        B::store(dst.add(i + w), d1);
        i += 2 * w;
    }
    // 128-bit backends take their last whole vector in `tail128`.
    if w > 16 && i + w <= len {
        let d = if COPY { B::zero() } else { B::load(dst.add(i)) };
        B::store(dst.add(i), fold::<B, N>(d, &s, &k, i));
        i += w;
    }
    B::tail::<N, COPY>(dst, &s, &k, &c, i, len);
}

/// Sliding mask for [`tail128`]: 16 bytes loaded at offset `r` are `16 - r`
/// zero bytes followed by `r` bytes of `0xFF`.
static TAIL_MASK: [u8; 32] = {
    let mut m = [0u8; 32];
    let mut i = 16;
    while i < 32 {
        m[i] = 0xFF;
        i += 1;
    }
    m
};

/// Remainders of at least this many bytes are finished with one overlapping
/// vector instead of a byte loop. Shorter ones (the 4 bytes left by a
/// 1316-byte MPEG-TS payload) stay scalar, which measured faster on Apple M4.
const TAIL_VEC_MIN: usize = 8;

/// Finishes bytes `i..len` for a 16-byte backend: whole vectors, then either
/// one vector overlapping the bytes already done or a scalar loop.
///
/// # Safety
/// As [`kern`], with `B::WIDTH == 16`.
#[inline(always)]
unsafe fn tail128<B: Backend, const N: usize, const COPY: bool>(
    dst: *mut u8,
    s: &[*const u8; N],
    k: &[B::K; N],
    c: &[u8; N],
    mut i: usize,
    len: usize,
) {
    while i + 16 <= len {
        let d = if COPY { B::zero() } else { B::load(dst.add(i)) };
        B::store(dst.add(i), fold::<B, N>(d, s, k, i));
        i += 16;
    }
    let r = len - i;
    if r == 0 {
        return;
    }
    if r >= TAIL_VEC_MIN && len >= 16 {
        // The last 16 bytes: `16 - r` of them are already final, `r` are not.
        let off = len - 16;
        let keep = B::load(TAIL_MASK.as_ptr().add(r));
        let p = fold::<B, N>(B::zero(), s, k, off);
        let out = if !COPY {
            // Add only the `r` new product bytes.
            B::xor(B::load(dst.add(off)), B::and(p, keep))
        } else if N == 1 && std::ptr::eq(s[0], dst) {
            // In-place multiply: the head of this vector was already
            // multiplied, so `p` is wrong there; keep the stored bytes.
            let v = B::load(dst.add(off));
            B::xor(v, B::and(B::xor(v, p), keep))
        } else {
            // Recomputing the full sum of the overlapped bytes is idempotent.
            p
        };
        B::store(dst.add(off), out);
        return;
    }
    // Byte loop: every source's product is folded into one write per byte.
    // Each source byte is read before the store to the same index, which
    // keeps the in-place form correct.
    let mut t = [nib(0); N];
    let mut j = 0;
    while j < N {
        t[j] = nib(c[j]);
        j += 1;
    }
    while i < len {
        let mut acc = if COPY { 0 } else { *dst.add(i) };
        let mut j = 0;
        while j < N {
            let v = *s[j].add(i);
            acc ^= t[j][(v & 0x0F) as usize] ^ t[j][16 + (v >> 4) as usize];
            j += 1;
        }
        *dst.add(i) = acc;
        i += 1;
    }
}

/// A level's out-of-line kernels, as used by the window driver.
trait KernelSet {
    /// Sources fused per pass over `dst`.
    const BATCH: usize;
    /// See [`kern`] for the contract.
    unsafe fn k<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    );
    /// [`Self::k`] expanded in place. Only for callers that are themselves
    /// compiled for this level (the window entry points), where it saves the
    /// call and the register saves of the hot full-batch pass.
    unsafe fn k_inline<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    );
}

/// Largest [`KernelSet::BATCH`].
const MAX_BATCH: usize = 4;

/// Runs the `cnt`-way kernel over the first `cnt` batch entries, all advanced
/// by `off`.
///
/// # Safety
/// `1 <= cnt <= S::BATCH`, and entries `..cnt` satisfy [`kern`]'s contract for
/// `len` bytes starting at `off`.
#[inline(always)]
unsafe fn flush<S: KernelSet, const COPY: bool>(
    dst: *mut u8,
    bs: &[*const u8; MAX_BATCH],
    bc: &[u8; MAX_BATCH],
    cnt: usize,
    off: usize,
    len: usize,
) {
    #[inline(always)]
    unsafe fn go<S: KernelSet, const N: usize, const COPY: bool>(
        dst: *mut u8,
        bs: &[*const u8; MAX_BATCH],
        bc: &[u8; MAX_BATCH],
        off: usize,
        len: usize,
    ) {
        let mut s = [std::ptr::null::<u8>(); N];
        let mut c = [0u8; N];
        let mut j = 0;
        while j < N {
            s[j] = bs[j].add(off);
            c[j] = bc[j];
            j += 1;
        }
        S::k::<N, COPY>(dst.add(off), s, c, len)
    }
    match cnt {
        1 => go::<S, 1, COPY>(dst, bs, bc, off, len),
        2 => go::<S, 2, COPY>(dst, bs, bc, off, len),
        3 if S::BATCH >= 3 => go::<S, 3, COPY>(dst, bs, bc, off, len),
        4 if S::BATCH >= 4 => go::<S, 4, COPY>(dst, bs, bc, off, len),
        _ => debug_assert!(false, "batch of {cnt} exceeds BATCH"),
    }
}

/// Runs a full batch (`S::BATCH` sources) over `dst[..len]` with the kernel
/// expanded in place.
///
/// # Safety
/// As [`flush`] with `cnt == S::BATCH`, called from code compiled for `S`'s level.
#[inline(always)]
unsafe fn flush_full<S: KernelSet, const COPY: bool>(
    dst: *mut u8,
    bs: &[*const u8; MAX_BATCH],
    bc: &[u8; MAX_BATCH],
    len: usize,
) {
    #[inline(always)]
    unsafe fn go<S: KernelSet, const N: usize, const COPY: bool>(
        dst: *mut u8,
        bs: &[*const u8; MAX_BATCH],
        bc: &[u8; MAX_BATCH],
        len: usize,
    ) {
        let mut s = [std::ptr::null::<u8>(); N];
        let mut c = [0u8; N];
        let mut j = 0;
        while j < N {
            s[j] = bs[j];
            c[j] = bc[j];
            j += 1;
        }
        S::k_inline::<N, COPY>(dst, s, c, len)
    }
    match S::BATCH {
        2 => go::<S, 2, COPY>(dst, bs, bc, len),
        _ => go::<S, 4, COPY>(dst, bs, bc, len),
    }
}

/// Applies a batch of sources shorter than the destination, sorted longest
/// first, as a staircase: bytes `bl[m]..bl[m - 1]` are covered by sources
/// `0..m` in one `m`-way pass.
///
/// # Safety
/// `1 <= cnt <= S::BATCH`; entries `..cnt` are valid for `bl[..cnt]` bytes,
/// sorted by descending length; `dst` is valid for `bl[0]` bytes and already
/// initialised.
#[inline(always)]
unsafe fn stairs<S: KernelSet>(
    dst: *mut u8,
    bl: &[usize; MAX_BATCH],
    bs: &[*const u8; MAX_BATCH],
    bc: &[u8; MAX_BATCH],
    cnt: usize,
) {
    let mut from = 0usize;
    let mut m = cnt;
    while m > 0 {
        let to = bl[m - 1];
        if to > from {
            // SAFETY: sources `0..m` are at least `to` bytes long.
            flush::<S, false>(dst, bs, bc, m, from, to - from);
            from = to;
        }
        m -= 1;
    }
}

/// Window driver: `dst (= | ^=) sum_k coeffs[k] * srcs[k]`, every source
/// truncated to `dst.len()` and, for the `=` form, zero-extended to it.
///
/// One scan over the window. Sources that cover all of `dst` (the usual case:
/// equal-size fragments) are fused `BATCH` at a time over the whole of `dst`.
/// Shorter ones collect in a second batch that is applied as a staircase,
/// longest first, so every byte range is still covered by one multi-source
/// pass instead of per-source fix-ups.
///
/// # Safety
/// The CPU must support `S`'s instruction set.
#[inline(always)]
unsafe fn window<S: KernelSet, const COPY: bool>(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    let len = dst.len();
    if len == 0 {
        return;
    }
    // Everything below goes through this one pointer.
    let dp = dst.as_mut_ptr();
    let batch = S::BATCH;
    // Full-length batch.
    let mut bs = [std::ptr::null::<u8>(); MAX_BATCH];
    let mut bc = [0u8; MAX_BATCH];
    let mut cnt = 0usize;
    // Short batch, kept sorted by descending length.
    let mut sl = [0usize; MAX_BATCH];
    let mut ss = [std::ptr::null::<u8>(); MAX_BATCH];
    let mut sc = [0u8; MAX_BATCH];
    let mut scnt = 0usize;
    // `dst` still has to be initialised (write-only form, nothing written yet).
    let mut init = COPY;

    for (s, &c) in srcs.iter().zip(coeffs) {
        let l = s.len();
        if l >= len {
            bs[cnt] = s.as_ptr();
            bc[cnt] = c;
            cnt += 1;
            if cnt == batch {
                // SAFETY: `cnt` sources of at least `len` bytes; `dst` is `len` bytes.
                if init {
                    flush_full::<S, true>(dp, &bs, &bc, len);
                    init = false;
                } else {
                    flush_full::<S, false>(dp, &bs, &bc, len);
                }
                cnt = 0;
            }
        } else if l != 0 {
            let mut j = scnt;
            while j > 0 && sl[j - 1] < l {
                sl[j] = sl[j - 1];
                ss[j] = ss[j - 1];
                sc[j] = sc[j - 1];
                j -= 1;
            }
            sl[j] = l;
            ss[j] = s.as_ptr();
            sc[j] = c;
            scnt += 1;
            if scnt == batch {
                if init {
                    // The staircase accumulates, so `dst` needs its first
                    // value now: the pending full-length sources, or zero.
                    if cnt > 0 {
                        flush::<S, true>(dp, &bs, &bc, cnt, 0, len);
                        cnt = 0;
                    } else {
                        std::ptr::write_bytes(dp, 0, len);
                    }
                    init = false;
                }
                // SAFETY: `scnt` sorted sources, each shorter than `len`.
                stairs::<S>(dp, &sl, &ss, &sc, scnt);
                scnt = 0;
            }
        }
    }
    if cnt > 0 {
        if init {
            flush::<S, true>(dp, &bs, &bc, cnt, 0, len);
            init = false;
        } else {
            flush::<S, false>(dp, &bs, &bc, cnt, 0, len);
        }
    }
    if init {
        // Write-only form with no full-length source.
        std::ptr::write_bytes(dp, 0, len);
    }
    if scnt > 0 {
        stairs::<S>(dp, &sl, &ss, &sc, scnt);
    }
}

/// `acc ^= sum c * prefix` over `terms`, with the accumulator held in a
/// register across the whole window.
///
/// # Safety
/// `B::WIDTH == 16` and the CPU must support `B`'s instruction set.
#[inline(always)]
unsafe fn prefix_sum<B: Backend, I: Iterator<Item = (u8, [u8; 16])>>(
    acc: &mut [u8; 16],
    terms: I,
) {
    let mut a = B::load(acc.as_ptr());
    for (c, p) in terms {
        a = B::xor(a, B::mul(B::konst(c), B::load(p.as_ptr())));
    }
    B::store(acc.as_mut_ptr(), a);
}

/// Splits a 4-source call for levels whose `BATCH` is 2 (32-bit x86).
#[inline(always)]
unsafe fn k4<S: KernelSet, const COPY: bool>(
    dst: *mut u8,
    s: [*const u8; 4],
    c: [u8; 4],
    len: usize,
) {
    if S::BATCH >= 4 {
        S::k::<4, COPY>(dst, s, c, len);
    } else {
        S::k::<2, COPY>(dst, [s[0], s[1]], [c[0], c[1]], len);
        S::k::<2, false>(dst, [s[2], s[3]], [c[2], c[3]], len);
    }
}

/// The scalar level, shaped like the vector ones.
mod scalar {
    use super::*;

    pub(super) struct Ks;
    impl KernelSet for Ks {
        const BATCH: usize = 4;
        #[inline(always)]
        unsafe fn k<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: [*const u8; N],
            c: [u8; N],
            len: usize,
        ) {
            k::<N, COPY>(dst, s, c, len)
        }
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
    /// See [`kern`].
    pub(super) unsafe fn k<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    ) {
        for j in 0..N {
            // SAFETY: per the contract `dst` and `s[j]` are valid for `len`
            // bytes; they alias only for the in-place case, which takes the
            // branch that never creates a second slice.
            let d = std::slice::from_raw_parts_mut(dst, len);
            if COPY && j == 0 {
                if std::ptr::eq(s[0], dst) {
                    mul_assign_scalar(d, c[0]);
                } else {
                    mul_copy_scalar(d, std::slice::from_raw_parts(s[0], len), c[0]);
                }
            } else {
                mul_add_scalar(d, std::slice::from_raw_parts(s[j], len), c[j]);
            }
        }
    }
    pub(super) unsafe fn add4(dst: *mut u8, s: [*const u8; 4], c: [u8; 4], len: usize) {
        k::<4, false>(dst, s, c, len)
    }
    pub(super) unsafe fn copy4(dst: *mut u8, s: [*const u8; 4], c: [u8; 4], len: usize) {
        k::<4, true>(dst, s, c, len)
    }
    pub(super) unsafe fn win_add(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
        window::<Ks, false>(dst, srcs, coeffs)
    }
    pub(super) unsafe fn win_copy(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
        window::<Ks, true>(dst, srcs, coeffs)
    }
    pub(super) unsafe fn prefix<I: Iterator<Item = (u8, [u8; 16])>>(
        acc: &mut [u8; 16],
        terms: I,
    ) {
        for (c, p) in terms {
            mul_add_scalar(acc, &p, c);
        }
    }
}

/// Stamps out one vector level: `#[target_feature]` entry points around the
/// generic kernels for payload backend `$B` and 16-byte prefix backend `$P`.
#[allow(unused_macros)]
macro_rules! vector_level {
    ($name:ident, $feat:literal, $B:ty, $P:ty) => {
        mod $name {
            use super::*;

            pub(super) struct Ks;
            impl KernelSet for Ks {
                const BATCH: usize = <$B as Backend>::BATCH;
                #[inline(always)]
                unsafe fn k<const N: usize, const COPY: bool>(
                    dst: *mut u8,
                    s: [*const u8; N],
                    c: [u8; N],
                    len: usize,
                ) {
                    k::<N, COPY>(dst, s, c, len)
                }
                #[inline(always)]
                unsafe fn k_inline<const N: usize, const COPY: bool>(
                    dst: *mut u8,
                    s: [*const u8; N],
                    c: [u8; N],
                    len: usize,
                ) {
                    kern::<$B, N, COPY>(dst, s, c, len)
                }
            }

            /// # Safety
            /// See [`kern`]; the CPU must support this level.
            #[target_feature(enable = $feat)]
            pub(super) unsafe fn k<const N: usize, const COPY: bool>(
                dst: *mut u8,
                s: [*const u8; N],
                c: [u8; N],
                len: usize,
            ) {
                kern::<$B, N, COPY>(dst, s, c, len)
            }
            #[target_feature(enable = $feat)]
            pub(super) unsafe fn add4(dst: *mut u8, s: [*const u8; 4], c: [u8; 4], len: usize) {
                k4::<Ks, false>(dst, s, c, len)
            }
            #[target_feature(enable = $feat)]
            pub(super) unsafe fn copy4(dst: *mut u8, s: [*const u8; 4], c: [u8; 4], len: usize) {
                k4::<Ks, true>(dst, s, c, len)
            }
            #[target_feature(enable = $feat)]
            pub(super) unsafe fn win_add(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
                window::<Ks, false>(dst, srcs, coeffs)
            }
            #[target_feature(enable = $feat)]
            pub(super) unsafe fn win_copy(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
                window::<Ks, true>(dst, srcs, coeffs)
            }
            #[target_feature(enable = $feat)]
            pub(super) unsafe fn prefix<I: Iterator<Item = (u8, [u8; 16])>>(
                acc: &mut [u8; 16],
                terms: I,
            ) {
                prefix_sum::<$P, I>(acc, terms)
            }
        }
    };
}

// ---------------------------------------------------------------------------
// aarch64: NEON
// ---------------------------------------------------------------------------

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::*;
    use std::arch::aarch64::*;

    /// Split-nibble `tbl` lookups on 16-byte vectors.
    pub(super) struct Neon;
    impl Backend for Neon {
        type V = uint8x16_t;
        type K = (uint8x16_t, uint8x16_t);
        const WIDTH: usize = 16;
        const BATCH: usize = 4;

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
        unsafe fn and(a: Self::V, b: Self::V) -> Self::V {
            vandq_u8(a, b)
        }
        #[inline(always)]
        unsafe fn mul(k: Self::K, v: Self::V) -> Self::V {
            veorq_u8(
                vqtbl1q_u8(k.0, vandq_u8(v, vdupq_n_u8(0x0F))),
                vqtbl1q_u8(k.1, vshrq_n_u8(v, 4)),
            )
        }
        #[inline(always)]
        unsafe fn tail<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: &[*const u8; N],
            k: &[Self::K; N],
            c: &[u8; N],
            i: usize,
            len: usize,
        ) {
            tail128::<Self, N, COPY>(dst, s, k, c, i, len)
        }
    }
}

#[cfg(target_arch = "aarch64")]
vector_level!(neon, "neon", arm::Neon, arm::Neon);

// ---------------------------------------------------------------------------
// x86: SSSE3 and AVX2
// ---------------------------------------------------------------------------

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod x86 {
    use super::*;
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    /// Four sources need eight table registers plus mask, accumulators and
    /// temporaries: 16 vector registers on x86-64, only 8 on 32-bit x86.
    const TABLE_BATCH: usize = if cfg!(target_arch = "x86_64") { 4 } else { 2 };

    /// Split-nibble `pshufb` lookups on 16-byte vectors.
    pub(super) struct Ssse3;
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
        unsafe fn and(a: Self::V, b: Self::V) -> Self::V {
            _mm_and_si128(a, b)
        }
        #[inline(always)]
        unsafe fn mul(k: Self::K, v: Self::V) -> Self::V {
            let mask = _mm_set1_epi8(0x0F);
            _mm_xor_si128(
                _mm_shuffle_epi8(k.0, _mm_and_si128(v, mask)),
                _mm_shuffle_epi8(k.1, _mm_and_si128(_mm_srli_epi16(v, 4), mask)),
            )
        }
        #[inline(always)]
        unsafe fn tail<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: &[*const u8; N],
            k: &[Self::K; N],
            c: &[u8; N],
            i: usize,
            len: usize,
        ) {
            tail128::<Self, N, COPY>(dst, s, k, c, i, len)
        }
    }

    /// Split-nibble `vpshufb` lookups on 32-byte vectors; the last 16..31
    /// bytes reuse the low table halves through [`Ssse3`] (VEX-encoded here).
    pub(super) struct Avx2;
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
        unsafe fn and(a: Self::V, b: Self::V) -> Self::V {
            _mm256_and_si256(a, b)
        }
        #[inline(always)]
        unsafe fn mul(k: Self::K, v: Self::V) -> Self::V {
            let mask = _mm256_set1_epi8(0x0F);
            _mm256_xor_si256(
                _mm256_shuffle_epi8(k.0, _mm256_and_si256(v, mask)),
                _mm256_shuffle_epi8(k.1, _mm256_and_si256(_mm256_srli_epi16(v, 4), mask)),
            )
        }
        #[inline(always)]
        unsafe fn tail<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: &[*const u8; N],
            k: &[Self::K; N],
            c: &[u8; N],
            i: usize,
            len: usize,
        ) {
            let mut k128 = [(_mm_setzero_si128(), _mm_setzero_si128()); N];
            let mut j = 0;
            while j < N {
                k128[j] = (_mm256_castsi256_si128(k[j].0), _mm256_castsi256_si128(k[j].1));
                j += 1;
            }
            tail128::<Ssse3, N, COPY>(dst, s, &k128, c, i, len)
        }
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
vector_level!(ssse3, "ssse3", x86::Ssse3, x86::Ssse3);
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
vector_level!(avx2, "avx2", x86::Avx2, x86::Ssse3);

/// Calls `$f` of the module implementing `$lv`.
macro_rules! dispatch {
    ($lv:expr, $f:ident $(::<$($g:tt),*>)? ($($a:expr),* $(,)?)) => {
        match $lv {
            #[cfg(target_arch = "aarch64")]
            Level::Neon => neon::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::Ssse3 => ssse3::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::Avx2 => avx2::$f $(::<$($g),*>)? ($($a),*),
            _ => scalar::$f $(::<$($g),*>)? ($($a),*),
        }
    };
}

// ---------------------------------------------------------------------------
// Level-explicit entry points (the public functions pass `level()`)
// ---------------------------------------------------------------------------
//
// Safety contract shared by every `*_lv` function: `lv.is_supported()` must
// hold on this CPU. `level()` and `supported_levels()` only yield such levels.

#[inline]
unsafe fn mul_add_lv(lv: Level, dst: &mut [u8], src: &[u8], coeff: u8) {
    let len = dst.len().min(src.len());
    if len == 0 || coeff == 0 {
        return;
    }
    if coeff == 1 {
        xor_slice(&mut dst[..len], &src[..len]);
        return;
    }
    // SAFETY: both pointers are valid for `len` bytes and cannot overlap
    // (`&mut` versus `&`).
    dispatch!(lv, k::<1, false>(dst.as_mut_ptr(), [src.as_ptr()], [coeff], len))
}

#[inline]
unsafe fn mul_assign_lv(lv: Level, dst: &mut [u8], coeff: u8) {
    if dst.is_empty() || coeff == 1 {
        return;
    }
    if coeff == 0 {
        dst.fill(0);
        return;
    }
    let p = dst.as_mut_ptr();
    // SAFETY: the one aliasing form the kernels allow: a single source that
    // is exactly `dst`, write-only form.
    dispatch!(lv, k::<1, true>(p, [p as *const u8], [coeff], dst.len()))
}

#[inline]
unsafe fn mul_copy_lv(lv: Level, dst: &mut [u8], src: &[u8], coeff: u8) {
    let len = dst.len().min(src.len());
    if len == 0 {
        return;
    }
    if coeff == 0 {
        dst[..len].fill(0);
        return;
    }
    if coeff == 1 {
        dst[..len].copy_from_slice(&src[..len]);
        return;
    }
    // SAFETY: as in `mul_add_lv`.
    dispatch!(lv, k::<1, true>(dst.as_mut_ptr(), [src.as_ptr()], [coeff], len))
}

#[inline]
unsafe fn mul_add_4_lv(lv: Level, dst: &mut [u8], s: [&[u8]; 4], c: [u8; 4]) {
    let len = dst
        .len()
        .min(s[0].len())
        .min(s[1].len())
        .min(s[2].len())
        .min(s[3].len());
    if len == 0 {
        return;
    }
    let p = [s[0].as_ptr(), s[1].as_ptr(), s[2].as_ptr(), s[3].as_ptr()];
    // SAFETY: every slice is at least `len` bytes; no source overlaps `dst`.
    dispatch!(lv, add4(dst.as_mut_ptr(), p, c, len))
}

#[inline]
unsafe fn mul_copy_4_lv(lv: Level, dst: &mut [u8], s: [&[u8]; 4], c: [u8; 4]) {
    let len = dst
        .len()
        .min(s[0].len())
        .min(s[1].len())
        .min(s[2].len())
        .min(s[3].len());
    if len == 0 {
        return;
    }
    let p = [s[0].as_ptr(), s[1].as_ptr(), s[2].as_ptr(), s[3].as_ptr()];
    // SAFETY: every slice is at least `len` bytes; no source overlaps `dst`.
    dispatch!(lv, copy4(dst.as_mut_ptr(), p, c, len))
}

/// The four pointers of a window that is exactly four sources, each covering
/// all of a non-empty `dst`: the shape the 4-way kernel takes directly,
/// without the window driver's staging.
#[inline(always)]
fn exactly_four(dst: &[u8], srcs: &[&[u8]], coeffs: &[u8]) -> Option<([*const u8; 4], [u8; 4])> {
    let (&[a, b, c, d], &[ca, cb, cc, cd]) = (srcs, coeffs) else {
        return None;
    };
    let len = dst.len();
    if len == 0 || a.len().min(b.len()).min(c.len()).min(d.len()) < len {
        return None;
    }
    Some(([a.as_ptr(), b.as_ptr(), c.as_ptr(), d.as_ptr()], [ca, cb, cc, cd]))
}

#[inline]
unsafe fn mul_sum_add_lv(lv: Level, dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    if let Some((p, c)) = exactly_four(dst, srcs, coeffs) {
        // SAFETY: four sources of at least `dst.len()` bytes, none overlapping `dst`.
        return dispatch!(lv, add4(dst.as_mut_ptr(), p, c, dst.len()));
    }
    dispatch!(lv, win_add(dst, srcs, coeffs))
}

#[inline]
unsafe fn mul_sum_copy_lv(lv: Level, dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    if let Some((p, c)) = exactly_four(dst, srcs, coeffs) {
        // SAFETY: as in `mul_sum_add_lv`.
        return dispatch!(lv, copy4(dst.as_mut_ptr(), p, c, dst.len()));
    }
    dispatch!(lv, win_copy(dst, srcs, coeffs))
}

#[inline]
unsafe fn mul_add_16_sum_lv<I: Iterator<Item = (u8, [u8; 16])>>(
    lv: Level,
    acc: &mut [u8; 16],
    terms: I,
) {
    dispatch!(lv, prefix(acc, terms))
}

// ---------------------------------------------------------------------------
// Public slice API
// ---------------------------------------------------------------------------

/// Computes `dst[i] ^= gf_mul(src[i], coeff)` for every `i < dst.len().min(src.len())`.
#[inline]
pub fn mul_add(dst: &mut [u8], src: &[u8], coeff: u8) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_add_lv(level(), dst, src, coeff) }
}

/// Computes `dst[i] = gf_mul(dst[i], coeff)` in place.
#[inline]
pub fn mul_assign(dst: &mut [u8], coeff: u8) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_assign_lv(level(), dst, coeff) }
}

/// Computes `dst[i] = gf_mul(src[i], coeff)` for every `i < dst.len().min(src.len())`.
#[inline]
pub fn mul_copy(dst: &mut [u8], src: &[u8], coeff: u8) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_copy_lv(level(), dst, src, coeff) }
}

/// Computes `dst[i] ^= sum_{k=0..4} gf_mul(src[k][i], coeff[k])` in a single
/// pass over `dst`, cutting L1 load/store traffic by 4x during RLNC encode/decode.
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
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_add_4_lv(level(), dst, [s0, s1, s2, s3], [c0, c1, c2, c3]) }
}

/// Computes `dst[i] = sum_{k=0..4} gf_mul(src[k][i], coeff[k])` in a single
/// write-only pass over `dst` (zero reads of `dst`).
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
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_copy_4_lv(level(), dst, [s0, s1, s2, s3], [c0, c1, c2, c3]) }
}

/// Whole-window accumulate: `dst[i] ^= sum_k gf_mul(srcs[k][i], coeffs[k])`.
///
/// Each source contributes its first `dst.len()` bytes (all of it if it is
/// shorter); `srcs` and `coeffs` are paired up to the shorter of the two.
/// The implementation is chosen once per call, and sources are fused several
/// at a time per pass over `dst`.
#[inline]
pub fn mul_sum_add(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_sum_add_lv(level(), dst, srcs, coeffs) }
}

/// Whole-window encode: `dst[i] = sum_k gf_mul(srcs[k][i], coeffs[k])`, with
/// sources shorter than `dst` treated as zero-padded and longer ones
/// truncated. Never reads `dst`, and writes all of it.
#[inline]
pub fn mul_sum_copy(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_sum_copy_lv(level(), dst, srcs, coeffs) }
}

/// Computes `dst[i] ^= gf_mul(src[i], coeff)` for a fixed 16-byte SIMD block
/// (used for the 15-byte `SourceMeta` coding prefix).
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
    mul_add_16_sum(dst, std::iter::once((coeff, *src)));
}

/// Window form of [`mul_add_16`]: `acc ^= sum gf_mul(block, coeff)` over
/// every `(coeff, block)` yielded by `terms`.
///
/// The implementation is chosen once for the whole window and the accumulator
/// stays in a vector register between sources.
#[inline]
pub fn mul_add_16_sum<I: IntoIterator<Item = (u8, [u8; 16])>>(acc: &mut [u8; 16], terms: I) {
    // SAFETY: `level()` is supported by this CPU.
    unsafe { mul_add_16_sum_lv(level(), acc, terms.into_iter()) }
}

/// Fast XOR: `dst[i] ^= src[i]`.
#[inline]
pub fn xor_slice(dst: &mut [u8], src: &[u8]) {
    let len = dst.len().min(src.len());
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is mandatory on all aarch64 targets.
        unsafe { xor_slice_neon(&mut dst[..len], &src[..len]) };
        return;
    }
    #[allow(unreachable_code)]
    {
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
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn xor_slice_neon(dst: &mut [u8], src: &[u8]) {
    use std::arch::aarch64::*;
    let len = dst.len();
    let mut dp = dst.as_mut_ptr();
    let mut sp = src.as_ptr();
    let mut i = 0usize;
    while i + 64 <= len {
        vst1q_u8(dp, veorq_u8(vld1q_u8(dp), vld1q_u8(sp)));
        vst1q_u8(
            dp.add(16),
            veorq_u8(vld1q_u8(dp.add(16)), vld1q_u8(sp.add(16))),
        );
        vst1q_u8(
            dp.add(32),
            veorq_u8(vld1q_u8(dp.add(32)), vld1q_u8(sp.add(32))),
        );
        vst1q_u8(
            dp.add(48),
            veorq_u8(vld1q_u8(dp.add(48)), vld1q_u8(sp.add(48))),
        );
        dp = dp.add(64);
        sp = sp.add(64);
        i += 64;
    }
    while i + 16 <= len {
        vst1q_u8(dp, veorq_u8(vld1q_u8(dp), vld1q_u8(sp)));
        dp = dp.add(16);
        sp = sp.add(16);
        i += 16;
    }
    while i < len {
        *dp ^= *sp;
        dp = dp.add(1);
        sp = sp.add(1);
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// xorshift64 test data generator.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() >> 11) as usize % n
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| (self.next() >> 24) as u8).collect()
        }
    }

    /// Reference built on the log/exp tables only (independent of the nibble
    /// tables and every kernel).
    fn ref_add(dst: &mut [u8], src: &[u8], c: u8) {
        for (d, &s) in dst.iter_mut().zip(src) {
            *d ^= mul(s, c);
        }
    }

    const GUARD: usize = 67;

    /// A `len`-byte destination at an odd offset inside a guarded buffer.
    struct Guarded {
        buf: Vec<u8>,
        len: usize,
    }
    impl Guarded {
        fn new(init: &[u8]) -> Self {
            let mut buf = vec![0xEEu8; init.len() + 2 * GUARD];
            buf[GUARD..GUARD + init.len()].copy_from_slice(init);
            Self {
                buf,
                len: init.len(),
            }
        }
        fn dst(&mut self) -> &mut [u8] {
            &mut self.buf[GUARD..GUARD + self.len]
        }
        #[track_caller]
        fn check(&self, expect: &[u8], what: &str) {
            assert_eq!(&self.buf[GUARD..GUARD + self.len], expect, "{what}");
            assert!(
                self.buf[..GUARD].iter().all(|&b| b == 0xEE)
                    && self.buf[GUARD + self.len..].iter().all(|&b| b == 0xEE),
                "{what}: wrote outside dst"
            );
        }
    }

    /// Runs every kernel entry point of `lv` on `len` bytes and compares with
    /// the reference.
    fn check_kernels(lv: Level, len: usize, c: [u8; 4], data: &[Vec<u8>; 5]) {
        let s: [&[u8]; 4] = [
            &data[0][..len],
            &data[1][..len],
            &data[2][..len],
            &data[3][..len],
        ];
        let base = &data[4][..len];
        let what = |k: &str| format!("{k} level={} len={len} c={c:?}", lv.name());

        // SAFETY (all blocks below): `lv` comes from `supported_levels()`.
        let mut want = base.to_vec();
        ref_add(&mut want, s[0], c[0]);
        let mut g = Guarded::new(base);
        unsafe { mul_add_lv(lv, g.dst(), s[0], c[0]) };
        g.check(&want, &what("mul_add"));

        let mut want = vec![0u8; len];
        ref_add(&mut want, s[0], c[0]);
        let mut g = Guarded::new(base);
        unsafe { mul_copy_lv(lv, g.dst(), s[0], c[0]) };
        g.check(&want, &what("mul_copy"));

        let mut g = Guarded::new(s[0]);
        unsafe { mul_assign_lv(lv, g.dst(), c[0]) };
        g.check(&want, &what("mul_assign"));

        let mut want = base.to_vec();
        for k in 0..4 {
            ref_add(&mut want, s[k], c[k]);
        }
        let mut g = Guarded::new(base);
        unsafe { mul_add_4_lv(lv, g.dst(), s, c) };
        g.check(&want, &what("mul_add_4"));

        let mut want = vec![0u8; len];
        for k in 0..4 {
            ref_add(&mut want, s[k], c[k]);
        }
        let mut g = Guarded::new(base);
        unsafe { mul_copy_4_lv(lv, g.dst(), s, c) };
        g.check(&want, &what("mul_copy_4"));
    }

    fn test_data(max: usize) -> [Vec<u8>; 5] {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        [
            rng.bytes(max),
            rng.bytes(max),
            rng.bytes(max),
            rng.bytes(max),
            rng.bytes(max),
        ]
    }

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
    fn nibble_tables_match_mul() {
        for c in 0..=255u8 {
            for x in 0..=255u8 {
                let t = nib(c);
                assert_eq!(
                    t[(x & 0x0F) as usize] ^ t[16 + (x >> 4) as usize],
                    mul(c, x)
                );
            }
        }
    }

    #[test]
    fn self_test_accepts_every_supported_level() {
        for lv in Level::ALL {
            assert_eq!(self_test(lv), lv.is_supported(), "{lv:?}");
        }
    }

    #[test]
    fn level_names_and_detection() {
        for lv in Level::ALL {
            assert_eq!(Level::from_name(lv.name()), Some(lv));
        }
        assert_eq!(Level::from_name("avx9000"), None);
        let all: Vec<Level> = supported_levels().collect();
        // Shown with `--nocapture`: which kernels this run actually exercised.
        println!(
            "gf256: supported levels {:?}, detect() = {:?}, active = {:?}",
            all,
            detect(),
            level()
        );
        assert_eq!(all[0], Level::Scalar);
        assert!(all.contains(&detect()));
        assert!(level().is_supported());
        // Forcing an unsupported level is refused (other tests may switch
        // between supported levels concurrently, which is harmless).
        for bad in Level::ALL.into_iter().filter(|l| !l.is_supported()) {
            assert!(!set_level(bad));
            assert_ne!(level(), bad);
        }
        assert!(set_level(level()));
        #[cfg(target_arch = "aarch64")]
        assert!(all.contains(&Level::Neon));
    }

    /// All 256 coefficients against the reference, for every level this CPU
    /// supports: every length up to 131 (every tail residue of every vector
    /// width, with zero to two whole 64-byte iterations in front) plus the
    /// payload sizes that matter on the wire.
    #[test]
    fn every_level_matches_reference_for_all_coefficients() {
        let data = test_data(1500);
        let mut lens: Vec<usize> = (0..=131).collect();
        lens.extend([188, 200, 564, 1315, 1316, 1317, 1331, 1455, 1456, 1471, 1500]);
        for lv in supported_levels() {
            for c in 0..=255u8 {
                let cs = [c, c.wrapping_mul(31).wrapping_add(7), !c, c ^ 0x5A];
                for &len in &lens {
                    check_kernels(lv, len, cs, &data);
                }
            }
        }
    }

    /// Every length 0..=1500 (so every tail length at every size) for a
    /// handful of coefficient sets including the special values 0 and 1.
    #[test]
    fn every_level_matches_reference_for_all_lengths() {
        let data = test_data(1500);
        let sets = [
            [2u8, 3, 4, 5],
            [0, 1, 255, 128],
            [1, 0, 29, 142],
            [173, 173, 173, 173],
            [254, 87, 0, 1],
        ];
        for lv in supported_levels() {
            for len in 0..=1500 {
                for cs in sets {
                    check_kernels(lv, len, cs, &data);
                }
            }
        }
    }

    fn ref_window(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8], copy: bool) {
        if copy {
            dst.fill(0);
        }
        for (s, &c) in srcs.iter().zip(coeffs) {
            let l = s.len().min(dst.len());
            ref_add(&mut dst[..l], &s[..l], c);
        }
    }

    fn check_window(lv: Level, base: &[u8], srcs: &[&[u8]], coeffs: &[u8], what: &str) {
        for copy in [false, true] {
            let mut want = base.to_vec();
            ref_window(&mut want, srcs, coeffs, copy);
            let mut g = Guarded::new(base);
            // SAFETY: `lv` comes from `supported_levels()`.
            unsafe {
                if copy {
                    mul_sum_copy_lv(lv, g.dst(), srcs, coeffs);
                } else {
                    mul_sum_add_lv(lv, g.dst(), srcs, coeffs);
                }
            }
            g.check(
                &want,
                &format!("window {what} level={} copy={copy}", lv.name()),
            );
        }
    }

    /// The window driver with 0..=20 equal-length sources (every batch size
    /// and remainder of every level) at lengths covering every tail.
    #[test]
    fn window_uniform_matches_reference_every_level() {
        let mut rng = Rng(0xDEAD_BEEF_0BAD_F00D);
        let pool: Vec<Vec<u8>> = (0..20).map(|_| rng.bytes(1500)).collect();
        let base = rng.bytes(1500);
        let mut lens: Vec<usize> = (0..=70).collect();
        lens.extend([127, 128, 129, 188, 564, 1316, 1331, 1456, 1471, 1500]);
        for lv in supported_levels() {
            for n in 0..=20usize {
                for &len in &lens {
                    let srcs: Vec<&[u8]> = pool[..n].iter().map(|p| &p[..len]).collect();
                    let coeffs: Vec<u8> = (0..n).map(|_| (rng.next() >> 9) as u8).collect();
                    check_window(lv, &base[..len], &srcs, &coeffs, &format!("n={n} len={len}"));
                }
            }
        }
    }

    /// Random ragged windows: sources shorter than, equal to and longer than
    /// `dst`, empty sources, zero and one coefficients, mismatched slice
    /// counts, and windows with no full-length source at all.
    #[test]
    fn window_ragged_matches_reference_every_level() {
        let mut rng = Rng(0x0123_4567_89AB_CDEF);
        let pool: Vec<Vec<u8>> = (0..48).map(|_| rng.bytes(1600)).collect();
        let base = rng.bytes(1500);
        for lv in supported_levels() {
            for round in 0..600 {
                let n = rng.below(49);
                let len = match round % 4 {
                    0 => rng.below(1501),
                    1 => rng.below(80),
                    2 => 1316,
                    _ => 1456,
                };
                let srcs: Vec<&[u8]> = (0..n)
                    .map(|k| {
                        let l = match rng.below(8) {
                            0 => 0,
                            1 => rng.below(len + 1),
                            2 => rng.below(1601),
                            3 => (len + rng.below(100)).min(1600),
                            _ if round % 3 == 0 => rng.below(len + 1),
                            _ => len,
                        };
                        &pool[k][..l]
                    })
                    .collect();
                let mut coeffs: Vec<u8> = (0..n)
                    .map(|_| match rng.below(10) {
                        0 => 0,
                        1 => 1,
                        _ => (rng.next() >> 9) as u8,
                    })
                    .collect();
                if round % 50 == 7 && n > 2 {
                    coeffs.truncate(n - 2);
                }
                check_window(
                    lv,
                    &base[..len],
                    &srcs,
                    &coeffs,
                    &format!("round={round} n={n} len={len}"),
                );
            }
        }
    }

    #[test]
    fn prefix_sum_matches_reference_every_level() {
        let mut rng = Rng(0x5555_AAAA_1234_8765);
        for lv in supported_levels() {
            // Every coefficient on its own, through both entry shapes.
            for c in 0..=255u8 {
                let src: [u8; 16] = rng.bytes(16).try_into().unwrap();
                let init: [u8; 16] = rng.bytes(16).try_into().unwrap();
                let mut want = init;
                ref_add(&mut want, &src, c);
                let mut got = init;
                // SAFETY: `lv` comes from `supported_levels()`.
                unsafe { mul_add_16_sum_lv(lv, &mut got, std::iter::once((c, src))) };
                assert_eq!(got, want, "prefix level={} c={c}", lv.name());
            }
            // Whole windows.
            for n in [0usize, 1, 2, 3, 4, 5, 31, 32, 48, 256] {
                let terms: Vec<(u8, [u8; 16])> = (0..n)
                    .map(|_| ((rng.next() >> 9) as u8, rng.bytes(16).try_into().unwrap()))
                    .collect();
                let init: [u8; 16] = rng.bytes(16).try_into().unwrap();
                let mut want = init;
                for (c, p) in &terms {
                    ref_add(&mut want, p, *c);
                }
                let mut got = init;
                // SAFETY: as above.
                unsafe { mul_add_16_sum_lv(lv, &mut got, terms.iter().copied()) };
                assert_eq!(got, want, "prefix window level={} n={n}", lv.name());
            }
        }
        // Public wrappers (active level), including the 0 and 1 shortcuts.
        for c in 0..=255u8 {
            let src: [u8; 16] = rng.bytes(16).try_into().unwrap();
            let init: [u8; 16] = rng.bytes(16).try_into().unwrap();
            let mut want = init;
            ref_add(&mut want, &src, c);
            let mut got = init;
            mul_add_16(&mut got, &src, c);
            assert_eq!(got, want, "mul_add_16 c={c}");
        }
    }

    /// The public entry points on the active level (kept from the original suite).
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

                let mut mc = vec![0xFFu8; len];
                mul_copy(&mut mc, &src, c);
                assert_eq!(mc, y, "mul_copy mismatch len={len} c={c}");
            }

            // Verify 4-way fused mul_add_4 / mul_copy_4 across all lengths.
            let s1: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(19) ^ 0x33) as u8)
                .collect();
            let s2: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(41) ^ 0xCC) as u8)
                .collect();
            let s3: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(97) ^ 0x1F) as u8)
                .collect();
            let (c0, c1, c2, c3) = (7u8, 131u8, 1u8, 254u8);
            let mut got_add = base.clone();
            let mut ref_add = base.clone();
            mul_add_4(&mut got_add, &src, c0, &s1, c1, &s2, c2, &s3, c3);
            mul_add_scalar(&mut ref_add, &src, c0);
            mul_add_scalar(&mut ref_add, &s1, c1);
            mul_add_scalar(&mut ref_add, &s2, c2);
            mul_add_scalar(&mut ref_add, &s3, c3);
            assert_eq!(got_add, ref_add, "mul_add_4 mismatch len={len}");

            let mut got_copy = vec![0xEEu8; len];
            let mut ref_copy = vec![0u8; len];
            mul_copy_4(&mut got_copy, &src, c0, &s1, c1, &s2, c2, &s3, c3);
            mul_add_scalar(&mut ref_copy, &src, c0);
            mul_add_scalar(&mut ref_copy, &s1, c1);
            mul_add_scalar(&mut ref_copy, &s2, c2);
            mul_add_scalar(&mut ref_copy, &s3, c3);
            assert_eq!(got_copy, ref_copy, "mul_copy_4 mismatch len={len}");

            // Window entry points on the active level.
            let mut got = base.clone();
            mul_sum_add(&mut got, &[&src, &s1, &s2, &s3], &[c0, c1, c2, c3]);
            assert_eq!(got, ref_add, "mul_sum_add mismatch len={len}");
            let mut got = vec![0xEEu8; len];
            mul_sum_copy(&mut got, &[&src, &s1, &s2, &s3], &[c0, c1, c2, c3]);
            assert_eq!(got, ref_copy, "mul_sum_copy mismatch len={len}");
        }
    }
}
