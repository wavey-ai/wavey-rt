//! The engine against itself with `Held::visit_all`, which queues every
//! session that has media and so visits it on every call: both get the same
//! datagrams at the same times of a clock of the test's own, and have to
//! deliver, answer and wait alike. And the engine alone, where whoever is not
//! in line for a visit is asked directly whether it had something.

use super::*;
use crate::admission::Standing;
use crate::{EngineConfig, IoBackend};
use std::collections::BTreeMap;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{DeliveredPacket, DeliveryMode, FecMode, Priority, Session, SessionConfig};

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
    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
}

/// An engine on the test's clock.
struct Side {
    eng: Engine,
    /// In the place of its peers. (One could not hold what 150 sessions send
    /// in a pass.)
    wires: Vec<(UdpSocket, SocketAddr)>,
    /// Datagrams taken from them.
    taken: u64,
}

type Got = Vec<(u32, DeliveredPacket, u8)>;

impl Side {
    fn new(epoch: Instant, visit_all: bool) -> Self {
        let wire = || {
            let wire = UdpSocket::bind("127.0.0.1:0").unwrap();
            wire.set_nonblocking(true).unwrap();
            let addr = wire.local_addr().unwrap();
            (wire, addr)
        };
        let cfg = EngineConfig {
            io: IoBackend::Epoll,
            gso: false,
            ..EngineConfig::default()
        };
        let at = "127.0.0.1:0".parse().unwrap();
        let mut eng = Engine::open(at, &cfg).unwrap();
        eng.epoch = epoch;
        eng.held.visit_all = visit_all;
        Self {
            wires: (0..16).map(|_| wire()).collect(),
            eng,
            taken: 0,
        }
    }

    fn at(&self, us: u64) -> Instant {
        self.eng.epoch + Duration::from_micros(us)
    }

    fn peer(&self, id: u32) -> SocketAddr {
        self.wires[id as usize % self.wires.len()].1
    }

    fn add(&mut self, id: u32, cfg: &SessionConfig) {
        let peer = self.peer(id);
        assert_eq!(self.eng.add_session(peer, cfg.clone(), Some(id)), id);
    }

    /// A datagram arrives at `us`: before a pass, or after the last one, as
    /// those do that a ring brings with the pass's sends.
    fn arrive(&mut self, us: u64, dgram: &[u8]) {
        let mut dgram = dgram.to_vec();
        let from = self.peer(u32::from_be_bytes(dgram[4..8].try_into().unwrap()));
        self.eng.handle_incoming_dgram(us, from, &mut dgram);
    }

    fn pass(&mut self, us: u64) {
        self.eng.service(self.at(us)).unwrap();
    }

    /// One call of `drain_ready`.
    fn drain(&mut self, us: u64, per: usize, most: usize) -> Got {
        let mut got = Got::new();
        let now = self.at(us);
        let n = self
            .eng
            .drain_ready(now, per, most, |id, m, d| got.push((id, m, d[0])));
        assert_eq!(n, got.len());
        got
    }

    /// Everything that is due, in runs of `per` or (0) one by one.
    fn take(&mut self, us: u64, per: usize) -> Got {
        let mut got = Got::new();
        let now = self.at(us);
        if per == 0 {
            while let Some(one) = self.eng.recv_any_with(now, |id, m, d| (id, m, d[0])) {
                got.push(one);
            }
            return got;
        }
        loop {
            let more = self.drain(us, per, usize::MAX);
            if more.is_empty() {
                return got;
            }
            got.extend(more);
        }
    }

    /// The sessions that the next call at `us` visits.
    fn visits(&mut self, us: u64) -> usize {
        self.eng.queue_due_media(us);
        self.eng.ready.len()
    }

    /// The datagrams the engine has sent since the last call, sorted.
    fn sent(&mut self) -> Vec<Vec<u8>> {
        let mut all = Vec::new();
        let mut buf = [0u8; 2048];
        let end = Instant::now() + Duration::from_secs(20);
        while self.taken < self.eng.io_stats().send_packets {
            assert!(Instant::now() < end, "the engine has sent it");
            for (wire, _) in &self.wires {
                while let Ok(n) = wire.recv(&mut buf) {
                    all.push(buf[..n].to_vec());
                    self.taken += 1;
                }
            }
        }
        all.sort_unstable();
        all
    }

    /// Session `id` has media, none is due at `us`, and it is not visited.
    fn check_waits(&mut self, us: u64, id: u32) {
        assert!(self.take(us, 64).is_empty());
        assert_eq!((self.visits(us), self.media(id)), (0, Media::Waits));
        self.check();
    }

    fn slot(&mut self, id: u32) -> &mut SlotEntry {
        let idx = self.eng.slot_of(id).unwrap();
        &mut self.eng.slots[idx]
    }

    fn has_media(&self) -> bool {
        let has = |e: &SlotEntry| e.session.as_ref().is_some_and(|s| s.has_buffered_media());
        self.eng.slots.iter().any(has)
    }

    fn media(&mut self, id: u32) -> Media {
        self.slot(id).media
    }

    /// As when the caller's handshake settles on another answer.
    fn set_latency(&mut self, id: u32, us: u64) {
        let idx = self.eng.slot_of(id).unwrap();
        let s = self.eng.slots[idx].session.as_mut().unwrap();
        s.set_latency_us(us);
        self.eng.schedule(idx, Some(0));
    }

    /// Nobody has anything due at `us` but those in line for a visit.
    fn check_nothing_is_left(&mut self, us: u64) {
        for e in self
            .eng
            .slots
            .iter_mut()
            .filter(|e| e.media != Media::Queued)
        {
            let (id, media, due) = (e.local_id, e.media, e.due);
            if media == Media::None && due == Some(0) {
                // Its first media came after the last pass: the next one
                // lists it.
                continue;
            }
            let Some(s) = e.session.as_mut() else {
                continue;
            };
            let left = s.recv_packet_with(us, |m, _| m);
            assert!(left.is_none(), "{id:x} {media:?} {due:?} at {us}: {left:?}");
        }
    }

