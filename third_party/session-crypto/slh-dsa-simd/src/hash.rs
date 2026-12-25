//! The functions of FIPS 205 section 11.2.1 that everything else is made of: PRF, F,
//! H, T_l, PRF_msg and H_msg, all with SHA-256.
//!
//! PRF, F, H and T_l are one and the same: SHA-256 of `PK.seed`, zeroes up to 64
//! bytes, a compressed address of 22 bytes, and one or more nodes, cut to 16 bytes.
//! The first block is the same for a key, so its state is kept ([`Seed`]). With one
//! node or two (PRF, F and H) one more block is all.

use crate::sha256::{from_big_endian, to_big_endian, Chains, Engine, Lanes, Sha256};

/// 16 bytes, as big-endian words: `n` is 16 in this parameter set.
pub type Node = [u32; 4];

/// The chains of a one-time signature (WOTS+), `len`.
pub const CHAINS: usize = 35;
/// The trees of a few-time signature (FORS), `k`.
pub const FORS_TREES: usize = 14;

pub fn node(bytes: &[u8; 16]) -> Node {
    from_big_endian(bytes)
}

pub fn bytes(node: Node) -> [u8; 16] {
    to_big_endian(&node)
}

/// What an address is for, `type`.
#[derive(Clone, Copy)]
pub enum Kind {
    WotsHash = 0,
    WotsPublicKey = 1,
    Tree = 2,
    ForsTree = 3,
    ForsRoots = 4,
    WotsSecret = 5,
    ForsSecret = 6,
}

/// An address (FIPS 205 section 4.2): the place of a hash among all that a key ever
/// makes.
#[derive(Clone, Copy)]
pub struct Address {
    pub layer: u8,
    /// Which tree of the layer: 54 bits.
    pub tree: u64,
    pub kind: Kind,
    /// Which leaf of the tree, or zero for [`Kind::Tree`].
    pub key_pair: u32,
    /// The number of the chain, or the height in the tree.
    pub chain_or_height: u32,
    /// The step in the chain, or the index in the tree at that height.
    pub step_or_index: u32,
}

impl Address {
    /// Compressed to 22 bytes, in 6 words of which the last is half empty: one byte
    /// for the layer, 8 for the tree, one for the kind, and three words.
    fn words(&self) -> [u32; 6] {
        let kind = self.kind as u32;
        let (a, b) = (self.chain_or_height, self.step_or_index);
        [
            u32::from(self.layer) << 24 | (self.tree >> 40) as u32,
            (self.tree >> 8) as u32,
            (self.tree as u32) << 24 | kind << 16 | self.key_pair >> 16,
            self.key_pair << 16 | a >> 16,
            a << 16 | b >> 16,
            b << 16,
        ]
    }

    /// The same place, for one step of chain `chain` and those after it.
    pub fn put_in<const L: usize>(&self, chains: &mut Chains<L>, lane: usize) {
        let words = self.words();
        for (to, from) in chains.address.0.iter_mut().zip(words) {
            to[lane] = from;
        }
        chains.step.0[0][lane] = self.step_or_index;
    }
}

/// The state of SHA-256 after `PK.seed` and 48 zeroes.
#[derive(Clone, Copy)]
pub struct Seed(pub [u32; 8]);

impl Seed {
    pub fn new<E: Engine<L>, const L: usize>(engine: E, pk_seed: &[u8; 16]) -> Self {
        let mut hash = Sha256::new();
        hash.update(engine, pk_seed);
        hash.update(engine, &[0; 48]);
        Self(hash.state())
    }
}

/// What comes after the block with `PK.seed`, in each lane: an address, nodes, and
/// the padding of SHA-256. `W` words, 16 for each block.
#[derive(Clone, Copy)]
pub struct Message<const L: usize, const W: usize>(Lanes<L, W>);

impl<const L: usize, const W: usize> Message<L, W> {
    /// Room for so many nodes, which are all zero, as is the address.
    pub fn new(nodes: usize) -> Self {
        let len = 22 + 16 * nodes;
        let mut words = [[0; L]; W];
        words[len / 4] = [0x8000; L];
        words[W - 1] = [8 * (64 + len as u32); L];
        Self(Lanes(words))
    }

    pub fn set_address(&mut self, lane: usize, address: &Address) {
        let [first @ .., last] = address.words();
        for (to, from) in self.0 .0.iter_mut().zip(first) {
            to[lane] = from;
        }
        let shared = &mut self.0 .0[5][lane];
        *shared = last | (*shared & 0xFFFF);
    }

