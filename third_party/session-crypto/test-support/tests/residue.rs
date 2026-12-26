//! That the search of the stack finds what there is, and nothing else.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]

use std::hint::black_box;
use test_support::residue;

#[test]
fn finds_a_copy_of_the_secret() {
    let secrets = [1u8, 200].map(|c| core::array::from_fn::<u8, 64, _>(|i| c ^ i as u8));
    #[inline(never)]
    fn careless(secret: &[u8; 64]) -> u8 {
        let copy = black_box(*secret);
        copy[3]
    }
    let mut out = 0;
    let left = residue::left_behind(secrets, |s| out = careless(s));
    assert_eq!(out, 200 ^ 3);
    let of_the_secret = left.iter().filter(|l| l.first_is_part_of(&secrets[0]));
    assert!(of_the_secret.count() >= 4 * 8, "{left:?}");
    assert!(left
        .iter()
        .any(|l| l.is_part_of([&secrets[0], &secrets[1]])));
}

#[test]
fn finds_nothing_if_there_is_nothing() {
    let left = residue::left_behind([1u64, 2], |_| {
        black_box([7u64; 100]);
    });
    residue::assert_none(&left);
}

/// Whether what is wiped is as much as what was used.
#[test]
fn says_if_a_call_goes_deeper_than_it_wipes() {
    #[inline(never)]
    fn use_and_wipe<const USED: usize, const WIPED: usize>() {
        #[inline(never)]
        fn fill<const N: usize>(with: u8) {
            black_box([with; N]);
        }
        fill::<USED>(7);
        fill::<WIPED>(0);
    }
    let enough = residue::deeper_than_wiped(4000, use_and_wipe::<2000, 4000>);
    assert!(enough.is_some_and(|n| n <= residue::OF_THE_WIPE));
    let too_little = residue::deeper_than_wiped(4000, use_and_wipe::<4400, 4000>);
    assert!(too_little.is_some_and(|n| n > 300));
    let nothing = residue::deeper_than_wiped(4000, use_and_wipe::<4400, 100>);
    assert!(nothing.is_none());
}

/// A call that wipes its own part of the stack goes deeper than the one that made it wipes.
#[test]
fn what_a_function_further_down_has_wiped_counts() {
    #[inline(never)]
    fn fill<const N: usize>(with: u8) {
        black_box([with; N]);
    }
    #[inline(never)]
    fn further_down<const LAST: u8>() {
        let room = black_box([7u8; 3000]);
        fill::<3500>(7);
        fill::<4000>(LAST);
        black_box(&room);
    }
    let both = residue::deeper_than_wiped(3500, || {
        further_down::<0>();
        fill::<4000>(0);
    });
    assert!(both.is_some_and(|n| n <= residue::OF_THE_WIPE), "{both:?}");
    let one = residue::deeper_than_wiped(3500, || {
        further_down::<9>();
        fill::<4000>(0);
    });
    assert!(one.is_some_and(|n| n > 2500), "{one:?}");
}

/// Zeroes that a call has further down, of an array say, are not what it wiped: what lies
/// between the two was not.
#[test]
fn zeroes_further_down_hide_nothing() {
    #[inline(never)]
    fn fill<const N: usize>(with: u8) {
        black_box([with; N]);
    }
    #[inline(never)]
    fn work() {
        let room = black_box([7u8; 3000]);
        fill::<4000>(0);
        black_box(&room);
    }
    let too_little = residue::deeper_than_wiped(900, || {
        work();
        fill::<1000>(0);
    });
    assert!(too_little.is_some_and(|n| n > 1500), "{too_little:?}");
}

/// Whether a function has wiped its own part of the stack, above what another has wiped.
#[test]
fn says_how_much_is_wiped_in_all() {
    #[inline(never)]
    fn fill<const N: usize>(with: u8) {
        black_box([with; N]);
    }
    #[inline(never)]
    fn hash() {
        fill::<1500>(7);
        fill::<2000>(0);
    }
    /// Has 600 bytes of its own, and calls something that wipes what it needed.
    #[inline(never)]
    fn compare() {
        let mut room = black_box([7u8; 600]);
        hash();
        black_box(&mut room);
    }
    let both = residue::wiped_in_all(500, || {
        compare();
        fill::<1000>(0);
    });
    assert!(both.is_some_and(|n| n > 2600), "{both:?}");
    let other_only = residue::wiped_in_all(500, || {
        compare();
        fill::<100>(0);
    });
    assert!(other_only.is_some_and(|n| n < 2200), "{other_only:?}");
    assert!(residue::wiped_in_all(500, || fill::<1500>(7)).is_none());
}
