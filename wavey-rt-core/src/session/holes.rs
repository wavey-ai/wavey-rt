//! Receiver hole table: the missing sequence ranges a session is waiting on.
//!
//! Two views of the same set:
//! - `v`: a flat deque sorted by first missing sequence. New gaps always have
//!   the highest key (push at the back), expiry pops the front, and a fill is
//!   a binary search plus an in-place edit.
//! - `due`: a min-heap of `(next NAK time, first sequence)`, so "is any NAK
//!   due" and "which holes are due" cost O(log n) per hole event instead of a
//!   scan of every hole on every timer tick and every feedback.
//!
//! The heap is invalidated lazily: an entry counts only while a hole with
//! that first sequence exists and its next NAK time still equals the entry's.
//! Next NAK times depend on RTT-derived parameters ([`DueKeys`]); when those
//! change the heap is rebuilt from the deque.
//!
//! A hole that is past help (a retransmission requested now would arrive
//! after playout) is dropped from the heap when a query meets it, since it
//! stays past help at every later time. Time is not required to move forward,
//! though: `dropped_at` remembers the latest query time at which that
//! happened, and a query for an earlier time rebuilds the heap (or scans)
//! instead of trusting it. Callers with an ordered clock never take that
//! path.
//!
//! Every answer equals what a full scan of the holes in key order gives, for
//! any sequence of query times (checked against a scan model in the tests
//! below), so NAK contents and timer wake-ups are unchanged. Only where more
//! holes are due than one pass can ask for, it takes those that are due first
//! and does not look at the rest: how many there are is the peer's choice.

use super::MIN_RENAK_US;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};

/// Pending hole record on the receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Hole {
    // Inclusive unwrapped end. A range shares one retry and delivery schedule.
    pub end: u64,
    pub detected_us: u64,
    pub last_nak_us: u64,
    pub deadline_us: i64,
    pub naks_sent: u16,
    pub is_outage: bool,
}

/// Everything a hole's next NAK time and NAK eligibility depend on besides
/// the hole itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DueKeys {
    /// Re-NAK interval (µs).
    pub iv: u64,
    /// Reorder wait before a first NAK (µs, 0 on ordered paths).
    pub rw: u64,
    /// Smoothed RTT (µs).
    pub srtt: u64,
    /// Fastest possible retransmission arrival (µs).
    pub min_rtt: i64,
    /// Latency budget is tight (`latency <= 2 * srtt + 5 ms`).
    pub tight: bool,
}

impl DueKeys {
    /// Time the next NAK for `h` is due.
    #[inline]
    pub fn due_of(&self, h: &Hole) -> u64 {
        if h.naks_sent == 0 {
            if self.rw > 0 {
                h.last_nak_us.max(h.detected_us.saturating_add(self.rw))
            } else {
                h.last_nak_us
            }
        } else {
            let left = (h.deadline_us - h.last_nak_us as i64).max(0) as u64;
            // On tight budgets (e.g. 1.5x RTT), `left / 3` can exceed remaining
            // actionable slack `left - srtt`, preventing NAK #2 from ever firing
            // before the hopeless cutoff when NAK #1 is lost to a reverse burst!
            // Capping by `slack / 2` fires rescue NAK #2 inside the actionable
            // window (absorbed at 0% media overhead by sender 0.85*RTT holdoff
            // whenever NAK #1 succeeded!).
            let slack = left.saturating_sub(self.srtt);
            let tight_cap = if self.tight && slack > MIN_RENAK_US {
                (slack / 2).max(MIN_RENAK_US)
            } else {
                u64::MAX
            };
            let capped_iv = self.iv.min((left / 3).max(MIN_RENAK_US)).min(tight_cap);
            h.last_nak_us.saturating_add(capped_iv)
        }
    }

    /// A retransmission requested at `now_us` cannot arrive before playout.
    #[inline]
    pub fn hopeless_at(&self, h: &Hole, now_us: u64) -> bool {
        now_us as i64 + self.min_rtt > h.deadline_us
    }

    /// A NAK for `h` due at `due` (or any later time) can still be useful.
    /// False means the hole never needs a NAK timer under these keys.
    #[inline]
    pub fn can_fire(&self, h: &Hole, due: u64) -> bool {
        due as i64 + self.min_rtt <= h.deadline_us
    }

    /// The hole counts towards the next NAK wake-up at `now_us`.
    #[inline]
    pub fn eligible_at(&self, h: &Hole, due: u64, now_us: u64) -> bool {
        now_us.max(due) as i64 + self.min_rtt <= h.deadline_us
    }
}

