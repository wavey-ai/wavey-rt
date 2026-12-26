//! Everything with threads in this workspace at once, for the checking tools:
//! ThreadSanitizer, AddressSanitizer and LeakSanitizer see a race or a use of
//! freed memory only where the program goes, so this one goes everywhere
//! (`scripts/sanitizers.sh` runs it under them).
//!
//! ```text
//! thread_stress [secs=20] [io=epoll|uring|both] [seed=1] [scenes=rcsg] [stray=1]
//! ```
//!
//! With `stray=0` no engine is dropped with receives armed on a thread that
//! is not its own: a ring's buffers are then given up for good, on purpose
//! ([`IoBackend::Uring`]), which LeakSanitizer reports. The clients of scene
//! `c` have the backend that `WAVEY_RT_ENGINE_IO` names.
//!
//! Four scenes run side by side until the time is up, each in rounds of its
//! own length and shape, drawn from `seed`:
//!
//! * `r`: a listening [`Runtime`] with one to three shards. Viewers on engines
//!   of their own come and go; other threads broadcast, send to single
//!   sessions, ask for statistics, and drop half-finished futures. It ends
//!   while the viewers still talk to it.
//! * `c`: a [`Listener`] and [`Sender`]s that connect, send from two threads
//!   each and leave; readers take the frames in every way there is and leave
//!   too, some in the middle. Every frame is checked.
//! * `s`: a [`MeshRelay`] between an origin and its edges, whose upstream is
//!   replaced now and then.
//! * `g`: a [`ShardGroup`] of engines that wait by themselves, woken from
//!   outside, shut down or dropped on another thread with receives armed.
//!
//! It prints what went through, and what the I/O threads did besides their
//! work: the longest pass of an engine that was told not to wait, on the
//! clock and in processor time, and how often a thread gave its core away in
//! such a pass, which is how often something made it wait.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::task::{Context, Poll as Ready, Wake, Waker as TaskWaker};
use std::thread;
use std::time::{Duration, Instant};
use wavey_rt::mesh::{FrameReassembler, MediaLane, MeshRelay};
use wavey_rt::{ClientConfig, Listener, Priority, Receiver, Runtime, RuntimeConfig, Sender, SessionConfig};
use wavey_rt_core::DeliveryMode;
use wavey_rt_mio::{Engine, EngineConfig, HandshakeWorker, IoBackend, ShardGroup, UdpGro};

/// SplitMix64.
#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// `from..to`.
    fn within(&mut self, from: u64, to: u64) -> u64 {
        from + self.next() % (to - from)
    }
    fn one_in(&mut self, n: u64) -> bool {
        self.next() % n == 0
    }
    fn fork(&mut self) -> Self {
        Self(self.next())
    }
}

/// What went through, over all scenes.
#[derive(Default)]
struct Tally {
    rounds: AtomicU64,
    frames: AtomicU64,
    packets: AtomicU64,
    sessions: AtomicU64,
    cancelled: AtomicU64,
    /// Passes told not to wait, those in which the thread gave its core
    /// away, and the longest: on the clock, and in processor time (ns).
    passes: AtomicU64,
    waited: AtomicU64,
    longest: AtomicU64,
    longest_cpu: AtomicU64,
    /// Sleeps the runtime's shards announced, and the times their threads
    /// gave their cores away.
    parks: AtomicU64,
    switches: AtomicU64,
    /// Longest answer of a shard to a question (ns).
    slowest_answer: AtomicU64,
}

impl Tally {
    fn add(counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Ordering::Relaxed);
    }
}

/// The calling thread's processor time in ns, and how often it gave its core
/// away by itself.
#[cfg(target_os = "linux")]
fn thread_usage() -> (u64, u64) {
    use wavey_rt_mio::os::libc::lab as libc;
    // SAFETY: plain data, for which zeros are valid; the calls fill it in.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_THREAD, &raw mut usage);
        let mut time: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut time);
        (time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64, usage.ru_nvcsw as u64)
    }
}
#[cfg(not(target_os = "linux"))]
fn thread_usage() -> (u64, u64) {
    (0, 0)
}

/// A payload that says itself whether it is whole.
fn payload(rng: &mut Rng, len: usize) -> Vec<u8> {
    let key = rng.next() as u8;
    let mut bytes = Vec::with_capacity(len);
    bytes.push(key);
    bytes.extend((1..len).map(|i| key ^ (i as u8) ^ (i >> 8) as u8));
    bytes
}

