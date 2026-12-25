//! `server-tokio-local`: server-mio whose shards wait on tokio, one
//! current-thread runtime each, instead of on their own epoll loop. All else
//! is server-mio's: the turns of a shard (`SocketShard`), its connected
//! sockets, ingest and join threads, options and statistics. What this server
//! costs more than server-mio is what waiting on tokio costs.
//!
//! tokio is used as cheaply as its public interface allows, or the comparison
//! would be won by a straw man:
//!
//! - The shard is one task, the runtime's `block_on` future. A socket has no
//!   task of its own: its waker notes the viewer's number and wakes the shard
//!   (a task per socket costs a trip through the scheduler for each).
//! - Every turn of the shard is one `epoll_wait`, as in server-mio, and
//!   readiness is cleared before the shard reads the socket, not by an extra
//!   `recvmmsg` that ends in EAGAIN.
//! - The deadline is a `timerfd`, set again only when the deadline moves
//!   (every 2 ms), because tokio's own timers count whole milliseconds and
//!   the shard's sweep would come up to 1 ms late. tokio's time driver is off.
//! - Another thread wakes the shard through the task's waker: one eventfd
//!   write, and none if the shard has not gone to sleep yet.

use crate::fanout_bench::{OtherWait, ShardCtx, ShardOut, SocketShard, TaskWaker};
use std::cell::RefCell;
use std::future::poll_fn;
use std::io;
use std::net::UdpSocket;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;

pub const WAIT: OtherWait = OtherWait { name: "rust-tokio-local", datapath: "tokio-local", shard };

/// As many events a turn as server-mio's `Waiter` takes.
const EVENTS: usize = 256;

fn shard(cx: ShardCtx, wake: TaskWaker) -> ShardOut {
    let rt = tokio::runtime::Builder::new_current_thread().enable_io().max_io_events_per_tick(EVENTS).build().expect("tokio runtime");
    // Without the budget by which tokio has a task give way to others after
    // 128 operations: there are no others, and the shard re-arms up to
    // `EVENTS` sockets a turn.
    rt.block_on(tokio::task::unconstrained(shard_loop(cx, wake)))
}

async fn shard_loop(cx: ShardCtx, wake: TaskWaker) -> ShardOut {
    let this = poll_fn(|cx| Poll::Ready(cx.waker().clone())).await;
    let _ = wake.set(this.clone());
    let mut wakers: Vec<Waker> = Vec::new();
    let waker = |k| Waker::from(Arc::new(Source { k, shard: this.clone() }));
    let mut shard = SocketShard::open(cx, |k, sock| {
        let sock = watch(sock).expect("register");
        wakers.push(waker(k));
        arm(&sock, &wakers[k]);
        sock
    });
    let timer_k = wakers.len();
    let mut timer = Timer::new(waker(timer_k)).expect("timerfd");
    let (mut ready, mut turns) = (Vec::with_capacity(EVENTS), 0);

    while let Some(wait_us) = shard.next_wait_us() {
        if wait_us == 0 {
            // One look at epoll, without waiting.
            tokio::task::yield_now().await;
        } else {
            timer.set(shard.deadline_us(), wait_us);
            woken().await;
        }
        turns += 1;
        READY.with_borrow_mut(|r| std::mem::swap(r, &mut ready));
        for &k in &ready {
            if k == timer_k {
                timer.fired();
            } else {
                arm(&shard.socks[k], &wakers[k]);
            }
        }
        shard.turn(ready.drain(..).filter(|&k| k != timer_k));
    }
    shard.close(turns + timer.sets)
}

/// Has tokio tell when `sock` can be read, and when it holds an error. epoll
/// names both, and server-mio reads the socket for either, which takes the
/// error off it. tokio wakes a reader for data only, so a refused datagram
/// would fail the next send; with this option the kernel reports an error as
/// urgent data too, and that counts as readable.
fn watch(sock: UdpSocket) -> io::Result<AsyncFd<UdpSocket>> {
    let on: libc::c_int = 1;
    // SAFETY: a live socket, and an `int` of the size given.
    let rc = unsafe { libc::setsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SELECT_ERR_QUEUE, (&raw const on).cast(), size_of_val(&on) as _) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the `AsyncFd` owns the socket and nothing replaces it.
    Ok(unsafe { AsyncFd::register_with_interest(sock, Interest::READABLE | Interest::PRIORITY) }?)
}

