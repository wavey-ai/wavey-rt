//! `Engine::turn` between two hosts, on epoll or io_uring.
//!
//! engine_io_probe's `loop` mode runs both ends in one process on 127.0.0.1.
//! This is the same loop with one end per process, so that it can cross a
//! network card. Start `rx` first, with the same figures as `tx`.
//!
//! ```text
//! engine_pair rx bind=0.0.0.0:45000 io=epoll|uring sessions=64 fps=50 frame=6000 secs=4
//! engine_pair tx peer=A.B.C.D:45000 io=epoll|uring sessions=64 fps=50 frame=6000 secs=4
//! ```
//!
//! Also: `payload=` (bytes of media in a datagram), `latency_ms=`, `ring=`
//! (slots of a session) and `gro=auto|on|off`.
//!
//! Sessions join with the real post-quantum handshake (media is sealed). Each
//! end prints one JSON line about its own thread; its CPU time and context
//! switches come from `/proc` (Linux; 0 elsewhere). Every fragment is checked
//! byte for byte. `wait_*`: how much longer than the fastest fragment of the
//! run a fragment took from send_frame to delivery; the offset between the
//! two hosts' clocks is in both and cancels.

use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, SessionConfig};
use wavey_rt_mio::{Engine, EngineConfig, EngineStats, IoBackend, UdpGro};

struct Args(Vec<(String, String)>);

impl Args {
    fn get<T: std::str::FromStr>(&self, key: &str, default: T) -> T {
        self.0.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.parse().ok()).unwrap_or(default)
    }
}

/// What the calling thread has used so far.
#[derive(Clone, Copy, Default)]
struct Usage {
    cpu_us: u64,
    /// Context switches: it slept; it was pushed aside.
    slept: u64,
    preempted: u64,
}

impl Usage {
    fn now() -> Self {
        let read = |name: &str| std::fs::read_to_string(format!("/proc/thread-self/{name}")).unwrap_or_default();
        let status = read("status");
        let count = |key: &str| {
            let line = status.lines().find_map(|l| l.strip_prefix(key));
            line.and_then(|v| v.trim().parse().ok()).unwrap_or(0)
        };
        // The first figure: nanoseconds on a CPU.
        let ns: u64 = read("schedstat").split(' ').next().and_then(|v| v.parse().ok()).unwrap_or(0);
        Self { cpu_us: ns / 1_000, slept: count("voluntary_ctxt_switches:"), preempted: count("nonvoluntary_ctxt_switches:") }
    }
}

fn wall_us() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as i64)
}

struct Mark {
    at: Instant,
    ru: Usage,
    st: EngineStats,
}

impl Mark {
    fn now(eng: &Engine) -> Self {
        Self { at: Instant::now(), ru: Usage::now(), st: eng.io_stats() }
    }

    fn json(&self, eng: &Engine, role: &str, sessions: usize, extra: &str) -> String {
        let n = Self::now(eng);
        let sys = |s: &EngineStats| s.uring_enters + s.recv_syscalls + s.send_syscalls + s.wait_syscalls;
        let (turns, calls) = (n.st.turns - self.st.turns, sys(&n.st) - sys(&self.st));
        let dgrams = (n.st.recv_packets + n.st.send_packets) - (self.st.recv_packets + self.st.send_packets);
        let cpu = n.ru.cpu_us - self.ru.cpu_us;
        format!(
            "{{\"gro_trains\":{},\"gro_segments\":{},\"recv_calls\":{},\"wait_calls\":{},\"enters\":{},\"send_calls\":{},\"role\":\"{role}\",\"io\":\"{:?}\",\"sessions\":{sessions},\"wall_ms\":{:.1},\"cpu_ms\":{:.2},\"turns\":{turns},\"syscalls\":{calls},\"dgrams\":{dgrams},\"ns_per_dgram\":{:.1},\"vcsw\":{},\"ivcsw\":{}{extra}}}",
            n.st.gro_trains - self.st.gro_trains,
            n.st.gro_segments - self.st.gro_segments,
            n.st.recv_syscalls - self.st.recv_syscalls,
            n.st.wait_syscalls - self.st.wait_syscalls,
            n.st.uring_enters - self.st.uring_enters,
            n.st.send_syscalls - self.st.send_syscalls,
            eng.io_backend(),
            n.at.duration_since(self.at).as_secs_f64() * 1e3,
            cpu as f64 / 1e3,
            cpu as f64 * 1e3 / dgrams.max(1) as f64,
            n.ru.slept - self.ru.slept,
            n.ru.preempted - self.ru.preempted,
        )
    }
}

fn pct(v: &[i64], p: f64) -> i64 {
    v.get(((v.len() as f64 * p) as usize).min(v.len().saturating_sub(1))).copied().unwrap_or(0)
}

