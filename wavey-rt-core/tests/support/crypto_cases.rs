//! What the crates from outside computed that wavey-rt used before it had its own.
//!
//! Each function here makes the same inputs every time, has the implementation that it
//! is given work on them, and returns a hash of everything that comes out. The constants
//! are what the crates from outside give. `src/crypto.rs` holds our own implementations
//! to them, without a dependency; `tools/crypto-check`, which has those crates, checks
//! that the constants are still theirs, and compares far more than these cases.
#![allow(dead_code)]

/// BLAKE3, in this crate or in the one from outside.
pub type Hash = fn(&[u8]) -> [u8; 32];

/// RFC 7748 with x25519-dalek 3.0.0 (curve25519-dalek 5.1.0).
pub const X25519: &str = "49cf98f367bd4b13f3699ce338c69b59118e44df6c70b2ab124dbcbac322ee4d";
/// FIPS 203 with libcrux-ml-kem 0.0.13 and with fips203 0.4.
pub const ML_KEM_768: &str = "2334640222abcd7547ef5e17e6b216cd4d6515d2ca3c7de4284d460ef72350c1";
/// AES-256-GCM with RustCrypto aes-gcm 0.11.
pub const AES_256_GCM: &str = "a09053cc548f26c9d60b722a843d4e9fd03ef04822b635553e9fb973a00b6b0e";

/// The handshake with x25519-dalek, libcrux-ml-kem, blake3 1.8 and aes-gcm.
pub const HANDSHAKE: &str = "bfbe28de5976387d495f12ba378782a801a68f39e0709292870c6d37ccd40c0e";

/// Bytes that follow from a name: each block is the hash of the one before.
struct Bytes {
    state: [u8; 32],
    hash: Hash,
}

impl Bytes {
    fn new(hash: Hash, name: &str) -> Self {
        Self {
            state: hash(name.as_bytes()),
            hash,
        }
    }

    fn next(&mut self) -> [u8; 32] {
        self.state = (self.hash)(&self.state);
        self.state
    }

    fn vec(&mut self, len: usize) -> Vec<u8> {
        let blocks = (0..len.div_ceil(32)).flat_map(|_| self.next());
        blocks.take(len).collect()
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `public_key(secret)` and `shared_secret(secret, peer)`, `None` if that is all zero.
///
/// Among the secrets are such with every clamped bit set the wrong way, among the
/// peers u-coordinates of p and more, with the top bit set, and of a low order.
pub fn x25519(
    hash: Hash,
    public_key: impl Fn(&[u8; 32]) -> [u8; 32],
    shared_secret: impl Fn(&[u8; 32], &[u8; 32]) -> Option<[u8; 32]>,
) -> String {
    let mut bytes = Bytes::new(hash, "x25519 cross-check");
    let mut out = Vec::new();
    for i in 0..512u32 {
        let (mut secret, mut peer) = (bytes.next(), bytes.next());
        match i % 8 {
            1 => secret = [0xFF; 32],
            2 => secret = [0x00; 32],
            3 => peer[31] |= 0x80,
            4 => {
                // From p - 1 to 2^255 - 1, which is p + 18.
                peer = [0xFF; 32];
                peer[0] = 0xEC + (i / 8 % 20) as u8;
                peer[31] = 0x7F;
            }
            5 => {
                // Small ones: 0 and 1 have a low order.
                peer = [0; 32];
                peer[0] = (i / 8) as u8;
            }
            6 => peer = public_key(&peer),
            _ => {}
        }
        out.extend(public_key(&secret));
        match shared_secret(&secret, &peer) {
            Some(shared) => out.extend(shared),
            None => out.push(0),
        }
    }
    hex(&hash(&out))
}

/// `generate(d || z)`: a key, as an encapsulation key, a decapsulation key in the form of
/// the standard, and what decapsulates; and `encapsulate(ek, m)`: ciphertext and secret.
///
/// Each ciphertext is decapsulated as it is and with one bit changed.
pub fn ml_kem_768<K>(
    hash: Hash,
    generate: impl Fn(&[u8; 64]) -> ([u8; 1184], [u8; 2400], K),
    encapsulate: impl Fn(&[u8; 1184], &[u8; 32]) -> ([u8; 1088], [u8; 32]),
    decapsulate: impl Fn(&K, &[u8; 1088]) -> [u8; 32],
) -> String {
    let mut bytes = Bytes::new(hash, "ml-kem-768 cross-check");
    let mut out = Vec::new();
    for i in 0..64usize {
        let seed: [u8; 64] = bytes.vec(64).try_into().unwrap();
        let (ek, dk, key) = generate(&seed);
        let (mut ct, ss) = encapsulate(&ek, &bytes.next());
        assert_eq!(decapsulate(&key, &ct), ss, "case {i}");
        for part in [&ek[..], &dk, &ct, &ss] {
            out.extend(part);
        }
        ct[i * 17] ^= 1 << (i % 8);
        let rejected = decapsulate(&key, &ct);
        assert_ne!(rejected, ss, "case {i}");
        out.extend(rejected);
    }
    hex(&hash(&out))
}

/// `seal(key, nonce, aad, plaintext)`: ciphertext and tag, for every length of a datagram
/// and the lengths of the wire's headers, and some others.
pub fn aes_256_gcm(
    hash: Hash,
    seal: impl Fn(&[u8; 32], [u8; 12], &[u8], &[u8]) -> (Vec<u8>, [u8; 16]),
) -> String {
    let mut bytes = Bytes::new(hash, "aes-256-gcm cross-check");
    let mut out = Vec::new();
    for len in (0..=1536).chain([2048, 4095, 4096, 65_507]) {
        let (key, nonce) = (bytes.next(), bytes.next());
        let aad = bytes.vec([24, 16, 0, 1, 40, 131][len % 6]);
        let plain = bytes.vec(len);
        let nonce = *nonce.first_chunk().unwrap();
        let (cipher, tag) = seal(&key, nonce, &aad, &plain);
        assert_eq!(cipher.len(), len);
        out.extend(hash(&cipher));
        out.extend(tag);
    }
    hex(&hash(&out))
}

/// `handshake(random, psk)`: everything that both ends send, from the random bytes that
/// they draw: the client's X25519 secret, `d` and `z`, the server's X25519 secret and `m`.
pub fn handshake(hash: Hash, run: impl Fn(&[u8; 160], Option<&[u8]>) -> Vec<u8>) -> String {
    let mut bytes = Bytes::new(hash, "handshake cross-check");
    let mut out = Vec::new();
    for psk in [None, Some(&b"pqc-psk"[..]), Some(&[0x5A; 300][..]), None] {
        let random = bytes.vec(160).try_into().unwrap();
        out.extend(run(&random, psk));
    }
    hex(&hash(&out))
}
