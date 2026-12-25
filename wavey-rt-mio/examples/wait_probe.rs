//! What a wait costs the thread that waits, and how late it ends, for the
//! two kinds of [`Waiter`] (Linux).
//!
//! ```text
//! wait_probe [waits] [cpu of the waiting thread, cpu of the one that wakes it]
//! ```
//!
//! - `several`: a deadline every 2 ms and a wake every 100 µs, as in a server
//!   whose viewers report all the time. Most waits have their deadline in
//!   common with others.
//! - `moving`: the same wakes, and after each a new deadline 2 ms away: every
//!   wait has a deadline of its own, and none is reached.
//! - `paced`: nobody wakes the thread. Every wait ends at its own deadline,
//!   100 µs after the last.

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("wait_probe: Linux only");
}

#[cfg(target_os = "linux")]
mod linux {
    use mio::{Poll, Token, Waker};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use wavey_rt_mio::Waiter;

    const STEP: Duration = Duration::from_micros(100);
    const FAR: Duration = Duration::from_millis(2);

    fn pin(cpu: usize) {
        // SAFETY: an all-zero `cpu_set_t` is an empty set; the call gets a
        // valid one with its size.
        unsafe {
            let mut one: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_SET(cpu % libc::CPU_SETSIZE as usize, &mut one);
            libc::sched_setaffinity(0, std::mem::size_of_val(&one), &one);
        }
    }

    fn cpu_ns() -> u64 {
        // SAFETY: the call fills in the zeroed struct.
        let t = unsafe {
            let mut t: libc::timespec = std::mem::zeroed();
            libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t);
            t
        };
        t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
    }

    /// CPU per wait (ns), and the median and 99th percentile of how late the
    /// waits ended that a deadline ended (µs).
    fn run(kind: &str, keep: bool, waits: usize, cpus: (usize, usize)) -> (f64, [f64; 2]) {
        let mut poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        let mut waiter = if keep {
            Waiter::for_poll(&poll, 8)
        } else {
            Waiter::new(8)
        };
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            if kind != "paced" {
                sc.spawn(|| {
                    pin(cpus.1);
                    let mut next = Instant::now();
                    while !stop.load(Ordering::Relaxed) {
                        next += STEP;
                        while Instant::now() < next {
                            std::hint::spin_loop();
                        }
                        waker.wake().unwrap();
                    }
                });
            }
            pin(cpus.0);
            let mut late = Vec::with_capacity(waits);
            let mut now = Instant::now();
            let mut deadline = now + FAR;
            let cpu = cpu_ns();
            for _ in 0..waits {
                if kind == "moving" {
                    deadline = now + FAR;
                }
                let n = waiter.wait_until(&mut poll, now, Some(deadline)).unwrap();
                now = Instant::now();
                if n == 0 {
                    assert!(now >= deadline, "early");
                    late.push(now - deadline);
                }
                if now >= deadline {
                    deadline = now + if kind == "paced" { STEP } else { FAR };
                }
            }
            let cpu = cpu_ns() - cpu;
            stop.store(true, Ordering::Relaxed);
            late.sort_unstable();
            let at = |p: usize| {
                late.get(late.len() * p / 100)
                    .map_or(f64::NAN, |d| d.as_nanos() as f64 / 1e3)
            };
            (cpu as f64 / waits as f64, [at(50), at(99)])
        })
    }

    pub fn main() {
        let arg = |i, or| {
            std::env::args()
                .nth(i)
                .and_then(|a| a.parse().ok())
                .unwrap_or(or)
        };
        let (waits, cpus) = (arg(1, 20_000), (arg(2, 0), arg(3, 1)));
        for kind in ["several", "moving", "paced"] {
            // Turn and turn about, or the machine's mood would decide.
            let mut runs = [Vec::new(), Vec::new()];
            for i in 0..10 {
                let keep = i % 2 == (i / 2) % 2;
                runs[usize::from(keep)].push(run(kind, keep, waits / 5, cpus));
            }
            for (name, runs) in ["new", "for_poll"].iter().zip(&mut runs) {
                runs.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
                let (cpu, [p50, p99]) = runs[2];
                println!("{kind:8} {name:8} {cpu:6.0} ns of CPU per wait ({:.0} to {:.0}), late by {p50:.1} us (p99 {p99:.1})", runs[0].0, runs[4].0);
            }
        }
    }
}
