//! Linux `io_uring` UDP datapath: one `io_uring_enter` per loop turn.
//!
//! A [`Ring`] serves any number of UDP sockets from one thread. A turn of the
//! caller's loop is:
//!
//! 1. queue sends ([`Ring::push_send`], [`Ring::push_send_to`],
//!    [`Ring::push_send_gso`], or [`Ring::reserve`] to build a datagram or a
//!    GSO train in place);
//! 2. [`Ring::submit_and_wait`]: submits everything queued, re-arms what
//!    needs re-arming, returns recycled receive buffers to the kernel and
//!    waits for a completion or a nanosecond deadline, all in **one**
//!    `io_uring_enter`;
//! 3. iterate [`Ring::completions`]: received datagrams (zero-copy views
//!    into kernel-filled buffers), send errors and wake-ups.
//!
//! The epoll datapath pays `epoll_wait` + `recvmmsg` + `sendmmsg` (+
//! `setsockopt(UDP_SEGMENT)`, + a second `epoll_wait` to clear the edge)
//! for the same turn.
//!
//! # Design
//!
//! * **Receive**: multishot `IORING_OP_RECV` (connected sockets) or
//!   `IORING_OP_RECVMSG` (source address delivered with each datagram) over a
//!   provided-buffer ring (`IORING_REGISTER_PBUF_RING`, falling back to
//!   `IORING_OP_PROVIDE_BUFFERS`). A multishot that the kernel ends
//!   (`ENOBUFS` when the buffers run out, a socket error) is re-armed in
//!   the next `io_uring_enter`, which is also the next wait, so nothing is
//!   delayed. (Linux 6.8 keeps a multishot alive when the completion queue
//!   fills and holds the overflow itself.)
//! * **Trains received whole** ([`Ring::arm_recv_trains`]): datagrams that
//!   the kernel has joined (`UDP_GRO`) arrive as one message, in buffers of
//!   their own that messages of any length share
//!   (`IOU_PBUF_RING_INC`), and are handed out one at a time, still where the
//!   kernel put them.
//! * **Send**: `IORING_OP_SEND` (with `addr2` for unconnected sockets) and
//!   `IORING_OP_SENDMSG` carrying an inline `UDP_SEGMENT` control message for
//!   GSO trains: no `setsockopt`. Every send SQE carries `MSG_DONTWAIT`,
//!   which makes the kernel complete it inside the submitting
//!   `io_uring_enter` (success, or an error such as `EAGAIN`; it is never
//!   parked for a poll retry), and `IOSQE_CQE_SKIP_SUCCESS`, so the
//!   completion queue carries only receives, errors and wake-ups. That is
//!   what lets a wait ask for exactly one completion: under
//!   `IORING_SETUP_DEFER_TASKRUN` a wait for more than one delays single
//!   wake-ups (the regression the Blood port hit when it waited for
//!   `inflight_sends + 1`). It also bounds the lifetime of send memory to
//!   one submit: payloads, addresses and `msghdr`/`iovec`/`cmsg` slots live
//!   in a fixed arena and a fixed slot pool that are reused after each
//!   submit. Nothing is allocated per send.
//! * **Many sends**: two or more to named peers that wait together leave in
//!   one `sendmmsg` before the enter, because a request costs the kernel more
//!   than a further message of that call does
//!   ([`Ring::set_send_batches`]). So does a single one where nothing waits.
//!   What it refuses goes through the ring.
//! * **GSO refused**: a train the kernel will not send as GSO (`EMSGSIZE`
//!   for a path MTU below the segment size, `EINVAL`, `EIO`) is queued
//!   again as plain datagrams before its submit returns, while its bytes
//!   are still in the arena. A connected socket, or any socket when the
//!   cause is the kernel, then splits its trains up front and probes GSO
//!   again after 64 trains, 128, ... ([`Event::GsoDisabled`]); on an
//!   unconnected socket a refusal is about the route to one destination
//!   and stays with that train ([`Event::GsoRefused`]), so one viewer
//!   behind a small MTU or a tunnel does not cost a shard's other viewers
//!   their GSO.
//! * **Wait**: `IORING_ENTER_GETEVENTS | IORING_ENTER_EXT_ARG` with a
//!   `timespec`; no timeout SQE, no timer slack. A deadline
//!   ([`Ring::submit_and_wait_until`]) is an absolute time from Linux 6.12
//!   (`IORING_ENTER_ABS_TIMER`), because a relative timeout only starts when
//!   the sends of the same call are done. `IORING_FEAT_MIN_TIMEOUT`
//!   (`min_wait_usec`) is deliberately not used: it delayed single wake-ups
//!   in the Blood port.
//! * **Wake**: [`Waker`] writes an eventfd that the ring watches with a
//!   multishot poll. A `pending` flag makes N concurrent wakers cost one
//!   `write`; the ring thread pays no syscall to consume the wake.
//! * **Setup**: `SINGLE_ISSUER | DEFER_TASKRUN` (falling back to
//!   `COOP_TASKRUN`), `SUBMIT_ALL`, `TASKRUN_FLAG` and `NO_SQARRAY` where
//!   the kernel has it. Sockets are held as duplicate descriptors, or as
//!   fixed files on request; the ring fd can be registered on request
//!   ([`Config::fixed_files`] and [`Config::registered_ring_fd`] say why
//!   neither is the default: no measured gain, and a cost when sockets or
//!   rings are let go). The ring is created disabled and
//!   enabled by its first submit, so it can be built on one thread and
//!   moved to its I/O thread.
//! * [`probe`] reports whether all of this works here (it does not under
//!   Docker's default seccomp profile or `kernel.io_uring_disabled`, nor on
//!   32-bit or big-endian processors, which this module has no struct layouts
//!   for), so callers can fall back to the epoll engine.
//!
//! # Back-pressure
//!
//! Queueing a send fails with a [`PushError`] for which
//! [`PushError::is_backpressure`] is true when the submission queue, the
//! slot pool or the send arena is full. Nothing has been dropped: call
//! [`Ring::submit`] and queue it again. The arena is small on purpose
//! ([`Config::send_arena_bytes`]), so a loop that sends a large batch (a
//! frame to every viewer of a shard) submits several times while building
//! it. Each of those submits also collects what arrived meanwhile, so the
//! loop can take [`Ring::completions`] between them at no extra syscall
//! and keep the wait of a datagram that arrives mid-batch to one arena's
//! worth of sends instead of the whole batch (`uring_udp_bench fanout`,
//! `+reap`). What the ring adds here is that the mid-batch look is free;
//! an epoll loop can look too, at a syscall per look, so the p99 that
//! `+reap` gains over the bench's epoll loop (which does not look) is not
//! a ring-against-epoll figure.
//!
//! # Lifetimes
//!
//! A received datagram borrows the [`Completions`] iterator mutably, so it
//! is valid until the next call to [`Completions::next`] (or the iterator's
//! drop), which is when its buffer goes back to the kernel. The borrow
//! checker enforces this; there is no "valid until recycled" convention to
//! remember. [`Ring::split`] hands out the send half separately so sends can
//! be queued while a received datagram is still borrowed (echo, relay).
//!
//! # Example
//!
//! ```no_run
//! use std::net::UdpSocket;
//! use std::time::Duration;
//! use wavey_rt_mio::uring::{Config, Event, Ring};
//!
//! # fn main() -> std::io::Result<()> {
//! let sock = UdpSocket::bind("0.0.0.0:5000")?;
//! // `Err` of kind `Unsupported` means: use the epoll engine.
//! let mut ring = Ring::new(&Config::default())?;
//! let id = ring.register_socket(&sock, 0)?;
//! ring.arm_recv_from(id)?;
//! loop {
//!     // Sends queued in the previous turn leave in this syscall.
//!     ring.submit_and_wait(1, Some(Duration::from_micros(350)))?;
//!     let (mut cq, mut tx) = ring.split();
//!     while let Some(ev) = cq.next() {
//!         if let Event::Recv { addr: Some(peer), data, .. } = ev {
//!             // `data` is the kernel's buffer: echo it from where it lies.
//!             let _ = tx.push_send_to(id, peer, data);
//!         }
//!     }
//! }
//! # }
//! ```
//!
//! A datagram cannot be kept past the next call to `next`:
//!
//! ```compile_fail,E0499
//! # use wavey_rt_mio::uring::Ring;
//! fn keep_two(ring: &mut Ring) {
//!     let mut cq = ring.completions();
//!     let first = cq.next();
//!     let second = cq.next(); // `cq` is still mutably borrowed by `first`
//!     drop((first, second));
//! }
//! ```
//!
//! nor past a submit, which is what returns its buffer to the kernel:
//!
//! ```compile_fail,E0499
//! # use wavey_rt_mio::uring::Ring;
//! fn keep_across_submit(ring: &mut Ring) {
//!     let mut cq = ring.completions();
//!     let datagram = cq.next();
//!     ring.submit().unwrap(); // `ring` is still mutably borrowed by `cq`
//!     drop(datagram);
//! }
//! ```
//!
//! # Threads
//!
//! `Ring` is `Send` and not `Sync`. The first [`Ring::submit_and_wait`]
//! binds it to the calling thread (the kernel's single issuer) for good;
//! submitting from any other thread afterwards returns an error, also when
//! the first thread has exited.
//!
//! Dropping a ring on its own thread cancels what is in flight and waits
//! for the kernel to confirm before freeing memory. On any other thread
//! that cannot be done (only the issuer may talk to the ring), so the drop
//! closes the ring and its sockets' descriptors and leaks the receive
//! buffers and the send memory instead of freeing what the kernel might
//! still write to; the kernel then ends the receives and releases the
//! sockets by itself, shortly after. With [`Config::registered_ring_fd`]
//! even that is out of reach while the ring's thread lives: its
//! registration keeps the ring, the armed receives and the sockets (their
//! ports included) alive until that thread exits.
//!
//! To pass a used ring to another thread without any of this, call
//! [`Ring::shutdown`] on its own thread first: after it nothing is in
//! flight, the sockets are released, and the ring can be dropped anywhere
//! with nothing leaked.
//!
//! ```compile_fail,E0277
//! fn is_sync<T: Sync>() {}
//! is_sync::<wavey_rt_mio::uring::Ring>(); // a ring cannot be shared
//! ```
//!
//! ```
//! fn is_send<T: Send>() {}
//! is_send::<wavey_rt_mio::uring::Ring>(); // but it can be moved
//! is_send::<wavey_rt_mio::uring::Waker>();
//! ```

#[cfg(test)]
mod arming;
mod kept;
mod many;
mod quiet;
mod sys;
mod trains;
mod watch;

/// This module writes the kernel's structs as 64-bit little-endian systems
/// have them: the `UDP_SEGMENT` control message as three 64-bit words, some
/// pairs of small fields as one number, `msghdr` and `iovec` in sizes that
/// are assumed. On other systems no ring can be made ([`Ring::create`] is the
/// only place that makes one), so nothing else here ever runs there.
const LAID_OUT: bool = cfg!(all(target_pointer_width = "64", target_endian = "little"));

use crate::os::libc;
use std::cell::Cell;
use std::collections::VecDeque;
use std::io;
use std::marker::PhantomData;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use sys::{Cqe, Mmap, Sqe};
use trains::Arrived;
pub use trains::TRAIN_BUFFERS;

/// Largest UDP payload (IPv4): 65,535 - 20 - 8.
pub const MAX_UDP_PAYLOAD: usize = 65_507;
/// Most segments the kernel accepts in one `UDP_SEGMENT` send
/// (`UDP_MAX_SEGMENTS` is 64 up to Linux 6.8).
pub const MAX_GSO_SEGMENTS: usize = 64;
/// The tag of a failed send whose tag could not be recovered (a GSO train
/// that failed while the kernel was holding completions back, see
/// [`Ring::set_send_tag`]). Not usable as a tag of one's own.
pub const NO_TAG: u16 = u16::MAX;
/// Bytes a multishot `RECVMSG` puts ahead of the payload in a buffer:
/// `io_uring_recvmsg_out` (16) plus the 28-byte address slot.
pub const RECVMSG_OVERHEAD: usize = RECVMSG_OUT_LEN + NAME_CAP;

const RECVMSG_OUT_LEN: usize = 16;
const NAME_CAP: usize = 28;
const BGID: u16 = 0;
const ADDR_SPACE: usize = 32;
const NO_BUF: u32 = u32::MAX;
/// `RxState::held`: a datagram of a message in `RxState::trains`.
const HELD_TRAIN: u32 = NO_BUF - 1;
const NO_ADDR: usize = usize::MAX;

// user_data: kind(8) | generation, low 8 bits | socket index(16) | aux(32)
//
// The generation here is only a cross-check: a socket's slot is not reused
// while a completion can still name it (`Ring::release_closed`).
const K_RECV: u64 = 1;
const K_RECVMSG: u64 = 2;
const K_SEND: u64 = 3;
const K_SEND_GSO: u64 = 4;
const K_GSO_RESENT: u64 = 5;
const K_WAKE: u64 = 6;
const K_INTERNAL: u64 = 7;
const K_POLL: u64 = 8;
const K_ALARM: u64 = 9;
const K_TRAIN: u64 = 10;

#[inline]
fn ud(kind: u64, idx: usize, gen: u32, aux: u32) -> u64 {
    (kind << 56) | ((gen as u64 & 0xff) << 48) | ((idx as u64 & 0xffff) << 32) | aux as u64
}

// TxSock.flags
const TX_ACTIVE: u8 = 1 << 0;
/// Trains are split into plain datagrams when queued.
const TX_GSO_OFF: u8 = 1 << 1;
/// Off by `Ring::set_gso`: never probed.
const TX_GSO_PINNED: u8 = 1 << 2;
/// A probe train (GSO on a socket that has it off) is in the current batch.
const TX_PROBE: u8 = 1 << 3;
/// ... and the kernel refused it for a reason that is the socket's.
const TX_PROBE_REFUSED: u8 = 1 << 4;
/// ... or it failed for another reason, which says nothing about GSO.
const TX_PROBE_UNSURE: u8 = 1 << 5;
/// An error of an earlier datagram can end a later send: no batches (see
/// `many::errs_late`). Holds until the slot is given to another socket.
const TX_ERRS_LATE: u8 = 1 << 6;

/// Trains a socket splits after the kernel refused GSO on it before it
/// tries one as GSO again; doubles with every refused probe.
const REPROBE_FIRST: u16 = 64;
/// Most doublings: a probe every 32,768 trains.
const REPROBE_MAX_BACKOFF: u8 = 9;
/// Sockets probing in one batch (the others wait for the next).
const PROBING_CAP: usize = 64;
/// Destinations of refused trains remembered for [`Event::GsoRefused`]
/// until the events are taken (later ones carry `addr: None`).
const REFUSED_ADDR_CAP: usize = 64;
/// Receives that are armed first after the buffers have run out (see
/// [`Ring::housekeeping`]).
const FIRST_ARMS: usize = 16;

// RxSock.state
const RX_FREE: u8 = 0;
const RX_ACTIVE: u8 = 1;
const RX_CLOSING: u8 = 2;
// RxSock.arm
const ARM_IDLE: u8 = 0;
const ARM_LISTED: u8 = 1;
const ARM_ARMED: u8 = 2;
/// Not to be armed any more, but its slot is still on the list.
const ARM_STRUCK: u8 = 3;
// RxSock.want
const WANT_NONE: u8 = 0;
const WANT_RECV: u8 = 1;
const WANT_RECVMSG: u8 = 2;
/// Readiness only ([`Ring::watch`]).
const WANT_POLL: u8 = 3;
/// [`Ring::arm_recv_trains`].
const WANT_TRAIN: u8 = 4;

/// The next [`thread_mark`]; 0 is "no thread".
static NEXT_THREAD_MARK: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static THREAD_MARK: Cell<u64> = const { Cell::new(0) };
}

/// A number unique to the calling thread for the life of the process. (Not
/// the address of a thread-local, which glibc hands to the next thread once
/// this one has exited; and cheaper than `std::thread::current().id()`,
/// which clones an `Arc`.)
#[inline]
fn thread_mark() -> u64 {
    THREAD_MARK.with(|m| {
        let mark = m.get();
        if mark != 0 {
            return mark;
        }
        let mark = NEXT_THREAD_MARK.fetch_add(1, Ordering::Relaxed);
        m.set(mark);
        mark
    })
}

/// How receive buffers are handed to the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferMode {
    /// Use a provided-buffer ring if the kernel registers one, else the
    /// `IORING_OP_PROVIDE_BUFFERS` list.
    Auto,
    /// Require `IORING_REGISTER_PBUF_RING`.
    Ring,
    /// Force `IORING_OP_PROVIDE_BUFFERS` (kernels before 5.19; also the test
    /// knob for that path).
    Legacy,
}

/// What [`Ring::buffer_kind`] reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferKind {
    /// `IORING_REGISTER_PBUF_RING` accepted as specified.
    Ring,
    /// `IORING_REGISTER_PBUF_RING` accepted only with a non-zero reserved
    /// word (Ubuntu 6.8.0-135 and later invert the check, Launchpad
    /// 2162843).
    RingReservedQuirk,
    /// `IORING_OP_PROVIDE_BUFFERS`: buffers go back to the kernel through
    /// SQEs (still batched into the same `io_uring_enter`).
    Legacy,
}

/// Ring sizing and feature switches. `Default` suits one I/O thread serving
/// up to 1,024 sockets.
#[derive(Clone, Debug)]
pub struct Config {
    /// Submission queue entries (rounded up to a power of two). One entry
    /// per queued datagram or GSO train between two submits.
    pub sq_entries: u32,
    /// Completion queue entries. Only receives, errors and wake-ups land
    /// here; overflow is held by the kernel, never dropped.
    pub cq_entries: u32,
    /// Receive buffers (rounded up to a power of two, at most 32,768).
    pub recv_buffers: u32,
    /// Bytes per receive buffer. With [`Ring::arm_recv_from`] the first
    /// [`RECVMSG_OVERHEAD`] bytes hold the kernel's header and the source
    /// address. A longer datagram is truncated.
    pub recv_buffer_len: u32,
    /// Bytes of send memory usable between two submits; when it is full
    /// the next send reports [`PushError::ArenaFull`] (submit, retry). This
    /// is the cap on how much data waits in user space before the kernel
    /// reads it, and it should stay inside the core's L2 cache. Measured
    /// with `uring_udp_bench fanout` `+aN` on a VM whose CPUs were
    /// oversubscribed three times over (9 runs, median frame time): a
    /// shard that queued a whole 2.7 MB frame before submitting took
    /// 2,290 us per frame, one submitting every 1 MiB 1,635 us, every
    /// 256 KiB 1,497 us, every 128 KiB 1,488 us (at 1.10 syscalls per
    /// turn against 1.05). At the fastest run of each, and in an earlier
    /// series on a quiet machine, 256 KiB and 1 MiB are level: the default
    /// costs nothing there and helps when the cache is contended. A send
    /// must fit: its bytes plus 96.
    pub send_arena_bytes: usize,
    /// `msghdr`/`iovec`/`cmsg` slots for GSO sends between two submits
    /// (one per train; plain datagrams need none).
    pub send_slots: u32,
    /// Most sockets registered at once (at most 65,536). A deregistered
    /// socket that had a receive armed or sends queued keeps its slot for
    /// a turn or two of the loop (see [`Ring::deregister_socket`]), so
    /// leave room for the sockets that can leave within one turn on top
    /// of the live ones; [`Ring::register_socket`] reports
    /// [`io::ErrorKind::WouldBlock`] when only such slots are missing.
    pub max_sockets: u32,
    /// Register sockets as fixed files (no fd lookup or refcount per SQE)
    /// instead of holding a duplicate descriptor per socket. Off by
    /// default, for two measured reasons. It did not make sends faster
    /// (`uring_udp_bench micro`: within noise at 1, 8 and 32 sends per
    /// syscall), and it rules out [`Ring::set_send_batches`], which does.
    /// And before Linux 6.13 a file removed from the fixed table is only
    /// released when every request that was in flight at that moment has
    /// ended, which with multishot receives armed on other
    /// sockets means "when the ring is dropped": a deregistered socket
    /// keeps its port and buffers until then. Turn it on only for rings
    /// whose sockets live as long as the ring (one socket per shard).
    /// Falls back to duplicate descriptors if registration fails.
    pub fixed_files: bool,
    /// Register the ring fd with the issuer thread (no fd lookup per
    /// `io_uring_enter`). It saves a thread that wakes up for every datagram
    /// 1.6% of its CPU time (1.0 to 3.2%, 84 pairs of runs on a Zen 5 with
    /// Linux 7.3; 1.7%, 1 to 3, together with
    /// [`fixed_files`](Self::fixed_files) in another 80), and nothing that
    /// could be measured where a wake-up brings more to do. Off by default,
    /// because the registration belongs to the thread, which can only give it up
    /// itself: a ring with it that is dropped on another thread stays
    /// alive in the kernel, sockets and all, until its own thread exits,
    /// and takes one of that thread's 16 registration slots with it. Turn
    /// it on for a ring that stays on its thread for life, or that is
    /// [`Ring::shutdown`] there before it leaves.
    pub registered_ring_fd: bool,
    /// Ask for `IORING_SETUP_DEFER_TASKRUN` (falls back to `COOP_TASKRUN`).
    pub defer_taskrun: bool,
    /// Receive buffer hand-off.
    pub buffer_mode: BufferMode,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            sq_entries: 512,
            cq_entries: 4096,
            recv_buffers: 256,
            recv_buffer_len: 2048,
            send_arena_bytes: 256 << 10,
            send_slots: 512,
            max_sockets: 1024,
            fixed_files: false,
            registered_ring_fd: false,
            defer_taskrun: true,
            buffer_mode: BufferMode::Auto,
        }
    }
}

/// Handle to a socket registered with a [`Ring`]. Stale handles (after
/// [`Ring::deregister_socket`]) are rejected, not silently reused: a handle
/// carries a 32-bit generation of its slot, so an old one could only be
/// taken for a live socket after that one slot had been reused 2^32 times.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SockId(u64);

impl SockId {
    /// Dense index, `0..max_sockets`; reused after deregistration.
    #[inline]
    pub fn index(self) -> usize {
        (self.0 & 0xffff) as usize
    }
    #[inline]
    fn gen(self) -> u32 {
        (self.0 >> 32) as u32
    }
    #[inline]
    pub(crate) fn new(idx: usize, gen: u32) -> SockId {
        SockId(idx as u64 | ((gen as u64) << 32))
    }
}

