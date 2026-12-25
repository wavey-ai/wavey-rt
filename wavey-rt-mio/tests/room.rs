//! Room key: proof in the hello, refusals and recorded hellos.
mod support;

use std::cell::RefCell;
use std::net::UdpSocket;
use std::rc::Rc;
use std::time::Duration;
use support::*;
use wavey_rt_core::{CloseReason, SendError, SessionConfig};
use wavey_rt_mio::{ConnectError, Event, HelloError, Lifecycle, Refusal, RoomKeys};

/// Records the datagrams that `node` sends for a dial to a silent address.
fn first_hello(net: &mut Net, node: &mut Node) -> (u32, Vec<u8>, UdpSocket) {
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    silent.set_read_timeout(Some(SEC * 5)).unwrap();
    let id = node.connect(net.now, silent.local_addr().unwrap(), cfg());
    let mut buf = [0; 2048];
    let n = silent.recv(&mut buf).unwrap();
    (id, buf[..n].to_vec(), silent)
}

#[test]
fn nodes_of_one_room_connect_and_send_media() {
    for unordered in [false, true] {
        let mut net = Net::new();
        let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
        let with = |latency| SessionConfig {
            unordered_delivery: unordered,
            ..RoomKeys::session_config(latency)
        };
        b.set_listen_config(with(5_000));
        let (ia, ib) = net.link(&mut a, &mut b, with(40_000));
        assert_eq!(a.events, [Event::Connected(ia)]);
        assert_eq!(b.events, [Event::Accepted(ib), Event::Connected(ib)]);
        assert_eq!(b.latency_us(ib), Some(40_000));
        assert_eq!(a.peer(ia), Some(b.local_addr()));
        assert_eq!(b.peer(ib), Some(a.local_addr()));
        for i in 0..200 {
            a.send(net.now, ia, i, i as u8);
            b.send(net.now, ib, i, !(i as u8));
            net.step(&mut [&mut a, &mut b], MS * 5);
        }
        net.run(&mut [&mut a, &mut b], MS * 100);
        let want = |id, f: fn(u8) -> u8| (0..200).map(|i| (id, i, f(i as u8))).collect::<Vec<_>>();
        assert_eq!(b.media, want(ib, |i| i));
        assert_eq!(a.media, want(ia, |i| !i));
        assert_eq!(b.hello_stats().accepted, 1);
    }
}

#[test]
fn the_session_opens_when_packets_are_lost() {
    // The relay loses 40 % of all datagrams in each direction.
    for seed in 1..=20 {
        let mut net = Net::new();
        let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
        let mut relay = Relay::new(None, Some(b.local_addr()));
        let mut rng = Rng(seed * 0x9E37_79B9);
        relay.filter = Box::new(move |_, _| rng.below(10) >= 4);
        let id = a.connect(net.now, relay.for_a(), cfg());
        let start = net.now;
        while !(a.is_connected(id) && b.connected_ids().len() == 1) {
            assert!(net.now < start + SEC * 2, "seed {seed}: {:?}", a.events);
            net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
        }
        assert_eq!(b.accepted_ids().len(), 1);
        assert_eq!(a.events, [Event::Connected(id)]);
    }
}

#[test]
fn a_wrong_key_gives_no_session_and_an_event_at_both_ends() {
    let wrong_hello = RoomKeys {
        hello: [9; 32],
        ..keys(1)
    };
    // The callers have a different room, a different hello key and no room.
    for room in [Some(keys(2)), Some(wrong_hello), None] {
        let mut net = Net::new();
        let (mut a, mut b) = (Node::new(), Node::in_room(1));
        let limit = room.is_none().then_some(SEC * 3);
        a.set_room(room, 16);
        a.set_lifecycle(Lifecycle {
            connect_timeout: limit,
            ..Default::default()
        });
        let to = b.local_addr();
        let id = a.connect(net.now, to, cfg());
        net.step(&mut [&mut a, &mut b], MS);
        let refused = Event::HelloRefused(a.local_addr(), HelloError::WrongKey);
        assert_eq!(b.events, [refused]);
        net.run(&mut [&mut a, &mut b], Duration::from_millis(2_900));
        assert!(!a.is_connected(id) && a.events.is_empty());
        net.run(&mut [&mut a, &mut b], MS * 150);
        assert_eq!(
            a.events,
            [
                Event::ConnectFailed(id, ConnectError::NoAnswer),
                Event::Closed(id)
            ]
        );
        assert_eq!(b.hello_stats().accepted, 0);
        assert!(b.pop_accepted().is_none());
    }
}

