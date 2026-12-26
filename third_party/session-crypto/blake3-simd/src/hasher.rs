//! Input in pieces.

use crate::kernels::Kernel;
use crate::portable::IV_BYTES;
use crate::tree::{self, chunk_flags, only_chunk_flags, Nodes, MOST};
use crate::{Cv, Mode, BLOCK_LEN, CHUNK_LEN, FEW, SOME, STACK};
use core::mem::MaybeUninit;
use core::ops::Range;
use secret_bytes::{wipe, wipe_registers, wipe_slice, with_clean_stack};

/// So many subtrees can wait for their neighbour: 2^54 chunks are 2^64 bytes, more than anybody
/// has.
const LEVELS: usize = 54;

/// BLAKE3 for input that comes in pieces, with output of any length.
///
/// ```
/// use blake3_simd::Hasher;
///
/// let mut hasher = Hasher::keyed(&[7; 32]);
/// hasher.update(b"in one part ").update(b"or in several");
/// let mut out = [0; 100];
/// hasher.finalize(&mut out);
/// ```
///
/// Where a piece has whole chunks (1024 bytes, counted from the start of the input), those are
/// hashed side by side; small pieces are not, and neither is the end of the input. All of it at
/// once is better given to [`crate::keyed_hash`] or [`crate::DeriveKey::derive_parts`]. A
/// `Hasher` is wiped when it is dropped; a move leaves a copy behind.
pub struct Hasher {
    /// The chaining value of the current chunk without `block`.
    cv: Cv,
    /// What is not compressed yet: at the end of the chunk it needs other flags. Zeroes
    /// behind it are not needed.
    block: [u8; BLOCK_LEN],
    len: u8,
    /// How many blocks of the chunk are in `cv`.
    blocks: u8,
    /// How many are on the stack, and how many were at most.
    depth: u8,
    deepest: u8,
    mode: Mode,
    /// The number of the current chunk.
    chunk: u64,
    key: Cv,
    /// The nodes of whole subtrees, from the left. Two of the same size wait to be merged until
    /// it is certain that their parent is not the root, which is made in another way: see
    /// [`Self::merge`]. (The crate `blake3` merges late for the same reason.) So if there is
    /// nothing in the current chunk, there are none here, or two at least. Of the first
    /// `deepest` there is something in each.
    stack: [MaybeUninit<Cv>; LEVELS],
}

impl Hasher {
    /// The hash function.
    #[must_use]
    pub fn new() -> Self {
        Self::with(&IV_BYTES, Mode::HASH)
    }

    /// The keyed hash.
    #[must_use]
    pub fn keyed(key: &[u8; 32]) -> Self {
        /// The key goes through the registers to where it is kept. They are cleared when this is
        /// dropped, and not by a line behind the call: the `Hasher` would then be a variable of
        /// this function, and be copied to the caller afterwards, from a place on the stack that
        /// nobody wipes, and through the registers again.
        struct ClearedAfterwards;
        impl Drop for ClearedAfterwards {
            #[inline(always)]
            fn drop(&mut self) {
                wipe_registers();
            }
        }
        let _registers = ClearedAfterwards;
        Self::with(key, Mode::KEYED_HASH)
    }

    #[inline]
    pub(crate) fn with(key: &Cv, mode: Mode) -> Self {
        Self {
            cv: *key,
            block: [0; BLOCK_LEN],
            len: 0,
            blocks: 0,
            depth: 0,
            deepest: 0,
            mode,
            chunk: 0,
            key: *key,
            stack: [const { MaybeUninit::uninit() }; LEVELS],
        }
    }

    /// More input.
    pub fn update(&mut self, input: &[u8]) -> &mut Self {
        self.update_with(Kernel::detected(), input);
        self
    }