/// Why a send could not be queued. Nothing is dropped silently: on a
/// back-pressure error ([`PushError::is_backpressure`]) call
/// [`Ring::submit`] and push again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushError {
    /// The submission queue is full.
    SqFull,
    /// The send-slot pool is full (GSO trains only).
    SlotsFull,
    /// The send arena is full.
    ArenaFull,
    /// The socket handle is stale or was never registered.
    InvalidSocket,
    /// The datagram can never fit (larger than a UDP payload or the arena).
    TooLarge,
    /// Bad GSO arguments (zero segment size, more than
    /// [`MAX_GSO_SEGMENTS`] segments, or more bytes than reserved).
    InvalidGso,
}

impl PushError {
    /// True when flushing ([`Ring::submit`]) and retrying will succeed.
    #[inline]
    pub fn is_backpressure(self) -> bool {
        matches!(
            self,
            PushError::SqFull | PushError::SlotsFull | PushError::ArenaFull
        )
    }
}

impl std::fmt::Display for PushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PushError::SqFull => "submission queue full",
            PushError::SlotsFull => "send slots full",
            PushError::ArenaFull => "send arena full",
            PushError::InvalidSocket => "invalid socket handle",
            PushError::TooLarge => "datagram too large",
            PushError::InvalidGso => "invalid GSO arguments",
        })
    }
}

impl std::error::Error for PushError {}

impl From<PushError> for io::Error {
    fn from(e: PushError) -> io::Error {
        let kind = if e.is_backpressure() {
            io::ErrorKind::WouldBlock
        } else {
            io::ErrorKind::InvalidInput
        };
        io::Error::new(kind, e)
    }
}

/// One completion.
#[derive(Debug)]
pub enum Event<'a> {
    /// A received datagram. `data` is a view into a kernel-filled buffer; it
    /// may be modified in place (decrypt) and is valid until the next call
    /// to [`Completions::next`].
    Recv {
        sock: SockId,
        /// The token given to [`Ring::register_socket`].
        token: u64,
        /// Source address ([`Ring::arm_recv_from`]); `None` for
        /// [`Ring::arm_recv`].
        addr: Option<SocketAddr>,
        data: &'a mut [u8],
        /// The datagram was longer than the buffer (one that fills it
        /// exactly is not truncated), or it is a train that cannot be taken
        /// apart ([`Ring::arm_recv_trains`]).
        truncated: bool,
    },
    /// A send failed. `errno` is the kernel's error (`EAGAIN` when the
    /// socket's send buffer was full; the datagram was not sent).
    SendError {
        sock: SockId,
        token: u64,
        errno: i32,
        /// Bytes of the datagram or train that failed.
        bytes: u32,
        /// The send tag in force when it was queued
        /// ([`Ring::set_send_tag`]); [`NO_TAG`] when it is not known.
        tag: u16,
    },
    /// The kernel refused a GSO train for a reason that holds for the whole
    /// socket: any refusal on a connected socket (a segment larger than
    /// the path MTU, `SO_NO_CHECK`, a route that cannot segment), or a
    /// kernel without `UDP_SEGMENT`. The ring now splits this socket's
    /// trains into plain datagrams when they are queued, and tries one as
    /// GSO again after 64 trains, then 128, ... (see [`Ring::set_gso`]).
    /// `resent` says whether the refused train itself was queued again as
    /// plain datagrams; it is, unless the kernel would take no more
    /// submissions at that moment (completion queue backlog), in which
    /// case the train is lost and `resent` is false. A re-sent train
    /// leaves in the same submit but after the rest of its batch, so
    /// later datagrams of that batch overtake it. Reported once per refused
    /// train of the batch that met the refusal; refused probes later on
    /// are silent.
    GsoDisabled {
        sock: SockId,
        token: u64,
        errno: i32,
        resent: bool,
        /// The train's send tag ([`Ring::set_send_tag`]).
        tag: u16,
    },
    /// The kernel refused one GSO train to `addr` on an unconnected socket
    /// for a reason that belongs to that destination: `EMSGSIZE` (a
    /// segment does not fit the path MTU), `EINVAL` (the same on older
    /// kernels, or no valid destination at all) or `EIO` (its route cannot
    /// segment: IPsec, or on older kernels a device without checksum
    /// offload; that may be so for every route). The socket keeps sending
    /// GSO trains to its other destinations. `resent` as for
    /// [`Event::GsoDisabled`]; the plain datagrams are fragmented by the
    /// kernel if they must be, or fail by themselves as
    /// [`Event::SendError`]. The ring keeps no per-destination state: a
    /// caller that sees this should stop asking for trains to `addr`
    /// (every one costs a refused send and a second `io_uring_enter`).
    GsoRefused {
        sock: SockId,
        token: u64,
        /// The train's destination (`None` when more than 64 such events
        /// were waiting to be taken).
        addr: Option<SocketAddr>,
        errno: i32,
        resent: bool,
        /// Bytes of the train.
        bytes: u32,
        /// The train's send tag ([`Ring::set_send_tag`]).
        tag: u16,
    },
    /// Receiving on this socket stopped with an error other than buffer
    /// exhaustion. `rearmed` is true when the ring re-arms it by itself
    /// (transient network errors such as `ECONNREFUSED`).
    RecvError {
        sock: SockId,
        token: u64,
        errno: i32,
        rearmed: bool,
    },
    /// A [`Waker`] fired.
    Wake,
}

/// Counters, cumulative since the ring was created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// `io_uring_enter` calls.
    pub enters: u64,
    /// `io_uring_register` calls and descriptor duplications/closes
    /// (socket registration; none on the datapath), and the calls that set the
    /// timer of a deadline which several waits share.
    pub other_syscalls: u64,
    /// Queue entries the kernel has carried out: as requests of the ring, or
    /// as messages of a `sendmmsg` ([`Ring::set_send_batches`]).
    pub sqes: u64,
    /// CQEs reaped.
    pub cqes: u64,
    /// Datagrams delivered as [`Event::Recv`].
    pub datagrams: u64,
    /// Send SQEs queued (a GSO train counts once).
    pub sends: u64,
    /// [`Event::SendError`] completions.
    pub send_errors: u64,
    /// Multishot receives ended by buffer exhaustion.
    pub enobufs: u64,
    /// Multishot receives (re-)armed.
    pub arms: u64,
    /// Wake completions.
    pub wakes: u64,
    /// Sockets switched to plain sends after a refused GSO train.
    pub gso_fallbacks: u64,
    /// GSO trains the kernel refused and the ring handled (re-sent as
    /// plain datagrams where it could), failed probes included.
    pub gso_refused: u64,
    /// Sockets switched back to GSO by a successful probe.
    pub gso_restored: u64,
}

/// What [`probe`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    /// `IORING_SETUP_DEFER_TASKRUN` (Linux 6.1+).
    pub defer_taskrun: bool,
    /// `IORING_SETUP_NO_SQARRAY` (Linux 6.6+).
    pub no_sqarray: bool,
    /// How receive buffers are registered on this kernel.
    pub buffer_kind: BufferKind,
    /// Sockets can be registered as fixed files.
    pub fixed_files: bool,
    /// The ring fd can be registered.
    pub registered_ring_fd: bool,
    /// `io_uring_params.features` as reported by the kernel.
    pub features: u32,
}

/// Why `io_uring` cannot be used here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeError {
    /// `WAVEY_RT_NO_URING` is set.
    DisabledByEnv,
    /// `io_uring_setup` failed: `ENOSYS` (no syscall), `EPERM` / `EACCES`
    /// (seccomp, `kernel.io_uring_disabled`), `EINVAL` (kernel older than
    /// 6.0), `ENOMEM`, ...
    Setup(i32),
    /// The kernel lacks a required feature or opcode; or this crate lacks
    /// what it takes on this processor (32-bit or big-endian).
    Missing(&'static str),
    /// A ring was created but a loopback self-test failed.
    SelfTest(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeError::DisabledByEnv => write!(f, "io_uring disabled by WAVEY_RT_NO_URING"),
            ProbeError::Setup(e) => write!(
                f,
                "io_uring_setup failed: {}",
                io::Error::from_raw_os_error(*e)
            ),
            ProbeError::Missing(what) if !LAID_OUT => {
                write!(f, "io_uring: wavey-rt-mio lacks {what}")
            }
            ProbeError::Missing(what) => write!(f, "io_uring: kernel lacks {what}"),
            ProbeError::SelfTest(why) => write!(f, "io_uring self-test failed: {why}"),
        }
    }
}

impl std::error::Error for ProbeError {}

impl From<ProbeError> for io::Error {
    fn from(e: ProbeError) -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, e)
    }
}

/// Reports whether the `io_uring` datapath works in this process: the
/// syscalls are allowed (seccomp, `kernel.io_uring_disabled`), the kernel
/// has the opcodes and setup flags (`IORING_REGISTER_PROBE`), and a
/// multishot receive, a skipped-completion send and a timed wait succeed on
/// a socket pair. The result is computed once and cached.
pub fn probe() -> Result<Caps, ProbeError> {
    static PROBE: OnceLock<Result<Caps, ProbeError>> = OnceLock::new();
    PROBE.get_or_init(probe_uncached).clone()
}

/// `probe().is_ok()`.
pub fn is_available() -> bool {
    probe().is_ok()
}

fn probe_uncached() -> Result<Caps, ProbeError> {
    if std::env::var_os("WAVEY_RT_NO_URING").is_some_and(|v| !v.is_empty() && v != "0") {
        return Err(ProbeError::DisabledByEnv);
    }
    let cfg = Config {
        sq_entries: 8,
        cq_entries: 16,
        recv_buffers: 4,
        recv_buffer_len: 256,
        send_arena_bytes: 4096,
        send_slots: 4,
        max_sockets: 4,
        // Not what a ring uses by default; asked for here so that `Caps`
        // can say whether the kernel has them.
        fixed_files: true,
        registered_ring_fd: true,
        ..Config::default()
    };
    let mut ring = Ring::create(&cfg)?;
    ring.probe_opcodes()?;
    let st = |e: io::Error| ProbeError::SelfTest(e.to_string());
    let (a, b) = std::os::unix::net::UnixDatagram::pair().map_err(st)?;
    let sa = ring.register_socket(&a, 1).map_err(st)?;
    let sb = ring.register_socket(&b, 2).map_err(st)?;
    ring.arm_recv(sb).map_err(st)?;
    const MSG: &[u8] = b"wavey-rt io_uring probe";
    ring.push_send(sa, MSG)
        .map_err(|e| ProbeError::SelfTest(e.to_string()))?;
    let mut got = false;
    for _ in 0..20 {
        ring.submit_and_wait(1, Some(Duration::from_millis(50)))
            .map_err(st)?;
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::Recv { token: 2, data, .. } if &*data == MSG => got = true,
                Event::Recv { .. } => {
                    return Err(ProbeError::SelfTest("wrong datagram".into()));
                }
                Event::SendError { errno, .. } | Event::RecvError { errno, .. } => {
                    return Err(ProbeError::SelfTest(
                        io::Error::from_raw_os_error(errno).to_string(),
                    ));
                }
                _ => {}
            }
        }
        if got {
            break;
        }
    }
    if !got {
        return Err(ProbeError::SelfTest("no datagram received".into()));
    }
    if ring.rx.socks[sb.index()].arm != ARM_ARMED {
        return Err(ProbeError::Missing("multishot receive"));
    }
    Ok(Caps {
        defer_taskrun: ring.defer_taskrun,
        no_sqarray: ring.setup_flags & sys::SETUP_NO_SQARRAY != 0,
        buffer_kind: ring.buffer_kind(),
        fixed_files: ring.fixed_files,
        registered_ring_fd: ring.enter_flags & sys::ENTER_REGISTERED_RING != 0,
        features: ring.features,
    })
}

// ---------------------------------------------------------------------------
// Wake
// ---------------------------------------------------------------------------

struct WakeShared {
    fd: OwnedFd,
    /// True from a waker's `write` until the ring thread reaps the wake.
    pending: AtomicBool,
    writes: AtomicU64,
}

/// Wakes a [`Ring`] blocked in [`Ring::submit_and_wait`] from any thread.
///
/// `wake` is one atomic swap when a wake is already pending, so N callers
/// between two turns of the ring's loop cost one `write(2)` in total. The
/// ring thread sees [`Event::Wake`]; after it, callers that queued work
/// before the event was yielded are guaranteed to be seen (check queues
/// after `Wake`, not before).
#[derive(Clone)]
pub struct Waker(Arc<WakeShared>);

impl Waker {
    /// Returns `true` if this call performed the `write`, `false` if a wake
    /// was already pending.
    pub fn wake(&self) -> bool {
        if self.0.pending.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.0.writes.fetch_add(1, Ordering::Relaxed);
        let one: u64 = 1;
        loop {
            // SAFETY: writes 8 bytes from a live local to an eventfd we own.
            let rc = unsafe { libc::write(self.0.fd.as_raw_fd(), ptr::from_ref(&one).cast(), 8) };
            // EAGAIN means the counter is saturated, which is still readable.
            if rc >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return true;
            }
        }
    }

    /// `write(2)` calls made by all clones of this waker.
    pub fn writes(&self) -> u64 {
        self.0.writes.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Send half
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct TxSock {
    /// Fixed-file index, or the ring's own duplicate of the descriptor.
    fd: i32,
    gen: u32,
    flags: u8,
    /// While GSO is off: refused probes so far (see `REPROBE_FIRST`).
    backoff: u8,
    /// While GSO is off: trains still to split before the next probe.
    countdown: u16,
}

impl TxSock {
    const fn new(fd: i32, gen: u32, flags: u8) -> TxSock {
        TxSock {
            fd,
            gen,
            flags,
            backoff: 0,
            countdown: 0,
        }
    }
}

/// Stable storage for one `IORING_OP_SENDMSG` until its submit returns.
#[repr(C, align(32))]
struct MsgSlot {
    hdr: libc::msghdr,
    iov: libc::iovec,
    /// `cmsghdr` (16) + `u16` segment size, padded to `CMSG_SPACE(2)` = 24.
    cmsg: [u64; 3],
}

// (In this order: see `RxState`.)
#[repr(C, align(64))]
struct TxState {
    sqes: *mut Sqe,
    sq_mask: u32,
    sq_entries: u32,
    /// Kernel's consumed position as of the last `io_uring_enter`.
    sq_head: u32,
    /// Local tail; published to the kernel right before each enter.
    sq_tail: u32,
    arena: *mut u8,
    arena_cap: usize,
    arena_pos: usize,
    /// The addresses between which the caller's own memory lies that sends of
    /// the current batch are read from (`Ring::push_in_place`); 0..0: none.
    lent: std::ops::Range<usize>,
    slots: *mut MsgSlot,
    slots_cap: u32,
    slots_used: u32,
    // The second line.
    socks: Box<[TxSock]>,
    /// Tag of the train in each send slot of the current batch.
    slot_tags: Box<[u16]>,
    sends: u64,
    /// Caller's tag for the sends queued from now on (`Ring::set_send_tag`).
    tag: u16,
    /// `IOSQE_FIXED_FILE` or 0.
    file_flag: u8,
    /// A `SENDMSG` train was queued since the last `Ring::gso_scan`.
    gso_queued: bool,
    /// Sockets with a probe train in the current batch.
    probing: Vec<u16>,
}

impl TxState {
    #[inline]
    fn sq_free(&self) -> u32 {
        self.sq_entries - self.sq_tail.wrapping_sub(self.sq_head)
    }

    #[inline]
    fn sq_pending(&self) -> u32 {
        self.sq_tail.wrapping_sub(self.sq_head)
    }

    /// Caller must have checked `sq_free() > 0`.
    #[inline]
    fn push_sqe(&mut self, sqe: Sqe) {
        debug_assert!(self.sq_free() > 0);
        // SAFETY: the index is masked into the SQE array (`sq_entries`
        // entries, mapped for the ring's lifetime), and the entry is not
        // visible to the kernel until the tail is published.
        unsafe {
            self.sqes
                .add((self.sq_tail & self.sq_mask) as usize)
                .write(sqe);
        }
        self.sq_tail = self.sq_tail.wrapping_add(1);
    }

    #[inline]
    fn sock(&self, id: SockId) -> Result<TxSock, PushError> {
        match self.socks.get(id.index()) {
            Some(s) if s.gen == id.gen() && s.flags & TX_ACTIVE != 0 => Ok(*s),
            _ => Err(PushError::InvalidSocket),
        }
    }

    /// Reserves arena space: returns the payload offset (64-byte aligned),
    /// with `ADDR_SPACE` bytes free in front of it when `named`.
    #[inline]
    fn alloc(&self, cap: usize, named: bool) -> Result<usize, PushError> {
        let lead = if named { ADDR_SPACE } else { 0 };
        let start = (self.arena_pos + lead + 63) & !63;
        if start + cap > self.arena_cap {
            return Err(if cap + 64 + ADDR_SPACE > self.arena_cap {
                PushError::TooLarge
            } else {
                PushError::ArenaFull
            });
        }
        Ok(start)
    }

    /// Queues one plain datagram: `len` bytes at `data`, in the arena or in
    /// `lent` memory. The caller checked SQ space.
    #[inline]
    fn queue_send(&mut self, idx: usize, s: TxSock, data: *mut u8, len: usize, addr: usize, alen: u32) {
        let name = if addr == NO_ADDR {
            0
        } else {
            // SAFETY: the address slot is inside the arena by `alloc`; the
            // pointer is only stored here.
            unsafe { self.arena.add(addr) as u64 }
        };
        self.push_sqe(Sqe {
            opcode: sys::OP_SEND,
            flags: self.file_flag | sys::IOSQE_CQE_SKIP_SUCCESS,
            ioprio: 0,
            fd: s.fd,
            off: name,
            addr: data as u64,
            len: len as u32,
            op_flags: (libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) as u32,
            // A datagram is at most 65,507 bytes: its length in the low
            // half, the caller's tag in the high half.
            user_data: ud(K_SEND, idx, s.gen, len as u32 | (self.tag as u32) << 16),
            buf_group: 0,
            personality: 0,
            addr_len: alen,
            addr3: 0,
            pad2: 0,
        });
        self.sends += 1;
    }

    /// Queues `len` bytes at `data` as a GSO train of `seg`-byte datagrams
    /// (the last may be shorter). Caller checked: `len > seg > 0`, at most
    /// `MAX_GSO_SEGMENTS` segments, and (by `reserve(.., true)`) either a
    /// free slot and one SQ entry, or, for a socket that has GSO switched
    /// off, an SQ entry per segment.
    #[allow(clippy::too_many_arguments)]
    fn queue_gso(
        &mut self,
        idx: usize,
        s: TxSock,
        data: *mut u8,
        len: usize,
        seg: usize,
        addr: usize,
        alen: u32,
    ) {
        if s.flags & TX_GSO_OFF != 0
            && (self.slots_used >= self.slots_cap || !self.gso_probe(idx))
        {
            let mut o = 0;
            while o < len {
                let n = seg.min(len - o);
                self.queue_send(idx, s, data.wrapping_add(o), n, addr, alen);
                o += n;
            }
            return;
        }
        let slot_idx = self.slots_used;
        self.slots_used += 1;
        self.slot_tags[slot_idx as usize] = self.tag;
        // SAFETY: `slot_idx < slots_cap` (checked by the caller), the slot
        // array lives as long as the ring, and all-zero is a valid `msghdr`.
        // The slot and the bytes it points to stay untouched until the
        // submit that consumes this SQE has returned (see `Ring::after_enter`).
        let slot = unsafe {
            let slot = self.slots.add(slot_idx as usize);
            let mut hdr: libc::msghdr = std::mem::zeroed();
            if addr != NO_ADDR {
                hdr.msg_name = self.arena.add(addr).cast();
                hdr.msg_namelen = alen;
            }
            hdr.msg_iov = ptr::addr_of_mut!((*slot).iov);
            hdr.msg_iovlen = 1;
            hdr.msg_control = ptr::addr_of_mut!((*slot).cmsg).cast();
            hdr.msg_controllen = 24;
            ptr::addr_of_mut!((*slot).hdr).write(hdr);
            ptr::addr_of_mut!((*slot).iov).write(libc::iovec {
                iov_base: data.cast(),
                iov_len: len,
            });
            // cmsghdr { cmsg_len = CMSG_LEN(2) = 18, level, type } + u16.
            let level_type = (sys::SOL_UDP as u32 as u64) | ((sys::UDP_SEGMENT as u32 as u64) << 32);
            ptr::addr_of_mut!((*slot).cmsg).write([18, level_type, seg as u64]);
            slot
        };
        self.gso_queued = true;
        self.push_sqe(Sqe {
            opcode: sys::OP_SENDMSG,
            flags: self.file_flag | sys::IOSQE_CQE_SKIP_SUCCESS,
            ioprio: 0,
            fd: s.fd,
            off: 0,
            addr: slot as u64,
            len: 1,
            op_flags: (libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) as u32,
            user_data: ud(K_SEND_GSO, idx, s.gen, slot_idx | ((len as u32) << 16)),
            buf_group: 0,
            personality: 0,
            addr_len: 0,
            addr3: 0,
            pad2: 0,
        });
        self.sends += 1;
    }

    /// For a socket that has GSO off: is this train the one that tries GSO
    /// again? At most one per socket and batch.
    fn gso_probe(&mut self, idx: usize) -> bool {
        let t = &mut self.socks[idx];
        if t.flags & (TX_GSO_PINNED | TX_PROBE) != 0 {
            return false;
        }
        if t.countdown > 0 {
            t.countdown -= 1;
            return false;
        }
        if self.probing.len() == PROBING_CAP {
            return false;
        }
        t.flags |= TX_PROBE;
        self.probing.push(idx as u16);
        true
    }

    /// `train`: the reservation may be committed as a GSO train, so it
    /// must hold what a train needs: a send slot, or, on a socket that
    /// splits its trains, a queue entry per segment. A plain datagram
    /// needs one queue entry and nothing else.
    fn reserve(
        &mut self,
        sock: SockId,
        dst: Option<SocketAddr>,
        cap: usize,
        train: bool,
    ) -> Result<SendBuf<'_>, PushError> {
        let s = self.sock(sock)?;
        if cap > MAX_UDP_PAYLOAD {
            return Err(PushError::TooLarge);
        }
        let split = train && s.flags & TX_GSO_OFF != 0;
        let need = if split { MAX_GSO_SEGMENTS as u32 } else { 1 };
        if self.sq_free() < need {
            return Err(PushError::SqFull);
        }
        if train && !split && self.slots_used >= self.slots_cap {
            return Err(PushError::SlotsFull);
        }
        let off = self.alloc(cap, dst.is_some())?;
        let (addr, alen) = match dst {
            Some(a) => {
                let at = off - ADDR_SPACE;
                // SAFETY: `alloc(.., true)` left `ADDR_SPACE` (32) bytes in
                // front of `off`, inside the arena; 28 are written at most.
                let alen = unsafe { encode_addr(&a, self.arena.add(at)) };
                (at, alen)
            }
            None => (NO_ADDR, 0),
        };
        Ok(SendBuf {
            tx: self,
            idx: sock.index(),
            s,
            off,
            cap,
            addr,
            alen,
            train,
        })
    }

    fn push_send(
        &mut self,
        sock: SockId,
        dst: Option<SocketAddr>,
        bytes: &[u8],
    ) -> Result<(), PushError> {
        let mut buf = self.reserve(sock, dst, bytes.len(), false)?;
        buf.copy_from_slice(bytes);
        buf.commit_inner(bytes.len(), true);
        Ok(())
    }

    /// See [`Ring::push_in_place`].
    ///
    /// # Safety
    /// As there.
    #[inline]
    unsafe fn push_in_place(
        &mut self,
        sock: SockId,
        dst: SocketAddr,
        bytes: &[u8],
        segment: usize,
    ) -> Result<(), PushError> {
        let len = bytes.len();
        if len > MAX_UDP_PAYLOAD {
            return Err(PushError::TooLarge);
        }
        if segment == 0 || len.div_ceil(segment) > MAX_GSO_SEGMENTS {
            return Err(PushError::InvalidGso);
        }
        // Room for the address, and none behind it for the bytes.
        let buf = self.reserve(sock, Some(dst), 0, len > segment)?;
        let SendBuf { tx, idx, s, off, addr, alen, .. } = buf;
        tx.arena_pos = off;
        // The kernel only reads there.
        let data = bytes.as_ptr().cast_mut();
        let start = data as usize;
        tx.lent = if tx.lent.is_empty() {
            start..start + len
        } else {
            tx.lent.start.min(start)..tx.lent.end.max(start + len)
        };
        if len > segment {
            tx.queue_gso(idx, s, data, len, segment, addr, alen);
        } else {
            tx.queue_send(idx, s, data, len, addr, alen);
        }
        Ok(())
    }

    fn push_send_gso(
        &mut self,
        sock: SockId,
        dst: Option<SocketAddr>,
        bytes: &[u8],
        segment: usize,
    ) -> Result<(), PushError> {
        if segment == 0 || bytes.len().div_ceil(segment) > MAX_GSO_SEGMENTS {
            return Err(PushError::InvalidGso);
        }
        let mut buf = self.reserve(sock, dst, bytes.len(), bytes.len() > segment)?;
        buf.copy_from_slice(bytes);
        buf.commit_gso(bytes.len(), segment)
    }
}

