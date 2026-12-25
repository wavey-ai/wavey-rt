//! What a datagram costs an [`Engine`] against the number of its sessions.
//!
//! Two engines in one process, each on its own thread and CPU, joined by the
//! loopback interface: `SESSIONS` sessions send from one to the other. They
//! take turns, so the kernel hands over whole bursts, and they run on a clock
//! of their own, so a run does the same work however long it takes. One of
//! the two threads is measured: its user-mode instructions, cycles, and the
//! loads that had to wait for the L2, the L3 or memory, for each part of its
//! loop. The sessions are visited in a fixed random order.
//!
//! ```text
//! SESSIONS=2048 cargo run --release -p wavey-rt-mio --example engine_scale
//!   SIDE=rx|tx   measure the receiving engine or the sending one (rx)
//!   SESSIONS=n   sessions (512)
//!   ACTIVE=n     how many of them have media, the others are silent (all)
//!   PAY=n        payload bytes per datagram (100)
//!   RUN=n        datagrams of one session in a row, one frame (1)
//!   GROUP=n      sessions that send before the receiver gets its turn (64)
//!   IV=us        time between frames of one session (5,000)
//!   LAT=ms       latency (120)              RING=n   ring slots (1,024)
//!   MODE=t|i     Tsbpd or Immediate delivery (t)
//!   ENC=1        AES-GCM
//!   GRO=0|1|2    receive trains: never, when it pays, always (1)
//!   IO=epoll|uring   back end of both engines (else WAVEY_RT_ENGINE_IO)
//!   WARM=n MEAS=n    frames per session before and while measuring (200, 200)
//!   SHARED=1     the frames of a round are one shared buffer, as in a relay
//!   BY=run|one   the receiver takes media with `drain_ready` or, packet by
//!                packet, with `recv_any_with` (run)
//!   MOST=n       packets that one call of `drain_ready` may return (no limit)
//!   LAG=us       it does so this much later than its `service` (0)
//!   ANSWER=1     after each such call it sends a datagram of `PAY` bytes on
//!                the session of every packet it got (GROUP=n for sessions
//!                that are all due at once)
//!   CPUS=a,b     CPUs of the measured thread and the other one
//!   EVENTS=l|p|k|0   count, next to cycles and instructions, loads that the
//!                L2, the L3 and memory answered (l); page table walks and
//!                what prefetch instructions brought from the L3 and from
//!                memory (p); l in kernel mode (k); nothing (0)
//! ```
//!
//! Counters need Linux and an AMD Zen 3 or later (`perf_event_paranoid` of 2
//! or less); elsewhere, and where the kernel refuses them, only the check
//! line is printed. That line (`check=`) depends on what was delivered, in
//! which order: two builds that behave alike print the same one. `turns=`
//! depends on what was delivered in which turn of the receiver, but not on the
//! order of the sessions within a turn.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use wavey_rt_core::{
    DeliveredPacket, DeliveryMode, FecMode, Priority, SessionConfig, SessionCrypto, SharedPayload,
};
use wavey_rt_mio::{Engine, EngineConfig, IoBackend, UdpGro};

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// (Five: with six, one of them stayed at zero on virtual machines.)
const COUNTERS: usize = 5;
type Counts = [u64; COUNTERS];

/// Hardware counters of the calling thread.
#[cfg(target_os = "linux")]
mod perf {
    use super::{Counts, COUNTERS};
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

    pub struct Counters(Vec<File>);

