//! `UDP_GRO` through the engine: trains the kernel delivers whole are
//! handled datagram by datagram, count as datagrams in every limit and
//! statistic, and do not get past the sharding of a port.
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wavey_rt_core::wire::{COMMON_HDR_LEN, HANDSHAKE_PAYLOAD_LEN};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, SessionConfig};
use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::{Engine, EngineConfig, Events, IoBackend, Poll, ShardGroup, Token, UdpGro, Waker};

fn session_cfg() -> SessionConfig {
    SessionConfig {
        // Units are delivered as they arrive. This is only how long they may
        // take, and some tests queue frames faster than the pacer sends them.
        latency_us: 5_000_000,
        fec_mode: FecMode::Off,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    }
}

fn cfg(gro: UdpGro) -> EngineConfig {
    let mut c = EngineConfig::default();
    c.gro = gro;
    // (On io_uring an engine takes trains only when told to, and those of a
    // group never do.)
    c.io = IoBackend::Epoll;
    c
}

/// io_uring where the kernel can put several messages into one buffer: there
/// an engine in its caller's poll takes trains with `UdpGro::On`.
fn trains_on_uring() -> bool {
    let shared = wavey_rt_mio::uring::probe().is_ok_and(|_| {
        let mut ring = wavey_rt_mio::uring::Ring::new(&Default::default()).unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let id = ring.register_socket(&sock, 0).unwrap();
        ring.arm_recv_trains(id, &sock).unwrap() && ring.train_buffers_shared()
    });
    if !shared {
        println!("skipped: no trains through io_uring on this machine");
    }
    shared
}

fn on_uring(gro: UdpGro) -> EngineConfig {
    let mut c = cfg(gro);
    c.io = IoBackend::Uring;
    c
}

fn any(ip: &str) -> SocketAddr {
    format!("{ip}:0").parse().unwrap()
}

/// Sends datagrams of one size as one GSO train: what a GSO sender on this
/// host sends, and what a network card's receive path makes of datagrams
/// one socket sent one after the other.
fn send_train(from: &UdpSocket, to: SocketAddr, datagrams: &[Vec<u8>]) {
    let seg = datagrams[0].len() as libc::c_int;
    // SAFETY: plain setsockopt with a live int.
    let rc = unsafe {
        libc::setsockopt(
            from.as_raw_fd(),
            libc::SOL_UDP,
            libc::UDP_SEGMENT,
            (&raw const seg).cast(),
            4,
        )
    };
    assert_eq!(rc, 0);
    let bytes = datagrams.concat();
    assert_eq!(from.send_to(&bytes, to).unwrap(), bytes.len());
}

/// A datagram for a connection nobody has.
fn stray(conn_id: u32, len: usize) -> Vec<u8> {
    let mut d = vec![0u8; len];
    d[4..8].copy_from_slice(&conn_id.to_be_bytes());
    d
}

/// Media in both directions, received with and without GRO: the same units
/// with the same bytes, in fewer receive calls' worth of messages.
#[test]
fn media_is_the_same_with_and_without_gro() {
    media_arrives(cfg, &[UdpGro::On, UdpGro::Auto, UdpGro::Off]);
    if trains_on_uring() {
        media_arrives(on_uring, &[UdpGro::On, UdpGro::Off]);
    }
}

