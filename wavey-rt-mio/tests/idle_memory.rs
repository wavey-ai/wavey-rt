//! What an engine's sessions occupy while nothing happens: after the
//! handshake, after a stream, and once they are gone. A server's quiet viewers
//! are most of its memory, and nothing else notices when they take more.
//!
//! The clock is the test's own, so the pauses take no time.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::mpsc::{channel, Sender};
use std::time::{Duration, Instant};
use wavey_rt_core::session::mapped_chunks;
use wavey_rt_core::{DeliveryMode, Priority, SessionConfig, SharedPayload};
use wavey_rt_mio::{Engine, EngineConfig, IoBackend};

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    /// What the viewers' engine holds, on its thread.
    static HELD: Cell<isize> = const { Cell::new(0) };
}

struct Counting;

fn note(bytes: isize) {
    let _ = LIVE.try_with(|l| l.set(l.get() + bytes));
}

// SAFETY: every call is forwarded unchanged to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(l.size() as isize);
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        note(l.size() as isize);
        System.alloc_zeroed(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        note(-(l.size() as isize));
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        note(n as isize - l.size() as isize);
        System.realloc(p, l, n)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const SESSIONS: usize = 64;
/// The most a session may take in its engine at rest: 2.5 KB of its own, 4.4 KB
/// for the keys, 1.1 KB for the handshake answer that a caller may still ask
/// for again, its place in the tables. A stream leaves nothing behind.
/// Whoever passes this has made every quiet session of a server larger, and
/// should mean it.
const AT_REST: usize = 9_000;
/// The same for a session that has received a stream: it keeps the last 96
/// packets and more, for repairs that cover them, in pages of 16 KB.
const RECEIVED: usize = 160_000;

/// An engine on a thread of its own, since the sessions of one thread share the
/// storage of what they receive.
struct Viewers {
    ask: Sender<Box<dyn FnOnce(&mut Engine) + Send>>,
}

impl Viewers {
    fn start(config: EngineConfig) -> Option<Self> {
        let (ask, asked) = channel::<Box<dyn FnOnce(&mut Engine) + Send>>();
        let (opened, open) = channel();
        std::thread::spawn(move || {
            let mut engine = Engine::open("127.0.0.1:0".parse().unwrap(), &config).ok();
            opened.send(engine.is_some()).unwrap();
            while let (Some(engine), Ok(f)) = (engine.as_mut(), asked.recv()) {
                f(engine);
            }
        });
        open.recv().unwrap().then_some(Self { ask })
    }

    fn call<R: Send + 'static>(&self, f: impl FnOnce(&mut Engine) -> R + Send + 'static) -> R {
        let (answer, answered) = channel();
        let f = move |e: &mut Engine| {
            let before = LIVE.get();
            let r = f(e);
            HELD.set(HELD.get() + LIVE.get() - before);
            answer.send(r).unwrap();
        };
        self.ask.send(Box::new(f)).unwrap();
        answered.recv().unwrap()
    }
}

struct Pair {
    server: Engine,
    viewers: Viewers,
    now: Instant,
    /// Bytes that belong to the server, not to this test.
    held: isize,
}

impl Pair {
    fn server<R>(&mut self, f: impl FnOnce(&mut Engine, Instant) -> R) -> R {
        let before = LIVE.get();
        let r = f(&mut self.server, self.now);
        self.held += LIVE.get() - before;
        r
    }

    fn pass(&mut self, ms: u64) {
        self.now += Duration::from_millis(ms);
        let mapped = mapped_chunks();
        self.server(|s, now| s.service(now).unwrap());
        // The other sessions wait for as long as it takes to give one back.
        let gone = mapped.saturating_sub(mapped_chunks());
        assert!(gone <= 4, "{gone} chunks given back in one pass");
        let now = self.now;
        self.viewers.call(move |v| {
            v.service(now).unwrap();
            while v.recv_any_with(now, |_, _, _| ()).is_some() {}
        });
    }

    fn descriptors() -> usize {
        // (None of these on other systems.)
        std::fs::read_dir("/proc/self/fd").map_or(0, |d| d.count())
    }
}

