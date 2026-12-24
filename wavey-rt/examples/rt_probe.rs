//! Latency and cost probe for the `wavey-rt` runtime crate.
//!
//! Every mode measures from the application's call to the first datagram of
//! that frame arriving on a loopback sink socket (read by a spinning thread),
//! so it covers the hand-off to the I/O thread, the enqueue and the send.
//!
//! ```text
//! cargo run --release -p wavey-rt --example rt_probe -- send  len=60000 n=400 gap_us=16666
//! cargo run --release -p wavey-rt --example rt_probe -- burst threads=8 n=10000 len=80
//! cargo run --release -p wavey-rt --example rt_probe -- bcast sessions=1000 len=60000 frames=5
//! cargo run --release -p wavey-rt --example rt_probe -- sdk   len=60000 n=300 fps=60
//! cargo run --release -p wavey-rt --example rt_probe -- reasm len=60000 frames=3000
//! cargo run --release -p wavey-rt --example rt_probe -- relay edges=4 len=60000 frames=200
//! ```
//!
//! Lines that end in `// new-api` use calls added after the base commit; the
//! same file with those lines removed builds against the base tree, which is
//! how before/after pairs are taken (wrap the run in `/usr/bin/time -l` on
//! macOS or `/usr/bin/time -v` on Linux for CPU, peak RSS and context
//! switches, and in `strace -c -f` for system calls).

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use wavey_rt::{ClientConfig, Listener, MediaLane, Priority, Runtime, Sender, SessionConfig};

fn arg(name: &str, default: u64) -> u64 {
    let key = format!("{name}=");
    std::env::args()
        .find_map(|a| a.strip_prefix(&key).and_then(|v| v.parse().ok()))
        .unwrap_or(default)
}

fn pct(v: &mut [u64], p: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[((v.len() as f64 * p) as usize).min(v.len() - 1)]
}

/// Linux: SO_RCVBUFFORCE (needs CAP_NET_ADMIN), past net.core.rmem_max. A
/// sink that drops the first datagrams of a frame reports the time of a
/// later one, or of a tail repair some 80 ms on: before believing a time,
/// check that `sink_datagrams` equals `engine_sent` in the output.
#[cfg(target_os = "linux")]
fn force_rcvbuf(sock: &socket2::Socket, bytes: i32) {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, val: *const i32, len: u32) -> i32;
    }
    // SAFETY: `val` points at an i32 that outlives the call and `len` is
    // its size; the descriptor is open. SOL_SOCKET = 1, SO_RCVBUFFORCE = 33.
    let _ = unsafe { setsockopt(sock.as_raw_fd(), 1, 33, &bytes, 4) };
}

#[cfg(not(target_os = "linux"))]
fn force_rcvbuf(_sock: &socket2::Socket, _bytes: i32) {}

/// A loopback socket with a large receive buffer and a thread that spins
/// on it, recording when the first datagram of each `(conn, frame)` arrived
/// (nanoseconds since `epoch`, 0 = not seen).
struct Sink {
    addr: SocketAddr,
    first: Arc<Vec<AtomicU64>>,
    datagrams: Arc<AtomicU64>,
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
        force_rcvbuf(&sock, 512 * 1024 * 1024);
        sock.bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())
            .unwrap();
        let sock: UdpSocket = sock.into();
        sock.set_nonblocking(true).unwrap();
        let addr = sock.local_addr().unwrap();
        let first: Arc<Vec<AtomicU64>> =
            Arc::new((0..conns * frames).map(|_| AtomicU64::new(0)).collect());
        let datagrams = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (t_first, t_n, t_stop) = (first.clone(), datagrams.clone(), stop.clone());
        let thread = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let mut n = 0u64;
            while !t_stop.load(Ordering::Relaxed) {
                match sock.recv(&mut buf) {
                    Ok(len) if len >= 24 => {
                        n += 1;
                        // SourceData: type 0 in bits 3..6 of byte 0.
                        if (buf[0] >> 3) & 7 != 0 {
                            continue;
                        }
                        let conn = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
                        let frame =
                            u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]) as usize;
                        if conn == 0 || conn > conns || frame >= frames {
                            continue;
                        }
                        let cell = &t_first[frame * conns + conn - 1];
                        if cell.load(Ordering::Relaxed) == 0 {
                            cell.store(epoch.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        }
                    }
                    Ok(_) => {}
                    Err(_) => {
                        t_n.store(n, Ordering::Relaxed);
                        std::hint::spin_loop();
                    }
                }
            }
            t_n.store(n, Ordering::Relaxed);
        });
        Self {
            addr,
            first,
            datagrams,
            stop,
            thread: Some(thread),
            conns,
        }
    }

    fn seen(&self, frame: usize, conn: usize) -> u64 {
        self.first[frame * self.conns + conn].load(Ordering::Relaxed)
    }

    fn finish(mut self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().map(thread::JoinHandle::join);
        self.datagrams.load(Ordering::Relaxed)
    }
}

