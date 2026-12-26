//! Sharded, send-only broadcaster. Each shard processes peer feedback and
//! discards reverse media. Use Engine for applications that need both directions.
//!
//! # Threads and hand-off
//!
//! A [`Runtime`] runs one I/O thread per shard. Application threads talk to
//! a shard through a bounded command queue and never share session state
//! with it:
//!
//! * a shard never waits for an application thread: a command whose sender
//!   was stopped half-way through handing it over is not there yet, and it
//!   and those behind it are taken when the sender has finished. Nor does
//!   it free the application's payloads (with many allocators that is to
//!   wait for a thread stopped inside its own `malloc`), whatever their
//!   size and however many are under way: the application side does, in a
//!   later send or in [`Runtime::free_sent_payloads`]. The exception, more
//!   than 128 threads inside a send to one shard at the same instant, is
//!   counted in [`RuntimeStats::unkept_payloads`]. No library can prevent
//!   that the allocator lets threads share a heap: there a shard can still
//!   wait in its own `malloc` for a thread that was stopped in its. glibc
//!   does that in a process with more threads than it makes heaps (2.44:
//!   one for each CPU); `MALLOC_ARENA_MAX`, or `mallopt(M_ARENA_MAX, ..)`
//!   before the threads start, raises the number. The allocator of macOS
//!   has heaps for each CPU and none for a thread, so it can happen there
//!   with any number of threads. An application that must exclude it sets a
//!   `#[global_allocator]` with a heap for each thread;
//! * a send costs one queue push; the shard's poll waker is written only
//!   when the shard is actually asleep (at most one system call per sleep,
//!   however many threads send);
//! * frame bytes are never copied between threads or between sessions: a
//!   `Vec<u8>` is moved into the shard, an `Arc<[u8]>` broadcast is shared
//!   by every session of every shard;
//! * a broadcast is spread over loop passes, so the first sessions'
//!   datagrams are on the wire while later sessions are still being queued,
//!   and feedback, timers and other commands are served in between.
//!
//! # Broadcasts under pressure
//!
//! Fan-out takes time: a frame for a thousand sessions is tens of
//! thousands of datagrams, and the socket's send buffer can fill. What a
//! shard holds meanwhile is bounded, and what it cannot send in time it
//! drops where the application can see it:
//!
//! * broadcasts in progress advance together, a later one behind the one
//!   ahead of it, so a small frame does not wait for a large one to reach
//!   every session and each session gets the frames in order;
//! * a shard holds at most [`RuntimeConfig::broadcast_backlog`] broadcasts
//!   that have not reached all of its sessions, and their bytes stay in
//!   the 32 MiB command budget until they have:
//!   [`Runtime::try_broadcast_frame`] refuses beyond that;
//! * a broadcast that could not be started on a single session within
//!   [`RuntimeConfig::broadcast_max_wait`] of its submission is dropped
//!   whole on that shard and counted in
//!   [`RuntimeStats::dropped_broadcasts`]: every session of the shard
//!   misses the same frame, none gets it late. A broadcast that has
//!   started is finished.
//!
//! # Async
//!
//! Sending is a queue push and never blocks. The methods that wait have an
//! `_async` twin for tasks of any executor (see [`client`] for what they
//! promise): [`Runtime::accept_async`], [`Runtime::add_session_async`],
//! [`Runtime::session_stats_async`] and their variants.
//! [`Runtime::send_frame_async`] waits for room in the *shard's* queue only;
//! unlike [`Sender::send_frame_async`] it does not slow its caller down to
//! what the session can send. Dropping the [`Runtime`] joins its threads.
//!
//! # Viewers
//!
//! What a server of many viewers does most is take in their reports. A
//! viewer therefore reports when it has something to say, not every 10 ms:
//! [`FeedbackMode::OnChange`]. It is the receiver's own choice, made on its
//! side:
//!
//! * a [`Receiver`] (from a [`Listener`]) and a [`MeshRelay`] towards its
//!   upstream do so unless told otherwise ([`ClientConfig::with_feedback`],
//!   [`MeshRelay::with_feedback`]);
//! * a viewer that connects to a [`Runtime`] with an [`Engine`] brings its
//!   own [`SessionConfig`], and sets it there:
//!
//! ```
//! use wavey_rt::{mesh::MediaLane, FeedbackMode, SessionConfig};
//!
//! let viewer = SessionConfig {
//!     feedback: FeedbackMode::OnChange,
//!     ..MediaLane::Video4k.session_config(80)
//! };
//! # assert_eq!(viewer.feedback, FeedbackMode::OnChange);
//! ```
//!
//! Peers of any release and mode work with each other.
//!
//! # Shards
//!
//! With more than one shard all shards share one UDP port
//! ([`wavey_rt_mio::ShardGroup`]): every datagram a peer sends back reaches
//! the shard that owns its session, steered by the kernel on Linux and
//! forwarded between the shards elsewhere.

pub mod affinity;
mod budget;
pub mod client;
mod lent;
mod mailbox;
pub mod mesh;
mod returns;
mod stats_cell;
mod sync;
mod tasks;
mod wake;

pub use client::{ClientConfig, Listener, ListenerLimits, Receiver, Sender};
pub use mesh::{FrameReassembler, MediaLane, MeshRelay, ReassembledObject};
pub use wavey_rt_core::{
    DeliveredPacket, DeliveryMode, FecMode, FeedbackMode, OptimizeFor, Priority, RepairTiming,
    SendError, SessionConfig, SessionCrypto, SessionLimits, SessionStats, SharedPayload,
};
pub use wavey_rt_mio::{
    poll_deadline, AdmissionLimits, Engine, EngineConfig, EngineStats, ShardMismatch, SocketTuning,
};
/// What [`Engine::bind`] and [`poll_deadline`] take.
pub use wavey_rt_mio::{Event, Events, Interest, Poll, Registry, Token, Waker};

use budget::{Budget, MAX_BROADCASTS, MAX_QUEUED_BYTES};
use client::CloseGate;
use lent::Lent;
use mailbox::{answer, Asked, Asker, Mailbox, Refused};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::TrySendError;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{self, Context, Wake, Waker as TaskWaker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use sync::MAX_COMMANDS;
use tasks::{Admission, TaskGate};
use wake::{CachePadded, WakeGate};
use wavey_rt_mio::{queue, Gate, HandshakeWorker, ShardGroup, Waiter, MAX_SHARDS};

const WAKE_TOKEN: Token = Token(0);
const SOCK_TOKEN: Token = Token(1);

const COMMANDS_PER_TURN: usize = 64;
/// Datagrams' worth of sessions a broadcast queues per loop pass (four
/// `sendmmsg` batches): the pass then sends them, serves timers, feedback
/// and new commands, and only then takes the next slice.
const BROADCAST_SLICE: usize = 256;
/// Sessions a pass looks at for the broadcasts in progress, counting those
/// it steps over because they have the frame already. A step over is one
/// array read, so this bounds a pass to a few microseconds of looking.
const BROADCAST_SCAN: usize = 4_096;
/// An I/O thread that found a task inside a lock is back after this long.
pub(crate) const BUSY_RETRY: Duration = Duration::from_micros(200);
/// Frames at least this long are queued by reference; shorter ones are
/// copied into the session's slab, which is cheaper than keeping a
/// reference-counted buffer alive for a datagram or two.
pub(crate) const SHARE_MIN_BYTES: usize = 2 * 1024;

/// Warns once per process when the OS granted a small receive buffer.
pub(crate) fn check_socket_tuning(what: &str, tuning: &SocketTuning) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    if tuning.recv_buffer_is_small() {
        WARNED.call_once(|| {
            eprintln!(
                "wavey-rt: {what}: UDP receive buffer is {} bytes of the {} requested; \
                 bursts will be dropped when the I/O thread stalls \
                 (on Linux raise net.core.rmem_max)",
                tuning.recv_buffer, tuning.requested_buffer
            );
        });
    }
}

/// Options for [`Runtime::bind_with`].
///
/// Build one with `RuntimeConfig::default()` (or [`RuntimeConfig::shards`])
/// and change the fields you need; new options are added here without
/// breaking callers.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RuntimeConfig {
    /// Number of I/O threads (at least 1, at most 64: `bind_with` refuses
    /// more). All of them share the one bound address.
    pub shards: usize,
    /// Socket and datapath options of every shard's engine. For a server of
    /// many viewers look at [`EngineConfig::feedback_wait_us`]: with 1,000
    /// there, broadcasts to 512 and 1,280 viewers cost 30 and 40% fewer
    /// processor cycles. Behind a rate limit on the server's own card see
    /// [`EngineConfig::max_train_bytes`].
    pub engine: EngineConfig,
    /// Accept incoming 1-RTT connections with this session template (the
    /// same on every shard). Accepted sessions join the broadcast set and
    /// are reported by [`Runtime::try_accept`]. `None` (default): sessions
    /// are only created by `add_session`.
    ///
    /// A connection gets broadcasts from the moment its hello is answered,
    /// within [`EngineConfig::admission`]: up to 1 MiB until its caller has
    /// been heard from. A caller that never is, and one that stops
    /// answering, leaves the broadcast set
    /// ([`RuntimeStats::expired_sessions`]).
    ///
    /// The viewers should connect with
    /// [`SessionConfig::feedback`] set to [`FeedbackMode::OnChange`]: it
    /// saves this server up to 58% of its processor cycles. It is theirs to
    /// set, as the mode is not negotiated; in this template it matters only
    /// if the callers send.
    pub listen: Option<SessionConfig>,
    /// With `listen`: run the key exchange of incoming connections on a
    /// worker thread shared by all shards instead of on the I/O threads
    /// (default true). Messages on the wire are the same either way.
    pub handshake_worker: bool,
    /// Threads of that worker (default 1).
    pub handshake_threads: usize,
    /// Accepted connections [`Runtime::try_accept`] holds for the
    /// application before further ones go unreported (they still receive
    /// broadcasts and are counted in [`RuntimeStats::accept_overflow`]).
    /// Default 1,024.
    pub accept_backlog: usize,
    /// Pin shard `i` to CPU `pin_cores[i % len]` (Linux `sched_setaffinity`;
    /// ignored elsewhere). Default empty: the scheduler places the threads.
    /// Pin only to cores the process does not load otherwise.
    pub pin_cores: Vec<usize>,
    /// Broadcasts a shard holds, queued or part-way through its sessions,
    /// before [`Runtime::try_broadcast_frame`] refuses further ones for
    /// that shard (counted in [`RuntimeStats::rejected_commands`]).
    /// Default 64, at least 1.
    pub broadcast_backlog: usize,
    /// How long a broadcast may wait behind earlier ones, or behind a full
    /// send buffer, before it is started on the first session. One that
    /// waits longer is dropped whole on that shard and counted in
    /// [`RuntimeStats::dropped_broadcasts`]; one that has started is
    /// always finished. Default 500 ms; `Duration::MAX`: wait without
    /// limit (the backlog alone bounds what is held).
    pub broadcast_max_wait: Duration,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            shards: 1,
            engine: EngineConfig::default(),
            listen: None,
            handshake_worker: true,
            handshake_threads: 1,
            accept_backlog: 1_024,
            pin_cores: Vec::new(),
            broadcast_backlog: 64,
            broadcast_max_wait: Duration::from_millis(500),
        }
    }
}

impl RuntimeConfig {
    /// The default configuration with `n` shards.
    pub fn shards(n: usize) -> Self {
        Self {
            shards: n,
            ..Self::default()
        }
    }
}

/// Counters of a [`Runtime`], summed over its shards.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RuntimeStats {
    /// Commands the shards took from their queues.
    pub commands: u64,
    /// Poll-waker system calls made by sending threads. At most one per
    /// sleep of a shard (`wakes <= parks`); none for a send that finds its
    /// shard awake.
    pub wakes: u64,
    /// Times a shard set out to sleep in its poll (including the few times
    /// a command that arrived at that very moment called the sleep off).
    pub parks: u64,
    /// Loop passes of the shards.
    pub turns: u64,
    /// Loop passes that queued a slice of a broadcast.
    pub broadcast_slices: u64,
    /// Loop passes that ended with the kernel refusing datagrams (the
    /// socket's send buffer was full): broadcasts wait meanwhile.
    pub blocked_turns: u64,
    /// Sessions the shards hold.
    pub sessions: u64,
    /// Requests refused before fan-out (see [`Runtime::rejected_commands`]).
    pub rejected_commands: u64,
    /// Frames refused by the transport (see [`Runtime::rejected_frames`]).
    pub rejected_frames: u64,
    /// Socket errors [`Engine::service`] reported (a refused destination, a
    /// receive error); the shard carries on.
    pub service_errors: u64,
    /// Accepted connections not reported because the accept queue was full.
    pub accept_overflow: u64,
    /// Accepted connections removed because their caller was never heard
    /// from or stopped answering (see [`AdmissionLimits`]).
    pub expired_sessions: u64,
    /// Shards whose thread is pinned to a core.
    pub pinned_shards: u64,
    /// Broadcasts the shards hold now, queued or part-way through their
    /// sessions (a broadcast counts once per shard). Each shard's share
    /// never exceeds [`RuntimeConfig::broadcast_backlog`].
    pub pending_broadcasts: u64,
    /// Broadcasts dropped whole because they waited longer than
    /// [`RuntimeConfig::broadcast_max_wait`] to start, once per shard.
    pub dropped_broadcasts: u64,
    /// Payloads that the shard has to free, because more than 128 threads
    /// were inside a send to it at the same instant. With many allocators
    /// it may then wait for the thread that allocated the payload; all
    /// others are freed by the application side.
    pub unkept_payloads: u64,
}

