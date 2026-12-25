//! An I/O thread never waits for another thread, wherever the scheduler
//! happens to have stopped that thread.
//!
//! A signal stops application threads at an arbitrary instruction, as a
//! scheduler does, and holds them there. Rounds that catch one half-way
//! through something it shares with the I/O thread are the ones that matter:
//! a queue (`std::sync::mpsc::sync_channel` made the I/O thread spin in
//! `try_recv`, or sleep on the channel's lock), or a heap (glibc's `free` and
//! `malloc` take the lock of the heap, and one thread's memory was freed by
//! the other). Meanwhile the I/O thread has to go on.
#![cfg(all(unix, not(any(target_os = "illumos", target_os = "solaris"))))]

use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use wavey_rt::{FecMode, Priority, Runtime, SessionConfig};
use wavey_rt_mio::os::libc::lab as libc;

/// The signal's handler and its two words serve one test at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
static FROZEN: AtomicUsize = AtomicUsize::new(0);
static THAW: AtomicBool = AtomicBool::new(false);

/// glibc makes a limited number of heaps (version 2.44 one for each CPU) and
/// lets further threads share them. A stopped thread can then hold the I/O
/// thread's own heap, whatever is allocated where: nothing in this crate can
/// prevent that, so these tests, which run up to 80 threads, rule it out. Set
/// before `main`, because glibc looks once, when there are a few heaps.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[used]
#[link_section = ".init_array"]
static A_HEAP_FOR_EACH_THREAD: extern "C" fn() = {
    extern "C" fn set() {
        // SAFETY: only stores a number.
        unsafe { libc::mallopt(libc::M_ARENA_MAX, 4_096) };
    }
    set
};

/// Holds the thread it interrupts until the test lets it go.
extern "C" fn freeze(_: libc::c_int) {
    FROZEN.fetch_add(1, SeqCst);
    while !THAW.load(SeqCst) {
        let ms = libc::timespec {
            tv_sec: 0,
            tv_nsec: 200_000,
        };
        // SAFETY: nanosleep is async-signal-safe; `ms` is a valid timespec.
        unsafe { libc::nanosleep(&ms, std::ptr::null_mut()) };
    }
    FROZEN.fetch_sub(1, SeqCst);
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::yield_now();
    }
}

/// Runs `work` in a loop on `threads` threads (each has a number, and the
/// number of the call) and stops them all, wherever they are, `rounds`
/// times. Asserts that `stalled` never says so while they are stopped. (It
/// must not allocate or free then: it would wait for them itself.)
fn no_round_stalls(
    what: &str,
    threads: usize,
    rounds: usize,
    work: impl Fn(usize, u32) + Send + Sync + 'static,
    mut stalled: impl FnMut() -> bool,
) {
    let handler = freeze as extern "C" fn(libc::c_int);
    // SAFETY: the handler only sleeps and touches atomics.
    let old = unsafe { libc::signal(libc::SIGUSR1, handler as libc::sighandler_t) };
    assert_ne!(old, libc::SIG_ERR);

    let stop = Arc::new(AtomicBool::new(false));
    let work = Arc::new(work);
    let threads: Vec<_> = (0..threads)
        .map(|me| {
            let (stop, work) = (stop.clone(), work.clone());
            let (tell, told) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                // SAFETY: always succeeds.
                tell.send(unsafe { libc::pthread_self() }).unwrap();
                let mut call = 0u32;
                while !stop.load(SeqCst) {
                    work(me, call);
                    call = call.wrapping_add(1);
                    // A full queue refuses before there is anything to be
                    // half-way in.
                    for _ in 0..10 {
                        std::hint::spin_loop();
                    }
                }
            });
            (thread, told.recv().unwrap())
        })
        .collect();

    let mut bad = Vec::with_capacity(3);
    for round in 0..rounds {
        // Long enough to fill queues and send windows again.
        std::thread::sleep(Duration::from_micros(200 + round as u64 * 37 % 300));
        THAW.store(false, SeqCst);
        for (_, id) in &threads {
            // SAFETY: the threads are joined below, so their ids are valid.
            assert_eq!(unsafe { libc::pthread_kill(*id, libc::SIGUSR1) }, 0);
        }
        wait_until("a thread never took the signal", || {
            FROZEN.load(SeqCst) == threads.len()
        });
        if stalled() {
            bad.push(round);
        }
        THAW.store(true, SeqCst);
        wait_until("a thread never came back", || FROZEN.load(SeqCst) == 0);
        if bad.len() == 3 {
            break; // enough to report
        }
    }
    stop.store(true, SeqCst);
    for (thread, _) in threads {
        thread.join().unwrap();
    }
    // SAFETY: puts the previous disposition back.
    unsafe { libc::signal(libc::SIGUSR1, old) };
    assert!(
        bad.is_empty(),
        "{what}: the I/O thread waited for a stopped thread, first in rounds {bad:?}"
    );
}