fn check(bytes: &[u8]) {
    let key = bytes[0];
    let whole = (1..bytes.len()).all(|i| bytes[i] == key ^ (i as u8) ^ (i >> 8) as u8);
    assert!(whole, "a frame of {} bytes arrived damaged", bytes.len());
}

fn frame_len(rng: &mut Rng) -> usize {
    match rng.within(0, 4) {
        0 => rng.within(1, 200),
        1 => rng.within(1_000, 3_000),
        2 => rng.within(3_000, 20_000),
        _ => rng.within(20_000, 90_000),
    }
    .try_into()
    .unwrap()
}

/// One pass of an engine that may not wait, and what it took.
fn pass(engine: &mut Engine, tally: &Tally) {
    let (cpu, switches) = thread_usage();
    let began = Instant::now();
    let _ = engine.turn(began, Some(began));
    let took = began.elapsed().as_nanos() as u64;
    let (cpu_after, switches_after) = thread_usage();
    Tally::add(&tally.passes, 1);
    Tally::add(&tally.waited, u64::from(switches_after != switches));
    tally.longest.fetch_max(took, Ordering::Relaxed);
    tally.longest_cpu.fetch_max(cpu_after - cpu, Ordering::Relaxed);
}

fn session_config(rng: &mut Rng) -> SessionConfig {
    SessionConfig {
        latency_us: rng.within(20, 120) * 1_000,
        delivery_mode: if rng.one_in(2) { DeliveryMode::Immediate } else { DeliveryMode::Tsbpd },
        ring_slots: 512,
        ..SessionConfig::default()
    }
}

fn engine_config(io: IoBackend, rng: &mut Rng) -> EngineConfig {
    let mut config = EngineConfig::default();
    config.io = io;
    config.gro = if rng.one_in(2) { UdpGro::On } else { UdpGro::Auto };
    config
}

struct NoWake;
impl Wake for NoWake {
    fn wake(self: Arc<Self>) {}
}

/// Polls `f` a few times and drops it, finished or not.
fn poll_a_little<F: Future>(f: F, times: u64, tally: &Tally) -> Option<F::Output> {
    let waker = TaskWaker::from(Arc::new(NoWake));
    let mut f = Box::pin(f);
    for _ in 0..times {
        if let Ready::Ready(out) = f.as_mut().poll(&mut Context::from_waker(&waker)) {
            return Some(out);
        }
        thread::yield_now();
    }
    Tally::add(&tally.cancelled, 1);
    None
}

/// Lets go of an engine in one of the ways there are.
fn let_go(mut engine: Engine, rng: &mut Rng) {
    let strays = arg("stray", 1) != 0;
    match rng.within(0, if strays { 4 } else { 3 }) {
        0 => drop(engine),
        1 => {
            engine.shutdown().unwrap();
            drop(engine);
        }
        2 => {
            engine.shutdown().unwrap();
            thread::spawn(move || drop(engine)).join().unwrap();
        }
        // With what is in flight.
        _ => thread::spawn(move || drop(engine)).join().unwrap(),
    }
}

/// Viewers on one engine: they connect, take what comes, answer now and then,
/// leave and come back.
fn viewers(peer: SocketAddr, io: IoBackend, mut rng: Rng, stop: &AtomicBool, tally: &Tally) {
    let config = engine_config(io, &mut rng);
    let mut engine = Engine::open("127.0.0.1:0".parse().unwrap(), &config).unwrap();
    let mut ids: Vec<u32> = Vec::new();
    let want = rng.within(2, 12) as usize;
    let mut frames = FrameReassembler::new(32);
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        while ids.len() < want {
            let cfg = session_config(&mut rng);
            ids.push(engine.connect(now, peer, cfg));
            Tally::add(&tally.sessions, 1);
        }
        pass(&mut engine, tally);
        let now = Instant::now();
        let _ = engine.turn(now, Some(now + Duration::from_millis(rng.within(1, 8))));
        let now = Instant::now();
        let mut packets = 0;
        while engine.drain_ready(now, 64, usize::MAX, |_, meta, data| {
            packets += 1;
            if let Some(frame) = frames.push(meta, data) {
                check(&frame.payload);
                Tally::add(&tally.frames, 1);
                frames.recycle(frame.payload);
            }
        }) != 0
        {}
        Tally::add(&tally.packets, packets);
        if rng.one_in(20) {
            let id = ids[rng.within(0, ids.len() as u64) as usize];
            let bytes = payload(&mut rng, 100);
            engine.send_frame(now, id, 1, Priority::Audio, &bytes);
        }
        if rng.one_in(60) {
            let at = rng.within(0, ids.len() as u64) as usize;
            engine.remove_session(ids.swap_remove(at));
        }
    }
    let_go(engine, &mut rng);
}

