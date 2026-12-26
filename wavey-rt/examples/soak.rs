//! Memory, file descriptors, timers and delay over a long run, with sessions that come and go.
//! Each role is a process of its own and prints one JSON line every `tick` seconds:
//! resident memory, live allocations (this program counts them), descriptors, threads,
//! sessions, places and timers of the engines, and the delay of the frames of that time.
//! Every sixth line is followed by the sizes that hold most of the live memory, which
//! names what grows.
//!
//! ```text
//! soak serve  listen=ADDR [io=epoll|uring] [shards=1]            a listening Runtime that broadcasts
//! soak view   peer=ADDR n=200 [io=...] [engines=2]               its viewers
//! soak listen listen=ADDR                                        a Listener with an application that reads
//! soak feed   peer=ADDR n=40 [gap_ms=0]                          contributors, one Sender each
//! soak relay  listen=ADDR down=ADDR,ADDR                         a MeshRelay
//!   all:  [secs=2400] [tick=10] [trim_at=SECS]
//!   view, feed:  churn=N every=SECS   so many leave and as many come;
//!                leave_at=SECS        all leave
//! ```
//!
//! Resident memory does not follow live memory down by itself: the system's allocator keeps
//! what was freed below something that is still in use. At `trim_at` the program asks glibc
//! for it (`malloc_trim`), which tells what is kept so from what is lost.
//!
//! A frame carries the time it was made by the clock of the machine: the delays are right
//! where all roles run on one.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wavey_rt::{
    ClientConfig, DeliveryMode, EngineConfig, FecMode, FeedbackMode, Listener, MediaLane,
    MeshRelay, Priority, Receiver, Runtime, RuntimeConfig, Sender, SessionConfig,
};
use wavey_rt_core::DEFAULT_MTU_PAYLOAD as MTU;
use wavey_rt_mio::{Engine, IoBackend};

/// Counts what is live, by size: exact to 16 bytes up to 4 KiB, to an eighth above.
struct Counting;

const FINE: usize = 256;
const CLASSES: usize = FINE + 8 * 24;
static LIVE: [AtomicI64; CLASSES] = [const { AtomicI64::new(0) }; CLASSES];
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);
static ALLOCS: AtomicU64 = AtomicU64::new(0);

fn class(size: usize) -> usize {
    if size <= FINE * 16 {
        return size.saturating_sub(1) / 16;
    }
    let up = (size - 1).ilog2() as usize;
    let eighth = (size - 1) >> (up - 3) & 7;
    (FINE + (up - 12) * 8 + eighth).min(CLASSES - 1)
}

/// The largest size of a class.
fn class_size(class: usize) -> usize {
    match class.checked_sub(FINE) {
        None => (class + 1) * 16,
        Some(c) => (9 + c % 8) << (12 + c / 8 - 3),
    }
}

fn count(size: usize, sign: i64) {
    LIVE[class(size)].fetch_add(sign, Relaxed);
    LIVE_BYTES.fetch_add(sign * size as i64, Relaxed);
}

// SAFETY: the system's allocator, with counters.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        count(l.size(), 1);
        // SAFETY: the caller's contract.
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        count(l.size(), 1);
        // SAFETY: the caller's contract.
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        count(l.size(), -1);
        // SAFETY: the caller's contract.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        count(l.size(), -1);
        count(new, 1);
        // SAFETY: the caller's contract.
        unsafe { System.realloc(p, l, new) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn arg<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::args()
        .skip(2)
        .find_map(|a| a.strip_prefix(key)?.strip_prefix('=')?.parse().ok())
        .unwrap_or(default)
}

fn addr(key: &str) -> SocketAddr {
    let given: String = arg(key, String::new());
    given.parse().unwrap_or_else(|_| panic!("{key}=ADDR"))
}

fn wall_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// Delays of the frames since the last line, in steps of a sixteenth.
struct Delays {
    steps: [AtomicU64; 32 * 16],
    max: AtomicU64,
}

static DELAYS: Delays = Delays {
    steps: [const { AtomicU64::new(0) }; 32 * 16],
    max: AtomicU64::new(0),
};

impl Delays {
    /// Of a frame that begins with the time it was made.
    fn add(&self, data: &[u8]) {
        let Some(stamp) = data.first_chunk() else {
            return;
        };
        let us = wall_us().saturating_sub(u64::from_le_bytes(*stamp)).max(16);
        let up = (us.ilog2() as usize).min(31);
        self.steps[up * 16 + (us >> (up - 4) & 15) as usize].fetch_add(1, Relaxed);
        self.max.fetch_max(us, Relaxed);
    }

