//! Real-UDP WAN benchmark & cut-through relay CLI for Rust `wavey-rt`
//! (`wan-tx`, `wan-rx`, `wan-relay`).
//!
//! 100% wire-compatible and AES-256-GCM-compatible with `wavey-rt-blood/wan_lab.blood`,
//! using Linux `recvmmsg(64)` / `sendmmsg(64)` batching + `mio` + `poll_deadline`
//! so the Rust baseline runs at full production speed!

use mio::{Events, Interest, Poll, Token};
use socket2::{Domain, Protocol, Socket, Type};
use std::env;
use std::fs;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, COMMON_HDR_LEN};
use wavey_rt_core::{
    DeliveryMode, FecMode, Priority, Session, SessionConfig, SessionCrypto,
    DEFAULT_MTU_PAYLOAD as MTU,
};
use wavey_rt_mio::poll_deadline;

const BUF_BYTES: usize = 32 * 1024 * 1024;

fn arg_str(args: &[String], flag: &str, def: &str) -> String {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| def.to_string())
}

fn arg_u64(args: &[String], flag: &str, def: u64) -> u64 {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(def)
}

fn arg_f64(args: &[String], flag: &str, def: f64) -> f64 {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(def)
}

fn parse_mode(s: &str) -> DeliveryMode {
    match s {
        "immediate" => DeliveryMode::Immediate,
        "auto" => DeliveryMode::Auto,
        _ => DeliveryMode::Tsbpd,
    }
}

fn parse_fec(s: &str) -> FecMode {
    match s {
        "off" => FecMode::Off,
        _ => FecMode::Adaptive,
    }
}

fn make_lab_crypto(is_tx: bool, enabled: bool) -> Option<SessionCrypto> {
    if !enabled {
        return None;
    }
    let k_tx = [0x11u8; 32];
    let k_rx = [0x22u8; 32];
    if is_tx {
        Some(SessionCrypto::from_keys(k_tx, k_rx))
    } else {
        Some(SessionCrypto::from_keys(k_rx, k_tx))
    }
}

fn read_proc_cpu_ms() -> f64 {
    let Ok(s) = fs::read_to_string("/proc/self/stat") else {
        return 0.0;
    };
    let Some(rp) = s.rfind(')') else { return 0.0 };
    let fields: Vec<&str> = s[rp + 2..].split_whitespace().collect();
    let ut: u64 = fields.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
    let st: u64 = fields.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
    (ut + st) as f64 * 10.0
}

fn rss_mb() -> f64 {
    let Ok(s) = fs::read_to_string("/proc/self/status") else {
        return 0.0;
    };
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            if let Some(kb) = rest.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()) {
                return kb / 1024.0;
            }
        }
    }
    0.0
}

fn bind_udp(addr: SocketAddr) -> mio::net::UdpSocket {
    let dom = if addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let sock = Socket::new(dom, Type::DGRAM, Some(Protocol::UDP)).expect("socket");
    let _ = sock.set_reuse_address(true);
    for sz in [BUF_BYTES, 16 * 1024 * 1024, 8 * 1024 * 1024, 4 * 1024 * 1024] {
        if sock.set_recv_buffer_size(sz).is_ok() {
            break;
        }
    }
    for sz in [BUF_BYTES, 16 * 1024 * 1024, 8 * 1024 * 1024, 4 * 1024 * 1024] {
        if sock.set_send_buffer_size(sz).is_ok() {
            break;
        }
    }
    sock.set_nonblocking(true).expect("nonblocking");
    sock.bind(&addr.into()).expect("bind");
    let std_sock: std::net::UdpSocket = sock.into();
    mio::net::UdpSocket::from_std(std_sock)
}

#[inline]
fn stamp(frame: &mut [u8], fid: u32) {
    for (idx, part) in frame.chunks_mut(MTU).enumerate() {
        let id = (u64::from(fid) << 16) | idx as u64;
        for (dst, byte) in part.iter_mut().zip(id.to_le_bytes()) {
            *dst = byte;
        }
    }
}

#[inline]
fn check_stamp(fid: u32, fidx: u16, data: &[u8]) -> bool {
    let id = (u64::from(fid) << 16) | u64::from(fidx);
    let bytes = id.to_le_bytes();
    let lim = 8.min(data.len());
    data[..lim] == bytes[..lim]
}

#[cfg(target_os = "linux")]
const UDP_SEGMENT_OPT: libc::c_int = 103;
#[cfg(target_os = "linux")]
const MAX_GSO_BYTES: usize = 60_000;

/// Sends `buf` on a connected socket in one `sendmsg`. With `seg != 0` the
/// kernel cuts it into datagrams of `seg` bytes (UDP GSO), asked for with a
/// `UDP_SEGMENT` control message on this one call: the socket option is never
/// touched, so a train costs one system call (it was `setsockopt` + `send`
/// whenever the segment size changed, which is every train that ends in a
/// shorter datagram or follows a single one).
#[cfg(target_os = "linux")]
fn send_train(fd: libc::c_int, buf: &[u8], seg: usize) -> bool {
    // cmsghdr (16 bytes on 64-bit) + u16 segment size, padded to 24.
    #[repr(C, align(8))]
    struct Ctl([u8; 24]);
    let mut ctl = Ctl([0u8; 24]);
    let mut iov = libc::iovec {
        iov_base: buf.as_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    // SAFETY: all-zero is a valid `msghdr`.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if seg != 0 {
        msg.msg_control = ctl.0.as_mut_ptr().cast();
        msg.msg_controllen = unsafe { libc::CMSG_SPACE(2) } as _;
        // SAFETY: `ctl` is aligned for a `cmsghdr` and holds CMSG_SPACE(2)
        // bytes, so the header and its two data bytes are in bounds.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_UDP;
            (*cmsg).cmsg_type = UDP_SEGMENT_OPT;
            (*cmsg).cmsg_len = libc::CMSG_LEN(2) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<u16>(), seg as u16);
        }
    }
    // SAFETY: `msg` points at `iov` and `ctl`, both alive across the call;
    // the kernel only reads them.
    let rc = unsafe { libc::sendmsg(fd, &msg, libc::MSG_DONTWAIT) };
    rc > 0
}

#[cfg(target_os = "linux")]
struct LinuxGsoTx {
    buf: Vec<u8>,
}

#[cfg(target_os = "linux")]
impl LinuxGsoTx {
    fn new() -> Self {
        Self {
            buf: vec![0u8; MAX_GSO_BYTES + MAX_DATAGRAM_LEN + 64],
        }
    }

    fn flush_session(
        &mut self,
        sess: &mut Session,
        now_us: u64,
        sock: &mio::net::UdpSocket,
        cur_gso: &mut i32,
        max_pkts: usize,
    ) -> (u64, u64) {
        use std::os::fd::AsRawFd;
        let fd = sock.as_raw_fd();
        let mut tot_pkts = 0u64;
        let mut tot_bytes = 0u64;
        let mut pos = 0usize;
        let mut seg_len = 0usize;
        let mut batch_pkts = 0u64;
        let mut rem = max_pkts;

        let send_buf = |buf: &[u8], n_pkts: u64, seg: usize, _cur: &mut i32| -> bool {
            send_train(fd, buf, if n_pkts > 1 { seg } else { 0 })
        };

        while rem > 0 {
            if pos + MAX_DATAGRAM_LEN > MAX_GSO_BYTES && batch_pkts > 0 {
                if !send_buf(&self.buf[..pos], batch_pkts, seg_len, cur_gso) {
                    break;
                }
                tot_pkts += batch_pkts;
                tot_bytes += pos as u64;
                pos = 0;
                seg_len = 0;
                batch_pkts = 0;
                continue;
            }
            let Some((_, wlen)) = sess.poll_transmit(now_us, &mut self.buf[pos..pos + MAX_DATAGRAM_LEN]) else {
                break;
            };
            rem -= 1;
            if batch_pkts == 0 {
                seg_len = wlen;
                pos = wlen;
                batch_pkts = 1;
            } else if wlen == seg_len {
                pos += wlen;
                batch_pkts += 1;
            } else if wlen < seg_len {
                pos += wlen;
                batch_pkts += 1;
                if !send_buf(&self.buf[..pos], batch_pkts, seg_len, cur_gso) {
                    return (tot_pkts, tot_bytes);
                }
                tot_pkts += batch_pkts;
                tot_bytes += pos as u64;
                pos = 0;
                seg_len = 0;
                batch_pkts = 0;
            } else {
                if !send_buf(&self.buf[..pos], batch_pkts, seg_len, cur_gso) {
                    return (tot_pkts, tot_bytes);
                }
                tot_pkts += batch_pkts;
                tot_bytes += pos as u64;
                self.buf.copy_within(pos..pos + wlen, 0);
                seg_len = wlen;
                pos = wlen;
                batch_pkts = 1;
            }
        }
        if batch_pkts > 0 && send_buf(&self.buf[..pos], batch_pkts, seg_len, cur_gso) {
            tot_pkts += batch_pkts;
            tot_bytes += pos as u64;
        }
        (tot_pkts, tot_bytes)
    }

