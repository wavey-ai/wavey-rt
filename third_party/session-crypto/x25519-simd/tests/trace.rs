//! The compiled code takes the same way and the same addresses for every secret, one
//! instruction after the other, as the processor runs it. See `test_support::trace` for
//! what is compared. This is how the IFMA ladder is checked, which valgrind cannot run;
//! the others are looked at both ways.
//!
//! It says something about the build it is in, so it is for release builds, as
//! `tools/check.sh` makes them, with every compiler that is to be used. x86-64 Linux.
//!
//! This has a `main` of its own (`harness = false`): it starts itself again as the
//! program that is traced. Arguments are parts of names, as for other tests.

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
    use std::hint::black_box;
    use std::process::Command;
    use test_support::trace::{between_marks, Trace};
    use test_support::{hex, unhex};
    use x25519_simd::kernel::{self, shared_secret, Kernel};
    use x25519_simd::public_key;

    /// The first argument of the program that is traced.
    const TRACED: &str = "--traced";

    /// A public key, and a point of order 8, which is refused.
    const PEER: &str = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";
    const REFUSED: &str = "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800";

    fn secrets() -> Vec<[u8; 32]> {
        let mut state = 0x5eed_u64;
        let mut random = || -> [u8; 32] {
            core::array::from_fn(|_| {
                state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
                (state >> 56) as u8
            })
        };
        vec![[0; 32], [0xff; 32], random(), random()]
    }

    type Work = Box<dyn Fn(&[u8; 32], &[u8; 32], &mut [u8; 32])>;

    /// What is traced, by name.
    fn work(name: &str) -> Work {
        for kernel in Kernel::available() {
            if name == format!("shared_secret {kernel:?}") || name == format!("refused {kernel:?}")
            {
                return Box::new(move |k, u, out| {
                    let _ = black_box(shared_secret(kernel, k, u, out));
                });
            }
            if name == format!("public_key {kernel:?}") {
                return Box::new(move |k, _, out| kernel::public_key(kernel, k, out));
            }
        }
        match name {
            "public_key" => Box::new(|k, _, out| public_key(k, out)),
            // What has to be found.
            "a branch" => Box::new(|k, _, out| {
                for (k, out) in k.iter().zip(out) {
                    if black_box(*k) & 1 == 1 {
                        *out = black_box(*out).wrapping_mul(3);
                    }
                }
            }),
            // It goes the same way for all the secrets here.
            "a branch that is not taken" => Box::new(|k, _, out| {
                for k in k.as_chunks::<8>().0 {
                    if black_box(u64::from_le_bytes(*k)) == 0x0123_4567_89ab_cdef {
                        out[0] = black_box(1);
                    }
                }
            }),
            "an address" => Box::new(|k, _, out| {
                static TABLE: [u8; 256] = [7; 256];
                for (k, out) in k.iter().zip(out) {
                    *out = black_box(&TABLE)[usize::from(*k)];
                }
            }),
            "a division" => Box::new(|k, _, out| {
                out[0] = (black_box(1u64 << 40) / black_box(u64::from(k[3]) + 1)) as u8;
            }),
            _ => panic!("no such work: {name}"),
        }
    }

    /// The program that is traced.
    fn traced(name: &str, secret: &str, peer: &str) {
        let parse = |digits: &str| <[u8; 32]>::try_from(unhex(digits)).expect("32 bytes");
        let work = work(name);
        let peer = Box::new(parse(peer));
        let (mut key, mut out) = (Box::new([0x11; 32]), Box::new([0; 32]));
        // Once before, so that what is only done once has been done.
        work(&key, &peer, &mut out);
        *key = parse(secret);
        between_marks(|| work(&key, &peer, &mut out));
    }

    /// Where the traces for the secrets differ, and what else there is to say of one.
    fn compare(name: &str, peer: &str) -> (Vec<String>, Trace) {
        let itself = std::env::current_exe().expect("the path of this program");
        let traces: Vec<Trace> = std::thread::scope(|scope| {
            let running: Vec<_> = secrets()
                .into_iter()
                .map(|secret| {
                    let itself = &itself;
                    scope.spawn(move || {
                        let secret = hex(&secret);
                        Trace::of(Command::new(itself).args([TRACED, name, &secret, peer]))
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
        if let [first, name, secret, peer] = &args[..] {
            if first == TRACED {
                return traced(name, secret, peer);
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
        for name in ["a branch", "a branch that is not taken", "an address"] {
            let (found, _) = compare(name, PEER);
            assert!(!found.is_empty(), "{name} on a secret was not found");
        }
        let (_, trace) = compare("a division", PEER);
        assert!(!trace.divisions().is_empty(), "a division was not found");

        let kernels = Kernel::available();
        let mut names = vec![("public_key".to_string(), PEER)];
        for kernel in &kernels {
            names.push((format!("public_key {kernel:?}"), PEER));
            names.push((format!("shared_secret {kernel:?}"), PEER));
        }
        // One is enough: it is the same code until the ladder has ended.
        names.push((format!("refused {:?}", Kernel::best()), REFUSED));
        let mut failed = false;
        for (name, peer) in names.iter().filter(|(name, _)| wanted(name)) {
            let (found, trace) = compare(name, peer);
            println!(
                "trace: {name}: {} instructions, {} conditional jumps, {} divisions, {} secrets: {}",
                trace.steps(),
                trace.conditional_jumps(),
                trace.divisions().len(),
                secrets().len(),
                if found.is_empty() { "no difference" } else { "DIFFERENT" }
            );
            for what in found.iter().chain(&trace.divisions()) {
                println!("    {what}");
                failed = true;
            }
        }
        for missing in [Kernel::Ifma, Kernel::Avx2] {
            if !kernels.contains(&missing) {
                println!("trace: SKIPPED: this processor cannot run the {missing:?} kernel");
            }
        }
        assert!(!failed, "the compiled code depends on the secret");
    }
}
