//! What a forged or replayed handshake datagram may do to an engine: to a
//! caller (a ServerHello it did not ask for) and to a listener (a hello
//! whose sender never proves that it can hear the answer).
//!
//! Everything here uses only API that exists since the first release, so
//! the same file runs on older revisions. Tests of the limits' own
//! configuration are in `admission_limits.rs`.

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use wavey_rt_core::wire::{
    CommonHeader, HandshakeKind, HandshakePayload, PacketType, COMMON_HDR_LEN,
    HANDSHAKE_PAYLOAD_LEN,
};
use wavey_rt_core::{
    HybridKeypair, Priority, SessionConfig, SessionCrypto, MLKEM768_CT_LEN, MLKEM768_EK_LEN,
};
use wavey_rt_mio::{Engine, Poll, Token};

const HELLO: usize = COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN;
const PQC_CLIENT_HELLO: usize = HELLO + MLKEM768_EK_LEN;

fn any() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn engine(poll: &Poll, token: usize) -> Engine {
    Engine::bind(poll.registry(), Token(token), any(), false).unwrap()
}

fn socket() -> UdpSocket {
    let s = UdpSocket::bind(any()).unwrap();
    s.set_nonblocking(true).unwrap();
    s
}

/// Sessions with a small ring: some tests hold thousands of them.
fn cfg() -> SessionConfig {
    SessionConfig {
        ring_slots: 1_024,
        ..SessionConfig::default()
    }
}

/// The two ends of a pre-shared-key pairing: caller, listener.
fn keyed() -> (SessionConfig, SessionConfig) {
    let (a, b) = ([0x11u8; 32], [0x22u8; 32]);
    let side = |tx, rx| SessionConfig {
        crypto: Some(SessionCrypto::from_keys(tx, rx)),
        ..cfg()
    };
    (side(a, b), side(b, a))
}

fn pqc_body(cfg: &SessionConfig, pubkey: [u8; 32], own_id: u32) -> HandshakePayload {
    let mut cookie = [0u8; 32];
    cookie[0] = cfg.delivery_mode.wire_tag();
    HandshakePayload {
        pubkey,
        cookie,
        latency_us: cfg.latency_us as u32,
        max_payload: cfg.max_payload as u16,
        fec_enabled: true,
        encrypted: true,
        peer_conn_id: own_id,
    }
}

/// The body of the hello without a key exchange, unencrypted.
fn clear_body(cfg: &SessionConfig, own_id: u32) -> HandshakePayload {
    let mut b = pqc_body(cfg, [0; 32], own_id);
    b.cookie = [0; 32];
    b.pubkey[0] = cfg.delivery_mode.wire_tag();
    b.encrypted = false;
    b
}

fn hello(kind: HandshakeKind, conn_id: u32, ts: u32, body: &HandshakePayload, tail: &[u8]) -> Vec<u8> {
    let mut d = vec![0u8; HELLO];
    CommonHeader {
        pkt_type: PacketType::Handshake,
        flags: kind as u8,
        path_id: 0,
        payload_len: (HANDSHAKE_PAYLOAD_LEN + tail.len()) as u16,
        conn_id,
        seq: 0,
        timestamp_us: ts,
    }
    .encode(&mut d);
    body.encode(&mut d[COMMON_HDR_LEN..]);
    d.extend_from_slice(tail);
    d
}

/// A post-quantum ClientHello of a caller that picked `own_id`.
fn client_hello(cfg: &SessionConfig, kp: &HybridKeypair, own_id: u32) -> Vec<u8> {
    let body = pqc_body(cfg, kp.x25519_public_bytes(), own_id);
    hello(HandshakeKind::ClientHello, 0, 0, &body, &kp.mlkem_ek_bytes())
}

/// `(timestamp, caller's connection id)` of a ClientHello.
fn parse_client_hello(d: &[u8]) -> Option<(u32, u32)> {
    let h = CommonHeader::decode(d)?;
    if h.pkt_type != PacketType::Handshake || h.flags != HandshakeKind::ClientHello as u8 {
        return None;
    }
    let body = HandshakePayload::decode(&d[COMMON_HDR_LEN..])?;
    Some((h.timestamp_us, body.peer_conn_id))
}

fn is_server_hello(d: &[u8]) -> bool {
    CommonHeader::decode(d).is_some_and(|h| {
        h.pkt_type == PacketType::Handshake && h.flags == HandshakeKind::ServerHello as u8
    })
}

/// Reads what is waiting: `(datagrams, bytes)`.
fn drain(s: &UdpSocket) -> (usize, usize) {
    let mut buf = [0u8; 2048];
    let mut sum = (0, 0);
    while let Ok(n) = s.recv(&mut buf) {
        sum = (sum.0 + 1, sum.1 + n);
    }
    sum
}

/// An engine driven on a clock of the test's own, so that minutes pass in
/// no time.
struct Clock(Instant);

impl Clock {
    fn new() -> Self {
        Self(Instant::now())
    }

    fn step(&mut self, eng: &mut Engine, by: Duration) {
        self.0 += by;
        eng.service(self.0).unwrap();
    }
}

// ---------------------------------------------------------------------------
// The caller
// ---------------------------------------------------------------------------

/// Something on the path between a caller and a listener that sees every
/// datagram and can add its own under the listener's address, but cannot
/// hold any back.
struct Observer {
    sock: UdpSocket,
    listener: SocketAddr,
    caller: SocketAddr,
    cfg: SessionConfig,
    /// Forged answers sent ahead of the genuine one, and after it, each
    /// time a hello passes.
    before: usize,
    after: usize,
    hello: Option<(u32, u32)>,
    forged: u64,
    /// How many different ones there are.
    distinct: u64,
    /// Added to the timestamp the forged answers return.
    echo_off: u32,
    client_hellos: Vec<usize>,
    /// The listener's ServerHellos do not arrive (lost) while this is true.
    lose_answers: bool,
    /// Copies of each hello, with the keys in them changed, that reach the
    /// listener one turn before it.
    changed_hellos: usize,
    second: Vec<Vec<u8>>,
}

