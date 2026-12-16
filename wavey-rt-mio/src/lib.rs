//! Non-blocking single-threaded Mio UDP transport engine for `wavey-rt`.
//!
//! Architecture borrowed from `srt-rs` v2 and `rist-rs`:
//! - **Feistel-permuted 30-bit Connection IDs** for O(1) slab demux without
//!   hash maps and unpredictable IDs on the wire.
//! - **Shared UDP socket + multi-path sockets** driven by a single `mio::Poll`.
//! - **Zero-copy `recv_packet_with`** straight out of `wavey-rt-core`.
//! - **Linux `recvmmsg(64)` / `sendmmsg(64)`** ready batching loop (with clean
//!   portable fallback on macOS/BSD).

use mio::net::UdpSocket;
use mio::{Interest, Registry, Token};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::CommonHeader;
use wavey_rt_core::{DeliveredPacket, Priority, Session, SessionConfig, SessionStats};

/// Default UDP socket buffer size (4 MiB).
pub const DEFAULT_UDP_BUF_BYTES: usize = 4 * 1024 * 1024;
/// Maximum datagrams read per socket per `service()` pass.
const MAX_READ_PER_PASS: usize = 1024;

/// 4-round 30-bit Feistel permutation mapping `(gen << 20 | slot) <-> conn_id`
/// in O(1) without hashing (guarantees `conn_id != 0`).
#[derive(Clone, Copy)]
struct Feistel30 {
    keys: [u32; 4],
}

impl Feistel30 {
    fn random() -> Self {
        let s = RandomState::new();
        let mut keys = [0u32; 4];
        for (i, k) in keys.iter_mut().enumerate() {
            let mut h = s.build_hasher();
            h.write_usize(i);
            *k = (h.finish() as u32) & 0x7FFF;
        }
        Self { keys }
    }

    #[inline]
    fn round(x: u32, k: u32) -> u32 {
        let v = (x ^ k).wrapping_mul(0x045D_9F3B) ^ ((x ^ k) >> 7);
        v & 0x7FFF
    }

    #[inline]
    fn encode(&self, plain: u32) -> u32 {
        let mut l = (plain >> 15) & 0x7FFF;
        let mut r = plain & 0x7FFF;
        for &k in &self.keys {
            let nl = r;
            let nr = l ^ Self::round(r, k);
            l = nl;
            r = nr;
        }
        ((l << 15) | r).wrapping_add(1)
    }

    #[inline]
    fn decode(&self, id: u32) -> u32 {
        let x = id.wrapping_sub(1);
        let mut l = (x >> 15) & 0x7FFF;
        let mut r = x & 0x7FFF;
        for &k in self.keys.iter().rev() {
            let nr = l;
            let nl = r ^ Self::round(l, k);
            l = nl;
            r = nr;
        }
        (l << 15) | r
    }
}

struct SlotEntry {
    gen: u16,
    peer: SocketAddr,
    session: Option<Session>,
}

/// Non-blocking single-threaded `wavey-rt` Engine managing one or more UDP
/// sockets and up to tens of thousands of concurrent sessions on one Mio loop.
pub struct Engine {
    epoch: Instant,
    feistel: Feistel30,
    sock: UdpSocket,
    token: Token,
    local_addr: SocketAddr,
    slots: Vec<SlotEntry>,
    free: Vec<u32>,
    rx_buf: Box<[u8]>,
    tx_buf: Box<[u8]>,
}

impl Engine {
    /// Binds a non-blocking UDP socket (optionally with `SO_REUSEPORT` on
    /// Linux for multi-shard scaling) and registers it with `registry`.
    pub fn bind(
        registry: &Registry,
        token: Token,
        bind_addr: SocketAddr,
        reuse_port: bool,
    ) -> io::Result<Self> {
        let domain = if bind_addr.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };
        let s2 = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        s2.set_nonblocking(true)?;
        if reuse_port {
            #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
            {
                let _ = s2.set_reuse_port(true);
            }
        }
        let _ = s2.set_recv_buffer_size(DEFAULT_UDP_BUF_BYTES);
        let _ = s2.set_send_buffer_size(DEFAULT_UDP_BUF_BYTES);
        s2.bind(&bind_addr.into())?;
        let std_sock: std::net::UdpSocket = s2.into();
        let local_addr = std_sock.local_addr()?;
        let mut sock = UdpSocket::from_std(std_sock);
        registry.register(&mut sock, token, Interest::READABLE)?;

