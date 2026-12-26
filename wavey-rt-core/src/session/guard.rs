//! What a session allows one peer, or somebody who repeats that peer's
//! datagrams, to make it do: which datagrams still say something new, how
//! much work a peer may ask for, and what both default to.

use crate::path::MAX_PATHS;

/// Bounds on what a peer can make a [`Session`](super::Session) hold and do,
/// and on how far back a repeated datagram is recognised.
///
/// The defaults are far from what media needs: each field says how far, as
/// measured over this repository's simulated and real streams (up to 600
/// Mbit/s, 0 to 45 % loss, received one by one or in turns of up to 50 ms).
/// Past a bound the session goes on without what was asked for, as if the
/// datagram had been lost, and works as usual again as soon as the peer asks
/// for less.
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
    /// the long run, whatever it sends. One is an equation or a packet added
    /// to another equation: 400 to 700 instructions, a quarter of what it
    /// takes to receive a source packet. They are counted as they are done.
    /// While there are none left, repairs are dropped as if they had been
    /// lost, and retransmission heals the loss. Default 512.
    ///
    /// To hold a peer to less, lower
    /// [`decoder_rows_per_packet`](Self::decoder_rows_per_packet) as well: a
    /// peer that floods earns with every datagram.
    pub decoder_rows_per_ms: u32,
    /// Row operations a peer may cause for each source packet and repair
    /// received from it (of an encrypted session: each authentic one), on
    /// top of that. The faster a stream the more it has to recover, so a
    /// limit by time alone is too much for a slow one or too little for a
    /// fast one.
    ///
    /// Default 32. Streams of 200 to 600 Mbit/s with 10 to 25 % loss and
    /// datagrams 9 to 20 ms out of order are not changed by 24 (16 of 288
    /// are by 20). Repairs alone, sent to be as costly as they can, take 200
    /// each without a limit.
    pub decoder_rows_per_packet: u32,
    /// Row operations a peer may save up for a burst. Default 65,536; those
    /// streams are not changed by half of that.
    pub decoder_rows_burst: u32,
    /// Row operations for the datagrams of one instant, that is of one turn
    /// of an engine, for each millisecond since the turn before (at least
    /// one), on top of what they bring themselves
    /// ([`decoder_rows_per_packet`](Self::decoder_rows_per_packet)): what
    /// other sessions on the thread may have to wait for. A turn that comes
    /// late has more to do, so it may take more, up to the burst. Default
    /// 32,768; those streams are not changed by 24,576 (2 are by 16,384).
    pub decoder_rows_per_turn: u32,
    /// Memory the FEC decoder may take (bytes). A decoder found to hold more
    /// when a repair arrives is emptied first. Default 3 MiB, which is more
    /// than it can take (1 MB).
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
    /// Memory that was not needed for this long is freed (µs): that of the
    /// receive direction at the latest after four times that, that of the send
    /// direction by [`Session::release_send_memory`](super::Session::release_send_memory),
    /// which the engine of `wavey-rt-mio` calls. Default 5 s, so that the memory
    /// a large key frame takes is still there for the next one. `u64::MAX` keeps
    /// it for good. The sessions of a thread share the memory of what they
    /// receive, so there the shortest time among them applies, and what the
    /// thread keeps when its last session has closed, up to 0.6 MB, stays for
    /// the next one.
    ///
    /// Sessions that come to rest together do not free it together: each looks
    /// at another time for what it had received, and the engine takes what was
    /// to be sent from a few sessions at a time. The copies of what a session
    /// sends, 92 KiB for 64 packets, have a memory mapping of their own on 64-bit
    /// Linux (the first 32,768 of a process), so that they go back to the system
    /// one by one. A thread keeps up to 512 of them, 48 MB, for whichever session
    /// sends next, until nobody has needed them for a minute. Beyond those the
    /// first copy after a rest takes a new mapping: where one engine sent 160 bytes
    /// of its own to each of 2,000 sessions at the same instant, the last left
    /// 3 ms later than if all had kept their memory, with 10,000 sessions 15 ms
    /// (a Zen 5). Whoever cannot wait for that sets `u64::MAX`. Shared buffers
    /// ([`Session::send_frame_shared`](super::Session::send_frame_shared)) are not
    /// copied.
    ///
    /// The rest is up to the system's allocator. That of glibc hands all that is
    /// free at the end of its heap to the kernel in one call, however much that
    /// is. `MALLOC_TRIM_THRESHOLD_` in the environment stops it only on the main
    /// thread: an engine on a thread of its own uses another heap, which glibc
    /// makes of pieces of 64 MB, and it unmaps every piece that is empty whatever
    /// that setting says.
    pub memory_hold_us: u64,
}

