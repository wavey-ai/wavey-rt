//! Every kernel by itself, against [`reference`]; what everybody can call is in `tests/`.

mod reference;

use crate::kernels::{self, Flags, Kernel, Lanes};
use crate::portable::IV_BYTES;
use crate::{one_shot, tree, Cv, DeriveKey, Hasher, Mode};

const MODES: [Mode; 3] = [Mode::HASH, Mode::KEYED_HASH, Mode::DERIVE_KEY_MATERIAL];

/// xorshift64*: the same numbers every time.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 32) as usize % n
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| (self.next() >> 56) as u8).collect()
    }

    fn key(&mut self) -> Cv {
        self.bytes(32).try_into().unwrap()
    }
}

/// Lengths around the ends of blocks, of chunks and of the parts into which the kernels take
/// an input, and in debug builds not many between.
fn lengths() -> Vec<usize> {
    let all = if cfg!(debug_assertions) { 1100 } else { 5300 };
    let mut lengths: Vec<usize> = (0..=all).collect();
    for chunks in (1..=40).chain([48, 63, 64, 65, 66, 80, 96, 127, 128, 129, 130, 192, 193]) {
        for more in [-1, 0, 1, 63, 64, 65, 300, 512] {
            lengths.push((1024 * chunks + more) as usize);
        }
    }
    lengths
}

#[test]
fn every_length_with_every_kernel() {
    let mut random = Random(1);
    let input = random.bytes(200 * 1024);
    let kernels = Kernel::available();
    println!("{kernels:?}");
    for (i, len) in lengths().into_iter().enumerate() {
        let (key, mode) = (random.key(), MODES[i % 3]);
        // Not always from an even address.
        let input = &input[i % 67..][..len];
        let expected = reference::hash(&key, mode.flags, input, 32);
        for &kernel in &kernels {
            let mut out = [0; 32];
            one_shot(kernel, &key, mode, input, &mut out);
            assert_eq!(out[..], expected, "{kernel:?}, {len} bytes");
        }
    }
}

/// The first of the official vectors.
#[test]
fn reference_is_blake3() {
    let empty = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";
    assert_eq!(
        test_support::hex(&reference::hash(&IV_BYTES, 0, &[], 32)),
        empty
    );
}

/// Every number of lanes, with a last one of every length, and counters that go over 2^32
/// between two of them.
#[test]
fn every_number_of_lanes() {
    let mut random = Random(2);
    let input = random.bytes(16 * 1024 + 64);
    let mut done = 0;
    for kernel in Kernel::available() {
        for (steps, counts) in [(16, true), (1, false), (2, true), (8, true)] {
            for lanes in 2..=kernel.takes(16, steps, steps) {
                for last in 1..=64 * steps {
                    if last % 64 > 1 && last % 37 != lanes {
                        continue;
                    }
                    let key = random.key();
                    let input = &input[last % 64..][..(lanes - 1) * 64 * steps + last];
                    let first = [0, (1 << 32) - lanes as u64 / 2, u64::MAX >> 1][last % 3];
                    let mode = MODES[lanes % 3];
                    let flags = tree::chunk_flags(mode, true, true);
                    let mut out = vec![[0; 32]; lanes];
                    let counter = counts.then_some(first);
                    kernel.side_by_side(&Lanes::new(&key, input, steps, counter, flags), &mut out);
                    for (j, (input, out)) in input.chunks(64 * steps).zip(&out).enumerate() {
                        let counter = if counts { first + j as u64 } else { 0 };
                        let words = reference::words(&key);
                        let expected =
                            reference::chunk(words, input, counter, u32::from(mode.flags));
                        assert_eq!(
                            reference::words(out),
                            expected,
                            "{kernel:?}: {steps} blocks, {last} bytes in the last of {lanes}, {j}"
                        );
                    }
                    done += 1;
                }
            }
        }
    }
    println!("{done} times");
}

/// The counter of a block of the output is 64 bits, too.
#[test]
fn outputs_far_behind() {
    let mut random = Random(3);
    for kernel in Kernel::available() {
        for counter in [0, 1, u64::from(u32::MAX), 1 << 32, u64::MAX] {
            for len in 0..=64 {
                let (key, block) = (random.key(), random.bytes(len));
                let mut out = [0; 64];
                kernel.wide(&key, &block, counter, Flags::new(5, 16, 32), &mut out);
                let expected = reference::compress(reference::words(&key), &block, counter, 53);
                assert_eq!(out[..], expected, "{kernel:?} {counter} {len}");
            }
        }
    }
}