    #[inline(always)]
    pub(crate) fn update_with(&mut self, kernel: Kernel, input: &[u8]) {
        let len = self.in_chunk();
        if len + input.len() <= CHUNK_LEN && (len > 0 || self.chunk == 0) {
            // It stays in the chunk that has been begun, or that is the first.
            if input.len() <= BLOCK_LEN - usize::from(self.len) {
                self.keep(input);
            } else {
                self.part_of_chunk(kernel, input);
                kernel.wipe_stack();
            }
        } else if input.len() <= CHUNK_LEN {
            with_clean_stack::<{ STACK.one }, _>(|| self.take(kernel, input));
        } else if input.len() <= FEW * CHUNK_LEN {
            with_clean_stack::<{ STACK.few }, _>(|| self.take(kernel, input));
        } else if input.len() <= SOME * CHUNK_LEN {
            with_clean_stack::<{ STACK.some }, _>(|| self.take(kernel, input));
        } else {
            with_clean_stack::<{ STACK.many }, _>(|| self.take(kernel, input));
        }
        wipe_registers();
    }

    /// The hash of the input so far, as many bytes of it as `out` holds. The first 32 are
    /// the usual hash; the longer output starts with the shorter one. More input may follow.
    #[inline(never)]
    pub fn finalize(&self, out: &mut [u8]) {
        self.finalize_with(Kernel::detected(), out);
    }

    #[inline(always)]
    pub(crate) fn finalize_with(&self, kernel: Kernel, out: &mut [u8]) {
        if self.chunk == 0 {
            if let Ok(out) = <&mut Cv>::try_from(&mut *out) {
                // The short way, as for input in one piece.
                let flags = only_chunk_flags(self.mode, self.blocks == 0);
                kernel.chain(&self.cv, self.kept(), 0, flags, out);
                return kernel.wipe_stack();
            }
        }
        with_clean_stack::<{ STACK.one }, _>(|| self.root(kernel, out));
        wipe_registers();
    }

    /// How many bytes of the current chunk there are.
    #[inline(always)]
    fn in_chunk(&self) -> usize {
        BLOCK_LEN * usize::from(self.blocks) + usize::from(self.len)
    }

    /// Adds to the block, which has room.
    #[inline(always)]
    fn keep(&mut self, input: &[u8]) {
        let len = usize::from(self.len);
        self.block[len..len + input.len()].copy_from_slice(input);
        self.len += input.len() as u8;
    }

    /// More input than fits into the current chunk, or the first of one that is not the first of
    /// all. This and the functions that it calls leave what they like on the stack, for
    /// `update_with` to wipe.
    fn take(&mut self, kernel: Kernel, mut input: &[u8]) {
        while !input.is_empty() {
            // From here on it is certain that more input follows what is there.
            if self.in_chunk() == CHUNK_LEN {
                let mut node = [0; 32];
                self.end_of_chunk(kernel, &mut node);
                self.push(&node, 1);
                (self.cv, self.blocks, self.len) = (self.key, 0, 0);
            }
            self.merge(kernel);
            let len = self.in_chunk();
            if len == 0 && input.len() >= CHUNK_LEN {
                // The first chunk could be the only one, and the root then: `update_with` keeps
                // one that is.
                debug_assert!(self.chunk > 0 || input.len() > CHUNK_LEN);
                // Up to where a subtree of the largest size begins.
                let most = MOST - (self.chunk % MOST as u64) as usize;
                let chunks = (input.len() / CHUNK_LEN).min(most);
                let (now, rest) = input.split_at(chunks * CHUNK_LEN);
                self.chunks(kernel, now);
                input = rest;
            } else {
                let (now, rest) = input.split_at(input.len().min(CHUNK_LEN - len));
                self.part_of_chunk(kernel, now);
                input = rest;
            }
        }
    }