#[test]
fn a_wrong_transport_key_ends_at_both_ends() {
    // The hello key is correct, so both ends make keys that are different.
    let mut net = Net::new();
    let (mut a, mut b) = (Node::new(), Node::in_room(1));
    a.set_room(
        Some(RoomKeys {
            psk: [9; 32],
            ..keys(1)
        }),
        16,
    );
    let to = b.local_addr();
    let id = a.connect(net.now, to, cfg());
    net.run(&mut [&mut a, &mut b], MS * 100);
    let ib = b.accepted_ids()[0];
    assert!(!a.is_connected(id) && !b.is_connected(ib));
    // The session holds media while it is not open.
    a.send(net.now, id, 0, 1);
    net.run(&mut [&mut a, &mut b], SEC * 4);
    let failed = |id| Event::ConnectFailed(id, ConnectError::Unauthenticated);
    assert_eq!(a.events, [failed(id), Event::Closed(id)]);
    assert_eq!(
        b.events,
        [Event::Accepted(ib), failed(ib), Event::Closed(ib)]
    );
    assert!(a.media.is_empty() && b.media.is_empty());
    assert_eq!(b.hello_stats().accepted, 1);
}

#[test]
fn a_caller_in_a_room_gets_no_session_from_a_listener_without_a_room() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::listener());
    let to = b.local_addr();
    let id = a.connect(net.now, to, cfg());
    net.run(&mut [&mut a, &mut b], SEC * 4);
    assert!(a.has(Event::ConnectFailed(id, ConnectError::NoAnswer)));
    assert!(b.has(Event::HelloRefused(a.local_addr(), HelloError::WrongKey)));
    assert_eq!(b.hello_stats().accepted, 0);
}

#[test]
fn a_recorded_hello_gives_no_session() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let to = b.local_addr();
    let mut relay = Relay::new(None, Some(to));
    let log = std::rc::Rc::new(RefCell::new(Vec::new()));
    let copy = log.clone();
    relay.filter = Box::new(move |to_b, d| {
        if to_b {
            copy.borrow_mut().push(d.clone());
        }
        true
    });
    let id = a.connect(net.now, relay.for_a(), cfg());
    for _ in 0..20 {
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
    }
    assert!(a.is_connected(id));
    let hello = log.borrow()[0].clone();
    assert!(is_client_hello(&hello));

    // From another address, and then from the first one after a restart.
    let thief = UdpSocket::bind("127.0.0.1:0").unwrap();
    thief.set_nonblocking(true).unwrap();
    for _ in 0..50 {
        thief.send_to(&hello, to).unwrap();
        net.step(&mut [&mut a, &mut b], MS);
    }
    assert_eq!(b.hello_stats().replayed, 50);
    assert_eq!(b.accepted_ids().len(), 1);
    assert!(
        thief.recv(&mut [0; 2048]).is_err(),
        "the thief gets no answer"
    );
    let ib = b.accepted_ids()[0];
    b.remove_session(ib);
    relay.send_to_b(&hello);
    net.step(&mut [&mut b], MS);
    assert_eq!(b.hello_stats().replayed, 51);
    assert_eq!(b.hello_stats().accepted, 1);
}

#[test]
fn a_false_server_hello_does_not_stop_the_correct_one() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let mut relay = Relay::new(None, Some(b.local_addr()));
    let sent = std::rc::Rc::new(RefCell::new(Vec::new()));
    let held = sent.clone();
    relay.filter = Box::new(move |to_b, d| {
        if !to_b && is_server_hello(d) && held.borrow().is_empty() {
            held.borrow_mut().push(d.clone());
            return false;
        }
        true
    });
    let id = a.connect(net.now, relay.for_a(), cfg());
    net.step_with(&mut [&mut a, &mut b], MS, &mut |n| relay.pump(n));
    let good = sent.borrow()[0].clone();
    let mut rng = Rng(7);
    for i in 0..500 {
        let mut bad = good.clone();
        match i % 4 {
            0 => bad[16..48].fill(0),
            1 => bad[92 + rng.below(1_088) as usize] ^= 1,
            2 => bad[56..80].fill(0),
            _ => bad[88..92].copy_from_slice(&(rng.next() as u32).to_be_bytes()),
        }
        relay.send_to_a(&bad);
    }
    net.settle();
    a.pass(net.now);
    assert!(!a.is_connected(id) && a.events.is_empty());
    // The caller made no keys, so it sent no proof of them.
    assert_eq!(a.stats(id).unwrap().wire_sent, 0);
    relay.send_to_a(&good);
    for _ in 0..4 {
        net.step_with(&mut [&mut a, &mut b], MS, &mut |n| relay.pump(n));
    }
    assert!(a.is_connected(id));
    assert_eq!(b.connected_ids().len(), 1);
}

