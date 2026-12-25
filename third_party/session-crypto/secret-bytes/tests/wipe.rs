//! That what is wiped is gone, also when nobody reads it any more: the memory is
//! read after its owner has let go of it.

use secret_bytes::{wipe, wipe_slice, Plain, Secret, Wiping};
use std::mem::MaybeUninit;

#[test]
fn exactly_the_slice() {
    for start in 0..17 {
        for len in 0..80 {
            let mut buf = [0xEEu8; 112];
            wipe_slice(&mut buf[start..start + len]);
            for (i, b) in buf.iter().enumerate() {
                let inside = (start..start + len).contains(&i);
                assert_eq!(*b, if inside { 0 } else { 0xEE }, "{start}+{len} at {i}");
            }
        }
    }
}

#[derive(Clone, Copy)]
#[repr(C, align(16))]
struct Padded {
    byte: u8,
    word: u32,
}
// SAFETY: numbers only.
unsafe impl Plain for Padded {}

/// The bytes of a place that something was in, which has been filled with 0xEE
/// before: `run` puts it there and drops it.
fn after<T>(run: impl FnOnce(&mut MaybeUninit<T>)) -> Vec<u8> {
    let mut place = Box::new(MaybeUninit::<T>::uninit());
    let at = place.as_mut_ptr().cast::<u8>();
    // SAFETY: all of the place is written to, and then read, as bytes; `run`
    // leaves nothing in it that would need to be dropped.
    unsafe {
        at.write_bytes(0xEE, size_of::<T>());
        run(&mut place);
        std::slice::from_raw_parts(at, size_of::<T>()).to_vec()
    }
}

#[test]
fn padding_too() {
    let left = after::<Padded>(|place| {
        // SAFETY: every bit pattern is a `Padded`.
        let value = unsafe { place.assume_init_mut() };
        assert_eq!((value.byte, value.word), (0xEE, 0xEEEE_EEEE));
        wipe(value);
    });
    assert_eq!(left, [0; 16]);
}

#[test]
fn a_secret_is_wiped_when_dropped() {
    let left = after::<Secret<[u8; 100]>>(|place| {
        let secret = place.write(Secret::zeroed());
        assert_eq!(**secret, [0; 100]);
        secret.fill(0xAB);
        assert_eq!(secret[99], 0xAB);
        // SAFETY: it has just been written, and is not used again.
        unsafe { place.assume_init_drop() }
    });
    assert_eq!(left, [0; 100]);
}

#[test]
fn a_buffer_is_wiped_when_its_guard_is_dropped() {
    let mut buffer = [7u16; 9];
    {
        let mut guard = Wiping::new(&mut buffer[1..8]);
        guard[0] = 9;
        assert_eq!(*guard, [9, 7, 7, 7, 7, 7, 7]);
    }
    assert_eq!(buffer, [7, 0, 0, 0, 0, 0, 0, 0, 7]);

    let mut buffer = [7u16; 9];
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = Wiping::new(&mut buffer);
        std::panic::resume_unwind(Box::new(()));
    }));
    assert!(result.is_err());
    assert_eq!(buffer, [0; 9]);
}

#[test]
fn says_nothing() {
    assert_eq!(format!("{:?}", Secret::new([1u8, 2, 3])), "Secret(..)");
    assert_eq!(format!("{:?}", Wiping::new(&mut [1u8, 2, 3])), "Wiping(..)");
}
