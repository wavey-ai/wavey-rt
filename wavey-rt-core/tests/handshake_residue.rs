//! What a handshake leaves behind: nothing on the stack, in the registers or in freed
//! memory that was made from a secret. `tests/residue.rs` says the same of sealing and
//! opening.
//!
//! Every call is made twice, with other secrets each time: other random numbers of the
//! operating system and another pre-shared key. What differs afterwards was made from
//! those. It may only be a part of what goes over the network, public keys, ciphertexts
//! and hello tags, or the address of a block of memory. (`tests/support/leftovers.rs`; the
//! library is used as it is shipped, through its public API.) And no call may need more of
//! the stack than it overwrites, whether or not it has left a secret there.
//!
//! Like that test, this is about the compiled code, and it only looks and does not demand
//! in a build with debug assertions. Run it with
//! `cargo test --release -p wavey-rt-core --test handshake_residue`.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_pointer_width = "64"
))]

#[path = "support/leftovers.rs"]
mod leftovers;

use leftovers::{check, psks, Public};
use std::hint::black_box;
use std::net::SocketAddr;
use test_support::residue::wiped_in_all;
use wavey_rt_core::crypto::{aead_kernel, hybrid_encapsulate, EphemeralKeypair, SessionCrypto};
use wavey_rt_core::{CookieKey, HybridKeypair};

/// A little less than the crates and `src/crypto.rs` overwrite of the stack after a call:
/// `x25519-simd` 8 KB, `ml-kem-simd` 16 KB, `HANDSHAKE` 24 KB, which begin further up.
const X25519: usize = 6 * 1024;
const ML_KEM: usize = 12 * 1024;
const HANDSHAKE: usize = 20 * 1024;
/// `aes-gcm-simd` 2 KB after setting up the two keys on a vector kernel.
const TWO_KEYS: usize = 1536;
/// `blake3-simd` 1 KB after a message of one chunk, which is 1024 bytes, and 5 KB after one of
/// two to four.
const ONE_CHUNK: usize = 896;
const FEW_CHUNKS: usize = 4864;
/// `COMPARING`, further up than what `blake3-simd` has overwritten before.
const COMPARING: usize = 384;

/// After a call that calculates a tag and compares it, what [`check`] finds may be the zeroes of
/// `blake3-simd`, `hashed` of them, whatever `COMPARING` is. That is enough if it reaches down to
/// those, over what is in between: the tag that was expected, 32 bytes, and at least one
/// address to return to.
#[track_caller]
fn check_comparison(what: &str, hashed: usize, mut verify: impl FnMut() -> bool) {
    let all = wiped_in_all(COMPARING, || {
        black_box(verify());
    });
    println!("{what}, stack: {all:?} bytes wiped in all, {hashed} of them by blake3-simd");
    assert!(
        cfg!(debug_assertions) || all.is_some_and(|n| n >= hashed + 40),
        "{what} does not wipe all of the comparison: {all:?}"
    );
}

fn session(session: &SessionCrypto, public: &mut Public) {
    public.add(&session.sign_hello(b"hello"));
}

fn hybrid_keys(keys: &HybridKeypair, public: &mut Public) {
    public.add(&keys.x25519_public_bytes());
    let ek = keys.mlkem_ek_bytes();
    public.add(&ek);
    // What the key's matrix and its other part look like when they are kept: that is
    // calculated from the encapsulation key, and is not wiped.
    let expanded = ml_kem_simd::EncapsulationKey::new(&ek).unwrap().expand();
    // SAFETY: numbers of 16 bits and bytes, without padding, for as long as the box lives.
    public.add(unsafe {
        std::slice::from_raw_parts((&raw const *expanded).cast(), size_of_val(&*expanded))
    });
}

#[test]
fn the_client_keys() {
    check(
        "HybridKeypair::generate",
        ML_KEM,
        |_| HybridKeypair::generate(),
        hybrid_keys,
    );
}

#[test]
fn the_servers_answer() {
    let client = HybridKeypair::generate();
    let (x, ek) = (client.x25519_public_bytes(), client.mlkem_ek_bytes());
    check(
        "hybrid_encapsulate",
        HANDSHAKE,
        |psk| hybrid_encapsulate(&x, &ek, Some(psk)).unwrap(),
        |(server_x, ct, crypto), public| {
            public.add(server_x);
            public.add(ct);
            session(crypto, public);
        },
    );
    // A key that is refused at the end of the check, and one that X25519 refuses.
    let mut bad = ek;
    bad[1151] = 0xFF;
    bad[1150] |= 0xF0;
    // Only whether it was refused: the rest of the result would be whatever was in that
    // place before, and copying it would leave this on the stack.
    let refused = |r: &bool, _: &mut Public| assert!(r);
    check(
        "a refused ML-KEM key",
        0,
        |psk| hybrid_encapsulate(&x, &bad, Some(psk)).is_none(),
        refused,
    );
    check(
        "a refused X25519 key",
        HANDSHAKE,
        |psk| hybrid_encapsulate(&[0; 32], &ek, Some(psk)).is_none(),
        refused,
    );
}