/// Written by application threads; the shard gives back what it has
/// finished with.
#[derive(Default)]
struct Counters {
    /// Commands queued, payload bytes of queued frames and of broadcasts not
    /// yet on every session, broadcasts queued or part-way through.
    budget: Budget,
    rejected_commands: AtomicU64,
}

/// Written by the shard thread only; read by anyone.
#[derive(Default)]
struct IoCounters {
    rejected_frames: AtomicU64,
    commands: AtomicU64,
    parks: AtomicU64,
    turns: AtomicU64,
    broadcast_slices: AtomicU64,
    blocked_turns: AtomicU64,
    dropped_broadcasts: AtomicU64,
    sessions: AtomicU64,
    service_errors: AtomicU64,
    accept_overflow: AtomicU64,
    expired_sessions: AtomicU64,
    pinned: AtomicBool,
}

impl IoCounters {
    /// Single writer: a plain load and store, no locked instruction.
    #[inline]
    fn bump(counter: &AtomicU64, by: u64) {
        counter.store(counter.load(Ordering::Relaxed) + by, Ordering::Relaxed);
    }
}

/// What a shard thread and the handles to it share. The producers' words,
/// the shard's words and the sleep flag each have cache lines of their own.
struct ShardShared {
    gate: WakeGate,
    /// Tasks waiting for a place in the command queue or in the budget.
    room: Arc<TaskGate>,
    stop: AtomicBool,
    /// Sessions were given up before anybody learned their id
    /// ([`Claim`]). Next to `stop`, which the shard reads every pass.
    orphans: AtomicBool,
    counters: CachePadded<Counters>,
    io: CachePadded<IoCounters>,
}

enum Query {
    Session(u32),
    Engine,
}

/// Everything in it is plain memory, or goes back to where it came from: what
/// one side allocated the other never frees (see [`lent`]).
enum Answer {
    /// With the box that the configuration came in, only to be dropped.
    Added(Result<u32, NotAdded>, #[allow(dead_code)] Box<SessionConfig>),
    Session(Option<SessionStats>),
    Engine(EngineStats),
}

enum NotAdded {
    InUse(u32),
    WrongShard(ShardMismatch),
    /// Whoever asked has gone.
    GivenUp,
}

impl From<NotAdded> for io::Error {
    fn from(why: NotAdded) -> Self {
        match why {
            NotAdded::InUse(id) => Self::new(
                io::ErrorKind::AlreadyExists,
                format!("connection id {id} is in use"),
            ),
            NotAdded::WrongShard(mismatch) => Self::new(io::ErrorKind::InvalidInput, mismatch),
            NotAdded::GivenUp => Self::new(io::ErrorKind::Interrupted, "given up"),
        }
    }
}

/// Whether whoever asked for a session has learned its id. If the future that
/// asked is dropped before that, the session is removed again: nobody would
/// know its id, or, if the caller chose the id, nobody was told that the
/// session exists. An id names one session of a shard ([`Shard::add`]), so
/// removing by id removes this one.
#[derive(Default)]
struct Claim(AtomicU8);

impl Claim {
    const OPEN: u8 = 0;
    const MADE: u8 = 1;
    const GIVEN_UP: u8 = 2;

    /// For the asking side: `to` unless settled already. True if it changed.
    fn settle(&self, to: u8) -> bool {
        self.0
            .compare_exchange(Self::OPEN, to, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    fn state(&self) -> u8 {
        self.0.load(Ordering::SeqCst)
    }
}

/// The memory of a question that the shard also has a hand on.
struct Asking {
    asker: Asker<Answer>,
    /// For a question for a new session.
    claim: Option<Arc<Claim>>,
}

impl Asking {
    /// The shard's hand is gone.
    fn settled(&self) -> bool {
        self.asker.settled() && self.claim.as_ref().is_none_or(|c| Arc::strong_count(c) == 1)
    }
}

/// A question to a shard, as long as somebody waits for the answer.
struct Question<'a> {
    shard: &'a ShardHandle,
    /// Taken out when it is dropped.
    asking: Option<Asking>,
}

impl Question<'_> {
    fn asking(&self) -> &Asking {
        self.asking.as_ref().expect("taken only by drop")
    }

    /// Blocks for the answer; `None`: the shard stopped.
    fn wait(&self) -> Option<Answer> {
        self.asking().asker.wait(None).ok()
    }

    async fn answer(&self) -> Option<Answer> {
        self.asking().asker.answer().await
    }

    /// The answer to `AddSession` (`None`: the shard stopped).
    fn added(&self, answer: Option<Answer>) -> io::Result<u32> {
        let Some(Answer::Added(added, _)) = answer else {
            return Err(stopped());
        };
        let id = added?;
        if let Some(claim) = &self.asking().claim {
            claim.settle(Claim::MADE);
        }
        Ok(id)
    }
}

impl Drop for Question<'_> {
    fn drop(&mut self) {
        let Some(asking) = self.asking.take() else {
            return;
        };
        asking.asker.abandon();
        if asking.claim.as_ref().is_some_and(|c| c.settle(Claim::GIVEN_UP)) {
            let shared = &self.shard.shared;
            shared.orphans.store(true, Ordering::SeqCst);
            shared.gate.notify();
        }
        self.shard.settle(asking);
    }
}

enum ShardCmd {
    AddSession {
        peer: SocketAddr,
        cfg: Box<SessionConfig>,
        conn_id: Option<u32>,
        claim: Arc<Claim>,
        reply: Asked<Answer>,
    },
    SendFrame {
        conn_id: u32,
        frame_id: u32,
        priority: Priority,
        payload: SharedPayload,
        /// Memory the payload occupies, for the byte budget.
        bytes: usize,
    },
    BroadcastFrame {
        frame_id: u32,
        priority: Priority,
        payload: SharedPayload,
        /// When the application handed the frame over.
        submitted: Instant,
    },
    Query {
        what: Query,
        reply: Asked<Answer>,
    },
}

impl ShardCmd {
    /// `lent` is that of the shard the frame is for.
    fn frame(
        lent: &Lent,
        conn_id: u32,
        frame_id: u32,
        priority: Priority,
        payload: Vec<u8>,
    ) -> Self {
        Self::SendFrame {
            conn_id,
            frame_id,
            priority,
            bytes: payload.capacity(),
            payload: lent.share(payload),
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::AddSession { .. } | Self::Query { .. } => 0,
            Self::SendFrame { bytes, .. } => *bytes,
            Self::BroadcastFrame { payload, .. } => payload.len(),
        }
    }
}

struct ShardHandle {
    cmds: queue::Sender<ShardCmd>,
    shared: Arc<ShardShared>,
    /// Payloads that the shard may still be using.
    lent: Lent,
    /// The same for questions: those nobody waits for any more. For
    /// application threads only.
    unsettled: Mutex<VecDeque<Asking>>,
    broadcast_backlog: usize,
    local_addr: SocketAddr,
    tuning: SocketTuning,
    /// Returns everything the thread owned, for whoever joins it to drop:
    /// that takes locks and frees memory of application threads.
    thread: Option<JoinHandle<Shard>>,
}

impl ShardHandle {
    /// Queues a media command, or refuses it at once when the queue, the
    /// byte budget or (for a broadcast) the shard's backlog of broadcasts
    /// is full. Never blocks.
    ///
    /// A frame for one session leaves the budget when the shard takes it
    /// from the queue (the session's send window bounds it from there). A
    /// broadcast stays in the budget and in the backlog until it is on
    /// every session or dropped: the shard holds it all that time.
    fn enqueue(&self, cmd: ShardCmd) -> bool {
        let queued = self.reserve(&cmd) && self.push(cmd).is_ok();
        if !queued {
            self.shared
                .counters
                .rejected_commands
                .fetch_add(1, Ordering::Relaxed);
        }
        queued
    }

    /// Takes room for `cmd` in the queue and in the budget, if there is any.
    #[inline]
    fn reserve(&self, cmd: &ShardCmd) -> bool {
        let broadcasts =
            matches!(cmd, ShardCmd::BroadcastFrame { .. }).then_some(self.broadcast_backlog);
        self.shared.counters.budget.reserve(cmd.bytes(), broadcasts)
    }

    /// Puts a command into the queue; fails when the shard has ended.
    #[inline]
    fn push(&self, mut cmd: ShardCmd) -> io::Result<()> {
        loop {
            cmd = match self.shared.gate.send(&self.cmds, cmd) {
                Ok(true) => return Ok(()),
                Ok(false) | Err(TrySendError::Disconnected(_)) => return Err(stopped()),
                // Not expected: the reservation came with a slot.
                Err(TrySendError::Full(cmd)) => cmd,
            };
            thread::yield_now();
        }
    }

    /// Moves the command into the queue if there is room for it. `None`:
    /// there is none, and the command is still in `cmd`.
    fn offer(&self, cmd: &mut Option<ShardCmd>) -> Option<io::Result<()>> {
        if self.reserve(cmd.as_ref().expect("one command")) {
            return cmd.take().map(|cmd| self.push(cmd));
        }
        // What was queued when a shard ended is never given back.
        self.shared.room.is_closed().then(|| Err(stopped()))
    }

    /// Queues a command as soon as there is room for it.
    async fn admit(&self, cmd: ShardCmd) -> io::Result<()> {
        let mut cmd = Some(cmd);
        Admission::new(&self.shared.room, || self.offer(&mut cmd)).await
    }

    /// Queues a control command behind everything already queued. Blocks
    /// while the queue is full, in one line with the tasks that wait. Fails
    /// when the shard has stopped.
    fn control(&self, cmd: ShardCmd) -> io::Result<()> {
        let mut cmd = Some(cmd);
        match self.offer(&mut cmd) {
            Some(done) => done,
            None => block_on(Admission::new(&self.shared.room, || self.offer(&mut cmd))),
        }
    }

    /// A question, and the end of it that goes to the shard.
    fn question(&self, claim: Option<Arc<Claim>>) -> (Asked<Answer>, Question<'_>) {
        let (reply, asker) = answer();
        let asking = Some(Asking { asker, claim });
        let question = Question {
            shard: self,
            asking,
        };
        (reply, question)
    }

    fn ask_for_session(
        &self,
        peer: SocketAddr,
        cfg: SessionConfig,
        conn_id: Option<u32>,
    ) -> (ShardCmd, Question<'_>) {
        let claim = Arc::<Claim>::default();
        let (reply, question) = self.question(Some(Arc::clone(&claim)));
        let cmd = ShardCmd::AddSession {
            peer,
            cfg: Box::new(cfg),
            conn_id,
            claim,
            reply,
        };
        (cmd, question)
    }

    /// Frees the memory of a question, once the shard's hand on it is gone:
    /// now, or with one of the next questions. (Of those left behind two are
    /// looked at, so they get fewer however many tasks ask.)
    fn settle(&self, asking: Asking) {
        let asking = Some(asking).filter(|a| !a.settled());
        let mut unsettled = self.unsettled.lock().unwrap_or_else(PoisonError::into_inner);
        let mut old = [const { None }; 2];
        for old in &mut old {
            *old = unsettled.pop_front();
            if old.as_ref().is_some_and(|a| !a.settled()) {
                unsettled.extend(old.take());
            }
        }
        unsettled.extend(asking);
        // `old` is freed after the lock.
        drop(unsettled);
    }
}

/// Runs `fut` on this thread, which is parked while it waits (as the
/// standard library's channels park it). `fut` must take its waker with it
/// when it goes.
fn block_on<F: Future>(fut: F) -> F::Output {
    struct Unpark(thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let mut fut = pin!(fut);
    let unpark = Arc::new(Unpark(thread::current()));
    let waker = TaskWaker::from(Arc::clone(&unpark));
    let mut cx = Context::from_waker(&waker);
    let out = loop {
        if let task::Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            break out;
        }
        thread::park();
    };
    drop(waker);
    // The I/O thread that woke this one is about to let go of its handle.
    // The last one out frees the memory, and that is to be this thread.
    while Arc::strong_count(&unpark) != 1 {
        thread::yield_now();
    }
    out
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "wavey-rt shard stopped")
}

/// Multi-shard non-blocking `wavey-rt` Runtime.
///
/// `Runtime` is `Send + Sync`: share it between sending threads behind an
/// `Arc`.
pub struct Runtime {
    shards: Vec<ShardHandle>,
    group: Option<ShardGroup>,
    accepted: Option<Arc<Mailbox<(usize, u32)>>>,
}

