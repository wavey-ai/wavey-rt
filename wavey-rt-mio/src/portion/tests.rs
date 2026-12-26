use super::*;
use crate::{EngineConfig, IoBackend};
#[cfg(target_os = "linux")]
use crate::Poll;
use std::net::UdpSocket;
use std::time::{Duration, Instant};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{DeliveryMode, FecMode, Priority, Session, SessionConfig};

/// The time from one report of a session to the next (µs).
const REPORT_US: u64 = 10_000;
/// When the sessions get their first packet, late enough for a report at once.
const T0: u64 = 20_000;
const MANY: usize = 4 * PORTION;

/// An engine whose sessions receive, on the test's clock.
struct Side {
    eng: Engine,
    wire: UdpSocket,
    /// The other ends, and the ids of the sessions here.
    peers: Vec<(Session, u32)>,
}

impl Side {
    fn new(io: IoBackend) -> Self {
        let cfg = EngineConfig {
            io,
            ..EngineConfig::default()
        };
        Self::told(Engine::open("127.0.0.1:0".parse().unwrap(), &cfg).unwrap())
    }

    fn told(mut eng: Engine) -> Self {
        eng.set_arrivals_among_reports(Some(true));
        Self {
            eng,
            wire: UdpSocket::bind("127.0.0.1:0").unwrap(),
            peers: Vec::new(),
        }
    }

    /// As an engine is that nobody has told anything.
    fn decides_itself(&mut self) {
        let new = Engine::open("127.0.0.1:0".parse().unwrap(), &EngineConfig::default()).unwrap();
        self.eng.set_arrivals_among_reports(new.portions);
    }

    fn add(&mut self, n: usize, delivery_mode: DeliveryMode, latency_us: u64) {
        for _ in 0..n {
            let own = 0x0100_0000 + self.peers.len() as u32;
            let cfg = SessionConfig {
                delivery_mode,
                latency_us,
                fec_mode: FecMode::Off,
                ring_slots: 256,
                ..SessionConfig::default()
            };
            let here = SessionConfig {
                peer_conn_id: own,
                ..cfg.clone()
            };
            let id = self
                .eng
                .add_session(self.wire.local_addr().unwrap(), here, None);
            let mut peer = Session::new(SessionConfig {
                local_conn_id: own,
                peer_conn_id: id,
                ..cfg
            });
            peer.paths_mut().add_or_update(0, self.eng.local_addr(), 0);
            self.peers.push((peer, id));
        }
    }

    /// `MANY` sessions that have reported at `T0` and have nothing else to do.
    fn reporting(io: IoBackend) -> Self {
        Self::with(MANY, io)
    }

    fn with(sessions: usize, io: IoBackend) -> Self {
        Self::new(io).with_reports(sessions)
    }

    fn with_reports(mut self, sessions: usize) -> Self {
        self.add(sessions, DeliveryMode::Immediate, 40_000);
        self.all_receive();
        assert_eq!(self.take(T0), sessions);
        self
    }

    /// A packet of session `k`, sent at `us`.
    fn packet(&mut self, k: usize, us: u64) -> Vec<u8> {
        let peer = &mut self.peers[k].0;
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        peer.send_unit(us, us as u32, 0, 1, Priority::Ref, &[1; 60])
            .unwrap();
        let (_, n) = peer.poll_transmit(us, &mut buf).unwrap();
        buf[..n].to_vec()
    }

    /// Every session gets a packet at `T0`, and a pass sees to them.
    fn all_receive(&mut self) {
        let from = self.wire.local_addr().unwrap();
        for k in 0..self.peers.len() {
            let mut dgram = self.packet(k, T0);
            self.eng.handle_incoming_dgram(T0, from, &mut dgram);
        }
        self.pass(T0);
        assert_eq!(self.waiting(T0), 0);
    }

