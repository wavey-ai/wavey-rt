//! RustCrypto `aes-gcm`: the portable AES-256-GCM, used where no kernel of
//! this crate applies (or passes its self-test), and the oracle the kernels
//! are tested against.

use super::AEAD_TAG_LEN;
use aes_gcm::aead::consts::U12;
use aes_gcm::aead::inout::InOutBuf;
use aes_gcm::aead::KeyInit;
use aes_gcm::aes::Aes256Enc;
use aes_gcm::{AeadInOut, AesGcm};

/// GCM only ever runs the block cipher forwards, so the key holds the
/// encryption schedule alone (`Aes256Gcm` also carries 240 B of decryption
/// round keys that are never read).
///
/// Wiped by its owner, `super::Key`, once, when that is dropped. `aes-gcm`'s own
/// `zeroize` feature is deliberately off: `aes-gcm` clones its GHASH state for
/// every seal and open, and with that feature each clone is volatile-wiped when
/// it drops: some work for every packet, and no key is any safer for it.
pub(super) struct Key(AesGcm<Aes256Enc, U12>);

impl Key {
    pub(super) fn new(key: &[u8; 32]) -> Self {
        Self(AesGcm::new(key.into()))
    }

    #[inline]
    pub(super) fn seal(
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
    pub(super) fn seal_in_place(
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
    pub(super) fn open(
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
    pub(super) fn open_in_place(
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
