//! Receiving the trains that the kernel has joined (`UDP_GRO`), whole.
//!
//! Datagrams of one sender and one length that arrive together reach a socket
//! with `UDP_GRO` as one message: one walk through the network stack, one
//! completion and one copy for all of them. A message can then be as long as
//! an IP packet, and nobody knows how long before it is there. A buffer of
//! 64 KiB for each would do, but a lone datagram would take one as well, and
//! a ring that hears single datagrams would walk through megabytes.
//!
//! So these sockets have buffers of their own, of which the kernel takes only
//! what a message needs (`IOU_PBUF_RING_INC`): messages lie one behind the
//! other, and a buffer comes back once there is no room in it for the longest
//! one (`min_left`, Linux 7.1). Where the kernel cannot do that, each message
//! gets a buffer for the longest, and there are more of them.
//!
//! The kernel does not say where in a buffer a message begins. It is where
//! the one before it in that buffer ended, in the order of the completions:
//! [`Trains::place`].

use super::*;

/// The buffer group of these sockets.
const TRAIN_BGID: u16 = 1;
/// Buffers for trains, and the bytes of each, unless
/// [`Ring::set_train_buffers`] says otherwise: 512 KiB, as many as the ring's
/// other buffers hold by default.
///
/// Up to 4 MiB in 2 to 16 buffers made no difference on a Zen 5 with Linux
/// 7.3, for trains of 5, 8 and 48 datagrams (63 KB) from 64 and 512 peers:
/// each of them 42 to 49% less CPU time a datagram than without trains at
/// 3 million a second, and the datagrams' delays the same.
pub const TRAIN_BUFFERS: (u32, u32) = (4, 128 << 10);
/// How many buffers there are at least where messages cannot share them. A
/// ring that runs out has to arm its receives again, and a lone datagram
/// takes a whole buffer here.
///
/// CPU time for a datagram against [`Ring::arm_recv_from`], 64 peers that send
/// 160 bytes at a time, 3 million a second (Zen 5, Linux 7.3 with buffers that
/// are not shared, 32 runs a side): the same with 64 and 128 buffers (-2 to
/// +2%), 1% more with 32 (-1 to +3), 15% with 16 (+12 to +17). Trains cost the
/// same with each of these.
const SINGLE_BUFFERS: u32 = 64;
/// Room for the segment size: `CMSG_LEN(4)`. With the reply header and the
/// address that makes 64 bytes ahead of the datagrams.
const CONTROL: usize = 20;
/// Bytes ahead of the datagrams of a message.
const AHEAD: usize = RECVMSG_OUT_LEN + NAME_CAP + CONTROL;
/// Longest message: the kernel builds no UDP packet over 65,535 bytes.
const LONGEST: usize = AHEAD + (1 << 16);
/// `cqe.user_data`, low half: this completion's place in its buffer is known,
/// and is in the other bits.
const RESOLVED: u32 = 1 << 31;

const _: () = assert!(AHEAD == 64);

/// The buffers for trains, and the message that is being handed out.
pub(super) struct Trains {
    entries: *mut sys::BufEntry,
    pool: *mut u8,
    count: u32,
    /// Bytes from one buffer to the next, and of one.
    stride: u32,
    len: u32,
    tail: u16,
    dirty: bool,
    /// The kernel puts messages one behind the other.
    joined: bool,
    /// Where the next message in each buffer begins.
    ends: Box<[u32]>,
    /// The message: its next datagram and its end.
    next: *mut u8,
    end: *mut u8,
    segment: usize,
    /// The buffer that goes back with it.
    buffer: u32,
    cut: bool,
    from: Option<SocketAddr>,
    sock: SockId,
    token: u64,
    /// Messages that were trains, and the datagrams in them.
    trains: u64,
    segments: u64,
    /// Template for the kernel, read as the receive is armed.
    hdr: Box<libc::msghdr>,
    maps: Option<[Mmap; 2]>,
}

/// What a completion of such a socket brought.
pub(super) enum Arrived {
    Nothing,
    Message,
    Failed {
        sock: SockId,
        token: u64,
        errno: i32,
        rearmed: bool,
    },
}

