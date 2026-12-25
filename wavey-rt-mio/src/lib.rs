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
#[cfg(target_os = "linux")]
pub mod uring;

pub use batch::{Ready, WaitStats, Waiter};
/// The engine's receive batch, for the lab programs in `examples/` that
/// drive sessions without an engine. Not a stable interface.
#[doc(hidden)]
pub use batch::RecvBatch;

use mio::net::UdpSocket;
use mio::{Interest, Registry, Token};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{hash_map::RandomState, BTreeSet, HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{
    CommonHeader, HandshakeKind, HandshakePayload, PacketType, COMMON_HDR_LEN,
    HANDSHAKE_PAYLOAD_LEN,
};
use wavey_rt_core::{
    hybrid_encapsulate, DeliveredPacket, FecMode, HybridKeypair, Priority, SendError, Session,
    SessionConfig, SessionStats, MLKEM768_CT_LEN, MLKEM768_EK_LEN,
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
    /// Listener side: the timestamp of the newest retransmitted ClientHello
    /// this turn read for the session; its ServerHello echoes it.
    hs_reply_ts32: u32,
    /// An entry for this slot is in `Engine::hello_replies`.
    hs_reply_due: bool,
    /// Ephemeral caller hybrid X25519 + ML-KEM-768 keypair (dropped once handshake finishes).
    hybrid_kp: Option<Box<HybridKeypair>>,
    /// Cached server `(x25519_pub, mlkem768_ct)` for idempotent ServerHello replies.
    server_pqc: Option<([u8; 32], Box<[u8; MLKEM768_CT_LEN]>)>,
    /// Boxed: a slot is about 200 bytes, so growing or scanning the slot
    /// table does not move or touch 2.8 KB of session state per entry.
    session: Option<Box<Session>>,
    /// When this session wants a turn: `Some(0)` is "on the next pass".
    due: Option<u64>,
    /// The key of this slot's entry in `Engine::deadlines`, if it has one.
    /// It equals `due` for a future deadline; while the slot is due at once
    /// (or being served) it may still hold the previous deadline.
    in_tree: Option<u64>,
    /// An entry for this slot is in `Engine::due_now` (at most one).
    in_now: bool,
    queued: bool,
    sent: u64,
    dropped: u64,
    rejected: u64,
}

impl SlotEntry {
    fn vacant(gen: u16, peer: SocketAddr) -> Self {
        Self {
            gen,
            local_id: 0,
            peer_id: 0,
            peer,
            connected: false,
            is_caller: false,
            last_hs_us: 0,
            hs_sent_ts32: 0,
            hs_reply_ts32: 0,
            hs_reply_due: false,
            hybrid_kp: None,
            server_pqc: None,
            session: None,
            due: None,
            in_tree: None,
            in_now: false,
            queued: false,
            sent: 0,
            dropped: 0,
            rejected: 0,
        }
    }

    /// Prepares a free slot for its next session.
    fn reuse(&mut self, peer: SocketAddr) {
        self.peer = peer;
        self.hybrid_kp = None;
        self.server_pqc = None;
        self.hs_reply_due = false;
        self.sent = 0;
        self.dropped = 0;
        self.rejected = 0;
    }
}

/// Non-blocking single-threaded `wavey-rt` Engine managing a UDP socket and
/// up to tens of thousands of concurrent sessions on one Mio loop.
///
/// `Engine` is `Send` and `Sync` on every platform: it can be built on one
/// thread and moved to its I/O thread, and held in shared state. Everything
/// that does work takes `&mut self`, so sharing one engine between threads
/// means a lock around it; for parallelism use one engine per thread
/// ([`ShardGroup`]).
pub struct Engine {
    epoch: Instant,
    feistel: Feistel30,
    sock: UdpSocket,
    token: Token,
    local_addr: SocketAddr,
    listen_cfg: Option<SessionConfig>,
    single_listener: bool,
    slots: Vec<SlotEntry>,
    free: VecDeque<u32>,
    /// Sessions created with `override_local_id`: their ids do not decode
    /// to a slot, so they are looked up here. Empty in production.
    overrides: HashMap<u32, u32>,
    /// Listener-side sessions by `(peer address, peer conn id)`: finds the
    /// session a retransmitted ClientHello belongs to without a scan.
    hello_index: HashMap<(SocketAddr, u32), HelloSlot>,
    /// Live sessions that are not callers (accepted or `add_session`).
    listener_sessions: usize,
    /// First ClientHellos not yet turned into a session, by caller.
    hello_pending: HashMap<HelloKey, HelloState>,
    /// Arrival order of the `Queued` entries of `hello_pending`.
    hello_fifo: VecDeque<HelloKey>,
    /// Worker results taken from the inbox, not yet installed.
    hello_done: VecDeque<HelloDone>,
    /// Sessions whose caller retransmitted its ClientHello this turn, with
    /// the address to answer: one entry per session, at most
    /// `HELLO_REPLIES_PER_TURN`. Emptied by every `service` call.
    hello_replies: Vec<(u32, SocketAddr)>,
    hello_worker: Option<(HandshakeWorker, Arc<HelloInbox>)>,
    /// The worker's inbox was busy this turn: come straight back.
    hello_poll_again: bool,
    hello_per_turn: u32,
    hello_budget_us: u32,
    hello_queue_cap: usize,
    hello_stats: HelloStats,
    accepted: VecDeque<u32>,
    ready: VecDeque<usize>,
    /// Future deadlines, `(due, slot)`: one entry per slot at most.
    deadlines: BTreeSet<(u64, usize)>,
    /// Slots that asked for a turn on the next pass, in arrival order.
    /// "Run me now" is the common request (a datagram arrived, a unit was
    /// queued), so it costs a flag and a push instead of tree operations.
    due_now: VecDeque<usize>,
    /// Slots in `due_now` whose `due` is still `Some(0)`.
    due_now_live: usize,
    work: VecDeque<usize>,
    outbox: batch::Outbox,
    sender: Box<batch::Sender>,
    registry: Registry,
    blocked: bool,
    read_again: bool,
    /// False once a receive found the socket queue empty; set again when
    /// the poller reports the socket readable (see [`Engine::observe`]).
    rx_ready: bool,
    /// True once the caller reports readiness, so `service` may skip the
    /// receive call while `rx_ready` is false.
    rx_gated: bool,
    turns: u64,
    rx_batch: Option<Box<batch::RecvBatch>>,
    /// First send the kernel refused for good since the last report.
    send_error: Option<io::Error>,
    tuning: SocketTuning,
    /// Membership of a [`ShardGroup`] (several engines on one port).
    shard: Option<Box<ShardLink>>,
    /// The shard mailbox holds more than one pass takes: come straight back.
    shard_again: bool,
}

#[derive(Clone, Copy, Default)]
struct HelloStats {
    accepted: u64,
    deferred: u64,
    offloaded: u64,
    dropped: u64,
    rejected: u64,
    reanswered: u64,
    reply_dropped: u64,
    slice_max: Duration,
    one_max: Duration,
}

/// Value of `Engine::hello_index`: the lowest slot with this key, and how
/// many live sessions share the key (more than one only for static
/// pairings that reuse a peer address and peer id).
#[derive(Clone, Copy)]
struct HelloSlot {
    slot: u32,
    count: u32,
}

/// Identity of a caller's handshake: its source address and the conn id it
/// chose for itself. Retransmitted hellos carry the same pair.
type HelloKey = (SocketAddr, u32);

/// A validated first ClientHello waiting for its share of the budget.
struct ParkedHello {
    latency_us: u32,
    echo_ts32: u32,
    client_x: [u8; 32],
    /// The caller's ML-KEM-768 key; `None` for a pre-shared-key hello.
    ek: Option<Box<[u8; MLKEM768_EK_LEN]>>,
}

enum HelloState {
    /// Waiting in `hello_fifo` for this thread.
    Queued(ParkedHello),
    /// With the worker thread since `since_us`; the reply echoes the newest
    /// timestamp seen.
    InFlight {
        latency_us: u32,
        echo_ts32: u32,
        since_us: u64,
    },
}

/// Server half of the hybrid key exchange, as the worker returns it.
type Encapsulated = ([u8; 32], Box<[u8; MLKEM768_CT_LEN]>, wavey_rt_core::SessionCrypto);

struct HelloJob {
    key: HelloKey,
    client_x: [u8; 32],
    ek: Box<[u8; MLKEM768_EK_LEN]>,
    reply: Arc<HelloInbox>,
}

struct HelloDone {
    key: HelloKey,
    /// `None`: the caller's key material was rejected.
    result: Option<Encapsulated>,
}

/// Where the worker leaves results for one engine. The key material in a
/// queued result is zeroized when it is dropped (`SessionCrypto`'s `Drop`),
/// used or not.
struct HelloInbox {
    done: Mutex<Vec<HelloDone>>,
    /// Set by the worker after a push; the engine checks it once per turn
    /// and takes the lock only when it is set.
    ready: AtomicBool,
    waker: Arc<mio::Waker>,
}

/// A pool of threads that run the post-quantum key exchange of incoming
/// ClientHellos (X25519 and ML-KEM-768 encapsulation), so a listener's I/O
/// thread only validates, queues and later installs the session.
///
/// One worker can serve any number of engines: clone it and attach it with
/// [`Engine::set_handshake_worker`]. The threads exit when the last clone
/// and the last attached engine are gone.
#[derive(Clone)]
pub struct HandshakeWorker {
    jobs: SyncSender<HelloJob>,
}

impl std::fmt::Debug for HandshakeWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HandshakeWorker")
    }
}

impl HandshakeWorker {
    /// Starts `threads` worker threads (at least one) behind a bounded
    /// queue of `queue` jobs. An engine never blocks on that queue: when it
    /// is full the hello is handled on the I/O thread under the budget.
    pub fn spawn(threads: usize, queue: usize) -> io::Result<Self> {
        let (jobs, rx) = sync_channel::<HelloJob>(queue.max(1));
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..threads.max(1) {
            let rx = Arc::clone(&rx);
            std::thread::Builder::new()
                .name(format!("wavey-rt-hs-{i}"))
                .spawn(move || Self::run(&rx))?;
        }
        Ok(Self { jobs })
    }

    fn run(rx: &Mutex<Receiver<HelloJob>>) {
        loop {
            // The lock is held only while waiting for the next job.
            let job = match rx.lock() {
                Ok(guard) => guard.recv(),
                Err(_) => return,
            };
            let Ok(job) = job else {
                return;
            };
            let result = hybrid_encapsulate(&job.client_x, &job.ek, None)
                .map(|(srv_x, ct, crypto)| (srv_x, Box::new(ct), crypto));
            if let Ok(mut done) = job.reply.done.lock() {
                done.push(HelloDone {
                    key: job.key,
                    result,
                });
            }
            // One wake per batch of results, not one per result.
            if !job.reply.ready.swap(true, Ordering::AcqRel) {
                let _ = job.reply.waker.wake();
            }
        }
    }
}

/// Most datagrams in one [`ForwardBatch`].
const FORWARD_BATCH: usize = 64;
/// Batches a shard's mailbox holds before further ones are dropped.
const FORWARD_QUEUE: usize = 256;

/// Datagrams one shard read from the shared port for another shard.
struct ForwardBatch {
    data: Vec<u8>,
    /// Source address, offset into `data`, length.
    items: Vec<(SocketAddr, u32, u16)>,
}

impl ForwardBatch {
    const fn new() -> Self {
        Self {
            data: Vec::new(),
            items: Vec::new(),
        }
    }
}

struct ShardMailbox {
    tx: SyncSender<ForwardBatch>,
    /// Set by a sender after it queued a batch; the first to set it fires
    /// the waker. Cleared by the owner before it empties the queue.
    pending: AtomicBool,
    /// The owner's poll waker, known once its engine was built.
    waker: OnceLock<Arc<mio::Waker>>,
}

/// What [`ShardGroup::bind`] prepared for a shard no engine has taken yet.
struct ShardSeat {
    socket: Socket,
    tuning: SocketTuning,
    inbox: Receiver<ForwardBatch>,
}

/// States of [`ShardShared::gro`], in its lowest two bits; the rest counts
/// the changes, so that each state in time is a value of its own.
///
/// Nothing is settled: each engine receives as its configuration says.
const GRO_OPEN: u32 = 0;
/// One shard sees datagrams the kernel can make trains of. All sockets take
/// part: the one the kernel asks whether it may build a train is picked by
/// the sender's address, not by the connection id that steers the datagrams.
const GRO_ON: u32 = 1;
/// Too much of the trains was for other shards. Open again after
/// [`GRO_RETRY_US`].
const GRO_OFF: u32 = 2;
const GRO_STATE: u32 = 3;

/// The group stops taking trains when more than one in this many of the
/// datagrams that came in trains had to be forwarded to another shard. A
/// train saves over 1,000 instructions per datagram, so that much forwarding
/// costs little; but a forwarded datagram waits for a second thread to wake
/// up, and that must stay the exception.
const GRO_STRAY_SHARE: u64 = 16;
/// Datagrams in trains, of all shards together, per such verdict.
const GRO_WINDOW: u64 = 4_096;
/// Datagrams in trains after which a shard adds its counts to the group's.
const GRO_REPORT: u64 = 256;
/// How long the group then does without trains (as long as a refusal of GSO
/// is remembered). The way back costs one more window at worst.
const GRO_RETRY_US: u64 = 60_000_000;

