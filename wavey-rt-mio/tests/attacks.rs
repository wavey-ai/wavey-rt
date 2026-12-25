//! An outsider who can record, change, hold and send datagrams, and who has no
//! key of the room.
mod support;

use std::cell::{Cell, RefCell};
use std::net::{SocketAddr, UdpSocket};
use std::rc::Rc;
use std::time::Duration;
use support::*;
use wavey_rt_core::{CloseReason, SessionConfig, SessionCrypto};
use wavey_rt_mio::{ConnectError, Event, Lifecycle, ListenLimits, Refusal};

type Shared<T> = Rc<RefCell<T>>;

fn socket() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_nonblocking(true).unwrap();
    s
}

fn addr(s: &UdpSocket) -> SocketAddr {
    s.local_addr().unwrap()
}

/// Reads all datagrams that wait on `s`.
fn drain(s: &UdpSocket) -> Vec<Vec<u8>> {
    let mut buf = [0; 2048];
    std::iter::from_fn(|| s.recv(&mut buf).ok().map(|n| buf[..n].to_vec())).collect()
}

/// Client hellos of `n` dials of `node`.
fn record(net: &Net, node: &mut Node, n: usize) -> Vec<Vec<u8>> {
    (0..n)
        .map(|_| {
            let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
            silent.set_read_timeout(Some(SEC * 5)).unwrap();
            let id = node.connect(net.now, addr(&silent), cfg());
            let mut buf = [0; 2048];
            let len = silent.recv(&mut buf).unwrap();
            assert!(node.remove_session(id));
            buf[..len].to_vec()
        })
        .collect()
}

fn both_modes(mut test: impl FnMut(SessionConfig)) {
    for unordered_delivery in [false, true] {
        test(SessionConfig {
            unordered_delivery,
            ..cfg()
        });
    }
}

/// Configured keys of one end. The other end has the same keys in the other
/// order.
fn keyed(c: &SessionConfig, tx: u8, rx: u8) -> SessionConfig {
    SessionConfig {
        crypto: Some(SessionCrypto::from_keys([tx; 32], [rx; 32])),
        ..c.clone()
    }
}

fn listen(n: &mut Node, c: &SessionConfig) {
    n.set_listen_config(SessionConfig {
        latency_us: 5_000,
        ..c.clone()
    });
}

/// Sends each datagram for one of the two sockets to `to` from the other one.
fn reflect(p: &UdpSocket, q: &UdpSocket, to: SocketAddr, log: &mut Vec<Vec<u8>>) {
    for (from, back) in [(p, q), (q, p)] {
        for d in drain(from) {
            back.send_to(&d, to).unwrap();
            log.push(d);
        }
    }
}

#[test]
fn a_node_does_not_connect_to_itself() {
    // With one dial the node also listens. Two dials need no listener.
    for dials in [1, 2] {
        let mut net = Net::new();
        let mut a = if dials == 1 {
            Node::in_room(1)
        } else {
            let mut a = Node::new();
            a.set_room(Some(keys(1)), 16);
            a
        };
        let (p, q) = (socket(), socket());
        let to = a.local_addr();
        let ids: Vec<u32> = [&p, &q][..dials]
            .iter()
            .map(|s| a.connect(net.now, addr(s), cfg()))
            .collect();
        let mut log = Vec::new();
        let end = net.now + SEC * 4;
        while net.now < end {
            net.step_with(&mut [&mut a], MS * 5, &mut |n| {
                reflect(&p, &q, to, &mut log);
                n.settle();
            });
        }
        // A dial sends hellos after 0, 50, 150, 350, 750, 1,550 and 2,350 ms.
        assert_eq!(log.len(), 7 * dials);
        assert!(log.iter().all(|d| is_client_hello(d)));
        assert!(a.connected_ids().is_empty() && a.accepted_ids().is_empty());
        for id in ids {
            assert!(a.has(Event::ConnectFailed(id, ConnectError::NoAnswer)));
        }
        // The node remembers its hello after the end of the dial.
        assert_eq!(a.hello_stats().replayed, log.len() as u64);
        a.set_listen_config(cfg());
        p.send_to(&log[0], to).unwrap();
        net.step(&mut [&mut a], MS);
        assert!(a.accepted_ids().is_empty());
    }
}

