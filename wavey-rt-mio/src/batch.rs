//! High-throughput Linux `recvmmsg(64)` / `sendmmsg(64)` batching using direct
//! C library calls ([`crate::os::libc`]) on pre-initialized
//! `mmsghdr`/`iovec`/`sockaddr_storage` arrays (zero per-call heap
//! allocation, zero wrapper overhead).

#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod refusals;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux {
    use super::refusals::Refusals;
    use crate::jobs::Jobs;
    use crate::os::{libc, thread::leave_the_io_core};
    use std::alloc::{alloc_zeroed, handle_alloc_error, Layout};
    use std::io;
    use std::mem;
    use std::net::{
        IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket,
    };
    use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
    use wavey_rt_core::session::MAX_DATAGRAM_LEN;

    pub use super::BATCH;
    /// Longest datagram handed out: a longer one is cut to this.
    pub const SLOT_BYTES: usize = MAX_DATAGRAM_LEN + 64;

    /// Room for the largest message a socket with `UDP_GRO` can return: the
    /// kernel builds no UDP packet over 65,535 bytes, headers included.
    const TRAIN_BYTES: usize = 1 << 16;
    /// Distance between two such slots: a page more, so that their starts
    /// can be staggered (`slot_offset`).
    const TRAIN_STRIDE: usize = TRAIN_BYTES + 4096;
    /// What long trains of one length may keep resident. A train makes the
    /// pages it was written to resident, up to 64 KiB, and the kernel fills
    /// slots from the first: while trains of some length arrive, only as
    /// many messages are offered per call as make up this much
    /// ([`offer_for`]). (Few long trains and later many short ones: up to
    /// twice this.)
    ///
    /// The first call that meets long trains does not know of them yet and
    /// may fill all [`BATCH`] slots, 4 MiB. [`RecvBatch::trim`] gives back
    /// what is over this.
    const TRAIN_ROOM: usize = 1 << 19;
    /// Slots emptied per [`RecvBatch::trim`], half a megabyte at most: the
    /// kernel needs some 20 us for that.
    const TRIM_SLOTS: usize = 8;
    /// Calls without such a train before [`BATCH`] messages are offered
    /// again.
    const TRAIN_CALLS: u8 = 64;

    /// Messages to offer while trains of `len` bytes arrive.
    const fn offer_for(len: usize) -> usize {
        let fit = TRAIN_ROOM / (len + 4096);
        if fit < BATCH {
            fit
        } else {
            BATCH
        }
    }
    const _: () = assert!(offer_for(TRAIN_BYTES) == 7 && offer_for(SLOT_BYTES) == BATCH);
    /// Control bytes offered per message. The segment size takes
    /// `CMSG_SPACE(4)`, 24 bytes at most; the rest is for options somebody
    /// else set on the socket, which the kernel writes ahead of it.
    const CONTROL_WORDS: usize = 8;
    const CONTROL_BYTES: usize = CONTROL_WORDS * 8;
    const NAME_BYTES: usize = mem::size_of::<libc::sockaddr_in6>();

    /// Where train slot `i` starts. A datagram that came alone stays within
    /// the first page of its slot, so it makes one page resident; and the
    /// slots do not all begin in the same cache set.
    const fn slot_offset(i: usize) -> usize {
        i * TRAIN_STRIDE + (i % 32) * 64
    }
    const _: () = assert!(31 * 64 + SLOT_BYTES <= 4096);

    /// `UDP_GRO` of `linux/udp.h` (Linux 5.0+): the option that asks for
    /// trains, and the type of the control message with their segment size.
    const UDP_GRO: libc::c_int = 104;

    /// [`RecvBatch::watch_gro`]: datagrams looked at per verdict, and the
    /// share of them (one in this many) that must come right after one of
    /// the same sender and length for trains to pay.
    ///
    /// What the kernel needs for a train is exactly such a row. Trains save
    /// 1,700 to 2,700 instructions per datagram on the way through a network
    /// device; for datagrams nothing can be made of, `UDP_GRO` costs 300 to
    /// 500 there (a socket lookup and a pass through the coalescing lists).
    /// The lookup, about 200 of them, stays until the socket is closed, and
    /// other sockets' datagrams pay for it too: see [`crate::UdpGro`].
    const WATCH_SAMPLE: usize = 64;
    const WATCH_SHARE: usize = 4;
    /// Most calls from one batch looked at to the next. Traffic has a rhythm
    /// (a frame, then sound, then a frame), and with an even number every
    /// look could fall on the same beat of it.
    const WATCH_PERIOD: u8 = 31;

    /// Sets `UDP_GRO`; false when the kernel does not have it.
    fn set_udp_gro(fd: RawFd, on: bool) -> bool {
        let value = libc::c_int::from(on);
        // SAFETY: the option value is a live `c_int` of the length passed.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_UDP,
                UDP_GRO,
                (&raw const value).cast(),
                mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        rc == 0
    }

    /// The thread that prepares `UDP_GRO` for sockets already in use.
    ///
    /// The first such socket on a host makes the kernel rewrite some of its
    /// own code on every CPU, and `setsockopt` returns when that is done:
    /// 0.16 ms on a machine with 64 cores (0.2 us while another socket has
    /// the option). The slots for trains are fresh memory, which the kernel
    /// clears page by page as it is first used: for a batch of 20 datagrams
    /// some 30 us. An I/O thread waits for neither. It orders the slots,
    /// takes them into use when they are ready, and only then orders the
    /// option, so that no train arrives without room ([`GroSwitch`]).
    ///
    /// One thread per process, asleep; it ends with the last batch that
    /// ever watched ([`RecvBatch::watch_gro`]).
    struct GroSwitcher(Jobs<Arc<GroSwitch>>);

    /// Orders that wait for the thread at most. A batch has one at a time, so
    /// they are full only if so many engines switch at once, and for some ten
    /// milliseconds then.
    const ORDERS: usize = 256;

    /// One batch on its way to `UDP_GRO`. The thread works on it while
    /// `stage` is `MAKE_ROOM` or `SET_OPTION`, the batch otherwise (also with
    /// `REFUSED` added: then the order did not reach the thread).
    struct GroSwitch {
        stage: AtomicU8,
        /// The slots, and how many of them to have ready for use.
        room: Mutex<Option<Mapping>>,
        slots: usize,
        /// Woken when they are, and again when all is done: an idle engine
        /// would not come to look.
        waker: Option<crate::EngineWaker>,
        /// A duplicate of the socket. Taken out by whoever comes first: the
        /// thread, or the batch when it is dropped. The thread holds the
        /// lock until it has closed the descriptor again.
        socket: Mutex<Option<OwnedFd>>,
    }
    const MAKE_ROOM: u8 = 0;
    const ROOM_MADE: u8 = 1;
    const SET_OPTION: u8 = 2;
    const OPTION_SET: u8 = 3;
    const REFUSED: u8 = 4;

    /// (Nothing panics with one of these locks held.)
    fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(PoisonError::into_inner)
    }

    impl GroSwitcher {
        /// The process's thread, started if there is none.
        fn get() -> Option<Arc<Self>> {
            static CURRENT: Mutex<Weak<GroSwitcher>> = Mutex::new(Weak::new());
            let mut current = lock(&CURRENT);
            if let Some(running) = current.upgrade() {
                return Some(running);
            }
            let started = Arc::new(Self::start(ORDERS)?);
            *current = Arc::downgrade(&started);
            Some(started)
        }

        fn start(orders: usize) -> Option<Self> {
            let work = |order: Arc<GroSwitch>| order.carry_out();
            let started = Jobs::spawn("udp-gro", 1, orders, leave_the_io_core, work);
            started.ok().map(Self)
        }

        /// Never waits, whatever the thread is doing. If its queue is full the
        /// order is marked, and [`RecvBatch::advance`] gives it again.
        fn order(&self, order: &Arc<GroSwitch>, stage: u8) {
            order.stage.store(stage, Ordering::Release);
            if self.0.submit(Arc::clone(order)).is_err() {
                order.stage.store(stage | REFUSED, Ordering::Release);
            }
        }
    }

    impl GroSwitch {
        /// On the thread.
        fn carry_out(&self) {
            if self.stage.load(Ordering::Acquire) == MAKE_ROOM {
                let mut room = Mapping::new(BATCH * TRAIN_STRIDE);
                if let Some(room) = &mut room {
                    (0..self.slots).for_each(|i| room.touch(slot_offset(i)));
                }
                *lock(&self.room) = room;
                self.stage.store(ROOM_MADE, Ordering::Release);
            } else {
                let mut socket = lock(&self.socket);
                if let Some(fd) = socket.take() {
                    set_udp_gro(fd.as_raw_fd(), true);
                }
                self.stage.store(OPTION_SET, Ordering::Release);
            }
            if let Some(waker) = &self.waker {
                let _ = waker.wake();
            }
        }
    }

    /// A private anonymous mapping: zero-filled, resident only where it was
    /// touched, and never backed by huge pages (the first byte of a slot
    /// would make 2 MiB resident).
    struct Mapping {
        base: NonNull<u8>,
        len: usize,
    }

    impl Mapping {
        fn new(len: usize) -> Option<Self> {
            // SAFETY: a fresh anonymous mapping; no existing memory is
            // affected.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return None;
            }
            // SAFETY: the mapping made above. A kernel without huge pages
            // refuses the advice, which is as good.
            unsafe { libc::madvise(p, len, libc::MADV_NOHUGEPAGE) };
            Some(Self { base: NonNull::new(p.cast())?, len })
        }

        /// Makes the page at `offset` resident.
        fn touch(&mut self, offset: usize) {
            assert!(offset < self.len);
            // SAFETY: a byte inside the mapping, which `&mut self` owns.
            unsafe { self.base.as_ptr().add(offset).write_volatile(0) };
        }

        /// Gives the pages from `offset` on back to the system.
        fn release_from(&mut self, offset: usize) {
            // SAFETY: a page-aligned range inside the mapping. Nothing in it
            // is in use: the caller holds `&mut self` and has handed out
            // everything it received.
            unsafe {
                libc::madvise(
                    self.base.as_ptr().add(offset).cast(),
                    self.len - offset,
                    libc::MADV_DONTNEED,
                )
            };
        }
    }

    // SAFETY: memory this value alone owns, reached through `&mut self` or by
    // the batch that has taken the value.
    unsafe impl Send for Mapping {}

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: the mapping made in `new`, unmapped once.
            unsafe { libc::munmap(self.base.as_ptr().cast(), self.len) };
        }
    }

    /// What the kernel reads and writes besides the datagrams. It lives in
    /// one heap block that never moves, so the pointers in it are written
    /// once and only the lengths the kernel overwrote are set again.
    struct Headers {
        msgs: [libc::mmsghdr; BATCH],
        iovs: [libc::iovec; BATCH],
        names: [Name; BATCH],
        control: [[u64; CONTROL_WORDS]; BATCH],
    }

    /// A sender's address (IPv4 or IPv6) as the kernel writes it.
    #[repr(C, align(32))]
    struct Name(libc::sockaddr_in6);

    /// One datagram of a batch that has trains in it.
    #[derive(Clone, Copy)]
    struct Item {
        at: NonNull<u8>,
        /// The sender: the name buffer of the message it came in.
        from: NonNull<Name>,
        len: u16,
    }

    /// Receives datagrams in batches, one `recvmmsg` at a time.
    ///
    /// With [`enable_gro`](Self::enable_gro) one message of a batch can be a
    /// train: datagrams of one sender that the kernel kept (or put) together.
    /// [`fill`](Self::fill) takes trains apart, so its caller sees datagrams
    /// only, each with its own bytes, its sender and its place in the order
    /// of arrival, and never more than [`BATCH`] at a time.
    pub struct RecvBatch {
        hdrs: NonNull<Headers>,
        /// The slots without GRO: `BATCH` of `SLOT_BYTES`. Empty with it.
        /// (Boxed raw: the kernel writes here through pointers in `hdrs`.)
        plain: Option<NonNull<PlainSlots>>,
        /// The slots with GRO: `BATCH` of `TRAIN_BYTES`, `slot_offset` apart.
        wide: Option<Mapping>,
        /// Control bytes offered per message: none without GRO.
        control: usize,
        /// Datagrams of the last batch.
        listed: usize,
        /// Where they are, unless every message was one datagram: then
        /// datagram `i` is message `i` and this is not filled in.
        items: [Item; BATCH],
        by_message: bool,
        /// Segment size of each message that came with one (bit `i` of
        /// `marked`); `UNKNOWN` when it was cut off.
        segs: [usize; BATCH],
        marked: u64,
        /// Messages of the last call, and the first not fully handed out.
        got: usize,
        next: usize,
        /// Bytes of message `next` handed out already: its train did not
        /// fit the batch.
        done: usize,
        /// The last call returned fewer messages than were offered.
        short: bool,
        /// The option is on, or ordered: a train can arrive at any time.
        gro: bool,
        /// The first switch while receiving, until it is complete.
        switching: Option<Arc<GroSwitch>>,
        /// Who does it. Kept to the end: a thread that exits holds up the
        /// others of its process for a moment.
        switcher: Option<Arc<GroSwitcher>>,
        /// The duplicate of the socket that the switch needs, made ahead of
        /// it by [`watch_gro`](Self::watch_gro): a descriptor for which the
        /// kernel has to enlarge the process's table (the 65th, the 129th
        /// and so on) takes it until every CPU has let go of the old one,
        /// 6 to 22 ms on a busy machine with 56.
        twin: Option<OwnedFd>,
        /// `enable_gro` or `watch_gro` succeeded once, the latter if `auto`.
        able: bool,
        auto: bool,
        /// [`watch_gro`](Self::watch_gro) is in force: `watch_in` calls that
        /// bring something until a batch is looked at again, `watch_period`
        /// between two of them, and the datagrams looked at and found in a
        /// row since the last verdict.
        watching: bool,
        watch_in: u8,
        watch_period: u8,
        watched: usize,
        rows: usize,
        /// Messages offered per call: under [`BATCH`] for `train_calls`
        /// more calls.
        offer: usize,
        train_calls: u8,
        /// Slots that long trains have been written to, at most.
        touched: usize,
        pub stats: super::RxStats,
    }

    type PlainSlots = [[u8; SLOT_BYTES]; BATCH];

    // SAFETY: `hdrs`, `plain` and `wide` are memory this value alone owns;
    // every pointer in them and in `items` leads into that memory, none into
    // the value itself, so moving it to another thread moves them along.
    unsafe impl Send for RecvBatch {}
    // SAFETY: a shared `&RecvBatch` reaches plain data only (`stats` and
    // flags). The raw pointers are followed solely by methods that take
    // `&mut self`, and there is no interior mutability but in the `Arc`s of
    // a switch, which are `Sync` themselves, so threads holding `&RecvBatch`
    // cannot race. Any new `&self` method must keep to that.
    unsafe impl Sync for RecvBatch {}

    /// A zero-filled heap block, to be freed as a `Box<T>`. Nothing is written
    /// to fresh memory: a page of it becomes resident when it is first used.
    ///
    /// # Safety
    /// All-zero bytes must be a valid `T`.
    unsafe fn zeroed_block<T>() -> NonNull<T> {
        const { assert!(mem::size_of::<T>() != 0) };
        let layout = Layout::new::<T>();
        // SAFETY: the layout has a size (checked above).
        let block = unsafe { alloc_zeroed(layout) };
        NonNull::new(block.cast()).unwrap_or_else(|| handle_alloc_error(layout))
    }

    impl Drop for RecvBatch {
        fn drop(&mut self) {
            if let Some(order) = self.switching.take() {
                // No duplicate of the socket may outlive its owner, or the
                // port would stay taken for a moment. If the thread is just
                // at it, this waits for that one call, as long as closing
                // the only socket with `UDP_GRO` takes in any case.
                drop(lock(&order.socket).take());
            }
            // SAFETY: both blocks came from `zeroed_block` (the global
            // allocator, the layout of their type) and are freed once
            // (`enable_gro` takes `plain` out when it frees it).
            unsafe {
                drop(Box::from_raw(self.hdrs.as_ptr()));
                if let Some(plain) = self.plain {
                    drop(Box::from_raw(plain.as_ptr()));
                }
            }
        }
    }

    impl RecvBatch {
        pub fn new() -> Self {
            // SAFETY: plain C structs and integers, valid when all-zero.
            let (hdrs, plain) = unsafe { (zeroed_block::<Headers>(), zeroed_block::<PlainSlots>()) };
            for i in 0..BATCH {
                // SAFETY: the two live blocks made above, `i` in range of
                // their arrays; nothing else refers to them.
                unsafe {
                    let h = hdrs.as_ptr();
                    (*h).iovs[i] = libc::iovec {
                        iov_base: (&raw mut (*plain.as_ptr())[i]).cast(),
                        iov_len: SLOT_BYTES,
                    };
                    let m = &mut (*h).msgs[i].msg_hdr;
                    m.msg_name = (&raw mut (*h).names[i]).cast();
                    m.msg_namelen = NAME_BYTES as libc::socklen_t;
                    m.msg_iov = &raw mut (*h).iovs[i];
                    m.msg_iovlen = 1;
                }
            }
            Self {
                hdrs,
                plain: Some(plain),
                wide: None,
                control: 0,
                listed: 0,
                items: [Item { at: NonNull::dangling(), from: NonNull::dangling(), len: 0 }; BATCH],
                by_message: true,
                segs: [0; BATCH],
                marked: 0,
                got: 0,
                next: 0,
                done: 0,
                short: false,
                gro: false,
                switching: None,
                switcher: None,
                twin: None,
                able: false,
                auto: false,
                watching: false,
                watch_in: 1,
                watch_period: 1,
                watched: 0,
                rows: 0,
                offer: BATCH,
                train_calls: 0,
                touched: 0,
                stats: super::RxStats::default(),
            }
        }

        /// Asks the kernel to deliver the trains of `socket` whole
        /// (`UDP_GRO`, Linux 5.0+). False when it cannot: they then arrive
        /// one per message, as before the call. The datagrams of the last
        /// [`fill`](Self::fill) are gone when this is called for the first
        /// time.
        ///
        /// A socket with GRO on must be read with a batch on which this was
        /// called: elsewhere a train is cut short and lost.
        ///
        /// For the time before a socket is in use: this can take a fraction
        /// of a millisecond ([`enable_gro_soon`](Self::enable_gro_soon) does
        /// not).
        pub fn enable_gro(&mut self, socket: &UdpSocket) -> bool {
            self.watching = false;
            if self.gro && self.switching.is_some() {
                return true;
            }
            self.switching = None;
            // Room first, so that no train can arrive without it.
            let wide = match self.plain {
                Some(_) => match Mapping::new(BATCH * TRAIN_STRIDE) {
                    None => return false,
                    wide => wide,
                },
                None => None,
            };
            self.gro = set_udp_gro(socket.as_raw_fd(), true);
            if self.gro {
                self.able = true;
                if let Some(wide) = wide {
                    self.widen(wide);
                }
            }
            self.gro
        }

        /// [`enable_gro`](Self::enable_gro) for a socket in use on which
        /// [`watch_gro`](Self::watch_gro) or `enable_gro` succeeded before
        /// (false otherwise). It does not wait for the kernel: the first
        /// time another thread does what takes long, and some of the next
        /// receive calls take over what it has done ([`gro`](Self::gro) is
        /// true from then on). `waker` is woken when there is something to
        /// take over, for a caller that would not receive without a reason;
        /// it may also call [`advance`](Self::advance).
        pub fn enable_gro_soon(
            &mut self,
            socket: &UdpSocket,
            waker: Option<&crate::EngineWaker>,
        ) -> bool {
            self.watching = false;
            if self.gro || self.switching.is_some() {
                return true;
            }
            if !self.able {
                return false;
            }
            if self.plain.is_none() {
                // The socket had the option before. What the kernel prepared
                // for it is there until the socket is closed.
                return self.enable_gro(socket);
            }
            let Some(switcher) = &self.switcher else {
                return false;
            };
            let order = Arc::new(GroSwitch {
                stage: AtomicU8::new(MAKE_ROOM),
                room: Mutex::new(None),
                // As many as the last call filled will do to begin with.
                slots: self.got.max(8),
                waker: waker.cloned(),
                socket: Mutex::new(None),
            });
            switcher.order(&order, MAKE_ROOM);
            self.switching = Some(order);
            true
        }

        /// Takes over what the other thread has done since
        /// [`enable_gro_soon`](Self::enable_gro_soon), if there is anything.
        /// [`fill`](Self::fill) does so too. The datagrams of the last `fill`
        /// are gone.
        pub fn advance(&mut self, socket: &UdpSocket) {
            let (Some(order), Some(switcher)) = (&self.switching, &self.switcher) else {
                return;
            };
            match order.stage.load(Ordering::Acquire) {
                ROOM_MADE => {
                    let (order, switcher) = (Arc::clone(order), Arc::clone(switcher));
                    let room = lock(&order.room).take();
                    let twin = self.twin.take();
                    let twin = twin.map_or_else(|| socket.as_fd().try_clone_to_owned(), Ok);
                    let (Some(wide), Ok(twin)) = (room, twin) else {
                        // No memory or no descriptor: it stays as it is.
                        self.switching = None;
                        self.able = false;
                        return;
                    };
                    self.widen(wide);
                    self.gro = true;
                    *lock(&order.socket) = Some(twin);
                    switcher.order(&order, SET_OPTION);
                }
                OPTION_SET => self.switching = None,
                refused if refused & REFUSED != 0 => switcher.order(order, refused & !REFUSED),
                _ => {}
            }
        }

        /// Receives into slots with room for trains from now on.
        fn widen(&mut self, wide: Mapping) {
            for i in 0..BATCH {
                // SAFETY: as in `new`; slot `i` lies inside the mapping
                // (its offset is under a page, and the stride has room for
                // that and `TRAIN_BYTES`).
                unsafe {
                    let h = self.hdrs.as_ptr();
                    (*h).iovs[i] = libc::iovec {
                        iov_base: wide.base.add(slot_offset(i)).as_ptr().cast(),
                        iov_len: TRAIN_BYTES,
                    };
                    let m = &mut (*h).msgs[i].msg_hdr;
                    m.msg_control = (&raw mut (*h).control[i]).cast();
                    m.msg_controllen = CONTROL_BYTES as _;
                }
            }
            // No header points at the plain slots any more, and no item.
            self.listed = 0;
            self.got = 0;
            self.next = 0;
            if let Some(plain) = self.plain.take() {
                // SAFETY: made by `zeroed_block`, freed once.
                drop(unsafe { Box::from_raw(plain.as_ptr()) });
            }
            self.wide = Some(wide);
            self.control = CONTROL_BYTES;
        }

        /// [`enable_gro_soon`](Self::enable_gro_soon), but once the datagrams
        /// that arrive show that it would pay: when enough of them come in
        /// rows of one sender and one length, which is what a train is made
        /// of. Many small senders keep the plain receive path, with nothing
        /// to pay in the kernel's network layer either. False when the
        /// kernel has no `UDP_GRO`.
        ///
        /// For a batch that serves this one socket.
        pub fn watch_gro(&mut self, socket: &UdpSocket) -> bool {
            if self.gro || self.switching.is_some() {
                return true;
            }
            if self.plain.is_some() {
                // Turning off what is off changes nothing and tells whether
                // the kernel has the option and lets this process set it.
                if self.switcher.is_none() && set_udp_gro(socket.as_raw_fd(), false) {
                    self.switcher = GroSwitcher::get();
                }
                self.able = self.switcher.is_some();
                if self.able && self.twin.is_none() {
                    self.twin = socket.as_fd().try_clone_to_owned().ok();
                }
            }
            self.auto = true;
            self.watching = self.able;
            self.watch_in = 1;
            self.watch_period = 1;
            self.watched = 0;
            self.rows = 0;
            self.watching
        }

        /// After [`try_disable_gro`](Self::try_disable_gro): back to what
        /// was in force before, [`watch_gro`](Self::watch_gro) or
        /// [`enable_gro`](Self::enable_gro). Does nothing on a batch on which
        /// neither succeeded.
        pub fn resume_gro(&mut self, socket: &UdpSocket) {
            if self.able && !self.gro && !self.watching {
                if self.auto {
                    self.watch_gro(socket);
                } else {
                    self.enable_gro_soon(socket, None);
                }
            }
        }

        /// A receive call while watching or switching.
        #[cold]
        #[inline(never)]
        fn attend(&mut self, socket: &UdpSocket) {
            if self.watching {
                self.watch(socket);
            } else {
                self.advance(socket);
            }
        }

        /// Looks at the batch before this call, now and then, and turns GRO
        /// on when that is due.
        fn watch(&mut self, socket: &UdpSocket) {
            if self.got == 0 {
                // Nothing came with that call, so it says nothing. (Counted,
                // it hides what comes: a receiver that reads twice per burst
                // could have every look fall on the empty read, for ever.)
                return;
            }
            self.watch_in -= 1;
            if self.watch_in != 0 {
                return;
            }
            self.watch_in = self.watch_period;
            // SAFETY: the headers and names are this value's own, and all
            // plain data: the kernel's, or zero where it never wrote.
            let (msgs, names) = unsafe {
                let h = self.hdrs.as_ptr();
                (&(&(*h).msgs)[..self.got], &(&(*h).names)[..self.got])
            };
            let row = |i: &usize| {
                let (a, b) = (&names[i - 1].0, &names[*i].0);
                msgs[i - 1].msg_len == msgs[*i].msg_len
                    && (a.sin6_port, a.sin6_flowinfo) == (b.sin6_port, b.sin6_flowinfo)
                    && a.sin6_addr.s6_addr == b.sin6_addr.s6_addr
            };
            self.rows += (1..self.got).filter(row).count();
            self.watched += self.got;
            if self.watched < WATCH_SAMPLE {
                return;
            }
            if self.rows * WATCH_SHARE >= self.watched {
                self.enable_gro_soon(socket, None);
            }
            // (1, 3, 7, 15, 31: always odd.)
            self.watch_period = (self.watch_period * 2 + 1).min(WATCH_PERIOD);
            self.watched = 0;
            self.rows = 0;
        }

        /// Turns GRO off for `socket`, if that can be done without losing
        /// anything: a train that is already queued would arrive without
        /// its segment size. So it is done only while the queue is empty;
        /// otherwise nothing changes and the answer is false. Ask again
        /// when a batch came back with [`drained`](Self::drained). (It
        /// ends [`watch_gro`](Self::watch_gro) in any case.)
        pub fn try_disable_gro(&mut self, socket: &UdpSocket) -> bool {
            let fd = socket.as_raw_fd();
            self.watching = false;
            if !self.gro {
                // (A switch that has only just begun ends here.)
                self.switching = None;
                return true;
            }
            self.advance(socket);
            if self.switching.is_some() {
                return false;
            }
            if !self.drained() || !set_udp_gro(fd, false) {
                return false;
            }
            let mut byte = 0u8;
            // SAFETY: one writable byte, of the length passed.
            let n = unsafe {
                libc::recv(
                    fd,
                    (&raw mut byte).cast(),
                    1,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
                self.gro = false;
                return true;
            }
            set_udp_gro(fd, true);
            false
        }

        /// Offers `bytes` of control room per message instead.
        #[cfg(test)]
        pub fn set_control_room(&mut self, bytes: usize) {
            self.control = bytes;
            for i in 0..BATCH {
                // SAFETY: a header of this value's own.
                unsafe { (*self.hdrs.as_ptr()).msgs[i].msg_hdr.msg_controllen = bytes as _ };
            }
        }

        /// Start and length of the slots for trains.
        #[cfg(test)]
        pub fn slots(&self) -> (*const u8, usize) {
            let wide = self.wide.as_ref().expect("GRO is on");
            (wide.base.as_ptr(), wide.len)
        }

        /// True while [`watch_gro`](Self::watch_gro) is looking for a
        /// reason to turn GRO on.
        pub fn watching(&self) -> bool {
            self.watching
        }

        /// True while the kernel may hand over trains.
        #[inline]
        pub fn gro(&self) -> bool {
            self.gro
        }

        /// True when the last [`fill`](Self::fill) emptied the socket queue
        /// and everything it read has been handed out.
        pub fn drained(&self) -> bool {
            self.short && self.next == self.got
        }

        /// Clears the stale `short` flag at the start of a new receive pass:
        /// leftover datagrams from an earlier short GRO batch must not make
        /// the new pass claim the socket is empty without calling `recvmmsg`
        /// again after a fresh edge-triggered readiness notification.
        pub fn clear_drained(&mut self) {
            self.short = false;
        }

        /// True when there was a train in what the last batch came from.
        pub fn has_trains(&self) -> bool {
            !self.by_message
        }

        /// Datagrams already read that the next [`fill`](Self::fill) hands
        /// out without a system call.
        pub fn holds_more(&self) -> bool {
            self.next < self.got
        }

        /// Gives back some of the memory that a burst of long trains took
        /// beyond what the next calls will use (see `TRAIN_ROOM`), and with
        /// it the datagrams of the last [`fill`](Self::fill). Usually there
        /// is nothing to do; after such a burst, call it until
        /// [`oversized`](Self::oversized) says no, at times when nothing is
        /// urgent.
        #[inline]
        pub fn trim(&mut self) {
            if self.oversized() {
                self.touched = self.offer.max(self.touched.saturating_sub(TRIM_SLOTS));
                self.listed = 0;
                if let Some(wide) = &mut self.wide {
                    wide.release_from(self.touched * TRAIN_STRIDE);
                }
            }
        }

        /// True when [`trim`](Self::trim) would give memory back.
        #[inline]
        pub fn oversized(&self) -> bool {
            self.touched > self.offer && !self.holds_more()
        }

        /// The next datagrams, [`BATCH`] at most, in the order they arrived:
        /// what an earlier call read and did not hand out, else the
        /// result of one `recvmmsg(MSG_DONTWAIT)`. Zero means the queue was
        /// empty; [`drained`](Self::drained) says whether it is now. Access
        /// each datagram with [`item_mut`](Self::item_mut).
        ///
        /// Do not use the batch for another socket while it
        /// [holds more](Self::holds_more): that belongs to the socket it was
        /// read from.
        pub fn fill(&mut self, socket: &UdpSocket) -> io::Result<usize> {
            loop {
                if self.next < self.got {
                    self.list();
                    if self.listed != 0 {
                        break;
                    }
                }
                self.receive(socket)?;
                if self.marked == 0 {
                    // One datagram per message: they are all handed out.
                    self.by_message = true;
                    self.listed = self.got;
                    self.next = self.got;
                    break;
                }
                self.by_message = false;
            }
            self.stats.packets += self.listed as u64;
            Ok(self.listed)
        }

        /// One `recvmmsg`. The messages of the call before it are done with.
        #[inline]
        fn receive(&mut self, socket: &UdpSocket) -> io::Result<()> {
            if self.watching || self.switching.is_some() {
                self.attend(socket);
            }
            self.got = 0;
            self.next = 0;
            self.listed = 0;
            self.marked = 0;
            if self.train_calls != 0 {
                self.train_calls -= 1;
                if self.train_calls == 0 {
                    self.offer = BATCH;
                }
            }
            let offer = self.offer;
            // SAFETY: the block holds `BATCH` headers, each as `new` (and
            // `enable_gro`) set it up, whose pointers lead to memory this
            // value owns.
            let n = unsafe {
                libc::recvmmsg(
                    socket.as_raw_fd(),
                    (&raw mut (*self.hdrs.as_ptr()).msgs).cast(),
                    offer as libc::c_uint,
                    libc::MSG_DONTWAIT,
                    std::ptr::null_mut(),
                )
            };
            self.stats.syscalls += 1;
            self.short = false;
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::WouldBlock {
                    return Err(err);
                }
                self.short = true;
                self.stats.empty += 1;
                return Ok(());
            }
            self.got = (n as usize).min(offer);
            self.short = self.got < offer;
            // SAFETY: the headers are this value's own, and nothing else
            // refers to them between two calls.
            let msgs = unsafe { &mut (*self.hdrs.as_ptr()).msgs };
            for (i, m) in msgs[..self.got].iter_mut().enumerate() {
                let m = &mut m.msg_hdr;
                let cut = m.msg_flags & libc::MSG_CTRUNC;
                if m.msg_controllen as u64 | cut as u64 != 0 {
                    // Control data that was cut off can only have been the
                    // segment size while there are trains. (Without GRO no
                    // room is offered: the kernel sets the flag on every
                    // message of a socket with some other such option.)
                    let lost = (cut != 0 && self.gro).then_some(UNKNOWN);
                    // SAFETY: the kernel has just filled this header in.
                    if let Some(seg) = unsafe { gro_segment(m) }.or(lost) {
                        self.segs[i] = seg;
                        self.marked |= 1 << i;
                    }
                }
                // The kernel put its own lengths here and changed nothing
                // else that it reads: with these two set back, the header is
                // ready for the next call.
                m.msg_namelen = NAME_BYTES as libc::socklen_t;
                m.msg_controllen = self.control as _;
            }
            Ok(())
        }

        /// Lists the next datagrams of the messages received, trains taken
        /// apart.
        fn list(&mut self) {
            let mut n = 0;
            while n < BATCH && self.next < self.got {
                let i = self.next;
                // SAFETY: `i < got <= BATCH`: a header of a message that was
                // received, whose iovec points at slot `i`.
                let (mut item, len) = unsafe {
                    let h = self.hdrs.as_ptr();
                    let at = NonNull::new_unchecked((*h).iovs[i].iov_base.cast::<u8>());
                    let from = NonNull::new_unchecked(&raw mut (*h).names[i]);
                    (Item { at, from, len: 0 }, (*h).msgs[i].msg_len as usize)
                };
                let seg = if self.marked >> i & 1 != 0 { self.segs[i] } else { WHOLE };
                if seg == UNKNOWN {
                    self.stats.unsplit += 1;
                } else if len <= seg {
                    item.len = len.min(SLOT_BYTES) as u16;
                    self.items[n] = item;
                    n += 1;
                } else {
                    let slot = item.at;
                    let mut at = self.done;
                    if at == 0 {
                        self.stats.gro_trains += 1;
                        self.stats.gro_segments += len.div_ceil(seg) as u64;
                        if len > SLOT_BYTES {
                            self.touched = self.touched.max(i + 1);
                            let fit = offer_for(len);
                            if fit <= self.offer {
                                self.offer = fit;
                                self.train_calls = TRAIN_CALLS;
                            }
                        }
                    }
                    let whole = seg.min(SLOT_BYTES) as u16;
                    while at < len && n < BATCH {
                        // SAFETY: `at < len`, inside the same slot.
                        item.at = unsafe { slot.add(at) };
                        item.len = if len - at < seg { (len - at).min(SLOT_BYTES) as u16 } else { whole };
                        self.items[n] = item;
                        n += 1;
                        at += seg;
                    }
                    if at < len {
                        self.done = at;
                        break;
                    }
                    self.done = 0;
                }
                self.next += 1;
            }
            self.listed = n;
        }

        /// The connection id (bytes 4 to 8) in datagram `i` of the last
        /// [`fill`](Self::fill), 0 if it is shorter; `None` where
        /// [`item_mut`](Self::item_mut) has nothing.
        #[inline]
        pub(crate) fn conn_id(&mut self, i: usize) -> Option<u32> {
            let (_, d) = self.item_mut(i)?;
            Some(d.first_chunk::<8>().map_or(0, |&[_, _, _, _, a, b, c, d]| {
                u32::from_be_bytes([a, b, c, d])
            }))
        }

        /// Returns `(sender_addr, mutable_payload_slice)` for datagram `i`
        /// of the last [`fill`](Self::fill) call.
        #[inline]
        pub fn item_mut(&mut self, i: usize) -> Option<(SocketAddr, &mut [u8])> {
            if i >= self.listed {
                return None;
            }
            // SAFETY: `i < listed <= BATCH`. Both ways lead to bytes the
            // kernel wrote into memory this value owns: slot `i` holds
            // `msg_len` bytes, and `list` cut its items to lie inside their
            // slots without overlap. A length is never over `SLOT_BYTES`,
            // which every slot has. The kernel writes there again only in
            // `fill`, which needs `&mut self` like this borrow does.
            unsafe {
                let (at, len, from) = if self.by_message {
                    let h = self.hdrs.as_ptr();
                    let len = ((*h).msgs[i].msg_len as usize).min(SLOT_BYTES);
                    ((*h).iovs[i].iov_base.cast::<u8>(), len, &(*h).names[i])
                } else {
                    let item = self.items.get_unchecked(i);
                    (item.at.as_ptr(), item.len.into(), item.from.as_ref())
                };
                Some((name_to_addr(&from.0)?, std::slice::from_raw_parts_mut(at, len)))
            }
        }
    }

    /// Segment size of a message that came without one: it is one datagram.
    const WHOLE: usize = usize::MAX;
    /// `RecvBatch::segs`: control data was cut off, and what is left does
    /// not say how to take the message apart.
    const UNKNOWN: usize = 0;

    /// The segment size the kernel attached to a coalesced train, if there
    /// is one and all of it.
    ///
    /// # Safety
    /// `hdr` must be a message header as `recvmsg` left it: its control
    /// pointer and length describe live, initialized bytes.
    unsafe fn gro_segment(hdr: &libc::msghdr) -> Option<usize> {
        // SAFETY: per this function's contract the control bytes are live;
        // the `CMSG` macros stay within the length in `hdr`, and the value
        // is read only when the control message says it is all there.
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(hdr);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_UDP && (*c).cmsg_type == UDP_GRO {
                    let whole = libc::CMSG_LEN(mem::size_of::<libc::c_int>() as u32);
                    if (*c).cmsg_len < whole as usize {
                        return None;
                    }
                    let seg = libc::CMSG_DATA(c).cast::<libc::c_int>().read_unaligned();
                    return usize::try_from(seg).ok().filter(|&seg| seg != 0);
                }
                c = libc::CMSG_NXTHDR(hdr, c);
            }
        }
        None
    }

    /// The address in a name buffer.
    #[inline]
    fn name_to_addr(name: &libc::sockaddr_in6) -> Option<SocketAddr> {
        match name.sin6_family as libc::c_int {
            libc::AF_INET => {
                // SAFETY: a `sockaddr_in` is smaller than a `sockaddr_in6`,
                // no more aligned, and any bytes are a valid value of it.
                let s4 = unsafe { &*std::ptr::from_ref(name).cast::<libc::sockaddr_in>() };
                let ip = Ipv4Addr::from(u32::from_be(s4.sin_addr.s_addr));
                Some(SocketAddr::V4(SocketAddrV4::new(ip, u16::from_be(s4.sin_port))))
            }
            libc::AF_INET6 => Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(name.sin6_addr.s6_addr),
                u16::from_be(name.sin6_port),
                name.sin6_flowinfo,
                name.sin6_scope_id,
            ))),
            _ => None,
        }
    }

    /// `UDP_SEGMENT` control message: one `cmsghdr` plus the `u16` segment
    /// size. `repr(C)` pads it to `CMSG_SPACE(2)` on every Linux ABI.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GsoCmsg {
        hdr: libc::cmsghdr,
        seg: u16,
    }

    /// Scratch for one system call. The shared queue owns all payloads.
    pub struct Sender {
        /// One destination per message.
        addrs: [libc::sockaddr_storage; BATCH],
        /// One iovec per message: a GSO train is one block of memory.
        iovs: [libc::iovec; BATCH],
        hdrs: [libc::mmsghdr; BATCH],
        cmsgs: [GsoCmsg; BATCH],
        /// Packets carried by each message of the last build.
        counts: [u8; BATCH],
        gso: bool,
        /// Most bytes in a train.
        train_bytes: usize,
        /// Hosts that refused a train.
        refusals: Refusals,
        /// The caller's clock at the last `submit` (microseconds).
        now: u64,
        pub stats: super::TxStats,
        #[cfg(test)]
        pub last_plan: Vec<u8>,
        /// What the kernel "answers" to the next trains, last one first.
        #[cfg(test)]
        pub train_errors: Vec<libc::c_int>,
    }
    // SAFETY: the raw pointers in `iovs` and `hdrs` are scratch. `submit`
    // rewrites every one it hands to the kernel before the synchronous
    // syscall and none is read afterwards, so moving the value to another
    // thread cannot leave a pointer that is later dereferenced.
    unsafe impl Send for Sender {}
    // SAFETY: a shared `&Sender` reaches plain data only (`gso()` and the
    // `stats` counters). The raw pointers in `iovs` and `hdrs` are written
    // and handed to the kernel solely by `build` and `submit`, which take
    // `&mut self`, and there is no interior mutability, so threads holding
    // `&Sender` cannot race. Any new `&self` method must keep to that.
    unsafe impl Sync for Sender {}
    impl Sender {
        pub fn new() -> Self {
            Self {
                // SAFETY: zeroed sockaddr, iovec, cmsg and message headers
                // are valid values of those plain C structs.
                addrs: unsafe { mem::zeroed() },
                iovs: unsafe { mem::zeroed() },
                hdrs: unsafe { mem::zeroed() },
                cmsgs: unsafe { mem::zeroed() },
                counts: [0; BATCH],
                gso: false,
                train_bytes: super::GSO_MAX_BYTES,
                refusals: Refusals::new(),
                now: 0,
                stats: super::TxStats::default(),
                #[cfg(test)]
                last_plan: Vec::new(),
                #[cfg(test)]
                train_errors: Vec::new(),
            }
        }

        /// True when the kernel knows `UDP_SEGMENT` (Linux 4.18+). Older
        /// kernels skip the unknown control message and would send a train
        /// as one oversized datagram, so trains are built only after this.
        pub fn probe_gso(socket: &UdpSocket) -> bool {
            let fd = socket.as_raw_fd();
            let mut val: libc::c_int = 0;
            let mut len = mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: val and len are live, correctly sized out-parameters.
            let rc = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_UDP,
                    libc::UDP_SEGMENT,
                    std::ptr::from_mut(&mut val).cast(),
                    &mut len,
                )
            };
            rc == 0
        }

        /// Turns trains on or off. Either way what was learned about
        /// refusing paths is forgotten, so `true` tries trains again now.
        pub fn set_gso(&mut self, on: bool) {
            self.gso = on;
            self.refusals.clear();
        }

        /// No train is longer than this from now on (see [`super::longest_train`]).
        pub fn set_train_bytes(&mut self, bytes: usize) {
            self.train_bytes = bytes;
        }

        /// True while trains are built (as of the last `submit`).
        pub fn gso(&self) -> bool {
            self.gso && !self.refusals.off(self.now)
        }

        /// Lays `packets` out as messages: a run to one destination becomes
        /// one GSO train, anything else one message per datagram. No train
        /// is built for host `skip`. `bytes` holds the packets, each right
        /// behind the one before it.
        fn build(&mut self, packets: &[super::Packet], bytes: &[u8], skip: Option<IpAddr>) -> usize {
            let now = self.now;
            let trains = self.gso();
            let picky = skip.is_some() || self.refusals.any(now);
            let mut m = 0;
            let mut i = 0;
            let mut rest = bytes;
            while i < packets.len() {
                let first = &packets[i];
                let refuses = |host| skip == Some(host) || self.refusals.contains(host, now);
                let (n, len) = if trains && !(picky && refuses(first.dst.ip())) {
                    super::train_len(&packets[i..], self.train_bytes)
                } else {
                    (1, first.len)
                };
                let (message, behind) = rest.split_at(len);
                rest = behind;
                self.iovs[m] = libc::iovec {
                    iov_base: message.as_ptr().cast_mut().cast(),
                    iov_len: len,
                };
                let h = &mut self.hdrs[m].msg_hdr;
                h.msg_namelen = write_addr(&mut self.addrs[m], &first.dst);
                h.msg_name = std::ptr::from_mut(&mut self.addrs[m]).cast();
                h.msg_iov = &mut self.iovs[m];
                h.msg_iovlen = 1;
                if n > 1 {
                    let c = &mut self.cmsgs[m];
                    c.hdr.cmsg_len = (mem::size_of::<libc::cmsghdr>() + mem::size_of::<u16>()) as _;
                    c.hdr.cmsg_level = libc::SOL_UDP;
                    c.hdr.cmsg_type = libc::UDP_SEGMENT;
                    c.seg = first.len as u16;
                    h.msg_control = std::ptr::from_mut(c).cast();
                    h.msg_controllen = mem::size_of::<GsoCmsg>() as _;
                } else {
                    h.msg_control = std::ptr::null_mut();
                    h.msg_controllen = 0;
                }
                h.msg_flags = 0;
                self.hdrs[m].msg_len = 0;
                self.counts[m] = n as u8;
                m += 1;
                i += n;
            }
            m
        }

        /// The system call for the first `msgs` messages; answers like
        /// `sendmmsg`. For one message there are calls that do the same with
        /// less work.
        ///
        /// # Safety
        /// The headers must be as [`build`](Self::build) left them, and what
        /// they point at still there.
        #[inline]
        unsafe fn hand_over(&mut self, fd: RawFd, msgs: usize) -> libc::c_int {
            let flags = libc::MSG_DONTWAIT;
            // SAFETY: per this function's contract. The kernel only reads
            // what the headers point at; it writes `msg_len` in them.
            unsafe {
                if msgs != 1 {
                    return libc::sendmmsg(fd, self.hdrs.as_mut_ptr(), msgs as _, flags);
                }
                let h = &self.hdrs[0].msg_hdr;
                let sent = if h.msg_control.is_null() {
                    let iov = &self.iovs[0];
                    libc::sendto(fd, iov.iov_base, iov.iov_len, flags, h.msg_name, h.msg_namelen)
                } else {
                    libc::sendmsg(fd, h, flags)
                };
                if sent < 0 {
                    -1
                } else {
                    1
                }
            }
        }

        /// Sends a prefix of `packets` (at most [`BATCH`]) with one
        /// `sendmmsg` and returns how many packets left. `bytes` starts with
        /// the first of them and holds the others behind it, without gaps, so
        /// that a train is one block of memory for the kernel. A GSO train is
        /// one message, so it leaves whole or not at all and order is kept.
        /// `now` is the caller's clock in microseconds (it only times how
        /// long a GSO refusal is remembered).
        ///
        /// A train the kernel refuses is resent as plain datagrams within
        /// the same call. Only when those go out is the refusal put down to
        /// segmentation and the host remembered; when the first plain
        /// datagram fails as well it is the destination that is refused,
        /// and the error covers the train's datagrams of that size.
        pub fn submit(
            &mut self,
            socket: &UdpSocket,
            packets: &[super::Packet],
            bytes: &[u8],
            now: u64,
        ) -> Result<usize, super::SubmitError> {
            let fd = socket.as_raw_fd();
            let packets = &packets[..packets.len().min(BATCH)];
            self.now = now;
            // Length of a refused train at the head of `packets` that is
            // being resent as plain datagrams, and what the kernel said.
            let mut refused: Option<(usize, libc::c_int)> = None;
            loop {
                let msgs = self.build(packets, bytes, refused.map(|_| packets[0].dst.ip()));
                #[cfg(test)]
                {
                    self.last_plan = self.counts[..msgs].to_vec();
                }
                #[cfg(test)]
                if let Some(errno) = self.train_errors.pop_if(|_| self.counts[0] > 1) {
                    refused = Some((self.counts[0].into(), errno));
                    continue;
                }
                self.stats.syscalls += 1;
                // SAFETY: `build` pointed the first `msgs` headers at
                // addresses, iovecs and control messages owned by `self`,
                // and each iovec at a part of `bytes`, which is borrowed until
                // the call returns.
                let n = unsafe { self.hand_over(fd, msgs) };
                if n >= 0 {
                    if let Some((_, errno)) = refused.filter(|_| n > 0) {
                        // The same datagrams leave singly: it is
                        // segmentation this path refuses (no checksum
                        // offload, IPsec, segment above the path MTU).
                        let (host, trains) = (packets[0].dst.ip(), self.stats.gso_trains);
                        if self.refusals.insert(host, errno == libc::EIO, trains, now) {
                            self.stats.gso_rejects += 1;
                        }
                    }
                    let mut sent = 0;
                    for &c in &self.counts[..n as usize] {
                        sent += c as usize;
                        if c > 1 {
                            self.stats.gso_trains += 1;
                            self.stats.gso_segments += c as u64;
                        }
                    }
                    self.stats.packets += sent as u64;
                    return Ok(sent);
                }
                let error = io::Error::last_os_error();
                // sendmmsg reports an error only for its first message.
                let failed = self.counts[0] as usize;
                if let Some((train, _)) = refused {
                    // A plain datagram to this destination fails too: not
                    // a GSO matter. Every datagram of the train that has
                    // the size of the first shares its fate (a shorter
                    // last one might still fit a small path MTU).
                    let failed = packets[..train]
                        .iter()
                        .take_while(|p| p.len == packets[0].len)
                        .count();
                    return Err(super::SubmitError { error, failed });
                }
                match error.raw_os_error() {
                    // Nothing of the train was sent. Find out whether it is
                    // segmentation or the destination that was refused:
                    // resend it datagram by datagram.
                    Some(errno @ (libc::EINVAL | libc::EIO | libc::EMSGSIZE | libc::EOPNOTSUPP))
                        if failed > 1 =>
                    {
                        refused = Some((failed, errno));
                    }
                    _ => return Err(super::SubmitError { error, failed }),
                }
            }
        }
    }

    /// Writes `addr` to the head of `to`, and nothing behind it. Returns its
    /// length.
    #[inline]
    fn write_addr(to: &mut libc::sockaddr_storage, addr: &SocketAddr) -> libc::socklen_t {
        let at = std::ptr::from_mut(to);
        // SAFETY: the storage is larger than either address and as aligned.
        // Neither has padding, so all of the storage stays initialized.
        let len = unsafe {
            match *addr {
                SocketAddr::V4(v4) => {
                    at.cast::<libc::sockaddr_in>().write(v4.into());
                    mem::size_of::<libc::sockaddr_in>()
                }
                SocketAddr::V6(v6) => {
                    at.cast::<libc::sockaddr_in6>().write(v6.into());
                    mem::size_of::<libc::sockaddr_in6>()
                }
            }
        };
        len as libc::socklen_t
    }

    #[cfg(test)]
    mod order_tests {
        use super::*;
        use std::time::{Duration, Instant};

        fn order_of_nobody() -> Arc<GroSwitch> {
            Arc::new(GroSwitch {
                stage: AtomicU8::new(MAKE_ROOM),
                room: Mutex::new(None),
                slots: 1,
                waker: None,
                socket: Mutex::new(None),
            })
        }

        fn stage(order: &GroSwitch) -> u8 {
            order.stage.load(Ordering::Acquire)
        }

        /// The thread is held up and its queue is full: neither step of a
        /// switch makes the receiving thread wait. The order is refused, given
        /// again with later receive calls and carried out in the end.
        #[test]
        fn a_receiver_does_not_wait_for_a_full_queue() {
            let switcher = Arc::new(GroSwitcher::start(2).unwrap());
            let limit = Instant::now() + Duration::from_secs(20);
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.set_nonblocking(true).unwrap();
            let mut rx = RecvBatch::new();
            rx.switcher = Some(Arc::clone(&switcher));
            assert!(rx.watch_gro(&socket));
            let first = order_of_nobody();
            let behind = [(); 4].map(|()| order_of_nobody());
            for (step, behind) in [MAKE_ROOM, SET_OPTION].into_iter().zip(behind.chunks(2)) {
                // It cannot finish this order before the lock is free.
                let at_work = lock(&first.room);
                switcher.order(&first, MAKE_ROOM);
                for order in behind {
                    // (The first one may not have been taken yet.)
                    switcher.order(order, MAKE_ROOM);
                    while stage(order) & REFUSED != 0 {
                        assert!(Instant::now() < limit);
                        std::thread::yield_now();
                        switcher.order(order, MAKE_ROOM);
                    }
                }
                if step == MAKE_ROOM {
                    assert!(rx.enable_gro_soon(&socket, None));
                }
                for _ in 0..3 {
                    assert_eq!(rx.fill(&socket).unwrap(), 0);
                    assert_eq!(stage(rx.switching.as_ref().unwrap()), step | REFUSED);
                    // Its slots are in use from the second step on.
                    assert_eq!(rx.gro(), step == SET_OPTION);
                }
                drop(at_work);
                // As far as the next step, which is not ordered before the
                // batch looks again.
                while stage(rx.switching.as_ref().unwrap()) != step + 1 {
                    assert!(Instant::now() < limit);
                    if stage(rx.switching.as_ref().unwrap()) & REFUSED != 0 {
                        assert_eq!(rx.fill(&socket).unwrap(), 0);
                    }
                }
                assert!(behind.iter().all(|order| stage(order) == ROOM_MADE));
            }
            assert_eq!(rx.fill(&socket).unwrap(), 0);
            assert!(rx.gro() && rx.switching.is_none());
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub use linux::{RecvBatch, Sender};

/// Sets `SO_RCVBUF` and, when `send` is set, `SO_SNDBUF` to `bytes` past
/// the `rmem_max` / `wmem_max` limits (`SO_RCVBUFFORCE` /
/// `SO_SNDBUFFORCE`), which needs `CAP_NET_ADMIN`. Returns which of the
/// two (receive, send) took effect.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn force_buffer_sizes(socket: &UdpSocket, bytes: usize, send: bool) -> (bool, bool) {
    let bytes = bytes.min(libc::c_int::MAX as usize / 2) as libc::c_int;
    let force = |name| udp::set_option(socket, libc::SOL_SOCKET, name, bytes).is_ok();
    (
        force(libc::SO_RCVBUFFORCE),
        send && force(libc::SO_SNDBUFFORCE),
    )
}

/// Sets `SO_BUSY_POLL` (microseconds; older kernels want `CAP_NET_ADMIN`
/// to raise it). `SO_PREFER_BUSY_POLL` is left alone: it changes how the
/// device defers its interrupts, which nothing here has measured.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn set_busy_poll(socket: &UdpSocket, micros: u32) -> io::Result<()> {
    let micros = micros.min(libc::c_int::MAX as u32) as libc::c_int;
    udp::set_option(socket, libc::SOL_SOCKET, libc::SO_BUSY_POLL, micros)
}