struct ShardShared {
    local_addr: SocketAddr,
    /// The kernel steers (Linux); otherwise every datagram reaches
    /// whichever socket the OS picks and the engines forward.
    kernel: bool,
    /// What the group decided about `UDP_GRO`: [`GRO_OPEN`], [`GRO_ON`] or
    /// [`GRO_OFF`]. Every engine follows ([`Engine::follow_gro`]).
    gro: AtomicU32,
    /// Since the last verdict: datagrams that came in trains, and in the
    /// upper half those of them that were for another shard than the one
    /// that read them.
    trains: AtomicU64,
    config: EngineConfig,
    mailboxes: Box<[ShardMailbox]>,
    seats: Mutex<Vec<Option<ShardSeat>>>,
}

/// N engines on one UDP port, one per thread.
///
/// Every engine of the group only hands out connection ids with
/// `id % count == its index` ([`ShardGroup::shard_of`]), and a datagram's
/// connection id names its receiver, so the owner of any datagram follows
/// from its bytes 4..8. A ClientHello has no receiver id yet (the field is
/// 0): it goes to shard `caller's id % count`, which spreads new sessions
/// over the shards (also many sessions from one address) and keeps a
/// caller's retransmits on one engine.
///
/// * On Linux the kernel does the steering: [`bind`](Self::bind) attaches a
///   five-instruction classic-BPF program to the `SO_REUSEPORT` group
///   (`SO_ATTACH_REUSEPORT_CBPF`, no privilege needed).
/// * Everywhere else, and for a datagram that still lands on the wrong
///   socket (the attach failed, a socket of the group was closed, or a GSO
///   train reached this host uncut with another session's datagram first),
///   the engine that read it forwards it to its owner through a bounded
///   queue and wakes the owner's poll. Check
///   [`kernel_steering`](Self::kernel_steering) and
///   [`EngineStats::shard_forwarded`].
///
/// ```no_run
/// # use std::sync::Arc;
/// # use wavey_rt_mio::{EngineConfig, ShardGroup, Waiter};
/// # use mio::{Poll, Token, Waker};
/// # fn main() -> std::io::Result<()> {
/// let group = ShardGroup::bind("0.0.0.0:7000".parse().unwrap(), 4, &EngineConfig::default())?;
/// for index in 0..group.count() {
///     let group = group.clone();
///     std::thread::spawn(move || -> std::io::Result<()> {
///         let mut poll = Poll::new()?;
///         let waker = Arc::new(Waker::new(poll.registry(), Token(1))?);
///         let mut engine = group.engine(index, poll.registry(), Token(0), waker)?;
///         let mut waiter = Waiter::new(64);
///         loop {
///             let now = std::time::Instant::now();
///             waiter.wait(&mut poll, engine.next_timeout(now))?;
///             engine.observe(&waiter);
///             // An error is reported after the whole pass has run (a
///             // session's destination was refused, a receive error): the
///             // shard carries on.
///             if let Err(e) = engine.service(std::time::Instant::now()) {
///                 eprintln!("shard {index}: {e}");
///             }
///         }
///     });
/// }
/// # Ok(()) }
/// ```
///
/// All shards are meant to live as long as the group: the sockets are bound
/// (and on Linux numbered) by `bind`, so the order in which threads call
/// [`engine`](Self::engine) does not matter. Give every shard the same
/// listen configuration, since any of them may receive a ClientHello.
#[derive(Clone)]
pub struct ShardGroup(Arc<ShardShared>);

impl std::fmt::Debug for ShardGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardGroup")
            .field("local_addr", &self.0.local_addr)
            .field("count", &self.0.mailboxes.len())
            .field("kernel_steering", &self.0.kernel)
            .finish()
    }
}

/// Most shards in one [`ShardGroup`]. Each shard owns one id in `count`
/// of the 30-bit id space, which leaves a session slot about
/// `1023 / count` generations (16 at this limit) before an id can recur.
pub const MAX_SHARDS: usize = 64;

impl ShardGroup {
    /// Binds `count` sockets (1..=[`MAX_SHARDS`]) to `addr` with
    /// `SO_REUSEPORT` and sets up steering. Port 0 picks one free port for
    /// the whole group. `config` applies to every engine of the group.
    pub fn bind(addr: SocketAddr, count: usize, config: &EngineConfig) -> io::Result<Self> {
        if count == 0 || count > MAX_SHARDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shard count must be 1..=64",
            ));
        }
        if count > 1 && !cfg!(unix) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "several engines on one port need SO_REUSEPORT",
            ));
        }
        let mut config = config.clone();
        config.reuse_port = true;
        let mut local_addr = addr;
        let mut seats = Vec::with_capacity(count);
        let mut mailboxes = Vec::with_capacity(count);
        for _ in 0..count {
            // Bind order is the kernel's socket numbering.
            let (socket, tuning) = open_socket(local_addr, true, &config)?;
            if let Some(bound) = socket.local_addr()?.as_socket() {
                local_addr = bound;
            }
            let (tx, inbox) = sync_channel(FORWARD_QUEUE);
            seats.push(Some(ShardSeat {
                socket,
                tuning,
                inbox,
            }));
            mailboxes.push(ShardMailbox {
                tx,
                pending: AtomicBool::new(false),
                waker: OnceLock::new(),
            });
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let kernel = {
            use std::os::fd::AsRawFd;
            let fd = seats[0].as_ref().map(|s| s.socket.as_raw_fd()).unwrap_or(-1);
            // One socket gets everything anyway (and may not have a steering
            // group yet: a second socket on the port creates it).
            config.shard_kernel_steering
                && (count == 1
                    || batch::attach_conn_id_steering(fd, count as u32, HELLO_KEY_OFFSET as u32)
                        .is_ok())
        };
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let kernel = false;
        Ok(Self(Arc::new(ShardShared {
            local_addr,
            kernel,
            gro: AtomicU32::new(GRO_OPEN),
            trains: AtomicU64::new(0),
            config,
            mailboxes: mailboxes.into_boxed_slice(),
            seats: Mutex::new(seats),
        })))
    }

    /// Number of shards.
    pub fn count(&self) -> usize {
        self.0.mailboxes.len()
    }

    /// The address all shards are bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.0.local_addr
    }

    /// True when the kernel delivers each datagram to its owner; false when
    /// the engines forward among themselves.
    pub fn kernel_steering(&self) -> bool {
        self.0.kernel
    }

    /// The shard that owns connection id `conn_id` (nonzero).
    pub fn shard_of(&self, conn_id: u32) -> usize {
        conn_id as usize % self.count()
    }

    /// Builds the engine of shard `index` (once per index) on the calling
    /// thread's poll. `waker` must wake that poll: other shards fire it
    /// after forwarding datagrams to this one.
    pub fn engine(
        &self,
        index: usize,
        registry: &Registry,
        token: Token,
        waker: Arc<mio::Waker>,
    ) -> io::Result<Engine> {
        let seat = self
            .0
            .seats
            .lock()
            .ok()
            .and_then(|mut seats| seats.get_mut(index).and_then(Option::take))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "no such shard, or its engine was already built",
                )
            })?;
        let count = self.count();
        let _ = self.0.mailboxes[index].waker.set(waker);
        let link = Box::new(ShardLink {
            group: Arc::clone(&self.0),
            index: index as u32,
            count: count as u32,
            inbox: Mutex::new(seat.inbox),
            out: (0..count).map(|_| ForwardBatch::new()).collect(),
            dirty: false,
            forwarded: 0,
            received: 0,
            dropped: 0,
            strays: 0,
            gro: GRO_OPEN,
            gro_retry_at: 0,
            train_dgrams: 0,
            train_strays: 0,
        });
        Engine::from_socket(
            registry,
            token,
            seat.socket,
            seat.tuning,
            &self.0.config,
            Some(link),
        )
    }
}

/// An engine's membership of a [`ShardGroup`].
struct ShardLink {
    group: Arc<ShardShared>,
    index: u32,
    count: u32,
    /// Only this engine reads it; the lock makes the engine `Sync`.
    inbox: Mutex<Receiver<ForwardBatch>>,
    /// Datagrams for the other shards, gathered during one receive pass.
    out: Vec<ForwardBatch>,
    dirty: bool,
    forwarded: u64,
    received: u64,
    dropped: u64,
    /// Datagrams of existing sessions among those read for other shards.
    strays: u64,
    /// The group's decision ([`ShardShared::gro`]) this shard's socket is in
    /// line with, and when it opens again if that is [`GRO_OFF`] (on the
    /// engine's clock).
    gro: u32,
    gro_retry_at: u64,
    /// Not yet added to [`ShardShared::trains`].
    train_dgrams: u64,
    train_strays: u64,
}

impl ShardLink {
    /// Adds what this shard counted to the group's count when it is worth
    /// it, and gives the verdict when the group's window is full: if the
    /// kernel steers datagrams and still more than a few were for other
    /// shards, it builds trains across shards. Then the whole group stops
    /// taking trains for a while. (Hellos are not counted among the strays,
    /// or a burst of joins would end it for everybody.)
    fn weigh_trains(&mut self) {
        if self.train_dgrams < GRO_REPORT || !self.group.kernel {
            return;
        }
        let mine = self.train_strays << 32 | self.train_dgrams;
        self.train_dgrams = 0;
        self.train_strays = 0;
        let trains = &self.group.trains;
        let all = trains.fetch_add(mine, Ordering::Relaxed) + mine;
        let (strays, dgrams) = (all >> 32, all & u64::from(u32::MAX));
        // Whoever added last gives the verdict.
        if dgrams >= GRO_WINDOW
            && trains
                .compare_exchange(all, 0, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            && strays * GRO_STRAY_SHARE > dgrams
            && self.gro & GRO_STATE == GRO_ON
        {
            self.decide_gro(self.gro, GRO_OFF);
        }
    }

    /// Settles `UDP_GRO` for the group, unless somebody else was first to
    /// change what was in force (`now`), and wakes every engine if it has
    /// to follow at once: an idle shard's socket counts too.
    fn decide_gro(&self, now: u32, state: u32) {
        let next = (now | GRO_STATE).wrapping_add(1) | state;
        if self
            .group
            .gro
            .compare_exchange(now, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
            || state == GRO_OPEN
        {
            return;
        }
        // What was counted before says nothing about what comes now.
        self.group.trains.store(0, Ordering::Relaxed);
        for mailbox in &self.group.mailboxes {
            if let Some(waker) = mailbox.waker.get() {
                let _ = waker.wake();
            }
        }
    }

    /// The shard a datagram must go to, when it is not this one: the
    /// rule of [`batch::attach_conn_id_steering`].
    #[inline]
    fn route(&self, data: &[u8]) -> Option<usize> {
        let word = |at: usize| {
            data.get(at..at + 4)
                .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        };
        let key = match word(4)? {
            0 => word(HELLO_KEY_OFFSET)?,
            id => id,
        };
        let owner = key % self.count;
        (owner != self.index).then_some(owner as usize)
    }

    fn forward(&mut self, to: usize, from: SocketAddr, data: &[u8]) {
        self.strays += u64::from(data.get(4..8) != Some(&[0; 4]));
        let b = &mut self.out[to];
        b.items.push((from, b.data.len() as u32, data.len() as u16));
        b.data.extend_from_slice(data);
        self.dirty = true;
        if b.items.len() >= FORWARD_BATCH {
            self.post(to);
        }
    }

    fn post(&mut self, to: usize) {
        let batch = std::mem::replace(&mut self.out[to], ForwardBatch::new());
        let n = batch.items.len() as u64;
        let mailbox = &self.group.mailboxes[to];
        match mailbox.tx.try_send(batch) {
            Ok(()) => {
                self.forwarded += n;
                if !mailbox.pending.swap(true, Ordering::AcqRel) {
                    if let Some(waker) = mailbox.waker.get() {
                        let _ = waker.wake();
                    }
                }
            }
            // The owner is not keeping up (or is gone): shed, like a full
            // socket buffer would.
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => self.dropped += n,
        }
    }

    /// Hands over everything gathered in this receive pass.
    fn post_all(&mut self) {
        self.dirty = false;
        for to in 0..self.out.len() {
            if !self.out[to].items.is_empty() {
                self.post(to);
            }
        }
    }
}

/// Where a ClientHello carries its sender's connection id: the key a
/// shard group steers it by (its own connection id field is 0).
const HELLO_KEY_OFFSET: usize = COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN - 4;

/// A local connection id that belongs to another shard of the group
/// (see [`Engine::try_add_session`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShardMismatch {
    pub conn_id: u32,
    /// The shard that would receive this id's datagrams.
    pub owner: usize,
}

impl std::fmt::Display for ShardMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "connection id {:#x} belongs to shard {}",
            self.conn_id, self.owner
        )
    }
}

impl std::error::Error for ShardMismatch {}

/// The socket options an engine ended up with, as the OS reports them
/// after bind (see [`Engine::socket_tuning`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SocketTuning {
    /// Receive buffer the OS granted, in usable bytes (`SO_RCVBUF` read
    /// back; halved on Linux, which reports twice the usable size).
    pub recv_buffer: usize,
    /// Send buffer the OS granted, likewise.
    pub send_buffer: usize,
    /// What the engine asked for ([`DEFAULT_UDP_BUF_BYTES`]). On Linux the
    /// receive grant is capped by `net.core.rmem_max` unless the process
    /// has `CAP_NET_ADMIN`; the send grant is capped by `wmem_max` unless
    /// it also set [`EngineConfig::force_send_buffer`].
    pub requested_buffer: usize,
    /// `SO_BUSY_POLL` in microseconds (0: off or not supported).
    pub busy_poll_us: u32,
    /// The IP TOS / IPv6 traffic-class byte in force, if it can be read.
    pub tos: Option<u8>,
}

