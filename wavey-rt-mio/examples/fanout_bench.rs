//! Real-world Multi-Contributor -> Massive Audience Fanout & Work-Stealing Lab
//! (`contrib-tx`, `aud-rx`, `server-mio`, `server-uring`).
//!
//! 100% wire-compatible and AES-256-GCM / Hybrid X25519+ML-KEM-768 compatible with
//! `experiments/blood/fanout_lab.blood`.
//!
//! The tokio comparison server (`server-tokio`) is a crate of its own outside
//! this workspace, `tools/fanout-tokio`, so that nothing here depends on
//! tokio. It includes this file; what it uses is `pub(crate)`.

use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use wavey_rt_core::crypto::{hybrid_encapsulate, HybridKeypair, MLKEM768_CT_LEN, MLKEM768_EK_LEN};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{
    DeliveredPacket, DeliveryMode, FecMode, FeedbackMode, Priority, RepairTiming, Session, SessionConfig,
    SessionCrypto, SharedPayload, DEFAULT_MTU_PAYLOAD as MTU,
};
#[cfg(unix)]
use wavey_rt_mio::os::libc::lab as libc;
#[cfg(target_os = "linux")]
use wavey_rt_mio::os::thread::CpuSet;
use wavey_rt_mio::os::udp::{self, Buffer};
#[cfg(target_os = "linux")]
use wavey_rt_mio::uring;
use wavey_rt_mio::{
    poll_deadline, Events, FeedbackWait, Interest, Poll, RecvBatch, Token, Waiter, Waker,
};

#[path = "fanout/held.rs"]
mod held;
use held::{HeldTrains, Hold};
#[path = "fanout/ring_hold.rs"]
mod ring_hold;

pub(crate) const SOCK_BUF_CONTRIB: usize = 8 * 1024 * 1024;
pub(crate) const SOCK_BUF_VIEWER: usize = 128 * 1024;
const MAX_GSO_BYTES: usize = 48_000;
pub(crate) const CHURN_JOIN_MAGIC: [u8; 4] = *b"WVJN";
const CHURN_ACK_MAGIC: [u8; 4] = *b"WVJA";
pub(crate) const CHURN_JOIN_LEN: usize = 8 + 32 + MLKEM768_EK_LEN; // 1,224 B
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
pub(crate) struct FanoutBatch {
    contrib_id: usize,
    frags: Vec<FanoutFrag>,
    /// Shard threads make one `SharedPayload` handle each from this, so the
    /// reference counting of their sessions stays on a cache line only that
    /// thread writes.
    pub(crate) bytes: Arc<[u8]>,
    /// `--serve-stats 1` only.
    serve: Option<ServeClock>,
}

/// Measures how long a batch takes from ingest to the last of its viewers.
struct ServeClock {
    /// When the ingest thread took the datagrams that completed the batch.
    born_us: u64,
    /// Viewers it has not been sent to yet.
    left: AtomicU32,
}

impl FanoutBatch {
    /// `n` more viewers have been sent this batch: it is with the kernel.
    /// Whoever says so last knows how long it took.
    #[inline]
    fn served(&self, n: u32, t0: Instant, fan_us: &mut Vec<u32>) {
        if let Some(clock) = &self.serve {
            if clock.left.fetch_sub(n, Ordering::Relaxed) == n {
                fan_us.push((t0.elapsed().as_micros() as u64).saturating_sub(clock.born_us) as u32);
            }
        }
    }

