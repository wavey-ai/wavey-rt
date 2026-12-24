//! Broadcast fan-out under pressure: what `rt_probe` does not cover.
//!
//! ```text
//! rt_pressure fan      sessions=250 len=60000 rounds=3            one broadcast at a time
//! rt_pressure hol      sessions=250 len=60000 small=80 rounds=5   a small frame right behind a big one
//! rt_pressure overload sessions=250 len=60000 fps=60 secs=8       faster than the shard can fan out
//! rt_pressure mixed    sessions=1000 len=60000 rounds=5           a broadcast, then one frame per viewer
//! rt_pressure listen | call                                       client SDK across two processes
//! ```
//!
//! Every viewer is a session to one loopback sink, which notes when the
//! first source datagram of each `(frame, viewer)` arrived and when the
//! last one did (`done`: the viewer has the whole frame). A blocked send
//! path needs a queueing discipline that keeps datagrams charged to the
//! sending socket, which plain loopback never does. On Linux, as root:
//!
//! ```text
//! tc qdisc add dev lo root tbf rate 400mbit burst 1mb limit 256mb
//! rt_pressure fan sndbuf_kb=208
//! ```
//!
//! The file uses only the `Runtime` API of the commit before the runtime
//! work (d84e94a), so the same source builds against that tree for a
//! before/after pair. On Linux the sink forces its receive buffer
//! (`SO_RCVBUFFORCE`, needs `CAP_NET_ADMIN`) so that it cannot drop.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use wavey_rt::{Priority, Runtime, SessionConfig};

fn arg(name: &str, default: u64) -> u64 {
    let key = format!("{name}=");
    std::env::args()
        .find_map(|a| a.strip_prefix(&key).and_then(|v| v.parse().ok()))
        .unwrap_or(default)
}

fn rss_kb() -> u64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output();
    out.ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// Linux: SO_RCVBUFFORCE (needs CAP_NET_ADMIN) so the sink never drops and
/// what it reports is what the runtime sent, when it sent it.
#[cfg(target_os = "linux")]
fn force_rcvbuf(sock: &socket2::Socket, bytes: i32) {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, val: *const i32, len: u32) -> i32;
    }
    // SOL_SOCKET = 1, SO_RCVBUFFORCE = 33.
    let _ = unsafe { setsockopt(sock.as_raw_fd(), 1, 33, &bytes, 4) };
}

#[cfg(not(target_os = "linux"))]
fn force_rcvbuf(_sock: &socket2::Socket, _bytes: i32) {}

