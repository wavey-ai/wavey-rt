//! `N` inputs of equal length at once.

use crate::permutation::{copying, permuting};
use crate::{State, SHA3, SHA3_256_RATE, SHA3_512_RATE, SHAKE, SHAKE128_RATE, SHAKE256_RATE};

/// Absorbs `N` messages, each `first` and then its own of `last`, with the
/// padding, and leaves the states before the permutation that gives output.
/// `zero` says that the states are all zeroes already.
///
/// For use inside [`permuting`], or inside [`copying`] if the messages do not fill a
/// block. That is why the arrays are not taken by value: they would be in this
/// function's frame, and the larger they are, the further down the kernels' frames.
#[inline]
fn absorb_here<const RATE: usize, const N: usize>(
    state: &mut State<N>,
    zero: bool,
    first: &[&[u8]; N],
    last: &[&[u8]; N],
    domain: u8,
) {
    let (first_len, last_len) = (first[0].len(), last[0].len());
    if !zero {
        state.clear();
    }
    let mut used = 0;
    for (parts, len) in [(first, first_len), (last, last_len)] {
        let mut done = 0;
        while len - done >= RATE - used {
            let end = done + RATE - used;
            for (j, part) in parts.iter().enumerate() {
                state.xor_here(j, used, &part[done..end]);
            }
            state.permute_here();
            (done, used) = (end, 0);
        }
        for (j, part) in parts.iter().enumerate() {
            state.xor_here(j, used, &part[done..len]);
        }
        used += len - done;
    }
    for j in 0..N {
        state.pad::<RATE>(j, used, domain);
    }
}

/// `N` streams of an extendable-output function that run in step:
/// [`Shake128Batch`] or [`Shake256Batch`].
///
/// `N` is how many are needed, from 1: 3 entries of a matrix are a batch of 3, 7
/// polynomials of noise one of 7. Up to about 8 a batch gets better the larger it
/// is; more is no better than two batches, and takes 200 bytes each.
///
/// The lengths of the input and of the output are the same for all streams, and
/// part of the types.
pub struct XofBatch<const RATE: usize, const N: usize> {
    state: State<N>,
    /// Bytes of the current block that have been read; the rate if there is no
    /// block yet, and `usize::MAX` if the streams have not been started, and the
    /// states are all zeroes.
    used: usize,
}

/// SHAKE128 of `N` inputs.
pub type Shake128Batch<const N: usize> = XofBatch<SHAKE128_RATE, N>;
/// SHAKE256 of `N` inputs.
pub type Shake256Batch<const N: usize> = XofBatch<SHAKE256_RATE, N>;

impl<const RATE: usize, const N: usize> XofBatch<RATE, N> {
    /// Bytes of output, of each stream, for each permutation. Squeezing whole
    /// blocks is cheapest.
    pub const RATE: usize = RATE;

