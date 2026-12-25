//! SLH-DSA-SHA2-128s (FIPS 205): signatures that are as hard to forge as SHA-256 is
//! to invert, and rest on nothing else. **Not audited.**
//!
//! ```
//! use slh_dsa_simd::{PublicKey, SigningKey, SIGNATURE_LEN};
//!
//! let key = SigningKey::generate()?;
//! let mut signature = [0; SIGNATURE_LEN];
//! key.sign(b"a message", b"what it is for", &mut signature)?;
//!
//! let public = PublicKey::from_bytes(key.public_key().to_bytes());
//! assert!(public.verify(b"a message", b"what it is for", &signature));
//! assert!(!public.verify(b"another", b"what it is for", &signature));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Only this one of the twelve parameter sets, and only the "pure" variant, in which
//! the message itself is signed. A public key has 32 bytes and a signature 7856. A
//! signature takes 2.2 million calls of the compression function of SHA-256, which is
//! why there are engines that do many at once; verifying takes two thousand.
//!
//! # Limits
//!
//! * A key is good for 2^64 signatures.
//! * Signing is constant-time but for what the signature shows, and the lengths of
//!   the message and of the context.
//! * [`SigningKey::sign`] verifies what it has made. That finds many errors of the
//!   processor and the memory, but not all that matter: if one of the lower trees
//!   comes out wrong, the signature is valid, and together with a right one from the
//!   same place it helps to forge others (Castelnovi, Martinelli, Prest, "Grafting
//!   Trees", 2018). If that is to be feared: sign twice with
//!   [`SigningKey::sign_deterministic`], and give nothing away unless both are the
//!   same.
//! * Making a key and signing take less than 64 kB of the stack, and leave nothing
//!   secret there, **if this crate is optimised**. Without optimisation they take up to
//!   1.3 MB, most of which is not wiped. The `dev` profile of a workspace does not
//!   optimise, and what the workspace of this crate says about that does not count in
//!   another one, which needs this:
//!
//!   ```toml
//!   [profile.dev.package.slh-dsa-simd]
//!   opt-level = 3
//!   [profile.dev.package.secret-bytes]
//!   opt-level = 3
//!   ```

#![deny(unsafe_code)]

mod hash;
#[doc(hidden)]
pub mod internal;
mod sha256;
mod signature;
mod tree;
mod verify;

use internal::Kernel;
use secret_bytes::{
    fill_random, memcheck, wipe, wipe_registers, with_clean_stack, RandomError, Secret,
};

/// The length of a public key.
pub const PUBLIC_KEY_LEN: usize = 32;
/// The length of a secret key.
pub const SECRET_KEY_LEN: usize = 64;
/// The length of a signature.
pub const SIGNATURE_LEN: usize = 7856;
/// The length of each of the three seeds that a key is made from.
pub const SEED_LEN: usize = 16;
/// The longest that a context may be.
pub const MAX_CONTEXT_LEN: usize = 255;

/// Verifies signatures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PublicKey([u8; PUBLIC_KEY_LEN]);

impl PublicKey {
    /// `PK.seed` and `PK.root`. Any 32 bytes can be a public key, so there is nothing
    /// to check.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; PUBLIC_KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// `PK.seed` and `PK.root`.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; PUBLIC_KEY_LEN] {
        self.0
    }

    /// Whether `signature` is one of `message` with this `context` and this key.
    ///
    /// No, too, if the signature is not of [`SIGNATURE_LEN`] or the context longer
    /// than [`MAX_CONTEXT_LEN`].
    #[must_use]
    pub fn verify(&self, message: &[u8], context: &[u8], signature: &[u8]) -> bool {
        let (Ok(signature), Some(prefix)) = (signature.try_into(), prefix(context)) else {
            return false;
        };
        let message = [&prefix, context, message];
        internal::verify(Kernel::for_verifying(), &self.0, &message, signature)
    }
}

