//! Hash trees, one-time signatures (WOTS+), few-time signatures (FORS), and the tower
//! of trees that signs them: FIPS 205 sections 5 to 8, for signing. What a verifier
//! does is in `verify.rs`.
//!
//! # Many at a time
//!
//! A signature takes 2.2 million calls of the compression function, and 2 million of
//! them are steps in the chains of the one-time keys that are the leaves of the 7
//! trees of 512. So the lanes of an engine are the leaves: `L` neighbours, and in
//! each the same chain. All lanes always take 15 steps, and nothing has to be moved
//! from one lane to another.
//!
//! # What is secret
//!
//! `SK.seed` and what PRF makes of it, and the values in the chains and leaves of
//! trees that a signature does not show. Which leaf and which step are in the
//! signature is public. So is every root: a verifier computes it.

use crate::hash::{
    bytes, lane, side_by_side, Address, Kind, Message, Node, Seed, CHAINS, FORS_TREES,
};
use crate::sha256::{Chains, Engine, Lanes};
use crate::signature::{ForsSignature, LayerSignature};
use secret_bytes::memcheck;

/// The height of the trees that are on top of each other, `h'`.
pub const HEIGHT: usize = 9;
/// The height of a tree of FORS, `a`.
pub const FORS_HEIGHT: usize = 12;

const LEAVES: usize = 1 << HEIGHT;

/// The engine, and the key.
#[derive(Clone, Copy)]
pub struct Signer<'a, E> {
    pub engine: E,
    pub seed: &'a Seed,
    /// `SK.seed`.
    pub secret: &'a Node,
}

/// Which leaf the signature shows, and where the neighbours of its way to the root
/// go.
type Way<'a> = Option<(u32, &'a mut [[u8; 16]])>;

/// The secret values of an address in each lane: PRF.
fn secrets<E: Engine<L>, const L: usize>(
    signer: Signer<E>,
    address: impl Fn(usize) -> Address,
) -> Lanes<L, 4> {
    let mut message = Message::<L, 16>::new(1);
    message.set_node(0, &side_by_side(|_| *signer.secret));
    for lane in 0..L {
        message.set_address(lane, &address(lane));
    }
    message.hash(signer.engine, signer.seed)
}

/// Hashes the nodes of a tree at one height to their root, in place. `at` is the
/// address of the first of them, whose number is a power of two.
fn root<E: Engine<L>, const L: usize>(
    signer: Signer<E>,
    at: &Address,
    nodes: &mut [Node],
    mut way: Way,
) -> Node {
    let mut message = Message::<L, 16>::new(2);
    let (mut address, mut count) = (*at, nodes.len());
    while count > 1 {
        if let Some((leaf, neighbours)) = way {
            let (first, rest) = neighbours.split_first_mut().expect("one for each height");
            *first = bytes(nodes[leaf as usize ^ 1]);
            way = Some((leaf >> 1, rest));
        }
        count /= 2;
        address.chain_or_height += 1;
        address.step_or_index /= 2;
        // Not with `step_by`, which divides.
        let mut first = 0;
        while first < count {
            for lane in 0..L {
                let mut address = address;
                address.step_or_index += (first + lane) as u32;
                message.set_address(lane, &address);
            }
            // In the lanes that are too many it does not matter what is hashed.
            let child =
                |lane: usize, which| nodes[(2 * (first + lane) + which) & (nodes.len() - 1)];
            message.set_node(0, &side_by_side(|lane| child(lane, 0)));
            message.set_node(1, &side_by_side(|lane| child(lane, 1)));
            let parents = message.hash(signer.engine, signer.seed);
            for (l, node) in nodes[first..count].iter_mut().take(L).enumerate() {
                *node = lane(&parents, l);
            }
            first += L;
        }
    }
    nodes[0]
}