#[test]
fn output_of_any_length() {
    let mut random = Random(4);
    let input = random.bytes(9000);
    for kernel in Kernel::available() {
        for len in [0, 1, 64, 65, 128, 1000, 1024, 1025, 2336, 5000, 9000] {
            let key = random.key();
            let expected = reference::hash(&key, Mode::KEYED_HASH.flags, &input[..len], 300);
            for wanted in 0..=300 {
                let mut out = vec![0; wanted];
                one_shot(kernel, &key, Mode::KEYED_HASH, &input[..len], &mut out);
                assert_eq!(
                    out,
                    expected[..wanted],
                    "{kernel:?}: {wanted} of {len} bytes"
                );
            }
        }
    }
}

#[test]
fn input_in_pieces() {
    let mut random = Random(5);
    let input = random.bytes(300 * 1024);
    let rounds = if cfg!(debug_assertions) { 40 } else { 400 };
    for kernel in Kernel::available() {
        for round in 0..rounds {
            let (key, mode) = (random.key(), MODES[round % 3]);
            let len = [1500, 5000, 70_000, 300 * 1024][round % 4];
            let input = &input[..random.below(len + 1)];
            let mut hasher = Hasher::with(&key, mode);
            let mut done = 0;
            while done < input.len() {
                // Pieces of blocks, of chunks, and larger ones; and often as far as the end
                // of one of them.
                let most = [70, 1100, 9000, 150_000][random.below(4)];
                let mut end = done + random.below(most);
                if random.below(3) == 0 {
                    end = end.next_multiple_of([64, 1024, 16 * 1024][random.below(3)]);
                }
                let end = end.min(input.len());
                hasher.update_with(kernel, &input[done..end]);
                done = end;
                if random.below(20) == 0 && done <= 20_000 {
                    // To look at it on the way changes nothing.
                    let mut out = [0; 77];
                    hasher.finalize_with(kernel, &mut out);
                    let expected = reference::hash(&key, mode.flags, &input[..done], 77);
                    assert_eq!(out[..], expected, "{kernel:?} {done}");
                }
            }
            let mut out = [0; 32];
            hasher.finalize_with(kernel, &mut out);
            let mut expected = [0; 32];
            one_shot(kernel, &key, mode, input, &mut expected);
            assert_eq!(out, expected, "{kernel:?} {}", input.len());
        }
    }
}

/// Two pieces that begin and end around the limits of chunks: every place of the tree at which
/// up to 70 chunks can come, and whether the last of them is whole or not. After each of the
/// two the hash is asked for, which must not change what follows.
#[test]
fn chunks_at_every_place() {
    let mut random = Random(7);
    let input = random.bytes(141 * 1024);
    let key = random.key();
    let most = if cfg!(debug_assertions) { 9 } else { 70 };
    let ends: Vec<usize> = (0..=2 * most)
        .flat_map(|chunks| [1024 * chunks, 1024 * chunks + 1, 1024 * chunks + 1000])
        .collect();
    let expected: Vec<Vec<u8>> = ends
        .iter()
        .map(|&end| reference::hash(&key, Mode::KEYED_HASH.flags, &input[..end], 32))
        .collect();
    for kernel in Kernel::available() {
        for (i, &first) in ends.iter().enumerate().take(3 * most) {
            for (j, &second) in ends.iter().enumerate().skip(i) {
                // All of the shorter ones, and some of the others.
                if second - first > 1024 * most || (second > 20_000 && random.below(8) > 0) {
                    continue;
                }
                let mut hasher = Hasher::with(&key, Mode::KEYED_HASH);
                for (from, to, number) in [(0, first, i), (first, second, j)] {
                    hasher.update_with(kernel, &input[from..to]);
                    let mut out = [0; 32];
                    hasher.finalize_with(kernel, &mut out);
                    assert_eq!(out[..], expected[number], "{kernel:?}: {first}, {second}");
                }
            }
        }
    }
}

#[test]
fn two_at_once() {
    const CONTEXT: DeriveKey = DeriveKey::new("blake3-simd 2026-12-25 two at once");
    let mut random = Random(6);
    for _ in 0..50 {
        let input: [[u8; 64]; 2] = [0; 2].map(|_: u8| random.bytes(64).try_into().unwrap());
        let mode = Mode::DERIVE_KEY_MATERIAL;
        let expected = input.map(|input| reference::hash(&CONTEXT.0, mode.flags, &input, 32));
        for kernel in Kernel::available() {
            let (mut a, mut b) = ([0; 32], [0; 32]);
            kernels::derive_two(kernel, &CONTEXT.0, input.each_ref(), [&mut a, &mut b]);
            assert_eq!([a, b].map(|out| out.to_vec()), expected, "{kernel:?}");
        }
        let (mut a, mut b) = ([0; 32], [0; 32]);
        CONTEXT.derive_two([&input[0], &input[1]], [&mut a, &mut b]);
        assert_eq!([a, b].map(|out| out.to_vec()), expected);
    }
}

