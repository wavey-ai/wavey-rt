//! Private keys and signatures (FIPS 204, Algorithms 1, 2, 6 and 7).

use crate::encode::{pack, pack_hint, pack_short, pack_simply, unpack_short};
use crate::ring::{
    add, add_product, any_reaches, canonical, high_bits, low_bits, make_hint, ntt, ntt_back,
    power2round, subtract, Poly, D, GAMMA2, N,
};
use crate::sample::{expand_a, expand_mask, expand_s, sample_in_ball};
use crate::{
    message_hash, Error, VerifyingKey, BETA, CHALLENGE_LEN, EXPANDED_KEY_LEN, GAMMA1, K, L, OMEGA,
    PUBLIC_KEY_LEN, SEED_LEN, SIGNATURE_LEN,
};
use keccak_simd::shake256;
use secret_bytes::memcheck::mark_public;
use secret_bytes::{fill_random, wipe_registers, with_clean_stack, Mask, RandomError, Secret};

/// What is wiped of the stack after each function that handles secrets, in bytes:
/// more than any of them uses, says `tests/residue.rs`, for the build that it runs in.
///
/// On x86-64, 36 kB were enough in twelve builds: `opt-level` 1, 2, 3, s and z, with LTO
/// and without, with AVX-512, and with Rust 1.92. Without optimisation nothing like it
/// is: such a build leaves words on the stack that depend on secrets.
const STACK: usize = 48 * 1024;

/// Runs `f`, then overwrites what it has left on the stack and in the registers. It
/// returns no secret, and no `bool` or short number that was made from one: that would
/// come in a register with whatever is above it.
#[inline(always)]
fn cleanly<R>(f: impl FnOnce() -> R) -> R {
    let result = with_clean_stack::<STACK, _>(f);
    wipe_registers();
    result
}

/// How often signing is tried (Appendix C, Table 3).
const MAX_ATTEMPTS: usize = 814;

/// The largest number that `t0` may have.
const T0_MAX: i32 = 1 << (D - 1);

/// A private key, and its public one. Wiped when dropped; it says nothing when
/// printed, and there is no way to copy it but [`SigningKey::write_expanded`].
///
/// To keep a key, keep the seed that it is made from.
pub struct SigningKey {
    private: Box<Private>,
    public: VerifyingKey,
}

/// The polynomials as transforms, once the key is complete.
struct Private {
    /// `K` in the standard.
    seed: Secret<[u8; 32]>,
    s1: Secret<[Poly; L]>,
    s2: Secret<[Poly; K]>,
    /// Not a secret for the standard, which says that signatures give it away; it
    /// is handled as if it was one.
    t0: Secret<[Poly; K]>,
}

/// What an attempt to sign works with, which would give away the key.
struct Work {
    y: Secret<[Poly; L]>,
    z: Secret<[Poly; L]>,
    w: Secret<[Poly; K]>,
    high_bits: Secret<[u8; K * 128]>,
    challenge: Secret<[u8; CHALLENGE_LEN]>,
    c: Secret<Poly>,
    product: Secret<Poly>,
    rounded: Secret<Poly>,
    hint: Secret<[Poly; K]>,
}

impl SigningKey {
    /// A new key, from random bytes of the operating system.
    ///
    /// To be able to make it again, draw a seed with
    /// `secret_bytes::fill_random` instead, keep it, and use
    /// [`SigningKey::from_seed`].
    pub fn generate() -> Result<Self, RandomError> {
        Self::generate_with(fill_random)
    }

    /// Where the random bytes come from is an argument, so that a test can say what is
    /// asked for: a key that is made from too few of them looks like any other.
    fn generate_with<E>(fill: impl FnOnce(&mut [u8]) -> Result<(), E>) -> Result<Self, E> {
        let mut seed = Secret::<[u8; SEED_LEN]>::zeroed();
        fill(&mut *seed)?;
        Ok(Self::from_seed(&seed))
    }

    /// The key that the standard makes from this seed, `xi` (Algorithm 6).
    #[must_use]
    pub fn from_seed(seed: &[u8; SEED_LEN]) -> Self {
        cleanly(|| {
            let mut bytes = Secret::<[u8; 128]>::zeroed();
            shake256(&[seed, &[K as u8, L as u8]], &mut *bytes);
            let (rho, bytes) = bytes.split_first_chunk().expect("32 of 128");
            let (rho_prime, key_seed) = bytes.split_first_chunk().expect("64 of 96");
            let mut key = Self::empty();
            key.private.seed.copy_from_slice(key_seed);
            expand_s(rho_prime, &mut key.private.s1, &mut key.private.s2);
            key.complete(rho);
            key
        })
    }

