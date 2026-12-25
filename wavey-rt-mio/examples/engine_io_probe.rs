//! Loopback probe for the production [`Engine`] datapath: CPU per packet,
//! context switches and (with the engine counters) syscalls per loop turn.
//!
//! Two processes so `getrusage` and `strace -c` see one side each:
//!
//! ```text
//! engine_io_probe rx port=39000 secs=6 &
//! engine_io_probe tx peer=127.0.0.1:39000 sessions=4 mbps=40 fps=30 secs=5
//! ```
//!
//! Sessions are set up with the real 1-RTT post-quantum handshake, so media is
//! AES-256-GCM sealed exactly as in production.

use mio::{Events, Poll, Token};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use wavey_rt_core::{FecMode, Priority, SessionConfig};
use wavey_rt_mio::{poll_deadline, Engine, EngineConfig, UdpGro, Waiter};

#[derive(Clone, Copy, Default)]
struct Usage {
    user_us: u64,
    sys_us: u64,
    vcsw: i64,
    ivcsw: i64,
}

#[cfg(unix)]
fn usage() -> Usage {
    // SAFETY: getrusage fills the zeroed struct we hand it.
    let ru = unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
        ru
    };
    Usage {
        user_us: ru.ru_utime.tv_sec as u64 * 1_000_000 + ru.ru_utime.tv_usec as u64,
        sys_us: ru.ru_stime.tv_sec as u64 * 1_000_000 + ru.ru_stime.tv_usec as u64,
        vcsw: ru.ru_nvcsw as i64,
        ivcsw: ru.ru_nivcsw as i64,
    }
}

#[cfg(not(unix))]
fn usage() -> Usage {
    Usage::default()
}

struct Args(Vec<(String, String)>);