    /// A packet of the first session, sent at `us`, lies in the socket and the
    /// engine has not heard of it. (That session is served with the first
    /// portion. Another one would report when it gets the packet.)
    fn arrives(&mut self, us: u64) {
        let dgram = self.packet(0, us);
        self.eng.rx_ready = false;
        self.wire.send_to(&dgram, self.eng.local_addr()).unwrap();
        self.eng.sock.set_nonblocking(false).unwrap();
        self.eng.sock.peek_from(&mut [0; 2_048]).unwrap();
        self.eng.sock.set_nonblocking(true).unwrap();
    }

    /// The moment `us` of the test's clock.
    fn at(&self, us: u64) -> Instant {
        self.eng.epoch + Duration::from_micros(us)
    }

    fn pass(&mut self, us: u64) {
        self.eng.service(self.at(us)).unwrap();
    }

    /// A pass that has read the socket before the packet arrives.
    fn pass_and_arrival(&mut self, us: u64) {
        self.arrives(us);
        self.eng.run_pass(us).unwrap();
    }

    fn take(&mut self, us: u64) -> usize {
        let now = self.at(us);
        self.eng.drain_ready(now, 64, usize::MAX, |_, _, _| ())
    }

    fn wait(&self, us: u64) -> Option<Duration> {
        self.eng.next_timeout(self.at(us))
    }

    /// Sessions whose deadline has come by `us` and that were not served.
    fn waiting(&self, us: u64) -> usize {
        let due = |&&(due, _): &&(u64, usize)| due <= us;
        self.eng.deadlines.iter().take_while(due).count()
    }
}

/// What the module is for: a datagram that arrives while reports are made
/// waits for one portion of them and is read by the next pass, which makes
/// none. The reports go on after that, nobody is served twice or forgotten.
#[test]
fn a_datagram_waits_for_one_portion() {
    let mut side = Side::reporting(IoBackend::Epoll);
    let now = T0 + REPORT_US;
    assert_eq!(side.waiting(now), MANY);
    let mut left = MANY;
    while left > PORTION {
        side.pass_and_arrival(now);
        left -= PORTION;
        assert_eq!(side.waiting(now), left);
        assert_eq!(side.wait(now), Some(Duration::ZERO));
        assert_eq!(side.take(now), 0);
        side.eng.service_poll(side.at(now)).unwrap();
        assert_eq!((side.take(now), side.waiting(now)), (1, left));
        assert_eq!(side.wait(now), Some(Duration::ZERO));
    }
    side.pass(now);
    assert_eq!(side.waiting(now), 0);
    // All of them have reported in this round, and are due with the next one.
    assert_eq!(side.waiting(now + REPORT_US - 1), 0);
    assert_eq!(side.waiting(now + REPORT_US), MANY);
}

/// The same in `turn`, which returns with the datagram.
#[test]
fn a_turn_returns_with_what_arrived_among_the_reports() {
    let mut side = Side::reporting(IoBackend::Epoll);
    let now = T0 + REPORT_US;
    let before = side.eng.io_stats().send_packets;
    side.arrives(now);
    // The clock of `turn` is the real one: this moment is `now`.
    side.eng.epoch = Instant::now() - Duration::from_micros(now);
    let start = side.at(now);
    let turn = side.eng.turn(start, None).unwrap();
    let made = side.eng.io_stats().send_packets - before;
    assert_eq!(turn.datagrams, 1);
    // (On a machine that is so busy everybody may be served for being late.)
    let late = start.elapsed() > Duration::from_micros(PUT_OFF_US);
    assert!(made == PORTION as u64 || late, "{made} reports");
}

/// Unless it is asked for, one pass serves everybody whatever arrives.
#[test]
fn by_default_nothing_is_left() {
    let mut side = Side::reporting(IoBackend::Epoll);
    side.decides_itself();
    let now = T0 + REPORT_US;
    side.pass_and_arrival(now);
    assert_eq!(side.waiting(now), 0);
}

/// From [`BY_ITSELF`] sessions on an engine reads among its reports without
/// being told, and not once one of them has gone: also in the middle of a round.
#[test]
fn by_itself_from_many_sessions_on() {
    by_itself_on(IoBackend::Epoll);
}

