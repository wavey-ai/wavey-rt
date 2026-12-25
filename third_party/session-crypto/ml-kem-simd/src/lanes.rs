//! The hashing of ML-KEM, several inputs at once.
//!
//! Most of the time goes into Keccak: 43 permutations for a key pair, 44 for an
//! encapsulation, and as many for a decapsulation if the matrix is not kept. Of
//! those, 9 are one long hash (of the encapsulation key, or of the ciphertext) in
//! which each block has to wait for the one before. While that runs in one lane,
//! the others can do the matrix and the noise, so that it costs next to nothing.
//!
//! [`run`] does that: it hands out free lanes to a queue of [`Job`]s, in order, and
//! one to the long hash whenever its next block is known. What it does when depends
//! on lengths and on the matrix, which are public.

use crate::simd::{Backend, Poly, BLOCK};
use keccak_simd::{State, SHA3_512_RATE, SHAKE128_RATE, SHAKE256_RATE};
use secret_bytes::Secret;

/// The last bytes of a message for SHA3 and for SHAKE: the bits that FIPS 202 adds,
/// and the first bit of the padding.
pub(crate) const SHA3: u8 = 0x06;
pub(crate) const SHAKE: u8 = 0x1F;

/// Blocks of the long hash: `H(ek)` has 1184 bytes and `J(z || c)` 1120, and both
/// SHA3-256 and SHAKE256 take 136 at a time.
pub(crate) const LONG_BLOCKS: usize = 9;
pub(crate) const LONG_RATE: usize = SHAKE256_RATE;

/// What one lane has to do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Job {
    /// Entry `i, j` of the matrix: algorithm 7 with `ρ || j || i`.
    Entry(usize, usize),
    /// Polynomial number `n` of the noise: `PRF_2(σ, n)`.
    Noise(usize),
    /// `G(m || h)`.
    Derive,
}

/// Where the inputs come from and the results go.
pub(crate) trait Plan {
    /// Block `i` of the long hash, in two parts of whole words, or `None` if it is
    /// not known yet. The last one is shorter than [`LONG_RATE`].
    fn block(&self, i: usize) -> Option<[&[u8]; 2]>;
    /// What the message of the job starts with, or `None` if it is not known yet.
    fn seed(&self, job: Job) -> Option<&[u8]>;
    /// Entry `i, j` of the matrix.
    fn entry(&mut self, i: usize, j: usize) -> &mut Poly;
    /// The job is done. `bytes` is the output, except for that of an `Entry`.
    fn done(&mut self, job: Job, bytes: &[u8; BLOCK]);
}

/// Lane `l`, which is all zeroes, absorbs the message of a job: one block with its
/// padding.
#[inline(always)]
fn start<const W: usize>(state: &mut State<W>, l: usize, job: Job, seed: &[u8]) {
    let (last, rate) = match job {
        Job::Entry(i, j) => ((j | i << 8) as u64 | u64::from(SHAKE) << 16, SHAKE128_RATE),
        Job::Noise(n) => (n as u64 | u64::from(SHAKE) << 8, SHAKE256_RATE),
        Job::Derive => (u64::from(SHA3), SHA3_512_RATE),
    };
    let words = state.words_mut();
    let seed = seed.as_chunks::<8>().0;
    for (w, s) in words.iter_mut().zip(seed) {
        w[l] = u64::from_le_bytes(*s);
    }
    words[seed.len()][l] = last;
    words[rate / 8 - 1][l] ^= 1 << 63;
}

/// Adds a block of the long hash to lane `l`.
#[inline(always)]
fn absorb<const W: usize>(state: &mut State<W>, l: usize, parts: [&[u8]; 2], domain: u8) {
    let words = state.words_mut();
    let mut k = 0;
    for part in parts {
        for bytes in part.as_chunks::<8>().0 {
            words[k][l] ^= u64::from_le_bytes(*bytes);
            k += 1;
        }
    }
    if 8 * k < LONG_RATE {
        words[k][l] ^= u64::from(domain);
        words[LONG_RATE / 8 - 1][l] ^= 1 << 63;
    }
}