impl Default for SessionLimits {
    fn default() -> Self {
        Self {
            replay_window: 4_096,
            decoder_rows_per_ms: 512,
            decoder_rows_per_packet: 32,
            decoder_rows_burst: 65_536,
            decoder_rows_per_turn: 32_768,
            decoder_bytes: 3 << 20,
            nak_lookups_per_ms: 2_048,
            nak_lookups_burst: 32_768,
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
/// path, counted on past 32 bits. Those since the last disorder, all in a
/// row, are remembered by their ends, so that the next one in order costs an
/// addition; those before are in a bitmap that slides with the newest.
struct Seen {
    newest: u64,
    /// `run..=newest` have all arrived. After the newest: none has yet.
    run: u64,
    /// The newest that is in `bits`, and never after `run`.
    noted: u64,
    /// One bit for each sequence number, in place (`seq` modulo the size);
    /// a power of two words, none before the first disorder.
    bits: Box<[u64]>,
}

/// What sequence number 0 of a session counts as. Not 0, so that one before
/// it is still a number.
const FIRST: u64 = 1 << 32;

/// How far ahead of the newest a datagram may be: at 30,000 packets a second
/// the packets of six hours. Sequence numbers come round, so one further on
/// is taken for one of long ago that is repeated. So is one as far behind: a
/// little further back and it would be ahead of what the receiver waits for.
const AHEAD: u32 = 5 << 27;

impl Default for Seen {
    /// None has arrived. The first is counted by those on other paths.
    fn default() -> Self {
        Self {
            newest: FIRST - 1,
            run: FIRST,
            noted: FIRST,
            bits: Box::default(),
        }
    }
}

impl Seen {
    /// Words of the bitmap for a window of `packets`.
    fn words(packets: u32) -> usize {
        (packets.clamp(128, 1 << 24) as usize)
            .next_power_of_two()
            .div_ceil(64)
    }

    fn is_empty(&self) -> bool {
        self.run > self.newest
    }

    /// Notes `seq` if it is the one after the newest. (There is none after
    /// nothing, whatever its number.)
    #[inline(always)]
    fn follows(&mut self, seq: u32) -> bool {
        let next = self.newest + 1;
        let follows = next as u32 == seq && !self.is_empty();
        if follows {
            self.newest = next;
        }
        follows
    }

    /// Notes one that is near the newest, as on a path that takes turns with
    /// another or where neighbours change places, if everything so far is in
    /// the bitmap.
    #[inline]
    fn near(&mut self, seq: u32) -> Option<Arrival> {
        if self.noted != self.newest || self.bits.is_empty() {
            return None;
        }
        let ahead = i64::from(seq.wrapping_sub(self.newest as u32) as i32);
        let seq = self.newest.wrapping_add_signed(ahead);
        if ahead <= 0 {
            return (ahead.unsigned_abs() as usize <= self.reach()).then(|| self.mark_late(seq));
        }
        if ahead > 64 {
            return None;
        }
        if seq >> 6 != self.newest >> 6 {
            let w = self.word(seq);
            self.bits[w] = 0;
        }
        self.note(seq);
        (self.newest, self.run, self.noted) = (seq, seq, seq);
        Some(Arrival::Newest)
    }

    /// Notes any other.
    fn mark_disorder(&mut self, seq: u64, words: usize) -> Arrival {
        if self.is_empty() {
            (self.newest, self.run, self.noted) = (seq, seq, seq);
            if !self.bits.is_empty() {
                self.note(seq);
            }
            return Arrival::Newest;
        }
        if self.bits.is_empty() {
            self.bits = vec![0; words].into_boxed_slice();
            self.noted = self.run;
        }
        self.note_run();
        if seq > self.newest {
            self.enter(seq);
            (self.newest, self.run, self.noted) = (seq, seq, seq);
            self.note(seq);
            return Arrival::Newest;
        }
        if self.newest - seq > self.reach() as u64 {
            return Arrival::Unproven;
        }
        self.mark_late(seq)
    }

    /// Notes one within reach behind the newest.
    #[inline]
    fn mark_late(&mut self, seq: u64) -> Arrival {
        if self.noted(seq) {
            return Arrival::Unproven;
        }
        self.note(seq);
        Arrival::Late
    }

    /// How far behind the newest is still told apart: the word that holds
    /// the newest is only partly behind it.
    #[inline]
    fn reach(&self) -> usize {
        (self.bits.len() - 1) * 64
    }

    #[inline]
    fn word(&self, seq: u64) -> usize {
        (seq >> 6) as usize & (self.bits.len() - 1)
    }

    #[inline]
    fn note(&mut self, seq: u64) {
        let w = self.word(seq);
        self.bits[w] |= 1 << (seq & 63);
    }

    #[inline]
    fn noted(&self, seq: u64) -> bool {
        self.bits[self.word(seq)] & 1 << (seq & 63) != 0
    }

    /// Empties the words after that of `noted`, up to that of `seq`: they
    /// hold bits of a window ago.
    fn enter(&mut self, seq: u64) {
        let (last, end) = (self.noted >> 6, seq >> 6);
        for w in last + 1..=end.min(last + self.bits.len() as u64) {
            let w = w as usize & (self.bits.len() - 1);
            self.bits[w] = 0;
        }
    }

    /// Brings the bitmap up to date.
    fn note_run(&mut self) {
        self.enter(self.newest);
        let first = self.run.max(self.newest - self.reach() as u64);
        let last = self.newest >> 6;
        let mut bits = u64::MAX << (first & 63);
        for at in first >> 6..last {
            let w = at as usize & (self.bits.len() - 1);
            self.bits[w] |= bits;
            bits = u64::MAX;
        }
        let w = last as usize & (self.bits.len() - 1);
        self.bits[w] |= bits & (u64::MAX >> (63 - (self.newest & 63)));
        (self.run, self.noted) = (self.newest, self.newest);
    }

    fn contains(&self, seq: u64) -> bool {
        if (self.run..=self.newest).contains(&seq) {
            return true;
        }
        !self.bits.is_empty()
            && seq < self.newest
            && self.newest - seq <= self.reach() as u64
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
/// both copies count, and a repeated one does not. All paths count from the
/// same start, by the newest that has arrived on any: a path that was idle
/// while the others went on for billions of packets is behind, not ahead.
/// Allocates nothing until a datagram arrives out of order, and then 512
/// bytes (by default) for each kind that does on each path.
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
        if let Some(p) = self.paths.first_mut() {
            if p.0 == path && p.1[kind as usize].follows(seq) {
                return Arrival::Newest;
            }
        }
        self.arrived_elsewhere(kind, path, seq)
    }

    #[inline(never)]
    fn arrived_elsewhere(&mut self, kind: Kind, path: u8, seq: u32) -> Arrival {
        if let Some(p) = self.paths.iter_mut().take(MAX_PATHS).find(|p| p.0 == path) {
            let seen = &mut p.1[kind as usize];
            if seen.follows(seq) {
                return Arrival::Newest;
            }
            if let Some(arrival) = seen.near(seq) {
                return arrival;
            }
        }
        self.arrived_far(kind, path, seq)
    }

    #[inline(never)]
    fn arrived_far(&mut self, kind: Kind, path: u8, seq: u32) -> Arrival {
        if self.long_ago(kind, seq) {
            return Arrival::Unproven;
        }
        let i = self.index_of(path);
        let seq = self.count(kind, seq);
        self.paths[i].1[kind as usize].mark_disorder(seq, self.words)
    }

    /// The newest of `kind` on any path.
    #[inline]
    fn newest(&self, kind: Kind) -> Option<u64> {
        let of_kind = self.paths.iter().map(|p| &p.1[kind as usize]);
        of_kind.filter(|s| !s.is_empty()).map(|s| s.newest).max()
    }

    /// Whether `seq` is too far from the newest of `kind` on any path to be one
    /// of now (see [`AHEAD`]).
    pub fn long_ago(&self, kind: Kind, seq: u32) -> bool {
        let far = |n: u64| (seq.wrapping_sub(n as u32) as i32).unsigned_abs() > AHEAD;
        self.newest(kind).is_some_and(far)
    }

    /// `seq` counted on past 32 bits: the one nearest to the newest of its
    /// kind on any path.
    #[inline]
    fn count(&self, kind: Kind, seq: u32) -> u64 {
        match self.newest(kind) {
            Some(n) => n.wrapping_add_signed(i64::from(seq.wrapping_sub(n as u32) as i32)),
            None => FIRST + u64::from(seq),
        }
    }

    #[inline]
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
        self.paths.len() > 1 && {
            let seq = self.count(kind, seq);
            self.paths
                .iter()
                .any(|p| p.0 != path && p.1[kind as usize].contains(seq))
        }
    }
}

/// Work a peer may ask for: so much per millisecond, more for what it sends,
/// and up to `burst` saved while it asks for less.
pub(super) struct Budget {
    /// In thousandths; less than nothing after work whose cost was not known
    /// before it was done.
    left: i64,
    at_us: u64,
    /// Spent at `at_us`, earned at it, and the whole milliseconds since the
    /// time before (at least one).
    now: u64,
    earned: u64,
    ms: u32,
}

impl Budget {
    pub fn full(burst: u32) -> Self {
        Self {
            left: i64::from(burst) * 1_000,
            at_us: 0,
            now: 0,
            earned: 0,
            ms: 1,
        }
    }

    /// It is `now_us`, and what the peer has sent since the last time is good
    /// for `earned`.
    #[inline]
    pub fn refill(&mut self, now_us: u64, earned: u64, per_ms: u32, burst: u32) {
        let mut more = earned.saturating_mul(1_000);
        let since = now_us.saturating_sub(self.at_us);
        if since != 0 {
            self.at_us = now_us;
            (self.now, self.earned) = (0, 0);
            self.ms = (since / 1_000).clamp(1, u32::MAX.into()) as u32;
            more = more.saturating_add(since.saturating_mul(u64::from(per_ms)));
        }
        self.earned = self.earned.saturating_add(earned);
        self.left = self
            .left
            .saturating_add_unsigned(more)
            .min(i64::from(burst) * 1_000);
    }

    /// Whether there is enough left for `cost`. `at_once` bounds what is spent
    /// at one instant, for each millisecond since the last one: what arrived
    /// in ten milliseconds is ten times as much work.
    #[inline]
    pub fn allows(&self, cost: u32, at_once: u32) -> bool {
        let most = u64::from(at_once) * u64::from(self.ms);
        self.left >= i64::from(cost) * 1_000
            && self.now.saturating_add(cost.into()) <= most.saturating_add(self.earned)
    }

    #[inline]
    pub fn charge(&mut self, cost: u64) {
        let thousandths = i64::try_from(cost.saturating_mul(1_000)).unwrap_or(i64::MAX);
        self.left = self.left.saturating_sub(thousandths);
        self.now = self.now.saturating_add(cost);
    }

    /// Takes `cost`, or nothing and returns false.
    #[inline]
    pub fn take(&mut self, now_us: u64, cost: u32, per_ms: u32, burst: u32, at_once: u32) -> bool {
        self.refill(now_us, 0, per_ms, burst);
        let enough = self.allows(cost, at_once);
        if enough {
            self.charge(cost.into());
        }
        enough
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
        let k = Kind::Source;
        for start in [0u32, 1, 5, 1_000, 1 << 31, u32::MAX - 300] {
            for reach in [2u32, 70, 300, 5_000] {
                let mut g = ReplayGuard::new(256);
                let size = 256;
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
                    let has = |g: &ReplayGuard, seq| {
                        let seq = g.count(k, seq);
                        g.paths.first().is_some_and(|p| p.1[0].contains(seq))
                    };
                    // Beyond the window it may still know a packet of a long
                    // run, but never one that did not arrive.
                    let (known, had) = (n != 0 && set.contains(&seq), has(&g, seq));
                    if newest.wrapping_sub(seq) <= size - 64 {
                        assert_eq!(had, known, "{start} {reach} {n}");
                    }
                    assert!(known || !had, "{start} {reach} {n}");
                    assert_eq!(g.arrived(k, 0, seq), want, "{start} {reach} {n}");
                    set.insert(seq);
                    let other = newest.wrapping_sub(rnd(size - 63));
                    assert_eq!(has(&g, other), set.contains(&other), "{start} {n}");
                    assert!(!has(&g, newest.wrapping_add(1 + rnd(300))));
                }
            }
        }
    }

    /// A backup path that is needed after any number of packets on the
    /// others shows where the peer is, from its first datagram on, and what
    /// it carried before still does not.
    #[test]
    fn a_path_idle_for_billions_of_packets_is_not_a_replay() {
        for kind in [Kind::Source, Kind::Repair, Kind::Feedback] {
            for idle in [100u64, 1 << 20, (1 << 31) + 1_000, 3 << 30, 5 << 30] {
                let mut g = ReplayGuard::new(4_096);
                for seq in 0..100 {
                    g.arrived(kind, (seq % 2) as u8, seq);
                }
                let mut at = 100;
                while at < 100 + idle {
                    at = (at + (1 << 29)).min(100 + idle);
                    assert_eq!(g.arrived(kind, 0, at as u32), Arrival::Newest);
                }
                for seq in at + 1..at + 300 {
                    assert_eq!(g.arrived(kind, 1, seq as u32), Arrival::Newest, "{idle}");
                    assert_eq!(g.arrived(kind, 1, seq as u32), Arrival::Unproven);
                    assert_eq!(g.arrived(kind, 0, seq as u32), Arrival::Newest);
                }
                if idle <= 3 << 30 {
                    assert_eq!(g.arrived(kind, 1, 99), Arrival::Unproven);
                }
                assert_eq!(g.arrived(kind, 1, at as u32 - 1), Arrival::Late);
            }
        }
    }

    /// A path that so far carried only another kind of datagram, whatever the
    /// first number of the new kind.
    #[test]
    fn a_kind_new_to_a_path_is_counted_as_on_the_others() {
        for first in [0, 1, 1 << 20, u32::MAX] {
            let mut g = ReplayGuard::new(4_096);
            g.arrived(Kind::Repair, 0, 1);
            g.arrived(Kind::Source, 1, first.wrapping_sub(100));
            let here = (0..40).chain([42]).map(|n| first.wrapping_add(n));
            for seq in here.clone() {
                assert_eq!(g.arrived(Kind::Source, 0, seq), Arrival::Newest, "{first} {seq}");
            }
            let late = first.wrapping_add(41);
            assert_eq!(g.arrived(Kind::Source, 0, late), Arrival::Late, "{first}");
            for seq in here.chain([late]) {
                assert_eq!(g.arrived(Kind::Source, 0, seq), Arrival::Unproven, "{first} {seq}");
            }
        }
    }

    /// Nor does the first number of a kind on a path, whatever it is, move the
    /// others on by the whole range.
    #[test]
    fn a_kind_new_to_a_path_does_not_move_the_others() {
        for first in [0, 1, 1 << 20, u32::MAX - 20] {
            for behind in 0..64u32 {
                let mut g = ReplayGuard::new(0);
                g.arrived(Kind::Repair, 1, 1);
                for n in 0..10 {
                    g.arrived(Kind::Feedback, 0, first.wrapping_add(n));
                }
                // (In order again after a gap.)
                g.arrived(Kind::Feedback, 0, first.wrapping_add(20));
                g.arrived(Kind::Feedback, 0, first.wrapping_add(21));
                g.arrived(Kind::Feedback, 1, first.wrapping_add(20).wrapping_sub(behind));
                for n in (0..10).chain([20, 21]) {
                    let seq = first.wrapping_add(n);
                    let again = g.arrived(Kind::Feedback, 0, seq);
                    assert_eq!(again, Arrival::Unproven, "{first} {behind} {n}");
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
        // After three milliseconds three times that.
        let mut b = Budget::full(100);
        assert!(b.take(1_000, 1, 0, 100, 3) && b.take(4_900, 9, 0, 100, 3));
        assert!(!b.take(4_900, 1, 0, 100, 3) && b.take(5_800, 3, 0, 100, 3));
        assert!(!b.take(5_800, 1, 0, 100, 3));
        let mut none = Budget::full(u32::MAX);
        for _ in 0..1_000 {
            assert!(none.take(5, 1 << 20, u32::MAX, u32::MAX, u32::MAX));
        }
    }

    /// What the peer sends pays for work too, at once and up to the burst, and
    /// work that took more than there was is paid off before there is more.
    #[test]
    fn a_budget_grows_with_what_arrives() {
        let mut b = Budget::full(0);
        b.refill(1_000, 0, 0, 100);
        assert!(!b.allows(1, 3));
        // Ten earned: they count at this instant, beside the three.
        b.refill(1_000, 10, 0, 100);
        assert!(b.allows(10, 3) && !b.allows(11, 3));
        b.charge(10);
        assert!(!b.allows(1, 3));
        // What is saved of it is taken a little at a time.
        b.refill(2_000, 1_000, 0, 100);
        assert!(b.allows(100, 3) && !b.allows(101, 3));
        b.refill(3_000, 0, 0, 100);
        assert!(b.allows(3, 3) && !b.allows(4, 3));
        // In debt by 400: a millisecond is good for 150.
        b.charge(500);
        for (at, enough) in [
            (3_000, false),
            (4_000, false),
            (5_000, false),
            (6_000, true),
        ] {
            b.refill(at, 0, 150, 100);
            assert_eq!(b.allows(50, 1_000), enough, "{at}");
        }
        b.charge(u64::MAX);
        b.refill(u64::MAX, u64::MAX, u32::MAX, 100);
        assert!(b.allows(100, u32::MAX) && !b.allows(101, u32::MAX));
    }
}
