//! Events, time limits, keepalive and close.
mod support;

use std::cell::Cell;
use std::net::UdpSocket;
use std::rc::Rc;
use std::time::Duration;
use support::*;
use wavey_rt_core::{CloseOrigin, CloseReason, Priority, SendError, SessionConfig};
use wavey_rt_mio::{ConnectError, Event, Lifecycle, ListenLimits};

/// A caller and a listener without a room, then the same nodes in a room.
fn both(mut test: impl FnMut(Net, Node, Node)) {
    test(Net::new(), Node::new(), Node::listener());
    test(Net::new(), Node::in_room(1), Node::in_room(1));
}

fn limits(idle_ms: u64, keepalive_ms: u64) -> Lifecycle {
    let time = |ms| (ms > 0).then(|| Duration::from_millis(ms));
    Lifecycle {
        connect_timeout: None,
        idle_timeout: time(idle_ms),
        keepalive: time(keepalive_ms),
    }
}

#[test]
fn a_dial_fails_after_its_limit() {
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = silent.local_addr().unwrap();
    for (room, limit, fails_at) in [
        (false, Some(700), Some(700)),
        (true, Some(700), Some(700)),
        (true, None, Some(3_000)),
        (false, None, None),
    ] {
        let mut net = Net::new();
        let mut a = if room { Node::in_room(1) } else { Node::new() };
        a.set_lifecycle(Lifecycle {
            connect_timeout: limit.map(Duration::from_millis),
            ..Default::default()
        });
        let id = a.connect(net.now, to, cfg());
        // The engine names the time of its next event.
        let mut end = None;
        while net.now < net.start + SEC * 10 && end.is_none() {
            a.pass(net.now);
            if !a.events.is_empty() {
                end = Some((net.now - net.start).as_millis());
            }
            net.now += a.next_timeout(net.now).unwrap_or(SEC);
        }
        assert_eq!(end, fails_at);
        if end.is_some() {
            let failed = Event::ConnectFailed(id, ConnectError::NoAnswer);
            assert_eq!(a.events, [failed, Event::Closed(id)]);
            assert!(a.stats(id).is_none());
            assert_eq!(a.next_timeout(net.now), None);
        }
    }
}

#[test]
fn a_silent_peer_is_lost_after_the_idle_timeout() {
    both(|mut net, mut a, mut b| {
        let (ia, ib) = net.link(&mut a, &mut b, cfg());
        b.set_lifecycle(limits(1_000, 0));
        a.send(net.now, ia, 0, 1);
        net.step(&mut [&mut a, &mut b], MS);
        let heard = b.last_heard(ib).unwrap();
        // The engine counts in microseconds.
        assert!(net.now - MS - heard <= Duration::from_micros(1));
        let end = loop {
            b.pass(net.now);
            if b.has(Event::PeerLost(ib)) {
                break net.now;
            }
            net.now += b.next_timeout(net.now).expect("a deadline");
        };
        assert!((end - heard).abs_diff(SEC) <= Duration::from_micros(2));
        assert_eq!(b.events.last(), Some(&Event::Closed(ib)));
        assert!(!b.is_connected(ib) && b.stats(ib).is_none());
        // The other end has no limit.
        assert!(a.is_connected(ia));
    });
}

#[test]
fn keepalives_hold_an_idle_session_open() {
    both(|mut net, mut a, mut b| {
        a.set_lifecycle(limits(1_000, 300));
        b.set_lifecycle(limits(1_000, 300));
        let (ia, ib) = net.link(&mut a, &mut b, cfg());
        let before = a.stats(ia).unwrap().wire_sent;
        net.run(&mut [&mut a, &mut b], SEC * 60);
        assert!(a.is_connected(ia) && b.is_connected(ib));
        let sent = a.stats(ia).unwrap().wire_sent - before;
        assert!((190..=205).contains(&sent), "{sent} packets in 60 s");
        assert!(a.media.is_empty() && b.media.is_empty());
        assert_eq!(a.stats(ia).unwrap().pkts_sent, 0);
    });
}

