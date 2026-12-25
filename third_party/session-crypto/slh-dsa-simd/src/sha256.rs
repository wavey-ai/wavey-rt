//! SHA-256 (FIPS 180-4): several at once, and one after the other.
//!
//! All that is particular to a processor is behind [`Engine`]. There are two kinds
//! of them: `lanes` has one word of each message in a register, and as many
//! messages as the register has words; `native` has the processor's own
//! instructions for SHA-256, and does two messages at once because one of them does
//! not keep the execution units busy.

mod lanes;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
mod native;

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
mod arm;
#[cfg(all(target_arch = "x86_64", secret_bytes_memcheck))]
#[allow(unsafe_code)]
mod stand_in;
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
mod x86;

/// The state that a hash starts with.
pub const START: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// The constants of the 64 rounds.
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// `W` words of each of `L` messages, or states: word `i` of the one in lane `j` is
/// `[i][j]`.
#[derive(Clone, Copy)]
#[repr(align(64))]
pub struct Lanes<const L: usize, const W: usize>(pub [[u32; L]; W]);

/// `L` chains of the function F of SLH-DSA, for [`Engine::chain`].
#[derive(Clone, Copy)]
pub struct Chains<const L: usize> {
    /// The address, compressed, but for the number of the step: the first five
    /// words of the block.
    pub address: Lanes<L, 5>,
    /// The number of the next step, the `hash address`. Less than 2^16.
    pub step: Lanes<L, 1>,
    /// Where the chains are.
    pub value: Lanes<L, 4>,
}

impl<const L: usize> Chains<L> {
    /// All zeroes, to be filled in.
    pub const fn new() -> Self {
        Self {
            address: Lanes([[0; L]; 5]),
            step: Lanes([[0; L]; 1]),
            value: Lanes([[0; L]; 4]),
        }
    }
}

/// How many bits F hashes: the block with `PK.seed`, the address, one node.
const F_BITS: u32 = 8 * (64 + 22 + 16);

/// SHA-256 on this processor, `L` at once. An engine is also the proof that the
/// processor has the instructions that it uses.
pub trait Engine<const L: usize>: Copy {
    /// The compression function in each lane.
    fn compress(self, state: &mut Lanes<L, 8>, block: &Lanes<L, 16>);

    /// `steps` steps of each chain: `value = F(PK.seed, address and step, value)`,
    /// `step += 1`. `seed` is the state after the block with `PK.seed`.
    ///
    /// It could be written with [`Engine::compress`], but this is what signing
    /// consists of, and here the values never leave the registers.
    fn chain(self, seed: &[u32; 8], chains: &mut Chains<L>, steps: u32);

    /// The compression function for a message that has to be hashed by itself.
    fn compress_one(self, state: &mut [u32; 8], block: &[u32; 16]) {
        lanes::compress_one(state, block);
    }
}

/// No instructions but those that every processor has.
#[derive(Clone, Copy, Debug)]
pub struct Portable;

impl Engine<1> for Portable {
    fn compress(self, state: &mut Lanes<1, 8>, block: &Lanes<1, 16>) {
        lanes::compress::<u32, 1>((), state, block);
    }

    fn chain(self, seed: &[u32; 8], chains: &mut Chains<1>, steps: u32) {
        lanes::chain::<u32, 1>((), seed, chains, steps);
    }
}

/// Which engine to use.
#[derive(Clone, Copy, Debug)]
#[allow(missing_docs)]
pub enum Kernel {
    Portable(Portable),
    #[cfg(target_arch = "x86_64")]
    Avx2(x86::Avx2),
    #[cfg(target_arch = "x86_64")]
    Avx512(x86::Avx512),
    #[cfg(target_arch = "x86_64")]
    ShaNi(x86::ShaNi),
    #[cfg(target_arch = "aarch64")]
    ArmSha2(arm::ArmSha2),
}

