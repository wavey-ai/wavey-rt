//! High-level Rust client SDK for `wavey-rt`.
//!
//! Provides ergonomic [`Sender`], [`Listener`], and [`Receiver`] handles built
//! on [`wavey_rt_mio::Engine`] and [`crate::mesh::FrameReassembler`] with
//! automatic 1-RTT handshakes, background non-blocking `mio` I/O threads, and
//! live [`SessionStats`] snapshots.
//!
//! # Threads
//!
//! Every handle here is `Send + Sync`. The I/O threads never block on the
//! application and never wait for a lock:
//!
//! * [`Sender::send_frame`] is one queue push; the I/O thread's waker is
//!   written only when that thread is asleep. The frame's bytes are not
//!   copied: the `Vec` moves to the I/O thread and is sent in place.
//! * Completed frames wait for the application in a **bounded** queue per
//!   [`Receiver`] ([`ClientConfig::max_queued_frames`] and
//!   [`ClientConfig::max_queued_bytes`]). When a consumer falls that far
//!   behind, the **oldest** queued frames are dropped to admit the newest
//!   and counted in [`Receiver::dropped_frames`]: a real-time receiver
//!   wants the frame that just arrived, not a backlog, and the I/O thread
//!   must never stall or grow without limit behind a slow reader.
//! * Accepted connections wait for [`Listener::accept`] in a queue of
//!   [`ClientConfig::accept_backlog`] places. A connection that finds it
//!   full is **not** closed (its caller's `connect` has already returned):
//!   it stays connected and waits in line for a place, counted in
//!   [`Listener::backlogged_connections`]. The line is bounded too: while
//!   [`ListenerLimits::max_waiting`] connections stand in it, new callers
//!   are not answered.
//! * Statistics are published through a lock-free snapshot; reading them
//!   never waits for an I/O thread.
//!
//! # Async
//!
//! Every method that waits has an `_async` twin: [`Sender::connect_async`],
//! [`Sender::send_frame_async`], [`Listener::accept_async`],
//! [`Receiver::recv_frame_async`]. They are plain [`std::future::Future`]s
//! over the same queues and I/O threads and work on any executor; this crate
//! depends on none and starts no thread for them. The I/O thread wakes the
//! task directly. They hold no lock across an `.await`, are `Send`, and are
//! **cancel-safe**: a future dropped before it is ready (the losing branch of
//! a `select!`, an elapsed timeout) has taken no frame or connection out of a
//! queue and has queued none, and a wake-up it had been given goes to the
//! next waiting task. Timeouts are the executor's. Threads and tasks may wait
//! on one handle at the same time.
//!
//! The other methods do not block and may be called from a task as they are,
//! except [`Receiver::stats_now`] and dropping or closing a [`Sender`] or
//! [`Listener`], which joins its I/O thread (one pass of its loop).
//!
//! # Quick Start
//!
//! ```no_run
//! use std::net::SocketAddr;
//! use wavey_rt::client::{ClientConfig, Listener, Sender};
//! use wavey_rt::mesh::MediaLane;
//!
//! let listener = Listener::bind(
//!     "127.0.0.1:0".parse().unwrap(),
//!     ClientConfig::for_lane(MediaLane::BroadcastIngest, 60),
//! )?;
//! let addr: SocketAddr = listener.local_addr();
//!
//! let sender = Sender::connect(
//!     addr,
//!     ClientConfig::for_lane(MediaLane::BroadcastIngest, 60),
//! )?;
//! let receiver = listener.accept()?;
//!
//! sender.send_keyframe(vec![0x47; 32_000])?;
//! let frame = receiver.recv_frame()?;
//! assert_eq!(frame.payload.len(), 32_000);
//! # Ok::<(), std::io::Error>(())
//! ```

use crate::mailbox::{answer, Asked, Asker, Empty, Mailbox, Refused};
use crate::mesh::{FrameReassembler, MediaLane, ReassembledObject};
use crate::stats_cell::StatsCell;
use crate::tasks::{Admission, TaskGate};
use crate::wake::WakeGate;
use mio::{Poll, Token, Waker};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use wavey_rt_core::{
    FecMode, OptimizeFor, Priority, SessionConfig, SessionLimits, SessionStats, SharedPayload,
};
use wavey_rt_mio::{
    AdmissionLimits, Engine, EngineConfig, HandshakeWorker, SocketTuning, Waiter,
};

const WAKE_TOKEN: Token = Token(0);
const SOCK_TOKEN: Token = Token(1);

/// Configuration for [`Sender`] and [`Listener`] client SDK endpoints.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// Transport lane profile (broadcast ingest, 4K mesh backbone, or studio audio).
    pub lane: MediaLane,
    /// Target playout or recovery budget in milliseconds.
    pub latency_ms: u64,
    /// Local UDP bind address for outbound [`Sender`] sockets (default `0.0.0.0:0`).
    pub bind_addr: SocketAddr,
    /// Optional pacing bandwidth ceiling in bytes/second.
    pub max_bitrate_bps: Option<u64>,
    /// Optional override for the lane's default [`FecMode`].
    pub fec_mode: Option<FecMode>,
    /// Optional high-level optimization target (`Latency`, `Stability`, or `Auto`).
    pub optimize_for: Option<OptimizeFor>,
    /// Maximum time [`Sender::connect`] waits for the 1-RTT handshake.
    pub handshake_timeout: Duration,
    /// Maximum in-flight frames held by each [`Receiver`]'s [`FrameReassembler`].
    pub max_reassembly_frames: usize,
    /// Memory a [`Receiver`] takes for frames on the strength of what their
    /// headers announce, before the bytes are there (default 4 MiB); see
    /// [`FrameReassembler::with_reserve`].
    pub reassembly_reserve_bytes: usize,
    /// How much work and memory the peer may take; the defaults suit every
    /// lane.
    pub session_limits: SessionLimits,
    /// Optional `SO_REUSEPORT` flag for [`Listener::bind`].
    pub reuse_port: bool,
    /// Most completed frames a [`Receiver`] holds for the application
    /// before the oldest are dropped (default 1,024).
    pub max_queued_frames: usize,
    /// Most payload bytes a [`Receiver`] holds for the application before
    /// the oldest frames are dropped (default 64 MiB). The newest frame is
    /// always kept, whatever its size.
    pub max_queued_bytes: usize,
    /// Places in the queue of accepted connections [`Listener::accept`]
    /// takes from (default 1,024).
    ///
    /// A connection is accepted when its handshake completes, which is
    /// when the caller's [`Sender::connect`] returns; the listener cannot
    /// decline it before that. A connection that finds the queue full is
    /// therefore kept, not closed: it stays connected, waits in line
    /// behind the queue in the order it arrived and is handed to `accept`
    /// when there is a place ([`Listener::backlogged_connections`] counts
    /// them). For the caller nothing differs: its frames are received and
    /// held under [`max_queued_frames`](Self::max_queued_frames) /
    /// [`max_queued_bytes`](Self::max_queued_bytes) until the application
    /// accepts and reads, as for any slow reader. How many may stand in
    /// that line is [`ListenerLimits::max_waiting`]; how many connections
    /// the listener carries in all is
    /// [`AdmissionLimits::max_sessions`]. An application that wants fewer
    /// accepts and drops the receivers it does not want (dropping a
    /// [`Receiver`] closes its session).
    pub accept_backlog: usize,
    /// [`Listener`]: run the key exchange of incoming connections on a
    /// worker thread instead of the I/O thread, so a burst of new
    /// contributors does not delay established ones (default true).
    pub handshake_worker: bool,
    /// Pin the I/O thread to this CPU (Linux only; default `None`).
    pub pin_core: Option<usize>,
}

