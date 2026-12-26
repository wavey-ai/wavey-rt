//! Receiving what the kernel joined (`Ring::arm_recv_trains`): each datagram
//! arrives once, whole, in order and from its sender, whether it came alone
//! or in a train, and however the caller takes them.
//!
//! Like `uring_loopback.rs`, every test prints `SKIP` and passes where the
//! probe says io_uring is unavailable.
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::uring::{self, BufferMode, Config, Event, Ring, SockId, TRAIN_BUFFERS};

fn ring_with(cfg: &Config) -> Option<Ring> {
    match uring::probe() {
        Ok(_) => Some(Ring::new(cfg).expect("probe passed but Ring::new failed")),
        Err(e) => {
            eprintln!("SKIP: {e}");
            None
        }
    }
}

/// Buffers that messages share, buffers that hold one each (as before
/// Linux 7.1), and few that are shared.
const SHAPES: [(u32, u32); 3] = [TRAIN_BUFFERS, (8, 0), (2, 80 << 10)];

/// The ring has not many more buffers for trains than it was told to make. (Those
/// meant to be shared become 64 where the kernel cannot do that.)
fn are_few(ring: &Ring, (_, bytes): (u32, u32)) -> bool {
    bytes == 0 || ring.train_buffers_shared()
}

/// A ring for each shape of the buffers.
fn rings() -> impl Iterator<Item = Ring> {
    SHAPES.iter().filter_map(|&(count, bytes)| {
        let mut ring = ring_with(&Config::default())?;
        assert!(!ring.train_buffers_shared());
        ring.set_train_buffers(count, bytes);
        Some(ring)
    })
}

const UDP_SEGMENT: libc::c_int = 103;
const UDP_GRO: libc::c_int = 104;

fn set(s: &UdpSocket, level: libc::c_int, name: libc::c_int, value: libc::c_int) {
    // SAFETY: plain setsockopt with a live int.
    let rc = unsafe { libc::setsockopt(s.as_raw_fd(), level, name, (&raw const value).cast(), 4) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
}

fn udp() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    set(&s, libc::SOL_SOCKET, libc::SO_RCVBUF, 4 << 20);
    set(&s, libc::SOL_SOCKET, libc::SO_SNDBUF, 4 << 20);
    s
}

/// The bytes of datagram `seq` of sender `who`.
fn datagram(who: u8, seq: u32, len: usize) -> Vec<u8> {
    let mut d = vec![0; len];
    let mut x = (u64::from(seq) << 8 | u64::from(who)).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    for b in &mut d {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    d
}

struct Sender {
    sock: UdpSocket,
    to: SocketAddr,
    who: u8,
    seq: u32,
    /// Sent and not yet seen.
    due: std::collections::VecDeque<Vec<u8>>,
}

impl Sender {
    fn new(sock: UdpSocket, to: SocketAddr, who: u8) -> Self {
        Self {
            sock,
            to,
            who,
            seq: 0,
            due: Default::default(),
        }
    }

    fn next(&mut self, len: usize) -> Vec<u8> {
        self.seq += 1;
        let d = datagram(self.who, self.seq, len);
        self.due.push_back(d.clone());
        d
    }

    /// `count` datagrams of `seg` bytes and one of `last` (unless 0), in one
    /// send.
    fn train(&mut self, count: usize, seg: usize, last: usize) {
        let mut bytes = Vec::new();
        (0..count).for_each(|_| bytes.extend(self.next(seg)));
        if last != 0 {
            bytes.extend(self.next(last));
        }
        set(&self.sock, libc::SOL_UDP, UDP_SEGMENT, seg as _);
        self.sock.send_to(&bytes, self.to).unwrap();
    }

    fn one(&mut self, len: usize) {
        let d = self.next(len);
        set(&self.sock, libc::SOL_UDP, UDP_SEGMENT, 0);
        self.sock.send_to(&d, self.to).unwrap();
    }

    fn saw(&mut self, data: &[u8]) {
        let want = self.due.pop_front().expect("one datagram too many");
        assert_eq!(data.len(), want.len(), "sender {}: length", self.who);
        assert!(data == want, "sender {}: bytes", self.who);
    }
}

/// Takes what arrives until the senders have nothing due, `most` events at a
/// time.
fn take_all(ring: &mut Ring, sock: SockId, senders: &mut [Sender], most: usize) {
    let end = Instant::now() + Duration::from_secs(10);
    while senders.iter().any(|s| !s.due.is_empty()) {
        assert!(Instant::now() < end, "{:?}", ring.stats());
        ring.submit_and_wait(1, Some(Duration::from_millis(100)))
            .unwrap();
        let mut cq = ring.completions();
        for _ in 0..most {
            match cq.next() {
                Some(Event::Recv {
                    sock: at,
                    token: 9,
                    addr: Some(from),
                    data,
                    truncated: false,
                }) => {
                    assert_eq!(at, sock);
                    let s = senders
                        .iter_mut()
                        .find(|s| s.sock.local_addr().unwrap() == from);
                    s.expect("a stranger's datagram").saw(data);
                    // It is ours to write to.
                    data.fill(0xee);
                }
                None => break,
                ev => panic!("{ev:?}"),
            }
        }
    }
    ring.submit().unwrap();
    // (What the ring keeps to itself may still be there.)
    assert!(ring.completions().next().is_none());
    assert_eq!(ring.ready(), 0);
}

fn random(seed: u64) -> impl FnMut(usize) -> usize {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    move |n| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 8) as usize % n
    }
}

