//! Worker threads that I/O threads hand jobs to without ever waiting.
//!
//! A worker with nothing to do parks, and says so in a flag of its own
//! first. An I/O thread queues its job, then looks for a raised flag, takes
//! it down and unparks that worker: no lock on its side, whatever the
//! workers are doing. No job is left lying: both sides write (the job, the
//! flag), pass a full fence and read (the flag, the queue), so either the
//! I/O thread sees the flag or the worker's second look sees the job. A
//! worker that takes a job and sees another behind it wakes a colleague.

use crate::queue::{bounded, Receiver, Sender};
use std::sync::atomic::{fence, AtomicBool, Ordering};
use std::sync::mpsc::TrySendError;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, Thread};

/// The I/O side. The threads end when it is dropped.
pub(crate) struct Jobs<J> {
    queue: Sender<J>,
    crew: Arc<Crew<J>>,
}

struct Crew<J> {
    /// Only workers lock it, for as long as taking a job takes.
    queue: Mutex<Receiver<J>>,
    seats: Box<[Seat]>,
    closed: AtomicBool,
}

/// One worker thread.
struct Seat {
    /// Up while the worker sleeps or is about to; who takes it down unparks
    /// the worker.
    asleep: AtomicBool,
    thread: OnceLock<Thread>,
}

impl<J: Send + 'static> Jobs<J> {
    /// Starts `threads` workers (at least one) that run `begin` once and
    /// `work` on each job, behind a queue of `capacity` jobs (rounded up to a
    /// power of two).
    pub(crate) fn spawn(
        name: &str,
        threads: usize,
        capacity: usize,
        begin: fn(),
        work: fn(J),
    ) -> std::io::Result<Self> {
        let (jobs, seats) = Self::new(threads, capacity);
        for seat in 0..seats {
            let crew = Arc::clone(&jobs.crew);
            thread::Builder::new()
                .name(format!("{name}-{seat}"))
                .spawn(move || {
                    begin();
                    crew.run(seat, work);
                })?;
        }
        Ok(jobs)
    }
}

impl<J> Jobs<J> {
    fn new(threads: usize, capacity: usize) -> (Self, usize) {
        let (queue, jobs) = bounded(capacity);
        let crew = Crew {
            queue: Mutex::new(jobs),
            seats: (0..threads.max(1))
                .map(|_| Seat {
                    asleep: AtomicBool::new(false),
                    thread: OnceLock::new(),
                })
                .collect(),
            closed: AtomicBool::new(false),
        };
        let seats = crew.seats.len();
        let crew = Arc::new(crew);
        (Self { queue, crew }, seats)
    }

    /// Queues `job` and sees to it that a worker is awake for it. Never
    /// waits: when the queue is full the job comes back.
    pub(crate) fn submit(&self, job: J) -> Result<(), TrySendError<J>> {
        self.queue.try_send(job)?;
        self.crew.wake_one();
        Ok(())
    }

    /// Jobs the queue holds at most.
    pub(crate) fn capacity(&self) -> usize {
        self.queue.capacity()
    }
}

impl<J> Drop for Jobs<J> {
    fn drop(&mut self) {
        self.crew.closed.store(true, Ordering::SeqCst);
        while self.crew.wake_one() {}
    }
}

impl<J> Crew<J> {
    fn run(&self, seat: usize, work: fn(J)) {
        let seat = &self.seats[seat];
        let _ = seat.thread.set(thread::current());
        while let Some(job) = self.next(seat) {
            work(job);
        }
    }

    /// The next job, however long it takes to come; `None` at the end.
    fn next(&self, seat: &Seat) -> Option<J> {
        loop {
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            if let Some(job) = self.take() {
                return Some(job);
            }
            seat.asleep.store(true, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            if self.closed.load(Ordering::Relaxed) || self.has_job() {
                seat.asleep.store(false, Ordering::SeqCst);
                continue;
            }
            while seat.asleep.load(Ordering::Acquire) {
                thread::park();
            }
        }
    }

    fn take(&self) -> Option<J> {
        let (job, more) = {
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            (queue.try_recv()?, !queue.is_empty())
        };
        if more {
            self.wake_one();
        }
        Some(job)
    }

    fn has_job(&self) -> bool {
        let queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        !queue.is_empty()
    }

    /// Wakes one worker, if one sleeps.
    fn wake_one(&self) -> bool {
        fence(Ordering::SeqCst);
        for seat in &self.seats {
            // The plain load first: a worker that is awake costs no write.
            if seat.asleep.load(Ordering::Relaxed) && seat.asleep.swap(false, Ordering::SeqCst) {
                if let Some(thread) = seat.thread.get() {
                    thread.unpark();
                }
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_micros(50));
        }
    }

    /// Jobs from four threads to three workers that go to sleep between
    /// them: each is done once, without a further one to push it along.
    #[test]
    fn every_job_is_done_once_however_often_the_workers_sleep() {
        const EACH: usize = if cfg!(miri) { 20 } else { 3_000 };
        let done: Arc<Vec<AtomicUsize>> =
            Arc::new((0..4 * EACH).map(|_| AtomicUsize::new(0)).collect());
        type Job = (usize, Arc<Vec<AtomicUsize>>);
        let jobs = Jobs::<Job>::spawn("jobs-test", 3, 8, || (), |(at, done)| {
            done[at].fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        thread::scope(|s| {
            for who in 0..4 {
                let (jobs, done) = (&jobs, &done);
                s.spawn(move || {
                    for i in 0..EACH {
                        let at = who * EACH + i;
                        let mut job = (at, done.clone());
                        while let Err(TrySendError::Full(back)) = jobs.submit(job) {
                            job = back;
                            thread::yield_now();
                        }
                        if i % 3 == who % 3 {
                            // Alone: nobody else's job follows this one.
                            wait_until("a job was left lying", || {
                                done[at].load(Ordering::SeqCst) == 1
                            });
                        }
                    }
                });
            }
        });
        wait_until("a job was left lying", || {
            done.iter().all(|n| n.load(Ordering::SeqCst) == 1)
        });
        // The threads end with the handle.
        let crew = Arc::downgrade(&jobs.crew);
        drop(jobs);
        wait_until("a worker outlived the pool", || crew.strong_count() == 0);
    }
}
