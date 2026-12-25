//! The crate's own servers and receivers, each a process of its own, to
//! measure what a receiver's `FeedbackMode` changes: `Runtime` with viewers
//! that stay or join, `Sender` to `Listener`, and a `MeshRelay` in between.
//!
//! ```text
//! role_bench serve  listen=IP:PORT start_ms=T [shards=2] [trace_ms=20 trace=FILE]
//! role_bench view   peer=IP:PORT   start_ms=T viewers=64 [joiners=0] [threads=2] [base_port=0] dump=FILE
//! role_bench send   peer=IP:PORT   start_ms=T [streams=1]
//! role_bench relay  listen=IP:PORT start_ms=T to=IP:PORT,IP:PORT
//! role_bench listen listen=IP:PORT start_ms=T [count=1] [streams=1] dump=FILE
//!
//! everywhere   feedback=steady|on-change|default  latency_ms=80 secs=4
//! serve, view  mode=immediate|tsbpd|auto  fec=on|off
//! the others   lane=video|audio|ingest
//! who sends    fps=30 frame=16400 key=1 gop=30   (every gop-th frame is key times as large)
//! ```
//!
//! They share one clock: run them on one machine, joined by virtual links,
//! and give all the same `start_ms`, the wall clock at the first frame, some
//! seconds ahead. Each prints one JSON line. `cpu_ms` is the processor time of
//! the process while the media ran (Linux). `dump` has when each receiver
//! had each frame (see `write_dump`), and `trace` what the server knows of each
//! viewer: time (ms from the start), viewer, then `srtt_us rttvar_us loss_ppm
//! pkts_sent pkts_rexmit repairs_proactive repairs_coded feedback_recv`.
//! `default` leaves the mode to the role: `on-change` for all but `view`, which
//! is an [`Engine`] with a [`SessionConfig`] and has to be told.

use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wavey_rt::{
    ClientConfig, DeliveryMode, Engine, EngineConfig, FecMode, FeedbackMode, Listener, MediaLane,
    MeshRelay, Poll, Priority, Runtime, RuntimeConfig, Sender, SessionConfig, SessionStats, Token,
};
use wavey_rt_mio::Waiter;

/// How long the receivers go on after the last frame.
const TAIL: Duration = Duration::from_millis(700);

fn text(key: &str) -> Option<String> {
    std::env::args()
        .skip(2)
        .find_map(|a| Some(a.strip_prefix(key)?.strip_prefix('=')?.to_string()))
}

fn arg<T: std::str::FromStr>(key: &str, default: T) -> T {
    match text(key) {
        None => default,
        Some(v) => v.parse().unwrap_or_else(|_| panic!("{key}={v}?")),
    }
}

fn wall_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as i64)
}

/// `at` (µs on the wall clock) on this process's own clock.
fn instant_of(at: i64) -> Instant {
    let (now, wall) = (Instant::now(), wall_us());
    if at >= wall {
        now + Duration::from_micros((at - wall) as u64)
    } else {
        now - Duration::from_micros((wall - at) as u64)
    }
}

fn sleep_until(at: Instant) {
    std::thread::sleep(at.saturating_duration_since(Instant::now()));
}

/// Processor time of the threads alive now (ms).
fn cpu_ms() -> f64 {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return 0.0;
    };
    let ns: u64 = tasks
        .flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("schedstat")).ok())
        .filter_map(|s| s.split(' ').next()?.parse::<u64>().ok())
        .sum();
    ns as f64 / 1e6
}

fn feedback() -> Option<FeedbackMode> {
    match text("feedback").as_deref() {
        None | Some("default") => None,
        Some("steady") => Some(FeedbackMode::Steady),
        Some("on-change") => Some(FeedbackMode::OnChange),
        Some(other) => panic!("feedback={other}?"),
    }
}

/// The media: what frame `f` weighs, and when it is due.
#[derive(Clone, Copy)]
struct Media {
    start: i64,
    fps: u64,
    secs: u64,
    frame: usize,
    key: usize,
    gop: u64,
}

impl Media {
    fn new() -> Self {
        let fps = arg("fps", 30);
        Self {
            start: arg::<i64>("start_ms", 0) * 1_000,
            fps,
            secs: arg("secs", 4),
            frame: arg("frame", 16_400),
            key: arg("key", 1),
            gop: arg("gop", fps),
        }
    }

    fn frames(&self) -> usize {
        (self.fps * self.secs) as usize
    }

    fn end(&self) -> i64 {
        self.start + (self.secs * 1_000_000) as i64
    }

    fn is_key(&self, f: usize) -> bool {
        (f as u64).is_multiple_of(self.gop)
    }

