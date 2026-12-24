//! Socket and ring lifecycle on the `io_uring` datapath: what happens to
//! work that is queued when a socket is deregistered, how long a handle
//! stays dead, and which thread may use a ring.
//!
//! Like `uring_loopback.rs`, every test prints `SKIP` and passes where the
//! probe says io_uring is unavailable.
#![cfg(target_os = "linux")]

use std::net::UdpSocket;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wavey_rt_mio::uring::{self, BufferMode, Config, Event, Ring};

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
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s
}

fn pair() -> (UdpSocket, UdpSocket) {
    let (a, b) = (udp(), udp());
    a.connect(b.local_addr().unwrap()).unwrap();
    b.connect(a.local_addr().unwrap()).unwrap();
    (a, b)
}

/// Everything waiting on `sock`, without blocking.
fn drain_socket(sock: &UdpSocket) -> Vec<Vec<u8>> {
    sock.set_nonblocking(true).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];
    while let Ok(n) = sock.recv(&mut buf) {
        out.push(buf[..n].to_vec());
    }
    sock.set_nonblocking(false).unwrap();
    out
}

/// How a socket stands with the ring when it is deregistered.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Armed {
    /// Send-only: no receive was ever asked for.
    No,
    /// `arm_recv` called, the arm not yet submitted.
    Listed,
    /// The multishot receive is running in the kernel.
    Yes,
    /// The kernel has ended the multishot (buffers ran out) and the ring
    /// has not yet seen that completion.
    EndedUnseen,
}

/// A datagram queued before `deregister_socket` still leaves on that socket
/// in the next submit: the ring must not release its descriptor while a
/// queued SQE names it.
#[test]
fn send_queued_before_deregister_is_delivered() {
    for fixed_files in [false, true] {
        for armed in [Armed::No, Armed::Listed, Armed::Yes, Armed::EndedUnseen] {
            let cfg = Config {
                fixed_files,
                recv_buffers: 2,
                ..Config::default()
            };
            let Some(mut ring) = ring_with(&cfg) else {
                return;
            };
            let what = format!("fixed_files={fixed_files} armed={armed:?}");
            let (a, b) = pair();
            let id = ring.register_socket(&a, 7).unwrap();
            match armed {
                Armed::No => {}
                Armed::Listed => ring.arm_recv(id).unwrap(),
                Armed::Yes | Armed::EndedUnseen => {
                    ring.arm_recv(id).unwrap();
                    ring.submit().unwrap();
                }
            }
            if armed == Armed::EndedUnseen {
                // Three datagrams into two buffers: the third ends the
                // multishot with ENOBUFS. Pull that into the completion
                // queue without reading it.
                for _ in 0..3 {
                    b.send(b"fill").unwrap();
                }
                ring.submit_and_wait(3, Some(Duration::from_millis(200)))
                    .unwrap();
                assert!(ring.ready() >= 3, "{what}: {} ready", ring.ready());
            }
            ring.push_send(id, b"goodbye").unwrap();
            ring.push_send_gso(id, None, &[0x5a; 3000], 1000).unwrap();
            ring.deregister_socket(id).unwrap();
            for _ in 0..4 {
                ring.submit().unwrap();
                if let Some(ev) = ring.completions().next() {
                    panic!("{what}: unexpected {ev:?}");
                }
            }
            std::thread::sleep(Duration::from_millis(5));
            let got = drain_socket(&b);
            assert_eq!(got.len(), 4, "{what}: peer received {} datagrams", got.len());
            assert_eq!(got[0], b"goodbye", "{what}");
            for seg in &got[1..] {
                assert_eq!(seg, &[0x5a; 1000], "{what}");
            }
        }
    }
}

