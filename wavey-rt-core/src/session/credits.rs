//! Loss credits of FEC-recovered packets.
//!
//! When FEC fills a hole that was never NAKed, the packet is credited as lost,
//! at once or (on a path that reorders) after a wait. If the original turns up
//! after all it was only late, and the credit is undone. Until then the credit
//! is remembered here, by ring index, exactly as long as a slot of the full
//! ring would remember it: until the original arrives or another packet is
//! stored at that index. Only credited packets take memory (it used to be a
//! word for every slot of the ring, and the slots themselves).

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Credit {
    /// When the hole was noticed (µs).
    pub detected_us: u64,
    pub seq: u32,
    /// Counted as lost (otherwise the reorder wait is still running).
    pub confirmed: bool,
}

/// Ring indices are dense small integers: one multiplication spreads them
/// over the tag bits, and distinct indices keep distinct low bits.
#[derive(Default)]
pub(super) struct IndexHasher(u64);

impl Hasher for IndexHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.0 = u64::from(v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

#[derive(Default)]
pub(super) struct Credits(HashMap<u32, Credit, BuildHasherDefault<IndexHasher>>);

impl Credits {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Room for `n` credits without growing.
    pub fn reserve(&mut self, n: usize) {
        self.0.reserve(n.saturating_sub(self.0.len()));
    }

    /// The credit at ring index `idx`.
    #[inline]
    pub fn get(&self, idx: u32) -> Option<Credit> {
        self.0.get(&idx).copied()
    }

    #[inline]
    pub fn set(&mut self, idx: u32, credit: Credit) {
        self.0.insert(idx, credit);
    }

    #[inline]
    pub fn remove(&mut self, idx: u32) {
        self.0.remove(&idx);
    }

    /// Turns the pending credit of packet `seq` into a counted loss; false if
    /// it has none.
    pub fn confirm(&mut self, idx: u32, seq: u32) -> bool {
        match self.0.get_mut(&idx) {
            Some(c) if c.seq == seq && !c.confirmed => {
                c.confirmed = true;
                true
            }
            _ => false,
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }
}