    /// Sets node `at` in each lane. The address ends within a word, so that every
    /// node is 16 bits off.
    pub fn set_node(&mut self, at: usize, node: &Lanes<L, 4>) {
        let words: &mut [_; 5] = (&mut self.0 .0[5 + 4 * at..][..5]).try_into().expect("5");
        let [w0, w1, w2, w3, w4] = words;
        let [n0, n1, n2, n3] = &node.0;
        for lane in 0..L {
            let [a, b, c, d] = [n0[lane], n1[lane], n2[lane], n3[lane]];
            w0[lane] = (w0[lane] & 0xFFFF_0000) | a >> 16;
            w1[lane] = a << 16 | b >> 16;
            w2[lane] = b << 16 | c >> 16;
            w3[lane] = c << 16 | d >> 16;
            w4[lane] = d << 16 | (w4[lane] & 0xFFFF);
        }
    }

    /// PRF, F, H or T_l: which one is for the address and the number of nodes to say.
    pub fn hash<E: Engine<L>>(&self, engine: E, seed: &Seed) -> Lanes<L, 4> {
        let mut state = Lanes(seed.0.map(|w| [w; L]));
        for block in self.0 .0.as_chunks::<16>().0 {
            engine.compress(&mut state, &Lanes(*block));
        }
        let [a, b, c, d, ..] = state.0;
        Lanes([a, b, c, d])
    }
}

impl<const W: usize> Message<1, W> {
    /// The same for a message that has to be hashed by itself, with any engine.
    pub fn hash_one<E: Engine<L>, const L: usize>(&self, engine: E, seed: &Seed) -> Node {
        let mut state = seed.0;
        for block in self.0 .0.as_chunks::<16>().0 {
            engine.compress_one(&mut state, &block.map(|[w]| w));
        }
        let [a, b, c, d, ..] = state;
        [a, b, c, d]
    }
}

/// The nodes that `which` gives for each lane, side by side.
pub fn side_by_side<const L: usize>(mut which: impl FnMut(usize) -> Node) -> Lanes<L, 4> {
    let mut lanes = Lanes([[0; L]; 4]);
    for lane in 0..L {
        for (to, from) in lanes.0.iter_mut().zip(which(lane)) {
            to[lane] = from;
        }
    }
    lanes
}

/// The node in one of the lanes.
pub fn lane<const L: usize>(lanes: &Lanes<L, 4>, lane: usize) -> Node {
    lanes.0.each_ref().map(|w| w[lane])
}

/// PRF_msg, which makes R: HMAC-SHA-256 with the key `SK.prf`, cut to 16 bytes.
pub fn prf_msg<E: Engine<L>, const L: usize>(
    engine: E,
    sk_prf: &[u8; 16],
    randomness: &[u8; 16],
    message: &[&[u8]],
) -> [u8; 16] {
    let pad = |with: u8| {
        let mut block = [with; 64];
        for (to, from) in block.iter_mut().zip(sk_prf) {
            *to ^= from;
        }
        let mut hash = Sha256::new();
        hash.update(engine, &block);
        hash
    };
    let mut inner = pad(0x36);
    inner.update(engine, randomness);
    for part in message {
        inner.update(engine, part);
    }
    let mut outer = pad(0x5C);
    outer.update(engine, &inner.finish(engine));
    let hash = outer.finish(engine);
    *hash.first_chunk().expect("32 bytes have 16")
}

/// Where a message is signed: what [`h_msg`] is cut into.
pub struct Place {
    /// Which of the trees at the bottom.
    pub tree: u64,
    /// Which leaf of it, and with that which of the few-time keys.
    pub leaf: u32,
    /// Which leaf of each tree of the few-time key.
    pub fors: [u32; FORS_TREES],
}

/// H_msg, which is MGF1 with SHA-256. All that goes into it is public.
pub fn h_msg<E: Engine<L>, const L: usize>(
    engine: E,
    r: &[u8; 16],
    public_key: &[u8; 32],
    message: &[&[u8]],
) -> Place {
    let mut hash = Sha256::new();
    hash.update(engine, r);
    hash.update(engine, public_key);
    for part in message {
        hash.update(engine, part);
    }
    let digest = hash.finish(engine);

    // 30 bytes are wanted, and one hash has 32: only the counter 0 is needed.
    let mut hash = Sha256::new();
    hash.update(engine, r);
    hash.update(engine, &public_key[..16]);
    hash.update(engine, &digest);
    hash.update(engine, &0u32.to_be_bytes());
    let digest = hash.finish(engine);

    // 21 bytes, 14 times 12 bits; 7 bytes, 54 bits; 2 bytes, 9 bits.
    let mut fors = [0; FORS_TREES];
    let threes = digest.as_chunks::<3>().0;
    for (two, three) in fors.as_chunks_mut::<2>().0.iter_mut().zip(threes) {
        let [a, b, c] = three.map(u32::from);
        *two = [a << 4 | b >> 4, (b & 15) << 8 | c];
    }
    let tree = digest[21..28].iter().fold(0, |n, b| n << 8 | u64::from(*b));
    Place {
        tree: tree & ((1 << 54) - 1),
        leaf: u32::from(u16::from_be_bytes([digest[28], digest[29]])) & 511,
        fors,
    }
}