impl Runtime {
    /// Spawns `n_shards` independent non-blocking I/O shards bound to
    /// `bind_addr`. With more than one shard they share that one address
    /// (`SO_REUSEPORT`, port 0 picks one free port for all of them) and
    /// every peer datagram is delivered to the shard that owns its session.
    ///
    /// One port carries at most 64 shards ([`wavey_rt_mio::MAX_SHARDS`]): a
    /// larger `n_shards` starts 64. [`shard_count`](Self::shard_count) is
    /// the number running, and shard numbers passed to the other methods
    /// wrap around it.
    pub fn bind(bind_addr: SocketAddr, n_shards: usize) -> io::Result<Self> {
        Self::bind_with(bind_addr, RuntimeConfig::shards(n_shards.min(MAX_SHARDS)))
    }

    /// [`bind`](Self::bind) with explicit [`RuntimeConfig`] options. More
    /// than 64 shards are refused here (`InvalidInput`), not capped.
    pub fn bind_with(bind_addr: SocketAddr, config: RuntimeConfig) -> io::Result<Self> {
        let n = config.shards.max(1);
        let group = if n > 1 {
            Some(ShardGroup::bind(bind_addr, n, &config.engine)?)
        } else {
            None
        };
        let worker = match &config.listen {
            Some(_) if config.handshake_worker => Some(HandshakeWorker::spawn(
                config.handshake_threads.max(1),
                1_024,
            )?),
            _ => None,
        };
        let accepted = config
            .listen
            .as_ref()
            .map(|_| Arc::new(Mailbox::new(config.accept_backlog.max(1), usize::MAX)));
        // Dropping `rt` on an error below stops the shards already running.
        let mut rt = Self {
            shards: Vec::with_capacity(n),
            group,
            accepted,
        };

        for index in 0..n {
            let (shard, mut handle) = Shard::open(
                index,
                rt.group.as_ref(),
                bind_addr,
                &config,
                worker.as_ref(),
                rt.accepted.clone(),
            )?;
            let pin = match config.pin_cores.len() {
                0 => None,
                len => Some(config.pin_cores[index % len]),
            };
            handle.thread = Some(
                thread::Builder::new()
                    .name(format!("wavey-rt-shard-{index}"))
                    .spawn(move || {
                        if let Some(core) = pin {
                            let pinned = affinity::pin_current_thread(core).unwrap_or(false);
                            shard.shared.io.pinned.store(pinned, Ordering::Relaxed);
                        }
                        shard_loop(shard)
                    })?,
            );
            rt.shards.push(handle);
        }
        Ok(rt)
    }

    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    /// The address shard `shard` is bound to (the same for every shard).
    pub fn shard_addr(&self, shard: usize) -> Option<SocketAddr> {
        self.shards.get(shard).map(|s| s.local_addr)
    }

    /// The address the runtime is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.shards[0].local_addr
    }

    /// The shard that receives the datagrams peers address to `conn_id`,
    /// that is the shard a session with this local id lives on.
    pub fn shard_of(&self, conn_id: u32) -> usize {
        self.group.as_ref().map_or(0, |g| g.shard_of(conn_id))
    }

    /// True when the kernel delivers each peer datagram to its shard
    /// (Linux); false when the shards forward among themselves, and for a
    /// single shard.
    pub fn kernel_steering(&self) -> bool {
        self.group.as_ref().is_some_and(ShardGroup::kernel_steering)
    }

    /// The socket buffer sizes and options the OS granted shard `shard`.
    pub fn socket_tuning(&self, shard: usize) -> Option<SocketTuning> {
        self.shards.get(shard).map(|s| s.tuning)
    }

    /// Adds a session to shard `shard_idx` and returns its assigned `conn_id`.
    ///
    /// Blocks until the shard has created the session; panics if the shard
    /// has stopped (see [`try_add_session`](Self::try_add_session)).
    pub fn add_session(&self, shard_idx: usize, peer: SocketAddr, cfg: SessionConfig) -> u32 {
        self.try_add_session(shard_idx, peer, cfg)
            .expect("shard stopped")
    }

    /// [`add_session`](Self::add_session) that reports a stopped shard as
    /// an error instead of panicking.
    pub fn try_add_session(
        &self,
        shard_idx: usize,
        peer: SocketAddr,
        cfg: SessionConfig,
    ) -> io::Result<u32> {
        let shard_idx = shard_idx % self.shards.len();
        self.add_on(shard_idx, peer, cfg, None)
    }

    /// Adds a session on the shard that holds the fewest sessions and
    /// returns `(shard, conn_id)`. The id comes from that shard's part of
    /// the id space, so the peer's feedback is steered to it.
    pub fn add_session_balanced(
        &self,
        peer: SocketAddr,
        cfg: SessionConfig,
    ) -> io::Result<(usize, u32)> {
        let shard = self.least_loaded();
        Ok((shard, self.add_on(shard, peer, cfg, None)?))
    }

    fn least_loaded(&self) -> usize {
        (0..self.shards.len())
            .min_by_key(|&i| self.shards[i].shared.io.sessions.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// Adds a session whose local connection id the caller chose (a static
    /// pairing), on the shard that owns that id, and returns the shard.
    /// With several shards the owner is [`shard_of(conn_id)`](Self::shard_of):
    /// no other shard would ever see the peer's datagrams.
    ///
    /// An id names one session: one that is in use is refused
    /// (`AlreadyExists`) and its session stays as it is.
    pub fn add_session_with_id(
        &self,
        conn_id: u32,
        peer: SocketAddr,
        cfg: SessionConfig,
    ) -> io::Result<usize> {
        let shard = self.shard_of(conn_id);
        self.add_on(shard, peer, cfg, Some(conn_id))?;
        Ok(shard)
    }

    fn add_on(
        &self,
        shard: usize,
        peer: SocketAddr,
        cfg: SessionConfig,
        conn_id: Option<u32>,
    ) -> io::Result<u32> {
        let (cmd, question) = self.shards[shard].ask_for_session(peer, cfg, conn_id);
        self.shards[shard].control(cmd)?;
        question.added(question.wait())
    }

    async fn add_on_async(
        &self,
        shard: usize,
        peer: SocketAddr,
        cfg: SessionConfig,
        conn_id: Option<u32>,
    ) -> io::Result<u32> {
        let (cmd, question) = self.shards[shard].ask_for_session(peer, cfg, conn_id);
        self.shards[shard].admit(cmd).await?;
        question.added(question.answer().await)
    }

    /// [`try_add_session`](Self::try_add_session) for a task to await.
    /// Dropped before it is ready, no session is left behind: one the shard
    /// had already created is removed again.
    pub async fn add_session_async(
        &self,
        shard_idx: usize,
        peer: SocketAddr,
        cfg: SessionConfig,
    ) -> io::Result<u32> {
        let shard_idx = shard_idx % self.shards.len();
        self.add_on_async(shard_idx, peer, cfg, None).await
    }

    /// [`add_session_balanced`](Self::add_session_balanced) for a task to
    /// await; dropped early, as [`add_session_async`](Self::add_session_async).
    pub async fn add_session_balanced_async(
        &self,
        peer: SocketAddr,
        cfg: SessionConfig,
    ) -> io::Result<(usize, u32)> {
        let shard = self.least_loaded();
        Ok((shard, self.add_on_async(shard, peer, cfg, None).await?))
    }

    /// [`add_session_with_id`](Self::add_session_with_id) for a task to
    /// await; dropped early, as [`add_session_async`](Self::add_session_async).
    /// After a timeout the same id can be asked for again at once: what the
    /// dropped future may have left is removed first.
    pub async fn add_session_with_id_async(
        &self,
        conn_id: u32,
        peer: SocketAddr,
        cfg: SessionConfig,
    ) -> io::Result<usize> {
        let shard = self.shard_of(conn_id);
        self.add_on_async(shard, peer, cfg, Some(conn_id)).await?;
        Ok(shard)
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
    ///
    /// Never blocks and copies nothing: the `Vec` goes to the shard, whose
    /// session sends from it in place. A later send to the same shard frees
    /// it, [`free_sent_payloads`](Self::free_sent_payloads) or the end of
    /// the runtime.
    pub fn try_send_frame(
        &self,
        shard_idx: usize,
        conn_id: u32,
        frame_id: u32,
        priority: Priority,
        payload: Vec<u8>,
    ) -> bool {
        let shard = &self.shards[shard_idx % self.shards.len()];
        shard.enqueue(ShardCmd::frame(
            &shard.lent,
            conn_id,
            frame_id,
            priority,
            payload,
        ))
    }

    /// Hands a frame to its shard, waiting while the shard's queue or byte
    /// budget is full. **`Ok` means that the shard has the frame, not that
    /// the session sends it**: as with [`try_send_frame`](Self::try_send_frame)
    /// a session whose send window is full, or that is gone, drops the frame,
    /// counted in [`rejected_frames`](Self::rejected_frames).
    ///
    /// So this is not back-pressure from the network. The shard empties its
    /// queue whatever the sessions do, and a producer that only awaits this
    /// method can outrun a session by any amount. It must pace itself, as a
    /// live source does by nature; [`Sender::send_frame_async`] does wait
    /// for its session.
    ///
    /// With room it completes on the first poll, at the cost of
    /// `try_send_frame`. Dropped before it is ready, the frame has not been
    /// submitted. An error means that the shard has stopped, or that the
    /// frame is larger than the whole budget (`InvalidInput`) and could
    /// never be sent.
    ///
    /// There is no such twin for broadcasts: one that a shard has no room
    /// for is late already, and [`try_broadcast_frame`](Self::try_broadcast_frame)
    /// says so without waiting.
    pub async fn send_frame_async(
        &self,
        shard_idx: usize,
        conn_id: u32,
        frame_id: u32,
        priority: Priority,
        payload: Vec<u8>,
    ) -> io::Result<()> {
        if payload.capacity() > MAX_QUEUED_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "frame larger than the shard's command budget",
            ));
        }
        let shard = &self.shards[shard_idx % self.shards.len()];
        let lent = &shard.lent;
        shard
            .admit(ShardCmd::frame(lent, conn_id, frame_id, priority, payload))
            .await
    }

    /// Broadcast to all shards. Use try_broadcast_frame to check admission,
    /// and for how long `payload` stays shared.
    pub fn broadcast_frame(&self, frame_id: u32, priority: Priority, payload: Arc<[u8]>) {
        self.try_broadcast_frame(frame_id, priority, payload);
    }

    /// Share a payload across shards. Returns the number of accepting shards.
    ///
    /// Every session that exists on a shard when the shard takes the
    /// broadcast from its queue sends the frame, from the one shared
    /// buffer; frames reach each session in the order they were submitted.
    ///
    /// A shard refuses the broadcast (and counts it in
    /// [`rejected_commands`](Self::rejected_commands)) when its command
    /// queue is full, when it already holds
    /// [`RuntimeConfig::broadcast_backlog`] broadcasts that have not
    /// reached all of its sessions, or when their bytes fill the 32 MiB
    /// budget: the fan-out is behind, and the caller is told now rather
    /// than the viewers later. An accepted broadcast can still be dropped
    /// by a shard that could not start it in time
    /// ([`RuntimeConfig::broadcast_max_wait`],
    /// [`RuntimeStats::dropped_broadcasts`]).
    ///
    /// The runtime holds on to `payload` for longer than it needs it: until
    /// a later send to each shard. To use the buffer again when all have
    /// finished with it (`Arc::get_mut`, or a strong count of 1), call
    /// [`free_sent_payloads`](Self::free_sent_payloads) before looking.
    pub fn try_broadcast_frame(
        &self,
        frame_id: u32,
        priority: Priority,
        payload: Arc<[u8]>,
    ) -> usize {
        let submitted = Instant::now();
        self.shards
            .iter()
            .filter(|s| {
                s.enqueue(ShardCmd::BroadcastFrame {
                    frame_id,
                    priority,
                    payload: s.lent.share_arc(Arc::clone(&payload)),
                    submitted,
                })
            })
            .count()
    }

    /// Lets go of all payloads that the shards have finished with, and
    /// returns how many handles that were (a broadcast has one per shard).
    ///
    /// A send does this for two or a few of them, so an application that
    /// goes on sending has no need of it. One that pauses can free with it
    /// what was still under way at its last send. Never blocks; it looks at
    /// every payload under way, so it is not for every send.
    pub fn free_sent_payloads(&self) -> usize {
        self.shards.iter().map(|s| s.lent.collect()).sum()
    }

    /// The next connection a listening runtime accepted, as
    /// `(shard, conn_id)`, if one is waiting (see [`RuntimeConfig::listen`]).
    pub fn try_accept(&self) -> Option<(usize, u32)> {
        self.accepted.as_ref()?.try_pop()
    }

    /// Waits up to `timeout` for a listening runtime to accept a connection.
    pub fn accept_timeout(&self, timeout: Duration) -> Option<(usize, u32)> {
        self.accepted.as_ref()?.pop_wait(Some(timeout)).ok()
    }

    /// The next connection a listening runtime accepts, as
    /// `(shard, conn_id)`, for a task to await. `None` at once when the
    /// runtime does not listen ([`RuntimeConfig::listen`]). Cancel-safe: a
    /// connection leaves the queue only when the future returns it.
    pub async fn accept_async(&self) -> Option<(usize, u32)> {
        self.accepted.as_ref()?.pop().await
    }

    /// Requests refused before fan-out, counted once per affected shard.
    pub fn rejected_commands(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.shared.counters.rejected_commands.load(Ordering::Relaxed))
            .sum()
    }

    /// Frames refused by the transport, counted once per affected session.
    pub fn rejected_frames(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.shared.io.rejected_frames.load(Ordering::Relaxed))
            .sum()
    }

    /// Counters of the runtime, read without disturbing the shards.
    pub fn stats(&self) -> RuntimeStats {
        let mut out = RuntimeStats::default();
        for s in &self.shards {
            let io = &s.shared.io;
            out.commands += io.commands.load(Ordering::Relaxed);
            out.wakes += s.shared.gate.wakes();
            out.parks += io.parks.load(Ordering::Relaxed);
            out.turns += io.turns.load(Ordering::Relaxed);
            out.broadcast_slices += io.broadcast_slices.load(Ordering::Relaxed);
            out.blocked_turns += io.blocked_turns.load(Ordering::Relaxed);
            out.dropped_broadcasts += io.dropped_broadcasts.load(Ordering::Relaxed);
            out.pending_broadcasts +=
                s.shared.counters.budget.broadcasts() as u64;
            out.sessions += io.sessions.load(Ordering::Relaxed);
            out.rejected_frames += io.rejected_frames.load(Ordering::Relaxed);
            out.service_errors += io.service_errors.load(Ordering::Relaxed);
            out.accept_overflow += io.accept_overflow.load(Ordering::Relaxed);
            out.expired_sessions += io.expired_sessions.load(Ordering::Relaxed);
            out.pinned_shards += u64::from(io.pinned.load(Ordering::Relaxed));
            out.rejected_commands += s.shared.counters.rejected_commands.load(Ordering::Relaxed);
            out.unkept_payloads += s.lent.unkept();
        }
        out
    }

    /// Transport statistics of one session, as its shard sees them now.
    /// Waits for the shard to answer (behind the commands already queued).
    pub fn session_stats(&self, shard_idx: usize, conn_id: u32) -> Option<SessionStats> {
        match self.query(shard_idx, Query::Session(conn_id))? {
            Answer::Session(stats) => stats,
            _ => None,
        }
    }

    /// [`session_stats`](Self::session_stats) for a task to await.
    pub async fn session_stats_async(
        &self,
        shard_idx: usize,
        conn_id: u32,
    ) -> Option<SessionStats> {
        match self
            .query_async(shard_idx, Query::Session(conn_id))
            .await?
        {
            Answer::Session(stats) => stats,
            _ => None,
        }
    }

    /// I/O counters of one shard's engine (system calls, GSO, handshakes,
    /// datagrams forwarded between shards). Waits for the shard to answer.
    pub fn engine_stats(&self, shard_idx: usize) -> Option<EngineStats> {
        match self.query(shard_idx, Query::Engine)? {
            Answer::Engine(stats) => Some(stats),
            _ => None,
        }
    }

    /// [`engine_stats`](Self::engine_stats) for a task to await.
    pub async fn engine_stats_async(&self, shard_idx: usize) -> Option<EngineStats> {
        match self.query_async(shard_idx, Query::Engine).await? {
            Answer::Engine(stats) => Some(stats),
            _ => None,
        }
    }

    fn query(&self, shard_idx: usize, what: Query) -> Option<Answer> {
        let shard = self.shards.get(shard_idx)?;
        let (reply, question) = shard.question(None);
        shard.control(ShardCmd::Query { what, reply }).ok()?;
        question.wait()
    }

    async fn query_async(&self, shard_idx: usize, what: Query) -> Option<Answer> {
        let shard = self.shards.get(shard_idx)?;
        let (reply, question) = shard.question(None);
        shard.admit(ShardCmd::Query { what, reply }).await.ok()?;
        question.answer().await
    }

    /// Stop all shards and join their threads.
    pub fn shutdown(self) {
        drop(self);
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        for s in &self.shards {
            s.shared.stop.store(true, Ordering::SeqCst);
            s.shared.gate.wake_now();
        }
        for s in &mut self.shards {
            if let Some(h) = s.thread.take() {
                let _ = h.join();
            }
        }
        if let Some(q) = &self.accepted {
            q.close();
        }
    }
}

