//! What is left on the stack and in the registers: nothing that was made from the key or
//! from the input. Run it with `--release`, and also without LTO and for size, which gives
//! the functions other frames: `tools/check.sh` does all of it.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]

use blake3_simd::kernels::{self, Kernel};
use blake3_simd::{hash, keyed_hash, DeriveKey, Hasher};
use secret_bytes::wipe_registers;
use std::hint::black_box;
use test_support::registers::left_in_registers;
use test_support::residue::{deeper_than_wiped, left_behind, Left, OF_THE_WIPE};

const CONTEXT: DeriveKey = DeriveKey::new("blake3-simd 2026-12-25 residue");

/// More than 64 chunks, which is where another way begins.
const LONGEST: usize = 67_000;

/// A key, and what is hashed.
#[derive(Clone, Copy)]
#[repr(C)]
struct Secret {
    key: [u8; 32],
    input: [u8; LONGEST],
}

/// Different in every word, or something of two lanes could not be told apart.
fn secrets() -> Box<[Secret; 2]> {
    let mut x = 0x5EED_u64;
    let mut next = || {
        x = x
            .wrapping_mul(0x5851_F42D_4C95_7F2D)
            .wrapping_add(0x1405_7B7E_F767_814F);
        (x >> 56) as u8
    };
    let mut both = Box::new(
        [Secret {
            key: [0; 32],
            input: [0; LONGEST],
        }; 2],
    );
    for secret in both.iter_mut() {
        secret.key.fill_with(&mut next);
        secret.input.fill_with(&mut next);
    }
    both
}

/// Linux writes next to the registers which groups of them are in use (`XSTATE_BV`). When
/// zmm16 to zmm31 are all zero, the processor may say either: on Zen 5 two calls with *the
/// same* secret differ in that in one case of 120, now this way and now the other. What is in
/// the registers is in other words, and is looked at.
fn says_what_is_in_use(word: &Left) -> bool {
    const ZMM16_TO_31: u64 = 1 << 7;
    /// The x87 and SSE registers, which Linux always says are in use.
    const ALWAYS: u64 = 0b11;
    let [a, b] = word.bytes.map(u64::from_le_bytes);
    cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && a ^ b == ZMM16_TO_31
        && a & ALWAYS == ALWAYS
        && (a | b) < 1 << 20
}

/// Everything that was found, so that a failure says all of it.
#[derive(Default)]
struct Report {
    cases: usize,
    found: Vec<String>,
}

impl Report {
    /// After `call` nothing is left of the secrets, also not of what comes out: neither on
    /// the stack nor in a register.
    fn nothing_left(&mut self, what: &str, mut call: impl FnMut(&Secret)) {
        let secrets = secrets();
        // The standard library asks the processor what it can do once in a process, and so does
        // this crate, for which it allocates memory. Both leave something on the stack: a
        // difference between the first call and the second, but not one of the secrets.
        black_box((Kernel::available(), Kernel::detected()));
        // To put a secret where the call finds it leaves the end of it in registers.
        let mut call = |secret: &Secret| {
            wipe_registers();
            call(secret);
        };
        let mut say = |place: &str, left: Vec<Left>| {
            self.cases += 1;
            if let Some(first) = left.first() {
                self.found.push(format!(
                    "{what}, {place}: {} words, first {first:?}",
                    left.len()
                ));
            }
        };
        say("stack", left_behind(*secrets, &mut call));
        let mut registers = left_in_registers(*secrets, &mut call);
        registers.retain(|word| !says_what_is_in_use(word));
        say("registers", registers);
    }

    /// `call`, whose last wipe is of more than `wiped` bytes, needs no more of the stack than
    /// it wipes. This finds a wipe that is too short even when by chance nothing secret is
    /// left.
    fn wiped_all(&mut self, what: &str, wiped: usize, call: impl FnMut()) {
        self.cases += 1;
        match deeper_than_wiped(wiped, call) {
            None => self.found.push(format!("{what}: not wiped, {wiped} bytes")),
            Some(deeper) if deeper > OF_THE_WIPE => self
                .found
                .push(format!("{what}: {deeper} bytes deeper than what is wiped")),
            Some(_) => {}
        }
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        println!("{} cases, {} found", self.cases, self.found.len());
        for found in &self.found {
            println!("  {found}");
        }
        // Without optimisation the arguments are copied about, and it is all left.
        if !cfg!(debug_assertions) && !std::thread::panicking() {
            assert!(self.found.is_empty(), "see above");
        }
    }
}