/// `SO_BUSY_POLL` as the kernel reports it (0 when off or unreadable).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn busy_poll(socket: &UdpSocket) -> u32 {
    udp::option(socket, libc::SOL_SOCKET, libc::SO_BUSY_POLL).map_or(0, |us| us.max(0) as u32)
}

/// Makes the kernel pick the socket of a `SO_REUSEPORT` group from each
/// datagram's bytes: socket number `key % shards` in bind order, where
/// `key` is the connection id (bytes 4..8, big-endian) or, when that is 0
/// (a ClientHello), the big-endian word at `hello_key_offset` (the caller's
/// own connection id, so its retransmits reach one socket). A group whose
/// sockets changed after the program was attached may deliver elsewhere;
/// the engines forward such datagrams themselves by the same rule.
///
/// Classic BPF, attached with `SO_ATTACH_REUSEPORT_CBPF` (Linux 4.5+, no
/// privilege needed); one call on any socket of the group covers all.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn attach_conn_id_steering(
    socket: &UdpSocket,
    shards: u32,
    hello_key_offset: u32,
) -> io::Result<()> {
    // linux/bpf_common.h
    const LD_W_ABS: u16 = 0x20;
    const JEQ_K: u16 = 0x05 | 0x10;
    const MOD_K: u16 = 0x04 | 0x90;
    const RET_A: u16 = 0x06 | 0x10;
    let ins = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    if shards == 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // For UDP the program sees the datagram from its first payload byte. A
    // load past the end of a short datagram ends the program with 0.
    let mut prog = [
        ins(LD_W_ABS, 0, 0, 4),                // A = connection id
        ins(JEQ_K, 0, 1, 0),                   // nonzero: skip the next load
        ins(LD_W_ABS, 0, 0, hello_key_offset), // A = the caller's id
        ins(MOD_K, 0, 0, shards),              // A %= shards
        ins(RET_A, 0, 0, 0),                   // socket number A
    ];
    let fprog = libc::sock_fprog {
        len: prog.len() as libc::c_ushort,
        filter: prog.as_mut_ptr(),
    };
    // SAFETY: `fprog` points at `prog`, which outlives the call; the kernel
    // copies the program and keeps no pointer into this frame.
    let rc = unsafe {
        libc::setsockopt(
            std::os::fd::AsRawFd::as_raw_fd(socket),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_REUSEPORT_CBPF,
            (&raw const fprog).cast(),
            std::mem::size_of::<libc::sock_fprog>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(unix)]
use crate::os::libc;
#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::os::udp;
use crate::os::{AsPoll, Events, PollRef, Token};
use std::io;
use std::net::{SocketAddr, UdpSocket};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;

/// Packets per batch: the outbox capacity and the most datagrams one
/// `recvmmsg` / `sendmmsg` carries.
pub const BATCH: usize = 64;

/// Most segments the kernel accepts in one `UDP_SEGMENT` send
/// (`UDP_MAX_SEGMENTS` is 64 up to Linux 6.8).
pub const GSO_MAX_SEGMENTS: usize = 64;
/// Largest UDP payload of one send over IPv4 (65,535 - 20 - 8).
pub const GSO_MAX_BYTES: usize = 65_507;

/// The longest train for [`EngineConfig::max_train_bytes`](crate::EngineConfig::max_train_bytes).
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", test)),
    allow(dead_code)
)]
pub fn longest_train(asked: u32) -> usize {
    match asked as usize {
        0 => GSO_MAX_BYTES,
        bytes => bytes.min(GSO_MAX_BYTES),
    }
}

