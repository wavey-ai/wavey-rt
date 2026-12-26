//! ML-KEM-768 (FIPS 203), with kernels for AVX2, AVX-512 and NEON. **Not audited.**
//!
//! ```
//! use ml_kem_simd::{DecapsulationKey, EncapsulationKey};
//!
//! // One side makes a key pair and sends the encapsulation key.
//! let key = DecapsulationKey::generate()?;
//! let sent: [u8; 1184] = *key.encapsulation_key();
//!
//! // The other checks it, and sends back a ciphertext.
//! let (mut ciphertext, mut theirs) = ([0; 1088], [0; 32]);
//! EncapsulationKey::new(&sent)?.encapsulate(&mut ciphertext, &mut theirs)?;
//!
//! // Now both have the same secret.
//! let mut ours = [0; 32];
//! key.decapsulate(&ciphertext, &mut ours);
//! assert_eq!(ours, theirs);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Keys are kept ready for use
//!
//! A [`DecapsulationKey`] keeps the matrix that it was made with, so that it is
//! computed once and not again for each decapsulation; it takes about 10 kB, on the
//! heap. Who encapsulates more than once to the same key can have the same with
//! [`EncapsulationKey::expand`].
//!
//! # What is secret
//!
//! Which instructions run and which memory they use does not depend on secrets: not on
//! the decapsulation key, the message, the shared secret, or whether a ciphertext was
//! accepted. It does depend on the matrix, which is public. That the instructions
//! themselves take the same time for all operands is up to the processor: Arm promises
//! it only while the bit `PSTATE.DIT` is set, which this crate does not do (see the
//! README).
//!
//! Shared secrets are written to memory of the caller, who has to wipe it
//! (`secret_bytes::Secret`); everything else in memory is wiped here. That includes the
//! stack, in optimised builds: a build without optimisation needs more of it than is
//! wiped, and leaves secrets there. On x86-64 and AArch64 each call that handles a secret
//! ends with zeroes in all registers that a function need not give back as it found them.
//!
//! A ciphertext that was not made for the key, or was changed, does not give an error
//! but another secret, as the standard demands: that something is wrong shows when the
//! first message cannot be decrypted.

mod field;
#[doc(hidden)]
pub mod internal;
mod kem;
mod kernels;
mod lanes;
mod simd;
#[cfg(test)]
mod tests;

use kem::{DecapsulationRoom, EncapsulationRoom, KeyRoom, Private, Public};
use secret_bytes::{fill_random, wipe_registers, wipe_slice, with_clean_stack, Secret};

pub use secret_bytes::RandomError;

/// Bytes of an encapsulation key.
pub const ENCAPSULATION_KEY_LEN: usize = 1184;
/// Bytes of a decapsulation key, in the form of the standard.
pub const DECAPSULATION_KEY_LEN: usize = 2400;
/// Bytes of the seed `d || z` that a key pair can be made from again.
pub const SEED_LEN: usize = 64;
/// Bytes of a ciphertext.
pub const CIPHERTEXT_LEN: usize = 1088;
/// Bytes of a shared secret.
pub const SHARED_SECRET_LEN: usize = 32;

/// More of the stack than the functions of `kem.rs` need, with room to spare for other
/// compilers: `src/tests/residue.rs`. In the builds that were looked at the deepest was
/// half of it, with `opt-level = "z"`.
const STACK: usize = 16384;

/// Runs `f`, then overwrites what it has left on the stack and in the registers. All that
/// `f` makes from a secret it writes through references, so that nothing of it is moved
/// after that; what it returns is public.
///
/// Where a key or a room is dropped after this, it is overwritten with zeroes and not read:
/// that puts nothing into a register.
#[inline(always)]
fn cleanly<R>(f: impl FnOnce() -> R) -> R {
    let result = with_clean_stack::<STACK, _>(f);
    wipe_registers();
    result
}

/// Runs an expression with the best that this processor has.
macro_rules! with_backend {
    ($b:ident => $e:expr) => {{
        #[cfg(target_arch = "x86_64")]
        if let Some($b) = simd::avx512::Avx512::detect() {
            $e
        } else if let Some($b) = simd::avx2::Avx2::detect() {
            $e
        } else {
            let $b = simd::portable::Portable;
            $e
        }
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ))]
        {
            let $b = simd::neon::Neon;
            $e
        }
        #[cfg(not(any(
            target_arch = "x86_64",
            all(
                target_arch = "aarch64",
                target_feature = "neon",
                target_endian = "little"
            )
        )))]
        {
            let $b = simd::portable::Portable;
            $e
        }
    }};
}

/// The key is not valid: for an encapsulation key, a coefficient is not less than
/// 3329; for a decapsulation key, the hash in it does not match.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct InvalidKey;

impl core::fmt::Display for InvalidKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("invalid ML-KEM key")
    }
}

impl std::error::Error for InvalidKey {}

