//! What the functions for everybody promise.

use slh_dsa_simd::internal::{self, Kernel};
use slh_dsa_simd::{
    InvalidKey, PublicKey, SignError, SigningKey, MAX_CONTEXT_LEN, SECRET_KEY_LEN, SEED_LEN,
    SIGNATURE_LEN,
};
use std::collections::HashSet;

const MESSAGE: &[u8] = b"the key of a server, and from when to when it holds";
const CONTEXT: &[u8] = b"a context";

fn key() -> SigningKey {
    SigningKey::from_seeds(&[1; 16], &[2; 16], &[3; 16])
}

fn signed() -> (PublicKey, [u8; SIGNATURE_LEN]) {
    let mut signature = [0; SIGNATURE_LEN];
    let key = key();
    key.sign(MESSAGE, CONTEXT, &mut signature).unwrap();
    (key.public_key(), signature)
}

#[test]
fn a_new_key_signs() {
    let (a, b) = (
        SigningKey::generate().unwrap(),
        SigningKey::generate().unwrap(),
    );
    assert_ne!(a.public_key(), b.public_key());
    let mut signature = [0; SIGNATURE_LEN];
    a.sign(MESSAGE, CONTEXT, &mut signature).unwrap();
    assert!(a.public_key().verify(MESSAGE, CONTEXT, &signature));
    assert!(!b.public_key().verify(MESSAGE, CONTEXT, &signature));
}

/// All three seeds of a new key are random, and all of each: a key with a part that
/// is not would work just as well. In 64 keys every bit is 0 at least once, and 1.
#[test]
fn a_new_key_is_all_random() {
    let (mut seeds, mut ones, mut zeroes) = (HashSet::new(), [0; 48], [0; 48]);
    for _ in 0..64 {
        let mut bytes = [0; SECRET_KEY_LEN];
        SigningKey::generate().unwrap().write_to(&mut bytes);
        let random = &bytes[..3 * SEED_LEN];
        for seed in random.as_chunks::<SEED_LEN>().0 {
            assert!(seeds.insert(*seed));
        }
        for (i, b) in random.iter().enumerate() {
            ones[i] |= b;
            zeroes[i] |= !b;
        }
    }
    assert_eq!((ones, zeroes), ([0xFF; 48], [0xFF; 48]));
}

/// So are the random bytes of a signature, from which `R` is made, the first 16 bytes
/// of it. With only one of them, two of a hundred signatures would have the same.
#[test]
fn every_signature_is_random() {
    let key = key();
    let some = || {
        let mut signature = [0; SIGNATURE_LEN];
        let mut r = Vec::new();
        for _ in 0..16 {
            key.sign(MESSAGE, CONTEXT, &mut signature).unwrap();
            r.push(signature[..16].to_vec());
        }
        r
    };
    let all: HashSet<_> = std::thread::scope(|s| {
        let threads = [(); 8].map(|()| s.spawn(some));
        threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect()
    });
    assert_eq!(all.len(), 8 * 16);
}

#[test]
fn random_and_deterministic() {
    let key = key();
    let sign = |random| {
        let mut signature = [0; SIGNATURE_LEN];
        if random {
            key.sign(MESSAGE, CONTEXT, &mut signature)
        } else {
            key.sign_deterministic(MESSAGE, CONTEXT, &mut signature)
        }
        .unwrap();
        assert!(key.public_key().verify(MESSAGE, CONTEXT, &signature));
        signature
    };
    assert!(sign(false) == sign(false));
    assert!(sign(true) != sign(true));
    assert!(sign(true) != sign(false));
}

