//! AES-256-GCM as the standards write it, for the tests to compare with: FIPS
//! 197 a byte and a round at a time, with the S-box computed from its
//! definition, and GHASH a bit at a time (SP 800-38D §6.3, Algorithm 1). It
//! shares no code with the kernels. Slow, and not constant-time: for tests only.
#![allow(dead_code)]

pub type Block = [u8; 16];

fn double(x: u8) -> u8 {
    (x << 1) ^ ((x >> 7) * 0x1b)
}

/// The S-box, by its definition: the inverse in GF(2^8) and an affine map.
pub fn sbox() -> [u8; 256] {
    let mut table = [0; 256];
    // `p` runs through the powers of 3, `q` through those of its inverse.
    let (mut p, mut q) = (1u8, 1u8);
    loop {
        p ^= double(p);
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        q ^= (q >> 7) * 0x09;
        let x = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4);
        table[usize::from(p)] = x ^ 0x63;
        if p == 1 {
            break;
        }
    }
    table[0] = 0x63;
    table
}

/// FIPS 197 with everything that happens on the way in sight.
pub struct Aes256 {
    sbox: [u8; 256],
    pub round_keys: Vec<Block>,
}

impl Aes256 {
    pub fn new(key: &[u8; 32]) -> Self {
        let sbox = sbox();
        let mut w: Vec<[u8; 4]> = key.as_chunks().0.to_vec();
        let mut rcon = 1;
        for i in 8..60 {
            let mut t = w[i - 1];
            if i % 8 == 0 {
                t.rotate_left(1);
            }
            if i % 4 == 0 {
                t = t.map(|b| sbox[usize::from(b)]);
            }
            if i % 8 == 0 {
                t[0] ^= rcon;
                rcon = double(rcon);
            }
            w.push(std::array::from_fn(|j| t[j] ^ w[i - 8][j]));
        }
        let round_keys = w.chunks(4).map(|c| c.concat().try_into().unwrap());
        Self {
            sbox,
            round_keys: round_keys.collect(),
        }
    }

    /// The state after each round, 0 (the first round key added) to 14 (the
    /// encrypted block).
    pub fn states(&self, block: Block) -> Vec<Block> {
        let mut s = xor(block, self.round_keys[0]);
        let mut states = vec![s];
        for (r, rk) in self.round_keys.iter().enumerate().skip(1) {
            // SubBytes and ShiftRows.
            let t: Block =
                std::array::from_fn(|i| self.sbox[usize::from(s[(i + 4 * (i % 4)) % 16])]);
            s = t;
            if r != 14 {
                for (i, b) in s.iter_mut().enumerate() {
                    let row = |n| t[i / 4 * 4 + (i + n) % 4];
                    *b = double(row(0)) ^ double(row(1)) ^ row(1) ^ row(2) ^ row(3);
                }
            }
            s = xor(s, *rk);
            states.push(s);
        }
        states
    }

    pub fn encrypt(&self, block: Block) -> Block {
        self.states(block)[14]
    }
}

pub fn xor(a: Block, b: Block) -> Block {
    (u128::from_ne_bytes(a) ^ u128::from_ne_bytes(b)).to_ne_bytes()
}

/// The product of two blocks in GHASH's field, bit by bit (SP 800-38D, 6.3).
pub fn ghash_product(a: Block, b: Block) -> Block {
    let (a, mut v, mut z) = (u128::from_be_bytes(a), u128::from_be_bytes(b), 0);
    for i in (0..128).rev() {
        z ^= v * ((a >> i) & 1);
        v = (v >> 1) ^ ((0xE1 << 120) * (v & 1));
    }
    z.to_be_bytes()
}

/// A power of the hash key as the kernels' tables hold it: times the field's
/// generator, in the bit order of a carry-less multiplication (see `gcm.rs`).
pub fn table_entry(power: Block) -> Block {
    let x = u128::from_be_bytes(power);
    ((x << 1) ^ (((0xC2 << 120) | 1) * (x >> 127))).to_be_bytes()
}

/// AES-256-GCM with a 96-bit IV and a 128-bit tag (SP 800-38D §7.1, §7.2).
pub struct Gcm {
    pub aes: Aes256,
    h: Block,
}

impl Gcm {
    pub fn new(key: &[u8; 32]) -> Self {
        let aes = Aes256::new(key);
        let h = aes.encrypt([0; 16]);
        Gcm { aes, h }
    }

    fn counter(nonce: &[u8; 12], i: u32) -> Block {
        let mut block = [0; 16];
        block[..12].copy_from_slice(nonce);
        block[12..].copy_from_slice(&i.to_be_bytes());
        block
    }

    /// GCTR from `J0 + 1`.
    fn ctr(&self, nonce: &[u8; 12], data: &mut [u8]) {
        for (i, chunk) in data.chunks_mut(16).enumerate() {
            let ks = self
                .aes
                .encrypt(Self::counter(nonce, (i as u32).wrapping_add(2)));
            for (d, k) in chunk.iter_mut().zip(ks) {
                *d ^= k;
            }
        }
    }

    fn tag(&self, nonce: &[u8; 12], aad: &[u8], cipher: &[u8]) -> Block {
        let mut y = [0; 16];
        for data in [aad, cipher] {
            for chunk in data.chunks(16) {
                let mut block = [0; 16];
                block[..chunk.len()].copy_from_slice(chunk);
                y = ghash_product(xor(y, block), self.h);
            }
        }
        let mut lengths = [0; 16];
        lengths[..8].copy_from_slice(&(8 * aad.len() as u64).to_be_bytes());
        lengths[8..].copy_from_slice(&(8 * cipher.len() as u64).to_be_bytes());
        y = ghash_product(xor(y, lengths), self.h);
        xor(y, self.aes.encrypt(Self::counter(nonce, 1)))
    }

    pub fn seal(&self, nonce: [u8; 12], aad: &[u8], plain: &[u8]) -> (Vec<u8>, [u8; 16]) {
        let mut cipher = plain.to_vec();
        self.ctr(&nonce, &mut cipher);
        let tag = self.tag(&nonce, aad, &cipher);
        (cipher, tag)
    }

    pub fn open(
        &self,
        nonce: [u8; 12],
        aad: &[u8],
        cipher: &[u8],
        tag: &[u8; 16],
    ) -> Option<Vec<u8>> {
        if self.tag(&nonce, aad, cipher) != *tag {
            return None;
        }
        let mut plain = cipher.to_vec();
        self.ctr(&nonce, &mut plain);
        Some(plain)
    }
}