/// The same on a ring.
#[cfg(target_os = "linux")]
#[test]
fn by_itself_from_many_sessions_on_a_ring() {
    match crate::uring::probe() {
        Ok(_) => by_itself_on(IoBackend::Uring),
        Err(e) => eprintln!("SKIP: {e}"),
    }
}

fn by_itself_on(io: IoBackend) {
    let mut now = T0 + REPORT_US;
    let mut side = Side::with(BY_ITSELF - 1, io);
    side.decides_itself();
    side.pass_and_arrival(now);
    assert_eq!(side.waiting(now), 0, "one too few");

    let mut side = Side::with(BY_ITSELF, io);
    side.decides_itself();
    let left = BY_ITSELF - side.eng.portion();
    side.pass_and_arrival(now);
    assert_eq!(side.waiting(now), left);
    // The next pass reads the datagram and serves nobody else.
    side.pass(now);
    assert_eq!((side.take(now), side.waiting(now)), (1, left));
    side.pass_and_arrival(now);
    assert!(side.eng.left && side.waiting(now) != 0);
    // The one that has gone had reported.
    assert!(side.eng.remove_session(side.peers[1].1));
    side.pass(now);
    assert_eq!((side.eng.left, side.waiting(now)), (false, 0), "one has gone");
    now += REPORT_US;
    side.pass_and_arrival(now);
    assert_eq!(side.waiting(now), 0);
}

/// What counts is how many sessions there are: not the slots that have been in
/// use, and not who has a deadline.
#[test]
fn sessions_that_come_and_go_are_counted() {
    let mut side = Side::with(BY_ITSELF + 2, IoBackend::Epoll);
    side.decides_itself();
    let mut now = T0;
    // Gone after the round before, there again, sessions that report.
    for (gone, new, reporting) in [(2, 0, BY_ITSELF), (1, 0, BY_ITSELF - 1), (1, 2, BY_ITSELF - 2)] {
        for _ in 0..gone {
            let (_, id) = side.peers.pop().unwrap();
            assert!(side.eng.remove_session(id));
        }
        // (Nothing has come for these yet: they have no deadline.)
        side.add(new, DeliveryMode::Immediate, 40_000);
        now += REPORT_US;
        assert_eq!(side.waiting(now), reporting);
        side.pass_and_arrival(now);
        let on = reporting + new >= BY_ITSELF;
        assert_eq!(side.waiting(now) != 0, on, "{} sessions", reporting + new);
        // The rest of this round.
        side.pass(now);
        side.pass(now);
        assert_eq!((side.take(now), side.waiting(now)), (1, 0));
    }
    assert_eq!(side.eng.slots.len(), BY_ITSELF + 2);
}

/// What the application asks for goes before the number of sessions, until it
/// leaves the choice to the engine again.
#[test]
fn asked_for_or_forbidden_whatever_the_number() {
    for sessions in [MANY, BY_ITSELF] {
        let mut side = Side::with(sessions, IoBackend::Epoll);
        let mut now = T0;
        for asked in [Some(true), Some(false), None] {
            now += REPORT_US;
            side.eng.set_arrivals_among_reports(asked);
            side.pass_and_arrival(now);
            let left = if asked.unwrap_or(sessions == BY_ITSELF) {
                sessions - side.eng.portion()
            } else {
                0
            };
            assert_eq!(side.waiting(now), left, "{sessions} sessions, {asked:?}");
            // The rest of this round.
            side.pass(now);
            side.pass(now);
            assert_eq!((side.take(now), side.waiting(now)), (1, 0));
        }
    }
}

/// While an eighth of the sessions is not more than one batch, what arrives does
/// not cut a round of their reports into more than [`PORTIONS`] pieces.
#[test]
fn with_many_sessions_a_portion_is_larger() {
    let n = 3 * PORTION * PORTIONS;
    let mut side = Side::with(n, IoBackend::Epoll);
    let now = T0 + REPORT_US;
    for k in 1..=PORTIONS {
        side.pass_and_arrival(now);
        assert_eq!(side.waiting(now), n - k * 3 * PORTION);
        side.pass(now);
    }
}

