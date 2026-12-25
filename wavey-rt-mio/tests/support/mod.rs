//! Engines on loopback sockets with a simulated clock.
//!
//! The clock moves only between two steps. A step moves datagrams until each
//! engine has read all of them, so a slow machine does not change a result.
#![allow(dead_code)]

use mio::{Poll, Token};
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use wavey_rt_core::{Priority, SessionConfig};
use wavey_rt_mio::{Engine, Event, RoomKeys};

pub const MS: Duration = Duration::from_millis(1);
pub const SEC: Duration = Duration::from_secs(1);

pub fn keys(room: u8) -> RoomKeys {
    RoomKeys {
        psk: [room; 32],
        hello: [room ^ 0x80; 32],
    }
}

pub fn cfg() -> SessionConfig {
    RoomKeys::session_config(40_000)
}

pub struct Node {
    pub e: Engine,
    pub events: Vec<Event>,
    /// Media in the order of receipt: connection ID, frame ID, first byte.
    pub media: Vec<(u32, u32, u8)>,
    _poll: Poll,
}

impl std::ops::Deref for Node {
    type Target = Engine;
    fn deref(&self) -> &Engine {
        &self.e
    }
}

impl std::ops::DerefMut for Node {
    fn deref_mut(&mut self) -> &mut Engine {
        &mut self.e
    }
}

impl Node {
    pub fn bind(addr: &str) -> Self {
        let poll = Poll::new().unwrap();
        let e = Engine::bind(poll.registry(), Token(0), addr.parse().unwrap(), false).unwrap();
        Self::with(poll, e)
    }

    pub fn with(poll: Poll, e: Engine) -> Self {
        Self {
            e,
            events: Vec::new(),
            media: Vec::new(),
            _poll: poll,
        }
    }

    /// Engine without a listener and without a room.
    pub fn new() -> Self {
        Self::bind("127.0.0.1:0")
    }

    /// Listener with the settings of a room.
    pub fn listener() -> Self {
        let mut n = Self::new();
        n.set_listen_config(RoomKeys::session_config(5_000));
        n
    }

    /// Listener in room `room` with 16 links.
    pub fn in_room(room: u8) -> Self {
        let mut n = Self::listener();
        n.set_room(Some(keys(room)), 16);
        n
    }

    pub fn has(&self, e: Event) -> bool {
        self.events.contains(&e)
    }

    pub fn count(&self, f: impl Fn(&Event) -> bool) -> usize {
        self.events.iter().filter(|e| f(e)).count()
    }

    /// Connection IDs of `Accepted` events.
    pub fn accepted_ids(&self) -> Vec<u32> {
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::Accepted(id) => Some(*id),
                _ => None,
            })
            .collect()
    }

    pub fn connected_ids(&self) -> Vec<u32> {
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::Connected(id) => Some(*id),
                _ => None,
            })
            .collect()
    }

    pub fn pass(&mut self, now: Instant) {
        self.e.service(now).unwrap();
        self.collect(now);
    }

    pub fn collect(&mut self, now: Instant) {
        while let Some(m) = self.e.recv_any_with(now, |id, p, d| (id, p.frame_id, d[0])) {
            self.media.push(m);
        }
        while let Some(e) = self.e.next_event() {
            self.events.push(e);
        }
    }

    pub fn send(&mut self, now: Instant, id: u32, frame: u32, byte: u8) {
        self.e
            .send_frame(now, id, frame, Priority::Audio, &[byte; 120])
            .unwrap();
    }
}

/// Clock and loopback barrier.
pub struct Net {
    pub now: Instant,
    pub start: Instant,
    probe: UdpSocket,
}

impl Net {
    pub fn new() -> Self {
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        probe
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        // The clock of an engine starts when the engine does.
        let start = Instant::now() + SEC * 60;
        Self {
            now: start,
            start,
            probe,
        }
    }

    /// Returns after the loopback interface delivered all datagrams that were
    /// sent before. The interface has one queue in FIFO order.
    pub fn settle(&self) {
        let to = self.probe.local_addr().unwrap();
        let mut b = [0; 1];
        for tag in 0..100u8 {
            let _ = self.probe.send_to(&[tag], to);
            while let Ok(1) = self.probe.recv(&mut b) {
                if b[0] == tag {
                    return;
                }
            }
        }
        panic!("the loopback interface does not deliver datagrams");
    }

    /// Serves each node until datagrams in flight have an answer. The clock
    /// then moves by `dt`.
    pub fn step(&mut self, nodes: &mut [&mut Node], dt: Duration) {
        self.step_with(nodes, dt, &mut |_| ());
    }

