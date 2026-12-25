//! Both pollers against the same demands: the system's own, and the one on
//! `poll(2)`.

use super::{source, Interest};
use std::io;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const NOW: Option<Duration> = Some(Duration::ZERO);
const LONG: Option<Duration> = Some(Duration::from_secs(20));
const BOTH: Interest = Interest(3);

fn socket() -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.connect(socket.local_addr().unwrap()).unwrap();
    socket.set_nonblocking(true).unwrap();
    socket
}

/// Sends a datagram, and returns when it is there: loopback delivers later on
/// Apple's systems and the BSDs.
fn deliver(socket: &UdpSocket) {
    socket.send(&[1]).unwrap();
    let start = Instant::now();
    while socket.peek(&mut [0; 16]).is_err() {
        assert!(Some(start.elapsed()) < LONG);
        std::thread::yield_now();
    }
}

/// Reads the `n` datagrams that were sent, and that there are no more.
fn drain(socket: &UdpSocket, n: usize) {
    let (mut read, start) = (0, Instant::now());
    loop {
        match socket.recv(&mut [0; 16]) {
            Ok(_) => read += 1,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                assert!(Some(start.elapsed()) < LONG);
                if read >= n {
                    break;
                }
                std::thread::yield_now();
            }
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(read, n);
}

/// `(token, readable, writable)`, by token.
fn seen(events: impl Iterator<Item = (usize, bool, bool)>) -> Vec<(usize, bool, bool)> {
    let mut seen: Vec<_> = events.collect();
    seen.sort_unstable();
    seen.dedup();
    seen
}

macro_rules! demands {
    ($name:ident, $poller:path, edge: $edge:expr) => {
        mod $name {
            use super::*;
            use $poller as sys;

            struct Bench {
                poll: sys::Handle,
                list: sys::List,
            }

            impl Bench {
                fn new() -> Self {
                    Self {
                        poll: sys::create().unwrap(),
                        list: sys::List::with_capacity(16),
                    }
                }
                fn at(&self) -> sys::Ref<'_> {
                    sys::borrow(&self.poll)
                }
                fn add(&self, socket: &UdpSocket, token: usize, interest: Interest) -> sys::Place {
                    sys::add(self.at(), source(socket), token, interest).unwrap()
                }
                fn wait(&mut self, timeout: Option<Duration>) -> Vec<(usize, bool, bool)> {
                    sys::wait(sys::borrow(&self.poll), &mut self.list, timeout).unwrap();
                    self.seen()
                }
                fn wait_exactly(&mut self, t: Option<Duration>) -> Vec<(usize, bool, bool)> {
                    sys::wait_exactly(sys::borrow(&self.poll), &mut self.list, t)
                        .1
                        .unwrap();
                    self.seen()
                }
                fn seen(&self) -> Vec<(usize, bool, bool)> {
                    let events = self.list.iter().map(sys::event);
                    seen(
                        events
                            .map(|(token, what)| (token.0, what.is_readable(), what.is_writable())),
                    )
                }
            }

            #[test]
            fn a_wait_lasts_as_long_as_asked() {
                let mut b = Bench::new();
                for us in [0, 1, 300, 1000, 1001, 2500] {
                    let time = Duration::from_micros(us);
                    let start = Instant::now();
                    assert!(b.wait(Some(time)).is_empty());
                    assert!(start.elapsed() >= time);
                    let start = Instant::now();
                    assert!(b.wait_exactly(Some(time)).is_empty());
                    assert!(start.elapsed() >= time);
                }
            }

            #[test]
            fn a_datagram_is_reported() {
                let (mut b, s) = (Bench::new(), socket());
                let place = b.add(&s, 7, Interest::READABLE);
                assert!(b.wait(NOW).is_empty());
                s.send(&[1]).unwrap();
                assert_eq!(b.wait(LONG), [(7, true, false)]);
                // Read or not, it is news once.
                let again = if $edge {
                    vec![]
                } else {
                    vec![(7, true, false)]
                };
                assert_eq!(b.wait(NOW), again);
                assert_eq!(b.wait_exactly(NOW), again);
                // The next one is news again.
                s.send(&[1]).unwrap();
                assert_eq!(b.wait_exactly(LONG), [(7, true, false)]);
                drain(&s, 2);
                assert!(b.wait(NOW).is_empty());
                s.send(&[1]).unwrap();
                assert_eq!(b.wait(None), [(7, true, false)]);
                drain(&s, 1);
                s.send(&[1]).unwrap();
                assert_eq!(b.wait_exactly(None), [(7, true, false)]);
                sys::keep(place);
            }

            #[test]
            fn what_is_there_at_registration_is_reported() {
                let (mut b, s) = (Bench::new(), socket());
                s.send(&[1]).unwrap();
                let _place = b.add(&s, 1, Interest::READABLE);
                assert_eq!(b.wait(LONG), [(1, true, false)]);
            }

            #[test]
            fn room_in_the_send_buffer_is_reported_when_asked_for() {
                let (mut b, s) = (Bench::new(), socket());
                let _place = b.add(&s, 1, Interest::READABLE);
                assert!(b.wait(NOW).is_empty());
                sys::change(b.at(), source(&s), 2, BOTH).unwrap();
                assert_eq!(b.wait(LONG), [(2, false, true)]);
                // Asked for anew, it is reported anew, as `flush_pending`
                // needs it.
                sys::change(b.at(), source(&s), 3, BOTH).unwrap();
                assert_eq!(b.wait(LONG), [(3, false, true)]);
                sys::change(b.at(), source(&s), 4, Interest::READABLE).unwrap();
                assert!(b.wait(NOW).is_empty());
                s.send(&[1]).unwrap();
                assert_eq!(b.wait(LONG), [(4, true, false)]);
                sys::change(b.at(), source(&s), 5, Interest::WRITABLE).unwrap();
                assert_eq!(b.wait(LONG), [(5, false, true)]);
            }

            #[test]
            fn a_socket_leaves() {
                let (mut b, s, t) = (Bench::new(), socket(), socket());
                let place = b.add(&s, 1, Interest::READABLE);
                assert!(
                    sys::add(b.at(), source(&s), 1, Interest::READABLE).is_err()
                        || !cfg!(target_os = "linux")
                );
                sys::remove(b.at(), source(&s)).unwrap();
                sys::keep(place);
                s.send(&[1]).unwrap();
                assert!(b.wait(NOW).is_empty());
                // Again, and by being closed with an event pending.
                let place = b.add(&t, 2, Interest::READABLE);
                t.send(&[1]).unwrap();
                assert_eq!(b.wait(LONG), [(2, true, false)]);
                t.send(&[1]).unwrap();
                #[allow(dropping_copy_types)]
                drop(place);
                drop(t);
                assert!(b.wait(NOW).is_empty());
                let place = b.add(&s, 3, Interest::READABLE);
                assert_eq!(b.wait(LONG), [(3, true, false)]);
                sys::keep(place);
            }

            #[test]
            fn a_wake_is_reported_once() {
                let mut b = Bench::new();
                let (one, two) = {
                    let new = |token| sys::Waker::new(b.at(), token).unwrap();
                    (new(1), new(2))
                };
                assert!(b.wait(NOW).is_empty());
                for _ in 0..3 {
                    one.wake().unwrap();
                    assert_eq!(b.wait(LONG), [(1, true, false)]);
                    assert!(b.wait(NOW).is_empty());
                    two.wake().unwrap();
                    two.wake().unwrap();
                    assert_eq!(b.wait_exactly(LONG), [(2, true, false)]);
                    assert!(b.wait_exactly(NOW).is_empty());
                }
                one.wake().unwrap();
                two.wake().unwrap();
                assert_eq!(b.wait(LONG), [(1, true, false), (2, true, false)]);
                assert!(b.wait(NOW).is_empty());
            }

            #[test]
            fn a_second_handle_is_the_same_poll() {
                let (mut b, s) = (Bench::new(), socket());
                let other = sys::duplicate(b.at()).unwrap();
                let place = sys::add(sys::borrow(&other), source(&s), 1, Interest::READABLE);
                sys::keep(place.unwrap());
                let waker = sys::Waker::new(sys::borrow(&other), 2).unwrap();
                drop(other);
                deliver(&s);
                waker.wake().unwrap();
                assert_eq!(b.wait(LONG), [(1, true, false), (2, true, false)]);
                sys::remove(b.at(), source(&s)).unwrap();
            }

            /// What finds no room is reported by the next waits, and nothing
            /// is starved by what comes first.
            #[test]
            fn events_beyond_the_room_come_later() {
                let mut b = Bench::new();
                b.list = sys::List::with_capacity(2);
                let sockets: Vec<_> = (0..7).map(|_| socket()).collect();
                let places: Vec<_> = sockets
                    .iter()
                    .enumerate()
                    .map(|(i, s)| b.add(s, i, Interest::READABLE))
                    .collect();
                let waker = sys::Waker::new(b.at(), 7).unwrap();
                sockets.iter().for_each(deliver);
                waker.wake().unwrap();
                let mut missing: Vec<_> = (0..8).collect();
                let mut waits = 0;
                while !missing.is_empty() {
                    let some = b.wait(LONG);
                    assert!((1..=2).contains(&some.len()));
                    missing.retain(|token| !some.contains(&(*token, true, false)));
                    waits += 1;
                }
                assert!(waits <= 5, "{waits}");
                places.into_iter().for_each(sys::keep);
            }

            /// A wake is never lost, however it falls: each one here is only
            /// sent when the one before has been reported.
            #[test]
            fn no_wake_is_lost() {
                const ROUNDS: u32 = 20_000;
                let mut b = Bench::new();
                let waker = sys::Waker::new(b.at(), 1).unwrap();
                let reported = AtomicU32::new(0);
                std::thread::scope(|s| {
                    s.spawn(|| {
                        for round in 0..ROUNDS {
                            while reported.load(Ordering::Acquire) != round {
                                std::hint::spin_loop();
                                if round % 64 == 0 {
                                    std::thread::yield_now();
                                }
                            }
                            waker.wake().unwrap();
                        }
                    });
                    for round in 0..ROUNDS {
                        let events = if round % 2 == 0 {
                            b.wait(LONG)
                        } else {
                            b.wait_exactly(LONG)
                        };
                        assert_eq!(events, [(1, true, false)], "round {round}");
                        reported.store(round + 1, Ordering::Release);
                    }
                });
                assert!(b.wait(NOW).is_empty());
            }

            /// Wakes without waiting for the answer: after the last, there is
            /// a report that comes with everything done before it.
            #[test]
            fn a_report_comes_with_what_was_done_before_the_wake() {
                const WORK: u32 = 40_000;
                let mut b = Bench::new();
                let waker = sys::Waker::new(b.at(), 1).unwrap();
                let done = AtomicU32::new(0);
                std::thread::scope(|s| {
                    for _ in 0..2 {
                        s.spawn(|| {
                            for _ in 0..WORK / 2 {
                                done.fetch_add(1, Ordering::Relaxed);
                                waker.wake().unwrap();
                            }
                        });
                    }
                    while done.load(Ordering::Relaxed) != WORK {
                        assert_eq!(b.wait(LONG), [(1, true, false)]);
                    }
                });
            }

            /// A socket that is registered or changed while the poll waits is
            /// reported by that wait.
            #[test]
            fn a_wait_sees_a_socket_that_joins() {
                let (mut b, s) = (Bench::new(), socket());
                s.send(&[1]).unwrap();
                let other = sys::duplicate(b.at()).unwrap();
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        std::thread::sleep(Duration::from_millis(20));
                        let place =
                            sys::add(sys::borrow(&other), source(&s), 1, Interest::READABLE);
                        sys::keep(place.unwrap());
                    });
                    assert_eq!(b.wait(LONG), [(1, true, false)]);
                });
            }
        }
    };
}

