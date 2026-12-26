//! Turns arbitrary bytes into what a session may be given: malformed datagrams,
//! authentic ones from a peer that breaks every rule, and a network in the hands
//! of somebody else. Used by `tests/hostile_input.rs` for a few seconds and by
//! `tools/hostile-input` for as long as one likes.
//!
//! An input is a byte string that is read as a script, so the same bytes always
//! do the same, and a generator that keeps the inputs that reached new code
//! (`tools/hostile-input`) can change them in place. Each of the [`LAYERS`]
//! panics if a rule is broken:
//!
//! * nothing panics or overflows;
//! * once a session was served it asks for a later time, never for "now" again;
//! * it holds no more memory than its ring accounts for;
//! * what it sends opens with its peer's keys, and no nonce is used for two texts;
//! * packets are delivered in order, each once, with the bytes that were sent;
//! * datagrams without a correct tag leave an encrypted session as it was: it goes
//!   on exactly like a twin that never saw them (as long as the peer's numbers do not
//!   leap by an eighth of what they can be);
//! * when a hostile network is honest again, media flows as before.
#![allow(dead_code)]

use super::hostile::{self as w, live, Counter, Fb};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::OnceLock;
use wavey_rt_core::fec::{encode_repair, MAX_PAYLOAD_LEN, MAX_SYMBOL_LEN, MAX_WINDOW};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{
    CommonHeader, Feedback, FeedbackView, HandshakePayload, PacketType, PathProbePayload,
    RepairHeader, SourceHeader, COMMON_HDR_LEN, MAX_FEEDBACK_NAKS, MEDIA_HDR_LEN,
};
use wavey_rt_core::{
    Arrival, DeliveredPacket, DeliveryMode, FecMode, FeedbackMode, PathPolicy, Priority,
    RepairTiming, Session, SessionConfig, SessionCrypto, SessionLimits, SourceMeta,
};

/// What an input did, for the search for costly ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Datagrams given to a session.
    pub datagrams: u64,
    /// Instructions for the costliest datagram of each type, and for each datagram
    /// sent or packet delivered in the costliest turn (timers, delivery and sending
    /// at one instant).
    pub worst: [u64; 8],
    pub worst_turn: u64,
    /// Instructions for all datagrams and all turns.
    pub total: u64,
    pub total_turns: u64,
    /// Most memory one session held, as long as the application sent nothing.
    pub held: isize,
    pub delivered: u64,
    /// Datagrams and bytes the session sent.
    pub sent: u64,
    pub sent_bytes: u64,
    pub given_bytes: u64,
    /// Milliseconds until media flowed again (engines only).
    pub back_ms: u64,
}

/// Print what each input does, to read a failure.
pub static TELL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

macro_rules! tell {
    ($($t:tt)*) => {
        if TELL.load(std::sync::atomic::Ordering::Relaxed) {
            println!($($t)*);
        }
    };
}

pub type Layer = fn(&[u8], &mut Option<Counter>) -> Report;

pub const LAYERS: [(&str, Layer); 4] = [
    ("parser", parser),
    ("session", one_session),
    ("middle", middle),
    ("inject", inject),
];

// ----- Bytes as a script -----

/// Values drawn from the input; zeroes once it is used up.
struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn more(&self) -> bool {
        !self.0.is_empty()
    }
    fn u8(&mut self) -> u8 {
        let Some((&b, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        b
    }
    fn u16(&mut self) -> u16 {
        u16::from_be_bytes([self.u8(), self.u8()])
    }
    fn u32(&mut self) -> u32 {
        u32::from(self.u16()) << 16 | u32::from(self.u16())
    }
    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[usize::from(self.u8()) % xs.len()]
    }
    /// One time in `n`.
    fn rarely(&mut self, n: u8) -> bool {
        self.u8() % n == n - 1
    }
    fn bytes(&mut self, n: usize) -> &'a [u8] {
        let (a, rest) = self.0.split_at(n.min(self.0.len()));
        self.0 = rest;
        a
    }
    /// A number near `base`, a ring away from it, half the number space away,
    /// or anywhere.
    fn near(&mut self, base: u32, ring: u32) -> u32 {
        let by = u32::from(self.u8());
        match by % 16 {
            0..=4 => base.wrapping_add(by / 16),
            5 => base.wrapping_sub(by / 16),
            6 => base.wrapping_add(self.u8().into()),
            7 => base.wrapping_sub(self.u8().into()),
            8 => base.wrapping_add(self.u16().into()),
            9 => base.wrapping_sub(self.u16().into()),
            10 => base.wrapping_add(ring / 2).wrapping_add(by / 16).wrapping_sub(8),
            11 => base.wrapping_add(ring).wrapping_add(by / 16).wrapping_sub(8),
            12 => base.wrapping_add(1 << 31).wrapping_add(by / 16).wrapping_sub(8),
            13 => (by / 16).wrapping_sub(8),
            14 => base.wrapping_add(ring.wrapping_mul(by / 16)),
            _ => self.u32(),
        }
    }
    /// How far the clock moves: mostly less than a frame, at times for ever.
    fn step(&mut self, latency: u64) -> u64 {
        let by = u64::from(self.u8());
        match by % 16 {
            0..=2 => 0,
            3..=5 => by / 16,
            6..=8 => by * 10,
            9 | 10 => u64::from(self.u16()),
            11 => 10_000,
            12 => latency,
            13 => latency / 4 + by,
            14 => 1_000_000 * (1 + by / 16),
            _ => [3_600_000_000, 1 << 31, 1 << 32, 86_400_000_000][(by / 16 % 4) as usize],
        }
    }
}

// ----- What honest packets hold -----

fn noise_table() -> &'static [u8] {
    static T: OnceLock<Vec<u8>> = OnceLock::new();
    T.get_or_init(|| w::noise(0x57A7, 8_192 + MAX_PAYLOAD_LEN))
}

fn mix(seq: u32) -> u64 {
    let z = (u64::from(seq) ^ 0x9E37_79B9).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    (z ^ z >> 27).wrapping_mul(0x94D0_49BB_1331_11EB) >> 16
}