impl Trains {
    /// Registers `count` buffers with the ring `fd`.
    fn new(fd: RawFd, kind: BufferKind, count: u32, len: u32) -> io::Result<Box<Self>> {
        if kind == BufferKind::Legacy {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let share = len as usize > LONGEST;
        let single = if share {
            count.max(SINGLE_BUFFERS)
        } else {
            count
        };
        let entries = Mmap::anon(single as usize * std::mem::size_of::<sys::BufEntry>())?;
        let register = |count: u32, flags: u16, resv: [u64; 3]| {
            let reg = sys::BufReg {
                ring_addr: entries.ptr() as u64,
                ring_entries: count,
                bgid: TRAIN_BGID,
                flags,
                resv,
            };
            // SAFETY: a valid `io_uring_buf_reg`; the page-aligned memory it
            // names holds `count` entries and outlives the registration (it
            // is dropped after the ring's descriptor, or leaked).
            unsafe { sys::register(fd, sys::REGISTER_PBUF_RING, ptr::from_ref(&reg).cast(), 1) }
        };
        // (`min_left` is the first reserved field of older kernels, which
        // refuse one that is not zero. The few that have this check the wrong
        // way round, another `BufferKind`, would accept it and not know it.)
        let joined = kind == BufferKind::Ring
            && share
            && register(count, sys::PBUF_RING_INC, [LONGEST as u64, 0, 0]) == 0;
        let (count, len, stride) = if joined {
            (count, len, len)
        } else {
            let resv = if kind == BufferKind::Ring {
                [0; 3]
            } else {
                [0, 0, 1]
            };
            let rc = register(single, 0, resv);
            if rc < 0 {
                return Err(io::Error::from_raw_os_error(-rc));
            }
            // (An odd number of cache lines more, so that the buffers do not
            // all begin at the same place of a page.)
            (single, LONGEST as u32, LONGEST as u32 + 21 * 64)
        };
        let pool = Mmap::anon(count as usize * stride as usize)?;
        pool.small_pages();
        // SAFETY: all-zero is a valid `msghdr`.
        let mut hdr: Box<libc::msghdr> = Box::new(unsafe { std::mem::zeroed() });
        hdr.msg_namelen = NAME_CAP as u32;
        hdr.msg_controllen = CONTROL as _;
        let mut new = Box::new(Self {
            entries: entries.ptr().cast(),
            pool: pool.ptr(),
            count,
            stride,
            len,
            tail: 0,
            dirty: false,
            joined,
            ends: vec![0; count as usize].into_boxed_slice(),
            next: ptr::null_mut(),
            end: ptr::null_mut(),
            segment: 0,
            buffer: NO_BUF,
            cut: false,
            from: None,
            sock: SockId(0),
            token: 0,
            trains: 0,
            segments: 0,
            hdr,
            maps: Some([entries, pool]),
        });
        (0..count).for_each(|bid| new.give(bid));
        new.publish();
        Ok(new)
    }

    /// Puts a buffer back on the kernel's list (seen at the next `publish`).
    fn give(&mut self, bid: u32) {
        // SAFETY: the index is masked into the entries, `bid` is one of the
        // buffers, and an entry behind the kernel's head is ours to write.
        // Field by field: entry 0 holds the list's tail as well.
        unsafe {
            let e = self
                .entries
                .add(self.tail as usize & (self.count as usize - 1));
            ptr::addr_of_mut!((*e).addr)
                .write(self.pool.add(bid as usize * self.stride as usize) as u64);
            ptr::addr_of_mut!((*e).len).write(self.len);
            ptr::addr_of_mut!((*e).bid).write(bid as u16);
        }
        self.tail = self.tail.wrapping_add(1);
        self.dirty = true;
    }

    /// The message is done with; so is its buffer, if it was the last there.
    fn put_down(&mut self) {
        self.next = self.end;
        let bid = std::mem::replace(&mut self.buffer, NO_BUF);
        if bid != NO_BUF {
            self.give(bid);
        }
    }

    pub(super) fn publish(&mut self) {
        if std::mem::take(&mut self.dirty) {
            // SAFETY: as in `RxState::publish`.
            unsafe {
                let tail = self.entries.cast::<u8>().add(sys::BUF_RING_TAIL_OFF);
                (*tail.cast::<AtomicU16>()).store(self.tail, Ordering::Release);
            }
        }
    }

    /// Where the first message in buffer `bid` begins.
    #[cfg(test)]
    pub(super) fn message(&self, bid: u32) -> *mut u8 {
        assert!(bid < self.count);
        self.pool
            .wrapping_add(bid as usize * self.stride as usize)
    }

    /// Memory the kernel may still write to is not freed.
    pub(super) fn leak(mut self: Box<Self>) {
        for m in self.maps.take().into_iter().flatten() {
            m.leak();
        }
        std::mem::forget(self);
    }

    /// Where the message of `cqe` begins in its buffer. To be asked in the
    /// order of the completions, unless it is written there already.
    #[inline]
    fn place(&mut self, cqe: &Cqe) -> u32 {
        let known = cqe.user_data as u32;
        if known != 0 {
            return known & !RESOLVED;
        }
        let bid = cqe.flags >> sys::CQE_BUFFER_SHIFT;
        match self.ends.get_mut(bid as usize) {
            Some(end) if self.joined && cqe.flags & sys::CQE_F_BUFFER != 0 => {
                let more = cqe.flags & sys::CQE_F_BUF_MORE != 0;
                let at = *end;
                *end = if more {
                    at.saturating_add(cqe.res.max(0) as u32)
                } else {
                    0
                };
                at
            }
            _ => 0,
        }
    }

    /// Reads the message of `res` bytes that begins at `at` of buffer `bid`;
    /// it becomes the one that is handed out. False if there is none.
    fn open(&mut self, bid: u32, at: u32, res: i32) -> bool {
        let len = res as usize;
        if len < AHEAD || at as usize + len > self.len as usize {
            return false;
        }
        // SAFETY: `bid` is one of the buffers (the caller has checked) and
        // the message lies inside it, all of it written by the kernel before
        // it published this completion. Messages follow each other without a
        // gap, so nothing in them is aligned.
        unsafe {
            let base = self
                .pool
                .add(bid as usize * self.stride as usize + at as usize);
            let [namelen, control, whole, flags] = base.cast::<[u32; 4]>().read_unaligned();
            let payload = len - AHEAD;
            let cut = flags & libc::MSG_TRUNC as u32 != 0;
            // (Always so. If a message were not where it is looked for, what
            // is there would not agree with the completion.)
            if whole as usize != payload && !cut {
                return false;
            }
            self.from = decode_addr(base.add(RECVMSG_OUT_LEN), namelen);
            self.next = base.add(AHEAD);
            self.end = self.next.add(payload);
            self.segment = payload;
            self.cut = cut;
            let c = base.add(RECVMSG_OUT_LEN + NAME_CAP);
            let level_type = c.add(8).cast::<[i32; 2]>().read_unaligned();
            if control as usize >= CONTROL && level_type == [sys::SOL_UDP, sys::UDP_GRO] {
                let seg = c.add(16).cast::<i32>().read_unaligned();
                if seg > 0 && (seg as usize) < payload {
                    self.segment = seg as usize;
                    self.trains += 1;
                    self.segments += u64::from((payload as u32).div_ceil(seg as u32));
                }
            } else if flags & libc::MSG_CTRUNC as u32 != 0 {
                // Something else that was set on this socket took the room.
                // If this is a train, nobody can take it apart.
                self.cut = true;
            }
        }
        true
    }
}

impl RxState {
    /// There is more to hand out of the message begun.
    #[inline]
    pub(super) fn train_goes_on(&self) -> bool {
        self.trains.as_ref().is_some_and(|t| t.next < t.end)
    }