impl Args {
    fn parse() -> (String, Self) {
        let mut it = std::env::args().skip(1);
        let mode = it.next().unwrap_or_default();
        let kv = it
            .filter_map(|a| {
                a.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect();
        (mode, Self(kv))
    }
    fn get<T: std::str::FromStr>(&self, key: &str, default: T) -> T {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(default)
    }
}

fn session_cfg(args: &Args) -> SessionConfig {
    SessionConfig {
        latency_us: args.get("latency_ms", 60u64) * 1_000,
        max_payload: args.get("payload", 1316usize),
        max_bw_bps: args.get("max_bw_mbps", 1_000u64) * 1_000_000 / 8,
        ring_slots: args.get("ring", 8_192usize),
        fec_mode: if args.get("fec", 0u8) != 0 {
            FecMode::Adaptive
        } else {
            FecMode::Off
        },
        ..SessionConfig::default()
    }
}

fn engine_cfg(args: &Args) -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.gso = args.get("gso", 1u8) != 0;
    // 0: off, 1: when it pays (the default), 2: always.
    cfg.gro = match args.get("gro", 1u8) {
        0 => UdpGro::Off,
        1 => UdpGro::Auto,
        _ => UdpGro::On,
    };
    cfg
}

/// `wait=waiter` (default): one-syscall wait plus readiness gating.
/// `wait=legacy`: `poll_deadline` and a receive call on every turn.
struct Wait {
    poll: Poll,
    events: Events,
    waiter: Option<Waiter>,
}

impl Wait {
    fn new(args: &Args, poll: Poll) -> Self {
        let legacy = args.get("wait", String::from("waiter")) == "legacy";
        Self {
            poll,
            events: Events::with_capacity(64),
            waiter: (!legacy).then(|| Waiter::new(64)),
        }
    }
    fn wait(&mut self, eng: &mut Engine, wait: Duration) {
        match self.waiter.as_mut() {
            Some(w) => {
                let _ = w.wait(&mut self.poll, Some(wait));
                eng.observe(w);
            }
            None => {
                let _ = poll_deadline(&mut self.poll, &mut self.events, wait);
            }
        }
    }
    fn stats(&self) -> String {
        self.waiter
            .as_ref()
            .map(|w| format!("{:?}", w.stats()))
            .unwrap_or_default()
    }
}

fn report(side: &str, pkts: u64, wall: Duration, a: Usage, b: Usage, extra: &str) {
    let user = b.user_us - a.user_us;
    let sys = b.sys_us - a.sys_us;
    println!(
        "{side} pkts={pkts} wall_ms={} user_ms={:.1} sys_ms={:.1} cpu_ns_per_pkt={:.0} sys_ns_per_pkt={:.0} vcsw={} ivcsw={} {extra}",
        wall.as_millis(),
        user as f64 / 1e3,
        sys as f64 / 1e3,
        (user + sys) as f64 * 1e3 / pkts.max(1) as f64,
        sys as f64 * 1e3 / pkts.max(1) as f64,
        b.vcsw - a.vcsw,
        b.ivcsw - a.ivcsw,
    );
}

fn run_rx(args: &Args) {
    let port: u16 = args.get("port", 39_000);
    let secs: f64 = args.get("secs", 6.0);
    let poll = Poll::new().unwrap();
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut eng =
        Engine::bind_with(poll.registry(), Token(1), addr, &engine_cfg(args)).unwrap();
    eng.set_listen_config(session_cfg(args));
    let mut io = Wait::new(args, poll);
    let end = Instant::now() + Duration::from_secs_f64(secs);
    let (mut pkts, mut bytes, mut turns) = (0u64, 0u64, 0u64);
    let mut first: Option<(Instant, Usage)> = None;
    let mut last_rx = Instant::now();
    while Instant::now() < end {
        let now = Instant::now();
        let _ = eng.service(now);
        while eng.pop_accepted().is_some() {}
        let before = pkts;
        while eng
            .recv_any_with(now, |_, _, d| {
                bytes += d.len() as u64;
            })
            .is_some()
        {
            pkts += 1;
        }
        if pkts != before {
            last_rx = now;
            if first.is_none() {
                first = Some((now, usage()));
            }
        } else if first.is_some() && now.duration_since(last_rx) > Duration::from_millis(400) {
            break;
        }
        turns += 1;
        let wait = eng
            .next_timeout(Instant::now())
            .unwrap_or(Duration::from_millis(50))
            .min(Duration::from_millis(50));
        io.wait(&mut eng, wait);
    }
    let (t0, u0) = first.unwrap_or((Instant::now(), usage()));
    report(
        "RX",
        pkts,
        last_rx.duration_since(t0),
        u0,
        usage(),
        &format!(
            "bytes={bytes} turns={turns} {:?} {}",
            eng.io_stats(),
            io.stats()
        ),
    );
}

fn run_tx(args: &Args) {
    let peer: SocketAddr = args.get("peer", "127.0.0.1:39000".parse().unwrap());
    let sessions: usize = args.get("sessions", 1);
    let mbps: f64 = args.get("mbps", 40.0);
    let fps: f64 = args.get("fps", 30.0);
    let secs: f64 = args.get("secs", 5.0);
    let poll = Poll::new().unwrap();
    let mut eng = Engine::bind_with(
        poll.registry(),
        Token(1),
        "127.0.0.1:0".parse().unwrap(),
        &engine_cfg(args),
    )
    .unwrap();
    let mut io = Wait::new(args, poll);
    let cfg = session_cfg(args);
    let ids: Vec<u32> = (0..sessions)
        .map(|_| eng.connect(Instant::now(), peer, cfg.clone()))
        .collect();
    let hs_deadline = Instant::now() + Duration::from_secs(5);
    while !ids.iter().all(|&id| eng.is_connected(id)) {
        assert!(Instant::now() < hs_deadline, "handshake timed out");
        let _ = eng.service(Instant::now());
        io.wait(&mut eng, Duration::from_millis(1));
    }
    let frame = vec![0x5Au8; ((mbps * 1e6 / 8.0 / fps) as usize).max(1)];
    let interval = Duration::from_secs_f64(1.0 / fps);
    let start = Instant::now();
    let u0 = usage();
    let end = start + Duration::from_secs_f64(secs);
    let mut next_frame = start;
    let (mut fid, mut turns) = (0u32, 0u64);
    loop {
        let now = Instant::now();
        if now >= end {
            break;
        }
        if now >= next_frame {
            let prio = if fid.is_multiple_of(60) {
                Priority::Idr
            } else {
                Priority::Ref
            };
            for &id in &ids {
                let _ = eng.send_frame(now, id, fid, prio, &frame);
            }
            fid += 1;
            next_frame += interval;
        }
        let _ = eng.service(now);
        while eng.recv_any_with(now, |_, _, _| ()).is_some() {}
        turns += 1;
        let now = Instant::now();
        let wait = eng
            .next_timeout(now)
            .unwrap_or(Duration::from_millis(50))
            .min(next_frame.saturating_duration_since(now));
        io.wait(&mut eng, wait);
    }
    let u1 = usage();
    let wall = start.elapsed();
    let (mut sent, mut dropped, mut fb) = (0u64, 0u64, 0u64);
    for &id in &ids {
        if let Some(s) = eng.stats(id) {
            sent += s.wire_sent;
            dropped += s.wire_dropped;
            fb += s.feedback_recv;
        }
    }
    report(
        "TX",
        sent,
        wall,
        u0,
        u1,
        &format!(
            "frames={fid} dropped={dropped} feedback_recv={fb} turns={turns} {:?} {}",
            eng.io_stats(),
            io.stats()
        ),
    );
}

/// Cost of one loop turn with nothing else going on: `kind=idle` (wait
/// returns with no event) or `kind=rx` (one stray datagram arrives per turn).
fn run_turns(args: &Args) {
    let n: u64 = args.get("n", 200_000);
    let kind = args.get("kind", String::from("idle"));
    let poll = Poll::new().unwrap();
    let mut eng = Engine::bind_with(
        poll.registry(),
        Token(1),
        "127.0.0.1:0".parse().unwrap(),
        &engine_cfg(args),
    )
    .unwrap();
    let mut io = Wait::new(args, poll);
    let src = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut stray = [0u8; 64];
    stray[4..8].copy_from_slice(&0x2BAD_F00Du32.to_be_bytes());
    let dst = eng.local_addr();
    // Warm up, and measure the cost of the stray send alone.
    let t = Instant::now();
    for _ in 0..n {
        if kind == "rx" {
            src.send_to(&stray, dst).unwrap();
        }
    }
    let send_ns = t.elapsed().as_nanos() as f64 / n as f64;
    for _ in 0..1_000 {
        io.wait(&mut eng, Duration::ZERO);
        let _ = eng.service(Instant::now());
    }
    let s0 = eng.io_stats();
    let now = Instant::now();
    let t = Instant::now();
    for _ in 0..n {
        if kind == "rx" {
            src.send_to(&stray, dst).unwrap();
        }
        io.wait(&mut eng, Duration::ZERO);
        let _ = eng.service(now);
    }
    let ns = t.elapsed().as_nanos() as f64 / n as f64;
    let s1 = eng.io_stats();
    println!(
        "TURN kind={kind} ns_per_turn={:.0} (stray send {send_ns:.0} ns excluded) recv_calls_per_turn={:.2} pkts={} {}",
        ns - send_ns,
        (s1.recv_syscalls - s0.recv_syscalls) as f64 / n as f64,
        s1.recv_packets - s0.recv_packets,
        io.stats()
    );
}

/// Demux cost: known and unknown connection ids, worst single `add_session`,
/// and a stray datagram through the whole receive path.
fn run_lookup(args: &Args) {
    use std::hint::black_box;
    let n: usize = args.get("sessions", 2_048);
    let poll = Poll::new().unwrap();
    let mut eng = Engine::bind_with(
        poll.registry(),
        Token(1),
        "127.0.0.1:0".parse().unwrap(),
        &engine_cfg(args),
    )
    .unwrap();
    let cfg = SessionConfig {
        ring_slots: 1_024,
        ..SessionConfig::default()
    };
    let mut ids = Vec::with_capacity(n);
    let mut worst = Duration::ZERO;
    let t_all = Instant::now();
    for k in 0..n {
        let peer: SocketAddr = format!("127.0.0.1:{}", 1_024 + (k % 60_000)).parse().unwrap();
        let mut c = cfg.clone();
        c.peer_conn_id = 1 + k as u32;
        let t = Instant::now();
        ids.push(eng.add_session(peer, c, None));
        worst = worst.max(t.elapsed());
    }
    let add_avg = t_all.elapsed() / n as u32;
    let rounds = (2_000_000 / n).max(4);
    let t = Instant::now();
    let mut acc = 0usize;
    for _ in 0..rounds {
        for &id in &ids {
            acc += eng.is_connected(black_box(id)) as usize;
        }
    }
    let hit = t.elapsed().as_nanos() as f64 / (rounds * n) as f64;
    let m = 20_000usize;
    let mut x = 0x9E37_79B9u32;
    let t = Instant::now();
    for _ in 0..m {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        acc += eng.is_connected(black_box(x | 0x4000_0000)) as usize;
    }
    let miss = t.elapsed().as_nanos() as f64 / m as f64;
    println!(
        "LOOKUP sessions={n} add_avg={add_avg:?} add_worst={worst:?} hit_ns={hit:.1} miss_ns={miss:.0} (acc={acc})"
    );

    // A retransmitted ClientHello for an accepted session: capture a real
    // hello, let the listener accept it once, then replay it.
    eng.set_listen_config(SessionConfig::default());
    let fake = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let cpoll = Poll::new().unwrap();
    let mut client = Engine::bind(
        cpoll.registry(),
        Token(2),
        "127.0.0.1:0".parse().unwrap(),
        false,
    )
    .unwrap();
    client.connect(Instant::now(), fake.local_addr().unwrap(), SessionConfig::default());
    let mut hello = [0u8; 2048];
    let len = fake.recv(&mut hello).unwrap();
    let dst = eng.local_addr();
    fake.set_nonblocking(true).unwrap();
    let m = 2_000u32;
    let mut spent = Duration::ZERO;
    for _ in 0..m {
        fake.send_to(&hello[..len], dst).unwrap();
        let t = Instant::now();
        let _ = eng.service(Instant::now());
        spent += t.elapsed();
        while fake.recv(&mut [0u8; 2048]).is_ok() {}
    }
    let mut accepted = 0;
    while eng.pop_accepted().is_some() {
        accepted += 1;
    }
    println!(
        "HELLO-RETRANSMIT sessions={n} service_ns={:.0} accepted={accepted}",
        spent.as_nanos() as f64 / f64::from(m)
    );
}

/// Join storm: `hellos` callers connect at once to a listener that also
/// carries one established media session. Reports how long single
/// `service()` passes of the listener took (the stall every established
/// session sees) and the worst gap between two media deliveries.
fn run_storm(args: &Args) {
    let hellos: usize = args.get("hellos", 2_000);
    let lpoll = Poll::new().unwrap();
    let mut lst = Engine::bind_with(
        lpoll.registry(),
        Token(1),
        "127.0.0.1:0".parse().unwrap(),
        &engine_cfg(args),
    )
    .unwrap();
    let cfg = SessionConfig {
        ring_slots: 1_024,
        delivery_mode: wavey_rt_core::DeliveryMode::Immediate,
        ..session_cfg(args)
    };
    lst.set_listen_config(cfg.clone());
    storm_setup(args, &mut lst, &lpoll);
    let cpoll = Poll::new().unwrap();
    let mut media = Engine::bind(
        cpoll.registry(),
        Token(2),
        "127.0.0.1:0".parse().unwrap(),
        false,
    )
    .unwrap();
    // The established session.
    let mid = media.connect(Instant::now(), lst.local_addr(), cfg.clone());
    while !media.is_connected(mid) {
        let now = Instant::now();
        let _ = media.service(now);
        let _ = lst.service(now);
        std::thread::sleep(Duration::from_micros(200));
    }
    while lst.pop_accepted().is_some() {}
    // The callers run on their own thread, as remote clients would: their
    // key generation and decapsulation must not show up in the listener's
    // timings.
    let connected = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
    let caller_thread = {
        let (connected, ready, cfg) = (connected.clone(), ready.clone(), cfg.clone());
        let dst = lst.local_addr();
        std::thread::spawn(move || {
            let poll = Poll::new().unwrap();
            let mut callers = Engine::bind(
                poll.registry(),
                Token(3),
                "127.0.0.1:0".parse().unwrap(),
                false,
            )
            .unwrap();
            let mut io = Wait::new(&Args(Vec::new()), poll);
            let keys: Vec<SessionConfig> = (0..hellos).map(|_| cfg.clone()).collect();
            ready.wait();
            let ids: Vec<u32> = keys
                .into_iter()
                .map(|c| callers.connect(Instant::now(), dst, c))
                .collect();
            let end = Instant::now() + Duration::from_secs(30);
            loop {
                let _ = callers.service(Instant::now());
                let n = ids.iter().filter(|&&id| callers.is_connected(id)).count();
                connected.store(n, std::sync::atomic::Ordering::Relaxed);
                if n == hellos || Instant::now() > end {
                    break;
                }
                io.wait(&mut callers, Duration::from_millis(1));
            }
        })
    };
    ready.wait();
    let unit = [0x33u8; 1_000];
    let mut passes: Vec<u64> = Vec::new();
    let (mut fid, mut delivered) = (0u32, 0u64);
    let mut last_delivery = Instant::now();
    let mut worst_gap = Duration::ZERO;
    let start = Instant::now();
    let mut lio = Wait::new(args, lpoll);
    let load = |c: &std::sync::atomic::AtomicUsize| c.load(std::sync::atomic::Ordering::Relaxed);
    while load(&connected) < hellos && start.elapsed() < Duration::from_secs(30) {
        let now = Instant::now();
        let _ = media.send_unit(now, mid, fid, 0, 1, Priority::Ref, &unit);
        fid += 1;
        let _ = media.service(now);
        let t = Instant::now();
        let _ = lst.service(t);
        passes.push(t.elapsed().as_nanos() as u64);
        let now = Instant::now();
        let before = delivered;
        while lst.recv_any_with(now, |_, _, _| ()).is_some() {
            delivered += 1;
        }
        if delivered != before {
            worst_gap = worst_gap.max(now.duration_since(last_delivery));
            last_delivery = now;
        }
        while lst.pop_accepted().is_some() {}
        // One media unit every 200 us, or sooner when the listener has work.
        let wait = lst
            .next_timeout(Instant::now())
            .unwrap_or(Duration::from_micros(200))
            .min(Duration::from_micros(200));
        lio.wait(&mut lst, wait);
    }
    let total = start.elapsed();
    let connected = load(&connected);
    let _ = caller_thread.join();
    passes.sort_unstable();
    let pct = |p: f64| passes[((passes.len() - 1) as f64 * p) as usize] as f64 / 1e3;
    println!(
        "STORM hellos={hellos} connected={connected} total_ms={} passes={} pass_us p50={:.1} p99={:.1} max={:.1} media_delivered={delivered} worst_media_gap_us={}",
        total.as_millis(),
        passes.len(),
        pct(0.50),
        pct(0.99),
        pct(1.0),
        worst_gap.as_micros(),
    );
}

/// `budget=0` lifts the per-turn handshake budget (the behaviour before
/// it existed); `worker=N` runs the key exchange on N worker threads.
fn storm_setup(args: &Args, lst: &mut Engine, poll: &Poll) {
    if args.get("budget", 1u8) == 0 {
        lst.set_handshake_budget(u32::MAX, u32::MAX);
    }
    let threads: usize = args.get("worker", 0);
    if threads != 0 {
        let waker = std::sync::Arc::new(mio::Waker::new(poll.registry(), Token(9)).unwrap());
        let worker = wavey_rt_mio::HandshakeWorker::spawn(threads, 1_024).unwrap();
        lst.set_handshake_worker(&worker, waker);
    }
}

/// Cost of handing received media to the application: `recv_any_with` (one
/// packet per call) against `drain_ready` (runs per session), alternating
/// frame by frame in one process so both see the same conditions.
fn run_deliver(args: &Args) {
    let sessions: usize = args.get("sessions", 16);
    let frames: u32 = args.get("frames", 400);
    let frame_len: usize = args.get("frame", 26_000);
    let per_session: usize = args.get("per_session", 64);
    let poll = Poll::new().unwrap();
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut rx = Engine::bind_with(poll.registry(), Token(1), any, &engine_cfg(args)).unwrap();
    let mut tx = Engine::bind_with(poll.registry(), Token(2), any, &engine_cfg(args)).unwrap();
    let mut cfg = session_cfg(args);
    cfg.delivery_mode = wavey_rt_core::DeliveryMode::Immediate;
    rx.set_listen_config(cfg.clone());
    let ids: Vec<u32> = (0..sessions)
        .map(|_| tx.connect(Instant::now(), rx.local_addr(), cfg.clone()))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ids.iter().all(|&id| tx.is_connected(id)) {
        assert!(Instant::now() < deadline, "handshake timed out");
        let _ = tx.service(Instant::now());
        let _ = rx.service(Instant::now());
        std::thread::sleep(Duration::from_micros(200));
    }
    let frame = vec![0x5Au8; frame_len];
    // [recv_any_with, drain_ready]
    let (mut ns, mut pkts) = ([0u128; 2], [0u64; 2]);
    for fid in 0..frames {
        let now = Instant::now();
        for &id in &ids {
            let _ = tx.send_frame(now, id, fid, Priority::Ref, &frame);
        }
        // Let the whole burst arrive before anything is delivered.
        let settle = Instant::now() + Duration::from_millis(3);
        while Instant::now() < settle {
            let _ = tx.service(Instant::now());
            let _ = rx.service(Instant::now());
        }
        let api = (fid % 2) as usize;
        let now = Instant::now();
        let mut n = 0u64;
        let t = Instant::now();
        if api == 0 {
            while rx
                .recv_any_with(now, |_, m, p| std::hint::black_box((m.seq, p.len())))
                .is_some()
            {
                n += 1;
            }
        } else {
            loop {
                let k = rx.drain_ready(now, per_session, usize::MAX, |_, m, p| {
                    std::hint::black_box((m.seq, p.len()));
                });
                if k == 0 {
                    break;
                }
                n += k as u64;
            }
        }
        ns[api] += t.elapsed().as_nanos();
        pkts[api] += n;
    }
    println!(
        "DELIVER sessions={sessions} recv_any_with: {:.1} ns/pkt ({} pkts)  drain_ready: {:.1} ns/pkt ({} pkts)",
        ns[0] as f64 / pkts[0].max(1) as f64,
        pkts[0],
        ns[1] as f64 / pkts[1].max(1) as f64,
        pkts[1]
    );
}

/// Cost of one `service` pass per active session with `sessions` live
/// sessions in the engine: each round, 128 of them receive one small
/// datagram, which marks them due at once. Unencrypted pre-established
/// pairs, so the receive, the timer index and the session turn are what is
/// timed (the sender's side is not).
fn run_timers(args: &Args) {
    let n: usize = args.get("sessions", 2_048);
    let rounds: usize = args.get("rounds", 40);
    let poll = Poll::new().unwrap();
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut rx = Engine::bind_with(poll.registry(), Token(1), any, &engine_cfg(args)).unwrap();
    let mut tx = Engine::bind_with(poll.registry(), Token(2), any, &engine_cfg(args)).unwrap();
    let cfg = SessionConfig {
        ring_slots: 256,
        delivery_mode: wavey_rt_core::DeliveryMode::Immediate,
        fec_mode: FecMode::Off,
        ..SessionConfig::default()
    };
    let mut worst_add = Duration::ZERO;
    let pairs: Vec<(u32, u32)> = (0..n)
        .map(|k| {
            let tx_id = 0x4000_0000 + k as u32;
            let mut c = cfg.clone();
            c.peer_conn_id = tx_id;
            let t = Instant::now();
            let rx_id = rx.add_session(tx.local_addr(), c, None);
            worst_add = worst_add.max(t.elapsed());
            let mut c = cfg.clone();
            c.peer_conn_id = rx_id;
            (tx.add_session(rx.local_addr(), c, Some(tx_id)), rx_id)
        })
        .collect();
    let unit = [0x42u8; 100];
    let (mut ns, mut got, mut passes) = (0u128, 0u64, 0u64);
    for round in 0..rounds {
        for chunk in pairs.chunks(128) {
            let now = Instant::now();
            for &(tx_id, _) in chunk {
                let _ = tx.send_unit(now, tx_id, round as u32, 0, 1, Priority::Ref, &unit);
            }
            let _ = tx.service(Instant::now());
            let want = got + chunk.len() as u64;
            let give_up = Instant::now() + Duration::from_millis(20);
            while got < want && Instant::now() < give_up {
                let now = Instant::now();
                let t = Instant::now();
                let _ = rx.service(now);
                ns += t.elapsed().as_nanos();
                passes += 1;
                got += rx.drain_ready(now, 64, usize::MAX, |_, _, _| ()) as u64;
                let _ = tx.service(Instant::now());
            }
        }
    }
    println!(
        "TIMERS sessions={n} ns_per_session_pass={:.0} delivered={got} of {} passes={passes} worst_add_us={}",
        ns as f64 / got.max(1) as f64,
        n * rounds,
        worst_add.as_micros()
    );
}

/// CPU time the calling thread has used, in microseconds.
#[cfg(unix)]
fn thread_cpu_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes the timespec it is given.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1_000
}