/// A stream every packet of which follows from its number.
#[derive(Clone, Copy)]
struct Stream {
    frags: u16,
    max_payload: usize,
    first_ts: u32,
    frame_us: u32,
}

impl Stream {
    fn packet(&self, seq: u32) -> (SourceMeta, &'static [u8]) {
        let h = mix(seq);
        let len = match h % 8 {
            0 => (h >> 8) as usize % (self.max_payload + 1),
            1 => 0,
            _ => self.max_payload,
        };
        let at = (h >> 24) as usize % 8_192;
        let frame = seq / u32::from(self.frags);
        let meta = SourceMeta {
            payload_len: len as u16,
            frame_id: frame,
            frag_idx: (seq % u32::from(self.frags)) as u16,
            frag_count: self.frags,
            timestamp_us: self.first_ts.wrapping_add(frame.wrapping_mul(self.frame_us)),
            flags: (frame % 4) as u8 * 2,
        };
        (meta, &noise_table()[at..at + len])
    }

    fn source(&self, conn: u32, seq: u32, path: u8, k: Option<&SessionCrypto>) -> Vec<u8> {
        let (m, body) = self.packet(seq);
        let mut h = w::header(PacketType::SourceData, m.flags, conn, seq, m.timestamp_us);
        h.path_id = path;
        w::source(h, (m.frame_id, m.frag_idx, m.frag_count), body, k)
    }
}

// ----- The parser -----

/// Every decoder on the same bytes: what decodes encodes to what was read.
pub fn parser(data: &[u8], _: &mut Option<Counter>) -> Report {
    let mut out = [0u8; 2_048];
    if let Some(c) = CommonHeader::decode(data) {
        assert_eq!(CommonHeader::peek_conn_id(data), Some(c.conn_id));
        assert_eq!(c.encode(&mut out), Some(COMMON_HDR_LEN));
        assert_eq!(out[..COMMON_HDR_LEN], data[..COMMON_HDR_LEN]);
        if let Some(h) = SourceHeader::decode_with_common(c, data) {
            assert_eq!(h.encode(&mut out), Some(MEDIA_HDR_LEN));
            assert_eq!(out[..MEDIA_HDR_LEN], data[..MEDIA_HDR_LEN]);
        }
        if let Some(h) = RepairHeader::decode_with_common(c, data) {
            assert_eq!(h.encode(&mut out), Some(MEDIA_HDR_LEN));
            assert_eq!(out[..MEDIA_HDR_LEN], data[..MEDIA_HDR_LEN]);
        }
    }
    let view = FeedbackView::decode(data).map(|v| v.to_feedback());
    assert_eq!(view, Feedback::decode(data));
    if let Some(f) = view {
        assert!(f.naks.len() <= MAX_FEEDBACK_NAKS);
        let n = f.encode(&mut out).unwrap();
        assert_eq!(out[..n], data[..n]);
    }
    if let Some(h) = HandshakePayload::decode(data) {
        let n = h.encode(&mut out).unwrap();
        assert_eq!(HandshakePayload::decode(&out[..n]), Some(h));
    }
    if let Some(p) = PathProbePayload::decode(data) {
        let n = p.encode(&mut out).unwrap();
        assert_eq!(out[..n], data[..n]);
    }
    // The same bytes, as they are, to a session with and without keys.
    for crypto in [None, Some(keys(1, 2))] {
        let mut s = Session::new(SessionConfig {
            crypto,
            ring_slots: 64,
            ..SessionConfig::default()
        });
        s.paths_mut().add_or_update(0, addr(0), 1);
        let mut now = 1_000;
        // Pieces of several lengths, addressed to the session.
        for at in 0..3 {
            let mut d = data[data.len() * at / 4..].to_vec();
            if at != 0 && d.len() >= COMMON_HDR_LEN {
                d[4..8].copy_from_slice(&1u32.to_be_bytes());
                d[0] = 1 << 6 | (d[0] & 0x3F);
            }
            s.on_datagram(now, &mut d);
            s.on_timer(now);
            while s.recv_packet_with(now, |_, _| ()).is_some() {}
            while s.poll_transmit(now, &mut out).is_some() {}
            now += 20_000;
        }
    }
    Report {
        datagrams: 6,
        ..Report::default()
    }
}

// ----- One session and its peer -----

fn addr(path: u8) -> SocketAddr {
    SocketAddr::from(([192, 0, 2, path + 1], 9_000))
}

fn keys(own: u8, peer: u8) -> SessionCrypto {
    SessionCrypto::from_keys([own; 32], [peer; 32])
}

/// Any configuration an application might choose.
fn config(i: &mut Input) -> SessionConfig {
    let limits = match i.u8() % 4 {
        0 => SessionLimits {
            replay_window: 0,
            decoder_rows_per_ms: 1,
            decoder_rows_per_packet: 0,
            decoder_rows_burst: 1,
            decoder_rows_per_turn: 1,
            decoder_bytes: 0,
            nak_lookups_per_ms: 1,
            nak_lookups_burst: 64,
            memory_hold_us: 0,
        },
        1 => SessionLimits {
            replay_window: 512,
            memory_hold_us: 50_000,
            ..SessionLimits::default()
        },
        _ => SessionLimits::default(),
    };
    SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        latency_us: i.pick(&[20_000u64, 120_000, 1_000, 0, 600_000, 60_000_000]),
        max_payload: i.pick(&[1_316usize, 1_316, MAX_PAYLOAD_LEN, 200, 1]),
        max_bw_bps: i.pick(&[125_000_000u64, 0, 1_000_000, 1]),
        pacer_quantum_us: i.pick(&[350u64, 0, 100, 20_000]),
        ring_slots: i.pick(&[64usize, 256, 1_024, 4_096, 32_768]),
        delivery_mode: i.pick(&[
            DeliveryMode::Tsbpd,
            DeliveryMode::Immediate,
            DeliveryMode::Auto,
        ]),
        fec_mode: i.pick(&[
            FecMode::Adaptive,
            FecMode::Adaptive,
            FecMode::Off,
            FecMode::FixedPpm(200_000),
            FecMode::FixedPpm(u32::MAX),
        ]),
        fec_window: i.pick(&[32u16, 64, 4, 1, 256]),
        protect_critical_frames: i.rarely(2),
        path_policy: i.pick(&[
            PathPolicy::BestPath,
            PathPolicy::BondedWithCriticalDup,
            PathPolicy::FullDuplicate,
        ]),
        crypto: None,
        limits,
        feedback: i.pick(&[FeedbackMode::Steady, FeedbackMode::OnChange]),
        repair_timing: i.pick(&[RepairTiming::Spread, RepairTiming::FrameEnd]),
    }
}