#[test]
fn media_replaces_the_keepalive() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::new(), Node::listener());
    let (ia, _) = net.link(&mut a, &mut b, cfg());
    let send = |a: &mut Node, b: &mut Node, net: &mut Net| {
        let before = a.stats(ia).unwrap().wire_sent;
        for i in 0..400 {
            a.send(net.now, ia, i, 0);
            net.step(&mut [&mut *a, &mut *b], MS * 5);
        }
        a.stats(ia).unwrap().wire_sent - before
    };
    let without = send(&mut a, &mut b, &mut net);
    a.set_lifecycle(limits(0, 50));
    let with = send(&mut a, &mut b, &mut net);
    assert!(
        with <= without,
        "{with} packets, {without} without keepalive"
    );
}

#[test]
fn a_keepalive_moves_an_idle_session_to_a_new_nat_mapping() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    a.set_lifecycle(limits(1_000, 200));
    b.set_lifecycle(limits(1_000, 200));
    let to = b.local_addr();
    let mut first = Relay::new(None, Some(to));
    let id = a.connect(net.now, first.for_a(), cfg());
    for _ in 0..40 {
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| first.pump(n));
    }
    let ib = b.accepted_ids()[0];
    assert_eq!(b.peer(ib), Some(first.for_b()));
    // The NAT gives the caller a new port on its public side.
    let new = UdpSocket::bind("127.0.0.1:0").unwrap();
    new.set_nonblocking(true).unwrap();
    let mut second = Relay::new(None, Some(to));
    let old_side = std::mem::replace(&mut first, Relay::new(None, None));
    let mut buf = [0; 2048];
    let end = net.now + SEC * 5;
    let mut old_side = old_side;
    old_side.b = None;
    let queue = Rc::new(std::cell::RefCell::new(Vec::new()));
    let q = queue.clone();
    old_side.filter = Box::new(move |to_b, d| {
        if to_b {
            q.borrow_mut().push(d.clone());
        }
        false
    });
    while net.now < end {
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| {
            old_side.pump(n);
            for d in queue.borrow_mut().drain(..) {
                new.send_to(&d, to).unwrap();
            }
            while let Ok((n, _)) = new.recv_from(&mut buf) {
                old_side.send_to_a(&buf[..n]);
            }
            n.settle();
        });
    }
    second.b = None;
    assert!(a.is_connected(id) && b.is_connected(ib));
    assert_eq!(b.peer(ib), new.local_addr().ok());
    assert_eq!(b.count(|e| matches!(e, Event::PeerLost(_))), 0);
}

#[test]
fn both_ends_learn_the_reason_of_a_close() {
    for unordered in [false, true] {
        both(|mut net, mut a, mut b| {
            let c = |latency_us| SessionConfig {
                unordered_delivery: unordered,
                latency_us,
                ..cfg()
            };
            b.set_listen_config(c(5_000));
            let (ia, ib) = net.link(&mut a, &mut b, c(40_000));
            for i in 0..10 {
                a.send(net.now, ia, i, i as u8);
            }
            let why = CloseReason(CloseReason::APPLICATION.0 + 7);
            assert!(a.close(net.now, ia, why));
            assert!(!a.close(net.now, ia, CloseReason::NORMAL));
            assert!(!a.is_connected(ia));
            let send = a.try_send_unit(net.now, ia, 99, 0, 1, Priority::Audio, b"x");
            assert_eq!(send, Err(SendError::Closed));
            net.until(&mut [&mut a, &mut b], SEC, |n| {
                n[0].has(Event::Closed(ia)) && n[1].has(Event::Closed(ib))
            });
            assert_eq!(b.media.len(), 10, "the queued media arrives first");
            assert_eq!(
                b.events[b.events.len() - 2..],
                [Event::ClosedByPeer(ib, why), Event::Closed(ib)]
            );
            assert_eq!(a.events, [Event::Connected(ia), Event::Closed(ia)]);
            assert!(a.stats(ia).is_none() && b.stats(ib).is_none());
            assert_eq!(
                (a.next_timeout(net.now), b.next_timeout(net.now)),
                (None, None)
            );
        });
    }
}

#[test]
fn a_close_without_an_answer_ends_in_bounded_time() {
    both(|mut net, mut a, mut b| {
        let (ia, _) = net.link(&mut a, &mut b, cfg());
        net.run(&mut [&mut a, &mut b], MS * 300);
        let before = a.stats(ia).unwrap().wire_sent;
        a.close(net.now, ia, CloseReason::GOING_AWAY);
        let from = net.now;
        let mut last = before;
        while a.next_event().is_none() {
            a.service(net.now).unwrap();
            last = a.stats(ia).map_or(last, |s| s.wire_sent);
            assert!(net.now < from + SEC * 3);
            net.now += a.next_timeout(net.now).unwrap_or(MS);
        }
        assert!(
            (3..=5).contains(&(last - before)),
            "{} copies",
            last - before
        );
    });
}