/// The public keys of all one-time keys of a tree: its leaves.
fn wots_public_keys<E: Engine<L>, const L: usize>(
    signer: Signer<E>,
    layer: u8,
    tree: u64,
    leaves: &mut [Node; LEAVES],
) {
    let mut ends = Message::<L, 160>::new(CHAINS);
    let mut chains = Chains::<L>::new();
    for (n, leaves) in leaves.as_chunks_mut::<L>().0.iter_mut().enumerate() {
        let address = |kind, lane, chain| Address {
            layer,
            tree,
            kind,
            key_pair: (n * L + lane) as u32,
            chain_or_height: chain as u32,
            step_or_index: 0,
        };
        for chain in 0..CHAINS {
            chains.value = secrets(signer, |lane| address(Kind::WotsSecret, lane, chain));
            for lane in 0..L {
                address(Kind::WotsHash, lane, chain).put_in(&mut chains, lane);
            }
            signer.engine.chain(&signer.seed.0, &mut chains, 15);
            ends.set_node(chain, &chains.value);
        }
        for lane in 0..L {
            ends.set_address(lane, &address(Kind::WotsPublicKey, lane, 0));
        }
        let keys = ends.hash(signer.engine, signer.seed);
        for (l, leaf) in leaves.iter_mut().enumerate() {
            *leaf = lane(&keys, l);
        }
    }
}

/// How many steps from the secret to what the signature of `message` shows, for each
/// chain: `base_2b` with 4 bits, and the checksum.
pub fn digits(message: &Node) -> [u8; CHAINS] {
    let mut digits = [0; CHAINS];
    let (of_message, of_sum) = digits.split_at_mut(32);
    let mut sum = 0;
    for (i, digit) in of_message.iter_mut().enumerate() {
        *digit = (message[i / 8] >> (28 - 4 * (i % 8))) as u8 & 15;
        sum += u32::from(15 - *digit);
    }
    for (digit, shift) in of_sum.iter_mut().zip([8, 4, 0]) {
        *digit = (sum >> shift) as u8 & 15;
    }
    digits
}

/// Walks each of the chains of a one-time key from step `from` to step `to`, which are
/// public. A lane that has come to an end takes the next chain.
pub fn walk<E: Engine<L>, const L: usize>(
    engine: E,
    seed: &Seed,
    key: &Address,
    values: &mut [Node; CHAINS],
    from: &[u8; CHAINS],
    to: &[u8; CHAINS],
) {
    let mut chains = Chains::<L>::new();
    let mut waiting = (0..CHAINS).filter(|i| from[*i] < to[*i]);
    // Which chain is in each lane, and how many steps are left: none if the lane is
    // empty. Not an `Option`: the compiler reads what would be in it before it asks
    // whether there is anything, and that can be a word of a chain that was there.
    let mut lanes = [(0, 0); L];
    loop {
        for (l, (chain, left)) in lanes.iter_mut().enumerate() {
            if *left > 0 {
                continue;
            }
            let Some(next) = waiting.next() else {
                break;
            };
            let mut address = *key;
            address.chain_or_height = next as u32;
            address.step_or_index = u32::from(from[next]);
            address.put_in(&mut chains, l);
            for (to, from) in chains.value.0.iter_mut().zip(values[next]) {
                to[l] = from;
            }
            (*chain, *left) = (next, u32::from(to[next] - from[next]));
        }
        let left = lanes.iter().map(|(_, left)| *left);
        let Some(steps) = left.filter(|left| *left > 0).min() else {
            break;
        };
        engine.chain(&seed.0, &mut chains, steps);
        for (l, (chain, left)) in lanes.iter_mut().enumerate() {
            if *left > 0 {
                *left -= steps;
                if *left == 0 {
                    values[*chain] = lane(&chains.value, l);
                }
            }
        }
    }
}

/// The ends of the chains that sign `message`: `wots_sign`.
fn wots_sign<E: Engine<L>, const L: usize>(
    signer: Signer<E>,
    key: &Address,
    message: &Node,
    signature: &mut [[u8; 16]],
) {
    let mut values = [[0; 4]; CHAINS];
    for (n, values) in values.chunks_mut(L).enumerate() {
        let made = secrets(signer, |lane| Address {
            kind: Kind::WotsSecret,
            chain_or_height: (n * L + lane) as u32,
            ..*key
        });
        for (l, value) in values.iter_mut().enumerate() {
            *value = lane(&made, l);
        }
    }
    let to = digits(message);
    walk(
        signer.engine,
        signer.seed,
        key,
        &mut values,
        &[0; CHAINS],
        &to,
    );
    for (to, from) in signature.iter_mut().zip(values) {
        *to = bytes(from);
    }
}