impl SocketTuning {
    /// True when the receive buffer is under a quarter of the request: at
    /// media bitrates a stall of a few milliseconds then overflows it (on
    /// Linux raise `net.core.rmem_max`).
    pub fn recv_buffer_is_small(&self) -> bool {
        self.recv_buffer < self.requested_buffer / 4
    }
}

/// A bound, non-blocking UDP socket with the engine's buffer sizes and the
/// opt-in options of `config`.
fn open_socket(
    bind_addr: SocketAddr,
    reuse_port: bool,
    config: &EngineConfig,
) -> io::Result<(Socket, SocketTuning)> {
    let domain = if bind_addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let s2 = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    s2.set_nonblocking(true)?;
    let share_port = || {
        #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
        if reuse_port {
            let _ = s2.set_reuse_port(true);
        }
    };
    // With the option on, Linux may answer a bind to port 0 with a port that
    // another sharing socket of the same user holds, and split its datagrams
    // between the two. So a free port is asked for without it.
    if bind_addr.port() != 0 {
        share_port();
    }
    // With CAP_NET_ADMIN, Linux grants the full receive size whatever
    // rmem_max says (and the send size past wmem_max, only if the
    // configuration asks for it); otherwise the ladder below applies.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let (rcv_forced, snd_forced) = {
        use std::os::fd::AsRawFd;
        batch::force_buffer_sizes(
            s2.as_raw_fd(),
            DEFAULT_UDP_BUF_BYTES,
            config.force_send_buffer,
        )
    };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let (rcv_forced, snd_forced) = (false, false);
    // Step down from `DEFAULT_UDP_BUF_BYTES` (32 MiB) so macOS/BSD (where
    // `setsockopt` fails with ENOBUFS above `kern.ipc.maxsockbuf` instead of
    // clamping, leaving SO_SNDBUF at 9 KiB and SO_RCVBUF at 768 KiB!) and
    // unprivileged Linux always obtain the largest buffer the kernel permits.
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
    if !rcv_forced {
        for sz in BUF_LADDER {
            if s2.set_recv_buffer_size(sz).is_ok() {
                break;
            }
        }
    }
    if !snd_forced {
        for sz in BUF_LADDER {
            if s2.set_send_buffer_size(sz).is_ok() {
                break;
            }
        }
    }
    // Opt-in options: best effort, the readback below says what took.
    if let Some(tos) = config.tos {
        if bind_addr.is_ipv4() {
            let _ = s2.set_tos_v4(u32::from(tos));
        } else {
            #[cfg(unix)]
            let _ = s2.set_tclass_v6(u32::from(tos));
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if config.busy_poll_us != 0 {
        use std::os::fd::AsRawFd;
        let _ = batch::set_busy_poll(s2.as_raw_fd(), config.busy_poll_us);
    }
    s2.bind(&bind_addr.into())?;
    if bind_addr.port() == 0 {
        share_port();
    }

    // Linux reports twice the usable size (the other half is bookkeeping).
    let usable = |reported: io::Result<usize>| {
        let bytes = reported.unwrap_or(0);
        if cfg!(any(target_os = "linux", target_os = "android")) {
            bytes / 2
        } else {
            bytes
        }
    };
    let tos = if bind_addr.is_ipv4() {
        s2.tos_v4().ok()
    } else {
        #[cfg(unix)]
        let class = s2.tclass_v6().ok();
        #[cfg(not(unix))]
        let class = None;
        class
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let busy_poll_us = {
        use std::os::fd::AsRawFd;
        batch::busy_poll(s2.as_raw_fd())
    };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let busy_poll_us = 0;
    let tuning = SocketTuning {
        recv_buffer: usable(s2.recv_buffer_size()),
        send_buffer: usable(s2.send_buffer_size()),
        requested_buffer: DEFAULT_UDP_BUF_BYTES,
        busy_poll_us,
        tos: tos.map(|t| t as u8),
    };
    Ok((s2, tuning))
}

/// A hello the worker has held this long is taken back by the I/O thread
/// when its caller retries (the pool is gone or far behind).
const HELLO_WORKER_PATIENCE_US: u64 = 1_000_000;

/// Most sessions whose retransmitted ClientHello one `service` call
/// answers: one outbox, so one batched send. Each answer is a copy of the
/// session's cached ServerHello (no key exchange); a caller left out is
/// answered when it retries 50 ms later.
const HELLO_REPLIES_PER_TURN: usize = batch::BATCH;

/// The same auto traits on every target (see `batch` for the socket types).
const _: fn() = || {
    fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<Engine>();
    send_and_sync::<HandshakeWorker>();
    send_and_sync::<ShardGroup>();
};

use batch::NO_OWNER;
/// How long a queued handshake datagram may wait for a blocked socket.
const HELLO_EXPIRY_US: u64 = 100_000;
const _: () = assert!(HELLO_LEN + MLKEM768_EK_LEN <= MAX_DATAGRAM_LEN);
const _: () = assert!(HELLO_LEN + MLKEM768_CT_LEN <= MAX_DATAGRAM_LEN);

/// When an [`Engine`] sets `UDP_GRO` on its socket ([`EngineConfig::gro`]).
///
/// What the option costs, measured on Linux 7.3 (for traffic through a
/// network device; loopback traffic does not pay):
///
/// * For each datagram that stays alone, 300 to 700 instructions in the
///   kernel's network layer.
/// * About 200 of them are a socket lookup that the kernel makes for every
///   UDP datagram that reaches the host while any of its sockets has had the
///   option on, whichever socket the datagram is for. They stay when the
///   option is turned off again, until that socket is closed.
/// * The first such socket on a host makes the kernel rewrite some of its
///   code on every CPU, 0.16 ms on a machine with 64 cores. Closing the last
///   one does the same, so that dropping the engine takes that much longer:
///   better not on a thread that serves other engines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UdpGro {
    /// Never.
    Off,
    /// Once datagrams arrive that the kernel can make trains of: runs of one
    /// length from one sender, as media arrives. A socket that hears many
    /// small senders keeps it off.
    ///
    /// The engine's thread does not wait for the switch: another thread,
    /// started when the engine is bound (one for all engines of a process,
    /// asleep until then, gone with the last of them), prepares the memory
    /// and makes the system call.
    #[default]
    Auto,
    /// From the start: set, and waited for, when the engine is bound.
    On,
}

/// Socket and datapath options for [`Engine::bind_with`].
///
/// Build one with `EngineConfig::default()` and change the fields you need;
/// new options are added here without breaking callers.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct EngineConfig {
    /// Bind with `SO_REUSEPORT` so several engines can share one address.
    pub reuse_port: bool,
    /// Send runs of equal-size datagrams to one peer as UDP GSO trains
    /// (Linux 4.18+, one `UDP_SEGMENT` control message per train, no socket
    /// option changes). Ignored where the kernel lacks it. A host whose
    /// path refuses a train but takes the same datagrams singly gets plain
    /// datagrams for the next minute, then a train is tried again; more
    /// than eight such hosts at a time turn trains off for the whole
    /// socket for that minute. A destination that fails for a plain
    /// datagram as well is not counted against GSO.
    pub gso: bool,
    /// Whether to take trains from the kernel whole (`UDP_GRO`, Linux 5.0+):
    /// datagrams of one sender that a GSO send or the network card's receive
    /// path put together cross into the engine in one copy and are taken
    /// apart here. Every datagram is then handled as if it had come alone,
    /// and the limits on what one pass reads still count datagrams. Ignored
    /// where the kernel lacks it. See [`UdpGro`].
    ///
    /// In a [`ShardGroup`] one shard that turns it on turns it on for all.
    /// Where the kernel steers the group's datagrams, trains it builds from
    /// datagrams for different shards (one peer socket with sessions on
    /// several of them, through a network card) arrive at one shard and
    /// take the detour through its forwarding. When that is the case for
    /// more than one in 16 of the datagrams that arrive in trains (counted
    /// over 4,096 of them, all shards together), the whole group does
    /// without GRO for a minute and then tries again.
    pub gro: UdpGro,
    /// Most new sessions a listener sets up per [`Engine::service`] call.
    /// Further ClientHellos wait in a bounded queue and are taken up on the
    /// following turns, after that turn's media. Default 8; `u32::MAX`
    /// removes the limit.
    ///
    /// While hellos wait, [`Engine::next_timeout`] returns zero: the loop
    /// must come straight back. A loop that calls `service` on a fixed tick
    /// instead sets up only one turn's share of sessions per tick (with
    /// the default time budget that is one or two where a post-quantum
    /// handshake costs over 125 microseconds).
    pub handshakes_per_turn: u32,
    /// Time limit (microseconds) for handshake work in one `service` call,
    /// checked between handshakes: a turn starts no new handshake once this
    /// much has been spent, so established sessions wait at most this long
    /// plus one handshake. Default 250; `u32::MAX` removes the limit.
    pub handshake_budget_us: u32,
    /// Most ClientHellos waiting (queued or with the handshake worker) at
    /// once. A hello that arrives when the queue is full is dropped and the
    /// caller's 50 ms retry takes its place later. Default 1,024 (about
    /// 1.3 KB each while queued).
    pub handshake_queue: usize,
    /// For a [`ShardGroup`] on Linux: let the kernel steer datagrams to the
    /// owning engine (`SO_ATTACH_REUSEPORT_CBPF`). Default true; false
    /// keeps the engines' own forwarding only (for tests and comparison).
    pub shard_kernel_steering: bool,
    /// With `CAP_NET_ADMIN` on Linux, raise the send buffer past
    /// `net.core.wmem_max` to [`DEFAULT_UDP_BUF_BYTES`] as well
    /// (`SO_SNDBUFFORCE`). Default false: the send buffer then stays within
    /// `wmem_max`, the operator's limit. A send buffer of tens of megabytes
    /// almost never reports "would block", so on a slow or shaped egress
    /// the kernel queues media that is already late instead of pushing back
    /// on the engine (which sheds what has waited its latency budget, 100
    /// ms at most). Measured with `examples/egress_backlog_probe.rs`, 20
    /// Mbit/s offered to a 10 Mbit/s shaper for 4 s: the oldest delivered
    /// unit was 3.8 to 4.0 s old without this option and 4.6 to 5.4 s old
    /// with it, and with it the engine shed nothing. The receive buffer is
    /// always raised where allowed: its job is to absorb bursts while the
    /// loop is busy.
    pub force_send_buffer: bool,
    /// Experimental; default 0 (off). Sets Linux `SO_BUSY_POLL` on the
    /// engine's socket to this many microseconds (older kernels want
    /// `CAP_NET_ADMIN` for that). Its effect has not been measured: it
    /// needs a network card with NAPI busy polling, which loopback is not.
    ///
    /// On its own it does little in this loop. The engine only issues
    /// non-blocking receive calls, and such a call polls the device queue
    /// once, not for this long; with readiness gating
    /// ([`Engine::observe`]) it is issued only after the poller has
    /// reported data anyway. What shortens the wake-up is busy polling
    /// inside the wait, and that is switched on by the
    /// `net.core.busy_poll` sysctl (or the per-epoll parameters of Linux
    /// 6.9+), not by this option. `SO_PREFER_BUSY_POLL` (interrupt
    /// deferral) is not set. Use on a dedicated core only.
    pub busy_poll_us: u32,
    /// IP TOS / IPv6 traffic-class byte for everything the socket sends
    /// (the DSCP is its upper six bits, e.g. `0xB8` for EF). Default
    /// `None`: left as the OS sets it.
    pub tos: Option<u8>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            reuse_port: false,
            gso: true,
            gro: UdpGro::Auto,
            handshakes_per_turn: 8,
            handshake_budget_us: 250,
            handshake_queue: 1_024,
            shard_kernel_steering: true,
            force_send_buffer: false,
            busy_poll_us: 0,
            tos: None,
        }
    }
}

/// Cumulative I/O counters of one [`Engine`] (see [`Engine::io_stats`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EngineStats {
    /// Calls to [`Engine::service`] (loop turns).
    pub turns: u64,
    /// Receive system calls (`recvmmsg` on Linux, `recvfrom` elsewhere).
    pub recv_syscalls: u64,
    /// Of those, calls that found nothing to read.
    pub recv_empty: u64,
    /// Datagrams read from the socket.
    pub recv_packets: u64,
    /// Send system calls (`sendmmsg` on Linux, `sendto` elsewhere).
    pub send_syscalls: u64,
    /// Datagrams handed to the kernel by those calls.
    pub send_packets: u64,
    /// Messages sent as a GSO train of two or more datagrams.
    pub gso_trains: u64,
    /// Datagrams that left inside a GSO train.
    pub gso_segments: u64,
    /// Trains the kernel refused for a destination that then took the same
    /// datagrams singly (each was resent that way in the same send).
    pub gso_rejects: u64,
    /// True while the engine builds GSO trains: false where the kernel
    /// lacks them, when turned off, and for a minute after more hosts
    /// refused trains than the engine tracks one by one.
    pub gso_active: bool,
    /// Trains of two or more datagrams the kernel delivered whole.
    pub gro_trains: u64,
    /// Datagrams that arrived in them (`recv_packets` counts these too).
    pub gro_segments: u64,
    /// True while the kernel may deliver trains (see [`EngineConfig::gro`]).
    pub gro_active: bool,
    /// Listener sessions created from a ClientHello.
    pub hello_accepted: u64,
    /// `service` calls that ended with handshake work left for the next
    /// turn because the per-turn budget was spent.
    pub hello_deferred: u64,
    /// ClientHellos handed to the handshake worker thread.
    pub hello_offloaded: u64,
    /// ClientHellos dropped because the waiting queue was full.
    pub hello_dropped: u64,
    /// ClientHellos whose key material was rejected.
    pub hello_rejected: u64,
    /// ClientHellos waiting right now (queued or with the worker).
    pub hello_pending: u64,
    /// ServerHellos sent again for a retransmitted ClientHello of a session
    /// that already exists (one per session and turn, however many copies
    /// of the hello that turn read).
    pub hello_reanswered: u64,
    /// Such retransmitted ClientHellos left unanswered because the turn had
    /// already answered 64 sessions; the caller's next retry is answered.
    pub hello_reply_dropped: u64,
    /// Longest handshake phase of one `service` call, in microseconds of
    /// wall clock (key exchanges and session set-up; time the thread was
    /// descheduled counts). At most [`EngineConfig::handshake_budget_us`]
    /// plus one handshake, that is `hello_one_max_us`.
    pub hello_slice_max_us: u64,
    /// Longest single handshake within such a phase (same clock).
    pub hello_one_max_us: u64,
    /// Datagrams this engine read for another shard of its [`ShardGroup`]
    /// and handed over (while the kernel steers correctly, only the few that
    /// arrive in a train with another shard's: see [`EngineConfig::gro`]).
    pub shard_forwarded: u64,
    /// Datagrams other shards handed to this engine.
    pub shard_received: u64,
    /// Datagrams for another shard dropped because its queue was full.
    pub shard_dropped: u64,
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