/// What one side did, to compare it with its twin.
#[derive(Default, Debug, PartialEq, Eq)]
struct Trace {
    sent: Vec<(u8, Vec<u8>)>,
    got: Vec<(u32, u32, i64, usize)>,
    due: Option<u64>,
}

struct Bench {
    s: Session,
    /// The same session without what strangers sent it.
    twin: Option<Session>,
    ring: u32,
    stream: Stream,
    /// The peer's keys, and those of a session that is over.
    k: Option<SessionCrypto>,
    old: SessionCrypto,
    now: u64,
    /// Authentic datagrams the session was given, each with where `far` was then.
    log: VecDeque<(Vec<u8>, [u64; 3])>,
    /// How far the peer's numbers of each kind have moved on. They have 32 bits, and
    /// one counts as new when it is up to 5 << 27 ahead: 27 << 27 later an old one does.
    far: [u64; 3],
    newest: [u32; 3],
    /// The next number of the peer's packets, repairs and reports.
    next: [u32; 3],
    /// Packets the session itself has sent.
    ours: u32,
    frame: u32,
    /// The peer has kept to the stream so far, so that what is delivered is known.
    pure: bool,
    last: Option<u32>,
    nonces: HashMap<(u8, u8, u32), u64>,
    base: isize,
    r: Report,
}

fn hash(d: &[u8]) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    d.hash(&mut h);
    h.finish()
}

impl Bench {
    fn new(i: &mut Input) -> Self {
        let base = live();
        let cfg = config(i);
        let encrypted = !i.rarely(4);
        let ring = cfg.ring_slots.max(64).next_power_of_two() as u32;
        let first = i.pick(&[0u32, 0, 0, 1, u32::MAX - 40, 1 << 31, 0u32.wrapping_sub(5_000)]);
        let (prealloc, bonded) = (i.rarely(4), i.rarely(3));
        let rtt = i.pick(&[0u64, 20_000, 200, 9_000_000]);
        let stream = Stream {
            frags: i.pick(&[1u16, 4, 30, 200, 3_000]),
            max_payload: cfg.max_payload,
            first_ts: i.pick(&[1_000u32, u32::MAX - 50_000, 1 << 31]),
            frame_us: i.pick(&[10_000u32, 33_333, 500, 0, 4_000_000]),
        };
        tell!("{cfg:?}\nfrom {first}, encrypted {encrypted}, bonded {bonded}, rtt {rtt}");
        let make = || {
            let mut s = Session::new(SessionConfig {
                crypto: encrypted.then(|| keys(1, 2)),
                ..cfg.clone()
            });
            s.paths_mut().add_or_update(0, addr(0), 1);
            if bonded {
                s.paths_mut().add_or_update(1, addr(1), 1);
            }
            s.warm_up();
            if prealloc {
                s.prealloc_rx();
            }
            if rtt != 0 {
                s.seed_rtt_us(rtt);
            }
            assert!(s.start_receiver_at(first));
            s
        };
        Self {
            s: make(),
            twin: encrypted.then(make),
            ring,
            stream,
            k: encrypted.then(|| keys(2, 1)),
            old: keys(3, 1),
            now: 1_000,
            log: VecDeque::new(),
            far: [0; 3],
            newest: [first, 1, 1],
            next: [first, 1, 1],
            ours: 0,
            frame: 0,
            pure: true,
            last: None,
            nonces: HashMap::new(),
            base,
            r: Report::default(),
        }
    }

    /// Gives the session `d`. `authentic`: its peer has made it, for this session.
    fn give(&mut self, c: &mut Option<Counter>, d: &[u8], authentic: bool) {
        let mut copy = d.to_vec();
        let (s, now) = (&mut self.s, self.now);
        let mut taken = false;
        let mut f = || taken = s.on_datagram(now, &mut copy);
        let cost = match c {
            Some(c) => c.of(f),
            None => {
                f();
                0
            }
        };
        let kind = d.first().map_or(7, |b| b >> 3 & 7);
        tell!(
            "{now}: {} {:?} {} bytes: taken {taken}, {:?}, {cost} instructions, due {:?}",
            if authentic { "peer" } else { "stranger" },
            CommonHeader::decode(d),
            d.len(),
            self.s.last_arrival(),
            self.s.next_timeout_us(now)
        );
        self.r.datagrams += 1;
        self.r.given_bytes += d.len() as u64;
        self.r.total += cost;
        let worst = &mut self.r.worst[kind as usize];
        *worst = cost.max(*worst);
        if self.k.is_none() {
            // Anybody can write to a session without keys.
            self.pure &= authentic;
            return;
        }
        if authentic {
            let (kind, seq) = (kind as usize, CommonHeader::decode(d).unwrap().seq);
            if (seq.wrapping_sub(self.newest[kind]) as i32).unsigned_abs() > 1 << 29 {
                // Which half of its numbers is behind the peer no longer says itself.
                self.twin = None;
            }
            if let Some(twin) = &mut self.twin {
                assert_eq!(twin.on_datagram(now, &mut d.to_vec()), taken);
                assert_eq!(twin.last_arrival(), self.s.last_arrival());
            }
            if self.s.last_arrival() == Arrival::Newest {
                self.far[kind] += u64::from(seq.wrapping_sub(self.newest[kind]));
                self.newest[kind] = seq;
            }
        } else {
            assert_eq!(self.s.last_arrival(), Arrival::Unproven);
            assert!(!taken || matches!(kind, 3 | 5), "took {d:?}");
        }
    }