    /// Whatever has media is listed where it says, once.
    fn check(&self) {
        let eng = &self.eng;
        let mut held = 0;
        let mut stirred = 0;
        let mut queued = 0;
        for (idx, e) in eng.slots.iter().enumerate() {
            held += usize::from(e.media.is_held());
            let has = e.session.as_ref().is_some_and(|s| s.has_buffered_media());
            match e.media {
                // (Its first media came after the last pass.)
                Media::None => assert!(!has || e.due == Some(0), "slot {idx} is forgotten"),
                Media::Queued => {
                    queued += 1;
                    assert!(eng.ready.contains(&idx));
                }
                Media::Waits => {
                    assert!(has);
                    let due = e.in_tree.unwrap();
                    assert!(due != 0 && due >= eng.held.from, "{due} {}", eng.held.from);
                    // (Zero: the application has sent on it.)
                    assert!(e.due == Some(due) || e.due == Some(0));
                    assert!(eng.deadlines.contains(&(due, idx)));
                }
                Media::Stirred => {
                    assert!(has && e.due == Some(0) && e.in_now);
                    assert!(eng.due_now.contains(&idx) && eng.held.stirred.contains(&idx));
                    stirred += 1;
                }
            }
        }
        assert_eq!(eng.held.count, held);
        assert_eq!(eng.ready.len(), queued);
        let mut list = eng.held.stirred.clone();
        list.sort_unstable();
        assert!(list.is_sorted_by(|a, b| a < b), "listed twice: {list:?}");
        assert!(list.len() >= stirred);
        assert!(list.iter().all(|&i| eng.slots[i].session.is_some()), "gone");
        assert!(!eng.held.visit_all || held == 0);
    }
}

fn config(mode: DeliveryMode, latency_us: u64) -> SessionConfig {
    SessionConfig {
        latency_us,
        delivery_mode: mode,
        ring_slots: 256,
        ..SessionConfig::default()
    }
}

/// The other end of one session.
struct Peer {
    s: Session,
    id: u32,
    frames: u32,
}

impl Peer {
    /// Of session `id`; its own is `own`.
    fn new(own: u32, id: u32, cfg: &SessionConfig) -> Self {
        let mut s = Session::new(SessionConfig {
            local_conn_id: own,
            peer_conn_id: id,
            ..cfg.clone()
        });
        s.paths_mut()
            .add_or_update(0, "127.0.0.1:9".parse().unwrap(), 0);
        Self { s, id, frames: 0 }
    }

    fn send(&mut self, us: u64, fragments: u16) {
        for f in 0..fragments {
            let body = [self.frames as u8; 60];
            // (Refused when too much is on its way.)
            let _ = self
                .s
                .send_unit(us, self.frames, f, fragments, Priority::Ref, &body);
        }
        self.frames += 1;
    }

    /// What leaves by `us`.
    fn wire(&mut self, us: u64) -> Vec<Vec<u8>> {
        self.s.on_timer(us);
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        std::iter::from_fn(|| {
            let (_, n) = self.s.poll_transmit(us, &mut buf)?;
            Some(buf[..n].to_vec())
        })
        .collect()
    }

    /// One frame of one packet, sent at `us`.
    fn packet(&mut self, us: u64) -> Vec<u8> {
        self.send(us, 1);
        let mut all = self.wire(us);
        assert_eq!(all.len(), 1);
        all.remove(0)
    }
}

/// How often each thing happened in the runs of a test.
#[derive(Debug, Default)]
struct Seen {
    delivered: usize,
    recovered: usize,
    resent: usize,
    dropped: u64,
    /// Sessions visited, by the engine and by the one that visits all.
    visits: [usize; 2],
    /// Sessions a call found stirred, and waiting with their deadline over.
    stirred: usize,
    overdue: usize,
    /// Calls at an earlier time than one before.
    back: usize,
    removed: usize,
    latencies: usize,
    unserved: usize,
}

