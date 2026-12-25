//! Known answers, with every backend.

use super::files::{self, Ciphertext, DecapsulationKey, EncapsulationKey, Kem};
use super::{for_each_backend, ForEach, Numbers};
use crate::kem::{self, KeyRoom, Private, Public};
use crate::simd::Backend;
use keccak_simd::{sha3_512, Shake128};
use secret_bytes::Secret;
use test_support::{data, hex};

pub(crate) struct With<B>(pub B);

pub(crate) struct Key {
    pub ek: EncapsulationKey,
    pub public: Public,
    pub private: Secret<Private>,
}

impl<B: Backend> With<B> {
    fn key(&self, f: impl FnOnce(&mut Key, &mut KeyRoom)) -> Key {
        let mut key = Key {
            ek: [0; 1184],
            public: Public::ZERO,
            private: Secret::zeroed(),
        };
        f(&mut key, &mut Secret::zeroed());
        key
    }

    pub(crate) fn key_from_seed(&self, seed: &[u8; 64]) -> Key {
        self.key(|k, room| {
            kem::derive(seed, room);
            kem::generate(self.0, &mut k.ek, &mut k.public, &mut k.private, room);
        })
    }

    /// As in the draft of the standard for which the files of CCTV were made: without
    /// the `k` in `G(d || k)`. Nothing else is different.
    fn key_of_draft(&self, d: &[u8], z: &[u8]) -> Key {
        let mut derived = [0; 64];
        sha3_512(&[d], &mut derived);
        self.key_from_derived(&derived, z)
    }

    fn key_from_derived(&self, derived: &[u8; 64], z: &[u8]) -> Key {
        self.key(|k, room| {
            kem::set_derived(derived, z.try_into().unwrap(), room);
            kem::generate(self.0, &mut k.ek, &mut k.public, &mut k.private, room);
        })
    }

    pub(crate) fn write(&self, k: &Key) -> DecapsulationKey {
        let mut dk = [0; 2400];
        kem::write(self.0, &k.ek, &k.public, &k.private, &mut dk);
        dk
    }

    pub(crate) fn encapsulate_to(&self, public: &Public, m: &[u8; 32]) -> (Ciphertext, [u8; 32]) {
        let (mut c, mut k) = ([0; 1088], [0; 32]);
        kem::encapsulate(self.0, public, m, &mut c, &mut k, &mut Secret::zeroed());
        (c, k)
    }

    pub(crate) fn decapsulate_with(&self, k: &Key, c: &Ciphertext) -> [u8; 32] {
        let mut out = [0; 32];
        let mut room = Secret::zeroed();
        kem::decapsulate(self.0, &k.public, &k.private, c, &mut out, &mut room);
        out
    }
}

impl<B: Backend> Kem for With<B> {
    fn generate(&self, seed: &[u8; 64]) -> (EncapsulationKey, DecapsulationKey) {
        let key = self.key_from_seed(seed);
        (key.ek, self.write(&key))
    }
    fn encapsulate(&self, ek: &EncapsulationKey, m: &[u8; 32]) -> Option<(Ciphertext, [u8; 32])> {
        let mut public = Public::ZERO;
        public.expand(self.0, ek);
        Public::is_valid(self.0, ek).then(|| self.encapsulate_to(&public, m))
    }
    fn decapsulate(&self, dk: &DecapsulationKey, c: &Ciphertext) -> Option<[u8; 32]> {
        let mut valid = false;
        let key = self.key(|k, room| {
            valid = kem::read(self.0, dk, &mut k.ek, &mut k.public, &mut k.private, room);
        });
        valid.then(|| {
            assert_eq!(self.write(&key), *dk);
            self.decapsulate_with(&key, c)
        })
    }
    fn decapsulate_with_seed(&self, seed: &[u8; 64], c: &Ciphertext) -> [u8; 32] {
        self.decapsulate_with(&self.key_from_seed(seed), c)
    }
}

struct Files;
impl ForEach for Files {
    fn run<B: Backend>(&self, _: &str, b: B) {
        files::acvp(&With(b));
        files::wycheproof(&With(b));
        files::modulus(&With(b));
    }
}

#[test]
fn files_for_the_standard() {
    for_each_backend(&Files);
}

