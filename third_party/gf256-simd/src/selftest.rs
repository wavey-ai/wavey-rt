//! The self-test that every level must pass before it can be selected.

use crate::dispatch::*;
use crate::field::mul;
use crate::level::Level;

// The self-test workload: a fixed list of kernel calls over a fixed pool of
// bytes. The expected output is computed when the crate is compiled, by the
// log/exp reference multiply, so the run-time check is the kernels plus one
// comparison and never runs scalar code.

/// Which entry point a self-test case goes through.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum StOp {
    /// `mul_sum_add` / `mul_sum_copy` (direct small windows, the window
    /// driver, the many-source kernels).
    Sum,
    /// `mul_add` / `mul_copy`.
    One,
    /// `mul_assign`, in place.
    Assign,
    /// `mul_add_16_sum`.
    Prefix,
}

/// One self-test case: `n` sources into `len` bytes of output.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StCase {
    pub(crate) op: StOp,
    /// The `=` form (output never read) instead of `^=`.
    pub(crate) copy: bool,
    pub(crate) n: u16,
    pub(crate) len: u16,
    /// 0: every source is `len` bytes; 1: source `k` is `k / 16` of `len`
    /// shorter (a staircase); 2: every seventh source is about half of `len`.
    pub(crate) rag: u8,
    /// Source `k` is multiplied by `c0 + k * cstep` (wrapping).
    pub(crate) c0: u8,
    pub(crate) cstep: u8,
    /// Every source sits [`ST_SLOT_AT`] bytes past a 64-byte boundary, like
    /// the slots of one ring buffer, instead of at an offset of its own.
    pub(crate) slots: bool,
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

pub(crate) const ST_CASES: [StCase; 34] = [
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
    st(StOp::Sum, false, 4, 203, 0, 7, 124),
    st(StOp::Sum, true, 4, 203, 0, 9, 68),
    // Single-source and in-place kernels.
    st(StOp::One, false, 1, 203, 0, 2, 0),
    st(StOp::One, true, 1, 203, 0, 0x1D, 0),
    st(StOp::Assign, true, 1, 90, 0, 142, 0),
    st(StOp::One, false, 1, 150, 0, 255, 0),
    st(StOp::One, true, 1, 150, 0, 200, 0),
    st(StOp::Assign, true, 1, 203, 0, 3, 0),
    st(StOp::One, true, 1, 7, 0, 173, 0),
    // Coefficient 1: the XOR kernel, which `mul_add_lv` uses from 128 bytes on.
    st(StOp::One, false, 1, 333, 0, 1, 0),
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
pub(crate) const ST_POOL_LEN: usize = 2304;
/// Offset of the [`StCase::slots`] sources from a cache line (and so from any
/// vector boundary).
const ST_SLOT_AT: usize = 21;
/// What the output holds before a case runs.
pub(crate) const ST_FILL: u8 = 0x5A;
/// Bytes of output over all cases.
pub(crate) const ST_TOTAL: usize = {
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
pub(crate) const fn st_src(case: &StCase, k: usize) -> (usize, usize) {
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

pub(crate) const fn st_coef(case: &StCase, k: usize) -> u8 {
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
pub(crate) struct CacheAligned<const N: usize>(pub(crate) [u8; N]);

pub(crate) static ST_POOL: CacheAligned<ST_POOL_LEN> = CacheAligned(st_pool());
pub(crate) static ST_EXPECT: [u8; ST_TOTAL] = st_expect();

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
pub(crate) fn st_matches(level: Level, expect: &[u8; ST_TOTAL]) -> bool {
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
/// activated. The reference result is computed when the crate is compiled, so
/// the check runs the kernels once and compares. [`set_level`] and the first
/// use of any kernel call it.
///
/// [`set_level`]: crate::set_level
#[cold]
pub fn self_test(level: Level) -> bool {
    #[cfg(test)]
    if crate::tests::Broken::contains(level) {
        return false;
    }
    st_matches(level, &ST_EXPECT)
}