#[test]
fn contexts() {
    let key = key();
    let (long, too_long) = ([7; MAX_CONTEXT_LEN], [7; MAX_CONTEXT_LEN + 1]);
    let mut signature = [0; SIGNATURE_LEN];
    for context in [&[][..], &long] {
        key.sign(MESSAGE, context, &mut signature).unwrap();
        assert!(key.public_key().verify(MESSAGE, context, &signature));
        assert!(!key.public_key().verify(MESSAGE, CONTEXT, &signature));
        // The context is not a part of the message.
        let joined = [context, MESSAGE].concat();
        assert_eq!(
            key.public_key().verify(&joined, &[], &signature),
            context.is_empty()
        );
    }
    // Of the last signature there is nothing left.
    let error = key.sign(MESSAGE, &too_long, &mut signature);
    assert!(matches!(error, Err(SignError::ContextTooLong)));
    assert!(signature == [0; SIGNATURE_LEN]);
    signature = [1; SIGNATURE_LEN];
    let error = key.sign_deterministic(MESSAGE, &too_long, &mut signature);
    assert!(matches!(error, Err(SignError::ContextTooLong)));
    assert!(signature == [0; SIGNATURE_LEN]);
    // 256 would be a length of 0 in one byte.
    let (public, signature) = signed();
    assert!(!public.verify(MESSAGE, &too_long, &signature));
}

/// Every node of a signature counts, and so does each of the two halves of the key,
/// of which the digest of the message is made. For the root that is not all: see
/// `every_bit_of_the_root`.
#[test]
fn one_wrong_bit() {
    let (public, signature) = signed();
    assert!(public.verify(MESSAGE, CONTEXT, &signature));
    for node in 0..SIGNATURE_LEN / 16 {
        let mut wrong = signature;
        let bit = node * 37 % 128;
        wrong[16 * node + bit / 8] ^= 1 << (bit % 8);
        assert!(!public.verify(MESSAGE, CONTEXT, &wrong), "node {node}");
    }
    for bit in 0..256 {
        let mut wrong = public.to_bytes();
        wrong[bit / 8] ^= 1 << (bit % 8);
        assert!(!PublicKey::from_bytes(wrong).verify(MESSAGE, CONTEXT, &signature));
    }
    for i in 0..MESSAGE.len() {
        let mut wrong = MESSAGE.to_vec();
        wrong[i] ^= 1;
        assert!(!public.verify(&wrong, CONTEXT, &signature));
    }
}

/// The root that a signature leads to is compared with all of that in the key.
///
/// The signature is made with a key that has a wrong bit in its root, so that both
/// sides make the same digest, and nothing is wrong but the root in the end.
#[test]
fn every_bit_of_the_root() {
    let mut bytes = [0; SECRET_KEY_LEN];
    key().write_to(&mut bytes);
    let refused = |bit: usize| {
        let mut wrong = bytes;
        // The last one changes nothing.
        if let Some(byte) = wrong[48..].get_mut(bit / 8) {
            *byte ^= 1 << (bit % 8);
        }
        let mut signature = [0; SIGNATURE_LEN];
        let kernel = Kernel::for_signing();
        internal::sign(kernel, &wrong, &[MESSAGE], &[4; 16], &mut signature);
        let public = wrong.last_chunk().unwrap();
        for kernel in Kernel::all() {
            let good = internal::verify(kernel, public, &[MESSAGE], &signature);
            assert_eq!(good, bit == 128, "bit {bit}, {kernel:?}");
        }
    };
    std::thread::scope(|s| {
        for first in 0..8 {
            s.spawn(move || (first..=128).step_by(8).for_each(refused));
        }
    });
}

#[test]
fn malformed_signatures() {
    let (public, signature) = signed();
    for len in [
        0,
        1,
        16,
        SIGNATURE_LEN - 16,
        SIGNATURE_LEN - 1,
        SIGNATURE_LEN + 1,
        SIGNATURE_LEN + 16,
        2 * SIGNATURE_LEN,
    ] {
        let mut other = signature.to_vec();
        other.resize(len, 0);
        assert!(!public.verify(MESSAGE, CONTEXT, &other), "{len}");
    }
    for byte in [0, 0xFF] {
        assert!(!public.verify(MESSAGE, CONTEXT, &[byte; SIGNATURE_LEN]));
    }
    // Two trees of the few-time signature, and two layers, in each other's place.
    for (a, b, len) in [(16, 16 + 208, 208), (2928, 2928 + 704, 704)] {
        let mut wrong = signature;
        let (first, second) = wrong.split_at_mut(b);
        first[a..a + len].swap_with_slice(&mut second[..len]);
        assert!(!public.verify(MESSAGE, CONTEXT, &wrong));
    }
}