#[test]
fn trains_come_apart() {
    for connected in [false, true] {
        for mut ring in rings() {
            let sock = udp();
            let to = sock.local_addr().unwrap();
            let mut s = [Sender::new(udp(), to, 1)];
            if connected {
                sock.connect(s[0].sock.local_addr().unwrap()).unwrap();
            }
            let id = ring.register_socket(&sock, 9).unwrap();
            assert!(ring.arm_recv_trains(id, &sock).unwrap());
            ring.submit().unwrap();
            for (count, seg, last) in [
                (2, 1200, 0),
                (8, 1200, 7),
                (0, 1200, 1200),
                (63, 1000, 999),
                (64, 1, 0),
                (44, 1452, 1452),
                (0, 1, 1),
            ] {
                s[0].train(count, seg, last);
                take_all(&mut ring, id, &mut s, usize::MAX);
            }
            assert_eq!(ring.trains().0, 5);
            assert_eq!(ring.trains().1, 2 + 9 + 64 + 64 + 45);
        }
    }
}

/// The longest datagram there is, and an empty one (which ends the kernel's
/// receive: it is armed again).
#[test]
fn single_datagrams_of_any_length() {
    for mut ring in rings() {
        let sock = udp();
        let to = sock.local_addr().unwrap();
        let mut s = [Sender::new(udp(), to, 1), Sender::new(udp(), to, 2)];
        let id = ring.register_socket(&sock, 9).unwrap();
        assert!(ring.arm_recv_trains(id, &sock).unwrap());
        ring.submit().unwrap();
        for len in [1, 0, 65_507, 1400, 0, 0, 65_507, 65_507, 3] {
            s[0].one(len);
            s[1].one(17);
        }
        take_all(&mut ring, id, &mut s, usize::MAX);
        assert_eq!(ring.trains(), (0, 0));
    }
}

