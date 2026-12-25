//! Encrypted sessions follow their peer to a new address. Somebody who
//! records the peer's datagrams and sends them again from elsewhere must not
//! be followed, and a caller nobody knows must not make a listener hold
//! memory out of proportion to what it sent.

#[path = "../../wavey-rt-core/tests/support/hostile.rs"]
mod hostile;

use hostile::{self as w, live, Fb};
use mio::{Poll, Token};
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use wavey_rt_core::wire::{
    CommonHeader, HandshakeKind, HandshakePayload, PacketType, COMMON_HDR_LEN,
    HANDSHAKE_PAYLOAD_LEN,
};
use wavey_rt_core::{
    FecMode, HybridKeypair, PathPolicy, Priority, Session, SessionConfig, SessionCrypto,
};
use wavey_rt_mio::Engine;

#[global_allocator]
static ALLOC: hostile::Counting = hostile::Counting;

fn any() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn socket() -> UdpSocket {
    let s = UdpSocket::bind(any()).unwrap();
    s.set_nonblocking(true).unwrap();
    s
}

fn engine(poll: &Poll, token: usize) -> Engine {
    Engine::bind(poll.registry(), Token(token), any(), false).unwrap()
}

/// Serves `eng` for `time`.
fn serve(eng: &mut Engine, time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        let now = Instant::now();
        let _ = eng.service(now);
        while eng.drain_ready(now, 64, usize::MAX, |_, _, _| ()) != 0 {}
        std::thread::sleep(Duration::from_micros(200));
    }
}

const MS: Duration = Duration::from_millis(1);

/// An engine with one encrypted session, and a peer driven by hand.
struct Link {
    _poll: Poll,
    eng: Engine,
    id: u32,
    peer: Session,
    t0: Instant,
    /// Everything the peer has sent, in order.
    recorded: Vec<(PacketType, Vec<u8>)>,
    frame: u32,
}

impl Link {
    fn new(at: &UdpSocket) -> Self {
        let poll = Poll::new().unwrap();
        let mut eng = engine(&poll, 0);
        let cfg = |own, theirs| SessionConfig {
            crypto: Some(SessionCrypto::from_keys([own; 32], [theirs; 32])),
            // Repairs whatever the loss, so that there are some to replay.
            fec_mode: FecMode::FixedPpm(200_000),
            fec_window: 8,
            ..SessionConfig::default()
        };
        let peer_id = 5;
        let id = eng.add_session(
            at.local_addr().unwrap(),
            SessionConfig {
                peer_conn_id: peer_id,
                ..cfg(1, 2)
            },
            None,
        );
        let mut peer = Session::new(SessionConfig {
            local_conn_id: peer_id,
            peer_conn_id: id,
            ..cfg(2, 1)
        });
        peer.paths_mut().add_or_update(0, eng.local_addr(), 1);
        Self {
            _poll: poll,
            eng,
            id,
            peer,
            t0: Instant::now(),
            recorded: Vec::new(),
            frame: 0,
        }
    }

    fn us(&self) -> u64 {
        self.t0.elapsed().as_micros() as u64 + 1_000
    }

    /// Both ends send `frames` frames; the peer sends from `at`. Returns the
    /// datagrams `at` got.
    fn talk(&mut self, at: &UdpSocket, frames: u32) -> usize {
        let (mut got, mut buf) = (0, [0u8; 2048]);
        for _ in 0..frames {
            self.frame += 1;
            self.eng.send_frame(
                Instant::now(),
                self.id,
                self.frame,
                Priority::Ref,
                &[1; 3_000],
            );
            let t = self.us();
            self.peer
                .send_frame(t, self.frame, Priority::Ref, &[2; 3_000]);
            self.peer_sends(at);
            serve(&mut self.eng, 5 * MS);
            while let Ok(n) = at.recv(&mut buf) {
                got += 1;
                let t = self.us();
                self.peer.on_datagram(t, &mut buf[..n]);
            }
            self.peer_sends(at);
        }
        serve(&mut self.eng, 5 * MS);
        got
    }

    fn peer_sends(&mut self, at: &UdpSocket) {
        let mut buf = [0u8; 2048];
        let t = self.us();
        self.peer.on_timer(t);
        while let Some((_, n)) = self.peer.poll_transmit(t, &mut buf) {
            at.send_to(&buf[..n], self.eng.local_addr()).unwrap();
            let kind = CommonHeader::decode(&buf[..n]).unwrap().pkt_type;
            self.recorded.push((kind, buf[..n].to_vec()));
        }
        let t = self.us();
        while self.peer.recv_packet_with(t, |_, _| ()).is_some() {}
    }