#[test]
fn a_recorded_hello_does_not_block_a_dial() {
    both_modes(|c| {
        for copies in [1, 12] {
            let mut net = Net::new();
            let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
            listen(&mut b, &c);
            let old = record(&net, &mut b, copies);
            // The hellos come from the address that A uses for B.
            let mut relay = Relay::new(Some(a.local_addr()), Some(b.local_addr()));
            relay.send_to_a(&old[0]);
            net.step(&mut [&mut a], MS);
            let half_open = a.accepted_ids();
            assert_eq!(half_open.len(), 1);
            let id = a.connect(net.now, relay.for_a(), c.clone());
            assert_eq!(id, half_open[0], "the hello can be a new one");
            let mut turn = 0;
            for _ in 0..60 {
                net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| {
                    turn += 1;
                    relay.send_to_a(&old[turn % copies]);
                    relay.pump(n);
                });
            }
            assert!(a.is_connected(id), "{copies} hellos: {:?}", a.events);
            let ib = b.accepted_ids()[0];
            assert_eq!(b.connected_ids(), [ib]);
            a.send(net.now, id, 1, 7);
            b.send(net.now, ib, 1, 8);
            for _ in 0..10 {
                net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
            }
            assert!(a.media.contains(&(id, 1, 8)) && b.media.contains(&(ib, 1, 7)));
        }
    });
}

#[test]
fn a_dial_after_a_recorded_hello_has_the_limit_of_a_dial() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let old = record(&net, &mut b, 1);
    let silent = socket();
    silent.send_to(&old[0], a.local_addr()).unwrap();
    net.step(&mut [&mut a], MS);
    net.run(&mut [&mut a], MS * 1_900);
    let id = a.connect(net.now, addr(&silent), cfg());
    assert_eq!(a.accepted_ids(), [id]);
    net.run(&mut [&mut a], MS * 2_900);
    assert_eq!(a.events, [Event::Accepted(id)]);
    assert!(drain(&silent).iter().any(|d| is_client_hello(d)));
    net.run(&mut [&mut a], MS * 200);
    let why = ConnectError::Unauthenticated;
    assert_eq!(
        a.events[1..],
        [Event::ConnectFailed(id, why), Event::Closed(id)]
    );
}

#[test]
fn recorded_hellos_take_no_link() {
    let mut net = Net::new();
    let mut b = Node::in_room(1);
    b.set_room(Some(keys(1)), 3);
    let old = record(&net, &mut Node::in_room(1), 60);
    let (thief, to) = (socket(), b.local_addr());
    let mut members = [Node::in_room(1), Node::in_room(1)];
    for m in &mut members {
        net.link(m, &mut b, cfg());
    }
    for few in old.chunks(6) {
        // The recorded hellos arrive before and during the dial.
        few[..3].iter().for_each(|h| {
            thief.send_to(h, to).unwrap();
        });
        net.step(&mut [&mut b], MS);
        let mut c = Node::in_room(1);
        let id = c.connect(net.now, to, cfg());
        few[3..].iter().for_each(|h| {
            thief.send_to(h, to).unwrap();
        });
        net.run(&mut [&mut c, &mut b], MS * 50);
        assert_eq!(c.events, [Event::Connected(id)]);
        c.close(net.now, id, CloseReason::NORMAL);
        net.run(&mut [&mut c, &mut b], MS * 200);
    }
    let [m0, m1] = &mut members;
    net.run(&mut [m0, m1, &mut b], MS * 100);
    assert_eq!((b.hello_stats().full, b.hello_stats().replayed), (0, 0));
    assert_eq!(b.connected_ids().len(), 12);
}

#[test]
fn one_source_of_recorded_hellos_removes_its_own_sessions() {
    let mut net = Net::new();
    let mut b = Node::in_room(1);
    let to = b.local_addr();
    let old = record(&net, &mut Node::in_room(1), 40);
    // A member has a slow path. Its proof needs 100 ms.
    let mut a = Node::in_room(1);
    let mut relay = Relay::new(None, Some(to));
    let hold = Rc::new(Cell::new(true));
    let h = hold.clone();
    relay.filter = Box::new(move |to_b, d| !to_b || is_client_hello(d) || !h.get());
    let id = a.connect(net.now, relay.for_a(), cfg());
    let thief = socket();
    for (i, h) in old.iter().enumerate() {
        hold.set(i < 30);
        thief.send_to(h, to).unwrap();
        net.step_with(&mut [&mut a, &mut b], MS * 3, &mut |n| relay.pump(n));
    }
    assert!(a.is_connected(id));
    assert_eq!(b.connected_ids().len(), 1);
    let live = b.accepted_ids();
    let live = live.iter().filter(|&&i| b.stats(i).is_some()).count();
    assert_eq!(live, 17, "one link and sixteen half-open sessions");
}