    fn note(&mut self, d: Vec<u8>) {
        if self.log.len() == 64 {
            self.log.pop_front();
        }
        self.log.push_back((d, self.far));
    }

    /// Gives an authentic datagram for the first time.
    fn give_new(&mut self, c: &mut Option<Counter>, d: Vec<u8>) {
        self.give(c, &d, true);
        // (One that was refused is still new when it comes again.)
        if self.k.is_none() || self.s.last_arrival() != Arrival::Unproven {
            self.note(d);
        }
    }

    fn header(&mut self, i: &mut Input, kind: PacketType, seq: u32) -> CommonHeader {
        let ts = match i.u8() % 4 {
            0 => i.u32(),
            1 => i.near(self.now as u32, 1 << 20),
            _ => self.now as u32,
        };
        let mut h = w::header(kind, i.u8(), 1, seq, ts);
        h.path_id = i.pick(&[0u8, 0, 0, 1, 2, 255]);
        h
    }

    /// What a peer may send that holds the keys and keeps to nothing else.
    fn wild(&mut self, i: &mut Input) -> Vec<u8> {
        let k = self.k.clone();
        let newest = self.next[0].wrapping_sub(1);
        match i.u8() % 4 {
            0 => {
                let seq = i.near(newest, self.ring);
                let h = self.header(i, PacketType::SourceData, seq);
                let most = self.stream.max_payload;
                let len = i.pick(&[0, 1, most, most / 2, most + 1, MAX_PAYLOAD_LEN]);
                let frag = (i.u32(), i.pick(&[0u16, 0, 1, 9, 65_534]), i.pick(&[1u16, 2, 10, 0, 65_535]));
                self.pure = false;
                w::source(h, frag, &noise_table()[..len.min(1_900)], k.as_ref())
            }
            1 => {
                let seq = i.near(self.next[1], 128);
                let h = self.header(i, PacketType::CodedRepair, seq);
                let win = (
                    i.near(newest, self.ring),
                    i.pick(&[1u16, 2, 16, 32, 255, 256, 0, 257, 65_535]),
                    i.u16(),
                );
                let len = i.pick(&[0usize, 14, 15, 16, 200, MAX_SYMBOL_LEN, MAX_SYMBOL_LEN + 1]);
                let at = usize::from(i.u8());
                self.pure = false;
                w::repair(h, win, &noise_table()[at..at + len], k.as_ref())
            }
            2 => {
                let seq = i.near(self.next[2], 128);
                let h = self.header(i, PacketType::Feedback, seq);
                let n = i.pick(&[0usize, 1, 3, 64, 65, 170]);
                let (a, b) = (i.near(self.ours, self.ring), u32::from(i.u16()));
                let naks = (0..n as u32)
                    .map(|j| match i.more() {
                        true if n < 9 => (i.near(self.ours, self.ring), i.near(self.ours, self.ring)),
                        _ => (a.wrapping_add(b.wrapping_mul(j)), a.wrapping_add(b.wrapping_mul(j + 1))),
                    })
                    .collect();
                let f = Fb {
                    ack: i.near(self.ours, self.ring),
                    echo_seq: i.near(self.ours, self.ring),
                    echo_delay: i.pick(&[0u32, 100, 20_000, u32::MAX]),
                    loss_ppm: i.pick(&[0u32, 30_000, 200_000, 1_000_000, u32::MAX]),
                    burst_beyond: i.pick(&[0u16, 0, 300, 2_000, u16::MAX - 256, u16::MAX]),
                    naks,
                };
                w::feedback(h, &f, k.as_ref())
            }
            _ => {
                // The right tag over a header and a body of any kind.
                let kind = i.pick(&[
                    PacketType::Feedback,
                    PacketType::SourceData,
                    PacketType::CodedRepair,
                ]);
                let seq = i.near(newest, self.ring);
                let h = self.header(i, kind, seq);
                let n = usize::from(i.u8());
                let body = i.bytes(n).to_vec();
                if kind == PacketType::Feedback {
                    return w::headed(h, &body, k.as_ref());
                }
                self.pure = false;
                w::source(h, (i.u32(), i.u16(), i.u16()), &body, k.as_ref())
            }
        }
    }

    /// A repair as an honest peer makes it, over packets it has sent.
    fn repair(&mut self, i: &mut Input) -> Vec<u8> {
        let len = i.pick(&[1u16, 2, 4, 8, 32, 64, 256]);
        let back = u32::from(i.u8()) % 64;
        let base = self.next[0].wrapping_sub(back + u32::from(len));
        let mut sym = [0u8; MAX_SYMBOL_LEN];
        let (stream, seed) = (self.stream, i.u16());
        let n = encode_repair(base, len, seed, |q| Some(stream.packet(q)), &mut sym).unwrap();
        let mut h = w::header(PacketType::CodedRepair, i.u8() & 1, 1, self.next[1], self.now as u32);
        h.path_id = i.pick(&[0u8, 0, 0, 1]);
        self.next[1] = self.next[1].wrapping_add(1);
        w::repair(h, (base, len, seed), &sym[..n], self.k.as_ref())
    }

    /// A report as an honest receiver makes it.
    fn report(&mut self, i: &mut Input) -> Vec<u8> {
        let back = u32::from(i.u8());
        let ack = self.ours.wrapping_sub(back.min(self.ours));
        let mut at = ack;
        let naks = (0..i.u8() % 8)
            .map(|_| {
                let from = at.wrapping_add(u32::from(i.u8() % 8));
                let to = from.wrapping_add(u32::from(i.u8() % 4));
                at = to.wrapping_add(1);
                (from, to)
            })
            .collect();
        let f = Fb {
            ack,
            echo_seq: self.ours.wrapping_sub(1 + u32::from(i.u8() % 4)),
            echo_delay: 100,
            loss_ppm: i.pick(&[0u32, 10_000, 60_000, 300_000]),
            burst_beyond: i.pick(&[0u16, 0, 200, 1_000]),
            naks,
        };
        let mut h = w::header(PacketType::Feedback, 0, 1, self.next[2], self.now as u32);
        h.path_id = i.pick(&[0u8, 0, 0, 1]);
        self.next[2] = self.next[2].wrapping_add(1);
        w::feedback(h, &f, self.k.as_ref())
    }

