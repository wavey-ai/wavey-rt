//! No kernel reads or writes outside the slices it was given.
//!
//! Every buffer ends exactly where an inaccessible page begins, or begins
//! exactly where one ends, so a single stray byte is a crash. Guard bytes
//! around a buffer would only catch stray writes.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64",
    not(miri)
))]

mod common;
use common::{slow_sum, Rng};
use gf256_simd::*;
use std::ffi::{c_int, c_long, c_void};

extern "C" {
    fn mmap(
        a: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: i64,
    ) -> *mut c_void;
    fn mprotect(a: *mut c_void, len: usize, prot: c_int) -> c_int;
    fn sysconf(name: c_int) -> c_long;
}
const PROT_NONE: c_int = 0;
const PROT_READ_WRITE: c_int = 3;
const MAP_PRIVATE: c_int = 2;
#[cfg(target_os = "linux")]
const MAP_ANON: c_int = 0x20;
#[cfg(not(target_os = "linux"))]
const MAP_ANON: c_int = 0x1000;
#[cfg(target_os = "linux")]
const SC_PAGESIZE: c_int = 30;
#[cfg(not(target_os = "linux"))]
const SC_PAGESIZE: c_int = 29;

/// One accessible page between two inaccessible ones (leaked: test process).
struct Page(*mut u8, usize);
impl Page {
    fn new() -> Page {
        // SAFETY: plain POSIX calls on a fresh private mapping.
        unsafe {
            let page = sysconf(SC_PAGESIZE) as usize;
            assert!(page.is_power_of_two());
            let flags = MAP_PRIVATE | MAP_ANON;
            let p = mmap(std::ptr::null_mut(), 3 * page, PROT_NONE, flags, -1, 0);
            assert_ne!(p as isize, -1, "mmap");
            let mid = p.cast::<u8>().add(page);
            assert_eq!(mprotect(mid.cast(), page, PROT_READ_WRITE), 0);
            Page(mid, page)
        }
    }
    /// The first or the last `data.len()` bytes of the page, holding `data`.
    fn put(&mut self, data: &[u8], at_end: bool) -> &mut [u8] {
        assert!(data.len() <= self.1);
        let off = if at_end { self.1 - data.len() } else { 0 };
        // SAFETY: inside the accessible page, borrowed from `self`.
        let s = unsafe { std::slice::from_raw_parts_mut(self.0.add(off), data.len()) };
        s.copy_from_slice(data);
        s
    }
}

#[test]
fn kernels_stay_inside_their_slices() {
    let mut rng = Rng(0x4528_21E6_38D0_1377);
    let mut dst = Page::new();
    let mut pages: Vec<Page> = (0..34).map(|_| Page::new()).collect();
    let data: Vec<Vec<u8>> = (0..35).map(|_| rng.bytes(1500)).collect();
    let lens = (0..=140).chain([188, 203, 511, 512, 513, 527, 539, 564, 1316, 1331, 1456]);
    for lv in supported_levels() {
        assert!(set_level(lv));
        for len in lens.clone() {
            for at_end in [true, false] {
                for n in [1usize, 2, 3, 4, 5, 6, 7, 8, 9, 13, 21, 34] {
                    if n > 9 && len < 500 && len % 9 != 0 {
                        continue;
                    }
                    let coeffs = rng.bytes(n);
                    // Every fifth source is shorter, from nine sources up.
                    let short = |k: usize| if n >= 9 && k % 5 == 3 { len / 2 } else { len };
                    let srcs: Vec<&[u8]> = pages[..n]
                        .iter_mut()
                        .enumerate()
                        .map(|(k, p)| &*p.put(&data[k][..short(k)], at_end))
                        .collect();
                    let base = &data[34][..len];
                    let d = dst.put(base, at_end);
                    mul_sum_add(d, &srcs, &coeffs);
                    assert!(*d == slow_sum(base, &srcs, &coeffs), "{lv:?} n={n} {len}");
                    let d = dst.put(base, at_end);
                    mul_sum_copy(d, &srcs, &coeffs);
                    let zero = vec![0; len];
                    assert!(*d == slow_sum(&zero, &srcs, &coeffs), "{lv:?} n={n} {len}");
                }
                let src = &*pages[0].put(&data[0][..len], at_end);
                for c in [1u8, 77] {
                    let base = &data[34][..len];
                    let d = dst.put(base, at_end);
                    mul_add(d, src, c);
                    assert!(*d == slow_sum(base, &[src], &[c]));
                    let want = slow_sum(&vec![0; len], &[src], &[c]);
                    let d = dst.put(base, at_end);
                    mul_copy(d, src, c);
                    assert!(*d == want);
                    let d = dst.put(src, at_end);
                    mul_assign(d, c);
                    assert!(*d == want);
                }
            }
        }
    }
}
