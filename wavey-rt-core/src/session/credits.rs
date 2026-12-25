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

use super::rcv_store::BLOCK_SLOTS;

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
pub(super) struct Credits {
    map: HashMap<u32, Credit, BuildHasherDefault<IndexHasher>>,
    /// One bit per ring index with a credit, so that a packet stored anywhere
    /// else (nearly all of them) costs a bit test and not a hash lookup.
    marks: Vec<u64>,
}

impl Credits {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Room for `n` credits without growing, for a ring of `slots`.
    pub fn reserve(&mut self, n: usize, slots: usize) {
        self.map.reserve(n.saturating_sub(self.map.len()));
        if self.marks.is_empty() {
            self.marks = vec![0; slots.div_ceil(BLOCK_SLOTS)];
        }
    }

    #[inline]
    fn marked(&self, idx: u32) -> bool {
        self.marks
            .get(idx as usize / 64)
            .is_some_and(|m| m >> (idx % 64) & 1 != 0)
    }

    /// The credit at ring index `idx`.
    #[inline]
    pub fn get(&self, idx: u32) -> Option<Credit> {
        if !self.marked(idx) {
            return None;
        }
        self.map.get(&idx).copied()
    }

    /// Needs a `reserve` before the first call.
    #[inline]
    pub fn set(&mut self, idx: u32, credit: Credit) {
        self.marks[idx as usize / 64] |= 1 << (idx % 64);
        self.map.insert(idx, credit);
    }

    #[inline]
    pub fn remove(&mut self, idx: u32) {
        if self.marked(idx) {
            self.marks[idx as usize / 64] &= !(1 << (idx % 64));
            self.map.remove(&idx);
        }
    }

    /// Turns the pending credit of packet `seq` into a counted loss; false if
    /// it has none.
    pub fn confirm(&mut self, idx: u32, seq: u32) -> bool {
        match self.map.get_mut(&idx) {
            Some(c) if c.seq == seq && !c.confirmed => {
                c.confirmed = true;
                true
            }
            _ => false,
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        debug_assert_eq!(
            self.marks.iter().map(|m| m.count_ones()).sum::<u32>() as usize,
            self.map.len()
        );
        self.map.len()
    }

    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.map.capacity()
    }
}