    /// Queues every fragment on `sess` by reference to `payload` (a handle
    /// to this batch's bytes). Returns how many the session refused.
    #[inline]
    pub(crate) fn enqueue(&self, sess: &mut Session, now_us: u64, payload: &SharedPayload) -> u64 {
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
pub(crate) struct BatchBuilder {
    bytes: Vec<u8>,
    frags: Vec<FanoutFrag>,
    /// For the next batch: see [`ServeClock`].
    serve: Option<ServeClock>,
}

impl BatchBuilder {
    pub(crate) fn new() -> Self {
        Self { bytes: Vec::with_capacity(64 * 1024), frags: Vec::new(), serve: None }
    }

    #[inline]
    pub(crate) fn push(&mut self, pkt: DeliveredPacket, data: &[u8]) {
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

    /// The batch collected so far, or `None` if there is nothing in it.
    pub(crate) fn take(&mut self, contrib_id: usize) -> Option<Arc<FanoutBatch>> {
        if self.frags.is_empty() {
            return None;
        }
        let bytes: Arc<[u8]> = Arc::from(&self.bytes[..]);
        self.bytes.clear();
        Some(Arc::new(FanoutBatch { contrib_id, frags: std::mem::take(&mut self.frags), bytes, serve: self.serve.take() }))
    }
}

#[derive(Clone)]
pub(crate) struct ViewerSpec {
    pub(crate) id: usize,
    pub(crate) addr: SocketAddr,
    pub(crate) rtt_ms: u64,
    pub(crate) lat_ms: u64,
    pub(crate) contrib_id: usize,
}

pub(crate) fn arg_str(args: &[String], flag: &str, def: &str) -> String {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| def.to_string())
}

pub(crate) fn arg_u64(args: &[String], flag: &str, def: u64) -> u64 {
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

pub(crate) fn parse_mode(s: &str) -> DeliveryMode {
    match s {
        "immediate" => DeliveryMode::Immediate,
        "auto" => DeliveryMode::Auto,
        _ => DeliveryMode::Tsbpd,
    }
}

/// `steady` or `on-change`.
fn parse_feedback(s: &str) -> FeedbackMode {
    match s {
        "steady" => FeedbackMode::Steady,
        "on-change" => FeedbackMode::OnChange,
        other => panic!("feedback steady|on-change, not {other}"),
    }
}

/// `--distances RTT:LATENCY,...` (ms): viewer `v` of `contribs` streams gets
/// entry `v / contribs % entries`, so every stream and every shard serves
/// viewers of all distances. Server and aud-rx need the same list, and the
/// network has to be shaped to match.
fn parse_distances(args: &[String]) -> Vec<(u64, u64)> {
    arg_str(args, "--distances", "")
        .split(',')
        .filter_map(|e| e.split_once(':'))
        .map(|(r, l)| (r.parse().expect("rtt"), l.parse().expect("latency")))
        .collect()
}

fn distance_of(list: &[(u64, u64)], vid: usize, contribs: usize) -> Option<(u64, u64)> {
    list.get((vid / contribs.max(1)) % list.len().max(1)).copied()
}

pub(crate) fn parse_fec(s: &str) -> FecMode {
    match s {
        "off" => FecMode::Off,
        _ => FecMode::Adaptive,
    }
}

#[inline]
pub(crate) fn make_contrib_crypto(contrib_id: usize, is_tx: bool, enabled: bool) -> Option<SessionCrypto> {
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
pub(crate) fn make_viewer_crypto(viewer_id: usize, is_server_tx: bool, enabled: bool) -> Option<SessionCrypto> {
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

/// Microseconds of the wall clock. With `--delay-stats 1` contrib-tx stamps
/// its fragments with it instead of the time since its own start, so that
/// aud-rx, given the same option, can tell how old a frame is and not only
/// how much its age varies.
fn wall_us() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64)
}

/// `v[p%]` of a sorted list of microseconds, in ms.
fn pct_ms(v: &[i64], p: usize) -> f64 {
    v.get((v.len() * p / 100).min(v.len().saturating_sub(1))).map_or(0.0, |&us| us as f64 / 1000.0)
}

/// One steady viewer's completed frame, for aud-rx's `--delay-stats 1`.
#[derive(Clone, Copy)]
struct FrameDone {
    contrib: u32,
    frame: u32,
    /// When the viewer had the whole frame, on aud-rx's clock.
    done_us: u64,
    /// That time minus the contributor's stamp, both on the wall clock.
    delay_us: i64,
}

/// One viewer in `--dump`'s file.
struct DumpRow {
    vid: u32,
    /// Reports sent, duplicates, packets given up, packets from repairs.
    counts: [u32; 4],
    /// Per frame the contributor's stamp and when the viewer had all of it,
    /// both on the wall clock (µs); 0 for never.
    frames: Vec<(i64, i64)>,
}

/// Little-endian: viewers and frames (u32), aud-rx's start on the wall clock
/// (i64), then for each viewer its id and four counts (u32) and two i64 for
/// each frame.
fn write_dump(path: &str, frames: usize, t0_wall_us: i64, rows: &[DumpRow]) -> io::Result<()> {
    let mut out = Vec::with_capacity(16 + rows.len() * (20 + frames * 16));
    out.extend((rows.len() as u32).to_le_bytes());
    out.extend((frames as u32).to_le_bytes());
    out.extend(t0_wall_us.to_le_bytes());
    for r in rows {
        out.extend(r.vid.to_le_bytes());
        r.counts.iter().for_each(|c| out.extend(c.to_le_bytes()));
        for (stamp, done) in &r.frames {
            out.extend(stamp.to_le_bytes());
            out.extend(done.to_le_bytes());
        }
    }
    fs::write(path, out)
}

/// The fields `--delay-stats 1` adds to aud-rx's line, over its steady
/// viewers. The wait figures of the line leave out each viewer's own minimum
/// delay, so a viewer that is always served last looks as good as one that
/// is always served first; these show the difference:
///
/// - `delay_*`: from the contributor's stamp to the whole frame at the
///   viewer. Needs `--delay-stats 1` at contrib-tx too. Between hosts it
///   includes the offset of their clocks: compare runs, do not read it as a
///   latency.
/// - `behind_*`: how long after the first of this host's viewers of the same
///   stream a viewer had the frame (one clock, no stamp).
/// - `last_*`: the same for the last viewer of every frame.
///
/// `each_frame` (`--delay-stats 2`) adds `frames`: per stream and frame the
/// first, the median and the last viewer's delay in µs. A frame that is late
/// for its first viewer already was late before the server had it.
fn delay_stats_json(mut dones: Vec<FrameDone>, each_frame: bool) -> String {
    let mut delay: Vec<i64> = dones.iter().map(|d| d.delay_us).collect();
    delay.sort_unstable();
    dones.sort_unstable_by_key(|d| (d.contrib, d.frame, d.done_us));
    let (mut behind, mut last) = (Vec::with_capacity(dones.len()), Vec::new());
    let mut frames = Vec::new();
    let mut first_delay = Vec::new();
    for same_frame in dones.chunk_by(|a, b| (a.contrib, a.frame) == (b.contrib, b.frame)) {
        let first = same_frame[0].done_us;
        first_delay.push(same_frame[0].delay_us);
        behind.extend(same_frame.iter().map(|d| (d.done_us - first) as i64));
        last.extend(behind.last().copied());
        if each_frame {
            let [first, mid, last] = [0, same_frame.len() / 2, same_frame.len() - 1].map(|i| same_frame[i].delay_us);
            frames.push(format!("[{},{},{first},{mid},{last}]", same_frame[0].contrib, same_frame[0].frame));
        }
    }
    let frames = if each_frame { format!(",\"frames\":[{}]", frames.join(",")) } else { String::new() };
    behind.sort_unstable();
    last.sort_unstable();
    first_delay.sort_unstable();
    format!(
        "\"delay_p50_ms\":{:.3},\"delay_p95_ms\":{:.3},\"delay_p99_ms\":{:.3},\"behind_p50_ms\":{:.3},\"behind_p95_ms\":{:.3},\"behind_p99_ms\":{:.3},\"last_p50_ms\":{:.3},\"last_p95_ms\":{:.3},\"first_p50_ms\":{:.3},\"first_p95_ms\":{:.3}{frames}",
        pct_ms(&delay, 50),
        pct_ms(&delay, 95),
        pct_ms(&delay, 99),
        pct_ms(&behind, 50),
        pct_ms(&behind, 95),
        pct_ms(&behind, 99),
        pct_ms(&last, 50),
        pct_ms(&last, 95),
        pct_ms(&first_delay, 50),
        pct_ms(&first_delay, 95),
    )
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

pub(crate) struct ProcUsage {
    pub(crate) user_ms: f64,
    pub(crate) sys_ms: f64,
    pub(crate) rss_mb: f64,
    pub(crate) vol_ctx: u64,
    pub(crate) invol_ctx: u64,
}

pub(crate) fn read_proc_usage() -> ProcUsage {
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

pub(crate) fn thread_cpu_ms() -> f64 {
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

pub(crate) fn bind_std_udp(addr: SocketAddr, buf_sz: usize) -> UdpSocket {
    let prepare = |sock: &UdpSocket| {
        #[cfg(unix)]
        let _ = udp::set_option(sock, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1);
        for which in [Buffer::Receive, Buffer::Send] {
            for sz in [buf_sz, 4 * 1024 * 1024, 1024 * 1024, 256 * 1024] {
                if sz <= buf_sz && udp::set_buffer_size(sock, which, sz).is_ok() {
                    break;
                }
            }
        }
    };
    udp::bind(addr, prepare).expect("bind")
}

pub(crate) fn bind_connected_std_udp(peer: SocketAddr, buf_sz: usize) -> UdpSocket {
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
/// with zero `setsockopt` syscalls. Works on any non-blocking UDP socket.
#[cfg(target_os = "linux")]
pub(crate) fn send_fd_gso(fd: std::os::fd::RawFd, buf: &[u8], seg_len: usize, n_pkts: usize) -> io::Result<usize> {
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
    msg.msg_controllen = libc::CMSG_SPACE(2) as _;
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
pub(crate) fn send_fd_gso(fd: std::os::fd::RawFd, buf: &[u8], _seg_len: usize, _n_pkts: usize) -> io::Result<usize> {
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

pub(crate) struct GsoFlusher {
    /// Where the trains are built, and what is held of them.
    out: HeldTrains,
    /// The last `flush_fd` stopped because it had sent `max_pkts`, not
    /// because the session had nothing more for this instant or a send
    /// failed: the session may hold more. Its pacer says when
    /// (`Session::next_timeout_us`); a caller that does not come back then
    /// leaves the rest to its next timer sweep.
    capped: bool,
    /// No train is longer than this (`--max-train`).
    max_train: usize,
}

impl GsoFlusher {
    /// Every train leaves as soon as it is built.
    pub(crate) fn new() -> Self {
        Self::holding(Hold::NONE)
    }

    /// Trains may wait for each other: the caller ends every round of
    /// flushes with `out.release()`.
    fn holding(hold: Hold) -> Self {
        Self { out: HeldTrains::new(hold), capped: false, max_train: MAX_GSO_BYTES }
    }

    /// Sends (or holds, see [`GsoFlusher::holding`]) what `sess` has for
    /// this instant, at most `max_pkts` datagrams, and stops at a train the
    /// kernel refuses. Returns datagrams and bytes; those of a held train
    /// count although the kernel may still refuse it (`HeldTrains::refused`).
    pub(crate) fn flush_fd(
        &mut self,
        sess: &mut Session,
        now_us: u64,
        fd: std::os::fd::RawFd,
        use_gso: bool,
        max_pkts: usize,
    ) -> (u64, u64) {
        let mut tot_pkts = 0u64;
        let mut tot_bytes = 0u64;
        self.capped = false;
        if !use_gso || !cfg!(target_os = "linux") {
            let asks = self.out.has_refused(fd);
            for _ in 0..max_pkts {
                let Some((_, wlen)) = sess.poll_transmit(now_us, self.out.slot(0)) else {
                    if asks && tot_pkts > 0 {
                        self.out.forgive(fd);
                    }
                    return (tot_pkts, tot_bytes);
                };
                if self.out.push_datagram(fd, wlen, !asks).is_err() {
                    return (tot_pkts, tot_bytes);
                }
                tot_pkts += 1;
                tot_bytes += wlen as u64;
                if !asks && self.out.has_refused(fd) {
                    return (tot_pkts, tot_bytes);
                }
            }
            if asks {
                self.out.forgive(fd);
            }
            self.capped = max_pkts > 0;
            return (tot_pkts, tot_bytes);
        }

        let mut pos = 0usize;
        let mut seg_len = 0usize;
        let mut batch_pkts = 0usize;
        let mut rem = max_pkts;
        let mut drained = false;
        while rem > 0 {
            if pos + MAX_DATAGRAM_LEN > self.max_train && batch_pkts > 0 {
                if self.out.push(fd, pos, seg_len, batch_pkts, 0).is_err() {
                    return (tot_pkts, tot_bytes);
                }
                tot_pkts += batch_pkts as u64;
                tot_bytes += pos as u64;
                pos = 0;
                seg_len = 0;
                batch_pkts = 0;
                continue;
            }
            let Some((_, wlen)) = sess.poll_transmit(now_us, self.out.slot(pos)) else {
                drained = true;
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
                if self.out.push(fd, pos, seg_len, batch_pkts, 0).is_err() {
                    return (tot_pkts, tot_bytes);
                }
                tot_pkts += batch_pkts as u64;
                tot_bytes += pos as u64;
                pos = 0;
                seg_len = 0;
                batch_pkts = 0;
            } else {
                if self.out.push(fd, pos, seg_len, batch_pkts, wlen).is_err() {
                    return (tot_pkts, tot_bytes);
                }
                tot_pkts += batch_pkts as u64;
                tot_bytes += pos as u64;
                seg_len = wlen;
                pos = wlen;
                batch_pkts = 1;
            }
        }
        if batch_pkts > 0 {
            if self.out.push(fd, pos, seg_len, batch_pkts, 0).is_ok() {
                tot_pkts += batch_pkts as u64;
                tot_bytes += pos as u64;
            } else {
                return (tot_pkts, tot_bytes);
            }
        }
        self.capped = !drained && max_pkts > 0;
        (tot_pkts, tot_bytes)
    }
}

pub(crate) fn make_session(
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
    let default = (FeedbackMode::default(), RepairTiming::default());
    make_session_with(default, conn_id, rtt_ms, lat_ms, ring_slots, fec_win, mode, fec, crypto, prealloc_tx, prealloc_rx)
}

/// `--repairs spread|frame-end`.
fn parse_repairs(args: &[String]) -> RepairTiming {
    match arg_str(args, "--repairs", "spread").as_str() {
        "spread" => RepairTiming::Spread,
        "frame-end" => RepairTiming::FrameEnd,
        other => panic!("--repairs spread|frame-end, not {other}"),
    }
}

/// [`make_session`] with a choice of when it reports what it received
/// (`--feedback`) and of where the repairs of a frame go (`--repairs`).
fn make_session_with(
    (feedback, repair_timing): (FeedbackMode, RepairTiming),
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
    cfg.feedback = feedback;
    cfg.repair_timing = repair_timing;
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

/// The server's session for a viewer. It sends from the shared batches only,
/// so it is prepared without the payload chunks a copying sender needs
/// (368 KiB): harmless in a session built at the start, whose chunks are
/// fresh pages nobody touches, but one built at a re-key gets memory a
/// replaced session has used, has to clear it, and keeps it resident.
#[allow(dead_code)] // tools/fanout-tokio
pub(crate) fn make_viewer_session(
    v: &ViewerSpec,
    ring_slots: usize,
    fec_win: u16,
    mode: DeliveryMode,
    fec: FecMode,
    crypto: Option<SessionCrypto>,
) -> Session {
    make_viewer_session_with(RepairTiming::default(), v, ring_slots, fec_win, mode, fec, crypto)
}

/// [`make_viewer_session`] with a choice of where the repairs go.
fn make_viewer_session_with(
    repairs: RepairTiming,
    v: &ViewerSpec,
    ring_slots: usize,
    fec_win: u16,
    mode: DeliveryMode,
    fec: FecMode,
    crypto: Option<SessionCrypto>,
) -> Session {
    let how = (FeedbackMode::default(), repairs);
    let mut s = make_session_with(how, (10_000 + v.id) as u32, v.rtt_ms, v.lat_ms, ring_slots, fec_win, mode, fec, crypto, false, false);
    s.prealloc_tx_shared();
    s
}

pub(crate) fn parse_aud_groups(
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

/// The answer to a viewer's last re-key, kept in case the viewer asks again.
/// A viewer repeats its WVJN after 80 ms without an answer, so at a round
/// trip above that (or behind a busy server) the repeat arrives when the new
/// session is already in place. It must get the same WVJA again (the first
/// may have been lost): a second key exchange would give the server keys the
/// viewer never takes, because it has used the first WVJA and ignores the
/// next, and it could read nothing until its next re-key.
pub(crate) struct JoinAnswer {
    client_x: [u8; 32],
    pub(crate) wvja: [u8; CHURN_ACK_LEN],
}

impl JoinAnswer {
    pub(crate) fn new(client_x: &[u8; 32], viewer_id: usize, srv_x: &[u8; 32], ct: &[u8; MLKEM768_CT_LEN]) -> Box<Self> {
        let mut a = Box::new(Self { client_x: *client_x, wvja: [0; CHURN_ACK_LEN] });
        a.wvja[0..4].copy_from_slice(&CHURN_ACK_MAGIC);
        a.wvja[4..8].copy_from_slice(&(viewer_id as u32).to_le_bytes());
        a.wvja[8..40].copy_from_slice(srv_x);
        a.wvja[40..40 + MLKEM768_CT_LEN].copy_from_slice(ct);
        a
    }

    /// Whether the WVJN `d` asks for what this answers. The key names the
    /// request: a viewer makes a new pair for every re-key.
    #[inline]
    pub(crate) fn answers(&self, d: &[u8]) -> bool {
        d[8..40] == self.client_x
    }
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
    let delay_stats = arg_u64(args, "--delay-stats", 0) != 0;
    // Frames of this many bytes, one datagram each, instead of a multiple of
    // a full datagram as `--rate-mbps` asks for: an audio frame, say.
    let frame_bytes = arg_u64(args, "--frame-bytes", 0) as usize;
    assert!(frame_bytes == 0 || (20..=MTU).contains(&frame_bytes), "--frame-bytes: 20 to {MTU}");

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
                    poll.registry().register(&std_s, Token(i), Interest::READABLE).unwrap();
                    socks.push(std_s);
                    let crypto = make_contrib_crypto(c, true, encrypt);
                    sessions.push(make_session((100 + c) as u32, rtt_ms, lat_ms, ring_slots, fec_win, mode, fec, crypto, true, false));
                    let r = if contrib_is_heavy(c, contribs, heavy_viewers) {
                        rate_mbps * heavy_mult
                    } else {
                        rate_mbps
                    };
                    let fb = ((r * 1_000_000.0 / 8.0 / fps as f64) as usize).max(MTU);
                    fbytes.push(if frame_bytes > 0 { frame_bytes } else { (fb + MTU - 1) / MTU * MTU });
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
                            let fcnt = fb.div_ceil(MTU) as u16;
                            let mut payload = vec![0u8; fb];
                            let stamp_us = if delay_stats { wall_us() } else { now_us };
                            for fi in 0..fcnt as usize {
                                stamp_frag(&mut payload[fi * MTU..fb.min((fi + 1) * MTU)], fid, fi as u16, fcnt, c as u32, stamp_us);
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
    // All of them ask in the same instant instead of one after the other.
    let churn_align = arg_u64(args, "--churn-align", 0) != 0;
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
    let delay_stats = arg_u64(args, "--delay-stats", 0) != 0;
    // Leave the first frames out of them: contributors start unevenly.
    let delay_skip = arg_u64(args, "--delay-skip-ms", 0) * fps / 1_000;
    // Leave the first frames out of `jit_*` and `late_frames`: until the first
    // reports are back the server knows of no loss.
    let jit_skip = arg_u64(args, "--jit-skip-ms", 0) * fps / 1_000;
    // When the viewers report to the server.
    let feedback = parse_feedback(&arg_str(args, "--feedback", "steady"));
    let distances = parse_distances(args);
    // A burst of loss that hits every viewer at once: what they receive (and,
    // with `--blackout-both 1`, what they send) in the first `--blackout-ms`
    // of every `--blackout-every-ms`, counted from `--blackout-from-ms`, is
    // thrown away.
    let blackout_us = arg_u64(args, "--blackout-ms", 0) * 1_000;
    let blackout_every_us = arg_u64(args, "--blackout-every-ms", 500).max(1) * 1_000;
    let blackout_from_us = arg_u64(args, "--blackout-from-ms", 0) * 1_000;
    let blackout_until_us = arg_u64(args, "--blackout-until-ms", 1 << 40) * 1_000;
    let blackout_both = arg_u64(args, "--blackout-both", 0) != 0;
    let dark = move |us: u64| {
        blackout_us != 0 && us >= blackout_from_us && us < blackout_until_us && (us - blackout_from_us) % blackout_every_us < blackout_us
    };
    // `--dump FILE`: when each viewer had each frame, see `write_dump`.
    let dump = arg_str(args, "--dump", "");
    let repairs = parse_repairs(args);
    // Take the server's GSO trains from the kernel whole (Linux 5.0+).
    let gro = arg_u64(args, "--gro", 1) != 0;

    let total_frames = (fps * secs) as usize;
    let u0 = read_proc_usage();
    let t0 = Instant::now();
    let t0_wall_us = wall_us() as i64;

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
        pkts_dup: u64,
        feedback_sent: u64,
        churn_joins: u64,
        churn_asks: u64,
        steady_jits: Vec<u64>,
        heavy_jits: Vec<u64>,
        all_jits: Vec<u64>,
        /// Frames from `--jit-skip-ms` on that never were whole.
        settled_lost: u64,
        join_lats_us: Vec<u64>,
        first_frame_us: Vec<u64>,
        dones: Vec<FrameDone>,
        rows: Vec<DumpRow>,
    }

    let distances = &distances;
    let want_rows = !dump.is_empty();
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
                // The server's key in the last WVJA used: the same message
                // again answers a repeated WVJN, not the next one.
                let mut used_srv_x = vec![[0u8; 32]; n];
                let mut churn_joins = 0u64;
                let mut churn_asks = 0u64;
                let mut join_lats_us = Vec::new();
                // When a viewer asked that has the new session but no whole
                // frame from it yet, and how long those took that have one.
                let mut waiting_since: Vec<Option<u64>> = vec![None; n];
                let mut first_frame_us = Vec::new();

                for (k, &li) in locals.iter().enumerate() {
                    let vid = viewer_offset + li;
                    vids.push(vid);
                    let addr: SocketAddr = format!("{listen_ip}:{}", base_port + li as u16).parse().unwrap();
                    let std_s = bind_std_udp(addr, SOCK_BUF_VIEWER);
                    poll.registry().register(&std_s, Token(k), Interest::READABLE).unwrap();
                    socks.push(std_s);
                    let crypto = make_viewer_crypto(vid, false, encrypt);
                    let (rtt_ms, lat_ms) = distance_of(distances, vid, contribs).unwrap_or((rtt_ms, lat_ms));
                    sessions.push(make_session_with((feedback, repairs), (10_000 + vid) as u32, rtt_ms, lat_ms, ring_slots, fec_win, mode, fec, crypto, false, true));
                    exp_cid.push(viewer_sub(vid, contribs, heavy_viewers) as u32);
                    is_heavy.push(vid < heavy_viewers);
                    let ch = churn_viewers > 0 && li >= viewers.saturating_sub(churn_viewers);
                    is_churn.push(ch);
                    if ch {
                        let stagger_ms = if churn_align { 0 } else { (vid as u64 * 17) % churn_ms.max(50) };
                        next_churn_us[k] = 1_500_000 + stagger_ms * 1_000;
                    }
                }

                // One batch for all sockets of the thread: each is read until
                // it is empty.
                let mut rx = Box::new(RecvBatch::new());
                if gro {
                    for s in &socks {
                        rx.enable_gro(s);
                    }
                }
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
                        while let Ok(n) = rx.fill(&socks[k]) {
                            for i in 0..n {
                                if let Some((peer, d)) = rx.item_mut(i) {
                                    if dark(cur_us) {
                                        continue;
                                    }
                                    peers[k] = Some(peer);
                                    if d.len() >= CHURN_ACK_LEN && d[0..4] == CHURN_ACK_MAGIC {
                                        let srv_x: [u8; 32] = d[8..40].try_into().unwrap();
                                        if srv_x == used_srv_x[k] {
                                            continue;
                                        }
                                        if let Some((kp, start_us, _)) = pending_kp[k].take() {
                                            used_srv_x[k] = srv_x;
                                            let ct: [u8; MLKEM768_CT_LEN] = d[40..40 + MLKEM768_CT_LEN].try_into().unwrap();
                                            if let Some(new_c) = kp.decapsulate(&srv_x, &ct, None) {
                                                let crypto_opt = if encrypt { Some(new_c) } else { None };
                                                sessions[k] = make_session_with(
                                                    (feedback, repairs),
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
                                                waiting_since[k] = Some(start_us);
                                            }
                                        }
                                        continue;
                                    }
                                    sessions[k].on_datagram(cur_us, d);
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
                                                    first_frame_us.extend(waiting_since[k].take().map(|since| cur_us - since));
                                                }
                                            }
                                        } else {
                                            bad_stamps += 1;
                                        }
                                    }
                                }
                            }
                            if n == 0 || rx.drained() {
                                break;
                            }
                        }
                        if let Some(peer) = peers[k] {
                            while let Some((_, wlen)) = sessions[k].poll_transmit(cur_us, &mut tx_buf) {
                                if blackout_both && dark(cur_us) {
                                    continue;
                                }
                                let _ = socks[k].send_to(&tx_buf[..wlen], peer);
                            }
                        }
                    }
                    rx.trim();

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
                                        churn_asks += 1;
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
                                    if blackout_both && dark(cur_us) {
                                        continue;
                                    }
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
                                                first_frame_us.extend(waiting_since[k].take().map(|since| cur_us - since));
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
                    pkts_dup: 0,
                    feedback_sent: 0,
                    churn_joins,
                    churn_asks,
                    steady_jits: Vec::new(),
                    heavy_jits: Vec::new(),
                    all_jits: Vec::new(),
                    settled_lost: 0,
                    join_lats_us,
                    first_frame_us,
                    dones: Vec::new(),
                    rows: Vec::new(),
                };
                for k in 0..n {
                    let st = sessions[k].stats();
                    ws.fec_rec += st.pkts_fec_recovered;
                    ws.pkts_drop += st.pkts_dropped;
                    ws.pkts_dup += st.pkts_dup;
                    ws.feedback_sent += st.feedback_sent;
                    if want_rows {
                        ws.rows.push(DumpRow {
                            vid: vids[k] as u32,
                            counts: [st.feedback_sent, st.pkts_dup, st.pkts_dropped, st.pkts_fec_recovered].map(|c| c as u32),
                            frames: (0..total_frames)
                                .map(|f| {
                                    let whole = frame_exp[k][f] > 0 && frame_got[k][f] == frame_exp[k][f];
                                    (frame_sts[k][f] as i64, if whole { frame_done[k][f] as i64 + t0_wall_us } else { 0 })
                                })
                                .collect(),
                        });
                    }
                    let mut deltas = Vec::new();
                    let mut min_d = i64::MAX;
                    let mut ok_k = 0u64;
                    for f in 0..total_frames {
                        if frame_exp[k][f] > 0 && frame_got[k][f] == frame_exp[k][f] {
                            ok_k += 1;
                            let d = frame_done[k][f] as i64 - frame_sts[k][f] as i64;
                            if f as u64 >= jit_skip {
                                deltas.push(d);
                            }
                            min_d = min_d.min(d);
                            if delay_stats && !is_churn[k] && f as u64 >= delay_skip {
                                ws.dones.push(FrameDone { contrib: exp_cid[k], frame: f as u32, done_us: frame_done[k][f], delay_us: d + t0_wall_us });
                            }
                        } else if f as u64 >= jit_skip {
                            ws.settled_lost += 1;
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
    let mut pkts_dup = 0u64;
    let mut feedback_sent = 0u64;
    let mut churn_joins = 0u64;
    let mut churn_asks = 0u64;
    let mut first_frames = Vec::new();
    let mut all_jits = Vec::new();
    let mut settled_lost = 0u64;
    let mut steady_jits = Vec::new();
    let mut heavy_jits = Vec::new();
    let mut join_lats = Vec::new();
    let mut dones = Vec::new();
    let mut rows = Vec::new();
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
        pkts_dup += w.pkts_dup;
        feedback_sent += w.feedback_sent;
        churn_joins += w.churn_joins;
        churn_asks += w.churn_asks;
        first_frames.extend(w.first_frame_us);
        all_jits.extend(w.all_jits);
        settled_lost += w.settled_lost;
        steady_jits.extend(w.steady_jits);
        heavy_jits.extend(w.heavy_jits);
        join_lats.extend(w.join_lats_us);
        dones.extend(w.dones);
        rows.extend(w.rows);
    }
    if !dump.is_empty() {
        write_dump(&dump, total_frames, t0_wall_us, &rows).expect("--dump");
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
    // Frames that came more than half the time between two frames later than
    // the viewer's quickest one.
    let late = all_jits.iter().filter(|&&j| j > 500_000 / fps.max(1)).count();
    let (join_p50, first_p50, first_p99) = (pct(&mut join_lats, 50), pct(&mut first_frames, 50), pct(&mut first_frames, 99));
    let delay_json = if delay_stats { format!(",{}", delay_stats_json(dones, arg_u64(args, "--delay-stats", 0) > 1)) } else { String::new() };
    format!(
        "{{\"role\":\"aud-rx\",\"viewers\":{viewers},\"frames_total\":{all_tot},\"frames_ok\":{all_ok},\"frames_bad\":{},\"steady_frames_total\":{steady_tot},\"steady_frames_ok\":{steady_ok},\"steady_frames_bad\":{},\"steady_jit_p99_ms\":{steady_p99:.3},\"heavy_frames_total\":{heavy_tot},\"heavy_frames_ok\":{heavy_ok},\"heavy_jit_p99_ms\":{heavy_p99:.3},\"bad_stamps\":{bad_stamps},\"pkts_fec_recovered\":{fec_rec},\"pkts_dropped\":{pkts_drop},\"pkts_dup\":{pkts_dup},\"feedback_sent\":{feedback_sent},\"churn_joins\":{churn_joins},\"churn_join_p99_ms\":{join_p99:.3},\"churn_asks\":{churn_asks},\"churn_join_p50_ms\":{join_p50:.3},\"churn_first_frames\":{},\"churn_first_frame_p50_ms\":{first_p50:.3},\"churn_first_frame_p99_ms\":{first_p99:.3},\"jit_p50_ms\":{p50:.3},\"jit_p95_ms\":{p95:.3},\"jit_p99_ms\":{p99:.3},\"jit_max_ms\":{pmax:.3},\"late_frames\":{late},\"settled_frames\":{},\"settled_lost\":{settled_lost},\"wall_s\":{wall_s:.3},\"cpu_ms\":{:.1},\"rss_mb\":{:.2}{delay_json}}}",
        all_tot.saturating_sub(all_ok),
        steady_tot.saturating_sub(steady_ok),
        first_frames.len(),
        all_jits.len() as u64 + settled_lost,
        (u1.user_ms + u1.sys_ms) - (u0.user_ms + u0.sys_ms),
        u1.rss_mb
    )
}

// =============================================================================
// 3. RUST `mio` THREAD-PER-CORE SHARDED FANOUT SERVER (`server-mio`)
// =============================================================================

/// Command-line options of the sharded server.
struct ServerOpts {
    listen_ip: String,
    contrib_base: u16,
    contribs: usize,
    shard_mode: String,
    workers: usize,
    secs: u64,
    contrib_rtt: u64,
    contrib_lat: u64,
    /// `--contrib-feedback steady|on-change`: when the server reports to its
    /// contributors.
    contrib_feedback: FeedbackMode,
    fec_win: u16,
    ring_slots: usize,
    mode: DeliveryMode,
    fec: FecMode,
    /// Where the repairs of a frame go.
    repairs: RepairTiming,
    encrypt: bool,
    use_gso: bool,
    /// `--max-train N` (`server-mio` only): a GSO train has at most N bytes.
    /// For a server with a rate limit on its own card: a `tbf` cuts a train
    /// that is longer than its burst into single packets, which costs the
    /// viewers more than shorter trains cost the server.
    max_train: usize,
    /// `--continue-capped 1`: a flush that stops at its packet cap is
    /// continued as soon as the session's pacer allows (see
    /// [`ShardState::mark_cont`]). Off by default, by measurement: with it
    /// a frame of more than 64 packets leaves in about 0.1 ms instead of
    /// trickling out 32 packets per 2 ms sweep, but the lab's sessions are
    /// paced at 32 Gbit/s (not at all, in effect) and its viewers have
    /// 128 KB receive buffers, so the old trickle was the only pacing a
    /// large frame had. On VM loopback (4 interleaved runs, quiet machine)
    /// 100-packet frames arrived sooner with it (wait p95 6.7-7.3 ms ->
    /// 4.5-6.6 ms) and 304-packet frames later (p99 26-32 ms -> 37-67 ms:
    /// they overflow the viewer sockets); on a busy machine frames were
    /// lost at both sizes. Turn it on together with a real pacing rate.
    continue_capped: bool,
    /// `--join-workers N` (default [`default_join_workers`]): threads that
    /// do the key exchange for a viewer that re-keys (WVJN). They sleep
    /// while nobody does. `0` does it in the shard loop, as it was.
    join_workers: usize,
    /// `--uring-sock shared|connected` (server-uring; default `shared`):
    /// one unconnected socket per shard that names the viewer in every
    /// send and finds it by connection id on receive, or a connected
    /// socket per viewer as server-mio has. Shared needs fewer loop turns
    /// and syscalls (1,024 viewers, 8 shards: 450k syscalls against 527k)
    /// and one descriptor per shard. Shard CPU is level on x86-64 (Zen 3);
    /// the 8% measured on an aarch64 VM did not show there. See
    /// `shard_uring` for what each costs elsewhere.
    uring_shared_sock: bool,
    /// `--hold-trains N`, `--hold-kb N`, `--hold-pkts N` (default
    /// [`DEFAULT_HOLD`]): how many trains, for different viewers, or kB of
    /// them a shard may build before it sends them, back to back
    /// (`fanout/held.rs` says what that is good for), and of how many
    /// datagrams a train that waits may be. server-uring then also makes one
    /// `io_uring_enter` for them all.
    /// `--hold-trains 1` sends every train as soon as it is built. The older
    /// `--uring-batch-kb N` limits the kB alone, for both servers.
    hold: Hold,
    /// The same for server-uring, whose defaults depend on the number of
    /// shards (`fanout/ring_hold.rs`).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ring_hold: Hold,
    /// `--uring-arena-kb N` (server-uring; default 256, the ring's own):
    /// the ring's send memory, the upper bound on what can be queued
    /// between two submits whatever `--hold-kb` says.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    uring_arena_kb: usize,
    /// `--no-uring 1` (server-uring): serve with server-mio's epoll path
    /// as if the kernel had no usable io_uring.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    no_uring: bool,
    /// `--serve-stats 1`: report how long batches take from the ingest
    /// thread until they are with the kernel for the last of their viewers
    /// (`fan_*`), on the server's own clock. A flush that stops at its packet
    /// cap counts as sent. Costs an atomic per batch and shard and a clock
    /// reading; on server-uring also an `io_uring_enter` per turn that
    /// has something to send (in `mid_submits`), because a submit that waits as
    /// well does not say when the sending was done.
    serve_stats: bool,
    /// `--pin 1` (Linux): shard `w` runs on the `w`-th processor the process
    /// may use and nowhere else (`pinned_cpus`). For measuring, not a
    /// recommendation. Left to the kernel, shards spend time ready to run but
    /// waiting for a processor while others are idle; at low load on processors
    /// nothing else used, pinning took most of that away and shortened
    /// `fan_p95_ms`. The ingest and join threads are not pinned: they wait
    /// longer then, and a shard they get in the way of cannot go elsewhere.
    /// Whether that costs frames in overload is open (runs disagree).
    pin: bool,
    /// `--feedback-wait-us N` (default 0: off): feedback does not wake a
    /// shard; it is read when the shard wakes for a batch, a finished key
    /// exchange or its sweep, and after N µs at the latest. Only while
    /// enough of it comes in ([`FeedbackWait`]).
    feedback_wait_us: u32,
}

/// The processors the calling thread may run on (none where the platform
/// does not say).
fn allowed_cpus() -> Vec<usize> {
    #[cfg(target_os = "linux")]
    if let Ok(may) = CpuSet::of(0) {
        return may.iter().collect();
    }
    Vec::new()
}

/// Keeps the calling thread, shard `w`, on the `w`-th processor (going round)
/// that it may run on. Returns where the kernel says it now runs.
fn pin_shard(w: usize) -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let cpus = allowed_cpus();
        let cpu = *cpus.get(w % cpus.len().max(1))?;
        let _ = CpuSet::one(cpu)?.apply();
    }
    let on = allowed_cpus();
    if on.len() == 1 {
        return Some(on[0]);
    }
    eprintln!("server: shard {w} could not be pinned");
    None
}

/// `--join-workers` when the option is not given: one per four shards, at
/// least two (but no more than shards).
///
/// Too few leave the viewers that re-key waiting: a key exchange takes 0.12
/// ms, so 1,024 at once are 120 ms of work for one thread and 60 for two. Too
/// many take the cores the shards run on from the viewers that do not re-key,
/// and from the frames of those that do. Measured with 512 of
/// 1,024 viewers re-keying in the same instant, 8 shards and all peers on 8
/// cores (Zen 3, 6 runs; ms, range):
///
/// ```text
/// join threads     exchange in the shard (0)          1          2          4
/// others, p99                        1.5-3.8    1.3-1.8    1.4-2.0    3.1-6.6
/// join, p99                            33-45      63-91      41-51      33-44
/// ```
///
/// With cores to spare (peers on others, 4 shards) all four are level. When
/// all 1,024 ask at once two threads take longer than exchanges in 8 shards
/// (join p99 82 ms against 58), and a few viewers ask twice, which costs one
/// more WVJA; their frames wait 0.8 ms at p95 instead of 8.4. More than 8
/// shards have not been measured.
fn default_join_workers(shards: usize) -> usize {
    (shards / 4).max(2).min(shards)
}

/// `--shard-mode` when the option is not given.
const DEFAULT_SHARD_MODE: &str = "split";

/// `--hold-trains`, `--hold-kb` and `--hold-pkts` when the options are not
/// given: on Linux up to 32 trains or 8 kB, of one datagram each.
///
/// Many viewers of small frames, audio, gain from it. Measured between two
/// machines with virtio cards (8 shards, a frame to every viewer each 20 ms;
/// CPU of the whole server machine with its interrupts, against the server
/// that sent every train as built, 6 to 18 interleaved pairs, 95% intervals):
///
/// ```text
///                             server-mio         server-uring
/// 128 viewers, 160 bytes      -2.6% +- 1.1      -7.9% +- 3.1
/// 512 viewers, 160 bytes     -10.5% +- 2.3     -16.5% +- 1.4
/// 1,280 viewers, 160 bytes   -17.1% +- 2.0     -24.3% +- 2.8
/// 512 viewers, 1,398 bytes    -7.5% +- 2.1     -14.0% +- 1.9
/// ```
///
/// Over all viewers no case was later at the median, p95 or p99; with 1,280
/// the last viewer of a frame got it 0.24 and 0.64 ms sooner (median). The
/// first viewer pays for that: 0.02 ms at the median, and at p95 0.12 +-
/// 0.04 ms (server-mio) and 0.17 +- 0.04 ms (server-uring) with 1,280
/// viewers, 0.07 +- 0.02 ms with 512 on server-uring, nothing in the other
/// cases. One viewer alone: no difference. More than 32 trains gained
/// nothing more.
///
/// With `--gso 0` every datagram is a train of one, so those of video wait
/// too. 128 viewers of 4 Mbit/s: CPU -10% +- 6 and -20% +- 1, p99 0.12 +-
/// 0.10 and 0.57 +- 0.07 ms sooner, the first viewer no later.
///
/// Trains of several datagrams, video, leave at once. Held (`--hold-pkts 64
/// --hold-kb N`, N from 8 to 256, 512 and 1,280 viewers), they took
/// server-mio between 6% less and 5% more CPU, never clear of the noise. With
/// 48 kB they saved server-uring 13% to 15%, but came later: 0.06 +- 0.04 ms
/// for 512 viewers of 4 Mbit/s, 0.17 +- 0.11 ms for 1,280 of 3 Mbit/s, at the
/// median. An option where CPU matters more than a tenth of a millisecond.
/// (Larger labs did not confirm that they come later, so server-uring holds
/// them now: `fanout/ring_hold.rs`.)
///
/// Other platforms are not measured and hold nothing.
const DEFAULT_HOLD: Hold =
    if cfg!(target_os = "linux") { Hold { trains: 32, bytes: 8 << 10, pkts: 1 } } else { Hold::NONE };

/// Packets one flush may send after a batch or feedback, and from the
/// timer sweep. With `--continue-capped 1` a flush that stops at its cap
/// is continued when the session's pacer allows the next burst (see
/// [`ShardState::mark_cont`]); otherwise the next sweep carries on.
const FLUSH_CAP: usize = 64;
const SWEEP_FLUSH_CAP: usize = 32;
/// Period of the timer sweep (µs).
const SWEEP_US: u64 = 2_000;

/// What a shard reports when it ends.
#[derive(Default)]
pub(crate) struct ShardOut {
    wire_pkts: u64,
    wire_bytes: u64,
    handshakes: u64,
    cpu_ms: f64,
    /// Turns of the shard's loop.
    turns: u64,
    /// Datapath syscalls the shard thread issued (waits, receives, sends).
    syscalls: u64,
    /// Those of them that entered the io_uring or slept for it.
    ring_enters: u64,
    /// Fragments a viewer's full send ring refused.
    enq_full: u64,
    /// Sends the kernel refused.
    send_errors: u64,
    /// Re-key requests dropped because the join workers' queue was full
    /// (the viewer asks again after 80 ms). It has a slot per viewer, so
    /// anything but 0 is a bug.
    joins_refused: u64,
    /// Repeats of a re-key that was already answered: the viewer got its
    /// WVJA again.
    joins_repeated: u64,
    /// server-uring: submits in the middle of a turn: trains handed to
    /// the kernel before the turn's end (`--hold-trains`).
    mid_submits: u64,
    /// server-uring: of those, the ones a full send arena, slot pool or
    /// submission queue forced.
    full_submits: u64,
    /// server-uring, shared socket: datagrams that named no viewer of
    /// this shard.
    rx_unknown: u64,
    /// server-uring: `io_uring_enter` calls that failed (see `RingHealth`).
    ring_errors: u64,
    /// `--serve-stats 1`: µs from ingest to the last viewer of each batch
    /// whose last viewer this thread served.
    fan_us: Vec<u32>,
    /// `--pin 1`: the processor the thread was kept on.
    pinned: Option<usize>,
    /// `--feedback-wait-us`: waits that feedback could not end.
    closed_waits: u64,
    /// Of what the viewers' sessions sent: repairs ahead of any request,
    /// packets sent again, and coded answers to requests. (Without those of
    /// sessions that a re-key replaced.)
    extra: [u64; 3],
}

/// What `sessions` sent besides fresh packets, for [`ShardOut::extra`].
fn extra_sent(sessions: &[Session]) -> [u64; 3] {
    sessions.iter().map(|s| s.stats()).fold([0; 3], |a, s| {
        [a[0] + s.repairs_proactive_sent, a[1] + s.pkts_rexmit, a[2] + s.repairs_coded_arq_sent]
    })
}

/// What a shard thread is given.
pub(crate) struct ShardCtx {
    /// This shard's index.
    w: usize,
    viewers: Vec<ViewerSpec>,
    rx: mpsc::Receiver<Arc<FanoutBatch>>,
    wake: Arc<ShardWake>,
    /// To the join workers (`None`: key exchanges run in the shard loop).
    join_tx: Option<JoinTx>,
    /// Finished key exchanges for this shard's viewers.
    done_rx: mpsc::Receiver<JoinDone>,
    opts: Arc<ServerOpts>,
    stop: Arc<AtomicBool>,
    t0: Instant,
    end_us: u64,
}

/// The viewers of one shard and the bookkeeping of its loop. Owned by the
/// shard thread; nothing in it is shared.
struct ShardState {
    specs: Vec<ViewerSpec>,
    sessions: Vec<Session>,
    by_contrib: Vec<Vec<usize>>,
    /// Viewers to flush this turn (feedback arrived, or a flush to continue).
    dirty_q: VecDeque<usize>,
    in_dirty: Vec<bool>,
    /// Viewers whose flush stopped at its cap, and when each is to be
    /// flushed again (`cont_min_us`: the earliest of those times).
    cont_q: Vec<usize>,
    in_cont: Vec<bool>,
    cont_due: Vec<u64>,
    cont_min_us: u64,
    /// The turn in which a viewer was last flushed with a batch.
    flushed_at: Vec<u64>,
    /// Batches taken from the channel and not yet sent.
    pend: Vec<Arc<FanoutBatch>>,
    /// `pend` by contributor, each batch with this shard's handle to its
    /// bytes, for the duration of one turn.
    staged: Vec<Vec<(SharedPayload, Arc<FanoutBatch>)>>,
    staged_c: Vec<usize>,
    /// A re-key of this viewer is with a join worker: its repeats are ignored.
    join_pending: Vec<bool>,
    /// Finished key exchanges waiting to be installed.
    joins_done: Vec<JoinDone>,
    /// The answer to each viewer's last re-key, for its repeats.
    answered: Vec<Option<Box<JoinAnswer>>>,
    /// Viewers to send their `answered` WVJA this turn.
    answers_due: Vec<usize>,
    out: ShardOut,
}

impl ShardState {
    fn new(specs: Vec<ViewerSpec>, o: &ServerOpts) -> Self {
        let n = specs.len();
        let mut sessions = Vec::with_capacity(n);
        let mut by_contrib: Vec<Vec<usize>> = (0..o.contribs).map(|_| Vec::new()).collect();
        for (k, v) in specs.iter().enumerate() {
            let crypto = make_viewer_crypto(v.id, true, o.encrypt);
            sessions.push(make_viewer_session_with(o.repairs, v, o.ring_slots, o.fec_win, o.mode, o.fec, crypto));
            by_contrib[v.contrib_id].push(k);
        }
        Self {
            specs,
            sessions,
            by_contrib,
            dirty_q: VecDeque::with_capacity(n.max(16)),
            in_dirty: vec![false; n],
            cont_q: Vec::with_capacity(n.max(16)),
            in_cont: vec![false; n],
            cont_due: vec![0; n],
            cont_min_us: u64::MAX,
            flushed_at: vec![0; n],
            pend: Vec::with_capacity(64),
            staged: (0..o.contribs).map(|_| Vec::new()).collect(),
            staged_c: Vec::with_capacity(o.contribs),
            join_pending: vec![false; n],
            joins_done: Vec::new(),
            answered: (0..n).map(|_| None).collect(),
            answers_due: Vec::new(),
            out: ShardOut::default(),
        }
    }

    #[inline]
    fn mark_dirty(&mut self, k: usize) {
        if !self.in_dirty[k] {
            self.in_dirty[k] = true;
            self.dirty_q.push_back(k);
        }
    }

    /// A flush of viewer `k` stopped at its packet cap; `due_us` is when
    /// its session can send again (the pacer's next burst: some tens of
    /// microseconds at the lab's rate cap). The shard wakes then and
    /// continues, instead of leaving the rest of a large frame to the
    /// timer sweep, which carries it away 32 packets every 2 ms
    /// (`--continue-capped 1`; see [`ServerOpts::continue_capped`]). The
    /// viewer is not flushed for this before `due_us`: an early flush gets
    /// a partial burst from the pacer and cannot tell "paced" from "done".
    #[inline]
    fn mark_cont(&mut self, k: usize, due_us: u64) {
        self.cont_due[k] = due_us;
        self.cont_min_us = self.cont_min_us.min(due_us);
        if !self.in_cont[k] {
            self.in_cont[k] = true;
            self.cont_q.push(k);
        }
    }

    /// How long the loop may wait: until the timer sweep or the earliest
    /// flush to continue; not at all with a batch in hand.
    #[inline]
    fn wait_us(&self, now_us: u64, next_sweep_us: u64) -> u64 {
        if !self.pend.is_empty() {
            return 0;
        }
        next_sweep_us.min(self.cont_min_us).saturating_sub(now_us).min(SWEEP_US)
    }

    /// Start of a turn: flushes that are due to continue join this turn's
    /// dirty viewers.
    fn begin_turn(&mut self, now_us: u64) {
        self.out.turns += 1;
        if self.cont_min_us > now_us {
            return;
        }
        let mut min = u64::MAX;
        let mut i = 0;
        while i < self.cont_q.len() {
            let k = self.cont_q[i];
            if self.cont_due[k] <= now_us {
                self.cont_q.swap_remove(i);
                self.in_cont[k] = false;
                self.mark_dirty(k);
            } else {
                min = min.min(self.cont_due[k]);
                i += 1;
            }
        }
        self.cont_min_us = min;
    }

    /// Sorts the pending batches by contributor, in arrival order, and
    /// gives each a handle of this thread's own to its bytes.
    fn stage(&mut self) {
        for b in self.pend.drain(..) {
            let c = b.contrib_id;
            if self.staged[c].is_empty() {
                self.staged_c.push(c);
            }
            self.staged[c].push((SharedPayload::from_arc(Arc::clone(&b.bytes)), b));
        }
    }

    fn unstage(&mut self) {
        for &c in &self.staged_c {
            self.staged[c].clear();
        }
        self.staged_c.clear();
    }

    /// A CHURN_JOIN (WVJN) from viewer `k`. The key exchange (X25519 and
    /// ML-KEM-768, 55-150 µs) is the join workers' job, so the viewers of
    /// this shard do not wait behind it; the old session keeps serving the
    /// viewer until the new one is installed. A repeat of a request that is
    /// still with the workers buys no second key exchange, and neither does
    /// a repeat of the last one answered: that gets the same WVJA again and
    /// the session stays as it is (see [`JoinAnswer`]). The queue has a
    /// slot per viewer and a viewer has one request in it at most, so all of
    /// them may ask at once. Without workers the exchange runs here, as it
    /// used to, and is installed in the same turn.
    fn request_join(&mut self, w: usize, k: usize, d: &[u8], join_tx: Option<&JoinTx>, o: &ServerOpts) {
        if self.join_pending[k] {
            return;
        }
        if self.answered[k].as_ref().is_some_and(|a| a.answers(d)) {
            self.out.joins_repeated += 1;
            self.answers_due.push(k);
            return;
        }
        let job = JoinJob {
            shard: w,
            k,
            viewer_id: self.specs[k].id,
            client_x: d[8..40].try_into().unwrap(),
            client_ek: d[40..40 + MLKEM768_EK_LEN].try_into().unwrap(),
        };
        match join_tx {
            Some(tx) => match tx.try_send(Box::new(job)) {
                Ok(()) => self.join_pending[k] = true,
                Err(_) => self.out.joins_refused += 1,
            },
            None => self.joins_done.push(do_join(&job, o.encrypt)),
        }
    }

    /// Puts a finished key exchange in place: a new session with the new
    /// keys replaces the viewer's old one, and the viewer is due its WVJA
    /// (`answers_due`).
    ///
    /// The session is built and the old one freed here, not by the worker:
    /// together that is about 3 µs, and the memory of the session freed at
    /// one join is what the next one is built in. Sessions built by one
    /// thread and freed by another would leave the shard's own memory unused
    /// (measured: 71 MB against 42 MB with 1,024 viewers re-keying).
    fn install_join(&mut self, d: JoinDone, o: &ServerOpts) {
        self.join_pending[d.k] = false;
        let Some((crypto, answer)) = d.res else { return };
        self.sessions[d.k] = make_viewer_session_with(o.repairs, &self.specs[d.k], o.ring_slots, o.fec_win, o.mode, o.fec, crypto);
        self.answered[d.k] = Some(answer);
        self.answers_due.push(d.k);
        self.out.handshakes += 1;
    }

    /// The next viewer that is due a WVJA, and the message.
    fn next_answer(&mut self) -> Option<(usize, &[u8])> {
        let k = self.answers_due.pop()?;
        Some((k, &self.answered[k].as_ref()?.wvja))
    }

    /// Queues every staged batch of contributor `c` on viewer `k`.
    #[inline]
    fn enqueue_staged(&mut self, c: usize, k: usize, now_us: u64) {
        let sess = &mut self.sessions[k];
        let mut refused = 0u64;
        for (payload, batch) in &self.staged[c] {
            refused += batch.enqueue(sess, now_us, payload);
        }
        self.out.enq_full += refused;
        self.flushed_at[k] = self.out.turns;
    }

    /// Every viewer of contributor `c` here has been sent what is staged
    /// for it.
    #[inline]
    fn staged_served(&self, c: usize, t0: Instant, fan_us: &mut Vec<u32>) {
        for (_, b) in &self.staged[c] {
            b.served(self.by_contrib[c].len() as u32, t0, fan_us);
        }
    }
}

/// Reads up to [`RxMulti::CAP`] datagrams from a non-blocking socket per
/// call: one `recvmmsg` on Linux, where a count below `CAP` says the socket
/// is empty and no second syscall is spent on hearing `EAGAIN`; one `recv`
/// elsewhere.
struct RxMulti {
    bufs: Vec<[u8; MAX_DATAGRAM_LEN]>,
    lens: [usize; Self::CAP],
    /// Receive syscalls issued.
    calls: u64,
    /// Datagrams read.
    dgrams: u64,
}

impl RxMulti {
    #[cfg(target_os = "linux")]
    const CAP: usize = 8;
    #[cfg(not(target_os = "linux"))]
    const CAP: usize = 1;

    fn new() -> Self {
        Self { bufs: vec![[0u8; MAX_DATAGRAM_LEN]; Self::CAP], lens: [0; Self::CAP], calls: 0, dgrams: 0 }
    }

    /// Number of datagrams read: `0` when none is waiting (or on an error),
    /// fewer than `CAP` when these were the last.
    #[cfg(target_os = "linux")]
    fn recv(&mut self, fd: std::os::fd::RawFd) -> usize {
        // SAFETY: all-zero is a valid `iovec` and `mmsghdr` (null pointers,
        // zero lengths).
        let mut iov: [libc::iovec; Self::CAP] = unsafe { std::mem::zeroed() };
        let mut hdrs: [libc::mmsghdr; Self::CAP] = unsafe { std::mem::zeroed() };
        for i in 0..Self::CAP {
            iov[i].iov_base = self.bufs[i].as_mut_ptr().cast();
            iov[i].iov_len = MAX_DATAGRAM_LEN;
            hdrs[i].msg_hdr.msg_iov = &mut iov[i];
            hdrs[i].msg_hdr.msg_iovlen = 1;
        }
        self.calls += 1;
        // SAFETY: `hdrs` holds `CAP` headers, each pointing at one `iovec`
        // that covers a whole buffer of `self.bufs`; all of them outlive the
        // call, and `MSG_DONTWAIT` keeps it from blocking.
        let n = unsafe {
            libc::recvmmsg(fd, hdrs.as_mut_ptr(), Self::CAP as libc::c_uint, libc::MSG_DONTWAIT, std::ptr::null_mut())
        };
        if n <= 0 {
            return 0;
        }
        for i in 0..n as usize {
            self.lens[i] = (hdrs[i].msg_len as usize).min(MAX_DATAGRAM_LEN);
        }
        self.dgrams += n as u64;
        n as usize
    }

    #[cfg(not(target_os = "linux"))]
    fn recv(&mut self, fd: std::os::fd::RawFd) -> usize {
        self.calls += 1;
        // SAFETY: the buffer is `MAX_DATAGRAM_LEN` writable bytes.
        let n = unsafe { libc::recv(fd, self.bufs[0].as_mut_ptr().cast(), MAX_DATAGRAM_LEN, libc::MSG_DONTWAIT) };
        if n <= 0 {
            return 0;
        }
        self.lens[0] = n as usize;
        self.dgrams += 1;
        1
    }

    #[inline]
    fn dgram(&mut self, i: usize) -> &mut [u8] {
        &mut self.bufs[i][..self.lens[i]]
    }
}

#[inline]
fn is_churn_join(d: &[u8]) -> bool {
    d.len() >= CHURN_JOIN_LEN && d[0..4] == CHURN_JOIN_MAGIC
}

/// A fan-out shard with a connected socket per viewer: all of it but the
/// wait. `shard_mio` waits on epoll; tools/fanout-tokio has these same turns
/// wait on tokio, to measure what that costs.
///
/// A turn of the loop: wait for feedback, a batch or the sweep deadline;
/// read the ready viewer sockets (one `recvmmsg` each); then, viewer by
/// viewer, queue what ingest delivered and build its trains while that
/// viewer's state is in cache; then serve the viewers that only had feedback;
/// then, every 2 ms, run every viewer's timers. Small trains for several
/// viewers wait for each other, within a step and up to [`DEFAULT_HOLD`], and
/// leave back to back. Nothing waits for the next step or turn: feedback is
/// handled in the turn that reads it and a batch in the turn that takes it.
pub(crate) struct SocketShard<S> {
    cx: ShardCtx,
    st: ShardState,
    /// The viewers' sockets, in the form in which the wait knows them.
    pub(crate) socks: Vec<S>,
    flusher: GsoFlusher,
    rxm: RxMulti,
    next_sweep_us: u64,
    fan_us: Vec<u32>,
    cpu_start: f64,
    /// How long the feedback of the next turn may have lain in the sockets
    /// because the shard slept on (µs; `--feedback-wait-us`).
    waited_us: u64,
    /// The time that the last [`next_wait_us`](Self::next_wait_us) counts
    /// from, on the run's clock (µs).
    asked_us: u64,
}

impl<S: std::os::fd::AsRawFd> SocketShard<S> {
    /// `watch` has the wait report when viewer `k`'s socket can be read.
    pub(crate) fn open(mut cx: ShardCtx, mut watch: impl FnMut(usize, UdpSocket) -> S) -> Self {
        let cpu_start = thread_cpu_ms();
        let hold = cx.opts.hold;
        let st = ShardState::new(std::mem::take(&mut cx.viewers), &cx.opts);
        let socks = st.specs.iter().enumerate().map(|(k, v)| watch(k, bind_connected_std_udp(v.addr, SOCK_BUF_VIEWER))).collect();
        let mut flusher = GsoFlusher::holding(hold);
        flusher.max_train = cx.opts.max_train;
        Self { cx, st, socks, flusher, rxm: RxMulti::new(), next_sweep_us: SWEEP_US, fan_us: Vec::new(), cpu_start, waited_us: 0, asked_us: 0 }
    }

    /// How long the shard may wait before its next turn (µs; 0: look for
    /// what is ready, do not wait). `None`: the run is over.
    #[inline]
    pub(crate) fn next_wait_us(&mut self) -> Option<u64> {
        let Self { cx, st, next_sweep_us, asked_us, .. } = self;
        let now_us = cx.t0.elapsed().as_micros() as u64;
        if now_us >= cx.end_us || cx.stop.load(Ordering::Relaxed) {
            return None;
        }
        *asked_us = now_us;
        let mut wait_us = st.wait_us(now_us, *next_sweep_us);
        if wait_us > 0 {
            // About to sleep: say so, then look once more (see ShardWake).
            cx.wake.arm();
            if let Ok(b) = cx.rx.try_recv() {
                st.pend.push(b);
                wait_us = 0;
            }
            if let Ok(d) = cx.done_rx.try_recv() {
                st.joins_done.push(d);
                wait_us = 0;
            }
        }
        Some(wait_us)
    }

    /// When the wait must end at the latest, on the run's clock (µs).
    #[allow(dead_code)] // `shard_mio` needs only `next_wait_us`
    pub(crate) fn deadline_us(&self) -> u64 {
        self.next_sweep_us.min(self.st.cont_min_us)
    }

    /// What follows the wait. `ready`: the viewers whose sockets it named.
    #[inline]
    pub(crate) fn turn(&mut self, ready: impl Iterator<Item = usize>) {
        let Self { cx, st, socks, flusher, rxm, next_sweep_us, fan_us, waited_us, .. } = self;
        let (o, t0) = (&*cx.opts, cx.t0);
        // Sends what viewer `k` has for this instant, at most `cap` packets.
        let flush = |st: &mut ShardState, flusher: &mut GsoFlusher, k: usize, now_us: u64, cap: usize| {
            let (wp, wb) = flusher.flush_fd(&mut st.sessions[k], now_us, socks[k].as_raw_fd(), o.use_gso, cap);
            st.out.wire_pkts += wp;
            st.out.wire_bytes += wb;
            if flusher.capped && o.continue_capped {
                let due = st.sessions[k].next_timeout_us(now_us).unwrap_or(now_us + 1);
                st.mark_cont(k, due);
            }
        };

        cx.wake.disarm();
        let mut cur_us = t0.elapsed().as_micros() as u64;
        st.begin_turn(cur_us);

        // 1. Viewer feedback and CHURN_JOIN, from the sockets the wait named.
        for k in ready {
            let fd = socks[k].as_raw_fd();
            let mut touched = false;
            loop {
                let got = rxm.recv(fd);
                for i in 0..got {
                    let d = rxm.dgram(i);
                    if is_churn_join(d) {
                        st.request_join(cx.w, k, d, cx.join_tx.as_ref(), o);
                        continue;
                    }
                    st.sessions[k].on_datagram_waited(cur_us, *waited_us, d);
                    touched = true;
                }
                if got < RxMulti::CAP {
                    break;
                }
            }
            if touched {
                st.mark_dirty(k);
            }
        }

        // 2. Key exchanges that are done: new session in, WVJA out.
        while let Ok(d) = cx.done_rx.try_recv() {
            st.joins_done.push(d);
        }
        while let Some(d) = st.joins_done.pop() {
            st.install_join(d, o);
        }
        while let Some((k, wvja)) = st.next_answer() {
            let _ = flusher.out.send_datagram(socks[k].as_raw_fd(), wvja);
        }

        // 3. Batches from ingest: per viewer, queue and send in one go. The
        // clock is read per viewer, so the send times a session records
        // are its own and not those of the first viewer of the pass.
        while let Ok(b) = cx.rx.try_recv() {
            st.pend.push(b);
        }
        if !st.pend.is_empty() {
            st.stage();
            for ci in 0..st.staged_c.len() {
                let c = st.staged_c[ci];
                for vi in 0..st.by_contrib[c].len() {
                    let k = st.by_contrib[c][vi];
                    cur_us = t0.elapsed().as_micros() as u64;
                    st.enqueue_staged(c, k, cur_us);
                    flush(st, flusher, k, cur_us, FLUSH_CAP);
                }
            }
            flusher.out.release();
            for &c in &st.staged_c {
                st.staged_served(c, t0, fan_us);
            }
            st.unstage();
            cur_us = t0.elapsed().as_micros() as u64;
        }

        // 4. Viewers that had feedback (or a flush due to continue) and were
        // not served with a batch just now. One with nothing to transmit
        // costs a few loads, not a walk through `poll_transmit`.
        while let Some(k) = st.dirty_q.pop_front() {
            st.in_dirty[k] = false;
            if st.flushed_at[k] == st.out.turns || !st.sessions[k].has_tx_work() {
                continue;
            }
            flush(st, flusher, k, cur_us, FLUSH_CAP);
        }
        flusher.out.release();

        // 5. Timer sweep: every viewer's timers run (RTT sync and the
        // receive timers live there); only those with something to send
        // are flushed.
        if cur_us >= *next_sweep_us {
            *next_sweep_us = cur_us + SWEEP_US;
            for k in 0..st.sessions.len() {
                st.sessions[k].on_timer(cur_us);
                if st.sessions[k].has_tx_work() {
                    flush(st, flusher, k, cur_us, SWEEP_FLUSH_CAP);
                }
            }
            flusher.out.release();
        }
        debug_assert!(flusher.out.is_empty(), "a train is held from one turn to the next");
    }

    /// The shard's report. `waits`: the system calls the wait made.
    pub(crate) fn close(self, waits: u64) -> ShardOut {
        let mut out = self.st.out;
        out.extra = extra_sent(&self.st.sessions);
        out.syscalls = waits + self.rxm.calls + self.flusher.out.sends;
        out.send_errors = self.flusher.out.send_errors;
        out.wire_pkts -= self.flusher.out.refused.0;
        out.wire_bytes -= self.flusher.out.refused.1;
        out.fan_us = self.fan_us;
        out.cpu_ms = thread_cpu_ms() - self.cpu_start;
        out
    }
}

/// What a shard on epoll waits on: `all` has the viewers' sockets and,
/// nested, `gate`, which has only the shard's waker. A wait on `gate` is one
/// that feedback does not end (`--feedback-wait-us`); without that option
/// there is none and the waker is in `all`.
struct ShardPoll {
    all: Poll,
    gate: Option<Poll>,
}

impl ShardPoll {
    fn new(gated: bool) -> io::Result<(Self, Arc<Waker>)> {
        let all = Poll::new()?;
        // (The portable poller's polls do not nest: no gate there.)
        let _ = gated;
        #[cfg(all(
            any(target_os = "linux", target_os = "android", target_vendor = "apple"),
            not(wavey_rt_scan)
        ))]
        if gated {
            let gate = Poll::new()?;
            let waker = Arc::new(Waker::new(gate.registry(), WAKE_TOKEN)?);
            all.registry().register(&gate, WAKE_TOKEN, Interest::READABLE)?;
            return Ok((Self { all, gate: Some(gate) }, waker));
        }
        let waker = Arc::new(Waker::new(all.registry(), WAKE_TOKEN)?);
        Ok((Self { all, gate: None }, waker))
    }
}

/// One fan-out shard on epoll: [`SocketShard`], with one `epoll_pwait2` a
/// turn (two in a turn that feedback could not begin).
fn shard_mio(cx: ShardCtx, ShardPoll { all: mut poll, mut gate }: ShardPoll) -> ShardOut {
    let mut fw = FeedbackWait::new(cx.opts.feedback_wait_us);
    let t0 = cx.t0;
    let mut shard = SocketShard::open(cx, |k, std_s| {
        poll.registry().register(&std_s, Token(k + 1), Interest::READABLE).unwrap();
        std_s
    });
    // (A closed wait may find every viewer's socket readable.)
    let mut waiter = Waiter::for_poll(&poll, 256.max(if gate.is_some() { shard.socks.len() + 1 } else { 0 }));
    let mut gate_waiter = Waiter::new(1);
    while let Some(mut wait_us) = shard.next_wait_us() {
        if let (Some(gate), Some(cap), true) = (gate.as_mut(), fw.closed_us(), wait_us > 0) {
            shard.st.out.closed_waits += 1;
            let from_us = t0.elapsed().as_micros() as u64;
            let woken = gate_waiter.wait(gate, Some(Duration::from_micros(wait_us.min(cap))));
            wait_us = 0;
            if !matches!(woken, Ok(0)) {
                // A batch does not wait behind the feedback that was left
                // lying: it goes out first.
                shard.turn(std::iter::empty());
            }
            shard.waited_us = t0.elapsed().as_micros() as u64 - from_us;
        }
        // (Counted from the clock reading that `wait_us` was worked out with.)
        let now = t0 + Duration::from_micros(shard.asked_us);
        let _ = waiter.wait_until(&mut poll, now, Some(now + Duration::from_micros(wait_us)));
        let before = shard.rxm.dgrams;
        let now_us = t0.elapsed().as_micros() as u64;
        shard.turn(waiter.iter().filter(|ev| ev.token != WAKE_TOKEN).map(|ev| ev.token.0 - 1));
        fw.looked(now_us, (shard.rxm.dgrams - before) as usize);
        shard.waited_us = 0;
    }
    shard.close(waiter.stats().syscalls + gate_waiter.stats().syscalls)
}

/// How long a shard's waits may fail without a break before it gives up (µs).
#[cfg(target_os = "linux")]
const RING_GIVE_UP_US: u64 = 1_000_000;

/// Set by a shard that gave up on its ring: the process exits with status 1.
static RING_DIED: AtomicBool = AtomicBool::new(false);

/// What a shard does about an `io_uring_enter` that fails. A wait that fails
/// did not wait: left alone, the shard would spin, receive nothing, send
/// nothing and end the run looking merely slow. So failures are counted
/// (`ring_errors`), the first is printed, the shard sleeps instead of
/// spinning while they last, and when nothing has worked for
/// [`RING_GIVE_UP_US`] it ends the run.
#[cfg(target_os = "linux")]
struct RingHealth {
    shard: usize,
    errors: u64,
    /// When the first of an unbroken run of failed waits returned.
    failing_since: Option<u64>,
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq)]
enum RingState {
    Works,
    Failing,
    Dead,
}

#[cfg(target_os = "linux")]
impl RingHealth {
    fn new(shard: usize) -> Self {
        Self { shard, errors: 0, failing_since: None }
    }

    #[cold]
    fn failed(&mut self, why: &dyn std::fmt::Display) {
        self.errors += 1;
        if self.errors == 1 {
            eprintln!("server-uring: shard {}: io_uring_enter failed: {why}", self.shard);
        }
    }

    /// Judges the result of a wait. `unsent` entries the kernel did not take
    /// although the call "succeeded" with nothing received: it has no memory
    /// for them (`EAGAIN`, which the ring leaves to its caller), and did not
    /// wait either.
    #[inline]
    fn check(&mut self, waited: io::Result<usize>, unsent: usize, now_us: u64) -> RingState {
        match waited {
            Ok(n) if n > 0 || unsent == 0 => {
                self.failing_since = None;
                return RingState::Works;
            }
            Ok(_) => self.failed(&"the kernel takes no submissions"),
            Err(e) => self.failed(&e),
        }
        let since = *self.failing_since.get_or_insert(now_us);
        if now_us.saturating_sub(since) < RING_GIVE_UP_US {
            return RingState::Failing;
        }
        eprintln!("server-uring: shard {}: io_uring_enter keeps failing ({} errors): ending the run", self.shard, self.errors);
        RingState::Dead
    }
}

/// Builds a session's datagrams straight into an io_uring send arena: the
/// counterpart of `GsoFlusher::flush_fd` for `server-uring`. Trains are
/// submitted when as many as [`Hold`] allows are queued; what stays below
/// that leaves with the shard's next `io_uring_enter`.
#[cfg(target_os = "linux")]
struct RingFlusher {
    /// What may wait for a submit.
    hold: Hold,
    /// Trains and bytes queued since the last submit.
    queued: Hold,
    /// A datagram longer than the train it followed: it starts the next.
    carry: [u8; MAX_DATAGRAM_LEN],
    carry_len: usize,
    /// As `GsoFlusher::capped`.
    capped: bool,
    /// Submits made here, between two waits of the shard.
    mid_submits: u64,
    /// Of those, the ones a full arena, slot pool or submission queue forced.
    full_submits: u64,
    /// Trains that found no room even after a submit (not sent; ARQ
    /// recovers them, as it does a refused `sendmsg`).
    no_room: u64,
    health: RingHealth,
    /// `--serve-stats 1`: batches whose trains are queued, and for how many
    /// viewers. They count as sent when the kernel has the trains.
    unsent: Vec<(Arc<FanoutBatch>, u32)>,
    t0: Instant,
    fan_us: Vec<u32>,
}

#[cfg(target_os = "linux")]
impl RingFlusher {
    fn new(hold: Hold, shard: usize, t0: Instant) -> Self {
        Self {
            hold,
            queued: Hold::EMPTY,
            carry: [0u8; MAX_DATAGRAM_LEN],
            carry_len: 0,
            capped: false,
            mid_submits: 0,
            full_submits: 0,
            no_room: 0,
            health: RingHealth::new(shard),
            unsent: Vec::new(),
            t0,
            fan_us: Vec::new(),
        }
    }

    /// Hands the kernel what is queued. Every send is done when this returns.
    #[inline]
    fn submit(&mut self, ring: &mut uring::Ring) {
        self.mid_submits += 1;
        self.queued = Hold::EMPTY;
        if let Err(e) = ring.submit() {
            self.health.failed(&e);
        }
        self.count_sent(ring);
    }

    /// Batches in `unsent` count as sent now, if nothing is left queued.
    #[inline]
    fn count_sent(&mut self, ring: &uring::Ring) {
        if !self.unsent.is_empty() && ring.pending_sqes() == 0 {
            for (b, n) in self.unsent.drain(..) {
                b.served(n, self.t0, &mut self.fan_us);
            }
        }
    }

    /// As [`ShardState::staged_served`], for trains that this flusher may
    /// have queued only.
    fn staged_queued(&mut self, ring: &uring::Ring, st: &ShardState, c: usize) {
        let n = st.by_contrib[c].len() as u32;
        self.unsent.extend(st.staged[c].iter().filter(|(_, b)| b.serve.is_some()).map(|(_, b)| (Arc::clone(b), n)));
        self.count_sent(ring);
    }

    /// A train of `len` bytes, `n_pkts` datagrams, was queued: submit what is
    /// queued if no more may wait.
    #[inline]
    fn queued(&mut self, ring: &mut uring::Ring, len: usize, n_pkts: usize) {
        self.queued.trains += 1;
        self.queued.bytes += len;
        if self.hold.is_reached(self.queued.trains, self.queued.bytes, n_pkts) {
            self.submit(ring);
        }
    }

    /// Room for one train (or one datagram), submitting what is queued if
    /// that is what it takes.
    fn room<'r>(
        &mut self,
        ring: &'r mut uring::Ring,
        sock: uring::SockId,
        addr: Option<SocketAddr>,
        cap: usize,
        train: bool,
    ) -> Option<uring::SendBuf<'r>> {
        let ask = |ring: &'r mut uring::Ring| if train { ring.reserve(sock, addr, cap) } else { ring.reserve_datagram(sock, addr, cap) };
        // A reservation that is dropped queues nothing: this one only asks.
        let probe = if train { ring.reserve(sock, addr, cap).map(drop) } else { ring.reserve_datagram(sock, addr, cap).map(drop) };
        if let Err(e) = probe {
            if !e.is_backpressure() {
                return None;
            }
            self.full_submits += 1;
            self.submit(ring);
        }
        ask(ring).ok()
    }

    /// Queues what `sess` has to send at `now_us`, at most `max_pkts`
    /// datagrams, as GSO trains of equal segments (a shorter one may end a
    /// train) of at most `MAX_GSO_BYTES`. Returns datagrams and bytes.
    #[allow(clippy::too_many_arguments)]
    fn flush(
        &mut self,
        ring: &mut uring::Ring,
        sess: &mut Session,
        now_us: u64,
        sock: uring::SockId,
        addr: Option<SocketAddr>,
        use_gso: bool,
        max_pkts: usize,
    ) -> (u64, u64) {
        let (mut tot_pkts, mut tot_bytes) = (0u64, 0u64);
        let mut rem = max_pkts;
        let mut drained = false;
        self.capped = false;
        let train_pkts = if use_gso { uring::MAX_GSO_SEGMENTS } else { 1 };
        while (rem > 0 && !drained) || self.carry_len > 0 {
            let cap = if use_gso { (rem.max(1) * MAX_DATAGRAM_LEN).min(MAX_GSO_BYTES) } else { MAX_DATAGRAM_LEN };
            let carry_len = std::mem::take(&mut self.carry_len);
            let Some(mut buf) = self.room(ring, sock, addr, cap, use_gso) else {
                self.no_room += 1;
                return (tot_pkts, tot_bytes);
            };
            let (mut pos, mut seg, mut pkts) = (0usize, 0usize, 0usize);
            if carry_len > 0 {
                buf[..carry_len].copy_from_slice(&self.carry[..carry_len]);
                (pos, seg, pkts) = (carry_len, carry_len, 1);
            }
            while rem > 0 && pkts < train_pkts && pos + MAX_DATAGRAM_LEN <= cap {
                let Some((_, wlen)) = sess.poll_transmit(now_us, &mut buf[pos..pos + MAX_DATAGRAM_LEN]) else {
                    drained = true;
                    break;
                };
                rem -= 1;
                if pkts == 0 {
                    (pos, seg, pkts) = (wlen, wlen, 1);
                } else if wlen <= seg {
                    pos += wlen;
                    pkts += 1;
                    if wlen < seg {
                        break; // a shorter datagram ends its train
                    }
                } else {
                    self.carry[..wlen].copy_from_slice(&buf[pos..pos + wlen]);
                    self.carry_len = wlen;
                    break;
                }
            }
            if pkts > 0 {
                let queued = if use_gso { buf.commit_gso(pos, seg) } else { buf.commit(pos) };
                if queued.is_ok() {
                    tot_pkts += pkts as u64;
                    tot_bytes += pos as u64;
                    self.queued(ring, pos, pkts);
                } else {
                    self.no_room += 1;
                }
            }
        }
        self.capped = !drained && max_pkts > 0;
        (tot_pkts, tot_bytes)
    }

    /// One datagram that is not a session's (a handshake reply).
    fn send_datagram(&mut self, ring: &mut uring::Ring, sock: uring::SockId, addr: Option<SocketAddr>, bytes: &[u8]) {
        match self.room(ring, sock, addr, bytes.len(), false) {
            Some(mut buf) => {
                buf[..bytes.len()].copy_from_slice(bytes);
                let _ = buf.commit(bytes.len());
                self.queued(ring, bytes.len(), 1);
            }
            None => self.no_room += 1,
        }
    }
}

/// The sockets of a `server-uring` shard: per viewer, the ring's handle
/// and, on the shared socket, the address to send to.
#[cfg(target_os = "linux")]
struct UringSocks {
    ids: Vec<uring::SockId>,
    addrs: Vec<Option<SocketAddr>>,
    /// The kernel refused a GSO train to this viewer (path MTU): it gets
    /// plain datagrams from then on.
    gso_off: Vec<bool>,
    /// Shared socket: viewer id -> index in this shard (`u32::MAX`: not here).
    local_of: Vec<u32>,
}

#[cfg(target_os = "linux")]
impl UringSocks {
    /// Binds and registers the shard's sockets and starts receiving.
    fn open(ring: &mut uring::Ring, specs: &[ViewerSpec], shared: bool) -> io::Result<Self> {
        let n = specs.len();
        let mut socks = UringSocks { ids: Vec::with_capacity(n), addrs: Vec::with_capacity(n), gso_off: vec![false; n], local_of: Vec::new() };
        if n == 0 {
            return Ok(socks);
        }
        if shared {
            let any: SocketAddr = if specs[0].addr.is_ipv6() { "[::]:0".parse().unwrap() } else { "0.0.0.0:0".parse().unwrap() };
            // What `n` viewer sockets would have had between them.
            let sock = bind_std_udp(any, (n * SOCK_BUF_VIEWER).max(256 * 1024));
            let id = ring.register_socket(&sock, 0)?;
            ring.arm_recv_from(id)?;
            let max_id = specs.iter().map(|v| v.id).max().unwrap_or(0);
            socks.local_of = vec![u32::MAX; max_id + 1];
            for (k, v) in specs.iter().enumerate() {
                socks.ids.push(id);
                socks.addrs.push(Some(v.addr));
                socks.local_of[v.id] = k as u32;
            }
        } else {
            for (k, v) in specs.iter().enumerate() {
                let sock = bind_connected_std_udp(v.addr, SOCK_BUF_VIEWER);
                let id = ring.register_socket(&sock, k as u64)?;
                ring.arm_recv(id)?;
                socks.ids.push(id);
                socks.addrs.push(None);
            }
        }
        // The ring holds its own descriptor of every socket: ours close here.
        Ok(socks)
    }

