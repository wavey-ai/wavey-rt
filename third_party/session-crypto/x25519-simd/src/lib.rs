//! X25519 (RFC 7748): Diffie-Hellman on Curve25519. **Not audited.**
//!
//! ```
//! use x25519_simd::SecretKey;
//!
//! let (alice, alice_public) = SecretKey::generate().expect("random bytes");
//! let (bob, bob_public) = SecretKey::generate().expect("random bytes");
//! let (mut a, mut b) = ([0; 32], [0; 32]);
//! alice.shared_secret(&bob_public, &mut a).expect("not a point of low order");
//! bob.shared_secret(&alice_public, &mut b).expect("not a point of low order");
//! assert_eq!(a, b);
//! ```
//!
//! # What it does
//!
//! * [`public_key`] is X25519(k, 9). It does not use the ladder but a table of
//!   multiples of the base point, on the Edwards form of the curve: see `edwards.rs`.
//! * [`shared_secret`] is X25519(k, u), the Montgomery ladder. It returns
//!   [`AllZero`] if the result is all zeroes, which is when u is a point of low
//!   order, and RFC 7748 (section 6.1) says that a protocol may want to stop then.
//!   wavey-rt does.
//! * Both take any 32 bytes, as RFC 7748 says: the scalar is clamped, the highest bit
//!   of u is ignored, and a u of p or more stands for u - p. Neither ever fails
//!   otherwise.
//!
//! # How
//!
//! Which code runs is chosen when it is called, by what the processor has, for the
//! ladder and for the fixed base alike:
//!
//! | Processor | Arithmetic | Numbers |
//! |---|---|---|
//! | x86-64 with AVX-512 IFMA | four numbers side by side, 52-bit multiplications | `fives.rs` |
//! | x86-64 with AVX2 | four numbers side by side, 32-bit multiplications | `tens.rs` |
//! | all others | one number, 64-bit multiplications | `field.rs` |
//!
//! The inversion at the end is by division steps (`inverse.rs`). All of it is constant
//! time: no branch, address or division depends on a secret. In an optimised build no
//! secret is left on the stack or, on x86-64 and AArch64, in a register once a function
//! has returned, in the builds that were tested; on AArch64 that is Linux under qemu-user
//! and, before the changes of 25 December 2026, macOS on the Apple M4. What has been
//! checked, and how, is in the README.
//!
//! **An unoptimised build leaves secrets on the stack**, as the functions need many times
//! as much of it as is wiped: up to 682 KiB (`public_key` with AVX2), which overflows a
//! thread with a smaller stack. Cargo takes the profile from the workspace that is built,
//! not from this one, so whoever uses this crate and also runs debug builds should have
//! this in their own `Cargo.toml`, which avoids both:
//!
//! ```toml
//! [profile.dev.package.x25519-simd]
//! opt-level = 2
//! [profile.dev.package.secret-bytes]
//! opt-level = 2
//! ```

mod edwards;
mod field;
#[cfg(any(target_arch = "x86_64", test))]
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
mod fives;
#[cfg(any(target_arch = "x86_64", test))]
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
mod four;
mod inverse;
mod ladder;
#[cfg(any(target_arch = "x86_64", test))]
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
mod lanes;
#[cfg(test)]
mod ranges;
#[cfg(test)]
mod reference;
#[cfg(any(target_arch = "x86_64", test))]
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
mod tens;

use secret_bytes::{memcheck, wipe_registers, with_clean_stack, Mask, RandomError, Secret};

/// The length of keys and of the shared secret.
pub const LEN: usize = 32;

/// The shared secret is all zeroes: the public key of the other side is a point of
/// low order, which no honest party sends (RFC 7748, section 6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllZero;

impl core::fmt::Display for AllZero {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("the X25519 shared secret is all zeroes: the public key has a low order")
    }
}

impl std::error::Error for AllZero {}

/// How much of the stack is wiped after the work: more than it takes in an optimised
/// build, which is less than 4 KiB. `tests/residue.rs` finds out whether it is enough.
/// Without optimisation it is not: there a thread needs a stack of 682 KiB for
/// `public_key` with AVX2 and of 283 KiB for the AVX2 ladder (Zen 5, 25 December 2026).
const STACK: usize = 8192;

/// The scalar of RFC 7748, section 5: the lowest three bits cleared, the highest
/// cleared and the one below set.
#[inline(always)]
fn clamp(secret: &[u8; 32], scalar: &mut [u8; 32]) {
    *scalar = *secret;
    scalar[0] &= 248;
    scalar[31] &= 127;
    scalar[31] |= 64;
}

/// The public key of a secret key: X25519(secret, 9).
pub fn public_key(secret: &[u8; LEN], public: &mut [u8; LEN]) {
    kernel::public_key(kernel::Kernel::best(), secret, public);
}

