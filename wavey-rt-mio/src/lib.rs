//! Non-blocking single-threaded UDP transport engine for `wavey-rt`.
//!
//! Architecture borrowed from `srt-rs` v2 and `rist-rs`:
//! - **Feistel-permuted 30-bit Connection IDs** for O(1) slab demux without
//!   hash maps and unpredictable IDs on the wire.
//! - **Direct Linux `recvmmsg(64)` / `sendmmsg(64)`** batching
//!   (zero wrapper overhead, zero per-call heap allocations), with clean
//!   portable fallback on macOS/BSD.
//! - **io_uring on Linux** for engines that wait by themselves
//!   ([`Engine::open`] + [`Engine::turn`]), if they ask for it
//!   ([`IoBackend::Uring`]): one `io_uring_enter` sends and sleeps. (On 64-bit
//!   little-endian processors: see [Systems](#systems).)
//! - **1-RTT `ClientHello` ↔ `ServerHello` connection setup** with automatic
//!   RTT seeding from packet 1 and idempotent retransmission handling.
//! - **Zero-copy `recv_packet_with`** straight out of `wavey-rt-core`.
//!
//! An engine waits by itself ([`Engine::open`]), in a [`Poll`] with others
//! ([`Engine::bind`]), or in an event loop of another crate (next section).
//! The pollers and the system calls are this crate's own; it depends on
//! nothing but `wavey-rt-core`.
//!
//! # In a `mio` event loop
//!
//! On Linux, Android, Apple's systems and the BSDs, and from `mio` 1.2 on,
//! `bind` takes a `&mio::Registry` and a `mio::Token` as they are (see
//! [`AsPoll`]). The rest differs a little:
//!
//! * whose event it is: `event.token().0 == engine.token().0`;
//! * to wake the engine: `EngineWaker::from_fn(move || waker.wake())` with
//!   mio's `Waker` ([`EngineWaker::from_fn`]);
//! * to wait to the nanosecond: `waiter.wait(&mut poll.registry(), ..)`
//!   ([`Waiter::wait`]).
//!
//! On Windows, illumos and Solaris an engine cannot join a `mio` poll. Let it
//! wait by itself on a thread of its own, or move the loop to this crate's
//! [`Poll`]. That, [`Events`], [`Event`], [`Interest`], [`Registry`],
//! [`Token`] and [`Waker`] go by the names they have in `mio` and are used
//! the same way; mio's `event::Source`, priority events,
//! `Event::is_write_closed` and `Events::capacity` have no counterpart here.

//!
//! # Systems
//!
//! | | waits with | batches and trains (GSO, GRO) | io_uring |
//! |---|---|---|---|
//! | Linux, 64-bit little-endian | `epoll` | yes | if asked for |
//! | Linux, 32-bit or big-endian | `epoll` | yes | no |
//! | Android | `epoll` | yes | no |
//! | Apple's systems, the BSDs | `kqueue` | no | no |
//! | Windows, illumos, Solaris | `WSAPoll`, `ppoll` | no | no |
//!
//! What goes on the wire is the same on all of them.
//!
//! **Linux on 32-bit and on big-endian processors.** The ring writes the
//! kernel's structs as 64-bit little-endian systems have them, so elsewhere
//! `uring::probe` reports it as not available, and an engine that asks for it
//! ([`IoBackend::Uring`], or `WAVEY_RT_ENGINE_IO=uring`) is refused with
//! [`io::ErrorKind::Unsupported`], as on a kernel without it. On 32-bit ones
//! [`Waiter::for_poll`] is [`Waiter::new`]: each sleep starts a timeout of its
//! own. Everything else is there.
//!
//! How far that has been tried: the tests run on 32-bit x86, and on x32 (x86-64
//! with 32-bit pointers), where Rust's standard library cannot catch a panic:
//! it ends the program. ARMv7 and s390x have only been emulated by QEMU, with
//! kernels of their own; a few tests that count turns or measure time fail
//! there. POWER and SPARC64 have been compiled, and the declarations of the C
//! library compared with its headers, as for all of these.
//! `scripts/linux_32_bit.sh` runs the tests on 32-bit x86, and says what to
//! mind on other processors.
//!
//! The processor needs 64-bit atomic integers. 32-bit POWER, MIPS, RISC-V and
//! SPARC and ARM before version 6 have none, and the crate does not build
//! there; `wavey-rt-core`, which does no I/O, needs none.

#[cfg(not(target_has_atomic = "64"))]
compile_error!(
    "wavey-rt-mio counts in 64-bit atomic integers (`AtomicU64`), which this processor does not \
     have; wavey-rt-core builds without them"
);

mod admission;
mod ahead;
#[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
mod alarm;
#[cfg(all(test, target_os = "linux"))]
mod alone;
mod batch;
mod feedback_wait;
mod held;
mod jobs;
/// Shared with `wavey-rt`, the tests and the lab programs; not part of the
/// public interface.
#[doc(hidden)]
pub mod os;
mod portion;
mod punctual;
/// Shared with `wavey-rt`; not part of the public interface.
#[doc(hidden)]
pub mod queue;
#[cfg(target_os = "linux")]
mod ring_io;
mod tidy;
#[cfg(target_os = "linux")]
pub mod uring;

pub use admission::AdmissionLimits;
pub use batch::{Ready, WaitStats, Waiter};
pub use feedback_wait::FeedbackWait;
#[doc(hidden)]
pub use feedback_wait::Gate;
/// The engine's receive batch, for the lab programs in `examples/` that
/// drive sessions without an engine. Not a stable interface.
#[doc(hidden)]
pub use batch::RecvBatch;
pub use os::{AsPoll, Event, Events, Interest, Poll, Registry, Token, Waker};

use admission::{Admission, Opening, Standing};
use ahead::DISTANCE;
use held::{Held, Media};
use jobs::Jobs;
use os::udp::{self, Buffer};
use punctual::Punctual;
use queue::{bounded, Doorbell, Receiver, Sender};
use std::collections::{hash_map::RandomState, BTreeSet, HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::TrySendError;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{
    CommonHeader, HandshakeKind, HandshakePayload, PacketType, COMMON_HDR_LEN,
    HANDSHAKE_PAYLOAD_LEN,
};
use wavey_rt_core::{
    hybrid_encapsulate, Arrival, DeliveredPacket, FecMode, HybridKeypair, Priority, SendError,
    Session, SessionConfig, SessionStats, MLKEM768_CT_LEN, MLKEM768_EK_LEN,
};

/// Receive memory that could be freed may wait this long for another timer.
const RECLAIM_WAITS_US: u64 = 1_000_000;

/// Wait for readiness or a pacing deadline. On Linux, [`Poll::poll`] rounds
/// positive waits up to a millisecond; this does not. It is one system call,
/// `epoll_pwait2` (two where that is missing, see [`Waiter`]).
pub fn poll_deadline(poll: &mut Poll, events: &mut Events, wait: Duration) -> io::Result<()> {
    events.collect(poll.handle(), Some(wait)).1
}

/// Default UDP socket buffer size (32 MiB to match transport-bench high-rate 4K).
pub const DEFAULT_UDP_BUF_BYTES: usize = 32 * 1024 * 1024;

/// Where a datagram of `path` goes, `peer` if the session has no such path.
/// (By reference: handed on by value, an address is written to the stack in two
/// halves and read back at once in two others, for which the processor has to
/// wait: some 15 cycles for each datagram on a Zen 5, of 800 in all.)
#[inline(always)]
fn destination<'a>(s: &'a mut Session, path: u8, peer: &'a SocketAddr) -> &'a SocketAddr {
    let mut paths = s.paths_mut().paths().iter();
    paths.find(|p| p.id == path).map_or(peer, |p| &p.peer)
}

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

/// Laid out by use: finding a datagram's session, checking its address and
/// scheduling its turn read the first two of three cache lines
/// ([`HOT_LINES`](Self::HOT_LINES)).
#[repr(C, align(64))]
struct SlotEntry {
    /// Boxed: a slot is under 200 bytes, so growing or scanning the slot
    /// table does not move or touch 2.8 KB of session state per entry.
    session: Option<Box<Session>>,
    peer: SocketAddr,
    local_id: u32,
    peer_id: u32,
    gen: u16,
    connected: bool,
    /// The peer has not shown yet that it is the right one: the slot takes
    /// the paths in `admission` instead of the ones here. False means
    /// connected and confirmed.
    unsettled: bool,
    /// An entry for this slot is in `Engine::due_now` (at most one).
    in_now: bool,
    /// Where the session's received media is listed.
    media: Media,
    is_caller: bool,
    /// The application has queued media on this session: its turns send, and
    /// not feedback only.
    sends: bool,
    standing: Standing,
    /// `Silent`, and counts as a new caller.
    fresh: bool,
    // Line 2.
    /// When this session wants a turn: `Some(0)` is "on the next pass".
    due: Option<u64>,
    /// The key of this slot's entry in `Engine::deadlines`, if it has one.
    /// It equals `due` for a future deadline; while the slot is due at once
    /// (or being served) it may still hold the previous deadline.
    in_tree: Option<u64>,
    sent: u64,
    dropped: u64,
    rejected: u64,
    // Less often.
    /// [`Engine::pop_accepted`] has returned this session or will; and it
    /// has, and will or did once more (a single-place listener).
    told: bool,
    told_again: bool,
    strikes: u8,
    /// An entry for this slot is in `Engine::hello_replies`.
    hs_reply_due: bool,
    /// The caller proved it holds the session keys: `pqc_reply` was freed.
    pqc_confirmed: bool,
    /// A caller's last ClientHello left; a listener's session was accepted.
    last_hs_us: u64,
    /// Listener side: the tag of the hello the session was made from (see
    /// [`HelloKey`]).
    hello_tag: u32,
    /// Listener side: the timestamp of the newest retransmitted ClientHello
    /// this turn read for the session; its ServerHello echoes it.
    hs_reply_ts32: u32,
    /// A caller's side of the handshake, with the ephemeral X25519 +
    /// ML-KEM-768 key pair: dropped once the peer is confirmed.
    opening: Option<Box<Opening>>,
    /// Listener side of a post-quantum handshake: the ServerHello's key
    /// share, kept while the caller may still ask for it again (see
    /// [`ServerPqc`]; read it through [`SlotEntry::pqc`]).
    pqc_reply: Option<Box<PqcReply>>,
    /// Bytes sent to an accepted session before it was proven, since when
    /// (0: none), and since when it may not be sent more (0: it may).
    spent: u64,
    media_since_us: u64,
    closed_since_us: u64,
    /// For the check that the peer still answers: `sent + dropped` at the
    /// last look, and how many looks in a row it had not (`strikes`).
    watch_sent: u64,
}

const _: () = {
    use std::mem::offset_of;
    assert!(offset_of!(SlotEntry, due) == 64 || cfg!(not(target_pointer_width = "64")));
    assert!(offset_of!(SlotEntry, rejected) + 8 <= 64 * SlotEntry::HOT_LINES);
    assert!(size_of::<SlotEntry>() == 192 || cfg!(not(target_pointer_width = "64")));
};

/// `(x25519_pub, mlkem768_ct)` of a post-quantum ServerHello: one
/// allocation of 1,120 bytes.
type PqcReply = ([u8; 32], [u8; MLKEM768_CT_LEN]);

/// What a listener session keeps to answer a retransmitted ClientHello
/// (a view of `SlotEntry::pqc_reply` and `SlotEntry::pqc_confirmed`, which
/// take 9 bytes of the slot instead of the 48 an owning enum would).
enum ServerPqc<'a> {
    /// Not a post-quantum listener session (pre-shared keys, a caller, a
    /// static pairing): a retransmitted hello gets the signed plain
    /// ServerHello, rebuilt from the session configuration.
    Never,
    /// The key share of the ServerHello that was sent, so a retransmitted
    /// ClientHello gets the same bytes again (1,088 bytes of ciphertext,
    /// held only until the caller is confirmed).
    Cached(&'a [u8; 32], &'a [u8; MLKEM768_CT_LEN]),
    /// The caller has sent a packet that passed AEAD verification, so it
    /// holds the session keys and therefore received the ServerHello: the
    /// ciphertext is freed. A ClientHello copy that still turns up is a
    /// stale duplicate and gets no answer (never the plain hello, which
    /// such a session cannot sign).
    Confirmed,
}

impl SlotEntry {
    const HOT_LINES: usize = 2;

    fn vacant(gen: u16, peer: SocketAddr) -> Self {
        Self {
            gen,
            local_id: 0,
            peer_id: 0,
            peer,
            connected: false,
            is_caller: false,
            sends: false,
            unsettled: false,
            standing: Standing::Own,
            fresh: false,
            told: false,
            told_again: false,
            last_hs_us: 0,
            hello_tag: 0,
            hs_reply_ts32: 0,
            hs_reply_due: false,
            opening: None,
            pqc_reply: None,
            pqc_confirmed: false,
            session: None,
            due: None,
            in_tree: None,
            in_now: false,
            media: Media::None,
            sent: 0,
            dropped: 0,
            rejected: 0,
            spent: 0,
            media_since_us: 0,
            closed_since_us: 0,
            watch_sent: 0,
            strikes: 0,
        }
    }

    /// Prepares a free slot for its next session.
    fn reuse(&mut self, peer: SocketAddr) {
        self.peer = peer;
        self.hello_tag = 0;
        self.opening = None;
        self.pqc_reply = None;
        self.pqc_confirmed = false;
        self.hs_reply_due = false;
        self.sends = false;
        self.sent = 0;
        self.dropped = 0;
        self.rejected = 0;
        self.spent = 0;
        self.media_since_us = 0;
        self.closed_since_us = 0;
    }

    /// Notes what the datagram the session has just taken shows about its
    /// paths: it came from `from`, which is (`known`) or is not the address
    /// of the path it names. True if path 0 is now at another address than
    /// `peer` ([`Engine::move_peer`]).
    ///
    /// Only the peer's newest datagram says where it is now: a recorded one
    /// can be sent again from anywhere. A probe carries no tag and moves
    /// nothing, but it does show that the path it came over is up: when the
    /// peer's feedback takes another path, probes are all that path 0
    /// carries.
    #[inline(always)]
    fn follow(&mut self, common: &CommonHeader, from: SocketAddr, known: bool, now: u64) -> bool {
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        let arrival = s.last_arrival();
        let moved = arrival == Arrival::Newest;
        let up = arrival == Arrival::Late || common.pkt_type == PacketType::PathProbe;
        if moved || (known && up) {
            s.paths_mut().on_rx(common.path_id, from, now);
        }
        moved && common.path_id == 0 && self.peer != from
    }

    /// The listener's post-quantum handshake state.
    #[inline]
    fn pqc(&self) -> ServerPqc<'_> {
        match &self.pqc_reply {
            Some(reply) => ServerPqc::Cached(&reply.0, &reply.1),
            None if self.pqc_confirmed => ServerPqc::Confirmed,
            None => ServerPqc::Never,
        }
    }
}