    /// Whole chunks, up to [`MOST`]; if it is the only one there is, more input follows. No
    /// more of the stack is needed than [`STACK`] says for as many.
    fn chunks(&mut self, kernel: Kernel, input: &[u8]) {
        match input.len() / CHUNK_LEN {
            1 => {
                let mut node = [0; 32];
                let flags = chunk_flags(self.mode, true, true);
                kernel.chain(&self.key, input, self.chunk, flags, &mut node);
                self.push(&node, 1);
            }
            2..=FEW => self.subtrees::<{ 2 * FEW }>(kernel, input),
            ..=SOME => self.subtrees::<{ 2 * SOME }>(kernel, input),
            _ => self.subtrees::<{ 2 * MOST }>(kernel, input),
        }
    }

    /// Two whole chunks to `N / 2`: all of them side by side, and then the parents of each
    /// subtree. Never a part of its caller, which has less of the stack wiped for fewer.
    #[inline(never)]
    fn subtrees<const N: usize>(&mut self, kernel: Kernel, input: &[u8]) {
        let (key, mode) = (&{ self.key }, self.mode);
        let mut nodes = Nodes::<N>::EMPTY;
        let (chunks, room) = nodes.halves();
        let chunks = &mut chunks[..input.len() / CHUNK_LEN];
        tree::chunks(kernel, key, mode, input, self.chunk, chunks);
        let mut chunks = &*chunks;
        while !chunks.is_empty() {
            // The largest subtree that begins here.
            let size = 1 << chunks.len().ilog2().min(self.chunk.trailing_zeros());
            let (now, later) = chunks.split_at(size);
            // With nothing before it, its top may be the root: so the two nodes below that.
            let tops = if self.chunk == 0 { 2 } else { 1 };
            let tops = tree::subtree(kernel, key, mode, now, tops, room);
            // One node of the whole size or two of half of it, without a division: that takes long,
            // and `tests/trace.rs` cannot know that this one would be of public numbers.
            let each = size >> (tops.len() - 1);
            for top in tops {
                self.merge(kernel);
                self.push(top, each);
            }
            chunks = later;
        }
    }

    /// The hash of `input`, which is all of it, and more than [`MOST`] chunks.
    pub(crate) fn all(&mut self, kernel: Kernel, input: &[u8], out: &mut [u8]) {
        let (whole, last) =
            input.split_at((input.len() - 1) / (MOST * CHUNK_LEN) * MOST * CHUNK_LEN);
        for input in whole.chunks(MOST * CHUNK_LEN) {
            self.chunks(kernel, input);
        }
        self.merge(kernel);
        let mut node = [0; 32];
        self.node(kernel, last, &mut node);
        self.fold(kernel, node, self.depth, out);
    }

    /// The node over the next chunks, up to [`MOST`]. Never a part of [`Self::all`]: the 4 kB
    /// that it needs for nodes would be there while [`Self::subtrees`] needs as many.
    #[inline(never)]
    fn node(&self, kernel: Kernel, input: &[u8], node: &mut Cv) {
        let (key, mode) = (&self.key, self.mode);
        if input.len() <= CHUNK_LEN {
            kernel.chain(key, input, self.chunk, chunk_flags(mode, true, true), node);
        } else {
            let mut nodes = Nodes::<{ 2 * MOST }>::EMPTY;
            let top = tree::below_top(kernel, key, mode, input, self.chunk, &mut nodes);
            tree::parent(kernel, key, mode, top, node);
        }
    }

    /// Puts the node over the next `chunks` chunks on the stack, on which nothing waits that
    /// [`Self::merge`] could merge.
    #[inline(always)]
    fn push(&mut self, node: &Cv, chunks: usize) {
        self.stack[usize::from(self.depth)].write(*node);
        self.depth += 1;
        self.deepest = self.deepest.max(self.depth);
        self.chunk += chunks as u64;
    }

    /// Merges what is waiting, as more input follows: then there is one node for each bit of
    /// the number of chunks.
    #[inline(always)]
    fn merge(&mut self, kernel: Kernel) {
        while u32::from(self.depth) > self.chunk.count_ones() {
            let left = usize::from(self.depth) - 2;
            let mut node = [0; 32];
            let children = self.waiting(left..left + 2).first_chunk().expect("two");
            tree::parent(kernel, &self.key, self.mode, children, &mut node);
            self.stack[left].write(node);
            self.depth -= 1;
        }
    }