    /// Sleeps until frame `f` is due and returns it, stamped.
    fn next(&self, f: usize) -> Vec<u8> {
        let mut buf = vec![f as u8; self.frame * if self.is_key(f) { self.key } else { 1 }];
        sleep_until(instant_of(
            self.start + (f as u64 * 1_000_000 / self.fps) as i64,
        ));
        buf[..8].copy_from_slice(&wall_us().to_le_bytes());
        buf
    }
}

fn session() -> SessionConfig {
    let mut cfg = SessionConfig {
        latency_us: arg("latency_ms", 80u64) * 1_000,
        delivery_mode: match arg("mode", "immediate".to_string()).as_str() {
            "tsbpd" => DeliveryMode::Tsbpd,
            "auto" => DeliveryMode::Auto,
            _ => DeliveryMode::Immediate,
        },
        fec_mode: match arg("fec", "on".to_string()).as_str() {
            "off" => FecMode::Off,
            _ => FecMode::Adaptive,
        },
        ring_slots: arg("ring_slots", 2_048),
        ..SessionConfig::default()
    };
    cfg.feedback = feedback().unwrap_or(FeedbackMode::OnChange);
    cfg
}

fn lane() -> MediaLane {
    match arg("lane", "video".to_string()).as_str() {
        "audio" => MediaLane::AudioOpus1ms,
        "ingest" => MediaLane::BroadcastIngest,
        _ => MediaLane::Video4k,
    }
}

fn client() -> ClientConfig {
    let mut cfg = ClientConfig::for_lane(lane(), arg("latency_ms", 80));
    cfg.feedback = feedback().unwrap_or(cfg.feedback);
    cfg
}

/// The counters of a sending session, as JSON fields.
fn sent_json(stats: &[SessionStats]) -> String {
    let sum = |f: fn(&SessionStats) -> u64| stats.iter().map(f).sum::<u64>();
    format!(
        "\"pkts_sent\":{},\"pkts_rexmit\":{},\"repairs_proactive\":{},\"repairs_coded\":{},\"feedback_recv\":{},\"refused\":{}",
        sum(|s| s.pkts_sent),
        sum(|s| s.pkts_rexmit),
        sum(|s| s.repairs_proactive_sent),
        sum(|s| s.repairs_coded_arq_sent),
        sum(|s| s.feedback_recv),
        sum(|s| s.enqueue_rejected),
    )
}

fn serve() {
    let m = Media::new();
    let mut cfg = RuntimeConfig::shards(arg("shards", 2));
    cfg.engine.handshakes_per_turn = arg("handshakes_per_turn", cfg.engine.handshakes_per_turn);
    cfg.engine.feedback_wait_us = arg("feedback_wait_us", 0);
    cfg.accept_backlog = 1 << 14;
    cfg.listen = Some(session());
    let rt =
        Runtime::bind_with(arg("listen", "0.0.0.0:21480".parse().unwrap()), cfg).expect("bind");
    let stats = |ids: &[(usize, u32)]| -> Vec<SessionStats> {
        let of = |&(shard, id): &(usize, u32)| rt.session_stats(shard, id).unwrap_or_default();
        ids.iter().map(of).collect()
    };
    let every = Duration::from_millis(arg("trace_ms", 0));
    let mut trace = String::new();
    let mut ids = Vec::new();
    sleep_until(instant_of(m.start - 100_000));
    while let Some(id) = rt.try_accept() {
        ids.push(id);
    }
    let at_start = ids.len();
    let cpu = cpu_ms();
    let media_cpu = std::thread::scope(|s| {
        let sending = s.spawn(|| {
            for f in 0..m.frames() {
                let prio = if m.is_key(f) {
                    Priority::Idr
                } else {
                    Priority::Ref
                };
                rt.broadcast_frame(f as u32, prio, Arc::from(m.next(f)));
            }
            sleep_until(instant_of(m.end()));
            cpu_ms() - cpu
        });
        if !every.is_zero() {
            let mut at = instant_of(m.start);
            while !sending.is_finished() {
                sleep_until(at);
                at += every;
                let t = (wall_us() - m.start) as f64 / 1e3;
                for (v, s) in stats(&ids).iter().enumerate() {
                    let r = [
                        u64::from(s.srtt_us),
                        u64::from(s.rttvar_us),
                        u64::from(s.loss_ppm),
                        s.pkts_sent,
                        s.pkts_rexmit,
                        s.repairs_proactive_sent,
                        s.repairs_coded_arq_sent,
                        s.feedback_recv,
                    ];
                    trace += &format!("{t:.1} {v}");
                    r.iter().for_each(|x| trace += &format!(" {x}"));
                    trace += "\n";
                }
            }
        }
        sending.join().unwrap()
    });
    std::thread::sleep(TAIL);
    while let Some(id) = rt.try_accept() {
        ids.push(id);
    }
    if let Some(file) = text("trace") {
        std::fs::write(file, trace).expect("trace");
    }
    let engines: Vec<_> = (0..rt.shard_count())
        .filter_map(|i| rt.engine_stats(i))
        .collect();
    let r = rt.stats();
    println!(
        "{{\"role\":\"serve\",\"viewers_at_start\":{at_start},\"accepted\":{},\"cpu_ms\":{media_cpu:.2},\"recv_packets\":{},\"send_packets\":{},\"turns\":{},\"hellos_reanswered\":{},\"hellos_dropped\":{},\"dropped_broadcasts\":{},{}}}",
        ids.len(),
        engines.iter().map(|e| e.recv_packets).sum::<u64>(),
        engines.iter().map(|e| e.send_packets).sum::<u64>(),
        r.turns,
        engines.iter().map(|e| e.hello_reanswered).sum::<u64>(),
        engines.iter().map(|e| e.hello_dropped + e.hello_reply_dropped).sum::<u64>(),
        r.dropped_broadcasts,
        sent_json(&stats(&ids)),
    );
}

