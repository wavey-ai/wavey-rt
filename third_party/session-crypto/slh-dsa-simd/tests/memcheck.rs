//! No branch and no address depends on the secret key, says valgrind. Run it with
//! `tools/memcheck.sh slh-dsa-simd`; in a normal build there is nothing here.
//!
//! Valgrind has neither SHA-NI nor AVX-512. In this build other functions stand in for
//! those instructions (`src/sha256/stand_in.rs`), so that all engines run, and with
//! them everything that is compiled once for each. The real kernels of the two are for
//! `tools/kernels.py`.
#![cfg(secret_bytes_memcheck)]

use secret_bytes::memcheck::{findings, is_secret, mark_public, mark_secret};
use slh_dsa_simd::internal::{self, Kernel};
use slh_dsa_simd::{SigningKey, SECRET_KEY_LEN, SIGNATURE_LEN};
use std::hint::black_box;

/// Seeds, of which the first two are secret, and the root.
fn key() -> [u8; SECRET_KEY_LEN] {
    let mut key = [0; SECRET_KEY_LEN];
    for (i, b) in key[..48].iter_mut().enumerate() {
        *b = i as u8;
    }
    let mut root = [0; 16];
    internal::public_root(Kernel::for_signing(), key.first_chunk().unwrap(), &mut root);
    key[48..].copy_from_slice(&root);
    mark_secret(&mut key[..32]);
    key
}

/// All engines, and not only those that valgrind says its processor has: one that is
/// not there would not be missed.
fn engines() -> Vec<Kernel> {
    let engines: Vec<_> = Kernel::all().collect();
    let names: Vec<_> = engines.iter().map(|e| format!("{e:?}")).collect();
    let expected: &[&str] = if cfg!(target_arch = "x86_64") {
        &["Avx512", "ShaNi", "Avx2", "Portable"]
    } else {
        &["ArmSha2", "Portable"]
    };
    assert!(
        names.len() == expected.len() && names.iter().zip(expected).all(|(n, e)| n.starts_with(e)),
        "{names:?}, not {expected:?}"
    );
    engines
}

#[test]
fn keys() {
    let key = key();
    for kernel in engines() {
        println!("{kernel:?}");
        let mut root = [0; 16];
        let found =
            findings(|| internal::public_root(kernel, key.first_chunk().unwrap(), &mut root));
        assert_eq!(found, 0, "{kernel:?}");
        assert!(!is_secret(&root));
        assert_eq!(root, key[48..]);
    }
}

#[test]
fn signatures() {
    let key = key();
    for kernel in engines() {
        println!("{kernel:?}");
        let mut signature = [0; SIGNATURE_LEN];
        // The random bytes need not be known to anybody either.
        let mut randomness = [9; 16];
        mark_secret(&mut randomness);
        let found = findings(|| {
            internal::sign(kernel, &key, &[b"message"], &randomness, &mut signature);
        });
        assert_eq!(found, 0, "{kernel:?}");
        assert!(!is_secret(&signature));
        let public = key[32..].try_into().unwrap();
        assert!(internal::verify(kernel, &public, &[b"message"], &signature));
    }
}

/// The functions for everybody, from the seeds to the signature.
#[test]
fn for_everybody() {
    let key = key();
    let [sk_seed, sk_prf, pk_seed, _] = key.as_chunks().0 else {
        unreachable!()
    };
    let mut signature = [0; SIGNATURE_LEN];
    let mut stored = [0; SECRET_KEY_LEN];
    let found = findings(|| {
        let new = SigningKey::from_seeds(sk_seed, sk_prf, pk_seed);
        new.write_to(&mut stored);
        let new = SigningKey::from_bytes(&stored).unwrap();
        new.sign(b"message", b"context", &mut signature).unwrap();
        assert!(new.public_key().verify(b"message", b"context", &signature));
    });
    assert_eq!(found, 0);
    assert!(is_secret(&stored));
}

/// That it would be found: an index that depends on the key.
#[test]
fn a_counter_example() {
    let key = key();
    let mut digest = internal::sha256(Kernel::for_signing(), &[&key]);
    assert!(is_secret(&digest));
    let table = [1u8, 2, 3, 4];
    let look_up =
        |digest: &[u8; 32]| findings(|| black_box(black_box(&table)[usize::from(digest[0] & 3)]));
    assert!(look_up(&digest) > 0);
    mark_public(&mut digest);
    assert_eq!(look_up(&digest), 0);
}