/// (Voluntary context switches of this process's threads of that name.)
fn switches_of(name: &str) -> u64 {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    let of = |task: std::path::PathBuf| -> Option<u64> {
        let comm = std::fs::read_to_string(task.join("comm")).ok()?;
        if !comm.starts_with(name) {
            return None;
        }
        let status = std::fs::read_to_string(task.join("status")).ok()?;
        let line = status.lines().find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))?;
        line.trim().parse().ok()
    };
    tasks.flatten().filter_map(|t| of(t.path())).sum()
}

fn runtime_round(io: IoBackend, rng: &mut Rng, tally: &Tally) {
    let mut config = RuntimeConfig::shards(rng.within(1, 4) as usize);
    config.engine.io = io;
    config.engine.feedback_wait_us = if rng.one_in(3) { 500 } else { 0 };
    config.engine.shard_kernel_steering = !rng.one_in(3);
    config.engine.admission.max_sessions = 1 << 12;
    config.engine.admission.max_unproven = 1 << 12;
    config.handshake_worker = !rng.one_in(4);
    config.handshake_threads = rng.within(1, 3) as usize;
    config.accept_backlog = rng.within(1, 16) as usize;
    config.broadcast_backlog = rng.within(1, 32) as usize;
    config.broadcast_max_wait = Duration::from_millis(rng.within(5, 100));
    config.listen = Some(session_config(rng));
    let rt = Runtime::bind_with("127.0.0.1:0".parse().unwrap(), config).unwrap();
    let addr = rt.local_addr();
    let (stop, viewers_stop) = (AtomicBool::new(false), AtomicBool::new(false));
    thread::scope(|s| {
        for _ in 0..rng.within(1, 4) {
            let (rng, stop) = (rng.fork(), &viewers_stop);
            s.spawn(move || viewers(addr, io, rng, stop, tally));
        }
        thread::scope(|s| {
            let (rt, stop) = (&rt, &stop);
            for _ in 0..2 {
                let mut rng = rng.fork();
                s.spawn(move || {
                    let mut id = rng.next() as u32;
                    while !stop.load(Ordering::Relaxed) {
                        id = id.wrapping_add(1);
                        let len = frame_len(&mut rng);
                        let bytes: Arc<[u8]> = payload(&mut rng, len).into();
                        rt.try_broadcast_frame(id, Priority::Ref, bytes);
                        if rng.one_in(16) {
                            rt.free_sent_payloads();
                        }
                        thread::sleep(Duration::from_micros(rng.within(0, 3_000)));
                    }
                });
            }
            for _ in 0..2 {
                let mut rng = rng.fork();
                s.spawn(move || {
                    let mut known: Vec<(usize, u32)> = Vec::new();
                    let mut frame = rng.next() as u32;
                    while !stop.load(Ordering::Relaxed) {
                        match rng.within(0, 8) {
                            0 => known.extend(rt.try_accept()),
                            1 => known.extend(rt.accept_timeout(Duration::from_millis(1))),
                            2 => known.extend(poll_a_little(rt.accept_async(), 3, tally).flatten()),
                            3 => {
                                let asked = Instant::now();
                                let shard = rng.within(0, rt.shard_count() as u64) as usize;
                                rt.engine_stats(shard).unwrap();
                                let took = asked.elapsed().as_nanos() as u64;
                                tally.slowest_answer.fetch_max(took, Ordering::Relaxed);
                            }
                            4 => {
                                let cfg = session_config(&mut rng);
                                // (Port 9 of this machine: nobody answers.)
                                let nobody = "127.0.0.1:9".parse().unwrap();
                                let shard = rng.within(0, 3) as usize;
                                let times = rng.within(1, 6);
                                let add = rt.add_session_async(shard, nobody, cfg);
                                poll_a_little(add, times, tally);
                            }
                            5 => {
                                rt.stats();
                                if let Some(&(shard, id)) = known.last() {
                                    let ask = rt.session_stats_async(shard, id);
                                    let times = rng.within(1, 40);
                                    poll_a_little(ask, times, tally);
                                }
                            }
                            _ => {}
                        }
                        for &(shard, id) in &known {
                            frame = frame.wrapping_add(1);
                            let len = frame_len(&mut rng).min(9_000);
                            let bytes = payload(&mut rng, len);
                            if rng.one_in(3) {
                                let send = rt.send_frame_async(shard, id, frame, Priority::Audio, bytes);
                                poll_a_little(send, 2, tally);
                            } else {
                                rt.try_send_frame(shard, id, frame, Priority::Audio, bytes);
                            }
                        }
                        if known.len() > 24 {
                            known.drain(..12);
                        }
                    }
                });
            }
            thread::sleep(Duration::from_millis(rng.within(100, 900)));
            stop.store(true, Ordering::Relaxed);
        });
        Tally::add(&tally.parks, rt.stats().parks);
        Tally::add(&tally.switches, switches_of("wavey-rt-shard"));
        // While the viewers still talk to it.
        drop(rt);
        thread::sleep(Duration::from_millis(rng.within(0, 20)));
        viewers_stop.store(true, Ordering::Relaxed);
    });
}