/// But no larger than one batch, or what arrives would wait longer the more
/// sessions there are.
#[test]
fn a_portion_is_one_batch_at_most() {
    for batches in [PORTIONS + 3, 4 * PORTIONS] {
        let mut side = Side::with(batches * BATCH, IoBackend::Epoll);
        let now = T0 + REPORT_US;
        for left in (batches - 4..batches).rev() {
            side.pass_and_arrival(now);
            assert_eq!(side.waiting(now), left * BATCH, "{batches} batches");
            side.pass(now);
        }
    }
}

/// While nothing arrives one pass makes all the reports, in full batches.
#[test]
fn without_a_datagram_nothing_is_left() {
    let mut side = Side::reporting(IoBackend::Epoll);
    let now = T0 + REPORT_US;
    let before = side.eng.io_stats();
    side.pass(now);
    assert_eq!(side.waiting(now), 0);
    let after = side.eng.io_stats();
    assert_eq!(after.send_packets - before.send_packets, MANY as u64);
    #[cfg(target_os = "linux")]
    assert_eq!(after.send_syscalls - before.send_syscalls, 1);
}

/// A report that is late is not put off again: an engine whose application
/// takes its time between two passes makes as many as it always did.
#[test]
fn whoever_is_late_is_not_put_off() {
    for (late, left) in [(PUT_OFF_US, MANY - PORTION), (PUT_OFF_US + 1, 0)] {
        let mut side = Side::reporting(IoBackend::Epoll);
        let now = T0 + REPORT_US + late;
        side.pass_and_arrival(now);
        assert_eq!(side.waiting(now), left, "{late} us late");
    }
}

/// Sessions with media to send are all served in one pass, whatever arrives:
/// their packets share its batches.
#[test]
fn media_to_send_is_not_put_off() {
    let mut side = Side::reporting(IoBackend::Epoll);
    let ids: Vec<u32> = side.peers.iter().map(|p| p.1).collect();
    let now = side.at(T0 + 1);
    // More than the pacer lets go at once.
    let frame = vec![0; 200_000];
    for id in ids {
        assert!(side.eng.send_frame(now, id, 0, Priority::Ref, &frame).is_some());
    }
    side.pass(T0 + 1);
    // (Whoever may go on at once has asked for the next pass.)
    let mut us = T0 + 1;
    while side.waiting(us) <= 2 * PORTION {
        us += 50;
        assert!(us < T0 + REPORT_US, "the pacer lets them go on together");
        if side.eng.due_now_live != 0 {
            side.pass(us);
        }
    }
    side.pass_and_arrival(us);
    assert_eq!(side.waiting(us), 0);
}

/// The engines on io_uring: one that waits in its ring, which watches the
/// socket, and one in a caller's poll, whose ring receives.
#[cfg(target_os = "linux")]
fn on_rings(mut test: impl FnMut(Side)) {
    if let Err(e) = crate::uring::probe() {
        eprintln!("SKIP: {e}");
        return;
    }
    test(Side::reporting(IoBackend::Uring));
    let poll = Poll::new().unwrap();
    let cfg = EngineConfig {
        io: IoBackend::Uring,
        ..EngineConfig::default()
    };
    let at = "127.0.0.1:0".parse().unwrap();
    let eng = Engine::bind_with(&poll, 0usize, at, &cfg).unwrap();
    test(Side::told(eng).with_reports(MANY));
}

/// What `a_datagram_waits_for_one_portion` says of the poller, on a ring.
#[cfg(target_os = "linux")]
#[test]
fn a_datagram_waits_for_one_portion_on_a_ring() {
    on_rings(|mut side| {
        let now = T0 + REPORT_US;
        let mut left = MANY;
        while left > PORTION {
            side.pass_and_arrival(now);
            left -= PORTION;
            assert_eq!(side.waiting(now), left);
            assert_eq!((side.take(now), side.wait(now)), (0, Some(Duration::ZERO)));
            side.pass(now);
            assert_eq!((side.take(now), side.waiting(now)), (1, left));
            assert_eq!(side.wait(now), Some(Duration::ZERO));
        }
        side.pass(now);
        assert_eq!(side.waiting(now), 0);
        assert_eq!(side.waiting(now + REPORT_US), MANY);
    });
}

