//! BLAKE3: the three modes this crate uses (`keyed_hash`, `derive_key`, and
//! `hash` for the test vectors) with incremental input and output of any length.
//!
//! This replaces the `blake3` crate, whose build script compiles C (NEON) and
//! assembly (SSE2 / SSE4.1 / AVX2 / AVX-512) kernels and which depends on `cc`
//! even with its `pure` feature. It follows the BLAKE3 reference
//! implementation (`reference_impl.rs`, CC0 / Apache-2.0, BLAKE3 team) and is
//! checked against the official test vectors (`blake3_vectors.rs`).
//!
//! BLAKE3 is used here for the handshake KDF, the handshake transcript, the
//! hello confirmation MAC and the retry cookie: inputs of 40 B to 2.4 KB, a few
//! times per connection, never per packet. The hello MAC and the cookie are
//! computed for peers that have proved nothing yet, so their cost matters.
//!
//! # Compression
//!
//! What an input this short costs is the compression of one 64-byte block after
//! another, each depending on the one before. On x86_64 with AVX that runs on
//! 128-bit vectors (`blake3_x86.rs`, chosen at run time): the four columns of
//! the state are the four lanes of a vector, which takes less than half of the
//! instructions of the scalar code. Everywhere else, aarch64 included, it is
//! the scalar code below, as in the `blake3` crate, which has no NEON code for
//! a single block either. With AVX2 the two hello keys of a session, which do not
//! depend on each other, are derived side by side. What this module does not have is that crate's code
//! for hashing several 1 KiB chunks side by side: the longest input here, the
//! 2.4 KB of a key exchange, has two full ones, once per handshake.
//!
//! The round function is branch-free, table-free 32-bit add / xor / rotate, so
//! its timing does not depend on the key or the input. Key-bearing state is
//! zeroed on drop.

use secret_bytes::{wipe, with_clean_stack};

#[cfg(target_arch = "x86_64")]
#[path = "blake3_x86.rs"]
mod x86;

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

/// Eight words of hash state or key.
type Words = [u32; 8];
type Block = [u8; BLOCK_LEN];

