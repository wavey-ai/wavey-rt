//! High-level Rust client SDK for `wavey-rt`.
//!
//! Provides ergonomic [`Sender`], [`Listener`], and [`Receiver`] handles built
//! on [`wavey_rt_mio::Engine`] and [`crate::mesh::FrameReassembler`] with
//! automatic 1-RTT handshakes, background non-blocking `mio` I/O threads, and
//! live [`SessionStats`] snapshots.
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

use crate::mesh::{FrameReassembler, MediaLane, ReassembledObject};
use mio::{Events, Poll, Token, Waker};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use wavey_rt_core::{FecMode, OptimizeFor, Priority, SessionConfig, SessionStats};
use wavey_rt_mio::{Engine, Event};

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
    /// Optional `SO_REUSEPORT` flag for [`Listener::bind`].
    pub reuse_port: bool,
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
            reuse_port: false,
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

    /// Enables or disables `SO_REUSEPORT` on [`Listener::bind`].
    pub fn with_reuse_port(mut self, reuse_port: bool) -> Self {
        self.reuse_port = reuse_port;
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
        cfg
    }
}

struct SendMsg {
    frame_id: u32,
    priority: Priority,
    payload: Vec<u8>,
}

/// Outbound `wavey-rt` contributor client.
///
/// Runs a dedicated non-blocking `mio` I/O thread that handles pacing,
/// sliding-window RLNC FEC, coded ARQ, RTT tracking, and keepalives.
pub struct Sender {
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    conn_id: u32,
    lane: MediaLane,
    next_frame_id: AtomicU32,
    tx: mpsc::SyncSender<SendMsg>,
    waker: Arc<Waker>,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<Option<SessionStats>>>,
    thread: Option<JoinHandle<()>>,
}