/// Signs. The secret key is on the heap and is wiped when this is dropped.
pub struct SigningKey(Box<Secret<[u8; SECRET_KEY_LEN]>>);

impl SigningKey {
    /// A new key, from the operating system's random numbers.
    ///
    /// # Errors
    ///
    /// If the operating system has none.
    pub fn generate() -> Result<Self, RandomError> {
        let mut key = Self(Box::new(Secret::zeroed()));
        fill_random(&mut key.0[..3 * SEED_LEN])?;
        key.compute_root();
        Ok(key)
    }

    /// The key for `SK.seed`, `SK.prf` and `PK.seed`, which must be random, and the
    /// first two secret: `slh_keygen_internal`.
    #[must_use]
    pub fn from_seeds(
        sk_seed: &[u8; SEED_LEN],
        sk_prf: &[u8; SEED_LEN],
        pk_seed: &[u8; SEED_LEN],
    ) -> Self {
        let mut key = Self(Box::new(Secret::zeroed()));
        let seeds = key.0.as_chunks_mut::<SEED_LEN>().0;
        for (to, from) in seeds.iter_mut().zip([sk_seed, sk_prf, pk_seed]) {
            to.copy_from_slice(from);
        }
        key.compute_root();
        key
    }

    /// The key that [`SigningKey::write_to`] has written: `SK.seed`, `SK.prf`,
    /// `PK.seed` and `PK.root`.
    ///
    /// **A change in `SK.prf`, bytes 16 to 31, is not found**: nothing public depends on
    /// it, and what the key signs is valid all the same. Whoever stores a key and
    /// wants to know that all of it is as it was has to keep a checksum too.
    ///
    /// # Errors
    ///
    /// If `PK.root` is not that of `SK.seed` and `PK.seed`. To find out takes as long
    /// as to make a key.
    pub fn from_bytes(bytes: &[u8; SECRET_KEY_LEN]) -> Result<Self, InvalidKey> {
        let mut key = Self(Box::new(Secret::zeroed()));
        key.0.copy_from_slice(bytes);
        key.compute_root();
        // Both are public, or one is an error.
        let same = memcheck::public(*key.public()) == memcheck::public(*public(bytes));
        same.then_some(key).ok_or(InvalidKey)
    }

    fn compute_root(&mut self) {
        let (seeds, root) = self.0.split_at_mut(3 * SEED_LEN);
        let (Ok(seeds), Ok(root)) = ((&*seeds).try_into(), root.try_into()) else {
            unreachable!()
        };
        internal::public_root(Kernel::for_signing(), seeds, root);
    }

    fn public(&self) -> &[u8; PUBLIC_KEY_LEN] {
        public(&self.0)
    }

    /// Writes the secret key to `out`, for [`SigningKey::from_bytes`]. It is for the
    /// caller to wipe.
    pub fn write_to(&self, out: &mut [u8; SECRET_KEY_LEN]) {
        out.copy_from_slice(&**self.0);
        // It went through them.
        wipe_registers();
    }

    /// The public key.
    #[must_use]
    pub fn public_key(&self) -> PublicKey {
        PublicKey(memcheck::public(*self.public()))
    }

    /// Signs `message`. The `context` says what the signature is for, and the
    /// verifier must have the same; it may be empty.
    ///
    /// Two signatures of the same message differ: random bytes go into them, so that
    /// even with bad ones the signature is as good as
    /// [that of the other function](SigningKey::sign_deterministic).
    ///
    /// # Errors
    ///
    /// See [`SignError`]. `signature` is all zeroes then.
    pub fn sign(
        &self,
        message: &[u8],
        context: &[u8],
        signature: &mut [u8; SIGNATURE_LEN],
    ) -> Result<(), SignError> {
        let mut randomness = Secret::<[u8; 16]>::zeroed();
        if let Err(e) = fill_random(&mut *randomness) {
            wipe(signature);
            return Err(SignError::Random(e));
        }
        self.sign_with(message, context, &randomness, signature)
    }