/// Runs an expression with the engine of a [`Kernel`], compiled once for each.
macro_rules! with_engine {
    ($kernel:expr, $engine:ident => $what:expr) => {
        match $kernel {
            $crate::sha256::Kernel::Portable($engine) => $what,
            #[cfg(target_arch = "x86_64")]
            $crate::sha256::Kernel::Avx2($engine) => $what,
            #[cfg(target_arch = "x86_64")]
            $crate::sha256::Kernel::Avx512($engine) => $what,
            #[cfg(target_arch = "x86_64")]
            $crate::sha256::Kernel::ShaNi($engine) => $what,
            #[cfg(target_arch = "aarch64")]
            $crate::sha256::Kernel::ArmSha2($engine) => $what,
        }
    };
}
pub(crate) use with_engine;

impl Kernel {
    /// All that this processor can run, the best for signing first.
    pub fn all() -> impl Iterator<Item = Self> {
        [
            #[cfg(target_arch = "x86_64")]
            x86::Avx512::detect().map(Self::Avx512),
            #[cfg(target_arch = "x86_64")]
            x86::ShaNi::detect().map(Self::ShaNi),
            #[cfg(target_arch = "aarch64")]
            arm::ArmSha2::detect().map(Self::ArmSha2),
            #[cfg(target_arch = "x86_64")]
            x86::Avx2::detect().map(Self::Avx2),
            Some(Self::Portable(Portable)),
        ]
        .into_iter()
        .flatten()
    }

    /// The best for making keys and signatures: millions of hashes, most of which do
    /// not depend on each other.
    #[must_use]
    pub fn for_signing() -> Self {
        Self::all().next().unwrap_or(Self::Portable(Portable))
    }

    /// The best for verifying: two thousand hashes, one after the other in part. The
    /// processor's own instructions before many lanes.
    #[must_use]
    pub fn for_verifying() -> Self {
        #[cfg(target_arch = "x86_64")]
        if let Some(sha) = x86::ShaNi::detect() {
            return Self::ShaNi(sha);
        }
        Self::for_signing()
    }
}

/// SHA-256 of a message in parts.
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    /// What is there of the next block.
    block: [u8; 64],
    /// How many bytes there were.
    len: u64,
}

impl Sha256 {
    /// Of nothing, so far.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: START,
            block: [0; 64],
            len: 0,
        }
    }

    /// The state, if whole blocks have been hashed.
    #[must_use]
    pub fn state(&self) -> [u32; 8] {
        debug_assert_eq!(self.len % 64, 0);
        self.state
    }

    /// Hashes `bytes` after what there was.
    pub fn update<E: Engine<L>, const L: usize>(&mut self, engine: E, mut bytes: &[u8]) {
        let used = (self.len % 64) as usize;
        self.len = self.len.wrapping_add(bytes.len() as u64);
        if used > 0 {
            let room = &mut self.block[used..];
            let Some((first, rest)) = bytes.split_at_checked(room.len()) else {
                room[..bytes.len()].copy_from_slice(bytes);
                return;
            };
            room.copy_from_slice(first);
            engine.compress_one(&mut self.state, &from_big_endian(&self.block));
            bytes = rest;
        }
        let (blocks, rest) = bytes.as_chunks::<64>();
        for block in blocks {
            engine.compress_one(&mut self.state, &from_big_endian(block));
        }
        self.block[..rest.len()].copy_from_slice(rest);
    }

    /// The hash.
    #[must_use]
    pub fn finish<E: Engine<L>, const L: usize>(mut self, engine: E) -> [u8; 32] {
        let bits = self.len.wrapping_mul(8).to_be_bytes();
        let used = (self.len % 64) as usize;
        // To 8 bytes before the end of a block, this one or the next.
        let padding = if used < 56 { 56 - used } else { 120 - used };
        let mut bytes = [0; 64 + 8];
        bytes[0] = 0x80;
        bytes[padding..padding + 8].copy_from_slice(&bits);
        self.update(engine, &bytes[..padding + 8]);
        to_big_endian(&self.state)
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

/// The words that are written as these bytes, four times as many.
#[inline]
pub fn from_big_endian<const B: usize, const W: usize>(bytes: &[u8; B]) -> [u32; W] {
    const { assert!(B == 4 * W) };
    let mut words = [0; W];
    for (to, from) in words.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *to = u32::from_be_bytes(*from);
    }
    words
}