/// `sndbuf_kb=N` (Linux): shrinks the send buffer of the runtime's socket,
/// found by its address. Where `net.core.wmem_max` grants the 32 MiB the
/// runtime asks for, a token bucket alone never fills it.
#[cfg(target_os = "linux")]
fn limit_send_buffer(addr: SocketAddr) {
    let kb = arg("sndbuf_kb", 0) as usize;
    if kb == 0 {
        return;
    }
    for fd in 3..1_024 {
        // SAFETY: borrowed for the calls below only; they fail on a
        // descriptor that is not an open socket.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        let sock = socket2::SockRef::from(&fd);
        if sock.local_addr().ok().and_then(|a| a.as_socket()) == Some(addr) {
            let _ = sock.set_send_buffer_size(kb * 1024);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn limit_send_buffer(_addr: SocketAddr) {}

struct Sink {
    addr: SocketAddr,
    first: Arc<Vec<AtomicU64>>,
    /// When the last source datagram of each `(frame, conn)` arrived.
    done: Arc<Vec<AtomicU64>>,
    datagrams: Arc<AtomicU64>,
    last_ns: Arc<AtomicU64>,
    max_gap_ns: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    conns: usize,
}

impl Sink {
    fn start(epoch: Instant, conns: usize, frames: usize) -> Self {
        let sock = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .unwrap();
        let _ = sock.set_recv_buffer_size(8 * 1024 * 1024);
        force_rcvbuf(&sock, arg("rcvbuf_mb", 256) as i32 * 1024 * 1024);
        if std::env::args().any(|a| a == "verbose") {
            eprintln!("sink rcvbuf={:?}", sock.recv_buffer_size());
        }
        sock.bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())
            .unwrap();
        let sock: UdpSocket = sock.into();
        sock.set_nonblocking(true).unwrap();
        let addr = sock.local_addr().unwrap();
        let first: Arc<Vec<AtomicU64>> =
            Arc::new((0..conns * frames).map(|_| AtomicU64::new(0)).collect());
        let done: Arc<Vec<AtomicU64>> =
            Arc::new((0..conns * frames).map(|_| AtomicU64::new(0)).collect());
        let t_done = done.clone();
        let datagrams = Arc::new(AtomicU64::new(0));
        let last_ns = Arc::new(AtomicU64::new(0));
        let max_gap_ns = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (t_first, t_n, t_stop) = (first.clone(), datagrams.clone(), stop.clone());
        let (t_last, t_gap) = (last_ns.clone(), max_gap_ns.clone());
        let thread = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let mut n = 0u64;
            // Source datagrams seen of each `(frame, conn)`.
            let mut have = vec![0u16; conns * frames];
            while !t_stop.load(Ordering::Relaxed) {
                match sock.recv(&mut buf) {
                    Ok(len) if len >= 24 => {
                        n += 1;
                        let now = epoch.elapsed().as_nanos() as u64;
                        let last = t_last.load(Ordering::Relaxed);
                        if last != 0 && now - last > t_gap.load(Ordering::Relaxed) {
                            t_gap.store(now - last, Ordering::Relaxed);
                        }
                        t_last.store(now, Ordering::Relaxed);
                        t_n.store(n, Ordering::Relaxed);
                        if (buf[0] >> 3) & 7 != 0 {
                            continue;
                        }
                        let conn = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
                        let frame =
                            u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]) as usize;
                        if conn == 0 || conn > conns || frame >= frames {
                            continue;
                        }
                        let at = frame * conns + conn - 1;
                        let cell = &t_first[at];
                        if cell.load(Ordering::Relaxed) == 0 {
                            cell.store(now, Ordering::Relaxed);
                        }
                        have[at] += 1;
                        if have[at] == u16::from_be_bytes([buf[22], buf[23]]) {
                            t_done[at].store(now, Ordering::Relaxed);
                        }
                    }
                    Ok(_) => {}
                    Err(_) => std::hint::spin_loop(),
                }
            }
        });
        Self {
            addr,
            first,
            done,
            datagrams,
            last_ns,
            max_gap_ns,
            stop,
            thread: Some(thread),
            conns,
        }
    }

    fn seen(&self, frame: usize, conn: usize) -> u64 {
        self.first[frame * self.conns + conn].load(Ordering::Relaxed)
    }

    fn complete(&self, frame: usize, conn: usize) -> u64 {
        self.done[frame * self.conns + conn].load(Ordering::Relaxed)
    }

    fn count(&self) -> u64 {
        self.datagrams.load(Ordering::Relaxed)
    }

    /// Waits until no datagram arrived for `quiet`, or `limit` passed.
    fn settle(&self, quiet: Duration, limit: Duration) {
        let end = Instant::now() + limit;
        let mut last = self.count();
        let mut since = Instant::now();
        while Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
            let now = self.count();
            if now != last {
                last = now;
                since = Instant::now();
            } else if since.elapsed() >= quiet {
                return;
            }
        }
    }

    fn reset_gap(&self) {
        self.last_ns.store(0, Ordering::Relaxed);
        self.max_gap_ns.store(0, Ordering::Relaxed);
    }

    fn finish(mut self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().map(thread::JoinHandle::join);
        self.count()
    }
}

fn video_cfg(peer_conn_id: u32) -> SessionConfig {
    let mut cfg = SessionConfig::broadcast_video(80_000);
    cfg.max_bw_bps = 4_000_000_000;
    cfg.ring_slots = 1024;
    cfg.peer_conn_id = peer_conn_id;
    cfg
}

fn stat(v: &mut Vec<u64>) -> (f64, f64, f64, f64) {
    if v.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    v.sort_unstable();
    let mean = v.iter().sum::<u64>() as f64 / v.len() as f64;
    (
        v[0] as f64 / 1e3,
        v[v.len() / 2] as f64 / 1e3,
        v[v.len() - 1] as f64 / 1e3,
        mean / 1e3,
    )
}

fn setup(sessions: u64, frames: usize, epoch: Instant) -> (Sink, Runtime, Vec<u32>) {
    let sink = Sink::start(epoch, sessions as usize, frames);
    let rt = Runtime::bind("127.0.0.1:0".parse().unwrap(), 1).unwrap();
    limit_send_buffer(rt.shard_addr(0).unwrap());
    let mut ids = Vec::new();
    for i in 0..sessions {
        ids.push(rt.add_session(0, sink.addr, video_cfg(i as u32 + 1)));
    }
    thread::sleep(Duration::from_millis(50));
    (sink, rt, ids)
}

