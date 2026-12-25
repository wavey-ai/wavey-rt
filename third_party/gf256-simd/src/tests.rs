//! White-box tests: every kernel of every level this CPU supports against the
//! log/exp reference.

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
use crate::aarch64::{arm, neon, neon_clmul};
use crate::dispatch::*;
use crate::field::{nib, GF_AFFINE};
use crate::kernel::*;
use crate::level::{amd_family, choose, wide_vectors_for, Active, Vendor};
use crate::scalar::{self, mul_add_scalar, mul_assign_scalar};
use crate::selftest::*;
use crate::*;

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

/// Levels that fail [`self_test`] on this thread, as they would on a CPU that
/// computes something else, until this value is dropped.
pub(crate) struct Broken;
std::thread_local! {
    static BROKEN: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
}
impl Broken {
    fn insert(&self, level: Level) {
        BROKEN.with(|b| b.set(b.get() | 1 << level as u8));
    }
    pub(crate) fn contains(level: Level) -> bool {
        BROKEN.with(|b| b.get() & 1 << level as u8 != 0)
    }
}
impl Drop for Broken {
    fn drop(&mut self) {
        BROKEN.with(|b| b.set(0));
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

    let mut want = base.to_vec();
    ref_add(&mut want, s[0], c[0]);
    let mut g = Guarded::new(base);
    // SAFETY: `lv` comes from `supported_levels()`.
    unsafe { mul_add_lv(lv, g.dst(), s[0], c[0]) };
    g.check(&want, &what("mul_add"));

    let mut want = vec![0u8; len];
    ref_add(&mut want, s[0], c[0]);
    let mut g = Guarded::new(base);
    // SAFETY: `lv` comes from `supported_levels()`.
    unsafe { mul_copy_lv(lv, g.dst(), s[0], c[0]) };
    g.check(&want, &what("mul_copy"));

    let mut g = Guarded::new(s[0]);
    // SAFETY: `lv` comes from `supported_levels()`.
    unsafe { mul_assign_lv(lv, g.dst(), c[0]) };
    g.check(&want, &what("mul_assign"));

    let mut want = base.to_vec();
    for k in 0..4 {
        ref_add(&mut want, s[k], c[k]);
    }
    let mut g = Guarded::new(base);
    // SAFETY: `lv` comes from `supported_levels()`.
    unsafe { mul_sum_add_lv(lv, g.dst(), &s, &c) };
    g.check(&want, &what("four-source mul_sum_add"));

    let mut want = vec![0u8; len];
    for k in 0..4 {
        ref_add(&mut want, s[k], c[k]);
    }
    let mut g = Guarded::new(base);
    // SAFETY: `lv` comes from `supported_levels()`.
    unsafe { mul_sum_copy_lv(lv, g.dst(), &s, &c) };
    g.check(&want, &what("four-source mul_sum_copy"));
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
/// vector width, batch size, load alignment and tail strategy, with every "instruction"
/// modelled bit-exactly in portable code. This exercises the eight-source
/// kernels, the `BATCH = 8` window paths and the masked-tail logic on machines
/// without those instructions.
struct Model<const W: usize>;
std::thread_local! {
    /// Loads by [`Model`] that touched two cache lines.
    static CROSSINGS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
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
        core::ptr::read_unaligned(p as *const [u8; W])
    }
    unsafe fn store(p: *mut u8, v: [u8; W]) {
        core::ptr::write_unaligned(p as *mut [u8; W], v)
    }
    unsafe fn zero() -> [u8; W] {
        [0; W]
    }
    unsafe fn xor(a: [u8; W], b: [u8; W]) -> [u8; W] {
        core::array::from_fn(|i| a[i] ^ b[i])
    }
    unsafe fn mul(k: u64, v: [u8; W]) -> [u8; W] {
        core::array::from_fn(|i| gf2p8affine_model(v[i], k))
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
                g.check(
                    &want,
                    &format!("model in-place wide={wide} c={c} len={len}"),
                );
            }
        }
        let block: [u8; 16] = pool[1][..16].try_into().unwrap();
        let init: [u8; 16] = pool[2][..16].try_into().unwrap();
        let mut want = init;
        ref_add(&mut want, &block, c);
        let mut got = init;
        // SAFETY: portable model.
        unsafe { prefix_sum::<Model<16>, _>(&mut got, core::iter::once((c, block))) };
        assert_eq!(got, want, "model prefix c={c}");
    }
}