/// A broadcast that is part-way through a shard's sessions.
struct Broadcast {
    /// Order of arrival on this shard (see `Shard::given`).
    seq: u64,
    frame_id: u32,
    priority: Priority,
    /// This shard's own handle to the frame: the sessions' reference
    /// counting stays on this thread.
    payload: SharedPayload,
    /// Next position in `Shard::sessions` to queue the frame on.
    cursor: usize,
    /// Sessions that existed when the broadcast was taken from the queue.
    end: usize,
    /// Payload bytes held in the command budget until this is done.
    bytes: usize,
    /// When the application submitted it.
    submitted: Instant,
}

/// What one pass may still do for the broadcasts in progress.
struct Slice {
    now: Instant,
    /// Datagrams' worth of frames left to queue.
    budget: usize,
    /// Sessions left to look at.
    scan: usize,
    /// Frames the sessions refused in this pass.
    rejected: u64,
}

impl Slice {
    #[inline]
    fn spent(&self) -> bool {
        self.budget == 0 || self.scan == 0
    }
}

/// Everything one shard thread owns.
struct Shard {
    index: usize,
    poll: Poll,
    /// For sleeps that datagrams do not end; the waker is in here then.
    quiet: Option<Gate>,
    waiter: Waiter,
    /// The time that the timeout of the last [`turn`](Self::turn) counts
    /// from.
    asked_at: Instant,
    engine: Engine,
    cmds: queue::Receiver<ShardCmd>,
    /// A command taken by the look at the queue that precedes a sleep.
    stash: Option<ShardCmd>,
    shared: Arc<ShardShared>,
    /// Local connection ids in the order the sessions were created; the
    /// place of one that is gone (0) is given to the next.
    sessions: Vec<u32>,
    vacant: Vec<u32>,
    /// Position of each id in `sessions`; read only while a broadcast is
    /// in progress.
    positions: HashMap<u32, u32>,
    /// By position in `sessions`: the `seq` of the first broadcast the
    /// session was not given ahead of the cursors. A command for one
    /// session that arrives while broadcasts are in progress has them
    /// queued on that session first (`catch_up`); the cursors step over
    /// it when they get there, in one comparison.
    given: Vec<u64>,
    /// `seq` of the next broadcast.
    next_seq: u64,
    /// Broadcasts in progress, oldest first. Their cursors never increase
    /// from front to back, so those that have not started (cursor 0) are
    /// at the back and those that are done are at the front.
    broadcasts: VecDeque<Broadcast>,
    /// See [`RuntimeConfig::broadcast_max_wait`].
    broadcast_max_wait: Duration,
    accepted: Option<Arc<Mailbox<(usize, u32)>>>,
    /// Accepted connections not yet in the application's queue.
    unreported: VecDeque<u32>,
    /// Places made in the command queue and broadcasts retired that waiting
    /// tasks have yet to hear of.
    places: usize,
    /// Answers whose asker was inside the lock when they were ready.
    unanswered: Vec<(Asked<Answer>, Answer)>,
    /// New sessions whose id is on its way to whoever asked (see [`Claim`]).
    unclaimed: VecDeque<(u32, Arc<Claim>)>,
    /// Test seam: answers for the next calls of `send_blocked`, in place
    /// of the engine's (a loopback socket never refuses a datagram).
    #[cfg(test)]
    blocked_script: VecDeque<bool>,
    /// Test log: `(frame id, position)` of every broadcast frame queued
    /// on a session, in the order it happened.
    #[cfg(test)]
    queued_log: Vec<(u32, u32)>,
    /// Last, so dropped last: the tasks that wait hear of the shard's end
    /// when its end of the command queue has gone, however the thread ends.
    _closing: CloseGate,
}

/// The loop of a shard thread: a pass ([`Shard::turn`]), then a sleep
/// ([`Shard::wait`], the only place that blocks). These two calls are all
/// there is to the loop: an engine with its own wait (io_uring) replaces
/// `service` in `turn` and the poll in `wait`. What the thread owned is for
/// the thread that joins it to drop, once the engine's I/O has ended here: a
/// ring can be closed in order only by its own thread.
fn shard_loop(mut shard: Shard) -> Shard {
    while !shard.shared.stop.load(Ordering::Acquire) {
        let timeout = shard.turn();
        shard.wait(timeout);
    }
    let _ = shard.engine.shutdown();
    shard
}

impl Shard {
    /// Binds the engine of shard `index` and builds the shard around it,
    /// with the handle the application side keeps (its thread not started).
    fn open(
        index: usize,
        group: Option<&ShardGroup>,
        bind_addr: SocketAddr,
        config: &RuntimeConfig,
        worker: Option<&HandshakeWorker>,
        accepted: Option<Arc<Mailbox<(usize, u32)>>>,
    ) -> io::Result<(Self, ShardHandle)> {
        let poll = Poll::new()?;
        let quiet = Gate::new(&poll, WAKE_TOKEN, &config.engine)?;
        let waker_at = quiet.as_ref().map_or(poll.registry(), Gate::registry);
        let waker = Arc::new(Waker::new(waker_at, WAKE_TOKEN)?);
        let mut engine = match group {
            Some(g) => g.engine(index, poll.registry(), SOCK_TOKEN, Arc::clone(&waker))?,
            None => Engine::bind_with(poll.registry(), SOCK_TOKEN, bind_addr, &config.engine)?,
        };
        if let Some(template) = &config.listen {
            engine.set_listen_config(template.clone());
        }
        if let Some(worker) = worker {
            engine.set_handshake_worker(worker, Arc::clone(&waker));
        }
        let local_addr = engine.local_addr();
        let tuning = engine.socket_tuning();
        check_socket_tuning("runtime shard", &tuning);

        let (cmds, rx) = queue::bounded(MAX_COMMANDS);
        let shared = Arc::new(ShardShared {
            gate: WakeGate::new(waker),
            room: Arc::new(TaskGate::new()),
            stop: AtomicBool::new(false),
            orphans: AtomicBool::new(false),
            counters: CachePadded(Counters::default()),
            io: CachePadded(IoCounters::default()),
        });
        let shard = Self {
            index,
            waiter: Waiter::for_poll(&poll, 256),
            asked_at: Instant::now(),
            poll,
            quiet,
            engine,
            cmds: rx,
            stash: None,
            shared: Arc::clone(&shared),
            sessions: Vec::new(),
            vacant: Vec::new(),
            positions: HashMap::new(),
            given: Vec::new(),
            next_seq: 0,
            broadcasts: VecDeque::new(),
            broadcast_max_wait: config.broadcast_max_wait,
            accepted,
            unreported: VecDeque::new(),
            places: 0,
            unanswered: Vec::new(),
            unclaimed: VecDeque::new(),
            #[cfg(test)]
            blocked_script: VecDeque::new(),
            #[cfg(test)]
            queued_log: Vec::new(),
            _closing: CloseGate(Arc::clone(&shared.room)),
        };
        let handle = ShardHandle {
            cmds,
            shared,
            lent: Lent::default(),
            unsettled: Mutex::default(),
            broadcast_backlog: config.broadcast_backlog.clamp(1, MAX_BROADCASTS),
            local_addr,
            tuning,
            thread: None,
        };
        Ok((shard, handle))
    }

    /// True while the kernel refuses the engine's datagrams.
    #[inline]
    fn send_blocked(&mut self) -> bool {
        #[cfg(test)]
        if let Some(scripted) = self.blocked_script.pop_front() {
            return scripted;
        }
        self.engine.send_blocked()
    }

