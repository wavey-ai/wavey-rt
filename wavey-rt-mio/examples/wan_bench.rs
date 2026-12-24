//! Real-UDP WAN benchmark & cut-through relay CLI for Rust `wavey-rt`
//! (`wan-tx`, `wan-rx`, `wan-relay`, `wan-swarm-tx`, `wan-swarm-rx`).
//!
//! 100% wire-compatible and AES-256-GCM-compatible with `wavey-rt-blood/wan_lab.blood`.
//!
//! Every loop drives `wavey_rt_core::Session` directly and is written once,
//! generic over its datapath ([`Io`]):
//!
//! * `--io uring` (Linux): [`wavey_rt_mio::uring::Ring`]. Multishot receive
//!   into provided buffers, sends written in place into the ring's arena
//!   (`SEND`, or `SENDMSG` with an inline `UDP_SEGMENT` for GSO trains), and
//!   one `io_uring_enter` per loop turn that submits the sends and waits for
//!   the next datagram or deadline.
//! * `--io epoll` (and every other system): `recvmmsg(64)` / `sendmmsg(64)` /
//!   `sendmsg` + `UDP_SEGMENT` control message on Linux, one call per
//!   datagram elsewhere, with a single-syscall wait ([`wavey_rt_mio::Waiter`])
//!   whose readiness report decides whether a socket is read at all.
//! * `--io auto` (default): the ring when [`wavey_rt_mio::uring::probe`] says
//!   it works here, else the epoll path. The choice is printed on stderr; the
//!   JSON line on stdout is the same for both. Without `--io`, the
//!   environment variable `WAN_BENCH_IO` picks (for scripts that cannot
//!   change a command line).

use mio::{Events, Interest, Poll, Token};
use socket2::{Domain, Protocol, Socket, Type};
use std::env;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, COMMON_HDR_LEN};
use wavey_rt_core::{
    DeliveredPacket, DeliveryMode, FecMode, Priority, Session, SessionConfig, SessionCrypto,
    DEFAULT_MTU_PAYLOAD as MTU,
};
use wavey_rt_mio::Waiter;

const BUF_BYTES: usize = 32 * 1024 * 1024;
/// Room for one datagram in a receive or send slot.
const DGRAM_CAP: usize = MAX_DATAGRAM_LEN + 64;
/// Most bytes of one GSO train.
const MAX_GSO_BYTES: usize = 60_000;
/// Most datagrams of one GSO train (`UDP_MAX_SEGMENTS` is 64 up to Linux 6.8).
const MAX_GSO_SEGS: usize = 64;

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

#[inline]
fn us_since(t: Instant, t0: Instant) -> u64 {
    t.saturating_duration_since(t0).as_micros() as u64
}

/// The moment `us` on the clock that started at `t0`.
#[inline]
fn at_us(t0: Instant, us: u64) -> Instant {
    t0 + Duration::from_micros(us)
}

// ---------------------------------------------------------------------------
// Datapath
// ---------------------------------------------------------------------------

/// Datagrams and bytes handed to the kernel, and what it refused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct IoCounters {
    wire_pkts: u64,
    wire_bytes: u64,
    /// Sends (datagrams or GSO trains) that did not leave.
    send_errors: u64,
    /// GSO trains the kernel would not cut; the ring sent them again as
    /// plain datagrams.
    gso_resent: u64,
    /// Receives that ended in an error. The socket goes on receiving (else
    /// the run ends, see [`Io::wait`]).
    recv_errors: u64,
}

impl IoCounters {
    fn add(&mut self, o: &IoCounters) {
        self.wire_pkts += o.wire_pkts;
        self.wire_bytes += o.wire_bytes;
        self.send_errors += o.send_errors;
        self.gso_resent += o.gso_resent;
        self.recv_errors += o.recv_errors;
    }

    /// What went wrong, one line on stderr for each kind (none normally).
    fn report(&self, role: &str) {
        for (n, what) in [
            (self.send_errors, "sends refused by the kernel"),
            (self.gso_resent, "GSO trains refused, sent again as plain datagrams"),
            (self.recv_errors, "receive errors"),
        ] {
            if n != 0 {
                eprintln!("wan_bench {role}: {n} {what}");
            }
        }
    }
}

/// The text of a run that ended because its datapath failed. (The caller
/// prints it and exits with a non-zero status: no JSON line, which would
/// look like a result.)
fn io_failed(role: &str, e: &io::Error) -> String {
    format!("wan_bench {role}: the datapath failed: {e}")
}

/// The sockets of one loop (one thread): receive, send and the wait between
/// turns. A loop turn is `drain` (what arrived), the sessions' work with
/// `send_with` for every datagram or train they produce, then `wait`.
trait Io {
    /// Name printed on stderr.
    const NAME: &'static str;

    /// Adds a socket and returns its token (0, 1, ... in the order added).
    /// A `connected` socket receives without source addresses.
    fn add(&mut self, sock: mio::net::UdpSocket, connected: bool) -> usize;

    /// Hands every datagram that has arrived, at most `max` per socket, to
    /// `f(arrival, token, source, datagram)`. `arrival` is `now` (the
    /// caller's clock read of this turn), unless `restamp` is set and the
    /// datapath reads datagrams from the kernel after `now` was taken: then
    /// it is a clock read made after each batch came back from the kernel,
    /// so it is never earlier than a datagram's arrival.
    fn drain<F>(&mut self, now: Instant, restamp: bool, max: usize, f: F)
    where
        F: FnMut(Instant, usize, Option<SocketAddr>, &mut [u8]);

    /// Sends what `fill` writes into a buffer of `cap` bytes on socket
    /// `tok` (to `to`, or to the connected peer). `fill` returns
    /// `(len, segment)`: `len` bytes, as a GSO train of `segment`-byte
    /// datagrams (the last may be shorter) when `segment != 0` and
    /// `len > segment`, else as one datagram; `len == 0` sends nothing.
    /// Trains need `cap > DGRAM_CAP`. Returns `false` when the socket
    /// refuses sends for now ([`Io::blocked`]): that `fill` may not have been
    /// called, and no later one is before the next `wait`, so what has not
    /// been produced yet stays where it is.
    fn send_with<F>(&mut self, tok: usize, to: Option<SocketAddr>, cap: usize, fill: F) -> bool
    where
        F: FnOnce(&mut [u8]) -> (usize, usize);

    /// Marks the end of a batch of sends: what has been queued must not wait
    /// for the next batch to be built.
    fn kick(&mut self);

    /// Flushes every send and sleeps until a socket is readable or `until`
    /// has come (if it has already: flush and look, do not sleep). A point in
    /// time and not a duration, because what the loop does between working it
    /// out and sleeping, the sends above all, must not move it. An error
    /// means that the datapath no longer works (the wait itself fails, or a
    /// socket has stopped receiving): a loop that went on would only spin.
    fn wait(&mut self, until: Instant) -> io::Result<()>;

    /// A send on socket `tok` was refused since the last `wait`. Always so
    /// after a `send_with` that returned `false`.
    fn blocked(&self, tok: usize) -> bool;

    fn counters(&self) -> IoCounters;
}

/// Sends `buf` on a connected socket in one `sendmsg`. With `seg != 0` the
/// kernel cuts it into datagrams of `seg` bytes (UDP GSO), asked for with a
/// `UDP_SEGMENT` control message on this one call: the socket option is never
/// touched, so a train costs one system call (it was `setsockopt` + `send`
/// whenever the segment size changed, which is every train that ends in a
/// shorter datagram or follows a single one).
#[cfg(target_os = "linux")]
fn send_train(fd: libc::c_int, buf: &[u8], seg: usize) -> bool {
    const UDP_SEGMENT: libc::c_int = 103;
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
        // SAFETY: `CMSG_SPACE` is arithmetic on its argument.
        msg.msg_controllen = unsafe { libc::CMSG_SPACE(2) } as _;
        // SAFETY: `ctl` is aligned for a `cmsghdr` and holds CMSG_SPACE(2)
        // bytes, so the header and its two data bytes are in bounds.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_UDP;
            (*cmsg).cmsg_type = UDP_SEGMENT;
            (*cmsg).cmsg_len = libc::CMSG_LEN(2) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<u16>(), seg as u16);
        }
    }
    // SAFETY: `msg` points at `iov` and `ctl`, both alive across the call;
    // the kernel only reads them.
    let rc = unsafe { libc::sendmsg(fd, &msg, libc::MSG_DONTWAIT) };
    rc > 0
}

/// Most receive errors taken from one socket in one turn. Each read reports
/// (and clears) one pending error; what lies behind it is still there.
const MAX_RECV_ERRORS: usize = 8;

/// What a receive that returned an error says about its socket.
enum RecvFailure {
    /// No datagram is waiting.
    Empty,
    /// A signal came first: read again.
    Interrupted,
    /// A pending error was reported, such as the ICMP answer to an earlier
    /// send. Datagrams may be waiting behind it, and no new edge will say so.
    Reported,
    /// The descriptor cannot receive (the errors after which the ring does
    /// not re-arm a receive either).
    Broken,
}

fn recv_failure(e: &io::Error) -> RecvFailure {
    match e.kind() {
        io::ErrorKind::WouldBlock => RecvFailure::Empty,
        io::ErrorKind::Interrupted => RecvFailure::Interrupted,
        _ => match e.raw_os_error() {
            Some(
                libc::EBADF | libc::ENOTSOCK | libc::EINVAL | libc::EOPNOTSUPP | libc::EFAULT,
            )
            | None => RecvFailure::Broken,
            Some(_) => RecvFailure::Reported,
        },
    }
}

#[cfg(target_os = "linux")]
const BATCH: usize = 64;

// Fast Linux recvmmsg(64) batch helper: initializes descriptors once and resets
// only `0..last_cnt` on subsequent calls, with `msg_name = null` when connected!
#[cfg(target_os = "linux")]
struct LinuxBatchRx {
    bufs: Vec<[u8; DGRAM_CAP]>,
    iovs: Vec<libc::iovec>,
    addrs: Vec<libc::sockaddr_in>,
    msgs: Vec<libc::mmsghdr>,
    last_cnt: usize,
    last_connected: bool,
}

#[cfg(target_os = "linux")]
impl LinuxBatchRx {
    fn new() -> Self {
        // SAFETY (all three): all-zero is a valid value of these plain C structs.
        Self {
            bufs: vec![[0u8; DGRAM_CAP]; BATCH],
            iovs: vec![unsafe { std::mem::zeroed() }; BATCH],
            addrs: vec![unsafe { std::mem::zeroed() }; BATCH],
            msgs: vec![unsafe { std::mem::zeroed() }; BATCH],
            last_cnt: BATCH,
            last_connected: false,
        }
    }

    /// One `recvmmsg`: the number of datagrams now in `bufs[..n]` (lengths
    /// in `msgs[i].msg_len`), at least one.
    fn recv(&mut self, fd: libc::c_int, connected: bool) -> io::Result<usize> {
        let reset_n = if connected != self.last_connected {
            self.last_connected = connected;
            BATCH
        } else {
            self.last_cnt
        };
        for i in 0..reset_n {
            self.iovs[i].iov_base = self.bufs[i].as_mut_ptr() as *mut libc::c_void;
            self.iovs[i].iov_len = DGRAM_CAP;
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
        // SAFETY: `msgs` holds BATCH headers whose iovecs and name slots
        // point into `bufs` and `addrs`, which live as long as `self`.
        let n = unsafe {
            libc::recvmmsg(
                fd,
                self.msgs.as_mut_ptr(),
                BATCH as libc::c_uint,
                libc::MSG_DONTWAIT,
                std::ptr::null_mut(),
            )
        };
        if n <= 0 {
            // Read first: nothing below may touch errno.
            let e = io::Error::last_os_error();
            self.last_cnt = 0;
            return Err(e);
        }
        self.last_cnt = n as usize;
        Ok(n as usize)
    }

    #[inline]
    fn peer(&self, i: usize) -> SocketAddr {
        let sa = self.addrs[i];
        let ip = std::net::Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr));
        SocketAddr::from((ip, u16::from_be(sa.sin_port)))
    }
}

#[cfg(target_os = "linux")]
struct LinuxBatchTx {
    bufs: Vec<[u8; DGRAM_CAP]>,
    lens: Vec<usize>,
    named: Vec<bool>,
    addrs: Vec<libc::sockaddr_in>,
    iovs: Vec<libc::iovec>,
    msgs: Vec<libc::mmsghdr>,
    count: usize,
}

#[cfg(target_os = "linux")]
impl LinuxBatchTx {
    fn new() -> Self {
        // SAFETY (all three): all-zero is a valid value of these plain C structs.
        Self {
            bufs: vec![[0u8; DGRAM_CAP]; BATCH],
            lens: vec![0; BATCH],
            named: vec![false; BATCH],
            addrs: vec![unsafe { std::mem::zeroed() }; BATCH],
            iovs: vec![unsafe { std::mem::zeroed() }; BATCH],
            msgs: vec![unsafe { std::mem::zeroed() }; BATCH],
            count: 0,
        }
    }

    #[inline]
    fn commit(&mut self, len: usize, peer: Option<SocketAddr>) {
        let i = self.count;
        self.lens[i] = len;
        self.named[i] = false;
        if let Some(SocketAddr::V4(v4)) = peer {
            // SAFETY: all-zero is a valid `sockaddr_in`.
            let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = v4.port().to_be();
            sa.sin_addr.s_addr = u32::from_ne_bytes(v4.ip().octets());
            self.addrs[i] = sa;
            self.named[i] = true;
        }
        self.count += 1;
    }

    /// One `sendmmsg` of everything committed: `(datagrams, bytes)` taken by
    /// the kernel.
    fn flush(&mut self, fd: libc::c_int) -> (usize, u64) {
        if self.count == 0 {
            return (0, 0);
        }
        let n = self.count;
        for i in 0..n {
            self.iovs[i].iov_base = self.bufs[i].as_mut_ptr() as *mut libc::c_void;
            self.iovs[i].iov_len = self.lens[i];
            if self.named[i] {
                self.msgs[i].msg_hdr.msg_name =
                    &mut self.addrs[i] as *mut libc::sockaddr_in as *mut libc::c_void;
                self.msgs[i].msg_hdr.msg_namelen =
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            } else {
                self.msgs[i].msg_hdr.msg_name = std::ptr::null_mut();
                self.msgs[i].msg_hdr.msg_namelen = 0;
            }
            self.msgs[i].msg_hdr.msg_iov = &mut self.iovs[i];
            self.msgs[i].msg_hdr.msg_iovlen = 1;
            self.msgs[i].msg_hdr.msg_control = std::ptr::null_mut();
            self.msgs[i].msg_hdr.msg_controllen = 0;
            self.msgs[i].msg_hdr.msg_flags = 0;
            self.msgs[i].msg_len = 0;
        }
        // SAFETY: the first `n` headers point at iovecs, buffers and
        // addresses owned by `self`; the kernel only reads them.
        let sent = unsafe {
            libc::sendmmsg(fd, self.msgs.as_mut_ptr(), n as libc::c_uint, libc::MSG_DONTWAIT)
        };
        let ok = if sent > 0 { sent as usize } else { 0 };
        let bytes = self.lens[..ok].iter().map(|&l| l as u64).sum();
        self.count = 0;
        (ok, bytes)
    }
}

