//! KECCAK-p\[1600, 24\] (FIPS 202, 3.2 to 3.4) on `N` states at once.

#[cfg(test)]
use core::array::from_fn;
use secret_bytes::{wipe, with_clean_stack, Secret};

/// The rotation offsets of rho, by lane `x + 5y` (Algorithm 2).
pub(crate) const RHO: [u32; 25] = {
    let mut offsets = [0; 25];
    let (mut x, mut y, mut t) = (1, 0, 0);
    while t < 24 {
        offsets[x + 5 * y] = ((t + 1) * (t + 2) / 2 % 64) as u32;
        (x, y) = (y, (2 * x + 3 * y) % 5);
        t += 1;
    }
    offsets
};

/// Which lane pi moves to lane `x + 5y`: lane `(x + 3y) mod 5, x` (Algorithm 3).
pub(crate) const PI: [usize; 25] = {
    let mut from = [0; 25];
    let mut i = 0;
    while i < 25 {
        let (x, y) = (i % 5, i / 5);
        from[i] = (x + 3 * y) % 5 + 5 * x;
        i += 1;
    }
    from
};

/// How much of the stack is wiped after permutations of several states, or of one,
/// and after bytes were only copied into states or out of them.
///
/// Twenty-five words do not fit in the registers of every kernel, and what the
/// compiler keeps on the stack instead is as good as the state: any of it can be
/// computed back. The deepest kernel, for eight states with AVX-512, has a frame of
/// about 1.2 kB, and of 1.8 kB without LTO; above it is that of the function which
/// copies the bytes. That one must not grow with the number of states, which can be
/// any: what is as large as that, arrays of slices as well, stays with the caller,
/// and only references to it go into [`permuting`] and [`copying`]. The one exception
/// is for up to eight states: where they are squeezed word by word, the array of what
/// is left to write in each output is in that frame, 128 bytes at most.
///
/// That it is enough is for `tests/residue.rs` to say.
const STACK: usize = 4096;
const STACK_OF_ONE: usize = 2048;
const STACK_OF_COPYING: usize = 1024;
const STACK_OF_COPYING_ONE: usize = 256;
/// After copying for more than [`FEW`] states: twice as much in a build for processors with
/// AVX2 as in others.
///
/// The compiler unrolls the loops over the states, for up to 25 of them, and then keeps the
/// addresses for each in the frame, one by one or in vectors for gathers and scatters. Where
/// it may use AVX2 that was up to 1416 bytes for 2 to 64 states, and the seed lay below what
/// was wiped then: seven bytes of it stayed for five states with Rust 1.92 and for six with
/// the nightly (`opt-level` 2, `x86-64-v4`, 26 December 2026). Absorbing needed 740 bytes for
/// three states, and 200 more for each up to six. Without AVX2 1024 bytes were enough.
///
/// It costs 8 to 18 cycles for each time that a seed is copied into 5, 9 or 24 states
/// (Zen 5, EPYC 9845, 26 December 2026, medians of 40 runs, before and after: 157 and 175
/// for five, 339 and 357 for nine, 868 and 876 for 24 with the nightly for `x86-64-v4`; 190
/// and 203, 345 and 356, 840 and 853 with Rust 1.92 for the machine's own). With three
/// blocks of output for each of nine states that is less than 1%.
const STACK_OF_COPYING_MORE: usize = if cfg!(target_feature = "avx2") {
    2048
} else {
    STACK_OF_COPYING
};
const FEW: usize = 3;

/// Runs `f`, an operation with permutations of `N` states, all of it below the
/// caller's frame, and wipes what it needed of the stack: once, not after each
/// permutation.
#[inline(always)]
pub(crate) fn permuting<const N: usize, R>(f: impl FnOnce() -> R) -> R {
    if N == 1 {
        with_clean_stack::<STACK_OF_ONE, _>(f)
    } else {
        with_clean_stack::<STACK, _>(f)
    }
}