    /// The viewer a datagram on the shared socket belongs to: named by the
    /// connection id of its header (10,000 + viewer id), or by the viewer
    /// id a CHURN_JOIN carries.
    #[inline]
    fn viewer_of(&self, d: &[u8]) -> Option<usize> {
        let vid = if is_churn_join(d) {
            u32::from_le_bytes(d[4..8].try_into().unwrap())
        } else {
            wavey_rt_core::wire::CommonHeader::peek_conn_id(d)?.wrapping_sub(10_000)
        };
        match self.local_of.get(vid as usize) {
            Some(&k) if k != u32::MAX => Some(k as usize),
            _ => None,
        }
    }
}

/// The ring one `server-uring` shard of `n` viewers needs.
#[cfg(target_os = "linux")]
fn uring_config(n: usize, o: &ServerOpts) -> uring::Config {
    uring::Config {
        // One submit carries a train per viewer at most times a few.
        sq_entries: (4 * n).next_power_of_two().clamp(512, 4096) as u32,
        // Feedback of every viewer between two turns, with room to spare.
        recv_buffers: (4 * n).next_power_of_two().clamp(256, 4096) as u32,
        send_arena_bytes: o.uring_arena_kb << 10,
        send_slots: (2 * n).next_power_of_two().clamp(512, 4096) as u32,
        max_sockets: (n + 8).min(65_536) as u32,
        ..uring::Config::default()
    }
}

/// A ring and its waker for every shard, or why there is none.
#[cfg(target_os = "linux")]
fn make_rings(o: &ServerOpts, shard_viewers: &[Vec<ViewerSpec>]) -> Result<Vec<(ShardIo, WakeHandle)>, String> {
    if o.no_uring {
        return Err("--no-uring".into());
    }
    uring::probe().map_err(|e| e.to_string())?;
    let mut rings = Vec::with_capacity(shard_viewers.len());
    for sv in shard_viewers {
        let mut ring = Box::new(uring::Ring::new(&uring_config(sv.len(), o)).map_err(|e| e.to_string())?);
        let waker = ring.waker().map_err(|e| e.to_string())?;
        rings.push((ShardIo::Uring(ring), WakeHandle::Uring(waker)));
    }
    Ok(rings)
}

/// One fan-out shard on io_uring.
///
/// The same turn as `shard_mio` (feedback, finished key exchanges, batches
/// queued and sent viewer by viewer, the viewers that only had feedback,
/// the 2 ms timer sweep). The wait is one `io_uring_enter`, and it brings
/// the viewers' feedback with it (multishot receives): where `shard_mio`
/// pays an `epoll_pwait2` and a `recvmmsg` per ready socket, a turn that
/// only has feedback to take costs that one call. Trains are built in the
/// ring's send arena (no copy) and submitted by the rule `shard_mio` sends
/// by, with larger limits (`fanout/ring_hold.rs`), but not at the end of every
/// step, which would cost a call each time: what the answers and the batches
/// leave queued waits for the trains of the viewers with feedback, within the
/// same limits. Before the timer sweep it is submitted; what is queued when
/// the turn ends leaves with the wait.
///
/// Two socket models (`--uring-sock`). `shared`, the default, uses one
/// unconnected socket per shard, names the viewer in every send and finds
/// it by the connection id on receive, as the Blood server does: one
/// multishot receive and one descriptor per shard. Its viewers share one
/// send buffer and one receive buffer (sized as the sum of what they would
/// have had; the kernel grants what `wmem_max`/`rmem_max` allow), so a
/// burst for all of them must fit it: watch `send_errors`. `connected`
/// gives every viewer its own connected socket, as server-mio has: the
/// kernel finds the viewer, buffers are per viewer, and a multishot
/// receive is armed per socket.
#[cfg(target_os = "linux")]
fn shard_uring(cx: ShardCtx, mut ring: Box<uring::Ring>) -> ShardOut {
    let cpu_start = thread_cpu_ms();
    let o = &*cx.opts;
    let t0 = cx.t0;
    let mut st = ShardState::new(cx.viewers, o);
    let n = st.specs.len();
    let shared = o.uring_shared_sock;
    let mut socks = UringSocks::open(&mut ring, &st.specs, shared).expect("server-uring: sockets");
    let setup_calls = ring.stats().other_syscalls;
    let mut rf = RingFlusher::new(o.ring_hold, cx.w, t0);
    let mut next_sweep_us = SWEEP_US;
    let mut fw = FeedbackWait::new(o.feedback_wait_us);

    // Queues what viewer `k` has for this instant, at most `cap` packets.
    fn flush(st: &mut ShardState, ring: &mut uring::Ring, rf: &mut RingFlusher, socks: &UringSocks, o: &ServerOpts, k: usize, now_us: u64, cap: usize) {
        let gso = o.use_gso && !socks.gso_off[k];
        let (wp, wb) = rf.flush(ring, &mut st.sessions[k], now_us, socks.ids[k], socks.addrs[k], gso, cap);
        st.out.wire_pkts += wp;
        st.out.wire_bytes += wb;
        if rf.capped && o.continue_capped {
            let due = st.sessions[k].next_timeout_us(now_us).unwrap_or(now_us + 1);
            st.mark_cont(k, due);
        }
    }

    // Queues the batches at hand on their viewers and builds the trains,
    // viewer by viewer. Returns the time (`now_us` if there was none).
    #[allow(clippy::too_many_arguments)]
    fn serve_batches(st: &mut ShardState, ring: &mut uring::Ring, rf: &mut RingFlusher, socks: &UringSocks, o: &ServerOpts, t0: Instant, now_us: u64) -> u64 {
        if st.pend.is_empty() {
            return now_us;
        }
        st.stage();
        for ci in 0..st.staged_c.len() {
            let c = st.staged_c[ci];
            for vi in 0..st.by_contrib[c].len() {
                let k = st.by_contrib[c][vi];
                let now_us = t0.elapsed().as_micros() as u64;
                st.enqueue_staged(c, k, now_us);
                flush(st, ring, rf, socks, o, k, now_us, FLUSH_CAP);
            }
            rf.staged_queued(ring, st, c);
        }
        st.unstage();
        t0.elapsed().as_micros() as u64
    }

    loop {
        let now_us = t0.elapsed().as_micros() as u64;
        if now_us >= cx.end_us || cx.stop.load(Ordering::Relaxed) {
            break;
        }
        let mut wait_us = st.wait_us(now_us, next_sweep_us);
        if wait_us > 0 {
            // About to sleep: say so, then look once more (see ShardWake).
            cx.wake.arm();
            if let Ok(b) = cx.rx.try_recv() {
                st.pend.push(b);
                wait_us = 0;
            }
            if let Ok(d) = cx.done_rx.try_recv() {
                st.joins_done.push(d);
                wait_us = 0;
            }
        }
        // The wait: feedback, a batch (the ring's waker) or the next
        // deadline. It also carries what the last turn left queued.
        let closed = wait_us > 0 && fw.closed_us().is_some();
        let waited = match fw.closed_us() {
            Some(cap) if closed => {
                st.out.closed_waits += 1;
                ring.submit_and_wait_quiet(Duration::from_micros(wait_us.min(cap)))
            }
            _ => ring.submit_and_wait(1, Some(Duration::from_micros(wait_us))),
        };
        rf.queued = Hold::EMPTY;
        match rf.health.check(waited, ring.pending_sqes(), t0.elapsed().as_micros() as u64) {
            RingState::Works => {}
            // It did not wait: do that here.
            RingState::Failing => std::thread::sleep(Duration::from_micros(wait_us.clamp(50, 500))),
            RingState::Dead => {
                RING_DIED.store(true, Ordering::Relaxed);
                cx.stop.store(true, Ordering::Relaxed);
                break;
            }
        }
        cx.wake.disarm();
        let mut cur_us = t0.elapsed().as_micros() as u64;
        st.begin_turn(cur_us);

        // A batch does not wait behind the feedback that was left lying.
        if closed {
            while let Ok(b) = cx.rx.try_recv() {
                st.pend.push(b);
            }
            if !st.pend.is_empty() {
                cur_us = serve_batches(&mut st, &mut ring, &mut rf, &socks, o, t0, cur_us);
                // What the feedback calls for is not in what was just sent.
                st.begin_turn(cur_us);
            }
        }

        // 1. Viewer feedback and CHURN_JOIN, as the kernel delivered them.
        // What of its age is due to the closed wait is no round trip.
        let waited_us = if closed { cur_us - now_us } else { 0 };
        let mut comps = ring.completions();
        let mut dgrams = 0;
        while let Some(ev) = comps.next() {
            match ev {
                uring::Event::Recv { token, data, .. } => {
                    dgrams += 1;
                    let k = if shared {
                        match socks.viewer_of(data) {
                            Some(k) => k,
                            None => {
                                st.out.rx_unknown += 1;
                                continue;
                            }
                        }
                    } else {
                        token as usize
                    };
                    if is_churn_join(data) {
                        st.request_join(cx.w, k, data, cx.join_tx.as_ref(), o);
                        continue;
                    }
                    st.sessions[k].on_datagram_waited(cur_us, waited_us, data);
                    st.mark_dirty(k);
                }
                uring::Event::GsoRefused { addr: Some(addr), .. } => {
                    if let Some(k) = st.specs.iter().position(|v| v.addr == addr) {
                        socks.gso_off[k] = true;
                    }
                }
                // Refused sends are counted by the ring (`Stats`); a
                // receive that stopped is re-armed by it.
                _ => {}
            }
        }
        drop(comps);
        fw.looked(cur_us, dgrams);

        // 2. Key exchanges that are done: new session in, WVJA out.
        while let Ok(d) = cx.done_rx.try_recv() {
            st.joins_done.push(d);
        }
        while let Some(d) = st.joins_done.pop() {
            st.install_join(d, o);
        }
        while let Some((k, wvja)) = st.next_answer() {
            rf.send_datagram(&mut ring, socks.ids[k], socks.addrs[k], wvja);
        }

        // 3. Batches from ingest: per viewer, queue and build its trains.
        while let Ok(b) = cx.rx.try_recv() {
            st.pend.push(b);
        }
        cur_us = serve_batches(&mut st, &mut ring, &mut rf, &socks, o, t0, cur_us);

        // 4. Viewers that had feedback (or a flush due to continue).
        while let Some(k) = st.dirty_q.pop_front() {
            st.in_dirty[k] = false;
            if st.flushed_at[k] == st.out.turns || !st.sessions[k].has_tx_work() {
                continue;
            }
            flush(&mut st, &mut ring, &mut rf, &socks, o, k, cur_us, FLUSH_CAP);
        }

        // 5. Timer sweep. What is queued does not wait for it.
        if cur_us >= next_sweep_us {
            if rf.queued.trains > 0 {
                rf.submit(&mut ring);
            }
            next_sweep_us = cur_us + SWEEP_US;
            for k in 0..n {
                st.sessions[k].on_timer(cur_us);
                if st.sessions[k].has_tx_work() {
                    flush(&mut st, &mut ring, &mut rf, &socks, o, k, cur_us, SWEEP_FLUSH_CAP);
                }
            }
        }

        // `--serve-stats 1` with trains that would leave with the wait: they
        // leave just before it, to know when.
        if !rf.unsent.is_empty() {
            rf.submit(&mut ring);
        }
    }
    // What the last turn queued still goes out.
    if let Err(e) = ring.submit() {
        rf.health.failed(&e);
    }
    let rs = ring.stats();
    let mut out = st.out;
    out.ring_enters = rs.enters + ring.quiet_waits();
    out.syscalls = out.ring_enters + ring.send_batches() + rs.other_syscalls - setup_calls;
    out.send_errors = rs.send_errors + rf.no_room;
    out.ring_errors = rf.health.errors;
    out.extra = extra_sent(&st.sessions);
    out.mid_submits = rf.mid_submits;
    out.full_submits = rf.full_submits;
    out.fan_us = rf.fan_us;
    out.cpu_ms = thread_cpu_ms() - cpu_start;
    out
}

/// A viewer's re-key request on its way to a join worker.
struct JoinJob {
    shard: usize,
    k: usize,
    viewer_id: usize,
    client_x: [u8; 32],
    client_ek: [u8; MLKEM768_EK_LEN],
}

/// A shard's way to the join workers.
type JoinTx = mpsc::SyncSender<Box<JoinJob>>;

/// A finished key exchange: the keys of the viewer's new session (`None`
/// inside: the run is not encrypted) and the WVJA that tells the viewer, or
/// no result if the request was not a valid key.
struct JoinDone {
    k: usize,
    res: Option<(Option<SessionCrypto>, Box<JoinAnswer>)>,
}

/// The server side of a re-key: encapsulate to the viewer's keys and write
/// the reply. Same messages on the wire as `handle_churn_join_server`.
fn do_join(job: &JoinJob, encrypt: bool) -> JoinDone {
    let Some((srv_x, ct, new_crypto)) = hybrid_encapsulate(&job.client_x, &job.client_ek, None) else {
        return JoinDone { k: job.k, res: None };
    };
    let answer = JoinAnswer::new(&job.client_x, job.viewer_id, &srv_x, &ct);
    JoinDone { k: job.k, res: Some((encrypt.then_some(new_crypto), answer)) }
}

/// The join workers' side of the queues.
struct JoinPool {
    jobs: Mutex<mpsc::Receiver<Box<JoinJob>>>,
    done_txs: Vec<mpsc::SyncSender<JoinDone>>,
}

/// The queues between the shards (each with its number of viewers) and the
/// join workers: one for the requests, with a slot for every viewer, and one
/// per shard for the results.
fn join_queues(shard_sizes: &[usize]) -> (JoinTx, JoinPool, Vec<mpsc::Receiver<JoinDone>>) {
    let (tx, jobs) = mpsc::sync_channel(shard_sizes.iter().sum::<usize>().max(1));
    let (done_txs, done_rxs) = shard_sizes.iter().map(|&n| mpsc::sync_channel(n.max(1))).unzip();
    (tx, JoinPool { jobs: Mutex::new(jobs), done_txs }, done_rxs)
}

/// A join worker: key exchanges for viewers that re-key, off the shard
/// threads. Ends when every shard has gone; what is still queued when the
/// run stops is not worked off.
fn run_join_worker(pool: &JoinPool, encrypt: bool, wakes: &[Arc<ShardWake>], stop: &AtomicBool) {
    loop {
        let job = pool.jobs.lock().unwrap().recv();
        let Ok(job) = job else { break };
        if stop.load(Ordering::Relaxed) {
            continue;
        }
        // Never full: one request per viewer is in flight at most and the
        // channel has room for every viewer of the shard.
        if pool.done_txs[job.shard].send(do_join(&job, encrypt)).is_ok() {
            wakes[job.shard].notify();
        }
    }
}

/// How a shard thread is woken from another thread.
enum WakeHandle {
    Mio(Arc<Waker>),
    #[cfg(target_os = "linux")]
    Uring(uring::Waker),
    #[allow(dead_code)] // see `OtherWait`
    Task(TaskWaker),
}

/// Set by a shard that waits as a task, once it has a waker (before it `arm`s
/// for the first time).
pub(crate) type TaskWaker = Arc<std::sync::OnceLock<std::task::Waker>>;

/// server-mio with another wait: how a program that includes this file
/// (tools/fanout-tokio) runs its shards. Ingest, wake-ups, join workers,
/// options and statistics stay server-mio's.
#[derive(Clone, Copy)]
pub(crate) struct OtherWait {
    /// `impl` and `datapath` in the JSON line.
    pub(crate) name: &'static str,
    pub(crate) datapath: &'static str,
    pub(crate) shard: fn(ShardCtx, TaskWaker) -> ShardOut,
}

/// What a shard thread waits on.
enum ShardIo {
    Mio(ShardPoll),
    #[cfg(target_os = "linux")]
    Uring(Box<uring::Ring>),
    #[allow(dead_code)] // see `OtherWait`
    Task(OtherWait, TaskWaker),
}

/// A shard's wake-up, shared with the threads that feed it.
///
/// A producer wakes a shard only when the shard has said it is about to
/// sleep: `notify` after queueing work is one atomic swap while the shard
/// is running (it will look at its queue before it sleeps anyway) and one
/// eventfd write otherwise, so N batches queued during one turn of the
/// shard cost at most one wake-up, and none of them waits: a shard that is
/// awake takes them in the turn it is in or the one that follows at once.
///
/// The shard side must `arm`, then look at its queues once more, and only
/// then sleep. Both sides use `SeqCst`, so either the producer sees the
/// armed flag or the shard sees the queued work.
///
/// Aligned to its own cache lines: the flag is written by the shard on
/// every sleep and read by every producer.
#[repr(align(128))]
struct ShardWake {
    armed: AtomicBool,
    handle: WakeHandle,
    /// Wake-ups that reached the kernel.
    writes: AtomicU64,
}

impl ShardWake {
    fn new(handle: WakeHandle) -> Self {
        Self { armed: AtomicBool::new(false), handle, writes: AtomicU64::new(0) }
    }