    /// The key with these bytes, in the standard's expanded form (Algorithm 25), if
    /// it is one.
    ///
    /// The standard says to read only what comes from a trusted source. Here
    /// everything is checked that can be: the private polynomials are as short as
    /// they should be, and the rest is what follows from them and `rho`; only `K`
    /// can be anything.
    pub fn from_expanded(bytes: &[u8; EXPANDED_KEY_LEN]) -> Result<Self, Error> {
        cleanly(|| {
            let (rho, rest) = bytes.split_first_chunk().expect("a key is longer");
            let (key_seed, rest) = rest.split_at(32);
            let (_hash, rest) = rest.split_at(64);
            let (s1, rest) = rest.split_at(L * 128);
            let (s2, _t0) = rest.split_at(K * 128);
            let mut key = Self::empty();
            key.private.seed.copy_from_slice(key_seed);
            let mut fine = Mask::YES;
            for (s, bytes) in key.private.s1.iter_mut().zip(s1.as_chunks::<128>().0) {
                fine = fine & unpack_short(bytes, s);
            }
            for (s, bytes) in key.private.s2.iter_mut().zip(s2.as_chunks::<128>().0) {
                fine = fine & unpack_short(bytes, s);
            }
            key.complete(rho);
            let mut again = Box::new(Secret::zeroed());
            key.encode(&mut again);
            fine = fine & Mask::equal_bytes(&**again, bytes);
            // That something is not a key is no secret of a key.
            if fine.declassify() {
                Ok(key)
            } else {
                Err(Error::InvalidKey)
            }
        })
    }

    /// Writes the key in the standard's expanded form (Algorithm 24). The caller has
    /// to wipe it.
    pub fn write_expanded(&self, out: &mut [u8; EXPANDED_KEY_LEN]) {
        cleanly(|| self.encode(out));
    }

    /// `skEncode` (Algorithm 24). The stack is for the caller to wipe.
    fn encode(&self, out: &mut [u8; EXPANDED_KEY_LEN]) {
        let (rho, rest) = out.split_at_mut(32);
        let (key_seed, rest) = rest.split_at_mut(32);
        let (hash, rest) = rest.split_at_mut(64);
        let (short, t0) = rest.split_at_mut((L + K) * 128);
        rho.copy_from_slice(&self.public.as_bytes()[..32]);
        key_seed.copy_from_slice(&*self.private.seed);
        hash.copy_from_slice(self.public.hash());
        let mut a = Secret::zeroed();
        let polys = self.private.s1.iter().chain(&*self.private.s2);
        for (transform, out) in polys.zip(short.as_chunks_mut::<128>().0) {
            back(transform, &mut a);
            pack_short(&a, out);
        }
        for (transform, out) in self.private.t0.iter().zip(t0.as_chunks_mut::<416>().0) {
            back(transform, &mut a);
            pack::<13>(&a, T0_MAX, out);
        }
    }

    /// The public key.
    #[must_use]
    pub fn verifying_key(&self) -> &VerifyingKey {
        &self.public
    }

    /// Signs a message for a context: a fixed name for what the signature is used
    /// for, of up to 255 bytes. With random bytes of the operating system, and an
    /// error if there are none.
    pub fn sign(&self, message: &[u8], context: &[u8]) -> Result<[u8; SIGNATURE_LEN], Error> {
        self.sign_hedged(fill_random, message, context)
    }

    /// As [`Self::generate_with`].
    fn sign_hedged<E>(
        &self,
        fill: impl FnOnce(&mut [u8]) -> Result<(), E>,
        message: &[u8],
        context: &[u8],
    ) -> Result<[u8; SIGNATURE_LEN], Error>
    where
        Error: From<E>,
    {
        let mut randomness = Secret::<[u8; 32]>::zeroed();
        fill(&mut *randomness)?;
        self.sign_with_randomness(message, context, &randomness)
    }

    /// The same without random bytes: always the same signature for a message and a
    /// context. Prefer [`SigningKey::sign`].
    pub fn sign_deterministic(
        &self,
        message: &[u8],
        context: &[u8],
    ) -> Result<[u8; SIGNATURE_LEN], Error> {
        self.sign_with_randomness(message, context, &[0; 32])
    }