/// A turn on a ring makes a pass before it reads. After one that has left
/// reports that pass makes none, however late they are: the turn returns with
/// what they were left for.
#[cfg(target_os = "linux")]
#[test]
fn a_turn_on_a_ring_reads_before_it_goes_on_with_the_reports() {
    if let Err(e) = crate::uring::probe() {
        eprintln!("SKIP: {e}");
        return;
    }
    let mut side = Side::reporting(IoBackend::Uring);
    let now = T0 + REPORT_US;
    side.pass_and_arrival(now);
    side.eng.run_pass(now + PUT_OFF_US + 1).unwrap();
    assert_eq!(side.waiting(now), MANY - PORTION, "not read yet");
    let before = side.eng.io_stats().send_packets;
    // (The first portion of them left with the pass above, but for the submit.)
    side.eng.epoch = Instant::now() - Duration::from_micros(now);
    let start = side.at(now);
    let turn = side.eng.turn(start, None).unwrap();
    let late = start.elapsed() > Duration::from_micros(PUT_OFF_US);
    let made = side.eng.io_stats().send_packets - before;
    assert_eq!(turn.datagrams, 1);
    assert!(made == PORTION as u64 || late, "{made} reports");
}

/// What a look at a ring goes by: nothing while the kernel has not marked it,
/// the socket if it has (the mark outlives a read), and what a submit in the
/// middle of the pass has taken in.
#[cfg(target_os = "linux")]
#[test]
fn a_look_at_a_ring() {
    on_rings(|mut side| {
        let now = T0 + REPORT_US;
        let watches = side.eng.ring.as_ref().unwrap().watches;
        assert_eq!(side.eng.first_portion(), PORTION);
        assert_eq!(side.eng.ring_look(), Some(false));
        side.arrives(now);
        assert_eq!(side.eng.ring_look(), None);
        assert!(side.eng.something_arrived());
        if watches {
            side.eng.rx_ready = true;
            side.eng.read_socket(now).unwrap();
            assert_eq!(side.eng.ring_look(), None, "the mark is still there");
            assert!(!side.eng.something_arrived());
            side.arrives(now);
        }
        // As the submit of a full batch does it.
        side.eng.ring_enter(now, Some(Duration::ZERO)).unwrap();
        side.eng.ring_harvest(now, &mut None);
        assert!(side.eng.something_arrived());
        assert_eq!(side.eng.next_portion(now, PORTION), None);
        side.pass(now);
        assert_eq!(side.eng.first_portion(), PORTION);
        assert_eq!(side.eng.ring_look(), Some(false));
    });
}

/// Media whose playout time has come is handed over although the pass has left
/// its session to the next one.
#[test]
fn media_of_those_that_were_left_is_found() {
    media_is_found(IoBackend::Epoll, |_, _| ());
}

/// The same on a ring, after the pass that comes before the read.
#[cfg(target_os = "linux")]
#[test]
fn media_of_those_that_were_left_twice_is_found() {
    match crate::uring::probe() {
        Ok(_) => media_is_found(IoBackend::Uring, |side, now| side.eng.run_pass(now).unwrap()),
        Err(e) => eprintln!("SKIP: {e}"),
    }
}

