//! No branch and no address depends on a secret, says valgrind. Run it with
//! `tools/memcheck.sh secret-bytes`; in a normal build there is nothing here.
#![cfg(secret_bytes_memcheck)]

use secret_bytes::memcheck::{findings, is_secret, mark_public, mark_secret, public};
use secret_bytes::{fill_random, wipe_slice, Mask, Secret};
use std::hint::black_box;

fn secret<T: Copy>(value: T) -> Box<T> {
    let mut value = Box::new(black_box(value));
    mark_secret(&mut *value);
    value
}

/// Valgrind is there, and finds what it is for.
#[test]
fn a_branch_and_an_index_are_found() {
    let table = black_box([1u8; 256]);
    let s = secret(5u8);
    let branch = findings(|| {
        if *s == 5 {
            black_box(1);
        }
    });
    assert!(branch > 0, "a branch on a secret was not found");
    assert!(
        findings(|| black_box(table[usize::from(*s)])) > 0,
        "nor an index"
    );
    let (a, b) = (secret([7u8; 32]), [7u8; 32]);
    let comparison = findings(|| {
        if black_box(&a[..]) == black_box(&b[..]) {
            black_box(1);
        }
    });
    assert!(comparison > 0, "nor a comparison");
    // What was made from it is as secret as the secret.
    let made = black_box(s.wrapping_mul(3) ^ 1);
    assert!(is_secret(&made) && is_secret(&*a) && !is_secret(&b));
    assert!(
        findings(|| if made == 4 {
            black_box(1)
        } else {
            black_box(2)
        }) > 0
    );
}

#[test]
fn what_is_public_is_not_reported() {
    let mut s = secret([5u8; 40]);
    let made = public(s[3] ^ s[7]);
    mark_public(&mut s[..8]);
    let clean = findings(|| {
        if s[7] == 5 && made == 0 {
            black_box(1);
        }
    });
    assert_eq!(clean, 0);
    assert!(!is_secret(&s[..8]) && is_secret(&s[8..]));
}

#[test]
fn masks() {
    for len in [0, 1, 7, 8, 16, 31, 32, 33, 64, 1088] {
        for same in [false, true] {
            let mut a = vec![3u8; len];
            let mut b = vec![if same { 3 } else { 4 }; len];
            mark_secret(&mut *a);
            mark_secret(&mut *b);
            let mut out = vec![0u8; len];
            let found = findings(|| {
                let mask = Mask::equal_bytes(&a, &b) & !Mask::all_zero(&a);
                mask.assign(&mut out, &b);
                mask.swap(&mut a, &mut b);
                mask
            });
            assert_eq!(found, 0, "{len} {same}");
            assert_eq!(is_secret(&*out), len > 0);
        }
    }
}

#[test]
fn numbers() {
    let table = [[1u64; 5], [2; 5], [3; 5], [4; 5]];
    let (a, b) = (secret(2u64), secret(3u64));
    let mut row = [0u64; 5];
    let mut answer = false;
    let found = findings(|| {
        Mask::look_up(&table, *a, &mut row);
        let less = Mask::less(*a, *b) | Mask::equal(*a, *b) | Mask::is_zero(*a);
        let x: u64 = less.select(row[0], *b);
        // For the test's sake.
        answer = Mask::equal(x, 3).declassify();
        if answer {
            black_box(());
        }
    });
    assert_eq!(found, 0);
    assert!(answer && is_secret(&row));
}

#[test]
fn random_and_wiped_bytes() {
    let mut bytes = Secret::<[u8; 300]>::zeroed();
    let found = findings(|| {
        fill_random(&mut *bytes).unwrap();
        // Valgrind knows the system call, and that it writes all of them.
        assert!(!is_secret(&*bytes));
        mark_secret(&mut *bytes);
        wipe_slice(&mut *bytes);
    });
    assert_eq!(found, 0);
    assert!(!is_secret(&*bytes) && *bytes == [0; 300]);
}