/// Many senders, trains and single datagrams of all lengths, taken in small
/// portions: messages of every length lie behind each other in the buffers,
/// and the callers stop in the middle of trains.
#[test]
fn any_mixture_taken_in_any_portions() {
    for (seed, mut ring) in rings().enumerate() {
        let sock = udp();
        let to = sock.local_addr().unwrap();
        let mut s: Vec<_> = (0..5).map(|who| Sender::new(udp(), to, who)).collect();
        let id = ring.register_socket(&sock, 9).unwrap();
        assert!(ring.arm_recv_trains(id, &sock).unwrap());
        ring.submit().unwrap();
        let mut r = random(seed as u64 + 1);
        for _ in 0..400 {
            for _ in 0..r(12) {
                let s = &mut s[r(5)];
                match r(4) {
                    0 => s.one(r(3000)),
                    1 => s.train(2 + r(40), 1 + r(1450), 0),
                    _ => {
                        let seg = 1 + r(1450);
                        s.train(1 + r(12), seg, 1 + r(seg));
                    }
                }
            }
            let most = [1, 2, 7, usize::MAX][r(4)];
            take_all(&mut ring, id, &mut s, most);
        }
        assert!(ring.trains().0 > 500, "{:?}", ring.trains());
        assert!(seed != 1 || !ring.train_buffers_shared());
    }
}

/// A caller that stops within a train finds the rest first, does not sleep
/// over it, and is told of it.
#[test]
fn the_rest_of_a_train_is_not_slept_over() {
    for mut ring in rings() {
        let sock = udp();
        let to = sock.local_addr().unwrap();
        let mut s = Sender::new(udp(), to, 1);
        let id = ring.register_socket(&sock, 9).unwrap();
        assert!(ring.arm_recv_trains(id, &sock).unwrap());
        ring.waker().unwrap();
        ring.submit().unwrap();
        s.train(4, 100, 0);
        ring.submit_and_wait(1, Some(Duration::from_secs(5)))
            .unwrap();
        for left in (0..4).rev() {
            match ring.completions().next() {
                Some(Event::Recv { data, .. }) => s.saw(data),
                e => panic!("{e:?}"),
            }
            let begun = usize::from(left != 0);
            assert_eq!(ring.ready(), begun);
            if left == 0 {
                break;
            }
            let long = Duration::from_secs(30);
            let t = Instant::now();
            assert_eq!(ring.submit_and_wait(1, Some(long)).unwrap(), 1);
            assert_eq!(ring.submit_and_wait_until(1, t + long).unwrap(), 1);
            assert_eq!(ring.submit_and_wait_quiet(long).unwrap(), 1);
            assert_eq!(ring.submit().unwrap(), 1);
            assert!(t.elapsed() < Duration::from_secs(10));
        }
        assert_eq!(
            ring.submit_and_wait(1, Some(Duration::from_millis(1)))
                .unwrap(),
            0
        );
    }
}

#[test]
fn the_rest_of_a_train_in_one_piece() {
    for mut ring in rings() {
        let sock = udp();
        let to = sock.local_addr().unwrap();
        let mut s = Sender::new(udp(), to, 1);
        let id = ring.register_socket(&sock, 9).unwrap();
        assert!(ring.arm_recv_trains(id, &sock).unwrap());
        ring.submit().unwrap();
        s.one(700);
        s.train(5, 300, 20);
        s.train(2, 300, 0);
        let end = Instant::now() + Duration::from_secs(10);
        let mut rests = vec![];
        while !s.due.is_empty() {
            assert!(Instant::now() < end);
            ring.submit_and_wait(1, Some(Duration::from_millis(100)))
                .unwrap();
            let mut cq = ring.completions();
            assert!(cq.rest_of_train().is_none(), "nothing was taken yet");
            while let Some(ev) = cq.next() {
                let Event::Recv { data, .. } = ev else {
                    panic!("{ev:?}")
                };
                s.saw(data);
                if let Some((rest, seg)) = cq.rest_of_train() {
                    rests.push((rest.len(), seg));
                    rest.chunks(seg).for_each(|d| s.saw(d));
                    assert!(cq.rest_of_train().is_none());
                }
            }
        }
        assert_eq!(rests, [(4 * 300 + 20, 300), (300, 300)]);
        assert_eq!(ring.stats().datagrams, 9);
    }
}