pub(super) struct HoleTab {
    /// Holes sorted by first missing (unwrapped) sequence.
    v: VecDeque<(u64, Hole)>,
    /// `(next NAK time, first sequence)` for every hole that can still fire,
    /// computed under `due_keys`. May hold stale entries (see module docs).
    due: BinaryHeap<Reverse<(u64, u64)>>,
    due_keys: DueKeys,
    due_built: bool,
    /// Latest query time at which a hole was dropped from `due` as past help
    /// (0: none since the last rebuild). The heap is complete only for
    /// queries at this time or later.
    dropped_at: u64,
    /// Scratch for [`take_due`](Self::take_due).
    cand: Vec<(u64, usize)>,
}

impl HoleTab {
    /// Allocates nothing until the first hole.
    pub fn new() -> Self {
        Self {
            v: VecDeque::new(),
            due: BinaryHeap::new(),
            due_keys: DueKeys::default(),
            due_built: false,
            dropped_at: 0,
            cand: Vec::new(),
        }
    }

    /// Takes the memory for `holes` simultaneous holes now, so the first
    /// losses do not grow the table on the receive path.
    pub fn reserve(&mut self, holes: usize) {
        self.v.reserve(holes.saturating_sub(self.v.len()));
        // The heap is rebuilt once it exceeds `2 * holes + 64` entries.
        let heap = 2 * holes + 64;
        self.due.reserve(heap.saturating_sub(self.due.len()));
        self.cand.reserve(holes.saturating_sub(self.cand.len()));
    }

    /// Gives back what an empty table holds beyond room for `holes`.
    pub fn shrink(&mut self, holes: usize) {
        if self.v.is_empty() {
            self.clear();
            self.v.shrink_to(holes);
            self.due.shrink_to(2 * holes + 64);
            self.cand.shrink_to(holes);
        }
    }