#[test]
fn a_refusal_needs_the_address_of_the_dial() {
    let mut net = Net::new();
    let (mut a, b, mut full) = (Node::in_room(1), Node::in_room(1), Node::in_room(1));
    full.set_room(Some(keys(1)), 0);
    let mut relay = Relay::new(None, Some(b.local_addr()));
    let hellos: Shared<Vec<Vec<u8>>> = Rc::default();
    let h = hellos.clone();
    relay.filter = Box::new(move |_, d| {
        h.borrow_mut().push(d.clone());
        false
    });
    let id = a.connect(net.now, relay.for_a(), cfg());
    net.step_with(&mut [&mut a], MS, &mut |n| relay.pump(n));
    // A full node refuses the hello that A sent to B.
    let thief = socket();
    thief
        .send_to(&hellos.borrow()[0], full.local_addr())
        .unwrap();
    net.step(&mut [&mut full], MS);
    let reject = drain(&thief).remove(0);
    assert_eq!(reject.len(), 24);
    thief.send_to(&reject, a.local_addr()).unwrap();
    net.step(&mut [&mut a], MS);
    assert!(a.events.is_empty());
    // The same bytes from the address of B end the dial.
    relay.send_to_a(&reject);
    net.step(&mut [&mut a], MS);
    let refused = Event::Refused(id, Refusal::Full);
    assert_eq!(a.events, [refused, Event::Closed(id)]);
}

/// Packet type of a datagram of a session.
fn kind(d: &[u8]) -> u8 {
    d[0] >> 3 & 7
}

#[test]
fn a_recorded_packet_does_not_move_a_peer() {
    both_modes(|c| {
        for in_room in [true, false] {
            let mut net = Net::new();
            let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
            let (mut ca, mut cb) = (c.clone(), c.clone());
            if !in_room {
                (ca, cb) = (keyed(&c, 3, 4), keyed(&c, 4, 3));
                a.set_room(None, 0);
                b.set_room(None, 0);
            }
            listen(&mut b, &cb);
            let mut relay = Relay::new(None, Some(b.local_addr()));
            let log: Shared<Vec<(bool, Vec<u8>)>> = Rc::default();
            let l = log.clone();
            relay.filter = Box::new(move |to_b, d| {
                l.borrow_mut().push((to_b, d.clone()));
                true
            });
            let id = a.connect(net.now, relay.for_a(), ca);
            for i in 0..40 {
                net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
                if a.is_connected(id) {
                    a.send(net.now, id, i, 1);
                }
                if let Some(&ib) = b.accepted_ids().first() {
                    b.send(net.now, ib, i, 2);
                }
            }
            let ib = b.accepted_ids()[0];
            // Each recorded packet comes again from another address.
            let thief = socket();
            let packets = log.borrow().clone();
            for (to_b, d) in packets.iter().filter(|p| kind(&p.1) != 3) {
                let to = if *to_b { &b } else { &a }.local_addr();
                thief.send_to(d, to).unwrap();
                net.step(&mut [&mut a, &mut b], MS);
                assert_eq!(a.peer(id), Some(relay.for_a()), "type {}", kind(d));
                assert_eq!(b.peer(ib), Some(relay.for_b()), "type {}", kind(d));
            }
            assert!(packets.iter().any(|p| p.0) && packets.iter().any(|p| !p.0));
            assert!(drain(&thief).is_empty());
        }
    });
}