impl Observer {
    fn new(cfg: &SessionConfig, listener: SocketAddr) -> Self {
        Self {
            sock: socket(),
            listener,
            caller: any(),
            cfg: cfg.clone(),
            before: 0,
            after: 0,
            hello: None,
            forged: 0,
            distinct: u64::MAX,
            echo_off: 0,
            client_hellos: Vec::new(),
            lose_answers: false,
            changed_hellos: 0,
            second: Vec::new(),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.sock.local_addr().unwrap()
    }

    /// A ServerHello that is right in every field anybody can see: a real
    /// X25519 key, a ciphertext of the right length, the hello's own
    /// timestamp and connection id. Every one is different.
    fn well_formed(&mut self) -> Vec<u8> {
        let (ts, id) = self.hello.expect("a hello has passed");
        let k = 1 + self.forged % self.distinct;
        self.forged += 1;
        let mut ct = [7u8; MLKEM768_CT_LEN];
        ct[..8].copy_from_slice(&k.to_le_bytes());
        let mut key = [9u8; 32];
        key[..8].copy_from_slice(&k.to_le_bytes());
        let body = pqc_body(&self.cfg, key, 0x0099_0000 + k as u32);
        let ts = ts.wrapping_add(self.echo_off);
        hello(HandshakeKind::ServerHello, id, ts, &body, &ct)
    }

    fn inject(&mut self, n: usize) {
        for _ in 0..n {
            let d = self.well_formed();
            self.sock.send_to(&d, self.caller).unwrap();
        }
    }

    fn pump(&mut self) {
        let mut buf = [0u8; 2048];
        for d in self.second.drain(..) {
            self.sock.send_to(&d, self.listener).unwrap();
        }
        while let Ok((n, from)) = self.sock.recv_from(&mut buf) {
            if from == self.listener {
                let answer = is_server_hello(&buf[..n]);
                if answer && self.lose_answers {
                    continue;
                }
                if answer {
                    self.inject(self.before);
                }
                self.sock.send_to(&buf[..n], self.caller).unwrap();
                if answer {
                    self.inject(self.after);
                }
            } else {
                self.caller = from;
                if let Some(seen) = parse_client_hello(&buf[..n]) {
                    self.hello = Some(seen);
                    self.client_hellos.push(n);
                    for k in 0..self.changed_hellos {
                        // One bit of the X25519 key, of the ML-KEM key's
                        // first part, of its seed.
                        let at = [COMMON_HDR_LEN, HELLO + 5, n - 1][k % 3];
                        let mut d = buf[..n].to_vec();
                        d[at] ^= 1 << (k / 3 % 8);
                        self.sock.send_to(&d, self.listener).unwrap();
                    }
                    if self.changed_hellos != 0 {
                        self.second.push(buf[..n].to_vec());
                        continue;
                    }
                }
                self.sock.send_to(&buf[..n], self.listener).unwrap();
            }
        }
    }
}

struct Joined {
    _poll: Poll,
    caller: Engine,
    listener: Engine,
    net: Observer,
    id: u32,
    peer: Option<u32>,
}

impl Joined {
    fn new() -> Self {
        let poll = Poll::new().unwrap();
        let (mut caller, mut listener) = (engine(&poll, 0), engine(&poll, 1));
        listener.set_listen_config(cfg());
        let net = Observer::new(&cfg(), listener.local_addr());
        let id = caller.connect(Instant::now(), net.addr(), cfg());
        Self {
            _poll: poll,
            caller,
            listener,
            net,
            id,
            peer: None,
        }
    }

    fn turn(&mut self) {
        self.net.pump();
        self.listener.service(Instant::now()).unwrap();
        self.peer = self.peer.or_else(|| self.listener.pop_accepted());
        self.net.pump();
        self.caller.service(Instant::now()).unwrap();
        std::thread::sleep(Duration::from_micros(300));
    }

    /// Runs until `done` or five seconds have passed; how long it took.
    fn until(&mut self, mut done: impl FnMut(&mut Self) -> bool) -> Option<Duration> {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            self.turn();
            if done(self) {
                return Some(t.elapsed());
            }
        }
        None
    }

    /// The caller sends a unit every millisecond until the listener has
    /// delivered one, then the listener sends until the caller has.
    fn media_passes_both_ways(&mut self, listener_first: bool) -> [Option<Duration>; 2] {
        let mut out = [None; 2];
        let order = if listener_first { [1, 0] } else { [0, 1] };
        for way in order {
            let mut f = 0;
            out[way] = self.until(|j| {
                f += 1;
                let now = Instant::now();
                let (from, to, id) = if way == 0 {
                    (&mut j.caller, &mut j.listener, Some(j.id))
                } else {
                    (&mut j.listener, &mut j.caller, j.peer)
                };
                if let Some(id) = id {
                    let _ = from.send_unit(now, id, f, 0, 1, Priority::Ref, &[way as u8; 300]);
                }
                let mut got = false;
                while to
                    .recv_any_with(now, |_, _, d| got |= d == [way as u8; 300])
                    .is_some()
                {}
                got
            });
        }
        out
    }
}

/// An answer whose key exchange fails must leave the caller as it was: it
/// goes on offering the same key exchange, and the genuine answer connects
/// it. (It used to lose its key pair, retry without encryption, ignore the
/// genuine answer for good and take a clear one.)
#[test]
fn a_failed_key_exchange_leaves_the_caller_asking() {
    let mut j = Joined::new();
    j.net.lose_answers = true;
    assert!(j.until(|j| j.net.hello.is_some()).is_some());
    let (_, id) = j.net.hello.unwrap();
    for round in 0..40u32 {
        // The all-zero X25519 key gives no shared secret. With the time
        // stamp of the caller's hello and without it.
        let ts = if round % 2 == 0 { j.net.hello.unwrap().0 } else { 0 };
        let zero = hello(
            HandshakeKind::ServerHello,
            id,
            ts,
            &pqc_body(&cfg(), [0; 32], 99),
            &[0; MLKEM768_CT_LEN],
        );
        j.net.sock.send_to(&zero, j.net.caller).unwrap();
        for _ in 0..10 {
            j.turn();
        }
        assert!(!j.caller.is_connected(j.id));
    }
    let hellos = j.net.client_hellos.clone();
    println!("retries: {hellos:?}");
    assert!(hellos.len() >= 3);
    assert!(
        hellos.iter().all(|&n| n == PQC_CLIENT_HELLO),
        "the caller gave up its key exchange: {hellos:?}"
    );
    j.net.lose_answers = false;
    let took = j.until(|j| j.caller.is_connected(j.id));
    assert!(took.is_some(), "the genuine answer was not taken");
    assert!(j.caller.is_encrypted(j.id));
    let media = j.media_passes_both_ways(false);
    assert!(media.iter().all(Option::is_some), "{media:?}");
}