    /// These nodes of the stack.
    #[inline(always)]
    fn waiting(&self, nodes: Range<usize>) -> &[Cv] {
        let nodes = &self.stack[..usize::from(self.deepest)][nodes];
        // SAFETY: the first `deepest` have been written.
        unsafe { core::slice::from_raw_parts(nodes.as_ptr().cast(), nodes.len()) }
    }

    /// Input that fits into the current chunk. The last block of it is kept. A part of its
    /// caller, as [`Self::compress`] is: what those leave on the stack is what the kernel
    /// does.
    #[inline(always)]
    fn part_of_chunk(&mut self, kernel: Kernel, mut input: &[u8]) {
        if self.len > 0 {
            let room = BLOCK_LEN - usize::from(self.len);
            let (now, rest) = input.split_at(input.len().min(room));
            self.keep(now);
            input = rest;
            if input.is_empty() {
                return;
            }
            self.compress(kernel, None);
        }
        let (now, last) = input.split_at((input.len() - 1) / BLOCK_LEN * BLOCK_LEN);
        if !now.is_empty() {
            self.compress(kernel, Some(now));
        }
        self.keep(last);
    }

    /// Compresses whole blocks that are not the last of the chunk: those given, or the one
    /// that was kept.
    #[inline(always)]
    fn compress(&mut self, kernel: Kernel, input: Option<&[u8]>) {
        let input = input.unwrap_or(&self.block);
        let flags = chunk_flags(self.mode, self.blocks == 0, false);
        let mut next = [0; 32];
        kernel.chain(&self.cv, input, self.chunk, flags, &mut next);
        self.blocks += (input.len() / BLOCK_LEN) as u8;
        self.cv = next;
        wipe(&mut next);
        self.len = 0;
    }

    /// What is left of the current chunk.
    #[inline(always)]
    fn kept(&self) -> &[u8] {
        &self.block[..usize::from(self.len)]
    }

    /// The node of the current chunk.
    fn end_of_chunk(&self, kernel: Kernel, node: &mut Cv) {
        let flags = chunk_flags(self.mode, self.blocks == 0, true);
        kernel.chain(&self.cv, self.kept(), self.chunk, flags, node);
    }

    fn root(&self, kernel: Kernel, out: &mut [u8]) {
        if self.chunk == 0 {
            let flags = only_chunk_flags(self.mode, self.blocks == 0);
            return tree::output(kernel, &self.cv, self.kept(), flags, out);
        }
        let (mut node, mut before) = ([0; 32], self.depth);
        if self.in_chunk() > 0 {
            self.end_of_chunk(kernel, &mut node);
        } else {
            before -= 1;
            node = self.waiting(usize::from(before)..usize::from(self.depth))[0];
        }
        self.fold(kernel, node, before, out);
    }

    /// The hash, if `node` is that of all that comes after the first `before` nodes of the
    /// stack. Those are one or more.
    fn fold(&self, kernel: Kernel, node: Cv, before: u8, out: &mut [u8]) {
        let (first, others) = self
            .waiting(0..usize::from(before))
            .split_first()
            .expect("one");
        let mut children = [[0; 32], node];
        for left in others.iter().rev() {
            children[0] = *left;
            let mut node = [0; 32];
            tree::parent(kernel, &self.key, self.mode, &children, &mut node);
            children[1] = node;
        }
        children[0] = *first;
        tree::root(kernel, &self.key, self.mode, &children, out);
    }
}

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Hasher {
    fn drop(&mut self) {
        wipe(&mut self.cv);
        wipe(&mut self.block);
        wipe(&mut self.key);
        wipe_slice(&mut self.stack[..usize::from(self.deepest)]);
    }
}

/// Does not say what is in it.
impl core::fmt::Debug for Hasher {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Hasher(..)")
    }
}
