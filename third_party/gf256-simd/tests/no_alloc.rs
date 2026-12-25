//! No function of the crate allocates, first use included.

use gf256_simd::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local!(static COUNT: Cell<usize> = const { Cell::new(0) });

struct Counting;
// SAFETY: forwards to the system allocator; the counter is a plain
// thread-local cell without a destructor.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        COUNT.with(|c| c.set(c.get() + 1));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}
#[global_allocator]
static A: Counting = Counting;

#[test]
fn nothing_allocates() {
    let bufs: Vec<Vec<u8>> = (0..40u8).map(|k| vec![k ^ 0x5A; 1500]).collect();
    let srcs: Vec<&[u8]> = bufs.iter().map(|b| &b[..]).collect();
    let coeffs: Vec<u8> = (0..40).map(|k| k * 5 + 1).collect();
    let mut dst = vec![0u8; 1500];
    let before = COUNT.with(Cell::get);
    assert!(before > 0, "the counter works");
    assert!(!level_resolved());
    mul_sum_copy(&mut dst, &srcs, &coeffs);
    for lv in supported_levels() {
        assert!(set_level(lv));
        for n in [0, 1, 4, 8, 9, 40] {
            mul_sum_add(&mut dst, &srcs[..n], &coeffs[..n]);
            mul_sum_copy(&mut dst, &srcs[..n], &coeffs[..n]);
        }
        mul_add(&mut dst, &bufs[0], 7);
        mul_copy(&mut dst, &bufs[0], 7);
        mul_assign(&mut dst, 7);
        xor_slice(&mut dst, &bufs[1]);
        mul_add_16_sum(&mut [0; 16], (0..9).map(|k| (k, [k; 16])));
    }
    assert_eq!(COUNT.with(Cell::get), before);
}
