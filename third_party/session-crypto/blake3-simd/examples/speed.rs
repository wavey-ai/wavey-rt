//! What the operations of wavey-rt cost here, and inputs of other lengths.
//!
//!     cargo run --release --example speed [part of a name] [rounds]
//!
//! For exact instruction counts, two runs under `perf stat -e instructions:u` with
//! different numbers of rounds, and the difference.

use blake3_simd::kernels::{self, Kernel};
use blake3_simd::{keyed_hash, DeriveKey, Hasher};
use std::hint::black_box;
use std::time::Instant;

struct Speed {
    only: String,
    rounds: u32,
}

impl Speed {
    fn run(&self, name: &str, mut f: impl FnMut()) {
        if !name.contains(&self.only) {
            return;
        }
        let mut best = f64::MAX;
        for _ in 0..10 {
            let start = Instant::now();
            for _ in 0..self.rounds / 10 {
                f();
            }
            best = best.min(start.elapsed().as_nanos() as f64 / f64::from(self.rounds / 10));
        }
        println!("{name:52} {best:9.0} ns");
    }
}

fn main() {
    const CONTEXT: DeriveKey = DeriveKey::new("blake3-simd 2026-12-25 speed");
    let mut args = std::env::args().skip(1);
    let speed = Speed {
        only: args.next().unwrap_or_default(),
        rounds: args
            .next()
            .map_or(100_000, |n| n.parse().expect("a number")),
    };
    println!("{:?} of {:?}", Kernel::detected(), Kernel::available());
    let input: Vec<u8> = (0..65_536).map(|i| (i % 251) as u8).collect();
    let key = black_box([7; 32]);
    let mut out = [0; 32];
    for len in [
        47, 59, 64, 512, 1024, 1312, 2048, 2336, 4096, 8192, 16_384, 65_536,
    ] {
        let input = &input[..len];
        speed.run(&format!("keyed_hash of {len}"), || {
            keyed_hash(&key, black_box(input), &mut out);
            black_box(&out);
        });
    }
    for kernel in Kernel::available() {
        for len in [47, 2336, 16_384] {
            let input = &input[..len];
            speed.run(&format!("keyed_hash of {len}, {kernel:?}"), || {
                kernels::keyed_hash(kernel, &key, black_box(input), &mut out);
                black_box(&out);
            });
        }
    }
    let mut keys = [0; 64];
    let parts: [&[u8]; 3] = [&input[..64], &input[..1184], &input[..1088]];
    speed.run("two keys from 2336 bytes in three parts", || {
        CONTEXT.derive_parts(black_box(&parts), &mut keys);
        black_box(&keys);
    });
    speed.run("the same with a Hasher", || {
        let mut hasher = CONTEXT.hasher();
        for part in black_box(&parts) {
            hasher.update(part);
        }
        hasher.finalize(&mut keys);
        black_box(&keys);
    });
    speed.run("a Hasher for 47 bytes", || {
        let mut hasher = Hasher::keyed(&key);
        hasher.update(black_box(&input[..47]));
        hasher.finalize(&mut out);
        black_box(&out);
    });
    let blocks = black_box([[3; 64], [5; 64]]);
    speed.run("derive_two", || {
        let (a, b) = keys.split_at_mut(32);
        let (a, b) = (
            a.first_chunk_mut().expect("32"),
            b.first_chunk_mut().expect("32"),
        );
        CONTEXT.derive_two([&blocks[0], &blocks[1]], [a, b]);
        black_box(&keys);
    });
}