#[test]
fn the_reason_arrives_when_copies_of_the_close_are_lost() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let mut relay = Relay::new(None, Some(b.local_addr()));
    let id = a.connect(net.now, relay.for_a(), cfg());
    for _ in 0..60 {
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
    }
    let lost = Rc::new(Cell::new(0));
    let n = lost.clone();
    relay.filter = Box::new(move |to_b, _| {
        n.set(n.get() + i32::from(to_b));
        !to_b || n.get() > 3
    });
    a.close(net.now, id, CloseReason::NORMAL);
    for _ in 0..200 {
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
    }
    let ib = b.accepted_ids()[0];
    assert!(b.has(Event::ClosedByPeer(ib, CloseReason::NORMAL)));
    assert!(a.has(Event::Closed(id)) && b.has(Event::Closed(ib)));
}

#[test]
fn the_end_of_a_dial_needs_no_peer() {
    both(|net, mut a, b| {
        let to = b.local_addr();
        let id = a.connect(net.now, to, cfg());
        assert!(a.close(net.now, id, CloseReason::NORMAL));
        // No pass announced the event, so the loop does not wait.
        assert_eq!(a.next_timeout(net.now), Some(Duration::ZERO));
        a.collect(net.now);
        assert_eq!(a.events, [Event::Closed(id)]);
        assert_eq!(a.next_timeout(net.now), None);
    });
}

#[test]
fn a_close_from_a_new_address_ends_the_session() {
    for unordered in [false, true] {
        let mut net = Net::new();
        let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
        let c = SessionConfig {
            unordered_delivery: unordered,
            ..cfg()
        };
        b.set_listen_config(c.clone());
        let mut relay = Relay::new(None, Some(b.local_addr()));
        let id = a.connect(net.now, relay.for_a(), c);
        for _ in 0..80 {
            net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
        }
        let ib = b.accepted_ids()[0];
        // The caller gets a new port, and its Close is the first packet.
        let new = UdpSocket::bind("127.0.0.1:0").unwrap();
        new.set_nonblocking(true).unwrap();
        let queue = Rc::new(std::cell::RefCell::new(Vec::new()));
        let q = queue.clone();
        relay.filter = Box::new(move |to_b, d| {
            if to_b {
                q.borrow_mut().push(d.clone());
            }
            false
        });
        a.close(net.now, id, CloseReason::GOING_AWAY);
        let to = b.local_addr();
        let mut buf = [0; 2048];
        for _ in 0..40 {
            net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| {
                relay.pump(n);
                for d in queue.borrow_mut().drain(..) {
                    new.send_to(&d, to).unwrap();
                }
                while let Ok((n, _)) = new.recv_from(&mut buf) {
                    relay.send_to_a(&buf[..n]);
                }
                n.settle();
            });
        }
        assert!(b.has(Event::ClosedByPeer(ib, CloseReason::GOING_AWAY)));
        assert!(b.has(Event::Closed(ib)) && a.has(Event::Closed(id)));
    }
}

#[test]
fn a_peer_does_not_set_the_time_of_a_close() {
    // The caller asks for the largest budget and loses the last packet.
    let mut net = Net::new();
    let (mut a, mut b) = (Node::new(), Node::listener());
    let to = b.local_addr();
    let c = SessionConfig {
        latency_us: u32::MAX.into(),
        ..cfg()
    };
    let mut relay = Relay::new(None, Some(to));
    relay.filter = Box::new(|to_b, d| !to_b || d.len() != 24 + 120 + 16);
    let id = a.connect(net.now, relay.for_a(), c);
    for i in 0..10 {
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
        if i == 5 {
            a.send(net.now, id, 0, 1);
        }
    }
    let ib = b.accepted_ids()[0];
    assert_eq!(b.latency_us(ib), Some(u32::MAX.into()));
    a.close(net.now, id, CloseReason::NORMAL);
    let from = net.now;
    while !(a.has(Event::Closed(id)) && b.has(Event::Closed(ib))) {
        assert!(net.now < from + SEC * 23);
        net.step_with(&mut [&mut a, &mut b], MS * 100, &mut |n| relay.pump(n));
    }
    assert!(b.has(Event::ClosedByPeer(ib, CloseReason::NORMAL)));
}