/// Blocks and parts of blocks, chunks and parts of chunks: every way that an input can go.
const LENGTHS: [usize; 24] = [
    0, 1, 5, 12, 16, 47, 59, 64, 65, 130, 512, 1000, 1024, 1025, 2048, 2336, 3072, 4096, 4097,
    7000, 10_000, 20_000, 65_536, LONGEST,
];

/// A little less than is wiped at the end, by the length of the input: what comes after the
/// wipe writes over the upper end again.
fn wiped(input: usize, output: usize) -> usize {
    match input {
        0..=1024 if output == 32 => 1024 - 128,
        0..=1024 => 2048 - 128,
        1025..=4096 => 5120 - 256,
        4097..=16_384 => 10_240 - 256,
        _ => 18_432 - 256,
    }
}

#[test]
fn every_kernel_and_length() {
    let mut report = Report::default();
    let secret = secrets()[0];
    for kernel in Kernel::available() {
        for len in LENGTHS {
            for wanted in [32, 64, 100] {
                let what = format!("{kernel:?}, {len} bytes, {wanted} of output");
                let mut out = vec![0; wanted];
                if wanted == 32 {
                    report.nothing_left(&what, |s| {
                        kernels::keyed_hash(kernel, &s.key, &s.input[..len], &mut out);
                    });
                }
                report.wiped_all(&what, wiped(len, wanted), || {
                    kernels::keyed_hash(kernel, &secret.key, &secret.input[..len], &mut out);
                });
            }
        }
    }
}

#[test]
fn everything_there_is_to_call() {
    let mut report = Report::default();
    let mut out = [0; 32];
    for len in LENGTHS {
        report.nothing_left(&format!("hash of {len}"), |s| {
            hash(&s.input[..len], &mut out)
        });
        report.nothing_left(&format!("keyed_hash of {len}"), |s| {
            keyed_hash(&s.key, &s.input[..len], &mut out);
        });
        report.nothing_left(&format!("derive from {len}"), |s| {
            CONTEXT.derive(&s.input[..len], &mut out);
        });
        for wanted in [1, 32, 64, 200] {
            let mut keys = vec![0; wanted];
            report.nothing_left(&format!("derive_parts from {len}, {wanted}"), |s| {
                let (a, b) = s.input[..len].split_at(len / 3);
                CONTEXT.derive_parts(&[a, b], &mut keys);
            });
        }
    }
    let mut keys = [[0; 32]; 2];
    let secret = secrets()[0];
    fn first_two(secret: &Secret) -> [&[u8; 64]; 2] {
        let ([one, two, ..], _) = secret.input.as_chunks() else {
            unreachable!("long enough")
        };
        [one, two]
    }
    report.nothing_left("derive_two", |s| {
        CONTEXT.derive_two(first_two(s), keys.each_mut());
    });
    for kernel in Kernel::available() {
        report.nothing_left(&format!("derive_two, {kernel:?}"), |s| {
            kernels::derive_two(kernel, &s.key, first_two(s), keys.each_mut());
        });
        report.wiped_all(&format!("derive_two, {kernel:?}"), 1024 - 128, || {
            kernels::derive_two(kernel, &secret.key, first_two(&secret), keys.each_mut());
        });
    }
}