/// Space reserved in the ring's send arena for one datagram or one GSO
/// train, written in place (for example by `Session::poll_transmit`) and
/// then committed. Dropping it without committing queues nothing.
///
/// Derefs to the reserved `[u8]`.
pub struct SendBuf<'a> {
    tx: &'a mut TxState,
    idx: usize,
    s: TxSock,
    off: usize,
    cap: usize,
    addr: usize,
    alen: u32,
    /// Reserved with what a GSO train needs.
    train: bool,
}

impl SendBuf<'_> {
    #[inline]
    fn commit_inner(self, len: usize, allow_empty: bool) {
        if len == 0 && !allow_empty {
            return;
        }
        let tx = self.tx;
        tx.arena_pos = self.off + len;
        // SAFETY: inside the arena, by `alloc`.
        let data = unsafe { tx.arena.add(self.off) };
        tx.queue_send(self.idx, self.s, data, len, self.addr, self.alen);
    }

    /// Queues the first `len` bytes as one datagram. `len == 0` queues
    /// nothing. Cannot fail for `len <= self.len()`.
    #[inline]
    pub fn commit(self, len: usize) -> Result<(), PushError> {
        if len > self.cap {
            return Err(PushError::TooLarge);
        }
        self.commit_inner(len, false);
        Ok(())
    }

    /// Queues the first `len` bytes as a GSO train: datagrams of `segment`
    /// bytes each, the last possibly shorter, in one kernel send. Cannot
    /// fail for valid arguments (`segment > 0`, `len <= self.len()`, at most
    /// [`MAX_GSO_SEGMENTS`] segments) on a buffer from [`Ring::reserve`].
    /// On one from [`Ring::reserve_datagram`] more than one segment is
    /// [`PushError::InvalidGso`].
    #[inline]
    pub fn commit_gso(self, len: usize, segment: usize) -> Result<(), PushError> {
        if len > self.cap || segment == 0 || len.div_ceil(segment) > MAX_GSO_SEGMENTS {
            return Err(PushError::InvalidGso);
        }
        if len <= segment {
            self.commit_inner(len, false);
            return Ok(());
        }
        if !self.train {
            return Err(PushError::InvalidGso);
        }
        let tx = self.tx;
        tx.arena_pos = self.off + len;
        // SAFETY: inside the arena, by `alloc`.
        let data = unsafe { tx.arena.add(self.off) };
        tx.queue_gso(self.idx, self.s, data, len, segment, self.addr, self.alen);
        Ok(())
    }
}

impl std::ops::Deref for SendBuf<'_> {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        // SAFETY: `off..off+cap` is inside the arena (`alloc`), initialised
        // (the mapping is zero-filled), and exclusively ours: the arena is
        // only reachable through `TxState`, which this value borrows mutably.
        unsafe { std::slice::from_raw_parts(self.tx.arena.add(self.off), self.cap) }
    }
}

impl std::ops::DerefMut for SendBuf<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `deref`. The kernel does not read this range: no SQE
        // points at it until `commit`, and SQEs of earlier submits completed
        // inside their `io_uring_enter` (`MSG_DONTWAIT`, see module docs).
        unsafe { std::slice::from_raw_parts_mut(self.tx.arena.add(self.off), self.cap) }
    }
}

/// The send half of a [`Ring`] from [`Ring::split`].
pub struct Tx<'r> {
    tx: &'r mut TxState,
}

impl Tx<'_> {
    /// See [`Ring::push_send`].
    #[inline]
    pub fn push_send(&mut self, sock: SockId, bytes: &[u8]) -> Result<(), PushError> {
        self.tx.push_send(sock, None, bytes)
    }
    /// See [`Ring::push_send_to`].
    #[inline]
    pub fn push_send_to(
        &mut self,
        sock: SockId,
        addr: SocketAddr,
        bytes: &[u8],
    ) -> Result<(), PushError> {
        self.tx.push_send(sock, Some(addr), bytes)
    }
    /// See [`Ring::push_send_gso`].
    #[inline]
    pub fn push_send_gso(
        &mut self,
        sock: SockId,
        addr: Option<SocketAddr>,
        bytes: &[u8],
        segment: usize,
    ) -> Result<(), PushError> {
        self.tx.push_send_gso(sock, addr, bytes, segment)
    }
    /// See [`Ring::reserve`].
    #[inline]
    pub fn reserve(
        &mut self,
        sock: SockId,
        addr: Option<SocketAddr>,
        cap: usize,
    ) -> Result<SendBuf<'_>, PushError> {
        self.tx.reserve(sock, addr, cap, true)
    }
    /// See [`Ring::reserve_datagram`].
    #[inline]
    pub fn reserve_datagram(
        &mut self,
        sock: SockId,
        addr: Option<SocketAddr>,
        cap: usize,
    ) -> Result<SendBuf<'_>, PushError> {
        self.tx.reserve(sock, addr, cap, false)
    }
    /// Free submission-queue entries.
    #[inline]
    pub fn sq_free(&self) -> usize {
        self.tx.sq_free() as usize
    }
    /// See [`Ring::set_send_tag`].
    #[inline]
    pub fn set_send_tag(&mut self, tag: u16) {
        self.tx.tag = tag;
    }
}

// ---------------------------------------------------------------------------
// Receive half
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct RxSock {
    token: u64,
    gen: u32,
    state: u8,
    want: u8,
    arm: u8,
    /// The receive has brought something since it was armed.
    fed: bool,
}

// What every wake-up reads comes first and fills two cache lines: a thread that
// wakes up finds it out of the nearest caches.
#[repr(C, align(64))]
struct RxState {
    cqes: *mut Cqe,
    cq_khead: *const AtomicU32,
    cq_ktail: *const AtomicU32,
    pool: *mut u8,
    /// Provided-buffer ring (null in legacy mode).
    bring: *mut sys::BufEntry,
    cq_mask: u32,
    /// Local head; published to the kernel at the end of each batch.
    cq_head: u32,
    cq_tail: u32,
    buf_len: u32,
    buf_count: u32,
    bmask: u16,
    btail: u16,
    // The second line.
    socks: Box<[RxSock]>,
    /// For sockets that receive trains.
    trains: Option<Box<trains::Trains>>,
    cqes_reaped: u64,
    datagrams: u64,
    /// The timer of `kept`, whether its poll is armed, and whether it has
    /// gone off.
    alarm: Option<RawFd>,
    alarm_armed: bool,
    alarm_rang: bool,
    /// There has been one: its completions may still be in the queue.
    has_alarm: bool,
    /// Something for `Ring::housekeeping` to do before the next enter.
    hk: bool,
    bdirty: bool,
    wake_armed: bool,
    /// A watched socket became readable ([`Ring::take_readable`]).
    readable: bool,
    /// Buffer lent out by the last `Event::Recv`, or `HELD_TRAIN`.
    held: u32,
    // The rest.
    cq_entries: u32,
    /// Multishot requests the kernel holds (receives + wake and timer polls).
    multishots: u32,
    wakes: u64,
    wake: Option<Arc<WakeShared>>,
    /// Legacy mode: buffers waiting for a `PROVIDE_BUFFERS` SQE.
    legacy_pending: Vec<u16>,
    /// Sockets whose multishot receive must be (re-)armed: first the `left`
    /// that were listed at the last submit and not armed, then those whose
    /// receive has ended since, in that order (see [`RxState::line_up`]).
    rearm: Vec<u16>,
    left: usize,
    /// The list has changed since it was put in order.
    unsorted: bool,
    /// Room to put them in order.
    lined_up: Vec<u16>,
    /// `enobufs` when all receives were last armed.
    enobufs_then: u64,
    /// The ring's ordinary buffers, and those for trains, have run out in this
    /// submit.
    dry: [bool; 2],
    /// Destinations of the refused trains in the queue, oldest first (one
    /// per `K_GSO_RESENT` completion flagged `RESENT_HAS_ADDR`).
    refused_addrs: VecDeque<SocketAddr>,
    send_errors: u64,
    enobufs: u64,
}

impl RxState {
    #[inline]
    fn refresh_tail(&mut self) -> u32 {
        // SAFETY: `cq_ktail` points into the ring mapping, alive as long as
        // the ring. The kernel is the only writer.
        self.cq_tail = unsafe { (*self.cq_ktail).load(Ordering::Acquire) };
        self.cq_tail.wrapping_sub(self.cq_head)
    }

    #[inline]
    fn recycle(&mut self, bid: u16) {
        if self.bring.is_null() {
            // Capacity is `buf_count` and each buffer is out at most once.
            self.legacy_pending.push(bid);
            self.hk = true;
            return;
        }
        // SAFETY: the index is masked into the buffer ring (`bmask + 1`
        // entries, mapped for the ring's lifetime). Entries between the
        // kernel's head and our unpublished tail are ours to write. The
        // fields are written one by one so that entry 0's `resv`, which is
        // the ring's shared `tail`, is never touched here.
        unsafe {
            let e = self.bring.add((self.btail & self.bmask) as usize);
            ptr::addr_of_mut!((*e).addr)
                .write(self.pool.add(bid as usize * self.buf_len as usize) as u64);
            ptr::addr_of_mut!((*e).len).write(self.buf_len);
            ptr::addr_of_mut!((*e).bid).write(bid);
        }
        self.btail = self.btail.wrapping_add(1);
        self.bdirty = true;
    }

    /// Publishes the consumed CQ position and recycled buffers. Two atomic
    /// stores, no syscall.
    #[inline(always)]
    fn publish(&mut self) {
        if self.held != NO_BUF {
            self.put_down();
        }
        // SAFETY: `cq_khead` points into the ring mapping; we are the only
        // writer of the CQ head.
        unsafe { (*self.cq_khead).store(self.cq_head, Ordering::Release) };
        if let Some(t) = self.trains.as_mut() {
            rare();
            t.publish();
        }
        if self.bdirty {
            self.bdirty = false;
            // SAFETY: the buffer ring's tail is the `u16` at byte 14 of its
            // first entry (2-byte aligned inside a page-aligned mapping). We
            // are its only writer; the kernel reads it with acquire
            // semantics, which the release store pairs with.
            unsafe {
                let tail = self
                    .bring
                    .cast::<u8>()
                    .add(sys::BUF_RING_TAIL_OFF)
                    .cast::<AtomicU16>();
                (*tail).store(self.btail, Ordering::Release);
            }
        }
    }

    /// The datagram lent out last is no longer in use. What is left of its
    /// train stays.
    #[inline]
    fn put_down(&mut self) {
        if self.held != HELD_TRAIN {
            let bid = self.held as u16;
            self.held = NO_BUF;
            self.recycle(bid);
        } else {
            rare();
            if !self.train_goes_on() {
                self.train_over();
            }
        }
    }

    /// Puts the listed sockets in the order in which they are armed.
    ///
    /// When the buffers have run out, the receives that ended for want of one
    /// are armed again, and the first few take what has come back since: one
    /// socket with enough waiting takes all of it. So those that got nothing
    /// the last time come first, the one that has waited longest at their
    /// head, and those that got something behind them. Sockets that always
    /// have more then take turns, and none waits for more than a turn of each
    /// of the others.
    ///
    /// Those that have been struck off leave the list here.
    fn line_up(&mut self) {
        if !std::mem::take(&mut self.unsorted) {
            return;
        }
        // (What has ended since was armed before those that are left, and so
        // stood ahead of them.)
        let (left, ended) = self.rearm.split_at(self.left);
        self.lined_up.clear();
        for (part, fed) in [(ended, false), (left, false), (left, true), (ended, true)] {
            let socks = &self.socks;
            let due = |s: &RxSock| s.arm == ARM_LISTED && s.fed == fed;
            let part = part.iter().filter(|&&idx| due(&socks[idx as usize]));
            self.lined_up.extend(part);
        }
        std::mem::swap(&mut self.rearm, &mut self.lined_up);
        self.left = self.rearm.len();
        if self.left != self.lined_up.len() {
            for &idx in &self.lined_up {
                let s = &mut self.socks[idx as usize];
                if s.arm == ARM_STRUCK {
                    s.arm = ARM_IDLE;
                }
            }
        }
    }

    /// Whether the end of a receive is among the first `most` completions. It
    /// is armed again only once the caller has taken that.
    #[cold]
    fn has_ended(&self, most: u32) -> bool {
        let waiting = self.cq_tail.wrapping_sub(self.cq_head).min(most);
        (0..waiting).any(|k| {
            let at = (self.cq_head.wrapping_add(k) & self.cq_mask) as usize;
            // SAFETY: masked into the array; the kernel has published every
            // entry before the tail.
            let cqe = unsafe { *self.cqes.add(at) };
            cqe.flags & sys::CQE_F_MORE == 0
                && matches!(
                    cqe.user_data >> 56,
                    K_RECV | K_RECVMSG | K_TRAIN | K_POLL
                )
        })
    }

    /// Notes which buffers have run out, from the completions behind `from`.
    fn look_for_dry(&mut self, from: u32) {
        self.refresh_tail();
        let mut pos = from;
        while pos != self.cq_tail {
            // SAFETY: masked into the array, and published by the kernel. (The
            // head has not passed `from`, which was the tail.)
            let cqe = unsafe { *self.cqes.add((pos & self.cq_mask) as usize) };
            pos = pos.wrapping_add(1);
            if cqe.res == -libc::ENOBUFS {
                match cqe.user_data >> 56 {
                    K_RECV | K_RECVMSG => self.dry[0] = true,
                    K_TRAIN => self.dry[1] = true,
                    _ => {}
                }
            }
        }
    }

    /// Bookkeeping for the end of a multishot receive on socket `idx`.
    fn recv_ended(&mut self, idx: usize, errno: i32) -> bool {
        self.multishots = self.multishots.saturating_sub(1);
        let s = &mut self.socks[idx];
        s.arm = ARM_IDLE;
        if s.state == RX_CLOSING {
            // `Ring::release_closed` takes it from here.
            self.hk = true;
            return false;
        }
        let rearm = s.state == RX_ACTIVE
            && s.want != WANT_NONE
            && !matches!(
                errno,
                libc::ECANCELED
                    | libc::EBADF
                    | libc::ENOTSOCK
                    | libc::EINVAL
                    | libc::EOPNOTSUPP
                    | libc::EFAULT
            );
        if rearm {
            s.arm = ARM_LISTED;
            self.rearm.push(idx as u16);
            self.unsorted = true;
            self.hk = true;
        } else {
            s.want = WANT_NONE;
        }
        rearm
    }
}

/// Called where hardly any completion leads, so that what it leads to lies
/// out of the way of what they all run.
///
/// Trains count as rare too, though a socket that is armed for them may hear
/// nothing else. With their code in between, a datagram that woke a ring
/// without them took 1,884 cycles outside the kernel instead of 1,674 (medians
/// of 72 runs, Zen 5, Linux 7.3, 26 December 2026). Out of the way it takes no
/// more than before (1,660 against 1,666, 144 runs), and a datagram of a train
/// takes 6 cycles more, 129 instead of 123.
#[cold]
#[inline]
fn rare() {}

/// Iterator over the completions currently in the ring, from
/// [`Ring::completions`] or [`Ring::split`].
///
/// This is a lending iterator: each [`Event`] borrows it, so a received
/// datagram cannot outlive the call to `next` that follows it. Dropping the
/// iterator (even mid-way) returns the buffers seen so far to the kernel
/// with two atomic stores; unseen completions stay queued.
pub struct Completions<'r> {
    rx: &'r mut RxState,
}