/// Send-side counters kept by the socket backend.
#[derive(Clone, Copy, Debug, Default)]
pub struct TxStats {
    /// Send system calls issued (`sendmmsg`, or `sendto` on the portable path).
    pub syscalls: u64,
    /// Datagrams the kernel accepted.
    pub packets: u64,
    /// Messages sent as a GSO train of two or more segments.
    pub gso_trains: u64,
    /// Datagrams that left inside a GSO train.
    pub gso_segments: u64,
    /// Trains the kernel refused for a destination that took the same
    /// datagrams singly; each was resent that way.
    pub gso_rejects: u64,
}

/// Receive-side counters kept by the socket backend.
#[derive(Clone, Copy, Debug, Default)]
pub struct RxStats {
    /// Receive system calls issued (`recvmmsg`, or `recvfrom` elsewhere).
    pub syscalls: u64,
    /// Of those, calls that found the socket queue empty.
    pub empty: u64,
    /// Datagrams read (each one of a train counts).
    pub packets: u64,
    /// Messages that carried a train of two or more datagrams (`UDP_GRO`).
    pub gro_trains: u64,
    /// Datagrams that arrived in such trains.
    pub gro_segments: u64,
    /// Messages dropped because their segment size was cut off with the
    /// rest of their control data (with `UDP_GRO` on and another option on
    /// the socket that uses up the room; nothing in this crate sets one).
    pub unsplit: u64,
}