fn media_is_found(io: IoBackend, before_the_read: impl Fn(&mut Side, u64)) {
    let mut side = Side::new(io);
    side.add(PORTION, DeliveryMode::Immediate, 40_000);
    const HOLD: usize = 5;
    side.add(HOLD, DeliveryMode::Tsbpd, REPORT_US + 300);
    side.all_receive();
    assert_eq!(side.take(T0), PORTION);
    let now = T0 + REPORT_US + PUT_OFF_US;
    side.pass_and_arrival(now);
    before_the_read(&mut side, now);
    assert_eq!(side.waiting(now), HOLD, "they come after the portion");
    assert_eq!(side.take(now), HOLD);
    // The pass that reads, and the one that goes on.
    side.pass(now);
    side.pass(now);
    assert_eq!((side.waiting(now), side.take(now)), (0, 1));
}

/// The same if the pass broke off with an error among the first portion.
#[test]
fn media_behind_a_portion_that_failed_is_found() {
    let mut side = Side::new(IoBackend::Epoll);
    side.add(PORTION, DeliveryMode::Immediate, 40_000);
    side.add(5, DeliveryMode::Tsbpd, REPORT_US + 300);
    side.all_receive();
    assert_eq!(side.take(T0), PORTION);
    let now = T0 + REPORT_US + PUT_OFF_US;
    side.eng.collect_asked(now);
    assert!(side.eng.collect_timers(now, PORTION));
    let first = side.eng.work.pop_front().unwrap();
    side.eng.end_pass(first, io::ErrorKind::Other.into()).unwrap_err();
    assert_eq!((side.waiting(now), side.take(now)), (5, 5));
    assert_eq!(side.wait(now), Some(Duration::ZERO));
    side.pass(now);
    assert_eq!((side.waiting(now), side.take(now)), (0, 0));
}

/// Once a session of the portion holds media everybody is served.
#[test]
fn held_media_in_a_portion_lets_everybody_be_served() {
    for hold in [0, PORTION / 2] {
        let mut side = Side::new(IoBackend::Epoll);
        side.add(MANY - hold, DeliveryMode::Immediate, 40_000);
        // Their playout time is a little before the reports are due.
        side.add(hold, DeliveryMode::Tsbpd, REPORT_US - 300);
        side.all_receive();
        assert_eq!(side.take(T0), MANY - hold);
        let now = T0 + REPORT_US;
        assert_eq!(side.waiting(now), MANY);
        side.pass_and_arrival(now);
        let left = if hold == 0 { MANY - PORTION } else { 0 };
        assert_eq!(side.waiting(now), left, "{hold} hold media");
    }
}

/// What the look goes by, apart from the socket: nobody is left while the
/// kernel takes no datagrams, and a rest that the last read has left counts as
/// arrived.
#[test]
fn a_blocked_socket_and_an_unread_rest() {
    let mut side = Side::reporting(IoBackend::Epoll);
    let now = T0 + REPORT_US;
    let portion = side.eng.portion();
    assert_eq!(side.eng.next_portion(now, portion), Some(portion));
    side.eng.read_again = true;
    assert_eq!(side.eng.next_portion(now, portion), None);
    side.eng.blocked = true;
    assert_eq!(side.eng.next_portion(now, portion), Some(usize::MAX));
}

/// An engine that is told to stop it forgets what it has left.
#[test]
fn switched_off_it_leaves_nothing() {
    let mut side = Side::reporting(IoBackend::Epoll);
    let now = T0 + REPORT_US;
    side.pass_and_arrival(now);
    assert!(side.eng.left && side.waiting(now) != 0);
    side.eng.set_arrivals_among_reports(Some(false));
    assert!(!side.eng.left);
    side.pass_and_arrival(now);
    assert_eq!(side.waiting(now), 0);
}

/// An error that the look takes from the socket is reported by the pass.
#[cfg(target_os = "linux")]
#[test]
fn an_error_found_by_the_look_is_reported() {
    let mut side = Side::reporting(IoBackend::Epoll);
    let now = T0 + REPORT_US;
    let gone = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr();
    side.eng.sock.connect(gone.unwrap()).unwrap();
    side.eng.sock.send(&[1]).unwrap();
    let portion = side.eng.portion();
    assert_eq!(side.eng.next_portion(now, portion), None);
    let e = side.eng.send_error.take().expect("the error is kept");
    assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
}
