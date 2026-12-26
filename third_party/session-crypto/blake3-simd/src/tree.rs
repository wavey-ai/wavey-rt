//! More than one chunk: the tree of chaining values, and what comes out at its root.

use crate::kernels::{Flags, Kernel, Lanes};
use crate::{Cv, Mode, BLOCK_LEN, CHUNK_LEN};
use secret_bytes::wipe;

const CHUNK_START: u8 = 1 << 0;
const CHUNK_END: u8 = 1 << 1;
const PARENT: u8 = 1 << 2;
const ROOT: u8 = 1 << 3;

/// How many chunks [`below_top`] takes at most. The more, the more parent nodes there are to
/// do at once; it needs room for two nodes for each on the stack.
pub(crate) const MOST: usize = 64;

/// Blocks of a chunk, of which the first may be the first of the chunk, and the last the last.
#[inline(always)]
pub(crate) fn chunk_flags(mode: Mode, starts: bool, ends: bool) -> Flags {
    Flags::new(
        mode.flags,
        if starts { CHUNK_START } else { 0 },
        if ends { CHUNK_END } else { 0 },
    )
}

/// The flags of a block of the context of a derivation, which is one chunk.
pub(crate) const fn context_flags(starts: bool, ends: bool) -> u32 {
    let start = if starts { CHUNK_START } else { 0 };
    let end = if ends { CHUNK_END | ROOT } else { 0 };
    (Mode::DERIVE_KEY_CONTEXT.flags | start | end) as u32
}

/// The only chunk of an input: its last block is the root.
#[inline(always)]
pub(crate) fn only_chunk_flags(mode: Mode, starts: bool) -> Flags {
    let first = if starts { CHUNK_START } else { 0 };
    Flags::new(mode.flags, first, CHUNK_END | ROOT)
}

#[inline(always)]
fn parent_flags(mode: Mode) -> Flags {
    Flags::new(mode.flags | PARENT, 0, 0)
}

/// The parent of two nodes. Not the root.
#[inline]
pub(crate) fn parent(kernel: Kernel, key: &Cv, mode: Mode, children: &[Cv; 2], out: &mut Cv) {
    kernel.chain(key, children.as_flattened(), 0, parent_flags(mode), out);
}

/// The parent of two nodes, which is the root: `out` gets as much as it has room for.
#[inline]
pub(crate) fn root(kernel: Kernel, key: &Cv, mode: Mode, children: &[Cv; 2], out: &mut [u8]) {
    let flags = Flags::new(mode.flags | PARENT, 0, ROOT);
    output(kernel, key, children.as_flattened(), flags, out);
}

/// The output of the root, which is one block: the same block again and again, with a
/// counter.
#[inline]
pub(crate) fn output(kernel: Kernel, cv: &Cv, block: &[u8], flags: Flags, out: &mut [u8]) {
    if let Ok(out) = <&mut Cv>::try_from(&mut *out) {
        return kernel.chain(cv, block, 0, flags, out);
    }
    let (whole, rest) = out.as_chunks_mut::<BLOCK_LEN>();
    let mut counter = 0;
    for out in whole {
        kernel.wide(cv, block, counter, flags, out);
        counter += 1;
    }
    if !rest.is_empty() {
        let mut last = [0; BLOCK_LEN];
        kernel.wide(cv, block, counter, flags, &mut last);
        rest.copy_from_slice(&last[..rest.len()]);
        wipe(&mut last);
    }
}