/// The shared secret of a secret key and the public key of the other side:
/// X25519(secret, peer).
///
/// # Errors
///
/// [`AllZero`] if the shared secret is all zeroes; `shared` is that, then. Whether it
/// is depends on `peer` alone, not on the secret.
pub fn shared_secret(
    secret: &[u8; LEN],
    peer: &[u8; LEN],
    shared: &mut [u8; LEN],
) -> Result<(), AllZero> {
    kernel::shared_secret(kernel::Kernel::best(), secret, peer, shared)
}

/// A secret key, on the heap, wiped when it is dropped.
pub struct SecretKey(Box<Secret<[u8; LEN]>>);

impl SecretKey {
    /// A new secret key from the random bytes of the operating system, and its public
    /// key.
    ///
    /// # Errors
    ///
    /// If the operating system gives no random bytes.
    pub fn generate() -> Result<(Self, [u8; LEN]), RandomError> {
        let mut key = Box::new(Secret::<[u8; LEN]>::zeroed());
        secret_bytes::fill_random(&mut key[..])?;
        let mut public = [0; LEN];
        public_key(&key, &mut public);
        Ok((Self(key), public))
    }

    /// The secret key of these bytes, and its public key. The bytes stay where they
    /// are, for the caller to wipe.
    #[must_use]
    pub fn from_bytes(bytes: &[u8; LEN]) -> (Self, [u8; LEN]) {
        let mut key = Box::new(Secret::<[u8; LEN]>::zeroed());
        key.copy_from_slice(bytes);
        let mut public = [0; LEN];
        public_key(&key, &mut public);
        (Self(key), public)
    }

    /// See [`shared_secret`].
    ///
    /// # Errors
    ///
    /// [`AllZero`] if the shared secret is all zeroes.
    pub fn shared_secret(&self, peer: &[u8; LEN], shared: &mut [u8; LEN]) -> Result<(), AllZero> {
        shared_secret(&self.0, peer, shared)
    }
}

/// Does not say what it is.
impl core::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SecretKey(..)")
    }
}

/// For tests and measurements: the kernel of one's choice, for the ladder and for the
/// public key. Not part of the interface.
#[doc(hidden)]
pub mod kernel {
    use super::{
        clamp, edwards, field, ladder, memcheck, wipe_registers, with_clean_stack, AllZero, Mask,
        STACK,
    };