#[inline(always)]
fn copy<const V: usize, const W: usize>(from: &State<V>, i: usize, to: &mut State<W>, l: usize) {
    for (to, from) in to.words_mut().iter_mut().zip(from.words()) {
        to[l] = from[i];
    }
}

/// Does the jobs and the long hash, `W` at a time, and writes the first 32 bytes of
/// the long hash to `digest`.
pub(crate) fn run<B: Backend, P: Plan, const W: usize>(
    b: B,
    plan: &mut P,
    queue: &[Job],
    domain: u8,
    digest: &mut [u8; 32],
) {
    let mut state = State::<W>::new();
    let mut bytes = Secret::<[[u8; BLOCK]; W]>::zeroed();
    // The jobs under way, with how many coefficients of an entry there are.
    let mut lanes = [None::<(Job, usize)>; W];
    let mut queue = queue.iter();
    // The long hash is in lane `home` of `state`, or in `alone`.
    let mut alone = State::<1>::new();
    let mut home = None;
    let mut blocks = 0;
    let mut is_new = true;
    loop {
        let block = if blocks < LONG_BLOCKS {
            plan.block(blocks)
        } else {
            None
        };
        // Its lane, or a free one, or none.
        let place = match block {
            Some(_) => home.or_else(|| lanes.iter().position(Option::is_none)),
            None => None,
        };
        if let (Some(l), None) = (home, place) {
            copy(&state, l, &mut alone, 0);
            home = None;
        }
        let mut is_busy = false;
        for (l, lane) in lanes.iter_mut().enumerate() {
            if lane.is_none() && place != Some(l) {
                let Some(job) = queue.as_slice().first() else {
                    continue;
                };
                let Some(seed) = plan.seed(*job) else {
                    continue;
                };
                if !is_new {
                    for w in state.words_mut() {
                        w[l] = 0;
                    }
                }
                start(&mut state, l, *job, seed);
                *lane = Some((*job, 0));
                queue.next();
            }
            is_busy |= lane.is_some();
        }
        if !is_busy {
            // The rest of the long hash, by itself.
            let Some(parts) = block else { break };
            if let Some(l) = home.take() {
                copy(&state, l, &mut alone, 0);
            }
            absorb(&mut alone, 0, parts, domain);
            alone.permute();
            blocks += 1;
            continue;
        }
        if let (Some(parts), Some(l)) = (block, place) {
            if home.is_none() {
                copy(&alone, 0, &mut state, l);
                home = place;
            }
            absorb(&mut state, l, parts, domain);
            blocks += 1;
        }
        state.permute();
        is_new = false;
        b.separate(state.words(), &mut bytes);
        // Not `zip`, which in a build for size divides to know how long it is.
        for (l, lane) in lanes.iter_mut().enumerate() {
            let Some((job, count)) = lane else { continue };
            let bytes = &bytes[l];
            if let Job::Entry(i, j) = *job {
                *count = b.sample(bytes, plan.entry(i, j), *count);
                if *count < 256 {
                    continue;
                }
            }
            plan.done(*job, bytes);
            *lane = None;
        }
    }
    debug_assert!(blocks == LONG_BLOCKS && queue.as_slice().is_empty());
    for (to, w) in digest.as_chunks_mut::<8>().0.iter_mut().zip(alone.words()) {
        *to = w[0].to_le_bytes();
    }
}

/// The outputs of `PRF_2(seed, n)` for `n` from 0 to 6, one after the other.
pub(crate) fn noise<B: Backend, const W: usize>(
    b: B,
    seed: &[u8; 32],
    mut each: impl FnMut(usize, &[u8; BLOCK]),
) {
    const { assert!(W >= 7) };
    let mut state = State::<W>::new();
    let mut bytes = Secret::<[[u8; BLOCK]; W]>::zeroed();
    for n in 0..7 {
        start(&mut state, n, Job::Noise(n), seed);
    }
    state.permute();
    b.separate(state.words(), &mut bytes);
    for (n, bytes) in bytes.iter().take(7).enumerate() {
        each(n, bytes);
    }
}