/// Limits of a [`Listener`] ([`Listener::bind_with`]).
///
/// Build one with `ListenerLimits::default()` and change the fields you
/// need; new limits are added here without breaking callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ListenerLimits {
    /// Most connections that wait in line behind a full accept queue
    /// ([`ClientConfig::accept_backlog`]). While the line is this long,
    /// new callers are not answered: they repeat their hello until there is
    /// room again, or until their
    /// [`handshake_timeout`](ClientConfig::handshake_timeout). Connections
    /// whose handshake was under way when the line filled up still join it.
    /// Default 4,096.
    pub max_waiting: usize,
    /// What callers can make the listener do before they have shown that
    /// they are there, and how many connections it carries. A connection
    /// whose contributor never sends anything stays open like any quiet
    /// one; where all of them send soon after they connect,
    /// [`AdmissionLimits::heard_timeout`] ends it.
    pub admission: AdmissionLimits,
}

impl Default for ListenerLimits {
    fn default() -> Self {
        Self {
            max_waiting: 4_096,
            admission: AdmissionLimits::default(),
        }
    }
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self::for_lane(MediaLane::BroadcastIngest, 120)
    }
}

impl ClientConfig {
    /// Creates a client configuration tuned for `lane` with a `latency_ms` recovery budget.
    pub fn for_lane(lane: MediaLane, latency_ms: u64) -> Self {
        Self {
            lane,
            latency_ms: latency_ms.max(1),
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            max_bitrate_bps: None,
            fec_mode: None,
            optimize_for: None,
            handshake_timeout: Duration::from_secs(5),
            max_reassembly_frames: 128,
            reassembly_reserve_bytes: FrameReassembler::DEFAULT_RESERVE,
            session_limits: SessionLimits::default(),
            reuse_port: false,
            max_queued_frames: 1_024,
            max_queued_bytes: 64 * 1024 * 1024,
            accept_backlog: 1_024,
            handshake_worker: true,
            pin_core: None,
        }
    }

    /// Sets the local UDP bind address for outbound [`Sender`] sockets.
    pub fn with_bind_addr(mut self, addr: SocketAddr) -> Self {
        self.bind_addr = addr;
        self
    }

    /// Sets a pacing ceiling in bits per second.
    pub fn with_max_bitrate_bps(mut self, bps: u64) -> Self {
        self.max_bitrate_bps = Some(bps);
        self
    }

    /// Overrides the lane's default [`FecMode`].
    pub fn with_fec_mode(mut self, mode: FecMode) -> Self {
        self.fec_mode = Some(mode);
        self
    }

    /// Selects a latency-vs-stability optimization profile (`Latency`, `Stability`, or `Auto`).
    pub fn with_optimize_for(mut self, target: OptimizeFor) -> Self {
        self.optimize_for = Some(target);
        self
    }

    /// Sets the 1-RTT handshake timeout for [`Sender::connect`].
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Sets the maximum number of concurrent incomplete frames buffered per receiver.
    pub fn with_max_reassembly_frames(mut self, max_frames: usize) -> Self {
        self.max_reassembly_frames = max_frames.max(8);
        self
    }

    /// Bounds the memory each receiver takes for frames ahead of their bytes.
    pub fn with_reassembly_reserve(mut self, bytes: usize) -> Self {
        self.reassembly_reserve_bytes = bytes;
        self
    }

    /// Sets how much work and memory a peer may take.
    pub fn with_session_limits(mut self, limits: SessionLimits) -> Self {
        self.session_limits = limits;
        self
    }

    /// Enables or disables `SO_REUSEPORT` on [`Listener::bind`].
    pub fn with_reuse_port(mut self, reuse_port: bool) -> Self {
        self.reuse_port = reuse_port;
        self
    }

    /// Bounds the queue of completed frames each [`Receiver`] holds for the
    /// application (frames, payload bytes). Past either bound the oldest
    /// queued frames are dropped and counted.
    pub fn with_receive_queue(mut self, max_frames: usize, max_bytes: usize) -> Self {
        self.max_queued_frames = max_frames.max(1);
        self.max_queued_bytes = max_bytes;
        self
    }

    /// Sets how many accepted connections are queued for
    /// [`Listener::accept`]; see [`accept_backlog`](Self::accept_backlog)
    /// for what happens to those beyond.
    pub fn with_accept_backlog(mut self, connections: usize) -> Self {
        self.accept_backlog = connections.max(1);
        self
    }

    /// Runs incoming handshakes on a worker thread (default) or on the
    /// listener's I/O thread.
    pub fn with_handshake_worker(mut self, on: bool) -> Self {
        self.handshake_worker = on;
        self
    }

    /// Pins the I/O thread to CPU `core` (Linux only).
    pub fn with_pin_core(mut self, core: usize) -> Self {
        self.pin_core = Some(core);
        self
    }

    /// Converts this client configuration into the underlying [`SessionConfig`].
    pub fn to_session_config(&self) -> SessionConfig {
        let mut cfg = self.lane.session_config(self.latency_ms);
        if let Some(bps) = self.max_bitrate_bps {
            cfg.max_bw_bps = bps / 8;
        }
        if let Some(target) = self.optimize_for {
            cfg = cfg.with_optimize_for(target);
        }
        if let Some(mode) = self.fec_mode {
            cfg.fec_mode = mode;
        }
        cfg.limits = self.session_limits;
        cfg
    }
}

/// Frames that wait for a [`Sender`]'s I/O thread at most.
const SEND_QUEUE: usize = 256;

struct SendMsg {
    frame_id: u32,
    priority: Priority,
    payload: Vec<u8>,
}

/// A frame the I/O thread holds until the session has room for it.
enum Outgoing {
    /// Short: copied into the session's slab when queued.
    Copied(SendMsg),
    /// Long: the application's buffer itself, sent in place.
    Shared {
        frame_id: u32,
        priority: Priority,
        payload: SharedPayload,
    },
}

impl Outgoing {
    fn new(msg: SendMsg) -> Self {
        if msg.payload.len() >= crate::SHARE_MIN_BYTES {
            Self::Shared {
                frame_id: msg.frame_id,
                priority: msg.priority,
                payload: SharedPayload::from_vec(msg.payload),
            }
        } else {
            Self::Copied(msg)
        }
    }

    /// False when the session refused the frame (its window is full).
    fn queue(&self, engine: &mut Engine, now: Instant, conn_id: u32) -> bool {
        match self {
            Self::Copied(m) => engine
                .send_frame(now, conn_id, m.frame_id, m.priority, &m.payload)
                .is_some(),
            Self::Shared {
                frame_id,
                priority,
                payload,
            } => engine
                .send_frame_shared(now, conn_id, *frame_id, *priority, payload)
                .is_some(),
        }
    }
}

/// The shorter of an optional wait and a cap.
fn at_most(wait: Option<Duration>, cap: Duration) -> Option<Duration> {
    Some(wait.map_or(cap, |w| w.min(cap)))
}

