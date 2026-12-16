//! Real-UDP head-to-head benchmark: C `libsrt 1.5.7` vs `wavey-rt`.
//!
//! Both protocols send the exact same 4K 24 fps 80 Mbit/s stream over real UDP
//! sockets through the exact same in-process UDP impairment proxy (symmetric
//! RTT delay + seeded Bernoulli/Gilbert-Elliott packet loss).

use mio::{Events, Poll, Token};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use wavey_rt_core::{FecMode, Priority, SessionConfig};
use wavey_rt_mio::Engine;

const PAYLOAD_BYTES: usize = 1316;
const FPS: u64 = 24;
const FRAME_INTERVAL_US: u64 = 1_000_000 / FPS; // 41_666 us

// ---------------------------------------------------------------------------
// C libsrt 1.5.7 FFI
// ---------------------------------------------------------------------------

#[allow(non_snake_case, non_camel_case_types, dead_code)]
mod srt_ffi {
    use std::os::raw::{c_char, c_int, c_void};
    pub type SRTSOCKET = i32;
    pub const SRT_INVALID_SOCK: SRTSOCKET = -1;
    pub const SRTO_SNDSYN: c_int = 1;
    pub const SRTO_RCVSYN: c_int = 2;
    pub const SRTO_FC: c_int = 4;
    pub const SRTO_SNDBUF: c_int = 5;
    pub const SRTO_RCVBUF: c_int = 6;
    pub const SRTO_UDP_SNDBUF: c_int = 8;
    pub const SRTO_UDP_RCVBUF: c_int = 9;
    pub const SRTO_MAXBW: c_int = 16;
    pub const SRTO_TSBPDMODE: c_int = 22;
    pub const SRTO_LATENCY: c_int = 23;
    pub const SRTO_TLPKTDROP: c_int = 31;
    pub const SRTO_CONNTIMEO: c_int = 36;
    pub const SRTO_RCVLATENCY: c_int = 43;
    pub const SRTO_PEERLATENCY: c_int = 44;
    pub const SRTO_PAYLOADSIZE: c_int = 49;
    pub const SRTO_TRANSTYPE: c_int = 50;
    pub const SRTO_RETRANSMITALGO: c_int = 61;
    pub const SRTT_LIVE: c_int = 0;

    extern "C" {
        pub fn srt_startup() -> c_int;
        pub fn srt_cleanup() -> c_int;
        pub fn srt_create_socket() -> SRTSOCKET;
        pub fn srt_setsockflag(
            u: SRTSOCKET,
            opt: c_int,
            optval: *const c_void,
            optlen: c_int,
        ) -> c_int;
        pub fn srt_bind(u: SRTSOCKET, name: *const libc::sockaddr, namelen: c_int) -> c_int;
        pub fn srt_listen(u: SRTSOCKET, backlog: c_int) -> c_int;
        pub fn srt_accept(
            u: SRTSOCKET,
            addr: *mut libc::sockaddr,
            addrlen: *mut c_int,
        ) -> SRTSOCKET;
        pub fn srt_connect(u: SRTSOCKET, name: *const libc::sockaddr, namelen: c_int) -> c_int;
        pub fn srt_sendmsg2(
            u: SRTSOCKET,
            msg: *const c_char,
            msgsize: c_int,
            mctrl: *mut c_void,
        ) -> c_int;
        pub fn srt_recvmsg(u: SRTSOCKET, buf: *mut c_char, len: c_int) -> c_int;
        pub fn srt_close(u: SRTSOCKET) -> c_int;
        pub fn srt_getlasterror(errno_loc: *mut c_int) -> c_int;
        pub fn srt_getlasterror_str() -> *const c_char;
        pub fn srt_getversion() -> u32;
    }
}

fn srt_err(ctx: &str) -> String {
    unsafe {
        let code = srt_ffi::srt_getlasterror(std::ptr::null_mut());
        let ptr = srt_ffi::srt_getlasterror_str();
        let msg = if ptr.is_null() {
            "unknown"
        } else {
            CStr::from_ptr(ptr).to_str().unwrap_or("utf8-err")
        };
        format!("{ctx}: srt error {code}: {msg}")
    }
}

fn srt_set_i32(sock: srt_ffi::SRTSOCKET, opt: c_int, val: i32) {
    let rc = unsafe {
        srt_ffi::srt_setsockflag(
            sock,
            opt,
            &val as *const i32 as *const c_void,
            std::mem::size_of::<i32>() as c_int,
        )
    };
    assert_eq!(rc, 0, "{}", srt_err(&format!("setsockflag({opt})")));
}

fn srt_set_i64(sock: srt_ffi::SRTSOCKET, opt: c_int, val: i64) {
    let rc = unsafe {
        srt_ffi::srt_setsockflag(
            sock,
            opt,
            &val as *const i64 as *const c_void,
            std::mem::size_of::<i64>() as c_int,
        )
    };
    assert_eq!(rc, 0, "{}", srt_err(&format!("setsockflag({opt})")));
}

fn to_sockaddr_in(addr: SocketAddrV4) -> libc::sockaddr_in {
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    #[cfg(target_os = "macos")]
    {
        sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
    }
    sa.sin_family = libc::AF_INET as libc::sa_family_t;
    sa.sin_port = addr.port().to_be();
    sa.sin_addr = libc::in_addr {
        s_addr: u32::from_ne_bytes(addr.ip().octets()),
    };
    sa
}

// ---------------------------------------------------------------------------
// Deterministic RNG & Loss Model (identical for both protocols)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