    /// One pass: take a bounded batch of commands, queue a bounded slice of
    /// the broadcasts in progress, let the engine receive, run timers and
    /// send. Returns how long the shard may sleep: zero when there is work
    /// to come straight back to, otherwise until the engine's next deadline
    /// (`None`: until a datagram or a command).
    fn turn(&mut self) -> Option<Duration> {
        let mut more = self.run_commands();
        let now = Instant::now();
        // While the kernel refuses datagrams (send buffer full) nothing
        // more is queued behind them; broadcasts that have waited too long
        // to start are dropped either way.
        let held = self.send_blocked();
        self.drop_stale_broadcasts(now);
        if !held {
            self.run_broadcast_slice(now);
        }
        self.places = self.shared.room.made_room(self.places);
        self.remove_orphans();
        if self.engine.service(now).is_err() {
            IoCounters::bump(&self.shared.io.service_errors, 1);
        }
        // Reverse traffic still needs ACKs. Retire it before asking for a
        // deadline so an unread packet cannot keep the shard awake.
        while self.engine.drain_ready(now, 64, usize::MAX, |_, _, _| ()) != 0 {}
        more |= self.report_accepted();
        IoCounters::bump(&self.shared.io.turns, 1);
        // The socket's state is read again here, after `service`: a pass
        // that began blocked may have flushed what was held back, and the
        // broadcasts that waited behind it must not wait for a timer; a
        // pass that ended blocked sleeps until the socket is writable (the
        // engine asked the poller for that) or its retry deadline.
        more |= !self.broadcasts.is_empty();
        let blocked = self.send_blocked();
        if blocked {
            IoCounters::bump(&self.shared.io.blocked_turns, 1);
        }
        if more && !blocked {
            return Some(Duration::ZERO);
        }
        let now = Instant::now();
        self.asked_at = now;
        let mut wait = self.engine.next_timeout(now);
        if self.places != 0 || !self.unanswered.is_empty() {
            // A task held a lock for longer than a few spins.
            wait = Some(wait.map_or(BUSY_RETRY, |w| w.min(BUSY_RETRY)));
        }
        // Blocked with broadcasts waiting: be back when the first of them
        // has waited long enough to be dropped, so the application's next
        // frame finds room in the backlog.
        match self.next_broadcast_expiry(now) {
            Some(expiry) => Some(wait.map_or(expiry, |w| w.min(expiry))),
            None => wait,
        }
    }

    /// Ends a pass. With a zero `timeout` there is work to come straight
    /// back to: no system call here, the engine reads its socket on the
    /// next pass as it sends. Otherwise the shard sleeps until a datagram,
    /// a wake-up or `timeout` (`None`: no limit) and tells the engine what
    /// the poller saw. (With [`EngineConfig::feedback_wait_us`] datagrams may
    /// have to wait: then it sleeps where only wake-ups are seen, for that
    /// time at most.) Before it sleeps the wake gate is armed and the
    /// command queue looked at once more (see `wake`): a command found
    /// there is kept for the next pass and the sleep is called off.
    fn wait(&mut self, timeout: Option<Duration>) {
        if timeout != Some(Duration::ZERO) {
            self.shared.gate.arm();
            IoCounters::bump(&self.shared.io.parks, 1);
            if self.stash.is_none() {
                self.stash = self.cmds.try_recv();
            }
            if self.stash.is_none() && !self.shared.orphans.load(Ordering::SeqCst) {
                if let Some(quiet) = self.quiet.as_mut() {
                    if let Ok(true) = self.engine.sleep_quiet(quiet, timeout) {
                        self.shared.gate.disarm();
                        return;
                    }
                }
                let from = self.asked_at;
                let until = timeout.and_then(|t| from.checked_add(t));
                let _ = self.waiter.wait_until(&mut self.poll, from, until);
                self.shared.gate.disarm();
                self.engine.observe(&self.waiter);
                return;
            }
            self.shared.gate.disarm();
        }
        // Not polling: readiness is not known, so let the engine look.
        self.engine.note_readable();
    }

    /// Takes up to `COMMANDS_PER_TURN` commands. True when the batch was
    /// full, so more may be waiting.
    fn run_commands(&mut self) -> bool {
        self.answer_again();
        let mut taken = 0;
        while taken < COMMANDS_PER_TURN {
            let Some(cmd) = self.stash.take().or_else(|| self.cmds.try_recv()) else {
                break;
            };
            taken += 1;
            // A broadcast keeps the reservation of its bytes until it is done.
            self.shared.counters.budget.taken(match cmd {
                ShardCmd::BroadcastFrame { .. } => 0,
                _ => cmd.bytes(),
            });
            self.run(cmd);
        }
        if taken != 0 {
            IoCounters::bump(&self.shared.io.commands, taken as u64);
            self.places += taken;
        }
        taken == COMMANDS_PER_TURN
    }

    fn run(&mut self, cmd: ShardCmd) {
        let now = Instant::now();
        match cmd {
            ShardCmd::AddSession {
                peer,
                cfg,
                conn_id,
                claim,
                reply,
            } => {
                let added = self.add(peer, &cfg, conn_id, claim);
                self.answer(reply, Answer::Added(added, cfg));
            }
            ShardCmd::SendFrame {
                conn_id,
                frame_id,
                priority,
                payload,
                bytes: _,
            } => {
                if !self.broadcasts.is_empty() {
                    self.catch_up(conn_id, now);
                }
                let queued = if payload.len() >= SHARE_MIN_BYTES {
                    // The application's own buffer: no copy here either.
                    self.engine
                        .send_frame_shared(now, conn_id, frame_id, priority, &payload)
                } else {
                    self.engine
                        .send_frame(now, conn_id, frame_id, priority, payload.as_slice())
                };
                if queued.is_none() {
                    IoCounters::bump(&self.shared.io.rejected_frames, 1);
                }
            }
            ShardCmd::BroadcastFrame {
                frame_id,
                priority,
                payload,
                submitted,
            } => {
                let bytes = payload.len();
                if self.positions.is_empty() {
                    self.shared.counters.budget.retire(bytes);
                } else {
                    self.broadcasts.push_back(Broadcast {
                        seq: self.next_seq,
                        frame_id,
                        priority,
                        payload,
                        cursor: 0,
                        end: self.sessions.len(),
                        bytes,
                        submitted,
                    });
                    self.next_seq += 1;
                }
            }
            ShardCmd::Query { what, reply } => {
                let value = match what {
                    Query::Session(conn_id) => Answer::Session(self.engine.stats(conn_id)),
                    Query::Engine => Answer::Engine(self.engine.io_stats()),
                };
                self.answer(reply, value);
            }
        }
    }

    fn answer(&mut self, mut asked: Asked<Answer>, value: Answer) {
        if let Err(value) = asked.answer(value) {
            self.unanswered.push((asked, value));
        }
    }

    /// Answers those whose asker was inside the lock the last time.
    fn answer_again(&mut self) {
        for (asked, value) in std::mem::take(&mut self.unanswered) {
            self.answer(asked, value);
        }
    }

    /// Creates a session. An id the caller chose must be free: to the engine
    /// a second session with the same id is one that no frame and no
    /// broadcast reaches, and removing "the session with this id" could
    /// remove the wrong one.
    fn add(
        &mut self,
        peer: SocketAddr,
        cfg: &SessionConfig,
        conn_id: Option<u32>,
        claim: Arc<Claim>,
    ) -> Result<u32, NotAdded> {
        if conn_id.is_some() {
            // A retry after a timeout: the session made for the future that
            // was dropped has this id and goes first.
            self.remove_orphans();
        }
        // Only after that, which clears the flag: this request is not on the
        // list yet. Given up before this look, it is refused here; given up
        // later, the flag is set again and stays until the session is listed.
        if claim.state() == Claim::GIVEN_UP {
            return Err(NotAdded::GivenUp);
        }
        if let Some(id) = conn_id.filter(|&id| self.engine.latency_us(id).is_some()) {
            return Err(NotAdded::InUse(id));
        }
        let conn_id = self
            .engine
            .try_add_session(peer, cfg.clone(), conn_id)
            .map_err(NotAdded::WrongShard)?;
        self.adopt(conn_id);
        // Forgets those that have been claimed: two looks for each new one,
        // so the list is as long as there are sessions on their way.
        for _ in 0..2 {
            match self.unclaimed.pop_front() {
                Some(old) if old.1.state() != Claim::MADE => self.unclaimed.push_back(old),
                _ => {}
            }
        }
        self.unclaimed.push_back((conn_id, claim));
        Ok(conn_id)
    }

    /// Removes the sessions that were created for a future dropped before
    /// it could return their ids.
    #[inline]
    fn remove_orphans(&mut self) {
        if self.shared.orphans.load(Ordering::Acquire) {
            self.remove_orphans_now();
        }
    }

    #[cold]
    fn remove_orphans_now(&mut self) {
        // Cleared first: one given up after the look at it sets it again.
        self.shared.orphans.swap(false, Ordering::SeqCst);
        for _ in 0..self.unclaimed.len() {
            let Some((conn_id, claim)) = self.unclaimed.pop_front() else {
                return;
            };
            match claim.state() {
                Claim::GIVEN_UP => {}
                Claim::MADE => continue,
                _ => {
                    self.unclaimed.push_back((conn_id, claim));
                    continue;
                }
            }
            self.engine.remove_session(conn_id);
            self.leave(conn_id);
        }
    }

    /// A session joins the broadcast set.
    fn adopt(&mut self, conn_id: u32) {
        if let Some(pos) = self.vacant.pop() {
            self.positions.insert(conn_id, pos);
            self.sessions[pos as usize] = conn_id;
            // Like any new session: not for the broadcasts in progress,
            // which were taken before.
            self.given[pos as usize] = self.next_seq;
        } else {
            self.positions.insert(conn_id, self.sessions.len() as u32);
            self.sessions.push(conn_id);
            self.given.push(0);
        }
        self.count_sessions();
    }

    /// A session that is gone leaves the broadcast set; false if it was not
    /// in it. The cursors of broadcasts in progress step over its place, as
    /// over a session that has every frame already, until `adopt` gives it
    /// to another.
    fn leave(&mut self, conn_id: u32) -> bool {
        let Some(pos) = self.positions.remove(&conn_id) else {
            return false;
        };
        self.sessions[pos as usize] = 0;
        self.given[pos as usize] = u64::MAX;
        self.vacant.push(pos);
        self.count_sessions();
        true
    }

    /// The engine has removed an accepted session by itself.
    fn forget(&mut self, conn_id: u32) {
        if self.leave(conn_id) {
            self.unreported.retain(|&cid| cid != conn_id);
            IoCounters::bump(&self.shared.io.expired_sessions, 1);
        }
    }

    fn count_sessions(&self) {
        let live = self.positions.len() as u64;
        self.shared.io.sessions.store(live, Ordering::Relaxed);
    }

    /// Queues the broadcasts in progress on `conn_id` ahead of their
    /// cursors, so a frame submitted after them is sent after them.
    fn catch_up(&mut self, conn_id: u32, now: Instant) {
        let Some(&pos) = self.positions.get(&conn_id) else {
            return;
        };
        let pos = pos as usize;
        let given = self.given[pos];
        let mut rejected = 0u64;
        for b in &self.broadcasts {
            if pos < b.cursor || pos >= b.end || b.seq < given {
                continue;
            }
            #[cfg(test)]
            self.queued_log.push((b.frame_id, pos as u32));
            if self
                .engine
                .send_frame_shared(now, conn_id, b.frame_id, b.priority, &b.payload)
                .is_none()
            {
                rejected += 1;
            }
        }
        // Everything in progress is on this session now.
        self.given[pos] = self.next_seq;
        if rejected != 0 {
            IoCounters::bump(&self.shared.io.rejected_frames, rejected);
        }
    }

    /// Queues the broadcasts in progress on their next sessions: about
    /// `BROADCAST_SLICE` datagrams' worth over all of them, looking at no
    /// more than `BROADCAST_SCAN` sessions. True while sessions remain.
    ///
    /// Every broadcast in progress advances, not only the oldest. A later
    /// one follows the one ahead of it: it is queued on the sessions that
    /// one has passed and never overtakes it, so each session gets the
    /// frames in the order they were submitted. A small frame submitted
    /// behind a large one therefore reaches the first sessions while the
    /// large one is still on its way to the last. The followers get the
    /// first half of the slice; the oldest broadcast gets the other half
    /// and whatever the followers leave, then the followers get what is
    /// left again, on the sessions the oldest has just passed.
    fn run_broadcast_slice(&mut self, now: Instant) -> bool {
        if self.broadcasts.is_empty() {
            return false;
        }
        let mut slice = Slice {
            now,
            budget: BROADCAST_SLICE,
            scan: BROADCAST_SCAN,
            rejected: 0,
        };
        if self.broadcasts.len() > 1 {
            slice.budget = BROADCAST_SLICE / 2;
            self.advance_followers(&mut slice);
            slice.budget += BROADCAST_SLICE - BROADCAST_SLICE / 2;
        }
        self.advance(0, usize::MAX, &mut slice);
        self.advance_followers(&mut slice);
        // A broadcast can only finish once those ahead of it have.
        while let Some(b) = self.broadcasts.front() {
            if b.cursor < b.end {
                break;
            }
            self.shared.counters.budget.retire(b.bytes);
            self.places += 1;
            self.broadcasts.pop_front();
        }
        if slice.rejected != 0 {
            IoCounters::bump(&self.shared.io.rejected_frames, slice.rejected);
        }
        IoCounters::bump(&self.shared.io.broadcast_slices, 1);
        !self.broadcasts.is_empty()
    }