fn main() {
    let mut it = std::env::args().skip(1);
    let role = it.next().unwrap_or_default();
    let args = Args(it.filter_map(|a| a.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))).collect());
    let (sessions, secs, fps, frame): (usize, f64, u64, usize) =
        (args.get("sessions", 64), args.get("secs", 4.0), args.get("fps", 50), args.get("frame", 6_000usize).max(16));
    let scfg = SessionConfig {
        latency_us: args.get("latency_ms", 60u64) * 1_000,
        max_payload: args.get("payload", 1316usize),
        max_bw_bps: 1_000_000_000 / 8,
        ring_slots: args.get("ring", 2_048usize),
        fec_mode: FecMode::Off,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    };
    let mut ecfg = EngineConfig::default();
    ecfg.handshakes_per_turn = u32::MAX;
    ecfg.io = if args.get("io", String::from("epoll")) == "uring" { IoBackend::Uring } else { IoBackend::Epoll };
    ecfg.gro = match args.get("gro", String::from("auto")).as_str() {
        "off" => UdpGro::Off,
        "on" => UdpGro::On,
        _ => UdpGro::Auto,
    };
    let payload = scfg.max_payload;
    let frames = (secs * fps as f64) as u32;
    let want = u64::from(frames) * sessions as u64 * frame.div_ceil(payload) as u64;
    let tick = Duration::from_nanos(1_000_000_000 / fps.max(1));

    if role == "rx" {
        let bind: SocketAddr = args.get("bind", "0.0.0.0:45000".parse().unwrap());
        let mut eng = Engine::open(bind, &ecfg).expect("engine");
        eng.set_listen_config(scfg);
        let (mut frags, mut bad) = (0u64, 0u64);
        let mut lat: Vec<i64> = Vec::with_capacity(1 << 20);
        let mut mark: Option<Mark> = None;
        let mut give_up = Instant::now() + Duration::from_secs(args.get("wait_s", 25));
        while frags < want && Instant::now() < give_up {
            let now = Instant::now();
            let _ = eng.turn(now, Some(now + Duration::from_millis(20)));
            while eng.pop_accepted().is_some() {}
            let now = Instant::now();
            loop {
                let got = wall_us();
                let n = eng.drain_ready(now, 64, usize::MAX, |_, meta, data| {
                    frags += 1;
                    if data.len() < 8 {
                        bad += 1;
                        return;
                    }
                    lat.push(got - i64::from_le_bytes(data[..8].try_into().unwrap()));
                    let key = (meta.frame_id as u8).wrapping_mul(31).wrapping_add(meta.frag_idx as u8);
                    if data[8..].iter().enumerate().any(|(i, &b)| b != key.wrapping_add(i as u8)) {
                        bad += 1;
                    }
                });
                if n == 0 {
                    break;
                }
            }
            if mark.is_none() && frags > 0 {
                mark = Some(Mark::now(&eng));
                give_up = now + Duration::from_secs_f64(secs + 3.0);
            }
        }
        lat.sort_unstable();
        let min = lat.first().copied().unwrap_or(0);
        let extra = format!(
            ",\"want\":{want},\"delivered\":{frags},\"bad\":{bad},\"wait_p50_us\":{},\"wait_p99_us\":{},\"wait_max_us\":{}",
            pct(&lat, 0.50) - min,
            pct(&lat, 0.99) - min,
            lat.last().copied().unwrap_or(0) - min,
        );
        match mark {
            Some(m) => println!("{}", m.json(&eng, "rx", sessions, &extra)),
            None => println!("{{\"role\":\"rx\",\"error\":\"nothing arrived\"}}"),
        }
        // Acknowledge the tail, so that the sender can stop.
        let bye = Instant::now() + Duration::from_millis(150);
        while Instant::now() < bye {
            let _ = eng.turn(Instant::now(), Some(bye));
        }
        return;
    }

    let peer: SocketAddr = args.get("peer", "127.0.0.1:45000".parse().unwrap());
    let mut eng = Engine::open(args.get("bind", "0.0.0.0:0".parse().unwrap()), &ecfg).expect("engine");
    let ids: Vec<u32> = (0..sessions).map(|_| eng.connect(Instant::now(), peer, scfg.clone())).collect();
    let join_end = Instant::now() + Duration::from_secs(20);
    while !ids.iter().all(|&id| eng.is_connected(id)) {
        assert!(Instant::now() < join_end, "handshakes timed out");
        let _ = eng.turn(Instant::now(), Some(Instant::now() + Duration::from_millis(2)));
    }
    let settle = Instant::now() + Duration::from_millis(200);
    while Instant::now() < settle {
        let _ = eng.turn(Instant::now(), Some(settle));
    }
    let mark = Mark::now(&eng);
    let mut buf = vec![0u8; frame];
    let mut late: Vec<i64> = Vec::with_capacity(frames as usize);
    let mut next = Instant::now();
    let mut refused = 0u64;
    for fid in 0..frames {
        for &id in &ids {
            let sent = wall_us().to_le_bytes();
            for (k, chunk) in buf.chunks_mut(payload).enumerate() {
                let key = (fid as u8).wrapping_mul(31).wrapping_add(k as u8);
                let head = chunk.len().min(8);
                chunk[..head].copy_from_slice(&sent[..head]);
                for (i, b) in chunk.iter_mut().skip(8).enumerate() {
                    *b = key.wrapping_add(i as u8);
                }
            }
            if eng.send_frame(Instant::now(), id, fid, Priority::Ref, &buf).is_none() {
                refused += 1;
            }
        }
        next += tick;
        loop {
            let _ = eng.turn(Instant::now(), Some(next));
            let now = Instant::now();
            if now >= next {
                late.push((now - next).as_micros() as i64);
                break;
            }
        }
    }
    late.sort_unstable();
    let dropped: u64 = ids.iter().map(|&id| eng.stats(id).map_or(0, |s| s.wire_dropped)).sum();
    let extra = format!(
        ",\"refused\":{refused},\"wire_dropped\":{dropped},\"tick_late_p50_us\":{},\"tick_late_p99_us\":{}",
        pct(&late, 0.50),
        pct(&late, 0.99)
    );
    println!("{}", mark.json(&eng, "tx", sessions, &extra));
    // Retransmissions of the tail.
    let bye = Instant::now() + Duration::from_millis(600);
    while Instant::now() < bye {
        let _ = eng.turn(Instant::now(), Some(bye));
    }
}
