//! ML-DSA-65, the signature scheme of FIPS 204: keys, signatures, verification.
//! **Not audited.**
//!
//! ```
//! use ml_dsa_simd::{SigningKey, VerifyingKey};
//!
//! let key = SigningKey::generate()?;
//! let signature = key.sign(b"a message", b"what it is for")?;
//!
//! // What the other side has:
//! let public: [u8; ml_dsa_simd::PUBLIC_KEY_LEN] = *key.verifying_key().as_bytes();
//! let public = VerifyingKey::from_bytes(&public);
//! assert!(public.verify(b"a message", &signature, b"what it is for"));
//! assert!(!public.verify(b"a message", &signature, b"something else"));
//! # Ok::<(), ml_dsa_simd::Error>(())
//! ```
//!
//! # Contexts
//!
//! A signature is about a message and a context of up to 255 bytes: a fixed name of
//! the protocol and the purpose, so that a signature made for one cannot be used
//! for another. The verifier has to give the same. A longer one is an error when
//! signing, and no signature is valid for it.
//!
//! # Randomness
//!
//! [`SigningKey::sign`] is the "hedged" signature of the standard: it is safe even if
//! the random numbers are bad, and harder to attack by faults or side channels than
//! [`SigningKey::sign_deterministic`], which always gives the same signature. A
//! verifier cannot tell them apart.
//!
//! # Not here
//!
//! The other two sizes; HashML-DSA, whose signatures are not signatures of the
//! message for [`VerifyingKey::verify`]; and the internal functions of the standard's
//! section 6, which it says not to give to applications.

mod encode;
mod ring;
mod sample;
mod sign;
#[cfg(test)]
mod standard_tests;
mod verify;

#[cfg(secret_bytes_memcheck)]
#[doc(hidden)]
pub use ring::WITHOUT_AVX2;
pub use sign::SigningKey;
pub use verify::VerifyingKey;

use keccak_simd::Shake256;
use secret_bytes::RandomError;

/// Bytes of a public key.
pub const PUBLIC_KEY_LEN: usize = 32 + K * 320;
/// Bytes of a private key in the standard's expanded form.
pub const EXPANDED_KEY_LEN: usize = 32 + 32 + 64 + (L + K) * 128 + K * 416;
/// Bytes of a signature.
pub const SIGNATURE_LEN: usize = CHALLENGE_LEN + L * 640 + OMEGA + K;
/// Bytes of the seed that a key is made from.
pub const SEED_LEN: usize = 32;
/// The longest context.
pub const MAX_CONTEXT_LEN: usize = 255;

const _: () = assert!(PUBLIC_KEY_LEN == 1952 && EXPANDED_KEY_LEN == 4032 && SIGNATURE_LEN == 3309);

// The parameters of ML-DSA-65 (Table 1), but for those in `ring`.

/// Rows of the matrix.
const K: usize = 6;
/// Columns of the matrix.
const L: usize = 5;
/// The largest coefficient of a private key.
const ETA: i32 = 4;
/// How many coefficients of the challenge are not zero.
const TAU: usize = 49;
/// The largest coefficient of the challenge times a private key.
const BETA: i32 = TAU as i32 * ETA;
/// The largest coefficient of the mask.
const GAMMA1: i32 = 1 << 19;
/// How many ones a hint may have.
const OMEGA: usize = 55;
/// Bytes of the hash that the challenge is made from: lambda / 4.
const CHALLENGE_LEN: usize = 48;

/// Why there is no key or no signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The context has more than [`MAX_CONTEXT_LEN`] bytes.
    ContextTooLong,
    /// These are not the bytes of a key.
    InvalidKey,
    /// The operating system gave no random bytes.
    Random(RandomError),
    /// No signature in 814 attempts, where the standard allows to give up. With a key
    /// that is one, that has a chance of less than 2^-256.
    TooManyAttempts,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ContextTooLong => f.write_str("the context is longer than 255 bytes"),
            Self::InvalidKey => f.write_str("not a key of ML-DSA-65"),
            Self::Random(e) => write!(f, "no random bytes: {e}"),
            Self::TooManyAttempts => f.write_str("no signature after 814 attempts"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Random(e) => Some(e),
            _ => None,
        }
    }
}

impl From<RandomError> for Error {
    fn from(e: RandomError) -> Self {
        Self::Random(e)
    }
}

/// The message as it is signed, with the context, for pure ML-DSA (Algorithms 2 and
/// 3, line 10), and hashed with the public key's hash to `mu` (Algorithm 7, line 6).
/// An error if the context is too long: it must not be cut, nor its length.
///
/// `mu` is public, and written through a reference all the same: when it was returned,
/// two bytes of it stayed in a register after signing in builds with `opt-level = 1`.
fn message_hash(
    key_hash: &[u8; 64],
    message: &[u8],
    context: &[u8],
    mu: &mut [u8; 64],
) -> Result<(), Error> {
    let len = u8::try_from(context.len()).map_err(|_| Error::ContextTooLong)?;
    formatted_message_hash(key_hash, &[&[0, len], context, message], mu);
    Ok(())
}

/// The same for `M'`, in parts.
fn formatted_message_hash(key_hash: &[u8; 64], parts: &[&[u8]], mu: &mut [u8; 64]) {
    let mut hash = Shake256::new();
    hash.absorb(key_hash);
    for part in parts {
        hash.absorb(part);
    }
    hash.squeeze(mu);
}