    /// Drops the broadcasts that have waited longer than
    /// `broadcast_max_wait` without being started on a session by their
    /// cursor: the shard is that far behind (earlier broadcasts, or a send
    /// buffer that stays full), and sending them now would deliver stale
    /// frames and delay every later one. They are dropped whole, so all
    /// sessions miss the same frames. (A session that was given one ahead
    /// of the cursor, in front of a frame of its own, keeps it.)
    fn drop_stale_broadcasts(&mut self, now: Instant) {
        // Those that wait are at the back.
        if self.broadcasts.back().is_none_or(|b| b.cursor != 0) {
            return;
        }
        let max_wait = self.broadcast_max_wait;
        let counters = &self.shared.counters;
        let mut dropped = 0u64;
        self.broadcasts.retain(|b| {
            if b.cursor != 0 || now.saturating_duration_since(b.submitted) <= max_wait {
                return true;
            }
            counters.budget.retire(b.bytes);
            dropped += 1;
            false
        });
        if dropped != 0 {
            self.places += dropped as usize;
            IoCounters::bump(&self.shared.io.dropped_broadcasts, dropped);
        }
    }

    /// How long until the first waiting broadcast may be dropped.
    fn next_broadcast_expiry(&self, now: Instant) -> Option<Duration> {
        if self.broadcast_max_wait == Duration::MAX {
            return None;
        }
        let waiting = self.broadcasts.iter().find(|b| b.cursor == 0)?;
        let waited = now.saturating_duration_since(waiting.submitted);
        // A little past the limit, so the pass that follows drops it.
        let left = self.broadcast_max_wait.saturating_sub(waited);
        Some(left.saturating_add(Duration::from_micros(50)))
    }

    /// Advances every broadcast behind the oldest as far as the one ahead
    /// of it has got, oldest first, while the slice lasts.
    fn advance_followers(&mut self, slice: &mut Slice) {
        for i in 1..self.broadcasts.len() {
            if slice.spent() {
                return;
            }
            let limit = self.broadcasts[i - 1].cursor;
            self.advance(i, limit, slice);
        }
    }

    /// Queues broadcast `i` on its next sessions, up to position `limit`
    /// and while the slice lasts.
    fn advance(&mut self, i: usize, limit: usize, slice: &mut Slice) {
        let b = &mut self.broadcasts[i];
        let stop = b.end.min(limit);
        while b.cursor < stop && !slice.spent() {
            let pos = b.cursor;
            b.cursor += 1;
            slice.scan -= 1;
            if self.given[pos] > b.seq {
                // `catch_up` queued it on this session already.
                continue;
            }
            #[cfg(test)]
            self.queued_log.push((b.frame_id, pos as u32));
            let cid = self.sessions[pos];
            let cost = match self
                .engine
                .send_frame_shared(slice.now, cid, b.frame_id, b.priority, &b.payload)
            {
                Some(fragments) => fragments.max(1),
                None => {
                    slice.rejected += 1;
                    1
                }
            };
            slice.budget = slice.budget.saturating_sub(cost);
        }
    }

    /// Adds connections the engine accepted to the broadcast set and hands
    /// them to the application's queue without blocking. True when the
    /// queue's lock was busy and a connection is still to be handed over.
    fn report_accepted(&mut self) -> bool {
        while let Some(cid) = self.engine.pop_expired() {
            self.forget(cid);
        }
        while let Some(cid) = self.engine.pop_accepted() {
            self.adopt(cid);
            if self.accepted.is_some() {
                self.unreported.push_back(cid);
            }
        }
        let Some(queue) = &self.accepted else {
            return false;
        };
        while let Some(&cid) = self.unreported.front() {
            match queue.push_or_refuse((self.index, cid)) {
                Ok(()) => {}
                Err(Refused::Full(_)) => IoCounters::bump(&self.shared.io.accept_overflow, 1),
                Err(Refused::Busy(_)) => return true,
            }
            self.unreported.pop_front();
        }
        false
    }
}

/// What the tests of this crate poll futures with.
#[cfg(test)]
mod test_tasks {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    /// Counts its wake-ups.
    #[derive(Default)]
    pub(crate) struct Woken(AtomicU64);

    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Woken {
        pub(crate) fn new() -> Arc<Self> {
            Arc::default()
        }

        pub(crate) fn count(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    pub(crate) fn poll<F: Future + Unpin>(f: &mut F, task: &Arc<Woken>) -> Poll<F::Output> {
        let waker = Waker::from(Arc::clone(task));
        Pin::new(f).poll(&mut Context::from_waker(&waker))
    }
}

/// A shard driven by hand, one [`Shard::turn`] at a time, so what a pass
/// queues and how long it would sleep can be asserted without timing.
#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;

    struct Rig {
        shard: Shard,
        handle: Arc<ShardHandle>,
        ids: Vec<u32>,
        /// Never read: loopback drops what does not fit, it never blocks.
        _sink: UdpSocket,
    }

    fn rig(config: RuntimeConfig, sessions: u32) -> Rig {
        let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut shard, handle) = Shard::open(
            0,
            None,
            "127.0.0.1:0".parse().unwrap(),
            &config,
            None,
            None,
        )
        .unwrap();
        let mut ids = Vec::new();
        for i in 0..sessions {
            let mut cfg = SessionConfig::broadcast_video(80_000);
            cfg.max_bw_bps = 4_000_000_000;
            cfg.ring_slots = 1_024;
            cfg.peer_conn_id = i + 1;
            let id = shard
                .engine
                .try_add_session(sink.local_addr().unwrap(), cfg, None)
                .unwrap();
            shard.adopt(id);
            ids.push(id);
        }
        Rig {
            shard,
            handle: Arc::new(handle),
            ids,
            _sink: sink,
        }
    }

    impl Rig {
        fn broadcast(&self, frame_id: u32, len: usize) -> bool {
            self.broadcast_as(frame_id, len, Priority::Ref)
        }

        fn broadcast_as(&self, frame_id: u32, len: usize, priority: Priority) -> bool {
            self.handle.enqueue(ShardCmd::BroadcastFrame {
                frame_id,
                priority,
                payload: vec![frame_id as u8; len].into(),
                submitted: Instant::now(),
            })
        }

        fn slice(&mut self) -> bool {
            self.shard.run_broadcast_slice(Instant::now())
        }

        fn pending(&self) -> usize {
            self.shard.shared.counters.budget.broadcasts()
        }

        fn reserved(&self) -> usize {
            self.shard.shared.counters.budget.bytes()
        }

        fn io(&self) -> &IoCounters {
            &self.shard.shared.io
        }

        /// Runs passes until no broadcast is in progress.
        fn finish(&mut self) {
            let mut passes = 0;
            while !self.shard.broadcasts.is_empty() {
                self.shard.turn();
                passes += 1;
                assert!(passes < 100_000, "the broadcasts never finished");
            }
        }

        /// Sessions the oldest broadcast in progress has been queued on.
        fn head_cursor(&self) -> usize {
            self.shard.broadcasts.front().map_or(0, |b| b.cursor)
        }

        /// Runs passes with the socket reported blocked until the engine
        /// has sent what the sessions hold and would sleep on a timer.
        fn settle_blocked(&mut self) {
            for _ in 0..100_000 {
                self.shard.blocked_script.extend([true, true]);
                if self.shard.turn() != Some(Duration::ZERO) {
                    return;
                }
            }
            panic!("the engine never ran out of work");
        }
    }

    /// The socket's send buffer fills during a broadcast. While it is full
    /// nothing more is queued; the pass in which `service` clears the block
    /// must come straight back for the next slice. It used to sleep until
    /// the next session timer instead (about 60 ms, nine times in one
    /// broadcast to 250 sessions under a 400 Mbit/s token bucket).
    #[test]
    fn a_broadcast_resumes_in_the_pass_that_unblocks_the_socket() {
        let mut rig = rig(RuntimeConfig::default(), 40);
        assert!(rig.broadcast(1, 30_000));
        assert_eq!(rig.shard.turn(), Some(Duration::ZERO));
        let queued = rig.head_cursor();
        assert!(0 < queued && queued < 40, "one slice of the 40 sessions: {queued}");

        // Blocked before and after `service`: the broadcast stands still.
        rig.settle_blocked();
        assert_eq!(rig.head_cursor(), queued);
        assert!(rig.shard.shared.io.blocked_turns.load(Ordering::Relaxed) > 0);

        // Blocked when the pass begins, clear once `service` has flushed.
        rig.shard.blocked_script.extend([true, false]);
        assert_eq!(
            rig.shard.turn(),
            Some(Duration::ZERO),
            "the shard went to sleep on a timer with a broadcast pending"
        );
        assert_eq!(rig.head_cursor(), queued, "that pass began blocked");

        rig.finish();
        assert_eq!(rig.io().rejected_frames.load(Ordering::Relaxed), 0);
        assert_eq!((rig.pending(), rig.reserved()), (0, 0));
    }

    /// The engine removes a session while a broadcast is in progress, and
    /// a new one takes its place in the list before the cursor gets there:
    /// the broadcast in progress goes to neither, the next to the new one.
    #[test]
    fn a_session_that_went_leaves_its_place_to_the_next() {
        let mut rig = rig(RuntimeConfig::default(), 40);
        assert!(rig.broadcast(1, 30_000));
        rig.shard.turn();
        let at = rig.head_cursor() + 5;
        assert!(at < 40);
        let gone = rig.ids[at];
        assert!(rig.shard.engine.remove_session(gone));
        rig.shard.forget(gone);
        rig.shard.forget(gone);
        assert_eq!(rig.io().sessions.load(Ordering::Relaxed), 39);
        assert_eq!(rig.io().expired_sessions.load(Ordering::Relaxed), 1);
        let peer = rig._sink.local_addr().unwrap();
        let cfg = SessionConfig {
            ring_slots: 256,
            ..SessionConfig::default()
        };
        let new = rig.shard.engine.try_add_session(peer, cfg, None).unwrap();
        rig.shard.adopt(new);
        assert_eq!(rig.shard.sessions.len(), 40, "the place is used again");
        assert_eq!(rig.shard.sessions[at], new);
        rig.finish();
        assert!(rig.broadcast(2, 1_000));
        rig.shard.turn();
        rig.finish();
        let given = |frame: u32| -> Vec<u32> {
            let log = rig.shard.queued_log.iter();
            log.filter(|q| q.0 == frame).map(|q| q.1).collect()
        };
        let first: Vec<u32> = (0..40).filter(|&p| p != at as u32).collect();
        assert_eq!(given(1), first);
        assert_eq!(given(2), (0..40).collect::<Vec<u32>>());
        assert_eq!(rig.io().sessions.load(Ordering::Relaxed), 40);
        assert_eq!(rig.io().rejected_frames.load(Ordering::Relaxed), 0);
        assert_eq!((rig.pending(), rig.reserved()), (0, 0));
    }

    /// With every session gone a broadcast has nobody to go to.
    #[test]
    fn a_broadcast_to_no_session_is_retired() {
        let mut rig = rig(RuntimeConfig::default(), 2);
        for id in rig.ids.clone() {
            rig.shard.engine.remove_session(id);
            rig.shard.forget(id);
        }
        assert!(rig.broadcast(1, 1_000));
        rig.shard.turn();
        assert!(rig.shard.broadcasts.is_empty());
        assert_eq!((rig.pending(), rig.reserved()), (0, 0));
    }

    fn send(rig: &mut Rig, conn_id: u32, frame_id: u32) {
        rig.shard
            .run(ShardCmd::frame(&rig.handle.lent, conn_id, frame_id, Priority::Audio, vec![1u8; 80]));
    }

    /// The application sends a frame of its own to every session while a
    /// broadcast is in progress: each session is given the broadcast first
    /// (order), and the broadcast's cursor then has nothing left to queue.
    /// Stepping over those sessions used to be a linear search each, all
    /// in one pass whatever their number; it is one comparison each now
    /// and a pass looks at `BROADCAST_SCAN` sessions at most.
    #[test]
    fn a_pass_over_sessions_that_have_the_frame_is_bounded() {
        const SESSIONS: u32 = BROADCAST_SCAN as u32 + 2_000;
        let mut rig = rig(RuntimeConfig::default(), SESSIONS);
        assert!(rig.broadcast(7, 200));
        rig.shard.run_commands();
        // Furthest from the cursor first.
        for i in (0..SESSIONS as usize).rev() {
            let id = rig.ids[i];
            send(&mut rig, id, 8);
        }
        assert_eq!(rig.shard.queued_log.len(), SESSIONS as usize);

        assert!(rig.slice(), "one pass walked every session");
        assert_eq!(rig.head_cursor(), BROADCAST_SCAN);
        assert!(!rig.slice());
        // Nobody was given the broadcast twice, nobody was left out.
        let mut given: Vec<u32> = rig.shard.queued_log.iter().map(|&(_, pos)| pos).collect();
        given.sort_unstable();
        assert_eq!(given, (0..SESSIONS).collect::<Vec<_>>());
        assert!(rig.shard.queued_log.iter().all(|&(frame, _)| frame == 7));

        // A second broadcast is not confused by the marks of the first.
        rig.shard.queued_log.clear();
        assert!(rig.broadcast(9, 200));
        rig.shard.run_commands();
        let last = *rig.ids.last().unwrap();
        send(&mut rig, last, 10);
        let mut passes = 0;
        while rig.slice() {
            passes += 1;
            assert!(passes < 1_000);
        }
        assert_eq!(rig.shard.queued_log.len(), SESSIONS as usize);
        assert_eq!(rig.shard.queued_log[0], (9, SESSIONS - 1), "the catch-up came first");
        assert_eq!(rig.shard.shared.io.rejected_frames.load(Ordering::Relaxed), 0);
    }

