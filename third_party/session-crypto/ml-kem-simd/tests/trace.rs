//! The compiled code takes the same way and the same addresses for every secret, one
//! instruction after the other, as the processor runs it. See `test_support::trace` for
//! what is compared. This is how the kernels for AVX-512 are checked, which valgrind
//! cannot run; on a processor without them it is those for AVX2.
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
    use keccak_simd::shake256;
    use ml_kem_simd::{internal, DecapsulationKey, EncapsulationKey, ExpandedEncapsulationKey};
    use std::hint::black_box;
    use std::process::Command;
    use test_support::trace::{between_marks, Trace};
    use test_support::{hex, unhex};

    /// The first argument of the program that is traced.
    const TRACED: &str = "--traced";

    /// What the secrets of a run are made from. The first two are special: see `Inputs`.
    fn secrets() -> Vec<[u8; 32]> {
        (0..4).map(|i| [i; 32]).collect()
    }

    /// Everything that is public is the same in all runs, but for ciphertexts: whether one
    /// is accepted is a secret.
    struct Inputs {
        ek: EncapsulationKey,
        expanded: Box<ExpandedEncapsulationKey>,
        ciphertext: [u8; 1088],
        /// Secret.
        m: [u8; 32],
        /// The parts `s` and `z` are secret.
        dk: [u8; 2400],
        /// That, read.
        key: DecapsulationKey,
        /// Always the same `ρ`, and `σ`, which is secret.
        derived: [u8; 64],
        z: [u8; 32],
        /// What the functions write.
        out: ([u8; 1088], [u8; 32], [u8; 2400]),
    }

    impl Inputs {
        /// Number 0 has the key that the ciphertext is for, and the ciphertext that was made
        /// for the key. Number 1 has another key, and the ciphertext with one wrong bit. The
        /// others have both at random.
        fn new(from: [u8; 32], other_keys: bool) -> Self {
            let made = DecapsulationKey::from_seed(&[7; 64]);
            let ek = EncapsulationKey::new(made.encapsulation_key()).expect("valid");
            let mut random = [0; 32 + 32 + 32 + 1152 + 1088];
            shake256(&[&from], &mut random);
            let (m, rest) = random.split_at(32);
            let (sigma, rest) = rest.split_at(32);
            let (z, rest) = rest.split_at(32);
            let (s, c) = rest.split_at(1152);
            let mut dk = [0; 2400];
            made.write_bytes(&mut dk);
            if other_keys && from[0] != 0 {
                dk[..1152].copy_from_slice(s);
                dk[2368..].copy_from_slice(z);
            }
            let (mut ciphertext, mut k) = ([0; 1088], [0; 32]);
            internal::encapsulate(&ek, &[9; 32], &mut ciphertext, &mut k);
            match from[0] {
                0 => {}
                _ if other_keys => {}
                1 => ciphertext[500] ^= 8,
                _ => ciphertext.copy_from_slice(c),
            }
            let mut derived = [0x21; 64];
            derived[32..].copy_from_slice(sigma);
            Self {
                expanded: ek.expand(),
                ek,
                ciphertext,
                m: m.try_into().expect("32 bytes"),
                key: DecapsulationKey::from_bytes(&dk).expect("the hash is right"),
                dk,
                derived,
                z: z.try_into().expect("32 bytes"),
                out: ([0; 1088], [0; 32], [0; 2400]),
            }
        }
    }

    /// What is traced: a name, whether the secrets are keys, and the work.
    type Work = (&'static str, bool, fn(&mut Inputs));
    const WORK: [Work; 7] = [
        ("make a key", true, |i| {
            black_box(internal::key_from_derived(&i.derived, &i.z));
        }),
        ("encapsulate", true, |i| {
            internal::encapsulate(&i.ek, &i.m, &mut i.out.0, &mut i.out.1);
        }),
        ("encapsulate, expanded key", true, |i| {
            internal::encapsulate_expanded(&i.expanded, &i.m, &mut i.out.0, &mut i.out.1);
        }),
        ("decapsulate, other keys", true, |i| {
            i.key.decapsulate(&i.ciphertext, &mut i.out.1);
        }),
        ("decapsulate, other ciphertexts", false, |i| {
            i.key.decapsulate(&i.ciphertext, &mut i.out.1);
        }),
        ("from_bytes", true, |i| {
            let _ = black_box(DecapsulationKey::from_bytes(&i.dk));
        }),
        ("write_bytes", true, |i| i.key.write_bytes(&mut i.out.2)),
    ];
    /// What has to be found.
    const WRONG: [Work; 3] = [
        ("a branch", true, |i| {
            for (k, out) in i.m.iter().zip(&mut i.out.1) {
                if black_box(*k) & 1 == 1 {
                    *out = black_box(*out).wrapping_mul(3);
                }
            }
        }),
        ("a branch that is not taken", true, |i| {
            for k in i.m.as_chunks::<8>().0 {
                if black_box(u64::from_le_bytes(*k)) == 0x0123_4567_89ab_cdef {
                    i.out.1[0] = black_box(1);
                }
            }
        }),
        ("an address", true, |i| {
            for k in i.m {
                i.out.1[0] ^= black_box(&i.out.2)[usize::from(k)];
            }
        }),
    ];

    /// The program that is traced.
    fn traced(name: &str, secret: &str) {
        let (_, other_keys, work) = WORK
            .iter()
            .chain(&WRONG)
            .find(|(n, ..)| *n == name)
            .expect("the name of some work");
        let secret = unhex(secret).try_into().expect("32 bytes");
        let mut inputs = Box::new(Inputs::new([0x55; 32], *other_keys));
        // Once before, so that what is only done once has been done.
        work(&mut inputs);
        *inputs = Inputs::new(secret, *other_keys);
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
        for (name, ..) in WRONG {
            let (found, _) = compare(name);
            assert!(!found.is_empty(), "{name} on a secret was not found");
        }

        let kernels = internal::kernels();
        let mut failed = false;
        for (name, ..) in WORK.iter().filter(|(name, ..)| wanted(name)) {
            let (found, trace) = compare(name);
            println!(
                "trace: {kernels}: {name}: {} instructions, {} conditional jumps, {} divisions, {} secrets: {}",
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
        if kernels != "AVX-512" {
            println!("trace: SKIPPED: this processor cannot run the kernels for AVX-512");
        }
        assert!(!failed, "the compiled code depends on the secret");
    }
}