/// More than the buffers hold arrives before anything is taken: it waits in
/// the socket, and a socket armed the other way still receives.
#[test]
fn a_slow_caller_loses_nothing_and_stops_nobody_else() {
    for (mut ring, shape) in rings().zip(SHAPES) {
        let (sock, other) = (udp(), udp());
        let to = sock.local_addr().unwrap();
        let mut s = [Sender::new(udp(), to, 1)];
        let mut o = Sender::new(udp(), other.local_addr().unwrap(), 2);
        let id = ring.register_socket(&sock, 9).unwrap();
        let oid = ring.register_socket(&other, 8).unwrap();
        assert!(ring.arm_recv_trains(id, &sock).unwrap());
        ring.arm_recv_from(oid).unwrap();
        ring.submit().unwrap();
        // (A socket holds 8 MiB here at most, the kernel's own room included.)
        for _ in 0..40 {
            s[0].train(44, 1400, 0);
        }
        let kernel_only = ring.stats().datagrams;
        for _ in 0..50 {
            // Without a completion taken, the kernel cannot have more buffers.
            ring.submit_and_wait(0, None).unwrap();
        }
        assert_eq!(ring.stats().datagrams, kernel_only);
        o.one(333);
        let end = Instant::now() + Duration::from_secs(10);
        while !(o.due.is_empty() && s[0].due.is_empty()) {
            assert!(Instant::now() < end, "{:?}", ring.stats());
            ring.submit_and_wait(1, Some(Duration::from_millis(100)))
                .unwrap();
            let mut cq = ring.completions();
            while let Some(ev) = cq.next() {
                match ev {
                    Event::Recv { token: 9, data, .. } => s[0].saw(data),
                    Event::Recv { token: 8, data, .. } => o.saw(data),
                    ev => panic!("{ev:?}"),
                }
            }
        }
        if are_few(&ring, shape) {
            assert!(ring.stats().enobufs > 0, "{:?}", ring.stats());
        }
        // And it goes on.
        s[0].one(50);
        take_all(&mut ring, id, &mut s, usize::MAX);
    }
}

/// Sockets that always have more waiting than all buffers hold take turns, and
/// one that gets a datagram now and then does not wait behind them for ever.
#[test]
fn sockets_with_too_much_to_take_take_turns() {
    take_turns::<5>();
}

/// The same where there are more of them than are armed at once.
#[test]
fn many_sockets_with_too_much_to_take_take_turns() {
    take_turns::<40>();
}

fn take_turns<const FLOODED: usize>() {
    const QUIET: usize = 2;
    let few = Config {
        recv_buffers: 16,
        ..Config::default()
    };
    // Trains in each shape of the buffers, and the ring's ordinary receive.
    for shape in SHAPES.map(Some).into_iter().chain([None]) {
        let Some(mut ring) = ring_with(&few) else {
            return;
        };
        if let Some((count, bytes)) = shape {
            ring.set_train_buffers(count, bytes);
        }
        let socks: Vec<_> = (0..=FLOODED).map(|_| udp()).collect();
        let from = udp();
        let one = vec![7; 61_600];
        let train = |to: &UdpSocket| {
            from.send_to(&one, to.local_addr().unwrap()).unwrap();
        };
        set(&from, libc::SOL_UDP, UDP_SEGMENT, 1400);
        for (i, s) in socks.iter().enumerate() {
            let id = ring.register_socket(s, i as u64).unwrap();
            if shape.is_some() {
                assert!(ring.arm_recv_trains(id, s).unwrap());
            } else {
                ring.arm_recv_from(id).unwrap();
            }
            // More than the largest of these pools.
            (0..12 * usize::from(i != QUIET)).for_each(|_| train(s));
        }
        let caller = udp();
        // Datagrams taken and not yet replaced, and the turn since when a
        // socket has waited for its next.
        let mut owed = vec![0; FLOODED + 1];
        let mut since = vec![0; FLOODED + 1];
        let mut called = false;
        for turn in 1..=300 {
            if !called {
                let to = socks[QUIET].local_addr().unwrap();
                caller.send_to(&[1; 9], to).unwrap();
                since[QUIET] = turn;
                called = true;
            }
            ring.submit_and_wait(0, None).unwrap();
            let mut cq = ring.completions();
            while let Some(ev) = cq.next() {
                let Event::Recv { token, data, .. } = ev else {
                    panic!("{ev:?}")
                };
                let i = token as usize;
                assert_eq!(data.len(), if i == QUIET { 9 } else { 1400 });
                owed[i] += 1;
                since[i] = turn;
                called &= i != QUIET;
            }
            for i in 0..=FLOODED {
                if i != QUIET {
                    while owed[i] >= 44 {
                        train(&socks[i]);
                        owed[i] -= 44;
                    }
                } else if !called {
                    continue;
                }
                assert!(
                    turn - since[i] <= 2 * FLOODED,
                    "{shape:?}: socket {i} waits since turn {} of {turn}, all: {since:?}",
                    since[i],
                );
            }
        }
        if shape.is_none_or(|shape| are_few(&ring, shape)) {
            assert!(ring.stats().enobufs > 100, "{:?}", ring.stats());
        }
    }
}

