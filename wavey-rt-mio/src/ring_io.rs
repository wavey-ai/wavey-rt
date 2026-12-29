//! The io_uring backend of [`Engine`] (Linux): the same datagram handling,
//! timers and train rules as the epoll backend, with the socket I/O going
//! through one [`uring::Ring`].
//!
//! * **Receive**: an engine that waits in the ring ([`Engine::open`]) has the
//!   ring watch its socket and reads it with `recvmmsg`, like the epoll
//!   backend. With 512 sessions between two machines that alone brought the
//!   median 15% (8 to 21) sooner than the ring's own receive, at the same CPU
//!   time. It also gets the kernel's `UDP_GRO` trains, for which the ring's
//!   own receive has no room: 1,650 to 2,000 instructions less in the kernel
//!   for each datagram of a frame. In CPU time that did not show between
//!   machines (without trains 3% less, -7 to +1, 43 pairs of runs). Trains
//!   through the ring ([`Ring::arm_recv_trains`]) cost the same as these
//!   reads, so they stay. An engine
//!   in its caller's poller receives through the ring: a multishot `RECVMSG`
//!   over provided buffers, each datagram handled where the kernel put it.
//!   It takes trains if told to (`receive`).
//! * **Send**: what a pass produces is staged here, back to back, and
//!   handed to the ring as `SEND` / `SENDMSG`+`UDP_SEGMENT` requests that
//!   the next `io_uring_enter` carries out. The staging is what lets a send
//!   the kernel could not take (a full socket buffer) be offered again:
//!   the ring itself forgets a send once it was submitted. Many messages at
//!   once go past the ring, in one `sendmmsg` ([`direct`]). For a receiver of
//!   many sessions, which answers them all, this is what saves CPU time.
//! * **One system call**: that `io_uring_enter` submits the sends and waits
//!   for the next datagram, wake or deadline ([`Engine::turn`]).

use super::*;
use crate::os::libc;
use crate::uring::{self, Event, Ring, SockId};
use batch::refusals::{Refusals, GSO_RETRY_US};
use std::os::fd::{AsRawFd, RawFd};
use std::ptr;

mod direct;
#[cfg(test)]
mod watch_tests;

/// Datagrams staged before they are submitted in the middle of a pass:
/// the epoll backend's send batch. A larger figure saves enters in a pass
/// that serves many sessions, and makes the first of them wait for the
/// rest to be sealed. Measured on Zen 5 with a frame of 8 datagrams for
/// every session at one instant (`Engine::open`, loopback, 12 pairs of
/// runs): 256 kB took 7 to 13% less CPU time from 64 sessions on and
/// brought the p99 forward, but with 16 the median came 15 microseconds
/// later (12 to 24). 64 kB took 17 to 19% more from 64 on. With large
/// batches only behind the third of a pass, 64 sessions took 9% less and
/// their median came 23 microseconds later (8 to 36; 24 pairs).
const STAGE_DATAGRAMS: usize = batch::BATCH;
/// Bytes of datagrams staged between two submits (more than
/// `STAGE_DATAGRAMS` full ones, for what a full socket leaves behind).
/// The kernel reads them here; the ring's arena holds the addresses only.
const STAGE_BYTES: usize = 128 << 10;
/// Messages (datagrams or trains) staged between two submits. A send's tag
/// holds its index here in `TAG_INDEX_BITS` bits.
const STAGE_RECS: usize = 1 << TAG_INDEX_BITS;
const TAG_INDEX_BITS: u32 = 10;
/// Batch numbers go round below this, so no tag equals [`uring::NO_TAG`].
const TAG_BATCHES: u16 = (1 << (16 - TAG_INDEX_BITS)) - 1;
/// How long an engine that waits in its ring leaves a full socket buffer
/// alone before it offers the kept datagrams again (microseconds). The
/// ring has no "writable" wake-up; an epoll loop gets one when half the
/// buffer has drained, which at a gigabit and the default buffer takes
/// longer than this.
const RETRY_US: u64 = 250;
/// How long after a send found the socket full messages are handed over one
/// at a time (see `Engine::ring_send_in_order`), microseconds.
const CAREFUL_US: u64 = 100_000;

const _: () = assert!(MAX_DATAGRAM_LEN + uring::RECVMSG_OVERHEAD <= RECV_BUFFER_LEN as usize);
const _: () = assert!(STAGE_RECS <= u16::MAX as usize);
const RECV_BUFFER_LEN: u32 = 2048;

/// Datagrams a turn reads from a watched socket before it answers them and
/// gives them to the caller, in an engine bound to `at`; the rest is for the
/// next turn. In a burst for many sessions the first ones wait for all that
/// is read with them; but reading it in parts can cost CPU time (a guess at
/// why: what waits in the socket meanwhile leaves the cache). Which matters
/// more depends on where the datagrams come from.
///
/// *From this machine* (a loopback address hears nothing else) a burst is
/// there all at once, and reading it in parts is as cheap. A frame of five
/// datagrams for each of 512 sessions, 20 times a second, against the ring's
/// own receive, which brought 256 at most (receiver's CPU time, 99th
/// percentile of the time from sending to delivery, 95% intervals):
///
/// ```text
/// 128      CPU -11 (-15, -6)%     p99 -12 (-17, -7)%
/// 256          -11 (-20, -1)%         -11 (-17, -4)%
/// 512          -13 (-20, -6)%          -7 (-13, -1)%
/// 2,048        -19 (-23, -14)%         +4 (-1, +11)%   (+8 (5, 11)% in another set)
/// ```
///
/// *Over a network card* it is the other way round. The same frames, 2,048
/// against 512:
///
/// ```text
/// 20 frames/s   CPU  -3 (-9, +3)%      p99  -1 (-7, +5)%     30 pairs of runs
/// 45 frames/s       -15 (-22, -6)%         -17 (-30, -2)%    11
/// ```
///
/// and at 100 frames/s, about as much as that receiver could take, 512 let
/// 2.8% of the media miss its 60 ms, 2,048 none (medians of 4 runs). So there
/// it is what the epoll backend reads.
pub(crate) fn read_most(at: SocketAddr) -> usize {
    if at.ip().is_loopback() {
        READ_MOST_LOCAL
    } else {
        MAX_READ_PER_PASS
    }
}
const READ_MOST_LOCAL: usize = 512;

/// The message is complete: nothing more may join it.
const CLOSED: u8 = 1;
/// The kernel had no room for it (`EAGAIN`, `ENOBUFS`): offer it again.
const RETRY: u8 = 2;
/// The kernel refused it as a train.
const REFUSED: u8 = 4;
/// It went to the kernel as a train (not split by the ring).
const TRAIN: u8 = 8;
/// The refusal was `EIO`.
const REFUSED_EIO: u8 = 16;

/// One staged message: a datagram, or a run of datagrams that leaves as a
/// GSO train.
#[derive(Clone, Copy)]
struct TxRec {
    off: u32,
    /// Bytes of the whole message.
    len: u32,
    /// Size of its first datagram (the segment size of a train).
    seg: u16,
    /// Datagrams in it.
    count: u16,
    /// Of those, datagrams the kernel refused for good.
    lost: u16,
    flags: u8,
    owner: usize,
    id: u32,
    dst: SocketAddr,
    expires: u64,
}

/// Send-side counters of a ring-backed engine.
#[derive(Clone, Copy, Default)]
pub(crate) struct RingTxStats {
    pub packets: u64,
    pub gso_trains: u64,
    pub gso_segments: u64,
    pub gso_rejects: u64,
    /// Failures reported after their batch had been settled (the kernel
    /// held completions back): counted, attributed to no session.
    pub late_errors: u64,
}

/// What a pass staged and the ring has not confirmed yet.
pub(crate) struct RingTx {
    buf: Box<[u8]>,
    pos: usize,
    recs: Vec<TxRec>,
    /// `recs[..pushed]` are with the ring since the last [`RingTx::settle`].
    pushed: usize,
    /// Datagrams in `recs[pushed..]`.
    staged: usize,
    /// Number of the current batch, part of every tag.
    batch: u16,
    /// Not before this time are kept datagrams offered again.
    pub retry_at: u64,
    /// How long a blocked engine waits before the next offer.
    retry_us: u64,
    /// Until then the socket counts as one that fills: one message an enter.
    careful_until: u64,
    gso: bool,
    /// Most bytes in a train.
    pub train_bytes: usize,
    /// Hosts that refused a train.
    refusals: Refusals,
    /// The ring switched this socket to plain sends: ask it for trains
    /// again once `refusals` allows them.
    gso_reenable: bool,
    /// The engine's clock at the last push or settle (microseconds).
    now: u64,
    first_error: Option<io::Error>,
    pub stats: RingTxStats,
    /// The engine's socket, for what goes past the ring.
    fd: RawFd,
    direct: Box<direct::Direct>,
    /// Many messages at once may go past the ring. Only where the ring
    /// watches the socket: with its multishot receive, 512 sessions had
    /// their p99 21 to 28% later that way.
    may_go_direct: bool,
    /// The socket was full for some of them. No completion says so: the
    /// next enter must not wait ([`settle`](Self::settle) comes after it).
    direct_refused: bool,
}

impl RingTx {
    fn new(fd: RawFd, gso: bool, retry_us: u64) -> Self {
        Self {
            buf: vec![0u8; STAGE_BYTES].into_boxed_slice(),
            pos: 0,
            recs: Vec::with_capacity(STAGE_RECS),
            pushed: 0,
            staged: 0,
            batch: 0,
            retry_at: 0,
            retry_us,
            careful_until: 0,
            gso,
            train_bytes: batch::GSO_MAX_BYTES,
            refusals: Refusals::new(),
            gso_reenable: false,
            now: 0,
            first_error: None,
            stats: RingTxStats::default(),
            fd,
            direct: direct::Direct::new(),
            may_go_direct: false,
            direct_refused: false,
        }
    }

    /// `sendmmsg` calls so far.
    pub fn direct_calls(&self) -> u64 {
        self.direct.calls
    }

    /// Room for one more datagram of any size before the next submit.
    #[inline]
    fn has_room(&self) -> bool {
        self.staged < STAGE_DATAGRAMS
            && self.pos + MAX_DATAGRAM_LEN <= self.buf.len()
            && self.recs.len() < STAGE_RECS
    }

    /// Where the next datagram is written.
    #[inline]
    fn slot(&mut self) -> &mut [u8] {
        &mut self.buf[self.pos..self.pos + MAX_DATAGRAM_LEN]
    }

    #[inline]
    fn has_unpushed(&self) -> bool {
        self.pushed < self.recs.len()
    }

    fn set_gso(&mut self, on: bool) {
        self.gso = on;
        self.gso_reenable = on;
        self.refusals.clear();
    }

    #[inline]
    fn gso_active(&self, now: u64) -> bool {
        self.gso && !self.refusals.off(now)
    }

    #[inline]
    fn trains_to(&self, dst: &SocketAddr, now: u64) -> bool {
        self.gso_active(now) && !(self.refusals.any(now) && self.refusals.contains(dst.ip(), now))
    }