    fn flush_group(
        &mut self,
        gs: &mut [Session],
        now_us: u64,
        sock: &mio::net::UdpSocket,
        cur_gso: &mut i32,
        max_per_sess: usize,
    ) -> (u64, u64) {
        use std::os::fd::AsRawFd;
        let fd = sock.as_raw_fd();
        let mut tot_pkts = 0u64;
        let mut tot_bytes = 0u64;
        let mut pos = 0usize;
        let mut seg_len = 0usize;
        let mut batch_pkts = 0u64;

        let send_buf = |buf: &[u8], n_pkts: u64, seg: usize, _cur: &mut i32| -> bool {
            send_train(fd, buf, if n_pkts > 1 { seg } else { 0 })
        };

        for sess in gs.iter_mut() {
            sess.on_timer(now_us);
            let mut rem = max_per_sess;
            while rem > 0 {
                if pos + MAX_DATAGRAM_LEN > MAX_GSO_BYTES && batch_pkts > 0 {
                    if !send_buf(&self.buf[..pos], batch_pkts, seg_len, cur_gso) {
                        return (tot_pkts, tot_bytes);
                    }
                    tot_pkts += batch_pkts;
                    tot_bytes += pos as u64;
                    pos = 0;
                    seg_len = 0;
                    batch_pkts = 0;
                    continue;
                }
                let Some((_, wlen)) = sess.poll_transmit(now_us, &mut self.buf[pos..pos + MAX_DATAGRAM_LEN]) else {
                    break;
                };
                rem -= 1;
                if batch_pkts == 0 {
                    seg_len = wlen;
                    pos = wlen;
                    batch_pkts = 1;
                } else if wlen == seg_len {
                    pos += wlen;
                    batch_pkts += 1;
                } else if wlen < seg_len {
                    pos += wlen;
                    batch_pkts += 1;
                    if !send_buf(&self.buf[..pos], batch_pkts, seg_len, cur_gso) {
                        return (tot_pkts, tot_bytes);
                    }
                    tot_pkts += batch_pkts;
                    tot_bytes += pos as u64;
                    pos = 0;
                    seg_len = 0;
                    batch_pkts = 0;
                } else {
                    if !send_buf(&self.buf[..pos], batch_pkts, seg_len, cur_gso) {
                        return (tot_pkts, tot_bytes);
                    }
                    tot_pkts += batch_pkts;
                    tot_bytes += pos as u64;
                    self.buf.copy_within(pos..pos + wlen, 0);
                    seg_len = wlen;
                    pos = wlen;
                    batch_pkts = 1;
                }
            }
        }
        if batch_pkts > 0 && send_buf(&self.buf[..pos], batch_pkts, seg_len, cur_gso) {
            tot_pkts += batch_pkts;
            tot_bytes += pos as u64;
        }
        (tot_pkts, tot_bytes)
    }
}

// Fast Linux recvmmsg(64) batch helper: initializes descriptors once and resets
// only `0..last_cnt` on subsequent calls, with `msg_name = null` when connected!
#[cfg(target_os = "linux")]
struct LinuxBatchRx {
    bufs: Vec<[u8; MAX_DATAGRAM_LEN + 64]>,
    iovs: Vec<libc::iovec>,
    addrs: Vec<libc::sockaddr_in>,
    msgs: Vec<libc::mmsghdr>,
    last_cnt: usize,
    last_connected: bool,
}

#[cfg(target_os = "linux")]
impl LinuxBatchRx {
    fn new() -> Self {
        const N: usize = 64;
        Self {
            bufs: vec![[0u8; MAX_DATAGRAM_LEN + 64]; N],
            iovs: vec![unsafe { std::mem::zeroed() }; N],
            addrs: vec![unsafe { std::mem::zeroed() }; N],
            msgs: vec![unsafe { std::mem::zeroed() }; N],
            last_cnt: N,
            last_connected: false,
        }
    }

    fn recv_batch<F>(&mut self, sock: &mio::net::UdpSocket, connected: bool, mut f: F) -> usize
    where
        F: FnMut(SocketAddr, &mut [u8]),
    {
        use std::os::fd::AsRawFd;
        const N: usize = 64;
        let reset_n = if connected != self.last_connected {
            self.last_connected = connected;
            N
        } else {
            self.last_cnt
        };
        for i in 0..reset_n {
            self.iovs[i].iov_base = self.bufs[i].as_mut_ptr() as *mut libc::c_void;
            self.iovs[i].iov_len = MAX_DATAGRAM_LEN + 64;
            if connected {
                self.msgs[i].msg_hdr.msg_name = std::ptr::null_mut();
                self.msgs[i].msg_hdr.msg_namelen = 0;
            } else {
                self.msgs[i].msg_hdr.msg_name =
                    &mut self.addrs[i] as *mut libc::sockaddr_in as *mut libc::c_void;
                self.msgs[i].msg_hdr.msg_namelen =
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            }
            self.msgs[i].msg_hdr.msg_iov = &mut self.iovs[i];
            self.msgs[i].msg_hdr.msg_iovlen = 1;
            self.msgs[i].msg_hdr.msg_control = std::ptr::null_mut();
            self.msgs[i].msg_hdr.msg_controllen = 0;
            self.msgs[i].msg_hdr.msg_flags = 0;
            self.msgs[i].msg_len = 0;
        }
        let n = unsafe {
            libc::recvmmsg(
                sock.as_raw_fd(),
                self.msgs.as_mut_ptr(),
                N as libc::c_uint,
                libc::MSG_DONTWAIT,
                std::ptr::null_mut(),
            )
        };
        if n <= 0 {
            self.last_cnt = 0;
            return 0;
        }
        let cnt = n as usize;
        self.last_cnt = cnt;
        let dummy = SocketAddr::from(([0, 0, 0, 0], 0));
        for i in 0..cnt {
            let len = self.msgs[i].msg_len as usize;
            let addr = if connected {
                dummy
            } else {
                let sa = self.addrs[i];
                let ip = std::net::Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr));
                let port = u16::from_be(sa.sin_port);
                SocketAddr::from((ip, port))
            };
            f(addr, &mut self.bufs[i][..len]);
        }
        cnt
    }
}

#[cfg(target_os = "linux")]
struct LinuxBatchTx {
    bufs: Vec<[u8; MAX_DATAGRAM_LEN + 64]>,
    lens: Vec<usize>,
    addrs: Vec<libc::sockaddr_in>,
    iovs: Vec<libc::iovec>,
    msgs: Vec<libc::mmsghdr>,
    count: usize,
}

#[cfg(target_os = "linux")]
impl LinuxBatchTx {
    fn new() -> Self {
        const N: usize = 64;
        Self {
            bufs: vec![[0u8; MAX_DATAGRAM_LEN + 64]; N],
            lens: vec![0; N],
            addrs: vec![unsafe { std::mem::zeroed() }; N],
            iovs: vec![unsafe { std::mem::zeroed() }; N],
            msgs: vec![unsafe { std::mem::zeroed() }; N],
            count: 0,
        }
    }

    #[inline]
    fn slot_mut(&mut self) -> Option<&mut [u8]> {
        if self.count >= 64 {
            return None;
        }
        Some(&mut self.bufs[self.count])
    }

    #[inline]
    fn commit(&mut self, len: usize, peer: SocketAddr) {
        let i = self.count;
        self.lens[i] = len;
        if let SocketAddr::V4(v4) = peer {
            let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = v4.port().to_be();
            sa.sin_addr.s_addr = u32::from_ne_bytes(v4.ip().octets());
            self.addrs[i] = sa;
        }
        self.count += 1;
    }