fn video_cfg(peer_conn_id: u32) -> SessionConfig {
    let mut cfg = SessionConfig::broadcast_video(80_000);
    cfg.max_bw_bps = 4_000_000_000;
    cfg.ring_slots = 16_384;
    cfg.peer_conn_id = peer_conn_id;
    cfg
}

/// One session, one frame every `gap_us`: the cost of `send` on the calling
/// thread and the time until the frame's first datagram is on the wire.
fn run_send() {
    let (len, n, gap) = (arg("len", 60_000), arg("n", 400), arg("gap_us", 16_666));
    let epoch = Instant::now();
    let sink = Sink::start(epoch, 1, n as usize);
    let rt = Runtime::bind("127.0.0.1:0".parse().unwrap(), 1).unwrap();
    let id = rt.add_session(0, sink.addr, video_cfg(1));
    thread::sleep(Duration::from_millis(20));
    let mut call = Vec::with_capacity(n as usize);
    let mut sent_at = Vec::with_capacity(n as usize);
    for f in 0..n {
        let payload = vec![f as u8; len as usize];
        let t0 = epoch.elapsed().as_nanos() as u64;
        rt.try_send_frame(0, id, f as u32, Priority::Ref, payload);
        let t1 = epoch.elapsed().as_nanos() as u64;
        call.push(t1 - t0);
        sent_at.push(t0);
        let until = Instant::now() + Duration::from_micros(gap);
        while Instant::now() < until {
            thread::sleep(Duration::from_micros(200));
        }
    }
    thread::sleep(Duration::from_millis(100));
    let mut wire: Vec<u64> = (0..n as usize)
        .filter_map(|f| {
            let at = sink.seen(f, 0);
            (at != 0).then(|| at.saturating_sub(sent_at[f]))
        })
        .collect();
    let lost = n as usize - wire.len();
    println!(
        "probe=send len={len} n={n} gap_us={gap} call_p50_ns={} call_p99_ns={} wire_p50_us={:.1} wire_p99_us={:.1} wire_max_us={:.1} unseen={lost}",
        pct(&mut call, 0.5),
        pct(&mut call, 0.99),
        pct(&mut wire, 0.5) as f64 / 1e3,
        pct(&mut wire, 0.99) as f64 / 1e3,
        pct(&mut wire, 1.0) as f64 / 1e3,
    );
    let s = rt.stats(); // new-api
    println!("probe=send-rt commands={} wakes={} parks={} turns={}", s.commands, s.wakes, s.parks, s.turns); // new-api
    rt.shutdown();
    sink.finish();
}