/// A caller that offered a key exchange never takes a clear answer,
/// whatever came before it.
#[test]
fn a_clear_answer_to_a_key_exchange_is_never_taken() {
    let mut j = Joined::new();
    j.net.lose_answers = true;
    assert!(j.until(|j| j.net.hello.is_some()).is_some());
    let (_, id) = j.net.hello.unwrap();
    let secret = b"this frame was to be encrypted";
    let mut readable = 0;
    for round in 0..30 {
        let ts = j.net.hello.unwrap().0;
        if round % 3 == 0 {
            let zero = pqc_body(&cfg(), [0; 32], 99);
            let d = hello(HandshakeKind::ServerHello, id, ts, &zero, &[0; MLKEM768_CT_LEN]);
            j.net.sock.send_to(&d, j.net.caller).unwrap();
        }
        let clear = hello(HandshakeKind::ServerHello, id, ts, &clear_body(&cfg(), 99), &[]);
        j.net.sock.send_to(&clear, j.net.caller).unwrap();
        j.caller.service(Instant::now()).unwrap();
        let _ = j
            .caller
            .send_frame(Instant::now(), j.id, round, Priority::Idr, secret);
        j.caller.service(Instant::now()).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let mut buf = [0u8; 2048];
        while let Ok(n) = j.net.sock.recv(&mut buf) {
            readable += usize::from(buf[..n].windows(secret.len()).any(|w| w == secret));
            if let Some(seen) = parse_client_hello(&buf[..n]) {
                j.net.hello = Some(seen);
            }
        }
        assert!(!j.caller.is_connected(j.id) || j.caller.is_encrypted(j.id));
    }
    assert_eq!(readable, 0, "media left in the clear");
    assert!(!j.caller.is_connected(j.id));
}

/// A well-formed forgery "succeeds": ML-KEM answers a wrong ciphertext with
/// a wrong secret, not an error, so nothing in the message itself tells it
/// from the listener's. It must not keep the listener's answer out,
/// wherever it falls and whichever side has something to send.
#[test]
fn a_forged_answer_does_not_keep_the_genuine_one_out() {
    const NEW: u64 = u64::MAX;
    for (before, after, distinct) in [
        (1, 0, NEW),
        (0, 1, NEW),
        (1, 1, NEW),
        (3, 0, NEW),
        (3, 3, NEW),
        (40, 40, NEW),
        // The same ones again each time, as the listener's comes again.
        (3, 3, 6),
        (40, 40, 80),
    ] {
        for listener_first in [false, true] {
            if distinct == 80 && !listener_first {
                // An uploader has to try them one after another, which can
                // take longer than this test's five seconds: see
                // `an_uploader_finds_the_genuine_answer_among_many`.
                continue;
            }
            let mut j = Joined::new();
            (j.net.before, j.net.after) = (before, after);
            j.net.distinct = distinct;
            assert!(j.until(|j| j.caller.is_connected(j.id)).is_some());
            assert!(j.caller.is_encrypted(j.id));
            let media = j.media_passes_both_ways(listener_first);
            println!(
                "{before} forged before, {after} after, listener first {listener_first}: \
                 up {:?}, down {:?}",
                media[0], media[1]
            );
            assert!(media.iter().all(Option::is_some), "{media:?}");
        }
    }
}

/// The other direction: copies of the hello with other keys in them, ahead of
/// it. The listener cannot tell which is the caller's, so each gets an answer
/// for its own keys, and the caller finds the one it can use.
#[test]
fn a_changed_hello_does_not_keep_the_genuine_one_out() {
    for copies in [1, 2, 3, 6] {
        for listener_first in [false, true] {
            let mut j = Joined::new();
            j.net.changed_hellos = copies;
            let (mut ids, mut got) = (Vec::new(), [None; 2]);
            let (t, mut f) = (Instant::now(), 0);
            let _ = j.until(|j| {
                f += 1;
                let now = Instant::now();
                ids.extend(j.peer.take());
                if !listener_first || got[1].is_some() {
                    j.caller.send_unit(now, j.id, f, 0, 1, Priority::Ref, &[0; 300]);
                }
                if listener_first || got[0].is_some() {
                    for &id in &ids {
                        j.listener.send_unit(now, id, f, 0, 1, Priority::Ref, &[1; 300]);
                    }
                }
                for (way, to) in [&mut j.listener, &mut j.caller].into_iter().enumerate() {
                    while let Some(d) = to.recv_any_with(now, |_, _, d| d.to_vec()) {
                        assert_eq!(d, [way as u8; 300]);
                        got[way].get_or_insert(t.elapsed());
                    }
                }
                got[0].is_some() && got[1].is_some()
            });
            println!(
                "{copies} changed copies, listener first {listener_first}: up {:?}, down {:?}",
                got[0], got[1]
            );
            assert!(got.iter().all(Option::is_some), "{copies}, {listener_first}: {got:?}");
            // Copies that come again are not new callers.
            assert!(ids.len() <= copies + 1, "{} sessions", ids.len());
        }
    }
}