    /// Streams that have not been started.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        const { assert!(RATE == SHAKE128_RATE || RATE == SHAKE256_RATE) };
        Self {
            state: State::new(),
            used: usize::MAX,
        }
    }

    /// Starts anew: stream `j` is the output for `inputs[j]`.
    #[inline]
    pub fn start<const L: usize>(&mut self, inputs: [&[u8; L]; N]) {
        self.absorb(&inputs.map(|i| &i[..]), &[&[]; N]);
    }

    /// Starts anew: stream `j` is the output for `seed` followed by `last[j]`. The
    /// seed is read once, and there are no copies of it to be wiped.
    #[inline]
    pub fn start_seeded<const L: usize, const T: usize>(
        &mut self,
        seed: &[u8; L],
        last: &[[u8; T]; N],
    ) {
        self.absorb(&[seed; N], &last.each_ref().map(|l| &l[..]));
    }

    #[inline]
    fn absorb(&mut self, first: &[&[u8]; N], last: &[&[u8]; N]) {
        if first[0].len() + last[0].len() < RATE {
            copying::<N, _>(|| self.absorb_here(first, last));
        } else {
            permuting::<N, _>(|| self.absorb_here(first, last));
        }
    }

    /// Starts anew, for use inside [`permuting`] or [`copying`].
    #[inline]
    fn absorb_here(&mut self, first: &[&[u8]; N], last: &[&[u8]; N]) {
        let zero = self.used == usize::MAX;
        absorb_here::<RATE, N>(&mut self.state, zero, first, last, SHAKE);
        self.used = RATE;
    }

    /// The next `M` bytes of each stream. The output does not depend on how it is
    /// divided.
    ///
    /// For `out: [[u8; M]; N]`, pass `out.each_mut()`.
    ///
    /// # Panics
    ///
    /// If the streams have not been started.
    #[inline]
    pub fn squeeze<const M: usize>(&mut self, mut out: [&mut [u8; M]; N]) {
        assert!(self.used <= RATE, "squeeze before start");
        if M <= RATE - self.used {
            copying::<N, _>(|| self.squeeze_here(&mut out));
        } else {
            permuting::<N, _>(|| self.squeeze_here(&mut out));
        }
    }

    /// The same, for use inside [`permuting`], or inside [`copying`] if the output does
    /// not need another block. As for [`absorb_here`], the array stays outside.
    ///
    /// Word by word for two to eight states and more than 64 bytes a call, state by state
    /// for the rest. Each is a function of its own: with both ways in one, the compiler
    /// made slower code of the way that was not meant as well (32 states, 8 bytes a call:
    /// 1.66 times the cycles).
    #[inline]
    fn squeeze_here<const M: usize>(&mut self, out: &mut [&mut [u8; M]; N]) {
        if const { 1 < N && N <= 8 && M > 64 } {
            self.squeeze_by::<true, M>(out);
        } else {
            self.squeeze_by::<false, M>(out);
        }
    }

    /// [`squeeze_here`](Self::squeeze_here), with whole words copied `BY_WORD`, that
    /// word of all states at a time as they lie next to each other, or state by state.
    #[inline]
    fn squeeze_by<const BY_WORD: bool, const M: usize>(&mut self, out: &mut [&mut [u8; M]; N]) {
        let mut done = 0;
        while done < M {
            if self.used == RATE {
                self.state.permute_here();
                self.used = 0;
            }
            let len = (M - done).min(RATE - self.used);
            if self.used % 8 == 0 && len % 8 == 0 {
                // Whole words, as they mostly are: without what `read` does for the
                // bytes of a word.
                let first = self.used / 8;
                let words = &self.state.words()[first..first + len / 8];
                if BY_WORD {
                    // State by state, a build for a processor with AVX-512 gathers the
                    // words of a state. This way took 0.79 to 1.03 times the cycles of
                    // the other on Zen 5, for calls of 72 bytes to 8 kB from two to
                    // eight states; but up to 1.75 times for calls of 16, 32 and 64
                    // bytes, waiting for loads (why is not known), 1.4 times for thirty
                    // states, and the frame would grow with `N`.
                    let mut outs = out
                        .each_mut()
                        .map(|out| out[done..done + len].as_chunks_mut::<8>().0);
                    for (k, word) in words.iter().enumerate() {
                        for (out, word) in outs.iter_mut().zip(word) {
                            out[k] = word.to_le_bytes();
                        }
                    }
                } else {
                    for (j, out) in out.iter_mut().enumerate() {
                        let (out, _) = out[done..done + len].as_chunks_mut::<8>();
                        for (out, word) in out.iter_mut().zip(words) {
                            *out = word[j].to_le_bytes();
                        }
                    }
                }
            } else {
                for (j, out) in out.iter_mut().enumerate() {
                    self.state
                        .read_here(j, self.used, &mut out[done..done + len]);
                }
            }
            self.used += len;
            done += len;
        }
    }
}

impl<const RATE: usize, const N: usize> Default for XofBatch<RATE, N> {
    fn default() -> Self {
        Self::new()
    }
}

/// Does not say what was absorbed.
impl<const RATE: usize, const N: usize> core::fmt::Debug for XofBatch<RATE, N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "XofBatch<{RATE}, {N}>(..)")
    }
}

#[inline]
fn hash<const RATE: usize, const N: usize, const L: usize, const LEN: usize>(
    inputs: [&[u8; L]; N],
    mut out: [&mut [u8; LEN]; N],
) {
    let mut state = State::<N>::new();
    let (inputs, nothing) = (inputs.map(|i| &i[..]), [&[][..]; N]);
    permuting::<N, _>(|| {
        absorb_here::<RATE, N>(&mut state, true, &inputs, &nothing, SHA3);
        state.permute_here();
        for (j, out) in out.iter_mut().enumerate() {
            state.read_here(j, 0, *out);
        }
    });
}

#[inline]
fn xof<const RATE: usize, const N: usize, const L: usize, const M: usize>(
    inputs: [&[u8; L]; N],
    mut out: [&mut [u8; M]; N],
) {
    let mut streams = XofBatch::<RATE, N>::new();
    let (inputs, nothing) = (inputs.map(|i| &i[..]), [&[][..]; N]);
    permuting::<N, _>(|| {
        streams.absorb_here(&inputs, &nothing);
        streams.squeeze_here(&mut out);
    });
}

/// SHA3-256 of each input.
pub fn sha3_256_batch<const N: usize, const L: usize>(
    inputs: [&[u8; L]; N],
    out: [&mut [u8; 32]; N],
) {
    hash::<SHA3_256_RATE, N, L, 32>(inputs, out);
}

/// SHA3-512 of each input.
pub fn sha3_512_batch<const N: usize, const L: usize>(
    inputs: [&[u8; L]; N],
    out: [&mut [u8; 64]; N],
) {
    hash::<SHA3_512_RATE, N, L, 64>(inputs, out);
}

/// The first `M` bytes of SHAKE128 of each input.
pub fn shake128_batch<const N: usize, const L: usize, const M: usize>(
    inputs: [&[u8; L]; N],
    out: [&mut [u8; M]; N],
) {
    xof::<SHAKE128_RATE, N, L, M>(inputs, out);
}

/// The first `M` bytes of SHAKE256 of each input.
pub fn shake256_batch<const N: usize, const L: usize, const M: usize>(
    inputs: [&[u8; L]; N],
    out: [&mut [u8; M]; N],
) {
    xof::<SHAKE256_RATE, N, L, M>(inputs, out);
}
