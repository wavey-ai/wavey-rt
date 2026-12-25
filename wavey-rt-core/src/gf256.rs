//! SIMD-accelerated arithmetic over `GF(2^8)` (primitive polynomial `0x11D`:
//! `x^8 + x^4 + x^3 + x^2 + 1`, generator `0x02`).
//!
//! One generic kernel (`dst (= | ^=) sum_j c_j * src_j`, up to eight sources
//! per pass over `dst`) is instantiated for every instruction set:
//! - aarch64 NEON: split-nibble `tbl` lookups, 32 bytes per iteration, four
//!   sources in one pass; for windows of twenty or more large sources a second
//!   kernel multiplies carry-less (`pmull`) and reduces once per output vector
//!   for up to 32 sources per pass;
//! - x86 SSSE3 / AVX2: split-nibble `pshufb` / `vpshufb`, 32 / 64 bytes per
//!   iteration, four sources in one pass;
//! - x86 GFNI: one `vgf2p8affineqb` per source vector against a
//!   per-coefficient 8x8 bit matrix (the instruction's own multiply uses the
//!   AES polynomial `0x11B`), eight sources in one pass, loads aligned to the
//!   sources where these allow it; 256-bit vectors with VEX encodings, or with
//!   AVX-512VL's three-input XOR and masked tails, or 512-bit vectors (see
//!   [`detect`] for which is chosen where);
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

/// `GF2P8AFFINEQB` matrices: `GF_AFFINE[c]` is the 8x8 bit matrix over GF(2)
/// of the linear map `x -> c * x` in `GF(2^8)/0x11D`.
///
/// `GF2P8MULB` cannot be used for this field: it hard-codes the AES polynomial
/// `0x11B`. The affine instruction computes output bit `i` as
/// `parity(matrix.byte[7 - i] & x)`, so byte `7 - i` of the qword holds, for
/// each input bit `j`, bit `i` of `c * 2^j`.
#[cfg(any(target_arch = "x86", target_arch = "x86_64", test))]
const fn build_affine() -> [u64; 256] {
    let mut m = [0u64; 256];
    let mut c = 0usize;
    while c < 256 {
        let mut q = 0u64;
        let mut i = 0;
        while i < 8 {
            let mut row = 0u8;
            let mut j = 0;
            while j < 8 {
                if (mul(c as u8, 1u8 << j) >> i) & 1 != 0 {
                    row |= 1 << j;
                }
                j += 1;
            }
            q |= (row as u64) << (8 * (7 - i));
            i += 1;
        }
        m[c] = q;
        c += 1;
    }
    m
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64", test))]
static GF_AFFINE: [u64; 256] = build_affine();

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
    /// x86 GFNI `vgf2p8affineqb` on 256-bit vectors, for CPUs without AVX-512
    /// (VEX encodings, tails finished with 16-byte vectors).
    Gfni = 5,
    /// x86 GFNI on 512-bit vectors with masked tails (AVX-512F/BW/VL). The
    /// default on AMD family 1Ah, one server part of which was measured; opt-in
    /// elsewhere (see [`detect`]).
    Gfni512 = 6,
    /// [`Level::Neon`] plus a carry-less-multiply kernel with deferred
    /// reduction for windows of 20 or more sources of 512 bytes or more
    /// (baseline NEON instructions; the default on Apple silicon, where it
    /// was measured).
    NeonClmul = 7,
    /// x86 GFNI on 256-bit vectors with the AVX-512VL encodings: three-input
    /// XOR and masked tails, but no 512-bit register, neither in the kernels
    /// nor in the code that drives them.
    GfniVl = 8,
}

impl Level {
    /// Every level, slowest first.
    pub const ALL: [Level; 8] = [
        Level::Scalar,
        Level::Neon,
        Level::NeonClmul,
        Level::Ssse3,
        Level::Avx2,
        Level::Gfni,
        Level::GfniVl,
        Level::Gfni512,
    ];

    /// Lower-case name, as accepted by [`Level::from_name`] and the
    /// `WAVEY_RT_GF256` environment variable.
    pub const fn name(self) -> &'static str {
        match self {
            Level::Scalar => "scalar",
            Level::Neon => "neon",
            Level::Ssse3 => "ssse3",
            Level::Avx2 => "avx2",
            Level::Gfni => "gfni",
            Level::GfniVl => "gfni-vl",
            Level::Gfni512 => "gfni512",
            Level::NeonClmul => "neon-clmul",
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
            Level::Neon | Level::NeonClmul => cfg!(target_arch = "aarch64"),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::Ssse3 => std::arch::is_x86_feature_detected!("ssse3"),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::Avx2 => std::arch::is_x86_feature_detected!("avx2"),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::Gfni => {
                std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("gfni")
            }
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::GfniVl | Level::Gfni512 => {
                std::arch::is_x86_feature_detected!("avx512f")
                    && std::arch::is_x86_feature_detected!("avx512bw")
                    && std::arch::is_x86_feature_detected!("avx512vl")
                    && std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("gfni")
            }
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
            5 => Level::Gfni,
            6 => Level::Gfni512,
            7 => Level::NeonClmul,
            8 => Level::GfniVl,
            _ => Level::Scalar,
        }
    }
}

/// The levels this CPU supports, slowest first.
pub fn supported_levels() -> impl Iterator<Item = Level> {
    Level::ALL.into_iter().filter(|l| l.is_supported())
}

/// The level chosen for this CPU when nothing overrides it: the first of the
/// order below that the CPU supports and that passes [`self_test`].
///
/// On x86: `Gfni512` on AMD family 1Ah (Zen 5), then `GfniVl`, `Gfni`, `Avx2`,
/// `Ssse3`. Measured on an EPYC 9845 (Zen 5c) with `examples/gf_levels.rs`;
/// instructions / core cycles per call. The sources lie as slots of a session's
/// ring do, 16 bytes past a cache line each, or, in the rows marked *, back to
/// back, no two at the same offset:
///
/// ```text
///   sources x bytes          Avx2          Gfni        GfniVl       Gfni512
///   1 x 1316, ^=         530 / 94      325 / 79      303 / 76      202 / 65
///   4 x 188              415 / 65      259 / 52      216 / 47      180 / 42
///   4 x 1316           1579 / 308     771 / 139     690 / 133      426 / 90
///   8 x 1316           3146 / 656    1387 / 247    1169 / 224     696 / 142
///   8 x 1316 *         3146 / 658    1336 / 322    1152 / 309     682 / 236
///   32 x 188           2610 / 437    1505 / 309    1128 / 234     715 / 239
///   32 x 1316        12368 / 2571   5658 / 1106    4521 / 974    2475 / 696
///   32 x 1316 *      12368 / 2597   5407 / 1433   4457 / 1423   2423 / 1165
///   32 x 1456        13492 / 2862   5910 / 1206   4854 / 1114    2649 / 800
/// ```
///
/// A session copies what it receives, and frames given to `send_frame`, into
/// ring slots. Frames given to `send_frame_shared` (in `wavey-rt`, those of
/// 2 KiB or more and all broadcasts) stay in the caller's buffer, packets back
/// to back, and there the wide vectors gain less (see `align_min`).
///
/// - `Gfni512` is limited to the family it was measured on, by one part of it.
///   There the core held the same clock whichever level ran and in plain code
///   beside it, and no level was faster for the first repair after 0.05 to
///   10 ms of sleep. That the rest of the family agrees is an assumption:
///   mobile Zen 5 is reported to have 256-bit execution units, which would
///   take a 512-bit instruction in two halves. Later families are not assumed.
///   Some Intel parts lower their clock, or run slowly for some microseconds
///   while they power up, when 512-bit vectors are used now and then, which
///   is exactly how a paced sender uses them; there `GfniVl` stays on 256-bit
///   vectors. To extend the rule, run that example's `count`, `idle` and `mix`
///   modes on the part in question. `WAVEY_RT_GF256=gfni512` opts in anywhere.
/// - `GfniVl` and `Gfni` are chosen wherever they exist, although only this one
///   CPU was measured: one affine instruction replaces the six of a table
///   lookup, and uops.info lists it with at least the throughput of a single
///   `vpshufb` on every core that has it (Ice Lake to Arrow Lake, Zen 4, Zen 5).
///
/// On aarch64, `NeonClmul` is chosen on Apple targets only, the one core
/// family it was measured on (other cores have different multiplier and
/// table-lookup port layouts); elsewhere it is opt-in (`neon-clmul`). It
/// differs from `Neon` only for windows of 20 or more full-length sources of
/// 512 bytes or more: up to 1.36x faster on Apple performance cores, 1.01-1.07x
/// on efficiency cores (the table beside its thresholds has every case).
pub fn detect() -> Level {
    let neon = if cfg!(target_vendor = "apple") {
        Level::NeonClmul
    } else {
        Level::Neon
    };
    [
        Level::Gfni512,
        Level::GfniVl,
        Level::Gfni,
        Level::Avx2,
        Level::Ssse3,
        neon,
    ]
    .into_iter()
    .filter(|&l| l != Level::Gfni512 || wide_vectors_measured())
    .find(|&l| l.is_supported() && self_test(l))
    .unwrap_or(Level::Scalar)
}

/// Whether this CPU belongs to a family on which 512-bit kernels were measured
/// to win without slowing anything beside them ([`wide_vectors_for`]).
fn wide_vectors_measured() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        #[cfg(target_arch = "x86")]
        use std::arch::x86::__cpuid;
        #[cfg(target_arch = "x86_64")]
        use std::arch::x86_64::__cpuid;
        // `Gfni512` support implies CPUID exists; asking for it first keeps
        // these two instructions (which trap in a virtual machine) off CPUs
        // where the answer cannot matter.
        if !Level::Gfni512.is_supported() {
            return false;
        }
        // SAFETY: the level above needs CPUID, and every processor that has
        // it answers these two leaves.
        #[allow(unused_unsafe)] // The minimum Rust version still asks for `unsafe`.
        let (vendor, sig) = unsafe { (__cpuid(0), __cpuid(1).eax) };
        return wide_vectors_for((vendor.ebx, vendor.edx, vendor.ecx), sig);
    }
    #[allow(unreachable_code)]
    false
}

/// The rule for choosing 512-bit vectors by default, on the vendor string and
/// signature of CPUID leaves 0 and 1: AMD family 1Ah and nothing else. One
/// member of it was measured ([`detect`] says which); families after it are
/// unknown, so they wait on [`Level::GfniVl`] until someone measures them.
#[cfg(any(target_arch = "x86", target_arch = "x86_64", test))]
fn wide_vectors_for(vendor: (u32, u32, u32), sig: u32) -> bool {
    amd_family(vendor, sig) == 0x1A
}

/// The CPU family encoded in CPUID leaf 1 `eax`, or 0 unless the vendor string
/// (leaf 0 `ebx`, `edx`, `ecx`) is `AuthenticAMD`.
#[cfg(any(target_arch = "x86", target_arch = "x86_64", test))]
fn amd_family(vendor: (u32, u32, u32), sig: u32) -> u32 {
    let amd = (
        u32::from_le_bytes(*b"Auth"),
        u32::from_le_bytes(*b"enti"),
        u32::from_le_bytes(*b"cAMD"),
    );
    if vendor != amd {
        return 0;
    }
    let base = (sig >> 8) & 0xF;
    // The extended field only counts on top of a saturated base family.
    if base == 0xF {
        base + ((sig >> 20) & 0xFF)
    } else {
        base
    }
}

// The self-test workload: a fixed list of kernel calls over a fixed pool of
// bytes. The expected output is computed when the crate is compiled, by the
// log/exp reference multiply, so the run-time check is the kernels plus one
// comparison and never runs scalar code.

