//! `EngineConfig::admission`: each limit where it is set, on both I/O
//! backends, in a `ShardGroup` and behind the handshake worker, and what an
//! application is told about sessions that come late or go by themselves.
//! (What forged datagrams may do under the default limits is in
//! `handshake_admission.rs`.)

use mio::{Poll, Token, Waker};
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wavey_rt_core::wire::{
    CommonHeader, HandshakeKind, HandshakePayload, PacketType, COMMON_HDR_LEN,
    HANDSHAKE_PAYLOAD_LEN,
};
use wavey_rt_core::{HybridKeypair, Priority, SessionConfig, MLKEM768_CT_LEN};
use wavey_rt_mio::{AdmissionLimits, Engine, EngineConfig, HandshakeWorker, IoBackend, ShardGroup};

fn any() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn socket() -> UdpSocket {
    let s = UdpSocket::bind(any()).unwrap();
    s.set_nonblocking(true).unwrap();
    s
}

fn cfg() -> SessionConfig {
    SessionConfig {
        ring_slots: 1_024,
        ..SessionConfig::default()
    }
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Runs `test` on every backend this machine has.
fn on_each_backend(test: impl Fn(&dyn Fn(AdmissionLimits) -> EngineConfig)) {
    let mut kinds = vec![IoBackend::Epoll];
    #[cfg(target_os = "linux")]
    match wavey_rt_mio::uring::probe() {
        Ok(_) => kinds.push(IoBackend::Uring),
        Err(e) => eprintln!("SKIP io_uring: {e}"),
    }
    kinds.dedup();
    for io in kinds {
        println!("backend {io:?}");
        test(&|limits| {
            let mut c = EngineConfig::default();
            c.io = io;
            c.admission = limits;
            c
        });
    }
}

/// An engine on a clock of the test's own, and its poll.
struct Node {
    poll: Poll,
    eng: Engine,
    now: Instant,
}

impl Node {
    fn listener(config: &EngineConfig) -> Self {
        let mut n = Self::caller(config);
        n.eng.set_listen_config(cfg());
        n
    }

    fn caller(config: &EngineConfig) -> Self {
        let poll = Poll::new().unwrap();
        let eng = Engine::bind_with(poll.registry(), Token(0), any(), config).unwrap();
        Self {
            poll,
            eng,
            now: Instant::now(),
        }
    }

    fn step(&mut self, by: Duration) {
        self.now += by;
        self.eng.service(self.now).unwrap();
    }

    /// Steps of a tenth of a millisecond until `done`.
    fn until<T>(&mut self, what: &str, mut done: impl FnMut(&mut Engine) -> Option<T>) -> T {
        let t = Instant::now();
        loop {
            self.step(Duration::from_micros(100));
            if let Some(v) = done(&mut self.eng) {
                return v;
            }
            assert!(t.elapsed() < Duration::from_secs(10), "{what}");
            std::thread::sleep(Duration::from_micros(50));
        }
    }

    /// Time for what has been sent to arrive (a loopback datagram may take
    /// a moment), then twenty milliseconds of the test's clock.
    fn take_in(&mut self) {
        for _ in 0..20 {
            std::thread::sleep(Duration::from_micros(500));
            self.step(ms(1));
        }
    }

    fn accepted(&mut self) -> u32 {
        self.until("a session is reported", |e| e.pop_accepted())
    }
}

/// A caller made of a socket: it says hello and, when told to, sends the
/// path probe every real caller sends, and nothing else.
struct Raw {
    sock: UdpSocket,
    kp: HybridKeypair,
    own: u32,
}

impl Raw {
    fn new(own: u32) -> Self {
        Self::on(&socket(), own)
    }

    /// One of several callers that share a socket.
    fn on(sock: &UdpSocket, own: u32) -> Self {
        Self {
            sock: sock.try_clone().unwrap(),
            kp: HybridKeypair::generate(),
            own,
        }
    }

    fn hello(&self, to: SocketAddr) {
        self.hello_with(to, cfg().latency_us as u32);
    }

    fn hello_with(&self, to: SocketAddr, latency_us: u32) {
        let c = cfg();
        let ek = self.kp.mlkem_ek_bytes();
        let mut d = vec![0u8; COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN];
        CommonHeader {
            pkt_type: PacketType::Handshake,
            flags: HandshakeKind::ClientHello as u8,
            path_id: 0,
            payload_len: (HANDSHAKE_PAYLOAD_LEN + ek.len()) as u16,
            conn_id: 0,
            seq: 0,
            timestamp_us: 7,
        }
        .encode(&mut d);
        let mut cookie = [0u8; 32];
        cookie[0] = c.delivery_mode.wire_tag();
        HandshakePayload {
            pubkey: self.kp.x25519_public_bytes(),
            cookie,
            latency_us,
            max_payload: c.max_payload as u16,
            fec_enabled: true,
            encrypted: true,
            peer_conn_id: self.own,
        }
        .encode(&mut d[COMMON_HDR_LEN..]);
        d.extend_from_slice(&ek);
        self.sock.send_to(&d, to).unwrap();
    }

    fn probe(&self, to: SocketAddr, conn_id: u32) {
        self.probe_claiming(to, conn_id, 1_000);
    }

    fn probe_claiming(&self, to: SocketAddr, conn_id: u32, rtt_us: u32) {
        let mut d = [0u8; COMMON_HDR_LEN];
        CommonHeader {
            pkt_type: PacketType::PathProbe,
            flags: 0,
            path_id: 0,
            payload_len: 0,
            conn_id,
            seq: rtt_us,
            timestamp_us: 100,
        }
        .encode(&mut d);
        self.sock.send_to(&d, to).unwrap();
    }

    /// The listener's connection id, if its answer has come.
    fn answer(&self) -> Option<u32> {
        let mut buf = [0u8; 2048];
        let mut id = None;
        while let Ok(n) = self.sock.recv(&mut buf) {
            let h = CommonHeader::decode(&buf[..n]).unwrap();
            if h.pkt_type == PacketType::Handshake {
                id = HandshakePayload::decode(&buf[COMMON_HDR_LEN..n]).map(|b| b.peer_conn_id);
            }
        }
        id
    }

    fn drain(&self) -> usize {
        let mut buf = [0u8; 2048];
        let mut bytes = 0;
        while let Ok(n) = self.sock.recv(&mut buf) {
            bytes += n;
        }
        bytes
    }
}

/// The documented defaults (they are part of the interface).
#[test]
fn the_defaults_are_the_documented_ones() {
    let l = AdmissionLimits::default();
    assert_eq!(l.max_sessions, 65_536);
    assert_eq!(l.max_unproven, 1_024);
    assert_eq!(l.unproven_timeout, Duration::from_secs(30));
    assert_eq!(l.heard_timeout, Duration::MAX);
    assert_eq!(l.unproven_media, 1 << 20);
    assert_eq!(l.unproven_media_total, 64 << 20);
    assert_eq!(l.peer_timeout, Duration::from_secs(120));
    assert_eq!(l.max_latency, Duration::from_secs(60));
    assert_eq!(EngineConfig::default().admission, l);
}

/// A session whose caller stays silent gets the configured bytes, goes
/// after the configured time, and the application is told once.
#[test]
fn a_silent_session_gets_its_share_and_goes() {
    on_each_backend(|config| {
        let mut l = AdmissionLimits::default();
        l.unproven_media = 10_000;
        l.unproven_timeout = Duration::from_secs(2);
        let mut lst = Node::listener(&config(l));
        let raw = Raw::new(5);
        raw.hello(lst.eng.local_addr());
        let id = lst.accepted();
        assert_eq!(lst.eng.io_stats().sessions_accepted, 1);
        assert_eq!(lst.eng.io_stats().sessions_unproven, 1);
        let mut bytes = 0;
        let mut refused = 0;
        let mut gone_ms = None;
        for t in 0..6_000u32 {
            let sent = lst
                .eng
                .send_unit(lst.now, id, t, 0, 1, Priority::Ref, &[1; 1_000]);
            refused += u32::from(sent.is_none());
            lst.step(ms(1));
            if t % 8 == 0 {
                bytes += raw.drain();
            }
            if gone_ms.is_none() && !lst.eng.is_connected(id) {
                gone_ms = Some(t);
            }
        }
        // The ServerHello, then at most the share and one datagram.
        println!("{bytes} bytes, {refused} refused, gone after {gone_ms:?} ms");
        assert!((9_000..=13_000).contains(&bytes), "{bytes}");
        assert!(refused > 1_000, "queued without end: {refused}");
        let gone = gone_ms.expect("still there");
        assert!((1_900..=4_100).contains(&gone), "gone after {gone} ms");
        assert_eq!(lst.eng.pop_expired(), Some(id));
        assert_eq!(lst.eng.pop_expired(), None);
        let st = lst.eng.io_stats();
        assert_eq!((st.sessions_accepted, st.sessions_unproven), (0, 0));
        assert_eq!((st.sessions_expired, st.sessions_evicted), (1, 0));
    });
}

/// The engine wakes for the removal by itself: `next_timeout` names it. A
/// session that nothing was sent to goes only if the application wants
/// callers that say nothing to go.
#[test]
fn the_engine_asks_to_be_woken_for_the_removal() {
    on_each_backend(|config| {
        let mut l = AdmissionLimits::default();
        l.unproven_timeout = Duration::from_secs(2);
        let mut lst = Node::listener(&config(l));
        Raw::new(5).hello(lst.eng.local_addr());
        let id = lst.accepted();
        lst.take_in();
        assert_eq!(lst.eng.next_timeout(lst.now), None);
        lst.step(Duration::from_secs(1_000_000));
        assert!(lst.eng.is_connected(id));

        l.heard_timeout = Duration::from_secs(20);
        let mut lst = Node::listener(&config(l));
        let raw = Raw::new(5);
        raw.hello(lst.eng.local_addr());
        let id = lst.accepted();
        let start = lst.now;
        let mut wakes = 0;
        while lst.eng.is_connected(id) {
            let wait = lst.eng.next_timeout(lst.now).expect("a deadline");
            wakes += 1;
            assert!(wakes < 200, "woken again and again");
            lst.step(wait.max(Duration::from_micros(1)));
        }
        let after = (lst.now - start).as_secs_f64();
        assert!((19.0..=21.0).contains(&after), "{after} s, {wakes} wakes");
        assert_eq!(lst.eng.next_timeout(lst.now), None);
    });
}

/// `heard_timeout`: a caller that connected and never sent anything of its
/// own goes, the engine wakes for that by itself, and one that has sent
/// media stays. Without it (the default) both stay.
#[test]
fn a_caller_that_says_nothing_more_goes_if_the_application_wants_it() {
    on_each_backend(|config| {
        for limit in [Duration::from_secs(20), Duration::MAX] {
            let mut l = AdmissionLimits::default();
            l.heard_timeout = limit;
            let mut lst = Node::listener(&config(l));
            let to = lst.eng.local_addr();
            let mut callers = Node::caller(&config(AdmissionLimits::default()));
            let c = callers.eng.connect(callers.now, to, cfg());
            callers
                .eng
                .send_unit(callers.now, c, 1, 0, 1, Priority::Ref, b"media")
                .unwrap();
            let sender = lst.until("accepted", |e| {
                callers.step(Duration::from_micros(100));
                e.pop_accepted()
            });
            lst.until("its media arrives", |e| {
                callers.step(Duration::from_micros(100));
                e.recv_any_with(Instant::now(), |_, _, _| ())
            });
            for _ in 0..200 {
                callers.step(ms(1));
                lst.step(ms(1));
            }
            let raw = Raw::new(5);
            raw.hello(to);
            let ghost = lst.accepted();
            assert_eq!(lst.until("answered", |_| raw.answer()), ghost);
            raw.probe(to, ghost);
            lst.until("the probe is taken", |e| {
                (e.io_stats().sessions_unproven == 0).then_some(())
            });
            let start = lst.now;
            let mut wakes = 0;
            while lst.eng.is_connected(ghost) {
                let Some(wait) = lst.eng.next_timeout(lst.now) else {
                    break;
                };
                wakes += 1;
                assert!(wakes < 200, "woken again and again");
                lst.step(wait.max(Duration::from_micros(1)));
            }
            let after = (lst.now - start).as_secs_f64();
            if limit == Duration::MAX {
                for _ in 0..360 {
                    lst.step(Duration::from_secs(10));
                }
                assert!(lst.eng.is_connected(ghost));
                assert_eq!(lst.eng.pop_expired(), None);
            } else {
                assert!((19.0..=21.0).contains(&after), "{after} s, {wakes} wakes");
                assert_eq!(lst.eng.pop_expired(), Some(ghost));
            }
            for _ in 0..10 {
                lst.step(Duration::from_secs(10));
            }
            assert!(lst.eng.is_connected(sender), "the sender went");
            assert_eq!(lst.eng.pop_expired(), None);
        }
    });
}

/// A single-place listener: which caller the application goes by, from the
/// first hello to the one that takes the place, and after it has let that
/// one go.
#[test]
fn a_single_place_listener_names_the_caller_to_go_by() {
    on_each_backend(|config| {
        let mut lst = Node::listener(&config(AdmissionLimits::default()));
        lst.eng.set_single_listener(cfg());
        let to = lst.eng.local_addr();
        // A real caller whose probe takes its time: it is silent so far.
        let mut slow = Node::caller(&config(AdmissionLimits::default()));
        let s = slow.eng.connect(slow.now, to, cfg());
        slow.step(ms(0));
        let first = lst.accepted();
        lst.step(ms(150));
        // A stranger who is there is the better guess.
        let strangers = [Raw::new(1), Raw::new(2)];
        let mut ids = Vec::new();
        for r in &strangers {
            r.hello(to);
            let id = lst.until("answered", |_| r.answer());
            assert_eq!(lst.eng.pop_accepted(), None, "a hello alone changes nothing");
            r.probe(to, id);
            lst.take_in();
            // One that is there is enough: the second is not named.
            let named = ids.is_empty().then_some(id);
            assert_eq!(lst.eng.pop_accepted(), named);
            ids.push(id);
        }
        assert_eq!(lst.eng.pop_accepted(), None);
        assert_eq!(lst.eng.pop_expired(), None);
        assert!(lst.eng.is_connected(first));
        // The first one's media: it has the place, and is named again.
        slow.eng
            .send_unit(slow.now, s, 1, 0, 1, Priority::Ref, b"media")
            .unwrap();
        lst.until("the media arrives", |e| {
            slow.step(Duration::from_micros(100));
            e.recv_any_with(Instant::now(), |cid, _, _| assert_eq!(cid, first))
        });
        assert_eq!(lst.eng.pop_accepted(), Some(first));
        assert_eq!(lst.eng.pop_accepted(), None);
        assert_eq!(lst.eng.pop_expired(), Some(ids[0]));
        assert_eq!(lst.eng.pop_expired(), None, "nobody was told of the other");
        assert_eq!(lst.eng.io_stats().sessions_accepted, 1);
        // It keeps the place until the application lets it go.
        let late = [Raw::new(3), Raw::new(4)];
        late[0].hello(to);
        lst.take_in();
        assert_eq!(late[0].answer(), None);
        assert!(lst.eng.remove_session(first));
        late[0].hello(to);
        let a = lst.accepted();
        lst.step(ms(150));
        late[1].hello(to);
        let b = lst.until("answered", |_| late[1].answer());
        assert_eq!(lst.eng.pop_accepted(), None);
        // Of two candidates one is let go: the other is named.
        assert!(lst.eng.remove_session(a));
        assert_eq!(lst.eng.pop_accepted(), Some(b));
        assert_eq!(lst.eng.pop_expired(), None);
    });
}

/// The smallest limits there are do not make a stranger's session the only
/// one a single-place listener has room for.
#[test]
fn small_limits_leave_room_for_the_upstream() {
    on_each_backend(|config| {
        for (max_sessions, max_unproven) in [(1, 1_024), (65_536, 1), (1, 1)] {
            let mut l = AdmissionLimits::default();
            (l.max_sessions, l.max_unproven) = (max_sessions, max_unproven);
            let mut lst = Node::listener(&config(l));
            lst.eng.set_single_listener(cfg());
            let to = lst.eng.local_addr();
            let stranger = Raw::new(1);
            stranger.hello(to);
            let id = lst.until("answered", |_| stranger.answer());
            stranger.probe(to, id);
            lst.take_in();
            lst.step(ms(2_000));
            let mut up = Node::caller(&config(AdmissionLimits::default()));
            let c = up.eng.connect(up.now, to, cfg());
            up.eng
                .send_unit(up.now, c, 1, 0, 1, Priority::Ref, b"media")
                .unwrap();
            let heard = lst.until("the upstream is heard", |e| {
                up.step(Duration::from_micros(100));
                e.recv_any_with(Instant::now(), |cid, _, _| cid)
            });
            assert_ne!(heard, id);
            assert!(!lst.eng.is_connected(id));
        }
    });
}

/// Forged answers to a caller cost a key exchange each. They are spread
/// out, one every two milliseconds, and the engine sleeps in between, so
/// that the other sessions of its thread are not held up.
#[test]
fn a_flood_of_forged_answers_does_not_keep_the_engine_busy() {
    on_each_backend(|config| {
        let mut n = Node::caller(&config(AdmissionLimits::default()));
        let net = socket();
        let id = n.eng.connect(n.now, net.local_addr().unwrap(), cfg());
        let mut buf = [0u8; 2048];
        let len = n.until("the hello leaves", |_| net.recv(&mut buf).ok());
        let hello = CommonHeader::decode(&buf[..len]).unwrap();
        let body = HandshakePayload::decode(&buf[COMMON_HDR_LEN..len]).unwrap();
        // The all-zero X25519 key gives no shared secret, so that each
        // key exchange counts as an answer ignored.
        for k in 1..=30u8 {
            let mut d = vec![0u8; COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN];
            CommonHeader {
                pkt_type: PacketType::Handshake,
                flags: HandshakeKind::ServerHello as u8,
                path_id: 0,
                payload_len: (HANDSHAKE_PAYLOAD_LEN + MLKEM768_CT_LEN) as u16,
                conn_id: body.peer_conn_id,
                seq: 0,
                timestamp_us: hello.timestamp_us,
            }
            .encode(&mut d);
            HandshakePayload {
                pubkey: [0; 32],
                peer_conn_id: k.into(),
                ..body.clone()
            }
            .encode(&mut d[COMMON_HDR_LEN..]);
            d.extend_from_slice(&[k; MLKEM768_CT_LEN]);
            net.send_to(&d, n.eng.local_addr()).unwrap();
        }
        // The first is tried at once.
        n.until("the answers arrive", |e| {
            (e.io_stats().answers_ignored != 0).then_some(())
        });
        std::thread::sleep(ms(20));
        n.step(Duration::from_micros(1));
        let done = |n: &Node| n.eng.io_stats().answers_ignored;
        let (start, before) = (n.now, done(&n));
        let (mut passes, mut asleep) = (0, 0);
        while done(&n) < 30 {
            let wait = n.eng.next_timeout(n.now).expect("a deadline");
            asleep += u32::from(!wait.is_zero());
            passes += 1;
            // It may be woken earlier, by other traffic.
            n.step(wait.clamp(Duration::from_micros(1), Duration::from_micros(100)));
            let ms = (n.now - start).as_micros() as u64 / 1_000;
            assert!(done(&n) <= before + 1 + ms / 2, "{} after {ms} ms", done(&n));
            assert!(passes < 5_000, "{} done", done(&n));
        }
        let took = n.now - start;
        println!("{} key exchanges in {took:?}, {passes} passes", 30 - before);
        assert!(took <= ms(100), "{took:?}");
        assert!(asleep * 10 >= passes * 9, "awake for {} of {passes}", passes - asleep);
        assert!(!n.eng.is_connected(id));
    });
}

/// The path probe every caller sends lifts the first limit, not all of
/// them: it is not signed. (A raw caller holds no session keys.)
#[test]
fn a_probe_gives_a_caller_eight_shares() {
    on_each_backend(|config| {
        let mut l = AdmissionLimits::default();
        l.unproven_media = 10_000;
        l.unproven_timeout = Duration::from_secs(2);
        l.peer_timeout = Duration::from_secs(8);
        let mut lst = Node::listener(&config(l));
        let to = lst.eng.local_addr();
        let raw = Raw::new(5);
        raw.hello(to);
        let id = lst.accepted();
        assert_eq!(lst.until("answered", |_| raw.answer()), id);
        raw.probe(to, id);
        lst.until("the probe is taken", |e| {
            (e.io_stats().sessions_unproven == 0).then_some(())
        });
        let mut bytes = 0;
        let mut gone_ms = None;
        for t in 0..20_000u32 {
            let _ = lst
                .eng
                .send_unit(lst.now, id, t, 0, 1, Priority::Ref, &[1; 1_000]);
            lst.step(ms(1));
            if t % 8 == 0 {
                bytes += raw.drain();
            }
            if !lst.eng.is_connected(id) {
                gone_ms = Some(t);
                break;
            }
        }
        println!("{bytes} bytes, gone after {gone_ms:?} ms");
        assert!((70_000..=90_000).contains(&bytes), "{bytes}");
        let gone = gone_ms.expect("still there");
        assert!((7_000..=12_000).contains(&gone), "gone after {gone} ms");
        assert_eq!(lst.eng.pop_expired(), Some(id));
    });
}

/// Real callers give their share of the common budget back as soon as they
/// are heard: many of them, one after another, get far more than it holds.
#[test]
fn real_callers_do_not_use_up_the_common_budget() {
    on_each_backend(|config| {
        let mut l = AdmissionLimits::default();
        l.unproven_media = 20_000;
        l.unproven_media_total = 30_000;
        let mut lst = Node::listener(&config(l));
        let to = lst.eng.local_addr();
        let mut callers = Node::caller(&config(AdmissionLimits::default()));
        for k in 0..20 {
            let c = callers.eng.connect(callers.now, to, cfg());
            let id = lst.until("accepted", |e| {
                callers.step(Duration::from_micros(100));
                e.pop_accepted()
            });
            lst.eng
                .send_frame(lst.now, id, 1, Priority::Idr, &[k; 15_000])
                .expect("queued");
            let mut got = 0;
            lst.until("the frame arrives", |_| {
                callers.step(Duration::from_micros(100));
                let now = callers.now;
                while let Some(n) = callers.eng.recv_any_with(now, |cid, _, d| {
                    assert_eq!(cid, c);
                    d.len()
                }) {
                    got += n;
                }
                (got >= 15_000).then_some(())
            });
        }
        lst.until("all have proven themselves", |e| {
            callers.step(Duration::from_micros(100));
            (e.io_stats().sessions_unproven == 0).then_some(())
        });
        let st = lst.eng.io_stats();
        assert_eq!((st.sessions_accepted, st.sessions_expired), (20, 0));
    });
}

/// With the common budget used up by hellos nobody stands behind, a real
/// viewer still gets everything, one round trip later.
#[test]
fn a_viewer_connects_while_the_budget_is_used_up() {
    on_each_backend(|config| {
        let mut l = AdmissionLimits::default();
        l.unproven_media = 20_000;
        l.unproven_media_total = 40_000;
        l.unproven_timeout = Duration::from_secs(5);
        let mut lst = Node::listener(&config(l));
        let to = lst.eng.local_addr();
        let raws: Vec<Raw> = (1..=8).map(Raw::new).collect();
        let mut ids = Vec::new();
        for r in &raws {
            r.hello(to);
            ids.push(lst.accepted());
        }
        for f in 0..40 {
            for &id in &ids {
                let _ = lst.eng.send_frame(lst.now, id, f, Priority::Ref, &[1; 5_000]);
            }
            lst.step(ms(1));
        }
        let bytes: usize = raws.iter().map(Raw::drain).sum();
        println!("eight silent sessions drew {bytes} bytes");
        assert!(bytes <= 40_000 + 8 * 3_000, "{bytes}");

        let mut viewer = Node::caller(&config(AdmissionLimits::default()));
        viewer.eng.connect(viewer.now, to, cfg());
        let id = lst.until("accepted", |e| {
            viewer.step(Duration::from_micros(100));
            e.pop_accepted()
        });
        for f in 0..20u8 {
            lst.eng
                .send_frame(lst.now, id, f.into(), Priority::Ref, &[f; 5_000])
                .expect("queued");
        }
        let mut got = 0;
        lst.until("all twenty frames arrive", |_| {
            viewer.step(Duration::from_micros(100));
            let now = viewer.now;
            while let Some(n) = viewer.eng.recv_any_with(now, |_, _, d| d.len()) {
                got += n;
            }
            (got >= 100_000).then_some(())
        });

        // The shares of the silent ones come back after ten timeouts.
        for _ in 0..80 {
            lst.step(Duration::from_secs(1));
        }
        assert_eq!(lst.eng.io_stats().sessions_expired, 8);
        let late = Raw::new(99);
        late.hello(to);
        let id = lst.accepted();
        lst.eng
            .send_frame(lst.now, id, 1, Priority::Ref, &[1; 15_000])
            .expect("queued");
        lst.take_in();
        let bytes = late.drain();
        assert!(bytes >= 15_000, "{bytes}");
    });
}

/// A full table: silent sessions make room once they are a second old,
/// sessions with a peer behind them never do.
#[test]
fn a_full_table_gives_the_places_of_silent_sessions_away() {
    on_each_backend(|config| {
        let mut l = AdmissionLimits::default();
        l.max_sessions = 4;
        let mut lst = Node::listener(&config(l));
        let to = lst.eng.local_addr();
        let mut callers = Node::caller(&config(AdmissionLimits::default()));
        let join = |lst: &mut Node, callers: &mut Node| {
            let c = callers.eng.connect(callers.now, to, cfg());
            // Its media proves it.
            let _ = callers
                .eng
                .send_unit(callers.now, c, 1, 0, 1, Priority::Ref, b"hello");
            let id = lst.until("accepted", |e| {
                callers.step(Duration::from_micros(100));
                e.pop_accepted()
            });
            lst.until("heard", |e| {
                callers.step(Duration::from_micros(100));
                e.recv_any_with(Instant::now(), |cid, _, _| cid)
                    .filter(|&cid| cid == id)
            });
            id
        };
        let first = [join(&mut lst, &mut callers), join(&mut lst, &mut callers)];
        let silent = [Raw::new(1), Raw::new(2), Raw::new(3)];
        silent[0].hello(to);
        let s0 = lst.accepted();
        silent[1].hello(to);
        let s1 = lst.accepted();
        // Full, and nobody has been silent for long.
        silent[2].hello(to);
        lst.take_in();
        assert_eq!(silent[2].answer(), None);
        assert_eq!(lst.eng.io_stats().hello_no_room, 1);
        lst.step(ms(1_100));
        let third = join(&mut lst, &mut callers);
        assert_eq!(lst.eng.pop_expired(), Some(s0));
        lst.step(ms(1_100));
        let fourth = join(&mut lst, &mut callers);
        assert_eq!(lst.eng.pop_expired(), Some(s1));
        // Full of real ones now.
        lst.step(ms(5_000));
        silent[2].hello(to);
        lst.take_in();
        assert_eq!(silent[2].answer(), None);
        for id in [first[0], first[1], third, fourth] {
            assert!(lst.eng.is_connected(id));
        }
        let st = lst.eng.io_stats();
        assert_eq!((st.sessions_accepted, st.sessions_evicted), (4, 2));
        // The application makes room.
        assert!(lst.eng.remove_session(first[0]));
        silent[2].hello(to);
        lst.accepted();
        assert_eq!(lst.eng.io_stats().sessions_accepted, 4);
    });
}

/// The answers that wait at `sock`: the caller's id and the listener's.
fn answers(sock: &UdpSocket) -> Vec<(u32, u32)> {
    let mut buf = [0u8; 2048];
    let mut all = Vec::new();
    while let Ok(n) = sock.recv(&mut buf) {
        let h = CommonHeader::decode(&buf[..n]).unwrap();
        if h.pkt_type == PacketType::Handshake {
            let body = HandshakePayload::decode(&buf[COMMON_HDR_LEN..n]).unwrap();
            all.push((h.conn_id, body.peer_conn_id));
        }
    }
    all
}

/// Callers of earlier releases send their path probe once. Those whose probe
/// was lost say nothing more, think they are connected and never ask again:
/// they are there when the stream begins, after any time, and however many
/// others have said hello since.
#[test]
fn callers_whose_only_probe_was_lost_are_served() {
    on_each_backend(|config| {
        for (callers, wait) in [(3u32, Duration::from_secs(4 * 3_600)), (2_500, ms(0))] {
            let mut lst = Node::listener(&config(AdmissionLimits::default()));
            let to = lst.eng.local_addr();
            let sock = socket();
            let mut ids = Vec::new();
            let mut own = 0;
            // Two milliseconds apart: over a thousand are silent at a time.
            while own < callers {
                own += 1;
                Raw::on(&sock, own).hello(to);
                let start = Instant::now();
                loop {
                    lst.step(ms(2));
                    let new = answers(&sock);
                    ids.extend(new.iter().map(|a| a.1));
                    if new.iter().any(|a| a.0 == own) {
                        break;
                    }
                    assert!(start.elapsed() < Duration::from_secs(10), "caller {own}");
                    if lst.eng.io_stats().hello_no_room != 0 {
                        // As a caller does after 50 ms.
                        Raw::on(&sock, own).hello(to);
                    }
                }
            }
            let minute = Duration::from_secs(60);
            for _ in 0..wait.as_secs() / 60 {
                lst.step(minute);
            }
            ids.sort_unstable();
            ids.dedup();
            assert!(ids.len() >= callers as usize);
            let there = |lst: &Node| ids.iter().filter(|&&i| lst.eng.is_connected(i)).count();
            assert_eq!(there(&lst), ids.len(), "of {callers} after {wait:?}");
            assert_eq!(lst.eng.pop_expired(), None);
            // The stream begins: it is on its way to each of them.
            for chunk in ids.chunks(50) {
                for &id in chunk {
                    let sent = lst.eng.send_unit(lst.now, id, 1, 0, 1, Priority::Ref, b"media");
                    assert!(sent.is_some());
                }
                lst.step(ms(1));
                lst.step(ms(1));
            }
            let sent = ids.iter().filter_map(|&i| lst.eng.stats(i));
            assert_eq!(sent.filter(|s| s.wire_sent > 0).count(), ids.len());
        }
    });
}

/// With a stream under way everybody is sent media at once, and a caller that
/// says nothing to that for a second is not kept when others want in.
#[test]
fn a_stream_under_way_is_not_sent_to_ever_more_silent_sessions() {
    on_each_backend(|config| {
        let mut l = AdmissionLimits::default();
        l.max_unproven = 8;
        let mut lst = Node::listener(&config(l));
        let to = lst.eng.local_addr();
        let sock = socket();
        let mut most = 0;
        for own in 1..=100 {
            Raw::on(&sock, own).hello(to);
            for _ in 0..4 {
                std::thread::sleep(Duration::from_micros(200));
                while let Some(id) = lst.eng.pop_accepted() {
                    let _ = lst.eng.send_unit(lst.now, id, 1, 0, 1, Priority::Ref, b"media");
                }
                lst.step(ms(50));
            }
            most = most.max(lst.eng.io_stats().sessions_accepted);
        }
        let st = lst.eng.io_stats();
        println!("{most} sessions at most, {} evicted", st.sessions_evicted);
        assert!(most <= 8, "{most} sessions");
        assert!(st.sessions_evicted > 50);
    });
}

/// Hellos with false addresses get a quarter of the table and no more, and
/// the callers that have been heard keep theirs.
#[test]
fn hellos_nobody_stands_behind_get_a_part_of_the_table() {
    on_each_backend(|config| {
        let mut l = AdmissionLimits::default();
        (l.max_sessions, l.max_unproven) = (64, 4);
        let mut lst = Node::listener(&config(l));
        let to = lst.eng.local_addr();
        let honest: Vec<_> = (0..40)
            .map(|own| {
                let raw = Raw::new(own + 1);
                raw.hello(to);
                let id = lst.until("answered", |_| raw.answer());
                raw.probe(to, id);
                lst.take_in();
                id
            })
            .collect();
        let sock = socket();
        for own in 1..=150 {
            Raw::on(&sock, own).hello(to);
            lst.take_in();
            lst.step(ms(300));
        }
        let st = lst.eng.io_stats();
        assert_eq!((st.sessions_accepted, st.sessions_unproven), (56, 16));
        assert!(st.sessions_evicted > 100, "{}", st.sessions_evicted);
        assert!(honest.iter().all(|&i| lst.eng.is_connected(i)));
    });
}

/// A listener at the first address and sockets at others: Linux has all of
/// 127/8, other systems one address.
fn socket_at(last: u8) -> UdpSocket {
    let ip = if cfg!(target_os = "linux") { last } else { 1 };
    let s = UdpSocket::bind(SocketAddr::from(([127, 0, 0, ip], 0))).unwrap();
    s.set_nonblocking(true).unwrap();
    s
}

/// One stranger who fills the table, however fast and with however many
/// sessions, takes the places of no others: neither of those who came before
/// and wait for a stream, nor of those who come while he does it.
#[test]
fn a_stranger_who_fills_the_table_pushes_out_only_himself() {
    on_each_backend(|config| {
        // From one socket; and from a hundred, where the others are at
        // addresses of their own.
        let sockets = if cfg!(target_os = "linux") { vec![1, 100] } else { vec![1] };
        for sockets in sockets {
            let mut l = AdmissionLimits::default();
            l.max_sessions = 64;
            let mut lst = Node::listener(&config(l));
            let to = lst.eng.local_addr();
            let join = |lst: &mut Node, sock: &UdpSocket, own: u32| {
                let raw = Raw::on(sock, own);
                raw.hello(to);
                let start = Instant::now();
                loop {
                    lst.step(ms(30));
                    std::thread::sleep(Duration::from_micros(20));
                    if let Some(a) = answers(sock).iter().find(|a| a.0 == own) {
                        raw.probe(to, a.1);
                        lst.step(ms(1));
                        return a.1;
                    }
                    assert!(start.elapsed() < Duration::from_secs(5), "{own} is not let in");
                }
            };
            let mut honest = Vec::new();
            let mut crowd: Vec<u32> = Vec::new();
            for n in 0..8 {
                honest.push(join(&mut lst, &socket_at(10 + n), 1));
            }
            let his: Vec<_> = (0..sockets).map(|_| socket_at(2)).collect();
            for own in 1..=600u32 {
                crowd.push(join(&mut lst, &his[own as usize % sockets], own));
                if own % 100 == 0 {
                    honest.push(join(&mut lst, &socket_at(100 + (own / 100) as u8), 1));
                }
            }
            // The last probe may still be on its way.
            lst.take_in();
            let there = |ids: &[u32]| ids.iter().filter(|&&i| lst.eng.is_connected(i)).count();
            let st = lst.eng.io_stats();
            println!("{sockets} sockets: {} of the others, {} of his", there(&honest), there(&crowd));
            assert_eq!(there(&honest), 14, "of those who waited");
            assert_eq!((st.sessions_accepted, st.sessions_unproven), (64, 0));
        }
    });
}

/// Nor does it help him to go through with the key exchange and send
/// something: that keeps the places he has, and gets him no more of others.
#[test]
#[cfg(target_os = "linux")]
fn a_stranger_who_proves_himself_takes_no_places_from_others() {
    on_each_backend(|config| {
        let mut l = AdmissionLimits::default();
        l.max_sessions = 16;
        let mut lst = Node::listener(&config(l));
        let to = lst.eng.local_addr();
        let mut honest = Vec::new();
        for n in 0..6 {
            let sock = socket_at(10 + n);
            let raw = Raw::on(&sock, 1);
            raw.hello(to);
            let id = lst.until("answered", |_| raw.answer());
            raw.probe(to, id);
            lst.take_in();
            honest.push(id);
        }
        lst.step(ms(5_000));
        let mut his = Node::caller(&config(AdmissionLimits::default()));
        let mut connected = 0;
        for _ in 0..30 {
            let c = his.eng.connect(his.now, to, cfg());
            let _ = his.eng.send_unit(his.now, c, 1, 0, 1, Priority::Ref, b"media");
            for _ in 0..300 {
                his.step(Duration::from_micros(200));
                lst.step(Duration::from_micros(200));
                std::thread::sleep(Duration::from_micros(20));
            }
            connected += u32::from(his.eng.is_connected(c));
            his.eng.remove_session(c);
            lst.step(ms(2_000));
        }
        assert_eq!(connected, 10);
        assert!(honest.iter().all(|&i| lst.eng.is_connected(i)));
        // Somebody else still gets in, for the oldest of those who wait.
        let sock = socket_at(30);
        let raw = Raw::on(&sock, 1);
        raw.hello(to);
        lst.until("answered", |_| raw.answer());
        assert_eq!(honest.iter().filter(|&&i| lst.eng.is_connected(i)).count(), 5);
        assert!(!lst.eng.is_connected(honest[0]));
    });
}

/// `set_accepting(false)`: new callers wait, those there already stay.
#[test]
fn a_listener_can_stop_accepting_and_resume() {
    on_each_backend(|config| {
        let mut lst = Node::listener(&config(AdmissionLimits::default()));
        let to = lst.eng.local_addr();
        let first = Raw::new(1);
        first.hello(to);
        let id = lst.accepted();
        lst.eng.set_accepting(false);
        let mut caller = Node::caller(&config(AdmissionLimits::default()));
        let c = caller.eng.connect(caller.now, to, cfg());
        for _ in 0..300 {
            lst.step(ms(1));
            caller.step(ms(1));
            std::thread::sleep(Duration::from_micros(50));
        }
        assert!(!caller.eng.is_connected(c));
        assert_eq!(lst.eng.pop_accepted(), None);
        assert!(lst.eng.io_stats().hello_no_room >= 2);
        // Its ServerHello was lost: it still gets it again.
        first.answer();
        first.hello(to);
        assert_eq!(lst.until("answered again", |_| first.answer()), id);
        lst.eng.set_accepting(true);
        lst.until("the caller connects", |_| {
            caller.step(Duration::from_micros(500));
            caller.eng.is_connected(c).then_some(())
        });
    });
}

/// `set_report_unproven(false)`: the application hears of a caller when it
/// has been heard from, and never of one that has not.
#[test]
fn an_application_can_hear_of_proven_callers_only() {
    on_each_backend(|config| {
        let mut l = AdmissionLimits::default();
        l.unproven_timeout = ms(200);
        let mut lst = Node::listener(&config(l));
        lst.eng.set_report_unproven(false);
        let to = lst.eng.local_addr();
        let (ghost, real) = (Raw::new(1), Raw::new(2));
        ghost.hello(to);
        real.hello(to);
        let id = lst.until("answered", |_| real.answer());
        lst.take_in();
        assert_eq!(lst.eng.pop_accepted(), None);
        real.probe(to, id);
        assert_eq!(lst.accepted(), id);
        for _ in 0..60 {
            lst.step(ms(100));
        }
        assert_eq!(lst.eng.io_stats().sessions_unproven, 1);
        assert_eq!(lst.eng.pop_accepted(), None);
        assert_eq!(lst.eng.pop_expired(), None, "nobody was told of the ghost");
        assert!(lst.eng.is_connected(id));
        // A real caller on the engine is reported without media.
        let mut caller = Node::caller(&config(AdmissionLimits::default()));
        caller.eng.connect(caller.now, to, cfg());
        lst.until("a caller that only listens", |e| {
            caller.step(Duration::from_micros(100));
            e.pop_accepted()
        });
    });
}

/// What a probe proves is that its sender reads what is sent to its address.
/// The session does not believe every round trip a probe claims, and that is
/// another matter: the caller has been heard from either way.
#[test]
fn a_probe_is_heard_whatever_round_trip_it_claims() {
    on_each_backend(|config| {
        for claim in [0, 7, 49, 50, 900_000, 9_999_999, 10_000_000, u32::MAX] {
            let mut lst = Node::listener(&config(AdmissionLimits::default()));
            lst.eng.set_report_unproven(false);
            let to = lst.eng.local_addr();
            let raw = Raw::new(1);
            raw.hello(to);
            let id = lst.until("answered", |_| raw.answer());
            raw.probe_claiming(to, id, claim);
            assert_eq!(lst.accepted(), id, "{claim} us");
            assert_eq!(lst.eng.io_stats().sessions_unproven, 0);
            let believed = lst.eng.stats(id).unwrap().srtt_us;
            assert!(believed <= 4 * cfg().latency_us as u32, "{believed} us");
        }
    });
}

/// The probe that shows a listener that its caller is there can be lost: a
/// caller with nothing else to say repeats it, twice, and no more than that.
#[test]
fn a_lost_probe_is_sent_again() {
    on_each_backend(|config| {
        let mut lst = Node::listener(&config(AdmissionLimits::default()));
        lst.eng.set_report_unproven(false);
        let to = lst.eng.local_addr();
        let path = socket();
        let mut caller = Node::caller(&config(AdmissionLimits::default()));
        let from = caller.eng.local_addr();
        let c = caller.eng.connect(caller.now, path.local_addr().unwrap(), cfg());
        let mut probes = Vec::new();
        let mut reported = None;
        let mut connected = None;
        for t in 0..3_000u32 {
            let mut buf = [0u8; 2048];
            while let Ok((n, src)) = path.recv_from(&mut buf) {
                let h = CommonHeader::decode(&buf[..n]).unwrap();
                if h.pkt_type == PacketType::PathProbe && src == from {
                    probes.push(t);
                    if probes.len() == 1 {
                        continue;
                    }
                }
                path.send_to(&buf[..n], if src == from { to } else { from }).unwrap();
            }
            lst.step(ms(1));
            caller.step(ms(1));
            std::thread::sleep(Duration::from_micros(30));
            if caller.eng.is_connected(c) {
                connected.get_or_insert(t);
            }
            if lst.eng.pop_accepted().is_some() {
                reported = Some(t);
            }
        }
        println!("connected at {connected:?} ms, probes {probes:?}, reported {reported:?}");
        assert_eq!(probes.len(), 3);
        let reported = reported.expect("never heard of");
        assert!(reported - connected.unwrap() < 400, "{reported}");
    });
}

/// The latency limit, on both sides; an engine configured with a longer
/// latency of its own takes that much.
#[test]
fn the_latency_limit_follows_the_configuration() {
    on_each_backend(|config| {
        let mut l = AdmissionLimits::default();
        l.max_latency = ms(500);
        let try_with = |template_ms: u64, asked_ms: u64| {
            let mut lst = Node::listener(&config(l));
            lst.eng.set_listen_config(SessionConfig {
                latency_us: template_ms * 1_000,
                ..cfg()
            });
            let raw = Raw::new(1);
            raw.hello_with(lst.eng.local_addr(), asked_ms as u32 * 1_000);
            lst.take_in();
            let id = lst.eng.pop_accepted();
            assert_eq!(lst.eng.io_stats().hello_refused, u64::from(id.is_none()));
            id.and_then(|id| lst.eng.latency_us(id))
        };
        assert_eq!(try_with(120, 500), Some(500_000));
        assert_eq!(try_with(120, 501), None);
        assert_eq!(try_with(2_000, 1_500), Some(2_000_000));
        assert_eq!(try_with(2_000, 2_001), None);
    });
}

/// `peer_timeout` of `Duration::MAX`: media goes on to a peer that stopped
/// answering, as it always did.
#[test]
fn the_peer_timeout_can_be_switched_off() {
    on_each_backend(|config| {
        for (limit, stays) in [(Duration::MAX, true), (Duration::from_secs(10), false)] {
            let mut l = AdmissionLimits::default();
            l.peer_timeout = limit;
            let mut lst = Node::listener(&config(l));
            let mut viewer = Node::caller(&config(AdmissionLimits::default()));
            viewer.eng.connect(viewer.now, lst.eng.local_addr(), cfg());
            let id = lst.until("accepted", |e| {
                viewer.step(Duration::from_micros(100));
                e.pop_accepted()
            });
            let mut f = 0;
            let mut got = 0;
            for _ in 0..200 {
                f += 1;
                let _ = lst.eng.send_unit(lst.now, id, f, 0, 1, Priority::Ref, &[1; 500]);
                lst.step(ms(1));
                std::thread::sleep(Duration::from_micros(50));
                viewer.step(ms(1));
                let now = viewer.now;
                while viewer.eng.recv_any_with(now, |_, _, _| ()).is_some() {
                    got += 1;
                }
            }
            // (The last 120 ms are still being held for their latency.)
            assert!(got > 50, "{got}");
            for _ in 0..3_000 {
                f += 1;
                let _ = lst.eng.send_unit(lst.now, id, f, 0, 1, Priority::Ref, &[1; 500]);
                lst.step(ms(100));
            }
            assert_eq!(lst.eng.is_connected(id), stays);
        }
    });
}

/// Every engine of a `ShardGroup` applies the limits to the sessions it
/// owns, with and without a handshake worker, and wherever the hello and
/// the first datagram arrive.
#[test]
#[cfg(unix)]
fn shards_and_the_handshake_worker_apply_the_limits() {
    on_each_backend(|config| {
        for worker in [false, true] {
            let mut l = AdmissionLimits::default();
            l.max_unproven = 8;
            l.unproven_timeout = ms(300);
            const SHARDS: usize = 4;
            let group = ShardGroup::bind(any(), SHARDS, &config(l)).unwrap();
            let to = group.local_addr();
            let pool = worker.then(|| HandshakeWorker::spawn(1, 64).unwrap());
            let mut wakers = Vec::new();
            let mut nodes: Vec<Node> = (0..SHARDS)
                .map(|i| {
                    let poll = Poll::new().unwrap();
                    let waker = Arc::new(Waker::new(poll.registry(), Token(1)).unwrap());
                    let mut eng = group
                        .engine(i, poll.registry(), Token(0), Arc::clone(&waker))
                        .unwrap();
                    eng.set_listen_config(cfg());
                    if let Some(pool) = &pool {
                        eng.set_handshake_worker(pool, Arc::clone(&waker));
                    }
                    wakers.push(waker);
                    Node {
                        poll,
                        eng,
                        now: Instant::now(),
                    }
                })
                .collect();
            // Hellos from many addresses: they spread over the shards.
            let ghosts: Vec<Raw> = (1..=100).map(Raw::new).collect();
            for chunk in ghosts.chunks(10) {
                for g in chunk {
                    g.hello(to);
                }
                for _ in 0..10 {
                    nodes.iter_mut().for_each(|n| n.step(Duration::from_micros(500)));
                    std::thread::sleep(Duration::from_micros(500));
                }
            }
            let total = |nodes: &[Node]| -> u64 {
                nodes.iter().map(|n| n.eng.io_stats().sessions_accepted).sum()
            };
            // The worker answers in its own time, on a busy machine long
            // after the last hello was read.
            let t = Instant::now();
            while total(&nodes) < 12 && t.elapsed() < Duration::from_secs(10) {
                nodes.iter_mut().for_each(|n| n.step(Duration::from_micros(500)));
                std::thread::sleep(Duration::from_micros(500));
            }
            for n in &nodes {
                let st = n.eng.io_stats();
                assert!(st.sessions_accepted <= 8, "{} on a shard", st.sessions_accepted);
            }
            let at_once = total(&nodes);
            assert!((12..=32).contains(&at_once), "{at_once} at once");
            // Media nobody answers makes them go, and a real caller on any
            // shard stays. One without any media would rightly stay as well,
            // so the worker must not answer another of these hellos from
            // here on: attached again, it has a new inbox, and what it still
            // works on goes to the old one.
            if let Some(pool) = &pool {
                for (n, waker) in nodes.iter_mut().zip(wakers) {
                    n.eng.set_handshake_worker(pool, waker);
                }
            }
            let mut callers = Node::caller(&config(AdmissionLimits::default()));
            let mut ids = Vec::new();
            for _ in 0..40 {
                for n in &mut nodes {
                    // Also those whose answer was waiting for its turn.
                    while let Some(id) = n.eng.pop_accepted() {
                        let sent = n.eng.send_unit(n.now, id, 1, 0, 1, Priority::Ref, b"media");
                        assert!(sent.is_some());
                    }
                    n.step(ms(100));
                }
            }
            assert_eq!(total(&nodes), 0, "worker {worker}");
            for n in &mut nodes {
                while n.eng.pop_expired().is_some() {}
            }
            for _ in 0..12 {
                ids.push(callers.eng.connect(callers.now, to, cfg()));
                let t = Instant::now();
                while !callers.eng.is_connected(*ids.last().unwrap()) {
                    assert!(t.elapsed() < Duration::from_secs(10));
                    callers.step(Duration::from_micros(200));
                    nodes.iter_mut().for_each(|n| n.step(Duration::from_micros(200)));
                    std::thread::sleep(Duration::from_micros(100));
                }
            }
            for _ in 0..100 {
                callers.step(ms(1));
                nodes.iter_mut().for_each(|n| n.step(ms(1)));
                std::thread::sleep(Duration::from_micros(100));
            }
            // A minute without a word.
            for _ in 0..600 {
                callers.step(ms(100));
                nodes.iter_mut().for_each(|n| n.step(ms(100)));
            }
            assert_eq!(total(&nodes), 12, "worker {worker}");
            let used = nodes
                .iter()
                .filter(|n| n.eng.io_stats().sessions_accepted != 0)
                .count();
            assert!(used >= 2, "all on {used} shard");
            for n in &nodes {
                assert_eq!(n.eng.io_stats().sessions_unproven, 0);
                let _ = &n.poll;
            }
        }
    });
}
