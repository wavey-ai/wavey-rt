//! The compiled code takes the same way and the same addresses for every secret, one
//! instruction after the other, as the processor runs it. See `test_support::trace` for
//! what is compared. This is how the kernels for AVX-512 are checked, which valgrind
//! cannot run, each of them: for a state by itself, for as many as it is wide, and for
//! others. On a processor without AVX-512 it is the kernels for AVX2, and scalar ones.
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
    use keccak_simd::{sha3_256, sha3_512_batch, shake256, Shake128Batch, State};
    use std::hint::black_box;
    use std::process::Command;
    use test_support::trace::{between_marks, Trace};
    use test_support::{hex, unhex};

    /// The first argument of the program that is traced.
    const TRACED: &str = "--traced";

    /// What the secrets of a run are made from.
    fn secrets() -> Vec<[u8; 32]> {
        (0..6).map(|i| [i; 32]).collect()
    }

    struct Inputs {
        /// Secret: enough for nine states.
        secret: [u8; 9 * 200],
        /// What the functions write.
        out: [[u8; 504]; 9],
    }

    impl Inputs {
        fn new(from: &[u8; 32]) -> Self {
            let mut secret = [0; 9 * 200];
            shake256(&[from], &mut secret);
            Self {
                secret,
                out: [[0; 504]; 9],
            }
        }
    }

    /// Permutes `N` states that are secret, twice.
    fn permute<const N: usize>(i: &mut Inputs) {
        let mut state = State::<N>::new();
        let words = state.words_mut().as_flattened_mut();
        for (word, bytes) in words.iter_mut().zip(i.secret.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*bytes);
        }
        state.permute();
        state.permute();
        black_box(&state);
    }

    /// `N` streams of a secret seed: whole blocks, and `M` bytes at a time.
    fn squeeze<const N: usize, const M: usize>(i: &mut Inputs) {
        let seed: &[u8; 32] = i.secret.first_chunk().expect("32 bytes");
        let last: [[u8; 2]; N] = core::array::from_fn(|j| [j as u8, 1]);
        let out: &mut [_; N] = i.out.first_chunk_mut().expect("N outputs");
        let mut streams = Shake128Batch::<N>::new();
        streams.start_seeded(seed, &last);
        streams.squeeze(out.each_mut());
        for _ in 0..3 {
            let parts = out
                .each_mut()
                .map(|o| o.first_chunk_mut::<M>().expect("M bytes"));
            streams.squeeze(parts);
        }
    }

    /// What is traced: a name, and the work.
    type Work = (&'static str, fn(&mut Inputs));
    const WORK: [Work; 19] = [
        ("permute 1", permute::<1>),
        ("permute 2", permute::<2>),
        ("permute 3", permute::<3>),
        ("permute 4", permute::<4>),
        ("permute 5", permute::<5>),
        ("permute 6", permute::<6>),
        ("permute 7", permute::<7>),
        ("permute 8", permute::<8>),
        ("permute 9", permute::<9>),
        ("SHAKE128 1, by 32", squeeze::<1, 32>),
        ("SHAKE128 2, by 128", squeeze::<2, 128>),
        ("SHAKE128 4, by 32", squeeze::<4, 32>),
        ("SHAKE128 4, by 128", squeeze::<4, 128>),
        ("SHAKE128 4, by 13", squeeze::<4, 13>),
        ("SHAKE128 8, by 64", squeeze::<8, 64>),
        ("SHAKE128 8, by 128", squeeze::<8, 128>),
        ("SHAKE128 9, by 128", squeeze::<9, 128>),
        ("SHA3-256", |i| {
            let out = i.out[0].first_chunk_mut().expect("32 bytes");
            sha3_256(&[&i.secret[..33], &i.secret[33..400]], out);
        }),
        ("SHA3-512 of 4", |i| {
            let input: &[u8; 33] = i.secret.first_chunk().expect("33 bytes");
            let out: &mut [_; 4] = i.out.first_chunk_mut().expect("4 outputs");
            let out = out
                .each_mut()
                .map(|o| o.first_chunk_mut().expect("64 bytes"));
            sha3_512_batch([input; 4], out);
        }),
    ];
    /// What has to be found.
    const WRONG: [Work; 3] = [
        ("a branch", |i| {
            let mut state = State::<4>::new();
            state.xor(0, 0, &i.secret[..32]);
            state.permute();
            if state.words()[3][0] & 1 == 1 {
                black_box(0u8);
            }
        }),
        ("a branch that is not taken", |i| {
            for k in i.secret.as_chunks::<8>().0 {
                if black_box(u64::from_le_bytes(*k)) == 0x0123_4567_89ab_cdef {
                    i.out[0][0] = black_box(1);
                }
            }
        }),
        ("an address", |i| {
            for k in &i.secret[..32] {
                i.out[0][0] ^= black_box(&i.out[1])[usize::from(*k)];
            }
        }),
    ];

    /// The program that is traced.
    fn traced(name: &str, secret: &str) {
        let (_, work) = WORK
            .iter()
            .chain(&WRONG)
            .find(|(n, _)| *n == name)
            .expect("the name of some work");
        let secret = unhex(secret).try_into().expect("32 bytes");
        let mut inputs = Box::new(Inputs::new(&[0x55; 32]));
        // Once before, so that what is only done once has been done.
        work(&mut inputs);
        *inputs = Inputs::new(&secret);
        between_marks(|| work(&mut inputs));
    }

    /// Where the traces for the secrets differ, and one of them.
    fn compare(name: &str) -> (Vec<String>, Trace) {
        let itself = std::env::current_exe().expect("the path of this program");
        let trace =
            |secret: &[u8; 32]| Trace::of(Command::new(&itself).args([TRACED, name, &hex(secret)]));
        let secrets = secrets();
        let first = trace(&secrets[0]);
        let mut found: Vec<String> = std::thread::scope(|scope| {
            let running: Vec<_> = secrets[1..]
                .iter()
                .map(|secret| scope.spawn(|| first.differences(&trace(secret))))
                .collect();
            let found = running.into_iter().map(|t| t.join().expect("a trace"));
            found.flatten().collect()
        });
        found.sort();
        found.dedup();
        (found, first)
    }

    pub(crate) fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let [first, name, secret] = &args[..] {
            if first == TRACED {
                return traced(name, secret);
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
        for (name, _) in WRONG {
            let (found, _) = compare(name);
            assert!(!found.is_empty(), "{name} on a secret was not found");
        }

        let avx512 = is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512vl");
        let mut failed = false;
        for (name, _) in WORK.iter().filter(|(name, _)| wanted(name)) {
            let (found, trace) = compare(name);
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
        if !avx512 {
            println!("trace: SKIPPED: this processor cannot run the kernels for AVX-512");
        }
        assert!(!failed, "the compiled code depends on the secret");
    }
}
