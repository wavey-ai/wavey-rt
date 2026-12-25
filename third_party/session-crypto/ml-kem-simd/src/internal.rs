//! For tests with known answers, and not for applications: "the interfaces for these
//! functions should not be made available to applications other than for testing purposes"
//! (FIPS 203, section 3.3). The documentation does not show it, and what is here may
//! change at any time.
//!
//! **Whoever knows or guesses `m` has the shared secret**, and so does whoever sees two
//! ciphertexts for the same `m` and has the key of one of them.
//! [`EncapsulationKey::encapsulate`] takes it from the operating system.

use crate::kem::{self, Public};
use crate::{DecapsulationKey, EncapsulationKey, ExpandedEncapsulationKey};
use crate::{CIPHERTEXT_LEN, SHARED_SECRET_LEN};

/// Which kernels this processor gets: "AVX-512", "AVX2", "NEON" or "portable".
#[must_use]
pub fn kernels() -> &'static str {
    crate::kernels()
}

/// `ML-KEM.Encaps_internal`.
pub fn encapsulate(
    key: &EncapsulationKey,
    m: &[u8; 32],
    ciphertext: &mut [u8; CIPHERTEXT_LEN],
    shared_secret: &mut [u8; SHARED_SECRET_LEN],
) {
    let mut public = Public::ZERO;
    key.expand_to(&mut public);
    crate::encapsulate(&public, m, ciphertext, shared_secret);
}

/// The same with a key that has been expanded.
pub fn encapsulate_expanded(
    key: &ExpandedEncapsulationKey,
    m: &[u8; 32],
    ciphertext: &mut [u8; CIPHERTEXT_LEN],
    shared_secret: &mut [u8; SHARED_SECRET_LEN],
) {
    crate::encapsulate(&key.public, m, ciphertext, shared_secret);
}

/// `ML-KEM.KeyGen_internal` after its first line, with `derived = ρ || σ`, which should be
/// `G(d || k)`. With it a test can make keys with other secrets and the same matrix, on
/// which time does depend.
#[must_use]
pub fn key_from_derived(derived: &[u8; 64], z: &[u8; 32]) -> DecapsulationKey {
    DecapsulationKey::make(|room| kem::set_derived(derived, z, room))
}