/// Which entry point a self-test case goes through.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StOp {
    /// `mul_sum_add` / `mul_sum_copy` (direct small windows, the window
    /// driver, the many-source kernels).
    Sum,
    /// `mul_add_4` / `mul_copy_4`.
    Four,
    /// `mul_add` / `mul_copy`.
    One,
    /// `mul_assign`, in place.
    Assign,
    /// `mul_add_16_sum`.
    Prefix,
}

/// One self-test case: `n` sources into `len` bytes of output.
#[derive(Clone, Copy, Debug)]
struct StCase {
    op: StOp,
    /// The `=` form (output never read) instead of `^=`.
    copy: bool,
    n: u16,
    len: u16,
    /// 0: every source is `len` bytes; 1: source `k` is `k / 16` of `len`
    /// shorter (a staircase); 2: every seventh source is about half of `len`.
    rag: u8,
    /// Source `k` is multiplied by `c0 + k * cstep` (wrapping).
    c0: u8,
    cstep: u8,
    /// Every source sits [`ST_SLOT_AT`] bytes past a 64-byte boundary, like
    /// the slots of a session's ring chunk, instead of at an offset of its own.
    slots: bool,
}

const fn st(op: StOp, copy: bool, n: u16, len: u16, rag: u8, c0: u8, cstep: u8) -> StCase {
    StCase {
        op,
        copy,
        n,
        len,
        rag,
        c0,
        cstep,
        slots: false,
    }
}

/// [`st`] for full-length sources that share one offset from a cache line.
const fn st_slots(op: StOp, copy: bool, n: u16, len: u16, c0: u8, cstep: u8) -> StCase {
    let mut case = st(op, copy, n, len, 0, c0, cstep);
    case.slots = true;
    case
}

const ST_CASES: [StCase; 33] = [
    // Nine sources: a full batch and a remainder at every level, through the
    // window driver. 203 bytes end in an 11-byte vector tail, 150 in a 16-byte
    // step and a 6-byte scalar tail, 7 are scalar only.
    st(StOp::Sum, false, 9, 203, 0, 2, 29),
    st(StOp::Sum, true, 9, 203, 0, 3, 31),
    st(StOp::Sum, false, 9, 203, 1, 5, 37),
    st(StOp::Sum, true, 9, 203, 1, 7, 41),
    st(StOp::Sum, false, 9, 150, 0, 11, 43),
    st(StOp::Sum, true, 9, 150, 0, 13, 47),
    st(StOp::Sum, false, 9, 150, 1, 17, 53),
    st(StOp::Sum, true, 9, 150, 1, 19, 59),
    st(StOp::Sum, false, 9, 7, 0, 23, 61),
    st(StOp::Sum, true, 9, 7, 0, 29, 67),
    st(StOp::Sum, false, 9, 7, 1, 31, 71),
    st(StOp::Sum, true, 9, 7, 1, 37, 73),
    // Many-source kernels (the carry-less NEON one takes 20 or more sources
    // of 512 bytes or more): 21 full-length sources, then 24 of which three
    // are shorter. 539 bytes are sixteen 32-byte steps, one 16-byte step and
    // an overlapping 11-byte tail.
    st(StOp::Sum, false, 21, 539, 0, 41, 79),
    st(StOp::Sum, true, 24, 539, 2, 43, 83),
    // Every coefficient once: 256 sources of 32 bytes.
    st(StOp::Sum, false, 256, 32, 0, 0, 1),
    // Small windows, which skip the driver.
    st(StOp::Sum, true, 3, 77, 0, 47, 89),
    st(StOp::Sum, false, 7, 77, 0, 53, 97),
    st(StOp::Sum, true, 8, 100, 0, 59, 101),
    st(StOp::Sum, false, 2, 45, 0, 1, 255),
    // The 4-way entry points.
    st(StOp::Four, false, 4, 203, 0, 7, 124),
    st(StOp::Four, true, 4, 203, 0, 9, 68),
    // Single-source and in-place kernels.
    st(StOp::One, false, 1, 203, 0, 2, 0),
    st(StOp::One, true, 1, 203, 0, 0x1D, 0),
    st(StOp::Assign, true, 1, 90, 0, 142, 0),
    st(StOp::One, false, 1, 150, 0, 255, 0),
    st(StOp::One, true, 1, 150, 0, 200, 0),
    st(StOp::Assign, true, 1, 203, 0, 3, 0),
    st(StOp::One, true, 1, 7, 0, 173, 0),
    // Sources that share one offset from a cache line, long enough for the
    // loops to start on their vector boundary ([`Backend::ALIGN`]). Seventeen
    // are two full batches and a remainder: a `=` pass, then `^=` passes. In
    // place the source is the output, whose offset the tests check.
    st_slots(StOp::Sum, true, 17, 300, 61, 103),
    st_slots(StOp::Sum, false, 8, 300, 67, 107),
    st_slots(StOp::One, false, 1, 1045, 71, 0),
    st_slots(StOp::Assign, true, 1, 1045, 79, 0),
    // The 16-byte prefix kernel, every coefficient.
    st(StOp::Prefix, false, 256, 16, 0, 0, 1),
];

/// Bytes every self-test source is cut from.
const ST_POOL_LEN: usize = 2304;
/// Offset of the [`StCase::slots`] sources from a cache line (and so from any
/// vector boundary).
const ST_SLOT_AT: usize = 21;
/// What the output holds before a case runs.
const ST_FILL: u8 = 0x5A;
/// Bytes of output over all cases.
const ST_TOTAL: usize = {
    let (mut i, mut t) = (0, 0);
    while i < ST_CASES.len() {
        t += ST_CASES[i].len as usize;
        i += 1;
    }
    t
};

const fn st_pool() -> [u8; ST_POOL_LEN] {
    let mut pool = [0u8; ST_POOL_LEN];
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut i = 0;
    while i < ST_POOL_LEN {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        pool[i] = (x >> 32) as u8;
        i += 1;
    }
    pool
}

/// Where source `k` of a case starts in the pool, and how long it is.
const fn st_src(case: &StCase, k: usize) -> (usize, usize) {
    let len = case.len as usize;
    match case.op {
        StOp::Prefix => (k * 7, 16),
        StOp::Assign => (0, len),
        _ => {
            let l = match case.rag {
                1 => len - (k * len) / 16,
                2 if k % 7 == 3 => len / 2 + k,
                _ => len,
            };
            let at = if case.slots {
                ST_SLOT_AT + 64 * k
            } else {
                (k * 83) % (ST_POOL_LEN - 544)
            };
            (at, l)
        }
    }
}

const fn st_coef(case: &StCase, k: usize) -> u8 {
    case.c0.wrapping_add((k as u8).wrapping_mul(case.cstep))
}

/// The output of every case, by the reference multiply.
const fn st_expect() -> [u8; ST_TOTAL] {
    let pool = st_pool();
    let mut out = [ST_FILL; ST_TOTAL];
    let (mut ci, mut off) = (0, 0);
    while ci < ST_CASES.len() {
        let case = &ST_CASES[ci];
        let len = case.len as usize;
        if case.copy {
            let mut i = 0;
            while i < len {
                out[off + i] = 0;
                i += 1;
            }
        }
        let mut k = 0;
        while k < case.n as usize {
            let c = st_coef(case, k);
            let (at, l) = st_src(case, k);
            let l = if l < len { l } else { len };
            let mut i = 0;
            while c != 0 && i < l {
                out[off + i] ^= mul(pool[at + i], c);
                i += 1;
            }
            k += 1;
        }
        off += len;
        ci += 1;
    }
    out
}

/// Bytes at a fixed distance from a cache line, so that which loops a case
/// takes does not depend on where the linker or the stack puts it.
#[repr(C, align(64))]
struct CacheAligned<const N: usize>([u8; N]);

static ST_POOL: CacheAligned<ST_POOL_LEN> = CacheAligned(st_pool());
static ST_EXPECT: [u8; ST_TOTAL] = st_expect();

/// Runs every self-test case with `level`'s kernels into `out`.
///
/// # Safety
/// `level.is_supported()` must hold.
unsafe fn st_run(level: Level, out: &mut [u8; ST_TOTAL]) {
    const MAX_N: usize = 256;
    let pool: &'static [u8] = &ST_POOL.0;
    let src = |case: &StCase, k: usize| -> &'static [u8] {
        let (at, l) = st_src(case, k);
        &pool[at..at + l]
    };
    let mut srcs = [&pool[..0]; MAX_N];
    let mut coeffs = [0u8; MAX_N];
    let mut off = 0;
    for case in &ST_CASES {
        let (n, len) = (case.n as usize, case.len as usize);
        let dst = &mut out[off..off + len];
        off += len;
        match case.op {
            StOp::Sum => {
                for k in 0..n {
                    srcs[k] = src(case, k);
                    coeffs[k] = st_coef(case, k);
                }
                if case.copy {
                    mul_sum_copy_lv(level, dst, &srcs[..n], &coeffs[..n]);
                } else {
                    mul_sum_add_lv(level, dst, &srcs[..n], &coeffs[..n]);
                }
            }
            StOp::Four => {
                let s: [&[u8]; 4] = std::array::from_fn(|k| src(case, k));
                let c: [u8; 4] = std::array::from_fn(|k| st_coef(case, k));
                if case.copy {
                    mul_copy_4_lv(level, dst, s, c);
                } else {
                    mul_add_4_lv(level, dst, s, c);
                }
            }
            StOp::One => {
                if case.copy {
                    mul_copy_lv(level, dst, src(case, 0), st_coef(case, 0));
                } else {
                    mul_add_lv(level, dst, src(case, 0), st_coef(case, 0));
                }
            }
            StOp::Assign => {
                dst.copy_from_slice(src(case, 0));
                mul_assign_lv(level, dst, st_coef(case, 0));
            }
            StOp::Prefix => {
                let mut acc = [ST_FILL; 16];
                mul_add_16_sum_lv(
                    level,
                    &mut acc,
                    (0..n).map(|k| {
                        let mut block = [0u8; 16];
                        block.copy_from_slice(src(case, k));
                        (st_coef(case, k), block)
                    }),
                );
                dst.copy_from_slice(&acc);
            }
        }
    }
}

/// Whether `level`'s kernels reproduce `expect` on the self-test workload.
#[cold]
fn st_matches(level: Level, expect: &[u8; ST_TOTAL]) -> bool {
    if !level.is_supported() {
        return false;
    }
    let mut out = CacheAligned([ST_FILL; ST_TOTAL]);
    // SAFETY: `level` is supported (checked above).
    unsafe { st_run(level, &mut out.0) };
    out.0 == *expect
}