#[cfg(not(unix))]
fn thread_cpu_us() -> u64 {
    0
}

/// Receiver side on one port with `shards=N` engines, one thread each
/// (`steer=kernel|forward`). Drive it with the `tx` mode.
fn run_shards(args: &Args) {
    let port: u16 = args.get("port", 39000);
    let count: usize = args.get("shards", 2);
    let secs: f64 = args.get("secs", 6.0);
    let mut cfg = engine_cfg(args);
    cfg.shard_kernel_steering = args.get("steer", "kernel".to_string()) != "forward";
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let group = wavey_rt_mio::ShardGroup::bind(addr, count, &cfg).unwrap();
    let scfg = session_cfg(args);
    let end = Instant::now() + Duration::from_secs_f64(secs);
    let threads: Vec<_> = (0..count)
        .map(|index| {
            let (group, scfg) = (group.clone(), scfg.clone());
            std::thread::spawn(move || {
                let mut poll = Poll::new().unwrap();
                let waker =
                    std::sync::Arc::new(mio::Waker::new(poll.registry(), Token(2)).unwrap());
                let mut eng = group.engine(index, poll.registry(), Token(1), waker).unwrap();
                eng.set_listen_config(scfg);
                let mut waiter = Waiter::new(64);
                let (mut delivered, mut sessions) = (0u64, 0u64);
                loop {
                    let now = Instant::now();
                    if now >= end {
                        break;
                    }
                    let _ = eng.service(now);
                    while eng.pop_accepted().is_some() {
                        sessions += 1;
                    }
                    while eng.recv_any_with(now, |_, _, _| ()).is_some() {
                        delivered += 1;
                    }
                    let wait = eng
                        .next_timeout(Instant::now())
                        .unwrap_or(Duration::from_millis(50))
                        .min(end.saturating_duration_since(Instant::now()));
                    waiter.wait(&mut poll, Some(wait)).unwrap();
                    eng.observe(&waiter);
                }
                (sessions, delivered, thread_cpu_us(), eng.io_stats())
            })
        })
        .collect();
    let (mut pkts, mut cpu, mut fwd, mut dropped) = (0u64, 0u64, 0u64, 0u64);
    let mut per = String::new();
    for (i, t) in threads.into_iter().enumerate() {
        let (sessions, delivered, cpu_us, st) = t.join().unwrap();
        pkts += st.recv_packets;
        cpu += cpu_us;
        fwd += st.shard_forwarded;
        dropped += st.shard_dropped;
        per += &format!(
            " [{i}: sessions={sessions} read={} delivered={delivered} cpu_ms={} fwd={} got={}]",
            st.recv_packets,
            cpu_us / 1000,
            st.shard_forwarded,
            st.shard_received
        );
    }
    println!(
        "SHARDS n={count} kernel={} read={pkts} cpu_ns_per_pkt={:.0} forwarded={fwd} dropped={dropped}{per}",
        group.kernel_steering(),
        cpu as f64 * 1000.0 / pkts.max(1) as f64,
    );
}

fn main() {
    let (mode, args) = Args::parse();
    match mode.as_str() {
        "rx" => run_rx(&args),
        "tx" => run_tx(&args),
        "turns" => run_turns(&args),
        "lookup" => run_lookup(&args),
        "storm" => run_storm(&args),
        "shards" => run_shards(&args),
        "deliver" => run_deliver(&args),
        "timers" => run_timers(&args),
        _ => eprintln!("usage: engine_io_probe rx|tx|turns key=value ..."),
    }
}
