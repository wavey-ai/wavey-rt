//! Public keys and verification (FIPS 204, Algorithms 3 and 8).

use crate::encode::{unpack, unpack_hint, unpack_simply};
use crate::ring::{
    add_product, any_reaches, canonical, ntt, ntt_back, subtract_product, use_hint, Poly, D, N,
};
use crate::sample::{expand_a, sample_in_ball};
use crate::{
    encode::pack_simply, message_hash, Error, BETA, CHALLENGE_LEN, GAMMA1, K, L, OMEGA,
    PUBLIC_KEY_LEN, SIGNATURE_LEN,
};
use keccak_simd::shake256;

/// A public key, with what verification needs: about 40 kB, so that a key that is
/// used more than once is expanded only once. Keep the bytes of keys that are only
/// stored.
#[derive(Clone)]
pub struct VerifyingKey(Box<Expanded>);

#[derive(Clone)]
struct Expanded {
    bytes: [u8; PUBLIC_KEY_LEN],
    /// `tr`.
    hash: [u8; 64],
    /// These two are boxes, so that the stack does not have to hold all of a key before
    /// it goes to the heap: see `STACK` in `sign.rs`.
    matrix: Box<[[Poly; L]; K]>,
    /// The transform of `t1 * 2^d`.
    t1: Box<[Poly; K]>,
}

impl VerifyingKey {
    /// The key with these bytes. There are no others that would not be a key: every
    /// 10 bits are a coefficient of `t1`. Whether it is the right one is for the
    /// caller to know.
    #[must_use]
    pub fn from_bytes(bytes: &[u8; PUBLIC_KEY_LEN]) -> Self {
        let mut key = Self::empty();
        expand_a(seed(bytes), &mut key.0.matrix);
        key.complete(bytes);
        key
    }

    /// The bytes of the key, as the standard has them.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; PUBLIC_KEY_LEN] {
        &self.0.bytes
    }

    /// Whether this is a signature of the message, for this context, by the owner of
    /// the key. A signature of any other length than [`SIGNATURE_LEN`] is not, and
    /// neither is one for a context of more than 255 bytes.
    #[must_use]
    pub fn verify(&self, message: &[u8], signature: &[u8], context: &[u8]) -> bool {
        let mut mu = [0; 64];
        message_hash(self.hash(), message, context, &mut mu).is_ok()
            && self.verify_hash(&mu, signature)
    }

    /// To be filled: the matrix first, by who makes the key, then
    /// [`Self::complete`].
    pub(crate) fn empty() -> Self {
        Self(Box::new(Expanded {
            bytes: [0; PUBLIC_KEY_LEN],
            hash: [0; 64],
            matrix: vec![[[0; N]; L]; K].try_into().expect("K rows"),
            t1: vec![[0; N]; K].try_into().expect("K polynomials"),
        }))
    }

    pub(crate) fn matrix(&self) -> &[[Poly; L]; K] {
        &self.0.matrix
    }

    pub(crate) fn matrix_mut(&mut self) -> &mut [[Poly; L]; K] {
        &mut self.0.matrix
    }

    /// The hash of the key, `tr`.
    pub(crate) fn hash(&self) -> &[u8; 64] {
        &self.0.hash
    }

    /// Everything but the matrix, from the bytes (Algorithm 23).
    pub(crate) fn complete(&mut self, bytes: &[u8; PUBLIC_KEY_LEN]) {
        self.0.bytes = *bytes;
        shake256(&[bytes], &mut self.0.hash);
        for (t1, bytes) in self.0.t1.iter_mut().zip(bytes[32..].as_chunks::<320>().0) {
            unpack_simply::<10>(bytes, t1);
            // Below q still.
            *t1 = t1.map(|t| t << D);
            ntt(t1);
        }
    }

    /// `ML-DSA.Verify_internal` (Algorithm 8) from line 8 on. All of it is public.
    pub(crate) fn verify_hash(&self, mu: &[u8; 64], signature: &[u8]) -> bool {
        self.check(mu, signature).is_some()
    }

    fn check(&self, mu: &[u8; 64], signature: &[u8]) -> Option<()> {
        // sigDecode (Algorithm 27).
        let signature: &[u8; SIGNATURE_LEN] = signature.try_into().ok()?;
        let (challenge, rest) = signature.split_first_chunk::<CHALLENGE_LEN>()?;
        let (response, hint_bytes) = rest.split_last_chunk::<{ OMEGA + K }>()?;
        let mut hint = [[0; N]; K];
        unpack_hint(hint_bytes, &mut hint)?;
        let mut z = [[0; N]; L];
        for (z, bytes) in z.iter_mut().zip(response.as_chunks::<640>().0) {
            unpack::<20>(bytes, GAMMA1, z);
            // The first half of line 13 (RUSTSEC-2026-0077, RUSTSEC-2026-0586).
            if any_reaches(z, GAMMA1 - BETA).declassify() {
                return None;
            }
            ntt(z);
        }
        let mut c = [0; N];
        sample_in_ball(challenge, &mut c);
        ntt(&mut c);

        let mut high_bits = [0; K * 128];
        let rows = self.0.matrix.iter().zip(self.0.t1.iter()).zip(&hint);
        for (((row, t1), hint), out) in rows.zip(high_bits.as_chunks_mut::<128>().0) {
            // Lines 9 and 10. The factors: below q, below gamma1 + 8 * q, below
            // 9 * q; so six products, each below q, whoever made key and signature.
            let mut w = [0; N];
            for (a, z) in row.iter().zip(&z) {
                add_product(&mut w, z, a);
            }
            subtract_product(&mut w, t1, &c);
            ntt_back(&mut w);
            canonical(&mut w);
            use_hint(hint, &mut w);
            pack_simply::<4>(&w, out);
        }
        let mut expected = [0; CHALLENGE_LEN];
        shake256(&[mu, &high_bits], &mut expected);
        (expected == *challenge).then_some(())
    }
}

/// `rho`, from the bytes of a public key.
fn seed(bytes: &[u8; PUBLIC_KEY_LEN]) -> &[u8; 32] {
    bytes.first_chunk().expect("a key is longer")
}

impl TryFrom<&[u8]> for VerifyingKey {
    type Error = Error;

    /// [`Error::InvalidKey`] if the length is not [`PUBLIC_KEY_LEN`].
    fn try_from(bytes: &[u8]) -> Result<Self, Error> {
        let bytes = bytes.try_into().map_err(|_| Error::InvalidKey)?;
        Ok(Self::from_bytes(bytes))
    }
}

impl PartialEq for VerifyingKey {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for VerifyingKey {}

/// Not all of the bytes: `H(key)`, the first half of them.
impl core::fmt::Debug for VerifyingKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("VerifyingKey(ML-DSA-65, ")?;
        for b in &self.hash()[..8] {
            write!(f, "{b:02x}")?;
        }
        f.write_str("..)")
    }
}
