//! A listener and a caller on real sockets with a hostile network between them, and
//! strangers at addresses of their own: the scripts of
//! `wavey-rt-core/tests/support/hostile_input.rs` one level up, with the handshake,
//! the address changes and the forwarding between shards. Used by
//! `tests/hostile_input.rs` and by `tools/hostile-input`.
//!
//! The engines are told a time of the script's own, so an input takes no longer than
//! the work it makes. What has to hold:
//!
//! * no pass of an engine fails, panics or asks for the next one at once for ever;
//! * nobody gets more bytes than he has sent before his address is proved, and
//!   strangers nothing but answers to hellos;
//! * media that arrives is what was sent;
//! * when the network is honest again the caller is connected, and media flows both
//!   ways without a loss.
#![allow(dead_code)]

use super::hostile::{live, noise, Counter};
use super::hostile_input::Report;
use std::collections::{BTreeMap, HashSet};
use std::net::{SocketAddr, UdpSocket};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use wavey_rt_core::wire::{CommonHeader, PacketType};
use wavey_rt_core::{DeliveredPacket, DeliveryMode, Priority, SessionConfig, SessionCrypto};
use wavey_rt_mio::{AdmissionLimits, Engine, EngineConfig, IoBackend, ShardGroup};

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn u8(&mut self) -> u8 {
        let Some((&b, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        b
    }
    fn u16(&mut self) -> usize {
        usize::from(self.u8()) << 8 | usize::from(self.u8())
    }
}

/// The addresses the listener sees: the caller's, where the caller may move to, and
/// strangers'.
const BACKS: usize = 5;
const MS: Duration = Duration::from_millis(1);
const FRAG: usize = 1_316;

fn body(end: usize, frame: u32) -> &'static [u8] {
    static T: OnceLock<Vec<u8>> = OnceLock::new();
    let t = T.get_or_init(|| noise(0x5EED, 12_000));
    let h = (frame ^ (end as u32) << 24).wrapping_mul(0x9E37_79B1) >> 8;
    &t[h as usize % 4_000..][..[60, 1_316, 3_000, 7_000][(h >> 14) as usize % 4]]
}

fn socket() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_nonblocking(true).unwrap();
    s
}

/// Changes a few bytes of `d`, or its length.
fn spoil(i: &mut Input, d: &mut Vec<u8>) {
    for _ in 0..=i.u8() % 3 {
        let at = i.u16() % d.len().max(1);
        match i.u8() % 6 {
            0 => d.truncate(at),
            1 => d.resize(d.len() + at % 64, 7),
            2 if at < d.len() => d[at] = i.u8(),
            // The headers more often than the rest.
            3 if d.len() > 92 => d[at % 92] = i.u8(),
            4 if d.len() > 92 => d[at % 92] ^= 1 << (at / 92 % 8),
            _ if at < d.len() => d[at] ^= 1 << (at % 8),
            _ => {}
        }
    }
}

/// With `TELL`: a datagram, when, and where it goes.
fn tell(ms: u64, way: std::fmt::Arguments, d: &[u8]) {
    if super::hostile_input::TELL.load(std::sync::atomic::Ordering::Relaxed) {
        println!("{ms} ms, {way}: {} bytes, {:?}", d.len(), CommonHeader::decode(d));
    }
}

struct World {
    lst: Vec<Engine>,
    own: Engine,
    at: SocketAddr,
    /// What the caller takes for the listener, and somebody else who writes to it.
    front: UdpSocket,
    other: UdpSocket,
    backs: Vec<UdpSocket>,
    /// Through which of `backs` the caller is seen now, and which have carried its
    /// datagrams.
    seen_at: usize,
    honest: [bool; BACKS],
    gave: [u64; BACKS],
    got: [u64; BACKS],
    /// Datagrams of the caller and the listener so far, and its hello.
    log: [Vec<Vec<u8>>; 2],
    /// The caller's that never arrived.
    withheld: Vec<Vec<u8>>,
    hello: Vec<u8>,
    now: Instant,
    ms: u64,
    call: u32,
    /// Sessions that have sent media to the listener.
    answered: HashSet<(usize, u32)>,
    frame: [u32; 2],
    /// `[direction][frame]`: when it was sent, and the fragments that came.
    sent: [BTreeMap<u32, u64>; 2],
    came: [BTreeMap<u32, usize>; 2],
    r: Report,
}

