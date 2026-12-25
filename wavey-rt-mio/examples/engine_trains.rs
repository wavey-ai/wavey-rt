//! What a datagram costs an [`Engine`] that sends, kernel included, against
//! the length of its trains and the number of its sessions.
//!
//! One engine, one thread. In every turn `GROUP` of its `SESSIONS` sessions
//! are given `TRAIN` datagrams each, then one `service` seals and sends them.
//! Nobody answers: give it a device that drops what it gets, or a machine of
//! your own.
//!
//! ```text
//! unshare -n sh -c '
//!   ip link set lo up; ip link add d0 type dummy; ip link set d0 up
//!   ip addr add 10.77.0.1/24 dev d0
//!   ip neigh add 10.77.0.2 lladdr 02:aa:00:00:00:02 dev d0 nud permanent
//!   ip route add default via 10.77.0.2
//!   SESSIONS=64 TRAIN=8 cargo run --release -p wavey-rt-mio --example engine_trains'
//!   SESSIONS=n   sessions (64)
//!   GROUP=n      of them, how many send in one turn (64)
//!   TRAIN=n      datagrams of one session in one turn (8)
//!   PAY=n        payload bytes per datagram (1,200)
//!   LAST=n       those of the last one of a turn (PAY)
//!   IO=epoll|uring   back end (else WAVEY_RT_ENGINE_IO)
//!   ENC=0        no AES-GCM (1)
//!   TURNS=n      turns measured (some 200,000 datagrams or more)
//!   TO=address   the peer (10.78.0.1:4000)
//!   HOSTS=n      so many addresses from TO upwards, the sessions in turn: only
//!                in 10.0.0.0/8, 172.16.0.0/12 and 192.168.0.0/16, because
//!                elsewhere the next ones are other people's machines (there:
//!                as many as sessions; otherwise 1)
//!   EVERY=us     real time between turns (0: at once)
//!   CPU=n        pin the thread there
//!   EVENTS=1|2|0 count over the whole run (1); for each part of a turn, which
//!                adds the cost of reading the counters to every turn (2); not
//!                at all (0)
//! ```
//!
//! It prints cycles and instructions for each datagram, in user mode (`_u`) and
//! in kernel mode (`_k`): of the turns, or of `send_unit` ("queue") and
//! `service`. Counters need Linux and the right to count the kernel (root). The
//! engine's clock is not the real one, so a run does the same work however long
//! it takes.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};
use wavey_rt_core::{FecMode, Priority, SessionConfig, SessionCrypto};
use wavey_rt_mio::{Engine, EngineConfig, IoBackend};

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Cycles in user and in kernel mode, instructions in user and in kernel mode.
type Counts = [u64; 4];

#[cfg(target_os = "linux")]
mod perf {
    use super::Counts;
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    use wavey_rt_mio::os::{libc, thread::CpuSet};

    /// (x86-64 has numbers of its own, arm64 and RISC-V share theirs.)
    const SYS_PERF_EVENT_OPEN: libc::c_long = if cfg!(target_arch = "x86_64") {
        298
    } else {
        241
    };

    /// `perf_event_attr`, version 0 (64 bytes).
    #[repr(C)]
    #[derive(Default)]
    struct Attr {
        kind: u32,
        size: u32,
        config: u64,
        sample: u64,
        sample_type: u64,
        read_format: u64,
        flags: u64,
        wakeup: u32,
        bp_type: u32,
        config1: u64,
    }

    /// The calling thread's.
    pub struct Counters(Vec<File>);

    impl Counters {
        pub fn open() -> Option<Self> {
            const NO_USER: u64 = 1 << 4;
            const NO_KERNEL: u64 = 1 << 5;
            let events = [(0, NO_KERNEL), (0, NO_USER), (1, NO_KERNEL), (1, NO_USER)];
            let mut fds: Vec<File> = Vec::new();
            for (config, flags) in events {
                let attr = Attr {
                    size: size_of::<Attr>() as u32,
                    config,
                    // PERF_FORMAT_GROUP
                    read_format: 1 << 3,
                    // and exclude_hv
                    flags: flags | 1 << 6,
                    ..Attr::default()
                };
                let group = fds.first().map_or(-1, |f| f.as_raw_fd());
                // SAFETY: `attr` is a valid attribute block of the size it
                // names; the call only reads it.
                let fd = unsafe {
                    libc::syscall(SYS_PERF_EVENT_OPEN, &raw const attr, 0, -1, group, 0usize)
                };
                if fd < 0 {
                    eprintln!("no counters: {}", std::io::Error::last_os_error());
                    return None;
                }
                // SAFETY: a new descriptor, which nothing else owns.
                fds.push(unsafe { File::from_raw_fd(fd as i32) });
            }
            Some(Self(fds))
        }

        pub fn read(&self) -> Counts {
            let mut buf = [[0u8; 8]; 5];
            let n = (&self.0[0]).read(buf.as_flattened_mut()).unwrap();
            assert_eq!(n, size_of_val(&buf), "the counters do not fit the CPU");
            std::array::from_fn(|i| u64::from_ne_bytes(buf[i + 1]))
        }
    }