/// Random traffic for `n` sessions over a bad network, random passes and
/// random calls for media: on two engines, or (`N` is 1) on one with calls
/// whose budget ends anywhere. (Which sessions such a budget is spent on is
/// not promised, and the engines need not agree.)
///
/// `ahead`: the application also asks for a time that the passes and the
/// datagrams have yet to reach. A visit then takes FEC losses for confirmed
/// that are not yet, so two engines are compared without FEC. (Rarely the
/// visits make a difference to the engine's reports without that, too: see
/// `held`. With one run in some 200 of another seed they differ in the loss
/// they name, and in nothing else.)
///
/// `pace`: latencies and the time between steps are this many times longer.
/// From 50 on, playout times are far enough away for a session's memory to be
/// what it needs its next turn for.
fn run<const N: usize>(
    (seed, n, steps): (u64, usize, usize),
    mode: DeliveryMode,
    (ahead, pace): (bool, u64),
    seen: &mut Seen,
) {
    const ID: u32 = 0x4000_0000;
    const OWN: u32 = 0x0100_0000;
    let mut rng = Rng(seed);
    let epoch = Instant::now();
    let mut sides: [Side; N] = std::array::from_fn(|k| Side::new(epoch, k == 1));
    let mut gen = 0u32;
    let mut born = |rng: &mut Rng, sides: &mut [Side; N]| {
        let mut cfg = SessionConfig {
            fec_mode: if rng.one_in(2) && !(ahead && N == 2) {
                FecMode::Adaptive
            } else {
                FecMode::Off
            },
            ..config(mode, pace * (3_000 + rng.below(40_000)))
        };
        if pace != 1 {
            cfg.limits.memory_hold_us = 200_000 + rng.below(5_000_000);
        }
        let (own, id) = (OWN + gen, ID + gen);
        gen += 1;
        for side in sides {
            let cfg = SessionConfig {
                peer_conn_id: own,
                ..cfg.clone()
            };
            side.add(id, &cfg);
        }
        Peer::new(own, id, &cfg)
    };
    let mut peers: Vec<Peer> = (0..n).map(|_| born(&mut rng, &mut sides)).collect();
    // Datagrams on their way to the engines, by time of arrival.
    let mut net: BTreeMap<(u64, u64), Vec<u8>> = BTreeMap::new();
    let mut serial = 0u64;
    let mut now = 10_000u64;
    let mut asked = 0u64;
    let mut order: BTreeMap<u32, u32> = BTreeMap::new();
    // Whether the engines have to agree on the time to wait.
    let mut exact = true;
    // Something was sent since the last pass.
    let mut unsent = false;
    // Steps for which the application makes no pass at all.
    let mut idle = 0usize;
    // Loss and delay come and go, so that a stream is also at rest.
    let mut loss = 0;
    for step in 0..steps {
        now += rng.below(1_500 * pace);
        if !ahead {
            now = now.max(asked);
        }
        if rng.one_in(60) {
            loss = [0, 0, 3, 10, 30][rng.below(5) as usize];
        }
        for p in &mut peers {
            if rng.one_in(6) {
                p.send(now, [1, 1, 1, 3, 8][rng.below(5) as usize]);
            }
            for d in p.wire(now) {
                if rng.below(100) < loss {
                    continue;
                }
                let late = match rng.below(20) {
                    0 => rng.below(12_000),
                    1..=4 => rng.below(2_500),
                    _ => 0,
                };
                serial += 1;
                if rng.one_in(50) {
                    net.insert((now + 1_000 + late + rng.below(9_000), serial), d.clone());
                    serial += 1;
                }
                net.insert((now + 1_000 + late, serial), d);
            }
        }
        let on_way = net.split_off(&(now, 0));
        let arrived = std::mem::replace(&mut net, on_way);
        let arrive = |sides: &mut [Side; N], some: &[Vec<u8>]| {
            for side in sides {
                some.iter().for_each(|d| side.arrive(now, d));
            }
        };
        let arrived: Vec<Vec<u8>> = arrived.into_values().collect();
        // Some only after the pass.
        let before = if rng.one_in(4) {
            rng.below(arrived.len() as u64 + 1) as usize
        } else {
            arrived.len()
        };
        arrive(&mut sides, &arrived[..before]);
        if idle == 0 && rng.one_in(150) {
            idle = 40;
        }
        let served = idle == 0 && !rng.one_in(5);
        idle = idle.saturating_sub(1);
        if served {
            sides.iter_mut().for_each(|s| s.pass(now));
            unsent = false;
        } else {
            seen.unserved += 1;
        }
        arrive(&mut sides, &arrived[before..]);
        if rng.one_in(8) {
            // The application sends, too.
            let id = peers[rng.below(n as u64) as usize].id;
            let sent = sides.each_mut().map(|s| {
                let at = s.at(now);
                s.eng
                    .send_unit(at, id, step as u32, 0, 1, Priority::Ref, &[9; 50])
            });
            assert_eq!(sent[0], sent[N - 1]);
            unsent |= sent[0].is_some();
        }
        if rng.one_in(30) {
            let id = peers[rng.below(n as u64) as usize].id;
            let us = rng.below(50_000 * pace);
            sides.iter_mut().for_each(|s| s.set_latency(id, us));
            seen.latencies += 1;
        }
        if rng.one_in(40) {
            let k = rng.below(n as u64) as usize;
            for s in &mut sides {
                assert!(s.eng.remove_session(peers[k].id));
                s.check();
            }
            peers[k] = born(&mut rng, &mut sides);
            seen.removed += 1;
        }
        sides.iter().for_each(Side::check);

        // The application asks for media: now, later than the last pass, or
        // at an earlier time than before.
        let us = match rng.below(8) {
            0 => now + rng.below(6_000),
            1 => now.saturating_sub(rng.below(6_000)),
            _ => now,
        };
        // A visit for a time before the last pass (and not before the last
        // call) can bring a timer back that was over by then. The next pass
        // finds nothing to do for it.
        exact = us >= now || us < asked || (exact && !served);
        seen.back += usize::from(us < asked);
        asked = us;
        let a = &sides[0];
        seen.stirred += a
            .eng
            .slots
            .iter()
            .filter(|e| e.media == Media::Stirred)
            .count();
        let over = |e: &&SlotEntry| e.media == Media::Waits && e.due.is_some_and(|d| d <= us);
        seen.overdue += a.eng.slots.iter().filter(over).count();
        let mut got = [const { Got::new() }; N];
        let one = rng
            .one_in(6)
            .then(|| peers[rng.below(n as u64) as usize].id);
        let per = 1 + rng.below(4) as usize;
        let some = rng.one_in(3);
        let most = if N == 1 {
            rng.below(12) as usize
        } else {
            usize::MAX
        };
        // Not everything is taken every time.
        let all = N == 2 || !some || rng.one_in(3);
        // (To count them puts them in line, too.)
        let count = rng.one_in(2);
        let how = [0, 1, 3, 64, 64][rng.below(5) as usize];
        for (k, side) in sides.iter_mut().enumerate() {
            if let Some(id) = one {
                // Out of turn.
                let at = side.at(us);
                let packet = side.eng.recv_packet_with(at, id, |m, d| (id, m, d[0]));
                got[k].extend(packet);
                side.check();
            }
            if count {
                seen.visits[k] += side.visits(us);
            }
            if some {
                let part = side.drain(us, per, most);
                side.check();
                if N == 1 {
                    side.check_nothing_is_left(us);
                }
                got[k].extend(part);
            }
            if all {
                got[k].extend(side.take(us, how));
            }
            // (Each session's packets in the order they came.)
            got[k].sort_by_key(|g| g.0);
        }
        assert_eq!(
            got[0],
            got[N - 1],
            "seed {seed}, step {step}: delivered at {us}"
        );
        for (id, m, _) in &got[0] {
            let next = order.entry(*id).or_insert(0);
            assert!(
                m.seq >= *next,
                "seed {seed}, step {step}: {id:x} out of order"
            );
            *next = m.seq + 1;
            seen.delivered += 1;
            seen.recovered += usize::from(m.recovered_by_fec);
            seen.resent += usize::from(m.retransmitted);
        }

        // And they wait and answer alike.
        let mut sent = Vec::new();
        for (k, side) in sides.iter_mut().enumerate() {
            side.check();
            if k == 0 && N == 1 {
                side.check_nothing_is_left(us);
            }
            let to_peers = side.sent();
            assert!(k == 0 || to_peers == sent, "seed {seed}, step {step}: sent");
            sent = to_peers;
        }
        let (a, b) = (&sides[0], &sides[N - 1]);
        if exact {
            let later = a.at(now);
            if pace == 1 {
                let wait = |s: &Side| s.eng.next_timeout(later).unwrap_or(Duration::MAX);
                let (a, b) = (wait(a), wait(b));
                // (What was sent wants a pass. A visit may find that it is too
                // early for that, and otherwise the pass does.)
                let alike = a == b || (unsent && a == Duration::ZERO);
                assert!(alike, "seed {seed}, step {step}: next timeout {a:?} {b:?}");
            }
            // When a session's memory is freed, which is what the engines wait
            // for if nothing else is near, depends on the visits. They wait
            // for that or less.
            let slots = a.eng.slots.iter().zip(&b.eng.slots);
            for (x, y) in slots.filter(|_| pace != 1) {
                let own = |e: &SlotEntry| e.session.as_ref()?.next_timeout_us(now);
                assert_eq!(own(x), own(y), "seed {seed}, step {step}");
                let in_time = own(x).is_none_or(|t| x.due.is_some_and(|d| d <= t.max(now)));
                assert!(
                    in_time,
                    "seed {seed}, step {step}: {:?} {:?}",
                    own(x),
                    x.due
                );
            }
        }
        assert_eq!(a.eng.holds_media(), b.eng.holds_media());
        if served && before == arrived.len() {
            // (Media that came after the pass is not listed until the next. A
            // session in line whose media is taken out of turn stays there.)
            assert!(a.eng.holds_media() || !a.has_media());
            assert!(!all || a.eng.holds_media() == a.has_media());
        }
        for d in sent {
            let own = u32::from_be_bytes(d[4..8].try_into().unwrap());
            // (Not to a peer that is gone.)
            if let Some(p) = peers.iter_mut().find(|p| p.s.config().local_conn_id == own) {
                p.s.on_datagram(now + 1_000, &mut d.clone());
            }
        }
        for p in &peers {
            let stats = |s: &Side| format!("{:?}", s.eng.stats(p.id).unwrap());
            assert_eq!(stats(a), stats(b), "seed {seed}, step {step}");
        }
    }
    for p in &peers {
        seen.dropped += sides[0].eng.stats(p.id).unwrap().pkts_dropped;
    }
}

