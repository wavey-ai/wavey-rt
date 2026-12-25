//! What a session allows one peer, or somebody who repeats that peer's
//! datagrams, to make it do: which datagrams still say something new, how
//! much work a peer may ask for, and what both default to.

use crate::path::MAX_PATHS;

/// Bounds on what a peer can make a [`Session`](super::Session) hold and do,
/// and on how far back a repeated datagram is recognised.
///
/// The defaults are far from what media needs: each field says how far, as
/// measured over this repository's simulated and real streams (up to 324
/// Mbit/s, 0 to 45 % loss). Past a bound the session goes on without what was
/// asked for, as if the datagram had been lost, and works as usual again as
/// soon as the peer asks for less.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionLimits {
    /// Encrypted sessions recognise a datagram that arrives a second time.
    /// They remember this many sequence numbers behind the newest one, for
    /// each path and each kind of datagram (rounded up to a power of two, at
    /// least 128; 1 bit each). An older Feedback or repair is refused, since
    /// nobody can tell whether it was here before; an older source packet is
    /// received but not used as a clock, an echo or a sign of where the peer
    /// is. Default 4,096: 4K video at 324 Mbit/s for 136 ms. Repairs were
    /// seen up to 105 behind, Feedback 1. Source packets that are sent again
    /// can be further behind, but are none of those three anyway.
    pub replay_window: u32,
    /// Row operations of the FEC decoder a peer may cause per millisecond in
    /// the long run. One is the work of adding one packet, or an equation
    /// about 64 of them, to another: about 1,100 instructions. They are
    /// estimated from above before the work is done; repairs that would take
    /// more are dropped, and retransmission heals the loss.
    ///
    /// Default 16,384, which is about a core: heavy loss at a high rate takes
    /// that much. Of 8,481 simulated lossy streams none needed more, and 59
    /// more than 4,096, so a server that does not know its senders can set
    /// that and lose a little FEC on the worst links.
    pub decoder_rows_per_ms: u32,
    /// Row operations a peer may save up for a burst. Default 131,072; at the
    /// default rate the most seen was 90,538 (320 packets a frame, 25 %
    /// loss, 250 ms round trip), and all but 15 streams stayed below 9,700.
    pub decoder_rows_burst: u32,
    /// Row operations for the datagrams of one instant, that is of one turn
    /// of an engine: what other sessions on the thread may have to wait for.
    /// Default 16,384, one to two milliseconds; the most seen was 7,168.
    pub decoder_rows_per_turn: u32,
    /// Memory the FEC decoder may take (bytes). A decoder found to hold more
    /// when a repair arrives is emptied first. Default 3 MiB; the most seen
    /// was 1.12 MB, with 25 % loss and 250 ms round trip.
    pub decoder_bytes: u32,
    /// Packets a peer may have looked up per millisecond by naming them in
    /// NAK ranges. Further ranges of a Feedback are ignored; a receiver asks
    /// again. Default 2,048; streams were seen to use up to 130 per
    /// millisecond over 10 ms.
    pub nak_lookups_per_ms: u32,
    /// Lookups a peer may save up for a burst. Default 32,768, the whole
    /// send window of the largest preset; up to 890 in one millisecond were
    /// seen.
    pub nak_lookups_burst: u32,
    /// Chunks of receive memory (64 packets, 92 KiB each) a session may use
    /// however few packets are in them. Default 8. With
    /// [`packets_per_chunk`](Self::packets_per_chunk) as it is, streams were
    /// seen to need 5.
    pub sparse_chunks: u32,
    /// Beyond those, the packets that must be held for each chunk on
    /// average. A packet that would need another chunk before that is
    /// dropped and counted in `out_of_window`. Default 16, a quarter of a
    /// full chunk: enough for a window with three packets in four missing.
    pub packets_per_chunk: u32,
    /// Receive memory that was not needed for this long is freed (µs), at
    /// the latest after twice the time. Default 5 s, so that the memory a
    /// large key frame takes is still there for the next one. `u64::MAX`
    /// keeps it for good.
    pub memory_hold_us: u64,
}

impl Default for SessionLimits {
    fn default() -> Self {
        Self {
            replay_window: 4_096,
            decoder_rows_per_ms: 16_384,
            decoder_rows_burst: 131_072,
            decoder_rows_per_turn: 16_384,
            decoder_bytes: 3 << 20,
            nak_lookups_per_ms: 2_048,
            nak_lookups_burst: 32_768,
            sparse_chunks: 8,
            packets_per_chunk: 16,
            memory_hold_us: 5_000_000,
        }
    }
}