#[test]
fn a_burst_of_false_hellos_costs_no_audio() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let to = b.local_addr();
    let (ia, ib) = net.link(&mut a, &mut b, cfg());
    let (_, hello, _silent) = first_hello(&mut net, &mut a);
    let flood = UdpSocket::bind("127.0.0.1:0").unwrap();
    flood.set_nonblocking(true).unwrap();
    let mut rng = Rng(3);
    // 2,048 hellos in 32 parts of one millisecond, with audio between them.
    for part in 0..64u32 {
        for _ in 0..if part < 32 { 64 } else { 0 } {
            let mut bad = hello.clone();
            for b in &mut bad[16..80] {
                *b = rng.next() as u8;
            }
            flood.send_to(&bad, to).unwrap();
        }
        a.send(net.now, ia, part, part as u8);
        net.step(&mut [&mut a, &mut b], MS);
    }
    net.run(&mut [&mut a, &mut b], MS * 100);
    let stats = b.hello_stats();
    assert_eq!((stats.accepted, stats.wrong_key), (1, 2_048));
    assert_eq!(b.accepted_ids(), [ib]);
    let got: Vec<u32> = b.media.iter().map(|m| m.1).collect();
    assert_eq!(got, (0..64).collect::<Vec<_>>());
    let s = b.stats(ib).unwrap();
    assert_eq!(
        (s.pkts_lost, s.pkts_dropped, s.tail_naks_triggered),
        (0, 0, 0)
    );
    assert_eq!(a.stats(ia).unwrap().pkts_rexmit, 0);
    assert!(
        flood.recv(&mut [0; 2048]).is_err(),
        "no answer to a false hello"
    );
    let refused = b.count(|e| matches!(e, Event::HelloRefused(..)));
    assert_eq!(refused, 1);
}

#[test]
fn a_full_listener_refuses_the_next_caller() {
    let mut net = Net::new();
    let mut b = Node::in_room(1);
    let to = b.local_addr();
    let mut callers: Vec<Node> = (0..17).map(|_| Node::in_room(1)).collect();
    let mut ids = Vec::new();
    for c in &mut callers[..16] {
        ids.push(net.link(c, &mut b, cfg()).0);
    }
    let last = &mut callers[16];
    let id = last.connect(net.now, to, cfg());
    net.step(&mut [last, &mut b], MS);
    assert_eq!(
        last.events,
        [Event::Refused(id, Refusal::Full), Event::Closed(id)]
    );
    assert!(b.has(Event::HelloRefused(last.local_addr(), HelloError::Full)));
    assert_eq!(b.accepted_ids().len(), 16);
    assert!(last.stats(id).is_none());

    // A link that ends makes space.
    callers[3].close(net.now, ids[3], CloseReason::NORMAL);
    net.run(&mut [&mut callers[3], &mut b], MS * 200);
    let last = &mut callers[16];
    net.link(last, &mut b, cfg());
}

#[test]
fn different_settings_give_an_event() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let to = b.local_addr();
    let id = a.connect(
        net.now,
        to,
        SessionConfig {
            max_payload: 1_000,
            ..cfg()
        },
    );
    net.run(&mut [&mut a, &mut b], Duration::from_millis(3_050));
    assert!(b.has(Event::HelloRefused(a.local_addr(), HelloError::Settings)));
    assert!(a.has(Event::ConnectFailed(id, ConnectError::NoAnswer)));
    assert_eq!(b.hello_stats().accepted, 0);
}