struct Cctv;
impl ForEach for Cctv {
    fn run<B: Backend>(&self, _: &str, b: B) {
        let b = With(b);
        // A matrix for which the third block of SHAKE128 is not enough by far.
        let r = files::cctv(data!("cctv-unluckysample.txt"));
        let key = b.key_of_draft(&r.hex("d"), &r.hex("z"));
        assert_eq!(
            (key.ek, b.write(&key)),
            (r.hex_array("ek"), r.hex_array("dk"))
        );
        let (c, k) = b.encapsulate_to(&key.public, &r.hex_array("m"));
        assert_eq!((c, k), (r.hex_array("c"), r.hex_array("K")));
        assert_eq!(b.decapsulate_with(&key, &c), k);

        // Ciphertexts that a comparison up to the first zero byte would accept.
        let r = files::cctv(data!("cctv-strcmp.txt"));
        let answer = b.decapsulate(&r.hex_array("dk"), &r.hex_array("c"));
        assert_eq!(answer, Some(r.hex_array("K")));

        let r = files::cctv(data!("cctv-intermediate.txt"));
        let key = b.key_of_draft(&r.hex("d"), &r.hex("z"));
        assert_eq!(
            (key.ek, b.write(&key)),
            (r.hex_array("ek"), r.hex_array("dk"))
        );
        let (c, k) = b.encapsulate_to(&key.public, &r.hex_array("m"));
        assert_eq!((c, k), (r.hex_array("c"), r.hex_array("K")));
    }
}

#[test]
fn files_for_the_draft() {
    for_each_backend(&Cctv);
}

/// The hash over keys, ciphertexts and secrets of `n` rounds, with inputs from
/// SHAKE128 of nothing, as the README of CCTV's ML-KEM says; for the final standard
/// as in the tests of Go's `crypto/mlkem`, where the decapsulation key is left out.
fn accumulated<B: Backend>(b: B, n: usize, draft: bool) -> String {
    let b = With(b);
    let (mut inputs, mut answers) = (Shake128::new(), Shake128::new());
    for _ in 0..n {
        let (mut seed, mut m, mut c) = ([0; 64], [0; 32], [0; 1088]);
        inputs.squeeze(&mut seed);
        inputs.squeeze(&mut m);
        inputs.squeeze(&mut c);
        let key = if draft {
            b.key_of_draft(&seed[..32], &seed[32..])
        } else {
            b.key_from_seed(&seed)
        };
        answers.absorb(&key.ek);
        if draft {
            answers.absorb(&b.write(&key));
        }
        let (ciphertext, k) = b.encapsulate_to(&key.public, &m);
        assert_eq!(b.decapsulate_with(&key, &ciphertext), k);
        answers.absorb(&ciphertext);
        answers.absorb(&k);
        answers.absorb(&b.decapsulate_with(&key, &c));
    }
    let mut hash = [0; 32];
    answers.squeeze(&mut hash);
    hex(&hash)
}

const DRAFT: [(usize, &str); 2] = [
    (
        10_000,
        "f7db260e1137a742e05fe0db9525012812b004d29040a5b606aad3d134b548d3",
    ),
    (
        1_000_000,
        "70090cc5842aad0ec43d5042c783fae9bc320c047b5dafcb6e134821db02384d",
    ),
];
const FINAL: [(usize, &str); 2] = [
    (
        100,
        "1114b1b6699ed191734fa339376afa7e285c9e6acf6ff0177d346696ce564415",
    ),
    (
        10_000,
        "8a518cc63da366322a8e7a818c7a0d63483cb3528d34a4cf42f35d5ad73f22fc",
    ),
];

struct Accumulated(usize);
impl ForEach for Accumulated {
    fn run<B: Backend>(&self, name: &str, b: B) {
        for (n, hash) in DRAFT.into_iter().filter(|(n, _)| *n == self.0) {
            assert_eq!(accumulated(b, n, true), hash, "{name}");
        }
        for (n, hash) in FINAL.into_iter().filter(|(n, _)| *n == self.0) {
            assert_eq!(accumulated(b, n, false), hash, "{name}");
        }
    }
}

#[test]
fn a_hundred_rounds() {
    for_each_backend(&Accumulated(100));
}

#[test]
#[cfg_attr(debug_assertions, ignore = "takes long without --release")]
fn ten_thousand_rounds() {
    for_each_backend(&Accumulated(10_000));
}

/// `cargo test --release -p ml-kem-simd -- --ignored a_million_rounds`
#[test]
#[ignore = "takes minutes"]
fn a_million_rounds() {
    for_each_backend(&Accumulated(1_000_000));
}

/// Wrong ciphertexts, one bit or more, give `J(z || c)`; so does a right one if the key
/// in memory does not fit together.
struct Rejection;
impl ForEach for Rejection {
    fn run<B: Backend>(&self, _: &str, b: B) {
        let mut numbers = Numbers(8);
        let b = With(b);
        for round in 0..20 {
            let seed = numbers.bytes();
            let key = b.key_from_seed(&seed);
            let (c, k) = b.encapsulate_to(&key.public, &numbers.bytes());
            assert_eq!(b.decapsulate_with(&key, &c), k);
            for bit in (round..8 * 1088).step_by(97) {
                let mut wrong = c;
                wrong[bit / 8] ^= 1 << (bit % 8);
                let mut expected = [0; 32];
                keccak_simd::shake256(&[&seed[32..], &wrong], &mut expected);
                assert_eq!(b.decapsulate_with(&key, &wrong), expected, "bit {bit}");
            }
        }
    }
}

#[test]
fn implicit_rejection() {
    for_each_backend(&Rejection);
}
