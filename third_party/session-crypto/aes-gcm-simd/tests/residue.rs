//! What the calls leave on the stack: nothing that was made from the key, but
//! for what goes over the network.
//!
//! A key is wiped when it is dropped. What a kernel has put on the stack for
//! want of a register is not a part of it: it would stay there until something
//! else happens to need that memory. This is about the compiled code, so it
//! holds for the compiler, the target and the optimisation level the test is
//! built with (`accel/gcm.rs` says for which it was found to hold).
//!
//! Run it with `cargo test --release -p aes-gcm-simd --test residue`. In a build
//! with debug assertions, as by a plain `cargo test`, it only demands that no
//! round key, power of the hash key, AES state or plaintext is there: such a
//! build keeps flags and addresses that differ from key to key, and after a
//! refused open a word of the comparison of the tags.
//!
//! Every kernel this CPU supports, `portable` included; with
//! `AES_GCM_SIMD_KERNEL=<name>` only that one. `AES_GCM_SIMD_RESIDUE_LONG=1`
//! takes every length to 300.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/reference.rs"]
mod reference;
#[path = "support/scan.rs"]
mod scan;
#[path = "support/stack.rs"]
mod stack;

use aes_gcm_simd::{Aes256Gcm, Kernel};

/// Lengths that take every way to end a message after none, one and several
/// chunks of each size, and the packet sizes; every length to 300 if
/// `AES_GCM_SIMD_RESIDUE_LONG` is set.
fn lens() -> Vec<usize> {
    let more = [512, 560, 561, 700, 1024, 1072, 1073, 1316, 1448, 4096];
    if std::env::var_os("AES_GCM_SIMD_RESIDUE_LONG").is_some() {
        return (0..=300).chain([384]).chain(more).collect();
    }
    (0..=16)
        .chain((17..=290).step_by(9))
        .chain([64, 128, 188, 208, 209, 256])
        .chain(more)
        .collect()
}

#[test]
fn nothing_of_a_key_is_left_on_the_stack() {
    let only = std::env::var("AES_GCM_SIMD_KERNEL").ok();
    if let Some(name) = &only {
        assert!(Kernel::from_name(name).is_some(), "no kernel {name}");
    }
    let (mut looked_at, mut failed) = (Vec::new(), Vec::new());
    for kernel in Kernel::all() {
        if only.as_deref().is_some_and(|name| name != kernel.name()) {
            continue;
        }
        if !kernel.is_supported() {
            println!("{kernel}: not on this CPU");
            continue;
        }
        let (calls, left) = scan::scan(kernel, &lens(), &[24, 0, 150, 700]);
        println!("{kernel}: {calls} calls, left on the stack: {left}");
        let fine = if cfg!(debug_assertions) {
            left.nothing_known()
        } else {
            left.nothing()
        };
        looked_at.push(kernel);
        if !fine {
            failed.push(kernel);
        }
    }
    assert!(failed.is_empty(), "left something on the stack: {failed:?}");
    assert!(
        looked_at.contains(&Kernel::selected()) || only.is_some(),
        "{} was not looked at",
        Kernel::selected()
    );
}

/// How many bytes of the stack the set-up of a key overwrites when it is done:
/// `SETUP_STACK` in `src/soft/mod.rs` for the kernels without AES instructions, and the
/// one in `src/accel/mod.rs` for the others.
#[cfg(target_pointer_width = "64")]
fn wiped_by_setup(kernel: Kernel) -> usize {
    let without_aes = kernel.name() == "portable" || kernel.name().starts_with("bitsliced-");
    if cfg!(debug_assertions) {
        16 * 1024
    } else if without_aes {
        4096
    } else {
        1024
    }
}

/// Setting up a key uses no more of the stack than it overwrites afterwards, whatever is
/// in it. Nothing runs between that and the end of the call, so all of these bytes have to
/// be zeroes: a kernel that overwrites fewer fails here, and so does one that goes deeper.
#[cfg(target_pointer_width = "64")]
#[test]
fn a_key_set_up_goes_no_deeper_than_it_wipes() {
    use std::mem::MaybeUninit;
    use test_support::residue::{deeper_than_wiped, OF_THE_WIPE};
    for kernel in Kernel::all().filter(|k| k.is_supported()) {
        let wiped = wiped_by_setup(kernel);
        let mut slot = MaybeUninit::uninit();
        let deeper = deeper_than_wiped(wiped, || {
            assert!(Aes256Gcm::new_in(&mut slot, kernel, &[0x5A; 32]).is_some());
        });
        println!("{kernel}: {deeper:?} deeper than {wiped}");
        assert!(
            deeper.is_some_and(|n| n <= OF_THE_WIPE),
            "{kernel} goes deeper than the {wiped} bytes it should wipe, or wipes fewer: {deeper:?}"
        );
    }
}
