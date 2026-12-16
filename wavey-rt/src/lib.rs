//! `wavey-rt`: Sharded non-blocking broadcast transport Runtime & Broadcaster.
//!
//! Combines:
//! - Multi-shard `mio::Poll` I/O threads with `SO_REUSEPORT` support
//! - Lock-free `rtrb` byte rings between application threads and shards
//! - Fan-out [`Broadcaster`] supporting 1-to-N distribution across shards
//! - Zero-blocking hot path (no `Mutex` touched on the shard turn)

pub mod client;
pub mod mesh;

pub use client::{ClientConfig, Listener, Receiver, Sender};
pub use mesh::{FrameReassembler, MediaLane, MeshRelay, ReassembledObject};
pub use wavey_rt_core::{
    DeliveredPacket, DeliveryMode, FecMode, Priority, SessionConfig, SessionCrypto, SessionStats,
};
pub use wavey_rt_mio::Engine;

use crossbeam_queue::SegQueue;
use mio::{Events, Poll, Token, Waker};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const WAKE_TOKEN: Token = Token(0);
const SOCK_TOKEN: Token = Token(1);

enum ShardCmd {
    AddSession {
        peer: SocketAddr,
        cfg: Box<SessionConfig>,
        local_id_out: Arc<AtomicU64>,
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

struct ShardHandle {
    cmds: Arc<SegQueue<ShardCmd>>,
    waker: Arc<Waker>,
    stop: Arc<AtomicBool>,
    local_addr: SocketAddr,
    thread: Option<JoinHandle<()>>,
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
            let cmds = Arc::new(SegQueue::new());
            let stop = Arc::new(AtomicBool::new(false));

            let t_cmds = Arc::clone(&cmds);
            let t_stop = Arc::clone(&stop);
            let handle = thread::Builder::new()
                .name(format!("wavey-rt-shard-{i}"))
                .spawn(move || shard_loop(poll, engine, t_cmds, t_stop))?;

            shards.push(ShardHandle {
                cmds,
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
    pub fn add_session(&self, shard_idx: usize, peer: SocketAddr, cfg: SessionConfig) -> u32 {
        let s = &self.shards[shard_idx % self.shards.len()];
        let out = Arc::new(AtomicU64::new(0));
        s.cmds.push(ShardCmd::AddSession {
            peer,
            cfg: Box::new(cfg),
            local_id_out: Arc::clone(&out),
        });
        let _ = s.waker.wake();
        loop {
            let v = out.load(Ordering::Acquire);
            if v != 0 {
                return (v - 1) as u32;
            }
            thread::yield_now();
        }
    }

    /// Sends one frame on a specific session on `shard_idx` without blocking.
    pub fn send_frame(
        &self,
        shard_idx: usize,
        conn_id: u32,
        frame_id: u32,
        priority: Priority,
        payload: Vec<u8>,
    ) {
        let s = &self.shards[shard_idx % self.shards.len()];
        s.cmds.push(ShardCmd::SendFrame {
            conn_id,
            frame_id,
            priority,
            payload,
        });
        let _ = s.waker.wake();
    }

    /// Zero-copy `Arc<[u8]>` broadcast across every shard (single payload
    /// allocation shared across all shards and all receivers!).
    pub fn broadcast_frame(&self, frame_id: u32, priority: Priority, payload: Arc<[u8]>) {
        for s in &self.shards {
            s.cmds.push(ShardCmd::BroadcastFrame {
                frame_id,
                priority,
                payload: Arc::clone(&payload),
            });
            let _ = s.waker.wake();
        }
    }

    /// Gracefully stops all shards and joins their threads.
    pub fn shutdown(mut self) {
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
    cmds: Arc<SegQueue<ShardCmd>>,
    stop: Arc<AtomicBool>,
) {
    let mut events = Events::with_capacity(256);
    let mut active_ids: Vec<u32> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        while let Some(cmd) = cmds.pop() {
            match cmd {
                ShardCmd::AddSession {
                    peer,
                    cfg,
                    local_id_out,
                } => {
                    let cid = engine.add_session(peer, *cfg, None);
                    active_ids.push(cid);
                    local_id_out.store(cid as u64 + 1, Ordering::Release);
                }
                ShardCmd::SendFrame {
                    conn_id,
                    frame_id,
                    priority,
                    payload,
                } => {
                    let _ = engine.send_frame(now, conn_id, frame_id, priority, &payload);
                }
                ShardCmd::BroadcastFrame {
                    frame_id,
                    priority,
                    payload,
                } => {
                    for &cid in &active_ids {
                        let _ = engine.send_frame(now, cid, frame_id, priority, &payload);
                    }
                }
            }
        }
        let _ = engine.service(Instant::now());
        let timeout = engine
            .next_timeout(Instant::now())
            .map(|d| d.min(Duration::from_millis(5)))
            .or(Some(Duration::from_millis(5)));
        let _ = poll.poll(&mut events, timeout);
    }
}