/// [`run`] with few and many sessions, and a look at what it covered.
fn runs<const N: usize>(mode: DeliveryMode) -> Seen {
    let mut seen = Seen::default();
    for (seed, n) in [(1, 1), (2, 2), (3, 7), (4, 40), (5, 150)] {
        let steps = if n < 100 { 3_000 } else { 800 };
        run::<N>((seed, n, steps), mode, (false, 1), &mut seen);
        run::<N>((seed + 5, n, steps), mode, (true, 1), &mut seen);
    }
    println!("{mode:?}, {N}: {seen:?}");
    let all = [
        seen.delivered / 10_000,
        seen.recovered,
        seen.resent,
        seen.dropped as usize,
        seen.stirred,
        seen.overdue,
        seen.back,
        seen.removed,
        seen.latencies,
        seen.unserved,
    ];
    assert!(all.iter().all(|&n| n != 0), "{seen:?}");
    seen
}

#[test]
fn delivers_what_one_that_visits_all_delivers_at_a_playout_time() {
    let seen = runs::<2>(DeliveryMode::Tsbpd);
    assert!(seen.visits[0] * 3 < seen.visits[1] * 2, "{seen:?}");
}

#[test]
fn delivers_what_one_that_visits_all_delivers_at_once() {
    let seen = runs::<2>(DeliveryMode::Immediate);
    assert!(seen.visits[0] < seen.visits[1], "{seen:?}");
}

#[test]
fn delivers_what_one_that_visits_all_delivers_when_sessions_decide() {
    let seen = runs::<2>(DeliveryMode::Auto);
    assert!(seen.visits[0] < seen.visits[1], "{seen:?}");
}

#[test]
fn nothing_that_is_due_is_left_behind() {
    for mode in [
        DeliveryMode::Tsbpd,
        DeliveryMode::Immediate,
        DeliveryMode::Auto,
    ] {
        runs::<1>(mode);
    }
}

/// Playout times seconds away: a session whose next timer is that far off also
/// has a time to free its memory by, before or after.
#[test]
fn nothing_is_late_when_it_waits_for_seconds() {
    let mut seen = Seen::default();
    for seed in 0..12 {
        let n = [1, 2, 7, 30][seed as usize % 4];
        run::<2>(
            (seed + 100, n, 1_200),
            DeliveryMode::Tsbpd,
            (false, 150),
            &mut seen,
        );
        run::<1>(
            (seed + 200, n, 1_200),
            DeliveryMode::Tsbpd,
            (false, 150),
            &mut seen,
        );
    }
    println!("{seen:?}");
    assert!(seen.delivered > 10_000 && seen.overdue != 0 && seen.stirred != 0);
}

const ID: u32 = 0x4000_0000;
const OWN: u32 = 0x0100_0000;