    /// The same with the caller's random bytes, `rnd` in the standard. For tests,
    /// and for who has a better source. Bad ones make it as good as
    /// [`SigningKey::sign_deterministic`], and no worse.
    pub fn sign_with_randomness(
        &self,
        message: &[u8],
        context: &[u8],
        randomness: &[u8; 32],
    ) -> Result<[u8; SIGNATURE_LEN], Error> {
        let mut mu = [0; 64];
        message_hash(self.public.hash(), message, context, &mut mu)?;
        self.sign_hash(&mu, randomness)
    }

    /// `ML-DSA.Sign_internal` (Algorithm 7) from line 7 on.
    pub(crate) fn sign_hash(
        &self,
        mu: &[u8; 64],
        randomness: &[u8; 32],
    ) -> Result<[u8; SIGNATURE_LEN], Error> {
        let mut signature = [0; SIGNATURE_LEN];
        let mut done = false;
        cleanly(|| {
            let mut rho = Secret::<[u8; 64]>::zeroed();
            shake256(&[&*self.private.seed, randomness, mu], &mut *rho);
            let mut work = Work {
                y: Secret::zeroed(),
                z: Secret::zeroed(),
                w: Secret::zeroed(),
                high_bits: Secret::zeroed(),
                challenge: Secret::zeroed(),
                c: Secret::zeroed(),
                product: Secret::zeroed(),
                rounded: Secret::zeroed(),
                hint: Secret::zeroed(),
            };
            done = (0..MAX_ATTEMPTS)
                .any(|i| self.attempt(mu, &rho, (i * L) as u16, &mut work, &mut signature));
        });
        if done {
            Ok(signature)
        } else {
            Err(Error::TooManyAttempts)
        }
    }

    /// Lines 11 to 33: writes to `signature` if the attempt succeeds, and only then.
    fn attempt(
        &self,
        mu: &[u8; 64],
        rho: &[u8; 64],
        kappa: u16,
        work: &mut Work,
        signature: &mut [u8; SIGNATURE_LEN],
    ) -> bool {
        let private = &*self.private;

        // Lines 11 to 13: w = A * y.
        expand_mask(rho, kappa, &mut work.y);
        work.z.copy_from_slice(&*work.y);
        work.z.iter_mut().for_each(ntt);
        let rows = self.public.matrix().iter().zip(&mut *work.w);
        for ((row, w), out) in rows.zip(work.high_bits.as_chunks_mut::<128>().0) {
            w.fill(0);
            for (a, y) in row.iter().zip(&*work.z) {
                add_product(w, y, a);
            }
            ntt_back(w);
            canonical(w);
            high_bits(w, &mut work.rounded);
            pack_simply::<4>(&work.rounded, out);
        }

        // Lines 15 to 17.
        shake256(&[mu, &*work.high_bits], &mut *work.challenge);
        // The challenge of the attempt that succeeds is in the signature. That of one
        // that fails is not, but it says nothing of the key: it is a hash of w1, which
        // nobody can guess, so it is as good as random; whether the attempt fails does
        // not depend on the key either, whatever the challenge; and why it failed can
        // only be computed with z or w, which stay secret.
        mark_public(&mut *work.challenge);
        sample_in_ball(&work.challenge, &mut work.c);
        ntt(&mut work.c);

        // Lines 18 to 23. All coefficients are looked at, and only whether any of them
        // is too large is made public: for that there is the loop.
        let mut too_large = Mask::NO;
        for ((z, y), s1) in work.z.iter_mut().zip(&*work.y).zip(&*private.s1) {
            multiply_back(&work.c, s1, &mut work.product);
            *z = *y;
            // The product is at most beta, so that this is not reduced.
            add(z, &work.product);
            too_large = too_large | any_reaches(z, GAMMA1 - BETA);
        }
        for (w, s2) in work.w.iter_mut().zip(&*private.s2) {
            multiply_back(&work.c, s2, &mut work.product);
            subtract(w, &work.product);
            canonical(w);
            low_bits(w, &mut work.rounded);
            too_large = too_large | any_reaches(&work.rounded, GAMMA2 - BETA);
        }
        if too_large.declassify() {
            return false;
        }

        // Lines 25 to 28. From here on it is about t0, which is not secret, and w1.
        let mut ones = 0;
        for ((w, t0), hint) in work.w.iter().zip(&*private.t0).zip(&mut *work.hint) {
            multiply_back(&work.c, t0, &mut work.product);
            too_large = too_large | any_reaches(&work.product, GAMMA2);
            add(&mut work.product, w);
            canonical(&mut work.product);
            ones += make_hint(&work.product, w, hint);
        }
        too_large = too_large | Mask::less(OMEGA as u64, ones as u64);
        if too_large.declassify() {
            return false;
        }

        // Line 33 (Algorithm 26). These are the signature.
        mark_public(&mut *work.z);
        mark_public(&mut *work.hint);
        let (challenge, rest) = signature.split_at_mut(CHALLENGE_LEN);
        let (response, hint) = rest.split_at_mut(L * 640);
        challenge.copy_from_slice(&*work.challenge);
        for (z, out) in work.z.iter().zip(response.as_chunks_mut::<640>().0) {
            pack::<20>(z, GAMMA1, out);
        }
        pack_hint(&work.hint, hint.try_into().expect("the rest is the hint"));
        true
    }