/// `work` on `threads` threads, each another chance to catch one half-way,
/// against a runtime of one shard with one session (`work` gets its id),
/// whose peer never says a word. While they are stopped the shard gets
/// datagrams, and has to complete passes.
fn no_round_stalls_the_shard(
    what: &str,
    threads: usize,
    rounds: usize,
    work: impl Fn(&Runtime, u32) + Send + Sync + 'static,
) {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    let rt = Arc::new(Runtime::bind("127.0.0.1:0".parse().unwrap(), 1).unwrap());
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    let cfg = SessionConfig {
        latency_us: 20_000,
        fec_mode: FecMode::Off,
        ..SessionConfig::default()
    };
    let id = rt.add_session(0, silent.local_addr().unwrap(), cfg);
    assert_ne!(id, 0);
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let theirs = rt.clone();
    // Each datagram ends a sleep of the shard; three passes prove that it
    // got past the queue a stopped thread may be in the middle of.
    let stalled = || {
        let deadline = Instant::now() + Duration::from_secs(1);
        (0..3).any(|_| {
            let before = rt.stats().turns;
            peer.send_to(&[0], rt.local_addr()).unwrap();
            while rt.stats().turns == before {
                if Instant::now() > deadline {
                    return true;
                }
                std::thread::yield_now();
            }
            false
        })
    };
    no_round_stalls(what, threads, rounds, move |_, _| work(&theirs, id), stalled);
    assert_eq!(rt.stats().unkept_payloads, 0);
}

/// A sender stopped in the middle of `try_send_frame`.
#[test]
fn a_shard_does_not_wait_for_a_sender_stopped_half_way() {
    no_round_stalls_the_shard("empty frames", 8, 1_000, |rt, id| {
        rt.try_send_frame(0, id, 0, Priority::Audio, Vec::new());
    });
}

/// As above with payloads: their memory goes back to the heap of the thread
/// that allocated it, which a stopped thread may have locked. The large ones
/// fill the shard's 32 MiB budget.
#[test]
fn a_shard_does_not_wait_for_the_heap_a_payload_came_from() {
    for len in [200, 3_000, 20_000, 200_000] {
        no_round_stalls_the_shard(&format!("frames of {len} B"), 8, 700, move |rt, id| {
            rt.try_send_frame(0, id, 0, Priority::Audio, vec![1; len]);
        });
    }
}

/// More threads than are served at once by what keeps the payloads.
#[test]
fn a_shard_does_not_wait_for_any_of_a_crowd() {
    no_round_stalls_the_shard("frames of 300 B from 80 threads", 80, 1_000, |rt, id| {
        rt.try_send_frame(0, id, 0, Priority::Audio, vec![1; 300]);
    });
}

/// A thread stopped anywhere in a call that waits for the shard's answer:
/// handing over the question, going to sleep, waking up.
#[test]
fn a_shard_does_not_wait_for_a_thread_it_answers() {
    no_round_stalls_the_shard("questions", 8, 2_000, |rt, id| {
        assert!(rt.session_stats(0, id).is_some());
    });
}

/// The same with tasks that ask and mostly do not wait for the answer.
#[test]
fn a_shard_does_not_wait_for_a_task_that_gives_up() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    no_round_stalls_the_shard("questions given up", 8, 1_000, |rt, _| {
        let mut cx = Context::from_waker(Waker::noop());
        let mut stats = std::pin::pin!(rt.engine_stats_async(0));
        for _ in 0..3 {
            if let Poll::Ready(answer) = stats.as_mut().poll(&mut cx) {
                assert!(answer.is_some());
                return;
            }
        }
    });
}

