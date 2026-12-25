//! `tests/residue.rs` for each set of kernels: the same calls as in `lib.rs`, with as
//! much of the stack wiped.

use super::{for_each_backend, ForEach};
use crate::kem::{self, Private, Public};
use crate::simd::Backend;
use crate::STACK;
use secret_bytes::{with_clean_stack, Secret};
use test_support::residue::{assert_none, left_behind};

/// Returns how far down there was something before the stack was wiped.
fn check<S: Copy>(what: &str, secrets: [S; 2], call: impl Fn(&S)) -> usize {
    let left = left_behind(secrets, |secret| {
        with_clean_stack::<STACK, _>(|| call(secret));
    });
    let without = left_behind(secrets, &call);
    let depth = without.iter().map(|l| l.depth).max().unwrap_or(0);
    println!(
        "  {what}: {} words, of {} down to {depth}",
        left.len(),
        without.len()
    );
    if !cfg!(debug_assertions) {
        assert_none(&left);
        // Other compilers and other options need more: with room to spare.
        assert!(depth * 3 / 2 < STACK, "{what}: {depth} bytes of {STACK}");
    }
    depth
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

        let depth = check("generate", [[1; 64], [2; 64]], generate);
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
        check("encapsulate", [[1; 32], [2; 32]], |m| {
            let (c, k, _) = &mut **out.borrow_mut();
            kem::encapsulate(b, &public, m, c, k, &mut room.borrow_mut().1);
        });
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
fn nothing_secret_is_left_on_the_stack() {
    for_each_backend(&Residue);
}