impl Sender {
    /// Connects to a `wavey-rt` [`Listener`] at `peer` via a 1-RTT handshake.
    pub fn connect(peer: SocketAddr, cfg: ClientConfig) -> io::Result<Self> {
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKE_TOKEN)?);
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
        let conn_id = engine.connect(Instant::now(), peer, cfg.to_session_config());

        let (tx, rx) = mpsc::sync_channel::<SendMsg>(256);
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(None));
        let (hs_tx, hs_rx) = mpsc::sync_channel::<io::Result<()>>(1);

        let t_stop = Arc::clone(&stop);
        let t_stats = Arc::clone(&stats);
        let hs_deadline = Instant::now() + cfg.handshake_timeout;

        let thread = thread::Builder::new()
            .name(format!("wavey-rt-sender-{conn_id}"))
            .spawn(move || {
                sender_loop(
                    poll,
                    engine,
                    conn_id,
                    rx,
                    t_stop,
                    t_stats,
                    hs_tx,
                    hs_deadline,
                )
            })?;

        match hs_rx.recv_timeout(cfg.handshake_timeout + Duration::from_millis(200)) {
            Ok(Ok(())) => Ok(Self {
                local_addr,
                peer_addr: peer,
                conn_id,
                lane: cfg.lane,
                next_frame_id: AtomicU32::new(0),
                tx,
                waker,
                stop,
                stats,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                stop.store(true, Ordering::SeqCst);
                let _ = waker.wake();
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                let _ = waker.wake();
                let _ = thread.join();
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "wavey-rt 1-RTT handshake timed out",
                ))
            }
        }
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

    /// Enqueues a frame with an explicit `priority`, returning its assigned `frame_id`.
    pub fn send_frame(&self, priority: Priority, payload: Vec<u8>) -> io::Result<u32> {
        let frame_id = self.next_frame_id.fetch_add(1, Ordering::Relaxed);
        self.send_frame_with_id(frame_id, priority, payload)?;
        Ok(frame_id)
    }

    /// Enqueues a frame with an caller-chosen `frame_id` and `priority`.
    /// Returns `NotConnected` after the peer closed the session.
    pub fn send_frame_with_id(
        &self,
        frame_id: u32,
        priority: Priority,
        payload: Vec<u8>,
    ) -> io::Result<()> {
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "wavey-rt sender is closed",
            ));
        }
        self.tx
            .try_send(SendMsg {
                frame_id,
                priority,
                payload,
            })
            .map_err(|err| match err {
                mpsc::TrySendError::Full(_) => {
                    io::Error::new(io::ErrorKind::WouldBlock, "wavey-rt sender queue full")
                }
                mpsc::TrySendError::Disconnected(_) => {
                    io::Error::new(io::ErrorKind::NotConnected, "wavey-rt sender is closed")
                }
            })?;
        let _ = self.waker.wake();
        Ok(())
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

    /// Returns the latest [`SessionStats`] snapshot from the I/O thread.
    pub fn stats(&self) -> Option<SessionStats> {
        self.stats.lock().ok().and_then(|g| *g)
    }

    /// Stops the background I/O thread and releases the UDP socket.
    pub fn close(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.waker.wake();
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

#[allow(clippy::too_many_arguments)]
fn sender_loop(
    mut poll: Poll,
    mut engine: Engine,
    conn_id: u32,
    rx: mpsc::Receiver<SendMsg>,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<Option<SessionStats>>>,
    hs_tx: mpsc::SyncSender<io::Result<()>>,
    hs_deadline: Instant,
) {
    let mut events = Events::with_capacity(64);
    let mut hs_notified = false;
    let mut last_stats_at = Instant::now();
    let mut pending_send: Option<SendMsg> = None;

    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();

        if hs_notified {
            if let Some(msg) = pending_send.take() {
                if engine
                    .send_frame(now, conn_id, msg.frame_id, msg.priority, &msg.payload)
                    .is_none()
                {
                    pending_send = Some(msg);
                }
            }
            if pending_send.is_none() {
                while let Ok(msg) = rx.try_recv() {
                    if engine
                        .send_frame(now, conn_id, msg.frame_id, msg.priority, &msg.payload)
                        .is_none()
                    {
                        pending_send = Some(msg);
                        break;
                    }
                }
            }
        }

        let _ = engine.service(now);
        while engine.recv_any_with(now, |_, _, _| ()).is_some() {}

        // The peer closed the session. The reply left in this pass. The end
        // of the thread gives `NotConnected` to the next send.
        if engine.closed(conn_id).is_some() {
            let _ = hs_tx.try_send(Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "the peer closed the wavey-rt session",
            )));
            break;
        }

        if !hs_notified {
            if engine.is_connected(conn_id) {
                hs_notified = true;
                let _ = hs_tx.try_send(Ok(()));
            } else if now >= hs_deadline {
                let _ = hs_tx.try_send(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "wavey-rt 1-RTT handshake timed out",
                )));
                break;
            }
        }

        if now.saturating_duration_since(last_stats_at) >= Duration::from_millis(20) {
            if let Ok(mut g) = stats.try_lock() {
                *g = engine.stats(conn_id);
                last_stats_at = now;
            }
        }

        let after = Instant::now();
        let mut wait = engine
            .next_timeout(after)
            .unwrap_or(Duration::from_millis(50))
            .min(Duration::from_millis(50));
        if pending_send.is_some() {
            wait = wait.min(Duration::from_millis(1));
        }
        if !hs_notified {
            wait = wait.min(hs_deadline.saturating_duration_since(after));
        }
        if !wait.is_zero() {
            let _ = wavey_rt_mio::poll_deadline(&mut poll, &mut events, wait);
        }
    }

    if let Ok(mut g) = stats.lock() {
        *g = engine.stats(conn_id);
    }
}

/// Inbound `wavey-rt` session accepted by a [`Listener`].
///
/// Delivers complete reassembled media objects ([`ReassembledObject`]) from one
/// contributor connection.
pub struct Receiver {
    conn_id: u32,
    rx: mpsc::Receiver<ReassembledObject>,
    stats: Arc<Mutex<Option<SessionStats>>>,
}

impl Receiver {
    /// Local 32-bit `wavey-rt` Connection ID assigned to this contributor session.
    pub fn conn_id(&self) -> u32 {
        self.conn_id
    }

    /// Blocks until the next complete frame arrives. Returns `UnexpectedEof`
    /// after the last frame when the listener stops or the peer closes.
    pub fn recv_frame(&self) -> io::Result<ReassembledObject> {
        self.rx
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "wavey-rt session closed"))
    }

    /// Waits up to `timeout` for the next complete frame.
    pub fn recv_frame_timeout(&self, timeout: Duration) -> io::Result<Option<ReassembledObject>> {
        match self.rx.recv_timeout(timeout) {
            Ok(obj) => Ok(Some(obj)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "wavey-rt session closed",
            )),
        }
    }

    /// Non-blocking poll for the next complete frame.
    pub fn try_recv_frame(&self) -> Option<ReassembledObject> {
        self.rx.try_recv().ok()
    }

    /// Returns the latest [`SessionStats`] snapshot for this contributor session.
    pub fn stats(&self) -> Option<SessionStats> {
        self.stats.lock().ok().and_then(|g| *g)
    }
}

