//! What the comparisons in `tests/` share.

#[path = "../../../wavey-rt-core/tests/support/crypto_cases.rs"]
pub mod cases;

use cases::Hash;

/// BLAKE3, of the crate from outside.
pub const BLAKE3: Hash = |bytes| blake3::hash(bytes).into();

/// How many random cases, where `usual` are made if nobody asks for more.
pub fn rounds(usual: usize) -> usize {
    let times = std::env::var("CRYPTO_CHECK_ROUNDS").map(|n| n.parse().expect("a number"));
    usual * times.unwrap_or(1)
}

/// Random bytes from the operating system.
pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    secret_bytes::fill_random(&mut bytes).unwrap();
    bytes
}

/// As many random bytes.
pub fn random_vec(len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    secret_bytes::fill_random(&mut bytes).unwrap();
    bytes
}

/// A random number below `n`.
pub fn below(n: usize) -> usize {
    (u64::from_le_bytes(random()) % n as u64) as usize
}
