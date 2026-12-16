//! Non-blocking single-threaded Mio UDP transport engine for `wavey-rt`.
//!
//! Architecture borrowed from `srt-rs` v2 and `rist-rs`:
//! - **Feistel-permuted 30-bit Connection IDs** for O(1) slab demux without
//!   hash maps and unpredictable IDs on the wire.
//! - **Direct Linux `libc::recvmmsg(64)` / `libc::sendmmsg(64)`** batching
//!   (zero wrapper overhead, zero per-call heap allocations), with clean
//!   portable fallback on macOS/BSD.
//! - **1-RTT `ClientHello` ↔ `ServerHello` connection setup** with automatic
//!   RTT seeding from packet 1 and idempotent retransmission handling.
//! - **Zero-copy `recv_packet_with`** straight out of `wavey-rt-core`.

mod batch;

use mio::net::UdpSocket;
use mio::{Interest, Registry, Token};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
#[cfg(not(any(target_os = "linux", target_os = "android")))]
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{
    CommonHeader, HandshakeKind, HandshakePayload, PacketType, COMMON_HDR_LEN,
    HANDSHAKE_PAYLOAD_LEN,
};
use wavey_rt_core::{
    hybrid_encapsulate, DeliveredPacket, FecMode, HybridKeypair, Priority, Session, SessionConfig,
    SessionStats, MLKEM768_CT_LEN, MLKEM768_EK_LEN,
};

/// Default UDP socket buffer size (32 MiB to match transport-bench high-rate 4K).
pub const DEFAULT_UDP_BUF_BYTES: usize = 32 * 1024 * 1024;
/// Maximum datagrams read per socket per `service()` pass.
const MAX_READ_PER_PASS: usize = 2048;
/// Handshake retry cadence (50 ms).
const HS_RETRY_US: u64 = 50_000;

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
    local_id: u32,
    peer_id: u32,
    peer: SocketAddr,
    connected: bool,
    is_caller: bool,
    last_hs_us: u64,
    hs_sent_ts32: u32,
    /// Ephemeral caller hybrid X25519 + ML-KEM-768 keypair (dropped once handshake finishes).
    hybrid_kp: Option<Box<HybridKeypair>>,
    /// Cached server `(x25519_pub, mlkem768_ct)` for idempotent ServerHello replies.
    server_pqc: Option<([u8; 32], Box<[u8; MLKEM768_CT_LEN]>)>,
    session: Option<Session>,
}