/// Statistics older than this are refreshed (as often as the I/O threads
/// published them before snapshots became lock-free).
const STATS_PERIOD: Duration = Duration::from_millis(20);
/// How long after the last [`Receiver::stats`] call a listener goes on
/// refreshing the statistics by itself.
const STATS_INTEREST: Duration = Duration::from_secs(2);

/// Outbound `wavey-rt` contributor client.
///
/// Runs a dedicated non-blocking `mio` I/O thread that handles pacing,
/// sliding-window RLNC FEC, coded ARQ, RTT tracking, and keepalives.
///
/// `Sender` is `Send + Sync`: any number of threads may send through one
/// handle. Frames are sent in the order the calls return.
pub struct Sender {
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    conn_id: u32,
    lane: MediaLane,
    next_frame_id: AtomicU32,
    tx: mpsc::SyncSender<SendMsg>,
    gate: Arc<WakeGate>,
    /// Tasks waiting for a place in the queue behind `tx`.
    room: Arc<TaskGate>,
    stop: Arc<AtomicBool>,
    stats: Arc<StatsCell>,
    tuning: SocketTuning,
    thread: Option<JoinHandle<()>>,
}

/// Wakes the waiting tasks when an I/O thread ends, however it ends. Must
/// outlive the thread's end of the queue: whoever is woken tries the queue
/// again and has to find it disconnected. The last field of what the thread
/// owns, therefore.
pub(crate) struct CloseGate(pub(crate) Arc<TaskGate>);

impl Drop for CloseGate {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// A [`Sender`] whose I/O thread runs the handshake. Dropping it stops that
/// thread without waiting for it.
struct Connecting {
    sender: Option<Sender>,
    /// Answered when the session is connected; dropped unanswered when the
    /// I/O thread gives up.
    connected: Asker<()>,
}

impl Connecting {
    fn finish(mut self, connected: bool) -> io::Result<Sender> {
        self.sender.take_if(|_| connected).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "wavey-rt 1-RTT handshake timed out",
            )
        })
    }
}

impl Drop for Connecting {
    fn drop(&mut self) {
        if let Some(sender) = &mut self.sender {
            // Detached: `Sender`'s own `Drop` then has nothing to join.
            sender.thread = None;
        }
    }
}

impl Sender {
    /// Connects to a `wavey-rt` [`Listener`] at `peer` via a 1-RTT handshake.
    pub fn connect(peer: SocketAddr, cfg: ClientConfig) -> io::Result<Self> {
        let patience = cfg.handshake_timeout + Duration::from_millis(200);
        let mut connecting = Self::start(peer, cfg)?;
        let connected = connecting.connected.wait(Some(patience)).is_ok();
        if !connected {
            // Joins the I/O thread, so the socket is closed on return.
            drop(connecting.sender.take());
        }
        connecting.finish(connected)
    }

    /// [`connect`](Self::connect) without blocking the calling thread while
    /// the handshake is under way. It gives up after
    /// [`ClientConfig::handshake_timeout`] by itself. Dropping the future
    /// abandons the attempt: the I/O thread ends and closes the socket.
    ///
    /// The first poll binds the socket and starts the I/O thread, as
    /// `connect` does.
    pub async fn connect_async(peer: SocketAddr, cfg: ClientConfig) -> io::Result<Self> {
        let connecting = Self::start(peer, cfg)?;
        let connected = connecting.connected.answer().await.is_some();
        connecting.finish(connected)
    }

    /// Binds the socket and starts the I/O thread, which begins with the
    /// handshake.
    fn start(peer: SocketAddr, cfg: ClientConfig) -> io::Result<Connecting> {
        let pin = cfg.pin_core;
        let (io, mut connecting) = SenderIo::open(peer, cfg)?;
        let thread = thread::Builder::new()
            .name(format!("wavey-rt-sender-{}", io.conn_id))
            .spawn(move || {
                if let Some(core) = pin {
                    let _ = crate::affinity::pin_current_thread(core);
                }
                io.run()
            })?;
        if let Some(sender) = &mut connecting.sender {
            sender.thread = Some(thread);
        }
        Ok(connecting)
    }

    /// Local UDP socket address bound by this sender.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Remote UDP socket address of the connected listener.
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    /// Local 32-bit `wavey-rt` Connection ID for this session.
    pub fn conn_id(&self) -> u32 {
        self.conn_id
    }

    /// The socket buffer sizes and options the OS granted this sender.
    pub fn socket_tuning(&self) -> SocketTuning {
        self.tuning
    }

    /// Enqueues a frame with an explicit `priority`, returning its assigned `frame_id`.
    pub fn send_frame(&self, priority: Priority, payload: Vec<u8>) -> io::Result<u32> {
        let frame_id = self.next_frame_id.fetch_add(1, Ordering::Relaxed);
        self.send_frame_with_id(frame_id, priority, payload)?;
        Ok(frame_id)
    }