/// Runs `level`'s kernels on a small fixed workload (every entry point, every
/// coefficient, direct windows, the window driver with and without shorter
/// sources, the many-source kernels, loops started on the sources' vector
/// boundary, vector and scalar tails) and reports whether all bytes equal the
/// reference result. Returns `false` for unsupported levels.
///
/// This is the guard that lets a level be selected on hardware it was never
/// run on before: a level that computes anything else on this CPU is never
/// activated. The reference result is computed at compile time, so the check
/// runs the kernels once and compares: 42,000 to 100,000 instructions at the
/// x86 vector levels (it was several times slower while it also ran the scalar
/// code at run time). Called once per level change.
#[cold]
pub fn self_test(level: Level) -> bool {
    st_matches(level, &ST_EXPECT)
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
///
/// The first call in a process reads the environment and runs [`self_test`]
/// (13-18 microseconds on Apple M4, most of it first-touch of the kernels'
/// code, which the first repair would otherwise pay).
/// [`FecDecoder::new`](crate::fec::FecDecoder::new) makes that call, so
/// every session has paid it before its first packet; code that uses this
/// module or [`encode_repair`](crate::fec::encode_repair) without one can
/// call `level()` once at start-up to keep it off its first repair.
#[inline(always)]
pub fn level() -> Level {
    let v = LEVEL.load(Ordering::Relaxed);
    if v == 0 {
        return init_level();
    }
    Level::from_u8(v)
}

/// Whether [`level`] has already been resolved in this process (by a first
/// use, [`set_level`] or [`FecDecoder::new`](crate::fec::FecDecoder::new)),
/// so that the next kernel call does no one-time work.
#[inline]
pub fn level_resolved() -> bool {
    LEVEL.load(Ordering::Relaxed) != 0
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
    /// Per-coefficient multiplier state (nibble tables or an affine matrix).
    type K: Copy;
    const WIDTH: usize;
    /// Sources fused per pass over `dst` (bounded by the register file).
    const BATCH: usize;
    /// Whether [`Backend::xor3`] is a single instruction.
    const XOR3: bool = false;
    /// 16-byte backends: remainders of at least this many bytes (1 to 15) are
    /// finished with one overlapping vector, shorter ones with a byte loop.
    const TAIL_VEC_MIN: usize = 1;
    /// Whether [`kern`] shifts its loops so that sources sharing one offset
    /// from a vector boundary are loaded aligned (from [`align_min`] bytes).
    const ALIGN: bool = false;

    unsafe fn konst(c: u8) -> Self::K;
    unsafe fn load(p: *const u8) -> Self::V;
    unsafe fn store(p: *mut u8, v: Self::V);
    unsafe fn zero() -> Self::V;
    unsafe fn xor(a: Self::V, b: Self::V) -> Self::V;
    /// `c * v` in every byte lane.
    unsafe fn mul(k: Self::K, v: Self::V) -> Self::V;
    #[inline(always)]
    unsafe fn xor3(a: Self::V, b: Self::V, c: Self::V) -> Self::V {
        Self::xor(a, Self::xor(b, c))
    }
    /// What [`Backend::pre`] hands to [`Backend::tail`].
    type Pre: Copy;
    /// Runs before [`kern`]'s loops, while `dst` is still untouched: the
    /// part of the tail that must not read bytes the loops have just stored.
    unsafe fn pre<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: &[*const u8; N],
        k: &[Self::K; N],
        len: usize,
    ) -> Self::Pre;
    /// Finishes bytes `i..len` (fewer than `2 * WIDTH`) of [`kern`].
    unsafe fn tail<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: &[*const u8; N],
        k: &[Self::K; N],
        c: &[u8; N],
        i: usize,
        len: usize,
        pre: Self::Pre,
    );
}

/// Most sources one pass of a many-source kernel takes.
#[cfg(target_arch = "aarch64")]
const WIDE_CAP: usize = 32;

/// `d ^ sum_j k[j] * s[j][off..off + WIDTH]`.
#[inline(always)]
unsafe fn fold<B: Backend, const N: usize>(
    mut d: B::V,
    s: &[*const u8; N],
    k: &[B::K; N],
    off: usize,
) -> B::V {
    let mut j = 0;
    // Pair sources only where a true three-input XOR exists.
    while B::XOR3 && j + 2 <= N {
        d = B::xor3(
            d,
            B::mul(k[j], B::load(s[j].add(off))),
            B::mul(k[j + 1], B::load(s[j + 1].add(off))),
        );
        j += 2;
    }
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
    while B::XOR3 && j + 2 <= N {
        d0 = B::xor3(
            d0,
            B::mul(k[j], B::load(s[j].add(off))),
            B::mul(k[j + 1], B::load(s[j + 1].add(off))),
        );
        d1 = B::xor3(
            d1,
            B::mul(k[j], B::load(s[j].add(off + w))),
            B::mul(k[j + 1], B::load(s[j + 1].add(off + w))),
        );
        j += 2;
    }
    while j < N {
        d0 = B::xor(d0, B::mul(k[j], B::load(s[j].add(off))));
        d1 = B::xor(d1, B::mul(k[j], B::load(s[j].add(off + w))));
        j += 1;
    }
    (d0, d1)
}

/// Shortest destination for which [`kern`] aligns its loads to the sources:
/// from here on the extra head vector costs less than the line-crossing loads
/// it saves. Always at least two vectors, so head and tail never overlap.
///
/// Core cycles on an EPYC 9845 (Zen 5c), sources 16 bytes past a cache line
/// (as in a heap-allocated ring chunk), `dst` at an odd offset; plain loops ->
/// shifted loops, whether or not the thresholds below choose them:
///
/// ```text
///   sources x bytes       512-bit         256-bit, VL
///   1 x 1316             75 -> 65         85 -> 78
///   4 x 188              43 -> 50         47 -> 52
///   4 x 564              85 -> 63         83 -> 80
///   8 x 316              90 -> 73         92 -> 86
///   8 x 1316            249 -> 141       316 -> 224
///   32 x 188            234 -> 249       233 -> 244
///   32 x 1316          1188 -> 718      1444 -> 983
/// ```
///
/// This serves ring slots: frames copied on sending and everything received.
/// The packets of a frame sent by reference start one payload length apart,
/// 1316 bytes say, so eight of them have no common boundary and take the plain
/// loops: 8 x 1316 B is then 236 cycles on 512-bit vectors instead of 142, and
/// 32 x 1316 B is 1165 instead of 696.
///
/// The table levels do not do this: they are bound by their shuffles, and
/// aligned sources made AVX2 only 1% faster there.
const fn align_min(width: usize, sources: usize) -> usize {
    if sources >= 8 {
        256
    } else if width >= 64 {
        512
    } else {
        1024
    }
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
    // Where every source sits at the same distance from a vector boundary (the
    // slots of one ring chunk do), start the loops at their first boundary, so
    // that no load straddles a cache line. The bytes before it come from one
    // vector over the first `w` bytes, computed now and stored last: like
    // `pre`, it agrees with the loops wherever the two overlap.
    let (mut dst, mut s, mut len) = (dst, s, len);
    let start = dst;
    let mut head = B::zero();
    let mut shifted = false;
    if B::ALIGN && len >= align_min(w, N) {
        let at = s[0] as usize;
        let mut apart = 0;
        let mut j = 1;
        while j < N {
            apart |= s[j] as usize ^ at;
            j += 1;
        }
        // `w` is a power of two.
        if apart & (w - 1) == 0 && at & (w - 1) != 0 {
            let d = if COPY { B::zero() } else { B::load(dst) };
            head = fold::<B, N>(d, &s, &k, 0);
            let by = w - (at & (w - 1));
            // SAFETY: `by < w <= len / 2`.
            dst = dst.add(by);
            len -= by;
            let mut j = 0;
            while j < N {
                s[j] = s[j].add(by);
                j += 1;
            }
            shifted = true;
        }
    }
    let pre = B::pre::<N, COPY>(dst, &s, &k, len);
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
    B::tail::<N, COPY>(dst, &s, &k, &c, i, len, pre);
    if shifted {
        B::store(start, head);
    }
}

/// The last 16 bytes of the result, for lengths that end in a vector tail
/// (`len % 16 >= B::TAIL_VEC_MIN`): computed here, before the loops store
/// anything, and written by [`tail128`] after them.
///
/// Doing it first keeps the load of `dst[len - 16..]` clear of the loop's
/// last store, which it would partly overlap (a store-forwarding stall), and
/// makes one rule cover all three forms: the overlapped bytes get the value
/// the loop also gives them, whether that is `old ^ products`, the products
/// alone, or `c * old` in place.
///
/// # Safety
/// As [`kern`], with `B::WIDTH == 16`.
#[inline(always)]
unsafe fn pre128<B: Backend, const N: usize, const COPY: bool>(
    dst: *mut u8,
    s: &[*const u8; N],
    k: &[B::K; N],
    len: usize,
) -> B::V {
    if len % 16 >= B::TAIL_VEC_MIN && len >= 16 {
        let off = len - 16;
        let d = if COPY { B::zero() } else { B::load(dst.add(off)) };
        fold::<B, N>(d, s, k, off)
    } else {
        B::zero()
    }
}

