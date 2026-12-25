//! Several engines on one UDP port (`ShardGroup`): connection ids are
//! partitioned per shard, the kernel steers by connection id on Linux, and
//! the engines forward among themselves everywhere else.
#![cfg(unix)] // several sockets on one port need SO_REUSEPORT

use mio::{Poll, Token, Waker};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, SessionConfig};
use wavey_rt_mio::{Engine, EngineConfig, EngineStats, ShardGroup, ShardMismatch};

const ANY: &str = "127.0.0.1:0";

fn any() -> SocketAddr {
    ANY.parse().unwrap()
}

fn session_cfg() -> SessionConfig {
    SessionConfig {
        latency_us: 20_000,
        fec_mode: FecMode::Off,
        ring_slots: 256,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    }
}

/// A shard group whose engines all live on one poll (the tests drive every
/// shard from one thread; the queues are the same as across threads). They
/// share the poll's waker: mio allows one per poll, and asserts it in debug
/// builds.
struct Shards {
    group: ShardGroup,
    _poll: Poll,
    engines: Vec<Engine>,
}

fn shards(count: usize, cfg: &EngineConfig) -> Shards {
    let group = ShardGroup::bind(any(), count, cfg).unwrap();
    let poll = Poll::new().unwrap();
    let waker = Arc::new(Waker::new(poll.registry(), Token(1_000)).unwrap());
    let engines = (0..count)
        .map(|i| {
            let waker = Arc::clone(&waker);
            let mut e = group.engine(i, poll.registry(), Token(i), waker).unwrap();
            e.set_listen_config(session_cfg());
            assert_eq!(e.shard(), Some((i, count)));
            e
        })
        .collect();
    Shards {
        group,
        _poll: poll,
        engines,
    }
}

impl Shards {
    fn service(&mut self) {
        let now = Instant::now();
        for e in &mut self.engines {
            e.service(now).unwrap();
        }
    }

    /// Runs the shards until nothing forwarded is still in a mailbox (the
    /// peers have stopped sending by now).
    fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            std::thread::sleep(Duration::from_millis(2));
            self.service();
            let st = self.stats();
            let forwarded: u64 = st.iter().map(|x| x.shard_forwarded).sum();
            let received: u64 = st.iter().map(|x| x.shard_received).sum();
            if forwarded == received {
                return;
            }
            assert!(Instant::now() < deadline, "mailboxes drain: {st:?}");
        }
    }

    fn stats(&self) -> Vec<EngineStats> {
        self.engines.iter().map(Engine::io_stats).collect()
    }
}

struct Caller {
    _poll: Poll,
    engine: Engine,
    id: u32,
}

fn callers(n: usize, dst: SocketAddr) -> Vec<Caller> {
    (0..n)
        .map(|i| {
            let poll = Poll::new().unwrap();
            let mut engine = Engine::bind(poll.registry(), Token(i), any(), false).unwrap();
            let id = engine.connect(Instant::now(), dst, session_cfg());
            Caller {
                _poll: poll,
                engine,
                id,
            }
        })
        .collect()
}

