//! What making the long-term keys and signing with them leaves behind: nothing on the
//! stack, in the registers or in freed memory that was made from a private key, but for
//! what is public of it. The method is that of `wavey-rt-core/tests/handshake_residue.rs`,
//! which see; this, too, is about the compiled code, and demands nothing in a build with
//! debug assertions. Run it with `cargo test --release --test residue` in this directory.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_pointer_width = "64"
))]

#[path = "../../wavey-rt-core/tests/support/leftovers.rs"]
mod leftovers;

use keccak_simd::shake256;
use leftovers::{check, psks, Public};
use std::hint::black_box;
use wavey_rt_core::crypto::handshake_transcript;
use wavey_rt_identity::{IdentityCert, IdentityKeypair, RootCaKeypair, MLDSA65_SIG_LEN};

/// A little less than `ml-dsa-simd` and `slh-dsa-simd` overwrite of the stack: 48 and 40 KB.
const ML_DSA: usize = 40 * 1024;
const SLH_DSA: usize = 32 * 1024;

const CLIENT_X: [u8; 32] = [1; 32];
const CLIENT_EK: [u8; 1184] = [2; 1184];
const SERVER_X: [u8; 32] = [3; 32];
const CT: [u8; 1088] = [4; 1088];

/// The seed of an identity key for each of the two secrets.
fn identity(secret: &[u8; 40]) -> IdentityKeypair {
    IdentityKeypair::from_seed(secret.first_chunk().unwrap())
}

fn key_hash(key: &IdentityKeypair) -> [u8; 64] {
    let mut hash = [0; 64];
    shake256(&[&key.public_bytes()], &mut hash);
    hash
}

/// What is signed, mu in FIPS 204: anybody can calculate it from the public key and the
/// message.
fn message_hash(key: &IdentityKeypair) -> [u8; 64] {
    let transcript = handshake_transcript(&CLIENT_X, &CLIENT_EK, &SERVER_X, &CT);
    let context = b"wavey-rt-v1-handshake";
    let prefix = [0, context.len() as u8];
    let mut hash = [0; 64];
    shake256(&[&key_hash(key), &prefix, context, &transcript], &mut hash);
    hash
}

/// What is public of a key: its bytes, as it is kept expanded, its hash, and that of what
/// is signed.
fn identity_key(key: &IdentityKeypair, public: &mut Public) {
    public.add(&key.public_bytes());
    public.add(&key_hash(key));
    public.add(&message_hash(key));
    public.add_memory_of(|| key.public_key());
}

fn sign(key: &IdentityKeypair) -> [u8; MLDSA65_SIG_LEN] {
    key.sign_handshake_deterministic(&CLIENT_X, &CLIENT_EK, &SERVER_X, &CT)
}

#[test]
fn the_identity_key() {
    check("IdentityKeypair::from_seed", ML_DSA, identity, identity_key);
    let keys = psks().map(|s| identity(&s));
    let which = |secret: &[u8; 40]| &keys[usize::from(*secret != psks()[0])];
    let signed = |signature: &[u8; MLDSA65_SIG_LEN], public: &mut Public| {
        for key in &keys {
            identity_key(key, public);
            // One after the other on the stack: the hash of the message, the byte that says
            // whether there is a signature, and the signature.
            public.add(&[&message_hash(key)[..], &[0], signature].concat());
            // Its length is odd, and AArch64 copies the ends of it on their own: there its last
            // six bytes and, after a gap, its first three make two words.
            let (first, last) = (&signature[..3], &signature[MLDSA65_SIG_LEN - 6..]);
            public.add(&[last, &[0; 2], first, &[0]].concat());
            // There, linked as one program, it follows on seven zeros.
            public.add(&[&[0; 7], &signature[..]].concat());
        }
    };
    check(
        "sign_handshake_deterministic",
        ML_DSA,
        |secret| sign(black_box(which(secret))),
        signed,
    );
    check(
        "sign_handshake",
        ML_DSA,
        |secret| which(secret).sign_handshake(&CLIENT_X, &CLIENT_EK, &SERVER_X, &CT),
        signed,
    );
}

/// The two secrets make the private seeds; the public one is the same.
fn root(secret: &[u8; 40]) -> RootCaKeypair {
    let (sk_seed, rest) = secret.split_first_chunk().unwrap();
    RootCaKeypair::from_seeds(sk_seed, rest.first_chunk().unwrap(), &[9; 16])
}

#[test]
fn the_root_key() {
    check("RootCaKeypair::from_seeds", SLH_DSA, root, |key, public| {
        public.add(&key.public_bytes());
    });
    let subject = IdentityKeypair::from_seed(&[5; 32]).public_key();
    let keys = psks().map(|s| root(&s));
    let which = |secret: &[u8; 40]| &keys[usize::from(*secret != psks()[0])];
    let signed = |cert: &IdentityCert, public: &mut Public| {
        public.add(&cert.sig);
        public.add(&cert.subject_pk);
        keys.iter().for_each(|key| public.add(&key.public_bytes()));
    };
    check(
        "certify_identity_deterministic",
        SLH_DSA,
        |secret| which(secret).certify_identity_deterministic(&subject, 1, 2),
        signed,
    );
    check(
        "certify_identity",
        SLH_DSA,
        |secret| which(secret).certify_identity(&subject, 1, 2),
        signed,
    );
}
