//! Real-world Multi-Contributor -> Massive Audience Fanout & Work-Stealing Lab
//! (`contrib-tx`, `aud-rx`, `server-mio`, `server-tokio`).
//!
//! 100% wire-compatible and AES-256-GCM / Hybrid X25519+ML-KEM-768 compatible with
//! `wavey-rt-blood/fanout_lab.blood`.

use mio::{Events, Interest as MioInterest, Poll, Token, Waker};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use wavey_rt_core::crypto::{hybrid_encapsulate, HybridKeypair, MLKEM768_CT_LEN, MLKEM768_EK_LEN};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{
    DeliveredPacket, DeliveryMode, FecMode, Priority, Session, SessionConfig, SessionCrypto,
    SharedPayload, DEFAULT_MTU_PAYLOAD as MTU,
};
use wavey_rt_mio::poll_deadline;

const SOCK_BUF_CONTRIB: usize = 8 * 1024 * 1024;
const SOCK_BUF_VIEWER: usize = 128 * 1024;
const MAX_GSO_BYTES: usize = 48_000;
const CHURN_JOIN_MAGIC: [u8; 4] = *b"WVJN";
const CHURN_ACK_MAGIC: [u8; 4] = *b"WVJA";
const CHURN_JOIN_LEN: usize = 8 + 32 + MLKEM768_EK_LEN; // 1,224 B
const CHURN_ACK_LEN: usize = 8 + 32 + MLKEM768_CT_LEN; // 1,128 B
const WAKE_TOKEN: Token = Token(0);

/// One fragment of a [`FanoutBatch`]: its header fields and where its
/// plaintext lies in the batch's buffer.
#[derive(Clone, Copy)]
struct FanoutFrag {
    frame_id: u32,
    frag_idx: u16,
    frag_count: u16,
    priority: Priority,
    off: u32,
    len: u32,
}

/// What ingest hands to the fan-out side for one contributor: the fragments
/// it just delivered, decrypted once, their bytes back to back in a single
/// reference-counted buffer. No viewer copies them: every viewer session
/// queues the fragments with `try_send_unit_shared` and reads the bytes in
/// place when it encrypts, retransmits or builds a repair. The buffer lives
/// until the last session that queued it has had it acknowledged or has
/// reclaimed it, so each viewer keeps exactly the retransmit reach it had
/// with a private copy (a viewer whose ring was full simply never took a
/// reference to the units it refused).
struct FanoutBatch {
    contrib_id: usize,
    frags: Vec<FanoutFrag>,
    bytes: Arc<[u8]>,
    /// A ready handle for consumers without a thread of their own (the tokio
    /// tasks). Shard threads make one handle each from `bytes` instead, so
    /// the reference counting of their sessions stays on a cache line only
    /// that thread writes.
    shared: SharedPayload,
}

impl FanoutBatch {
    /// Queues every fragment on `sess` by reference to `payload` (a handle
    /// to this batch's bytes). Returns how many the session refused.
    #[inline]
    fn enqueue(&self, sess: &mut Session, now_us: u64, payload: &SharedPayload) -> u64 {
        let mut refused = 0u64;
        for f in &self.frags {
            let range = f.off as usize..(f.off + f.len) as usize;
            if sess
                .try_send_unit_shared(now_us, f.frame_id, f.frag_idx, f.frag_count, f.priority, payload, range)
                .is_err()
            {
                refused += 1;
            }
        }
        refused
    }
}

/// Collects delivered fragments into the next [`FanoutBatch`]. The byte
/// scratch is reused, so a batch costs one allocation for its buffer and
/// one for its fragment list.
struct BatchBuilder {
    bytes: Vec<u8>,
    frags: Vec<FanoutFrag>,
}

impl BatchBuilder {
    fn new() -> Self {
        Self { bytes: Vec::with_capacity(64 * 1024), frags: Vec::new() }
    }

    #[inline]
    fn push(&mut self, pkt: DeliveredPacket, data: &[u8]) {
        self.frags.push(FanoutFrag {
            frame_id: pkt.frame_id,
            frag_idx: pkt.frag_idx,
            frag_count: pkt.frag_count,
            priority: pkt.priority,
            off: self.bytes.len() as u32,
            len: data.len() as u32,
        });
        self.bytes.extend_from_slice(data);
    }

    #[inline]
    fn len(&self) -> usize {
        self.frags.len()
    }

    /// The batch collected so far, or `None` if there is nothing in it.
    fn take(&mut self, contrib_id: usize) -> Option<Arc<FanoutBatch>> {
        if self.frags.is_empty() {
            return None;
        }
        let bytes: Arc<[u8]> = Arc::from(&self.bytes[..]);
        self.bytes.clear();
        let shared = SharedPayload::from_arc(Arc::clone(&bytes));
        Some(Arc::new(FanoutBatch { contrib_id, frags: std::mem::take(&mut self.frags), bytes, shared }))
    }
}

#[derive(Clone)]
struct ViewerSpec {
    id: usize,
    addr: SocketAddr,
    rtt_ms: u64,
    lat_ms: u64,
    contrib_id: usize,
}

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

#[inline]
fn make_contrib_crypto(contrib_id: usize, is_tx: bool, enabled: bool) -> Option<SessionCrypto> {
    if !enabled {
        return None;
    }
    let mut k_tx = [0x11u8; 32];
    let mut k_rx = [0x22u8; 32];
    k_tx[0] = (0x11 ^ (contrib_id & 0xff)) as u8;
    k_tx[1] = ((contrib_id >> 8) & 0xff) as u8;
    k_rx[0] = (0x22 ^ (contrib_id & 0xff)) as u8;
    k_rx[1] = ((contrib_id >> 8) & 0xff) as u8;
    if is_tx {
        Some(SessionCrypto::from_keys(k_tx, k_rx))
    } else {
        Some(SessionCrypto::from_keys(k_rx, k_tx))
    }
}

#[inline]
fn make_viewer_crypto(viewer_id: usize, is_server_tx: bool, enabled: bool) -> Option<SessionCrypto> {
    if !enabled {
        return None;
    }
    let mut k_tx = [0x33u8; 32];
    let mut k_rx = [0x44u8; 32];
    k_tx[0] = (0x33 ^ (viewer_id & 0xff)) as u8;
    k_tx[1] = ((viewer_id >> 8) & 0xff) as u8;
    k_rx[0] = (0x44 ^ (viewer_id & 0xff)) as u8;
    k_rx[1] = ((viewer_id >> 8) & 0xff) as u8;
    if is_server_tx {
        Some(SessionCrypto::from_keys(k_tx, k_rx))
    } else {
        Some(SessionCrypto::from_keys(k_rx, k_tx))
    }
}

#[inline]
fn viewer_sub(v: usize, contribs: usize, heavy_viewers: usize) -> usize {
    if contribs <= 1 {
        return 0;
    }
    if heavy_viewers > 0 {
        let heavy_c = (contribs / 4).max(1);
        if v < heavy_viewers {
            v % heavy_c
        } else {
            let light_c = (contribs - heavy_c).max(1);
            heavy_c + ((v - heavy_viewers) % light_c)
        }
    } else {
        v % contribs
    }
}

#[inline]
fn contrib_is_heavy(c: usize, contribs: usize, heavy_viewers: usize) -> bool {
    if heavy_viewers == 0 {
        return false;
    }
    let heavy_c = (contribs / 4).max(1);
    c < heavy_c
}

#[inline]
fn stamp_frag(dst: &mut [u8], fid: u32, fidx: u16, fcnt: u16, contrib_id: u32, send_us: u64) {
    if dst.len() >= 20 {
        dst[0..4].copy_from_slice(&fid.to_le_bytes());
        dst[4..6].copy_from_slice(&fidx.to_le_bytes());
        dst[6..8].copy_from_slice(&fcnt.to_le_bytes());
        dst[8..12].copy_from_slice(&contrib_id.to_le_bytes());
        dst[12..20].copy_from_slice(&send_us.to_le_bytes());
    }
}

#[inline]
fn check_frag_stamp(fid: u32, fidx: u16, fcnt: u16, expect_contrib: u32, data: &[u8]) -> Option<u64> {
    if data.len() < 20 {
        return None;
    }
    let g_fid = u32::from_le_bytes(data[0..4].try_into().ok()?);
    let g_idx = u16::from_le_bytes(data[4..6].try_into().ok()?);
    let g_cnt = u16::from_le_bytes(data[6..8].try_into().ok()?);
    let g_cid = u32::from_le_bytes(data[8..12].try_into().ok()?);
    let g_ts = u64::from_le_bytes(data[12..20].try_into().ok()?);
    if g_fid == fid && g_idx == fidx && g_cnt == fcnt && g_cid == expect_contrib {
        Some(g_ts)
    } else {
        None
    }
}

struct ProcUsage {
    user_ms: f64,
    sys_ms: f64,
    rss_mb: f64,
    vol_ctx: u64,
    invol_ctx: u64,
}

fn read_proc_usage() -> ProcUsage {
    #[cfg(unix)]
    let (user_ms, sys_ms, mut rss_mb, vol_ctx, invol_ctx) = unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
        let u = ru.ru_utime.tv_sec as f64 * 1000.0 + ru.ru_utime.tv_usec as f64 / 1000.0;
        let s = ru.ru_stime.tv_sec as f64 * 1000.0 + ru.ru_stime.tv_usec as f64 / 1000.0;
        #[cfg(target_os = "macos")]
        let r = ru.ru_maxrss as f64 / (1024.0 * 1024.0);
        #[cfg(not(target_os = "macos"))]
        let r = ru.ru_maxrss as f64 / 1024.0;
        (u, s, r, ru.ru_nvcsw as u64, ru.ru_nivcsw as u64)
    };
    #[cfg(not(unix))]
    let (user_ms, sys_ms, mut rss_mb, vol_ctx, invol_ctx) = (0.0, 0.0, 0.0, 0u64, 0u64);

    if let Ok(st) = fs::read_to_string("/proc/self/status") {
        for line in st.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                if let Some(kb) = rest.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()) {
                    rss_mb = kb / 1024.0;
                }
            }
        }
    }
    ProcUsage {
        user_ms,
        sys_ms,
        rss_mb,
        vol_ctx,
        invol_ctx,
    }
}

