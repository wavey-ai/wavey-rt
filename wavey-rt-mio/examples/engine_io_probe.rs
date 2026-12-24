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
use wavey_rt_mio::{poll_deadline, Engine, EngineConfig};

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
    cfg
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
    let mut poll = Poll::new().unwrap();
    let mut events = Events::with_capacity(64);
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut eng =
        Engine::bind_with(poll.registry(), Token(1), addr, &engine_cfg(args)).unwrap();
    eng.set_listen_config(session_cfg(args));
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
        let _ = poll_deadline(&mut poll, &mut events, wait);
    }
    let (t0, u0) = first.unwrap_or((Instant::now(), usage()));
    report(
        "RX",
        pkts,
        last_rx.duration_since(t0),
        u0,
        usage(),
        &format!("bytes={bytes} turns={turns} {:?}", eng.io_stats()),
    );
}

fn run_tx(args: &Args) {
    let peer: SocketAddr = args.get("peer", "127.0.0.1:39000".parse().unwrap());
    let sessions: usize = args.get("sessions", 1);
    let mbps: f64 = args.get("mbps", 40.0);
    let fps: f64 = args.get("fps", 30.0);
    let secs: f64 = args.get("secs", 5.0);
    let mut poll = Poll::new().unwrap();
    let mut events = Events::with_capacity(64);
    let mut eng = Engine::bind_with(
        poll.registry(),
        Token(1),
        "127.0.0.1:0".parse().unwrap(),
        &engine_cfg(args),
    )
    .unwrap();
    let cfg = session_cfg(args);
    let ids: Vec<u32> = (0..sessions)
        .map(|_| eng.connect(Instant::now(), peer, cfg.clone()))
        .collect();
    let hs_deadline = Instant::now() + Duration::from_secs(5);
    while !ids.iter().all(|&id| eng.is_connected(id)) {
        assert!(Instant::now() < hs_deadline, "handshake timed out");
        let _ = eng.service(Instant::now());
        let _ = poll_deadline(&mut poll, &mut events, Duration::from_millis(1));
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
        let _ = poll_deadline(&mut poll, &mut events, wait);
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
            "frames={fid} dropped={dropped} feedback_recv={fb} turns={turns} {:?}",
            eng.io_stats()
        ),
    );
}

fn main() {
    let (mode, args) = Args::parse();
    match mode.as_str() {
        "rx" => run_rx(&args),
        "tx" => run_tx(&args),
        _ => eprintln!("usage: engine_io_probe rx|tx key=value ..."),
    }
}