    /// A message was handed out in part. (What was lent out last is read as
    /// given back: this is asked between two uses of the queue.)
    #[inline]
    pub(super) fn train_begun(&self) -> bool {
        self.held == HELD_TRAIN && {
            rare();
            self.train_goes_on()
        }
    }

    /// What is left of a message for a socket that is let go is not wanted.
    pub(super) fn drop_train_of(&mut self, sock: SockId) {
        if self.trains.as_ref().is_some_and(|t| t.sock == sock) && self.held == HELD_TRAIN {
            self.train_over();
        }
    }

    /// The next datagram of the message, one at least being left (or the
    /// message being empty).
    #[inline]
    pub(super) fn next_of_train(&mut self) -> Option<Event<'_>> {
        let t = self.trains.as_mut()?;
        let left = t.end as usize - t.next as usize;
        let len = t.segment.min(left);
        // SAFETY: `next..next + len` lies inside the message `open` read. The
        // kernel does not write there before the buffer is given back, which
        // `put_down` does: at the next call to `Completions::next` after the
        // last datagram, or later. That needs the `&mut` which the returned
        // borrow holds; no two datagrams overlap.
        let data = unsafe { std::slice::from_raw_parts_mut(t.next, len) };
        // SAFETY: at most `end`.
        t.next = unsafe { t.next.add(len) };
        self.datagrams += 1;
        Some(Event::Recv {
            sock: t.sock,
            token: t.token,
            addr: t.from,
            data,
            truncated: t.cut && len == left,
        })
    }

