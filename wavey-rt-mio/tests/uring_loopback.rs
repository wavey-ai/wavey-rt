//! Loopback tests for the `io_uring` UDP datapath.
//!
//! Run in a Linux VM with io_uring allowed, e.g.
//! `docker run --security-opt seccomp=unconfined ...`. Where the probe says
//! io_uring is unavailable (Docker's default seccomp profile,
//! `kernel.io_uring_disabled`), every test prints `SKIP` and passes.
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::uring::{
    self, BufferKind, BufferMode, Config, Event, PushError, Ring, MAX_GSO_SEGMENTS,
};

/// `None` (and a SKIP line) when io_uring cannot be used here.
fn ring_with(cfg: &Config) -> Option<Ring> {
    match uring::probe() {
        Ok(_) => Some(Ring::new(cfg).expect("probe passed but Ring::new failed")),
        Err(e) => {
            eprintln!("SKIP: {e}");
            None
        }
    }
}

fn udp() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s
}

fn pair() -> (UdpSocket, UdpSocket) {
    let (a, b) = (udp(), udp());
    a.connect(b.local_addr().unwrap()).unwrap();
    b.connect(a.local_addr().unwrap()).unwrap();
    (a, b)
}

/// Deterministic datagram: 8-byte sequence number then a byte pattern.
fn fill(seq: u64, buf: &mut [u8]) {
    buf[..8].copy_from_slice(&seq.to_le_bytes());
    let mut x = seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    for b in &mut buf[8..] {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
}

fn len_for(seq: u64) -> usize {
    8 + (seq as usize * 131) % 1393
}

fn check(data: &[u8]) -> u64 {
    assert!(data.len() >= 8, "short datagram: {}", data.len());
    let seq = u64::from_le_bytes(data[..8].try_into().unwrap());
    assert_eq!(data.len(), len_for(seq), "length of datagram {seq}");
    let mut want = vec![0u8; data.len()];
    fill(seq, &mut want);
    assert_eq!(data, &want[..], "content of datagram {seq}");
    seq
}

fn set_no_check(sock: &UdpSocket) {
    let one: libc::c_int = 1;
    // SAFETY: plain setsockopt with a live int.
    let rc = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NO_CHECK,
            (&raw const one).cast(),
            4,
        )
    };
    assert_eq!(rc, 0);
}

#[test]
fn probe_is_consistent() {
    match uring::probe() {
        Ok(caps) => {
            eprintln!("io_uring caps: {caps:?}");
            assert!(uring::is_available());
            assert_eq!(uring::probe(), Ok(caps), "cached result is stable");
            let ring = Ring::new(&Config::default()).unwrap();
            assert_eq!(ring.buffer_kind(), caps.buffer_kind);
            assert_eq!(ring.defer_taskrun(), caps.defer_taskrun);
            assert!(!ring.registered_ring_fd(), "set by the first submit");
            assert!(!ring.fixed_files(), "off by default");
            let fixed = Config {
                fixed_files: true,
                ..Config::default()
            };
            assert_eq!(Ring::new(&fixed).unwrap().fixed_files(), caps.fixed_files);
        }
        Err(e) => {
            eprintln!("SKIP: {e}");
            assert!(!uring::is_available());
            let err = Ring::new(&Config::default()).err().unwrap();
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        }
    }
}

/// 100,000 datagrams of varying length echoed between two rings on two
/// threads: unconnected server (RECVMSG with source address, reply with
/// SEND + address) and connected client (RECV, SEND). Every byte checked.
fn echo(total: u64, cfg: Config) {
    let Some(mut server) = ring_with(&cfg) else {
        return;
    };
    let mut client = Ring::new(&cfg).unwrap();
    let ssock = udp();
    let saddr = ssock.local_addr().unwrap();
    let csock = udp();
    csock.connect(saddr).unwrap();
    let caddr = csock.local_addr().unwrap();

    let sid = server.register_socket(&ssock, 77).unwrap();
    server.arm_recv_from(sid).unwrap();
    drop(ssock); // the ring keeps the socket alive
    let stop = Arc::new(AtomicBool::new(false));
    let echoed = Arc::new(AtomicU64::new(0));
    let waker = server.waker().unwrap();

    let srv = {
        let (stop, echoed) = (Arc::clone(&stop), Arc::clone(&echoed));
        // The ring is built here and moved to its thread before first use.
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(Ordering::Acquire) {
                server.submit_and_wait(1, None).unwrap();
                let (mut cq, mut tx) = server.split();
                while let Some(ev) = cq.next() {
                    match ev {
                        Event::Recv {
                            token,
                            addr,
                            data,
                            truncated,
                            ..
                        } => {
                            assert_eq!(token, 77);
                            assert_eq!(addr, Some(caddr));
                            assert!(!truncated);
                            // Echo while still borrowing the datagram.
                            tx.push_send_to(sid, caddr, data).unwrap();
                            n += 1;
                        }
                        Event::Wake => {}
                        other => panic!("server: unexpected {other:?}"),
                    }
                }
            }
            echoed.store(n, Ordering::Release);
            server.stats()
        })
    };

    let cid = client.register_socket(&csock, 5).unwrap();
    client.arm_recv(cid).unwrap();
    const WINDOW: u64 = 48;
    let (mut sent, mut got) = (0u64, 0u64);
    let mut scratch = [0u8; 1500];
    let mut seen = vec![false; total as usize];
    let t0 = Instant::now();
    while got < total {
        while sent < total && sent - got < WINDOW {
            let len = len_for(sent);
            // Alternate the copy API and the in-place API.
            if sent % 2 == 0 {
                fill(sent, &mut scratch[..len]);
                client.push_send(cid, &scratch[..len]).unwrap();
            } else {
                let mut buf = client.reserve(cid, None, 1500).unwrap();
                fill(sent, &mut buf[..len]);
                buf.commit(len).unwrap();
            }
            sent += 1;
        }
        client
            .submit_and_wait(1, Some(Duration::from_secs(5)))
            .unwrap();
        let mut cq = client.completions();
        let mut any = false;
        while let Some(ev) = cq.next() {
            match ev {
                Event::Recv {
                    token, addr, data, ..
                } => {
                    assert_eq!(token, 5);
                    assert_eq!(addr, None);
                    let seq = check(data);
                    assert!(!seen[seq as usize], "duplicate {seq}");
                    seen[seq as usize] = true;
                    got += 1;
                    any = true;
                }
                other => panic!("client: unexpected {other:?}"),
            }
        }
        drop(cq);
        assert!(
            any || t0.elapsed() < Duration::from_secs(60),
            "stalled at {got}/{total}"
        );
    }
    stop.store(true, Ordering::Release);
    assert!(waker.wake());
    let sstats = srv.join().unwrap();
    let cstats = client.stats();
    assert_eq!(echoed.load(Ordering::Acquire), total);
    assert_eq!(cstats.datagrams, total);
    assert_eq!(cstats.sends, total);
    assert_eq!(cstats.send_errors + sstats.send_errors, 0);
    // Successful sends are not reaped: the CQ carried receives (plus the
    // odd re-arm) only.
    assert!(cstats.cqes < total + 64, "client cqes {}", cstats.cqes);
    // One syscall per turn: far fewer enters than datagrams.
    assert!(cstats.enters <= total, "client enters {}", cstats.enters);
    eprintln!(
        "echo {total}: {:?}, client {cstats:?}, server {sstats:?}",
        t0.elapsed()
    );
}