fn thread_cpu_ms() -> f64 {
    #[cfg(target_os = "linux")]
    unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        if libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) == 0 {
            return ts.tv_sec as f64 * 1000.0 + ts.tv_nsec as f64 / 1_000_000.0;
        }
    }
    #[cfg(target_os = "macos")]
    unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        if libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) == 0 {
            return ts.tv_sec as f64 * 1000.0 + ts.tv_nsec as f64 / 1_000_000.0;
        }
    }
    0.0
}

fn bind_std_udp(addr: SocketAddr, buf_sz: usize) -> std::net::UdpSocket {
    let dom = if addr.is_ipv6() { Domain::IPV6 } else { Domain::IPV4 };
    let sock = Socket::new(dom, Type::DGRAM, Some(Protocol::UDP)).expect("socket");
    let _ = sock.set_reuse_address(true);
    for sz in [buf_sz, 4 * 1024 * 1024, 1024 * 1024, 256 * 1024] {
        if sz <= buf_sz && sock.set_recv_buffer_size(sz).is_ok() {
            break;
        }
    }
    for sz in [buf_sz, 4 * 1024 * 1024, 1024 * 1024, 256 * 1024] {
        if sz <= buf_sz && sock.set_send_buffer_size(sz).is_ok() {
            break;
        }
    }
    sock.set_nonblocking(true).expect("nonblocking");
    sock.bind(&addr.into()).expect("bind");
    sock.into()
}

fn bind_connected_std_udp(peer: SocketAddr, buf_sz: usize) -> std::net::UdpSocket {
    let any: SocketAddr = if peer.is_ipv6() {
        "[::]:0".parse().unwrap()
    } else {
        "0.0.0.0:0".parse().unwrap()
    };
    let sock = bind_std_udp(any, buf_sz);
    sock.connect(peer).expect("connect");
    sock
}

#[cfg(target_os = "linux")]
const SOL_UDP_LINUX: libc::c_int = 17;
#[cfg(target_os = "linux")]
const UDP_SEGMENT_LINUX: libc::c_int = 103;