/// `threads` application threads send `n` small frames in total to one
/// session as fast as the queue admits them.
fn run_burst() {
    let (threads, n, len) = (arg("threads", 8), arg("n", 10_000), arg("len", 80));
    let per = n / threads;
    let total = per * threads;
    let epoch = Instant::now();
    let sink = Sink::start(epoch, 1, total as usize);
    let rt = Arc::new(Runtime::bind("127.0.0.1:0".parse().unwrap(), 1).unwrap());
    let id = rt.add_session(0, sink.addr, video_cfg(1));
    thread::sleep(Duration::from_millis(20));
    let sent_at: Arc<Vec<AtomicU64>> = Arc::new((0..total).map(|_| AtomicU64::new(0)).collect());
    let t_start = Instant::now();
    let mut handles = Vec::new();
    for t in 0..threads {
        let (rt, sent_at) = (rt.clone(), sent_at.clone());
        handles.push(thread::spawn(move || {
            let mut call = Vec::with_capacity(per as usize);
            let mut retries = 0u64;
            for i in 0..per {
                let f = t * per + i;
                loop {
                    let payload = vec![f as u8; len as usize];
                    let t0 = epoch.elapsed().as_nanos() as u64;
                    let ok = rt.try_send_frame(0, id, f as u32, Priority::Ref, payload);
                    let t1 = epoch.elapsed().as_nanos() as u64;
                    if ok {
                        call.push(t1 - t0);
                        sent_at[f as usize].store(t0, Ordering::Relaxed);
                        break;
                    }
                    retries += 1;
                    thread::yield_now();
                }
            }
            (call, retries)
        }));
    }
    let mut call = Vec::new();
    let mut retries = 0;
    for h in handles {
        let (c, r) = h.join().unwrap();
        call.extend(c);
        retries += r;
    }
    let produce_ms = t_start.elapsed().as_secs_f64() * 1e3;
    thread::sleep(Duration::from_millis(300));
    let mut wire: Vec<u64> = (0..total as usize)
        .filter_map(|f| {
            let at = sink.seen(f, 0);
            (at != 0).then(|| at.saturating_sub(sent_at[f].load(Ordering::Relaxed)))
        })
        .collect();
    let unseen = total as usize - wire.len();
    println!(
        "probe=burst threads={threads} n={total} len={len} produce_ms={produce_ms:.1} queue_full_retries={retries} call_p50_ns={} call_p99_ns={} wire_p50_us={:.1} wire_p99_us={:.1} wire_max_us={:.1} unseen={unseen}",
        pct(&mut call, 0.5),
        pct(&mut call, 0.99),
        pct(&mut wire, 0.5) as f64 / 1e3,
        pct(&mut wire, 0.99) as f64 / 1e3,
        pct(&mut wire, 1.0) as f64 / 1e3,
    );
    let s = rt.stats(); // new-api
    println!("probe=burst-rt commands={} wakes={} parks={} turns={}", s.commands, s.wakes, s.parks, s.turns); // new-api
    drop(rt);
    sink.finish();
}

/// One broadcast to `sessions` sessions on one shard: when the first
/// datagram for the first, the median and the last viewer is on the wire.
fn run_bcast() {
    let (sessions, len, frames) = (arg("sessions", 1000), arg("len", 60_000), arg("frames", 5));
    let gap = Duration::from_millis(arg("gap_ms", 400));
    let shards = arg("shards", 1) as usize;
    let epoch = Instant::now();
    let sink = Sink::start(epoch, sessions as usize, frames as usize);
    let rt = Runtime::bind("127.0.0.1:0".parse().unwrap(), shards).unwrap();
    let mut ids = Vec::new();
    for i in 0..sessions {
        let mut cfg = video_cfg(i as u32 + 1);
        cfg.ring_slots = 1024;
        let shard = i as usize % shards;
        ids.push((shard, rt.add_session(shard, sink.addr, cfg)));
    }
    thread::sleep(Duration::from_millis(50));
    let frame: Arc<[u8]> = vec![9u8; len as usize].into();
    let mut sent_at = Vec::new();
    for f in 0..frames {
        let t0 = epoch.elapsed().as_nanos() as u64;
        rt.broadcast_frame(f as u32, Priority::Ref, Arc::clone(&frame));
        sent_at.push(t0);
        thread::sleep(gap);
    }
    let (mut firsts, mut medians, mut lasts, mut seen_all) = (vec![], vec![], vec![], 0usize);
    for f in 0..frames as usize {
        let mut v: Vec<u64> = (0..sessions as usize)
            .filter_map(|c| {
                let at = sink.seen(f, c);
                (at != 0).then(|| at.saturating_sub(sent_at[f]))
            })
            .collect();
        seen_all += v.len();
        if v.is_empty() {
            continue;
        }
        v.sort_unstable();
        firsts.push(v[0]);
        medians.push(v[v.len() / 2]);
        lasts.push(v[v.len() - 1]);
    }
    let us = |v: &mut Vec<u64>, p: f64| pct(v, p) as f64 / 1e3;
    println!(
        "probe=bcast sessions={sessions} shards={shards} len={len} frames={frames} first_viewer_us_min={:.0} first_viewer_us_med={:.0} median_viewer_us_min={:.0} median_viewer_us_med={:.0} last_viewer_us_min={:.0} last_viewer_us_med={:.0} viewers_seen={}/{} rejected_frames={}",
        us(&mut firsts, 0.0),
        us(&mut firsts, 0.5),
        us(&mut medians, 0.0),
        us(&mut medians, 0.5),
        us(&mut lasts, 0.0),
        us(&mut lasts, 0.5),
        seen_all,
        sessions * frames,
        rt.rejected_frames(),
    );
    let s = rt.stats(); // new-api
    println!("probe=bcast-rt commands={} wakes={} parks={} turns={} slices={}", s.commands, s.wakes, s.parks, s.turns, s.broadcast_slices); // new-api
    let io = rt.engine_stats(0).unwrap(); // new-api
    println!("probe=bcast-io send_syscalls={} send_packets={} gso_segments={} recv_syscalls={} engine_turns={}", io.send_syscalls, io.send_packets, io.gso_segments, io.recv_syscalls, io.turns); // new-api
    let sent: u64 = ids.iter().map(|&(s, id)| rt.session_stats(s, id).map_or(0, |st| st.wire_sent)).sum(); // new-api
    rt.shutdown();
    let got = sink.finish();
    println!("probe=bcast-sink sink_datagrams={got}");
    println!("probe=bcast-sent engine_sent={sent}"); // new-api
}