    /// One implementation of the arithmetic: of the ladder and of the fixed base.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Kernel {
        /// `field.rs`, everywhere.
        Scalar,
        /// `tens.rs`, x86-64 with AVX2.
        Avx2,
        /// `fives.rs`, x86-64 with AVX-512 IFMA.
        Ifma,
    }

    impl Kernel {
        /// Those that this processor can run.
        #[must_use]
        pub fn available() -> Vec<Self> {
            [Self::Ifma, Self::Avx2, Self::Scalar]
                .into_iter()
                .filter(|k| k.runs())
                .collect()
        }

        /// The fastest that this processor can run.
        #[must_use]
        pub fn best() -> Self {
            #[cfg(target_arch = "x86_64")]
            {
                if crate::lanes::ifma::Cpu::detect().is_some() {
                    return Self::Ifma;
                }
                if crate::lanes::avx2::Cpu::detect().is_some() {
                    return Self::Avx2;
                }
            }
            Self::Scalar
        }

        fn runs(self) -> bool {
            match self {
                Self::Scalar => true,
                #[cfg(target_arch = "x86_64")]
                Self::Avx2 => crate::lanes::avx2::Cpu::detect().is_some(),
                #[cfg(target_arch = "x86_64")]
                Self::Ifma => crate::lanes::ifma::Cpu::detect().is_some(),
                #[cfg(not(target_arch = "x86_64"))]
                _ => false,
            }
        }
    }

    /// [`crate::public_key`] with the arithmetic of `kernel`.
    ///
    /// # Panics
    ///
    /// If the processor cannot run it.
    pub fn public_key(kernel: Kernel, secret: &[u8; 32], public: &mut [u8; 32]) {
        with_clean_stack::<STACK, _>(|| {
            let mut scalar = [0; 32];
            clamp(secret, &mut scalar);
            let mut u = base_multiple(kernel, &scalar);
            field::bytes(&u, public);
            secret_bytes::wipe(&mut scalar);
            secret_bytes::wipe(&mut u);
        });
        wipe_registers();
        // It was made from the secret, and it is what is sent to everybody.
        memcheck::mark_public(public);
    }

    /// The u-coordinate of scalar·B, scalar clamped.
    #[inline(always)]
    fn base_multiple(kernel: Kernel, scalar: &[u8; 32]) -> [u64; 4] {
        match kernel {
            Kernel::Scalar => edwards::base_multiple(scalar),
            #[cfg(target_arch = "x86_64")]
            Kernel::Avx2 => {
                let cpu = crate::lanes::avx2::Cpu::detect().expect("AVX2");
                // SAFETY: `cpu` shows that the processor has AVX2.
                unsafe { base_multiple_avx2(cpu, scalar) }
            }
            #[cfg(target_arch = "x86_64")]
            Kernel::Ifma => {
                let cpu = crate::lanes::ifma::Cpu::detect().expect("AVX-512 IFMA");
                // SAFETY: `cpu` shows that the processor has what is enabled.
                unsafe { base_multiple_ifma(cpu, scalar) }
            }
            #[cfg(not(target_arch = "x86_64"))]
            _ => panic!("{kernel:?} is not for this processor"),
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    pub(crate) fn base_multiple_avx2(cpu: crate::lanes::avx2::Cpu, scalar: &[u8; 32]) -> [u64; 4] {
        use crate::{lanes::avx2::Avx2, tens::Tens};
        edwards::base_multiple_four(Tens::<Avx2>(cpu), scalar)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,avx512f,avx512vl,avx512ifma")]
    pub(crate) fn base_multiple_ifma(cpu: crate::lanes::ifma::Cpu, scalar: &[u8; 32]) -> [u64; 4] {
        use crate::{fives::Fives, lanes::ifma::Ifma};
        edwards::base_multiple_four(Fives::<Ifma>(cpu), scalar)
    }

    /// [`crate::shared_secret`] with the ladder `kernel`.
    ///
    /// # Errors
    ///
    /// [`AllZero`] if the shared secret is all zeroes.
    ///
    /// # Panics
    ///
    /// If the processor cannot run it.
    pub fn shared_secret(
        kernel: Kernel,
        secret: &[u8; 32],
        peer: &[u8; 32],
        shared: &mut [u8; 32],
    ) -> Result<(), AllZero> {
        let u = field::words(peer);
        // Not what the closure returns: a `bool` in a register can come with other bits of
        // the last calculation above it, and be put on the stack with them.
        let mut all_zero = false;
        with_clean_stack::<STACK, _>(|| {
            let mut scalar = [0; 32];
            clamp(secret, &mut scalar);
            let mut k = field::words(&scalar);
            let mut x = run(kernel, &k, &u);
            field::bytes(&x, shared);
            secret_bytes::wipe(&mut scalar);
            secret_bytes::wipe(&mut k);
            secret_bytes::wipe(&mut x);
            // All zero or not depends on `peer` alone, so the answer is public. The scalar
            // is 8·m with 2^251 <= m < 2^252. The point with this u is on the curve or on
            // its twist, and is the sum of one whose order divides 8, which 8·m makes
            // vanish, and one whose order is 1 or a prime: about 2^252 + 2^124 on the
            // curve and 2^253 - 2^125 on the twist (D. J. Bernstein, "Curve25519: new
            // Diffie-Hellman speed records", PKC 2006, section 3). Both primes are above
            // m, so that 8·m makes the second vanish only if it is the neutral point
            // already. The result is zero exactly when the order of the peer's point is
            // 1, 2, 4 or 8. See the tests in `ladder.rs`.
            all_zero = Mask::all_zero(shared).declassify();
        });
        wipe_registers();
        if all_zero {
            return Err(AllZero);
        }
        Ok(())
    }

    /// The ladder by itself. The scalar need not be clamped.
    #[inline(always)]
    pub(crate) fn run(kernel: Kernel, k: &[u64; 4], u: &[u64; 4]) -> [u64; 4] {
        match kernel {
            Kernel::Scalar => ladder::scalar(k, u),
            #[cfg(target_arch = "x86_64")]
            Kernel::Avx2 => {
                let cpu = crate::lanes::avx2::Cpu::detect().expect("AVX2");
                // SAFETY: `cpu` shows that the processor has AVX2.
                unsafe { avx2(cpu, k, u) }
            }
            #[cfg(target_arch = "x86_64")]
            Kernel::Ifma => {
                let cpu = crate::lanes::ifma::Cpu::detect().expect("AVX-512 IFMA");
                // SAFETY: `cpu` shows that the processor has what is enabled.
                unsafe { ifma(cpu, k, u) }
            }
            #[cfg(not(target_arch = "x86_64"))]
            _ => panic!("{kernel:?} is not for this processor"),
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn avx2(cpu: crate::lanes::avx2::Cpu, k: &[u64; 4], u: &[u64; 4]) -> [u64; 4] {
        use crate::{lanes::avx2::Avx2, tens::Tens};
        ladder::four(Tens::<Avx2>(cpu), k, u)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,avx512f,avx512vl,avx512ifma")]
    fn ifma(cpu: crate::lanes::ifma::Cpu, k: &[u64; 4], u: &[u64; 4]) -> [u64; 4] {
        use crate::{fives::Fives, lanes::ifma::Ifma};
        ladder::four(Fives::<Ifma>(cpu), k, u)
    }
}