    /// The first and the last recorded datagram of `kind`.
    fn ends(&self, kind: PacketType) -> [Vec<u8>; 2] {
        let mut of = self.recorded.iter().filter(|r| r.0 == kind);
        let first = &of.next().expect("one was sent").1;
        [first.clone(), of.next_back().unwrap().1.clone()]
    }
}

fn waiting(s: &UdpSocket) -> usize {
    let mut buf = [0u8; 2048];
    std::iter::from_fn(|| s.recv(&mut buf).ok()).count()
}

/// No recorded datagram moves the path, whatever its kind and age, and with
/// the retransmit flag, which no tag protects, turned over as well.
#[test]
fn a_replayed_datagram_moves_no_path() {
    let (home, other) = (socket(), socket());
    let mut link = Link::new(&home);
    assert!(link.talk(&home, 20) >= 20 * 3);
    for kind in [
        PacketType::Feedback,
        PacketType::SourceData,
        PacketType::CodedRepair,
    ] {
        for (age, dgram) in ["first", "last"].iter().zip(link.ends(kind)) {
            for flag in [0, 1u8] {
                let mut d = dgram.clone();
                d[0] ^= flag;
                other.send_to(&d, link.eng.local_addr()).unwrap();
                serve(&mut link.eng, 5 * MS);
                for f in 0..5 {
                    link.eng.send_frame(
                        Instant::now(),
                        link.id,
                        1_000 + f,
                        Priority::Ref,
                        &[3; 3_000],
                    );
                    serve(&mut link.eng, 2 * MS);
                }
                let (h, o) = (waiting(&home), waiting(&other));
                assert_eq!(
                    o, 0,
                    "{age} {kind:?}, flag {flag}: media went to the other address"
                );
                assert!(h >= 5 * 3, "{age} {kind:?}, flag {flag}: the peer got {h}");
            }
        }
    }
}

/// A peer whose address changes is followed at once, in both directions, and
/// its own late datagrams from the old address do not take it back.
#[test]
fn a_peer_that_moves_is_followed() {
    let (home, away) = (socket(), socket());
    let mut link = Link::new(&home);
    link.talk(&home, 10);
    // The last datagrams before the move are held up on the way.
    let mut late = Vec::new();
    let t = link.us();
    link.peer.send_frame(t, 500, Priority::Ref, &[2; 3_000]);
    link.peer.on_timer(t);
    let mut buf = [0u8; 2048];
    while let Some((_, n)) = link.peer.poll_transmit(t, &mut buf) {
        late.push(buf[..n].to_vec());
    }
    assert!(late.len() >= 3);
    waiting(&home);
    let got = link.talk(&away, 10);
    assert!(got >= 9 * 3, "{got} datagrams at the new address");
    let before = link.eng.stats(link.id).unwrap().pkts_recv;
    for d in &late {
        home.send_to(d, link.eng.local_addr()).unwrap();
    }
    serve(&mut link.eng, 5 * MS);
    let took = link.eng.stats(link.id).unwrap().pkts_recv - before;
    assert_eq!(took, 3, "the late media is received all the same");
    waiting(&home);
    let got = link.talk(&away, 10);
    assert!(got >= 10 * 3, "{got} datagrams at the new address");
    assert_eq!(waiting(&home), 0);
    // And back again.
    let got = link.talk(&home, 10);
    assert!(got >= 9 * 3, "{got} datagrams back at the old address");
}

/// A listener's session as an anonymous caller has it: its connection id and
/// the keys. Anybody can get one, since nothing asks who is calling.
fn join(lst: &mut Engine, sock: &UdpSocket, cfg: &SessionConfig, own: u32) -> (u32, SessionCrypto) {
    let kp = HybridKeypair::generate();
    let mut cookie = [0u8; 32];
    cookie[0] = cfg.delivery_mode.wire_tag();
    let body = HandshakePayload {
        pubkey: kp.x25519_public_bytes(),
        cookie,
        latency_us: cfg.latency_us as u32,
        max_payload: cfg.max_payload as u16,
        fec_enabled: true,
        encrypted: true,
        peer_conn_id: own,
    };
    let ek = kp.mlkem_ek_bytes();
    let mut h = w::header(
        PacketType::Handshake,
        HandshakeKind::ClientHello as u8,
        0,
        0,
        0,
    );
    h.payload_len = (HANDSHAKE_PAYLOAD_LEN + ek.len()) as u16;
    let mut ch = w::bare(h);
    ch.resize(COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN, 0);
    body.encode(&mut ch[COMMON_HDR_LEN..]).unwrap();
    ch.extend_from_slice(&ek);
    sock.send_to(&ch, lst.local_addr()).unwrap();
    let mut buf = [0u8; 2048];
    for _ in 0..200 {
        serve(lst, 2 * MS);
        while let Ok(n) = sock.recv(&mut buf) {
            if CommonHeader::decode(&buf[..n]).unwrap().pkt_type != PacketType::Handshake {
                continue;
            }
            let at = COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN;
            let sh = HandshakePayload::decode(&buf[COMMON_HDR_LEN..at]).unwrap();
            let ct = buf[at..n].try_into().unwrap();
            return (
                sh.peer_conn_id,
                kp.decapsulate(&sh.pubkey, &ct, None).unwrap(),
            );
        }
    }
    panic!("no ServerHello");
}

