//! Reads at an interval, and arrival times from the system.
mod support;

use mio::{Events, Poll, Token};
use std::net::UdpSocket;
use std::thread::sleep;
use std::time::{Duration, Instant};
use support::*;
use wavey_rt_mio::Engine;

const NEVER: Option<Duration> = None;

#[test]
fn a_datagram_waits_for_the_next_read() {
    let mut poll = Poll::new().unwrap();
    let mut events = Events::with_capacity(8);
    let any = "127.0.0.1:0".parse().unwrap();
    let mut e = Engine::bind(poll.registry(), Token(0), any, false).unwrap();
    e.set_raw_capacity(8);
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = e.local_addr();
    let send = || peer.send_to(b"\0raw", to).unwrap();
    let mut wakes = || {
        poll.poll(&mut events, Some(MS * 50)).unwrap();
        events.iter().count()
    };

    send();
    assert_eq!(wakes(), 1);
    let now = Instant::now();
    e.service(now).unwrap();
    assert!(e.next_raw().is_some());
    assert_eq!(e.next_timeout(now), NEVER);

    e.set_read_interval(Some(MS * 5)).unwrap();
    send();
    assert_eq!(wakes(), 0);
    let now = now + MS;
    e.service(now).unwrap();
    assert!(e.next_raw().is_some());
    assert_eq!(e.next_timeout(now), Some(MS * 5));
    assert_eq!(e.next_timeout(now + MS * 3), Some(MS * 2));
    assert_eq!(e.next_timeout(now + MS * 9), Some(Duration::ZERO));

    // The poller reports a datagram that arrived before.
    send();
    assert_eq!(wakes(), 0);
    e.set_read_interval(None).unwrap();
    assert_eq!(wakes(), 1);
    assert_eq!(e.next_timeout(now + MS * 9), NEVER);
}

/// Runs both engines on the clock of the computer. Each datagram waits 20 ms
/// for its read. Returns the last round-trip time of A.
#[cfg(target_vendor = "apple")]
fn round_trip(has_arrival_times: bool) -> Duration {
    let (mut a, mut b) = (Node::new(), Node::listener());
    for n in [&mut a, &mut b] {
        n.set_arrival_times(has_arrival_times).unwrap();
    }
    let id = a.connect(Instant::now(), b.local_addr(), cfg());
    while !a.is_connected(id) || b.accepted_ids().is_empty() {
        a.pass(Instant::now());
        b.pass(Instant::now());
    }
    let ib = b.accepted_ids()[0];

    for frame in 0..4 {
        let sent = Instant::now();
        a.send(sent, id, frame, 1);
        a.pass(sent);
        let left = Instant::now();
        sleep(MS * 20);
        let read = Instant::now();
        b.pass(read);
        assert_eq!(b.media.len(), frame as usize + 1);
        match b.arrival(ib, frame) {
            Some(at) if has_arrival_times => {
                // The engine counts in microseconds.
                assert!(at + MS >= sent && at <= left + MS * 10);
            }
            at => assert!(at.is_none() && !has_arrival_times),
        }
        sleep(MS * 20);
        // The feedback of B can wait for its timer.
        b.pass(Instant::now());
        sleep(MS * 20);
        a.pass(Instant::now());
    }
    assert_eq!(b.arrival(ib, 99), None);
    Duration::from_micros(a.stats(id).unwrap().rtt_last_us.into())
}

#[cfg(target_vendor = "apple")]
#[test]
fn the_round_trip_time_does_not_contain_the_wait_for_a_read() {
    assert!(round_trip(false) >= MS * 20);
    assert!(round_trip(true) <= MS * 10);
}

/// A read can take a long time, and the thread can wait before it. A datagram
/// that arrives after the start of the pass keeps its own time.
#[cfg(target_vendor = "apple")]
#[test]
fn a_datagram_can_arrive_after_the_start_of_the_pass() {
    let (mut a, mut b) = (Node::new(), Node::listener());
    b.set_arrival_times(true).unwrap();
    let id = a.connect(Instant::now(), b.local_addr(), cfg());
    while !a.is_connected(id) || b.accepted_ids().is_empty() {
        a.pass(Instant::now());
        b.pass(Instant::now());
    }
    let ib = b.accepted_ids()[0];
    let start = Instant::now();
    sleep(MS * 20);
    let sent = Instant::now();
    a.send(sent, id, 0, 1);
    a.pass(sent);
    sleep(MS * 5);
    b.pass(start);
    let end = Instant::now();
    assert_eq!(b.media.len(), 1);
    let at = b.arrival(ib, 0).unwrap();
    assert!(at + MS >= sent && at <= end, "{:?}", at - start);
}

/// The 64th media packet starts feedback at its read. The documentation of
/// `set_arrival_times` gives this limit.
#[cfg(target_vendor = "apple")]
#[test]
fn feedback_that_a_datagram_starts_contains_its_wait() {
    let (mut a, mut b) = (Node::new(), Node::listener());
    for n in [&mut a, &mut b] {
        n.set_arrival_times(true).unwrap();
    }
    let id = a.connect(Instant::now(), b.local_addr(), cfg());
    while !a.is_connected(id) || b.accepted_ids().is_empty() {
        a.pass(Instant::now());
        b.pass(Instant::now());
    }
    let sent = Instant::now();
    for frame in 0..64 {
        a.send(sent, id, frame, 1);
    }
    // The pacer sends the packets in several passes.
    while sent.elapsed() < MS * 10 {
        a.pass(Instant::now());
    }
    sleep(MS * 20);
    b.pass(Instant::now());
    assert_eq!(b.media.len(), 64);
    a.pass(Instant::now());
    let rtt = Duration::from_micros(a.stats(id).unwrap().rtt_last_us.into());
    assert!(rtt >= MS * 20, "{rtt:?}");
}

#[cfg(not(target_vendor = "apple"))]
#[test]
fn other_systems_have_no_arrival_times() {
    let mut e = Node::new();
    let error = e.set_arrival_times(true).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    e.set_arrival_times(false).unwrap();
}