/// Sockets leave with trains half taken and with trains that nobody has
/// looked at: all buffers come back, and nobody sees another's datagrams. Nor
/// does the ring keep the sockets: there is room for no more than four.
#[test]
fn sockets_that_leave_give_their_buffers_back() {
    let small = Config {
        max_sockets: 4,
        ..Config::default()
    };
    for (count, bytes) in SHAPES {
        let Some(mut ring) = ring_with(&small) else {
            return;
        };
        ring.set_train_buffers(count, bytes);
        for round in 0..200u32 {
            let (sock, stays) = (udp(), udp());
            let mut gone = Sender::new(udp(), sock.local_addr().unwrap(), 1);
            let mut s = [Sender::new(udp(), stays.local_addr().unwrap(), 2)];
            let id = ring.register_socket(&sock, 7).unwrap();
            let sid = ring.register_socket(&stays, 9).unwrap();
            assert!(ring.arm_recv_trains(id, &sock).unwrap());
            assert!(ring.arm_recv_trains(sid, &stays).unwrap());
            ring.submit().unwrap();
            gone.train(10, 1300, 0);
            gone.train(44, 1400, 0);
            ring.submit_and_wait(1, Some(Duration::from_secs(5)))
                .unwrap();
            if round % 2 == 0 {
                let mut cq = ring.completions();
                for _ in 0..round % 20 + 1 {
                    let Some(Event::Recv { data, token: 7, .. }) = cq.next() else {
                        panic!()
                    };
                    gone.saw(data);
                }
            }
            s[0].train(9, 1100, 1);
            s[0].one(5);
            ring.deregister_socket(id).unwrap();
            take_all(&mut ring, sid, &mut s, usize::MAX);
            ring.deregister_socket(sid).unwrap();
            ring.submit_and_wait(0, None).unwrap();
            while ring.completions().next().is_some() {}
        }
    }
}

/// Datagrams of a socket that did not ask for trains come singly; one that
/// is armed for them by a ring without room for them too, and is then not
/// given any by the kernel.
#[test]
fn without_trains_datagrams_come_singly() {
    let legacy = Config {
        buffer_mode: BufferMode::Legacy,
        ..Config::default()
    };
    let Some(mut old) = ring_with(&legacy) else {
        return;
    };
    let mut new = Ring::new(&Config::default()).unwrap();
    for (ring, able) in [(&mut old, false), (&mut new, true)] {
        let sock = udp();
        set(&sock, libc::SOL_UDP, UDP_GRO, 1);
        let mut s = [Sender::new(udp(), sock.local_addr().unwrap(), 1)];
        let id = ring.register_socket(&sock, 9).unwrap();
        assert_eq!(ring.arm_recv_trains(id, &sock).unwrap(), able);
        assert!(ring.arm_recv(id).is_err(), "armed in another way");
        ring.submit().unwrap();
        s[0].train(20, 1200, 100);
        take_all(ring, id, &mut s, usize::MAX);
        assert_eq!(ring.trains(), if able { (1, 21) } else { (0, 0) });
        if able {
            set(&sock, libc::SOL_UDP, UDP_GRO, 0);
            s[0].train(20, 1200, 100);
            take_all(ring, id, &mut s, usize::MAX);
            assert_eq!(ring.trains(), (1, 21), "switched off by the caller");
        }
    }
}