    /// Producer: work was queued for the shard.
    #[inline]
    fn notify(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.force();
        }
    }

    /// Wakes the shard whatever it is doing (end of the run).
    fn force(&self) {
        self.writes.fetch_add(1, Ordering::Relaxed);
        match &self.handle {
            WakeHandle::Mio(w) => {
                let _ = w.wake();
            }
            #[cfg(target_os = "linux")]
            WakeHandle::Uring(w) => {
                w.wake();
            }
            WakeHandle::Task(w) => {
                if let Some(w) = w.get() {
                    w.wake_by_ref();
                }
            }
        }
    }

    /// Shard: about to sleep. Look at the queues again after this.
    #[inline]
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Shard: awake.
    #[inline]
    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

/// What the ingest threads need to hand a batch to the shards.
struct FanoutLinks {
    txs: Vec<mpsc::SyncSender<Arc<FanoutBatch>>>,
    wakes: Vec<Arc<ShardWake>>,
    contrib_to_shards: Vec<Vec<usize>>,
    /// Number of viewers per contributor (for `--serve-stats`).
    viewers_of: Vec<u32>,
}

/// What an ingest thread reports when it ends.
#[derive(Default)]
struct IngestOut {
    in_pkts: u64,
    fec_rec: u64,
    /// Batches a shard's full channel refused (each counted once per shard).
    dropped_batches: u64,
    turns: u64,
}

/// Fragments per batch: a contributor's burst is handed on in pieces of
/// this size, so the head of a large frame is on its way to the viewers
/// while the rest is still being delivered.
const INGEST_BATCH_MAX: usize = 64;
/// Longest sleep of an ingest thread with nothing due (µs).
const INGEST_MAX_SLEEP_US: u64 = 50_000;

/// The contributor sessions of one ingest thread.
struct Ingest<'a> {
    cids: Vec<usize>,
    socks: Vec<UdpSocket>,
    sessions: Vec<Session>,
    peers: Vec<Option<SocketAddr>>,
    served_at: Vec<u64>,
    builder: BatchBuilder,
    tx_buf: [u8; MAX_DATAGRAM_LEN],
    links: &'a FanoutLinks,
    /// `--serve-stats 1`.
    serve_stats: bool,
    out: IngestOut,
}

