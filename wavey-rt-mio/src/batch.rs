//! High-throughput Linux `recvmmsg(64)` / `sendmmsg(64)` batching using direct
//! `libc` pre-initialized `mmsghdr`/`iovec`/`sockaddr_storage` arrays (zero
//! per-call heap allocation, zero wrapper overhead).

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux {
    use std::io;
    use std::mem::{self, MaybeUninit};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
    use std::os::fd::RawFd;
    use wavey_rt_core::session::MAX_DATAGRAM_LEN;

    pub const BATCH: usize = 64;
    pub const SLOT_BYTES: usize = MAX_DATAGRAM_LEN + 64;

    pub struct RecvBatch {
        slab: Vec<u8>,
        iovs: [libc::iovec; BATCH],
        addrs: [libc::sockaddr_storage; BATCH],
        hdrs: [libc::mmsghdr; BATCH],
    }

    // SAFETY: `RecvBatch` exclusively owns its `slab`, `iovs`, `addrs`, and
    // `hdrs` and re-pins every internal raw pointer on every `fill()` call.
    unsafe impl Send for RecvBatch {}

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
            }
        }

        /// Receives up to [`BATCH`] datagrams into the internal slab in one
        /// `recvmmsg(MSG_DONTWAIT)`. Access each datagram via [`item_mut`](Self::item_mut).
        pub fn fill(&mut self, fd: RawFd) -> io::Result<usize> {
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
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    return Ok(0);
                }
                return Err(err);
            }
            Ok((n as usize).min(BATCH))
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

    /// Scratch for one system call. The shared queue owns all payloads.
    pub struct Sender {
        addrs: [libc::sockaddr_storage; BATCH],
        iovs: [libc::iovec; BATCH],
        hdrs: [libc::mmsghdr; BATCH],
    }
    // SAFETY: submit rewrites every pointer before the synchronous syscall.
    unsafe impl Send for Sender {}
    impl Sender {
        pub fn new() -> Self {
            // SAFETY: zeroed sockaddr, iovec and message headers are valid.
            unsafe { mem::zeroed() }
        }
        pub fn submit(
            &mut self,
            socket: &mio::net::UdpSocket,
            packets: &[super::Packet],
        ) -> io::Result<usize> {
            use std::os::fd::AsRawFd;
            for (i, p) in packets.iter().enumerate() {
                let (addr, len) = addr_to_storage(p.dst);
                self.addrs[i] = addr;
                self.iovs[i] = libc::iovec {
                    iov_base: p.bytes.as_ptr().cast_mut().cast(),
                    iov_len: p.len,
                };
                let h = &mut self.hdrs[i].msg_hdr;
                h.msg_name = std::ptr::from_mut(&mut self.addrs[i]).cast();
                h.msg_namelen = len;
                h.msg_iov = &mut self.iovs[i];
                h.msg_iovlen = 1;
                self.hdrs[i].msg_len = 0;
            }
            // SAFETY: each descriptor borrows a live packet until sendmmsg returns.
            let n = unsafe {
                libc::sendmmsg(
                    socket.as_raw_fd(),
                    self.hdrs.as_mut_ptr(),
                    packets.len() as _,
                    libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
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
pub use linux::{RecvBatch, Sender, BATCH};

use std::{io, net::SocketAddr};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub const BATCH: usize = 64;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub struct Sender;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl Sender {
    pub fn new() -> Self {
        Self
    }
    pub fn submit(
        &mut self,
        socket: &mio::net::UdpSocket,
        packets: &[Packet],
    ) -> io::Result<usize> {
        let p = &packets[0];
        socket.send_to(&p.bytes[..p.len], p.dst).map(|_| 1)
    }
}

/// The queue of the outgoing interface is full. Other interfaces can still
/// accept packets.
#[inline]
fn is_queue_full(_e: &io::Error) -> bool {
    #[cfg(unix)]
    return _e.raw_os_error() == Some(libc::ENOBUFS);
    #[cfg(not(unix))]
    false
}

/// Packets that wait for a full interface queue.
const MAX_HELD: usize = 256;

#[derive(Clone)]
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
    /// Packets to destinations with a full interface queue, in send order.
    held: Vec<Packet>,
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
            held: Vec::new(),
        }
    }

    pub fn slot(&mut self) -> &mut Packet {
        &mut self.packets[self.end]
    }
    pub fn advance(&mut self) {
        self.end += 1;
    }
    pub fn is_empty(&self) -> bool {
        self.head == self.end && self.held.is_empty()
    }
    /// The socket accepts no packet for any destination.
    pub fn is_blocked(&self) -> bool {
        self.head != self.end
    }
    pub fn has_held(&self) -> bool {
        !self.held.is_empty()
    }
    /// Packets of `owner` wait for a full interface queue.
    pub fn holds(&self, owner: usize) -> bool {
        self.held.iter().any(|p| p.owner == owner)
    }
    pub fn full(&self) -> bool {
        self.end == BATCH
    }
    pub fn deadline(&self) -> Option<u64> {
        self.packets[self.head..self.end]
            .iter()
            .chain(&self.held)
            .map(|p| p.expires)
            .min()
    }

    /// Sends the packets. Returns true when none is left. A full interface
    /// queue delays only the packets to its destinations.
    ///
    /// After an error, the failed packet is gone and the last call of
    /// `account` names it. Call `flush` again for the other packets.
    pub fn flush(
        &mut self,
        now: u64,
        mut submit: impl FnMut(&[Packet]) -> io::Result<usize>,
        mut account: impl FnMut(&Packet, bool),
    ) -> io::Result<bool> {
        // Retire expired writes anywhere in a blocked batch, keeping FIFO order.
        if self.deadline().is_some_and(|t| t <= now) {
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
            self.held.retain(|p| {
                let keep = p.expires > now;
                if !keep {
                    account(p, false);
                }
                keep
            });
        }
        // One attempt for each destination that waits.
        let mut full = Vec::new();
        let mut i = 0;
        while i < self.held.len() {
            if full.contains(&self.held[i].dst) {
                i += 1;
                continue;
            }
            match submit(&self.held[i..=i]) {
                Ok(0) => return Ok(false),
                Ok(_) => account(&self.held.remove(i), true),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) if is_queue_full(&e) => full.push(self.held[i].dst),
                Err(e) => {
                    account(&self.held.remove(i), false);
                    return Err(e);
                }
            }
        }
        while self.head < self.end {
            let pending = &self.packets[self.head..self.end];
            match submit(pending) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    for p in &pending[..n] {
                        account(p, true);
                    }
                    self.head += n;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) if is_queue_full(&e) => {
                    // Later packets to this destination keep their order.
                    let dst = pending[0].dst;
                    let mut keep = self.head;
                    for i in self.head..self.end {
                        if self.packets[i].dst != dst {
                            self.packets.swap(keep, i);
                            keep += 1;
                        } else if self.held.len() < MAX_HELD {
                            self.held.push(self.packets[i].clone());
                        } else {
                            account(&self.packets[i], false);
                        }
                    }
                    self.end = keep;
                }
                Err(e) => {
                    account(&pending[0], false);
                    self.head += 1;
                    return Err(e);
                }
            }
        }
        self.end = 0;
        self.head = 0;
        Ok(self.held.is_empty())
    }

    pub fn cancel(&mut self, owner: usize) {
        for p in self.packets[self.head..self.end]
            .iter_mut()
            .chain(&mut self.held)
        {
            if p.owner == owner {
                p.expires = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn permanent_error_drops_only_the_failed_packet() {
        let mut q = Outbox::new();
        for id in 1..=2 {
            q.slot().id = id;
            q.slot().expires = 10;
            q.advance();
        }
        let mut outcomes = Vec::new();
        let error = q
            .flush(
                1,
                |_| Err(io::ErrorKind::InvalidInput.into()),
                |p, sent| outcomes.push((p.id, sent)),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!q.is_empty());
        assert!(q
            .flush(
                2,
                |packets| Ok(packets.len()),
                |p, sent| outcomes.push((p.id, sent))
            )
            .unwrap());
        assert!(q.is_empty());
        assert_eq!(outcomes, [(1, false), (2, true)]);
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
                    Err(io::ErrorKind::WouldBlock.into())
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
                |_| Err(io::Error::from_raw_os_error(libc::ENOBUFS)),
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

    /// The interface queue of one destination is full. Packets to other
    /// destinations leave in the same pass.
    #[cfg(unix)]
    #[test]
    fn a_full_queue_of_one_destination_does_not_hold_the_others() {
        let addr = |port| SocketAddr::from(([127, 0, 0, 1], port));
        let mut q = Outbox::new();
        for id in 0..6 {
            let p = q.slot();
            p.id = id;
            p.dst = addr(1 + (id % 2) as u16);
            p.expires = 1_000;
            q.advance();
        }
        let mut outcomes = Vec::new();
        let done = q
            .flush(
                1,
                |p| {
                    if p[0].dst == addr(1) {
                        Err(io::Error::from_raw_os_error(libc::ENOBUFS))
                    } else {
                        Ok(1)
                    }
                },
                |p, s| outcomes.push((p.id, s)),
            )
            .unwrap();
        assert!(!done);
        assert_eq!(outcomes, [(1, true), (3, true), (5, true)]);
        assert!(!q.is_empty());
        assert!(q
            .flush(2, |_| Ok(1), |p, s| outcomes.push((p.id, s)))
            .unwrap());
        assert_eq!(outcomes[3..], [(0, true), (2, true), (4, true)]);
    }
}