/// The same for an operation that only copies bytes into `N` states or out of them:
/// where registers run short, some of those bytes go over the stack too.
#[inline(always)]
pub(crate) fn copying<const N: usize, R>(f: impl FnOnce() -> R) -> R {
    if N == 1 {
        with_clean_stack::<STACK_OF_COPYING_ONE, _>(f)
    } else if N <= FEW {
        with_clean_stack::<STACK_OF_COPYING, _>(f)
    } else {
        with_clean_stack::<STACK_OF_COPYING_MORE, _>(f)
    }
}

/// The round constants of iota (Algorithms 5 and 6).
pub(crate) const ROUND_CONSTANTS: [u64; 24] = {
    let mut constants = [0; 24];
    // The shift register, `R[0]` in the lowest bit. `rc(0)` is `R[0]`, and each
    // step gives the next: R = 0 || R, and R[8] is added to R[0], R[4], R[5], R[6].
    let mut r = 1u16;
    let mut i = 0;
    while i < 24 {
        let mut j = 0;
        while j <= 6 {
            constants[i] |= ((r & 1) as u64) << ((1 << j) - 1);
            r <<= 1;
            r ^= (r >> 8) * 0b1_0111_0001;
            j += 1;
        }
        i += 1;
    }
    constants
};

/// `N` states of Keccak, permuted together.
///
/// Word `i = x + 5y` of state `j` is `words()[i][j]`, as a number: bytes
/// `8 * i..8 * i + 8` of the state, the first one lowest. This layout is a part of
/// the interface: with `N` a multiple of 4 or 8, `words()[i]` is one or more whole
/// vectors, aligned to 64 bytes if `N` is a multiple of 8.
///
/// With it, streams of different functions can share a permutation: SHAKE128 and
/// SHAKE256 differ only in their rate, for [`State::xor_last`] and for how much
/// of the state may be read. Wiped when dropped.
///
/// # What is left on the stack
///
/// Nothing, by the functions that permute and that copy bytes: each wipes what it
/// needed. What a caller does with [`words`](Self::words) and
/// [`words_mut`](Self::words_mut) is compiled into the caller, and where that runs out
/// of registers, words of the states stay in its frame. If they are secret, do that
/// inside `secret_bytes::with_clean_stack`, with the `State` itself outside.
#[repr(C, align(64))]
pub struct State<const N: usize> {
    words: Secret<[[u64; N]; 25]>,
}

impl<const N: usize> Default for State<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// Does not say what is in it.
impl<const N: usize> core::fmt::Debug for State<N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "State<{N}>(..)")
    }
}

