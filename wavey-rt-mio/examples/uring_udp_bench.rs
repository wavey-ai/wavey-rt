//! Syscalls, CPU and context switches of the epoll UDP datapath against the
//! `io_uring` ring (`wavey_rt_mio::uring`), over loopback.
//!
//! Two shapes, taken from the lab harnesses:
//!
//! * `stream`: one paced sender to one receiver, 1,316-byte datagrams at
//!   about 160 Mbit/s, the receiver returning a small feedback datagram
//!   every 10 ms and every 64 packets (the `wan_bench` single-stream loops).
//! * `fanout`: one shard thread serving 256 viewers: a GSO train per viewer
//!   per frame out, sparse ACK-sized datagrams in (84 per viewer per
//!   second, each arriving alone), a 2 ms sweep (the `fanout_bench`
//!   `server-mio` shard loop).
//!
//! The epoll side copies the helpers those harnesses used at the time:
//! `ppoll` on the epoll fd then `epoll_wait(0)` (`poll_deadline`, which is
//! one `epoll_pwait2` since), `recvmmsg(64)`,
//! `sendmmsg(64)`, `setsockopt(UDP_SEGMENT)` + `send` (wan_bench GSO), and
//! per-socket `recv` until `EAGAIN` + `sendmsg` with a `UDP_SEGMENT` cmsg
//! (fanout_bench). Both sides build identical datagrams with identical
//! copies; only the I/O layer differs.
//!
//! Each measured thread counts its own syscalls and reports its own
//! `getrusage(RUSAGE_THREAD)`: CPU time and context switches. Datagrams
//! carry a time stamp, so the receiving thread also reports how long they
//! took to reach its hands (p50, p99), and the fan-out shard how long one
//! frame for every viewer takes to build and send. Modes are interleaved
//! run by run; the report gives the minimum, median and maximum over the
//! runs. Check the counters once with
//! `strace -c -f uring_udp_bench fanout --modes uring-gso --runs 1`.
//!
//! Loopback in a small VM is not the WAN lab: the receive path of every
//! datagram runs in the sender's syscall, there is no NIC, and other jobs
//! share the CPUs. Counts (syscalls, context switches) transfer; CPU
//! milliseconds and latencies may not. Read the counts first.
//!
//! `micro` times a bare send by ring option against `send(2)`.
//!
//! ```text
//! uring_udp_bench [stream|fanout|all|micro] [--secs 4] [--runs 5]
//!                 [--modes epoll,epoll-gso,uring,uring-gso]
//!                 [--mbps 160] [--viewers 256] [--fps 30] [--pkts 8]
//!                 [--batch 0]
//! ```
//! `uring` modes take `+` options: `+fixed` (fixed files), `+reg`
//! (registered ring fd), `+coop` (COOP_TASKRUN instead of DEFER_TASKRUN),
//! `+legacy` (PROVIDE_BUFFERS), `+1sock` (fanout: one unconnected socket
//! for the shard instead of one connected socket per viewer), `+bN`
//! (fanout: submit every N trains as well as when the send arena is
//! full), `+reap` (fanout: handle the ACKs that arrived after each submit
//! inside a frame, instead of after the frame), `+rN` (N receive buffers),
//! `+aN` (N KiB of send arena).

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("uring_udp_bench: Linux only");
}

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(target_os = "linux")]
mod linux {
    use std::net::{SocketAddr, UdpSocket};
    use std::os::fd::{AsRawFd, RawFd};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    use wavey_rt_mio::os::libc::lab as libc;
    use wavey_rt_mio::uring::{self, BufferMode, Config, Event, Ring};

    const SIZE: usize = 1316;
    const FEEDBACK: usize = 64;
    const MAX_GSO_BYTES: usize = 60_000;
    const BATCH: usize = 64;

    // ---- measurement ------------------------------------------------------

    #[derive(Clone, Copy, Default, Debug)]
    struct Usage {
        user_us: u64,
        sys_us: u64,
        vcsw: u64,
        ivcsw: u64,
    }