/// A send the kernel refused for good.
#[derive(Debug)]
pub struct SubmitError {
    pub error: io::Error,
    /// Packets at the head of the batch covered by the refused message.
    pub failed: usize,
}

/// The GSO train that starts at `packets[0]`, in datagrams and in bytes: consecutive
/// datagrams to one destination and one connection id, all the size of the
/// first except an optional shorter last one, within the kernel's segment
/// limit and `most` bytes.
///
/// One connection id per train because a train that is never cut up on the
/// way (loopback, veth between containers) reaches the receiving host as
/// one packet, and a `SO_REUSEPORT` group picks the socket for all of it
/// from the first datagram: a mixed train would land on one shard whole.
///
/// A datagram whose connection id field is 0 is a ClientHello: it names no
/// receiver, and a shard group steers it by its sender's id further in.
/// The hellos of different sessions therefore all carry 0 here and must
/// not share a train (an engine that retries several joins in one batch),
/// so such a datagram always travels alone.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", test)),
    allow(dead_code)
)]
#[inline]
pub fn train_len(packets: &[Packet], most: usize) -> (usize, usize) {
    let first = &packets[0];
    let seg = first.len;
    if first.conn == [0; 4] {
        return (1, seg);
    }
    let mut total = seg;
    let mut n = 1;
    while n < packets.len() && n < GSO_MAX_SEGMENTS {
        let p = &packets[n];
        if p.len == 0
            || p.len > seg
            || p.dst != first.dst
            || p.conn != first.conn
            || total + p.len > most
        {
            break;
        }
        total += p.len;
        n += 1;
        if p.len < seg {
            break;
        }
    }
    (n, total)
}

impl Default for RecvBatch {
    fn default() -> Self {
        Self::new()
    }
}

/// Portable receive side: one `recvfrom` per datagram.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub struct RecvBatch {
    buf: Box<[u8; MAX_DATAGRAM_LEN + 64]>,
    from: Option<SocketAddr>,
    len: usize,
    drained: bool,
    pub stats: RxStats,
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl RecvBatch {
    pub fn new() -> Self {
        Self {
            buf: Box::new([0; MAX_DATAGRAM_LEN + 64]),
            from: None,
            len: 0,
            drained: false,
            stats: RxStats::default(),
        }
    }

    /// Trains are a Linux feature.
    pub fn enable_gro(&mut self, _socket: &UdpSocket) -> bool {
        false
    }
    pub fn enable_gro_soon(
        &mut self,
        _socket: &UdpSocket,
        _waker: Option<&crate::EngineWaker>,
    ) -> bool {
        false
    }
    pub fn advance(&mut self, _socket: &UdpSocket) {}
    pub fn watch_gro(&mut self, _socket: &UdpSocket) -> bool {
        false
    }
    pub fn resume_gro(&mut self, _socket: &UdpSocket) {}
    pub fn try_disable_gro(&mut self, _socket: &UdpSocket) -> bool {
        true
    }
    pub fn watching(&self) -> bool {
        false
    }
    pub fn gro(&self) -> bool {
        false
    }
    pub fn holds_more(&self) -> bool {
        false
    }
    pub fn has_trains(&self) -> bool {
        false
    }
    pub fn trim(&mut self) {}
    pub fn oversized(&self) -> bool {
        false
    }

    /// One datagram a batch: there is none to look ahead to.
    pub(crate) fn conn_id(&mut self, _i: usize) -> Option<u32> {
        None
    }

    /// True when the last [`fill`](Self::fill) found the queue empty.
    pub fn drained(&self) -> bool {
        self.drained
    }

    pub fn clear_drained(&mut self) {
        self.drained = false;
    }

    pub fn fill(&mut self, socket: &UdpSocket) -> io::Result<usize> {
        self.stats.syscalls += 1;
        self.drained = false;
        match socket.recv_from(&mut self.buf[..]) {
            Ok((n, from)) => {
                self.from = Some(from);
                self.len = n;
                self.stats.packets += 1;
                Ok(1)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                self.stats.empty += 1;
                self.drained = true;
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }

    #[inline]
    pub fn item_mut(&mut self, i: usize) -> Option<(SocketAddr, &mut [u8])> {
        if i != 0 {
            return None;
        }
        Some((self.from?, &mut self.buf[..self.len]))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub struct Sender {
    pub stats: TxStats,
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl Sender {
    pub fn new() -> Self {
        Self {
            stats: TxStats::default(),
        }
    }
    pub fn gso(&self) -> bool {
        false
    }
    pub fn submit(
        &mut self,
        socket: &UdpSocket,
        packets: &[Packet],
        bytes: &[u8],
        _now: u64,
    ) -> Result<usize, SubmitError> {
        let p = &packets[0];
        self.stats.syscalls += 1;
        match socket.send_to(&bytes[..p.len], p.dst) {
            Ok(_) => {
                self.stats.packets += 1;
                Ok(1)
            }
            Err(error) => Err(SubmitError { error, failed: 1 }),
        }
    }
}

/// One readiness report from [`Waiter::wait`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ready {
    pub token: Token,
    pub readable: bool,
    pub writable: bool,
}

#[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
use crate::alarm::Alarm;
#[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
use std::os::fd::AsRawFd as _;
/// Under what a [`Waiter::for_poll`]'s own timer is registered.
#[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
const ALARM: Token = Token(Alarm::DATA as usize);

/// Counters of a [`Waiter`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaitStats {
    /// Calls to [`Waiter::wait`].
    pub waits: u64,
    /// System calls those waits issued. One each on Linux 5.11+
    /// (`epoll_pwait2`); the older fallback needs two for a sub-millisecond
    /// wait that ends in an event.
    pub syscalls: u64,
    /// Waits that ended with no event (deadline reached).
    pub timeouts: u64,
}

/// Waits on a [`Poll`](crate::Poll) for readiness or a deadline with **one
/// system call** and reports which tokens fired.
///
/// `Poll::poll` rounds waits up to a millisecond on Linux. `Waiter` calls
/// `epoll_pwait2` (nanosecond timeout, Linux 5.11+), as
/// [`poll_deadline`](crate::poll_deadline) does. Where that is missing, both
/// wait with `ppoll` and collect the events with an `epoll_wait` that does
/// not wait.
///
/// Pair it with [`Engine::observe`](crate::Engine::observe) so the engine
/// reads its socket only after the kernel reported it readable.
///
/// Built with [`for_poll`](Self::for_poll) it also keeps the deadline from
/// one wait to the next, which most loops should have.
pub struct Waiter {
    events: Events,
    stats: WaitStats,
    #[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
    alarm: Option<Alarm>,
}

impl Waiter {
    /// `capacity` is the most events one wait reports (further ones are
    /// reported by the next wait).
    pub fn new(capacity: usize) -> Self {
        Self {
            events: Events::with_capacity(capacity),
            stats: WaitStats::default(),
            #[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
            alarm: None,
        }
    }

    /// A waiter for a loop that waits on `poll` and no other, and is mostly
    /// woken by events before its deadline comes. The waits are those of a
    /// waiter from [`new`](Self::new), and cost less on Linux: a deadline
    /// that several sleeps have in common is a timer in the poll, set once,
    /// where it would be started and cancelled with every sleep. Deadlines
    /// that are new each time, or have few sleeps, are waited for as `new`
    /// does.
    ///
    /// Nothing else may wait on `poll` while this waiter lives: not another
    /// waiter, not [`Poll::poll`](crate::Poll::poll), not a poll that `poll`
    /// is registered with. It would be told of the timer, as an event that
    /// nobody registered, with the token `0x616c_6172_6d5f_9e37`. That token
    /// is taken: register nothing under it.
    ///
    /// Do not use it once `poll` is dropped: a poll made after that may pass
    /// for the old one, and a deadline be missed. The timer takes a file
    /// descriptor; if there is none left, or the system has no such timer,
    /// this is `new`.
    ///
    /// The timer ends a wait as late as a timeout may: by the timer slack of
    /// the thread, which is 50 µs unless `PR_SET_TIMERSLACK` changed it (a
    /// loop that wants to be more punctual sets it before its first wait) and
    /// nothing for a real-time thread.
    /// [`Engine::prepare_wait`](crate::Engine::prepare_wait) may be called at
    /// any time: what it changes counts from the next deadline on.
    pub fn for_poll(poll: &(impl AsPoll + ?Sized), capacity: usize) -> Self {
        #[allow(unused_mut)]
        let mut waiter = Self::new(capacity);
        #[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
        {
            let poll = poll.handle();
            let register = |timer: &_| crate::os::watch(poll, timer, ALARM);
            waiter.alarm = Alarm::new(poll.as_raw_fd(), register).ok();
        }
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan))))]
        let _ = poll;
        waiter
    }

    /// Blocks until a registered source is ready, a waker fires or
    /// `timeout` passes (`None` waits without limit). Returns the number of
    /// events; a signal interruption is reported as zero events.
    ///
    /// `poll` is a [`Poll`](crate::Poll), or another event loop's
    /// ([`AsPoll`]).
    pub fn wait(
        &mut self,
        poll: &mut (impl AsPoll + ?Sized),
        timeout: Option<std::time::Duration>,
    ) -> io::Result<usize> {
        #[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
        if self.alarm.is_some() {
            let now = std::time::Instant::now();
            // (Out of the clock's range: no limit.)
            return self.wait_until(poll, now, timeout.and_then(|t| now.checked_add(t)));
        }
        self.wait_on(poll.handle(), timeout)
    }

    /// [`wait`](Self::wait) with a deadline in place of a timeout. `now` is
    /// the time, or a moment ago: the wait may end that much after the
    /// deadline. (A waiter from [`for_poll`](Self::for_poll) takes deadlines
    /// less than 2 µs apart for one, and may end a wait that much early.)
    pub fn wait_until(
        &mut self,
        poll: &mut (impl AsPoll + ?Sized),
        now: std::time::Instant,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<usize> {
        let poll = poll.handle();
        #[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
        if let Some(alarm) = self.alarm.as_mut() {
            let (timeout, calls) = alarm.prepare(poll.as_raw_fd(), now, deadline);
            self.stats.syscalls += calls;
            let set = alarm.is_set();
            let n = self.wait_on(poll, timeout)?;
            if set && self.events.take(ALARM) {
                self.stats.timeouts += u64::from(n == 1);
                if let Some(alarm) = self.alarm.as_mut() {
                    alarm.fired();
                }
                return Ok(n - 1);
            }
            if let (1.., Some(alarm)) = (n, self.alarm.as_mut()) {
                alarm.woken(now);
            }
            return Ok(n);
        }
        self.wait_on(poll, deadline.map(|d| d.saturating_duration_since(now)))
    }

    fn wait_on(
        &mut self,
        poll: PollRef<'_>,
        timeout: Option<std::time::Duration>,
    ) -> io::Result<usize> {
        let (syscalls, result) = self.events.collect(poll, timeout);
        self.stats.waits += 1;
        self.stats.syscalls += u64::from(syscalls);
        match result {
            Ok(()) => {
                let n = self.events.len();
                self.stats.timeouts += u64::from(n == 0);
                Ok(n)
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(0),
            Err(e) => Err(e),
        }
    }

    /// The events of the last [`wait`](Self::wait).
    pub fn iter(&self) -> impl Iterator<Item = Ready> + '_ {
        self.events.iter().map(|event| Ready {
            token: event.token(),
            readable: event.is_readable() || event.is_error() || event.is_read_closed(),
            writable: event.is_writable(),
        })
    }

    /// True when `token` is among the events of the last wait.
    pub fn fired(&self, token: impl Into<usize>) -> bool {
        let token = Token(token.into());
        self.iter().any(|r| r.token == token)
    }

    pub fn stats(&self) -> WaitStats {
        self.stats
    }

    #[cfg(all(test, target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
    pub(crate) fn alarm(&self) -> &Alarm {
        self.alarm.as_ref().expect("a waiter for one poll")
    }
}

#[inline]
fn is_transient_send_err(e: &io::Error) -> bool {
    if e.kind() == io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(unix)]
    if e.raw_os_error() == Some(libc::ENOBUFS) {
        return true;
    }
    false
}

/// [`Packet::owner`] of a datagram that belongs to no session slot (a
/// handshake). Such a datagram is best effort: when the kernel refuses it,
/// it is dropped without an error (the peer's retry stands in).
pub const NO_OWNER: usize = usize::MAX;

/// A datagram in the [`Outbox`]. Its bytes lie there, right behind those of
/// the one before it.
#[derive(Clone, Copy)]
pub struct Packet {
    pub len: usize,
    pub dst: SocketAddr,
    pub owner: usize,
    pub id: u32,
    /// The connection id in its header, for [`train_len`]: kept here so that
    /// nobody has to go back to the bytes for it.
    pub conn: [u8; 4],
    pub expires: u64,
}

/// At most one batch per socket. A partial write advances only the prefix.
///
/// The datagrams lie back to back in one block of memory, in the order they
/// leave, from the first to the last: every GSO train is then one piece for
/// the kernel, which otherwise takes a list of pieces, copies that list and
/// works through it (4,000 instructions and 4,600 cycles more for a train of
/// 64 on a Zen 5), and small datagrams share cache lines and pages.
pub struct Outbox {
    bytes: Box<[u8]>,
    packets: Box<[Packet]>,
    /// The packets still queued, and where their bytes are.
    head: usize,
    end: usize,
    start: usize,
    pos: usize,
}

impl Outbox {
    pub fn new() -> Self {
        let empty = Packet {
            len: 0,
            dst: SocketAddr::from(([0; 4], 0)),
            owner: 0,
            id: 0,
            conn: [0; 4],
            expires: 0,
        };
        Self {
            bytes: vec![0; BATCH * MAX_DATAGRAM_LEN].into_boxed_slice(),
            packets: vec![empty; BATCH].into_boxed_slice(),
            head: 0,
            end: 0,
            start: 0,
            pos: 0,
        }
    }