/// The same with another thread opening and closing descriptors all the
/// time, as a second shard registering viewers does: a descriptor number
/// released too early is taken over by an unrelated socket, and the queued
/// datagram leaves on that one.
#[test]
fn queued_send_never_leaves_on_another_socket() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let (a, b) = pair();
    b.set_nonblocking(true).unwrap();
    // An unrelated connected socket of "another shard".
    let (v, w) = pair();
    w.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let churn = {
        let stop = Arc::clone(&stop);
        let vfd = v.as_raw_fd();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                // SAFETY: duplicates a descriptor that outlives this thread
                // (`v` is dropped after the join) and closes the duplicate.
                unsafe {
                    let fd = libc::dup(vfd);
                    std::hint::spin_loop();
                    libc::close(fd);
                }
            }
        })
    };
    let trials = 5_000u64;
    let (mut to_b, mut to_w) = (0u64, 0u64);
    let mut buf = [0u8; 64];
    for i in 0..trials {
        let id = ring.register_socket(&a, i).unwrap();
        ring.push_send(id, b"goodbye-for-b").unwrap();
        ring.deregister_socket(id).unwrap();
        ring.submit().unwrap();
        if let Some(ev) = ring.completions().next() {
            panic!("trial {i}: unexpected {ev:?}");
        }
        while b.recv(&mut buf).is_ok() {
            to_b += 1;
        }
        while w.recv(&mut buf).is_ok() {
            to_w += 1;
        }
    }
    stop.store(true, Ordering::Relaxed);
    churn.join().unwrap();
    assert_eq!(to_w, 0, "datagrams for socket A left on an unrelated socket");
    assert_eq!(to_b, trials, "every queued datagram reached its own peer");
}

/// A send that fails after its socket was deregistered is still reported,
/// with the socket's token: the slot is not handed out again before the
/// completions of its last submit have been taken.
#[test]
fn send_error_after_deregister_is_reported() {
    let cfg = Config {
        max_sockets: 1,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    // Connected to a port nobody listens on: the first datagram draws an
    // ICMP port-unreachable, the second send fails with ECONNREFUSED.
    let dead = udp().local_addr().unwrap();
    let a = udp();
    a.connect(dead).unwrap();
    let id = ring.register_socket(&a, 99).unwrap();
    ring.push_send(id, b"first").unwrap();
    ring.submit().unwrap();
    assert!(ring.completions().next().is_none());
    std::thread::sleep(Duration::from_millis(20));
    ring.push_send(id, b"second").unwrap();
    ring.deregister_socket(id).unwrap();
    ring.submit().unwrap();
    // Not yet taken: the only slot must not be free for another socket.
    let other = udp();
    let full = ring.register_socket(&other, 100).unwrap_err();
    assert_eq!(full.kind(), std::io::ErrorKind::WouldBlock, "{full}");
    match ring.completions().next() {
        Some(Event::SendError {
            token,
            errno,
            bytes,
            ..
        }) => assert_eq!((token, errno, bytes), (99, libc::ECONNREFUSED, 6)),
        other => panic!("expected the send error, got {other:?}"),
    };
    assert!(ring.completions().next().is_none());
    // Taken: the slot is free again, without another submit.
    let id2 = ring.register_socket(&other, 100).unwrap();
    assert_eq!(id2.index(), id.index());
    assert_ne!(id2, id);
}

/// With nothing queued and nothing unread, deregistration releases the
/// socket and its slot at once: a join straight after a leave fits in a
/// table that is exactly as large as the number of live sockets.
#[test]
fn idle_socket_is_released_at_once() {
    for fixed_files in [false, true] {
        let cfg = Config {
            max_sockets: 1,
            fixed_files,
            ..Config::default()
        };
        let Some(mut ring) = ring_with(&cfg) else {
            return;
        };
        let (a, b) = pair();
        let a_addr = a.local_addr().unwrap();
        let id = ring.register_socket(&a, 1).unwrap();
        ring.push_send(id, b"one").unwrap();
        ring.submit().unwrap();
        drop(a); // only the ring holds socket A now
        ring.deregister_socket(id).unwrap();
        // Released: the port can be bound again right away.
        let again = UdpSocket::bind(a_addr).expect("socket A released by deregister");
        again.connect(b.local_addr().unwrap()).unwrap();
        let id2 = ring.register_socket(&again, 2).unwrap();
        ring.push_send(id2, b"two").unwrap();
        ring.submit().unwrap();
        assert_eq!(drain_after(&b, 2), vec![b"one".to_vec(), b"two".to_vec()]);
    }
}

fn drain_after(sock: &UdpSocket, n: usize) -> Vec<Vec<u8>> {
    let t0 = Instant::now();
    let mut out = Vec::new();
    while out.len() < n && t0.elapsed() < Duration::from_secs(2) {
        out.extend(drain_socket(sock));
    }
    out
}

/// A socket with a receive running needs the kernel to confirm the cancel:
/// until then a full table reports "try again", not "out of memory", and
/// the next turn of the loop frees the slot.
#[test]
fn table_full_while_closing_is_retryable() {
    for mode in [BufferMode::Auto, BufferMode::Legacy] {
        let cfg = Config {
            max_sockets: 2,
            buffer_mode: mode,
            ..Config::default()
        };
        let Some(mut ring) = ring_with(&cfg) else {
            return;
        };
        let (a, _b) = pair();
        let (c, _d) = pair();
        let (e, f) = pair();
        let ia = ring.register_socket(&a, 1).unwrap();
        let ic = ring.register_socket(&c, 2).unwrap();
        ring.arm_recv(ia).unwrap();
        ring.arm_recv(ic).unwrap();
        ring.submit().unwrap();
        // Really full.
        let err = ring.register_socket(&e, 3).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::OutOfMemory, "{err}");
        ring.deregister_socket(ia).unwrap();
        // Full until the cancel has gone round.
        let err = ring.register_socket(&e, 3).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "{err}");
        let t0 = Instant::now();
        let ie = loop {
            ring.submit().unwrap();
            assert!(ring.completions().next().is_none());
            match ring.register_socket(&e, 3) {
                Ok(id) => break id,
                Err(err) => {
                    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "{err}");
                    assert!(t0.elapsed() < Duration::from_secs(2), "slot never freed");
                }
            }
        };
        assert_eq!(ie.index(), ia.index());
        ring.push_send(ie, b"joined").unwrap();
        ring.submit().unwrap();
        assert_eq!(drain_after(&f, 1), vec![b"joined".to_vec()]);
    }
}

