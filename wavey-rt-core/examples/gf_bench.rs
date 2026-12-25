//! Focused micro-benchmark for the GF(2^8) kernels and the FEC encode/decode
//! paths built on them.
//!
//! ```text
//! cargo run --release -p wavey-rt-core --example gf_bench [filter] [reps]
//! ```
//!
//! Every row is the minimum over `reps` repetitions (default 15) of a batch
//! sized to run for about a millisecond, printed as `name ns` so runs of two
//! builds can be interleaved and compared line by line. Only APIs that exist
//! in every revision are used, so the same file benchmarks old and new code.

use std::hint::black_box;
use std::time::Instant;
use wavey_rt_core::fec::{encode_repair, FecDecoder, SourceMeta, MAX_SYMBOL_LEN};
use wavey_rt_core::gf256;

/// Slab stride of the session's send/receive rings.
const STRIDE: usize = 1472;
const MAX_W: usize = 64;

fn best<F: FnMut(u16)>(reps: usize, iters: usize, mut f: F) -> f64 {
    let mut b = f64::MAX;
    for _ in 0..reps {
        let t = Instant::now();
        for i in 0..iters {
            f(i as u16 + 1);
        }
        let ns = t.elapsed().as_nanos() as f64 / iters as f64;
        if ns < b {
            b = ns;
        }
    }
    b
}

/// Picks an iteration count that makes one repetition last about 1 ms.
fn iters_for(ns_estimate: f64) -> usize {
    ((1_000_000.0 / ns_estimate.max(1.0)) as usize).clamp(200, 400_000)
}

struct Bench {
    filter: Option<String>,
    reps: usize,
}

impl Bench {
    fn run<F: FnMut(u16)>(&self, name: &str, per: usize, bytes: usize, mut f: F) {
        if let Some(flt) = &self.filter {
            if !name.contains(flt.as_str()) {
                return;
            }
        }
        let est = best(3, 200, &mut f);
        let iters = iters_for(est);
        let ns = best(self.reps, iters, &mut f);
        if bytes > 0 {
            println!(
                "{name:<44} {ns:>9.1} ns  {:>7.2} ns/src  {:>6.1} GB/s",
                ns / per as f64,
                bytes as f64 / ns
            );
        } else {
            println!("{name:<44} {ns:>9.1} ns  {:>7.2} ns/src", ns / per as f64);
        }
    }
}