/// What a datagram says about where its sender is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    /// The newest of its kind on its path: its source address is the peer's.
    Newest,
    /// Here for the first time, behind a newer one: it was overtaken on the
    /// way. The peer may have moved since.
    Late,
    /// Nothing: a repeated datagram, one too old to tell, or, in an
    /// encrypted session, one without an authentication tag. Anybody may
    /// have sent it from anywhere.
    Unproven,
}

/// The sequence numbers that have arrived of one kind of datagram on one
/// path. Those since the last disorder, all in a row, are remembered by
/// their ends, so that the next one in order costs an addition; those before
/// are in a bitmap that slides with the newest.
struct Seen {
    newest: u32,
    /// `run..=newest` have all arrived. After the newest: none has yet.
    run: u32,
    /// The newest that is in `bits`, and never after `run`.
    noted: u32,
    /// One bit for each sequence number, in place (`seq` modulo the size);
    /// a power of two words, none before the first disorder.
    bits: Box<[u64]>,
}

impl Default for Seen {
    fn default() -> Self {
        Self {
            newest: 0,
            run: 1,
            noted: 0,
            bits: Box::default(),
        }
    }
}

/// Sequence numbers in words: `seq >> 6`, which wraps here.
const WORDS: u32 = u32::MAX >> 6;

impl Seen {
    /// Words of the bitmap for a window of `packets`.
    fn words(packets: u32) -> usize {
        (packets.clamp(128, 1 << 24) as usize)
            .next_power_of_two()
            .div_ceil(64)
    }

    #[inline(always)]
    fn mark(&mut self, seq: u32, words: usize) -> Arrival {
        if seq == self.newest.wrapping_add(1) {
            self.newest = seq;
            return Arrival::Newest;
        }
        self.mark_disorder(seq, words)
    }

    #[inline(never)]
    fn mark_disorder(&mut self, seq: u32, words: usize) -> Arrival {
        if self.bits.is_empty() {
            self.bits = vec![0; words].into_boxed_slice();
            if self.run == self.newest.wrapping_add(1) {
                // The very first.
                (self.newest, self.run, self.noted) = (seq, seq, seq);
                self.note(seq);
                return Arrival::Newest;
            }
            self.noted = self.run;
        }
        self.note_run();
        let ahead = seq.wrapping_sub(self.newest);
        if ahead != 0 && ahead < 1 << 31 {
            self.enter(seq);
            (self.newest, self.run, self.noted) = (seq, seq, seq);
            self.note(seq);
            return Arrival::Newest;
        }
        if ahead.wrapping_neg() as usize > self.reach() || self.noted(seq) {
            return Arrival::Unproven;
        }
        self.note(seq);
        Arrival::Late
    }

    /// How far behind the newest is still told apart: the word that holds
    /// the newest is only partly behind it.
    fn reach(&self) -> usize {
        (self.bits.len() - 1) * 64
    }

    fn word(&self, seq: u32) -> usize {
        (seq >> 6) as usize & (self.bits.len() - 1)
    }

    fn note(&mut self, seq: u32) {
        let w = self.word(seq);
        self.bits[w] |= 1 << (seq & 63);
    }

    fn noted(&self, seq: u32) -> bool {
        self.bits[self.word(seq)] & 1 << (seq & 63) != 0
    }

    /// Empties the words after that of `noted`, up to that of `seq`: they
    /// hold bits of a window ago.
    fn enter(&mut self, seq: u32) {
        let entered = (seq >> 6).wrapping_sub(self.noted >> 6) & WORDS;
        for i in 1..=(entered as usize).min(self.bits.len()) {
            let w = ((self.noted >> 6) as usize + i) & (self.bits.len() - 1);
            self.bits[w] = 0;
        }
    }