    fn flush_connected(&mut self, sock: &mio::net::UdpSocket) -> (u64, u64) {
        use std::os::fd::AsRawFd;
        if self.count == 0 {
            return (0, 0);
        }
        let n = self.count;
        let mut bytes = 0u64;
        for i in 0..n {
            self.iovs[i].iov_base = self.bufs[i].as_mut_ptr() as *mut libc::c_void;
            self.iovs[i].iov_len = self.lens[i];
            self.msgs[i].msg_hdr.msg_name = std::ptr::null_mut();
            self.msgs[i].msg_hdr.msg_namelen = 0;
            self.msgs[i].msg_hdr.msg_iov = &mut self.iovs[i];
            self.msgs[i].msg_hdr.msg_iovlen = 1;
            self.msgs[i].msg_hdr.msg_control = std::ptr::null_mut();
            self.msgs[i].msg_hdr.msg_controllen = 0;
            self.msgs[i].msg_hdr.msg_flags = 0;
            self.msgs[i].msg_len = 0;
        }
        let sent = unsafe {
            libc::sendmmsg(
                sock.as_raw_fd(),
                self.msgs.as_mut_ptr(),
                n as libc::c_uint,
                libc::MSG_DONTWAIT,
            )
        };
        let ok = if sent > 0 { sent as usize } else { 0 };
        for i in 0..ok {
            bytes += self.lens[i] as u64;
        }
        self.count = 0;
        (ok as u64, bytes)
    }

    fn flush(&mut self, sock: &mio::net::UdpSocket) -> (u64, u64) {
        use std::os::fd::AsRawFd;
        if self.count == 0 {
            return (0, 0);
        }
        let n = self.count;
        let mut bytes = 0u64;
        for i in 0..n {
            self.iovs[i].iov_base = self.bufs[i].as_mut_ptr() as *mut libc::c_void;
            self.iovs[i].iov_len = self.lens[i];
            self.msgs[i].msg_hdr.msg_name = &mut self.addrs[i] as *mut libc::sockaddr_in as *mut libc::c_void;
            self.msgs[i].msg_hdr.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            self.msgs[i].msg_hdr.msg_iov = &mut self.iovs[i];
            self.msgs[i].msg_hdr.msg_iovlen = 1;
            self.msgs[i].msg_hdr.msg_control = std::ptr::null_mut();
            self.msgs[i].msg_hdr.msg_controllen = 0;
            self.msgs[i].msg_hdr.msg_flags = 0;
            self.msgs[i].msg_len = 0;
        }
        let sent = unsafe {
            libc::sendmmsg(
                sock.as_raw_fd(),
                self.msgs.as_mut_ptr(),
                n as libc::c_uint,
                libc::MSG_DONTWAIT,
            )
        };
        let ok = if sent > 0 { sent as usize } else { 0 };
        for i in 0..ok {
            bytes += self.lens[i] as u64;
        }
        self.count = 0;
        (ok as u64, bytes)
    }
}

fn drain_rx<F>(
    sock: &mio::net::UdpSocket,
    connected: bool,
    #[cfg(target_os = "linux")] batch: &mut LinuxBatchRx,
    max_pkts: usize,
    mut f: F,
) where
    F: FnMut(SocketAddr, &mut [u8]),
{
    #[cfg(target_os = "linux")]
    {
        let mut total = 0;
        while total < max_pkts {
            let n = batch.recv_batch(sock, connected, &mut f);
            total += n;
            if n < 64 {
                break;
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut buf = [0u8; MAX_DATAGRAM_LEN + 64];
        let dummy = SocketAddr::from(([0, 0, 0, 0], 0));
        for _ in 0..max_pkts {
            if connected {
                match sock.recv(&mut buf) {
                    Ok(n) => f(dummy, &mut buf[..n]),
                    Err(_) => break,
                }
            } else {
                match sock.recv_from(&mut buf) {
                    Ok((n, peer)) => f(peer, &mut buf[..n]),
                    Err(_) => break,
                }
            }
        }
    }
}

fn flush_session_tx(
    sess: &mut Session,
    now_us: u64,
    sock: &mio::net::UdpSocket,
    peer: Option<SocketAddr>,
    #[cfg(target_os = "linux")] batch_tx: &mut LinuxBatchTx,
    #[cfg(target_os = "linux")] gso_tx: &mut LinuxGsoTx,
    gso: bool,
    cur_gso: &mut i32,
    max_pkts: usize,
) -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        if gso && peer.is_none() {
            return gso_tx.flush_session(sess, now_us, sock, cur_gso, max_pkts);
        }
        let mut tot_pkts = 0u64;
        let mut tot_bytes = 0u64;
        let mut rem = max_pkts;
        while rem > 0 {
            let mut produced = 0;
            while rem > 0 {
                let Some(slot) = batch_tx.slot_mut() else {
                    break;
                };
                if let Some((_, wlen)) = sess.poll_transmit(now_us, slot) {
                    if let Some(p) = peer {
                        batch_tx.commit(wlen, p);
                    } else {
                        let i = batch_tx.count;
                        batch_tx.lens[i] = wlen;
                        batch_tx.count += 1;
                    }
                    produced += 1;
                    rem -= 1;
                } else {
                    break;
                }
            }
            if produced == 0 {
                break;
            }
            let (p, b) = if peer.is_some() {
                batch_tx.flush(sock)
            } else {
                batch_tx.flush_connected(sock)
            };
            tot_pkts += p;
            tot_bytes += b;
            if (p as usize) < produced {
                break;
            }
        }
        (tot_pkts, tot_bytes)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (gso, cur_gso);
        let mut tot_pkts = 0u64;
        let mut tot_bytes = 0u64;
        let mut buf = [0u8; MAX_DATAGRAM_LEN + 64];
        for _ in 0..max_pkts {
            let Some((_, wlen)) = sess.poll_transmit(now_us, &mut buf) else {
                break;
            };
            let res = match peer {
                Some(p) => sock.send_to(&buf[..wlen], p),
                None => sock.send(&buf[..wlen]),
            };
            match res {
                Ok(_) => {
                    tot_pkts += 1;
                    tot_bytes += wlen as u64;
                }
                Err(_) => break,
            }
        }
        (tot_pkts, tot_bytes)
    }
}