    /// Enqueues a frame with an caller-chosen `frame_id` and `priority`.
    ///
    /// Never blocks: a full queue is `WouldBlock`. The `Vec` is handed to
    /// the I/O thread as it is and sent in place, without a copy.
    pub fn send_frame_with_id(
        &self,
        frame_id: u32,
        priority: Priority,
        payload: Vec<u8>,
    ) -> io::Result<()> {
        let mut msg = Some(SendMsg {
            frame_id,
            priority,
            payload,
        });
        self.offer(&mut msg).unwrap_or_else(|| {
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "wavey-rt sender queue full",
            ))
        })
    }

    /// Moves the message into the queue if there is a place. `None`: full,
    /// and the message is still in `msg`.
    fn offer(&self, msg: &mut Option<SendMsg>) -> Option<io::Result<()>> {
        let closed = || {
            Some(Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "wavey-rt sender is closed",
            )))
        };
        if self.stop.load(Ordering::Acquire) {
            return closed();
        }
        match self.tx.try_send(msg.take().expect("one message")) {
            Ok(()) => {
                // A system call only when the I/O thread is asleep.
                self.gate.notify();
                Some(Ok(()))
            }
            Err(mpsc::TrySendError::Full(back)) => {
                *msg = Some(back);
                None
            }
            Err(mpsc::TrySendError::Disconnected(_)) => closed(),
        }
    }

    /// [`send_frame`](Self::send_frame) that waits for a place in the queue
    /// instead of failing with `WouldBlock`: the pace of the network reaches
    /// the task that produces the frames. With a place free it completes on
    /// the first poll, at the cost of `send_frame`.
    ///
    /// For live media where a late frame is worthless, prefer `send_frame`
    /// and drop the frame when it says `WouldBlock`.
    ///
    /// Dropped before it is ready, the frame has not been queued; its
    /// `frame_id` stays unused. Frames of one task are sent in the order it
    /// awaits them; among tasks that wait, the oldest is woken first.
    pub async fn send_frame_async(&self, priority: Priority, payload: Vec<u8>) -> io::Result<u32> {
        let frame_id = self.next_frame_id.fetch_add(1, Ordering::Relaxed);
        self.send_frame_with_id_async(frame_id, priority, payload)
            .await?;
        Ok(frame_id)
    }

    /// [`send_frame_with_id`](Self::send_frame_with_id) that waits for a
    /// place in the queue (see [`send_frame_async`](Self::send_frame_async)).
    pub async fn send_frame_with_id_async(
        &self,
        frame_id: u32,
        priority: Priority,
        payload: Vec<u8>,
    ) -> io::Result<()> {
        let mut msg = Some(SendMsg {
            frame_id,
            priority,
            payload,
        });
        Admission::new(&self.room, || self.offer(&mut msg)).await
    }

    /// Sends a video frame, tagging keyframes as [`Priority::Idr`] and others as [`Priority::Ref`].
    pub fn send_video(&self, payload: Vec<u8>, is_keyframe: bool) -> io::Result<u32> {
        let prio = self.lane.default_priority(is_keyframe);
        self.send_frame(prio, payload)
    }

    /// Sends a video keyframe (`Priority::Idr`).
    pub fn send_keyframe(&self, payload: Vec<u8>) -> io::Result<u32> {
        self.send_frame(Priority::Idr, payload)
    }

    /// Sends an audio frame (`Priority::Audio`).
    pub fn send_audio(&self, payload: Vec<u8>) -> io::Result<u32> {
        self.send_frame(Priority::Audio, payload)
    }

    /// Returns the latest [`SessionStats`] snapshot from the I/O thread
    /// (published whenever that thread goes idle and every 20 ms while it
    /// is busy). Lock-free.
    pub fn stats(&self) -> Option<SessionStats> {
        self.stats.read()
    }

    /// Poll-waker system calls made on behalf of `send_*` calls so far: at
    /// most one per sleep of the I/O thread.
    pub fn wake_syscalls(&self) -> u64 {
        self.gate.wakes()
    }

    /// Stops the background I/O thread and releases the UDP socket.
    pub fn close(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.gate.wake_now();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// Everything a [`Sender`]'s I/O thread owns. Its loop is a pass
/// ([`turn`](Self::turn)), then a sleep ([`wait`](Self::wait), the only place
/// that blocks), as in the runtime's shards.
struct SenderIo {
    poll: Poll,
    waiter: Waiter,
    engine: Engine,
    conn_id: u32,
    rx: mpsc::Receiver<SendMsg>,
    gate: Arc<WakeGate>,
    room: Arc<TaskGate>,
    stop: Arc<AtomicBool>,
    stats: Arc<StatsCell>,
    /// Told when the session is connected; `None` once it has been. Dropped
    /// untold when the thread gives up.
    handshake: Option<Asked<()>>,
    hs_deadline: Instant,
    last_stats_at: Instant,
    /// The frame at the head of the line: refused by the session (window
    /// full), or taken by the look at the queue that precedes a sleep.
    pending: Option<Outgoing>,
    /// Places made in the queue that waiting tasks have yet to hear of.
    places: usize,
    _closing: CloseGate,
}

/// What follows a pass of a [`SenderIo`].
#[derive(Debug, PartialEq)]
enum Next {
    /// A sleep of at most so long (`None`: no limit). Zero: another pass.
    Wait(Option<Duration>),
    /// The handshake got no answer in time.
    GiveUp,
}

impl SenderIo {
    /// Binds the socket and queues the first handshake message. The handle
    /// that comes with it has no thread yet.
    fn open(peer: SocketAddr, cfg: ClientConfig) -> io::Result<(Self, Connecting)> {
        let poll = Poll::new()?;
        let gate = Arc::new(WakeGate::new(Arc::new(Waker::new(
            poll.registry(),
            WAKE_TOKEN,
        )?)));
        let bind_addr = if cfg.bind_addr.port() == 0 && cfg.bind_addr.ip().is_unspecified() {
            match peer {
                SocketAddr::V4(v4) if v4.ip().is_loopback() => {
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
                }
                SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                SocketAddr::V6(_) => cfg.bind_addr,
            }
        } else {
            cfg.bind_addr
        };
        let mut engine = Engine::bind(poll.registry(), SOCK_TOKEN, bind_addr, false)?;
        let local_addr = engine.local_addr();
        let tuning = engine.socket_tuning();
        crate::check_socket_tuning("sender", &tuning);
        let conn_id = engine.connect(Instant::now(), peer, cfg.to_session_config());

        let (tx, rx) = mpsc::sync_channel::<SendMsg>(SEND_QUEUE);
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(StatsCell::new());
        let room = Arc::new(TaskGate::new());
        let (asked, connected) = answer();
        let now = Instant::now();

        let io = Self {
            poll,
            waiter: Waiter::new(64),
            engine,
            conn_id,
            rx,
            gate: Arc::clone(&gate),
            room: Arc::clone(&room),
            stop: Arc::clone(&stop),
            stats: Arc::clone(&stats),
            handshake: Some(asked),
            hs_deadline: now + cfg.handshake_timeout,
            last_stats_at: now,
            pending: None,
            places: 0,
            _closing: CloseGate(Arc::clone(&room)),
        };
        let sender = Sender {
            local_addr,
            peer_addr: peer,
            conn_id,
            lane: cfg.lane,
            next_frame_id: AtomicU32::new(0),
            tx,
            gate,
            room,
            stop,
            stats,
            tuning,
            thread: None,
        };
        let connecting = Connecting {
            sender: Some(sender),
            connected,
        };
        Ok((io, connecting))
    }

    fn run(mut self) {
        while !self.stop.load(Ordering::Acquire) {
            match self.turn() {
                Next::Wait(timeout) => self.wait(timeout),
                Next::GiveUp => break,
            }
        }
        self.publish();
    }

    fn publish(&self) {
        if let Some(s) = self.engine.stats(self.conn_id) {
            self.stats.publish(&s);
        }
    }

    /// One pass: queue what the application sent, as far as the session has
    /// room, let the engine receive, run timers and send.
    fn turn(&mut self) -> Next {
        let now = Instant::now();

        // The handle exists only once the handshake is done, so there is
        // nothing to take from the queue before that.
        if self.handshake.is_none() {
            loop {
                let frame = match self.pending.take() {
                    Some(frame) => frame,
                    None => match self.rx.try_recv() {
                        Ok(msg) => {
                            self.places += 1;
                            Outgoing::new(msg)
                        }
                        Err(_) => break,
                    },
                };
                if !frame.queue(&mut self.engine, now, self.conn_id) {
                    self.pending = Some(frame);
                    break;
                }
            }
        }
        self.places = self.room.made_room(self.places);

        let _ = self.engine.service(now);
        while self.engine.drain_ready(now, 64, usize::MAX, |_, _, _| ()) != 0 {}

        // True when a task held a lock for longer than a few spins: come
        // back to it shortly.
        let mut busy = self.places != 0;
        if let Some(asked) = &mut self.handshake {
            if self.engine.is_connected(self.conn_id) {
                match asked.answer(()) {
                    Ok(()) => self.handshake = None,
                    Err(()) => busy = true,
                }
            } else if now >= self.hs_deadline {
                return Next::GiveUp;
            }
        }

        let after = Instant::now();
        let mut wait = self.engine.next_timeout(after);
        if self.pending.is_some() {
            wait = at_most(wait, Duration::from_millis(1));
        }
        if self.handshake.is_some() {
            wait = at_most(wait, self.hs_deadline.saturating_duration_since(after));
        }
        if busy {
            wait = at_most(wait, crate::BUSY_RETRY);
        }
        // Going idle: whoever reads the statistics next sees this pass.
        if wait != Some(Duration::ZERO)
            || after.saturating_duration_since(self.last_stats_at) >= STATS_PERIOD
        {
            self.publish();
            self.last_stats_at = after;
        }
        Next::Wait(wait)
    }

    /// Ends a pass. With a zero `timeout` there is no poll, the engine reads
    /// its socket on the next pass. Otherwise the thread sleeps until a
    /// datagram, a wake-up or `timeout`; before that the wake gate is armed
    /// and the queue looked at once more (see `wake`): a frame found there
    /// is kept for the next pass and the sleep is called off.
    fn wait(&mut self, timeout: Option<Duration>) {
        if timeout != Some(Duration::ZERO) {
            // With a refused frame at the head nothing new can be queued:
            // the 1 ms retry is the wake-up, not the senders.
            let armed = self.handshake.is_none() && self.pending.is_none();
            if armed {
                self.gate.arm();
                if let Ok(msg) = self.rx.try_recv() {
                    self.places += 1;
                    self.pending = Some(Outgoing::new(msg));
                }
            }
            let sleep = !armed || self.pending.is_none();
            if sleep {
                let _ = self.waiter.wait(&mut self.poll, timeout);
            }
            if armed {
                self.gate.disarm();
            }
            if sleep {
                self.engine.observe(&self.waiter);
                return;
            }
        }
        self.engine.note_readable();
    }
}

fn listener_closed() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "wavey-rt listener closed")
}