#[test]
fn hashers() {
    let mut report = Report::default();
    let mut out = [0; 100];
    // On the heap, or it would be found itself.
    let mut hasher = Box::new(Hasher::new());
    for piece in [1, 33, 64, 700, 1024, 2048, 4096, 5000, LONGEST] {
        for len in [40, 64, 1024, 1025, 4096, 9000, LONGEST] {
            let times = len / piece;
            if times > 300 || piece > len {
                continue;
            }
            report.nothing_left(&format!("update with {len} by {piece}"), |s| {
                *hasher = Hasher::new();
                for piece in s.input[..len].chunks(piece) {
                    hasher.update(piece);
                }
            });
            for wanted in [32, 100] {
                let what = format!("finalize after {len} by {piece}, {wanted}");
                report.nothing_left(&what, |s| {
                    *hasher = Hasher::new();
                    for piece in s.input[..len].chunks(piece) {
                        hasher.update(piece);
                    }
                    hasher.finalize(&mut out[..wanted]);
                });
            }
        }
    }
    let secret = secrets()[0];
    // The call before the first one that is looked at has put a chunk into the hasher, but for
    // the 65 bytes, of which all calls together are less than one.
    for (piece, wiped) in [
        (65, 1024 - 128),
        (1024, 2048 - 128),
        (1025, 5120 - 256),
        (4096, 5120 - 256),
        (4097, 10_240 - 256),
        (16_384, 10_240 - 256),
        (16_385, 18_432 - 256),
        (LONGEST, 18_432 - 256),
    ] {
        let mut hasher = Box::new(Hasher::keyed(&secret.key));
        report.wiped_all(&format!("update with {piece}"), wiped, || {
            hasher.update(&secret.input[..piece]);
        });
    }
    for (len, wanted, wiped) in [
        (1024, 32, 1024 - 128),
        (1024, 100, 2048 - 128),
        (2048, 32, 2048 - 128),
        (LONGEST, 32, 2048 - 128),
        (LONGEST, 100, 2048 - 128),
    ] {
        let mut hasher = Box::new(Hasher::keyed(&secret.key));
        hasher.update(&secret.input[..len]);
        report.wiped_all(&format!("finalize after {len}, {wanted}"), wiped, || {
            hasher.finalize(&mut out[..wanted]);
        });
    }
}

/// A hasher in the frame of the caller, with a key that is a secret. It is wiped when it is
/// dropped; and nobody but it has the key, neither when it has been made nor at the end.
#[test]
fn hashers_with_a_key() {
    let mut report = Report::default();
    let mut out = [0; 32];
    report.nothing_left("Hasher::keyed, dropped", |s| {
        black_box(&Hasher::keyed(&s.key));
    });
    for len in [0, 40, 1024, 1025, 2048, 4096, 9000, LONGEST] {
        report.nothing_left(&format!("a keyed hasher for {len}, dropped"), |s| {
            let mut hasher = Hasher::keyed(&s.key);
            hasher.update(&s.input[..len]);
            hasher.finalize(&mut out);
        });
        report.nothing_left(&format!("a hasher for {len}, dropped"), |s| {
            let mut hasher = CONTEXT.hasher();
            hasher.update(&s.input[..len]);
            hasher.finalize(&mut out);
        });
    }
    for kernel in Kernel::available() {
        for len in LENGTHS {
            for piece in [64, 1000, 1024, 3072, 4096, 16_384, LONGEST] {
                if len / piece > 80 || (piece > len && piece != LONGEST) {
                    continue;
                }
                report.nothing_left(&format!("{kernel:?}, {len} by {piece}"), |s| {
                    kernels::keyed_hash_by(kernel, &s.key, &s.input[..len], piece, &mut out);
                });
            }
        }
    }
}

/// The tests find what they should: a copy of the secret in a frame that has returned, one in
/// a register, and a wipe that is not deep enough.
#[test]
fn what_is_left_is_found() {
    #[inline(never)]
    fn leave(secret: &Secret) {
        let mut copy = secret.key;
        black_box(&mut copy);
    }
    let left = left_behind(*secrets(), leave);
    let mut sum = [0; 32];
    let registers = left_in_registers(*secrets(), |secret| {
        for (sum, s) in sum.iter_mut().zip(&secret.key) {
            *sum ^= s;
        }
    });
    #[inline(never)]
    fn deep() {
        black_box(&mut [1u8; 2000]);
    }
    let deeper = deeper_than_wiped(900, || {
        deep();
        secret_bytes::wipe_stack::<1024>();
    });
    println!(
        "{} words, {} in registers, {deeper:?}",
        left.len(),
        registers.len()
    );
    if !cfg!(debug_assertions) {
        assert!(left.iter().any(|l| l.first_is_part_of(&secrets()[0].key)));
        assert!(!registers.is_empty());
        assert!(deeper.is_some_and(|deeper| deeper > 500));
    }
}