    /// Takes in the `len` bytes just written to [`slot`](Self::slot). The
    /// rule for joining the message before it is `batch::train_len`'s (one
    /// destination, one non-zero connection id, equal sizes with an
    /// optional shorter last one, the kernel's segment limit, `train_bytes`),
    /// plus: one session.
    #[inline]
    fn commit(
        &mut self,
        len: usize,
        dst: SocketAddr,
        owner: usize,
        id: u32,
        expires: u64,
        now: u64,
    ) {
        let off = self.pos;
        self.pos += len;
        self.staged += 1;
        let conn = [
            self.buf[off + 4],
            self.buf[off + 5],
            self.buf[off + 6],
            self.buf[off + 7],
        ];
        if self.recs.len() > self.pushed {
            let last = self.recs.last_mut().unwrap();
            let at = last.off as usize;
            if last.flags & CLOSED == 0
                && last.owner == owner
                && last.dst == dst
                && len != 0
                && len <= last.seg as usize
                && (last.count as usize) < batch::GSO_MAX_SEGMENTS
                && last.len as usize + len <= self.train_bytes
                && self.buf[at + 4..at + 8] == conn
            {
                last.len += len as u32;
                last.count += 1;
                last.expires = last.expires.min(expires);
                if len < last.seg as usize {
                    last.flags |= CLOSED;
                }
                return;
            }
        }
        // A datagram with connection id 0 is a ClientHello: always alone.
        let alone = conn == [0; 4] || !self.trains_to(&dst, now);
        self.recs.push(TxRec {
            off: off as u32,
            len: len as u32,
            seg: len as u16,
            count: 1,
            lost: 0,
            flags: if alone { CLOSED } else { 0 },
            owner,
            id,
            dst,
            expires,
        });
    }

    /// A session is gone: what it still has staged is not sent.
    fn cancel(&mut self, owner: usize) {
        for r in &mut self.recs[self.pushed..] {
            if r.owner == owner {
                r.expires = 0;
            }
        }
    }

    /// Earliest expiry of what is staged and not yet with the ring.
    fn deadline(&self) -> Option<u64> {
        self.recs[self.pushed..].iter().map(|r| r.expires).min()
    }

    #[inline]
    fn tag(&self, index: usize) -> u16 {
        self.batch << TAG_INDEX_BITS | index as u16
    }

    /// Hands staged messages to the ring, in order, `most` of them. When the
    /// ring's queue or arena fills, what it holds is submitted (no wait) and
    /// the push goes on. Returns early, with the rest still staged, only
    /// when the kernel takes no submissions (its completion queue is backed
    /// up).
    fn push(&mut self, ring: &mut Ring, sock: SockId, now: u64, most: usize) -> io::Result<()> {
        self.now = now;
        if self.gso_reenable && self.gso_active(now) {
            self.gso_reenable = false;
            let _ = ring.set_gso(sock, true);
        }
        // (Not while the ring holds sends that must leave before these.)
        if self.may_go_direct
            && most == usize::MAX
            && self.recs.len() - self.pushed >= direct::FROM
            && ring.pending_sqes() == 0
        {
            self.push_direct(now);
        }
        let mut queued = 0usize;
        while self.pushed < self.recs.len() && queued < most {
            let i = self.pushed;
            let tag = self.tag(i);
            let r = &mut self.recs[i];
            if r.expires <= now {
                // Cancelled, or kept past its latency budget.
                r.lost = r.count;
                self.pushed += 1;
                self.staged -= r.count as usize;
                continue;
            }
            let bytes = &self.buf[r.off as usize..(r.off + r.len) as usize];
            ring.set_send_tag(tag);
            let mut flushed = false;
            loop {
                let segment = if r.count > 1 { r.seg.into() } else { usize::MAX };
                // SAFETY: `buf` is neither freed nor moved while the ring is
                // there (`RingIo` drops the ring first), and what is in it
                // up to `pushed` changes only in `settle`, which waits for the
                // kernel to have taken everything.
                let res = unsafe { ring.push_in_place(sock, r.dst, bytes, segment) };
                match res {
                    Ok(()) => {
                        if r.count > 1 && ring.gso_enabled(sock) {
                            r.flags |= TRAIN;
                        }
                        break;
                    }
                    Err(e) if e.is_backpressure() && !flushed => {
                        ring.submit()?;
                        if ring.pending_sqes() != 0 {
                            return Ok(());
                        }
                        flushed = true;
                    }
                    // Cannot be queued even on an empty ring.
                    Err(_) => {
                        r.lost = r.count;
                        break;
                    }
                }
            }
            self.pushed += 1;
            self.staged -= r.count as usize;
            queued += 1;
        }
        Ok(())
    }

    /// Sends what is staged with `sendmmsg`, in order. What the socket has no
    /// room for is kept for the next offer, as after a send of the ring. From
    /// a message on that is refused for any other reason, or has expired, the
    /// rest is left to [`push`](Self::push), which knows what to do about it.
    fn push_direct(&mut self, now: u64) {
        let rest = &self.recs[self.pushed..];
        let live = rest.iter().take_while(|r| r.expires > now).count();
        let (sent, error) = self.direct.send(self.fd, &self.buf, &rest[..live]);
        for r in &mut self.recs[self.pushed..self.pushed + sent] {
            if r.count > 1 {
                r.flags |= TRAIN;
            }
            self.staged -= r.count as usize;
        }
        self.pushed += sent;
        if matches!(error, Some(libc::EAGAIN | libc::ENOBUFS)) {
            for r in &mut self.recs[self.pushed..] {
                r.flags |= RETRY;
            }
            self.pushed = self.recs.len();
            self.staged = 0;
            self.direct_refused = true;
        }
    }

    /// The staged message a failed send's tag names, if it is one of the
    /// batch that is with the ring now.
    #[inline]
    fn rec_of(&mut self, tag: u16) -> Option<&mut TxRec> {
        let index = (tag & (STAGE_RECS as u16 - 1)) as usize;
        if tag == uring::NO_TAG || tag >> TAG_INDEX_BITS != self.batch || index >= self.pushed {
            self.stats.late_errors += 1;
            return None;
        }
        Some(&mut self.recs[index])
    }

    /// A send failed: the message itself, or one of the plain datagrams a
    /// refused train was sent again as.
    fn note_error(&mut self, tag: u16, errno: i32, bytes: u32) {
        let Some(r) = self.rec_of(tag) else {
            return;
        };
        let transient = matches!(errno, libc::EAGAIN | libc::ENOBUFS);
        if r.count == 1 || bytes == r.len {
            if transient {
                // Nothing of it left: it can be offered again as it is.
                r.flags |= RETRY;
                return;
            }
            r.lost = r.count;
        } else {
            // One datagram of a train that went out singly. Which one is
            // not known, so it cannot be kept for another try.
            r.lost = (r.lost + 1).min(r.count);
        }
        if !transient && r.owner != NO_OWNER && self.first_error.is_none() {
            self.first_error = Some(io::Error::from_raw_os_error(errno));
        }
    }

    /// What the ring reports about a send (events of any other kind say
    /// nothing about one).
    fn note_send(&mut self, ev: Event<'_>, now: u64) {
        match ev {
            Event::SendError {
                errno, bytes, tag, ..
            } => self.note_error(tag, errno, bytes),
            Event::GsoRefused {
                errno, resent, tag, ..
            } => self.note_refused(tag, errno, resent),
            Event::GsoDisabled {
                errno, resent, tag, ..
            } => {
                // The ring stopped building trains on the socket: singly
                // for a minute, then it is asked for them again.
                self.refusals.switch_off(now.saturating_add(GSO_RETRY_US));
                self.gso_reenable = true;
                self.note_refused(tag, errno, resent);
            }
            Event::Recv { .. } | Event::RecvError { .. } | Event::Wake => {}
        }
    }

    /// The kernel refused a message as a train. `resent`: the ring queued
    /// its datagrams again singly (their failures follow as errors).
    fn note_refused(&mut self, tag: u16, errno: i32, resent: bool) {
        let Some(r) = self.rec_of(tag) else {
            return;
        };
        r.flags |= REFUSED;
        if errno == libc::EIO {
            r.flags |= REFUSED_EIO;
        }
        if !resent {
            r.lost = r.count;
        }
    }

    /// Closes the batch that is with the ring, once the kernel has taken
    /// all of it: `account(owner, id, sent, dropped)` for every message,
    /// except those the kernel had no room for, which stay staged (in
    /// order, ahead of anything staged since) for the next offer. Returns
    /// whether any did.
    fn settle(&mut self, now: u64, mut account: impl FnMut(usize, u32, u64, u64)) -> bool {
        self.now = now;
        self.direct_refused = false;
        let mut blocked = false;
        let (mut keep, mut pos, mut staged) = (0usize, 0usize, 0usize);
        for i in 0..self.recs.len() {
            let mut r = self.recs[i];
            if i < self.pushed {
                if r.flags & REFUSED != 0 && r.lost == 0 {
                    // The same datagrams left singly: it is the train this
                    // path refuses, not the destination. (A batch may hold
                    // many trains to one host, all refused together: they
                    // are one refusal, as on the epoll backend, which plans
                    // anew after the first.)
                    let eio = r.flags & REFUSED_EIO != 0;
                    let trains = self.stats.gso_trains;
                    if self.refusals.insert(r.dst.ip(), eio, trains, now) {
                        self.stats.gso_rejects += 1;
                    }
                }
                if r.flags & RETRY == 0 || r.expires <= now {
                    let lost = if r.flags & RETRY != 0 { r.count } else { r.lost };
                    let sent = u64::from(r.count - lost);
                    self.stats.packets += sent;
                    if r.flags & (TRAIN | REFUSED) == TRAIN && sent != 0 {
                        // Counted here, when it has left: a train may be
                        // offered to a full socket many times.
                        self.stats.gso_trains += 1;
                        self.stats.gso_segments += sent;
                    }
                    account(r.owner, r.id, sent, u64::from(lost));
                    continue;
                }
                blocked = true;
                r.flags = CLOSED;
                r.lost = 0;
            }
            let (off, len) = (r.off as usize, r.len as usize);
            if off != pos {
                self.buf.copy_within(off..off + len, pos);
                r.off = pos as u32;
            }
            pos += len;
            staged += r.count as usize;
            self.recs[keep] = r;
            keep += 1;
        }
        self.recs.truncate(keep);
        self.pos = pos;
        self.pushed = 0;
        self.staged = staged;
        self.batch = (self.batch + 1) % TAG_BATCHES;
        if blocked {
            self.retry_at = now.saturating_add(self.retry_us);
            self.careful_until = now.saturating_add(CAREFUL_US);
        }
        blocked
    }
}

/// A ring that is only ever touched through `&mut Engine`.
struct RingCell(Ring);
// SAFETY: `Ring` is `Send` and not `Sync` because its methods must not run
// on two threads at once. `RingCell` is private to this module and every
// use of the ring inside goes through `&mut RingIo`, reached from
// `&mut Engine` only; no `&self` method of `Engine` or `RingIo` touches it
// (the counters `Engine::io_stats` reports are copied into plain fields of
// `RingIo` after each submit). A shared `&Engine` therefore cannot reach
// the ring at all.
unsafe impl Sync for RingCell {}

/// The ring side of a ring-backed [`Engine`].
pub(crate) struct RingIo {
    ring: RingCell,
    sock: SockId,
    /// For engines that wait in the ring ([`Engine::open`]).
    pub waker: Option<uring::Waker>,
    pub tx: RingTx,
    /// A waker fired since the flag was last taken.
    pub woken: bool,
    /// `io_uring_enter` calls so far.
    pub enters: u64,
    /// Datagrams received through the ring so far.
    pub datagrams: u64,
    /// The same when the pass began ([`Engine::ring_first_look`]).
    before_pass: u64,
    /// The ring watches the socket and the engine reads it; else the ring
    /// receives. (See the module docs.)
    pub watches: bool,
    /// The ring receives, and trains whole.
    trains: bool,
    /// The last enter left deferred work behind: its receive yielded with
    /// datagrams still in the socket. Sampled as the enter returns, before
    /// anything that arrives later can set the same flag.
    yielded: bool,
    /// When the wait of the next sleep was reckoned.
    asked: Option<Instant>,
}

impl RingIo {
    /// A ring with `sock` registered and its receive, or its watch, armed
    /// (the kernel sees both at the first submit, on the thread that makes
    /// it). `trains`: a ring that receives is to take trains.
    pub fn new(sock: &UdpSocket, gso: bool, own_wait: bool, trains: bool) -> io::Result<Self> {
        Self::build(sock, gso, own_wait, trains, uring::Config::default())
    }

