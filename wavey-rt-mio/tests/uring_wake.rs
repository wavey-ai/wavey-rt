//! No wake-up is lost: whoever queues work and then calls `Waker::wake` can
//! rely on the ring's thread looking at the queue after that, however the
//! two threads interleave. Prints `SKIP` and passes without io_uring.
#![cfg(target_os = "linux")]

use std::hint::spin_loop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::time::{Duration, Instant};

use wavey_rt_mio::uring::{Config, Event, Ring};

/// A cache line (two, for the prefetcher) of its own.
#[repr(align(128))]
struct Line(AtomicU64);

fn line() -> Line {
    Line(AtomicU64::new(0))
}

/// The moment to hit lies between the ring thread's "no wake is pending any
/// more" and its look at the queue. If the first is a plain store it can sit
/// in the core's store buffer while the queue is read already; a producer
/// that comes in between queues its work, finds a wake pending and leaves,
/// and the ring sleeps on queued work. By itself that window is a few
/// nanoseconds wide. Two things make it easy to hit here: the ring thread
/// first writes to lines that the producer's core holds, so that all its
/// later stores have to wait for them, and it tells the producer when.
///
/// Against the plain store this failed in 30 of 30 runs on a Zen 5 machine,
/// most within 15,000 rounds, and in none on a Zen 3 machine (where a test
/// that ran for minutes on two pinned cores lost one wake in 40,000).
#[test]
fn a_wake_after_queueing_is_never_lost() {
    let mut ring = match wavey_rt_mio::uring::probe() {
        Ok(_) => Ring::new(&Config::default()).unwrap(),
        Err(e) => return eprintln!("SKIP: {e}"),
    };
    const NAP: Duration = Duration::from_millis(500);
    const BUDGET: Duration = Duration::from_secs(4);
    let waker = ring.waker().unwrap();
    ring.submit().unwrap();
    // The queue is a counter: item `n` is in it when `queued` >= n.
    let (queued, woken, taken, looking) = (line(), line(), line(), line());
    let slow: Vec<Line> = (0..100).map(|_| line()).collect();
    let (done, stop) = (AtomicBool::new(false), AtomicBool::new(false));

    let (rounds, lost) = std::thread::scope(|s| {
        let producer = s.spawn(|| {
            let until = |cond: &dyn Fn() -> bool| {
                while !cond() && !stop.load(Relaxed) {
                    spin_loop();
                }
            };
            let (t0, mut n) = (Instant::now(), 0);
            while t0.elapsed() < BUDGET && !stop.load(Relaxed) {
                slow.iter().for_each(|l| l.0.store(n, Relaxed));
                let look = looking.0.load(Acquire);
                for _ in 0..2 {
                    n += 1;
                    queued.0.store(n, Release);
                    waker.wake();
                    woken.0.store(n, Release);
                    // The second one: just when the ring takes the first.
                    until(&|| looking.0.load(Acquire) != look || taken.0.load(Acquire) >= n);
                    (0..n / 2 % 16).for_each(|_| spin_loop());
                }
                until(&|| taken.0.load(Acquire) >= n);
            }
            done.store(true, Release);
            waker.wake();
            n / 2
        });
        let (mut turn, mut seen, mut lost) = (0, 0, None);
        while !done.load(Acquire) && lost.is_none() {
            // Looks without sleeping (a sleeper would be woken on the
            // producer's own core, where nothing can go wrong), for a while.
            let t0 = Instant::now();
            while ring.submit().unwrap() == 0 && t0.elapsed() < NAP {
                spin_loop();
            }
            // Lost is what was queued and woken for before a whole nap that
            // nothing ended.
            let due = woken.0.load(Acquire);
            if ring.ready() == 0
                && ring.submit_and_wait(1, Some(NAP)).unwrap() == 0
                && due > seen
            {
                lost = Some((seen, due));
            }
            turn += 1;
            looking.0.store(turn, Release);
            let some = [0, 20, 40, 100][turn as usize % 4];
            slow[..some].iter().for_each(|l| l.0.store(turn, Relaxed));
            let mut cq = ring.completions();
            while let Some(ev) = cq.next() {
                assert!(matches!(ev, Event::Wake), "{ev:?}");
            }
            seen = queued.0.load(Acquire);
            drop(cq);
            taken.0.store(seen, Release);
        }
        stop.store(true, Relaxed);
        (producer.join().unwrap(), lost)
    });
    eprintln!("{rounds} rounds, {} writes for {} wakes", waker.writes(), woken.0.load(Relaxed));
    assert_eq!(lost, None, "in round {rounds}: (taken, queued and woken for)");
}