    /// Their number, the delays that 50, 99 and 99.9% do not exceed, and the longest.
    fn take(&self) -> (u64, [u64; 4]) {
        let steps: Vec<u64> = self.steps.iter().map(|s| s.swap(0, Relaxed)).collect();
        let all: u64 = steps.iter().sum();
        let at = |share: f64| {
            let mut left = (all as f64 * share).ceil() as u64;
            let place = steps.iter().position(|&n| {
                let here = left <= n;
                left = left.saturating_sub(n);
                here
            });
            place.map_or(0, |i| (17 + i as u64 % 16) << (i / 16) >> 4)
        };
        let max = self.max.swap(0, Relaxed);
        (all, [at(0.5), at(0.99), at(0.999), max].map(|d| d.min(max)))
    }
}

fn proc_kb(key: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            let line = s.lines().find_map(|l| l.strip_prefix(key))?;
            line.trim_start_matches(':').split_whitespace().next()?.parse().ok()
        })
        .unwrap_or(0)
}

fn entries(dir: &str) -> usize {
    std::fs::read_dir(dir).map_or(0, |d| d.count())
}

/// Prints a line every `tick` seconds until `secs` are over. `more` gives what else the
/// role has to say, as JSON fields.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim() {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    // SAFETY: a function of glibc without conditions, from any thread.
    unsafe { malloc_trim(0) };
}
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim() {}

fn report(role: &str, mut more: impl FnMut() -> String) {
    let mut trim_at: u64 = arg("trim_at", u64::MAX);
    let (secs, tick): (u64, u64) = (arg("secs", 2_400), arg("tick", 10));
    let name: String = arg("name", role.to_string());
    let (start, mut before) = (Instant::now(), 0);
    for n in 0..=secs / tick {
        let at = start + Duration::from_secs(n * tick);
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
        if n * tick >= trim_at {
            trim_at = u64::MAX;
            trim();
        }
        let more = more();
        let (frames, [p50, p99, p999, max]) = DELAYS.take();
        let allocs = ALLOCS.load(Relaxed);
        let live: i64 = LIVE.iter().map(|c| c.load(Relaxed)).sum();
        println!(
            "{{\"name\":\"{name}\",\"t\":{},\"rss_kb\":{},\"anon_kb\":{},\"live_bytes\":{},\"live\":{live},\"allocs\":{},\"fds\":{},\"threads\":{},{more},\"frames\":{frames},\"p50_us\":{p50},\"p99_us\":{p99},\"p999_us\":{p999},\"max_us\":{max}}}",
            n * tick,
            proc_kb("VmRSS"),
            proc_kb("RssAnon"),
            LIVE_BYTES.load(Relaxed),
            allocs - before,
            entries("/proc/self/fd"),
            entries("/proc/self/task"),
        );
        before = allocs;
        if n % 6 == 0 {
            let mut most: Vec<(i64, usize)> = LIVE
                .iter()
                .enumerate()
                .map(|(c, n)| (n.load(Relaxed), class_size(c)))
                .collect();
            most.sort_by_key(|&(n, size)| std::cmp::Reverse(n * size as i64));
            let most: Vec<_> = most[..20].iter().map(|(n, s)| format!("[{s},{n}]")).collect();
            println!("{{\"name\":\"{name}\",\"t\":{},\"classes\":[{}]}}", n * tick, most.join(","));
        }
    }
}

fn io() -> IoBackend {
    match arg("io", String::new()).as_str() {
        "epoll" => IoBackend::Epoll,
        "uring" => IoBackend::Uring,
        _ => IoBackend::Auto,
    }
}

fn engine_config() -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.io = io();
    cfg.admission.peer_timeout = Duration::from_secs(arg("peer_timeout", 10));
    cfg
}

fn session() -> SessionConfig {
    SessionConfig {
        latency_us: arg("latency_ms", 200u64) * 1_000,
        delivery_mode: DeliveryMode::Immediate,
        fec_mode: FecMode::Adaptive,
        ring_slots: 1_024,
        ..SessionConfig::default()
    }
}

/// Audio 50 times a second, video of 12 KB 10 times, and a key frame every 10 seconds.
fn frame_len(tick: u32) -> usize {
    match tick {
        t if t % 500 == 7 => 200_000,
        t if t % 5 == 0 => 12_000,
        _ => 160,
    }
}

/// `len` bytes; every packet of them begins with the time.
fn stamped(len: usize) -> Vec<u8> {
    let (mut frame, now) = (vec![0; len], wall_us().to_le_bytes());
    for unit in frame.chunks_mut(MTU).filter(|u| u.len() >= 8) {
        unit[..8].copy_from_slice(&now);
    }
    frame
}

