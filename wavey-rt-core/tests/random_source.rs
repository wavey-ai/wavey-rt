//! Keys where the system's call for random bytes is missing, forbidden or broken, against
//! the real kernel: threads with a seccomp filter of their own. Either there is a new key,
//! or the call panics; never a key of anything else.
//!
//! (That every part of a key is random where the call works: the tests in `src/crypto.rs`.)
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::panic::catch_unwind;
use test_support::sandbox::{with_denied, EACCES, EIO, ENOSYS, EPERM, GETRANDOM, OPEN};
use wavey_rt_core::crypto::{hybrid_encapsulate, EphemeralKeypair};
use wavey_rt_core::{CookieKey, HybridKeypair};

type Maker = fn() -> Vec<u8>;

/// Each function that makes a key, and what is public of it.
const MAKERS: [(&str, Maker); 4] = [
    ("CookieKey::random", || {
        let peer = "192.0.2.1:9000".parse().unwrap();
        CookieKey::random().compute(peer, &[1; 32], 2).to_vec()
    }),
    ("EphemeralKeypair::generate", || {
        EphemeralKeypair::generate().public_bytes().to_vec()
    }),
    ("HybridKeypair::generate", || {
        let keys = HybridKeypair::generate();
        [&keys.x25519_public_bytes()[..], &keys.mlkem_ek_bytes()].concat()
    }),
    ("hybrid_encapsulate", || {
        // A client that needs no random bytes: X25519's base point, and an ML-KEM key that
        // is all zeroes, which is one.
        let mut x = [0; 32];
        x[0] = 9;
        let (server_x, ct, _) = hybrid_encapsulate(&x, &[0; 1184], None).expect("valid keys");
        [&server_x[..], &ct].concat()
    }),
];

#[test]
fn a_missing_or_forbidden_call_reads_the_device() {
    for (what, make) in MAKERS {
        for error in [ENOSYS, EPERM] {
            let (a, b) = with_denied(&[(GETRANDOM, error)], move || (make(), make()));
            // Every 32 bytes of it.
            for (a, b) in a.chunks(32).zip(b.chunks(32)) {
                assert_ne!(a, b, "{what}, error {error}");
            }
        }
    }
}

#[test]
fn without_random_bytes_there_is_no_key() {
    let nothing: [&[(u32, u32)]; 3] = [
        &[(GETRANDOM, EIO)],
        &[(GETRANDOM, EACCES)],
        &[(GETRANDOM, ENOSYS), (OPEN[0], EACCES), (OPEN[1], EACCES)],
    ];
    for (what, make) in MAKERS {
        for denied in nothing {
            let made = with_denied(denied, move || catch_unwind(make).is_ok());
            assert!(!made, "{what} without random bytes: {denied:?}");
        }
    }
}
