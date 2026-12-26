//! Asking for the memory of the sessions that come next.
//!
//! With many sessions on one engine, the state of nearly every one that is
//! visited has left the L1 and L2 caches since its last visit, and a visit
//! waits for some twenty cache lines, several of them one after the other: the
//! slot leads to the session, the session to its buffers and keys. The engine
//! knows who is next, though: a batch of datagrams, the list of due sessions
//! and the list of those with media are all in hand before the first of them
//! is looked at. So it asks for the lines of the next few while it works on
//! one, in steps, each reading what an earlier step has asked for.
//!
//! A hint reads the slot table and the sessions as they are at that moment,
//! through checks of its own, and changes nothing; the visit itself looks
//! everything up again. A session that is closed, moved or replaced in
//! between costs a few wasted loads.
//!
//! Hints that find everything in the cache only cost, so there are none for a
//! short batch or list, nor with few sessions, nor while only a few of many
//! have media ([`Mix`]). On x86-64 only: elsewhere `Session::prefetch_rx` and
//! the like do nothing, and this is compiled out.

use super::{Engine, SlotEntry};
use std::collections::VecDeque;
use wavey_rt_core::session::prefetch;
use wavey_rt_core::Session;

/// Sessions from which on a batch of datagrams gets hints. With 64 sessions
/// they gained nothing on Zen 5, with 128 up to a quarter.
const MANY: usize = 128;

/// A list of sessions gets hints if it is longer than this, one batch of
/// datagrams: the sessions that one batch has made due or given media are
/// still in the cache.
const LONG: usize = 64;

/// How far ahead of its turn the slot of a session is asked for. The session
/// follows one or two places later, and what it points to after that. Longer
/// distances were no better on Zen 5 and worse on Zen 3. A shorter batch gets
/// no hints.
pub(crate) const DISTANCE: usize = 4;

/// Batches that [`Mix`] looks at before it decides again.
const LOOKS: usize = 16;

/// Of [`LOOKS`] datagrams, one from each batch, this many must have been for
/// different sessions. With 8 of 1,024 sessions busy, hints cost 5 to 8% on
/// Zen 5; from 16 on they paid or made no difference, except where each
/// session has several datagrams in a row (up to 7% worse with 16).
const DIFFERENT: u32 = 9;

/// No session, or none worth another hint.
const NONE: usize = usize::MAX;

/// The slots of the next datagrams of a batch, the nearest last.
pub(crate) struct Ahead {
    slots: [usize; DISTANCE],
    /// The connection id in the farthest datagram.
    last: u32,
}

/// Whether the datagrams that arrive are for many different sessions. The
/// state of a few busy ones stays in the cache, however many more there are.
///
/// One datagram from each batch goes into a sample, which costs next to
/// nothing per datagram; every [`LOOKS`] batches the sample is counted.
#[derive(Default)]
pub(crate) struct Mix {
    /// A bit for each session in the sample. Two may share one, so that there
    /// are never more bits than sessions.
    seen: u64,
    /// Batches until the sample is complete.
    left: usize,
    /// Where in a batch to look: a linear congruential generator.
    place: u64,
    /// What the last complete one said.
    many: bool,
}

impl Mix {
    /// Before a batch of `n` datagrams.
    #[inline(always)]
    fn look(&mut self, n: usize, id: impl FnOnce(usize) -> Option<u32>) -> bool {
        if self.left == 0 {
            self.many = self.seen.count_ones() >= DIFFERENT;
            self.seen = 0;
            self.left = LOOKS;
        }
        self.left -= 1;
        // From no regular places: sessions that send in turn would fall into
        // step with them, and a hundred look like five.
        self.place = self
            .place
            .wrapping_mul(0x5851_F42D_4C95_7F2D)
            .wrapping_add(1);
        let at = ((self.place >> 32) * n as u64) >> 32;
        let id = id(at as usize).unwrap_or(0);
        self.seen |= 1 << (id.wrapping_mul(0x9E37_79B9) >> 26);
        self.many
    }
}

impl Engine {
    /// Whether there are so many sessions that they might not stay in the
    /// cache.
    #[inline(always)]
    pub(crate) fn crowded(&self) -> bool {
        cfg!(target_arch = "x86_64") && self.slots.len() - self.free.len() >= MANY
    }

