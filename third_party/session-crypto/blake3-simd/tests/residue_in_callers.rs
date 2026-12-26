//! What is left on the stack when a function that has a large frame ends with one of these
//! calls: see `test_support::residue::after_a_table`.
//!
//! Every function that ends with a wipe is called in one place only, which is why this is not
//! in `residue.rs`: a function with one caller is what the compiler makes a part of that
//! caller. Until 26 December 2026 it did so in some builds, and wiped the wrong part of the
//! stack then.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]

use blake3_simd::kernels::{self, Kernel};
use blake3_simd::{hash, keyed_hash, DeriveKey, Hasher};
use std::hint::black_box;
use test_support::residue::{after_a_table, left_behind};

const CONTEXT: DeriveKey = DeriveKey::new("blake3-simd 2026-12-26 residue in callers");

/// Up to more than 16 chunks: longer input goes over what is left of shorter.
const LENGTHS: [usize; 9] = [1, 47, 64, 130, 1024, 1025, 4096, 10_000, LONGEST];
const LONGEST: usize = 20_000;

#[derive(Clone, Copy)]
#[repr(C)]
struct Secret {
    key: [u8; 32],
    material: [[u8; 64]; 2],
    input: [u8; LONGEST],
}

/// Different in every word.
fn secrets() -> [Secret; 2] {
    let mut x = 0x5EED_u64;
    let mut next = || {
        x = x
            .wrapping_mul(0x5851_F42D_4C95_7F2D)
            .wrapping_add(0x1405_7B7E_F767_814F);
        (x >> 56) as u8
    };
    let mut both = [Secret {
        key: [0; 32],
        material: [[0; 64]; 2],
        input: [0; LONGEST],
    }; 2];
    for secret in &mut both {
        secret.key.fill_with(&mut next);
        secret.material.as_flattened_mut().fill_with(&mut next);
        secret.input.fill_with(&mut next);
    }
    both
}

/// Nothing is left that depends on the secret.
#[track_caller]
fn nothing_left(what: &str, call: impl FnMut(&Secret)) {
    // The first use finds out what the processor can do, and leaves something on the stack.
    black_box((Kernel::available(), Kernel::detected()));
    let left = left_behind(secrets(), call);
    // Without optimisation the arguments are copied about, and it is all left.
    if !cfg!(debug_assertions) {
        assert!(
            left.is_empty(),
            "{what}: {} words, first {:?}",
            left.len(),
            left[0]
        );
    }
}

#[test]
fn hash_in_a_caller() {
    let mut out = [0; 32];
    for len in LENGTHS {
        nothing_left(&format!("hash of {len}"), |s| {
            after_a_table(|| hash(&s.input[..len], &mut out));
        });
    }
}

#[test]
fn keyed_hash_in_a_caller() {
    let mut out = [0; 32];
    for len in LENGTHS {
        nothing_left(&format!("keyed_hash of {len}"), |s| {
            after_a_table(|| keyed_hash(&s.key, &s.input[..len], &mut out));
        });
    }
}

#[test]
fn derive_in_a_caller() {
    let mut out = [0; 32];
    for len in LENGTHS {
        nothing_left(&format!("derive from {len}"), |s| {
            after_a_table(|| CONTEXT.derive(&s.input[..len], &mut out));
        });
    }
}

#[test]
fn derive_parts_in_a_caller() {
    let mut keys = [0; 64];
    for len in LENGTHS {
        nothing_left(&format!("derive_parts from {len}"), |s| {
            let (a, b) = s.input[..len].split_at(len / 3);
            after_a_table(|| CONTEXT.derive_parts(&[a, b], &mut keys));
        });
    }
}

#[test]
fn derive_two_in_a_caller() {
    let mut keys = [[0; 32]; 2];
    nothing_left("derive_two", |s| {
        after_a_table(|| CONTEXT.derive_two(s.material.each_ref(), keys.each_mut()));
    });
}

#[test]
fn update_in_a_caller() {
    // On the heap, or it would be found itself.
    let mut hasher = Box::new(Hasher::new());
    for len in LENGTHS {
        nothing_left(&format!("update with {len}"), |s| {
            *hasher = Hasher::new();
            after_a_table(|| {
                hasher.update(&s.input[..len]);
            });
        });
    }
}

#[test]
fn finalize_in_a_caller() {
    let mut out = [0; 32];
    let mut hasher = Box::new(Hasher::new());
    for len in LENGTHS {
        nothing_left(&format!("finalize after {len}"), |s| {
            *hasher = Hasher::new();
            hasher.update(&s.input[..len]);
            after_a_table(|| hasher.finalize(&mut out));
        });
    }
}

#[test]
fn every_kernel_in_a_caller() {
    let (mut out, mut keys) = ([0; 32], [[0; 32]; 2]);
    for kernel in Kernel::available() {
        for len in LENGTHS {
            nothing_left(&format!("{kernel:?}, {len}"), |s| {
                after_a_table(|| kernels::keyed_hash(kernel, &s.key, &s.input[..len], &mut out));
            });
        }
        nothing_left(&format!("{kernel:?}, derive_two"), |s| {
            after_a_table(|| {
                kernels::derive_two(kernel, &s.key, s.material.each_ref(), keys.each_mut());
            });
        });
    }
}