impl Completions<'_> {
    /// Completions waiting, as of a look at the kernel's end of the queue.
    pub(crate) fn waiting(&mut self) -> usize {
        let n = self.rx.refresh_tail() as usize;
        self.rx.look_at_trains();
        n
    }

    /// The connection id (bytes 4 to 8) in the datagram that completion `k`
    /// from here brought with its address
    /// ([`arm_recv_from`](Ring::arm_recv_from)); 0 if it is too short or the
    /// completion is something else, `None` behind the last one known.
    #[inline]
    pub(crate) fn conn_id(&self, k: usize) -> Option<u32> {
        let rx = &*self.rx;
        if k >= rx.cq_tail.wrapping_sub(rx.cq_head) as usize {
            return None;
        }
        // SAFETY: as in `next`: the entry lies in `head..tail`.
        let cqe = unsafe { *rx.cqes.add((rx.cq_head.wrapping_add(k as u32) & rx.cq_mask) as usize) };
        let bid = cqe.flags >> sys::CQE_BUFFER_SHIFT;
        if cqe.user_data >> 56 == K_TRAIN {
            return Some(rx.train_conn_id(cqe));
        }
        if cqe.user_data >> 56 != K_RECVMSG
            || cqe.flags & sys::CQE_F_BUFFER == 0
            || cqe.res < (RECVMSG_OVERHEAD + 8) as i32
            || bid >= rx.buf_count
        {
            return Some(0);
        }
        // SAFETY: as in `next`: `bid` is a buffer of the pool, the kernel
        // wrote at least this far into it, and it is ours until this
        // completion has been taken.
        let at = unsafe { rx.pool.add(bid as usize * rx.buf_len as usize + RECVMSG_OVERHEAD + 4) };
        Some(u32::from_be_bytes(unsafe { at.cast::<[u8; 4]>().read() }))
    }

    /// The next completion, or `None` when the queue is empty.
    #[allow(clippy::should_implement_trait)]
    #[inline]
    pub fn next(&mut self) -> Option<Event<'_>> {
        if self.rx.held == HELD_TRAIN {
            rare();
            if self.rx.train_goes_on() {
                return self.rx.next_of_train();
            }
            self.rx.train_over();
        }
        self.next_completion()
    }

    /// What follows the datagram that [`next`](Self::next) has just returned
    /// in its train ([`Ring::arm_recv_trains`]), in one piece, and the length
    /// of each datagram in it; the last may be shorter. They come from the
    /// same address on the same socket, and `next` goes on behind them.
    ///
    /// `None` if nothing does, or if the kernel cut the message short.
    ///
    /// For a loop over many datagrams that has no use for an [`Event`] of
    /// each, or that sends the train on as one.
    pub fn rest_of_train(&mut self) -> Option<(&mut [u8], usize)> {
        self.rx.rest_of_train()
    }

    fn next_completion(&mut self) -> Option<Event<'_>> {
        let rx = &mut *self.rx;
        if rx.held != NO_BUF {
            rx.put_down();
        }
        loop {
            if rx.cq_head == rx.cq_tail && rx.refresh_tail() == 0 {
                return None;
            }
            // SAFETY: the index is masked into the CQE array (mapped for the
            // ring's lifetime). Entries in `head..tail` were fully written
            // by the kernel before it published `tail` (acquire load above)
            // and are not rewritten until we publish a head beyond them.
            let Cqe {
                user_data,
                res,
                flags,
            } = unsafe { *rx.cqes.add((rx.cq_head & rx.cq_mask) as usize) };
            rx.cq_head = rx.cq_head.wrapping_add(1);
            rx.cqes_reaped += 1;
            let kind = user_data >> 56;
            let gen = (user_data >> 48) as u8;
            let idx = ((user_data >> 32) & 0xffff) as usize;
            let aux = user_data as u32;
            match kind {
                K_RECV | K_RECVMSG => {
                    let Some(s) = rx.socks.get_mut(idx) else {
                        continue;
                    };
                    let bid = if flags & sys::CQE_F_BUFFER != 0 {
                        s.fed = true;
                        flags >> sys::CQE_BUFFER_SHIFT
                    } else {
                        NO_BUF
                    };
                    let s = *s;
                    let stale = s.gen as u8 != gen;
                    let mut rearmed = false;
                    if flags & sys::CQE_F_MORE == 0 && !stale {
                        rare();
                        rearmed = rx.recv_ended(idx, if res < 0 { -res } else { 0 });
                    }
                    if stale || s.state != RX_ACTIVE {
                        rare();
                        if bid < rx.buf_count {
                            rx.recycle(bid as u16);
                        }
                        continue;
                    }
                    let sock = SockId::new(idx, s.gen);
                    if res < 0 {
                        rare();
                        // A failed receive never carries a buffer.
                        match -res {
                            libc::ENOBUFS => rx.enobufs += 1,
                            libc::ECANCELED => {}
                            errno => {
                                return Some(Event::RecvError {
                                    sock,
                                    token: s.token,
                                    errno,
                                    rearmed,
                                })
                            }
                        }
                        continue;
                    }
                    if bid >= rx.buf_count {
                        rare();
                        if kind == K_RECV && res == 0 {
                            // An empty datagram on a connected socket: the
                            // kernel reports it without a buffer (and has
                            // ended the multishot; `recv_ended` above has
                            // listed the re-arm).
                            rx.datagrams += 1;
                            return Some(Event::Recv {
                                sock,
                                token: s.token,
                                addr: None,
                                data: &mut [],
                                truncated: false,
                            });
                        }
                        continue;
                    }
                    let buf_len = rx.buf_len as usize;
                    let total = (res as usize).min(buf_len);
                    // SAFETY: `bid < buf_count`, so the buffer lies inside
                    // the pool mapping.
                    let base = unsafe { rx.pool.add(bid as usize * buf_len) };
                    let (off, len, addr, truncated) = if kind == K_RECV {
                        // `MSG_TRUNC` on the receive makes `res` the length
                        // of the datagram, not of what was copied.
                        (0, total, None, res as usize > buf_len)
                    } else {
                        if total < RECVMSG_OVERHEAD {
                            rare();
                            rx.recycle(bid as u16);
                            continue;
                        }
                        // SAFETY: the kernel wrote `total >= 44` bytes: a
                        // 16-byte `io_uring_recvmsg_out` then the 28-byte
                        // name slot. The pool is page-aligned and buffers
                        // are a multiple of 8 bytes, so the `u32` reads are
                        // aligned.
                        let (namelen, payloadlen, mflags) = unsafe {
                            let h = base.cast::<u32>();
                            (h.read(), h.add(2).read(), h.add(3).read())
                        };
                        // SAFETY: bytes 16..44 of the buffer (checked above).
                        let addr = unsafe { decode_addr(base.add(RECVMSG_OUT_LEN), namelen) };
                        let avail = total - RECVMSG_OVERHEAD;
                        (
                            RECVMSG_OVERHEAD,
                            (payloadlen as usize).min(avail),
                            addr,
                            mflags & libc::MSG_TRUNC as u32 != 0,
                        )
                    };
                    rx.held = bid;
                    rx.datagrams += 1;
                    // SAFETY: `off + len <= buf_len`, inside buffer `bid`.
                    // The kernel handed the buffer to us with this CQE and
                    // does not touch it again until it is put back on the
                    // buffer ring, which only happens in the next call to
                    // `next` or in `Drop` (`rx.held`). Both need `&mut
                    // self`, which the returned borrow excludes; so the
                    // slice is exclusive and alive for its whole lifetime.
                    let data = unsafe { std::slice::from_raw_parts_mut(base.add(off), len) };
                    return Some(Event::Recv {
                        sock,
                        token: s.token,
                        addr,
                        data,
                        truncated,
                    });
                }
                K_TRAIN => {
                    rare();
                    match rx.train_arrived(Cqe { user_data, res, flags }) {
                        Arrived::Nothing => continue,
                        Arrived::Message => return rx.next_of_train(),
                        Arrived::Failed { sock, token, errno, rearmed } => {
                            return Some(Event::RecvError { sock, token, errno, rearmed });
                        }
                    }
                }
                K_SEND | K_SEND_GSO | K_GSO_RESENT => {
                    rare();
                    // Taken even when the event is not delivered, to keep
                    // the addresses in step with their completions.
                    let addr = if kind == K_GSO_RESENT && flags & RESENT_HAS_ADDR != 0 {
                        rx.refused_addrs.pop_front()
                    } else {
                        None
                    };
                    let Some(s) = rx.socks.get(idx).copied() else {
                        continue;
                    };
                    if res >= 0 || s.gen as u8 != gen || s.state == RX_FREE {
                        continue;
                    }
                    let sock = SockId::new(idx, s.gen);
                    // A train's tag is stamped into `flags` by
                    // `Ring::gso_scan` (which also rewrites them for
                    // `K_GSO_RESENT`); a datagram's is in its user data.
                    let train_tag = if flags & TAG_STAMPED != 0 {
                        (flags >> 16) as u16
                    } else {
                        NO_TAG
                    };
                    if kind == K_GSO_RESENT {
                        let resent = flags & RESENT_OK != 0;
                        return Some(if flags & RESENT_SOCKET_OFF != 0 {
                            Event::GsoDisabled {
                                sock,
                                token: s.token,
                                errno: -res,
                                resent,
                                tag: train_tag,
                            }
                        } else {
                            Event::GsoRefused {
                                sock,
                                token: s.token,
                                addr,
                                errno: -res,
                                resent,
                                bytes: aux >> 16,
                                tag: train_tag,
                            }
                        });
                    }
                    rx.send_errors += 1;
                    let (bytes, tag) = if kind == K_SEND_GSO {
                        (aux >> 16, train_tag)
                    } else {
                        (aux & 0xffff, (aux >> 16) as u16)
                    };
                    return Some(Event::SendError {
                        sock,
                        token: s.token,
                        errno: -res,
                        bytes,
                        tag,
                    });
                }
                K_POLL => {
                    rare();
                    let Some((errno, rearmed)) = rx.watch_fired(idx, gen, res, flags) else {
                        continue;
                    };
                    let s = rx.socks[idx];
                    return Some(Event::RecvError {
                        sock: SockId::new(idx, s.gen),
                        token: s.token,
                        errno,
                        rearmed,
                    });
                }
                K_WAKE => {
                    rare();
                    if flags & sys::CQE_F_MORE == 0 {
                        rx.multishots = rx.multishots.saturating_sub(1);
                        rx.wake_armed = false;
                        rx.hk = true;
                    }
                    if res < 0 {
                        continue;
                    }
                    rx.wakes += 1;
                    if let Some(w) = &rx.wake {
                        // Cleared before the caller looks at its queues, so
                        // a waker that finds `pending` set was seen.
                        // A swap, not a store: a store may stay in this
                        // core's store buffer while the caller reads its
                        // queue. A producer in between would queue work,
                        // find a wake pending and write nothing.
                        w.pending.swap(false, Ordering::AcqRel);
                    }
                    return Some(Event::Wake);
                }
                K_ALARM => {
                    rare();
                    rx.alarm_fired(res, flags);
                }
                _ => continue,
            }
        }
    }
}

impl Drop for Completions<'_> {
    fn drop(&mut self) {
        self.rx.publish();
    }
}

// `cqe.flags` of a `K_GSO_RESENT` completion (written by `Ring::gso_scan`).
/// The train was queued again as plain datagrams.
const RESENT_OK: u32 = 1 << 0;
/// The socket was switched to plain sends (else: this train only).
const RESENT_SOCKET_OFF: u32 = 1 << 1;
/// The train's destination is in `RxState::refused_addrs`.
const RESENT_HAS_ADDR: u32 = 1 << 2;
/// `cqe.flags` of any failed train (`K_SEND_GSO` or `K_GSO_RESENT`) that
/// `Ring::gso_scan` has seen: bits 16..32 hold the train's send tag. (The
/// kernel leaves the flags of a failed send at zero.)
const TAG_STAMPED: u32 = 1 << 3;

/// What the errno of a failed GSO train says, if it can be about GSO at
/// all. Anything else (`EAGAIN`, `ECONNREFUSED`, ...) fails plain datagrams
/// the same way and is reported as a send error.
#[derive(Clone, Copy, PartialEq)]
enum Refusal {
    /// About the kernel: `EOPNOTSUPP` / `ENOPROTOOPT` (no `UDP_SEGMENT`
    /// here).
    Socket,
    /// About this train on this path: `EMSGSIZE` (a segment does not fit
    /// the route's MTU; plain datagrams are fragmented instead) or `EINVAL`
    /// (the same from older kernels; also `SO_NO_CHECK` on the socket, or
    /// a destination that plain datagrams cannot reach either) or `EIO`
    /// (the route goes through IPsec or, on older kernels, a device
    /// without checksum offload). For a connected socket the path is the
    /// socket.
    Path,
}

#[inline]
fn gso_refusal(errno: i32) -> Option<Refusal> {
    match errno {
        libc::EMSGSIZE | libc::EINVAL | libc::EIO => Some(Refusal::Path),
        libc::EOPNOTSUPP | libc::ENOPROTOOPT => Some(Refusal::Socket),
        _ => None,
    }
}

/// Writes `addr` as a `sockaddr_in` / `sockaddr_in6` and returns its length.
///
/// # Safety
/// `out` must be valid for 28 bytes of writes.
#[inline]
unsafe fn encode_addr(addr: &SocketAddr, out: *mut u8) -> u32 {
    match *addr {
        SocketAddr::V4(a) => {
            out.cast::<libc::sockaddr_in>().write_unaligned(a.into());
            16
        }
        SocketAddr::V6(a) => {
            out.cast::<libc::sockaddr_in6>().write_unaligned(a.into());
            28
        }
    }
}

/// Reads a `sockaddr_in` / `sockaddr_in6` of `namelen` bytes.
///
/// # Safety
/// `p` must be valid for 28 bytes of reads.
#[inline(always)]
unsafe fn decode_addr(p: *const u8, namelen: u32) -> Option<SocketAddr> {
    let family = p.cast::<libc::sa_family_t>().read_unaligned() as i32;
    if family == libc::AF_INET && namelen >= 16 {
        let sa = p.cast::<libc::sockaddr_in>().read_unaligned();
        Some(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::from(sa.sin_addr.s_addr.to_ne_bytes()),
            u16::from_be(sa.sin_port),
        )))
    } else if family == libc::AF_INET6 && namelen >= 28 {
        let sa = p.cast::<libc::sockaddr_in6>().read_unaligned();
        Some(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::from(sa.sin6_addr.s6_addr),
            u16::from_be(sa.sin6_port),
            sa.sin6_flowinfo,
            sa.sin6_scope_id,
        )))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Ring
// ---------------------------------------------------------------------------

/// A deregistered socket the ring has not let go of yet.
///
/// Its descriptor (or fixed-file slot), its table slot and its generation
/// are released in two steps, so that nothing queued or completed can name a
/// socket that is gone or, worse, another socket that took its place:
///
/// 1. `sent == false`: SQEs naming it may still be unsubmitted (sends queued
///    before the deregistration, its receive arm) or its multishot receive
///    may still run. Ends when the submission queue is empty, the receive's
///    last completion has been taken and the kernel holds no overflowed
///    completions; `reap_to` is then set to the completion queue's tail.
/// 2. `sent == true`: completions up to `reap_to` may name it (send errors).
///    Ends when the caller has taken them all.
#[derive(Clone, Copy)]
struct Closing {
    idx: u16,
    sent: bool,
    reap_to: u32,
}

/// Most sends, and bytes of them, that may leave with a wait whose timer
/// only starts after them (kernels without `ENTER_ABS_TIMER`): a datagram or
/// two. They delay the timer by about what the system call to send them
/// first would cost.
const LATE_TIMER_SENDS: u32 = 2;
const LATE_TIMER_BYTES: usize = 4096;

/// Translates an [`Instant`] to `CLOCK_MONOTONIC`, the clock behind it on
/// Linux: one moment read on both.
#[derive(Clone, Copy)]
struct AbsClock {
    at: Instant,
    mono: Duration,
}

impl AbsClock {
    fn new() -> Option<Self> {
        let mut best: Option<(Duration, Self)> = None;
        for _ in 0..8 {
            let at = Instant::now();
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `ts` is a live, writable timespec.
            if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
                return None;
            }
            let gap = at.elapsed();
            let mono = Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32);
            if best.is_none_or(|(g, _)| gap < g) {
                best = Some((gap, Self { at, mono }));
            }
        }
        // `at` was read just before `mono`, so a deadline is named late by
        // that gap (tens of nanoseconds) and never early.
        best.map(|(_, c)| c)
    }

    #[inline]
    fn mono(&self, t: Instant) -> Duration {
        self.mono + t.saturating_duration_since(self.at)
    }
}

/// True when this process lives in a time namespace that shifts
/// `CLOCK_MONOTONIC`: the kernel takes an absolute io_uring timeout on its
/// own clock, not on the shifted one that this process reads.
fn monotonic_is_shifted() -> bool {
    std::fs::read_to_string("/proc/self/timens_offsets").is_ok_and(|s| {
        s.lines()
            .filter(|l| l.trim_start().starts_with("monotonic"))
            .any(|l| l.split_whitespace().skip(1).any(|v| v != "0"))
    })
}

/// The waits a [`Ring`] was asked for with a relative timeout: a test can
/// tell a thread that chose to sleep from one that was kept waiting.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Waits {
    pub(crate) last: Duration,
    /// The longest of those before the last.
    pub(crate) earlier: Duration,
    pub(crate) total: Duration,
    /// [`thread_sleeps`] while they lasted.
    pub(crate) sleeps: u64,
}

/// How often the calling thread has given its core away itself.
#[cfg(test)]
pub(crate) fn thread_sleeps() -> u64 {
    use crate::os::libc::lab as libc;
    // SAFETY: plain data, for which zeros are valid; the call fills it in.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        assert_eq!(libc::getrusage(libc::RUSAGE_THREAD, &raw mut usage), 0);
        usage.ru_nvcsw as u64
    }
}

/// A single-threaded `io_uring` instance for UDP sockets. See the module
/// docs for the model.
#[repr(C)]
pub struct Ring {
    // Declaration order is drop order: the ring fd closes before any memory
    // the kernel could still reference is unmapped (see `Drop`). And it is the
    // order in memory: what every wait reads comes first.
    fd: OwnedFd,
    /// The ring fd, or its registered index (`ENTER_REGISTERED_RING`).
    enter_fd: u32,
    enter_flags: u32,
    /// CQ tail before the first enter of the batch that `scan_armed` is
    /// about: its completions start here.
    scan_from: u32,
    /// [`thread_mark`] of the thread that enabled the ring.
    issuer: u64,
    sq_khead: *const AtomicU32,
    sq_ktail: *const AtomicU32,
    sq_kflags: *const AtomicU32,
    enters: u64,
    /// Enabled and bound to `issuer`.
    live: bool,
    /// [`Ring::shutdown`] has run: nothing is in flight and nothing can be
    /// started (`live` is false again, and `enable` refuses).
    shut: bool,
    /// A batch with GSO trains is being submitted: `gso_scan` runs when
    /// the kernel has taken all of it.
    scan_armed: bool,
    /// The kernel held overflowed completions while that batch was being
    /// submitted: completions of older batches may be among the new ones.
    scan_tainted: bool,
    defer_taskrun: bool,
    fixed_files: bool,
    want_registered_fd: bool,
    // The second line.
    /// See [`Ring::submit_and_wait_until`].
    kept: kept::Kept,
    /// Deregistered sockets the ring still holds (see `release_closed`).
    closing: Vec<Closing>,
    sqes_consumed: u64,
    tx: TxState,
    rx: RxState,
    // The rest.
    /// Set where the kernel can wait until a point in time
    /// (`ENTER_ABS_TIMER`): how to name that point.
    abs_clock: Option<AbsClock>,
    setup_flags: u32,
    features: u32,
    buffer_kind: BufferKind,
    /// Closing sockets whose receive must be cancelled.
    cancels: Vec<u16>,
    free_socks: Vec<u16>,
    next_sock: u32,
    #[cfg(test)]
    pub(crate) waits: Waits,
    /// So many enters from now on fail as if the kernel had no memory: it
    /// takes nothing from the queue then.
    #[cfg(test)]
    refused: u32,
    /// See [`Ring::set_send_batches`].
    many: Box<many::Many>,
    /// See [`Ring::set_train_buffers`].
    train_buffers: (u32, u32),
    /// See [`Ring::submit_and_wait_quiet`].
    quiet: quiet::Quiet,
    quiet_waits: u64,
    other_syscalls: u64,
    arms: u64,
    gso_fallbacks: u64,
    gso_refused: u64,
    gso_restored: u64,
    /// `msghdr` template for multishot `RECVMSG` (read by the kernel when
    /// the SQE is submitted; kept for the ring's lifetime).
    recvmsg_hdr: Box<libc::msghdr>,
    _ring_map: Mmap,
    _sqes_map: Mmap,
    pool_map: Option<Mmap>,
    bring_map: Option<Mmap>,
    arena_map: Option<Mmap>,
    slots_map: Option<Mmap>,
    _not_sync: PhantomData<Cell<()>>,
}

// SAFETY: every raw pointer in `Ring` refers to memory the ring itself owns
// (its mappings and boxes), nothing is thread-local, and the type is not
// `Sync`, so moving it moves exclusive access. The kernel-side issuer is
// bound by the first submit, and `enter_checked` rejects use from any other
// thread after that.
unsafe impl Send for Ring {}

impl Ring {
    /// Creates a ring after checking [`probe`]. Returns an
    /// [`io::ErrorKind::Unsupported`] error when `io_uring` cannot be used,
    /// so callers can fall back to the epoll engine.
    ///
    /// The ring is created disabled. The first [`Ring::submit_and_wait`]
    /// enables it and binds it to the calling thread; until then it may be
    /// set up (sockets registered, receives armed, sends queued) on any one
    /// thread and moved.
    pub fn new(cfg: &Config) -> io::Result<Ring> {
        probe()?;
        Ok(Ring::create(cfg)?)
    }

    fn create(cfg: &Config) -> Result<Ring, ProbeError> {
        if !LAID_OUT {
            return Err(ProbeError::Missing(
                "support for systems other than 64-bit little-endian ones",
            ));
        }
        // At least 2 x MAX_GSO_SEGMENTS, so a socket with GSO switched off can
        // always queue a whole train after a flush.
        let sq_want = cfg.sq_entries.clamp(128, 32_768).next_power_of_two();
        let cq_want = cfg.cq_entries.clamp(sq_want, 65_536).next_power_of_two();
        let buf_count = cfg.recv_buffers.clamp(1, 32_768).next_power_of_two();
        let buf_len = (cfg.recv_buffer_len.clamp(64, 1 << 20) + 7) & !7;
        let max_socks = cfg.max_sockets.clamp(1, 65_536) as usize;
        let slots_cap = cfg.send_slots.clamp(1, 65_536);
        let arena_cap = cfg.send_arena_bytes.clamp(4096, 1 << 30);

        let base = sys::SETUP_CQSIZE
            | sys::SETUP_CLAMP
            | sys::SETUP_SUBMIT_ALL
            | sys::SETUP_SINGLE_ISSUER
            | sys::SETUP_R_DISABLED
            | sys::SETUP_TASKRUN_FLAG;
        let attempts = [
            (sys::SETUP_DEFER_TASKRUN | sys::SETUP_NO_SQARRAY, true),
            (sys::SETUP_DEFER_TASKRUN, true),
            (sys::SETUP_COOP_TASKRUN | sys::SETUP_NO_SQARRAY, false),
            (sys::SETUP_COOP_TASKRUN, false),
        ];
        let mut p = sys::Params::default();
        let mut raw = -libc::EINVAL;
        for (extra, defer) in attempts {
            if defer && !cfg.defer_taskrun {
                continue;
            }
            p = sys::Params {
                cq_entries: cq_want,
                flags: base | extra,
                ..sys::Params::default()
            };
            raw = sys::setup(sq_want, &mut p);
            // EINVAL: this kernel does not know one of the flags.
            if raw != -libc::EINVAL {
                break;
            }
        }
        if raw < 0 {
            return Err(ProbeError::Setup(-raw));
        }
        // SAFETY: `raw` is a descriptor `io_uring_setup` just returned to us.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        for (bit, name) in [
            (sys::FEAT_SINGLE_MMAP, "IORING_FEAT_SINGLE_MMAP"),
            (sys::FEAT_NODROP, "IORING_FEAT_NODROP"),
            (sys::FEAT_EXT_ARG, "IORING_FEAT_EXT_ARG"),
            (sys::FEAT_CQE_SKIP, "IORING_FEAT_CQE_SKIP"),
        ] {
            if p.features & bit == 0 {
                return Err(ProbeError::Missing(name));
            }
        }
        let no_sqarray = p.flags & sys::SETUP_NO_SQARRAY != 0;
        let (sq_entries, cq_entries) = (p.sq_entries, p.cq_entries);
        if !sq_entries.is_power_of_two() || !cq_entries.is_power_of_two() {
            return Err(ProbeError::Missing("power-of-two ring sizes"));
        }
        let os = |e: io::Error| ProbeError::Setup(e.raw_os_error().unwrap_or(libc::ENOMEM));
        let sq_sz = if no_sqarray {
            0
        } else {
            p.sq_off.array as usize + sq_entries as usize * 4
        };
        let cq_sz = p.cq_off.cqes as usize + cq_entries as usize * std::mem::size_of::<Cqe>();
        let ring_map = Mmap::ring(fd.as_raw_fd(), sq_sz.max(cq_sz), sys::OFF_SQ_RING).map_err(os)?;
        let sqes_map = Mmap::ring(
            fd.as_raw_fd(),
            sq_entries as usize * std::mem::size_of::<Sqe>(),
            sys::OFF_SQES,
        )
        .map_err(os)?;
        let rp = ring_map.ptr();
        // SAFETY: the offsets come from the kernel and lie inside the
        // mapping it sized (`ring_map`); the `u32` fields are 4-byte
        // aligned in a page-aligned mapping.
        let (sq_khead, sq_ktail, sq_kflags, cq_khead, cq_ktail, cqes, sq_mask, cq_mask) = unsafe {
            (
                rp.add(p.sq_off.head as usize).cast::<AtomicU32>().cast_const(),
                rp.add(p.sq_off.tail as usize).cast::<AtomicU32>().cast_const(),
                rp.add(p.sq_off.flags as usize).cast::<AtomicU32>().cast_const(),
                rp.add(p.cq_off.head as usize).cast::<AtomicU32>().cast_const(),
                rp.add(p.cq_off.tail as usize).cast::<AtomicU32>().cast_const(),
                rp.add(p.cq_off.cqes as usize).cast::<Cqe>(),
                rp.add(p.sq_off.ring_mask as usize).cast::<u32>().read(),
                rp.add(p.cq_off.ring_mask as usize).cast::<u32>().read(),
            )
        };
        if sq_mask != sq_entries - 1 || cq_mask != cq_entries - 1 {
            return Err(ProbeError::Missing("consistent ring masks"));
        }
        if !no_sqarray {
            // SAFETY: the SQ index array has `sq_entries` `u32`s at
            // `sq_off.array`, inside the mapping. Identity-map it once.
            unsafe {
                let arr = rp.add(p.sq_off.array as usize).cast::<u32>();
                for i in 0..sq_entries {
                    arr.add(i as usize).write(i);
                }
            }
        }

