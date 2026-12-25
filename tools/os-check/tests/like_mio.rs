//! The poller of `wavey_rt_mio` next to mio's: the same things happen to the
//! same kinds of sockets on both, and both have to report the same.
#![cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]

use mio::unix::SourceFd;
use std::io::{Read, Write};
use std::net::{Shutdown, UdpSocket};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wavey_rt_core::{Priority, SessionConfig};
use wavey_rt_mio::{Engine, EngineWaker, Waiter};

/// `(token, readable, writable, error, read closed)`.
type Report = (usize, bool, bool, bool, bool);

const WAKER: usize = 1000;

trait Poller {
    fn new(room: usize) -> Self;
    fn register(&self, fd: RawFd, token: usize, interest: u8) -> bool;
    fn reregister(&self, fd: RawFd, token: usize, interest: u8) -> bool;
    fn deregister(&self, fd: RawFd) -> bool;
    fn wake(&self);
    fn poll(&mut self, timeout: Option<Duration>) -> Vec<Report>;
}

struct Mio(mio::Poll, mio::Events, mio::Waker);
struct Ours(
    wavey_rt_mio::Poll,
    wavey_rt_mio::Events,
    wavey_rt_mio::Waker,
);

macro_rules! poller {
    ($name:ident, $lib:ident, |$fd:ident| $source:expr) => {
        impl Poller for $name {
            fn new(room: usize) -> Self {
                let poll = $lib::Poll::new().unwrap();
                let waker = $lib::Waker::new(poll.registry(), $lib::Token(WAKER)).unwrap();
                Self(poll, $lib::Events::with_capacity(room), waker)
            }
            fn register(&self, $fd: RawFd, token: usize, interest: u8) -> bool {
                self.0
                    .registry()
                    .register($source, $lib::Token(token), $name::interest(interest))
                    .is_ok()
            }
            fn reregister(&self, $fd: RawFd, token: usize, interest: u8) -> bool {
                self.0
                    .registry()
                    .reregister($source, $lib::Token(token), $name::interest(interest))
                    .is_ok()
            }
            fn deregister(&self, $fd: RawFd) -> bool {
                self.0.registry().deregister($source).is_ok()
            }
            fn wake(&self) {
                self.2.wake().unwrap();
            }
            fn poll(&mut self, timeout: Option<Duration>) -> Vec<Report> {
                self.0.poll(&mut self.1, timeout).unwrap();
                #[allow(clippy::unnecessary_to_owned)]
                self.1
                    .iter()
                    .map(|e| {
                        (
                            e.token().0,
                            e.is_readable(),
                            e.is_writable(),
                            e.is_error(),
                            e.is_read_closed(),
                        )
                    })
                    .collect()
            }
        }
        impl $name {
            fn interest(of: u8) -> $lib::Interest {
                match of {
                    1 => $lib::Interest::READABLE,
                    2 => $lib::Interest::WRITABLE,
                    _ => $lib::Interest::READABLE | $lib::Interest::WRITABLE,
                }
            }
        }
    };
}
poller!(Mio, mio, |fd| &mut SourceFd(&fd));
// SAFETY: the descriptors belong to a `World` that is alive during the call.
poller!(Ours, wavey_rt_mio, |fd| &unsafe {
    BorrowedFd::borrow_raw(fd)
});

/// A socket and whoever is at the other end of it.
enum Pair {
    Udp(UdpSocket, Option<UdpSocket>),
    Stream(UnixStream, Option<UnixStream>),
}

