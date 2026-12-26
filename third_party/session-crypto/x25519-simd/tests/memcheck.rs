//! No branch and no address depends on the secret key, says valgrind. Run it with
//! `tools/memcheck.sh x25519-simd`; in a normal build there is nothing here.
//!
//! valgrind 3.25 has no AVX-512: under it the processor seems to have none, and the
//! IFMA ladder is not run. See the README for how that one was checked.
#![cfg(secret_bytes_memcheck)]

use secret_bytes::memcheck::{findings, is_secret, mark_secret};
use x25519_simd::kernel::{self, shared_secret, Kernel};
use x25519_simd::public_key;

#[test]
fn public_key_is_constant_time() {
    for byte in [0x00, 0x5A, 0xFF] {
        let mut secret = [byte; 32];
        mark_secret(&mut secret);
        let mut public = [0; 32];
        assert_eq!(findings(|| public_key(&secret, &mut public)), 0);
        assert!(!is_secret(&public), "it is marked public");
        for kernel in Kernel::available() {
            let found = findings(|| kernel::public_key(kernel, &secret, &mut public));
            assert_eq!(found, 0, "{kernel:?}");
            assert!(!is_secret(&public), "{kernel:?}");
        }
    }
}

#[test]
fn shared_secret_is_constant_time() {
    let mut peer = [0; 32];
    public_key(&[3; 32], &mut peer);
    let kernels = Kernel::available();
    println!("ladders: {kernels:?}");
    assert!(kernels.contains(&Kernel::Scalar));
    for kernel in kernels {
        for byte in [0x00, 0x5A, 0xFF] {
            let mut secret = [byte; 32];
            mark_secret(&mut secret);
            let mut shared = [0; 32];
            let found = findings(|| shared_secret(kernel, &secret, &peer, &mut shared));
            assert_eq!(found, 0, "{kernel:?}");
            assert!(is_secret(&shared), "{kernel:?}");
        }
    }
}

/// The test finds what it should: a branch on a secret.
#[test]
fn a_branch_on_a_secret_is_found() {
    let mut secret = [7u8; 32];
    mark_secret(&mut secret);
    let found = findings(|| {
        if std::hint::black_box(secret[3]) > 5 {
            std::hint::black_box(1);
        }
    });
    assert!(found > 0);
}
