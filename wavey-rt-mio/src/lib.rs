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
//!
//! [`Engine::next_event`] reports the life of each session. A room key, time
//! limits and listener limits are options. See [`Engine::set_room`],
//! [`Engine::set_lifecycle`] and [`Engine::set_listen_limits`].

mod arrival;
mod batch;
mod event;
mod room;
#[cfg(test)]
mod tests;

pub use event::{ConnectError, Event, HelloError, HelloStats, Lifecycle, ListenLimits};
pub use room::{Refusal, RoomKeys};

use arrival::Arrivals;
use event::{Events, Sources};
use mio::net::UdpSocket;
use mio::{Interest, Registry, Token};
use room::Room;
use socket2::{Domain, Protocol, Socket, Type};
use std::cmp::Reverse;
use std::collections::{hash_map::RandomState, BTreeSet, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{
    CommonHeader, HandshakeKind, HandshakePayload, PacketType, COMMON_HDR_LEN,
    HANDSHAKE_PAYLOAD_LEN, VERSION,
};
use wavey_rt_core::{
    hybrid_encapsulate, CloseInfo, CloseOrigin, CloseReason, DeliveredPacket, FecMode,
    HybridKeypair, Priority, SendError, SeqRange, Session, SessionConfig, SessionStats,
    MLKEM768_CT_LEN, MLKEM768_EK_LEN,
};

/// Wait for readiness or a pacing deadline. Linux Mio rounds positive waits
/// up to a millisecond. Its epoll descriptor is itself readable when events
/// are queued, so ppoll can wait on the same sockets and wakers with a timespec.
pub fn poll_deadline(
    poll: &mut mio::Poll,
    events: &mut mio::Events,
    wait: Duration,
) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if !wait.subsec_nanos().is_multiple_of(1_000_000) {
        use std::os::fd::AsRawFd;
        let mut fd = libc::pollfd {
            fd: poll.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = libc::timespec {
            tv_sec: wait.as_secs().try_into().unwrap_or(libc::time_t::MAX),
            tv_nsec: wait.subsec_nanos().into(),
        };
        // SAFETY: fd and timeout live through ppoll. We pass one descriptor
        // and leave the calling thread's signal mask unchanged.
        let n = unsafe { libc::ppoll(&mut fd, 1, &timeout, std::ptr::null()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            events.clear();
            return Ok(());
        }
        return poll.poll(events, Some(Duration::ZERO));
    }
    poll.poll(events, Some(wait))
}

/// Default UDP socket buffer size (32 MiB to match transport-bench high-rate 4K).
pub const DEFAULT_UDP_BUF_BYTES: usize = 32 * 1024 * 1024;
/// Maximum datagrams read per socket per `service()` pass.
const MAX_READ_PER_PASS: usize = 2048;
// Linux issues up to two batch writes per session. Portable sockets issue
// one batch of 64 packets before yielding to audio and reads.
const MAX_SEND_PER_SESSION: usize = if cfg!(any(target_os = "linux", target_os = "android")) {
    128
} else {
    64
};
/// First handshake retry interval (50 ms). Each interval is twice the one
/// before it, up to the longest one.
const HS_RETRY_US: u64 = 50_000;
const HS_LONGEST_RETRY_US: u64 = 800_000;
/// Keepalives that tell the caller in a room that the session is open.
const PROOF_COPIES: u8 = 4;
/// Time for a close, in addition to twice the recovery budget.
const CLOSE_US: u64 = 2_000_000;
/// Largest recovery budget that counts for that time. The peer can raise it.
const MAX_CLOSE_BUDGET_US: u64 = 10_000_000;
/// Receive errors in one pass that stop the pass.
const MAX_RX_ERRORS: usize = 4;
/// Pause after such a pass.
const RX_RETRY_US: u64 = 10_000;
/// Interval between attempts for a full interface queue.
const HELD_RETRY_US: u64 = 1_000;
const SEND_EVENT_US: u64 = 1_000_000;
const MIN_KEEPALIVE: Duration = Duration::from_millis(1);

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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    /// The application dialed the peer.
    Caller,
    /// A hello of the peer made the session.
    Accepted,
    /// `add_session` made the session.
    Static,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// The caller has no answer.
    Dialing,
    /// Only in a room: the keys exist, and no authenticated packet of the
    /// peer has arrived. The session holds its media. The end that answered
    /// the hello sends no encrypted packet in this phase, so the first one
    /// shows the caller that the session is open at both ends.
    Confirming,
    Open,
}

/// The time to which the packets of a peer show that it is alive. Each packet
/// type has its own entry, because only packets of one type arrive in the
/// order of their send times.
///
/// Somebody can hold packets and deliver them after the peer left. The send
/// times in such packets show less time than passes here. The clock of a
/// computer can also stop while that computer sleeps. The time thus advances
/// by as much as four times the difference between two send times, so that a
/// peer reaches the present again after a sleep.
#[derive(Clone, Copy, Default)]
struct Alive([Heard; 3]);

#[derive(Clone, Copy, Default)]
struct Heard {
    until_us: u64,
    /// Arrival and send time of the newest packet.
    rx_us: u64,
    sent_us: u32,
}

impl Alive {
    fn start(now: u64, sent_us: u32) -> Self {
        let start = Heard {
            until_us: now,
            rx_us: now,
            sent_us,
        };
        Self([start; 3])
    }

    fn until_us(&self) -> u64 {
        self.0.iter().map(|h| h.until_us).max().unwrap_or(0)
    }

    /// Handles the newest packet of `kind`. The peer sent it at `sent_us`.
    fn on_rx(&mut self, kind: PacketType, now: u64, sent_us: u32) {
        let until = self.until_us();
        let Some(h) = self.0.get_mut(kind as usize) else {
            return;
        };
        let here = now.saturating_sub(h.rx_us);
        // The send time has 32 bits. The value next to `here` is correct.
        let more = sent_us.wrapping_sub(h.sent_us).wrapping_sub(here as u32) as i32;
        let there = here as i64 + i64::from(more);
        let until = if there < 0 {
            // This computer slept for more than 35 minutes.
            until
        } else {
            h.until_us.saturating_add(4 * there as u64)
        };
        *h = Heard {
            until_us: until.min(now),
            rx_us: now,
            sent_us,
        };
    }
}

struct SlotEntry {
    gen: u16,
    local_id: u32,
    peer_id: u32,
    peer: SocketAddr,
    role: Role,
    phase: Phase,
    /// This side sent the ServerHello for the current keys.
    answers: bool,
    /// X25519 key of the hello that this side answered.
    client_key: [u8; 32],
    /// Time of the first answer to that hello.
    answered_us: u64,
    /// The hello of this accepted session came from two addresses. The first
    /// encrypted packet shows which one is correct.
    is_address_open: bool,
    /// Last hello, or the answer to it.
    last_hs_us: u64,
    /// Time from the last hello to the next one.
    hs_retry_us: u64,
    hs_sent_ts32: u32,
    /// Ephemeral caller hybrid X25519 + ML-KEM-768 keypair (dropped once handshake finishes).
    hybrid_kp: Option<Box<HybridKeypair>>,
    /// Cached server `(x25519_pub, mlkem768_ct)` for idempotent ServerHello replies.
    server_pqc: Option<([u8; 32], Box<[u8; MLKEM768_CT_LEN]>)>,
    session: Option<Session>,
    due: Option<u64>,
    queued: bool,
    sent: u64,
    dropped: u64,
    rejected: u64,

    /// Keys of the room and hello version. `None` outside a room.
    room: Option<(Arc<RoomKeys>, u8)>,
    /// Recovery budget that the application asked for.
    asked_latency_us: u64,
    /// An authenticated packet arrived.
    authenticated: bool,
    /// Time to which the send times of the peer show it alive.
    alive: Alive,
    /// A hello of the peer arrived.
    answered: bool,
    reported_connected: bool,
    reported_closed: bool,
    /// Creation of the session, and later the time at which it opened.
    since_us: u64,
    proofs_left: u8,
    next_proof_us: u64,
    /// Last packet that proves to the peer that this end is alive.
    last_tx_us: u64,
    /// The engine can remove the session when its close is complete.
    release: bool,
    /// Removes a session whose close does not complete.
    close_by_us: Option<u64>,
    send_errors: u32,
    last_send_error: io::ErrorKind,
    send_event_us: Option<u64>,
    arrivals: Arrivals,
}

impl SlotEntry {
    fn new(gen: u16, peer: SocketAddr) -> Self {
        Self {
            gen,
            local_id: 0,
            peer_id: 0,
            peer,
            role: Role::Static,
            phase: Phase::Open,
            answers: false,
            client_key: [0; 32],
            answered_us: 0,
            is_address_open: false,
            last_hs_us: 0,
            hs_retry_us: HS_RETRY_US,
            hs_sent_ts32: 0,
            hybrid_kp: None,
            server_pqc: None,
            session: None,
            due: None,
            queued: false,
            sent: 0,
            dropped: 0,
            rejected: 0,
            room: None,
            asked_latency_us: 0,
            authenticated: false,
            alive: Alive::default(),
            answered: false,
            reported_connected: false,
            reported_closed: false,
            since_us: 0,
            proofs_left: 0,
            next_proof_us: 0,
            last_tx_us: 0,
            release: false,
            close_by_us: None,
            send_errors: 0,
            last_send_error: io::ErrorKind::Other,
            send_event_us: None,
            arrivals: Arrivals::default(),
        }
    }

    fn is_closed(&self) -> bool {
        self.session.as_ref().is_none_or(|s| s.closed().is_some())
    }

    /// The session runs its timers and sends packets.
    fn is_running(&self) -> bool {
        self.phase == Phase::Open || self.release
    }

    /// An accepted session whose caller has not proved that it has the keys.
    fn is_half_open(&self) -> bool {
        self.role == Role::Accepted && !self.authenticated && !self.is_closed()
    }

    /// In a room, a different hello cannot take the place of this one yet.
    fn is_held(&self, now: u64) -> bool {
        let end = self.answered_us.saturating_add(room::HOLD_US);
        self.room.is_some() && self.answers && now < end
    }

    /// A dial that can still get its keys from either hello.
    fn is_pending_dial(&self) -> bool {
        self.role == Role::Caller && self.phase != Phase::Open && !self.is_closed()
    }

    /// An open session between two nodes.
    fn is_link(&self) -> bool {
        self.phase == Phase::Open && !self.is_closed()
    }

    /// An accepted session with configured keys whose caller is not proved.
    /// A recorded hello gives such a session the keys and the peer ID of an
    /// earlier one. A packet of this end would then repeat a nonce.
    fn can_repeat_nonces(&self) -> bool {
        self.role == Role::Accepted
            && !self.authenticated
            && self.server_pqc.is_none()
            && self.room.is_none()
    }
}

/// The error concerns the socket. Each other error concerns one destination.
fn is_socket_error(e: &io::Error) -> bool {
    if matches!(
        e.kind(),
        io::ErrorKind::NotConnected | io::ErrorKind::BrokenPipe
    ) {
        return true;
    }
    #[cfg(unix)]
    if matches!(e.raw_os_error(), Some(libc::EBADF | libc::ENOTSOCK)) {
        return true;
    }
    false
}

fn us(d: Duration) -> u64 {
    d.as_micros().min(u64::MAX as u128 / 4) as u64
}

/// Datagram that is not a wavey-rt packet, for example STUN.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawDatagram {
    pub from: SocketAddr,
    pub data: Vec<u8>,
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
    single_listener: bool,
    slots: Vec<SlotEntry>,
    free: Vec<u32>,
    accepted: VecDeque<u32>,
    ready: VecDeque<usize>,
    deadlines: BTreeSet<(u64, usize)>,
    work: VecDeque<usize>,
    outbox: batch::Outbox,
    sender: Box<batch::Sender>,
    registry: Registry,
    blocked: bool,
    read_again: bool,
    /// Longest time between two reads of the socket. Datagrams then do not
    /// wake the poller.
    read_interval: Option<Duration>,
    /// Time of the last read.
    read_us: u64,
    /// Readiness that the poller reports for the socket.
    interest: Option<Interest>,
    /// Arrival times come from the system.
    has_arrival_times: bool,
    /// Time from the system for the datagram that `drain_rx` handles.
    arrival_us: Option<u64>,
    #[cfg(target_vendor = "apple")]
    clock: arrival::Clock,
    /// Time to read again after receive errors.
    rx_retry_us: Option<u64>,
    /// First error of this pass that `service` returns.
    fault: Option<io::Error>,
    room: Option<Room>,
    lifecycle: Lifecycle,
    limits: ListenLimits,
    sources: Sources,
    events: Events,
    hellos: HelloStats,
    send_errors_as_events: bool,
    raw: VecDeque<RawDatagram>,
    raw_capacity: usize,
    raw_dropped: u64,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    rx_batch: Option<Box<batch::RecvBatch>>,
}