/// Non-blocking single-threaded `wavey-rt` Engine managing a UDP socket and
/// up to tens of thousands of concurrent sessions on one event loop.
///
/// `Engine` is `Send` and `Sync` on every platform: it can be built on one
/// thread and moved to its I/O thread, and held in shared state. Everything
/// that does work takes `&mut self`, so sharing one engine between threads
/// means a lock around it; for parallelism use one engine per thread
/// ([`ShardGroup`]).
pub struct Engine {
    epoch: Instant,
    feistel: Feistel30,
    /// The socket's registration with a poll: the caller's, or the engine's
    /// own (`own`). `None` for an engine that waits in its ring. (Ahead of
    /// the socket, so that it ends first.)
    registry: Option<os::Member>,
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
    /// Listener-side sessions by the hello they were made from: finds the
    /// session a retransmitted ClientHello belongs to without a scan.
    hello_index: HashMap<HelloKey, HelloSlot>,
    /// For [`hello_tag`].
    hello_secret: [u64; 2],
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
    hello_worker: Option<HelloDesk>,
    hello_per_turn: u32,
    hello_budget_us: u32,
    hello_queue_cap: usize,
    hello_stats: HelloStats,
    /// Sessions whose peer has yet to prove itself, and the limits on them.
    adm: Admission,
    accepted: VecDeque<u32>,
    /// Sessions to visit for media.
    ready: VecDeque<usize>,
    /// The others that have some.
    held: Held,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    punctual: Punctual,
    /// Future deadlines, `(due, slot)`: one entry per slot at most.
    deadlines: BTreeSet<(u64, usize)>,
    /// Slots that asked for a turn on the next pass, in arrival order.
    /// "Run me now" is the common request (a datagram arrived, a unit was
    /// queued), so it costs a flag and a push instead of tree operations.
    due_now: VecDeque<usize>,
    /// Slots in `due_now` whose `due` is still `Some(0)`.
    due_now_live: usize,
    /// The last pass has left reports to this one (see `portion`).
    left: bool,
    /// What it left them for has not been read yet.
    unread: bool,
    /// [`Engine::set_arrivals_among_reports`].
    portions: Option<bool>,
    work: VecDeque<usize>,
    /// How many sessions the datagrams that arrive are for.
    mix: ahead::Mix,
    outbox: batch::Outbox,
    sender: Box<batch::Sender>,
    /// The engine's own poll, for one built by [`Engine::open`] on the
    /// epoll backend.
    own: Option<Box<OwnPoll>>,
    /// The io_uring backend, when this engine uses it.
    #[cfg(target_os = "linux")]
    ring: Option<Box<ring_io::RingIo>>,
    /// True for an engine on the io_uring backend (never elsewhere).
    ring_mode: bool,
    /// Handshake datagrams leave with a plain send instead of being
    /// staged for the ring (only inside `connect`).
    hello_direct: bool,
    /// Times a pass served a session that holds received media: each may
    /// have made some of it deliverable (a playout time was reached).
    media_ticks: u64,
    blocked: bool,
    /// [`Engine::shutdown`] was called.
    shut: bool,
    /// [`Engine::service`] read new media or accepted a session on an engine
    /// with its own wait (`Engine::open`). The next [`Engine::turn`] returns
    /// immediately while that work is still uncollected instead of sleeping
    /// over it.
    service_unread: bool,
    read_again: bool,
    /// Consecutive `drain_rx` calls that hit the read cap without draining
    /// the socket. Under sustained loopback overload this lifts the local
    /// read cap to `MAX_READ_PER_PASS` until the socket drains, matching the
    /// epoll backend's overload batching without changing single-burst timing.
    rx_backlog: u8,
    /// Datagrams one pass reads at most (or a batch more).
    read_most: usize,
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
    /// See [`EngineConfig::feedback_wait_us`].
    quiet: feedback_wait::Quiet,
    tidy: tidy::Tidy,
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

/// Identity of a caller's handshake: its source address, the conn id it
/// chose for itself, and a tag of the keys it offers (0 with pre-shared
/// keys and in static pairings). Retransmitted hellos carry the same three;
/// one with other keys is another caller's and gets a session of its own.
type HelloKey = (SocketAddr, u32, u32);

/// The tag of the keys in a hello. It is taken of every hello a stranger
/// sends, so it is one multiplication for sixteen bytes and not the hash of
/// a `HashMap`, which costs several times as much; a plain loop, because
/// tests run without optimisation too. Nobody who does not know `k`, random
/// numbers of the engine's, can aim at the tag of another hello.
fn hello_tag(k: [u64; 2], x25519: &[u8; 32], ek: &[u8]) -> u32 {
    let mut h = k[0];
    for part in [x25519.as_chunks::<16>().0, ek.as_chunks::<16>().0] {
        let mut i = 0;
        while i < part.len() {
            let w = u128::from_le_bytes(part[i]);
            let (a, b) = (h ^ w as u64, k[1] ^ (w >> 64) as u64);
            let p = (a as u128).wrapping_mul(b as u128);
            h = p as u64 ^ (p >> 64) as u64;
            i += 1;
        }
    }
    h as u32
}

const _: () = assert!(MLKEM768_EK_LEN.is_multiple_of(16));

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

/// Server half of the hybrid key exchange.
type Encapsulated = ([u8; 32], Box<[u8; MLKEM768_CT_LEN]>, wavey_rt_core::SessionCrypto);

struct HelloJob {
    key: HelloKey,
    client_x: [u8; 32],
    boxes: HelloBoxes,
    reply: Arc<HelloInbox>,
}

/// The engine's memory for a job. It goes to the worker and comes back:
/// to free memory of another thread can be to wait for that thread, when it
/// was stopped in the allocator.
struct HelloBoxes {
    ek: Box<[u8; MLKEM768_EK_LEN]>,
    ct: Box<[u8; MLKEM768_CT_LEN]>,
}

struct HelloDone {
    key: HelloKey,
    /// `None`: the caller's key material was rejected.
    result: Option<([u8; 32], wavey_rt_core::SessionCrypto)>,
    boxes: HelloBoxes,
}

/// Where the worker leaves results for one engine. The key material in a
/// queued result is wiped when it is dropped (`SessionCrypto`'s `Drop`),
/// used or not.
struct HelloInbox {
    done: Sender<HelloDone>,
    /// Rung by the worker after a push; the engine checks it once per turn
    /// and looks at the queue only when it rang.
    bell: Doorbell,
    waker: EngineWaker,
}

/// An engine's side of its handshake worker.
struct HelloDesk {
    worker: HandshakeWorker,
    inbox: Arc<HelloInbox>,
    done: Receiver<HelloDone>,
    /// Jobs submitted whose results have not been taken from `done`: kept
    /// to its capacity, so a worker always has room for its result and
    /// one engine that stands still holds up no other.
    out: usize,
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
    jobs: Arc<Jobs<HelloJob>>,
}

impl std::fmt::Debug for HandshakeWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HandshakeWorker")
    }
}

impl HandshakeWorker {
    /// Starts `threads` worker threads (at least one) behind a bounded
    /// queue of `queue` jobs (rounded up to a power of two). An engine
    /// never blocks on that queue, nor on a worker: when it is full the
    /// hello is handled on the I/O thread under the budget.
    pub fn spawn(threads: usize, queue: usize) -> io::Result<Self> {
        let jobs = Jobs::spawn("wavey-rt-hs", threads, queue, || (), Self::run)?;
        Ok(Self {
            jobs: Arc::new(jobs),
        })
    }

    fn run(job: HelloJob) {
        let mut boxes = job.boxes;
        let result =
            hybrid_encapsulate(&job.client_x, &boxes.ek, None).map(|(srv_x, ct, crypto)| {
                *boxes.ct = ct;
                (srv_x, crypto)
            });
        let mut done = HelloDone {
            key: job.key,
            result,
            boxes,
        };
        // The engine sees to it that there is room (`HelloDesk::out`); if
        // there were none it would be this thread that waits.
        while let Err(TrySendError::Full(back)) = job.reply.done.try_send(done) {
            done = back;
            std::thread::yield_now();
        }
        // One wake per batch of results, not one per result.
        if job.reply.bell.ring() {
            let _ = job.reply.waker.wake();
        }
    }
}

/// Most datagrams in one [`ForwardBatch`].
const FORWARD_BATCH: usize = 64;
/// Batches a shard's mailbox holds before further ones are dropped.
const FORWARD_QUEUE: usize = 256;
/// Emptied batches that wait for the shard that made them, at most.
const FORWARD_SPENT: usize = 64;

/// Datagrams one shard read from the shared port for another shard.
struct ForwardBatch {
    /// The shard that made it, reuses it and in the end frees it.
    home: u32,
    data: Vec<u8>,
    /// Source address, offset into `data`, length.
    items: Vec<(SocketAddr, u32, u16)>,
}

impl ForwardBatch {
    const fn new(home: u32) -> Self {
        Self {
            home,
            data: Vec::new(),
            items: Vec::new(),
        }
    }
}

struct ShardMailbox {
    tx: Sender<ForwardBatch>,
    /// Where the owner's own batches come back to.
    spent: Sender<ForwardBatch>,
    /// Rung by a sender after it queued a batch: the first to ring fires
    /// the waker. Answered by the owner before it empties the queue.
    bell: Doorbell,
    /// The owner's waker, known once its engine was built.
    waker: OnceLock<EngineWaker>,
}

/// What [`ShardGroup::bind`] prepared for a shard no engine has taken yet.
struct ShardSeat {
    socket: UdpSocket,
    tuning: SocketTuning,
    inbox: Receiver<ForwardBatch>,
    spent: Receiver<ForwardBatch>,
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
    /// A lock each: engines are built side by side without waiting.
    seats: Box<[Mutex<Option<ShardSeat>>]>,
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
/// # use wavey_rt_mio::{EngineConfig, Poll, ShardGroup, Token, Waiter, Waker};
/// # fn main() -> std::io::Result<()> {
/// let group = ShardGroup::bind("0.0.0.0:7000".parse().unwrap(), 4, &EngineConfig::default())?;
/// for index in 0..group.count() {
///     let group = group.clone();
///     std::thread::spawn(move || -> std::io::Result<()> {
///         let mut poll = Poll::new()?;
///         let waker = Arc::new(Waker::new(poll.registry(), Token(1))?);
///         let mut engine = group.engine(index, poll.registry(), Token(0), waker)?;
///         let mut waiter = Waiter::for_poll(&poll, 64);
///         loop {
///             let now = std::time::Instant::now();
///             let wait = engine.next_timeout(now);
///             waiter.wait(&mut poll, engine.prepare_wait(wait))?;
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
            local_addr = socket.local_addr()?;
            let (tx, inbox) = bounded(FORWARD_QUEUE);
            let (spent_tx, spent) = bounded(FORWARD_SPENT);
            seats.push(ShardSeat {
                socket,
                tuning,
                inbox,
                spent,
            });
            mailboxes.push(ShardMailbox {
                tx,
                spent: spent_tx,
                bell: Doorbell::new(),
                waker: OnceLock::new(),
            });
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let kernel = {
            let socket = &seats[0].socket;
            // One socket gets everything anyway (and may not have a steering
            // group yet: a second socket on the port creates it).
            config.shard_kernel_steering
                && (count == 1
                    || batch::attach_conn_id_steering(
                        socket,
                        count as u32,
                        HELLO_KEY_OFFSET as u32,
                    )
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
            seats: seats.into_iter().map(|seat| Mutex::new(Some(seat))).collect(),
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
    /// thread's poll. `waker` (an `Arc<Waker>`, or any other
    /// [`EngineWaker`]) must wake that poll: other shards fire it after
    /// forwarding datagrams to this one.
    pub fn engine(
        &self,
        index: usize,
        registry: &(impl AsPoll + ?Sized),
        token: impl Into<usize>,
        waker: impl Into<EngineWaker>,
    ) -> io::Result<Engine> {
        let seat = self.take_seat(index)?;
        let _ = self.0.mailboxes[index].waker.set(waker.into());
        let link = self.link(index, seat.inbox, seat.spent);
        Engine::from_socket(
            WaitSource::Caller(registry.handle(), Token(token.into())),
            seat.socket,
            seat.tuning,
            &self.0.config,
            Some(link),
        )
    }

    /// Builds the engine of shard `index` (once per index) as an engine
    /// that waits by itself, like [`Engine::open`]: drive it with
    /// [`Engine::turn`] on the thread that is to own the shard. The other
    /// shards wake it through its own [`Engine::waker`] after forwarding
    /// datagrams to it.
    pub fn open_engine(&self, index: usize) -> io::Result<Engine> {
        let seat = self.take_seat(index)?;
        let link = self.link(index, seat.inbox, seat.spent);
        let engine = Engine::from_socket(
            WaitSource::Own,
            seat.socket,
            seat.tuning,
            &self.0.config,
            Some(link),
        )?;
        if let Some(waker) = engine.waker() {
            let _ = self.0.mailboxes[index].waker.set(waker);
        }
        Ok(engine)
    }

    /// The seat is somebody else's when its lock is taken.
    fn take_seat(&self, index: usize) -> io::Result<ShardSeat> {
        self.0
            .seats
            .get(index)
            .and_then(|seat| seat.try_lock().ok()?.take())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "no such shard, or its engine was already built",
                )
            })
    }

    fn link(
        &self,
        index: usize,
        inbox: Receiver<ForwardBatch>,
        spent: Receiver<ForwardBatch>,
    ) -> Box<ShardLink> {
        let count = self.count();
        Box::new(ShardLink {
            group: Arc::clone(&self.0),
            index: index as u32,
            count: count as u32,
            inbox,
            spent,
            out: (0..count).map(|_| ForwardBatch::new(index as u32)).collect(),
            dirty: false,
            forwarded: 0,
            received: 0,
            dropped: 0,
            strays: 0,
            gro: GRO_OPEN,
            gro_retry_at: 0,
            train_dgrams: 0,
            train_strays: 0,
        })
    }
}