impl Ingest<'_> {
    /// Timers, delivery to the shards and feedback for contributor slot
    /// `i`. Returns whether anything was delivered or sent.
    fn serve(&mut self, i: usize, cur_us: u64) -> bool {
        let Some(peer) = self.peers[i] else {
            return false;
        };
        let mut progressed = false;
        self.served_at[i] = self.out.turns;
        let sess = &mut self.sessions[i];
        sess.on_timer(cur_us);
        // Everything deliverable now, also what a timer just released
        // (an expired hole): a deadline that is "now" is always served.
        loop {
            let builder = &mut self.builder;
            let got = sess.recv_batch_with(cur_us, INGEST_BATCH_MAX, |pkt, data| builder.push(pkt, data));
            if self.serve_stats {
                self.builder.serve = Some(ServeClock { born_us: cur_us, left: AtomicU32::new(self.links.viewers_of[self.cids[i]]) });
            }
            if let Some(batch) = self.builder.take(self.cids[i]) {
                self.out.in_pkts += got as u64;
                progressed = true;
                for &w in &self.links.contrib_to_shards[self.cids[i]] {
                    if self.links.txs[w].try_send(Arc::clone(&batch)).is_err() {
                        self.out.dropped_batches += 1;
                    }
                    self.links.wakes[w].notify();
                }
            }
            if got < INGEST_BATCH_MAX {
                break;
            }
        }
        while let Some((_, wlen)) = sess.poll_transmit(cur_us, &mut self.tx_buf) {
            let _ = self.socks[i].send_to(&self.tx_buf[..wlen], peer);
            progressed = true;
        }
        progressed
    }
}

/// One contributor ingest thread: receives, decrypts and reorders the
/// contributors `c % rx_threads == rt`, hands their fragments to the shards
/// and answers with feedback.
///
/// It sleeps until a datagram arrives or the earliest session deadline (a
/// feedback or NAK that is due, a hole to give up on), not on a fixed
/// tick: a tick woke each thread 1,000 times a second for about 25 batches.
fn run_ingest(rt: usize, rx_threads: usize, o: &ServerOpts, links: &FanoutLinks, stop: &AtomicBool, t0: Instant, end_us: u64) -> IngestOut {
    let cids: Vec<usize> = (0..o.contribs).filter(|c| c % rx_threads == rt).collect();
    let n = cids.len();
    let mut poll = Poll::new().expect("ingest poll");
    let mut socks = Vec::with_capacity(n);
    let mut sessions = Vec::with_capacity(n);
    for (i, &c) in cids.iter().enumerate() {
        let addr: SocketAddr = format!("{}:{}", o.listen_ip, o.contrib_base + c as u16).parse().unwrap();
        let std_s = bind_std_udp(addr, SOCK_BUF_CONTRIB);
        poll.registry().register(&std_s, Token(i), Interest::READABLE).unwrap();
        socks.push(std_s);
        let crypto = make_contrib_crypto(c, false, o.encrypt);
        sessions.push(make_session_with((o.contrib_feedback, RepairTiming::default()), (100 + c) as u32, o.contrib_rtt, o.contrib_lat, 2048, o.fec_win, o.mode, o.fec, crypto, false, true));
    }
    let mut ing = Ingest {
        cids,
        socks,
        sessions,
        peers: vec![None; n],
        served_at: vec![0; n],
        builder: BatchBuilder::new(),
        tx_buf: [0u8; MAX_DATAGRAM_LEN],
        links,
        serve_stats: o.serve_stats,
        out: IngestOut::default(),
    };
    let mut waiter = Waiter::new(64);
    let mut rx_buf = [0u8; MAX_DATAGRAM_LEN];
    // The last turn neither received, delivered nor sent anything.
    let mut idle = false;

    loop {
        let now_us = t0.elapsed().as_micros() as u64;
        // At the end, or when a shard has ended the run (`RING_DIED`).
        if now_us >= end_us || stop.load(Ordering::Relaxed) {
            stop.store(true, Ordering::Relaxed);
            for wk in &links.wakes {
                wk.force();
            }
            break;
        }
        let mut due = end_us.min(now_us + INGEST_MAX_SLEEP_US);
        for i in 0..n {
            if ing.peers[i].is_some() {
                if let Some(d) = ing.sessions[i].next_timeout_us(now_us) {
                    due = due.min(d);
                }
            }
        }
        let mut wait_us = due.saturating_sub(now_us);
        if wait_us == 0 && idle {
            // A deadline of "now" that the last turn could do nothing
            // about: do not spin on it.
            wait_us = 1_000;
        }
        let _ = waiter.wait(&mut poll, Some(Duration::from_micros(wait_us)));
        ing.out.turns += 1;
        let cur_us = t0.elapsed().as_micros() as u64;
        let mut progressed = false;

        // A contributor that sent something is served before the next
        // socket is read: its fragments do not wait for the others'.
        for ev in waiter.iter() {
            let i = ev.token.0;
            loop {
                match ing.socks[i].recv_from(&mut rx_buf) {
                    Ok((len, peer)) if len > 0 => {
                        ing.peers[i] = Some(peer);
                        ing.sessions[i].on_datagram(cur_us, &mut rx_buf[..len]);
                        progressed = true;
                    }
                    _ => break,
                }
            }
            progressed |= ing.serve(i, cur_us);
        }
        // Timers of the others.
        for i in 0..n {
            if ing.served_at[i] != ing.out.turns {
                progressed |= ing.serve(i, cur_us);
            }
        }
        idle = !progressed;
    }
    ing.out.fec_rec = ing.sessions.iter().map(|s| s.stats().pkts_fec_recovered).sum();
    ing.out
}

/// `--hold-trains`, `--hold-kb` and `--hold-pkts`, or the older
/// `--uring-batch-kb N` (bytes only; 0: every train by itself).
fn parse_hold(args: &[String]) -> Hold {
    parse_hold_or(args, DEFAULT_HOLD)
}

/// [`parse_hold`] with `default` for what is not given.
fn parse_hold_or(args: &[String], default: Hold) -> Hold {
    match arg_u64(args, "--uring-batch-kb", u64::MAX) as usize {
        usize::MAX => Hold {
            trains: (arg_u64(args, "--hold-trains", default.trains as u64) as usize).max(1),
            bytes: (arg_u64(args, "--hold-kb", default.bytes as u64 >> 10) as usize) << 10,
            pkts: arg_u64(args, "--hold-pkts", default.pkts as u64) as usize,
        },
        0 => Hold::NONE,
        kb => Hold { trains: usize::MAX, bytes: kb << 10, pkts: usize::MAX },
    }
}

fn parse_server_opts(args: &[String], default_shard_mode: &str) -> (ServerOpts, Vec<ViewerSpec>) {
    let contribs = arg_u64(args, "--contribs", 4) as usize;
    let heavy_viewers = arg_u64(args, "--heavy-viewers", 0) as usize;
    let aud_spec = arg_str(args, "--aud-groups", "127.0.0.1:20480:128:20:80");
    let _churn_per_group = arg_u64(args, "--churn-per-group", 0) as usize;
    let workers = arg_u64(args, "--workers", 8).max(1) as usize;
    let o = ServerOpts {
        listen_ip: arg_str(args, "--listen-ip", "0.0.0.0"),
        contrib_base: arg_u64(args, "--contrib-base", 19000) as u16,
        contribs,
        shard_mode: arg_str(args, "--shard-mode", default_shard_mode),
        workers,
        secs: arg_u64(args, "--secs", 11),
        contrib_rtt: arg_u64(args, "--contrib-rtt-ms", 15),
        contrib_lat: arg_u64(args, "--contrib-lat-ms", 50),
        contrib_feedback: parse_feedback(&arg_str(args, "--contrib-feedback", "steady")),
        fec_win: arg_u64(args, "--fec-window", 48) as u16,
        ring_slots: arg_u64(args, "--ring-slots", 1024) as usize,
        mode: parse_mode(&arg_str(args, "--mode", "immediate")),
        fec: parse_fec(&arg_str(args, "--fec", "adaptive")),
        repairs: parse_repairs(args),
        encrypt: arg_u64(args, "--encrypt", 1) != 0,
        use_gso: arg_u64(args, "--gso", 1) != 0,
        max_train: (arg_u64(args, "--max-train", MAX_GSO_BYTES as u64) as usize).min(MAX_GSO_BYTES),
        continue_capped: arg_u64(args, "--continue-capped", 0) != 0,
        join_workers: arg_u64(args, "--join-workers", default_join_workers(workers) as u64) as usize,
        uring_shared_sock: match arg_str(args, "--uring-sock", "shared").as_str() {
            "shared" => true,
            "connected" => false,
            other => panic!("--uring-sock {other}: expected connected or shared"),
        },
        hold: parse_hold(args),
        ring_hold: ring_hold::parse_ring_hold(args, workers),
        uring_arena_kb: (arg_u64(args, "--uring-arena-kb", 256) as usize).clamp(64, 16 << 10),
        no_uring: arg_u64(args, "--no-uring", 0) != 0,
        serve_stats: arg_u64(args, "--serve-stats", 0) != 0,
        pin: arg_u64(args, "--pin", 0) != 0,
        feedback_wait_us: arg_u64(args, "--feedback-wait-us", 0) as u32,
    };
    let mut viewers = parse_aud_groups(&aud_spec, contribs, heavy_viewers);
    let distances = parse_distances(args);
    for v in &mut viewers {
        (v.rtt_ms, v.lat_ms) = distance_of(&distances, v.id, contribs).unwrap_or((v.rtt_ms, v.lat_ms));
    }
    (o, viewers)
}

/// Viewers to shards (`--shard-mode`).
///
/// - `split`, the default: every contributor's audience is cut into equal
///   runs, one per shard. Each shard gets the same share of every stream, so
///   the load is even whatever the streams' rates and audiences are, and a
///   frame is sent to its audience by all shards at once. With the lab's
///   uniform audiences this is exactly `contiguous`.
/// - `contiguous`, the default up to d84e94a: the list of viewers is cut into
///   runs. Neighbours share a shard, so a block of viewers of heavy streams
///   overloads the shards it falls on (the lab's F4: 94.6% delivered).
/// - `striped`: viewer `i` goes to shard `i % workers`. That spreads such a
///   block (F4: 99.99%), but viewer `i` also watches stream `i % contribs`:
///   when the two numbers share a factor, a stream's whole audience sits on
///   a few shards (with 8 and 8 on a single one), which serve it one viewer
///   after the other while the rest idle.
/// - `dealt`: like `split`, but each stream's viewers are dealt to the shards
///   one by one instead of in runs. Viewers next to each other in the list
///   often have a network in common (and so its losses, which cost server
///   time): `split` gives such a block to one or two shards, this to all.
///   The price: feedback that arrives together also wakes more shards. At
///   low load that was about twice the context switches and more CPU. With
///   the shards busy all the time it cost nothing extra, and `dealt`
///   delivered every frame where `split` lost up to 8% (512 viewers of one
///   stream, the first 64 with loss; 7 runs each on a shared machine).
fn assign_shards(viewers: &[ViewerSpec], workers: usize, shard_mode: &str) -> Vec<Vec<ViewerSpec>> {
    let total = viewers.len();
    let mut shard_viewers: Vec<Vec<ViewerSpec>> = (0..workers).map(|_| Vec::new()).collect();
    let contribs = viewers.iter().map(|v| v.contrib_id + 1).max().unwrap_or(0);
    if shard_mode == "dealt" {
        // Each stream starts at the shard after the one that got the last
        // viewer of the stream before it, so shard sizes differ by one at
        // most here too.
        let mut next = vec![0; contribs + 1];
        viewers.iter().for_each(|v| next[v.contrib_id + 1] += 1);
        (0..contribs).for_each(|c| next[c + 1] += next[c]);
        for v in viewers {
            shard_viewers[next[v.contrib_id] % workers].push(v.clone());
            next[v.contrib_id] += 1;
        }
        return shard_viewers;
    }
    if shard_mode == "split" {
        let mut left: Vec<usize> = vec![0; contribs];
        for v in viewers {
            left[v.contrib_id] += 1;
        }
        // Per contributor: how many viewers each shard takes. What does not
        // divide evenly goes to one shard after the other, across the
        // contributors, so that shard sizes differ by one at most.
        let mut next = 0;
        let mut quota: Vec<Vec<usize>> = Vec::with_capacity(contribs);
        for &n in &left {
            let mut q = vec![n / workers; workers];
            for _ in 0..n % workers {
                q[next] += 1;
                next = (next + 1) % workers;
            }
            quota.push(q);
        }
        let mut at = vec![0; contribs];
        for v in viewers {
            let c = v.contrib_id;
            while quota[c][at[c]] == 0 {
                at[c] += 1;
            }
            quota[c][at[c]] -= 1;
            shard_viewers[at[c]].push(v.clone());
        }
        return shard_viewers;
    }
    assert!(matches!(shard_mode, "contiguous" | "striped"), "--shard-mode {shard_mode}: expected split, contiguous, striped or dealt");
    for (i, v) in viewers.iter().enumerate() {
        let w = if shard_mode == "striped" { i % workers } else { (i * workers) / total.max(1) };
        shard_viewers[w].push(v.clone());
    }
    shard_viewers
}

pub(crate) fn run_server_mio(args: &[String]) -> String {
    run_fanout_server(args, false, None)
}

/// `server-uring`: server-mio's ingest, shards and join workers, with the
/// shards on io_uring (`shard_uring`). Where the kernel has no usable
/// io_uring (or the platform none at all) it says so on stderr and serves
/// with server-mio's epoll shards; the JSON line's `datapath` tells which.
fn run_server_uring(args: &[String]) -> String {
    run_fanout_server(args, true, None)
}

#[cfg(not(target_os = "linux"))]
fn make_rings(_o: &ServerOpts, _shard_viewers: &[Vec<ViewerSpec>]) -> Result<Vec<(ShardIo, WakeHandle)>, String> {
    Err("io_uring is Linux only".into())
}