        let mut other_syscalls = 0u64;

        // Receive buffers.
        let pool_map = Mmap::anon(buf_count as usize * buf_len as usize).map_err(os)?;
        let mut bring_map = None;
        let mut buffer_kind = BufferKind::Legacy;
        if cfg.buffer_mode != BufferMode::Legacy {
            let m = Mmap::anon(buf_count as usize * std::mem::size_of::<sys::BufEntry>())
                .map_err(os)?;
            let mut reg = sys::BufReg {
                ring_addr: m.ptr() as u64,
                ring_entries: buf_count,
                bgid: BGID,
                ..sys::BufReg::default()
            };
            let mut try_reg = |reg: &sys::BufReg| {
                other_syscalls += 1;
                // SAFETY: `reg` is a valid `io_uring_buf_reg`; the ring
                // memory it names is page-aligned, `buf_count * 16` bytes,
                // and outlives the registration (`bring_map`, dropped after
                // the ring fd).
                unsafe {
                    sys::register(
                        fd.as_raw_fd(),
                        sys::REGISTER_PBUF_RING,
                        ptr::from_ref(reg).cast(),
                        1,
                    )
                }
            };
            let mut rc = try_reg(&reg);
            if rc == 0 {
                buffer_kind = BufferKind::Ring;
            } else if rc == -libc::EINVAL {
                // Ubuntu 6.8.0-135+ rejects the valid all-zero reserved
                // words and accepts a non-zero last one.
                reg.resv[2] = 1;
                rc = try_reg(&reg);
                if rc == 0 {
                    buffer_kind = BufferKind::RingReservedQuirk;
                }
            }
            if rc == 0 {
                bring_map = Some(m);
            } else if cfg.buffer_mode == BufferMode::Ring {
                return Err(ProbeError::Missing("IORING_REGISTER_PBUF_RING"));
            }
        }

        // Fixed file table (sparse).
        let mut fixed_files = false;
        if cfg.fixed_files {
            let reg = sys::RsrcRegister {
                nr: max_socks as u32,
                flags: sys::RSRC_REGISTER_SPARSE,
                ..sys::RsrcRegister::default()
            };
            other_syscalls += 1;
            // SAFETY: `reg` is a valid `io_uring_rsrc_register` and
            // `nr_args` is its size, as `IORING_REGISTER_FILES2` requires.
            let mut rc = unsafe {
                sys::register(
                    fd.as_raw_fd(),
                    sys::REGISTER_FILES2,
                    ptr::from_ref(&reg).cast(),
                    std::mem::size_of::<sys::RsrcRegister>() as u32,
                )
            };
            if rc < 0 {
                let empty = vec![-1i32; max_socks];
                other_syscalls += 1;
                // SAFETY: `empty` holds `max_socks` descriptors (-1: an
                // empty slot), as `IORING_REGISTER_FILES` requires.
                rc = unsafe {
                    sys::register(
                        fd.as_raw_fd(),
                        sys::REGISTER_FILES,
                        empty.as_ptr().cast(),
                        max_socks as u32,
                    )
                };
            }
            fixed_files = rc >= 0;
        }

        let arena_map = Mmap::anon(arena_cap).map_err(os)?;
        let slots_map =
            Mmap::anon(slots_cap as usize * std::mem::size_of::<MsgSlot>()).map_err(os)?;

        // SAFETY: all-zero is a valid `msghdr` (null pointers, zero lengths).
        let mut recvmsg_hdr: Box<libc::msghdr> = Box::new(unsafe { std::mem::zeroed() });
        recvmsg_hdr.msg_namelen = NAME_CAP as u32;

        let tx = TxState {
            sqes: sqes_map.ptr().cast(),
            sq_mask,
            sq_entries,
            sq_head: 0,
            sq_tail: 0,
            arena: arena_map.ptr(),
            arena_cap,
            arena_pos: 0,
            lent: 0..0,
            slots: slots_map.ptr().cast(),
            slots_cap,
            slots_used: 0,
            socks: vec![TxSock::new(-1, 0, 0); max_socks].into_boxed_slice(),
            file_flag: if fixed_files { sys::IOSQE_FIXED_FILE } else { 0 },
            gso_queued: false,
            probing: Vec::with_capacity(PROBING_CAP),
            sends: 0,
            tag: 0,
            slot_tags: vec![0; slots_cap as usize].into_boxed_slice(),
        };
        let mut rx = RxState {
            cqes,
            cq_mask,
            cq_entries,
            cq_head: 0,
            cq_tail: 0,
            cq_khead,
            cq_ktail,
            pool: pool_map.ptr(),
            buf_len,
            buf_count,
            bring: bring_map
                .as_ref()
                .map_or(ptr::null_mut(), |m| m.ptr().cast()),
            bmask: (buf_count - 1) as u16,
            btail: 0,
            bdirty: false,
            legacy_pending: Vec::with_capacity(buf_count as usize),
            held: NO_BUF,
            trains: None,
            socks: vec![
                RxSock {
                    token: 0,
                    gen: 0,
                    state: RX_FREE,
                    want: WANT_NONE,
                    arm: ARM_IDLE,
                    fed: false,
                };
                max_socks
            ]
            .into_boxed_slice(),
            rearm: Vec::with_capacity(max_socks),
            left: 0,
            unsorted: false,
            lined_up: Vec::with_capacity(max_socks),
            enobufs_then: 0,
            dry: [false; 2],
            refused_addrs: VecDeque::with_capacity(REFUSED_ADDR_CAP),
            wake: None,
            wake_armed: false,
            alarm: None,
            has_alarm: false,
            alarm_armed: false,
            alarm_rang: false,
            multishots: 0,
            readable: false,
            hk: false,
            cqes_reaped: 0,
            datagrams: 0,
            send_errors: 0,
            enobufs: 0,
            wakes: 0,
        };
        // Hand every buffer to the kernel: a tail store in ring mode, one
        // PROVIDE_BUFFERS SQE in the first submit in legacy mode.
        for bid in 0..buf_count {
            rx.recycle(bid as u16);
        }
        rx.publish();