    pub fn pin(cpu: usize) {
        if let Some(one) = CpuSet::one(cpu) {
            let _ = one.apply();
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod perf {
    use super::Counts;
    pub struct Counters;
    impl Counters {
        pub fn open() -> Option<Self> {
            None
        }
        pub fn read(&self) -> Counts {
            Counts::default()
        }
    }
    pub fn pin(_cpu: usize) {}
}

fn main() {
    let n: usize = env("SESSIONS", 64usize).max(1);
    let group: usize = env("GROUP", 64usize).clamp(1, n);
    let train: usize = env("TRAIN", 8usize).max(1);
    let pay: usize = env("PAY", 1_200);
    let last: usize = env("LAST", pay);
    let turns: usize = env("TURNS", (200_000 / (group * train)).max(400));
    let warm = (turns / 4).max(10 * n.div_ceil(group));
    let every = Duration::from_micros(env("EVERY", 0));
    let to: SocketAddr = env("TO", "10.78.0.1:4000".parse().unwrap());
    let IpAddr::V4(first) = to.ip() else {
        panic!("TO is an IPv4 address")
    };
    let host = |k: u32| Ipv4Addr::from(first.to_bits() + k);
    let hosts = env("HOSTS", if first.is_private() { n as u32 } else { 1 }).max(1);
    assert!(
        hosts == 1 || (0..hosts).all(|k| host(k).is_private()),
        "{hosts} addresses from {first} upwards are not all private ones"
    );
    if let Ok(cpu) = env("CPU", String::new()).parse() {
        perf::pin(cpu);
    }

    let mut cfg = EngineConfig::default();
    cfg.io = match env("IO", String::new()).as_str() {
        "epoll" => IoBackend::Epoll,
        "uring" => IoBackend::Uring,
        _ => IoBackend::Auto,
    };
    let session = SessionConfig {
        max_payload: pay.max(last),
        // The pacer holds nothing back.
        max_bw_bps: 0,
        fec_mode: FecMode::Off,
        latency_us: 20_000,
        // Nobody acknowledges, so a datagram keeps its slot for 500 ms.
        ring_slots: (8 * train).next_power_of_two(),
        ..SessionConfig::default()
    };
    let mut engine = Engine::open("0.0.0.0:0".parse().unwrap(), &cfg).unwrap();
    let ids: Vec<u32> = (0..n as u32)
        .map(|k| {
            let peer = (IpAddr::V4(host(k % hosts)), to.port());
            let mut key = [7; 32];
            key[..4].copy_from_slice(&k.to_le_bytes());
            let mut c = session.clone();
            c.peer_conn_id = 0x4000_0000 + k;
            c.crypto = (env("ENC", 1) == 1).then(|| SessionCrypto::from_keys(key, key));
            engine.add_session(peer.into(), c, None)
        })
        .collect();

    let body = vec![0x5a_u8; pay.max(last)];
    let events = env("EVENTS", 1);
    let counters = (events != 0).then(perf::Counters::open).flatten();
    let read = || counters.as_ref().map_or(Counts::default(), |c| c.read());
    let read_part = || if events == 2 { read() } else { Counts::default() };
    let since = |from: Counts, to: Counts| std::array::from_fn::<u64, 4, _>(|k| to[k] - from[k]);
    let mut parts = [Counts::default(); 2];
    // Every session has its turn once in 100 ms of the engine's clock.
    let groups = n.div_ceil(group);
    let step = Duration::from_micros(100_000 / groups as u64);
    let base = Instant::now() + Duration::from_secs(1);
    let (mut refused, mut before, mut start) = (0u64, engine.io_stats(), Instant::now());
    let mut counts = Counts::default();
    for turn in 0..warm + turns {
        if turn == warm {
            (before, start) = (engine.io_stats(), Instant::now());
            counts = read();
        }
        if !every.is_zero() {
            let at = start + every * (turn - if turn < warm { 0 } else { warm }) as u32;
            while Instant::now() < at {
                std::hint::spin_loop();
            }
        }
        let now = base + step * turn as u32;
        let c0 = read_part();
        for id in ids.iter().skip(turn % groups * group).take(group) {
            for f in 0..train {
                let len = if f + 1 == train { last } else { pay };
                let (round, of) = ((turn / groups) as u32, train as u16);
                let sent = engine.send_unit(
                    now,
                    *id,
                    round,
                    f as u16,
                    of,
                    Priority::Ref,
                    &body[..len],
                );
                refused += u64::from(sent.is_none());
            }
        }
        let c1 = read_part();
        engine.service(now).unwrap();
        let c2 = read_part();
        if turn >= warm {
            for (part, (from, to)) in parts.iter_mut().zip([(c0, c1), (c1, c2)]) {
                let more = since(from, to);
                part.iter_mut().zip(more).for_each(|(sum, x)| *sum += x);
            }
        }
    }
    let counts = since(counts, read());
    let wall = start.elapsed();
    let after = engine.io_stats();
    let sent = after.send_packets - before.send_packets;
    let per = |v: u64| v as f64 / sent.max(1) as f64;
    print!(
        "sessions={n} group={group} train={train} pay={pay} io={:?} sent={sent} refused={refused} gso_trains={} gso_segments={} ns={:.1}",
        engine.io_backend(),
        after.gso_trains - before.gso_trains,
        after.gso_segments - before.gso_segments,
        per(wall.as_nanos() as u64),
    );
    let show = |name: &str, c: Counts| {
        let [cu, ck, iu, ik] = c.map(per);
        print!(" {name}cyc_u={cu:.1} {name}cyc_k={ck:.1} {name}ins_u={iu:.1} {name}ins_k={ik:.1}");
    };
    match (&counters, events) {
        (None, _) => {}
        (_, 2) => {
            show("queue_", parts[0]);
            show("service_", parts[1]);
        }
        _ => show("", counts),
    }
    println!();
    let _ = engine.shutdown();
}