impl Pair {
    fn new(stream: bool) -> Self {
        if stream {
            let (a, b) = UnixStream::pair().unwrap();
            a.set_nonblocking(true).unwrap();
            b.set_nonblocking(true).unwrap();
            return Self::Stream(a, Some(b));
        }
        // Loopback delivers later on the BSDs and on macOS, one world's
        // datagrams before the other's. A pair of local sockets does not.
        // (`send` and `recv` are all that is done with them.)
        #[cfg(not(target_os = "linux"))]
        let (a, b) = {
            let (a, b) = std::os::unix::net::UnixDatagram::pair().unwrap();
            let udp = |s| UdpSocket::from(std::os::fd::OwnedFd::from(s));
            (udp(a), udp(b))
        };
        #[cfg(target_os = "linux")]
        let (a, b) = {
            let new = || UdpSocket::bind("127.0.0.1:0").unwrap();
            let (a, b) = (new(), new());
            a.connect(b.local_addr().unwrap()).unwrap();
            b.connect(a.local_addr().unwrap()).unwrap();
            (a, b)
        };
        a.set_nonblocking(true).unwrap();
        b.set_nonblocking(true).unwrap();
        Self::Udp(a, Some(b))
    }
    fn fd(&self) -> RawFd {
        match self {
            Self::Udp(a, _) => a.as_raw_fd(),
            Self::Stream(a, _) => a.as_raw_fd(),
        }
    }
    /// What the peer can do.
    fn receive(&self) {
        match self {
            Self::Udp(_, Some(b)) => drop(b.send(&[1; 10])),
            Self::Stream(_, Some(b)) => drop((&*b).write(&[1; 10])),
            _ => {}
        }
    }
    fn close_peer(&mut self) {
        match self {
            Self::Udp(_, b) => *b = None,
            Self::Stream(_, b) => *b = None,
        }
    }
    fn shut_peer(&self) {
        if let Self::Stream(_, Some(b)) = self {
            let _ = b.shutdown(Shutdown::Write);
        }
    }
    /// What the socket itself can do.
    fn send(&self) {
        match self {
            Self::Udp(a, _) => drop(a.send(&[2; 10])),
            Self::Stream(a, _) => drop((&*a).write(&[2; 10])),
        }
    }
    fn read(&self) {
        let mut buf = [0; 7];
        match self {
            Self::Udp(a, _) => drop(a.recv(&mut buf)),
            Self::Stream(a, _) => drop((&*a).read(&mut buf)),
        }
    }
}

struct World<P> {
    poll: P,
    pairs: Vec<Pair>,
}

impl<P: Poller> World<P> {
    fn new(room: usize) -> Self {
        Self {
            poll: P::new(room),
            pairs: (0..5).map(|i| Pair::new(i % 2 == 1)).collect(),
        }
    }

    /// One thing happens. Returns all there is to see of it.
    fn step(&mut self, (what, who, token, interest): (u32, usize, usize, u8)) -> Vec<Report> {
        let pair = &mut self.pairs[who];
        let fd = pair.fd();
        let ok = match what {
            0..=3 => self.poll.register(fd, token, interest),
            4..=6 => self.poll.reregister(fd, token, interest),
            7 => self.poll.deregister(fd),
            8..=14 => {
                pair.receive();
                true
            }
            15..=17 => {
                pair.read();
                true
            }
            18..=20 => {
                pair.send();
                true
            }
            21 => {
                pair.shut_peer();
                true
            }
            22 => {
                pair.close_peer();
                true
            }
            23 => {
                // The descriptor closes, registered or not; another socket
                // takes its number.
                *pair = Pair::new(who % 2 == 1);
                true
            }
            24..=27 => {
                self.poll.wake();
                true
            }
            _ => return self.poll.poll(Some(Duration::ZERO)),
        };
        vec![(ok.into(), false, false, false, false)]
    }
}

#[test]
fn both_report_the_same_events_in_the_same_order() {
    let mut events = 0;
    for run in 0..5_000 {
        let mut state = (run as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut random = |below: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) % below
        };
        let room = [1, 2, 16][random(3) as usize];
        let (mut mio, mut ours) = (World::<Mio>::new(room), World::<Ours>::new(room));
        let mut story = Vec::new();
        for _ in 0..60 {
            let step = (
                random(40) as u32,
                random(5) as usize,
                random(100) as usize,
                random(3) as u8 + 1,
            );
            story.push(step);
            let (theirs, ours) = (mio.step(step), ours.step(step));
            assert_eq!(
                theirs, ours,
                "mio's and ours, run {run}, room {room}, after {story:?}"
            );
            events += theirs.len();
        }
    }
    println!("{events} events and results compared");
}

