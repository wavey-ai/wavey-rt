//! Sharded, send-only broadcaster. Each shard processes peer feedback and
//! discards reverse media. Use Engine for applications that need both directions.

pub mod client;
pub mod mesh;

pub use client::{ClientConfig, Listener, Receiver, Sender};
pub use mesh::{FrameReassembler, MediaLane, MeshRelay, ReassembledObject};
pub use wavey_rt_core::{
    DeliveredPacket, DeliveryMode, FecMode, OptimizeFor, Priority, SendError, SessionConfig,
    SessionCrypto, SessionStats,
};
pub use wavey_rt_mio::{poll_deadline, Engine};

use wavey_rt_mio::Event;

use mio::{Events, Poll, Token, Waker};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{
    mpsc::{sync_channel, Receiver as MpscReceiver, SyncSender},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const WAKE_TOKEN: Token = Token(0);
const SOCK_TOKEN: Token = Token(1);

const MAX_COMMANDS: usize = 256;
const MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;
const COMMANDS_PER_TURN: usize = 64;

#[derive(Default)]
struct Counters {
    queued_bytes: AtomicUsize,
    rejected_commands: AtomicU64,
    rejected_frames: AtomicU64,
}

impl Counters {
    fn reserve(&self, bytes: usize) -> bool {
        let mut used = self.queued_bytes.load(Ordering::Relaxed);
        while bytes <= MAX_QUEUED_BYTES - used {
            match self.queued_bytes.compare_exchange_weak(
                used,
                used + bytes,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(current) => used = current,
            }
        }
        false
    }
}

enum ShardCmd {
    AddSession {
        peer: SocketAddr,
        cfg: Box<SessionConfig>,
        local_id_out: SyncSender<u32>,
    },
    SendFrame {
        conn_id: u32,
        frame_id: u32,
        priority: Priority,
        payload: Vec<u8>,
    },
    BroadcastFrame {
        frame_id: u32,
        priority: Priority,
        payload: Arc<[u8]>,
    },
}

impl ShardCmd {
    fn bytes(&self) -> usize {
        match self {
            Self::AddSession { .. } => 0,
            Self::SendFrame { payload, .. } => payload.capacity(),
            Self::BroadcastFrame { payload, .. } => payload.len(),
        }
    }
}

struct ShardHandle {
    cmds: SyncSender<ShardCmd>,
    counters: Arc<Counters>,
    waker: Arc<Waker>,
    stop: Arc<AtomicBool>,
    local_addr: SocketAddr,
    thread: Option<JoinHandle<()>>,
}

impl ShardHandle {
    fn enqueue(&self, cmd: ShardCmd) -> bool {
        let n = cmd.bytes();
        let c = &self.counters;
        if c.reserve(n) {
            if self.cmds.try_send(cmd).is_ok() {
                let _ = self.waker.wake();
                return true;
            }
            c.queued_bytes.fetch_sub(n, Ordering::Relaxed);
        }
        c.rejected_commands.fetch_add(1, Ordering::Relaxed);
        false
    }
}

/// Multi-shard non-blocking `wavey-rt` Runtime.
pub struct Runtime {
    shards: Vec<ShardHandle>,
}

impl Runtime {
    /// Spawns `n_shards` independent non-blocking I/O shards bound to
    /// `bind_addr` (using `SO_REUSEPORT` when `n_shards > 1`).
    pub fn bind(bind_addr: SocketAddr, n_shards: usize) -> io::Result<Self> {
        let n = n_shards.max(1);
        let reuse_port = n > 1;
        let mut shards = Vec::with_capacity(n);

        for i in 0..n {
            let poll = Poll::new()?;
            let waker = Arc::new(Waker::new(poll.registry(), WAKE_TOKEN)?);
            let engine = Engine::bind(poll.registry(), SOCK_TOKEN, bind_addr, reuse_port)?;
            let local_addr = engine.local_addr();
            let (cmds, rx) = sync_channel(MAX_COMMANDS);
            let counters = Arc::new(Counters::default());
            let stop = Arc::new(AtomicBool::new(false));

            let stats = Arc::clone(&counters);
            let t_stop = Arc::clone(&stop);
            let handle = thread::Builder::new()
                .name(format!("wavey-rt-shard-{i}"))
                .spawn(move || shard_loop(poll, engine, rx, stats, t_stop))?;

            shards.push(ShardHandle {
                cmds,
                counters,
                waker,
                stop,
                local_addr,
                thread: Some(handle),
            });
        }

        Ok(Self { shards })
    }

    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    pub fn shard_addr(&self, shard: usize) -> Option<SocketAddr> {
        self.shards.get(shard).map(|s| s.local_addr)
    }

    /// Adds a session to shard `shard_idx` and returns its assigned `conn_id`.
    /// The shard removes the session when the peer closes it.
    pub fn add_session(&self, shard_idx: usize, peer: SocketAddr, cfg: SessionConfig) -> u32 {
        let s = &self.shards[shard_idx % self.shards.len()];
        let (reply, id) = sync_channel(1);
        s.cmds
            .send(ShardCmd::AddSession {
                peer,
                cfg: Box::new(cfg),
                local_id_out: reply,
            })
            .expect("shard stopped");
        let _ = s.waker.wake();
        id.recv().expect("shard stopped")
    }

    /// Submit a frame. Use try_send_frame to check for immediate rejection.
    pub fn send_frame(
        &self,
        shard_idx: usize,
        conn_id: u32,
        frame_id: u32,
        priority: Priority,
        payload: Vec<u8>,
    ) {
        self.try_send_frame(shard_idx, conn_id, frame_id, priority, payload);
    }

    /// Returns false if the shard queue rejected this request. The session
    /// can still reject an accepted frame later. See rejected_frames().
    pub fn try_send_frame(
        &self,
        shard_idx: usize,
        conn_id: u32,
        frame_id: u32,
        priority: Priority,
        payload: Vec<u8>,
    ) -> bool {
        self.shards[shard_idx % self.shards.len()].enqueue(ShardCmd::SendFrame {
            conn_id,
            frame_id,
            priority,
            payload,
        })
    }

    /// Broadcast to all shards. Use try_broadcast_frame to check admission.
    pub fn broadcast_frame(&self, frame_id: u32, priority: Priority, payload: Arc<[u8]>) {
        self.try_broadcast_frame(frame_id, priority, payload);
    }

    /// Share a payload across shards. Returns the number of accepting shards.
    pub fn try_broadcast_frame(
        &self,
        frame_id: u32,
        priority: Priority,
        payload: Arc<[u8]>,
    ) -> usize {
        self.shards
            .iter()
            .filter(|s| {
                s.enqueue(ShardCmd::BroadcastFrame {
                    frame_id,
                    priority,
                    payload: Arc::clone(&payload),
                })
            })
            .count()
    }

    /// Requests refused before fan-out, counted once per affected shard.
    pub fn rejected_commands(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.counters.rejected_commands.load(Ordering::Relaxed))
            .sum()
    }

    /// Frames refused by the transport, counted once per affected session.
    pub fn rejected_frames(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.counters.rejected_frames.load(Ordering::Relaxed))
            .sum()
    }

    /// Stop all shards and join their threads.
    pub fn shutdown(self) {
        drop(self);
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        for s in &self.shards {
            s.stop.store(true, Ordering::SeqCst);
            let _ = s.waker.wake();
        }
        for s in &mut self.shards {
            if let Some(h) = s.thread.take() {
                let _ = h.join();
            }
        }
    }
}