fn meta(i: usize, plen: usize) -> SourceMeta {
    SourceMeta {
        payload_len: plen as u16,
        frame_id: 9 + (i / 7) as u32,
        frag_idx: (i % 7) as u16,
        frag_count: 7,
        timestamp_us: 1000 * i as u32,
        flags: 1,
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let filter = args.next().filter(|s| s != "all");
    let reps = args.next().and_then(|s| s.parse().ok()).unwrap_or(15);
    let b = Bench { filter, reps };
    // Applies `WAVEY_RT_GF256`, which the kernels do not read.
    let _ = FecDecoder::new();

    let mut chunk = vec![0u8; MAX_W * STRIDE];
    let mut x = 0x1234_5678_9abc_def0u64;
    for v in chunk.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *v = x as u8;
    }
    let src = |k: usize, plen: usize| &chunk[k * STRIDE..k * STRIDE + plen];
    let coeff = |seed: u16, k: usize| ((seed as usize * 31 + k * 97) % 254 + 2) as u8;
    let mut dst = vec![0x5Au8; STRIDE];

    // 1. Raw kernels.
    for plen in [188usize, 1316, 1456] {
        b.run(&format!("kernel mul_add      {plen}"), 1, plen, |s| {
            gf256::mul_add(black_box(&mut dst[..plen]), src(0, plen), coeff(s, 0));
        });
        b.run(&format!("kernel mul_copy     {plen}"), 1, plen, |s| {
            gf256::mul_copy(black_box(&mut dst[..plen]), src(0, plen), coeff(s, 0));
        });
        b.run(&format!("kernel mul_add_4    {plen}"), 4, 4 * plen, |s| {
            gf256::mul_add_4(
                black_box(&mut dst[..plen]),
                src(0, plen),
                coeff(s, 0),
                src(1, plen),
                coeff(s, 1),
                src(2, plen),
                coeff(s, 2),
                src(3, plen),
                coeff(s, 3),
            );
        });
        b.run(&format!("kernel mul_copy_4   {plen}"), 4, 4 * plen, |s| {
            gf256::mul_copy_4(
                black_box(&mut dst[..plen]),
                src(0, plen),
                coeff(s, 0),
                src(1, plen),
                coeff(s, 1),
                src(2, plen),
                coeff(s, 2),
                src(3, plen),
                coeff(s, 3),
            );
        });
    }
    {
        let mut acc = [0u8; 16];
        let p: [u8; 16] = chunk[..16].try_into().unwrap();
        b.run("kernel mul_add_16", 1, 0, |s| {
            gf256::mul_add_16(black_box(&mut acc), black_box(&p), coeff(s, 0));
        });
        black_box(acc);
    }

    // 2. encode_repair over uniform windows.
    let mut sym = [0u8; MAX_SYMBOL_LEN + 64];
    for plen in [188usize, 1316, 1456] {
        for w in [1usize, 2, 3, 4, 7, 8, 16, 32, 48, 64] {
            b.run(&format!("encode_repair W={w:<2} {plen}"), w, w * plen, |seed| {
                let n = encode_repair(
                    0,
                    w as u16,
                    seed,
                    |s| {
                        let i = s as usize;
                        (i < w).then(|| (meta(i, plen), src(i, plen)))
                    },
                    black_box(&mut sym[24..]),
                );
                black_box(n);
            });
        }
    }
    // Ragged window: frames of six 1316-byte fragments and one 564-byte tail.
    let rag = |i: usize| if i % 7 == 6 { 564 } else { 1316 };
    for w in [32usize, 48] {
        let bytes: usize = (0..w).map(rag).sum();
        b.run(&format!("encode_repair W={w:<2} ragged7"), w, bytes, |seed| {
            let n = encode_repair(
                0,
                w as u16,
                seed,
                |s| {
                    let i = s as usize;
                    (i < w).then(|| (meta(i, rag(i)), src(i, rag(i))))
                },
                black_box(&mut sym[24..]),
            );
            black_box(n);
        });
    }

    // 3. Decoder.
    for (label, plen_of) in [
        ("1316", &(|_: usize| 1316usize) as &dyn Fn(usize) -> usize),
        ("188", &|_: usize| 188usize),
        ("ragged7", &rag),
    ] {
        for w in [32usize, 48] {
            let get = |s: u32| {
                let i = s as usize;
                (i < w).then(|| (meta(i, plen_of(i)), src(i, plen_of(i))))
            };
            // Pre-encode a pool of repairs so only the decoder is timed.
            let mut pool = vec![[0u8; MAX_SYMBOL_LEN]; 16];
            let mut pool_len = [0usize; 16];
            for (k, p) in pool.iter_mut().enumerate() {
                pool_len[k] = encode_repair(0, w as u16, k as u16 + 1, get, p).unwrap();
            }
            let mut dec = FecDecoder::new();
            dec.warm_up();
            let bytes: usize = (0..w).map(plen_of).sum();

            b.run(&format!("decode redundant W={w} {label}"), w, 0, |it| {
                let k = it as usize % 16;
                let n = dec.on_repair(
                    0,
                    w as u16,
                    k as u16 + 1,
                    black_box(&pool[k][..pool_len[k]]),
                    get,
                    |_| false,
                    |_, _, _| {},
                );
                black_box(n);
            });
            b.run(&format!("decode 1-loss W={w} {label}"), w, bytes, |it| {
                let k = it as usize % 16;
                let lost = (it as u32 * 5) % w as u32;
                let n = dec.on_repair(
                    0,
                    w as u16,
                    k as u16 + 1,
                    black_box(&pool[k][..pool_len[k]]),
                    |s| if s == lost { None } else { get(s) },
                    |_| false,
                    |_, _, p| {
                        black_box(p);
                    },
                );
                assert_eq!(n, 1);
            });
            // Burst: 8 consecutive packets lost, recovered by 8 repairs.
            b.run(&format!("decode burst8 W={w} {label}"), 8 * w, 8 * bytes, |it| {
                let first = 8 + (it as u32 % 8);
                let mut n = 0;
                for k in 0..8usize {
                    n += dec.on_repair(
                        0,
                        w as u16,
                        k as u16 + 1,
                        black_box(&pool[k][..pool_len[k]]),
                        |s| {
                            if (first..first + 8).contains(&s) {
                                None
                            } else {
                                get(s)
                            }
                        },
                        |_| false,
                        |_, _, p| {
                            black_box(p);
                        },
                    );
                }
                assert_eq!(n, 8);
                assert_eq!(dec.active_pivots(), 0);
            });
        }
    }
}