/// An attacker that repeats the same eighty answers with every hello, in
/// the same order, gains nothing by it: the listener's has its turn after a
/// few hellos, wherever in the burst it falls. (Which answers were tried
/// used to be the same each time.)
#[test]
fn the_same_forged_answers_again_do_not_shut_the_genuine_one_out() {
    const FORGED: u64 = 80;
    let mut most = 0;
    for pair in 0..24u32 {
        let poll = Poll::new().unwrap();
        let (mut caller, mut listener) = (engine(&poll, 0), engine(&poll, 1));
        listener.set_listen_config(cfg());
        let mut net = Observer::new(&cfg(), listener.local_addr());
        let mut clock = Clock::new();
        let id = caller.connect(clock.0, net.addr(), cfg());
        let mut buf = [0u8; 2048];
        // What comes from `from`, once it has come.
        let mut next = |net: &Observer, eng: &mut Engine, clock: &mut Clock| -> Vec<u8> {
            let from = eng.local_addr();
            for _ in 0..5_000 {
                clock.step(eng, Duration::from_micros(10));
                while let Ok((n, at)) = net.sock.recv_from(&mut buf) {
                    if at == from {
                        return buf[..n].to_vec();
                    }
                }
                std::thread::sleep(Duration::from_micros(50));
            }
            panic!("nothing came");
        };
        let ch = next(&net, &mut caller, &mut clock);
        net.hello = parse_client_hello(&ch);
        net.caller = caller.local_addr();
        net.sock.send_to(&ch, net.listener).unwrap();
        let genuine = next(&net, &mut listener, &mut clock);
        assert!(is_server_hello(&genuine));
        let peer = listener.pop_accepted().expect("accepted");
        listener
            .send_unit(clock.0, peer, 1, 0, 1, Priority::Ref, &[4; 300])
            .expect("queued");
        let media = next(&net, &mut listener, &mut clock);

        net.distinct = FORGED;
        let at = (pair as usize * 7) % (FORGED as usize + 1);
        let mut bursts = 0;
        while caller.stats(id).unwrap().pkts_recv == 0 {
            bursts += 1;
            assert!(bursts <= 4, "the listener's answer, number {at}, was never tried");
            net.inject(at);
            net.sock.send_to(&genuine, net.caller).unwrap();
            net.inject(FORGED as usize - at);
            // The listener's media goes on meanwhile.
            for _ in 0..50 {
                std::thread::sleep(Duration::from_micros(100));
                clock.step(&mut caller, Duration::from_millis(2));
                net.sock.send_to(&media, net.caller).unwrap();
            }
            drain(&net.sock);
        }
        most = most.max(bursts);
    }
    println!("found after {most} bursts at most");
}

/// An uploader hears nothing from its listener until it sends under the
/// right keys, so it has to try the answers one after another. Those that
/// have failed are not tried again before the rest: with eighty forged ones
/// repeated around the genuine one it takes seconds, not a minute.
#[test]
fn an_uploader_finds_the_genuine_answer_among_many() {
    const PAIRS: u32 = 8;
    let limit = Duration::from_secs(5) * PAIRS;
    let mut sum = Duration::ZERO;
    for _ in 0..PAIRS {
        let mut j = Joined::new();
        (j.net.before, j.net.after, j.net.distinct) = (40, 40, 80);
        let start = Instant::now();
        let mut clock = Clock(start);
        let mut f = 0;
        while j
            .peer
            .and_then(|p| j.listener.stats(p))
            .is_none_or(|s| s.pkts_recv == 0)
        {
            f += 1;
            let _ = j
                .caller
                .send_unit(clock.0, j.id, f, 0, 1, Priority::Ref, &[5; 300]);
            clock.step(&mut j.caller, Duration::from_micros(500));
            std::thread::sleep(Duration::from_micros(50));
            j.net.pump();
            clock.step(&mut j.listener, Duration::from_micros(500));
            j.peer = j.peer.or_else(|| j.listener.pop_accepted());
            std::thread::sleep(Duration::from_micros(50));
            j.net.pump();
            let so_far = sum + (clock.0 - start);
            assert!(so_far <= limit, "{so_far:?} for {PAIRS} uploaders and not done");
        }
        sum += clock.0 - start;
    }
    println!("{PAIRS} uploaders took {:?} each on average", sum / PAIRS);
}

/// The same with the first genuine answers lost: only forgeries arrive, and
/// the caller believes it is connected. It must notice and ask again.
#[test]
fn a_caller_with_only_forged_answers_asks_again() {
    for listener_first in [false, true] {
        let mut j = Joined::new();
        j.net.lose_answers = true;
        assert!(j.until(|j| j.net.hello.is_some()).is_some());
        j.net.inject(1);
        for _ in 0..200 {
            j.turn();
        }
        j.net.lose_answers = false;
        let media = j.media_passes_both_ways(listener_first);
        println!("listener first {listener_first}: up {:?}, down {:?}", media[0], media[1]);
        assert!(media.iter().all(Option::is_some), "{media:?}");
    }
}

/// Off the path the attacker has to guess: a forged answer that does not
/// return the timestamp of one of the caller's hellos gives way at once to
/// one that does, with no further hello.
#[test]
fn an_answer_that_returns_no_timestamp_comes_second() {
    let mut j = Joined::new();
    j.net.before = 3;
    j.net.echo_off = 7_777_777;
    assert!(j.until(|j| j.caller.is_connected(j.id)).is_some());
    let media = j.media_passes_both_ways(false);
    println!("up {:?}, down {:?}", media[0], media[1]);
    assert!(media.iter().all(Option::is_some), "{media:?}");
    assert!(j.net.client_hellos.len() <= 2, "{:?}", j.net.client_hellos);
}

/// The caller's own answer of the first round trip is what it uses when
/// nobody interferes: connected and sending at once.
#[test]
fn an_undisturbed_handshake_needs_one_hello() {
    let mut j = Joined::new();
    assert!(j.until(|j| j.caller.is_connected(j.id)).is_some());
    let media = j.media_passes_both_ways(false);
    assert!(media.iter().all(Option::is_some));
    for _ in 0..400 {
        j.turn();
    }
    assert!(j.net.client_hellos.len() <= 2, "{:?}", j.net.client_hellos);
}

/// The latency in a ServerHello has a limit as well.
#[test]
fn a_server_hello_does_not_choose_any_latency() {
    let (caller_cfg, listener_cfg) = keyed();
    // The caller's peer holds the keys here: the limit is not about trust.
    let poll = Poll::new().unwrap();
    let mut caller = engine(&poll, 0);
    let mut listener = engine(&poll, 1);
    listener.set_listen_config(SessionConfig {
        latency_us: u32::MAX.into(),
        ..listener_cfg
    });
    let id = caller.connect(Instant::now(), listener.local_addr(), caller_cfg);
    for _ in 0..300 {
        listener.service(Instant::now()).unwrap();
        caller.service(Instant::now()).unwrap();
        std::thread::sleep(Duration::from_micros(300));
    }
    let latency = caller.latency_us(id).unwrap();
    assert!(latency <= 600_000_000, "the caller runs with {latency} us");
}

// ---------------------------------------------------------------------------
// The listener
// ---------------------------------------------------------------------------

