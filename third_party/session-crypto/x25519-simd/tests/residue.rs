//! What is left on the stack and in the registers: nothing that was made from the secret
//! key, only the public key. Run it with `--release`; in an unoptimised build it is not so.
//! For `SecretKey` see `secret_key.rs`.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]

use std::hint::black_box;
use test_support::registers::left_in_registers;
use test_support::residue::{assert_none, left_behind, Left};
use test_support::unhex;
use x25519_simd::kernel::{self, shared_secret, Kernel};
use x25519_simd::public_key;

/// The first has no two parts alike, so that one can tell where something comes from.
const SECRETS: [[u8; 32]; 2] = [
    [
        0x5b, 0x21, 0x77, 0x92, 0xa1, 0x3c, 0x4d, 0x5e, 0x6f, 0x70, 0x81, 0x93, 0xa3, 0xb4, 0xc5,
        0xd6, 0xe7, 0xf8, 0x09, 0x1a, 0x2b, 0x3d, 0x4e, 0x5f, 0x61, 0x71, 0x82, 0x94, 0xa4, 0xb5,
        0xc6, 0xd7,
    ],
    [0xC3; 32],
];

/// Makes the call for both secrets and looks at the stack, and then once more and at the
/// registers. Nothing may be there but parts of what is in `public`.
fn check(what: &str, public: &[[u8; 32]], mut call: impl FnMut(&[u8; 32])) {
    let stack = left_behind(SECRETS, &mut call);
    let registers = left_in_registers(SECRETS, &mut call);
    for (place, left) in [("stack", stack), ("registers", registers)] {
        let known = |bytes: &[u8; 8]| public.iter().any(|p| p.windows(8).any(|w| w == bytes));
        let secret: Vec<Left> = left
            .iter()
            .filter(|l| !l.bytes.iter().all(known))
            .copied()
            .collect();
        println!(
            "{what}, {place}: {} words, {} of them not public",
            left.len(),
            secret.len()
        );
        if !cfg!(debug_assertions) {
            assert_none(&secret);
        }
    }
}

fn publics() -> [[u8; 32]; 2] {
    SECRETS.map(|s| {
        let mut p = [0; 32];
        public_key(&s, &mut p);
        p
    })
}

/// A public key, and points that are refused: of order 1, 2, 8 and, on the twist, 2.
fn peers() -> Vec<([u8; 32], bool)> {
    let mut one = [0; 32];
    one[0] = 1;
    let mut minus_one = [0xff; 32];
    (minus_one[0], minus_one[31]) = (0xec, 0x7f);
    let of_order_8 = unhex("e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800");
    vec![
        (publics()[0], true),
        ([0; 32], false),
        (one, false),
        (of_order_8.try_into().unwrap(), false),
        (minus_one, false),
    ]
}

#[test]
fn nothing_is_left_of_the_secret() {
    let mut out = [0; 32];
    check("public_key", &publics(), |s| public_key(s, &mut out));
    for kernel in Kernel::available() {
        check(&format!("public_key {kernel:?}"), &publics(), |s| {
            kernel::public_key(kernel, s, &mut out)
        });
    }
    for kernel in Kernel::available() {
        for (peer, good) in peers() {
            let what = format!(
                "shared_secret {kernel:?}, {}",
                ["refused", "good"][good as usize]
            );
            let mut taken = false;
            // The shared secret is a secret too: nothing of it may stay either.
            check(&what, &[], |s| {
                taken = shared_secret(kernel, s, &peer, &mut out).is_ok();
            });
            assert_eq!(taken, good);
        }
    }
}

/// The test finds what it should: a copy of the secret in a frame that has returned.
#[test]
fn a_copy_on_the_stack_is_found() {
    #[inline(never)]
    fn leave(secret: &[u8; 32]) {
        let mut copy = *secret;
        black_box(&mut copy);
    }
    let left = left_behind(SECRETS, leave);
    println!("counter-example: {} words", left.len());
    if !cfg!(debug_assertions) {
        assert!(left.iter().any(|l| l.first_is_part_of(&SECRETS[0])));
    }
}

/// And in a register: the last function that ran has read the secret.
#[test]
fn a_secret_in_a_register_is_found() {
    #[inline(never)]
    fn read(secret: &[u8; 32], sum: &mut [u8; 32]) {
        for (sum, s) in sum.iter_mut().zip(secret) {
            *sum ^= s;
        }
    }
    let mut sum = [0; 32];
    let left = left_in_registers(SECRETS, |s| read(s, &mut sum));
    println!("counter-example: {} words", left.len());
    if !cfg!(debug_assertions) {
        assert!(!left.is_empty());
    }
}
