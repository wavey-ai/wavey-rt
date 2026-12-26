//! No branch and no address depends on a key or on what is hashed, says valgrind. Run it with
//! `tools/memcheck.sh blake3-simd`; in a normal build there is nothing here.
//!
//! valgrind 3.25 has no AVX-512: `memcheck_every_kernel` in the library looks at the others,
//! and `tests/trace.rs` at all of them, in another way.
#![cfg(secret_bytes_memcheck)]

use blake3_simd::{hash, keyed_hash, DeriveKey, Hasher};
use secret_bytes::memcheck::{findings, is_secret, mark_secret};

const CONTEXT: DeriveKey = DeriveKey::new("blake3-simd 2026-12-25 memcheck");
const LENGTHS: [usize; 13] = [
    1, 13, 47, 59, 64, 65, 1024, 1025, 2336, 4096, 5000, 17_000, 70_000,
];

fn secrets() -> ([u8; 32], Vec<u8>) {
    let (mut key, mut input) = ([3; 32], vec![5; 70_000]);
    mark_secret(&mut key);
    mark_secret(&mut input[..]);
    (key, input)
}

#[test]
fn in_one_piece() {
    let (key, input) = secrets();
    for len in LENGTHS {
        let (mut a, mut b, mut c, mut d) = ([0; 32], [0; 32], [0; 32], [0; 100]);
        let input = &input[..len];
        let found = findings(|| {
            hash(input, &mut a);
            keyed_hash(&key, input, &mut b);
            CONTEXT.derive(input, &mut c);
            CONTEXT.derive_parts(&[&input[..len / 3], &input[len / 3..]], &mut d);
        });
        assert_eq!(found, 0, "{len}");
        assert_eq!([&a[..], &b, &c, &d].map(is_secret), [true; 4]);
    }
}

#[test]
fn in_pieces() {
    let (key, input) = secrets();
    for len in LENGTHS {
        for piece in [17, 1000, 9000] {
            let mut out = [0; 100];
            let found = findings(|| {
                let mut hasher = Hasher::keyed(&key);
                for piece in input[..len].chunks(piece) {
                    hasher.update(piece);
                }
                hasher.finalize(&mut out);
            });
            assert_eq!(found, 0, "{len} by {piece}");
            assert!(is_secret(&out));
        }
    }
}

#[test]
fn two_at_once() {
    let (_, input) = secrets();
    let (one, two) = (
        input[..64].try_into().unwrap(),
        input[64..128].try_into().unwrap(),
    );
    let (mut a, mut b) = ([0; 32], [0; 32]);
    let found = findings(|| CONTEXT.derive_two([one, two], [&mut a, &mut b]));
    assert_eq!(found, 0);
    assert!(is_secret(&a) && is_secret(&b));
}

/// The test finds what it should: a branch on a secret.
#[test]
fn a_branch_on_a_secret_is_found() {
    let (key, _) = secrets();
    let found = findings(|| {
        if std::hint::black_box(key[3]) > 5 {
            std::hint::black_box(1);
        }
    });
    assert!(found > 0);
}