/// Buffers the application handed back with [`Receiver::recycle`].
struct Spare {
    /// Buffers in `bufs`, so the I/O thread looks without the lock.
    count: AtomicU64,
    bufs: Mutex<Vec<Vec<u8>>>,
}

/// Most buffers a [`Receiver`] keeps for reuse.
const SPARE_BUFFERS: usize = 8;

/// What a listener's I/O thread shares with its handles.
struct ListenerShared {
    gate: WakeGate,
    stop: AtomicBool,
    /// A [`Receiver`] was dropped: its session is to be closed.
    abandoned: AtomicBool,
    /// Connections wait in line for a place in the accept queue.
    accept_line: AtomicBool,
    /// A reader found the statistics older than [`STATS_PERIOD`].
    stats_wanted: AtomicBool,
    /// When statistics were last read, in microseconds since `epoch`.
    stats_read_us: AtomicU64,
    /// When the statistics of all sessions were last published, in
    /// microseconds since `epoch` (0: never).
    stats_at_us: AtomicU64,
    epoch: Instant,
    backlogged: AtomicU64,
}

impl ListenerShared {
    fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64 + 1
    }
}

/// Inbound `wavey-rt` session accepted by a [`Listener`].
///
/// Delivers complete reassembled media objects ([`ReassembledObject`]) from one
/// contributor connection.
///
/// `Receiver` is `Send + Sync`; several threads may take frames from one
/// handle (each frame goes to one of them). Frames wait in a bounded queue:
/// see [`dropped_frames`](Self::dropped_frames). Dropping the handle closes
/// the session.
pub struct Receiver {
    conn_id: u32,
    frames: Arc<Mailbox<ReassembledObject>>,
    stats: Arc<StatsCell>,
    spare: Arc<Spare>,
    listener: Arc<ListenerShared>,
}

impl Receiver {
    /// Local 32-bit `wavey-rt` Connection ID assigned to this contributor session.
    pub fn conn_id(&self) -> u32 {
        self.conn_id
    }

    /// Blocks until the next complete frame arrives, or returns an error when closed.
    pub fn recv_frame(&self) -> io::Result<ReassembledObject> {
        self.frames.pop_wait(None).map_err(|_| listener_closed())
    }

    /// Waits up to `timeout` for the next complete frame.
    pub fn recv_frame_timeout(&self, timeout: Duration) -> io::Result<Option<ReassembledObject>> {
        match self.frames.pop_wait(Some(timeout)) {
            Ok(obj) => Ok(Some(obj)),
            Err(Empty::Timeout) => Ok(None),
            Err(Empty::Closed) => Err(listener_closed()),
        }
    }

    /// The next complete frame, for a task to await; an error once the
    /// listener is closed and the queue is empty. Cancel-safe: a frame
    /// leaves the queue only when the future returns it.
    pub async fn recv_frame_async(&self) -> io::Result<ReassembledObject> {
        self.frames.pop().await.ok_or_else(listener_closed)
    }

    /// Non-blocking poll for the next complete frame.
    pub fn try_recv_frame(&self) -> Option<ReassembledObject> {
        self.frames.try_pop()
    }

    /// Frames dropped because this receiver's queue was full: the consumer
    /// fell [`ClientConfig::max_queued_frames`] frames or
    /// [`ClientConfig::max_queued_bytes`] bytes behind, and the oldest
    /// queued frames made room for newer ones.
    pub fn dropped_frames(&self) -> u64 {
        self.frames.dropped()
    }

    /// Completed frames waiting in this receiver's queue.
    pub fn queued_frames(&self) -> usize {
        self.frames.len()
    }

    /// Hands a frame's buffer back for reuse (optional): the I/O thread
    /// then assembles a later frame in it instead of allocating. Any
    /// `Vec<u8>` will do; its contents are discarded.
    pub fn recycle(&self, mut buf: Vec<u8>) {
        buf.clear();
        if buf.capacity() == 0 {
            return;
        }
        if let Ok(mut bufs) = self.spare.bufs.lock() {
            if bufs.len() < SPARE_BUFFERS {
                bufs.push(buf);
                self.spare.count.store(bufs.len() as u64, Ordering::Release);
            }
        }
    }

    /// Returns the latest published [`SessionStats`] snapshot for this
    /// contributor session.
    ///
    /// A read: lock-free, and it never waits for the I/O thread, so it is
    /// safe on a real-time thread. The I/O thread publishes statistics on
    /// demand: a call that finds the snapshot more than 20 ms old asks for
    /// a new one (for the next reader; it returns the one it found), and
    /// for two seconds after any call the I/O thread keeps the snapshot
    /// under 20 ms old by itself whenever it runs. So a reader that polls
    /// sees current figures, and the first call after a long silence sees
    /// the figures as of the previous call (or of the accept). A caller
    /// that looks only once wants [`stats_now`](Self::stats_now).
    pub fn stats(&self) -> Option<SessionStats> {
        // Before the request: asked first, an I/O thread that answers at once
        // would sometimes hand this call the refreshed figures.
        let found = self.stats.read();
        let shared = &self.listener;
        let now = shared.now_us();
        shared.stats_read_us.store(now, Ordering::Relaxed);
        let published = shared.stats_at_us.load(Ordering::Acquire);
        if now.saturating_sub(published) >= STATS_PERIOD.as_micros() as u64
            && !shared.stats_wanted.swap(true, Ordering::SeqCst)
        {
            // One request per refresh, however many readers ask; a system
            // call only if the I/O thread is asleep.
            shared.gate.notify();
        }
        found
    }