/// Until something wakes this task: a source, or a thread with work for it.
async fn woken() {
    let mut asleep = false;
    poll_fn(|_| if std::mem::replace(&mut asleep, true) { Poll::Ready(()) } else { Poll::Pending }).await;
}

thread_local! {
    /// The sources that became ready since the shard's last turn. tokio calls
    /// a source's waker from the I/O driver, which runs on the thread that
    /// runs `block_on`: the shard's own.
    static READY: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// Something the shard waits for: viewer `k`'s socket, or the timer.
struct Source {
    k: usize,
    shard: Waker,
}

impl Wake for Source {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let first = READY.with_borrow_mut(|r| {
            r.push(self.k);
            r.len() == 1
        });
        if first {
            self.shard.wake_by_ref();
        }
    }
}

/// Clears what tokio has noted of `fd`'s readiness and leaves `waker` for the
/// next event. Call it before reading: what arrives later is a new event.
#[inline]
fn arm<T: AsRawFd>(fd: &AsyncFd<T>, waker: &Waker) {
    let mut cx = Context::from_waker(waker);
    while let Poll::Ready(guard) = fd.poll_read_ready(&mut cx) {
        guard.expect("the runtime is running").clear_ready();
    }
}

/// The shard's deadline as a kernel timer.
struct Timer {
    fd: AsyncFd<OwnedFd>,
    waker: Waker,
    /// The deadline it is set to (0: none).
    set_for_us: u64,
    /// `timerfd_settime` calls.
    sets: u64,
}

impl Timer {
    fn new(waker: Waker) -> io::Result<Self> {
        // SAFETY: a system call without pointers.
        let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: the `AsyncFd` owns the timer and nothing replaces it.
        let fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?;
        arm(&fd, &waker);
        Ok(Self { fd, waker, set_for_us: 0, sets: 0 })
    }

    /// Fires in `wait_us`, at `deadline_us` on the shard's clock.
    #[inline]
    fn set(&mut self, deadline_us: u64, wait_us: u64) {
        if self.set_for_us == deadline_us {
            return;
        }
        self.set_for_us = deadline_us;
        self.sets += 1;
        let it = libc::itimerspec {
            it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
            it_value: libc::timespec { tv_sec: (wait_us / 1_000_000) as _, tv_nsec: (wait_us % 1_000_000 * 1_000) as _ },
        };
        // SAFETY: a live timer descriptor and a valid `itimerspec`.
        let rc = unsafe { libc::timerfd_settime(self.fd.as_raw_fd(), 0, &it, std::ptr::null_mut()) };
        assert_eq!(rc, 0, "timerfd_settime: {}", io::Error::last_os_error());
    }