/// The root of a tree, and if something is to be signed the signature by one of its
/// leaves: `xmss_node` and `xmss_sign`.
#[inline(never)]
pub fn xmss<E: Engine<L>, const L: usize>(
    signer: Signer<E>,
    layer: u8,
    tree: u64,
    sign: Option<(&Node, u32, &mut LayerSignature)>,
) -> Node {
    let mut leaves = [[0; 4]; LEAVES];
    wots_public_keys(signer, layer, tree, &mut leaves);
    let mut address = Address {
        layer,
        tree,
        kind: Kind::WotsHash,
        key_pair: 0,
        chain_or_height: 0,
        step_or_index: 0,
    };
    let way = sign.map(|(message, leaf, signature)| {
        let (chains, neighbours) = signature.split_at_mut(CHAINS);
        address.key_pair = leaf;
        wots_sign(signer, &address, message, chains);
        (leaf, neighbours)
    });
    address.kind = Kind::Tree;
    address.key_pair = 0;
    let mut root = root(signer, &address, &mut leaves, way);
    // Whoever verifies a signature computes it.
    memcheck::mark_public(&mut root);
    root
}

/// The signature with a few-time key, and its public key: `fors_sign` and
/// `fors_pkFromSig`. The tree of 4096 leaves is done in eight parts, and then what is
/// above them.
#[inline(never)]
pub fn fors_sign<E: Engine<L>, const L: usize>(
    signer: Signer<E>,
    tree: u64,
    key_pair: u32,
    which: &[u32; FORS_TREES],
    signature: &mut [ForsSignature],
) -> Node {
    let mut nodes = [[0; 4]; LEAVES];
    let mut roots = Message::<1, 64>::new(FORS_TREES);
    let at = |kind, height, index| Address {
        layer: 0,
        tree,
        kind,
        key_pair,
        chain_or_height: height as u32,
        step_or_index: index as u32,
    };
    for (n, (signature, chosen)) in signature.iter_mut().zip(which).enumerate() {
        let (secret, neighbours) = signature.split_at_mut(1);
        let (below, above) = neighbours.split_at_mut(HEIGHT);
        let mut tops = [[0; 4]; 1 << (FORS_HEIGHT - HEIGHT)];
        let (part_of_it, leaf_of_it) = (*chosen as usize / LEAVES, *chosen as usize % LEAVES);
        for (part, top) in tops.iter_mut().enumerate() {
            let first = (n << FORS_HEIGHT) + part * LEAVES;
            for (m, nodes) in nodes.as_chunks_mut::<L>().0.iter_mut().enumerate() {
                let index = |lane| first + m * L + lane;
                let made = secrets(signer, |lane| at(Kind::ForsSecret, 0, index(lane)));
                if part == part_of_it && m == leaf_of_it / L {
                    secret[0] = bytes(lane(&made, leaf_of_it % L));
                }
                let mut message = Message::<L, 16>::new(1);
                message.set_node(0, &made);
                for lane in 0..L {
                    message.set_address(lane, &at(Kind::ForsTree, 0, index(lane)));
                }
                let leaves = message.hash(signer.engine, signer.seed);
                for (l, node) in nodes.iter_mut().enumerate() {
                    *node = lane(&leaves, l);
                }
            }
            let way = (part == part_of_it).then_some((leaf_of_it as u32, &mut *below));
            *top = root(signer, &at(Kind::ForsTree, 0, first), &mut nodes, way);
        }
        let first = n << (FORS_HEIGHT - HEIGHT);
        let way = Some((part_of_it as u32, above));
        let top = root(signer, &at(Kind::ForsTree, HEIGHT, first), &mut tops, way);
        roots.set_node(n, &side_by_side(|_| top));
    }
    roots.set_address(0, &at(Kind::ForsRoots, 0, 0));
    let mut key = roots.hash_one(signer.engine, signer.seed);
    // Whoever verifies the signature computes it.
    memcheck::mark_public(&mut key);
    key
}
