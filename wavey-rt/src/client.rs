//! High-level Rust client SDK for `wavey-rt`.
//!
//! Provides ergonomic [`Sender`], [`Listener`], and [`Receiver`] handles built
//! on [`wavey_rt_mio::Engine`] and [`crate::mesh::FrameReassembler`] with
//! automatic 1-RTT handshakes, background non-blocking I/O threads, and
//! live [`SessionStats`] snapshots.
//!
//! # Threads
//!
//! Every handle here is `Send + Sync`. The I/O threads never block on the
//! application and never wait for a lock, nor for an application thread that
//! is not running, wherever it was stopped. That includes the allocator's
//! locks: neither side frees memory that the other has allocated.
//!
//! * [`Sender::send_frame`] is one queue push; the I/O thread's waker is
//!   written only when that thread is asleep. The frame's bytes are not
//!   copied: the `Vec` goes to the I/O thread and is sent in place, and a
//!   later send frees it.
//! * A received frame is copied once, by the thread that takes it from its
//!   [`Receiver`], into memory of its own ([`Receiver::recycle`] saves the
//!   allocation, [`Receiver::recv_frame_with`] the copy as well). The buffer
//!   it was assembled in goes back to the I/O thread.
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

use crate::lent::Lent;
use crate::mailbox::{answer, Asked, Asker, Empty, Mailbox, Refused};
use crate::mesh::{FrameReassembler, MediaLane, ReassembledObject};
use crate::returns::Returns;
use crate::stats_cell::StatsCell;
use crate::tasks::{Admission, TaskGate};
use crate::wake::WakeGate;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::TrySendError;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use wavey_rt_core::{
    FecMode, FeedbackMode, OptimizeFor, Priority, RepairTiming, SessionConfig, SessionLimits, SessionStats,
    SharedPayload,
};
use wavey_rt_mio::{
    queue, AdmissionLimits, Engine, EngineConfig, HandshakeWorker, Poll, SocketTuning, Token,
    Waiter, Waker,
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
    /// Maximum time [`Sender::connect`] waits for the 1-RTT handshake
    /// (`Duration::MAX`: no limit).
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
    /// When a [`Receiver`] reports to the sender (default
    /// [`FeedbackMode::OnChange`], unlike a bare [`SessionConfig`]: who
    /// accepts connections here receives, so the role is known). Set
    /// [`FeedbackMode::Steady`] for a report every 10 ms. The mode is the
    /// receiver's own: a [`Sender`] ignores it, and works with either.
    pub feedback: FeedbackMode,
    /// Where a [`Sender`] puts the repairs of a frame, and how soon a
    /// [`Receiver`] asks for what they did not mend (default
    /// [`RepairTiming::Spread`]). With [`RepairTiming::FrameEnd`] more frames
    /// are whole when their last packet is in. Best set at both ends.
    pub repair_timing: RepairTiming,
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
            feedback: FeedbackMode::OnChange,
            repair_timing: RepairTiming::default(),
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

    /// Sets when receivers report to the sender; see
    /// [`feedback`](Self::feedback).
    pub fn with_feedback(mut self, mode: FeedbackMode) -> Self {
        self.feedback = mode;
        self
    }

    /// Sets where the repairs of a frame go.
    pub fn with_repair_timing(mut self, timing: RepairTiming) -> Self {
        self.repair_timing = timing;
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

    /// Converts this client configuration into the underlying [`SessionConfig`]
    /// ([`feedback`](Self::feedback) included).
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
        cfg.feedback = self.feedback;
        cfg.repair_timing = self.repair_timing;
        cfg
    }
}

/// Frames that wait for a [`Sender`]'s I/O thread at most.
const SEND_QUEUE: usize = 256;

/// A frame. The I/O thread holds it until the session has room for it.
struct SendMsg {
    frame_id: u32,
    priority: Priority,
    payload: SharedPayload,
}