    /// `d` with a few bytes or its length changed.
    fn spoil(i: &mut Input, d: &mut Vec<u8>) {
        for _ in 0..=i.u8() % 3 {
            let at = usize::from(i.u16()) % d.len().max(1);
            match i.u8() % 6 {
                0 => d.truncate(at),
                1 => d.extend_from_slice(&noise_table()[..at % 64]),
                2 if at < d.len() => d[at] = i.u8(),
                3 if d.len() > 24 => d[at % 24] = i.u8(),
                4 if d.len() > 24 => d[at % 24] ^= 1 << (at % 8),
                _ if at < d.len() => d[at] ^= 1 << (at % 8),
                _ => {}
            }
        }
    }

    /// Whether the session would take `d` from its peer.
    fn opens(&self, d: &[u8]) -> bool {
        let Some(c) = CommonHeader::decode(d) else {
            return false;
        };
        let head = match c.pkt_type {
            PacketType::Feedback => COMMON_HDR_LEN,
            PacketType::SourceData | PacketType::CodedRepair => MEDIA_HDR_LEN,
            _ => return false,
        };
        let end = head + usize::from(c.payload_len);
        if c.conn_id != 1 || d.len() < end + 16 {
            return false;
        }
        let mut aad = d[..head].to_vec();
        if c.pkt_type == PacketType::SourceData {
            aad[0] &= !1;
        }
        let tag = d[end..end + 16].try_into().unwrap();
        let mut body = d[head..end].to_vec();
        keys(1, 2).decrypt_in_place(1, c.seq, c.pkt_type as u8, &aad, &mut body, &tag)
    }

    /// Looks at a datagram the session sends.
    fn check_sent(&mut self, d: &[u8]) {
        let c = CommonHeader::decode(d).expect("a header");
        assert_eq!(c.conn_id, 2);
        let (head, tag) = match c.pkt_type {
            PacketType::Feedback => (COMMON_HDR_LEN, true),
            PacketType::SourceData | PacketType::CodedRepair => (MEDIA_HDR_LEN, true),
            PacketType::PathProbe => (COMMON_HDR_LEN, false),
            _ => panic!("sent {c:?}"),
        };
        let end = head + usize::from(c.payload_len);
        let Some(k) = self.k.as_ref().filter(|_| tag) else {
            assert_eq!(d.len(), end);
            return;
        };
        assert_eq!(d.len(), end + 16);
        let mut plain = d.to_vec();
        if c.pkt_type == PacketType::SourceData {
            plain[0] &= !1;
        }
        if self.nonces.len() < 2_000 {
            let h = hash(&plain);
            let before = self.nonces.insert((c.pkt_type as u8, c.path_id, c.seq), h);
            assert!(before.is_none_or(|b| b == h), "one nonce for two texts: {c:?}");
        }
        let (aad, body) = plain.split_at_mut(head);
        let (body, tag) = body.split_at_mut(end - head);
        let tag = (&*tag).try_into().unwrap();
        assert!(k.decrypt_in_place(2, c.seq, c.pkt_type as u8, aad, body, &tag), "{c:?}");
        if c.pkt_type == PacketType::Feedback {
            let f = FeedbackView::decode(body).expect("a report");
            for (lo, hi) in f.naks() {
                assert!(hi.wrapping_sub(lo) < 2_048, "asks for {lo}..={hi}");
            }
        }
    }

    fn serve(s: &mut Session, now: u64, batch: usize, seen: &mut impl FnMut(DeliveredPacket, &[u8])) -> Trace {
        let mut t = Trace::default();
        let mut out = [0u8; MAX_DATAGRAM_LEN];
        s.on_timer(now);
        let mut took = |m: DeliveredPacket, d: &[u8]| {
            seen(m, d);
            t.got.push((m.seq, m.sender_ts_us, m.delivery_us, m.len));
        };
        if batch == 0 {
            while s.recv_packet_with(now, &mut took).is_some() {}
        } else {
            while s.recv_batch_with(now, batch, &mut took) == batch {}
        }
        while let Some((path, n)) = s.poll_transmit(now, &mut out) {
            t.sent.push((path, out[..n].to_vec()));
        }
        t.due = s.next_timeout_us(now);
        t
    }