/// Deregistration while the completion queue has overflowed: the kernel
/// then holds completions the ring cannot see yet. The slot must stay taken
/// until they have all come through and been taken, or they would be lost
/// (or counted against the socket that took the slot).
#[test]
fn slot_is_held_while_completions_are_overflowed() {
    let cfg = Config {
        sq_entries: 128,
        cq_entries: 128,
        max_sockets: 1,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    let a = udp();
    let (c, d) = pair();
    let ia = ring.register_socket(&a, 1).unwrap();
    // Port 0 is no destination: every one of these fails with EINVAL.
    let nowhere = "127.0.0.1:0".parse().unwrap();
    // 128 failures fill the completion queue; 100 more overflow it.
    for batch in [128, 100] {
        for _ in 0..batch {
            ring.push_send_to(ia, nowhere, b"lost").unwrap();
        }
        ring.submit().unwrap();
        assert_eq!(ring.pending_sqes(), 0);
    }
    assert_eq!(ring.ready(), 128);
    assert!(ring.kernel_has_work(), "the kernel holds the overflow");
    ring.deregister_socket(ia).unwrap();
    let t0 = Instant::now();
    let (mut errors, mut turns) = (0, 0);
    let ic = loop {
        turns += 1;
        assert!(t0.elapsed() < Duration::from_secs(5), "slot never freed");
        ring.submit().unwrap();
        {
            // A few at a time, so the overflow drains over many turns.
            let mut cq = ring.completions();
            for _ in 0..40 {
                match cq.next() {
                    Some(Event::SendError {
                        token: 1,
                        errno: libc::EINVAL,
                        bytes: 4,
                        ..
                    }) => errors += 1,
                    Some(other) => panic!("unexpected {other:?}"),
                    None => break,
                }
            }
        }
        match ring.register_socket(&c, 2) {
            Ok(id) => break id,
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock, "{e}"),
        }
    };
    assert_eq!(errors, 228, "every failed send reported before the slot moved on");
    assert!(turns >= 6);
    ring.arm_recv(ic).unwrap();
    d.send(b"for the new socket").unwrap();
    let mut got = 0;
    for _ in 0..10 {
        ring.submit_and_wait(1, Some(Duration::from_millis(10)))
            .unwrap();
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::Recv { token: 2, data, .. } => {
                    assert_eq!(&*data, b"for the new socket");
                    got += 1;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    assert_eq!(got, 1);
}

/// A ring belongs to the thread of its first submit for good, also after
/// that thread has exited: a thread started later (which glibc gives the
/// same stack and thread-local memory) is still "another thread". Using
/// the ring there is an error, and neither that nor dropping it disturbs
/// the ring that the new thread owns.
#[test]
fn ring_of_an_exited_thread_is_still_foreign() {
    if ring_with(&Config::default()).is_none() {
        return;
    }
    for round in 0..8 {
        let mut orphan = std::thread::spawn(|| {
            let mut ring = Ring::new(&Config::default()).unwrap();
            let s = udp();
            let id = ring.register_socket(&s, 1).unwrap();
            ring.arm_recv_from(id).unwrap();
            ring.submit().unwrap();
            assert!(ring.registered_ring_fd());
            ring
        })
        .join()
        .unwrap();
        std::thread::spawn(move || {
            let mut own = Ring::new(&Config::default()).unwrap();
            let s = udp();
            let id = own.register_socket(&s, 2).unwrap();
            own.arm_recv_from(id).unwrap();
            own.submit().unwrap();
            let (a, b) = pair();
            let oid = orphan.register_socket(&a, 3);
            let err = match orphan.submit_and_wait(1, Some(Duration::from_millis(1))) {
                Err(e) => e,
                Ok(n) => panic!("round {round}: a foreign ring submitted: Ok({n})"),
            };
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");
            assert!(orphan.submit().is_err());
            if let Ok(oid) = oid {
                // Queueing touches no kernel state; submitting is refused,
                // so nothing leaves.
                orphan.push_send(oid, b"never sent").unwrap();
                assert!(orphan.submit().is_err());
                assert!(drain_socket(&b).is_empty());
            }
            drop(orphan);
            // The thread's own ring is untouched: its receive still runs.
            let peer = udp();
            peer.send_to(b"x", s.local_addr().unwrap()).unwrap();
            let n = own
                .submit_and_wait(1, Some(Duration::from_millis(500)))
                .unwrap();
            assert_eq!(n, 1, "round {round}");
            match own.completions().next() {
                Some(Event::Recv { token: 2, data, .. }) => assert_eq!(&*data, b"x"),
                other => panic!("round {round}: unexpected {other:?}"),
            };
        })
        .join()
        .unwrap();
    }
}

/// A handle stays dead however often its slot is reused: the generation in
/// a handle is 32 bits wide. (It was 8, so the 256th reuse of a slot
/// brought the first handle back to life, pointing at another viewer's
/// socket.)
#[test]
fn stale_handle_stays_stale_across_many_reuses() {
    let cfg = Config {
        max_sockets: 1,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    let (a, _b) = pair();
    let (c, d) = pair();
    let stale = ring.register_socket(&a, 0).unwrap();
    ring.deregister_socket(stale).unwrap();
    assert!(ring.push_send(stale, b"x").is_err());
    let mut seen = std::collections::HashSet::new();
    seen.insert(stale);
    // Past 2^16 reuses of the one slot.
    for i in 1..=66_000u64 {
        let id = ring.register_socket(&c, i).unwrap();
        assert_eq!(id.index(), 0);
        assert!(seen.insert(id), "handle {id:?} handed out twice (round {i})");
        if i % 256 == 0 || i % 65_536 < 2 {
            assert_eq!(
                ring.push_send(stale, b"to the wrong viewer"),
                Err(uring::PushError::InvalidSocket),
                "round {i}"
            );
            assert!(ring.deregister_socket(stale).is_err(), "round {i}");
            assert!(ring.arm_recv(stale).is_err(), "round {i}");
            assert!(!ring.gso_enabled(stale), "round {i}");
        }
        ring.deregister_socket(id).unwrap();
    }
    ring.submit().unwrap();
    assert!(drain_socket(&d).is_empty(), "nothing was sent");
}
