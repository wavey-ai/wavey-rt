//! An I/O thread never waits for another thread, wherever the scheduler
//! happens to have stopped that thread.
//!
//! A signal stops an application thread at an arbitrary instruction, as a
//! scheduler does, and holds it there. Rounds that catch it half-way
//! through handing something to the I/O thread are the ones that matter:
//! with `std::sync::mpsc::sync_channel` the I/O thread then span in
//! `try_recv` (or slept on the channel's lock) until the application thread
//! ran again. Meanwhile datagrams arrive, and the I/O thread has to go on
//! taking passes to serve them.
#![cfg(unix)]

use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use wavey_rt::{Priority, Runtime};

/// The signal's handler and its two words serve one test at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
static FROZEN: AtomicUsize = AtomicUsize::new(0);
static THAW: AtomicBool = AtomicBool::new(false);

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

/// Threads stopped at once: each is another chance to catch one half-way.
const THREADS: usize = 8;

/// Runs `work` in a loop on `THREADS` threads and stops them all, wherever
/// they are, `rounds` times. While they are stopped the shard gets
/// datagrams, and has to complete passes. Returns the rounds in which it
/// did not.
fn rounds_that_stall_the_shard(
    rounds: usize,
    work: impl Fn(&Runtime) + Send + Sync + 'static,
) -> Vec<usize> {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    let handler = freeze as extern "C" fn(libc::c_int);
    // SAFETY: the handler only sleeps and touches atomics.
    let old = unsafe { libc::signal(libc::SIGUSR1, handler as libc::sighandler_t) };
    assert_ne!(old, libc::SIG_ERR);

    let rt = Arc::new(Runtime::bind("127.0.0.1:0".parse().unwrap(), 1).unwrap());
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let work = Arc::new(work);
    let threads: Vec<_> = (0..THREADS)
        .map(|_| {
            let (rt, stop, work) = (rt.clone(), stop.clone(), work.clone());
            let (tell, told) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                // SAFETY: always succeeds.
                tell.send(unsafe { libc::pthread_self() } as usize).unwrap();
                while !stop.load(SeqCst) {
                    work(&rt);
                }
            });
            (thread, told.recv().unwrap() as libc::pthread_t)
        })
        .collect();

    let mut stalled = Vec::new();
    for round in 0..rounds {
        THAW.store(false, SeqCst);
        for (_, id) in &threads {
            // SAFETY: the threads are joined below, so their ids are valid.
            assert_eq!(unsafe { libc::pthread_kill(*id, libc::SIGUSR1) }, 0);
        }
        wait_until("a thread never took the signal", || FROZEN.load(SeqCst) == THREADS);
        // Each datagram ends a sleep of the shard; three passes prove that
        // it got past the queue a stopped thread may be in the middle of.
        let deadline = Instant::now() + Duration::from_secs(1);
        'passes: for _ in 0..3 {
            let before = rt.stats().turns;
            peer.send_to(&[0], rt.local_addr()).unwrap();
            while rt.stats().turns == before {
                if Instant::now() > deadline {
                    stalled.push(round);
                    break 'passes;
                }
                std::thread::yield_now();
            }
        }
        THAW.store(true, SeqCst);
        wait_until("a thread never came back", || FROZEN.load(SeqCst) == 0);
        if stalled.len() == 3 {
            break; // enough to report
        }
    }
    stop.store(true, SeqCst);
    for (thread, _) in threads {
        thread.join().unwrap();
    }
    // SAFETY: puts the previous disposition back.
    unsafe { libc::signal(libc::SIGUSR1, old) };
    stalled
}

/// A sender stopped in the middle of `try_send_frame`.
#[test]
fn a_shard_does_not_wait_for_a_sender_stopped_half_way() {
    let stalled = rounds_that_stall_the_shard(2_000, |rt| {
        rt.try_send_frame(0, 1, 0, Priority::Audio, Vec::new());
        // A full queue refuses before there is anything to be half-way in.
        for _ in 0..10 {
            std::hint::spin_loop();
        }
    });
    assert!(
        stalled.is_empty(),
        "the I/O thread stood still for a second behind a stopped sender, first in rounds {stalled:?}"
    );
}

/// As above with payloads: their memory goes back to the heap of the
/// thread that allocated it, which a stopped thread may have locked.
#[test]
fn a_shard_does_not_wait_for_the_heap_a_payload_came_from() {
    for len in [200, 3_000] {
        let stalled = rounds_that_stall_the_shard(1_000, move |rt| {
            rt.try_send_frame(0, 1, 0, Priority::Audio, vec![0; len]);
            for _ in 0..10 {
                std::hint::spin_loop();
            }
        });
        assert!(
            stalled.is_empty(),
            "the I/O thread stood still for a second behind a stopped sender of {len} B, \
             first in rounds {stalled:?}"
        );
    }
}

/// A thread stopped anywhere in a call that waits for the shard's answer:
/// handing over the question, going to sleep, waking up.
#[test]
fn a_shard_does_not_wait_for_a_thread_it_answers() {
    let stalled = rounds_that_stall_the_shard(2_000, |rt| {
        assert!(rt.session_stats(0, 1).is_none());
    });
    assert!(
        stalled.is_empty(),
        "the I/O thread stood still for a second behind a stopped caller, first in rounds {stalled:?}"
    );
}