impl SendMsg {
    /// False when the session refused the frame (its window is full).
    fn queue(&self, engine: &mut Engine, now: Instant, conn_id: u32) -> bool {
        let (id, priority, payload) = (self.frame_id, self.priority, &self.payload);
        if payload.len() >= crate::SHARE_MIN_BYTES {
            // The application's buffer itself, sent in place.
            engine.send_frame_shared(now, conn_id, id, priority, payload)
        } else {
            // Copied into the session's slab.
            engine.send_frame(now, conn_id, id, priority, payload.as_slice())
        }
        .is_some()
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
/// Runs a dedicated non-blocking I/O thread that handles pacing,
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
    tx: queue::Sender<SendMsg>,
    /// Payloads that the I/O thread may still be using.
    lent: Lent,
    gate: Arc<WakeGate>,
    /// Tasks waiting for a place in the queue behind `tx`.
    room: Arc<TaskGate>,
    stop: Arc<AtomicBool>,
    stats: Arc<StatsCell>,
    tuning: SocketTuning,
    /// Answered when the session is connected (true), or when the I/O thread
    /// has given up. Kept to the end: this side frees it, when that thread
    /// has long let go of it.
    connected: Asker<bool>,
    /// Returns everything the thread owned, for whoever joins it to drop:
    /// that takes locks and frees memory of application threads.
    thread: Option<JoinHandle<SenderIo>>,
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
}

impl Connecting {
    fn connected(&self) -> &Asker<bool> {
        &self.sender.as_ref().expect("taken by `finish` or on failure").connected
    }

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
        // `None`: a time-out the clock cannot count to is no limit.
        let patience = cfg.handshake_timeout.checked_add(Duration::from_millis(200));
        let mut connecting = Self::start(peer, cfg)?;
        let connected = connecting.connected().wait(patience) == Ok(true);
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
        let connected = connecting.connected().answer().await == Some(true);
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
    /// the I/O thread as it is and sent in place, without a copy. A later
    /// send frees it, [`free_sent_payloads`](Self::free_sent_payloads) or
    /// the end of the sender.
    pub fn send_frame_with_id(
        &self,
        frame_id: u32,
        priority: Priority,
        payload: Vec<u8>,
    ) -> io::Result<()> {
        let mut msg = Some(self.message(frame_id, priority, payload));
        self.offer(&mut msg).unwrap_or_else(|| {
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "wavey-rt sender queue full",
            ))
        })
    }

    /// A frame for the queue, however many attempts it takes to get it in.
    fn message(&self, frame_id: u32, priority: Priority, payload: Vec<u8>) -> SendMsg {
        SendMsg {
            frame_id,
            priority,
            payload: self.lent.share(payload),
        }
    }

    /// Frees all payloads that the I/O thread has finished with, and returns
    /// their number.
    ///
    /// A send does this for two or a few of them, so an application that
    /// goes on sending has no need of it. One that pauses can free with it
    /// what was still under way at its last send. Never blocks; it looks at
    /// every payload under way, so it is not for every send.
    pub fn free_sent_payloads(&self) -> usize {
        self.lent.collect()
    }

    /// Payloads that the I/O thread has to free, because more than 128
    /// threads were inside a send at the same instant. With many allocators
    /// it may then wait for the thread that allocated the payload; all
    /// others are freed by the sending side.
    pub fn unkept_payloads(&self) -> u64 {
        self.lent.unkept()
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
        // (A system call only when the I/O thread is asleep.)
        match self.gate.send(&self.tx, msg.take().expect("one message")) {
            Ok(true) => Some(Ok(())),
            Err(TrySendError::Full(back)) => {
                *msg = Some(back);
                None
            }
            Ok(false) | Err(TrySendError::Disconnected(_)) => closed(),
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
        let mut msg = Some(self.message(frame_id, priority, payload));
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

    /// Stops the background I/O thread and releases the UDP socket, as
    /// dropping the sender does. Neither waits for frames that are still
    /// queued, nor for repairs: what was sent in the last moments may never
    /// arrive.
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
    rx: queue::Receiver<SendMsg>,
    gate: Arc<WakeGate>,
    room: Arc<TaskGate>,
    stop: Arc<AtomicBool>,
    stats: Arc<StatsCell>,
    /// Told when the session is connected (true), or that the thread gives
    /// up; `None` once it has been.
    handshake: Option<Asked<bool>>,
    /// `None`: no limit.
    hs_deadline: Option<Instant>,
    last_stats_at: Instant,
    /// The time that the last [`Next::Wait`] counts from.
    asked_at: Instant,
    /// The frame at the head of the line: refused by the session (window
    /// full), or taken by the look at the queue that precedes a sleep.
    pending: Option<SendMsg>,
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

        let (tx, rx) = queue::bounded::<SendMsg>(SEND_QUEUE);
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(StatsCell::new());
        let room = Arc::new(TaskGate::new());
        let (asked, connected) = answer();
        let now = Instant::now();

        let io = Self {
            waiter: Waiter::for_poll(&poll, 64),
            poll,
            engine,
            conn_id,
            rx,
            gate: Arc::clone(&gate),
            room: Arc::clone(&room),
            stop: Arc::clone(&stop),
            stats: Arc::clone(&stats),
            handshake: Some(asked),
            hs_deadline: now.checked_add(cfg.handshake_timeout),
            last_stats_at: now,
            asked_at: now,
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
            lent: Lent::default(),
            gate,
            room,
            stop,
            stats,
            tuning,
            connected,
            thread: None,
        };
        let connecting = Connecting {
            sender: Some(sender),
        };
        Ok((io, connecting))
    }

    fn run(mut self) -> Self {
        while !self.stop.load(Ordering::Acquire) {
            match self.turn() {
                Next::Wait(timeout) => self.wait(timeout),
                Next::GiveUp => break,
            }
        }
        self.publish();
        // For the thread that joins this one and drops the rest: a ring can
        // be closed in order only by its own thread.
        let _ = self.engine.shutdown();
        self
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
                        Some(msg) => {
                            self.places += 1;
                            msg
                        }
                        None => break,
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
            let connected = self.engine.is_connected(self.conn_id);
            if connected || self.hs_deadline.is_some_and(|d| now >= d) {
                match asked.answer(connected) {
                    Ok(()) if connected => self.handshake = None,
                    Ok(()) => return Next::GiveUp,
                    Err(_) => busy = true,
                }
            }
        }

        let after = Instant::now();
        self.asked_at = after;
        let mut wait = self.engine.next_timeout(after);
        if self.pending.is_some() {
            wait = at_most(wait, Duration::from_millis(1));
        }
        if busy {
            wait = at_most(wait, crate::BUSY_RETRY);
        } else if let (Some(_), Some(deadline)) = (&self.handshake, self.hs_deadline) {
            wait = at_most(wait, deadline.saturating_duration_since(after));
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
                if let Some(msg) = self.rx.try_recv() {
                    self.places += 1;
                    self.pending = Some(msg);
                }
            }
            let sleep = !armed || self.pending.is_none();
            if sleep {
                let from = self.asked_at;
                let until = timeout.and_then(|t| from.checked_add(t));
                let _ = self.waiter.wait_until(&mut self.poll, from, until);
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

/// Buffers that have come back from readers stay for this long after the
/// last frame, then the I/O thread frees them.
const BUFFERS_KEPT: Duration = Duration::from_millis(100);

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
    /// Buffers of frames that readers have taken, on their way back.
    returns: Returns,
}

impl ListenerShared {
    fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64 + 1
    }

    /// For readers: gives the buffer of a frame back to the I/O thread.
    fn give_back(&self, buffer: Vec<u8>) {
        if !self.returns.give(buffer) {
            self.gate.notify();
        }
    }
}