/// Waits for a wake from another thread, and for time to pass.
#[test]
fn both_wait_alike() {
    fn scene<P: Poller + Sync>() -> P {
        let mut p = P::new(4);
        for ms in [1, 3, 10] {
            let start = Instant::now();
            assert_eq!(p.poll(Some(Duration::from_millis(ms))), []);
            assert!(start.elapsed() >= Duration::from_millis(ms));
        }
        p.wake();
        p.wake();
        assert_eq!(p.poll(None), [(WAKER, true, false, false, false)]);
        assert_eq!(p.poll(Some(Duration::ZERO)), []);
        p
    }
    scene::<Mio>();
    scene::<Ours>();
}

/// Frames from one engine to another, both in a poll of mio's, as the
/// documentation of `wavey_rt_mio` has it: `mio::Registry` and `mio::Token` as
/// they are, mio's waker through a closure, and tokens compared as numbers.
#[test]
fn engines_live_in_a_mio_event_loop() {
    for with_waiter in [false, true] {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Arc::new(mio::Waker::new(poll.registry(), mio::Token(9)).unwrap());
        let any = "127.0.0.1:0".parse().unwrap();
        let mut tx = Engine::bind(poll.registry(), mio::Token(1), any, false).unwrap();
        let mut rx = Engine::bind(poll.registry(), mio::Token(2), any, false).unwrap();
        rx.set_listen_config(SessionConfig::default());
        let to = tx.connect(Instant::now(), rx.local_addr(), SessionConfig::default());

        let wake = EngineWaker::from_fn(move || waker.wake());
        let from_there = wake.clone();
        std::thread::spawn(move || from_there.wake().unwrap());

        let mut events = mio::Events::with_capacity(8);
        let mut waiter = Waiter::new(8);
        let (mut woken, mut sent, mut got) = (false, 0, 0);
        let mut heard = 0;
        let end = Instant::now() + Duration::from_secs(20);
        while !(woken && got == 50) {
            assert!(Instant::now() < end, "woken: {woken}, {got} of {sent}");
            let now = Instant::now();
            if sent < 50 && tx.is_connected(to) {
                tx.send_frame(now, to, sent, Priority::Ref, &[7; 5000])
                    .unwrap();
                sent += 1;
            }
            tx.service(now).unwrap();
            rx.service(now).unwrap();
            while let Some(fragments) = rx.recv_any_with(now, |_, p, _| (p.frag_idx == 0) as u32) {
                got += fragments;
            }
            let wait = [tx.next_timeout(now), rx.next_timeout(now)];
            let wait = wait
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(Duration::from_millis(2));
            let wait = Some(wait.min(Duration::from_millis(2)));
            if with_waiter {
                waiter.wait(&mut poll.registry(), wait).unwrap();
                woken |= waiter.fired(mio::Token(9));
            } else {
                poll.poll(&mut events, wait).unwrap();
                woken |= events.iter().any(|e| e.token() == mio::Token(9));
                for event in &events {
                    let of = [&tx, &rx].map(|e| event.token().0 == e.token().0);
                    assert!(of != [false; 2] || event.token() == mio::Token(9));
                    heard += u32::from(of != [false; 2]);
                }
            }
        }
        assert!(with_waiter || heard > 0);

        // An engine that was shut down has left the poll.
        for mut engine in [tx, rx] {
            engine.shutdown().unwrap();
            // (Until what was under way to the other one is there.)
            let quiet = Some(Duration::from_millis(20));
            while waiter.wait(&mut poll.registry(), quiet).unwrap() > 0 {}
            let from = UdpSocket::bind("127.0.0.1:0").unwrap();
            from.send_to(&[0; 40], engine.local_addr()).unwrap();
            let time = Some(Duration::from_millis(50));
            assert_eq!(waiter.wait(&mut poll.registry(), time).unwrap(), 0);
        }
    }
}
