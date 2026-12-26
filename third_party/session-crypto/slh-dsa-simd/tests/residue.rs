//! What is left on the stack and in the registers: nothing that depends on the secret
//! key. Run it with `--release`.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]

use slh_dsa_simd::internal::{self, Kernel};
use slh_dsa_simd::{SigningKey, SECRET_KEY_LEN, SIGNATURE_LEN};
use std::sync::{Mutex, MutexGuard, PoisonError};
use test_support::registers::left_in_registers;
use test_support::residue::{assert_none, left_behind, Left};

/// One test at a time. A key is on the heap, its address on the stack, and the C
/// library has several heaps, one of which it gives to each new thread: with others
/// about, not always the same to the two calls that are compared.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

const SEEDS: [[u8; 32]; 2] = [[0x5A; 32], [0xC3; 32]];

/// Two whole keys that differ in what is secret. Their roots differ too.
fn keys() -> [[u8; SECRET_KEY_LEN]; 2] {
    SEEDS.map(|s| {
        let (sk_seed, sk_prf) = (s.first_chunk().unwrap(), s.last_chunk().unwrap());
        let mut key = [0; SECRET_KEY_LEN];
        SigningKey::from_seeds(sk_seed, sk_prf, &[7; 16]).write_to(&mut key);
        key
    })
}

/// As the documentation says: 64 kB are enough. A thread that needs more is killed,
/// and this program with it, as it is without optimisation.
#[test]
fn a_small_stack() {
    let _alone = alone();
    let [mut key, _] = keys();
    for kernel in Kernel::all() {
        let small = std::thread::Builder::new().stack_size(64 * 1024);
        let thread = small.spawn(move || {
            let mut signature = Box::new([0; SIGNATURE_LEN]);
            let (seeds, root) = key.split_first_chunk_mut().unwrap();
            internal::public_root(kernel, seeds, root.try_into().unwrap());
            internal::sign(kernel, &key, &[b"message"], &[1; 16], &mut signature);
            internal::verify(kernel, key.last_chunk().unwrap(), &[b"message"], &signature)
        });
        assert!(thread.unwrap().join().unwrap(), "{kernel:?}");
    }
    let small = std::thread::Builder::new().stack_size(64 * 1024);
    let thread = small.spawn(|| {
        let mut signature = Box::new([0; SIGNATURE_LEN]);
        let key = SigningKey::generate().unwrap();
        key.sign(b"message", b"context", &mut signature).unwrap();
        key.public_key().verify(b"message", b"context", &*signature)
    });
    assert!(thread.unwrap().join().unwrap());
}

fn check<S: Copy>(what: &str, secrets: [S; 2], call: impl FnMut(&S)) {
    check_but_for(what, secrets, |_| false, call);
}

/// `fine` says which words may be left.
fn check_but_for<S: Copy>(
    what: &str,
    secrets: [S; 2],
    fine: impl Fn(&Left) -> bool,
    mut call: impl FnMut(&S),
) {
    // The first call finds out what the processor has, and that leaves other addresses on
    // the stack than later calls: two words, in a build for x86-64-v3 without LTO.
    call(&secrets[0]);
    let stack = left_behind(secrets, &mut call);
    let registers = left_in_registers(secrets, &mut call);
    for (place, mut left) in [("stack", stack), ("registers", registers)] {
        left.retain(|l| !fine(l));
        println!("{what}, {place}: {} words", left.len());
        if !cfg!(debug_assertions) {
            assert_none(&left);
        }
    }
}

#[test]
fn every_engine() {
    let _alone = alone();
    let keys = keys();
    let mut signature = Box::new([0; SIGNATURE_LEN]);
    let mut root = [0; 16];
    for kernel in Kernel::all() {
        check(&format!("{kernel:?}, key"), keys, |key| {
            internal::public_root(kernel, key.first_chunk().unwrap(), &mut root);
        });
        // Not the portable one, which would take ten times as long.
        if !matches!(kernel, Kernel::Portable(_)) {
            check(&format!("{kernel:?}, signature"), keys, |key| {
                internal::sign(kernel, key, &[b"message"], &[1; 16], &mut signature);
            });
        }
    }
}

#[test]
fn for_everybody() {
    let _alone = alone();
    let mut signature = Box::new([0; SIGNATURE_LEN]);
    let mut stored = [0; SECRET_KEY_LEN];
    check("from_seeds and write_to", SEEDS, |s| {
        let (sk_seed, sk_prf) = (s.first_chunk().unwrap(), s.last_chunk().unwrap());
        SigningKey::from_seeds(sk_seed, sk_prf, &[7; 16]).write_to(&mut stored);
    });
    let keys = keys();
    // The public key is compared where nothing is wiped.
    let public = |left: &Left| left.is_part_of([&keys[0][32..], &keys[1][32..]]);
    check_but_for("from_bytes and sign_deterministic", keys, public, |key| {
        SigningKey::from_bytes(key)
            .unwrap()
            .sign_deterministic(b"message", b"context", &mut signature)
            .unwrap();
    });
}
