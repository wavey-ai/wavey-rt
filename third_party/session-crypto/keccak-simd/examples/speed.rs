//! What the operations of ML-KEM-768 and ML-DSA-65 cost here.
//!
//!     cargo run --release --example speed [part of a name] [rounds]
//!
//! For exact instruction counts, two runs under `perf stat -e instructions:u` with
//! different numbers of rounds, and the difference.

use keccak_simd::{sha3_256, sha3_512, shake256, Shake128Batch, Shake256Batch};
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
        println!("{name:44} {best:9.0} ns");
    }

    fn streams<const N: usize>(&self) {
        let last: [[u8; 2]; N] = core::array::from_fn(|j| [j as u8, 1]);
        let nonce: [[u8; 1]; N] = core::array::from_fn(|j| [j as u8]);
        let (mut a, mut b) = ([[0u8; 504]; N], [[0u8; 128]; N]);
        let mut c = Box::new([[0u8; 640]; N]);
        self.run(&format!("matrix of ML-KEM, {N} entries, 504 bytes"), || {
            let mut s = Shake128Batch::<N>::new();
            s.start_seeded(black_box(&[7; 32]), &last);
            s.squeeze(a.each_mut());
            black_box(&a);
        });
        self.run(&format!("noise of ML-KEM, {N} polynomials"), || {
            let mut s = Shake256Batch::<N>::new();
            s.start_seeded(black_box(&[7; 32]), &nonce);
            s.squeeze(b.each_mut());
            black_box(&b);
        });
        self.run(&format!("mask of ML-DSA, {N} polynomials"), || {
            let mut s = Shake256Batch::<N>::new();
            s.start_seeded(black_box(&[7; 64]), &last);
            s.squeeze(c.each_mut());
            black_box(&c);
        });
    }

    /// Pieces of a block, as many as give whole blocks: the smaller they are, the more
    /// it counts how words are copied out of the states.
    fn pieces<const N: usize, const M: usize>(&self) {
        let last: [[u8; 2]; N] = core::array::from_fn(|j| [j as u8, 1]);
        let mut s = Shake256Batch::<N>::new();
        s.start_seeded(&[7; 32], &last);
        let mut out = [[0u8; M]; N];
        let name = format!("SHAKE256, {N} streams, 17 times {M} bytes");
        self.run(&name, || {
            for _ in 0..17 {
                s.squeeze(out.each_mut());
                black_box(&out);
            }
        });
    }

    fn all_pieces<const N: usize>(&self) {
        self.pieces::<N, 16>();
        self.pieces::<N, 32>();
        self.pieces::<N, 64>();
        self.pieces::<N, 128>();
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let speed = Speed {
        only: args.next().unwrap_or_default(),
        rounds: args
            .next()
            .map_or(100_000, |n| n.parse().expect("a number")),
    };
    let (mut a, mut b) = ([0; 32], [0; 64]);
    let (key, ciphertext) = ([7u8; 1184], [7u8; 1088]);
    speed.run("SHA3-512 of 33 bytes", || {
        sha3_512(&[black_box(&[7; 33])], &mut b);
        black_box(&b);
    });
    speed.run("SHA3-256 of 1184 bytes", || {
        sha3_256(&[black_box(&key)], &mut a);
        black_box(&a);
    });
    speed.run("SHAKE256 of 32 and 1088 bytes", || {
        shake256(&[black_box(&[7; 32]), &ciphertext], &mut a);
        black_box(&a);
    });
    speed.streams::<1>();
    speed.streams::<3>();
    speed.streams::<4>();
    speed.streams::<5>();
    speed.streams::<7>();
    speed.streams::<8>();
    speed.streams::<9>();
    speed.all_pieces::<4>();
    speed.all_pieces::<5>();
    speed.all_pieces::<7>();
    speed.all_pieces::<8>();
}