#[inline(always)]
const fn g(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, mx: u32, my: u32) {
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
const fn round<const R: usize>(v: &mut [u32; 16], m: &[u32; 16]) {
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

/// The BLAKE3 compression function: all 16 output words. Scalar code, and
/// `const` so that the context keys below are computed at compile time.
const fn compress(cv: &Words, block: &Block, counter: u64, block_len: u32, flags: u32) -> [u32; 16] {
    let mut m = [0u32; 16];
    let mut i = 0;
    while i < 16 {
        m[i] = u32::from_le_bytes([
            block[4 * i],
            block[4 * i + 1],
            block[4 * i + 2],
            block[4 * i + 3],
        ]);
        i += 1;
    }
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
    round::<0>(&mut v, &m);
    round::<1>(&mut v, &m);
    round::<2>(&mut v, &m);
    round::<3>(&mut v, &m);
    round::<4>(&mut v, &m);
    round::<5>(&mut v, &m);
    round::<6>(&mut v, &m);
    let mut i = 0;
    while i < 8 {
        v[i] ^= v[i + 8];
        v[i + 8] ^= cv[i];
        i += 1;
    }
    v
}

/// Compresses `blocks`, consecutive blocks of one chunk (or a parent node),
/// into `cv`. Every block is `block_len` bytes of input and gets `flags`; the
/// first gets `first` as well.
fn compress_blocks(
    cv: &mut Words,
    blocks: &[Block],
    counter: u64,
    block_len: u32,
    flags: u32,
    first: u32,
) {
    #[cfg(target_arch = "x86_64")]
    if x86::usable() {
        // SAFETY: `usable` has detected AVX.
        return unsafe { x86::compress_blocks(cv, blocks, counter, block_len, flags, first) };
    }
    compress_blocks_scalar(cv, blocks, counter, block_len, flags, first);
}

fn compress_blocks_scalar(
    cv: &mut Words,
    blocks: &[Block],
    counter: u64,
    block_len: u32,
    flags: u32,
    mut first: u32,
) {
    for block in blocks {
        let v = compress(cv, block, counter, block_len, flags | first);
        cv.copy_from_slice(&v[..8]);
        first = 0;
    }
}

/// One compression with all 64 bytes of its output.
fn compress_xof(cv: &Words, block: &Block, counter: u64, block_len: u32, flags: u32, out: &mut Block) {
    #[cfg(target_arch = "x86_64")]
    if x86::usable() {
        // SAFETY: `usable` has detected AVX.
        return unsafe { x86::compress_xof(cv, block, counter, block_len, flags, out) };
    }
    compress_xof_scalar(cv, block, counter, block_len, flags, out);
}

fn compress_xof_scalar(
    cv: &Words,
    block: &Block,
    counter: u64,
    block_len: u32,
    flags: u32,
    out: &mut Block,
) {
    let v = compress(cv, block, counter, block_len, flags);
    for (dst, w) in out.chunks_exact_mut(4).zip(&v) {
        dst.copy_from_slice(&w.to_le_bytes());
    }
}

/// A node of the hash tree whose compression has not been run yet, so that it
/// can be finished either as a chaining value or as (any amount of) output.
#[derive(Clone, Copy)]
struct Node<'a> {
    cv: &'a Words,
    block: &'a Block,
    counter: u64,
    block_len: u32,
    flags: u32,
}

impl Node<'_> {
    fn chaining_value(&self, out: &mut Words) {
        *out = *self.cv;
        let block = std::slice::from_ref(self.block);
        compress_blocks(out, block, self.counter, self.block_len, self.flags, 0);
    }

    /// Fills `out` with the first bytes of the root's output stream.
    fn root_into(&self, out: &mut [u8]) {
        let (whole, rest) = out.as_chunks_mut::<BLOCK_LEN>();
        let mut counter = 0;
        for part in whole {
            compress_xof(self.cv, self.block, counter, self.block_len, self.flags | ROOT, part);
            counter += 1;
        }
        if !rest.is_empty() {
            let mut last = [0u8; BLOCK_LEN];
            compress_xof(self.cv, self.block, counter, self.block_len, self.flags | ROOT, &mut last);
            rest.copy_from_slice(&last[..rest.len()]);
            wipe(&mut last);
        }
    }
}

/// A chunk of up to 1024 bytes in the making.
struct Chunk {
    cv: Words,
    /// The block that is not compressed yet, zero after its `block_len` bytes.
    block: Block,
    block_len: u8,
    blocks_compressed: u8,
    counter: u64,
    flags: u32,
}

impl Drop for Chunk {
    fn drop(&mut self) {
        wipe(&mut self.cv);
        wipe(&mut self.block);
    }
}

impl Chunk {
    fn new(key: &Words, counter: u64, flags: u32) -> Self {
        Self {
            cv: *key,
            block: [0; BLOCK_LEN],
            block_len: 0,
            blocks_compressed: 0,
            counter,
            flags,
        }
    }

