//! Random bytes for keys, straight from the operating system.
//!
//! They come from `secret_bytes::fill_random`: one system call or library function for
//! each system, no generator of our own, no seed kept in the process and no weaker source
//! to fall back to. (Where Linux has no `getrandom(2)`, or a sandbox forbids it, that reads
//! the same generator of the kernel from `/dev/urandom`.) `tests/random_source.rs` has the
//! system fail.

/// Fills `buf` with random bytes from the operating system.
///
/// Panics if the system has none to give: a key must not be made then.
pub(crate) fn fill(buf: &mut [u8]) {
    if let Err(e) = secret_bytes::fill_random(buf) {
        panic!("{e}");
    }
}

#[cfg(test)]
mod tests {
    use super::fill;

    /// The bytes asked for are written, all of them and no others, at every length
    /// around the most that one system call gives.
    #[test]
    fn fills_exactly_what_was_asked_for() {
        const GUARD: u8 = 0xA5;
        for len in (0..=520).chain([1023, 1024, 1025, 4096, 65_537]) {
            // A byte that stays what it was in 8 calls has not been written (or is
            // a coincidence of 1 in 2^64, for each byte).
            let mut written = vec![false; len];
            for _ in 0..8 {
                let mut buf = vec![GUARD; 16 + len + 16];
                fill(&mut buf[16..16 + len]);
                assert!(
                    buf[..16]
                        .iter()
                        .chain(&buf[16 + len..])
                        .all(|&b| b == GUARD),
                    "{len}"
                );
                for (seen, &b) in written.iter_mut().zip(&buf[16..]) {
                    *seen |= b != GUARD;
                }
            }
            assert!(written.iter().all(|&w| w), "{len}: bytes left as they were");
        }
    }

    /// Not a test of randomness: it catches a source that repeats itself or gives
    /// a constant.
    #[test]
    fn no_two_keys_are_alike() {
        let mut keys: Vec<[u8; 32]> = Vec::new();
        for _ in 0..4096 {
            let mut key = [0u8; 32];
            fill(&mut key);
            keys.push(key);
        }
        let ones: u32 = keys.iter().flatten().map(|b| b.count_ones()).sum();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), 4096);
        // 1,048,576 fair bits: 512 is one standard deviation.
        assert!(ones.abs_diff(524_288) < 512 * 8, "{ones} ones");
    }
}