fn media_arrives(cfg: fn(UdpGro) -> EngineConfig, modes: &[UdpGro]) {
    for ip in ["127.0.0.1", "[::1]"] {
        for &gro in modes {
            let mut poll = Poll::new().unwrap();
            let mut events = Events::with_capacity(16);
            let mut a = Engine::bind_with(poll.registry(), Token(1), any(ip), &cfg(gro)).unwrap();
            let mut b = Engine::bind_with(poll.registry(), Token(2), any(ip), &cfg(gro)).unwrap();
            assert_eq!(a.io_stats().gro_active, gro == UdpGro::On);
            b.set_listen_config(session_cfg());
            let id_a = a.connect(Instant::now(), b.local_addr(), session_cfg());
            let mut id_b = None;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !a.is_connected(id_a) || id_b.is_none() {
                assert!(Instant::now() < deadline, "handshake");
                a.service(Instant::now()).unwrap();
                b.service(Instant::now()).unwrap();
                id_b = id_b.or_else(|| b.pop_accepted());
                let _ = poll.poll(&mut events, Some(Duration::from_millis(1)));
            }
            let id_b = id_b.unwrap();
            // Odd sizes, so that frames end in short fragments.
            let frame: Vec<u8> = (0..30_011).map(|i| (i * 31 + 7) as u8).collect();
            let mut got = 0;
            let mut fid = 0;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let want = fid as usize * 2 * frame.len();
                // With `Auto` the option is on some moments after the first
                // frames: go on until it has shown.
                let trains = a.io_stats().gro_trains.min(b.io_stats().gro_trains);
                let more = fid < 20 || (gro == UdpGro::Auto && trains <= 10);
                if !more && got == want {
                    break;
                }
                assert!(Instant::now() < deadline, "{got} of {want} bytes, gro {gro:?}");
                let now = Instant::now();
                if more {
                    a.send_frame(now, id_a, fid, Priority::Ref, &frame).unwrap();
                    b.send_frame(now, id_b, fid, Priority::Ref, &frame).unwrap();
                    fid += 1;
                }
                for e in [&mut a, &mut b] {
                    e.service(Instant::now()).unwrap();
                    while let Some(n) = e.recv_any_with(now, |_, m, d| {
                        let at = m.frag_idx as usize * 1316;
                        assert_eq!(d, &frame[at..at + d.len()], "frag {}", m.frag_idx);
                        d.len()
                    }) {
                        got += n;
                    }
                }
                let _ = poll.poll(&mut events, Some(Duration::from_millis(1)));
            }
            for (e, from) in [(&a, &b), (&b, &a)] {
                let st = e.io_stats();
                assert!(st.recv_packets <= from.io_stats().send_packets, "{st:?}");
                if gro == UdpGro::Off {
                    assert_eq!((st.gro_active, st.gro_trains, st.gro_segments), (false, 0, 0));
                    continue;
                }
                // `Auto` sees the frames' fragments and turns it on too.
                assert!(st.gro_active, "{gro:?} {st:?}");
                assert!(st.gro_trains > 10, "{gro:?} {st:?}");
                assert!(st.gro_segments >= 2 * st.gro_trains, "{gro:?} {st:?}");
                if gro == UdpGro::On {
                    assert!(st.gro_segments * 2 > st.recv_packets, "{st:?}");
                }
            }
        }
    }
}

/// `Auto` leaves the option off for many senders of single datagrams, also
/// when their datagrams have one length, and for one sender whose datagrams
/// all differ.
#[test]
fn auto_does_not_pay_for_datagrams_that_stay_alone() {
    let poll = Poll::new().unwrap();
    let mut e = Engine::bind_with(poll.registry(), Token(1), any("127.0.0.1"), &cfg(UdpGro::Auto)).unwrap();
    let many: Vec<_> = (0..100).map(|_| UdpSocket::bind("127.0.0.1:0").unwrap()).collect();
    let mut sent = 0;
    for round in 0..40 {
        for (i, s) in many.iter().enumerate() {
            if round % 2 == 0 {
                s.send_to(&stray(0x1234_5678, 90), e.local_addr()).unwrap();
            } else {
                many[0].send_to(&stray(0x1234_5678, 90 + i), e.local_addr()).unwrap();
            }
            sent += 1;
        }
        while e.io_stats().recv_packets < sent {
            e.service(Instant::now()).unwrap();
        }
    }
    assert!(!e.io_stats().gro_active);
    // The same senders in rows: now it pays.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !e.io_stats().gro_active {
        assert!(Instant::now() < deadline);
        for s in many.iter().take(10) {
            for _ in 0..10 {
                s.send_to(&stray(0x1234_5678, 90), e.local_addr()).unwrap();
                sent += 1;
            }
        }
        while e.io_stats().recv_packets < sent {
            e.service(Instant::now()).unwrap();
        }
    }
}

/// A pass reads its 2,048 datagrams, not 2,048 trains, asks to be called
/// again at once for the rest, and loses nothing.
#[test]
fn the_limit_of_a_pass_counts_datagrams() {
    let poll = Poll::new().unwrap();
    let mut e = Engine::bind_with(poll.registry(), Token(1), any("127.0.0.1"), &cfg(UdpGro::On)).unwrap();
    if e.socket_tuning().recv_buffer < 4 << 20 {
        println!("skipped: the receive buffer is too small for 6,000 datagrams");
        return;
    }
    e.set_rx_gating(true);
    let src = UdpSocket::bind("127.0.0.1:0").unwrap();
    let train: Vec<_> = (0..60).map(|_| stray(0x1234_5678, 100)).collect();
    for _ in 0..100 {
        send_train(&src, e.local_addr(), &train);
    }
    std::thread::sleep(Duration::from_millis(50));
    let mut seen = 0;
    let mut passes = 0;
    while seen < 6_000 {
        e.service(Instant::now()).unwrap();
        let st = e.io_stats();
        let n = st.recv_packets - seen;
        seen = st.recv_packets;
        passes += 1;
        assert!(n < 2_048 + 64, "{n} datagrams in one pass");
        if seen < 6_000 {
            assert!(n >= 2_048, "{n} datagrams while more are waiting");
            assert_eq!(e.next_timeout(Instant::now()), Some(Duration::ZERO));
        }
    }
    assert_eq!((seen, passes), (6_000, 3));
    let st = e.io_stats();
    assert_eq!((st.gro_trains, st.gro_segments), (100, 6_000));
    // Drained: the next pass does not ask the kernel again.
    e.service(Instant::now()).unwrap();
    let calls = e.io_stats().recv_syscalls;
    e.service(Instant::now()).unwrap();
    assert_eq!(e.io_stats().recv_syscalls, calls);
}