    /// Whether a batch of `n` datagrams is worth hints: it is long enough,
    /// there are enough sessions, enough of them have media, and the batch is
    /// not for a single one. `id` is as in [`look_ahead`](Self::look_ahead).
    #[inline(always)]
    pub(crate) fn spread_out(
        &mut self,
        n: usize,
        mut id: impl FnMut(usize) -> Option<u32>,
    ) -> bool {
        n >= DISTANCE && self.crowded() && self.mix.look(n, &mut id) && id(0) != id(n - 1)
    }

    /// The first hints for a batch about to be handled. `id` is the
    /// connection id in datagram `k` of the batch (0: it has none), `None`
    /// behind the last.
    #[inline(always)]
    pub(crate) fn look_ahead(&self, mut id: impl FnMut(usize) -> Option<u32>) -> Ahead {
        let mut ahead = Ahead {
            slots: [NONE; DISTANCE],
            last: 0,
        };
        for k in 0..DISTANCE {
            self.hint(&mut ahead, id(k));
        }
        ahead
    }

    /// Before each datagram of the batch: `id` is that of the datagram
    /// [`DISTANCE`] behind it. One for the same session as the datagram before
    /// it gets no hints.
    #[inline(always)]
    pub(crate) fn hint(&self, ahead: &mut Ahead, id: Option<u32>) {
        let new = match id {
            Some(id) if id != ahead.last => {
                ahead.last = id;
                let (idx, _) = self.place_of(id);
                self.hint_slot(idx);
                idx
            }
            _ => NONE,
        };
        let [a, b, c, _] = ahead.slots;
        ahead.slots = [new, a, b, c];
        if let Some(s) = self.peek(a) {
            note(Step::Session, a);
            s.prefetch_rx();
        }
        if let Some(s) = self.peek(c) {
            note(Step::Buffers, c);
            s.prefetch_rx_buffers();
        }
    }

    /// Hints for the first turns of a pass, up to the last place that
    /// [`hint_next_turns`](Self::hint_next_turns) does not get to: when it is
    /// called, the list is one shorter. False: this pass needs none.
    #[inline(always)]
    pub(crate) fn hint_first_turns(&self) -> bool {
        let long = Self::is_long(&self.work);
        if long {
            (0..=DISTANCE).for_each(|far| self.hint_turns(far));
        }
        long
    }

    /// [`hint_first_turns`](Self::hint_first_turns) for a list that a portion
    /// ends (see `portion`): `more` sessions wait behind it, so it may need
    /// hints although it is short.
    #[inline(always)]
    pub(crate) fn hint_first_portion(&self, more: bool) -> bool {
        if more && cfg!(target_arch = "x86_64") && self.deadlines.len() > LONG {
            (0..=DISTANCE).for_each(|far| self.hint_turns(far));
            return true;
        }
        self.hint_first_turns()
    }

    /// Hints for the turns that come next, after one was taken off `work`.
    #[inline(always)]
    pub(crate) fn hint_next_turns(&self) {
        self.hint_turns(DISTANCE);
    }

    /// Hints for the first sessions of a `drain_ready`, up to the same place.
    /// False: it needs none.
    #[inline(always)]
    pub(crate) fn hint_first_ready(&self) -> bool {
        let long = Self::is_long(&self.ready);
        if long {
            (0..=DISTANCE).for_each(|far| self.hint_ready(far));
        }
        long
    }

    /// Hints for the sessions whose media is taken next, after one was taken
    /// off `ready`.
    #[inline(always)]
    pub(crate) fn hint_next_ready(&self) {
        self.hint_ready(DISTANCE);
    }

    #[inline(always)]
    fn is_long(list: &VecDeque<usize>) -> bool {
        cfg!(target_arch = "x86_64") && list.len() > LONG
    }

    /// Hints for `work`, `far` being the farthest place that is looked at.
    #[inline(never)]
    fn hint_turns(&self, far: usize) {
        let at = |step: Step, back: usize| {
            let idx = *self.work.get(far.checked_sub(back)?)?;
            let e = self.slots.get(idx)?;
            let s = e.session.as_deref()?;
            note(step, idx);
            Some((s, e.sends))
        };
        if let Some(&idx) = self.work.get(far) {
            self.hint_slot(idx);
        }
        if let Some((s, sends)) = at(Step::Session, 1) {
            s.prefetch_rx();
            if sends {
                s.prefetch_tx();
            }
        }
        if let Some((s, true)) = at(Step::Buffers, 3) {
            s.prefetch_tx_buffers();
        }
        if let Some((s, true)) = at(Step::Packet, 4) {
            s.prefetch_tx_packet();
        }
    }