    fn empty() -> Self {
        Self {
            private: Box::new(Private {
                seed: Secret::zeroed(),
                s1: Secret::zeroed(),
                s2: Secret::zeroed(),
                t0: Secret::zeroed(),
            }),
            public: VerifyingKey::empty(),
        }
    }

    /// Algorithm 6 from line 3 on, but for line 4: the coefficients of `s1` and `s2`
    /// are there.
    fn complete(&mut self, rho: &[u8; 32]) {
        let Private { s1, s2, t0, .. } = &mut *self.private;
        let mut public = [0; PUBLIC_KEY_LEN];
        let (rho_out, t1_out) = public.split_at_mut(32);
        rho_out.copy_from_slice(rho);
        // The public key begins with it.
        mark_public(rho_out);
        let rho = (&*rho_out).try_into().expect("that is how it was split");
        expand_a(rho, self.public.matrix_mut());

        s1.iter_mut().for_each(ntt);
        let (mut t, mut t1) = (Secret::<Poly>::zeroed(), [0; N]);
        let rows = self
            .public
            .matrix()
            .iter()
            .zip(t1_out.as_chunks_mut::<320>().0);
        for (((row, out), s2), t0) in rows.zip(&mut **s2).zip(&mut **t0) {
            t.fill(0);
            for (a, s1) in row.iter().zip(&**s1) {
                add_product(&mut t, s1, a);
            }
            ntt_back(&mut t);
            add(&mut t, s2);
            canonical(&mut t);
            power2round(&t, &mut t1, t0);
            // This is the public key.
            mark_public(&mut t1);
            pack_simply::<10>(&t1, out);
            ntt(s2);
            ntt(t0);
        }
        self.public.complete(&public);
    }
}

/// The product of two polynomials, given their transforms. If the coefficients of
/// the product are small, these are they; else something congruent.
fn multiply_back(a: &Poly, b: &Poly, product: &mut Poly) {
    product.fill(0);
    add_product(product, a, b);
    ntt_back(product);
}

/// The polynomial of a transform: the product with 1, of which the transform is all
/// ones.
fn back(transform: &Poly, a: &mut Poly) {
    multiply_back(transform, &[1; N], a);
}

/// Does not say which.
impl core::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SigningKey(ML-DSA-65, ..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source that gives known bytes, once, and says how many were asked for.
    fn known(asked: &mut usize) -> impl FnOnce(&mut [u8]) -> Result<(), Error> + '_ {
        |bytes| {
            *asked = bytes.len();
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = i as u8 + 1;
            }
            Ok(())
        }
    }

    /// All 32 bytes, and what they are goes into the key and into the signature: no
    /// vector would notice if it was fewer.
    #[test]
    fn all_of_the_random_bytes_are_used() {
        let bytes = core::array::from_fn(|i| i as u8 + 1);
        let mut asked = 0;
        let key = SigningKey::generate_with(known(&mut asked)).unwrap();
        assert_eq!(asked, 32);
        let expected = SigningKey::from_seed(&bytes);
        assert_eq!(key.verifying_key(), expected.verifying_key());

        asked = 0;
        let signature = key.sign_hedged(known(&mut asked), b"message", b"context");
        assert_eq!(asked, 32);
        let expected = key.sign_with_randomness(b"message", b"context", &bytes);
        assert_eq!(signature, expected);
    }

    #[test]
    fn without_random_bytes_there_is_an_error() {
        // Any error will do.
        let none = |_: &mut [u8]| Err(Error::InvalidKey);
        assert!(SigningKey::generate_with(none).is_err());
        let key = SigningKey::from_seed(&[1; SEED_LEN]);
        let signature = key.sign_hedged(none, b"message", b"context");
        assert_eq!(signature, Err(Error::InvalidKey));
    }
}
