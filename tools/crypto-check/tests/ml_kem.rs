//! `ml-kem-simd` against `libcrux-ml-kem`, which wavey-rt had last, and `fips203`, which
//! it had before that.

use crypto_check::{below, cases, random, rounds, BLAKE3};
use fips203::ml_kem_768 as fips;
use fips203::traits::{Decaps, Encaps, KeyGen, SerDes};
use libcrux_ml_kem::mlkem768 as libcrux;
use ml_kem_simd::{internal, DecapsulationKey, EncapsulationKey};

fn ours(seed: &[u8; 64]) -> ([u8; 1184], [u8; 2400], DecapsulationKey) {
    let key = DecapsulationKey::from_seed(seed);
    let mut dk = [0; 2400];
    key.write_bytes(&mut dk);
    (*key.encapsulation_key(), dk, key)
}

fn ours_encapsulate(ek: &[u8; 1184], m: &[u8; 32]) -> ([u8; 1088], [u8; 32]) {
    let (mut ct, mut ss) = ([0; 1088], [0; 32]);
    let ek = EncapsulationKey::new(ek).unwrap();
    internal::encapsulate(&ek, m, &mut ct, &mut ss);
    let (mut again, mut secret) = ([0; 1088], [0; 32]);
    internal::encapsulate_expanded(&ek.expand(), m, &mut again, &mut secret);
    assert!((again, secret) == (ct, ss), "with an expanded key");
    (ct, ss)
}

fn ours_decapsulate(key: &DecapsulationKey, ct: &[u8; 1088]) -> [u8; 32] {
    let mut ss = [0; 32];
    key.decapsulate(ct, &mut ss);
    ss
}

fn libcrux_generate(seed: &[u8; 64]) -> ([u8; 1184], [u8; 2400], libcrux::MlKem768PrivateKey) {
    let (sk, pk) = libcrux::generate_key_pair(*seed).into_parts();
    (*pk.as_slice(), *sk.as_slice(), sk)
}

fn libcrux_encapsulate(ek: &[u8; 1184], m: &[u8; 32]) -> ([u8; 1088], [u8; 32]) {
    let (ct, ss) = libcrux::encapsulate(&libcrux::MlKem768PublicKey::from(ek), *m);
    (*ct.as_slice(), ss)
}

fn libcrux_decapsulate(key: &libcrux::MlKem768PrivateKey, ct: &[u8; 1088]) -> [u8; 32] {
    libcrux::decapsulate(key, &libcrux::MlKem768Ciphertext::from(ct))
}

fn fips_generate(seed: &[u8; 64]) -> ([u8; 1184], [u8; 2400], fips::DecapsKey) {
    let (d, z) = seed.split_at(32);
    let (ek, dk) = fips::KG::keygen_from_seed(d.try_into().unwrap(), z.try_into().unwrap());
    (ek.into_bytes(), dk.clone().into_bytes(), dk)
}

fn fips_encapsulate(ek: &[u8; 1184], m: &[u8; 32]) -> ([u8; 1088], [u8; 32]) {
    let ek = fips::EncapsKey::try_from_bytes(*ek).unwrap();
    let (ss, ct) = ek.encaps_from_seed(m);
    (ct.into_bytes(), ss.into_bytes())
}

fn fips_decapsulate(key: &fips::DecapsKey, ct: &[u8; 1088]) -> [u8; 32] {
    let ct = fips::CipherText::try_from_bytes(*ct).unwrap();
    key.try_decaps(&ct).unwrap().into_bytes()
}

#[test]
fn the_recorded_answers_are_theirs() {
    let libcrux = cases::ml_kem_768(
        BLAKE3,
        libcrux_generate,
        libcrux_encapsulate,
        libcrux_decapsulate,
    );
    assert_eq!(libcrux, cases::ML_KEM_768);
    let fips = cases::ml_kem_768(BLAKE3, fips_generate, fips_encapsulate, fips_decapsulate);
    assert_eq!(fips, cases::ML_KEM_768);
}

/// The same keys, ciphertexts and secrets from the same randomness; ciphertexts with a
/// few wrong bits, and random ones, are rejected with the same secret.
#[test]
fn the_same_bytes() {
    for round in 0..rounds(5_000) {
        let (seed, m) = (random(), random());
        let (ek, dk, key) = ours(&seed);
        let (their_ek, their_dk, their_key) = libcrux_generate(&seed);
        assert!((ek, dk) == (their_ek, their_dk), "keys");
        let (ct, ss) = ours_encapsulate(&ek, &m);
        assert!((ct, ss) == libcrux_encapsulate(&ek, &m), "encapsulation");
        assert_eq!(ours_decapsulate(&key, &ct), ss);
        assert_eq!(libcrux_decapsulate(&their_key, &ct), ss);
        let mut bad = ct;
        for _ in 0..=below(3) {
            bad[below(1088)] ^= 1 << below(8);
        }
        for bad in [bad, random()] {
            let rejected = ours_decapsulate(&key, &bad);
            assert_eq!(rejected, libcrux_decapsulate(&their_key, &bad));
            if round % 20 == 0 {
                let (fips_ek, fips_dk, fips_key) = fips_generate(&seed);
                assert!((ek, dk) == (fips_ek, fips_dk), "keys, fips203");
                assert!(
                    (ct, ss) == fips_encapsulate(&ek, &m),
                    "encapsulation, fips203"
                );
                assert_eq!(fips_decapsulate(&fips_key, &ct), ss);
                assert_eq!(rejected, fips_decapsulate(&fips_key, &bad));
            }
        }
        // The key in the form of the standard, read again.
        let read = DecapsulationKey::from_bytes(&their_dk).unwrap();
        assert_eq!(ours_decapsulate(&read, &ct), ss);
    }
}

/// FIPS 203, section 7.2: a coefficient that is not less than 3329, wherever it is.
#[test]
fn the_same_keys_are_refused() {
    let (ek, _, _) = ours(&random());
    for coefficient in 0..768 {
        for value in [3328, 3329, 3330, 4095] {
            let (mut key, at) = (ek, coefficient / 2 * 3);
            let [low, high] = [value as u8, (value >> 8) as u8];
            if coefficient % 2 == 0 {
                key[at] = low;
                key[at + 1] = key[at + 1] & 0xF0 | high;
            } else {
                key[at + 1] = key[at + 1] & 0x0F | low << 4;
                key[at + 2] = low >> 4 | high << 4;
            }
            let accepted = EncapsulationKey::new(&key).is_ok();
            assert_eq!(accepted, value < 3329);
            let pk = libcrux::MlKem768PublicKey::from(&key);
            assert_eq!(accepted, libcrux::validate_public_key(&pk));
            assert_eq!(accepted, fips::EncapsKey::try_from_bytes(key).is_ok());
        }
    }
}
