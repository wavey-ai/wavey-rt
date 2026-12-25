//! `ml-dsa-simd` and `slh-dsa-simd`, and what `wavey-rt-identity` makes with them, against
//! `fips204` and `fips205`: the same keys, the same signatures where they are
//! deterministic, and each accepts what the other has signed.

use crypto_check::{below, random, random_vec, rounds};
use fips204::ml_dsa_65;
use fips204::traits::{KeyGen as _, SerDes as _, Signer as _, Verifier as _};
use fips205::slh_dsa_sha2_128s;
use fips205::traits::{KeyGen as _, SerDes as _, Signer as _, Verifier as _};
use wavey_rt_core::crypto::handshake_transcript;
use wavey_rt_identity::{IdentityCert, IdentityKeypair, IdentityPublicKey, RootCaKeypair};
use wavey_rt_identity::{RootCaPublicKey, SLH128S_SIG_LEN};

const HANDSHAKE: &[u8] = b"wavey-rt-v1-handshake";
const CERT: &[u8] = b"wavey-rt-v1-identity-cert";

#[test]
fn ml_dsa_65() {
    for _ in 0..rounds(1_000) {
        let seed = random();
        let ours = ml_dsa_simd::SigningKey::from_seed(&seed);
        let (pk, sk) = ml_dsa_65::KG::keygen_from_seed(&seed);
        assert!(*ours.verifying_key().as_bytes() == pk.clone().into_bytes());
        let mut expanded = [0; ml_dsa_simd::EXPANDED_KEY_LEN];
        ours.write_expanded(&mut expanded);
        assert!(expanded == sk.clone().into_bytes());

        let message = random_vec(below(3000));
        let context = random_vec(below(256));
        let randomness = random();
        let sig = ours
            .sign_with_randomness(&message, &context, &randomness)
            .unwrap();
        assert!(
            sig == sk
                .try_sign_with_seed(&randomness, &message, &context)
                .unwrap()
        );

        let hedged = ours.sign(&message, &context).unwrap();
        assert!(pk.verify(&message, &hedged, &context));
        let theirs = sk.try_sign(&message, &context).unwrap();
        assert!(ours.verifying_key().verify(&message, &theirs, &context));

        // One wrong bit: both refuse.
        let mut bad = theirs;
        bad[below(bad.len())] ^= 1 << below(8);
        assert!(!pk.verify(&message, &bad, &context));
        assert!(!ours.verifying_key().verify(&message, &bad, &context));
    }
}

#[test]
fn slh_dsa_sha2_128s() {
    for _ in 0..rounds(4) {
        let (a, b, c) = (random(), random(), random());
        let ours = slh_dsa_simd::SigningKey::from_seeds(&a, &b, &c);
        let (pk, sk) = slh_dsa_sha2_128s::KG::keygen_from_seed(&a, &b, &c);
        assert_eq!(ours.public_key().to_bytes(), pk.clone().into_bytes());
        let mut bytes = [0; slh_dsa_simd::SECRET_KEY_LEN];
        ours.write_to(&mut bytes);
        assert_eq!(bytes, sk.clone().into_bytes());

        let message = random_vec(below(3000));
        let context = random_vec(below(256));
        let mut sig = [0; SLH128S_SIG_LEN];
        ours.sign_deterministic(&message, &context, &mut sig)
            .unwrap();
        assert!(sig == sk.try_sign(&message, &context, false).unwrap());

        ours.sign(&message, &context, &mut sig).unwrap();
        assert!(pk.verify(&message, &sig, &context));
        let theirs = sk.try_sign(&message, &context, true).unwrap();
        assert!(ours.public_key().verify(&message, &context, &theirs));

        let mut bad = theirs;
        bad[below(bad.len())] ^= 1 << below(8);
        assert!(!pk.verify(&message, &bad, &context));
        assert!(!ours.public_key().verify(&message, &context, &bad));
    }
}

/// What a program that has not been updated yet and one that has send to each other.
#[test]
fn identities_of_the_old_and_the_new_build() {
    for _ in 0..rounds(20) {
        let (x, server_x) = (random(), random());
        let (ek, ct) = (random(), random());
        let transcript = handshake_transcript(&x, &ek, &server_x, &ct);
        let seed = random();
        let new = IdentityKeypair::from_seed(&seed);
        let (old_pk, old_sk) = ml_dsa_65::KG::keygen_from_seed(&seed);
        assert!(new.public_bytes() == old_pk.clone().into_bytes());

        let sig = new.sign_handshake(&x, &ek, &server_x, &ct);
        assert!(old_pk.verify(&transcript, &sig, HANDSHAKE));
        let sig = new.sign_handshake_deterministic(&x, &ek, &server_x, &ct);
        let old = old_sk.try_sign_with_seed(&[0; 32], &transcript, HANDSHAKE);
        assert!(sig == old.unwrap());
        let sig = old_sk.try_sign(&transcript, HANDSHAKE).unwrap();
        let known = IdentityPublicKey::from_bytes(old_pk.into_bytes()).unwrap();
        assert!(known.verify_handshake(&x, &ek, &server_x, &ct, &sig));
        assert!(!known.verify_handshake(&server_x, &ek, &x, &ct, &sig));
    }

    let (a, b, c) = (random(), random(), random());
    let new = RootCaKeypair::from_seeds(&a, &b, &c);
    let (old_pk, old_sk) = slh_dsa_sha2_128s::KG::keygen_from_seed(&a, &b, &c);
    assert_eq!(new.public_bytes(), old_pk.clone().into_bytes());
    let subject = IdentityKeypair::generate().public_key();
    let (from, to) = (1_700_000_000u64, 1_900_000_000u64);
    let mut body = subject.as_bytes().to_vec();
    body.extend(from.to_be_bytes());
    body.extend(to.to_be_bytes());

    let cert = new.certify_identity(&subject, from, to);
    assert!(old_pk.verify(&body, &cert.sig, CERT));
    let cert = new.certify_identity_deterministic(&subject, from, to);
    assert!(cert.sig == old_sk.try_sign(&body, CERT, false).unwrap());
    let old = IdentityCert {
        sig: old_sk.try_sign(&body, CERT, true).unwrap(),
        ..cert
    };
    let root = RootCaPublicKey::from_bytes(old_pk.into_bytes()).unwrap();
    assert!(root.verify_identity_cert(&old, from));
    assert!(!root.verify_identity_cert(&old, to + 1));
}