fn matches_hello(cfg: &SessionConfig, body: &HandshakePayload, bytes: &[u8]) -> bool {
    if body.max_payload as usize
        != cfg
            .max_payload
            .clamp(1, wavey_rt_core::fec::MAX_PAYLOAD_LEN)
        || body.fec_enabled != (cfg.fec_mode != FecMode::Off)
        || body.encrypted != cfg.crypto.is_some()
        || body.pubkey[0] != cfg.delivery_mode.wire_tag()
    {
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

fn server_hello_pqc(
    cfg: &SessionConfig,
    echo_ts32: u32,
    srv_x: &[u8; 32],
    ct: &[u8; MLKEM768_CT_LEN],
) -> [u8; HELLO_LEN + MLKEM768_CT_LEN] {
    let total_payload = HANDSHAKE_PAYLOAD_LEN + MLKEM768_CT_LEN;
    let hdr = CommonHeader {
        pkt_type: PacketType::Handshake,
        flags: HandshakeKind::ServerHello as u8,
        path_id: 0,
        payload_len: total_payload as u16,
        conn_id: cfg.peer_conn_id,
        seq: 0,
        timestamp_us: echo_ts32,
    };
    let mut cookie = [0u8; 32];
    cookie[0] = cfg.delivery_mode.wire_tag();
    let body = HandshakePayload {
        pubkey: *srv_x,
        cookie,
        latency_us: cfg.latency_us.min(u32::MAX as u64) as u32,
        max_payload: cfg
            .max_payload
            .clamp(1, wavey_rt_core::fec::MAX_PAYLOAD_LEN) as u16,
        fec_enabled: cfg.fec_mode != FecMode::Off,
        encrypted: true,
        peer_conn_id: cfg.local_conn_id,
    };
    let mut buf = [0u8; HELLO_LEN + MLKEM768_CT_LEN];
    hdr.encode(&mut buf);
    body.encode(&mut buf[COMMON_HDR_LEN..]);
    buf[HELLO_LEN..].copy_from_slice(ct);
    buf
}

/// What a `service` pass returns: its receive error if there was one,
/// otherwise the first send the kernel refused. A send error that loses to
/// a receive error stays in place and is returned by the next pass.
fn pass_result(failed: Option<io::Error>, send_error: &mut Option<io::Error>) -> io::Result<()> {
    match failed {
        Some(e) => Err(e),
        None => send_error.take().map_or(Ok(()), Err),
    }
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
        Self::bind_with(
            registry,
            token,
            bind_addr,
            &EngineConfig {
                reuse_port,
                ..EngineConfig::default()
            },
        )
    }

    /// [`bind`](Self::bind) with explicit [`EngineConfig`] options.
    pub fn bind_with(
        registry: &Registry,
        token: Token,
        bind_addr: SocketAddr,
        config: &EngineConfig,
    ) -> io::Result<Self> {
        let (s2, tuning) = open_socket(bind_addr, config.reuse_port, config)?;
        Self::from_socket(registry, token, s2, tuning, config, None)
    }

    fn from_socket(
        registry: &Registry,
        token: Token,
        s2: Socket,
        tuning: SocketTuning,
        config: &EngineConfig,
        shard: Option<Box<ShardLink>>,
    ) -> io::Result<Self> {
        let std_sock: std::net::UdpSocket = s2.into();
        let local_addr = std_sock.local_addr()?;
        let mut sock = UdpSocket::from_std(std_sock);
        registry.register(&mut sock, token, Interest::READABLE)?;
        #[cfg_attr(
            not(any(target_os = "linux", target_os = "android")),
            allow(unused_mut)
        )]
        let mut sender = Box::new(batch::Sender::new());
        #[cfg(any(target_os = "linux", target_os = "android"))]
        sender.set_gso(config.gso && batch::Sender::probe_gso(&sock));
        let mut rx_batch = Box::new(batch::RecvBatch::new());
        match config.gro {
            UdpGro::Off => false,
            UdpGro::Auto => rx_batch.watch_gro(&sock),
            UdpGro::On => rx_batch.enable_gro(&sock),
        };

        Ok(Self {
            epoch: Instant::now(),
            feistel: Feistel30::random(),
            sock,
            token,
            local_addr,
            listen_cfg: None,
            single_listener: false,
            slots: Vec::with_capacity(64),
            free: VecDeque::new(),
            overrides: HashMap::new(),
            hello_index: HashMap::new(),
            listener_sessions: 0,
            hello_pending: HashMap::new(),
            hello_fifo: VecDeque::new(),
            hello_done: VecDeque::new(),
            hello_replies: Vec::new(),
            hello_worker: None,
            hello_poll_again: false,
            hello_per_turn: config.handshakes_per_turn.max(1),
            hello_budget_us: config.handshake_budget_us,
            hello_queue_cap: config.handshake_queue.max(1),
            hello_stats: HelloStats::default(),
            accepted: VecDeque::new(),
            ready: VecDeque::new(),
            deadlines: BTreeSet::new(),
            due_now: VecDeque::new(),
            due_now_live: 0,
            work: VecDeque::new(),
            outbox: batch::Outbox::new(),
            sender,
            registry: registry.try_clone()?,
            blocked: false,
            read_again: false,
            rx_ready: true,
            rx_gated: false,
            turns: 0,
            rx_batch: Some(rx_batch),
            // A shard looks into its mailbox on its first turn.
            shard_again: shard.is_some(),
            send_error: None,
            tuning,
            shard,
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
    /// Call remove_session to permit a replacement.
    pub fn set_single_listener(&mut self, template: SessionConfig) {
        self.listen_cfg = Some(template);
        self.single_listener = true;
    }

    #[inline]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Turns GSO trains on or off at run time. Turning it on has no effect
    /// where the kernel lacks `UDP_SEGMENT`.
    pub fn set_gso(&mut self, on: bool) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.sender
            .set_gso(on && batch::Sender::probe_gso(&self.sock));
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = on;
    }

    /// Reports the events of a [`Waiter::wait`] on the poll this engine is
    /// registered with.
    ///
    /// From the first call on, [`service`](Self::service) issues a receive
    /// system call only after the poller reported the socket readable (and
    /// keeps reading while batches come back full), instead of on every
    /// turn. The caller must then report **every** wait; use
    /// [`note_readable`](Self::note_readable) after polling by other means,
    /// or [`set_rx_gating(false)`](Self::set_rx_gating) to go back.
    pub fn observe(&mut self, waiter: &Waiter) {
        if !self.rx_gated {
            // An earlier, unreported poll may have consumed the edge of a
            // datagram that is still queued: read once before trusting edges.
            self.rx_gated = true;
            self.rx_ready = true;
        }
        let token = self.token;
        if waiter.iter().any(|r| r.token == token && r.readable) {
            self.rx_ready = true;
        }
    }

    /// Marks the socket readable: the next `service` reads it.
    pub fn note_readable(&mut self) {
        self.rx_ready = true;
    }

    /// Turns readiness gating on or off (off: `service` reads the socket on
    /// every call, the behaviour without [`observe`](Self::observe)).
    pub fn set_rx_gating(&mut self, on: bool) {
        self.rx_gated = on;
        self.rx_ready = true;
    }

    /// Cumulative I/O counters of this engine's socket.
    pub fn io_stats(&self) -> EngineStats {
        let tx = &self.sender.stats;
        let rx = self.rx_batch.as_ref().map(|r| r.stats).unwrap_or_default();
        EngineStats {
            turns: self.turns,
            recv_syscalls: rx.syscalls,
            recv_empty: rx.empty,
            recv_packets: rx.packets,
            send_syscalls: tx.syscalls,
            send_packets: tx.packets,
            gso_trains: tx.gso_trains,
            gso_segments: tx.gso_segments,
            gso_rejects: tx.gso_rejects,
            gso_active: self.sender.gso(),
            gro_trains: rx.gro_trains,
            gro_segments: rx.gro_segments,
            gro_active: self.rx_batch.as_ref().is_some_and(|r| r.gro()),
            hello_accepted: self.hello_stats.accepted,
            hello_deferred: self.hello_stats.deferred,
            hello_offloaded: self.hello_stats.offloaded,
            hello_dropped: self.hello_stats.dropped,
            hello_rejected: self.hello_stats.rejected,
            hello_pending: self.hello_pending.len() as u64,
            hello_reanswered: self.hello_stats.reanswered,
            hello_reply_dropped: self.hello_stats.reply_dropped,
            hello_slice_max_us: self.hello_stats.slice_max.as_micros() as u64,
            hello_one_max_us: self.hello_stats.one_max.as_micros() as u64,
            shard_forwarded: self.shard.as_ref().map_or(0, |l| l.forwarded),
            shard_received: self.shard.as_ref().map_or(0, |l| l.received),
            shard_dropped: self.shard.as_ref().map_or(0, |l| l.dropped),
        }
    }

    /// The socket buffer sizes and options the OS actually granted at bind.
    /// Check [`SocketTuning::recv_buffer_is_small`] at start-up: a small
    /// receive buffer drops datagrams silently whenever the loop stalls.
    pub fn socket_tuning(&self) -> SocketTuning {
        self.tuning
    }

    /// `(index, count)` when this engine is a shard of a [`ShardGroup`].
    pub fn shard(&self) -> Option<(usize, usize)> {
        self.shard
            .as_ref()
            .map(|l| (l.index as usize, l.count as usize))
    }

    /// Runs the key exchange of incoming post-quantum ClientHellos on
    /// `worker`'s threads instead of this engine's I/O thread.
    ///
    /// `waker` must wake the poll loop that calls [`service`](Self::service)
    /// for this engine: the worker fires it when results are ready and the
    /// next `service` call installs the sessions and sends the ServerHellos.
    /// Messages on the wire are the same as without a worker. Hellos the
    /// worker has no room for are handled on this thread under the
    /// per-turn budget ([`EngineConfig::handshakes_per_turn`]).
    pub fn set_handshake_worker(&mut self, worker: &HandshakeWorker, waker: Arc<mio::Waker>) {
        let inbox = Arc::new(HelloInbox {
            done: Mutex::new(Vec::new()),
            ready: AtomicBool::new(false),
            waker,
        });
        self.hello_worker = Some((worker.clone(), inbox));
    }

    /// Changes the per-turn handshake budget (see [`EngineConfig`]).
    pub fn set_handshake_budget(&mut self, per_turn: u32, budget_us: u32) {
        self.hello_per_turn = per_turn.max(1);
        self.hello_budget_us = budget_us;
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
        let mut sess = Box::new(Session::new(cfg));
        sess.paths_mut().add_or_update(0, peer, now_us);
        sess.warm_up();
        let use_pqc = sess.config().crypto.is_none();
        let entry = &mut self.slots[slot_idx];
        entry.local_id = conn_id;
        entry.peer_id = 0;
        entry.connected = false;
        entry.is_caller = true;
        entry.last_hs_us = 0;
        entry.hs_sent_ts32 = now_us as u32;
        entry.hybrid_kp = if use_pqc {
            Some(Box::new(HybridKeypair::generate()))
        } else {
            None
        };
        entry.server_pqc = None;
        entry.session = Some(sess);
        self.send_client_hello(slot_idx, now_us);
        // The first hello leaves now, not at the caller's next service().
        let _ = self.flush_pending(now_us);
        self.schedule(slot_idx, Some(now_us + HS_RETRY_US));
        conn_id
    }

    /// Creates a pre-established session bound to `peer` (useful for static or
    /// unit-test pairings without a handshake).
    ///
    /// In a [`ShardGroup`] an `override_local_id` must belong to this shard
    /// or its datagrams go to another engine: use
    /// [`try_add_session`](Self::try_add_session) there.
    pub fn add_session(
        &mut self,
        peer: SocketAddr,
        cfg: SessionConfig,
        override_local_id: Option<u32>,
    ) -> u32 {
        self.add_session_unchecked(peer, cfg, override_local_id)
    }

    /// [`add_session`](Self::add_session) that refuses an
    /// `override_local_id` owned by another shard of this engine's
    /// [`ShardGroup`] (the error names the owner). Ids the engine picks
    /// itself always belong to it.
    pub fn try_add_session(
        &mut self,
        peer: SocketAddr,
        cfg: SessionConfig,
        override_local_id: Option<u32>,
    ) -> Result<u32, ShardMismatch> {
        if let (Some(conn_id), Some(link)) = (override_local_id, self.shard.as_ref()) {
            let owner = conn_id % link.count;
            if owner != link.index {
                return Err(ShardMismatch {
                    conn_id,
                    owner: owner as usize,
                });
            }
        }
        Ok(self.add_session_unchecked(peer, cfg, override_local_id))
    }

    fn add_session_unchecked(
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
        let mut sess = Box::new(Session::new(cfg));
        sess.paths_mut().add_or_update(0, peer, now_us);
        sess.warm_up();
        let entry = &mut self.slots[slot_idx];
        entry.local_id = conn_id;
        entry.peer_id = peer_id;
        entry.connected = true;
        entry.is_caller = false;
        entry.session = Some(sess);
        if conn_id != auto_id {
            // Lowest slot wins when two sessions were given the same id.
            let at = self.overrides.entry(conn_id).or_insert(slot_idx as u32);
            *at = (*at).min(slot_idx as u32);
        }
        self.index_listener(slot_idx);
        conn_id
    }

    /// Records a live non-caller session in the ClientHello index.
    fn index_listener(&mut self, idx: usize) {
        self.listener_sessions += 1;
        let e = &self.slots[idx];
        // A hello with peer id 0 is rejected before any lookup.
        if e.peer_id != 0 {
            let at = self
                .hello_index
                .entry((e.peer, e.peer_id))
                .or_insert(HelloSlot {
                    slot: idx as u32,
                    count: 0,
                });
            at.count += 1;
            at.slot = at.slot.min(idx as u32);
        }
    }

    /// Removes slot `idx`, indexed under `(peer, peer_id)`, from the
    /// ClientHello index. The slot's session must still be in place.
    fn unindex_listener(&mut self, idx: usize, peer: SocketAddr, peer_id: u32) {
        self.listener_sessions -= 1;
        if peer_id == 0 {
            return;
        }
        let key = (peer, peer_id);
        let Some(at) = self.hello_index.get_mut(&key) else {
            return;
        };
        at.count -= 1;
        if at.count == 0 {
            self.hello_index.remove(&key);
        } else if at.slot == idx as u32 {
            // Rare: several sessions share the key and the indexed one goes.
            let next = self.slots.iter().enumerate().position(|(i, e)| {
                i != idx
                    && !e.is_caller
                    && e.session.is_some()
                    && e.peer == peer
                    && e.peer_id == peer_id
            });
            match next {
                Some(i) => self.hello_index.get_mut(&key).unwrap().slot = i as u32,
                None => {
                    self.hello_index.remove(&key);
                }
            }
        }
    }

    fn alloc_slot(&mut self, peer: SocketAddr) -> (usize, u32) {
        if let Some((index, count)) = self.shard.as_ref().map(|l| (l.index, l.count)) {
            return self.alloc_shard_slot(peer, index, count);
        }
        let slot_idx = if let Some(idx) = self.free.pop_back() {
            let e = &mut self.slots[idx as usize];
            e.gen = e.gen.wrapping_add(1) & 0x3FF;
            e.reuse(peer);
            idx as usize
        } else {
            let idx = self.slots.len();
            self.slots.push(SlotEntry::vacant(1, peer));
            idx
        };
        let gen = self.slots[slot_idx].gen;
        let conn_id = self
            .feistel
            .encode(((gen as u32) << 20) | ((slot_idx as u32) & 0xF_FFFF));
        (slot_idx, conn_id)
    }

    /// `alloc_slot` for a shard of a [`ShardGroup`]: the id must name this
    /// shard (`id % count == index`) and must not be the ClientHello id 0.
    ///
    /// Ids are pseudo-random, so about one generation in `count` of a slot
    /// fits: the slot's generation is stepped to the next one that does.
    /// That leaves a slot about `1023 / count` generations before an id
    /// can come back, so freed slots are reused oldest first here, and a
    /// slot with no second fitting generation is left unused for good
    /// (about 2 in a million at 64 shards).
    fn alloc_shard_slot(&mut self, peer: SocketAddr, index: u32, count: u32) -> (usize, u32) {
        loop {
            let slot_idx = match self.free.pop_front() {
                Some(idx) => idx as usize,
                None => {
                    self.slots.push(SlotEntry::vacant(0, peer));
                    self.slots.len() - 1
                }
            };
            let old = self.slots[slot_idx].gen;
            for step in 1..=0x3FFu16 {
                let gen = old.wrapping_add(step) & 0x3FF;
                let conn_id = self
                    .feistel
                    .encode(((gen as u32) << 20) | ((slot_idx as u32) & 0xF_FFFF));
                if conn_id != 0 && conn_id % count == index {
                    let e = &mut self.slots[slot_idx];
                    e.gen = gen;
                    e.reuse(peer);
                    return (slot_idx, conn_id);
                }
            }
        }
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
        if self.overrides.is_empty() {
            // Unknown id (stray, stale or misrouted datagram): O(1) miss.
            return None;
        }
        let idx = *self.overrides.get(&conn_id)? as usize;
        let e = self.slots.get(idx)?;
        (e.session.is_some() && e.local_id == conn_id).then_some(idx)
    }

    pub fn is_connected(&self, conn_id: u32) -> bool {
        self.slot_of(conn_id)
            .is_some_and(|idx| self.slots[idx].connected)
    }

    pub fn is_encrypted(&self, conn_id: u32) -> bool {
        self.slot_of(conn_id)
            .and_then(|idx| self.slots[idx].session.as_ref())
            .is_some_and(|s| s.is_encrypted())
    }

    /// Pops newly accepted listener session IDs.
    pub fn pop_accepted(&mut self) -> Option<u32> {
        self.accepted.pop_front()
    }

    fn schedule(&mut self, idx: usize, due: Option<u64>) {
        let e = &mut self.slots[idx];
        if e.due == due && (due.is_some() || e.in_tree.is_none()) {
            return;
        }
        if e.due == Some(0) {
            self.due_now_live -= 1;
        }
        e.due = due;
        match due {
            Some(0) => {
                // The slot's future deadline stays in the tree for now: the
                // turn it is about to get ends with a new deadline, which
                // replaces it then (or matches it, and nothing is done).
                self.due_now_live += 1;
                if !e.in_now {
                    e.in_now = true;
                    self.due_now.push_back(idx);
                }
            }
            Some(d) => {
                if e.in_tree != Some(d) {
                    if let Some(old) = e.in_tree.replace(d) {
                        self.deadlines.remove(&(old, idx));
                    }
                    self.deadlines.insert((d, idx));
                }
            }
            None => {
                if let Some(old) = e.in_tree.take() {
                    self.deadlines.remove(&(old, idx));
                }
            }
        }
    }

    /// Moves every session that is due at `now` onto `work`: first those
    /// that asked for a turn since the last pass, in the order they asked,
    /// then those whose deadline has passed. A session that asks again
    /// while it is being served waits for the next pass.
    fn collect_due(&mut self, now: u64) {
        while let Some(idx) = self.due_now.pop_front() {
            let e = &mut self.slots[idx];
            e.in_now = false;
            // Otherwise it was rescheduled or removed in the meantime.
            if e.due == Some(0) {
                e.due = None;
                self.due_now_live -= 1;
                self.work.push_back(idx);
            }
        }
        while let Some(&(due, idx)) = self.deadlines.first() {
            if due > now {
                break;
            }
            self.deadlines.pop_first();
            let e = &mut self.slots[idx];
            e.in_tree = None;
            // Otherwise this was the old deadline of a slot collected above.
            if e.due == Some(due) {
                e.due = None;
                self.work.push_back(idx);
            }
        }
    }

    fn refresh(&mut self, idx: usize, now: u64) {
        let e = &mut self.slots[idx];
        let Some(s) = e.session.as_ref() else {
            return;
        };
        let due = if !e.connected {
            Some(e.last_hs_us.saturating_add(HS_RETRY_US))
        } else {
            if s.has_buffered_media() && !e.queued {
                e.queued = true;
                self.ready.push_back(idx);
            }
            s.next_timeout_us(now).map(|d| if d <= now { 0 } else { d })
        };
        self.schedule(idx, due);
    }

    pub fn latency_us(&self, conn_id: u32) -> Option<u64> {
        self.slots[self.slot_of(conn_id)?]
            .session
            .as_ref()
            .map(|s| s.latency_us())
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

    /// Removes a session and recycles its slab slot.
    pub fn remove_session(&mut self, conn_id: u32) -> bool {
        if let Some(idx) = self.slot_of(conn_id) {
            self.schedule(idx, None);
            self.accepted.retain(|&c| c != conn_id);
            self.ready.retain(|&i| i != idx);
            self.work.retain(|&i| i != idx);
            self.outbox.cancel(idx);
            let (peer, peer_id, is_caller) = {
                let e = &self.slots[idx];
                (e.peer, e.peer_id, e.is_caller)
            };
            if !is_caller {
                self.unindex_listener(idx, peer, peer_id);
            }
            self.slots[idx].queued = false;
            if std::mem::take(&mut self.slots[idx].hs_reply_due) {
                // Only when a pass ended early with an answer still owed.
                self.hello_replies.retain(|&(i, _)| i as usize != idx);
            }
            self.slots[idx].session = None;
            if self.overrides.get(&conn_id) == Some(&(idx as u32)) {
                // Another session given the same id takes over, lowest first.
                match self
                    .slots
                    .iter()
                    .position(|e| e.session.is_some() && e.local_id == conn_id)
                {
                    Some(i) => {
                        self.overrides.insert(conn_id, i as u32);
                    }
                    None => {
                        self.overrides.remove(&conn_id);
                    }
                }
            }
            self.free.push_back(idx as u32);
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
        let res = self.slots[idx]
            .session
            .as_mut()?
            .send_frame(now_us, frame_id, priority, payload);
        if res.is_none() {
            self.slots[idx].rejected += 1;
        } else if self.slots[idx].connected {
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
        } else if self.slots[idx].connected {
            self.schedule(idx, Some(0));
        }
        res
    }

    /// [`send_frame`](Self::send_frame) without the copy: the session keeps
    /// a clone of the `payload` handle and reads the bytes in place, so one
    /// buffer serves any number of sessions (a broadcast, a relay). The
    /// datagrams are byte-identical to `send_frame` with the same bytes.
    pub fn send_frame_shared(
        &mut self,
        now: Instant,
        conn_id: u32,
        frame_id: u32,
        priority: Priority,
        payload: &wavey_rt_core::SharedPayload,
    ) -> Option<usize> {
        let now_us = self.now_us(now);
        let idx = self.slot_of(conn_id)?;
        let res = self.slots[idx]
            .session
            .as_mut()?
            .send_frame_shared(now_us, frame_id, priority, payload);
        if res.is_none() {
            self.slots[idx].rejected += 1;
        } else if self.slots[idx].connected {
            self.schedule(idx, Some(0));
        }
        res
    }

    /// [`send_unit`](Self::send_unit) without the copy: the unit is the
    /// byte `range` of the shared `payload`.
    #[allow(clippy::too_many_arguments)]
    pub fn send_unit_shared(
        &mut self,
        now: Instant,
        conn_id: u32,
        frame_id: u32,
        frag_idx: u16,
        frag_count: u16,
        priority: Priority,
        payload: &wavey_rt_core::SharedPayload,
        range: std::ops::Range<usize>,
    ) -> Option<u32> {
        self.try_send_unit_shared(
            now, conn_id, frame_id, frag_idx, frag_count, priority, payload, range,
        )
        .ok()
    }

    /// [`try_send_unit`](Self::try_send_unit) without the copy: the unit is
    /// the byte `range` of the shared `payload`. Units that sit back to back
    /// in one buffer share one clone of the handle per session.
    #[allow(clippy::too_many_arguments)]
    pub fn try_send_unit_shared(
        &mut self,
        now: Instant,
        conn_id: u32,
        frame_id: u32,
        frag_idx: u16,
        frag_count: u16,
        priority: Priority,
        payload: &wavey_rt_core::SharedPayload,
        range: std::ops::Range<usize>,
    ) -> Result<u32, SendError> {
        let now_us = self.now_us(now);
        let idx = self.slot_of(conn_id).ok_or(SendError::UnknownConnection)?;
        let res = self.slots[idx]
            .session
            .as_mut()
            .unwrap()
            .try_send_unit_shared(
                now_us, frame_id, frag_idx, frag_count, priority, payload, range,
            );
        if res.is_err() {
            self.slots[idx].rejected += 1;
        } else if self.slots[idx].connected {
            self.schedule(idx, Some(0));
        }
        res
    }

    /// True while the kernel refuses this engine's datagrams (its send
    /// buffer is full) and `service` is waiting for the socket to become
    /// writable. A caller that feeds the engine in slices holds further
    /// slices back meanwhile, and sleeps on [`next_timeout`](Self::next_timeout)
    /// instead of coming straight back.
    #[inline]
    pub fn send_blocked(&self) -> bool {
        self.blocked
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

    /// Batch form of [`recv_any_with`](Self::recv_any_with): delivers what
    /// the ready sessions hold, a run of up to `max_per_session` packets
    /// per session and `max_total` in all, and returns the number delivered.
    ///
    /// A session is looked up and its timers re-indexed once per run rather
    /// than once per packet. Each ready session is visited at most once per
    /// call, in ready order; one that still holds deliverable media stays
    /// ready, so call again while the result is nonzero (a caller that
    /// interleaves other work, such as a relay's send pass, does it between
    /// calls). Packets of one session keep their order; across sessions the
    /// order is per-session runs instead of one packet per session in turn.
    pub fn drain_ready(
        &mut self,
        now: Instant,
        max_per_session: usize,
        max_total: usize,
        mut f: impl FnMut(u32, DeliveredPacket, &[u8]),
    ) -> usize {
        let now_us = self.now_us(now);
        let per_session = max_per_session.max(1);
        let mut total = 0usize;
        for _ in 0..self.ready.len() {
            if total >= max_total {
                break;
            }
            let Some(i) = self.ready.pop_front() else {
                break;
            };
            let e = &mut self.slots[i];
            e.queued = false;
            let cid = e.local_id;
            if let Some(s) = e.session.as_mut() {
                let budget = per_session.min(max_total - total);
                let mut n = 0usize;
                while n < budget && s.recv_packet_with(now_us, |m, p| f(cid, m, p)).is_some() {
                    n += 1;
                }
                total += n;
            }
            // Once per run: back on the ready queue if media remains, and
            // the session's next deadline into the timer index.
            self.refresh(i, now_us);
        }
        total
    }

    /// Queues a handshake datagram behind the media already staged, so it
    /// leaves in the same `sendmmsg` as the rest of this turn's output.
    /// Best effort, like every handshake send: the peer retries.
    fn queue_hello(&mut self, now: u64, dst: SocketAddr, bytes: &[u8]) {
        if self.outbox.full() {
            // Make room with one batched send of what is queued, rather
            // than a system call for this datagram alone.
            if !self.blocked {
                let _ = self.flush_pending(now);
            }
            if self.outbox.full() {
                // The socket is blocked: a direct send would be refused too.
                return;
            }
        }
        let p = self.outbox.slot();
        p.bytes[..bytes.len()].copy_from_slice(bytes);
        p.len = bytes.len();
        p.dst = dst;
        p.owner = NO_OWNER;
        p.id = 0;
        p.expires = now.saturating_add(HELLO_EXPIRY_US);
        self.outbox.advance();
    }

    fn send_client_hello(&mut self, idx: usize, now: u64) {
        let e = &mut self.slots[idx];
        let Some(sess) = e.session.as_ref() else {
            return;
        };
        e.last_hs_us = now;
        e.hs_sent_ts32 = now as u32;
        let cfg = sess.config();
        let peer = e.peer;
        if let Some(kp) = e.hybrid_kp.as_ref() {
            let x25519_pub = kp.x25519_public_bytes();
            let mlkem_ek = kp.mlkem_ek_bytes();
            let total_payload = HANDSHAKE_PAYLOAD_LEN + MLKEM768_EK_LEN;
            let hdr = CommonHeader {
                pkt_type: PacketType::Handshake,
                flags: HandshakeKind::ClientHello as u8,
                path_id: 0,
                payload_len: total_payload as u16,
                conn_id: 0,
                seq: 0,
                timestamp_us: e.hs_sent_ts32,
            };
            let mut cookie = [0u8; 32];
            cookie[0] = cfg.delivery_mode.wire_tag();
            let body = HandshakePayload {
                pubkey: x25519_pub,
                cookie,
                latency_us: cfg.latency_us.min(u32::MAX as u64) as u32,
                max_payload: cfg
                    .max_payload
                    .clamp(1, wavey_rt_core::fec::MAX_PAYLOAD_LEN)
                    as u16,
                fec_enabled: cfg.fec_mode != FecMode::Off,
                encrypted: true,
                peer_conn_id: cfg.local_conn_id,
            };
            let mut buf = [0u8; HELLO_LEN + MLKEM768_EK_LEN];
            hdr.encode(&mut buf);
            body.encode(&mut buf[COMMON_HDR_LEN..]);
            buf[HELLO_LEN..].copy_from_slice(&mlkem_ek);
            self.queue_hello(now, peer, &buf);
        } else {
            let bytes = hello(cfg, HandshakeKind::ClientHello, e.hs_sent_ts32);
            self.queue_hello(now, peer, &bytes);
        }
    }

    /// Takes in a validated first ClientHello. Nothing expensive happens
    /// here: the hello waits for `run_handshakes`, which runs after this
    /// turn's media, or goes to the worker thread.
    fn park_hello(
        &mut self,
        now_us: u64,
        key: HelloKey,
        hs: &HandshakePayload,
        echo_ts32: u32,
        ek: Option<&[u8]>,
    ) {
        let mut offload = true;
        match self.hello_pending.get_mut(&key) {
            // A retransmit of a hello that is still waiting: the newer copy
            // replaces the older one and keeps its place in the queue.
            Some(HelloState::Queued(p)) => {
                p.latency_us = hs.latency_us;
                p.echo_ts32 = echo_ts32;
                p.client_x = hs.pubkey;
                if let (Some(dst), Some(src)) = (p.ek.as_mut(), ek) {
                    dst.copy_from_slice(src);
                }
                return;
            }
            Some(HelloState::InFlight {
                latency_us,
                echo_ts32: ts,
                since_us,
            }) => {
                if now_us.saturating_sub(*since_us) < HELLO_WORKER_PATIENCE_US {
                    *latency_us = hs.latency_us;
                    *ts = echo_ts32;
                    return;
                }
                // The worker never answered: do this one here. A late
                // result finds no in-flight entry and is discarded.
                self.hello_pending.remove(&key);
                offload = false;
            }
            None => {}
        }
        // One upstream only: the first caller to arrive holds the place
        // while its handshake is pending.
        if self.single_listener && (self.listener_sessions != 0 || !self.hello_pending.is_empty())
        {
            return;
        }
        if self.hello_pending.len() >= self.hello_queue_cap {
            self.hello_stats.dropped += 1;
            return;
        }
        let mut ek = ek.map(|src| {
            let mut b = Box::new([0u8; MLKEM768_EK_LEN]);
            b.copy_from_slice(src);
            b
        });
        if let (true, Some((worker, inbox))) = (offload && ek.is_some(), self.hello_worker.as_ref())
        {
            match worker.jobs.try_send(HelloJob {
                key,
                client_x: hs.pubkey,
                ek: ek.take().expect("checked above"),
                reply: Arc::clone(inbox),
            }) {
                Ok(()) => {
                    self.hello_stats.offloaded += 1;
                    self.hello_pending.insert(
                        key,
                        HelloState::InFlight {
                            latency_us: hs.latency_us,
                            echo_ts32,
                            since_us: now_us,
                        },
                    );
                    return;
                }
                // No room (or no threads left): this thread does it.
                Err(TrySendError::Full(job) | TrySendError::Disconnected(job)) => {
                    ek = Some(job.ek);
                }
            }
        }
        self.hello_pending.insert(
            key,
            HelloState::Queued(ParkedHello {
                latency_us: hs.latency_us,
                echo_ts32,
                client_x: hs.pubkey,
                ek,
            }),
        );
        self.hello_fifo.push_back(key);
    }

    /// Installs the session for a ClientHello whose key exchange (if any) is
    /// done and queues its ServerHello. Cheap: no public-key work.
    fn accept_hello(
        &mut self,
        now_us: u64,
        key: HelloKey,
        latency_us: u32,
        echo_ts32: u32,
        pqc: Option<Encapsulated>,
    ) {
        let (from, peer_conn_id) = key;
        // The listener may have changed while the hello waited.
        let Some(template) = self.listen_cfg.as_ref() else {
            return;
        };
        if template.crypto.is_none() != pqc.is_some()
            || self.hello_index.contains_key(&key)
            || (self.single_listener && self.listener_sessions != 0)
        {
            return;
        }
        let mut cfg = template.clone();
        let (idx, id) = self.alloc_slot(from);
        cfg.local_conn_id = id;
        cfg.peer_conn_id = peer_conn_id;
        cfg.latency_us = cfg
            .latency_us
            .max(latency_us as u64)
            .min(u32::MAX as u64);
        let server_pqc = if let Some((srv_x, ct, crypto)) = pqc {
            cfg.crypto = Some(crypto);
            let buf = server_hello_pqc(&cfg, echo_ts32, &srv_x, &ct);
            self.queue_hello(now_us, from, &buf);
            Some((srv_x, ct))
        } else {
            let buf = hello(&cfg, HandshakeKind::ServerHello, echo_ts32);
            self.queue_hello(now_us, from, &buf);
            None
        };
        let mut sess = Box::new(Session::new(cfg));
        sess.paths_mut().add_or_update(0, from, now_us);
        sess.warm_up();
        let e = &mut self.slots[idx];
        e.local_id = id;
        e.peer_id = peer_conn_id;
        e.connected = true;
        e.is_caller = false;
        e.server_pqc = server_pqc;
        e.session = Some(sess);
        self.index_listener(idx);
        self.accepted.push_back(id);
        self.hello_stats.accepted += 1;
    }

    /// Answers the retransmitted ClientHellos this turn read for sessions
    /// that exist: a copy of each session's ServerHello, no key exchange.
    /// Bounded by `HELLO_REPLIES_PER_TURN`.
    fn send_hello_replies(&mut self, now_us: u64) {
        let mut due = std::mem::take(&mut self.hello_replies);
        for &(idx, to) in &due {
            let e = &mut self.slots[idx as usize];
            if !std::mem::take(&mut e.hs_reply_due) {
                continue;
            }
            let Some(sess) = e.session.as_ref() else {
                continue;
            };
            let (cfg, ts) = (sess.config(), e.hs_reply_ts32);
            if let Some((srv_x, ct)) = e.server_pqc.as_ref() {
                let buf = server_hello_pqc(cfg, ts, srv_x, ct);
                self.queue_hello(now_us, to, &buf);
            } else {
                let buf = hello(cfg, HandshakeKind::ServerHello, ts);
                self.queue_hello(now_us, to, &buf);
            }
            self.hello_stats.reanswered += 1;
        }
        due.clear();
        self.hello_replies = due;
    }

    /// Handshake work for this turn, after the turn's media: answers to
    /// retransmitted hellos (copies, bounded by count), then worker results
    /// (cheap) and queued hellos, until the count or time budget is spent.
    /// Whatever remains makes `next_timeout` return zero.
    ///
    /// The clock is read once after each handshake, and that reading is
    /// both the end of the handshake and the "time spent" the next one is
    /// admitted on. So for every turn: phase length = time spent when the
    /// last handshake was admitted (under the budget, or zero for the
    /// first) + that handshake's length. `hello_slice_max_us <=
    /// handshake_budget_us + hello_one_max_us` therefore holds exactly,
    /// whatever the scheduler does to the thread.
    fn run_handshakes(&mut self, now_us: u64) {
        self.hello_poll_again = false;
        if !self.hello_replies.is_empty() {
            self.send_hello_replies(now_us);
        }
        if let Some((_, inbox)) = self.hello_worker.as_ref() {
            if inbox.ready.swap(false, Ordering::AcqRel) {
                // Never wait for a worker that is mid-push: look again on
                // the next turn instead.
                match inbox.done.try_lock() {
                    Ok(mut done) => self.hello_done.extend(done.drain(..)),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        inbox.ready.store(true, Ordering::Release);
                        self.hello_poll_again = true;
                    }
                    Err(std::sync::TryLockError::Poisoned(_)) => {}
                }
            }
        }
        if self.hello_done.is_empty() && self.hello_fifo.is_empty() {
            return;
        }
        let started = Instant::now();
        let budget = Duration::from_micros(self.hello_budget_us.into());
        let mut spent = Duration::ZERO;
        let mut n = 0u32;
        loop {
            if n >= self.hello_per_turn || (n != 0 && spent >= budget) {
                self.hello_stats.deferred +=
                    u64::from(!(self.hello_done.is_empty() && self.hello_fifo.is_empty()));
                break;
            }
            if let Some(done) = self.hello_done.pop_front() {
                let Some(HelloState::InFlight {
                    latency_us,
                    echo_ts32,
                    ..
                }) = self.hello_pending.get(&done.key)
                else {
                    // Taken back by this thread, or already answered.
                    continue;
                };
                let (latency_us, echo_ts32) = (*latency_us, *echo_ts32);
                self.hello_pending.remove(&done.key);
                match done.result {
                    Some(pqc) => {
                        self.accept_hello(now_us, done.key, latency_us, echo_ts32, Some(pqc));
                    }
                    None => self.hello_stats.rejected += 1,
                }
            } else if let Some(key) = self.hello_fifo.pop_front() {
                let Some(HelloState::Queued(p)) = self.hello_pending.remove(&key) else {
                    continue;
                };
                let pqc = match p.ek.as_deref() {
                    Some(ek) => hybrid_encapsulate(&p.client_x, ek, None)
                        .map(|(srv_x, ct, crypto)| Some((srv_x, Box::new(ct), crypto))),
                    None => Some(None),
                };
                match pqc {
                    Some(pqc) => self.accept_hello(now_us, key, p.latency_us, p.echo_ts32, pqc),
                    None => self.hello_stats.rejected += 1,
                }
            } else {
                break;
            }
            n += 1;
            let now = started.elapsed();
            let one = now.saturating_sub(spent);
            if one > self.hello_stats.one_max {
                self.hello_stats.one_max = one;
            }
            spent = now;
        }
        if spent > self.hello_stats.slice_max {
            self.hello_stats.slice_max = spent;
        }
        if self.hello_fifo.is_empty() && self.hello_fifo.capacity() > 256 {
            // Give the storm's queue memory back.
            self.hello_fifo = VecDeque::new();
            self.hello_pending.shrink_to(64);
        }
    }

    /// A datagram read from the socket: handled here, or handed to the
    /// shard that owns it.
    #[inline]
    fn handle_incoming_dgram(&mut self, now_us: u64, from: SocketAddr, data: &mut [u8]) {
        if let Some(link) = self.shard.as_mut() {
            if let Some(to) = link.route(data) {
                link.forward(to, from, data);
                return;
            }
        }
        self.handle_local_dgram(now_us, from, data);
    }

    /// Takes the datagrams other shards read for this one.
    fn drain_shard_inbox(&mut self, now_us: u64) {
        self.shard_again = false;
        let Some(link) = self.shard.as_ref() else {
            return;
        };
        let mailbox = &link.group.mailboxes[link.index as usize];
        if !mailbox.pending.load(Ordering::Acquire) {
            return;
        }
        mailbox.pending.store(false, Ordering::Release);
        let mut taken = 0usize;
        loop {
            let next = match self.shard.as_ref().map(|l| l.inbox.try_lock()) {
                Some(Ok(inbox)) => inbox.try_recv().ok(),
                _ => None,
            };
            let Some(mut batch) = next else {
                return;
            };
            for &(from, off, len) in &batch.items {
                let (off, len) = (off as usize, len as usize);
                self.handle_local_dgram(now_us, from, &mut batch.data[off..off + len]);
            }
            taken += batch.items.len();
            if let Some(link) = self.shard.as_mut() {
                link.received += batch.items.len() as u64;
            }
            if taken >= MAX_READ_PER_PASS {
                // Leave the rest for the next turn, like the socket.
                self.shard_again = true;
                if let Some(link) = self.shard.as_ref() {
                    link.group.mailboxes[link.index as usize]
                        .pending
                        .store(true, Ordering::Release);
                }
                return;
            }
        }
    }

    fn handle_local_dgram(&mut self, now_us: u64, from: SocketAddr, data: &mut [u8]) {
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
                    // Validate against the template in place; it is cloned
                    // only for a hello that creates a session.
                    let Some(cfg) = self.listen_cfg.as_ref() else {
                        return;
                    };
                    if common.conn_id != 0 {
                        return;
                    }
                    let is_pqc = cfg.crypto.is_none();
                    if is_pqc {
                        if data.len() != HELLO_LEN + MLKEM768_EK_LEN
                            || common.payload_len as usize
                                != HANDSHAKE_PAYLOAD_LEN + MLKEM768_EK_LEN
                            || !matches_pqc_params(cfg, &hs)
                        {
                            return;
                        }
                    } else if data.len() != HELLO_LEN
                        || common.payload_len as usize != HANDSHAKE_PAYLOAD_LEN
                        || !matches_hello(cfg, &hs, data)
                    {
                        return;
                    }
                    if let Some(at) = self.hello_index.get(&(from, hs.peer_conn_id)) {
                        // A retransmit for a session that exists. Nothing
                        // is built here, inside the receive drain: the
                        // session is noted as owing its caller a
                        // ServerHello, which `run_handshakes` sends after
                        // this turn's media. Further copies in the same
                        // turn only refresh the timestamp to echo.
                        let idx = at.slot;
                        let e = &mut self.slots[idx as usize];
                        e.hs_reply_ts32 = common.timestamp_us;
                        if !e.hs_reply_due {
                            if self.hello_replies.len() < HELLO_REPLIES_PER_TURN {
                                e.hs_reply_due = true;
                                self.hello_replies.push((idx, from));
                            } else {
                                self.hello_stats.reply_dropped += 1;
                            }
                        }
                        return;
                    }
                    let key = (from, hs.peer_conn_id);
                    let ek = is_pqc.then(|| &data[HELLO_LEN..HELLO_LEN + MLKEM768_EK_LEN]);
                    self.park_hello(now_us, key, &hs, common.timestamp_us, ek);
                }
                HandshakeKind::ServerHello => {
                    let Some(idx) = self.slot_of(common.conn_id) else {
                        return;
                    };
                    let e = &mut self.slots[idx];
                    let sess = e.session.as_mut().unwrap();
                    if e.peer != from
                        || e.connected
                        || !e.is_caller
                        || u64::from(hs.latency_us) < sess.latency_us()
                    {
                        return;
                    }
                    if e.hybrid_kp.is_some() {
                        if data.len() != HELLO_LEN + MLKEM768_CT_LEN
                            || common.payload_len as usize
                                != HANDSHAKE_PAYLOAD_LEN + MLKEM768_CT_LEN
                            || !matches_pqc_params(sess.config(), &hs)
                        {
                            return;
                        }
                        let ct: &[u8; MLKEM768_CT_LEN] = data
                            [HELLO_LEN..HELLO_LEN + MLKEM768_CT_LEN]
                            .try_into()
                            .unwrap();
                        let Some(kp) = e.hybrid_kp.take() else {
                            return;
                        };
                        let Some(crypto) = kp.decapsulate(&hs.pubkey, ct, None) else {
                            return;
                        };
                        sess.set_crypto(crypto);
                    } else if data.len() != HELLO_LEN
                        || common.payload_len as usize != HANDSHAKE_PAYLOAD_LEN
                        || !matches_hello(sess.config(), &hs, data)
                    {
                        return;
                    }
                    e.peer_id = hs.peer_conn_id;
                    e.connected = true;
                    sess.set_peer_conn_id(hs.peer_conn_id);
                    sess.set_latency_us(hs.latency_us.into());
                    let rtt = (now_us as u32).wrapping_sub(common.timestamp_us) as u64;
                    if (50..5_000_000).contains(&rtt) {
                        sess.seed_rtt_us(rtt);
                    }
                    self.schedule(idx, Some(0));
                }
                _ => {}
            }
            return;
        }

        if let Some(idx) = self.slot_of(common.conn_id) {
            let e = &mut self.slots[idx];
            if !e.connected {
                return;
            }
            let s = e.session.as_mut().unwrap();
            let known = s.paths_mut().peer_of(common.path_id) == Some(from);
            if !known
                && (s.config().crypto.is_none()
                    || !matches!(
                        common.pkt_type,
                        PacketType::SourceData | PacketType::CodedRepair | PacketType::Feedback
                    ))
            {
                return;
            }
            if s.on_datagram(now_us, data) {
                s.paths_mut().on_rx(common.path_id, from, now_us);
                if common.path_id == 0 && e.peer != from {
                    // Path 0 moved (NAT rebinding): re-key the hello index
                    // so a retransmitted hello still finds this session.
                    let (old, peer_id, listener) = (e.peer, e.peer_id, !e.is_caller);
                    e.peer = from;
                    if listener {
                        self.unindex_listener(idx, old, peer_id);
                        self.index_listener(idx);
                    }
                }
                self.schedule(idx, Some(0));
            }
        }
    }

    /// Drains incoming UDP datagrams (via `recvmmsg(64)` on Linux), runs due
    /// timers, and flushes paced outgoing datagrams (via `sendmmsg(64)` on Linux).
    ///
    /// An error from the socket (a receive error, or a destination the
    /// kernel refuses a session's datagrams to) is returned after the whole
    /// pass has run: the refused datagrams are dropped and counted in that
    /// session's `wire_dropped`, and every other session is served as
    /// usual. Handshake datagrams (ClientHello, ServerHello) are best
    /// effort: one the kernel refuses is dropped without an error, so a
    /// hello from an unanswerable address never fails a listener's pass.
    pub fn service(&mut self, now: Instant) -> io::Result<()> {
        let now_us = self.now_us(now);
        self.turns += 1;

        // 1. Drain the UDP socket: always, or once the caller reports
        // readiness (`observe`), only while the kernel may hold datagrams.
        // A socket error must not cost the other sessions this pass: it is
        // returned once timers and sends are done.
        let mut failed = None;
        let shard = self.shard.is_some();
        if (shard && self.follow_gro(now_us)) || self.rx_ready || !self.rx_gated {
            failed = self.drain_rx(now_us).err();
            if shard {
                self.follow_gro(now_us);
            }
        }
        if self.shard.is_some() {
            self.drain_shard_inbox(now_us);
        }

        // Retry the retained suffix first. Each session gets at most one
        // turn per pass even if its next deadline is already due.
        if self.blocked || !self.outbox.is_empty() {
            self.flush_pending(now_us)?;
        }
        self.collect_due(now_us);
        while let Some(idx) = self.work.pop_front() {
            if !self.slots[idx].connected {
                self.send_client_hello(idx, now_us);
            } else {
                self.slots[idx].session.as_mut().unwrap().on_timer(now_us);
                if !self.blocked {
                    if let Err(e) = self.stage(idx, now_us) {
                        self.schedule(idx, Some(0));
                        while let Some(i) = self.work.pop_front() {
                            self.schedule(i, Some(0));
                        }
                        return Err(e);
                    }
                }
            }
            self.refresh(idx, now_us);
        }
        if !self.blocked && !self.outbox.is_empty() {
            self.flush_pending(now_us)?;
        }
        // 4. Handshakes last, under their budget: this turn's media and
        // feedback are already on the wire.
        self.run_handshakes(now_us);
        if !self.blocked && !self.outbox.is_empty() {
            self.flush_pending(now_us)?;
        }
        // Everything due has left: time to give some memory back, if a burst
        // took it (`next_timeout` sees to the rest).
        if let Some(rx) = self.rx_batch.as_mut() {
            rx.trim();
        }
        pass_result(failed, &mut self.send_error)
    }

    /// Brings this shard's socket in line with what its group decided about
    /// `UDP_GRO`, or tells the group what this shard found. True when the
    /// socket must be read first: GRO goes off only while nothing is queued.
    /// (An engine that never asked for trains keeps its socket as it is.)
    fn follow_gro(&mut self, now_us: u64) -> bool {
        let (Some(link), Some(rx)) = (self.shard.as_mut(), self.rx_batch.as_mut()) else {
            return false;
        };
        rx.advance(&self.sock);
        let decided = link.group.gro.load(Ordering::Relaxed);
        let new = decided != link.gro;
        match decided & GRO_STATE {
            GRO_OFF if new => {
                if !rx.try_disable_gro(&self.sock) {
                    return true;
                }
                link.gro_retry_at = now_us.saturating_add(GRO_RETRY_US);
            }
            // (The next turn follows. Idle shards need not hear of it.)
            GRO_OFF if now_us >= link.gro_retry_at => link.decide_gro(decided, GRO_OPEN),
            GRO_OPEN => {
                if new {
                    rx.resume_gro(&self.sock);
                }
                if rx.gro() {
                    link.decide_gro(decided, GRO_ON);
                }
            }
            GRO_ON if new => {
                // Woken once more when there is room for trains.
                let waker = link.group.mailboxes[link.index as usize].waker.get();
                rx.enable_gro_soon(&self.sock, waker);
            }
            _ => {}
        }
        if new {
            link.gro = decided;
            link.train_dgrams = 0;
            link.train_strays = 0;
        }
        false
    }

    /// One receive call per readable burst: it is repeated only while the
    /// kernel fills every message offered (Linux `recvmmsg`; one datagram
    /// per call elsewhere), until `MAX_READ_PER_PASS` datagrams were read;
    /// each one of a train counts. What the last trains hold beyond that is
    /// kept for the next pass, like what is left in the socket.
    fn drain_rx(&mut self, now_us: u64) -> io::Result<()> {
        let Some(mut rx) = self.rx_batch.take() else {
            return Ok(());
        };
        let mut total = 0usize;
        let mut drained = false;
        let mut res = Ok(());
        let in_trains = rx.stats.gro_segments;
        while total < MAX_READ_PER_PASS {
            match rx.fill(&self.sock) {
                Ok(0) => {
                    drained = true;
                    break;
                }
                Ok(n) => {
                    let strays = self.shard.as_ref().map_or(0, |l| l.strays);
                    for i in 0..n {
                        if let Some((from, slice)) = rx.item_mut(i) {
                            self.handle_incoming_dgram(now_us, from, slice);
                        }
                    }
                    if rx.has_trains() {
                        if let Some(link) = self.shard.as_mut() {
                            link.train_strays += link.strays - strays;
                        }
                    }
                    total += n;
                    if rx.drained() {
                        drained = true;
                        break;
                    }
                }
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
        // The poller is edge-triggered: only an empty queue re-arms it, so
        // the socket stays marked readable until a read comes back short.
        self.rx_ready = !drained;
        self.read_again = !drained && res.is_ok();
        if let Some(link) = self.shard.as_mut() {
            if link.dirty {
                link.post_all();
            }
            link.train_dgrams += rx.stats.gro_segments - in_trains;
            link.weigh_trains();
        }
        self.rx_batch = Some(rx);
        res
    }

    fn flush_pending(&mut self, now: u64) -> io::Result<()> {
        let entries = &mut self.slots;
        let result = self.outbox.flush(
            now,
            |packets| self.sender.submit(&self.sock, packets, now),
            |p, sent| {
                let Some(e) = entries.get_mut(p.owner) else {
                    return;
                };
                if e.local_id == p.id {
                    if sent {
                        e.sent += 1;
                    } else {
                        e.dropped += 1;
                    }
                }
            },
        );
        let flushed = result
            .as_ref()
            .copied()
            .unwrap_or_else(|_| self.outbox.deadline().is_none());
        if self.blocked == flushed {
            let interest = if flushed {
                Interest::READABLE
            } else {
                Interest::READABLE | Interest::WRITABLE
            };
            self.registry
                .reregister(&mut self.sock, self.token, interest)?;
            self.blocked = !flushed;
        }
        if let Err(e) = result {
            // A session's destination was refused: its datagrams are
            // dropped and counted, everything else went out. `service`
            // reports it when the pass is complete. (A refused handshake
            // datagram is not an error: see `Outbox::flush`.)
            self.send_error.get_or_insert(e);
        }
        Ok(())
    }

    fn stage(&mut self, idx: usize, now: u64) -> io::Result<()> {
        for _ in 0..MAX_SEND_PER_SESSION {
            if self.outbox.full() {
                self.flush_pending(now)?;
                if self.blocked {
                    break;
                }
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
            self.outbox.advance();
        }
        Ok(())
    }

    /// The earliest actionable deadline across the socket.
    pub fn next_timeout(&self, now: Instant) -> Option<Duration> {
        if self.read_again
            || self.shard_again
            || self.rx_batch.as_ref().is_some_and(|rx| rx.oversized())
            || self.hello_poll_again
            || !self.hello_fifo.is_empty()
            || !self.hello_done.is_empty()
            || !self.hello_replies.is_empty()
        {
            return Some(Duration::ZERO);
        }
        let t = self.now_us(now);
        let due = if self.due_now_live != 0 {
            Some(0)
        } else {
            self.deadlines.first().map(|&(d, _)| d)
        };
        // Writable readiness wakes the poller. Bound the fallback retry rate
        // when an immediately sendable packet is behind a blocked batch.
        let due = if self.blocked {
            due.map(|d| if d <= t { t.saturating_add(1_000) } else { d })
        } else {
            due
        };
        due.into_iter()
            .chain(self.outbox.deadline())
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

#[cfg(test)]
mod timer_index_tests {
    use super::*;

    fn engine_with(n: usize) -> (mio::Poll, Engine, Vec<usize>) {
        let poll = mio::Poll::new().unwrap();
        let mut eng =
            Engine::bind(poll.registry(), Token(0), "127.0.0.1:0".parse().unwrap(), false).unwrap();
        let cfg = SessionConfig {
            ring_slots: 64,
            ..SessionConfig::default()
        };
        let peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let slots = (0..n)
            .map(|_| {
                let id = eng.add_session(peer, cfg.clone(), None);
                eng.slot_of(id).unwrap()
            })
            .collect();
        (poll, eng, slots)
    }

    /// The earliest deadline the index reports, as `next_timeout` reads it.
    fn head(eng: &Engine) -> Option<u64> {
        if eng.due_now_live != 0 {
            Some(0)
        } else {
            eng.deadlines.first().map(|&(d, _)| d)
        }
    }

    /// Random schedules, removals and passes against a plain model (a map
    /// of slot to deadline): every pass must collect exactly the slots the
    /// model says are due, each once, requests for "now" in arrival order
    /// first, and the reported next deadline must be the model's minimum.
    #[test]
    fn timer_index_matches_a_plain_model() {
        let n = 48;
        let (_poll, mut eng, slots) = engine_with(n);
        let mut model: HashMap<usize, u64> = HashMap::new();
        let mut asked: Vec<usize> = Vec::new(); // "now" requests, in order
        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let mut now = 1_000u64;
        let (mut passes, mut collected) = (0, 0);
        for _ in 0..200_000 {
            let idx = slots[(next() % n as u64) as usize];
            match next() % 10 {
                0..=3 => {
                    eng.schedule(idx, Some(0));
                    if model.insert(idx, 0) != Some(0) {
                        asked.push(idx);
                    }
                }
                4..=6 => {
                    let d = now + 1 + next() % 300;
                    eng.schedule(idx, Some(d));
                    model.insert(idx, d);
                    asked.retain(|&i| i != idx);
                }
                7 => {
                    eng.schedule(idx, None);
                    model.remove(&idx);
                    asked.retain(|&i| i != idx);
                }
                _ => {
                    now += next() % 120;
                    eng.collect_due(now);
                    let got: Vec<usize> = eng.work.drain(..).collect();
                    let mut want: Vec<usize> = model
                        .iter()
                        .filter(|&(_, &d)| d <= now)
                        .map(|(&i, _)| i)
                        .collect();
                    let mut sorted = got.clone();
                    sorted.sort_unstable();
                    want.sort_unstable();
                    assert_eq!(sorted, want, "pass at {now}");
                    // Requests for "now" come first (a slot that asked,
                    // was rescheduled and asked again keeps its first place).
                    let mut first: Vec<usize> = got[..asked.len()].to_vec();
                    first.sort_unstable();
                    asked.sort_unstable();
                    assert_eq!(first, asked, "now-requests first");
                    for i in &got {
                        model.remove(i);
                        // Serving leaves the slot without a deadline until
                        // `refresh` schedules the next one.
                        assert_eq!(eng.slots[*i].due, None);
                    }
                    asked.clear();
                    passes += 1;
                    collected += got.len();
                    // A served slot asks for its next deadline (or none).
                    for i in got {
                        match next() % 4 {
                            0 => eng.schedule(i, None),
                            1 => {
                                eng.schedule(i, Some(0));
                                model.insert(i, 0);
                                asked.push(i);
                            }
                            _ => {
                                let d = now + 1 + next() % 300;
                                eng.schedule(i, Some(d));
                                model.insert(i, d);
                            }
                        }
                    }
                }
            }
            assert_eq!(head(&eng), model.values().min().copied());
            assert!(eng.deadlines.len() <= n && eng.due_now.len() <= n);
        }
        assert!(passes > 10_000 && collected > 50_000, "{passes} {collected}");
        // Every tree entry belongs to a live deadline once all is settled.
        eng.collect_due(u64::MAX);
        for i in eng.work.drain(..).collect::<Vec<_>>() {
            eng.schedule(i, None);
        }
        assert!(eng.deadlines.is_empty() && eng.due_now.is_empty());
        assert_eq!(eng.due_now_live, 0);
    }

    /// The slot table moves when it grows and is scanned on rare paths:
    /// keep an entry small, with the session behind a pointer.
    #[test]
    fn slot_entries_stay_small() {
        let slot = std::mem::size_of::<SlotEntry>();
        let session = std::mem::size_of::<Session>();
        println!("SlotEntry {slot} bytes, Session {session} bytes");
        assert!(slot <= 256, "SlotEntry is {slot} bytes");
        assert!(session > 8 * slot);
    }

    /// A session that asks for another turn while it is being served gets
    /// it on the next pass, not in the same one.
    #[test]
    fn asking_again_during_a_pass_waits_for_the_next_pass() {
        let (_poll, mut eng, slots) = engine_with(3);
        for &idx in &slots {
            eng.schedule(idx, Some(0));
        }
        eng.collect_due(10);
        let mut served = Vec::new();
        while let Some(idx) = eng.work.pop_front() {
            served.push(idx);
            eng.schedule(idx, Some(0)); // standing backlog
        }
        assert_eq!(served, slots);
        assert!(eng.work.is_empty());
        assert_eq!(eng.due_now_live, 3);
        eng.collect_due(10);
        assert_eq!(eng.work.drain(..).collect::<Vec<_>>(), slots);
    }

    /// The index as it was before `due_now`: every request, "now"
    /// included, goes through the tree. Kept as the yardstick for the
    /// timing below.
    fn plain_schedule(eng: &mut Engine, idx: usize, due: Option<u64>) {
        let e = &mut eng.slots[idx];
        if e.due == due {
            return;
        }
        if let Some(old) = e.due {
            eng.deadlines.remove(&(old, idx));
        }
        e.due = due;
        if let Some(d) = due {
            eng.deadlines.insert((d, idx));
        }
    }

    fn plain_collect_due(eng: &mut Engine, now: u64) {
        while let Some(&(due, idx)) = eng.deadlines.first() {
            if due > now {
                break;
            }
            eng.deadlines.pop_first();
            eng.slots[idx].due = None;
            eng.work.push_back(idx);
        }
    }

    /// What one pass does to the index for each active session: marked due
    /// at once (a datagram arrived or a unit was queued), collected, then
    /// given its next deadline. `moves`: the deadline is a new one after
    /// every turn (a pacing sender); otherwise it changes on one turn in
    /// ten (a receiver between feedback ticks). Prints the cost of the
    /// plain tree and of the index in use, measured alternately; run with
    /// `--ignored --nocapture`.
    #[test]
    #[ignore = "timing"]
    fn timer_index_cost_per_session_pass() {
        for moves in [true, false] {
            for n in [256usize, 2_048, 16_384] {
                let (_p1, mut plain, slots) = engine_with(n);
                let (_p2, mut eng, slots2) = engine_with(n);
                assert_eq!(slots, slots2);
                for (k, &idx) in slots.iter().enumerate() {
                    plain_schedule(&mut plain, idx, Some(1_000_000 + k as u64 * 7));
                    eng.schedule(idx, Some(1_000_000 + k as u64 * 7));
                }
                let rounds = (2_000_000 / n).max(20) as u64;
                let next_due = |now: u64, round: u64, idx: usize| {
                    let tick = if moves { now } else { now - (round % 10) * 1_000 };
                    tick + 20_000 + (idx as u64 * 37) % 4_096
                };
                let (mut best_plain, mut best) = (f64::MAX, f64::MAX);
                for rep in 0..5u64 {
                    let base = 2_000_000 + rep * rounds * 1_000;
                    let t = Instant::now();
                    for round in 0..rounds {
                        let now = base + round * 1_000;
                        for &idx in &slots {
                            plain_schedule(&mut plain, idx, Some(0));
                        }
                        plain_collect_due(&mut plain, now);
                        while let Some(idx) = plain.work.pop_front() {
                            plain_schedule(&mut plain, idx, Some(next_due(now, round, idx)));
                        }
                    }
                    let per = t.elapsed().as_nanos() as f64 / (rounds as usize * n) as f64;
                    best_plain = best_plain.min(per);
                    let t = Instant::now();
                    for round in 0..rounds {
                        let now = base + round * 1_000;
                        for &idx in &slots {
                            eng.schedule(idx, Some(0));
                        }
                        eng.collect_due(now);
                        while let Some(idx) = eng.work.pop_front() {
                            eng.schedule(idx, Some(next_due(now, round, idx)));
                        }
                    }
                    let per = t.elapsed().as_nanos() as f64 / (rounds as usize * n) as f64;
                    best = best.min(per);
                }
                println!(
                    "timer index, {n} sessions, deadline {}: plain tree {best_plain:.1} ns, in use {best:.1} ns per session-pass",
                    if moves { "moves every turn" } else { "moves 1 turn in 10" }
                );
            }
        }
    }
}

#[cfg(test)]
mod service_error_tests {
    use super::*;

    /// A receive error and a refused send in one pass: the receive error
    /// is returned and the send error is kept for the next pass, not lost.
    #[test]
    fn send_error_survives_a_pass_that_reports_a_receive_error() {
        let rx = || io::Error::from(io::ErrorKind::ConnectionReset);
        let tx = || io::Error::from(io::ErrorKind::PermissionDenied);
        let mut pending = Some(tx());
        let e = pass_result(Some(rx()), &mut pending).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
        assert!(pending.is_some(), "the send error was discarded");
        let e = pass_result(None, &mut pending).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(pending.is_none());
        assert!(pass_result(None, &mut pending).is_ok());
        let e = pass_result(Some(rx()), &mut pending).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
    }

    const ANY: &str = "127.0.0.1:0";

    fn engine(poll: &mio::Poll, token: usize) -> Engine {
        Engine::bind(poll.registry(), Token(token), ANY.parse().unwrap(), false).unwrap()
    }

    /// A real post-quantum ClientHello, captured from a caller engine that
    /// was pointed at a plain socket.
    fn captured_hello(cfg: &SessionConfig) -> Vec<u8> {
        let fake = std::net::UdpSocket::bind(ANY).unwrap();
        fake.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let poll = mio::Poll::new().unwrap();
        let mut caller = engine(&poll, 2);
        caller.connect(Instant::now(), fake.local_addr().unwrap(), cfg.clone());
        let mut buf = [0u8; 2048];
        let n = fake.recv(&mut buf).expect("the hello leaves inside connect()");
        buf[..n].to_vec()
    }

    /// A ClientHello whose source address cannot be answered (the
    /// broadcast address here; UDP source port 0 does the same on Linux
    /// and needs a raw socket, see `tests/engine_io.rs`). The datagram is
    /// handed to the engine as if it had been read: the session is
    /// accepted, the ServerHello is refused by the kernel, and `service`
    /// still returns `Ok`, as do the passes that answer the caller's
    /// retransmits.
    #[test]
    fn hello_from_an_unanswerable_address_is_not_a_service_error() {
        let cfg = SessionConfig::default();
        let poll = mio::Poll::new().unwrap();
        let mut lst = engine(&poll, 1);
        lst.set_listen_config(cfg.clone());
        let mut hello = captured_hello(&cfg);
        let from: SocketAddr = "255.255.255.255:9".parse().unwrap();
        let now = Instant::now();
        let now_us = lst.now_us(now);
        lst.handle_incoming_dgram(now_us, from, &mut hello);
        lst.service(now).expect("a refused ServerHello is not an error");
        assert!(lst.pop_accepted().is_some());
        let st = lst.io_stats();
        assert_eq!((st.hello_accepted, st.send_packets), (1, 0), "{st:?}");
        assert!(st.send_syscalls >= 1, "the reply was attempted: {st:?}");
        for _ in 0..3 {
            lst.handle_incoming_dgram(now_us, from, &mut hello);
            lst.service(now).expect("nor is a refused retransmit reply");
        }
        assert_eq!(lst.io_stats().send_packets, 0);
    }
}