        Ok(Ring {
            fd,
            enter_fd: raw as u32,
            enter_flags: 0,
            setup_flags: p.flags,
            features: p.features,
            defer_taskrun: p.flags & sys::SETUP_DEFER_TASKRUN != 0,
            fixed_files,
            want_registered_fd: cfg.registered_ring_fd,
            live: false,
            shut: false,
            issuer: 0,
            abs_clock: if p.features & sys::FEAT_MIN_TIMEOUT != 0 && !monotonic_is_shifted() {
                AbsClock::new()
            } else {
                None
            },
            buffer_kind,
            sq_khead,
            sq_ktail,
            sq_kflags,
            tx,
            rx,
            cancels: Vec::with_capacity(max_socks),
            closing: Vec::with_capacity(max_socks),
            free_socks: Vec::with_capacity(max_socks),
            next_sock: 0,
            scan_armed: false,
            scan_tainted: false,
            scan_from: 0,
            #[cfg(test)]
            waits: Waits::default(),
            #[cfg(test)]
            refused: 0,
            enters: 0,
            quiet: quiet::Quiet::Unused,
            quiet_waits: 0,
            other_syscalls,
            many: many::Many::new(),
            kept: kept::Kept::default(),
            train_buffers: TRAIN_BUFFERS,
            sqes_consumed: 0,
            arms: 0,
            gso_fallbacks: 0,
            gso_refused: 0,
            gso_restored: 0,
            recvmsg_hdr,
            _ring_map: ring_map,
            _sqes_map: sqes_map,
            pool_map: Some(pool_map),
            bring_map,
            arena_map: Some(arena_map),
            slots_map: Some(slots_map),
            _not_sync: PhantomData,
        })
    }

    /// Checks `IORING_REGISTER_PROBE` for every opcode this module issues.
    fn probe_opcodes(&mut self) -> Result<(), ProbeError> {
        // SAFETY: all-zero is a valid `io_uring_probe`.
        let mut probe: Box<sys::Probe> = Box::new(unsafe { std::mem::zeroed() });
        self.other_syscalls += 1;
        // SAFETY: `probe` has room for the 256 ops passed as `nr_args`.
        let rc = unsafe {
            sys::register(
                self.fd.as_raw_fd(),
                sys::REGISTER_PROBE,
                ptr::from_mut(&mut *probe).cast(),
                256,
            )
        };
        if rc < 0 {
            return Err(ProbeError::Missing("IORING_REGISTER_PROBE"));
        }
        for (op, name) in [
            (sys::OP_POLL_ADD, "IORING_OP_POLL_ADD"),
            (sys::OP_SENDMSG, "IORING_OP_SENDMSG"),
            (sys::OP_RECVMSG, "IORING_OP_RECVMSG"),
            (sys::OP_ASYNC_CANCEL, "IORING_OP_ASYNC_CANCEL"),
            (sys::OP_SEND, "IORING_OP_SEND"),
            (sys::OP_RECV, "IORING_OP_RECV"),
            (sys::OP_PROVIDE_BUFFERS, "IORING_OP_PROVIDE_BUFFERS"),
        ] {
            let ok = op <= probe.last_op
                && (op as usize) < probe.ops_len as usize
                && probe.ops[op as usize].flags & sys::PROBE_OP_SUPPORTED != 0;
            if !ok {
                return Err(ProbeError::Missing(name));
            }
        }
        Ok(())
    }

    // ---- sockets ----------------------------------------------------------

    /// Adds a UDP socket to the ring. `token` comes back in every event for
    /// it.
    ///
    /// The ring keeps the socket open by itself (a duplicate descriptor, or
    /// a fixed-file reference with [`Config::fixed_files`]), so `sock` may
    /// be dropped at any time; the socket lives until
    /// [`Ring::deregister_socket`] or the ring's drop. Costs one syscall;
    /// after the first submit it must be called on the ring's thread.
    ///
    /// Errors: [`io::ErrorKind::OutOfMemory`] when [`Config::max_sockets`]
    /// sockets are registered; [`io::ErrorKind::WouldBlock`] when the table
    /// is full only because deregistered sockets have not been released
    /// yet: submit, take the completions and call again.
    pub fn register_socket<S: AsRawFd>(&mut self, sock: &S, token: u64) -> io::Result<SockId> {
        let raw = sock.as_raw_fd();
        if raw < 0 {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        if self.shut {
            return Err(shut_down());
        }
        // SAFETY: `raw` is open for the duration of this call (`sock` is
        // borrowed), which is all `BorrowedFd` needs.
        let borrowed = unsafe { BorrowedFd::borrow_raw(raw) };
        let idx = match self.free_socks.pop() {
            Some(i) => i as usize,
            None if (self.next_sock as usize) < self.tx.socks.len() => {
                self.next_sock += 1;
                self.next_sock as usize - 1
            }
            None => {
                // Deregistered sockets may be ready to give their slot up.
                self.release_closed();
                match self.free_socks.pop() {
                    Some(i) => i as usize,
                    None if self.closing.is_empty() => {
                        return Err(io::Error::new(
                            io::ErrorKind::OutOfMemory,
                            "uring: socket table full (Config::max_sockets)",
                        ))
                    }
                    None => {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "uring: socket table full until deregistered sockets are \
                             released (submit, take the completions, retry)",
                        ))
                    }
                }
            }
        };
        let fd = if self.fixed_files {
            if let Err(e) = self.update_fixed(idx, raw) {
                self.free_socks.push(idx as u16);
                return Err(e);
            }
            idx as i32
        } else {
            self.other_syscalls += 1;
            match borrowed.try_clone_to_owned() {
                Ok(owned) => std::os::fd::IntoRawFd::into_raw_fd(owned),
                Err(e) => {
                    self.free_socks.push(idx as u16);
                    return Err(e);
                }
            }
        };
        let gen = self.tx.socks[idx].gen;
        let mut flags = TX_ACTIVE;
        if !self.fixed_files {
            self.other_syscalls += many::ERRS_LATE_CALLS;
            if many::errs_late(raw) {
                flags |= TX_ERRS_LATE;
            }
        }
        self.tx.socks[idx] = TxSock::new(fd, gen, flags);
        self.rx.socks[idx] = RxSock {
            token,
            gen,
            state: RX_ACTIVE,
            want: WANT_NONE,
            // (Idle, or still on the list for the slot's last socket.)
            arm: self.rx.socks[idx].arm,
            fed: false,
        };
        Ok(SockId::new(idx, gen))
    }

    fn update_fixed(&mut self, idx: usize, raw: RawFd) -> io::Result<()> {
        let fds = [raw];
        let up = sys::RsrcUpdate {
            offset: idx as u32,
            resv: 0,
            data: fds.as_ptr() as u64,
        };
        self.other_syscalls += 1;
        // SAFETY: `up` is a valid `io_uring_files_update` naming one
        // descriptor in `fds`, both alive for the call.
        let rc = unsafe {
            sys::register(
                self.fd.as_raw_fd(),
                sys::REGISTER_FILES_UPDATE,
                ptr::from_ref(&up).cast(),
                1,
            )
        };
        if rc < 0 {
            return Err(io::Error::from_raw_os_error(-rc));
        }
        Ok(())
    }

    /// Removes a socket. The handle (and any copy) is invalid from now on
    /// and no more datagrams are delivered for it.
    ///
    /// Sends queued on it before this call still leave in the next submit,
    /// and one that fails is still reported as [`Event::SendError`] (the
    /// `sock` in that event is the dead handle; `token` says which socket
    /// it was). To make both true the ring keeps its reference to the
    /// socket, and the socket's slot in the table, until
    ///
    /// * the kernel has taken everything queued (a submit),
    /// * the kernel has confirmed the end of the socket's receive, if one
    ///   was armed (a submit that carries the cancel, then taking the
    ///   completions), and
    /// * the caller has taken the completions of those submits.
    ///
    /// A socket with nothing queued, no receive armed and no completions
    /// waiting is released before this call returns. Otherwise the release
    /// happens inside a later [`Ring::submit_and_wait`] or
    /// [`Ring::register_socket`]; until then a full table reports
    /// [`io::ErrorKind::WouldBlock`] (see [`Config::max_sockets`]). With
    /// [`Config::fixed_files`] the kernel may hold the socket itself for
    /// longer (see there).
    ///
    /// After the first submit it must be called on the ring's thread.
    pub fn deregister_socket(&mut self, sock: SockId) -> io::Result<()> {
        let idx = sock.index();
        self.check(sock)?;
        // (What is still queued leaves as it would have.)
        self.tx.socks[idx].flags &= TX_ERRS_LATE;
        let s = &mut self.rx.socks[idx];
        s.state = RX_CLOSING;
        self.rx.drop_train_of(sock);
        let s = &mut self.rx.socks[idx];
        match s.arm {
            ARM_ARMED => self.cancels.push(idx as u16),
            // (To look for it on the list would take a pass over all of it for
            // each socket that goes.)
            ARM_LISTED => {
                s.arm = ARM_STRUCK;
                self.rx.unsorted = true;
            }
            _ => {}
        }
        // One entry per slot: the slot is not handed out again before
        // `release_closed` has removed it.
        self.closing.push(Closing {
            idx: idx as u16,
            sent: false,
            reap_to: 0,
        });
        self.rx.hk = true;
        self.release_closed();
        Ok(())
    }

    /// Lets go of deregistered sockets that nothing can name any more (see
    /// [`Closing`]). Called wherever that may have become true: after every
    /// `io_uring_enter`, before one, and when a slot is needed.
    fn release_closed(&mut self) {
        // While an SQE is unsubmitted it may name any of these sockets (a
        // send queued before the deregistration, or the plain re-send of a
        // refused GSO train, which `after_enter` flushes before it calls
        // this).
        if self.closing.is_empty() || self.tx.sq_pending() != 0 {
            return;
        }
        // SAFETY: `sq_kflags` points into the ring mapping.
        let overflow =
            unsafe { (*self.sq_kflags).load(Ordering::Relaxed) } & sys::SQ_CQ_OVERFLOW != 0;
        let mut i = 0;
        while i < self.closing.len() {
            let mut c = self.closing[i];
            let idx = c.idx as usize;
            if !c.sent {
                // The receive's last completion has not been taken, or the
                // kernel still holds completions it could not post (they
                // may be this socket's, and they can surface after its
                // last one).
                if self.rx.socks[idx].arm == ARM_ARMED || overflow {
                    i += 1;
                    continue;
                }
                // Every send completes inside the `io_uring_enter` that
                // submits it, so from here on no new completion can name
                // this socket: the ones that do are below the tail.
                self.rx.refresh_tail();
                c.sent = true;
                c.reap_to = self.rx.cq_tail;
                self.closing[i] = c;
            }
            // `cq_head` never passes the tail, and `reap_to` was the tail,
            // so the distance stays far below 2^31.
            if (self.rx.cq_head.wrapping_sub(c.reap_to) as i32) < 0 {
                i += 1;
                continue;
            }
            if self.fixed_files {
                // Best effort: an error leaves the file in the table until
                // the slot is reused or the ring closes.
                let _ = self.update_fixed(idx, -1);
            } else {
                self.other_syscalls += 1;
                // SAFETY: `fd` is the duplicate made by `register_socket`,
                // owned by the ring and closed exactly once (the slot is
                // marked free below). No SQE names it: the submission
                // queue is empty.
                unsafe { libc::close(self.tx.socks[idx].fd) };
            }
            let gen = self.rx.socks[idx].gen.wrapping_add(1);
            self.rx.socks[idx] = RxSock {
                token: 0,
                gen,
                state: RX_FREE,
                want: WANT_NONE,
                arm: self.rx.socks[idx].arm,
                fed: false,
            };
            self.tx.socks[idx] = TxSock::new(-1, gen, 0);
            self.free_socks.push(idx as u16);
            self.closing.swap_remove(i);
        }
    }

    #[inline]
    fn check(&self, sock: SockId) -> io::Result<()> {
        match self.rx.socks.get(sock.index()) {
            Some(s) if s.gen == sock.gen() && s.state == RX_ACTIVE => Ok(()),
            _ => Err(PushError::InvalidSocket.into()),
        }
    }

    /// Starts receiving on a connected socket: multishot `RECV`, datagrams
    /// arrive as [`Event::Recv`] with `addr: None`. Stays armed (the ring
    /// re-arms it when the kernel ends the multishot) until the socket is
    /// deregistered. Takes effect in the next submit.
    ///
    /// An empty datagram is delivered as an empty slice. In both receive
    /// modes Linux 6.8 ends the multishot on one (a zero-byte read), which
    /// costs a re-arm SQE in the next submit and nothing else: what
    /// arrives meanwhile waits in the socket.
    pub fn arm_recv(&mut self, sock: SockId) -> io::Result<()> {
        self.arm(sock, WANT_RECV)
    }

    /// Starts receiving with source addresses: multishot `RECVMSG`,
    /// datagrams arrive as [`Event::Recv`] with `addr: Some(..)`. Each
    /// buffer loses [`RECVMSG_OVERHEAD`] bytes to the kernel's header.
    pub fn arm_recv_from(&mut self, sock: SockId) -> io::Result<()> {
        self.arm(sock, WANT_RECVMSG)
    }

    fn arm(&mut self, sock: SockId, want: u8) -> io::Result<()> {
        self.check(sock)?;
        let s = &mut self.rx.socks[sock.index()];
        if s.want != WANT_NONE && s.want != want {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "uring: socket already armed in the other receive mode",
            ));
        }
        s.want = want;
        if s.arm == ARM_IDLE || s.arm == ARM_STRUCK {
            // Behind all that wait already; or where the slot's last socket
            // stood, so that a slot is on the list once.
            if s.arm == ARM_IDLE {
                self.rx.rearm.insert(self.rx.left, sock.index() as u16);
                self.rx.left += 1;
            }
            s.arm = ARM_LISTED;
            self.rx.unsorted = true;
            self.rx.hk = true;
        }
        Ok(())
    }

    // ---- wake -------------------------------------------------------------

    /// A handle other threads use to wake this ring. The first call creates
    /// the eventfd; the poll on it is armed by the next submit.
    pub fn waker(&mut self) -> io::Result<Waker> {
        if let Some(w) = &self.rx.wake {
            return Ok(Waker(Arc::clone(w)));
        }
        self.other_syscalls += 1;
        // SAFETY: plain eventfd(2); the result is checked and then owned.
        let efd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if efd < 0 {
            return Err(io::Error::last_os_error());
        }
        let shared = Arc::new(WakeShared {
            // SAFETY: `efd` is a fresh descriptor we own.
            fd: unsafe { OwnedFd::from_raw_fd(efd) },
            pending: AtomicBool::new(false),
            writes: AtomicU64::new(0),
        });
        self.rx.wake = Some(Arc::clone(&shared));
        self.rx.hk = true;
        Ok(Waker(shared))
    }

    // ---- sends ------------------------------------------------------------

    /// Queues one datagram on a connected socket (`IORING_OP_SEND`). The
    /// bytes are copied into the ring's arena; use [`Ring::reserve`] to
    /// write them there directly.
    #[inline]
    pub fn push_send(&mut self, sock: SockId, bytes: &[u8]) -> Result<(), PushError> {
        self.tx.push_send(sock, None, bytes)
    }

    /// Queues one datagram to `addr` on an unconnected socket.
    #[inline]
    pub fn push_send_to(
        &mut self,
        sock: SockId,
        addr: SocketAddr,
        bytes: &[u8],
    ) -> Result<(), PushError> {
        self.tx.push_send(sock, Some(addr), bytes)
    }

    /// Queues `bytes` as a GSO train: back-to-back datagrams of `segment`
    /// bytes (the last may be shorter) sent by one `IORING_OP_SENDMSG` with
    /// an inline `UDP_SEGMENT` control message. `addr` is `None` for a
    /// connected socket. A train the kernel refuses as GSO is sent again as
    /// plain datagrams in the same submit (see [`Event::GsoDisabled`] and
    /// [`Event::GsoRefused`]).
    #[inline]
    pub fn push_send_gso(
        &mut self,
        sock: SockId,
        addr: Option<SocketAddr>,
        bytes: &[u8],
        segment: usize,
    ) -> Result<(), PushError> {
        self.tx.push_send_gso(sock, addr, bytes, segment)
    }

    /// Queues `bytes` to `addr` without copying them into the ring's arena: as
    /// one datagram if they are no longer than `segment`, else as a GSO train
    /// like [`push_send_gso`](Self::push_send_gso). The kernel reads them
    /// where they are.
    ///
    /// # Safety
    /// `bytes` must stay in place and unchanged for as long as the kernel, or
    /// this ring for a train that is refused, may read them: until a submit has
    /// returned that left [`pending_sqes`](Self::pending_sqes) at 0, or the
    /// ring is dropped.
    #[inline]
    pub(crate) unsafe fn push_in_place(
        &mut self,
        sock: SockId,
        addr: SocketAddr,
        bytes: &[u8],
        segment: usize,
    ) -> Result<(), PushError> {
        // SAFETY: the caller's.
        unsafe { self.tx.push_in_place(sock, addr, bytes, segment) }
    }

    /// Reserves `cap` bytes of send memory for `sock` (to `addr`, or the
    /// connected peer for `None`), to be filled in place and committed with
    /// [`SendBuf::commit`] or [`SendBuf::commit_gso`]. No copy, no
    /// allocation. A back-pressure error means: [`Ring::submit`], retry.
    ///
    /// Because the result may be committed as a train, this holds a send
    /// slot ([`PushError::SlotsFull`] when [`Config::send_slots`] trains
    /// are queued), or, on a socket that splits its trains, submission
    /// queue room for [`MAX_GSO_SEGMENTS`] datagrams. For a single
    /// datagram use [`Ring::reserve_datagram`], which needs neither.
    #[inline]
    pub fn reserve(
        &mut self,
        sock: SockId,
        addr: Option<SocketAddr>,
        cap: usize,
    ) -> Result<SendBuf<'_>, PushError> {
        self.tx.reserve(sock, addr, cap, true)
    }

    /// Like [`Ring::reserve`], for exactly one datagram: needs one
    /// submission queue entry and arena space, no send slot. Commit with
    /// [`SendBuf::commit`].
    #[inline]
    pub fn reserve_datagram(
        &mut self,
        sock: SockId,
        addr: Option<SocketAddr>,
        cap: usize,
    ) -> Result<SendBuf<'_>, PushError> {
        self.tx.reserve(sock, addr, cap, false)
    }

    /// Sets the tag carried by every send queued from now on (initially
    /// 0). A send that fails reports it in [`Event::SendError`],
    /// [`Event::GsoRefused`] or [`Event::GsoDisabled`], so a caller that
    /// numbers its sends can tell which one failed (and whose datagram it
    /// was) without keeping the bytes. The plain datagrams a refused train
    /// is re-sent as carry the train's tag. Free: the tag travels in the
    /// request's user data.
    ///
    /// One case reports [`NO_TAG`] instead: a GSO train that failed in a
    /// batch during which the kernel was holding completions back (the
    /// completion queue had overflowed), where the ring cannot tell the
    /// train's completion from an older one.
    #[inline]
    pub fn set_send_tag(&mut self, tag: u16) {
        self.tx.tag = tag;
    }

    // ---- submit / wait ----------------------------------------------------

    /// Submits everything queued without waiting. Equivalent to
    /// `submit_and_wait(0, None)`. Returns the completions ready.
    #[inline]
    pub fn submit(&mut self) -> io::Result<usize> {
        self.submit_and_wait(0, None)
    }

    /// Submits everything queued and waits until `deadline` for
    /// `min_complete` completions.
    ///
    /// The time the sends take does not move the deadline. (The timeout of
    /// [`Ring::submit_and_wait`] is relative, and the kernel starts it after
    /// the submission: behind a burst it ends late by what the burst took to
    /// send.) From Linux 6.12 the kernel gets the deadline as a point in
    /// time, in the same single `io_uring_enter`. Before that, a burst of
    /// more than a datagram or two is submitted first and the wait is a
    /// second call for the time that is left.
    ///
    /// A deadline that several waits in a row have in common (a loop that
    /// receives between two ticks) is set once, in a timer that the ring
    /// keeps, and not anew for each of them.
    pub fn submit_and_wait_until(
        &mut self,
        min_complete: u32,
        deadline: Instant,
    ) -> io::Result<usize> {
        self.wait_until(min_complete, deadline)
    }

    /// [`Ring::submit_and_wait_until`] with a timer for this wait alone.
    fn wait_timed(&mut self, min: u32, now: Instant, deadline: Instant) -> io::Result<usize> {
        let left = deadline.saturating_duration_since(now);
        if self.tx.sq_pending() == 0 || left.is_zero() {
            return self.submit_wait_apart(min, Some(left), 0);
        }
        if let Some(clock) = self.abs_clock {
            let at = Some(clock.mono(deadline));
            match self.submit_wait_apart(min, at, sys::ENTER_ABS_TIMER) {
                // An unknown flag is refused before anything is submitted.
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) && self.live => {
                    self.abs_clock = None;
                }
                done => return done,
            }
        }
        let bytes = self.tx.arena_pos + self.tx.lent.len();
        if self.tx.sq_pending() <= LATE_TIMER_SENDS && bytes <= LATE_TIMER_BYTES {
            return self.submit_wait_apart(min, Some(left), 0);
        }
        self.submit()?;
        let left = deadline.saturating_duration_since(Instant::now());
        self.submit_wait_apart(min, Some(left), 0)
    }

    /// Submits everything queued (sends, receive arms, recycled buffers) and
    /// waits for at least `min_complete` completions, at most `timeout`
    /// (`None`: no limit), in a single `io_uring_enter`. (Two or more sends to
    /// named peers go ahead of it in a call of their own, see
    /// [`Ring::set_send_batches`].) Returns the number of completions ready
    /// for [`Ring::completions`]; `Ok(0)` on timeout.
    ///
    /// Successful sends produce no completion, so `min_complete == 1` means
    /// "one received datagram, error or wake". Prefer 1. A larger count is not
    /// always reached:
    ///
    /// * With a timeout the wait may last until the timeout though as many
    ///   have arrived: under `DEFER_TASKRUN` the kernel counts datagrams that
    ///   arrive for one socket during the sleep as one.
    /// * With a timeout it also lasts that long if a receive ends during the
    ///   wait and the others would have had to come from it. (An empty
    ///   datagram ends that of [`Ring::arm_recv`], and a lack of buffers ends
    ///   any.) The next submit after that has been taken arms it again.
    /// * Without a timeout either could last for ever. So the call returns
    ///   as soon as one completion more is there than when it began, and
    ///   whoever needs more calls it again.
    ///
    /// The end of a receive, or the rest of a train, that lies in the queue
    /// when the call begins has to be taken first, and there is no sleep then.
    /// `min_complete == 0` or a zero timeout never blocks; with nothing to
    /// submit and nothing pending in the kernel it does not even make the
    /// syscall.
    ///
    /// The timeout starts when the submission is done; to keep a deadline
    /// use [`Ring::submit_and_wait_until`].
    ///
    /// A signal (`EINTR`) ends the wait early with `Ok`. One that comes between
    /// two calls does not end the second: what has to end a loop for certain is
    /// a [`Waker`].
    pub fn submit_and_wait(
        &mut self,
        min_complete: u32,
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        if min_complete > 1 && timeout.is_none() {
            return self.wait_for_one_more(min_complete);
        }
        if min_complete != 0 && self.rx.has_alarm {
            return self.wait_without_alarm(min_complete, timeout);
        }
        self.submit_wait(min_complete, timeout, 0)
    }

    /// [`Ring::submit_wait`] for those who do not wait with every call.
    #[inline(never)]
    fn submit_wait_apart(
        &mut self,
        min_complete: u32,
        timeout: Option<Duration>,
        timer: u32,
    ) -> io::Result<usize> {
        self.submit_wait(min_complete, timeout, timer)
    }

    /// Fails when an enabled ring is touched from a thread other than its issuer.
    #[inline]
    pub(crate) fn check_thread(&self) -> io::Result<()> {
        if self.live && self.issuer != thread_mark() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "uring: ring used from a thread other than its issuer",
            ));
        }
        Ok(())
    }

    /// [`Ring::submit_and_wait`]; with `ENTER_ABS_TIMER` as `timer`,
    /// `timeout` is a point on `CLOCK_MONOTONIC`.
    // (A thread that wakes up finds its code out of the nearest caches. So
    // what every wait runs is one piece, and what few of them run is apart:
    // with one datagram a wake-up that is a tenth of the time spent here.)
    #[inline(always)]
    fn submit_wait(
        &mut self,
        mut min_complete: u32,
        timeout: Option<Duration>,
        timer: u32,
    ) -> io::Result<usize> {
        if !self.live {
            self.enable()?;
        }
        if self.issuer != thread_mark() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "uring: ring used from a thread other than its issuer",
            ));
        }
        if self.rx.hk || !self.closing.is_empty() {
            self.housekeeping()?;
            if self.rx.hk {
                // Receives are left to arm once completions have been taken.
                min_complete = 0;
            }
        }
        self.skip_alarm();
        self.rx.publish();
        let mut min = min_complete.min(self.rx.cq_entries);
        if matches!(timeout, Some(d) if d.is_zero())
            || self.alarm_is_over()
            || self.rx.train_begun()
        {
            min = 0;
        }
        if min > 1 && self.rx.refresh_tail() < min && self.rx.has_ended(min) {
            // The others may all have to come from that socket.
            min = 0;
        }
        self.send_many(min);
        let to_submit = self.tx.sq_pending();
        if to_submit == 0 {
            let ready = self.rx.refresh_tail();
            if ready >= min.max(1) {
                return Ok(self.ready());
            }
            if min == 0 {
                // SAFETY: `sq_kflags` points into the ring mapping.
                let kflags = unsafe { (*self.sq_kflags).load(Ordering::Relaxed) };
                if kflags & (sys::SQ_TASKRUN | sys::SQ_CQ_OVERFLOW) == 0 {
                    return Ok(self.ready());
                }
            }
        }
        if cfg!(any(test, debug_assertions)) {
            let left = &self.rx.rearm;
            assert!(min == 0 || left.is_empty(), "a sleep over {left:?}");
        }
        let rc = self.enter_timed(to_submit, min, timeout, timer);
        self.after_enter(rc)?;
        self.skip_alarm();
        self.rx.refresh_tail();
        Ok(self.ready())
    }

    /// Waits without a timeout until `min` completions are there, or one more
    /// than now.
    ///
    /// In one wait for all of them the kernel could sleep for ever: over the end
    /// of the only receive, or, under `DEFER_TASKRUN`, with all of them there.
    /// (It counts what wakes it, and datagrams that arrive for one socket during
    /// a sleep wake it once.) To go on here, one system call after the other,
    /// would lose signals: nobody would notice one that comes in between.
    ///
    /// So a caller that wants many makes a system call for each arrival where one
    /// did for all, if they came from different sockets. For 64 datagrams, one
    /// for each of 64 sockets, 20 us apart: 63 calls and 7,300 ns of CPU time for
    /// a datagram instead of 1 and 1,150 ns; without `DEFER_TASKRUN` 60 calls and
    /// 7,900 ns instead of 1 and 6,000 ns (Zen 5, Linux 7.3, 26 December 2026,
    /// medians of 3 rounds of 40 waits). Whoever can name a time that he is
    /// ready to wait for them has the one call: with a timeout.
    #[cold]
    #[inline(never)]
    fn wait_for_one_more(&mut self, min: u32) -> io::Result<usize> {
        self.skip_alarm();
        self.rx.refresh_tail();
        // (The timer's completions are not for the caller.)
        let there = |ring: &Self| {
            let of_alarm = if ring.rx.has_alarm {
                ring.rx.alarms_queued()
            } else {
                0
            };
            ring.ready() - of_alarm as usize
        };
        let more = u32::try_from(there(self) + 1).unwrap_or(u32::MAX);
        if self.rx.has_alarm {
            self.wait_without_alarm(min.min(more), None)?;
        } else {
            self.submit_wait_apart(min.min(more), None, 0)?;
        }
        Ok(there(self))
    }

    #[inline(never)]
    fn enter(&mut self, to_submit: u32, min: u32, timeout: Option<Duration>) -> i32 {
        self.enter_timed(to_submit, min, timeout, 0)
    }

    /// One `io_uring_enter`: publishes the SQ tail, submits `to_submit`
    /// entries and waits for `min` completions. `timer` is 0 (`timeout`
    /// counts from the end of the submission) or `ENTER_ABS_TIMER`.
    #[inline(always)]
    fn enter_timed(
        &mut self,
        to_submit: u32,
        min: u32,
        timeout: Option<Duration>,
        timer: u32,
    ) -> i32 {
        if to_submit != 0 {
            // SAFETY: `sq_ktail` points into the ring mapping. Every entry
            // below the new tail was fully written by `push_sqe`; the
            // release store publishes them to the kernel.
            unsafe { (*self.sq_ktail).store(self.tx.sq_tail, Ordering::Release) };
        }
        if self.tx.gso_queued {
            if !self.scan_armed {
                self.scan_armed = true;
                // SAFETY: `cq_ktail` points into the ring mapping.
                self.scan_from = unsafe { (*self.rx.cq_ktail).load(Ordering::Acquire) };
            }
            // SAFETY: `sq_kflags` points into the ring mapping.
            let kflags = unsafe { (*self.sq_kflags).load(Ordering::Relaxed) };
            self.scan_tainted |= kflags & sys::SQ_CQ_OVERFLOW != 0;
        }
        self.enters += 1;
        #[cfg(test)]
        let sleeps = (min != 0 && timer == 0).then(thread_sleeps);
        let mut flags = self.enter_flags | sys::ENTER_GETEVENTS;
        let ts;
        let arg;
        let (argp, argsz) = match timeout {
            Some(d) if min != 0 => {
                ts = sys::KernelTimespec {
                    tv_sec: d.as_secs().min(i64::MAX as u64) as i64,
                    tv_nsec: d.subsec_nanos() as i64,
                };
                arg = sys::GetEventsArg {
                    sigmask: 0,
                    sigmask_sz: 0,
                    pad: 0,
                    ts: ptr::from_ref(&ts) as u64,
                };
                flags |= sys::ENTER_EXT_ARG | timer;
                (
                    ptr::from_ref(&arg),
                    std::mem::size_of::<sys::GetEventsArg>(),
                )
            }
            _ => (ptr::null(), 0),
        };
        #[cfg(test)]
        if self.refused != 0 {
            self.refused -= 1;
            return -libc::EAGAIN;
        }
        // SAFETY: `argp` is null or points to `arg`/`ts`, which outlive the
        // call. Memory named by the SQEs being submitted: receive arms name
        // `recvmsg_hdr` and the buffer pool, both alive until `Drop` has
        // cancelled them; sends name the arena and the slot pool, which are
        // not reused before this call returns, or memory that whoever called
        // `push_in_place` keeps as it is for so long, and by then every send
        // has completed (`MSG_DONTWAIT` forbids the kernel to park it).
        let rc = unsafe { sys::enter(self.enter_fd, to_submit, min, flags, argp, argsz) };
        #[cfg(test)]
        if let Some(before) = sleeps {
            let asked = timeout.unwrap_or(Duration::MAX);
            self.waits.earlier = self.waits.earlier.max(self.waits.last);
            self.waits.last = asked;
            self.waits.total = self.waits.total.saturating_add(asked);
            self.waits.sleeps += thread_sleeps() - before;
        }
        // SAFETY: `sq_khead` points into the ring mapping; the kernel wrote
        // it during the call.
        let head = unsafe { (*self.sq_khead).load(Ordering::Acquire) };
        self.sqes_consumed += head.wrapping_sub(self.tx.sq_head) as u64;
        self.tx.sq_head = head;
        rc
    }

    #[inline(always)]
    fn after_enter(&mut self, rc: i32) -> io::Result<()> {
        if rc < 0 || self.scan_armed {
            return self.after_enter_with(rc);
        }
        if self.tx.sq_pending() == 0 {
            self.sends_done();
        }
        Ok(())
    }

    /// ... where the enter failed or timed out, or its batch held a train.
    #[inline(never)]
    fn after_enter_with(&mut self, rc: i32) -> io::Result<()> {
        if rc < 0 {
            match -rc {
                // Timeout; signal; CQ backlog must be reaped first; out of
                // request memory. Unconsumed SQEs stay queued in all four.
                libc::ETIME | libc::EINTR | libc::EBUSY | libc::EAGAIN => {}
                e => return Err(io::Error::from_raw_os_error(e)),
            }
        }
        if self.tx.sq_pending() == 0 {
            if self.scan_armed {
                self.gso_scan();
                let pending = self.tx.sq_pending();
                if pending != 0 {
                    // Plain re-sends of a refused train: out now, no wait.
                    let rc = self.enter(pending, 0, None);
                    if rc < 0 && !matches!(-rc, libc::EINTR | libc::EBUSY | libc::EAGAIN) {
                        return Err(io::Error::from_raw_os_error(-rc));
                    }
                }
            }
            if self.tx.sq_pending() == 0 {
                self.sends_done();
            }
        }
        Ok(())
    }

    /// Every queued send has completed: its memory is free.
    #[inline]
    fn sends_done(&mut self) {
        self.tx.arena_pos = 0;
        self.tx.lent = 0..0;
        self.tx.slots_used = 0;
        if !self.closing.is_empty() {
            self.release_closed();
        }
    }

    /// Looks at the completions of the batch the kernel has just taken for
    /// GSO trains it refused, while their bytes are still in the arena:
    /// queues each again as plain datagrams, switches the socket to plain
    /// sends when the refusal is the socket's, and settles the batch's
    /// probes. Runs after every batch that held a train; costs one pass
    /// over the completions that batch produced (none, normally).
    fn gso_scan(&mut self) {
        self.scan_armed = false;
        self.tx.gso_queued = false;
        let trusted = !std::mem::take(&mut self.scan_tainted);
        self.rx.refresh_tail();
        let tail = self.rx.cq_tail;
        // Only completions posted while this batch was submitted: every
        // send of it completed inside those enters, so a failed train found
        // here still has its slot and bytes in place. Older completions
        // may name slots that have been reused; they start below
        // `scan_from`, or were held back by the kernel (overflow), and
        // then the batch is not trusted and nothing is re-sent: those
        // trains are reported as send errors.
        let mut pos = self.scan_from;
        if !trusted {
            pos = tail;
        } else if (self.rx.cq_head.wrapping_sub(pos) as i32) > 0 {
            // The caller has taken some already.
            pos = self.rx.cq_head;
        }
        while pos != tail {
            let at = (pos & self.rx.cq_mask) as usize;
            pos = pos.wrapping_add(1);
            // SAFETY: `at` is in `cq_head..cq_tail`: a CQE the kernel has
            // published and will not rewrite until our head passes it.
            let Cqe { user_data, res, .. } = unsafe { *self.rx.cqes.add(at) };
            if user_data >> 56 != K_SEND_GSO || res >= 0 {
                continue;
            }
            let gen = (user_data >> 48) as u8;
            let idx = ((user_data >> 32) & 0xffff) as usize;
            let slot_idx = user_data as u32 & 0xffff;
            let Some(s) = self.tx.socks.get(idx).copied() else {
                continue;
            };
            if s.gen as u8 != gen || s.fd < 0 {
                continue;
            }
            // The slot is this batch's (the scan only covers completions
            // of the batch just submitted), so its tag is the train's.
            let tag = match self.tx.slot_tags.get(slot_idx as usize) {
                Some(&tag) if slot_idx < self.tx.slots_used => {
                    // SAFETY: as for the read above; we are the queue's
                    // only reader, so the entry is ours to rewrite until
                    // our head passes it.
                    unsafe {
                        (*self.rx.cqes.add(at)).flags = TAG_STAMPED | (tag as u32) << 16;
                    }
                    Some(tag)
                }
                _ => None,
            };
            let refusal = gso_refusal(-res);
            let probe = s.flags & TX_PROBE != 0;
            if probe && refusal.is_none() {
                self.tx.socks[idx].flags |= TX_PROBE_UNSURE;
            }
            let Some(refusal) = refusal else {
                continue;
            };
            if slot_idx >= self.tx.slots_used {
                continue;
            }
            // SAFETY: `slot_idx < slots_used`: a slot written by `queue_gso`
            // in the batch that just completed; the arena and slots are not
            // reset before this scan (see `after_enter`).
            let (data, len, seg, name, namelen) = unsafe {
                let slot = &*self.tx.slots.add(slot_idx as usize);
                (
                    slot.iov.iov_base.cast::<u8>(),
                    slot.iov.iov_len,
                    slot.cmsg[2] as u16 as usize,
                    slot.hdr.msg_name as usize,
                    slot.hdr.msg_namelen,
                )
            };
            let (arena, base) = (self.tx.arena as usize, data as usize);
            let inside = |all: std::ops::Range<usize>| all.start <= base && base + len <= all.end;
            // The slot must be this completion's (same length, inside the
            // arena or the caller's memory): what is queued below is what the
            // slot describes.
            if seg == 0
                || len as u32 & 0xffff != (user_data as u32) >> 16
                || !(inside(arena..arena + self.tx.arena_cap) || inside(self.tx.lent.clone()))
            {
                continue;
            }
            self.gso_refused += 1;
            let named = name != 0;
            let socket_wide = refusal == Refusal::Socket || !named;
            if probe {
                self.tx.socks[idx].flags |= if socket_wide {
                    TX_PROBE_REFUSED
                } else {
                    TX_PROBE_UNSURE
                };
            } else if socket_wide && s.flags & TX_GSO_OFF == 0 {
                self.gso_fallbacks += 1;
                let t = &mut self.tx.socks[idx];
                t.flags |= TX_GSO_OFF;
                t.backoff = 0;
                t.countdown = REPROBE_FIRST;
            }
            // Plain re-sends. The queue is empty when the scan starts; if
            // earlier re-sends have filled it, they go out first.
            let segs = len.div_ceil(seg);
            if segs > self.tx.sq_free() as usize {
                let pending = self.tx.sq_pending();
                let _ = self.enter(pending, 0, None);
            }
            let resent = segs <= self.tx.sq_free() as usize;
            if resent {
                let addr = if named { name - arena } else { NO_ADDR };
                // The plain datagrams carry the train's tag.
                let callers = std::mem::replace(&mut self.tx.tag, tag.unwrap_or(NO_TAG));
                let mut o = 0;
                while o < len {
                    let n = seg.min(len - o);
                    self.tx.queue_send(idx, s, data.wrapping_add(o), n, addr, namelen);
                    o += n;
                }
                self.tx.tag = callers;
            }
            // SAFETY: as above; we are the queue's only reader, so the
            // entry is ours to rewrite until our head passes it.
            let cqe = unsafe { &mut *self.rx.cqes.add(at) };
            if probe && resent {
                // A probe that changed nothing and lost nothing: no event.
                cqe.user_data = ud(K_INTERNAL, 0, 0, 3);
                continue;
            }
            if !probe || !socket_wide {
                // Becomes `Event::GsoDisabled` / `Event::GsoRefused`. (A
                // refused probe that could not be re-sent stays a send
                // error.)
                let mut flags = resent as u32 * RESENT_OK;
                if socket_wide {
                    flags |= RESENT_SOCKET_OFF;
                } else if self.rx.refused_addrs.len() < REFUSED_ADDR_CAP {
                    // SAFETY: `name` is the 28-byte address slot `reserve`
                    // wrote in front of the train, inside the arena.
                    if let Some(a) = unsafe { decode_addr(name as *const u8, namelen) } {
                        self.rx.refused_addrs.push_back(a);
                        flags |= RESENT_HAS_ADDR;
                    }
                }
                if let Some(tag) = tag {
                    flags |= TAG_STAMPED | (tag as u32) << 16;
                }
                cqe.user_data = (user_data & !(0xff << 56)) | (K_GSO_RESENT << 56);
                cqe.flags = flags;
            }
        }
        for i in 0..self.tx.probing.len() {
            let t = &mut self.tx.socks[self.tx.probing[i] as usize];
            if t.flags & TX_PROBE_REFUSED != 0 {
                t.backoff = (t.backoff + 1).min(REPROBE_MAX_BACKOFF);
                t.countdown = REPROBE_FIRST << t.backoff;
            } else if t.flags & TX_PROBE_UNSURE != 0 {
                t.countdown = REPROBE_FIRST;
            } else if t.flags & TX_GSO_OFF != 0 {
                // The probe train went out as GSO.
                t.flags &= !TX_GSO_OFF;
                t.backoff = 0;
                self.gso_restored += 1;
            }
            t.flags &= !(TX_PROBE | TX_PROBE_REFUSED | TX_PROBE_UNSURE);
        }
        self.tx.probing.clear();
    }

    /// Enables the ring and binds it to the calling thread.
    #[cold]
    fn enable(&mut self) -> io::Result<()> {
        if self.shut {
            return Err(shut_down());
        }
        self.other_syscalls += 1;
        // SAFETY: `IORING_REGISTER_ENABLE_RINGS` takes no argument.
        let rc = unsafe {
            sys::register(
                self.fd.as_raw_fd(),
                sys::REGISTER_ENABLE_RINGS,
                ptr::null(),
                0,
            )
        };
        if rc < 0 {
            return Err(io::Error::from_raw_os_error(-rc));
        }
        self.live = true;
        self.issuer = thread_mark();
        if self.want_registered_fd {
            let mut up = sys::RsrcUpdate {
                offset: u32::MAX,
                resv: 0,
                data: self.fd.as_raw_fd() as u64,
            };
            self.other_syscalls += 1;
            // SAFETY: `up` is a valid, writable `io_uring_rsrc_update`
            // (offset -1: the kernel picks the index and writes it back).
            let rc = unsafe {
                sys::register(
                    self.fd.as_raw_fd(),
                    sys::REGISTER_RING_FDS,
                    ptr::from_mut(&mut up).cast_const().cast(),
                    1,
                )
            };
            if rc == 1 {
                self.enter_fd = up.offset;
                self.enter_flags = sys::ENTER_REGISTERED_RING;
            }
        }
        Ok(())
    }

    /// Queues the ring's own SQEs (buffer returns, cancels, arms) and
    /// releases closed sockets. When the SQ is full it flushes without
    /// waiting and continues, so that a blocking wait never starts with a
    /// receive left unarmed.
    ///
    /// After the buffers have run out, many receives may be listed, and the
    /// first few take all the buffers that have come back. To arm the others
    /// as well would only have each of them fail. So a few go ahead, then
    /// twice as many, and so on, until the kernel says that it is out of
    /// buffers again. The rest stays listed (`hk` stays set) for the next
    /// submit. There are completions to take before that, so nothing sleeps.
    ///
    /// Many sockets that get a burst each and share 256 buffers, wall time for
    /// a datagram of 1,200 bytes (Zen 5, Linux 7.3, 26 December 2026, medians
    /// of 48 runs):
    ///
    /// | Sockets x datagrams | All armed each time | A few first |
    /// |---|---|---|
    /// | 64 x 48 | 260 ns | 242 ns |
    /// | 200 x 24 | 274 ns | 243 ns |
    /// | 200 x 24, in trains | 98 ns | 68 ns |
    #[cold]
    fn housekeeping(&mut self) -> io::Result<()> {
        let starved = self.rx.enobufs != self.rx.enobufs_then;
        let mut at_once = if starved { FIRST_ARMS } else { usize::MAX };
        self.rx.dry = [false; 2];
        loop {
            let done = self.queue_housekeeping(at_once)?;
            // A deregistered socket with sends still queued: get them out
            // and the socket released now, not after a wait that may be
            // long. (One with a receive to cancel ends that wait itself.)
            let flush = done
                && self.tx.sq_pending() != 0
                && self
                    .closing
                    .iter()
                    .any(|c| !c.sent && self.rx.socks[c.idx as usize].arm != ARM_ARMED);
            if done && !flush {
                break;
            }
            if starved {
                // As before any other enter: the buffers go back first, and
                // sends that wait together go together.
                self.rx.publish();
                self.send_many(1);
            }
            let before = self.tx.sq_pending();
            // SAFETY: `cq_ktail` points into the ring mapping.
            let from = unsafe { (*self.rx.cq_ktail).load(Ordering::Acquire) };
            if before != 0 {
                let rc = self.enter(before, 0, None);
                self.after_enter(rc)?;
            }
            if done {
                break;
            }
            if self.tx.sq_pending() >= before {
                // No progress (CQ backlog, or only sockets that wait for
                // buffers are left): the caller reaps, we retry on the next
                // submit.
                return Ok(());
            }
            if starved {
                self.rx.look_for_dry(from);
                at_once = at_once.saturating_mul(2);
            }
        }
        self.rx.hk = false;
        self.rx.enobufs_then = self.rx.enobufs;
        Ok(())
    }

    /// Returns `Ok(false)` when it ran out of SQ entries, or receives are left
    /// that are not to be armed yet.
    fn queue_housekeeping(&mut self, at_once: usize) -> io::Result<bool> {
        self.release_closed();
        // Legacy buffers: one PROVIDE_BUFFERS per run of consecutive ids.
        while let Some(&first) = self.rx.legacy_pending.first() {
            if self.tx.sq_free() == 0 {
                return Ok(false);
            }
            let mut n = 1usize;
            while n < self.rx.legacy_pending.len()
                && self.rx.legacy_pending[n] as usize == first as usize + n
            {
                n += 1;
            }
            self.rx.legacy_pending.drain(..n);
            // SAFETY: pointer arithmetic inside the pool (`first + n <=
            // buf_count`).
            let addr = unsafe {
                self.rx
                    .pool
                    .add(first as usize * self.rx.buf_len as usize)
            };
            self.tx.push_sqe(Sqe {
                opcode: sys::OP_PROVIDE_BUFFERS,
                flags: sys::IOSQE_CQE_SKIP_SUCCESS,
                ioprio: 0,
                fd: n as i32,
                off: first as u64,
                addr: addr as u64,
                len: self.rx.buf_len,
                op_flags: 0,
                user_data: ud(K_INTERNAL, 0, 0, 0),
                buf_group: BGID,
                personality: 0,
                addr_len: 0,
                addr3: 0,
                pad2: 0,
            });
        }
        while let Some(&idx) = self.cancels.last() {
            if self.tx.sq_free() == 0 {
                return Ok(false);
            }
            self.cancels.pop();
            let idx = idx as usize;
            let s = self.rx.socks[idx];
            if s.arm != ARM_ARMED {
                continue;
            }
            let kind = match s.want {
                WANT_RECV => K_RECV,
                WANT_POLL => K_POLL,
                WANT_TRAIN => K_TRAIN,
                _ => K_RECVMSG,
            };
            self.tx.push_sqe(Sqe {
                opcode: sys::OP_ASYNC_CANCEL,
                flags: sys::IOSQE_CQE_SKIP_SUCCESS,
                ioprio: 0,
                fd: -1,
                off: 0,
                // Matches the user_data of this socket's receive arm.
                addr: ud(kind, idx, s.gen, 0),
                len: 0,
                op_flags: sys::ASYNC_CANCEL_ALL,
                user_data: ud(K_INTERNAL, 0, 0, 1),
                buf_group: 0,
                personality: 0,
                addr_len: 0,
                addr3: 0,
                pad2: 0,
            });
        }
        if let (Some(w), false) = (&self.rx.wake, self.rx.wake_armed) {
            if self.tx.sq_free() == 0 {
                return Ok(false);
            }
            let efd = w.fd.as_raw_fd();
            self.tx.push_sqe(Sqe {
                opcode: sys::OP_POLL_ADD,
                flags: 0,
                ioprio: 0,
                fd: efd,
                off: 0,
                addr: 0,
                len: sys::POLL_ADD_MULTI,
                op_flags: libc::POLLIN as u32,
                user_data: ud(K_WAKE, 0, 0, 0),
                buf_group: 0,
                personality: 0,
                addr_len: 0,
                addr3: 0,
                pad2: 0,
            });
            self.rx.wake_armed = true;
            self.rx.multishots += 1;
        }
        if let (Some(timer), false) = (self.rx.alarm, self.rx.alarm_armed) {
            if self.tx.sq_free() == 0 {
                return Ok(false);
            }
            self.push_alarm(timer);
        }
        Ok(self.queue_receives(at_once))
    }

    /// Arms the listed receives, in the order of [`RxState::line_up`]: at most
    /// `at_once`, as many as the queue has room for, and none whose buffers
    /// have run out. False if some are left; they stay listed in this order.
    fn queue_receives(&mut self, at_once: usize) -> bool {
        self.rx.line_up();
        let (mut armed, mut left, mut next) = (0, 0, 0);
        while next != self.rx.rearm.len() && armed != at_once && self.tx.sq_free() != 0 {
            let idx = self.rx.rearm[next];
            next += 1;
            let s = self.rx.socks[idx as usize];
            debug_assert!(s.state == RX_ACTIVE && s.arm == ARM_LISTED && s.want != WANT_NONE);
            // (A watch, `WANT_POLL`, takes no buffer.)
            if s.want != WANT_POLL && self.rx.dry[usize::from(s.want == WANT_TRAIN)] {
                self.rx.rearm[left] = idx;
                left += 1;
                continue;
            }
            self.push_receive(idx as usize, s);
            let s = &mut self.rx.socks[idx as usize];
            (s.arm, s.fed) = (ARM_ARMED, false);
            self.rx.multishots += 1;
            self.arms += 1;
            armed += 1;
        }
        self.rx.rearm.drain(left..next);
        self.rx.left = self.rx.rearm.len();
        self.rx.left == 0
    }

    /// Queues the receive (or watch) of socket `idx`; there is room.
    fn push_receive(&mut self, idx: usize, s: RxSock) {
        if s.want == WANT_POLL || s.want == WANT_TRAIN {
            if s.want == WANT_POLL {
                self.push_watch(idx, s.gen);
            } else {
                self.push_train_recv(idx, s.gen);
            }
            return;
        }
        // RECV: `MSG_TRUNC` asks for the datagram's real length as the
        // result, which is how a cut one is told from one that fills
        // the buffer exactly. (RECVMSG reports `MSG_TRUNC` by itself.)
        let (opcode, kind, addr, len, msg_flags) = if s.want == WANT_RECV {
            (sys::OP_RECV, K_RECV, 0, 0, libc::MSG_TRUNC as u32)
        } else {
            (
                sys::OP_RECVMSG,
                K_RECVMSG,
                ptr::from_ref(&*self.recvmsg_hdr) as u64,
                1,
                0,
            )
        };
        self.tx.push_sqe(Sqe {
            opcode,
            flags: self.tx.file_flag | sys::IOSQE_BUFFER_SELECT,
            ioprio: sys::RECV_MULTISHOT,
            fd: self.tx.socks[idx].fd,
            off: 0,
            addr,
            len,
            op_flags: msg_flags,
            user_data: ud(kind, idx, s.gen, 0),
            buf_group: BGID,
            personality: 0,
            addr_len: 0,
            addr3: 0,
            pad2: 0,
        });
    }

    // ---- completions ------------------------------------------------------

    /// The completions ready now. See [`Completions`].
    #[inline]
    pub fn completions(&mut self) -> Completions<'_> {
        Completions { rx: &mut self.rx }
    }

    /// Completions and the send half as two independent borrows, so a
    /// handler can queue sends (echo, relay, immediate ACK) while it still
    /// holds a received datagram.
    #[inline]
    pub fn split(&mut self) -> (Completions<'_>, Tx<'_>) {
        (Completions { rx: &mut self.rx }, Tx { tx: &mut self.tx })
    }

    /// Completions in the queue (as of the last submit or iteration). A train
    /// that was not taken to its end is one more.
    #[inline]
    pub fn ready(&self) -> usize {
        self.rx.cq_tail.wrapping_sub(self.rx.cq_head) as usize + self.rx.train_begun() as usize
    }

    /// True when the kernel has work that only an `io_uring_enter` will
    /// turn into completions (deferred task work, CQ overflow). One atomic
    /// load; lets a busy loop skip a syscall that would find nothing.
    ///
    /// It can be true with nothing pending: Linux 7.3 leaves the flag set
    /// after an enter in which a multishot receive yielded (it does after
    /// every 33rd datagram) and carried on, until it next runs deferred
    /// work. So do not loop on it alone: an enter that brought no
    /// completion has run everything there was.
    #[inline]
    pub fn kernel_has_work(&self) -> bool {
        // SAFETY: `sq_kflags` points into the ring mapping.
        let kflags = unsafe { (*self.sq_kflags).load(Ordering::Relaxed) };
        kflags & (sys::SQ_TASKRUN | sys::SQ_CQ_OVERFLOW) != 0
    }

    /// True when the ring has something of its own to hand to the kernel
    /// at the next submit: a multishot receive to arm again (the kernel
    /// ended it: buffers ran out, an empty datagram, a socket error), a
    /// waker to arm, a socket to let go, or submissions the kernel did not
    /// take. Until then the affected socket receives nothing, so a loop
    /// that does not wait inside [`Ring::submit_and_wait`] (it sleeps in
    /// its own poller and only submits when it has sends) must come back
    /// and submit when this is true.
    #[inline]
    pub fn wants_submit(&self) -> bool {
        self.rx.hk || !self.closing.is_empty() || self.tx.sq_pending() != 0
    }

    // ---- introspection ----------------------------------------------------

    /// Calls `f(token, errno)` for every failed send among the completions
    /// that wait in the ring, without taking any: [`Ring::completions`]
    /// still delivers them all. After a submit in the middle of a turn this
    /// tells a loop that a socket has begun to refuse, so that it can keep
    /// its next datagrams instead of queueing them into the same refusal.
    /// (A train that was sent again as plain datagrams did not fail.) Costs
    /// one look at each completion that is waiting; none, normally.
    pub fn failed_sends(&mut self, mut f: impl FnMut(u64, i32)) {
        let waiting = self.rx.refresh_tail();
        for i in 0..waiting {
            let at = (self.rx.cq_head.wrapping_add(i) & self.rx.cq_mask) as usize;
            // SAFETY: `at` is in `cq_head..cq_tail`: a completion the kernel
            // has published and will not rewrite until our head passes it.
            let Cqe {
                user_data,
                res,
                flags,
            } = unsafe { *self.rx.cqes.add(at) };
            let failed = match user_data >> 56 {
                K_SEND | K_SEND_GSO => res < 0,
                K_GSO_RESENT => flags & RESENT_OK == 0,
                _ => false,
            };
            if !failed {
                continue;
            }
            let (gen, idx) = ((user_data >> 48) as u8, (user_data >> 32) & 0xffff);
            if let Some(s) = self.rx.socks.get(idx as usize) {
                if s.gen as u8 == gen && s.state != RX_FREE {
                    f(s.token, -res);
                }
            }
        }
    }

    /// SQEs queued and not yet submitted.
    #[inline]
    pub fn pending_sqes(&self) -> usize {
        self.tx.sq_pending() as usize
    }

    /// Free submission-queue entries.
    #[inline]
    pub fn sq_free(&self) -> usize {
        self.tx.sq_free() as usize
    }

    /// Switches GSO for `sock` by hand. `false`: trains are split into
    /// plain datagrams when queued and the ring never probes (for a socket
    /// the caller knows cannot do GSO, e.g. one with `SO_NO_CHECK`).
    /// `true`: the next train goes out as GSO again, whatever happened
    /// before (after a route change, say, instead of waiting for the
    /// ring's own probe).
    pub fn set_gso(&mut self, sock: SockId, enabled: bool) -> io::Result<()> {
        self.check(sock)?;
        let t = &mut self.tx.socks[sock.index()];
        if enabled {
            t.flags &= !(TX_GSO_OFF | TX_GSO_PINNED);
            t.backoff = 0;
            t.countdown = 0;
        } else {
            t.flags |= TX_GSO_OFF | TX_GSO_PINNED;
        }
        Ok(())
    }

    /// Whether `sock` sends GSO trains as one kernel send (`false` after
    /// [`Event::GsoDisabled`] until a probe succeeds, and after
    /// `set_gso(sock, false)`).
    pub fn gso_enabled(&self, sock: SockId) -> bool {
        self.tx
            .sock(sock)
            .is_ok_and(|s| s.flags & TX_GSO_OFF == 0)
    }

    /// How receive buffers are handed to the kernel on this ring.
    #[inline]
    pub fn buffer_kind(&self) -> BufferKind {
        self.buffer_kind
    }

    /// True when the ring runs with `IORING_SETUP_DEFER_TASKRUN`.
    #[inline]
    pub fn defer_taskrun(&self) -> bool {
        self.defer_taskrun
    }

    /// True when sockets are registered as fixed files.
    #[inline]
    pub fn fixed_files(&self) -> bool {
        self.fixed_files
    }

    /// True when `io_uring_enter` uses a registered ring fd.
    #[inline]
    pub fn registered_ring_fd(&self) -> bool {
        self.enter_flags & sys::ENTER_REGISTERED_RING != 0
    }

    /// Payload bytes a receive buffer holds (after [`RECVMSG_OVERHEAD`] for
    /// sockets armed with [`Ring::arm_recv_from`]).
    #[inline]
    pub fn recv_buffer_len(&self) -> usize {
        self.rx.buf_len as usize
    }

    /// Cumulative counters.
    pub fn stats(&self) -> Stats {
        Stats {
            enters: self.enters,
            other_syscalls: self.other_syscalls,
            sqes: self.sqes_consumed,
            cqes: self.rx.cqes_reaped,
            datagrams: self.rx.datagrams,
            sends: self.tx.sends,
            send_errors: self.rx.send_errors,
            enobufs: self.rx.enobufs,
            arms: self.arms,
            wakes: self.rx.wakes,
            gso_fallbacks: self.gso_fallbacks,
            gso_refused: self.gso_refused,
            gso_restored: self.gso_restored,
        }
    }

    // ---- teardown ---------------------------------------------------------

    /// Cancels everything in flight and waits for the kernel to confirm.
    /// Returns false when that could not be established (wrong thread, ring
    /// error): the caller must then not free memory the kernel may write.
    fn quiesce(&mut self) -> bool {
        if !self.live {
            // Never enabled (the kernel has not seen a single SQE), or
            // shut down (it has confirmed the end of every one).
            return true;
        }
        if self.issuer != thread_mark() {
            return false;
        }
        // Drop SQEs the kernel has not consumed, un-counting unsubmitted
        // multishot arms.
        let mut pos = self.tx.sq_head;
        while pos != self.tx.sq_tail {
            // SAFETY: index masked into the SQE array; we wrote this entry.
            let sqe = unsafe { &*self.tx.sqes.add((pos & self.tx.sq_mask) as usize) };
            if matches!(
                sqe.user_data >> 56,
                K_RECV | K_RECVMSG | K_TRAIN | K_WAKE | K_POLL | K_ALARM
            ) {
                self.rx.multishots = self.rx.multishots.saturating_sub(1);
            }
            pos = pos.wrapping_add(1);
        }
        self.tx.sq_tail = self.tx.sq_head;
        self.tx.probing.clear();
        self.tx.gso_queued = false;
        self.scan_armed = false;
        for _ in 0..16 {
            if self.rx.multishots == 0 {
                return true;
            }
            self.rx.publish();
            self.tx.push_sqe(Sqe {
                opcode: sys::OP_ASYNC_CANCEL,
                flags: sys::IOSQE_CQE_SKIP_SUCCESS,
                ioprio: 0,
                fd: -1,
                off: 0,
                addr: 0,
                len: 0,
                op_flags: sys::ASYNC_CANCEL_ALL | sys::ASYNC_CANCEL_ANY,
                user_data: ud(K_INTERNAL, 0, 0, 2),
                buf_group: 0,
                personality: 0,
                addr_len: 0,
                addr3: 0,
                pad2: 0,
            });
            let rc = self.enter(1, 1, Some(Duration::from_millis(20)));
            if rc < 0 && !matches!(-rc, libc::ETIME | libc::EINTR | libc::EBUSY | libc::EAGAIN) {
                return false;
            }
            if self.tx.sq_pending() != 0 {
                // Not consumed (CQ backlog): reap and try again.
                self.tx.sq_tail = self.tx.sq_head;
            }
            // Reaping counts the terminal completions down.
            let mut cq = Completions { rx: &mut self.rx };
            while cq.next().is_some() {}
        }
        self.rx.multishots == 0
    }
}