fn run_tx(args: &[String]) {
    let dest_str = arg_str(args, "--dest", "127.0.0.1:9500");
    let rate_mbps = arg_f64(args, "--rate-mbps", 80.0);
    let fps = arg_u64(args, "--fps", 24);
    let secs = arg_u64(args, "--secs", 10);
    let latency_ms = arg_u64(args, "--latency-ms", 120);
    let rtt_ms = arg_u64(args, "--rtt-ms", 0);
    let max_bw_mbps = arg_u64(args, "--max-bw-mbps", 1000);
    let pacer_q = arg_u64(args, "--quantum-us", 350);
    let fec_win = arg_u64(args, "--fec-window", 32) as u16;
    let mode = parse_mode(&arg_str(args, "--mode", "tsbpd"));
    let fec = parse_fec(&arg_str(args, "--fec", "adaptive"));
    let encrypt = arg_u64(args, "--encrypt", 0) != 0;
    let gso = arg_u64(args, "--gso", 0) != 0;
    let conn_id = arg_u64(args, "--conn-id", 1) as u32;
    let peer_id = arg_u64(args, "--peer-id", 2) as u32;

    let dests: Vec<SocketAddr> = dest_str
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    if dests.is_empty() {
        println!("{{\"error\":\"invalid --dest\"}}");
        return;
    }

    let n_dests = dests.len();
    let frame_interval_us = 1_000_000 / fps;
    let frame_bytes = ((rate_mbps * 1_000_000.0 / 8.0) / fps as f64).round() as usize;
    let total_frames = secs * fps;
    let drain_us = latency_ms * 1_000 + rtt_ms * 2_000 + 400_000;

    let mut frame_payload: Vec<u8> = (0..frame_bytes)
        .map(|i| ((i * 37 + i / 7) % 251) as u8)
        .collect();

    // One connected UDP socket per destination -> kernel caches sk_dst_cache + supports GSO!
    let mut socks: Vec<mio::net::UdpSocket> = Vec::with_capacity(n_dests);
    let mut gso_sizes: Vec<i32> = vec![0; n_dests];
    let mut poll = Poll::new().unwrap();
    let mut events = Events::with_capacity(16);
    for (si, &dest) in dests.iter().enumerate() {
        let mut s = bind_udp("0.0.0.0:0".parse().unwrap());
        s.connect(dest).expect("connect udp");
        poll.registry()
            .register(&mut s, Token(si + 1), Interest::READABLE)
            .unwrap();
        socks.push(s);
    }

    let mut sessions: Vec<Session> = (0..n_dests)
        .map(|i| {
            let mut s = Session::new(SessionConfig {
                local_conn_id: conn_id + (i as u32) * 2,
                peer_conn_id: peer_id + (i as u32) * 2,
                latency_us: latency_ms * 1_000,
                max_payload: MTU,
                max_bw_bps: (max_bw_mbps * 1_000_000) / 8,
                pacer_quantum_us: pacer_q,
                ring_slots: 32_768,
                delivery_mode: mode,
                fec_mode: fec,
                fec_window: fec_win,
                protect_critical_frames: true,
                crypto: make_lab_crypto(true, encrypt),
                ..SessionConfig::default()
            });
            s.warm_up();
            s.prealloc_tx();
            if rtt_ms > 0 {
                s.seed_rtt_us(rtt_ms * 1_000);
            }
            s
        })
        .collect();

    #[cfg(target_os = "linux")]
    let mut rx_batch = LinuxBatchRx::new();
    #[cfg(target_os = "linux")]
    let mut tx_batch = LinuxBatchTx::new();
    #[cfg(target_os = "linux")]
    let mut gso_tx = LinuxGsoTx::new();

    let mut wire_pkts = 0u64;
    let mut wire_bytes = 0u64;
    let mut next_fid = 0u32;
    let cpu0 = read_proc_cpu_ms();
    let t0 = Instant::now();
    let end_us = total_frames * frame_interval_us + drain_us;

    loop {
        let now_us = t0.elapsed().as_micros() as u64;
        if now_us >= end_us {
            break;
        }

        for (si, sock) in socks.iter().enumerate() {
            drain_rx(
                sock,
                true,
                #[cfg(target_os = "linux")]
                &mut rx_batch,
                256,
                |_peer, dgram| {
                    if dgram.len() >= COMMON_HDR_LEN {
                        sessions[si].on_datagram(now_us, dgram);
                    }
                },
            );
        }

        while (next_fid as u64) < total_frames && (next_fid as u64) * frame_interval_us <= now_us {
            let prio = if (next_fid as u64) % fps == 0 {
                Priority::Idr
            } else {
                Priority::Ref
            };
            stamp(&mut frame_payload, next_fid);
            for s in &mut sessions {
                let _ = s.send_frame(now_us, next_fid, prio, &frame_payload);
            }
            next_fid += 1;
        }

        let mut earliest = end_us;
        if (next_fid as u64) < total_frames {
            earliest = earliest.min((next_fid as u64) * frame_interval_us);
        }
        for (si, s) in sessions.iter_mut().enumerate() {
            s.on_timer(now_us);
            let (p, b) = flush_session_tx(
                s,
                now_us,
                &socks[si],
                None,
                #[cfg(target_os = "linux")]
                &mut tx_batch,
                #[cfg(target_os = "linux")]
                &mut gso_tx,
                gso,
                &mut gso_sizes[si],
                256,
            );
            wire_pkts += p;
            wire_bytes += b;
            if let Some(t) = s.next_timeout_us(now_us) {
                earliest = earliest.min(t);
            }
        }

        let now2_us = t0.elapsed().as_micros() as u64;
        if earliest > now2_us {
            let wait_us = (earliest - now2_us).min(5_000);
            let _ = poll_deadline(&mut poll, &mut events, Duration::from_micros(wait_us));
        }
    }

    let wall_s = t0.elapsed().as_secs_f64();
    let cpu_ms = read_proc_cpu_ms() - cpu0;
    let mut tot_sent = 0u64;
    let mut tot_rxm = 0u64;
    let mut tot_pro = 0u64;
    let mut tot_carq = 0u64;
    let mut srtt_sum = 0.0;
    let mut rttvar_sum = 0.0;
    let mut loss_max = 0.0f64;
    for s in &sessions {
        let st = s.stats();
        tot_sent += st.pkts_sent;
        tot_rxm += st.pkts_rexmit;
        tot_pro += st.repairs_proactive_sent;
        tot_carq += st.repairs_coded_arq_sent;
        srtt_sum += st.srtt_us as f64 / 1000.0;
        rttvar_sum += st.rttvar_us as f64 / 1000.0;
        loss_max = loss_max.max(st.loss_ppm as f64 / 10_000.0);
    }
    let extra = tot_rxm + tot_pro + tot_carq;
    let ovh_pct = 100.0 * extra as f64 / tot_sent.max(1) as f64;
    let wire_mbps = (wire_bytes as f64 * 8.0) / (secs as f64 * 1_000_000.0);
    let srtt_avg = srtt_sum / n_dests as f64;
    let rttvar_avg = rttvar_sum / n_dests as f64;
    let rss = rss_mb();
    println!(
        "{{\"impl\":\"rust\",\"role\":\"tx\",\"dests\":{n_dests},\"frames\":{next_fid},\"pkts_sent\":{tot_sent},\"pkts_rexmit\":{tot_rxm},\"repairs_pro\":{tot_pro},\"repairs_arq\":{tot_carq},\"overhead_pct\":{ovh_pct:.4},\"wire_pkts\":{wire_pkts},\"wire_mbps\":{wire_mbps:.3},\"srtt_ms\":{srtt_avg:.3},\"rttvar_ms\":{rttvar_avg:.3},\"loss_pct\":{loss_max:.4},\"wall_s\":{wall_s:.4},\"cpu_ms\":{cpu_ms:.2},\"rss_mb\":{rss:.2}}}"
    );
}

