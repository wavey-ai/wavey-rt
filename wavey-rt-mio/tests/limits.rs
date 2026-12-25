//! Limits of a listener, send errors and fairness between peers.
mod support;

use std::io;
use std::net::{SocketAddr, UdpSocket};
use support::*;
use wavey_rt_core::{Priority, SessionConfig};
use wavey_rt_mio::{Event, HelloError, ListenLimits};

/// The system has no route to a link-local address without a scope.
const NO_ROUTE: &str = "[fe80::1]:9";

fn dual() -> Node {
    let mut n = Node::bind("[::]:0");
    n.set_listen_config(cfg());
    n
}

fn v6() -> Node {
    let mut n = Node::bind("[::1]:0");
    n.set_listen_config(cfg());
    n
}

fn static_cfg(peer_conn_id: u32) -> SessionConfig {
    SessionConfig {
        peer_conn_id,
        ..cfg()
    }
}

#[test]
fn a_source_address_has_a_limit_for_new_sessions() {
    let mut net = Net::new();
    let mut b = Node::listener();
    b.set_listen_limits(ListenLimits {
        hellos_per_source: Some(5),
        ..Default::default()
    });
    let to = b.local_addr();
    let mut a = Node::new();
    let ids: Vec<u32> = (0..12).map(|_| a.connect(net.now, to, cfg())).collect();
    let open = |a: &Node| ids.iter().filter(|&&i| a.is_connected(i)).count();
    // Copies of the hellos that have a session use nothing of the limit.
    net.run(&mut [&mut a, &mut b], MS * 900);
    assert_eq!(open(&a), 5);
    assert!(b.has(Event::HelloRefused(a.local_addr(), HelloError::TooMany)));
    assert_eq!(b.hello_stats().accepted, 5);
    // The other callers get a session in the next seconds. They repeat their hellos each 800 ms.
    net.run(&mut [&mut a, &mut b], SEC * 3);
    assert_eq!(open(&a), 12);
}

#[test]
fn a_send_error_is_an_event_of_its_peer() {
    for room in [false, true] {
        let mut net = Net::new();
        let (mut a, mut b) = (dual(), v6());
        if room {
            a.set_room(Some(keys(1)), 16);
            b.set_room(Some(keys(1)), 16);
        } else {
            a.set_send_errors_as_events(true);
        }
        let (good, _) = net.link(&mut a, &mut b, cfg());
        let bad = a.add_session(NO_ROUTE.parse().unwrap(), static_cfg(1), None);
        let dial = a.connect(net.now, NO_ROUTE.parse().unwrap(), cfg());
        for i in 0..300 {
            for id in [bad, good] {
                a.send(net.now, id, i, i as u8);
            }
            // `pass` fails when `service` returns an error.
            net.step(&mut [&mut a, &mut b], MS * 5);
        }
        net.run(&mut [&mut a, &mut b], MS * 100);
        let kind = io::ErrorKind::HostUnreachable;
        // A dial sends six hellos in 1.6 s.
        for (id, least) in [(bad, 25), (dial, 6)] {
            let events = a.count(|&e| e == Event::SendFailed(id, kind));
            assert!((1..=2).contains(&events), "{events} events in 1.6 s");
            let (n, k) = a.take_send_errors(id).unwrap();
            assert!(n >= least && k == kind, "{n} errors");
            assert_eq!(a.take_send_errors(id), None);
        }
        assert_eq!(a.take_send_errors(good), None);
        assert_eq!(b.media.len(), 300);
        assert_eq!(a.stats(good).unwrap().pkts_rexmit, 0);
        assert!(a.is_connected(good));
    }
}

#[test]
fn the_default_mode_returns_the_first_send_error() {
    let mut net = Net::new();
    let mut a = dual();
    let bad = a.add_session(NO_ROUTE.parse().unwrap(), static_cfg(1), None);
    a.send(net.now, bad, 0, 0);
    let e = a.service(net.now).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::HostUnreachable);
    net.now += MS;
    a.service(net.now).unwrap();
    assert_eq!(a.take_send_errors(bad), Some((1, e.kind())));
}

/// Frames that each good peer got, and the largest delay in steps of 5 ms,
/// with 8 tracks to each of 4 peers. `peer0` gives the address of the first
/// peer.
fn tracks(peer0: impl Fn(&Node) -> SocketAddr, flood: bool) -> Vec<(u64, u32, u32)> {
    const TRACKS: u32 = 8;
    const STEPS: u32 = 400;
    let mut net = Net::new();
    let mut a = dual();
    a.set_send_errors_as_events(true);
    let mut peers: Vec<Node> = (0..4).map(|_| v6()).collect();
    let mut ids = Vec::new();
    for (p, peer) in peers.iter_mut().enumerate() {
        for _ in 0..TRACKS {
            ids.push(if p == 0 {
                let to = peer0(peer);
                a.add_session(to, static_cfg(1), None)
            } else {
                net.link(&mut a, peer, cfg()).0
            });
        }
    }
    let noise = UdpSocket::bind("[::1]:0").unwrap();
    let to: SocketAddr = format!("[::1]:{}", a.local_addr().port()).parse().unwrap();
    let mut late = 0;
    let mut got = vec![0; 4];
    for step in 0..STEPS {
        if flood {
            for _ in 0..100 {
                let _ = noise.send_to(&[0x48; 1_200], to);
            }
        }
        for &id in &ids {
            let sent =
                a.e.send_frame(net.now, id, step, Priority::Audio, &[0; 720]);
            assert!(sent.is_some());
        }
        // One pass of the sender only.
        a.pass(net.now);
        net.settle();
        for (n, peer) in peers.iter_mut().enumerate().skip(1) {
            peer.pass(net.now);
            for m in peer.media.drain(..) {
                got[n] += 1;
                late = late.max(step - m.1);
            }
        }
        net.now += MS * 5;
    }
    ids.chunks(TRACKS as usize)
        .zip(got)
        .map(|(ids, got)| {
            let stats = |f: fn(wavey_rt_core::SessionStats) -> u64| {
                ids.iter().map(|&i| f(a.stats(i).unwrap())).sum::<u64>()
            };
            (stats(|s| s.wire_dropped), got, late)
        })
        .collect()
}

#[test]
fn a_bad_peer_does_not_delay_eight_tracks_to_three_others() {
    let silent = UdpSocket::bind("[::1]:0").unwrap();
    let good = (0, 8 * 400, 0);
    let no_route = tracks(|_| NO_ROUTE.parse().unwrap(), false);
    assert_eq!(no_route[1..], [good; 3], "no route");
    assert!(no_route[0].0 >= 8 * 400, "{} errors", no_route[0].0);
    let no_reader = tracks(|_| silent.local_addr().unwrap(), false);
    assert_eq!(no_reader[1..], [good; 3], "a peer that reads nothing");
    let flood = tracks(|p| p.local_addr(), true);
    assert_eq!(
        flood[1..],
        [good; 3],
        "a flood of 20,000 packets per second"
    );
}