#[test]
fn closed_sessions_of_callers_have_a_limit() {
    // The application of the listener reads no events.
    for in_room in [true, false] {
        let mut net = Net::new();
        let mut b = Node::listener();
        if in_room {
            b.set_room(Some(keys(1)), 4);
        } else {
            b.set_listen_limits(ListenLimits {
                max_half_open: Some(8),
                ..Default::default()
            });
        }
        let mut accepted = Vec::new();
        for _ in 0..30 {
            let mut a = if in_room {
                Node::in_room(1)
            } else {
                Node::new()
            };
            let to = b.local_addr();
            let id = a.connect(net.now, to, cfg());
            while !a.has(Event::Closed(id)) {
                assert!(net.now < net.start + SEC * 60);
                a.pass(net.now);
                net.settle();
                b.service(net.now).unwrap();
                net.settle();
                if a.is_connected(id) {
                    a.close(net.now, id, CloseReason::NORMAL);
                }
                net.now += MS * 5;
            }
            accepted.extend(b.pop_accepted());
        }
        let live = accepted.iter().filter(|&&i| b.stats(i).is_some()).count();
        assert_eq!((accepted.len(), live), (30, 8));
        b.collect(net.now);
        b.pass(net.now);
        assert_eq!(b.count(|e| matches!(e, Event::ClosedByPeer(..))), 30);
        assert_eq!(b.count(|e| matches!(e, Event::Closed(_))), 30);
    }
}

#[test]
fn the_engine_reports_the_lost_end_of_a_closed_stream() {
    for (unordered, tick) in [(true, 1), (true, 5), (true, 50), (false, 5)] {
        let mut net = Net::new();
        let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
        let c = SessionConfig {
            unordered_delivery: unordered,
            ..cfg()
        };
        b.set_listen_config(c.clone());
        let mut relay = Relay::new(None, Some(b.local_addr()));
        // The relay loses the last 5 of 100 packets and their repairs.
        relay.filter = Box::new(|to_b, d| {
            let is_media = to_b && d[0] >> 3 & 7 <= 1;
            !is_media || u32::from_be_bytes(d[8..12].try_into().unwrap()) < 95
        });
        let id = a.connect(net.now, relay.for_a(), c);
        for _ in 0..20 {
            net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
        }
        let ib = b.accepted_ids()[0];
        for i in 0..100 {
            a.send(net.now, id, i, 1);
            net.step_with(&mut [&mut a, &mut b], MS * 2, &mut |n| relay.pump(n));
        }
        a.close(net.now, id, CloseReason::NORMAL);
        let (mut lost, mut time) = (0, Duration::ZERO);
        while !b.has(Event::Closed(ib)) {
            assert!(time < SEC, "unordered {unordered}, tick {tick} ms");
            net.step_with(&mut [&mut a, &mut b], MS * tick, &mut |n| relay.pump(n));
            let gone = std::iter::from_fn(|| b.pop_given_up(ib));
            lost += gone.map(|r| r.count()).sum::<u32>();
            time += MS * tick;
        }
        assert_eq!(b.media.len(), 95);
        assert_eq!(lost, if unordered { 5 } else { 0 });
        assert!(time < MS * 200, "{time:?}");
    }
}

#[test]
fn repairs_continue_after_the_sleep_of_a_host() {
    for unordered in [false, true] {
        for (sleeper, sleep) in [(0, 3_000), (1, 3_000), (0, 200), (1, 200)] {
            let mut net = Net::new();
            let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
            let c = SessionConfig {
                unordered_delivery: unordered,
                ..cfg()
            };
            b.set_listen_config(c.clone());
            let mut relay = Relay::new(None, Some(b.local_addr()));
            // The first copy of each frame 50 n + 25 is lost.
            relay.filter = Box::new(|to_b, d| {
                let is_first = to_b && d[0] >> 3 & 7 == 0 && d[0] & 1 == 0;
                !is_first || u32::from_be_bytes(d[16..20].try_into().unwrap()) % 50 != 25
            });
            let id = a.connect(net.now, relay.for_a(), c);
            let mut behind = [Duration::ZERO; 2];
            let mut frame = 0;
            let mut woken_at = 0;
            for t in 0..8_000u32 {
                let is_asleep = (2_000..2_000 + sleep).contains(&t);
                if is_asleep {
                    behind[sleeper] += MS;
                    woken_at = frame;
                }
                let clock = [net.now - behind[0], net.now - behind[1]];
                if !(is_asleep && sleeper == 0) {
                    if t > 100 && t % 4 == 0 && t < 7_800 {
                        a.send(clock[0], id, frame, 1);
                        frame += 1;
                    }
                    a.pass(clock[0]);
                }
                if !(is_asleep && sleeper == 1) {
                    b.pass(clock[1]);
                }
                net.settle();
                relay.pump(&net);
                net.now += MS;
            }
            let from = woken_at + 250;
            let got = b.media.iter().filter(|m| m.1 >= from).count();
            assert_eq!(
                got as u32,
                frame - from,
                "unordered {unordered}, node {sleeper} slept {sleep} ms"
            );
        }
    }
}