#[test]
fn a_copy_of_a_hello_gets_the_same_answer() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let mut relay = Relay::new(None, Some(b.local_addr()));
    let sent = std::rc::Rc::new(RefCell::new(Vec::new()));
    let held = sent.clone();
    // The first four answers are lost.
    relay.filter = Box::new(move |to_b, d| {
        if !to_b && is_server_hello(d) {
            held.borrow_mut().push(d.clone());
            return held.borrow().len() > 4;
        }
        true
    });
    let id = a.connect(net.now, relay.for_a(), cfg());
    while !a.is_connected(id) {
        assert!(net.now < net.start + SEC, "{:?}", a.events);
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
    }
    let sent = sent.borrow();
    assert!(sent.len() >= 5);
    // The time stamp and the proof follow the hello. The keys stay.
    assert!(sent
        .iter()
        .all(|d| d[16..48] == sent[0][16..48] && d[92..] == sent[0][92..]));
    assert!(sent[4][56..80] != sent[0][56..80]);
    assert_eq!(b.hello_stats().accepted, 1);
}

#[test]
fn a_caller_with_a_new_address_connects() {
    // The NAT of the caller gives it a new port after its first hello.
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let mut relays = [(); 2].map(|_| Relay::new(None, Some(b.local_addr())));
    let ports = relays.each_ref().map(Relay::for_b);
    // The second port gets what the caller sends to the first one.
    let queue = Rc::new(RefCell::new(Vec::new()));
    let q = queue.clone();
    relays[0].filter = Box::new(move |to_b, d| {
        if to_b {
            q.borrow_mut().push(d.clone());
        }
        false
    });
    let id = a.connect(net.now, relays[0].for_a(), cfg());
    let mut turn = 0;
    let replies = Rc::new(RefCell::new(Vec::new()));
    let r = replies.clone();
    relays[1].filter = Box::new(move |_, d| {
        r.borrow_mut().push(d.clone());
        false
    });
    let end = net.now + MS * 200;
    while net.now < end {
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| {
            relays[0].pump(n);
            for d in queue.borrow_mut().drain(..) {
                relays[turn.min(1)].send_to_b(&d);
                turn += 1;
            }
            relays[1].pump(n);
            for d in replies.borrow_mut().drain(..) {
                relays[0].send_to_a(&d);
            }
            n.settle();
        });
    }
    assert!(turn > 1 && a.is_connected(id), "{:?}", b.hello_stats());
    let ib = b.accepted_ids()[0];
    assert_eq!(b.events, [Event::Accepted(ib), Event::Connected(ib)]);
    assert_eq!(b.peer(ib), Some(ports[1]));
}

#[test]
fn callers_that_dial_together_connect() {
    // The room has one link for each caller. The last member finds it full.
    for (callers, links) in [(16, 16), (17, 16), (5, 2)] {
        let mut net = Net::new();
        let mut b = Node::in_room(1);
        b.set_room(Some(keys(1)), links);
        let to = b.local_addr();
        let mut all: Vec<Node> = (0..callers).map(|_| Node::in_room(1)).collect();
        let ids: Vec<u32> = all
            .iter_mut()
            .map(|c| c.connect(net.now, to, cfg()))
            .collect();
        let mut nodes: Vec<&mut Node> = all.iter_mut().collect();
        nodes.push(&mut b);
        net.run(&mut nodes, SEC * 4);
        let open = b.connected_ids();
        assert_eq!(open.len(), links);
        assert!(open.iter().all(|&id| b.is_connected(id)));
        let mut refused = 0;
        for (c, id) in all.iter().zip(ids) {
            if !c.is_connected(id) {
                refused += 1;
                let why = Event::Refused(id, Refusal::Full);
                assert_eq!(c.events, [why, Event::Closed(id)]);
            }
        }
        assert_eq!(refused, callers - links);
        let failed = b.count(|e| matches!(e, Event::ConnectFailed(..)));
        assert_eq!(b.accepted_ids().len(), links + failed);
        assert_eq!(b.hello_stats().full as usize, refused);
    }
}

