//! An expanded key, and the checks between the safe API and the kernels.

use crate::kernel::{nonce_words, Kernel, Ops, Store};
use crate::{MAX_AAD_LEN, MAX_PLAINTEXT_LEN, NONCE_LEN, TAG_LEN};
use core::mem::MaybeUninit;

/// GCM's input limits (SP 800-38D §5.2.1.1).
#[inline(always)]
pub(crate) fn within_limits(aad_len: usize, len: usize) -> bool {
    len as u64 <= MAX_PLAINTEXT_LEN && aad_len as u64 <= MAX_AAD_LEN
}

/// An AES-256-GCM key: the expanded key and the kernel that made it, in one
/// flat piece of memory that owns nothing else. Wiped on drop: what the kernel
/// may have written to (`Ops::used`), and the rest after the store.
///
/// It takes the same room for all kernels.
#[repr(C, align(32))]
pub(crate) struct RawKey {
    /// Set up by `ops`.
    store: Store,
    /// Belongs to `kernel`.
    ops: &'static Ops,
    /// Supported by this CPU (checked in `init`).
    kernel: Kernel,
}

impl Drop for RawKey {
    fn drop(&mut self) {
        // The bytes of the store after `used` still hold the zeroes of `init`: a
        // key of a kernel with AES instructions takes a third of the store, which
        // is as large as the bitsliced one of the others.
        let used = self.ops.used.min(size_of::<Store>());
        let store = (&raw mut self.store).cast::<u8>();
        let rest = size_of::<RawKey>() - size_of::<Store>();
        // SAFETY: bytes of `self`, of which nothing is used again: the value is
        // being dropped, and none of its fields has a destructor of its own
        // (`Store` is plain data, the others are references). `used` bytes from
        // the start, and the `rest` after the store (`repr(C)`: the store is the
        // first field), lie within `self`; they were all written by `init`, the
        // padding included.
        unsafe {
            secret_bytes::wipe_slice(core::slice::from_raw_parts_mut(store, used));
            let after = store.add(size_of::<Store>());
            secret_bytes::wipe_slice(core::slice::from_raw_parts_mut(after, rest));
        }
    }
}

impl RawKey {
    /// Builds a key in `slot`, all of which is overwritten (padding and the
    /// unused rest of the union with zeroes). Returns `false`, and leaves no key
    /// there, if this CPU does not support `kernel`.
    ///
    /// A key is best built where it is to stay: a move copies the tables and
    /// leaves the original behind on the stack. What setup put on the stack is
    /// overwritten before this returns.
    #[must_use]
    pub(crate) fn init(slot: &mut MaybeUninit<Self>, kernel: Kernel, key: &[u8; 32]) -> bool {
        if !kernel.is_supported() {
            return false;
        }
        let ops = kernel.ops();
        let p = slot.as_mut_ptr();
        // SAFETY: `p` is valid for writes of a whole key; the store is zeroed
        // before `setup` gets it, and `is_supported` has just established every
        // CPU feature that it enables. The other two fields are written after
        // it, which makes the key complete.
        unsafe {
            p.write_bytes(0, 1);
            let store = &raw mut (*p).store;
            // Each kernel's `setup` overwrites what it put on the stack, as much
            // as that kernel needs.
            (ops.setup)(store, key);
            (&raw mut (*p).ops).write(ops);
            (&raw mut (*p).kernel).write(kernel);
        }
        true
    }

    /// The kernel this key runs on.
    pub(crate) fn kernel(&self) -> Kernel {
        self.kernel
    }

    /// Encrypts `len` bytes from `src` to `dst` and returns the tag; `None`,
    /// with nothing written, if the input is longer than GCM allows. For the
    /// tests: the safe calls check the limits themselves.
    ///
    /// # Safety
    ///
    /// `src` valid for reads and `dst` for writes of `len` bytes; the two
    /// ranges identical or disjoint.
    #[cfg(all(test, target_pointer_width = "64"))]
    pub(crate) unsafe fn seal_raw(
        &self,
        nonce: [u8; NONCE_LEN],
        aad: &[u8],
        src: *const u8,
        dst: *mut u8,
        len: usize,
    ) -> Option<[u8; TAG_LEN]> {
        if !within_limits(aad.len(), len) {
            return None;
        }
        // SAFETY: `init` found the kernel of `self.ops` supported and set up
        // `self.store` with it; limits checked; the buffers are the caller's
        // contract.
        Some(unsafe { (self.ops.seal)(&self.store, nonce_words(nonce), aad, src, dst, len) })
    }