    fn thread_usage() -> Usage {
        // SAFETY: getrusage fills the struct we pass.
        let ru = unsafe {
            let mut ru: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_THREAD, &mut ru);
            ru
        };
        let us = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
        Usage {
            user_us: us(ru.ru_utime),
            sys_us: us(ru.ru_stime),
            vcsw: ru.ru_nvcsw as u64,
            ivcsw: ru.ru_nivcsw as u64,
        }
    }

    #[derive(Clone, Copy, Default, Debug)]
    struct Res {
        syscalls: u64,
        user_ms: f64,
        sys_ms: f64,
        vcsw: u64,
        ivcsw: u64,
        turns: u64,
        /// Datagrams sent (a GSO train counts its segments).
        out: u64,
        /// Datagrams received.
        inn: u64,
        /// Datagrams the receiver's socket buffer dropped (sequence gaps).
        lost: u64,
        errors: u64,
        /// From the sender stamping a datagram to this thread holding it.
        p50_us: f64,
        p99_us: f64,
        /// Fan-out: median time to build and send one frame to every
        /// viewer.
        frame_us: f64,
    }

    impl Res {
        fn finish(mut self, u0: Usage, lat: &mut [u32]) -> Res {
            let u1 = thread_usage();
            if !lat.is_empty() {
                lat.sort_unstable();
                self.p50_us = lat[lat.len() / 2] as f64 / 1000.0;
                self.p99_us = lat[lat.len() * 99 / 100] as f64 / 1000.0;
            }
            self.user_ms = (u1.user_us - u0.user_us) as f64 / 1000.0;
            self.sys_ms = (u1.sys_us - u0.sys_us) as f64 / 1000.0;
            self.vcsw = u1.vcsw - u0.vcsw;
            self.ivcsw = u1.ivcsw - u0.ivcsw;
            self
        }
    }

    // ---- the epoll datapath, as the harnesses have it today ---------------

    struct Epoll {
        fd: RawFd,
        events: Vec<libc::epoll_event>,
    }

    impl Epoll {
        fn new(cap: usize) -> Epoll {
            // SAFETY: plain epoll_create1.
            let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            assert!(fd >= 0);
            Epoll {
                fd,
                events: vec![libc::epoll_event { events: 0, u64: 0 }; cap],
            }
        }

        /// Edge-triggered read interest, as `Registry::register` asks for it.
        fn add(&self, sock: RawFd, token: u64) {
            let mut ev = libc::epoll_event {
                events: (libc::EPOLLIN | libc::EPOLLRDHUP | libc::EPOLLET) as u32,
                u64: token,
            };
            // SAFETY: valid epoll fd, socket fd and event.
            let rc = unsafe { libc::epoll_ctl(self.fd, libc::EPOLL_CTL_ADD, sock, &mut ev) };
            assert_eq!(rc, 0);
        }

        fn epoll_wait(&mut self, ms: i32, sc: &mut u64) -> usize {
            *sc += 1;
            // SAFETY: `events` has `len` writable entries.
            let n = unsafe {
                libc::epoll_wait(
                    self.fd,
                    self.events.as_mut_ptr(),
                    self.events.len() as i32,
                    ms,
                )
            };
            n.max(0) as usize
        }

        /// `wavey_rt_mio::poll_deadline` where `epoll_pwait2` is missing:
        /// `epoll_wait` counts in milliseconds, so sub-millisecond waits go
        /// through `ppoll` on the epoll fd, followed by `epoll_wait(0)` to
        /// collect the events and clear the edge.
        fn wait(&mut self, wait: Duration, sc: &mut u64) -> usize {
            if wait.subsec_nanos() % 1_000_000 != 0 {
                let mut pfd = libc::pollfd {
                    fd: self.fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ts = libc::timespec {
                    tv_sec: wait.as_secs() as libc::time_t,
                    tv_nsec: wait.subsec_nanos() as _,
                };
                *sc += 1;
                // SAFETY: one pollfd and a timespec, both live.
                let n = unsafe { libc::ppoll(&mut pfd, 1, &ts, std::ptr::null()) };
                if n <= 0 {
                    return 0;
                }
                return self.epoll_wait(0, sc);
            }
            self.epoll_wait(wait.as_millis() as i32, sc)
        }
    }

    impl Drop for Epoll {
        fn drop(&mut self) {
            // SAFETY: we own the epoll fd.
            unsafe { libc::close(self.fd) };
        }
    }

    /// `recvmmsg(64)` into a slab (wan_bench `LinuxBatchRx`, connected).
    struct BatchRx {
        bufs: Vec<[u8; 1600]>,
        iovs: Vec<libc::iovec>,
        msgs: Vec<libc::mmsghdr>,
    }

    impl BatchRx {
        fn new() -> BatchRx {
            let mut b = BatchRx {
                bufs: vec![[0u8; 1600]; BATCH],
                // SAFETY: all-zero iovec/mmsghdr are valid.
                iovs: vec![unsafe { std::mem::zeroed() }; BATCH],
                msgs: vec![unsafe { std::mem::zeroed() }; BATCH],
            };
            for i in 0..BATCH {
                b.iovs[i].iov_base = b.bufs[i].as_mut_ptr().cast();
                b.iovs[i].iov_len = 1600;
                b.msgs[i].msg_hdr.msg_iov = &mut b.iovs[i];
                b.msgs[i].msg_hdr.msg_iovlen = 1;
            }
            b
        }

        fn recv(&mut self, fd: RawFd, sc: &mut u64, mut f: impl FnMut(&[u8])) -> usize {
            *sc += 1;
            // SAFETY: `msgs` holds BATCH headers pointing at live buffers.
            let n = unsafe {
                libc::recvmmsg(
                    fd,
                    self.msgs.as_mut_ptr(),
                    BATCH as u32,
                    libc::MSG_DONTWAIT,
                    std::ptr::null_mut(),
                )
            };
            if n <= 0 {
                return 0;
            }
            for i in 0..n as usize {
                f(&self.bufs[i][..self.msgs[i].msg_len as usize]);
            }
            n as usize
        }
    }

    /// `sendmmsg(64)`, one datagram per message (wan_bench `LinuxBatchTx`).
    struct BatchTx {
        bufs: Vec<[u8; 1600]>,
        iovs: Vec<libc::iovec>,
        msgs: Vec<libc::mmsghdr>,
        count: usize,
    }

    impl BatchTx {
        fn new() -> BatchTx {
            BatchTx {
                bufs: vec![[0u8; 1600]; BATCH],
                // SAFETY: all-zero iovec/mmsghdr are valid.
                iovs: vec![unsafe { std::mem::zeroed() }; BATCH],
                msgs: vec![unsafe { std::mem::zeroed() }; BATCH],
                count: 0,
            }
        }

        fn slot(&mut self) -> &mut [u8; 1600] {
            &mut self.bufs[self.count]
        }

        fn commit(&mut self, len: usize) {
            let i = self.count;
            self.iovs[i].iov_base = self.bufs[i].as_mut_ptr().cast();
            self.iovs[i].iov_len = len;
            self.msgs[i].msg_hdr.msg_iov = &mut self.iovs[i];
            self.msgs[i].msg_hdr.msg_iovlen = 1;
            self.count += 1;
        }

        fn flush(&mut self, fd: RawFd, sc: &mut u64) -> usize {
            let mut done = 0;
            while done < self.count {
                *sc += 1;
                // SAFETY: `count` initialised headers pointing at live bufs.
                let n = unsafe {
                    libc::sendmmsg(
                        fd,
                        self.msgs.as_mut_ptr().add(done),
                        (self.count - done) as u32,
                        libc::MSG_DONTWAIT,
                    )
                };
                if n <= 0 {
                    break;
                }
                done += n as usize;
            }
            self.count = 0;
            done
        }
    }

    /// wan_bench GSO: `setsockopt(UDP_SEGMENT)` when the size changes, then
    /// one `send` of the super-datagram.
    fn send_gso_setsockopt(
        fd: RawFd,
        buf: &[u8],
        n_pkts: usize,
        seg: usize,
        cur: &mut i32,
        sc: &mut u64,
    ) -> bool {
        let want = if n_pkts > 1 {
            seg as i32
        } else if *cur != 0 && buf.len() > *cur as usize {
            0
        } else {
            *cur
        };
        if want != *cur {
            *sc += 1;
            // SAFETY: plain setsockopt with a live int.
            let rc = unsafe {
                libc::setsockopt(
                    fd,
                    libc::IPPROTO_UDP,
                    103,
                    (&raw const want).cast(),
                    4,
                )
            };
            if rc == 0 {
                *cur = want;
            }
        }
        *sc += 1;
        // SAFETY: sends from a live slice.
        unsafe { libc::send(fd, buf.as_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) > 0 }
    }

    /// fanout_bench GSO: `sendmsg` with an inline `UDP_SEGMENT` cmsg.
    fn send_gso_cmsg(fd: RawFd, buf: &[u8], seg: usize, sc: &mut u64) -> bool {
        let mut iov = libc::iovec {
            iov_base: buf.as_ptr() as *mut libc::c_void,
            iov_len: buf.len(),
        };
        let mut cbuf = [0u64; 4];
        // SAFETY: all-zero msghdr is valid; the cmsg is written into `cbuf`
        // (32 bytes >= CMSG_SPACE(2)), and everything outlives the call.
        let rc = unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(2) as _;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = 17;
            (*cmsg).cmsg_type = 103;
            (*cmsg).cmsg_len = libc::CMSG_LEN(2) as _;
            *(libc::CMSG_DATA(cmsg) as *mut u16) = seg as u16;
            *sc += 1;
            libc::sendmsg(fd, &msg, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
        };
        rc > 0
    }

    // ---- common -----------------------------------------------------------

    /// A named thread, so that `perf report --sort comm` and `top -H` can
    /// tell the roles apart.
    fn spawn<T: Send + 'static>(
        name: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> std::thread::JoinHandle<T> {
        std::thread::Builder::new().name(name.into()).spawn(f).unwrap()
    }

    fn udp_pair() -> (UdpSocket, UdpSocket) {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        a.set_nonblocking(true).unwrap();
        b.set_nonblocking(true).unwrap();
        (a, b)
    }

    /// Sets a socket buffer size; with CAP_NET_ADMIN (`SO_*BUFFORCE`) past
    /// `net.core.[rw]mem_max`.
    fn set_buf(sock: &UdpSocket, opt: libc::c_int, bytes: libc::c_int) {
        // SAFETY: plain setsockopt with a live int.
        unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                opt,
                (&raw const bytes).cast(),
                4,
            );
        }
    }

    /// Nanoseconds on a clock all threads share.
    #[inline]
    fn now_ns() -> u64 {
        static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
    }

    /// Latency sample: now minus the stamp at `d[at..at + 8]`.
    #[inline]
    fn age(d: &[u8], at: usize) -> u32 {
        let ts = u64::from_le_bytes(d[at..at + 8].try_into().unwrap());
        now_ns().saturating_sub(ts).min(u32::MAX as u64) as u32
    }

    fn median_us(v: &mut [u32]) -> f64 {
        if v.is_empty() {
            return 0.0;
        }
        v.sort_unstable();
        v[v.len() / 2] as f64 / 1000.0
    }

    /// The copy every sender pays: a template payload, a sequence number
    /// and a time stamp.
    #[inline]
    fn build(dst: &mut [u8], template: &[u8], seq: u64) {
        dst.copy_from_slice(template);
        dst[..8].copy_from_slice(&seq.to_le_bytes());
        dst[8..16].copy_from_slice(&now_ns().to_le_bytes());
    }

    #[derive(Clone)]
    struct Mode {
        name: String,
        uring: bool,
        gso: bool,
        one_sock: bool,
        /// Fan-out: handle ACKs after every submit inside a frame.
        reap: bool,
        /// Fan-out: submit after this many trains (0: the `--batch` value).
        batch: usize,
        cfg: Config,
    }

    fn parse_mode(s: &str) -> Mode {
        let mut parts = s.split('+');
        let base = parts.next().unwrap();
        let (uring, gso) = match base {
            "epoll" => (false, false),
            "epoll-gso" => (false, true),
            "uring" => (true, false),
            "uring-gso" => (true, true),
            other => panic!("unknown mode {other}"),
        };
        let mut cfg = Config::default();
        let mut one_sock = false;
        let mut reap = false;
        let mut batch = 0;
        for opt in parts {
            match opt {
                b if b.starts_with('b') && b[1..].parse::<usize>().is_ok() => {
                    batch = b[1..].parse().unwrap();
                }
                r if r.starts_with('r') && r[1..].parse::<u32>().is_ok() => {
                    cfg.recv_buffers = r[1..].parse().unwrap();
                }
                a if a.starts_with('a') && a[1..].parse::<usize>().is_ok() => {
                    cfg.send_arena_bytes = a[1..].parse::<usize>().unwrap() << 10;
                }
                "fixed" => cfg.fixed_files = true,
                "nofixed" => cfg.fixed_files = false,
                "noreg" => cfg.registered_ring_fd = false,
                "reg" => cfg.registered_ring_fd = true,
                "coop" => cfg.defer_taskrun = false,
                "legacy" => cfg.buffer_mode = BufferMode::Legacy,
                "1sock" => one_sock = true,
                "reap" => reap = true,
                other => panic!("unknown mode option +{other}"),
            }
        }
        Mode {
            name: s.to_string(),
            uring,
            gso,
            one_sock,
            reap,
            batch,
            cfg,
        }
    }

    struct Args {
        scenario: String,
        secs: f64,
        runs: usize,
        modes: Option<Vec<String>>,
        viewers: usize,
        fps: u64,
        pkts: usize,
        batch: usize,
        mbps: f64,
    }

    fn parse_args() -> Args {
        let argv: Vec<String> = std::env::args().skip(1).collect();
        let get = |flag: &str| {
            argv.iter()
                .position(|a| a == flag)
                .and_then(|i| argv.get(i + 1))
                .cloned()
        };
        Args {
            scenario: argv
                .first()
                .filter(|a| !a.starts_with("--"))
                .cloned()
                .unwrap_or_else(|| "all".into()),
            secs: get("--secs").map_or(4.0, |v| v.parse().unwrap()),
            runs: get("--runs").map_or(5, |v| v.parse().unwrap()),
            modes: get("--modes").map(|v| v.split(',').map(str::to_string).collect()),
            viewers: get("--viewers").map_or(256, |v| v.parse().unwrap()),
            fps: get("--fps").map_or(30, |v| v.parse().unwrap()),
            pkts: get("--pkts").map_or(8, |v| v.parse().unwrap()),
            batch: get("--batch").map_or(0, |v| v.parse().unwrap()),
            mbps: get("--mbps").map_or(160.0, |v| v.parse().unwrap()),
        }
    }

    // ---- scenario 1: one paced stream -------------------------------------

    #[derive(Clone, Copy)]
    struct StreamCfg {
        dur: Duration,
        pps: f64,
        quantum: Duration,
    }

    fn due_now(start: Instant, pps: f64, sent: u64) -> usize {
        let should = (start.elapsed().as_secs_f64() * pps) as u64;
        (should.saturating_sub(sent) as usize).min(256)
    }

    fn stream_tx_epoll(sock: UdpSocket, c: StreamCfg, gso: bool, go: Arc<Barrier>) -> Res {
        let fd = sock.as_raw_fd();
        let mut ep = Epoll::new(16);
        ep.add(fd, 0);
        let mut rx = BatchRx::new();
        let mut tx = BatchTx::new();
        let mut gso_buf = vec![0u8; MAX_GSO_BYTES + 1600];
        let mut cur_gso = 0i32;
        let template = vec![0xa7u8; SIZE];
        let mut r = Res::default();
        let mut sc = 0u64;
        go.wait();
        let u0 = thread_usage();
        let start = Instant::now();
        let mut sent = 0u64;
        loop {
            let tick = Instant::now();
            if start.elapsed() >= c.dur {
                break;
            }
            r.turns += 1;
            // 1. Drain feedback: every turn, as wan_bench's run_tx does.
            loop {
                let n = rx.recv(fd, &mut sc, |_| {});
                r.inn += n as u64;
                if n < BATCH {
                    break;
                }
            }
            // 2. Release what the pacer owes.
            let mut due = due_now(start, c.pps, sent);
            if gso {
                while due > 0 {
                    let n = due.min(MAX_GSO_BYTES / SIZE);
                    for i in 0..n {
                        build(&mut gso_buf[i * SIZE..(i + 1) * SIZE], &template, sent + i as u64);
                    }
                    if !send_gso_setsockopt(fd, &gso_buf[..n * SIZE], n, SIZE, &mut cur_gso, &mut sc) {
                        r.errors += 1;
                    }
                    sent += n as u64;
                    due -= n;
                }
            } else {
                while due > 0 {
                    let n = due.min(BATCH);
                    for i in 0..n {
                        build(&mut tx.slot()[..SIZE], &template, sent + i as u64);
                        tx.commit(SIZE);
                    }
                    if tx.flush(fd, &mut sc) != n {
                        r.errors += 1;
                    }
                    sent += n as u64;
                    due -= n;
                }
            }
            // 3. Sleep to the next pacing tick (or a feedback datagram).
            if let Some(wait) = c.quantum.checked_sub(tick.elapsed()) {
                ep.wait(wait, &mut sc);
            }
        }
        r.out = sent;
        r.syscalls = sc;
        r.finish(u0, &mut [])
    }

    fn stream_rx_epoll(sock: UdpSocket, c: StreamCfg, go: Arc<Barrier>) -> Res {
        let fd = sock.as_raw_fd();
        let mut ep = Epoll::new(16);
        ep.add(fd, 0);
        let mut rx = BatchRx::new();
        let mut tx = BatchTx::new();
        let mut r = Res::default();
        let mut sc = 0u64;
        let mut lat: Vec<u32> = Vec::with_capacity((c.pps * c.dur.as_secs_f64() * 1.2) as usize);
        go.wait();
        let u0 = thread_usage();
        let start = Instant::now();
        let end = c.dur + Duration::from_millis(50);
        let mut next_fb = Duration::from_millis(10);
        let mut since_fb = 0u32;
        let mut next_seq = 0u64;
        loop {
            let now = start.elapsed();
            if now >= end {
                break;
            }
            r.turns += 1;
            loop {
                let n = rx.recv(fd, &mut sc, |d| {
                    lat.push(age(d, 8));
                    let seq = u64::from_le_bytes(d[..8].try_into().unwrap());
                    if d.len() != SIZE || seq < next_seq {
                        r.errors += 1;
                    }
                    r.lost += seq.saturating_sub(next_seq);
                    next_seq = seq + 1;
                });
                r.inn += n as u64;
                since_fb += n as u32;
                if n < BATCH {
                    break;
                }
            }
            let now = start.elapsed();
            if since_fb >= 64 || now >= next_fb {
                tx.slot()[..FEEDBACK].fill(0x11);
                tx.commit(FEEDBACK);
                r.out += tx.flush(fd, &mut sc) as u64;
                since_fb = 0;
                next_fb = now + Duration::from_millis(10);
            }
            let wait = next_fb.saturating_sub(now).min(Duration::from_millis(5));
            if !wait.is_zero() {
                ep.wait(wait, &mut sc);
            }
        }
        r.syscalls = sc;
        r.finish(u0, &mut lat)
    }

    fn ring_syscalls(ring: &Ring) -> u64 {
        let st = ring.stats();
        st.enters + st.other_syscalls + ring.send_batches()
    }

    fn stream_tx_uring(sock: UdpSocket, c: StreamCfg, m: &Mode, go: Arc<Barrier>) -> Res {
        let mut ring = Ring::new(&m.cfg).unwrap();
        let id = ring.register_socket(&sock, 0).unwrap();
        ring.arm_recv(id).unwrap();
        let template = vec![0xa7u8; SIZE];
        let mut r = Res::default();
        go.wait();
        let u0 = thread_usage();
        let sc0 = ring_syscalls(&ring);
        let start = Instant::now();
        let mut sent = 0u64;
        loop {
            let tick = Instant::now();
            if start.elapsed() >= c.dur {
                break;
            }
            r.turns += 1;
            let mut due = due_now(start, c.pps, sent);
            while due > 0 {
                let n = if m.gso { due.min(MAX_GSO_BYTES / SIZE) } else { 1 };
                match ring.reserve(id, None, n * SIZE) {
                    Ok(mut buf) => {
                        for i in 0..n {
                            build(&mut buf[i * SIZE..(i + 1) * SIZE], &template, sent + i as u64);
                        }
                        buf.commit_gso(n * SIZE, SIZE).unwrap();
                        sent += n as u64;
                        due -= n;
                        continue;
                    }
                    Err(e) if e.is_backpressure() => {}
                    Err(e) => panic!("{e}"),
                }
                // Back-pressure: flush and retry. Nothing is dropped.
                ring.submit().unwrap();
            }
            // One syscall: the sends go out, the feedback comes in, and the
            // thread sleeps to the next pacing tick.
            let wait = c.quantum.saturating_sub(tick.elapsed());
            ring.submit_and_wait(1, Some(wait)).unwrap();
            let mut cq = ring.completions();
            while let Some(ev) = cq.next() {
                match ev {
                    Event::Recv { .. } => r.inn += 1,
                    _ => r.errors += 1,
                }
            }
        }
        r.out = sent;
        r.syscalls = ring_syscalls(&ring) - sc0;
        r.finish(u0, &mut [])
    }

    fn stream_rx_uring(sock: UdpSocket, c: StreamCfg, m: &Mode, go: Arc<Barrier>) -> Res {
        let mut ring = Ring::new(&m.cfg).unwrap();
        let id = ring.register_socket(&sock, 0).unwrap();
        ring.arm_recv(id).unwrap();
        let mut r = Res::default();
        let mut lat: Vec<u32> = Vec::with_capacity((c.pps * c.dur.as_secs_f64() * 1.2) as usize);
        go.wait();
        let u0 = thread_usage();
        let sc0 = ring_syscalls(&ring);
        let start = Instant::now();
        let end = c.dur + Duration::from_millis(50);
        let mut next_fb = Duration::from_millis(10);
        let mut since_fb = 0u32;
        let mut next_seq = 0u64;
        loop {
            let now = start.elapsed();
            if now >= end {
                break;
            }
            r.turns += 1;
            // Feedback queued below leaves in this same syscall.
            let wait = next_fb.saturating_sub(now).min(Duration::from_millis(5));
            ring.submit_and_wait(1, Some(wait)).unwrap();
            let mut cq = ring.completions();
            while let Some(ev) = cq.next() {
                match ev {
                    Event::Recv { data, .. } => {
                        lat.push(age(data, 8));
                        let seq = u64::from_le_bytes(data[..8].try_into().unwrap());
                        if data.len() != SIZE || seq < next_seq {
                            r.errors += 1;
                        }
                        r.lost += seq.saturating_sub(next_seq);
                        next_seq = seq + 1;
                        r.inn += 1;
                        since_fb += 1;
                    }
                    // The sender closes its socket 50 ms before this loop
                    // ends; feedback sent after that is refused. (The
                    // epoll loop ignores the same errors.)
                    Event::RecvError { errno, .. } | Event::SendError { errno, .. }
                        if errno == libc::ECONNREFUSED => {}
                    _ => r.errors += 1,
                }
            }
            drop(cq);
            let now = start.elapsed();
            if since_fb >= 64 || now >= next_fb {
                ring.push_send(id, &[0x11u8; FEEDBACK]).unwrap();
                r.out += 1;
                since_fb = 0;
                next_fb = now + Duration::from_millis(10);
            }
        }
        r.syscalls = ring_syscalls(&ring) - sc0;
        r.finish(u0, &mut lat)
    }

    fn run_stream(m: &Mode, a: &Args) -> Vec<(&'static str, Res)> {
        let c = StreamCfg {
            dur: Duration::from_secs_f64(a.secs),
            pps: a.mbps * 1e6 / 8.0 / SIZE as f64,
            quantum: Duration::from_micros(350),
        };
        let (tx_sock, rx_sock) = udp_pair();
        // Room for a catch-up burst when the receiver thread loses its CPU.
        set_buf(&rx_sock, libc::SO_RCVBUF, 8 << 20);
        set_buf(&rx_sock, libc::SO_RCVBUFFORCE, 8 << 20);
        let go = Arc::new(Barrier::new(2));
        let (m_tx, m_rx) = (m.clone(), m.clone());
        let (g_tx, g_rx) = (Arc::clone(&go), Arc::clone(&go));
        let rx = spawn("bench-rx", move || {
            if m_rx.uring {
                stream_rx_uring(rx_sock, c, &m_rx, g_rx)
            } else {
                stream_rx_epoll(rx_sock, c, g_rx)
            }
        });
        let tx = spawn("bench-tx", move || {
            if m_tx.uring {
                stream_tx_uring(tx_sock, c, &m_tx, g_tx)
            } else {
                stream_tx_epoll(tx_sock, c, m_tx.gso, g_tx)
            }
        });
        let (t, r) = (tx.join().unwrap(), rx.join().unwrap());
        assert_eq!(t.errors, 0, "{}: sender errors", m.name);
        assert_eq!(r.errors, 0, "{}: reordered or damaged datagrams", m.name);
        // Sequence gaps are receive-buffer overruns (the receiver thread
        // was descheduled on a busy machine); a tail may be in flight.
        assert!(t.out >= r.inn + r.lost, "{}: accounting", m.name);
        if r.lost != 0 {
            println!("note: {} lost {} datagrams to a full receive buffer", m.name, r.lost);
        }
        vec![("tx", t), ("rx", r)]
    }

    // ---- scenario 2: one fan-out shard ------------------------------------

    #[derive(Clone, Copy)]
    struct FanCfg {
        dur: Duration,
        viewers: usize,
        frame: Duration,
        pkts: usize,
        /// Submit after this many trains while building a frame (0: only
        /// on back-pressure).
        batch: usize,
    }

    /// The viewers: ACK-sized datagrams at 84 per viewer per second, phases
    /// spread evenly so that each arrives alone. The media sent to them is
    /// never read (tiny receive buffers), which costs both datapaths the
    /// same.
    fn ack_generator(
        peers: Vec<UdpSocket>,
        dur: Duration,
        go: Arc<Barrier>,
        stop: Arc<AtomicBool>,
        sent: Arc<AtomicU64>,
    ) -> Vec<UdpSocket> {
        // SAFETY: plain prctl; 1 ns timer slack for this thread only.
        unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, 1usize) };
        let n = peers.len() as u64;
        let period_ns = 1_000_000_000u64 / 84;
        let mut ack = [0x42u8; 96];
        go.wait();
        let start = Instant::now();
        let mut j = 0u64;
        let mut count = 0u64;
        while !stop.load(Ordering::Relaxed) {
            let due = Duration::from_nanos((j / n) * period_ns + (j % n) * period_ns / n);
            if due >= dur {
                break;
            }
            let now = start.elapsed();
            if due > now {
                std::thread::sleep(due - now);
            }
            ack[..8].copy_from_slice(&now_ns().to_le_bytes());
            if peers[(j % n) as usize].send(&ack).is_ok() {
                count += 1;
            }
            j += 1;
        }
        sent.store(count, Ordering::Release);
        // Handed back so the viewers' sockets outlive the server's loop.
        peers
    }

    fn fan_timeout(start: Instant, next_frame: Duration, next_sweep: Duration) -> Duration {
        let now = start.elapsed();
        next_frame
            .min(next_sweep)
            .saturating_sub(now)
            .min(Duration::from_millis(2))
    }

    fn fan_server_epoll(socks: Vec<UdpSocket>, c: FanCfg, go: Arc<Barrier>) -> Res {
        let mut ep = Epoll::new(256);
        for (k, s) in socks.iter().enumerate() {
            ep.add(s.as_raw_fd(), k as u64);
        }
        let template = vec![0xa7u8; SIZE];
        let mut buf = vec![0u8; MAX_GSO_BYTES + 1600];
        let mut rx_buf = [0u8; 1600];
        let mut r = Res::default();
        let mut sc = 0u64;
        let mut lat: Vec<u32> = Vec::with_capacity(c.viewers * 100 * (c.dur.as_secs() as usize + 1));
        let mut frames: Vec<u32> = Vec::with_capacity(4096);
        go.wait();
        let u0 = thread_usage();
        let start = Instant::now();
        let (mut next_frame, mut next_sweep) = (c.frame, Duration::from_millis(2));
        let mut seq = 0u64;
        loop {
            if start.elapsed() >= c.dur {
                break;
            }
            r.turns += 1;
            let wait = fan_timeout(start, next_frame, next_sweep);
            let n = ep.wait(wait, &mut sc);
            // 1. Per ready socket: recv until EAGAIN (fanout_bench).
            for ev in &ep.events[..n] {
                let k = ev.u64 as usize;
                loop {
                    sc += 1;
                    // SAFETY: receives into a live buffer.
                    let len = unsafe {
                        libc::recv(
                            socks[k].as_raw_fd(),
                            rx_buf.as_mut_ptr().cast(),
                            rx_buf.len(),
                            libc::MSG_DONTWAIT,
                        )
                    };
                    if len <= 0 {
                        break;
                    }
                    lat.push(age(&rx_buf, 0));
                    r.inn += 1;
                }
            }
            let now = start.elapsed();
            // 2. A frame for every viewer: one GSO sendmsg each.
            if now >= next_frame {
                next_frame += c.frame;
                let t0 = Instant::now();
                for s in &socks {
                    for i in 0..c.pkts {
                        build(&mut buf[i * SIZE..(i + 1) * SIZE], &template, seq);
                        seq += 1;
                    }
                    if !send_gso_cmsg(s.as_raw_fd(), &buf[..c.pkts * SIZE], SIZE, &mut sc) {
                        r.errors += 1;
                    }
                    r.out += c.pkts as u64;
                }
                frames.push(t0.elapsed().as_nanos() as u32);
            }
            // 3. The 2 ms timer sweep (nothing to send in this model).
            if now >= next_sweep {
                next_sweep = now + Duration::from_millis(2);
            }
        }
        r.syscalls = sc;
        r.frame_us = median_us(&mut frames);
        r.finish(u0, &mut lat)
    }

    /// Takes every completion the ring holds: the shard's ACK handling.
    fn fan_reap(ring: &mut Ring, r: &mut Res, lat: &mut Vec<u32>) {
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::Recv { data, .. } => {
                    lat.push(age(data, 0));
                    r.inn += 1;
                }
                _ => r.errors += 1,
            }
        }
    }

    fn fan_server_uring(
        socks: Vec<UdpSocket>,
        peers: Vec<SocketAddr>,
        c: FanCfg,
        m: &Mode,
        go: Arc<Barrier>,
    ) -> Res {
        let cfg = Config {
            // No viewer joins or leaves here. A server with churn leaves
            // room on top: a socket that leaves keeps its slot for a turn
            // or two (`Ring::deregister_socket`).
            max_sockets: c.viewers.max(1) as u32,
            // Queue room for a whole frame; the send arena decides how
            // many trains go out per submit (`ArenaFull`: submit, retry).
            sq_entries: (c.viewers as u32).max(512),
            send_slots: (c.viewers as u32).max(512),
            ..m.cfg.clone()
        };
        let mut ring = Ring::new(&cfg).unwrap();
        let mut ids = Vec::new();
        for (k, s) in socks.iter().enumerate() {
            let id = ring.register_socket(s, k as u64).unwrap();
            if m.one_sock {
                ring.arm_recv_from(id).unwrap();
            } else {
                ring.arm_recv(id).unwrap();
            }
            ids.push(id);
        }
        drop(socks); // the ring holds them
        let template = vec![0xa7u8; SIZE];
        let mut r = Res::default();
        let mut lat: Vec<u32> = Vec::with_capacity(c.viewers * 100 * (c.dur.as_secs() as usize + 1));
        let mut frames: Vec<u32> = Vec::with_capacity(4096);
        go.wait();
        let u0 = thread_usage();
        let sc0 = ring_syscalls(&ring);
        let start = Instant::now();
        let (mut next_frame, mut next_sweep) = (c.frame, Duration::from_millis(2));
        let mut seq = 0u64;
        loop {
            if start.elapsed() >= c.dur {
                break;
            }
            r.turns += 1;
            // One syscall: ACKs come in, anything queued goes out, the
            // thread sleeps to the next frame or sweep.
            let wait = fan_timeout(start, next_frame, next_sweep);
            ring.submit_and_wait(1, Some(wait)).unwrap();
            fan_reap(&mut ring, &mut r, &mut lat);
            let now = start.elapsed();
            if now >= next_frame {
                next_frame += c.frame;
                let t0 = Instant::now();
                let mut in_batch = 0;
                for k in 0..c.viewers {
                    let (id, dst) = if m.one_sock {
                        (ids[0], Some(peers[k]))
                    } else {
                        (ids[k], None)
                    };
                    loop {
                        match ring.reserve(id, dst, c.pkts * SIZE) {
                            Ok(mut buf) => {
                                for i in 0..c.pkts {
                                    build(&mut buf[i * SIZE..(i + 1) * SIZE], &template, seq);
                                    seq += 1;
                                }
                                buf.commit_gso(c.pkts * SIZE, SIZE).unwrap();
                                break;
                            }
                            Err(e) if e.is_backpressure() => {}
                            Err(e) => panic!("{e}"),
                        }
                        // Back-pressure (the send arena is full): flush and
                        // retry. The ACKs that came in meanwhile are in the
                        // completion queue already; `+reap` takes them now
                        // instead of after the frame.
                        if ring.submit().unwrap() != 0 && m.reap {
                            fan_reap(&mut ring, &mut r, &mut lat);
                        }
                    }
                    r.out += c.pkts as u64;
                    in_batch += 1;
                    if c.batch != 0 && in_batch == c.batch {
                        if ring.submit().unwrap() != 0 && m.reap {
                            fan_reap(&mut ring, &mut r, &mut lat);
                        }
                        in_batch = 0;
                    }
                }
                // The frame leaves now (the wait at the top of the loop
                // would send it just the same; this way it can be timed).
                ring.submit().unwrap();
                frames.push(t0.elapsed().as_nanos() as u32);
            }
            if now >= next_sweep {
                next_sweep = now + Duration::from_millis(2);
            }
        }
        r.syscalls = ring_syscalls(&ring) - sc0;
        r.frame_us = median_us(&mut frames);
        r.errors += ring.stats().send_errors;
        r.finish(u0, &mut lat)
    }

    fn run_fanout(m: &Mode, a: &Args) -> Vec<(&'static str, Res)> {
        let c = FanCfg {
            dur: Duration::from_secs_f64(a.secs),
            viewers: a.viewers,
            frame: Duration::from_nanos(1_000_000_000 / a.fps),
            pkts: a.pkts,
            batch: if m.batch != 0 { m.batch } else { a.batch },
        };
        let mut server_socks = Vec::new();
        let mut peer_socks = Vec::new();
        let mut peer_addrs = Vec::new();
        if m.one_sock {
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            s.set_nonblocking(true).unwrap();
            // One socket takes every viewer's ACKs: give it a shard-sized
            // buffer (the per-viewer sockets have a default one each).
            set_buf(&s, libc::SO_RCVBUF, 8 << 20);
            set_buf(&s, libc::SO_RCVBUFFORCE, 8 << 20);
            let addr = s.local_addr().unwrap();
            for _ in 0..c.viewers {
                let p = UdpSocket::bind("127.0.0.1:0").unwrap();
                p.connect(addr).unwrap();
                peer_addrs.push(p.local_addr().unwrap());
                peer_socks.push(p);
            }
            server_socks.push(s);
        } else {
            for _ in 0..c.viewers {
                let (s, p) = udp_pair();
                p.set_nonblocking(false).unwrap();
                peer_addrs.push(p.local_addr().unwrap());
                server_socks.push(s);
                peer_socks.push(p);
            }
        }
        for p in &peer_socks {
            set_buf(p, libc::SO_RCVBUF, 1);
        }
        let go = Arc::new(Barrier::new(2));
        let stop = Arc::new(AtomicBool::new(false));
        let acks_sent = Arc::new(AtomicU64::new(0));
        let gen = {
            let (go, stop, sent) = (Arc::clone(&go), Arc::clone(&stop), Arc::clone(&acks_sent));
            let dur = c.dur.saturating_sub(Duration::from_millis(100));
            spawn("bench-acks", move || ack_generator(peer_socks, dur, go, stop, sent))
        };
        let server = {
            let (m, go) = (m.clone(), Arc::clone(&go));
            spawn("bench-shard", move || {
                if m.uring {
                    fan_server_uring(server_socks, peer_addrs, c, &m, go)
                } else {
                    fan_server_epoll(server_socks, c, go)
                }
            })
        };
        let mut r = server.join().unwrap();
        stop.store(true, Ordering::Relaxed);
        let _peers = gen.join().unwrap();
        let acks = acks_sent.load(Ordering::Acquire);
        assert_eq!(r.errors, 0, "{}: send errors", m.name);
        assert!(r.inn <= acks, "{}: accounting", m.name);
        r.lost = acks - r.inn;
        if r.lost != 0 {
            println!("note: {} lost {} ACKs to a full receive buffer", m.name, r.lost);
        }
        vec![("shard", r)]
    }

    // ---- micro: cost of one send, by ring option ---------------------------

    /// Nanoseconds per datagram for `per_enter` small sends per syscall,
    /// best of `runs` (the minimum is what the code costs; the rest is the
    /// machine). The peer never reads, so the receive side is a cheap drop.
    fn micro(a: &Args) {
        let variants = [
            "send()", "uring", "uring+fixed", "uring+reg", "uring+coop", "uring+fixed+reg",
        ];
        // A second thread, parked: with it the process shares its descriptor
        // table, as every real server does, and the kernel's descriptor
        // lookup takes a reference per syscall (what `+reg` saves).
        std::thread::spawn(|| loop {
            std::thread::park();
        });
        println!("\n== micro: ns per 64-byte datagram, best of {} x 300 ms ==", a.runs);
        println!("{:<20} {:>14} {:>14} {:>14}", "variant", "1 per enter", "8 per enter", "32 per enter");
        let mut best = vec![[f64::INFINITY; 3]; variants.len()];
        for _ in 0..a.runs {
            for (vi, v) in variants.iter().enumerate() {
                for (bi, per_enter) in [1usize, 8, 32].into_iter().enumerate() {
                    let (s, p) = udp_pair();
                    set_buf(&p, libc::SO_RCVBUF, 1);
                    let payload = [0x33u8; 64];
                    let t0 = Instant::now();
                    let mut n = 0u64;
                    if *v == "send()" {
                        while t0.elapsed() < Duration::from_millis(300) {
                            for _ in 0..256 {
                                // SAFETY: sends from a live buffer.
                                unsafe {
                                    libc::send(s.as_raw_fd(), payload.as_ptr().cast(), 64, libc::MSG_DONTWAIT);
                                }
                            }
                            n += 256;
                        }
                    } else {
                        let m = parse_mode(v);
                        let mut ring = Ring::new(&m.cfg).unwrap();
                        let id = ring.register_socket(&s, 0).unwrap();
                        while t0.elapsed() < Duration::from_millis(300) {
                            for _ in 0..(256 / per_enter) {
                                for _ in 0..per_enter {
                                    ring.push_send(id, &payload).unwrap();
                                }
                                ring.submit().unwrap();
                            }
                            n += 256;
                        }
                        assert_eq!(ring.stats().send_errors, 0);
                        assert!(ring.completions().next().is_none());
                    }
                    let ns = t0.elapsed().as_nanos() as f64 / n as f64;
                    best[vi][bi] = best[vi][bi].min(ns);
                    drop(p);
                }
            }
        }
        for (vi, v) in variants.iter().enumerate() {
            println!("{:<20} {:>14.0} {:>14.0} {:>14.0}", v, best[vi][0], best[vi][1], best[vi][2]);
        }
    }

    // ---- driver -----------------------------------------------------------

    /// `min / median / max` of one column over the runs.
    fn spread(v: &[f64]) -> String {
        let mut v = v.to_vec();
        v.sort_by(f64::total_cmp);
        let (min, med, max) = (v[0], v[v.len() / 2], v[v.len() - 1]);
        if max >= 1000.0 {
            format!("{min:.0} / {med:.0} / {max:.0}")
        } else if max >= 20.0 {
            format!("{min:.1} / {med:.1} / {max:.1}")
        } else {
            format!("{min:.2} / {med:.2} / {max:.2}")
        }
    }

    fn report(title: &str, modes: &[Mode], all: &[Vec<Vec<(&'static str, Res)>>]) {
        println!("\n== {title}: min / median / max of {} interleaved runs ==", all[0].len());
        type Col<'a> = (&'a str, &'a dyn Fn(&Res) -> f64);
        let cols: [Col; 10] = [
            ("syscalls", &|r| r.syscalls as f64),
            ("syscalls per turn", &|r| r.syscalls as f64 / r.turns.max(1) as f64),
            ("dgrams per syscall", &|r| (r.out + r.inn) as f64 / r.syscalls.max(1) as f64),
            ("vol ctx switches", &|r| r.vcsw as f64),
            ("cpu ms (user+sys)", &|r| r.user_ms + r.sys_ms),
            ("user ms", &|r| r.user_ms),
            ("sys ms", &|r| r.sys_ms),
            ("latency p50 us", &|r| r.p50_us),
            ("latency p99 us", &|r| r.p99_us),
            ("frame us (median per run)", &|r| r.frame_us),
        ];
        for (name, f) in cols {
            println!("-- {name}");
            for (mi, m) in modes.iter().enumerate() {
                for ri in 0..all[mi][0].len() {
                    let role = all[mi][0][ri].0;
                    let v: Vec<f64> = all[mi].iter().map(|run| f(&run[ri].1)).collect();
                    if v.iter().all(|x| *x == 0.0) {
                        continue; // not measured for this thread
                    }
                    println!("   {:<22} {:<6} {}", m.name, role, spread(&v));
                }
            }
        }
    }

    type Runner = fn(&Mode, &Args) -> Vec<(&'static str, Res)>;

    fn scenario(title: &str, default_modes: &[&str], a: &Args, run: Runner) {
        let modes: Vec<Mode> = match &a.modes {
            Some(v) => v.iter().map(|s| parse_mode(s)).collect(),
            None => default_modes.iter().map(|s| parse_mode(s)).collect(),
        };
        let mut all: Vec<Vec<Vec<(&'static str, Res)>>> = vec![Vec::new(); modes.len()];
        // Interleave the modes so that drift on a shared machine hits all
        // of them alike.
        for run_idx in 0..a.runs {
            for (mi, m) in modes.iter().enumerate() {
                let res = run(m, a);
                for (role, r) in &res {
                    println!(
                        "run {run_idx} {title} {:<20} {role:<5} syscalls={} user_ms={:.1} sys_ms={:.1} vcsw={} ivcsw={} turns={} out={} in={} lost={} p50_us={:.1} p99_us={:.1} frame_us={:.0}",
                        m.name, r.syscalls, r.user_ms, r.sys_ms, r.vcsw, r.ivcsw, r.turns, r.out, r.inn, r.lost, r.p50_us, r.p99_us, r.frame_us
                    );
                }
                all[mi].push(res);
            }
        }
        report(title, &modes, &all);
    }

    pub fn main() {
        let a = parse_args();
        match uring::probe() {
            Ok(caps) => println!("io_uring: {caps:?}"),
            Err(e) => {
                println!("io_uring unavailable ({e}); epoll modes only");
                if a.modes.is_none() {
                    println!("pass --modes epoll,epoll-gso to run them");
                    return;
                }
            }
        }
        if a.scenario == "micro" {
            micro(&a);
        }
        if a.scenario == "stream" || a.scenario == "all" {
            scenario(
                "stream",
                &["epoll", "uring", "epoll-gso", "uring-gso"],
                &a,
                run_stream,
            );
        }
        if a.scenario == "fanout" || a.scenario == "all" {
            scenario(
                "fanout",
                &["epoll-gso", "uring-gso", "uring-gso+reap", "uring-gso+1sock"],
                &a,
                run_fanout,
            );
        }
    }
}