impl<const N: usize> State<N> {
    /// All zeroes.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        const { assert!(N > 0) };
        Self {
            words: Secret::zeroed(),
        }
    }

    /// All zeroes again.
    #[inline]
    pub fn clear(&mut self) {
        wipe(&mut *self.words);
    }

    /// The states, word by word. See [above](Self#what-is-left-on-the-stack) for what
    /// using them can leave on the stack.
    #[inline(always)]
    #[must_use]
    pub fn words(&self) -> &[[u64; N]; 25] {
        &self.words
    }

    /// The states, word by word, as [`words`](Self::words).
    #[inline(always)]
    #[must_use]
    pub fn words_mut(&mut self) -> &mut [[u64; N]; 25] {
        &mut self.words
    }

    /// The 24 rounds, on every state.
    #[inline]
    pub fn permute(&mut self) {
        permuting::<N, _>(|| self.permute_here());
    }

    /// The same, without wiping the stack afterwards: for use inside [`permuting`].
    #[inline]
    pub(crate) fn permute_here(&mut self) {
        permute(&mut self.words);
    }

    /// Adds `bytes` to state `j` from byte `at` on.
    ///
    /// # Panics
    ///
    /// If there is no such state, or if it does not have so many bytes.
    #[inline]
    pub fn xor(&mut self, j: usize, at: usize, bytes: &[u8]) {
        assert!(j < N && at <= 200 && bytes.len() <= 200 - at);
        copying::<1, _>(|| self.xor_here(j, at, bytes));
    }

    /// The same, without wiping the stack afterwards: for use inside [`permuting`] or
    /// [`copying`].
    #[inline]
    pub(crate) fn xor_here(&mut self, j: usize, at: usize, bytes: &[u8]) {
        assert!(j < N && at <= 200 && bytes.len() <= 200 - at);
        let (mut i, shift) = (at / 8, at % 8 * 8);
        let first = if shift == 0 {
            0
        } else {
            bytes.len().min(8 - at % 8)
        };
        let (first, rest) = bytes.split_at(first);
        if !first.is_empty() {
            self.words[i][j] ^= part_of_word(first) << shift;
            i += 1;
        }
        let (words, last) = rest.as_chunks::<8>();
        for w in words {
            self.words[i][j] ^= u64::from_le_bytes(*w);
            i += 1;
        }
        if !last.is_empty() {
            self.words[i][j] ^= part_of_word(last);
        }
    }

    /// Adds to state `j` a last block of a message, shorter than `RATE`, with the
    /// padding: `domain` is `0x06` for SHA3 and `0x1F` for SHAKE.
    ///
    /// # Panics
    ///
    /// If there is no such state, or if the block is not shorter than `RATE`.
    #[inline]
    pub fn xor_last<const RATE: usize>(&mut self, j: usize, block: &[u8], domain: u8) {
        const { assert!(RATE % 8 == 0 && RATE < 200) };
        assert!(j < N && block.len() < RATE);
        copying::<1, _>(|| {
            self.xor_here(j, 0, block);
            self.pad::<RATE>(j, block.len(), domain);
        });
    }

    /// The padding after `len` bytes in the last block.
    #[inline(always)]
    pub(crate) fn pad<const RATE: usize>(&mut self, j: usize, len: usize, domain: u8) {
        const { assert!(RATE % 8 == 0 && RATE < 200) };
        self.words[len / 8][j] ^= u64::from(domain) << (len % 8 * 8);
        self.words[RATE / 8 - 1][j] ^= 1 << 63;
    }

    /// Copies bytes of state `j`, from byte `at` on, to `out`.
    ///
    /// # Panics
    ///
    /// If there is no such state, or if it does not have so many bytes.
    #[inline]
    pub fn read(&self, j: usize, at: usize, out: &mut [u8]) {
        assert!(j < N && at <= 200 && out.len() <= 200 - at);
        copying::<1, _>(|| self.read_here(j, at, out));
    }

    /// The same, for use inside [`permuting`] or [`copying`].
    #[inline]
    pub(crate) fn read_here(&self, j: usize, at: usize, out: &mut [u8]) {
        assert!(j < N && at <= 200 && out.len() <= 200 - at);
        let (mut i, shift) = (at / 8, at % 8 * 8);
        let first = if shift == 0 {
            0
        } else {
            out.len().min(8 - at % 8)
        };
        let (first, rest) = out.split_at_mut(first);
        if !first.is_empty() {
            word_to_part(self.words[i][j] >> shift, first);
            i += 1;
        }
        let (words, last) = rest.as_chunks_mut::<8>();
        for w in words {
            *w = self.words[i][j].to_le_bytes();
            i += 1;
        }
        if !last.is_empty() {
            word_to_part(self.words[i][j], last);
        }
    }
}

/// Fewer than eight bytes as a number. Not by way of an array: that would be left
/// on the stack.
#[inline(always)]
fn part_of_word(bytes: &[u8]) -> u64 {
    bytes.iter().rev().fold(0, |w, b| w << 8 | u64::from(*b))
}

#[inline(always)]
fn word_to_part(mut word: u64, bytes: &mut [u8]) {
    for b in bytes {
        *b = word as u8;
        word >>= 8;
    }
}

/// Permutes every state, with the kernels of `crate::kernels`.
#[inline]
fn permute<const N: usize>(words: &mut [[u64; N]; 25]) {
    if let Ok(one) = <&mut [u64; 25]>::try_from(words.as_flattened_mut()) {
        // N is 1, and this is known when it is compiled.
        crate::kernels::permute_one(one);
    } else {
        crate::kernels::permute(words.as_flattened_mut(), N);
    }
}

/// FIPS 202 as it is written, one state at a time: what the kernels are tested
/// against.
#[cfg(test)]
pub(crate) mod reference {
    use super::{from_fn, RHO, ROUND_CONSTANTS};