    /// A small frame submitted right behind a large one reaches the first
    /// sessions while the large one is still on its way to the last, and
    /// every session still gets the two in the order they were submitted.
    /// The small frame used to wait until the large one had been queued
    /// on every session: 83-116 ms for the first viewer of 250, where the
    /// copying runtime took 2.4-3.6 ms.
    #[test]
    fn a_later_broadcast_follows_the_one_ahead_instead_of_waiting_for_it() {
        const SESSIONS: u32 = 60;
        let mut rig = rig(RuntimeConfig::default(), SESSIONS);
        assert!(rig.broadcast(1, 60_000));
        assert!(rig.broadcast_as(2, 80, Priority::Audio));
        // A third, as large as the first, shares the slice with it.
        assert!(rig.broadcast(3, 60_000));
        let mut passes = 0;
        while rig.shard.turn() == Some(Duration::ZERO) || !rig.shard.broadcasts.is_empty() {
            passes += 1;
            assert!(passes < 10_000);
            if rig.shard.broadcasts.len() > 1 {
                let cursors: Vec<usize> = rig.shard.broadcasts.iter().map(|b| b.cursor).collect();
                assert!(cursors.is_sorted_by(|a, b| a >= b), "overtaken: {cursors:?}");
            }
        }
        let log = &rig.shard.queued_log;
        let at = |frame: u32, pos: u32| {
            log.iter()
                .position(|&entry| entry == (frame, pos))
                .unwrap_or_else(|| panic!("frame {frame} never queued on session {pos}"))
        };
        assert_eq!(log.len(), 3 * SESSIONS as usize, "each frame once per session");
        for pos in 0..SESSIONS {
            assert!(at(1, pos) < at(2, pos) && at(2, pos) < at(3, pos), "order on session {pos}");
        }
        let last = SESSIONS - 1;
        assert!(
            at(2, 0) < at(1, last),
            "the small frame waited for the large one to reach every session"
        );
        // Most sessions have the small frame before the large one is done.
        let early = (0..SESSIONS).filter(|&pos| at(2, pos) < at(1, last)).count();
        assert!(early >= SESSIONS as usize * 3 / 4, "only {early} sessions");
        // The third frame started before the first finished, and the first
        // kept at least half of every pass: it was not held up by it.
        assert!(at(3, 0) < at(1, last));
        assert!(at(1, last) < at(3, last));
        assert_eq!(rig.shard.shared.io.rejected_frames.load(Ordering::Relaxed), 0);
    }

    fn frames_on(rig: &Rig, frame: u32) -> usize {
        rig.shard.queued_log.iter().filter(|e| e.0 == frame).count()
    }

    /// The application submits broadcasts faster than the shard fans them
    /// out. The shard holds `broadcast_backlog` of them at most and their
    /// bytes stay reserved until each has reached every session; further
    /// ones are refused at the call. Before, a broadcast left the budget
    /// when the shard took it from the command queue and then waited in a
    /// queue without limit: nothing was refused and every frame was sent,
    /// tens of seconds late.
    #[test]
    fn pending_broadcasts_are_bounded_and_keep_their_reservation() {
        const LEN: usize = 30_000;
        let mut config = RuntimeConfig::default();
        config.broadcast_backlog = 4;
        let mut rig = rig(config, 40);
        let accepted: Vec<bool> = (0..6).map(|f| rig.broadcast(f, LEN)).collect();
        assert_eq!(accepted, [true, true, true, true, false, false]);
        let refused = || rig.shard.shared.counters.rejected_commands.load(Ordering::Relaxed);
        assert_eq!(refused(), 2);
        assert_eq!((rig.pending(), rig.reserved()), (4, 4 * LEN));

        // Taken from the command queue and part-way through the sessions:
        // still held, still counted, still refusing.
        rig.shard.turn();
        assert_eq!(rig.shard.broadcasts.len(), 4);
        assert!(rig.head_cursor() < 40);
        assert_eq!((rig.pending(), rig.reserved()), (4, 4 * LEN));
        assert!(!rig.broadcast(6, LEN));

        // Room comes back one finished broadcast at a time.
        let mut passes = 0;
        while rig.shard.broadcasts.len() == 4 {
            rig.shard.turn();
            passes += 1;
            assert!(passes < 10_000);
        }
        let left = rig.shard.broadcasts.len();
        assert_eq!((rig.pending(), rig.reserved()), (left, left * LEN));
        assert!(rig.broadcast(7, LEN));
        rig.finish();
        assert_eq!((rig.pending(), rig.reserved()), (0, 0));
        for frame in [0, 1, 2, 3, 7] {
            assert_eq!(frames_on(&rig, frame), 40, "frame {frame} on every session");
        }
        assert_eq!(frames_on(&rig, 4) + frames_on(&rig, 5) + frames_on(&rig, 6), 0);
        assert_eq!(rig.io().dropped_broadcasts.load(Ordering::Relaxed), 0);

        // A broadcast to a shard without sessions is done at once.
        let mut empty = super::tests::rig(RuntimeConfig::default(), 0);
        assert!(empty.broadcast(1, LEN));
        empty.shard.turn();
        assert_eq!((empty.pending(), empty.reserved()), (0, 0));
    }

    /// The socket stays blocked while broadcasts wait. Those that have not
    /// been started on any session when `broadcast_max_wait` is over are
    /// dropped whole and counted; those in progress are finished when the
    /// socket clears. While it waits the shard asks to be woken in time to
    /// drop them, so the backlog has room for the application's next frame.
    #[test]
    fn broadcasts_that_wait_too_long_to_start_are_dropped_whole() {
        const WAIT: Duration = Duration::from_millis(400);
        let mut config = RuntimeConfig::default();
        config.broadcast_max_wait = WAIT;
        let mut rig = rig(config, 40);
        for frame in 0..5 {
            assert!(rig.broadcast(frame, 60_000));
        }
        // Two passes: the oldest is under way and the second follows it;
        // the slice does not reach the others.
        rig.shard.turn();
        rig.shard.turn();
        let started = rig.shard.broadcasts.iter().filter(|b| b.cursor != 0).count();
        assert!(started <= 2 && rig.shard.broadcasts.len() == 5, "started {started}");

        // The socket blocks. Nothing is dropped before its time, and the
        // sleep the shard asks for ends when the first drop is due.
        rig.shard.blocked_script.extend([true, true]);
        let wait = rig.shard.turn().expect("a deadline to wake for");
        assert!(wait <= WAIT + Duration::from_millis(1), "would sleep {wait:?}");

        std::thread::sleep(WAIT + Duration::from_millis(20));
        rig.shard.blocked_script.extend([true, true]);
        rig.shard.turn();
        // Whatever had started is still there; the rest is gone.
        assert!(rig.shard.broadcasts.iter().all(|b| b.cursor != 0));
        let kept: Vec<u32> = rig.shard.broadcasts.iter().map(|b| b.frame_id).collect();
        assert!(kept.len() <= 2, "kept {kept:?}");
        let dropped = rig.io().dropped_broadcasts.load(Ordering::Relaxed) as usize;
        assert_eq!(dropped, 5 - kept.len());
        assert!(dropped >= 3);
        assert_eq!((rig.pending(), rig.reserved()), (kept.len(), kept.len() * 60_000));

        // The socket clears: what started is finished, on every session.
        rig.finish();
        for frame in 0..5 {
            let want = if kept.contains(&frame) { 40 } else { 0 };
            assert_eq!(frames_on(&rig, frame), want, "frame {frame}");
        }
        assert_eq!((rig.pending(), rig.reserved()), (0, 0));
        assert_eq!(rig.io().rejected_frames.load(Ordering::Relaxed), 0);

        // With no limit nothing is dropped and no wake-up is asked for.
        let mut config = RuntimeConfig::default();
        config.broadcast_max_wait = Duration::MAX;
        let mut patient = super::tests::rig(config, 40);
        for frame in 0..5 {
            assert!(patient.broadcast(frame, 60_000));
        }
        patient.shard.turn();
        assert_eq!(patient.shard.next_broadcast_expiry(Instant::now()), None);
        patient.finish();
        assert_eq!(patient.shard.queued_log.len(), 5 * 40);

        // Nor does a limit next to it overflow what the shard computes.
        let mut config = RuntimeConfig::default();
        config.broadcast_max_wait = Duration::MAX - Duration::from_nanos(1);
        let mut patient = super::tests::rig(config, 40);
        assert!(patient.broadcast(0, 200));
        patient.shard.run_commands();
        let submitted = patient.shard.broadcasts[0].submitted;
        assert_eq!(patient.shard.next_broadcast_expiry(submitted), Some(Duration::MAX));
        patient.finish();
    }

    // ---- Tasks and threads that wait for the shard.

    use crate::test_tasks::{poll, Woken};
    use std::task::Poll::Ready;

    const MIB: usize = 1 << 20;

    fn frame(conn_id: u32, len: usize) -> ShardCmd {
        ShardCmd::frame(&Lent::default(), conn_id, 1, Priority::Audio, vec![1; len])
    }