    /// [`stats`](Self::stats) as of this call: asks the I/O thread for
    /// current figures and waits for them, for at most `timeout`; after
    /// that it returns the latest published. For a caller that looks once,
    /// such as at the end of a session. It blocks (tens of microseconds as
    /// a rule), so it is not for a real-time thread.
    pub fn stats_now(&self, timeout: Duration) -> Option<SessionStats> {
        let shared = &self.listener;
        let asked_at = shared.now_us();
        shared.stats_wanted.store(true, Ordering::SeqCst);
        shared.gate.notify();
        let began = Instant::now();
        while shared.stats_at_us.load(Ordering::Acquire) < asked_at
            && !shared.stop.load(Ordering::Acquire)
            && began.elapsed() < timeout
        {
            thread::sleep(Duration::from_micros(20));
        }
        self.stats.read()
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.frames.abandon();
        self.listener.abandoned.store(true, Ordering::SeqCst);
        self.listener.gate.notify();
    }
}

/// Inbound `wavey-rt` listener accepting 1-RTT contributor connections.
///
/// `Listener` is `Send + Sync`; several threads may call
/// [`accept`](Self::accept) (each connection goes to one of them).
pub struct Listener {
    local_addr: SocketAddr,
    accepted: Arc<Mailbox<Receiver>>,
    shared: Arc<ListenerShared>,
    tuning: SocketTuning,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// Binds a `wavey-rt` listener on `bind_addr` using `cfg`.
    pub fn bind(bind_addr: SocketAddr, cfg: ClientConfig) -> io::Result<Self> {
        Self::bind_with(bind_addr, cfg, ListenerLimits::default())
    }