/// These see from outside whether an I/O thread waits for a lock.
#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::fs::File;
    use std::os::unix::fs::FileExt;
    use wavey_rt::{ClientConfig, Listener, MediaLane, RuntimeConfig, Sender};

    /// The one thread of this process whose name begins with `name`: the
    /// file that shows the system call it is in.
    struct Thread(File);

    impl Thread {
        fn named(name: &str) -> Self {
            let tasks = std::fs::read_dir("/proc/self/task").unwrap();
            let named: Vec<_> = tasks
                .map(|t| t.unwrap().path())
                .filter(|t| {
                    std::fs::read_to_string(t.join("comm")).is_ok_and(|c| c.starts_with(name))
                })
                .collect();
            assert_eq!(named.len(), 1, "{name}: {named:?}");
            Self(File::open(named[0].join("syscall")).unwrap())
        }

        /// True while the thread is in the system call that waits for a
        /// lock. (An I/O thread sleeps in its poll.)
        fn in_futex(&self) -> bool {
            let mut text = [0; 32];
            let len = self.0.read_at(&mut text, 0).unwrap();
            let number = text[..len].split(|b| *b == b' ').next().unwrap();
            // Or "running", for a thread that is in none.
            let number = std::str::from_utf8(number).ok().and_then(|n| n.parse().ok());
            number == Some(libc::SYS_futex)
        }

        /// True if it is in there for longer than any thread that runs
        /// keeps a lock.
        fn waits_for_a_lock(&self) -> bool {
            std::thread::sleep(Duration::from_micros(300));
            self.in_futex()
                && (0..30).all(|_| {
                    std::thread::sleep(Duration::from_millis(5));
                    self.in_futex()
                })
        }
    }

    fn any() -> std::net::SocketAddr {
        "127.0.0.1:0".parse().unwrap()
    }

    /// Broadcasts to viewers that acknowledge them, and to one that never
    /// does, so that its send window fills and holds on to payloads.
    #[test]
    fn a_shard_does_not_wait_when_a_viewer_never_acknowledges() {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
        for (len, rounds) in [(3_000, 1_500), (20_000, 500)] {
            let mut config = RuntimeConfig::default();
            config.listen = Some(ClientConfig::default().to_session_config());
            let rt = Arc::new(Runtime::bind_with(any(), config).unwrap());
            let viewers: Vec<_> = (0..4)
                .map(|_| Sender::connect(rt.local_addr(), ClientConfig::default()).unwrap())
                .collect();
            let silent = UdpSocket::bind(any()).unwrap();
            let cfg = ClientConfig::default().to_session_config();
            rt.add_session(0, silent.local_addr().unwrap(), cfg);
            let shard = Thread::named("wavey-rt-shard-");
            let theirs = rt.clone();
            no_round_stalls(
                &format!("broadcasts of {len} B"),
                8,
                rounds,
                move |_, i| {
                    theirs.try_broadcast_frame(i, Priority::Audio, vec![1; len].into());
                },
                || shard.waits_for_a_lock(),
            );
            assert_eq!(rt.stats().unkept_payloads, 0);
            drop(viewers);
        }
    }

    /// Threads that share one [`Sender`], with a peer that takes the frames.
    #[test]
    fn a_senders_io_thread_does_not_wait_for_its_senders() {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
        for len in [200, 20_000, 100_000] {
            let cfg = ClientConfig::for_lane(MediaLane::Video4k, 60);
            let listener = Listener::bind(any(), cfg.clone()).unwrap();
            let sender = Arc::new(Sender::connect(listener.local_addr(), cfg).unwrap());
            let receiver = listener.accept().unwrap();
            let reader = std::thread::spawn(move || while receiver.recv_frame().is_ok() {});
            let io = Thread::named("wavey-rt-sender");
            let theirs = sender.clone();
            no_round_stalls(
                &format!("frames of {len} B"),
                6,
                700,
                move |_, _| {
                    let _ = theirs.send_video(vec![1; len], false);
                },
                || io.waits_for_a_lock(),
            );
            assert_eq!(sender.unkept_payloads(), 0);
            drop(listener);
            reader.join().unwrap();
        }
    }

    /// Threads that take frames from a listener's sessions and free them,
    /// or hand them back.
    #[test]
    fn a_listener_does_not_wait_for_its_readers() {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
        for (len, recycle) in [(300, false), (3_000, false), (20_000, false), (20_000, true)] {
            let cfg = ClientConfig::for_lane(MediaLane::Video4k, 60);
            let listener = Listener::bind(any(), cfg.clone()).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let mut receivers = Vec::new();
            let mut callers = Vec::new();
            for _ in 0..4 {
                let sender = Sender::connect(listener.local_addr(), cfg.clone()).unwrap();
                receivers.push(listener.accept().unwrap());
                let stop = stop.clone();
                callers.push(std::thread::spawn(move || {
                    while !stop.load(SeqCst) {
                        let _ = sender.send_video(vec![1; len], false);
                        std::thread::sleep(Duration::from_micros(20));
                    }
                }));
            }
            let io = Thread::named("wavey-rt-listen");
            let read = Arc::new(AtomicUsize::new(0));
            let count = read.clone();
            no_round_stalls(
                &format!("readers of {len} B, recycle: {recycle}"),
                8,
                1_000,
                move |me, i| {
                    let receiver = &receivers[(me + i as usize) % 4];
                    if let Some(frame) = receiver.try_recv_frame() {
                        assert_eq!(frame.payload.len(), len);
                        count.fetch_add(1, SeqCst);
                        if recycle {
                            receiver.recycle(frame.payload);
                        }
                    }
                },
                || io.waits_for_a_lock(),
            );
            stop.store(true, SeqCst);
            for caller in callers {
                caller.join().unwrap();
            }
            assert!(read.load(SeqCst) > 1_000, "{read:?} frames read");
        }
    }
}
