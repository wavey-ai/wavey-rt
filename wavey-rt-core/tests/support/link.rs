//! Two sessions on a simulated link. Each host reads its own clock, and that
//! clock stops while the host sleeps. Time moves to the next event, so each
//! run also checks that `next_timeout_us` reports the deadlines it needs.
#![allow(dead_code)]

use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, PacketType};
use wavey_rt_core::{DeliveredPacket, Priority, Session, SessionConfig};

pub const MS: u64 = 1_000;
pub const SEC: u64 = 1_000_000;
pub const MIN: u64 = 60 * SEC;

pub struct Host {
    pub s: Session,
    /// Local clock minus real time.
    pub offset: i64,
    asleep_at: Option<u64>,
}

impl Host {
    pub fn local(&self, real: u64) -> u64 {
        (real as i64 + self.offset) as u64
    }
}

pub struct Sent<'a> {
    pub head: CommonHeader,
    pub bytes: &'a [u8],
    /// Departure in real time.
    pub at: u64,
    pub to_rx: bool,
}

impl Sent<'_> {
    pub fn is_original(&self) -> bool {
        self.head.pkt_type == PacketType::SourceData && self.head.flags & 1 == 0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Got {
    pub meta: DeliveredPacket,
    /// Real time of delivery.
    pub at: u64,
}

struct Flight {
    at: u64,
    to_rx: bool,
    data: Vec<u8>,
}

type Drop = Box<dyn FnMut(&Sent) -> bool>;
type Delay = Box<dyn FnMut(&Sent) -> u64>;
type Hook = Box<dyn FnMut(&mut Session, u64)>;

pub struct Net {
    pub now: u64,
    pub tx: Host,
    pub rx: Host,
    pub owd: u64,
    pub drop: Drop,
    /// Extra one-way delay for each packet.
    pub delay: Delay,
    /// Runs after each receiver pass, with the receiver clock.
    pub after_rx: Hook,
    pub period: u64,
    pub payload: usize,
    /// Real send time of each frame ID.
    pub sent: Vec<u64>,
    pub got: Vec<Got>,
    wire: Vec<Flight>,
    next_send: u64,
}

pub fn payload(id: u32, len: usize) -> Vec<u8> {
    (0..len as u32)
        .map(|i| (id.wrapping_mul(31) ^ i.wrapping_mul(17)) as u8)
        .collect()
}

impl Net {
    /// Media flows from `tx` to `rx`. RTT is 10 ms.
    pub fn new(tx: SessionConfig, rx: SessionConfig) -> Self {
        let host = |cfg: SessionConfig, l, p| {
            let mut s = Session::new(SessionConfig {
                local_conn_id: l,
                peer_conn_id: p,
                ..cfg
            });
            s.seed_rtt_us(10_000);
            Host {
                s,
                offset: 0,
                asleep_at: None,
            }
        };
        Self {
            now: SEC,
            tx: host(tx, 1, 2),
            rx: host(rx, 2, 1),
            owd: 5 * MS,
            drop: Box::new(|_| false),
            delay: Box::new(|_| 0),
            after_rx: Box::new(|_, _| ()),
            period: 4 * MS,
            payload: 120,
            sent: Vec::new(),
            got: Vec::new(),
            wire: Vec::new(),
            next_send: SEC,
        }
    }

    pub fn sleep(&mut self, tx: bool, rx: bool) {
        for (host, down) in [(&mut self.tx, tx), (&mut self.rx, rx)] {
            if down {
                assert!(host.asleep_at.is_none());
                host.asleep_at = Some(self.now);
            }
        }
    }

    pub fn wake(&mut self) {
        for host in [&mut self.tx, &mut self.rx] {
            if let Some(t) = host.asleep_at.take() {
                host.offset -= (self.now - t) as i64;
            }
        }
        self.next_send = self.next_send.max(self.now);
    }

    /// Moves real time with no events. In-flight packets are lost.
    pub fn skip(&mut self, us: u64) {
        self.now += us;
        self.wire.clear();
        self.next_send = self.next_send.max(self.now);
    }

    pub fn silence(&mut self, us: u64) {
        self.run_with(us, false);
    }

    pub fn run(&mut self, us: u64) {
        self.run_with(us, true);
    }

    fn run_with(&mut self, us: u64, media: bool) {
        let end = self.now + us;
        let mut spins = 0;
        loop {
            self.pass(media);
            let mut next = end;
            if media && self.tx.asleep_at.is_none() {
                next = next.min(self.next_send);
            }
            for f in &self.wire {
                next = next.min(f.at);
            }
            for host in [&self.tx, &self.rx] {
                if host.asleep_at.is_none() {
                    if let Some(t) = host.s.next_timeout_us(host.local(self.now)) {
                        next = next.min((t as i64 - host.offset) as u64);
                    }
                }
            }
            if next <= self.now {
                spins += 1;
                assert!(spins < 2_000, "a deadline stays due at {}", self.now);
                next = self.now + 1;
            } else if next > self.now + 1 {
                spins = 0;
            }
            if next >= end {
                self.now = end;
                self.next_send = self.next_send.max(if media { 0 } else { end });
                return;
            }
            self.now = next;
        }
    }

    fn pass(&mut self, media: bool) {
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        if self.tx.asleep_at.is_none() {
            while media && self.next_send <= self.now {
                let id = self.sent.len() as u32;
                let t = self.tx.local(self.now);
                let data = payload(id, self.payload);
                self.tx
                    .s
                    .send_frame(t, id, Priority::Audio, &data)
                    .expect("send ring has room");
                self.sent.push(self.now);
                self.next_send += self.period;
            }
        } else {
            self.next_send = self.next_send.max(self.now);
        }
        let mut due = Vec::new();
        let now = self.now;
        self.wire.retain_mut(|f| {
            if f.at > now {
                return true;
            }
            due.push((f.at, f.to_rx, std::mem::take(&mut f.data)));
            false
        });
        due.sort_by_key(|d| d.0);
        for (_, to_rx, mut data) in due {
            let host = if to_rx { &mut self.rx } else { &mut self.tx };
            if host.asleep_at.is_none() {
                let t = host.local(now);
                host.s.on_datagram(t, &mut data);
            }
        }
        for to_rx in [true, false] {
            let host = if to_rx { &mut self.tx } else { &mut self.rx };
            if host.asleep_at.is_some() {
                continue;
            }
            let t = host.local(now);
            host.s.on_timer(t);
            while let Some((_, n)) = host.s.poll_transmit(t, &mut buf) {
                let sent = Sent {
                    head: CommonHeader::decode(&buf[..n]).unwrap(),
                    bytes: &buf[..n],
                    at: now,
                    to_rx,
                };
                if !(self.drop)(&sent) {
                    self.wire.push(Flight {
                        at: now + self.owd + (self.delay)(&sent),
                        to_rx,
                        data: buf[..n].to_vec(),
                    });
                }
            }
        }
        if self.rx.asleep_at.is_none() {
            let t = self.rx.local(now);
            let len = self.payload;
            while let Some(meta) = self.rx.s.recv_packet_with(t, |m, p| {
                if m.frag_count == 1 {
                    assert_eq!(p, payload(m.frame_id, len), "payload of {m:?}");
                }
                m
            }) {
                self.got.push(Got { meta, at: now });
            }
            (self.after_rx)(&mut self.rx.s, t);
        }
    }

    /// Frame IDs from `from` that the application did not receive.
    pub fn missing(&self, from: usize) -> Vec<u32> {
        let mut seen = vec![false; self.sent.len()];
        for g in &self.got {
            seen[g.meta.frame_id as usize] = true;
        }
        (from..self.sent.len())
            .filter(|&i| !seen[i])
            .map(|i| i as u32)
            .collect()
    }

    /// The longest time with no delivery between two instants.
    pub fn longest_gap(&self, from: u64, to: u64) -> u64 {
        let mut last = from;
        let mut gap = 0;
        for g in self.got.iter().filter(|g| (from..=to).contains(&g.at)) {
            gap = gap.max(g.at - last);
            last = g.at;
        }
        gap.max(to - last)
    }

    /// Asserts that each frame ID reached the application at most once.
    pub fn assert_no_duplicates(&self) {
        let mut ids: Vec<_> = self.got.iter().map(|g| g.meta.frame_id).collect();
        ids.sort_unstable();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n, "a frame was delivered twice");
    }
}
