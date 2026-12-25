//! That new keys and hedged signatures have random bytes in them, and what happens where
//! the system's call for them is missing, forbidden or broken.

use wavey_rt_identity::{IdentityKeypair, RootCaKeypair, SLH128S_SIG_LEN};

const TRANSCRIPT: ([u8; 32], [u8; 1184], [u8; 32], [u8; 1088]) =
    ([1; 32], [2; 1184], [3; 32], [4; 1088]);

fn identity() -> IdentityKeypair {
    IdentityKeypair::from_seed(&[5; 32])
}

fn root() -> RootCaKeypair {
    RootCaKeypair::from_seeds(&[6; 16], &[7; 16], &[8; 16])
}

fn sign(key: &IdentityKeypair) -> Vec<u8> {
    let (x, ek, sx, ct) = &TRANSCRIPT;
    let signature = key.sign_handshake(x, ek, sx, ct);
    let valid = key.public_key().verify_handshake(x, ek, sx, ct, &signature);
    assert!(valid);
    signature.to_vec()
}

fn certify(key: &RootCaKeypair) -> [u8; SLH128S_SIG_LEN] {
    let cert = key.certify_identity(&identity().public_key(), 10, 20);
    assert!(key.public_key().verify_identity_cert(&cert, 15));
    cert.sig
}

type Maker = fn() -> Vec<u8>;

/// Each function that draws random bytes, and what of the result depends on them.
const MAKERS: [(&str, Maker); 4] = [
    ("IdentityKeypair::generate", || {
        IdentityKeypair::generate().public_bytes().to_vec()
    }),
    ("sign_handshake", || sign(&identity())),
    ("RootCaKeypair::generate", || {
        RootCaKeypair::generate().public_bytes().to_vec()
    }),
    ("certify_identity", || certify(&root()).to_vec()),
];

/// Two calls give nothing that is alike, in any part, and not what seeds of zeroes or no
/// random bytes would. (That all bytes are asked for and used is for the tests of
/// ml-dsa-simd and slh-dsa-simd to show.)
#[test]
fn what_is_new_is_new() {
    let (x, ek, sx, ct) = &TRANSCRIPT;
    let without: [Vec<u8>; 4] = [
        IdentityKeypair::from_seed(&[0; 32]).public_bytes().to_vec(),
        identity()
            .sign_handshake_deterministic(x, ek, sx, ct)
            .to_vec(),
        RootCaKeypair::from_seeds(&[0; 16], &[0; 16], &[0; 16])
            .public_bytes()
            .to_vec(),
        root()
            .certify_identity_deterministic(&identity().public_key(), 10, 20)
            .sig
            .to_vec(),
    ];
    for ((what, make), without) in MAKERS.iter().zip(without) {
        let (a, b) = (make(), make());
        for (one, other) in [(&a, &b), (&a, &without), (&b, &without)] {
            // The rest of a signature with ML-DSA is a hint, which is zero at many places;
            // a tree of SLH-DSA that both use shows the same nodes.
            let parts = if what.contains("sign") || what.contains("certify") {
                1
            } else {
                a.len() / 16
            };
            let mut parts = one.chunks(16).zip(other.chunks(16)).take(parts);
            assert!(parts.all(|(a, b)| a != b), "{what}");
        }
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod sandboxed {
    use super::MAKERS;
    use std::panic::catch_unwind;
    use test_support::sandbox::{with_denied, EACCES, EIO, ENOSYS, EPERM, GETRANDOM, OPEN};

    /// The kernel's generator can be read from a file as well.
    #[test]
    fn a_missing_or_forbidden_call_does_not_matter() {
        for (what, make) in MAKERS {
            for error in [ENOSYS, EPERM] {
                let (a, b) = with_denied(&[(GETRANDOM, error)], move || (make(), make()));
                assert_ne!(a[..16], b[..16], "{what}, error {error}");
            }
        }
    }

    #[test]
    fn without_random_bytes_there_is_nothing() {
        let nothing: [&[(u32, u32)]; 2] = [
            &[(GETRANDOM, EIO)],
            &[(GETRANDOM, ENOSYS), (OPEN[0], EACCES), (OPEN[1], EACCES)],
        ];
        for (what, make) in MAKERS {
            for denied in nothing {
                let made = with_denied(denied, move || catch_unwind(make).is_ok());
                assert!(!made, "{what} without random bytes: {denied:?}");
            }
        }
    }
}