#[test]
fn a_recorded_hello_with_configured_keys_gets_no_encrypted_packet() {
    let options = |n: &mut Node| {
        n.set_lifecycle(Lifecycle {
            keepalive: Some(MS * 100),
            ..Default::default()
        });
        n.set_listen_limits(ListenLimits {
            max_half_open: Some(4),
            half_open_timeout: Some(SEC),
            hellos_per_source: None,
        });
    };
    let c = keyed(&cfg(), 3, 4);
    let mut net = Net::new();
    let (mut a, mut b) = (Node::new(), Node::new());
    b.set_listen_config(keyed(&c, 4, 3));
    options(&mut b);
    // The application closes the first session. The second one has a limit.
    for (i, hello) in record_keyed(&net, &mut a, &c, 2).iter().enumerate() {
        let thief = socket();
        thief.send_to(hello, b.local_addr()).unwrap();
        net.step(&mut [&mut b], MS);
        let id = b.accepted_ids()[i];
        if i == 0 {
            assert!(b.close(net.now, id, CloseReason::NORMAL));
        }
        net.run(&mut [&mut b], MS * 1_200);
        let answers = drain(&thief);
        assert_eq!(answers.len(), 1);
        assert_eq!((answers[0].len(), answers[0][0]), (92, 0x5A));
        assert!(b.has(Event::Closed(id)));
        // The loop has no early wake for the keepalive.
        assert_eq!(b.next_timeout(net.now), None);
    }
    // The first packet of a caller starts the keepalive and the Close.
    let (ia, ib) = net.link(&mut a, &mut b, c);
    a.send(net.now, ia, 0, 1);
    net.run(&mut [&mut a, &mut b], MS * 100);
    let heard = a.last_heard(ia).unwrap();
    net.run(&mut [&mut a, &mut b], MS * 300);
    assert!(a.last_heard(ia).unwrap() >= heard + MS * 200);
    assert!(b.close(net.now, ib, CloseReason::NORMAL));
    net.run(&mut [&mut a, &mut b], MS * 200);
    assert!(a.has(Event::ClosedByPeer(ia, CloseReason::NORMAL)));
}

/// Hellos with configured keys.
fn record_keyed(net: &Net, a: &mut Node, c: &SessionConfig, n: usize) -> Vec<Vec<u8>> {
    let silent = socket();
    let to = addr(&silent);
    for _ in 0..n {
        let id = a.connect(net.now, to, c.clone());
        assert!(a.remove_session(id));
    }
    net.settle();
    let all = drain(&silent);
    assert_eq!(all.len(), n);
    all
}

/// Limits of the plug-ins.
fn with_limits(mut n: Node) -> Node {
    n.set_lifecycle(Lifecycle {
        connect_timeout: None,
        idle_timeout: Some(SEC * 3),
        keepalive: Some(MS * 250),
    });
    n
}

fn run(net: &mut Net, nodes: &mut [&mut Node], relay: &mut Relay, time: Duration) {
    let end = net.now + time;
    while net.now < end {
        net.step_with(nodes, MS * 5, &mut |n| relay.pump(n));
    }
}

#[test]
fn recorded_hellos_in_one_round_trip_do_not_end_a_dial() {
    // The hellos come from the address of the caller, or from others.
    for own_address in [true, false] {
        for count in [16, 40] {
            let mut net = Net::new();
            let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
            let old = record(&net, &mut Node::in_room(1), count);
            let thieves: Vec<_> = (0..count).map(|_| socket()).collect();
            let to = b.local_addr();
            let mut relay = Relay::new(None, Some(to));
            // The proof of the caller waits until all hellos have arrived.
            let hold = Rc::new(Cell::new(true));
            let h = hold.clone();
            relay.filter = Box::new(move |to_b, d| !to_b || is_client_hello(d) || !h.get());
            let id = a.connect(net.now, relay.for_a(), cfg());
            run(&mut net, &mut [&mut a, &mut b], &mut relay, MS * 5);
            for (i, h) in old.iter().enumerate() {
                if own_address {
                    relay.send_to_b(h);
                } else {
                    thieves[i].send_to(h, to).unwrap();
                }
                if i % 8 == 7 {
                    run(&mut net, &mut [&mut a, &mut b], &mut relay, MS * 5);
                }
            }
            hold.set(false);
            run(&mut net, &mut [&mut a, &mut b], &mut relay, SEC * 4);
            assert!(a.is_connected(id), "{own_address} {count}: {:?}", a.events);
            assert_eq!(b.connected_ids().len(), 1);
            // Each recorded hello makes one session at most.
            for h in old.iter().cycle().take(3 * count) {
                relay.send_to_b(h);
                net.step(&mut [&mut b], MS * 20);
            }
            assert_eq!(b.accepted_ids().len(), 1 + count);
        }
    }
}

