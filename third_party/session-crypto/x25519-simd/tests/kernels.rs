//! The ladders agree with each other, and the public key of every kernel with
//! X25519(k, 9), for random and for special inputs; and the interface does what it
//! says.

use x25519_simd::kernel::{self, shared_secret, Kernel};
use x25519_simd::{public_key, AllZero, SecretKey};

/// splitmix64
fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn random(state: &mut u64) -> [u8; 32] {
    let mut out = [0; 32];
    for chunk in out.chunks_mut(8) {
        chunk.copy_from_slice(&next(state).to_le_bytes());
    }
    out
}

/// What every ladder gives, which must be the same.
fn agreed(k: &[u8; 32], u: &[u8; 32]) -> ([u8; 32], Result<(), AllZero>) {
    let mut first = None;
    for kernel in Kernel::available() {
        let mut out = [0x55; 32];
        let answer = shared_secret(kernel, k, u, &mut out);
        match first {
            None => first = Some((out, answer)),
            Some(f) => assert_eq!(f, (out, answer), "{kernel:?}, k {k:02x?}, u {u:02x?}"),
        }
    }
    first.unwrap()
}

/// What every kernel gives for the public key, which must be the same; and what
/// `public_key` gives is that too.
fn public(k: &[u8; 32]) -> [u8; 32] {
    let mut first = [0x55; 32];
    public_key(k, &mut first);
    for kernel in Kernel::available() {
        let mut out = [0x55; 32];
        kernel::public_key(kernel, k, &mut out);
        assert_eq!(out, first, "{kernel:?}, k {k:02x?}");
    }
    first
}

/// u-coordinates where something may go wrong: 0, 1, -1, p - 1, p, p + 1, 2^255 - 1
/// and others with the top bit set (which is ignored), limbs at their limits.
fn special() -> Vec<[u8; 32]> {
    let mut all = Vec::new();
    let p_plus = |d: i32| {
        // p + d, for small d, as 32 bytes (p = 2^255 - 19).
        let mut x = [0xff; 32];
        x[31] = 0x7f;
        let low = 0xed_i32 + d;
        x[0] = low.rem_euclid(256) as u8;
        assert!((0..256).contains(&low));
        x
    };
    for d in -20..=18 {
        all.push(p_plus(d));
    }
    for small in [0u8, 1, 2, 3, 4, 9, 19, 0xff] {
        let mut x = [0; 32];
        x[0] = small;
        all.push(x);
        x[31] |= 0x80;
        all.push(x);
    }
    all.push([0xff; 32]);
    all.push([0x80; 32]);
    all.push([0x7f; 32]);
    // Bits that fall on the edges of the limbs: 25, 26 and 51 bits.
    for bit in [25, 26, 51, 102, 153, 204, 230, 254, 255] {
        let mut x = [0; 32];
        x[bit / 8] |= 1 << (bit % 8);
        all.push(x);
        let mut y = [0xff; 32];
        y[bit / 8] &= !(1 << (bit % 8));
        all.push(y);
    }
    all
}

#[test]
fn ladders_agree_on_special_points() {
    let mut state = 1;
    for u in special() {
        for _ in 0..20 {
            let _ = agreed(&random(&mut state), &u);
        }
    }
}

#[test]
fn ladders_agree_and_the_public_key_is_x25519_of_9() {
    let n = if cfg!(debug_assertions) {
        2_000
    } else {
        20_000
    };
    let mut state = 2;
    let mut nine = [0; 32];
    nine[0] = 9;
    for i in 0..n {
        let (a, b) = (random(&mut state), random(&mut state));
        let (public_a, public_b) = (public(&a), public(&b));
        assert_eq!(agreed(&a, &nine), (public_a, Ok(())), "{i}");
        // Both sides get the same.
        let (ab, ba) = (agreed(&a, &public_b), agreed(&b, &public_a));
        assert_eq!(ab, ba, "{i}");
        // A random u, on the curve or on its twist.
        let _ = agreed(&a, &random(&mut state));
    }
}

/// Secret keys whose digits are all the same, all at their limits, or mostly zero:
/// with every kernel the public key is X25519(k, 9).
#[test]
fn public_keys_of_special_secrets() {
    let mut nine = [0; 32];
    nine[0] = 9;
    let mut all: Vec<[u8; 32]> = [0x00, 0x08, 0x77, 0x80, 0x88, 0xf8, 0xff]
        .map(|b| [b; 32])
        .to_vec();
    for i in 0..32 {
        for b in [0x01, 0x10, 0x80, 0xff] {
            let mut k = [0; 32];
            k[i] = b;
            all.push(k);
            let mut k = [0xff; 32];
            k[i] = !b;
            all.push(k);
        }
    }
    for k in all {
        assert_eq!((public(&k), Ok(())), agreed(&k, &nine), "k {k:02x?}");
    }
}

#[test]
fn interface() {
    let (alice, alice_public) = SecretKey::generate().unwrap();
    let (bob, bob_public) = SecretKey::from_bytes(&[7; 32]);
    let mut public = [0; 32];
    public_key(&[7; 32], &mut public);
    assert_eq!(public, bob_public);
    let (mut a, mut b) = ([0; 32], [0; 32]);
    alice.shared_secret(&bob_public, &mut a).unwrap();
    bob.shared_secret(&alice_public, &mut b).unwrap();
    assert_eq!(a, b);
    assert_ne!(a, [0; 32]);
    // A point of order 1 and one of order 2: all zero, and an error.
    let mut out = [1; 32];
    assert_eq!(alice.shared_secret(&[0; 32], &mut out), Err(AllZero));
    assert_eq!(out, [0; 32]);
    let mut one = [0; 32];
    one[0] = 1;
    assert_eq!(
        x25519_simd::shared_secret(&[9; 32], &one, &mut out),
        Err(AllZero)
    );
    // Nothing printed.
    assert_eq!(format!("{alice:?}"), "SecretKey(..)");
}