/// An engine with `n` sessions that deliver `latency_us` after a datagram of
/// theirs that took as long as the first, and their peers.
fn rig(n: u32, latency_us: u64) -> (Side, Vec<Peer>) {
    let mut side = Side::new(Instant::now(), false);
    let peers = (0..n)
        .map(|k| {
            let cfg = SessionConfig {
                fec_mode: FecMode::Off,
                peer_conn_id: OWN + k,
                ..config(DeliveryMode::Tsbpd, latency_us)
            };
            side.add(ID + k, &cfg);
            Peer::new(OWN + k, ID + k, &cfg)
        })
        .collect();
    (side, peers)
}

fn seqs(got: &Got) -> Vec<u32> {
    got.iter().map(|g| g.1.seq).collect()
}

/// It comes after the last pass, and is due before the one that was next.
#[test]
fn a_packet_that_was_overtaken_is_delivered_without_a_pass() {
    let (mut side, mut peers) = rig(1, 20_000);
    let sent = [10_000, 15_000, 20_000].map(|us| peers[0].packet(us));
    side.arrive(11_000, &sent[0]);
    side.pass(11_000);
    side.arrive(21_000, &sent[2]);
    side.pass(21_000);
    side.check_waits(21_000, ID);
    assert_eq!(seqs(&side.take(30_999, 64)), []);
    assert_eq!(seqs(&side.take(31_000, 64)), [0]);
    side.pass(36_400);
    side.check_waits(36_400, ID);
    side.arrive(36_500, &sent[1]);
    assert_eq!(side.media(ID), Media::Stirred);
    side.check();
    assert_eq!(seqs(&side.take(36_500, 64)), [1]);
    assert_eq!(seqs(&side.take(40_999, 64)), []);
    assert_eq!(seqs(&side.take(41_000, 64)), [2]);
    assert!(!side.eng.holds_media());
    side.check();
}

/// The wait for a packet that is lost ends without a pass, too.
#[test]
fn a_gap_that_nothing_fills_ends_in_time() {
    let (mut side, mut peers) = rig(1, 20_000);
    let sent = [10_000, 15_000, 20_000].map(|us| peers[0].packet(us));
    side.arrive(11_000, &sent[0]);
    side.arrive(21_000, &sent[2]);
    side.pass(21_000);
    assert_eq!(seqs(&side.take(31_000, 64)), [0]);
    side.pass(40_900);
    assert_eq!(seqs(&side.take(40_999, 64)), []);
    assert_eq!(seqs(&side.take(41_000, 64)), [2]);
    assert_eq!(side.eng.stats(ID).unwrap().pkts_dropped, 1);
    side.check();
}

#[test]
fn a_new_latency_counts_at_once() {
    let (mut side, mut peers) = rig(1, 20_000);
    side.arrive(11_000, &peers[0].packet(10_000));
    side.pass(11_000);
    side.check_waits(11_100, ID);
    // Later, then sooner; no pass after either.
    side.set_latency(ID, 40_000);
    assert_eq!(seqs(&side.take(31_000, 64)), []);
    side.pass(31_100);
    side.check_waits(31_200, ID);
    side.set_latency(ID, 20_100);
    assert_eq!(seqs(&side.take(31_200, 64)), [0]);
    side.check();
}

/// The first datagrams were held up on the way. When the clock has seen
/// enough of them it moves back, and what is in the session is due earlier.
#[test]
fn a_clock_that_moves_takes_the_playout_times_along() {
    let (mut side, mut peers) = rig(1, 60_000);
    let sent: Vec<Vec<u8>> = (0..17)
        .map(|k| peers[0].packet(10_000 + 2_000 * k))
        .collect();
    for (k, d) in sent.iter().enumerate().take(15) {
        let us = 41_000 + 100 * k as u64;
        side.arrive(us, d);
        side.pass(us);
    }
    // 31 ms on the way and 60 ms here.
    let at_first = 101_000;
    side.pass(42_900);
    side.check_waits(42_900, ID);
    side.arrive(42_950, &sent[15]);
    side.arrive(42_950, &sent[16]);
    let mut us = 42_950;
    let first = loop {
        let got = side.take(us, 64);
        if let Some((_, m, _)) = got.first() {
            assert_eq!(us as i64, m.delivery_us, "to the microsecond");
            break us;
        }
        us += 1;
    };
    assert!(first < at_first - 10_000, "{first}");
    side.check();
}

/// Nobody has to make a pass: what is due is there when it is due.
#[test]
fn an_application_that_only_asks_gets_everything_in_time() {
    let (mut side, mut peers) = rig(200, 20_000);
    let mut left = 0;
    for (k, p) in peers.iter_mut().enumerate() {
        for f in 0..3 {
            let d = p.packet(10_000 + 5_000 * f + 7 * k as u64);
            side.arrive(26_000, &d);
            left += 1;
        }
    }
    side.pass(26_000);
    side.check();
    assert_eq!(side.visits(26_000), 0);
    let mut us = 26_000;
    while left != 0 {
        us += 50;
        let one_by_one = us % 100 == 0;
        for (_, m, _) in side.take(us, if one_by_one { 0 } else { 64 }) {
            let late = us as i64 - m.delivery_us;
            assert!((0..50).contains(&late), "{late}");
            left -= 1;
        }
        side.check();
        assert!(us < 100_000, "{left} left");
    }
}

/// A call for a later time does not make an earlier one miss anything.
#[test]
fn time_may_go_back() {
    let (mut side, mut peers) = rig(2, 3_000);
    side.arrive(11_000, &peers[0].packet(10_000));
    side.pass(11_000);
    // The next pass is behind this call.
    assert_eq!(side.take(500_000, 64).len(), 1);
    side.arrive(12_000, &peers[1].packet(11_000));
    side.pass(12_000);
    side.check_waits(12_100, ID + 1);
    side.check();
    assert_eq!(side.take(14_999, 64).len(), 0);
    assert_eq!(side.take(15_000, 64).len(), 1);
    side.check();
}