/// Calls `f` 50 times a second for `secs` with the number of the call.
fn fifty_a_second(mut f: impl FnMut(u32)) {
    let start = Instant::now();
    for tick in 0..arg("secs", 2_400u32) * 50 {
        let at = start + Duration::from_millis(20) * tick;
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
        f(tick);
    }
}

fn serve() {
    let mut cfg = RuntimeConfig::shards(arg("shards", 1));
    cfg.engine = engine_config();
    cfg.listen = Some(session());
    let rt = Arc::new(Runtime::bind_with(addr("listen"), cfg).expect("bind"));
    let app = Arc::clone(&rt);
    std::thread::spawn(move || {
        let mut lately = VecDeque::new();
        fifty_a_second(|tick| {
            let frame: Arc<[u8]> = stamped(frame_len(tick)).into();
            app.try_broadcast_frame(tick, Priority::Ref, frame);
            while let Some(viewer) = app.try_accept() {
                lately.push_back(viewer);
                if lately.len() > 64 {
                    lately.pop_front();
                }
            }
            // And something for one viewer alone, who may have left.
            if let Some(&(shard, id)) = lately.get(tick as usize % 64) {
                app.try_send_frame(shard, id, 1 << 30 | tick, Priority::Audio, stamped(400));
            }
        });
    });
    report("serve", || {
        let s = rt.stats();
        let all = (0..rt.shard_count()).filter_map(|i| rt.engine_stats(i));
        let (mut slots, mut timers, mut pending) = (0, 0, 0);
        all.for_each(|e| {
            slots += e.session_slots;
            timers += e.timers;
            pending += e.hello_pending;
        });
        format!(
            "\"sessions\":{},\"slots\":{slots},\"timers\":{timers},\"hellos\":{pending},\"expired\":{},\"rejected\":{},\"errors\":{},\"broadcasts\":{},\"dropped\":{}",
            s.sessions, s.expired_sessions, s.rejected_frames, s.service_errors, s.pending_broadcasts, s.dropped_broadcasts,
        )
    });
}

/// Of the threads of a role: sessions, places, timers.
static SESSIONS: AtomicU64 = AtomicU64::new(0);
static SLOTS: AtomicU64 = AtomicU64::new(0);
static TIMERS: AtomicU64 = AtomicU64::new(0);

/// Who comes and goes.
struct Crowd {
    n: usize,
    churn: usize,
    every: u64,
    leave_at: u64,
    rounds: u64,
}

impl Crowd {
    fn new() -> Self {
        Self {
            n: arg("n", 1),
            churn: arg("churn", 0),
            every: arg("every", 5),
            leave_at: arg("leave_at", u64::MAX),
            rounds: 0,
        }
    }

    /// How many there are to be after `run`, and how many of the oldest leave first.
    fn after(&mut self, run: Duration) -> (usize, usize) {
        if run.as_secs() >= self.leave_at {
            return (0, usize::MAX);
        }
        let round = run.as_secs() / self.every;
        let go = round != std::mem::replace(&mut self.rounds, round);
        (self.n, if go { self.churn } else { 0 })
    }
}

fn view() {
    let engines: usize = arg("engines", 2);
    let run = Arc::new(AtomicBool::new(true));
    let threads: Vec<_> = (0..engines)
        .map(|_| {
            let run = Arc::clone(&run);
            std::thread::spawn(move || viewers(&run, engines))
        })
        .collect();
    report("view", || {
        format!(
            "\"sessions\":{},\"slots\":{},\"timers\":{}",
            SESSIONS.load(Relaxed),
            SLOTS.load(Relaxed),
            TIMERS.load(Relaxed)
        )
    });
    run.store(false, Relaxed);
    threads.into_iter().for_each(|t| t.join().unwrap());
}

fn viewers(run: &AtomicBool, engines: usize) {
    let peer = addr("peer");
    let mut eng = Engine::open("0.0.0.0:0".parse().unwrap(), &engine_config()).expect("engine");
    let viewer = SessionConfig {
        feedback: FeedbackMode::OnChange,
        ..session()
    };
    let (start, mut crowd) = (Instant::now(), Crowd::new());
    let mut ids = VecDeque::new();
    let mut told = [0u64; 3];
    while run.load(Relaxed) {
        let now = Instant::now();
        let (n, go) = crowd.after(now - start);
        for id in ids.drain(..(go / engines + usize::from(go != 0)).min(ids.len())) {
            eng.remove_session(id);
        }
        while ids.len() < n / engines {
            ids.push_back(eng.connect(Instant::now(), peer, viewer.clone()));
        }
        let _ = eng.turn(now, Some(now + Duration::from_millis(100)));
        while eng.drain_ready(Instant::now(), 256, 256, |_, _, data| DELAYS.add(data)) != 0 {}
        while eng.pop_expired().is_some() {}
        let s = eng.io_stats();
        for ((all, told), now) in [&SESSIONS, &SLOTS, &TIMERS]
            .into_iter()
            .zip(&mut told)
            .zip([ids.len() as u64, s.session_slots, s.timers])
        {
            all.fetch_add(now.wrapping_sub(std::mem::replace(told, now)), Relaxed);
        }
    }
}