struct PollSock {
    sock: mio::net::UdpSocket,
    connected: bool,
    /// The kernel may hold datagrams for this socket: set by a readiness
    /// report (and at registration), cleared by a read that came back short
    /// or found nothing (not by one that only reported an error).
    ready: bool,
    /// The kernel refused a send in this turn.
    blocked: bool,
}

/// The portable datapath: `mio` readiness plus `recvmmsg` / `sendmmsg` /
/// `sendmsg(UDP_SEGMENT)` on Linux, one `recv` / `send` per datagram
/// elsewhere.
///
/// A socket is read only after the wait reported it readable (registration
/// is edge-triggered, so the flag stays up until a read comes back short),
/// and the wait is one system call ([`Waiter`]: `epoll_pwait2` with a
/// nanosecond timeout). A turn woken by a timer therefore costs one call
/// where it cost `ppoll` + `recvmmsg`, and one woken by a datagram two
/// where it cost `ppoll` + `epoll_wait` + `recvmmsg`.
struct PollIo {
    poll: Poll,
    waiter: Waiter,
    socks: Vec<PollSock>,
    #[cfg(target_os = "linux")]
    rx: LinuxBatchRx,
    #[cfg(target_os = "linux")]
    tx: LinuxBatchTx,
    /// Socket of the datagrams waiting in `tx`.
    #[cfg(target_os = "linux")]
    tx_tok: usize,
    /// Train buffer on Linux (taken on the first train), the one datagram
    /// buffer elsewhere.
    scratch: Vec<u8>,
    c: IoCounters,
    /// A socket has stopped receiving: the next wait returns this.
    failed: Option<io::Error>,
}

impl PollIo {
    fn new() -> Self {
        Self {
            poll: Poll::new().expect("poll"),
            waiter: Waiter::new(16),
            socks: Vec::new(),
            #[cfg(target_os = "linux")]
            rx: LinuxBatchRx::new(),
            #[cfg(target_os = "linux")]
            tx: LinuxBatchTx::new(),
            #[cfg(target_os = "linux")]
            tx_tok: 0,
            scratch: if cfg!(target_os = "linux") {
                Vec::new()
            } else {
                vec![0u8; DGRAM_CAP]
            },
            c: IoCounters::default(),
            failed: None,
        }
    }

