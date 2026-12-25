//! No branch and no address depends on a secret, says valgrind, but where the code
//! says that something is public. Run it with `tools/memcheck.sh ml-dsa-simd`; in a
//! normal build there is nothing here.
//!
//! Valgrind has AVX2, and the code for processors without it is looked at too.
#![cfg(secret_bytes_memcheck)]

use ml_dsa_simd::{SigningKey, EXPANDED_KEY_LEN, WITHOUT_AVX2};
use secret_bytes::memcheck::{findings, is_secret, mark_public, mark_secret};

fn secret_key(seed: u8) -> SigningKey {
    let mut seed = [seed; 32];
    mark_secret(&mut seed);
    SigningKey::from_seed(&seed)
}

/// The test with the code for AVX2, and without.
fn both(test: fn()) {
    for without in [false, true] {
        WITHOUT_AVX2.set(without);
        test();
    }
}

#[test]
fn a_key_from_a_seed() {
    both(key_from_seed);
}

fn key_from_seed() {
    for seed in 0..5 {
        let found = findings(|| {
            let key = secret_key(seed);
            // The public key is public, and what is computed from it.
            assert!(!is_secret(key.verifying_key().as_bytes()));
            key.verifying_key().clone()
        });
        assert_eq!(found, 0);
    }
}

#[test]
fn an_expanded_key() {
    both(expanded_key);
}

fn expanded_key() {
    let mut bytes = [0; EXPANDED_KEY_LEN];
    let found = findings(|| {
        secret_key(1).write_expanded(&mut bytes);
        assert!((32..64).all(|i| is_secret(&bytes[i])));
        assert!((128..EXPANDED_KEY_LEN).all(|i| is_secret(&bytes[i])));
        SigningKey::from_expanded(&bytes).unwrap()
    });
    assert_eq!(found, 0);
    // One that is not a key.
    let found = findings(|| {
        bytes[200] ^= 0x88;
        assert!(SigningKey::from_expanded(&bytes).is_err());
    });
    assert_eq!(found, 0);
}

#[test]
fn signing() {
    both(sign);
}

/// With enough messages for attempts that fail for every reason.
fn sign() {
    let key = secret_key(2);
    let mut randomness = [3; 32];
    mark_secret(&mut randomness);
    for i in 0..100u8 {
        let mut signature = None;
        let found = findings(|| {
            signature = Some(key.sign_with_randomness(&[i], b"context", &randomness));
        });
        assert_eq!(found, 0);
        let signature = signature.unwrap().unwrap();
        assert!(!is_secret(&signature));
        assert!(key.verifying_key().verify(&[i], &signature, b"context"));
    }
}

/// That it is looked for at all.
#[test]
fn a_secret_in_the_wrong_place_is_found() {
    let key = secret_key(4);
    let mut message = [0; 8];
    let mut signature = key.sign_deterministic(&message, b"").unwrap();
    // Verification is not for secrets.
    mark_secret(&mut signature);
    assert!(findings(|| key.verifying_key().verify(&message, &signature, b"")) > 0);
    mark_public(&mut signature);
    mark_secret(&mut message);
    // The hash of a message is made public with the challenge.
    assert_eq!(findings(|| key.sign_deterministic(&message, b"")), 0);
}