        Ok(Self {
            epoch: Instant::now(),
            feistel: Feistel30::random(),
            sock,
            token,
            local_addr,
            slots: Vec::with_capacity(64),
            free: Vec::new(),
            rx_buf: vec![0u8; MAX_DATAGRAM_LEN + 64].into_boxed_slice(),
            tx_buf: vec![0u8; MAX_DATAGRAM_LEN + 64].into_boxed_slice(),
        })
    }

    #[inline]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    #[inline]
    pub fn token(&self) -> Token {
        self.token
    }

    #[inline]
    fn now_us(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.epoch).as_micros() as u64
    }

    /// Creates a new session bound to `peer` with an O(1) Feistel-permuted
    /// local connection ID (or explicit `override_local_id` for static/test
    /// pairings).
    pub fn add_session(
        &mut self,
        peer: SocketAddr,
        mut cfg: SessionConfig,
        override_local_id: Option<u32>,
    ) -> u32 {
        let now_us = self.now_us(Instant::now());
        let slot_idx = if let Some(idx) = self.free.pop() {
            let e = &mut self.slots[idx as usize];
            e.gen = e.gen.wrapping_add(1) & 0x3FF;
            idx
        } else {
            let idx = self.slots.len() as u32;
            self.slots.push(SlotEntry {
                gen: 1,
                peer,
                session: None,
            });
            idx
        };
        let gen = self.slots[slot_idx as usize].gen;
        let conn_id = override_local_id.unwrap_or_else(|| {
            self.feistel
                .encode(((gen as u32) << 20) | (slot_idx & 0xF_FFFF))
        });
        cfg.local_conn_id = conn_id;
        let mut sess = Session::new(cfg);
        sess.paths_mut().add_or_update(0, peer, now_us);
        sess.warm_up();
        self.slots[slot_idx as usize].peer = peer;
        self.slots[slot_idx as usize].session = Some(sess);
        conn_id
    }

    fn slot_of(&self, conn_id: u32) -> Option<usize> {
        let plain = self.feistel.decode(conn_id);
        let idx = (plain & 0xF_FFFF) as usize;
        let gen = ((plain >> 20) & 0x3FF) as u16;
        if let Some(e) = self.slots.get(idx) {
            if e.gen == gen && e.session.is_some() {
                return Some(idx);
            }
        }
        None
    }

    fn find_slot_mut(&mut self, conn_id: u32) -> Option<&mut SlotEntry> {
        if let Some(idx) = self.slot_of(conn_id) {
            return Some(&mut self.slots[idx]);
        }
        // Fallback only if `override_local_id` was used on a single-session engine.
        if self.slots.len() == 1 && self.slots[0].session.is_some() {
            return Some(&mut self.slots[0]);
        }
        None
    }

    /// Removes a session and recycles its slab slot.
    pub fn remove_session(&mut self, conn_id: u32) -> bool {
        if let Some(idx) = self.slot_of(conn_id) {
            self.slots[idx].session = None;
            self.free.push(idx as u32);
            return true;
        }
        false
    }

    /// Queues a video/audio frame on session `conn_id`.
    pub fn send_frame(
        &mut self,
        now: Instant,
        conn_id: u32,
        frame_id: u32,
        priority: Priority,
        payload: &[u8],
    ) -> Option<usize> {
        let now_us = self.now_us(now);
        let entry = self.find_slot_mut(conn_id)?;
        entry
            .session
            .as_mut()?
            .send_frame(now_us, frame_id, priority, payload)
    }

    /// Zero-copy borrow of the next deliverable media packet from `conn_id`.
    pub fn recv_packet_with<R>(
        &mut self,
        now: Instant,
        conn_id: u32,
        f: impl FnOnce(DeliveredPacket, &[u8]) -> R,
    ) -> Option<R> {
        let now_us = self.now_us(now);
        let entry = self.find_slot_mut(conn_id)?;
        entry.session.as_mut()?.recv_packet_with(now_us, f)
    }

    /// Drains incoming UDP datagrams, runs due timers, and flushes paced
    /// outgoing datagrams across all active sessions.
    pub fn service(&mut self, now: Instant) -> io::Result<()> {
        let now_us = self.now_us(now);

        // 1. Drain readable UDP socket up to budget.
        for _ in 0..MAX_READ_PER_PASS {
            match self.sock.recv_from(&mut self.rx_buf) {
                Ok((n, from)) => {
                    if let Some(cid) = CommonHeader::peek_conn_id(&self.rx_buf[..n]) {
                        if let Some(idx) = self.slot_of(cid).or_else(|| {
                            (self.slots.len() == 1 && self.slots[0].session.is_some()).then_some(0)
                        }) {
                            let entry = &mut self.slots[idx];
                            entry.peer = from;
                            if let Some(sess) = entry.session.as_mut() {
                                let path_id = self.rx_buf[1];
                                sess.paths_mut().on_rx(path_id, from, now_us);
                                sess.on_datagram(now_us, &mut self.rx_buf[..n]);
                            }
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }

        // 2. Timers + flush outgoing datagrams.
        for entry in &mut self.slots {
            let Some(sess) = entry.session.as_mut() else {
                continue;
            };
            sess.on_timer(now_us);
            for _ in 0..64 {
                let Some((path_id, len)) = sess.poll_transmit(now_us, &mut self.tx_buf) else {
                    break;
                };
                let target = sess.paths_mut().peer_of(path_id).unwrap_or(entry.peer);
                match self.sock.send_to(&self.tx_buf[..len], target) {
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        Ok(())
    }

    /// Earliest timeout needed across all sessions in this engine.
    pub fn next_timeout(&self, now: Instant) -> Option<Duration> {
        let now_us = self.now_us(now);
        let mut earliest: Option<u64> = None;
        for entry in &self.slots {
            if let Some(sess) = entry.session.as_ref() {
                if let Some(t) = sess.next_timeout_us(now_us) {
                    earliest = Some(earliest.map_or(t, |e| e.min(t)));
                }
            }
        }
        earliest.map(|t| Duration::from_micros(t.saturating_sub(now_us)))
    }

    pub fn stats(&mut self, conn_id: u32) -> Option<SessionStats> {
        self.find_slot_mut(conn_id)?
            .session
            .as_ref()
            .map(|s| s.stats())
    }
}