#[test]
fn echo_100k_datagrams() {
    echo(100_000, Config::default());
}

#[test]
fn echo_legacy_provide_buffers() {
    let cfg = Config {
        buffer_mode: BufferMode::Legacy,
        ..Config::default()
    };
    if let Some(r) = ring_with(&cfg) {
        assert_eq!(r.buffer_kind(), BufferKind::Legacy);
    }
    echo(20_000, cfg);
}

#[test]
fn echo_coop_taskrun_dup_fds_plain_ring_fd() {
    let cfg = Config {
        defer_taskrun: false,
        fixed_files: false,
        registered_ring_fd: false,
        ..Config::default()
    };
    if let Some(r) = ring_with(&cfg) {
        assert!(!r.defer_taskrun());
        assert!(!r.fixed_files());
    }
    echo(20_000, cfg);
}

#[test]
fn echo_registered_ring_fd_fixed_files() {
    let cfg = Config {
        fixed_files: true,
        registered_ring_fd: true,
        ..Config::default()
    };
    if let Some(mut r) = ring_with(&cfg) {
        r.submit().unwrap();
        assert!(r.registered_ring_fd());
        assert!(r.fixed_files());
    }
    echo(20_000, cfg);
}

/// With 4 receive buffers and 64 datagrams queued in the socket, the
/// kernel ends the multishot with ENOBUFS over and over; the ring re-arms
/// it each turn and every datagram arrives, in order.
fn enobufs_rearm(mode: BufferMode) {
    let cfg = Config {
        recv_buffers: 4,
        buffer_mode: mode,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    let (a, b) = pair();
    let id = ring.register_socket(&a, 1).unwrap();
    ring.arm_recv(id).unwrap();
    let mut buf = [0u8; 1500];
    for seq in 0..64u64 {
        let len = len_for(seq);
        fill(seq, &mut buf[..len]);
        b.send(&buf[..len]).unwrap();
    }
    let mut next = 0u64;
    let t0 = Instant::now();
    while next < 64 {
        assert!(t0.elapsed() < Duration::from_secs(10), "stalled at {next}");
        ring.submit_and_wait(1, Some(Duration::from_millis(100)))
            .unwrap();
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::Recv { data, .. } => {
                    assert_eq!(check(data), next, "order");
                    next += 1;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    let st = ring.stats();
    assert!(st.enobufs >= 1, "expected ENOBUFS terminations: {st:?}");
    assert!(st.arms >= 2, "expected re-arms: {st:?}");
    assert_eq!(st.datagrams, 64);
    // Still armed afterwards.
    fill(64, &mut buf[..len_for(64)]);
    b.send(&buf[..len_for(64)]).unwrap();
    ring.submit_and_wait(1, Some(Duration::from_secs(2)))
        .unwrap();
    let mut cq = ring.completions();
    assert!(matches!(cq.next(), Some(Event::Recv { data, .. }) if check(data) == 64));
}

#[test]
fn rearm_after_buffer_exhaustion() {
    enobufs_rearm(BufferMode::Auto);
}

#[test]
fn rearm_after_buffer_exhaustion_legacy() {
    enobufs_rearm(BufferMode::Legacy);
}

/// A completion queue smaller than the burst: nothing is lost or reordered
/// (the kernel parks what does not fit, or ends the multishot, depending on
/// version; the ring copes with both).
#[test]
fn burst_larger_than_completion_queue() {
    let cfg = Config {
        sq_entries: 128,
        cq_entries: 128,
        recv_buffers: 1024,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    let (a, b) = pair();
    let id = ring.register_socket(&a, 1).unwrap();
    ring.arm_recv(id).unwrap();
    ring.submit().unwrap();
    // Small datagrams: the whole burst must fit the socket's receive buffer,
    // because nothing is read until the ring enters the kernel.
    const N: u64 = 200;
    for seq in 0..N {
        b.send(&(seq ^ 0xa5a5_5a5a).to_le_bytes()).unwrap();
    }
    let mut next = 0u64;
    let t0 = Instant::now();
    while next < N {
        assert!(t0.elapsed() < Duration::from_secs(10), "stalled at {next}");
        ring.submit_and_wait(1, Some(Duration::from_millis(100)))
            .unwrap();
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::Recv { data, .. } => {
                    assert_eq!(&*data, &(next ^ 0xa5a5_5a5a).to_le_bytes(), "order");
                    next += 1;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    let st = ring.stats();
    eprintln!("burst over a 128-entry CQ: {st:?}");
    assert_eq!(st.datagrams, N);
    assert!(st.enters >= 3, "the burst cannot fit one CQ: {st:?}");
}

/// A connected socket whose peer port is closed: the ICMP error ends the
/// multishot with ECONNREFUSED. The ring reports it, re-arms, and the
/// socket receives again once the peer exists.
#[test]
fn rearm_after_socket_error() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let a = udp();
    let dead = udp();
    let peer_addr = dead.local_addr().unwrap();
    drop(dead);
    a.connect(peer_addr).unwrap();
    let id = ring.register_socket(&a, 9).unwrap();
    ring.arm_recv(id).unwrap();
    ring.push_send(id, b"anyone there?").unwrap();
    let mut refused = false;
    let t0 = Instant::now();
    while !refused && t0.elapsed() < Duration::from_secs(5) {
        ring.submit_and_wait(1, Some(Duration::from_millis(100)))
            .unwrap();
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::RecvError {
                    token,
                    errno,
                    rearmed,
                    ..
                } => {
                    assert_eq!((token, errno), (9, libc::ECONNREFUSED));
                    assert!(rearmed);
                    refused = true;
                }
                // The error may also surface on a later send.
                Event::SendError { errno, .. } => assert_eq!(errno, libc::ECONNREFUSED),
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    assert!(refused, "no ECONNREFUSED reported");
    // The peer appears on the same port: datagrams flow again.
    let peer = UdpSocket::bind(peer_addr).unwrap();
    peer.send_to(b"here now", a.local_addr().unwrap()).unwrap();
    let mut got = false;
    let t0 = Instant::now();
    while !got && t0.elapsed() < Duration::from_secs(5) {
        ring.submit_and_wait(1, Some(Duration::from_millis(100)))
            .unwrap();
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            if let Event::Recv { data, .. } = ev {
                assert_eq!(&*data, b"here now");
                got = true;
            }
        }
    }
    assert!(got, "receive was not re-armed");
    assert!(ring.stats().arms >= 2);
}

fn recv_n(sock: &UdpSocket, n: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(n);
    let mut buf = [0u8; 2048];
    for i in 0..n {
        let len = sock
            .recv(&mut buf)
            .unwrap_or_else(|e| panic!("datagram {i}/{n}: {e}"));
        out.push(buf[..len].to_vec());
    }
    out
}

fn assert_nothing_more(sock: &UdpSocket) {
    sock.set_nonblocking(true).unwrap();
    let mut buf = [0u8; 2048];
    assert!(sock.recv(&mut buf).is_err(), "unexpected extra datagram");
    sock.set_nonblocking(false).unwrap();
}

fn train(segs: usize, seg: usize, last: usize, salt: u8) -> Vec<u8> {
    let len = (segs - 1) * seg + last;
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add((i / seg) as u8) ^ salt)
        .collect()
}

fn assert_train(got: &[Vec<u8>], bytes: &[u8], seg: usize) {
    let want: Vec<&[u8]> = bytes.chunks(seg).collect();
    assert_eq!(got.len(), want.len());
    for (i, (g, w)) in got.iter().zip(&want).enumerate() {
        assert_eq!(g.as_slice(), *w, "segment {i}");
    }
}

/// One SENDMSG with an inline UDP_SEGMENT cmsg arrives as N datagrams:
/// connected, to an address, and built in place.
#[test]
fn gso_train_arrives_as_datagrams() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    // Connected, copy API.
    let (a, b) = pair();
    let id = ring.register_socket(&a, 1).unwrap();
    let t1 = train(17, 1200, 333, 0x11);
    ring.push_send_gso(id, None, &t1, 1200).unwrap();
    assert_eq!(ring.pending_sqes(), 1, "a train is one SQE");
    // Unconnected, to an address, in place.
    let u = udp();
    let rcv = udp();
    let uid = ring.register_socket(&u, 2).unwrap();
    let t2 = train(MAX_GSO_SEGMENTS, 1000, 1000, 0x22);
    let mut buf = ring
        .reserve(uid, Some(rcv.local_addr().unwrap()), 65_000)
        .unwrap();
    buf[..t2.len()].copy_from_slice(&t2);
    buf.commit_gso(t2.len(), 1000).unwrap();
    // A "train" of one segment is a plain datagram.
    ring.push_send_gso(id, None, b"single", 1200).unwrap();
    let before = ring.stats().enters;
    assert_eq!(ring.pending_sqes(), 3);
    ring.submit().unwrap();
    assert_eq!(ring.stats().enters, before + 1, "one syscall for all three");
    assert_eq!(ring.ready(), 0, "successful sends leave no completion");

    assert_train(&recv_n(&b, 17), &t1, 1200);
    assert_eq!(recv_n(&b, 1)[0], b"single");
    assert_train(&recv_n(&rcv, MAX_GSO_SEGMENTS), &t2, 1000);
    assert_nothing_more(&b);
    assert_nothing_more(&rcv);
    assert!(ring.gso_enabled(id) && ring.gso_enabled(uid));
    let st = ring.stats();
    assert_eq!((st.sends, st.send_errors, st.gso_fallbacks), (3, 0, 0));

    // Argument checks: nothing queued, nothing lost silently.
    assert_eq!(
        ring.push_send_gso(id, None, &[0u8; 6500], 100),
        Err(PushError::InvalidGso),
        "65 segments"
    );
    assert_eq!(
        ring.push_send_gso(id, None, &t1, 0),
        Err(PushError::InvalidGso)
    );
    assert_eq!(ring.pending_sqes(), 0);
}

/// SO_NO_CHECK makes the kernel refuse UDP_SEGMENT (EINVAL) while plain
/// sends still work: the ring re-sends the refused train as plain
/// datagrams in the same turn and stops using GSO on that socket.
#[test]
fn gso_refused_falls_back_to_plain_sends() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let (a, b) = pair();
    set_no_check(&a);
    let (c, d) = pair(); // a healthy socket in the same batch
    let id = ring.register_socket(&a, 41).unwrap();
    let ok = ring.register_socket(&c, 42).unwrap();
    let t1 = train(9, 1000, 10, 0x33);
    let t2 = train(5, 700, 700, 0x44);
    let t3 = train(3, 1200, 1, 0x55);
    ring.push_send_gso(id, None, &t1, 1000).unwrap();
    ring.push_send_gso(ok, None, &t3, 1200).unwrap();
    ring.push_send_gso(id, None, &t2, 700).unwrap();
    ring.submit().unwrap();
    let mut disabled = 0;
    {
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::GsoDisabled {
                    sock,
                    token,
                    errno,
                    resent,
                    ..
                } => {
                    assert_eq!((sock, token, errno), (id, 41, libc::EINVAL));
                    assert!(resent);
                    disabled += 1;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    assert_eq!(disabled, 2, "both refused trains reported");
    assert!(!ring.gso_enabled(id));
    assert!(ring.gso_enabled(ok));
    // Both refused trains arrived anyway, intact and in order.
    assert_train(&recv_n(&b, 9), &t1, 1000);
    assert_train(&recv_n(&b, 5), &t2, 700);
    assert_train(&recv_n(&d, 3), &t3, 1200);

    // From now on trains on this socket are split up front: no error, no
    // event, one SQE per segment.
    let t4 = train(6, 900, 450, 0x66);
    ring.push_send_gso(id, None, &t4, 900).unwrap();
    assert_eq!(ring.pending_sqes(), 6);
    let mut buf = ring.reserve(id, None, 4 * 800).unwrap();
    let t5 = train(4, 800, 800, 0x77);
    buf.copy_from_slice(&t5);
    buf.commit_gso(t5.len(), 800).unwrap();
    ring.submit().unwrap();
    assert!(ring.completions().next().is_none());
    assert_train(&recv_n(&b, 6), &t4, 900);
    assert_train(&recv_n(&b, 4), &t5, 800);
    assert_nothing_more(&b);
    let st = ring.stats();
    assert_eq!(st.gso_fallbacks, 1);
    assert_eq!(st.send_errors, 0);
}

/// SQ, send-slot and arena exhaustion are reported as back-pressure; after
/// a flush the same push succeeds; every datagram accepted is delivered.
#[test]
fn send_backpressure_is_explicit() {
    let cfg = Config {
        sq_entries: 128,
        send_slots: 8,
        send_arena_bytes: 64 * 1024,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    let (a, b) = pair();
    let id = ring.register_socket(&a, 1).unwrap();
    let mut expect: Vec<Vec<u8>> = Vec::new();

    // 1. Submission queue.
    let mut pushed = 0u64;
    let err = loop {
        let msg = pushed.to_le_bytes();
        match ring.push_send(id, &msg) {
            Ok(()) => {
                expect.push(msg.to_vec());
                pushed += 1;
            }
            Err(e) => break e,
        }
    };
    assert_eq!(err, PushError::SqFull);
    assert!(err.is_backpressure());
    assert_eq!(pushed, 128);
    assert_eq!(ring.sq_free(), 0);
    ring.submit().unwrap();
    assert_eq!(ring.sq_free(), 128);
    ring.push_send(id, b"after flush").unwrap();
    expect.push(b"after flush".to_vec());
    ring.submit().unwrap();
    for (i, d) in recv_n(&b, expect.len()).iter().enumerate() {
        assert_eq!(d, &expect[i], "datagram {i}");
    }

    // 2. Send slots (GSO trains use one each).
    let t = train(2, 100, 50, 0x5a);
    for _ in 0..8 {
        ring.push_send_gso(id, None, &t, 100).unwrap();
    }
    assert_eq!(
        ring.push_send_gso(id, None, &t, 100),
        Err(PushError::SlotsFull)
    );
    ring.submit().unwrap();
    ring.push_send_gso(id, None, &t, 100).unwrap();
    ring.submit().unwrap();
    for _ in 0..9 {
        assert_train(&recv_n(&b, 2), &t, 100);
    }

    // 3. Arena (64 KiB: five 12 KB trains fit, the sixth does not).
    let big = train(10, 1200, 1200, 0x3c);
    let mut n = 0;
    let err = loop {
        match ring.push_send_gso(id, None, &big, 1200) {
            Ok(()) => n += 1,
            Err(e) => break e,
        }
    };
    assert_eq!(err, PushError::ArenaFull);
    assert_eq!(n, 5);
    ring.submit().unwrap();
    for _ in 0..5 {
        assert_train(&recv_n(&b, 10), &big, 1200);
    }
    ring.push_send_gso(id, None, &big, 1200).unwrap();
    ring.submit().unwrap();
    assert_train(&recv_n(&b, 10), &big, 1200);
    assert_nothing_more(&b);

    // 4. Things that can never fit are not back-pressure.
    let e = ring.push_send(id, &vec![0u8; 70_000]).unwrap_err();
    assert_eq!(e, PushError::TooLarge);
    assert!(!e.is_backpressure());
    // A reservation dropped or committed empty queues nothing.
    let _ = ring.reserve(id, None, 1000).unwrap();
    ring.reserve(id, None, 1000).unwrap().commit(0).unwrap();
    assert_eq!(ring.pending_sqes(), 0);
    assert_eq!(ring.stats().send_errors, 0);
    assert!(ring.completions().next().is_none());
}

/// Send slots are for GSO trains only: with the pool used up, plain
/// datagrams still queue (no flush forced on them), and so do the trains
/// of a socket that splits them anyway. The same for the submission
/// queue: a plain datagram needs one entry, whatever the socket's GSO
/// state.
#[test]
fn plain_sends_need_no_send_slot() {
    let cfg = Config {
        sq_entries: 128,
        send_slots: 2,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    let (a, b) = pair();
    let u = udp();
    let peer = udp();
    let peer_addr = peer.local_addr().unwrap();
    let id = ring.register_socket(&a, 1).unwrap();
    let iu = ring.register_socket(&u, 2).unwrap();
    let t = train(3, 100, 100, 0x5a);
    ring.push_send_gso(id, None, &t, 100).unwrap();
    ring.push_send_gso(id, None, &t, 100).unwrap();
    // The pool is empty now.
    assert_eq!(
        ring.push_send_gso(id, None, &t, 100),
        Err(PushError::SlotsFull)
    );
    assert_eq!(
        ring.reserve(id, None, 300).err(),
        Some(PushError::SlotsFull),
        "a reservation that may become a train holds a slot"
    );
    // None of these needs one.
    ring.push_send(id, b"plain").unwrap();
    ring.push_send_to(iu, peer_addr, b"plain to").unwrap();
    ring.push_send_gso(id, None, b"one segment", 100).unwrap();
    let mut buf = ring.reserve_datagram(id, None, 64).unwrap();
    buf[..8].copy_from_slice(b"in place");
    buf.commit(8).unwrap();
    let (mut _cq, mut tx) = ring.split();
    let mut buf = tx.reserve_datagram(iu, Some(peer_addr), 64).unwrap();
    buf[..5].copy_from_slice(b"split");
    buf.commit(5).unwrap();
    drop(_cq);
    // A one-datagram reservation cannot become a train.
    let buf = ring.reserve_datagram(id, None, 300).unwrap();
    assert_eq!(buf.commit_gso(300, 100), Err(PushError::InvalidGso));
    ring.reserve_datagram(id, None, 300)
        .unwrap()
        .commit_gso(80, 100)
        .unwrap(); // one segment: a plain datagram
    // A socket with GSO switched off splits its trains: no slot either.
    ring.set_gso(iu, false).unwrap();
    ring.push_send_gso(iu, Some(peer_addr), &t, 100).unwrap();
    assert_eq!(ring.pending_sqes(), 2 + 6 + 3);
    // ... and its plain datagrams take one queue entry each, to the last.
    while ring.sq_free() > 0 {
        ring.push_send_to(iu, peer_addr, b"fill").unwrap();
    }
    assert_eq!(ring.push_send(id, b"x"), Err(PushError::SqFull));
    let fills = 128 - 11;
    ring.submit().unwrap();
    assert!(ring.completions().next().is_none());

    assert_train(&recv_n(&b, 3), &t, 100);
    assert_train(&recv_n(&b, 3), &t, 100);
    let got = recv_n(&b, 4);
    assert_eq!(got[0], b"plain");
    assert_eq!(got[1], b"one segment");
    assert_eq!(got[2], b"in place");
    assert_eq!(got[3], [0u8; 80]);
    assert_nothing_more(&b);
    let got = recv_n(&peer, 2);
    assert_eq!(got[0], b"plain to");
    assert_eq!(got[1], b"split");
    assert_train(&recv_n(&peer, 3), &t, 100);
    for d in recv_n(&peer, fills) {
        assert_eq!(d, b"fill");
    }
    assert_nothing_more(&peer);
}

/// Many wakers, one write: while a wake is pending, further wakes are an
/// atomic swap. A wake from another thread ends a blocking wait.
#[test]
fn wake_coalesces_across_threads() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let waker = ring.waker().unwrap();
    ring.submit().unwrap(); // arms the poll

    // 8 threads x 1000 wakes before the ring looks: one write.
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let w = waker.clone();
            std::thread::spawn(move || (0..1000).filter(|_| w.wake()).count())
        })
        .collect();
    let wrote: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
    assert_eq!(wrote, 1);
    assert_eq!(waker.writes(), 1);
    ring.submit_and_wait(1, Some(Duration::from_secs(2)))
        .unwrap();
    let mut wakes = 0;
    {
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            assert!(matches!(ev, Event::Wake));
            wakes += 1;
        }
    }
    assert_eq!(wakes, 1);

    // Reaping re-opens the gate: the next wake writes again.
    assert!(waker.wake());
    assert!(!waker.wake());
    assert_eq!(waker.writes(), 2);
    ring.submit_and_wait(1, Some(Duration::from_secs(2)))
        .unwrap();
    assert!(matches!(ring.completions().next(), Some(Event::Wake)));

    // A blocked wait (no timeout) is woken from another thread.
    let w = waker.clone();
    let t0 = Instant::now();
    let h = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        w.wake()
    });
    let n = ring.submit_and_wait(1, None).unwrap();
    let waited = t0.elapsed();
    assert!(h.join().unwrap());
    assert_eq!(n, 1);
    assert!(matches!(ring.completions().next(), Some(Event::Wake)));
    assert!(
        waited >= Duration::from_millis(25) && waited < Duration::from_secs(2),
        "woke after {waited:?}"
    );
    // The ring thread paid no syscall to consume the wakes: 4 enters
    // (arm, 3 waits) for 3 wake events.
    let st = ring.stats();
    assert_eq!(st.wakes, 3);
    assert_eq!(st.enters, 4);
}

