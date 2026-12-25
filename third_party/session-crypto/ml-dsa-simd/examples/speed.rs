//! What keys, signatures and verification cost here.
//!
//!     cargo run --release --example speed -p ml-dsa-simd [part of a name] [rounds]
//!
//! Signing takes a random number of attempts, 5.1 on average for the standard. The
//! time given is the mean over the messages 0 to 999, four bytes each: the same ones
//! every time, as the signature is deterministic, and enough to be within about 5% of
//! what more would give. The seed of the key is all zeroes, and the context empty.
//!
//! For exact instruction counts, two runs under `perf stat -e instructions:u` with
//! different numbers of rounds, and the difference.

use ml_dsa_simd::{SigningKey, VerifyingKey};
use std::hint::black_box;
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let only = args.next().unwrap_or_default();
    let rounds: usize = args.next().map_or(20, |n| n.parse().expect("a number"));
    let run = |name: &str, times: usize, f: &mut dyn FnMut(usize)| {
        if !name.contains(&only) {
            return;
        }
        let mut best = f64::MAX;
        for _ in 0..rounds {
            let start = Instant::now();
            (0..times).for_each(&mut *f);
            best = best.min(start.elapsed().as_nanos() as f64 / times as f64);
        }
        println!("{name:44} {best:9.0} ns");
    };

    let key = SigningKey::from_seed(&[0; 32]);
    let public = key.verifying_key();
    let signature = key.sign_deterministic(b"", b"").expect("a signature");
    run("a key from a seed", 100, &mut |_| {
        black_box(SigningKey::from_seed(black_box(&[7; 32])));
    });
    run("signing", 1000, &mut |i| {
        let message = (i as u32).to_le_bytes();
        let _ = black_box(key.sign_deterministic(&message, b""));
    });
    run("a public key from its bytes", 100, &mut |_| {
        black_box(VerifyingKey::from_bytes(black_box(public.as_bytes())));
    });
    run("verifying, the public key being there", 100, &mut |_| {
        assert!(black_box(public).verify(b"", black_box(&signature), b""));
    });
}