    /// Setting the timer again also takes back that it expired, so it is
    /// never read.
    fn fired(&mut self) {
        self.set_for_us = 0;
        arm(&self.fd, &self.waker);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fanout_bench::tests::*;
    use crate::run_server_tokio_local;
    use std::time::{Duration, Instant};

    #[test]
    fn server_tokio_local_delivers_every_frame_over_loopback() {
        let lab = Lab::default();
        let out = run_lab(&lab, run_server_tokio_local, "");
        assert_eq!(jstr(&out.server, "impl"), "rust-tokio-local");
        assert_eq!(jstr(&out.server, "datapath"), "tokio-local");
        assert_delivered(&out, &lab);
        // A wait each turn, 500 deadlines a second and shard at most, and at
        // least a send per frame and viewer.
        let (calls, turns) = (jnum(&out.server, "syscalls"), jnum(&out.server, "turns"));
        assert!(turns > 0.0 && calls >= turns + (lab.viewers as u64 * lab.fps * lab.secs) as f64 * 0.9, "{}", out.server);
    }

    /// server-mio's options are this server's too.
    #[test]
    fn server_tokio_local_takes_the_options_of_server_mio() {
        let lab = Lab::default();
        for mode in ["contiguous", "striped", "split", "dealt"] {
            let out = run_lab(&lab, run_server_tokio_local, &format!("--shard-mode {mode} --serve-stats 1 --pin 1"));
            assert_eq!(jstr(&out.server, "shard_mode"), mode);
            assert_delivered(&out, &lab);
            assert!(jnum(&out.server, "fan_batches") > 0.0 && out.server.contains("\"pinned_cpus\":["), "{}", out.server);
        }
    }

    /// The requests of a viewer that re-keys come in on a socket that has been
    /// read before: it must have been armed again. The join threads' answers
    /// come in through the task's waker.
    #[test]
    fn server_tokio_local_rekeys_churning_viewers_and_keeps_the_steady_ones() {
        let lab = Lab { viewers: 16, churn: 8, secs: 3, ..Lab::default() };
        for extra in ["", "--join-workers 0"] {
            let out = run_lab(&lab, run_server_tokio_local, extra);
            assert_delivered(&out, &lab);
            assert!(jnum(&out.server, "churn_handshakes") > 0.0, "{}", out.server);
            assert!(jnum(&out.aud, "churn_joins") > 0.0, "{}", out.aud);
            assert_eq!(jnum(&out.server, "joins_refused"), 0.0, "{}", out.server);
        }
    }

    fn on_tokio<T>(f: impl AsyncFnOnce(Waker) -> T) -> T {
        let rt = tokio::runtime::Builder::new_current_thread().enable_io().build().unwrap();
        rt.block_on(async { f(poll_fn(|cx| Poll::Ready(cx.waker().clone())).await).await })
    }

    /// Never early, and not on tokio's own grid of whole milliseconds.
    #[test]
    fn the_deadline_is_kept_to_a_fraction_of_a_millisecond() {
        on_tokio(async |this| {
            let mut timer = Timer::new(Waker::from(Arc::new(Source { k: 7, shard: this }))).unwrap();
            let mut best = Duration::MAX;
            for i in 1..=50 {
                let t = Instant::now();
                timer.set(i, 1_250);
                woken().await;
                best = best.min(t.elapsed());
                assert!(t.elapsed() >= Duration::from_micros(1_250), "{:?}", t.elapsed());
                assert_eq!(READY.take(), [7]);
                timer.fired();
            }
            assert!(best < Duration::from_micros(1_500), "the best of 50: {best:?}");
            assert_eq!(timer.sets, 50);
        });
    }

    /// Woken before the deadline, the shard waits for the same one again: the
    /// timer still runs and is not set a second time.
    #[test]
    fn a_deadline_that_stays_is_set_once() {
        on_tokio(async |this| {
            let mut timer = Timer::new(Waker::from(Arc::new(Source { k: 7, shard: this.clone() }))).unwrap();
            let t = Instant::now();
            timer.set(20_000, 20_000);
            this.wake_by_ref();
            woken().await;
            assert_eq!(READY.take(), []);
            timer.set(20_000, 19_000);
            woken().await;
            assert_eq!(READY.take(), [7]);
            assert!(t.elapsed() >= Duration::from_millis(20));
            assert_eq!(timer.sets, 1);
        });
    }

    /// A viewer that was not there yet, or has left: the refusal wakes the
    /// shard, whose read takes it, and the next send goes out.
    #[test]
    fn a_refused_datagram_costs_no_later_send() {
        on_tokio(async |this| {
            let gone = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            sock.set_nonblocking(true).unwrap();
            sock.connect(gone).unwrap();
            let (sock, waker) = (watch(sock).unwrap(), Waker::from(Arc::new(Source { k: 3, shard: this.clone() })));
            arm(&sock, &waker);
            let mut timer = Timer::new(Waker::from(Arc::new(Source { k: 7, shard: this }))).unwrap();
            for i in 1..=3 {
                timer.set(i, 2_000_000);
                sock.get_ref().send(b"x").unwrap();
                woken().await;
                assert_eq!(READY.take(), [3], "not the deadline");
                arm(&sock, &waker);
                let read = |b: &mut [u8]| sock.get_ref().recv(b).unwrap_err().kind();
                assert_eq!(read(&mut [0; 8]), io::ErrorKind::ConnectionRefused);
                assert_eq!(read(&mut [0; 8]), io::ErrorKind::WouldBlock);
            }
        });
    }

    /// Another thread wakes the shard, asleep or not yet.
    #[test]
    fn a_wake_from_another_thread_is_not_lost() {
        on_tokio(async |this| {
            for early in [true, false] {
                let w = this.clone();
                let t = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(if early { 0 } else { 50 }));
                    w.wake();
                });
                if early {
                    while !t.is_finished() {}
                }
                woken().await;
            }
        });
    }
}