    impl Counters {
        /// Cycles, instructions, and what `EVENTS` names: loads that missed
        /// the L1 and were answered by the L2, by the L3 (or another core)
        /// and by memory; or address translations that missed both TLB
        /// levels, and lines that prefetch instructions brought from the L3
        /// and from memory.
        pub fn open(set: &str) -> Option<Self> {
            let kernel = set == "k";
            let raw = |event: u64, umask: u64| (4u32, umask << 8 | event);
            let more = match set {
                "p" => [raw(0x45, 0xf0), raw(0x59, 0x16), raw(0x59, 0x48)],
                _ => [raw(0x43, 0x01), raw(0x43, 0x16), raw(0x43, 0x48)],
            };
            let events = [(0u32, 0u64), (0, 1), more[0], more[1], more[2]];
            let mut fds: Vec<File> = Vec::new();
            for (kind, config) in events {
                let attr = Attr {
                    kind,
                    size: size_of::<Attr>() as u32,
                    config,
                    // PERF_FORMAT_GROUP
                    read_format: 1 << 3,
                    // exclude_user or exclude_kernel; exclude_hv
                    flags: if kernel { 1 << 4 } else { 1 << 5 } | 1 << 6,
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
            let mut buf = [[0u8; 8]; COUNTERS + 1];
            let n = (&self.0[0]).read(buf.as_flattened_mut()).unwrap();
            assert_eq!(n, size_of_val(&buf), "the counters do not fit the CPU");
            std::array::from_fn(|i| u64::from_ne_bytes(buf[i + 1]))
        }
    }

    pub fn pin(cpu: Option<usize>, nth: usize) {
        let Ok(allowed) = CpuSet::of(0) else { return };
        let cpu = cpu.or_else(|| allowed.iter().nth(nth));
        if let Some(one) = cpu.and_then(CpuSet::one) {
            let _ = one.apply();
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod perf {
    use super::Counts;
    pub struct Counters;
    impl Counters {
        pub fn open(_set: &str) -> Option<Self> {
            None
        }
        pub fn read(&self) -> Counts {
            Counts::default()
        }
    }
    pub fn pin(_cpu: Option<usize>, _nth: usize) {}
}

/// Adds up what each part of the measured thread's loop cost.
struct Meter {
    counters: Option<perf::Counters>,
    names: [&'static str; 3],
    last: Counts,
    parts: [Counts; 3],
    on: bool,
}

impl Meter {
    fn new(measured: bool) -> Self {
        let set = env("EVENTS", String::from("l"));
        Self {
            counters: (measured && set != "0")
                .then(|| perf::Counters::open(&set))
                .flatten(),
            names: match set.as_str() {
                "p" => ["walks", "pfL3", "pfDRAM"],
                _ => ["L2", "L3", "DRAM"],
            },
            last: Counts::default(),
            parts: [Counts::default(); 3],
            on: false,
        }
    }
    fn start(&mut self) {
        if let (true, Some(c)) = (self.on, &self.counters) {
            self.last = c.read();
        }
    }
    fn part(&mut self, i: usize) {
        if let (true, Some(c)) = (self.on, &self.counters) {
            let now = c.read();
            for k in 0..COUNTERS {
                self.parts[i][k] += now[k] - self.last[k];
            }
            self.last = now;
        }
    }
    fn print(&self, name: &str, i: usize, per: f64) {
        if self.counters.is_some() {
            let p = self.parts[i].map(|v| v as f64 / per);
            let [a, b, c] = self.names;
            println!(
                "  {name:8} cycles={:.0} instr={:.1} {a}={:.2} {b}={:.2} {c}={:.3}",
                p[0], p[1], p[2], p[3], p[4]
            );
        }
    }
}

/// Whose turn it is (even, the sender's), and how many datagrams the sender
/// has sent. On cache lines of its own: the two threads share nothing else.
#[repr(align(128))]
struct Baton {
    turn: AtomicU64,
    sent: AtomicU64,
    _own_lines: [u64; 14],
}
impl Baton {
    fn wait(&self, turn: u64) {
        let mut spins = 0u32;
        while self.turn.load(Ordering::Acquire) != turn {
            spins = spins.wrapping_add(1);
            if spins % 4096 == 0 {
                std::thread::yield_now();
            }
            std::hint::spin_loop();
        }
    }
    fn pass(&self, turn: u64) {
        self.turn.store(turn + 1, Ordering::Release);
    }
}

#[derive(Clone)]
struct Plan {
    order: Arc<Vec<u32>>,
    group: usize,
    run: u16,
    pay: usize,
    warm: usize,
    rounds: usize,
    /// Virtual time between two groups.
    step_ns: u64,
    base: Instant,
    shared: bool,
}

impl Plan {
    fn at(&self, step: usize, later_us: u64) -> Instant {
        self.base + Duration::from_nanos(step as u64 * self.step_ns + later_us * 1_000)
    }
}

/// One of the two engines, before it exists. Each is built by its own
/// thread, as in a program with one engine a thread, so that the two share no
/// cache lines.
struct Side {
    cfg: EngineConfig,
    session: SessionConfig,
    n: usize,
    enc: bool,
    measured: bool,
    to: mpsc::Sender<(SocketAddr, Vec<u32>)>,
    from: mpsc::Receiver<(SocketAddr, Vec<u32>)>,
}

impl Side {
    /// The engine with its sessions, and their ids. The engine that is
    /// measured picks its own ids and finds them in its slot table, as in
    /// production. The other one is told ids that are known beforehand.
    fn open(self) -> (Engine, Vec<u32>) {
        let known: Vec<u32> = (0..self.n as u32).map(|k| 0x4000_0000 + k).collect();
        let mut engine = Engine::open("127.0.0.1:0".parse().unwrap(), &self.cfg).unwrap();
        let at = engine.local_addr();
        self.to.send((at, Vec::new())).unwrap();
        let (peer, _) = self.from.recv().unwrap();
        let theirs = if self.measured {
            known.clone()
        } else {
            self.from.recv().unwrap().1
        };
        let ids: Vec<u32> = (0..self.n)
            .map(|k| {
                let key = |side: u8| {
                    let mut key = [side; 32];
                    key[..4].copy_from_slice(&(k as u32).to_le_bytes());
                    key
                };
                let (tx, rx) = if self.measured {
                    (0x11, 0x22)
                } else {
                    (0x22, 0x11)
                };
                let mut c = self.session.clone();
                c.peer_conn_id = theirs[k];
                c.crypto = self.enc.then(|| SessionCrypto::from_keys(key(tx), key(rx)));
                engine.add_session(peer, c, (!self.measured).then_some(known[k]))
            })
            .collect();
        if self.measured {
            self.to.send((at, ids.clone())).unwrap();
        }
        (engine, ids)
    }
}

fn main() {
    let n: usize = env("SESSIONS", 512);
    let run: u16 = env("RUN", 1);
    let group: usize = env("GROUP", 64usize).clamp(1, n.max(1));
    let enc = env("ENC", 0) == 1;
    let rx_side = env("SIDE", String::from("rx")) != "tx";
    let (warm, meas): (usize, usize) = (env("WARM", 200), env("MEAS", 200));
    let cpus: Vec<usize> = env("CPUS", String::new())
        .split(',')
        .filter_map(|c| c.parse().ok())
        .collect();
    let mut cfg = EngineConfig::default();
    cfg.io = match env("IO", String::new()).as_str() {
        "epoll" => IoBackend::Epoll,
        "uring" => IoBackend::Uring,
        _ => IoBackend::Auto,
    };
    cfg.gro = match env("GRO", 1) {
        0 => UdpGro::Off,
        1 => UdpGro::Auto,
        _ => UdpGro::On,
    };
    let session = SessionConfig {
        latency_us: env("LAT", 120u64) * 1_000,
        ring_slots: env("RING", 1_024),
        delivery_mode: if env("MODE", String::from("t")) == "i" {
            DeliveryMode::Immediate
        } else {
            DeliveryMode::Tsbpd
        },
        fec_mode: FecMode::Off,
        ..SessionConfig::default()
    };

    let mut rng = 0x5EED_u64;
    let mut below = |n: u64| {
        rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    };
    let mut order: Vec<u32> = (0..n as u32).collect();
    for i in (1..n).rev() {
        order.swap(i, below(i as u64 + 1) as usize);
    }

    let active = env("ACTIVE", n).clamp(1, n);
    order.truncate(active);
    let group = group.min(active);
    let groups = active.div_ceil(group);
    let plan = Plan {
        order: Arc::new(order),
        group,
        run,
        pay: env("PAY", 100),
        warm,
        rounds: warm + meas,
        step_ns: env("IV", 5_000u64) * 1_000 / groups as u64,
        // Ahead of both engines' epochs, so that no time is before them.
        base: Instant::now() + Duration::from_secs(1),
        shared: env("SHARED", 0) == 1,
    };
    let baton = Arc::new(Baton {
        turn: AtomicU64::new(0),
        sent: AtomicU64::new(0),
        _own_lines: [0; 14],
    });
    let out = Arc::new(Mutex::new(String::new()));

    let ((to_b, from_a), (to_a, from_b)) = (mpsc::channel(), mpsc::channel());
    let side = |measured, to, from| Side {
        cfg: cfg.clone(),
        session: session.clone(),
        n,
        enc,
        measured,
        to,
        from,
    };
    let (side_a, side_b) = (side(!rx_side, to_b, from_b), side(rx_side, to_a, from_a));

    let sender = {
        let (plan, baton) = (plan.clone(), baton.clone());
        let cpu = cpus.get(usize::from(rx_side)).copied();
        std::thread::Builder::new()
            .name("send".into())
            .spawn(move || {
                perf::pin(cpu, usize::from(rx_side));
                let (mut a, ids) = side_a.open();
                let mut meter = Meter::new(!rx_side);
                let answers = env("ANSWER", 0) == 1;
                let body: Vec<u8> = (0..plan.pay).map(|i| (i * 37 % 251) as u8).collect();
                let (mut step, mut refused) = (0usize, 0u64);
                for round in 0..plan.rounds {
                    meter.on = round >= plan.warm;
                    let shared = SharedPayload::from(body.clone());
                    for g in plan.order.chunks(plan.group) {
                        baton.wait(2 * step as u64);
                        let now = plan.at(step, 0);
                        meter.start();
                        for &s in g {
                            let id = ids[s as usize];
                            for f in 0..plan.run {
                                let r = round as u32;
                                let ok = if plan.shared {
                                    a.send_unit_shared(
                                        now,
                                        id,
                                        r,
                                        f,
                                        plan.run,
                                        Priority::Ref,
                                        &shared,
                                        0..plan.pay,
                                    )
                                } else {
                                    a.send_unit(now, id, r, f, plan.run, Priority::Ref, &body)
                                };
                                refused += u64::from(ok.is_none());
                            }
                        }
                        meter.part(0);
                        a.service(now).unwrap();
                        meter.part(1);
                        while answers && a.drain_ready(now, 64, usize::MAX, |_, _, _| ()) != 0 {}
                        baton
                            .sent
                            .store(a.io_stats().send_packets, Ordering::Relaxed);
                        baton.pass(2 * step as u64);
                        step += 1;
                    }
                }
                let _ = a.shutdown();
                if !rx_side {
                    let per = (meas * plan.order.len() * plan.run as usize) as f64;
                    meter.print("queue", 0, per);
                    meter.print("service", 1, per);
                }
                (refused, a.io_stats())
            })
            .unwrap()
    };
    let receiver = {
        let (plan, out) = (plan.clone(), out.clone());
        let cpu = cpus.get(usize::from(!rx_side)).copied();
        std::thread::Builder::new()
            .name("recv".into())
            .spawn(move || {
                perf::pin(cpu, usize::from(!rx_side));
                let (mut b, ids) = side_b.open();
                let mut meter = Meter::new(rx_side);
                // Which session an id belongs to does not depend on the run.
                let index: std::collections::HashMap<u32, u32> =
                    ids.iter().enumerate().map(|(i, &id)| (id, i as u32)).collect();
                let mut log: Vec<(u32, u32, u16)> = Vec::with_capacity(4096);
                let (mut step, mut delivered, mut check) = (0usize, 0u64, 0u64);
                let (mut late, mut lost, mut counted) = (0u64, 0u64, 0u64);
                let mut turns = 0u64;
                let mix = |x: u64| {
                    let x = (x ^ x >> 32).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    x ^ x >> 29
                };
                let (one, lag) = (env("BY", String::new()) == "one", env("LAG", 0u64));
                let (answer, most) = (env("ANSWER", 0) == 1, env("MOST", usize::MAX));
                let body = vec![7u8; plan.pay];
                for round in 0..plan.rounds {
                    meter.on = round >= plan.warm;
                    for _ in plan.order.chunks(plan.group) {
                        baton.wait(2 * step as u64 + 1);
                        let now = plan.at(step, 20);
                        let want = baton.sent.load(Ordering::Relaxed) - lost;
                        meter.start();
                        b.service(now).unwrap();
                        let mut tries = 0;
                        while b.io_stats().recv_packets < want && tries < 100 {
                            // The rest is still on its way through the kernel,
                            // or did not fit the socket's buffer.
                            tries += 1;
                            std::thread::yield_now();
                            b.service(now).unwrap();
                        }
                        late += u64::from(tries != 0);
                        lost += want.saturating_sub(b.io_stats().recv_packets);
                        meter.part(0);
                        let now = now + Duration::from_micros(lag);
                        loop {
                            let from = log.len();
                            let mut take = |id, m: DeliveredPacket, d: &[u8]| {
                                // First and last byte: a consumer that reads it.
                                let sum = u16::from(d[0]) + u16::from(d[d.len() - 1]);
                                log.push((id, m.seq, sum));
                            };
                            let more = if one {
                                b.recv_any_with(now, &mut take).is_some()
                            } else {
                                b.drain_ready(now, 64, most, &mut take) != 0
                            };
                            if !more {
                                break;
                            }
                            for &(id, seq, _) in log[from..].iter().filter(|_| answer) {
                                b.send_unit(now, id, seq, 0, 1, Priority::Ref, &body);
                            }
                        }
                        let n = log.len() as u64;
                        meter.part(1);
                        delivered += n;
                        if meter.on {
                            counted += n;
                        }
                        let mut turn = 0u64;
                        for (id, seq, sum) in log.drain(..) {
                            let x = u64::from(index[&id]) << 32 | u64::from(seq);
                            turn = turn.wrapping_add(mix(x));
                            check = (check.rotate_left(5) ^ x ^ u64::from(sum) << 20)
                                .wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        }
                        turns = mix(turns.rotate_left(7) ^ turn);
                        baton.pass(2 * step as u64 + 1);
                        step += 1;
                    }
                }
                if rx_side {
                    let per = counted.max(1) as f64;
                    meter.print("service", 0, per);
                    meter.print("drain", 1, per);
                }
                let io = b.io_stats();
                *out.lock().unwrap() = format!(
                    "delivered={delivered} check={check:016x} turns={turns:016x} late={late} lost={lost} fed_back={} trains={}",
                    io.send_packets, io.gro_trains,
                );
                let _ = b.shutdown();
            })
            .unwrap()
    };
    let (refused, io) = sender.join().unwrap();
    receiver.join().unwrap();
    println!(
        "side={} sessions={n} active={active} pay={} run={run} group={group} enc={} | sent={} refused={refused} {}",
        if rx_side { "rx" } else { "tx" },
        plan.pay,
        u8::from(enc),
        io.send_packets,
        out.lock().unwrap(),
    );
}
