//! What is not a key, not a signature or not for this message: all of it is refused,
//! and nothing panics. The tests run with overflow checks when built without
//! `--release`.

use ml_dsa_simd::{
    Error, SigningKey, VerifyingKey, EXPANDED_KEY_LEN, MAX_CONTEXT_LEN, PUBLIC_KEY_LEN,
    SIGNATURE_LEN,
};
use test_support::hex;

const MESSAGE: &[u8] = b"a message";
const CONTEXT: &[u8] = b"a context";

fn key() -> SigningKey {
    SigningKey::from_seed(&[42; 32])
}

fn expanded(key: &SigningKey) -> [u8; EXPANDED_KEY_LEN] {
    let mut bytes = [0; EXPANDED_KEY_LEN];
    key.write_expanded(&mut bytes);
    bytes
}

/// Any bit, so that there is no other signature for anybody to make from one.
#[test]
fn a_signature_with_a_wrong_bit() {
    let key = key();
    let mut signature = key.sign_deterministic(MESSAGE, CONTEXT).unwrap();
    let public = key.verifying_key();
    assert!(public.verify(MESSAGE, &signature, CONTEXT));
    for i in 0..8 * SIGNATURE_LEN {
        signature[i / 8] ^= 1 << (i % 8);
        assert!(!public.verify(MESSAGE, &signature, CONTEXT), "bit {i}");
        signature[i / 8] ^= 1 << (i % 8);
    }
    assert!(public.verify(MESSAGE, &signature, CONTEXT));
}

#[test]
fn a_signature_of_another_length() {
    let key = key();
    let mut signature = key.sign(MESSAGE, CONTEXT).unwrap().to_vec();
    for len in 0..SIGNATURE_LEN {
        assert!(!key
            .verifying_key()
            .verify(MESSAGE, &signature[..len], CONTEXT));
    }
    signature.push(0);
    assert!(!key.verifying_key().verify(MESSAGE, &signature, CONTEXT));
}

#[test]
fn a_public_key_with_a_wrong_bit() {
    let key = key();
    let signature = key.sign(MESSAGE, CONTEXT).unwrap();
    let mut bytes = *key.verifying_key().as_bytes();
    for i in 0..PUBLIC_KEY_LEN {
        bytes[i] ^= 1 << (i % 8);
        let other = VerifyingKey::from_bytes(&bytes);
        assert_ne!(other, *key.verifying_key());
        assert!(!other.verify(MESSAGE, &signature, CONTEXT), "byte {i}");
        bytes[i] ^= 1 << (i % 8);
    }
    for len in [0, 32, PUBLIC_KEY_LEN - 1] {
        let short = VerifyingKey::try_from(&bytes[..len]);
        assert_eq!(short, Err(Error::InvalidKey));
    }
    let long = [&bytes[..], &[0]].concat();
    assert_eq!(VerifyingKey::try_from(&long[..]), Err(Error::InvalidKey));
    let same = VerifyingKey::try_from(&bytes[..]).unwrap();
    assert!(same.verify(MESSAGE, &signature, CONTEXT));
}

/// Its length is a byte: what is longer must be refused and not cut, neither by the
/// signer nor by the verifier (RUSTSEC-2026-0657).
#[test]
fn a_context_that_is_too_long() {
    let (key, long) = (key(), [7; 600]);
    let public = key.verifying_key();
    let mut signatures = Vec::new();
    for len in [0, 1, MAX_CONTEXT_LEN - 1, MAX_CONTEXT_LEN] {
        let signature = key.sign(MESSAGE, &long[..len]).unwrap();
        assert!(public.verify(MESSAGE, &signature, &long[..len]));
        signatures.push(signature);
    }
    for len in 256..=600 {
        let context = &long[..len];
        assert_eq!(key.sign(MESSAGE, context), Err(Error::ContextTooLong));
        let made = key.sign_deterministic(MESSAGE, context);
        assert_eq!(made, Err(Error::ContextTooLong));
        // Those for the lengths that it would have if it was cut are among them.
        for signature in &signatures {
            assert!(!public.verify(MESSAGE, signature, context));
        }
    }
}

/// Where the context ends and the message begins is signed too.
#[test]
fn another_message_or_context() {
    let key = key();
    let signature = key.sign(b"bc", b"a").unwrap();
    let public = key.verifying_key();
    assert!(public.verify(b"bc", &signature, b"a"));
    for (message, context) in [
        (&b"c"[..], &b"ab"[..]),
        (b"abc", b""),
        (b"", b"abc"),
        (b"bc", b""),
        (b"bc", b"b"),
        (b"bd", b"a"),
        (b"bc\0", b"a"),
        (b"a", b"bc"),
    ] {
        assert!(!public.verify(message, &signature, context));
    }
    let other = SigningKey::from_seed(&[43; 32]);
    assert!(!other.verifying_key().verify(b"bc", &signature, b"a"));
}