/// Control data somebody else asked for leaves no room for the segment size:
/// the message is marked, not taken for one datagram.
#[test]
fn a_train_nobody_can_take_apart_is_marked() {
    for mut ring in rings() {
        let sock = udp();
        set(&sock, libc::SOL_SOCKET, libc::SO_TIMESTAMPNS, 1);
        let mut s = Sender::new(udp(), sock.local_addr().unwrap(), 1);
        let id = ring.register_socket(&sock, 9).unwrap();
        assert!(ring.arm_recv_trains(id, &sock).unwrap());
        ring.submit().unwrap();
        s.train(3, 500, 0);
        ring.submit_and_wait(1, Some(Duration::from_secs(5)))
            .unwrap();
        let mut cq = ring.completions();
        match cq.next() {
            Some(Event::Recv {
                data,
                truncated: true,
                ..
            }) => assert_eq!(data.len(), 1500),
            e => panic!("{e:?}"),
        }
        assert!(cq.rest_of_train().is_none());
        assert!(cq.next().is_none());
    }
}

#[test]
fn ipv6_senders_have_their_addresses() {
    for mut ring in rings() {
        let Ok(sock) = UdpSocket::bind("[::1]:0") else {
            return;
        };
        let mut s = [Sender::new(
            UdpSocket::bind("[::1]:0").unwrap(),
            sock.local_addr().unwrap(),
            1,
        )];
        let id = ring.register_socket(&sock, 9).unwrap();
        assert!(ring.arm_recv_trains(id, &sock).unwrap());
        ring.submit().unwrap();
        s[0].train(9, 1200, 3);
        s[0].one(12);
        take_all(&mut ring, id, &mut s, 3);
    }
}

/// Dropped or shut down with receives armed and a train half taken, on the
/// ring's thread or another.
#[test]
fn a_ring_can_go_at_any_time() {
    for how in 0..3 {
        for mut ring in rings() {
            let sock = udp();
            let mut s = Sender::new(udp(), sock.local_addr().unwrap(), 1);
            let id = ring.register_socket(&sock, 9).unwrap();
            assert!(ring.arm_recv_trains(id, &sock).unwrap());
            ring.submit().unwrap();
            s.train(9, 1200, 0);
            s.train(9, 1200, 0);
            ring.submit_and_wait(1, Some(Duration::from_secs(5)))
                .unwrap();
            assert!(matches!(
                ring.completions().next(),
                Some(Event::Recv { .. })
            ));
            match how {
                0 => drop(ring),
                1 => {
                    ring.shutdown().unwrap();
                    assert_eq!(ring.ready(), 0);
                    assert!(ring.completions().next().is_none());
                    assert!(ring.arm_recv_trains(id, &sock).is_err());
                }
                _ => std::thread::spawn(move || drop(ring)).join().unwrap(),
            }
            s.train(9, 1200, 0);
        }
    }
}

/// A ring with `count` sockets and few buffers, armed for trains or not.
fn many_sockets(
    cfg: Config,
    count: usize,
    trains: Option<(u32, u32)>,
) -> Option<(Ring, Vec<UdpSocket>, Vec<SockId>)> {
    let mut ring = ring_with(&cfg)?;
    if let Some((count, bytes)) = trains {
        ring.set_train_buffers(count, bytes);
    }
    let socks: Vec<_> = (0..count).map(|_| udp()).collect();
    let arm = |(i, s): (usize, &UdpSocket)| {
        let id = ring.register_socket(s, i as u64).unwrap();
        if trains.is_some() {
            assert!(ring.arm_recv_trains(id, s).unwrap());
        } else {
            ring.arm_recv_from(id).unwrap();
        }
        id
    };
    let ids = socks.iter().enumerate().map(arm).collect();
    Some((ring, socks, ids))
}