    /// Makes the next chunk of this one, where it is: a new one would leave a copy of the
    /// key on the stack.
    fn restart(&mut self, key: &Words, counter: u64) {
        self.cv = *key;
        self.block = [0; BLOCK_LEN];
        self.block_len = 0;
        self.blocks_compressed = 0;
        self.counter = counter;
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

    /// Absorbs `input`, which must fit in what is left of this chunk.
    ///
    /// The last block of a chunk is always held back in `self.block`: it is
    /// compressed with CHUNK_END (and possibly ROOT) by way of `node`.
    fn update(&mut self, mut input: &[u8]) {
        debug_assert!(self.len() + input.len() <= CHUNK_LEN);
        // Top up a partly filled buffer first.
        if self.block_len > 0 {
            let have = usize::from(self.block_len);
            let take = (BLOCK_LEN - have).min(input.len());
            self.block[have..have + take].copy_from_slice(&input[..take]);
            self.block_len += take as u8;
            input = &input[take..];
        }
        if input.is_empty() {
            return;
        }
        // More input follows, so a buffered block (full now) is not the last.
        let (len, flags, first) = (BLOCK_LEN as u32, self.flags, self.start_flag());
        if self.block_len > 0 {
            let block = std::slice::from_ref(&self.block);
            compress_blocks(&mut self.cv, block, self.counter, len, flags, first);
            self.blocks_compressed += 1;
        }
        // Whole blocks straight from the input, all but the last.
        let (blocks, _) = input.as_chunks::<BLOCK_LEN>();
        let blocks = &blocks[..(input.len() - 1) / BLOCK_LEN];
        let first = self.start_flag();
        compress_blocks(&mut self.cv, blocks, self.counter, len, flags, first);
        self.blocks_compressed += blocks.len() as u8;
        // 1..=64 bytes left: buffer them.
        let rest = &input[BLOCK_LEN * blocks.len()..];
        self.block[..rest.len()].copy_from_slice(rest);
        self.block[rest.len()..].fill(0);
        self.block_len = rest.len() as u8;
    }

    /// The chunk's last block, waiting to be compressed.
    fn node(&self) -> Node<'_> {
        Node {
            cv: &self.cv,
            block: &self.block,
            counter: self.counter,
            block_len: u32::from(self.block_len),
            flags: self.flags | self.start_flag() | CHUNK_END,
        }
    }
}

/// The block of a parent node: its children's chaining values.
fn parent_block(left: &Words, right: &Words) -> Block {
    let mut block = [0u8; BLOCK_LEN];
    for (dst, w) in block.chunks_exact_mut(4).zip(left.iter().chain(right)) {
        dst.copy_from_slice(&w.to_le_bytes());
    }
    block
}

const fn key_words(key: &[u8; 32]) -> Words {
    let mut w = [0u32; 8];
    let mut i = 0;
    while i < 8 {
        w[i] = u32::from_le_bytes([key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]]);
        i += 1;
    }
    w
}

/// Hashes `input` in one piece. Up to a chunk (1024 bytes) of it needs no tree.
fn one_shot(key: &Words, flags: u32, input: &[u8], out: &mut [u8; OUT_LEN]) {
    if input.len() <= BLOCK_LEN {
        // One compression, which takes the key from where it is.
        let mut block = [0; BLOCK_LEN];
        block[..input.len()].copy_from_slice(input);
        let only = Node {
            cv: key,
            block: &block,
            counter: 0,
            block_len: input.len() as u32,
            flags: flags | CHUNK_START | CHUNK_END,
        };
        only.root_into(out);
        wipe(&mut block);
    } else if input.len() <= CHUNK_LEN {
        let mut chunk = Chunk::new(key, 0, flags);
        chunk.update(input);
        chunk.node().root_into(out);
    } else {
        // A hasher holds the key and is made on the stack, with copies on the way.
        with_clean_stack::<{ 2 * size_of::<Hasher>() }, _>(|| {
            Hasher::with_key(key, flags)
                .update(input)
                .finalize_into(out);
        });
    }
}

/// `BLAKE3(input)`.
#[cfg(test)]
pub(super) fn hash(input: &[u8]) -> [u8; OUT_LEN] {
    let mut out = [0; OUT_LEN];
    one_shot(&IV, 0, input, &mut out);
    out
}

/// `BLAKE3-keyed(key, input)`: a MAC / PRF under a 256-bit key.
pub(super) fn keyed_hash(key: &[u8; 32], input: &[u8], out: &mut [u8; OUT_LEN]) {
    let mut key = key_words(key);
    one_shot(&key, KEYED_HASH, input, out);
    wipe(&mut key);
}