    /// Where the next datagram is written; only while not [`full`](Self::full).
    #[inline]
    pub fn slot(&mut self) -> &mut [u8] {
        // There is room: no packet is longer than this, and there were fewer
        // than `BATCH` since `pos` was last 0.
        &mut self.bytes[self.pos..self.pos + MAX_DATAGRAM_LEN]
    }

    /// Queues the first `len` bytes of [`slot`](Self::slot).
    #[inline]
    pub fn commit(&mut self, len: usize, dst: &SocketAddr, owner: usize, id: u32, expires: u64) {
        let slot = &self.bytes[self.pos..self.pos + MAX_DATAGRAM_LEN];
        self.packets[self.end] = Packet {
            len,
            dst: *dst,
            owner,
            id,
            conn: [slot[4], slot[5], slot[6], slot[7]],
            expires,
        };
        self.pos += len;
        self.end += 1;
    }
    pub fn is_empty(&self) -> bool {
        self.head == self.end
    }
    pub fn full(&self) -> bool {
        self.end == BATCH
    }
    pub fn deadline(&self) -> Option<u64> {
        self.packets[self.head..self.end]
            .iter()
            .map(|p| p.expires)
            .min()
    }

    /// Hands the queued datagrams to `submit`, oldest first, and with them
    /// the memory that holds them, one behind the other.
    ///
    /// `Ok(true)`: everything left. `Ok(false)`: the socket would block and
    /// the rest stays queued. `Err`: the kernel refused at least one
    /// session's message for good (the first such error); those datagrams
    /// are dropped and accounted, and the flush went on with the ones
    /// behind them, so one failing destination never holds back the
    /// others. After an `Err` the queue is empty unless the socket blocked
    /// as well. A refused datagram without a session ([`NO_OWNER`]) is
    /// dropped and accounted the same way but is not an error.
    pub fn flush(
        &mut self,
        now: u64,
        mut submit: impl FnMut(&[Packet], &[u8]) -> Result<usize, SubmitError>,
        mut account: impl FnMut(&Packet, bool),
    ) -> io::Result<bool> {
        let mut refused: Option<io::Error> = None;
        // Retire expired writes anywhere in a blocked batch, keeping FIFO order.
        if self.head < self.end && self.deadline().is_some_and(|t| t <= now) {
            // What stays moves up, so that it is one block again.
            let (mut keep, mut to, mut from) = (self.head, self.start, self.start);
            for i in self.head..self.end {
                let p = self.packets[i];
                if p.expires <= now {
                    account(&p, false);
                } else {
                    if keep != i {
                        self.bytes.copy_within(from..from + p.len, to);
                        self.packets[keep] = p;
                    }
                    keep += 1;
                    to += p.len;
                }
                from += p.len;
            }
            self.end = keep;
            self.pos = to;
        }
        while self.head < self.end {
            let pending = &self.packets[self.head..self.end];
            match submit(pending, &self.bytes[self.start..self.pos]) {
                Ok(0) => return refused.map_or(Ok(false), Err),
                Ok(n) => {
                    for p in &pending[..n] {
                        self.start += p.len;
                        account(p, true);
                    }
                    self.head += n;
                }
                Err(e) if e.error.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if is_transient_send_err(&e.error) => {
                    return refused.map_or(Ok(false), Err);
                }
                Err(e) => {
                    // The refused message may be a whole train: all of it
                    // went to the one destination the kernel turned down.
                    let failed = e.failed.clamp(1, pending.len());
                    let mut owned = false;
                    for p in &pending[..failed] {
                        self.start += p.len;
                        account(p, false);
                        owned |= p.owner != NO_OWNER;
                    }
                    self.head += failed;
                    if owned {
                        refused.get_or_insert(e.error);
                    }
                }
            }
        }
        (self.head, self.end) = (0, 0);
        (self.start, self.pos) = (0, 0);
        refused.map_or(Ok(true), Err)
    }

    pub fn cancel(&mut self, owner: usize) {
        for p in &mut self.packets[self.head..self.end] {
            if p.owner == owner {
                p.expires = 0;
            }
        }
    }
}

/// The socket I/O types have the same auto traits on every target (the
/// Linux ones hold raw pointers and get theirs from the impls above).
const _: fn() = || {
    fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<RecvBatch>();
    send_and_sync::<Sender>();
    send_and_sync::<Outbox>();
    send_and_sync::<Waiter>();
};

#[cfg(test)]
mod tests {
    use super::*;

    fn fail(error: io::Error) -> SubmitError {
        SubmitError { error, failed: 1 }
    }

    /// Queues a datagram whose length and bytes tell which one it is.
    fn put(q: &mut Outbox, id: u32, owner: usize, expires: u64) {
        let len = len_of(id);
        q.slot()[..len].fill(id as u8);
        q.commit(len, &SocketAddr::from(([0; 4], 0)), owner, id, expires);
    }

    fn len_of(id: u32) -> usize {
        100 + 7 * id as usize
    }

    /// `bytes` holds exactly these datagrams of [`put`], one behind the other.
    fn check(packets: &[Packet], bytes: &[u8]) {
        let mut rest = bytes;
        for p in packets {
            let (d, behind) = rest.split_at(p.len);
            assert_eq!(p.len, len_of(p.id));
            assert!(d.iter().all(|&b| b == p.id as u8), "bytes of {}", p.id);
            assert_eq!(p.conn, [p.id as u8; 4]);
            rest = behind;
        }
        assert!(rest.is_empty(), "{} bytes too many", rest.len());
    }

    #[test]
    fn permanent_error_drops_only_the_failed_packet() {
        let mut q = Outbox::new();
        for id in 1..=5 {
            put(&mut q, id, 0, 10);
        }
        // Packets 1 and 3 go to a destination the kernel refuses; the
        // rest are sent in the same flush call.
        let mut outcomes = Vec::new();
        let mut calls = 0;
        let error = q
            .flush(
                1,
                |packets, bytes| {
                    check(packets, bytes);
                    calls += 1;
                    match packets[0].id {
                        1 => Err(fail(io::ErrorKind::InvalidInput.into())),
                        3 => Err(fail(io::ErrorKind::PermissionDenied.into())),
                        _ => Ok(1),
                    }
                },
                |p, sent| outcomes.push((p.id, sent)),
            )
            .unwrap_err();
        // The first refusal is the one reported.
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(calls, 5);
        assert!(q.is_empty());
        assert_eq!(
            outcomes,
            [(1, false), (2, true), (3, false), (4, true), (5, true)]
        );
        // Nothing is left over for a later call.
        assert!(q.flush(2, |_, _| panic!("nothing to send"), |_, _| ()).unwrap());
    }

    /// Handshake datagrams are best effort: a refused one is dropped and
    /// accounted, but only a refused session datagram is an error.
    #[test]
    fn refused_packet_without_a_session_is_not_an_error() {
        let mut q = Outbox::new();
        for id in 1..=4 {
            put(&mut q, id, if id == 3 { 7 } else { NO_OWNER }, 10);
        }
        let mut outcomes = Vec::new();
        // Packets 1 and 2 (no session) are refused: no error.
        let refuse = |upto: u32| {
            move |packets: &[Packet], bytes: &[u8]| {
                check(packets, bytes);
                if packets[0].id <= upto {
                    Err(fail(io::ErrorKind::InvalidInput.into()))
                } else {
                    Ok(1)
                }
            }
        };
        assert!(q.flush(1, refuse(2), |p, sent| outcomes.push((p.id, sent))).unwrap());
        assert_eq!(outcomes, [(1, false), (2, false), (3, true), (4, true)]);
        assert!(q.is_empty());
        // A refused train that carries a session's datagram is reported.
        for id in 1..=2 {
            put(&mut q, id, if id == 2 { 7 } else { NO_OWNER }, 10);
        }
        let error = q
            .flush(
                1,
                |_, _| {
                    Err(SubmitError {
                        error: io::ErrorKind::PermissionDenied.into(),
                        failed: 2,
                    })
                },
                |_, _| (),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(q.is_empty());
    }

    #[test]
    fn refusal_then_blocked_socket_keeps_the_rest_queued() {
        let mut q = Outbox::new();
        for id in 1..=3 {
            put(&mut q, id, 0, 10);
        }
        let mut outcomes = Vec::new();
        let error = q
            .flush(
                1,
                |packets, _| match packets[0].id {
                    1 => Err(fail(io::ErrorKind::PermissionDenied.into())),
                    _ => Err(fail(io::ErrorKind::WouldBlock.into())),
                },
                |p, sent| outcomes.push((p.id, sent)),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(!q.is_empty());
        assert_eq!(q.deadline(), Some(10));
        assert!(q
            .flush(
                2,
                |packets, bytes| {
                    check(packets, bytes);
                    Ok(packets.len())
                },
                |p, sent| outcomes.push((p.id, sent))
            )
            .unwrap());
        assert_eq!(outcomes, [(1, false), (2, true), (3, true)]);
    }

    #[test]
    fn partial_send_retries_suffix_and_expires_individually() {
        let mut q = Outbox::new();
        for id in 0..4 {
            put(&mut q, id, 0, if id == 2 { 5 } else { 10 });
        }
        let mut outcomes = Vec::new();
        assert!(!q
            .flush(
                1,
                |p, _| if p[0].id == 0 {
                    Ok(1)
                } else {
                    Err(fail(io::ErrorKind::WouldBlock.into()))
                },
                |p, s| outcomes.push((p.id, s))
            )
            .unwrap());
        assert_eq!(q.deadline(), Some(5));
        assert!(q
            .flush(
                5,
                |p, bytes| {
                    check(p, bytes);
                    assert_eq!((p[0].id, p[1].id), (1, 3));
                    Ok(2)
                },
                |p, s| outcomes.push((p.id, s))
            )
            .unwrap());
        assert_eq!(outcomes, [(0, true), (2, false), (1, true), (3, true)]);
        assert!(q.deadline().is_none());
    }

    /// Whatever the socket does, what is queued stays one block of memory in
    /// the order it came, and every datagram is accounted for once: against a
    /// plain list, with blocked, partial and refused sends, expiries anywhere
    /// in the queue, cancelled owners and datagrams of every length.
    #[test]
    fn the_queue_stays_in_one_piece_whatever_happens() {
        struct Want {
            id: u32,
            owner: usize,
            expires: u64,
            bytes: Vec<u8>,
        }
        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        let mut below = move |n: usize| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng >> 16) as usize % n
        };
        let to = SocketAddr::from(([10, 0, 0, 1], 9));
        let mut q = Outbox::new();
        let mut want: Vec<Want> = Vec::new();
        let (mut id, mut gaps, mut fulls) = (0, 0, 0);
        for now in 0..20_000 {
            for _ in 0..below(2 * BATCH) {
                if q.full() {
                    fulls += 1;
                    break;
                }
                let len = match below(4) {
                    0 => MAX_DATAGRAM_LEN,
                    _ => 8 + below(MAX_DATAGRAM_LEN - 7),
                };
                let bytes: Vec<u8> = (0..len).map(|i| (id as usize * 31 + i) as u8).collect();
                let (owner, expires) = (below(5), now + 1 + below(6) as u64);
                q.slot()[..len].copy_from_slice(&bytes);
                q.commit(len, &to, owner, id, expires);
                want.push(Want { id, owner, expires, bytes });
                id += 1;
            }
            if below(20) == 0 {
                let owner = below(5);
                q.cancel(owner);
                want.iter_mut().filter(|w| w.owner == owner).for_each(|w| w.expires = 0);
            }
            assert_eq!(q.deadline(), want.iter().map(|w| w.expires).min());
            // What has expired goes first, from wherever it is.
            let late = |w: &Want| w.expires <= now;
            let first_late = want.iter().position(late);
            gaps += u32::from(first_late.is_some_and(|i| want[i..].iter().any(|w| !late(w))));
            let mut accounts: Vec<(u32, bool)> =
                want.iter().filter(|w| late(w)).map(|w| (w.id, false)).collect();
            want.retain(|w| !late(w));
            let mut told = Vec::new();
            let mut done = 0;
            let result = q.flush(
                now,
                |packets, bytes| {
                    let left = &want[done..];
                    assert!(packets.iter().map(|p| p.id).eq(left.iter().map(|w| w.id)));
                    assert!(packets.iter().map(|p| p.len).eq(left.iter().map(|w| w.bytes.len())));
                    assert!(packets.iter().all(|p| p.dst == to));
                    assert!(packets.iter().zip(left).all(|(p, w)| p.conn == w.bytes[4..8]));
                    assert!(left.iter().flat_map(|w| &w.bytes).eq(bytes));
                    let n = 1 + below(left.len());
                    let (sent, answer) = match below(6) {
                        0 => return Err(fail(io::ErrorKind::WouldBlock.into())),
                        1 => return Ok(0),
                        2 => {
                            let error = io::ErrorKind::PermissionDenied.into();
                            (false, Err(SubmitError { error, failed: n }))
                        }
                        _ => (true, Ok(n)),
                    };
                    accounts.extend(left[..n].iter().map(|w| (w.id, sent)));
                    done += n;
                    answer
                },
                |p, sent| told.push((p.id, sent)),
            );
            want.drain(..done);
            assert_eq!(told, accounts);
            assert_eq!(q.is_empty(), want.is_empty());
            assert_eq!(result.is_err(), accounts.iter().any(|a| !a.1) && done != 0 && {
                // (Expired ones are no error.)
                accounts[accounts.len() - done..].iter().any(|a| !a.1)
            });
        }
        assert!(gaps > 100 && fulls > 100, "{gaps} {fulls}");
    }

    #[cfg(unix)]
    #[test]
    fn transient_enobufs_does_not_drop_packet() {
        let mut q = Outbox::new();
        put(&mut q, 7, 0, 100);
        let mut outcomes = Vec::new();
        let flushed = q
            .flush(
                10,
                |_, _| Err(fail(io::Error::from_raw_os_error(libc::ENOBUFS))),
                |p, ok| outcomes.push((p.id, ok)),
            )
            .expect("ENOBUFS must be treated as transient backpressure");
        assert!(!flushed);
        assert!(outcomes.is_empty());
        assert!(!q.is_empty());
        assert!(q
            .flush(20, |_, _| Ok(1), |p, ok| outcomes.push((p.id, ok)))
            .unwrap());
        assert_eq!(outcomes, [(7, true)]);
    }

    /// A datagram with its bytes, as the tests below make and compare them.
    #[derive(Clone)]
    struct Dgram {
        bytes: [u8; MAX_DATAGRAM_LEN],
        len: usize,
        dst: SocketAddr,
    }

    /// `q` as an [`Outbox`] holds it.
    fn laid_out(q: &[Dgram]) -> (Vec<Packet>, Vec<u8>) {
        let mut bytes = Vec::new();
        let packets = q.iter().map(|d| {
            bytes.extend(&d.bytes[..d.len]);
            Packet {
                len: d.len,
                dst: d.dst,
                owner: 0,
                id: 0,
                conn: d.bytes[4..8].try_into().unwrap(),
                expires: u64::MAX,
            }
        });
        (packets.collect(), bytes)
    }

    /// Datagrams of the train at the head of `q`.
    fn train_of(q: &[Dgram]) -> usize {
        train_within(q, GSO_MAX_BYTES)
    }

    /// The same for trains of at most `most` bytes.
    fn train_within(q: &[Dgram], most: usize) -> usize {
        let (n, bytes) = train_len(&laid_out(q).0, most);
        assert_eq!(bytes, q[..n].iter().map(|d| d.len).sum::<usize>());
        n
    }

    fn pkt(dst: SocketAddr, len: usize, tag: u8) -> Dgram {
        let mut p = Dgram {
            bytes: [0; MAX_DATAGRAM_LEN],
            len,
            dst,
        };
        for (i, b) in p.bytes[..len].iter_mut().enumerate() {
            *b = tag.wrapping_add(i as u8);
        }
        // One connection id for all, where a real header carries it.
        p.bytes[4..8].copy_from_slice(&1u32.to_be_bytes());
        p
    }

