//! What is left on the stack. Run it with `--release`.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]

use secret_bytes::{wipe_stack, with_clean_stack, Mask};
use std::hint::black_box;
use test_support::residue::{after_a_table, left_behind};

const SECRETS: [[u8; 72]; 2] = [[0x5A; 72], [0xC3; 72]];

/// Leaves a copy of the secret.
#[inline(never)]
fn careless(secret: &[u8; 72]) -> u8 {
    let copy = black_box(*secret);
    copy[3]
}

/// The same `DEEP` bytes further down.
#[inline(never)]
fn careless_further_down<const DEEP: usize>(secret: &[u8; 72]) -> u8 {
    let room = black_box([0u8; DEEP]);
    careless(secret) ^ room[5]
}

/// Runs that and then wipes as much as `N`.
fn careless_then_wipe<const DEEP: usize, const N: usize>() -> usize {
    let mut out = 0;
    let left = left_behind(SECRETS, |s| {
        out = careless_further_down::<DEEP>(s);
        if N > 0 {
            wipe_stack::<N>();
        }
    });
    assert_eq!(out, 0xC3);
    left.len()
}

#[test]
fn wipe_stack_wipes_the_stack() {
    assert!(careless_then_wipe::<16, 0>() >= 4 * 9);
    assert!(careless_then_wipe::<3000, 0>() >= 4 * 9);
    // Not far enough.
    assert!(careless_then_wipe::<3000, 512>() >= 4 * 9);
    assert_eq!(careless_then_wipe::<16, 1024>(), 0);
    assert_eq!(careless_then_wipe::<3000, 8192>(), 0);
    assert_eq!(careless_then_wipe::<30_000, 65_536>(), 0);
}

/// What is on the stack of a closure is wiped too, which `wipe_stack` by itself
/// could not do.
#[test]
fn with_clean_stack_cleans_up_after_a_closure() {
    let mut out = 0;
    let work = |s: &[u8; 72]| {
        let copy = black_box(*s);
        copy[1]
    };
    let left = left_behind(SECRETS, |s| {
        out = work(s);
        wipe_stack::<1024>();
    });
    assert!(left.len() >= 4 * 9);
    // The answer goes through a reference, as the documentation says it should. As the
    // result of the closure it is one byte in a register, with whatever is in the bits above:
    // three more bytes of the secret, when Rust 1.92 builds for size and x86-64-v3.
    let left = left_behind(SECRETS, |s| with_clean_stack::<1024, _>(|| out = work(s)));
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(out, 0xC3);
}

/// The zeroes are where they should be also if the wipe is the last thing that a function
/// with a large frame does: see `after_a_table`.
#[test]
fn the_wipe_comes_before_the_frame_is_given_up() {
    let mut out = 0;
    let left = left_behind(SECRETS, |s| {
        after_a_table(|| {
            out = careless(s);
            wipe_stack::<1024>();
        });
    });
    assert!(left.is_empty(), "wipe_stack: {left:?}");
    let left = left_behind(SECRETS, |s| {
        after_a_table(|| with_clean_stack::<1024, _>(|| out = careless(s)));
    });
    assert!(left.is_empty(), "with_clean_stack: {left:?}");
    assert_eq!(out, 0xC3);
}

/// Each by itself. Many of them in one function may need more registers than there
/// are, as anything may. (And `look_up` does by itself, for its index, when Rust
/// 1.92 builds for size without LTO: this test fails there.)
#[test]
fn comparing_and_selecting_needs_no_stack() {
    let nothing = |what: &str, call: &mut dyn FnMut(&[u8; 72])| {
        let left = left_behind(SECRETS, call);
        assert!(left.is_empty(), "{what}: {left:?}");
    };
    let mut answer = Mask::NO;
    nothing("equal_bytes", &mut |s| {
        answer = Mask::equal_bytes(s, &SECRETS[0])
    });
    nothing("all_zero", &mut |s| answer = Mask::all_zero(s));
    nothing("less", &mut |s| {
        answer = Mask::less(s[2].into(), s[3].into())
    });
    // (All that is written to lies here, not on the stack that is searched.)
    let (mut a, mut b, mut c) = ([0u8; 72], [0u64; 9], [0u8; 72]);
    nothing("assign", &mut |s| {
        Mask::from_bit(s[0].into()).assign(&mut a, s)
    });
    nothing("swap", &mut |s| {
        Mask::from_bit(s[0].into()).swap(&mut a, &mut c)
    });
    let mut table = [[0u64; 9]; 4];
    table[2] = [3; 9];
    nothing("look_up", &mut |s| {
        Mask::look_up(&table, (s[4] % 4).into(), &mut b)
    });
    let _ = black_box((answer, a, b, c));
}
