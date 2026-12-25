//! What the operations cost here, without the random bytes of the operating system.
//!
//!     cargo run --release --example speed [operation] [rounds]
//!
//! For exact instruction counts, two runs under `perf stat -e instructions:u` with
//! different numbers of rounds, and the difference.

use ml_kem_simd::{internal, DecapsulationKey, EncapsulationKey};
use std::cell::Cell;
use std::hint::black_box;
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let only = args.next().unwrap_or_default();
    let rounds: u32 = args.next().map_or(20_000, |n| n.parse().expect("a number"));
    let run = |name: &str, f: &mut dyn FnMut()| {
        if !name.starts_with(&only) {
            return;
        }
        let mut best = f64::MAX;
        for _ in 0..10 {
            let start = Instant::now();
            for _ in 0..rounds / 10 {
                f();
            }
            best = best.min(start.elapsed().as_nanos() as f64 / f64::from(rounds / 10));
        }
        println!("{name:44} {best:9.0} ns");
    };

    // Sixteen keys in turn, or the processor learns by heart which numbers `SampleNTT`
    // leaves out.
    let seeds: [[u8; 64]; 16] = std::array::from_fn(|i| [i as u8; 64]);
    let m = [9; 32];
    let keys = seeds.map(|seed| DecapsulationKey::from_seed(&seed));
    let written = keys.each_ref().map(|key| {
        let mut dk = [0; 2400];
        key.write_bytes(&mut dk);
        dk
    });
    let sent = keys.each_ref().map(|key| *key.encapsulation_key());
    let checked = sent.map(|ek| EncapsulationKey::new(&ek).expect("valid"));
    let expanded = checked.each_ref().map(EncapsulationKey::expand);
    let received = expanded.each_ref().map(|ek| {
        let (mut c, mut k) = ([0; 1088], [0; 32]);
        internal::encapsulate_expanded(ek, &m, &mut c, &mut k);
        c
    });
    let count = Cell::new(0);
    let next = || {
        count.set((count.get() + 1) % 16);
        count.get()
    };
    let (mut c, mut k, mut dk) = ([0; 1088], [0; 32], [0; 2400]);

    run("generate", &mut || {
        black_box(DecapsulationKey::from_seed(black_box(&seeds[next()])));
    });
    run("write", &mut || {
        keys[next()].write_bytes(black_box(&mut dk))
    });
    run("check", &mut || {
        black_box(EncapsulationKey::new(black_box(&sent[next()])).expect("valid"));
    });
    run("encapsulate", &mut || {
        internal::encapsulate(&checked[next()], black_box(&m), &mut c, &mut k);
        black_box((&c, &k));
    });
    run("again encapsulate, expanded key", &mut || {
        internal::encapsulate_expanded(&expanded[next()], black_box(&m), &mut c, &mut k);
        black_box((&c, &k));
    });
    run("decapsulate", &mut || {
        let i = next();
        keys[i].decapsulate(black_box(&received[i]), &mut k);
        black_box(&k);
    });
    run("read", &mut || {
        black_box(DecapsulationKey::from_bytes(black_box(&written[next()])).expect("valid"));
    });
    // Both sides of a key exchange: a server checks and encapsulates, a client generates
    // and decapsulates.
    run("server", &mut || {
        let ek = EncapsulationKey::new(black_box(&sent[next()])).expect("valid");
        internal::encapsulate(&ek, black_box(&m), &mut c, &mut k);
        black_box((&c, &k));
    });
    run("client", &mut || {
        let i = next();
        let key = DecapsulationKey::from_seed(black_box(&seeds[i]));
        black_box(key.encapsulation_key());
        key.decapsulate(black_box(&received[i]), &mut k);
        black_box(&k);
    });
}