    /// Signs `message` without random numbers: the same signature every time.
    ///
    /// Errors of the processor, and measurements of it, are easier to exploit if the
    /// same is computed again and again. Prefer [`SigningKey::sign`].
    ///
    /// # Errors
    ///
    /// See [`SignError`]. `signature` is all zeroes then.
    pub fn sign_deterministic(
        &self,
        message: &[u8],
        context: &[u8],
        signature: &mut [u8; SIGNATURE_LEN],
    ) -> Result<(), SignError> {
        let pk_seed = self.public().first_chunk().expect("32 bytes have 16");
        self.sign_with(message, context, pk_seed, signature)
    }

    fn sign_with(
        &self,
        message: &[u8],
        context: &[u8],
        randomness: &[u8; 16],
        signature: &mut [u8; SIGNATURE_LEN],
    ) -> Result<(), SignError> {
        let Some(prefix) = prefix(context) else {
            wipe(signature);
            return Err(SignError::ContextTooLong);
        };
        let parts = [&prefix, context, message];
        internal::sign(
            Kernel::for_signing(),
            &self.0,
            &parts,
            randomness,
            signature,
        );
        // Nothing that this sees is secret. The stack and the registers are wiped so that
        // a test can expect nothing at all to be left. For that the answer is written to
        // one byte: with one that is returned comes the rest of a register, which is what
        // was there before, and which the caller may put on its own stack.
        let mut good = false;
        with_clean_stack::<{ internal::STACK }, _>(|| {
            good = self.public_key().verify(message, context, signature);
        });
        wipe_registers();
        if !good {
            wipe(signature);
            return Err(SignError::Fault);
        }
        Ok(())
    }
}

/// The public part of a secret key.
fn public(key: &[u8; SECRET_KEY_LEN]) -> &[u8; PUBLIC_KEY_LEN] {
    key.last_chunk().expect("64 bytes have 32")
}

/// What stands before the context and the message: that this is not a hash of the
/// message, and how long the context is.
fn prefix(context: &[u8]) -> Option<[u8; 2]> {
    Some([0, u8::try_from(context.len()).ok()?])
}

/// Does not say what the secret key is.
impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SigningKey")
            .field(&self.public_key())
            .finish()
    }
}

/// Why there is no signature.
#[derive(Debug)]
#[non_exhaustive]
pub enum SignError {
    /// The context is longer than [`MAX_CONTEXT_LEN`].
    ContextTooLong,
    /// The operating system has no random numbers.
    Random(RandomError),
    /// The signature is wrong: the processor or the memory has made an error, or the
    /// key has been overwritten.
    Fault,
}

impl std::fmt::Display for SignError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ContextTooLong => f.write_str("the context is longer than 255 bytes"),
            Self::Random(e) => e.fmt(f),
            Self::Fault => f.write_str("the signature came out wrong"),
        }
    }
}

impl std::error::Error for SignError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Random(e) => Some(e),
            _ => None,
        }
    }
}

/// The seeds of a secret key do not belong to its public key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidKey;

impl std::fmt::Display for InvalidKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the parts of the secret key do not belong together")
    }
}

impl std::error::Error for InvalidKey {}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bit of the key falls over between two signatures.
    #[test]
    fn no_wrong_signature_comes_out() {
        let mut key = SigningKey::from_seeds(&[1; 16], &[2; 16], &[3; 16]);
        let mut signature = [1; SIGNATURE_LEN];
        for at in [0, 15, 32, 47, 48, 63] {
            key.0[at] ^= 4;
            for result in [
                key.sign(b"message", b"", &mut signature),
                key.sign_deterministic(b"message", b"", &mut signature),
            ] {
                assert!(matches!(result, Err(SignError::Fault)), "byte {at}");
            }
            assert!(signature == [0; SIGNATURE_LEN]);
            key.0[at] ^= 4;
        }
        key.sign(b"message", b"", &mut signature).unwrap();
    }
}
