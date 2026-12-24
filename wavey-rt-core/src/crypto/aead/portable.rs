//! RustCrypto `aes-gcm`: the portable AES-256-GCM, used where no kernel of
//! this crate applies (or passes its self-test), and the oracle the kernels
//! are tested against.

use super::AEAD_TAG_LEN;
use aes_gcm::aead::consts::U12;
use aes_gcm::aead::inout::InOutBuf;
use aes_gcm::aead::KeyInit;
use aes_gcm::aes::Aes256Enc;
use aes_gcm::{AeadInOut, AesGcm};
use std::mem::ManuallyDrop;
use zeroize::Zeroize;

/// Overwrites every byte of `*slot` with zero (through `zeroize`, so the
/// stores cannot be optimised away), so that an AEAD key (AES round keys and
/// GHASH key powers) does not stay readable in freed memory. This runs once
/// per session, when the last `SessionCrypto` clone drops; nothing is wiped
/// per packet.
///
/// # Safety
///
/// The value in `slot` must never be used again in any way: not read, not
/// called and not dropped. Call this only from `Drop::drop` of the type that
/// owns `slot` (a `ManuallyDrop` field has no drop glue, so nothing touches the
/// zeroed bytes afterwards). `T` must own no heap allocation or other
/// resource, since its destructor is skipped.
unsafe fn wipe_key<T>(slot: &mut std::mem::ManuallyDrop<T>) {
    use std::mem::{size_of, ManuallyDrop, MaybeUninit};
    // SAFETY: `slot` is a live, exclusive borrow of `size_of::<T>()` bytes;
    // `MaybeUninit<u8>` has alignment 1 and admits any byte, padding
    // included, and `slot` is not touched again while `bytes` is alive.
    // Zeroing creates no value of type `T`, and the zeroed bytes are never
    // interpreted as a `T` again (caller's contract), so it does not matter
    // that all zeroes may be an invalid `T` (references, enum tags).
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            (slot as *mut ManuallyDrop<T>).cast::<MaybeUninit<u8>>(),
            size_of::<T>(),
        )
    };
    bytes.zeroize();
}

/// GCM only ever runs the block cipher forwards, so the key holds the
/// encryption schedule alone (`Aes256Gcm` also carries 240 B of decryption
/// round keys that are never read).
///
/// Wiped once, when the key is dropped. `aes-gcm`'s own `zeroize` feature
/// is deliberately off: `aes-gcm` clones its GHASH state for every seal
/// and open, and with that feature each clone is volatile-wiped when it
/// drops, which costs 6-12 ns per packet (measured, Apple M4).
pub(in crate::crypto) struct Key(ManuallyDrop<AesGcm<Aes256Enc, U12>>);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: `self.0` is not used after this (it is `ManuallyDrop`,
        // and `self` is being dropped); `AesGcm<Aes256Enc, _>` is plain
        // inline data (round keys and GHASH key powers), no allocation.
        unsafe { wipe_key(&mut self.0) }
    }
}

impl Key {
    pub(in crate::crypto) fn new(key: &[u8; 32]) -> Self {
        Self(ManuallyDrop::new(AesGcm::new(key.into())))
    }

    #[inline]
    pub(in crate::crypto) fn seal(
        &self,
        nonce: [u8; 12],
        aad: &[u8],
        plain: &[u8],
        out: &mut [u8],
    ) -> [u8; AEAD_TAG_LEN] {
        let buf = InOutBuf::new(plain, out).expect("len match");
        self.0
            .encrypt_inout_detached(&nonce.into(), aad, buf)
            .expect("AES-256-GCM encrypt")
            .into()
    }

    #[inline]
    pub(in crate::crypto) fn seal_in_place(
        &self,
        nonce: [u8; 12],
        aad: &[u8],
        payload: &mut [u8],
    ) -> [u8; AEAD_TAG_LEN] {
        self.0
            .encrypt_inout_detached(&nonce.into(), aad, payload.into())
            .expect("AES-256-GCM encrypt")
            .into()
    }

    /// On `false`, `out` is zeroed. `aes-gcm` verifies before it decrypts and
    /// would leave `out` as it was; the kernels decrypt in one pass and have
    /// to take their output back, so every implementation zeroes it and the
    /// behaviour does not depend on which one runs.
    #[inline]
    pub(in crate::crypto) fn open(
        &self,
        nonce: [u8; 12],
        aad: &[u8],
        cipher: &[u8],
        out: &mut [u8],
        tag: &[u8; AEAD_TAG_LEN],
    ) -> bool {
        let buf = InOutBuf::new(cipher, &mut *out).expect("len match");
        let ok = self
            .0
            .decrypt_inout_detached(&nonce.into(), aad, buf, &(*tag).into())
            .is_ok();
        if !ok {
            out.fill(0);
        }
        ok
    }

    #[inline]
    pub(in crate::crypto) fn open_in_place(
        &self,
        nonce: [u8; 12],
        aad: &[u8],
        payload: &mut [u8],
        tag: &[u8; AEAD_TAG_LEN],
    ) -> bool {
        self.0
            .decrypt_inout_detached(&nonce.into(), aad, payload.into(), &(*tag).into())
            .is_ok()
    }
}