/// Every byte of an expanded key is checked but for the 32 of `K`, which go into a
/// hash with the message and can be anything.
#[test]
fn an_expanded_key_with_a_wrong_byte() {
    let mut bytes = expanded(&key());
    assert_eq!(expanded(&SigningKey::from_expanded(&bytes).unwrap()), bytes);
    for i in 0..EXPANDED_KEY_LEN {
        let right = bytes[i];
        // The least that can be wrong, for the short polynomials a number that is
        // too large, and anything.
        for wrong in [right ^ 1, right | 0x0f, right | 0xf0, !right] {
            if wrong == right {
                continue;
            }
            bytes[i] = wrong;
            match SigningKey::from_expanded(&bytes) {
                Ok(key) => {
                    assert!((32..64).contains(&i), "byte {i}");
                    let signature = key.sign(MESSAGE, CONTEXT).unwrap();
                    assert!(key.verifying_key().verify(MESSAGE, &signature, CONTEXT));
                }
                Err(e) => {
                    assert_eq!(e, Error::InvalidKey);
                    assert!(!(32..64).contains(&i), "byte {i}");
                }
            }
        }
        bytes[i] = right;
    }
    for byte in [0, 0x44, 0xff] {
        assert!(SigningKey::from_expanded(&[byte; EXPANDED_KEY_LEN]).is_err());
    }
}

/// Keys and signatures of the largest and the smallest numbers, in all ways that fit
/// together: nothing overflows.
#[test]
fn extreme_numbers() {
    let hints: [(&[u8], [u8; 6]); 3] = [
        (&[], [0; 6]),
        (&[0, 1, 2, 3, 4, 5, 6, 7], [8; 6]),
        (&[0, 0, 0, 0, 0, 255], [1, 2, 3, 4, 5, 6]),
    ];
    // The largest z that is allowed, of either sign, in 20 bits: 2^19 - z; and one
    // more, and the largest that fits.
    let z = [
        196u64 + 1,
        (1 << 20) - 196 - 1,
        196,
        (1 << 20) - 196,
        0,
        0xf_ffff,
    ];
    for key in [0, 0xff, 0x55].map(|b| VerifyingKey::from_bytes(&[b; PUBLIC_KEY_LEN])) {
        for (a, b) in z.iter().flat_map(|a| z.iter().map(move |b| (*a, *b))) {
            for (indices, ends) in hints {
                let mut signature = [0x99; SIGNATURE_LEN];
                let pair = u64::to_le_bytes(a | b << 20);
                for out in signature[48..48 + 3200].as_chunks_mut::<5>().0 {
                    out.copy_from_slice(&pair[..5]);
                }
                signature[48 + 3200..].fill(0);
                signature[48 + 3200..][..indices.len()].copy_from_slice(indices);
                signature[SIGNATURE_LEN - 6..].copy_from_slice(&ends);
                assert!(!key.verify(MESSAGE, &signature, CONTEXT));
            }
        }
    }
}

#[test]
fn signatures_differ_and_deterministic_ones_do_not() {
    let key = SigningKey::generate().unwrap();
    assert_ne!(
        SigningKey::generate().unwrap().verifying_key(),
        key.verifying_key()
    );
    let [a, b] = [(); 2].map(|()| key.sign(MESSAGE, CONTEXT).unwrap());
    assert_ne!(a, b);
    let [c, d] = [(); 2].map(|()| key.sign_deterministic(MESSAGE, CONTEXT).unwrap());
    assert_eq!(c, d);
    for signature in [a, b, c] {
        assert!(key.verifying_key().verify(MESSAGE, &signature, CONTEXT));
    }
}

#[test]
fn a_private_key_is_not_printed() {
    let key = key();
    assert_eq!(format!("{key:?}"), "SigningKey(ML-DSA-65, ..)");
    let public = format!("{:?}", key.verifying_key());
    let hash = hex(&expanded(&key)[64..72]);
    assert_eq!(public, format!("VerifyingKey(ML-DSA-65, {hash}..)"));
}

/// Keys can be shared between threads, as wavey-rt does.
#[test]
fn keys_can_be_shared() {
    fn shared<T: Send + Sync + 'static>() {}
    shared::<SigningKey>();
    shared::<VerifyingKey>();
    shared::<Error>();
}