    /// All that is left of the message.
    pub(super) fn rest_of_train(&mut self) -> Option<(&mut [u8], usize)> {
        if !self.train_begun() {
            return None;
        }
        let t = self.trains.as_mut()?;
        if t.cut {
            return None;
        }
        let left = t.end as usize - t.next as usize;
        // SAFETY: as in `next_of_train`, for all the datagrams up to the end.
        let data = unsafe { std::slice::from_raw_parts_mut(t.next, left) };
        t.next = t.end;
        self.datagrams += u64::from((left as u32).div_ceil(t.segment as u32));
        Some((data, t.segment))
    }

    /// The last datagram of the message is no longer in use.
    #[inline]
    pub(super) fn train_over(&mut self) {
        self.held = NO_BUF;
        if let Some(t) = self.trains.as_mut() {
            t.put_down();
        }
    }

    /// Notes in every completion that waits where its message begins.
    fn resolve_trains(&mut self) {
        let Some(t) = self.trains.as_mut().filter(|t| t.joined) else {
            return;
        };
        let mut pos = self.cq_head;
        while pos != self.cq_tail {
            // SAFETY: between head and tail: published by the kernel, which
            // does not write there before our head has passed. We are the
            // only reader, so the entry is ours to change.
            let cqe = unsafe { &mut *self.cqes.add((pos & self.cq_mask) as usize) };
            pos = pos.wrapping_add(1);
            if cqe.user_data >> 56 == K_TRAIN {
                let at = t.place(cqe);
                cqe.user_data |= u64::from(RESOLVED | at);
            }
        }
    }

    /// Takes a completion of a socket armed for trains off the queue.
    pub(super) fn train_arrived(&mut self, cqe: Cqe) -> Arrived {
        let Cqe {
            user_data,
            res,
            flags,
        } = cqe;
        let idx = ((user_data >> 32) & 0xffff) as usize;
        let (Some(t), Some(s)) = (self.trains.as_mut(), self.socks.get_mut(idx)) else {
            return Arrived::Nothing;
        };
        s.fed |= flags & sys::CQE_F_BUFFER != 0;
        let s = *s;
        let known = s.gen as u8 == (user_data >> 48) as u8;
        let sock = SockId::new(idx, s.gen);
        let token = s.token;
        let bid = flags >> sys::CQE_BUFFER_SHIFT;
        if flags & sys::CQE_F_BUFFER != 0 && bid < t.count {
            let at = t.place(&cqe);
            if flags & sys::CQE_F_BUF_MORE == 0 {
                t.buffer = bid;
            }
            if known && s.state == RX_ACTIVE && t.open(bid, at, res) {
                (t.sock, t.token) = (sock, token);
                self.held = HELD_TRAIN;
                if flags & sys::CQE_F_MORE == 0 {
                    self.recv_ended(idx, 0);
                }
                return Arrived::Message;
            }
            t.put_down();
        }
        self.train_failed(sock, token, known, res, flags)
    }