/// Client SDK end to end: `Sender` to `Listener` on loopback, from
/// `send_video` to `recv_frame` returning the reassembled frame.
fn run_sdk() {
    let (len, n, fps) = (arg("len", 60_000), arg("n", 300), arg("fps", 60));
    let lane = if len <= 1316 {
        MediaLane::AudioOpus1ms
    } else {
        MediaLane::Video4k
    };
    let cfg = ClientConfig::for_lane(lane, 60);
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap();
    let sender = Sender::connect(listener.local_addr(), cfg).unwrap();
    let receiver = listener.accept().unwrap();
    let epoch = Instant::now();
    let sent_at: Arc<Vec<AtomicU64>> = Arc::new((0..n).map(|_| AtomicU64::new(0)).collect());
    let t_sent = sent_at.clone();
    let consumer = thread::spawn(move || {
        let mut lat = Vec::new();
        let mut bad = 0u64;
        let deadline = Instant::now() + Duration::from_secs(n / fps + 5);
        while (lat.len() as u64 + bad) < n && Instant::now() < deadline {
            let Ok(Some(obj)) = receiver.recv_frame_timeout(Duration::from_millis(200)) else {
                continue;
            };
            let at = epoch.elapsed().as_nanos() as u64;
            let f = obj.frame_id as usize;
            if obj.payload.len() != len as usize || obj.payload[0] != f as u8 {
                bad += 1;
                continue;
            }
            lat.push(at.saturating_sub(t_sent[f].load(Ordering::Relaxed)));
        }
        (lat, bad)
    });
    let mut call = Vec::new();
    let gap = Duration::from_nanos(1_000_000_000 / fps);
    let start = Instant::now();
    for f in 0..n {
        let due = start + gap * f as u32;
        while Instant::now() < due {
            thread::sleep(Duration::from_micros(100));
        }
        let payload = vec![f as u8; len as usize];
        let t0 = epoch.elapsed().as_nanos() as u64;
        sent_at[f as usize].store(t0, Ordering::Relaxed);
        let ok = sender.send_frame_with_id(f as u32, Priority::Ref, payload).is_ok();
        call.push(epoch.elapsed().as_nanos() as u64 - t0);
        if !ok {
            eprintln!("frame {f} refused by the sender queue");
        }
    }
    let (mut lat, bad) = consumer.join().unwrap();
    println!(
        "probe=sdk len={len} n={n} fps={fps} frames_ok={} frames_bad={bad} call_p50_ns={} call_p99_ns={} e2e_p50_us={:.1} e2e_p99_us={:.1} e2e_max_us={:.1}",
        lat.len(),
        pct(&mut call, 0.5),
        pct(&mut call, 0.99),
        pct(&mut lat, 0.5) as f64 / 1e3,
        pct(&mut lat, 0.99) as f64 / 1e3,
        pct(&mut lat, 1.0) as f64 / 1e3,
    );
    sender.close();
    listener.close();
}