/// The reverse of [`from_big_endian`].
#[inline]
pub fn to_big_endian<const W: usize, const B: usize>(words: &[u32; W]) -> [u8; B] {
    const { assert!(B == 4 * W) };
    let mut bytes = [0; B];
    for (to, from) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *to = from.to_be_bytes();
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers with no meaning, different in every lane.
    struct Numbers(u32);
    impl Numbers {
        fn next(&mut self) -> u32 {
            // Marsaglia, "Xorshift RNGs", 2003.
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0
        }
        fn lanes<const L: usize, const W: usize>(&mut self) -> Lanes<L, W> {
            Lanes([0; W].map(|_| [0; L].map(|_| self.next())))
        }
    }

    fn lane<const L: usize, const W: usize>(lanes: &Lanes<L, W>, lane: usize) -> [u32; W] {
        lanes.0.map(|w| w[lane])
    }

    fn compress_by_itself(mut state: [u32; 8], block: [u32; 16]) -> [u32; 8] {
        Portable.compress_one(&mut state, &block);
        state
    }

    /// Every lane does what the portable engine does for one message.
    fn lanes_agree<E: Engine<L>, const L: usize>(engine: E, numbers: &mut Numbers) {
        let (before, block) = (numbers.lanes::<L, 8>(), numbers.lanes::<L, 16>());
        let mut after = before;
        engine.compress(&mut after, &block);
        for l in 0..L {
            let expected = compress_by_itself(lane(&before, l), lane(&block, l));
            assert_eq!(lane(&after, l), expected);
            let mut after = lane(&before, l);
            engine.compress_one(&mut after, &lane(&block, l));
            assert_eq!(after, expected);
        }
    }

    /// The chains are F again and again, written out as a block of bytes.
    fn chains_agree<E: Engine<L>, const L: usize>(engine: E, numbers: &mut Numbers) {
        let seed = lane(&numbers.lanes::<1, 8>(), 0);
        let before = Chains::<L> {
            address: numbers.lanes(),
            step: Lanes([[0; L].map(|_| numbers.next() % 16)]),
            value: numbers.lanes(),
        };
        // The last two bytes of the address are the number of the step.
        let steps = numbers.next() % 17;
        let mut after = before;
        engine.chain(&seed, &mut after, steps);
        for l in 0..L {
            let address = lane(&before.address, l);
            let mut value = lane(&before.value, l);
            let mut step = lane(&before.step, l)[0];
            for _ in 0..steps {
                let mut block: Vec<u8> = address.iter().flat_map(|w| w.to_be_bytes()).collect();
                block.extend((step as u16).to_be_bytes());
                block.extend(value.iter().flat_map(|w| w.to_be_bytes()));
                block.push(0x80);
                block.resize(62, 0);
                block.extend(816u16.to_be_bytes());
                let block = from_big_endian::<64, 16>(block.first_chunk().unwrap());
                value.copy_from_slice(&compress_by_itself(seed, block)[..4]);
                step += 1;
            }
            assert_eq!(lane(&after.value, l), value);
            assert_eq!(lane(&after.step, l), [step]);
            assert_eq!(lane(&after.address, l), address);
        }
    }

    #[test]
    fn every_engine_and_every_lane() {
        let mut numbers = Numbers(2463534242);
        for kernel in Kernel::all() {
            println!("{kernel:?}");
            for _ in 0..200 {
                with_engine!(kernel, e => lanes_agree(e, &mut numbers));
                with_engine!(kernel, e => chains_agree(e, &mut numbers));
            }
        }
    }
}