    #[test]
    fn train_groups_equal_sizes_with_optional_short_tail() {
        let a: SocketAddr = "127.0.0.1:1000".parse().unwrap();
        let b: SocketAddr = "127.0.0.1:1001".parse().unwrap();
        let mk = |spec: &[(SocketAddr, usize)]| -> Vec<Dgram> {
            spec.iter().map(|&(d, l)| pkt(d, l, 0)).collect()
        };
        // Equal sizes, then a shorter tail closes the train.
        let q = mk(&[(a, 1200), (a, 1200), (a, 1200), (a, 700), (a, 700)]);
        assert_eq!(train_of(&q), 4);
        assert_eq!(train_of(&q[3..]), 2);
        // A longer packet can never join.
        assert_eq!(train_of(&mk(&[(a, 700), (a, 1200)])), 1);
        // Another destination ends the run.
        assert_eq!(train_of(&mk(&[(a, 900), (a, 900), (b, 900)])), 2);
        // A single packet is a train of one.
        assert_eq!(train_of(&mk(&[(a, 900)])), 1);
        // Another connection id (bytes 4..8) ends the run too.
        let mut two = mk(&[(a, 900); 6]);
        for p in &mut two[4..] {
            p.bytes[4..8].copy_from_slice(&7u32.to_be_bytes());
        }
        assert_eq!(train_of(&two), 4);
        assert_eq!(train_of(&two[4..]), 2);
        // Connection id 0 (a ClientHello): never part of a train, as the
        // first datagram or as a later one.
        let mut hellos = mk(&[(a, 1200); 5]);
        for p in &mut hellos[..3] {
            p.bytes[4..8].fill(0);
        }
        assert_eq!(train_of(&hellos), 1);
        assert_eq!(train_of(&hellos[2..]), 1);
        assert_eq!(train_of(&hellos[3..]), 2);
        let mut mixed = mk(&[(a, 1200); 3]);
        mixed[2].bytes[4..8].fill(0);
        assert_eq!(train_of(&mixed), 2);
        // Segment limit.
        let many = mk(&[(a, 100); 80]);
        assert_eq!(train_of(&many), GSO_MAX_SEGMENTS);
        // Byte limit: only whole datagrams within 65,507 bytes.
        let big = mk(&[(a, MAX_DATAGRAM_LEN); 64]);
        let n = train_of(&big);
        assert_eq!(n, GSO_MAX_BYTES / MAX_DATAGRAM_LEN);
        assert!(n * MAX_DATAGRAM_LEN <= GSO_MAX_BYTES);
        // The short tail must respect the byte limit too.
        let mut edge = mk(&[(a, 1489); 43]);
        edge.push(pkt(a, 1480, 0));
        edge.push(pkt(a, 1480, 0));
        assert_eq!(train_of(&edge), 44);
        assert!(43 * 1489 + 1480 <= GSO_MAX_BYTES);
        let mut over = mk(&[(a, 1500); 43]);
        over.push(pkt(a, 1008, 0));
        assert_eq!(train_of(&over), 43);
        assert!(43 * 1500 + 1008 > GSO_MAX_BYTES);
        // A limit of the caller's: to the byte, and a datagram that is longer
        // than it goes alone.
        assert_eq!(train_within(&many, 1_000), 10);
        assert_eq!(train_within(&many, 999), 9);
        assert_eq!(train_within(&many, 99), 1);
        assert_eq!(train_within(&edge[42..], 1489 + 1480), 2);
        assert_eq!(train_within(&edge[42..], 1489 + 1479), 1);
        assert_eq!([0, 1, 18_000, u32::MAX].map(longest_train), [GSO_MAX_BYTES, 1, 18_000, GSO_MAX_BYTES]);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn bound(addr: SocketAddr) -> UdpSocket {
        let s = UdpSocket::bind(addr).unwrap();
        s.set_nonblocking(true).unwrap();
        s
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod linux_gso {
        use super::super::refusals::{GSO_RETRY_US, PLACES};
        use super::*;
        use std::time::Duration;

        fn sink() -> (UdpSocket, SocketAddr) {
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            let a = s.local_addr().unwrap();
            (s, a)
        }

        fn sender(gso: bool) -> (UdpSocket, Box<Sender>) {
            let sock = bound("127.0.0.1:0".parse().unwrap());
            let mut tx = Box::new(Sender::new());
            assert!(Sender::probe_gso(&sock), "kernel lacks UDP_SEGMENT");
            tx.set_gso(gso);
            (sock, tx)
        }

        /// Reads `want.len()` datagrams and checks each one's exact bytes.
        fn expect(rx: &UdpSocket, want: &[&Dgram]) {
            let mut buf = [0u8; 65_536];
            for (k, p) in want.iter().enumerate() {
                let n = rx.recv(&mut buf).unwrap_or_else(|e| panic!("datagram {k}: {e}"));
                assert_eq!(n, p.len, "datagram {k} length");
                assert_eq!(&buf[..n], &p.bytes[..p.len], "datagram {k} bytes");
            }
            rx.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
            assert!(rx.recv(&mut buf).is_err(), "unexpected extra datagram");
            rx.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        }

        fn submit(
            tx: &mut Sender,
            sock: &UdpSocket,
            q: &[Dgram],
            now: u64,
        ) -> Result<usize, SubmitError> {
            let (packets, bytes) = laid_out(q);
            tx.submit(sock, &packets, &bytes, now)
        }

        fn send_all(tx: &mut Sender, sock: &UdpSocket, q: &[Dgram]) {
            let mut off = 0;
            while off < q.len() {
                off += submit(tx, sock, &q[off..], 0).expect("send");
            }
        }

        #[test]
        fn trains_do_not_mix_connection_ids() {
            let (rx, a) = sink();
            let (sock, mut tx) = sender(true);
            let mut q: Vec<Dgram> = (0..9).map(|i| pkt(a, 1000, i)).collect();
            for (i, p) in q.iter_mut().enumerate() {
                p.bytes[4..8].copy_from_slice(&(10 + i as u32 / 3).to_be_bytes());
            }
            assert_eq!(submit(&mut tx, &sock, &q, 0).unwrap(), q.len());
            assert_eq!(tx.last_plan, [3, 3, 3]);
            expect(&rx, &q.iter().collect::<Vec<_>>());
        }

        /// ClientHellos of several sessions (connection id 0, same size,
        /// same destination) leave as one message each, in one syscall.
        #[test]
        fn hellos_never_share_a_train() {
            let (rx, a) = sink();
            let (sock, mut tx) = sender(true);
            let mut q: Vec<Dgram> = (0..6).map(|i| pkt(a, 1200, i)).collect();
            for p in &mut q[..4] {
                p.bytes[4..8].fill(0);
            }
            assert_eq!(submit(&mut tx, &sock, &q, 0).unwrap(), q.len());
            assert_eq!(tx.last_plan, [1, 1, 1, 1, 2]);
            assert_eq!(tx.stats.syscalls, 1);
            expect(&rx, &q.iter().collect::<Vec<_>>());
        }

        #[test]
        fn trains_keep_datagram_boundaries_and_order() {
            let (rx_a, a) = sink();
            let (rx_b, b) = sink();
            let (sock, mut tx) = sender(true);
            let q = vec![
                pkt(a, 1200, 1),
                pkt(a, 1200, 2),
                pkt(a, 1200, 3),
                pkt(a, 1200, 4),
                pkt(a, 700, 5),
                pkt(b, 300, 6),
                pkt(a, 900, 7),
                pkt(a, 900, 8),
                pkt(a, 1000, 9),
                pkt(b, 64, 10),
                pkt(b, 64, 11),
            ];
            assert_eq!(submit(&mut tx, &sock, &q, 0).unwrap(), q.len());
            assert_eq!(tx.last_plan, [5, 1, 2, 1, 2]);
            assert_eq!(tx.stats.syscalls, 1);
            assert_eq!(tx.stats.packets, 11);
            assert_eq!(tx.stats.gso_trains, 3);
            assert_eq!(tx.stats.gso_segments, 9);
            expect(&rx_a, &[&q[0], &q[1], &q[2], &q[3], &q[4], &q[6], &q[7], &q[8]]);
            expect(&rx_b, &[&q[5], &q[9], &q[10]]);
        }

        #[test]
        fn trains_respect_segment_and_byte_limits() {
            let (rx, a) = sink();
            let (sock, mut tx) = sender(true);
            // 64 small datagrams: exactly the kernel's segment limit.
            let small: Vec<Dgram> = (0..BATCH).map(|i| pkt(a, 100, i as u8)).collect();
            assert_eq!(submit(&mut tx, &sock, &small, 0).unwrap(), BATCH);
            assert_eq!(tx.last_plan, [64]);
            expect(&rx, &small.iter().collect::<Vec<_>>());
            // 64 full-size datagrams: the 65,507-byte limit splits them.
            let big: Vec<Dgram> = (0..BATCH)
                .map(|i| pkt(a, MAX_DATAGRAM_LEN, i as u8))
                .collect();
            let fit = GSO_MAX_BYTES / MAX_DATAGRAM_LEN;
            assert!(fit < BATCH);
            send_all(&mut tx, &sock, &big);
            assert_eq!(tx.last_plan, [fit as u8, (BATCH - fit) as u8]);
            expect(&rx, &big.iter().collect::<Vec<_>>());
            assert_eq!(tx.stats.gso_rejects, 0);
        }

        #[test]
        fn gso_off_sends_one_message_per_datagram() {
            let (rx, a) = sink();
            let (sock, mut tx) = sender(false);
            let q: Vec<Dgram> = (0..5).map(|i| pkt(a, 800, i)).collect();
            assert_eq!(submit(&mut tx, &sock, &q, 0).unwrap(), 5);
            assert_eq!(tx.last_plan, [1, 1, 1, 1, 1]);
            assert_eq!(tx.stats.gso_trains, 0);
            expect(&rx, &q.iter().collect::<Vec<_>>());
        }

        /// `SO_NO_CHECK` makes the kernel refuse `UDP_SEGMENT` with a real
        /// EINVAL while plain datagrams still go out, as they do where a
        /// route takes no trains.
        fn no_checksum(sock: &UdpSocket) {
            set_no_check(sock, 1);
        }

        /// Undoes [`no_checksum`].
        fn checksum(sock: &UdpSocket) {
            set_no_check(sock, 0);
        }

        fn set_no_check(sock: &UdpSocket, value: libc::c_int) {
            use std::os::fd::AsRawFd;
            // SAFETY: plain setsockopt with a live int.
            let rc = unsafe {
                libc::setsockopt(
                    sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NO_CHECK,
                    std::ptr::from_ref(&value).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            assert_eq!(rc, 0);
        }

        /// A sink on its own loopback host address (refusals are
        /// remembered per host).
        fn sink_on(host: usize) -> (UdpSocket, SocketAddr) {
            let s = UdpSocket::bind(format!("127.0.1.{host}:0")).unwrap();
            s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            let a = s.local_addr().unwrap();
            (s, a)
        }

        /// However many hosts refuse trains, that is their affair alone.
        #[test]
        fn a_rejected_train_is_resent_singly_and_costs_that_host_only() {
            let (sock, mut tx) = sender(true);
            no_checksum(&sock);
            let sinks: Vec<_> = (1..=20).map(sink_on).collect();
            for (k, (rx, a)) in sinks.iter().enumerate() {
                let q: Vec<Dgram> = (0..4).map(|i| pkt(*a, 600, (k * 4 + i) as u8)).collect();
                // First send to this host: the train is refused, the same
                // call resends all four datagrams singly.
                assert_eq!(submit(&mut tx, &sock, &q, 0).unwrap(), 4, "destination {k}");
                assert_eq!(tx.last_plan, [1, 1, 1, 1]);
                expect(rx, &q.iter().collect::<Vec<_>>());
                assert_eq!(tx.stats.gso_rejects, k as u64 + 1);
                // Second send: no train is even attempted, to this port or
                // another one on the same host.
                let before = tx.stats.syscalls;
                assert_eq!(submit(&mut tx, &sock, &q, 0).unwrap(), 4);
                assert_eq!(tx.stats.syscalls, before + 1);
                assert_eq!(tx.stats.gso_rejects, k as u64 + 1);
                expect(rx, &q.iter().collect::<Vec<_>>());
                let other = UdpSocket::bind((a.ip(), 0)).unwrap();
                other.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                let q2: Vec<Dgram> = (0..3)
                    .map(|i| pkt(other.local_addr().unwrap(), 600, i))
                    .collect();
                assert_eq!(submit(&mut tx, &sock, &q2, 0).unwrap(), 3);
                assert_eq!(tx.stats.syscalls, before + 2);
                expect(&other, &q2.iter().collect::<Vec<_>>());
            }
            assert!(tx.gso());
            assert_eq!(tx.stats.gso_trains, 0);
            // Next to them, in one call, a host that takes trains.
            checksum(&sock);
            let (rx, a) = sink_on(100);
            let mut q: Vec<Dgram> = (0..3).map(|i| pkt(sinks[0].1, 600, i)).collect();
            q.extend((3..8).map(|i| pkt(a, 600, i)));
            q.extend((8..10).map(|i| pkt(sinks[19].1, 600, i)));
            let before = tx.stats.syscalls;
            assert_eq!(submit(&mut tx, &sock, &q, 0).unwrap(), 10);
            assert_eq!(tx.last_plan, [1, 1, 1, 5, 1, 1]);
            assert_eq!(tx.stats.syscalls, before + 1);
            expect(&rx, &q[3..8].iter().collect::<Vec<_>>());
        }

        /// A host is tried again after `GSO_RETRY_US`.
        #[test]
        fn a_refusal_lapses_and_trains_are_tried_again() {
            let (sock, mut tx) = sender(true);
            no_checksum(&sock);
            let (rx, a) = sink_on(1);
            let q: Vec<Dgram> = (0..4).map(|i| pkt(a, 600, i)).collect();
            let t0 = 1_000;
            assert_eq!(submit(&mut tx, &sock, &q, t0).unwrap(), 4);
            assert_eq!((tx.stats.gso_rejects, tx.stats.syscalls), (1, 2));
            // Remembered: one syscall, no train attempted.
            assert_eq!(submit(&mut tx, &sock, &q, t0 + GSO_RETRY_US - 1).unwrap(), 4);
            assert_eq!((tx.stats.gso_rejects, tx.stats.syscalls), (1, 3));
            // Lapsed: the train is tried (and refused) again.
            assert_eq!(submit(&mut tx, &sock, &q, t0 + GSO_RETRY_US).unwrap(), 4);
            assert_eq!((tx.stats.gso_rejects, tx.stats.syscalls), (2, 5));
            expect(&rx, &q.iter().chain(&q).chain(&q).collect::<Vec<_>>());
            // The path is fine by the next time.
            checksum(&sock);
            assert_eq!(submit(&mut tx, &sock, &q, t0 + 2 * GSO_RETRY_US).unwrap(), 4);
            assert_eq!((tx.stats.gso_rejects, tx.stats.syscalls), (2, 6));
            assert_eq!((tx.last_plan.as_slice(), tx.stats.gso_trains), (&[4u8][..], 1));
            expect(&rx, &q.iter().collect::<Vec<_>>());
        }

        /// A machine that cannot segment for anybody (`EIO`, which no ICMP
        /// message leads to) stops trying after a second with more viewers
        /// than it can remember, and tries again after `GSO_RETRY_US`. With
        /// any other error it never stops.
        #[test]
        fn trains_go_off_for_all_only_when_the_machine_cannot_send_them() {
            // (One socket is all these hosts; nobody looks at what arrives.)
            let everywhere = UdpSocket::bind("0.0.0.0:0").unwrap();
            let port = everywhere.local_addr().unwrap().port();
            let host = |k: usize| SocketAddr::from(([127, 1, (k >> 8) as u8, k as u8], port));
            for (errno, stops) in [
                (libc::EIO, true),
                (libc::EMSGSIZE, false),
                (libc::EINVAL, false),
                (libc::EOPNOTSUPP, false),
            ] {
                let (sock, mut tx) = sender(true);
                let refused = |tx: &mut Sender, k: usize, now: u64| {
                    tx.train_errors = vec![errno];
                    let q: Vec<Dgram> = (0..2).map(|i| pkt(host(k), 600, i)).collect();
                    assert_eq!(submit(tx, &sock, &q, now).unwrap(), 2);
                    assert_eq!(tx.last_plan, [1, 1]);
                    tx.gso()
                };
                for k in 0..2 * PLACES {
                    assert!(refused(&mut tx, k, 1_000), "error {errno}, host {k}");
                }
                let now = 1_001_000;
                assert_eq!(refused(&mut tx, 2 * PLACES, now), !stops, "error {errno}");
                let (_, a) = sink_on(200);
                let q: Vec<Dgram> = (0..4).map(|i| pkt(a, 600, i)).collect();
                tx.train_errors.clear();
                assert_eq!(submit(&mut tx, &sock, &q, now + 1).unwrap(), 4);
                assert_eq!(tx.last_plan.len(), if stops { 4 } else { 1 });
                assert_eq!(submit(&mut tx, &sock, &q, now + GSO_RETRY_US).unwrap(), 4);
                assert_eq!(tx.last_plan, [4], "error {errno}");
                assert!(tx.gso());
            }
        }

        /// The busy-poll option sets `SO_BUSY_POLL` and nothing else.
        #[test]
        fn busy_poll_option_leaves_interrupt_deferral_alone() {
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            let prefer =
                || udp::option(&sock, libc::SOL_SOCKET, libc::lab::SO_PREFER_BUSY_POLL).ok();
            let before = prefer();
            if crate::batch::set_busy_poll(&sock, 50).is_err() {
                println!("skipped: SO_BUSY_POLL not permitted here");
                return;
            }
            assert_eq!(crate::batch::busy_poll(&sock), 50);
            assert_eq!(prefer(), before);
            assert!(before.is_none_or(|v| v == 0));
        }

        #[test]
        fn failing_destination_is_not_a_gso_rejection() {
            let (sock, mut tx) = sender(true);
            // Port 0 is not a valid destination: EINVAL for the train and
            // for a single datagram alike. Such hosts are not counted
            // among those that refuse trains.
            for k in 1..=10 {
                let bad: SocketAddr = format!("127.0.2.{k}:0").parse().unwrap();
                let mut q: Vec<Dgram> = (0..3).map(|i| pkt(bad, 500, i)).collect();
                q.push(pkt(bad, 200, 9));
                let before = tx.stats.syscalls;
                let e = submit(&mut tx, &sock, &q, 0).unwrap_err();
                assert_eq!(e.error.raw_os_error(), Some(libc::EINVAL));
                // The train, then one plain datagram: two calls, and the
                // error covers the datagrams of the first one's size.
                assert_eq!(tx.stats.syscalls, before + 2);
                assert_eq!(e.failed, 3);
                // The shorter last one is tried on its own.
                let e = submit(&mut tx, &sock, &q[3..], 0).unwrap_err();
                assert_eq!(e.failed, 1);
                assert_eq!(tx.stats.gso_rejects, 0);
                assert!(tx.gso());
            }
            assert_eq!(tx.stats.packets, 0);
            // A healthy destination on a host that failed before: a train.
            let rx = UdpSocket::bind("127.0.2.1:0").unwrap();
            rx.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            let q: Vec<Dgram> = (0..5).map(|i| pkt(rx.local_addr().unwrap(), 700, i)).collect();
            assert_eq!(submit(&mut tx, &sock, &q, 0).unwrap(), 5);
            assert_eq!(tx.last_plan, [5]);
            assert_eq!(tx.stats.gso_trains, 1);
            expect(&rx, &q.iter().collect::<Vec<_>>());
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod linux_gro {
        use super::super::linux::SLOT_BYTES;
        use super::*;
        use std::os::fd::AsRawFd;

        type Datagram = (SocketAddr, Vec<u8>);

        /// For what must come, however long the machine takes over it: a busy
        /// one keeps a thread waiting for seconds. Only a fault gets there.
        const PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);

        fn socket(ip: &str) -> (UdpSocket, SocketAddr) {
            let s = bound(format!("{ip}:0").parse().unwrap());
            force_buffer_sizes(&s, 16 << 20, true);
            let a = s.local_addr().unwrap();
            (s, a)
        }

        /// A loopback address of this process's own, for tests that give up a
        /// port and need it to stay free: another run of them beside this one
        /// is given such a port now and then.
        fn own_ip() -> String {
            let [_, a, b, c] = std::process::id().to_be_bytes();
            std::net::Ipv4Addr::new(127, 192 | a, b, c).to_string()
        }

        fn gro_socket(ip: &str) -> (UdpSocket, SocketAddr, Box<RecvBatch>) {
            let (s, a) = socket(ip);
            let mut rx = Box::new(RecvBatch::new());
            assert!(rx.enable_gro(&s), "kernel lacks UDP_GRO");
            assert!(rx.gro());
            (s, a, rx)
        }

        fn opt(s: &UdpSocket, level: libc::c_int, name: libc::c_int, value: libc::c_int) {
            // SAFETY: plain setsockopt with a live int.
            let rc = unsafe {
                libc::setsockopt(s.as_raw_fd(), level, name, (&raw const value).cast(), 4)
            };
            assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        }

        /// Sends `count` datagrams of `seg` bytes, the last one of `last`,
        /// as one GSO train (or as a plain datagram when there is one), and
        /// returns them.
        fn train(from: &UdpSocket, to: SocketAddr, count: usize, seg: usize, last: usize, tag: u8) -> Vec<Datagram> {
            let len = (count - 1) * seg + last;
            let bytes: Vec<u8> = (0..len).map(|i| tag.wrapping_add((i % 251) as u8)).collect();
            opt(from, libc::SOL_UDP, libc::UDP_SEGMENT, if count > 1 { seg as i32 } else { 0 });
            assert_eq!(from.send_to(&bytes, to).unwrap(), len);
            opt(from, libc::SOL_UDP, libc::UDP_SEGMENT, 0);
            let a = from.local_addr().unwrap();
            if len == 0 {
                return vec![(a, bytes)];
            }
            bytes.chunks(seg).map(|d| (a, d.to_vec())).collect()
        }

        /// Reads until `n` datagrams arrived (delivery on loopback may lag
        /// behind the send) and the queue is empty.
        fn read(rx: &mut RecvBatch, s: &UdpSocket, n: usize) -> Vec<Datagram> {
            let mut got = Vec::new();
            let t0 = std::time::Instant::now();
            while got.len() < n || !rx.drained() {
                assert!(t0.elapsed() < PATIENCE, "{} of {n} datagrams", got.len());
                let k = rx.fill(s).unwrap();
                assert!(k <= BATCH);
                let ids: Vec<_> = (0..k).map(|i| rx.conn_id(i).unwrap()).collect();
                assert_eq!(rx.conn_id(k), None);
                for (i, &ahead) in ids.iter().enumerate() {
                    let (from, d) = rx.item_mut(i).unwrap();
                    let id = d.get(4..8).map_or(0, |b| u32::from_be_bytes(b.try_into().unwrap()));
                    assert_eq!(ahead, id, "datagram {i} of {} bytes", d.len());
                    got.push((from, d.to_vec()));
                    // The slice is the caller's: writing it over must not
                    // show in any other datagram.
                    d.fill(0xEE);
                }
                assert!(rx.item_mut(k).is_none());
            }
            got
        }

        /// `UDP_GRO` as the kernel has it.
        fn option(s: &UdpSocket) -> bool {
            let mut value: libc::c_int = 0;
            let mut len = 4;
            // SAFETY: a live `c_int` and a length that is its size.
            let rc = unsafe {
                libc::getsockopt(
                    s.as_raw_fd(),
                    libc::SOL_UDP,
                    104,
                    (&raw mut value).cast(),
                    &raw mut len,
                )
            };
            assert_eq!(rc, 0);
            value != 0
        }

        /// Waits until GRO, on its way, is in force.
        fn in_force(s: &UdpSocket, rx: &mut RecvBatch) {
            let t0 = std::time::Instant::now();
            while !option(s) {
                assert!(t0.elapsed() < PATIENCE);
                rx.advance(s);
                std::thread::yield_now();
            }
            assert!(rx.gro());
        }

        /// Repeats `turn`, which sends a row of 40 datagrams and reads it, on
        /// a batch that watches, until GRO is on. Returns how often.
        ///
        /// The verdict is a matter of calls alone, so its place is fixed. Then
        /// another thread makes room for trains, when the machine lets it:
        /// till then rows keep coming, and `turn` sees that none is lost.
        fn turns_until_on(rx: &mut RecvBatch, mut turn: impl FnMut(&mut RecvBatch)) -> usize {
            let t0 = std::time::Instant::now();
            let (mut turns, mut whole) = (0, 0);
            while !rx.gro() {
                let calls = rx.stats.syscalls;
                turn(rx);
                turns += 1;
                if rx.watching() {
                    // Two looks 31 calls apart are enough. (A row that came
                    // in pieces shows less: begin again.)
                    whole = if rx.stats.syscalls - calls == 1 { whole + 1 } else { 0 };
                    assert!(whole <= 2 * 31, "no verdict after {turns} rows");
                }
                assert!(t0.elapsed() < PATIENCE, "{turns} rows, watching: {}", rx.watching());
            }
            assert!(!rx.watching());
            turns
        }

        /// Runs `switch`, which returns how many turns it took to turn GRO on,
        /// until that was under 200, as it is at once unless the machine is
        /// busy: 200 turns take 10 ms, and the other thread 0.1. If it never
        /// is, that thread is slow or called late, whatever the machine does.
        fn soon_enough(mut switch: impl FnMut() -> usize) {
            let t0 = std::time::Instant::now();
            loop {
                let turns = switch();
                if turns < 200 {
                    return;
                }
                assert!(t0.elapsed() < PATIENCE, "never on within 200 turns, now {turns}");
            }
        }

        /// Blocks until something is queued, so that what was sent before
        /// (by this thread) can be read in one call.
        fn settle(s: &UdpSocket, bytes: usize) {
            let t0 = std::time::Instant::now();
            loop {
                let mut mem = [0u32; 9];
                let mut len = std::mem::size_of_val(&mem) as libc::socklen_t;
                // SAFETY: `mem` and `len` are live and `len` is its size.
                let rc = unsafe {
                    libc::getsockopt(
                        s.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_MEMINFO,
                        mem.as_mut_ptr().cast(),
                        &raw mut len,
                    )
                };
                assert_eq!(rc, 0);
                // SK_MEMINFO_RMEM_ALLOC: more than the payload, always.
                if mem[0] as usize >= bytes {
                    return;
                }
                assert!(t0.elapsed() < PATIENCE);
                std::thread::yield_now();
            }
        }

        /// `assert_eq!` that names the first difference only.
        #[track_caller]
        fn check(got: Vec<Datagram>, want: Vec<Datagram>) {
            assert_eq!(got.len(), want.len());
            for (i, (g, w)) in got.iter().zip(&want).enumerate() {
                assert_eq!((g.0, g.1.len()), (w.0, w.1.len()), "datagram {i}");
                assert!(g.1 == w.1, "datagram {i}: other bytes");
            }
        }

        fn bytes(want: &[Datagram]) -> usize {
            want.iter().map(|d| d.1.len()).sum()
        }

        #[test]
        fn trains_and_single_datagrams_come_out_as_sent() {
            for ip in ["127.0.0.1", "[::1]"] {
                let (s, a, mut rx) = gro_socket(ip);
                let peers: Vec<_> = (0..4).map(|_| socket(ip).0).collect();
                let mut want = Vec::new();
                // A full-size train, singles of other senders around it, a
                // short last segment, small trains, the largest datagram.
                want.extend(train(&peers[0], a, 20, 1200, 1200, 1));
                want.extend(train(&peers[1], a, 1, 60, 60, 2));
                want.extend(train(&peers[2], a, 9, 1400, 33, 3));
                want.extend(train(&peers[1], a, 1, MAX_DATAGRAM_LEN, MAX_DATAGRAM_LEN, 4));
                want.extend(train(&peers[3], a, 8, 61, 61, 5));
                want.extend(train(&peers[3], a, 2, 61, 1, 6));
                want.extend(train(&peers[0], a, 1, 900, 900, 7));
                settle(&s, bytes(&want));
                assert_eq!(want.len(), 42);
                assert_eq!(rx.fill(&s).unwrap(), want.len());
                assert!(rx.drained());
                for (i, (from, d)) in want.iter().enumerate() {
                    let (f, got) = rx.item_mut(i).unwrap();
                    assert_eq!((f, &*got), (*from, &d[..]), "datagram {i}");
                    got.fill(0xEE);
                }
                assert!(rx.item_mut(want.len()).is_none());
                assert_eq!(rx.stats.syscalls, 1);
                assert_eq!(rx.stats.packets, 42);
                assert_eq!((rx.stats.gro_trains, rx.stats.gro_segments), (4, 39));
                // The headers are as good as new: the same again.
                for round in 0..3 {
                    let mut want = train(&peers[2], a, 30, 1000, 999, round);
                    want.extend(train(&peers[1], a, 1, 48, 48, round));
                    check(read(&mut rx, &s, want.len()), want);
                }
                assert_eq!(rx.stats.unsplit, 0);
            }
        }

        /// A train holds more than a batch: the batch stays at 64, the rest
        /// comes with the next calls, without a system call.
        #[test]
        fn a_batch_never_exceeds_its_limit_and_nothing_is_lost() {
            let (s, a, mut rx) = gro_socket("127.0.0.1");
            let (p, _) = socket("127.0.0.1");
            let (q, _) = socket("127.0.0.1");
            let mut want = Vec::new();
            for tag in 0..5 {
                want.extend(train(&p, a, 37, 1200, 700, tag));
                want.extend(train(&q, a, 1, 100, 100, tag));
            }
            settle(&s, bytes(&want));
            let mut got = Vec::new();
            let mut sizes = Vec::new();
            loop {
                let n = rx.fill(&s).unwrap();
                sizes.push(n);
                for i in 0..n {
                    let (from, d) = rx.item_mut(i).unwrap();
                    got.push((from, d.to_vec()));
                }
                if rx.drained() {
                    break;
                }
            }
            assert_eq!(sizes, [64, 64, 62]);
            check(got, want);
            assert_eq!(rx.stats.syscalls, 1);
            assert_eq!(rx.stats.packets, 190);
            assert_eq!((rx.stats.gro_trains, rx.stats.gro_segments), (5, 185));
        }

        /// The kernel's largest: 64 segments, and as many bytes as a UDP
        /// packet has.
        #[test]
        fn the_largest_trains_fit() {
            let (s, a, mut rx) = gro_socket("127.0.0.1");
            let (p, _) = socket("127.0.0.1");
            let n = GSO_MAX_BYTES / MAX_DATAGRAM_LEN;
            let last = GSO_MAX_BYTES - n * MAX_DATAGRAM_LEN;
            // A device counts the link header too: the first of these is
            // over its limit and cut up on the way out. The others arrive
            // whole.
            for (count, seg, last, whole) in [
                (n + 1, MAX_DATAGRAM_LEN, last, 0),
                (n, MAX_DATAGRAM_LEN, MAX_DATAGRAM_LEN, 1),
                (64, 1023, 1023, 1),
                (64, 1, 1, 1),
            ] {
                let before = rx.stats.gro_trains;
                let want = train(&p, a, count, seg, last, count as u8);
                check(read(&mut rx, &s, want.len()), want);
                assert_eq!(rx.stats.gro_trains - before, whole, "{count} x {seg}");
            }
        }

        #[test]
        fn a_connected_socket_takes_trains() {
            // (A process that another test starts would keep the port that is
            // given up here.)
            if !crate::alone::alone() {
                return;
            }
            let (s, a, mut rx) = gro_socket(&own_ip());
            let (p, pa) = socket(&own_ip());
            s.connect(pa).unwrap();
            let want = train(&p, a, 48, 1200, 1200, 1);
            check(read(&mut rx, &s, 48), want);
            assert_eq!((rx.stats.gro_trains, rx.stats.packets), (1, 48));
            // An error report on the socket passes through and leaves the
            // batch in order.
            drop(p);
            s.send(b"nobody there").unwrap();
            let t0 = std::time::Instant::now();
            let e = loop {
                match rx.fill(&s) {
                    Ok(n) => assert_eq!(n, 0),
                    Err(e) => break e,
                }
                assert!(t0.elapsed() < PATIENCE);
            };
            assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
            assert!(!rx.drained());
            let p = bound(pa);
            let want = train(&p, a, 48, 1200, 1200, 2);
            check(read(&mut rx, &s, 48), want);
        }

        /// Without the option (an older kernel, or turned off) the same
        /// trains arrive as datagrams, one per message.
        #[test]
        fn without_gro_the_kernel_takes_trains_apart() {
            let (s, a) = socket("127.0.0.1");
            let mut rx = Box::new(RecvBatch::new());
            let (p, _) = socket("127.0.0.1");
            let mut want = train(&p, a, 48, 1200, 700, 1);
            want.extend(train(&p, a, 48, 200, 200, 2));
            check(read(&mut rx, &s, 96), want);
            assert!(!rx.gro() && !rx.has_trains());
            assert_eq!((rx.stats.gro_trains, rx.stats.gro_segments), (0, 0));
        }

        /// A socket that does not know `UDP_GRO` (here: not a UDP socket)
        /// is refused, and the batch goes on as before.
        #[test]
        fn a_refused_option_leaves_the_batch_plain() {
            use std::os::fd::{FromRawFd, IntoRawFd};
            let (a, b) = std::os::unix::net::UnixDatagram::pair().unwrap();
            a.set_nonblocking(true).unwrap();
            // SAFETY: an owned descriptor, given up by `a`.
            let s = unsafe { UdpSocket::from_raw_fd(a.into_raw_fd()) };
            let mut rx = Box::new(RecvBatch::new());
            assert!(!rx.watch_gro(&s));
            assert!(!rx.watching());
            assert!(!rx.enable_gro(&s));
            assert!(!rx.gro());
            assert!(rx.try_disable_gro(&s));
            b.send(&[7; 100]).unwrap();
            assert_eq!(rx.fill(&s).unwrap(), 1);
            assert_eq!(rx.stats.packets, 1);
            assert!(rx.drained());
        }

        /// What a plain receive did with a datagram that is none of ours.
        #[test]
        fn odd_datagrams_are_handled_as_without_gro() {
            let mut seen = Vec::new();
            for gro in [false, true] {
                let (s, a) = socket("127.0.0.1");
                let mut rx = Box::new(RecvBatch::new());
                assert!(!gro || rx.enable_gro(&s));
                let (p, _) = socket("127.0.0.1");
                let mut want = train(&p, a, 1, 9000, 9000, 1);
                want.extend(train(&p, a, 1, 0, 0, 2));
                want.extend(train(&p, a, 5, 4000, 3000, 3));
                want.extend(train(&p, a, 1, 500, 500, 4));
                for d in &mut want {
                    // Longer than any datagram of the protocol: cut.
                    d.1.truncate(SLOT_BYTES);
                }
                let got = read(&mut rx, &s, want.len());
                assert_eq!(got, want);
                assert_eq!(rx.stats.packets, 8);
                seen.push(got.into_iter().map(|d| d.1).collect::<Vec<_>>());
            }
            assert_eq!(seen[0], seen[1]);
        }

        /// Control data of an option somebody else set comes ahead of the
        /// segment size and does not hide it; a single datagram that comes
        /// with such data is still one datagram.
        #[test]
        fn other_control_messages_do_not_get_in_the_way() {
            let (s, a, mut rx) = gro_socket("127.0.0.1");
            opt(&s, libc::SOL_SOCKET, libc::SO_TIMESTAMPNS, 1);
            let (p, _) = socket("127.0.0.1");
            let mut want = train(&p, a, 30, 1100, 800, 1);
            want.extend(train(&p, a, 1, 1100, 1100, 2));
            want.extend(train(&p, a, 3, 40, 40, 3));
            check(read(&mut rx, &s, 34), want);
            assert_eq!((rx.stats.gro_trains, rx.stats.unsplit), (2, 0));
            // Nothing but such data is no train.
            let want = train(&p, a, 1, 1100, 1100, 4);
            check(read(&mut rx, &s, 1), want);
            assert!(!rx.has_trains());
        }

        /// The same option on a socket without GRO, which offers no room
        /// for control data: the kernel marks every message as cut short,
        /// and there is nothing wrong with any of them. Never on, watching,
        /// or off again (there is room then, but too little of it).
        #[test]
        fn other_control_messages_without_gro() {
            for state in 0..3 {
                let (s, a) = socket("127.0.0.1");
                let mut rx = Box::new(RecvBatch::new());
                match state {
                    0 => {}
                    1 => assert!(rx.watch_gro(&s)),
                    _ => {
                        assert!(rx.enable_gro(&s));
                        assert_eq!(rx.fill(&s).unwrap(), 0);
                        assert!(rx.try_disable_gro(&s));
                        rx.set_control_room(16);
                    }
                }
                opt(&s, libc::SOL_SOCKET, libc::SO_TIMESTAMPNS, 1);
                let (p, _) = socket("127.0.0.1");
                let mut want = train(&p, a, 5, 100, 70, 1);
                want.extend(train(&p, a, 1, 1100, 1100, 2));
                check(read(&mut rx, &s, 6), want);
                assert_eq!((rx.stats.packets, rx.stats.unsplit), (6, 0), "state {state}");
                assert!(!rx.has_trains());
            }
        }

        /// A train whose segment size was cut off cannot be taken apart: it
        /// is dropped and counted, never passed on as one datagram, and the
        /// messages around it are not affected.
        #[test]
        fn a_train_without_its_segment_size_is_dropped_and_counted() {
            // No room at all, a header without its value, half the value.
            let header = std::mem::size_of::<libc::cmsghdr>();
            for room in [0, header, header + 2] {
                let (s, a, mut rx) = gro_socket("127.0.0.1");
                let (p, _) = socket("127.0.0.1");
                rx.set_control_room(room);
                let mut want = train(&p, a, 1, 300, 300, 1);
                let lost = train(&p, a, 10, 1000, 1000, 2);
                // Short enough to pass for one datagram.
                let lost2 = train(&p, a, 4, 100, 100, 3);
                want.extend(train(&p, a, 1, 400, 400, 4));
                settle(&s, bytes(&want) + bytes(&lost) + bytes(&lost2));
                assert_eq!(read(&mut rx, &s, 2), want, "room {room}");
                assert_eq!((rx.stats.unsplit, rx.stats.packets), (2, 2));
                // Nothing but such trains: not taken for an empty queue.
                let t = train(&p, a, 10, 1000, 1000, 5);
                settle(&s, bytes(&t));
                assert_eq!(rx.fill(&s).unwrap(), 0);
                assert_eq!(rx.stats.unsplit, 3);
                rx.set_control_room(64);
                let want = train(&p, a, 10, 1000, 1000, 6);
                check(read(&mut rx, &s, 10), want);
            }
        }

        /// Watching: nothing changes for datagrams that stay alone, and
        /// nothing is lost or mixed up when rows of them turn GRO on.
        #[test]
        fn watching_turns_gro_on_between_two_calls() {
            let switch = |ip| {
                let (s, a) = socket(ip);
                let mut rx = Box::new(RecvBatch::new());
                assert!(rx.watch_gro(&s));
                let peers: Vec<_> = (0..30).map(|_| socket(ip).0).collect();
                // One length but many senders; one sender but many lengths.
                for i in 0..100 {
                    let want: Vec<_> = (0..30)
                        .flat_map(|k| {
                            let (p, len) = if i % 2 == 0 { (k, 70) } else { (0, 70 + k) };
                            train(&peers[p], a, 1, len, len, i as u8)
                        })
                        .collect();
                    check(read(&mut rx, &s, 30), want);
                }
                assert!(rx.watching() && !rx.gro());
                // Rows: found within some calls, and trains from then on.
                let mut row = 0;
                let turns = turns_until_on(&mut rx, |rx| {
                    let want = train(&peers[row % 30], a, 40, 1100, 300, row as u8);
                    check(read(rx, &s, 40), want);
                    row += 1;
                });
                in_force(&s, &mut rx);
                let before = rx.stats.gro_trains;
                let want = train(&peers[3], a, 40, 1100, 300, 9);
                check(read(&mut rx, &s, 40), want);
                assert_eq!(rx.stats.gro_trains - before, 1);
                turns
            };
            for ip in ["127.0.0.1", "[::1]"] {
                soon_enough(|| switch(ip));
            }
        }

        /// A row is of one sender, and a sender is an address and a port:
        /// behind many hosts' equal ports there is nothing to put together.
        #[test]
        fn watching_tells_hosts_with_one_port_apart() {
            soon_enough(|| {
                let (s, a) = socket("127.0.0.1");
                let (p, pa) = socket("127.0.0.1");
                let mut host = pa;
                host.set_ip("127.0.0.2".parse().unwrap());
                let q = bound(host);
                let mut rx = Box::new(RecvBatch::new());
                assert!(rx.watch_gro(&s));
                let turn = |rx: &mut RecvBatch, order: [&UdpSocket; 2]| {
                    let want: Vec<_> = (0..40).flat_map(|i| train(order[i % 2], a, 1, 90, 90, 1)).collect();
                    settle(&s, bytes(&want));
                    check(read(rx, &s, 40), want);
                };
                for _ in 0..200 {
                    turn(&mut rx, [&p, &q]);
                }
                assert!(rx.watching() && !rx.gro());
                turns_until_on(&mut rx, |rx| turn(rx, [&p, &p]))
            });
        }

        /// Rows are found whatever the rhythm of the calls that bring them:
        /// between two bursts there may be calls that find nothing (a
        /// receiver that reads when its poll says so and again for its
        /// timers) or a datagram of somebody else.
        #[test]
        fn watching_finds_rows_between_other_calls() {
            let rhythms = [(1, 0), (2, 0), (3, 0), (0, 1), (0, 3), (1, 1)];
            // Whichever call of the rhythm a look falls on at first.
            for ((empty, single), shift) in rhythms.iter().flat_map(|r| (0..4).map(move |s| (*r, s))) {
                let (s, a) = socket("127.0.0.1");
                let (p, _) = socket("127.0.0.1");
                let (q, _) = socket("127.0.0.1");
                let mut rx = Box::new(RecvBatch::new());
                assert!(rx.watch_gro(&s));
                let one = |rx: &mut RecvBatch| {
                    let want = train(&q, a, 1, 100, 100, 2);
                    check(read(rx, &s, 1), want);
                };
                let turn = |rx: &mut RecvBatch, burst: usize| {
                    let want = train(&p, a, burst, 1100, 300, 1);
                    check(read(rx, &s, burst), want);
                    for _ in 0..empty {
                        assert_eq!(rx.fill(&s).unwrap(), 0);
                    }
                    for _ in 0..single {
                        one(rx);
                    }
                };
                // Datagrams that come alone, until looks are far between.
                for _ in 0..1000 {
                    turn(&mut rx, 1);
                }
                for _ in 0..shift {
                    one(&mut rx);
                }
                assert!(rx.watching());
                let mut bursts = 0;
                while rx.watching() {
                    turn(&mut rx, 40);
                    bursts += 1;
                    assert!(bursts < 200, "{empty} empty calls, {single} single datagrams, {shift}");
                }
            }
        }

        /// GRO on its way, at each point of it: nothing is lost, it can be
        /// called off, and the port is free when batch and socket are gone.
        #[test]
        fn gro_is_turned_on_beside_the_receiving_thread() {
            // (A process that another test starts would keep the port.)
            if !crate::alone::alone() {
                return;
            }
            let (p, _) = socket(&own_ip());
            let order = |steps: usize| {
                let (s, a) = socket(&own_ip());
                let mut rx = Box::new(RecvBatch::new());
                assert!(!rx.enable_gro_soon(&s, None), "not on a batch that never asked");
                assert!(rx.watch_gro(&s));
                assert!(rx.enable_gro_soon(&s, None));
                assert!(!rx.gro() && !rx.watching() && !option(&s));
                for k in 0..steps {
                    let want = train(&p, a, 40, 1000, 800, k as u8);
                    check(read(&mut rx, &s, 40), want);
                }
                (s, a, rx)
            };
            let until_on = |rx: &mut RecvBatch, s: &UdpSocket| {
                let t0 = std::time::Instant::now();
                while !rx.gro() {
                    assert!(t0.elapsed() < PATIENCE);
                    rx.advance(s);
                }
            };
            for i in 0..60 {
                let (s, a, mut rx) = order(i % 6);
                if i % 2 == 0 {
                    // The very moment the option has been ordered.
                    until_on(&mut rx, &s);
                }
                let t0 = std::time::Instant::now();
                while !rx.try_disable_gro(&s) {
                    assert!(t0.elapsed() < PATIENCE);
                    rx.fill(&s).unwrap();
                }
                for k in 0..20 {
                    let want = train(&p, a, 40, 1000, 800, k);
                    check(read(&mut rx, &s, 40), want);
                    assert!(!rx.has_trains() && !option(&s), "on after it was turned off");
                }
                // Back to watching, and on after all.
                rx.resume_gro(&s);
                assert!(rx.watching() && !option(&s));
                assert!(rx.enable_gro_soon(&s, None));
                in_force(&s, &mut rx);
                let want = train(&p, a, 40, 1000, 800, 7);
                check(read(&mut rx, &s, 40), want);
                assert!(rx.has_trains());
            }
            for i in 0..300 {
                let (s, a, mut rx) = order(0);
                if i % 3 != 0 {
                    until_on(&mut rx, &s);
                }
                drop(s);
                drop(rx);
                drop(UdpSocket::bind(a).expect("the port is free"));
            }
        }

        /// A batch that is not read learns that its slots are ready.
        #[test]
        fn the_switch_wakes_an_idle_receiver() {
            let mut poll = crate::Poll::new().unwrap();
            let waker = std::sync::Arc::new(crate::Waker::new(poll.registry(), crate::Token(1)).unwrap());
            let (s, _) = socket("127.0.0.1");
            let mut rx = Box::new(RecvBatch::new());
            assert!(rx.watch_gro(&s) && rx.enable_gro_soon(&s, Some(&waker.into())));
            let mut events = crate::Events::with_capacity(4);
            poll.poll(&mut events, Some(std::time::Duration::from_secs(5))).unwrap();
            assert!(!events.is_empty());
            rx.advance(&s);
            assert!(rx.gro());
        }

        /// GRO goes off only when that loses nothing.
        #[test]
        fn gro_is_turned_off_only_while_nothing_is_queued() {
            let (s, a, mut rx) = gro_socket("127.0.0.1");
            let (p, _) = socket("127.0.0.1");
            assert!(!rx.try_disable_gro(&s), "the queue has not been looked at");
            assert_eq!(rx.fill(&s).unwrap(), 0);
            // A train slips in after the read that found the queue empty.
            let want = train(&p, a, 70 - 32, 1000, 500, 1);
            settle(&s, bytes(&want));
            assert!(!rx.try_disable_gro(&s));
            assert!(rx.gro());
            check(read(&mut rx, &s, want.len()), want);
            assert_eq!(rx.stats.gro_trains, 1);
            assert!(rx.try_disable_gro(&s));
            assert!(!rx.gro());
            let want = train(&p, a, 48, 1200, 1200, 2);
            check(read(&mut rx, &s, 48), want);
            assert_eq!(rx.stats.gro_trains, 1);
            // And on again.
            assert!(rx.enable_gro(&s));
            let want = train(&p, a, 48, 1200, 1200, 3);
            check(read(&mut rx, &s, 48), want);
            assert_eq!(rx.stats.gro_trains, 2);
        }

        /// The batch may move, to another thread too, with datagrams in it.
        #[test]
        fn a_batch_moves_with_what_it_holds() {
            let (s, a, mut rx) = gro_socket("127.0.0.1");
            let (p, _) = socket("127.0.0.1");
            let mut want = train(&p, a, 60, 1000, 1000, 1);
            want.extend(train(&p, a, 60, 1000, 1000, 2));
            settle(&s, bytes(&want));
            assert_eq!(rx.fill(&s).unwrap(), 64);
            let moved = std::thread::spawn(move || {
                let mut rx: RecvBatch = *rx;
                let mut got = Vec::new();
                for i in 0..64 {
                    let (from, d) = rx.item_mut(i).unwrap();
                    got.push((from, d.to_vec()));
                }
                got.extend(read(&mut rx, &s, 56));
                got
            });
            assert_eq!(moved.join().unwrap(), want);
        }

        /// Pages of `rx`'s slots that are resident, by slot.
        fn resident(rx: &RecvBatch) -> usize {
            let (base, len) = rx.slots();
            // SAFETY: sysconf reads a constant.
            let page = unsafe { libc::lab::sysconf(libc::lab::_SC_PAGESIZE) } as usize;
            let mut map = vec![0u8; len.div_ceil(page)];
            // SAFETY: `base` is the page-aligned start of a live mapping of
            // `len` bytes and `map` has a byte for each of its pages.
            let rc = unsafe { libc::lab::mincore(base.cast_mut().cast(), len, map.as_mut_ptr().cast()) };
            assert_eq!(rc, 0, "{}", io::Error::last_os_error());
            map.iter().filter(|&&b| b & 1 != 0).count() * page
        }

        /// Datagrams that come alone cost a page per slot; trains, in the
        /// long run, half a megabyte in all, a whole one at worst.
        #[test]
        fn resident_memory_stays_bounded() {
            let (s, a, mut rx) = gro_socket("127.0.0.1");
            let (p, _) = socket("127.0.0.1");
            // SAFETY: sysconf reads a constant.
            if unsafe { libc::lab::sysconf(libc::lab::_SC_PAGESIZE) } != 4096 {
                println!("skipped: written for 4 KiB pages");
                return;
            }
            let singles = |rx: &mut RecvBatch, n: usize| {
                let want: Vec<_> = (0..n).flat_map(|i| train(&p, a, 1, 1500, 1500, i as u8)).collect();
                settle(&s, bytes(&want));
                let before = rx.stats.syscalls;
                check(read(rx, &s, n), want);
                rx.stats.syscalls - before
            };
            assert_eq!(resident(&rx), 0);
            assert_eq!(singles(&mut rx, 63), 1);
            assert!(resident(&rx) <= 63 * 4096, "{}", resident(&rx));
            // Sixty trains at once touch as many slots. They are read by one
            // call, and no other may come for long...
            let want: Vec<_> = (0..60).flat_map(|i| train(&p, a, 48, 1200, 1200, i)).collect();
            settle(&s, bytes(&want));
            let before = rx.stats.syscalls;
            check(read(&mut rx, &s, want.len()), want);
            assert_eq!((rx.stats.gro_trains, rx.stats.syscalls - before), (60, 1));
            assert!(resident(&rx) > 3 << 20);
            // ...so the memory goes back at once but for that of the eight
            // slots which will be offered. Bit by bit: each takes time.
            let mut trims = 0;
            while rx.oversized() {
                let before = resident(&rx);
                rx.trim();
                assert!(before - resident(&rx) <= 8 * (1 << 16), "{before}");
                trims += 1;
            }
            assert_eq!(trims, 7);
            assert!(resident(&rx) <= 1 << 19, "{}", resident(&rx));
            assert!(rx.item_mut(0).is_none());
            for i in 0..20 {
                let want: Vec<_> = (0..20).flat_map(|k| train(&p, a, 40, 1200, 1200, i + k)).collect();
                settle(&s, bytes(&want));
                let before = rx.stats.syscalls;
                check(read(&mut rx, &s, want.len()), want);
                assert_eq!(rx.stats.syscalls - before, 3);
            }
            assert!(resident(&rx) <= 1 << 19, "{}", resident(&rx));
            // When they have stopped for a while, all 64 are again.
            let want = train(&p, a, 48, 1200, 1200, 1);
            check(read(&mut rx, &s, 48), want);
            assert_eq!(singles(&mut rx, 60), 8);
            for _ in 0..64 {
                rx.fill(&s).unwrap();
            }
            assert_eq!(singles(&mut rx, 60), 1);
            // Short trains may fill more slots with as much memory.
            for i in 0..80 {
                let want: Vec<_> = (0..41).flat_map(|k| train(&p, a, 7, 1200, 1200, i + k)).collect();
                settle(&s, bytes(&want));
                let before = rx.stats.syscalls;
                check(read(&mut rx, &s, want.len()), want);
                assert_eq!(rx.stats.syscalls - before, if i == 0 { 1 } else { 2 });
            }
            // (The first slots still hold what the long trains took.)
            assert!(resident(&rx) <= 1 << 20, "{}", resident(&rx));
            // Nothing goes back while the batch holds datagrams.
            for _ in 0..64 {
                rx.fill(&s).unwrap();
            }
            let want: Vec<_> = (0..60).flat_map(|i| train(&p, a, 48, 1200, 1200, i)).collect();
            settle(&s, bytes(&want));
            let mut got = Vec::new();
            while got.len() < want.len() {
                for i in 0..rx.fill(&s).unwrap() {
                    let (from, d) = rx.item_mut(i).unwrap();
                    got.push((from, d.to_vec()));
                }
                rx.trim();
            }
            while rx.oversized() {
                rx.trim();
            }
            check(got, want);
            assert!(resident(&rx) <= 1 << 20, "{}", resident(&rx));
        }

        /// Clearing the stale `short` flag at the start of a new receive pass
        /// prevents leftover datagrams from an earlier short GRO batch from
        /// falsely reporting the socket drained when new datagrams have arrived.
        #[test]
        fn clear_drained_prevents_stale_short_after_partial_gro_batch() {
            let (s, a, mut rx) = gro_socket("127.0.0.1");
            let (p, _) = socket("127.0.0.1");
            // Two 48-segment trains = 96 datagrams (> BATCH=64), read in one
            // short recvmmsg (got=2 < offer=64 => self.short == true).
            let mut want = train(&p, a, 48, 1200, 1200, 1);
            want.extend(train(&p, a, 48, 1200, 1200, 2));
            settle(&s, bytes(&want));
            let first = rx.fill(&s).unwrap();
            assert_eq!(first, BATCH);
            assert!(rx.holds_more());
            assert!(!rx.drained());
            // New datagrams arrive before the next receive pass.
            let more = train(&p, a, 10, 1200, 1200, 3);
            settle(&s, bytes(&more));
            // Start of next receive pass clears stale `short`.
            rx.clear_drained();
            let leftover = rx.fill(&s).unwrap();
            assert_eq!(leftover, 96 - BATCH);
            assert!(!rx.holds_more());
            assert!(
                !rx.drained(),
                "finishing leftover GRO datagrams must not report socket drained"
            );
            // The next fill must actually read the newly arrived datagrams.
            let got_more = rx.fill(&s).unwrap();
            assert_eq!(got_more, 10);
            assert!(rx.drained());
        }

        /// The same through an engine that goes quiet after the burst.
        #[test]
        fn an_idle_engine_does_not_keep_the_memory_of_a_burst() {
            // SAFETY: sysconf reads a constant.
            if unsafe { libc::lab::sysconf(libc::lab::_SC_PAGESIZE) } != 4096 {
                println!("skipped: written for 4 KiB pages");
                return;
            }
            use std::time::Duration;
            let poll = crate::Poll::new().unwrap();
            let cfg = crate::EngineConfig {
                gro: crate::UdpGro::On,
                // A ring-backed engine receives without trains.
                io: crate::IoBackend::Epoll,
                ..crate::EngineConfig::default()
            };
            let any = "127.0.0.1:0".parse().unwrap();
            let mut e = crate::Engine::bind_with(poll.registry(), crate::Token(0), any, &cfg).unwrap();
            let (p, _) = socket("127.0.0.1");
            // Fewer datagrams than one pass reads.
            let want: Vec<_> = (0..42)
                .flat_map(|i| train(&p, e.local_addr(), 48, 1200, 1200, i))
                .collect();
            e.set_rx_gating(true);
            settle(&e.sock, bytes(&want));
            e.service(std::time::Instant::now()).unwrap();
            // It asks for a few more turns until that is done, then rests.
            let mut turns = 0;
            while e.next_timeout(std::time::Instant::now()) == Some(Duration::ZERO) {
                e.service(std::time::Instant::now()).unwrap();
                turns += 1;
                assert!(turns < 10);
            }
            assert!(turns > 1);
            let st = e.io_stats();
            assert_eq!((st.recv_packets, st.gro_trains, st.recv_syscalls), (2016, 42, 1));
            let kept = resident(e.rx_batch.as_ref().unwrap());
            assert!(kept <= 1 << 19, "{kept} bytes");
        }
    }
}