#[test]
fn a_recorded_hello_does_not_end_crossed_dials() {
    let mut net = Net::new();
    let old = record(&net, &mut Node::in_room(1), 40);
    let caller = |hello: &[u8]| u32::from_be_bytes(hello[88..92].try_into().unwrap());
    for _ in 0..8 {
        let mut a = with_limits(Node::in_room(1));
        let mut b = with_limits(Node::in_room(1));
        let mut relay = Relay::new(Some(a.local_addr()), Some(b.local_addr()));
        let ia = a.connect(net.now, relay.for_a(), cfg());
        let ib = b.connect(net.now, relay.for_b(), cfg());
        // The smaller connection ID answers. The recorded hello arrives after
        // the hello of the peer, and before its proof.
        let (to_b, low) = (ib < ia, ia.min(ib));
        let Some(recorded) = old.iter().find(|h| caller(h) > low) else {
            continue;
        };
        let answered = Rc::new(Cell::new(false));
        let seen = answered.clone();
        relay.filter = Box::new(move |dir, d| {
            seen.set(seen.get() || dir == to_b && is_client_hello(d));
            true
        });
        let mut sent = false;
        for _ in 0..800 {
            net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| {
                relay.pump(n);
                if answered.get() && !std::mem::replace(&mut sent, true) {
                    let send = if to_b {
                        Relay::send_to_b
                    } else {
                        Relay::send_to_a
                    };
                    send(&relay, recorded);
                    n.settle();
                }
            });
        }
        assert!(sent);
        assert_eq!(a.events, [Event::Connected(ia)]);
        assert_eq!(b.events, [Event::Connected(ib)]);
    }
}

#[test]
fn a_copied_hello_does_not_stop_a_dial() {
    // A copy of each hello arrives first, from another address. The peer can
    // dial at the same time.
    for crossed in [false, true] {
        for _ in 0..6 {
            let mut net = Net::new();
            let mut a = with_limits(Node::in_room(1));
            let mut b = with_limits(Node::in_room(1));
            let thief = socket();
            let ends = [a.local_addr(), b.local_addr()];
            let mut relay = Relay::new(Some(ends[0]), Some(ends[1]));
            relay.filter = Box::new(move |to_b, d| {
                if is_client_hello(d) {
                    thief.send_to(d, ends[usize::from(to_b)]).unwrap();
                }
                true
            });
            let ia = a.connect(net.now, relay.for_a(), cfg());
            let ib = crossed.then(|| b.connect(net.now, relay.for_b(), cfg()));
            run(&mut net, &mut [&mut a, &mut b], &mut relay, SEC * 4);
            assert_eq!(a.connected_ids(), [ia], "{:?}", a.events);
            assert_eq!(b.connected_ids().len(), 1, "{:?}", b.events);
            let ib = ib.unwrap_or(b.connected_ids()[0]);
            assert!(a.is_connected(ia) && b.is_connected(ib));
            a.send(net.now, ia, 1, 7);
            b.send(net.now, ib, 1, 8);
            run(&mut net, &mut [&mut a, &mut b], &mut relay, MS * 50);
            assert_eq!(
                (&a.media[..], &b.media[..]),
                (&[(ia, 1, 8)][..], &[(ib, 1, 7)][..])
            );
        }
    }
}

#[test]
fn copies_that_arrive_first_do_not_take_the_media() {
    both_modes(|c| {
        let mut net = Net::new();
        let mut a = with_limits(Node::in_room(1));
        let mut b = with_limits(Node::in_room(1));
        listen(&mut b, &c);
        let to = b.local_addr();
        let mut relay = Relay::new(None, Some(to));
        let id = a.connect(net.now, relay.for_a(), c);
        run(&mut net, &mut [&mut a, &mut b], &mut relay, MS * 100);
        let ib = b.accepted_ids()[0];
        // From now on, a copy of each packet to B arrives 1 ms earlier.
        let thief = socket();
        for i in 0..1_000 {
            b.send(net.now, ib, i, 1);
            a.pass(net.now);
            b.pass(net.now);
            net.settle();
            let mut late = Vec::new();
            relay.pump_with(&net, &mut |d| {
                thief.send_to(d, to).unwrap();
                late.push(d.to_vec());
            });
            b.pass(net.now);
            net.now += MS;
            late.iter().for_each(|d| relay.send_to_b(d));
            net.settle();
            b.pass(net.now);
            net.now += MS * 4;
        }
        run(&mut net, &mut [&mut a, &mut b], &mut relay, MS * 100);
        assert!(a.is_connected(id) && b.is_connected(ib), "{:?}", a.events);
        assert_eq!(b.peer(ib), Some(relay.for_b()));
        let taken = drain(&thief).len();
        assert!(
            a.media.len() > 990 && taken < 10,
            "{} {taken}",
            a.media.len()
        );
    });
}