/// A timed wait with nothing to do returns `Ok(0)` close to the deadline:
/// never early, and without the 50 us timer slack or millisecond rounding
/// of epoll waits.
#[test]
fn deadline_precision() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let a = udp();
    let id = ring.register_socket(&a, 1).unwrap();
    ring.arm_recv(id).unwrap();
    ring.submit().unwrap();
    for wait_us in [100u64, 500, 2_000] {
        let wait = Duration::from_micros(wait_us);
        let mut over: Vec<Duration> = (0..200)
            .map(|_| {
                let t0 = Instant::now();
                let n = ring.submit_and_wait(1, Some(wait)).unwrap();
                let el = t0.elapsed();
                assert_eq!(n, 0);
                assert!(el >= wait, "returned early: {el:?} < {wait:?}");
                el - wait
            })
            .collect();
        over.sort();
        let (min, p50, p99, max) = (over[0], over[100], over[197], over[199]);
        eprintln!(
            "wait {wait_us} us: overshoot min {min:?} p50 {p50:?} p99 {p99:?} max {max:?}"
        );
        // What the wait itself adds shows in the best case: no millisecond
        // rounding, no 50 us timer slack. The median and tail belong to the
        // scheduler of a shared 4-CPU VM (other tests run in parallel), so
        // they only get a sanity bound.
        assert!(min < Duration::from_micros(100), "best overshoot {min:?}");
        assert!(p50 < Duration::from_millis(5), "median overshoot {p50:?}");
    }
    // The deadline form, and non-blocking forms that skip the syscall.
    let t0 = Instant::now();
    ring.submit_and_wait_until(1, t0 + Duration::from_micros(500))
        .unwrap();
    assert!(t0.elapsed() >= Duration::from_micros(500));
    let enters = ring.stats().enters;
    assert_eq!(ring.submit().unwrap(), 0);
    assert_eq!(ring.submit_and_wait(1, Some(Duration::ZERO)).unwrap(), 0);
    assert_eq!(
        ring.stats().enters,
        enters,
        "nothing to submit, nothing pending: no syscall"
    );
}