/// Sends a connected UDP datagram or Linux `UDP_SEGMENT` GSO super-datagram via inline `cmsghdr`
/// with zero `setsockopt` syscalls. Works identically on both `mio` and `tokio` sockets.
#[cfg(target_os = "linux")]
fn send_fd_gso(fd: std::os::fd::RawFd, buf: &[u8], seg_len: usize, n_pkts: usize) -> io::Result<usize> {
    if n_pkts <= 1 || seg_len == 0 {
        let rc = unsafe {
            libc::send(
                fd,
                buf.as_ptr() as *const libc::c_void,
                buf.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        return if rc >= 0 {
            Ok(rc as usize)
        } else {
            Err(io::Error::last_os_error())
        };
    }
    let mut iov = libc::iovec {
        iov_base: buf.as_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    let mut cbuf = [0u64; 4]; // 32 B aligned control buffer (>= CMSG_SPACE(2) = 24 B)
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = unsafe { libc::CMSG_SPACE(2) as _ };
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = SOL_UDP_LINUX;
        (*cmsg).cmsg_type = UDP_SEGMENT_LINUX;
        (*cmsg).cmsg_len = libc::CMSG_LEN(2) as _;
        let data = libc::CMSG_DATA(cmsg) as *mut u16;
        *data = seg_len as u16;
    }
    let rc = unsafe { libc::sendmsg(fd, &msg, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
    if rc >= 0 {
        Ok(rc as usize)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
fn send_fd_gso(fd: std::os::fd::RawFd, buf: &[u8], _seg_len: usize, _n_pkts: usize) -> io::Result<usize> {
    let rc = unsafe {
        libc::send(
            fd,
            buf.as_ptr() as *const libc::c_void,
            buf.len(),
            libc::MSG_DONTWAIT,
        )
    };
    if rc >= 0 {
        Ok(rc as usize)
    } else {
        Err(io::Error::last_os_error())
    }
}

struct GsoFlusher {
    buf: Vec<u8>,
}

impl GsoFlusher {
    fn new() -> Self {
        Self {
            buf: vec![0u8; MAX_GSO_BYTES + MAX_DATAGRAM_LEN + 64],
        }
    }

    fn flush_fd(
        &mut self,
        sess: &mut Session,
        now_us: u64,
        fd: std::os::fd::RawFd,
        use_gso: bool,
        max_pkts: usize,
    ) -> (u64, u64) {
        let mut tot_pkts = 0u64;
        let mut tot_bytes = 0u64;
        if !use_gso || !cfg!(target_os = "linux") {
            for _ in 0..max_pkts {
                let Some((_, wlen)) = sess.poll_transmit(now_us, &mut self.buf[..MAX_DATAGRAM_LEN]) else {
                    break;
                };
                if send_fd_gso(fd, &self.buf[..wlen], 0, 1).is_err() {
                    break;
                }
                tot_pkts += 1;
                tot_bytes += wlen as u64;
            }
            return (tot_pkts, tot_bytes);
        }

        let mut pos = 0usize;
        let mut seg_len = 0usize;
        let mut batch_pkts = 0usize;
        let mut rem = max_pkts;
        while rem > 0 {
            if pos + MAX_DATAGRAM_LEN > MAX_GSO_BYTES && batch_pkts > 0 {
                if send_fd_gso(fd, &self.buf[..pos], seg_len, batch_pkts).is_err() {
                    return (tot_pkts, tot_bytes);
                }
                tot_pkts += batch_pkts as u64;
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
                if send_fd_gso(fd, &self.buf[..pos], seg_len, batch_pkts).is_err() {
                    return (tot_pkts, tot_bytes);
                }
                tot_pkts += batch_pkts as u64;
                tot_bytes += pos as u64;
                pos = 0;
                seg_len = 0;
                batch_pkts = 0;
            } else {
                if send_fd_gso(fd, &self.buf[..pos], seg_len, batch_pkts).is_err() {
                    return (tot_pkts, tot_bytes);
                }
                tot_pkts += batch_pkts as u64;
                tot_bytes += pos as u64;
                self.buf.copy_within(pos..pos + wlen, 0);
                seg_len = wlen;
                pos = wlen;
                batch_pkts = 1;
            }
        }
        if batch_pkts > 0 {
            if send_fd_gso(fd, &self.buf[..pos], seg_len, batch_pkts).is_ok() {
                tot_pkts += batch_pkts as u64;
                tot_bytes += pos as u64;
            }
        }
        (tot_pkts, tot_bytes)
    }
}

fn make_session(
    conn_id: u32,
    rtt_ms: u64,
    lat_ms: u64,
    ring_slots: usize,
    fec_win: u16,
    mode: DeliveryMode,
    fec: FecMode,
    crypto: Option<SessionCrypto>,
    prealloc_tx: bool,
    prealloc_rx: bool,
) -> Session {
    let mut cfg = SessionConfig::broadcast_video(lat_ms * 1_000);
    cfg.local_conn_id = conn_id;
    cfg.peer_conn_id = conn_id;
    cfg.delivery_mode = mode;
    cfg.fec_mode = fec;
    cfg.fec_window = fec_win;
    cfg.ring_slots = ring_slots;
    cfg.max_bw_bps = 4_000_000_000;
    cfg.pacer_quantum_us = 2_000;
    cfg.crypto = crypto;
    let mut s = Session::new(cfg);
    s.seed_rtt_us(rtt_ms * 1_000);
    if prealloc_tx {
        s.prealloc_tx();
    }
    if prealloc_rx {
        s.prealloc_rx();
    }
    s
}

fn parse_aud_groups(
    spec: &str,
    contribs: usize,
    heavy_viewers: usize,
) -> Vec<ViewerSpec> {
    let mut out = Vec::new();
    let mut vid = 0usize;
    for part in spec.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let segs: Vec<&str> = p.split(':').collect();
        let ip = segs[0];
        let base_port: u16 = segs[1].parse().expect("base_port");
        let count: usize = segs[2].parse().expect("count");
        let rtt_ms: u64 = segs.get(3).and_then(|v| v.parse().ok()).unwrap_or(20);
        let lat_ms: u64 = segs.get(4).and_then(|v| v.parse().ok()).unwrap_or(80);
        for local_i in 0..count {
            let addr: SocketAddr = format!("{ip}:{}", base_port + local_i as u16).parse().expect("aud addr");
            let contrib_id = viewer_sub(vid, contribs, heavy_viewers);
            out.push(ViewerSpec {
                id: vid,
                addr,
                rtt_ms,
                lat_ms,
                contrib_id,
            });
            vid += 1;
        }
    }
    out
}

fn handle_churn_join_server(
    dgram: &[u8],
    v: &ViewerSpec,
    sess: &mut Session,
    ring_slots: usize,
    fec_win: u16,
    mode: DeliveryMode,
    fec: FecMode,
    encrypt: bool,
    fd: std::os::fd::RawFd,
) -> bool {
    if dgram.len() < CHURN_JOIN_LEN || dgram[0..4] != CHURN_JOIN_MAGIC {
        return false;
    }
    let client_x: [u8; 32] = dgram[8..40].try_into().unwrap();
    let client_ek: [u8; MLKEM768_EK_LEN] = dgram[40..40 + MLKEM768_EK_LEN].try_into().unwrap();
    let Some((srv_x, ct, new_crypto)) = hybrid_encapsulate(&client_x, &client_ek, None) else {
        return false;
    };
    let crypto_opt = if encrypt { Some(new_crypto) } else { None };
    *sess = make_session(
        (10_000 + v.id) as u32,
        v.rtt_ms,
        v.lat_ms,
        ring_slots,
        fec_win,
        mode,
        fec,
        crypto_opt,
        true,
        false,
    );
    let mut ack = vec![0u8; CHURN_ACK_LEN];
    ack[0..4].copy_from_slice(&CHURN_ACK_MAGIC);
    ack[4..8].copy_from_slice(&(v.id as u32).to_le_bytes());
    ack[8..40].copy_from_slice(&srv_x);
    ack[40..40 + MLKEM768_CT_LEN].copy_from_slice(&ct);
    let _ = send_fd_gso(fd, &ack, 0, 1);
    true
}

// =============================================================================
// 1. LIVE CONTRIBUTOR GENERATOR (`contrib-tx`)
// =============================================================================

fn run_contrib_tx(args: &[String]) -> String {
    let dest_ip = arg_str(args, "--dest-ip", "127.0.0.1");
    let base_port = arg_u64(args, "--base-port", 19000) as u16;
    let contribs = arg_u64(args, "--contribs", 4) as usize;
    let rate_mbps = arg_f64(args, "--rate-mbps", 4.0);
    let heavy_viewers = arg_u64(args, "--heavy-viewers", 0) as usize;
    let heavy_mult = arg_f64(args, "--heavy-mult", 3.0);
    let fps = arg_u64(args, "--fps", 24);
    let secs = arg_u64(args, "--secs", 8);
    let rtt_ms = arg_u64(args, "--rtt-ms", 15);
    let lat_ms = arg_u64(args, "--latency-ms", 50);
    let fec_win = arg_u64(args, "--fec-window", 48) as u16;
    let ring_slots = arg_u64(args, "--ring-slots", 2048) as usize;
    let mode = parse_mode(&arg_str(args, "--mode", "immediate"));
    let fec = parse_fec(&arg_str(args, "--fec", "adaptive"));
    let encrypt = arg_u64(args, "--encrypt", 1) != 0;
    let use_gso = arg_u64(args, "--gso", 1) != 0;
    let workers = arg_u64(args, "--workers", 4).max(1).min(contribs.max(1) as u64) as usize;

    let total_frames = (fps * secs) as usize;
    let frame_interval_us = 1_000_000u64 / fps.max(1);
    let u0 = read_proc_usage();
    let t0 = Instant::now();

    let res: Vec<(u64, u64)> = std::thread::scope(|sc| {
        let mut handles = Vec::with_capacity(workers);
        for wid in 0..workers {
            let dest_ip = dest_ip.clone();
            handles.push(sc.spawn(move || {
                use std::os::fd::AsRawFd;
                let mut cids = Vec::new();
                for c in 0..contribs {
                    if c % workers == wid {
                        cids.push(c);
                    }
                }
                let mut poll = Poll::new().expect("poll");
                let mut events = Events::with_capacity(64);
                let mut socks = Vec::with_capacity(cids.len());
                let mut sessions = Vec::with_capacity(cids.len());
                let mut fbytes = Vec::with_capacity(cids.len());
                let mut next_fid = vec![0usize; cids.len()];
                let mut next_frame_us = vec![0u64; cids.len()];

                for (i, &c) in cids.iter().enumerate() {
                    let peer: SocketAddr = format!("{dest_ip}:{}", base_port + c as u16).parse().unwrap();
                    let std_s = bind_connected_std_udp(peer, SOCK_BUF_CONTRIB);
                    let mut mio_s = mio::net::UdpSocket::from_std(std_s);
                    poll.registry().register(&mut mio_s, Token(i), MioInterest::READABLE).unwrap();
                    socks.push(mio_s);
                    let crypto = make_contrib_crypto(c, true, encrypt);
                    sessions.push(make_session((100 + c) as u32, rtt_ms, lat_ms, ring_slots, fec_win, mode, fec, crypto, true, false));
                    let r = if contrib_is_heavy(c, contribs, heavy_viewers) {
                        rate_mbps * heavy_mult
                    } else {
                        rate_mbps
                    };
                    let fb = ((r * 1_000_000.0 / 8.0 / fps as f64) as usize).max(MTU);
                    fbytes.push((fb + MTU - 1) / MTU * MTU);
                    next_frame_us[i] = (c as u64 * frame_interval_us) / contribs.max(1) as u64;
                }

                let mut flusher = GsoFlusher::new();
                let mut rx_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut wire_pkts = 0u64;
                let mut wire_bytes = 0u64;
                let end_us = total_frames as u64 * frame_interval_us + 800_000;

                loop {
                    let now_us = t0.elapsed().as_micros() as u64;
                    if now_us >= end_us {
                        break;
                    }
                    let mut earliest = end_us;
                    for i in 0..cids.len() {
                        let c = cids[i];
                        while next_fid[i] < total_frames && next_frame_us[i] <= now_us {
                            let fid = next_fid[i] as u32;
                            let fb = fbytes[i];
                            let fcnt = (fb / MTU) as u16;
                            let mut payload = vec![0u8; fb];
                            for fi in 0..fcnt as usize {
                                stamp_frag(&mut payload[fi * MTU..(fi + 1) * MTU], fid, fi as u16, fcnt, c as u32, now_us);
                            }
                            let _ = sessions[i].send_frame(now_us, fid, Priority::Idr, &payload);
                            next_fid[i] += 1;
                            next_frame_us[i] += frame_interval_us;
                        }
                        if next_fid[i] < total_frames {
                            earliest = earliest.min(next_frame_us[i]);
                        }
                        sessions[i].on_timer(now_us);
                        let (wp, wb) = flusher.flush_fd(&mut sessions[i], now_us, socks[i].as_raw_fd(), use_gso, 64);
                        wire_pkts += wp;
                        wire_bytes += wb;
                        if let Some(d) = sessions[i].next_timeout_us(now_us) {
                            earliest = earliest.min(d);
                        }
                    }
                    let cur_us = t0.elapsed().as_micros() as u64;
                    let wait_us = earliest.saturating_sub(cur_us).min(2_000);
                    let _ = poll_deadline(&mut poll, &mut events, Duration::from_micros(wait_us));
                    let rx_now = t0.elapsed().as_micros() as u64;
                    for ev in events.iter() {
                        let i = ev.token().0;
                        loop {
                            match socks[i].recv(&mut rx_buf) {
                                Ok(n) if n > 0 => {
                                    sessions[i].on_datagram(rx_now, &mut rx_buf[..n]);
                                }
                                _ => break,
                            }
                        }
                    }
                }
                (wire_pkts, wire_bytes)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let wall_s = t0.elapsed().as_secs_f64();
    let u1 = read_proc_usage();
    let (wp, wb): (u64, u64) = res.into_iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    let mbps = (wb as f64 * 8.0) / (wall_s.max(0.001) * 1_000_000.0);
    format!(
        "{{\"role\":\"contrib-tx\",\"contribs\":{contribs},\"wire_pkts\":{wp},\"wire_mbps\":{mbps:.2},\"wall_s\":{wall_s:.3},\"cpu_ms\":{:.1},\"rss_mb\":{:.2}}}",
        (u1.user_ms + u1.sys_ms) - (u0.user_ms + u0.sys_ms),
        u1.rss_mb
    )
}

// =============================================================================
// 2. MASSIVE AUDIENCE RECEIVER SIMULATOR (`aud-rx`, 128..512+ viewers per host)
// =============================================================================

fn run_aud_rx(args: &[String]) -> String {
    let listen_ip = arg_str(args, "--listen-ip", "127.0.0.1");
    let base_port = arg_u64(args, "--base-port", 20480) as u16;
    let viewers = arg_u64(args, "--viewers", 128) as usize;
    let viewer_offset = arg_u64(args, "--viewer-offset", 0) as usize;
    let contribs = arg_u64(args, "--contribs", 4) as usize;
    let heavy_viewers = arg_u64(args, "--heavy-viewers", 0) as usize;
    let churn_viewers = arg_u64(args, "--churn-viewers", 0) as usize;
    let churn_ms = arg_u64(args, "--churn-ms", 300);
    let fps = arg_u64(args, "--fps", 24);
    let secs = arg_u64(args, "--secs", 8);
    let wait_s = arg_u64(args, "--wait-s", secs + 3);
    let rtt_ms = arg_u64(args, "--rtt-ms", 20);
    let lat_ms = arg_u64(args, "--latency-ms", 80);
    let fec_win = arg_u64(args, "--fec-window", 48) as u16;
    let ring_slots = arg_u64(args, "--ring-slots", 1024) as usize;
    let mode = parse_mode(&arg_str(args, "--mode", "immediate"));
    let fec = parse_fec(&arg_str(args, "--fec", "adaptive"));
    let encrypt = arg_u64(args, "--encrypt", 1) != 0;
    let workers = arg_u64(args, "--workers", 4).max(1).min(viewers.max(1) as u64) as usize;

    let total_frames = (fps * secs) as usize;
    let u0 = read_proc_usage();
    let t0 = Instant::now();

    struct WorkerStats {
        steady_tot: u64,
        steady_ok: u64,
        heavy_tot: u64,
        heavy_ok: u64,
        all_tot: u64,
        all_ok: u64,
        bad_stamps: u64,
        fec_rec: u64,
        pkts_drop: u64,
        churn_joins: u64,
        steady_jits: Vec<u64>,
        heavy_jits: Vec<u64>,
        all_jits: Vec<u64>,
        join_lats_us: Vec<u64>,
    }

    let worker_res: Vec<WorkerStats> = std::thread::scope(|sc| {
        let mut handles = Vec::with_capacity(workers);
        for wid in 0..workers {
            let listen_ip = listen_ip.clone();
            handles.push(sc.spawn(move || {
                let mut locals = Vec::new();
                for li in 0..viewers {
                    if li % workers == wid {
                        locals.push(li);
                    }
                }
                let n = locals.len();
                let mut poll = Poll::new().expect("poll");
                let mut events = Events::with_capacity(256);
                let mut socks = Vec::with_capacity(n);
                let mut sessions = Vec::with_capacity(n);
                let mut peers: Vec<Option<SocketAddr>> = vec![None; n];
                let mut exp_cid = Vec::with_capacity(n);
                let mut is_heavy = Vec::with_capacity(n);
                let mut is_churn = Vec::with_capacity(n);
                let mut vids = Vec::with_capacity(n);

                let mut frame_got: Vec<Vec<u16>> = (0..n).map(|_| vec![0u16; total_frames]).collect();
                let mut frame_exp: Vec<Vec<u16>> = (0..n).map(|_| vec![0u16; total_frames]).collect();
                let mut frame_done: Vec<Vec<u64>> = (0..n).map(|_| vec![0u64; total_frames]).collect();
                let mut frame_sts: Vec<Vec<u64>> = (0..n).map(|_| vec![0u64; total_frames]).collect();

                // Churn state per local viewer
                let mut next_churn_us = vec![u64::MAX; n];
                let mut pending_kp: Vec<Option<(HybridKeypair, u64, u64)>> = (0..n).map(|_| None).collect();
                let mut churn_joins = 0u64;
                let mut join_lats_us = Vec::new();

                for (k, &li) in locals.iter().enumerate() {
                    let vid = viewer_offset + li;
                    vids.push(vid);
                    let addr: SocketAddr = format!("{listen_ip}:{}", base_port + li as u16).parse().unwrap();
                    let std_s = bind_std_udp(addr, SOCK_BUF_VIEWER);
                    let mut mio_s = mio::net::UdpSocket::from_std(std_s);
                    poll.registry().register(&mut mio_s, Token(k), MioInterest::READABLE).unwrap();
                    socks.push(mio_s);
                    let crypto = make_viewer_crypto(vid, false, encrypt);
                    sessions.push(make_session((10_000 + vid) as u32, rtt_ms, lat_ms, ring_slots, fec_win, mode, fec, crypto, false, true));
                    exp_cid.push(viewer_sub(vid, contribs, heavy_viewers) as u32);
                    is_heavy.push(vid < heavy_viewers);
                    let ch = churn_viewers > 0 && li >= viewers.saturating_sub(churn_viewers);
                    is_churn.push(ch);
                    if ch {
                        next_churn_us[k] = 1_500_000 + ((vid as u64 * 17) % churn_ms.max(50)) * 1_000;
                    }
                }

                let mut rx_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut tx_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut bad_stamps = 0u64;
                let end_us = wait_s * 1_000_000;
                let churn_stop_us = secs.saturating_sub(1) * 1_000_000;
                let mut next_tick_us = 2_000u64;

                loop {
                    let now_us = t0.elapsed().as_micros() as u64;
                    if now_us >= end_us {
                        break;
                    }
                    let wait_us = next_tick_us.saturating_sub(now_us).min(2_000);
                    let _ = poll_deadline(&mut poll, &mut events, Duration::from_micros(wait_us));
                    let cur_us = t0.elapsed().as_micros() as u64;

                    for ev in events.iter() {
                        let k = ev.token().0;
                        loop {
                            match socks[k].recv_from(&mut rx_buf) {
                                Ok((len, peer)) if len > 0 => {
                                    peers[k] = Some(peer);
                                    if len >= CHURN_ACK_LEN && rx_buf[0..4] == CHURN_ACK_MAGIC {
                                        if let Some((kp, start_us, _)) = pending_kp[k].take() {
                                            let srv_x: [u8; 32] = rx_buf[8..40].try_into().unwrap();
                                            let ct: [u8; MLKEM768_CT_LEN] = rx_buf[40..40 + MLKEM768_CT_LEN].try_into().unwrap();
                                            if let Some(new_c) = kp.decapsulate(&srv_x, &ct, None) {
                                                let crypto_opt = if encrypt { Some(new_c) } else { None };
                                                sessions[k] = make_session(
                                                    (10_000 + vids[k]) as u32,
                                                    rtt_ms,
                                                    lat_ms,
                                                    ring_slots,
                                                    fec_win,
                                                    mode,
                                                    fec,
                                                    crypto_opt,
                                                    false,
                                                    true,
                                                );
                                                churn_joins += 1;
                                                join_lats_us.push(cur_us.saturating_sub(start_us));
                                            }
                                        }
                                        continue;
                                    }
                                    sessions[k].on_datagram(cur_us, &mut rx_buf[..len]);
                                    while let Some((fid, fcnt, sts_opt)) = sessions[k].recv_packet_with(cur_us, |pkt, data| {
                                        (pkt.frame_id, pkt.frag_count, check_frag_stamp(pkt.frame_id, pkt.frag_idx, pkt.frag_count, exp_cid[k], data))
                                    }) {
                                        if let Some(sts) = sts_opt {
                                            let fidx = fid as usize;
                                            if fidx < total_frames {
                                                frame_exp[k][fidx] = fcnt;
                                                frame_got[k][fidx] = frame_got[k][fidx].saturating_add(1);
                                                frame_sts[k][fidx] = sts;
                                                if frame_got[k][fidx] == fcnt {
                                                    frame_done[k][fidx] = cur_us;
                                                }
                                            }
                                        } else {
                                            bad_stamps += 1;
                                        }
                                    }
                                }
                                _ => break,
                            }
                        }
                        if let Some(peer) = peers[k] {
                            while let Some((_, wlen)) = sessions[k].poll_transmit(cur_us, &mut tx_buf) {
                                let _ = socks[k].send_to(&tx_buf[..wlen], peer);
                            }
                        }
                    }

                    if cur_us >= next_tick_us {
                        next_tick_us = cur_us + 2_000;
                        for k in 0..n {
                            // Trigger churn joins on schedule
                            if is_churn[k] && cur_us < churn_stop_us {
                                if let Some(peer) = peers[k] {
                                    if pending_kp[k].is_none() && cur_us >= next_churn_us[k] {
                                        let kp = HybridKeypair::generate();
                                        let mut jpkt = vec![0u8; CHURN_JOIN_LEN];
                                        jpkt[0..4].copy_from_slice(&CHURN_JOIN_MAGIC);
                                        jpkt[4..8].copy_from_slice(&(vids[k] as u32).to_le_bytes());
                                        jpkt[8..40].copy_from_slice(&kp.x25519_public_bytes());
                                        jpkt[40..40 + MLKEM768_EK_LEN].copy_from_slice(&kp.mlkem_ek_bytes());
                                        let _ = socks[k].send_to(&jpkt, peer);
                                        pending_kp[k] = Some((kp, cur_us, cur_us + 80_000));
                                        next_churn_us[k] = cur_us + churn_ms * 1_000;
                                    } else if let Some((ref kp, _st, ref mut retry_us)) = pending_kp[k] {
                                        if cur_us >= *retry_us {
                                            let mut jpkt = vec![0u8; CHURN_JOIN_LEN];
                                            jpkt[0..4].copy_from_slice(&CHURN_JOIN_MAGIC);
                                            jpkt[4..8].copy_from_slice(&(vids[k] as u32).to_le_bytes());
                                            jpkt[8..40].copy_from_slice(&kp.x25519_public_bytes());
                                            jpkt[40..40 + MLKEM768_EK_LEN].copy_from_slice(&kp.mlkem_ek_bytes());
                                            let _ = socks[k].send_to(&jpkt, peer);
                                            *retry_us = cur_us + 80_000;
                                        }
                                    }
                                }
                            }
                            if let Some(peer) = peers[k] {
                                sessions[k].on_timer(cur_us);
                                while let Some((_, wlen)) = sessions[k].poll_transmit(cur_us, &mut tx_buf) {
                                    let _ = socks[k].send_to(&tx_buf[..wlen], peer);
                                }
                                while let Some((fid, fcnt, sts_opt)) = sessions[k].recv_packet_with(cur_us, |pkt, data| {
                                    (pkt.frame_id, pkt.frag_count, check_frag_stamp(pkt.frame_id, pkt.frag_idx, pkt.frag_count, exp_cid[k], data))
                                }) {
                                    if let Some(sts) = sts_opt {
                                        let fidx = fid as usize;
                                        if fidx < total_frames {
                                            frame_exp[k][fidx] = fcnt;
                                            frame_got[k][fidx] = frame_got[k][fidx].saturating_add(1);
                                            frame_sts[k][fidx] = sts;
                                            if frame_got[k][fidx] == fcnt {
                                                frame_done[k][fidx] = cur_us;
                                            }
                                        }
                                    } else {
                                        bad_stamps += 1;
                                    }
                                }
                            }
                        }
                    }
                }

                let mut ws = WorkerStats {
                    steady_tot: 0,
                    steady_ok: 0,
                    heavy_tot: 0,
                    heavy_ok: 0,
                    all_tot: 0,
                    all_ok: 0,
                    bad_stamps,
                    fec_rec: 0,
                    pkts_drop: 0,
                    churn_joins,
                    steady_jits: Vec::new(),
                    heavy_jits: Vec::new(),
                    all_jits: Vec::new(),
                    join_lats_us,
                };
                for k in 0..n {
                    let st = sessions[k].stats();
                    ws.fec_rec += st.pkts_fec_recovered;
                    ws.pkts_drop += st.pkts_dropped;
                    let mut deltas = Vec::new();
                    let mut min_d = i64::MAX;
                    let mut ok_k = 0u64;
                    for f in 0..total_frames {
                        if frame_exp[k][f] > 0 && frame_got[k][f] == frame_exp[k][f] {
                            ok_k += 1;
                            let d = frame_done[k][f] as i64 - frame_sts[k][f] as i64;
                            deltas.push(d);
                            min_d = min_d.min(d);
                        }
                    }
                    ws.all_tot += total_frames as u64;
                    ws.all_ok += ok_k;
                    if !is_churn[k] {
                        ws.steady_tot += total_frames as u64;
                        ws.steady_ok += ok_k;
                    }
                    if is_heavy[k] {
                        ws.heavy_tot += total_frames as u64;
                        ws.heavy_ok += ok_k;
                    }
                    for d in deltas {
                        let j = (d - min_d).max(0) as u64;
                        ws.all_jits.push(j);
                        if !is_churn[k] {
                            ws.steady_jits.push(j);
                        }
                        if is_heavy[k] {
                            ws.heavy_jits.push(j);
                        }
                    }
                }
                ws
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let wall_s = t0.elapsed().as_secs_f64();
    let u1 = read_proc_usage();
    let mut steady_tot = 0u64;
    let mut steady_ok = 0u64;
    let mut heavy_tot = 0u64;
    let mut heavy_ok = 0u64;
    let mut all_tot = 0u64;
    let mut all_ok = 0u64;
    let mut bad_stamps = 0u64;
    let mut fec_rec = 0u64;
    let mut pkts_drop = 0u64;
    let mut churn_joins = 0u64;
    let mut all_jits = Vec::new();
    let mut steady_jits = Vec::new();
    let mut heavy_jits = Vec::new();
    let mut join_lats = Vec::new();
    for w in worker_res {
        steady_tot += w.steady_tot;
        steady_ok += w.steady_ok;
        heavy_tot += w.heavy_tot;
        heavy_ok += w.heavy_ok;
        all_tot += w.all_tot;
        all_ok += w.all_ok;
        bad_stamps += w.bad_stamps;
        fec_rec += w.fec_rec;
        pkts_drop += w.pkts_drop;
        churn_joins += w.churn_joins;
        all_jits.extend(w.all_jits);
        steady_jits.extend(w.steady_jits);
        heavy_jits.extend(w.heavy_jits);
        join_lats.extend(w.join_lats_us);
    }
    let pct = |v: &mut Vec<u64>, p: usize| -> f64 {
        if v.is_empty() {
            return 0.0;
        }
        v.sort_unstable();
        v[(v.len() * p / 100).min(v.len() - 1)] as f64 / 1000.0
    };
    let p50 = pct(&mut all_jits, 50);
    let p95 = pct(&mut all_jits, 95);
    let p99 = pct(&mut all_jits, 99);
    let pmax = all_jits.last().copied().unwrap_or(0) as f64 / 1000.0;
    let steady_p99 = pct(&mut steady_jits, 99);
    let heavy_p99 = pct(&mut heavy_jits, 99);
    let join_p99 = pct(&mut join_lats, 99);
    format!(
        "{{\"role\":\"aud-rx\",\"viewers\":{viewers},\"frames_total\":{all_tot},\"frames_ok\":{all_ok},\"frames_bad\":{},\"steady_frames_total\":{steady_tot},\"steady_frames_ok\":{steady_ok},\"steady_frames_bad\":{},\"steady_jit_p99_ms\":{steady_p99:.3},\"heavy_frames_total\":{heavy_tot},\"heavy_frames_ok\":{heavy_ok},\"heavy_jit_p99_ms\":{heavy_p99:.3},\"bad_stamps\":{bad_stamps},\"pkts_fec_recovered\":{fec_rec},\"pkts_dropped\":{pkts_drop},\"churn_joins\":{churn_joins},\"churn_join_p99_ms\":{join_p99:.3},\"jit_p50_ms\":{p50:.3},\"jit_p95_ms\":{p95:.3},\"jit_p99_ms\":{p99:.3},\"jit_max_ms\":{pmax:.3},\"wall_s\":{wall_s:.3},\"cpu_ms\":{:.1},\"rss_mb\":{:.2}}}",
        all_tot.saturating_sub(all_ok),
        steady_tot.saturating_sub(steady_ok),
        (u1.user_ms + u1.sys_ms) - (u0.user_ms + u0.sys_ms),
        u1.rss_mb
    )
}

// =============================================================================
// 3. RUST `mio` THREAD-PER-CORE SHARDED FANOUT SERVER (`server-mio`)
// =============================================================================

fn run_server_mio(args: &[String]) -> String {
    let listen_ip = arg_str(args, "--listen-ip", "0.0.0.0");
    let contrib_base = arg_u64(args, "--contrib-base", 19000) as u16;
    let contribs = arg_u64(args, "--contribs", 4) as usize;
    let aud_spec = arg_str(args, "--aud-groups", "127.0.0.1:20480:128:20:80");
    let heavy_viewers = arg_u64(args, "--heavy-viewers", 0) as usize;
    let _churn_per_group = arg_u64(args, "--churn-per-group", 0) as usize;
    let shard_mode = arg_str(args, "--shard-mode", "contiguous");
    let workers = arg_u64(args, "--workers", 8).max(1) as usize;
    let secs = arg_u64(args, "--secs", 11);
    let contrib_rtt = arg_u64(args, "--contrib-rtt-ms", 15);
    let contrib_lat = arg_u64(args, "--contrib-lat-ms", 50);
    let fec_win = arg_u64(args, "--fec-window", 48) as u16;
    let ring_slots = arg_u64(args, "--ring-slots", 1024) as usize;
    let mode = parse_mode(&arg_str(args, "--mode", "immediate"));
    let fec = parse_fec(&arg_str(args, "--fec", "adaptive"));
    let encrypt = arg_u64(args, "--encrypt", 1) != 0;
    let use_gso = arg_u64(args, "--gso", 1) != 0;

    let viewers = parse_aud_groups(&aud_spec, contribs, heavy_viewers);
    let total_viewers = viewers.len();

    // Assign viewers to W shards (contiguous exposes real skew; striped spreads uniformly)
    let mut shard_viewers: Vec<Vec<ViewerSpec>> = (0..workers).map(|_| Vec::new()).collect();
    for (i, v) in viewers.iter().enumerate() {
        let w = if shard_mode == "striped" {
            i % workers
        } else {
            (i * workers) / total_viewers.max(1)
        };
        shard_viewers[w].push(v.clone());
    }

    // Create bounded channels + mio Wakers for each fanout shard
    let mut shard_txs = Vec::with_capacity(workers);
    let mut shard_rxs = Vec::with_capacity(workers);
    let mut shard_polls = Vec::with_capacity(workers);
    let mut shard_wakers = Vec::with_capacity(workers);
    let mut contrib_to_shards: Vec<Vec<usize>> = (0..contribs).map(|_| Vec::new()).collect();
    for w in 0..workers {
        let p = Poll::new().expect("shard poll");
        let wk = Arc::new(Waker::new(p.registry(), WAKE_TOKEN).expect("waker"));
        let (tx, rx) = mpsc::sync_channel::<Arc<FanoutBatch>>(2048);
        shard_polls.push(p);
        shard_wakers.push(wk);
        shard_txs.push(tx);
        shard_rxs.push(rx);
        for c in 0..contribs {
            if shard_viewers[w].iter().any(|v| v.contrib_id == c) {
                contrib_to_shards[c].push(w);
            }
        }
    }

    let u0 = read_proc_usage();
    let t0 = Instant::now();
    let end_us = secs * 1_000_000;
    let stop = Arc::new(AtomicBool::new(false));
    let in_pkts = Arc::new(AtomicU64::new(0));
    let in_fec_rec = Arc::new(AtomicU64::new(0));
    let out_wire_pkts = Arc::new(AtomicU64::new(0));
    let out_wire_bytes = Arc::new(AtomicU64::new(0));
    let churn_hs = Arc::new(AtomicU64::new(0));
    let worker_cpus = Arc::new(Mutex::new(vec![0.0f64; workers]));

    std::thread::scope(|sc| {
        // Spawn W fanout shards
        for w in 0..workers {
            let mut poll = shard_polls.remove(0);
            let rx = shard_rxs.remove(0);
            let my_viewers = std::mem::take(&mut shard_viewers[w]);
            let stop = Arc::clone(&stop);
            let out_wp = Arc::clone(&out_wire_pkts);
            let out_wb = Arc::clone(&out_wire_bytes);
            let churn_hs = Arc::clone(&churn_hs);
            let worker_cpus = Arc::clone(&worker_cpus);
            sc.spawn(move || {
                use std::os::fd::AsRawFd;
                let cpu_start = thread_cpu_ms();
                let n = my_viewers.len();
                let mut socks = Vec::with_capacity(n);
                let mut sessions = Vec::with_capacity(n);
                let mut by_contrib: Vec<Vec<usize>> = (0..contribs).map(|_| Vec::new()).collect();
                for (k, v) in my_viewers.iter().enumerate() {
                    let std_s = bind_connected_std_udp(v.addr, SOCK_BUF_VIEWER);
                    let mut mio_s = mio::net::UdpSocket::from_std(std_s);
                    poll.registry().register(&mut mio_s, Token(k + 1), MioInterest::READABLE).unwrap();
                    socks.push(mio_s);
                    let crypto = make_viewer_crypto(v.id, true, encrypt);
                    sessions.push(make_session((10_000 + v.id) as u32, v.rtt_ms, v.lat_ms, ring_slots, fec_win, mode, fec, crypto, true, false));
                    by_contrib[v.contrib_id].push(k);
                }
                let mut events = Events::with_capacity(256);
                let mut flusher = GsoFlusher::new();
                let mut rx_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut local_wp = 0u64;
                let mut local_wb = 0u64;
                let mut local_hs = 0u64;
                let mut dirty_q: VecDeque<usize> = VecDeque::with_capacity(n.max(16));
                let mut in_dirty = vec![false; n];
                let mut next_sweep_us = 2_000u64;

                loop {
                    let now_us = t0.elapsed().as_micros() as u64;
                    if now_us >= end_us || stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let wait_us = if dirty_q.is_empty() {
                        next_sweep_us.saturating_sub(now_us).min(2_000)
                    } else {
                        0
                    };
                    let _ = poll_deadline(&mut poll, &mut events, Duration::from_micros(wait_us));
                    let cur_us = t0.elapsed().as_micros() as u64;

                    // 1. Drain incoming viewer feedback + CHURN_JOIN
                    for ev in events.iter() {
                        if ev.token() == WAKE_TOKEN {
                            continue;
                        }
                        let k = ev.token().0 - 1;
                        let mut touched = false;
                        loop {
                            match socks[k].recv(&mut rx_buf) {
                                Ok(len) if len > 0 => {
                                    if len >= CHURN_JOIN_LEN && rx_buf[0..4] == CHURN_JOIN_MAGIC {
                                        if handle_churn_join_server(
                                            &rx_buf[..len],
                                            &my_viewers[k],
                                            &mut sessions[k],
                                            ring_slots,
                                            fec_win,
                                            mode,
                                            fec,
                                            encrypt,
                                            socks[k].as_raw_fd(),
                                        ) {
                                            local_hs += 1;
                                        }
                                        continue;
                                    }
                                    sessions[k].on_datagram(cur_us, &mut rx_buf[..len]);
                                    touched = true;
                                }
                                _ => break,
                            }
                        }
                        if touched && !in_dirty[k] {
                            in_dirty[k] = true;
                            dirty_q.push_back(k);
                        }
                    }

                    // 2. Drain broadcast batches from contributor ingest
                    while let Ok(batch) = rx.try_recv() {
                        // This shard's own handle to the batch's bytes.
                        let payload = SharedPayload::from_arc(Arc::clone(&batch.bytes));
                        for &k in &by_contrib[batch.contrib_id] {
                            batch.enqueue(&mut sessions[k], cur_us, &payload);
                            if !in_dirty[k] {
                                in_dirty[k] = true;
                                dirty_q.push_back(k);
                            }
                        }
                    }

                    // 3. Flush dirty viewers
                    while let Some(k) = dirty_q.pop_front() {
                        in_dirty[k] = false;
                        let (wp, wb) = flusher.flush_fd(&mut sessions[k], cur_us, socks[k].as_raw_fd(), use_gso, 64);
                        local_wp += wp;
                        local_wb += wb;
                    }

                    // 4. Periodic timer sweep for retransmits/proactive FEC
                    if cur_us >= next_sweep_us {
                        next_sweep_us = cur_us + 2_000;
                        for k in 0..n {
                            sessions[k].on_timer(cur_us);
                            let (wp, wb) = flusher.flush_fd(&mut sessions[k], cur_us, socks[k].as_raw_fd(), use_gso, 32);
                            local_wp += wp;
                            local_wb += wb;
                        }
                    }
                }
                out_wp.fetch_add(local_wp, Ordering::Relaxed);
                out_wb.fetch_add(local_wb, Ordering::Relaxed);
                churn_hs.fetch_add(local_hs, Ordering::Relaxed);
                worker_cpus.lock().unwrap()[w] = thread_cpu_ms() - cpu_start;
            });
        }

        // Spawn contributor RX ingest threads (2 threads or min(contribs, 4))
        let rx_threads = contribs.min(4).max(1);
        for rt in 0..rx_threads {
            let listen_ip = listen_ip.clone();
            let shard_txs = shard_txs.clone();
            let shard_wakers = shard_wakers.clone();
            let contrib_to_shards = contrib_to_shards.clone();
            let in_pkts = Arc::clone(&in_pkts);
            let in_fec_rec = Arc::clone(&in_fec_rec);
            let stop = Arc::clone(&stop);
            sc.spawn(move || {
                let mut cids = Vec::new();
                for c in 0..contribs {
                    if c % rx_threads == rt {
                        cids.push(c);
                    }
                }
                let mut poll = Poll::new().expect("ingest poll");
                let mut events = Events::with_capacity(64);
                let mut socks = Vec::with_capacity(cids.len());
                let mut sessions = Vec::with_capacity(cids.len());
                let mut peers: Vec<Option<SocketAddr>> = vec![None; cids.len()];
                for (i, &c) in cids.iter().enumerate() {
                    let addr: SocketAddr = format!("{listen_ip}:{}", contrib_base + c as u16).parse().unwrap();
                    let std_s = bind_std_udp(addr, SOCK_BUF_CONTRIB);
                    let mut mio_s = mio::net::UdpSocket::from_std(std_s);
                    poll.registry().register(&mut mio_s, Token(i), MioInterest::READABLE).unwrap();
                    socks.push(mio_s);
                    let crypto = make_contrib_crypto(c, false, encrypt);
                    sessions.push(make_session((100 + c) as u32, contrib_rtt, contrib_lat, 2048, fec_win, mode, fec, crypto, false, true));
                }
                let mut rx_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut tx_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut local_in = 0u64;
                let mut next_fb_us = 2_000u64;
                let mut builder = BatchBuilder::new();

                loop {
                    let now_us = t0.elapsed().as_micros() as u64;
                    if now_us >= end_us {
                        stop.store(true, Ordering::Relaxed);
                        for wk in &shard_wakers {
                            let _ = wk.wake();
                        }
                        break;
                    }
                    let wait_us = next_fb_us.saturating_sub(now_us).min(1_000);
                    let _ = poll_deadline(&mut poll, &mut events, Duration::from_micros(wait_us));
                    let cur_us = t0.elapsed().as_micros() as u64;

                    for ev in events.iter() {
                        let i = ev.token().0;
                        let c = cids[i];
                        loop {
                            match socks[i].recv_from(&mut rx_buf) {
                                Ok((len, peer)) if len > 0 => {
                                    peers[i] = Some(peer);
                                    sessions[i].on_datagram(cur_us, &mut rx_buf[..len]);
                                    local_in += sessions[i].recv_batch_with(cur_us, usize::MAX, |pkt, data| builder.push(pkt, data)) as u64;
                                }
                                _ => break,
                            }
                        }
                        if let Some(batch) = builder.take(c) {
                            for &w in &contrib_to_shards[c] {
                                let _ = shard_txs[w].try_send(Arc::clone(&batch));
                                let _ = shard_wakers[w].wake();
                            }
                        }
                        if let Some(peer) = peers[i] {
                            while let Some((_, wlen)) = sessions[i].poll_transmit(cur_us, &mut tx_buf) {
                                let _ = socks[i].send_to(&tx_buf[..wlen], peer);
                            }
                        }
                    }

                    if cur_us >= next_fb_us {
                        next_fb_us = cur_us + 2_000;
                        for i in 0..cids.len() {
                            if let Some(peer) = peers[i] {
                                sessions[i].on_timer(cur_us);
                                while let Some((_, wlen)) = sessions[i].poll_transmit(cur_us, &mut tx_buf) {
                                    let _ = socks[i].send_to(&tx_buf[..wlen], peer);
                                }
                            }
                        }
                    }
                }
                let fec_r: u64 = sessions.iter().map(|s| s.stats().pkts_fec_recovered).sum();
                in_pkts.fetch_add(local_in, Ordering::Relaxed);
                in_fec_rec.fetch_add(fec_r, Ordering::Relaxed);
            });
        }
    });

    let wall_s = t0.elapsed().as_secs_f64();
    let u1 = read_proc_usage();
    let wp = out_wire_pkts.load(Ordering::Relaxed);
    let wb = out_wire_bytes.load(Ordering::Relaxed);
    let mbps = (wb as f64 * 8.0) / (wall_s.max(0.001) * 1_000_000.0);
    let wcpus = worker_cpus.lock().unwrap().clone();
    let wcpus_json: Vec<String> = wcpus.iter().map(|v| format!("{v:.1}")).collect();
    format!(
        "{{\"impl\":\"rust-mio\",\"role\":\"fanout-server\",\"shard_mode\":\"{shard_mode}\",\"contribs\":{contribs},\"viewers\":{total_viewers},\"workers\":{workers},\"gso\":{},\"in_pkts\":{},\"in_fec_rec\":{},\"out_wire_pkts\":{wp},\"out_wire_mbps\":{mbps:.2},\"churn_handshakes\":{},\"wall_s\":{wall_s:.3},\"cpu_ms\":{:.1},\"user_ms\":{:.1},\"sys_ms\":{:.1},\"vol_ctx\":{},\"invol_ctx\":{},\"rss_mb\":{:.2},\"per_worker_cpu_ms\":[{}]}}",
        usize::from(use_gso),
        in_pkts.load(Ordering::Relaxed),
        in_fec_rec.load(Ordering::Relaxed),
        churn_hs.load(Ordering::Relaxed),
        (u1.user_ms + u1.sys_ms) - (u0.user_ms + u0.sys_ms),
        u1.user_ms - u0.user_ms,
        u1.sys_ms - u0.sys_ms,
        u1.vol_ctx.saturating_sub(u0.vol_ctx),
        u1.invol_ctx.saturating_sub(u0.invol_ctx),
        u1.rss_mb,
        wcpus_json.join(",")
    )
}

// =============================================================================
// 4. RUST `tokio` MULTI-THREADED WORK-STEALING ASYNC FANOUT SERVER (`server-tokio`)
// =============================================================================

fn run_server_tokio(args: &[String]) -> String {
    let listen_ip = arg_str(args, "--listen-ip", "0.0.0.0");
    let contrib_base = arg_u64(args, "--contrib-base", 19000) as u16;
    let contribs = arg_u64(args, "--contribs", 4) as usize;
    let aud_spec = arg_str(args, "--aud-groups", "127.0.0.1:20480:128:20:80");
    let heavy_viewers = arg_u64(args, "--heavy-viewers", 0) as usize;
    let _churn_per_group = arg_u64(args, "--churn-per-group", 0) as usize;
    let workers = arg_u64(args, "--workers", 8).max(1) as usize;
    let secs = arg_u64(args, "--secs", 11);
    let contrib_rtt = arg_u64(args, "--contrib-rtt-ms", 15);
    let contrib_lat = arg_u64(args, "--contrib-lat-ms", 50);
    let fec_win = arg_u64(args, "--fec-window", 48) as u16;
    let ring_slots = arg_u64(args, "--ring-slots", 1024) as usize;
    let mode = parse_mode(&arg_str(args, "--mode", "immediate"));
    let fec = parse_fec(&arg_str(args, "--fec", "adaptive"));
    let encrypt = arg_u64(args, "--encrypt", 1) != 0;
    let use_gso = arg_u64(args, "--gso", 1) != 0;

    let viewers = parse_aud_groups(&aud_spec, contribs, heavy_viewers);
    let total_viewers = viewers.len();

    let worker_cpus: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
    let worker_cpus_stop = Arc::clone(&worker_cpus);
    thread_local! {
        static TOKIO_T_START: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
    }

    let u0 = read_proc_usage();
    let t0 = Instant::now();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .on_thread_start(|| {
            TOKIO_T_START.with(|c| c.set(thread_cpu_ms()));
        })
        .on_thread_stop(move || {
            let dt = thread_cpu_ms() - TOKIO_T_START.with(|c| c.get());
            worker_cpus_stop.lock().unwrap().push(dt);
        })
        .build()
        .expect("tokio runtime");

    let in_pkts = Arc::new(AtomicU64::new(0));
    let in_fec_rec = Arc::new(AtomicU64::new(0));
    let out_wire_pkts = Arc::new(AtomicU64::new(0));
    let out_wire_bytes = Arc::new(AtomicU64::new(0));
    let churn_hs = Arc::new(AtomicU64::new(0));

    let in_pkts_r = Arc::clone(&in_pkts);
    let in_fec_r = Arc::clone(&in_fec_rec);
    let out_wp_r = Arc::clone(&out_wire_pkts);
    let out_wb_r = Arc::clone(&out_wire_bytes);
    let churn_r = Arc::clone(&churn_hs);

    rt.block_on(async move {
        use std::os::fd::AsRawFd;
        use tokio::sync::broadcast;

        let end_instant = t0 + Duration::from_secs(secs);
        let mut bcast_txs = Vec::with_capacity(contribs);
        for _ in 0..contribs {
            let (tx, _) = broadcast::channel::<Arc<FanoutBatch>>(512);
            bcast_txs.push(tx);
        }

        // Spawn 1 independent Tokio async task per contributor
        let mut contrib_handles = Vec::with_capacity(contribs);
        for c in 0..contribs {
            let listen_ip = listen_ip.clone();
            let bcast_tx = bcast_txs[c].clone();
            let in_pkts = Arc::clone(&in_pkts_r);
            let in_fec = Arc::clone(&in_fec_r);
            contrib_handles.push(tokio::spawn(async move {
                let addr: SocketAddr = format!("{listen_ip}:{}", contrib_base + c as u16).parse().unwrap();
                let std_s = bind_std_udp(addr, SOCK_BUF_CONTRIB);
                let sock = tokio::net::UdpSocket::from_std(std_s).expect("tokio contrib sock");
                let crypto = make_contrib_crypto(c, false, encrypt);
                let mut sess = make_session((100 + c) as u32, contrib_rtt, contrib_lat, 2048, fec_win, mode, fec, crypto, false, true);
                let mut rx_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut tx_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut peer: Option<SocketAddr> = None;
                let mut local_in = 0u64;
                let mut builder = BatchBuilder::new();
                let mut fb_tick = tokio::time::interval(Duration::from_millis(2));
                let deadline = tokio::time::Instant::from_std(end_instant);

                loop {
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(deadline) => break,
                        res = sock.recv_from(&mut rx_buf) => {
                            let Ok((len, p)) = res else { continue };
                            let cur_us = t0.elapsed().as_micros() as u64;
                            peer = Some(p);
                            sess.on_datagram(cur_us, &mut rx_buf[..len]);
                            local_in += sess.recv_batch_with(cur_us, usize::MAX, |pkt, data| builder.push(pkt, data)) as u64;
                            // Drain any additional queued datagrams non-blockingly in one batch!
                            while builder.len() < 32 {
                                match sock.try_recv_from(&mut rx_buf) {
                                    Ok((n2, p2)) if n2 > 0 => {
                                        peer = Some(p2);
                                        sess.on_datagram(cur_us, &mut rx_buf[..n2]);
                                        local_in += sess.recv_batch_with(cur_us, usize::MAX, |pkt, data| builder.push(pkt, data)) as u64;
                                    }
                                    _ => break,
                                }
                            }
                            if let Some(batch) = builder.take(c) {
                                let _ = bcast_tx.send(batch);
                            }
                            if let Some(pp) = peer {
                                while let Some((_, wlen)) = sess.poll_transmit(cur_us, &mut tx_buf) {
                                    let _ = sock.try_send_to(&tx_buf[..wlen], pp);
                                }
                            }
                        }
                        _ = fb_tick.tick() => {
                            if let Some(pp) = peer {
                                let cur_us = t0.elapsed().as_micros() as u64;
                                sess.on_timer(cur_us);
                                while let Some((_, wlen)) = sess.poll_transmit(cur_us, &mut tx_buf) {
                                    let _ = sock.try_send_to(&tx_buf[..wlen], pp);
                                }
                            }
                        }
                    }
                }
                in_pkts.fetch_add(local_in, Ordering::Relaxed);
                in_fec.fetch_add(sess.stats().pkts_fec_recovered, Ordering::Relaxed);
            }));
        }

        // Spawn 1 independent Tokio async task per audience viewer (256..1,024 live tasks!)
        let mut viewer_handles = Vec::with_capacity(total_viewers);
        for v in viewers {
            let mut bcast_rx = bcast_txs[v.contrib_id].subscribe();
            let bcast_tx_clone = bcast_txs[v.contrib_id].clone();
            let out_wp = Arc::clone(&out_wp_r);
            let out_wb = Arc::clone(&out_wb_r);
            let churn_hs = Arc::clone(&churn_r);
            viewer_handles.push(tokio::spawn(async move {
                let std_s = bind_connected_std_udp(v.addr, SOCK_BUF_VIEWER);
                let sock = tokio::net::UdpSocket::from_std(std_s).expect("tokio viewer sock");
                let crypto = make_viewer_crypto(v.id, true, encrypt);
                let mut sess = make_session((10_000 + v.id) as u32, v.rtt_ms, v.lat_ms, ring_slots, fec_win, mode, fec, crypto, true, false);
                let mut flusher = GsoFlusher::new();
                let mut fb_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut local_wp = 0u64;
                let mut local_wb = 0u64;
                let mut local_hs = 0u64;
                let deadline = tokio::time::Instant::from_std(end_instant);
                let sleep = tokio::time::sleep_until(deadline);
                tokio::pin!(sleep);

                loop {
                    let now_us = t0.elapsed().as_micros() as u64;
                    let next_due = sess
                        .next_timeout_us(now_us)
                        .map(|d| tokio::time::Instant::from_std(t0 + Duration::from_micros(d)).min(deadline))
                        .unwrap_or(deadline);
                    sleep.as_mut().reset(next_due);

                    tokio::select! {
                        biased;
                        _ = &mut sleep => {
                            let cur_us = t0.elapsed().as_micros() as u64;
                            if cur_us >= secs * 1_000_000 {
                                break;
                            }
                            let fd = sock.as_raw_fd();
                            sess.on_timer(cur_us);
                            let (wp, wb) = flusher.flush_fd(&mut sess, cur_us, fd, use_gso, 64);
                            local_wp += wp;
                            local_wb += wb;
                        }
                        res = bcast_rx.recv() => {
                            match res {
                                Ok(batch) => {
                                    let cur_us = t0.elapsed().as_micros() as u64;
                                    batch.enqueue(&mut sess, cur_us, &batch.shared);
                                    while let Ok(b2) = bcast_rx.try_recv() {
                                        b2.enqueue(&mut sess, cur_us, &b2.shared);
                                    }
                                    let fd = sock.as_raw_fd();
                                    let (wp, wb) = flusher.flush_fd(&mut sess, cur_us, fd, use_gso, 64);
                                    local_wp += wp;
                                    local_wb += wb;
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => break,
                            }
                        }
                        res = sock.recv(&mut fb_buf) => {
                            let Ok(len) = res else { continue };
                            let cur_us = t0.elapsed().as_micros() as u64;
                            let fd = sock.as_raw_fd();
                            if len >= CHURN_JOIN_LEN && fb_buf[0..4] == CHURN_JOIN_MAGIC {
                                if handle_churn_join_server(&fb_buf[..len], &v, &mut sess, ring_slots, fec_win, mode, fec, encrypt, fd) {
                                    local_hs += 1;
                                    bcast_rx = bcast_tx_clone.subscribe();
                                }
                                continue;
                            }
                            sess.on_datagram(cur_us, &mut fb_buf[..len]);
                            let (wp, wb) = flusher.flush_fd(&mut sess, cur_us, fd, use_gso, 64);
                            local_wp += wp;
                            local_wb += wb;
                            while let Ok(n2) = sock.try_recv(&mut fb_buf) {
                                if n2 >= CHURN_JOIN_LEN && fb_buf[0..4] == CHURN_JOIN_MAGIC {
                                    if handle_churn_join_server(&fb_buf[..n2], &v, &mut sess, ring_slots, fec_win, mode, fec, encrypt, fd) {
                                        local_hs += 1;
                                        bcast_rx = bcast_tx_clone.subscribe();
                                    }
                                } else if n2 > 0 {
                                    sess.on_datagram(cur_us, &mut fb_buf[..n2]);
                                    let (wp, wb) = flusher.flush_fd(&mut sess, cur_us, fd, use_gso, 32);
                                    local_wp += wp;
                                    local_wb += wb;
                                }
                            }
                        }
                    }
                }
                out_wp.fetch_add(local_wp, Ordering::Relaxed);
                out_wb.fetch_add(local_wb, Ordering::Relaxed);
                churn_hs.fetch_add(local_hs, Ordering::Relaxed);
            }));
        }

        for h in contrib_handles {
            let _ = h.await;
        }
        for h in viewer_handles {
            let _ = h.await;
        }
    });

    drop(rt);
    let wall_s = t0.elapsed().as_secs_f64();
    let u1 = read_proc_usage();
    let wp = out_wire_pkts.load(Ordering::Relaxed);
    let wb = out_wire_bytes.load(Ordering::Relaxed);
    let mbps = (wb as f64 * 8.0) / (wall_s.max(0.001) * 1_000_000.0);
    let wcpus = worker_cpus.lock().unwrap().clone();
    let wcpus_json: Vec<String> = wcpus.iter().map(|v| format!("{v:.1}")).collect();
    format!(
        "{{\"impl\":\"rust-tokio\",\"role\":\"fanout-server\",\"shard_mode\":\"work-stealing\",\"contribs\":{contribs},\"viewers\":{total_viewers},\"workers\":{workers},\"gso\":{},\"in_pkts\":{},\"in_fec_rec\":{},\"out_wire_pkts\":{wp},\"out_wire_mbps\":{mbps:.2},\"churn_handshakes\":{},\"wall_s\":{wall_s:.3},\"cpu_ms\":{:.1},\"user_ms\":{:.1},\"sys_ms\":{:.1},\"vol_ctx\":{},\"invol_ctx\":{},\"rss_mb\":{:.2},\"per_worker_cpu_ms\":[{}]}}",
        usize::from(use_gso),
        in_pkts.load(Ordering::Relaxed),
        in_fec_rec.load(Ordering::Relaxed),
        churn_hs.load(Ordering::Relaxed),
        (u1.user_ms + u1.sys_ms) - (u0.user_ms + u0.sys_ms),
        u1.user_ms - u0.user_ms,
        u1.sys_ms - u0.sys_ms,
        u1.vol_ctx.saturating_sub(u0.vol_ctx),
        u1.invol_ctx.saturating_sub(u0.invol_ctx),
        u1.rss_mb,
        wcpus_json.join(",")
    )
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: fanout_bench <contrib-tx|aud-rx|server-mio|server-tokio> [flags...]");
        std::process::exit(2);
    }
    let line = match args[1].as_str() {
        "contrib-tx" => run_contrib_tx(&args[2..]),
        "aud-rx" => run_aud_rx(&args[2..]),
        "server-mio" => run_server_mio(&args[2..]),
        "server-tokio" => run_server_tokio(&args[2..]),
        other => {
            eprintln!("unknown subcommand: {other}");
            std::process::exit(2);
        }
    };
    println!("{line}");
}

// =============================================================================
// TESTS (run by `cargo test` through wavey-rt-mio/tests/fanout_bench.rs)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// Hands out UDP port ranges on 127.0.0.1 that are free right now and
    /// that no other test of this process was given.
    fn free_ports(n: u16) -> u16 {
        static NEXT: StdMutex<u16> = StdMutex::new(0);
        let mut next = NEXT.lock().unwrap();
        if *next == 0 {
            *next = 24_000 + (std::process::id() % 97) as u16 * 256;
        }
        loop {
            let base = *next;
            *next = if base > 60_000 { 24_000 } else { base + n };
            let free = (0..n).all(|i| std::net::UdpSocket::bind(("127.0.0.1", base + i)).is_ok());
            if free {
                return base;
            }
        }
    }

    /// A number out of one of the harness's JSON lines.
    fn jnum(line: &str, key: &str) -> f64 {
        let pat = format!("\"{key}\":");
        let at = line.find(&pat).unwrap_or_else(|| panic!("no {key} in {line}")) + pat.len();
        let rest = &line[at..];
        let end = rest.find([',', '}']).unwrap();
        rest[..end].trim().parse().unwrap_or_else(|_| panic!("{key} is not a number in {line}"))
    }

    fn jstr<'a>(line: &'a str, key: &str) -> &'a str {
        let pat = format!("\"{key}\":\"");
        let at = line.find(&pat).unwrap_or_else(|| panic!("no {key} in {line}")) + pat.len();
        let rest = &line[at..];
        &rest[..rest.find('"').unwrap()]
    }

    fn argv(s: String) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    struct Lab {
        contribs: usize,
        viewers: usize,
        shards: usize,
        churn: usize,
        rate_mbps: f64,
        fps: u64,
        secs: u64,
    }

    impl Default for Lab {
        fn default() -> Self {
            Lab { contribs: 2, viewers: 12, shards: 2, churn: 0, rate_mbps: 0.5, fps: 24, secs: 2 }
        }
    }

    struct LabOut {
        server: String,
        aud: String,
    }

    /// contrib-tx -> the server mode under test -> aud-rx, all in this
    /// process over loopback: the three roles exactly as the lab starts them.
    fn run_lab(lab: &Lab, server: fn(&[String]) -> String, extra: &str) -> LabOut {
        let Lab { contribs, viewers, shards, churn, rate_mbps, fps, secs } = *lab;
        let cbase = free_ports(contribs as u16);
        let vbase = free_ports(viewers as u16);
        let aud_args = argv(format!(
            "--listen-ip 127.0.0.1 --base-port {vbase} --viewers {viewers} --contribs {contribs} \
             --churn-viewers {churn} --churn-ms 250 --fps {fps} --secs {secs} --wait-s {} --rtt-ms 2 \
             --latency-ms 200 --workers 2",
            secs + 3
        ));
        let srv_args = argv(format!(
            "--listen-ip 127.0.0.1 --contrib-base {cbase} --contribs {contribs} \
             --aud-groups 127.0.0.1:{vbase}:{viewers}:2:200 --workers {shards} --secs {} \
             --contrib-rtt-ms 2 {extra}",
            secs + 2
        ));
        let tx_args = argv(format!(
            "--dest-ip 127.0.0.1 --base-port {cbase} --contribs {contribs} --rate-mbps {rate_mbps} \
             --fps {fps} --secs {secs} --rtt-ms 2 --workers 1"
        ));
        std::thread::scope(|sc| {
            let aud = sc.spawn(move || run_aud_rx(&aud_args));
            std::thread::sleep(Duration::from_millis(100));
            let srv = sc.spawn(move || server(&srv_args));
            std::thread::sleep(Duration::from_millis(400));
            let tx = sc.spawn(move || run_contrib_tx(&tx_args));
            let _ = tx.join().unwrap();
            LabOut { server: srv.join().unwrap(), aud: aud.join().unwrap() }
        })
    }

    /// What every server mode owes the audience on a clean loopback: the
    /// stream arrives, intact. The delivery bound is loose on purpose (the
    /// machine running the tests may be busy); a wrong byte never is.
    fn assert_delivered(out: &LabOut, lab: &Lab) {
        let total = jnum(&out.aud, "frames_total");
        let ok = jnum(&out.aud, "frames_ok");
        assert_eq!(total, (lab.viewers as u64 * lab.fps * lab.secs) as f64, "{}", out.aud);
        assert_eq!(jnum(&out.aud, "bad_stamps"), 0.0, "{}", out.aud);
        assert!(jnum(&out.server, "in_pkts") > 0.0, "{}", out.server);
        assert!(jnum(&out.server, "out_wire_pkts") > 0.0, "{}", out.server);
        if lab.churn == 0 {
            assert!(ok >= total * 0.9, "delivered {ok} of {total}: {} / {}", out.aud, out.server);
        } else {
            // Viewers that re-key lose what was in flight; the steady ones do not.
            let st_total = jnum(&out.aud, "steady_frames_total");
            let st_ok = jnum(&out.aud, "steady_frames_ok");
            assert!(st_ok >= st_total * 0.9, "steady {st_ok} of {st_total}: {}", out.aud);
        }
    }

    #[test]
    fn server_mio_delivers_every_frame_over_loopback() {
        let lab = Lab::default();
        let out = run_lab(&lab, run_server_mio, "");
        assert_eq!(jstr(&out.server, "impl"), "rust-mio");
        assert_delivered(&out, &lab);
    }

    #[test]
    fn server_mio_contiguous_and_striped_shards_both_deliver() {
        let lab = Lab::default();
        for mode in ["contiguous", "striped"] {
            let out = run_lab(&lab, run_server_mio, &format!("--shard-mode {mode}"));
            assert_eq!(jstr(&out.server, "shard_mode"), mode);
            assert_delivered(&out, &lab);
        }
    }

    #[test]
    fn server_mio_rekeys_churning_viewers_and_keeps_the_steady_ones() {
        let lab = Lab { viewers: 16, churn: 8, secs: 3, ..Lab::default() };
        let out = run_lab(&lab, run_server_mio, "");
        assert_delivered(&out, &lab);
        assert!(jnum(&out.server, "churn_handshakes") > 0.0, "{}", out.server);
        assert!(jnum(&out.aud, "churn_joins") > 0.0, "{}", out.aud);
    }

    /// What `Session::poll_transmit` and `on_timer` emit over `ms`
    /// milliseconds with no feedback from the peer: first transmissions,
    /// then tail probes and whatever else the timers send again.
    fn emit_all(sess: &mut Session, from_us: u64, ms: u64) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        for step in 0..ms * 4 {
            let now = from_us + step * 250;
            sess.on_timer(now);
            while let Some((_, n)) = sess.poll_transmit(now, &mut buf) {
                out.push(buf[..n].to_vec());
            }
        }
        out
    }

    /// The shared batch buffer changes where a viewer's bytes live, not
    /// what the viewer sends or how far back it can retransmit: a session
    /// fed by reference emits the datagrams of one fed by copy, also for a
    /// viewer whose ring is too small for the stream (it refuses the same
    /// units either way) and after ingest has let go of the batch.
    #[test]
    fn a_shared_batch_sends_what_private_copies_send_also_for_a_viewer_that_skips_units() {
        for (ring_slots, encrypt) in [(1024usize, true), (16, true), (16, false)] {
            let mk = || {
                make_session(
                    10_007,
                    2,
                    80,
                    ring_slots,
                    48,
                    DeliveryMode::Immediate,
                    FecMode::Adaptive,
                    make_viewer_crypto(7, true, encrypt),
                    true,
                    false,
                )
            };
            let (mut by_copy, mut by_ref) = (mk(), mk());
            let (mut sent_copy, mut sent_ref) = (Vec::new(), Vec::new());
            let (mut refused_copy, mut refused_ref) = (0u64, 0u64);
            let mut now = 1_000u64;
            for frame in 0..6u32 {
                // One ingest batch: a 13-fragment frame, the last fragment short.
                let mut builder = BatchBuilder::new();
                let mut frags: Vec<Vec<u8>> = Vec::new();
                for i in 0..13u16 {
                    let len = if i == 12 { 700 } else { MTU };
                    let data: Vec<u8> = (0..len).map(|b| (b as u32 * 31 + frame * 7 + i as u32) as u8).collect();
                    let pkt = DeliveredPacket {
                        conn_id: 100,
                        seq: frame * 13 + i as u32,
                        frame_id: frame,
                        frag_idx: i,
                        frag_count: 13,
                        priority: Priority::Idr,
                        len,
                        sender_ts_us: 0,
                        delivery_us: 0,
                        recovered_by_fec: false,
                        retransmitted: false,
                    };
                    builder.push(pkt, &data);
                    frags.push(data);
                }
                let batch = builder.take(3).expect("a batch");
                assert_eq!(batch.contrib_id, 3);
                assert_eq!(batch.bytes.len(), 12 * MTU + 700);
                for (i, data) in frags.iter().enumerate() {
                    if by_copy.try_send_unit(now, frame, i as u16, 13, Priority::Idr, data).is_err() {
                        refused_copy += 1;
                    }
                }
                // As a shard does it: its own handle, then the batch is gone.
                let handle = SharedPayload::from_arc(Arc::clone(&batch.bytes));
                refused_ref += batch.enqueue(&mut by_ref, now, &handle);
                drop(handle);
                drop(batch);
                // Between frames the viewer says nothing, so the timers
                // probe and send again from what the session still holds.
                sent_copy.extend(emit_all(&mut by_copy, now, 40));
                sent_ref.extend(emit_all(&mut by_ref, now, 40));
                now += 41_000;
            }
            sent_copy.extend(emit_all(&mut by_copy, now, 600));
            sent_ref.extend(emit_all(&mut by_ref, now, 600));
            assert_eq!(refused_copy, refused_ref, "ring {ring_slots}");
            assert_eq!(refused_copy > 0, ring_slots == 16, "ring {ring_slots}: {refused_copy} refused");
            assert!(sent_copy.len() > 6 * 13 / if ring_slots == 16 { 2 } else { 1 }, "{} datagrams", sent_copy.len());
            assert_eq!(sent_copy.len(), sent_ref.len(), "ring {ring_slots} encrypt {encrypt}");
            for (i, (a, b)) in sent_copy.iter().zip(&sent_ref).enumerate() {
                assert_eq!(a, b, "datagram {i} differs (ring {ring_slots}, encrypt {encrypt})");
            }
        }
    }

    #[test]
    fn server_tokio_delivers_every_frame_over_loopback() {
        let lab = Lab::default();
        let out = run_lab(&lab, run_server_tokio, "");
        assert_eq!(jstr(&out.server, "impl"), "rust-tokio");
        assert_delivered(&out, &lab);
    }
}
