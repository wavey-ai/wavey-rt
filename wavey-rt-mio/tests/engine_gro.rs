//! `UDP_GRO` through the engine: trains the kernel delivers whole are
//! handled datagram by datagram, count as datagrams in every limit and
//! statistic, and do not get past the sharding of a port.
#![cfg(target_os = "linux")]

use mio::{Events, Poll, Token, Waker};
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, SessionConfig};
use wavey_rt_mio::{Engine, EngineConfig, ShardGroup, UdpGro};

fn session_cfg() -> SessionConfig {
    SessionConfig {
        latency_us: 20_000,
        fec_mode: FecMode::Off,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    }
}

fn cfg(gro: UdpGro) -> EngineConfig {
    let mut c = EngineConfig::default();
    c.gro = gro;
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
    for ip in ["127.0.0.1", "[::1]"] {
        for gro in [UdpGro::On, UdpGro::Auto, UdpGro::Off] {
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
            let want = 20 * 2 * frame.len();
            let mut got = 0;
            let mut fid = 0;
            let deadline = Instant::now() + Duration::from_secs(10);
            while got < want {
                assert!(Instant::now() < deadline, "{got} of {want} bytes, gro {gro:?}");
                let now = Instant::now();
                if fid < 20 {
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
            assert_eq!(got, want);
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
    for _ in 0..40 {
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
    assert!(e.io_stats().gro_active);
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

struct Shards {
    group: ShardGroup,
    poll: Poll,
    engines: Vec<Engine>,
}

fn shards(count: usize, cfg: &EngineConfig) -> Shards {
    let group = ShardGroup::bind(any("127.0.0.1"), count, cfg).unwrap();
    let poll = Poll::new().unwrap();
    let engines = (0..count)
        .map(|i| {
            let waker = Arc::new(Waker::new(poll.registry(), Token(100 + i)).unwrap());
            let mut e = group.engine(i, poll.registry(), Token(i), waker).unwrap();
            e.set_listen_config(session_cfg());
            e.set_rx_gating(true);
            // The first pass reads in any case; later ones only on demand.
            e.service(Instant::now()).unwrap();
            e
        })
        .collect();
    Shards { group, poll, engines }
}

impl Shards {
    /// Services the engines as their owners would (woken by a readable
    /// socket or by their waker) until `n` more datagrams were read.
    fn run(&mut self, n: u64) {
        let start = self.read();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut events = Events::with_capacity(64);
        let mut quiet = 0;
        while quiet < 3 {
            assert!(Instant::now() < deadline, "{} of {n}", self.read() - start);
            self.poll.poll(&mut events, Some(Duration::from_millis(5))).unwrap();
            for ev in &events {
                let i = ev.token().0 % 100;
                if ev.token().0 < 100 {
                    self.engines[i].set_rx_gating(false);
                }
                self.engines[i].service(Instant::now()).unwrap();
                self.engines[i].set_rx_gating(true);
            }
            quiet = if events.is_empty() && self.read() - start >= n { quiet + 1 } else { 0 };
        }
    }

    fn sum(&self, f: impl Fn(&wavey_rt_mio::EngineStats) -> u64) -> u64 {
        self.engines.iter().map(|e| f(&e.io_stats())).sum()
    }

    fn read(&self) -> u64 {
        self.sum(|s| s.recv_packets)
    }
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
/// the group stops taking trains, idle shards included, so that the kernel
/// steers datagram by datagram again.
#[test]
fn a_train_across_shards_is_forwarded_once_and_ends_gro_for_the_group() {
    let mut s = shards(4, &cfg(UdpGro::On));
    let src = UdpSocket::bind("127.0.0.1:0").unwrap();
    let dst = s.group.local_addr();
    let mixed: Vec<_> = (0..40).map(|i| stray(100 + i % 2, 200)).collect();
    send_train(&src, dst, &mixed);
    s.run(40);
    assert_eq!(s.sum(|x| x.shard_forwarded), 20);
    assert_eq!(s.sum(|x| x.shard_received), 20);
    assert_eq!(s.sum(|x| x.shard_dropped), 0);
    assert_eq!(s.engines[1].io_stats().shard_received, 20, "101 belongs to shard 1");
    for (i, e) in s.engines.iter().enumerate() {
        assert!(!e.io_stats().gro_active, "shard {i} still takes trains");
    }
    // The kernel's own GSO trains are now taken apart ahead of the queue.
    let (trains, forwarded) = (s.sum(|x| x.gro_trains), s.sum(|x| x.shard_forwarded));
    let train: Vec<_> = (0..20).map(|_| stray(103, 200)).collect();
    send_train(&src, dst, &train);
    s.run(20);
    assert_eq!(s.sum(|x| x.gro_trains), trains);
    assert_eq!(s.sum(|x| x.shard_forwarded), forwarded);
}

/// One shard finds that trains would pay: the group's other sockets take
/// them too, idle ones included.
#[test]
fn a_shard_that_turns_gro_on_does_so_for_its_group() {
    let mut s = shards(4, &cfg(UdpGro::Auto));
    let src = UdpSocket::bind("127.0.0.1:0").unwrap();
    let train: Vec<_> = (0..40).map(|_| stray(102, 200)).collect();
    for _ in 0..4 {
        send_train(&src, s.group.local_addr(), &train);
        s.run(40);
    }
    for (i, e) in s.engines.iter().enumerate() {
        assert!(e.io_stats().gro_active, "shard {i}");
    }
    let st = s.engines[2].io_stats();
    assert!(st.gro_trains > 0 && st.gro_trains < 4, "{st:?}");
    assert_eq!(st.recv_packets, 160);
}

/// Without kernel steering the engines forward anyway: trains are no worse
/// there than single datagrams, and stay.
#[test]
fn forwarding_groups_keep_gro() {
    let mut c = cfg(UdpGro::On);
    c.shard_kernel_steering = false;
    let mut s = shards(3, &c);
    let src = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mixed: Vec<_> = (0..30).map(|i| stray(300 + i % 3, 200)).collect();
    send_train(&src, s.group.local_addr(), &mixed);
    s.run(30);
    assert_eq!(s.sum(|x| x.shard_forwarded), 20);
    assert_eq!(s.sum(|x| x.shard_received), 20);
    assert!(s.engines.iter().all(|e| e.io_stats().gro_active));
}