    #[cold]
    fn train_failed(
        &mut self,
        sock: SockId,
        token: u64,
        known: bool,
        res: i32,
        flags: u32,
    ) -> Arrived {
        if !known {
            return Arrived::Nothing;
        }
        let errno = if res < 0 { -res } else { 0 };
        let live = self.socks[sock.index()].state == RX_ACTIVE;
        let rearmed = flags & sys::CQE_F_MORE == 0 && self.recv_ended(sock.index(), errno);
        match errno {
            _ if !live => {}
            0 | libc::ECANCELED => {}
            libc::ENOBUFS => self.enobufs += 1,
            errno => {
                return Arrived::Failed {
                    sock,
                    token,
                    errno,
                    rearmed,
                }
            }
        }
        Arrived::Nothing
    }

    /// The connection id in the first datagram that `cqe`, one of those in the
    /// queue, brought. (A guide to what to fetch ahead, no more: in a train of
    /// datagrams under 8 bytes, which are nobody's, it is some of its bytes.)
    pub(super) fn train_conn_id(&self, cqe: Cqe) -> u32 {
        let bid = cqe.flags >> sys::CQE_BUFFER_SHIFT;
        let at = cqe.user_data as u32 & !RESOLVED;
        match self.trains.as_ref() {
            Some(t)
                if cqe.flags & sys::CQE_F_BUFFER != 0
                    && (cqe.user_data as u32 != 0 || !t.joined)
                    && cqe.res >= (AHEAD + 8) as i32
                    && bid < t.count
                    && at + cqe.res as u32 <= t.len =>
            {
                // SAFETY: inside the message, as in `open`; it is ours until
                // its completion has been taken.
                unsafe {
                    let id = t
                        .pool
                        .add(bid as usize * t.stride as usize + at as usize + AHEAD + 4);
                    u32::from_be_bytes(id.cast::<[u8; 4]>().read())
                }
            }
            _ => 0,
        }
    }

    /// Knows the place of every message that waits, for `train_conn_id`.
    pub(super) fn look_at_trains(&mut self) {
        if self.trains.is_some() {
            self.resolve_trains();
        }
    }
}

impl Ring {
    /// Starts receiving with source addresses on `sock`, as
    /// [`arm_recv_from`](Self::arm_recv_from), and asks the kernel to hand
    /// over datagrams that it has joined as one message (`UDP_GRO`): those of
    /// one sender and one length that arrive together. That saves most of
    /// what a datagram costs when they come in trains, and nothing when they
    /// come one at a time.
    ///
    /// Nothing else changes for the caller. Each datagram is an
    /// [`Event::Recv`] of its own, a view into the kernel's buffer, in the
    /// order of arrival; the buffer goes back after the last. A caller may
    /// stop in the middle of a train: the rest comes first from the next
    /// [`completions`](Self::completions), and [`ready`](Self::ready) counts
    /// it.
    ///
    /// `false`: this kernel joins nothing, or the ring has only
    /// [`BufferKind::Legacy`] buffers. The socket then receives as with
    /// `arm_recv_from`. `true` is no promise that trains will come. It
    /// depends on the sender (one `UDP_SEGMENT` send or a tight row of
    /// datagrams), the network card and the kernel; [`trains`](Self::trains)
    /// says how many did.
    ///
    /// The ring's sockets with trains share buffers apart from
    /// [`Config::recv_buffers`], made by the first call: 512 KiB, into which
    /// the kernel puts messages one behind the other. Before Linux 7.1 it
    /// cannot: each message, a lone datagram too, takes a buffer of 64 KiB for
    /// itself. There are 64 of these, and of their 4 MiB as much becomes
    /// resident as the messages fill: with datagrams of up to 1,200 bytes
    /// less than the ring's other buffers take, with trains of 64 KB nearly
    /// all of it.
    ///
    /// When a caller does not keep up the buffers run out, and what arrives
    /// waits in the sockets. Those that have more waiting than the buffers
    /// hold then take turns; sockets armed in the other ways have buffers of
    /// their own and are not affected.
    ///
    /// `socket` is the one that was registered as `sock` (a ring with
    /// [`Config::fixed_files`] has no descriptor of its own to set the option
    /// with). The option stays set on it. Who reads it elsewhere later must
    /// leave room for trains or turn it off. If another option of the socket
    /// makes the kernel add control data to each message (timestamps, say),
    /// there is no room for a train's segment size: every message then comes
    /// as one `Event::Recv` with `truncated` set, since nobody can tell
    /// whether it is a train.
    ///
    /// The first call on a machine can take a fraction of a millisecond in
    /// the kernel: it is for the time before a socket is in use.
    pub fn arm_recv_trains<S: AsRawFd>(&mut self, sock: SockId, socket: &S) -> io::Result<bool> {
        self.other_syscalls += 1;
        // Room first, so that no train can arrive without it.
        let room = self.arm_recv_wide(sock)?;
        Ok(set_udp_gro(socket.as_raw_fd(), room) && room)
    }