struct LossModel {
    rng: Rng,
    p_loss: f64,
    burst_len: f64,
    in_burst: bool,
}

impl LossModel {
    fn new(seed: u64, loss_pct: f64, burst_len: f64) -> Self {
        Self {
            rng: Rng(seed),
            p_loss: loss_pct / 100.0,
            burst_len: burst_len.max(1.0),
            in_burst: false,
        }
    }

    fn should_drop(&mut self) -> bool {
        if self.p_loss <= 0.0 {
            return false;
        }
        if self.burst_len <= 1.0 {
            return self.rng.unit() < self.p_loss;
        }
        let p_leave = 1.0 / self.burst_len;
        let p_enter = (self.p_loss * p_leave) / (1.0 - self.p_loss).max(1e-6);
        if self.in_burst {
            if self.rng.unit() < p_leave {
                self.in_burst = false;
            }
        } else if self.rng.unit() < p_enter {
            self.in_burst = true;
        }
        self.in_burst
    }
}

// ---------------------------------------------------------------------------
// Real-UDP Impairment Proxy
// ---------------------------------------------------------------------------

#[derive(Eq, PartialEq)]
struct DelayedPkt {
    deliver_at: Instant,
    seq: u64,
    to_rx: bool,
    data: Vec<u8>,
}

impl Ord for DelayedPkt {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .deliver_at
            .cmp(&self.deliver_at)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}