/// The point of [`Backend::ALIGN`], which no comparison of outputs can see:
/// sources that share one offset from a cache line are read without crossing
/// lines, but for the one head vector per source, and packets lying back to
/// back, which share none, are read plainly.
#[test]
fn sources_sharing_an_offset_are_loaded_aligned() {
    fn crossings<const W: usize>(chunk: &[u8], first: usize, stride: usize, len: usize) -> usize {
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
    // Slots of 1472 bytes, 16 bytes off a line: one 64-byte head per source; a
    // 32-byte one stays in its line.
    assert_eq!(crossings::<64>(chunk, 16, 1472, len), 8);
    assert_eq!(crossings::<32>(chunk, 16, 1472, len), 0);
    // On the boundary there is nothing to shift.
    assert_eq!(crossings::<64>(chunk, 0, 1472, len), 0);
    // One buffer cut every 1316 bytes: no shift can align all eight packets, so
    // none is tried, and each of the 20 whole vectors of each packet crosses.
    assert_eq!(crossings::<64>(chunk, 16, len, len), 8 * 20);
}

#[test]
fn self_test_accepts_every_supported_level() {
    for &lv in Level::ALL {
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
    assert!(
        want == ST_EXPECT,
        "compile-time expectation differs from the reference"
    );

    let mut off = 0;
    for (i, case) in ST_CASES.iter().enumerate() {
        let len = case.len as usize;
        for at in [off, off + len / 2, off + len - 1] {
            let mut wrong = ST_EXPECT;
            wrong[at] ^= 0x01;
            for lv in supported_levels() {
                assert!(
                    !st_matches(lv, &wrong),
                    "{lv:?} accepted a wrong byte in case {i} {case:?}"
                );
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
    let full = |c: &StCase| {
        (0..c.n as usize)
            .filter(|&k| st_src(c, k).1 >= c.len as usize)
            .count()
    };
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
        assert!(sums().any(|c| c.copy == copy
            && (1..=SMALL_MAX).contains(&(c.n as usize))
            && full(c) == c.n as usize));
        assert!(sums().any(|c| c.copy == copy
            && c.n as usize > MAX_BATCH
            && c.n % 8 != 0
            && full(c) == c.n as usize));
        assert!(sums().any(|c| c.copy == copy && c.rag == 1 && full(c) < c.n as usize));
        assert!(ST_CASES.iter().any(|c| c.op == StOp::One && c.copy == copy));
    }
    // Many-source kernels: all full-length, and with shorter sources left
    // over, both above the carry-less kernel's thresholds.
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        let big = |c: &&StCase| {
            full(c) >= neon_clmul::MIN_SOURCES
                && c.len as usize >= neon_clmul::MIN_LEN
                && c.len % 16 != 0
        };
        assert!(sums()
            .filter(big)
            .any(|c| !c.copy && full(c) == c.n as usize));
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
    // The XOR kernel: one whole step of four 64-byte vectors, a vector, and a
    // last one that overlaps it.
    assert!(ST_CASES.iter().any(|c| c.op == StOp::One
        && !c.copy
        && c.c0 == 1
        && c.len > 256 + 64
        && c.len % 16 != 0));
    // Two full batches of full-length sources, which the levels with
    // `DIRECT` take without staging: `=` then `^=`, and `^=` twice.
    for copy in [false, true] {
        assert!(
            sums()
                .any(|c| c.copy == copy && c.n as usize > 2 * MAX_BATCH && full(c) == c.n as usize),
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
    // Zen 5c, Zen 4, Zen 3, Sapphire Rapids.
    for ((vendor, signature), family) in [
        (EPYC_9845, 0x1A),
        (EPYC_9654, 0x19),
        (EPYC_7713, 0x19),
        (XEON_8480, 0),
    ] {
        assert_eq!(amd_family(vendor, signature), family);
    }
    assert_eq!(amd_family(INTEL, 0x00B1_0F10), 0);
    assert_eq!(amd_family(AMD, 0x0000_0623), 6);
}

/// CPUID vendor strings and signatures of real CPUs.
const AMD: Vendor = (0x6874_7541, 0x6974_6E65, 0x444D_4163);
const INTEL: Vendor = (0x756E_6547, 0x4965_6E69, 0x6C65_746E);
const EPYC_9845: (Vendor, u32) = (AMD, 0x00B1_0F10);
const EPYC_9654: (Vendor, u32) = (AMD, 0x00A1_0F11);
const EPYC_7713: (Vendor, u32) = (AMD, 0x00A0_0F11);
const XEON_8480: (Vendor, u32) = (INTEL, 0x000C_06F2);

/// 512-bit vectors are the default on AMD family 1Ah only: not on Zen 4, Zen 3
/// or Intel, and not on families that do not exist yet.
#[test]
fn wide_vectors_are_for_the_measured_family_only() {
    // The one measured, then the same family by assumption: a mobile Zen 5
    // (model 24h).
    assert!(wide_vectors_for(EPYC_9845.0, EPYC_9845.1));
    assert!(wide_vectors_for(AMD, 0x00B2_0F40));
    for (vendor, signature) in [EPYC_9654, EPYC_7713, XEON_8480] {
        assert!(!wide_vectors_for(vendor, signature));
    }
    for ext in (0..=0xFFu32).filter(|&e| e != 0x0B) {
        assert!(
            !wide_vectors_for(AMD, (ext << 20) | 0x1_0F10),
            "extended family {ext:#x}"
        );
    }
    // AMD's signature under another vendor.
    assert!(!wide_vectors_for(INTEL, EPYC_9845.1));
}

/// The levels of x86, best first, as [`detect`] documents them.
const X86: [Level; 5] = [
    Level::Gfni512,
    Level::GfniVl,
    Level::Gfni,
    Level::Avx2,
    Level::Ssse3,
];

/// What is chosen on CPUs that are not at hand.
#[test]
fn the_choice_on_other_cpus() {
    let pick = |supported: &[Level], broken: &[Level], cpu: (Vendor, u32)| {
        choose(
            |l| l == Level::Scalar || supported.contains(&l),
            |l| {
                assert!(supported.contains(&l), "{l:?}: tested although unsupported");
                !broken.contains(&l)
            },
            || cpu,
        )
    };
    let no_avx512 = &X86[2..];
    // Zen 5, the order it falls back in, and Zen 4 and Sapphire Rapids, which
    // have the same instructions.
    assert_eq!(pick(&X86, &[], EPYC_9845), Level::Gfni512);
    for n in 1..5 {
        assert_eq!(pick(&X86, &X86[..n], EPYC_9845), X86[n]);
    }
    assert_eq!(pick(&X86, &X86, EPYC_9845), Level::Scalar);
    assert_eq!(pick(&X86, &[], EPYC_9654), Level::GfniVl);
    assert_eq!(pick(&X86, &[], XEON_8480), Level::GfniVl);
    assert_eq!(pick(&X86, &[Level::GfniVl], XEON_8480), Level::Gfni);
    // GFNI without AVX-512, AVX2 without GFNI, neither.
    assert_eq!(pick(no_avx512, &[], (INTEL, 0x000B_0671)), Level::Gfni);
    assert_eq!(pick(&X86[3..], &[], EPYC_7713), Level::Avx2);
    assert_eq!(pick(&X86[4..], &[], (INTEL, 0x0002_06A7)), Level::Ssse3);
    assert_eq!(pick(&[], &[], (INTEL, 0)), Level::Scalar);
    // Every combination: the first in the order that is supported and works.
    for supported in 0..32u32 {
        for broken in 0..32u32 {
            let set = |bits: u32| -> Vec<Level> {
                (0..5)
                    .filter(|i| bits >> i & 1 != 0)
                    .map(|i| X86[i])
                    .collect()
            };
            let (has, bad) = (set(supported), set(broken));
            for cpu in [EPYC_9845, EPYC_9654, XEON_8480] {
                let want = has
                    .iter()
                    .copied()
                    .filter(|l| cpu == EPYC_9845 || *l != Level::Gfni512)
                    .find(|l| !bad.contains(l))
                    .unwrap_or(Level::Scalar);
                assert_eq!(pick(&has, &bad, cpu), want, "{has:?} {bad:?} {cpu:?}");
            }
        }
    }
    let arm = [Level::Neon, Level::NeonClmul];
    let want = arm[cfg!(target_vendor = "apple") as usize];
    assert_eq!(pick(&arm, &[], ((0, 0, 0), 0)), want);
    // CPUID traps in a virtual machine: only asked where it matters.
    let asked = core::cell::Cell::new(0);
    let cpuid = || {
        asked.set(asked.get() + 1);
        EPYC_7713
    };
    choose(|l| no_avx512.contains(&l), |_| true, cpuid);
    assert_eq!(asked.get(), 0);
    choose(|l| X86.contains(&l), |_| true, cpuid);
    assert_eq!(asked.get(), 1);
}

/// On this CPU: a level that fails its self-test is neither detected nor
/// accepted, and the next one in the documented order takes its place.
#[test]
fn a_level_that_fails_its_self_test_is_never_used() {
    let mut order = Vec::new();
    let broken = Broken;
    loop {
        let lv = detect();
        order.push(lv);
        if lv == Level::Scalar {
            break;
        }
        assert!(self_test(lv));
        broken.insert(lv);
        assert!(!self_test(lv));
        assert!(!set_level(lv), "{lv:?}");
    }
    drop(broken);
    assert_eq!(detect(), order[0]);
    // The order, less the 512-bit level where it is opt-in.
    let mut want: Vec<Level> = X86.into_iter().filter(|l| l.is_supported()).collect();
    if order[0] != Level::Gfni512 {
        want.retain(|&l| l != Level::Gfni512);
    }
    if cfg!(all(target_arch = "aarch64", target_feature = "neon")) {
        want.push([Level::Neon, Level::NeonClmul][cfg!(target_vendor = "apple") as usize]);
    }
    want.push(Level::Scalar);
    assert_eq!(order, want);
}

/// The stored level: a refused one changes nothing, and one set while the
/// first use is still detecting is not overwritten by what that finds.
#[test]
fn a_level_set_during_detection_wins() {
    let unused = || -> Level { unreachable!("detected twice") };
    let active = Active::new();
    assert!(!active.resolved());
    let got = active.get(|| {
        assert!(active.set(Level::Avx2, |_| true));
        Level::Scalar
    });
    assert_eq!(got, Level::Avx2);
    assert_eq!(active.get(unused), Level::Avx2);

    let active = Active::new();
    assert!(!active.set(Level::Avx2, |_| false));
    assert!(!active.resolved());
    assert_eq!(active.get(|| Level::Ssse3), Level::Ssse3);
    assert!(!active.set(Level::Avx2, |_| false));
    assert_eq!(active.get(unused), Level::Ssse3);
    for &lv in Level::ALL {
        assert!(active.set(lv, |l| l == lv));
        assert_eq!(active.get(unused), lv);
    }
}

/// A level missing from [`Level::ALL`] would be left out of every test that
/// runs all levels, and could not be named.
#[test]
fn every_level_is_listed_once() {
    // A new level does not compile until it has a place in this chain.
    let next = |l: &Level| match l {
        Level::Scalar => Some(Level::Neon),
        Level::Neon => Some(Level::NeonClmul),
        Level::NeonClmul => Some(Level::Ssse3),
        Level::Ssse3 => Some(Level::Avx2),
        Level::Avx2 => Some(Level::Gfni),
        Level::Gfni => Some(Level::GfniVl),
        Level::GfniVl => Some(Level::Gfni512),
        Level::Gfni512 => None,
    };
    let chain: Vec<Level> = core::iter::successors(Some(Level::Scalar), next).collect();
    assert_eq!(chain, Level::ALL);
}

#[test]
fn level_names_and_detection() {
    for &lv in Level::ALL {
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
    #[cfg(not(target_vendor = "apple"))]
    assert_ne!(detect(), Level::NeonClmul);
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    assert_eq!(
        detect(),
        if cfg!(target_vendor = "apple") {
            Level::NeonClmul
        } else {
            Level::Neon
        }
    );
    #[cfg(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ))]
    {
        // What the operating system says about the CPU, where it says it: the
        // rule must not be its own oracle.
        #[cfg(all(target_os = "linux", not(miri)))]
        if let Ok(info) = std::fs::read_to_string("/proc/cpuinfo") {
            let field = |name: &str| {
                let line = info.lines().find(|l| l.starts_with(name))?;
                Some(line.split_once(':')?.1.trim())
            };
            let zen5 =
                field("vendor_id") == Some("AuthenticAMD") && field("cpu family") == Some("26");
            assert_eq!(
                detect() == Level::Gfni512,
                zen5 && Level::Gfni512.is_supported()
            );
        }
        // Opting in works wherever the CPU has the instructions.
        for lv in [Level::Gfni, Level::GfniVl, Level::Gfni512] {
            assert_eq!(self_test(lv), lv.is_supported());
        }
    }
    assert!(level().is_supported());
    // Forcing an unsupported level is refused (other tests may switch
    // between supported levels concurrently, which is harmless).
    for bad in Level::ALL.iter().copied().filter(|l| !l.is_supported()) {
        assert!(!set_level(bad));
        assert_ne!(level(), bad);
    }
    assert!(set_level(level()));
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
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
    let lens = [
        511usize, 512, 513, 527, 528, 529, 543, 544, 545, 564, 1316, 1456, 1500,
    ];
    for lv in supported_levels() {
        for n in [
            7usize, 8, 9, 13, 19, 20, 21, 24, 25, 26, 31, 32, 33, 34, 63, 64, 65, 66, 97, 255,
        ] {
            for &len in &lens {
                if n > 34 && len % 16 == 0 && len != 544 {
                    continue;
                }
                for ragged in [false, true] {
                    let srcs: Vec<&[u8]> = (0..n)
                        .map(|k| {
                            let l = if ragged && k % 5 == 3 {
                                rng.below(len + 1)
                            } else {
                                len
                            };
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
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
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
        let coeffs: Vec<u8> = (0..5u8)
            .map(|k| c.wrapping_mul(k * 2 + 1).wrapping_add(k))
            .collect();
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
    lens.extend([
        188, 200, 564, 1315, 1316, 1317, 1331, 1455, 1456, 1471, 1500,
    ]);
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
                check_window(
                    lv,
                    &base[..len],
                    &srcs,
                    &coeffs,
                    &format!("n={n} len={len}"),
                );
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
        let c: [u8; N] =
            core::array::from_fn(|k| seed.wrapping_mul(k as u8 * 2 + 1).wrapping_add(k as u8));
        let p: [*const u8; N] = core::array::from_fn(|k| srcs[k].as_ptr());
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
            g.check(
                &want,
                &format!("kn batch={} n={N} len={len} copy={copy}", S::BATCH),
            );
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
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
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
    let lens = [
        1usize, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 100, 188, 564, 1316, 1331, 1456,
    ];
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
                check_window(
                    lv,
                    &base[..len],
                    &longer,
                    &coeffs,
                    &format!("{what} longer"),
                );
                // One short source: the driver's staircase.
                let mut short = exact.clone();
                let at = rng.below(n);
                short[at] = &pool[at][..rng.below(len)];
                assert!(!direct(lv, len, &short, &coeffs), "{what} short");
                check_window(lv, &base[..len], &short, &coeffs, &format!("{what} short"));
                // More sources than coefficients, and the reverse.
                let more: Vec<&[u8]> = pool[..n + 1].iter().map(|p| &p[..len]).collect();
                assert!(!direct(lv, len, &more, &coeffs), "{what} extra source");
                check_window(
                    lv,
                    &base[..len],
                    &more,
                    &coeffs,
                    &format!("{what} extra source"),
                );
                if n > 1 {
                    assert!(
                        !direct(lv, len, &exact[..n - 1], &coeffs),
                        "{what} extra coeff"
                    );
                    check_window(
                        lv,
                        &base[..len],
                        &exact[..n - 1],
                        &coeffs,
                        &format!("{what} extra coeff"),
                    );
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
                check_window(
                    lv,
                    &base[..77],
                    &srcs,
                    &coeffs[..n],
                    &format!("n={n} c={c}"),
                );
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
            unsafe { mul_add_16_sum_lv(lv, &mut got, core::iter::once((c, src))) };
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

        // Four sources, through the public sums.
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
        mul_sum_add(&mut got_add, &[&src, &s1, &s2, &s3], &[c0, c1, c2, c3]);
        mul_add_scalar(&mut ref_add, &src, c0);
        mul_add_scalar(&mut ref_add, &s1, c1);
        mul_add_scalar(&mut ref_add, &s2, c2);
        mul_add_scalar(&mut ref_add, &s3, c3);
        assert_eq!(got_add, ref_add, "four-source add mismatch len={len}");

        let mut got_copy = vec![0xEEu8; len];
        let mut ref_copy = vec![0u8; len];
        mul_sum_copy(&mut got_copy, &[&src, &s1, &s2, &s3], &[c0, c1, c2, c3]);
        mul_add_scalar(&mut ref_copy, &src, c0);
        mul_add_scalar(&mut ref_copy, &s1, c1);
        mul_add_scalar(&mut ref_copy, &s2, c2);
        mul_add_scalar(&mut ref_copy, &s3, c3);
        assert_eq!(got_copy, ref_copy, "four-source copy mismatch len={len}");
    }
}

/// The shifted loops against the reference, with buffers just large enough: a
/// small case of `fenced::windows_at_every_alignment_at_the_fence`, which also
/// runs under Miri.
#[test]
fn sources_sharing_an_offset_match_reference() {
    let mut rng = Rng(0x5A1F_7ED0_1005_0001);
    for (n, len) in [(1usize, 1100usize), (3, 1030), (8, 300)] {
        for shared in [true, false] {
            // Each source starts 16 bytes past a 64-byte boundary, or at an
            // offset of its own.
            let pool: Vec<Vec<u8>> = (0..n).map(|_| rng.bytes(len + 128)).collect();
            let srcs: Vec<&[u8]> = pool
                .iter()
                .enumerate()
                .map(|(k, p)| {
                    let pad = p.as_ptr().align_offset(64) + if shared { 16 } else { 5 * k + 1 };
                    &p[pad..pad + len]
                })
                .collect();
            let coeffs: Vec<u8> = (0..n).map(|_| (rng.next() >> 9) as u8 | 2).collect();
            let base = rng.bytes(len);
            for copy in [true, false] {
                let mut want = base.clone();
                ref_window(&mut want, &srcs, &coeffs, copy);
                for lv in supported_levels() {
                    let mut got = base.clone();
                    // SAFETY: `lv` is supported.
                    unsafe {
                        if copy {
                            mul_sum_copy_lv(lv, &mut got, &srcs, &coeffs);
                        } else {
                            mul_sum_add_lv(lv, &mut got, &srcs, &coeffs);
                        }
                    }
                    assert!(
                        got == want,
                        "{lv:?} n={n} len={len} shared={shared} copy={copy}"
                    );
                }
            }
        }
    }
}

/// [`Level::GfniVl`] promises to stay off 512-bit registers. Nothing in its
/// output shows whether it does (the compiler has broken the promise twice, in
/// the window driver and in the XOR loop), so this reads the machine code of
/// this very test binary: every function of that level and of those below it.
/// Only optimised builds can fail it.
#[cfg(all(target_os = "linux", target_arch = "x86_64", not(miri)))]
#[test]
fn narrow_levels_have_no_512_bit_instruction() {
    use std::io::{BufRead, BufReader};
    if cfg!(target_feature = "avx512f") {
        println!("skipped: the whole build may use AVX-512");
        return;
    }
    let child = std::process::Command::new("objdump")
        .args(["-d", "--no-show-raw-insn"])
        .arg(std::env::current_exe().unwrap())
        .stdout(std::process::Stdio::piped())
        .spawn();
    let Ok(mut child) = child else {
        println!("skipped: no objdump on this machine");
        return;
    };
    // The modules `gf256_simd::x86::*` as they appear in mangled symbols.
    // (`core::arch` has modules called `x86::gfni` and `x86::avx2` too.)
    let narrow = ["7gfni_vl", "4gfni", "4avx2", "5ssse3"];
    fn module(symbol: &str) -> &str {
        symbol.split("10gf256_simd3x86").nth(1).unwrap_or("")
    }
    let mut bad = Vec::new();
    // To show that the names still match and a 512-bit register is seen: the
    // functions found per level, the 256-bit instructions of `GfniVl`, and the
    // 512-bit ones of the level that is meant to have them.
    let mut functions = [0usize; 4];
    let (mut ymm, mut zmm) = (0, 0);
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let (mut func, mut line) = (String::new(), String::new());
    let mut at = None;
    while out.read_line(&mut line).unwrap() > 0 {
        if line.ends_with(">:\n") {
            func.clear();
            func.push_str(line.trim_end());
            at = narrow.iter().position(|m| module(&func).starts_with(m));
            if let Some(l) = at {
                functions[l] += 1;
            }
        } else if let Some(l) = at {
            ymm += (l == 0 && line.contains("%ymm")) as usize;
            if line.contains("%zmm") {
                bad.push(format!("{func} {}", line.trim()));
            }
        } else if module(&func).starts_with("7gfni512") {
            zmm += line.contains("%zmm") as usize;
        }
        line.clear();
    }
    assert!(child.wait().unwrap().success());
    // Every level has at least a kernel, `win_add` and `win_copy`.
    assert!(
        functions.iter().all(|&n| n >= 3) && ymm > 0 && zmm > 0,
        "{functions:?} {ymm} {zmm}"
    );
    assert!(
        bad.is_empty(),
        "512-bit instructions below Gfni512:\n{}",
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

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64",
    not(miri)
))]
mod fenced;