/// Twelve callers join a four-shard port, then media flows both ways.
/// Returns the group's stats and the number of shards that own sessions.
fn join_and_exchange(cfg: &EngineConfig) -> (Shards, usize) {
    let mut s = shards(4, cfg);
    let mut cs = callers(12, s.group.local_addr());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cs.iter().all(|c| c.engine.is_connected(c.id)) {
        assert!(Instant::now() < deadline, "every caller connects: {:?}", s.stats());
        for c in &mut cs {
            c.engine.service(Instant::now()).unwrap();
        }
        s.service();
        std::thread::sleep(Duration::from_micros(200));
    }
    // Every accepted session got an id that names its shard.
    let mut owners: Vec<Vec<u32>> = Vec::new();
    for (i, e) in s.engines.iter_mut().enumerate() {
        let mut ids = Vec::new();
        while let Some(id) = e.pop_accepted() {
            assert_ne!(id, 0);
            assert_eq!(id as usize % 4, i, "id {id:#x} accepted by shard {i}");
            assert_eq!(s.group.shard_of(id), i);
            ids.push(id);
        }
        owners.push(ids);
    }
    assert_eq!(owners.iter().map(Vec::len).sum::<usize>(), 12);
    let used = owners.iter().filter(|ids| !ids.is_empty()).count();

    // Callers to shards, and shards back to their callers.
    let unit = [0x5Au8; 700];
    const UNITS: u32 = 40;
    let (mut up, mut down) = (0u32, 0u32);
    let want = 12 * UNITS;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut frame = 0;
    while up < want || down < want {
        assert!(
            Instant::now() < deadline,
            "up {up} down {down} of {want}: {:?}",
            s.stats()
        );
        let now = Instant::now();
        if frame < UNITS {
            for c in &mut cs {
                assert!(c
                    .engine
                    .send_unit(now, c.id, frame, 0, 1, Priority::Ref, &unit)
                    .is_some());
            }
            for (e, ids) in s.engines.iter_mut().zip(&owners) {
                for &id in ids {
                    assert!(e
                        .send_unit(now, id, frame, 0, 1, Priority::Ref, &unit)
                        .is_some());
                }
            }
            frame += 1;
        }
        for c in &mut cs {
            c.engine.service(Instant::now()).unwrap();
            while c.engine.recv_any_with(Instant::now(), |_, _, _| ()).is_some() {
                down += 1;
            }
        }
        s.service();
        for e in &mut s.engines {
            while e.recv_any_with(Instant::now(), |_, _, _| ()).is_some() {
                up += 1;
            }
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert_eq!((up, down), (want, want));
    s.settle();
    (s, used)
}

#[test]
fn shard_group_serves_one_port_from_four_engines() {
    let (s, used) = join_and_exchange(&EngineConfig::default());
    let st = s.stats();
    println!("kernel steering {}: {st:?}", s.group.kernel_steering());
    assert!(st.iter().all(|x| x.shard_dropped == 0));
    let forwarded: u64 = st.iter().map(|x| x.shard_forwarded).sum();
    let received: u64 = st.iter().map(|x| x.shard_received).sum();
    assert_eq!(forwarded, received);
    if cfg!(any(target_os = "linux", target_os = "android")) {
        // The kernel put every datagram on its owner's socket, and its
        // address hash spread the twelve callers over several shards.
        assert!(s.group.kernel_steering());
        assert_eq!(forwarded, 0, "{st:?}");
        assert!(used >= 2, "all callers on one shard");
        assert!(st.iter().filter(|x| x.recv_packets > 0).count() >= 2);
    } else {
        assert!(!s.group.kernel_steering());
        assert!(used >= 2, "all callers on one shard");
    }
}

#[test]
fn shard_group_forwards_when_the_kernel_does_not_steer() {
    let mut cfg = EngineConfig::default();
    cfg.shard_kernel_steering = false;
    let (s, used) = join_and_exchange(&cfg);
    let st = s.stats();
    println!("forwarding only: {st:?}");
    assert!(!s.group.kernel_steering());
    assert!(used >= 2, "the address hash spreads callers");
    let forwarded: u64 = st.iter().map(|x| x.shard_forwarded).sum();
    let received: u64 = st.iter().map(|x| x.shard_received).sum();
    assert!(forwarded > 0, "{st:?}");
    assert_eq!(forwarded, received);
    assert!(st.iter().all(|x| x.shard_dropped == 0));
}

/// Shards that call out: the answers carry the caller's own id, so they
/// come back to the shard that sent the hello.
fn outbound(cfg: &EngineConfig) -> Vec<EngineStats> {
    let mut s = shards(3, cfg);
    let lpoll = Poll::new().unwrap();
    let mut lst = Engine::bind(lpoll.registry(), Token(0), any(), false).unwrap();
    lst.set_listen_config(session_cfg());
    let now = Instant::now();
    let mut ids: Vec<Vec<u32>> = Vec::new();
    for (i, e) in s.engines.iter_mut().enumerate() {
        let mine: Vec<u32> = (0..4)
            .map(|_| e.connect(now, lst.local_addr(), session_cfg()))
            .collect();
        assert!(mine.iter().all(|&id| id != 0 && id as usize % 3 == i));
        ids.push(mine);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut accepted = Vec::new();
    let all = |s: &Shards, ids: &[Vec<u32>]| {
        s.engines
            .iter()
            .zip(ids)
            .all(|(e, mine)| mine.iter().all(|&id| e.is_connected(id)))
    };
    while !all(&s, &ids) {
        assert!(Instant::now() < deadline, "outbound connects: {:?}", s.stats());
        lst.service(Instant::now()).unwrap();
        s.service();
        std::thread::sleep(Duration::from_micros(200));
    }
    while let Some(id) = lst.pop_accepted() {
        accepted.push(id);
    }
    assert_eq!(accepted.len(), 12);
    let unit = [7u8; 500];
    let mut got = 0;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut frame = 0u32;
    while got < 12 * 20 {
        assert!(Instant::now() < deadline, "got {got}: {:?}", s.stats());
        if frame < 20 {
            for &id in &accepted {
                assert!(lst
                    .send_unit(Instant::now(), id, frame, 0, 1, Priority::Ref, &unit)
                    .is_some());
            }
            frame += 1;
        }
        lst.service(Instant::now()).unwrap();
        s.service();
        for e in &mut s.engines {
            while e.recv_any_with(Instant::now(), |_, _, _| ()).is_some() {
                got += 1;
            }
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    s.stats()
}

#[test]
fn outbound_sessions_of_a_shard_get_their_answers() {
    let st = outbound(&EngineConfig::default());
    if cfg!(any(target_os = "linux", target_os = "android")) {
        assert_eq!(st.iter().map(|x| x.shard_forwarded).sum::<u64>(), 0, "{st:?}");
        assert!(st.iter().all(|x| x.recv_packets > 0), "{st:?}");
    }
    let mut cfg = EngineConfig::default();
    cfg.shard_kernel_steering = false;
    let st = outbound(&cfg);
    assert!(st.iter().all(|x| x.shard_dropped == 0));
}

/// Many sessions from one address still spread over the shards (a
/// ClientHello is steered by the caller's id, not by its address), and the
/// hello carries that id where the steering rule reads it.
///
/// `late`: the listener first runs 60 ms after the callers, so the 50 ms
/// retry sends all 24 hellos again in one batch. Every hello has
/// connection id 0 and the same size and destination: they must still
/// leave as separate datagrams, because a GSO train reaches a loopback
/// receiver uncut and the kernel would steer all of it by its first hello.
fn join_burst_from_one_engine(kernel: bool, late: bool) {
    let mut cfg = EngineConfig::default();
    cfg.shard_kernel_steering = kernel;
    let mut s = shards(4, &cfg);
    let poll = Poll::new().unwrap();
    let mut caller = Engine::bind(poll.registry(), Token(0), any(), false).unwrap();
    let ids: Vec<u32> = (0..24)
        .map(|_| caller.connect(Instant::now(), s.group.local_addr(), session_cfg()))
        .collect();
    if late {
        std::thread::sleep(Duration::from_millis(60));
        caller.service(Instant::now()).unwrap();
        let st = caller.io_stats();
        assert_eq!(st.send_packets, 48, "24 hellos and their retries: {st:?}");
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ids.iter().all(|&id| caller.is_connected(id)) {
        assert!(Instant::now() < deadline, "{:?}", s.stats());
        caller.service(Instant::now()).unwrap();
        s.service();
        std::thread::sleep(Duration::from_micros(200));
    }
    s.settle();
    let st = s.stats();
    // Each shard accepted exactly the callers whose id names it.
    for (i, x) in st.iter().enumerate() {
        let mine = ids.iter().filter(|&&id| id as usize % 4 == i).count() as u64;
        assert_eq!(x.hello_accepted, mine, "shard {i}: {st:?}");
    }
    assert!(st.iter().filter(|x| x.hello_accepted > 0).count() >= 2);
    let forwarded: u64 = st.iter().map(|x| x.shard_forwarded).sum();
    let ct = caller.io_stats();
    println!(
        "join burst kernel={kernel} late={late}: forwarded {forwarded} {:?}, caller trains {} segments {}",
        st.iter().map(|x| x.shard_forwarded).collect::<Vec<_>>(),
        ct.gso_trains,
        ct.gso_segments
    );
    // Nothing but hellos left this engine: none of it as a train.
    assert_eq!((ct.gso_trains, ct.gso_segments), (0, 0), "{ct:?}");
    if kernel && cfg!(any(target_os = "linux", target_os = "android")) {
        assert_eq!(forwarded, 0, "{st:?}");
    }
}

#[test]
fn sessions_from_one_address_spread_over_the_shards() {
    for kernel in [true, false] {
        join_burst_from_one_engine(kernel, false);
    }
}

#[test]
fn retried_hello_burst_is_steered_hello_by_hello() {
    for kernel in [true, false] {
        join_burst_from_one_engine(kernel, true);
    }
}

#[test]
fn connection_ids_are_partitioned_per_shard() {
    for count in [1usize, 2, 3, 7, 64] {
        let group = ShardGroup::bind(any(), count, &EngineConfig::default()).unwrap();
        assert_eq!(group.count(), count);
        let poll = Poll::new().unwrap();
        let peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let mut seen = HashSet::new();
        let waker = Arc::new(Waker::new(poll.registry(), Token(900)).unwrap());
        for index in [0, count / 2, count - 1] {
            let Ok(mut e) = group.engine(index, poll.registry(), Token(index), waker.clone())
            else {
                continue; // the same index twice when count is small
            };
            let mut ids = Vec::new();
            for _ in 0..300 {
                let id = e.add_session(peer, session_cfg(), None);
                assert!(id != 0 && id as usize % count == index, "{id:#x} on {index}/{count}");
                assert!(seen.insert(id), "id {id:#x} handed out twice");
                ids.push(id);
            }
            // Slots are reused under new generations, still in the shard.
            for &id in &ids[..150] {
                assert!(e.remove_session(id));
            }
            for _ in 0..150 {
                let id = e.add_session(peer, session_cfg(), None);
                assert!(id != 0 && id as usize % count == index);
                assert!(e.stats(id).is_some());
            }
            for &id in &ids[..150] {
                assert!(e.stats(id).is_none(), "a removed id stays dead");
            }
            for &id in &ids[150..] {
                assert!(e.stats(id).is_some());
            }
            // A second engine for the same shard is refused.
            assert!(group.engine(index, poll.registry(), Token(index), waker.clone()).is_err());
        }
    }
    assert!(ShardGroup::bind(any(), 0, &EngineConfig::default()).is_err());
    assert!(ShardGroup::bind(any(), 65, &EngineConfig::default()).is_err());
}

#[test]
fn override_ids_of_another_shard_are_refused() {
    let mut s = shards(4, &EngineConfig::default());
    let peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
    assert_eq!(
        s.engines[1].try_add_session(peer, session_cfg(), Some(0x1002)),
        Err(ShardMismatch {
            conn_id: 0x1002,
            owner: 2
        })
    );
    assert_eq!(
        s.engines[2].try_add_session(peer, session_cfg(), Some(0x1002)),
        Ok(0x1002)
    );
    assert!(s.engines[2].stats(0x1002).is_some());
    let auto = s.engines[1].try_add_session(peer, session_cfg(), None).unwrap();
    assert_eq!(auto % 4, 1);
    // Outside a group nothing is refused.
    let poll = Poll::new().unwrap();
    let mut plain = Engine::bind(poll.registry(), Token(0), any(), false).unwrap();
    assert_eq!(plain.shard(), None);
    assert_eq!(plain.try_add_session(peer, session_cfg(), Some(0x1002)), Ok(0x1002));
}

/// A shard that never runs: the others shed what its bounded queue cannot
/// hold, and it takes the queued datagrams when it does run.
#[test]
fn forwarding_to_a_stalled_shard_is_bounded() {
    let mut cfg = EngineConfig::default();
    cfg.shard_kernel_steering = false;
    let mut s = shards(2, &cfg);
    let dst = s.group.local_addr();
    let peer = std::net::UdpSocket::bind(ANY).unwrap();
    let peer_addr = peer.local_addr().unwrap();
    // Without steering the OS gives this peer's datagrams to one of the
    // two sockets: find out which (`reader`); the other shard stalls.
    // (Too short to carry a connection id: read, never forwarded.)
    peer.send_to(&[0u8; 6], dst).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    s.service();
    let reader = (0..2)
        .find(|&i| s.engines[i].io_stats().recv_packets == 1)
        .expect("one shard read the probe");
    let stalled = 1 - reader;
    // A session on the stalled shard; routing reads only the header's
    // connection id, so a bare header with that id is enough.
    let id = s.engines[stalled].add_session(peer_addr, session_cfg(), None);
    assert_eq!(id as usize % 2, stalled);
    let mut dgram = [0u8; 64];
    dgram[4..8].copy_from_slice(&id.to_be_bytes());
    let base = s.engines[reader].io_stats();
    // One datagram per receive pass is one queue entry: 256 fit.
    for n in 1..=260u64 {
        peer.send_to(&dgram, dst).unwrap();
        let t = Instant::now();
        while s.engines[reader].io_stats().recv_packets != base.recv_packets + n {
            assert!(t.elapsed() < Duration::from_secs(2), "datagram {n} arrives");
            s.engines[reader].service(Instant::now()).unwrap();
        }
    }
    let st = s.engines[reader].io_stats();
    assert_eq!(st.shard_forwarded - base.shard_forwarded, 256, "{st:?}");
    assert_eq!(st.shard_dropped - base.shard_dropped, 4, "{st:?}");
    // The stalled shard runs again and takes everything that was queued.
    let before = s.engines[stalled].io_stats().shard_received;
    s.engines[stalled].service(Instant::now()).unwrap();
    assert_eq!(s.engines[stalled].io_stats().shard_received - before, 256);
    // And the path is open again.
    peer.send_to(&dgram, dst).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    s.engines[reader].service(Instant::now()).unwrap();
    s.engines[stalled].service(Instant::now()).unwrap();
    assert_eq!(s.engines[reader].io_stats().shard_forwarded - base.shard_forwarded, 257);
    assert_eq!(s.engines[stalled].io_stats().shard_received - before, 257);
}