/// The context is hashed by other code than the rest.
#[test]
fn contexts_of_every_length() {
    let context = "0123456789abcdefghijklmnopqrstuvwxyz".repeat(30);
    for len in 0..=1024 {
        let context = &context[..len];
        let expected = reference::hash(&IV_BYTES, 1 << 5, context.as_bytes(), 32);
        assert_eq!(DeriveKey::new(context).0[..], expected, "{len}");
    }
}

#[test]
#[should_panic(expected = "input.len() <= CHUNK_LEN")]
fn context_that_is_too_long() {
    let _ = DeriveKey::new(&"x".repeat(1025));
}

/// The best kernels that the processor has are the ones that are used.
#[test]
fn best_kernels_are_used() {
    let best = format!("{:?}", Kernel::detected());
    println!("{best} of {:?}", Kernel::available());
    #[cfg(target_arch = "x86_64")]
    let expected = {
        use std::arch::is_x86_feature_detected as has;
        if has!("avx512f") && has!("avx512vl") && has!("avx2") {
            // Which of the two depends on who made it: see `two_cycles_in_vectors`. Here it is
            // what Linux says about the processor.
            let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo") else {
                assert!(["Kernel(Avx512)", "Kernel(Avx512Scalar)"].contains(&&best[..]));
                println!("SKIPPED: which of the two, as there is no /proc/cpuinfo");
                return;
            };
            let says = |name: &str| {
                let mut lines = cpuinfo.lines().filter_map(|line| line.split_once(':'));
                let line = lines.find(|(what, _)| what.trim() == name);
                line.expect("a line for it").1.trim().to_string()
            };
            let (vendor, family) = (says("vendor_id"), says("cpu family"));
            println!("{vendor}, family {family}");
            if vendor == "AuthenticAMD" && family == "26" {
                "Kernel(Avx512Scalar)"
            } else {
                "Kernel(Avx512)"
            }
        } else if has!("avx2") {
            "Kernel(Avx2)"
        } else if has!("sse4.1") {
            "Kernel(Sse41)"
        } else {
            "Kernel(Scalar)"
        }
    };
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    let expected = "Kernel(Neon)";
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )))]
    let expected = "Kernel(Portable)";
    assert_eq!(best, expected);
}

/// valgrind looks at each kernel that it can run: `tools/memcheck.sh blake3-simd`.
#[cfg(secret_bytes_memcheck)]
#[test]
fn memcheck_every_kernel() {
    use secret_bytes::memcheck::{findings, is_secret, mark_secret};
    let kernels = Kernel::available();
    println!("under valgrind: {kernels:?}");
    #[cfg(target_arch = "x86_64")]
    assert!(
        format!("{kernels:?}").contains("Avx2"),
        "it is not looked at"
    );
    let mut input = vec![3; 20_000];
    let mut key = [5; 32];
    mark_secret(&mut input[..]);
    mark_secret(&mut key);
    for kernel in kernels {
        for len in [
            0, 1, 3, 7, 15, 47, 59, 64, 65, 512, 1024, 1025, 2336, 4096, 5000, 20_000,
        ] {
            for wanted in [32, 100] {
                let mut out = vec![0; wanted];
                let found = findings(|| {
                    one_shot(kernel, &key, Mode::KEYED_HASH, &input[..len], &mut out);
                });
                assert_eq!(found, 0, "{kernel:?} {len} {wanted}");
                assert!(is_secret(&out[..32]), "{kernel:?}");
            }
            for piece in [64, 700, 6200] {
                let mut out = [0; 32];
                let found = findings(|| {
                    kernels::keyed_hash_by(kernel, &key, &input[..len], piece, &mut out);
                });
                assert_eq!(found, 0, "in pieces of {piece}, {kernel:?} {len}");
                assert!(len == 0 || is_secret(&out), "{kernel:?}");
            }
        }
        let ([one, two, ..], _) = input.as_chunks() else {
            unreachable!("long enough")
        };
        let mut keys = [[0; 32]; 2];
        let found = findings(|| kernels::derive_two(kernel, &key, [one, two], keys.each_mut()));
        assert_eq!(found, 0, "derive_two, {kernel:?}");
        assert!(is_secret(keys.as_flattened()), "{kernel:?}");
    }
    let mut out = [0; 32];
    crate::keyed_hash(&[1; 32], b"not secret", &mut out);
    assert!(!is_secret(&out));
}