    /// [`bind`](Self::bind) with explicit limits.
    pub fn bind_with(
        bind_addr: SocketAddr,
        cfg: ClientConfig,
        bounds: ListenerLimits,
    ) -> io::Result<Self> {
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKE_TOKEN)?);
        let mut config = EngineConfig::default();
        config.reuse_port = cfg.reuse_port;
        config.admission = bounds.admission;
        let mut engine = Engine::bind_with(poll.registry(), SOCK_TOKEN, bind_addr, &config)?;
        // Contributors send first: one is reported when it has been heard
        // from (every caller sends a datagram as it connects), so hellos
        // with false addresses never reach `accept`.
        engine.set_report_unproven(false);
        let local_addr = engine.local_addr();
        let tuning = engine.socket_tuning();
        crate::check_socket_tuning("listener", &tuning);
        engine.set_listen_config(cfg.to_session_config());
        if cfg.handshake_worker {
            // Key exchanges run on this thread; the I/O thread validates,
            // queues and later installs the session.
            let worker = HandshakeWorker::spawn(1, 256)?;
            engine.set_handshake_worker(&worker, Arc::clone(&waker));
        }

        let accepted = Arc::new(Mailbox::new(cfg.accept_backlog.max(1), usize::MAX));
        let shared = Arc::new(ListenerShared {
            gate: WakeGate::new(waker),
            stop: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            accept_line: AtomicBool::new(false),
            stats_wanted: AtomicBool::new(false),
            stats_read_us: AtomicU64::new(0),
            stats_at_us: AtomicU64::new(0),
            epoch: Instant::now(),
            backlogged: AtomicU64::new(0),
        });
        let limits = QueueLimits {
            reassembly: cfg.max_reassembly_frames,
            reassembly_reserve: cfg.reassembly_reserve_bytes,
            frames: cfg.max_queued_frames.max(1),
            bytes: cfg.max_queued_bytes,
            waiting: bounds.max_waiting.max(1),
        };
        let (t_accepted, t_shared) = (Arc::clone(&accepted), Arc::clone(&shared));
        let pin = cfg.pin_core;

        let thread = thread::Builder::new()
            .name(format!("wavey-rt-listener-{}", local_addr.port()))
            .spawn(move || {
                if let Some(core) = pin {
                    let _ = crate::affinity::pin_current_thread(core);
                }
                listener_loop(poll, engine, limits, t_accepted, t_shared)
            })?;

        Ok(Self {
            local_addr,
            accepted,
            shared,
            tuning,
            thread: Some(thread),
        })
    }

    /// Local UDP socket address bound by this listener.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The socket buffer sizes and options the OS granted this listener.
    pub fn socket_tuning(&self) -> SocketTuning {
        self.tuning
    }

    /// Blocks until a new contributor connects: until its 1-RTT handshake
    /// is complete and its first datagram has arrived, which every caller
    /// sends as it connects.
    pub fn accept(&self) -> io::Result<Receiver> {
        let receiver = self
            .accepted
            .pop_wait(None)
            .map_err(|_| listener_closed())?;
        self.made_room();
        Ok(receiver)
    }

    /// The next contributor connection, for a task to await. Cancel-safe: a
    /// connection leaves the queue only when the future returns it.
    pub async fn accept_async(&self) -> io::Result<Receiver> {
        let receiver = self.accepted.pop().await.ok_or_else(listener_closed)?;
        self.made_room();
        Ok(receiver)
    }

    /// Waits up to `timeout` for a new contributor connection.
    pub fn accept_timeout(&self, timeout: Duration) -> io::Result<Option<Receiver>> {
        match self.accepted.pop_wait(Some(timeout)) {
            Ok(r) => {
                self.made_room();
                Ok(Some(r))
            }
            Err(Empty::Timeout) => Ok(None),
            Err(Empty::Closed) => Err(listener_closed()),
        }
    }

    /// Non-blocking check for a newly accepted contributor.
    pub fn try_accept(&self) -> Option<Receiver> {
        let receiver = self.accepted.try_pop()?;
        self.made_room();
        Some(receiver)
    }

    /// A place in the accept queue came free: if connections wait in line
    /// for one, the I/O thread is told (a system call only if it sleeps).
    fn made_room(&self) {
        if self.shared.accept_line.load(Ordering::SeqCst) {
            self.shared.gate.notify();
        }
    }

    /// Connections that completed their handshake while
    /// [`ClientConfig::accept_backlog`] others were already queued for
    /// [`accept`](Self::accept). They were not closed: each stayed
    /// connected and waited in line for a place in the queue.
    pub fn backlogged_connections(&self) -> u64 {
        self.shared.backlogged.load(Ordering::Relaxed)
    }

    /// Stops the listener and joins its background I/O thread.
    pub fn close(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.gate.wake_now();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

#[derive(Clone, Copy)]
struct QueueLimits {
    reassembly: usize,
    reassembly_reserve: usize,
    frames: usize,
    bytes: usize,
    waiting: usize,
}

struct PeerState {
    conn_id: u32,
    reassembler: FrameReassembler,
    frames: Arc<Mailbox<ReassembledObject>>,
    stats: Arc<StatsCell>,
    spare: Arc<Spare>,
    /// Frames the queue could not take without waiting for its lock (a
    /// consumer was descheduled inside it); handed over on the next pass.
    late: VecDeque<ReassembledObject>,
}

impl PeerState {
    /// Hands a completed frame to the application's queue without ever
    /// waiting. True when frames are left over for the next pass.
    fn deliver(
        &mut self,
        obj: ReassembledObject,
        max_frames: usize,
        evicted: &mut Vec<ReassembledObject>,
    ) -> bool {
        if self.late.is_empty() {
            let weight = obj.payload.len();
            match self.frames.push_evicting(obj, weight, evicted) {
                Ok(()) => {
                    self.reuse_buffers(evicted);
                    return false;
                }
                Err(obj) => self.late.push_back(obj),
            }
        } else {
            self.late.push_back(obj);
            if self.late.len() > max_frames {
                // Same policy as the queue itself: the oldest goes.
                if let Some(old) = self.late.pop_front() {
                    self.frames.count_dropped(1);
                    self.reassembler.recycle(old.payload);
                }
            }
        }
        self.retry(evicted)
    }

    /// Hands over frames left from earlier passes, oldest first.
    fn retry(&mut self, evicted: &mut Vec<ReassembledObject>) -> bool {
        while let Some(obj) = self.late.pop_front() {
            let weight = obj.payload.len();
            if let Err(obj) = self.frames.push_evicting(obj, weight, evicted) {
                self.late.push_front(obj);
                break;
            }
        }
        self.reuse_buffers(evicted);
        !self.late.is_empty()
    }

    /// Buffers of dropped frames, and buffers the application returned,
    /// go back to the reassembler.
    fn reuse_buffers(&mut self, evicted: &mut Vec<ReassembledObject>) {
        for old in evicted.drain(..) {
            self.reassembler.recycle(old.payload);
        }
        if self.spare.count.load(Ordering::Acquire) != 0 && !self.reassembler.has_spare() {
            // Never waits: a consumer inside `recycle` keeps its buffer
            // for the next frame.
            if let Ok(mut bufs) = self.spare.bufs.try_lock() {
                if let Some(buf) = bufs.pop() {
                    self.spare.count.store(bufs.len() as u64, Ordering::Release);
                    self.reassembler.recycle(buf);
                }
            }
        }
    }
}

/// Sessions by slot, found by connection id once per run of packets.
#[derive(Default)]
struct Peers {
    slots: Vec<Option<PeerState>>,
    free: Vec<usize>,
    by_id: HashMap<u32, usize>,
}

impl Peers {
    fn insert(&mut self, peer: PeerState) {
        let cid = peer.conn_id;
        let at = match self.free.pop() {
            Some(at) => {
                self.slots[at] = Some(peer);
                at
            }
            None => {
                self.slots.push(Some(peer));
                self.slots.len() - 1
            }
        };
        self.by_id.insert(cid, at);
    }

    fn remove(&mut self, at: usize) -> Option<PeerState> {
        let peer = self.slots.get_mut(at)?.take()?;
        self.by_id.remove(&peer.conn_id);
        self.free.push(at);
        Some(peer)
    }
}

fn listener_loop(
    mut poll: Poll,
    mut engine: Engine,
    limits: QueueLimits,
    accepted: Arc<Mailbox<Receiver>>,
    shared: Arc<ListenerShared>,
) {
    let mut waiter = Waiter::new(128);
    let mut peers = Peers::default();
    // Connections not yet in the accept queue, oldest first: its lock was
    // busy, or it is full and they wait in line for a place. The flag says
    // the connection has been counted as backlogged.
    let mut unaccepted: VecDeque<(Receiver, bool)> = VecDeque::new();
    // Slots whose peer has frames left over from an earlier pass.
    let mut late: Vec<usize> = Vec::new();
    let mut evicted: Vec<ReassembledObject> = Vec::new();

    while !shared.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let _ = engine.service(now);

        while let Some(cid) = engine.pop_expired() {
            // The caller is gone. Its reader gets what is queued, then the
            // end; nobody has to accept a connection that never said
            // anything.
            if let Some(&at) = peers.by_id.get(&cid) {
                if let Some(peer) = peers.remove(at) {
                    peer.frames.close();
                }
                late.retain(|&l| l != at);
                unaccepted.retain(|(r, _)| r.conn_id != cid || r.frames.len() != 0);
            }
        }
        while let Some(cid) = engine.pop_accepted() {
            let frames = Arc::new(Mailbox::new(limits.frames, limits.bytes));
            let stats = Arc::new(StatsCell::with(engine.stats(cid)));
            let spare = Arc::new(Spare {
                count: AtomicU64::new(0),
                bufs: Mutex::new(Vec::new()),
            });
            peers.insert(PeerState {
                conn_id: cid,
                reassembler: FrameReassembler::new(limits.reassembly)
                    .with_reserve(limits.reassembly_reserve),
                frames: Arc::clone(&frames),
                stats: Arc::clone(&stats),
                spare: Arc::clone(&spare),
                late: VecDeque::new(),
            });
            unaccepted.push_back((
                Receiver {
                    conn_id: cid,
                    frames,
                    stats,
                    spare,
                    listener: Arc::clone(&shared),
                },
                false,
            ));
        }
        // True when a consumer held the queue's lock: try again shortly.
        let mut accept_busy = false;
        while let Some((receiver, counted)) = unaccepted.pop_front() {
            match accepted.push_or_refuse(receiver) {
                Ok(()) => {}
                Err(Refused::Full(receiver)) => {
                    // Nobody is accepting. The callers believe they are
                    // connected, so the connections are kept: they wait
                    // here, receiving, until `accept` makes room (and
                    // wakes this thread: see `Listener::made_room`).
                    unaccepted.push_front((receiver, counted));
                    for waiting in unaccepted.iter_mut().filter(|w| !w.1) {
                        waiting.1 = true;
                        shared.backlogged.fetch_add(1, Ordering::Relaxed);
                    }
                    break;
                }
                Err(Refused::Busy(receiver)) => {
                    unaccepted.push_front((receiver, counted));
                    accept_busy = true;
                    break;
                }
            }
        }
        engine.set_accepting(unaccepted.len() < limits.waiting);
        if shared.accept_line.load(Ordering::Relaxed) == unaccepted.is_empty() {
            shared
                .accept_line
                .store(!unaccepted.is_empty(), Ordering::SeqCst);
        }

        // Frames left over from the last pass go first, to keep the order.
        late.retain(|&at| {
            peers.slots[at]
                .as_mut()
                .is_some_and(|peer| peer.retry(&mut evicted))
        });

        // One map lookup per run of packets from a session, not per packet.
        let (mut run_id, mut run_at) = (0u32, usize::MAX);
        while engine.drain_ready(now, 64, usize::MAX, |cid, meta, data| {
            if cid != run_id {
                run_id = cid;
                run_at = peers.by_id.get(&cid).copied().unwrap_or(usize::MAX);
            }
            let Some(peer) = peers.slots.get_mut(run_at).and_then(Option::as_mut) else {
                return;
            };
            if let Some(obj) = peer.reassembler.push(meta, data) {
                let was_late = !peer.late.is_empty();
                if peer.deliver(obj, limits.frames, &mut evicted) && !was_late {
                    late.push(run_at);
                }
            }
        }) != 0
        {}

        if shared.abandoned.swap(false, Ordering::SeqCst) {
            for at in 0..peers.slots.len() {
                if peers.slots[at]
                    .as_ref()
                    .is_some_and(|p| p.frames.is_abandoned())
                {
                    if let Some(peer) = peers.remove(at) {
                        engine.remove_session(peer.conn_id);
                    }
                }
            }
            late.retain(|&at| peers.slots[at].is_some());
        }

        // Statistics: when a reader asked, and every 20 ms while readers
        // have been around lately. Nothing is published for nobody.
        let stats_now = shared.now_us();
        let asked = shared.stats_wanted.load(Ordering::Relaxed)
            && shared.stats_wanted.swap(false, Ordering::SeqCst);
        let due = stats_now.saturating_sub(shared.stats_at_us.load(Ordering::Relaxed))
            >= STATS_PERIOD.as_micros() as u64;
        let read_us = shared.stats_read_us.load(Ordering::Relaxed);
        let watched =
            read_us != 0 && stats_now.saturating_sub(read_us) <= STATS_INTEREST.as_micros() as u64;
        if asked || (due && watched) {
            for peer in peers.slots.iter().flatten() {
                if let Some(s) = engine.stats(peer.conn_id) {
                    peer.stats.publish(&s);
                }
            }
            // The time the figures were taken at, not the time they were
            // out: `stats_now` waits for figures younger than its call.
            shared.stats_at_us.store(stats_now, Ordering::Release);
        }

        let mut wait = engine.next_timeout(Instant::now());
        if !late.is_empty() || accept_busy {
            // A consumer held a queue's lock: come back shortly.
            wait = at_most(wait, Duration::from_micros(200));
        }
        let mut armed = false;
        if wait != Some(Duration::ZERO) {
            shared.gate.arm();
            // The second look (see `wake`): a receiver dropped, statistics
            // asked for, or a place in the accept queue for the line.
            if shared.abandoned.load(Ordering::SeqCst)
                || shared.stats_wanted.load(Ordering::SeqCst)
                || (!unaccepted.is_empty() && !accept_busy && accepted.has_room())
            {
                shared.gate.disarm();
                wait = Some(Duration::ZERO);
            } else {
                armed = true;
            }
        }
        if wait == Some(Duration::ZERO) {
            // Coming straight back: no poll, the engine reads its socket
            // on the next pass.
            engine.note_readable();
            continue;
        }
        let _ = waiter.wait(&mut poll, wait);
        if armed {
            shared.gate.disarm();
        }
        engine.observe(&waiter);
    }

    // Readers drain what is queued, then see the end.
    for peer in peers.slots.iter().flatten() {
        if let Some(s) = engine.stats(peer.conn_id) {
            peer.stats.publish(&s);
        }
        peer.frames.close();
    }
    shared.stats_at_us.store(shared.now_us(), Ordering::Release);
    accepted.close();
}