    fn build(
        sock: &UdpSocket,
        gso: bool,
        own_wait: bool,
        trains: bool,
        base: uring::Config,
    ) -> io::Result<Self> {
        uring::probe().map_err(io::Error::from)?;
        let mut ring = Ring::new(&uring::Config {
            recv_buffer_len: RECV_BUFFER_LEN,
            send_arena_bytes: STAGE_BYTES,
            // One socket for the ring's whole life.
            max_sockets: 2,
            ..base
        })?;
        // The engine has a rule of its own for that (`direct`).
        ring.set_send_batches(false);
        let id = ring.register_socket(sock, 0)?;
        let trains = if own_wait {
            ring.watch(id)?;
            false
        } else {
            // The caller's poll watches the socket already.
            receive(&mut ring, id, sock, trains)?
        };
        let waker = if own_wait {
            Some(ring.waker()?)
        } else {
            None
        };
        let mut tx = RingTx::new(sock.as_raw_fd(), gso, if own_wait { RETRY_US } else { 0 });
        tx.may_go_direct = own_wait;
        Ok(Self {
            ring: RingCell(ring),
            sock: id,
            waker,
            tx,
            woken: false,
            enters: 0,
            datagrams: 0,
            before_pass: 0,
            watches: own_wait,
            trains,
            yielded: false,
            asked: None,
        })
    }
}

/// Arms the receive of an engine in its caller's poll; true if it takes trains
/// whole. That needs buffers that several messages can share: where the kernel
/// has none (before Linux 7.1) each datagram would take one of 64 KiB.
///
/// Only when the engine was told to ([`UdpGro::On`]). [`UdpGro::Auto`] stays
/// without: with frames of 8 datagrams for 1 to 64 sessions trains save 5 to
/// 8% of the machine's cycles, but where 512 sessions get theirs at the same
/// instant from a sender on the same machine, the engine sleeps and is woken
/// nine times as often (it keeps up). That costs 12% more (+10 to +14, 52 runs
/// a side) and, the sender paying for the wakes, brings the median datagram
/// 0.9 ms later. With the frames spread over the frame time trains saved 5 to
/// 7% there too, and between two machines the burst cost the same (-6 to +1%)
/// and its last datagrams came 5 ms sooner (both with a variant that turned
/// trains on by itself).
fn receive(ring: &mut Ring, id: SockId, sock: &UdpSocket, trains: bool) -> io::Result<bool> {
    if trains {
        ring.make_train_buffers();
        if ring.train_buffers_shared() {
            return ring.arm_recv_trains(id, sock);
        }
    }
    ring.arm_recv_from(id)?;
    Ok(false)
}

impl Engine {
    /// See [`Engine::set_gso`].
    pub(crate) fn ring_set_gso(&mut self, on: bool) {
        if let Some(io) = self.ring.as_mut() {
            io.tx.set_gso(on);
        }
    }

    /// See [`Engine::set_max_train_bytes`].
    pub(crate) fn ring_set_train_bytes(&mut self, bytes: usize) {
        if let Some(io) = self.ring.as_mut() {
            io.tx.train_bytes = bytes;
        }
    }

    /// True while trains are built (as of the last submit).
    pub(crate) fn ring_gso_active(&self) -> bool {
        self.ring
            .as_ref()
            .is_some_and(|io| io.tx.gso_active(io.tx.now))
    }

    pub(crate) fn ring_cancel(&mut self, owner: usize) {
        if let Some(io) = self.ring.as_mut() {
            io.tx.cancel(owner);
        }
    }

    /// When datagrams kept for a full socket need attention: at the next
    /// offer, which also drops those that have expired. Nothing is offered
    /// before that time, so an expiry ahead of it is no deadline of its own:
    /// a turn that woke for one could do nothing but ask again.
    pub(crate) fn ring_deadline(&self) -> Option<u64> {
        let io = self.ring.as_ref()?;
        // What a pass has just staged leaves with the next submit: only
        // datagrams kept for a full socket wait for a time.
        if !self.blocked || !io.tx.has_unpushed() {
            return None;
        }
        if io.tx.retry_us == 0 {
            // The caller's poller reports when the socket has room, and
            // every `service` offers.
            return io.tx.deadline();
        }
        Some(io.tx.retry_at)
    }

    /// When a blocked engine may run its due sessions again.
    pub(crate) fn ring_retry_at(&self, now: u64) -> u64 {
        match self.ring.as_ref() {
            Some(io) if io.tx.retry_us != 0 => io.tx.retry_at.max(now),
            _ => now.saturating_add(1_000),
        }
    }

    /// The ring's `stage`: the session writes its datagrams straight into
    /// the staging area.
    pub(crate) fn stage_ring(&mut self, idx: usize, now: u64) -> io::Result<()> {
        for _ in 0..MAX_SEND_PER_SESSION {
            if !self.ring.as_ref().is_some_and(|io| io.tx.has_room()) {
                self.ring_flush(now)?;
                if self.blocked || !self.ring.as_ref().is_some_and(|io| io.tx.has_room()) {
                    break;
                }
            }
            let Some(io) = self.ring.as_mut() else {
                break;
            };
            let e = &mut self.slots[idx];
            let s = e.session.as_mut().unwrap();
            let Some((path, n)) = s.poll_transmit(now, io.tx.slot()) else {
                break;
            };
            let expires = now.saturating_add(s.latency_us().clamp(1, 100_000));
            let dst = *destination(s, path, &e.peer);
            io.tx.commit(n, dst, idx, e.local_id, expires, now);
        }
        Ok(())
    }

    /// The ring's `stage_one` (one datagram, for sessions under a limit).
    pub(crate) fn stage_one_ring(&mut self, idx: usize, now: u64) -> io::Result<Option<usize>> {
        if !self.ring.as_ref().is_some_and(|io| io.tx.has_room()) {
            self.ring_flush(now)?;
            if self.blocked || !self.ring.as_ref().is_some_and(|io| io.tx.has_room()) {
                return Ok(None);
            }
        }
        let Some(io) = self.ring.as_mut() else {
            return Ok(None);
        };
        let e = &mut self.slots[idx];
        let s = e.session.as_mut().unwrap();
        let Some((path, n)) = s.poll_transmit(now, io.tx.slot()) else {
            return Ok(None);
        };
        let expires = now.saturating_add(s.latency_us().clamp(1, 100_000));
        let dst = *destination(s, path, &e.peer);
        io.tx.commit(n, dst, idx, e.local_id, expires, now);
        Ok(Some(n))
    }

    /// The ring's `queue_hello`.
    pub(crate) fn queue_hello_ring(&mut self, now: u64, dst: SocketAddr, bytes: &[u8]) {
        if self.hello_direct {
            // Outside a pass (`connect`): the hello leaves now, with a
            // plain send, and the ring is left for its own thread.
            if self.sock.send_to(bytes, dst).is_ok() {
                if let Some(io) = self.ring.as_mut() {
                    io.tx.stats.packets += 1;
                }
            }
            return;
        }
        if !self.ring.as_ref().is_some_and(|io| io.tx.has_room()) {
            if !self.blocked {
                let _ = self.ring_flush(now);
            }
            if !self.ring.as_ref().is_some_and(|io| io.tx.has_room()) {
                return;
            }
        }
        let Some(io) = self.ring.as_mut() else {
            return;
        };
        io.tx.slot()[..bytes.len()].copy_from_slice(bytes);
        io.tx.commit(
            bytes.len(),
            dst,
            NO_OWNER,
            0,
            now.saturating_add(HELLO_EXPIRY_US),
            now,
        );
    }

    /// One `io_uring_enter` (or none, when there is nothing to submit and
    /// the kernel holds nothing): submits what is staged and waits.
    /// `wait`: `Some(0)` does not wait, `None` waits without limit. What is
    /// kept for a full socket stays (`ring_send_in_order` offers it).
    pub(crate) fn ring_enter(&mut self, now_us: u64, wait: Option<Duration>) -> io::Result<()> {
        let most = if self.blocked { 0 } else { usize::MAX };
        self.ring_push_enter(now_us, most, wait)
    }

    /// As [`ring_enter`](Self::ring_enter), but datagrams do not end the wait
    /// ([`Ring::submit_and_wait_quiet`]). `false` if they could, or if there
    /// was no sleep at all.
    fn ring_enter_quiet(&mut self, now_us: u64, wait: Duration) -> io::Result<bool> {
        let Some(io) = self.ring.as_mut() else {
            return Ok(false);
        };
        if io.tx.has_unpushed() {
            io.tx.push(&mut io.ring.0, io.sock, now_us, usize::MAX)?;
        }
        if io.tx.direct_refused {
            return self.ring_enter(now_us, Some(Duration::ZERO)).map(|()| false);
        }
        let before = io.ring.0.quiet_waits();
        let res = io.ring.0.submit_and_wait_quiet(wait);
        io.enters = io.ring.0.stats().enters;
        io.yielded = io.ring.0.kernel_has_work();
        res.map(|_| io.ring.0.quiet_waits() != before)
    }

    /// Whether a sleep of this engine's thread can be kept from datagrams.
    pub(crate) fn can_be_quiet(&self) -> bool {
        (self.ring.as_ref()).is_none_or(|io| io.ring.0.can_be_quiet())
    }

    fn ring_push_enter(
        &mut self,
        now_us: u64,
        most: usize,
        wait: Option<Duration>,
    ) -> io::Result<()> {
        let Some(io) = self.ring.as_mut() else {
            return Ok(());
        };
        if most != 0 && io.tx.has_unpushed() {
            io.tx.push(&mut io.ring.0, io.sock, now_us, most)?;
        }
        let res = match wait {
            _ if io.tx.direct_refused => io.ring.0.submit_and_wait(0, None),
            Some(d) if d.is_zero() => io.ring.0.submit_and_wait(0, None),
            wait => {
                let from = io.asked.take().unwrap_or_else(Instant::now);
                io.ring.0.submit_and_wait_from(from, wait)
            }
        };
        io.enters = io.ring.0.stats().enters;
        io.yielded = io.ring.0.kernel_has_work();
        res.map(drop)
    }

    /// Sends what is staged one message an enter while the socket is full or
    /// has lately been, and stops at the first that finds no room.
    ///
    /// The kernel carries out each send of a batch by itself: one that finds
    /// the buffer full fails, and the next succeeds if a datagram left the
    /// buffer in between. In a batch, a session's later datagrams would so
    /// overtake its earlier ones (`sendmmsg` stops at the first failure),
    /// and its receiver would ask for what was never lost. Only the batch
    /// that first finds the socket full can still do that. It also spares
    /// the copy and the failing sends of everything behind the first.
    fn ring_send_in_order(
        &mut self,
        now_us: u64,
        failed: &mut Option<io::Error>,
    ) -> io::Result<()> {
        // (Bounded: the kernel may take no submissions for a while.)
        for _ in 0..STAGE_RECS {
            let Some(io) = self.ring.as_ref() else {
                break;
            };
            let due = if self.blocked {
                now_us >= io.tx.retry_at
            } else {
                now_us < io.tx.careful_until
            };
            if !due || !io.tx.has_unpushed() {
                break;
            }
            self.ring_push_enter(now_us, 1, Some(Duration::ZERO))?;
            self.ring_harvest(now_us, failed);
            self.ring_settle(now_us)?;
            if self.blocked {
                break;
            }
        }
        Ok(())
    }

    /// Submits what is staged, without waiting, and takes the results.
    ///
    /// When `push` sent everything directly via `sendmmsg` (or marked a full
    /// socket for retry) and queued no SQEs on the ring, we settle straight
    /// away without an `io_uring_enter` or `ring_harvest`: under continuous
    /// arrivals `SQ_TASKRUN` is set, so an empty enter would pay a full
    /// syscall and task-work pass on every 64-datagram flush.
    fn ring_send_now(&mut self, now_us: u64, failed: &mut Option<io::Error>) -> io::Result<()> {
        self.ring_send_in_order(now_us, failed)?;
        if self.blocked || !self.ring_unpushed() {
            return Ok(());
        }
        let need_enter = {
            let Some(io) = self.ring.as_mut() else {
                return Ok(());
            };
            io.tx.push(&mut io.ring.0, io.sock, now_us, usize::MAX)?;
            io.ring.0.pending_sqes() != 0
        };
        if need_enter {
            self.ring_push_enter(now_us, 0, Some(Duration::ZERO))?;
            self.ring_harvest(now_us, failed);
        }
        self.ring_settle(now_us)?;
        Ok(())
    }