#[test]
fn connected_means_that_the_peer_has_the_session() {
    // One direction loses each packet that is not a handshake packet.
    for lost_to_b in [true, false] {
        let mut net = Net::new();
        let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
        let mut relay = Relay::new(None, Some(b.local_addr()));
        relay.filter = Box::new(move |to_b, d| to_b != lost_to_b || d[0] >> 3 == 0x0B);
        let id = a.connect(net.now, relay.for_a(), cfg());
        while net.now < net.start + SEC * 6 {
            net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
        }
        let failed = |id| Event::ConnectFailed(id, ConnectError::Unauthenticated);
        assert_eq!(a.events, [failed(id), Event::Closed(id)]);
        let ib = b.accepted_ids()[0];
        if lost_to_b {
            let end = [Event::Accepted(ib), failed(ib), Event::Closed(ib)];
            assert_eq!(b.events, end);
        } else {
            // The listener has an open session. The caller tells it the end.
            let end = [
                Event::Accepted(ib),
                Event::Connected(ib),
                Event::ClosedByPeer(ib, CloseReason::TIMEOUT),
                Event::Closed(ib),
            ];
            assert_eq!(b.events, end);
        }
    }
}

#[test]
fn a_listener_can_close_a_session_that_is_not_open() {
    // The caller gets its keys after the last copy of the Close.
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let mut relay = Relay::new(None, Some(b.local_addr()));
    let start = net.now;
    let is_late = std::rc::Rc::new(std::cell::Cell::new(false));
    let late = is_late.clone();
    relay.filter = Box::new(move |to_b, d| to_b || late.get() || !is_server_hello(d));
    let id = a.connect(net.now, relay.for_a(), cfg());
    let why = CloseReason(CloseReason::APPLICATION.0);
    while net.now < start + SEC {
        is_late.set(net.now > start + MS * 105);
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
        if let Some(&ib) = b.accepted_ids().first() {
            b.close(net.now, ib, why);
        }
    }
    let ib = b.accepted_ids()[0];
    assert_eq!(a.events, [Event::ClosedByPeer(id, why), Event::Closed(id)]);
    assert_eq!(b.events, [Event::Accepted(ib), Event::Closed(ib)]);
}

#[test]
fn the_oldest_unproved_session_makes_space_for_a_new_caller() {
    let mut net = Net::new();
    let mut b = Node::in_room(1);
    // The smallest limit is eight sessions.
    b.set_room(Some(keys(1)), 4);
    let to = b.local_addr();
    // These callers send a correct hello and no more.
    let mut hellos = Vec::new();
    for _ in 0..10 {
        let mut c = Node::in_room(1);
        hellos.push(first_hello(&mut net, &mut c).1);
    }
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    for h in &hellos {
        s.send_to(h, to).unwrap();
        net.step(&mut [&mut b], MS * 30);
    }
    let ids = b.accepted_ids();
    assert_eq!(ids.len(), 10);
    let live = |b: &Node| ids.iter().filter(|&&i| b.stats(i).is_some()).count();
    assert_eq!(live(&b), 8);
    for &id in &ids[..2] {
        assert!(b.has(Event::ConnectFailed(id, ConnectError::Unauthenticated)));
    }
    // A caller with the keys still gets a session.
    let mut a = Node::in_room(1);
    net.link(&mut a, &mut b, cfg());
    net.run(&mut [&mut a, &mut b], SEC * 2);
    assert_eq!(live(&b), 0);
    assert_eq!(b.count(|e| matches!(e, Event::Closed(_))), 10);
}

#[test]
fn a_session_that_exists_keeps_its_keys_when_the_room_changes() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let (ia, ib) = net.link(&mut a, &mut b, cfg());
    b.set_room(Some(keys(2)), 16);
    a.send(net.now, ia, 0, 5);
    net.run(&mut [&mut a, &mut b], MS * 100);
    assert_eq!(b.media, [(ib, 0, 5)]);
    let to = b.local_addr();
    let id = a.connect(net.now, to, cfg());
    net.run(&mut [&mut a, &mut b], SEC * 4);
    assert!(a.has(Event::ConnectFailed(id, ConnectError::NoAnswer)));
    a.set_room(Some(keys(2)), 16);
    net.link(&mut a, &mut b, cfg());
}

#[test]
fn an_unknown_connection_gives_no_result() {
    let mut a = Node::in_room(1);
    let now = std::time::Instant::now();
    assert_eq!(a.peer(77), None);
    assert_eq!(a.take_send_errors(77), None);
    assert!(!a.close(now, 77, CloseReason::NORMAL));
    assert!(a.closed(77).is_none() && a.last_heard(77).is_none());
    let send = a.try_send_unit(now, 77, 0, 0, 1, wavey_rt_core::Priority::Audio, b"x");
    assert_eq!(send, Err(SendError::UnknownConnection));
}
