//! BLAKE3 in safe, portable Rust: the three modes this crate uses (`hash`,
//! `keyed_hash`, `derive_key`) with incremental input and extendable output.
//!
//! This replaces the `blake3` crate, whose build script compiles C (NEON) and
//! assembly (SSE2 / SSE4.1 / AVX2 / AVX-512) kernels and which depends on `cc`
//! even with its `pure` feature. It follows the BLAKE3 reference
//! implementation (`reference_impl.rs`, CC0 / Apache-2.0, BLAKE3 team) and is
//! checked against the official test vectors (`blake3_vectors.rs`).
//!
//! BLAKE3 is used here for the handshake KDF, the handshake transcript, the
//! hello confirmation MAC and the retry cookie: inputs of 40 B to 2.4 KB, a few
//! times per connection, never per packet. The SIMD kernels of the `blake3`
//! crate hash several 1 KiB chunks side by side and so only help from four
//! chunks up (4 KiB); nothing in this crate hashes that much.
//!
//! The round function is branch-free, table-free 32-bit add / xor / rotate, so
//! its timing does not depend on the key or the input. Key-bearing state is
//! zeroed on drop.

use zeroize::Zeroize;

const OUT_LEN: usize = 32;
const BLOCK_LEN: usize = 64;
const CHUNK_LEN: usize = 1024;

const CHUNK_START: u32 = 1 << 0;
const CHUNK_END: u32 = 1 << 1;
const PARENT: u32 = 1 << 2;
const ROOT: u32 = 1 << 3;
const KEYED_HASH: u32 = 1 << 4;
const DERIVE_KEY_CONTEXT: u32 = 1 << 5;
const DERIVE_KEY_MATERIAL: u32 = 1 << 6;

const IV: [u32; 8] = [
    0x6A09_E667, 0xBB67_AE85, 0x3C6E_F372, 0xA54F_F53A, 0x510E_527F, 0x9B05_688C, 0x1F83_D9AB,
    0x5BE0_CD19,
];

const MSG_PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];

/// Message word order for each of the 7 rounds: row `r` is the permutation
/// applied `r` times (the reference implementation permutes the block between
/// rounds; indexing through this table is the same thing without the moves).
const MSG_SCHEDULE: [[usize; 16]; 7] = {
    let mut s = [[0usize; 16]; 7];
    let mut i = 0;
    while i < 16 {
        s[0][i] = i;
        i += 1;
    }
    let mut r = 1;
    while r < 7 {
        let mut i = 0;
        while i < 16 {
            s[r][i] = s[r - 1][MSG_PERMUTATION[i]];
            i += 1;
        }
        r += 1;
    }
    s
};

#[inline(always)]
fn g(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, mx: u32, my: u32) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(mx);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(12);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(my);
    v[d] = (v[d] ^ v[a]).rotate_right(8);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(7);
}

