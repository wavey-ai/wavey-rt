//! Datagrams of the application, sockets of the application, and two nodes
//! that dial each other.
mod support;

use mio::{Poll, Token};
use std::cell::RefCell;
use std::net::UdpSocket;
use std::rc::Rc;
use support::*;
use wavey_rt_core::CloseReason;
use wavey_rt_mio::{ConnectError, Engine, Event, Lifecycle, RawDatagram};

/// STUN binding request.
const STUN: [u8; 20] = [
    0, 1, 0, 0, 0x21, 0x12, 0xA4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
];

#[test]
fn the_application_shares_the_socket() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let stun = UdpSocket::bind("127.0.0.1:0").unwrap();
    stun.set_read_timeout(Some(SEC * 5)).unwrap();
    let server = stun.local_addr().unwrap();
    a.set_raw_capacity(4);
    net.link(&mut a, &mut b, cfg());

    assert_eq!(a.send_raw(server, &STUN).unwrap(), 20);
    let mut buf = [0; 64];
    let (n, from) = stun.recv_from(&mut buf).unwrap();
    assert_eq!((&buf[..n], from), (&STUN[..], a.local_addr()));

    // A hole-punch packet can have each first byte except 0x40 to 0x7F. A
    // datagram with the first byte of REJECT is REJECT only with 24 bytes.
    let sent: [&[u8]; 4] = [&STUN, &[0xC1; 9], &[0x80], &[]];
    for d in sent {
        stun.send_to(d, a.local_addr()).unwrap();
    }
    stun.send_to(&[0xC1; 24], a.local_addr()).unwrap();
    net.step(&mut [&mut a, &mut b], MS);
    for d in sent {
        let want = RawDatagram {
            from: server,
            data: d.to_vec(),
        };
        assert_eq!(a.next_raw(), Some(want));
    }
    assert_eq!((a.next_raw(), a.raw_dropped()), (None, 0));

    for _ in 0..10 {
        stun.send_to(&STUN, a.local_addr()).unwrap();
    }
    stun.send_to(&[1; 1_500], a.local_addr()).unwrap();
    net.step(&mut [&mut a, &mut b], MS);
    assert_eq!(std::iter::from_fn(|| a.next_raw()).count(), 4);
    assert_eq!(a.raw_dropped(), 7);

    // The default keeps nothing.
    stun.send_to(&STUN, b.local_addr()).unwrap();
    net.step(&mut [&mut a, &mut b], MS);
    assert_eq!((b.next_raw(), b.raw_dropped()), (None, 0));
}

#[test]
fn the_application_cannot_send_a_wavey_rt_packet() {
    let a = Node::new();
    for first in 0..=255u8 {
        let result = a.send_raw(a.local_addr(), &[first, 0]);
        assert_eq!(result.is_err(), first >> 6 == 1, "{first:#x}");
    }
}

#[test]
fn an_engine_uses_the_socket_of_the_application() {
    let mut net = Net::new();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    // The application learned its public address with this socket.
    let other = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.send_to(&STUN, other.local_addr().unwrap()).unwrap();
    let poll = Poll::new().unwrap();
    let e = Engine::from_socket(poll.registry(), Token(0), socket).unwrap();
    assert_eq!(e.local_addr(), addr);
    let mut b = Node::with(poll, e);
    b.set_listen_config(cfg());
    let mut a = Node::new();
    let (ia, ib) = net.link(&mut a, &mut b, cfg());
    a.send(net.now, ia, 0, 1);
    b.send(net.now, ib, 0, 2);
    net.run(&mut [&mut a, &mut b], MS * 100);
    assert_eq!(
        (&a.media[..], &b.media[..]),
        (&[(ia, 0, 2)][..], &[(ib, 0, 1)][..])
    );
    assert_eq!(a.peer(ia), Some(addr));
}

#[test]
fn a_connected_socket_gives_an_error() {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.connect("127.0.0.1:9").unwrap();
    let poll = Poll::new().unwrap();
    let e = Engine::from_socket(poll.registry(), Token(0), socket);
    assert_eq!(e.err().unwrap().kind(), std::io::ErrorKind::InvalidInput);
}