    /// Holes the table can take without growing.
    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.v
            .capacity()
            .min(self.cand.capacity())
            .min(self.due.capacity().saturating_sub(64) / 2)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.v.is_empty()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.v.len()
    }

    pub fn clear(&mut self) {
        self.v.clear();
        self.due.clear();
        self.dropped_at = 0;
    }

    #[inline]
    pub fn first(&self) -> Option<&(u64, Hole)> {
        self.v.front()
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = &(u64, Hole)> {
        self.v.iter()
    }

    /// Index of the last hole whose first sequence is `<= k`.
    #[inline]
    fn floor_idx(&self, k: u64) -> Option<usize> {
        // A fill is nearly always in the oldest or the newest hole.
        if self.v.back().is_some_and(|e| e.0 <= k) {
            return Some(self.v.len() - 1);
        }
        self.v.partition_point(|e| e.0 <= k).checked_sub(1)
    }

    /// True when sequence `k` is still missing.
    #[inline]
    pub fn contains(&self, k: u64) -> bool {
        self.floor_idx(k).is_some_and(|i| k <= self.v[i].1.end)
    }

    /// Adds a hole starting at `k`. New gaps are above every known sequence,
    /// so this is a push at the back; any other position is handled too.
    pub fn insert(&mut self, k: u64, h: Hole) {
        if self.v.back().is_none_or(|b| b.0 < k) {
            self.v.push_back((k, h));
        } else {
            let i = self.v.partition_point(|e| e.0 < k);
            if i < self.v.len() && self.v[i].0 == k {
                self.v[i].1 = h;
            } else {
                self.v.insert(i, (k, h));
            }
        }
        self.index(k, &h);
    }

    /// Removes the first hole.
    pub fn pop_first(&mut self) {
        if let Some((k, _)) = self.v.pop_front() {
            self.drop_stale_top(k);
        }
    }

    /// Removes sequence `key` from the hole covering it, splitting or trimming
    /// the range, and returns the hole as it was.
    pub fn take(&mut self, key: u64) -> Option<Hole> {
        let i = self.floor_idx(key)?;
        let (start, hole) = self.v[i];
        if key > hole.end {
            return None;
        }
        if start == key {
            if key == hole.end {
                self.v.remove(i);
            } else {
                // The remainder keeps the schedule under a new first sequence.
                self.v[i].0 = key + 1;
                self.index(key + 1, &hole);
            }
            self.drop_stale_top(start);
        } else {
            self.v[i].1.end = key - 1;
            if key < hole.end {
                self.v.insert(i + 1, (key + 1, hole));
                self.index(key + 1, &hole);
            }
        }
        Some(hole)
    }

    /// Adds the heap entry for the hole starting at `key`.
    #[inline]
    fn index(&mut self, key: u64, h: &Hole) {
        if self.due_built {
            let due = self.due_keys.due_of(h);
            if self.due_keys.can_fire(h, due) {
                self.due.push(Reverse((due, key)));
            }
        }
    }

    /// Index of the hole a heap entry refers to, if the entry is still live.
    #[inline]
    fn live(&self, due: u64, key: u64) -> Option<usize> {
        let i = self.floor_idx(key)?;
        let (start, h) = &self.v[i];
        (*start == key && self.due_keys.due_of(h) == due).then_some(i)
    }

    /// Keeps the heap top live after the hole starting at `key` went away, so
    /// [`peek_min_due`](Self::peek_min_due) can answer without mutation.
    #[inline]
    fn drop_stale_top(&mut self, key: u64) {
        if self.due.peek().is_some_and(|e| e.0 .1 == key) {
            self.drop_stale();
        }
    }

    fn drop_stale(&mut self) {
        while let Some(&Reverse((due, key))) = self.due.peek() {
            if self.live(due, key).is_some() {
                break;
            }
            self.due.pop();
        }
    }

    /// Makes the heap describe the current holes under `k` for a query at
    /// `now_us`.
    fn ensure_index(&mut self, now_us: u64, k: &DueKeys) {
        // Stale entries are bounded: rebuild once they outnumber live ones.
        // A query for a time before `dropped_at` needs the holes dropped as
        // past help back.
        if self.due_built
            && self.due_keys == *k
            && now_us >= self.dropped_at
            && self.due.len() <= 2 * self.v.len() + 64
        {
            return;
        }
        let mut entries = std::mem::take(&mut self.due).into_vec();
        entries.clear();
        for (key, h) in &self.v {
            let due = k.due_of(h);
            if k.can_fire(h, due) {
                entries.push(Reverse((due, *key)));
            }
        }
        self.due = BinaryHeap::from(entries);
        self.due_keys = *k;
        self.due_built = true;
        self.dropped_at = 0;
    }

    /// [`min_due_at`](Self::min_due_at) by scanning every hole.
    fn scan_min_due(&self, now_us: u64, k: &DueKeys) -> u64 {
        let mut best = u64::MAX;
        for (_, h) in &self.v {
            let due = k.due_of(h);
            if k.eligible_at(h, due, now_us) && due < best {
                best = due;
            }
        }
        best
    }

    /// Earliest next-NAK time over the holes that can still use a NAK at
    /// `now_us` (`u64::MAX` if none): the same value as scanning every hole
    /// with [`DueKeys::eligible_at`].
    pub fn min_due_at(&mut self, now_us: u64, k: &DueKeys) -> u64 {
        self.ensure_index(now_us, k);
        while let Some(&Reverse((due, key))) = self.due.peek() {
            match self.live(due, key) {
                Some(i) if due > now_us || !k.hopeless_at(&self.v[i].1, now_us) => return due,
                // Past help now, and at every later time under these keys.
                Some(_) => self.dropped_at = now_us,
                None => {}
            }
            self.due.pop();
        }
        u64::MAX
    }

    /// [`min_due_at`](Self::min_due_at) without mutation: answers from the
    /// heap when it is current and its top is usable as it stands (the usual
    /// case: every change to the table leaves a live top), and scans
    /// otherwise.
    pub fn peek_min_due(&self, now_us: u64, k: &DueKeys) -> u64 {
        if self.due_built && self.due_keys == *k && now_us >= self.dropped_at {
            match self.due.peek() {
                None => return u64::MAX,
                Some(&Reverse((due, key))) => {
                    if let Some(i) = self.live(due, key) {
                        if due > now_us || !k.hopeless_at(&self.v[i].1, now_us) {
                            return due;
                        }
                    }
                }
            }
        }
        self.scan_min_due(now_us, k)
    }

    /// Takes every hole whose NAK is due at `now_us` and still useful, as
    /// `(first sequence, index)` in sequence order; of more than `most` those
    /// that have waited longest, and the rest stay due. The caller NAKs a prefix
    /// (see [`hole_mut`](Self::hole_mut), [`renaked`](Self::renaked)) and must
    /// hand the list back through [`finish_due`](Self::finish_due) before any
    /// other change to the table.
    pub fn take_due(&mut self, now_us: u64, k: &DueKeys, most: usize) -> Vec<(u64, usize)> {
        self.ensure_index(now_us, k);
        let mut cand = std::mem::take(&mut self.cand);
        cand.clear();
        while let Some(&Reverse((due, key))) = self.due.peek() {
            if due > now_us || cand.len() == most {
                break;
            }
            self.due.pop();
            let Some(i) = self.live(due, key) else {
                continue;
            };
            if k.hopeless_at(&self.v[i].1, now_us) {
                self.dropped_at = now_us;
                continue;
            }
            cand.push((key, i));
        }
        cand.sort_unstable();
        cand.dedup();
        cand
    }

    #[inline]
    pub fn hole_mut(&mut self, idx: usize) -> &mut Hole {
        &mut self.v[idx].1
    }

    /// Re-arms the NAK timer of the hole at `idx` after its NAK state changed.
    #[inline]
    pub fn renaked(&mut self, idx: usize) {
        let (key, h) = self.v[idx];
        self.index(key, &h);
    }

    /// Moves the first NAK of the newest holes, up to one that has had its
    /// own, to `at_us`: to an earlier time, or also to a later one, but no
    /// more than `later_us` after the hole was found, and not if it was to be
    /// asked for as soon as it was found. Returns whether any moved.
    pub fn first_naks_at(&mut self, at_us: u64, later_us: u64) -> bool {
        let mut moved = false;
        let mut i = self.v.len();
        while i > 0 && self.v[i - 1].1.naks_sent == 0 {
            i -= 1;
            let (key, h) = &mut self.v[i];
            let waits = h.last_nak_us > h.detected_us;
            let latest = h.detected_us + if waits { later_us } else { 0 };
            let at = at_us.min(h.last_nak_us.max(latest));
            if h.last_nak_us != at {
                h.last_nak_us = at;
                let (key, h) = (*key, *h);
                self.index(key, &h);
                moved = true;
            }
        }
        self.drop_stale();
        moved
    }

    /// Returns the list from [`take_due`](Self::take_due); holes from
    /// `unsent` on were not NAKed and stay due.
    pub fn finish_due(&mut self, cand: Vec<(u64, usize)>, unsent: usize) {
        for &(key, idx) in &cand[unsent..] {
            let h = self.v[idx].1;
            self.index(key, &h);
        }
        self.cand = cand;
        self.drop_stale();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// The scan-everything implementation this table replaces.
    #[derive(Default)]
    struct Model(BTreeMap<u64, Hole>);

    impl Model {
        fn take(&mut self, key: u64) -> Option<Hole> {
            let (&start, &hole) = self.0.range(..=key).next_back()?;
            if key > hole.end {
                return None;
            }
            self.0.remove(&start);
            if start < key {
                self.0.insert(
                    start,
                    Hole {
                        end: key - 1,
                        ..hole
                    },
                );
            }
            if key < hole.end {
                self.0.insert(key + 1, hole);
            }
            Some(hole)
        }

        fn min_due(&self, now: u64, k: &DueKeys) -> u64 {
            let mut best = u64::MAX;
            for h in self.0.values() {
                let due = k.due_of(h);
                if k.eligible_at(h, due, now) && due < best {
                    best = due;
                }
            }
            best
        }

        fn first_naks_at(&mut self, at: u64, later: u64) -> bool {
            let mut moved = false;
            for h in self.0.values_mut().rev().take_while(|h| h.naks_sent == 0) {
                let was = h.last_nak_us;
                // One that is asked for at once does not move to a later time.
                if at < was || (later > 0 && was > h.detected_us) {
                    h.last_nak_us = at.min(was.max(h.detected_us + later));
                }
                moved |= h.last_nak_us != was;
            }
            moved
        }

        /// Up to `packets` feedback packets of up to `per` NAK ranges.
        fn nak_pass(&mut self, now: u64, k: &DueKeys, packets: usize, per: usize) -> Vec<Vec<u64>> {
            let mut out = Vec::new();
            for _ in 0..packets {
                let mut naks = Vec::new();
                for (&key, h) in self.0.iter_mut() {
                    if k.hopeless_at(h, now) {
                        continue;
                    }
                    if now < k.due_of(h) {
                        continue;
                    }
                    if naks.len() == per {
                        break;
                    }
                    h.last_nak_us = now;
                    h.naks_sent = h.naks_sent.saturating_add(1);
                    naks.push(key);
                }
                if naks.is_empty() {
                    break;
                }
                let full = naks.len() >= per;
                out.push(naks);
                if !full {
                    break;
                }
            }
            out
        }
    }

    fn tab_nak_pass(
        t: &mut HoleTab,
        now: u64,
        k: &DueKeys,
        packets: usize,
        per: usize,
    ) -> Vec<Vec<u64>> {
        let cand = t.take_due(now, k, usize::MAX);
        let mut next = 0;
        let mut out = Vec::new();
        for _ in 0..packets {
            let mut naks = Vec::new();
            while next < cand.len() && naks.len() < per {
                let (key, idx) = cand[next];
                next += 1;
                let h = t.hole_mut(idx);
                h.last_nak_us = now;
                h.naks_sent = h.naks_sent.saturating_add(1);
                t.renaked(idx);
                naks.push(key);
            }
            if naks.is_empty() {
                break;
            }
            let full = naks.len() >= per;
            out.push(naks);
            if !full {
                break;
            }
        }
        t.finish_due(cand, next);
        out
    }

    fn keys(rng: &mut Rng) -> DueKeys {
        let srtt = 2_000 + rng.below(60_000);
        DueKeys {
            iv: (srtt / 2 + rng.below(5_000)).max(MIN_RENAK_US),
            rw: if rng.below(3) == 0 {
                rng.below(6_000)
            } else {
                0
            },
            srtt,
            min_rtt: (srtt - rng.below(1_500)) as i64,
            tight: rng.below(2) == 0,
        }
    }

    fn assert_same(t: &HoleTab, m: &Model) {
        let a: Vec<(u64, Hole)> = t.iter().copied().collect();
        let b: Vec<(u64, Hole)> = m.0.iter().map(|(&k, &h)| (k, h)).collect();
        assert_eq!(a, b);
    }

    #[test]
    fn matches_full_scan_model_under_random_operations() {
        let (capped, largest) = random_operations(0xD00D_0000, false);
        assert!(
            capped > 100 && largest > 200,
            "coverage: capped {capped}, largest {largest}"
        );
    }

    /// The same with a caller whose clock reads are not ordered: a third of
    /// the timer and feedback calls carry a time up to 40 ms before the
    /// latest one. A hole that was past help at the later time can still be
    /// worth a NAK at the earlier one; a scan of every hole sees that.
    #[test]
    fn matches_full_scan_model_when_time_steps_back() {
        let (capped, largest) = random_operations(0xBACC_0000, true);
        assert!(
            capped > 100 && largest > 200,
            "coverage: capped {capped}, largest {largest}"
        );
    }

    /// Returns the number of NAK passes that hit the packet cap and the
    /// largest table seen.
    fn random_operations(seed_base: u64, time_steps_back: bool) -> (u32, usize) {
        let (mut capped, mut largest) = (0u32, 0usize);
        for seed in 0..40u64 {
            let mut rng = Rng(seed_base + seed);
            let mut t = HoleTab::new();
            let mut m = Model::default();
            let mut k = keys(&mut rng);
            let mut now = 1_000_000u64;
            let mut next_key = 1u64 << 32;
            // Small NAK packets so the 4-packet cap is hit often.
            let (packets, per) = (1 + rng.below(4) as usize, 2 + rng.below(6) as usize);
            for step in 0..6_000 {
                now += rng.below(3_000);
                largest = largest.max(t.len());
                let call_time = |rng: &mut Rng| {
                    if time_steps_back && rng.below(3) == 0 {
                        now - rng.below(40_000)
                    } else {
                        now
                    }
                };
                // Alternate growth and drain so the table gets large and
                // stale heap entries pile up, then empties again.
                let grow = (step / 750) % 2 == 0;
                let op = match rng.below(100) {
                    r @ 0..=69 => {
                        if (r < 50) == grow {
                            0
                        } else {
                            35
                        }
                    }
                    r => r,
                };
                match op {
                    // New gap above everything seen (1..=6 sequences).
                    0..=34 => {
                        next_key += 1 + rng.below(4);
                        let len = 1 + rng.below(6);
                        let hold = if rng.below(3) == 0 {
                            rng.below(5_000)
                        } else {
                            0
                        };
                        let h = Hole {
                            end: next_key + len - 1,
                            detected_us: now,
                            last_nak_us: now + hold,
                            // Some holes are hopeless from the start.
                            deadline_us: now as i64 + rng.below(250_000) as i64 - 10_000,
                            naks_sent: 0,
                            is_outage: false,
                        };
                        t.insert(next_key, h);
                        m.0.insert(next_key, h);
                        next_key += len;
                    }
                    // A sequence arrives: fill, trim or split (or miss).
                    35..=69 => {
                        let lo = m.0.keys().next().copied().unwrap_or(next_key);
                        let key = lo + rng.below(next_key - lo + 2);
                        assert_eq!(t.take(key), m.take(key));
                        // Oldest-first fills, as retransmissions arrive.
                        if rng.below(2) == 0 {
                            if let Some(&key) = m.0.keys().next() {
                                assert_eq!(t.take(key), m.take(key));
                            }
                        }
                    }
                    // Head expiry.
                    70..=74 => {
                        if let Some((&first, h)) = m.0.iter().next() {
                            if h.deadline_us <= now as i64 {
                                assert_eq!(t.first().map(|e| e.0), Some(first));
                                m.0.remove(&first);
                                t.pop_first();
                            }
                        }
                    }
                    // Timer: is a NAK due, and when is the next one?
                    75..=86 => {
                        let at = call_time(&mut rng);
                        let want = m.min_due(at, &k);
                        assert_eq!(t.peek_min_due(at, &k), want, "peek seed {seed}");
                        assert_eq!(t.min_due_at(at, &k), want, "seed {seed}");
                        assert_eq!(t.peek_min_due(at, &k), want, "peek after refresh");
                    }
                    // Feedback with NAKs.
                    87..=96 => {
                        let at = call_time(&mut rng);
                        let want = m.nak_pass(at, &k, packets, per);
                        let got = tab_nak_pass(&mut t, at, &k, packets, per);
                        assert_eq!(got, want, "seed {seed}");
                        if got.len() == packets && got[packets - 1].len() == per {
                            capped += 1;
                        }
                        assert_eq!(t.min_due_at(at, &k), m.min_due(at, &k));
                        assert_eq!(t.peek_min_due(now, &k), m.min_due(now, &k));
                    }
                    // RTT estimate moved.
                    97..=98 => k = keys(&mut rng),
                    // Window restart.
                    _ => {
                        if rng.below(8) == 0 {
                            t.clear();
                            m.0.clear();
                        }
                    }
                }
                // The end of a frame moves the first NAKs of its holes.
                if rng.below(16) == 0 {
                    let at = now + rng.below(8_000);
                    let later = [0, 25_000][rng.below(2) as usize];
                    assert_eq!(t.first_naks_at(at, later), m.first_naks_at(at, later));
                    assert_eq!(t.min_due_at(now, &k), m.min_due(now, &k), "seed {seed}");
                }
                assert_eq!(t.is_empty(), m.0.is_empty());
                for probe in [next_key, next_key.saturating_sub(rng.below(40))] {
                    let in_model =
                        m.0.range(..=probe)
                            .next_back()
                            .is_some_and(|(_, h)| probe <= h.end);
                    assert_eq!(t.contains(probe), in_model);
                }
            }
            assert_same(&t, &m);
        }
        (capped, largest)
    }

    /// Of more holes than fit, a pass takes those that have waited longest and
    /// looks at no other. The rest stay due, and each has its turn.
    #[test]
    fn a_pass_takes_no_more_than_fit() {
        let k = DueKeys {
            iv: 20_000,
            srtt: 20_000,
            min_rtt: 20_000,
            ..DueKeys::default()
        };
        let mut t = HoleTab::new();
        // The later half was found first.
        for key in 0..5_120u64 {
            let at = if key < 2_560 { 2_000 } else { 1_000 };
            let h = Hole {
                end: key * 2,
                detected_us: at,
                last_nak_us: at,
                deadline_us: 1_000_000,
                naks_sent: 0,
                is_outage: false,
            };
            t.insert(key * 2, h);
        }
        let mut asked = Vec::new();
        while t.min_due_at(3_000, &k) <= 3_000 {
            let due = t.take_due(3_000, &k, 256);
            assert!((1..=256).contains(&due.len()) && due.is_sorted());
            for &(key, i) in &due {
                let h = t.hole_mut(i);
                (h.last_nak_us, h.naks_sent) = (3_000, 1);
                t.renaked(i);
                asked.push(key / 2);
            }
            let n = due.len();
            t.finish_due(due, n);
        }
        assert!(asked.iter().copied().eq((2_560..5_120).chain(0..2_560)));
    }

    #[test]
    fn first_naks_move_as_told() {
        let h = |detected_us, last_nak_us, naks_sent| Hole {
            end: 0,
            detected_us,
            last_nak_us,
            deadline_us: 1_000_000,
            naks_sent,
            is_outage: false,
        };
        let mut t = HoleTab::new();
        for (key, hole) in [
            (1, h(0, 50, 0)),
            (2, h(0, 40, 1)),
            (3, h(5, 90, 0)),
            (4, h(8, 20, 0)),
            (5, h(12, 12, 0)),
        ] {
            t.insert(key, Hole { end: key, ..hole });
        }
        let first = |t: &HoleTab| t.iter().map(|(_, h)| h.last_nak_us).collect::<Vec<_>>();
        // Earlier, but not later, and none before one that was asked for.
        assert!(t.first_naks_at(60, 0));
        assert_eq!(first(&t), [50, 40, 60, 20, 12]);
        // Later, up to 40 after they were found, but not the last one, which
        // was to be asked for at once.
        assert!(t.first_naks_at(47, 40));
        assert_eq!(first(&t), [50, 40, 47, 47, 12]);
        assert!(t.first_naks_at(100, 40));
        assert_eq!(first(&t), [50, 40, 47, 48, 12]);
        assert!(!t.first_naks_at(100, 40));
    }

    #[test]
    fn take_trims_splits_and_removes() {
        let h = |end| Hole {
            end,
            detected_us: 5,
            last_nak_us: 5,
            deadline_us: 1_000_000,
            naks_sent: 0,
            is_outage: false,
        };
        let mut t = HoleTab::new();
        t.insert(10, h(14));
        t.insert(20, h(20));
        assert_eq!(t.take(9), None);
        assert_eq!(t.take(15), None);
        // Middle: split into 10..=11 and 13..=14.
        assert_eq!(t.take(12), Some(h(14)));
        // Front and back trims, then removal.
        assert_eq!(t.take(10), Some(h(11)));
        assert_eq!(t.take(14), Some(h(14)));
        assert_eq!(t.take(11), Some(h(11)));
        assert_eq!(t.take(13), Some(h(13)));
        assert!(!t.contains(13) && t.contains(20));
        assert_eq!(t.take(20), Some(h(20)));
        assert!(t.is_empty());
    }

    #[test]
    fn replaced_hole_leaves_no_ghost_timer() {
        let k = DueKeys {
            iv: 10_000,
            rw: 0,
            srtt: 20_000,
            min_rtt: 20_000,
            tight: false,
        };
        let h = |last_nak_us| Hole {
            end: 7,
            detected_us: 100,
            last_nak_us,
            deadline_us: 1_000_000,
            naks_sent: 0,
            is_outage: false,
        };
        let mut t = HoleTab::new();
        // Later holes, due far in the future.
        for i in 0..64u64 {
            t.insert(
                100 + i * 2,
                Hole {
                    end: 100 + i * 2,
                    ..h(900_000)
                },
            );
        }
        assert_eq!(t.min_due_at(0, &k), 900_000);
        // Same first sequence three times: one stale timer, one duplicate.
        t.insert(7, h(100));
        t.insert(7, h(500));
        t.insert(7, h(500));
        assert_eq!(t.min_due_at(0, &k), 500);
        assert_eq!(tab_nak_pass(&mut t, 200, &k, 4, 64), Vec::<Vec<u64>>::new());
        assert_eq!(tab_nak_pass(&mut t, 500, &k, 4, 64), vec![vec![7]]);
        assert_eq!(t.min_due_at(500, &k), 10_500);
    }

    /// Worst case for the flat deque: thousands of holes filled in random
    /// order, so each fill moves up to a quarter of the table.
    /// `cargo test --release -p wavey-rt-core --lib holes -- --ignored --nocapture`
    #[test]
    #[ignore = "timing probe"]
    fn bench_random_order_fill() {
        let k = DueKeys {
            iv: 130_000,
            rw: 0,
            srtt: 250_000,
            min_rtt: 250_000,
            tight: false,
        };
        for n in [512u64, 2_048, 8_192, 32_768] {
            let mk = |i: u64| Hole {
                end: i * 2,
                detected_us: i,
                last_nak_us: i,
                deadline_us: 10_000_000,
                naks_sent: 0,
                is_outage: false,
            };
            let mut order: Vec<u64> = (0..n).collect();
            let mut rng = Rng(7);
            for i in (1..order.len()).rev() {
                order.swap(i, rng.below(i as u64 + 1) as usize);
            }
            let mut best = [u128::MAX; 3];
            for _ in 0..5 {
                // Flat table, random fill order.
                let mut t = HoleTab::new();
                for i in 0..n {
                    t.insert(i * 2, mk(i));
                }
                t.min_due_at(0, &k);
                let s = std::time::Instant::now();
                for &i in &order {
                    assert!(t.take(i * 2).is_some());
                }
                best[0] = best[0].min(s.elapsed().as_nanos());
                // Flat table, oldest first (how retransmissions arrive).
                let mut t = HoleTab::new();
                for i in 0..n {
                    t.insert(i * 2, mk(i));
                }
                t.min_due_at(0, &k);
                let s = std::time::Instant::now();
                for i in 0..n {
                    assert!(t.take(i * 2).is_some());
                }
                best[1] = best[1].min(s.elapsed().as_nanos());
                // The BTreeMap this replaced, random order.
                let mut m = Model::default();
                for i in 0..n {
                    m.0.insert(i * 2, mk(i));
                }
                let s = std::time::Instant::now();
                for &i in &order {
                    assert!(m.take(i * 2).is_some());
                }
                best[2] = best[2].min(s.elapsed().as_nanos());
            }
            println!(
                "{n:>6} holes: flat random fill {:>6.1} ns/fill | flat oldest-first {:>5.1} ns/fill | BTreeMap random {:>6.1} ns/fill",
                best[0] as f64 / n as f64,
                best[1] as f64 / n as f64,
                best[2] as f64 / n as f64
            );
        }
    }

    /// After `reserve(n)`, n holes at once (inserted, indexed, NAKed in
    /// full, some left unsent, re-indexed under new keys) never grow the
    /// table's storage.
    #[test]
    fn reserved_table_does_not_grow() {
        let k = |iv| DueKeys {
            iv,
            rw: 0,
            srtt: 20_000,
            min_rtt: 20_000,
            tight: false,
        };
        let mut t = HoleTab::new();
        assert_eq!(t.capacity(), 0);
        t.reserve(128);
        assert!(t.capacity() >= 128);
        let caps = (t.v.capacity(), t.due.capacity(), t.cand.capacity());
        for round in 0..20u64 {
            let base = round * 1_000;
            let now = round * 50_000;
            for i in 0..128u64 {
                t.insert(
                    base + i * 2,
                    Hole {
                        end: base + i * 2,
                        detected_us: now,
                        last_nak_us: now,
                        deadline_us: now as i64 + 10_000_000,
                        naks_sent: 0,
                        is_outage: false,
                    },
                );
            }
            assert_eq!(t.len(), 128);
            // Three NAK passes; the first leaves half the due holes unsent.
            for (pass, per) in [(0u64, 16usize), (1, 64), (2, 64)] {
                let at = now + pass * 15_000;
                let sent = tab_nak_pass(&mut t, at, &k(10_000), 4, per);
                assert!(!sent.is_empty());
                t.min_due_at(at, &k(10_000));
            }
            // The RTT estimate moves: the heap is rebuilt in place.
            t.min_due_at(now + 40_000, &k(12_000));
            for i in 0..128u64 {
                assert!(t.take(base + i * 2).is_some());
            }
            assert!(t.is_empty());
        }
        // Storage only ever grows, so equal capacities mean it never did.
        assert_eq!((t.v.capacity(), t.due.capacity(), t.cand.capacity()), caps);
        // A second reserve of the same size takes nothing more.
        t.reserve(128);
        assert_eq!((t.v.capacity(), t.due.capacity(), t.cand.capacity()), caps);
    }

    #[test]
    fn stale_heap_entries_stay_bounded() {
        let k = DueKeys {
            iv: 10_000,
            rw: 0,
            srtt: 20_000,
            min_rtt: 20_000,
            tight: false,
        };
        let mut t = HoleTab::new();
        let mut now = 0u64;
        for key in 0..50_000u64 {
            now += 100;
            t.insert(
                key * 2,
                Hole {
                    end: key * 2,
                    detected_us: now,
                    last_nak_us: now,
                    deadline_us: now as i64 + 10_000_000,
                    naks_sent: 0,
                    is_outage: false,
                },
            );
            // Fill it before its NAK ever fires: the heap entry goes stale.
            // Not the oldest hole, so the stale entry is buried in the heap.
            if key >= 200 {
                assert!(t.take((key - 199) * 2).is_some());
            }
            if key == 400 {
                assert!(t.take(0).is_some());
            }
            let oldest = if key < 400 { 100 } else { now - 19_800 };
            assert_eq!(t.min_due_at(0, &k), oldest);
            assert!(t.len() <= 201);
            assert!(t.due.len() <= 2 * t.len() + 65, "heap {}", t.due.len());
        }
    }
}