fn play(io: IoBackend, shared: bool) {
    let any = "127.0.0.1:0".parse().unwrap();
    let mut config = EngineConfig::default();
    config.io = io;
    let (Ok(server), Some(viewers)) = (Engine::open(any, &config), Viewers::start(config)) else {
        println!("no {io:?} here");
        return;
    };
    let cfg = SessionConfig {
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    };
    let mut p = Pair { server, viewers, now: Instant::now(), held: 0 };
    p.server(|s, _| s.set_listen_config(cfg.clone()));
    let to = p.server.local_addr();
    let connect = |p: &mut Pair| {
        let mut ids = Vec::new();
        for _ in 0..SESSIONS {
            let (now, cfg) = (p.now, cfg.clone());
            let own = p.viewers.call(move |v| v.connect(now, to, cfg));
            for _ in 0..2_000 {
                p.pass(1);
                if let Some(id) = p.server.pop_accepted() {
                    ids.push(id);
                }
                if p.viewers.call(move |v| v.is_connected(own)) {
                    break;
                }
            }
        }
        for _ in 0..200 {
            p.pass(1);
            ids.extend(p.server.pop_accepted());
        }
        assert_eq!(ids.len(), SESSIONS, "{io:?}");
        ids
    };
    let quiet = |p: &mut Pair| {
        for _ in 0..400 {
            p.pass(100);
        }
    };
    // Two seconds with a key frame; returns the most that was held.
    let stream = |p: &mut Pair, ids: &[u32]| {
        let mut most = 0;
        for n in 0..100u32 {
            let frame = vec![7u8; if n == 50 { 150_000 } else { 2_500 }];
            // (Both on the server's account: it may be the one that frees it.)
            let handle = p.server(|_, _| SharedPayload::from_vec(frame.clone()));
            for &id in ids {
                let sent = p.server(|s, now| match shared {
                    true => s.send_frame_shared(now, id, n, Priority::Ref, &handle),
                    false => s.send_frame(now, id, n, Priority::Ref, &frame),
                });
                sent.unwrap();
            }
            p.server(|_, _| drop(handle));
            for _ in 0..20 {
                p.pass(1);
            }
            most = most.max(p.held);
        }
        // (Copies do not come from the allocator where each has a mapping.)
        let mapped = mapped_chunks() * 92 * 1024;
        most + mapped as isize
    };

    // What the engine itself takes on first use.
    let ids = connect(&mut p);
    stream(&mut p, &ids);
    for id in ids {
        p.server(|s, _| s.remove_session(id));
    }
    quiet(&mut p);
    let descriptors = Pair::descriptors();
    let engine = p.held;
    let of_viewers = p.viewers.call(|_| HELD.get());
    let per_session = |held: isize| (held - engine) as usize / SESSIONS;

    let ids = connect(&mut p);
    let connected = per_session(p.held);
    quiet(&mut p);
    let at_rest = per_session(p.held);
    let most = per_session(stream(&mut p, &ids));
    quiet(&mut p);
    let after = per_session(p.held);
    // The thread keeps some for its next senders, but not for ever.
    assert!(mapped_chunks() <= 512, "{io:?}: {} copies of what was sent", mapped_chunks());
    for _ in 0..150 {
        p.pass(1_000);
    }
    assert_eq!(mapped_chunks(), 0, "{io:?}: copies of what was sent are still there");
    let received = (p.viewers.call(|_| HELD.get()) - of_viewers) as usize / SESSIONS;
    // They all leave in the middle of a stream, and nobody waits for that either.
    stream(&mut p, &ids);
    let mapped = mapped_chunks();
    for &id in &ids {
        p.server(|s, _| s.remove_session(id));
    }
    assert_eq!(mapped_chunks(), mapped, "{io:?}: given back at once");
    quiet(&mut p);
    assert!(mapped_chunks() <= 512, "{io:?}: {} copies of sessions that are gone", mapped_chunks());
    println!(
        "{io:?}, shared {shared}: {connected} bytes a session after the handshake, {at_rest} at \
         rest, {most} while it sent, {after} afterwards, {received} its viewer; {} left when all were gone",
        p.held - engine,
    );
    assert!(connected <= AT_REST && at_rest <= AT_REST, "{io:?}: {connected}, {at_rest}");
    assert!(most > 2 * AT_REST, "this test measures nothing: {most}");
    assert!(after <= AT_REST, "{io:?}, shared {shared}: {after} after a stream");
    assert!(received <= RECEIVED, "{io:?}, shared {shared}: {received} after a stream received");
    assert!(p.held - engine < 32 * 1024, "{io:?}: {} kept", p.held - engine);
    assert_eq!(p.server.io_stats().timers, 0);
    assert_eq!(Pair::descriptors(), descriptors);
}

#[test]
fn a_quiet_session_takes_little_before_and_after_a_stream() {
    for io in [IoBackend::Epoll, IoBackend::Uring] {
        for shared in [true, false] {
            play(io, shared);
        }
    }
}