/// Checks that each end has one session, and that media passes on it.
fn one_session(net: &mut Net, relay: &mut Relay, a: &mut Node, b: &mut Node, ids: (u32, u32)) {
    let live = |n: &Node| {
        let mut all = n.accepted_ids();
        all.extend(n.connected_ids());
        all.push(ids.0);
        all.push(ids.1);
        all.sort_unstable();
        all.dedup();
        all.retain(|&i| n.is_connected(i));
        all
    };
    assert_eq!((live(a), live(b)), (vec![ids.0], vec![ids.1]));
    assert_eq!(
        (a.connected_ids(), b.connected_ids()),
        (vec![ids.0], vec![ids.1])
    );
    for i in 0..20 {
        a.send(net.now, ids.0, i, 1);
        b.send(net.now, ids.1, i, 2);
        net.step_with(&mut [&mut *a, &mut *b], MS * 5, &mut |n| relay.pump(n));
    }
    for _ in 0..60 {
        net.step_with(&mut [&mut *a, &mut *b], MS * 5, &mut |n| relay.pump(n));
    }
    let of = |n: &Node, id| n.media.iter().filter(|m| m.0 == id).count();
    assert_eq!((of(a, ids.0), of(b, ids.1)), (20, 20));
}

#[test]
fn two_dials_at_the_same_time_give_one_session() {
    // `lead` is the time between the dials. `loss` is in percent.
    for listen in [true, false] {
        for seed in 1..=40u64 {
            let mut net = Net::new();
            let (mut a, mut b) = if listen {
                (Node::in_room(1), Node::in_room(1))
            } else {
                let mut two = (Node::new(), Node::new());
                two.0.set_room(Some(keys(1)), 16);
                two.1.set_room(Some(keys(1)), 16);
                two
            };
            let mut rng = Rng(seed * 0x1_0001 + 5);
            let loss = [0, 0, 20, 40][seed as usize % 4];
            // A dial of 3 s has seven hellos, and a large loss can stop all of them.
            let limit = if loss == 0 { MS * 500 } else { SEC * 30 };
            for n in [&mut a, &mut b] {
                n.set_lifecycle(Lifecycle {
                    connect_timeout: Some(limit),
                    ..Lifecycle::default()
                });
            }
            let lead = rng.below(12);
            let mut relay = Relay::new(Some(a.local_addr()), Some(b.local_addr()));
            relay.filter = Box::new(move |_, _| rng.below(100) >= loss);
            let ia = a.connect(net.now, relay.for_a(), cfg());
            for _ in 0..lead / 4 {
                net.step_with(&mut [&mut a, &mut b], MS, &mut |n| relay.pump(n));
            }
            let ib = b.connect(net.now, relay.for_b(), cfg());
            let start = net.now;
            while !(a.is_connected(ia) && b.is_connected(ib)) {
                assert!(
                    net.now < start + limit,
                    "seed {seed}, listen {listen}: {:?} {:?}",
                    a.events,
                    b.events
                );
                net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
            }
            relay.filter = Box::new(|_, _| true);
            one_session(&mut net, &mut relay, &mut a, &mut b, (ia, ib));
        }
    }
}

#[test]
fn the_larger_connection_id_gives_the_keys() {
    let mut seen = [0; 2];
    while seen.contains(&0) {
        let mut net = Net::new();
        let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
        let (ta, tb) = (a.local_addr(), b.local_addr());
        let ia = a.connect(net.now, tb, cfg());
        let ib = b.connect(net.now, ta, cfg());
        net.run(&mut [&mut a, &mut b], MS * 100);
        assert!(a.is_connected(ia) && b.is_connected(ib));
        // The node with the smaller ID answered. The other one ignored.
        let (small, large) = if ia < ib { (&a, &b) } else { (&b, &a) };
        assert_eq!(small.hello_stats().accepted, 1);
        assert_eq!(large.hello_stats().accepted, 0);
        assert!(large.hello_stats().crossed >= 1);
        seen[usize::from(ia < ib)] += 1;
    }
}

#[test]
fn a_dial_after_the_hello_of_the_peer_gives_its_session() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let (_, ib) = net.link(&mut a, &mut b, cfg());
    let to = a.local_addr();
    assert_eq!(b.connect(net.now, to, cfg()), ib);
    // A later dial is for a peer that has started again.
    net.run(&mut [&mut a, &mut b], SEC * 4);
    assert_ne!(b.connect(net.now, to, cfg()), ib);
}

#[test]
fn two_dials_that_cross_one_dial_reach_a_session() {
    // The connection IDs are random, so each order occurs.
    for _ in 0..24 {
        let mut net = Net::new();
        let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
        let (ta, tb) = (a.local_addr(), b.local_addr());
        let first = a.connect(net.now, tb, cfg());
        b.connect(net.now, ta, cfg());
        let second = a.connect(net.now, tb, cfg());
        net.run(&mut [&mut a, &mut b], SEC * 4);
        for (i, id) in [first, second].into_iter().enumerate() {
            if a.is_connected(id) {
                a.send(net.now, id, i as u32, i as u8);
            }
        }
        net.run(&mut [&mut a, &mut b], MS * 200);
        assert_eq!(b.media.len(), a.connected_ids().len());
        assert!(!a.connected_ids().is_empty());
        let open = |n: &Node| {
            let mut ids = n.connected_ids();
            ids.retain(|&i| n.is_connected(i));
            ids.len()
        };
        assert_eq!(open(&a), open(&b), "{:?} {:?}", a.events, b.events);
    }
}

