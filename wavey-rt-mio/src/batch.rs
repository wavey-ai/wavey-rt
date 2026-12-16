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

    pub struct SendBatch {
        slab: Vec<u8>,
        lens: [usize; BATCH],
        addrs: [libc::sockaddr_storage; BATCH],
        addr_lens: [libc::socklen_t; BATCH],
        iovs: [libc::iovec; BATCH],
        hdrs: [libc::mmsghdr; BATCH],
        count: usize,
    }

    // SAFETY: `SendBatch` exclusively owns its `slab`, `iovs`, `addrs`, and
    // `hdrs` and re-pins every internal raw pointer on every `flush()` call.
    unsafe impl Send for SendBatch {}

    impl SendBatch {
        pub fn new() -> Self {
            Self {
                slab: vec![0u8; BATCH * SLOT_BYTES],
                lens: [0; BATCH],
                addrs: unsafe { mem::zeroed() },
                addr_lens: [0; BATCH],
                iovs: [libc::iovec {
                    iov_base: std::ptr::null_mut(),
                    iov_len: 0,
                }; BATCH],
                hdrs: unsafe { mem::zeroed() },
                count: 0,
            }
        }

        #[inline]
        pub fn len(&self) -> usize {
            self.count
        }

        #[inline]
        pub fn is_full(&self) -> bool {
            self.count >= BATCH
        }

        /// Returns a writable staging slice for the next datagram. Call
        /// [`commit`](Self::commit) once written.
        #[inline]
        pub fn next_slot(&mut self) -> Option<&mut [u8]> {
            if self.count >= BATCH {
                return None;
            }
            let start = self.count * SLOT_BYTES;
            Some(&mut self.slab[start..start + SLOT_BYTES])
        }

        #[inline]
        pub fn commit(&mut self, len: usize, dst: SocketAddr) {
            let i = self.count;
            self.lens[i] = len.min(SLOT_BYTES);
            let (st, slen) = addr_to_storage(dst);
            self.addrs[i] = st;
            self.addr_lens[i] = slen;
            self.count += 1;
        }

        /// Flushes all staged datagrams in one `sendmmsg(MSG_DONTWAIT)`.
        pub fn flush(&mut self, fd: RawFd) -> io::Result<usize> {
            if self.count == 0 {
                return Ok(0);
            }
            let n = self.count;
            let base = self.slab.as_mut_ptr();
            for i in 0..n {
                self.iovs[i] = libc::iovec {
                    iov_base: unsafe { base.add(i * SLOT_BYTES) as *mut libc::c_void },
                    iov_len: self.lens[i],
                };
                self.hdrs[i].msg_hdr.msg_name =
                    (&mut self.addrs[i] as *mut libc::sockaddr_storage) as *mut libc::c_void;
                self.hdrs[i].msg_hdr.msg_namelen = self.addr_lens[i];
                self.hdrs[i].msg_hdr.msg_iov = &mut self.iovs[i] as *mut libc::iovec;
                self.hdrs[i].msg_hdr.msg_iovlen = 1;
                self.hdrs[i].msg_hdr.msg_control = std::ptr::null_mut();
                self.hdrs[i].msg_hdr.msg_controllen = 0;
                self.hdrs[i].msg_hdr.msg_flags = 0;
                self.hdrs[i].msg_len = 0;
            }
            let mut sent_total = 0usize;
            while sent_total < n {
                let res = unsafe {
                    libc::sendmmsg(
                        fd,
                        self.hdrs.as_mut_ptr().add(sent_total),
                        (n - sent_total) as libc::c_uint,
                        libc::MSG_DONTWAIT,
                    )
                };
                if res < 0 {
                    let err = io::Error::last_os_error();
                    self.count = 0;
                    if err.kind() == io::ErrorKind::WouldBlock {
                        return Ok(sent_total);
                    }
                    return Err(err);
                }
                if res == 0 {
                    break;
                }
                sent_total += res as usize;
            }
            self.count = 0;
            Ok(sent_total)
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
pub use linux::{RecvBatch, SendBatch, BATCH};