/// The same flood where the ring receives: a pass reads what fits its buffers
/// and all of it arrives. `UdpGro::Auto` leaves the option off there.
#[test]
fn a_flood_of_trains_through_the_ring_loses_nothing() {
    if !trains_on_uring() {
        return;
    }
    for gro in [UdpGro::On, UdpGro::Auto] {
        let poll = Poll::new().unwrap();
        let mut e =
            Engine::bind_with(poll.registry(), Token(1), any("127.0.0.1"), &on_uring(gro)).unwrap();
        if e.socket_tuning().recv_buffer < 4 << 20 {
            println!("skipped: the receive buffer is too small for 6,000 datagrams");
            return;
        }
        e.service(Instant::now()).unwrap();
        let src = UdpSocket::bind("127.0.0.1:0").unwrap();
        let small: Vec<_> = (0..60).map(|_| stray(0x1234_5678, 100)).collect();
        let large: Vec<_> = (0..44).map(|_| stray(0x1234_5678, 1_472)).collect();
        for (train, count) in [(&small, 100), (&large, 40)] {
            // (One by one they take more of the socket's buffer.)
            let count = if gro == UdpGro::On { count } else { count / 4 };
            let before = e.io_stats();
            for _ in 0..count {
                send_train(&src, e.local_addr(), train);
            }
            let want = (count * train.len()) as u64;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let st = e.io_stats();
                let trains = st.gro_trains - before.gro_trains;
                let in_trains = st.gro_segments - before.gro_segments;
                if st.recv_packets - before.recv_packets == want {
                    let whole = if gro == UdpGro::On { (count as u64, want) } else { (0, 0) };
                    assert_eq!((trains, in_trains), whole);
                    assert_eq!(st.gro_active, gro == UdpGro::On);
                    break;
                }
                assert!(Instant::now() < deadline, "{st:?}");
                e.service(Instant::now()).unwrap();
            }
        }
    }
}

/// The engines of a group, each with a poll of its own as on its own thread
/// (and a poll can have one waker).
struct Shards {
    group: ShardGroup,
    polls: Vec<Poll>,
    engines: Vec<Engine>,
    /// The engines' clock runs this far ahead.
    ahead: Duration,
}

fn shards(count: usize, cfg: &EngineConfig) -> Shards {
    let group = ShardGroup::bind(any("127.0.0.1"), count, cfg).unwrap();
    let (polls, engines) = (0..count)
        .map(|i| {
            let poll = Poll::new().unwrap();
            let waker = Arc::new(Waker::new(poll.registry(), Token(1)).unwrap());
            let mut e = group.engine(i, poll.registry(), Token(0), waker).unwrap();
            e.set_listen_config(session_cfg());
            e.set_rx_gating(true);
            // The first pass reads in any case; later ones only on demand.
            e.service(Instant::now()).unwrap();
            (poll, e)
        })
        .unzip();
    Shards { group, polls, engines, ahead: Duration::ZERO }
}

impl Shards {
    /// Services the engines as their owners would (each woken by its
    /// readable socket or by its waker) until `n` more datagrams were read.
    fn run(&mut self, n: u64) {
        let start = self.read();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut events = Events::with_capacity(64);
        let mut quiet = 0;
        while quiet < 3 {
            assert!(Instant::now() < deadline, "{} of {n}", self.read() - start);
            let mut idle = true;
            for (poll, engine) in self.polls.iter_mut().zip(&mut self.engines) {
                poll.poll(&mut events, Some(Duration::from_millis(1))).unwrap();
                if events.is_empty() {
                    continue;
                }
                idle = false;
                if events.iter().any(|ev| ev.token() == Token(0)) {
                    engine.note_readable();
                }
                engine.service(Instant::now() + self.ahead).unwrap();
            }
            quiet = if idle && self.read() - start >= n { quiet + 1 } else { 0 };
        }
    }