/// A sender's I/O side driven by hand, one pass at a time, connected to a
/// real [`Listener`]. (What needs no such control is tested through the
/// public API, in `tests/`.)
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_tasks::{poll, Woken};
    use std::pin::pin;
    use std::task::Poll::Ready;

    struct Rig {
        io: SenderIo,
        connecting: Connecting,
        _listener: Listener,
    }

    fn rig() -> Rig {
        let cfg = ClientConfig::for_lane(MediaLane::BroadcastIngest, 2_000)
            .with_handshake_timeout(Duration::from_secs(60));
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap();
        let (io, connecting) = SenderIo::open(listener.local_addr(), cfg).unwrap();
        Rig { io, connecting, _listener: listener }
    }

    impl Rig {
        /// Passes and sleeps until the session is connected.
        fn connect(&mut self) {
            loop {
                let Next::Wait(timeout) = self.io.turn() else {
                    panic!("no handshake");
                };
                if self.io.engine.is_connected(self.io.conn_id) {
                    return;
                }
                self.io.wait(timeout);
            }
        }
    }

    fn message(frame_id: u32) -> SendMsg {
        SendMsg { frame_id, priority: Priority::Ref, payload: vec![1; 60] }
    }

    /// The queue is full and more tasks wait than it has places. A frame is
    /// taken by the look that precedes a sleep, the others by the next pass:
    /// that pass tells one task for every place there is, that one included.
    #[test]
    fn every_place_made_is_announced_in_the_pass_that_made_it() {
        let mut rig = rig();
        rig.connect();
        while rig.io.handshake.is_some() {
            rig.io.turn();
        }
        let sender = rig.connecting.sender.as_ref().unwrap();
        for f in 0..SEND_QUEUE as u32 {
            assert!(matches!(sender.offer(&mut Some(message(f))), Some(Ok(()))));
        }
        let task = Woken::new();
        let send = |f| Box::pin(sender.send_frame_with_id_async(f, Priority::Ref, vec![2; 60]));
        let mut waiting: Vec<_> = (0..SEND_QUEUE as u32 + 50).map(|i| send(1_000 + i)).collect();
        for w in &mut waiting {
            assert!(poll(w, &task).is_pending());
        }

        let began = Instant::now();
        rig.io.wait(Some(Duration::from_secs(30)));
        assert!(began.elapsed() < Duration::from_secs(20), "slept over a queued frame");
        assert!(rig.io.pending.is_some());
        assert_eq!(task.count(), 0);
        rig.io.turn();
        assert!(rig.io.pending.is_none(), "the session had room for all of them");
        assert_eq!(task.count(), SEND_QUEUE as u64);
        assert_eq!(rig.io.places, 0);
    }

    /// A task is inside a lock the thread needs, descheduled there: the
    /// thread goes on, and is back shortly instead of at its next timer.
    #[test]
    fn a_busy_lock_is_come_back_to_shortly() {
        let soon = |next: Next| matches!(next, Next::Wait(Some(t)) if t <= crate::BUSY_RETRY);

        // The answer to whoever waits for the connection.
        let mut rig = rig();
        let held = rig.connecting.connected.hold();
        while !rig.io.engine.is_connected(rig.io.conn_id) {
            rig.io.turn();
        }
        assert!(soon(rig.io.turn()) && rig.io.handshake.is_some());
        drop(held);
        rig.io.turn();
        assert!(rig.io.handshake.is_none());
        assert!(rig.connecting.connected.wait(Some(Duration::ZERO)).is_ok());

        // The news of a place in the queue.
        let sender = rig.connecting.sender.as_ref().unwrap();
        for f in 0..SEND_QUEUE as u32 {
            assert!(matches!(sender.offer(&mut Some(message(f))), Some(Ok(()))));
        }
        let task = Woken::new();
        let mut send = pin!(sender.send_frame_async(Priority::Ref, vec![2; 60]));
        assert!(poll(&mut send, &task).is_pending());
        let held = sender.room.hold();
        assert!(soon(rig.io.turn()));
        assert_eq!(task.count(), 0);
        drop(held);
        rig.io.turn();
        assert_eq!(task.count(), 1);
        assert!(matches!(poll(&mut send, &task), Ready(Ok(_))));
    }

    /// The I/O thread ends, for whatever reason, while a task waits for a
    /// place: the task is woken and told.
    #[test]
    fn the_end_of_the_io_thread_reaches_a_waiting_task() {
        let mut rig = rig();
        rig.connect();
        let sender = rig.connecting.sender.as_ref().unwrap();
        for f in 0..SEND_QUEUE as u32 {
            assert!(matches!(sender.offer(&mut Some(message(f))), Some(Ok(()))));
        }
        let task = Woken::new();
        let mut send = pin!(sender.send_frame_async(Priority::Ref, vec![2; 60]));
        assert!(poll(&mut send, &task).is_pending());
        drop(rig.io);
        assert_eq!(task.count(), 1);
        let Ready(Err(e)) = poll(&mut send, &task) else {
            panic!("not told");
        };
        assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    }
}