    /// Decrypts `len` bytes from `src` to `dst` and verifies `tag`. On `false`
    /// `dst` holds no plaintext: what it held before if it is `src`, zeroes if
    /// not. (An input that is longer than GCM allows is refused untouched.)
    ///
    /// # Safety
    ///
    /// As [`Self::seal_raw`].
    #[inline]
    pub(crate) unsafe fn open_raw(
        &self,
        nonce: [u8; NONCE_LEN],
        aad: &[u8],
        src: *const u8,
        dst: *mut u8,
        len: usize,
        tag: &[u8; TAG_LEN],
    ) -> bool {
        if !within_limits(aad.len(), len) {
            return false;
        }
        // SAFETY: as in `seal_raw`.
        unsafe { (self.ops.open)(&self.store, nonce_words(nonce), aad, src, dst, len, tag) }
    }

    #[inline]
    pub(crate) fn seal(
        &self,
        nonce: [u8; NONCE_LEN],
        aad: &[u8],
        plain: &[u8],
        out: &mut [u8],
    ) -> [u8; TAG_LEN] {
        assert_eq!(
            plain.len(),
            out.len(),
            "plaintext and ciphertext differ in length"
        );
        assert!(
            within_limits(aad.len(), plain.len()),
            "input too long for AES-GCM"
        );
        // SAFETY: `init` found the kernel of `self.ops` supported and set up
        // `self.store` with it; limits checked; `plain` is readable and `out`
        // writable for `plain.len()` bytes (lengths asserted equal), and a shared
        // and an exclusive slice cannot overlap. (Not through `seal_raw`: its
        // `Option` would leave a word of the tag and its flag on the stack.)
        unsafe {
            (self.ops.seal)(
                &self.store,
                nonce_words(nonce),
                aad,
                plain.as_ptr(),
                out.as_mut_ptr(),
                plain.len(),
            )
        }
    }

    #[inline]
    pub(crate) fn seal_in_place(
        &self,
        nonce: [u8; NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
    ) -> [u8; TAG_LEN] {
        let (p, len) = (buf.as_mut_ptr(), buf.len());
        assert!(within_limits(aad.len(), len), "input too long for AES-GCM");
        // SAFETY: as in `seal`; source and destination are the same `len` bytes,
        // readable and writable through the one pointer derived from the
        // exclusive slice.
        unsafe { (self.ops.seal)(&self.store, nonce_words(nonce), aad, p, p, len) }
    }

    #[inline]
    pub(crate) fn open(
        &self,
        nonce: [u8; NONCE_LEN],
        aad: &[u8],
        cipher: &[u8],
        out: &mut [u8],
        tag: &[u8; TAG_LEN],
    ) -> bool {
        assert_eq!(
            cipher.len(),
            out.len(),
            "ciphertext and plaintext differ in length"
        );
        // SAFETY: as in `seal`.
        unsafe {
            self.open_raw(
                nonce,
                aad,
                cipher.as_ptr(),
                out.as_mut_ptr(),
                cipher.len(),
                tag,
            )
        }
    }

    #[inline]
    pub(crate) fn open_in_place(
        &self,
        nonce: [u8; NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; TAG_LEN],
    ) -> bool {
        let (p, len) = (buf.as_mut_ptr(), buf.len());
        // SAFETY: as in `seal_in_place`.
        unsafe { self.open_raw(nonce, aad, p, p, len, tag) }
    }
}

#[cfg(test)]
impl RawKey {
    /// A key on the heap, for the tests, whose keys are no secret.
    pub(crate) fn boxed(kernel: Kernel, key: &[u8; 32]) -> Option<Box<Self>> {
        let mut slot = Box::new_uninit();
        // SAFETY: `init` returned `true`, so `slot` holds a key.
        Self::init(&mut slot, kernel, key).then(|| unsafe { slot.assume_init() })
    }

    /// The keystream that every route through the kernel makes after
    /// `singles + 8 * eights` data blocks (see `gcm::keystream`), and what it
    /// should be, given the counter blocks `want` (which is cut to the same
    /// number of blocks).
    pub(crate) fn keystream(
        &self,
        nonce: [u8; 12],
        singles: usize,
        eights: u64,
        mut want: Vec<[u8; 16]>,
    ) -> (Vec<[u8; 16]>, Vec<[u8; 16]>) {
        let f = self.ops.keystream;
        // SAFETY: as in `seal_raw`.
        let got = unsafe { f(&self.store, nonce_words(nonce), singles, eights, &mut want) };
        (got, want)
    }
}