    fn sum(&self, f: impl Fn(&wavey_rt_mio::EngineStats) -> u64) -> u64 {
        self.engines.iter().map(|e| f(&e.io_stats())).sum()
    }

    fn read(&self) -> u64 {
        self.sum(|s| s.recv_packets)
    }

    /// Sends `count` trains of these datagrams, `ids` being their
    /// connections in turn, and lets the shards read them, ten at a time.
    fn trains(&mut self, src: &UdpSocket, count: usize, ids: &[u32]) {
        let train: Vec<_> = ids.iter().map(|&id| stray(id, 200)).collect();
        for sent in (0..count).step_by(10) {
            let n = (count - sent).min(10);
            for _ in 0..n {
                send_train(src, self.group.local_addr(), &train);
            }
            self.run((n * ids.len()) as u64);
        }
    }

    /// How many shards take trains.
    fn active(&self) -> u64 {
        self.sum(|s| u64::from(s.gro_active))
    }
}

/// `n` datagrams of a train for shard 0 of 4, every `every`th of them for
/// shard 1.
fn mixed(n: usize, every: usize) -> Vec<u32> {
    (0..n).map(|i| if i % every == every - 1 { 101 } else { 100 }).collect()
}

/// The kernel steers a train by its first datagram. All of one connection:
/// it lands on that connection's shard, whole.
#[test]
fn a_train_reaches_the_shard_of_its_connection() {
    let mut s = shards(4, &cfg(UdpGro::On));
    assert!(s.group.kernel_steering());
    let src = UdpSocket::bind("127.0.0.1:0").unwrap();
    for id in 40..56u32 {
        let owner = s.group.shard_of(id);
        let before = s.engines[owner].io_stats();
        let train: Vec<_> = (0..20).map(|_| stray(id, 200)).collect();
        send_train(&src, s.group.local_addr(), &train);
        s.run(20);
        let after = s.engines[owner].io_stats();
        assert_eq!(after.recv_packets - before.recv_packets, 20, "shard {owner}");
        assert_eq!(after.gro_trains - before.gro_trains, 1);
    }
    assert_eq!(s.sum(|x| x.shard_forwarded), 0);
    assert!(s.engines.iter().all(|e| e.io_stats().gro_active));
}

/// A train of several connections, as a network card's receive path builds
/// it from one peer socket: every datagram still reaches its own shard, and
/// a few of them among thousands do not cost the group its trains. (Two
/// ordinary sessions of one peer, thirty frames a second each, make a
/// handful such trains a minute.)
#[test]
fn a_few_datagrams_of_other_shards_do_not_end_gro() {
    let mut s = shards(4, &cfg(UdpGro::On));
    let src = UdpSocket::bind("127.0.0.1:0").unwrap();
    let all = |id: u32| vec![id; 60];
    // One in the first train, then one in 20 for a while: under the limit.
    s.trains(&src, 1, &mixed(60, 60));
    s.trains(&src, 80, &all(102));
    assert_eq!((s.active(), s.sum(|x| x.shard_forwarded)), (4, 1));
    s.trains(&src, 220, &mixed(60, 20));
    let sent = (1 + 80 + 220) * 60;
    assert_eq!(s.sum(|x| x.shard_forwarded), 1 + 220 * 3);
    assert_eq!(s.sum(|x| x.shard_received), 1 + 220 * 3);
    assert_eq!(s.sum(|x| x.shard_dropped), 0);
    assert_eq!(s.engines[1].io_stats().shard_received, 1 + 220 * 3, "101 belongs to shard 1");
    assert_eq!((s.read(), s.sum(|x| x.gro_segments)), (sent, sent));
    assert_eq!(s.active(), 4);
}