/// Takes what is there; how many datagrams each socket got is added to `got`.
fn count_all(ring: &mut Ring, got: &mut [u32]) {
    let mut cq = ring.completions();
    while let Some(ev) = cq.next() {
        let Event::Recv { token, .. } = ev else {
            panic!("{ev:?}")
        };
        got[token as usize] += 1;
    }
}

/// When the buffers have run out over many sockets, only as many receives are
/// armed as can get some of those that have come back.
#[test]
fn few_receives_are_armed_in_vain() {
    let cfg = Config {
        recv_buffers: 64,
        ..Config::default()
    };
    for trains in [None, Some((1, 80 << 10))] {
        let Some((mut ring, socks, _)) = many_sockets(cfg.clone(), 100, trains) else {
            return;
        };
        ring.submit().unwrap();
        let from = udp();
        set(&from, libc::SOL_UDP, UDP_SEGMENT, 1200);
        for s in &socks {
            from.send_to(&[1; 48 * 1200], s.local_addr().unwrap())
                .unwrap();
        }
        let mut got = vec![0; socks.len()];
        let (before, mut submits) = (ring.stats().arms, 0);
        while got.iter().any(|&n| n != 48) {
            submits += 1;
            assert!(submits < 1_000, "{trains:?}: {got:?}, {:?}", ring.stats());
            let wait = Some(Duration::from_secs(5));
            assert!(
                ring.submit_and_wait(1, wait).unwrap() > 0,
                "{trains:?}: {got:?}"
            );
            count_all(&mut ring, &mut got);
        }
        if !trains.is_none_or(|shape| are_few(&ring, shape)) {
            continue;
        }
        assert!(ring.stats().enobufs > 50, "{:?}", ring.stats());
        // All at first, then 16 for each submit. And no submit without buffers.
        let arms = ring.stats().arms - before;
        assert!(
            arms <= 100 + 16 * submits,
            "{trains:?}: {arms} in {submits} submits"
        );
        assert!(submits <= 110, "{trains:?}: {submits} submits");
    }
}

/// While sockets with trains wait for buffers, one that has buffers of another
/// kind is armed all the same, and a wait for many completions does not sleep
/// over the receives that are left.
#[test]
fn receives_left_for_later_hold_nothing_up() {
    let cfg = Config {
        recv_buffers: 16,
        ..Config::default()
    };
    let Some((mut ring, mut socks, _)) = many_sockets(cfg, 100, Some((1, 80 << 10))) else {
        return;
    };
    let from = udp();
    set(&from, libc::SOL_UDP, UDP_SEGMENT, 1200);
    for s in &socks {
        for _ in 0..4 {
            from.send_to(&[1; 48 * 1200], s.local_addr().unwrap())
                .unwrap();
        }
    }
    let mut got = vec![0; 101];
    for _ in 0..3 {
        ring.submit().unwrap();
        count_all(&mut ring, &mut got);
    }
    assert!(ring.wants_submit() || !ring.train_buffers_shared());

    let late = udp();
    from.send_to(&[1; 1200], late.local_addr().unwrap())
        .unwrap();
    let id = ring.register_socket(&late, 100).unwrap();
    ring.arm_recv_from(id).unwrap();
    socks.push(late);
    ring.submit().unwrap();
    count_all(&mut ring, &mut got);
    assert_eq!(got[100], 1, "waited for the buffers of others");

    let from = Instant::now();
    ring.submit_and_wait(100, Some(Duration::from_secs(10)))
        .unwrap();
    let took = from.elapsed();
    assert!(took < Duration::from_secs(5), "slept {took:?}");
}