pub(crate) fn run_fanout_server(args: &[String], want_uring: bool, other: Option<OtherWait>) -> String {
    let (o, viewers) = parse_server_opts(args, DEFAULT_SHARD_MODE);
    let o = Arc::new(o);
    let workers = o.workers;
    let total_viewers = viewers.len();
    let mut shard_viewers = assign_shards(&viewers, workers, &o.shard_mode);

    // What each shard waits on and how it is woken: a ring, or epoll.
    let mut shard_ios: Vec<(ShardIo, WakeHandle)> = Vec::with_capacity(workers);
    if want_uring {
        match make_rings(&o, &shard_viewers) {
            Ok(rings) => shard_ios = rings,
            Err(why) => eprintln!("server-uring: io_uring is not available here ({why}); serving with server-mio's epoll path"),
        }
    }
    let mut datapath = if shard_ios.is_empty() { "epoll" } else { "io_uring" };
    if let Some(other) = other {
        datapath = other.datapath;
        shard_ios.extend((0..workers).map(|_| TaskWaker::default()).map(|w| (ShardIo::Task(other, w.clone()), WakeHandle::Task(w))));
    }
    if shard_ios.is_empty() {
        for _ in 0..workers {
            let (p, wk) = ShardPoll::new(o.feedback_wait_us > 0).expect("shard poll");
            shard_ios.push((ShardIo::Mio(p), WakeHandle::Mio(wk)));
        }
    }

    // Create bounded channels for each fanout shard
    let mut shard_rxs = Vec::with_capacity(workers);
    let mut shard_polls = Vec::with_capacity(workers);
    let mut links = FanoutLinks {
        txs: Vec::with_capacity(workers),
        wakes: Vec::with_capacity(workers),
        contrib_to_shards: (0..o.contribs).map(|_| Vec::new()).collect(),
        viewers_of: vec![0; o.contribs],
    };
    for v in &viewers {
        links.viewers_of[v.contrib_id] += 1;
    }
    for (w, (io, wake)) in shard_ios.into_iter().enumerate() {
        let (tx, rx) = mpsc::sync_channel::<Arc<FanoutBatch>>(2048);
        shard_polls.push(io);
        links.wakes.push(Arc::new(ShardWake::new(wake)));
        links.txs.push(tx);
        shard_rxs.push(rx);
        for c in 0..o.contribs {
            if shard_viewers[w].iter().any(|v| v.contrib_id == c) {
                links.contrib_to_shards[c].push(w);
            }
        }
    }

    let u0 = read_proc_usage();
    let t0 = Instant::now();
    let end_us = o.secs * 1_000_000;
    let stop = Arc::new(AtomicBool::new(false));

    let shard_sizes: Vec<usize> = shard_viewers.iter().map(Vec::len).collect();
    let (join_tx, join_pool, mut done_rxs) = join_queues(&shard_sizes);
    let join_tx = (o.join_workers > 0).then_some(join_tx);

    let (outs, ins): (Vec<ShardOut>, Vec<IngestOut>) = std::thread::scope(|sc| {
        for _ in 0..o.join_workers {
            let (pool, encrypt, wakes, stop) = (&join_pool, o.encrypt, &links.wakes[..], &*stop);
            sc.spawn(move || run_join_worker(pool, encrypt, wakes, stop));
        }

        // Spawn W fanout shards
        let mut shard_handles = Vec::with_capacity(workers);
        for (w, ((poll, rx), done_rx)) in shard_polls.drain(..).zip(shard_rxs.drain(..)).zip(done_rxs.drain(..)).enumerate() {
            let cx = ShardCtx {
                w,
                viewers: std::mem::take(&mut shard_viewers[w]),
                rx,
                join_tx: join_tx.clone(),
                done_rx,
                wake: Arc::clone(&links.wakes[w]),
                opts: Arc::clone(&o),
                stop: Arc::clone(&stop),
                t0,
                end_us,
            };
            shard_handles.push(sc.spawn(move || {
                let pinned = cx.opts.pin.then(|| pin_shard(cx.w)).flatten();
                let out = match poll {
                    ShardIo::Mio(poll) => shard_mio(cx, poll),
                    #[cfg(target_os = "linux")]
                    ShardIo::Uring(ring) => shard_uring(cx, ring),
                    ShardIo::Task(other, waker) => (other.shard)(cx, waker),
                };
                ShardOut { pinned, ..out }
            }));
        }
        // The workers end when the last shard has dropped its sender.
        drop(join_tx);

        // Spawn contributor RX ingest threads (min(contribs, 4))
        let rx_threads = o.contribs.min(4).max(1);
        let mut ingest_handles = Vec::with_capacity(rx_threads);
        for rt in 0..rx_threads {
            let (o, links, stop) = (&*o, &links, &*stop);
            ingest_handles.push(sc.spawn(move || run_ingest(rt, rx_threads, o, links, stop, t0, end_us)));
        }

        (
            shard_handles.into_iter().map(|h| h.join().expect("shard thread")).collect(),
            ingest_handles.into_iter().map(|h| h.join().expect("ingest thread")).collect(),
        )
    });

    let wall_s = t0.elapsed().as_secs_f64();
    let u1 = read_proc_usage();
    let mut tot = ShardOut::default();
    let mut wcpus_json: Vec<String> = Vec::with_capacity(outs.len());
    let mut wpkts_json: Vec<String> = Vec::with_capacity(outs.len());
    let mut fan_us: Vec<i64> = Vec::new();
    for so in &outs {
        tot.wire_pkts += so.wire_pkts;
        tot.wire_bytes += so.wire_bytes;
        tot.handshakes += so.handshakes;
        tot.turns += so.turns;
        tot.syscalls += so.syscalls;
        tot.ring_enters += so.ring_enters;
        tot.enq_full += so.enq_full;
        tot.send_errors += so.send_errors;
        tot.joins_refused += so.joins_refused;
        tot.joins_repeated += so.joins_repeated;
        tot.mid_submits += so.mid_submits;
        tot.full_submits += so.full_submits;
        tot.rx_unknown += so.rx_unknown;
        tot.ring_errors += so.ring_errors;
        tot.closed_waits += so.closed_waits;
        for (sum, n) in tot.extra.iter_mut().zip(so.extra) {
            *sum += n;
        }
        fan_us.extend(so.fan_us.iter().map(|&us| i64::from(us)));
        wcpus_json.push(format!("{:.1}", so.cpu_ms));
        wpkts_json.push(so.wire_pkts.to_string());
    }
    let in_pkts: u64 = ins.iter().map(|i| i.in_pkts).sum();
    let in_fec_rec: u64 = ins.iter().map(|i| i.fec_rec).sum();
    let dropped_batches: u64 = ins.iter().map(|i| i.dropped_batches).sum();
    let ingest_turns: u64 = ins.iter().map(|i| i.turns).sum();
    let wakes: u64 = links.wakes.iter().map(|w| w.writes.load(Ordering::Relaxed)).sum();
    let mbps = (tot.wire_bytes as f64 * 8.0) / (wall_s.max(0.001) * 1_000_000.0);
    let name = other.map_or(if want_uring { "rust-uring" } else { "rust-mio" }, |o| o.name);
    let uring_sock = match (datapath, o.uring_shared_sock) {
        ("io_uring", true) => "shared",
        ("io_uring", false) => "connected",
        _ => "",
    };
    let mut more = format!(",\"per_worker_pkts\":[{}]", wpkts_json.join(","));
    let [fec, resent, coded] = tot.extra;
    more += &format!(",\"out_fec\":{fec},\"out_resent\":{resent},\"out_coded\":{coded}");
    if o.pin {
        let cpus: Vec<String> = outs.iter().filter_map(|so| so.pinned).map(|c| c.to_string()).collect();
        more += &format!(",\"pinned_cpus\":[{}]", cpus.join(","));
    }
    if o.feedback_wait_us > 0 {
        more += &format!(",\"feedback_wait_us\":{},\"closed_waits\":{}", o.feedback_wait_us, tot.closed_waits);
    }
    if o.serve_stats {
        fan_us.sort_unstable();
        let p = |p| pct_ms(&fan_us, p);
        more += &format!(
            ",\"fan_batches\":{},\"fan_p50_ms\":{:.3},\"fan_p95_ms\":{:.3},\"fan_p99_ms\":{:.3},\"fan_max_ms\":{:.3}",
            fan_us.len(),
            p(50),
            p(95),
            p(99),
            p(100)
        );
    }
    // The first fields are the line the lab has always parsed; the counters
    // after `per_worker_cpu_ms` are additions.
    format!(
        "{{\"impl\":\"{name}\",\"role\":\"fanout-server\",\"shard_mode\":\"{}\",\"contribs\":{},\"viewers\":{total_viewers},\"workers\":{},\"gso\":{},\"in_pkts\":{in_pkts},\"in_fec_rec\":{in_fec_rec},\"out_wire_pkts\":{},\"out_wire_mbps\":{mbps:.2},\"churn_handshakes\":{},\"wall_s\":{wall_s:.3},\"cpu_ms\":{:.1},\"user_ms\":{:.1},\"sys_ms\":{:.1},\"vol_ctx\":{},\"invol_ctx\":{},\"rss_mb\":{:.2},\"per_worker_cpu_ms\":[{}],\"turns\":{},\"syscalls\":{},\"ring_enters\":{},\"enq_full\":{},\"send_errors\":{},\"dropped_batches\":{dropped_batches},\"ingest_turns\":{ingest_turns},\"shard_wakes\":{wakes},\"join_workers\":{},\"joins_refused\":{},\"joins_repeated\":{},\"datapath\":\"{datapath}\",\"uring_sock\":\"{uring_sock}\",\"mid_submits\":{},\"full_submits\":{},\"rx_unknown\":{},\"ring_errors\":{}{more}}}",
        o.shard_mode,
        o.contribs,
        o.workers,
        usize::from(o.use_gso),
        tot.wire_pkts,
        tot.handshakes,
        (u1.user_ms + u1.sys_ms) - (u0.user_ms + u0.sys_ms),
        u1.user_ms - u0.user_ms,
        u1.sys_ms - u0.sys_ms,
        u1.vol_ctx.saturating_sub(u0.vol_ctx),
        u1.invol_ctx.saturating_sub(u0.invol_ctx),
        u1.rss_mb,
        wcpus_json.join(","),
        tot.turns,
        tot.syscalls,
        tot.ring_enters,
        tot.enq_full,
        tot.send_errors,
        o.join_workers,
        tot.joins_refused,
        tot.joins_repeated,
        tot.mid_submits,
        tot.full_submits,
        tot.rx_unknown,
        tot.ring_errors
    )
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: fanout_bench <contrib-tx|aud-rx|server-mio|server-uring> [flags...]");
        std::process::exit(2);
    }
    let line = match args[1].as_str() {
        "contrib-tx" => run_contrib_tx(&args[2..]),
        "aud-rx" => run_aud_rx(&args[2..]),
        "server-mio" => run_server_mio(&args[2..]),
        "server-uring" => run_server_uring(&args[2..]),
        other => {
            eprintln!("unknown subcommand: {other}");
            std::process::exit(2);
        }
    };
    println!("{line}");
    if RING_DIED.load(Ordering::Relaxed) {
        std::process::exit(1);
    }
}