/// When many are for other shards the group stops taking trains, idle
/// shards included, so that the kernel steers datagram by datagram again;
/// and after a minute it tries once more.
#[test]
fn trains_across_shards_end_gro_for_the_group_for_a_minute() {
    for mode in [UdpGro::On, UdpGro::Auto] {
        let mut s = shards(4, &cfg(mode));
        let src = UdpSocket::bind("127.0.0.1:0").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while s.active() < 4 || s.sum(|x| x.gro_trains) == 0 {
            assert!(Instant::now() < deadline);
            s.trains(&src, 1, &[100; 60]);
        }
        // One in ten: over the limit, but not before enough were counted.
        let cross = mixed(60, 10);
        s.trains(&src, 10, &cross);
        assert_eq!(s.active(), 4);
        s.trains(&src, 140, &cross);
        assert_eq!(s.active(), 0, "{mode:?}: some shard still takes trains");
        // The kernel now takes trains apart ahead of the queue. (Of one
        // connection here: a mixed train of a sender on this host reaches
        // one socket whole in any case, only a network card's does not.)
        let before = (s.sum(|x| x.gro_trains), s.sum(|x| x.shard_forwarded));
        assert_eq!(s.sum(|x| x.shard_received), before.1);
        s.ahead = Duration::from_secs(40);
        s.trains(&src, 100, &[101; 60]);
        assert_eq!((s.sum(|x| x.gro_trains), s.sum(|x| x.shard_forwarded)), before);
        assert_eq!(s.active(), 0);
        // A minute later the peer sends to one shard at a time: trains
        // again, for good, on every shard.
        s.ahead = Duration::from_secs(61);
        s.trains(&src, 100, &[103; 60]);
        assert_eq!(s.active(), 4, "{mode:?}");
        assert!(s.sum(|x| x.gro_trains) > before.0 + 50, "{mode:?}");
        s.trains(&src, 100, &[102; 60]);
        assert_eq!(s.active(), 4, "{mode:?}");
        assert_eq!(s.sum(|x| x.shard_forwarded), before.1);
        // And if it mixes them again, it ends again.
        s.trains(&src, 150, &cross);
        assert_eq!(s.active(), 0, "{mode:?}");
        assert_eq!(s.sum(|x| x.shard_dropped), 0);
    }
}

/// ClientHellos carry no connection id of the receiver's; a card can merge
/// a burst of them for several shards. They are forwarded, and do not count
/// against GRO: they stop when the callers are connected.
#[test]
fn hellos_for_other_shards_do_not_end_gro() {
    let mut s = shards(4, &cfg(UdpGro::On));
    let src = UdpSocket::bind("127.0.0.1:0").unwrap();
    // The caller's id is the last word of the handshake payload.
    let at = COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN - 4;
    let hellos: Vec<_> = (0..60u32)
        .map(|i| {
            let mut d = stray(0, 300);
            d[at..at + 4].copy_from_slice(&(100 + i).to_be_bytes());
            d
        })
        .collect();
    for _ in 0..15 {
        for _ in 0..10 {
            send_train(&src, s.group.local_addr(), &hellos);
        }
        s.run(600);
    }
    assert_eq!(s.sum(|x| x.gro_segments), 9_000);
    assert_eq!(s.sum(|x| x.shard_forwarded), 9_000 / 4 * 3);
    assert_eq!(s.active(), 4);
}

/// One shard finds that trains would pay: the group's other sockets take
/// them too, idle ones included.
#[test]
fn a_shard_that_turns_gro_on_does_so_for_its_group() {
    let mut s = shards(4, &cfg(UdpGro::Auto));
    let src = UdpSocket::bind("127.0.0.1:0").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while s.active() < 4 {
        assert!(Instant::now() < deadline, "{} of 4", s.active());
        s.trains(&src, 1, &[102; 40]);
    }
    for i in [0, 1, 3] {
        assert_eq!(s.engines[i].io_stats().recv_packets, 0, "shard {i}");
    }
    // The option itself follows a moment later, on every socket.
    for id in 100..104 {
        let shard = s.group.shard_of(id);
        while s.engines[shard].io_stats().gro_trains == 0 {
            assert!(Instant::now() < deadline, "shard {shard}");
            s.trains(&src, 1, &[id; 40]);
        }
    }
    let st = s.engines[2].io_stats();
    assert!(st.gro_segments < st.recv_packets, "the first ones came singly: {st:?}");
    assert_eq!(s.sum(|x| x.shard_forwarded), 0);
}

/// Without kernel steering the engines forward anyway: trains are no worse
/// there than single datagrams, and stay.
#[test]
fn forwarding_groups_keep_gro() {
    let mut c = cfg(UdpGro::On);
    c.shard_kernel_steering = false;
    let mut s = shards(3, &c);
    let src = UdpSocket::bind("127.0.0.1:0").unwrap();
    let ids: Vec<_> = (0..30).map(|i| 300 + i % 3).collect();
    s.trains(&src, 300, &ids);
    assert_eq!(s.sum(|x| x.shard_forwarded), 300 * 20);
    assert_eq!(s.sum(|x| x.shard_received), 300 * 20);
    assert_eq!(s.active(), 3);
}
