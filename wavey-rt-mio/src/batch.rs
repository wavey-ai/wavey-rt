//! High-throughput Linux `recvmmsg(64)` / `sendmmsg(64)` batching using direct
//! `libc` pre-initialized `mmsghdr`/`iovec`/`sockaddr_storage` arrays (zero
//! per-call heap allocation, zero wrapper overhead).

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux {
    use std::io;
    use std::mem::{self, MaybeUninit};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
    use std::os::fd::RawFd;
    use wavey_rt_core::session::MAX_DATAGRAM_LEN;

    pub use super::BATCH;
    pub const SLOT_BYTES: usize = MAX_DATAGRAM_LEN + 64;

    pub struct RecvBatch {
        slab: Vec<u8>,
        iovs: [libc::iovec; BATCH],
        addrs: [libc::sockaddr_storage; BATCH],
        hdrs: [libc::mmsghdr; BATCH],
        pub stats: super::RxStats,
    }

    // SAFETY: `RecvBatch` exclusively owns its `slab`, `iovs`, `addrs`, and
    // `hdrs` and re-pins every internal raw pointer on every `fill()` call.
    unsafe impl Send for RecvBatch {}
    // SAFETY: a shared `&RecvBatch` reaches plain data only (the `stats`
    // counters). The raw pointers in `iovs` and `hdrs` are written and
    // followed solely by `fill` and `item_mut`, which take `&mut self`, and
    // there is no interior mutability, so threads holding `&RecvBatch`
    // cannot race. Any new `&self` method must keep to that.
    unsafe impl Sync for RecvBatch {}

    impl RecvBatch {
        pub fn new() -> Self {
            let mut slab = vec![0u8; BATCH * SLOT_BYTES];
            let mut iovs = [libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 0,
            }; BATCH];
            // SAFETY: zero-initialized sockaddr_storage & mmsghdr are valid for recvmmsg.
            let mut addrs: [libc::sockaddr_storage; BATCH] = unsafe { mem::zeroed() };
            let mut hdrs: [libc::mmsghdr; BATCH] = unsafe { mem::zeroed() };
            for i in 0..BATCH {
                iovs[i] = libc::iovec {
                    iov_base: unsafe { slab.as_mut_ptr().add(i * SLOT_BYTES) as *mut libc::c_void },
                    iov_len: SLOT_BYTES,
                };
                hdrs[i].msg_hdr.msg_name =
                    (&mut addrs[i] as *mut libc::sockaddr_storage) as *mut libc::c_void;
                hdrs[i].msg_hdr.msg_namelen = mem::size_of::<libc::sockaddr_storage>() as u32;
                hdrs[i].msg_hdr.msg_iov = &mut iovs[i] as *mut libc::iovec;
                hdrs[i].msg_hdr.msg_iovlen = 1;
            }
            Self {
                slab,
                iovs,
                addrs,
                hdrs,
                stats: super::RxStats::default(),
            }
        }

        /// Most datagrams one [`fill`](Self::fill) returns. A shorter batch
        /// means the socket queue was empty when the call returned.
        pub const CAP: usize = BATCH;

        /// Receives up to [`BATCH`] datagrams into the internal slab in one
        /// `recvmmsg(MSG_DONTWAIT)`. Access each datagram via [`item_mut`](Self::item_mut).
        pub fn fill(&mut self, socket: &mio::net::UdpSocket) -> io::Result<usize> {
            use std::os::fd::AsRawFd;
            let fd: RawFd = socket.as_raw_fd();
            // Re-pin pointers (in case Self moved on stack/heap) and reset namelen.
            let base = self.slab.as_mut_ptr();
            for i in 0..BATCH {
                self.iovs[i].iov_base = unsafe { base.add(i * SLOT_BYTES) as *mut libc::c_void };
                self.iovs[i].iov_len = SLOT_BYTES;
                self.hdrs[i].msg_hdr.msg_name =
                    (&mut self.addrs[i] as *mut libc::sockaddr_storage) as *mut libc::c_void;
                self.hdrs[i].msg_hdr.msg_namelen = mem::size_of::<libc::sockaddr_storage>() as u32;
                self.hdrs[i].msg_hdr.msg_iov = &mut self.iovs[i] as *mut libc::iovec;
                self.hdrs[i].msg_hdr.msg_iovlen = 1;
                self.hdrs[i].msg_hdr.msg_controllen = 0;
                self.hdrs[i].msg_hdr.msg_flags = 0;
                self.hdrs[i].msg_len = 0;
            }
            let n = unsafe {
                libc::recvmmsg(
                    fd,
                    self.hdrs.as_mut_ptr(),
                    BATCH as libc::c_uint,
                    libc::MSG_DONTWAIT,
                    std::ptr::null_mut(),
                )
            };
            self.stats.syscalls += 1;
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    self.stats.empty += 1;
                    return Ok(0);
                }
                return Err(err);
            }
            let n = (n as usize).min(BATCH);
            self.stats.packets += n as u64;
            Ok(n)
        }

        /// Returns `(sender_addr, mutable_payload_slice)` for item `i` of the
        /// last [`fill`](Self::fill) call.
        #[inline]
        pub fn item_mut(&mut self, i: usize) -> Option<(SocketAddr, &mut [u8])> {
            if i >= BATCH {
                return None;
            }
            let addr = storage_to_addr(&self.addrs[i])?;
            let len = (self.hdrs[i].msg_len as usize).min(SLOT_BYTES);
            let start = i * SLOT_BYTES;
            Some((addr, &mut self.slab[start..start + len]))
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

    /// Hosts that refused a GSO train while taking the same datagrams
    /// singly are sent singly for [`GSO_RETRY_US`]. More such hosts at once
    /// than this turn GSO off for the whole socket for that long.
    pub const GSO_DENY_MAX: usize = 8;
    /// How long a GSO refusal is remembered (microseconds). After it a
    /// train is tried again: where the path still refuses, that costs one
    /// extra system call per host and period, and nothing is lost or late
    /// (the datagrams leave singly in the same `submit`).
    pub const GSO_RETRY_US: u64 = 60_000_000;

    /// Scratch for one system call. The shared queue owns all payloads.
    pub struct Sender {
        /// One destination per message.
        addrs: [libc::sockaddr_storage; BATCH],
        /// One iovec per packet; a GSO train's message spans several.
        iovs: [libc::iovec; BATCH],
        hdrs: [libc::mmsghdr; BATCH],
        cmsgs: [GsoCmsg; BATCH],
        /// Packets carried by each message of the last build.
        counts: [u8; BATCH],
        gso: bool,
        /// No trains before this time: more hosts than `deny` holds
        /// refused them, so it is this socket's path that cannot segment.
        gso_off_until: u64,
        /// Hosts that refused a train, and when each entry lapses. Keyed by
        /// address without port: segmentation is refused per route.
        deny: Vec<(IpAddr, u64)>,
        /// The caller's clock at the last `submit` (microseconds).
        now: u64,
        pub stats: super::TxStats,
        #[cfg(test)]
        pub last_plan: Vec<u8>,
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
                gso_off_until: 0,
                deny: Vec::new(),
                now: 0,
                stats: super::TxStats::default(),
                #[cfg(test)]
                last_plan: Vec::new(),
            }
        }

        /// True when the kernel knows `UDP_SEGMENT` (Linux 4.18+). Older
        /// kernels skip the unknown control message and would send a train
        /// as one oversized datagram, so trains are built only after this.
        pub fn probe_gso(socket: &mio::net::UdpSocket) -> bool {
            use std::os::fd::AsRawFd;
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
            self.gso_off_until = 0;
            self.deny.clear();
        }

        /// True while trains are built (as of the last `submit`).
        pub fn gso(&self) -> bool {
            self.gso && self.now >= self.gso_off_until
        }

        /// Records that `host` refused a train but took its datagrams
        /// singly.
        fn deny_gso(&mut self, host: IpAddr) {
            self.stats.gso_rejects += 1;
            let until = self.now.saturating_add(GSO_RETRY_US);
            if self.deny.len() < GSO_DENY_MAX {
                self.deny.push((host, until));
            } else {
                self.gso_off_until = until;
                self.deny.clear();
            }
        }

        /// Lays `packets` out as messages: a run to one destination becomes
        /// one GSO train, anything else one message per datagram. No train
        /// is built for host `skip`.
        fn build(&mut self, packets: &[super::Packet], skip: Option<IpAddr>) -> usize {
            let now = self.now;
            let trains = self.gso && now >= self.gso_off_until;
            if !self.deny.is_empty() {
                self.deny.retain(|&(_, until)| until > now);
            }
            let mut m = 0;
            let mut i = 0;
            while i < packets.len() {
                let first = &packets[i];
                let n = if trains
                    && (skip.is_none() || skip != Some(first.dst.ip()))
                    && (self.deny.is_empty()
                        || !self.deny.iter().any(|&(host, _)| host == first.dst.ip()))
                {
                    super::train_len(&packets[i..])
                } else {
                    1
                };
                for (iov, p) in self.iovs[i..i + n].iter_mut().zip(&packets[i..i + n]) {
                    *iov = libc::iovec {
                        iov_base: p.bytes.as_ptr().cast_mut().cast(),
                        iov_len: p.len,
                    };
                }
                let (addr, len) = addr_to_storage(first.dst);
                self.addrs[m] = addr;
                let h = &mut self.hdrs[m].msg_hdr;
                h.msg_name = std::ptr::from_mut(&mut self.addrs[m]).cast();
                h.msg_namelen = len;
                h.msg_iov = &mut self.iovs[i];
                h.msg_iovlen = n as _;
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

        /// Sends a prefix of `packets` (at most [`BATCH`]) with one
        /// `sendmmsg` and returns how many packets left. A GSO train is one
        /// message, so it leaves whole or not at all and order is kept.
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
            socket: &mio::net::UdpSocket,
            packets: &[super::Packet],
            now: u64,
        ) -> Result<usize, super::SubmitError> {
            use std::os::fd::AsRawFd;
            let fd = socket.as_raw_fd();
            let packets = &packets[..packets.len().min(BATCH)];
            self.now = now;
            // Length of a refused train at the head of `packets` that is
            // being resent as plain datagrams.
            let mut refused: Option<usize> = None;
            loop {
                let msgs = self.build(packets, refused.map(|_| packets[0].dst.ip()));
                #[cfg(test)]
                {
                    self.last_plan = self.counts[..msgs].to_vec();
                }
                self.stats.syscalls += 1;
                // SAFETY: `build` pointed the first `msgs` headers at
                // addresses, iovecs and control messages owned by `self`,
                // and each iovec at a packet borrowed until sendmmsg returns.
                let n = unsafe {
                    libc::sendmmsg(fd, self.hdrs.as_mut_ptr(), msgs as _, libc::MSG_DONTWAIT)
                };
                if n >= 0 {
                    if refused.is_some() && n > 0 {
                        // The same datagrams leave singly: it is
                        // segmentation this path refuses (no checksum
                        // offload, IPsec, segment above the path MTU).
                        self.deny_gso(packets[0].dst.ip());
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
                if let Some(train) = refused {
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
                if failed > 1
                    && matches!(
                        error.raw_os_error(),
                        Some(libc::EINVAL | libc::EIO | libc::EMSGSIZE | libc::EOPNOTSUPP)
                    )
                {
                    // Nothing of the train was sent. Find out whether it is
                    // segmentation or the destination that was refused:
                    // resend it datagram by datagram.
                    refused = Some(failed);
                    continue;
                }
                return Err(super::SubmitError { error, failed });
            }
        }
    }

    fn storage_to_addr(st: &libc::sockaddr_storage) -> Option<SocketAddr> {
        match st.ss_family as libc::c_int {
            libc::AF_INET => {
                let s4: &libc::sockaddr_in =
                    unsafe { &*(st as *const _ as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(u32::from_be(s4.sin_addr.s_addr));
                let port = u16::from_be(s4.sin_port);
                Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
            }
            libc::AF_INET6 => {
                let s6: &libc::sockaddr_in6 =
                    unsafe { &*(st as *const _ as *const libc::sockaddr_in6) };
                let ip = Ipv6Addr::from(s6.sin6_addr.s6_addr);
                let port = u16::from_be(s6.sin6_port);
                Some(SocketAddr::V6(SocketAddrV6::new(
                    ip,
                    port,
                    s6.sin6_flowinfo,
                    s6.sin6_scope_id,
                )))
            }
            _ => None,
        }
    }

    fn addr_to_storage(addr: SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
        let mut st: MaybeUninit<libc::sockaddr_storage> = MaybeUninit::zeroed();
        match addr {
            SocketAddr::V4(v4) => {
                let s4 = libc::sockaddr_in {
                    sin_family: libc::AF_INET as libc::sa_family_t,
                    sin_port: v4.port().to_be(),
                    sin_addr: libc::in_addr {
                        s_addr: u32::from_ne_bytes(v4.ip().octets()),
                    },
                    sin_zero: [0; 8],
                };
                unsafe {
                    std::ptr::write(st.as_mut_ptr() as *mut libc::sockaddr_in, s4);
                    (
                        st.assume_init(),
                        mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                    )
                }
            }
            SocketAddr::V6(v6) => {
                let s6 = libc::sockaddr_in6 {
                    sin6_family: libc::AF_INET6 as libc::sa_family_t,
                    sin6_port: v6.port().to_be(),
                    sin6_flowinfo: v6.flowinfo(),
                    sin6_addr: libc::in6_addr {
                        s6_addr: v6.ip().octets(),
                    },
                    sin6_scope_id: v6.scope_id(),
                };
                unsafe {
                    std::ptr::write(st.as_mut_ptr() as *mut libc::sockaddr_in6, s6);
                    (
                        st.assume_init(),
                        mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                    )
                }
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub use linux::{RecvBatch, Sender};
#[cfg(target_os = "linux")]
pub use linux::{GSO_DENY_MAX, GSO_RETRY_US};

/// Sets an `int` socket option at `SOL_SOCKET`.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn set_socket_int(fd: std::os::fd::RawFd, name: libc::c_int, value: libc::c_int) -> io::Result<()> {
    // SAFETY: the option value is a live `c_int` of the length passed.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            name,
            (&raw const value).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Sets `SO_RCVBUF` and, when `send` is set, `SO_SNDBUF` to `bytes` past
/// the `rmem_max` / `wmem_max` limits (`SO_RCVBUFFORCE` /
/// `SO_SNDBUFFORCE`), which needs `CAP_NET_ADMIN`. Returns which of the
/// two (receive, send) took effect.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn force_buffer_sizes(fd: std::os::fd::RawFd, bytes: usize, send: bool) -> (bool, bool) {
    let bytes = bytes.min(libc::c_int::MAX as usize / 2) as libc::c_int;
    (
        set_socket_int(fd, libc::SO_RCVBUFFORCE, bytes).is_ok(),
        send && set_socket_int(fd, libc::SO_SNDBUFFORCE, bytes).is_ok(),
    )
}

/// Sets `SO_BUSY_POLL` (microseconds; older kernels want `CAP_NET_ADMIN`
/// to raise it). `SO_PREFER_BUSY_POLL` is left alone: it changes how the
/// device defers its interrupts, which nothing here has measured.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn set_busy_poll(fd: std::os::fd::RawFd, micros: u32) -> io::Result<()> {
    let micros = micros.min(libc::c_int::MAX as u32) as libc::c_int;
    set_socket_int(fd, libc::SO_BUSY_POLL, micros)
}

/// `SO_BUSY_POLL` as the kernel reports it (0 when off or unreadable).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn busy_poll(fd: std::os::fd::RawFd) -> u32 {
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `value` and `len` are live and `len` is `value`'s size.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BUSY_POLL,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    if rc == 0 {
        value.max(0) as u32
    } else {
        0
    }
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
    fd: std::os::fd::RawFd,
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
            fd,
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

use std::{io, net::SocketAddr};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;

/// Packets per batch: the outbox capacity and the most datagrams one
/// `recvmmsg` / `sendmmsg` carries.
pub const BATCH: usize = 64;

/// Most segments the kernel accepts in one `UDP_SEGMENT` send
/// (`UDP_MAX_SEGMENTS` is 64 up to Linux 6.8).
pub const GSO_MAX_SEGMENTS: usize = 64;
/// Largest UDP payload of one send over IPv4 (65,535 - 20 - 8).
pub const GSO_MAX_BYTES: usize = 65_507;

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
    /// Datagrams read.
    pub packets: u64,
}

/// A send the kernel refused for good.
#[derive(Debug)]
pub struct SubmitError {
    pub error: io::Error,
    /// Packets at the head of the batch covered by the refused message.
    pub failed: usize,
}

/// Length of the GSO train that starts at `packets[0]`: consecutive
/// datagrams to one destination and one connection id, all the size of the
/// first except an optional shorter last one, within the kernel's segment
/// and byte limits.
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
pub fn train_len(packets: &[Packet]) -> usize {
    let first = &packets[0];
    let seg = first.len;
    if first.bytes[4..8] == [0; 4] {
        return 1;
    }
    let mut total = seg;
    let mut n = 1;
    while n < packets.len() && n < GSO_MAX_SEGMENTS {
        let p = &packets[n];
        if p.len == 0
            || p.len > seg
            || p.dst != first.dst
            || p.bytes[4..8] != first.bytes[4..8]
            || total + p.len > GSO_MAX_BYTES
        {
            break;
        }
        total += p.len;
        n += 1;
        if p.len < seg {
            break;
        }
    }
    n
}

/// Portable receive side: one `recvfrom` per datagram.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub struct RecvBatch {
    buf: Box<[u8; MAX_DATAGRAM_LEN + 64]>,
    from: Option<SocketAddr>,
    len: usize,
    pub stats: RxStats,
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl RecvBatch {
    /// See the Linux `RecvBatch::CAP`: a batch of one is never "short".
    pub const CAP: usize = 1;

    pub fn new() -> Self {
        Self {
            buf: Box::new([0; MAX_DATAGRAM_LEN + 64]),
            from: None,
            len: 0,
            stats: RxStats::default(),
        }
    }

    pub fn fill(&mut self, socket: &mio::net::UdpSocket) -> io::Result<usize> {
        self.stats.syscalls += 1;
        match socket.recv_from(&mut self.buf[..]) {
            Ok((n, from)) => {
                self.from = Some(from);
                self.len = n;
                self.stats.packets += 1;
                Ok(1)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                self.stats.empty += 1;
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
        socket: &mio::net::UdpSocket,
        packets: &[Packet],
        _now: u64,
    ) -> Result<usize, SubmitError> {
        let p = &packets[0];
        self.stats.syscalls += 1;
        match socket.send_to(&p.bytes[..p.len], p.dst) {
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
    pub token: mio::Token,
    pub readable: bool,
    pub writable: bool,
}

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

/// True once `epoll_pwait2` turned out to be missing (kernel before 5.11) or
/// filtered (old container seccomp profiles answer EPERM).
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
static PWAIT2_MISSING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Waits on a [`mio::Poll`] for readiness or a deadline with **one system
/// call** and reports which tokens fired.
///
/// `mio::Poll::poll` rounds waits up to a millisecond on Linux, and
/// [`poll_deadline`](crate::poll_deadline) works around that with `ppoll`
/// followed by a zero-timeout `epoll_wait` to collect the events. `Waiter`
/// calls `epoll_pwait2` (nanosecond timeout, Linux 5.11+) on the poll's own
/// descriptor instead, and falls back to `poll_deadline` where that call is
/// missing or on other systems.
///
/// Pair it with [`Engine::observe`](crate::Engine::observe) so the engine
/// reads its socket only after the kernel reported it readable.
pub struct Waiter {
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    raw: Vec<libc::epoll_event>,
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    raw_len: usize,
    events: mio::Events,
    use_events: bool,
    stats: WaitStats,
}

impl Waiter {
    /// `capacity` is the most events one wait reports (further ones are
    /// reported by the next wait).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            raw: vec![libc::epoll_event { events: 0, u64: 0 }; capacity],
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            raw_len: 0,
            events: mio::Events::with_capacity(capacity),
            use_events: true,
            stats: WaitStats::default(),
        }
    }

    /// Blocks until a registered source is ready, a waker fires or
    /// `timeout` passes (`None` waits without limit). Returns the number of
    /// events; a signal interruption is reported as zero events.
    pub fn wait(
        &mut self,
        poll: &mut mio::Poll,
        timeout: Option<std::time::Duration>,
    ) -> io::Result<usize> {
        self.stats.waits += 1;
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        if !PWAIT2_MISSING.load(std::sync::atomic::Ordering::Relaxed) {
            use std::os::fd::AsRawFd;
            // `struct __kernel_timespec`: two 64-bit fields on every ABI,
            // which is `libc::timespec` on 64-bit targets.
            let ts = timeout.map(|d| libc::timespec {
                tv_sec: d.as_secs().try_into().unwrap_or(libc::time_t::MAX),
                tv_nsec: d.subsec_nanos().into(),
            });
            let ts_ptr = ts
                .as_ref()
                .map_or(std::ptr::null(), std::ptr::from_ref::<libc::timespec>);
            self.stats.syscalls += 1;
            // SAFETY: `raw` holds `raw.len()` writable events, `ts_ptr` is
            // null or points at a live timespec, and no signal mask is passed.
            let n = unsafe {
                libc::syscall(
                    libc::SYS_epoll_pwait2,
                    poll.as_raw_fd(),
                    self.raw.as_mut_ptr(),
                    self.raw.len() as libc::c_int,
                    ts_ptr,
                    std::ptr::null::<libc::sigset_t>(),
                    8usize,
                )
            };
            if n >= 0 {
                self.raw_len = n as usize;
                self.use_events = false;
                self.stats.timeouts += u64::from(n == 0);
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => {
                    self.raw_len = 0;
                    self.use_events = false;
                    return Ok(0);
                }
                Some(libc::ENOSYS | libc::EPERM) => {
                    PWAIT2_MISSING.store(true, std::sync::atomic::Ordering::Relaxed);
                    self.stats.syscalls -= 1;
                }
                _ => return Err(err),
            }
        }
        self.use_events = true;
        let wait = timeout.unwrap_or(std::time::Duration::from_secs(3_600));
        let sub_ms = cfg!(any(target_os = "linux", target_os = "android"))
            && !wait.subsec_nanos().is_multiple_of(1_000_000);
        self.stats.syscalls += 1;
        match crate::poll_deadline(poll, &mut self.events, wait) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => self.events.clear(),
            Err(e) => return Err(e),
        }
        let n = self.events.iter().count();
        // ppoll, then a zero-timeout epoll_wait to collect the events.
        self.stats.syscalls += u64::from(sub_ms && n != 0);
        self.stats.timeouts += u64::from(n == 0);
        Ok(n)
    }

    /// The events of the last [`wait`](Self::wait).
    pub fn iter(&self) -> impl Iterator<Item = Ready> + '_ {
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        let raw = {
            let live = if self.use_events { 0 } else { self.raw_len };
            self.raw[..live].iter().map(|ev| {
                // mio registers every source with its token in the event's
                // user data (checked by `waiter_reports_mio_tokens`).
                let (bits, data) = (ev.events, ev.u64);
                let readable = (libc::EPOLLIN
                    | libc::EPOLLPRI
                    | libc::EPOLLERR
                    | libc::EPOLLHUP
                    | libc::EPOLLRDHUP) as u32;
                Ready {
                    token: mio::Token(data as usize),
                    readable: bits & readable != 0,
                    writable: bits & libc::EPOLLOUT as u32 != 0,
                }
            })
        };
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        let raw = std::iter::empty();
        let live = if self.use_events {
            Some(self.events.iter())
        } else {
            None
        };
        raw.chain(live.into_iter().flatten().map(|ev| Ready {
            token: ev.token(),
            readable: ev.is_readable() || ev.is_error() || ev.is_read_closed(),
            writable: ev.is_writable(),
        }))
    }

    /// True when `token` is among the events of the last wait.
    pub fn fired(&self, token: mio::Token) -> bool {
        self.iter().any(|r| r.token == token)
    }

    pub fn stats(&self) -> WaitStats {
        self.stats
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

pub struct Packet {
    pub bytes: [u8; MAX_DATAGRAM_LEN],
    pub len: usize,
    pub dst: SocketAddr,
    pub owner: usize,
    pub id: u32,
    pub expires: u64,
}

/// At most one batch per socket. A partial write advances only the prefix.
pub struct Outbox {
    packets: Box<[Packet]>,
    head: usize,
    end: usize,
}

impl Outbox {
    pub fn new() -> Self {
        let packets = (0..BATCH)
            .map(|_| Packet {
                bytes: [0; MAX_DATAGRAM_LEN],
                len: 0,
                dst: SocketAddr::from(([0; 4], 0)),
                owner: 0,
                id: 0,
                expires: 0,
            })
            .collect();
        Self {
            packets,
            head: 0,
            end: 0,
        }
    }

    pub fn slot(&mut self) -> &mut Packet {
        &mut self.packets[self.end]
    }
    pub fn advance(&mut self) {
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

    /// Hands the queued datagrams to `submit`, oldest first.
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
        mut submit: impl FnMut(&[Packet]) -> Result<usize, SubmitError>,
        mut account: impl FnMut(&Packet, bool),
    ) -> io::Result<bool> {
        let mut refused: Option<io::Error> = None;
        // Retire expired writes anywhere in a blocked batch, keeping FIFO order.
        if self.head < self.end && self.deadline().is_some_and(|t| t <= now) {
            let mut keep = self.head;
            for i in self.head..self.end {
                if self.packets[i].expires <= now {
                    account(&self.packets[i], false);
                } else {
                    if keep != i {
                        self.packets.swap(keep, i);
                    }
                    keep += 1;
                }
            }
            self.end = keep;
        }
        while self.head < self.end {
            let pending = &self.packets[self.head..self.end];
            match submit(pending) {
                Ok(0) => return refused.map_or(Ok(false), Err),
                Ok(n) => {
                    for p in &pending[..n] {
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
        self.end = 0;
        self.head = 0;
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
    #[test]
    fn permanent_error_drops_only_the_failed_packet() {
        let mut q = Outbox::new();
        for id in 1..=5 {
            q.slot().id = id;
            q.slot().expires = 10;
            q.advance();
        }
        // Packets 1 and 3 go to a destination the kernel refuses; the
        // rest are sent in the same flush call.
        let mut outcomes = Vec::new();
        let mut calls = 0;
        let error = q
            .flush(
                1,
                |packets| {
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
        assert!(q.flush(2, |_| panic!("nothing to send"), |_, _| ()).unwrap());
    }

    /// Handshake datagrams are best effort: a refused one is dropped and
    /// accounted, but only a refused session datagram is an error.
    #[test]
    fn refused_packet_without_a_session_is_not_an_error() {
        let mut q = Outbox::new();
        for id in 1..=4 {
            let p = q.slot();
            p.id = id;
            p.owner = if id == 3 { 7 } else { NO_OWNER };
            p.expires = 10;
            q.advance();
        }
        let mut outcomes = Vec::new();
        // Packets 1 and 2 (no session) are refused: no error.
        let refuse = |upto: u32| {
            move |packets: &[Packet]| {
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
            let p = q.slot();
            p.id = id;
            p.owner = if id == 2 { 7 } else { NO_OWNER };
            p.expires = 10;
            q.advance();
        }
        let error = q
            .flush(
                1,
                |_| {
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
            q.slot().id = id;
            q.slot().expires = 10;
            q.advance();
        }
        let mut outcomes = Vec::new();
        let error = q
            .flush(
                1,
                |packets| match packets[0].id {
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
            .flush(2, |packets| Ok(packets.len()), |p, sent| outcomes
                .push((p.id, sent)))
            .unwrap());
        assert_eq!(outcomes, [(1, false), (2, true), (3, true)]);
    }

    #[test]
    fn partial_send_retries_suffix_and_expires_individually() {
        let mut q = Outbox::new();
        for id in 0..4 {
            let p = q.slot();
            p.id = id;
            p.expires = if id == 2 { 5 } else { 10 };
            q.advance();
        }
        let mut outcomes = Vec::new();
        assert!(!q
            .flush(
                1,
                |p| if p[0].id == 0 {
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
                |p| {
                    assert_eq!((p[0].id, p[1].id), (1, 3));
                    Ok(2)
                },
                |p, s| outcomes.push((p.id, s))
            )
            .unwrap());
        assert_eq!(outcomes, [(0, true), (2, false), (1, true), (3, true)]);
        assert!(q.deadline().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn transient_enobufs_does_not_drop_packet() {
        let mut q = Outbox::new();
        q.slot().id = 7;
        q.slot().expires = 100;
        q.advance();
        let mut outcomes = Vec::new();
        let flushed = q
            .flush(
                10,
                |_| Err(fail(io::Error::from_raw_os_error(libc::ENOBUFS))),
                |p, ok| outcomes.push((p.id, ok)),
            )
            .expect("ENOBUFS must be treated as transient backpressure");
        assert!(!flushed);
        assert!(outcomes.is_empty());
        assert!(!q.is_empty());
        assert!(q
            .flush(20, |_| Ok(1), |p, ok| outcomes.push((p.id, ok)))
            .unwrap());
        assert_eq!(outcomes, [(7, true)]);
    }

    fn pkt(dst: SocketAddr, len: usize, tag: u8) -> Packet {
        let mut p = Packet {
            bytes: [0; MAX_DATAGRAM_LEN],
            len,
            dst,
            owner: 0,
            id: 0,
            expires: u64::MAX,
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
        let mk = |spec: &[(SocketAddr, usize)]| -> Vec<Packet> {
            spec.iter().map(|&(d, l)| pkt(d, l, 0)).collect()
        };
        // Equal sizes, then a shorter tail closes the train.
        let q = mk(&[(a, 1200), (a, 1200), (a, 1200), (a, 700), (a, 700)]);
        assert_eq!(train_len(&q), 4);
        assert_eq!(train_len(&q[3..]), 2);
        // A longer packet can never join.
        assert_eq!(train_len(&mk(&[(a, 700), (a, 1200)])), 1);
        // Another destination ends the run.
        assert_eq!(train_len(&mk(&[(a, 900), (a, 900), (b, 900)])), 2);
        // A single packet is a train of one.
        assert_eq!(train_len(&mk(&[(a, 900)])), 1);
        // Another connection id (bytes 4..8) ends the run too.
        let mut two = mk(&[(a, 900); 6]);
        for p in &mut two[4..] {
            p.bytes[4..8].copy_from_slice(&7u32.to_be_bytes());
        }
        assert_eq!(train_len(&two), 4);
        assert_eq!(train_len(&two[4..]), 2);
        // Connection id 0 (a ClientHello): never part of a train, as the
        // first datagram or as a later one.
        let mut hellos = mk(&[(a, 1200); 5]);
        for p in &mut hellos[..3] {
            p.bytes[4..8].fill(0);
        }
        assert_eq!(train_len(&hellos), 1);
        assert_eq!(train_len(&hellos[2..]), 1);
        assert_eq!(train_len(&hellos[3..]), 2);
        let mut mixed = mk(&[(a, 1200); 3]);
        mixed[2].bytes[4..8].fill(0);
        assert_eq!(train_len(&mixed), 2);
        // Segment limit.
        let many = mk(&[(a, 100); 80]);
        assert_eq!(train_len(&many), GSO_MAX_SEGMENTS);
        // Byte limit: only whole datagrams within 65,507 bytes.
        let big = mk(&[(a, MAX_DATAGRAM_LEN); 64]);
        let n = train_len(&big);
        assert_eq!(n, GSO_MAX_BYTES / MAX_DATAGRAM_LEN);
        assert!(n * MAX_DATAGRAM_LEN <= GSO_MAX_BYTES);
        // The short tail must respect the byte limit too.
        let mut edge = mk(&[(a, 1489); 43]);
        edge.push(pkt(a, 1480, 0));
        edge.push(pkt(a, 1480, 0));
        assert_eq!(train_len(&edge), 44);
        assert!(43 * 1489 + 1480 <= GSO_MAX_BYTES);
        let mut over = mk(&[(a, 1500); 43]);
        over.push(pkt(a, 1008, 0));
        assert_eq!(train_len(&over), 43);
        assert!(43 * 1500 + 1008 > GSO_MAX_BYTES);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod linux_gso {
        use super::super::linux::GSO_DENY_MAX;
        use super::*;
        use std::time::Duration;

        fn sink() -> (std::net::UdpSocket, SocketAddr) {
            let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            let a = s.local_addr().unwrap();
            (s, a)
        }

        fn sender(gso: bool) -> (mio::net::UdpSocket, Box<Sender>) {
            let sock = mio::net::UdpSocket::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let mut tx = Box::new(Sender::new());
            assert!(Sender::probe_gso(&sock), "kernel lacks UDP_SEGMENT");
            tx.set_gso(gso);
            (sock, tx)
        }

        /// Reads `want.len()` datagrams and checks each one's exact bytes.
        fn expect(rx: &std::net::UdpSocket, want: &[&Packet]) {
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

        fn send_all(tx: &mut Sender, sock: &mio::net::UdpSocket, q: &[Packet]) {
            let mut off = 0;
            while off < q.len() {
                off += tx.submit(sock, &q[off..], 0).expect("send");
            }
        }

        #[test]
        fn trains_do_not_mix_connection_ids() {
            let (rx, a) = sink();
            let (sock, mut tx) = sender(true);
            let mut q: Vec<Packet> = (0..9).map(|i| pkt(a, 1000, i)).collect();
            for (i, p) in q.iter_mut().enumerate() {
                p.bytes[4..8].copy_from_slice(&(10 + i as u32 / 3).to_be_bytes());
            }
            assert_eq!(tx.submit(&sock, &q, 0).unwrap(), q.len());
            assert_eq!(tx.last_plan, [3, 3, 3]);
            expect(&rx, &q.iter().collect::<Vec<_>>());
        }

        /// ClientHellos of several sessions (connection id 0, same size,
        /// same destination) leave as one message each, in one syscall.
        #[test]
        fn hellos_never_share_a_train() {
            let (rx, a) = sink();
            let (sock, mut tx) = sender(true);
            let mut q: Vec<Packet> = (0..6).map(|i| pkt(a, 1200, i)).collect();
            for p in &mut q[..4] {
                p.bytes[4..8].fill(0);
            }
            assert_eq!(tx.submit(&sock, &q, 0).unwrap(), q.len());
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
            assert_eq!(tx.submit(&sock, &q, 0).unwrap(), q.len());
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
            let small: Vec<Packet> = (0..BATCH).map(|i| pkt(a, 100, i as u8)).collect();
            assert_eq!(tx.submit(&sock, &small, 0).unwrap(), BATCH);
            assert_eq!(tx.last_plan, [64]);
            expect(&rx, &small.iter().collect::<Vec<_>>());
            // 64 full-size datagrams: the 65,507-byte limit splits them.
            let big: Vec<Packet> = (0..BATCH)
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
            let q: Vec<Packet> = (0..5).map(|i| pkt(a, 800, i)).collect();
            assert_eq!(tx.submit(&sock, &q, 0).unwrap(), 5);
            assert_eq!(tx.last_plan, [1, 1, 1, 1, 1]);
            assert_eq!(tx.stats.gso_trains, 0);
            expect(&rx, &q.iter().collect::<Vec<_>>());
        }

        /// `SO_NO_CHECK` makes the kernel refuse `UDP_SEGMENT` with a real
        /// EINVAL while plain datagrams still go out: the path the engine
        /// takes on a device without checksum offload or behind IPsec.
        fn no_checksum(sock: &mio::net::UdpSocket) {
            use std::os::fd::AsRawFd;
            let one: libc::c_int = 1;
            // SAFETY: plain setsockopt with a live int.
            let rc = unsafe {
                libc::setsockopt(
                    sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NO_CHECK,
                    std::ptr::from_ref(&one).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            assert_eq!(rc, 0);
        }

        /// A sink on its own loopback host address (refusals are
        /// remembered per host).
        fn sink_on(host: usize) -> (std::net::UdpSocket, SocketAddr) {
            let s = std::net::UdpSocket::bind(format!("127.0.1.{host}:0")).unwrap();
            s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            let a = s.local_addr().unwrap();
            (s, a)
        }

        #[test]
        fn rejected_train_is_resent_singly_and_gso_backs_off() {
            let (sock, mut tx) = sender(true);
            no_checksum(&sock);
            let sinks: Vec<_> = (1..=GSO_DENY_MAX + 2).map(sink_on).collect();
            for (k, (rx, a)) in sinks.iter().enumerate() {
                let q: Vec<Packet> = (0..4).map(|i| pkt(*a, 600, (k * 4 + i) as u8)).collect();
                // First send to this host: the train is refused, the same
                // call resends all four datagrams singly.
                assert_eq!(tx.submit(&sock, &q, 0).unwrap(), 4, "destination {k}");
                assert_eq!(tx.last_plan, [1, 1, 1, 1]);
                expect(rx, &q.iter().collect::<Vec<_>>());
                if k < GSO_DENY_MAX {
                    assert_eq!(tx.stats.gso_rejects, k as u64 + 1);
                    assert!(tx.gso(), "one bad destination must not disable GSO");
                    // Second send: no train is even attempted, to this
                    // port or another one on the same host.
                    let before = tx.stats.syscalls;
                    assert_eq!(tx.submit(&sock, &q, 0).unwrap(), 4);
                    assert_eq!(tx.stats.syscalls, before + 1);
                    assert_eq!(tx.stats.gso_rejects, k as u64 + 1);
                    expect(rx, &q.iter().collect::<Vec<_>>());
                    let other = std::net::UdpSocket::bind((a.ip(), 0)).unwrap();
                    other.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                    let q2: Vec<Packet> = (0..3)
                        .map(|i| pkt(other.local_addr().unwrap(), 600, i))
                        .collect();
                    assert_eq!(tx.submit(&sock, &q2, 0).unwrap(), 3);
                    assert_eq!(tx.stats.syscalls, before + 2);
                    expect(&other, &q2.iter().collect::<Vec<_>>());
                }
            }
            // More refusing hosts than the deny list holds: off for all.
            assert!(!tx.gso());
            assert_eq!(tx.stats.gso_rejects, GSO_DENY_MAX as u64 + 1);
            assert_eq!(tx.stats.gso_trains, 0);
        }

        /// A refusal is remembered for `GSO_RETRY_US`, per host and for the
        /// whole socket, then a train is tried again.
        #[test]
        fn gso_refusals_lapse_and_trains_are_tried_again() {
            use super::super::linux::GSO_RETRY_US;
            let (sock, mut tx) = sender(true);
            no_checksum(&sock);
            let (rx, a) = sink_on(1);
            let q: Vec<Packet> = (0..4).map(|i| pkt(a, 600, i)).collect();
            let t0 = 1_000;
            assert_eq!(tx.submit(&sock, &q, t0).unwrap(), 4);
            assert_eq!((tx.stats.gso_rejects, tx.stats.syscalls), (1, 2));
            // Remembered: one syscall, no train attempted.
            assert_eq!(tx.submit(&sock, &q, t0 + GSO_RETRY_US - 1).unwrap(), 4);
            assert_eq!((tx.stats.gso_rejects, tx.stats.syscalls), (1, 3));
            // Lapsed: the train is tried (and refused) again.
            assert_eq!(tx.submit(&sock, &q, t0 + GSO_RETRY_US).unwrap(), 4);
            assert_eq!((tx.stats.gso_rejects, tx.stats.syscalls), (2, 5));
            expect(&rx, &q.iter().chain(&q).chain(&q).collect::<Vec<_>>());
            // Fill the list: trains go off for the socket, then come back.
            let t1 = t0 + GSO_RETRY_US;
            let sinks: Vec<_> = (2..=GSO_DENY_MAX + 1).map(sink_on).collect();
            for (_, a) in &sinks {
                let q: Vec<Packet> = (0..2).map(|i| pkt(*a, 600, i)).collect();
                assert_eq!(tx.submit(&sock, &q, t1).unwrap(), 2);
            }
            assert!(!tx.gso());
            let before = tx.stats;
            let (rx9, a9) = sink_on(GSO_DENY_MAX + 2);
            let q9: Vec<Packet> = (0..4).map(|i| pkt(a9, 600, i)).collect();
            assert_eq!(tx.submit(&sock, &q9, t1 + 5).unwrap(), 4);
            assert_eq!(tx.stats.syscalls, before.syscalls + 1, "no train while off");
            assert!(!tx.gso());
            // The path is fine again when the period ends (checksums back
            // on): trains flow.
            use std::os::fd::AsRawFd;
            let zero: libc::c_int = 0;
            // SAFETY: plain setsockopt with a live int.
            let rc = unsafe {
                libc::setsockopt(
                    sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NO_CHECK,
                    std::ptr::from_ref(&zero).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            assert_eq!(rc, 0);
            assert_eq!(tx.submit(&sock, &q9, t1 + GSO_RETRY_US).unwrap(), 4);
            assert!(tx.gso());
            assert_eq!(tx.last_plan, [4]);
            assert_eq!(tx.stats.gso_trains, 1);
            assert_eq!(tx.stats.gso_rejects, before.gso_rejects);
            expect(&rx9, &q9.iter().chain(&q9).collect::<Vec<_>>());
            // And to the first host too: its entry went with the list.
            assert_eq!(tx.submit(&sock, &q, t1 + GSO_RETRY_US).unwrap(), 4);
            assert_eq!(tx.last_plan, [4]);
            expect(&rx, &q.iter().collect::<Vec<_>>());
        }

        /// The busy-poll option sets `SO_BUSY_POLL` and nothing else.
        #[test]
        fn busy_poll_option_leaves_interrupt_deferral_alone() {
            use std::os::fd::AsRawFd;
            let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let fd = sock.as_raw_fd();
            let prefer = || {
                let mut value: libc::c_int = -1;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                // SAFETY: `value` and `len` are live and `len` is `value`'s size.
                let rc = unsafe {
                    libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_PREFER_BUSY_POLL,
                        (&raw mut value).cast(),
                        &raw mut len,
                    )
                };
                (rc == 0).then_some(value)
            };
            let before = prefer();
            if crate::batch::set_busy_poll(fd, 50).is_err() {
                println!("skipped: SO_BUSY_POLL not permitted here");
                return;
            }
            assert_eq!(crate::batch::busy_poll(fd), 50);
            assert_eq!(prefer(), before);
            assert!(before.is_none_or(|v| v == 0));
        }

        #[test]
        fn failing_destination_is_not_a_gso_rejection() {
            let (sock, mut tx) = sender(true);
            // Port 0 is not a valid destination: EINVAL for the train and
            // for a single datagram alike. More such hosts than the deny
            // list holds must leave GSO untouched.
            for k in 1..=GSO_DENY_MAX + 2 {
                let bad: SocketAddr = format!("127.0.2.{k}:0").parse().unwrap();
                let mut q: Vec<Packet> = (0..3).map(|i| pkt(bad, 500, i)).collect();
                q.push(pkt(bad, 200, 9));
                let before = tx.stats.syscalls;
                let e = tx.submit(&sock, &q, 0).unwrap_err();
                assert_eq!(e.error.raw_os_error(), Some(libc::EINVAL));
                // The train, then one plain datagram: two calls, and the
                // error covers the datagrams of the first one's size.
                assert_eq!(tx.stats.syscalls, before + 2);
                assert_eq!(e.failed, 3);
                // The shorter last one is tried on its own.
                let e = tx.submit(&sock, &q[3..], 0).unwrap_err();
                assert_eq!(e.failed, 1);
                assert_eq!(tx.stats.gso_rejects, 0);
                assert!(tx.gso());
            }
            assert_eq!(tx.stats.packets, 0);
            // A healthy destination on a host that failed before: a train.
            let rx = std::net::UdpSocket::bind("127.0.2.1:0").unwrap();
            rx.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            let q: Vec<Packet> = (0..5).map(|i| pkt(rx.local_addr().unwrap(), 700, i)).collect();
            assert_eq!(tx.submit(&sock, &q, 0).unwrap(), 5);
            assert_eq!(tx.last_plan, [5]);
            assert_eq!(tx.stats.gso_trains, 1);
            expect(&rx, &q.iter().collect::<Vec<_>>());
        }
    }
}
