//! What is left on the stack and in the registers: nothing that was made from a secret.
//! Run it with `--release`. `src/tests/residue.rs` has the same for each set of kernels.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]

use ml_kem_simd::{internal, DecapsulationKey, EncapsulationKey};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use test_support::registers::left_in_registers;
use test_support::residue::{assert_none, left_behind};

/// Gives a key the same place each time, and leaves nothing on the stack: the C library
/// leaves addresses there, which are not the same each time.
struct OnePlace {
    place: UnsafeCell<Place>,
    is_free: AtomicBool,
    /// How often it has been used.
    times: AtomicUsize,
}

/// Room for the 10 kB of a key.
#[repr(align(64))]
#[allow(dead_code)] // by the compiler's account
struct Place([u8; 1 << 14]);

fn is_a_key(layout: Layout) -> bool {
    layout.align() == 64 && (8 << 10..=size_of::<Place>()).contains(&layout.size())
}

// SAFETY: who gets the pointer has set `is_free` to false, and nobody else has it.
unsafe impl Sync for OnePlace {}

// SAFETY: as the system's, but for one allocation at a time that is aligned as the place
// is and fits it.
unsafe impl GlobalAlloc for OnePlace {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if is_a_key(layout) && self.is_free.swap(false, SeqCst) {
            self.times.fetch_add(1, SeqCst);
            self.place.get().cast()
        } else {
            // SAFETY: the caller's.
            unsafe { System.alloc(layout) }
        }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        // Hidden from the compiler: it may take for granted that what comes from an allocator
        // is not a `static`, and then this is never so (Rust 1.92, `opt-level = "s"`).
        if black_box(at) == self.place.get().cast() {
            self.is_free.store(true, SeqCst);
        } else {
            // SAFETY: it is from the system then.
            unsafe { System.dealloc(at, layout) }
        }
    }
}

#[global_allocator]
static ALLOCATOR: OnePlace = OnePlace {
    place: UnsafeCell::new(Place([0; size_of::<Place>()])),
    is_free: AtomicBool::new(false),
    times: AtomicUsize::new(0),
};

/// Nothing at all may differ, not even what is public: every result is written to memory
/// before the wipe, and is not touched after it.
fn check<S: Copy>(what: &str, secrets: [S; 2], mut call: impl FnMut(&S)) {
    let stack = left_behind(secrets, &mut call);
    let registers = left_in_registers(secrets, &mut call);
    println!(
        "{what}: {} words, {} in registers",
        stack.len(),
        registers.len()
    );
    if !cfg!(debug_assertions) {
        assert_none(&stack);
        assert_none(&registers);
    }
}

#[test]
fn nothing_secret_is_left() {
    let keys = [[1; 64], [2; 64]].map(|seed| DecapsulationKey::from_seed(&seed));
    let written = keys.each_ref().map(|key| {
        let mut dk = [0; 2400];
        key.write_bytes(&mut dk);
        dk
    });
    let ek = EncapsulationKey::new(keys[0].encapsulation_key()).unwrap();
    let expanded = ek.expand();
    let (mut c, mut k) = ([0; 1088], [0; 32]);

    ALLOCATOR.is_free.store(true, SeqCst);
    check("from_seed", [[1; 64], [2; 64]], |seed| {
        drop(DecapsulationKey::from_seed(seed));
    });
    check("from_bytes", written, |dk| {
        drop(DecapsulationKey::from_bytes(dk));
    });
    check("encapsulate", [[1; 32], [2; 32]], |m| {
        internal::encapsulate(&ek, m, &mut c, &mut k);
    });
    check("encapsulate, expanded key", [[1; 32], [2; 32]], |m| {
        internal::encapsulate_expanded(&expanded, m, &mut c, &mut k);
    });
    // The second key rejects it.
    let received = c;
    let mut again = [0; 2400];
    check("from_bytes, decapsulate, write_bytes", written, |dk| {
        let key = DecapsulationKey::from_bytes(dk).unwrap();
        key.decapsulate(&received, &mut k);
        key.write_bytes(&mut again);
    });

    // With another secret each time.
    check("encapsulate, random", [(), ()], |()| {
        ek.encapsulate(&mut c, &mut k).unwrap();
    });
    check("generate", [(), ()], |()| {
        drop(DecapsulationKey::generate().unwrap());
    });
    // Keys that are refused, for the hash or for what is hashed.
    for at in [2340, 1200] {
        let damaged = written.map(|mut dk| {
            dk[at] ^= 1;
            dk
        });
        check("from_bytes, refused", damaged, |dk| {
            assert!(DecapsulationKey::from_bytes(dk).is_err());
        });
    }
    // With nothing after the last call, which would write over what that had left. The key
    // stays until the next call, which gives it back first and gets its place.
    let mut kept = Some(DecapsulationKey::from_seed(&[3; 64]));
    check("decapsulate, the key kept", written, |dk| {
        drop(kept.take());
        let key = kept.insert(DecapsulationKey::from_bytes(dk).unwrap());
        key.decapsulate(&received, &mut k);
    });
    check("write_bytes, the key kept", written, |dk| {
        drop(kept.take());
        let key = kept.insert(DecapsulationKey::from_bytes(dk).unwrap());
        key.write_bytes(&mut again);
    });
    check("from_seed, the key kept", [[1; 64], [2; 64]], |seed| {
        drop(kept.take());
        kept = Some(DecapsulationKey::from_seed(seed));
    });
    check("from_bytes, the key kept", written, |dk| {
        drop(kept.take());
        kept = Some(DecapsulationKey::from_bytes(dk).unwrap());
    });
    drop(kept);
    check("from_bytes, the key moved and dropped", written, |dk| {
        let key = black_box(DecapsulationKey::from_bytes(dk).unwrap());
        drop(black_box(key));
    });
    // Two secrets for each, on four places of the stack, for the stack and the registers.
    assert!(ALLOCATOR.times.load(SeqCst) >= 11 * 16);
}