/// Non-blocking single-threaded `wavey-rt` Engine managing a UDP socket and
/// up to tens of thousands of concurrent sessions on one Mio loop.
pub struct Engine {
    epoch: Instant,
    feistel: Feistel30,
    sock: UdpSocket,
    token: Token,
    local_addr: SocketAddr,
    listen_cfg: Option<SessionConfig>,
    slots: Vec<SlotEntry>,
    free: Vec<u32>,
    accepted: Vec<u32>,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    rx_batch: Option<Box<batch::RecvBatch>>,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    tx_batch: Box<batch::SendBatch>,
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    rx_buf: Box<[u8]>,
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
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
            listen_cfg: None,
            slots: Vec::with_capacity(64),
            free: Vec::new(),
            accepted: Vec::new(),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            rx_batch: Some(Box::new(batch::RecvBatch::new())),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            tx_batch: Box::new(batch::SendBatch::new()),
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            rx_buf: vec![0u8; MAX_DATAGRAM_LEN + 64].into_boxed_slice(),
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            tx_buf: vec![0u8; MAX_DATAGRAM_LEN + 64].into_boxed_slice(),
        })
    }

    /// Enables passive listener mode: incoming `ClientHello` handshakes
    /// automatically create sessions using `template` and reply with a 1-RTT
    /// `ServerHello`.
    pub fn set_listen_config(&mut self, template: SessionConfig) {
        self.listen_cfg = Some(template);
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

    /// Initiates a 1-RTT `ClientHello` connection to `peer`, returning its
    /// local `conn_id`. Check [`is_connected`](Self::is_connected) after
    /// calling [`service`](Self::service).
    pub fn connect(&mut self, now: Instant, peer: SocketAddr, mut cfg: SessionConfig) -> u32 {
        let now_us = self.now_us(now);
        let (slot_idx, conn_id) = self.alloc_slot(peer);
        cfg.local_conn_id = conn_id;
        cfg.peer_conn_id = 0;
        let mut sess = Session::new(cfg);
        sess.paths_mut().add_or_update(0, peer, now_us);
        sess.warm_up();
        let entry = &mut self.slots[slot_idx];
        entry.local_id = conn_id;
        entry.peer_id = 0;
        entry.connected = false;
        entry.is_caller = true;
        entry.last_hs_us = 0;
        entry.hs_sent_ts32 = now_us as u32;
        entry.hybrid_kp = Some(Box::new(HybridKeypair::generate()));
        entry.server_pqc = None;
        entry.session = Some(sess);
        self.send_client_hello(slot_idx, now_us);
        conn_id
    }

    /// Creates a pre-established session bound to `peer` (useful for static or
    /// unit-test pairings without a handshake).
    pub fn add_session(
        &mut self,
        peer: SocketAddr,
        mut cfg: SessionConfig,
        override_local_id: Option<u32>,
    ) -> u32 {
        let now_us = self.now_us(Instant::now());
        let (slot_idx, auto_id) = self.alloc_slot(peer);
        let conn_id = override_local_id.unwrap_or(auto_id);
        cfg.local_conn_id = conn_id;
        let peer_id = cfg.peer_conn_id;
        let mut sess = Session::new(cfg);
        sess.paths_mut().add_or_update(0, peer, now_us);
        sess.warm_up();
        let entry = &mut self.slots[slot_idx];
        entry.local_id = conn_id;
        entry.peer_id = peer_id;
        entry.connected = true;
        entry.is_caller = false;
        entry.session = Some(sess);
        conn_id
    }

    fn alloc_slot(&mut self, peer: SocketAddr) -> (usize, u32) {
        let slot_idx = if let Some(idx) = self.free.pop() {
            let e = &mut self.slots[idx as usize];
            e.gen = e.gen.wrapping_add(1) & 0x3FF;
            e.peer = peer;
            e.hybrid_kp = None;
            e.server_pqc = None;
            idx as usize
        } else {
            let idx = self.slots.len();
            self.slots.push(SlotEntry {
                gen: 1,
                local_id: 0,
                peer_id: 0,
                peer,
                connected: false,
                is_caller: false,
                last_hs_us: 0,
                hs_sent_ts32: 0,
                hybrid_kp: None,
                server_pqc: None,
                session: None,
            });
            idx
        };
        let gen = self.slots[slot_idx].gen;
        let conn_id = self
            .feistel
            .encode(((gen as u32) << 20) | ((slot_idx as u32) & 0xF_FFFF));
        (slot_idx, conn_id)
    }

    #[inline]
    fn slot_of(&self, conn_id: u32) -> Option<usize> {
        let plain = self.feistel.decode(conn_id);
        let idx = (plain & 0xF_FFFF) as usize;
        let gen = ((plain >> 20) & 0x3FF) as u16;
        if let Some(e) = self.slots.get(idx) {
            if e.gen == gen && e.session.is_some() && e.local_id == conn_id {
                return Some(idx);
            }
        }
        self.slots
            .iter()
            .position(|e| e.session.is_some() && e.local_id == conn_id)
    }

    pub fn is_connected(&self, conn_id: u32) -> bool {
        self.slot_of(conn_id)
            .is_some_and(|idx| self.slots[idx].connected)
    }

    pub fn is_encrypted(&self, conn_id: u32) -> bool {
        self.slot_of(conn_id)
            .and_then(|idx| self.slots[idx].session.as_ref())
            .is_some_and(Session::is_encrypted)
    }

    /// Pops newly accepted listener session IDs.
    pub fn pop_accepted(&mut self) -> Option<u32> {
        if self.accepted.is_empty() {
            None
        } else {
            Some(self.accepted.remove(0))
        }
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

    /// Queues a complete video/audio frame on session `conn_id`.
    pub fn send_frame(
        &mut self,
        now: Instant,
        conn_id: u32,
        frame_id: u32,
        priority: Priority,
        payload: &[u8],
    ) -> Option<usize> {
        let now_us = self.now_us(now);
        let idx = self.slot_of(conn_id)?;
        self.slots[idx]
            .session
            .as_mut()?
            .send_frame(now_us, frame_id, priority, payload)
    }

    /// Queues one pre-framed media unit on session `conn_id` (1-to-1 with TS/NAL units).
    #[allow(clippy::too_many_arguments)]
    pub fn send_unit(
        &mut self,
        now: Instant,
        conn_id: u32,
        frame_id: u32,
        frag_idx: u16,
        frag_count: u16,
        priority: Priority,
        payload: &[u8],
    ) -> Option<u32> {
        let now_us = self.now_us(now);
        let idx = self.slot_of(conn_id)?;
        self.slots[idx]
            .session
            .as_mut()?
            .send_unit(now_us, frame_id, frag_idx, frag_count, priority, payload)
    }

    /// Zero-copy borrow of the next deliverable media packet from `conn_id`.
    pub fn recv_packet_with<R>(
        &mut self,
        now: Instant,
        conn_id: u32,
        f: impl FnOnce(DeliveredPacket, &[u8]) -> R,
    ) -> Option<R> {
        let now_us = self.now_us(now);
        let idx = self.slot_of(conn_id)?;
        self.slots[idx]
            .session
            .as_mut()?
            .recv_packet_with(now_us, f)
    }

    /// Zero-copy borrow of the next deliverable media packet from *any* active session.
    pub fn recv_any_with<R>(
        &mut self,
        now: Instant,
        mut f: impl FnMut(u32, DeliveredPacket, &[u8]) -> R,
    ) -> Option<R> {
        let now_us = self.now_us(now);
        for e in &mut self.slots {
            if let Some(sess) = e.session.as_mut() {
                let cid = e.local_id;
                if let Some(r) = sess.recv_packet_with(now_us, |m, p| f(cid, m, p)) {
                    return Some(r);
                }
            }
        }
        None
    }

    fn send_client_hello(&mut self, slot_idx: usize, now_us: u64) {
        let e = &mut self.slots[slot_idx];
        let Some(sess) = e.session.as_ref() else {
            return;
        };
        let latency_us = sess.latency_us().min(u32::MAX as u64) as u32;
        let fec_enabled = sess.fec_mode() != FecMode::Off;
        let peer = e.peer;
        let local_id = e.local_id;
        e.last_hs_us = now_us;
        e.hs_sent_ts32 = now_us as u32;

        let (x25519_pub, mlkem_ek) = match e.hybrid_kp.as_ref() {
            Some(kp) => (kp.x25519_public_bytes(), Some(kp.mlkem_ek_bytes())),
            None => ([0u8; 32], None),
        };
        let total_payload = HANDSHAKE_PAYLOAD_LEN
            + if mlkem_ek.is_some() {
                MLKEM768_EK_LEN
            } else {
                0
            };

        let hdr = CommonHeader {
            pkt_type: PacketType::Handshake,
            flags: HandshakeKind::ClientHello as u8,
            path_id: 0,
            payload_len: total_payload as u16,
            conn_id: 0,
            seq: 0,
            timestamp_us: now_us as u32,
        };
        let body = HandshakePayload {
            pubkey: x25519_pub,
            cookie: [0u8; 32],
            latency_us,
            max_payload: 1316,
            fec_enabled,
            encrypted: mlkem_ek.is_some(),
            peer_conn_id: local_id,
        };
        let mut buf = [0u8; COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN + MLKEM768_EK_LEN];
        hdr.encode(&mut buf);
        body.encode(&mut buf[COMMON_HDR_LEN..]);
        let wire_len = if let Some(ek) = mlkem_ek {
            let off = COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN;
            buf[off..off + MLKEM768_EK_LEN].copy_from_slice(&ek);
            off + MLKEM768_EK_LEN
        } else {
            COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN
        };
        let _ = self.sock.send_to(&buf[..wire_len], peer);
    }

    #[allow(clippy::too_many_arguments)]
    fn send_server_hello(
        &self,
        peer: SocketAddr,
        client_id: u32,
        server_id: u32,
        echo_ts32: u32,
        latency_us: u32,
        fec_enabled: bool,
        pqc: Option<(&[u8; 32], &[u8; MLKEM768_CT_LEN])>,
    ) {
        let total_payload = HANDSHAKE_PAYLOAD_LEN + if pqc.is_some() { MLKEM768_CT_LEN } else { 0 };
        let hdr = CommonHeader {
            pkt_type: PacketType::Handshake,
            flags: HandshakeKind::ServerHello as u8,
            path_id: 0,
            payload_len: total_payload as u16,
            conn_id: client_id,
            seq: 0,
            timestamp_us: echo_ts32,
        };
        let body = HandshakePayload {
            pubkey: pqc.map(|(pk, _)| *pk).unwrap_or([0u8; 32]),
            cookie: [0u8; 32],
            latency_us,
            max_payload: 1316,
            fec_enabled,
            encrypted: pqc.is_some(),
            peer_conn_id: server_id,
        };
        let mut buf = [0u8; COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN + MLKEM768_CT_LEN];
        hdr.encode(&mut buf);
        body.encode(&mut buf[COMMON_HDR_LEN..]);
        let wire_len = if let Some((_, ct)) = pqc {
            let off = COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN;
            buf[off..off + MLKEM768_CT_LEN].copy_from_slice(ct);
            off + MLKEM768_CT_LEN
        } else {
            COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN
        };
        let _ = self.sock.send_to(&buf[..wire_len], peer);
    }

    fn handle_incoming_dgram(&mut self, now_us: u64, from: SocketAddr, data: &mut [u8]) {
        let Some(common) = CommonHeader::decode(data) else {
            return;
        };
        if common.pkt_type == PacketType::Handshake {
            let Some(kind) = HandshakeKind::from_u8(common.flags) else {
                return;
            };
            let Some(hs) = HandshakePayload::decode(&data[COMMON_HDR_LEN..]) else {
                return;
            };
            match kind {
                HandshakeKind::ClientHello => {
                    let Some(tpl) = self.listen_cfg.clone() else {
                        return;
                    };
                    // Idempotent: reuse existing session for `(from, client_id)`.
                    if let Some(existing) = self.slots.iter().find(|e| {
                        e.session.is_some() && e.peer == from && e.peer_id == hs.peer_conn_id
                    }) {
                        let server_id = existing.local_id;
                        let lat = existing.session.as_ref().unwrap().latency_us() as u32;
                        let fec = existing.session.as_ref().unwrap().fec_mode() != FecMode::Off;
                        let pqc = existing
                            .server_pqc
                            .as_ref()
                            .map(|(pk, ct)| (pk, ct.as_ref()));
                        self.send_server_hello(
                            from,
                            hs.peer_conn_id,
                            server_id,
                            common.timestamp_us,
                            lat,
                            fec,
                            pqc,
                        );
                        return;
                    }
                    let ek_off = COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN;
                    let pqc_res = if hs.encrypted && data.len() >= ek_off + MLKEM768_EK_LEN {
                        let ek: &[u8; MLKEM768_EK_LEN] =
                            data[ek_off..ek_off + MLKEM768_EK_LEN].try_into().unwrap();
                        let Some(res) = hybrid_encapsulate(&hs.pubkey, ek, None) else {
                            return;
                        };
                        Some(res)
                    } else {
                        None
                    };
                    let (slot_idx, server_id) = self.alloc_slot(from);
                    let mut cfg = tpl;
                    cfg.local_conn_id = server_id;
                    cfg.peer_conn_id = hs.peer_conn_id;
                    if hs.latency_us > 0 {
                        cfg.latency_us = cfg.latency_us.max(hs.latency_us as u64);
                    }
                    let lat = cfg.latency_us as u32;
                    let fec = cfg.fec_mode != FecMode::Off;
                    let server_pqc = if let Some((srv_x, ct, crypto)) = pqc_res {
                        cfg.crypto = Some(crypto);
                        Some((srv_x, Box::new(ct)))
                    } else {
                        None
                    };
                    // Reply with ServerHello immediately BEFORE allocating session rings so
                    // the caller's 1-RTT handshake measurement reflects pure wire RTT!
                    self.send_server_hello(
                        from,
                        hs.peer_conn_id,
                        server_id,
                        common.timestamp_us,
                        lat,
                        fec,
                        server_pqc.as_ref().map(|(pk, ct)| (pk, ct.as_ref())),
                    );
                    let mut sess = Session::new(cfg);
                    sess.paths_mut().add_or_update(0, from, now_us);
                    sess.warm_up();
                    let e = &mut self.slots[slot_idx];
                    e.local_id = server_id;
                    e.peer_id = hs.peer_conn_id;
                    e.connected = true;
                    e.is_caller = false;
                    e.server_pqc = server_pqc;
                    e.session = Some(sess);
                    self.accepted.push(server_id);
                }
                HandshakeKind::ServerHello => {
                    let Some(idx) = self.slot_of(common.conn_id) else {
                        return;
                    };
                    let e = &mut self.slots[idx];
                    if !e.connected && e.is_caller {
                        let ct_off = COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN;
                        let negotiated_crypto =
                            if hs.encrypted && data.len() >= ct_off + MLKEM768_CT_LEN {
                                let ct: &[u8; MLKEM768_CT_LEN] =
                                    data[ct_off..ct_off + MLKEM768_CT_LEN].try_into().unwrap();
                                let Some(kp) = e.hybrid_kp.take() else {
                                    return;
                                };
                                let Some(crypto) = kp.decapsulate(&hs.pubkey, ct, None) else {
                                    return;
                                };
                                Some(crypto)
                            } else {
                                e.hybrid_kp = None;
                                None
                            };
                        e.peer_id = hs.peer_conn_id;
                        e.connected = true;
                        let rtt_sample = (now_us as u32).wrapping_sub(common.timestamp_us) as u64;
                        if let Some(sess) = e.session.as_mut() {
                            sess.set_peer_conn_id(hs.peer_conn_id);
                            if let Some(crypto) = negotiated_crypto {
                                sess.set_crypto(crypto);
                            }
                            if (200..5_000_000).contains(&rtt_sample) {
                                sess.seed_rtt_us(rtt_sample);
                            }
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        if let Some(idx) = self.slot_of(common.conn_id) {
            let entry = &mut self.slots[idx];
            entry.peer = from;
            if let Some(sess) = entry.session.as_mut() {
                sess.paths_mut().on_rx(common.path_id, from, now_us);
                sess.on_datagram(now_us, data);
            }
        }
    }

    /// Drains incoming UDP datagrams (via `recvmmsg(64)` on Linux), runs due
    /// timers, and flushes paced outgoing datagrams (via `sendmmsg(64)` on Linux).
    pub fn service(&mut self, now: Instant) -> io::Result<()> {
        let now_us = self.now_us(now);

        // 1. Drain readable UDP socket.
        self.drain_rx(now_us)?;

        // 2. Handshake retries + timers + flush outgoing datagrams.
        for idx in 0..self.slots.len() {
            if self.slots[idx].session.is_none() {
                continue;
            }
            if self.slots[idx].is_caller && !self.slots[idx].connected {
                if now_us.saturating_sub(self.slots[idx].last_hs_us) >= HS_RETRY_US {
                    self.send_client_hello(idx, now_us);
                }
                continue;
            }
            if let Some(sess) = self.slots[idx].session.as_mut() {
                sess.on_timer(now_us);
            }
        }

        self.flush_tx(now_us)?;
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn drain_rx(&mut self, now_us: u64) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let fd = self.sock.as_raw_fd();
        let Some(mut rx) = self.rx_batch.take() else {
            return Ok(());
        };
        let mut total = 0usize;
        let mut res = Ok(());
        while total < MAX_READ_PER_PASS {
            match rx.fill(fd) {
                Ok(0) => break,
                Ok(n) => {
                    for i in 0..n {
                        if let Some((from, slice)) = rx.item_mut(i) {
                            self.handle_incoming_dgram(now_us, from, slice);
                        }
                    }
                    total += n;
                    if n < batch::BATCH {
                        break;
                    }
                }
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
        self.rx_batch = Some(rx);
        res
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn drain_rx(&mut self, now_us: u64) -> io::Result<()> {
        for _ in 0..MAX_READ_PER_PASS {
            match self.sock.recv_from(&mut self.rx_buf) {
                Ok((n, from)) => {
                    let mut tmp = [0u8; MAX_DATAGRAM_LEN + 64];
                    let len = n.min(tmp.len());
                    tmp[..len].copy_from_slice(&self.rx_buf[..len]);
                    self.handle_incoming_dgram(now_us, from, &mut tmp[..len]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn flush_tx(&mut self, now_us: u64) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let fd = self.sock.as_raw_fd();
        for entry in &mut self.slots {
            if !entry.connected {
                continue;
            }
            let Some(sess) = entry.session.as_mut() else {
                continue;
            };
            for _ in 0..128 {
                if self.tx_batch.is_full() {
                    self.tx_batch.flush(fd)?;
                }
                let Some(slot) = self.tx_batch.next_slot() else {
                    break;
                };
                let Some((path_id, len)) = sess.poll_transmit(now_us, slot) else {
                    break;
                };
                let target = sess.paths_mut().peer_of(path_id).unwrap_or(entry.peer);
                self.tx_batch.commit(len, target);
            }
        }
        if self.tx_batch.len() > 0 {
            self.tx_batch.flush(fd)?;
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn flush_tx(&mut self, now_us: u64) -> io::Result<()> {
        for entry in &mut self.slots {
            if !entry.connected {
                continue;
            }
            let Some(sess) = entry.session.as_mut() else {
                continue;
            };
            for _ in 0..128 {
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
            if entry.session.is_none() {
                continue;
            }
            if entry.is_caller && !entry.connected {
                let due = entry.last_hs_us.saturating_add(HS_RETRY_US);
                earliest = Some(earliest.map_or(due, |e| e.min(due)));
                continue;
            }
            if let Some(sess) = entry.session.as_ref() {
                if let Some(t) = sess.next_timeout_us(now_us) {
                    earliest = Some(earliest.map_or(t, |e| e.min(t)));
                }
            }
        }
        earliest.map(|t| Duration::from_micros(t.saturating_sub(now_us)))
    }

    pub fn stats(&self, conn_id: u32) -> Option<SessionStats> {
        let idx = self.slot_of(conn_id)?;
        self.slots[idx].session.as_ref().map(|s| s.stats())
    }
}
