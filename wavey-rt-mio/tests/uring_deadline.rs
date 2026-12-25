//! What a loop turn can rely on: `Ring::submit_and_wait_until` keeps its
//! deadline whatever is sent with the wait, and `Ring::failed_sends` names
//! the sockets that refused before their completions are taken. Where the probe says io_uring is unavailable (Docker's default
//! seccomp profile, `kernel.io_uring_disabled`) the tests print `SKIP`.
#![cfg(target_os = "linux")]

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::uring::{self, Config, Event, Ring, SockId};

const DGRAM: usize = 1200;

fn ring() -> Option<Ring> {
    match uring::probe() {
        Ok(_) => Some(Ring::new(&Config::default()).expect("probe passed but Ring::new failed")),
        Err(e) => {
            eprintln!("SKIP: {e}");
            None
        }
    }
}

/// Queues `n` datagrams to a peer that does not read them (once its buffer
/// is full the kernel drops them; the sends cost the same).
fn queue(ring: &mut Ring, id: SockId, n: usize) {
    for _ in 0..n {
        let mut b = ring.reserve_datagram(id, None, DGRAM).expect("room");
        b[..DGRAM].fill(7);
        b.commit(DGRAM).unwrap();
    }
}

/// The time the queued sends take must come out of the wait, not be added
/// to it. No tight bound: the best of many turns is compared with what the
/// same batch costs to send at its best on the same machine, and a timer
/// that starts after the sends is late by at least that much every time.
#[test]
fn the_deadline_does_not_slip_by_the_time_the_sends_take() {
    let Some(mut ring) = ring() else { return };
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.connect(peer.local_addr().unwrap()).unwrap();
    let id = ring.register_socket(&sock, 0).unwrap();
    ring.arm_recv(id).unwrap();
    ring.submit().unwrap();

    // As many as fit the default send arena in one submit.
    const N: usize = 200;
    let mut send = Duration::MAX;
    for _ in 0..200 {
        queue(&mut ring, id, N);
        let t = Instant::now();
        ring.submit().unwrap();
        send = send.min(t.elapsed());
    }
    let mut late = Duration::MAX;
    for _ in 0..200 {
        queue(&mut ring, id, N);
        // Far enough out that the sends are done before it.
        let deadline = Instant::now() + send * 8;
        let ready = ring.submit_and_wait_until(1, deadline).unwrap();
        let now = Instant::now();
        assert_eq!(ready, 0, "nothing answers here");
        assert!(now >= deadline, "woke {:?} early", deadline - now);
        late = late.min(now - deadline);
        assert_eq!(ring.pending_sqes(), 0, "everything was sent");
    }
    eprintln!("{N} sends take {send:?} at best; best wake {late:?} after the deadline");
    assert!(
        late < send / 2,
        "best wake {late:?} after the deadline; the sends take {send:?}"
    );
}

/// A deadline that has passed is a look at the ring: sends leave, nothing
/// sleeps.
#[test]
fn a_past_deadline_sends_and_returns() {
    let Some(mut ring) = ring() else { return };
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.connect(peer.local_addr().unwrap()).unwrap();
    let id = ring.register_socket(&sock, 0).unwrap();
    let now = Instant::now();
    for deadline in [now, now - Duration::from_millis(1)] {
        queue(&mut ring, id, 1);
        let enters = ring.stats().enters;
        assert_eq!(ring.submit_and_wait_until(1, deadline).unwrap(), 0);
        assert_eq!(ring.stats().enters, enters + 1);
        let mut buf = [0u8; 2048];
        assert_eq!(peer.recv(&mut buf).unwrap(), DGRAM);
    }
}

/// An arrival ends the wait at once, also when sends went out with it.
#[test]
fn an_arrival_ends_the_wait_before_the_deadline() {
    let Some(mut ring) = ring() else { return };
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.connect(peer.local_addr().unwrap()).unwrap();
    peer.connect(sock.local_addr().unwrap()).unwrap();
    let id = ring.register_socket(&sock, 0).unwrap();
    ring.arm_recv(id).unwrap();
    ring.submit().unwrap();
    for sends in [0, 1, 64] {
        queue(&mut ring, id, sends);
        peer.send(b"answer").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        assert_eq!(ring.submit_and_wait_until(1, deadline).unwrap(), 1);
        assert!(Instant::now() < deadline);
        let mut cq = ring.completions();
        while cq.next().is_some() {}
    }
}

/// Sends to a port nobody listens on are refused (the ICMP answer to one
/// fails the next). The look says so and takes nothing.
#[test]
fn failed_sends_are_seen_without_being_taken() {
    let Some(mut ring) = ring() else { return };
    let gone = UdpSocket::bind("127.0.0.1:0").unwrap();
    let dead = UdpSocket::bind("127.0.0.1:0").unwrap();
    dead.connect(gone.local_addr().unwrap()).unwrap();
    drop(gone);
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let live = UdpSocket::bind("127.0.0.1:0").unwrap();
    live.connect(peer.local_addr().unwrap()).unwrap();
    let live = ring.register_socket(&live, 40).unwrap();
    let dead = ring.register_socket(&dead, 41).unwrap();

    let look = |ring: &mut Ring| {
        let mut seen = Vec::new();
        ring.failed_sends(|token, errno| seen.push((token, errno)));
        seen
    };
    queue(&mut ring, live, 8);
    ring.submit().unwrap();
    assert_eq!(look(&mut ring), []);

    let give_up = Instant::now() + Duration::from_secs(10);
    while look(&mut ring).is_empty() && Instant::now() < give_up {
        queue(&mut ring, live, 1);
        queue(&mut ring, dead, 2);
        ring.submit().unwrap();
    }
    let seen = look(&mut ring);
    assert!(!seen.is_empty(), "no send was refused");
    assert!(seen.iter().all(|&s| s == (41, libc::ECONNREFUSED)), "{seen:?}");
    assert_eq!(look(&mut ring), seen, "looking changes nothing");

    let mut taken = Vec::new();
    let mut cq = ring.completions();
    while let Some(ev) = cq.next() {
        match ev {
            Event::SendError { token, errno, .. } => taken.push((token, errno)),
            other => panic!("unexpected {other:?}"),
        }
    }
    drop(cq);
    assert_eq!(taken, seen, "every one is still delivered");
    assert_eq!(look(&mut ring), []);
}