/// One hello, sent with somebody else's address on it, and an application
/// that sends 16 Mbit/s to every session. `(bytes of the hello, bytes drawn
/// in each second)`.
fn bytes_drawn(listen: SessionConfig, ch: &[u8], seconds: u32) -> Vec<usize> {
    let poll = Poll::new().unwrap();
    let mut lst = engine(&poll, 0);
    lst.set_listen_config(listen);
    let victim = socket();
    victim.send_to(ch, lst.local_addr()).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let mut clock = Clock::new();
    let mut id = None;
    for _ in 0..50 {
        clock.step(&mut lst, Duration::from_micros(200));
        id = id.or_else(|| lst.pop_accepted());
    }
    let id = id.expect("the hello was accepted");
    let mut drawn = Vec::new();
    for second in 0..seconds {
        let mut bytes = 0;
        for k in 0..100 {
            let _ = lst.send_frame(clock.0, id, second * 100 + k, Priority::Ref, &[9; 20_000]);
            for _ in 0..10 {
                clock.step(&mut lst, Duration::from_millis(1));
            }
            bytes += drain(&victim).1;
        }
        drawn.push(bytes);
    }
    drawn
}

#[test]
fn one_hello_draws_a_bounded_amount_of_media() {
    let kp = HybridKeypair::generate();
    let pqc = client_hello(&cfg(), &kp, 42);
    // A pre-shared-key hello as anybody on the path can record and replay it.
    let (caller_cfg, listener_cfg) = keyed();
    let poll = Poll::new().unwrap();
    let mut caller = engine(&poll, 0);
    let trap = socket();
    caller.connect(Instant::now(), trap.local_addr().unwrap(), caller_cfg);
    std::thread::sleep(Duration::from_millis(10));
    let mut buf = [0u8; 2048];
    let n = trap.recv(&mut buf).unwrap();
    assert_eq!(n, HELLO);
    for (what, listen, ch) in [
        ("key exchange", cfg(), &pqc[..]),
        ("pre-shared key", listener_cfg, &buf[..n]),
    ] {
        let drawn = bytes_drawn(listen, ch, 40);
        let total: usize = drawn.iter().sum();
        println!(
            "{what}: a hello of {} bytes drew {total} bytes in 40 s ({:.0}x); by second {drawn:?}",
            ch.len(),
            total as f64 / ch.len() as f64
        );
        assert_eq!(drawn[11], 0, "{what}: still sending after 11 s of silence");
        assert_eq!(drawn[39], 0);
        assert!(total <= 2 << 20, "{what}: {total} bytes for one hello");
    }
}

/// Many hellos, each from an address of its own as far as the listener can
/// tell, do not multiply that without limit.
#[test]
fn many_hellos_share_what_they_may_draw() {
    const HELLOS: u32 = 400;
    let poll = Poll::new().unwrap();
    let mut lst = engine(&poll, 0);
    lst.set_listen_config(cfg());
    let victim = socket();
    let kp = HybridKeypair::generate();
    let mut clock = Clock::new();
    let mut ids = Vec::new();
    for own in 1..=HELLOS {
        victim
            .send_to(&client_hello(&cfg(), &kp, own), lst.local_addr())
            .unwrap();
        clock.step(&mut lst, Duration::from_micros(500));
        ids.extend(std::iter::from_fn(|| lst.pop_accepted()));
    }
    for _ in 0..200 {
        clock.step(&mut lst, Duration::from_millis(1));
        ids.extend(std::iter::from_fn(|| lst.pop_accepted()));
    }
    assert!(ids.len() >= HELLOS as usize / 2, "{} accepted", ids.len());
    drain(&victim);
    // What the engine sent: the victim's socket cannot hold it all.
    let sent = |lst: &Engine| -> u64 {
        ids.iter()
            .filter_map(|&id| lst.stats(id))
            .map(|s| s.wire_sent)
            .sum()
    };
    let mut most = 0;
    for f in 0..150u32 {
        for &id in &ids {
            let _ = lst.send_frame(clock.0, id, f, Priority::Ref, &[9; 20_000]);
        }
        for _ in 0..10 {
            clock.step(&mut lst, Duration::from_millis(1));
        }
        drain(&victim);
        most = most.max(sent(&lst));
    }
    let bytes = most * 1_300;
    println!("{HELLOS} hellos drew about {bytes} bytes");
    assert!(bytes <= 80 << 20, "{bytes} bytes for {HELLOS} hellos");
}

/// Sessions nobody ever claims go away again when a stream begins, and there
/// is a limit to how many new ones there can be at once. (How many in all is
/// `max_sessions`: until there is media for them they cannot be told from
/// callers whose only probe was lost.)
#[test]
fn hellos_do_not_create_sessions_without_limit() {
    const HELLOS: u32 = 3_000;
    let poll = Poll::new().unwrap();
    let mut lst = engine(&poll, 0);
    lst.set_listen_config(cfg());
    let atk = socket();
    let kp = HybridKeypair::generate();
    let mut clock = Clock::new();
    let mut ids = Vec::new();
    for own in 1..=HELLOS {
        atk.send_to(&client_hello(&cfg(), &kp, own), lst.local_addr())
            .unwrap();
        clock.step(&mut lst, Duration::from_micros(300));
        ids.extend(std::iter::from_fn(|| lst.pop_accepted()));
        drain(&atk);
    }
    let alive = |lst: &Engine| ids.iter().filter(|&&id| lst.is_connected(id)).count();
    let at_once = alive(&lst);
    for f in 0..6_000 {
        if f % 100 == 0 {
            for &id in ids.iter().filter(|_| f < 1_000) {
                let _ = lst.send_unit(clock.0, id, f, 0, 1, Priority::Ref, &[3; 700]);
            }
        }
        clock.step(&mut lst, Duration::from_millis(10));
    }
    let later = alive(&lst);
    println!("{HELLOS} hellos: {at_once} sessions at once, {later} after a minute of media");
    assert!(at_once <= 2_000, "{at_once} sessions");
    assert_eq!(later, 0, "sessions of hellos nobody stood behind");
}

/// A caller for tests on the clock: a real engine whose datagrams the test
/// carries, so that it decides when each arrives.
struct Pair {
    _poll: Poll,
    caller: Engine,
    listener: Engine,
    clock: Clock,
    id: u32,
    peer: u32,
}

impl Pair {
    fn new(caller_cfg: SessionConfig, listener_cfg: SessionConfig) -> Self {
        Self::with(caller_cfg, listener_cfg, false)
    }