/// 256 connected sockets on one ring (the per-viewer fan-out shape), each
/// with its own token; every one receives and sends.
fn many_sockets(fixed_files: bool) {
    const N: usize = 256;
    let cfg = Config {
        fixed_files,
        max_sockets: N as u32,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    assert_eq!(ring.fixed_files(), fixed_files);
    let mut peers = Vec::new();
    let mut ids = Vec::new();
    for k in 0..N {
        let (a, b) = pair();
        let id = ring.register_socket(&a, 1000 + k as u64).unwrap();
        assert_eq!(id.index(), k);
        ring.arm_recv(id).unwrap();
        ids.push(id);
        peers.push(b);
        // `a` is dropped here: the ring holds the socket.
    }
    assert!(ring.register_socket(&peers[0], 0).is_err(), "table is full");
    // All 256 arms go out in the first enter.
    ring.submit().unwrap();
    assert_eq!(ring.stats().arms, N as u64);

    for round in 0..3u8 {
        for (k, p) in peers.iter().enumerate() {
            p.send(&[round, k as u8, (k >> 8) as u8, 0xac]).unwrap();
        }
        let mut seen = vec![false; N];
        let mut got = 0;
        let t0 = Instant::now();
        while got < N {
            assert!(t0.elapsed() < Duration::from_secs(10), "stalled at {got}");
            ring.submit_and_wait(1, Some(Duration::from_millis(100)))
                .unwrap();
            let (mut cq, mut tx) = ring.split();
            while let Some(ev) = cq.next() {
                match ev {
                    Event::Recv {
                        sock, token, data, ..
                    } => {
                        let k = (token - 1000) as usize;
                        assert_eq!(sock, ids[k]);
                        assert_eq!(&*data, &[round, k as u8, (k >> 8) as u8, 0xac]);
                        assert!(!seen[k]);
                        seen[k] = true;
                        got += 1;
                        // Reply with a small GSO train on that socket.
                        let reply = train(3, 400, 100, k as u8 ^ round);
                        tx.push_send_gso(sock, None, &reply, 400).unwrap();
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        ring.submit().unwrap();
        for (k, p) in peers.iter().enumerate() {
            assert_train(&recv_n(p, 3), &train(3, 400, 100, k as u8 ^ round), 400);
        }
    }
    let st = ring.stats();
    assert_eq!(st.datagrams, 3 * N as u64);
    assert_eq!(st.send_errors, 0);
    eprintln!("many sockets (fixed_files={fixed_files}): {st:?}");
}

#[test]
fn many_sockets_fixed_files() {
    many_sockets(true);
}

#[test]
fn many_sockets_dup_fds() {
    many_sockets(false);
}

/// Deregistration stops events at once, invalidates the handle, frees the
/// slot for reuse under a new generation and releases the socket.
#[test]
fn deregister_and_reuse() {
    for fixed_files in [true, false] {
        let cfg = Config {
            fixed_files,
            max_sockets: 2,
            ..Config::default()
        };
        let Some(mut ring) = ring_with(&cfg) else {
            return;
        };
        let (a, b) = pair();
        let a_addr = a.local_addr().unwrap();
        let (c, d) = pair();
        let ia = ring.register_socket(&a, 1).unwrap();
        let ic = ring.register_socket(&c, 2).unwrap();
        ring.arm_recv(ia).unwrap();
        ring.arm_recv(ic).unwrap();
        ring.submit().unwrap();
        drop(a); // only the ring holds socket A now

        b.send(b"before").unwrap();
        d.send(b"keep").unwrap();
        ring.deregister_socket(ia).unwrap();
        // The handle is dead immediately.
        assert_eq!(ring.push_send(ia, b"x"), Err(PushError::InvalidSocket));
        assert!(ring.arm_recv(ia).is_err());
        assert!(ring.deregister_socket(ia).is_err());
        let mut kept = 0;
        for _ in 0..3 {
            ring.submit_and_wait(1, Some(Duration::from_millis(50)))
                .unwrap();
            let mut cq = ring.completions();
            while let Some(ev) = cq.next() {
                match ev {
                    Event::Recv { token: 2, data, .. } => {
                        assert_eq!(&*data, b"keep");
                        kept += 1;
                    }
                    other => panic!("event for a deregistered socket: {other:?}"),
                }
            }
        }
        assert_eq!(kept, 1);
        let rebound = if fixed_files {
            // Fixed files on this kernel: the table slot is cleared, but
            // the kernel keeps the old file until the requests that were
            // in flight (socket C's multishot) end. See `Config::fixed_files`.
            ring.submit().unwrap();
            let s = udp();
            b.connect(s.local_addr().unwrap()).unwrap();
            s
        } else {
            // The ring released socket A: its port can be bound again.
            let t0 = Instant::now();
            loop {
                match UdpSocket::bind(a_addr) {
                    Ok(s) => break s,
                    Err(e) => {
                        assert!(t0.elapsed() < Duration::from_secs(2), "A still open: {e}");
                        ring.submit().unwrap();
                    }
                }
            }
        };
        // The slot is reused under a new generation.
        rebound.connect(b.local_addr().unwrap()).unwrap();
        let ia2 = ring.register_socket(&rebound, 3).unwrap();
        assert_eq!(ia2.index(), ia.index());
        assert_ne!(ia2, ia);
        assert_eq!(ring.push_send(ia, b"x"), Err(PushError::InvalidSocket));
        ring.arm_recv(ia2).unwrap();
        ring.push_send(ia2, b"hello again").unwrap();
        b.send(b"second life").unwrap();
        let mut got = false;
        let t0 = Instant::now();
        while !got {
            assert!(t0.elapsed() < Duration::from_secs(5));
            ring.submit_and_wait(1, Some(Duration::from_millis(50)))
                .unwrap();
            let mut cq = ring.completions();
            while let Some(ev) = cq.next() {
                match ev {
                    Event::Recv { token: 3, data, .. } => {
                        assert_eq!(&*data, b"second life");
                        got = true;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        // "before" was queued on the old socket and died with it.
        let mut buf = [0u8; 64];
        let n = b.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello again");
        // Dropping the ring releases everything it held, in both modes.
        drop(ring);
        drop(rebound);
        let t0 = Instant::now();
        while let Err(e) = UdpSocket::bind(a_addr) {
            assert!(t0.elapsed() < Duration::from_secs(2), "A still open: {e}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Dropping a ring with receives armed, a wake poll armed, datagrams
/// unreaped and sends queued but unsubmitted must neither hang nor touch
/// freed memory (run under ASan as well). The sockets stay usable.
#[test]
fn drop_with_operations_in_flight() {
    for mode in [BufferMode::Auto, BufferMode::Legacy] {
        let cfg = Config {
            buffer_mode: mode,
            ..Config::default()
        };
        let Some(mut ring) = ring_with(&cfg) else {
            return;
        };
        let mut socks = Vec::new();
        for k in 0..32u64 {
            let (a, b) = pair();
            let id = ring.register_socket(&a, k).unwrap();
            if k % 2 == 0 {
                ring.arm_recv(id).unwrap();
            } else {
                ring.arm_recv_from(id).unwrap();
            }
            socks.push((a, b, id));
        }
        let waker = ring.waker().unwrap();
        ring.submit().unwrap();
        for (_, b, _) in &socks {
            for _ in 0..4 {
                b.send(&[7u8; 900]).unwrap();
            }
        }
        waker.wake();
        // Pull the datagrams into the CQ, reap a few, leave the rest.
        ring.submit_and_wait(1, Some(Duration::from_millis(100)))
            .unwrap();
        {
            let mut cq = ring.completions();
            for _ in 0..5 {
                let _ = cq.next();
            }
        }
        // Queue sends and a train, submit nothing.
        for (_, _, id) in &socks {
            ring.push_send(*id, &[1u8; 1200]).unwrap();
            ring.push_send_gso(*id, None, &[2u8; 3000], 1000).unwrap();
        }
        // More datagrams race the teardown.
        for (_, b, _) in &socks {
            b.send(&[9u8; 1400]).unwrap();
        }
        let t0 = Instant::now();
        drop(ring);
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "drop took {:?}",
            t0.elapsed()
        );
        // Wakers outlive the ring harmlessly.
        waker.wake();
        // Our own descriptors still work once the ring is gone.
        let (a, b, _) = &socks[0];
        a.set_nonblocking(true).unwrap();
        let mut buf = [0u8; 2048];
        while a.recv(&mut buf).is_ok() {}
        a.set_nonblocking(false).unwrap();
        b.send(b"still alive").unwrap();
        let n = a.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"still alive");
    }
}

/// A ring that was never submitted to can be dropped anywhere.
#[test]
fn drop_unused_and_never_enabled() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let (a, _b) = pair();
    let id = ring.register_socket(&a, 1).unwrap();
    ring.arm_recv(id).unwrap();
    ring.push_send(id, b"never submitted").unwrap();
    let _w = ring.waker().unwrap();
    std::thread::spawn(move || drop(ring)).join().unwrap();
}

/// After the first submit the ring belongs to that thread: another thread
/// gets an error, not undefined behaviour, and dropping it there is safe
/// (the receive buffers are leaked rather than freed under the kernel).
#[test]
fn wrong_thread_is_an_error() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let (a, b) = pair();
    let id = ring.register_socket(&a, 1).unwrap();
    ring.arm_recv(id).unwrap();
    ring.submit().unwrap();
    b.send(b"in flight").unwrap();
    std::thread::spawn(move || {
        let err = ring.submit_and_wait(1, Some(Duration::from_millis(10)));
        assert!(err.is_err(), "use from a second thread must fail");
        assert!(ring.push_send(id, b"queued").is_ok());
        assert!(ring.submit().is_err());
        drop(ring);
    })
    .join()
    .unwrap();
    // The socket itself is unaffected.
    b.send(b"x").unwrap();
}

/// Truncation is reported, not hidden: a datagram longer than the receive
/// buffer arrives cut, with `truncated` set, in both receive modes.
#[test]
fn oversize_datagram_is_flagged_truncated() {
    let cfg = Config {
        recv_buffer_len: 256,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    assert_eq!(ring.recv_buffer_len(), 256);
    let (a, b) = pair();
    let u = udp();
    let ia = ring.register_socket(&a, 1).unwrap();
    let iu = ring.register_socket(&u, 2).unwrap();
    ring.arm_recv(ia).unwrap();
    ring.arm_recv_from(iu).unwrap();
    let big: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
    b.send(&big).unwrap();
    b.send(&big[..100]).unwrap();
    let src = udp();
    src.send_to(&big, u.local_addr().unwrap()).unwrap();
    src.send_to(&big[..100], u.local_addr().unwrap()).unwrap();
    src.send_to(&[], u.local_addr().unwrap()).unwrap();
    let mut seen = Vec::new();
    let t0 = Instant::now();
    while seen.len() < 5 {
        assert!(t0.elapsed() < Duration::from_secs(5), "got {seen:?}");
        ring.submit_and_wait(1, Some(Duration::from_millis(100)))
            .unwrap();
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::Recv {
                    token,
                    addr,
                    data,
                    truncated,
                    ..
                } => {
                    assert_eq!(&*data, &big[..data.len()]);
                    if token == 2 {
                        assert_eq!(addr, Some(src.local_addr().unwrap()));
                    }
                    seen.push((token, data.len(), truncated));
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    seen.sort();
    assert_eq!(
        seen,
        vec![
            (1, 100, false),
            (1, 256, true),
            (2, 0, false),
            (2, 100, false),
            (2, 256 - uring::RECVMSG_OVERHEAD, true),
        ]
    );
}

/// The edges of a receive buffer, in both receive modes: an empty
/// datagram is delivered (as an empty slice), one that fills the buffer
/// exactly is not called truncated, one byte more is.
#[test]
fn empty_and_buffer_sized_datagrams() {
    let cfg = Config {
        recv_buffer_len: 1024,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    let big: Vec<u8> = (0..3000u32).map(|i| (i * 7) as u8).collect();
    let take = |ring: &mut Ring, n: usize| -> Vec<(usize, bool)> {
        let mut seen = Vec::new();
        let t0 = Instant::now();
        while seen.len() < n {
            assert!(t0.elapsed() < Duration::from_secs(5), "got {seen:?}");
            ring.submit_and_wait(1, Some(Duration::from_millis(50)))
                .unwrap();
            let mut cq = ring.completions();
            while let Some(ev) = cq.next() {
                match ev {
                    Event::Recv {
                        data, truncated, ..
                    } => {
                        assert_eq!(&*data, &big[..data.len()]);
                        seen.push((data.len(), truncated));
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        seen
    };

    // Connected socket: multishot RECV, the whole buffer is payload.
    let (a, b) = pair();
    let ia = ring.register_socket(&a, 1).unwrap();
    ring.arm_recv(ia).unwrap();
    ring.submit().unwrap();
    let sizes = [0usize, 3, 1024, 1023, 1025, 0, 3000, 0];
    for n in sizes {
        b.send(&big[..n]).unwrap();
    }
    assert_eq!(
        take(&mut ring, sizes.len()),
        vec![
            (0, false),
            (3, false),
            (1024, false),
            (1023, false),
            (1024, true),
            (0, false),
            (1024, true),
            (0, false),
        ]
    );
    // An empty datagram ends the kernel's multishot (a zero-byte read is
    // "end of stream" to it); the ring re-arms it in the next submit.
    let arms = ring.stats().arms;
    eprintln!("RECV: {arms} arms for 8 datagrams, 3 of them empty");
    ring.deregister_socket(ia).unwrap();

    // Unconnected socket: multishot RECVMSG, 44 bytes of each buffer go to
    // the kernel's header and the address.
    let u = udp();
    let iu = ring.register_socket(&u, 2).unwrap();
    ring.arm_recv_from(iu).unwrap();
    ring.submit().unwrap();
    let room = 1024 - uring::RECVMSG_OVERHEAD;
    let src = udp();
    let sizes = [0usize, 3, room, room - 1, room + 1, 0, 3000];
    for n in sizes {
        src.send_to(&big[..n], u.local_addr().unwrap()).unwrap();
    }
    assert_eq!(
        take(&mut ring, sizes.len()),
        vec![
            (0, false),
            (3, false),
            (room, false),
            (room - 1, false),
            (room, true),
            (0, false),
            (room, true),
        ]
    );
    eprintln!(
        "RECVMSG: {} arms for 7 datagrams, 2 of them empty",
        ring.stats().arms - arms
    );
}

/// IPv6 addresses round-trip through RECVMSG and SEND-with-address.
#[test]
fn ipv6_addresses() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let Ok(a) = UdpSocket::bind("[::1]:0") else {
        eprintln!("SKIP: no IPv6 loopback");
        return;
    };
    let b = UdpSocket::bind("[::1]:0").unwrap();
    b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (a_addr, b_addr): (SocketAddr, SocketAddr) =
        (a.local_addr().unwrap(), b.local_addr().unwrap());
    let id = ring.register_socket(&a, 6).unwrap();
    ring.arm_recv_from(id).unwrap();
    ring.push_send_to(id, b_addr, b"six").unwrap();
    let t = train(4, 500, 20, 6);
    ring.push_send_gso(id, Some(b_addr), &t, 500).unwrap();
    ring.submit().unwrap();
    let mut buf = [0u8; 64];
    let (n, from) = b.recv_from(&mut buf).unwrap();
    assert_eq!((&buf[..n], from), (&b"six"[..], a_addr));
    assert_train(&recv_n(&b, 4), &t, 500);
    b.send_to(b"back", a_addr).unwrap();
    ring.submit_and_wait(1, Some(Duration::from_secs(2)))
        .unwrap();
    match ring.completions().next() {
        Some(Event::Recv { addr, data, .. }) => {
            assert_eq!(addr, Some(b_addr));
            assert_eq!(&*data, b"back");
        }
        other => panic!("unexpected {other:?}"),
    };
}