    /// Handles every completion the ring holds: datagrams, failed sends,
    /// wakes. Returns the number of datagrams.
    pub(crate) fn ring_harvest(&mut self, now_us: u64, failed: &mut Option<io::Error>) -> usize {
        // Out of `self` while datagram handlers borrow the engine. Nothing
        // they call sends (output is staged by the pass that follows).
        let Some(mut io) = self.ring.take() else {
            return 0;
        };
        let mut got = 0usize;
        let mut any = false;
        {
            let RingIo {
                ring, tx, woken, ..
            } = &mut *io;
            let mut cq = ring.0.completions();
            let n = if self.crowded() { cq.waiting() } else { 0 };
            let mut ahead = self
                .spread_out(n, |k| cq.conn_id(k))
                .then(|| self.look_ahead(|k| cq.conn_id(k)));
            loop {
                if let Some(next) = ahead.as_mut() {
                    self.hint(next, cq.conn_id(DISTANCE));
                }
                let Some(ev) = cq.next() else { break };
                any = true;
                match ev {
                    Event::Recv {
                        addr: Some(from),
                        data,
                        truncated: false,
                        ..
                    } => {
                        got += 1;
                        self.handle_incoming_dgram(now_us, from, data);
                    }
                    // Longer than any datagram of ours.
                    Event::Recv { .. } => got += 1,
                    Event::SendError { .. }
                    | Event::GsoRefused { .. }
                    | Event::GsoDisabled { .. } => tx.note_send(ev, now_us),
                    Event::RecvError { errno, rearmed, .. } => {
                        if !rearmed && failed.is_none() {
                            *failed = Some(io::Error::from_raw_os_error(errno));
                        }
                    }
                    Event::Wake => *woken = true,
                }
            }
        }
        io.datagrams += got as u64;
        self.rx_ready |= io.ring.0.take_readable();
        // The ring must be submitted to before it receives again (its
        // buffers ran out, say). A loop that sleeps in its own poller has
        // to come straight back for that; one that waits in the ring
        // submits with its next wait anyway. After an enter that brought
        // nothing the kernel's flag is not believed: that enter ran all
        // there was to run, a datagram that came later rings the caller's
        // poller, and the flag can be stale (`Ring::kernel_has_work`), which
        // would keep the caller spinning.
        self.read_again = self.registry.is_some()
            && (io.ring.0.wants_submit() || (any && io.ring.0.kernel_has_work()));
        self.ring = Some(io);
        if let Some(link) = self.shard.as_mut() {
            if link.dirty {
                link.post_all();
            }
        }
        got
    }

    /// One enter with `wait`, then everything it brought.
    fn ring_take(
        &mut self,
        now_us: u64,
        wait: Option<Duration>,
        failed: &mut Option<io::Error>,
    ) -> io::Result<usize> {
        self.ring_enter(now_us, wait)?;
        let got = self.ring_harvest(now_us, failed);
        self.ring_settle(now_us)?;
        Ok(got + self.ring_take_rest(now_us, got, failed)?)
    }

    /// What an enter that brought `last` datagrams left in the socket.
    ///
    /// A watched socket is read here, once the watch has fired: the epoll
    /// backend's read. Where the ring receives, a receive that yielded in
    /// the middle of a burst (it does after every 33rd datagram, since Linux
    /// 6.8) carries on at the next enter on some kernels: further enters take
    /// the rest, until one brings nothing.
    fn ring_take_rest(
        &mut self,
        now_us: u64,
        last: usize,
        failed: &mut Option<io::Error>,
    ) -> io::Result<usize> {
        let Some(io) = self.ring.as_ref() else {
            return Ok(0);
        };
        if io.watches {
            let read0 = self.ring_read();
            if let Err(e) = self.read_socket(now_us) {
                failed.get_or_insert(e);
            }
            return Ok((self.ring_read() - read0) as usize);
        }
        self.unread = false;
        if last == 0 || !io.yielded {
            return Ok(0);
        }
        let mut got = 0usize;
        while got < MAX_READ_PER_PASS
            && self
                .ring
                .as_ref()
                .is_some_and(|io| io.ring.0.kernel_has_work())
        {
            self.ring_enter(now_us, Some(Duration::ZERO))?;
            let more = self.ring_harvest(now_us, failed);
            self.ring_settle(now_us)?;
            if more == 0 {
                break;
            }
            got += more;
        }
        Ok(got)
    }

    /// Books the sends of the batch the kernel has taken and keeps what it
    /// had no room for.
    fn ring_settle(&mut self, now_us: u64) -> io::Result<()> {
        let Some(io) = self.ring.as_mut() else {
            return Ok(());
        };
        if io.tx.pushed == 0 || io.ring.0.pending_sqes() != 0 {
            return Ok(());
        }
        let slots = &mut self.slots;
        let blocked = io.tx.settle(now_us, |owner, id, sent, lost| {
            if let Some(e) = slots.get_mut(owner) {
                if e.local_id == id {
                    e.sent += sent;
                    e.dropped += lost;
                }
            }
        });
        if let Some(e) = io.tx.first_error.take() {
            self.send_error.get_or_insert(e);
        }
        if blocked != self.blocked {
            self.blocked = blocked;
            if let Some(registry) = self.registry.as_ref() {
                // The caller's poller reports when the socket has room.
                let interest = if blocked {
                    Interest::READABLE | Interest::WRITABLE
                } else {
                    Interest::READABLE
                };
                registry.reregister(&self.sock, self.token, interest)?;
            }
        }
        Ok(())
    }

    /// Submits what is staged now, without waiting, and takes the results:
    /// used when the staging area is full in the middle of a pass and at
    /// the end of a pass that has no wait behind it.
    pub(crate) fn ring_flush(&mut self, now_us: u64) -> io::Result<()> {
        let mut failed = None;
        self.ring_send_now(now_us, &mut failed)?;
        if let Some(e) = failed {
            // Reported when the pass is complete, like a refused send.
            self.send_error.get_or_insert(e);
        }
        Ok(())
    }

    /// A pass begins that looks for arrivals among its reports.
    pub(crate) fn ring_first_look(&mut self) {
        if let Some(io) = self.ring.as_mut() {
            io.before_pass = io.datagrams;
        }
    }

    /// Whether something has arrived since then, as far as the ring shows it
    /// without a system call. `None`: ask the socket (always, without a ring).
    ///
    /// The kernel marks the ring when its watch or its receive has something
    /// to do, and does it at the next enter; until then the datagram lies in
    /// the socket. No mark: nothing came. A mark can be older than the last
    /// read, or for a wake. (Without `DEFER_TASKRUN` any system call can have
    /// received the datagram: then its completion is there.)
    pub(crate) fn ring_look(&mut self) -> Option<bool> {
        let io = self.ring.as_mut()?;
        // Taken in by a submit in the middle of the pass, or about to be.
        if io.datagrams != io.before_pass || io.ring.0.completions().waiting() != 0 {
            return Some(true);
        }
        let marked = io.ring.0.kernel_has_work() || (io.watches && self.rx_ready);
        (!marked).then_some(false)
    }

    fn ring_watches(&self) -> bool {
        self.ring.as_ref().is_some_and(|io| io.watches)
    }

    fn ring_unpushed(&self) -> bool {
        self.ring.as_ref().is_some_and(|io| io.tx.has_unpushed())
    }

    /// Before a pass computes something long (key exchanges): what it has
    /// staged so far leaves now instead of waiting for the pass's submit.
    pub(crate) fn ring_flush_staged(&mut self, now_us: u64) {
        if !self.blocked && self.ring_unpushed() {
            if let Err(e) = self.ring_flush(now_us) {
                self.send_error.get_or_insert(e);
            }
        }
    }

    /// Where the ring receives: the trains so far, the datagrams in them, and
    /// whether there can be more.
    pub(crate) fn ring_trains(&self) -> Option<(u64, u64, bool)> {
        let io = self.ring.as_ref().filter(|io| !io.watches)?;
        let (trains, datagrams) = io.ring.0.trains();
        Some((trains, datagrams, io.trains))
    }

    /// Datagrams read so far, by the ring and by the engine.
    pub(crate) fn ring_read(&self) -> u64 {
        self.ring.as_ref().map_or(0, |io| io.datagrams)
            + self.rx_batch.as_ref().map_or(0, |rx| rx.stats.packets)
    }

    /// Whether a waker fired since the last call. Any enter may bring the
    /// wake, also one that only submits in the middle of a pass.
    fn ring_take_woken(&mut self) -> bool {
        self.ring
            .as_mut()
            .is_some_and(|io| std::mem::take(&mut io.woken))
    }

    /// See [`Engine::shutdown`].
    pub(crate) fn ring_shutdown(&mut self) -> io::Result<()> {
        match self.ring.as_mut() {
            Some(io) => io.ring.0.shutdown(),
            None => Ok(()),
        }
    }

    /// [`Engine::service`] on the ring: take what arrived, run the pass,
    /// submit what it staged. No wait.
    pub(crate) fn service_ring(&mut self, now: Instant) -> io::Result<()> {
        let now_us = self.now_us(now);
        self.turns += 1;
        let mut failed = None;
        self.ring_send_in_order(now_us, &mut failed)?;
        self.ring_take(now_us, Some(Duration::ZERO), &mut failed)?;
        if self.registry.is_some() {
            self.note_look(now, self.ring_read());
        }
        self.run_pass(now_us)?;
        self.ring_send_now(now_us, &mut failed)?;
        self.trim_rx();
        self.tidy(now_us);
        pass_result(failed, &mut self.send_error)
    }