/// Somebody's public key, which has passed the check of FIPS 203, section 7.2.
///
/// That check is cheap. The hashing is left to [`EncapsulationKey::encapsulate`],
/// which does it anew each time: see [`EncapsulationKey::expand`].
///
/// The message of an encapsulation is always random. There is no way to choose it here,
/// since whoever knows it knows the shared secret:
///
/// ```compile_fail,E0599
/// # let key = ml_kem_simd::DecapsulationKey::generate().unwrap();
/// # let key = ml_kem_simd::EncapsulationKey::new(key.encapsulation_key()).unwrap();
/// # let (mut ciphertext, mut shared_secret) = ([0; 1088], [0; 32]);
/// key.encapsulate_deterministic(&[0; 32], &mut ciphertext, &mut shared_secret);
/// ```
#[derive(Clone)]
pub struct EncapsulationKey {
    bytes: [u8; ENCAPSULATION_KEY_LEN],
}

impl EncapsulationKey {
    /// Checks a key that was received.
    ///
    /// # Errors
    ///
    /// If a coefficient is not less than 3329. The length is part of the type.
    pub fn new(bytes: &[u8; ENCAPSULATION_KEY_LEN]) -> Result<Self, InvalidKey> {
        if with_backend!(b => Public::is_valid(b, bytes)) {
            Ok(Self { bytes: *bytes })
        } else {
            Err(InvalidKey)
        }
    }

    /// The key as it was received.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; ENCAPSULATION_KEY_LEN] {
        &self.bytes
    }

    /// Does the part of the work that is the same for every encapsulation, about three
    /// quarters of it.
    #[must_use]
    pub fn expand(&self) -> Box<ExpandedEncapsulationKey> {
        let mut key = Box::new(ExpandedEncapsulationKey {
            public: Public::ZERO,
        });
        self.expand_to(&mut key.public);
        key
    }

    fn expand_to(&self, public: &mut Public) {
        with_backend!(b => public.expand(b, &self.bytes));
    }

    /// Makes a shared secret, and the ciphertext from which the owner of the key gets
    /// it too.
    ///
    /// # Errors
    ///
    /// If the operating system has no random bytes. Then both are all zeroes, and must
    /// not be used.
    pub fn encapsulate(
        &self,
        ciphertext: &mut [u8; CIPHERTEXT_LEN],
        shared_secret: &mut [u8; SHARED_SECRET_LEN],
    ) -> Result<(), RandomError> {
        with_random(ciphertext, shared_secret, |m, ciphertext, shared_secret| {
            internal::encapsulate(self, m, ciphertext, shared_secret);
        })
    }
}

/// An [`EncapsulationKey`] with all that can be computed from it beforehand.
#[derive(Clone)]
pub struct ExpandedEncapsulationKey {
    public: Public,
}

impl ExpandedEncapsulationKey {
    /// As [`EncapsulationKey::encapsulate`].
    ///
    /// # Errors
    ///
    /// As there.
    pub fn encapsulate(
        &self,
        ciphertext: &mut [u8; CIPHERTEXT_LEN],
        shared_secret: &mut [u8; SHARED_SECRET_LEN],
    ) -> Result<(), RandomError> {
        with_random(ciphertext, shared_secret, |m, ciphertext, shared_secret| {
            encapsulate(&self.public, m, ciphertext, shared_secret);
        })
    }
}

/// Which kernels this processor gets.
fn kernels() -> &'static str {
    use simd::Backend;
    with_backend!(b => b.name())
}

fn with_random(
    ciphertext: &mut [u8; CIPHERTEXT_LEN],
    shared_secret: &mut [u8; SHARED_SECRET_LEN],
    f: impl FnOnce(&[u8; 32], &mut [u8; CIPHERTEXT_LEN], &mut [u8; SHARED_SECRET_LEN]),
) -> Result<(), RandomError> {
    let mut m = Secret::<[u8; 32]>::zeroed();
    if let Err(error) = fill_random(&mut m[..]) {
        wipe_slice(ciphertext);
        wipe_slice(shared_secret);
        return Err(error);
    }
    f(&m, ciphertext, shared_secret);
    Ok(())
}

fn encapsulate(
    public: &Public,
    m: &[u8; 32],
    ciphertext: &mut [u8; CIPHERTEXT_LEN],
    shared_secret: &mut [u8; SHARED_SECRET_LEN],
) {
    let mut room = Secret::<EncapsulationRoom>::zeroed();
    cleanly(|| {
        with_backend!(b => kem::encapsulate(b, public, m, ciphertext, shared_secret, &mut room));
    });
}

/// A key pair. The secret part is wiped when it is dropped.
///
/// It is a pointer to about 10 kB on the heap: who moves it moves the pointer, and leaves
/// no copy of the key behind.
pub struct DecapsulationKey(Box<Pair>);

struct Pair {
    encapsulation_key: [u8; ENCAPSULATION_KEY_LEN],
    public: Public,
    private: Secret<Private>,
}