    /// Serves the session at one instant, as an engine does, until it has nothing
    /// left to do now.
    fn settle(&mut self, c: &mut Option<Counter>) {
        // (One turn asks for 256 missing packets at most, the next for more.)
        let most = 8 + self.ring as usize / 256;
        let mut idle = 0;
        for round in 0.. {
            assert!(idle < 4 && round < most, "always due at {}: {:?}", self.now, self.s.stats());
            let (now, batch) = (self.now, round % 3);
            let (stream, max) = (self.stream, self.s.config().max_payload);
            let mut last = self.last;
            let pure = self.pure;
            let mut seen = |m: DeliveredPacket, d: &[u8]| {
                assert_eq!(m.len, d.len());
                assert!(m.len <= max && m.frag_idx < m.frag_count);
                if let Some(last) = last {
                    let ahead = m.seq.wrapping_sub(last);
                    // (A window that starts again is ahead of what it waited for, not of
                    // what was delivered last.)
                    assert!(ahead != 0 && ahead < (1 << 31) + (1 << 16), "{} after {last}", m.seq);
                }
                last = Some(m.seq);
                if pure {
                    let (meta, body) = stream.packet(m.seq);
                    let is = (m.frame_id, m.frag_idx, m.frag_count, m.sender_ts_us);
                    let was = (meta.frame_id, meta.frag_idx, meta.frag_count, meta.timestamp_us);
                    assert_eq!(is, was, "packet {}", m.seq);
                    assert!(d == body, "packet {} was changed, {m:?}", m.seq);
                }
            };
            let s = &mut self.s;
            let mut t = Trace::default();
            let mut f = || t = Self::serve(s, now, batch, &mut seen);
            let cost = match c {
                Some(c) => c.of(f),
                None => {
                    f();
                    0
                }
            };
            tell!("{now}: served, {} out, {} delivered, due {:?}, {cost} instructions", t.sent.len(), t.got.len(), t.due);
            self.last = last;
            self.r.total_turns += cost;
            let did = (t.sent.len() + t.got.len()) as u64;
            self.r.worst_turn = self.r.worst_turn.max(cost / (8 + did));
            if let Some(twin) = &mut self.twin {
                let other = Self::serve(twin, now, batch, &mut |_, _| ());
                assert!(t == other, "a stranger was heard at {now}:\n{t:?}\n{other:?}");
            }
            self.r.delivered += t.got.len() as u64;
            self.r.sent += t.sent.len() as u64;
            for (_, d) in &t.sent {
                self.r.sent_bytes += d.len() as u64;
                self.check_sent(d);
                let h = CommonHeader::decode(d).unwrap();
                if h.pkt_type == PacketType::SourceData && h.seq.wrapping_sub(self.ours) < 1 << 31 {
                    self.ours = h.seq.wrapping_add(1);
                }
            }
            if t.due.is_none_or(|d| d > now) {
                break;
            }
            idle += usize::from(did == 0);
        }
        let sessions = 1 + self.twin.is_some() as isize;
        let held = (live() - self.base) / sessions;
        if self.frame == 0 {
            self.r.held = self.r.held.max(held);
        }
        let most = (6 << 20) + self.ring as isize * 3_400;
        assert!(held < most, "{held} bytes held, a ring of {}", self.ring);
    }

    /// Goes on for `us` as an engine does that is woken only when it asked to be.
    fn run(&mut self, c: &mut Option<Counter>, us: u64) {
        self.settle(c);
        let (from, end) = (self.now, self.now + us);
        // Wakes that nothing came of.
        let (mut wakes, mut turns) = (0u64, 0);
        while wakes < 400 && turns < 2_000 {
            turns += 1;
            let due = self.s.next_timeout_us(self.now).unwrap_or(u64::MAX);
            if due >= end {
                break;
            }
            assert!(due > self.now);
            self.now = due;
            let before = self.r.sent + self.r.delivered;
            self.settle(c);
            wakes += u64::from(self.r.sent + self.r.delivered == before);
        }
        // 400 wakes in less than 2 ms are no timers of media.
        assert!(wakes < 400 || self.now - from > 2_000, "{wakes} wakes from {from} to {}", self.now);
        if self.s.next_timeout_us(self.now).is_none_or(|due| due >= end) {
            self.now = end;
        }
        self.settle(c);
    }
}

/// A session, its peer that holds the keys and may break any rule, and strangers.
pub fn one_session(data: &[u8], c: &mut Option<Counter>) -> Report {
    let i = &mut Input(data);
    let mut b = Bench::new(i);
    // The next number of the honest stream follows whatever was sent before.
    let mut steps = 0;
    while i.more() && steps < 600 {
        steps += 1;
        match i.u8() % 24 {
            0..=5 => {
                // A run of the stream, with a few left out or in another order.
                let n = u32::from(i.u8() % 48) + 1;
                let (skip, how) = (i.u8(), i.u8());
                for j in 0..n {
                    let j = match how % 8 {
                        0 => n - 1 - j,
                        1 => j ^ 1,
                        _ => j,
                    };
                    if skip != 0 && mix(j ^ u32::from(skip)) % 256 < u64::from(skip) / 2 {
                        continue;
                    }
                    let path = u8::from(how % 8 == 2 && j % 2 == 1);
                    let seq = b.next[0].wrapping_add(j);
                    let d = b.stream.source(1, seq, path, b.k.as_ref());
                    b.give_new(c, d);
                }
                b.next[0] = b.next[0].wrapping_add(n);
            }
            6 => {
                // One that was left out, or somewhere else in the stream.
                let seq = i.near(b.next[0].wrapping_sub(16), b.ring);
                let mut d = b.stream.source(1, seq, 0, b.k.as_ref());
                d[0] |= i.u8() & 1;
                b.give_new(c, d);
                if i.rarely(8) {
                    b.next[0] = seq.wrapping_add(1);
                }
            }
            7..=9 => {
                let d = b.repair(i);
                b.give_new(c, d);
            }
            10 | 11 => {
                let d = b.report(i);
                b.give_new(c, d);
            }
            12..=14 => {
                let d = b.wild(i);
                for _ in 0..=i.u8() / 128 * 3 {
                    b.give(c, &d, true);
                }
                if b.k.is_none() || b.s.last_arrival() != Arrival::Unproven {
                    b.note(d);
                }
            }
            15 => {
                // Anything at all.
                let n = usize::from(i.u8());
                let mut d = i.bytes(n).to_vec();
                if d.len() >= COMMON_HDR_LEN {
                    d[0] = 1 << 6 | (d[0] & 0x3F);
                    d[4..8].copy_from_slice(&1u32.to_be_bytes());
                    if d[0] >> 3 & 7 == 4 && b.k.is_some() {
                        d[0] ^= 1 << 3;
                    }
                }
                b.give(c, &d, false);
            }
            16 | 17 if !b.log.is_empty() => {
                // One of the peer's, changed on the way.
                let at = usize::from(i.u8()) % b.log.len();
                let mut d = b.log[at].0.clone();
                Bench::spoil(i, &mut d);
                // (Probes are believed within bounds: a test of their own.)
                let probe = d.first().is_some_and(|b| b >> 3 & 7 == 4);
                if b.k.is_none() || !(probe || b.opens(&d)) {
                    b.give(c, &d, false);
                }
            }
            18 if !b.log.is_empty() => {
                // One of the peer's again. (A source packet counts as received.)
                let at = usize::from(i.u8()) % b.log.len();
                let (mut d, far) = b.log[at].clone();
                let kind = usize::from(d[0] >> 3 & 7);
                d[0] ^= u8::from(kind == 0) & i.u8();
                if b.far[kind] - far[kind] < (27 << 27) - (1 << 20) {
                    b.give(c, &d, kind == 0 || b.k.is_none());
                    assert!(b.k.is_none() || b.s.last_arrival() == Arrival::Unproven);
                }
            }
            19 => {
                // The same peer, but of a session that is over.
                let seq = b.next[0].wrapping_add(u32::from(i.u8()));
                let d = b.stream.source(1, seq, 0, Some(&b.old));
                b.give(c, &d, false);
            }
            20 => {
                let n = i.pick(&[1usize, 1_000, 20_000, 200_000]);
                for _ in 0..=i.u8() % 4 {
                    let p = i.pick(&[Priority::Ref, Priority::Idr, Priority::Audio]);
                    let body = vec![b.frame as u8; n];
                    let a = b.s.send_frame(b.now, b.frame, p, &body);
                    if let Some(twin) = &mut b.twin {
                        assert_eq!(a, twin.send_frame(b.now, b.frame, p, &body));
                    }
                    b.frame += 1;
                }
            }
            21 => {
                let us = i.step(b.s.latency_us());
                b.run(c, us);
            }
            _ => {
                b.now += i.step(b.s.latency_us());
                b.settle(c);
            }
        }
    }
    b.settle(c);
    b.run(c, 200_000);
    b.r
}