fn run_rx(args: &[String]) {
    let listen_str = arg_str(args, "--listen", "0.0.0.0:9500");
    let rate_mbps = arg_f64(args, "--rate-mbps", 80.0);
    let fps = arg_u64(args, "--fps", 24);
    let secs = arg_u64(args, "--secs", 10);
    let wait_s = arg_u64(args, "--wait-s", 20);
    let latency_ms = arg_u64(args, "--latency-ms", 120);
    let rtt_ms = arg_u64(args, "--rtt-ms", 0);
    let fec_win = arg_u64(args, "--fec-window", 32) as u16;
    let mode = parse_mode(&arg_str(args, "--mode", "tsbpd"));
    let fec = parse_fec(&arg_str(args, "--fec", "adaptive"));
    let encrypt = arg_u64(args, "--encrypt", 0) != 0;
    let conn_id = arg_u64(args, "--conn-id", 2) as u32;
    let peer_id = arg_u64(args, "--peer-id", 1) as u32;

    let listen_addr: SocketAddr = listen_str.parse().expect("listen addr");
    let total_frames = (secs * fps) as usize;
    let frame_bytes = ((rate_mbps * 1_000_000.0 / 8.0) / fps as f64).round() as usize;
    let expected_frags_default = frame_bytes.div_ceil(MTU) as u16;

    let mut sock = bind_udp(listen_addr);
    let mut poll = Poll::new().unwrap();
    let mut events = Events::with_capacity(16);
    poll.registry()
        .register(&mut sock, Token(1), Interest::READABLE)
        .unwrap();

    let mut rx = Session::new(SessionConfig {
        local_conn_id: conn_id,
        peer_conn_id: peer_id,
        latency_us: latency_ms * 1_000,
        max_payload: MTU,
        max_bw_bps: 125_000_000,
        pacer_quantum_us: 350,
        ring_slots: 32_768,
        delivery_mode: mode,
        fec_mode: fec,
        fec_window: fec_win,
        protect_critical_frames: true,
        crypto: make_lab_crypto(false, encrypt),
        ..SessionConfig::default()
    });
    rx.warm_up();
    rx.prealloc_rx();
    if rtt_ms > 0 {
        rx.seed_rtt_us(rtt_ms * 1_000);
    }

    #[cfg(target_os = "linux")]
    let mut rx_batch = LinuxBatchRx::new();
    #[cfg(target_os = "linux")]
    let mut tx_batch = LinuxBatchTx::new();
    #[cfg(target_os = "linux")]
    let mut gso_tx = LinuxGsoTx::new();
    let mut rx_gso_cur = 0i32;

    let mut frame_got = vec![0u16; total_frames];
    let mut frame_exp = vec![expected_frags_default; total_frames];
    let mut frame_sender_ts = vec![0u32; total_frames];
    let mut frame_done_us = vec![0u64; total_frames];
    let mut bad_stamps = 0u64;
    let mut delivered_pkts = 0u64;
    let mut peer_addr: Option<SocketAddr> = None;
    let mut connected = false;
    let mut first_rx: Option<Instant> = None;
    let mut last_rx = Instant::now();
    let mut cpu0 = 0.0;
    let t_start = Instant::now();
    let idle_stop = Duration::from_millis(latency_ms + 900);

    loop {
        if let Some(t0) = first_rx {
            if last_rx.elapsed() > idle_stop {
                break;
            }
            if t0.elapsed() > Duration::from_secs(secs + 6) {
                break;
            }
        } else if t_start.elapsed() > Duration::from_secs(wait_s) {
            break;
        }

        drain_rx(
            &sock,
            connected,
            #[cfg(target_os = "linux")]
            &mut rx_batch,
            1024,
            |peer, dgram| {
                let now = Instant::now();
                let t0 = *first_rx.get_or_insert_with(|| {
                    cpu0 = read_proc_cpu_ms();
                    now
                });
                last_rx = now;
                if peer_addr.is_none() {
                    peer_addr = Some(peer);
                    connected = sock.connect(peer).is_ok();
                }
                if dgram.len() >= COMMON_HDR_LEN {
                    rx.on_datagram(now.duration_since(t0).as_micros() as u64, dgram);
                }
            },
        );

        if let Some(t0) = first_rx {
            let cur_us = t0.elapsed().as_micros() as u64;
            rx.on_timer(cur_us);

            while let Some((fid, fcnt, sts, ok)) = rx.recv_packet_with(cur_us, |m, data| {
                let ok = check_stamp(m.frame_id, m.frag_idx, data);
                (m.frame_id, m.frag_count, m.sender_ts_us, ok)
            }) {
                delivered_pkts += 1;
                if !ok {
                    bad_stamps += 1;
                }
                let fidx = fid as usize;
                if fidx < total_frames {
                    frame_exp[fidx] = fcnt;
                    frame_got[fidx] += 1;
                    frame_sender_ts[fidx] = sts;
                    frame_done_us[fidx] = cur_us;
                }
            }

            if let Some(peer) = peer_addr {
                let _ = flush_session_tx(
                    &mut rx,
                    cur_us,
                    &sock,
                    if connected { None } else { Some(peer) },
                    #[cfg(target_os = "linux")]
                    &mut tx_batch,
                    #[cfg(target_os = "linux")]
                    &mut gso_tx,
                    false,
                    &mut rx_gso_cur,
                    64,
                );
            }

            let wait_us = rx
                .next_timeout_us(cur_us)
                .map(|t| t.saturating_sub(cur_us).min(5_000))
                .unwrap_or(5_000);
            if wait_us > 0 {
                let _ = poll_deadline(&mut poll, &mut events, Duration::from_micros(wait_us));
            }
        } else {
            let _ = poll_deadline(&mut poll, &mut events, Duration::from_millis(5));
        }
    }

    let cpu_ms = if first_rx.is_some() {
        read_proc_cpu_ms() - cpu0
    } else {
        0.0
    };

    let mut frames_ok = 0u64;
    let mut deltas = Vec::with_capacity(total_frames);
    let mut min_delta = i64::MAX;
    for f in 0..total_frames {
        if frame_got[f] == frame_exp[f] && frame_exp[f] > 0 {
            frames_ok += 1;
            let d = frame_done_us[f] as i64 - frame_sender_ts[f] as i64;
            deltas.push(d);
            min_delta = min_delta.min(d);
        }
    }
    let mut jitters: Vec<u64> = deltas
        .into_iter()
        .map(|d| (d - min_delta).max(0) as u64)
        .collect();
    jitters.sort_unstable();
    let p50 = jitters.get(jitters.len() / 2).copied().unwrap_or(0) as f64 / 1000.0;
    let p95 = jitters
        .get((jitters.len() * 95) / 100)
        .copied()
        .unwrap_or(0) as f64
        / 1000.0;
    let p99 = jitters
        .get((jitters.len() * 99) / 100)
        .copied()
        .unwrap_or(0) as f64
        / 1000.0;
    let pmax = jitters.last().copied().unwrap_or(0) as f64 / 1000.0;

    let sr = rx.stats();
    let frames_bad = (total_frames as u64).saturating_sub(frames_ok);
    let srtt_ms = sr.srtt_us as f64 / 1000.0;
    let rttvar_ms = sr.rttvar_us as f64 / 1000.0;
    let rss = rss_mb();
    println!(
        "{{\"impl\":\"rust\",\"role\":\"rx\",\"frames_total\":{total_frames},\"frames_ok\":{frames_ok},\"frames_bad\":{frames_bad},\"bad_stamps\":{bad_stamps},\"delivered_pkts\":{delivered_pkts},\"pkts_recv\":{},\"pkts_fec_recovered\":{},\"pkts_dropped\":{},\"tail_naks\":{},\"srtt_ms\":{srtt_ms:.3},\"rttvar_ms\":{rttvar_ms:.3},\"jit_p50_ms\":{p50:.3},\"jit_p95_ms\":{p95:.3},\"jit_p99_ms\":{p99:.3},\"jit_max_ms\":{pmax:.3},\"cpu_ms\":{cpu_ms:.2},\"rss_mb\":{rss:.2}}}",
        sr.pkts_recv, sr.pkts_fec_recovered, sr.pkts_dropped, sr.tail_naks_triggered
    );
}

fn run_relay(args: &[String]) {
    let listen_addr: SocketAddr = arg_str(args, "--listen", "0.0.0.0:9500").parse().unwrap();
    let dest_addr: SocketAddr = arg_str(args, "--dest", "127.0.0.1:9501").parse().unwrap();
    let secs = arg_u64(args, "--secs", 10);
    let wait_s = arg_u64(args, "--wait-s", 20);
    let latency_in_ms = arg_u64(args, "--latency-in-ms", 60);
    let latency_out_ms = arg_u64(args, "--latency-out-ms", 120);
    let rtt_in_ms = arg_u64(args, "--rtt-in-ms", 0);
    let rtt_out_ms = arg_u64(args, "--rtt-out-ms", 0);
    let encrypt = arg_u64(args, "--encrypt", 0) != 0;
    let gso = arg_u64(args, "--gso", 0) != 0;

    let mut sock_in = bind_udp(listen_addr);
    let mut sock_out = bind_udp("0.0.0.0:0".parse().unwrap());
    sock_out.connect(dest_addr).expect("connect relay out");
    let mut poll = Poll::new().unwrap();
    let mut events = Events::with_capacity(16);
    poll.registry()
        .register(&mut sock_in, Token(1), Interest::READABLE)
        .unwrap();
    poll.registry()
        .register(&mut sock_out, Token(2), Interest::READABLE)
        .unwrap();

    let mut in_sess = Session::new(SessionConfig {
        local_conn_id: 2,
        peer_conn_id: 1,
        latency_us: latency_in_ms * 1_000,
        max_payload: MTU,
        max_bw_bps: 250_000_000,
        pacer_quantum_us: 100,
        ring_slots: 32_768,
        delivery_mode: DeliveryMode::Immediate,
        fec_mode: FecMode::Adaptive,
        fec_window: 32,
        crypto: make_lab_crypto(false, encrypt),
        ..SessionConfig::default()
    });
    let mut out_sess = Session::new(SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        latency_us: latency_out_ms * 1_000,
        max_payload: MTU,
        max_bw_bps: 250_000_000,
        pacer_quantum_us: 100,
        ring_slots: 32_768,
        delivery_mode: DeliveryMode::Immediate,
        fec_mode: FecMode::Adaptive,
        fec_window: 32,
        crypto: make_lab_crypto(true, encrypt),
        ..SessionConfig::default()
    });
    in_sess.warm_up();
    in_sess.prealloc_rx();
    out_sess.warm_up();
    out_sess.prealloc_tx();
    if rtt_in_ms > 0 {
        in_sess.seed_rtt_us(rtt_in_ms * 1_000);
    }
    if rtt_out_ms > 0 {
        out_sess.seed_rtt_us(rtt_out_ms * 1_000);
    }

    #[cfg(target_os = "linux")]
    let mut rx_batch = LinuxBatchRx::new();
    #[cfg(target_os = "linux")]
    let mut tx_batch = LinuxBatchTx::new();
    #[cfg(target_os = "linux")]
    let mut gso_tx = LinuxGsoTx::new();
    let mut in_gso_cur = 0i32;
    let mut out_gso_cur = 0i32;

    let mut src_addr: Option<SocketAddr> = None;
    let mut in_connected = false;
    let mut first_rx: Option<Instant> = None;
    let mut last_rx = Instant::now();
    let mut forwarded = 0u64;
    let mut cpu0 = 0.0;
    let t_start = Instant::now();

    loop {
        if let Some(t0) = first_rx {
            if last_rx.elapsed() > Duration::from_millis(latency_out_ms + 1200) {
                break;
            }
            if t0.elapsed() > Duration::from_secs(secs + 8) {
                break;
            }
        } else if t_start.elapsed() > Duration::from_secs(wait_s) {
            break;
        }

        drain_rx(
            &sock_in,
            in_connected,
            #[cfg(target_os = "linux")]
            &mut rx_batch,
            1024,
            |peer, dgram| {
                let now = Instant::now();
                let t0 = *first_rx.get_or_insert_with(|| {
                    cpu0 = read_proc_cpu_ms();
                    now
                });
                last_rx = now;
                if src_addr.is_none() {
                    src_addr = Some(peer);
                    in_connected = sock_in.connect(peer).is_ok();
                }
                in_sess.on_datagram(now.duration_since(t0).as_micros() as u64, dgram);
            },
        );
        drain_rx(
            &sock_out,
            true,
            #[cfg(target_os = "linux")]
            &mut rx_batch,
            512,
            |_peer, dgram| {
                if let Some(t0) = first_rx {
                    out_sess.on_datagram(t0.elapsed().as_micros() as u64, dgram);
                }
            },
        );

        if let Some(t0) = first_rx {
            let cur_us = t0.elapsed().as_micros() as u64;
            in_sess.on_timer(cur_us);
            out_sess.on_timer(cur_us);

            while in_sess
                .recv_packet_with(cur_us, |m, data| {
                    let _ = out_sess.send_unit(
                        cur_us,
                        m.frame_id,
                        m.frag_idx,
                        m.frag_count,
                        m.priority,
                        data,
                    );
                })
                .is_some()
            {
                forwarded += 1;
            }

            if let Some(src) = src_addr {
                let _ = flush_session_tx(
                    &mut in_sess,
                    cur_us,
                    &sock_in,
                    if in_connected { None } else { Some(src) },
                    #[cfg(target_os = "linux")]
                    &mut tx_batch,
                    #[cfg(target_os = "linux")]
                    &mut gso_tx,
                    false,
                    &mut in_gso_cur,
                    64,
                );
            }
            let _ = flush_session_tx(
                &mut out_sess,
                cur_us,
                &sock_out,
                None,
                #[cfg(target_os = "linux")]
                &mut tx_batch,
                #[cfg(target_os = "linux")]
                &mut gso_tx,
                gso,
                &mut out_gso_cur,
                256,
            );

            let mut earliest = cur_us + 5_000;
            if let Some(t) = in_sess.next_timeout_us(cur_us) {
                earliest = earliest.min(t);
            }
            if let Some(t) = out_sess.next_timeout_us(cur_us) {
                earliest = earliest.min(t);
            }
            if earliest > cur_us {
                let _ = poll_deadline(&mut poll, &mut events, Duration::from_micros(earliest - cur_us));
            }
        } else {
            let _ = poll_deadline(&mut poll, &mut events, Duration::from_millis(5));
        }
    }

    let cpu_ms = if first_rx.is_some() {
        read_proc_cpu_ms() - cpu0
    } else {
        0.0
    };
    let si = in_sess.stats();
    let so = out_sess.stats();
    let rss = rss_mb();
    println!(
        "{{\"impl\":\"rust\",\"role\":\"relay\",\"forwarded\":{forwarded},\"in_fec_rec\":{},\"in_drop\":{},\"out_rxm\":{},\"out_pro\":{},\"out_carq\":{},\"cpu_ms\":{cpu_ms:.2},\"rss_mb\":{rss:.2}}}",
        si.pkts_fec_recovered, si.pkts_dropped, so.pkts_rexmit, so.repairs_proactive_sent, so.repairs_coded_arq_sent
    );
}