/// Inbound `wavey-rt` listener accepting 1-RTT contributor connections.
pub struct Listener {
    local_addr: SocketAddr,
    accept_rx: mpsc::Receiver<Receiver>,
    waker: Arc<Waker>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// Binds a `wavey-rt` listener on `bind_addr` using `cfg`.
    pub fn bind(bind_addr: SocketAddr, cfg: ClientConfig) -> io::Result<Self> {
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKE_TOKEN)?);
        let mut engine = Engine::bind(poll.registry(), SOCK_TOKEN, bind_addr, cfg.reuse_port)?;
        let local_addr = engine.local_addr();
        engine.set_listen_config(cfg.to_session_config());

        let (accept_tx, accept_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let t_stop = Arc::clone(&stop);
        let max_reassembly = cfg.max_reassembly_frames;

        let thread = thread::Builder::new()
            .name(format!("wavey-rt-listener-{}", local_addr.port()))
            .spawn(move || listener_loop(poll, engine, max_reassembly, accept_tx, t_stop))?;

        Ok(Self {
            local_addr,
            accept_rx,
            waker,
            stop,
            thread: Some(thread),
        })
    }

    /// Local UDP socket address bound by this listener.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Blocks until a new contributor connects and completes its 1-RTT handshake.
    pub fn accept(&self) -> io::Result<Receiver> {
        self.accept_rx
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "wavey-rt listener closed"))
    }

    /// Waits up to `timeout` for a new contributor connection.
    pub fn accept_timeout(&self, timeout: Duration) -> io::Result<Option<Receiver>> {
        match self.accept_rx.recv_timeout(timeout) {
            Ok(r) => Ok(Some(r)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "wavey-rt listener closed",
            )),
        }
    }

    /// Non-blocking check for a newly accepted contributor.
    pub fn try_accept(&self) -> Option<Receiver> {
        self.accept_rx.try_recv().ok()
    }

    /// Stops the listener and joins its background I/O thread.
    pub fn close(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.waker.wake();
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

struct PeerState {
    reassembler: FrameReassembler,
    tx: mpsc::Sender<ReassembledObject>,
    stats: Arc<Mutex<Option<SessionStats>>>,
}

fn listener_loop(
    mut poll: Poll,
    mut engine: Engine,
    max_reassembly: usize,
    accept_tx: mpsc::Sender<Receiver>,
    stop: Arc<AtomicBool>,
) {
    let mut events = Events::with_capacity(128);
    let mut peers: HashMap<u32, PeerState> = HashMap::new();
    let mut last_stats_at = Instant::now();

    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let _ = engine.service(now);

        while let Some(cid) = engine.pop_accepted() {
            let (tx, rx) = mpsc::channel();
            let stats = Arc::new(Mutex::new(engine.stats(cid)));
            peers.insert(
                cid,
                PeerState {
                    reassembler: FrameReassembler::new(max_reassembly),
                    tx,
                    stats: Arc::clone(&stats),
                },
            );
            let _ = accept_tx.send(Receiver {
                conn_id: cid,
                rx,
                stats,
            });
        }

        let mut disconnected: Vec<u32> = Vec::new();
        while let Some(()) = engine.recv_any_with(now, |cid, meta, data| {
            if let Some(peer) = peers.get_mut(&cid) {
                if let Some(obj) = peer.reassembler.push(meta, data) {
                    if peer.tx.send(obj).is_err() {
                        disconnected.push(cid);
                    }
                }
            }
        }) {}

        // `Closed` follows when all media of a closed session is read. The
        // receiver then gets the frames that wait, and after them the end.
        while let Some(event) = engine.next_event() {
            if let Event::Closed(cid) = event {
                peers.remove(&cid);
            }
        }

        for cid in disconnected {
            peers.remove(&cid);
            engine.remove_session(cid);
        }

        if now.saturating_duration_since(last_stats_at) >= Duration::from_millis(20) {
            for (&cid, peer) in &peers {
                if let Ok(mut g) = peer.stats.try_lock() {
                    *g = engine.stats(cid);
                }
            }
            last_stats_at = now;
        }

        let wait = engine
            .next_timeout(Instant::now())
            .unwrap_or(Duration::from_millis(50))
            .min(Duration::from_millis(50));
        if !wait.is_zero() {
            let _ = wavey_rt_mio::poll_deadline(&mut poll, &mut events, wait);
        }
    }
}