/// A budget that ends in the middle leaves whoever still has something in
/// line, and nobody gets two runs in one call.
#[test]
fn a_budget_may_end_anywhere() {
    for (per, most) in [(1, 1), (1, 2), (2, 3), (2, 100), (64, 7), (3, 5)] {
        let (mut side, mut peers) = rig(4, 20_000);
        for p in &mut peers {
            for f in 0..5 {
                side.arrive(20_000, &p.packet(10_000 + 200 * f));
            }
        }
        side.pass(20_000);
        assert!(side.drain(20_100, per, most).is_empty());
        let us = 60_000;
        let mut all = Got::new();
        loop {
            let got = side.drain(us, per, most);
            side.check();
            assert!(got.len() <= most);
            let mut runs: Vec<u32> = got.iter().map(|g| g.0).collect();
            for id in ID..ID + 4 {
                assert!(runs.iter().filter(|&&r| r == id).count() <= per);
            }
            runs.dedup();
            let turns = runs.len();
            runs.sort_unstable();
            runs.dedup();
            assert_eq!(turns, runs.len(), "one run each");
            if got.is_empty() {
                break;
            }
            all.extend(got);
            for k in 0..4 {
                let had = all.iter().filter(|g| g.0 == ID + k).count();
                let media = side.media(ID + k);
                assert_eq!(media, if had == 5 { Media::None } else { Media::Queued });
            }
        }
        for id in ID..ID + 4 {
            let own: Vec<u32> = all.iter().filter(|g| g.0 == id).map(|g| g.1.seq).collect();
            assert_eq!(own, [0, 1, 2, 3, 4], "{per} {most}");
        }
        assert!(!side.eng.holds_media());
    }
}

/// Whatever is known of a session goes with it, and the next one in its slot
/// starts with nothing.
#[test]
fn a_slot_forgets_the_media_of_its_last_session() {
    for state in [Media::None, Media::Queued, Media::Waits, Media::Stirred] {
        let (mut side, mut peers) = rig(3, 20_000);
        for p in &mut peers {
            side.arrive(11_000, &p.packet(10_000));
        }
        side.pass(11_000);
        assert_eq!(side.visits(11_000), 0);
        match state {
            Media::None => assert_eq!(side.take(31_000, 64).len(), 3),
            Media::Queued => assert_eq!(side.visits(31_000), 3),
            Media::Waits => {}
            Media::Stirred => side.arrive(11_100, &peers[1].packet(10_100)),
        }
        assert_eq!(side.media(ID + 1), state);
        let slot = side.eng.slot_of(ID + 1).unwrap();
        assert!(side.eng.remove_session(ID + 1));
        side.check();
        let cfg = SessionConfig {
            peer_conn_id: OWN + 9,
            fec_mode: FecMode::Off,
            ..config(DeliveryMode::Tsbpd, 20_000)
        };
        side.add(ID + 9, &cfg);
        assert_eq!(side.eng.slot_of(ID + 9), Some(slot));
        assert_eq!(side.media(ID + 9), Media::None);
        let mut next = Peer::new(OWN + 9, ID + 9, &cfg);
        side.arrive(32_000, &next.packet(31_000));
        side.pass(32_000);
        side.check();
        let mut got = side.take(51_999, 64);
        assert!(got.iter().all(|g| g.0 != ID + 1 && g.0 != ID + 9));
        got = side.take(52_000, 64);
        assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), [ID + 9]);
        assert!(!side.eng.holds_media());
        side.check();
    }
}

/// The deadline of a session whose peer has not proved itself can leave its
/// media out: here it has none at all, as it may not send. (Set by hand:
/// media that verifies proves the peer, today.)
#[test]
fn a_session_with_an_unproven_peer_is_visited() {
    let (mut side, mut peers) = rig(1, 20_000);
    let e = side.slot(ID);
    (e.connected, e.unsettled, e.is_caller) = (true, true, false);
    (e.standing, e.spent) = (Standing::Silent, u64::MAX);
    side.arrive(11_000, &peers[0].packet(10_000));
    side.pass(11_000);
    for us in [11_000, 30_999] {
        assert_eq!(side.slot(ID).due, None);
        assert_eq!((side.visits(us), side.media(ID)), (1, Media::Queued));
        assert!(side.take(us, 64).is_empty());
        assert!(side.eng.holds_media());
    }
    assert_eq!(side.take(31_000, 64).len(), 1);
    assert!(!side.eng.holds_media());
}

/// A send that fails for good ends a pass before every session had its turn.
#[test]
fn a_pass_that_ends_early_loses_nothing() {
    let (mut side, mut peers) = rig(4, 20_000);
    for p in &mut peers {
        side.arrive(11_000, &p.packet(10_000));
    }
    side.pass(11_000);
    side.pass(30_900);
    assert_eq!(side.visits(30_900), 0);
    // One is stirred, the deadline of the others is over.
    side.arrive(30_950, &peers[2].packet(12_000));
    let us = side.slot(ID).due.unwrap().max(31_000);
    side.eng.collect_due(us);
    assert_eq!(side.eng.work.len(), 4);
    let idx = side.eng.work.pop_front().unwrap();
    let e = std::io::Error::other("no");
    assert!(side.eng.end_pass(idx, e).is_err());
    side.check();
    assert_eq!(side.take(us, 64).len(), 4);
    side.check();
}