impl PartialOrd for DelayedPkt {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn make_udp_socket(buf_bytes: usize) -> UdpSocket {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    let _ = sock.set_recv_buffer_size(buf_bytes);
    let _ = sock.set_send_buffer_size(buf_bytes);
    sock.set_nonblocking(true).unwrap();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    sock.bind(&bind.into()).unwrap();
    sock.into()
}

struct UdpProxy {
    tx_entry: SocketAddr,
    rx_entry: SocketAddr,
    impair_enabled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    tx_wire_bytes: Arc<AtomicU64>,
    tx_wire_pkts: Arc<AtomicU64>,
    tx_dropped_pkts: Arc<AtomicU64>,
    handle: Option<thread::JoinHandle<()>>,
}

impl UdpProxy {
    fn start(rx_dest: SocketAddr, rtt_ms: u64, loss_pct: f64, burst_len: f64, seed: u64) -> Self {
        let tx_sock = make_udp_socket(8 * 1024 * 1024);
        let rx_sock = make_udp_socket(8 * 1024 * 1024);
        let tx_entry = tx_sock.local_addr().unwrap();
        let rx_entry = rx_sock.local_addr().unwrap();

        let impair_enabled = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let tx_wire_bytes = Arc::new(AtomicU64::new(0));
        let tx_wire_pkts = Arc::new(AtomicU64::new(0));
        let tx_dropped_pkts = Arc::new(AtomicU64::new(0));

        let imp = impair_enabled.clone();
        let st = stop.clone();
        let bytes = tx_wire_bytes.clone();
        let pkts = tx_wire_pkts.clone();
        let drops = tx_dropped_pkts.clone();

        let one_way = Duration::from_micros((rtt_ms * 1000) / 2);

        let handle = thread::spawn(move || {
            let mut heap: BinaryHeap<DelayedPkt> = BinaryHeap::with_capacity(8192);
            let mut fwd_loss = LossModel::new(seed, loss_pct, burst_len);
            let mut rev_loss = LossModel::new(seed ^ 0x55AA_33CC_11EE_7799, loss_pct, burst_len);
            let mut tx_peer: Option<SocketAddr> = None;
            let mut buf = [0u8; 2048];
            let mut seq = 0u64;

            while !st.load(Ordering::Relaxed) {
                let mut did_work = false;
                let now = Instant::now();
                let active = imp.load(Ordering::Relaxed);

                // Drain TX -> RX
                for _ in 0..64 {
                    match tx_sock.recv_from(&mut buf) {
                        Ok((n, src)) => {
                            did_work = true;
                            tx_peer = Some(src);
                            if active {
                                bytes.fetch_add(n as u64, Ordering::Relaxed);
                                pkts.fetch_add(1, Ordering::Relaxed);
                                if fwd_loss.should_drop() {
                                    drops.fetch_add(1, Ordering::Relaxed);
                                    continue;
                                }
                            }
                            seq += 1;
                            heap.push(DelayedPkt {
                                deliver_at: now + one_way,
                                seq,
                                to_rx: true,
                                data: buf[..n].to_vec(),
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }

                // Drain RX -> TX
                for _ in 0..64 {
                    match rx_sock.recv_from(&mut buf) {
                        Ok((n, _src)) => {
                            did_work = true;
                            if active && rev_loss.should_drop() {
                                continue;
                            }
                            seq += 1;
                            heap.push(DelayedPkt {
                                deliver_at: now + one_way,
                                seq,
                                to_rx: false,
                                data: buf[..n].to_vec(),
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }

                // Deliver due packets
                let now = Instant::now();
                while let Some(top) = heap.peek() {
                    if top.deliver_at > now {
                        break;
                    }
                    let pkt = heap.pop().unwrap();
                    did_work = true;
                    if pkt.to_rx {
                        let _ = rx_sock.send_to(&pkt.data, rx_dest);
                    } else if let Some(peer) = tx_peer {
                        let _ = tx_sock.send_to(&pkt.data, peer);
                    }
                }

                if !did_work {
                    thread::sleep(Duration::from_micros(100));
                }
            }
        });

        Self {
            tx_entry,
            rx_entry,
            impair_enabled,
            stop,
            tx_wire_bytes,
            tx_wire_pkts,
            tx_dropped_pkts,
            handle: Some(handle),
        }
    }

    fn enable_impairment(&self) {
        self.tx_wire_bytes.store(0, Ordering::Relaxed);
        self.tx_wire_pkts.store(0, Ordering::Relaxed);
        self.tx_dropped_pkts.store(0, Ordering::Relaxed);
        self.impair_enabled.store(true, Ordering::Relaxed);
    }

    fn stats(&self) -> (u64, u64, u64) {
        (
            self.tx_wire_bytes.load(Ordering::Relaxed),
            self.tx_wire_pkts.load(Ordering::Relaxed),
            self.tx_dropped_pkts.load(Ordering::Relaxed),
        )
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ---------------------------------------------------------------------------
// 4K 24fps Workload Schedule (identical for both protocols)
// ---------------------------------------------------------------------------

struct FrameSpec {
    frame_id: u32,
    is_idr: bool,
    frag_count: u16,
}

fn build_schedule(rate_mbps: f64, secs: u64) -> (Vec<FrameSpec>, u64) {
    let total_frames = (secs * FPS) as u32;
    let avg_bytes_per_frame = (rate_mbps * 1_000_000.0 / 8.0) / (FPS as f64);
    let mut frames = Vec::with_capacity(total_frames as usize);
    let mut total_media_bytes = 0u64;
    for fid in 0..total_frames {
        let is_idr = fid % 24 == 0;
        let mult = if is_idr { 3.0 } else { 21.0 / 23.0 };
        let bytes = (avg_bytes_per_frame * mult).round() as usize;
        let frags = ((bytes + PAYLOAD_BYTES - 1) / PAYLOAD_BYTES).max(1) as u16;
        total_media_bytes += (frags as u64) * (PAYLOAD_BYTES as u64);
        frames.push(FrameSpec {
            frame_id: fid,
            is_idr,
            frag_count: frags,
        });
    }
    (frames, total_media_bytes)
}

fn stamp_unit(buf: &mut [u8; PAYLOAD_BYTES], fid: u32, fidx: u16, fcnt: u16, sent_us: u32) {
    buf[0..4].copy_from_slice(&fid.to_be_bytes());
    buf[4..6].copy_from_slice(&fidx.to_be_bytes());
    buf[6..8].copy_from_slice(&fcnt.to_be_bytes());
    buf[8..12].copy_from_slice(&sent_us.to_be_bytes());
}

fn parse_unit(buf: &[u8]) -> Option<(u32, u16, u16, u32)> {
    if buf.len() < 12 {
        return None;
    }
    let fid = u32::from_be_bytes(buf[0..4].try_into().ok()?);
    let fidx = u16::from_be_bytes(buf[4..6].try_into().ok()?);
    let fcnt = u16::from_be_bytes(buf[6..8].try_into().ok()?);
    let sent_us = u32::from_be_bytes(buf[8..12].try_into().ok()?);
    Some((fid, fidx, fcnt, sent_us))
}

#[derive(Debug, Clone)]
struct BenchResult {
    frames_evaluated: u64,
    frames_bad: u64,
    overhead_pct: f64,
    #[allow(dead_code)]
    p50_ms: f64,
    p99_ms: f64,
    #[allow(dead_code)]
    drop_pct_actual: f64,
}

fn evaluate(
    schedule: &[FrameSpec],
    media_bytes: u64,
    wire_bytes: u64,
    wire_pkts: u64,
    dropped_pkts: u64,
    received: &HashMap<u32, HashSet<u16>>,
    mut latencies_us: Vec<u64>,
) -> BenchResult {
    // Skip first 2 warmup frames (matches netsim.rs: 358 of 360 frames).
    let skip = 2usize.min(schedule.len());
    let mut bad = 0u64;
    let evaluated = (schedule.len() - skip) as u64;
    for f in &schedule[skip..] {
        let got = received.get(&f.frame_id).map_or(0, |s| s.len());
        if got < f.frag_count as usize {
            bad += 1;
        }
    }
    latencies_us.sort_unstable();
    let p50 = if latencies_us.is_empty() {
        0.0
    } else {
        latencies_us[latencies_us.len() / 2] as f64 / 1000.0
    };
    let p99 = if latencies_us.is_empty() {
        0.0
    } else {
        latencies_us[(latencies_us.len() * 99) / 100] as f64 / 1000.0
    };
    let overhead_pct = ((wire_bytes as f64 - media_bytes as f64) / media_bytes as f64) * 100.0;
    let drop_pct_actual = if wire_pkts > 0 {
        (dropped_pkts as f64 / wire_pkts as f64) * 100.0
    } else {
        0.0
    };
    BenchResult {
        frames_evaluated: evaluated,
        frames_bad: bad,
        overhead_pct,
        p50_ms: p50,
        p99_ms: p99,
        drop_pct_actual,
    }
}

// ---------------------------------------------------------------------------
// Runner 1: Real C libsrt 1.5.7 over UDP Proxy
// ---------------------------------------------------------------------------

fn configure_srt_socket(sock: srt_ffi::SRTSOCKET, latency_ms: i32) {
    srt_set_i32(sock, srt_ffi::SRTO_TRANSTYPE, srt_ffi::SRTT_LIVE);
    srt_set_i32(sock, srt_ffi::SRTO_PAYLOADSIZE, PAYLOAD_BYTES as i32);
    srt_set_i32(sock, srt_ffi::SRTO_TSBPDMODE, 1);
    srt_set_i32(sock, srt_ffi::SRTO_TLPKTDROP, 1);
    srt_set_i32(sock, srt_ffi::SRTO_LATENCY, latency_ms);
    srt_set_i32(sock, srt_ffi::SRTO_RCVLATENCY, latency_ms);
    srt_set_i32(sock, srt_ffi::SRTO_PEERLATENCY, latency_ms);
    srt_set_i32(sock, srt_ffi::SRTO_RETRANSMITALGO, 1);
    srt_set_i64(sock, srt_ffi::SRTO_MAXBW, -1);
    let fc: i32 = 32768;
    srt_set_i32(sock, srt_ffi::SRTO_FC, fc);
    srt_set_i32(sock, srt_ffi::SRTO_SNDBUF, fc * 1472);
    srt_set_i32(sock, srt_ffi::SRTO_RCVBUF, fc * 1472);
    srt_set_i32(sock, srt_ffi::SRTO_UDP_SNDBUF, 8 * 1024 * 1024);
    srt_set_i32(sock, srt_ffi::SRTO_UDP_RCVBUF, 8 * 1024 * 1024);
    srt_set_i32(sock, srt_ffi::SRTO_CONNTIMEO, 5000);
}

fn run_libsrt(
    rtt_ms: u64,
    latency_ms: u64,
    loss_pct: f64,
    burst_len: f64,
    rate_mbps: f64,
    secs: u64,
    seed: u64,
) -> BenchResult {
    let (schedule, media_bytes) = build_schedule(rate_mbps, secs);

    // Pick a free UDP port for libsrt listener.
    let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
    let rx_port = probe.local_addr().unwrap().port();
    drop(probe);
    let rx_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, rx_port);

    let proxy = UdpProxy::start(SocketAddr::V4(rx_addr), rtt_ms, loss_pct, burst_len, seed);
    let tx_target = match proxy.tx_entry {
        SocketAddr::V4(v4) => v4,
        _ => unreachable!(),
    };

    let listen_sock = unsafe { srt_ffi::srt_create_socket() };
    assert_ne!(listen_sock, srt_ffi::SRT_INVALID_SOCK);
    configure_srt_socket(listen_sock, latency_ms as i32);
    let sa_rx = to_sockaddr_in(rx_addr);
    assert_eq!(
        unsafe {
            srt_ffi::srt_bind(
                listen_sock,
                &sa_rx as *const libc::sockaddr_in as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as c_int,
            )
        },
        0,
        "{}",
        srt_err("srt_bind")
    );
    assert_eq!(
        unsafe { srt_ffi::srt_listen(listen_sock, 4) },
        0,
        "{}",
        srt_err("srt_listen")
    );

    let done_tx = Arc::new(AtomicBool::new(false));
    let done_rx = done_tx.clone();
    let t0 = Instant::now();

    let rx_handle = thread::spawn(move || {
        let mut peer: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        let mut peer_len = std::mem::size_of::<libc::sockaddr_in>() as c_int;
        let accepted = unsafe {
            srt_ffi::srt_accept(
                listen_sock,
                &mut peer as *mut libc::sockaddr_in as *mut libc::sockaddr,
                &mut peer_len,
            )
        };
        assert_ne!(accepted, srt_ffi::SRT_INVALID_SOCK, "{}", srt_err("srt_accept"));
        srt_set_i32(accepted, srt_ffi::SRTO_RCVSYN, 0);

        let mut received: HashMap<u32, HashSet<u16>> = HashMap::new();
        let mut latencies_us: Vec<u64> = Vec::with_capacity(120_000);
        let mut buf = [0u8; 2048];
        let mut drain_deadline: Option<Instant> = None;

        loop {
            let n = unsafe {
                srt_ffi::srt_recvmsg(accepted, buf.as_mut_ptr() as *mut c_char, buf.len() as c_int)
            };
            if n > 0 {
                let now_us = t0.elapsed().as_micros() as u64;
                if let Some((fid, fidx, _fcnt, sent_us)) = parse_unit(&buf[..n as usize]) {
                    received.entry(fid).or_default().insert(fidx);
                    if now_us >= sent_us as u64 {
                        latencies_us.push(now_us - sent_us as u64);
                    }
                }
            } else {
                if done_rx.load(Ordering::Relaxed) {
                    let dl = *drain_deadline.get_or_insert_with(|| {
                        Instant::now() + Duration::from_millis(latency_ms + rtt_ms + 300)
                    });
                    if Instant::now() >= dl {
                        break;
                    }
                }
                thread::sleep(Duration::from_micros(200));
            }
        }
        unsafe {
            srt_ffi::srt_close(accepted);
            srt_ffi::srt_close(listen_sock);
        }
        (received, latencies_us)
    });

    // Caller connects through UDP proxy.
    let tx_sock = unsafe { srt_ffi::srt_create_socket() };
    assert_ne!(tx_sock, srt_ffi::SRT_INVALID_SOCK);
    configure_srt_socket(tx_sock, latency_ms as i32);
    let sa_tx = to_sockaddr_in(tx_target);
    assert_eq!(
        unsafe {
            srt_ffi::srt_connect(
                tx_sock,
                &sa_tx as *const libc::sockaddr_in as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as c_int,
            )
        },
        0,
        "{}",
        srt_err("srt_connect")
    );
    srt_set_i32(tx_sock, srt_ffi::SRTO_SNDSYN, 0);

    // Let handshake settle, then enable packet loss on the proxy.
    thread::sleep(Duration::from_millis(rtt_ms.max(50) + 100));
    proxy.enable_impairment();

    let stream_start = Instant::now();
    let mut unit = [0x47u8; PAYLOAD_BYTES];
    for frame in &schedule {
        let frame_due =
            stream_start + Duration::from_micros(frame.frame_id as u64 * FRAME_INTERVAL_US);
        while Instant::now() < frame_due {
            let rem = frame_due.saturating_duration_since(Instant::now());
            if rem > Duration::from_millis(2) {
                thread::sleep(Duration::from_millis(1));
            } else {
                thread::yield_now();
            }
        }
        // Spread fragments across 70% of the frame interval to avoid UDP burst overflow.
        let spacing_us = ((FRAME_INTERVAL_US * 7) / 10) / (frame.frag_count as u64).max(1);
        for fidx in 0..frame.frag_count {
            let pkt_due = frame_due + Duration::from_micros(fidx as u64 * spacing_us);
            while Instant::now() < pkt_due {
                thread::yield_now();
            }
            let sent_us = t0.elapsed().as_micros() as u32;
            stamp_unit(&mut unit, frame.frame_id, fidx, frame.frag_count, sent_us);
            loop {
                let rc = unsafe {
                    srt_ffi::srt_sendmsg2(
                        tx_sock,
                        unit.as_ptr() as *const c_char,
                        PAYLOAD_BYTES as c_int,
                        std::ptr::null_mut(),
                    )
                };
                if rc >= 0 {
                    break;
                }
                thread::sleep(Duration::from_micros(100));
            }
        }
    }

    // Linger so libsrt can finish retransmissions before close.
    thread::sleep(Duration::from_millis(latency_ms + rtt_ms + 300));
    done_tx.store(true, Ordering::Relaxed);
    let (wire_bytes, wire_pkts, dropped_pkts) = proxy.stats();
    let (received, latencies_us) = rx_handle.join().unwrap();
    unsafe {
        srt_ffi::srt_close(tx_sock);
    }
    proxy.stop();

    evaluate(
        &schedule,
        media_bytes,
        wire_bytes,
        wire_pkts,
        dropped_pkts,
        &received,
        latencies_us,
    )
}

// ---------------------------------------------------------------------------
// C librist 0.2.21 FFI
// ---------------------------------------------------------------------------

#[allow(non_snake_case, non_camel_case_types, dead_code)]
mod rist_ffi {
    use std::os::raw::{c_char, c_int, c_void};

    pub const RIST_PROFILE_MAIN: c_int = 1;

    #[repr(C)]
    pub struct rist_ctx {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub struct rist_peer {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub struct rist_peer_config {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub struct rist_logging_settings {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub struct rist_ref {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct rist_data_block {
        pub payload: *const c_void,
        pub payload_len: usize,
        pub ts_ntp: u64,
        pub virt_src_port: u16,
        pub virt_dst_port: u16,
        pub peer: *mut rist_peer,
        pub flow_id: u32,
        pub seq: u64,
        pub flags: u32,
        pub r#ref: *mut rist_ref,
    }

    extern "C" {
        pub fn librist_version() -> *const c_char;
        pub fn rist_sender_create(
            ctx: *mut *mut rist_ctx,
            profile: c_int,
            flow_id: u32,
            logging_settings: *mut rist_logging_settings,
        ) -> c_int;
        pub fn rist_receiver_create(
            ctx: *mut *mut rist_ctx,
            profile: c_int,
            logging_settings: *mut rist_logging_settings,
        ) -> c_int;
        pub fn rist_jitter_max_set(ctx: *mut rist_ctx, t: c_int) -> c_int;
        pub fn rist_receiver_set_output_fifo_size(ctx: *mut rist_ctx, desired_size: u32) -> c_int;
        pub fn rist_parse_address2(
            url: *const c_char,
            peer_config: *mut *mut rist_peer_config,
        ) -> c_int;
        pub fn rist_peer_config_free2(peer_config: *mut *mut rist_peer_config) -> c_int;
        pub fn rist_peer_create(
            ctx: *mut rist_ctx,
            peer: *mut *mut rist_peer,
            config: *const rist_peer_config,
        ) -> c_int;
        pub fn rist_start(ctx: *mut rist_ctx) -> c_int;
        pub fn rist_destroy(ctx: *mut rist_ctx) -> c_int;
        pub fn rist_sender_data_write(ctx: *mut rist_ctx, data_block: *const rist_data_block)
            -> c_int;
        pub fn rist_receiver_data_read2(
            ctx: *mut rist_ctx,
            data_block: *mut *mut rist_data_block,
            timeout: c_int,
        ) -> c_int;
        pub fn rist_receiver_data_block_free2(block: *mut *mut rist_data_block);
    }
}

unsafe fn rist_add_peer(ctx: *mut rist_ffi::rist_ctx, url: &str) {
    let c_url = CString::new(url).unwrap();
    let mut cfg: *mut rist_ffi::rist_peer_config = std::ptr::null_mut();
    let rc = rist_ffi::rist_parse_address2(c_url.as_ptr(), &mut cfg);
    assert_eq!(rc, 0, "rist_parse_address2({url}) failed: {rc}");
    let mut peer: *mut rist_ffi::rist_peer = std::ptr::null_mut();
    let rc = rist_ffi::rist_peer_create(ctx, &mut peer, cfg);
    rist_ffi::rist_peer_config_free2(&mut cfg);
    assert_eq!(rc, 0, "rist_peer_create({url}) failed: {rc}");
}

// ---------------------------------------------------------------------------
// Runner 2: Real C librist (Main profile) over UDP Proxy
// ---------------------------------------------------------------------------

fn run_librist(
    rtt_ms: u64,
    latency_ms: u64,
    loss_pct: f64,
    burst_len: f64,
    rate_mbps: f64,
    secs: u64,
    seed: u64,
) -> BenchResult {
    let (schedule, media_bytes) = build_schedule(rate_mbps, secs);

    let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
    let rx_port = probe.local_addr().unwrap().port();
    drop(probe);
    let rx_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, rx_port);

    let proxy = UdpProxy::start(SocketAddr::V4(rx_addr), rtt_ms, loss_pct, burst_len, seed);
    let tx_port = proxy.tx_entry.port();

    let bw_kbps = ((rate_mbps * 1000.0 * 3.0) as u64).max(100_000);
    let rtt_min = rtt_ms.max(5);
    let rtt_max = rtt_min.max(500);
    let params = format!(
        "buffer-min={latency_ms}&buffer-max={latency_ms}&bandwidth={bw_kbps}&reorder-buffer=15&rtt-min={rtt_min}&rtt-max={rtt_max}"
    );
    let rx_url = format!("rist://@127.0.0.1:{rx_port}?{params}");
    let tx_url = format!("rist://127.0.0.1:{tx_port}?{params}");

    let mut rx_ctx: *mut rist_ffi::rist_ctx = std::ptr::null_mut();
    unsafe {
        assert_eq!(
            rist_ffi::rist_receiver_create(&mut rx_ctx, rist_ffi::RIST_PROFILE_MAIN, std::ptr::null_mut()),
            0
        );
        assert_eq!(rist_ffi::rist_receiver_set_output_fifo_size(rx_ctx, 65536), 0);
        assert_eq!(rist_ffi::rist_jitter_max_set(rx_ctx, 1), 0);
        rist_add_peer(rx_ctx, &rx_url);
        assert_eq!(rist_ffi::rist_start(rx_ctx), 0);
    }

    let mut tx_ctx: *mut rist_ffi::rist_ctx = std::ptr::null_mut();
    unsafe {
        assert_eq!(
            rist_ffi::rist_sender_create(
                &mut tx_ctx,
                rist_ffi::RIST_PROFILE_MAIN,
                0x1122_3344,
                std::ptr::null_mut(),
            ),
            0
        );
        assert_eq!(rist_ffi::rist_jitter_max_set(tx_ctx, 1), 0);
        rist_add_peer(tx_ctx, &tx_url);
        assert_eq!(rist_ffi::rist_start(tx_ctx), 0);
    }

    let done_tx = Arc::new(AtomicBool::new(false));
    let done_rx = done_tx.clone();
    let t0 = Instant::now();
    let rx_ctx_usize = rx_ctx as usize;

    let rx_handle = thread::spawn(move || {
        let rx_ctx = rx_ctx_usize as *mut rist_ffi::rist_ctx;
        let mut received: HashMap<u32, HashSet<u16>> = HashMap::new();
        let mut latencies_us: Vec<u64> = Vec::with_capacity(120_000);
        let mut drain_deadline: Option<Instant> = None;

        loop {
            let mut blk: *mut rist_ffi::rist_data_block = std::ptr::null_mut();
            let rc = unsafe { rist_ffi::rist_receiver_data_read2(rx_ctx, &mut blk, 5) };
            if rc > 0 && !blk.is_null() {
                let now_us = t0.elapsed().as_micros() as u64;
                unsafe {
                    let slice = std::slice::from_raw_parts(
                        (*blk).payload as *const u8,
                        (*blk).payload_len,
                    );
                    if let Some((fid, fidx, _fcnt, sent_us)) = parse_unit(slice) {
                        received.entry(fid).or_default().insert(fidx);
                        if now_us >= sent_us as u64 {
                            latencies_us.push(now_us - sent_us as u64);
                        }
                    }
                    rist_ffi::rist_receiver_data_block_free2(&mut blk);
                }
            } else if done_rx.load(Ordering::Relaxed) {
                let dl = *drain_deadline.get_or_insert_with(|| {
                    Instant::now() + Duration::from_millis(latency_ms + rtt_ms + 400)
                });
                if Instant::now() >= dl {
                    break;
                }
            }
        }
        unsafe {
            rist_ffi::rist_destroy(rx_ctx);
        }
        (received, latencies_us)
    });

    // Wait for librist RTCP handshake before turning on impairment.
    thread::sleep(Duration::from_millis(rtt_ms.max(100) + 400));
    proxy.enable_impairment();

    let stream_start = Instant::now();
    let mut unit = [0x47u8; PAYLOAD_BYTES];
    for frame in &schedule {
        let frame_due =
            stream_start + Duration::from_micros(frame.frame_id as u64 * FRAME_INTERVAL_US);
        while Instant::now() < frame_due {
            let rem = frame_due.saturating_duration_since(Instant::now());
            if rem > Duration::from_millis(2) {
                thread::sleep(Duration::from_millis(1));
            } else {
                thread::yield_now();
            }
        }
        let spacing_us = ((FRAME_INTERVAL_US * 7) / 10) / (frame.frag_count as u64).max(1);
        for fidx in 0..frame.frag_count {
            let pkt_due = frame_due + Duration::from_micros(fidx as u64 * spacing_us);
            while Instant::now() < pkt_due {
                thread::yield_now();
            }
            let sent_us = t0.elapsed().as_micros() as u32;
            stamp_unit(&mut unit, frame.frame_id, fidx, frame.frag_count, sent_us);
            let blk = rist_ffi::rist_data_block {
                payload: unit.as_ptr() as *const c_void,
                payload_len: PAYLOAD_BYTES,
                ts_ntp: 0,
                virt_src_port: 0,
                virt_dst_port: 0,
                peer: std::ptr::null_mut(),
                flow_id: 0,
                seq: 0,
                flags: 0,
                r#ref: std::ptr::null_mut(),
            };
            for _ in 0..200 {
                let rc = unsafe { rist_ffi::rist_sender_data_write(tx_ctx, &blk) };
                if rc >= 0 {
                    break;
                }
                thread::sleep(Duration::from_micros(100));
            }
        }
    }

    thread::sleep(Duration::from_millis(latency_ms + rtt_ms + 400));
    done_tx.store(true, Ordering::Relaxed);
    let (wire_bytes, wire_pkts, dropped_pkts) = proxy.stats();
    let (received, latencies_us) = rx_handle.join().unwrap();
    unsafe {
        rist_ffi::rist_destroy(tx_ctx);
    }
    proxy.stop();

    evaluate(
        &schedule,
        media_bytes,
        wire_bytes,
        wire_pkts,
        dropped_pkts,
        &received,
        latencies_us,
    )
}

// ---------------------------------------------------------------------------
// Runner 3: Real wavey-rt (Engine over real UDP Proxy)
// ---------------------------------------------------------------------------

fn run_wavey_rt(
    rtt_ms: u64,
    latency_ms: u64,
    loss_pct: f64,
    burst_len: f64,
    rate_mbps: f64,
    secs: u64,
    seed: u64,
) -> BenchResult {
    let (schedule, media_bytes) = build_schedule(rate_mbps, secs);

    let mut rx_poll = Poll::new().unwrap();
    let mut rx_eng = Engine::bind(
        rx_poll.registry(),
        Token(1),
        "127.0.0.1:0".parse().unwrap(),
        false,
    )
    .unwrap();
    let rx_addr = rx_eng.local_addr();

    let proxy = UdpProxy::start(rx_addr, rtt_ms, loss_pct, burst_len, seed);
    let tx_target = proxy.tx_entry;
    let rx_from_proxy = proxy.rx_entry;

    let mut tx_poll = Poll::new().unwrap();
    let mut tx_eng = Engine::bind(
        tx_poll.registry(),
        Token(2),
        "127.0.0.1:0".parse().unwrap(),
        false,
    )
    .unwrap();

    let max_bps = (rate_mbps * 1_000_000.0 * 4.0) as u64;
    let rx_id = rx_eng.add_session(
        rx_from_proxy,
        SessionConfig {
            peer_conn_id: 100,
            latency_us: latency_ms * 1000,
            fec_mode: FecMode::Adaptive,
            max_bw_bps: max_bps,
            ..SessionConfig::default()
        },
        Some(200),
    );
    let tx_id = tx_eng.add_session(
        tx_target,
        SessionConfig {
            peer_conn_id: rx_id,
            latency_us: latency_ms * 1000,
            fec_mode: FecMode::Adaptive,
            max_bw_bps: max_bps,
            ..SessionConfig::default()
        },
        Some(100),
    );

    let done_tx = Arc::new(AtomicBool::new(false));
    let done_rx = done_tx.clone();
    let t0 = Instant::now();

    let rx_handle = thread::spawn(move || {
        let mut events = Events::with_capacity(64);
        let mut received: HashMap<u32, HashSet<u16>> = HashMap::new();
        let mut latencies_us: Vec<u64> = Vec::with_capacity(120_000);
        let mut drain_deadline: Option<Instant> = None;

        loop {
            let now = Instant::now();
            let _ = rx_eng.service(now);
            let now_us = t0.elapsed().as_micros() as u64;
            while let Some(()) = rx_eng.recv_packet_with(now, rx_id, |_meta, data| {
                if let Some((fid, fidx, _fcnt, sent_us)) = parse_unit(data) {
                    received.entry(fid).or_default().insert(fidx);
                    if now_us >= sent_us as u64 {
                        latencies_us.push(now_us - sent_us as u64);
                    }
                }
            }) {}

            if done_rx.load(Ordering::Relaxed) {
                let dl = *drain_deadline.get_or_insert_with(|| {
                    Instant::now() + Duration::from_millis(latency_ms + rtt_ms + 300)
                });
                if Instant::now() >= dl {
                    break;
                }
            }
            let _ = rx_poll.poll(&mut events, Some(Duration::from_micros(250)));
        }
        (received, latencies_us)
    });

    // Warmup RTT exchange before turning on loss.
    let warm_end = Instant::now() + Duration::from_millis(rtt_ms.max(50) + 100);
    let mut tx_events = Events::with_capacity(64);
    while Instant::now() < warm_end {
        let _ = tx_eng.service(Instant::now());
        let _ = tx_poll.poll(&mut tx_events, Some(Duration::from_millis(2)));
    }
    proxy.enable_impairment();

    let stream_start = Instant::now();
    let mut unit = [0x47u8; PAYLOAD_BYTES];
    for frame in &schedule {
        let frame_due =
            stream_start + Duration::from_micros(frame.frame_id as u64 * FRAME_INTERVAL_US);
        while Instant::now() < frame_due {
            let _ = tx_eng.service(Instant::now());
            let rem = frame_due.saturating_duration_since(Instant::now());
            if rem > Duration::from_millis(2) {
                let _ = tx_poll.poll(&mut tx_events, Some(Duration::from_millis(1)));
            } else {
                thread::yield_now();
            }
        }
        let prio = if frame.is_idr {
            Priority::Idr
        } else {
            Priority::Ref
        };
        let spacing_us = ((FRAME_INTERVAL_US * 7) / 10) / (frame.frag_count as u64).max(1);
        for fidx in 0..frame.frag_count {
            let pkt_due = frame_due + Duration::from_micros(fidx as u64 * spacing_us);
            while Instant::now() < pkt_due {
                let _ = tx_eng.service(Instant::now());
                thread::yield_now();
            }
            let sent_us = t0.elapsed().as_micros() as u32;
            stamp_unit(&mut unit, frame.frame_id, fidx, frame.frag_count, sent_us);
            let _ = tx_eng.send_unit(
                Instant::now(),
                tx_id,
                frame.frame_id,
                fidx,
                frame.frag_count,
                prio,
                &unit,
            );
            let _ = tx_eng.service(Instant::now());
        }
    }

    let linger_end = Instant::now() + Duration::from_millis(latency_ms + rtt_ms + 300);
    while Instant::now() < linger_end {
        let _ = tx_eng.service(Instant::now());
        let _ = tx_poll.poll(&mut tx_events, Some(Duration::from_millis(1)));
    }
    done_tx.store(true, Ordering::Relaxed);
    let (wire_bytes, wire_pkts, dropped_pkts) = proxy.stats();
    let (received, latencies_us) = rx_handle.join().unwrap();
    proxy.stop();

    evaluate(
        &schedule,
        media_bytes,
        wire_bytes,
        wire_pkts,
        dropped_pkts,
        &received,
        latencies_us,
    )
}

fn main() {
    unsafe {
        assert_eq!(srt_ffi::srt_startup(), 0, "srt_startup failed");
    }
    let ver = unsafe { srt_ffi::srt_getversion() };
    let major = (ver >> 16) & 0xff;
    let minor = (ver >> 8) & 0xff;
    let patch = ver & 0xff;

    let rist_ver = unsafe {
        CStr::from_ptr(rist_ffi::librist_version())
            .to_str()
            .unwrap_or("unknown")
    };

    let secs: u64 = std::env::var("BENCH_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let rate_mbps: f64 = std::env::var("BENCH_MBPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(80.0);

    println!(
        "=== Real-UDP 3-Way Head-to-Head: libsrt {major}.{minor}.{patch} vs librist {rist_ver} vs wavey-rt ({rate_mbps:.0} Mbit/s 4K 24fps, {secs}s) ==="
    );
    println!(
        "{:<26} | {:>10} {:>6} {:>6} | {:>10} {:>6} {:>6} | {:>10} {:>6} {:>6}",
        "Cell",
        "libsrt bad",
        "ovh%",
        "p99ms",
        "librist bad",
        "ovh%",
        "p99ms",
        "wavey bad",
        "ovh%",
        "p99ms"
    );
    println!("{}", "-".repeat(114));

    // Set C tight-latency cells
    let cells: [(&str, u64, u64, f64, f64, u64); 6] = [
        ("RTT 30, 1%, 1.5x (45ms)", 30, 45, 1.0, 1.0, 0xC1),
        ("RTT 30, 5%, 1.5x (45ms)", 30, 45, 5.0, 1.0, 0xC2),
        ("RTT 30, 5%, 2.5x (75ms)", 30, 75, 5.0, 1.0, 0xC3),
        ("RTT 250, 1%, 1.5x (375ms)", 250, 375, 1.0, 1.0, 0xC4),
        ("RTT 250, 5%, 1.5x (375ms)", 250, 375, 5.0, 1.0, 0xC5),
        ("RTT 250, 5%, 2.5x (625ms)", 250, 625, 5.0, 1.0, 0xC6),
    ];

    let mut total_srt_bad = 0u64;
    let mut total_rist_bad = 0u64;
    let mut total_wavey_bad = 0u64;
    let mut total_eval = 0u64;

    for (label, rtt, lat, loss, burst, seed) in cells {
        let srt = run_libsrt(rtt, lat, loss, burst, rate_mbps, secs, seed);
        let rist = run_librist(rtt, lat, loss, burst, rate_mbps, secs, seed);
        let wavey = run_wavey_rt(rtt, lat, loss, burst, rate_mbps, secs, seed);
        total_srt_bad += srt.frames_bad;
        total_rist_bad += rist.frames_bad;
        total_wavey_bad += wavey.frames_bad;
        total_eval += srt.frames_evaluated;
        println!(
            "{:<26} | {:>4}/{:<5} {:>5.1}% {:>6.1} | {:>4}/{:<5} {:>5.1}% {:>6.1} | {:>4}/{:<5} {:>5.1}% {:>6.1}",
            label,
            srt.frames_bad,
            srt.frames_evaluated,
            srt.overhead_pct,
            srt.p99_ms,
            rist.frames_bad,
            rist.frames_evaluated,
            rist.overhead_pct,
            rist.p99_ms,
            wavey.frames_bad,
            wavey.frames_evaluated,
            wavey.overhead_pct,
            wavey.p99_ms,
        );
    }

    println!("{}", "-".repeat(114));
    println!(
        "{:<26} | {:>4}/{:<5} {:>13} | {:>4}/{:<5} {:>13} | {:>4}/{:<5}",
        "TOTAL Set C",
        total_srt_bad,
        total_eval,
        "",
        total_rist_bad,
        total_eval,
        "",
        total_wavey_bad,
        total_eval
    );

    unsafe {
        srt_ffi::srt_cleanup();
    }
}