/// Finishes bytes `i..len` for a 16-byte backend: whole vectors, then either
/// the overlapping vector prepared by [`pre128`] or a byte loop.
///
/// # Safety
/// As [`kern`], with `B::WIDTH == 16`, `i % 16 == 0` and `pre` from
/// [`pre128`] for the same arguments.
#[inline(always)]
unsafe fn tail128<B: Backend, const N: usize, const COPY: bool>(
    dst: *mut u8,
    s: &[*const u8; N],
    k: &[B::K; N],
    c: &[u8; N],
    mut i: usize,
    len: usize,
    pre: B::V,
) {
    while i + 16 <= len {
        let d = if COPY { B::zero() } else { B::load(dst.add(i)) };
        B::store(dst.add(i), fold::<B, N>(d, s, k, i));
        i += 16;
    }
    // `i` is a multiple of 16, so this is `len % 16`, as in `pre128`.
    let r = len - i;
    if r == 0 {
        return;
    }
    if r >= B::TAIL_VEC_MIN && len >= 16 {
        B::store(dst.add(len - 16), pre);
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
    /// Whether runs of full-length sources skip the staging driver
    /// ([`direct_runs`]).
    const DIRECT: bool = false;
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

/// Largest [`KernelSet::BATCH`]: eight with GFNI, four with table kernels
/// (the window driver's staging arrays are sized by it, so targets without
/// GFNI keep them small).
#[cfg(any(test, target_arch = "x86", target_arch = "x86_64"))]
const MAX_BATCH: usize = 8;
#[cfg(not(any(test, target_arch = "x86", target_arch = "x86_64")))]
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
        5 if S::BATCH >= 8 => go::<S, 5, COPY>(dst, bs, bc, off, len),
        6 if S::BATCH >= 8 => go::<S, 6, COPY>(dst, bs, bc, off, len),
        7 if S::BATCH >= 8 => go::<S, 7, COPY>(dst, bs, bc, off, len),
        8 if S::BATCH >= 8 => go::<S, 8, COPY>(dst, bs, bc, off, len),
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
        4 => go::<S, 4, COPY>(dst, bs, bc, len),
        _ => go::<S, 8, COPY>(dst, bs, bc, len),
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
    if !S::DIRECT {
        return window_from::<S, COPY>(dst, srcs, coeffs, false);
    }
    let done = direct_runs::<S, COPY>(dst, srcs, coeffs);
    if COPY && done == 0 {
        window_from::<S, true>(dst, srcs, coeffs, false)
    } else if done < srcs.len().min(coeffs.len()) {
        // SAFETY: with `done > 0` every byte of `dst` has been written.
        window_from::<S, false>(dst, &srcs[done..], &coeffs[done..], false)
    }
}

/// Applies the leading full-length sources of a window in passes of
/// [`KernelSet::BATCH`], reading pointers and coefficients straight from the
/// slices, and returns how many sources that covered (zero: nothing written).
/// What is left, shorter sources included, is for [`window_from`].
///
/// # Safety
/// As [`window`].
#[inline(always)]
unsafe fn direct_runs<S: KernelSet, const COPY: bool>(
    dst: &mut [u8],
    srcs: &[&[u8]],
    coeffs: &[u8],
) -> usize {
    /// One `N`-way pass over `srcs[at..at + N]` if all of them cover `dst`.
    #[inline(always)]
    unsafe fn pass<S: KernelSet, const N: usize, const COPY: bool>(
        dst: &mut [u8],
        srcs: &[&[u8]],
        coeffs: &[u8],
        at: usize,
    ) -> bool {
        let len = dst.len();
        let (Some(w), Some(cw)) = (srcs.get(at..at + N), coeffs.get(at..at + N)) else {
            return false;
        };
        let mut s = [std::ptr::null::<u8>(); N];
        let mut c = [0u8; N];
        let mut full = true;
        let mut j = 0;
        while j < N {
            full &= w[j].len() >= len;
            s[j] = w[j].as_ptr();
            c[j] = cw[j];
            j += 1;
        }
        if !full {
            return false;
        }
        // SAFETY: `N` sources of at least `len` bytes, none overlapping `dst`
        // (`&` versus `&mut`).
        if COPY && at == 0 {
            S::k_inline::<N, true>(dst.as_mut_ptr(), s, c, len);
        } else {
            S::k_inline::<N, false>(dst.as_mut_ptr(), s, c, len);
        }
        true
    }
    if dst.is_empty() {
        return 0;
    }
    let mut at = 0;
    if S::BATCH == 8 {
        while pass::<S, 8, COPY>(dst, srcs, coeffs, at) {
            at += 8;
        }
    } else if S::BATCH == 4 {
        while pass::<S, 4, COPY>(dst, srcs, coeffs, at) {
            at += 4;
        }
    }
    at
}

/// [`window`], optionally leaving out the full-length sources: with
/// `full_done` the caller has already applied every source that covers all of
/// `dst` (so `dst` is initialised and `COPY` must be `false`).
///
/// # Safety
/// As [`window`].
#[inline(always)]
unsafe fn window_from<S: KernelSet, const COPY: bool>(
    dst: &mut [u8],
    srcs: &[&[u8]],
    coeffs: &[u8],
    full_done: bool,
) {
    debug_assert!(!(COPY && full_done));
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
            if full_done {
                continue;
            }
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

/// `N` sources over the whole of `dst` with no staging: one `N`-way pass where
/// the level fuses that many sources, otherwise full batches and a remainder
/// (which only GFNI's five to eight sources on table levels, and 32-bit x86,
/// ever need).
///
/// # Safety
/// As [`kern`], for `1 <= N <= 8`.
#[inline(always)]
unsafe fn kn<S: KernelSet, const N: usize, const COPY: bool>(
    dst: *mut u8,
    s: [*const u8; N],
    c: [u8; N],
    len: usize,
) {
    if N <= S::BATCH {
        return S::k::<N, COPY>(dst, s, c, len);
    }
    #[inline(always)]
    unsafe fn part<S: KernelSet, const N: usize, const M: usize, const COPY: bool>(
        dst: *mut u8,
        s: &[*const u8; N],
        c: &[u8; N],
        at: usize,
        copy: bool,
        len: usize,
    ) {
        let mut ps = [std::ptr::null::<u8>(); M];
        let mut pc = [0u8; M];
        let mut j = 0;
        while j < M {
            ps[j] = s[at + j];
            pc[j] = c[at + j];
            j += 1;
        }
        if copy {
            S::k::<M, true>(dst, ps, pc, len)
        } else {
            S::k::<M, false>(dst, ps, pc, len)
        }
    }
    let mut at = 0;
    while at < N {
        let copy = COPY && at == 0;
        match (N - at).min(S::BATCH) {
            1 => part::<S, N, 1, COPY>(dst, &s, &c, at, copy, len),
            2 => part::<S, N, 2, COPY>(dst, &s, &c, at, copy, len),
            3 => part::<S, N, 3, COPY>(dst, &s, &c, at, copy, len),
            _ => part::<S, N, 4, COPY>(dst, &s, &c, at, copy, len),
        }
        at += S::BATCH.min(4);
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
    pub(super) unsafe fn small<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    ) {
        k::<N, COPY>(dst, s, c, len)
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
    ($name:ident, $feat:literal, $B:ty, $P:ty $(, direct $direct:expr)?) => {
        mod $name {
            use super::*;

            pub(super) struct Ks;
            impl KernelSet for Ks {
                const BATCH: usize = <$B as Backend>::BATCH;
                $(const DIRECT: bool = $direct;)?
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
            /// A whole window of `N` full-length sources (see [`kn`]).
            #[target_feature(enable = $feat)]
            pub(super) unsafe fn small<const N: usize, const COPY: bool>(
                dst: *mut u8,
                s: [*const u8; N],
                c: [u8; N],
                len: usize,
            ) {
                kn::<Ks, N, COPY>(dst, s, c, len)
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
    pub(super) unsafe fn clmul_sum<const COPY: bool>(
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
        for k in 0..n {
            cv[k] = vdupq_n_p8(*c.get_unchecked(k));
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

#[cfg(target_arch = "aarch64")]
vector_level!(neon, "neon", arm::Neon, arm::Neon);

/// NEON with the carry-less many-source kernel for large windows; everything
/// else is the [`neon`] level's code.
#[cfg(target_arch = "aarch64")]
mod neon_clmul {
    use super::*;
    pub(super) use super::neon::{k, prefix, small};

    // Thresholds measured on Apple M4, encode_repair with this kernel against
    // the 4-way table kernel of the same build (in-process A/B alternating the
    // level, min of 41 batches, ratios above 1 mean this kernel is faster).
    // W is the number of sources, all 1316 B unless noted:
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
    // (a sender with thousands of sessions); efficiency cores were reached
    // with `taskpolicy -b`. Below 20 sources the kernel loses on efficiency
    // cores (up to 9% at 9-12 sources) and with sources that are not in
    // cache (up to 15% at 12-18), where its many parallel streams read worse
    // than four at a time. From 20 on the worst measured cases are uncached
    // sources at 20-22 (0.97-1.00 over five runs) and efficiency cores at 48
    // and 64 sources, two passes (0.99-1.01); everything else gains. An
    // earlier threshold of 8 was chosen from the performance-core L1 row
    // alone. At 188 B the table kernel is faster for any window.
    /// Fewest full-length sources that go through [`arm::clmul_sum`].
    pub(super) const MIN_SOURCES: usize = 20;
    /// Shortest destination that goes through [`arm::clmul_sum`].
    pub(super) const MIN_LEN: usize = 512;

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn win_add(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
        if dst.len() >= MIN_LEN && srcs.len().min(coeffs.len()) >= MIN_SOURCES {
            return large::<false>(dst, srcs, coeffs);
        }
        neon::win_add(dst, srcs, coeffs)
    }
    #[target_feature(enable = "neon")]
    pub(super) unsafe fn win_copy(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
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
        let mut ws = [std::ptr::null::<u8>(); WIDE_CAP];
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

// ---------------------------------------------------------------------------
// x86: SSSE3, AVX2, GFNI (256-bit) and GFNI (512-bit)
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
    /// One matrix register per source.
    const AFFINE_BATCH: usize = if cfg!(target_arch = "x86_64") { 8 } else { 4 };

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
        #[inline(always)]
        unsafe fn halves<const N: usize>(
            k: &[(__m256i, __m256i); N],
        ) -> [(__m128i, __m128i); N] {
            let mut k128 = [(_mm_setzero_si128(), _mm_setzero_si128()); N];
            let mut j = 0;
            while j < N {
                k128[j] = (_mm256_castsi256_si128(k[j].0), _mm256_castsi256_si128(k[j].1));
                j += 1;
            }
            k128
        }
    }

    /// `gf2p8affineqb` on 16-byte vectors (prefix and tails of the GFNI levels).
    pub(super) struct Gfni128;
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
    pub(super) struct Gfni256;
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
    pub(super) struct GfniVl;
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
    pub(super) struct Gfni512;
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
                d = Self::xor3(d, Self::mul(k[j], load(j)), Self::mul(k[j + 1], load(j + 1)));
                j += 2;
            }
            if j < N {
                d = Self::xor(d, Self::mul(k[j], load(j)));
            }
            _mm512_mask_storeu_epi8(dst.add(i) as *mut i8, m, d);
        }
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
vector_level!(ssse3, "ssse3", x86::Ssse3, x86::Ssse3);
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
vector_level!(avx2, "avx2", x86::Avx2, x86::Ssse3, direct true);
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
vector_level!(gfni, "avx2,gfni", x86::Gfni256, x86::Gfni128, direct true);
/// [`x86::GfniVl`]'s kernels under a window driver that is compiled without
/// AVX-512, which is why this level is not one [`vector_level!`] line. The
/// kernels ask for 256-bit vectors by name, but the driver around them is plain
/// code: allowed AVX-512, the compiler turned its length scan and staging
/// arrays into 512-bit instructions (9 micro-ops for a window of 10 sources, 18
/// for one of 32), which this level exists to avoid. The price is one call per
/// full batch, 0.5-3.6% more instructions in a whole `encode_repair` of 16 to
/// 48 sources of 188 bytes or more. The test
/// `gfni_vl_has_no_512_bit_instruction` reads the machine code.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod gfni_vl {
    pub(super) use super::gfni::prefix;
    use super::*;

    struct Ks;
    impl KernelSet for Ks {
        const BATCH: usize = <x86::GfniVl as Backend>::BATCH;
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
    pub(super) unsafe fn k<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    ) {
        kern::<x86::GfniVl, N, COPY>(dst, s, c, len)
    }
    /// A whole window of `N` full-length sources (see [`kn`]).
    #[target_feature(enable = "avx512f,avx512bw,avx512vl,avx2,gfni")]
    pub(super) unsafe fn small<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    ) {
        kn::<Ks, N, COPY>(dst, s, c, len)
    }
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn win_add(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
        window::<Ks, false>(dst, srcs, coeffs)
    }
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn win_copy(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
        window::<Ks, true>(dst, srcs, coeffs)
    }
}
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
vector_level!(
    gfni512,
    "avx512f,avx512bw,avx512vl,avx2,gfni",
    x86::Gfni512,
    x86::Gfni128,
    direct true
);

/// Calls `$f` of the module implementing `$lv`.
macro_rules! dispatch {
    ($lv:expr, $f:ident $(::<$($g:tt),*>)? ($($a:expr),* $(,)?)) => {
        match $lv {
            #[cfg(target_arch = "aarch64")]
            Level::Neon => neon::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(target_arch = "aarch64")]
            Level::NeonClmul => neon_clmul::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::Ssse3 => ssse3::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::Avx2 => avx2::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::Gfni => gfni::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::GfniVl => gfni_vl::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Level::Gfni512 => gfni512::$f $(::<$($g),*>)? ($($a),*),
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
    dispatch!(lv, small::<4, false>(dst.as_mut_ptr(), p, c, len))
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
    dispatch!(lv, small::<4, true>(dst.as_mut_ptr(), p, c, len))
}

/// Most sources a window may have to skip the window driver ([`small_lv`]).
const SMALL_MAX: usize = 8;

/// The pointers and coefficients of a window that is exactly `N` sources,
/// each covering all of a non-empty `dst`: the shape an `N`-way kernel takes
/// directly, without the window driver's staging.
#[inline(always)]
fn exactly<const N: usize>(
    dst: &[u8],
    srcs: &[&[u8]],
    coeffs: &[u8],
) -> Option<([*const u8; N], [u8; N])> {
    let s: &[&[u8]; N] = srcs.try_into().ok()?;
    let c: &[u8; N] = coeffs.try_into().ok()?;
    let len = dst.len();
    if len == 0 {
        return None;
    }
    let mut p = [std::ptr::null::<u8>(); N];
    let mut j = 0;
    while j < N {
        if s[j].len() < len {
            return None;
        }
        p[j] = s[j].as_ptr();
        j += 1;
    }
    Some((p, *c))
}

/// Applies a window of one to [`SMALL_MAX`] sources that all cover `dst`
/// straight through the kernels and reports `true`; `false` (nothing done)
/// for every other window.
///
/// The session encodes such windows whenever few packets are unacknowledged.
/// Through the window driver they paid its staging pass, a fixed 2-9 ns per
/// repair on Apple M4 (0.87-0.96x of the code before the driver at one to
/// three sources of 564 to 1456 bytes).
#[inline(always)]
unsafe fn small_lv<const COPY: bool>(
    lv: Level,
    dst: &mut [u8],
    srcs: &[&[u8]],
    coeffs: &[u8],
) -> bool {
    macro_rules! arm {
        ($n:literal) => {{
            let Some((p, c)) = exactly::<$n>(dst, srcs, coeffs) else {
                return false;
            };
            // SAFETY: `$n` sources of at least `dst.len()` bytes, none
            // overlapping `dst` (`&` versus `&mut`).
            dispatch!(lv, small::<$n, COPY>(dst.as_mut_ptr(), p, c, dst.len()));
            true
        }};
    }
    match srcs.len() {
        1 => arm!(1),
        2 => arm!(2),
        3 => arm!(3),
        4 => arm!(4),
        5 => arm!(5),
        6 => arm!(6),
        7 => arm!(7),
        8 => arm!(8),
        _ => false,
    }
}

#[inline]
unsafe fn mul_sum_add_lv(lv: Level, dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    if srcs.len() <= SMALL_MAX && small_lv::<false>(lv, dst, srcs, coeffs) {
        return;
    }
    dispatch!(lv, win_add(dst, srcs, coeffs))
}

#[inline]
unsafe fn mul_sum_copy_lv(lv: Level, dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    if srcs.len() <= SMALL_MAX && small_lv::<true>(lv, dst, srcs, coeffs) {
        return;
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
/// at a time per pass over `dst` (four with table kernels, eight with GFNI).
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
    /// tables, the affine matrices and every kernel).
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

    /// Bit-exact software model of one byte of `GF2P8AFFINEQB` (imm8 = 0), as
    /// specified in the Intel SDM: `out.bit[i] = parity(A.byte[7 - i] & x)`.
    fn gf2p8affine_model(x: u8, a: u64) -> u8 {
        let mut out = 0u8;
        for i in 0..8 {
            let row = (a >> (8 * (7 - i))) as u8;
            out |= (((row & x).count_ones() & 1) as u8) << i;
        }
        out
    }

    #[test]
    fn affine_matrices_match_mul() {
        for c in 0..=255u8 {
            for x in 0..=255u8 {
                assert_eq!(
                    gf2p8affine_model(x, GF_AFFINE[c as usize]),
                    mul(c, x),
                    "c={c} x={x}"
                );
            }
        }
    }

    /// Software stand-in for the GFNI backends: the same affine matrices,
    /// vector width, batch size, load alignment and tail strategy, with every
    /// "instruction" modelled bit-exactly in portable code. QEMU cannot emulate
    /// GFNI or AVX-512, so this is what exercises the eight-source kernels,
    /// the `BATCH = 8` window paths and the masked-tail logic on machines
    /// without those instructions.
    struct Model<const W: usize>;
    thread_local! {
        /// Loads by [`Model`] that touched two cache lines.
        static CROSSINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    impl<const W: usize> Backend for Model<W> {
        type V = [u8; W];
        type K = u64;
        const WIDTH: usize = W;
        const BATCH: usize = 8;
        const XOR3: bool = W == 64;
        const ALIGN: bool = W > 16;

        unsafe fn konst(c: u8) -> u64 {
            GF_AFFINE[c as usize]
        }
        unsafe fn load(p: *const u8) -> [u8; W] {
            if p as usize % 64 + W > 64 {
                CROSSINGS.with(|n| n.set(n.get() + 1));
            }
            std::ptr::read_unaligned(p as *const [u8; W])
        }
        unsafe fn store(p: *mut u8, v: [u8; W]) {
            std::ptr::write_unaligned(p as *mut [u8; W], v)
        }
        unsafe fn zero() -> [u8; W] {
            [0; W]
        }
        unsafe fn xor(a: [u8; W], b: [u8; W]) -> [u8; W] {
            std::array::from_fn(|i| a[i] ^ b[i])
        }
        unsafe fn mul(k: u64, v: [u8; W]) -> [u8; W] {
            std::array::from_fn(|i| gf2p8affine_model(v[i], k))
        }
        type Pre = [u8; 16];
        unsafe fn pre<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: &[*const u8; N],
            k: &[u64; N],
            len: usize,
        ) -> [u8; 16] {
            if W == 64 {
                [0; 16]
            } else {
                pre128::<Model<16>, N, COPY>(dst, s, k, len)
            }
        }
        unsafe fn tail<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: &[*const u8; N],
            k: &[u64; N],
            c: &[u8; N],
            i: usize,
            len: usize,
            pre: [u8; 16],
        ) {
            if W == 64 {
                // Model of the AVX-512 masked tail: read every source byte in
                // range (and nothing else), then write.
                let r = len - i;
                let mut d = [0u8; 64];
                for (b, slot) in d.iter_mut().enumerate().take(r) {
                    if !COPY {
                        *slot = *dst.add(i + b);
                    }
                    for j in 0..N {
                        *slot ^= gf2p8affine_model(*s[j].add(i + b), k[j]);
                    }
                }
                for (b, v) in d.iter().enumerate().take(r) {
                    *dst.add(i + b) = *v;
                }
            } else {
                tail128::<Model<16>, N, COPY>(dst, s, k, c, i, len, pre)
            }
        }
    }
    struct ModelKs<const W: usize>;
    impl<const W: usize> KernelSet for ModelKs<W> {
        const BATCH: usize = 8;
        const DIRECT: bool = true;
        unsafe fn k<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: [*const u8; N],
            c: [u8; N],
            len: usize,
        ) {
            kern::<Model<W>, N, COPY>(dst, s, c, len)
        }
        unsafe fn k_inline<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: [*const u8; N],
            c: [u8; N],
            len: usize,
        ) {
            kern::<Model<W>, N, COPY>(dst, s, c, len)
        }
    }

    fn check_model_window<const W: usize>(base: &[u8], srcs: &[&[u8]], coeffs: &[u8], what: &str) {
        for copy in [false, true] {
            let mut want = base.to_vec();
            ref_window(&mut want, srcs, coeffs, copy);
            let mut g = Guarded::new(base);
            // SAFETY: the model backend is portable code.
            unsafe {
                if copy {
                    window::<ModelKs<W>, true>(g.dst(), srcs, coeffs);
                } else {
                    window::<ModelKs<W>, false>(g.dst(), srcs, coeffs);
                }
            }
            g.check(&want, &format!("model W={W} {what} copy={copy}"));
        }
    }

    #[test]
    fn gfni_model_backends_match_reference() {
        let mut rng = Rng(0x0F0F_1234_ABCD_9876);
        let pool: Vec<Vec<u8>> = (0..24).map(|_| rng.bytes(700)).collect();
        let base = rng.bytes(700);
        // Uniform windows: every source count 0..=20 (so every batch size and
        // remainder up to eight) at every length up to 200 (every tail).
        for n in 0..=20usize {
            for len in (0..=200).chain([255, 256, 257, 564, 700]) {
                if n > 9 && len > 70 && len % 7 != 0 {
                    continue;
                }
                let srcs: Vec<&[u8]> = pool[..n].iter().map(|p| &p[..len]).collect();
                let coeffs: Vec<u8> = (0..n).map(|_| (rng.next() >> 9) as u8).collect();
                let what = format!("n={n} len={len}");
                check_model_window::<32>(&base[..len], &srcs, &coeffs, &what);
                check_model_window::<64>(&base[..len], &srcs, &coeffs, &what);
            }
        }
        // Ragged windows (staircase with batches of eight).
        for round in 0..300 {
            let n = rng.below(25);
            let len = rng.below(701);
            let srcs: Vec<&[u8]> = (0..n)
                .map(|k| {
                    let l = match rng.below(4) {
                        0 => rng.below(len + 1),
                        1 => rng.below(701),
                        _ => len,
                    };
                    &pool[k][..l]
                })
                .collect();
            let coeffs: Vec<u8> = (0..n).map(|_| (rng.next() >> 9) as u8).collect();
            let what = format!("ragged round={round} n={n} len={len}");
            check_model_window::<32>(&base[..len], &srcs, &coeffs, &what);
            check_model_window::<64>(&base[..len], &srcs, &coeffs, &what);
        }
        // All coefficients: single source, in place, and the 16-byte prefix.
        for c in 0..=255u8 {
            for len in [0usize, 5, 16, 31, 45, 64, 100, 131] {
                let mut want = pool[0][..len].to_vec();
                for b in want.iter_mut() {
                    *b = mul(*b, c);
                }
                for wide in [false, true] {
                    let mut g = Guarded::new(&pool[0][..len]);
                    let p = g.dst().as_mut_ptr();
                    // SAFETY: portable model; in-place is the allowed aliasing form.
                    unsafe {
                        if wide {
                            kern::<Model<64>, 1, true>(p, [p as *const u8], [c], len);
                        } else {
                            kern::<Model<32>, 1, true>(p, [p as *const u8], [c], len);
                        }
                    }
                    g.check(&want, &format!("model in-place wide={wide} c={c} len={len}"));
                }
            }
            let block: [u8; 16] = pool[1][..16].try_into().unwrap();
            let init: [u8; 16] = pool[2][..16].try_into().unwrap();
            let mut want = init;
            ref_add(&mut want, &block, c);
            let mut got = init;
            // SAFETY: portable model.
            unsafe { prefix_sum::<Model<16>, _>(&mut got, std::iter::once((c, block))) };
            assert_eq!(got, want, "model prefix c={c}");
        }
    }

    /// The point of [`Backend::ALIGN`], which no comparison of outputs can
    /// see: slots of a ring chunk that share one offset from a cache line are
    /// read without crossing lines, but for the one head vector per source,
    /// and packets lying back to back, which share none, are read plainly.
    #[test]
    fn sources_sharing_an_offset_are_loaded_aligned() {
        fn crossings<const W: usize>(
            chunk: &[u8],
            first: usize,
            stride: usize,
            len: usize,
        ) -> usize {
            let srcs: Vec<&[u8]> = (0..8)
                .map(|k| &chunk[first + k * stride..][..len])
                .collect();
            // The `=` form never reads `dst`, so every load is a source's.
            let mut dst = vec![0u8; len];
            CROSSINGS.with(|n| n.set(0));
            // SAFETY: the model backend is portable code.
            unsafe { window::<ModelKs<W>, true>(&mut dst, &srcs, &[2, 3, 5, 7, 11, 13, 17, 19]) };
            CROSSINGS.with(|n| n.get())
        }
        let buf = Rng(77).bytes(9 * 1472 + 64);
        let chunk = &buf[buf.as_ptr().align_offset(64)..];
        let len = 1316;
        // A ring chunk's slots 16 bytes off a line, as the allocator puts
        // them: one 64-byte head per source; a 32-byte one stays in its line.
        assert_eq!(crossings::<64>(chunk, 16, 1472, len), 8);
        assert_eq!(crossings::<32>(chunk, 16, 1472, len), 0);
        // On the boundary there is nothing to shift.
        assert_eq!(crossings::<64>(chunk, 0, 1472, len), 0);
        // One shared frame cut every 1316 bytes: no shift can align all eight
        // packets, so none is tried, and each of the 20 whole vectors of each
        // packet crosses.
        assert_eq!(crossings::<64>(chunk, 16, len, len), 8 * 20);
    }

    #[test]
    fn self_test_accepts_every_supported_level() {
        for lv in Level::ALL {
            assert_eq!(self_test(lv), lv.is_supported(), "{lv:?}");
        }
    }

    /// The compile-time expectation is the log/exp reference applied to the
    /// case list, and a result that differs from it in any one case is
    /// refused at every level.
    #[test]
    fn self_test_compares_every_case_with_the_reference() {
        let mut want = [ST_FILL; ST_TOTAL];
        let mut off = 0;
        for case in &ST_CASES {
            let len = case.len as usize;
            let srcs: Vec<&[u8]> = (0..case.n as usize)
                .map(|k| {
                    let (at, l) = st_src(case, k);
                    &ST_POOL.0[at..at + l]
                })
                .collect();
            let coeffs: Vec<u8> = (0..case.n as usize).map(|k| st_coef(case, k)).collect();
            ref_window(&mut want[off..off + len], &srcs, &coeffs, case.copy);
            off += len;
        }
        assert_eq!(off, ST_TOTAL);
        assert!(want == ST_EXPECT, "compile-time expectation differs from the reference");

        let mut off = 0;
        for (i, case) in ST_CASES.iter().enumerate() {
            let len = case.len as usize;
            for at in [off, off + len / 2, off + len - 1] {
                let mut wrong = ST_EXPECT;
                wrong[at] ^= 0x01;
                for lv in supported_levels() {
                    assert!(!st_matches(lv, &wrong), "{lv:?} accepted a wrong byte in case {i} {case:?}");
                }
            }
            off += len;
        }
        for lv in supported_levels() {
            assert!(st_matches(lv, &ST_EXPECT), "{lv:?}");
        }
    }

    /// The case list reaches every path it is meant to guard: direct small
    /// windows, the driver with a remainder and with a staircase, the
    /// many-source kernel above its thresholds (with and without shorter
    /// sources), all 256 coefficients through the payload and prefix kernels,
    /// every entry point in both forms, and vector, 16-byte and scalar tails.
    #[test]
    fn self_test_workload_covers_every_path() {
        let full = |c: &StCase| (0..c.n as usize).filter(|&k| st_src(c, k).1 >= c.len as usize).count();
        for case in &ST_CASES {
            assert!(case.n >= 1 && case.len >= 1, "{case:?}");
            for k in 0..case.n as usize {
                let (at, l) = st_src(case, k);
                assert!(l >= 1 && at + l <= ST_POOL_LEN, "{case:?} source {k}");
                if case.op != StOp::Sum {
                    assert_eq!(l, case.len as usize, "{case:?}");
                }
            }
        }
        let sums = || ST_CASES.iter().filter(|c| c.op == StOp::Sum);
        for copy in [false, true] {
            assert!(sums().any(|c| c.copy == copy && (1..=SMALL_MAX).contains(&(c.n as usize)) && full(c) == c.n as usize));
            assert!(sums().any(|c| c.copy == copy && c.n as usize > MAX_BATCH && c.n % 8 != 0 && full(c) == c.n as usize));
            assert!(sums().any(|c| c.copy == copy && c.rag == 1 && full(c) < c.n as usize));
            for op in [StOp::Four, StOp::One] {
                assert!(ST_CASES.iter().any(|c| c.op == op && c.copy == copy), "{op:?} copy={copy}");
            }
        }
        // Many-source kernels: all full-length, and with shorter sources left
        // over, both above the carry-less kernel's thresholds.
        #[cfg(target_arch = "aarch64")]
        {
            let big = |c: &&StCase| full(c) >= neon_clmul::MIN_SOURCES && c.len as usize >= neon_clmul::MIN_LEN && c.len % 16 != 0;
            assert!(sums().filter(big).any(|c| !c.copy && full(c) == c.n as usize));
            assert!(sums().filter(big).any(|c| c.copy && full(c) < c.n as usize));
        }
        for op in [StOp::Sum, StOp::Prefix] {
            assert!(
                ST_CASES.iter().any(|c| c.op == op && {
                    let mut seen = [false; 256];
                    (0..c.n as usize).for_each(|k| seen[st_coef(c, k) as usize] = true);
                    seen.iter().all(|&s| s)
                }),
                "{op:?} with every coefficient"
            );
        }
        assert!(ST_CASES.iter().any(|c| c.op == StOp::Assign));
        // Two full batches of full-length sources, which the levels with
        // `DIRECT` take without staging: `=` then `^=`, and `^=` twice.
        for copy in [false, true] {
            assert!(
                sums().any(|c| c.copy == copy
                    && c.n as usize > 2 * MAX_BATCH
                    && full(c) == c.n as usize),
                "copy={copy}"
            );
        }
        // Loops shifted to the sources' vector boundary, for 256-bit and
        // 512-bit vectors: over two full batches, a small window, one source,
        // and in place, where the output is the source.
        assert_eq!(ST_POOL.0.as_ptr() as usize % 64, 0);
        for w in [32usize, 64] {
            let shifts = |c: &StCase, from: usize, n: usize| {
                let at = st_src(c, from).0 % w;
                at != 0
                    && (from..from + n)
                        .all(|k| st_src(c, k).0 % w == at && st_src(c, k).1 >= c.len as usize)
                    && c.len as usize >= align_min(w, n)
            };
            assert!(
                sums().any(|c| c.copy && c.n > 16 && shifts(c, 0, 8) && shifts(c, 8, 8)),
                "w={w}"
            );
            assert!(
                sums().any(|c| !c.copy && c.n == 8 && shifts(c, 0, 8)),
                "w={w}"
            );
            assert!(
                ST_CASES
                    .iter()
                    .any(|c| c.op == StOp::One && !c.copy && shifts(c, 0, 1)),
                "w={w}"
            );
            let mut off = 0;
            assert!(
                ST_CASES.iter().any(|c| {
                    let at = off;
                    off += c.len as usize;
                    c.op == StOp::Assign && at % w != 0 && c.len as usize >= align_min(w, 1)
                }),
                "w={w}"
            );
        }
        // Tails: an overlapping vector (remainder of 8 or more), a 16-byte
        // step followed by a byte loop, and fewer than 16 bytes in all.
        let lens = || ST_CASES.iter().map(|c| c.len as usize);
        assert!(lens().any(|l| l > 64 && l % 16 >= 8));
        assert!(lens().any(|l| l > 64 && l % 32 >= 16 && l % 16 != 0 && l % 16 < 8));
        assert!(lens().any(|l| l < 16));
    }

    #[test]
    fn amd_family_decoding() {
        let amd = (0x6874_7541, 0x6974_6E65, 0x444D_4163);
        let intel = (0x756E_6547, 0x4965_6E69, 0x6C65_746E);
        // CPUID signatures of an EPYC 9845 (Zen 5c), an EPYC 9654 (Zen 4), an
        // EPYC 7713 (Zen 3) and a Xeon 8480+ (Sapphire Rapids).
        assert_eq!(amd_family(amd, 0x00B1_0F10), 0x1A);
        assert_eq!(amd_family(amd, 0x00A1_0F11), 0x19);
        assert_eq!(amd_family(amd, 0x00A0_0F11), 0x19);
        assert_eq!(amd_family(intel, 0x000C_06F2), 0);
        assert_eq!(amd_family(intel, 0x00B1_0F10), 0);
        assert_eq!(amd_family(amd, 0x0000_0623), 6);
    }

    /// 512-bit vectors are the default on AMD family 1Ah only: not on Zen 4,
    /// Zen 3 or Intel, and not on families that do not exist yet.
    #[test]
    fn wide_vectors_are_for_the_measured_family_only() {
        let amd = (0x6874_7541, 0x6974_6E65, 0x444D_4163);
        let intel = (0x756E_6547, 0x4965_6E69, 0x6C65_746E);
        // EPYC 9845 (measured), then the same family by assumption: a mobile
        // Zen 5 (model 24h).
        assert!(wide_vectors_for(amd, 0x00B1_0F10));
        assert!(wide_vectors_for(amd, 0x00B2_0F40));
        // Zen 4, Zen 3, and the families after 1Ah.
        assert!(!wide_vectors_for(amd, 0x00A1_0F11));
        assert!(!wide_vectors_for(amd, 0x00A0_0F11));
        for ext in 0x0C..=0xFFu32 {
            assert!(
                !wide_vectors_for(amd, (ext << 20) | 0x1_0F10),
                "extended family {ext:#x}"
            );
        }
        // Sapphire Rapids, and AMD's signature under another vendor.
        assert!(!wide_vectors_for(intel, 0x000C_06F2));
        assert!(!wide_vectors_for(intel, 0x00B1_0F10));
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
        // Levels only measured on one core family are opt-in elsewhere.
        assert!(detect() != Level::Gfni512 || wide_vectors_measured());
        #[cfg(not(target_vendor = "apple"))]
        assert_ne!(detect(), Level::NeonClmul);
        #[cfg(target_arch = "aarch64")]
        assert_eq!(
            detect(),
            if cfg!(target_vendor = "apple") {
                Level::NeonClmul
            } else {
                Level::Neon
            }
        );
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            // What the operating system says about the CPU, where it says it:
            // the rule must not be its own oracle.
            #[cfg(target_os = "linux")]
            if let Ok(info) = std::fs::read_to_string("/proc/cpuinfo") {
                let field = |name: &str| {
                    let line = info.lines().find(|l| l.starts_with(name))?;
                    Some(line.split_once(':')?.1.trim().to_string())
                };
                let zen5 = field("vendor_id").as_deref() == Some("AuthenticAMD")
                    && field("cpu family").as_deref() == Some("26");
                assert_eq!(
                    detect() == Level::Gfni512,
                    zen5 && Level::Gfni512.is_supported()
                );
            }
            let wide = wide_vectors_measured().then_some(Level::Gfni512);
            let want = wide
                .into_iter()
                .chain([Level::GfniVl, Level::Gfni, Level::Avx2, Level::Ssse3])
                .find(|l| l.is_supported())
                .unwrap_or(Level::Scalar);
            assert_eq!(detect(), want);
            // Opting in works wherever the CPU has the instructions.
            for lv in [Level::Gfni, Level::GfniVl, Level::Gfni512] {
                assert_eq!(self_test(lv), lv.is_supported());
            }
        }
        assert!(level().is_supported());
        // Forcing an unsupported level is refused (other tests may switch
        // between supported levels concurrently, which is harmless).
        for bad in Level::ALL.into_iter().filter(|l| !l.is_supported()) {
            assert!(!set_level(bad));
            assert_ne!(level(), bad);
        }
        assert!(set_level(level()));
        #[cfg(target_arch = "aarch64")]
        assert!(all.contains(&Level::Neon) && all.contains(&Level::NeonClmul));
    }

    /// Windows large enough for the many-source kernels (the carry-less NEON
    /// one takes 20 or more sources of 512 bytes or more, up to 32 per pass):
    /// every pass split, vector and overlapping tails, both forms, with and
    /// without shorter sources mixed in.
    #[test]
    fn large_windows_match_reference_every_level() {
        let mut rng = Rng(0xC1A0_55AA_0BAD_F00D);
        let pool: Vec<Vec<u8>> = (0..255).map(|_| rng.bytes(1500)).collect();
        let base = rng.bytes(1500);
        let lens = [511usize, 512, 513, 527, 528, 529, 543, 544, 545, 564, 1316, 1456, 1500];
        for lv in supported_levels() {
            for n in [7usize, 8, 9, 13, 19, 20, 21, 24, 25, 26, 31, 32, 33, 34, 63, 64, 65, 66, 97, 255] {
                for &len in &lens {
                    if n > 34 && len % 16 == 0 && len != 544 {
                        continue;
                    }
                    for ragged in [false, true] {
                        let srcs: Vec<&[u8]> = (0..n)
                            .map(|k| {
                                let l = if ragged && k % 5 == 3 { rng.below(len + 1) } else { len };
                                &pool[k][..l]
                            })
                            .collect();
                        let coeffs: Vec<u8> = (0..n).map(|_| (rng.next() >> 9) as u8).collect();
                        for copy in [false, true] {
                            let mut want = base[..len].to_vec();
                            ref_window(&mut want, &srcs, &coeffs, copy);
                            let mut g = Guarded::new(&base[..len]);
                            // SAFETY: `lv` is supported.
                            unsafe {
                                if copy {
                                    mul_sum_copy_lv(lv, g.dst(), &srcs, &coeffs);
                                } else {
                                    mul_sum_add_lv(lv, g.dst(), &srcs, &coeffs);
                                }
                            }
                            g.check(
                                &want,
                                &format!("{lv:?} n={n} len={len} ragged={ragged} copy={copy}"),
                            );
                        }
                    }
                }
            }
        }
    }

    /// The carry-less kernel itself, below the window driver's thresholds:
    /// every source count it accepts, every length from its minimum up, and
    /// all 256 coefficients.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn clmul_kernel_matches_reference() {
        let mut rng = Rng(0x5EED_C0DE_1234_4321);
        let pool: Vec<Vec<u8>> = (0..WIDE_CAP).map(|_| rng.bytes(300)).collect();
        let base = rng.bytes(300);
        let run = |n: usize, len: usize, coeffs: &[u8]| {
            let srcs: Vec<&[u8]> = pool[..n].iter().map(|p| &p[..len]).collect();
            let ptrs: Vec<*const u8> = srcs.iter().map(|s| s.as_ptr()).collect();
            for copy in [false, true] {
                let mut want = base[..len].to_vec();
                ref_window(&mut want, &srcs, coeffs, copy);
                let mut g = Guarded::new(&base[..len]);
                let d = g.dst().as_mut_ptr();
                // SAFETY: `n <= WIDE_CAP` sources of `len >= 16` bytes, none
                // overlapping the destination; NEON is baseline on aarch64.
                unsafe {
                    if copy {
                        arm::clmul_sum::<true>(d, &ptrs, coeffs, len);
                    } else {
                        arm::clmul_sum::<false>(d, &ptrs, coeffs, len);
                    }
                }
                g.check(&want, &format!("clmul n={n} len={len} copy={copy}"));
            }
        };
        for n in 1..=WIDE_CAP {
            let coeffs: Vec<u8> = (0..n).map(|_| (rng.next() >> 9) as u8).collect();
            for len in (16..=100).chain([127, 128, 129, 255, 256, 257, 300]) {
                run(n, len, &coeffs);
            }
        }
        for c in 0..=255u8 {
            let coeffs: Vec<u8> = (0..5u8).map(|k| c.wrapping_mul(k * 2 + 1).wrapping_add(k)).collect();
            run(5, 77, &coeffs);
            run(1, 48, &[c]);
        }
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

    /// A level that fuses two sources per pass, as the table kernels do on
    /// 32-bit x86 (which no test machine runs), built on the scalar kernels.
    struct Pairs;
    impl KernelSet for Pairs {
        const BATCH: usize = 2;
        unsafe fn k<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: [*const u8; N],
            c: [u8; N],
            len: usize,
        ) {
            assert!(N <= Self::BATCH, "kn passed {N} sources to a 2-way level");
            scalar::k::<N, COPY>(dst, s, c, len)
        }
        unsafe fn k_inline<const N: usize, const COPY: bool>(
            dst: *mut u8,
            s: [*const u8; N],
            c: [u8; N],
            len: usize,
        ) {
            Self::k::<N, COPY>(dst, s, c, len)
        }
    }

    /// `kn` splits a window wider than the level's batch into full batches
    /// and a remainder, initialising `dst` exactly once in the `=` form.
    #[test]
    fn kn_splits_windows_wider_than_the_batch() {
        let mut rng = Rng(0x0DDB_A11C_0FFE_E000);
        let pool: Vec<Vec<u8>> = (0..8).map(|_| rng.bytes(300)).collect();
        let base = rng.bytes(300);
        fn run<S: KernelSet, const N: usize>(pool: &[Vec<u8>], base: &[u8], len: usize, seed: u8) {
            let srcs: Vec<&[u8]> = pool[..N].iter().map(|p| &p[..len]).collect();
            let c: [u8; N] = std::array::from_fn(|k| seed.wrapping_mul(k as u8 * 2 + 1).wrapping_add(k as u8));
            let p: [*const u8; N] = std::array::from_fn(|k| srcs[k].as_ptr());
            for copy in [false, true] {
                let mut want = base[..len].to_vec();
                ref_window(&mut want, &srcs, &c, copy);
                let mut g = Guarded::new(&base[..len]);
                let d = g.dst().as_mut_ptr();
                // SAFETY: `N` sources of `len` bytes, none overlapping `dst`;
                // `S` is a scalar or baseline level.
                unsafe {
                    if copy {
                        kn::<S, N, true>(d, p, c, len);
                    } else {
                        kn::<S, N, false>(d, p, c, len);
                    }
                }
                g.check(&want, &format!("kn batch={} n={N} len={len} copy={copy}", S::BATCH));
            }
        }
        for len in [1usize, 15, 16, 17, 64, 77, 300] {
            for seed in [0u8, 1, 2, 93, 255] {
                macro_rules! all {
                    ($S:ty) => {
                        run::<$S, 1>(&pool, &base, len, seed);
                        run::<$S, 2>(&pool, &base, len, seed);
                        run::<$S, 3>(&pool, &base, len, seed);
                        run::<$S, 4>(&pool, &base, len, seed);
                        run::<$S, 5>(&pool, &base, len, seed);
                        run::<$S, 6>(&pool, &base, len, seed);
                        run::<$S, 7>(&pool, &base, len, seed);
                        run::<$S, 8>(&pool, &base, len, seed);
                    };
                }
                all!(Pairs);
                all!(scalar::Ks);
                #[cfg(target_arch = "aarch64")]
                all!(neon::Ks);
            }
        }
    }

    /// Windows of one to `SMALL_MAX` sources that all cover `dst` go straight
    /// to the kernels; every other window is left, untouched, to the driver.
    /// Both routes match the reference at every level.
    #[test]
    fn small_windows_skip_the_driver_and_match_reference() {
        let mut rng = Rng(0x51A1_1BAD_CAFE_0001);
        let pool: Vec<Vec<u8>> = (0..SMALL_MAX + 1).map(|_| rng.bytes(1600)).collect();
        let base = rng.bytes(1500);
        // Whether the direct path takes the window, checked on a copy.
        let direct = |lv: Level, len: usize, srcs: &[&[u8]], coeffs: &[u8]| -> bool {
            let mut d = base[..len].to_vec();
            // SAFETY: `lv` comes from `supported_levels()`.
            let (add, copy) = unsafe {
                let add = small_lv::<false>(lv, &mut d, srcs, coeffs);
                if !add {
                    assert_eq!(d, &base[..len], "a refused window must not be touched");
                }
                (add, small_lv::<true>(lv, &mut d, srcs, coeffs))
            };
            assert_eq!(add, copy);
            add
        };
        let lens = [1usize, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 100, 188, 564, 1316, 1331, 1456];
        for lv in supported_levels() {
            for n in 1..=SMALL_MAX {
                for &len in &lens {
                    let what = format!("n={n} len={len}");
                    let mut coeffs: Vec<u8> = (0..n).map(|_| (rng.next() >> 9) as u8).collect();
                    coeffs[rng.below(n)] = rng.below(2) as u8;
                    // Exactly `len` bytes each.
                    let exact: Vec<&[u8]> = pool[..n].iter().map(|p| &p[..len]).collect();
                    assert!(direct(lv, len, &exact, &coeffs), "{what} exact");
                    check_window(lv, &base[..len], &exact, &coeffs, &format!("{what} exact"));
                    // Longer sources are truncated to `dst`.
                    let longer: Vec<&[u8]> = (0..n).map(|k| &pool[k][..len + 1 + 13 * k]).collect();
                    assert!(direct(lv, len, &longer, &coeffs), "{what} longer");
                    check_window(lv, &base[..len], &longer, &coeffs, &format!("{what} longer"));
                    // One short source: the driver's staircase.
                    let mut short = exact.clone();
                    let at = rng.below(n);
                    short[at] = &pool[at][..rng.below(len)];
                    assert!(!direct(lv, len, &short, &coeffs), "{what} short");
                    check_window(lv, &base[..len], &short, &coeffs, &format!("{what} short"));
                    // More sources than coefficients, and the reverse.
                    let more: Vec<&[u8]> = pool[..n + 1].iter().map(|p| &p[..len]).collect();
                    assert!(!direct(lv, len, &more, &coeffs), "{what} extra source");
                    check_window(lv, &base[..len], &more, &coeffs, &format!("{what} extra source"));
                    if n > 1 {
                        assert!(!direct(lv, len, &exact[..n - 1], &coeffs), "{what} extra coeff");
                        check_window(lv, &base[..len], &exact[..n - 1], &coeffs, &format!("{what} extra coeff"));
                    }
                }
            }
            // Outside the direct range.
            let nine: Vec<&[u8]> = pool.iter().map(|p| &p[..64]).collect();
            assert!(!direct(lv, 64, &nine, &[3; SMALL_MAX + 1]));
            assert!(!direct(lv, 64, &[], &[]));
            assert!(!direct(lv, 0, &[&pool[0][..4]], &[7]));
            // Every coefficient through the one-, two- and three-source forms.
            for c in 0..=255u8 {
                for n in 1..=3usize {
                    let srcs: Vec<&[u8]> = pool[..n].iter().map(|p| &p[..77]).collect();
                    let coeffs = [c, c.wrapping_mul(31).wrapping_add(7), !c];
                    assert!(direct(lv, 77, &srcs, &coeffs[..n]));
                    check_window(lv, &base[..77], &srcs, &coeffs[..n], &format!("n={n} c={c}"));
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

    /// Buffers fenced by inaccessible pages, so that a kernel that reads or
    /// writes one byte too far is killed instead of going unnoticed.
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    ))]
    mod fenced {
        use super::*;
        use std::ffi::{c_int, c_void};
        extern "C" {
            fn mmap(
                at: *mut c_void,
                n: usize,
                prot: c_int,
                flags: c_int,
                fd: c_int,
                off: i64,
            ) -> *mut c_void;
            fn mprotect(at: *mut c_void, n: usize, prot: c_int) -> c_int;
            fn munmap(at: *mut c_void, n: usize) -> c_int;
        }
        const PROT_NONE: c_int = 0;
        const PROT_READ_WRITE: c_int = 3;
        const MAP_PRIVATE_ANON: c_int = if cfg!(target_os = "macos") {
            0x1002
        } else {
            0x22
        };
        /// A multiple of every page size in use (4, 16 and 64 KiB).
        const PAGE: usize = 65_536;
        const MAX: usize = 1472;
        const LINE: usize = 64;

        /// `PAGE` usable bytes with an inaccessible page on either side.
        struct Fence(*mut u8);
        impl Fence {
            fn new() -> Self {
                // SAFETY: a fresh private anonymous mapping, of which only
                // the middle page is made accessible.
                unsafe {
                    let p = mmap(
                        std::ptr::null_mut(),
                        3 * PAGE,
                        PROT_NONE,
                        MAP_PRIVATE_ANON,
                        -1,
                        0,
                    );
                    assert!(p as isize != -1, "mmap");
                    let mid = (p as *mut u8).add(PAGE);
                    assert_eq!(
                        mprotect(mid as *mut c_void, PAGE, PROT_READ_WRITE),
                        0,
                        "mprotect"
                    );
                    Fence(mid)
                }
            }
            /// `len` bytes that end `pad` bytes before the upper fence, or
            /// start `pad` bytes after the lower one.
            #[allow(clippy::mut_from_ref)]
            fn at(&self, high: bool, pad: usize, len: usize) -> &mut [u8] {
                assert!(pad + len <= PAGE);
                let off = if high { PAGE - pad - len } else { pad };
                // SAFETY: inside the accessible page; the tests below hold
                // one slice per fence at a time.
                unsafe { std::slice::from_raw_parts_mut(self.0.add(off), len) }
            }
        }
        impl Drop for Fence {
            fn drop(&mut self) {
                // SAFETY: unmaps exactly what `new` mapped.
                unsafe { munmap(self.0.sub(PAGE) as *mut c_void, 3 * PAGE) };
            }
        }

        fn vector_levels() -> impl Iterator<Item = Level> {
            supported_levels().filter(|&l| l != Level::Scalar)
        }

        /// The products of `src` with every coefficient, and those added to
        /// `base`, from the log/exp reference.
        fn products(src: &[u8], base: &[u8]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
            (0..=255u8)
                .map(|c| {
                    let prod: Vec<u8> = src.iter().map(|&s| mul(s, c)).collect();
                    let sum = prod.iter().zip(base).map(|(a, b)| a ^ b).collect();
                    (prod, sum)
                })
                .unzip()
        }

        /// The three one-source kernels for one placement and coefficient.
        #[allow(clippy::too_many_arguments)]
        #[inline]
        fn one_source(
            lv: Level,
            c: u8,
            src: &[u8],
            dst: &mut [u8],
            base: &[u8],
            prod: &[u8],
            sum: &[u8],
            place: (bool, usize, usize),
        ) {
            let len = dst.len();
            let what = |op: &str| {
                format!("{op} {lv:?} c={c} len={len} (high, src pad, dst pad)={place:?}")
            };
            // SAFETY (all three): `lv` is supported.
            dst.copy_from_slice(&base[..len]);
            unsafe { mul_add_lv(lv, dst, src, c) };
            assert!(*dst == sum[..len], "{}", what("mul_add"));
            dst.copy_from_slice(&base[..len]);
            unsafe { mul_copy_lv(lv, dst, src, c) };
            assert!(*dst == prod[..len], "{}", what("mul_copy"));
            dst.copy_from_slice(src);
            unsafe { mul_assign_lv(lv, dst, c) };
            assert!(*dst == prod[..len], "{}", what("mul_assign"));
        }

        /// The fence works: a child process that touches the byte on either
        /// side of a fenced buffer dies from it.
        #[test]
        fn a_step_over_the_fence_is_fatal() {
            const VAR: &str = "GF256_TEST_FENCE_STEP";
            if let Ok(step) = std::env::var(VAR) {
                let f = Fence::new();
                let b = f.at(step == "above", 0, 100);
                b.fill(1);
                let p = if step == "above" {
                    b.as_ptr().wrapping_add(100)
                } else {
                    b.as_ptr().wrapping_sub(1)
                };
                // SAFETY: none; faulting here is the point of this child.
                std::hint::black_box(unsafe { std::ptr::read_volatile(p) });
                std::process::exit(0);
            }
            for step in ["above", "below"] {
                let out = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "gf256::tests::fenced::a_step_over_the_fence_is_fatal",
                    ])
                    .env(VAR, step)
                    .output()
                    .unwrap();
                use std::os::unix::process::ExitStatusExt;
                assert!(
                    matches!(out.status.signal(), Some(10 | 11)),
                    "reading one byte {step} the buffer: {:?}",
                    out.status
                );
            }
        }

        /// Every coefficient at every length from 0 to a full slot, with the
        /// source and the destination touching the upper and the lower fence.
        #[test]
        fn one_source_every_coefficient_and_length_at_the_fence() {
            let mut rng = Rng(0xFE2C_ED00_1234_5678);
            let (pool, base) = (rng.bytes(MAX), rng.bytes(MAX));
            let (prod, sum) = products(&pool, &base);
            let (sf, df) = (Fence::new(), Fence::new());
            // Unoptimised builds take every 17th coefficient.
            let step = if cfg!(debug_assertions) { 17 } else { 1 };
            for lv in vector_levels() {
                for len in 0..=MAX {
                    for high in [true, false] {
                        let src = sf.at(high, 0, len);
                        src.copy_from_slice(&pool[..len]);
                        for c in (len % step..256).step_by(step) {
                            let dst = df.at(high, 0, len);
                            one_source(
                                lv,
                                c as u8,
                                src,
                                dst,
                                &base,
                                &prod[c],
                                &sum[c],
                                (high, 0, 0),
                            );
                        }
                    }
                }
            }
        }

        /// The full product of every coefficient, every length up to a full
        /// slot and every source alignment within a cache line (with the
        /// destination at an unrelated one): 24 million cases per level and
        /// kernel, so only on request, in a release build.
        #[test]
        #[ignore = "exhaustive: seconds per level in release, hours without"]
        fn one_source_every_coefficient_length_and_alignment() {
            let mut rng = Rng(0xA11C_A5E5_0000_0001);
            let (pool, base) = (rng.bytes(MAX), rng.bytes(MAX));
            let (prod, sum) = products(&pool, &base);
            std::thread::scope(|s| {
                for lv in vector_levels() {
                    let (pool, base, prod, sum) = (&pool, &base, &prod, &sum);
                    s.spawn(move || {
                        let (sf, df) = (Fence::new(), Fence::new());
                        let mut cases = 0u64;
                        for len in 0..=MAX {
                            for pad in 0..LINE {
                                let src = sf.at(true, pad, len);
                                src.copy_from_slice(&pool[..len]);
                                let dpad = (pad * 27 + len) % LINE;
                                for c in 0..256 {
                                    let dst = df.at(true, dpad, len);
                                    one_source(
                                        lv,
                                        c as u8,
                                        src,
                                        dst,
                                        base,
                                        &prod[c],
                                        &sum[c],
                                        (true, pad, dpad),
                                    );
                                    cases += 1;
                                }
                            }
                        }
                        println!("{lv:?}: {cases} cases of each of 3 kernels");
                    });
                }
            });
        }

        /// Windows at every pair of source and destination alignments within
        /// a cache line, against both fences: sources that share one offset
        /// (which the GFNI levels load aligned) and sources that do not.
        #[test]
        fn windows_at_every_alignment_at_the_fence() {
            let mut rng = Rng(0x0FF5_E70F_CAC4_E111);
            let ns = [1usize, 2, 3, 4, 5, 8, 9, 17];
            // Around every threshold of `align_min`, and the payload sizes.
            let lens = [
                48usize, 63, 64, 65, 188, 255, 256, 257, 319, 511, 512, 513, 564, 1023, 1024, 1025,
                1200, 1316, 1456,
            ];
            let nmax = ns[ns.len() - 1];
            let pool: Vec<Vec<u8>> = (0..nmax).map(|_| rng.bytes(MAX)).collect();
            let base = rng.bytes(MAX);
            let sf: Vec<Fence> = (0..nmax).map(|_| Fence::new()).collect();
            let df = Fence::new();
            let step = if cfg!(debug_assertions) { 13 } else { 1 };
            for (ni, &n) in ns.iter().enumerate() {
                for (li, &len) in lens.iter().enumerate() {
                    let coeffs: Vec<u8> = (0..n).map(|_| (rng.next() >> 9) as u8).collect();
                    let full: Vec<&[u8]> = pool[..n].iter().map(|p| &p[..len]).collect();
                    let mut want = [vec![0u8; len], base[..len].to_vec()];
                    ref_window(&mut want[0], &full, &coeffs, true);
                    ref_window(&mut want[1], &full, &coeffs, false);
                    for spad in ((ni + li) % step..LINE).step_by(step) {
                        // Even and odd placements take turns at the two
                        // fences; offsets shared, then spread by 36 bytes.
                        for (high, spread) in [(true, 0), (false, 0), (spad % 2 == 0, 36)] {
                            let srcs: Vec<&[u8]> = (0..n)
                                .map(|k| {
                                    let b = sf[k].at(high, (spad + k * spread) % LINE, len);
                                    b.copy_from_slice(&pool[k][..len]);
                                    &*b
                                })
                                .collect();
                            for dpad in ((spad + ni) % step..LINE).step_by(step) {
                                for lv in vector_levels() {
                                    for copy in [true, false] {
                                        let dst = df.at(high, dpad, len);
                                        dst.copy_from_slice(&base[..len]);
                                        // SAFETY: `lv` is supported.
                                        unsafe {
                                            if copy {
                                                mul_sum_copy_lv(lv, dst, &srcs, &coeffs);
                                            } else {
                                                mul_sum_add_lv(lv, dst, &srcs, &coeffs);
                                            }
                                        }
                                        assert!(
                                            *dst == want[!copy as usize][..],
                                            "{lv:?} n={n} len={len} copy={copy} high={high} spread={spread} \
                                             src pad={spad} dst pad={dpad}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        /// Every coefficient in every lane of every multi-source kernel, at a
        /// length with a tail and one that takes the shifted loops.
        #[test]
        fn every_coefficient_in_every_lane() {
            let mut rng = Rng(0x1A4E_C0EF_F1C1_E475);
            let pool: Vec<Vec<u8>> = (0..8).map(|_| rng.bytes(MAX)).collect();
            let base = rng.bytes(MAX);
            let sf: Vec<Fence> = (0..8).map(|_| Fence::new()).collect();
            let df = Fence::new();
            for n in 2..=8usize {
                for len in [77usize, 1316] {
                    let srcs: Vec<&[u8]> = (0..n)
                        .map(|k| {
                            let b = sf[k].at(true, 0, len);
                            b.copy_from_slice(&pool[k][..len]);
                            &*b
                        })
                        .collect();
                    for c in 0..=255u8 {
                        // Lane `k` runs through all 256 values as `c` does.
                        let coeffs: Vec<u8> = (0..n as u8)
                            .map(|k| c.wrapping_add(k.wrapping_mul(37)))
                            .collect();
                        let mut want = base[..len].to_vec();
                        ref_window(&mut want, &srcs, &coeffs, false);
                        for lv in vector_levels() {
                            let dst = df.at(true, 0, len);
                            dst.copy_from_slice(&base[..len]);
                            // SAFETY: `lv` is supported.
                            unsafe { mul_sum_add_lv(lv, dst, &srcs, &coeffs) };
                            assert!(*dst == want[..], "{lv:?} n={n} len={len} c={c}");
                        }
                    }
                }
            }
        }
    }

    /// [`Level::GfniVl`] promises to stay off 512-bit registers. Nothing in its
    /// output shows whether it does (the compiler once broke the promise in
    /// the window driver), so this reads the machine code of this very test
    /// binary. Only optimised builds can fail it.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn gfni_vl_has_no_512_bit_instruction() {
        use std::io::{BufRead, BufReader};
        let child = std::process::Command::new("objdump")
            .args(["-d", "--no-show-raw-insn"])
            .arg(std::env::current_exe().unwrap())
            .stdout(std::process::Stdio::piped())
            .spawn();
        let Ok(mut child) = child else {
            println!("skipped: no objdump on this machine");
            return;
        };
        let mut bad = Vec::new();
        // To show that the names still match and a 512-bit register is seen:
        // this level's window drivers, its instructions on 256-bit registers,
        // and the 512-bit ones of the level that is meant to have them.
        let (mut drivers, mut narrow, mut wide) = (0, 0, 0);
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let (mut func, mut line) = (String::new(), String::new());
        while out.read_line(&mut line).unwrap() > 0 {
            if line.ends_with(">:\n") {
                func.clear();
                func.push_str(line.trim_end());
                drivers += (func.contains("7gfni_vl") && func.contains("win_")) as usize;
            } else if func.contains("7gfni_vl") {
                narrow += line.contains("%ymm") as usize;
                if line.contains("%zmm") {
                    bad.push(format!("{func} {}", line.trim()));
                }
            } else if func.contains("7gfni512") {
                wide += line.contains("%zmm") as usize;
            }
            line.clear();
        }
        assert!(child.wait().unwrap().success());
        assert!(
            drivers >= 2 && narrow > 0 && wide > 0,
            "{drivers} {narrow} {wide}"
        );
        assert!(
            bad.is_empty(),
            "512-bit instructions in GfniVl:\n{}",
            bad.join("\n")
        );
    }

    /// The shifted loops are entered exactly for sources that share a
    /// misalignment: `align_min` always leaves room for a head vector and a
    /// tail that do not meet.
    #[test]
    fn align_min_leaves_two_vectors() {
        for width in [32usize, 64] {
            for n in 1..=8 {
                assert!(align_min(width, n) >= 2 * width);
            }
        }
    }
}