    /// [`Engine::turn`] on the ring.
    pub(crate) fn turn_ring(
        &mut self,
        mut now: Instant,
        deadline: Option<Instant>,
    ) -> io::Result<Turn> {
        if std::mem::take(&mut self.service_unread)
            && (self.holds_media() || !self.accepted.is_empty())
        {
            if let Some(io) = self.ring.as_ref() {
                io.ring.0.check_thread()?;
            }
            return pass_result(None, &mut self.send_error).map(|()| Turn {
                datagrams: 0,
                woken: false,
                ready: true,
                timed_out: false,
                expired: !self.adm.expired.is_empty(),
            });
        }
        let seen = self.seen();
        let read0 = self.ring_read();
        let mut failed: Option<io::Error> = None;
        let mut woken = false;
        loop {
            let mut now_us = self.now_us(now);
            self.turns += 1;
            // Due timers, what the application queued, handshake work:
            // staged, not yet submitted.
            if let Err(e) = self.run_pass(now_us) {
                failed.get_or_insert(e);
            }
            self.trim_rx();
            // (Nothing, unless the socket is or was just full.)
            self.ring_send_in_order(now_us, &mut failed)?;
            // A submit in the middle of the pass brings what has arrived,
            // like any other: datagrams, and the wake this turn must not
            // sleep through.
            woken |= self.ring_take_woken();
            let visible = self.ring_read() != read0
                || woken
                || seen != self.seen()
                || failed.is_some()
                || self.send_error.is_some();
            // The pass took its time (sealing, sending, key exchanges): the
            // deadline and the engine's timers count from here. (`now_us`
            // stays the pass's own time for the submit below: what the pass
            // has just staged has not waited, however long it took.)
            now = Instant::now();
            let expired = deadline.is_some_and(|d| d <= now);
            let wait = if visible || expired {
                Some(Duration::ZERO)
            } else {
                let until = deadline.map(|d| d.saturating_duration_since(now));
                match (self.next_timeout(now), until) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
            };
            let wait = self.prepare_wait(wait);
            // This turn's one system call: the staged sends leave and the
            // thread sleeps until a datagram, a wake or the deadline. (With
            // `feedback_wait_us`, while many datagrams arrive: they leave,
            // it sleeps, and it takes what came.)
            let quiet = self.quiet_wait(wait);
            // The watch may have fired during a submit. It does not fire
            // again for what is there already, so only a wait that datagrams
            // do not end may follow.
            let wait = if quiet.is_none() && self.rx_ready && self.ring_watches() {
                Some(Duration::ZERO)
            } else {
                wait
            };
            if let Some(quiet) = quiet {
                if self.ring_enter_quiet(now_us, quiet)? {
                    self.quiet.woke(now);
                    // Much has come meanwhile, on purpose: read it in one go.
                    self.read_most = MAX_READ_PER_PASS;
                }
            } else {
                if let Some(io) = self.ring.as_mut() {
                    io.asked = Some(now);
                }
                self.ring_enter(now_us, wait)?;
            }
            // What a submit without a wait brings belongs to the pass, and is
            // handled at its time. (With the time after the pass, the slowest
            // frames of 512 sessions came some 10 ms later.)
            if wait != Some(Duration::ZERO) {
                now = Instant::now();
                now_us = self.now_us(now);
            }
            let got = self.ring_harvest(now_us, &mut failed);
            self.ring_settle(now_us)?;
            // What the watch reported, or the rest of a long burst, before
            // anything is answered.
            let rest = self.ring_take_rest(now_us, got, &mut failed);
            self.read_most = read_most(self.local_addr);
            rest?;
            self.note_look(now, self.ring_read());
            woken |= self.ring_take_woken();
            let arrived = self.ring_read() != read0;
            if arrived || woken {
                // What the datagrams call for (feedback, NAKs, repairs,
                // handshake answers) leaves before the caller gets the
                // thread back, as it does in `service`.
                if let Err(e) = self.run_pass(now_us) {
                    failed.get_or_insert(e);
                }
                self.ring_send_now(now_us, &mut failed)?;
            }
            // (What has come due while it slept goes first. The next pass sends
            // it, and does not sleep, since this is due as well.)
            let late = !(arrived || woken || wait == Some(Duration::ZERO))
                && self.tidy.at_us <= now_us
                && self.something_due(now_us);
            if !late {
                self.tidy(now_us);
            }
            if visible
                || expired
                || arrived
                || woken
                || deadline.is_some_and(|d| d <= now)
                || seen != self.seen()
            {
                break;
            }
            // Only an engine timer ran out: the next pass stages what it
            // calls for and the next enter submits it and waits again. The
            // loop must never go round on a clock that stands still.
            now = Instant::now();
        }
        let datagrams = (self.ring_read() - read0) as usize;
        let ready = self.holds_media() || !self.accepted.is_empty();
        match pass_result(failed, &mut self.send_error) {
            Ok(()) => Ok(Turn {
                datagrams,
                woken,
                ready,
                timed_out: datagrams == 0 && !woken && !ready && seen.1 == self.seen().1,
                expired: !self.adm.expired.is_empty(),
            }),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use batch::refusals::PLACES;
    use std::sync::mpsc::RecvTimeoutError;

    fn dst(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// Stages one datagram of `len` bytes with connection id `conn`.
    fn put(tx: &mut RingTx, len: usize, conn: u32, to: SocketAddr, owner: usize) {
        let slot = tx.slot();
        slot[..len].fill(owner as u8);
        slot[4..8].copy_from_slice(&conn.to_be_bytes());
        tx.commit(len, to, owner, 7, 1_000_000, 10);
    }

    fn shape(tx: &RingTx) -> Vec<(u16, u32)> {
        tx.recs.iter().map(|r| (r.count, r.len)).collect()
    }

    /// The same cases as `batch::tests::train_groups_equal_sizes...`: the
    /// ring's staging groups datagrams by the rule the epoll sender uses.
    #[test]
    fn staging_builds_trains_by_the_engine_rule() {
        let mut tx = RingTx::new(-1, true, 0);
        // Equal sizes join; a shorter one joins and ends the train.
        for len in [1200, 1200, 1200, 700, 1200] {
            put(&mut tx, len, 9, dst(1), 0);
        }
        assert_eq!(shape(&tx), [(4, 4300), (1, 1200)]);
        // A longer one never joins.
        put(&mut tx, 1300, 9, dst(1), 0);
        assert_eq!(shape(&tx)[2], (1, 1300));
        // Another destination, connection id or session starts a new one.
        put(&mut tx, 1300, 9, dst(2), 0);
        put(&mut tx, 1300, 8, dst(2), 0);
        put(&mut tx, 1300, 8, dst(2), 1);
        assert_eq!(tx.recs.len(), 6);
        // Hellos (connection id 0) travel alone.
        put(&mut tx, 100, 0, dst(3), 2);
        put(&mut tx, 100, 0, dst(3), 2);
        assert_eq!(shape(&tx)[6..], [(1, 100), (1, 100)]);
        // The kernel's limits: 64 segments, 65,507 bytes.
        let mut tx = RingTx::new(-1, true, 0);
        for _ in 0..70 {
            put(&mut tx, 100, 5, dst(4), 0);
        }
        assert_eq!(shape(&tx), [(64, 6400), (6, 600)]);
        let mut tx = RingTx::new(-1, true, 0);
        for _ in 0..50 {
            put(&mut tx, 1400, 5, dst(4), 0);
        }
        assert_eq!(shape(&tx), [(46, 64_400), (4, 5600)]);
        // The bytes lie back to back, in order.
        assert_eq!(tx.recs[1].off, 64_400);
        // A limit of the caller's holds to the byte.
        let mut tx = RingTx::new(-1, true, 0);
        tx.train_bytes = 5_600;
        for len in [1400, 1400, 1400, 1400, 1400, 1400, 1400, 1400, 1401] {
            put(&mut tx, len, 5, dst(4), 0);
        }
        tx.train_bytes = 1_400;
        put(&mut tx, 1400, 5, dst(4), 0);
        assert_eq!(shape(&tx), [(4, 5600), (4, 5600), (1, 1401), (1, 1400)]);
        // GSO off, or a host that refuses trains: one message per datagram.
        let mut tx = RingTx::new(-1, false, 0);
        put(&mut tx, 1200, 9, dst(1), 0);
        put(&mut tx, 1200, 9, dst(1), 0);
        assert_eq!(shape(&tx), [(1, 1200), (1, 1200)]);
        let mut tx = RingTx::new(-1, true, 0);
        assert!(tx.refusals.insert(dst(1).ip(), false, 0, 5));
        put(&mut tx, 1200, 9, dst(1), 0);
        put(&mut tx, 1200, 9, dst(1), 0);
        assert_eq!(tx.recs.len(), 2);
    }

    /// What the kernel reports for a batch decides, message by message:
    /// sent, dropped for good (an error for the session), or kept for the
    /// next offer in the original order.
    #[test]
    fn settle_books_sends_drops_and_keeps_what_found_no_room() {
        let mut tx = RingTx::new(-1, true, 250);
        let elsewhere = SocketAddr::from(([127, 0, 0, 4], 4));
        put(&mut tx, 1000, 1, dst(1), 0); // sent
        put(&mut tx, 1000, 2, dst(2), 1); // refused for good
        put(&mut tx, 1000, 3, dst(3), 2); // no room
        for _ in 0..3 {
            put(&mut tx, 1000, 4, elsewhere, 3); // train: refused, re-sent, one lost
        }
        for _ in 0..2 {
            put(&mut tx, 1000, 5, dst(5), 4); // train: no room
        }
        for _ in 0..2 {
            put(&mut tx, 1000, 6, dst(6), 5); // train: refused, re-sent whole
        }
        put(&mut tx, 100, 0, dst(7), NO_OWNER); // hello: refused for good
        assert_eq!(tx.recs.len(), 7);
        tx.pushed = 7;
        let t = |i: usize| tx.tag(i);
        let tags: Vec<u16> = (0..7).map(t).collect();
        tx.note_error(tags[1], libc::EINVAL, 1000);
        tx.note_error(tags[2], libc::EAGAIN, 1000);
        tx.note_refused(tags[3], libc::EMSGSIZE, true);
        tx.note_error(tags[3], libc::EMSGSIZE, 1000);
        tx.note_error(tags[4], libc::ENOBUFS, 2000);
        tx.note_refused(tags[5], libc::EMSGSIZE, true);
        tx.note_error(tags[6], libc::EPERM, 100);
        // Staged after the batch went to the ring.
        put(&mut tx, 500, 9, dst(9), 9);

        let mut booked = Vec::new();
        let blocked = tx.settle(20, |owner, _, sent, lost| booked.push((owner, sent, lost)));
        assert!(blocked);
        assert_eq!(
            booked,
            [
                (0, 1, 0),
                (1, 0, 1),
                (3, 2, 1),
                (5, 2, 0),
                (NO_OWNER, 0, 1)
            ]
        );
        // The first failure that belongs to a session; never a hello's.
        assert_eq!(
            tx.first_error.take().and_then(|e| e.raw_os_error()),
            Some(libc::EINVAL)
        );
        // Kept: the datagram and the train without room, then the new one.
        assert_eq!(shape(&tx), [(1, 1000), (2, 2000), (1, 500)]);
        assert_eq!(
            tx.recs.iter().map(|r| r.off).collect::<Vec<_>>(),
            [0, 1000, 3000]
        );
        assert_eq!((tx.buf[0], tx.buf[1000], tx.buf[3000]), (2, 4, 9));
        assert_eq!((tx.pushed, tx.pos, tx.retry_at), (0, 3500, 270));
        // Only the host whose train left singly without loss is remembered.
        assert!(tx.refusals.contains(dst(6).ip(), 20));
        assert!(!tx.refusals.contains(elsewhere.ip(), 20));
        assert_eq!(tx.stats.gso_rejects, 1);
        assert_eq!(tx.stats.packets, 5);

        // A failure that names the batch already settled is not booked
        // against whatever holds that index now.
        tx.pushed = 3;
        tx.note_error(tags[0], libc::EINVAL, 1000);
        tx.note_error(uring::NO_TAG, libc::EINVAL, 1000);
        assert_eq!(tx.stats.late_errors, 2);
        assert!(tx.first_error.is_none());

        // Offered again and taken: nothing is kept. One that outlived its
        // latency budget is dropped instead of being kept again.
        tx.note_error(tx.tag(1), libc::EAGAIN, 2000);
        let mut booked = Vec::new();
        let blocked = tx.settle(2_000_000, |owner, _, sent, lost| {
            booked.push((owner, sent, lost));
        });
        assert!(!blocked);
        assert_eq!(booked, [(2, 1, 0), (4, 0, 2), (9, 1, 0)]);
        assert_eq!((tx.recs.len(), tx.pos), (0, 0));
    }

    /// A ring-backed engine with a minimal send buffer and one session to
    /// a neighbour that does not answer ARP, whose queued datagrams stay
    /// charged to the socket (the way `tests/uring_nowait.rs` fills one).
    /// Needs an IPv4 route from a private address; `None` (skip) without
    /// one.
    fn engine_into_a_hole(latency_us: u64) -> Option<(Engine, u32)> {
        use std::os::fd::AsRawFd;
        if let Err(e) = uring::probe() {
            eprintln!("SKIP: {e}");
            return None;
        }
        let scout = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let local = match scout
            .connect("192.0.2.1:9")
            .and_then(|()| scout.local_addr())
        {
            // On a public network the address next door is a stranger's.
            Ok(SocketAddr::V4(a)) if a.ip().is_private() => *a.ip(),
            other => {
                eprintln!("SKIP: no IPv4 route from a private address ({other:?})");
                return None;
            }
        };
        let o = local.octets();
        let last = if o[3] == 250 { 251 } else { 250 };
        let hole = SocketAddr::from(([o[0], o[1], o[2], last], 9));

        let cfg = EngineConfig {
            io: IoBackend::Uring,
            ..EngineConfig::default()
        };
        let mut eng = Engine::open(SocketAddr::from((local, 0)), &cfg).unwrap();
        let tiny: libc::c_int = 1; // the kernel raises this to its minimum
        // SAFETY: plain setsockopt with a live int.
        let rc = unsafe {
            libc::setsockopt(
                eng.sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const tiny).cast(),
                4,
            )
        };
        assert_eq!(rc, 0);
        let id = eng.add_session(
            hole,
            SessionConfig {
                peer_conn_id: 0x4000_0001,
                latency_us,
                max_bw_bps: 0, // no pacing: what is queued is offered at once
                fec_mode: FecMode::Off,
                ..SessionConfig::default()
            },
            None,
        );
        Some((eng, id))
    }

    /// Fills the socket of [`engine_into_a_hole`] so that datagrams are
    /// kept for another offer, each staged on its own.
    fn blocked_engine(latency_us: u64) -> Option<(Engine, u32)> {
        let (mut eng, id) = engine_into_a_hole(latency_us)?;
        eng.set_gso(false);
        let now = Instant::now();
        for unit in 0..24 {
            eng.send_unit(now, id, unit, 0, 1, Priority::Ref, &[0x5a; 1200])
                .expect("unit queued");
        }
        eng.service(now).expect("a full buffer is not an error");
        assert!(eng.blocked, "the socket filled");
        Some((eng, id))
    }

    /// Sends the kernel has taken for good.
    fn taken(eng: &Engine) -> u64 {
        let io = eng.ring.as_ref().unwrap();
        let st = io.ring.0.stats();
        st.sends - st.send_errors + io.tx.direct.sent
    }

    /// CPU time of the calling thread, and how long it was ready to run and
    /// had no core (zero from a kernel that does not count it).
    fn thread_times() -> (Duration, Duration) {
        use crate::os::libc::lab as libc;
        let mut ran = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: the clock is the caller's own, `ran` a live timespec.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut ran) };
        assert_eq!(rc, 0);
        let queued = std::fs::read_to_string("/proc/thread-self/schedstat")
            .ok()
            .and_then(|s| s.split_whitespace().nth(1)?.parse().ok());
        (
            Duration::new(ran.tv_sec as u64, ran.tv_nsec as u32),
            Duration::from_nanos(queued.unwrap_or(0)),
        )
    }

    /// One turn of 200 ms on a full socket. Everything kept for it is to be
    /// dropped `due` after the turn began, by its first offer after that.
    /// True when it was.
    ///
    /// A busy machine can keep the thread from its core for most of a turn,
    /// which is no fault. So the engine is held to what it did, not to how
    /// long that took: how often it passed, how long it asked the ring to
    /// sleep, and how long it computed, or slept anywhere else. False when it
    /// did right and the turn still shows nothing, for one of two reasons:
    /// the thread was without a core for half of it, or the kernel gave up on
    /// the neighbour and made room in the socket.
    fn blocked_turn_drops_all(eng: &mut Engine, due: Duration, what: &str) -> bool {
        let limit = Duration::from_millis(200);
        let retry = Duration::from_micros(RETRY_US);
        // The engine's clock moves on by a retry period from one offer to the
        // next, so this many offers are enough. Two passes for each: one that
        // offers, and one if the timer was early. The rest is allowance.
        let offers = due.as_micros() as u64 / RETRY_US + 2;
        let budget = 2 * offers + 16;
        let waker = eng.waker().unwrap();
        let (done, hung) = std::sync::mpsc::channel::<()>();
        // An engine that hangs is woken after two seconds.
        let watchdog = std::thread::spawn(move || {
            let hung = hung.recv_timeout(Duration::from_secs(2)).is_err();
            if hung {
                waker.wake().unwrap();
            }
            hung
        });
        eng.ring.as_mut().unwrap().ring.0.waits = Default::default();
        let (passes, sent) = (eng.turns, taken(eng));
        let (ran, queued) = thread_times();
        let sleeps = uring::thread_sleeps();
        let now = Instant::now();
        let turn = eng.turn(now, Some(now + limit)).unwrap();
        let (took, passes) = (now.elapsed(), eng.turns - passes);
        let sleeps = uring::thread_sleeps() - sleeps;
        let times = thread_times();
        let _ = done.send(());
        let hung = watchdog.join().unwrap();

        let (ran, queued) = (times.0 - ran, times.1 - queued);
        let waits = eng.ring.as_ref().unwrap().ring.0.waits;
        let elsewhere = sleeps - waits.sleeps;
        // Off its core for longer than it had asked the ring for, and the
        // part of that in which it was not ready to run either.
        let away = took.saturating_sub(ran).saturating_sub(waits.total);
        let asleep = away.saturating_sub(queued);
        let kept = eng.blocked || eng.ring_unpushed();
        let room = taken(eng) != sent;
        let did = format!(
            "{what}: {passes} passes in {took:?} ({budget} are enough), \
             computed {ran:?}, waited {queued:?} for a core, {waits:?}, \
             slept {elsewhere} times elsewhere, still kept: {kept}, {turn:?}"
        );
        assert!(passes <= budget, "{did}");
        // Only when nothing is kept any more may it sleep until the deadline.
        assert!(room || waits.earlier <= retry, "{did}");
        assert!(waits.last <= if kept { retry } else { limit }, "{did}");
        // A turn takes less than 1 ms of CPU time, also in a debug build. An
        // engine that computes on a busy machine gets little more than that:
        // the limit is close.
        assert!(ran < Duration::from_millis(2), "computes: {did}");
        // (The kernel does not count a thread as ready that lost its core just
        // as it went to sleep. So time that is missing counts only if the
        // thread did sleep elsewhere, or hung.)
        assert!(
            asleep < Duration::from_millis(10) || !hung && elsewhere == 0,
            "slept {asleep:?} of its own accord: {did}"
        );
        assert!(hung || turn.timed_out && took >= limit, "{did}");
        assert!(!kept || away >= limit / 2, "had time to drop all: {did}");
        !hung && !kept && !room
    }

    /// Runs `turn` until it says that the machine let it show something.
    /// In a process of its own, where nothing but the turn itself makes its
    /// thread sleep.
    fn until_shown(mut turn: impl FnMut() -> bool) {
        if !crate::alone::alone() {
            return;
        }
        let t0 = Instant::now();
        while !turn() {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the machine lets no turn show anything"
            );
        }
    }

    /// Kept datagrams run out of latency budget at any moment between two
    /// offers. The turn must neither hang on that (it once computed "wait
    /// zero" from a clock that stood still) nor spin until the next offer.
    #[test]
    fn expiries_between_two_offers_do_not_stall_a_turn() {
        until_shown(|| {
            let Some((mut eng, id)) = blocked_engine(50_000) else {
                return true;
            };
            let now = eng.now_us(Instant::now());
            let tx = &mut eng.ring.as_mut().unwrap().tx;
            assert!(tx.recs.len() >= 8, "{} kept", tx.recs.len());
            // One every 0.3 of a period: some fall into every phase of it.
            let mut last = 0;
            for (k, r) in tx.recs.iter_mut().enumerate() {
                last = 3_000 + k as u64 * RETRY_US * 3 / 10;
                r.expires = now + last;
            }
            let kept: u64 = tx.recs.iter().map(|r| u64::from(r.count)).sum();
            let dropped = eng.stats(id).unwrap().wire_dropped;
            if !blocked_turn_drops_all(&mut eng, Duration::from_micros(last), "expiry") {
                return false;
            }
            // All of them were given up in time and counted.
            let dropped = eng.stats(id).unwrap().wire_dropped - dropped;
            assert!(dropped >= kept, "{dropped} of {kept} dropped");
            true
        });
    }

    /// The same for a session that is removed while its datagrams wait:
    /// they are due to be dropped at once, before the next offer.
    #[test]
    fn removing_a_session_with_kept_datagrams_does_not_stall_a_turn() {
        until_shown(|| {
            let Some((mut eng, id)) = blocked_engine(50_000) else {
                return true;
            };
            // Nothing but the removal is to end their wait.
            for r in &mut eng.ring.as_mut().unwrap().tx.recs {
                r.expires = u64::MAX;
            }
            // Begin right behind an offer: a whole period until the next.
            let sent = taken(&eng);
            std::thread::sleep(Duration::from_micros(2 * RETRY_US));
            eng.service(Instant::now()).unwrap();
            if taken(&eng) != sent {
                return false; // the kernel made room
            }
            assert!(eng.blocked);
            assert!(eng.remove_session(id));
            blocked_turn_drops_all(&mut eng, Duration::ZERO, "remove_session")
        });
    }

    /// Several sessions behind one host that refuses trains are one refusal,
    /// however many of their trains a batch held; and however many hosts
    /// refuse, other hosts keep their trains.
    #[test]
    fn many_refused_trains_cost_their_hosts_only() {
        let refuse = |tx: &mut RingTx, trains: usize, to: &dyn Fn(usize) -> SocketAddr, errno, now| {
            for k in 0..trains {
                put(tx, 1000, 100 + k as u32, to(k), k);
                put(tx, 1000, 100 + k as u32, to(k), k);
            }
            assert_eq!(tx.recs.len(), trains);
            tx.pushed = trains;
            for k in 0..trains {
                tx.recs[k].flags |= TRAIN;
                tx.note_refused(tx.tag(k), errno, true);
            }
            tx.settle(now, |_, _, sent, lost| assert_eq!((sent, lost), (2, 0)));
        };
        let healthy = SocketAddr::from(([127, 0, 0, 9], 1));
        // Different ports, one address.
        let mut tx = RingTx::new(-1, true, 250);
        refuse(&mut tx, 24, &|k| dst(1000 + k as u16), libc::EMSGSIZE, 20);
        assert_eq!(tx.stats.gso_rejects, 1);
        assert!(tx.gso_active(20), "one host does not cost the socket its trains");
        assert!(!tx.trains_to(&dst(1), 20) && tx.trains_to(&healthy, 20));
        // A train that was already staged when the host was listed is
        // refused as well: the entry lasts longer, nothing else changes.
        tx.recs.clear();
        tx.recs.push(TxRec {
            off: 0,
            len: 2000,
            seg: 1000,
            count: 2,
            lost: 0,
            flags: CLOSED | TRAIN,
            owner: 0,
            id: 7,
            dst: dst(5),
            expires: 1_000_000,
        });
        tx.pushed = 1;
        tx.note_refused(tx.tag(0), libc::EMSGSIZE, true);
        tx.settle(500, |_, _, _, _| {});
        assert!(!tx.trains_to(&dst(1), 499 + GSO_RETRY_US));
        assert!(tx.trains_to(&dst(1), 500 + GSO_RETRY_US));
        assert_eq!(tx.stats.gso_rejects, 1);
        // Many hosts, which ICMP can bring about: nobody else's affair.
        let host = |k: usize| SocketAddr::from(([127, 0, 1, k as u8], 1));
        let mut tx = RingTx::new(-1, true, 250);
        for now in [20, 2_000_000, 4_000_000] {
            let group = now as usize / 2_000_000;
            refuse(&mut tx, 30, &|k| host(group * 30 + k), libc::EMSGSIZE, now);
            assert!(tx.gso_active(now) && tx.trains_to(&healthy, now));
        }
        assert_eq!((tx.stats.gso_rejects, tx.stats.gso_trains), (90, 0));
        // A machine that cannot segment for anybody (`EIO`) stops trying
        // after a second with more viewers than it can remember.
        let host = |k: usize| SocketAddr::from(([127, 1, (k >> 8) as u8, k as u8], 1));
        for (errno, stops) in [
            (libc::EIO, true),
            (libc::EMSGSIZE, false),
            (libc::EINVAL, false),
        ] {
            let mut tx = RingTx::new(-1, true, 250);
            for round in 0..PLACES / 10 {
                refuse(&mut tx, 20, &|k| host(20 * round + k), errno, 20);
                assert!(tx.gso_active(20), "not at the first round");
            }
            refuse(&mut tx, 1, &|_| host(2 * PLACES), errno, 2_000_000);
            assert_eq!(tx.gso_active(2_000_000), !stops, "error {errno}");
            assert!(tx.gso_active(2_000_000 + GSO_RETRY_US));
        }
    }

    /// When the ring says that it splits this socket's trains itself from
    /// now on, the engine builds none for a minute and then has the ring
    /// try again. The train it says that of is booked like any other.
    #[test]
    fn a_ring_that_gave_up_on_trains_is_asked_again_a_minute_later() {
        for resent in [true, false] {
            let mut tx = RingTx::new(-1, true, 250);
            put(&mut tx, 1000, 1, dst(1), 0);
            put(&mut tx, 1000, 1, dst(1), 0);
            assert_eq!(shape(&tx), [(2, 2000)]);
            tx.pushed = 1;
            tx.recs[0].flags |= TRAIN;
            let tag = tx.tag(0);
            tx.note_send(
                Event::GsoDisabled {
                    sock: SockId::new(0, 1),
                    token: 1,
                    errno: libc::EOPNOTSUPP,
                    resent,
                    tag,
                },
                500,
            );
            let mut booked = Vec::new();
            tx.settle(500, |owner, _, sent, lost| booked.push((owner, sent, lost)));
            assert_eq!(booked, [if resent { (0, 2, 0) } else { (0, 0, 2) }]);
            assert_eq!(tx.stats.gso_trains, 0);
            assert!(!tx.gso_active(500) && !tx.gso_active(499 + GSO_RETRY_US));
            assert!(!tx.trains_to(&dst(9), 500), "to nobody");
            assert!(tx.gso_active(500 + GSO_RETRY_US));
            assert!(tx.gso_reenable, "the ring is told then");
        }
    }

    /// Trains are counted when they have left, once, however often a full
    /// socket made the engine offer them.
    #[test]
    fn only_trains_that_left_are_counted() {
        let mut tx = RingTx::new(-1, true, 250);
        for _ in 0..3 {
            put(&mut tx, 1000, 1, dst(1), 0);
        }
        for _ in 0..4 {
            put(&mut tx, 1000, 2, dst(2), 1);
        }
        put(&mut tx, 1000, 3, dst(3), 2); // not a train
        let counted = |tx: &RingTx| (tx.stats.gso_trains, tx.stats.gso_segments);
        let offer = |tx: &mut RingTx| {
            tx.pushed = tx.recs.len();
            for r in &mut tx.recs {
                if r.count > 1 {
                    r.flags |= TRAIN;
                }
            }
        };
        // The second train finds no room, three times.
        offer(&mut tx);
        for round in 0..3 {
            let index = usize::from(round == 0);
            tx.note_error(tx.tag(index), libc::EAGAIN, 4000);
            assert!(tx.settle(20, |_, _, _, _| {}));
            assert_eq!(shape(&tx), [(4, 4000)]);
            assert_eq!(counted(&tx), (1, 3), "offer {round}");
            offer(&mut tx);
        }
        // It leaves.
        assert!(!tx.settle(30, |_, _, _, _| {}));
        assert_eq!(counted(&tx), (2, 7));
        assert_eq!(tx.stats.packets, 8);
        // One that expires waiting, and one the kernel turns down.
        for conn in [4, 5] {
            put(&mut tx, 1000, conn, dst(4), 3);
            put(&mut tx, 1000, conn, dst(4), 3);
        }
        offer(&mut tx);
        tx.note_error(tx.tag(0), libc::EAGAIN, 2000);
        tx.note_error(tx.tag(1), libc::ENETUNREACH, 2000);
        assert!(!tx.settle(2_000_000, |_, _, sent, lost| assert_eq!((sent, lost), (0, 2))));
        assert_eq!(counted(&tx), (2, 7));
        assert_eq!(tx.stats.packets, 8);
    }

    /// Many messages at once go past the ring: in order, trains as trains.
    /// One that has expired is not sent, one the kernel refuses costs only
    /// itself, and the books are those of the ring's own sends.
    #[test]
    fn many_messages_leave_in_one_call_and_in_order() {
        if let Err(e) = uring::probe() {
            eprintln!("SKIP: {e}");
            return;
        }
        let cfg = EngineConfig {
            io: IoBackend::Uring,
            ..EngineConfig::default()
        };
        const MESSAGES: usize = 40;
        for (expired, refused) in [(None, None), (Some(21), None), (None, Some(12)), (Some(5), Some(30))] {
            let mut eng = Engine::open(dst(0), &cfg).unwrap();
            let peers: Vec<_> = (0..3)
                .map(|_| std::net::UdpSocket::bind(dst(0)).unwrap())
                .collect();
            let mut want: Vec<Vec<(usize, u8)>> = vec![Vec::new(); 3];
            let (mut datagrams, mut trains) = (0u64, 0u64);
            let tx = &mut eng.ring.as_mut().unwrap().tx;
            for m in 0..MESSAGES {
                let to = if refused == Some(m) {
                    dst(0) // no such port: EINVAL
                } else {
                    peers[m % 3].local_addr().unwrap()
                };
                // Every fourth one a train of three, the last one shorter.
                let sizes: &[usize] = if m % 4 == 1 { &[300, 300, 120] } else { &[200] };
                for &len in sizes {
                    put(tx, len, 1 + m as u32, to, m);
                }
                assert_eq!(tx.recs.len(), m + 1);
                if expired == Some(m) {
                    tx.cancel(m);
                } else if refused != Some(m) {
                    want[m % 3].extend(sizes.iter().map(|&len| (len, m as u8)));
                    datagrams += sizes.len() as u64;
                    trains += u64::from(sizes.len() > 1);
                }
            }
            // (Fewer than fill the staging area: nothing has left yet.)
            assert_eq!(tx.direct_calls(), 0);
            eng.ring_flush(20).unwrap();
            let io = eng.ring.as_ref().unwrap();
            assert!(!io.tx.has_unpushed() && io.tx.staged == 0 && !eng.blocked);
            assert!(io.tx.direct_calls() <= 2, "{} calls", io.tx.direct_calls());
            assert_eq!(io.tx.stats.packets, datagrams);
            assert_eq!(io.tx.stats.gso_trains, trains);
            assert_eq!(eng.send_error.is_some(), refused.is_some());
            if expired.is_none() && refused.is_none() {
                assert_eq!((io.tx.direct.calls, io.tx.direct.sent), (1, MESSAGES as u64));
                assert_eq!(io.ring.0.stats().sends, 0);
            }
            for (peer, want) in peers.iter().zip(&want) {
                peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut buf = [0u8; 2048];
                for &(len, owner) in want {
                    let n = peer.recv(&mut buf).unwrap();
                    assert_eq!((n, buf[n - 1]), (len, owner));
                }
                peer.set_nonblocking(true).unwrap();
                assert!(peer.recv(&mut buf).is_err(), "nothing else");
            }
        }
    }

    /// A socket that is or has just been full is offered one message at a
    /// time, so that nothing overtakes what found no room. When there is
    /// room again everything leaves, still one by one, and a while later
    /// batches go out in one call as before.
    #[test]
    fn a_full_socket_is_offered_one_message_at_a_time() {
        use std::os::fd::AsRawFd;
        let Some((mut eng, id)) = blocked_engine(5_000_000) else {
            return;
        };
        let state = |eng: &Engine| {
            let io = eng.ring.as_ref().unwrap();
            let st = io.ring.0.stats();
            // (A batch may leave in an enter or in a call past the ring.)
            let calls = st.enters + io.tx.direct_calls();
            (io.tx.recs.len() as u64, st.sends, calls)
        };
        let (kept, sends, _) = state(&eng);
        assert!(kept >= 8, "{kept} kept");
        // Offers to a socket that stays full: the first message, no other.
        let mut now = Instant::now();
        for offer in 1..=3 {
            now += Duration::from_millis(1);
            eng.service(now).unwrap();
            assert!(eng.blocked);
            assert_eq!(state(&eng).0, kept);
            assert_eq!(state(&eng).1, sends + offer, "offer {offer}");
        }
        // Room for all of it.
        let grant = |eng: &Engine| {
            let bytes: libc::c_int = 1 << 20;
            // SAFETY: plain setsockopt with a live int.
            let rc = unsafe {
                libc::setsockopt(
                    eng.sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&raw const bytes).cast(),
                    4,
                )
            };
            assert_eq!(rc, 0);
        };
        grant(&eng);
        let (_, _, calls) = state(&eng);
        let sent = eng.stats(id).unwrap().wire_sent;
        now += Duration::from_millis(1);
        eng.service(now).unwrap();
        assert!(!eng.blocked);
        assert_eq!(state(&eng).0, 0);
        assert!(state(&eng).2 - calls >= kept, "one enter a message");
        assert!(eng.stats(id).unwrap().wire_sent >= sent + kept);
        assert_eq!(eng.stats(id).unwrap().wire_dropped, 0);
        // Long enough after the last refusal: one call for a batch again.
        now += Duration::from_micros(CAREFUL_US) + Duration::from_millis(5);
        eng.service(now).unwrap();
        for unit in 100..110 {
            eng.send_unit(now, id, unit, 0, 1, Priority::Ref, &[0x5a; 1200])
                .expect("unit queued");
        }
        let before = (eng.stats(id).unwrap().wire_sent, state(&eng).2);
        eng.service(now).unwrap();
        assert!(eng.stats(id).unwrap().wire_sent >= before.0 + 10);
        assert_eq!(state(&eng).2 - before.1, 1);
    }

