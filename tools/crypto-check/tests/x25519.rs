//! `x25519-simd`, every ladder that this processor has, against `x25519-dalek`.

use crypto_check::{cases, random, rounds, BLAKE3};
use x25519_dalek::{PublicKey, StaticSecret};
use x25519_simd::kernel::{self, Kernel};

fn theirs_public(secret: &[u8; 32]) -> [u8; 32] {
    PublicKey::from(&StaticSecret::from(*secret)).to_bytes()
}

fn theirs_shared(secret: &[u8; 32], peer: &[u8; 32]) -> Option<[u8; 32]> {
    let shared = StaticSecret::from(*secret).diffie_hellman(&PublicKey::from(*peer));
    shared.was_contributory().then(|| shared.to_bytes())
}

#[test]
fn the_recorded_answers_are_theirs() {
    let theirs = cases::x25519(BLAKE3, theirs_public, theirs_shared);
    assert_eq!(theirs, cases::X25519);
}

#[test]
fn the_same_bytes() {
    let ladders = Kernel::available();
    for round in 0..rounds(20_000) {
        let (secret, mut peer) = (random(), random());
        if round % 2 == 0 {
            // Half of all u are on the curve's twist, a public key never is.
            peer = theirs_public(&peer);
        }
        let mut public = [0; 32];
        x25519_simd::public_key(&secret, &mut public);
        assert_eq!(public, theirs_public(&secret));
        for ladder in &ladders {
            let mut shared = [0; 32];
            let ours = kernel::shared_secret(*ladder, &secret, &peer, &mut shared);
            let ours = ours.ok().map(|()| shared);
            assert_eq!(ours, theirs_shared(&secret, &peer), "{ladder:?}");
        }
    }
    println!("compared: {ladders:?}");
}