fn client_config() -> ClientConfig {
    ClientConfig::for_lane(MediaLane::Video4k, arg("latency_ms", 200))
}

fn listen() {
    let listener = Arc::new(Listener::bind(addr("listen"), client_config()).expect("bind"));
    let reading: Arc<Mutex<Vec<(Receiver, Instant)>>> = Arc::default();
    let (accepts, reads) = (Arc::clone(&listener), Arc::clone(&reading));
    std::thread::spawn(move || {
        while let Ok(receiver) = accepts.accept() {
            reads.lock().unwrap().push((receiver, Instant::now()));
        }
    });
    let reads = Arc::clone(&reading);
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(1));
        let now = Instant::now();
        // A contributor that has said nothing for three seconds has left.
        reads.lock().unwrap().retain_mut(|(receiver, last)| {
            while let Some(frame) = receiver.try_recv_frame() {
                DELAYS.add(&frame.payload);
                *last = now;
                receiver.recycle(frame.payload);
            }
            now - *last < Duration::from_secs(3)
        });
    });
    report("listen", || {
        format!("\"sessions\":{}", reading.lock().unwrap().len())
    });
}

fn feed() {
    let peer = addr("peer");
    let gap = Duration::from_millis(arg("gap_ms", 0));
    let (senders, ready) = mpsc::channel();
    let (wanted, wants) = mpsc::channel::<Instant>();
    std::thread::spawn(move || {
        for at in wants {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            if senders.send(Sender::connect(peer, client_config())).is_err() {
                return;
            }
        }
    });
    std::thread::spawn(move || {
        let (start, mut crowd, mut asked) = (Instant::now(), Crowd::new(), 0);
        let mut live: VecDeque<Sender> = VecDeque::new();
        fifty_a_second(|tick| {
            let (n, go) = crowd.after(start.elapsed());
            live.drain(..go.min(live.len())).for_each(Sender::close);
            for sender in ready.try_iter() {
                asked -= 1;
                live.extend(sender);
            }
            while live.len() + asked < n {
                asked += 1;
                let _ = wanted.send(Instant::now() + gap);
            }
            for sender in &live {
                let frame = stamped(frame_len(tick).min(30_000));
                let _ = sender.send_frame_with_id(tick, Priority::Ref, frame);
            }
            SESSIONS.store(live.len() as u64, Relaxed);
        });
    });
    report("feed", || format!("\"sessions\":{}", SESSIONS.load(Relaxed)));
}

fn relay() {
    let down: String = arg("down", String::new());
    let down: Vec<SocketAddr> = down.split(',').map(|a| a.parse().expect("down=")).collect();
    let mut relay = MeshRelay::bind(addr("listen"), &down, MediaLane::Video4k, 200).expect("bind");
    static FORWARDED: AtomicU64 = AtomicU64::new(0);
    static RESETS: AtomicU64 = AtomicU64::new(0);
    std::thread::spawn(move || {
        let mut heard = (0, Instant::now());
        loop {
            relay.step(Duration::from_millis(100)).expect("step");
            let now = Instant::now();
            let forwarded = relay.forwarded_pkts();
            if forwarded != heard.0 {
                heard = (forwarded, now);
            } else if relay.upstream_stats().is_some() && now - heard.1 > Duration::from_secs(1) {
                // The origin has gone: another will come.
                relay.reset_upstream();
                heard.1 = now;
                RESETS.fetch_add(1, Relaxed);
            }
            SESSIONS.store(relay.upstream_stats().is_some().into(), Relaxed);
            FORWARDED.store(forwarded, Relaxed);
        }
    });
    report("relay", || {
        format!(
            "\"sessions\":{},\"forwarded\":{},\"resets\":{}",
            SESSIONS.load(Relaxed),
            FORWARDED.load(Relaxed),
            RESETS.load(Relaxed)
        )
    });
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(),
        Some("view") => view(),
        Some("listen") => listen(),
        Some("feed") => feed(),
        Some("relay") => relay(),
        _ => eprintln!("soak serve|view|listen|feed|relay key=value ... (see the top of the source)"),
    }
}