/// The first half of BLAKE3's key derivation: the key that a context string
/// stands for. The string is a hardcoded, globally unique name of a use, so
/// this is a constant of the program (`const CONTEXT: DeriveKey =
/// DeriveKey::new("..")`) and costs nothing at run time.
#[derive(Clone, Copy)]
pub(super) struct DeriveKey(Words);

impl DeriveKey {
    /// `context` is at most 1024 bytes.
    pub(super) const fn new(context: &str) -> Self {
        let input = context.as_bytes();
        assert!(input.len() <= CHUNK_LEN);
        let mut cv = IV;
        let mut at = 0;
        loop {
            let left = input.len() - at;
            let last = left <= BLOCK_LEN;
            let len = if last { left } else { BLOCK_LEN };
            let mut block = [0u8; BLOCK_LEN];
            let mut i = 0;
            while i < len {
                block[i] = input[at + i];
                i += 1;
            }
            let start = if at == 0 { CHUNK_START } else { 0 };
            let end = if last { CHUNK_END | ROOT } else { 0 };
            let v = compress(&cv, &block, 0, len as u32, DERIVE_KEY_CONTEXT | start | end);
            cv = [v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7]];
            if last {
                return Self(cv);
            }
            at += BLOCK_LEN;
        }
    }

    /// A 256-bit key from `material`.
    pub(super) fn derive(&self, material: &[u8], key: &mut [u8; OUT_LEN]) {
        one_shot(&self.0, DERIVE_KEY_MATERIAL, material, key);
    }

    /// [`Self::derive`] for two pieces of material of one block each. Where the processor
    /// has AVX2 it takes about as long as for one.
    pub(super) fn derive_two(&self, material: [&Block; 2], keys: [&mut [u8; OUT_LEN]; 2]) {
        #[cfg(target_arch = "x86_64")]
        if x86::two_usable() {
            let flags = DERIVE_KEY_MATERIAL | CHUNK_START | CHUNK_END | ROOT;
            // SAFETY: `two_usable` has detected AVX2.
            return unsafe { x86::compress_two(&self.0, material, BLOCK_LEN as u32, flags, keys) };
        }
        for (material, key) in material.into_iter().zip(keys) {
            self.derive(material, key);
        }
    }

    /// The same with the material in pieces and output of any length.
    pub(super) fn hasher(&self) -> Hasher {
        Hasher::with_key(&self.0, DERIVE_KEY_MATERIAL)
    }
}

/// Incremental BLAKE3 hasher.
pub(super) struct Hasher {
    chunk: Chunk,
    key: Words,
    /// Chaining values of completed subtrees, largest first. 54 levels cover
    /// 2^64 bytes of input.
    cv_stack: [Words; 54],
    cv_stack_len: u8,
    flags: u32,
}

impl Drop for Hasher {
    fn drop(&mut self) {
        // The chunk wipes itself.
        wipe(&mut self.key);
        for cv in &mut self.cv_stack[..usize::from(self.cv_stack_len)] {
            wipe(cv);
        }
    }
}

impl Hasher {
    fn with_key(key: &Words, flags: u32) -> Self {
        Self {
            chunk: Chunk::new(key, 0, flags),
            key: *key,
            cv_stack: [[0; 8]; 54],
            cv_stack_len: 0,
            flags,
        }
    }