impl World {
    fn new(i: &mut Input) -> Option<Self> {
        let (how, limits, io) = (i.u8(), i.u8(), i.u8());
        let mut config = EngineConfig::default();
        if limits % 3 == 0 {
            config.admission = AdmissionLimits::default();
            config.admission.max_sessions = 12;
            config.admission.max_unproven = 6;
            config.handshake_queue = 16;
        }
        config.shard_kernel_steering = how & 1 == 0;
        config.io = [IoBackend::Epoll, IoBackend::Epoll, IoBackend::Uring][usize::from(io % 3)];
        let count = 1 + usize::from(how >> 1 & 1);
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let open = |config: &EngineConfig| {
            let group = ShardGroup::bind(any, count, config)?;
            (0..count).map(|n| group.open_engine(n)).collect::<std::io::Result<Vec<_>>>()
        };
        let mut lst = open(&config)
            .or_else(|_| {
                // No io_uring here.
                config.io = IoBackend::Epoll;
                open(&config)
            })
            .expect("a listener");
        let psk = how >> 2 & 3 == 3;
        let cfg = |a: u8, b: u8| SessionConfig {
            crypto: psk.then(|| SessionCrypto::from_keys([a; 32], [b; 32])),
            delivery_mode: [DeliveryMode::Tsbpd, DeliveryMode::Immediate][usize::from(how >> 4 & 1)],
            latency_us: 80_000,
            ..SessionConfig::default()
        };
        for l in &mut lst {
            if how >> 5 == 7 && count == 1 {
                l.set_single_listener(cfg(1, 2));
            } else {
                l.set_listen_config(cfg(1, 2));
            }
        }
        let at = lst[0].local_addr();
        let (front, other) = (socket(), socket());
        let mut own = Engine::open(any, &EngineConfig::default()).unwrap();
        let now = Instant::now();
        let call = own.connect(now, front.local_addr().unwrap(), cfg(2, 1));
        Some(Self {
            lst,
            own,
            at,
            front,
            other,
            backs: (0..BACKS).map(|_| socket()).collect(),
            seen_at: 0,
            honest: [true, false, false, false, false],
            gave: [0; BACKS],
            got: [0; BACKS],
            log: [Vec::new(), Vec::new()],
            withheld: Vec::new(),
            hello: Vec::new(),
            now,
            ms: 0,
            call,
            answered: HashSet::new(),
            frame: [0; 2],
            sent: Default::default(),
            came: Default::default(),
            r: Report::default(),
        })
    }

    fn arrive(came: &mut BTreeMap<u32, usize>, end: usize, m: DeliveredPacket, d: &[u8]) {
        let all = body(end, m.frame_id);
        let at = usize::from(m.frag_idx) * FRAG;
        assert!(d == &all[at..all.len().min(at + FRAG)], "{m:?} was changed");
        *came.entry(m.frame_id).or_default() += 1;
    }

    /// One pass after the other until every engine wants to sleep.
    fn serve(&mut self) {
        let now = self.now;
        // Twice: what one shard read for another is taken now, not after what comes
        // in the next millisecond.
        let shards = self.lst.len();
        for n in (0..shards).cycle().take(shards * shards) {
            let l = &mut self.lst[n];
            for round in 0.. {
                l.service(now).unwrap();
                let (answered, came) = (&mut self.answered, &mut self.came[0]);
                while l.drain_ready(now, 64, usize::MAX, |id, m, d| {
                    answered.insert((n, id));
                    Self::arrive(came, 1, m, d);
                }) != 0
                {}
                while l.pop_accepted().is_some() || l.pop_expired().is_some() {}
                if l.next_timeout(now).is_none_or(|t| !t.is_zero()) {
                    break;
                }
                assert!(round < 5_000, "listener {n} is always due");
            }
        }
        for round in 0.. {
            self.own.service(now).unwrap();
            let came = &mut self.came[1];
            while self.own.drain_ready(now, 64, usize::MAX, |_, m, d| Self::arrive(came, 0, m, d)) != 0 {}
            if self.own.next_timeout(now).is_none_or(|t| !t.is_zero()) {
                break;
            }
            assert!(round < 5_000, "the caller is always due");
        }
    }

    fn give(&mut self, back: usize, d: &[u8]) {
        self.r.datagrams += 1;
        tell(self.ms, format_args!("{back} to the listener"), d);
        if self.backs[back].send_to(d, self.at).is_ok() {
            self.gave[back] += d.len() as u64;
        }
    }

    fn answer(&mut self, from_front: bool, d: &[u8]) {
        self.r.datagrams += 1;
        tell(self.ms, format_args!("to the caller ({from_front})"), d);
        let s = if from_front { &self.front } else { &self.other };
        let _ = s.send_to(d, self.own.local_addr());
    }