demands!(portable, super::super::scan, edge: false);
#[cfg(not(any(wavey_rt_scan, windows, target_os = "illumos", target_os = "solaris")))]
demands!(kernel, super::super::imp, edge: true);

/// `epoll_wait` alone, for kernels without `epoll_pwait2`.
#[cfg(all(any(target_os = "linux", target_os = "android"), not(wavey_rt_scan)))]
#[test]
fn a_wait_in_two_calls_is_as_exact() {
    use super::imp;
    let (poll, s) = (imp::create().unwrap(), socket());
    let mut list = imp::List::with_capacity(4);
    imp::add(imp::borrow(&poll), source(&s), 9, Interest::READABLE).unwrap();
    let mut wait = |timeout: Option<Duration>| {
        let (calls, result) = imp::wait_in_two(imp::borrow(&poll), &mut list, timeout);
        result.unwrap();
        (calls, list.len())
    };
    let start = Instant::now();
    assert_eq!(wait(Some(Duration::from_micros(300))), (1, 0));
    assert!(start.elapsed() >= Duration::from_micros(300));
    assert_eq!(wait(Some(Duration::from_millis(1))), (1, 0));
    s.send(&[1]).unwrap();
    assert_eq!(wait(Some(Duration::from_micros(20_000_300))), (2, 1));
    s.send(&[1]).unwrap();
    assert_eq!(wait(LONG), (1, 1));
    s.send(&[1]).unwrap();
    assert_eq!(wait(None), (1, 1));
}