const HELLO_LEN: usize = COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN;

fn hello(cfg: &SessionConfig, kind: HandshakeKind, ts: u32) -> [u8; HELLO_LEN] {
    let mut bytes = [0; HELLO_LEN];
    let header = CommonHeader {
        pkt_type: PacketType::Handshake,
        flags: kind as u8,
        path_id: 0,
        payload_len: HANDSHAKE_PAYLOAD_LEN as u16,
        conn_id: cfg.peer_conn_id,
        seq: 0,
        timestamp_us: ts,
    };
    header.encode(&mut bytes);
    let mut body = HandshakePayload {
        pubkey: [0; 32],
        cookie: [0; 32],
        latency_us: cfg.latency_us.min(u32::MAX as u64) as u32,
        max_payload: cfg
            .max_payload
            .clamp(1, wavey_rt_core::fec::MAX_PAYLOAD_LEN) as u16,
        fec_enabled: cfg.fec_mode != FecMode::Off,
        encrypted: cfg.crypto.is_some(),
        peer_conn_id: cfg.local_conn_id,
    };
    body.pubkey[0] = cfg.delivery_mode.wire_tag();
    body.encode(&mut bytes[COMMON_HDR_LEN..]);
    if let Some(keys) = &cfg.crypto {
        body.cookie = keys.sign_hello(&bytes);
        body.encode(&mut bytes[COMMON_HDR_LEN..]);
    }
    bytes
}

fn matches_settings(cfg: &SessionConfig, body: &HandshakePayload) -> bool {
    body.max_payload as usize
        == cfg
            .max_payload
            .clamp(1, wavey_rt_core::fec::MAX_PAYLOAD_LEN)
        && body.fec_enabled == (cfg.fec_mode != FecMode::Off)
        && body.encrypted == cfg.crypto.is_some()
        && body.pubkey[0] == cfg.delivery_mode.wire_tag()
}

fn matches_hello(cfg: &SessionConfig, body: &HandshakePayload, bytes: &[u8]) -> bool {
    if !matches_settings(cfg, body) {
        return false;
    }
    if let Some(keys) = &cfg.crypto {
        let mut canonical = [0; HELLO_LEN];
        canonical.copy_from_slice(bytes);
        canonical[COMMON_HDR_LEN + 32..COMMON_HDR_LEN + 64].fill(0);
        return keys.verify_hello(&canonical, &body.cookie);
    }
    true
}

fn matches_pqc_params(cfg: &SessionConfig, body: &HandshakePayload) -> bool {
    body.encrypted
        && body.max_payload as usize
            == cfg
                .max_payload
                .clamp(1, wavey_rt_core::fec::MAX_PAYLOAD_LEN)
        && body.fec_enabled == (cfg.fec_mode != FecMode::Off)
        && body.cookie[0] == cfg.delivery_mode.wire_tag()
}

/// ClientHello or ServerHello of the hybrid handshake. `key` is the ML-KEM
/// key or the ciphertext, and `N` is the length of the complete datagram.
fn hybrid_hello<const N: usize>(
    kind: HandshakeKind,
    cfg: &SessionConfig,
    peer_conn_id: u32,
    ts: u32,
    x25519: [u8; 32],
    key: &[u8],
    room: Option<&(Arc<RoomKeys>, u8)>,
) -> [u8; N] {
    let hdr = CommonHeader {
        pkt_type: PacketType::Handshake,
        flags: kind as u8,
        path_id: 0,
        payload_len: (HANDSHAKE_PAYLOAD_LEN + key.len()) as u16,
        conn_id: peer_conn_id,
        seq: 0,
        timestamp_us: ts,
    };
    let mut cookie = [0u8; 32];
    cookie[0] = cfg.delivery_mode.wire_tag();
    let body = HandshakePayload {
        pubkey: x25519,
        cookie,
        latency_us: cfg.latency_us.min(u32::MAX as u64) as u32,
        max_payload: cfg
            .max_payload
            .clamp(1, wavey_rt_core::fec::MAX_PAYLOAD_LEN) as u16,
        fec_enabled: cfg.fec_mode != FecMode::Off,
        encrypted: true,
        peer_conn_id: cfg.local_conn_id,
    };
    let mut buf = [0u8; N];
    hdr.encode(&mut buf);
    body.encode(&mut buf[COMMON_HDR_LEN..]);
    buf[HELLO_LEN..].copy_from_slice(key);
    if let Some((keys, version)) = room {
        room::sign(&keys.hello, *version, &mut buf);
    }
    buf
}