    /// What strangers send in this millisecond.
    fn strangers(&mut self, i: &mut Input, heard: [usize; 2]) {
        let log = heard.map(|n| n.max(1));
        let what = i.u8();
        if what < 96 {
            return;
        }
        let back = 2 + usize::from(what) % (BACKS - 2);
        let pick = |w: &Self, end: usize, i: &mut Input| {
            let at = i.u16() % log[end];
            w.log[end].get(..heard[end]).and_then(|l| l.get(at)).cloned().unwrap_or_default()
        };
        match i.u8() % 8 {
            // Hellos: many callers, at one address, some of them malformed.
            0 | 1 if !self.hello.is_empty() => {
                let bad = i.u8() % 4 == 0;
                for n in 0..1 + i.u8() % 40 {
                    let mut d = self.hello.clone();
                    let id = u32::from(n) + 1 + (u32::from(what) << 8);
                    let at = d.len().min(88);
                    if d.len() >= 92 {
                        d[at..at + 4].copy_from_slice(&id.to_be_bytes());
                    }
                    if bad {
                        spoil(i, &mut d);
                    }
                    self.give(back, &d);
                }
            }
            // The caller's own hello from elsewhere, or once more from its address.
            2 => {
                let d = self.hello.clone();
                self.give(if what & 8 == 0 { back } else { self.seen_at }, &d);
            }
            // Datagrams of the session, as they were or changed.
            3 | 4 => {
                let mut d = pick(self, 0, i);
                if i.u8() % 2 == 0 {
                    spoil(i, &mut d);
                }
                // The address may be written by anybody, too.
                self.give(if what & 8 == 0 { back } else { self.seen_at }, &d);
            }
            5 => {
                let mut d = pick(self, 1, i);
                if i.u8() % 2 == 0 {
                    spoil(i, &mut d);
                }
                match what & 24 {
                    24 => self.give(back, &d),
                    to => self.answer(to == 0, &d),
                }
            }
            // One that is new to the listener, after one of its kind that is newer: it
            // is taken, and nobody is followed. (A report: a packet is sent again before
            // long, and the first is only a repeat then. And only of a session that has
            // opened one: a caller that tries another answer seals with other keys.)
            6 => {
                let of = |d: &[u8]| {
                    CommonHeader::decode(d).map(|h| ((h.pkt_type, h.conn_id, h.path_id), h.seq))
                };
                let opened = |(kind, id, _): (PacketType, u32, u8)| {
                    self.lst.iter().filter_map(|l| l.stats(id)).any(|s| match kind {
                        PacketType::SourceData => s.pkts_recv > 0,
                        PacketType::Feedback => s.feedback_recv > 0,
                        _ => false,
                    })
                };
                let had: Vec<_> = self.log[0][..heard[0]].iter().rev().take(200).map(|d| of(d)).collect();
                if let Some(at) = self.withheld.iter().rposition(|w| {
                    let w = of(w).unwrap();
                    opened(w.0) && had.iter().flatten().any(|d| d.0 == w.0 && d.1 > w.1)
                }) {
                    let d = self.withheld.swap_remove(at);
                    self.give(back, &d);
                }
            }
            _ => {
                let n = usize::from(i.u8());
                let mut d: Vec<u8> = (0..n).map(|_| i.u8()).collect();
                if d.len() > 8 && !self.log[0].is_empty() {
                    d[0] = 1 << 6 | d[0] & 0x3F;
                    let id: [u8; 4] = self.log[0].last().unwrap()[4..8].try_into().unwrap();
                    d[4..8].copy_from_slice(&id);
                }
                self.give(back, &d);
            }
        }
    }