/// A big broadcast with a small one right behind it: when does the small
/// frame reach each viewer?
fn run_hol() {
    let (sessions, len, small, rounds) = (
        arg("sessions", 250),
        arg("len", 60_000),
        arg("small", 80),
        arg("rounds", 5),
    );
    let epoch = Instant::now();
    let (sink, rt, _) = setup(sessions, 2 * rounds as usize, epoch);
    let big: Arc<[u8]> = vec![9u8; len as usize].into();
    let tiny: Arc<[u8]> = vec![7u8; small as usize].into();
    for r in 0..rounds as usize {
        let t0 = epoch.elapsed().as_nanos() as u64;
        rt.broadcast_frame(2 * r as u32, Priority::Ref, Arc::clone(&big));
        let t1 = epoch.elapsed().as_nanos() as u64;
        rt.broadcast_frame(2 * r as u32 + 1, Priority::Audio, Arc::clone(&tiny));
        sink.settle(Duration::from_millis(300), Duration::from_secs(30));
        let col = |f: usize, t: u64| -> Vec<u64> {
            (0..sessions as usize)
                .filter_map(|c| {
                    let at = sink.seen(f, c);
                    (at != 0).then(|| at.saturating_sub(t))
                })
                .collect()
        };
        let mut b = col(2 * r, t0);
        let mut s = col(2 * r + 1, t1);
        let (nb, ns) = (b.len(), s.len());
        let (bmin, bmed, bmax, bmean) = stat(&mut b);
        let (smin, smed, smax, smean) = stat(&mut s);
        println!(
            "probe=hol sessions={sessions} len={len} round={r} big_first_us={bmin:.0} big_median_us={bmed:.0} big_last_us={bmax:.0} big_mean_us={bmean:.0} big_seen={nb} small_first_us={smin:.0} small_median_us={smed:.0} small_last_us={smax:.0} small_mean_us={smean:.0} small_seen={ns} rejected={}",
            rt.rejected_frames()
        );
    }
    rt.shutdown();
    sink.finish();
}

/// Broadcasts at a rate the shard cannot fan out: is the backlog bounded?
fn run_overload() {
    let (sessions, len, fps, secs) = (
        arg("sessions", 250),
        arg("len", 60_000),
        arg("fps", 60),
        arg("secs", 8),
    );
    let frames = (fps * secs) as usize;
    let epoch = Instant::now();
    let (sink, rt, _) = setup(sessions, frames, epoch);
    let rss0 = rss_kb();
    let mut sent_at = vec![0u64; frames];
    let mut accepted = vec![false; frames];
    let mut peak = rss0;
    let start = Instant::now();
    for f in 0..frames {
        // A fresh buffer per frame, as an encoder would hand over.
        let frame: Arc<[u8]> = vec![f as u8; len as usize].into();
        sent_at[f] = epoch.elapsed().as_nanos() as u64;
        accepted[f] = rt.try_broadcast_frame(f as u32, Priority::Ref, frame) != 0;
        if f as u64 % fps == fps - 1 {
            peak = peak.max(rss_kb());
        }
        let next = start + Duration::from_micros((f as u64 + 1) * 1_000_000 / fps);
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        }
    }
    let t_end = epoch.elapsed().as_nanos() as u64;
    let rss_end = rss_kb();
    peak = peak.max(rss_end);
    sink.settle(Duration::from_millis(1000), Duration::from_secs(180));
    let last = sink.last_ns.load(Ordering::Relaxed);
    let lag = |f: usize, c: usize| -> f64 {
        let at = sink.seen(f, c);
        if at == 0 {
            -1.0
        } else {
            at.saturating_sub(sent_at[f]) as f64 / 1e6
        }
    };
    let n_acc = accepted.iter().filter(|a| **a).count();
    let seen0 = (0..frames).filter(|&f| sink.seen(f, 0) != 0).count();
    let seen_last = (0..frames)
        .filter(|&f| sink.seen(f, sessions as usize - 1) != 0)
        .count();
    let worst0 = (0..frames).map(|f| lag(f, 0)).fold(0.0f64, f64::max);
    let worst_last = (0..frames)
        .map(|f| lag(f, sessions as usize - 1))
        .fold(0.0f64, f64::max);
    println!(
        "probe=overload sessions={sessions} len={len} fps={fps} secs={secs} submitted={frames} accepted={n_acc} rejected_commands={} rejected_frames={} viewer0_frames_seen={seen0} viewer0_worst_lag_ms={worst0:.0} last_viewer_frames_seen={seen_last} last_viewer_worst_lag_ms={worst_last:.0} lag_viewer0_at_25pct_ms={:.0} at_50pct_ms={:.0} at_75pct_ms={:.0} at_end_ms={:.0} drain_after_last_submit_ms={:.0} rss_start_mb={:.1} rss_at_end_of_submit_mb={:.1} rss_peak_mb={:.1}",
        rt.rejected_commands(),
        rt.rejected_frames(),
        lag(frames / 4, 0),
        lag(frames / 2, 0),
        lag(frames * 3 / 4, 0),
        lag(frames - 1, 0),
        last.saturating_sub(t_end) as f64 / 1e6,
        rss0 as f64 / 1024.0,
        rss_end as f64 / 1024.0,
        peak as f64 / 1024.0,
    );
    rt.shutdown();
    let got = sink.finish();
    println!("probe=overload-sink datagrams={got}");
}