    fn with(caller_cfg: SessionConfig, listener_cfg: SessionConfig, single: bool) -> Self {
        let poll = Poll::new().unwrap();
        let (mut caller, mut listener) = (engine(&poll, 0), engine(&poll, 1));
        if single {
            listener.set_single_listener(listener_cfg);
        } else {
            listener.set_listen_config(listener_cfg);
        }
        let mut clock = Clock::new();
        let id = caller.connect(clock.0, listener.local_addr(), caller_cfg);
        let mut peer = None;
        for _ in 0..2_000 {
            clock.step(&mut listener, Duration::from_micros(100));
            peer = peer.or_else(|| listener.pop_accepted());
            clock.step(&mut caller, Duration::from_micros(100));
            if peer.is_some() && caller.is_connected(id) {
                break;
            }
            std::thread::sleep(Duration::from_micros(20));
        }
        let mut p = Self {
            _poll: poll,
            caller,
            listener,
            clock,
            id,
            peer: peer.expect("accepted"),
        };
        p.run(20);
        p
    }

    /// `ms` milliseconds in which both ends are served.
    fn run(&mut self, ms: u32) {
        for _ in 0..ms {
            self.clock.step(&mut self.listener, Duration::from_micros(500));
            std::thread::sleep(Duration::from_micros(20));
            self.clock.step(&mut self.caller, Duration::from_micros(500));
            std::thread::sleep(Duration::from_micros(20));
        }
    }

    /// Time in which nothing happens but the engines' own timers.
    fn idle(&mut self, time: Duration) {
        let step = Duration::from_millis(250);
        for _ in 0..time.as_millis() / step.as_millis() {
            self.clock.step(&mut self.listener, step);
            self.caller.service(self.clock.0).unwrap();
        }
    }

    fn viewer_gets_a_unit(&mut self, f: u32) -> bool {
        self.listener
            .send_unit(self.clock.0, self.peer, f, 0, 1, Priority::Ref, &[3; 700])
            .expect("the session is there");
        for _ in 0..400 {
            self.run(1);
            if self.caller.recv_any_with(self.clock.0, |_, _, _| ()).is_some() {
                return true;
            }
        }
        false
    }
}

/// A connected viewer of a stream that says nothing for an hour, before its
/// first frame and between two, is still there when it goes on.
#[test]
fn an_established_session_outlives_a_quiet_link() {
    let (caller_cfg, listener_cfg) = keyed();
    for (what, caller_cfg, listener_cfg) in [
        ("key exchange", cfg(), cfg()),
        ("pre-shared key", caller_cfg, listener_cfg),
    ] {
        let mut p = Pair::new(caller_cfg, listener_cfg);
        p.idle(Duration::from_secs(3_600));
        assert!(p.listener.is_connected(p.peer), "{what}: gone before the first frame");
        assert!(p.viewer_gets_a_unit(1), "{what}: the first frame");
        p.idle(Duration::from_secs(3_600));
        assert!(p.listener.is_connected(p.peer), "{what}: gone between two frames");
        assert!(p.viewer_gets_a_unit(2), "{what}: the frame after the pause");
    }
}

/// The same for an uploader: the listener has nothing to send but feedback.
#[test]
fn a_quiet_uploader_stays() {
    let (caller_cfg, listener_cfg) = keyed();
    for (what, caller_cfg, listener_cfg) in [
        ("key exchange", cfg(), cfg()),
        ("pre-shared key", caller_cfg, listener_cfg),
    ] {
        let mut p = Pair::new(caller_cfg, listener_cfg);
        for f in 0..3u32 {
            p.idle(Duration::from_secs(1_800));
            assert!(p.listener.is_connected(p.peer), "{what}: gone before unit {f}");
            p.caller
                .send_unit(p.clock.0, p.id, f, 0, 1, Priority::Ref, &[3; 700])
                .expect("queued");
            let mut got = false;
            for _ in 0..400 {
                p.run(1);
                got |= p.listener.recv_any_with(p.clock.0, |_, _, _| ()).is_some();
            }
            assert!(got, "{what}: unit {f}");
        }
    }
}

/// A viewer that was there and vanished (its process died) is not sent
/// media for ever.
#[test]
fn a_viewer_that_vanished_is_dropped_in_the_end() {
    let mut p = Pair::new(cfg(), cfg());
    assert!(p.viewer_gets_a_unit(1));
    // From here on the viewer is not served any more: it answers nothing.
    let mut gone_after = None;
    for tenth in 0..6_000u32 {
        let _ = p.listener.send_unit(p.clock.0, p.peer, 2 + tenth, 0, 1, Priority::Ref, &[3; 700]);
        p.clock.step(&mut p.listener, Duration::from_millis(100));
        if !p.listener.is_connected(p.peer) {
            gone_after = Some(tenth / 10);
            break;
        }
    }
    println!("dropped after {gone_after:?} s of unanswered media");
    let gone = gone_after.expect("still sending after ten minutes");
    assert!(gone >= 60, "dropped after only {gone} s");
}

/// The first frame a viewer sees is in the round trip that connects it: the
/// listener does not wait for a proof before it sends.
#[test]
fn the_first_frame_does_not_wait_for_a_proof() {
    for frame in [400usize, 20_000, 200_000, 600_000] {
        let poll = Poll::new().unwrap();
        let mut lst = engine(&poll, 0);
        let big = SessionConfig::default();
        lst.set_listen_config(big.clone());
        let viewer = socket();
        let kp = HybridKeypair::generate();
        let hello = client_hello(&big, &kp, 5);
        let start = Instant::now();
        let mut hellos = 0;
        let mut clock = Clock::new();
        let mut id = None;
        while id.is_none() {
            // A caller repeats its hello: the system may lose one, also on
            // loopback.
            if start.elapsed() >= hellos * Duration::from_millis(500) {
                assert!(hellos < 20, "no session after {hellos} hellos");
                viewer.send_to(&hello, lst.local_addr()).unwrap();
                hellos += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
            clock.step(&mut lst, Duration::from_micros(100));
            id = lst.pop_accepted();
        }
        // The viewer's side answers nothing yet: it is a round trip away.
        lst.send_frame(clock.0, id.unwrap(), 1, Priority::Idr, &vec![1; frame])
            .expect("the frame is queued");
        let (mut dgrams, mut bytes) = (0, 0);
        for _ in 0..100 {
            clock.step(&mut lst, Duration::from_micros(200));
            // As long as that, or more comes at once than the socket holds.
            std::thread::sleep(Duration::from_micros(200));
            let got = drain(&viewer);
            dgrams += got.0;
            bytes += got.1;
        }
        // Those 20 ms are the engine's; what it has sent takes real time.
        let start = Instant::now();
        while bytes < frame && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(1));
            let got = drain(&viewer);
            dgrams += got.0;
            bytes += got.1;
        }
        println!("a frame of {frame} bytes: {dgrams} datagrams, {bytes} bytes at the viewer");
        assert!(bytes >= frame, "{bytes} of {frame} bytes left");
    }
}

