//! What the operations cost here, with every ladder that the processor has.
//!
//!     cargo run --release --example speed [part of a name] [rounds]
//!
//! For exact instruction counts, two runs under `perf stat -e instructions:u` with
//! different numbers of rounds, and the difference: each round is 11 calls.

use std::hint::black_box;
use std::time::Instant;
use x25519_simd::kernel::{public_key, shared_secret, Kernel};

type Call = Box<dyn Fn(&[u8; 32], &[u8; 32], &mut [u8; 32])>;

fn main() {
    let mut args = std::env::args().skip(1);
    let only = args.next().unwrap_or_default();
    let rounds: usize = args.next().map_or(400, |n| n.parse().expect("a number"));
    let secret = [0x5a; 32];
    let mut peer = [0; 32];
    x25519_simd::public_key(&[0x33; 32], &mut peer);
    let mut calls: Vec<(String, Call)> = Vec::new();
    for kernel in Kernel::available() {
        calls.push((
            format!("public_key {kernel:?}"),
            Box::new(move |k, _, out| public_key(kernel, k, out)),
        ));
    }
    for kernel in Kernel::available() {
        calls.push((
            format!("shared_secret {kernel:?}"),
            Box::new(move |k, u, out| shared_secret(kernel, k, u, out).expect("not zero")),
        ));
    }
    calls.retain(|(name, _)| name.contains(&only));
    // In turns, so that all see the same state of the machine.
    let mut times = vec![Vec::new(); calls.len()];
    for _ in 0..rounds {
        for ((_, call), times) in calls.iter().zip(&mut times) {
            let mut out = [0; 32];
            call(&secret, &peer, &mut out);
            let start = Instant::now();
            for _ in 0..10 {
                call(black_box(&secret), black_box(&peer), black_box(&mut out));
            }
            times.push(start.elapsed().as_nanos() as f64 / 10.0);
        }
    }
    for ((name, _), times) in calls.iter().zip(&mut times) {
        times.sort_by(f64::total_cmp);
        println!(
            "{name:28} best {:8.0} ns   median {:8.0} ns",
            times[0],
            times[times.len() / 2]
        );
    }
}