/// Compresses the lanes of `input`, `steps` blocks for each but the last, as many at once as
/// the kernel can, each into its entry of `out`. `counter` is that of the first, or `None`
/// if they have none.
fn level(
    kernel: Kernel,
    key: &Cv,
    mut input: &[u8],
    steps: usize,
    mut counter: Option<u64>,
    flags: Flags,
    mut out: &mut [Cv],
) {
    let stride = steps * BLOCK_LEN;
    debug_assert_eq!(out.len(), input.len().div_ceil(stride));
    loop {
        let last = input.len() - (out.len() - 1) * stride;
        let take = kernel.takes(out.len(), steps, last.div_ceil(BLOCK_LEN));
        let (now, later) = out.split_at_mut(take);
        let (these, rest) = input.split_at(input.len().min(take * stride));
        if let [out] = now {
            kernel.chain(key, these, counter.unwrap_or(0), flags, out);
        } else {
            kernel.side_by_side(&Lanes::new(key, these, steps, counter, flags), now);
        }
        if rest.is_empty() {
            return;
        }
        (input, out) = (rest, later);
        counter = counter.map(|counter| counter + take as u64);
    }
}

/// Room for nodes. Two of them are the block of their parent, and most are where a load of a
/// whole block does not go over the end of a cache line.
#[repr(align(64))]
pub(crate) struct Nodes<const N: usize>([Cv; N]);

impl<const N: usize> Nodes<N> {
    /// A constant, so that no build makes it somewhere else on the stack first.
    pub(crate) const EMPTY: Self = Self([[0; 32]; N]);

    #[inline]
    pub(crate) fn halves(&mut self) -> (&mut [Cv], &mut [Cv]) {
        self.0.split_at_mut(N / 2)
    }
}

/// The nodes of the chunks of `input`, one for each entry of `out`. `counter` is the number
/// of the first.
#[inline]
pub(crate) fn chunks(
    kernel: Kernel,
    key: &Cv,
    mode: Mode,
    input: &[u8],
    counter: u64,
    out: &mut [Cv],
) {
    let (steps, flags) = (CHUNK_LEN / BLOCK_LEN, chunk_flags(mode, true, true));
    level(kernel, key, input, steps, Some(counter), flags, out);
}

/// From the `nodes` of one level, a power of two of them, up the tree to `tops`, one or two;
/// or as they are, if there are no more. `room` is for as many as there are.
#[inline]
pub(crate) fn subtree<'a>(
    kernel: Kernel,
    key: &Cv,
    mode: Mode,
    mut nodes: &'a [Cv],
    tops: usize,
    mut room: &'a mut [Cv],
) -> &'a [Cv] {
    debug_assert!(nodes.len().is_power_of_two());
    while nodes.len() > tops {
        let (parents, later) = room.split_at_mut(nodes.len() / 2);
        let flags = parent_flags(mode);
        level(kernel, key, nodes.as_flattened(), 1, None, flags, parents);
        (nodes, room) = (parents, later);
    }
    nodes
}

/// The two nodes below the top of the tree over the chunks of `input`, of which there are
/// two to `N / 2`, and at most [`MOST`]. `counter` is the number of the first.
///
/// The tree is the one that BLAKE3 has: the nodes of a level in pairs from the left, and one
/// that is left over goes up as it is. `nodes` has all levels one behind the other.
#[inline]
pub(crate) fn below_top<'a, const N: usize>(
    kernel: Kernel,
    key: &Cv,
    mode: Mode,
    input: &[u8],
    counter: u64,
    nodes: &'a mut Nodes<N>,
) -> &'a [Cv; 2] {
    let mut count = input.len().div_ceil(CHUNK_LEN);
    assert!(1 < count && count <= N / 2);
    chunks(kernel, key, mode, input, counter, &mut nodes.0[..count]);
    let mut nodes = &mut nodes.0[..];
    while count > 2 {
        let (children, parents) = nodes.split_at_mut(count);
        let (pairs, single) = children.as_chunks::<2>();
        let blocks = pairs.as_flattened().as_flattened();
        level(
            kernel,
            key,
            blocks,
            1,
            None,
            parent_flags(mode),
            &mut parents[..pairs.len()],
        );
        if let [single] = single {
            parents[pairs.len()] = *single;
        }
        nodes = parents;
        count = count.div_ceil(2);
    }
    nodes.first_chunk().expect("two nodes")
}