/// An engine's membership of a [`ShardGroup`].
struct ShardLink {
    group: Arc<ShardShared>,
    index: u32,
    count: u32,
    inbox: Receiver<ForwardBatch>,
    /// This shard's batches that others have emptied.
    spent: Receiver<ForwardBatch>,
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
        let next = self.spent.try_recv();
        // One more is freed, so that they do not pile up.
        drop(self.spent.try_recv());
        let next = next.unwrap_or(ForwardBatch::new(self.index));
        let batch = std::mem::replace(&mut self.out[to], next);
        let n = batch.items.len() as u64;
        let mailbox = &self.group.mailboxes[to];
        match mailbox.tx.try_send(batch) {
            Ok(()) => {
                self.forwarded += n;
                if mailbox.bell.ring() {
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

    /// Sends an emptied batch back to the shard that made it.
    fn give_back(&self, mut batch: ForwardBatch) {
        batch.data.clear();
        batch.items.clear();
        // (No room: it is freed here.)
        let _ = self.group.mailboxes[batch.home as usize].spent.try_send(batch);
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
) -> io::Result<(UdpSocket, SocketTuning)> {
    let v4 = bind_addr.is_ipv4();
    let share_port = |socket: &UdpSocket| {
        if reuse_port {
            let _ = udp::share_port(socket);
        }
    };
    let socket = udp::bind(bind_addr, |socket| {
        // With the option on, Linux may answer a bind to port 0 with a port
        // that another sharing socket of the same user holds, and split its
        // datagrams between the two. So a free port is asked for without it.
        if bind_addr.port() != 0 {
            share_port(socket);
        }
        size_buffers(socket, config.force_send_buffer);
        // Opt-in options: best effort, the readback below says what took.
        if let Some(tos) = config.tos {
            let _ = udp::set_tos(socket, v4, tos);
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if config.busy_poll_us != 0 {
            let _ = batch::set_busy_poll(socket, config.busy_poll_us);
        }
    })?;
    if bind_addr.port() == 0 {
        share_port(&socket);
    }

    // Linux reports twice the usable size (the other half is bookkeeping).
    let usable = |which| {
        let bytes = udp::buffer_size(&socket, which).unwrap_or(0);
        if cfg!(any(target_os = "linux", target_os = "android")) {
            bytes / 2
        } else {
            bytes
        }
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let busy_poll_us = batch::busy_poll(&socket);
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let busy_poll_us = 0;
    let tuning = SocketTuning {
        recv_buffer: usable(Buffer::Receive),
        send_buffer: usable(Buffer::Send),
        requested_buffer: DEFAULT_UDP_BUF_BYTES,
        busy_poll_us,
        tos: udp::tos(&socket, v4).ok(),
    };
    Ok((socket, tuning))
}

/// Gives the socket the largest buffers up to [`DEFAULT_UDP_BUF_BYTES`] that
/// the system permits.
fn size_buffers(socket: &UdpSocket, force_send: bool) {
    // With CAP_NET_ADMIN, Linux grants the full receive size whatever
    // rmem_max says (and the send size past wmem_max, only if the
    // configuration asks for it); otherwise the ladder below applies.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let (rcv_forced, snd_forced) =
        batch::force_buffer_sizes(socket, DEFAULT_UDP_BUF_BYTES, force_send);
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let (rcv_forced, snd_forced) = {
        let _ = force_send;
        (false, false)
    };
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
    for (which, forced) in [(Buffer::Receive, rcv_forced), (Buffer::Send, snd_forced)] {
        if !forced {
            for bytes in BUF_LADDER {
                if udp::set_buffer_size(socket, which, bytes).is_ok() {
                    break;
                }
            }
        }
    }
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
    ///
    /// An engine on io_uring ([`IoBackend::Uring`]) that is registered with
    /// its caller's poll takes trains only with this (before Linux 7.1 not
    /// even so), and it is not always cheaper there:
    ///
    /// * Frames of 8 datagrams for 1 to 64 sessions cost 5 to 8% less of the
    ///   machine's cycles than without trains.
    /// * When 512 sessions get such frames at the same instant from a sender
    ///   on the same machine, they cost 12% more (+10 to +14%), and the median
    ///   datagram comes 0.9 ms later: the engine keeps up with the sender, so
    ///   it sleeps and is woken nine times as often. An engine on epoll does
    ///   the same.
    ///
    /// Such an engine stops reading only when it has taken everything that
    /// the ring's buffers (512 KiB) held, since reports of failed sends can be
    /// among it. The limit of one [`Engine::service`] call, 2,048 datagrams,
    /// can thus be passed: by a few hundred full datagrams, but by tens of
    /// thousands if a peer sends trains of tiny ones (84,000 of one byte took
    /// 1.1 to 1.4 ms, no longer than the longest calls without trains, with
    /// 2,304 datagrams).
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
    /// datagrams for the next minute, then a train is tried again. Such
    /// hosts leave the others their trains, with one exception, made for a
    /// machine that cannot segment at all: nobody gets trains for a minute
    /// once more hosts than the engine remembers (a thousand, but only some
    /// 300 at scattered addresses) keep refusing them with `EIO` and none
    /// has left for a second. (`EIO` comes from IPsec, say; no ICMP message
    /// brings it about.) A destination that fails for a plain datagram as
    /// well is not counted against GSO.
    pub gso: bool,
    /// Longest GSO train, in bytes of UDP payload. Default 0: as long as the
    /// kernel takes them (64 datagrams, 65,507 bytes) and the sessions' pace
    /// allows, by default 32 full datagrams of a session at once. A limit
    /// below two datagrams sends every one alone. What goes on the wire, and
    /// in which order, is the same with any value; without
    /// [`gso`](Self::gso) it means nothing.
    ///
    /// For a server behind a `tbf` on its own host whose burst is shorter
    /// than what a session sends at once: the `tbf` cuts a train that is
    /// longer than the burst into single packets, and the viewers' kernels
    /// then handle each one. Set this to the burst less the headers (42
    /// bytes a datagram over IPv4 and Ethernet, 62 over IPv6), 18,000 for one
    /// of 20 kB. Leave it alone otherwise. Without a limit on the rate short
    /// trains cost CPU time, and behind one that lets long trains pass (an
    /// `htb`, a `tbf` with a larger burst) they cost the viewers more.
    /// Figures are in `docs/PROTOCOL.md`, under `RepairTiming`.
    pub max_train_bytes: u32,
    /// Whether to take trains from the kernel whole (`UDP_GRO`, Linux 5.0+):
    /// datagrams of one sender that a GSO send or the network card's receive
    /// path put together cross into the engine in one copy and are taken
    /// apart here. Every datagram is then handled as if it had come alone,
    /// and the limits on what one pass reads still count datagrams (except
    /// with [`UdpGro::On`] on io_uring in a caller's poll, see there). Ignored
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
    /// the default time budget that is less than eight where a post-quantum
    /// handshake costs the listener over 35 microseconds: it takes about 40
    /// on a Zen 5 server, system calls and the new session included).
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
    /// What hellos alone can make this engine do: sessions, media to
    /// addresses nobody has answered from, latency.
    pub admission: AdmissionLimits,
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
    /// Which system interface carries the socket I/O. Default
    /// [`IoBackend::Auto`].
    pub io: IoBackend,
    /// For an engine that serves many viewers (Linux): how long arriving
    /// datagrams may wait before they end the sleep of its thread (µs).
    /// Default 0: each one ends it at once.
    ///
    /// Viewers report about 100 times a second each. With this set the
    /// thread reads their reports when something else has it awake (media to
    /// send and a wake, a timer, the turn's deadline), and after this time at
    /// the latest, instead of waking for every one. It does so only while two
    /// or more datagrams arrive per such period ([`FeedbackWait`]); with
    /// fewer, some 20 viewers on a shard, it sleeps as without the option.
    ///
    /// It works where the thread waits in [`Engine::turn`] and in the shards
    /// of `wavey_rt::Runtime`. A loop around a poll of its own
    /// ([`Engine::bind_with`], [`ShardGroup::engine`]) decides itself what
    /// ends its sleep, and nothing changes there. Neither does it on io_uring
    /// before Linux 6.1, where datagrams end every wait.
    ///
    /// Everything the socket receives waits like that, so set it for engines
    /// that send. Repairs start later by half of it on average, and received
    /// media, key exchanges and acknowledgements are seen later by the same.
    /// Round trips are still measured without the wait. The socket's receive
    /// buffer must hold what arrives in this time.
    ///
    /// 1,000 is a good value for a server of many viewers. Measured between
    /// two 8-CPU machines over a real network card, 8 shards, 50 frames of one
    /// datagram a second to each viewer; processor cycles of the whole
    /// server, poller / io_uring, four pairs of runs each:
    ///
    /// | server | 512 viewers | 1,280 viewers |
    /// |---|---|---|
    /// | `Runtime`, one broadcast a frame | -30% / -30% | -40% / -40% |
    /// | `Engine::turn` | -27% / -26% | -28% / -26% |
    /// | sessions without an engine (`fanout_bench`) | -10% / -9% | -17% / -15% |
    ///
    /// The frames' median and 99th percentile were not later in any of them,
    /// and with 1 or 128 viewers nothing changed. With 1% of the datagrams
    /// lost, the viewer that had a frame last had it 1 ms later among 512
    /// viewers of a `Runtime` (95th percentile; 10 ms sooner among 1,280),
    /// which is why this is off unless asked for.
    pub feedback_wait_us: u32,
}

/// The system interface an [`Engine`]'s socket I/O goes through
/// ([`EngineConfig::io`]). Sessions, timers, pacing and what goes on the
/// wire are the same on both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum IoBackend {
    /// The library's choice: today the poller, on every system.
    ///
    /// io_uring needs fewer system calls, but which of the two takes less CPU
    /// time depends on the load, which an engine does not know when it is
    /// built; and on a congested egress io_uring cost more of both system
    /// calls and CPU. A thread that receives frames of five datagrams in
    /// [`Engine::turn`], its CPU time on io_uring against the poller (95%
    /// intervals):
    ///
    /// | sessions x frames a second | between two machines | loopback |
    /// |---|---|---|
    /// | 512 x 20 | +8% (2 to 15) | level |
    /// | 512 x 45 | +7% (-1 to 15) | not measured |
    /// | 64 x 50 | -27% (-32 to -20) | level |
    /// | 16 x 100 | +12% (3 to 23) | +14 to +22% |
    ///
    /// The 99th percentile of the delay was level between the machines. Name
    /// [`IoBackend::Uring`] to use it.
    ///
    /// The environment variable `WAVEY_RT_ENGINE_IO` (`epoll` or `uring`)
    /// replaces this choice for every engine configured with `Auto`, as if
    /// the configuration named that backend.
    #[default]
    Auto,
    /// The readiness poller (epoll on Linux, kqueue on macOS and the BSDs)
    /// with `recvmmsg` / `sendmmsg` where the system has them.
    Epoll,
    /// io_uring (Linux on 64-bit little-endian processors). In an engine that waits by itself
    /// ([`Engine::open`]) the `io_uring_enter` that waits also carries out
    /// the sends of a turn, unless there are many, and says when there are
    /// datagrams; the engine reads them with `recvmmsg`, in trains as
    /// [`EngineConfig::gro`] says. In an engine registered with its caller's
    /// poll the ring receives as well (multishot, into provided buffers),
    /// without trains unless [`EngineConfig::gro`] is [`UdpGro::On`] and the
    /// kernel can put several messages into one buffer (Linux 7.1); the
    /// engines of a [`ShardGroup`] never take them there. Building the engine fails with
    /// [`io::ErrorKind::Unsupported`] where io_uring cannot be used.
    ///
    /// In an engine registered with its caller's poll the ring's work can
    /// end that poll's wait the way a signal does: the loop must take
    /// [`io::ErrorKind::Interrupted`] from it as "nothing yet" ([`Waiter`]
    /// does).
    ///
    /// A ring belongs to one thread: the first that calls
    /// [`Engine::service`] or [`Engine::turn`]. The engine can be built
    /// elsewhere and moved there before that; afterwards those calls fail
    /// on any other thread.
    ///
    /// Drop the engine on that thread too, or have that thread call
    /// [`Engine::shutdown`] before it hands the engine to another one.
    /// Dropped elsewhere without that, the kernel ends the ring's receive
    /// in its own time: the port stays bound for some milliseconds more (a
    /// listener restarted on it at once gets "address in use"), and the
    /// ring's buffers, which the kernel may still write to, are never
    /// unmapped (about 0.7 MB of address space an engine).
    Uring,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            reuse_port: false,
            gso: true,
            max_train_bytes: 0,
            gro: UdpGro::Auto,
            handshakes_per_turn: 8,
            handshake_budget_us: 250,
            handshake_queue: 1_024,
            admission: AdmissionLimits::default(),
            shard_kernel_steering: true,
            force_send_buffer: false,
            busy_poll_us: 0,
            tos: None,
            io: IoBackend::Auto,
            feedback_wait_us: 0,
        }
    }
}

/// What [`EngineConfig::io`] comes to for one engine.
enum Chosen {
    Epoll,
    /// Named by the configuration or the environment, so a ring that cannot
    /// be built is an error.
    #[cfg(target_os = "linux")]
    Ring,
}

fn choose_backend(io: IoBackend) -> io::Result<Chosen> {
    static FORCED: OnceLock<Option<IoBackend>> = OnceLock::new();
    let io = match io {
        IoBackend::Auto => FORCED
            .get_or_init(
                || match std::env::var("WAVEY_RT_ENGINE_IO").ok()?.as_str() {
                    "epoll" => Some(IoBackend::Epoll),
                    "uring" => Some(IoBackend::Uring),
                    _ => None,
                },
            )
            .unwrap_or(IoBackend::Auto),
        named => named,
    };
    match io {
        IoBackend::Epoll => Ok(Chosen::Epoll),
        IoBackend::Uring => {
            #[cfg(target_os = "linux")]
            {
                uring::probe().map_err(io::Error::from)?;
                Ok(Chosen::Ring)
            }
            #[cfg(not(target_os = "linux"))]
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "io_uring is a Linux interface",
            ))
        }
        IoBackend::Auto => Ok(Chosen::Epoll),
    }
}

/// Who waits for the socket.
enum WaitSource<'a> {
    /// The caller's poll: the socket is registered there under the token.
    Caller(os::PollRef<'a>, Token),
    /// The engine itself ([`Engine::turn`]).
    Own,
}

/// The poll of an engine that waits by itself on the epoll backend.
struct OwnPoll {
    poll: Poll,
    waiter: Waiter,
    waker: Arc<OwnWaker>,
    /// For waits that datagrams do not end ([`EngineConfig::feedback_wait_us`]).
    gate: Option<Gate>,
}

/// The waker of an [`OwnPoll`]. The flag says that there is a wake to
/// report, the poll's event only ends a sleep: a turn that finds datagrams
/// returns without asking the poll, so under a sustained flood the event
/// alone would never be seen.
struct OwnWaker {
    fired: AtomicBool,
    waker: Waker,
}

impl OwnWaker {
    fn wake(&self) -> io::Result<()> {
        self.fired.store(true, Ordering::Release);
        self.waker.wake()
    }

    /// Whether it fired since the last call. What the waking thread queued
    /// before its wake is visible to the caller when this returns true.
    #[inline]
    fn take(&self) -> bool {
        // (A wake this plain load just misses has yet to raise the poll's
        // event, which then ends the wait that follows.)
        self.fired.load(Ordering::Relaxed) && self.fired.swap(false, Ordering::AcqRel)
    }
}

const OWN_SOCKET: Token = Token(0);
const OWN_WAKER: Token = Token(1);

/// Wakes the thread that waits in an engine's [`Engine::turn`], from any
/// thread. Cheap to clone; several wakes before the engine runs cost one
/// system call on the io_uring backend.
#[derive(Clone)]
pub struct EngineWaker(WakerKind);

#[derive(Clone)]
enum WakerKind {
    /// The waker of a poll the caller runs.
    Poll(Arc<Waker>),
    /// The caller's own way to wake the poll it runs.
    Call(Arc<dyn Fn() -> io::Result<()> + Send + Sync>),
    /// An engine's own poll ([`Engine::turn`] on the epoll backend).
    Own(Arc<OwnWaker>),
    #[cfg(target_os = "linux")]
    Ring(uring::Waker),
}

impl EngineWaker {
    /// A waker that calls `wake`: for an engine that lives in an event loop
    /// other than a [`Poll`]. The call has to end that loop's current wait,
    /// or its next one, and must not block; any thread can make it, I/O
    /// threads included.
    ///
    /// With the waker of the `mio` crate's poll:
    /// `EngineWaker::from_fn(move || waker.wake())`.
    pub fn from_fn(wake: impl Fn() -> io::Result<()> + Send + Sync + 'static) -> Self {
        Self(WakerKind::Call(Arc::new(wake)))
    }