    /// A full socket buffer on a ring-backed engine: the datagrams the
    /// kernel had no room for stay staged and are offered again (the
    /// engine asks to be called back within a quarter millisecond, and
    /// stages nothing new meanwhile); those still waiting when their
    /// latency budget is spent are dropped and counted, without an error.
    #[test]
    fn a_full_socket_keeps_datagrams_for_the_next_offer() {
        let Some((mut eng, id)) = engine_into_a_hole(20_000) else {
            return;
        };
        // The first send finds the buffer empty and is taken whatever its
        // size (the kernel checks before it charges); it then stays
        // charged to the socket while the neighbour is unresolved.
        let start = Instant::now();
        for unit in 0..4 {
            eng.send_unit(start, id, unit, 0, 1, Priority::Ref, &[0x5a; 1200])
                .expect("unit queued");
        }
        eng.service(start).unwrap();
        assert!(!eng.blocked);
        let t0 = start + Duration::from_millis(1);
        for unit in 4..24 {
            eng.send_unit(t0, id, unit, 0, 1, Priority::Ref, &[0x5a; 1200])
                .expect("unit queued");
        }
        eng.service(t0).expect("a full buffer is not an error");
        let st = eng.stats(id).unwrap();
        let staged = |eng: &Engine| -> u64 {
            let tx = &eng.ring.as_ref().unwrap().tx;
            tx.recs.iter().map(|r| u64::from(r.count)).sum()
        };
        let kept = staged(&eng);
        assert!(eng.blocked, "the socket filled: {st:?}");
        assert!(kept > 0 && st.wire_sent > 0, "kept {kept}, {st:?}");
        assert_eq!(st.wire_dropped, 0, "nothing is given up yet");
        // The engine asks for a turn soon, not at once and not never.
        let wait = eng.next_timeout(t0).expect("a retry is due");
        assert!(wait <= Duration::from_micros(RETRY_US), "{wait:?}");
        // Offered again a little later: still no room, still kept, in order.
        let t1 = t0 + Duration::from_millis(1);
        eng.service(t1).unwrap();
        assert!(eng.blocked);
        assert_eq!(staged(&eng), kept);
        assert_eq!(eng.stats(id).unwrap().wire_dropped, 0);
        // Past the latency budget they are dropped, counted, and the
        // engine is free to stage again (which fills the socket again).
        let t2 = t0 + Duration::from_millis(25);
        eng.service(t2).expect("an expired datagram is not an error");
        let st = eng.stats(id).unwrap();
        assert!(st.wire_dropped >= kept, "{st:?}");
        // A train offered several times was counted once at most.
        let io = eng.io_stats();
        assert!(io.gso_segments <= io.send_packets, "{io:?}");
        // A turn in this state sleeps, it does not spin: a handful of
        // enters for 5 ms, not thousands.
        let before = eng.io_stats().uring_enters;
        let now = Instant::now();
        let _ = eng.turn(now, Some(now + Duration::from_millis(5)));
        let enters = eng.io_stats().uring_enters - before;
        assert!(enters <= 5_000 / RETRY_US + 8, "{enters} enters in 5 ms");
    }