/// Cost of reassembling frames from in-order fragments, no network: the
/// best of five rounds. The consumer hands each buffer back where the
/// tree under test has a call for that.
fn run_reasm() {
    use wavey_rt::FrameReassembler;
    use wavey_rt_core::DeliveredPacket;
    let frames = arg("frames", 3_000) as u32;
    let len = arg("len", 60_000) as usize;
    let frag = 1_316usize;
    let fc = len.div_ceil(frag);
    let data = vec![0xA5u8; frag];
    let mut r = FrameReassembler::new(64);
    let mut best = u64::MAX;
    for round in 0..5u32 {
        let t = Instant::now();
        for f in 0..frames {
            for i in 0..fc {
                let l = if i == fc - 1 { len - frag * (fc - 1) } else { frag };
                let meta = DeliveredPacket {
                    conn_id: 1,
                    seq: 0,
                    frame_id: round * frames + f,
                    frag_idx: i as u16,
                    frag_count: fc as u16,
                    priority: Priority::Ref,
                    len: l,
                    sender_ts_us: 0,
                    delivery_us: 0,
                    recovered_by_fec: false,
                    retransmitted: false,
                };
                if let Some(obj) = r.push(meta, &data[..l]) {
                    std::hint::black_box(&obj.payload);
                    r.recycle(obj.payload); // new-api
                }
            }
        }
        best = best.min(t.elapsed().as_nanos() as u64);
    }
    println!(
        "probe=reasm len={len} frames={frames} ns_per_frame={} ns_per_fragment={}",
        best / u64::from(frames),
        best / (u64::from(frames) * fc as u64)
    );
}

/// Time spent inside `MeshRelay::step` forwarding one origin to several
/// edges, everything driven from this thread over loopback.
fn run_relay() {
    use mio::{Events, Poll, Token};
    use wavey_rt::mesh::MeshRelay;
    use wavey_rt_mio::Engine;
    let edges_n = arg("edges", 4) as usize;
    let frames = arg("frames", 200) as u32;
    let len = arg("len", 60_000) as usize;
    let cfg = MediaLane::Video4k.session_config(200);
    let node = |listen: bool| {
        let poll = Poll::new().unwrap();
        let mut eng =
            Engine::bind(poll.registry(), Token(1), "127.0.0.1:0".parse().unwrap(), false).unwrap();
        if listen {
            eng.set_listen_config(MediaLane::Video4k.session_config(200));
        }
        (poll, Events::with_capacity(64), eng, 0u64)
    };
    let mut edges: Vec<_> = (0..edges_n).map(|_| node(true)).collect();
    let addrs: Vec<SocketAddr> = edges.iter().map(|e| e.2.local_addr()).collect();
    let mut relay =
        MeshRelay::bind("127.0.0.1:0".parse().unwrap(), &addrs, MediaLane::Video4k, 200).unwrap();
    let mut origin = node(false);
    let cid = origin.2.connect(Instant::now(), relay.listen_addr(), cfg);
    let pump = |n: &mut (Poll, Events, Engine, u64)| {
        let now = Instant::now();
        let _ = n.2.service(now);
        while n.2.pop_accepted().is_some() {}
        let got = &mut n.3;
        while n.2.drain_ready(now, 64, usize::MAX, |_, _, _| *got += 1) != 0 {}
        let _ = n.0.poll(&mut n.1, Some(Duration::ZERO));
    };
    let mut in_step = Duration::ZERO;
    let mut steps = 0u64;
    let payload: Vec<u8> = (0..len).map(|i| (i * 31) as u8).collect();
    let units = len.div_ceil(1_316) as u64;
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut sent = 0u32;
    loop {
        assert!(Instant::now() < deadline, "relay probe timed out");
        pump(&mut origin);
        let t = Instant::now();
        relay.step(Duration::ZERO).unwrap();
        in_step += t.elapsed();
        steps += 1;
        for e in edges.iter_mut() {
            pump(e);
        }
        if !origin.2.is_connected(cid) || !relay.all_downstream_connected() {
            continue;
        }
        // The next frame goes once every edge has all of the last one.
        let done = edges.iter().all(|e| e.3 >= u64::from(sent) * units);
        if done && sent == frames {
            break;
        }
        if done {
            origin
                .2
                .send_frame(Instant::now(), cid, sent, Priority::Ref, &payload)
                .unwrap();
            sent += 1;
        }
    }
    let forwarded = relay.forwarded_pkts();
    println!(
        "probe=relay edges={edges_n} len={len} frames={frames} forwarded_units={forwarded} steps={steps} step_ms={:.2} step_ns_per_unit={} step_ns_per_unit_per_edge={}",
        in_step.as_secs_f64() * 1e3,
        in_step.as_nanos() as u64 / forwarded.max(1),
        in_step.as_nanos() as u64 / (forwarded.max(1) * edges_n as u64),
    );
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("send") => run_send(),
        Some("burst") => run_burst(),
        Some("bcast") => run_bcast(),
        Some("sdk") => run_sdk(),
        Some("reasm") => run_reasm(),
        Some("relay") => run_relay(),
        _ => eprintln!("usage: rt_probe send|burst|bcast|sdk|reasm|relay [key=value ...]"),
    }
}