impl Ring {
    /// Ends the ring's work, on its own thread: cancels every receive and
    /// the wake poll, waits for the kernel to confirm, and releases every
    /// socket (and the registered ring fd). The ring is inert afterwards:
    /// submitting and registering fail, every handle is invalid. It can
    /// then be moved to any thread and dropped there with nothing leaked
    /// and nothing left running, which a plain drop on another thread
    /// cannot promise (see the module docs, "Threads").
    ///
    /// SQEs that were queued and not submitted are discarded, like
    /// completions that were not taken: submit and take them first if they
    /// matter. Calling it again is a no-op.
    ///
    /// Errors: [`io::ErrorKind::InvalidInput`] on a thread other than the
    /// ring's (nothing is changed); another error if the kernel did not
    /// confirm the cancellation (the ring is then left to `Drop`'s rules).
    pub fn shutdown(&mut self) -> io::Result<()> {
        if self.shut {
            return Ok(());
        }
        if self.live && self.issuer != thread_mark() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "uring: shutdown on a thread other than the ring's",
            ));
        }
        if !self.quiesce() {
            return Err(io::Error::other(
                "uring: the kernel did not confirm the cancellation",
            ));
        }
        self.release_descriptors();
        if self.fixed_files {
            // The table holds the sockets; the ring fd stays open until
            // the drop, so give them up here.
            // SAFETY: `IORING_UNREGISTER_FILES` takes no argument.
            unsafe {
                sys::register(self.fd.as_raw_fd(), sys::UNREGISTER_FILES, ptr::null(), 0);
            }
        }
        for (t, r) in self.tx.socks.iter_mut().zip(self.rx.socks.iter_mut()) {
            t.flags = 0;
            r.state = RX_FREE;
            r.want = WANT_NONE;
            r.arm = ARM_IDLE;
        }
        self.cancels.clear();
        self.closing.clear();
        self.rx.rearm.clear();
        self.rx.left = 0;
        self.rx.unsorted = false;
        self.rx.legacy_pending.clear();
        self.rx.refused_addrs.clear();
        self.rx.hk = false;
        // Nothing is left to take: skip what was not read.
        self.rx.refresh_tail();
        self.rx.cq_head = self.rx.cq_tail;
        self.rx.held = NO_BUF;
        self.rx.trains = None;
        self.shut = true;
        self.live = false;
        Ok(())
    }

    /// Gives up the descriptors the ring holds besides its own: the
    /// registered ring fd (only its thread can) and the sockets'
    /// duplicates. For `shutdown` and `Drop`.
    fn release_descriptors(&mut self) {
        self.quiet = quiet::Quiet::Unused;
        if self.live && self.issuer == thread_mark() && self.registered_ring_fd() {
            let up = sys::RsrcUpdate {
                offset: self.enter_fd,
                resv: 0,
                data: 0,
            };
            // SAFETY: `up` names the index `REGISTER_RING_FDS` gave us.
            unsafe {
                sys::register(
                    self.fd.as_raw_fd(),
                    sys::UNREGISTER_RING_FDS,
                    ptr::from_ref(&up).cast(),
                    1,
                );
            }
            self.enter_fd = self.fd.as_raw_fd() as u32;
            self.enter_flags &= !sys::ENTER_REGISTERED_RING;
        }
        if !self.fixed_files {
            for s in self.tx.socks.iter_mut() {
                if s.fd >= 0 {
                    // SAFETY: a duplicate descriptor owned by the ring
                    // (`register_socket`), closed exactly once: the slot
                    // forgets it here.
                    unsafe { libc::close(s.fd) };
                    s.fd = -1;
                }
            }
        }
    }
}