    /// Accounts for a receive on socket `i` that returned `e`, the
    /// `errors`-th of this turn. `true`: read the socket again.
    #[cold]
    fn recv_failed(&mut self, i: usize, e: &io::Error, errors: &mut usize) -> bool {
        match recv_failure(e) {
            RecvFailure::Empty => {
                self.socks[i].ready = false;
                false
            }
            RecvFailure::Interrupted => true,
            RecvFailure::Reported => {
                self.c.recv_errors += 1;
                *errors += 1;
                // At the limit the socket stays marked and the next turn,
                // which then does not sleep, goes on.
                *errors < MAX_RECV_ERRORS
            }
            RecvFailure::Broken => {
                self.c.recv_errors += 1;
                self.socks[i].ready = false;
                self.failed.get_or_insert(io::Error::new(
                    e.kind(),
                    format!("socket {i} stopped receiving: {e}"),
                ));
                false
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn flush_batch(&mut self) {
        use std::os::fd::AsRawFd;
        let n = self.tx.count;
        if n == 0 {
            return;
        }
        let (ok, bytes) = self.tx.flush(self.socks[self.tx_tok].sock.as_raw_fd());
        self.c.wire_pkts += ok as u64;
        self.c.wire_bytes += bytes;
        if ok < n {
            self.socks[self.tx_tok].blocked = true;
            self.c.send_errors += (n - ok) as u64;
        }
    }
}

impl Io for PollIo {
    const NAME: &'static str = if cfg!(target_os = "linux") {
        "epoll"
    } else {
        "poll"
    };

    fn add(&mut self, mut sock: mio::net::UdpSocket, connected: bool) -> usize {
        let tok = self.socks.len();
        self.poll
            .registry()
            .register(&mut sock, Token(tok), Interest::READABLE)
            .expect("register");
        self.socks.push(PollSock {
            sock,
            connected,
            ready: true,
            blocked: false,
        });
        tok
    }

    fn drain<F>(&mut self, now: Instant, restamp: bool, max: usize, mut f: F)
    where
        F: FnMut(Instant, usize, Option<SocketAddr>, &mut [u8]),
    {
        for i in 0..self.socks.len() {
            if !self.socks[i].ready {
                continue;
            }
            let connected = self.socks[i].connected;
            let mut total = 0usize;
            let mut errors = 0usize;
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                let fd = self.socks[i].sock.as_raw_fd();
                loop {
                    let n = match self.rx.recv(fd, connected) {
                        Ok(n) => n,
                        Err(e) => {
                            if self.recv_failed(i, &e, &mut errors) {
                                continue;
                            }
                            break;
                        }
                    };
                    // One clock read per batch, taken once the kernel has
                    // handed the batch over: not before any arrival in it.
                    let ts = if restamp { Instant::now() } else { now };
                    for j in 0..n {
                        let peer = if connected { None } else { Some(self.rx.peer(j)) };
                        let len = self.rx.msgs[j].msg_len as usize;
                        f(ts, i, peer, &mut self.rx.bufs[j][..len]);
                    }
                    total += n;
                    if n < BATCH {
                        self.socks[i].ready = false;
                        break;
                    }
                    if total >= max {
                        break;
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            while total < max {
                let s = &self.socks[i].sock;
                let res = if connected {
                    s.recv(&mut self.scratch).map(|n| (n, None))
                } else {
                    s.recv_from(&mut self.scratch).map(|(n, p)| (n, Some(p)))
                };
                match res {
                    Ok((len, peer)) => {
                        // No batch receive here: one read per datagram keeps
                        // the stamp at or after its arrival.
                        let ts = if restamp { Instant::now() } else { now };
                        f(ts, i, peer, &mut self.scratch[..len]);
                        total += 1;
                    }
                    Err(e) => {
                        if !self.recv_failed(i, &e, &mut errors) {
                            break;
                        }
                    }
                }
            }
        }
    }

    fn send_with<F>(&mut self, tok: usize, to: Option<SocketAddr>, cap: usize, fill: F) -> bool
    where
        F: FnOnce(&mut [u8]) -> (usize, usize),
    {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            if cap > DGRAM_CAP {
                // A train: built in the scratch buffer, sent at once.
                self.flush_batch();
                if self.socks[tok].blocked {
                    return false;
                }
                if self.scratch.len() < cap {
                    self.scratch.resize(cap, 0);
                }
                let (len, seg) = fill(&mut self.scratch[..cap]);
                if len == 0 {
                    return true;
                }
                let pkts = if seg != 0 && len > seg {
                    len.div_ceil(seg)
                } else {
                    1
                };
                let fd = self.socks[tok].sock.as_raw_fd();
                if send_train(fd, &self.scratch[..len], if pkts > 1 { seg } else { 0 }) {
                    self.c.wire_pkts += pkts as u64;
                    self.c.wire_bytes += len as u64;
                } else {
                    self.socks[tok].blocked = true;
                    self.c.send_errors += 1;
                }
                return !self.socks[tok].blocked;
            }
            if self.tx.count != 0 && (self.tx.count == BATCH || self.tx_tok != tok) {
                self.flush_batch();
            }
            if self.socks[tok].blocked {
                return false;
            }
            self.tx_tok = tok;
            let i = self.tx.count;
            let (len, _) = fill(&mut self.tx.bufs[i][..cap]);
            if len != 0 {
                self.tx.commit(len, to);
            }
            true
        }
        #[cfg(not(target_os = "linux"))]
        {
            if self.socks[tok].blocked {
                return false;
            }
            let cap = cap.min(self.scratch.len());
            let (len, _) = fill(&mut self.scratch[..cap]);
            if len == 0 {
                return true;
            }
            let s = &self.socks[tok].sock;
            let res = match to {
                Some(p) => s.send_to(&self.scratch[..len], p),
                None => s.send(&self.scratch[..len]),
            };
            match res {
                Ok(_) => {
                    self.c.wire_pkts += 1;
                    self.c.wire_bytes += len as u64;
                }
                Err(_) => {
                    self.socks[tok].blocked = true;
                    self.c.send_errors += 1;
                }
            }
            !self.socks[tok].blocked
        }
    }

    #[inline]
    fn kick(&mut self) {
        #[cfg(target_os = "linux")]
        self.flush_batch();
    }

    fn wait(&mut self, until: Instant) -> io::Result<()> {
        if let Some(e) = self.failed.take() {
            return Err(e);
        }
        self.kick();
        // Datagrams left in the kernel by a capped read raise no new edge:
        // look, do not sleep.
        let mut look = false;
        for s in &mut self.socks {
            s.blocked = false;
            look |= s.ready;
        }
        // The clock is read here, with the sends done.
        let timeout = if look {
            Duration::ZERO
        } else {
            until.saturating_duration_since(Instant::now())
        };
        self.waiter.wait(&mut self.poll, Some(timeout))?;
        for r in self.waiter.iter() {
            if r.readable {
                if let Some(s) = self.socks.get_mut(r.token.0) {
                    s.ready = true;
                }
            }
        }
        Ok(())
    }

    #[inline]
    fn blocked(&self, tok: usize) -> bool {
        self.socks[tok].blocked
    }

    fn counters(&self) -> IoCounters {
        self.c
    }
}

/// The `io_uring` datapath: one [`wavey_rt_mio::uring::Ring`] per loop.
///
/// Receives are multishot into the ring's provided buffers and reach the
/// sessions from there (decrypted in place, no copy into a harness buffer).
/// Sends are written by `Session::poll_transmit` straight into the ring's
/// arena and leave in the `io_uring_enter` that also waits for the next
/// datagram or deadline, so a turn is one system call. The one exception
/// keeps the first datagrams of a burst from waiting for the rest of it,
/// and a burst from reaching the receiver's socket buffer all at once: a
/// finished batch of `KICK_PKTS` datagrams or more, or 64 single ones, is
/// submitted before anything else is built (the epoll path sends each
/// train and each 64 datagrams as it completes them).
#[cfg(target_os = "linux")]
struct UringIo {
    ring: wavey_rt_mio::uring::Ring,
    ids: Vec<wavey_rt_mio::uring::SockId>,
    /// The ring holds its own descriptors; these keep the harness's.
    socks: Vec<mio::net::UdpSocket>,
    /// Datagrams queued since the last submit.
    unsub: usize,
    kicked: bool,
    /// Per socket: a send was refused in this turn.
    blocked: Vec<bool>,
    log: UringLog,
}

/// What [`UringIo`] has sent, and what its ring reported besides datagrams.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct UringLog {
    /// Largest datagram sent (to turn a failed train's bytes into packets).
    max_dgram: usize,
    c: IoCounters,
    /// The datapath has stopped working: the next wait returns this.
    failed: Option<io::Error>,
}

#[cfg(target_os = "linux")]
impl UringLog {
    /// A send of `bytes` bytes counted as sent did not leave.
    fn lost(&mut self, bytes: u32) {
        let pkts = (bytes as usize).div_ceil(self.max_dgram.max(1));
        self.c.send_errors += 1;
        self.c.wire_bytes = self.c.wire_bytes.saturating_sub(u64::from(bytes));
        self.c.wire_pkts = self.c.wire_pkts.saturating_sub(pkts as u64);
    }

    /// Accounts for a completion that is not a datagram.
    #[cold]
    fn note(&mut self, ev: &wavey_rt_mio::uring::Event<'_>) {
        use wavey_rt_mio::uring::Event;
        match *ev {
            Event::SendError { bytes, .. }
            | Event::GsoRefused {
                resent: false,
                bytes,
                ..
            } => self.lost(bytes),
            // The event does not say how long the lost train was.
            Event::GsoDisabled { resent: false, .. } => self.c.send_errors += 1,
            Event::GsoDisabled { .. } | Event::GsoRefused { .. } => self.c.gso_resent += 1,
            Event::RecvError {
                token,
                errno,
                rearmed,
                ..
            } => {
                self.c.recv_errors += 1;
                if !rearmed {
                    let e = io::Error::from_raw_os_error(errno);
                    self.failed.get_or_insert(io::Error::new(
                        e.kind(),
                        format!("socket {token} stopped receiving: {e}"),
                    ));
                }
            }
            Event::Recv { .. } | Event::Wake => {}
        }
    }
}

/// Queued datagrams that count as a finished batch for [`UringIo`]: a full
/// pacing quantum or GSO train. Fewer (a feedback datagram per stream, the
/// tail of a frame) ride with whatever is built next, or with the wait.
#[cfg(target_os = "linux")]
const KICK_PKTS: usize = 32;

#[cfg(target_os = "linux")]
impl UringIo {
    fn new() -> std::io::Result<Self> {
        let ring = wavey_rt_mio::uring::Ring::new(&wavey_rt_mio::uring::Config::default())?;
        Ok(Self {
            ring,
            ids: Vec::new(),
            socks: Vec::new(),
            unsub: 0,
            kicked: false,
            blocked: Vec::new(),
            log: UringLog::default(),
        })
    }

    /// Submits in the middle of a turn, and marks the sockets that have
    /// begun to refuse: a refusal is a completion that is only taken by the
    /// next `drain`, and until then more of the burst would be built into it.
    fn submit_now(&mut self) {
        match self.ring.submit() {
            Ok(0) => {}
            Ok(_) => {
                let blocked = &mut self.blocked;
                self.ring.failed_sends(|tok, _| blocked[tok as usize] = true);
            }
            Err(e) => {
                self.log.failed.get_or_insert(e);
                self.blocked.fill(true);
            }
        }
        self.unsub = 0;
        self.kicked = false;
    }

    /// Reserves room for one send, submitting what is queued if there is
    /// none, and lets `fill` write it. `false`: nothing was queued.
    fn queue<F>(&mut self, tok: usize, to: Option<SocketAddr>, cap: usize, fill: F) -> bool
    where
        F: FnOnce(&mut [u8]) -> (usize, usize),
    {
        // A finished batch, or as many single datagrams as the epoll path
        // puts in one `sendmmsg`, leaves before anything more is built.
        if self.kicked || self.unsub >= MAX_GSO_SEGS {
            self.submit_now();
        }
        let id = self.ids[tok];
        let train = cap > DGRAM_CAP;
        let mut fill = Some(fill);
        // Back-pressure (arena, submission queue or slots full) clears with
        // a submit; the second attempt then starts from an empty arena.
        for _ in 0..3 {
            if self.blocked[tok] {
                return false;
            }
            let res = if train {
                self.ring.reserve(id, to, cap)
            } else {
                self.ring.reserve_datagram(id, to, cap)
            };
            match res {
                Ok(mut buf) => {
                    let Some(fill) = fill.take() else { return false };
                    let (len, seg) = fill(&mut buf[..]);
                    if len == 0 {
                        return true;
                    }
                    let pkts = if seg != 0 && len > seg {
                        len.div_ceil(seg)
                    } else {
                        1
                    };
                    let queued = if pkts > 1 {
                        buf.commit_gso(len, seg)
                    } else {
                        buf.commit(len)
                    };
                    if queued.is_err() {
                        break;
                    }
                    let log = &mut self.log;
                    log.max_dgram = log.max_dgram.max(if pkts > 1 { seg } else { len });
                    log.c.wire_pkts += pkts as u64;
                    log.c.wire_bytes += len as u64;
                    self.unsub += pkts;
                    return true;
                }
                Err(e) if e.is_backpressure() => self.submit_now(),
                Err(_) => break,
            }
        }
        self.log.c.send_errors += 1;
        false
    }
}

#[cfg(target_os = "linux")]
impl Io for UringIo {
    const NAME: &'static str = "uring";

    fn add(&mut self, sock: mio::net::UdpSocket, connected: bool) -> usize {
        let tok = self.ids.len();
        let id = self
            .ring
            .register_socket(&sock, tok as u64)
            .expect("uring: register socket");
        if connected {
            self.ring.arm_recv(id).expect("uring: arm recv");
        } else {
            self.ring.arm_recv_from(id).expect("uring: arm recvmsg");
        }
        self.ids.push(id);
        self.blocked.push(false);
        self.socks.push(sock);
        tok
    }

    fn drain<F>(&mut self, now: Instant, _restamp: bool, max: usize, mut f: F)
    where
        F: FnMut(Instant, usize, Option<SocketAddr>, &mut [u8]),
    {
        use wavey_rt_mio::uring::Event;
        // Every completion here was posted by the `io_uring_enter` that
        // ended before `now` was read, so `now` is not earlier than any
        // arrival: no further clock read.
        let mut cq = self.ring.completions();
        let mut n = 0usize;
        while n < max {
            match cq.next() {
                Some(Event::Recv {
                    token, addr, data, ..
                }) => {
                    f(now, token as usize, addr, data);
                    n += 1;
                }
                Some(ev) => self.log.note(&ev),
                None => break,
            }
        }
    }

    fn send_with<F>(&mut self, tok: usize, to: Option<SocketAddr>, cap: usize, fill: F) -> bool
    where
        F: FnOnce(&mut [u8]) -> (usize, usize),
    {
        let queued = self.queue(tok, to, cap, fill);
        // Whatever the reason, and whether or not a completion will tell.
        self.blocked[tok] |= !queued;
        queued
    }

    #[inline]
    fn kick(&mut self) {
        if self.unsub >= KICK_PKTS {
            self.kicked = true;
        }
    }

    fn wait(&mut self, until: Instant) -> io::Result<()> {
        if let Some(e) = self.log.failed.take() {
            return Err(e);
        }
        // Submits every queued send and waits for one completion (a
        // datagram, a send error) or the deadline, in one system call. (Two
        // before Linux 6.12 when a burst goes out: its timer could only
        // start after the sends.)
        self.ring.submit_and_wait_until(1, until)?;
        self.unsub = 0;
        self.kicked = false;
        self.blocked.fill(false);
        Ok(())
    }

    #[inline]
    fn blocked(&self, tok: usize) -> bool {
        self.blocked[tok]
    }

    fn counters(&self) -> IoCounters {
        self.log.c
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IoKind {
    Poll,
    #[cfg(target_os = "linux")]
    Uring,
}

/// The datapath asked for: `--io`, else a non-empty `WAN_BENCH_IO`
/// (`from_env`), else `auto`.
fn wanted_io(args: &[String], from_env: Option<&str>) -> String {
    let def = from_env.filter(|v| !v.is_empty()).unwrap_or("auto");
    arg_str(args, "--io", def)
}

/// Reads `--io auto|uring|epoll` (default: the `WAN_BENCH_IO` environment
/// variable, else `auto`) and says on stderr what the run uses.
fn choose_io(args: &[String], role: &str) -> IoKind {
    let want = wanted_io(args, env::var("WAN_BENCH_IO").ok().as_deref());
    let kind = match want.as_str() {
        "epoll" | "poll" => IoKind::Poll,
        "auto" | "uring" => {
            #[cfg(target_os = "linux")]
            match wavey_rt_mio::uring::probe() {
                Ok(_) => IoKind::Uring,
                Err(e) => {
                    if want == "uring" {
                        eprintln!("wan_bench {role}: io_uring is not usable here ({e})");
                    }
                    IoKind::Poll
                }
            }
            #[cfg(not(target_os = "linux"))]
            IoKind::Poll
        }
        other => {
            eprintln!("wan_bench {role}: unknown --io {other} (auto, uring or epoll)");
            std::process::exit(2);
        }
    };
    let name = match kind {
        IoKind::Poll => PollIo::NAME,
        #[cfg(target_os = "linux")]
        IoKind::Uring => UringIo::NAME,
    };
    eprintln!("wan_bench {role}: io={name}");
    kind
}

/// A datapath of the chosen kind for the calling thread.
enum AnyIo {
    Poll(Box<PollIo>),
    #[cfg(target_os = "linux")]
    Uring(Box<UringIo>),
}

fn make_io(kind: IoKind) -> AnyIo {
    match kind {
        IoKind::Poll => AnyIo::Poll(Box::new(PollIo::new())),
        #[cfg(target_os = "linux")]
        IoKind::Uring => match UringIo::new() {
            Ok(io) => AnyIo::Uring(Box::new(io)),
            Err(e) => {
                eprintln!("wan_bench: io_uring ring failed ({e}); this thread uses epoll");
                AnyIo::Poll(Box::new(PollIo::new()))
            }
        },
    }
}

/// Runs `$body` with `$io` bound to the datapath inside `$any`, compiled
/// once per datapath type (no dynamic dispatch on the hot path).
macro_rules! with_io {
    ($any:expr, $io:ident => $body:expr) => {
        match $any {
            AnyIo::Poll(mut boxed) => {
                let $io = &mut *boxed;
                $body
            }
            #[cfg(target_os = "linux")]
            AnyIo::Uring(mut boxed) => {
                let $io = &mut *boxed;
                $body
            }
        }
    };
}

/// A datagram that did not fit the train it was produced for (it is longer
/// than that train's segment size) and opens the next one. One per socket:
/// when the socket refuses in between, it waits here for the next turn.
struct Carry {
    len: usize,
    buf: Box<[u8; MAX_DATAGRAM_LEN]>,
}

impl Carry {
    fn new() -> Self {
        Self {
            len: 0,
            buf: Box::new([0u8; MAX_DATAGRAM_LEN]),
        }
    }
}

/// Sends every datagram `produce` yields now on connected socket `tok` as
/// GSO trains: datagrams of one size back to back, a shorter one closes its
/// train, a longer one opens the next. `produce(out)` writes the next
/// datagram into `out` and returns its length, or `None` when there is none
/// for now. Each train is built in place in the datapath's send buffer.
fn flush_trains<I: Io>(
    io: &mut I,
    tok: usize,
    carry: &mut Carry,
    mut produce: impl FnMut(&mut [u8]) -> Option<usize>,
) {
    let mut more = true;
    while more {
        let ok = io.send_with(tok, None, MAX_GSO_BYTES, |buf| {
            let (mut pos, mut seg, mut pkts) = (0usize, 0usize, 0usize);
            if carry.len != 0 {
                buf[..carry.len].copy_from_slice(&carry.buf[..carry.len]);
                (pos, seg, pkts) = (carry.len, carry.len, 1);
                carry.len = 0;
            }
            while pkts < MAX_GSO_SEGS && pos + MAX_DATAGRAM_LEN <= MAX_GSO_BYTES {
                let Some(w) = produce(&mut buf[pos..pos + MAX_DATAGRAM_LEN]) else {
                    more = false;
                    break;
                };
                if pkts == 0 {
                    seg = w;
                } else if w > seg {
                    carry.buf[..w].copy_from_slice(&buf[pos..pos + w]);
                    carry.len = w;
                    break;
                }
                pos += w;
                pkts += 1;
                if w < seg {
                    break;
                }
            }
            (pos, if pkts > 1 { seg } else { 0 })
        });
        io.kick();
        if !ok {
            break;
        }
    }
}

/// Sends every datagram `produce` yields now on socket `tok`, one datagram
/// per send (batched by the datapath). The caller ends the batch with
/// [`Io::kick`].
fn flush_dgrams<I: Io>(
    io: &mut I,
    tok: usize,
    to: Option<SocketAddr>,
    mut produce: impl FnMut(&mut [u8]) -> Option<usize>,
) {
    loop {
        let mut got = false;
        let ok = io.send_with(tok, to, DGRAM_CAP, |buf| match produce(buf) {
            Some(w) => {
                got = true;
                (w, 0)
            }
            None => (0, 0),
        });
        if !got || !ok {
            break;
        }
    }
}

/// At most `max` datagrams of `sess` that are ready at `now_us`.
#[inline]
fn limited<'a>(
    sess: &'a mut Session,
    now_us: u64,
    max: usize,
) -> impl FnMut(&mut [u8]) -> Option<usize> + 'a {
    let mut rem = max;
    move |out| {
        if rem == 0 {
            return None;
        }
        let (_, w) = sess.poll_transmit(now_us, out)?;
        rem -= 1;
        Some(w)
    }
}

/// Which sessions of a sender loop need a visit: those something happened to
/// (a datagram, a frame, a refused send) and those whose own next timeout has
/// come. The others have, by their own account, nothing to do.
struct Gate {
    dirty: Vec<bool>,
    due: Vec<u64>,
}

impl Gate {
    fn new(n: usize) -> Self {
        Self {
            dirty: vec![true; n],
            due: vec![0; n],
        }
    }

    /// Something happened to session `k`: visit it in this turn (or, during
    /// the visits, in the next).
    #[inline]
    fn touch(&mut self, k: usize) {
        self.dirty[k] = true;
    }

    /// Starts the visit of session `k` (timers run, ready to be polled), or
    /// returns `false` when it needs none before `due[k]`.
    ///
    /// A loop that polls every session on every wake lets the pacer forget a
    /// timeline that has run out by doing so. This one tells it on the next
    /// visit instead, up to the moment before the session's timeout came or
    /// this turn began, so what is sent now is paced as if it had been
    /// polled all along.
    #[inline]
    fn open(&mut self, k: usize, s: &mut Session, now_us: u64) -> bool {
        if !self.dirty[k] && now_us < self.due[k] {
            return false;
        }
        self.dirty[k] = false;
        s.note_tx_idle(now_us.min(self.due[k].saturating_sub(1)));
        s.on_timer(now_us);
        true
    }

    /// Ends the visit: the session has been polled dry (or to its limit).
    /// Returns when it is due next.
    #[inline]
    fn close(&mut self, k: usize, s: &Session, now_us: u64) -> u64 {
        self.due[k] = s.next_timeout_us(now_us).unwrap_or(u64::MAX);
        self.due[k]
    }
}

// ---------------------------------------------------------------------------
// Receive-side frame accounting
// ---------------------------------------------------------------------------

struct FrameLog {
    got: Vec<u16>,
    exp: Vec<u16>,
    sender_ts: Vec<u32>,
    done_us: Vec<u64>,
}

impl FrameLog {
    fn new(total_frames: usize, expected_frags: u16) -> Self {
        Self {
            got: vec![0; total_frames],
            exp: vec![expected_frags; total_frames],
            sender_ts: vec![0; total_frames],
            done_us: vec![0; total_frames],
        }
    }

    /// Notes one delivered packet; `false` when its stamp is wrong.
    #[inline]
    fn note(&mut self, m: &DeliveredPacket, data: &[u8], cur_us: u64) -> bool {
        let fidx = m.frame_id as usize;
        if fidx < self.got.len() {
            self.exp[fidx] = m.frag_count;
            self.got[fidx] += 1;
            self.sender_ts[fidx] = m.sender_ts_us;
            self.done_us[fidx] = cur_us;
        }
        check_stamp(m.frame_id, m.frag_idx, data)
    }

    /// Complete frames, and their jitter (delay above the stream's smallest)
    /// appended to `jitters`.
    fn summarize(&self, jitters: &mut Vec<u64>) -> u64 {
        let mut frames_ok = 0u64;
        let mut deltas = Vec::with_capacity(self.got.len());
        let mut min_delta = i64::MAX;
        for f in 0..self.got.len() {
            if self.got[f] == self.exp[f] && self.exp[f] > 0 {
                frames_ok += 1;
                let d = self.done_us[f] as i64 - self.sender_ts[f] as i64;
                deltas.push(d);
                min_delta = min_delta.min(d);
            }
        }
        jitters.extend(deltas.into_iter().map(|d| (d - min_delta).max(0) as u64));
        frames_ok
    }
}

/// p50, p95, p99 and max of `jitters` (sorted here), in milliseconds.
fn percentiles_ms(jitters: &mut [u64]) -> (f64, f64, f64, f64) {
    jitters.sort_unstable();
    let at = |i: usize| jitters.get(i).copied().unwrap_or(0) as f64 / 1000.0;
    (
        at(jitters.len() / 2),
        at((jitters.len() * 95) / 100),
        at((jitters.len() * 99) / 100),
        jitters.last().copied().unwrap_or(0) as f64 / 1000.0,
    )
}

/// Waits up to `wait` for the first datagram on an unconnected socket:
/// `(length, sender, arrival)`.
fn wait_first(
    sock: &mut mio::net::UdpSocket,
    wait: Duration,
    buf: &mut [u8],
) -> Option<(usize, SocketAddr, Instant)> {
    let mut poll = Poll::new().expect("poll");
    let mut events = Events::with_capacity(4);
    poll.registry()
        .register(sock, Token(0), Interest::READABLE)
        .expect("register");
    let start = Instant::now();
    let got = loop {
        if let Ok((n, peer)) = sock.recv_from(buf) {
            break Some((n, peer, Instant::now()));
        }
        if start.elapsed() > wait {
            break None;
        }
        let _ = poll.poll(&mut events, Some(Duration::from_millis(5)));
    };
    let _ = poll.registry().deregister(sock);
    got
}

// ---------------------------------------------------------------------------
// wan-tx
// ---------------------------------------------------------------------------

struct TxPlan {
    fps: u64,
    total_frames: u64,
    frame_interval_us: u64,
    end_us: u64,
    gso: bool,
}

/// The sender loop of `wan-tx`: one connected socket and one session per
/// destination. Returns the number of frames queued, or why the datapath
/// failed (as every loop here does).
fn tx_loop<I: Io>(
    io: &mut I,
    socks: Vec<mio::net::UdpSocket>,
    sessions: &mut [Session],
    frame_payload: &mut [u8],
    plan: &TxPlan,
) -> io::Result<u32> {
    for s in socks {
        io.add(s, true);
    }
    let n = sessions.len();
    // With one session every wake is for it. With several, a session is
    // visited only when a datagram or a frame arrived for it or its own
    // timer is due.
    let gated = n > 1;
    let mut gate = Gate::new(n);
    let mut carry: Vec<Carry> = (0..n).map(|_| Carry::new()).collect();
    let mut next_fid = 0u32;
    let t0 = Instant::now();

    loop {
        let now = Instant::now();
        let now_us = us_since(now, t0);
        if now_us >= plan.end_us {
            break;
        }

        io.drain(now, false, 256, |_, tok, _, dgram| {
            if dgram.len() >= COMMON_HDR_LEN {
                sessions[tok].on_datagram(now_us, dgram);
                gate.touch(tok);
            }
        });

        while (next_fid as u64) < plan.total_frames
            && (next_fid as u64) * plan.frame_interval_us <= now_us
        {
            let prio = if (next_fid as u64) % plan.fps == 0 {
                Priority::Idr
            } else {
                Priority::Ref
            };
            stamp(frame_payload, next_fid);
            for (k, s) in sessions.iter_mut().enumerate() {
                let _ = s.send_frame(now_us, next_fid, prio, frame_payload);
                gate.touch(k);
            }
            next_fid += 1;
        }

        let mut earliest = plan.end_us;
        if (next_fid as u64) < plan.total_frames {
            earliest = earliest.min((next_fid as u64) * plan.frame_interval_us);
        }
        for (k, s) in sessions.iter_mut().enumerate() {
            if !gated {
                gate.touch(k);
            }
            if !gate.open(k, s, now_us) {
                earliest = earliest.min(gate.due[k]);
                continue;
            }
            if plan.gso {
                flush_trains(io, k, &mut carry[k], limited(s, now_us, 256));
            } else {
                flush_dgrams(io, k, None, limited(s, now_us, 256));
                io.kick();
            }
            earliest = earliest.min(gate.close(k, s, now_us));
            if io.blocked(k) {
                // A refused send left datagrams behind: look again at once.
                gate.touch(k);
                earliest = earliest.min(now_us);
            }
        }

        io.wait(at_us(t0, earliest.min(now_us + 5_000)))?;
    }
    Ok(next_fid)
}

fn run_tx(args: &[String]) -> Result<String, String> {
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
    let gso = arg_u64(args, "--gso", 0) != 0 && cfg!(target_os = "linux");
    let conn_id = arg_u64(args, "--conn-id", 1) as u32;
    let peer_id = arg_u64(args, "--peer-id", 2) as u32;

    let dests: Vec<SocketAddr> = dest_str
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    if dests.is_empty() {
        return Ok("{\"error\":\"invalid --dest\"}".to_string());
    }
    let kind = choose_io(args, "wan-tx");

    let n_dests = dests.len();
    let frame_interval_us = 1_000_000 / fps;
    let frame_bytes = ((rate_mbps * 1_000_000.0 / 8.0) / fps as f64).round() as usize;
    let total_frames = secs * fps;
    let drain_us = latency_ms * 1_000 + rtt_ms * 2_000 + 400_000;

    let mut frame_payload: Vec<u8> = (0..frame_bytes)
        .map(|i| ((i * 37 + i / 7) % 251) as u8)
        .collect();

    // One connected UDP socket per destination -> kernel caches sk_dst_cache + supports GSO!
    let socks: Vec<mio::net::UdpSocket> = dests
        .iter()
        .map(|&dest| {
            let s = bind_udp("0.0.0.0:0".parse().unwrap());
            s.connect(dest).expect("connect udp");
            s
        })
        .collect();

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

    let plan = TxPlan {
        fps,
        total_frames,
        frame_interval_us,
        end_us: total_frames * frame_interval_us + drain_us,
        gso,
    };
    // Built before the CPU clock is read: `cpu_ms` is the loop's.
    let io = make_io(kind);
    let cpu0 = read_proc_cpu_ms();
    let t0 = Instant::now();
    let (next_fid, io_c) = with_io!(io, io => {
        let fid = tx_loop(io, socks, &mut sessions, &mut frame_payload, &plan)
            .map_err(|e| io_failed("wan-tx", &e))?;
        (fid, io.counters())
    });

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
    let wire_pkts = io_c.wire_pkts;
    let wire_mbps = (io_c.wire_bytes as f64 * 8.0) / (secs as f64 * 1_000_000.0);
    let srtt_avg = srtt_sum / n_dests as f64;
    let rttvar_avg = rttvar_sum / n_dests as f64;
    let rss = rss_mb();
    io_c.report("wan-tx");
    Ok(format!(
        "{{\"impl\":\"rust\",\"role\":\"tx\",\"dests\":{n_dests},\"frames\":{next_fid},\"pkts_sent\":{tot_sent},\"pkts_rexmit\":{tot_rxm},\"repairs_pro\":{tot_pro},\"repairs_arq\":{tot_carq},\"overhead_pct\":{ovh_pct:.4},\"wire_pkts\":{wire_pkts},\"wire_mbps\":{wire_mbps:.3},\"srtt_ms\":{srtt_avg:.3},\"rttvar_ms\":{rttvar_avg:.3},\"loss_pct\":{loss_max:.4},\"wall_s\":{wall_s:.4},\"cpu_ms\":{cpu_ms:.2},\"rss_mb\":{rss:.2}}}"
    ))
}

// ---------------------------------------------------------------------------
// wan-rx
// ---------------------------------------------------------------------------

struct RxRun {
    /// Arrival of the first datagram: zero of the session's clock.
    t0: Instant,
    /// Where feedback goes when the socket could not be connected.
    to: Option<SocketAddr>,
    connected: bool,
    idle_stop: Duration,
    max_run: Duration,
}

/// The receiver loop of `wan-rx`, entered once the first datagram has named
/// the sender. Returns `(delivered packets, bad stamps)`.
fn rx_loop<I: Io>(
    io: &mut I,
    sock: mio::net::UdpSocket,
    rx: &mut Session,
    log: &mut FrameLog,
    run: &RxRun,
) -> io::Result<(u64, u64)> {
    let tok = io.add(sock, run.connected);
    let t0 = run.t0;
    let mut last_rx = t0;
    let mut delivered_pkts = 0u64;
    let mut bad_stamps = 0u64;

    loop {
        let now = Instant::now();
        if now.saturating_duration_since(last_rx) > run.idle_stop
            || now.saturating_duration_since(t0) > run.max_run
        {
            break;
        }

        io.drain(now, true, 1024, |ts, _, _, dgram| {
            last_rx = ts;
            if dgram.len() >= COMMON_HDR_LEN {
                rx.on_datagram(us_since(ts, t0), dgram);
            }
        });

        let cur_us = us_since(Instant::now(), t0);
        rx.on_timer(cur_us);

        delivered_pkts += rx.recv_batch_with(cur_us, usize::MAX, |m, data| {
            if !log.note(&m, data, cur_us) {
                bad_stamps += 1;
            }
        }) as u64;

        if rx.has_tx_work() {
            flush_dgrams(io, tok, run.to, limited(rx, cur_us, 64));
            io.kick();
        }

        let next = rx.next_timeout_us(cur_us).unwrap_or(u64::MAX);
        io.wait(at_us(t0, next.min(cur_us + 5_000)))?;
    }
    Ok((delivered_pkts, bad_stamps))
}

fn run_rx(args: &[String]) -> Result<String, String> {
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
    let kind = choose_io(args, "wan-rx");

    let listen_addr: SocketAddr = listen_str.parse().expect("listen addr");
    let total_frames = (secs * fps) as usize;
    let frame_bytes = ((rate_mbps * 1_000_000.0 / 8.0) / fps as f64).round() as usize;
    let expected_frags_default = frame_bytes.div_ceil(MTU) as u16;

    let mut sock = bind_udp(listen_addr);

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

    let mut log = FrameLog::new(total_frames, expected_frags_default);
    let mut bad_stamps = 0u64;
    let mut delivered_pkts = 0u64;
    let mut cpu_ms = 0.0;

    // Built before the first datagram: `cpu_ms` is the loop's, and nothing
    // is set up while the stream already arrives.
    let io = make_io(kind);
    // The first datagram names the sender; the socket is then connected to
    // it, so the kernel filters by source and the loop receives without
    // addresses.
    let mut first = [0u8; DGRAM_CAP];
    if let Some((n, peer, t0)) = wait_first(&mut sock, Duration::from_secs(wait_s), &mut first) {
        let cpu0 = read_proc_cpu_ms();
        let connected = sock.connect(peer).is_ok();
        if n >= COMMON_HDR_LEN {
            rx.on_datagram(0, &mut first[..n]);
        }
        let run = RxRun {
            t0,
            to: if connected { None } else { Some(peer) },
            connected,
            idle_stop: Duration::from_millis(latency_ms + 900),
            max_run: Duration::from_secs(secs + 6),
        };
        (delivered_pkts, bad_stamps) =
            with_io!(io, io => {
                let r = rx_loop(io, sock, &mut rx, &mut log, &run)
                    .map_err(|e| io_failed("wan-rx", &e))?;
                io.counters().report("wan-rx");
                r
            });
        cpu_ms = read_proc_cpu_ms() - cpu0;
    }

    let mut jitters = Vec::with_capacity(total_frames);
    let frames_ok = log.summarize(&mut jitters);
    let (p50, p95, p99, pmax) = percentiles_ms(&mut jitters);

    let sr = rx.stats();
    let frames_bad = (total_frames as u64).saturating_sub(frames_ok);
    let srtt_ms = sr.srtt_us as f64 / 1000.0;
    let rttvar_ms = sr.rttvar_us as f64 / 1000.0;
    let rss = rss_mb();
    Ok(format!(
        "{{\"impl\":\"rust\",\"role\":\"rx\",\"frames_total\":{total_frames},\"frames_ok\":{frames_ok},\"frames_bad\":{frames_bad},\"bad_stamps\":{bad_stamps},\"delivered_pkts\":{delivered_pkts},\"pkts_recv\":{},\"pkts_fec_recovered\":{},\"pkts_dropped\":{},\"tail_naks\":{},\"srtt_ms\":{srtt_ms:.3},\"rttvar_ms\":{rttvar_ms:.3},\"jit_p50_ms\":{p50:.3},\"jit_p95_ms\":{p95:.3},\"jit_p99_ms\":{p99:.3},\"jit_max_ms\":{pmax:.3},\"cpu_ms\":{cpu_ms:.2},\"rss_mb\":{rss:.2}}}",
        sr.pkts_recv, sr.pkts_fec_recovered, sr.pkts_dropped, sr.tail_naks_triggered
    ))
}

// ---------------------------------------------------------------------------
// wan-relay
// ---------------------------------------------------------------------------

struct RelayRun {
    t0: Instant,
    to_in: Option<SocketAddr>,
    in_connected: bool,
    idle_stop: Duration,
    max_run: Duration,
    gso: bool,
}

/// The cut-through loop of `wan-relay`: token 0 is the ingress socket,
/// token 1 the egress socket. Returns the number of units forwarded.
fn relay_loop<I: Io>(
    io: &mut I,
    sock_in: mio::net::UdpSocket,
    sock_out: mio::net::UdpSocket,
    in_sess: &mut Session,
    out_sess: &mut Session,
    run: &RelayRun,
) -> io::Result<u64> {
    let tok_in = io.add(sock_in, run.in_connected);
    let tok_out = io.add(sock_out, true);
    let t0 = run.t0;
    let mut last_rx = t0;
    let mut forwarded = 0u64;
    let mut carry = Carry::new();

    loop {
        let now = Instant::now();
        if now.saturating_duration_since(last_rx) > run.idle_stop
            || now.saturating_duration_since(t0) > run.max_run
        {
            break;
        }

        io.drain(now, true, 1024, |ts, tok, _, dgram| {
            if tok == tok_in {
                last_rx = ts;
                in_sess.on_datagram(us_since(ts, t0), dgram);
            } else {
                out_sess.on_datagram(us_since(ts, t0), dgram);
            }
        });

        let cur_us = us_since(Instant::now(), t0);
        in_sess.on_timer(cur_us);
        out_sess.on_timer(cur_us);

        // Each unit is copied once, from the ingress session's receive slab
        // into the egress session's send slab. `send_unit_shared` would not
        // remove that copy here: a unit only exists as a borrow of the
        // receive slab, so it would first have to be copied into a shared
        // buffer, and with a single next hop nothing shares it.
        forwarded += in_sess.recv_batch_with(cur_us, usize::MAX, |m, data| {
            let _ = out_sess.send_unit(
                cur_us,
                m.frame_id,
                m.frag_idx,
                m.frag_count,
                m.priority,
                data,
            );
        }) as u64;

        if in_sess.has_tx_work() {
            flush_dgrams(io, tok_in, run.to_in, limited(in_sess, cur_us, 64));
            io.kick();
        }
        if run.gso {
            flush_trains(io, tok_out, &mut carry, limited(out_sess, cur_us, 256));
        } else {
            flush_dgrams(io, tok_out, None, limited(out_sess, cur_us, 256));
            io.kick();
        }

        let mut earliest = cur_us + 5_000;
        if let Some(t) = in_sess.next_timeout_us(cur_us) {
            earliest = earliest.min(t);
        }
        if let Some(t) = out_sess.next_timeout_us(cur_us) {
            earliest = earliest.min(t);
        }
        if io.blocked(tok_out) {
            earliest = cur_us;
        }
        io.wait(at_us(t0, earliest))?;
    }
    Ok(forwarded)
}

fn run_relay(args: &[String]) -> Result<String, String> {
    let listen_addr: SocketAddr = arg_str(args, "--listen", "0.0.0.0:9500").parse().unwrap();
    let dest_addr: SocketAddr = arg_str(args, "--dest", "127.0.0.1:9501").parse().unwrap();
    let secs = arg_u64(args, "--secs", 10);
    let wait_s = arg_u64(args, "--wait-s", 20);
    let latency_in_ms = arg_u64(args, "--latency-in-ms", 60);
    let latency_out_ms = arg_u64(args, "--latency-out-ms", 120);
    let rtt_in_ms = arg_u64(args, "--rtt-in-ms", 0);
    let rtt_out_ms = arg_u64(args, "--rtt-out-ms", 0);
    let encrypt = arg_u64(args, "--encrypt", 0) != 0;
    let gso = arg_u64(args, "--gso", 0) != 0 && cfg!(target_os = "linux");
    let kind = choose_io(args, "wan-relay");

    let mut sock_in = bind_udp(listen_addr);
    let sock_out = bind_udp("0.0.0.0:0".parse().unwrap());
    sock_out.connect(dest_addr).expect("connect relay out");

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

    let mut forwarded = 0u64;
    let mut cpu_ms = 0.0;
    let io = make_io(kind); // before the first datagram, as in `wan-rx`
    let mut first = [0u8; DGRAM_CAP];
    if let Some((n, src, t0)) = wait_first(&mut sock_in, Duration::from_secs(wait_s), &mut first) {
        let cpu0 = read_proc_cpu_ms();
        let in_connected = sock_in.connect(src).is_ok();
        in_sess.on_datagram(0, &mut first[..n]);
        let run = RelayRun {
            t0,
            to_in: if in_connected { None } else { Some(src) },
            in_connected,
            idle_stop: Duration::from_millis(latency_out_ms + 1200),
            max_run: Duration::from_secs(secs + 8),
            gso,
        };
        forwarded = with_io!(io, io => {
            let n = relay_loop(io, sock_in, sock_out, &mut in_sess, &mut out_sess, &run)
                .map_err(|e| io_failed("wan-relay", &e))?;
            io.counters().report("wan-relay");
            n
        });
        cpu_ms = read_proc_cpu_ms() - cpu0;
    }

    let si = in_sess.stats();
    let so = out_sess.stats();
    let rss = rss_mb();
    Ok(format!(
        "{{\"impl\":\"rust\",\"role\":\"relay\",\"forwarded\":{forwarded},\"in_fec_rec\":{},\"in_drop\":{},\"out_rxm\":{},\"out_pro\":{},\"out_carq\":{},\"cpu_ms\":{cpu_ms:.2},\"rss_mb\":{rss:.2}}}",
        si.pkts_fec_recovered, si.pkts_dropped, so.pkts_rexmit, so.repairs_proactive_sent, so.repairs_coded_arq_sent
    ))
}

// ---------------------------------------------------------------------------
// wan-swarm-tx
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct GroupSpec {
    ip: String,
    base_port: u16,
    streams: usize,
    rtt_ms: u64,
    lat_ms: u64,
}

/// One destination group of a swarm sender thread: its sessions and which of
/// them need a visit.
struct TxGroup {
    sessions: Vec<Session>,
    gate: Gate,
}

#[derive(Clone, Copy, Debug, Default)]
struct SwarmTxRes {
    sent: u64,
    rexmit: u64,
    pro: u64,
    carq: u64,
    io: IoCounters,
}

/// The loop of one `wan-swarm-tx` thread. Token `gi` is group `gi`'s
/// connected socket; everything here belongs to the calling thread.
fn swarm_tx_loop<I: Io>(
    io: &mut I,
    socks: Vec<mio::net::UdpSocket>,
    groups: &mut [TxGroup],
    frame_payload: &mut [u8],
    plan: &TxPlan,
    conn_offset: usize,
) -> io::Result<()> {
    for s in socks {
        io.add(s, true);
    }
    let mut carry: Vec<Carry> = groups.iter().map(|_| Carry::new()).collect();
    let mut next_fid = 0u32;
    let t0 = Instant::now();

    loop {
        let now = Instant::now();
        let now_us = us_since(now, t0);
        if now_us >= plan.end_us {
            break;
        }

        io.drain(now, false, 512, |_, tok, _, dgram| {
            if dgram.len() >= COMMON_HDR_LEN {
                if let Some(cid) = CommonHeader::peek_conn_id(dgram) {
                    if cid >= 1 && (cid & 1) == 1 {
                        let idx = ((cid - 1) >> 1) as usize;
                        let g = &mut groups[tok];
                        if idx >= conn_offset && idx - conn_offset < g.sessions.len() {
                            let k = idx - conn_offset;
                            g.sessions[k].on_datagram(now_us, dgram);
                            g.gate.touch(k);
                        }
                    }
                }
            }
        });

        while (next_fid as u64) < plan.total_frames
            && (next_fid as u64) * plan.frame_interval_us <= now_us
        {
            let prio = if (next_fid as u64) % plan.fps == 0 {
                Priority::Idr
            } else {
                Priority::Ref
            };
            stamp(frame_payload, next_fid);
            for g in groups.iter_mut() {
                for (k, s) in g.sessions.iter_mut().enumerate() {
                    let _ = s.send_frame(now_us, next_fid, prio, frame_payload);
                    g.gate.touch(k);
                }
            }
            next_fid += 1;
        }

        let mut earliest = plan.end_us;
        if (next_fid as u64) < plan.total_frames {
            earliest = earliest.min((next_fid as u64) * plan.frame_interval_us);
        }
        for (gi, g) in groups.iter_mut().enumerate() {
            {
                // Walks the group's sessions that are due (a datagram or a
                // frame arrived for them, or their timer ran out), runs
                // each one's timers and yields up to 64 of its datagrams.
                // The rest are not touched: on a quiet turn that is nearly
                // all of them.
                let TxGroup { sessions, gate } = g;
                let earliest = &mut earliest;
                let mut k = 0usize;
                let mut rem = 0usize;
                let mut open = false;
                let produce = |out: &mut [u8]| -> Option<usize> {
                    loop {
                        if !open {
                            while k < sessions.len() && !gate.open(k, &mut sessions[k], now_us) {
                                *earliest = (*earliest).min(gate.due[k]);
                                k += 1;
                            }
                            if k == sessions.len() {
                                return None;
                            }
                            rem = 64;
                            open = true;
                        }
                        if rem > 0 {
                            if let Some((_, w)) = sessions[k].poll_transmit(now_us, out) {
                                rem -= 1;
                                return Some(w);
                            }
                        }
                        *earliest = (*earliest).min(gate.close(k, &sessions[k], now_us));
                        open = false;
                        k += 1;
                    }
                };
                if plan.gso {
                    // Cross-stream GSO trains.
                    flush_trains(io, gi, &mut carry[gi], produce);
                } else {
                    // Cross-stream connected sendmmsg(64) batching!
                    flush_dgrams(io, gi, None, produce);
                    io.kick();
                }
            }
            if io.blocked(gi) {
                // A refused send ended the walk early: every session is
                // looked at again next turn.
                g.gate.dirty.fill(true);
                earliest = earliest.min(now_us);
            }
        }

        io.wait(at_us(t0, earliest.min(now_us + 2_000)))?;
    }
    Ok(())
}

/// High-concurrency multi-core TX swarm (`wan-swarm-tx`):
/// `--dests IP:BASE_PORT:STREAMS[:RTT_MS:LAT_MS],... --workers W --rate-mbps R --secs S ...`
/// Each of `W` threads connects 1 UDP socket per destination group `(IP, BASE_PORT + wid)`,
/// multiplexes `STREAMS / W` encrypted `Session`s by `conn_id` (`1 + 2*k -> 2 + 2*k`),
/// and uses cross-stream Linux `UDP_SEGMENT` GSO (or connected `sendmmsg(64)`).
///
/// Threads share nothing while they run: each owns its sockets, sessions,
/// datapath and counters (locals of the thread), and hands its totals back
/// through `join`.
fn run_swarm_tx(args: &[String]) -> Result<String, String> {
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
    let gso = arg_u64(args, "--gso", 0) != 0 && cfg!(target_os = "linux");
    let conn_offset = arg_u64(args, "--conn-offset", 0) as usize;
    let kind = choose_io(args, "wan-swarm-tx");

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
    let plan = TxPlan {
        fps,
        total_frames,
        frame_interval_us,
        end_us: total_frames * frame_interval_us + drain_us,
        gso,
    };

    let cpu0 = read_proc_cpu_ms();
    let t0_all = Instant::now();

    let worker_res: io::Result<Vec<SwarmTxRes>> = std::thread::scope(|sc| {
        let mut handles = Vec::with_capacity(workers);
        for wid in 0..workers {
            let specs = groups.clone();
            let plan = &plan;
            handles.push(sc.spawn(move || {
                let mut frame_payload: Vec<u8> = (0..frame_bytes)
                    .map(|i| ((i * 37 + i / 7) % 251) as u8)
                    .collect();
                let mut socks = Vec::with_capacity(specs.len());
                let mut tx_groups: Vec<TxGroup> = Vec::with_capacity(specs.len());

                for g in &specs {
                    let per_w = g.streams / workers + usize::from(wid < (g.streams % workers));
                    let dest: SocketAddr = format!("{}:{}", g.ip, g.base_port + wid as u16).parse().unwrap();
                    let sock = bind_udp("0.0.0.0:0".parse().unwrap());
                    sock.connect(dest).expect("connect swarm tx");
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
                    tx_groups.push(TxGroup {
                        gate: Gate::new(per_w),
                        sessions: gs,
                    });
                }

                let io_c = with_io!(make_io(kind), io => {
                    swarm_tx_loop(io, socks, &mut tx_groups, &mut frame_payload, plan, conn_offset)?;
                    io.counters()
                });

                let mut res = SwarmTxRes {
                    io: io_c,
                    ..SwarmTxRes::default()
                };
                for g in &tx_groups {
                    for s in &g.sessions {
                        let st = s.stats();
                        res.sent += st.pkts_sent;
                        res.rexmit += st.pkts_rexmit;
                        res.pro += st.repairs_proactive_sent;
                        res.carq += st.repairs_coded_arq_sent;
                    }
                }
                Ok(res)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let wall_s = t0_all.elapsed().as_secs_f64();
    let cpu_ms = read_proc_cpu_ms() - cpu0;
    let rss = rss_mb();
    let mut tot = SwarmTxRes::default();
    for r in worker_res.map_err(|e| io_failed("wan-swarm-tx", &e))? {
        tot.sent += r.sent;
        tot.rexmit += r.rexmit;
        tot.pro += r.pro;
        tot.carq += r.carq;
        tot.io.add(&r.io);
    }
    tot.io.report("wan-swarm-tx");
    let (sent, rxm, pro, carq, wpkts) = (tot.sent, tot.rexmit, tot.pro, tot.carq, tot.io.wire_pkts);
    let ovh_pct = 100.0 * (rxm + pro + carq) as f64 / sent.max(1) as f64;
    let wire_mbps = (tot.io.wire_bytes as f64 * 8.0) / (secs as f64 * 1_000_000.0);
    Ok(format!(
        "{{\"impl\":\"rust\",\"role\":\"swarm-tx\",\"streams\":{total_streams},\"workers\":{workers},\"pkts_sent\":{sent},\"pkts_rexmit\":{rxm},\"repairs_pro\":{pro},\"repairs_arq\":{carq},\"overhead_pct\":{ovh_pct:.4},\"wire_pkts\":{wpkts},\"wire_mbps\":{wire_mbps:.3},\"wall_s\":{wall_s:.4},\"cpu_ms\":{cpu_ms:.2},\"rss_mb\":{rss:.2}}}"
    ))
}

// ---------------------------------------------------------------------------
// wan-swarm-rx
// ---------------------------------------------------------------------------

struct SwarmRxRun {
    wait: Duration,
    idle_stop: Duration,
    max_run: Duration,
}

/// The loop of one `wan-swarm-rx` thread: one unconnected socket, sessions
/// found by connection id. Returns the number of bad stamps.
fn swarm_rx_loop<I: Io>(
    io: &mut I,
    sock: mio::net::UdpSocket,
    sessions: &mut [Session],
    logs: &mut [FrameLog],
    run: &SwarmRxRun,
) -> io::Result<u64> {
    let tok = io.add(sock, false);
    let per_w = sessions.len();
    let mut peers: Vec<Option<SocketAddr>> = vec![None; per_w];
    let mut dirty: Vec<bool> = vec![false; per_w];
    let mut due_us: Vec<u64> = vec![0; per_w];
    let mut bad_stamps = 0u64;
    let mut first_rx: Option<Instant> = None;
    let t_start = Instant::now();
    let mut last_rx = t_start;

    loop {
        let now = Instant::now();
        if let Some(t0) = first_rx {
            if now.saturating_duration_since(last_rx) > run.idle_stop
                || now.saturating_duration_since(t0) > run.max_run
            {
                break;
            }
        } else if now.saturating_duration_since(t_start) > run.wait {
            break;
        }

        io.drain(now, true, 1024, |ts, _, peer, dgram| {
            if dgram.len() >= COMMON_HDR_LEN {
                if let Some(cid) = CommonHeader::peek_conn_id(dgram) {
                    if cid >= 2 && (cid & 1) == 0 {
                        let k = ((cid - 2) >> 1) as usize;
                        if k < per_w {
                            let t0 = *first_rx.get_or_insert(ts);
                            last_rx = ts;
                            if peer.is_some() {
                                peers[k] = peer;
                            }
                            sessions[k].on_datagram(us_since(ts, t0), dgram);
                            dirty[k] = true;
                        }
                    }
                }
            }
        });

        let Some(t0) = first_rx else {
            io.wait(now + Duration::from_millis(5))?;
            continue;
        };
        let cur_us = us_since(Instant::now(), t0);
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
            let log = &mut logs[k];
            rx.recv_batch_with(cur_us, usize::MAX, |m, data| {
                if !log.note(&m, data, cur_us) {
                    bad_stamps += 1;
                }
            });
            if rx.has_tx_work() {
                flush_dgrams(io, tok, Some(peer), limited(rx, cur_us, 32));
                io.kick();
            }
            let next_d = rx.next_timeout_us(cur_us).unwrap_or(cur_us + 2_000);
            due_us[k] = next_d;
            earliest = earliest.min(next_d);
        }
        io.wait(at_us(t0, earliest))?;
    }
    Ok(bad_stamps)
}

/// High-concurrency multi-core RX swarm (`wan-swarm-rx`):
/// Spawns `W` threads binding `0.0.0.0:(base_port + wid)`, each demuxing `streams / W`
/// concurrent encrypted sessions by `conn_id` (`2 + 2*k -> 1 + 2*k`).
///
/// As in `wan-swarm-tx`, a thread's socket, sessions, frame logs and
/// counters are its own; totals come back through `join`.
fn run_swarm_rx(args: &[String]) -> Result<String, String> {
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
    let kind = choose_io(args, "wan-swarm-rx");

    let total_frames = (secs * fps) as usize;
    let frame_bytes = ((rate_mbps * 1_000_000.0 / 8.0) / fps as f64).round() as usize;
    let expected_frags_default = frame_bytes.div_ceil(MTU) as u16;
    let run = SwarmRxRun {
        wait: Duration::from_secs(wait_s),
        idle_stop: Duration::from_millis(latency_ms + 1100),
        max_run: Duration::from_secs(secs + 7),
    };

    let cpu0 = read_proc_cpu_ms();
    let t0_all = Instant::now();

    #[allow(clippy::type_complexity)]
    let worker_res: io::Result<Vec<(u64, u64, u64, u64, u64, Vec<u64>, IoCounters)>> = std::thread::scope(|sc| {
        let mut handles = Vec::with_capacity(workers);
        for wid in 0..workers {
            let listen_ip = listen_ip.clone();
            let run = &run;
            handles.push(sc.spawn(move || {
                let per_w = streams / workers + usize::from(wid < (streams % workers));
                let addr: SocketAddr = format!("{listen_ip}:{}", base_port + wid as u16).parse().unwrap();
                let sock = bind_udp(addr);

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
                let mut logs: Vec<FrameLog> = (0..per_w)
                    .map(|_| FrameLog::new(total_frames, expected_frags_default))
                    .collect();

                let (bad_stamps, io_c) = with_io!(make_io(kind), io => {
                    let bad = swarm_rx_loop(io, sock, &mut sessions, &mut logs, run)?;
                    (bad, io.counters())
                });

                let mut frames_ok = 0u64;
                let mut jitters = Vec::with_capacity(per_w * total_frames);
                for log in &logs {
                    frames_ok += log.summarize(&mut jitters);
                }
                let mut fec_rec = 0u64;
                let mut pkts_drop = 0u64;
                for s in &sessions {
                    let st = s.stats();
                    fec_rec += st.pkts_fec_recovered;
                    pkts_drop += st.pkts_dropped;
                }
                Ok(((per_w * total_frames) as u64, frames_ok, bad_stamps, fec_rec, pkts_drop, jitters, io_c))
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let wall_s = t0_all.elapsed().as_secs_f64();
    let cpu_ms = read_proc_cpu_ms() - cpu0;
    let rss = rss_mb();
    let (mut f_tot, mut f_ok, mut bad_s, mut fec_r, mut p_drop) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut all_jit = Vec::with_capacity(streams * total_frames);
    let mut io_tot = IoCounters::default();
    for (a, b, c, d, e, j, io_c) in worker_res.map_err(|e| io_failed("wan-swarm-rx", &e))? {
        f_tot += a; f_ok += b; bad_s += c; fec_r += d; p_drop += e; all_jit.extend(j);
        io_tot.add(&io_c);
    }
    io_tot.report("wan-swarm-rx");
    let (p50, p95, p99, pmax) = percentiles_ms(&mut all_jit);
    let f_bad = f_tot.saturating_sub(f_ok);
    Ok(format!(
        "{{\"impl\":\"rust\",\"role\":\"swarm-rx\",\"streams\":{streams},\"workers\":{workers},\"frames_total\":{f_tot},\"frames_ok\":{f_ok},\"frames_bad\":{f_bad},\"bad_stamps\":{bad_s},\"pkts_fec_recovered\":{fec_r},\"pkts_dropped\":{p_drop},\"jit_p50_ms\":{p50:.3},\"jit_p95_ms\":{p95:.3},\"jit_p99_ms\":{p99:.3},\"jit_max_ms\":{pmax:.3},\"wall_s\":{wall_s:.4},\"cpu_ms\":{cpu_ms:.2},\"rss_mb\":{rss:.2}}}"
    ))
}

/// Runs subcommand `cmd` and returns its JSON line, or what made the run
/// fail; `None` for an unknown subcommand.
fn run(cmd: &str, args: &[String]) -> Option<Result<String, String>> {
    Some(match cmd {
        "wan-tx" => run_tx(args),
        "wan-rx" => run_rx(args),
        "wan-relay" => run_relay(args),
        "wan-swarm-tx" => run_swarm_tx(args),
        "wan-swarm-rx" => run_swarm_rx(args),
        _ => return None,
    })
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: wan_bench <wan-tx|wan-rx|wan-relay|wan-swarm-tx|wan-swarm-rx> [--io auto|uring|epoll] [flags...]");
        std::process::exit(2);
    }
    match run(&args[1], &args[2..]) {
        Some(Ok(line)) => println!("{line}"),
        Some(Err(why)) => {
            eprintln!("{why}");
            std::process::exit(1);
        }
        None => {
            eprintln!("unknown subcommand: {}", args[1]);
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Records what the flush helpers hand to a datapath.
    #[derive(Default)]
    struct MockIo {
        /// `(token, bytes, segment)` per send.
        sent: Vec<(usize, Vec<u8>, usize)>,
        kicks: usize,
        /// Refuse every send after this many (its datagrams are lost).
        refuse_after: Option<usize>,
        /// Take no more sends after this many: nothing is filled or lost.
        closed_after: Option<usize>,
        /// Take no sends in this turn (1 is the first).
        refuse_turn: Option<usize>,
        /// Turn of each send, and how long each wait asked for.
        sent_at: Vec<usize>,
        slept: Vec<Duration>,
        /// Really wait.
        sleep: bool,
        blocked: bool,
        waits: usize,
        /// The wait that fails (and every one after it).
        fail_at: Option<usize>,
    }

    impl Io for MockIo {
        const NAME: &'static str = "mock";
        fn add(&mut self, _sock: mio::net::UdpSocket, _connected: bool) -> usize {
            0
        }
        fn drain<F>(&mut self, _now: Instant, _restamp: bool, _max: usize, _f: F)
        where
            F: FnMut(Instant, usize, Option<SocketAddr>, &mut [u8]),
        {
        }
        fn send_with<F>(&mut self, tok: usize, _to: Option<SocketAddr>, cap: usize, fill: F) -> bool
        where
            F: FnOnce(&mut [u8]) -> (usize, usize),
        {
            if self.refuse_turn == Some(self.waits + 1)
                || self.closed_after.is_some_and(|n| self.sent.len() >= n)
            {
                self.blocked = true;
                return false;
            }
            let mut buf = vec![0u8; cap];
            let (len, seg) = fill(&mut buf);
            if len != 0 {
                if self.refuse_after.is_some_and(|n| self.sent.len() >= n) {
                    self.blocked = true;
                } else {
                    buf.truncate(len);
                    self.sent.push((tok, buf, seg));
                    self.sent_at.push(self.waits + 1);
                }
            }
            !self.blocked
        }
        fn kick(&mut self) {
            self.kicks += 1;
        }
        fn wait(&mut self, until: Instant) -> io::Result<()> {
            self.blocked = false;
            let timeout = until.saturating_duration_since(Instant::now());
            self.slept.push(timeout);
            if self.sleep {
                std::thread::sleep(timeout);
            }
            self.waits += 1;
            if self.fail_at.is_some_and(|n| self.waits >= n) {
                return Err(io::Error::other("broken wait"));
            }
            Ok(())
        }
        fn blocked(&self, _tok: usize) -> bool {
            self.blocked
        }
        fn counters(&self) -> IoCounters {
            IoCounters::default()
        }
    }

    /// Yields datagrams of the given lengths, datagram `i` filled with byte `i`.
    fn scripted(lens: &[usize]) -> impl FnMut(&mut [u8]) -> Option<usize> + '_ {
        let mut i = 0usize;
        move |out| {
            let w = *lens.get(i)?;
            out[..w].fill(i as u8);
            i += 1;
            Some(w)
        }
    }

    /// The datagram lengths a recorded send puts on the wire.
    fn wire_lens(sent: &[(usize, Vec<u8>, usize)]) -> Vec<usize> {
        let mut out = Vec::new();
        for (_, bytes, seg) in sent {
            if *seg == 0 {
                out.push(bytes.len());
            } else {
                out.extend(bytes.chunks(*seg).map(<[u8]>::len));
            }
        }
        out
    }

    /// The fill byte of every datagram a recorded send puts on the wire.
    fn wire_marks(sent: &[(usize, Vec<u8>, usize)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (_, bytes, seg) in sent {
            if *seg == 0 {
                out.push(bytes[0]);
            } else {
                out.extend(bytes.chunks(*seg).map(|d| d[0]));
            }
        }
        out
    }

    #[test]
    fn trains_keep_every_datagram_in_order_and_follow_the_gso_rules() {
        // Full-size run, a short tail, a small datagram followed by larger
        // ones, then a single.
        let lens: Vec<usize> = [vec![1356; 50], vec![700, 60, 1356, 1356, 900, 1356]].concat();
        let mut io = MockIo::default();
        let mut carry = Carry::new();
        flush_trains(&mut io, 3, &mut carry, scripted(&lens));

        assert_eq!(wire_lens(&io.sent), lens, "every datagram, same sizes, same order");
        assert_eq!(wire_marks(&io.sent), (0..lens.len() as u8).collect::<Vec<_>>());
        for (tok, bytes, seg) in &io.sent {
            assert_eq!(*tok, 3);
            assert!(bytes.len() <= MAX_GSO_BYTES);
            if *seg != 0 {
                let n = bytes.len().div_ceil(*seg);
                assert!((2..=MAX_GSO_SEGS).contains(&n), "train of {n} segments");
                // Only the last datagram of a train may be shorter.
                assert!(bytes.len() > (n - 1) * seg);
            }
        }
        // 44 full datagrams fill 60,000 bytes; the other 6 take the 700-byte
        // tail with them; 60 opens a train that the longer 1356 ends.
        let shape: Vec<(usize, usize)> = io.sent.iter().map(|(_, b, s)| (b.len(), *s)).collect();
        assert_eq!(
            shape,
            vec![
                (44 * 1356, 1356),
                (6 * 1356 + 700, 1356),
                (60, 0),
                (2 * 1356 + 900, 1356),
                (1356, 0),
            ]
        );
        assert_eq!(io.kicks, io.sent.len(), "every train is a batch of its own");
    }

    #[test]
    fn a_train_never_exceeds_64_segments() {
        let lens = vec![100usize; 150];
        let mut io = MockIo::default();
        flush_trains(&mut io, 0, &mut Carry::new(), scripted(&lens));
        let shape: Vec<(usize, usize)> = io.sent.iter().map(|(_, b, s)| (b.len(), *s)).collect();
        assert_eq!(shape, vec![(6400, 100), (6400, 100), (2200, 100)]);
    }

    #[test]
    fn flushes_stop_when_the_kernel_refuses() {
        let lens = vec![1356usize; 200];
        let mut io = MockIo {
            refuse_after: Some(2),
            ..MockIo::default()
        };
        flush_trains(&mut io, 0, &mut Carry::new(), scripted(&lens));
        assert_eq!(io.sent.len(), 2);
        assert!(io.blocked(0));

        let mut io = MockIo {
            refuse_after: Some(5),
            ..MockIo::default()
        };
        flush_dgrams(&mut io, 1, None, scripted(&lens));
        assert_eq!(io.sent.len(), 5);
        assert!(io.sent.iter().all(|(tok, b, seg)| *tok == 1 && b.len() == 1356 && *seg == 0));
    }

    /// The datagram that waits for the next train survives a refusal: it
    /// was taken from its session already.
    #[test]
    fn a_refused_train_keeps_the_datagram_that_opens_it() {
        // 60 ends its train because 1356 is longer; that one is refused.
        let mut io = MockIo {
            closed_after: Some(1),
            ..MockIo::default()
        };
        let mut carry = Carry::new();
        flush_trains(&mut io, 0, &mut carry, scripted(&[60, 1356]));
        assert_eq!(wire_lens(&io.sent), [60]);
        assert!(io.blocked(0));
        io.wait(Instant::now()).unwrap();
        io.closed_after = None;
        flush_trains(&mut io, 0, &mut carry, scripted(&[1000]));
        assert_eq!(wire_lens(&io.sent), [60, 1356, 1000]);
        assert_eq!(wire_marks(&io.sent), [0, 1, 0]);
    }

    /// A send that is refused before its datagram is taken from the session
    /// (no completion will ever tell) is tried again in the next turn, not
    /// when the session is next due.
    #[test]
    fn a_refused_session_is_visited_again_in_the_next_turn() {
        for gso in [false, true] {
            let mut frame = vec![1u8; 3 * MTU];
            let plan = TxPlan {
                fps: 24,
                total_frames: 1,
                frame_interval_us: 41_666,
                end_us: 20_000,
                gso,
            };
            let refusing = || MockIo {
                refuse_turn: Some(1),
                sleep: true,
                ..MockIo::default()
            };
            let check = |io: &MockIo| {
                assert!(io.sent.is_empty() || io.sent_at[0] == 2, "gso={gso}: {:?}", io.sent_at);
                assert!(wire_lens(&io.sent).len() >= 6, "gso={gso}: both frames left");
                assert_eq!(io.slept[0], Duration::ZERO, "gso={gso}: no sleep after a refusal");
            };
            let paced = |cid| {
                Session::new(SessionConfig {
                    local_conn_id: cid,
                    peer_conn_id: cid ^ 3,
                    ring_slots: 64,
                    max_bw_bps: 125_000_000,
                    ..SessionConfig::default()
                })
            };
            let mut io = refusing();
            let mut two = [paced(1), paced(5)];
            tx_loop(&mut io, vec![], &mut two, &mut frame, &plan).unwrap();
            check(&io);
            let mut io = refusing();
            let mut groups = [TxGroup {
                sessions: vec![paced(1), paced(5)],
                gate: Gate::new(2),
            }];
            swarm_tx_loop(&mut io, vec![], &mut groups, &mut frame, &plan, 0).unwrap();
            check(&io);
        }
    }

    /// A socket whose peer is gone, and that peer's address.
    fn dead_end() -> mio::net::UdpSocket {
        let (a, b) = pair();
        drop(b);
        a
    }

    /// Once the kernel refuses a socket's sends, the rest of a burst stays
    /// in its session for that turn, and other sockets go on sending.
    fn stops_at_a_refusal<I: Io>(mut io: I) {
        let dead = io.add(dead_end(), true);
        let (a, b) = pair();
        let live = io.add(a, true);
        let mut stopped = false;
        // The refusal is the ICMP answer to an earlier datagram: at once on
        // loopback, but nothing here depends on it.
        for _ in 0..200 {
            for trains in [false, true] {
                let errors = io.counters().send_errors;
                let mut polled = 0usize;
                let produce = |out: &mut [u8]| {
                    out[..100].fill(3);
                    polled += 1;
                    (polled <= 1000).then_some(100)
                };
                if trains {
                    flush_trains(&mut io, dead, &mut Carry::new(), produce);
                } else {
                    flush_dgrams(&mut io, dead, None, produce);
                }
                let stops = polled < 1000;
                if stops {
                    assert!(io.blocked(dead));
                    assert!(!io.send_with(dead, None, DGRAM_CAP, |_| panic!("polled again")));
                    assert!(!io.blocked(live));
                    assert!(io.send_with(live, None, DGRAM_CAP, |b| {
                        b[..4].copy_from_slice(b"live");
                        (4, 0)
                    }));
                }
                io.wait(Instant::now()).unwrap();
                assert!(!io.blocked(dead), "a new turn tries again");
                io.drain(Instant::now(), false, 4096, |_, _, _, _| {});
                if stops {
                    // Lost to the refusal: at most the batch that met it.
                    let lost = io.counters().send_errors - errors;
                    assert!((1..=MAX_GSO_SEGS as u64).contains(&lost), "{lost} lost");
                    stopped = true;
                }
            }
            if stopped {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(stopped, "every burst was taken whole");
        assert!(io.counters().send_errors > 0);
        let mut buf = [0u8; 16];
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match b.recv(&mut buf) {
                Ok(n) => break assert_eq!(&buf[..n], b"live"),
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
                Err(e) => panic!("{e}"),
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_refusing_socket_stops_its_burst_on_epoll() {
        stops_at_a_refusal(PollIo::new());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_refusing_socket_stops_its_burst_on_uring() {
        if let Some(io) = uring_io() {
            stops_at_a_refusal(io);
        }
    }

    /// Every `false` from the ring's `send_with` marks the socket, also one
    /// that no completion will explain (here: more than the arena holds).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_send_the_ring_cannot_take_marks_the_socket() {
        let Some(mut io) = uring_io() else { return };
        let (a, _b) = pair();
        let tok = io.add(a, true);
        assert!(!io.send_with(tok, None, 1 << 20, |_| panic!("no room to fill")));
        assert!(io.blocked(tok));
        io.wait(Instant::now()).unwrap();
        assert!(!io.blocked(tok));
    }

    #[test]
    fn limited_caps_a_session_flush() {
        let mut s = Session::new(SessionConfig {
            local_conn_id: 1,
            peer_conn_id: 2,
            max_bw_bps: 0,
            ..SessionConfig::default()
        });
        assert!(s.send_frame(0, 0, Priority::Ref, &[7u8; 10 * MTU]).is_some());
        let mut io = MockIo::default();
        flush_dgrams(&mut io, 0, None, limited(&mut s, 0, 4));
        assert_eq!(io.sent.len(), 4);
        flush_dgrams(&mut io, 0, None, limited(&mut s, 0, 64));
        assert!(io.sent.len() >= 10, "the rest follows: {}", io.sent.len());
    }

    /// The time a turn's sends take comes out of its wait. No fixed bound:
    /// the best turn of many is compared with the best time the same burst
    /// takes to send, which a wait that starts after the sends is late by
    /// every time. `slack` is what the kernel may add to the timer.
    fn keeps_its_deadline<I: Io>(mut io: I, slack: Duration) {
        let (a, _b) = pair();
        io.add(a, true);
        // Nobody reads `_b`: the kernel drops what does not fit its buffer.
        let burst = |io: &mut I| {
            io.drain(Instant::now(), false, 64, |_, _, _, _| panic!("nothing arrives here"));
            // Fewer than a full batch: all of them leave with the wait.
            let lens = [1200usize; 60];
            flush_dgrams(io, 0, None, scripted(&lens));
        };
        let mut send = Duration::MAX;
        for _ in 0..300 {
            let t = Instant::now();
            burst(&mut io);
            io.wait(t).unwrap();
            send = send.min(t.elapsed());
        }
        let mut late = Duration::MAX;
        for _ in 0..300 {
            let until = Instant::now() + send * 8;
            burst(&mut io);
            io.wait(until).unwrap();
            let now = Instant::now();
            assert!(now >= until, "{}: {:?} early", I::NAME, until - now);
            late = late.min(now - until);
        }
        assert_eq!(io.counters().send_errors, 0);
        eprintln!("{}: burst {send:?}, best wake {late:?} late", I::NAME);
        assert!(late < send / 2 + slack, "{late:?} late, burst {send:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_burst_does_not_move_the_deadline_of_its_turn() {
        // An epoll wait has the 50 us timer slack of a normal thread.
        keeps_its_deadline(PollIo::new(), Duration::from_micros(100));
        if let Some(io) = uring_io() {
            keeps_its_deadline(io, Duration::ZERO);
        }
    }

    fn small_session(cid: u32) -> Session {
        Session::new(SessionConfig {
            local_conn_id: cid,
            peer_conn_id: cid ^ 3,
            ring_slots: 64,
            ..SessionConfig::default()
        })
    }

    /// A datapath whose wait fails ends every loop with that error, at once:
    /// going on would be a busy spin that ends in a normal-looking result.
    #[test]
    fn a_failing_datapath_ends_every_loop() {
        let broken = || MockIo {
            fail_at: Some(3),
            ..MockIo::default()
        };
        let sock = || bind_udp("127.0.0.1:0".parse().unwrap());
        let hour = Duration::from_secs(3_600);
        let t0 = Instant::now();
        let mut frame = vec![1u8; 3 * MTU];
        let plan = TxPlan {
            fps: 24,
            total_frames: 24 * 3_600,
            frame_interval_us: 41_666,
            end_us: 3_600_000_000,
            gso: false,
        };
        let check = |what: &str, io: &MockIo, err: Option<io::Error>| {
            assert_eq!(err.expect(what).to_string(), "broken wait", "{what}");
            assert_eq!(io.waits, 3, "{what}");
        };

        let mut io = broken();
        let mut two = [small_session(1), small_session(5)];
        let r = tx_loop(&mut io, vec![], &mut two, &mut frame, &plan);
        check("tx", &io, r.err());

        let mut io = broken();
        let mut groups = [TxGroup {
            sessions: vec![small_session(1)],
            gate: Gate::new(1),
        }];
        let r = swarm_tx_loop(&mut io, vec![], &mut groups, &mut frame, &plan, 0);
        check("swarm tx", &io, r.err());

        let mut io = broken();
        let run = RxRun {
            t0,
            to: None,
            connected: true,
            idle_stop: hour,
            max_run: hour,
        };
        let mut log = FrameLog::new(1, 1);
        let r = rx_loop(&mut io, sock(), &mut small_session(2), &mut log, &run);
        check("rx", &io, r.err());

        let mut io = broken();
        let run = RelayRun {
            t0,
            to_in: None,
            in_connected: true,
            idle_stop: hour,
            max_run: hour,
            gso: false,
        };
        let (mut a, mut b) = (small_session(2), small_session(1));
        let r = relay_loop(&mut io, sock(), sock(), &mut a, &mut b, &run);
        check("relay", &io, r.err());

        let mut io = broken();
        let run = SwarmRxRun {
            wait: hour,
            idle_stop: hour,
            max_run: hour,
        };
        let (mut one, mut logs) = ([small_session(2)], [FrameLog::new(1, 1)]);
        let r = swarm_rx_loop(&mut io, sock(), &mut one, &mut logs, &run);
        check("swarm rx", &io, r.err());
        assert!(t0.elapsed() < hour / 2);
    }

    /// When each datagram of a paced sender leaves (µs, length): frames of
    /// 40 packets every 40 ms to a peer that never answers, so the tail
    /// stays open between frames. `every_wake`: polled at least every
    /// millisecond, as a loop without a gate does; else visited through
    /// [`Gate`].
    fn schedule(every_wake: bool, tail_probes: bool) -> Vec<(u64, usize)> {
        let mut s = Session::new(SessionConfig {
            local_conn_id: 1,
            peer_conn_id: 2,
            max_bw_bps: 62_500_000,
            pacer_quantum_us: 350,
            // Tail probes need a latency budget above the round trip.
            latency_us: if tail_probes { 200_000 } else { 1_000 },
            fec_mode: FecMode::Off,
            ..SessionConfig::default()
        });
        s.seed_rtt_us(13_000);
        let frame = [7u8; 40 * MTU];
        // A frame's burst (0.9 ms) ends before the next extra poll, so those
        // polls find an idle session.
        let frame_at = |fid: u32| u64::from(fid) * 40_000 + 50;
        let mut gate = Gate::new(1);
        let mut out = [0u8; MAX_DATAGRAM_LEN];
        let mut sent = Vec::new();
        let (mut now, mut fid) = (0u64, 0u32);
        while now < 400_000 {
            if now >= frame_at(fid) {
                s.send_frame(now, fid, Priority::Ref, &frame).unwrap();
                gate.touch(0);
                fid += 1;
            }
            if every_wake {
                gate.touch(0);
            }
            if gate.open(0, &mut s, now) {
                while let Some((_, w)) = s.poll_transmit(now, &mut out) {
                    sent.push((now, w));
                }
                gate.close(0, &s, now);
            }
            let mut next = gate.due[0].min(frame_at(fid));
            if every_wake {
                next = next.min((now / 1_000 + 1) * 1_000);
            }
            now = next.max(now + 1);
        }
        sent
    }

    /// A session that is visited only when it is due sends the same
    /// datagrams at the same time as one that is polled on every wake, also
    /// when its last packets are still unanswered as the next frame starts.
    #[test]
    fn gating_does_not_change_the_pacing() {
        for tail_probes in [false, true] {
            let (all, gated) = (schedule(true, tail_probes), schedule(false, tail_probes));
            assert!(all.len() >= 400, "{}", all.len());
            assert_eq!(all, gated, "tail_probes={tail_probes}");
        }
    }

    fn pair() -> (mio::net::UdpSocket, mio::net::UdpSocket) {
        let a = bind_udp("127.0.0.1:0".parse().unwrap());
        let b = bind_udp("127.0.0.1:0".parse().unwrap());
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        (a, b)
    }

    /// Sends `n` numbered datagrams from `tx` (as plain datagrams, or as
    /// GSO trains of 40) and collects them on `rx`, turn by turn.
    fn roundtrip<A: Io, B: Io>(tx: &mut A, rx: &mut B, n: usize, trains: bool) -> Vec<u32> {
        const LEN: usize = 200;
        let before = tx.counters();
        let mut next = 0usize;
        let mut got: Vec<u32> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while got.len() < n && Instant::now() < deadline {
            // A paced sender: a slice of the stream per turn, so the
            // receiver's wait sees many separate arrivals.
            let until = (next + 120).min(n);
            if trains {
                while next < until {
                    let end = (next + 40).min(until);
                    let ok = tx.send_with(0, None, MAX_GSO_BYTES, |buf| {
                        for (j, id) in (next..end).enumerate() {
                            buf[j * LEN..(j + 1) * LEN].fill(0xab);
                            buf[j * LEN..j * LEN + 4].copy_from_slice(&(id as u32).to_le_bytes());
                        }
                        ((end - next) * LEN, LEN)
                    });
                    assert!(ok);
                    tx.kick();
                    next = end;
                }
            } else {
                while next < until {
                    let ok = tx.send_with(0, None, DGRAM_CAP, |buf| {
                        buf[..LEN].fill(0xab);
                        buf[..4].copy_from_slice(&(next as u32).to_le_bytes());
                        (LEN, 0)
                    });
                    assert!(ok);
                    next += 1;
                }
                tx.kick();
            }
            tx.wait(Instant::now()).unwrap();
            for _ in 0..4 {
                rx.wait(Instant::now() + Duration::from_millis(2)).unwrap();
                let now = Instant::now();
                rx.drain(now, true, 1024, |ts, tok, peer, d| {
                    assert_eq!(tok, 0);
                    assert!(peer.is_none(), "connected sockets report no source");
                    assert!(ts >= now);
                    assert_eq!(d.len(), LEN);
                    assert!(d[4..].iter().all(|&b| b == 0xab));
                    got.push(u32::from_le_bytes(d[..4].try_into().unwrap()));
                });
            }
        }
        let after = tx.counters();
        assert_eq!(after.wire_pkts - before.wire_pkts, next as u64);
        assert_eq!(after.wire_bytes - before.wire_bytes, (next * LEN) as u64);
        got
    }

    fn assert_complete(got: &[u32], n: usize) {
        // Loopback keeps order and, at this pace, every datagram.
        assert_eq!(got.len(), n);
        assert!(got.iter().enumerate().all(|(i, &id)| id == i as u32));
    }

    #[test]
    fn poll_datapath_delivers_every_datagram() {
        let (a, b) = pair();
        let (mut tx, mut rx) = (PollIo::new(), PollIo::new());
        tx.add(a, true);
        rx.add(b, true);
        let got = roundtrip(&mut tx, &mut rx, 1500, false);
        assert_complete(&got, 1500);
        // The receiver's flag is down once a read came back short, and a
        // later arrival raises it again.
        assert!(!rx.socks[0].ready);
        let got = roundtrip(&mut tx, &mut rx, 70, false);
        assert_complete(&got, 70);
    }

    #[test]
    fn poll_datapath_reports_sources_on_unconnected_sockets() {
        let a = bind_udp("127.0.0.1:0".parse().unwrap());
        let b = bind_udp("127.0.0.1:0".parse().unwrap());
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let (mut tx, mut rx) = (PollIo::new(), PollIo::new());
        tx.add(a, false);
        rx.add(b, false);
        for i in 0..5u8 {
            assert!(tx.send_with(0, Some(b_addr), DGRAM_CAP, |buf| {
                buf[..3].fill(i);
                (3, 0)
            }));
        }
        tx.wait(Instant::now()).unwrap();
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while got.len() < 5 && Instant::now() < deadline {
            rx.wait(Instant::now() + Duration::from_millis(2)).unwrap();
            rx.drain(Instant::now(), false, 64, |_, _, peer, d| {
                assert_eq!(peer, Some(a_addr));
                got.push(d.to_vec());
            });
        }
        assert_eq!(got, (0..5u8).map(|i| vec![i; 3]).collect::<Vec<_>>());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn poll_datapath_sends_gso_trains() {
        let (a, b) = pair();
        let (mut tx, mut rx) = (PollIo::new(), PollIo::new());
        tx.add(a, true);
        rx.add(b, true);
        let got = roundtrip(&mut tx, &mut rx, 1000, true);
        assert_complete(&got, 1000);
    }

    /// A connected socket with a refused send to report and three datagrams
    /// queued behind that report.
    fn socket_with_an_error_before_its_datagrams() -> mio::net::UdpSocket {
        for _ in 0..100 {
            let (a, b) = pair();
            let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
            drop(b);
            // Nobody there: the answer is an ICMP error on `a`.
            let _ = a.send(b"anyone?");
            std::thread::sleep(Duration::from_millis(20));
            // The peer comes back on the same port (unless it was taken).
            let Ok(b) = std::net::UdpSocket::bind(b_addr) else {
                continue;
            };
            for i in 0..3u8 {
                b.send_to(&[i; 5], a_addr).unwrap();
            }
            std::thread::sleep(Duration::from_millis(20));
            return a;
        }
        panic!("the peer's port was taken every time");
    }

    /// A read that reports an error (here the refusal of an earlier send)
    /// says nothing about the datagrams behind it. They are read in the same
    /// turn: no further arrival would raise an edge for them.
    #[test]
    fn a_receive_error_does_not_hide_the_datagrams_behind_it() {
        let mut io = PollIo::new();
        io.add(socket_with_an_error_before_its_datagrams(), true);
        let mut got = Vec::new();
        for turn in 0..2 {
            io.wait(Instant::now()).unwrap();
            io.drain(Instant::now(), true, 1024, |_, _, _, d| got.push(d.to_vec()));
            assert_eq!(got, [[0u8; 5], [1; 5], [2; 5]], "turn {turn}");
        }
        assert_eq!(io.counters().recv_errors, 1);
        assert!(!io.socks[0].ready, "an empty socket is left alone");
    }

    /// The same on the ring, which ends the receive with the error and arms
    /// it again.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_receive_error_does_not_stop_the_uring_datapath() {
        let Some(mut io) = uring_io() else { return };
        io.add(socket_with_an_error_before_its_datagrams(), true);
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while got.len() < 3 && Instant::now() < deadline {
            io.wait(Instant::now() + Duration::from_millis(2)).unwrap();
            io.drain(Instant::now(), true, 1024, |_, _, _, d| got.push(d.to_vec()));
        }
        assert_eq!(got, [[0u8; 5], [1; 5], [2; 5]]);
        assert_eq!(io.counters().recv_errors, 1);
    }

    /// `None` where io_uring is not usable (seccomp, old kernel): the
    /// harness then runs on the epoll path, which the tests above cover.
    #[cfg(target_os = "linux")]
    fn uring_io() -> Option<UringIo> {
        if wavey_rt_mio::uring::probe().is_err() {
            eprintln!("io_uring not usable here: uring datapath not exercised");
            return None;
        }
        Some(UringIo::new().expect("ring"))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn uring_datapath_delivers_every_datagram() {
        for trains in [false, true] {
            let (Some(mut tx), Some(mut rx)) = (uring_io(), uring_io()) else {
                return;
            };
            let (a, b) = pair();
            tx.add(a, true);
            rx.add(b, true);
            let got = roundtrip(&mut tx, &mut rx, 1500, trains);
            assert_complete(&got, 1500);
            assert_eq!(tx.counters().send_errors, 0);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn uring_and_epoll_datapaths_interoperate() {
        let (Some(mut tx), mut rx) = (uring_io(), PollIo::new()) else {
            return;
        };
        let (a, b) = pair();
        tx.add(a, true);
        rx.add(b, true);
        assert_complete(&roundtrip(&mut tx, &mut rx, 600, true), 600);

        let (mut tx, Some(mut rx)) = (PollIo::new(), uring_io()) else {
            return;
        };
        let (a, b) = pair();
        tx.add(a, true);
        rx.add(b, true);
        assert_complete(&roundtrip(&mut tx, &mut rx, 600, false), 600);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn uring_datapath_reports_sources_on_unconnected_sockets() {
        let (Some(mut tx), Some(mut rx)) = (uring_io(), uring_io()) else {
            return;
        };
        let a = bind_udp("127.0.0.1:0".parse().unwrap());
        let b = bind_udp("127.0.0.1:0".parse().unwrap());
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        tx.add(a, false);
        rx.add(b, false);
        // More single datagrams than one submit may hold back.
        for i in 0..200u8 {
            assert!(tx.send_with(0, Some(b_addr), DGRAM_CAP, |buf| {
                buf[..3].fill(i);
                (3, 0)
            }));
            assert!(tx.unsub <= MAX_GSO_SEGS);
        }
        tx.wait(Instant::now()).unwrap();
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while got.len() < 200 && Instant::now() < deadline {
            rx.wait(Instant::now() + Duration::from_millis(2)).unwrap();
            rx.drain(Instant::now(), false, 64, |_, _, peer, d| {
                assert_eq!(peer, Some(a_addr));
                got.push(d.to_vec());
            });
        }
        assert_eq!(got, (0..200u8).map(|i| vec![i; 3]).collect::<Vec<_>>());
    }

    #[test]
    fn receive_errors_are_told_apart() {
        let of = |errno| recv_failure(&io::Error::from_raw_os_error(errno));
        assert!(matches!(of(libc::EAGAIN), RecvFailure::Empty));
        assert!(matches!(of(libc::EINTR), RecvFailure::Interrupted));
        for errno in [libc::ECONNREFUSED, libc::EHOSTUNREACH, libc::ENETDOWN, libc::ENOMEM] {
            assert!(matches!(of(errno), RecvFailure::Reported), "{errno}");
        }
        for errno in [libc::EBADF, libc::ENOTSOCK, libc::EINVAL] {
            assert!(matches!(of(errno), RecvFailure::Broken), "{errno}");
        }
        // A socket that keeps reporting errors costs a bounded look a turn
        // and stays marked; a broken one ends the run.
        let mut io = PollIo::new();
        let (a, _b) = pair();
        io.add(a, true);
        let refused = io::Error::from_raw_os_error(libc::ECONNREFUSED);
        let mut errors = 0;
        let again = (0..100).take_while(|_| io.recv_failed(0, &refused, &mut errors)).count();
        assert_eq!(again, MAX_RECV_ERRORS - 1);
        assert!(io.socks[0].ready);
        io.wait(Instant::now() + Duration::from_secs(60)).unwrap();
        assert!(!io.recv_failed(0, &io::Error::from_raw_os_error(libc::EBADF), &mut 0));
        let e = io.wait(Instant::now() + Duration::from_secs(60)).unwrap_err();
        assert!(e.to_string().contains("socket 0 stopped receiving"), "{e}");
    }

    /// A receive the ring does not arm again is the end of the run; one it
    /// does is counted.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_receive_that_stopped_fails_the_uring_datapath() {
        use wavey_rt_mio::uring::Event;
        let Some(mut io) = uring_io() else { return };
        let (a, _b) = pair();
        io.add(a, true);
        let sock = io.ids[0];
        let error = |errno, rearmed| Event::RecvError {
            sock,
            token: 0,
            errno,
            rearmed,
        };
        io.log.note(&error(libc::ECONNREFUSED, true));
        io.wait(Instant::now()).unwrap();
        assert_eq!(io.counters().recv_errors, 1);
        io.log.note(&error(libc::EBADF, false));
        let e = io.wait(Instant::now()).unwrap_err();
        assert!(e.to_string().contains("socket 0 stopped receiving"), "{e}");
        assert_eq!(io.counters().recv_errors, 2);
    }

    /// The ring belongs to the thread that first submitted; elsewhere every
    /// submit fails. That is an error to report, not a wait of no time.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_ring_that_cannot_submit_fails_the_wait() {
        let Some(mut io) = uring_io() else { return };
        let (a, _b) = pair();
        io.add(a, true);
        io.wait(Instant::now()).unwrap();
        std::thread::spawn(move || {
            assert!(io.wait(Instant::now()).is_err());
            // Also when a submit in the middle of a turn was the first to fail.
            for _ in 0..=MAX_GSO_SEGS {
                io.send_with(0, None, DGRAM_CAP, |b| {
                    b[0] = 1;
                    (1, 0)
                });
            }
            assert!(io.log.failed.is_some());
            assert!(io.wait(Instant::now()).is_err());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn the_command_line_picks_the_datapath_before_the_environment() {
        assert_eq!(wanted_io(&argv("--gso 1"), None), "auto");
        assert_eq!(wanted_io(&argv("--gso 1"), Some("")), "auto");
        assert_eq!(wanted_io(&argv("--gso 1"), Some("epoll")), "epoll");
        assert_eq!(wanted_io(&argv("--io uring --gso 1"), Some("epoll")), "uring");
        assert_eq!(wanted_io(&argv("--gso 1 --io epoll"), None), "epoll");
    }

    // ---- whole runs over loopback ------------------------------------------

    /// `n` consecutive UDP ports that were free a moment ago, below the
    /// ranges the systems hand out for unbound sockets.
    fn free_ports(n: u16) -> u16 {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        for _ in 0..500 {
            let slot = NEXT.fetch_add(1, Ordering::Relaxed);
            let base = 21_000 + ((std::process::id() as usize * 13 + slot * 8) % 9_000) as u16;
            if (0..n).all(|i| std::net::UdpSocket::bind(("127.0.0.1", base + i)).is_ok()) {
                return base;
            }
        }
        panic!("no free UDP ports");
    }

    fn argv(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    fn run_ok(cmd: &str, args: &[String]) -> String {
        run(cmd, args).expect("a known subcommand").expect("a run that works")
    }

    fn field(json: &str, key: &str) -> f64 {
        let pat = format!("\"{key}\":");
        let at = json.find(&pat).unwrap_or_else(|| panic!("no {key} in {json}")) + pat.len();
        let rest = &json[at..];
        let end = rest.find([',', '}']).unwrap();
        rest[..end].parse().unwrap_or_else(|_| panic!("{key} in {json}"))
    }

    /// The datapaths to exercise here: the portable one, and the ring where
    /// it works.
    fn io_names() -> Vec<&'static str> {
        #[cfg(target_os = "linux")]
        if wavey_rt_mio::uring::probe().is_ok() {
            return vec!["epoll", "uring"];
        }
        vec!["epoll"]
    }

    /// No tight timing here: the machine may be busy. A run must deliver
    /// nearly every frame intact (a stalled thread can cost a frame its
    /// deadline) and never a wrong byte.
    fn assert_delivered(rx: &str) {
        let (total, ok) = (field(rx, "frames_total"), field(rx, "frames_ok"));
        assert!(total > 0.0 && ok >= total * 0.9, "{rx}");
        assert_eq!(field(rx, "bad_stamps"), 0.0, "{rx}");
    }

    fn single_stream(tx_io: &str, rx_io: &str, gso: u8, mode: &str) {
        let port = free_ports(1);
        let common = format!("--rate-mbps 6 --secs 1 --latency-ms 400 --rtt-ms 5 --mode {mode} --encrypt 1");
        let rx_args = argv(&format!("--listen 127.0.0.1:{port} --wait-s 30 --io {rx_io} {common}"));
        let rx = std::thread::spawn(move || run_ok("wan-rx", &rx_args));
        std::thread::sleep(Duration::from_millis(150));
        let tx = run_ok(
            "wan-tx",
            &argv(&format!("--dest 127.0.0.1:{port} --gso {gso} --io {tx_io} {common}")),
        );
        let rx = rx.join().unwrap();
        assert_eq!(field(&tx, "frames"), 24.0, "{tx}");
        assert!(field(&tx, "wire_pkts") >= field(&tx, "pkts_sent"), "{tx}");
        assert_eq!(field(&rx, "frames_total"), 24.0, "{rx}");
        assert_delivered(&rx);
        assert!(field(&rx, "delivered_pkts") >= field(&rx, "frames_ok") * 23.0, "{rx}");
    }

    #[test]
    fn single_stream_runs_on_every_datapath() {
        for io in io_names() {
            single_stream(io, io, 0, "tsbpd");
            single_stream(io, io, 1, "immediate");
        }
    }

    #[test]
    fn datapaths_interoperate_on_the_wire() {
        let ios = io_names();
        if ios.len() < 2 {
            return;
        }
        single_stream(ios[0], ios[1], 1, "tsbpd");
        single_stream(ios[1], ios[0], 0, "immediate");
    }

    #[test]
    fn several_destinations_are_served_from_one_sender() {
        for io in io_names() {
            let ports: Vec<u16> = (0..3).map(|_| free_ports(1)).collect();
            let common = "--rate-mbps 4 --secs 1 --latency-ms 400 --rtt-ms 5 --mode tsbpd --encrypt 1";
            let rxs: Vec<_> = ports
                .iter()
                .enumerate()
                .map(|(i, port)| {
                    let args = argv(&format!(
                        "--listen 127.0.0.1:{port} --wait-s 30 --io {io} --conn-id {} --peer-id {} {common}",
                        2 + 2 * i,
                        1 + 2 * i
                    ));
                    std::thread::spawn(move || run_ok("wan-rx", &args))
                })
                .collect();
            std::thread::sleep(Duration::from_millis(150));
            let dests: Vec<String> = ports.iter().map(|p| format!("127.0.0.1:{p}")).collect();
            let tx = run_ok(
                "wan-tx",
                &argv(&format!("--dest {} --gso 1 --io {io} {common}", dests.join(","))),
            );
            assert_eq!(field(&tx, "dests"), 3.0, "{tx}");
            for rx in rxs {
                assert_delivered(&rx.join().unwrap());
            }
        }
    }

    #[test]
    fn relay_forwards_on_every_datapath() {
        for io in io_names() {
            for gso in [0, 1] {
                let (p_rel, p_rx) = (free_ports(1), free_ports(1));
                let rx_args = argv(&format!(
                    "--listen 127.0.0.1:{p_rx} --rate-mbps 6 --secs 1 --latency-ms 500 --rtt-ms 5 --mode tsbpd --encrypt 1 --wait-s 30 --io {io}"
                ));
                let rel_args = argv(&format!(
                    "--listen 127.0.0.1:{p_rel} --dest 127.0.0.1:{p_rx} --secs 1 --latency-in-ms 300 --latency-out-ms 500 --rtt-in-ms 5 --rtt-out-ms 5 --encrypt 1 --gso {gso} --wait-s 30 --io {io}"
                ));
                let rx = std::thread::spawn(move || run_ok("wan-rx", &rx_args));
                let rel = std::thread::spawn(move || run_ok("wan-relay", &rel_args));
                std::thread::sleep(Duration::from_millis(150));
                let _tx = run_ok(
                    "wan-tx",
                    &argv(&format!(
                        "--dest 127.0.0.1:{p_rel} --rate-mbps 6 --secs 1 --latency-ms 300 --rtt-ms 5 --mode immediate --encrypt 1 --gso {gso} --io {io}"
                    )),
                );
                let rel = rel.join().unwrap();
                let rx = rx.join().unwrap();
                assert!(field(&rel, "forwarded") >= 24.0 * 23.0 * 0.9, "{rel}");
                assert_delivered(&rx);
            }
        }
    }

    #[test]
    fn swarm_runs_on_every_datapath() {
        for io in io_names() {
            for gso in [0, 1] {
                let base = free_ports(2);
                // 6 streams over 2 threads; the sender is two processes'
                // worth of streams (`--conn-offset`), so each receiving
                // socket serves sessions of two different peers.
                let rx_args = argv(&format!(
                    "--listen-ip 127.0.0.1 --base-port {base} --streams 6 --workers 2 --rate-mbps 2 --secs 1 --latency-ms 500 --rtt-ms 5 --mode tsbpd --encrypt 1 --wait-s 30 --io {io}"
                ));
                let rx = std::thread::spawn(move || run_ok("wan-swarm-rx", &rx_args));
                std::thread::sleep(Duration::from_millis(150));
                let tx_cmd = |streams: usize, offset: usize| {
                    argv(&format!(
                        "--dests 127.0.0.1:{base}:{streams}:5:500 --workers 2 --rate-mbps 2 --secs 1 --mode tsbpd --encrypt 1 --gso {gso} --conn-offset {offset} --io {io}"
                    ))
                };
                let (a, b) = (tx_cmd(4, 0), tx_cmd(2, 2));
                let tx_b = std::thread::spawn(move || run_ok("wan-swarm-tx", &b));
                let tx_a = run_ok("wan-swarm-tx", &a);
                let tx_b = tx_b.join().unwrap();
                let rx = rx.join().unwrap();
                assert_eq!(field(&tx_a, "streams"), 4.0, "{tx_a}");
                assert_eq!(field(&tx_b, "streams"), 2.0, "{tx_b}");
                assert_eq!(field(&rx, "frames_total"), 6.0 * 24.0, "{rx}");
                assert_delivered(&rx);
            }
        }
    }
}