fn shard_loop(
    mut poll: Poll,
    mut engine: Engine,
    cmds: MpscReceiver<ShardCmd>,
    counters: Arc<Counters>,
    stop: Arc<AtomicBool>,
) {
    let mut events = Events::with_capacity(256);
    let mut active_ids: Vec<u32> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        let mut processed = 0;
        for cmd in cmds.try_iter().take(COMMANDS_PER_TURN) {
            processed += 1;
            let bytes = cmd.bytes();
            if bytes != 0 {
                counters.queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
            }
            let now = Instant::now();
            match cmd {
                ShardCmd::AddSession {
                    peer,
                    cfg,
                    local_id_out,
                } => {
                    let cid = engine.add_session(peer, *cfg, None);
                    active_ids.push(cid);
                    let _ = local_id_out.send(cid);
                }
                ShardCmd::SendFrame {
                    conn_id,
                    frame_id,
                    priority,
                    payload,
                } => {
                    if engine
                        .send_frame(now, conn_id, frame_id, priority, &payload)
                        .is_none()
                    {
                        counters.rejected_frames.fetch_add(1, Ordering::Relaxed);
                    }
                }
                ShardCmd::BroadcastFrame {
                    frame_id,
                    priority,
                    payload,
                } => {
                    for &cid in &active_ids {
                        if engine
                            .send_frame(now, cid, frame_id, priority, &payload)
                            .is_none()
                        {
                            counters.rejected_frames.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        let _ = engine.service(Instant::now());
        // Reverse traffic still needs ACKs. Retire it before asking for a
        // deadline so an unread packet cannot keep the shard awake.
        let now = Instant::now();
        while engine.recv_any_with(now, |_, _, _| ()).is_some() {}
        while let Some(event) = engine.next_event() {
            if let Event::ClosedByPeer(id, _) = event {
                active_ids.retain(|&cid| cid != id);
            }
        }
        if processed < COMMANDS_PER_TURN {
            let wait = engine
                .next_timeout(Instant::now())
                .unwrap_or(Duration::from_secs(1));
            if !wait.is_zero() {
                let _ = poll_deadline(&mut poll, &mut events, wait);
            }
        }
    }
}