    /// Brings the bitmap up to date.
    fn note_run(&mut self) {
        self.enter(self.newest);
        let far = self.newest.wrapping_sub(self.run) as usize > self.reach();
        let first = if far {
            self.newest.wrapping_sub(self.reach() as u32)
        } else {
            self.run
        };
        let (mut at, last) = (first >> 6, self.newest >> 6);
        let mut bits = u64::MAX << (first & 63);
        while at != last {
            let w = at as usize & (self.bits.len() - 1);
            self.bits[w] |= bits;
            bits = u64::MAX;
            at = (at + 1) & WORDS;
        }
        let w = at as usize & (self.bits.len() - 1);
        self.bits[w] |= bits & (u64::MAX >> (63 - (self.newest & 63)));
        (self.run, self.noted) = (self.newest, self.newest);
    }

    fn contains(&self, seq: u32) -> bool {
        if seq.wrapping_sub(self.run) <= self.newest.wrapping_sub(self.run) {
            return self.run != self.newest.wrapping_add(1);
        }
        !self.bits.is_empty()
            && self.newest.wrapping_sub(seq) as usize <= self.reach()
            && self.noted(seq)
    }
}

/// The kinds of datagram that carry a tag. Each has its own sequence.
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Source,
    Repair,
    Feedback,
}

/// Replay protection of an encrypted session.
///
/// The copies of a packet that go out on two paths share its sequence number
/// and differ in the path they name, so each path is remembered on its own:
/// both copies count, and a repeated one does not. Allocates nothing until
/// a datagram arrives out of order, and then 512 bytes (by default) for each
/// kind that does on each path.
pub(super) struct ReplayGuard {
    words: usize,
    /// In order of appearance. Paths beyond [`MAX_PATHS`], which the path
    /// table does not follow either, share one more entry.
    paths: Vec<(u8, [Seen; 3])>,
}

impl ReplayGuard {
    pub fn new(window: u32) -> Self {
        Self {
            words: Seen::words(window),
            paths: Vec::new(),
        }
    }

    /// Notes an authentic datagram.
    #[inline]
    pub fn arrived(&mut self, kind: Kind, path: u8, seq: u32) -> Arrival {
        match self.paths.first_mut() {
            Some(p) if p.0 == path => p.1[kind as usize].mark(seq, self.words),
            _ => self.arrived_elsewhere(kind, path, seq),
        }
    }

    #[inline(never)]
    fn arrived_elsewhere(&mut self, kind: Kind, path: u8, seq: u32) -> Arrival {
        let i = self.index_of(path);
        self.paths[i].1[kind as usize].mark(seq, self.words)
    }

    fn index_of(&mut self, path: u8) -> usize {
        if let Some(i) = self.paths.iter().take(MAX_PATHS).position(|p| p.0 == path) {
            return i;
        }
        if self.paths.len() <= MAX_PATHS {
            self.paths.push((path, Default::default()));
        }
        self.paths.len() - 1
    }

    /// Whether a packet that [`arrived`](Self::arrived) on `path` has come
    /// over another path too.
    #[inline]
    pub fn came_over_another_path(&self, kind: Kind, path: u8, seq: u32) -> bool {
        self.paths.len() > 1
            && self
                .paths
                .iter()
                .any(|p| p.0 != path && p.1[kind as usize].contains(seq))
    }
}

/// Work a peer may ask for: so much per millisecond, and up to `burst` saved
/// while it asks for less.
pub(super) struct Budget {
    /// In thousandths.
    left: u64,
    at_us: u64,
    /// Taken at `at_us`.
    now: u32,
}

impl Budget {
    pub fn full(burst: u32) -> Self {
        Self {
            left: u64::from(burst) * 1_000,
            at_us: 0,
            now: 0,
        }
    }

