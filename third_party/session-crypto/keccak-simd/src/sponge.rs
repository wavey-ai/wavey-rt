//! One input: SHA3 and SHAKE (FIPS 202, 4 to 6).

use crate::permutation::{copying, permuting};
use crate::{State, SHA3, SHA3_256_RATE, SHA3_512_RATE, SHAKE, SHAKE128_RATE, SHAKE256_RATE};

/// A state, and how many bytes of its current block have been used.
struct Sponge<const RATE: usize> {
    state: State<1>,
    used: usize,
}

impl<const RATE: usize> Sponge<RATE> {
    #[inline]
    fn new() -> Self {
        Self {
            state: State::new(),
            used: 0,
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.state.clear();
        self.used = 0;
    }

    #[inline]
    fn absorb(&mut self, bytes: &[u8]) {
        if bytes.len() < RATE - self.used {
            copying::<1, _>(|| self.absorb_here(bytes));
        } else {
            permuting::<1, _>(|| self.absorb_here(bytes));
        }
    }

    /// The same, for use inside [`permuting`]. Leaves `used` below the rate.
    #[inline]
    fn absorb_here(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= RATE - self.used {
            let (block, rest) = bytes.split_at(RATE - self.used);
            self.state.xor_here(0, self.used, block);
            self.state.permute_here();
            self.used = 0;
            bytes = rest;
        }
        self.state.xor_here(0, self.used, bytes);
        self.used += bytes.len();
    }

    /// The end of the message. Leaves `used` at the rate: nothing to read yet.
    #[inline]
    fn finish(&mut self, domain: u8) {
        self.state.pad::<RATE>(0, self.used, domain);
        self.used = RATE;
    }

    #[inline]
    fn squeeze(&mut self, out: &mut [u8]) {
        if out.len() <= RATE - self.used {
            copying::<1, _>(|| self.squeeze_here(out));
        } else {
            permuting::<1, _>(|| self.squeeze_here(out));
        }
    }

    /// The same, for use inside [`permuting`].
    #[inline]
    fn squeeze_here(&mut self, mut out: &mut [u8]) {
        while !out.is_empty() {
            if self.used == RATE {
                self.state.permute_here();
                self.used = 0;
            }
            let len = out.len().min(RATE - self.used);
            let (now, rest) = out.split_at_mut(len);
            self.state.read_here(0, self.used, now);
            self.used += len;
            out = rest;
        }
    }
}

/// A hash function of FIPS 202 with a hash of `LEN` bytes: [`Sha3_256`] or
/// [`Sha3_512`].
pub struct Hash<const RATE: usize, const LEN: usize>(Sponge<RATE>);

/// SHA3-256.
pub type Sha3_256 = Hash<SHA3_256_RATE, 32>;
/// SHA3-512.
pub type Sha3_512 = Hash<SHA3_512_RATE, 64>;

impl<const RATE: usize, const LEN: usize> Hash<RATE, LEN> {
    /// Of nothing, yet.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        // The capacity is twice as long as the hash.
        const { assert!(RATE + 2 * LEN == 200) };
        Self(Sponge::new())
    }

    /// Goes on with the input.
    #[inline]
    pub fn absorb(&mut self, bytes: &[u8]) {
        self.0.absorb(bytes);
    }

    /// Writes the hash of all that was absorbed to `out`, and forgets it: the next
    /// input starts anew. Not by value, so that no copy of the state is made.
    #[inline]
    pub fn finish(&mut self, out: &mut [u8; LEN]) {
        self.0.finish(SHA3);
        self.0.squeeze(out);
        self.0.clear();
    }
}

impl<const RATE: usize, const LEN: usize> Default for Hash<RATE, LEN> {
    fn default() -> Self {
        Self::new()
    }
}

/// Does not say what was absorbed.
impl<const RATE: usize, const LEN: usize> core::fmt::Debug for Hash<RATE, LEN> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Hash<{RATE}, {LEN}>(..)")
    }
}

/// An extendable-output function of FIPS 202: [`Shake128`] or [`Shake256`].
///
/// First any number of [`absorb`](Self::absorb), then any number of
/// [`squeeze`](Self::squeeze): the output goes on where it had stopped, and does
/// not depend on how it is divided.
pub struct Xof<const RATE: usize> {
    sponge: Sponge<RATE>,
    squeezing: bool,
}

/// SHAKE128.
pub type Shake128 = Xof<SHAKE128_RATE>;
/// SHAKE256.
pub type Shake256 = Xof<SHAKE256_RATE>;

impl<const RATE: usize> Xof<RATE> {
    /// Bytes of output, or input, for each permutation.
    pub const RATE: usize = RATE;

    /// Of nothing, yet.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        const { assert!(RATE == SHAKE128_RATE || RATE == SHAKE256_RATE) };
        Self {
            sponge: Sponge::new(),
            squeezing: false,
        }
    }

    /// Goes on with the input.
    ///
    /// # Panics
    ///
    /// If there has been output already.
    #[inline]
    pub fn absorb(&mut self, bytes: &[u8]) {
        assert!(!self.squeezing, "absorb after squeeze");
        self.sponge.absorb(bytes);
    }

    /// The next bytes of the output. The first call ends the input.
    #[inline]
    pub fn squeeze(&mut self, out: &mut [u8]) {
        if !self.squeezing {
            self.sponge.finish(SHAKE);
            self.squeezing = true;
        }
        self.sponge.squeeze(out);
    }
}

impl<const RATE: usize> Default for Xof<RATE> {
    fn default() -> Self {
        Self::new()
    }
}

/// Does not say what was absorbed.
impl<const RATE: usize> core::fmt::Debug for Xof<RATE> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Xof<{RATE}>(..)")
    }
}

#[inline]
fn hash<const RATE: usize, const LEN: usize>(parts: &[&[u8]], out: &mut [u8; LEN]) {
    let mut hash = Hash::<RATE, LEN>::new();
    whole(&mut hash.0, parts, SHA3, out);
}

#[inline]
fn xof<const RATE: usize>(parts: &[&[u8]], out: &mut [u8]) {
    let mut xof = Xof::<RATE>::new();
    whole(&mut xof.sponge, parts, SHAKE, out);
}

/// Everything at once, with a new sponge.
#[inline]
fn whole<const RATE: usize>(
    sponge: &mut Sponge<RATE>,
    parts: &[&[u8]],
    domain: u8,
    out: &mut [u8],
) {
    permuting::<1, _>(|| {
        for part in parts {
            sponge.absorb_here(part);
        }
        sponge.finish(domain);
        sponge.squeeze_here(out);
    });
}

/// SHA3-256 of `parts`, one after the other.
pub fn sha3_256(parts: &[&[u8]], out: &mut [u8; 32]) {
    hash::<SHA3_256_RATE, 32>(parts, out);
}

/// SHA3-512 of `parts`, one after the other.
pub fn sha3_512(parts: &[&[u8]], out: &mut [u8; 64]) {
    hash::<SHA3_512_RATE, 64>(parts, out);
}

/// The first bytes, as many as `out` has, of SHAKE128 of `parts`, one after the
/// other.
pub fn shake128(parts: &[&[u8]], out: &mut [u8]) {
    xof::<SHAKE128_RATE>(parts, out);
}

/// The first bytes, as many as `out` has, of SHAKE256 of `parts`, one after the
/// other.
pub fn shake256(parts: &[&[u8]], out: &mut [u8]) {
    xof::<SHAKE256_RATE>(parts, out);
}