/// One round, with the message word order of schedule row `R`. `R` is a
/// constant so that the sixteen indices are too (no table loads, no bounds
/// checks in the generated code).
#[inline(always)]
fn round<const R: usize>(v: &mut [u32; 16], m: &[u32; 16]) {
    let s = &MSG_SCHEDULE[R];
    // Columns.
    g(v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
    g(v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
    g(v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
    g(v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
    // Diagonals.
    g(v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
    g(v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
    g(v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
    g(v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
}

/// The BLAKE3 compression function: all 16 output words.
fn compress(
    cv: &[u32; 8],
    block: &[u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> [u32; 16] {
    let mut v = [
        cv[0],
        cv[1],
        cv[2],
        cv[3],
        cv[4],
        cv[5],
        cv[6],
        cv[7],
        IV[0],
        IV[1],
        IV[2],
        IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    round::<0>(&mut v, block);
    round::<1>(&mut v, block);
    round::<2>(&mut v, block);
    round::<3>(&mut v, block);
    round::<4>(&mut v, block);
    round::<5>(&mut v, block);
    round::<6>(&mut v, block);
    for i in 0..8 {
        v[i] ^= v[i + 8];
        v[i + 8] ^= cv[i];
    }
    v
}

#[inline(always)]
fn first_8(words: [u32; 16]) -> [u32; 8] {
    let mut out = [0u32; 8];
    out.copy_from_slice(&words[..8]);
    out
}

#[inline(always)]
fn words_from_le(bytes: &[u8; BLOCK_LEN]) -> [u32; 16] {
    let mut w = [0u32; 16];
    for (word, chunk) in w.iter_mut().zip(bytes.chunks_exact(4)) {
        *word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    w
}

/// A compression that has not been run yet, so that the caller can finish it
/// either as a chaining value or as (any amount of) root output.
struct Output {
    input_cv: [u32; 8],
    block: [u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
}

impl Output {
    fn chaining_value(&self) -> [u32; 8] {
        first_8(compress(
            &self.input_cv,
            &self.block,
            self.counter,
            self.block_len,
            self.flags,
        ))
    }

    /// Root output bytes from `offset` on (the XOF stream).
    fn root_bytes(&self, mut offset: u64, mut out: &mut [u8]) {
        while !out.is_empty() {
            let mut words = compress(
                &self.input_cv,
                &self.block,
                offset / 64,
                self.block_len,
                self.flags | ROOT,
            );
            let mut block = [0u8; 64];
            for (dst, w) in block.chunks_exact_mut(4).zip(words.iter()) {
                dst.copy_from_slice(&w.to_le_bytes());
            }
            let skip = (offset % 64) as usize;
            let n = (64 - skip).min(out.len());
            out[..n].copy_from_slice(&block[skip..skip + n]);
            words.zeroize();
            block.zeroize();
            out = &mut out[n..];
            offset += n as u64;
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.input_cv.zeroize();
        self.block.zeroize();
    }
}

struct ChunkState {
    cv: [u32; 8],
    chunk_counter: u64,
    block: [u8; BLOCK_LEN],
    block_len: u8,
    blocks_compressed: u8,
    flags: u32,
}

impl ChunkState {
    fn new(key: &[u32; 8], chunk_counter: u64, flags: u32) -> Self {
        Self {
            cv: *key,
            chunk_counter,
            block: [0; BLOCK_LEN],
            block_len: 0,
            blocks_compressed: 0,
            flags,
        }
    }

    fn len(&self) -> usize {
        BLOCK_LEN * usize::from(self.blocks_compressed) + usize::from(self.block_len)
    }

    fn start_flag(&self) -> u32 {
        if self.blocks_compressed == 0 {
            CHUNK_START
        } else {
            0
        }
    }

    /// Compresses one full, non-final block of the chunk.
    #[inline]
    fn compress_block(&mut self, block: &[u8; BLOCK_LEN]) {
        self.cv = first_8(compress(
            &self.cv,
            &words_from_le(block),
            self.chunk_counter,
            BLOCK_LEN as u32,
            self.flags | self.start_flag(),
        ));
        self.blocks_compressed += 1;
    }

    /// Absorbs `input`, which must fit in what is left of this chunk.
    ///
    /// The last block of a chunk is always held back in `self.block`: it is
    /// compressed with CHUNK_END (and possibly ROOT) by `output`.
    fn update(&mut self, mut input: &[u8]) {
        debug_assert!(self.len() + input.len() <= CHUNK_LEN);
        if input.is_empty() {
            return;
        }
        // Top up a partly filled buffer first.
        if self.block_len > 0 {
            let have = usize::from(self.block_len);
            let take = (BLOCK_LEN - have).min(input.len());
            self.block[have..have + take].copy_from_slice(&input[..take]);
            self.block_len += take as u8;
            input = &input[take..];
            if input.is_empty() {
                return;
            }
            // More input follows, so the buffered block (full now) is not the last.
            let block = self.block;
            self.compress_block(&block);
            self.block = [0; BLOCK_LEN];
            self.block_len = 0;
        }
        // Whole blocks straight from the input, while more than a block remains.
        while input.len() > BLOCK_LEN {
            let (block, rest) = input.split_at(BLOCK_LEN);
            self.compress_block(block.try_into().expect("64 bytes"));
            input = rest;
        }
        // 1..=64 bytes left: buffer them.
        self.block[..input.len()].copy_from_slice(input);
        self.block_len = input.len() as u8;
    }

    fn output(&self) -> Output {
        Output {
            input_cv: self.cv,
            block: words_from_le(&self.block),
            counter: self.chunk_counter,
            block_len: u32::from(self.block_len),
            flags: self.flags | self.start_flag() | CHUNK_END,
        }
    }
}

fn parent_output(left: &[u32; 8], right: &[u32; 8], key: &[u32; 8], flags: u32) -> Output {
    let mut block = [0u32; 16];
    block[..8].copy_from_slice(left);
    block[8..].copy_from_slice(right);
    Output {
        input_cv: *key,
        block,
        counter: 0,
        block_len: BLOCK_LEN as u32,
        flags: PARENT | flags,
    }
}

/// A 32-byte BLAKE3 output.
#[derive(Clone, Copy)]
pub(super) struct Hash([u8; OUT_LEN]);

impl Hash {
    #[inline]
    pub(super) fn as_bytes(&self) -> &[u8; OUT_LEN] {
        &self.0
    }

    /// Lower-case hexadecimal, as the `blake3` crate prints it.
    #[cfg(test)]
    pub(super) fn to_hex(self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// XOF reader: successive `fill` calls continue the output stream.
pub(super) struct OutputReader {
    output: Output,
    position: u64,
}

impl OutputReader {
    pub(super) fn fill(&mut self, buf: &mut [u8]) {
        self.output.root_bytes(self.position, buf);
        self.position += buf.len() as u64;
    }
}

/// Incremental BLAKE3 hasher (the `blake3::Hasher` subset this crate uses).
pub(super) struct Hasher {
    chunk: ChunkState,
    key: [u32; 8],
    /// Chaining values of completed subtrees, largest first. 54 levels cover
    /// 2^64 bytes of input.
    cv_stack: [[u32; 8]; 54],
    cv_stack_len: u8,
    flags: u32,
}

impl Drop for Hasher {
    fn drop(&mut self) {
        self.key.zeroize();
        self.chunk.cv.zeroize();
        self.chunk.block.zeroize();
        for cv in &mut self.cv_stack[..usize::from(self.cv_stack_len)] {
            cv.zeroize();
        }
    }
}

fn key_words(key: &[u8; 32]) -> [u32; 8] {
    let mut w = [0u32; 8];
    for (word, chunk) in w.iter_mut().zip(key.chunks_exact(4)) {
        *word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    w
}

impl Hasher {
    fn new_internal(key: [u32; 8], flags: u32) -> Self {
        Self {
            chunk: ChunkState::new(&key, 0, flags),
            key,
            cv_stack: [[0; 8]; 54],
            cv_stack_len: 0,
            flags,
        }
    }

    /// The plain hash function.
    pub(super) fn new() -> Self {
        Self::new_internal(IV, 0)
    }

    /// The keyed hash function (a MAC / PRF under a 256-bit key).
    pub(super) fn new_keyed(key: &[u8; 32]) -> Self {
        Self::new_internal(key_words(key), KEYED_HASH)
    }

    /// The key derivation function: `context` is a hardcoded, globally unique
    /// string; the key material goes in through `update`.
    pub(super) fn new_derive_key(context: &str) -> Self {
        let mut ctx = Self::new_internal(IV, DERIVE_KEY_CONTEXT);
        ctx.update(context.as_bytes());
        let context_key = ctx.finalize();
        Self::new_internal(key_words(context_key.as_bytes()), DERIVE_KEY_MATERIAL)
    }

    fn push(&mut self, cv: [u32; 8]) {
        self.cv_stack[usize::from(self.cv_stack_len)] = cv;
        self.cv_stack_len += 1;
    }

    fn pop(&mut self) -> [u32; 8] {
        self.cv_stack_len -= 1;
        self.cv_stack[usize::from(self.cv_stack_len)]
    }

    /// Adds a finished chunk's chaining value, merging completed subtrees:
    /// one merge per trailing zero bit of the number of chunks so far.
    fn add_chunk_cv(&mut self, mut new_cv: [u32; 8], mut total_chunks: u64) {
        while total_chunks & 1 == 0 {
            let left = self.pop();
            new_cv = parent_output(&left, &new_cv, &self.key, self.flags).chaining_value();
            total_chunks >>= 1;
        }
        self.push(new_cv);
    }

    pub(super) fn update(&mut self, mut input: &[u8]) -> &mut Self {
        while !input.is_empty() {
            // A full chunk is only closed once more input arrives, so that
            // the last chunk can still become the root.
            if self.chunk.len() == CHUNK_LEN {
                let cv = self.chunk.output().chaining_value();
                let total_chunks = self.chunk.chunk_counter + 1;
                self.add_chunk_cv(cv, total_chunks);
                self.chunk = ChunkState::new(&self.key, total_chunks, self.flags);
            }
            let take = (CHUNK_LEN - self.chunk.len()).min(input.len());
            self.chunk.update(&input[..take]);
            input = &input[take..];
        }
        self
    }

    fn root_output(&self) -> Output {
        // Fold the current chunk with every subtree on the stack, right to left.
        let mut output = self.chunk.output();
        let mut remaining = usize::from(self.cv_stack_len);
        while remaining > 0 {
            remaining -= 1;
            output = parent_output(
                &self.cv_stack[remaining],
                &output.chaining_value(),
                &self.key,
                self.flags,
            );
        }
        output
    }

    pub(super) fn finalize(&self) -> Hash {
        let mut out = [0u8; OUT_LEN];
        self.root_output().root_bytes(0, &mut out);
        Hash(out)
    }

    pub(super) fn finalize_xof(&self) -> OutputReader {
        OutputReader {
            output: self.root_output(),
            position: 0,
        }
    }
}

/// `BLAKE3(input)`.
#[cfg(test)]
pub(super) fn hash(input: &[u8]) -> Hash {
    Hasher::new().update(input).finalize()
}

/// `BLAKE3-keyed(key, input)`.
pub(super) fn keyed_hash(key: &[u8; 32], input: &[u8]) -> Hash {
    Hasher::new_keyed(key).update(input).finalize()
}

#[cfg(test)]
#[path = "blake3_vectors.rs"]
mod vectors;

#[cfg(test)]
mod tests {
    use super::vectors::{CASES, CONTEXT, KEY};
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn input(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// Every official test vector: 35 input lengths from 0 to 102400 B, three
    /// modes, 131 bytes of extended output each, fed in one piece.
    #[test]
    fn official_test_vectors_all_modes_with_extended_output() {
        assert_eq!(CASES.len(), 35);
        for case in CASES {
            let data = input(case.input_len);
            let mut out = [0u8; 131];

            Hasher::new().update(&data).finalize_xof().fill(&mut out);
            assert_eq!(hex(&out), case.hash, "hash, len {}", case.input_len);
            assert_eq!(hex(hash(&data).as_bytes()), case.hash[..64]);
            assert_eq!(hash(&data).to_hex(), case.hash[..64]);

            Hasher::new_keyed(KEY).update(&data).finalize_xof().fill(&mut out);
            assert_eq!(hex(&out), case.keyed_hash, "keyed, len {}", case.input_len);
            assert_eq!(hex(keyed_hash(KEY, &data).as_bytes()), case.keyed_hash[..64]);

            Hasher::new_derive_key(CONTEXT).update(&data).finalize_xof().fill(&mut out);
            assert_eq!(hex(&out), case.derive_key, "derive_key, len {}", case.input_len);
        }
    }

    /// The same vectors with the input split at every position (short cases)
    /// or in irregular pieces (long ones), and the output read in pieces: the
    /// incremental paths agree with the one-shot ones.
    #[test]
    fn incremental_input_and_output_match_one_shot() {
        for case in CASES {
            let data = input(case.input_len);
            let splits: Vec<usize> = if case.input_len <= 1025 {
                (0..=case.input_len).collect()
            } else {
                vec![1, 63, 64, 65, 1023, 1024, 1025, case.input_len / 2, case.input_len - 1]
            };
            for split in splits {
                let mut h = Hasher::new_keyed(KEY);
                h.update(&data[..split]);
                h.update(&[]);
                h.update(&data[split..]);
                // Finalizing does not consume or disturb the state.
                let first = h.finalize();
                assert_eq!(hex(first.as_bytes()), case.keyed_hash[..64], "split {split}");
                assert_eq!(hex(h.finalize().as_bytes()), case.keyed_hash[..64]);
            }
            // Many small updates of varying size.
            let mut h = Hasher::new_derive_key(CONTEXT);
            let (mut at, mut step) = (0usize, 1usize);
            while at < data.len() {
                let n = step.min(data.len() - at);
                h.update(&data[at..at + n]);
                at += n;
                step = step * 7 % 193 + 1;
            }
            // Output read 1, 2, 3, ... bytes at a time.
            let mut out = [0u8; 131];
            let mut reader = h.finalize_xof();
            let (mut at, mut step) = (0usize, 1usize);
            while at < out.len() {
                let n = step.min(out.len() - at);
                reader.fill(&mut out[at..at + n]);
                at += n;
                step += 1;
            }
            assert_eq!(hex(&out), case.derive_key, "len {}", case.input_len);
        }
    }

    #[test]
    fn message_schedule_is_the_iterated_permutation() {
        // Rounds 2 and 7 of the schedule as printed in the BLAKE3 paper (table 2
        // lists the permutation; these rows are its first and sixth powers).
        assert_eq!(MSG_SCHEDULE[0], [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        assert_eq!(MSG_SCHEDULE[1], MSG_PERMUTATION);
        assert_eq!(
            MSG_SCHEDULE[6],
            [11, 15, 5, 0, 1, 9, 8, 6, 14, 10, 2, 12, 3, 4, 7, 13]
        );
    }
}