// ----- Two sessions and a hostile network -----

/// How long a datagram is on its way.
const OWD: u64 = 5_000;
const FRAME_US: u64 = 10_000;

struct End {
    s: Session,
    frame: u32,
    /// What was sent and what has arrived, by packet number.
    sent: BTreeMap<u32, (u32, u64)>,
    got: BTreeMap<u32, u64>,
    last: Option<u32>,
}

/// `(when, order, to, bytes)`.
type OnTheWay = Vec<(u64, u64, usize, Vec<u8>)>;

/// Two pairs of sessions with the same numbers and other keys. The first is the one
/// in question; the second is there for its datagrams.
struct Link {
    ends: Vec<End>,
    way: OnTheWay,
    order: u64,
    now: u64,
    log: Vec<Vec<Vec<u8>>>,
    base: isize,
    r: Report,
}

impl Link {
    fn new(cfg: SessionConfig) -> Self {
        let base = live();
        let ends = (0..4u8)
            .map(|n| {
                let (own, peer) = (n + 1, (n ^ 1) + 1);
                let mut s = Session::new(SessionConfig {
                    // Both ends of both pairs have the same number.
                    local_conn_id: 1,
                    peer_conn_id: 1,
                    crypto: Some(keys(own, peer)),
                    ..cfg.clone()
                });
                s.paths_mut().add_or_update(0, addr(0), 1);
                s.seed_rtt_us(2 * OWD);
                End {
                    s,
                    frame: 0,
                    sent: BTreeMap::new(),
                    got: BTreeMap::new(),
                    last: None,
                }
            })
            .collect();
        Self {
            ends,
            way: Vec::new(),
            order: 0,
            now: 1_000,
            log: vec![Vec::new(); 4],
            base,
            r: Report::default(),
        }
    }

    fn body(end: usize, frame: u32) -> &'static [u8] {
        let h = mix(frame ^ (end as u32) << 20);
        let len = [90, 1_316, 4_000, 6_000][h as usize % 4];
        &noise_table()[(h >> 8) as usize % 2_000..][..len]
    }

    /// One millisecond: a frame every ten, and whatever `net` makes of each
    /// datagram of the first pair.
    fn step(&mut self, c: &mut Option<Counter>, net: &mut impl FnMut(&mut Self, usize, Vec<u8>)) {
        let now = self.now;
        let mut out = [0u8; MAX_DATAGRAM_LEN];
        for n in 0..4 {
            let e = &mut self.ends[n];
            if now % FRAME_US == 1_000 {
                let first = e.sent.last_key_value().map_or(0, |(s, _)| s + 1);
                let prio = [Priority::Ref, Priority::Audio, Priority::Idr][e.frame as usize % 3];
                if let Some(count) = e.s.send_frame(now, e.frame, prio, Self::body(n, e.frame)) {
                    for q in 0..count as u32 {
                        e.sent.insert(first + q, (e.frame, now));
                    }
                }
                e.frame += 1;
            }
            for round in 0.. {
                assert!(round < 8, "end {n} is always due at {now}");
                e.s.on_timer(now);
                let (peer, got, last) = (n ^ 1, &mut e.got, &mut e.last);
                let took = |m: DeliveredPacket, d: &[u8]| {
                    let body = Self::body(peer, m.frame_id);
                    let at = usize::from(m.frag_idx) * 1_316;
                    assert!(d == &body[at..body.len().min(at + 1_316)], "{m:?} was changed");
                    assert_eq!(usize::from(m.frag_count), body.len().div_ceil(1_316));
                    assert!(last.is_none_or(|l| l < m.seq), "{} after {last:?}", m.seq);
                    *last = Some(m.seq);
                    got.insert(m.seq, now);
                };
                e.s.recv_batch_with(now, usize::MAX, took);
                let mut sent = Vec::new();
                while let Some((_, len)) = e.s.poll_transmit(now, &mut out) {
                    sent.push(out[..len].to_vec());
                }
                let due = e.s.next_timeout_us(now);
                self.r.sent += sent.len() as u64;
                for d in sent {
                    if self.log[n].len() < 4_096 {
                        self.log[n].push(d.clone());
                    }
                    self.way.push((now + OWD, self.order, (n ^ 1) | 1 << 8, d));
                    self.order += 1;
                }
                if due.is_none_or(|d| d > now) {
                    break;
                }
            }
        }
        // What leaves now goes through the hands of the network at once.
        let fresh: Vec<_> = self.way.extract_if(.., |d| d.2 >> 8 != 0).collect();
        for (at, order, to, d) in fresh {
            let to = to & 0xFF;
            if to < 2 {
                net(self, to, d);
            } else {
                self.way.push((at, order, to, d));
            }
        }
        self.now += 1_000;
        let now = self.now;
        let mut due: Vec<_> = self.way.extract_if(.., |d| d.0 <= now).collect();
        due.sort_by_key(|d| (d.0, d.1));
        for (_, _, to, mut d) in due {
            let s = &mut self.ends[to].s;
            let kind = d.first().map_or(7, |b| b >> 3 & 7) as usize;
            let mut f = || {
                s.on_datagram(now, &mut d);
            };
            let cost = match c {
                Some(c) => c.of(f),
                None => {
                    f();
                    0
                }
            };
            self.r.datagrams += 1;
            self.r.total += cost;
            self.r.worst[kind] = self.r.worst[kind].max(cost);
        }
        let held = live() - self.base;
        self.r.held = self.r.held.max(held);
        assert!(held < 48 << 20, "{held} bytes held");
    }

    fn send(&mut self, to: usize, after: u64, d: Vec<u8>) {
        self.way.push((self.now + OWD + after, self.order, to, d));
        self.order += 1;
    }

    /// Whether everything sent from `from` until `to` has arrived, `late` at most
    /// after it would have over an honest network.
    fn arrived(&self, from: u64, to: u64, late: u64) {
        for n in 0..2 {
            let got = &self.ends[n].got;
            let sent = self.ends[n ^ 1].sent.iter().filter(|p| (from..to).contains(&p.1 .1));
            let (mut all, mut lost, mut behind) = (0, Vec::new(), 0);
            for (seq, &(_, at)) in sent {
                all += 1;
                match got.get(seq) {
                    None => lost.push(*seq),
                    Some(t) => behind = behind.max(t - at),
                }
            }
            let most = self.ends[n].s.latency_us() + OWD + late;
            assert!(all > 0, "nothing was sent");
            assert!(lost.is_empty(), "end {n} lacks {} of {all} packets: {lost:?}", lost.len());
            assert!(behind <= most, "end {n} got a packet {behind} us after it was sent");
        }
    }
}

