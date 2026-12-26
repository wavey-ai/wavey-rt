//! The compiled code takes the same way and the same addresses for every key and input, one
//! instruction after the other, as the processor runs it. See `test_support::trace` for what
//! is compared. This is how the kernels for AVX-512 are checked, which valgrind cannot run;
//! the others are looked at both ways.
//!
//! It says something about the build it is in, so it is for release builds, as
//! `tools/check.sh` makes them, with every compiler that is to be used. x86-64 Linux.
//!
//! This has a `main` of its own (`harness = false`): it starts itself again as the program
//! that is traced. Arguments are parts of names, as for other tests.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    linux::main();
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    println!("trace: SKIPPED, this is for x86-64 Linux");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
    use blake3_simd::kernels::{derive_two, keyed_hash, keyed_hash_by, Kernel};
    use blake3_simd::{DeriveKey, Hasher};
    use std::hint::black_box;
    use std::process::Command;
    use test_support::trace::{between_marks, Trace};

    /// The first argument of the program that is traced.
    const TRACED: &str = "--traced";
    const CONTEXT: DeriveKey = DeriveKey::new("blake3-simd 2026-12-25 trace");

    /// Alone, two chunks of which the second is short, the three of a handshake, and as many
    /// as each kernel takes at once, and some more.
    const LENGTHS: [usize; 11] = [0, 47, 59, 64, 512, 1024, 1300, 2336, 4096, 7000, 21_000];
    const LONGEST: usize = 21_000;
    /// For a `Hasher`: whole chunks to be taken side by side, and parts before and after them.
    const PIECE: usize = 6200;

    /// A key, and an input after it.
    fn secret(number: usize) -> Vec<u8> {
        let mut state = 0x5EED_u64 + number as u64;
        let random = |_| {
            state = state
                .wrapping_mul(0x5851_F42D_4C95_7F2D)
                .wrapping_add(0x1405_7B7E_F767_814F);
            (state >> 56) as u8
        };
        match number {
            0 => vec![0; 32 + LONGEST],
            1 => vec![0xFF; 32 + LONGEST],
            _ => (0..32 + LONGEST).map(random).collect(),
        }
    }
    const SECRETS: usize = 4;

    type Work = Box<dyn Fn(&[u8; 32], &[u8], &mut [u8; 100])>;

    /// What is traced, by name.
    fn work(name: &str) -> Work {
        for kernel in Kernel::available() {
            for len in LENGTHS {
                for wanted in [32, 100] {
                    if name == format!("{kernel:?}, {len} bytes, {wanted} of output") {
                        return Box::new(move |key, input, out| {
                            keyed_hash(kernel, key, &input[..len], &mut out[..wanted]);
                        });
                    }
                }
            }
            if name == format!("{kernel:?}, 21000 bytes by {PIECE}") {
                return Box::new(move |key, input, out| {
                    keyed_hash_by(kernel, key, &input[..LONGEST], PIECE, &mut out[..32]);
                });
            }
            if name == format!("{kernel:?}, two keys at once") {
                return Box::new(move |key, input, out| {
                    let ([one, two, ..], _) = input.as_chunks() else {
                        unreachable!("long enough")
                    };
                    let ([a, b, ..], _) = out.as_chunks_mut() else {
                        unreachable!("long enough")
                    };
                    derive_two(kernel, key, [one, two], [a, b]);
                });
            }
        }
        match name {
            "Hasher" => Box::new(|key, input, out| {
                let mut hasher = Hasher::keyed(key);
                for piece in [7, 64, 300, 1024, 9000].iter().scan(0, |at, len| {
                    *at += len;
                    Some(&input[*at - len..*at])
                }) {
                    hasher.update(piece);
                }
                hasher.finalize(out);
            }),
            "derive_parts" => Box::new(|key, input, out| {
                CONTEXT.derive_parts(&[key, &input[..2336]], &mut out[..64]);
            }),
            // What has to be found.
            "a branch" => Box::new(|key, _, out| {
                for (key, out) in key.iter().zip(out) {
                    if black_box(*key) & 1 == 1 {
                        *out = black_box(*out).wrapping_mul(3);
                    }
                }
            }),
            "an address" => Box::new(|key, _, out| {
                static TABLE: [u8; 256] = [7; 256];
                for (key, out) in key.iter().zip(out) {
                    *out = black_box(&TABLE)[usize::from(*key)];
                }
            }),
            "a division" => Box::new(|key, _, out| {
                out[0] = (black_box(1u64 << 40) / black_box(u64::from(key[3]) + 1)) as u8;
            }),
            _ => panic!("no such work: {name}"),
        }
    }

    /// The program that is traced.
    fn traced(name: &str, number: &str) {
        let work = work(name);
        let mut now = secret(0);
        let mut out = Box::new([0; 100]);
        let run = |now: &[u8], out: &mut [u8; 100]| {
            let (key, input) = now.split_first_chunk().expect("long enough");
            work(key, input, out);
        };
        // Once before, so that what is only done once has been done.
        run(&now, &mut out);
        now.copy_from_slice(&secret(number.parse().expect("a number")));
        between_marks(|| run(&now, &mut out));
    }

    /// Where the traces for the secrets differ, and what else there is to say of one.
    fn compare(name: &str) -> (Vec<String>, Trace) {
        let itself = std::env::current_exe().expect("the path of this program");
        let traces: Vec<Trace> = std::thread::scope(|scope| {
            let running: Vec<_> = (0..SECRETS)
                .map(|number| {
                    let itself = &itself;
                    scope.spawn(move || {
                        Trace::of(Command::new(itself).args([TRACED, name, &number.to_string()]))
                    })
                })
                .collect();
            running
                .into_iter()
                .map(|t| t.join().expect("a trace"))
                .collect()
        });
        let mut traces = traces.into_iter();
        let first = traces.next().expect("a secret");
        let mut found = Vec::new();
        for other in traces {
            for d in first.differences(&other) {
                if !found.contains(&d) {
                    found.push(d);
                }
            }
        }
        (found, first)
    }

    pub(crate) fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let [first, name, number] = &args[..] {
            if first == TRACED {
                return traced(name, number);
            }
        }
        if args.iter().any(|a| a == "--list" || a == "--ignored") {
            return;
        }
        if cfg!(debug_assertions) {
            println!("trace: SKIPPED, this is for release builds");
            return;
        }
        let filters: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
        let wanted = |name: &str| filters.is_empty() || filters.iter().any(|f| name.contains(*f));

        // First that it finds what it should.
        for name in ["a branch", "an address"] {
            let (found, _) = compare(name);
            assert!(!found.is_empty(), "{name} on a secret was not found");
        }
        let (_, trace) = compare("a division");
        assert!(!trace.divisions().is_empty(), "a division was not found");

        let kernels = Kernel::available();
        let mut names = ["Hasher", "derive_parts"].map(String::from).to_vec();
        for kernel in &kernels {
            for len in LENGTHS {
                names.push(format!("{kernel:?}, {len} bytes, 32 of output"));
            }
            names.push(format!("{kernel:?}, 2336 bytes, 100 of output"));
            names.push(format!("{kernel:?}, 21000 bytes by {PIECE}"));
            names.push(format!("{kernel:?}, two keys at once"));
        }
        let (mut failed, mut steps) = (false, 0);
        for name in names.iter().filter(|name| wanted(name)) {
            let (found, trace) = compare(name);
            steps += trace.steps();
            for what in found.iter().chain(&trace.divisions()) {
                println!("trace: {name}: {what}");
                failed = true;
            }
        }
        println!(
            "trace: {} operations, {steps} instructions, {SECRETS} secrets, {kernels:?}: {}",
            names.len(),
            if failed { "DIFFERENT" } else { "no difference" }
        );
        if !format!("{kernels:?}").contains("Avx512") {
            println!("trace: SKIPPED: this processor cannot run the kernels for AVX-512");
        }
        assert!(!failed, "the compiled code depends on a secret");
    }
}