/// The path probe every caller sends when it is connected, for the session
/// a ServerHello in `answer` names. Its sender needs no keys.
fn probe_for(answer: &[u8]) -> Option<[u8; COMMON_HDR_LEN]> {
    if !is_server_hello(answer) {
        return None;
    }
    let mut probe = [0u8; COMMON_HDR_LEN];
    CommonHeader {
        pkt_type: PacketType::PathProbe,
        flags: 0,
        path_id: 0,
        payload_len: 0,
        conn_id: HandshakePayload::decode(&answer[COMMON_HDR_LEN..])?.peer_conn_id,
        seq: 1_000,
        timestamp_us: 100,
    }
    .encode(&mut probe);
    Some(probe)
}

/// Sends the probe for every ServerHello that waits at `s`; their ids.
fn probe_back(s: &UdpSocket, to: SocketAddr) -> Vec<u32> {
    let mut ids = Vec::new();
    let mut buf = [0u8; 2048];
    while let Ok(n) = s.recv(&mut buf) {
        if let Some(probe) = probe_for(&buf[..n]) {
            ids.push(CommonHeader::decode(&probe).unwrap().conn_id);
            s.send_to(&probe, to).unwrap();
        }
    }
    ids
}

/// One stray hello must not hold the place of a listener that takes one
/// upstream; nor must many, or a recorded one played back; nor when their
/// sender reads the ServerHello and answers it with a path probe.
#[test]
fn stray_hellos_do_not_lock_out_the_upstream() {
    let (caller_cfg, listener_cfg) = keyed();
    let mut recorded = [0u8; 2048];
    {
        let poll = Poll::new().unwrap();
        let mut old = engine(&poll, 0);
        let trap = socket();
        old.connect(Instant::now(), trap.local_addr().unwrap(), caller_cfg.clone());
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(trap.recv(&mut recorded).unwrap(), HELLO);
    }
    let kp = HybridKeypair::generate();
    for (what, each_turn, turns, by_key, probes) in [
        ("one", 1, 1, false, false),
        ("one, with a probe", 1, 1, false, true),
        ("ten a millisecond", 10, u32::MAX, false, false),
        ("ten a millisecond, with probes", 10, u32::MAX, false, true),
        ("one recorded hello, repeated", 1, u32::MAX, true, false),
        ("the same with probes", 1, u32::MAX, true, true),
    ] {
        let poll = Poll::new().unwrap();
        let (mut relay, mut upstream) = (engine(&poll, 0), engine(&poll, 1));
        let (up_cfg, down_cfg) = if by_key {
            (caller_cfg.clone(), listener_cfg.clone())
        } else {
            (cfg(), cfg())
        };
        relay.set_single_listener(down_cfg);
        let strays: Vec<UdpSocket> = (0..16).map(|_| socket()).collect();
        let mut own = 1;
        let mut turn = 0;
        let mut stray = |relay: &mut Engine| {
            if turn < turns {
                for k in 0..each_turn {
                    let d = if by_key {
                        recorded[..HELLO].to_vec()
                    } else {
                        client_hello(&cfg(), &kp, own)
                    };
                    own += 1;
                    let from = &strays[(turn as usize * each_turn + k) % strays.len()];
                    from.send_to(&d, relay.local_addr()).unwrap();
                }
                turn += 1;
            }
            for s in &strays {
                if probes {
                    probe_back(s, relay.local_addr());
                } else {
                    drain(s);
                }
            }
            relay.service(Instant::now()).unwrap();
            std::thread::sleep(Duration::from_millis(1));
        };
        for _ in 0..50 {
            stray(&mut relay);
        }
        let id = upstream.connect(Instant::now(), relay.local_addr(), up_cfg);
        let t = Instant::now();
        let mut f = 0;
        let mut last = None;
        let mut heard = None;
        while heard.is_none() && t.elapsed() < Duration::from_secs(10) {
            stray(&mut relay);
            let now = Instant::now();
            f += 1;
            let _ = upstream.send_unit(now, id, f, 0, 1, Priority::Ref, b"from the upstream");
            upstream.service(now).unwrap();
            last = relay.pop_accepted().or(last);
            while let Some(cid) = relay.recv_any_with(now, |cid, _, d| {
                assert_eq!(d, b"from the upstream");
                cid
            }) {
                heard = Some(cid);
            }
        }
        println!("{what}: the upstream was heard after {:?}", t.elapsed());
        let heard = heard.unwrap_or_else(|| panic!("{what}: the upstream was locked out"));
        assert_eq!(Some(heard), last, "the last session reported is the upstream");

        // It holds the place now: neither strays nor another upstream get it.
        let mut second = engine(&poll, 2);
        let (cfg2, _) = keyed();
        let id2 = second.connect(
            Instant::now(),
            relay.local_addr(),
            if by_key { cfg2 } else { cfg() },
        );
        for _ in 0..300 {
            stray(&mut relay);
            second.service(Instant::now()).unwrap();
            upstream.service(Instant::now()).unwrap();
        }
        assert!(!second.is_connected(id2), "{what}: a second upstream got in");
        assert!(relay.is_connected(heard), "{what}: the upstream was dropped");
        assert!(relay.pop_accepted().is_none());
    }
}