/// Callers nobody knows, each sending one packet of one byte for each 64
/// sequence numbers.
#[test]
fn an_anonymous_caller_does_not_hold_megabytes() {
    let poll = Poll::new().unwrap();
    let mut lst = engine(&poll, 0);
    let cfg = SessionConfig::default();
    lst.set_listen_config(cfg.clone());
    let sock = socket();
    let before = live();
    const CALLERS: u32 = 4;
    let mut sent = 0;
    for own in 1..=CALLERS {
        let (id, k) = join(&mut lst, &sock, &cfg, own);
        for seq in (0..8_192u32).step_by(64) {
            let h = w::header(PacketType::SourceData, 0, id, seq, seq);
            let d = w::source(h, (seq, 0, 1), &[1], Some(&k));
            sent += d.len();
            sock.send_to(&d, lst.local_addr()).unwrap();
            if seq % 1_024 == 0 {
                let _ = lst.service(Instant::now());
            }
        }
        let _ = lst.service(Instant::now());
        waiting(&sock);
    }
    let at_once = (live() - before) as usize / CALLERS as usize;
    serve(&mut lst, Duration::from_secs(7));
    let later = (live() - before) as usize / CALLERS as usize;
    println!(
        "{sent} bytes from {CALLERS} callers: {at_once} bytes held for each, 7 s later {later}"
    );
    assert!(at_once <= 2 << 20, "{at_once} bytes for each caller");
    assert!(later <= 1 << 20, "{later} bytes for each caller 7 s later");
}

/// The peer of a bonded session acknowledges on path 1, so all that comes
/// over path 0 are its probes, which carry no tag. They show that the path is
/// up: media must keep going over both.
#[test]
fn probes_keep_the_other_path_of_a_bonded_session_up() {
    let (a, b) = (socket(), socket());
    let poll = Poll::new().unwrap();
    let mut eng = engine(&poll, 0);
    let id = eng.add_session(
        a.local_addr().unwrap(),
        SessionConfig {
            peer_conn_id: 5,
            crypto: Some(SessionCrypto::from_keys([1; 32], [2; 32])),
            fec_mode: FecMode::Off,
            path_policy: PathPolicy::FullDuplicate,
            ..SessionConfig::default()
        },
        None,
    );
    assert!(eng.add_path(id, 1, b.local_addr().unwrap()));
    let k = SessionCrypto::from_keys([2; 32], [1; 32]);
    // A path counts as down 3 s after the last sign of the peer on it, and
    // gets no more media then. Both have to get some later than that, whenever
    // a busy machine comes round to it.
    let (t0, mut n, mut later) = (Instant::now(), 0u32, [false; 2]);
    while later != [true; 2] {
        let now = t0.elapsed();
        assert!(
            now < 10_000 * MS,
            "media on each path after 3.4 s: {later:?}"
        );
        n += 1;
        // A probe says the round trip both sides see. (On a busy machine that
        // is not the 1 ms it would be, and a wrong one is not believed.)
        let rtt = eng.stats(id).unwrap().srtt_us.max(1_000);
        let probe = w::bare(w::header(PacketType::PathProbe, 0, id, rtt, rtt / 10));
        a.send_to(&probe, eng.local_addr()).unwrap();
        let mut h = w::header(PacketType::Feedback, 0, id, n, 0);
        h.path_id = 1;
        let fb = Fb {
            ack: n - 1,
            ..Fb::default()
        };
        b.send_to(&w::feedback(h, &fb, Some(&k)), eng.local_addr())
            .unwrap();
        serve(&mut eng, 20 * MS);
        eng.send_frame(Instant::now(), id, n, Priority::Ref, &[1; 500]);
        serve(&mut eng, 20 * MS);
        for (s, later) in [&a, &b].into_iter().zip(&mut later) {
            let mut buf = [0u8; 2048];
            while let Ok(n) = s.recv(&mut buf) {
                let h = CommonHeader::decode(&buf[..n]).unwrap();
                *later |= h.pkt_type == PacketType::SourceData && now > 3_400 * MS;
            }
        }
    }
}