/// Sessions that are asked out of turn and stirred, over and over, with no
/// pass and nobody who asks for all.
#[test]
fn asking_out_of_turn_keeps_the_books() {
    let (mut side, mut peers) = rig(3, 20_000);
    for p in &mut peers {
        side.arrive(11_000, &p.packet(10_000));
    }
    side.pass(11_000);
    let at = side.at(11_200);
    for k in 0..200 {
        let id = ID + k % 3;
        assert!(side.eng.recv_packet_with(at, id, |_, _| ()).is_none());
        assert!(side
            .eng
            .send_unit(at, id, k, 0, 1, Priority::Ref, &[1; 20])
            .is_some());
        side.check();
    }
    assert_eq!(side.take(31_000, 64).len(), 3);
    assert!(!side.eng.holds_media());
    side.check();
}

/// A session that is emptied out of turn is visited once more all the same, as
/// it was when every session with media was in line. (The visit may give up a
/// packet that is lost for the time asked for.)
#[test]
fn a_session_emptied_out_of_turn_stays_in_line() {
    let (mut side, mut peers) = rig(2, 20_000);
    for p in &mut peers {
        side.arrive(11_000, &p.packet(10_000));
    }
    side.pass(11_000);
    assert!(side.eng.ready.is_empty());
    let at = side.at(31_000);
    assert!(side.eng.recv_packet_with(at, ID, |_, _| ()).is_some());
    let idx = side.eng.slot_of(ID).unwrap();
    assert_eq!(side.eng.slots[idx].media, Media::Queued);
    assert_eq!(side.eng.ready, [idx]);
    side.check();
    assert_eq!(side.take(31_000, 64).len(), 1);
    assert!(!side.eng.holds_media());
    side.check();
}

/// The packet is due, or the session's memory is to be freed, whichever comes
/// first. Both are too far away for any other timer.
#[test]
fn a_playout_time_seconds_away_counts() {
    for hold in [2_000_000, 4_000_000] {
        let mut side = Side::new(Instant::now(), false);
        let mut cfg = SessionConfig {
            fec_mode: FecMode::Off,
            peer_conn_id: OWN,
            ..config(DeliveryMode::Tsbpd, 3_000_000)
        };
        cfg.limits.memory_hold_us = hold;
        side.add(ID, &cfg);
        let mut peer = Peer::new(OWN, ID, &cfg);
        side.arrive(11_000, &peer.packet(10_000));
        side.pass(11_000);
        // Until nothing is left to do but to wait.
        let mut us = 11_000;
        while let Some(due) = side.slot(ID).due.filter(|&d| d < us + 1_000_000) {
            us = us.max(due);
            assert!(us < 1_000_000);
            side.pass(us);
        }
        let s = side.slot(ID).session.as_ref().unwrap();
        let free = s.next_receive_reclaim_us().unwrap();
        assert_eq!(free > 3_011_000, hold == 4_000_000, "{free}");
        side.check_waits(us, ID);
        assert_eq!(side.slot(ID).due, Some(free.min(3_011_000)));
        assert_eq!(seqs(&side.take(3_010_999, 64)), []);
        assert_eq!(seqs(&side.take(3_011_000, 64)), [0]);
    }
}

/// An application that sends on every session it gets a packet from, with all
/// of them due at once and more to come from each; or the peer sends more just
/// then. What it costs to look after that session must not depend on how many
/// went before it.
#[test]
fn answers_do_not_add_up() {
    const N: u32 = 300;
    for most in [0, 1, 32, usize::MAX] {
        let (mut side, mut peers) = rig(N, 20_000);
        for p in &mut peers {
            for f in 0..3 {
                side.arrive(20_000, &p.packet(10_000 + 5_000 * f));
            }
        }
        side.pass(20_000);
        assert_eq!(side.visits(20_000), 0);
        let (mut left, mut stirred) = (3 * N, 0);
        // All have one packet that is due, then the next.
        for us in [40_000, 45_000, 50_000] {
            let mut answers = 0;
            loop {
                let got = if most == 0 {
                    let one = side
                        .eng
                        .recv_any_with(side.at(us), |id, m, d| (id, m, d[0]));
                    one.into_iter().collect()
                } else {
                    side.drain(us, 64, most)
                };
                if got.is_empty() {
                    break;
                }
                for (id, _, _) in got {
                    let at = side.at(us);
                    if id % 2 == 0 {
                        let eng = &mut side.eng;
                        let sent = eng.send_unit(at, id, left, 0, 1, Priority::Ref, &[1; 20]);
                        assert!(sent.is_some());
                        assert_ne!(side.media(id), Media::Stirred, "nothing has come");
                    } else {
                        // Due when this is over.
                        side.arrive(us, &peers[(id - ID) as usize].packet(us - 10_000));
                        assert_ne!(side.media(id), Media::Waits);
                    }
                    left -= 1;
                    answers += 1;
                }
                if left % 50 == 0 {
                    side.check();
                }
            }
            assert_eq!(answers, N as usize, "at {us}");
            let looks = std::mem::take(&mut side.eng.held.looks);
            assert!(looks <= answers, "{most}: {looks} for {answers}");
            stirred += looks;
            side.check();
            // With a pass now and then, and without.
            if us == 40_000 {
                side.pass(us);
            }
        }
        assert_eq!(left, 0);
        assert!(stirred != 0);
        assert_eq!(side.take(100_000, 64).len() as u32, 3 * N / 2);
        assert!(!side.eng.holds_media());
    }
}

/// Stirred, asked out of turn, visited, and all over again without a pass:
/// the list of the stirred does not grow.
#[test]
fn the_list_of_the_stirred_does_not_grow() {
    let (mut side, mut peers) = rig(1, 20_000);
    side.arrive(11_000, &peers[0].packet(10_000));
    side.pass(11_000);
    let at = side.at(11_200);
    for k in 0..100 {
        side.arrive(11_200, &peers[0].packet(10_100 + k));
        side.check();
        assert!(side.eng.recv_packet_with(at, ID, |_, _| ()).is_none());
        side.check();
        if k % 3 == 0 {
            assert!(side.take(11_200, 64).is_empty());
            side.check();
        }
        assert!(side.eng.held.stirred.len() <= 1);
    }
    assert_eq!(side.take(100_000, 64).len(), 101);
    side.check();
}