fn link(i: &mut Input) -> Link {
    let latency = i.pick(&[60_000u64, 120_000, 30_000]);
    let base = match i.u8() % 3 {
        0 => SessionConfig::broadcast_video(latency),
        1 => SessionConfig::mesh_video(latency),
        _ => SessionConfig {
            latency_us: latency,
            ..SessionConfig::default()
        },
    };
    Link::new(SessionConfig {
        ring_slots: i.pick(&[1_024usize, 256, 8_192]),
        feedback: i.pick(&[FeedbackMode::Steady, FeedbackMode::OnChange]),
        repair_timing: i.pick(&[RepairTiming::Spread, RepairTiming::FrameEnd]),
        max_bw_bps: 125_000_000,
        ..base
    })
}

/// Something for `to` that is not what its peer sends it now.
fn foreign(l: &Link, i: &mut Input, to: usize, d: &[u8]) -> Vec<u8> {
    let from = match i.u8() % 4 {
        // One of its peer's from before, its own, or one of another session's.
        0 | 1 => to ^ 1,
        2 => to,
        _ => 2 + usize::from(i.u8() % 2),
    };
    let log = &l.log[from];
    let mut f = match usize::from(i.u16()) {
        _ if log.is_empty() => d.to_vec(),
        at => log[at % log.len()].clone(),
    };
    if i.rarely(3) {
        Bench::spoil(i, &mut f);
    }
    f
}

/// A network that reads, changes, withholds, delays, repeats and swaps for a while
/// and is honest afterwards.
pub fn middle(data: &[u8], c: &mut Option<Counter>) -> Report {
    let i = &mut Input(data);
    let mut l = link(i);
    // The playout clock goes by the first 16 frames. Held up on the way they make the
    // stream play later by as much, for long after: so most links begin well, and the
    // others are asked for less.
    // (A datagram is held up for 262 ms at most, and may be one that is sent again half a
    // second after the first time.)
    let late = if i.rarely(4) { 780_000 } else { 5_000 };
    if late == 5_000 {
        for _ in 0..200 {
            l.step(c, &mut |l: &mut Link, to, d| l.send(to, 0, d));
        }
    }
    let mut ms = 0;
    while i.more() && ms < 400 {
        ms += 1;
        l.step(c, &mut |l: &mut Link, to, mut d| match i.u8() % 16 {
            0 => {}
            1 => {
                Bench::spoil(i, &mut d);
                l.send(to, 0, d);
            }
            2 => l.send(to, u64::from(i.u16()) * 4, d),
            3 => {
                l.send(to, 0, d.clone());
                l.send(to, u64::from(i.u8()) * 200, d);
            }
            4 => {
                d[0] ^= 1;
                l.send(to, 0, d);
            }
            5 => {
                let f = foreign(l, i, to, &d);
                l.send(to, 0, f);
            }
            6 => {
                let f = foreign(l, i, to, &d);
                l.send(to, 0, f);
                l.send(to, 0, d);
            }
            _ => l.send(to, 0, d),
        });
    }
    // One second to come round, half a second that has to be as if nothing had been.
    let settled = l.now + 1_000_000;
    let end = settled + 500_000;
    let played = end + l.ends[0].s.latency_us() + OWD + late;
    while l.now < played + 100_000 {
        l.step(c, &mut |l: &mut Link, to, d| l.send(to, 0, d));
    }
    l.arrived(settled, end, late);
    l.r
}

/// A network that adds datagrams of its own and touches none: nobody notices.
pub fn inject(data: &[u8], c: &mut Option<Counter>) -> Report {
    let i = &mut Input(data);
    let mut l = link(i);
    let mut ms = 0;
    while (i.more() && ms < 400) || ms == 0 {
        ms += 1;
        l.step(c, &mut |l: &mut Link, to, d| {
            for _ in 0..i.u8() % 4 {
                let f = foreign(l, i, to, &d);
                l.send(to, 0, f);
            }
            l.send(to, 0, d);
        });
    }
    let end = l.now;
    while l.now < end + 400_000 {
        l.step(c, &mut |l: &mut Link, to, d| l.send(to, 0, d));
    }
    l.arrived(0, end, 3_000);
    l.r
}

const _: () = assert!(MAX_WINDOW == 256);