/// One broadcast at a time: total fan-out time and the longest silence at
/// the sink while it is in progress (a stalled shard shows as a gap).
fn run_fan() {
    let (sessions, len, rounds) = (arg("sessions", 250), arg("len", 60_000), arg("rounds", 3));
    let epoch = Instant::now();
    let (sink, rt, _) = setup(sessions, rounds as usize, epoch);
    let frame: Arc<[u8]> = vec![9u8; len as usize].into();
    for r in 0..rounds as usize {
        sink.reset_gap();
        let before = sink.count();
        let t0 = epoch.elapsed().as_nanos() as u64;
        rt.broadcast_frame(r as u32, Priority::Ref, Arc::clone(&frame));
        sink.settle(Duration::from_millis(1500), Duration::from_secs(120));
        let mut v: Vec<u64> = (0..sessions as usize)
            .filter_map(|c| {
                let at = sink.seen(r, c);
                (at != 0).then(|| at.saturating_sub(t0))
            })
            .collect();
        let n = v.len();
        let (vmin, vmed, vmax, _) = stat(&mut v);
        let mut d: Vec<u64> = (0..sessions as usize)
            .filter_map(|c| {
                let at = sink.complete(r, c);
                (at != 0).then(|| at.saturating_sub(t0))
            })
            .collect();
        let nd = d.len();
        let (dmin, dmed, dmax, dmean) = stat(&mut d);
        println!(
            "probe=fan sessions={sessions} len={len} round={r} first_viewer_ms={:.2} median_viewer_ms={:.2} last_viewer_ms={:.2} viewers_seen={n} done_first_ms={:.2} done_median_ms={:.2} done_mean_ms={:.2} done_last_ms={:.2} viewers_done={nd} last_datagram_ms={:.1} max_silence_ms={:.2} datagrams={} rejected={}",
            vmin / 1e3,
            vmed / 1e3,
            vmax / 1e3,
            dmin / 1e3,
            dmed / 1e3,
            dmean / 1e3,
            dmax / 1e3,
            sink.last_ns.load(Ordering::Relaxed).saturating_sub(t0) as f64 / 1e6,
            sink.max_gap_ns.load(Ordering::Relaxed) as f64 / 1e6,
            sink.count() - before,
            rt.rejected_frames()
        );
    }
    rt.shutdown();
    sink.finish();
}