/// To send on a session that waits does not have it visited, and what is due
/// on it is there in time without a pass.
#[test]
fn a_session_that_sends_waits_on() {
    let (mut side, mut peers) = rig(2, 20_000);
    for p in &mut peers {
        side.arrive(11_000, &p.packet(10_000));
    }
    for p in &mut peers {
        side.arrive(11_500, &p.packet(10_500));
    }
    side.pass(11_500);
    let sent = side
        .eng
        .send_unit(side.at(11_600), ID, 0, 0, 1, Priority::Ref, &[1; 20]);
    assert!(sent.is_some());
    assert_eq!(side.eng.next_timeout(side.at(11_600)), Some(Duration::ZERO));
    side.check_waits(11_600, ID);
    assert!(side.take(30_999, 64).is_empty());
    assert_eq!(side.take(31_000, 64).len(), 2);
    side.pass(31_000);
    side.check_waits(31_000, ID);
    let sent = side
        .eng
        .send_unit(side.at(31_000), ID, 1, 0, 1, Priority::Ref, &[1; 20]);
    assert!(sent.is_some());
    side.check_waits(31_000, ID);
    // A datagram has it visited, sent on or not.
    side.arrive(31_000, &peers[0].packet(30_000));
    assert_eq!(side.media(ID), Media::Stirred);
    side.check();
    assert!(side.take(31_000, 64).is_empty());
    side.pass(31_100);
    side.check();
    assert_eq!(side.take(31_500, 64).len(), 2);
    assert_eq!(side.take(51_000, 64).len(), 1);
    assert!(!side.eng.holds_media());
}

/// Datagrams that another shard has read.
#[cfg(unix)]
#[test]
fn media_handed_over_by_another_shard_waits_and_comes() {
    let cfg = EngineConfig {
        io: IoBackend::Epoll,
        ..EngineConfig::default()
    };
    let at = "127.0.0.1:0".parse().unwrap();
    let group = crate::ShardGroup::bind(at, 2, &cfg).unwrap();
    let mut a = group.open_engine(0).unwrap();
    let mut b = group.open_engine(1).unwrap();
    b.epoch = a.epoch;
    let from: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let cfg = SessionConfig {
        peer_conn_id: OWN,
        fec_mode: FecMode::Off,
        ..config(DeliveryMode::Tsbpd, 20_000)
    };
    let id = b.add_session(from, cfg.clone(), None);
    let mut peer = Peer::new(OWN, id, &cfg);
    let time = |us: u64| a.epoch + Duration::from_micros(us);
    let (t0, t1, t2) = (time(11_000), time(30_999), time(31_000));
    a.handle_incoming_dgram(11_000, from, &mut peer.packet(10_000));
    a.service(t0).unwrap();
    b.service(t0).unwrap();
    assert_eq!(b.io_stats().shard_received, 1);
    b.queue_due_media(11_000);
    let idx = b.slot_of(id).unwrap();
    assert_eq!((b.slots[idx].media, b.ready.len()), (Media::Waits, 0));
    assert!(b.holds_media() && !a.holds_media());
    assert_eq!(b.drain_ready(t1, 64, usize::MAX, |_, _, _| ()), 0);
    assert_eq!(b.drain_ready(t2, 64, usize::MAX, |_, _, _| ()), 1);
}

/// `Engine::turn` says that there is media while it is held, comes back when
/// it is due, and does not come back all the time.
#[test]
fn a_turn_comes_back_for_media_when_it_is_due() {
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut backends = vec![IoBackend::Epoll];
    #[cfg(target_os = "linux")]
    match crate::uring::probe() {
        Ok(_) => backends.push(IoBackend::Uring),
        Err(e) => eprintln!("SKIP io_uring: {e}"),
    }
    const N: u32 = 20;
    for io in backends {
        for ask in [true, false] {
            let cfg = EngineConfig {
                io,
                ..EngineConfig::default()
            };
            let mut eng = Engine::open("127.0.0.1:0".parse().unwrap(), &cfg).unwrap();
            let from = UdpSocket::bind("127.0.0.1:0").unwrap();
            let cfg = SessionConfig {
                peer_conn_id: OWN,
                fec_mode: FecMode::Off,
                ..config(DeliveryMode::Tsbpd, 60_000)
            };
            for k in 0..N {
                eng.add_session(from.local_addr().unwrap(), cfg.clone(), Some(ID + k));
                let mut peer = Peer::new(OWN, ID + k, &cfg);
                from.send_to(&peer.packet(10_000), eng.local_addr())
                    .unwrap();
            }
            let (mut turns, mut got) = (0, 0);
            while got != N {
                let now = Instant::now();
                // Long after everything is due.
                let turn = eng.turn(now, Some(now + Duration::from_secs(20))).unwrap();
                turns += 1;
                assert!(!turn.timed_out, "{io:?}: slept over it");
                let mut sessions = eng.slots.iter().filter_map(|e| e.session.as_ref());
                let has_media = sessions.any(|s| s.has_buffered_media());
                assert!(turn.ready || !has_media);
                assert!(!ask || turn.ready == has_media);
                if ask {
                    let now = Instant::now();
                    let us = eng.now_us(now) as i64;
                    got += eng.drain_ready(now, 64, usize::MAX, |_, m, _| {
                        assert!(m.delivery_us <= us);
                    }) as u32;
                } else {
                    // Its own way, session by session.
                    for k in 0..N {
                        let packet = eng.recv_packet_with(Instant::now(), ID + k, |_, _| ());
                        got += u32::from(packet.is_some());
                    }
                }
            }
            // (Each session has a few timers in this time: feedback, its
            // playout time. One that spins comes back thousands of times.)
            assert!(turns <= 20 * N, "{io:?}: {turns} turns");
            println!("{io:?}, ask={ask}: {turns} turns for {N} sessions");
        }
    }
}