#[test]
fn the_client_after_the_answer() {
    // The client's keys are the secret, two of them in turn, and the same buffers.
    let clients = [HybridKeypair::generate(), HybridKeypair::generate()];
    let answers = clients.each_ref().map(|c| {
        let (x, ek) = (c.x25519_public_bytes(), c.mlkem_ek_bytes());
        let (server_x, ct, _) = hybrid_encapsulate(&x, &ek, None).unwrap();
        (x, ek, server_x, ct)
    });
    for tampered in [false, true] {
        let mut answers = answers;
        if tampered {
            for (_, _, _, ct) in &mut answers {
                ct[700] ^= 1;
            }
        }
        check(
            if tampered {
                "decapsulate, another ciphertext"
            } else {
                "decapsulate"
            },
            HANDSHAKE,
            |psk| {
                let which = usize::from(*psk != psks()[0]);
                let (_, _, server_x, ct) = &answers[which];
                clients[which].decapsulate(server_x, ct, Some(psk)).unwrap()
            },
            |crypto, public| {
                for (x, ek, server_x, ct) in &answers {
                    public.add(x);
                    public.add(ek);
                    public.add(server_x);
                    public.add(ct);
                }
                session(crypto, public);
            },
        );
    }
}

#[test]
fn the_classical_handshake() {
    check(
        "EphemeralKeypair::generate",
        X25519,
        |_| EphemeralKeypair::generate(),
        |keys, public| public.add(&keys.public_bytes()),
    );
    let (one, other) = (EphemeralKeypair::generate(), EphemeralKeypair::generate());
    let peer = other.public_bytes();
    check(
        "derive_session",
        HANDSHAKE,
        |psk| one.derive_session(&peer, Some(psk), true),
        session,
    );
}

/// Building the two keys is another function for every kernel, and which one it is, is
/// decided once for the process. An emulator runs one kernel at a time.
#[test]
fn sessions_from_keys_on_every_kernel() {
    if std::env::var_os("WAVEY_RT_AEAD").is_some() {
        println!("kernel: {}", aead_kernel());
        return sessions_from_keys_and_hello_tags();
    }
    for kernel in aes_gcm_simd::Kernel::all().filter(|k| k.is_supported()) {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sessions_from_keys_on_every_kernel",
                "--nocapture",
            ])
            .env("WAVEY_RT_AEAD", kernel.name())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
        assert!(text.contains(&format!("kernel: {kernel}\n")), "{text}");
        assert!(out.status.success(), "{text}");
        println!("{text}");
    }
}

#[test]
fn sessions_from_keys_and_hello_tags() {
    check(
        "from_keys",
        TWO_KEYS,
        |psk| {
            let (tx, rx) = (psk.first_chunk().unwrap(), psk.last_chunk().unwrap());
            SessionCrypto::from_keys(*tx, *rx)
        },
        session,
    );
    // The session is the secret: one for each pre-shared key.
    let sessions = psks().map(|k| {
        let (tx, rx) = (k.first_chunk().unwrap(), k.last_chunk().unwrap());
        SessionCrypto::from_keys(*tx, *rx)
    });
    let which = |psk: &[u8; 40]| &sessions[usize::from(*psk != psks()[0])];
    // The hello of wavey-rt-mio has 92 bytes; two whole blocks and more than that; the longest
    // message that is one chunk, the shortest that needs the tree of BLAKE3, and another.
    for (len, wiped) in [
        (92, ONE_CHUNK),
        (128, ONE_CHUNK),
        (129, ONE_CHUNK),
        (1024, ONE_CHUNK),
        (1025, FEW_CHUNKS),
        (1300, FEW_CHUNKS),
    ] {
        let message = vec![0x5A; len];
        check(
            &format!("sign_hello, {len} bytes"),
            wiped,
            |psk| which(psk).sign_hello(black_box(&message)),
            |tag, public| public.add(tag),
        );
        check(
            &format!("verify_hello, {len} bytes"),
            COMPARING,
            |psk| which(psk).verify_hello(black_box(&message), &[0x77; 32]),
            |ok, _| assert!(!ok),
        );
        check_comparison(
            &format!("verify_hello, {len} bytes"),
            if len <= 1024 { 1024 } else { 5120 },
            || sessions[0].verify_hello(black_box(&message), &[0x77; 32]),
        );
    }
}

#[test]
fn cookies() {
    // The key itself is in the structure: that is wiped when it is dropped.
    let keys = [CookieKey::random(), CookieKey::random()];
    let which = |psk: &[u8; 40]| &keys[usize::from(*psk != psks()[0])];
    let peer: SocketAddr = "[2001:db8::a1]:65535".parse().unwrap();
    check(
        "CookieKey::compute",
        ONE_CHUNK,
        |psk| which(psk).compute(black_box(peer), &[9; 32], 77),
        |cookie, public| public.add(cookie),
    );
    check(
        "CookieKey::verify",
        COMPARING,
        |psk| which(psk).verify(black_box(peer), &[9; 32], 77, &[1; 32]),
        |ok, _| assert!(!ok),
    );
    check_comparison("CookieKey::verify", 1024, || {
        keys[0].verify(black_box(peer), &[9; 32], 77, &[1; 32])
    });
}