/// What became of one receiver. Times are µs on the wall clock, 0 for never.
#[derive(Default)]
struct Seen {
    id: u32,
    asked: i64,
    connected: i64,
    /// For each frame the sender's stamp and when all of it was here.
    frames: Vec<(i64, i64)>,
    /// Packets of the frame so far.
    got: Vec<u32>,
    stats: SessionStats,
}

impl Seen {
    fn new(id: usize, frames: usize) -> Self {
        Self {
            id: id as u32,
            frames: vec![(0, 0); frames],
            got: vec![0; frames],
            ..Self::default()
        }
    }
}

/// Little-endian: receivers and frames (u32); for each receiver its id and
/// the reports it sent, packets it had twice, came too late, gave up and
/// recovered by FEC (u32), when it asked and was connected (i64), and two
/// i64 for each frame.
fn write_dump(seen: &[Seen], frames: usize) {
    let Some(file) = text("dump") else { return };
    let mut out = Vec::new();
    out.extend((seen.len() as u32).to_le_bytes());
    out.extend((frames as u32).to_le_bytes());
    for s in seen {
        let c = &s.stats;
        let counts = [
            c.feedback_sent,
            c.pkts_dup,
            c.pkts_belated,
            c.pkts_dropped,
            c.pkts_fec_recovered,
        ];
        out.extend(s.id.to_le_bytes());
        counts
            .iter()
            .for_each(|&x| out.extend((x as u32).to_le_bytes()));
        out.extend(s.asked.to_le_bytes());
        out.extend(s.connected.to_le_bytes());
        for (stamp, done) in &s.frames {
            out.extend(stamp.to_le_bytes());
            out.extend(done.to_le_bytes());
        }
    }
    std::fs::File::create(file)
        .and_then(|mut f| f.write_all(&out))
        .expect("dump");
}

fn received_json(role: &str, seen: &[Seen], cpu: f64) {
    let whole = |s: &Seen| s.frames.iter().filter(|f| f.1 != 0).count();
    println!(
        "{{\"role\":\"{role}\",\"receivers\":{},\"connected\":{},\"cpu_ms\":{cpu:.2},\"frames_whole\":{},\"feedback_sent\":{},\"pkts_dup\":{}}}",
        seen.len(),
        seen.iter().filter(|s| s.connected != 0).count(),
        seen.iter().map(whole).sum::<usize>(),
        seen.iter().map(|s| s.stats.feedback_sent).sum::<u64>(),
        seen.iter().map(|s| s.stats.pkts_dup).sum::<u64>(),
    );
}

/// Processor time of this process while the media runs.
fn cpu_of_the_media(m: Media) -> f64 {
    sleep_until(instant_of(m.start));
    let before = cpu_ms();
    sleep_until(instant_of(m.end()));
    cpu_ms() - before
}