    /// Runs `f` while another thread sends `to` a datagram that means nothing
    /// every 200 µs or so, until `f` returns or fails.
    fn with_noise<T>(to: SocketAddr, f: impl FnOnce() -> T) -> T {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|s| {
            s.spawn(move || {
                let sock = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
                let gap = Duration::from_micros(150);
                while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(gap) {
                    let _ = sock.send_to(&[0x55; 40], to);
                }
            });
            let _stop = stop;
            f()
        })
    }

    /// `EngineConfig::feedback_wait_us` on a ring whose waits datagrams end
    /// all the same: the engine waits as without the option and does not
    /// count, or allow for, sleeps that did not happen.
    #[test]
    fn a_ring_that_cannot_be_quiet_reports_no_quiet_waits() {
        if let Err(e) = uring::probe() {
            eprintln!("SKIP: {e}");
            return;
        }
        for refused in [false, true] {
            let cfg = EngineConfig {
                io: IoBackend::Uring,
                feedback_wait_us: 100_000,
                ..EngineConfig::default()
            };
            let mut eng = Engine::open(SocketAddr::from(([127, 0, 0, 1], 0)), &cfg).unwrap();
            if refused {
                eng.ring.as_mut().unwrap().ring.0.refuse_quiet();
            } else {
                // As before Linux 6.1.
                let base = uring::Config {
                    defer_taskrun: false,
                    ..uring::Config::default()
                };
                let ring = RingIo::build(&eng.sock, false, true, false, base).unwrap();
                eng.ring = Some(Box::new(ring));
            }
            with_noise(eng.local_addr(), || {
                let end = Instant::now() + Duration::from_secs(20);
                let mut turns = 0;
                while turns < 200 {
                    assert!(Instant::now() < end, "{turns} turns, {:?}", eng.io_stats());
                    let turn = eng.turn(Instant::now(), None).unwrap();
                    turns += u32::from(turn.datagrams != 0);
                }
            });
            assert!(eng.quiet.rule.closed_us().is_some(), "enough arrived");
            assert_eq!(eng.io_stats().quiet_waits, 0, "refused: {refused}");
        }
    }

    /// Many messages past the ring find the socket full: no completion says
    /// so, and the wait that follows must not last until something arrives.
    #[test]
    fn a_wait_ends_at_once_when_the_socket_was_full_for_a_direct_call() {
        let Some((mut eng, id)) = engine_into_a_hole(5_000_000) else {
            return;
        };
        eng.set_gso(false);
        let now = Instant::now();
        for unit in 0..24 {
            eng.send_unit(now, id, unit, 0, 1, Priority::Ref, &[0x5a; 1200])
                .expect("unit queued");
        }
        let now_us = eng.now_us(now);
        eng.run_pass(now_us).unwrap();
        assert!(!eng.blocked);
        eng.ring_enter(now_us, Some(Duration::from_secs(5))).unwrap();
        assert!(now.elapsed() < Duration::from_secs(2), "{:?}", now.elapsed());
        assert!(eng.ring.as_ref().unwrap().tx.direct_calls() > 0);
        eng.ring_settle(now_us).unwrap();
        assert!(eng.blocked);
        // The next one waits again.
        assert!(!eng.ring.as_ref().unwrap().tx.direct_refused);
    }

    /// The submit that precedes a quiet sleep finds the socket full: the
    /// engine knows before any sleep, not when the sleep would have ended.
    #[test]
    fn a_full_socket_is_not_slept_on() {
        let Some((mut eng, id)) = engine_into_a_hole(5_000_000) else {
            return;
        };
        if !eng.can_be_quiet() {
            return eprintln!("SKIP: no DEFER_TASKRUN");
        }
        eng.set_gso(false);
        eng.quiet = crate::feedback_wait::Quiet::new(20_000);
        with_noise(eng.local_addr(), || {
            while eng.quiet.waits < 2 {
                eng.turn(Instant::now(), None).unwrap();
            }
            let now = Instant::now();
            for unit in 0..24 {
                eng.send_unit(now, id, unit, 0, 1, Priority::Ref, &[0x5a; 1200])
                    .expect("unit queued");
            }
            let waits = eng.quiet.waits;
            while !eng.blocked {
                eng.turn(Instant::now(), None).unwrap();
            }
            assert_eq!(eng.quiet.waits, waits, "slept with the refusal at hand");
        });
    }

    /// Media that a pass staged is with the kernel before the same pass
    /// starts on a key exchange, as it is on the epoll backend: a submit of
    /// its own, ahead of the one that carries the answer to the hello.
    #[test]
    fn staged_media_does_not_wait_for_a_key_exchange() {
        if let Err(e) = uring::probe() {
            eprintln!("SKIP: {e}");
            return;
        }
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        let cfg = EngineConfig {
            io: IoBackend::Uring,
            ..EngineConfig::default()
        };
        let mut eng = Engine::open(any, &cfg).unwrap();
        eng.set_listen_config(SessionConfig::default());
        let sink = std::net::UdpSocket::bind(any).unwrap();
        let id = eng.add_session(
            sink.local_addr().unwrap(),
            SessionConfig {
                peer_conn_id: 0x4000_0001,
                fec_mode: FecMode::Off,
                ..SessionConfig::default()
            },
            None,
        );
        let now = Instant::now();
        eng.turn(now, Some(now)).unwrap();
        // A post-quantum hello waits in the socket, media in the session.
        let mut caller = Engine::open(any, &cfg).unwrap();
        caller.connect(Instant::now(), eng.local_addr(), SessionConfig::default());
        std::thread::sleep(Duration::from_millis(5));
        let now = Instant::now();
        eng.send_unit(now, id, 0, 0, 1, Priority::Ref, &[1; 500])
            .expect("unit queued");
        let before = eng.io_stats();
        eng.service(now).unwrap();
        let after = eng.io_stats();
        assert_eq!(after.hello_accepted - before.hello_accepted, 1);
        assert_eq!(after.send_packets - before.send_packets, 2);
        // The hello's read, the media, the ServerHello.
        assert_eq!(after.uring_enters - before.uring_enters, 3);
        // Without a handshake in the pass the media costs no extra enter.
        let now = Instant::now();
        eng.send_unit(now, id, 1, 0, 1, Priority::Ref, &[1; 500])
            .expect("unit queued");
        eng.service(now).unwrap();
        let last = eng.io_stats();
        assert_eq!(last.send_packets - after.send_packets, 1);
        assert_eq!(last.uring_enters - after.uring_enters, 1);
    }

    #[test]
    fn a_cancelled_session_is_not_sent() {
        let mut tx = RingTx::new(-1, true, 0);
        put(&mut tx, 1000, 1, dst(1), 0);
        put(&mut tx, 1000, 2, dst(2), 1);
        tx.cancel(1);
        assert_eq!(tx.deadline(), Some(0));
        if let Err(e) = uring::probe() {
            eprintln!("SKIP: {e}");
            return;
        }
        let mut ring = Ring::new(&uring::Config::default()).unwrap();
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let sink = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        sink.set_nonblocking(true).unwrap();
        tx.recs[0].dst = sink.local_addr().unwrap();
        tx.recs[1].dst = sink.local_addr().unwrap();
        let id = ring.register_socket(&sock, 0).unwrap();
        tx.push(&mut ring, id, 10, usize::MAX).unwrap();
        ring.submit().unwrap();
        let mut booked = Vec::new();
        tx.settle(10, |owner, _, sent, lost| booked.push((owner, sent, lost)));
        assert_eq!(booked, [(0, 1, 0), (1, 0, 1)]);
        let mut buf = [0u8; 2048];
        assert_eq!(sink.recv(&mut buf).unwrap(), 1000);
        assert!(sink.recv(&mut buf).is_err(), "the cancelled one stayed");
    }

    /// A ring-backed engine and a session of 5 ms to a socket that has room;
    /// `None` (skip) without io_uring.
    fn engine_and_sink() -> Option<(Engine, u32, std::net::UdpSocket)> {
        if let Err(e) = uring::probe() {
            eprintln!("SKIP: {e}");
            return None;
        }
        let sink = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        sink.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let cfg = EngineConfig {
            io: IoBackend::Uring,
            ..EngineConfig::default()
        };
        let mut eng = Engine::open(dst(0), &cfg).unwrap();
        let id = eng.add_session(
            sink.local_addr().unwrap(),
            SessionConfig {
                peer_conn_id: 0x4000_0001,
                latency_us: 5_000,
                max_bw_bps: 0, // no pacing
                fec_mode: FecMode::Off,
                ..SessionConfig::default()
            },
            None,
        );
        Some((eng, id, sink))
    }

    /// As in `admission`: whichever way a datagram was staged, it expires when
    /// the session's latency is over.
    #[test]
    fn a_staged_datagram_expires_with_the_latency() {
        for one_by_one in [false, true] {
            let Some((mut eng, id, _sink)) = engine_and_sink() else {
                return;
            };
            let now = Instant::now();
            eng.send_unit(now, id, 0, 0, 1, Priority::Ref, &[1; 600])
                .expect("unit queued");
            let (idx, now_us) = (eng.slot_of(id).unwrap(), eng.now_us(now));
            if one_by_one {
                assert!(eng.stage_one_ring(idx, now_us).unwrap().is_some());
            } else {
                eng.stage_ring(idx, now_us).unwrap();
            }
            let due = eng.ring.as_ref().unwrap().tx.deadline();
            assert_eq!(due, Some(now_us + 5_000), "{one_by_one}");
        }
    }

    /// The ring sends from the staging buffer. For as long as a send of it is
    /// queued there and the kernel has not taken it, settling moves nothing,
    /// so what is staged next cannot be written over it.
    #[test]
    fn bytes_the_ring_has_not_sent_are_not_written_over() {
        let Some((mut eng, id, sink)) = engine_and_sink() else {
            return;
        };
        let now = Instant::now();
        let (idx, now_us) = (eng.slot_of(id).unwrap(), eng.now_us(now));
        for unit in 0..2 {
            eng.send_unit(now, id, unit, 0, 1, Priority::Ref, &[unit as u8 + 1; 600])
                .expect("unit queued");
            eng.stage_ring(idx, now_us).unwrap();
            // Queued in the ring, without a submit.
            let io = eng.ring.as_mut().unwrap();
            io.tx.push(&mut io.ring.0, io.sock, now_us, usize::MAX).unwrap();
            assert_ne!(io.ring.0.pending_sqes(), 0);
            eng.ring_settle(now_us).unwrap();
        }
        let ring = &mut eng.ring.as_mut().unwrap().ring.0;
        ring.submit().unwrap();
        assert_eq!(ring.pending_sqes(), 0);
        let mut buf = [0u8; 2048];
        for unit in 0..2 {
            let n = loop {
                match sink.recv(&mut buf) {
                    // The ring's work can interrupt a wait of its thread.
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    n => break n.unwrap(),
                }
            };
            assert_eq!(buf[n - 600..n], [unit + 1; 600], "datagram {unit}");
        }
    }
}