/// The names that code written for mio uses.
#[test]
fn a_poll_is_used_as_in_mio() {
    use super::{Events, Poll, Token, Waker};
    const EITHER: Interest = Interest::READABLE.add(Interest::WRITABLE);
    assert_eq!(EITHER, BOTH);
    assert_eq!(EITHER, Interest::READABLE | Interest::WRITABLE);
    let mut poll = Poll::new().unwrap();
    let wakers = [1, 2].map(|t| Waker::new(poll.registry(), Token(t)).unwrap());
    wakers.iter().for_each(|w| w.wake().unwrap());
    let mut events = Events::with_capacity(4);
    poll.poll(&mut events, LONG).unwrap();
    let mut seen = Vec::new();
    for event in &events {
        assert!(event.is_readable());
        seen.push(event.token());
    }
    assert!(seen.iter().copied().eq(events.iter().map(|e| e.token())));
    seen.sort_unstable();
    assert_eq!(seen, [Token(1), Token(2)]);
}

#[test]
fn timeouts_are_never_cut_short() {
    let ms = |t| super::whole_ms(Some(t));
    assert_eq!(super::whole_ms(None), -1);
    assert_eq!(ms(Duration::ZERO), 0);
    assert_eq!(ms(Duration::from_nanos(1)), 1);
    assert_eq!(ms(Duration::from_millis(1)), 1);
    assert_eq!(ms(Duration::from_nanos(1_000_001)), 2);
    assert_eq!(ms(Duration::MAX), i32::MAX);
}