    /// How many buffers, and of how many bytes, the first
    /// [`arm_recv_trains`](Self::arm_recv_trains) makes. (Rounded up to a
    /// power of two; [`TRAIN_BUFFERS`] unless this is called before it.)
    ///
    /// The kernel leaves a buffer for the next one when it has less than
    /// 65,600 bytes left, room for the longest message; buffers no longer
    /// than that hold one message each. Where it cannot put several messages
    /// into one buffer (before Linux 7.1), those that were meant for several
    /// become at least 64 for one message each.
    pub fn set_train_buffers(&mut self, count: u32, bytes: u32) {
        self.train_buffers = (
            count.clamp(1, 32_768).next_power_of_two(),
            bytes.min(1 << 30),
        );
    }

    /// Whether the kernel puts messages for
    /// [`arm_recv_trains`](Self::arm_recv_trains) into one buffer behind each
    /// other. (False before its first call.)
    pub fn train_buffers_shared(&self) -> bool {
        self.rx.trains.as_ref().is_some_and(|t| t.joined)
    }

    /// Has the buffers made now that the first
    /// [`arm_recv_trains`](Self::arm_recv_trains) would make.
    pub(crate) fn make_train_buffers(&mut self) {
        if self.rx.trains.is_none() {
            self.other_syscalls += 1;
            let (count, len) = self.train_buffers;
            self.rx.trains = Trains::new(self.fd.as_raw_fd(), self.buffer_kind, count, len).ok();
        }
    }

    /// Arms the receive of [`arm_recv_trains`](Self::arm_recv_trains)
    /// without asking the kernel for trains. `false`: no buffers for that
    /// here, the receive is that of `arm_recv_from`.
    pub(crate) fn arm_recv_wide(&mut self, sock: SockId) -> io::Result<bool> {
        self.check(sock)?;
        self.make_train_buffers();
        let able = self.rx.trains.is_some();
        self.arm(sock, if able { WANT_TRAIN } else { WANT_RECVMSG })?;
        Ok(able)
    }

    /// Messages received that were trains, and the datagrams in them.
    pub fn trains(&self) -> (u64, u64) {
        self.rx
            .trains
            .as_ref()
            .map_or((0, 0), |t| (t.trains, t.segments))
    }

    /// Queues the receive of socket `idx`; there is room in the queue.
    pub(super) fn push_train_recv(&mut self, idx: usize, gen: u32) {
        let Some(t) = self.rx.trains.as_ref() else {
            return;
        };
        self.tx.push_sqe(Sqe {
            opcode: sys::OP_RECVMSG,
            flags: self.tx.file_flag | sys::IOSQE_BUFFER_SELECT,
            ioprio: sys::RECV_MULTISHOT,
            fd: self.tx.socks[idx].fd,
            off: 0,
            addr: ptr::from_ref(&*t.hdr) as u64,
            len: 1,
            op_flags: 0,
            user_data: ud(K_TRAIN, idx, gen, 0),
            buf_group: TRAIN_BGID,
            personality: 0,
            addr_len: 0,
            addr3: 0,
            pad2: 0,
        });
    }
}

/// Sets `UDP_GRO`; false when the kernel does not have it.
fn set_udp_gro(fd: RawFd, on: bool) -> bool {
    let value = libc::c_int::from(on);
    // SAFETY: the option value is a live `c_int` of the length passed.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            sys::SOL_UDP,
            sys::UDP_GRO,
            ptr::from_ref(&value).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    rc == 0
}
