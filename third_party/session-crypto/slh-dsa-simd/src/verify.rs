//! Verifying: FIPS 205 algorithm 20 and what it uses. Nothing here is secret.

use crate::hash::{
    bytes, h_msg, lane, node, side_by_side, Address, Kind, Message, Node, Seed, CHAINS, FORS_TREES,
};
use crate::sha256::Engine;
use crate::signature::{split, ForsSignature, LayerSignature};
use crate::tree::{digits, walk, FORS_HEIGHT, HEIGHT};
use crate::{PUBLIC_KEY_LEN, SIGNATURE_LEN};

/// The public key of a one-time key that has made this signature: `wots_pkFromSig`.
fn wots_public_key<E: Engine<L>, const L: usize>(
    engine: E,
    seed: &Seed,
    key: &Address,
    signature: &[[u8; 16]],
    message: &Node,
) -> Node {
    let mut values = [[0; 4]; CHAINS];
    for (to, from) in values.iter_mut().zip(signature) {
        *to = node(from);
    }
    walk(
        engine,
        seed,
        key,
        &mut values,
        &digits(message),
        &[15; CHAINS],
    );
    let mut ends = Message::<1, 160>::new(CHAINS);
    for (i, value) in values.iter().enumerate() {
        ends.set_node(i, &side_by_side(|_| *value));
    }
    ends.set_address(
        0,
        &Address {
            kind: Kind::WotsPublicKey,
            ..*key
        },
    );
    ends.hash_one(engine, seed)
}

/// The root of a tree of which leaf `leaf` has made this signature: `xmss_pkFromSig`.
fn xmss_root<E: Engine<L>, const L: usize>(
    engine: E,
    seed: &Seed,
    (layer, tree, leaf): (u8, u64, u32),
    signature: &LayerSignature,
    message: &Node,
) -> Node {
    let (chains, neighbours) = signature.split_at(CHAINS);
    let mut address = Address {
        layer,
        tree,
        kind: Kind::WotsHash,
        key_pair: leaf,
        chain_or_height: 0,
        step_or_index: 0,
    };
    let mut on_the_way = wots_public_key(engine, seed, &address, chains, message);
    address.kind = Kind::Tree;
    address.key_pair = 0;
    let mut pair = Message::<1, 16>::new(2);
    for (height, neighbour) in neighbours.iter().enumerate() {
        let at = leaf >> height;
        address.chain_or_height = height as u32 + 1;
        address.step_or_index = at >> 1;
        pair.set_address(0, &address);
        pair.set_node((at & 1) as usize, &side_by_side(|_| on_the_way));
        pair.set_node((at & 1 ^ 1) as usize, &side_by_side(|_| node(neighbour)));
        on_the_way = pair.hash_one(engine, seed);
    }
    on_the_way
}

/// The public key of a few-time key that has made this signature: `fors_pkFromSig`.
/// The lanes are the trees.
fn fors_public_key<E: Engine<L>, const L: usize>(
    engine: E,
    seed: &Seed,
    tree: u64,
    key_pair: u32,
    which: &[u32; FORS_TREES],
    signature: &[ForsSignature],
) -> Node {
    let mut address = Address {
        layer: 0,
        tree,
        kind: Kind::ForsTree,
        key_pair,
        chain_or_height: 0,
        step_or_index: 0,
    };
    let mut roots = Message::<1, 64>::new(FORS_TREES);
    // Not with `step_by`, which divides.
    let mut first = 0;
    while first < FORS_TREES {
        // In the lanes that are too many it does not matter what is hashed.
        let of = |lane: usize| (first + lane).min(FORS_TREES - 1);
        let index = |lane: usize| ((of(lane) as u32) << FORS_HEIGHT) + which[of(lane)];

        let mut message = Message::<L, 16>::new(1);
        for lane in 0..L {
            address.chain_or_height = 0;
            address.step_or_index = index(lane);
            message.set_address(lane, &address);
        }
        message.set_node(0, &side_by_side(|lane| node(&signature[of(lane)][0])));
        let mut on_the_way = message.hash(engine, seed);

        let mut pairs = Message::<L, 16>::new(2);
        for height in 0..FORS_HEIGHT {
            for lane in 0..L {
                address.chain_or_height = height as u32 + 1;
                address.step_or_index = index(lane) >> (height + 1);
                pairs.set_address(lane, &address);
            }
            for side in [0, 1] {
                let nodes = side_by_side(|l| {
                    if index(l) >> height & 1 == side {
                        lane(&on_the_way, l)
                    } else {
                        node(&signature[of(l)][1 + height])
                    }
                });
                pairs.set_node(side as usize, &nodes);
            }
            on_the_way = pairs.hash(engine, seed);
        }
        for l in 0..L.min(FORS_TREES - first) {
            roots.set_node(first + l, &side_by_side(|_| lane(&on_the_way, l)));
        }
        first += L;
    }
    address.kind = Kind::ForsRoots;
    address.chain_or_height = 0;
    address.step_or_index = 0;
    roots.set_address(0, &address);
    roots.hash_one(engine, seed)
}

/// `slh_verify_internal`, for a message in parts.
pub fn verify<E: Engine<L>, const L: usize>(
    engine: E,
    public_key: &[u8; PUBLIC_KEY_LEN],
    message: &[&[u8]],
    signature: &[u8; SIGNATURE_LEN],
) -> bool {
    let [pk_seed, pk_root] = public_key.as_chunks::<16>().0 else {
        unreachable!()
    };
    let (r, fors, layers) = split(signature);
    let seed = Seed::new(engine, pk_seed);
    let place = h_msg(engine, r, public_key, message);
    let (mut tree, mut leaf) = (place.tree, place.leaf);
    let mut root = fors_public_key(engine, &seed, tree, leaf, &place.fors, fors);
    for (layer, signature) in layers.iter().enumerate() {
        root = xmss_root(engine, &seed, (layer as u8, tree, leaf), signature, &root);
        leaf = tree as u32 & ((1 << HEIGHT) - 1);
        tree >>= HEIGHT;
    }
    bytes(root) == *pk_root
}
