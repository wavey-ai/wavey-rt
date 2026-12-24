//! Overwriting secrets that are no longer needed.
//!
//! `zeroize` writes an array element by element, each write volatile, so a
//! table of bytes costs one store per byte. These two write whole words.
//! They run once per session or once per hash, never per packet.

use core::mem::{align_of, size_of, MaybeUninit};
use zeroize::Zeroize;

/// Overwrites `bytes` with zeroes; the stores cannot be optimised away.
#[inline]
pub(super) fn wipe(bytes: &mut [u8]) {
    // SAFETY: `u64` has no invalid bit patterns and no padding, so any aligned
    // run of eight bytes may be viewed as one; `align_to_mut` takes care of
    // the alignment and of the bytes before and after.
    let (head, words, tail) = unsafe { bytes.align_to_mut::<u64>() };
    head.zeroize();
    words.zeroize();
    tail.zeroize();
}

/// Overwrites all of `*value` with zeroes, padding included; the stores cannot
/// be optimised away.
///
/// # Safety
///
/// `value` must be valid for writes and aligned. The value there must never be
/// used again in any way: not read, not called and not dropped, since all
/// zeroes need not be a valid `T`. It must own nothing (no allocation, no
/// handle), since its destructor is skipped.
#[inline]
pub(super) unsafe fn wipe_value<T>(value: *mut T) {
    const {
        assert!(align_of::<T>() >= align_of::<u64>() && size_of::<T>() % size_of::<u64>() == 0);
    }
    // SAFETY: the caller guarantees `size_of::<T>()` writable bytes, aligned
    // for `T` and so (checked above) for `u64`. `MaybeUninit<u64>` admits any
    // contents, uninitialised padding included, and nothing here reads them.
    let words = unsafe {
        core::slice::from_raw_parts_mut(
            value.cast::<MaybeUninit<u64>>(),
            size_of::<T>() / size_of::<u64>(),
        )
    };
    words.zeroize();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wipe_clears_exactly_the_slice() {
        for start in 0..17 {
            for len in 0..80 {
                let mut buf = [0xEEu8; 112];
                wipe(&mut buf[start..start + len]);
                for (i, &b) in buf.iter().enumerate() {
                    let inside = (start..start + len).contains(&i);
                    assert_eq!(b, if inside { 0 } else { 0xEE }, "{start}+{len} at {i}");
                }
            }
        }
    }

    #[test]
    fn wipe_value_clears_padding_and_nothing_else() {
        #[repr(C, align(16))]
        struct Padded {
            byte: u8,
            word: u32,
            wide: u64,
        }
        #[repr(C)]
        struct Slots {
            before: [u8; 16],
            value: MaybeUninit<Padded>,
            after: [u8; 16],
        }
        let mut s = Slots {
            before: [0xEE; 16],
            value: MaybeUninit::uninit(),
            after: [0xEE; 16],
        };
        let p = s.value.as_mut_ptr();
        // SAFETY: `p` points to storage for a `Padded` inside `s`. All of its
        // bytes are written as bytes first, so that all of them may be read as
        // bytes afterwards; nothing uses the value once it is wiped.
        let after = unsafe {
            p.cast::<u8>().write_bytes(0xEE, size_of::<Padded>());
            assert_eq!(((*p).byte, (*p).word, (*p).wide >> 56), (0xEE, 0xEEEE_EEEE, 0xEE));
            wipe_value(p);
            core::slice::from_raw_parts(p.cast::<u8>(), size_of::<Padded>()).to_vec()
        };
        assert!(after.iter().all(|&b| b == 0), "{after:?}");
        assert_eq!((s.before, s.after), ([0xEE; 16], [0xEE; 16]));
    }
}