/// Requests the largest socket buffers that the system permits.
///
/// Step down from `DEFAULT_UDP_BUF_BYTES` (32 MiB) so macOS/BSD (where
/// `setsockopt` fails with ENOBUFS above `kern.ipc.maxsockbuf` instead of
/// clamping, leaving SO_SNDBUF at 9 KiB and SO_RCVBUF at 768 KiB!) and
/// unprivileged Linux always obtain the largest buffer the kernel permits.
fn grow_buffers(s: &socket2::SockRef) {
    const BUF_LADDER: [usize; 8] = [
        DEFAULT_UDP_BUF_BYTES,
        16 * 1024 * 1024,
        8 * 1024 * 1024,
        6 * 1024 * 1024,
        4 * 1024 * 1024,
        2 * 1024 * 1024,
        1024 * 1024,
        512 * 1024,
    ];
    let _ = BUF_LADDER
        .iter()
        .any(|&sz| s.set_recv_buffer_size(sz).is_ok());
    let _ = BUF_LADDER
        .iter()
        .any(|&sz| s.set_send_buffer_size(sz).is_ok());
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
        grow_buffers(&(&s2).into());
        s2.bind(&bind_addr.into())?;
        Self::with_socket(registry, token, s2.into())
    }

    /// Uses a UDP socket that the application bound, and registers it with
    /// `registry`. The socket keeps its port and becomes non-blocking. The
    /// engine increases its buffers. A socket that is connected to one peer
    /// gives an error.
    pub fn from_socket(
        registry: &Registry,
        token: Token,
        socket: std::net::UdpSocket,
    ) -> io::Result<Self> {
        if socket.peer_addr().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the socket is connected to one peer",
            ));
        }
        socket.set_nonblocking(true)?;
        grow_buffers(&(&socket).into());
        Self::with_socket(registry, token, socket)
    }

    fn with_socket(
        registry: &Registry,
        token: Token,
        std_sock: std::net::UdpSocket,
    ) -> io::Result<Self> {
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
            single_listener: false,
            slots: Vec::with_capacity(64),
            free: Vec::new(),
            accepted: VecDeque::new(),
            ready: VecDeque::new(),
            deadlines: BTreeSet::new(),
            work: VecDeque::new(),
            outbox: batch::Outbox::new(),
            sender: Box::new(batch::Sender::new()),
            registry: registry.try_clone()?,
            blocked: false,
            read_again: false,
            read_interval: None,
            read_us: 0,
            interest: Some(Interest::READABLE),
            has_arrival_times: false,
            arrival_us: None,
            #[cfg(target_vendor = "apple")]
            clock: arrival::Clock::new(),
            rx_retry_us: None,
            fault: None,
            room: None,
            lifecycle: Lifecycle::default(),
            limits: ListenLimits::default(),
            sources: Sources::default(),
            events: Events::default(),
            hellos: HelloStats::default(),
            send_errors_as_events: false,
            raw: VecDeque::new(),
            raw_capacity: 0,
            raw_dropped: 0,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            rx_batch: Some(Box::new(batch::RecvBatch::new())),
        })
    }

    /// Enables passive listener mode: incoming `ClientHello` handshakes
    /// automatically create sessions using `template` and reply with a 1-RTT
    /// `ServerHello`.
    pub fn set_listen_config(&mut self, template: SessionConfig) {
        self.listen_cfg = Some(template);
        self.single_listener = false;
    }

    /// Accept one upstream. Repeated hellos from it are idempotent.
    ///
    /// The upstream keeps its place until the engine removes its session.
    /// `Event::Closed` reports the removal after a close, and
    /// [`remove_session`](Self::remove_session) does it at once.
    pub fn set_single_listener(&mut self, template: SessionConfig) {
        self.listen_cfg = Some(template);
        self.single_listener = true;
    }

    /// Puts the engine into a room, or takes it out with `None`.
    ///
    /// In a room, each hello has a proof of the room key, the handshake uses
    /// the transport key, and a session opens after the first authenticated
    /// packet of the peer. A caller with a wrong key gets no session. The
    /// engine refuses a caller while it has `max_links` open sessions.
    ///
    /// These rules also apply in a room:
    ///
    /// - A dial fails after 3 s, unless `Lifecycle` gives a different time.
    /// - The handshake makes the session keys. The engine ignores
    ///   `SessionConfig::crypto`.
    /// - Two nodes that dial each other at the same time get one session. The
    ///   dial with the larger connection ID gives its keys. Both dials keep
    ///   their connection IDs.
    /// - The engine ignores its own hellos, so it cannot dial itself.
    /// - The proof shows that the peer is a member of the room. It does not
    ///   show which member it is.
    /// - `service` reports the send errors of a peer as events only.
    ///
    /// The change applies to later handshakes. Sessions and dials that exist
    /// continue with their keys.
    pub fn set_room(&mut self, room: Option<RoomKeys>, max_links: usize) {
        match (&mut self.room, room) {
            // The memory of client keys stays.
            (Some(old), Some(new)) if old.has_keys(&new) => old.max_links = max_links,
            (old, new) => *old = new.map(|keys| Room::new(keys, max_links)),
        }
        self.wake_all();
    }

    /// Sets the time limits and the keepalive interval of all sessions.
    pub fn set_lifecycle(&mut self, mut lifecycle: Lifecycle) {
        lifecycle.keepalive = lifecycle.keepalive.map(|t| t.max(MIN_KEEPALIVE));
        self.lifecycle = lifecycle;
        self.wake_all();
    }

    /// Sets the limits for callers.
    pub fn set_listen_limits(&mut self, limits: ListenLimits) {
        self.limits = limits;
        self.wake_all();
    }

    /// Selects how `service` treats a send error of one peer. With `true`, it
    /// returns `Ok`, and the error is available as `Event::SendFailed` and
    /// from [`take_send_errors`](Self::take_send_errors). With `false`, which
    /// is the default, `service` also returns the first error of the pass. In
    /// a room the engine always uses `true`.
    pub fn set_send_errors_as_events(&mut self, on: bool) {
        self.send_errors_as_events = on;
    }

    /// Reads the socket at an interval. This saves processor time when many
    /// small datagrams arrive, because one wake of the thread reads several.
    ///
    /// With an interval, a datagram does not wake the poller. Each call of
    /// [`service`](Self::service) reads the socket, and
    /// [`next_timeout`](Self::next_timeout) is at most the time to the next
    /// read. The interval adds to the delay of media, acknowledgments and
    /// repair requests, so keep it small against `latency_us`. See also
    /// [`set_arrival_times`](Self::set_arrival_times). With `None`, which is
    /// the default, each datagram wakes the poller.
    pub fn set_read_interval(&mut self, interval: Option<Duration>) -> io::Result<()> {
        let old = std::mem::replace(&mut self.read_interval, interval);
        let result = self.watch(self.blocked);
        if result.is_err() {
            self.read_interval = old;
        }
        result
    }

    /// Takes the arrival time of each datagram from the system, and
    /// [`arrival`](Self::arrival) gives the time of a media packet. The
    /// default is `false`: a datagram arrives when `service` reads it. macOS
    /// and iOS have these times. Other systems give the error `Unsupported`.
    ///
    /// The peers then measure the round-trip time without the time that a
    /// datagram waits for its read, when the timer sends the feedback. A
    /// datagram that shows a loss, or the 64th media packet since the last
    /// feedback, starts feedback at its read. The round-trip time of that
    /// feedback contains the wait of the datagram. It is thus at most one
    /// read interval too long.
    pub fn set_arrival_times(&mut self, on: bool) -> io::Result<()> {
        arrival::enable(&self.sock, on)?;
        self.has_arrival_times = on;
        Ok(())
    }

    /// Arrival time of a media packet, with the `seq` of its
    /// [`DeliveredPacket`]. The engine keeps the times of the newest 1,024
    /// packets of a session. A packet that the repair data restored has no
    /// time. A packet that arrives while `service` runs has a later time than
    /// the `now` of that call. See
    /// [`set_arrival_times`](Self::set_arrival_times).
    pub fn arrival(&self, conn_id: u32, seq: u32) -> Option<Instant> {
        let at_us = self.slots[self.slot_of(conn_id)?].arrivals.get(seq)?;
        self.epoch.checked_add(Duration::from_micros(at_us))
    }

    /// Lets the next pass calculate the deadline of each session again.
    fn wake_all(&mut self) {
        for idx in 0..self.slots.len() {
            if self.slots[idx].session.is_some() {
                self.schedule(idx, Some(0));
            }
        }
    }

    /// Takes the next event. An event is available after `service` returns.
    ///
    /// Read the events in a loop. The engine keeps a session that its peer
    /// closed until this function returns `ClosedByPeer`. A call outside of
    /// `service` can also make an event. `next_timeout` is then zero.
    pub fn next_event(&mut self) -> Option<Event> {
        let e = self.events.pop()?;
        self.release_after(e);
        Some(e)
    }

    /// The engine can remove a session when no `ClosedByPeer` event waits.
    fn release_after(&mut self, e: Event) {
        if let Event::ClosedByPeer(id, _) = e {
            if let Some(idx) = self.slot_of(id) {
                self.slots[idx].release = true;
                self.schedule(idx, Some(0));
            }
        }
    }

    fn push_event(&mut self, e: Event) {
        if let Some(dropped) = self.events.push(e) {
            self.release_after(dropped);
        }
    }

    /// Current address of the peer. It changes when an encrypted session gets
    /// its newest packet from a new address.
    pub fn peer(&self, conn_id: u32) -> Option<SocketAddr> {
        self.slot_of(conn_id).map(|idx| self.slots[idx].peer)
    }

    /// Time of the newest authenticated packet of the peer. The time is the
    /// `now` of the `service` call that read it.
    pub fn last_heard(&self, conn_id: u32) -> Option<Instant> {
        let s = self.slots[self.slot_of(conn_id)?].session.as_ref()?;
        Some(self.epoch + Duration::from_micros(s.last_authenticated_rx_us()?))
    }

    /// Number and newest kind of the send errors of one peer since the last
    /// call.
    pub fn take_send_errors(&mut self, conn_id: u32) -> Option<(u32, io::ErrorKind)> {
        let idx = self.slot_of(conn_id)?;
        let e = &mut self.slots[idx];
        let n = std::mem::take(&mut e.send_errors);
        (n > 0).then_some((n, e.last_send_error))
    }

    /// Results of all client hellos.
    pub fn hello_stats(&self) -> HelloStats {
        self.hellos
    }

    /// Keeps as many as `capacity` unread datagrams that are not wavey-rt
    /// packets. The default is 0: the engine discards them.
    ///
    /// The first two bits of a wavey-rt packet are `01`. A STUN message
    /// starts with `00`. In a room, the engine keeps REJECT for itself.
    pub fn set_raw_capacity(&mut self, capacity: usize) {
        self.raw_capacity = capacity;
        self.raw.truncate(capacity);
    }

    /// Takes the next datagram that is not a wavey-rt packet. A datagram that
    /// is longer than the longest wavey-rt packet is not available.
    pub fn next_raw(&mut self) -> Option<RawDatagram> {
        self.raw.pop_front()
    }

    /// Datagrams that arrived while the queue of `set_raw_capacity` was full.
    pub fn raw_dropped(&self) -> u64 {
        self.raw_dropped
    }

    /// Sends one datagram from the socket of the engine, for example a STUN
    /// request or a hole-punch packet. It leaves before this call returns. A
    /// datagram that starts with the bits of a wavey-rt packet gives an error.
    pub fn send_raw(&self, to: SocketAddr, data: &[u8]) -> io::Result<usize> {
        if data.first().is_some_and(|b| b >> 6 == VERSION) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the datagram starts as a wavey-rt packet",
            ));
        }
        self.sock.send_to(data, to)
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
    ///
    /// In a room, the peer can dial this node at the same time. If its hello
    /// arrived first, and less than 3 s ago, this function returns the
    /// connection ID of that session. The session then has the settings of
    /// the listener. If the peer has not proved its keys, the session is also
    /// a dial from then on, because the hello can be a recorded one.
    pub fn connect(&mut self, now: Instant, peer: SocketAddr, mut cfg: SessionConfig) -> u32 {
        let now_us = self.now_us(now);
        if self.room.is_some() {
            cfg.crypto = None;
            if let Some(idx) = self.accepted_from(peer, now_us) {
                if !self.slots[idx].authenticated {
                    self.dial_with(idx, now_us, cfg.latency_us);
                }
                return self.slots[idx].local_id;
            }
        }
        let (slot_idx, conn_id) = self.alloc_slot(peer);
        cfg.local_conn_id = conn_id;
        cfg.peer_conn_id = 0;
        let mut sess = Session::new(cfg);
        sess.paths_mut().add_or_update(0, peer, now_us);
        sess.warm_up();
        let entry = &mut self.slots[slot_idx];
        entry.local_id = conn_id;
        entry.role = Role::Caller;
        entry.phase = Phase::Dialing;
        entry.since_us = now_us;
        entry.asked_latency_us = sess.latency_us();
        entry.hs_sent_ts32 = now_us as u32;
        if sess.config().crypto.is_none() {
            entry.hybrid_kp = Some(Box::new(HybridKeypair::generate()));
        }
        entry.room = self.room.as_ref().map(|r| (r.keys.clone(), r.version));
        entry.session = Some(sess);
        self.start_dial(slot_idx, now_us);
        conn_id
    }

    /// Session of a hello that arrived from `peer` in the last 3 s.
    fn accepted_from(&self, peer: SocketAddr, now: u64) -> Option<usize> {
        let keys = &self.room.as_ref()?.keys;
        (0..self.slots.len())
            .filter(|&i| {
                let e = &self.slots[i];
                e.role == Role::Accepted
                    && e.peer == peer
                    && !e.is_closed()
                    && now < e.since_us.saturating_add(room::DIAL_US)
                    && e.room.as_ref().is_some_and(|(k, _)| Arc::ptr_eq(k, keys))
            })
            .max_by_key(|&i| (self.slots[i].authenticated, self.slots[i].since_us))
    }

    /// Makes a dial of this node from an accepted session. The session keeps
    /// its keys until the peer answers the hello of this node.
    fn dial_with(&mut self, idx: usize, now: u64, latency_us: u64) {
        let e = &mut self.slots[idx];
        e.role = Role::Caller;
        e.is_address_open = false;
        e.since_us = now;
        e.asked_latency_us = latency_us;
        e.hybrid_kp = Some(Box::new(HybridKeypair::generate()));
        self.start_dial(idx, now);
    }

    fn start_dial(&mut self, idx: usize, now: u64) {
        if let (Some(r), Some(kp)) = (&mut self.room, &self.slots[idx].hybrid_kp) {
            // A copy of the hello can come back to this node.
            r.remember(kp.x25519_public_bytes());
        }
        self.send_client_hello(idx, now);
        self.refresh(idx, now);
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
        entry.since_us = now_us;
        entry.last_tx_us = now_us;
        entry.session = Some(sess);
        self.schedule(slot_idx, Some(0));
        conn_id
    }

    fn alloc_slot(&mut self, peer: SocketAddr) -> (usize, u32) {
        let slot_idx = if let Some(idx) = self.free.pop() {
            let e = &mut self.slots[idx as usize];
            *e = SlotEntry::new(e.gen.wrapping_add(1) & 0x3FF, peer);
            idx as usize
        } else {
            self.slots.push(SlotEntry::new(1, peer));
            self.slots.len() - 1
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

    /// True for an open session. In a room, the peer has proved that it has
    /// the session keys. The result is false after either end closes.
    pub fn is_connected(&self, conn_id: u32) -> bool {
        self.slot_of(conn_id).is_some_and(|idx| {
            let e = &self.slots[idx];
            e.phase == Phase::Open && !e.is_closed()
        })
    }

    pub fn is_encrypted(&self, conn_id: u32) -> bool {
        self.slot_of(conn_id)
            .and_then(|idx| self.slots[idx].session.as_ref())
            .is_some_and(Session::is_encrypted)
    }

    /// Pops newly accepted listener session IDs.
    pub fn pop_accepted(&mut self) -> Option<u32> {
        self.accepted.pop_front()
    }

    fn schedule(&mut self, idx: usize, due: Option<u64>) {
        let e = &mut self.slots[idx];
        if e.due == due {
            return;
        }
        if let Some(old) = e.due {
            self.deadlines.remove(&(old, idx));
        }
        e.due = due;
        if let Some(d) = due {
            self.deadlines.insert((d, idx));
        }
    }

    fn refresh(&mut self, idx: usize, now: u64) {
        let limits = [self.open_deadline(idx), self.idle_deadline(idx)];
        let held = self.outbox.holds(idx);
        let e = &mut self.slots[idx];
        let Some(s) = e.session.as_ref() else {
            return;
        };
        let mut due: Option<u64> = limits.into_iter().flatten().min();
        let mut min = |t: u64| due = Some(due.map_or(t, |d| d.min(t)));
        if e.is_running() {
            if s.has_buffered_media() && !e.queued {
                e.queued = true;
                self.ready.push_back(idx);
            }
            if let Some(t) = s.next_timeout_us(now) {
                min(t);
            }
            if e.proofs_left > 0 {
                min(e.next_proof_us);
            }
            if let Some(t) = self.lifecycle.keepalive {
                if s.closed().is_none() && !e.can_repeat_nonces() {
                    min(e.last_tx_us.saturating_add(us(t)));
                }
            }
            if e.release {
                min(if s.is_close_complete(now) {
                    0
                } else {
                    e.close_by_us.unwrap_or(0)
                });
            }
        } else if e.role == Role::Caller {
            min(e.last_hs_us.saturating_add(e.hs_retry_us));
        }
        let due = due.map(|d| if d <= now { 0 } else { d });
        let due = if held {
            due.map(|d| d.max(now + HELD_RETRY_US))
        } else {
            due
        };
        self.schedule(idx, due);
    }

    /// Time at which a session fails that is not open.
    fn open_deadline(&self, idx: usize) -> Option<u64> {
        let e = &self.slots[idx];
        let (limit, in_room) = if e.is_pending_dial() {
            (self.lifecycle.connect_timeout, room::DIAL_US)
        } else if e.is_half_open() {
            (self.limits.half_open_timeout, room::HALF_OPEN_US)
        } else {
            return None;
        };
        let limit = limit.map(us).or(e.room.as_ref().map(|_| in_room))?;
        Some(e.since_us.saturating_add(limit))
    }

    /// Time at which the peer of an open session is lost.
    fn idle_deadline(&self, idx: usize) -> Option<u64> {
        let e = &self.slots[idx];
        let limit = us(self.lifecycle.idle_timeout?);
        if e.phase != Phase::Open || e.is_closed() {
            return None;
        }
        let heard = e.session.as_ref()?.last_authenticated_rx_us();
        let end = heard.unwrap_or(0).max(e.since_us).saturating_add(limit);
        if e.room.is_none() {
            return Some(end);
        }
        Some(end.min(e.alive.until_us().saturating_add(limit.saturating_mul(2))))
    }

    pub fn latency_us(&self, conn_id: u32) -> Option<u64> {
        self.slots[self.slot_of(conn_id)?]
            .session
            .as_ref()
            .map(Session::latency_us)
    }

    pub fn add_path(&mut self, conn_id: u32, path_id: u8, peer: SocketAddr) -> bool {
        let Some(i) = self.slot_of(conn_id) else {
            return false;
        };
        let now = self.now_us(Instant::now());
        self.slots[i]
            .session
            .as_mut()
            .unwrap()
            .paths_mut()
            .add_or_update(path_id, peer, now)
    }

    /// Removes a session and recycles its slab slot. The peer gets no
    /// message, and queued media is lost. See [`close`](Self::close).
    pub fn remove_session(&mut self, conn_id: u32) -> bool {
        if let Some(idx) = self.slot_of(conn_id) {
            self.events.forget(conn_id);
            self.free_slot(idx);
            return true;
        }
        false
    }

    fn free_slot(&mut self, idx: usize) {
        self.schedule(idx, None);
        let conn_id = self.slots[idx].local_id;
        self.accepted.retain(|&c| c != conn_id);
        self.ready.retain(|&i| i != idx);
        self.work.retain(|&i| i != idx);
        self.outbox.cancel(idx);
        let e = &mut self.slots[idx];
        *e = SlotEntry {
            local_id: conn_id,
            ..SlotEntry::new(e.gen, e.peer)
        };
        // The number of generations is limited. A slot that used all of them
        // stays empty, because configured keys need a new connection ID for
        // each session.
        if self.slots[idx].gen != 0 {
            self.free.push(idx as u32);
        }
    }

    /// Removes a session and reports it.
    fn finish(&mut self, idx: usize, why: Option<Event>) {
        let id = self.slots[idx].local_id;
        self.free_slot(idx);
        for e in why.into_iter().chain([Event::Closed(id)]) {
            self.push_event(e);
        }
    }

    /// Closes a session and tells the peer why. Returns false for an unknown
    /// connection ID and for a session that is closed.
    ///
    /// The engine sends the media that is queued, for the recovery budget at
    /// most, and then as many as five copies of the Close packet until the
    /// peer answers. It then removes the session and reports `Event::Closed`.
    /// Continue to call `service` until that event.
    ///
    /// Two sessions end at once and without a Close packet: a dial without an
    /// answer, and an accepted session with configured keys before the first
    /// authenticated packet of the peer.
    pub fn close(&mut self, now: Instant, conn_id: u32, reason: CloseReason) -> bool {
        let now_us = self.now_us(now);
        let Some(idx) = self.slot_of(conn_id) else {
            return false;
        };
        let e = &mut self.slots[idx];
        let new = !e.is_closed();
        if e.phase == Phase::Dialing || new && e.can_repeat_nonces() {
            self.finish(idx, None);
            return new;
        }
        if let Some(s) = e.session.as_mut() {
            s.close(now_us, reason);
        }
        e.release = true;
        self.schedule(idx, Some(0));
        new
    }

    /// Reason and origin of a close, or `None` for an open session.
    pub fn closed(&self, conn_id: u32) -> Option<CloseInfo> {
        self.slots[self.slot_of(conn_id)?]
            .session
            .as_ref()?
            .closed()
    }

    /// Takes the next range of packets that the receiver gave up. See
    /// [`Session::pop_given_up`].
    pub fn pop_given_up(&mut self, conn_id: u32) -> Option<SeqRange> {
        let idx = self.slot_of(conn_id)?;
        let e = &mut self.slots[idx];
        let range = e.session.as_mut()?.pop_given_up();
        if range.is_some() && e.release {
            // A closed session waits for the application to read the reports.
            self.schedule(idx, Some(0));
        }
        range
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
        let res = self.slots[idx]
            .session
            .as_mut()?
            .send_frame(now_us, frame_id, priority, payload);
        if res.is_none() {
            self.slots[idx].rejected += 1;
        } else if self.slots[idx].is_running() {
            self.schedule(idx, Some(0));
        }
        res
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
        self.try_send_unit(
            now, conn_id, frame_id, frag_idx, frag_count, priority, payload,
        )
        .ok()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_send_unit(
        &mut self,
        now: Instant,
        conn_id: u32,
        frame_id: u32,
        frag_idx: u16,
        frag_count: u16,
        priority: Priority,
        payload: &[u8],
    ) -> Result<u32, SendError> {
        let now_us = self.now_us(now);
        let idx = self.slot_of(conn_id).ok_or(SendError::UnknownConnection)?;
        let res = self.slots[idx]
            .session
            .as_mut()
            .unwrap()
            .try_send_unit(now_us, frame_id, frag_idx, frag_count, priority, payload);
        if res.is_err() {
            self.slots[idx].rejected += 1;
        } else if self.slots[idx].is_running() {
            self.schedule(idx, Some(0));
        }
        res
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
        let result = self.slots[idx]
            .session
            .as_mut()?
            .recv_packet_with(now_us, f);
        self.refresh(idx, now_us);
        result
    }

    /// Zero-copy borrow of the next deliverable media packet from *any* active session.
    pub fn recv_any_with<R>(
        &mut self,
        now: Instant,
        mut f: impl FnMut(u32, DeliveredPacket, &[u8]) -> R,
    ) -> Option<R> {
        let now_us = self.now_us(now);
        for _ in 0..self.ready.len() {
            let i = self.ready.pop_front()?;
            let e = &mut self.slots[i];
            e.queued = false;
            let cid = e.local_id;
            let result = e
                .session
                .as_mut()?
                .recv_packet_with(now_us, |m, p| f(cid, m, p));
            self.refresh(i, now_us);
            if result.is_some() {
                return result;
            }
        }
        None
    }

    fn send_client_hello(&mut self, idx: usize, now: u64) {
        let e = &mut self.slots[idx];
        let Some(sess) = e.session.as_ref() else {
            return;
        };
        e.last_hs_us = now;
        e.hs_sent_ts32 = now as u32;
        let cfg = sess.config();
        let sent = if let Some(kp) = e.hybrid_kp.as_ref() {
            // A hello that crossed this dial can have set a larger budget.
            let cfg = SessionConfig {
                latency_us: e.asked_latency_us,
                crypto: None,
                ..cfg.clone()
            };
            let buf: [u8; HELLO_LEN + MLKEM768_EK_LEN] = hybrid_hello(
                HandshakeKind::ClientHello,
                &cfg,
                0,
                e.hs_sent_ts32,
                kp.x25519_public_bytes(),
                &kp.mlkem_ek_bytes(),
                e.room.as_ref(),
            );
            self.sock.send_to(&buf, e.peer)
        } else {
            let bytes = hello(cfg, HandshakeKind::ClientHello, e.hs_sent_ts32);
            self.sock.send_to(&bytes, e.peer)
        };
        self.note_hello(idx, now, sent);
    }

    /// Answers a hello from `to` with the keys that the session has.
    fn send_server_hello(&mut self, idx: usize, now: u64, to: SocketAddr, echo_ts32: u32) {
        let e = &self.slots[idx];
        let Some(cfg) = e.session.as_ref().map(Session::config) else {
            return;
        };
        let sent = if let Some((srv_x, ct)) = e.server_pqc.as_ref() {
            let buf: [u8; HELLO_LEN + MLKEM768_CT_LEN] = hybrid_hello(
                HandshakeKind::ServerHello,
                cfg,
                cfg.peer_conn_id,
                echo_ts32,
                *srv_x,
                &ct[..],
                e.room.as_ref(),
            );
            self.sock.send_to(&buf, to)
        } else {
            let bytes = hello(cfg, HandshakeKind::ServerHello, echo_ts32);
            self.sock.send_to(&bytes, to)
        };
        self.note_hello(idx, now, sent);
        let e = &self.slots[idx];
        if e.room.is_some() && e.phase == Phase::Open && !e.is_closed() {
            // The caller sends its hello again until this packet arrives.
            self.send_proof(idx, now);
        }
    }

    /// Sends one keepalive, which proves the keys of a room to the peer. The
    /// session holds its media, so the packet does not use the media queue.
    fn send_proof(&mut self, idx: usize, now: u64) {
        let e = &mut self.slots[idx];
        let Some(s) = e.session.as_mut() else {
            return;
        };
        let mut buf = [0; MAX_DATAGRAM_LEN];
        s.queue_keepalive(now);
        if e.phase == Phase::Open {
            return self.schedule(idx, Some(0));
        }
        let Some((_, n)) = s.poll_transmit(now, &mut buf) else {
            return;
        };
        let sent = self.sock.send_to(&buf[..n], e.peer);
        if sent.is_ok() {
            e.sent += 1;
            e.last_tx_us = now;
        }
        self.note_hello(idx, now, sent);
    }

    fn note_hello(&mut self, idx: usize, now: u64, sent: io::Result<usize>) {
        if let Err(e) = sent {
            let transient = e.kind() == io::ErrorKind::WouldBlock;
            #[cfg(unix)]
            let transient = transient || e.raw_os_error() == Some(libc::ENOBUFS);
            if !transient {
                self.note_send_error(idx, now, e, true);
            }
        }
    }

    /// Records a send error for its peer. An error of the socket, and each
    /// error of a media packet in the default mode, is also for `service`.
    fn note_send_error(&mut self, idx: usize, now: u64, err: io::Error, hello: bool) {
        let e = &mut self.slots[idx];
        e.send_errors = e.send_errors.saturating_add(1);
        e.last_send_error = err.kind();
        if e.send_event_us
            .is_none_or(|t| now.saturating_sub(t) >= SEND_EVENT_US)
        {
            e.send_event_us = Some(now);
            let event = Event::SendFailed(e.local_id, err.kind());
            self.push_event(event);
        }
        let as_events = self.send_errors_as_events || self.room.is_some();
        let is_fault = if as_events {
            is_socket_error(&err)
        } else {
            !hello
        };
        if is_fault {
            self.fault.get_or_insert(err);
        }
    }

    fn refuse(&mut self, now: u64, from: SocketAddr, why: HelloError) {
        *match why {
            HelloError::WrongKey => &mut self.hellos.wrong_key,
            HelloError::Version(_) => &mut self.hellos.wrong_version,
            HelloError::Settings => &mut self.hellos.wrong_settings,
            HelloError::Full => &mut self.hellos.full,
            HelloError::TooMany => &mut self.hellos.too_many,
        } += 1;
        if let Some(dropped) = self.events.refused(now, from, why) {
            self.release_after(dropped);
        }
    }

    /// Session that answered this hello before. A caller in a room can get
    /// another address during its dial, and a copy of its hello can arrive
    /// first. The first encrypted packet then sets the address.
    fn answered_by(&self, from: SocketAddr, hs: &HandshakePayload) -> Option<usize> {
        self.slots.iter().position(|e| {
            let is_caller = if e.room.is_some() && !e.authenticated {
                e.client_key == hs.pubkey
            } else {
                e.peer == from
            };
            e.answers && e.session.is_some() && is_caller && e.peer_id == hs.peer_conn_id
        })
    }

    fn end_half_open(&mut self, idx: usize) {
        let id = self.slots[idx].local_id;
        let why = Event::ConnectFailed(id, ConnectError::Unauthenticated);
        self.finish(idx, Some(why));
    }

    fn half_open(&self) -> impl Iterator<Item = (usize, &SlotEntry)> {
        let all = self.slots.iter().enumerate();
        all.filter(|(_, e)| e.is_half_open())
    }

    /// Accepted sessions of a room without an authenticated packet.
    fn half_open_limit(&self) -> usize {
        let limit = self.room.as_ref().map_or(0, Room::half_open_limit);
        self.limits.max_half_open.unwrap_or(limit).max(1)
    }

    fn above_source_limit(&mut self, now: u64, from: SocketAddr) -> bool {
        self.limits
            .hellos_per_source
            .is_some_and(|n| !self.sources.admit(now, from.ip(), n))
    }

    /// Makes space for one accepted session. There can be `limit` half-open
    /// sessions, and as many that are closed.
    ///
    /// The source with the most half-open sessions loses its oldest one. One
    /// source that sends recorded hellos thus removes its own sessions. In a
    /// room, each new session keeps its place for the round trip of a caller.
    fn make_space(&mut self, limit: usize, now: u64) {
        let limit = limit.max(1);
        let of = |e: &SlotEntry| (event::network(e.peer.ip()), e.peer);
        loop {
            let half: Vec<usize> = self.half_open().map(|(i, _)| i).collect();
            if half.len() < limit {
                break;
            }
            let free = half.iter().filter(|&&i| !self.slots[i].is_held(now));
            let victim = free.copied().max_by_key(|&i| {
                let (net, addr) = of(&self.slots[i]);
                let others = half.iter().map(|&j| of(&self.slots[j]));
                let same = others.fold((0, 0), |n, o| {
                    (
                        n.0 + usize::from(o.0 == net),
                        n.1 + usize::from(o.1 == addr),
                    )
                });
                (same, Reverse(self.slots[i].since_us))
            });
            let Some(idx) = victim else {
                break;
            };
            self.end_half_open(idx);
        }
        loop {
            let closed = |e: &SlotEntry| {
                let s = e.session.as_ref().filter(|_| e.role == Role::Accepted)?;
                s.closed().map(|c| c.at_us)
            };
            let all = || (0..self.slots.len()).filter_map(|i| Some((closed(&self.slots[i])?, i)));
            if all().count() < limit {
                break;
            }
            let Some((_, idx)) = all().min() else {
                break;
            };
            self.finish(idx, None);
        }
    }

    /// The one session of a single listener. It keeps its place after a close,
    /// so that media of two upstreams cannot mix.
    fn has_single_session(&self) -> bool {
        self.single_listener
            && self
                .slots
                .iter()
                .any(|e| e.role != Role::Caller && e.phase == Phase::Open && e.session.is_some())
    }

    /// True while the room has no place for one more open session.
    fn is_full(&self) -> bool {
        let links = self.slots.iter().filter(|e| e.is_link()).count();
        self.room.as_ref().is_some_and(|r| links >= r.max_links) || self.has_single_session()
    }

    fn on_client_hello(
        &mut self,
        now: u64,
        from: SocketAddr,
        common: &CommonHeader,
        hs: &HandshakePayload,
        data: &[u8],
    ) {
        if common.conn_id != 0 {
            return;
        }
        if self.room.is_some() {
            return self.on_room_hello(now, from, common, hs, data);
        }
        let Some(cfg) = self.listen_cfg.as_ref() else {
            return;
        };
        let is_pqc = cfg.crypto.is_none();
        let key_len = if is_pqc { MLKEM768_EK_LEN } else { 0 };
        if data.len() != HELLO_LEN + key_len
            || common.payload_len as usize != HANDSHAKE_PAYLOAD_LEN + key_len
        {
            return self.refuse(now, from, HelloError::Settings);
        }
        if is_pqc && room::is_room_hello(&hs.cookie) {
            return self.refuse(now, from, HelloError::WrongKey);
        }
        if is_pqc && !matches_pqc_params(cfg, hs) {
            return self.refuse(now, from, HelloError::Settings);
        }
        if !is_pqc && !matches_hello(cfg, hs, data) {
            let why = if matches_settings(cfg, hs) {
                HelloError::WrongKey
            } else {
                HelloError::Settings
            };
            return self.refuse(now, from, why);
        }
        if let Some(idx) = self.answered_by(from, hs) {
            self.hellos.repeated += 1;
            return self.send_server_hello(idx, now, from, common.timestamp_us);
        }
        if self.has_single_session() {
            return self.refuse(now, from, HelloError::Full);
        }
        if self.above_source_limit(now, from) {
            return self.refuse(now, from, HelloError::TooMany);
        }
        if let Some(n) = self.limits.max_half_open {
            self.make_space(n, now);
        }
        self.answer_hello(now, from, common, hs, data, None);
    }

    /// The checks of `docs/PROTOCOL.md`, section 7.3, in that order.
    fn on_room_hello(
        &mut self,
        now: u64,
        from: SocketAddr,
        common: &CommonHeader,
        hs: &HandshakePayload,
        data: &[u8],
    ) {
        let Some(room) = &self.room else {
            return;
        };
        // A dial of this node to the caller, in the current room, that has no
        // keys or the keys of another hello. The other hello can be a recorded
        // one. A dial that has an answer of the peer keeps it, because the
        // peer can have opened that session.
        let own = (0..self.slots.len())
            .filter(|&i| {
                let e = &self.slots[i];
                e.is_pending_dial()
                    && (e.phase == Phase::Dialing || e.answers)
                    && e.peer == from
                    && e.room
                        .as_ref()
                        .is_some_and(|(keys, _)| Arc::ptr_eq(keys, &room.keys))
            })
            .max_by_key(|&i| self.slots[i].local_id);
        if own.is_none() && self.listen_cfg.is_none() {
            return;
        }
        // 1 and 2: length and proof.
        if data.len() != HELLO_LEN + MLKEM768_EK_LEN
            || common.payload_len as usize != HANDSHAKE_PAYLOAD_LEN + MLKEM768_EK_LEN
            || !room::verify(&room.keys.hello, data)
        {
            return self.refuse(now, from, HelloError::WrongKey);
        }
        // 3: a hello of this node that came back. It would connect the node to
        // itself, and anybody can send it back without a key.
        let is_own = |e: &SlotEntry| {
            let kp = e.hybrid_kp.as_ref();
            kp.is_some_and(|kp| kp.x25519_public_bytes() == hs.pubkey)
        };
        if self.slots.iter().any(is_own) {
            self.hellos.replayed += 1;
            return;
        }
        // 4 and 5: version, and then the settings that this version fixes.
        let version = room::version(data);
        if !room.supports(version) {
            let (low, high) = room.versions;
            let why = Refusal::Version { low, high };
            self.send_reject(from, &room.keys, why, hs.peer_conn_id, &hs.pubkey);
            return self.refuse(now, from, HelloError::Version(version));
        }
        let cfg = match own {
            Some(idx) => self.slots[idx].session.as_ref().map(Session::config),
            None => self.listen_cfg.as_ref(),
        };
        if !cfg.is_some_and(|cfg| matches_pqc_params(cfg, hs)) {
            return self.refuse(now, from, HelloError::Settings);
        }
        // 6: a copy of a hello that has a session. If a copy from another
        // address came first, the dial of this node gets the hello.
        let answered = self.answered_by(from, hs);
        let other = answered.filter(|&i| own.is_some() && self.slots[i].is_half_open());
        if let (Some(idx), None) = (answered, other) {
            let e = &mut self.slots[idx];
            e.is_address_open |= e.role == Role::Accepted && e.peer != from;
            self.hellos.repeated += 1;
            return self.send_server_hello(idx, now, from, common.timestamp_us);
        }
        // Both nodes dial. The dial with the larger connection ID gives the
        // keys. The peer applies the same rule to the hello of this node.
        let crossed = self.slots.iter().any(|e| {
            e.role == Role::Caller
                && e.phase != Phase::Dialing
                && !e.is_closed()
                && e.peer == from
                && e.peer_id == hs.peer_conn_id
        });
        if crossed || own.is_some_and(|i| self.slots[i].local_id >= hs.peer_conn_id) {
            self.hellos.crossed += 1;
            if let Some(idx) = own {
                // The peer waits for the hello of this dial, and its own hello
                // shows that the path is open.
                self.slots[idx].hs_retry_us = HS_RETRY_US;
                self.refresh(idx, now);
            }
            return;
        }
        // 7: links. The caller can lose a REJECT, so its next hello gets one.
        if self.is_full() {
            if let Some(r) = &self.room {
                self.send_reject(from, &r.keys, Refusal::Full, hs.peer_conn_id, &hs.pubkey);
            }
            return self.refuse(now, from, HelloError::Full);
        }
        // 8: a recorded hello.
        if other.is_none() && self.room.as_ref().is_some_and(|r| r.has_seen(&hs.pubkey)) {
            self.hellos.replayed += 1;
            return;
        }
        // 9: a place for the session, and new sessions in this interval. The
        // next hello of the caller is still valid.
        let limit = self.half_open_limit();
        let has_place = match own {
            Some(i) => !self.slots[i].is_held(now),
            None => {
                self.half_open().count() < limit || self.half_open().any(|(_, e)| !e.is_held(now))
            }
        };
        if !has_place || !self.room.as_mut().is_some_and(|r| r.admit(now)) {
            self.hellos.too_many += 1;
            return;
        }
        if self.above_source_limit(now, from) {
            return self.refuse(now, from, HelloError::TooMany);
        }
        // 10: sessions that are not open, and closed sessions.
        if own.is_none() {
            self.make_space(limit, now);
        }
        if let Some(idx) = other {
            self.end_half_open(idx);
        }
        // 11: memory and session.
        if let Some(r) = &mut self.room {
            r.remember(hs.pubkey);
        }
        self.answer_hello(now, from, common, hs, data, own);
    }

    /// Sends REJECT for the dial `caller` with the X25519 key `client`.
    fn send_reject(
        &self,
        to: SocketAddr,
        keys: &RoomKeys,
        why: Refusal,
        caller: u32,
        client: &[u8; 32],
    ) {
        let versions = self
            .room
            .as_ref()
            .map_or((room::VERSION, room::VERSION), |r| r.versions);
        let d = room::reject(&keys.hello, versions, why, caller, client);
        let _ = self.sock.send_to(&d, to);
    }

    /// Checks the links again when the caller of an accepted session proves
    /// its keys. Several callers can prove them for the last free link.
    fn admit(&mut self, idx: usize, now: u64) -> bool {
        let e = &self.slots[idx];
        if e.role != Role::Accepted || !self.is_full() {
            return true;
        }
        let (id, peer) = (e.local_id, e.peer);
        if let Some((keys, _)) = &e.room {
            self.send_reject(peer, keys, Refusal::Full, e.peer_id, &e.client_key);
        }
        self.refuse(now, peer, HelloError::Full);
        self.finish(idx, Some(Event::ConnectFailed(id, ConnectError::Full)));
        false
    }

    /// Makes the session for a hello that passed all checks, or gives its
    /// keys to the dial `own` of this node.
    fn answer_hello(
        &mut self,
        now: u64,
        from: SocketAddr,
        common: &CommonHeader,
        hs: &HandshakePayload,
        data: &[u8],
        own: Option<usize>,
    ) {
        let link = self.room.as_ref().map(|r| (r.keys.clone(), r.version));
        let Some(mut cfg) = own.map_or_else(
            || self.listen_cfg.clone(),
            |i| self.slots[i].session.as_ref().map(|s| s.config().clone()),
        ) else {
            return;
        };
        if link.is_some() {
            cfg.crypto = None;
        }
        if let Some(i) = own {
            cfg.latency_us = self.slots[i].asked_latency_us;
        }
        let mut server_pqc = None;
        if cfg.crypto.is_none() {
            let Ok(ek) = data[HELLO_LEN..].try_into() else {
                return;
            };
            let psk = link.as_ref().map(|(keys, _)| &keys.psk[..]);
            let Some((srv_x, ct, crypto)) = hybrid_encapsulate(&hs.pubkey, ek, psk) else {
                return;
            };
            cfg.crypto = Some(crypto);
            server_pqc = Some((srv_x, Box::new(ct)));
        }
        cfg.peer_conn_id = hs.peer_conn_id;
        cfg.latency_us = cfg
            .latency_us
            .max(hs.latency_us as u64)
            .min(u32::MAX as u64);
        self.hellos.accepted += 1;
        let phase = if link.is_some() {
            Phase::Confirming
        } else {
            Phase::Open
        };
        let idx = if let Some(idx) = own {
            let e = &mut self.slots[idx];
            if let (Some(s), Some(crypto)) = (e.session.as_mut(), cfg.crypto) {
                s.set_crypto(crypto);
                s.set_peer_conn_id(cfg.peer_conn_id);
                s.set_latency_us(cfg.latency_us);
            }
            idx
        } else {
            let (idx, id) = self.alloc_slot(from);
            cfg.local_conn_id = id;
            let mut sess = Session::new(cfg);
            sess.paths_mut().add_or_update(0, from, now);
            sess.warm_up();
            let e = &mut self.slots[idx];
            e.local_id = id;
            e.role = Role::Accepted;
            e.room = link;
            e.since_us = now;
            e.last_tx_us = now;
            e.session = Some(sess);
            self.accepted.push_back(id);
            self.push_event(Event::Accepted(id));
            idx
        };
        let e = &mut self.slots[idx];
        e.peer_id = hs.peer_conn_id;
        e.answers = true;
        e.client_key = hs.pubkey;
        e.answered_us = now;
        e.answered = true;
        e.phase = phase;
        e.server_pqc = server_pqc;
        self.send_server_hello(idx, now, from, common.timestamp_us);
        self.refresh(idx, now);
    }

    fn on_server_hello(
        &mut self,
        now: u64,
        from: SocketAddr,
        common: &CommonHeader,
        hs: &HandshakePayload,
        data: &[u8],
    ) {
        let Some(idx) = self.slot_of(common.conn_id) else {
            return;
        };
        let e = &mut self.slots[idx];
        if e.peer != from || !e.is_pending_dial() {
            return;
        }
        let Some(sess) = e.session.as_mut() else {
            return;
        };
        if let Some((keys, _)) = &e.room {
            // The peer has no room key or a different one.
            if !room::verify(&keys.hello, data) {
                e.answered = true;
                return;
            }
        }
        // Each end answered the hello of the other one. The larger connection
        // ID gives the keys, as in `on_room_hello`.
        if e.answers && e.peer_id == hs.peer_conn_id && e.local_id < hs.peer_conn_id {
            return;
        }
        if u64::from(hs.latency_us) < e.asked_latency_us {
            return;
        }
        if let Some(kp) = e.hybrid_kp.as_ref() {
            if data.len() != HELLO_LEN + MLKEM768_CT_LEN
                || common.payload_len as usize != HANDSHAKE_PAYLOAD_LEN + MLKEM768_CT_LEN
                || !matches_pqc_params(sess.config(), hs)
            {
                return;
            }
            let Ok(ct) = data[HELLO_LEN..].try_into() else {
                return;
            };
            let psk = e.room.as_ref().map(|(keys, _)| &keys.psk[..]);
            // The key pair stays until this step is successful.
            let Some(crypto) = kp.decapsulate(&hs.pubkey, ct, psk) else {
                return;
            };
            sess.set_crypto(crypto);
        } else if data.len() != HELLO_LEN
            || common.payload_len as usize != HANDSHAKE_PAYLOAD_LEN
            || !matches_hello(sess.config(), hs, data)
        {
            return;
        }
        sess.set_peer_conn_id(hs.peer_conn_id);
        sess.set_latency_us(hs.latency_us.into());
        let rtt = (now as u32).wrapping_sub(common.timestamp_us) as u64;
        if (50..5_000_000).contains(&rtt) {
            sess.seed_rtt_us(rtt);
        }
        e.peer_id = hs.peer_conn_id;
        e.answered = true;
        e.answers = false;
        e.server_pqc = None;
        if e.room.is_some() {
            // The session opens when the peer proves that it has the keys.
            // The proof of this end can be lost, so the copies start again
            // with the first interval.
            e.phase = Phase::Confirming;
            e.last_hs_us = now;
            e.hs_retry_us = HS_RETRY_US;
            self.send_proof(idx, now);
            self.refresh(idx, now);
        } else {
            self.open(idx, now);
        }
    }

    fn open(&mut self, idx: usize, now: u64) {
        let e = &mut self.slots[idx];
        e.phase = Phase::Open;
        e.hybrid_kp = None;
        e.since_us = now;
        e.last_tx_us = now;
        if e.is_closed() {
            // The peer sent a Close as its first packet, or the application
            // closed this session. The caller can have the keys only now.
            if let Some(s) = e.session.as_mut() {
                s.repeat_close(now);
            }
            return self.schedule(idx, Some(0));
        }
        if e.room.is_some() && e.answers {
            // The caller waits for a packet, and a packet can be lost.
            e.proofs_left = PROOF_COPIES;
            e.next_proof_us = now;
        }
        self.report_connected(idx);
        self.schedule(idx, Some(0));
    }

    fn report_connected(&mut self, idx: usize) {
        let e = &mut self.slots[idx];
        // An answer can arrive after the application closed the session.
        if !e.release && !std::mem::replace(&mut e.reported_connected, true) {
            let event = Event::Connected(e.local_id);
            self.push_event(event);
        }
    }

    /// REJECT ends the dial that it names, when its MAC is correct and it comes
    /// from the address of the dial.
    fn on_reject(&mut self, from: SocketAddr, data: &[u8]) {
        let id = room::reject_caller(data);
        let Some(idx) = self.slot_of(id) else {
            return;
        };
        let e = &self.slots[idx];
        // A dial that answered a hello of the peer has another way to open.
        if e.peer != from || !e.is_pending_dial() || e.answers {
            return;
        }
        if let (Some((keys, _)), Some(kp)) = (&e.room, &e.hybrid_kp) {
            if let Some(why) = room::open_reject(&keys.hello, data, &kp.x25519_public_bytes()) {
                self.finish(idx, Some(Event::Refused(id, why)));
            }
        }
    }

    fn on_raw(&mut self, from: SocketAddr, data: &[u8]) {
        if self.raw_capacity == 0 {
            return;
        }
        // The receive buffer can cut a longer datagram.
        if self.raw.len() < self.raw_capacity && data.len() <= MAX_DATAGRAM_LEN {
            self.raw.push_back(RawDatagram {
                from,
                data: data.to_vec(),
            });
        } else {
            self.raw_dropped += 1;
        }
    }

    fn handle_incoming_dgram(&mut self, now_us: u64, from: SocketAddr, data: &mut [u8]) {
        if data.first().is_none_or(|b| b >> 6 != VERSION) {
            if self.room.is_some() && room::is_reject(data) {
                self.on_reject(from, data);
            } else {
                self.on_raw(from, data);
            }
            return;
        }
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
            if hs.peer_conn_id == 0 {
                return;
            }
            match kind {
                HandshakeKind::ClientHello => {
                    self.on_client_hello(now_us, from, &common, &hs, data);
                }
                HandshakeKind::ServerHello => {
                    self.on_server_hello(now_us, from, &common, &hs, data);
                }
                _ => {}
            }
            return;
        }

        if let Some(idx) = self.slot_of(common.conn_id) {
            let e = &mut self.slots[idx];
            if e.phase == Phase::Dialing {
                return;
            }
            let s = e.session.as_mut().unwrap();
            let known = s.paths_mut().peer_of(common.path_id) == Some(from);
            if !known
                && (s.config().crypto.is_none()
                    || !matches!(
                        common.pkt_type,
                        PacketType::SourceData
                            | PacketType::CodedRepair
                            | PacketType::Feedback
                            | PacketType::Close
                    ))
            {
                return;
            }
            if s.on_datagram(now_us, data) {
                if common.pkt_type == PacketType::SourceData {
                    if let Some(at_us) = self.arrival_us {
                        e.arrivals.add(common.seq, at_us);
                    }
                }
                let (path, sent) = (common.path_id, common.timestamp_us);
                if common.pkt_type == PacketType::PathProbe {
                    // Anybody can send a probe.
                    s.paths_mut().on_rx(path, from, now_us);
                } else {
                    let is_newest = s.is_newest_rx();
                    let paths = s.paths_mut();
                    if e.is_address_open && !e.authenticated {
                        paths.add_or_update(path, from, now_us);
                    }
                    paths.on_authentic_rx(path, from, now_us, sent, is_newest);
                    e.peer = paths.peer_of(0).unwrap_or(e.peer);
                    if !e.authenticated {
                        e.alive = Alive::start(now_us, sent);
                    } else if is_newest {
                        e.alive.on_rx(common.pkt_type, now_us, sent);
                    }
                }
                let first = !e.authenticated && s.last_authenticated_rx_us().is_some();
                let closed = s
                    .closed()
                    .filter(|c| c.origin == CloseOrigin::Peer && !e.reported_closed);
                if first {
                    let confirming = e.phase == Phase::Confirming;
                    if confirming && !self.admit(idx, now_us) {
                        return;
                    }
                    self.slots[idx].authenticated = true;
                    if confirming {
                        self.open(idx, now_us);
                    } else {
                        self.report_connected(idx);
                    }
                }
                if let Some(c) = closed {
                    let e = &mut self.slots[idx];
                    e.reported_closed = true;
                    let event = Event::ClosedByPeer(e.local_id, c.reason);
                    self.push_event(event);
                }
                self.schedule(idx, Some(0));
            }
        }
    }

    /// Drains incoming UDP datagrams (via `recvmmsg(64)` on Linux), runs due
    /// timers, and flushes paced outgoing datagrams (via `sendmmsg(64)` on Linux).
    ///
    /// Each call serves every session. An error does not stop the pass. The
    /// result is the first receive error, or else the first send error that
    /// [`set_send_errors_as_events`](Self::set_send_errors_as_events) selects.
    pub fn service(&mut self, now: Instant) -> io::Result<()> {
        let now_us = self.now_us(now);

        // 1. Drain readable UDP socket.
        let received = self.drain_rx(now_us);
        self.read_us = now_us;

        // Retry the retained suffix first. Each session gets at most one
        // turn per pass even if its next deadline is already due.
        if self.blocked || !self.outbox.is_empty() {
            self.flush_pending(now_us);
        }
        while let Some(&(due, idx)) = self.deadlines.first() {
            if due > now_us {
                break;
            }
            self.deadlines.pop_first();
            self.slots[idx].due = None;
            self.work.push_back(idx);
        }
        while let Some(idx) = self.work.pop_front() {
            self.run_slot(idx, now_us);
        }
        if !self.blocked && !self.outbox.is_empty() {
            self.flush_pending(now_us);
        }
        self.events.mark_served();
        let fault = self.fault.take();
        received?;
        fault.map_or(Ok(()), Err)
    }

    /// One turn of a session that is due.
    fn run_slot(&mut self, idx: usize, now: u64) {
        if self.end_if_due(idx, now) {
            return;
        }
        let e = &mut self.slots[idx];
        let is_running = e.is_running();
        let Some(s) = e.session.as_mut() else {
            return;
        };
        if is_running {
            s.on_timer(now);
            if e.proofs_left > 0 && now >= e.next_proof_us {
                s.queue_keepalive(now);
                e.proofs_left -= 1;
                e.next_proof_us = now + HS_RETRY_US;
            }
            if !self.blocked {
                self.stage(idx, now);
                self.keep_alive(idx, now);
            }
        } else if e.role == Role::Caller && now >= e.last_hs_us.saturating_add(e.hs_retry_us) {
            e.hs_retry_us = (2 * e.hs_retry_us).min(HS_LONGEST_RETRY_US);
            self.send_client_hello(idx, now);
            let e = &self.slots[idx];
            if e.phase == Phase::Confirming && !e.answers {
                self.send_proof(idx, now);
            }
        }
        self.refresh(idx, now);
    }

    /// Removes a session at the end of its close or at one of its limits.
    fn end_if_due(&mut self, idx: usize, now: u64) -> bool {
        let e = &mut self.slots[idx];
        let id = e.local_id;
        let Some(s) = e.session.as_ref() else {
            return true;
        };
        if e.release {
            let end = *e
                .close_by_us
                .get_or_insert(now + 2 * s.latency_us().min(MAX_CLOSE_BUDGET_US) + CLOSE_US);
            if s.is_close_complete(now) || now >= end {
                self.finish(idx, None);
                return true;
            }
            return false;
        }
        // An unread datagram can come from the peer. A flood that never ends
        // delays the limit by one second.
        let limit = if self.read_again {
            now.saturating_sub(1_000_000)
        } else {
            now
        };
        if self.open_deadline(idx).is_some_and(|t| limit >= t) {
            let e = &self.slots[idx];
            let why = if e.answered {
                ConnectError::Unauthenticated
            } else {
                ConnectError::NoAnswer
            };
            let fail = Event::ConnectFailed(id, why);
            if e.phase == Phase::Confirming && !e.answers {
                // The peer can have an open session, because its packets can
                // be lost while the packets of this end arrive.
                let e = &mut self.slots[idx];
                if let Some(s) = e.session.as_mut() {
                    s.abort(now, CloseReason::TIMEOUT);
                }
                e.release = true;
                self.push_event(fail);
                return self.end_if_due(idx, now);
            }
            self.finish(idx, Some(fail));
            return true;
        }
        if self.idle_deadline(idx).is_some_and(|t| limit >= t) {
            self.finish(idx, Some(Event::PeerLost(id)));
            return true;
        }
        false
    }

    fn keep_alive(&mut self, idx: usize, now: u64) {
        let Some(interval) = self.lifecycle.keepalive else {
            return;
        };
        let e = &mut self.slots[idx];
        if e.is_closed() || e.can_repeat_nonces() || now < e.last_tx_us.saturating_add(us(interval))
        {
            return;
        }
        if let Some(s) = e.session.as_mut() {
            s.queue_keepalive(now);
            self.stage(idx, now);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn drain_rx(&mut self, now_us: u64) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let fd = self.sock.as_raw_fd();
        let Some(mut rx) = self.rx_batch.take() else {
            return Ok(());
        };
        let mut total = 0usize;
        let mut errors = 0;
        let mut res = Ok(());
        self.rx_retry_us = None;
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
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) => {
                    errors += 1;
                    if res.is_ok() {
                        res = Err(e);
                    }
                    if errors == MAX_RX_ERRORS {
                        self.rx_retry_us = Some(now_us + RX_RETRY_US);
                        break;
                    }
                }
            }
        }
        self.read_again = total >= MAX_READ_PER_PASS;
        self.rx_batch = Some(rx);
        res
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn drain_rx(&mut self, now_us: u64) -> io::Result<()> {
        self.read_again = false;
        self.rx_retry_us = None;
        // A datagram arrived after the last read, and it can arrive during
        // this pass. The time of the session does not go back, and it does not
        // go past the time of the pass.
        let mut newest_us = self.read_us.min(now_us);
        #[cfg(target_vendor = "apple")]
        if self.has_arrival_times {
            self.clock.set(self.epoch);
        }
        let mut buf = [0; MAX_DATAGRAM_LEN + 64];
        let mut errors = 0;
        let mut res = Ok(());
        for _ in 0..MAX_READ_PER_PASS {
            match self.read_one(&mut buf) {
                Ok((n, from, at_us)) => {
                    newest_us = at_us.map_or(now_us, |t| t.clamp(newest_us, now_us));
                    self.arrival_us = at_us;
                    self.handle_incoming_dgram(newest_us, from, &mut buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return res,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) => {
                    errors += 1;
                    if res.is_ok() {
                        res = Err(e);
                    }
                    // The socket gives errors only, or data waits behind
                    // them. Read again after a pause.
                    if errors == MAX_RX_ERRORS {
                        self.rx_retry_us = Some(now_us + RX_RETRY_US);
                        return res;
                    }
                }
            }
        }
        self.read_again = true;
        res
    }

    /// One datagram, its source and its arrival time.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn read_one(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr, Option<u64>)> {
        #[cfg(target_vendor = "apple")]
        if self.has_arrival_times {
            return arrival::recv_from(&self.sock, &self.clock, buf);
        }
        self.sock.recv_from(buf).map(|(n, from)| (n, from, None))
    }

    fn flush_pending(&mut self, now: u64) {
        loop {
            let entries = &mut self.slots;
            let mut failed = None;
            let result = self.outbox.flush(
                now,
                |packets| self.sender.submit(&self.sock, packets),
                |p, sent| {
                    let e = &mut entries[p.owner];
                    if e.local_id == p.id {
                        if sent {
                            e.sent += 1;
                        } else {
                            e.dropped += 1;
                        }
                    }
                    failed = (!sent).then_some((p.owner, p.id));
                },
            );
            // An error took one packet. The others still wait.
            match (result, failed) {
                (Err(e), Some((idx, id))) if self.slots[idx].local_id == id => {
                    self.note_send_error(idx, now, e, false);
                }
                (Err(_), _) => (),
                (Ok(_), _) => break,
            }
        }
        let blocked = self.outbox.is_blocked();
        if self.blocked != blocked {
            match self.watch(blocked) {
                Ok(()) => self.blocked = blocked,
                Err(e) => {
                    self.fault.get_or_insert(e);
                }
            }
        }
    }

    /// Selects the readiness that wakes the poller.
    fn watch(&mut self, blocked: bool) -> io::Result<()> {
        let readable = self.read_interval.is_none().then_some(Interest::READABLE);
        let writable = blocked.then_some(Interest::WRITABLE);
        let interest = match (readable, writable) {
            (Some(readable), Some(writable)) => Some(readable | writable),
            (readable, writable) => readable.or(writable),
        };
        if interest == self.interest {
            return Ok(());
        }
        match (self.interest, interest) {
            (Some(_), Some(new)) => self.registry.reregister(&mut self.sock, self.token, new)?,
            (None, Some(new)) => self.registry.register(&mut self.sock, self.token, new)?,
            (_, None) => self.registry.deregister(&mut self.sock)?,
        }
        self.interest = interest;
        Ok(())
    }

    fn stage(&mut self, idx: usize, now: u64) {
        for _ in 0..MAX_SEND_PER_SESSION {
            if self.outbox.full() {
                self.flush_pending(now);
            }
            // The interface queue of this peer can be full.
            if self.blocked || self.outbox.full() || self.outbox.holds(idx) {
                break;
            }
            let e = &mut self.slots[idx];
            let s = e.session.as_mut().unwrap();
            let p = self.outbox.slot();
            let Some((path, n)) = s.poll_transmit(now, &mut p.bytes) else {
                break;
            };
            p.len = n;
            p.dst = s.paths_mut().peer_of(path).unwrap_or(e.peer);
            p.owner = idx;
            p.id = e.local_id;
            p.expires = now.saturating_add(s.latency_us().clamp(1, 100_000));
            if PacketType::from_u8(p.bytes[0] >> 3 & 7) != Some(PacketType::PathProbe) {
                e.last_tx_us = now;
            }
            self.outbox.advance();
        }
    }

    /// The earliest actionable deadline across the socket.
    pub fn next_timeout(&self, now: Instant) -> Option<Duration> {
        if self.read_again || self.events.needs_pass() {
            return Some(Duration::ZERO);
        }
        let t = self.now_us(now);
        let due = self.deadlines.first().map(|&(d, _)| d);
        // Writable readiness wakes the poller. Bound the fallback retry rate
        // when an immediately sendable packet is behind a blocked batch.
        let due = if self.blocked {
            due.map(|d| if d <= t { t.saturating_add(1_000) } else { d })
        } else {
            due
        };
        due.into_iter()
            .chain(self.outbox.deadline())
            .chain(self.outbox.has_held().then(|| t + HELD_RETRY_US))
            .chain(self.rx_retry_us)
            .chain(self.read_interval.map(|t| self.read_us + us(t)))
            .min()
            .map(|d| Duration::from_micros(d.saturating_sub(t)))
    }

    pub fn stats(&self, conn_id: u32) -> Option<SessionStats> {
        let e = &self.slots[self.slot_of(conn_id)?];
        let mut stats = e.session.as_ref()?.stats();
        stats.wire_sent = e.sent;
        stats.wire_dropped = e.dropped;
        stats.enqueue_rejected = e.rejected;
        Some(stats)
    }
}