    /// Asks for a session, as `add_on_async` does; it exists after the next
    /// pass.
    fn ask<'a>(
        handle: &'a ShardHandle,
        rig: &Rig,
        conn_id: Option<u32>,
        peer_conn_id: u32,
    ) -> Question<'a> {
        let mut cfg = SessionConfig::broadcast_video(80_000);
        cfg.ring_slots = 1_024;
        cfg.peer_conn_id = peer_conn_id;
        let (cmd, question) = handle.ask_for_session(rig._sink.local_addr().unwrap(), cfg, conn_id);
        handle.control(cmd).unwrap();
        question
    }

    /// Whoever asked frees what he allocated for the question, the answer
    /// that he did not wait for included; if he is earlier than the shard,
    /// with a later question.
    #[test]
    fn the_memory_of_a_question_is_freed_by_who_asked() {
        let mut rig = rig(RuntimeConfig::default(), 1);
        let handle = Arc::clone(&rig.handle);
        let left = || handle.unsettled.lock().unwrap().len();
        for peer in 1..=5 {
            drop(ask(&handle, &rig, None, peer));
            assert_eq!(left(), peer as usize, "the shard has a hand on it");
        }
        rig.shard.run_commands();
        assert_eq!(left(), 5);
        for want in [3, 1, 0, 0] {
            let (reply, question) = handle.question(None);
            let what = Query::Engine;
            handle.control(ShardCmd::Query { what, reply }).unwrap();
            rig.shard.run_commands();
            assert!(question.wait().is_some());
            drop(question);
            assert_eq!(left(), want);
        }

        // The configuration's box makes the round trip.
        let to = rig._sink.local_addr().unwrap();
        let (cmd, question) = handle.ask_for_session(to, SessionConfig::default(), None);
        let ShardCmd::AddSession { cfg, .. } = &cmd else {
            unreachable!()
        };
        let memory: *const SessionConfig = &**cfg;
        handle.control(cmd).unwrap();
        rig.shard.run_commands();
        let Some(Answer::Added(Ok(_), cfg)) = question.wait() else {
            panic!("no session")
        };
        assert!(std::ptr::eq(&*cfg, memory));
    }

    fn told(question: &Question) -> io::Result<u32> {
        let answer = question.asking().asker.wait(Some(Duration::ZERO));
        question.added(Some(answer.expect("an answer by now")))
    }

    /// The queue is full, and what a thread wanted in vain besides is as
    /// large as the whole budget. A pass makes 64 places; every task whose
    /// frame fits is woken by it, once, and gets in.
    #[test]
    fn a_pass_wakes_one_task_for_every_place_it_made() {
        let mut rig = rig(RuntimeConfig::default(), 1);
        let id = rig.ids[0];
        for _ in 0..MAX_COMMANDS {
            assert!(rig.handle.enqueue(frame(id, 10)));
        }
        let held = (rig.shard.shared.counters.budget.commands(), rig.reserved());
        assert_eq!(held.0, MAX_COMMANDS);
        assert!(!rig.handle.enqueue(frame(id, 31 * MIB)) && !rig.broadcast(1, 31 * MIB));
        assert_eq!((rig.shard.shared.counters.budget.commands(), rig.reserved()), held);

        let Rig { shard, handle, .. } = &mut rig;
        let tasks: Vec<_> = (0..70).map(|_| Woken::new()).collect();
        let mut waits: Vec<_> = tasks.iter().map(|_| Box::pin(handle.admit(frame(id, 20)))).collect();
        for (w, t) in waits.iter_mut().zip(&tasks) {
            assert!(poll(w, t).is_pending());
        }
        shard.turn();
        let woken: Vec<u64> = tasks.iter().map(|t| t.count()).collect();
        assert_eq!(woken[..COMMANDS_PER_TURN], [1; COMMANDS_PER_TURN]);
        assert_eq!(woken[COMMANDS_PER_TURN..], [0; 70 - COMMANDS_PER_TURN]);
        for w in &mut waits[..COMMANDS_PER_TURN] {
            assert!(matches!(poll(w, &tasks[0]), Ready(Ok(()))));
        }
        for _ in 0..5 {
            shard.turn();
        }
        for (w, t) in waits.iter_mut().zip(&tasks).skip(COMMANDS_PER_TURN) {
            assert_eq!(t.count(), 1);
            assert!(matches!(poll(w, t), Ready(Ok(()))));
        }
    }

    /// A broadcast in progress holds most of the byte budget. The task that
    /// waits for it hears of its end, whether it was sent or dropped; no
    /// command is taken in that pass that would wake the task anyway.
    #[test]
    fn a_task_waiting_behind_a_broadcast_hears_of_its_end() {
        for dropped in [false, true] {
            let mut rig = rig(RuntimeConfig::default(), 1);
            let id = rig.ids[0];
            rig.shard.broadcast_max_wait = Duration::MAX;
            assert!(rig.broadcast(1, 31 * MIB));
            // Taken from the queue, held back by a full send buffer.
            rig.shard.blocked_script.extend([true, true]);
            rig.shard.turn();
            assert_eq!((rig.pending(), rig.reserved()), (1, 31 * MIB));

            let Rig { shard, handle, .. } = &mut rig;
            let task = Woken::new();
            let mut wait = Box::pin(handle.admit(frame(id, 2 * MIB)));
            assert!(poll(&mut wait, &task).is_pending());
            shard.blocked_script.extend([true, true]);
            shard.turn();
            assert_eq!(task.count(), 0, "nothing has changed");

            if dropped {
                shard.broadcast_max_wait = Duration::ZERO;
                std::thread::sleep(Duration::from_millis(1));
                shard.blocked_script.extend([true, true]);
            }
            shard.turn();
            assert_eq!(shard.shared.io.dropped_broadcasts.load(Ordering::Relaxed), dropped as u64);
            assert_eq!(task.count(), 1, "dropped: {dropped}");
            assert!(matches!(poll(&mut wait, &task), Ready(Ok(()))));
        }
    }

    /// Whoever asked is inside a lock the shard needs, descheduled there.
    /// The shard keeps the answer, or the news of a place, and is back for
    /// it shortly instead of at its next timer.
    #[test]
    fn a_busy_lock_is_come_back_to_shortly() {
        let soon = |timeout: Option<Duration>| timeout.is_some_and(|t| t <= BUSY_RETRY);
        let mut rig = rig(RuntimeConfig::default(), 0);
        let (reply, asker) = answer();
        rig.handle.control(ShardCmd::Query { what: Query::Engine, reply }).unwrap();
        let held = asker.hold();
        assert!(soon(rig.shard.turn()));
        assert!(soon(rig.shard.turn()), "still held");
        drop(held);
        assert!(asker.wait(Some(Duration::ZERO)).is_err());
        assert!(!soon(rig.shard.turn()));
        assert!(matches!(asker.wait(Some(Duration::ZERO)), Ok(Answer::Engine(_))));

        for _ in 0..COMMANDS_PER_TURN / 2 {
            assert!(rig.handle.enqueue(frame(7, MAX_QUEUED_BYTES / (COMMANDS_PER_TURN / 2))));
        }
        let Rig { shard, handle, .. } = &mut rig;
        let task = Woken::new();
        let mut wait = Box::pin(handle.admit(frame(7, MIB)));
        assert!(poll(&mut wait, &task).is_pending());
        let held = handle.shared.room.hold();
        assert!(soon(shard.turn()));
        assert_eq!(task.count(), 0);
        drop(held);
        assert!(!soon(shard.turn()));
        assert_eq!(task.count(), 1);
    }

    /// The shard ends with a full queue. Whoever waits is woken and told,
    /// and so is whoever comes later, also with a frame for which the bytes
    /// lost in the queue leave no room: it used to wait for them for ever.
    #[test]
    fn the_end_of_a_shard_is_reported_whatever_was_left_in_its_queue() {
        let rig = rig(RuntimeConfig::default(), 1);
        let Rig { shard, handle, ids, .. } = rig;
        for _ in 0..3 {
            assert!(handle.enqueue(frame(ids[0], 10 * MIB)));
        }
        let task = Woken::new();
        let mut wait = Box::pin(handle.admit(frame(ids[0], 10 * MIB)));
        assert!(poll(&mut wait, &task).is_pending());
        shard.shared.stop.store(true, Ordering::SeqCst);
        drop(shard_loop(shard));
        assert_eq!(task.count(), 1);
        let ended = |r: task::Poll<io::Result<()>>| match r {
            Ready(r) => r.unwrap_err().kind() == io::ErrorKind::BrokenPipe,
            task::Poll::Pending => panic!("waits for a shard that has ended"),
        };
        assert!(ended(poll(&mut wait, &task)));
        for len in [10 * MIB, 10] {
            assert!(ended(poll(&mut Box::pin(handle.admit(frame(ids[0], len))), &task)));
        }
        assert!(!handle.enqueue(frame(ids[0], 30 * MIB)));
    }

    /// A blocking call finds the queue full: it waits in line and goes on.
    #[test]
    fn a_blocking_call_waits_for_a_place_like_a_task() {
        let mut rig = rig(RuntimeConfig::default(), 1);
        for _ in 0..MAX_COMMANDS {
            assert!(rig.handle.enqueue(frame(rig.ids[0], 10)));
        }
        let Rig { shard, handle, .. } = &mut rig;
        std::thread::scope(|s| {
            let asked = s.spawn(|| {
                let (reply, asker) = answer();
                handle.control(ShardCmd::Query { what: Query::Engine, reply })?;
                asker.wait(None).map_err(|_| stopped())
            });
            while handle.shared.room.waiting() == 0 {
                std::thread::yield_now();
            }
            while !asked.is_finished() {
                shard.turn();
            }
            assert!(matches!(asked.join().unwrap(), Ok(Answer::Engine(_))));
        });
    }

    /// A session nobody learned the id of is removed: the shard is woken for
    /// it if it sleeps, and does not go to sleep over it.
    #[test]
    fn a_session_nobody_claimed_is_removed_at_once() {
        let mut rig = rig(RuntimeConfig::default(), 0);
        let handle = Arc::clone(&rig.handle);
        let sessions = |rig: &Rig| rig.io().sessions.load(Ordering::Relaxed);

        // Given up while the shard sleeps.
        let asker = ask(&handle, &rig, None, 1);
        rig.shard.turn();
        assert_eq!(sessions(&rig), 1);
        rig.shard.shared.gate.arm();
        drop(asker);
        assert_eq!(rig.shard.shared.gate.wakes(), 1);
        rig.shard.shared.gate.disarm();
        rig.shard.turn();
        assert_eq!(sessions(&rig), 0);

        // Given up between a pass and the sleep.
        let asker = ask(&handle, &rig, None, 2);
        rig.shard.turn();
        drop(asker);
        let began = Instant::now();
        rig.shard.wait(Some(Duration::from_secs(30)));
        // (The first wake-up above is still in the poller: this may be it.)
        rig.shard.wait(Some(Duration::from_secs(30)));
        assert!(began.elapsed() < Duration::from_secs(20), "slept over a session to remove");
        rig.shard.turn();
        assert_eq!(sessions(&rig), 0);
    }

    /// The position of a removed session goes to the next new one, while a
    /// broadcast that began before either is on its way there. The new
    /// session gets the broadcasts after it, not that one.
    #[test]
    fn a_reused_position_is_stepped_over_by_the_broadcast_in_progress() {
        let mut rig = rig(RuntimeConfig::default(), 40);
        let handle = Arc::clone(&rig.handle);
        let asker = ask(&handle, &rig, None, 900);
        rig.shard.turn();
        assert!(rig.broadcast(1, 30_000));
        rig.shard.turn();
        assert!((1..30).contains(&rig.head_cursor()), "cursor {}", rig.head_cursor());
        drop(asker);
        rig.shard.remove_orphans();
        assert_eq!(rig.shard.vacant, [40]);
        let asker = ask(&handle, &rig, None, 901);
        rig.shard.run_commands();
        let id = told(&asker).unwrap();
        assert_eq!((rig.shard.sessions[40], rig.shard.sessions.len()), (id, 41));
        assert!(rig.broadcast(2, 200));
        rig.shard.turn();
        rig.finish();
        assert!(!rig.shard.queued_log.contains(&(1, 40)));
        assert_eq!((frames_on(&rig, 1), frames_on(&rig, 2)), (40, 41));
        assert_eq!(rig.io().rejected_frames.load(Ordering::Relaxed), 0);
    }

    /// An id names one session. A second one with an id in use is refused,
    /// and giving up that request leaves the first session alone: it used
    /// to be removed in place of the second.
    #[test]
    fn an_id_in_use_is_refused_and_its_session_stays() {
        const ID: u32 = 4_242;
        let mut rig = rig(RuntimeConfig::default(), 0);
        let handle = Arc::clone(&rig.handle);
        let first = ask(&handle, &rig, Some(ID), 1);
        rig.shard.turn();
        assert_eq!(told(&first).unwrap(), ID);
        send(&mut rig, ID, 1);
        rig.shard.turn();
        let sent = rig.shard.engine.stats(ID).unwrap().pkts_sent;
        assert!(sent > 0);

        let given_up = ask(&handle, &rig, Some(ID), 2);
        rig.shard.turn();
        drop(given_up);
        let refused = ask(&handle, &rig, Some(ID), 3);
        rig.shard.turn();
        assert_eq!(told(&refused).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        rig.shard.turn();
        assert!(rig.shard.engine.stats(ID).unwrap().pkts_sent >= sent);
        assert_eq!((rig.shard.sessions.len(), rig.shard.vacant.len()), (1, 0));
    }

    /// Given up after the shard began with the request, before the session
    /// was on the list of those to look at: `add` cleared the flag for it,
    /// made the session all the same, and nobody removed it.
    #[test]
    fn a_request_given_up_while_the_shard_is_at_it_leaves_nothing() {
        const ID: u32 = 55_555;
        for id in [Some(ID), None] {
            let mut rig = rig(RuntimeConfig::default(), 0);
            let handle = Arc::clone(&rig.handle);
            let first = ask(&handle, &rig, id, 1);
            let Some(ShardCmd::AddSession { peer, cfg, conn_id, claim, reply }) =
                rig.shard.cmds.try_recv()
            else {
                panic!("the request");
            };
            assert_eq!(claim.state(), Claim::OPEN);
            drop(first);
            let added = rig.shard.add(peer, &cfg, conn_id, claim);
            assert!(matches!(added, Err(NotAdded::GivenUp)), "{id:?}");
            rig.shard.answer(reply, Answer::Added(added, cfg));
            assert_eq!(rig.io().sessions.load(Ordering::Relaxed), 0);
            let second = ask(&handle, &rig, id, 2);
            rig.shard.turn();
            assert!(told(&second).is_ok_and(|got| id.is_none_or(|id| got == id)));
            assert_eq!(rig.io().sessions.load(Ordering::Relaxed), 1);
        }
    }

    /// A timeout and a retry with the same id, submitted before the shard's
    /// next pass: the session made for the first attempt goes, the second
    /// attempt's stays and is in the broadcast set.
    #[test]
    fn a_retry_after_a_timeout_gets_its_id() {
        const ID: u32 = 77_777;
        for busy in [false, true] {
            let mut rig = rig(RuntimeConfig::default(), 0);
            let handle = Arc::clone(&rig.handle);
            let first = ask(&handle, &rig, Some(ID), 1);
            // Busy: the answer is still with the shard when its asker goes.
            let held = busy.then(|| first.asking().asker.hold());
            rig.shard.turn();
            assert!(rig.shard.engine.stats(ID).is_some());
            assert_eq!(rig.shard.unanswered.len(), busy as usize);
            drop(held);
            drop(first);
            let second = ask(&handle, &rig, Some(ID), 2);
            rig.shard.turn();
            assert_eq!(told(&second).unwrap(), ID, "busy: {busy}");
            for _ in 0..3 {
                rig.shard.turn();
            }
            assert!(rig.shard.engine.stats(ID).is_some());
            assert_eq!(rig.shard.positions.get(&ID), Some(&0));
            assert_eq!(rig.io().sessions.load(Ordering::Relaxed), 1);
            assert!(rig.broadcast(5, 200));
            rig.shard.turn();
            rig.finish();
            assert_eq!(frames_on(&rig, 5), 1);
            assert_eq!(rig.io().rejected_frames.load(Ordering::Relaxed), 0);
        }
    }
}