/// Two datagrams from an address of the stranger's own (a hello, and the
/// probe for its answer) and then silence: the place is still free, however
/// many do it and however long ago.
#[test]
fn a_stranger_that_was_heard_does_not_hold_the_place() {
    for strangers in [1u32, 300] {
        let poll = Poll::new().unwrap();
        let (mut relay, mut upstream) = (engine(&poll, 0), engine(&poll, 1));
        relay.set_single_listener(cfg());
        let kp = HybridKeypair::generate();
        let s = socket();
        let mut clock = Clock::new();
        let mut ids = Vec::new();
        for own in 1..=strangers {
            s.send_to(&client_hello(&cfg(), &kp, own), relay.local_addr())
                .unwrap();
            let wait = if own == 1 { 200 } else { 1 };
            for _ in 0..wait {
                clock.step(&mut relay, Duration::from_millis(1));
                std::thread::sleep(Duration::from_micros(100));
                ids.extend(probe_back(&s, relay.local_addr()));
            }
        }
        assert!(!ids.is_empty());
        for _ in 0..300 {
            clock.step(&mut relay, Duration::from_secs(1));
        }
        let held = ids.iter().filter(|&&id| relay.is_connected(id)).count();
        assert!(held <= 256, "{held} sessions for one place");

        let id = upstream.connect(clock.0, relay.local_addr(), cfg());
        let t = Instant::now();
        let (mut f, mut heard) = (0, None);
        while heard.is_none() && t.elapsed() < Duration::from_secs(5) {
            f += 1;
            let _ = upstream.send_unit(clock.0, id, f, 0, 1, Priority::Ref, b"upstream");
            upstream.service(clock.0).unwrap();
            clock.step(&mut relay, Duration::from_millis(1));
            std::thread::sleep(Duration::from_micros(100));
            heard = relay.recv_any_with(clock.0, |cid, _, d| (d == b"upstream").then_some(cid));
        }
        println!("{strangers} strangers, {held} sessions: the upstream's unit {f} was heard");
        let heard = heard.flatten().expect("the upstream was locked out");
        assert!(!ids.contains(&heard));
        assert_eq!(ids.iter().filter(|&&id| relay.is_connected(id)).count(), 0);
        assert_eq!(std::iter::from_fn(|| relay.pop_accepted()).last(), Some(heard));
    }
}

/// An upstream that has connected and has nothing to send for an hour is
/// still there when it has, whatever number of strangers said hello and
/// sent their probes meanwhile. (Nothing tells an old caller that its
/// session has gone.)
#[test]
fn strangers_do_not_push_out_an_upstream_that_waits() {
    let mut p = Pair::with(cfg(), cfg(), true);
    let to = p.listener.local_addr();
    let kp = HybridKeypair::generate();
    let s = socket();
    let mut there = 0;
    for own in 1..=600 {
        s.send_to(&client_hello(&cfg(), &kp, own), to).unwrap();
        for _ in 0..2 {
            p.run(1);
            there += probe_back(&s, to).len();
        }
        if own % 100 == 0 {
            p.idle(Duration::from_secs(600));
        }
    }
    println!("{there} strangers were answered");
    assert!(p.listener.is_connected(p.peer), "the upstream's session has gone");
    p.caller
        .send_unit(p.clock.0, p.id, 1, 0, 1, Priority::Ref, &[3; 700])
        .expect("queued");
    let mut from = None;
    for _ in 0..400 {
        p.run(1);
        from = from.or_else(|| p.listener.recv_any_with(p.clock.0, |cid, _, _| cid));
    }
    assert_eq!(from, Some(p.peer), "the upstream's first unit");
}

/// The hello's latency has a limit: the caller chooses it, and the
/// listener's session keeps sent media for as long.
#[test]
fn a_hello_does_not_choose_any_latency() {
    for (asked, taken) in [(120_000u32, true), (30_000_000, true), (u32::MAX, false)] {
        let poll = Poll::new().unwrap();
        let mut lst = engine(&poll, 0);
        lst.set_listen_config(cfg());
        let kp = HybridKeypair::generate();
        let mut body = pqc_body(&cfg(), kp.x25519_public_bytes(), 9);
        body.latency_us = asked;
        let ch = hello(HandshakeKind::ClientHello, 0, 0, &body, &kp.mlkem_ek_bytes());
        let s = socket();
        s.send_to(&ch, lst.local_addr()).unwrap();
        let mut id = None;
        for _ in 0..30 {
            lst.service(Instant::now()).unwrap();
            id = id.or_else(|| lst.pop_accepted());
            std::thread::sleep(Duration::from_millis(1));
        }
        let latency = id.and_then(|id| lst.latency_us(id));
        println!("a hello that asks for {asked} us: {latency:?}");
        if taken {
            assert_eq!(latency, Some(asked.into()));
        } else {
            assert!(latency.is_none_or(|us| us <= 600_000_000), "{latency:?}");
        }
    }
}

/// The copies of one hello that arrive in a turn are answered once, and leave the
/// others their answers.
#[test]
fn copies_of_a_hello_get_one_answer_a_turn() {
    let poll = Poll::new().unwrap();
    let mut lst = engine(&poll, 0);
    lst.set_listen_config(cfg());
    let kp = HybridKeypair::generate();
    let callers = [socket(), socket()];
    let hellos = [client_hello(&cfg(), &kp, 1), client_hello(&cfg(), &kp, 2)];
    let answers = |s: &UdpSocket| {
        let (mut n, mut buf) = (0, [0u8; 2048]);
        while let Ok(len) = s.recv(&mut buf) {
            n += usize::from(is_server_hello(&buf[..len]));
        }
        n
    };
    let mut first = [0; 2];
    for (s, ch) in callers.iter().zip(&hellos) {
        s.send_to(ch, lst.local_addr()).unwrap();
    }
    for _ in 0..200 {
        lst.service(Instant::now()).unwrap();
        for (n, s) in first.iter_mut().zip(&callers) {
            *n += answers(s);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(first, [1, 1]);
    // (A few at a time and more than a turn answers: no buffer holds them all.)
    for _ in 0..4 {
        for _ in 0..100 {
            callers[0].send_to(&hellos[0], lst.local_addr()).unwrap();
        }
        callers[1].send_to(&hellos[1], lst.local_addr()).unwrap();
        let (mut turns, mut got) = (0, [0; 2]);
        while turns < 200 && got[1] == 0 {
            turns += 1;
            lst.service(Instant::now()).unwrap();
            std::thread::sleep(Duration::from_micros(200));
            for (n, s) in got.iter_mut().zip(&callers) {
                *n += answers(s);
            }
        }
        println!("{got:?} answers in {turns} turns");
        assert_eq!(got[1], 1, "the other caller");
        assert!((1..=turns).contains(&got[0]), "{got:?} answers in {turns} turns");
    }
    assert_eq!(lst.io_stats().hello_reply_dropped, 0);
}
