//! `tests/residue.rs` for each set of kernels: the same calls as in `lib.rs`, wiped in the
//! same way.

use super::{for_each_backend, ForEach};
use crate::kem::{self, Private, Public};
use crate::simd::Backend;
use crate::{cleanly, STACK};
use secret_bytes::{with_clean_stack, Secret};
use test_support::registers::left_in_registers;
use test_support::residue::{assert_none, left_behind};

/// Returns how far down the stack there was something before it was wiped, and how many
/// words in the registers.
fn check<S: Copy>(what: &str, secrets: [S; 2], call: impl Fn(&S)) -> (usize, usize) {
    let left = left_behind(secrets, |secret| cleanly(|| call(secret)));
    let without = left_behind(secrets, &call);
    let depth = without.iter().map(|l| l.depth).max().unwrap_or(0);
    let in_registers = left_in_registers(secrets, |secret| cleanly(|| call(secret)));
    // The stack is wiped here, so that what is left is in the registers.
    let not_wiped = left_in_registers(secrets, |secret| {
        with_clean_stack::<STACK, _>(|| call(secret));
    })
    .len();
    println!(
        "  {what}: {} words, of {} down to {depth}; {} in registers, of {not_wiped}",
        left.len(),
        without.len(),
        in_registers.len(),
    );
    if !cfg!(debug_assertions) {
        assert_none(&left);
        assert_none(&in_registers);
        // Other compilers and other options need more: with room to spare.
        assert!(depth * 3 / 2 < STACK, "{what}: {depth} bytes of {STACK}");
    }
    (depth, not_wiped)
}

struct Residue;
impl ForEach for Residue {
    fn run<B: Backend>(&self, _: &str, b: B) {
        use std::cell::RefCell;
        let room = RefCell::new(Box::new((
            Secret::zeroed(),
            Secret::zeroed(),
            Secret::zeroed(),
        )));
        let key = RefCell::new(Box::new((
            [0; 1184],
            Public::ZERO,
            Secret::<Private>::zeroed(),
        )));
        let out = RefCell::new(Box::new(([0; 1088], [0; 32], [0; 2400])));
        let generate = |seed: &[u8; 64]| {
            let (ek, public, private) = &mut **key.borrow_mut();
            let room = &mut room.borrow_mut().0;
            kem::derive(seed, room);
            kem::generate(b, ek, public, private, room);
        };
        let keys = [[1; 64], [2; 64]].map(|seed| {
            generate(&seed);
            let (ek, public, private) = &**key.borrow();
            let mut dk = [0; 2400];
            kem::write(b, ek, public, private, &mut dk);
            (dk, **private)
        });
        let written = keys.map(|(dk, _)| dk);

        let (depth, _) = check("generate", [[1; 64], [2; 64]], generate);
        // Or this has not looked in the right place.
        assert!(depth > 0);
        check("read", written, |dk| {
            let (ek, public, private) = &mut **key.borrow_mut();
            assert!(kem::read(
                b,
                dk,
                ek,
                public,
                private,
                &mut room.borrow_mut().0
            ));
        });
        let public = key.borrow().1.clone();
        let ek = key.borrow().0;
        let (_, words) = check("encapsulate", [[1; 32], [2; 32]], |m| {
            let (c, k, _) = &mut **out.borrow_mut();
            kem::encapsulate(b, &public, m, c, k, &mut room.borrow_mut().1);
        });
        // The same for the registers: the last thing it does is to copy the shared secret.
        assert!(words > 0);
        let c = out.borrow().0;
        let private = keys.map(|(_, private)| private);
        check("decapsulate", private, |private| {
            let (_, k, _) = &mut **out.borrow_mut();
            kem::decapsulate(b, &public, private, &c, k, &mut room.borrow_mut().2);
        });
        check("write", private, |private| {
            kem::write(b, &ek, &public, private, &mut out.borrow_mut().2);
        });
    }
}

#[test]
fn nothing_secret_is_left() {
    for_each_backend(&Residue);
}