    /// One millisecond. `i`: what the network does; honest without.
    fn step(&mut self, mut i: Option<&mut Input>) {
        self.now += MS;
        self.ms += 1;
        if self.ms % 10 == 0 {
            let (now, at) = (self.now, self.ms);
            let f = self.frame[1];
            if self.own.is_connected(self.call)
                && self.own.send_frame(now, self.call, f, Priority::Ref, body(1, f)).is_some()
            {
                self.sent[0].insert(f, at);
                self.frame[1] += 1;
            }
            let f = self.frame[0];
            let mut any = false;
            for &(n, id) in &self.answered {
                any |= self.lst[n].send_frame(now, id, f, Priority::Ref, body(0, f)).is_some();
            }
            if any {
                self.sent[1].insert(f, at);
                self.frame[0] += 1;
            }
        }
        self.serve();
        let heard = [self.log[0].len(), self.log[1].len()];
        let mut buf = [0u8; 2_048];
        // From the caller to the listener.
        while let Ok(n) = self.front.recv(&mut buf) {
            let mut d = buf[..n].to_vec();
            let hello = CommonHeader::decode(&d).unwrap().pkt_type == PacketType::Handshake;
            if hello && self.hello.is_empty() {
                self.hello.clone_from(&d);
            }
            let at = self.seen_at;
            let what = i.as_mut().map_or(255, |i| i.u8());
            // (One that comes from elsewhere before the caller's own is the caller's
            // newest: it is followed there, until the next. So strangers have none that
            // was withheld or changed, or came in this millisecond.)
            if self.log[0].len() < 2_048 && !hello && what > 15 {
                self.log[0].push(d.clone());
            }
            match what {
                0..=7 if hello => {}
                0..=7 => self.withheld.push(d),
                8..=15 => {
                    spoil(i.as_mut().unwrap(), &mut d);
                    self.give(at, &d);
                }
                16..=19 if !hello => {
                    // The caller's address changes.
                    self.seen_at ^= 1;
                    self.honest[self.seen_at] = true;
                    self.give(self.seen_at, &d);
                }
                20..=27 => {
                    self.give(at, &d);
                    self.give(at, &d);
                }
                _ => self.give(at, &d),
            }
        }
        // And back.
        for back in 0..BACKS {
            while let Ok(n) = self.backs[back].recv(&mut buf) {
                self.got[back] += n as u64;
                tell(self.ms, format_args!("listener to {back}"), &buf[..n]);
                assert!(
                    self.honest[back] || self.got[back] <= self.gave[back],
                    "a stranger got {} bytes for {}",
                    self.got[back],
                    self.gave[back]
                );
                if !self.honest[back] {
                    let h = CommonHeader::decode(&buf[..n]);
                    assert!(h.is_some_and(|h| h.pkt_type == PacketType::Handshake), "{back} got {h:?}");
                    continue;
                }
                let mut d = buf[..n].to_vec();
                if self.log[1].len() < 2_048 {
                    self.log[1].push(d.clone());
                }
                match i.as_mut().map_or(255, |i| i.u8()) {
                    0..=7 => {}
                    8..=15 => {
                        spoil(i.as_mut().unwrap(), &mut d);
                        self.answer(true, &d);
                    }
                    16..=23 => {
                        self.answer(true, &d);
                        self.answer(false, &d);
                    }
                    _ => self.answer(true, &d),
                }
            }
        }
        if let Some(i) = i {
            self.strangers(i, heard);
        }
    }

    /// Whether a frame of the last half second has arrived, in both directions.
    fn flows(&self) -> bool {
        (0..2).all(|way| {
            let sent = self.sent[way].iter().rev();
            sent.take_while(|f| f.1 + 500 > self.ms).any(|(f, _)| self.came[way].contains_key(f))
        })
    }

    fn arrived(&self, from: u64, to: u64) {
        for (way, end) in [(0, 1), (1, 0)] {
            let sent = self.sent[way].iter().filter(|f| (from..to).contains(f.1));
            let (mut n, mut lost) = (0, Vec::new());
            for (&f, _) in sent {
                n += 1;
                let whole = body(end, f).len().div_ceil(FRAG);
                if self.came[way].get(&f).copied().unwrap_or(0) < whole {
                    lost.push(f);
                }
            }
            assert!(n >= (to - from) / 10 - 1, "way {way}: {n} frames sent");
            assert!(lost.is_empty(), "way {way}: {} of {n} frames lost: {lost:?}", lost.len());
        }
    }
}

/// See the head of this file.
pub fn engines(data: &[u8], c: &mut Option<Counter>) -> Report {
    let i = &mut Input(data);
    let before = live();
    let Some(mut w) = World::new(i) else {
        return Report::default();
    };
    let mut ms = 0;
    while !i.0.is_empty() && ms < 400 {
        ms += 1;
        match c {
            Some(c) => {
                let given = w.r.datagrams;
                let cost = c.of(|| w.step(Some(i)));
                w.r.total_turns += cost;
                w.r.worst_turn = w.r.worst_turn.max(cost / (8 + w.r.datagrams - given));
            }
            None => w.step(Some(i)),
        }
        let held = live() - before;
        w.r.held = w.r.held.max(held);
        assert!(held < 80 << 20, "{held} bytes held");
    }
    // Until media flows both ways again. That takes a second where the listener was full,
    // and four round trips for each answer the caller tries that is not the listener's.
    let end = w.ms;
    while w.ms < end + 1_000 || !w.flows() {
        w.step(None);
        assert!(w.ms < end + 20_000, "no media for 20 seconds");
    }
    w.r.back_ms = w.ms - end;
    // Then half a second that has to be as if nothing had been.
    let settled = w.ms + 500;
    while w.ms < settled + 700 {
        w.step(None);
    }
    w.arrived(settled, settled + 500);
    w.r.delivered = w.came.iter().map(|c| c.len() as u64).sum();
    w.r
}