    /// Takes `cost`, or nothing and returns false. `at_once` bounds what is
    /// taken at the same `now_us`.
    #[inline]
    pub fn take(&mut self, now_us: u64, cost: u32, per_ms: u32, burst: u32, at_once: u32) -> bool {
        let since = now_us.saturating_sub(self.at_us);
        if since != 0 {
            self.at_us = now_us;
            self.now = 0;
            self.left = self
                .left
                .saturating_add(since.saturating_mul(u64::from(per_ms)))
                .min(u64::from(burst) * 1_000);
        }
        let now = self.now.saturating_add(cost);
        match self.left.checked_sub(u64::from(cost) * 1_000) {
            Some(left) if now <= at_once => {
                (self.left, self.now) = (left, now);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Against a plain set of everything that arrived, for sequences that
    /// jump, wrap, fall behind and go on in order for less and more than a
    /// window.
    #[test]
    fn seen_matches_a_set() {
        let mut x = 0x1234_5678u64;
        let mut rnd = |n: u32| {
            x = x.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            ((x >> 33) as u32) % n
        };
        for start in [0u32, 1, 5, 1_000, u32::MAX - 300] {
            for reach in [2u32, 70, 300, 5_000] {
                let mut s = Seen::default();
                let (words, size) = (Seen::words(256), 256);
                let mut set = HashSet::new();
                let (mut newest, mut in_order) = (start, 0);
                for n in 0..20_000 {
                    if rnd(200) == 0 {
                        in_order = rnd(700);
                    }
                    let seq = if n == 0 {
                        start
                    } else if in_order > 0 {
                        in_order -= 1;
                        newest.wrapping_add(1)
                    } else if rnd(2) == 0 {
                        newest.wrapping_add(1 + rnd(reach))
                    } else {
                        newest.wrapping_sub(rnd(400))
                    };
                    let ahead = seq.wrapping_sub(newest);
                    let want = if n == 0 || (ahead != 0 && ahead < 1 << 31) {
                        newest = seq;
                        Arrival::Newest
                    } else if ahead.wrapping_neg() > size - 64 || set.contains(&seq) {
                        Arrival::Unproven
                    } else {
                        Arrival::Late
                    };
                    // Beyond the window it may still know a packet of a long
                    // run, but never one that did not arrive.
                    let (has, known) = (s.contains(seq), n != 0 && set.contains(&seq));
                    if newest.wrapping_sub(seq) <= size - 64 {
                        assert_eq!(has, known, "{start} {reach} {n}");
                    }
                    assert!(known || !has, "{start} {reach} {n}");
                    assert_eq!(s.mark(seq, words), want, "{start} {reach} {n}");
                    set.insert(seq);
                    let other = newest.wrapping_sub(rnd(size - 63));
                    assert_eq!(s.contains(other), set.contains(&other), "{start} {n}");
                    assert!(!s.contains(newest.wrapping_add(1 + rnd(300))));
                }
            }
        }
    }

    #[test]
    fn both_copies_of_a_packet_count_once_each() {
        let mut g = ReplayGuard::new(0);
        assert_eq!(g.arrived(Kind::Source, 0, 9), Arrival::Newest);
        assert!(!g.came_over_another_path(Kind::Source, 0, 9));
        assert_eq!(g.arrived(Kind::Source, 1, 9), Arrival::Newest);
        assert!(g.came_over_another_path(Kind::Source, 1, 9));
        assert!(!g.came_over_another_path(Kind::Repair, 1, 9));
        for path in [0, 1] {
            assert_eq!(g.arrived(Kind::Source, path, 9), Arrival::Unproven);
            assert_eq!(g.arrived(Kind::Repair, path, 9), Arrival::Newest);
        }
        // More paths than the path table follows: still no repeats.
        for path in 2..200 {
            assert_eq!(
                g.arrived(Kind::Feedback, path, path.into()),
                Arrival::Newest
            );
            assert_eq!(
                g.arrived(Kind::Feedback, path, path.into()),
                Arrival::Unproven
            );
        }
        assert_eq!(g.paths.len(), MAX_PATHS + 1);
    }

    #[test]
    fn a_budget_refills_with_time_and_never_overflows() {
        let mut b = Budget::full(10);
        assert!(b.take(1_000, 10, 2, 10, u32::MAX));
        assert!(!b.take(1_000, 1, 2, 10, u32::MAX));
        assert!(!b.take(1_499, 1, 2, 10, u32::MAX));
        assert!(b.take(1_500, 1, 2, 10, u32::MAX));
        assert!(!b.take(900, 1, 2, 10, u32::MAX));
        assert!(b.take(u64::MAX, 10, u32::MAX, 10, u32::MAX));
        assert!(!b.take(u64::MAX, 1, u32::MAX, 10, u32::MAX));
        // No more than 3 at once, whatever was saved.
        let mut b = Budget::full(10);
        assert!(b.take(7, 2, 0, 10, 3) && !b.take(7, 2, 0, 10, 3) && b.take(7, 1, 0, 10, 3));
        assert!(!b.take(7, 1, 0, 10, 3) && b.take(8, 3, 0, 10, 3));
        let mut none = Budget::full(u32::MAX);
        for _ in 0..1_000 {
            assert!(none.take(5, 1 << 20, u32::MAX, u32::MAX, u32::MAX));
        }
    }
}