    /// The plain hash function.
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self::with_key(&IV, 0)
    }

    /// Closes the current chunk, which is full and not the last, and merges
    /// completed subtrees: one merge per trailing zero bit of the number of
    /// chunks so far.
    fn close_chunk(&mut self) {
        let mut chunks = self.chunk.counter + 1;
        let mut cv = [0; 8];
        self.chunk.node().chaining_value(&mut cv);
        while chunks & 1 == 0 {
            self.cv_stack_len -= 1;
            let left = &self.cv_stack[usize::from(self.cv_stack_len)];
            let mut block = parent_block(left, &cv);
            self.parent(&block).chaining_value(&mut cv);
            wipe(&mut block);
            chunks >>= 1;
        }
        self.cv_stack[usize::from(self.cv_stack_len)] = cv;
        self.cv_stack_len += 1;
        wipe(&mut cv);
        let counter = self.chunk.counter + 1;
        self.chunk.restart(&self.key, counter);
    }

    fn parent<'a>(&'a self, block: &'a Block) -> Node<'a> {
        Node {
            cv: &self.key,
            block,
            counter: 0,
            block_len: BLOCK_LEN as u32,
            flags: PARENT | self.flags,
        }
    }

    pub(super) fn update(&mut self, mut input: &[u8]) -> &mut Self {
        while !input.is_empty() {
            // A full chunk is only closed once more input arrives, so that
            // the last chunk can still become the root.
            if self.chunk.len() == CHUNK_LEN {
                self.close_chunk();
            }
            let take = (CHUNK_LEN - self.chunk.len()).min(input.len());
            self.chunk.update(&input[..take]);
            input = &input[take..];
        }
        self
    }

    /// The 32-byte hash of the input so far.
    #[cfg(test)]
    pub(super) fn finalize(&self) -> [u8; OUT_LEN] {
        let mut out = [0u8; OUT_LEN];
        self.finalize_into(&mut out);
        out
    }

    /// The hash of the input so far, as many bytes of it as `out` holds
    /// (BLAKE3's extendable output; the first 32 are the ordinary hash).
    pub(super) fn finalize_into(&self, out: &mut [u8]) {
        let mut level = usize::from(self.cv_stack_len);
        if level == 0 {
            return self.chunk.node().root_into(out);
        }
        // Fold the current chunk with every subtree on the stack, right to left.
        let mut cv = [0; 8];
        self.chunk.node().chaining_value(&mut cv);
        while level > 0 {
            level -= 1;
            let mut block = parent_block(&self.cv_stack[level], &cv);
            if level > 0 {
                self.parent(&block).chaining_value(&mut cv);
            } else {
                self.parent(&block).root_into(out);
            }
            wipe(&mut block);
        }
        wipe(&mut cv);
    }
}

#[cfg(test)]
#[path = "blake3_vectors.rs"]
mod vectors;

#[cfg(test)]
mod tests {
    use super::vectors::{CASES, CONTEXT, KEY};
    use super::*;

