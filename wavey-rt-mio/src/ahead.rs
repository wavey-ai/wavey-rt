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
//! short batch or list, nor with few sessions. On x86-64 only: elsewhere
//! `Session::prefetch_rx` and the like do nothing, and this is compiled out.

use super::{Engine, SlotEntry};
use std::collections::VecDeque;
use wavey_rt_core::session::prefetch;
use wavey_rt_core::Session;

/// Sessions from which on a batch of datagrams gets hints. With 64 sessions
/// they gained nothing on Zen 5, with 128 up to a tenth.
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

/// No session, or none worth another hint.
const NONE: usize = usize::MAX;

/// The slots of the next datagrams of a batch, the nearest last.
pub(crate) struct Ahead {
    slots: [usize; DISTANCE],
    /// The connection id in the farthest datagram.
    last: u32,
}

impl Engine {
    /// Whether a batch of datagrams is worth hints: enough sessions that they
    /// do not stay in the cache.
    #[inline(always)]
    pub(crate) fn spread_out(&self) -> bool {
        cfg!(target_arch = "x86_64") && self.slots.len() - self.free.len() >= MANY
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
            s.prefetch_rx();
        }
        if let Some(s) = self.peek(c) {
            s.prefetch_rx_buffers();
        }
    }

    /// Hints for the first turns of a pass. False: this pass needs none.
    #[inline(always)]
    pub(crate) fn hint_first_turns(&self) -> bool {
        let long = Self::is_long(&self.work);
        if long {
            (0..DISTANCE).for_each(|far| self.hint_turns(far));
        }
        long
    }

    /// Hints for the turns that come next, after one was taken off `work`.
    #[inline(always)]
    pub(crate) fn hint_next_turns(&self) {
        self.hint_turns(DISTANCE);
    }

    /// Hints for the first sessions of a `drain_ready`. False: it needs none.
    #[inline(always)]
    pub(crate) fn hint_first_ready(&self) -> bool {
        let long = Self::is_long(&self.ready);
        if long {
            (0..DISTANCE).for_each(|far| self.hint_ready(far));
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
        let at = |back: usize| {
            let e = self.slots.get(*self.work.get(far.checked_sub(back)?)?)?;
            Some((e.session.as_deref()?, e.sends))
        };
        if let Some(&idx) = self.work.get(far) {
            self.hint_slot(idx);
        }
        if let Some((s, sends)) = at(1) {
            s.prefetch_rx();
            if sends {
                s.prefetch_tx();
            }
        }
        if let Some((s, true)) = at(3) {
            s.prefetch_tx_buffers();
        }
        if let Some((s, true)) = at(4) {
            s.prefetch_tx_packet();
        }
    }

    /// The same for `ready`.
    #[inline(never)]
    fn hint_ready(&self, far: usize) {
        let at = |back: usize| self.peek(*self.ready.get(far.checked_sub(back)?)?);
        if let Some(&idx) = self.ready.get(far) {
            self.hint_slot(idx);
        }
        if let Some(s) = at(2) {
            s.prefetch_rx();
        }
        if let Some(s) = at(4) {
            s.prefetch_delivery();
        }
    }

    /// `idx` may be any number.
    #[inline(always)]
    fn hint_slot(&self, idx: usize) {
        if let Some(e) = self.slots.get(idx) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use wavey_rt_core::{Priority, SessionConfig, SessionCrypto};

    fn engine(n: usize) -> (mio::Poll, Engine, Vec<u32>) {
        let poll = mio::Poll::new().unwrap();
        let at = "127.0.0.1:0".parse().unwrap();
        let mut eng = Engine::bind(poll.registry(), mio::Token(0), at, false).unwrap();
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

    #[test]
    fn few_sessions_and_short_lists_get_no_hints() {
        let hints = cfg!(target_arch = "x86_64");
        let (_poll, mut eng, ids) = engine(MANY);
        assert_eq!(eng.spread_out(), hints);
        // Slots that are free again do not count.
        assert!(eng.remove_session(ids[5]));
        assert!(!eng.spread_out());

        eng.work = (0..LONG).collect();
        eng.ready = eng.work.clone();
        assert!(!eng.hint_first_turns());
        assert!(!eng.hint_first_ready());
        eng.work.push_back(0);
        eng.ready.push_back(0);
        assert_eq!(eng.hint_first_turns(), hints);
        assert_eq!(eng.hint_first_ready(), hints);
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