    /// Ends the engine's current wait, or its next one if it is not
    /// waiting ([`Turn::woken`]).
    #[inline]
    pub fn wake(&self) -> io::Result<()> {
        match &self.0 {
            WakerKind::Poll(w) => w.wake(),
            WakerKind::Call(wake) => wake(),
            WakerKind::Own(w) => w.wake(),
            #[cfg(target_os = "linux")]
            WakerKind::Ring(w) => {
                w.wake();
                Ok(())
            }
        }
    }
}

/// A `wake` that panics leaves nothing half done here. (What it leaves behind
/// in the caller's closure is for the caller to know.)
impl std::panic::UnwindSafe for EngineWaker {}
impl std::panic::RefUnwindSafe for EngineWaker {}

impl From<Arc<Waker>> for EngineWaker {
    fn from(waker: Arc<Waker>) -> Self {
        Self(WakerKind::Poll(waker))
    }
}

impl std::fmt::Debug for EngineWaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            WakerKind::Poll(_) | WakerKind::Own(_) => "EngineWaker(poll)",
            WakerKind::Call(_) => "EngineWaker(call)",
            #[cfg(target_os = "linux")]
            WakerKind::Ring(_) => "EngineWaker(ring)",
        })
    }
}

/// What ended an [`Engine::turn`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Turn {
    /// Datagrams read from the socket during the turn.
    pub datagrams: usize,
    /// The engine's [`EngineWaker`] fired (by the application, the
    /// handshake worker or another shard).
    pub woken: bool,
    /// Sessions hold received media, or a session was accepted: call
    /// [`Engine::drain_ready`] / [`Engine::pop_accepted`]. (Media held for
    /// its playout time counts: `drain_ready` then delivers what is due.)
    pub ready: bool,
    /// None of the above: the deadline passed.
    pub timed_out: bool,
    /// The engine has removed sessions by itself: see
    /// [`Engine::pop_expired`].
    pub expired: bool,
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
    /// Times a host was put on the list of those that get no trains for a
    /// minute: the kernel refused a train to it and then took the same
    /// datagrams singly (they were resent that way in the same send).
    pub gso_rejects: u64,
    /// True while the engine builds GSO trains: false where the kernel
    /// lacks them, when turned off, and for a minute after this machine
    /// seemed to have no route that takes them (see [`EngineConfig::gso`]).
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
    /// ClientHellos not answered because they asked for a latency over
    /// [`AdmissionLimits::max_latency`].
    pub hello_refused: u64,
    /// ClientHellos not answered because the engine held as many sessions
    /// as [`AdmissionLimits`] allows, or was told not to accept
    /// ([`Engine::set_accepting`]).
    pub hello_no_room: u64,
    /// ServerHellos this engine's callers did not use: a failed key
    /// exchange, a clear answer to one, an answer to no hello, a latency
    /// over the limit, or one of too many different answers.
    pub answers_ignored: u64,
    /// Live sessions accepted from ClientHellos.
    pub sessions_accepted: u64,
    /// Those of them whose caller has not been heard from yet.
    pub sessions_unproven: u64,
    /// Accepted sessions the engine removed by itself
    /// ([`Engine::pop_expired`]), and those of them that made room for a
    /// new one.
    pub sessions_expired: u64,
    pub sessions_evicted: u64,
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
    /// `io_uring_enter` calls (io_uring backend: one enter submits the
    /// sends and waits. `send_syscalls` counts only the calls that took
    /// eight messages or more past the ring. An engine that waits by itself
    /// ([`Engine::open`]) reads its socket with `recv_syscalls`; in one
    /// that is registered with its caller's poll the enter also brings the
    /// datagrams, and `recv_syscalls` stays 0).
    pub uring_enters: u64,
    /// System calls [`Engine::turn`] spent waiting on the engine's own
    /// poll (epoll backend; the io_uring backend waits in its enters. It
    /// counts nowhere the few calls that set the timer of a deadline which
    /// several of its sleeps share).
    pub wait_syscalls: u64,
    /// Sleeps of the engine's thread that arriving datagrams could not end
    /// ([`EngineConfig::feedback_wait_us`]).
    pub quiet_waits: u64,
    /// Places in the table of sessions, 192 bytes each. A place whose session
    /// is gone is given to a new one, so there are as many as the engine has
    /// held sessions at once.
    pub session_slots: u64,
    /// Sessions that wait for a point in time: at most one timer each.
    pub timers: u64,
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
    /// Linux for multi-shard scaling) and registers it with `registry`, that
    /// of a [`Poll`] or another event loop's ([`AsPoll`]).
    pub fn bind(
        registry: &(impl AsPoll + ?Sized),
        token: impl Into<usize>,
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
        registry: &(impl AsPoll + ?Sized),
        token: impl Into<usize>,
        bind_addr: SocketAddr,
        config: &EngineConfig,
    ) -> io::Result<Self> {
        let (s2, tuning) = open_socket(bind_addr, config.reuse_port, config)?;
        Self::from_socket(
            WaitSource::Caller(registry.handle(), Token(token.into())),
            s2,
            tuning,
            config,
            None,
        )
    }

    /// Binds a non-blocking UDP socket for an engine that waits by itself:
    /// no poll to create, register with or wake. The loop is
    ///
    /// ```no_run
    /// # use std::time::Instant;
    /// # use wavey_rt_mio::{Engine, EngineConfig};
    /// # fn main() -> std::io::Result<()> {
    /// let mut engine = Engine::open("0.0.0.0:7000".parse().unwrap(), &EngineConfig::default())?;
    /// loop {
    ///     // Queue media with send_frame / send_unit here; it leaves in
    ///     // the system call that then waits.
    ///     let turn = engine.turn(Instant::now(), None)?;
    ///     if turn.ready {
    ///         let now = Instant::now();
    ///         while engine.drain_ready(now, 64, usize::MAX, |_conn, _meta, _bytes| {}) != 0 {}
    ///     }
    /// }
    /// # }
    /// ```
    ///
    /// The loop is the same on the poller and on io_uring
    /// ([`EngineConfig::io`]). Other
    /// threads end a wait through [`Engine::waker`]. The engine may be
    /// built on one thread and moved to another, but once
    /// [`turn`](Self::turn) or [`service`](Self::service) has been called
    /// it stays with that thread (see [`IoBackend::Uring`]). To take it back
    /// for a last look at its counters, or to bind its port again, let that
    /// thread end with [`shutdown`](Self::shutdown).
    pub fn open(bind_addr: SocketAddr, config: &EngineConfig) -> io::Result<Self> {
        let (s2, tuning) = open_socket(bind_addr, config.reuse_port, config)?;
        Self::from_socket(WaitSource::Own, s2, tuning, config, None)
    }

    fn from_socket(
        wait: WaitSource<'_>,
        sock: UdpSocket,
        tuning: SocketTuning,
        config: &EngineConfig,
        shard: Option<Box<ShardLink>>,
    ) -> io::Result<Self> {
        let local_addr = sock.local_addr()?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let gso = config.gso && batch::Sender::probe_gso(&sock);
        #[cfg(target_os = "linux")]
        let ring = match choose_backend(config.io)? {
            Chosen::Epoll => None,
            Chosen::Ring => {
                let own_wait = matches!(wait, WaitSource::Own);
                // (Whether a group's sockets take trains is for the group to
                // say, and not every one of its engines could follow.)
                let trains = config.gro == UdpGro::On && shard.is_none();
                let mut io = ring_io::RingIo::new(&sock, gso, own_wait, trains)?;
                io.tx.train_bytes = batch::longest_train(config.max_train_bytes);
                Some(Box::new(io))
            }
        };
        #[cfg(target_os = "linux")]
        let ring_mode = ring.is_some();
        #[cfg(not(target_os = "linux"))]
        let ring_mode = match choose_backend(config.io)? {
            Chosen::Epoll => false,
        };
        // The socket joins a poll before the ring arms its receive (that
        // happens at the ring's first submit). A datagram then reaches the
        // ring's notification ahead of the poll's, so a caller woken by
        // its poll finds the ring already marked as having work.
        let (registry, token, own) = match wait {
            WaitSource::Caller(poll, token) => {
                let member = os::Member::join(poll, &sock, token, Interest::READABLE)?;
                (Some(member), token, None)
            }
            WaitSource::Own if ring_mode => (None, OWN_SOCKET, None),
            WaitSource::Own => {
                let poll = Poll::new()?;
                let member =
                    os::Member::join(poll.handle(), &sock, OWN_SOCKET, Interest::READABLE)?;
                let gate = Gate::new(&poll, OWN_WAKER, config)?;
                let waker_at = gate.as_ref().map_or(poll.registry(), Gate::registry);
                let waker = Arc::new(OwnWaker {
                    fired: AtomicBool::new(false),
                    waker: Waker::new(waker_at, OWN_WAKER)?,
                });
                let own = Box::new(OwnPoll {
                    waiter: Waiter::for_poll(&poll, 8),
                    poll,
                    waker,
                    gate,
                });
                (Some(member), OWN_SOCKET, Some(own))
            }
        };
        #[cfg_attr(
            not(any(target_os = "linux", target_os = "android")),
            allow(unused_mut)
        )]
        let mut sender = Box::new(batch::Sender::new());
        #[cfg(any(target_os = "linux", target_os = "android"))]
        sender.set_gso(gso);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        sender.set_train_bytes(batch::longest_train(config.max_train_bytes));
        let mut rx_batch = Box::new(batch::RecvBatch::new());
        // Where the ring receives it has seen to that.
        #[cfg(target_os = "linux")]
        let ring_receives = ring.as_ref().is_some_and(|io| !io.watches);
        #[cfg(not(target_os = "linux"))]
        let ring_receives = false;
        match config.gro {
            _ if ring_receives => false,
            UdpGro::Off => false,
            UdpGro::Auto => rx_batch.watch_gro(&sock),
            UdpGro::On => rx_batch.enable_gro(&sock),
        };

        Ok(Self {
            epoch: Instant::now(),
            feistel: Feistel30::random(),
            registry,
            sock,
            token,
            local_addr,
            listen_cfg: None,
            single_listener: false,
            slots: Vec::with_capacity(64),
            free: VecDeque::new(),
            overrides: HashMap::new(),
            hello_index: HashMap::new(),
            hello_secret: [0, 1].map(|n| RandomState::new().hash_one(n)),
            listener_sessions: 0,
            hello_pending: HashMap::new(),
            hello_fifo: VecDeque::new(),
            hello_done: VecDeque::new(),
            hello_replies: Vec::new(),
            hello_worker: None,
            hello_per_turn: config.handshakes_per_turn.max(1),
            hello_budget_us: config.handshake_budget_us,
            hello_queue_cap: config.handshake_queue.max(1),
            hello_stats: HelloStats::default(),
            adm: Admission::new(&config.admission),
            accepted: VecDeque::new(),
            ready: VecDeque::new(),
            held: Held::default(),
            punctual: Punctual::default(),
            deadlines: BTreeSet::new(),
            due_now: VecDeque::new(),
            due_now_live: 0,
            left: false,
            unread: false,
            portions: None,
            work: VecDeque::new(),
            mix: ahead::Mix::default(),
            outbox: batch::Outbox::new(),
            sender,
            // An engine with its own poll, or a ring that watches, sees every
            // wait: it reads the socket only after it was reported readable.
            #[cfg(target_os = "linux")]
            rx_gated: own.is_some() || ring.as_ref().is_some_and(|io| io.watches),
            #[cfg(target_os = "linux")]
            read_most: if ring_mode { ring_io::read_most(local_addr) } else { MAX_READ_PER_PASS },
            #[cfg(not(target_os = "linux"))]
            read_most: MAX_READ_PER_PASS,
            #[cfg(not(target_os = "linux"))]
            rx_gated: own.is_some(),
            own,
            #[cfg(target_os = "linux")]
            ring,
            ring_mode,
            hello_direct: false,
            media_ticks: 0,
            blocked: false,
            shut: false,
            service_unread: false,
            read_again: false,
            rx_backlog: 0,
            rx_ready: true,
            turns: 0,
            rx_batch: Some(rx_batch),
            // A shard looks into its mailbox on its first turn.
            shard_again: shard.is_some(),
            send_error: None,
            tuning,
            shard,
            quiet: feedback_wait::Quiet::new(config.feedback_wait_us),
            tidy: tidy::Tidy::new(),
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
    ///
    /// The place belongs to the first caller to send a datagram that
    /// verifies under its session's keys, normally its first media. It keeps
    /// it, however quiet it is, until `remove_session` (or
    /// [`AdmissionLimits::peer_timeout`]). Before that the first caller to
    /// say hello is reported by [`pop_accepted`](Self::pop_accepted), and
    /// from a tenth of a second later others are answered as well; when one
    /// of them shows more than the caller reported last (it is there, or it
    /// has the keys), `pop_accepted` returns that one, if need be a second
    /// time. **The last id it returned is the upstream.** When the place is
    /// taken the other sessions are removed
    /// ([`pop_expired`](Self::pop_expired) names those that were reported).
    ///
    /// Use pre-shared keys where strangers can reach the port. A template
    /// without keys accepts any caller that completes a key exchange, so a
    /// stranger that connects and sends media before the upstream does is
    /// the upstream; no limit can tell the two apart. With pre-shared keys
    /// nobody takes the place without them. An upstream that connects and
    /// then waits with its media can lose the place to another that does
    /// not; callers of earlier releases do not notice that.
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
        #[cfg(target_os = "linux")]
        self.ring_set_gso(on && batch::Sender::probe_gso(&self.sock));
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.sender
            .set_gso(on && batch::Sender::probe_gso(&self.sock));
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = on;
    }

    /// Changes [`EngineConfig::max_train_bytes`] at run time, for what is
    /// staged from now on. (0: as long as the kernel takes them.)
    pub fn set_max_train_bytes(&mut self, bytes: u32) {
        #[cfg(target_os = "linux")]
        self.ring_set_train_bytes(batch::longest_train(bytes));
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.sender.set_train_bytes(batch::longest_train(bytes));
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = bytes;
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
        #[cfg(target_os = "linux")]
        if let Some(io) = self.ring.as_ref() {
            let tx = &io.tx.stats;
            let (gro_trains, gro_segments, gro_active) = self.ring_trains().unwrap_or_else(|| {
                let on = self.rx_batch.as_ref().is_some_and(|r| r.gro());
                (rx.gro_trains, rx.gro_segments, on)
            });
            return EngineStats {
                turns: self.turns,
                recv_syscalls: rx.syscalls,
                recv_empty: rx.empty,
                recv_packets: io.datagrams + rx.packets,
                gro_trains,
                gro_segments,
                gro_active,
                send_syscalls: io.tx.direct_calls(),
                send_packets: tx.packets,
                gso_trains: tx.gso_trains,
                gso_segments: tx.gso_segments,
                gso_rejects: tx.gso_rejects,
                gso_active: self.ring_gso_active(),
                uring_enters: io.enters,
                ..self.hello_and_shard_stats()
            };
        }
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
            wait_syscalls: self.own.as_ref().map_or(0, |o| {
                o.waiter.stats().syscalls + o.gate.as_ref().map_or(0, Gate::syscalls)
            }),
            ..self.hello_and_shard_stats()
        }
    }

    /// The counters that do not depend on the I/O backend.
    fn hello_and_shard_stats(&self) -> EngineStats {
        EngineStats {
            hello_accepted: self.hello_stats.accepted,
            hello_deferred: self.hello_stats.deferred,
            hello_offloaded: self.hello_stats.offloaded,
            hello_dropped: self.hello_stats.dropped,
            hello_rejected: self.hello_stats.rejected,
            hello_pending: self.hello_pending.len() as u64,
            hello_reanswered: self.hello_stats.reanswered,
            hello_reply_dropped: self.hello_stats.reply_dropped,
            hello_refused: self.adm.stats.refused,
            hello_no_room: self.adm.stats.no_room,
            answers_ignored: self.adm.stats.answers_ignored,
            sessions_accepted: self.adm.sessions() as u64,
            sessions_unproven: self.adm.unproven() as u64,
            sessions_expired: self.adm.stats.expired,
            sessions_evicted: self.adm.stats.evicted,
            hello_slice_max_us: self.hello_stats.slice_max.as_micros() as u64,
            hello_one_max_us: self.hello_stats.one_max.as_micros() as u64,
            shard_forwarded: self.shard.as_ref().map_or(0, |l| l.forwarded),
            shard_received: self.shard.as_ref().map_or(0, |l| l.received),
            shard_dropped: self.shard.as_ref().map_or(0, |l| l.dropped),
            quiet_waits: self.quiet.waits,
            session_slots: self.slots.len() as u64,
            timers: self.deadlines.len() as u64,
            ..EngineStats::default()
        }
    }

    /// The backend this engine runs on: [`IoBackend::Uring`] or
    /// [`IoBackend::Epoll`], never `Auto`.
    pub fn io_backend(&self) -> IoBackend {
        if self.ring_mode {
            IoBackend::Uring
        } else {
            IoBackend::Epoll
        }
    }

    /// A handle that ends this engine's wait in [`turn`](Self::turn) from
    /// another thread. `None` for an engine registered with its caller's
    /// poll ([`bind_with`](Self::bind_with)): wake that poll instead.
    pub fn waker(&self) -> Option<EngineWaker> {
        #[cfg(target_os = "linux")]
        if let Some(waker) = self.ring.as_ref().and_then(|io| io.waker.clone()) {
            return Some(EngineWaker(WakerKind::Ring(waker)));
        }
        self.own
            .as_ref()
            .map(|own| EngineWaker(WakerKind::Own(Arc::clone(&own.waker))))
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
    pub fn set_handshake_worker(
        &mut self,
        worker: &HandshakeWorker,
        waker: impl Into<EngineWaker>,
    ) {
        self.set_handshake_worker_with(worker, waker.into());
    }

    /// [`set_handshake_worker`](Self::set_handshake_worker) with any
    /// waker: for an engine that waits by itself, pass its own
    /// ([`Engine::waker`]).
    pub fn set_handshake_worker_with(&mut self, worker: &HandshakeWorker, waker: EngineWaker) {
        // Twice the worker's queue: that many more may be answered while
        // this engine is busy with something else.
        let (tx, done) = bounded(worker.jobs.capacity().saturating_mul(2));
        self.hello_worker = Some(HelloDesk {
            worker: worker.clone(),
            inbox: Arc::new(HelloInbox {
                done: tx,
                bell: Doorbell::new(),
                waker,
            }),
            done,
            out: 0,
        });
    }

    /// Changes the per-turn handshake budget (see [`EngineConfig`]).
    pub fn set_handshake_budget(&mut self, per_turn: u32, budget_us: u32) {
        self.hello_per_turn = per_turn.max(1);
        self.hello_budget_us = budget_us;
    }

    /// The token this engine's events come with. (In a `mio` event loop,
    /// compare the numbers: `event.token().0 == engine.token().0`.)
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
        self.held.expect(cfg.delivery_mode);
        let mut sess = Box::new(Session::new(cfg));
        sess.paths_mut().add_or_update(0, peer, now_us);
        let use_pqc = sess.config().crypto.is_none();
        let asked_us = sess.latency_us().min(u32::MAX.into());
        let entry = &mut self.slots[slot_idx];
        entry.local_id = conn_id;
        entry.peer_id = 0;
        entry.connected = false;
        entry.is_caller = true;
        entry.last_hs_us = 0;
        entry.unsettled = true;
        entry.opening = Some(Box::new(Opening::new(
            use_pqc.then(HybridKeypair::generate),
            asked_us,
        )));
        entry.session = Some(sess);
        // The first hello leaves now, not at the caller's next service().
        self.hello_direct = self.ring_mode;
        self.send_client_hello(slot_idx, now_us);
        self.hello_direct = false;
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
        self.held.expect(cfg.delivery_mode);
        let mut sess = Box::new(Session::new(cfg));
        sess.paths_mut().add_or_update(0, peer, now_us);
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
                .entry((e.peer, e.peer_id, e.hello_tag))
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
        let tag = self.slots[idx].hello_tag;
        let key = (peer, peer_id, tag);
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
                    && e.hello_tag == tag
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

    /// The slot and generation that `conn_id` stands for, if this engine
    /// picked it; any numbers otherwise.
    #[inline]
    fn place_of(&self, conn_id: u32) -> (usize, u16) {
        let plain = self.feistel.decode(conn_id);
        ((plain & 0xF_FFFF) as usize, ((plain >> 20) & 0x3FF) as u16)
    }

    #[inline]
    fn slot_of(&self, conn_id: u32) -> Option<usize> {
        let (idx, gen) = self.place_of(conn_id);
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

    /// Pops newly accepted listener session IDs: at once, before their
    /// callers have shown that they are there, unless
    /// [`set_report_unproven`](Self::set_report_unproven) says otherwise.
    pub fn pop_accepted(&mut self) -> Option<u32> {
        self.accepted.pop_front()
    }

    /// Session `idx` is to have its next turn at `due`. (`Some(0)`: on the
    /// next pass, as something has happened to it. If all that has happened is
    /// that the application sends, see [`schedule_send`](Self::schedule_send).)
    #[inline(always)]
    fn schedule(&mut self, idx: usize, due: Option<u64>) {
        if due == Some(0) {
            self.held.stir(&mut self.slots[idx], idx);
        }
        self.set_due(idx, due);
    }

    /// Session `idx` has something to send, and gets a turn on the next pass.
    /// That brings no media forward: if it holds some, it waits as before.
    #[inline(always)]
    fn schedule_send(&mut self, idx: usize) {
        self.slots[idx].sends = true;
        self.tidy.sent = true;
        self.set_due(idx, Some(0));
    }

    fn set_due(&mut self, idx: usize, due: Option<u64>) {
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
    #[cfg(test)]
    fn collect_due(&mut self, now: u64) {
        self.collect_asked(now);
        self.collect_timers(now, usize::MAX);
    }

    /// The first half of what a pass has to do: the sessions that asked for a
    /// turn since the last one.
    fn collect_asked(&mut self, now: u64) {
        self.held.pass_begins(now);
        while let Some(idx) = self.due_now.pop_front() {
            let e = &mut self.slots[idx];
            e.in_now = false;
            // Otherwise it was rescheduled or removed in the meantime.
            if e.due == Some(0) {
                e.due = None;
                e.media = e.media.in_a_pass();
                self.due_now_live -= 1;
                self.work.push_back(idx);
            }
        }
    }

    /// The other half: up to `most` sessions whose deadline has passed, the
    /// earliest first. True if there are more. (They stay where they are.)
    fn collect_timers(&mut self, now: u64, most: usize) -> bool {
        let mut n = 0;
        while let Some(&(due, idx)) = self.deadlines.first() {
            if due > now {
                break;
            }
            if n == most {
                return true;
            }
            self.deadlines.pop_first();
            let e = &mut self.slots[idx];
            e.in_tree = None;
            // Otherwise this was the old deadline of a slot collected above.
            if e.due == Some(due) {
                e.due = None;
                self.work.push_back(idx);
                n += 1;
            }
        }
        false
    }

    /// Brings session `idx` up to date after a visit: where its media is
    /// listed, and its deadline.
    #[inline(always)]
    fn refresh(&mut self, idx: usize, now: u64) {
        if self.slots[idx].unsettled {
            self.refresh_unsettled(idx, now);
        } else {
            self.refresh_settled(idx, now);
        }
    }

    #[inline(always)]
    fn refresh_settled(&mut self, idx: usize, now: u64) {
        let e = &mut self.slots[idx];
        let Some(s) = e.session.as_deref() else {
            return;
        };
        let next = s.next_wake_us(now);
        let has_media = s.has_buffered_media() & (e.media != Media::Queued);
        if next.is_some_and(|d| d <= now) {
            if has_media {
                self.held.queue(e, idx, &mut self.ready);
            }
            return self.set_due(idx, Some(0));
        }
        let due = match next {
            // Any timer frees receive memory as well once that is due: it
            // needs one of its own only when no other is near.
            Some(d) if d - now < RECLAIM_WAITS_US => next,
            _ => next.into_iter().chain(s.next_receive_reclaim_us()).min(),
        };
        let due = due.map(|d| if d <= now { 0 } else { d });
        if has_media {
            self.held.place(e, idx, due, &mut self.ready);
        }
        // (Not `schedule`: whoever is due at once does not wait.)
        self.set_due(idx, due);
    }

    #[cold]
    #[inline(never)]
    fn refresh_unsettled(&mut self, idx: usize, now: u64) {
        let e = &mut self.slots[idx];
        let Some(s) = e.session.as_deref() else {
            return;
        };
        if s.has_buffered_media() & (e.media != Media::Queued) {
            // Visited in any case: this deadline may leave its media out.
            self.held.queue(e, idx, &mut self.ready);
        }
        let due = self.unsettled_due(idx, now);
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
        let e = &mut self.slots[i];
        let added = e
            .session
            .as_mut()
            .unwrap()
            .paths_mut()
            .add_or_update(path_id, peer, now);
        if added && path_id == 0 && e.peer != peer {
            // Path 0 was given a new address by hand: the slot's copy (the
            // receive check reads it) and the ClientHello index follow, as
            // they do when the peer itself moves.
            let (old, peer_id, listener) = (e.peer, e.peer_id, !e.is_caller);
            e.peer = peer;
            if listener {
                self.unindex_listener(i, old, peer_id);
                self.index_listener(i);
            }
        }
        added
    }

    /// Removes a session and recycles its slab slot.
    pub fn remove_session(&mut self, conn_id: u32) -> bool {
        if let Some(idx) = self.slot_of(conn_id) {
            self.schedule(idx, None);
            self.accepted.retain(|&c| c != conn_id);
            self.forget_media(idx);
            self.work.retain(|&i| i != idx);
            self.outbox.cancel(idx);
            #[cfg(target_os = "linux")]
            self.ring_cancel(idx);
            let (peer, peer_id, is_caller) = {
                let e = &self.slots[idx];
                (e.peer, e.peer_id, e.is_caller)
            };
            if !is_caller {
                self.unindex_listener(idx, peer, peer_id);
            }
            self.unadmit(idx);
            if std::mem::take(&mut self.slots[idx].hs_reply_due) {
                // Only when a pass ended early with an answer still owed.
                self.hello_replies.retain(|&(i, _)| i as usize != idx);
            }
            if let Some(s) = self.slots[idx].session.take() {
                self.tidy_after(s);
            }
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
        if self.slots[idx].unsettled && !self.queue_open(idx, now_us) {
            self.slots[idx].rejected += 1;
            return None;
        }
        let res = self.slots[idx]
            .session
            .as_mut()?
            .send_frame(now_us, frame_id, priority, payload);
        if res.is_none() {
            self.slots[idx].rejected += 1;
        } else {
            self.schedule_send(idx);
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
        if self.slots[idx].unsettled && !self.queue_open(idx, now_us) {
            self.slots[idx].rejected += 1;
            return Err(SendError::Full);
        }
        let res = self.slots[idx]
            .session
            .as_mut()
            .unwrap()
            .try_send_unit(now_us, frame_id, frag_idx, frag_count, priority, payload);
        if res.is_err() {
            self.slots[idx].rejected += 1;
        } else {
            self.schedule_send(idx);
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
        if self.slots[idx].unsettled && !self.queue_open(idx, now_us) {
            self.slots[idx].rejected += 1;
            return None;
        }
        let res = self.slots[idx]
            .session
            .as_mut()?
            .send_frame_shared(now_us, frame_id, priority, payload);
        if res.is_none() {
            self.slots[idx].rejected += 1;
        } else {
            self.schedule_send(idx);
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
        if self.slots[idx].unsettled && !self.queue_open(idx, now_us) {
            self.slots[idx].rejected += 1;
            return Err(SendError::Full);
        }
        let res = self.slots[idx]
            .session
            .as_mut()
            .unwrap()
            .try_send_unit_shared(
                now_us, frame_id, frag_idx, frag_count, priority, payload, range,
            );
        if res.is_err() {
            self.slots[idx].rejected += 1;
        } else {
            self.schedule_send(idx);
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
        self.unhold_media(idx);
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
        self.queue_due_media(now_us);
        for _ in 0..self.ready.len() {
            let i = self.ready.pop_front()?;
            let e = &mut self.slots[i];
            e.media = Media::None;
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
    ///
    /// A session whose next packet is not due by `now` is not visited and
    /// costs nothing, however many there are. (`now` should not go back from
    /// one call to the next, here and in the other calls for media: after a
    /// later time than `now` every session with media is visited once.)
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
        self.queue_due_media(now_us);
        let hints = self.hint_first_ready();
        for _ in 0..self.ready.len() {
            if total >= max_total {
                break;
            }
            let Some(i) = self.ready.pop_front() else {
                break;
            };
            if hints {
                self.hint_next_ready();
            }
            let e = &mut self.slots[i];
            e.media = Media::None;
            let cid = e.local_id;
            if let Some(s) = e.session.as_mut() {
                // One call for the whole run: the session walks its ring
                // once instead of re-entering per packet.
                let budget = per_session.min(max_total - total);
                total += s.recv_batch_with(now_us, budget, |m, p| f(cid, m, p));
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
        #[cfg(target_os = "linux")]
        if self.ring_mode {
            return self.queue_hello_ring(now, dst, bytes);
        }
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
        self.outbox.slot()[..bytes.len()].copy_from_slice(bytes);
        let expires = now.saturating_add(HELLO_EXPIRY_US);
        self.outbox.commit(bytes.len(), &dst, NO_OWNER, 0, expires);
    }

    fn send_client_hello(&mut self, idx: usize, now: u64) {
        let e = &mut self.slots[idx];
        let Some(sess) = e.session.as_ref() else {
            return;
        };
        let Some(op) = e.opening.as_mut() else {
            return;
        };
        e.last_hs_us = now;
        let ts = now as u32;
        op.note_hello(ts);
        let cfg = sess.config();
        let peer = e.peer;
        // (A caller that is confirmed or has pre-shared keys never gets
        // here with an open key exchange, and one that offered a key
        // exchange has its key pair until an answer is confirmed: it never
        // falls back to the clear hello.)
        if let Some(kp) = op.kp.as_ref() {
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
                timestamp_us: ts,
            };
            let mut cookie = [0u8; 32];
            cookie[0] = cfg.delivery_mode.wire_tag();
            let body = HandshakePayload {
                pubkey: x25519_pub,
                cookie,
                latency_us: op.asked_us() as u32,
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
            let bytes = hello(cfg, HandshakeKind::ClientHello, ts);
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
        if !self.may_admit(now_us, key.0) {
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
        if let (true, Some(desk)) = (
            offload && ek.is_some(),
            self.hello_worker
                .as_mut()
                .filter(|desk| desk.out < desk.inbox.done.capacity()),
        ) {
            match desk.worker.jobs.submit(HelloJob {
                key,
                client_x: hs.pubkey,
                boxes: HelloBoxes {
                    ek: ek.take().expect("checked above"),
                    ct: Box::new([0; MLKEM768_CT_LEN]),
                },
                reply: Arc::clone(&desk.inbox),
            }) {
                Ok(()) => {
                    desk.out += 1;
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
                    ek = Some(job.boxes.ek);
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
        let (from, peer_conn_id, tag) = key;
        // The listener may have changed while the hello waited.
        let Some(template) = self.listen_cfg.as_ref() else {
            return;
        };
        if template.crypto.is_none() != pqc.is_some()
            || self.hello_index.contains_key(&key)
            || !self.may_accept(now_us, from)
        {
            return;
        }
        let Some(mut cfg) = self.listen_cfg.clone() else {
            return;
        };
        let (idx, id) = self.alloc_slot(from);
        cfg.local_conn_id = id;
        cfg.peer_conn_id = peer_conn_id;
        cfg.latency_us = cfg
            .latency_us
            .max(latency_us as u64)
            .min(u32::MAX as u64);
        let pqc_reply = if let Some((srv_x, ct, crypto)) = pqc {
            cfg.crypto = Some(crypto);
            let buf = server_hello_pqc(&cfg, echo_ts32, &srv_x, &ct);
            self.queue_hello(now_us, from, &buf);
            Some(Box::new((srv_x, *ct)))
        } else {
            let buf = hello(&cfg, HandshakeKind::ServerHello, echo_ts32);
            self.queue_hello(now_us, from, &buf);
            None
        };
        self.held.expect(cfg.delivery_mode);
        let mut sess = Box::new(Session::new(cfg));
        sess.paths_mut().add_or_update(0, from, now_us);
        let e = &mut self.slots[idx];
        e.local_id = id;
        e.peer_id = peer_conn_id;
        e.connected = true;
        e.is_caller = false;
        e.hello_tag = tag;
        e.pqc_reply = pqc_reply;
        e.pqc_confirmed = false;
        e.session = Some(sess);
        self.index_listener(idx);
        self.admitted(idx, now_us);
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
            match e.pqc() {
                ServerPqc::Cached(srv_x, ct) => {
                    let buf = server_hello_pqc(cfg, ts, srv_x, ct);
                    self.queue_hello(now_us, to, &buf);
                }
                ServerPqc::Never => {
                    let buf = hello(cfg, HandshakeKind::ServerHello, ts);
                    self.queue_hello(now_us, to, &buf);
                }
                // Confirmed between the hello's arrival and this point.
                ServerPqc::Confirmed => continue,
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
        if !self.hello_replies.is_empty() {
            self.send_hello_replies(now_us);
        }
        if let Some(desk) = self.hello_worker.as_mut() {
            if desk.inbox.bell.answer() {
                // A worker that is mid-push rings when it is done.
                while let Some(done) = desk.done.try_recv() {
                    desk.out -= 1;
                    self.hello_done.push_back(done);
                }
            }
        }
        if self.hello_done.is_empty() && self.hello_fifo.is_empty() {
            return;
        }
        // On the ring this pass's media is only staged so far.
        #[cfg(target_os = "linux")]
        if self.ring_mode {
            self.ring_flush_staged(now_us);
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
                    Some((srv_x, crypto)) => {
                        let pqc = Some((srv_x, done.boxes.ct, crypto));
                        self.accept_hello(now_us, done.key, latency_us, echo_ts32, pqc);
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
        if !link.group.mailboxes[link.index as usize].bell.answer() {
            return;
        }
        let mut taken = 0usize;
        loop {
            let next = self.shard.as_mut().and_then(|l| l.inbox.try_recv());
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
                link.give_back(batch);
            }
            if taken >= MAX_READ_PER_PASS {
                // Leave the rest for the next turn, like the socket.
                self.shard_again = true;
                if let Some(link) = self.shard.as_ref() {
                    // For itself: this thread is awake.
                    let _ = link.group.mailboxes[link.index as usize].bell.ring();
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
                    let ek = is_pqc.then(|| &data[HELLO_LEN..HELLO_LEN + MLKEM768_EK_LEN]);
                    let tag = ek.map_or(0, |ek| hello_tag(self.hello_secret, &hs.pubkey, ek));
                    let key = (from, hs.peer_conn_id, tag);
                    if let Some(at) = self.hello_index.get(&key) {
                        // A retransmit for a session that exists. Nothing
                        // is built here, inside the receive drain: the
                        // session is noted as owing its caller a
                        // ServerHello, which `run_handshakes` sends after
                        // this turn's media. Further copies in the same
                        // turn only refresh the timestamp to echo.
                        let idx = at.slot;
                        let e = &mut self.slots[idx as usize];
                        if e.pqc_confirmed {
                            // The caller already holds the keys: a stale
                            // copy, nothing is owed.
                            return;
                        }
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
                    if u64::from(hs.latency_us) > self.adm.latency_limit(cfg.latency_us) {
                        // Not cut down to the limit: a caller takes no
                        // answer with less than it asked for.
                        self.adm.stats.refused += 1;
                        return;
                    }
                    self.park_hello(now_us, key, &hs, common.timestamp_us, ek);
                }
                HandshakeKind::ServerHello => {
                    let Some(idx) = self.slot_of(common.conn_id) else {
                        return;
                    };
                    self.server_hello(idx, now_us, from, &hs, data);
                }
                _ => {}
            }
            return;
        }

        if let Some(idx) = self.slot_of(common.conn_id) {
            let e = &mut self.slots[idx];
            if e.unsettled {
                return self.unsettled_dgram(idx, now_us, from, data);
            }
            let s = e.session.as_mut().unwrap();
            // `e.peer` is path 0's address (kept equal to the path table's
            // entry here and in `add_path`), so the usual datagram is
            // checked against the slot that is already in the cache and
            // the path table is searched once, by `on_rx` below, instead
            // of twice.
            let known = if common.path_id == 0 {
                e.peer == from
            } else {
                s.paths_mut().peer_of(common.path_id) == Some(from)
            };
            if !known
                && (s.config().crypto.is_none()
                    || !matches!(
                        common.pkt_type,
                        PacketType::SourceData | PacketType::CodedRepair | PacketType::Feedback
                    ))
            {
                return;
            }
            if s.on_datagram_waited(now_us, self.quiet.waited_us, data) {
                if e.follow(&common, from, known, now_us) {
                    self.move_peer(idx, from);
                }
                self.schedule(idx, Some(0));
            }
        }
    }

    /// Path 0 of `idx` has moved to `from` (NAT rebinding): re-keys the
    /// hello index, so that a retransmitted hello still finds this session.
    #[cold]
    #[inline(never)]
    fn move_peer(&mut self, idx: usize, from: SocketAddr) {
        let e = &mut self.slots[idx];
        let (old, peer_id, listener) = (e.peer, e.peer_id, !e.is_caller);
        e.peer = from;
        if listener {
            self.unindex_listener(idx, old, peer_id);
            self.index_listener(idx);
        }
    }

    /// What a turn returns for: media ticks, and sessions that came or
    /// went.
    #[inline]
    fn seen(&self) -> (u64, u64) {
        (self.media_ticks, self.hello_stats.accepted + self.adm.events)
    }

    /// A send failed for good during the turn of `idx`: it and the sessions
    /// that still waited for theirs get one in the next pass.
    #[cold]
    fn end_pass(&mut self, idx: usize, e: io::Error) -> io::Result<()> {
        self.schedule(idx, Some(0));
        while let Some(i) = self.work.pop_front() {
            self.schedule(i, Some(0));
        }
        // (Those behind the portion that was being served, see `portion`.)
        if let Some(&(due, _)) = self.deadlines.first() {
            self.held.pass_leaves(due);
        }
        Err(e)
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
    ///
    /// With 512 sessions or more, or if
    /// [`set_arrivals_among_reports`](Self::set_arrivals_among_reports) says
    /// so, a call may leave some of the reports to the next ones (for a
    /// millisecond at most). Then [`next_timeout`](Self::next_timeout) is zero.
    ///
    /// On an engine that waits by itself ([`Engine::open`]) this is a pass
    /// without a wait: what was queued leaves now.
    pub fn service(&mut self, now: Instant) -> io::Result<()> {
        if self.shut {
            return Err(Self::was_shut_down());
        }
        #[cfg(target_os = "linux")]
        if self.ring_mode {
            let read0 = self.ring_read();
            let seen0 = self.seen();
            let res = self.service_ring(now);
            if self.registry.is_none()
                && (self.ring_read() != read0 || self.seen() != seen0)
                && (self.holds_media() || !self.accepted.is_empty())
            {
                self.service_unread = true;
            }
            return res;
        }
        if self.own.is_some() {
            // No wait has reported on the socket: read it.
            let read0 = self.rx_batch.as_ref().map_or(0, |r| r.stats.packets);
            let seen0 = self.seen();
            self.rx_ready = true;
            let res = self.service_poll(now);
            let read1 = self.rx_batch.as_ref().map_or(0, |r| r.stats.packets);
            if (read1 != read0 || self.seen() != seen0)
                && (self.holds_media() || !self.accepted.is_empty())
            {
                self.service_unread = true;
            }
            return res;
        }
        let done = self.service_poll(now);
        self.note_look(now, self.rx_batch.as_ref().map_or(0, |r| r.stats.packets));
        done
    }

    /// One wait and everything around it: the single loop call of an
    /// engine built by [`Engine::open`] or [`ShardGroup::open_engine`].
    ///
    /// A turn runs the timers that are due, hands the kernel what the
    /// application queued since the last turn, then sleeps until a
    /// datagram arrives, the engine's [`waker`](Self::waker) fires or
    /// `deadline` passes (`None`: no limit), and handles what arrived.
    /// What arriving datagrams call for (feedback, retransmissions,
    /// handshake answers) has left before the call returns. The engine's
    /// own timers (pacing, feedback, retransmission) do not end a turn:
    /// they are served inside it, and it goes back to sleep. The exception
    /// is a timer of a session that holds received media (its playout time
    /// may have come): the turn then returns with [`Turn::ready`] so the
    /// caller can take what is due.
    ///
    /// On Linux the first turn that holds media for a playout time sets the
    /// timer slack of the calling thread, or that media would be late: see
    /// [`prepare_wait`](Self::prepare_wait).
    ///
    /// On the io_uring backend the sleep and the sends are one
    /// `io_uring_enter` (eight messages or more go in a `sendmmsg` before
    /// it), and a `recvmmsg` reads what arrived; a second enter follows only
    /// when datagrams arrived that had to be answered at once. On the epoll
    /// backend a turn is `service`, a wait on the engine's own poll,
    /// `service`.
    ///
    /// Errors are those of [`service`](Self::service), reported when the
    /// turn's work is done; the engine carries on with the next call.
    /// `Unsupported` for an engine registered with its caller's poll.
    pub fn turn(&mut self, now: Instant, deadline: Option<Instant>) -> io::Result<Turn> {
        if self.shut {
            return Err(Self::was_shut_down());
        }
        #[cfg(target_os = "linux")]
        if self.ring_mode {
            if self.registry.is_some() {
                return Err(Self::not_own_wait());
            }
            return self.turn_ring(now, deadline);
        }
        let Some(mut own) = self.own.take() else {
            return Err(Self::not_own_wait());
        };
        let res = self.turn_poll(&mut own, now, deadline);
        self.own = Some(own);
        res
    }

    /// Ends this engine's I/O, on the thread that has driven it: nothing is
    /// sent or received any more, and [`service`](Self::service) and
    /// [`turn`](Self::turn) fail from here on. Sessions, received media and
    /// counters stay readable. Call `service` first if media was queued
    /// since the last pass and should still leave. An engine in its caller's
    /// poll leaves it: datagrams that still arrive end no wait there.
    ///
    /// The engine can then be moved to any thread and dropped there, and
    /// its port is free as soon as it is. Without this call that holds only
    /// for an engine dropped by its own thread (on the io_uring backend, see
    /// [`IoBackend::Uring`]). Calling it again changes nothing.
    ///
    /// Fails on another thread than the engine's own (io_uring backend);
    /// the engine is then as it was.
    pub fn shutdown(&mut self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        self.ring_shutdown()?;
        if let Some(member) = self.registry.take() {
            member.leave(&self.sock);
        }
        self.shut = true;
        Ok(())
    }

    fn was_shut_down() -> io::Error {
        io::Error::new(io::ErrorKind::NotConnected, "the engine was shut down")
    }

    fn not_own_wait() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "turn() needs an engine built by Engine::open; this one waits on its caller's poll",
        )
    }

    fn turn_poll(
        &mut self,
        own: &mut OwnPoll,
        mut now: Instant,
        deadline: Option<Instant>,
    ) -> io::Result<Turn> {
        if std::mem::take(&mut self.service_unread)
            && (self.holds_media() || !self.accepted.is_empty())
        {
            return pass_result(None, &mut self.send_error).map(|()| Turn {
                datagrams: 0,
                woken: false,
                ready: true,
                timed_out: false,
                expired: !self.adm.expired.is_empty(),
            });
        }
        let seen = self.seen();
        let read = |eng: &Self| eng.rx_batch.as_ref().map_or(0, |r| r.stats.packets);
        let read0 = read(self);
        let mut failed: Option<io::Error> = None;
        let mut woken = false;
        // The poll has been asked for readiness during this turn.
        let mut asked = false;
        loop {
            // Before the pass, so that the pass handles what the waking
            // thread left for the engine (handshakes, forwarded datagrams).
            woken |= own.waker.take();
            if let Err(e) = self.service_poll(now) {
                failed.get_or_insert(e);
            }
            self.note_look(now, read(self));
            let visible = woken
                || read(self) != read0
                || seen != self.seen()
                || failed.is_some();
            // The pass took its time (sealing, sending, key exchanges): the
            // deadline and the engine's timers count from here.
            now = Instant::now();
            let expired = deadline.is_some_and(|d| d <= now);
            if visible || (expired && asked) {
                break;
            }
            asked = true;
            let wait = if expired {
                // No sleep, but the poll is asked once what is ready.
                Some(Duration::ZERO)
            } else {
                let until = deadline.map(|d| d.saturating_duration_since(now));
                match (self.next_timeout(now), until) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
            };
            let wait = self.prepare_wait(wait);
            if let Some(gate) = own.gate.as_mut() {
                if self.sleep_quiet(gate, wait)? {
                    now = Instant::now();
                    continue;
                }
            }
            let until = wait.and_then(|w| now.checked_add(w));
            own.waiter.wait_until(&mut own.poll, now, until)?;
            self.observe(&own.waiter);
            if expired {
                woken |= own.waker.take();
                if self.rx_ready || woken {
                    if let Err(e) = self.service_poll(now) {
                        failed.get_or_insert(e);
                    }
                }
                break;
            }
            now = Instant::now();
        }
        let datagrams = (read(self) - read0) as usize;
        let ready = self.holds_media() || !self.accepted.is_empty();
        failed.map_or(
            Ok(Turn {
                datagrams,
                woken,
                ready,
                timed_out: datagrams == 0 && !woken && !ready && seen.1 == self.seen().1,
                expired: !self.adm.expired.is_empty(),
            }),
            Err,
        )
    }

    fn service_poll(&mut self, now: Instant) -> io::Result<()> {
        let now_us = self.now_us(now);
        self.turns += 1;

        // 1. Drain the UDP socket: always, or once the caller reports
        // readiness (`observe`), only while the kernel may hold datagrams.
        // A socket error must not cost the other sessions this pass: it is
        // returned once timers and sends are done.
        let failed = self.read_socket(now_us).err();
        self.run_pass(now_us)?;
        // Everything due has left.
        self.trim_rx();
        self.tidy(now_us);
        pass_result(failed, &mut self.send_error)
    }

    /// Reads the socket if there may be something in it, and keeps it in step
    /// with its group's `UDP_GRO`.
    fn read_socket(&mut self, now_us: u64) -> io::Result<()> {
        self.unread = false;
        let shard = self.shard.is_some();
        let mut res = Ok(());
        if (shard && self.follow_gro(now_us)) || self.rx_ready || !self.rx_gated {
            res = self.drain_rx(now_us);
            if shard {
                self.follow_gro(now_us);
            }
        }
        res
    }

    /// Gives some memory back, if a burst took it, at a time when nothing is
    /// urgent (`next_timeout` sees to the rest).
    fn trim_rx(&mut self) {
        if let Some(rx) = self.rx_batch.as_mut() {
            rx.trim();
        }
    }

    /// Everything of a pass but the socket reads: datagrams other shards
    /// handed over, due timers, staging and sending, handshakes.
    fn run_pass(&mut self, now_us: u64) -> io::Result<()> {
        if self.shard.is_some() {
            self.drain_shard_inbox(now_us);
        }
        if self.adm.check_at <= now_us {
            self.run_admission(now_us);
        }

        // Retry the retained suffix first. Each session gets at most one
        // turn per pass even if its next deadline is already due.
        if self.blocked || !self.outbox.is_empty() {
            self.flush_pending(now_us)?;
        }
        self.collect_asked(now_us);
        let mut most = self.first_portion();
        loop {
            let asked = self.work.len();
            let more = self.collect_timers(now_us, most);
            let portion = self.work.len() - asked;
            // Not yet known to be more than that, if others wait behind them.
            let mut only_reports = more;
            let hints = self.hint_first_portion(more);
            while let Some(idx) = self.work.pop_front() {
                if hints {
                    self.hint_next_turns();
                }
                if only_reports && self.work.len() < portion {
                    only_reports = self.only_reports(idx);
                }
                if self.slots[idx].unsettled {
                    if let Err(e) = self.serve_unsettled(idx, now_us) {
                        return self.end_pass(idx, e);
                    }
                    self.refresh(idx, now_us);
                } else {
                    let s = self.slots[idx].session.as_mut().unwrap();
                    s.on_timer(now_us);
                    self.media_ticks += u64::from(s.has_buffered_media());
                    if !self.blocked {
                        if let Err(e) = self.stage(idx, now_us) {
                            return self.end_pass(idx, e);
                        }
                    }
                    self.refresh_settled(idx, now_us);
                }
            }
            if !more {
                break;
            }
            most = if !only_reports {
                usize::MAX
            } else if let Some(next) = self.next_portion(now_us, portion) {
                next
            } else {
                break;
            };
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
        Ok(())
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

    /// Handles the `n` datagrams of the last `fill`.
    #[inline(always)]
    fn take_batch(&mut self, rx: &mut batch::RecvBatch, n: usize, now_us: u64) {
        if n >= DISTANCE && self.crowded() && self.take_batch_ahead(rx, n, now_us) {
            return;
        }
        for i in 0..n {
            if let Some((from, slice)) = rx.item_mut(i) {
                self.handle_incoming_dgram(now_us, from, slice);
            }
        }
    }

    /// [`take_batch`](Self::take_batch) with hints for the sessions of the
    /// datagrams that follow each one. False: this batch is not worth them,
    /// and nothing was done. (Decided here, out of line: next to the loop in
    /// `take_batch` it cost an engine with one session 10 instructions a
    /// datagram.)
    #[inline(never)]
    fn take_batch_ahead(&mut self, rx: &mut batch::RecvBatch, n: usize, now_us: u64) -> bool {
        if !self.spread_out(n, |k| rx.conn_id(k)) {
            return false;
        }
        let mut ahead = self.look_ahead(|k| rx.conn_id(k));
        for i in 0..n {
            self.hint(&mut ahead, rx.conn_id(i + DISTANCE));
            if let Some((from, slice)) = rx.item_mut(i) {
                self.handle_incoming_dgram(now_us, from, slice);
            }
        }
        true
    }

    /// One receive call per readable burst: it is repeated only while the
    /// kernel fills every message offered (Linux `recvmmsg`; one datagram
    /// per call elsewhere), until `read_most` datagrams were read;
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
        rx.clear_drained();
        let limit = if self.rx_backlog >= 6 {
            MAX_READ_PER_PASS
        } else {
            self.read_most
        };
        while total < limit {
            match rx.fill(&self.sock) {
                Ok(0) => {
                    drained = true;
                    break;
                }
                Ok(n) => {
                    let strays = self.shard.as_ref().map_or(0, |l| l.strays);
                    self.take_batch(&mut rx, n, now_us);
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
        if drained {
            self.rx_backlog = 0;
        } else if res.is_ok() {
            self.rx_backlog = self.rx_backlog.saturating_add(1);
        }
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
        if self.ring_mode {
            // Staged for the ring: it leaves with the pass's submit.
            return Ok(());
        }
        let entries = &mut self.slots;
        let result = self.outbox.flush(
            now,
            |packets, bytes| self.sender.submit(&self.sock, packets, bytes, now),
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
            if let Some(registry) = self.registry.as_ref() {
                registry.reregister(&self.sock, self.token, interest)?;
            }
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
        #[cfg(target_os = "linux")]
        if self.ring_mode {
            return self.stage_ring(idx, now);
        }
        for _ in 0..MAX_SEND_PER_SESSION {
            if self.outbox.full() {
                self.flush_pending(now)?;
                if self.blocked {
                    break;
                }
            }
            let e = &mut self.slots[idx];
            let s = e.session.as_mut().unwrap();
            let Some((path, n)) = s.poll_transmit(now, self.outbox.slot()) else {
                break;
            };
            let expires = now.saturating_add(s.latency_us().clamp(1, 100_000));
            let dst = destination(s, path, &e.peer);
            self.outbox.commit(n, dst, idx, e.local_id, expires);
        }
        Ok(())
    }

    /// The earliest actionable deadline across the socket. (A thread that is
    /// about to sleep for it asks [`prepare_wait`](Self::prepare_wait) first.)
    pub fn next_timeout(&self, now: Instant) -> Option<Duration> {
        if self.read_again
            || self.shard_again
            || self.rx_batch.as_ref().is_some_and(|rx| rx.oversized())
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
            #[cfg(target_os = "linux")]
            let retry = self.ring_retry_at(t);
            #[cfg(not(target_os = "linux"))]
            let retry = t.saturating_add(1_000);
            due.map(|d| if d <= t { retry } else { d })
        } else {
            due
        };
        #[cfg(target_os = "linux")]
        let staged = self.ring_deadline();
        #[cfg(not(target_os = "linux"))]
        let staged = None;
        let wake_at = self.adm.wake_at.min(self.tidy.at_us);
        due.into_iter()
            .chain(self.outbox.deadline())
            .chain(staged)
            .chain((wake_at != u64::MAX).then_some(wake_at))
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
mod shutdown_tests {
    use super::*;

    /// Nobody reads the socket of an engine that was shut down. A poller that
    /// reports it for as long as there is something to read would end every
    /// later wait of the caller's at once.
    #[test]
    fn an_engine_that_was_shut_down_ends_no_more_waits() {
        const TIME: Duration = Duration::from_millis(50);
        let mut poll = Poll::new().unwrap();
        let any = "127.0.0.1:0".parse().unwrap();
        let engine = |token| Engine::bind(poll.registry(), Token(token), any, false).unwrap();
        let (mut shut, open) = (engine(1), engine(2));
        shut.shutdown().unwrap();
        let from = UdpSocket::bind(any).unwrap();
        from.send_to(&[0; 40], shut.local_addr()).unwrap();
        let mut events = Events::with_capacity(4);
        let start = Instant::now();
        poll.poll(&mut events, Some(TIME)).unwrap();
        assert!(events.is_empty() && start.elapsed() >= TIME, "{events:?}");
        // The other one goes on, and once more changes nothing.
        shut.shutdown().unwrap();
        from.send_to(&[0; 40], open.local_addr()).unwrap();
        poll.poll(&mut events, Some(Duration::from_secs(20))).unwrap();
        assert!(events.iter().map(|e| e.token()).eq([open.token()]));
    }
}

#[cfg(test)]
mod timer_index_tests {
    use super::*;

    fn engine_with(n: usize) -> (Poll, Engine, Vec<usize>) {
        let poll = Poll::new().unwrap();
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

    fn engine(poll: &Poll, token: usize) -> Engine {
        Engine::bind(poll.registry(), Token(token), ANY.parse().unwrap(), false).unwrap()
    }

    /// A real post-quantum ClientHello, captured from a caller engine that
    /// was pointed at a plain socket.
    fn captured_hello(cfg: &SessionConfig) -> Vec<u8> {
        let fake = std::net::UdpSocket::bind(ANY).unwrap();
        fake.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let poll = Poll::new().unwrap();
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
        let poll = Poll::new().unwrap();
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
        assert!(
            st.send_syscalls + st.uring_enters >= 1,
            "the reply was attempted: {st:?}"
        );
        for _ in 0..3 {
            lst.handle_incoming_dgram(now_us, from, &mut hello);
            lst.service(now).expect("nor is a refused retransmit reply");
        }
        assert_eq!(lst.io_stats().send_packets, 0);
    }
}

#[cfg(test)]
mod server_pqc_tests {
    use super::*;

    const ANY: &str = "127.0.0.1:0";

    fn pqc_state(lst: &Engine) -> ServerPqc<'_> {
        lst.slots
            .iter()
            .find(|e| e.session.is_some())
            .expect("the listener has one session")
            .pqc()
    }

    /// A listener keeps the ServerHello's ML-KEM ciphertext only until its
    /// caller has sent a packet that passed AEAD verification.
    ///
    /// The caller talks to a plain socket (`relay`) that stands for the
    /// network: what it reads is handed to the listener by hand and the
    /// listener's answers come back to it, so the test decides which
    /// datagrams arrive, in which order and how often.
    #[test]
    fn ciphertext_is_freed_after_an_authenticated_packet_and_not_before() {
        let cfg = SessionConfig::default();
        let relay = std::net::UdpSocket::bind(ANY).unwrap();
        relay
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let poll = Poll::new().unwrap();
        let mut lst = Engine::bind(poll.registry(), Token(1), ANY.parse().unwrap(), false).unwrap();
        lst.set_listen_config(cfg.clone());
        let mut caller =
            Engine::bind(poll.registry(), Token(2), ANY.parse().unwrap(), false).unwrap();
        let caller_addr = caller.local_addr();

        let mut buf = [0u8; 2048];
        let mut from_relay = |what: &str| -> Vec<u8> {
            let (n, _) = relay.recv_from(&mut buf).unwrap_or_else(|e| panic!("{what}: {e}"));
            buf[..n].to_vec()
        };
        let give = |lst: &mut Engine, dgram: &[u8]| {
            let now = Instant::now();
            let now_us = lst.now_us(now);
            let mut copy = dgram.to_vec();
            lst.handle_incoming_dgram(now_us, relay_addr, &mut copy);
            lst.service(now).unwrap();
        };

        // First hello: a session, and a ServerHello with the ciphertext.
        let id = caller.connect(Instant::now(), relay_addr, cfg.clone());
        let hello = from_relay("the ClientHello");
        give(&mut lst, &hello);
        let first = from_relay("the ServerHello");
        assert_eq!(first.len(), HELLO_LEN + MLKEM768_CT_LEN);
        assert!(matches!(pqc_state(&lst), ServerPqc::Cached(..)));

        // The caller has not seen it yet: a retransmitted hello gets the
        // same bytes again.
        give(&mut lst, &hello);
        let again = from_relay("the repeated ServerHello");
        assert_eq!(again, first, "a retransmit is answered with the cached reply");
        assert_eq!(lst.io_stats().hello_reanswered, 1);

        // The ServerHello reaches the caller, which starts sending media.
        relay.send_to(&first, caller_addr).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !caller.is_connected(id) {
            assert!(Instant::now() < deadline, "the caller never connected");
            std::thread::sleep(Duration::from_millis(1));
            caller.service(Instant::now()).unwrap();
        }
        assert!(caller.is_encrypted(id));
        caller
            .send_frame(Instant::now(), id, 1, Priority::Idr, &[7u8; 600])
            .expect("the frame is queued");
        caller.service(Instant::now()).unwrap();
        // Whatever the caller sends ahead of its media (a path probe) is
        // accepted by the session without authentication: it must not
        // count as proof.
        let media = loop {
            let dgram = from_relay("the first media datagram");
            match CommonHeader::decode(&dgram).map(|h| h.pkt_type) {
                Some(PacketType::SourceData) => break dgram,
                Some(PacketType::PathProbe) => {
                    give(&mut lst, &dgram);
                    assert!(matches!(pqc_state(&lst), ServerPqc::Cached(..)));
                }
                other => panic!("unexpected {other:?} from the caller"),
            }
        };

        // A forged copy (one payload bit flipped) fails its tag: it proves
        // nothing, the ciphertext stays and a hello is still answered.
        let mut forged = media.clone();
        let at = forged.len() - 20;
        forged[at] ^= 1;
        give(&mut lst, &forged);
        assert!(matches!(pqc_state(&lst), ServerPqc::Cached(..)));
        give(&mut lst, &hello);
        assert_eq!(lst.io_stats().hello_reanswered, 2);
        loop {
            let dgram = from_relay("the third ServerHello");
            if CommonHeader::decode(&dgram).map(|h| h.pkt_type) == Some(PacketType::Handshake) {
                assert_eq!(dgram, first);
                break;
            }
        }

        // The genuine datagram verifies: confirmed, ciphertext freed.
        give(&mut lst, &media);
        assert!(matches!(pqc_state(&lst), ServerPqc::Confirmed));
        let accepted = lst.pop_accepted().unwrap();
        assert_eq!(lst.stats(accepted).unwrap().pkts_recv, 1);

        // A stale hello copy now gets no answer at all: neither the cached
        // reply nor a plain hello (this session has no pre-shared key).
        let sent_hellos = |lst: &Engine| lst.io_stats().hello_reanswered;
        let before = sent_hellos(&lst);
        for _ in 0..3 {
            give(&mut lst, &hello);
        }
        assert_eq!(sent_hellos(&lst), before);
        assert!(lst.hello_replies.is_empty());
        relay
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let mut seen = [0u8; 2048];
        while let Ok((n, _)) = relay.recv_from(&mut seen) {
            let kind = CommonHeader::decode(&seen[..n]).map(|h| h.pkt_type);
            assert_ne!(kind, Some(PacketType::Handshake), "a hello was answered");
        }
    }

    /// A pre-shared-key listener never holds a ciphertext and keeps
    /// answering retransmitted hellos with the signed plain ServerHello.
    #[test]
    fn pre_shared_key_sessions_keep_answering_hellos() {
        let (k1, k2) = ([9u8; 32], [3u8; 32]);
        let side = |tx, rx| SessionConfig {
            crypto: Some(wavey_rt_core::SessionCrypto::from_keys(tx, rx)),
            ..SessionConfig::default()
        };
        let (cfg, listen) = (side(k1, k2), side(k2, k1));
        let relay = std::net::UdpSocket::bind(ANY).unwrap();
        relay
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let poll = Poll::new().unwrap();
        let mut lst = Engine::bind(poll.registry(), Token(1), ANY.parse().unwrap(), false).unwrap();
        lst.set_listen_config(listen);
        let mut caller =
            Engine::bind(poll.registry(), Token(2), ANY.parse().unwrap(), false).unwrap();
        caller.connect(Instant::now(), relay_addr, cfg);
        let mut buf = [0u8; 2048];
        let (n, _) = relay.recv_from(&mut buf).expect("the ClientHello");
        let hello = buf[..n].to_vec();
        for round in 1..=3u64 {
            let now = Instant::now();
            let now_us = lst.now_us(now);
            let mut copy = hello.clone();
            lst.handle_incoming_dgram(now_us, relay_addr, &mut copy);
            lst.service(now).unwrap();
            let (n, _) = relay.recv_from(&mut buf).expect("a ServerHello");
            assert_eq!(n, HELLO_LEN);
            assert!(matches!(pqc_state(&lst), ServerPqc::Never));
            assert_eq!(lst.io_stats().hello_reanswered, round - 1);
        }
    }
}

#[cfg(test)]
mod rx_cost_probe {
    use super::*;

    /// The receive check for path 0 reads the slot's copy of the peer
    /// address. It must agree with the session's path table whoever moved
    /// path 0: the peer (an accepted datagram from a new address) or the
    /// application (`add_path`). Other paths are checked in the table.
    #[test]
    fn path_zero_check_follows_the_peer_address() {
        let poll = Poll::new().unwrap();
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut rx = Engine::bind(poll.registry(), Token(1), any, false).unwrap();
        let addr = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
        let (a, b, c, stranger) = (addr(9), addr(10), addr(11), addr(12));
        let cfg = SessionConfig {
            delivery_mode: wavey_rt_core::DeliveryMode::Immediate,
            fec_mode: FecMode::Off,
            ..SessionConfig::default()
        };
        let mut c_rx = cfg.clone();
        c_rx.peer_conn_id = 0x4000_0001;
        let rx_id = rx.add_session(a, c_rx, None);
        let mut c_tx = cfg;
        c_tx.local_conn_id = 0x4000_0001;
        c_tx.peer_conn_id = rx_id;
        let mut tx = Session::new(c_tx);
        tx.paths_mut().add_or_update(0, any, 0);
        let mut fid = 0u32;
        let mut wire = [0u8; MAX_DATAGRAM_LEN];
        // One fresh cleartext datagram on `path` from `from`; true when
        // the session took it.
        let mut offer = |rx: &mut Engine, path: u8, from: SocketAddr| -> bool {
            let now_us = rx.now_us(Instant::now()) + u64::from(fid) * 1_000;
            tx.send_unit(now_us, fid, 0, 1, Priority::Ref, &[7u8; 64])
                .expect("unit queued");
            fid += 1;
            let n = tx.poll_transmit(now_us, &mut wire).expect("a datagram").1;
            wire[1] = path;
            let before = rx.stats(rx_id).unwrap().pkts_recv;
            rx.handle_local_dgram(now_us, from, &mut wire[..n]);
            rx.stats(rx_id).unwrap().pkts_recv == before + 1
        };
        assert!(offer(&mut rx, 0, a), "the session's own peer");
        assert!(!offer(&mut rx, 0, stranger), "cleartext from an unknown address");
        assert!(!offer(&mut rx, 1, c), "a path that was never added");

        // The application moves path 0: the old address stops matching.
        assert!(rx.add_path(rx_id, 0, b));
        assert!(offer(&mut rx, 0, b));
        assert!(!offer(&mut rx, 0, a));
        let slot = rx.slot_of(rx_id).unwrap();
        assert_eq!(rx.slots[slot].peer, b);
        let table = rx.slots[slot].session.as_mut().unwrap().paths_mut();
        assert_eq!((table.paths().len(), table.peer_of(0)), (1, Some(b)));
        // The ClientHello index followed the move.
        assert!(rx.hello_index.contains_key(&(b, 0x4000_0001, 0)));
        assert!(!rx.hello_index.contains_key(&(a, 0x4000_0001, 0)));

        // A second path is looked up in the table and leaves path 0 alone.
        assert!(rx.add_path(rx_id, 1, c));
        assert!(offer(&mut rx, 1, c));
        assert!(!offer(&mut rx, 1, b));
        assert!(offer(&mut rx, 0, b));
        assert!(!offer(&mut rx, 0, c));
        assert_eq!(rx.slots[slot].peer, b);
    }

    /// Timing probe, not a pass/fail test: nanoseconds the engine spends
    /// on one received media datagram (`handle_local_dgram`: header decode,
    /// session lookup, path check, session receive, path touch, schedule)
    /// with `RX_COST_SESSIONS` sessions taking turns, so each datagram
    /// meets a session whose state has left the cache.
    ///
    /// `cargo test --release -p wavey-rt-mio --lib rx_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "timing probe"]
    fn rx_cost_per_datagram() {
        let n: usize = std::env::var("RX_COST_SESSIONS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1024);
        // Fewer rounds than the senders' ring has slots: nothing here
        // acknowledges what they send.
        let rounds = (400_000 / n).clamp(40, 200);
        let poll = Poll::new().unwrap();
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut rx = Engine::bind(poll.registry(), Token(1), any, false).unwrap();
        let from: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let cfg = SessionConfig {
            ring_slots: 256,
            delivery_mode: wavey_rt_core::DeliveryMode::Immediate,
            fec_mode: FecMode::Off,
            ..SessionConfig::default()
        };
        // One sending session per receiving one, driven by hand.
        let mut pairs: Vec<(Session, u32)> = (0..n)
            .map(|k| {
                let tx_id = 0x4000_0000 + k as u32;
                let mut c = cfg.clone();
                c.peer_conn_id = tx_id;
                let rx_id = rx.add_session(from, c, None);
                let mut c = cfg.clone();
                c.local_conn_id = tx_id;
                c.peer_conn_id = rx_id;
                let mut s = Session::new(c);
                s.paths_mut().add_or_update(0, any, 0);
                (s, rx_id)
            })
            .collect();
        let unit = [0x42u8; 100];
        let mut wire = vec![[0u8; MAX_DATAGRAM_LEN]; n];
        let mut lens = vec![0usize; n];
        let mut per_round: Vec<f64> = Vec::with_capacity(rounds);
        // A clock of its own, one millisecond a round, so pacing never
        // holds a unit back however fast the rounds go by.
        let start_us = rx.now_us(Instant::now()) + 1_000_000;
        for round in 0..rounds {
            let now_us = start_us + round as u64 * 1_000;
            let now = rx.epoch + Duration::from_micros(now_us);
            for (k, (s, _)) in pairs.iter_mut().enumerate() {
                s.send_unit(now_us, round as u32, 0, 1, Priority::Ref, &unit)
                    .expect("unit queued");
                lens[k] = s.poll_transmit(now_us, &mut wire[k]).expect("a datagram").1;
            }
            let t = Instant::now();
            for k in 0..n {
                rx.handle_local_dgram(now_us, from, &mut wire[k][..lens[k]]);
            }
            let ns = t.elapsed().as_nanos();
            // Outside the timed part: give every session the turn its
            // datagram asked for (that is what lists it as ready), then
            // take the media so the rings never fill.
            rx.collect_due(u64::MAX);
            while let Some(i) = rx.work.pop_front() {
                rx.refresh(i, now_us);
            }
            let got = rx.drain_ready(now, 64, usize::MAX, |_, _, _| ());
            assert_eq!(got, n, "round {round}: every datagram is delivered");
            if round >= 5 {
                per_round.push(ns as f64 / n as f64);
            }
        }
        per_round.sort_by(f64::total_cmp);
        println!(
            "RXCOST sessions={n} rounds={} ns_per_dgram min={:.1} p10={:.1} median={:.1}",
            per_round.len(),
            per_round[0],
            per_round[per_round.len() / 10],
            per_round[per_round.len() / 2]
        );
    }
}

#[cfg(all(test, unix))]
mod forward_tests {
    use super::*;

    #[test]
    fn a_forwarded_batch_comes_back_to_the_shard_that_made_it() {
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let group = ShardGroup::bind(any, 2, &EngineConfig::default()).unwrap();
        let link = |index| {
            let seat = group.take_seat(index).unwrap();
            group.link(index, seat.inbox, seat.spent)
        };
        let (mut a, mut b) = (link(0), link(1));
        let mut memory = std::collections::HashSet::new();
        for round in 0..20u8 {
            a.forward(1, any, &[round; 100]);
            a.post_all();
            let batch = b.inbox.try_recv().unwrap();
            assert_eq!((batch.home, &batch.data[..]), (0, &[round; 100][..]));
            memory.insert(batch.data.as_ptr());
            b.give_back(batch);
        }
        assert_eq!(memory.len(), 2, "one under way, one being filled");
        // A shard that sends no more keeps a bounded number of them.
        for _ in 0..2 {
            for _ in 0..FORWARD_QUEUE {
                a.forward(1, any, &[0; 100]);
                a.post_all();
            }
            while let Some(batch) = b.inbox.try_recv() {
                b.give_back(batch);
            }
        }
        let back = std::iter::from_fn(|| a.spent.try_recv()).count();
        assert_eq!(back, FORWARD_SPENT);
        assert_eq!(a.dropped + b.dropped, 0);
    }

    /// Two engines of a group, with the polls their wakers belong to.
    fn engines() -> [(Poll, Engine); 2] {
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let group = ShardGroup::bind(any, 2, &EngineConfig::default()).unwrap();
        [0, 1].map(|i| {
            let poll = Poll::new().unwrap();
            let waker = Arc::new(Waker::new(poll.registry(), Token(9)).unwrap());
            let engine = group.engine(i, poll.registry(), Token(i), waker);
            (poll, engine.unwrap())
        })
    }

    /// The engine itself sends the memory home, it does not free it.
    #[test]
    fn an_engine_returns_what_it_was_forwarded() {
        let [(_p, mut a), (_q, mut b)] = engines();
        let from: SocketAddr = "127.0.0.1:9".parse().unwrap();
        for round in 1..=20 {
            let link = a.shard.as_mut().unwrap();
            link.forward(1, from, &[0; 100]);
            let memory = link.out[1].data.as_ptr();
            link.post_all();
            b.drain_shard_inbox(0);
            assert_eq!(b.shard.as_ref().unwrap().received, round);
            let back = a.shard.as_mut().unwrap().spent.try_recv();
            let back = back.expect("freed by the wrong shard");
            assert_eq!((back.data.as_ptr(), back.items.len()), (memory, 0));
        }
    }

    /// More was forwarded than is taken in one pass, and then nothing: no
    /// further ring says that the rest is there.
    #[test]
    fn what_one_pass_leaves_in_the_inbox_the_next_one_finds() {
        const BATCHES: usize = 2 * MAX_READ_PER_PASS / FORWARD_BATCH + 1;
        let [(_p, mut a), (_q, mut b)] = engines();
        let from: SocketAddr = "127.0.0.1:9".parse().unwrap();
        for _ in 0..BATCHES * FORWARD_BATCH {
            a.shard.as_mut().unwrap().forward(1, from, &[0; 20]);
        }
        let mut received = Vec::new();
        for _ in 0..4 {
            b.drain_shard_inbox(0);
            received.push((b.shard.as_ref().unwrap().received as usize, b.shard_again));
        }
        let all = (BATCHES * FORWARD_BATCH, false);
        let want = [
            (MAX_READ_PER_PASS, true),
            (2 * MAX_READ_PER_PASS, true),
            all,
            all,
        ];
        assert_eq!(received, want);
    }
}

#[cfg(test)]
mod hello_desk_tests {
    use super::*;

    const QUEUE: usize = 4;

    /// An engine with a handshake worker, and its poll.
    fn engine() -> (Poll, Engine) {
        let poll = Poll::new().unwrap();
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut engine = Engine::bind(poll.registry(), Token(0), any, true).unwrap();
        let worker = HandshakeWorker::spawn(1, QUEUE).unwrap();
        let waker = Arc::new(Waker::new(poll.registry(), Token(1)).unwrap());
        engine.set_handshake_worker(&worker, waker);
        (poll, engine)
    }

    /// The hello of caller `n`. Its key material is nonsense: the worker
    /// has as much to do, and the engine rejects it.
    fn park(engine: &mut Engine, n: usize) {
        let hs = HandshakePayload {
            pubkey: [9; 32],
            cookie: [0; 32],
            latency_us: 1,
            max_payload: 1_000,
            fec_enabled: false,
            encrypted: true,
            peer_conn_id: 1 + n as u32,
        };
        let from = SocketAddr::from(([127, 0, 0, 1], 1_000 + n as u16));
        let ek = [0xFF; MLKEM768_EK_LEN];
        engine.park_hello(0, (from, hs.peer_conn_id, 0), &hs, 0, Some(&ek));
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < end, "{what}");
            std::thread::yield_now();
        }
    }

    /// Every result that is taken makes room for another job: the worker is
    /// in use for as long as the engine lives.
    #[test]
    fn the_worker_never_stops_being_used() {
        let (_poll, mut engine) = engine();
        let all = 5 * engine.hello_worker.as_ref().unwrap().inbox.done.capacity();
        for n in 0..all {
            park(&mut engine, n);
            assert_eq!(engine.hello_stats.offloaded, n as u64 + 1);
            wait_for("no answer from the worker", || {
                engine.run_handshakes(0);
                engine.hello_pending.is_empty()
            });
            assert_eq!(engine.hello_worker.as_ref().unwrap().out, 0);
        }
        assert_eq!(engine.hello_stats.rejected, all as u64);
    }

    /// An engine that does not look for its results lends the worker no
    /// more jobs than there is room for results, so the worker goes on
    /// serving other engines.
    #[test]
    fn an_engine_that_stands_still_does_not_hold_up_the_worker() {
        let (_poll, mut engine) = engine();
        let desk = engine.hello_worker.as_ref().unwrap();
        let (worker, room) = (desk.worker.clone(), desk.inbox.done.capacity());
        for n in 0..room + 3 {
            park(&mut engine, n);
            // (Each job has a handle to the inbox until it is finished.)
            wait_for("the worker stands still", || {
                Arc::strong_count(&engine.hello_worker.as_ref().unwrap().inbox) == 1
            });
        }
        assert_eq!(engine.hello_worker.as_ref().unwrap().out, room);
        assert_eq!(engine.hello_stats.offloaded, room as u64);
        assert_eq!(engine.hello_fifo.len(), 3, "for this thread to do");

        let (_other_poll, mut other) = self::engine();
        let waker = other.hello_worker.take().unwrap().inbox.waker.clone();
        other.set_handshake_worker_with(&worker, waker);
        park(&mut other, 0);
        wait_for("the worker serves nobody else", || {
            other.run_handshakes(0);
            other.hello_pending.is_empty()
        });
    }
}