    /// The context key of the test vectors, computed by the compiler.
    const VECTORS: DeriveKey = DeriveKey::new(CONTEXT);

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn input(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn keyed() -> Hasher {
        Hasher::with_key(&key_words(KEY), KEYED_HASH)
    }

    /// Every official test vector: 35 input lengths from 0 to 102400 B, three
    /// modes, 131 bytes of extended output each, fed in one piece.
    #[test]
    fn official_test_vectors_all_modes_with_extended_output() {
        assert_eq!(CASES.len(), 35);
        for case in CASES {
            let data = input(case.input_len);
            let mut out = [0u8; 131];

            Hasher::new().update(&data).finalize_into(&mut out);
            assert_eq!(hex(&out), case.hash, "hash, len {}", case.input_len);
            assert_eq!(hex(&hash(&data)), case.hash[..64]);

            keyed().update(&data).finalize_into(&mut out);
            assert_eq!(hex(&out), case.keyed_hash, "keyed, len {}", case.input_len);
            let mut mac = [0; OUT_LEN];
            keyed_hash(KEY, &data, &mut mac);
            assert_eq!(hex(&mac), case.keyed_hash[..64]);

            VECTORS.hasher().update(&data).finalize_into(&mut out);
            assert_eq!(
                hex(&out),
                case.derive_key,
                "derive_key, len {}",
                case.input_len
            );
            let mut key = [0; OUT_LEN];
            VECTORS.derive(&data, &mut key);
            assert_eq!(hex(&key), case.derive_key[..64]);
        }
    }

    /// The same vectors with the input split at every position (short cases)
    /// or in irregular pieces (long ones), and output of every length: the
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
                let mut h = keyed();
                h.update(&data[..split]);
                h.update(&[]);
                h.update(&data[split..]);
                // Finalizing does not consume or disturb the state.
                assert_eq!(hex(&h.finalize()), case.keyed_hash[..64], "split {split}");
                assert_eq!(hex(&h.finalize()), case.keyed_hash[..64], "split {split}");
            }
            // Many small updates of varying size.
            let mut h = VECTORS.hasher();
            let (mut at, mut step) = (0usize, 1usize);
            while at < data.len() {
                let n = step.min(data.len() - at);
                h.update(&data[at..at + n]);
                at += n;
                step = step * 7 % 193 + 1;
            }
            for len in 0..=131 {
                let mut out = vec![0u8; len];
                h.finalize_into(&mut out);
                assert_eq!(hex(&out), case.derive_key[..2 * len], "len {}", case.input_len);
            }
        }
    }

    /// Two at once are the same as one after the other, for two that differ, and each
    /// goes where it belongs.
    #[test]
    fn two_keys_at_once_match_one_at_a_time() {
        for round in 0..200usize {
            let material: [Block; 2] = [0, 1].map(|lane| {
                let mut block = [0; BLOCK_LEN];
                VECTORS
                    .hasher()
                    .update(&[lane, round as u8])
                    .finalize_into(&mut block);
                block
            });
            let mut want = [[0; OUT_LEN]; 2];
            for (material, want) in material.iter().zip(&mut want) {
                VECTORS.derive(material, want);
            }
            let [mut a, mut b] = [[0; OUT_LEN]; 2];
            VECTORS.derive_two([&material[0], &material[1]], [&mut a, &mut b]);
            assert_eq!([a, b], want);
        }
    }

    /// A context key is the plain-mode hash of the string with the context
    /// flag; here for every length up to a chunk, against the general code.
    #[test]
    fn context_keys_match_the_hasher() {
        let text: String = (0..CHUNK_LEN).map(|i| char::from(b' ' + (i * 7 % 95) as u8)).collect();
        for len in 0..=CHUNK_LEN {
            let want = Hasher::with_key(&IV, DERIVE_KEY_CONTEXT)
                .update(text[..len].as_bytes())
                .finalize();
            assert_eq!(DeriveKey::new(&text[..len]).0, key_words(&want), "len {len}");
        }
    }

    /// The compression this CPU uses against the scalar one, on random states,
    /// blocks, counters, lengths and flags, one block and several at a time.
    #[test]
    fn compression_matches_the_scalar_code() {
        #[cfg(target_arch = "x86_64")]
        {
            println!("blake3 on AVX: {}", x86::usable());
            assert_eq!(x86::usable(), std::arch::is_x86_feature_detected!("avx"));
        }
        let mut seed = 0x5EED_B1A3_E3E3_0001u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed.wrapping_mul(0x2545_F491_4F6C_DD1D)
        };
        for n in 0..20_000usize {
            let cv: Words = std::array::from_fn(|_| (next() >> 32) as u32);
            let mut blocks = vec![[0u8; BLOCK_LEN]; n % 17];
            blocks.iter_mut().flatten().for_each(|b| *b = (next() >> 56) as u8);
            let (counter, len) = (next() >> (n % 64), (next() >> 57) as u32 % 65);
            let (flags, first) = ((next() >> 57) as u32, (next() >> 57) as u32);

            let (mut got, mut want) = (cv, cv);
            compress_blocks(&mut got, &blocks, counter, len, flags, first);
            compress_blocks_scalar(&mut want, &blocks, counter, len, flags, first);
            assert_eq!(got, want, "case {n}: {} blocks", blocks.len());

            if let Some(block) = blocks.first() {
                let (mut got, mut want) = ([0u8; 64], [1u8; 64]);
                compress_xof(&cv, block, counter, len, flags, &mut got);
                compress_xof_scalar(&cv, block, counter, len, flags, &mut want);
                assert_eq!(got, want, "case {n}: extended output");
            }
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