    /// The same for `ready`.
    #[inline(never)]
    fn hint_ready(&self, far: usize) {
        let at = |step: Step, back: usize| {
            let idx = *self.ready.get(far.checked_sub(back)?)?;
            let s = self.peek(idx)?;
            note(step, idx);
            Some(s)
        };
        if let Some(&idx) = self.ready.get(far) {
            self.hint_slot(idx);
        }
        if let Some(s) = at(Step::Session, 2) {
            s.prefetch_rx();
        }
        if let Some(s) = at(Step::Packet, 4) {
            s.prefetch_delivery();
        }
    }

    /// `idx` may be any number.
    #[inline(always)]
    fn hint_slot(&self, idx: usize) {
        if let Some(e) = self.slots.get(idx) {
            note(Step::Slot, idx);
            let first = std::ptr::from_ref(e).cast::<[u8; 64]>();
            for line in 0..SlotEntry::HOT_LINES {
                prefetch(first.wrapping_add(line));
            }
        }
    }

    /// The session in slot `idx` now, if there is one. `idx` may be any
    /// number.
    #[inline(always)]
    fn peek(&self, idx: usize) -> Option<&Session> {
        self.slots.get(idx)?.session.as_deref()
    }
}

/// What a hint is for; the later ones read what the earlier ones asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Slot,
    Session,
    Buffers,
    Packet,
}