#[test]
fn an_application_that_reads_no_events_keeps_a_closed_session() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::new(), Node::listener());
    let (ia, ib) = net.link(&mut a, &mut b, cfg());
    a.send(net.now, ia, 0, 9);
    a.close(net.now, ia, CloseReason::TIMEOUT);
    for _ in 0..2_000 {
        a.service(net.now).unwrap();
        b.service(net.now).unwrap();
        net.settle();
        net.now += MS * 5;
    }
    let info = b.closed(ib).unwrap();
    assert_eq!(
        (info.origin, info.reason),
        (CloseOrigin::Peer, CloseReason::TIMEOUT)
    );
    assert!(b.stats(ib).is_some());
    b.collect(net.now);
    assert_eq!(b.media, [(ib, 0, 9)]);
    b.pass(net.now);
    assert!(b.has(Event::Closed(ib)) && b.stats(ib).is_none());
}

#[test]
fn remove_session_gives_no_event() {
    let net = Net::new();
    let (mut a, mut b) = (Node::new(), Node::listener());
    let to = b.local_addr();
    a.connect(net.now, to, cfg());
    a.service(net.now).unwrap();
    net.settle();
    b.service(net.now).unwrap();
    let ib = b.pop_accepted().unwrap();
    assert!(b.remove_session(ib));
    b.collect(net.now);
    assert!(b.events.is_empty());
}

#[test]
fn unproved_callers_have_a_limit_without_a_room() {
    let mut net = Net::new();
    let mut b = Node::listener();
    b.set_listen_limits(ListenLimits {
        max_half_open: Some(3),
        half_open_timeout: Some(SEC),
        hellos_per_source: None,
    });
    let mut callers: Vec<Node> = (0..5).map(|_| Node::new()).collect();
    let mut ids = Vec::new();
    for c in &mut callers {
        ids.push(net.link(c, &mut b, cfg()));
    }
    let live = |b: &Node| ids.iter().filter(|i| b.stats(i.1).is_some()).count();
    assert_eq!(live(&b), 3);
    // Media proves the caller. The others end.
    callers[4].send(net.now, ids[4].0, 0, 1);
    net.run(&mut [&mut callers[4], &mut b], MS * 1_100);
    assert_eq!(live(&b), 1);
    assert!(b.has(Event::Connected(ids[4].1)));
}

#[test]
fn an_unordered_receiver_reports_lost_packets() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::in_room(1), Node::in_room(1));
    let c = |latency_us| SessionConfig {
        unordered_delivery: true,
        latency_us,
        ..cfg()
    };
    b.set_listen_config(c(5_000));
    let mut relay = Relay::new(None, Some(b.local_addr()));
    let id = a.connect(net.now, relay.for_a(), c(20_000));
    for _ in 0..60 {
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
    }
    let ib = b.accepted_ids()[0];
    let drop_all = Rc::new(Cell::new(false));
    let d = drop_all.clone();
    relay.filter = Box::new(move |_, _| !d.get());
    for i in 0..100u32 {
        // The link is down for 60 ms, which is longer than the budget.
        drop_all.set((40..52).contains(&i));
        a.send(net.now, id, i, i as u8);
        net.step_with(&mut [&mut a, &mut b], MS * 5, &mut |n| relay.pump(n));
    }
    let lost: u32 = std::iter::from_fn(|| b.pop_given_up(ib))
        .map(|r| r.count())
        .sum();
    assert!(lost >= 5, "{lost} packets");
    assert_eq!(b.media.len() as u32 + lost, 100);
}