// =============================================================================
// TESTS (run by `cargo test` through wavey-rt-mio/tests/fanout_bench.rs)
// =============================================================================

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// Hands out UDP port ranges on 127.0.0.1 that are free right now and
    /// that no other test of this process was given. They lie below the ports
    /// the kernel picks for a socket that does not ask for one (32,768 and up on
    /// Linux). A server socket that is given a port of a range handed out here
    /// makes the audience's bind fail, or the two share it and what viewers
    /// send to the server goes to the audience's more specific address.
    fn free_ports(n: u16) -> u16 {
        const RANGE: std::ops::Range<u16> = 10_000..21_000;
        static NEXT: StdMutex<u16> = StdMutex::new(0);
        let mut next = NEXT.lock().unwrap();
        if *next == 0 {
            *next = RANGE.start + (std::process::id() % 32) as u16 * 256;
        }
        loop {
            let base = if *next + n > RANGE.end { RANGE.start } else { *next };
            *next = base + n;
            let free = (0..n).all(|i| UdpSocket::bind(("127.0.0.1", base + i)).is_ok());
            if free {
                return base;
            }
        }
    }

    /// A number out of one of the harness's JSON lines.
    pub(crate) fn jnum(line: &str, key: &str) -> f64 {
        let pat = format!("\"{key}\":");
        let at = line.find(&pat).unwrap_or_else(|| panic!("no {key} in {line}")) + pat.len();
        let rest = &line[at..];
        let end = rest.find([',', '}']).unwrap();
        rest[..end].trim().parse().unwrap_or_else(|_| panic!("{key} is not a number in {line}"))
    }

    pub(crate) fn jstr<'a>(line: &'a str, key: &str) -> &'a str {
        let pat = format!("\"{key}\":\"");
        let at = line.find(&pat).unwrap_or_else(|| panic!("no {key} in {line}")) + pat.len();
        let rest = &line[at..];
        &rest[..rest.find('"').unwrap()]
    }

    fn argv(s: String) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    pub(crate) struct Lab {
        pub(crate) contribs: usize,
        pub(crate) viewers: usize,
        pub(crate) shards: usize,
        pub(crate) churn: usize,
        pub(crate) rate_mbps: f64,
        pub(crate) fps: u64,
        pub(crate) secs: u64,
    }

    impl Default for Lab {
        fn default() -> Self {
            Lab { contribs: 2, viewers: 12, shards: 2, churn: 0, rate_mbps: 0.5, fps: 24, secs: 2 }
        }
    }

    /// Each lab here opens two or three sockets per viewer and the tests run
    /// side by side: more than the 1,024 descriptors a process may have open
    /// unless it asks.
    fn raise_descriptor_limit() {
        #[cfg(unix)]
        {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
                // SAFETY: both calls get a valid `rlimit`.
                unsafe {
                    if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
                        // macOS refuses more than OPEN_MAX, 10,240.
                        lim.rlim_cur = lim.rlim_cur.max(lim.rlim_max.min(10_240));
                        libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
                    }
                }
            });
        }
    }

    pub(crate) struct LabOut {
        pub(crate) server: String,
        pub(crate) aud: String,
    }

    /// contrib-tx -> the server mode under test -> aud-rx, all in this
    /// process over loopback: the three roles exactly as the lab starts them.
    pub(crate) fn run_lab(lab: &Lab, server: fn(&[String]) -> String, extra: &str) -> LabOut {
        run_lab_with(lab, server, extra, "")
    }

    /// `run_lab` with options for contrib-tx and aud-rx (`peers`) as well.
    fn run_lab_with(lab: &Lab, server: fn(&[String]) -> String, extra: &str, peers: &str) -> LabOut {
        raise_descriptor_limit();
        let Lab { contribs, viewers, shards, churn, rate_mbps, fps, secs } = *lab;
        let cbase = free_ports(contribs as u16);
        let vbase = free_ports(viewers as u16);
        let aud_args = argv(format!(
            "--listen-ip 127.0.0.1 --base-port {vbase} --viewers {viewers} --contribs {contribs} \
             --churn-viewers {churn} --churn-ms 250 --fps {fps} --secs {secs} --wait-s {} --rtt-ms 2 \
             --latency-ms 200 --workers 2 {peers}",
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
             --fps {fps} --secs {secs} --rtt-ms 2 --workers 1 {peers}"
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
    pub(crate) fn assert_delivered(out: &LabOut, lab: &Lab) {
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
    fn server_mio_delivers_with_every_shard_mode() {
        let lab = Lab::default();
        for mode in ["contiguous", "striped", "split", "dealt"] {
            let out = run_lab(&lab, run_server_mio, &format!("--shard-mode {mode}"));
            assert_eq!(jstr(&out.server, "shard_mode"), mode);
            assert_delivered(&out, &lab);
        }
    }

    /// `--serve-stats 1`: a batch is counted once, by the shard that served
    /// the last of its viewers, whatever the assignment.
    #[test]
    fn serve_stats_count_every_batch_once() {
        let lab = Lab::default();
        let out = run_lab(&lab, run_server_mio, "");
        assert!(!out.server.contains("fan_"), "{}", out.server);
        for mode in ["split", "striped", "dealt"] {
            let out = run_lab(&lab, run_server_mio, &format!("--serve-stats 1 --shard-mode {mode}"));
            assert_delivered(&out, &lab);
            // 2 fragments a frame: one batch per frame, or two.
            let (n, frames) = (jnum(&out.server, "fan_batches"), (lab.contribs as u64 * lab.fps * lab.secs) as f64);
            assert!(n >= frames * 0.9 && n <= frames * 2.0, "{n} batches for {frames} frames: {}", out.server);
            assert!(jnum(&out.server, "fan_max_ms") >= jnum(&out.server, "fan_p50_ms"), "{}", out.server);
            let line = &out.server[out.server.find("\"per_worker_pkts\":[").unwrap() + 19..];
            let sent: f64 = line[..line.find(']').unwrap()].split(',').map(|n| n.parse::<f64>().unwrap()).sum();
            assert_eq!(sent, jnum(&out.server, "out_wire_pkts"), "{}", out.server);
        }
    }

    /// `--serve-stats 1` on io_uring with trains that wait for each other:
    /// a batch counts as sent once the kernel has its trains, not when they
    /// are queued.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_queued_batch_counts_as_sent_after_the_submit_that_carries_it() {
        if let Err(e) = uring::probe() {
            eprintln!("skipped: {e}");
            return;
        }
        let (tx, rx) = udp_pair();
        let mut ring = uring::Ring::new(&uring::Config::default()).unwrap();
        let id = ring.register_socket(&tx, 0).unwrap();
        ring.submit().unwrap();
        let viewers = |n| Arc::new(FanoutBatch {
            contrib_id: 0,
            frags: Vec::new(),
            bytes: Arc::from(&[][..]),
            serve: Some(ServeClock { born_us: 0, left: AtomicU32::new(n) }),
        });
        let mut st = ShardState::new(parse_aud_groups("127.0.0.1:9:2:2:80", 1, 0), &parse_server_opts(&argv("--contribs 1".into()), "split").0);
        for (hold, waits) in [(Hold { trains: 32, bytes: 1 << 20, pkts: usize::MAX }, true), (Hold::NONE, false)] {
            let mut rf = RingFlusher::new(hold, 0, Instant::now());
            // The first batch is for this shard's two viewers only, the second
            // also for two of another shard, who have not had it yet.
            st.pend.extend([viewers(2), viewers(4)]);
            st.stage();
            rf.send_datagram(&mut ring, id, None, b"train");
            rf.staged_queued(&ring, &st, 0);
            st.unstage();
            assert_eq!(rf.unsent.len(), if waits { 2 } else { 0 });
            if waits {
                assert_eq!(rf.fan_us.len(), 0, "counted while its trains were queued");
                assert_eq!(drain_count(&rx), 0);
                rf.submit(&mut ring);
            }
            assert_eq!((rf.unsent.len(), rf.fan_us.len()), (0, 1));
            assert_eq!(drain_count(&rx), 1);
        }

        // The whole server: every batch once, and with a submit of its own.
        let lab = Lab::default();
        for kb in [0, 256] {
            let out = run_lab(&lab, run_server_uring, &format!("--serve-stats 1 --uring-batch-kb {kb}"));
            assert_delivered(&out, &lab);
            let (n, frames) = (jnum(&out.server, "fan_batches"), (lab.contribs as u64 * lab.fps * lab.secs) as f64);
            assert!(n >= frames * 0.9 && n <= frames * 2.0, "{n} batches for {frames} frames: {}", out.server);
            assert!(jnum(&out.server, "mid_submits") >= frames * 0.9, "{}", out.server);
        }
    }

    /// `--pin 1`: every shard on a processor of its own as long as there are
    /// enough, then going round; and the server says where they were.
    #[cfg(target_os = "linux")]
    #[test]
    fn pinned_shards_run_on_different_processors() {
        let may = allowed_cpus();
        for w in 0..may.len() + 2 {
            let (said, is) = std::thread::spawn(move || (pin_shard(w), allowed_cpus())).join().unwrap();
            assert_eq!(is, [may[w % may.len()]], "shard {w}");
            assert_eq!(said, Some(is[0]));
        }
        assert_eq!(allowed_cpus(), may, "this thread is where it was");

        let lab = Lab { shards: 3, ..Lab::default() };
        for (server, mode) in [(run_server_mio as fn(&[String]) -> String, "split"), (run_server_mio, "dealt"), (run_server_uring, "split")] {
            let out = run_lab(&lab, server, &format!("--shard-mode {mode} --pin 1"));
            assert_delivered(&out, &lab);
            let want: Vec<String> = (0..3).map(|w| may[w % may.len()].to_string()).collect();
            assert!(out.server.contains(&format!("\"pinned_cpus\":[{}]", want.join(","))), "{want:?}: {}", out.server);
        }
        assert!(!run_lab(&lab, run_server_mio, "").server.contains("pinned"));
    }

    fn ids(shards: &[Vec<ViewerSpec>]) -> Vec<Vec<usize>> {
        shards.iter().map(|sv| sv.iter().map(|v| v.id).collect()).collect()
    }

    /// runtime-fanout-7: the default assignment gives every shard an equal
    /// part of every contributor's audience: even load when some streams are
    /// heavy, and no stream left to a few shards. For uniform audiences it is
    /// the old default, viewer for viewer.
    #[test]
    fn the_default_assignment_splits_every_audience_evenly_over_the_shards() {
        let viewers = |contribs: usize, n: usize, heavy: usize| {
            let args = argv(format!("--contribs {contribs} --heavy-viewers {heavy} --aud-groups 127.0.0.1:10000:{n}:2:80"));
            let (o, viewers) = parse_server_opts(&args, DEFAULT_SHARD_MODE);
            assert_eq!(o.shard_mode, "split");
            viewers
        };
        // Per shard, how many viewers of each contributor.
        let shares = |shards: &[Vec<ViewerSpec>], contribs: usize| -> Vec<Vec<usize>> {
            shards.iter().map(|sv| (0..contribs).map(|c| sv.iter().filter(|v| v.contrib_id == c).count()).collect()).collect()
        };

        // The lab's uniform shapes: the old default exactly.
        for (contribs, n, workers) in [(4, 256, 8), (8, 512, 8), (8, 1024, 8), (8, 2048, 8), (16, 512, 8), (4, 256, 4)] {
            let vs = viewers(contribs, n, 0);
            assert_eq!(ids(&assign_shards(&vs, workers, "split")), ids(&assign_shards(&vs, workers, "contiguous")), "{contribs} -> {n}");
        }
        // Striped puts a stream's whole audience on one shard here.
        let striped = shares(&assign_shards(&viewers(8, 1024, 0), 8, "striped"), 8);
        assert_eq!(striped[3], [0, 0, 0, 128, 0, 0, 0, 0]);

        // F4: the first 128 of 512 viewers watch the two heavy streams.
        let f4 = viewers(8, 512, 128);
        for sh in shares(&assign_shards(&f4, 8, "split"), 8) {
            assert_eq!(sh, [8; 8]);
        }
        let heavy = |mode: &str| -> Vec<usize> { assign_shards(&f4, 8, mode).iter().map(|sv| sv.iter().filter(|v| v.id < 128).count()).collect() };
        assert_eq!(heavy("contiguous"), [64, 64, 0, 0, 0, 0, 0, 0]);
        assert_eq!(heavy("split"), [16; 8]);

        // Whatever the numbers: every viewer once, each audience and the
        // shards even to within one viewer.
        for (contribs, n, heavy, workers) in [(3, 100, 0, 7), (5, 3, 0, 4), (16, 33, 9, 8), (1, 10, 0, 3), (7, 500, 130, 6), (4, 0, 0, 4), (2, 9, 0, 1)] {
            let vs = viewers(contribs, n, heavy);
            for mode in ["split", "dealt"] {
                let shards = assign_shards(&vs, workers, mode);
                assert_eq!(shards.len(), workers);
                let mut all: Vec<usize> = ids(&shards).concat();
                all.sort_unstable();
                assert_eq!(all, (0..n).collect::<Vec<_>>());
                let spread = |v: Vec<usize>| v.iter().max().unwrap() - v.iter().min().unwrap();
                assert!(spread(shards.iter().map(Vec::len).collect()) <= 1, "{contribs} {n} {heavy} {workers}");
                let sh = shares(&shards, contribs);
                for c in 0..contribs {
                    assert!(spread(sh.iter().map(|s| s[c]).collect()) <= 1, "contributor {c} of {contribs} {n} {heavy} {workers}");
                }
            }
        }
        // A block of neighbours of one stream: one shard's with `split`,
        // everybody's when dealt.
        let block = |mode: &str| -> Vec<usize> { assign_shards(&viewers(1, 256, 0), 8, mode).iter().map(|sv| sv.iter().filter(|v| v.id < 32).count()).collect() };
        assert_eq!((block("split"), block("dealt")), (vec![32, 0, 0, 0, 0, 0, 0, 0], vec![4; 8]));

        // And the server reports what it used.
        let lab = Lab::default();
        let out = run_lab(&lab, run_server_mio, "");
        assert_eq!(jstr(&out.server, "shard_mode"), "split");
    }

    /// A mode this server does not have is refused, not served as another one
    /// under the name asked for.
    #[test]
    #[should_panic(expected = "--shard-mode steal: expected")]
    fn an_unknown_shard_mode_is_refused() {
        assign_shards(&[], 2, "steal");
    }

    /// The mass re-key end to end: every viewer asks in the same instant
    /// (`--churn-align 1`), twice. Each request is answered with one key
    /// exchange and none is refused.
    #[test]
    fn a_mass_rekey_is_served_whole_by_every_server() {
        let lab = Lab { contribs: 4, viewers: 160, churn: 160, shards: 4, secs: 3, ..Lab::default() };
        for server in [run_server_mio as fn(&[String]) -> String, run_server_uring] {
            let out = run_lab_with(&lab, server, "", "--churn-align 1");
            assert_eq!(jnum(&out.aud, "bad_stamps"), 0.0, "{}", out.aud);
            assert_eq!(jnum(&out.server, "joins_refused"), 0.0, "{}", out.server);
            let joins = jnum(&out.aud, "churn_joins");
            assert!(joins >= 160.0, "{}", out.aud);
            // One exchange per re-key (a WVJA lost on a busy machine leaves
            // an exchange without its join).
            let exchanges = jnum(&out.server, "churn_handshakes");
            assert!(exchanges >= joins && exchanges <= joins * 1.05, "{} / {}", out.server, out.aud);
        }
    }

    /// `--delay-stats 1` adds the frames' age and the spread between a
    /// frame's viewers to aud-rx's line; without it the line is what the lab
    /// has always parsed.
    #[test]
    fn delay_stats_show_who_is_served_last() {
        // Two frames of one stream: viewers 0, 2 and 5 ms behind the first,
        // then 0 and 1 ms.
        let done = |frame, done_us, delay_us| FrameDone { contrib: 1, frame, done_us, delay_us };
        let line = delay_stats_json(vec![done(0, 12_000, 4_000), done(1, 51_000, 2_000), done(0, 10_000, 2_000), done(0, 15_000, 7_000), done(1, 50_000, 1_000)], true);
        let line = format!("{{{line}}}");
        assert_eq!((jnum(&line, "delay_p50_ms"), jnum(&line, "delay_p99_ms")), (2.0, 7.0), "{line}");
        assert_eq!((jnum(&line, "behind_p50_ms"), jnum(&line, "behind_p99_ms")), (1.0, 5.0), "{line}");
        assert_eq!((jnum(&line, "last_p50_ms"), jnum(&line, "last_p95_ms")), (5.0, 5.0), "{line}");
        assert_eq!((jnum(&line, "first_p50_ms"), jnum(&line, "first_p95_ms")), (2.0, 2.0), "{line}");
        assert_eq!(delay_stats_json(Vec::new(), false).matches("0.000").count(), 10);

        let lab = Lab::default();
        let out = run_lab(&lab, run_server_mio, "");
        assert!(!out.aud.contains("delay_") && !out.aud.contains("behind_"), "{}", out.aud);
        let out = run_lab_with(&lab, run_server_mio, "", "--delay-stats 1");
        assert_delivered(&out, &lab);
        let (d50, d99) = (jnum(&out.aud, "delay_p50_ms"), jnum(&out.aud, "delay_p99_ms"));
        assert!(d50 > 0.0 && d50 < 5_000.0 && d99 >= d50, "one host, one clock: {}", out.aud);
        assert!(jnum(&out.aud, "last_p50_ms") >= jnum(&out.aud, "behind_p50_ms"), "{}", out.aud);
    }

    /// Re-keying viewers get their new session whether the key exchange
    /// runs on join workers (by default one per shard, four at most), on a
    /// single one, or in the shard loop.
    #[test]
    fn server_mio_rekeys_churning_viewers_and_keeps_the_steady_ones() {
        let lab = Lab { viewers: 16, churn: 8, secs: 3, ..Lab::default() };
        for (extra, workers) in [("", 2.0), ("--join-workers 0", 0.0), ("--join-workers 1", 1.0)] {
            let out = run_lab(&lab, run_server_mio, extra);
            assert_delivered(&out, &lab);
            assert_eq!(jnum(&out.server, "join_workers"), workers, "{}", out.server);
            assert!(jnum(&out.server, "churn_handshakes") > 0.0, "{}", out.server);
            assert!(jnum(&out.aud, "churn_joins") > 0.0, "{}", out.aud);
            assert_eq!(jnum(&out.server, "joins_refused"), 0.0, "{}", out.server);
        }
    }

    /// With `--feedback-wait-us` feedback and re-keys are read late, not lost,
    /// on epoll and on the ring with either socket model.
    #[test]
    fn a_server_that_leaves_feedback_waiting_delivers_and_rekeys() {
        let lab = Lab { viewers: 72, churn: 8, secs: 3, ..Lab::default() };
        for (server, extra) in [
            (run_server_mio as fn(&[String]) -> String, ""),
            (run_server_uring, "--uring-sock shared"),
            (run_server_uring, "--uring-sock connected --uring-batch-kb 256"),
        ] {
            let out = run_lab(&lab, server, &format!("--feedback-wait-us 1000 {extra}"));
            assert_delivered(&out, &lab);
            assert!(jnum(&out.server, "churn_handshakes") > 0.0, "{}", out.server);
            assert!(jnum(&out.aud, "churn_joins") > 0.0, "{}", out.aud);
            assert_eq!(jnum(&out.server, "ring_errors"), 0.0, "{}", out.server);
            // Some 36 viewers a shard, 100 reports a second each.
            // (None without a ring where polls do not nest.)
            #[cfg(unix)]
            if !cfg!(wavey_rt_scan) || extra.contains("--uring") {
                assert!(jnum(&out.server, "closed_waits") > 100.0, "{}", out.server);
            }
        }
    }

    pub(crate) fn join_datagram(vid: u32, kp: &HybridKeypair) -> Vec<u8> {
        let mut d = vec![0u8; CHURN_JOIN_LEN];
        d[0..4].copy_from_slice(&CHURN_JOIN_MAGIC);
        d[4..8].copy_from_slice(&vid.to_le_bytes());
        d[8..40].copy_from_slice(&kp.x25519_public_bytes());
        d[40..40 + MLKEM768_EK_LEN].copy_from_slice(&kp.mlkem_ek_bytes());
        d
    }

    /// The viewer's side of a finished re-key, as aud-rx does it: the
    /// session that uses the keys the WVJA carries.
    pub(crate) fn viewer_session_from(vid: u32, kp: &HybridKeypair, ack: &[u8]) -> Session {
        assert_eq!(ack.len(), CHURN_ACK_LEN);
        assert_eq!(ack[0..4], CHURN_ACK_MAGIC);
        assert_eq!(u32::from_le_bytes(ack[4..8].try_into().unwrap()), vid);
        let srv_x: [u8; 32] = ack[8..40].try_into().unwrap();
        let ct: [u8; MLKEM768_CT_LEN] = ack[40..40 + MLKEM768_CT_LEN].try_into().unwrap();
        let crypto = kp.decapsulate(&srv_x, &ct, None).expect("decapsulate");
        make_session(10_000 + vid, 2, 80, 1024, 48, DeliveryMode::Immediate, FecMode::Adaptive, Some(crypto), false, true)
    }

    /// How many of `n` units sent by `server` its `viewer` can read.
    pub(crate) fn units_read(server: &mut Session, viewer: &mut Session, from_us: u64, n: u32) -> u32 {
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        let mut read = 0;
        for i in 0..n {
            let now = from_us + i as u64 * 100;
            let payload = vec![i as u8; 900];
            server.try_send_unit(now, i, 0, 1, Priority::Idr, &payload).unwrap();
            while let Some((_, len)) = server.poll_transmit(now, &mut buf) {
                viewer.on_datagram(now, &mut buf[..len]);
            }
            while let Some(ok) = viewer.recv_packet_with(now, |pkt, data| data == vec![pkt.frame_id as u8; 900]) {
                read += u32::from(ok);
            }
        }
        read
    }

    /// runtime-fanout-6: the shard hands a re-key to the worker queue
    /// once, ignores its repeats while it is there, counts what a full
    /// queue refuses, and on the result swaps the session. The viewer ends
    /// up with the keys the WVJA carries: what the new session sends, the
    /// viewer's side reads.
    #[test]
    fn a_rekey_goes_to_the_join_queue_once_and_installs_a_working_session() {
        let (o, viewers) = parse_server_opts(&argv("--contribs 2 --aud-groups 127.0.0.1:30000:6:2:80".into()), "striped");
        let mut st = ShardState::new(viewers, &o);
        let (tx, rx): (JoinTx, _) = mpsc::sync_channel(1);
        let kp = HybridKeypair::generate();
        let d = join_datagram(3, &kp);
        assert!(is_churn_join(&d));
        assert!(!is_churn_join(&d[..CHURN_JOIN_LEN - 1]));

        st.request_join(0, 3, &d, Some(&tx), &o);
        assert!(st.join_pending[3]);
        st.request_join(0, 3, &d, Some(&tx), &o); // the viewer's repeat
        assert_eq!(st.out.joins_refused, 0, "a repeat is ignored, not queued");
        st.request_join(0, 4, &join_datagram(4, &HybridKeypair::generate()), Some(&tx), &o);
        assert_eq!(st.out.joins_refused, 1, "this queue holds one");
        assert!(!st.join_pending[4], "a refused request may be repeated");

        let job = rx.try_recv().expect("one job queued");
        assert!(rx.try_recv().is_err(), "and only one");
        assert_eq!((job.shard, job.k, job.viewer_id), (0, 3, 3));
        st.install_join(do_join(&job, o.encrypt), &o);
        assert!(!st.join_pending[3]);
        assert_eq!(st.out.handshakes, 1);
        let (k, wvja) = st.next_answer().expect("a WVJA to send");
        assert_eq!(k, 3);
        let mut viewer = viewer_session_from(3, &kp, wvja);
        assert_eq!(units_read(&mut st.sessions[3], &mut viewer, 1_000, 20), 20);

        // A request that is not a valid key leaves the session alone and
        // lets the viewer try again.
        let mut bad = join_datagram(5, &kp);
        bad[40..40 + MLKEM768_EK_LEN].fill(0xff);
        st.request_join(0, 5, &bad, None, &o); // no workers: done in place
        let done = st.joins_done.pop().expect("done in place");
        assert!(done.res.is_none());
        st.install_join(done, &o);
        assert!(st.next_answer().is_none());
        assert!(!st.join_pending[5]);
        assert_eq!(st.out.handshakes, 1);
    }

    /// The viewer's 80 ms repeat of a WVJN reaches the shard after the
    /// session was replaced (a round trip above 80 ms, a busy server, a
    /// lost WVJA): it gets the same WVJA again, byte for byte, and the
    /// session it already uses stays. The next re-key, with a new key, is a
    /// new exchange.
    #[test]
    fn a_repeated_rekey_gets_the_same_answer_and_keeps_the_session() {
        let (o, viewers) = parse_server_opts(&argv("--contribs 2 --aud-groups 127.0.0.1:30000:6:2:80".into()), "striped");
        let mut st = ShardState::new(viewers, &o);
        let kp = HybridKeypair::generate();
        let d = join_datagram(3, &kp);
        let install = |st: &mut ShardState| while let Some(done) = st.joins_done.pop() { st.install_join(done, &o) };
        st.request_join(0, 3, &d, None, &o);
        install(&mut st);
        let (_, wvja) = st.next_answer().expect("a WVJA");
        let first = wvja.to_vec();
        let mut viewer = viewer_session_from(3, &kp, &first);
        assert_eq!(units_read(&mut st.sessions[3], &mut viewer, 1_000, 10), 10);

        st.request_join(0, 3, &d, None, &o);
        assert!(st.joins_done.is_empty(), "no second key exchange");
        let (k, again) = st.next_answer().expect("the WVJA again");
        assert_eq!((k, again), (3, &first[..]));
        assert!(st.next_answer().is_none());
        assert_eq!((st.out.handshakes, st.out.joins_repeated), (1, 1));
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        for i in 10..60u32 {
            let now = 10_000 + i as u64 * 100;
            st.sessions[3].try_send_unit(now, i, 0, 1, Priority::Idr, &[7u8; 500]).unwrap();
            while let Some((_, n)) = st.sessions[3].poll_transmit(now, &mut buf) {
                viewer.on_datagram(now, &mut buf[..n]);
            }
            assert_eq!(viewer.recv_packet_with(now, |pkt, _| pkt.frame_id), Some(i), "the viewer still reads");
        }

        let kp2 = HybridKeypair::generate();
        st.request_join(0, 3, &join_datagram(3, &kp2), None, &o);
        install(&mut st);
        let (_, wvja) = st.next_answer().expect("a WVJA");
        let mut viewer = viewer_session_from(3, &kp2, wvja);
        assert_eq!(st.out.handshakes, 2);
        assert_eq!(units_read(&mut st.sessions[3], &mut viewer, 50_000, 10), 10);
    }

    /// The workers and the wake-ups of `n` shards, as `run_fanout_server`
    /// wires them.
    fn epoll_wakes(n: usize) -> (Vec<Poll>, Vec<Arc<ShardWake>>) {
        let polls: Vec<Poll> = (0..n).map(|_| Poll::new().unwrap()).collect();
        let wakes = polls.iter().map(|p| Arc::new(ShardWake::new(WakeHandle::Mio(Arc::new(Waker::new(p.registry(), WAKE_TOKEN).unwrap()))))).collect();
        (polls, wakes)
    }

    /// The join worker answers every job, wakes the shard it belongs to,
    /// lets go of what is queued when the run stops, and ends when the
    /// shards have gone.
    #[test]
    fn a_join_worker_returns_the_keys_and_wakes_the_shard() {
        let (_polls, wakes) = epoll_wakes(1);
        let (tx, pool, done_rxs) = join_queues(&[8]);
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            let worker = sc.spawn(|| run_join_worker(&pool, true, &wakes, &stop));
            wakes[0].arm();
            let ask = |k: usize| {
                let kp = HybridKeypair::generate();
                let job = JoinJob { shard: 0, k, viewer_id: k, client_x: kp.x25519_public_bytes(), client_ek: kp.mlkem_ek_bytes() };
                tx.send(Box::new(job)).unwrap();
            };
            (0..3).for_each(ask);
            let mut ks: Vec<usize> = (0..3)
                .map(|_| {
                    let d = done_rxs[0].recv_timeout(Duration::from_secs(20)).expect("an answer");
                    assert!(d.res.is_some());
                    d.k
                })
                .collect();
            ks.sort_unstable();
            assert_eq!(ks, vec![0, 1, 2]);
            stop.store(true, Ordering::Relaxed);
            (3..8).for_each(ask);
            drop(tx);
            worker.join().unwrap();
            assert!(done_rxs[0].try_recv().is_err(), "no key exchange after the end of the run");
        });
        assert_eq!(wakes[0].writes.load(Ordering::Relaxed), 1, "armed once, woken once");
    }

    /// A mass join: every one of 1,024 viewers on 8 shards asks for new keys
    /// in the same instant, through the server's own queues and its default
    /// workers. None is refused (each refusal costs a viewer its 80 ms
    /// retry), each gets one key exchange, and each can read its new session.
    #[test]
    fn every_viewer_may_rekey_at_once_and_none_is_refused() {
        let (o, viewers) = parse_server_opts(&argv("--contribs 8 --workers 8 --aud-groups 127.0.0.1:10000:1024:2:80".into()), DEFAULT_SHARD_MODE);
        assert_eq!(o.join_workers, 2, "8 shards");
        assert_eq!([1, 2, 4, 16, 64].map(default_join_workers), [1, 2, 2, 4, 16], "it grows with the shards");
        let mut shards: Vec<ShardState> = assign_shards(&viewers, o.workers, &o.shard_mode).into_iter().map(|sv| ShardState::new(sv, &o)).collect();
        let sizes: Vec<usize> = shards.iter().map(|st| st.specs.len()).collect();
        let kps: Vec<HybridKeypair> = viewers.iter().map(|_| HybridKeypair::generate()).collect();
        let (_polls, wakes) = epoll_wakes(o.workers);
        let (tx, pool, done_rxs) = join_queues(&sizes);
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            for _ in 0..o.join_workers {
                sc.spawn(|| run_join_worker(&pool, o.encrypt, &wakes, &stop));
            }
            for (w, (st, done_rx)) in shards.iter_mut().zip(done_rxs).enumerate() {
                let (tx, kps, o) = (tx.clone(), &kps, &o);
                sc.spawn(move || {
                    let n = st.specs.len();
                    for k in 0..n {
                        let vid = st.specs[k].id;
                        st.request_join(w, k, &join_datagram(vid as u32, &kps[vid]), Some(&tx), o);
                    }
                    assert_eq!(st.out.joins_refused, 0, "shard {w}");
                    for i in 0..n {
                        let d = done_rx.recv_timeout(Duration::from_secs(60)).expect("an answer to every request");
                        st.install_join(d, o);
                        let (k, wvja) = st.next_answer().expect("a valid key");
                        let wvja = wvja.to_vec();
                        if i % 16 == 0 {
                            let vid = st.specs[k].id;
                            let mut viewer = viewer_session_from(vid as u32, &kps[vid], &wvja);
                            assert_eq!(units_read(&mut st.sessions[k], &mut viewer, 1_000, 3), 3, "viewer {vid}");
                        }
                    }
                    assert!(done_rx.try_recv().is_err(), "one exchange per viewer");
                    assert_eq!(st.out.handshakes, n as u64);
                });
            }
            drop(tx);
        });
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
            let spec = ViewerSpec { id: 7, addr: "127.0.0.1:30007".parse().unwrap(), rtt_ms: 2, lat_ms: 80, contrib_id: 0 };
            // By reference as the servers build it: no payload chunks of its own.
            let mut by_ref = make_viewer_session(&spec, ring_slots, 48, DeliveryMode::Immediate, FecMode::Adaptive, make_viewer_crypto(7, true, encrypt));
            let mut by_copy = mk();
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

    /// A connected pair of loopback UDP sockets: (sender, receiver).
    pub(crate) fn udp_pair() -> (UdpSocket, UdpSocket) {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tx = bind_connected_std_udp(rx.local_addr().unwrap(), 1024 * 1024);
        rx.set_nonblocking(true).unwrap();
        (tx, rx)
    }

    fn drain_count(rx: &UdpSocket) -> usize {
        let mut buf = [0u8; 2048];
        let mut n = 0;
        let until = Instant::now() + Duration::from_secs(2);
        let mut quiet_since = Instant::now();
        while Instant::now() < until && quiet_since.elapsed() < Duration::from_millis(150) {
            match rx.recv(&mut buf) {
                Ok(_) => {
                    n += 1;
                    quiet_since = Instant::now();
                }
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        n
    }

    /// runtime-fanout-10: a flush that stops at its packet cap says so, and
    /// the caller that comes back with the next clock reading gets the rest
    /// of a large frame out at once.
    #[test]
    fn a_capped_flush_reports_it_and_the_next_one_continues() {
        use std::os::fd::AsRawFd;
        for use_gso in [false, true] {
            let (tx, rx) = udp_pair();
            let mut sess = make_session(10_001, 2, 80, 1024, 48, DeliveryMode::Immediate, FecMode::Off, None, true, false);
            let frame = vec![0x5au8; 150 * MTU];
            assert_eq!(sess.send_frame(1_000, 0, Priority::Idr, &frame), Some(150));
            let mut flusher = GsoFlusher::new();
            let (p1, _) = flusher.flush_fd(&mut sess, 1_000, tx.as_raw_fd(), use_gso, 64);
            assert_eq!(p1, 64, "gso {use_gso}");
            assert!(flusher.capped, "64 of 150 packets sent: the flush was capped (gso {use_gso})");
            // Taken burst by burst: a default-sized receive buffer does not
            // hold 150 datagrams.
            let mut arrived = drain_count(&rx);
            let mut sent = p1;
            let mut now = 1_000u64;
            let mut passes = 1;
            while flusher.capped && passes < 10 {
                // When the pacer allows the next burst: later, but soon.
                let due = sess.next_timeout_us(now).expect("a capped session has a deadline");
                assert!(due > now && due < now + 2_000, "next burst at {due}, now {now}");
                now = due;
                let (p, _) = flusher.flush_fd(&mut sess, now, tx.as_raw_fd(), use_gso, 64);
                sent += p;
                passes += 1;
                arrived += drain_count(&rx);
            }
            assert!(sent >= 150, "gso {use_gso}: {sent} packets in {passes} passes");
            assert!(passes <= 4, "gso {use_gso}: {passes} passes for 150 packets");
            assert!(!flusher.capped);
            assert_eq!(flusher.out.send_errors, 0);
            if use_gso && cfg!(target_os = "linux") {
                assert!(flusher.out.sends < sent, "{} sends for {sent} packets", flusher.out.sends);
            } else {
                assert_eq!(flusher.out.sends, sent);
            }
            assert_eq!(arrived as u64, sent, "gso {use_gso}");
            // A flush that ends because the session is empty is not capped.
            let (p, _) = flusher.flush_fd(&mut sess, now + 1, tx.as_raw_fd(), use_gso, 64);
            assert_eq!(p, 0);
            assert!(!flusher.capped);
        }
    }

    /// The shard's bookkeeping for a capped flush: the loop wakes when the
    /// flush is due, serves it once, and does not lose it when the viewer
    /// is also dirty or is capped again with a later time.
    #[test]
    fn a_viewer_with_a_capped_flush_is_served_when_its_pacer_allows() {
        let (o, viewers) = parse_server_opts(&argv("--contribs 2 --aud-groups 127.0.0.1:30000:6:2:80".into()), "striped");
        let mut st = ShardState::new(viewers, &o);
        assert_eq!(st.wait_us(1_000, 3_000), 2_000, "nothing due before the sweep");
        st.mark_dirty(3);
        st.mark_cont(3, 1_030);
        st.mark_cont(5, 1_500);
        st.mark_cont(3, 1_060); // capped again: the later time counts
        assert_eq!(st.wait_us(1_000, 3_000), 30, "wakes for the continuation, not the sweep");
        assert_eq!(st.wait_us(1_000, 1_010), 10);
        // This turn's dirty pass takes viewer 3 once.
        assert_eq!(st.dirty_q.pop_front(), Some(3));
        st.in_dirty[3] = false;
        assert_eq!(st.dirty_q.pop_front(), None);
        // Woken early (feedback, say): nothing is due yet.
        st.begin_turn(1_030);
        assert!(st.dirty_q.is_empty());
        assert_eq!(st.wait_us(1_030, 3_000), 30);
        st.begin_turn(1_060);
        assert_eq!(st.dirty_q.drain(..).collect::<Vec<_>>(), vec![3]);
        st.in_dirty[3] = false;
        assert_eq!(st.wait_us(1_060, 3_000), 440);
        st.begin_turn(1_700);
        assert_eq!(st.dirty_q.drain(..).collect::<Vec<_>>(), vec![5]);
        assert_eq!(st.wait_us(1_700, 3_000), 1_300);
        assert_eq!(st.out.turns, 3);
        // A batch in hand is never waited on.
        st.pend.push(BatchBuilder::new().take(0).unwrap_or_else(|| {
            Arc::new(FanoutBatch {
                contrib_id: 0,
                frags: Vec::new(),
                bytes: Arc::from(&[][..]),
                serve: None,
            })
        }));
        assert_eq!(st.wait_us(1_700, 3_000), 0);
    }

    /// Viewer sockets are read with one call per batch of datagrams, and a
    /// short batch ends the read without a call that only finds the socket
    /// empty (Linux; elsewhere one datagram per call).
    #[test]
    fn rx_multi_reads_every_datagram_and_stops_on_a_short_batch() {
        use std::os::fd::AsRawFd;
        let (tx, rx) = udp_pair();
        for i in 0..20u8 {
            tx.send(&vec![i; 100 + i as usize]).unwrap();
        }
        std::thread::sleep(Duration::from_millis(50));
        let mut rxm = RxMulti::new();
        let mut seen = Vec::new();
        loop {
            let got = rxm.recv(rx.as_raw_fd());
            for i in 0..got {
                let d = rxm.dgram(i);
                seen.push((d[0], d.len()));
            }
            if got < RxMulti::CAP {
                break;
            }
        }
        let want: Vec<(u8, usize)> = (0..20u8).map(|i| (i, 100 + i as usize)).collect();
        assert_eq!(seen, want);
        if cfg!(target_os = "linux") {
            assert_eq!(rxm.calls, 3, "20 datagrams are batches of 8, 8 and 4");
        } else {
            assert_eq!(rxm.calls, 21);
        }
        assert_eq!(rxm.recv(rx.as_raw_fd()), 0);
    }

    /// Frames of 150 packets, more than one flush may send: every one
    /// still arrives whole through the sharded server, whether the rest of
    /// a capped flush waits for the sweep or is continued at once.
    #[test]
    fn server_mio_delivers_frames_larger_than_one_flush() {
        let lab = Lab { contribs: 1, viewers: 4, shards: 1, rate_mbps: 7.9, fps: 5, secs: 2, ..Lab::default() };
        for extra in ["", "--continue-capped 1"] {
            let out = run_lab(&lab, run_server_mio, extra);
            assert_delivered(&out, &lab);
            assert_eq!(jnum(&out.server, "send_errors"), 0.0, "{}", out.server);
            assert!(jnum(&out.server, "turns") > 0.0 && jnum(&out.server, "syscalls") > 0.0, "{}", out.server);
        }
    }

    /// runtime-fanout-5: producers wake a shard only when it has said it
    /// is going to sleep, and then once, however many of them queue work.
    #[test]
    fn a_shard_is_woken_once_per_sleep_and_not_at_all_while_awake() {
        let mut poll = Poll::new().unwrap();
        let mut events = Events::with_capacity(8);
        let waker = Arc::new(Waker::new(poll.registry(), WAKE_TOKEN).unwrap());
        let wake = Arc::new(ShardWake::new(WakeHandle::Mio(waker)));
        let woken = |poll: &mut Poll, events: &mut Events| {
            poll.poll(events, Some(Duration::from_millis(50))).unwrap();
            events.iter().any(|e| e.token() == WAKE_TOKEN)
        };

        // Awake (never armed): queueing work costs no wake-up.
        for _ in 0..100 {
            wake.notify();
        }
        assert_eq!(wake.writes.load(Ordering::Relaxed), 0);
        assert!(!woken(&mut poll, &mut events));

        // Armed: eight producers racing to notify wake it exactly once.
        wake.arm();
        std::thread::scope(|sc| {
            for _ in 0..8 {
                let wake = Arc::clone(&wake);
                sc.spawn(move || {
                    for _ in 0..1_000 {
                        wake.notify();
                    }
                });
            }
        });
        assert_eq!(wake.writes.load(Ordering::Relaxed), 1);
        assert!(woken(&mut poll, &mut events));
        assert!(!woken(&mut poll, &mut events), "one wake-up, not two");

        // Awake again: nothing; armed again: one more.
        wake.disarm();
        wake.notify();
        assert_eq!(wake.writes.load(Ordering::Relaxed), 1);
        wake.arm();
        wake.notify();
        wake.notify();
        assert_eq!(wake.writes.load(Ordering::Relaxed), 2);
        assert!(woken(&mut poll, &mut events));

        // The end-of-run wake does not depend on the flag.
        wake.disarm();
        wake.force();
        assert_eq!(wake.writes.load(Ordering::Relaxed), 3);
        assert!(woken(&mut poll, &mut events));
    }

    /// The same for a shard that waits as a task (`OtherWait`): through the
    /// waker it left, and before it has one there is nobody to wake.
    #[test]
    fn a_shard_that_waits_as_a_task_is_woken_through_its_waker() {
        struct Count(AtomicU32);
        impl std::task::Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let (slot, count) = (TaskWaker::default(), Arc::new(Count(AtomicU32::new(0))));
        let wake = ShardWake::new(WakeHandle::Task(slot.clone()));
        let woken = || count.0.load(Ordering::Relaxed);
        wake.force();
        slot.set(Arc::clone(&count).into()).unwrap();
        wake.notify();
        assert_eq!(woken(), 0, "not asleep");
        wake.arm();
        wake.notify();
        wake.notify();
        assert_eq!(woken(), 1);
        wake.force();
        assert_eq!(woken(), 2);
    }

    /// runtime-fanout-5: ingest sleeps until something is due. A fixed
    /// 1 ms tick would give 1,000 turns per thread per second; the stream
    /// here needs a few dozen datagram wake-ups and the feedback timers.
    /// Nothing is dropped on the way to the shards, and every batch finds
    /// its shard awake or wakes it.
    #[test]
    fn ingest_wakes_for_work_not_on_a_tick() {
        let lab = Lab { secs: 3, ..Lab::default() };
        let out = run_lab(&lab, run_server_mio, "");
        assert_delivered(&out, &lab);
        let threads = lab.contribs.min(4) as f64;
        let server_secs = (lab.secs + 2) as f64;
        let turns = jnum(&out.server, "ingest_turns");
        assert!(turns > 0.0, "{}", out.server);
        assert!(turns < 500.0 * threads * server_secs, "{turns} ingest turns: {}", out.server);
        assert_eq!(jnum(&out.server, "dropped_batches"), 0.0, "{}", out.server);
        // At most one wake-up per batch per shard (2 fragments a frame
        // here, so a batch per frame at the very most), plus the last one.
        let batches = (lab.contribs as u64 * lab.fps * lab.secs) as f64;
        let wakes = jnum(&out.server, "shard_wakes");
        assert!(wakes > 0.0 && wakes <= 2.0 * batches * lab.shards as f64 + 16.0, "{wakes} wakes for {batches} frames: {}", out.server);
    }

    /// What `server-uring` must report as its datapath on this machine.
    fn uring_datapath() -> &'static str {
        #[cfg(target_os = "linux")]
        if uring::is_available() {
            return "io_uring";
        }
        "epoll"
    }

    /// server-uring delivers the stream with either socket model. Where
    /// the kernel offers no io_uring (and on macOS) the same command line
    /// serves through epoll and says so.
    #[test]
    fn server_uring_delivers_every_frame_with_both_socket_models() {
        let lab = Lab { viewers: 16, shards: 3, ..Lab::default() };
        for model in ["connected", "shared"] {
            let out = run_lab(&lab, run_server_uring, &format!("--uring-sock {model} --hold-trains 1"));
            assert_delivered(&out, &lab);
            assert_eq!(jstr(&out.server, "impl"), "rust-uring");
            assert_eq!(jstr(&out.server, "datapath"), uring_datapath(), "{}", out.server);
            if uring_datapath() == "io_uring" {
                assert_eq!(jstr(&out.server, "uring_sock"), model);
                assert_eq!(jnum(&out.server, "rx_unknown"), 0.0, "{}", out.server);
                assert_eq!(jnum(&out.server, "ring_errors"), 0.0, "{}", out.server);
                assert_eq!(jnum(&out.server, "send_errors"), 0.0, "{}", out.server);
                // One io_uring_enter per turn and one per train sent.
                let (enters, turns, mid) = (jnum(&out.server, "ring_enters"), jnum(&out.server, "turns"), jnum(&out.server, "mid_submits"));
                assert!(enters <= turns + mid + 2.0 * lab.shards as f64, "{enters} enters in {turns} turns: {}", out.server);
                // Whichever call a submit makes, it is counted; and the wait
                // of a turn may send before it enters.
                let calls = jnum(&out.server, "syscalls");
                assert!(calls >= turns.max(mid) && calls >= enters, "{calls} calls: {}", out.server);
                assert!(calls <= 2.0 * turns + mid + 8.0 * lab.shards as f64, "{calls} calls in {turns} turns: {}", out.server);
                assert!(mid > 0.0, "trains are submitted as they are built: {}", out.server);
                assert_eq!(jnum(&out.server, "full_submits"), 0.0, "{}", out.server);
            }
        }
    }

    /// Trains that wait for each other leave together: with few viewers a
    /// turn costs one io_uring_enter in all, and one more when its timers
    /// are due, which what is queued does not wait for. (Two trains or more
    /// leave in a `sendmmsg` before it.)
    #[test]
    fn server_uring_that_holds_trains_enters_the_ring_once_per_turn() {
        let lab = Lab { viewers: 16, shards: 2, ..Lab::default() };
        for hold in ["", "--hold-trains 64 --hold-kb 256 --hold-pkts 64", "--uring-batch-kb 256"] {
            let out = run_lab(&lab, run_server_uring, hold);
            assert_delivered(&out, &lab);
            if uring_datapath() == "io_uring" {
                assert_eq!(jstr(&out.server, "uring_sock"), "shared", "the default socket model");
                assert_eq!(jnum(&out.server, "send_errors"), 0.0, "{}", out.server);
                let (enters, turns, mid) = (jnum(&out.server, "ring_enters"), jnum(&out.server, "turns"), jnum(&out.server, "mid_submits"));
                let sweeps = ((lab.secs + 2) * 1_000_000 / SWEEP_US * lab.shards as u64) as f64;
                assert!(mid <= sweeps, "{mid} submits within turns, {sweeps} sweeps: {}", out.server);
                // Two or three datagrams a viewer and frame: each would leave
                // by itself if only single ones were held.
                let trains = lab.fps * lab.secs * lab.viewers as u64;
                assert!(mid < trains as f64 / 2.0, "{mid} submits within turns, {trains} trains: {}", out.server);
                assert!(enters <= turns + mid + 2.0 * lab.shards as f64, "{enters} enters in {turns} turns: {}", out.server);
                // What a turn holds for its wait leaves in one call before it.
                let calls = jnum(&out.server, "syscalls");
                assert!(calls >= enters && calls <= 2.0 * turns + mid + 8.0 * lab.shards as f64, "{calls} calls in {turns} turns: {}", out.server);
            }
        }
    }

    /// Both servers deliver every frame whether they hold trains or not, on
    /// a shard that serves many viewers in a turn, and say what they sent.
    #[test]
    fn servers_deliver_with_and_without_held_trains() {
        let lab = Lab { viewers: 48, shards: 1, ..Lab::default() };
        for server in [run_server_mio as fn(&[String]) -> String, run_server_uring] {
            for hold in ["--hold-trains 1", "--hold-trains 5 --hold-kb 16 --hold-pkts 64", ""] {
                let out = run_lab(&lab, server, hold);
                assert_delivered(&out, &lab);
                assert_eq!(jnum(&out.server, "send_errors"), 0.0, "{hold}: {}", out.server);
            }
        }
    }

    #[test]
    fn server_uring_rekeys_churning_viewers_with_both_socket_models() {
        let lab = Lab { viewers: 16, churn: 8, secs: 3, ..Lab::default() };
        for model in ["connected", "shared"] {
            let out = run_lab(&lab, run_server_uring, &format!("--uring-sock {model}"));
            assert_delivered(&out, &lab);
            assert!(jnum(&out.server, "churn_handshakes") > 0.0, "{}", out.server);
            assert!(jnum(&out.aud, "churn_joins") > 0.0, "{}", out.aud);
        }
    }

    /// A batch for four viewers of 18 datagrams each (83 kB) with a 64 KiB
    /// arena: trains are submitted in mid-turn when the arena fills, and
    /// nothing is lost on the way.
    #[test]
    fn server_uring_delivers_frames_larger_than_its_send_arena() {
        let lab = Lab { viewers: 16, rate_mbps: 4.0, ..Lab::default() };
        for model in ["connected", "shared"] {
            let out = run_lab(&lab, run_server_uring, &format!("--uring-sock {model} --uring-batch-kb 1024 --uring-arena-kb 64"));
            assert_delivered(&out, &lab);
            if uring_datapath() == "io_uring" {
                assert!(jnum(&out.server, "full_submits") > 0.0, "{}", out.server);
                assert_eq!(jnum(&out.server, "send_errors"), 0.0, "{}", out.server);
            }
        }
    }

    /// Without a usable ring server-uring is server-mio's epoll path, and
    /// its line says so.
    #[test]
    fn server_uring_without_a_ring_serves_through_epoll() {
        let lab = Lab::default();
        let out = run_lab(&lab, run_server_uring, "--no-uring 1");
        assert_delivered(&out, &lab);
        assert_eq!(jstr(&out.server, "impl"), "rust-uring");
        assert_eq!(jstr(&out.server, "datapath"), "epoll");
        assert_eq!(jstr(&out.server, "uring_sock"), "");
        let mio = run_lab(&lab, run_server_mio, "");
        assert_eq!(jstr(&mio.server, "impl"), "rust-mio");
        assert_eq!(jstr(&mio.server, "datapath"), "epoll");
    }

    /// The ring flusher sends what the syscall flusher sends: the same
    /// datagrams, in order, for full-size and short datagrams mixed, with
    /// and without GSO, on a connected socket and on a shared one, when
    /// the arena is so small that every train needs a submit first, and
    /// when every train is submitted as soon as it is built.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_ring_flusher_sends_the_datagrams_the_syscall_flusher_sends() {
        if !uring::is_available() {
            eprintln!("io_uring not available here: skipped");
            return;
        }
        use std::os::fd::AsRawFd;
        // Unit sizes that make trains end early, grow and carry over.
        let sizes = [1100usize, 1100, 300, 1100, 40, 900, 1100, 1100, 1100, 7, 1100, 500, 500, 1100];
        let session = || {
            let mut s = make_session(77, 2, 80, 1024, 0, DeliveryMode::Immediate, FecMode::Off, None, true, false);
            for (i, &len) in sizes.iter().cycle().take(100).enumerate() {
                s.try_send_unit(1_000, i as u32, 0, 1, Priority::Ref, &vec![i as u8; len]).unwrap();
            }
            s
        };
        let recv_all = |rx: &UdpSocket| -> Vec<Vec<u8>> {
            let mut got = Vec::new();
            let mut buf = [0u8; 2048];
            rx.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
            while let Ok(n) = rx.recv(&mut buf) {
                got.push(buf[..n].to_vec());
                rx.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
            }
            got
        };
        // The reference: the syscall flusher, every burst the pacer allows.
        let reference = {
            let (tx, rx) = udp_pair();
            let mut sess = session();
            let mut f = GsoFlusher::new();
            let mut got = Vec::new();
            let mut now = 1_000;
            for _ in 0..50 {
                f.flush_fd(&mut sess, now, tx.as_raw_fd(), true, 64);
                got.extend(recv_all(&rx));
                // Stop at the last unit: later come retransmissions (no
                // one acknowledges here).
                if got.len() >= 100 {
                    break;
                }
                now = sess.next_timeout_us(now).expect("more to send").max(now + 1);
            }
            got
        };
        assert_eq!(reference.len(), 100, "the reference sends every unit once");

        let all = Hold { trains: usize::MAX, bytes: usize::MAX, pkts: usize::MAX };
        for (shared, gso, arena, hold) in [
            (false, true, 256usize << 10, all),
            (true, true, 256 << 10, all),
            (false, false, 256 << 10, all),
            (true, true, 64 << 10, all),
            (false, true, 50_000, all),
            (true, true, 256 << 10, Hold { trains: 3, bytes: 256 << 10, pkts: usize::MAX }),
            (false, true, 256 << 10, Hold { trains: 32, bytes: 5_000, pkts: usize::MAX }),
            (true, true, 256 << 10, Hold { trains: 32, bytes: 256 << 10, pkts: 1 }),
            (true, false, 256 << 10, DEFAULT_HOLD),
            (false, true, 256 << 10, Hold::NONE),
            (true, false, 256 << 10, Hold::NONE),
        ] {
            let cfg = uring::Config { send_arena_bytes: arena, ..uring::Config::default() };
            let mut ring = uring::Ring::new(&cfg).unwrap();
            let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
            let (sock, addr) = if shared {
                (UdpSocket::bind("127.0.0.1:0").unwrap(), Some(rx.local_addr().unwrap()))
            } else {
                let s = UdpSocket::bind("127.0.0.1:0").unwrap();
                s.connect(rx.local_addr().unwrap()).unwrap();
                (s, None)
            };
            let id = ring.register_socket(&sock, 0).unwrap();
            let mut sess = session();
            let mut rf = RingFlusher::new(hold, 0, Instant::now());
            let mut got = Vec::new();
            let mut now = 1_000;
            let mut capped_seen = false;
            for _ in 0..50 {
                let (pkts, bytes) = rf.flush(&mut ring, &mut sess, now, id, addr, gso, 64);
                capped_seen |= rf.capped;
                assert!(rf.queued.trains < hold.trains && (rf.queued.bytes < hold.bytes || rf.queued.trains == 0), "{:?} wait, {hold:?} may", rf.queued);
                if hold == Hold::NONE {
                    assert_eq!(rf.queued, Hold::EMPTY, "nothing waits for a later submit");
                } else {
                    ring.submit().unwrap();
                }
                let arrived = recv_all(&rx);
                assert_eq!(arrived.len() as u64, pkts, "shared {shared} gso {gso} arena {arena}");
                assert_eq!(arrived.iter().map(Vec::len).sum::<usize>() as u64, bytes);
                got.extend(arrived);
                if got.len() >= 100 {
                    break;
                }
                now = sess.next_timeout_us(now).expect("more to send").max(now + 1);
            }
            assert_eq!(got.len(), reference.len(), "shared {shared} gso {gso} arena {arena}");
            assert!(got == reference, "the same datagrams in the same order (shared {shared} gso {gso} arena {arena})");
            assert!(capped_seen, "100 datagrams do not fit one flush of 64");
            assert_eq!(rf.no_room, 0);
            assert_eq!(rf.carry_len, 0);
            assert_eq!(ring.stats().send_errors, 0);
            if arena == 50_000 {
                assert!(rf.full_submits > 0, "a second train cannot wait in a 50 kB arena");
            }
            if hold == DEFAULT_HOLD {
                assert!(rf.mid_submits < 25, "without GSO datagrams share a submit too: {}", rf.mid_submits);
            }
            if hold == Hold::NONE {
                assert!(rf.mid_submits >= 4, "a submit per train");
                assert_eq!(rf.full_submits, 0);
            }
        }
    }

    /// The ring's waker under `ShardWake`: nothing while the shard is
    /// awake, one wake-up that ends the ring's wait once it has armed.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_armed_uring_shard_is_woken_out_of_its_wait() {
        if !uring::is_available() {
            eprintln!("io_uring not available here: skipped");
            return;
        }
        let mut ring = uring::Ring::new(&uring::Config::default()).unwrap();
        let wake = Arc::new(ShardWake::new(WakeHandle::Uring(ring.waker().unwrap())));
        wake.notify(); // not armed: no wake-up, the wait runs out
        assert_eq!(ring.submit_and_wait(1, Some(Duration::from_millis(30))).unwrap(), 0);
        assert_eq!(wake.writes.load(Ordering::Relaxed), 0);

        wake.arm();
        let producer = {
            let wake = Arc::clone(&wake);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                wake.notify();
                wake.notify();
            })
        };
        let t = Instant::now();
        assert!(ring.submit_and_wait(1, Some(Duration::from_secs(30))).unwrap() >= 1);
        assert!(t.elapsed() < Duration::from_secs(20), "woken, not timed out");
        wake.disarm();
        assert!(matches!(ring.completions().next(), Some(uring::Event::Wake)));
        producer.join().unwrap();
        assert_eq!(wake.writes.load(Ordering::Relaxed), 1);
    }

    /// One failed wait is noted and forgotten when the next one works; only
    /// a second of nothing but failures ends the run. A kernel that takes no
    /// submissions counts as failing although the call reports no error.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_ring_is_given_up_after_a_second_of_unbroken_failure() {
        let enomem = || Err(io::Error::from_raw_os_error(libc::ENOMEM));
        let mut h = RingHealth::new(0);
        assert_eq!(h.check(Ok(0), 0, 1_000), RingState::Works, "a timeout is no failure");
        assert_eq!(h.check(Ok(3), 2, 1_100), RingState::Works, "completions first, then the rest");
        assert_eq!(h.errors, 0);
        assert_eq!(h.check(enomem(), 0, 2_000), RingState::Failing);
        assert_eq!(h.check(Ok(0), 5, 3_000), RingState::Failing);
        assert_eq!(h.check(enomem(), 0, 2_000 + RING_GIVE_UP_US - 1), RingState::Failing);
        assert_eq!(h.check(Ok(1), 0, 2_000 + RING_GIVE_UP_US), RingState::Works, "it recovered in time");
        assert_eq!(h.check(enomem(), 0, 5_000_000), RingState::Failing, "the count starts again");
        assert_eq!(h.check(enomem(), 0, 5_000_000 + RING_GIVE_UP_US), RingState::Dead);
        assert_eq!(h.errors, 5);
    }

    /// A shard whose every `io_uring_enter` fails (here because the ring
    /// belongs to another thread) does not spin through the run unnoticed:
    /// it backs off, counts the errors, and ends the run after a second.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_shard_whose_ring_fails_backs_off_and_ends_the_run() {
        if !uring::is_available() {
            eprintln!("io_uring not available here: skipped");
            return;
        }
        let (o, viewers) = parse_server_opts(&argv("--contribs 1 --aud-groups 127.0.0.1:30000:4:2:80".into()), DEFAULT_SHARD_MODE);
        let mut ring = Box::new(uring::Ring::new(&uring_config(4, &o)).unwrap());
        let wake = Arc::new(ShardWake::new(WakeHandle::Uring(ring.waker().unwrap())));
        ring.submit().unwrap(); // the ring is this thread's from here on
        let (_batch_tx, rx) = mpsc::sync_channel(1);
        let (_, _pool, mut done_rxs) = join_queues(&[4]);
        let stop = Arc::new(AtomicBool::new(false));
        let cx = ShardCtx {
            w: 0,
            viewers,
            rx,
            wake,
            join_tx: None,
            done_rx: done_rxs.pop().unwrap(),
            opts: Arc::new(o),
            stop: Arc::clone(&stop),
            t0: Instant::now(),
            end_us: 120_000_000,
        };
        let t = Instant::now();
        let out = std::thread::spawn(move || shard_uring(cx, ring)).join().unwrap();
        assert!(t.elapsed() >= Duration::from_micros(RING_GIVE_UP_US), "it tries for a second");
        assert!(t.elapsed() < Duration::from_secs(60), "and not to the end of the run");
        assert!(stop.load(Ordering::Relaxed), "the other shards and ingest stop too");
        // One failure per sleep of at least 50 us, not one per spin.
        assert!(out.ring_errors > 1 && out.ring_errors < 25_000, "{} errors", out.ring_errors);
    }

    /// The shared socket finds a datagram's viewer by its connection id,
    /// a CHURN_JOIN's by the viewer id it carries, and neither for
    /// datagrams that name a viewer of another shard or none.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_shared_socket_finds_each_datagrams_viewer() {
        let (_, viewers) = parse_server_opts(&argv("--contribs 2 --aud-groups 127.0.0.1:30000:9:2:80".into()), "striped");
        let shards = assign_shards(&viewers, 2, "striped");
        // Shard 1 holds viewers 1, 3, 5, 7.
        let mut socks = UringSocks { ids: Vec::new(), addrs: Vec::new(), gso_off: Vec::new(), local_of: vec![u32::MAX; 9] };
        for (k, v) in shards[1].iter().enumerate() {
            socks.local_of[v.id] = k as u32;
        }
        let mut viewer = make_session(10_005, 2, 80, 1024, 48, DeliveryMode::Immediate, FecMode::Adaptive, make_viewer_crypto(5, false, true), true, true);
        viewer.try_send_unit(1_000, 1, 0, 1, Priority::Ref, &[1, 2, 3]).unwrap();
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        let (_, n) = viewer.poll_transmit(1_000, &mut buf).unwrap();
        assert_eq!(socks.viewer_of(&buf[..n]), Some(2), "viewer 5 is the third of shard 1");
        let mut other = make_session(10_004, 2, 80, 1024, 48, DeliveryMode::Immediate, FecMode::Adaptive, None, true, true);
        other.try_send_unit(1_000, 1, 0, 1, Priority::Ref, &[1, 2, 3]).unwrap();
        let (_, n) = other.poll_transmit(1_000, &mut buf).unwrap();
        assert_eq!(socks.viewer_of(&buf[..n]), None, "viewer 4 belongs to shard 0");
        assert_eq!(socks.viewer_of(&join_datagram(7, &HybridKeypair::generate())), Some(3));
        assert_eq!(socks.viewer_of(&join_datagram(6, &HybridKeypair::generate())), None);
        assert_eq!(socks.viewer_of(&join_datagram(900, &HybridKeypair::generate())), None);
        assert_eq!(socks.viewer_of(&[0u8; 3]), None);
        assert_eq!(socks.viewer_of(&[0u8; 64]), None, "connection id 0 is below every viewer's");
    }
}