/// A broadcast followed by one small per-viewer frame for every viewer.
fn run_mixed() {
    let (sessions, len, rounds) = (arg("sessions", 1000), arg("len", 60_000), arg("rounds", 5));
    let epoch = Instant::now();
    let (sink, rt, ids) = setup(sessions, 2 * rounds as usize, epoch);
    let frame: Arc<[u8]> = vec![9u8; len as usize].into();
    for r in 0..rounds as usize {
        sink.reset_gap();
        let t0 = epoch.elapsed().as_nanos() as u64;
        rt.broadcast_frame(2 * r as u32, Priority::Ref, Arc::clone(&frame));
        let mut refused = 0u64;
        for &id in ids.iter().rev() {
            while !rt.try_send_frame(0, id, 2 * r as u32 + 1, Priority::Audio, vec![1u8; 80]) {
                refused += 1;
                thread::yield_now();
            }
        }
        let t1 = epoch.elapsed().as_nanos() as u64;
        sink.settle(Duration::from_millis(500), Duration::from_secs(60));
        let mut v: Vec<u64> = (0..sessions as usize)
            .filter_map(|c| {
                let at = sink.seen(2 * r, c);
                (at != 0).then(|| at.saturating_sub(t0))
            })
            .collect();
        let n = v.len();
        let (vmin, vmed, vmax, _) = stat(&mut v);
        println!(
            "probe=mixed sessions={sessions} round={r} submit_ms={:.2} queue_full_retries={refused} first_viewer_ms={:.2} median_viewer_ms={:.2} last_viewer_ms={:.2} viewers_seen={n} max_silence_ms={:.2}",
            (t1 - t0) as f64 / 1e6,
            vmin / 1e3,
            vmed / 1e3,
            vmax / 1e3,
            sink.max_gap_ns.load(Ordering::Relaxed) as f64 / 1e6,
        );
    }
    rt.shutdown();
    sink.finish();
}

fn body(frame: u32, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u32 * 17 + frame * 29) as u8).collect()
}

/// Client SDK listener in its own process (cross-build interop).
fn run_listen() {
    use wavey_rt::{ClientConfig, Listener, MediaLane};
    let (port, n, len) = (arg("port", 47001), arg("n", 300), arg("len", 60_000));
    let cfg = ClientConfig::for_lane(MediaLane::Video4k, 120);
    let listener = Listener::bind(format!("127.0.0.1:{port}").parse().unwrap(), cfg).unwrap();
    println!("probe=listen ready");
    let receiver = listener
        .accept_timeout(Duration::from_secs(30))
        .unwrap()
        .expect("a caller");
    let (mut got, mut bad, mut order) = (0u64, 0u64, 0u64);
    let mut next = 0u32;
    let deadline = Instant::now() + Duration::from_secs(60);
    while got + bad < n && Instant::now() < deadline {
        match receiver.recv_frame_timeout(Duration::from_secs(3)) {
            Ok(Some(obj)) => {
                if obj.payload == body(obj.frame_id, len as usize) {
                    got += 1;
                } else {
                    bad += 1;
                }
                if obj.frame_id != next {
                    order += 1;
                }
                next = obj.frame_id + 1;
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    let st = receiver.stats();
    println!(
        "probe=listen expected={n} good={got} bad={bad} out_of_order={order} pkts_recv={} pkts_dropped={} fec_recovered={}",
        st.map_or(0, |s| s.pkts_recv),
        st.map_or(0, |s| s.pkts_dropped),
        st.map_or(0, |s| s.pkts_fec_recovered),
    );
}

/// Client SDK sender in its own process (cross-build interop).
fn run_call() {
    use wavey_rt::{ClientConfig, MediaLane, Sender};
    let (port, n, len, fps) = (arg("port", 47001), arg("n", 300), arg("len", 60_000), arg("fps", 60));
    let cfg = ClientConfig::for_lane(MediaLane::Video4k, 120);
    let sender = Sender::connect(format!("127.0.0.1:{port}").parse().unwrap(), cfg).unwrap();
    let start = Instant::now();
    let mut would_block = 0u64;
    for f in 0..n as u32 {
        while sender
            .send_frame_with_id(f, Priority::Ref, body(f, len as usize))
            .is_err()
        {
            would_block += 1;
            thread::sleep(Duration::from_micros(200));
        }
        let next = start + Duration::from_micros((u64::from(f) + 1) * 1_000_000 / fps);
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        }
    }
    thread::sleep(Duration::from_millis(1500));
    let st = sender.stats();
    println!(
        "probe=call sent={n} would_block={would_block} pkts_sent={} pkts_rexmit={} feedback_recv={}",
        st.map_or(0, |s| s.pkts_sent),
        st.map_or(0, |s| s.pkts_rexmit),
        st.map_or(0, |s| s.feedback_recv),
    );
    sender.close();
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("hol") => run_hol(),
        Some("overload") => run_overload(),
        Some("fan") => run_fan(),
        Some("mixed") => run_mixed(),
        Some("listen") => run_listen(),
        Some("call") => run_call(),
        _ => eprintln!("modes: fan | hol | overload | mixed | listen | call"),
    }
}