#[test]
fn a_copied_hello_does_not_take_the_media() {
    // The copy of the hello arrives first. Copies of the packets arrive later.
    let mut net = Net::new();
    let mut a = with_limits(Node::in_room(1));
    let mut b = with_limits(Node::in_room(1));
    let (thief, to) = (Rc::new(socket()), b.local_addr());
    let mut relay = Relay::new(None, Some(to));
    let late: Shared<Vec<Vec<u8>>> = Rc::default();
    let (l, t) = (late.clone(), thief.clone());
    relay.filter = Box::new(move |to_b, d| {
        if to_b && is_client_hello(d) {
            t.send_to(d, to).unwrap();
        } else if to_b {
            l.borrow_mut().push(d.clone());
        }
        true
    });
    let id = a.connect(net.now, relay.for_a(), cfg());
    run(&mut net, &mut [&mut a, &mut b], &mut relay, MS * 100);
    let ib = b.accepted_ids()[0];
    drain(&thief);
    for i in 0..1_000 {
        b.send(net.now, ib, i, 1);
        for d in late.borrow_mut().drain(..) {
            thief.send_to(&d, to).unwrap();
        }
        run(&mut net, &mut [&mut a, &mut b], &mut relay, MS * 5);
    }
    assert!(a.is_connected(id) && b.is_connected(ib));
    assert_eq!((b.peer(ib), a.media.len()), (Some(relay.for_b()), 1_000));
    assert!(drain(&thief).is_empty());
}

#[test]
fn recorded_hellos_in_one_pass_make_few_sessions() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let to = b.local_addr();
    let old = record(&net, &mut Node::in_room(1), 200);
    let thief = socket();
    for (i, h) in old.iter().enumerate() {
        thief.send_to(h, to).unwrap();
        if i % 20 == 19 {
            net.settle();
        }
    }
    // The hello of the caller is the last one in the queue.
    let id = a.connect(net.now, to, cfg());
    net.settle();
    b.pass(net.now);
    assert_eq!(b.accepted_ids().len(), 8);
    assert_eq!(
        (b.hello_stats().accepted, b.hello_stats().too_many),
        (8, 193)
    );
    // The next hello of the caller is successful.
    net.run(&mut [&mut a, &mut b], MS * 60);
    assert!(a.is_connected(id));
}

#[test]
fn withheld_packets_do_not_keep_a_session() {
    let mut net = Net::new();
    let mut a = with_limits(Node::in_room(1));
    let mut b = with_limits(Node::in_room(1));
    let mut relay = Relay::new(None, Some(b.local_addr()));
    let held: Shared<Vec<Vec<u8>>> = Rc::default();
    let hold = Rc::new(Cell::new(false));
    let (h, on) = (held.clone(), hold.clone());
    relay.filter = Box::new(move |to_b, d| {
        if to_b && on.get() {
            h.borrow_mut().push(d.clone());
        }
        !(to_b && on.get())
    });
    let id = a.connect(net.now, relay.for_a(), cfg());
    run(&mut net, &mut [&mut a, &mut b], &mut relay, MS * 200);
    let ib = b.accepted_ids()[0];
    hold.set(true);
    for i in 0..200 {
        a.send(net.now, id, i, 1);
        run(&mut net, &mut [&mut a, &mut b], &mut relay, MS * 5);
    }
    assert!(a.remove_session(id));
    let left = net.now;
    // One of the packets arrives each 2.9 s.
    let packets = held.borrow().clone();
    assert!(packets.len() >= 200);
    for d in &packets {
        relay.send_to_b(d);
        net.settle();
        for _ in 0..29 {
            net.step(&mut [&mut b], MS * 100);
        }
        if b.has(Event::PeerLost(ib)) {
            break;
        }
    }
    let kept = net.now - left;
    assert!(kept < SEC * 10, "B kept the session for {kept:?}");
}