/// The tests keep a list of all hints.
#[cfg(test)]
use tests::note;
#[cfg(not(test))]
#[inline(always)]
fn note(_: Step, _: usize) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::net::SocketAddr;
    use wavey_rt_core::{Priority, SessionConfig, SessionCrypto};

    thread_local!(static HINTS: RefCell<Vec<(Step, usize)>> = const { RefCell::new(Vec::new()) });

    pub(super) fn note(step: Step, idx: usize) {
        HINTS.with_borrow_mut(|h| h.push((step, idx)));
    }

    /// The hints given since the last call.
    fn hints() -> Vec<(Step, usize)> {
        HINTS.take()
    }

    fn engine(n: usize) -> (crate::Poll, Engine, Vec<u32>) {
        let poll = crate::Poll::new().unwrap();
        let at = "127.0.0.1:0".parse().unwrap();
        let mut eng = Engine::bind(poll.registry(), crate::Token(0), at, false).unwrap();
        let ids = (0..n).map(|k| add(&mut eng, k, None)).collect();
        (poll, eng, ids)
    }

    /// Every other session is encrypted, every third has sent.
    fn add(eng: &mut Engine, k: usize, id: Option<u32>) -> u32 {
        let peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let mut cfg = SessionConfig {
            ring_slots: 64,
            ..SessionConfig::default()
        };
        let key = [k as u8; 32];
        cfg.crypto = (k % 2 == 0).then(|| SessionCrypto::from_keys(key, key));
        let id = eng.add_session(peer, cfg, id);
        if k % 3 == 0 {
            let now = std::time::Instant::now();
            assert!(eng
                .send_unit(now, id, 0, 0, 1, Priority::Ref, &[7; 100])
                .is_some());
        }
        id
    }

    /// How many of `batches` batches get hints; `id` is the connection id in
    /// datagram `k` of batch `b`.
    fn hinted(
        eng: &mut Engine,
        batches: usize,
        n: usize,
        id: impl Fn(usize, usize) -> u32,
    ) -> usize {
        (0..batches)
            .filter(|&b| eng.spread_out(n, |k| (k < n).then(|| id(b, k))))
            .count()
    }

    #[test]
    fn few_sessions_and_short_lists_get_no_hints() {
        let hints = cfg!(target_arch = "x86_64");
        let (_poll, mut eng, ids) = engine(MANY);
        let next = |b: usize, k: usize| ((b * 64 + k) % MANY) as u32 + 1;
        assert_eq!(hinted(&mut eng, LOOKS, 64, next), 0);
        assert_eq!(hinted(&mut eng, LOOKS, 64, next) == LOOKS, hints);
        assert_eq!(hinted(&mut eng, LOOKS, DISTANCE - 1, next), 0);
        // Slots that are free again do not count.
        assert!(eng.remove_session(ids[5]));
        assert_eq!(hinted(&mut eng, 2 * LOOKS, 64, next), 0);

        eng.work = (0..LONG).collect();
        eng.ready = eng.work.clone();
        assert!(!eng.hint_first_turns());
        assert!(!eng.hint_first_ready());
        eng.work.push_back(0);
        eng.ready.push_back(0);
        assert_eq!(eng.hint_first_turns(), hints);
        assert_eq!(eng.hint_first_ready(), hints);
    }

    /// With many sessions, it counts how many of them have media.
    #[test]
    fn a_few_busy_sessions_among_many_get_no_hints() {
        const N: usize = 1_000;
        const BATCHES: usize = 20 * LOOKS;
        let (_poll, mut eng, _) = engine(N);
        // The ids are only compared here. In a row, as an application may
        // choose them; all with one remainder, as in a shard; and scattered.
        let ids: [fn(usize) -> u32; 3] = [
            |i| 0x4000_0000 + i as u32,
            |i| 64 * i as u32 + 5,
            |i| (i as u32 + 1).wrapping_mul(0x2545_F491) >> 2,
        ];
        for id in ids {
            for (n, run) in [(4, 1), (8, 1), (64, 1), (64, 8), (61, 3)] {
                // The sessions in turn, `run` datagrams each.
                let mut count = |busy: usize| {
                    let turns = |b: usize, k: usize| id((b * n + k) / run % busy);
                    // The batches before these count for `LOOKS` more.
                    hinted(&mut eng, 2 * LOOKS, n, turns);
                    hinted(&mut eng, BATCHES, n, turns)
                };
                for busy in 1..=8 {
                    assert_eq!(count(busy), 0, "{busy} busy, {n} a batch, {run} in a row");
                }
                for busy in (64..=200).chain([256, 512, N]) {
                    let some = count(busy);
                    // (All but a few that the sample gets wrong, or that
                    // begin and end with the same session.)
                    assert!(
                        some >= BATCHES * 8 / 10 || cfg!(not(target_arch = "x86_64")),
                        "{some} hinted: {busy} busy, {n} a batch, {run} in a row"
                    );
                }
            }
            // Many are busy, but each batch is for one.
            assert_eq!(hinted(&mut eng, BATCHES, 64, |b, _| id(b % N)), 0);
        }
    }

    /// Each place of a list comes by every step before its turn.
    #[test]
    fn no_turn_goes_without_its_hints() {
        const N: usize = 100;
        let (_poll, mut eng, _ids) = engine(N);
        let sends: Vec<bool> = eng.slots.iter().map(|e| e.sends).collect();
        assert!(sends[0] && sends[3] && !sends[1]);
        // The steps that are for sending only are for sessions that do.
        let every = |what: &str, steps: &[Step], for_sending: &[Step]| {
            let given = hints();
            for step in steps.iter().chain(for_sending) {
                let missed: Vec<usize> = (0..N)
                    .filter(|&i| sends[i] || steps.contains(step))
                    .filter(|&i| !given.contains(&(*step, i)))
                    .collect();
                assert!(missed.is_empty(), "{what}: no {step:?} for {missed:?}");
            }
        };
        eng.work = (0..N).collect();
        eng.ready = eng.work.clone();
        hints();
        if !eng.hint_first_turns() {
            assert_ne!(std::env::consts::ARCH, "x86_64");
            return;
        }
        while eng.work.pop_front().is_some() {
            eng.hint_next_turns();
        }
        every(
            "turns",
            &[Step::Slot, Step::Session],
            &[Step::Buffers, Step::Packet],
        );
        assert!(eng.hint_first_ready());
        while eng.ready.pop_front().is_some() {
            eng.hint_next_ready();
        }
        every("ready", &[Step::Slot, Step::Session, Step::Packet], &[]);
        // The same for a batch of datagrams.
        let ids: Vec<u32> = eng.slots.iter().map(|e| e.local_id).collect();
        let mut ahead = eng.look_ahead(|k| ids.get(k).copied());
        for k in 0..N {
            eng.hint(&mut ahead, ids.get(k + DISTANCE).copied());
        }
        every("batch", &[Step::Slot, Step::Session, Step::Buffers], &[]);
    }

    /// Through a socket, on both I/O backends: an engine with many sessions
    /// gives hints when many of them receive, and none when it is one or a
    /// few.
    #[cfg(target_os = "linux")]
    #[test]
    fn hints_follow_the_traffic() {
        use crate::{EngineConfig, IoBackend};
        const N: usize = 300;
        let mut backends = vec![IoBackend::Epoll];
        match crate::uring::probe() {
            Ok(_) => backends.push(IoBackend::Uring),
            Err(e) => eprintln!("SKIP io_uring: {e}"),
        }
        let from = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        for io in backends {
            let cfg = EngineConfig {
                io,
                ..EngineConfig::default()
            };
            let mut eng = Engine::open("127.0.0.1:0".parse().unwrap(), &cfg).unwrap();
            assert_eq!(eng.io_backend(), io);
            let to = eng.local_addr();
            let peer = from.local_addr().unwrap();
            let ids: Vec<u32> = (0..N)
                .map(|_| eng.add_session(peer, SessionConfig::default(), None))
                .collect();
            // `batches` of 32 datagrams, for `busy` sessions in turn. Each is
            // read at once: 32 is less than what a backend reads at a time.
            let mut sent = 0;
            let mut feed = |busy: usize, batches: usize| {
                for _ in 0..batches {
                    for _ in 0..32 {
                        let mut d = [0u8; 40];
                        d[4..8].copy_from_slice(&ids[sent % busy].to_be_bytes());
                        assert_eq!(from.send_to(&d, to).unwrap(), 40);
                        sent += 1;
                    }
                    let t0 = std::time::Instant::now();
                    while eng.io_stats().recv_packets < sent as u64 {
                        assert!(t0.elapsed().as_secs() < 10, "{io:?}");
                        eng.service(std::time::Instant::now()).unwrap();
                    }
                }
                // Only a batch of datagrams asks for this step here.
                hints().iter().filter(|h| h.0 == Step::Buffers).count()
            };
            feed(N, 2 * LOOKS);
            let many = feed(N, 4 * LOOKS);
            assert_eq!(many != 0, cfg!(target_arch = "x86_64"), "{io:?}: {many}");
            for busy in [1, 2, 8] {
                feed(busy, 2 * LOOKS);
                assert_eq!(feed(busy, 4 * LOOKS), 0, "{io:?}, {busy} busy");
            }
        }
    }

    /// The session of a hint may be closed, replaced by another in the same
    /// slot, or have a new address by the next hint; and an id may be one the
    /// engine never gave out.
    #[test]
    fn hints_outlive_what_they_were_for() {
        let (_poll, mut eng, mut ids) = engine(200);
        let own = add(&mut eng, 200, Some(0x4000_0001));
        for round in 0..40 {
            let mut batch: Vec<Option<u32>> = ids.iter().step_by(3).copied().map(Some).collect();
            batch.extend([0, 1, u32::MAX, own, 0x3FFF_FFFF, ids[0], ids[0]].map(Some));
            batch.extend([None; DISTANCE]);
            let turned = round % (batch.len() - DISTANCE);
            batch.rotate_left(turned);
            let mut ahead = eng.look_ahead(|k| batch[k]);
            for k in 0..batch.len() {
                eng.hint(&mut ahead, batch.get(k + DISTANCE).copied().flatten());
                let i = (k * 7 + round) % ids.len();
                match k % 4 {
                    // Gone, for this round.
                    0 => _ = eng.remove_session(ids[i]),
                    1 if eng.slot_of(ids[i]).is_none() => ids[i] = add(&mut eng, i, None),
                    2 => {
                        if let Some(at) = eng.slot_of(ids[i]) {
                            eng.slots[at].peer = "127.0.0.1:10".parse().unwrap();
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// A list may hold slots whose session is gone, and is taken from while
    /// it is walked.
    #[test]
    fn lists_may_hold_empty_slots() {
        let (_poll, mut eng, ids) = engine(200);
        for id in ids.iter().step_by(5) {
            assert!(eng.remove_session(*id));
        }
        eng.work = (0..eng.slots.len()).rev().collect();
        eng.ready = eng.work.clone();
        let (turns, ready) = (eng.hint_first_turns(), eng.hint_first_ready());
        assert_eq!((turns, ready), (cfg!(target_arch = "x86_64"), turns));
        while eng.work.pop_front().is_some() {
            eng.ready.pop_front();
            eng.hint_next_turns();
            eng.hint_next_ready();
        }
    }
}
