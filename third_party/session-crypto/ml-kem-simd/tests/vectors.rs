//! Known answers and round trips through the public interface, with whichever kernels
//! this processor gets. `src/tests` has the same for each of them.

mod files;

use files::{Ciphertext, DecapsulationKey as Dk, EncapsulationKey as Ek, Kem};
use ml_kem_simd::{internal, DecapsulationKey, EncapsulationKey, InvalidKey};

struct Library;

fn write(key: &DecapsulationKey) -> Dk {
    let mut dk = [0; 2400];
    key.write_bytes(&mut dk);
    dk
}

fn decapsulate(key: &DecapsulationKey, c: &Ciphertext) -> [u8; 32] {
    let mut k = [0; 32];
    key.decapsulate(c, &mut k);
    k
}

impl Kem for Library {
    fn generate(&self, seed: &[u8; 64]) -> (Ek, Dk) {
        let key = DecapsulationKey::from_seed(seed);
        (*key.encapsulation_key(), write(&key))
    }
    fn encapsulate(&self, ek: &Ek, m: &[u8; 32]) -> Option<(Ciphertext, [u8; 32])> {
        let ek = EncapsulationKey::new(ek).ok()?;
        let (mut c, mut k) = ([0; 1088], [0; 32]);
        internal::encapsulate(&ek, m, &mut c, &mut k);
        let (mut c_2, mut k_2) = ([0; 1088], [0; 32]);
        internal::encapsulate_expanded(&ek.expand(), m, &mut c_2, &mut k_2);
        assert_eq!((c, k), (c_2, k_2));
        Some((c, k))
    }
    fn decapsulate(&self, dk: &Dk, c: &Ciphertext) -> Option<[u8; 32]> {
        let key = DecapsulationKey::from_bytes(dk).ok()?;
        assert_eq!(write(&key), *dk);
        Some(decapsulate(&key, c))
    }
    fn decapsulate_with_seed(&self, seed: &[u8; 64], c: &Ciphertext) -> [u8; 32] {
        decapsulate(&DecapsulationKey::from_seed(seed), c)
    }
}

#[test]
fn nist() {
    files::acvp(&Library);
}

#[test]
fn wycheproof() {
    files::wycheproof(&Library);
}

#[test]
fn coefficients_that_are_too_large() {
    files::modulus(&Library);
}

#[test]
fn round_trips() {
    let mut last = [0; 32];
    for _ in 0..if cfg!(debug_assertions) { 20 } else { 2000 } {
        let key = DecapsulationKey::generate().unwrap();
        let ek = EncapsulationKey::new(key.encapsulation_key()).unwrap();
        assert_eq!(ek.as_bytes(), key.encapsulation_key());
        let read = DecapsulationKey::from_bytes(&write(&key)).unwrap();
        let (mut c, mut k) = ([0; 1088], [0; 32]);
        ek.encapsulate(&mut c, &mut k).unwrap();
        assert_eq!(decapsulate(&key, &c), k);
        assert_ne!(k, last);
        last = k;
        ek.expand().encapsulate(&mut c, &mut k).unwrap();
        assert_eq!(decapsulate(&read, &c), k);
        assert_ne!(k, last);
        c[1087] ^= 1;
        assert_ne!(decapsulate(&key, &c), k);
        assert_eq!(decapsulate(&key, &c), decapsulate(&read, &c));
    }
}

/// That all of the random bytes are used: `s`, `ρ` and `z` of a new key are new.
/// `round_trips` would not notice, since `m` is new each time.
#[test]
fn every_part_of_a_new_key_is_new() {
    let keys = [(); 4].map(|()| write(&DecapsulationKey::generate().unwrap()));
    for (i, a) in keys.iter().enumerate() {
        for b in &keys[..i] {
            // The transforms of `s` and `t`, and `ρ`, `H(ek)` and `z`. Eight equal bytes in
            // the same place are no accident.
            for at in (0..2400).step_by(8) {
                assert_ne!(a[at..][..8], b[at..][..8], "bytes from {at} on");
            }
        }
    }
}

/// Adds 3329 to a coefficient if it still fits 12 bits, which says the same in another way.
fn add_modulus(bytes: &mut [u8], i: usize) -> bool {
    let bytes = &mut bytes[i / 2 * 3..][..3];
    let both = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]);
    let fits = both >> (12 * (i % 2)) & 0xFFF < 4096 - 3329;
    let both = both + ((u32::from(fits) * 3329) << (12 * (i % 2)));
    bytes.copy_from_slice(&both.to_le_bytes()[..3]);
    fits
}

/// Section 7.3 has no check of the coefficients, and `ByteDecode_12` reduces them. What the
/// documentation of `from_bytes` says of such keys.
#[test]
fn decapsulation_keys_that_are_not_reduced() {
    let dk = write(&DecapsulationKey::from_seed(&[3; 64]));

    // In the secret part.
    let mut other = dk;
    let n = (0..768)
        .filter(|i| add_modulus(&mut other[..1152], *i))
        .count();
    assert!(n > 100);
    let key = DecapsulationKey::from_bytes(&other).expect("the hash is right");
    let ek = EncapsulationKey::new(key.encapsulation_key()).unwrap();
    let (mut c, mut k) = ([0; 1088], [0; 32]);
    ek.encapsulate(&mut c, &mut k).unwrap();
    assert_eq!(decapsulate(&key, &c), k);
    assert_eq!(write(&key), dk);
    c[7] ^= 1;
    let mut rejected = [0; 32];
    keccak_simd::shake256(&[&dk[2368..], &c], &mut rejected);
    assert_eq!(decapsulate(&key, &c), rejected);

    // In the public part, which is hashed as it is.
    let mut other = dk;
    let n = (0..768)
        .filter(|i| add_modulus(&mut other[1152..2304], *i))
        .count();
    assert!(n > 100);
    let mut hash = [0; 32];
    keccak_simd::sha3_256(&[&other[1152..2336]], &mut hash);
    other[2336..2368].copy_from_slice(&hash);
    let key = DecapsulationKey::from_bytes(&other).expect("the hash is right");
    assert_eq!(key.encapsulation_key()[..], other[1152..2336]);
    assert_eq!(write(&key), other);
    assert!(EncapsulationKey::new(key.encapsulation_key()).is_err());
}

/// The hash check of section 7.3: any change to the public key or to its hash. A change
/// to the rest of the key cannot be noticed.
#[test]
fn damaged_decapsulation_keys() {
    let dk = write(&DecapsulationKey::from_seed(&[1; 64]));
    for i in 0..2400 {
        let mut wrong = dk;
        wrong[i] ^= 0x10;
        let valid = DecapsulationKey::from_bytes(&wrong).is_ok();
        assert_eq!(valid, !(1152..2368).contains(&i), "byte {i}");
    }
}

#[test]
fn nothing_secret_is_printed() {
    let key = DecapsulationKey::from_seed(&[1; 64]);
    assert_eq!(format!("{key:?}"), "DecapsulationKey(..)");
    assert_eq!(InvalidKey.to_string(), "invalid ML-KEM key");
}