#[test]
fn a_stored_key() {
    let key = key();
    let mut bytes = [0; SECRET_KEY_LEN];
    key.write_to(&mut bytes);
    let again = SigningKey::from_bytes(&bytes).unwrap();
    assert_eq!(again.public_key(), key.public_key());
    let (mut a, mut b) = ([0; SIGNATURE_LEN], [0; SIGNATURE_LEN]);
    key.sign_deterministic(MESSAGE, CONTEXT, &mut a).unwrap();
    again.sign_deterministic(MESSAGE, CONTEXT, &mut b).unwrap();
    assert!(a == b);
    for i in 0..SECRET_KEY_LEN {
        let mut wrong = bytes;
        wrong[i] ^= 0x10;
        let read = SigningKey::from_bytes(&wrong);
        if !(16..32).contains(&i) {
            assert_eq!(read.err(), Some(InvalidKey));
            continue;
        }
        // Nothing public depends on `SK.prf`: as documented, the key is taken, and
        // its signatures are others, and valid.
        let read = read.unwrap();
        assert_eq!(read.public_key(), key.public_key());
        read.sign_deterministic(MESSAGE, CONTEXT, &mut b).unwrap();
        assert!(a != b);
        assert!(key.public_key().verify(MESSAGE, CONTEXT, &b));
    }
}

#[test]
fn nothing_secret_is_printed() {
    let printed = format!("{:?}", key());
    assert_eq!(printed, format!("SigningKey({:?})", key().public_key()));
}

/// Whatever comes from the network, the answer is no.
#[test]
fn garbage() {
    let (public, signature) = signed();
    let public = public.to_bytes();
    let message: [&[u8]; 3] = [&[0, CONTEXT.len() as u8], CONTEXT, MESSAGE];
    let kernel = Kernel::for_signing();
    for i in 0..=200u32 {
        let mut garbage = signature;
        let nodes = garbage.as_chunks_mut::<16>().0;
        // All of it, or from some node on: from the first to the last, and at the end
        // from none, so that the genuine one is among them.
        let first = (i as usize).saturating_sub(100) * nodes.len() / 100;
        for (n, bytes) in nodes.iter_mut().enumerate().skip(first) {
            let hash = internal::sha256(kernel, &[&i.to_le_bytes(), &n.to_le_bytes()]);
            bytes.copy_from_slice(&hash[..16]);
        }
        for kernel in Kernel::all() {
            let good = internal::verify(kernel, &public, &message, &garbage);
            assert_eq!(good, i == 200, "{i}, {kernel:?}");
        }
    }
}

/// Every engine makes the same signatures and accepts those of the others, for more
/// messages than NIST has vectors.
#[test]
fn engines_agree() {
    for i in 0..if cfg!(debug_assertions) { 3 } else { 20 } {
        let mut key = [0; SECRET_KEY_LEN];
        let seed = internal::sha256(Kernel::for_signing(), &[&[i]]);
        key[..32].copy_from_slice(&seed);
        key[32..48].copy_from_slice(&seed[8..24]);
        let mut root = [0; 16];
        internal::public_root(Kernel::for_signing(), key.first_chunk().unwrap(), &mut root);
        key[48..].copy_from_slice(&root);
        let public = key[32..].try_into().unwrap();
        let message: [&[u8]; 2] = [&seed[..i as usize], &key[32..]];
        let mut first = None;
        for kernel in Kernel::all() {
            let mut signature = [0; SIGNATURE_LEN];
            internal::sign(kernel, &key, &message, &[i; 16], &mut signature);
            assert!(
                *first.get_or_insert(signature) == signature,
                "{kernel:?} {i}"
            );
            for kernel in Kernel::all() {
                assert!(internal::verify(kernel, &public, &message, &signature));
            }
        }
    }
}