#[test]
fn a_late_copy_of_a_hello_keeps_the_session_of_another_dial() {
    let mut runs = 0;
    while runs < 4 {
        let mut net = Net::new();
        let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
        let mut relay = Relay::new(Some(a.local_addr()), Some(b.local_addr()));
        let hello = Rc::new(RefCell::new(Vec::new()));
        let h = hello.clone();
        // The hellos of A are lost, so one of its dials gets no session.
        relay.filter = Box::new(move |to_b, d| {
            if !to_b && is_client_hello(d) {
                h.replace(d.clone());
            }
            !(to_b && is_client_hello(d))
        });
        let dials = [(); 2].map(|_| a.connect(net.now, relay.for_a(), cfg()));
        let ib = b.connect(net.now, relay.for_b(), cfg());
        let answers = dials[0].max(dials[1]);
        if ib < answers {
            continue;
        }
        runs += 1;
        for _ in 0..2 {
            for _ in 0..20 {
                net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
            }
            assert!(a.is_connected(answers) && b.is_connected(ib));
            assert_eq!(a.events, [Event::Connected(answers)]);
            relay.send_to_a(&hello.borrow());
        }
    }
}

#[test]
fn a_dial_of_an_earlier_room_does_not_answer_a_new_hello() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(2), Node::in_room(1));
    let (ta, tb) = (a.local_addr(), b.local_addr());
    let old = a.connect(net.now, tb, cfg());
    a.set_room(Some(keys(1)), 16);
    let ib = b.connect(net.now, ta, cfg());
    net.run(&mut [&mut a, &mut b], SEC * 4);
    assert!(a.has(Event::ConnectFailed(old, ConnectError::NoAnswer)));
    assert!(b.is_connected(ib));
    assert_eq!(a.accepted_ids(), a.connected_ids());
    assert_eq!(a.accepted_ids().len(), 1);
}

#[test]
fn a_dial_that_answered_a_peer_with_other_keys_fails() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let mut other = keys(1);
    other.psk = [7; 32];
    b.set_room(Some(other), 16);
    let (ta, tb) = (a.local_addr(), b.local_addr());
    let ia = a.connect(net.now, tb, cfg());
    let ib = b.connect(net.now, ta, cfg());
    net.run(&mut [&mut a, &mut b], SEC * 4);
    for (n, id) in [(&a, ia), (&b, ib)] {
        assert!(n.has(Event::ConnectFailed(id, ConnectError::Unauthenticated)));
        assert!(n.connected_ids().is_empty());
    }
}

#[test]
fn dials_through_a_nat_hole_give_one_session() {
    // The connection IDs are random, and each order has its own exchange.
    let mut seen = [false; 2];
    while seen.contains(&false) {
        seen[usize::from(dials_through_a_nat_hole())] = true;
    }
}

/// Returns true when the first dial has the smaller connection ID.
fn dials_through_a_nat_hole() -> bool {
    // The NAT of B drops packets until B sends, and the other way round.
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    for n in [&mut a, &mut b] {
        n.set_lifecycle(Lifecycle {
            connect_timeout: Some(SEC * 10),
            ..Default::default()
        });
        n.set_raw_capacity(8);
    }
    let mut relay = Relay::new(Some(a.local_addr()), Some(b.local_addr()));
    let mut open = [false; 2];
    relay.filter = Box::new(move |to_b, _| {
        open[usize::from(to_b)] = true;
        open[usize::from(!to_b)]
    });
    let ia = a.connect(net.now, relay.for_a(), cfg());
    for _ in 0..200 {
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
    }
    assert!(b.events.is_empty());
    b.send_raw(relay.for_b(), b"\x80punch").unwrap();
    let ib = b.connect(net.now, relay.for_b(), cfg());
    for _ in 0..100 {
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
    }
    one_session(&mut net, &mut relay, &mut a, &mut b, (ia, ib));
    assert_eq!(a.next_raw().unwrap().data, b"\x80punch");
    a.close(net.now, ia, CloseReason::NORMAL);
    for _ in 0..100 {
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
    }
    assert!(b.has(Event::ClosedByPeer(ib, CloseReason::NORMAL)));
    ia < ib
}
