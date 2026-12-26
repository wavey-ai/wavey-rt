//! `blake3-simd` against the crate `blake3`: the three modes, every kernel that this
//! processor can run, input in one piece and in several, and output of any length.

use blake3_simd::kernels::{self, Kernel};
use blake3_simd::{hash, keyed_hash, DeriveKey, Hasher};
use crypto_check::{below, random, random_vec, rounds};

const CONTEXT: &str = "wavey-rt crypto-check 2026-12-25";
const DERIVE: DeriveKey = DeriveKey::new(CONTEXT);

/// Both make the same of `input`, and of its two parts, cut at a random place.
fn same(input: &[u8]) {
    let key: [u8; 32] = random();
    let len = input.len();
    let mut theirs = vec![0; 1 + below(300)];
    let mut keyed = blake3::Hasher::new_keyed(&key);
    keyed.update(input).finalize_xof().fill(&mut theirs);
    for kernel in Kernel::available() {
        let mut ours = vec![0; theirs.len()];
        kernels::keyed_hash(kernel, &key, input, &mut ours);
        assert_eq!(ours, theirs, "{kernel:?}, {len} bytes");
    }
    let (a, b) = input.split_at(below(len + 1));
    let mut ours = vec![0; theirs.len()];
    let mut hasher = Hasher::keyed(&key);
    hasher.update(a).update(b).finalize(&mut ours);
    assert_eq!(ours, theirs, "{len} bytes in two pieces");

    let mut derived = blake3::Hasher::new_derive_key(CONTEXT);
    derived.update(input).finalize_xof().fill(&mut theirs);
    DERIVE.derive_parts(&[a, b], &mut ours);
    assert_eq!(ours, theirs, "keys from {len} bytes");

    let mut ours = [0; 32];
    hash(input, &mut ours);
    assert_eq!(ours, *blake3::hash(input).as_bytes(), "{len} bytes");
    keyed_hash(&key, input, &mut ours);
    assert_eq!(ours, *blake3::keyed_hash(&key, input).as_bytes());
    DERIVE.derive(input, &mut ours);
    assert_eq!(ours, blake3::derive_key(CONTEXT, input));
}

#[test]
fn every_length_up_to_five_chunks() {
    let input = random_vec(5 * 1024);
    for len in 0..=input.len() {
        same(&input[..len]);
    }
}

#[test]
fn random_lengths() {
    let input = random_vec(200_000);
    for _ in 0..rounds(500) {
        same(&input[..below(input.len() + 1)]);
    }
}

#[test]
fn two_keys_at_once() {
    for _ in 0..rounds(1000) {
        let (a, b): ([u8; 64], [u8; 64]) = (random(), random());
        let (mut x, mut y) = ([0; 32], [0; 32]);
        DERIVE.derive_two([&a, &b], [&mut x, &mut y]);
        assert_eq!(x, blake3::derive_key(CONTEXT, &a));
        assert_eq!(y, blake3::derive_key(CONTEXT, &b));
    }
}