/// What the I/O thread has for the reader of a session. It allocates this and
/// frees it, when the [`Receiver`] has let go of it.
struct Stream {
    frames: Mailbox<ReassembledObject>,
    stats: StatsCell,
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
    stream: Arc<Stream>,
    /// Buffers handed back with [`recycle`](Self::recycle), and their number.
    spare: Mutex<Vec<Vec<u8>>>,
    spare_len: AtomicUsize,
    listener: Arc<ListenerShared>,
}

impl Receiver {
    /// Local 32-bit `wavey-rt` Connection ID assigned to this contributor session.
    pub fn conn_id(&self) -> u32 {
        self.conn_id
    }

    /// Blocks until the next complete frame arrives, or returns an error when closed.
    pub fn recv_frame(&self) -> io::Result<ReassembledObject> {
        let frame = self.stream.frames.pop_wait(None);
        frame.map(|f| self.take(f)).map_err(|_| listener_closed())
    }

    /// Waits up to `timeout` for the next complete frame.
    pub fn recv_frame_timeout(&self, timeout: Duration) -> io::Result<Option<ReassembledObject>> {
        match self.stream.frames.pop_wait(Some(timeout)) {
            Ok(frame) => Ok(Some(self.take(frame))),
            Err(Empty::Timeout) => Ok(None),
            Err(Empty::Closed) => Err(listener_closed()),
        }
    }

