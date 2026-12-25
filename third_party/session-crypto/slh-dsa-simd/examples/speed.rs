//! What a key, a signature and a verification cost here, with each engine.
//!
//!     cargo run --release --example speed [part of a name] [rounds]
//!
//! For exact instruction counts, two runs under `perf stat -e instructions:u` with
//! different numbers of rounds, and the difference.

use slh_dsa_simd::internal::{public_root, sign, verify, Kernel};
use slh_dsa_simd::{SECRET_KEY_LEN, SIGNATURE_LEN};
use std::hint::black_box;
use std::time::Instant;

fn run(name: &str, only: &str, rounds: u32, mut f: impl FnMut()) {
    if !name.contains(only) {
        return;
    }
    let mut times: Vec<_> = (0..rounds)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed().as_nanos() as f64 / 1000.0
        })
        .collect();
    times.sort_by(f64::total_cmp);
    let middle = times.get(times.len() / 2).copied().unwrap_or_default();
    println!("{name:32} {middle:10.1} us");
}

fn main() {
    let mut args = std::env::args().skip(1);
    let only = args.next().unwrap_or_default();
    let rounds = args.next().map_or(20, |n| n.parse().expect("a number"));
    let mut key = [7; SECRET_KEY_LEN];
    let mut root = [0; 16];
    public_root(
        Kernel::for_signing(),
        key.first_chunk().expect("48"),
        &mut root,
    );
    key[48..].copy_from_slice(&root);
    let public = key[32..].try_into().expect("32");
    // As long as what wavey-rt signs: a key of ML-DSA-65, two times and a context.
    let message: [&[u8]; 2] = [&[0, 25], &[9; 25 + 1968]];
    let mut signature = [0; SIGNATURE_LEN];
    sign(
        Kernel::for_signing(),
        &key,
        &message,
        &[1; 16],
        &mut signature,
    );
    for kernel in Kernel::all() {
        // Without what is in the brackets, which is only proof.
        let name = format!("{kernel:?}");
        let name = name.split('(').next().unwrap_or(&name);
        run(&format!("{name} key"), &only, rounds, || {
            let seeds = black_box(&key).first_chunk().expect("48");
            public_root(kernel, seeds, black_box(&mut root));
        });
        run(&format!("{name} signature"), &only, rounds, || {
            let mut signature = [0; SIGNATURE_LEN];
            sign(kernel, black_box(&key), &message, &[1; 16], &mut signature);
            black_box(&signature);
        });
        run(&format!("{name} verification"), &only, 50 * rounds, || {
            assert!(verify(kernel, &public, &message, black_box(&signature)));
        });
    }
}