fn read_frames(receiver: &Receiver, mut rng: Rng, stop: &AtomicBool, tally: &Tally) {
    let leaves_after = rng.within(1, 400);
    for _ in 0..leaves_after {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let wait = Duration::from_millis(rng.within(0, 5));
        let got = match rng.within(0, 5) {
            0 => receiver.try_recv_frame().map(|f| f.payload),
            1 => {
                let looked = receiver.recv_frame_with(wait, |f| check(&f.payload));
                if looked.is_err() {
                    return;
                }
                None
            }
            2 => match poll_a_little(receiver.recv_frame_async(), 3, tally) {
                Some(Ok(frame)) => Some(frame.payload),
                Some(Err(_)) => return,
                None => None,
            },
            _ => match receiver.recv_frame_timeout(wait) {
                Ok(frame) => frame.map(|f| f.payload),
                Err(_) => return,
            },
        };
        if let Some(bytes) = got {
            check(&bytes);
            Tally::add(&tally.frames, 1);
            if rng.one_in(2) {
                receiver.recycle(bytes);
            }
        }
        if rng.one_in(8) {
            receiver.stats();
        }
        if rng.one_in(64) {
            receiver.stats_now(Duration::from_millis(5));
        }
    }
}

fn client_round(rng: &mut Rng, tally: &Tally) {
    let mut cfg = ClientConfig::for_lane(MediaLane::BroadcastIngest, 200)
        .with_handshake_timeout(Duration::from_secs(2))
        .with_accept_backlog(rng.within(1, 4) as usize)
        .with_handshake_worker(rng.one_in(2));
    cfg.max_queued_frames = rng.within(2, 32) as usize;
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap();
    let addr = listener.local_addr();
    let stop = AtomicBool::new(false);
    thread::scope(|s| {
        for _ in 0..rng.within(1, 4) {
            let (mut rng, stop, mut cfg) = (rng.fork(), &stop, cfg.clone());
            cfg.handshake_timeout = Duration::from_millis(300);
            s.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if rng.one_in(6) {
                        let times = rng.within(1, 50);
                        poll_a_little(Sender::connect_async(addr, cfg.clone()), times, tally);
                        continue;
                    }
                    let Ok(sender) = Sender::connect(addr, cfg.clone()) else {
                        continue;
                    };
                    Tally::add(&tally.sessions, 1);
                    let frames = rng.within(1, 120);
                    thread::scope(|s| {
                        for _ in 0..2 {
                            let (mut rng, sender) = (rng.fork(), &sender);
                            s.spawn(move || {
                                for _ in 0..frames {
                                    let len = frame_len(&mut rng);
                                    let bytes = payload(&mut rng, len);
                                    if rng.one_in(4) {
                                        let send = sender.send_frame_async(Priority::Ref, bytes);
                                        poll_a_little(send, 3, tally);
                                    } else {
                                        let _ = sender.send_frame(Priority::Ref, bytes);
                                    }
                                    sender.stats();
                                    if rng.one_in(8) {
                                        thread::sleep(Duration::from_micros(rng.within(0, 900)));
                                    }
                                }
                            });
                        }
                    });
                    if rng.one_in(2) {
                        sender.close();
                    }
                }
            });
        }
        // (The listener goes while readers hold receivers of it.)
        let readers = Barrier::new(3);
        thread::scope(|s| {
            for _ in 0..2 {
                let (mut rng, stop, listener, readers) = (rng.fork(), &stop, &listener, &readers);
                s.spawn(move || {
                    let mut last = None;
                    while !stop.load(Ordering::Relaxed) {
                        let receiver = match rng.within(0, 3) {
                            0 => listener.try_accept(),
                            1 => poll_a_little(listener.accept_async(), 4, tally).and_then(Result::ok),
                            _ => listener.accept_timeout(Duration::from_millis(5)).unwrap(),
                        };
                        let Some(receiver) = receiver else {
                            continue;
                        };
                        thread::scope(|s| {
                            for _ in 0..rng.within(1, 3) {
                                let (rng, receiver) = (rng.fork(), &receiver);
                                s.spawn(move || read_frames(receiver, rng, stop, tally));
                            }
                        });
                        last = Some(receiver);
                    }
                    readers.wait();
                    last
                });
            }
            thread::sleep(Duration::from_millis(rng.within(100, 900)));
            stop.store(true, Ordering::Relaxed);
            readers.wait();
        });
        drop(listener);
    });
}