fn shut_down() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "uring: the ring was shut down")
}

impl Drop for Ring {
    fn drop(&mut self) {
        // After `shutdown` this finds nothing to do and `quiet` is true.
        let quiet = self.quiesce();
        self.release_descriptors();
        if !quiet {
            // A receive may still be armed in the kernel, and closing the
            // ring fd cancels it only asynchronously. Leak what it could
            // touch instead of freeing memory it may write to.
            for m in [
                self.pool_map.take(),
                self.bring_map.take(),
                self.arena_map.take(),
                self.slots_map.take(),
            ]
            .into_iter()
            .flatten()
            {
                m.leak();
            }
            if let Some(t) = self.rx.trains.take() {
                t.leak();
            }
            std::mem::forget(std::mem::replace(
                &mut self.recvmsg_hdr,
                // SAFETY: all-zero is a valid `msghdr`.
                Box::new(unsafe { std::mem::zeroed() }),
            ));
        }
        // Fields drop in declaration order: `fd` (closing the ring) first,
        // then the mappings.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_data_round_trips() {
        let v = ud(K_SEND_GSO, 0xbeef, 0x1234_567a, 0xdead_0042);
        assert_eq!(v >> 56, K_SEND_GSO);
        assert_eq!((v >> 48) as u8, 0x7a);
        assert_eq!(((v >> 32) & 0xffff) as usize, 0xbeef);
        assert_eq!(v as u32, 0xdead_0042);
        let id = SockId::new(513, 0x8765_4321);
        assert_eq!((id.index(), id.gen()), (513, 0x8765_4321));
        assert_eq!(std::mem::size_of::<TxSock>(), 12);
        assert_eq!(std::mem::size_of::<RxSock>(), 16);
    }

    #[test]
    fn sockaddr_round_trips() {
        let mut buf = [0u8; 28];
        for a in ["192.0.2.7:4242", "[2001:db8::9%7]:65000"] {
            let a: SocketAddr = a.parse().unwrap();
            // SAFETY: `buf` is 28 bytes.
            let back = unsafe {
                let n = encode_addr(&a, buf.as_mut_ptr());
                decode_addr(buf.as_ptr(), n)
            };
            assert_eq!(back, Some(a));
        }
        // SAFETY: `buf` is 28 bytes.
        assert_eq!(unsafe { decode_addr([0u8; 28].as_ptr(), 28) }, None);
    }

    /// Only there does [`Ring::create`] make rings.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn msg_slot_layout() {
        assert_eq!(std::mem::size_of::<MsgSlot>(), 96);
        // CMSG_SPACE(2) and CMSG_LEN(2) as written by `queue_gso`.
        assert_eq!(libc::CMSG_SPACE(2), 24);
        assert_eq!(libc::CMSG_LEN(2), 18);
        assert_eq!(std::mem::size_of::<libc::cmsghdr>(), 16);
    }

    #[test]
    fn push_errors_classify() {
        assert!(PushError::SqFull.is_backpressure());
        assert!(PushError::SlotsFull.is_backpressure());
        assert!(PushError::ArenaFull.is_backpressure());
        assert!(!PushError::TooLarge.is_backpressure());
        assert_eq!(
            io::Error::from(PushError::ArenaFull).kind(),
            io::ErrorKind::WouldBlock
        );
    }

    /// Kernels before 6.12 have no absolute timer: a burst is then sent
    /// first and the wait gets what is left of the time (two calls), while
    /// a datagram or two still ride with the wait (one).
    #[test]
    fn without_an_absolute_timer_a_burst_is_sent_before_the_wait() {
        if let Err(e) = probe() {
            eprintln!("SKIP: {e}");
            return;
        }
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(peer.local_addr().unwrap()).unwrap();
        let mut ring = Ring::new(&Config::default()).unwrap();
        ring.abs_clock = None;
        let id = ring.register_socket(&sock, 0).unwrap();
        ring.arm_recv(id).unwrap();
        ring.submit().unwrap();
        for (n, len, enters) in [(1, 1200, 1), (2, 60, 1), (3, 60, 2), (64, 1200, 2)] {
            for _ in 0..n {
                ring.push_send(id, &[5; 1200][..len]).unwrap();
            }
            let before = ring.stats().enters;
            let deadline = Instant::now() + Duration::from_millis(20);
            assert_eq!(ring.submit_and_wait_until(1, deadline).unwrap(), 0);
            assert!(Instant::now() >= deadline);
            assert_eq!(ring.stats().enters - before, enters, "{n} x {len} bytes");
        }
    }

    /// `conn_id(k)` is what `next` will show in the datagram `k` places on;
    /// 0 for a datagram too short for one and for anything that is no
    /// datagram.
    #[test]
    fn ids_read_ahead_are_those_of_the_datagrams() {
        if let Err(e) = probe() {
            eprintln!("SKIP: {e}");
            return;
        }
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = sock.local_addr().unwrap();
        let mut ring = Ring::new(&Config::default()).unwrap();
        let id = ring.register_socket(&sock, 0).unwrap();
        ring.arm_recv_from(id).unwrap();
        ring.submit().unwrap();
        let lens = [100, 0, 7, 8, 3, 1200, 9, 40];
        for (i, &len) in lens.iter().enumerate() {
            let d: Vec<u8> = (0..len).map(|b| (b * 7 + i * 31 + 1) as u8).collect();
            peer.send_to(&d, to).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = 0;
        while seen < lens.len() {
            assert!(Instant::now() < deadline, "{seen} datagrams");
            let wait = Instant::now() + Duration::from_millis(20);
            ring.submit_and_wait_until((lens.len() - seen) as u32, wait).unwrap();
            let mut cq = ring.completions();
            let n = cq.waiting();
            let ahead: Vec<_> = (0..n).map(|k| cq.conn_id(k).unwrap()).collect();
            assert_eq!(cq.conn_id(n), None);
            // Every completion here is a datagram.
            for want in ahead {
                match cq.next() {
                    Some(Event::Recv { data, .. }) => {
                        assert_eq!(data.len(), lens[seen]);
                        let id = data.get(4..8);
                        let id = id.map_or(0, |b| u32::from_be_bytes(b.try_into().unwrap()));
                        assert_eq!(want, id, "{} bytes", data.len());
                        seen += 1;
                    }
                    e => panic!("{e:?}"),
                }
            }
        }
    }

    /// `push_in_place` sends what the caller's memory holds at the submit, no
    /// copy of it, also when a train is refused and leaves singly, and beside
    /// sends that were copied.
    #[test]
    fn sends_in_place_are_read_where_they_are() {
        use crate::os::libc::lab as libc;
        if let Err(e) = probe() {
            eprintln!("SKIP: {e}");
            return;
        }
        let bind = || std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let (peer, plain, refusing) = (bind(), bind(), bind());
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let to = peer.local_addr().unwrap();
        let on: libc::c_int = 1;
        // SAFETY: an open socket and an int with its size.
        let rc = unsafe {
            libc::setsockopt(
                refusing.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NO_CHECK,
                (&raw const on).cast(),
                4,
            )
        };
        assert_eq!(rc, 0);
        let mut ring = Ring::new(&Config::default()).unwrap();
        let a = ring.register_socket(&plain, 0).unwrap();
        let b = ring.register_socket(&refusing, 0).unwrap();
        let mut block = vec![0u8; 9_300];
        let mut buf = [0; 2_000];
        for round in 1..=3u8 {
            block.fill(0xEE);
            if round == 3 {
                // The ring cuts this socket's trains itself.
                ring.set_gso(b, false).unwrap();
            }
            // A datagram, a train that ends short, and the same two again.
            let mut want = Vec::new();
            for (i, id) in [a, b].into_iter().enumerate() {
                let (one, train) = block[i * 4_650..][..4_650].split_at(1_000);
                // SAFETY: `block` lives until the submit below, and is
                // written to only before it.
                unsafe {
                    ring.push_in_place(id, to, one, usize::MAX).unwrap();
                    ring.push_in_place(id, to, train, 800).unwrap();
                    let segment = ring.push_in_place(id, to, train, 0);
                    assert!(matches!(segment, Err(PushError::InvalidGso)));
                    let many = ring.push_in_place(id, to, train, 57);
                    assert!(matches!(many, Err(PushError::InvalidGso)));
                }
                ring.push_send_to(id, to, &[round; 7]).unwrap();
                let lens = [1_000, 800, 800, 800, 800, 450, 7];
                want.extend(lens.map(|len| (id, len)));
            }
            // Addresses and the copied few bytes, nothing else.
            assert!(ring.tx.arena_pos < 700, "{}", ring.tx.arena_pos);
            assert_eq!(ring.tx.lent.len(), block.len());
            for (i, x) in block.iter_mut().enumerate() {
                *x = (i * 7) as u8 ^ round;
            }
            ring.submit().unwrap();
            assert_eq!((ring.pending_sqes(), ring.tx.lent.len()), (0, 0));
            if round != 3 {
                match ring.completions().next() {
                    Some(Event::GsoRefused { resent, addr, .. }) => {
                        assert_eq!((resent, addr), (true, Some(to)));
                    }
                    e => panic!("{e:?}"),
                }
            }
            assert!(ring.completions().next().is_none());
            let mut got: Vec<Vec<u8>> = Vec::new();
            for _ in 0..want.len() {
                let n = peer.recv(&mut buf).unwrap();
                got.push(buf[..n].to_vec());
            }
            // A refused train arrives behind what was queued after it.
            let mut at = 0;
            for (_, len) in want {
                let d = if len == 7 {
                    vec![round; 7]
                } else {
                    at += len;
                    block[at - len..at].to_vec()
                };
                let i = got.iter().position(|g| *g == d);
                got.remove(i.unwrap_or_else(|| panic!("round {round}: {len} bytes up to {at}")));
            }
        }
    }

    /// A train sent in place waits for a free send slot, or for room for each
    /// of its datagrams where the ring cuts trains itself, like a copied one.
    #[test]
    fn an_in_place_train_waits_for_room() {
        if let Err(e) = probe() {
            eprintln!("SKIP: {e}");
            return;
        }
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let to = peer.local_addr().unwrap();
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut ring = Ring::new(&Config {
            sq_entries: 128,
            send_slots: 2,
            ..Config::default()
        })
        .unwrap();
        let id = ring.register_socket(&sock, 0).unwrap();
        let train = [7u8; 1_000];
        // One entry and one slot for a train; without GSO, two entries, and
        // taken while there is room for the longest train.
        for (gso, room) in [(true, 2), (false, (128 - MAX_GSO_SEGMENTS) / 2 + 1)] {
            ring.set_gso(id, gso).unwrap();
            let mut taken = 0;
            let full = loop {
                assert!(taken <= room, "never full");
                // SAFETY: `train` never changes and is sent below.
                match unsafe { ring.push_in_place(id, to, &train, 500) } {
                    Ok(()) => taken += 1,
                    Err(e) => break e,
                }
            };
            assert!(full.is_backpressure(), "{full:?}");
            assert_eq!(taken, room, "GSO {gso}");
            ring.submit().unwrap();
            assert_eq!(ring.pending_sqes(), 0);
            for _ in 0..2 * taken {
                assert_eq!(peer.recv(&mut [0; 2048]).unwrap(), 500);
            }
        }
    }

    /// The same where messages lie one behind the other and can be trains: the
    /// id read ahead is that of a message's first datagram, also after some
    /// of the queue has been taken. With buffers that messages share, and with
    /// one for each.
    #[test]
    fn ids_read_ahead_are_those_of_the_trains() {
        ids_of_trains(TRAIN_BUFFERS);
        ids_of_trains((8, 0));
    }

    fn ids_of_trains((count, bytes): (u32, u32)) {
        if let Err(e) = probe() {
            eprintln!("SKIP: {e}");
            return;
        }
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut ring = Ring::new(&Config::default()).unwrap();
        ring.set_train_buffers(count, bytes);
        let id = ring.register_socket(&sock, 0).unwrap();
        if !ring.arm_recv_trains(id, &sock).unwrap() {
            eprintln!("SKIP: no trains on this kernel");
            return;
        }
        ring.submit().unwrap();
        // (length of a datagram, datagrams)
        let sent = [(100, 1), (1200, 5), (7, 1), (40, 60), (1200, 1), (8, 2), (900, 40)];
        for (i, &(len, n)) in sent.iter().enumerate() {
            let seg: libc::c_int = len as _;
            // SAFETY: plain setsockopt with a live int.
            let rc = unsafe {
                libc::setsockopt(peer.as_raw_fd(), sys::SOL_UDP, 103, (&raw const seg).cast(), 4)
            };
            assert_eq!(rc, 0);
            let d: Vec<u8> = (0..len * n).map(|b| (b * 7 + i * 31 + 1) as u8).collect();
            peer.send_to(&d, sock.local_addr().unwrap()).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = 0;
        while seen < sent.len() {
            assert!(Instant::now() < deadline, "{seen} messages");
            ring.submit_and_wait(1, Some(Duration::from_millis(20))).unwrap();
            let mut cq = ring.completions();
            let n = cq.waiting();
            let ahead: Vec<_> = (0..n).map(|k| cq.conn_id(k).unwrap()).collect();
            for (k, want) in ahead.into_iter().enumerate() {
                assert_eq!(cq.conn_id(0), Some(want), "message {k} of {n}");
                let (len, count) = sent[seen];
                for i in 0..count {
                    let Some(Event::Recv { data, .. }) = cq.next() else {
                        panic!("message {seen}, datagram {i}");
                    };
                    assert_eq!(data.len(), len);
                    if i == 0 {
                        let id = data.get(4..8);
                        let id = id.map_or(0, |b| u32::from_be_bytes(b.try_into().unwrap()));
                        assert_eq!(want, id, "message {seen}");
                    }
                }
                seen += 1;
            }
        }
        assert_eq!(ring.trains().0, 4);
    }

    #[test]
    fn the_absolute_clock_agrees_with_instant() {
        let c = AbsClock::new().unwrap();
        for wait in [Duration::ZERO, Duration::from_micros(5), Duration::from_secs(7)] {
            let (a, mono, b) = {
                let a = c.mono(Instant::now() + wait);
                let mono = AbsClock::new().unwrap().mono;
                (a, mono, c.mono(Instant::now() + wait))
            };
            // The clock itself, read between the two translations.
            assert!(a <= mono + wait + Duration::from_millis(1), "{a:?} {mono:?}");
            assert!(mono + wait <= b, "{mono:?} {b:?}");
        }
    }

    /// Who got nothing the last time comes first, in the order in which they
    /// have waited, then who was never armed, then who got something.
    #[test]
    fn receives_are_armed_in_turn() {
        if let Err(e) = probe() {
            eprintln!("SKIP: {e}");
            return;
        }
        let mut ring = Ring::new(&Config::default()).unwrap();
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let ids: Vec<_> = (0..8)
            .map(|i| ring.register_socket(&sock, i).unwrap())
            .collect();
        for (i, s) in ring.rx.socks[..7].iter_mut().enumerate() {
            (s.want, s.arm, s.fed) = (WANT_RECVMSG, ARM_LISTED, [1, 3, 4].contains(&i));
        }
        // Left at the last submit: 0 to 3. Ended since: 4 to 6.
        ring.rx.rearm.extend(0..7);
        (ring.rx.left, ring.rx.unsorted) = (4, true);
        ring.arm_recv_from(ids[7]).unwrap();
        ring.rx.line_up();
        assert_eq!(ring.rx.rearm, [5, 6, 0, 2, 7, 1, 3, 4]);
        ring.rx.left = 8;
        // Three at once: the others keep their places.
        assert!(!ring.queue_receives(3));
        assert_eq!(ring.rx.rearm, [2, 7, 1, 3, 4]);
        // Without buffers none is armed.
        ring.rx.dry[0] = true;
        assert!(!ring.queue_receives(3));
        assert_eq!(ring.rx.rearm, [2, 7, 1, 3, 4]);
        assert_eq!((ring.rx.left, ring.arms), (5, 3));
        ring.rx.dry[0] = false;
        assert!(ring.queue_receives(usize::MAX));
        assert_eq!((ring.rx.rearm.len(), ring.rx.left, ring.arms), (0, 0, 8));
    }

    /// More receives to arm than the queue has room for, with sends from lent
    /// memory in it already: none is forgotten.
    #[test]
    fn a_full_queue_arms_every_receive() {
        use std::net::UdpSocket;
        if let Err(e) = probe() {
            eprintln!("SKIP: {e}");
            return;
        }
        let cfg = Config {
            sq_entries: 16,
            cq_entries: 1024,
            recv_buffers: 8,
            max_sockets: 256,
            ..Config::default()
        };
        let _alone = arming::many_sockets();
        for trains in [None, Some((2, 80 << 10)), Some((8, 0))] {
            let mut ring = Ring::new(&cfg).unwrap();
            let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
            let to = peer.local_addr().unwrap();
            let socks: Vec<_> = (0..200)
                .map(|_| UdpSocket::bind("127.0.0.1:0").unwrap())
                .collect();
            let mut ids = Vec::new();
            for (i, s) in socks.iter().enumerate() {
                let id = ring.register_socket(s, i as u64).unwrap();
                match trains {
                    Some((count, bytes)) => {
                        ring.set_train_buffers(count, bytes);
                        assert!(ring.arm_recv_trains(id, s).unwrap());
                    }
                    None => ring.arm_recv_from(id).unwrap(),
                }
                ids.push(id);
            }
            let free = ring.sq_free();
            assert!(free < socks.len(), "{free}");
            let block = [3; 1000];
            let mut got = vec![0; socks.len()];
            let end = Instant::now() + Duration::from_secs(20);
            for round in 1..=12 {
                for s in &socks {
                    for _ in 0..10 {
                        peer.send_to(&[1; 950], s.local_addr().unwrap()).unwrap();
                    }
                }
                for k in 0..free {
                    // SAFETY: `block` stays as it is to the end.
                    unsafe { ring.push_in_place(ids[k % 200], to, &block, 1000) }.unwrap();
                }
                assert_eq!(ring.sq_free(), 0);
                while got.iter().any(|&n| n != 10 * round) {
                    assert!(
                        Instant::now() < end,
                        "{trains:?}, round {round}: {got:?}, {:?}",
                        ring.stats()
                    );
                    let wait = Some(Duration::from_millis(5));
                    ring.submit_and_wait(1, wait).unwrap();
                    let mut cq = ring.completions();
                    while let Some(ev) = cq.next() {
                        let Event::Recv { token, .. } = ev else {
                            panic!("{ev:?}")
                        };
                        got[token as usize] += 1;
                    }
                }
                assert_eq!((ring.pending_sqes(), ring.tx.lent.len()), (0, 0));
            }
        }
    }
}
