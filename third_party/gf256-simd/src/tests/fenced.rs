//! Kernels on buffers fenced by inaccessible pages, so that a kernel that reads
//! or writes one byte too far is killed instead of going unnoticed.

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
    let what = |op: &str| format!("{op} {lv:?} c={c} len={len} (high, src pad, dst pad)={place:?}");
    dst.copy_from_slice(&base[..len]);
    // SAFETY: `vector_levels` yields supported levels only.
    unsafe { mul_add_lv(lv, dst, src, c) };
    assert!(*dst == sum[..len], "{}", what("mul_add"));
    dst.copy_from_slice(&base[..len]);
    // SAFETY: `vector_levels` yields supported levels only.
    unsafe { mul_copy_lv(lv, dst, src, c) };
    assert!(*dst == prod[..len], "{}", what("mul_copy"));
    dst.copy_from_slice(src);
    // SAFETY: `vector_levels` yields supported levels only.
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
            .args(["--exact", "tests::fenced::a_step_over_the_fence_is_fatal"])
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
        48usize, 63, 64, 65, 188, 255, 256, 257, 319, 511, 512, 513, 564, 1023, 1024, 1025, 1200,
        1316, 1456,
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