    /// The next complete frame, for a task to await; an error once the
    /// listener is closed and the queue is empty. Cancel-safe: a frame
    /// leaves the queue only when the future returns it.
    pub async fn recv_frame_async(&self) -> io::Result<ReassembledObject> {
        let frame = self.stream.frames.pop().await;
        frame.map(|f| self.take(f)).ok_or_else(listener_closed)
    }

    /// Non-blocking poll for the next complete frame.
    pub fn try_recv_frame(&self) -> Option<ReassembledObject> {
        self.stream.frames.try_pop().map(|f| self.take(f))
    }

    /// Lets `read` have the next frame where it was assembled, instead of
    /// copying it out as the other methods do: for large frames that are
    /// only looked at, decoded or written elsewhere. Waits up to `timeout`
    /// (`Duration::MAX`: without limit); `Ok(None)` when no frame came.
    ///
    /// Nobody waits for `read`, however long it takes.
    pub fn recv_frame_with<R>(
        &self,
        timeout: Duration,
        read: impl FnOnce(&ReassembledObject) -> R,
    ) -> io::Result<Option<R>> {
        /// Gives the buffer back, also when `read` panics.
        struct Lease<'a>(ReassembledObject, &'a ListenerShared);
        impl Drop for Lease<'_> {
            fn drop(&mut self) {
                self.1.give_back(std::mem::take(&mut self.0.payload));
            }
        }
        match self.stream.frames.pop_wait(Some(timeout)) {
            Ok(frame) => Ok(Some(read(&Lease(frame, &self.listener).0))),
            Err(Empty::Timeout) => Ok(None),
            Err(Empty::Closed) => Err(listener_closed()),
        }
    }

    /// Moves a frame out of the memory of the I/O thread, which must stay
    /// that thread's to free (see `returns`), into this thread's.
    fn take(&self, mut frame: ReassembledObject) -> ReassembledObject {
        let mut own = self.spare(frame.payload.len());
        own.extend_from_slice(&frame.payload);
        self.listener
            .give_back(std::mem::replace(&mut frame.payload, own));
        frame
    }

    /// An empty buffer with room for `len` bytes: a recycled one if its size
    /// is in proportion.
    fn spare(&self, len: usize) -> Vec<u8> {
        if self.spare_len.load(Ordering::Relaxed) != 0 {
            let mut spare = self.spare.lock().unwrap_or_else(PoisonError::into_inner);
            let fits = |b: &Vec<u8>| (len..=len.saturating_mul(4).max(4_096)).contains(&b.capacity());
            // One that does not fit makes room for a buffer of today's size.
            let found = spare.iter().position(fits).ok_or(spare.len() == SPARE_BUFFERS);
            let buf = match found {
                Ok(at) => Some(spare.swap_remove(at)),
                Err(full) => spare.pop_if(|_| full),
            };
            self.spare_len.store(spare.len(), Ordering::Relaxed);
            drop(spare);
            if let (Some(buf), Ok(_)) = (buf, found) {
                return buf;
            }
        }
        Vec::with_capacity(len)
    }

    /// Frames dropped because this receiver's queue was full: the consumer
    /// fell [`ClientConfig::max_queued_frames`] frames or
    /// [`ClientConfig::max_queued_bytes`] bytes behind, and the oldest
    /// queued frames made room for newer ones.
    pub fn dropped_frames(&self) -> u64 {
        self.stream.frames.dropped()
    }

    /// Completed frames waiting in this receiver's queue.
    pub fn queued_frames(&self) -> usize {
        self.stream.frames.len()
    }

    /// Hands a frame's buffer back for reuse (optional): this receiver then
    /// returns a later frame of about that size in it instead of allocating.
    /// Any `Vec<u8>` will do; its contents are discarded.
    pub fn recycle(&self, mut buf: Vec<u8>) {
        buf.clear();
        if buf.capacity() == 0 {
            return;
        }
        let mut spare = self.spare.lock().unwrap_or_else(PoisonError::into_inner);
        if spare.len() < SPARE_BUFFERS {
            spare.push(buf);
            self.spare_len.store(spare.len(), Ordering::Relaxed);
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
        let found = self.stream.stats.read();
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
        self.stream.stats.read()
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        for frame in self.stream.frames.leave() {
            self.listener.give_back(frame.payload);
        }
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
    /// Returns what the thread shared with the application, for this side to
    /// close and drop.
    thread: Option<JoinHandle<ListenerRest>>,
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

        let accepted = Arc::new(Mailbox::owned_by_consumer(cfg.accept_backlog));
        let (returns, returned) = Returns::new();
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
            returns,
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
                listener_loop(poll, engine, limits, t_accepted, t_shared, returned)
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
            // Closing takes the queues' locks, which readers may hold: that
            // wait is for this thread, not for the I/O thread. Readers
            // drain what is queued, then see the end.
            if let Ok(rest) = h.join() {
                for peer in rest.peers.slots.iter().flatten().chain(&rest.ending) {
                    peer.stream.frames.close();
                }
            }
            self.accepted.close();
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
    stream: Arc<Stream>,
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
            match self.stream.frames.push_evicting(obj, weight, evicted) {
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
                    self.stream.frames.count_dropped(1);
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
            if let Err(obj) = self.stream.frames.push_evicting(obj, weight, evicted) {
                self.late.push_front(obj);
                break;
            }
        }
        self.reuse_buffers(evicted);
        !self.late.is_empty()
    }

    /// Its session is over: hands over what is left, then closes the queue.
    /// False when a reader was inside the lock: to be done again on the next
    /// pass.
    fn end(&mut self, evicted: &mut Vec<ReassembledObject>) -> bool {
        self.stream.frames.is_abandoned()
            || (!self.retry(evicted) && self.stream.frames.try_close())
    }

    /// Buffers of dropped frames go back to the reassembler.
    fn reuse_buffers(&mut self, evicted: &mut Vec<ReassembledObject>) {
        for old in evicted.drain(..) {
            self.reassembler.recycle(old.payload);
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

/// What a listener's I/O thread leaves behind. Dropping it frees memory of
/// application threads.
struct ListenerRest {
    peers: Peers,
    ending: Vec<PeerState>,
    _unaccepted: VecDeque<(Receiver, bool)>,
    _leaving: Vec<Arc<Stream>>,
    _shared: Arc<ListenerShared>,
    _accepted: Arc<Mailbox<Receiver>>,
    _returned: queue::Receiver<Vec<u8>>,
}

fn listener_loop(
    mut poll: Poll,
    mut engine: Engine,
    limits: QueueLimits,
    accepted: Arc<Mailbox<Receiver>>,
    shared: Arc<ListenerShared>,
    mut returned: queue::Receiver<Vec<u8>>,
) -> ListenerRest {
    let mut waiter = Waiter::for_poll(&poll, 128);
    let mut peers = Peers::default();
    // Connections not yet in the accept queue, oldest first: its lock was
    // busy, or it is full and they wait in line for a place. The flag says
    // the connection has been counted as backlogged.
    let mut unaccepted: VecDeque<(Receiver, bool)> = VecDeque::new();
    // Slots whose peer has frames left over from an earlier pass.
    let mut late: Vec<usize> = Vec::new();
    let mut evicted: Vec<ReassembledObject> = Vec::new();
    let mut last_frame = Instant::now();
    // Of closed sessions, until their receivers have let go of them.
    let mut leaving: Vec<Arc<Stream>> = Vec::new();
    // Peers the engine has given up, until their readers can be told.
    let mut ending: Vec<PeerState> = Vec::new();

    while !shared.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if !leaving.is_empty() {
            leaving.retain(|stream| Arc::strong_count(stream) != 1);
        }
        let _ = engine.service(now);

        while let Some(cid) = engine.pop_expired() {
            // The caller is gone. Its reader gets what is queued, then the
            // end.
            let Some(&at) = peers.by_id.get(&cid) else {
                continue;
            };
            late.retain(|&l| l != at);
            if let Some(peer) = peers.remove(at) {
                if peer.late.is_empty() && peer.stream.frames.is_empty() {
                    // Nobody has to accept a connection that never said
                    // anything. (One in line is known to this thread only:
                    // to drop it waits for nobody.)
                    unaccepted.retain(|(r, _)| !Arc::ptr_eq(&r.stream, &peer.stream));
                }
                ending.push(peer);
            }
        }
        if !ending.is_empty() {
            ending.retain_mut(|peer| {
                let over = peer.end(&mut evicted);
                if over {
                    leaving.push(Arc::clone(&peer.stream));
                }
                !over
            });
        }
        while let Some(cid) = engine.pop_accepted() {
            let stream = Arc::new(Stream {
                frames: Mailbox::new(limits.frames, limits.bytes),
                stats: StatsCell::with(engine.stats(cid)),
            });
            peers.insert(PeerState {
                conn_id: cid,
                reassembler: FrameReassembler::new(limits.reassembly)
                    .with_reserve(limits.reassembly_reserve),
                stream: Arc::clone(&stream),
                late: VecDeque::new(),
            });
            unaccepted.push_back((
                Receiver {
                    conn_id: cid,
                    stream,
                    spare: Mutex::default(),
                    spare_len: AtomicUsize::new(0),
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
        let mut delivered = false;
        while engine.drain_ready(now, 64, usize::MAX, |cid, meta, data| {
            if cid != run_id {
                run_id = cid;
                run_at = peers.by_id.get(&cid).copied().unwrap_or(usize::MAX);
            }
            let Some(peer) = peers.slots.get_mut(run_at).and_then(Option::as_mut) else {
                return;
            };
            if let Some(obj) = peer.reassembler.push(meta, data) {
                delivered = true;
                // One buffer goes, one that has come back takes its place.
                if let Some(buffer) = returned.try_recv() {
                    peer.reassembler.recycle(buffer);
                }
                let was_late = !peer.late.is_empty();
                if peer.deliver(obj, limits.frames, &mut evicted) && !was_late {
                    late.push(run_at);
                }
            }
        }) != 0
        {}
        if delivered {
            last_frame = now;
        } else if now.saturating_duration_since(last_frame) >= BUFFERS_KEPT {
            // (At most as many as there are places.)
            for _ in 0..returned.capacity() {
                if returned.try_recv().is_none() {
                    break;
                }
            }
        }

        if shared.abandoned.swap(false, Ordering::SeqCst) {
            for at in 0..peers.slots.len() {
                if peers.slots[at]
                    .as_ref()
                    .is_some_and(|p| p.stream.frames.is_abandoned())
                {
                    if let Some(peer) = peers.remove(at) {
                        engine.remove_session(peer.conn_id);
                        leaving.push(peer.stream);
                    }
                }
            }
            late.retain(|&at| peers.slots[at].is_some());
        }

        // Statistics: when a reader asked, and every 20 ms while readers
        // have been around lately. Nothing is published for nobody.
        //
        // The request first, the clock after it: figures have to be younger
        // than every request they answer (`stats_now` waits for such). The
        // other way round, a request made in between was taken off and
        // answered with an older time, and nobody asked again.
        let asked = shared.stats_wanted.load(Ordering::Relaxed)
            && shared.stats_wanted.swap(false, Ordering::SeqCst);
        let stats_now = shared.now_us();
        let due = stats_now.saturating_sub(shared.stats_at_us.load(Ordering::Relaxed))
            >= STATS_PERIOD.as_micros() as u64;
        let read_us = shared.stats_read_us.load(Ordering::Relaxed);
        let watched =
            read_us != 0 && stats_now.saturating_sub(read_us) <= STATS_INTEREST.as_micros() as u64;
        if asked || (due && watched) {
            for peer in peers.slots.iter().flatten() {
                if let Some(s) = engine.stats(peer.conn_id) {
                    peer.stream.stats.publish(&s);
                }
            }
            // The time the figures were taken at, not the time they were
            // out: `stats_now` waits for figures younger than its call.
            shared.stats_at_us.store(stats_now, Ordering::Release);
        }

        let now = Instant::now();
        let mut wait = engine.next_timeout(now);
        if !late.is_empty() || !ending.is_empty() || accept_busy {
            // A consumer held a queue's lock: come back shortly.
            wait = at_most(wait, crate::BUSY_RETRY);
        }
        wait = engine.prepare_wait(wait);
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
        let _ = waiter.wait_until(&mut poll, now, wait.and_then(|w| now.checked_add(w)));
        if armed {
            shared.gate.disarm();
        }
        engine.observe(&waiter);
    }

    for peer in peers.slots.iter().flatten() {
        if let Some(s) = engine.stats(peer.conn_id) {
            peer.stream.stats.publish(&s);
        }
    }
    shared.stats_at_us.store(shared.now_us(), Ordering::Release);
    ListenerRest {
        peers,
        ending,
        _unaccepted: unaccepted,
        _leaving: leaving,
        _shared: shared,
        _accepted: accepted,
        _returned: returned,
    }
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
        SendMsg { frame_id, priority: Priority::Ref, payload: vec![1; 60].into() }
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
        let held = rig.connecting.connected().hold();
        while !rig.io.engine.is_connected(rig.io.conn_id) {
            rig.io.turn();
        }
        assert!(soon(rig.io.turn()) && rig.io.handshake.is_some());
        drop(held);
        rig.io.turn();
        assert!(rig.io.handshake.is_none());
        assert_eq!(rig.connecting.connected().wait(Some(Duration::ZERO)), Ok(true));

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

    /// The buffers of frames that were read go back to the I/O thread, which
    /// frees them: many more than fit on the way leave nothing behind, nor
    /// do those that a dropped receiver never read.
    #[test]
    fn the_io_thread_gets_its_buffers_back() {
        let any = "127.0.0.1:0".parse().unwrap();
        let cfg = ClientConfig::for_lane(MediaLane::BroadcastIngest, 5);
        let listener = Listener::bind(any, cfg.clone()).unwrap();
        let sender = Sender::connect(listener.local_addr(), cfg).unwrap();
        let receiver = listener.accept().unwrap();
        for burst in 0..60 {
            for f in burst * 50..(burst + 1) * 50 {
                sender.send_frame_with_id(f, Priority::Ref, vec![f as u8; 100]).unwrap();
            }
            for _ in 0..50 {
                let frame = receiver.recv_frame().unwrap();
                assert_eq!(frame.payload, vec![frame.frame_id as u8; 100]);
            }
        }
        let returns = &listener.shared.returns;
        let given = || returns.given.load(Ordering::Relaxed);
        assert_eq!((given(), returns.left()), (3_000, 0));

        // When no more frames come it does not keep them: as many as there is
        // room for on the way, and more, are gone soon after.
        while returns.left() < 10 {
            listener.shared.give_back(vec![0; 8]);
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while returns.left() != 0 {
            assert!(Instant::now() < deadline, "kept without need");
            thread::sleep(Duration::from_millis(5));
            listener.shared.give_back(vec![0; 8]);
        }
        returns.given.store(3_000, Ordering::Relaxed);

        let stream = Arc::clone(&receiver.stream);
        for f in 0..5u32 {
            sender.send_frame_with_id(3_000 + f, Priority::Ref, vec![1; 100]).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while stream.frames.len() != 5 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        // Read in place, also by code that panics.
        let forever = Duration::MAX;
        let read = |f: &ReassembledObject| (f.frame_id, f.payload.len());
        assert_eq!(receiver.recv_frame_with(forever, read).unwrap(), Some((3_000, 100)));
        assert_eq!(given(), 3_001);
        let panics = std::panic::AssertUnwindSafe(|| {
            let _ = receiver.recv_frame_with(forever, |_| panic!("the application's fault"));
        });
        assert!(std::panic::catch_unwind(panics).is_err());
        assert_eq!((given(), stream.frames.len()), (3_002, 3));

        drop(receiver);
        assert_eq!(stream.frames.len(), 0);
        assert_eq!((given(), returns.left()), (3_005, 0));
        // This handle is all that keeps the I/O thread from freeing the
        // stream, which is its own.
        assert_eq!(Arc::strong_count(&stream), 2);
    }

    /// The engine ends the session of a caller that has gone while a reader is
    /// inside the lock of its queue, stopped there. The I/O thread serves the
    /// other connections; the reader, and every task, hears of the end when
    /// the lock is free.
    #[test]
    fn a_connection_that_expires_holds_up_no_other() {
        let any = "127.0.0.1:0".parse().unwrap();
        let cfg = ClientConfig::for_lane(MediaLane::BroadcastIngest, 5)
            .with_handshake_timeout(Duration::from_secs(60));
        let mut limits = ListenerLimits::default();
        limits.admission.heard_timeout = Duration::from_millis(400);
        let listener = Listener::bind_with(any, cfg.clone(), limits).unwrap();
        // This caller connects and says no more.
        let (mut io, _connecting) = SenderIo::open(listener.local_addr(), cfg.clone()).unwrap();
        let gone = loop {
            io.turn();
            if let Some(receiver) = listener.try_accept() {
                break receiver;
            }
            thread::sleep(Duration::from_millis(1));
        };
        let sender = Sender::connect(listener.local_addr(), cfg).unwrap();
        sender.send_frame_with_id(0, Priority::Ref, vec![7; 100]).unwrap();
        let alive = listener.accept().unwrap();
        let tasks = [Woken::new(), Woken::new()];
        let mut waiting: Vec<_> = tasks.iter().map(|_| Box::pin(gone.recv_frame_async())).collect();
        for (w, task) in waiting.iter_mut().zip(&tasks) {
            assert!(poll(w, task).is_pending());
        }

        let held = gone.stream.frames.hold();
        let began = Instant::now();
        let mut f = 0;
        while began.elapsed() < Duration::from_millis(1_500) {
            f += 1;
            sender.send_frame_with_id(f, Priority::Ref, vec![7; 100]).unwrap();
            let frame = alive.recv_frame_timeout(Duration::from_secs(20)).unwrap();
            assert!(frame.is_some(), "the I/O thread waits for a reader's lock");
        }
        assert_eq!(tasks.iter().map(|t| t.count()).sum::<u64>(), 0);
        drop(held);
        // One task is woken, and wakes the other.
        let deadline = Instant::now() + Duration::from_secs(20);
        for (w, task) in waiting.iter_mut().zip(&tasks) {
            while task.count() == 0 {
                assert!(Instant::now() < deadline, "a task never hears of the end");
                thread::sleep(Duration::from_millis(1));
            }
            assert!(matches!(poll(w, task), Ready(Err(_))));
        }
        assert!(gone.recv_frame().is_err());
        // The I/O thread, which owns it, frees the rest.
        drop(waiting);
        let stream = Arc::downgrade(&gone.stream);
        drop(gone);
        while stream.strong_count() != 0 {
            assert!(Instant::now() < deadline, "the stream is never freed");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Frames that wait for a reader to leave the lock when the session ends
    /// are still delivered, in their order, before the end.
    #[test]
    fn frames_left_over_when_a_connection_ends_are_delivered() {
        let stream = Arc::new(Stream {
            frames: Mailbox::new(8, 1 << 20),
            stats: StatsCell::with(None),
        });
        let mut peer = PeerState {
            conn_id: 1,
            reassembler: FrameReassembler::new(4),
            stream: Arc::clone(&stream),
            late: VecDeque::new(),
        };
        let mut evicted = Vec::new();
        let frame = |frame_id| ReassembledObject {
            conn_id: 1,
            frame_id,
            priority: Priority::Ref,
            sender_ts_us: 0,
            payload: vec![1; 10],
            fec_healed_frags: 0,
            rexmit_frags: 0,
        };
        assert!(!peer.deliver(frame(0), 8, &mut evicted));
        let held = stream.frames.hold();
        for f in 1..4 {
            assert!(peer.deliver(frame(f), 8, &mut evicted));
        }
        assert!(!peer.end(&mut evicted) && !peer.end(&mut evicted));
        drop(held);
        assert!(peer.end(&mut evicted));
        let got: Vec<_> = std::iter::from_fn(|| stream.frames.pop_wait(None).ok()).collect();
        assert_eq!(got.iter().map(|f| f.frame_id).collect::<Vec<_>>(), [0, 1, 2, 3]);
    }

    /// A reader stopped while it holds a queue's lock (here: the test, for
    /// as long as it likes) must not keep the I/O thread from ending.
    #[test]
    fn the_io_thread_ends_whoever_holds_a_queues_lock() {
        let any = "127.0.0.1:0".parse().unwrap();
        let mut listener = Listener::bind(any, ClientConfig::default()).unwrap();
        let sender = Sender::connect(listener.local_addr(), ClientConfig::default()).unwrap();
        let receiver = listener.accept().unwrap();
        let accepted = Arc::clone(&listener.accepted);
        let held = (accepted.hold(), receiver.stream.frames.hold());
        listener.shared.stop.store(true, Ordering::SeqCst);
        listener.shared.gate.wake_now();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !listener.thread.as_ref().unwrap().is_finished() {
            assert!(
                Instant::now() < deadline,
                "the I/O thread waits for a reader's lock"
            );
            thread::sleep(Duration::from_millis(1));
        }
        drop(held);
        // The readers see the end once the handle has closed the queues.
        listener.shutdown_inner();
        assert!(receiver.recv_frame().is_err());
        assert!(listener.accept().is_err());
        drop(sender);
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