#[test]
fn a_socket_is_bound_as_asked() {
    use super::udp::{self, Buffer};
    for any in ["127.0.0.1:0", "[::1]:0"] {
        let any: std::net::SocketAddr = any.parse().unwrap();
        let v4 = any.is_ipv4();
        let mut prepared = 0;
        let s = match udp::bind(any, |s| {
            prepared += 1;
            let _ = udp::share_port(s);
        }) {
            Ok(s) => s,
            // No IPv6 here.
            Err(_) if !v4 => continue,
            Err(e) => panic!("{e}"),
        };
        assert_eq!(prepared, 1);
        let addr = s.local_addr().unwrap();
        assert_eq!(addr.ip(), any.ip());
        assert_ne!(addr.port(), 0);
        assert_eq!(
            s.recv(&mut [0; 4]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // A second one on the same port, only where that was asked for.
        assert!(udp::bind(addr, |_| ()).is_err());
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        assert_eq!(
            udp::bind(addr, |s| udp::share_port(s).unwrap())
                .unwrap()
                .local_addr()
                .unwrap(),
            addr
        );
        udp::set_buffer_size(&s, Buffer::Receive, 65_536).unwrap();
        assert!(udp::buffer_size(&s, Buffer::Receive).unwrap() >= 65_536);
        udp::set_buffer_size(&s, Buffer::Send, 65_536).unwrap();
        assert!(udp::buffer_size(&s, Buffer::Send).unwrap() >= 65_536);
        #[cfg(unix)]
        {
            assert_eq!(udp::tos(&s, v4).unwrap(), 0);
            udp::set_tos(&s, v4, 0x88).unwrap();
            assert_eq!(udp::tos(&s, v4).unwrap(), 0x88);
            use std::os::fd::AsRawFd;
            // SAFETY: `F_GETFD` takes and writes no memory.
            #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
            assert_eq!(
                unsafe { super::libc::fcntl(s.as_raw_fd(), 1) },
                1,
                "FD_CLOEXEC"
            );
            #[cfg(target_os = "linux")]
            {
                let path = format!("/proc/self/fdinfo/{}", s.as_raw_fd());
                let info = std::fs::read_to_string(path).unwrap();
                let flags = info.lines().find_map(|l| l.strip_prefix("flags:")).unwrap();
                assert_ne!(
                    i64::from_str_radix(flags.trim(), 8).unwrap() & 0o2_000_000,
                    0
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_thread_moves_between_cpus() {
    use super::thread::{leave_the_io_core, CpuSet};
    let started_with = CpuSet::of(std::process::id() as i32).unwrap();
    std::thread::spawn(move || {
        let cpu = CpuSet::of(0).unwrap().iter().last().unwrap();
        let one = CpuSet::one(cpu).unwrap();
        one.apply().unwrap();
        assert!(CpuSet::of(0).unwrap() == one);
        assert_eq!(one.iter().collect::<Vec<_>>(), [cpu]);
        leave_the_io_core();
        assert!(CpuSet::of(0).unwrap() == started_with);
    })
    .join()
    .unwrap();
    assert!(CpuSet::one(1023).is_some() && CpuSet::one(1024).is_none());
}