    pub fn step_with(
        &mut self,
        nodes: &mut [&mut Node],
        dt: Duration,
        between: &mut dyn FnMut(&Net),
    ) {
        for _ in 0..3 {
            for n in nodes.iter_mut() {
                n.pass(self.now);
            }
            self.settle();
            between(self);
        }
        self.now += dt;
    }

    pub fn run(&mut self, nodes: &mut [&mut Node], time: Duration) {
        let end = self.now + time;
        while self.now < end {
            self.step(nodes, MS * 5);
        }
    }

    /// Runs until `done` returns true. Fails after `limit` of simulated time.
    pub fn until(
        &mut self,
        nodes: &mut [&mut Node],
        limit: Duration,
        done: impl Fn(&[&mut Node]) -> bool,
    ) -> Duration {
        let from = self.now;
        while !done(nodes) {
            assert!(self.now < from + limit, "no result in {limit:?}");
            self.step(nodes, MS * 5);
        }
        self.now - from
    }

    /// Dials from `a` to `b` and waits until both ends are open.
    pub fn link(&mut self, a: &mut Node, b: &mut Node, c: SessionConfig) -> (u32, u32) {
        let old = b.accepted_ids().len();
        let to = b.local_addr();
        let id = a.connect(self.now, to, c);
        self.until(&mut [a, b], SEC, |n| {
            n[0].is_connected(id) && n[1].accepted_ids().len() > old
        });
        let peer = b.accepted_ids()[old];
        self.until(&mut [a, b], SEC, |n| n[1].is_connected(peer));
        (id, peer)
    }
}

type Filter = Box<dyn FnMut(bool, &mut Vec<u8>) -> bool>;

/// Datagram relay between two nodes. Each node knows only its own side.
pub struct Relay {
    a_side: UdpSocket,
    b_side: UdpSocket,
    pub a: Option<SocketAddr>,
    pub b: Option<SocketAddr>,
    /// Gets each datagram, and `true` when it goes from A to B. The relay
    /// sends the datagram when the result is true.
    pub filter: Filter,
}

impl Relay {
    pub fn new(a: Option<SocketAddr>, b: Option<SocketAddr>) -> Self {
        let make = || {
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            s.set_nonblocking(true).unwrap();
            s
        };
        Self {
            a_side: make(),
            b_side: make(),
            a,
            b,
            filter: Box::new(|_, _| true),
        }
    }

    /// Address that A uses for B.
    pub fn for_a(&self) -> SocketAddr {
        self.a_side.local_addr().unwrap()
    }

    /// Address that B uses for A.
    pub fn for_b(&self) -> SocketAddr {
        self.b_side.local_addr().unwrap()
    }

    pub fn pump(&mut self, net: &Net) {
        let mut buf = [0; 2048];
        while let Ok((n, from)) = self.a_side.recv_from(&mut buf) {
            self.a.get_or_insert(from);
            let mut d = buf[..n].to_vec();
            if (self.filter)(true, &mut d) {
                if let Some(b) = self.b {
                    self.b_side.send_to(&d, b).unwrap();
                }
            }
        }
        while let Ok((n, from)) = self.b_side.recv_from(&mut buf) {
            self.b.get_or_insert(from);
            let mut d = buf[..n].to_vec();
            if (self.filter)(false, &mut d) {
                if let Some(a) = self.a {
                    self.a_side.send_to(&d, a).unwrap();
                }
            }
        }
        net.settle();
    }

    /// Gives each datagram from A to `hold`, and sends the ones from B.
    pub fn pump_with(&mut self, net: &Net, hold: &mut dyn FnMut(&[u8])) {
        let mut buf = [0; 2048];
        while let Ok(n) = self.a_side.recv(&mut buf) {
            hold(&buf[..n]);
        }
        self.pump(net);
    }

    pub fn send_to_a(&self, d: &[u8]) {
        self.a_side.send_to(d, self.a.unwrap()).unwrap();
    }

    pub fn send_to_b(&self, d: &[u8]) {
        self.b_side.send_to(d, self.b.unwrap()).unwrap();
    }
}

pub fn is_client_hello(d: &[u8]) -> bool {
    d.len() == 1_276 && d[0] == 0x58
}

pub fn is_server_hello(d: &[u8]) -> bool {
    d.len() == 1_180 && d[0] == 0x5A
}

/// Pseudo-random numbers with a fixed seed.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}