impl DecapsulationKey {
    /// All zeroes, to be filled where it stays.
    fn empty() -> Self {
        // `Box::new` may make the value on the stack first, and copies what was there
        // before to the gaps between the fields.
        let pair = Box::<Pair>::new_zeroed();
        // SAFETY: there are only integers in it, and arrays of them, for which all zeroes
        // are a value.
        Self(unsafe { pair.assume_init() })
    }

    /// Makes a new key pair.
    ///
    /// # Errors
    ///
    /// If the operating system has no random bytes.
    pub fn generate() -> Result<Self, RandomError> {
        let mut seed = Secret::<[u8; SEED_LEN]>::zeroed();
        fill_random(&mut seed[..])?;
        Ok(Self::from_seed(&seed))
    }

    /// The key pair that belongs to a seed `d || z`, always the same: `ML-KEM.KeyGen_internal`.
    /// The seed has to be random, and is as secret as the key.
    #[must_use]
    pub fn from_seed(seed: &[u8; SEED_LEN]) -> Self {
        Self::make(|room| kem::derive(seed, room))
    }

    /// A key from what `derive` writes to the room: see [`kem::generate`].
    fn make(derive: impl FnOnce(&mut KeyRoom)) -> Self {
        let mut key = Self::empty();
        let Pair {
            encapsulation_key,
            public,
            private,
        } = &mut *key.0;
        let mut room = Secret::<KeyRoom>::zeroed();
        cleanly(|| {
            derive(&mut room);
            with_backend!(b => kem::generate(b, encapsulation_key, public, private, &mut room));
        });
        key
    }

    /// Reads a decapsulation key in the form of the standard, and does the checks of
    /// FIPS 203, section 7.3.
    ///
    /// Those say nothing of the 12-bit numbers in the key, which should be less than 3329.
    /// If some are not, they are taken modulo 3329, as the standard does, and the shared
    /// secrets are right; other libraries may refuse such a key (OpenSSL 4.1 does).
    /// `ML-KEM.KeyGen` never makes one. Of such a key [`write_bytes`](Self::write_bytes)
    /// gives the secret part reduced, not as it was read, and if the numbers are in the
    /// public part, [`EncapsulationKey::new`] refuses
    /// [`encapsulation_key`](Self::encapsulation_key), as section 7.2 demands.
    ///
    /// # Errors
    ///
    /// If the hash in it is not that of the encapsulation key in it. The length is part
    /// of the type.
    pub fn from_bytes(bytes: &[u8; DECAPSULATION_KEY_LEN]) -> Result<Self, InvalidKey> {
        let mut key = Self::empty();
        let Pair {
            encapsulation_key,
            public,
            private,
        } = &mut *key.0;
        let mut room = Secret::<KeyRoom>::zeroed();
        let valid = cleanly(|| {
            with_backend!(b => {
                kem::read(b, bytes, encapsulation_key, public, private, &mut room)
            })
        });
        if valid {
            Ok(key)
        } else {
            Err(InvalidKey)
        }
    }

    /// Writes the key in the form of the standard. A seed is shorter.
    ///
    /// These are the bytes that [`from_bytes`](Self::from_bytes) has read, unless there
    /// were numbers in them that are not less than 3329: see there.
    pub fn write_bytes(&self, bytes: &mut [u8; DECAPSULATION_KEY_LEN]) {
        let pair = &*self.0;
        cleanly(|| {
            with_backend!(b => {
                kem::write(b, &pair.encapsulation_key, &pair.public, &pair.private, bytes);
            });
        });
    }

    /// The public key, for the other side: as it was made, or as it was read.
    #[must_use]
    pub fn encapsulation_key(&self) -> &[u8; ENCAPSULATION_KEY_LEN] {
        &self.0.encapsulation_key
    }

    /// Gets the shared secret out of a ciphertext. If it is not one that was made for
    /// this key, that is a pseudorandom number which depends on the key and the
    /// ciphertext, and nothing tells the caller. The length is part of the type.
    pub fn decapsulate(
        &self,
        ciphertext: &[u8; CIPHERTEXT_LEN],
        shared_secret: &mut [u8; SHARED_SECRET_LEN],
    ) {
        let Pair {
            public, private, ..
        } = &*self.0;
        let mut room = Secret::<DecapsulationRoom>::zeroed();
        cleanly(|| {
            with_backend!(b => {
                kem::decapsulate(b, public, private, ciphertext, shared_secret, &mut room);
            });
        });
    }
}

/// Does not say what is in it.
impl core::fmt::Debug for DecapsulationKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("DecapsulationKey(..)")
    }
}

impl core::fmt::Debug for EncapsulationKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("EncapsulationKey(..)")
    }
}

impl core::fmt::Debug for ExpandedEncapsulationKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ExpandedEncapsulationKey(..)")
    }
}