fn view() {
    let m = Media::new();
    let (viewers, joiners): (usize, usize) = (arg("viewers", 64), arg("joiners", 0));
    let threads: usize = arg("threads", 2);
    // Those who join do so one after the other, evenly over this time.
    let join_from = arg::<i64>("join_from_ms", 500) * 1_000;
    let join_until = arg::<i64>("join_until_ms", 3_000) * 1_000;
    let asks_at = |v: usize| match v.checked_sub(viewers) {
        // Before the media: enough time apart for the server's key exchanges.
        None => m.start - 2_000_000 + (v as i64 * 1_000_000) / viewers.max(1) as i64,
        Some(j) => m.start + join_from + j as i64 * (join_until - join_from) / joiners as i64,
    };
    let (mut seen, cpu) = std::thread::scope(|s| {
        let threads: Vec<_> = (0..threads)
            .map(|t| {
                let mine = (t..viewers + joiners).step_by(threads);
                let mine: Vec<_> = mine.map(|v| (v, asks_at(v))).collect();
                s.spawn(move || view_thread(m, mine))
            })
            .collect();
        let cpu = cpu_of_the_media(m);
        let seen: Vec<Seen> = threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect();
        (seen, cpu)
    });
    seen.sort_by_key(|s| s.id);
    write_dump(&seen, m.frames());
    received_json("view", &seen, cpu);
}

fn view_thread(m: Media, mine: Vec<(usize, i64)>) -> Vec<Seen> {
    let peer: SocketAddr = arg("peer", "127.0.0.1:21480".parse().unwrap());
    let base_port: u16 = arg("base_port", 0);
    let cfg = session();
    let mut poll = Poll::new().unwrap();
    let mut waiter = Waiter::new(mine.len() + 1);
    let mut seen: Vec<Seen> = mine.iter().map(|v| Seen::new(v.0, m.frames())).collect();
    let mut engines: Vec<Option<(Engine, u32)>> = mine.iter().map(|_| None).collect();
    // When each is to be served next; one that has not joined, when it does.
    let mut due: Vec<Instant> = mine.iter().map(|v| instant_of(v.1)).collect();
    let mut fired = vec![false; mine.len()];
    let end = instant_of(m.end()) + TAIL;
    while Instant::now() < end {
        let next = due.iter().min().copied().unwrap_or(end).min(end);
        let wait = next.saturating_duration_since(Instant::now());
        waiter.wait(&mut poll, Some(wait)).unwrap();
        waiter.iter().for_each(|r| fired[r.token.0] = true);
        for k in 0..mine.len() {
            let woken = std::mem::take(&mut fired[k]);
            if !woken && due[k] > Instant::now() {
                continue;
            }
            let s = &mut seen[k];
            let (engine, id) = engines[k].get_or_insert_with(|| {
                let port = if base_port == 0 {
                    0
                } else {
                    base_port + mine[k].0 as u16
                };
                let local = SocketAddr::from(([0, 0, 0, 0], port));
                let mut engine =
                    Engine::bind_with(poll.registry(), Token(k), local, &EngineConfig::default())
                        .unwrap();
                s.asked = wall_us();
                let id = engine.connect(Instant::now(), peer, cfg.clone());
                (engine, id)
            });
            if woken {
                engine.note_readable();
            }
            let _ = engine.service(Instant::now());
            if s.connected == 0 && engine.is_connected(*id) {
                s.connected = wall_us();
            }
            let done = wall_us();
            while engine.drain_ready(Instant::now(), 64, usize::MAX, |_, p, data| {
                let f = p.frame_id as usize;
                let Some(got) = s.got.get_mut(f) else { return };
                *got += 1;
                if p.frag_idx == 0 {
                    s.frames[f].0 = data.first_chunk().map_or(0, |b| i64::from_le_bytes(*b));
                }
                if *got == u32::from(p.frag_count) {
                    s.frames[f].1 = done;
                }
            }) != 0
            {}
            let now = Instant::now();
            due[k] = now
                + engine
                    .next_timeout(now)
                    .unwrap_or(Duration::from_millis(100));
        }
    }
    for (s, e) in seen.iter_mut().zip(&engines) {
        let (engine, id) = e.as_ref().expect("asked before the end");
        s.stats = engine.stats(*id).unwrap_or_default();
    }
    seen
}

fn send() {
    let m = Media::new();
    let peer: SocketAddr = arg("peer", "127.0.0.1:21480".parse().unwrap());
    let (streams, video): (usize, bool) = (arg("streams", 1), lane() != MediaLane::AudioOpus1ms);
    let senders: Vec<Sender> = (0..streams)
        .map(|_| Sender::connect(peer, client()).expect("connect"))
        .collect();
    let mut refused = 0;
    sleep_until(instant_of(m.start - 1_000));
    let cpu = cpu_ms();
    for f in 0..m.frames() {
        let frame = m.next(f);
        for s in &senders {
            let prio = match (video, m.is_key(f)) {
                (false, _) => Priority::Audio,
                (true, true) => Priority::Idr,
                (true, false) => Priority::Ref,
            };
            refused += usize::from(s.send_frame_with_id(f as u32, prio, frame.clone()).is_err());
        }
    }
    sleep_until(instant_of(m.end()));
    let cpu = cpu_ms() - cpu;
    std::thread::sleep(TAIL);
    let stats: Vec<_> = senders.iter().filter_map(Sender::stats).collect();
    println!(
        "{{\"role\":\"send\",\"streams\":{streams},\"cpu_ms\":{cpu:.2},\"frames_refused\":{refused},\"srtt_us\":{},{}}}",
        stats.iter().map(|s| s.srtt_us).max().unwrap_or(0),
        sent_json(&stats),
    );
}