fn relay_round(io: IoBackend, rng: &mut Rng, tally: &Tally) {
    let stop = AtomicBool::new(false);
    let lane = MediaLane::Video4k;
    let config = engine_config(io, rng);
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut edges = Vec::new();
    for _ in 0..rng.within(1, 4) {
        let mut edge = Engine::open(any, &config).unwrap();
        edge.set_listen_config(lane.session_config(100));
        edges.push(edge);
    }
    let addrs: Vec<_> = edges.iter().map(Engine::local_addr).collect();
    let mut relay = MeshRelay::bind(any, &addrs, lane, 100).unwrap();
    let relay_addr = relay.listen_addr();
    thread::scope(|s| {
        let stop = &stop;
        for mut edge in edges {
            let mut rng = rng.fork();
            // (Built on one thread, used on another.)
            s.spawn(move || {
                let mut frames = FrameReassembler::new(32);
                while !stop.load(Ordering::Relaxed) {
                    pass(&mut edge, tally);
                    let now = Instant::now();
                    let _ = edge.turn(now, Some(now + Duration::from_millis(5)));
                    while edge.pop_accepted().is_some() {}
                    while edge.pop_expired().is_some() {}
                    while edge.drain_ready(Instant::now(), 64, usize::MAX, |_, meta, data| {
                        if let Some(frame) = frames.push(meta, data) {
                            check(&frame.payload);
                            Tally::add(&tally.frames, 1);
                            frames.recycle(frame.payload);
                        }
                    }) != 0
                    {}
                }
                let_go(edge, &mut rng);
            });
        }
        let mut relay_rng = rng.fork();
        s.spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let _ = relay.step(Duration::from_millis(1));
                if relay_rng.one_in(2_000) {
                    relay.reset_upstream();
                }
            }
        });
        let mut origin_rng = rng.fork();
        s.spawn(move || {
            let rng = &mut origin_rng;
            while !stop.load(Ordering::Relaxed) {
                let mut origin = Engine::open(any, &config).unwrap();
                let id = origin.connect(Instant::now(), relay_addr, lane.session_config(100));
                for frame in 0..rng.within(20, 400) as u32 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let now = Instant::now();
                    let len = frame_len(rng);
                    let bytes = payload(rng, len);
                    origin.send_frame(now, id, frame, Priority::Ref, &bytes);
                    let _ = origin.turn(now, Some(now + Duration::from_micros(rng.within(0, 3_000))));
                }
                let_go(origin, rng);
            }
        });
        thread::sleep(Duration::from_millis(rng.within(200, 1_200)));
        stop.store(true, Ordering::Relaxed);
    });
}