    /// Lane `x`, `y` after theta, rho and pi: rotated lane `(x + 3y, x)`.
    fn moved(a: &[u64; 25], theta: &[u64; 5], x: usize, y: usize) -> u64 {
        let from = (x + 3 * y) % 5;
        (a[from + 5 * x] ^ theta[from]).rotate_left(RHO[from + 5 * x])
    }

    fn round(a: &mut [u64; 25], iota: u64) {
        let parity: [u64; 5] = from_fn(|x| a[x] ^ a[x + 5] ^ a[x + 10] ^ a[x + 15] ^ a[x + 20]);
        let theta: [u64; 5] = from_fn(|x| parity[(x + 4) % 5] ^ parity[(x + 1) % 5].rotate_left(1));
        let b: [u64; 25] = from_fn(|i| moved(a, &theta, i % 5, i / 5));
        for (i, a) in a.iter_mut().enumerate() {
            let (x, y) = (i % 5, i / 5);
            *a = b[i] ^ (!b[(x + 1) % 5 + 5 * y] & b[(x + 2) % 5 + 5 * y]);
        }
        a[0] ^= iota;
    }

    pub(crate) fn permute(a: &mut [u64; 25]) {
        for rc in ROUND_CONSTANTS {
            round(a, rc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernels::{Kernel, Set};

    /// Tables 2 of FIPS 202 (modulo 64), and the first and last round constants as
    /// they are commonly listed.
    #[test]
    fn constants() {
        let rho = [
            0, 1, 190, 28, 91, 36, 300, 6, 55, 276, 3, 10, 171, 153, 231, 105, 45, 15, 21, 136,
            210, 66, 253, 120, 78,
        ];
        assert_eq!(RHO, rho.map(|r| r % 64));
        assert_eq!(ROUND_CONSTANTS[0], 1);
        assert_eq!(ROUND_CONSTANTS[1], 0x8082);
        assert_eq!(ROUND_CONSTANTS[2], 0x8000_0000_0000_808A);
        assert_eq!(ROUND_CONSTANTS[23], 0x8000_0000_8000_8008);
    }

    fn numbers<const N: usize>() -> State<N> {
        let mut state = State::new();
        let mut x = 1u64;
        for w in state.words_mut().as_flattened_mut() {
            x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29) ^ 0x55;
            *w = x;
        }
        state
    }

    fn many_like_one<const N: usize>() {
        let mut all = numbers::<N>();
        let mut one: [State<1>; N] = from_fn(|j| {
            let mut s = State::new();
            for (s, a) in s.words_mut().iter_mut().zip(all.words()) {
                s[0] = a[j];
            }
            s
        });
        for _ in 0..3 {
            all.permute();
            for (j, one) in one.iter_mut().enumerate() {
                one.permute();
                assert!(one
                    .words()
                    .iter()
                    .zip(all.words())
                    .all(|(s, a)| s[0] == a[j]));
            }
        }
    }

    /// The lanes after pi are those of Algorithm 3, and each is moved once.
    #[test]
    fn pi() {
        let mut seen = [false; 25];
        for x in 0..5 {
            for y in 0..5 {
                let from = PI[x + 5 * y];
                assert_eq!(from, (x + 3 * y) % 5 + 5 * x);
                seen[from] = true;
            }
        }
        assert!(seen.iter().all(|s| *s));
    }

    /// Words that look random, for `n` states.
    fn random(n: usize, seed: u64) -> Vec<u64> {
        let mut x = seed;
        (0..25 * n)
            .map(|_| {
                x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29) ^ 0x55;
                x
            })
            .collect()
    }

    /// State `j` of `n` in `flat`, permuted by the reference.
    fn by_reference(flat: &[u64], n: usize, j: usize) -> [u64; 25] {
        let mut one = from_fn(|i| flat[i * n + j]);
        reference::permute(&mut one);
        one
    }

    /// Each kernel, with each number of states it may be given, at every place
    /// among others, which it must leave as they are.
    #[test]
    fn every_kernel_like_the_reference() {
        let mut kernels: Vec<Kernel> = Set::available().iter().flat_map(|s| s.kernels()).collect();
        kernels.sort_by_key(|k| format!("{k:?}"));
        kernels.dedup();
        println!("kernels here: {kernels:?}");
        for kernel in kernels {
            for used in crate::kernels::fills(kernel) {
                for n in [used, used + 1, used + 3, 2 * used + 1] {
                    for j in 0..=n - used {
                        for seed in 0..3 {
                            let mut flat = random(n, seed + 100 * j as u64);
                            let before = flat.clone();
                            crate::kernels::run(kernel, used, &mut flat, n, j);
                            for k in 0..n {
                                let expected = if (j..j + used).contains(&k) {
                                    by_reference(&before, n, k)
                                } else {
                                    from_fn(|i| before[i * n + k])
                                };
                                let got: [u64; 25] = from_fn(|i| flat[i * n + k]);
                                assert_eq!(got, expected, "{kernel:?} {used}, {n} at {j}: {k}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// Each kernel on states stored by themselves: one, for those that take one,
    /// and as many as it is wide.
    #[test]
    fn every_kernel_by_itself_like_the_reference() {
        let mut kernels: Vec<Kernel> = Set::available().iter().flat_map(|s| s.kernels()).collect();
        kernels.sort_by_key(|k| format!("{k:?}"));
        kernels.dedup();
        for kernel in kernels {
            for seed in 0..5 {
                if crate::kernels::fills(kernel).contains(&1) {
                    let mut one: [u64; 25] = random(1, seed).try_into().expect("one state");
                    let expected = by_reference(&one, 1, 0);
                    crate::kernels::run_one(kernel, &mut one);
                    assert_eq!(one, expected, "{kernel:?} by itself");
                }
                let n = crate::kernels::width(kernel);
                let mut flat = random(n, seed + 50);
                let before = flat.clone();
                crate::kernels::run_whole(kernel, &mut flat);
                for k in 0..n {
                    let got: [u64; 25] = from_fn(|i| flat[i * n + k]);
                    assert_eq!(got, by_reference(&before, n, k), "{kernel:?} on {n}: {k}");
                }
            }
        }
    }

    /// Each set of kernels, on any number of states.
    #[test]
    fn every_set_like_the_reference() {
        for set in Set::available() {
            for n in 1..=25 {
                let mut flat = random(n, n as u64);
                let before = flat.clone();
                crate::kernels::permute_with(set, &mut flat, n);
                for k in 0..n {
                    let got: [u64; 25] = from_fn(|i| flat[i * n + k]);
                    assert_eq!(got, by_reference(&before, n, k), "{set:?}, {n}: {k}");
                }
            }
        }
    }

    #[test]
    fn states_do_not_mix() {
        many_like_one::<1>();
        many_like_one::<2>();
        many_like_one::<3>();
        many_like_one::<4>();
        many_like_one::<5>();
        many_like_one::<6>();
        many_like_one::<7>();
        many_like_one::<8>();
        many_like_one::<9>();
        many_like_one::<12>();
        many_like_one::<15>();
        many_like_one::<16>();
        many_like_one::<17>();
    }

    /// Any part of a state, against the bytes that the layout promises.
    #[test]
    fn bytes_of_a_state() {
        let state = numbers::<3>();
        let bytes: [Vec<u8>; 3] = from_fn(|j| {
            state
                .words()
                .iter()
                .flat_map(|w| w[j].to_le_bytes())
                .collect()
        });
        for (j, bytes) in bytes.iter().enumerate() {
            for at in 0..=200 {
                for end in (at..=200).filter(|end| end - at < 20 || end % 7 == 0) {
                    let mut out = vec![0; end - at];
                    state.read(j, at, &mut out);
                    assert_eq!(out, bytes[at..end]);

                    let mut sum = numbers::<3>();
                    sum.xor(j, at, &out);
                    for (i, (sum, old)) in sum.words().iter().zip(state.words()).enumerate() {
                        for k in 0..3 {
                            let expected = u64::from_le_bytes(from_fn(|b| {
                                let b = 8 * i + b;
                                if k == j && (at..end).contains(&b) {
                                    bytes[b]
                                } else {
                                    0
                                }
                            }));
                            assert_eq!(sum[k] ^ old[k], expected);
                        }
                    }
                }
            }
        }
    }
}
