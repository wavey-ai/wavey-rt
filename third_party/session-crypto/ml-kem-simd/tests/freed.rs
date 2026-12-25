//! What is in the memory that is given back: nothing that was made from a secret, also if
//! the key was moved before, or refused. Release and debug builds, but not Miri, which has
//! an opinion on reading what has been freed.
#![cfg(not(miri))]

use ml_kem_simd::{internal, DecapsulationKey, EncapsulationKey};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, UnsafeCell};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

/// Keeps a copy of all that a thread frees while it is `WATCHED`.
struct Keep {
    freed: UnsafeCell<[u8; Keep::ROOM]>,
    len: AtomicUsize,
}

impl Keep {
    const ROOM: usize = 1 << 20;
}

thread_local!(static WATCHED: Cell<bool> = const { Cell::new(false) });

// SAFETY: `freed` is only written by the one test here, on its own thread, and only read by
// it.
unsafe impl Sync for Keep {}

// SAFETY: it is the system's; memory is only read before it is given back.
unsafe impl GlobalAlloc for Keep {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        if WATCHED.get() {
            let from = self.len.fetch_add(layout.size(), SeqCst);
            if from + layout.size() <= Self::ROOM {
                let to = self.freed.get().cast::<u8>();
                for i in 0..layout.size() {
                    // SAFETY: the one block is as long as that and not freed yet, and the
                    // other has the room. Volatile, since nobody may have written there.
                    unsafe { to.add(from + i).write(at.add(i).read_volatile()) };
                }
            }
        }
        // SAFETY: the caller's.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static KEEP: Keep = Keep {
    freed: UnsafeCell::new([0; Keep::ROOM]),
    len: AtomicUsize::new(0),
};

/// All that `f` frees, one block after the other.
fn freed(f: impl FnOnce()) -> Vec<u8> {
    KEEP.len.store(0, SeqCst);
    WATCHED.set(true);
    f();
    WATCHED.set(false);
    let len = KEEP.len.load(SeqCst);
    assert!(len <= Keep::ROOM);
    // SAFETY: all of it has been written at some time, and nobody writes to it now.
    let all = unsafe { &*KEEP.freed.get() };
    all[..len].to_vec()
}

/// How many bytes are not the same if only the secret is not.
fn different(secrets: &[[u8; 2400]; 2], f: impl Fn(&[u8; 2400])) -> usize {
    let [a, b] = secrets.each_ref().map(|dk| freed(|| f(dk)));
    assert!(a.len() == b.len() && a.len() > 10_000, "no key was freed");
    a.iter().zip(&b).filter(|(a, b)| a != b).count()
}

#[test]
fn nothing_secret_is_in_memory_that_was_freed() {
    // The same public part, and other secrets.
    let mut dk = [0; 2400];
    DecapsulationKey::from_seed(&[1; 64]).write_bytes(&mut dk);
    let mut other = dk;
    for (i, b) in other[..1152].iter_mut().enumerate() {
        *b = (7 * i + 3) as u8;
    }
    other[2368..].fill(0x5A);
    let secrets = [dk, other];

    let ek = EncapsulationKey::new(dk[1152..2336].try_into().unwrap()).unwrap();
    let (mut c, mut k) = ([0; 1088], [0; 32]);
    internal::encapsulate(&ek, &[5; 32], &mut c, &mut k);

    let read = |dk: &[u8; 2400]| DecapsulationKey::from_bytes(dk).unwrap();
    let n = different(&secrets, |dk| drop(read(dk)));
    assert_eq!(n, 0, "read");
    // With a new address each time, for which it must be a pointer that is moved.
    let n = different(&secrets, |dk| {
        let key = black_box([Some(read(dk)), None]);
        let [Some(key), None] = key else { panic!() };
        drop(black_box(key));
    });
    assert_eq!(n, 0, "moved");
    // Accepted for the first and rejected for the second.
    let n = different(&secrets, |dk| {
        let (key, mut k, mut dk) = (read(dk), [0; 32], [0; 2400]);
        key.decapsulate(&c, &mut k);
        key.write_bytes(&mut dk);
    });
    assert_eq!(n, 0, "used");
    // The hash, and what is hashed.
    for at in [2340, 1200] {
        let damaged = secrets.map(|mut dk| {
            dk[at] ^= 1;
            dk
        });
        let n = different(&damaged, |dk| {
            assert!(DecapsulationKey::from_bytes(dk).is_err());
        });
        assert_eq!(n, 0, "refused");
    }
    // A key that was made leaves what one with the same public part leaves that was read:
    // the public part.
    let derived = std::array::from_fn(|i| i as u8);
    let mut dk = [0; 2400];
    let made = freed(|| {
        internal::key_from_derived(&derived, &[0xA7; 32]).write_bytes(&mut dk);
    });
    assert!(made.windows(1184).any(|w| *w == dk[1152..2336]));
    assert!(made == freed(|| drop(read(&dk))), "made");

    // And that all this looks in the right place.
    let n = different(&secrets, |dk| drop(black_box(Box::new([*dk; 5]))));
    assert!(n > 1000);
}