fn group_round(io: IoBackend, rng: &mut Rng, tally: &Tally) {
    let shards = rng.within(2, 5) as usize;
    let mut config = engine_config(io, rng);
    config.shard_kernel_steering = !rng.one_in(2);
    let group = ShardGroup::bind("127.0.0.1:0".parse().unwrap(), shards, &config).unwrap();
    let addr = group.local_addr();
    let worker = HandshakeWorker::spawn(1, 64).unwrap();
    let (stop, viewers_stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let ready = Barrier::new(shards + 1);
    thread::scope(|s| {
        let (tell, wakers) = std::sync::mpsc::channel();
        let (stop, viewers_stop, ready) = (&stop, &viewers_stop, &ready);
        for index in 0..shards {
            let (group, worker, tell, mut rng) = (group.clone(), worker.clone(), tell.clone(), rng.fork());
            s.spawn(move || {
                let mut engine = group.open_engine(index).unwrap();
                engine.set_listen_config(SessionConfig { ring_slots: 512, ..SessionConfig::default() });
                let waker = engine.waker().unwrap();
                engine.set_handshake_worker_with(&worker, waker.clone());
                drop((group, worker));
                tell.send(waker).unwrap();
                ready.wait();
                let mut frame = 0;
                let mut ids = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    pass(&mut engine, tally);
                    // Without a limit: whoever stops this wakes it.
                    let _ = engine.turn(Instant::now(), None);
                    let now = Instant::now();
                    ids.extend(std::iter::from_fn(|| engine.pop_accepted()));
                    while let Some(gone) = engine.pop_expired() {
                        ids.retain(|&id| id != gone);
                    }
                    let mut packets = 0;
                    while engine.drain_ready(now, 64, usize::MAX, |_, _, _| packets += 1) != 0 {}
                    Tally::add(&tally.packets, packets);
                    for &id in &ids {
                        frame += 1;
                        let len = frame_len(&mut rng).min(4_000);
                        engine.send_frame(now, id, frame, Priority::Audio, &payload(&mut rng, len));
                    }
                }
                let_go(engine, &mut rng);
            });
        }
        drop(tell);
        ready.wait();
        let wakers: Vec<_> = wakers.iter().take(shards).collect();
        for _ in 0..2 {
            let rng = rng.fork();
            s.spawn(move || viewers(addr, io, rng, viewers_stop, tally));
        }
        for _ in 0..2 {
            let (mut rng, wakers) = (rng.fork(), wakers.clone());
            s.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let at = rng.within(0, wakers.len() as u64) as usize;
                    wakers[at].wake().unwrap();
                    thread::sleep(Duration::from_micros(rng.within(0, 800)));
                }
                // Also after their engines have gone.
                for _ in 0..50 {
                    wakers.iter().for_each(|w| w.wake().unwrap());
                    thread::yield_now();
                }
            });
        }
        thread::sleep(Duration::from_millis(rng.within(100, 800)));
        stop.store(true, Ordering::Relaxed);
        wakers.iter().for_each(|w| w.wake().unwrap());
        thread::sleep(Duration::from_millis(5));
        viewers_stop.store(true, Ordering::Relaxed);
    });
}

fn arg<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::args()
        .skip(1)
        .find_map(|a| a.strip_prefix(key)?.strip_prefix('=')?.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let until = Instant::now() + Duration::from_secs(arg("secs", 20));
    let scenes: String = arg("scenes", "rcsg".to_string());
    let backends: &[IoBackend] = match arg("io", "epoll".to_string()).as_str() {
        "uring" => &[IoBackend::Uring],
        "both" => &[IoBackend::Epoll, IoBackend::Uring],
        _ => &[IoBackend::Epoll],
    };
    let mut rng = Rng(arg("seed", 1));
    let tally = Tally::default();
    thread::scope(|s| {
        for scene in scenes.chars() {
            let (mut rng, tally) = (rng.fork(), &tally);
            s.spawn(move || {
                while Instant::now() < until {
                    let io = backends[rng.within(0, backends.len() as u64) as usize];
                    match scene {
                        'r' => runtime_round(io, &mut rng, tally),
                        'c' => client_round(&mut rng, tally),
                        's' => relay_round(io, &mut rng, tally),
                        'g' => group_round(io, &mut rng, tally),
                        other => panic!("no scene {other}"),
                    }
                    Tally::add(&tally.rounds, 1);
                }
            });
        }
    });
    let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
    println!(
        "{{\"rounds\":{},\"sessions\":{},\"frames\":{},\"packets\":{},\"cancelled\":{},\"passes\":{},\"passes_that_waited\":{},\"longest_pass_us\":{},\"longest_pass_cpu_us\":{},\"shard_parks\":{},\"shard_switches\":{},\"slowest_answer_us\":{}}}",
        get(&tally.rounds),
        get(&tally.sessions),
        get(&tally.frames),
        get(&tally.packets),
        get(&tally.cancelled),
        get(&tally.passes),
        get(&tally.waited),
        get(&tally.longest) / 1_000,
        get(&tally.longest_cpu) / 1_000,
        get(&tally.parks),
        get(&tally.switches),
        get(&tally.slowest_answer) / 1_000,
    );
}