/// High-concurrency multi-core TX swarm (`wan-swarm-tx`):
/// `--dests IP:BASE_PORT:STREAMS[:RTT_MS:LAT_MS],... --workers W --rate-mbps R --secs S ...`
/// Each of `W` threads connects 1 UDP socket per destination group `(IP, BASE_PORT + wid)`,
/// multiplexes `STREAMS / W` encrypted `Session`s by `conn_id` (`1 + 2*k -> 2 + 2*k`),
/// and uses cross-stream Linux `UDP_SEGMENT` GSO (or connected `sendmmsg(64)`).
fn run_swarm_tx(args: &[String]) {
    let dests_str = arg_str(args, "--dests", "127.0.0.1:10100:16");
    let workers = arg_u64(args, "--workers", 4).max(1) as usize;
    let rate_mbps = arg_f64(args, "--rate-mbps", 10.0);
    let fps = arg_u64(args, "--fps", 24);
    let secs = arg_u64(args, "--secs", 8);
    let def_lat_ms = arg_u64(args, "--latency-ms", 60);
    let def_rtt_ms = arg_u64(args, "--rtt-ms", 13);
    let pacer_q = arg_u64(args, "--quantum-us", 350);
    let fec_win = arg_u64(args, "--fec-window", 32) as u16;
    let mode = parse_mode(&arg_str(args, "--mode", "tsbpd"));
    let fec = parse_fec(&arg_str(args, "--fec", "adaptive"));
    let encrypt = arg_u64(args, "--encrypt", 1) != 0;
    let gso = arg_u64(args, "--gso", 0) != 0;
    let conn_offset = arg_u64(args, "--conn-offset", 0) as usize;

    #[derive(Clone)]
    struct GroupSpec {
        ip: String,
        base_port: u16,
        streams: usize,
        rtt_ms: u64,
        lat_ms: u64,
    }
    let mut groups = Vec::new();
    for raw in dests_str.split(',') {
        let p: Vec<&str> = raw.trim().split(':').collect();
        if p.len() >= 3 {
            let ip = p[0].to_string();
            let base_port: u16 = p[1].parse().unwrap_or(10100);
            let streams: usize = p[2].parse().unwrap_or(4);
            let rtt_ms: u64 = p.get(3).and_then(|v| v.parse().ok()).unwrap_or(def_rtt_ms);
            let lat_ms: u64 = p.get(4).and_then(|v| v.parse().ok()).unwrap_or(def_lat_ms);
            groups.push(GroupSpec { ip, base_port, streams, rtt_ms, lat_ms });
        }
    }
    let total_streams: usize = groups.iter().map(|g| g.streams).sum();
    let max_lat_ms = groups.iter().map(|g| g.lat_ms).max().unwrap_or(def_lat_ms);
    let max_rtt_ms = groups.iter().map(|g| g.rtt_ms).max().unwrap_or(def_rtt_ms);
    let frame_interval_us = 1_000_000 / fps;
    let frame_bytes = ((rate_mbps * 1_000_000.0 / 8.0) / fps as f64).round() as usize;
    let total_frames = secs * fps;
    let drain_us = max_lat_ms * 1_000 + max_rtt_ms * 2_000 + 400_000;
    let end_us = total_frames * frame_interval_us + drain_us;

    let cpu0 = read_proc_cpu_ms();
    let t0_all = Instant::now();

    let worker_res: Vec<(u64, u64, u64, u64, u64, u64)> = std::thread::scope(|sc| {
        let mut handles = Vec::with_capacity(workers);
        for wid in 0..workers {
            let groups = groups.clone();
            handles.push(sc.spawn(move || {
                let mut frame_payload: Vec<u8> = (0..frame_bytes)
                    .map(|i| ((i * 37 + i / 7) % 251) as u8)
                    .collect();
                let mut poll = Poll::new().unwrap();
                let mut events = Events::with_capacity(16);
                let mut socks = Vec::with_capacity(groups.len());
                let mut gso_cur = vec![0i32; groups.len()];
                let mut sess_by_grp: Vec<Vec<Session>> = Vec::with_capacity(groups.len());

                for (gi, g) in groups.iter().enumerate() {
                    let per_w = g.streams / workers + usize::from(wid < (g.streams % workers));
                    let dest: SocketAddr = format!("{}:{}", g.ip, g.base_port + wid as u16).parse().unwrap();
                    let mut sock = bind_udp("0.0.0.0:0".parse().unwrap());
                    sock.connect(dest).expect("connect swarm tx");
                    poll.registry().register(&mut sock, Token(gi + 1), Interest::READABLE).unwrap();
                    socks.push(sock);
                    let mut gs = Vec::with_capacity(per_w);
                    for k in 0..per_w {
                        let cid = 1 + ((k + conn_offset) as u32) * 2;
                        let pid = 2 + ((k + conn_offset) as u32) * 2;
                        let mut s = Session::new(SessionConfig {
                            local_conn_id: cid,
                            peer_conn_id: pid,
                            latency_us: g.lat_ms * 1_000,
                            max_payload: MTU,
                            max_bw_bps: (500 * 1_000_000) / 8,
                            pacer_quantum_us: pacer_q,
                            ring_slots: 8_192,
                            delivery_mode: mode,
                            fec_mode: fec,
                            fec_window: fec_win,
                            protect_critical_frames: true,
                            crypto: make_lab_crypto(true, encrypt),
                            ..SessionConfig::default()
                        });
                        s.warm_up();
                        s.prealloc_tx();
                        if g.rtt_ms > 0 { s.seed_rtt_us(g.rtt_ms * 1_000); }
                        gs.push(s);
                    }
                    sess_by_grp.push(gs);
                }

                #[cfg(target_os = "linux")]
                let mut rx_batch = LinuxBatchRx::new();
                #[cfg(target_os = "linux")]
                let mut tx_batch = LinuxBatchTx::new();
                #[cfg(target_os = "linux")]
                let mut gso_tx = LinuxGsoTx::new();

                let mut wire_pkts = 0u64;
                let mut wire_bytes = 0u64;
                let mut next_fid = 0u32;
                let t0 = Instant::now();

                loop {
                    let now_us = t0.elapsed().as_micros() as u64;
                    if now_us >= end_us { break; }

                    for (gi, sock) in socks.iter().enumerate() {
                        let gs = &mut sess_by_grp[gi];
                        drain_rx(
                            sock,
                            true,
                            #[cfg(target_os = "linux")]
                            &mut rx_batch,
                            512,
                            |_peer, dgram| {
                                if dgram.len() >= COMMON_HDR_LEN {
                                    if let Some(cid) = CommonHeader::peek_conn_id(dgram) {
                                        if cid >= 1 && (cid & 1) == 1 {
                                            let idx = ((cid - 1) >> 1) as usize;
                                            if idx >= conn_offset && idx - conn_offset < gs.len() {
                                                gs[idx - conn_offset].on_datagram(now_us, dgram);
                                            }
                                        }
                                    }
                                }
                            },
                        );
                    }

                    while (next_fid as u64) < total_frames && (next_fid as u64) * frame_interval_us <= now_us {
                        let prio = if (next_fid as u64) % fps == 0 { Priority::Idr } else { Priority::Ref };
                        stamp(&mut frame_payload, next_fid);
                        for gs in &mut sess_by_grp {
                            for s in gs.iter_mut() {
                                let _ = s.send_frame(now_us, next_fid, prio, &frame_payload);
                            }
                        }
                        next_fid += 1;
                    }

                    let mut earliest = end_us;
                    if (next_fid as u64) < total_frames {
                        earliest = earliest.min((next_fid as u64) * frame_interval_us);
                    }
                    for (gi, gs) in sess_by_grp.iter_mut().enumerate() {
                        #[cfg(target_os = "linux")]
                        if gso {
                            let (p, b) = gso_tx.flush_group(gs, now_us, &socks[gi], &mut gso_cur[gi], 64);
                            wire_pkts += p;
                            wire_bytes += b;
                        } else {
                            // Cross-stream connected sendmmsg(64) batching!
                            for s in gs.iter_mut() {
                                s.on_timer(now_us);
                                let mut rem = 64usize;
                                while rem > 0 {
                                    if tx_batch.count >= 64 {
                                        let (p, b) = tx_batch.flush_connected(&socks[gi]);
                                        wire_pkts += p;
                                        wire_bytes += b;
                                        if p < 64 { break; }
                                    }
                                    let Some(slot) = tx_batch.slot_mut() else { break; };
                                    if let Some((_, wlen)) = s.poll_transmit(now_us, slot) {
                                        let i = tx_batch.count;
                                        tx_batch.lens[i] = wlen;
                                        tx_batch.count += 1;
                                        rem -= 1;
                                    } else {
                                        break;
                                    }
                                }
                            }
                            if tx_batch.count > 0 {
                                let (p, b) = tx_batch.flush_connected(&socks[gi]);
                                wire_pkts += p;
                                wire_bytes += b;
                            }
                        }
                        #[cfg(not(target_os = "linux"))]
                        for s in gs.iter_mut() {
                            s.on_timer(now_us);
                            let (p, b) = flush_session_tx(s, now_us, &socks[gi], None, gso, &mut gso_cur[gi], 64);
                            wire_pkts += p;
                            wire_bytes += b;
                        }
                        for s in gs.iter() {
                            if let Some(t) = s.next_timeout_us(now_us) {
                                earliest = earliest.min(t);
                            }
                        }
                    }

                    let now2_us = t0.elapsed().as_micros() as u64;
                    if earliest > now2_us {
                        let wait_us = (earliest - now2_us).min(2_000);
                        let _ = poll_deadline(&mut poll, &mut events, Duration::from_micros(wait_us));
                    }
                }

                let mut sent = 0u64;
                let mut rxm = 0u64;
                let mut pro = 0u64;
                let mut carq = 0u64;
                for gs in &sess_by_grp {
                    for s in gs {
                        let st = s.stats();
                        sent += st.pkts_sent;
                        rxm += st.pkts_rexmit;
                        pro += st.repairs_proactive_sent;
                        carq += st.repairs_coded_arq_sent;
                    }
                }
                (sent, rxm, pro, carq, wire_pkts, wire_bytes)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let wall_s = t0_all.elapsed().as_secs_f64();
    let cpu_ms = read_proc_cpu_ms() - cpu0;
    let rss = rss_mb();
    let (mut sent, mut rxm, mut pro, mut carq, mut wpkts, mut wbytes) = (0, 0, 0, 0, 0, 0);
    for (a, b, c, d, e, f) in worker_res {
        sent += a; rxm += b; pro += c; carq += d; wpkts += e; wbytes += f;
    }
    let ovh_pct = 100.0 * (rxm + pro + carq) as f64 / sent.max(1) as f64;
    let wire_mbps = (wbytes as f64 * 8.0) / (secs as f64 * 1_000_000.0);
    println!(
        "{{\"impl\":\"rust\",\"role\":\"swarm-tx\",\"streams\":{total_streams},\"workers\":{workers},\"pkts_sent\":{sent},\"pkts_rexmit\":{rxm},\"repairs_pro\":{pro},\"repairs_arq\":{carq},\"overhead_pct\":{ovh_pct:.4},\"wire_pkts\":{wpkts},\"wire_mbps\":{wire_mbps:.3},\"wall_s\":{wall_s:.4},\"cpu_ms\":{cpu_ms:.2},\"rss_mb\":{rss:.2}}}"
    );
}

/// High-concurrency multi-core RX swarm (`wan-swarm-rx`):
/// Spawns `W` threads binding `0.0.0.0:(base_port + wid)`, each demuxing `streams / W`
/// concurrent encrypted sessions by `conn_id` (`2 + 2*k -> 1 + 2*k`).
fn run_swarm_rx(args: &[String]) {
    let listen_ip = arg_str(args, "--listen-ip", "0.0.0.0");
    let base_port = arg_u64(args, "--base-port", 10100) as u16;
    let streams = arg_u64(args, "--streams", 16) as usize;
    let workers = arg_u64(args, "--workers", 4).max(1) as usize;
    let rate_mbps = arg_f64(args, "--rate-mbps", 10.0);
    let fps = arg_u64(args, "--fps", 24);
    let secs = arg_u64(args, "--secs", 8);
    let wait_s = arg_u64(args, "--wait-s", 20);
    let latency_ms = arg_u64(args, "--latency-ms", 60);
    let rtt_ms = arg_u64(args, "--rtt-ms", 13);
    let fec_win = arg_u64(args, "--fec-window", 32) as u16;
    let mode = parse_mode(&arg_str(args, "--mode", "tsbpd"));
    let fec = parse_fec(&arg_str(args, "--fec", "adaptive"));
    let encrypt = arg_u64(args, "--encrypt", 1) != 0;

    let total_frames = (secs * fps) as usize;
    let frame_bytes = ((rate_mbps * 1_000_000.0 / 8.0) / fps as f64).round() as usize;
    let expected_frags_default = frame_bytes.div_ceil(MTU) as u16;

    let cpu0 = read_proc_cpu_ms();
    let t0_all = Instant::now();

    let worker_res: Vec<(u64, u64, u64, u64, u64, Vec<u64>)> = std::thread::scope(|sc| {
        let mut handles = Vec::with_capacity(workers);
        for wid in 0..workers {
            let listen_ip = listen_ip.clone();
            handles.push(sc.spawn(move || {
                let per_w = streams / workers + usize::from(wid < (streams % workers));
                let addr: SocketAddr = format!("{listen_ip}:{}", base_port + wid as u16).parse().unwrap();
                let mut sock = bind_udp(addr);
                let mut poll = Poll::new().unwrap();
                let mut events = Events::with_capacity(16);
                poll.registry().register(&mut sock, Token(1), Interest::READABLE).unwrap();

                let mut sessions: Vec<Session> = (0..per_w)
                    .map(|k| {
                        let mut rx = Session::new(SessionConfig {
                            local_conn_id: 2 + (k as u32) * 2,
                            peer_conn_id: 1 + (k as u32) * 2,
                            latency_us: latency_ms * 1_000,
                            max_payload: MTU,
                            max_bw_bps: 125_000_000,
                            pacer_quantum_us: 350,
                            ring_slots: 8_192,
                            delivery_mode: mode,
                            fec_mode: fec,
                            fec_window: fec_win,
                            protect_critical_frames: true,
                            crypto: make_lab_crypto(false, encrypt),
                            ..SessionConfig::default()
                        });
                        rx.warm_up();
                        rx.prealloc_rx();
                        if rtt_ms > 0 { rx.seed_rtt_us(rtt_ms * 1_000); }
                        rx
                    })
                    .collect();

                let mut frame_got = vec![vec![0u16; total_frames]; per_w];
                let mut frame_exp = vec![vec![expected_frags_default; total_frames]; per_w];
                let mut frame_sts = vec![vec![0u32; total_frames]; per_w];
                let mut frame_done = vec![vec![0u64; total_frames]; per_w];
                let mut peers: Vec<Option<SocketAddr>> = vec![None; per_w];
                let mut dirty: Vec<bool> = vec![false; per_w];
                let mut due_us: Vec<u64> = vec![0; per_w];

                #[cfg(target_os = "linux")]
                let mut rx_batch = LinuxBatchRx::new();
                #[cfg(target_os = "linux")]
                let mut tx_batch = LinuxBatchTx::new();
                #[cfg(target_os = "linux")]
                let mut gso_tx = LinuxGsoTx::new();
                let mut dummy_gso = 0i32;

                let mut bad_stamps = 0u64;
                let mut first_rx: Option<Instant> = None;
                let mut last_rx = Instant::now();
                let t_start = Instant::now();
                let idle_stop = Duration::from_millis(latency_ms + 1100);

                loop {
                    if let Some(t0) = first_rx {
                        if last_rx.elapsed() > idle_stop { break; }
                        if t0.elapsed() > Duration::from_secs(secs + 7) { break; }
                    } else if t_start.elapsed() > Duration::from_secs(wait_s) {
                        break;
                    }

                    drain_rx(
                        &sock,
                        false,
                        #[cfg(target_os = "linux")]
                        &mut rx_batch,
                        1024,
                        |peer, dgram| {
                            if dgram.len() >= COMMON_HDR_LEN {
                                if let Some(cid) = CommonHeader::peek_conn_id(dgram) {
                                    if cid >= 2 && (cid & 1) == 0 {
                                        let k = ((cid - 2) >> 1) as usize;
                                        if k < per_w {
                                            let now = Instant::now();
                                            let t0 = *first_rx.get_or_insert(now);
                                            last_rx = now;
                                            peers[k] = Some(peer);
                                            sessions[k].on_datagram(now.duration_since(t0).as_micros() as u64, dgram);
                                            dirty[k] = true;
                                        }
                                    }
                                }
                            }
                        },
                    );

                    if let Some(t0) = first_rx {
                        let cur_us = t0.elapsed().as_micros() as u64;
                        let mut earliest = cur_us + 2_000;
                        for k in 0..per_w {
                            let Some(peer) = peers[k] else { continue };
                            if !dirty[k] && cur_us < due_us[k] {
                                earliest = earliest.min(due_us[k]);
                                continue;
                            }
                            dirty[k] = false;
                            let rx = &mut sessions[k];
                            rx.on_timer(cur_us);
                            while let Some((fid, fcnt, sts, ok)) = rx.recv_packet_with(cur_us, |m, data| {
                                (m.frame_id, m.frag_count, m.sender_ts_us, check_stamp(m.frame_id, m.frag_idx, data))
                            }) {
                                if !ok { bad_stamps += 1; }
                                let fidx = fid as usize;
                                if fidx < total_frames {
                                    frame_exp[k][fidx] = fcnt;
                                    frame_got[k][fidx] += 1;
                                    frame_sts[k][fidx] = sts;
                                    frame_done[k][fidx] = cur_us;
                                }
                            }
                            let _ = flush_session_tx(
                                rx,
                                cur_us,
                                &sock,
                                Some(peer),
                                #[cfg(target_os = "linux")]
                                &mut tx_batch,
                                #[cfg(target_os = "linux")]
                                &mut gso_tx,
                                false,
                                &mut dummy_gso,
                                32,
                            );
                            let next_d = rx.next_timeout_us(cur_us).unwrap_or(cur_us + 2_000);
                            due_us[k] = next_d;
                            earliest = earliest.min(next_d);
                        }
                        let now2_us = t0.elapsed().as_micros() as u64;
                        if earliest > now2_us {
                            let _ = poll_deadline(&mut poll, &mut events, Duration::from_micros((earliest - now2_us).min(2_000)));
                        }
                    } else {
                        let _ = poll_deadline(&mut poll, &mut events, Duration::from_millis(5));
                    }
                }

                let mut frames_ok = 0u64;
                let mut jitters = Vec::with_capacity(per_w * total_frames);
                for k in 0..per_w {
                    let mut deltas = Vec::with_capacity(total_frames);
                    let mut min_d = i64::MAX;
                    for f in 0..total_frames {
                        if frame_got[k][f] == frame_exp[k][f] && frame_exp[k][f] > 0 {
                            frames_ok += 1;
                            let d = frame_done[k][f] as i64 - frame_sts[k][f] as i64;
                            deltas.push(d);
                            min_d = min_d.min(d);
                        }
                    }
                    for d in deltas {
                        jitters.push((d - min_d).max(0) as u64);
                    }
                }
                let mut fec_rec = 0u64;
                let mut pkts_drop = 0u64;
                for s in &sessions {
                    let st = s.stats();
                    fec_rec += st.pkts_fec_recovered;
                    pkts_drop += st.pkts_dropped;
                }
                ((per_w * total_frames) as u64, frames_ok, bad_stamps, fec_rec, pkts_drop, jitters)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let wall_s = t0_all.elapsed().as_secs_f64();
    let cpu_ms = read_proc_cpu_ms() - cpu0;
    let rss = rss_mb();
    let (mut f_tot, mut f_ok, mut bad_s, mut fec_r, mut p_drop) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut all_jit = Vec::with_capacity(streams * total_frames);
    for (a, b, c, d, e, j) in worker_res {
        f_tot += a; f_ok += b; bad_s += c; fec_r += d; p_drop += e; all_jit.extend(j);
    }
    all_jit.sort_unstable();
    let p50 = all_jit.get(all_jit.len() / 2).copied().unwrap_or(0) as f64 / 1000.0;
    let p95 = all_jit.get((all_jit.len() * 95) / 100).copied().unwrap_or(0) as f64 / 1000.0;
    let p99 = all_jit.get((all_jit.len() * 99) / 100).copied().unwrap_or(0) as f64 / 1000.0;
    let pmax = all_jit.last().copied().unwrap_or(0) as f64 / 1000.0;
    let f_bad = f_tot.saturating_sub(f_ok);
    println!(
        "{{\"impl\":\"rust\",\"role\":\"swarm-rx\",\"streams\":{streams},\"workers\":{workers},\"frames_total\":{f_tot},\"frames_ok\":{f_ok},\"frames_bad\":{f_bad},\"bad_stamps\":{bad_s},\"pkts_fec_recovered\":{fec_r},\"pkts_dropped\":{p_drop},\"jit_p50_ms\":{p50:.3},\"jit_p95_ms\":{p95:.3},\"jit_p99_ms\":{p99:.3},\"jit_max_ms\":{pmax:.3},\"wall_s\":{wall_s:.4},\"cpu_ms\":{cpu_ms:.2},\"rss_mb\":{rss:.2}}}"
    );
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: wan_bench <wan-tx|wan-rx|wan-relay|wan-swarm-tx|wan-swarm-rx> [flags...]");
        std::process::exit(2);
    }
    match args[1].as_str() {
        "wan-tx" => run_tx(&args[2..]),
        "wan-rx" => run_rx(&args[2..]),
        "wan-relay" => run_relay(&args[2..]),
        "wan-swarm-tx" => run_swarm_tx(&args[2..]),
        "wan-swarm-rx" => run_swarm_rx(&args[2..]),
        other => {
            eprintln!("unknown subcommand: {other}");
            std::process::exit(2);
        }
    }
}