fn relay() {
    let m = Media::new();
    let to: Vec<SocketAddr> = text("to")
        .expect("to=IP:PORT,...")
        .split(',')
        .map(|a| a.parse().expect("address"))
        .collect();
    let listen = arg("listen", "0.0.0.0:21481".parse().unwrap());
    let mut relay = MeshRelay::bind(listen, &to, lane(), arg("latency_ms", 80)).expect("bind");
    if let Some(mode) = feedback() {
        relay = relay.with_feedback(mode);
    }
    let (start, stop) = (instant_of(m.start), instant_of(m.end()));
    let (mut cpu, mut media_cpu, mut steps) = (None, None, 0u64);
    while Instant::now() < stop + TAIL {
        relay.step(Duration::from_millis(20)).expect("step");
        let now = Instant::now();
        steps += u64::from(now >= start && now < stop);
        if cpu.is_none() && now >= start {
            cpu = Some(cpu_ms());
        }
        if media_cpu.is_none() && now >= stop {
            media_cpu = Some(cpu_ms() - cpu.unwrap_or(0.0));
        }
    }
    let up = relay.upstream_stats().unwrap_or_default();
    let down: Vec<_> = (0..to.len())
        .filter_map(|i| relay.downstream_stats(i))
        .collect();
    println!(
        "{{\"role\":\"relay\",\"cpu_ms\":{:.2},\"steps\":{steps},\"forwarded\":{},\"up_feedback_sent\":{},\"up_pkts_dup\":{},\"up_pkts_dropped\":{},\"up_fec_recovered\":{},{}}}",
        media_cpu.unwrap_or(0.0),
        relay.forwarded_pkts(),
        up.feedback_sent,
        up.pkts_dup,
        up.pkts_dropped,
        up.pkts_fec_recovered,
        sent_json(&down),
    );
}

fn listen() {
    let m = Media::new();
    let first: SocketAddr = arg("listen", "0.0.0.0:21482".parse().unwrap());
    let (count, streams): (u16, usize) = (arg("count", 1), arg("streams", 1));
    let listeners: Vec<Listener> = (0..count)
        .map(|i| {
            let at = SocketAddr::new(first.ip(), first.port() + i);
            Listener::bind(at, client()).expect("bind")
        })
        .collect();
    let end = instant_of(m.end()) + TAIL;
    let (mut seen, cpu) = std::thread::scope(|s| {
        let mut taking = Vec::new();
        for (n, l) in listeners.iter().enumerate() {
            for k in 0..streams {
                taking.push(s.spawn(move || {
                    let mut seen = Seen::new(n * streams + k, m.frames());
                    let wait = end.saturating_duration_since(Instant::now());
                    let Some(r) = l.accept_timeout(wait).expect("accept") else {
                        return seen;
                    };
                    seen.connected = wall_us();
                    while Instant::now() < end {
                        let _ = r.recv_frame_with(Duration::from_millis(100), |o| {
                            let done = wall_us();
                            let stamp = o
                                .payload
                                .first_chunk()
                                .map_or(0, |b| i64::from_le_bytes(*b));
                            if let Some(f) = seen.frames.get_mut(o.frame_id as usize) {
                                *f = (stamp, done);
                            }
                        });
                    }
                    seen.stats = r.stats_now(Duration::from_millis(500)).unwrap_or_default();
                    seen
                }));
            }
        }
        let cpu = cpu_of_the_media(m);
        let seen: Vec<Seen> = taking.into_iter().map(|t| t.join().unwrap()).collect();
        (seen, cpu)
    });
    seen.sort_by_key(|s| s.id);
    write_dump(&seen, m.frames());
    received_json("listen", &seen, cpu);
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(),
        Some("view") => view(),
        Some("send") => send(),
        Some("relay") => relay(),
        Some("listen") => listen(),
        _ => eprintln!(
            "role_bench serve|view|send|relay|listen key=value ... (see the top of the source)"
        ),
    }
}
