//! The Close packet, in simulated time. RTT is 10 ms.
#[path = "support/link.rs"]
mod link;

use link::{Net, MS, SEC};
use std::cell::Cell;
use std::rc::Rc;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, PacketType};
use wavey_rt_core::{
    CloseOrigin, CloseReason, Priority, SendError, Session, SessionConfig, SessionCrypto,
};

fn audio() -> SessionConfig {
    SessionConfig::mesh_audio(40 * MS)
}

fn net(encrypted: bool) -> Net {
    let (mut tx, mut rx) = (audio(), audio());
    if encrypted {
        tx.crypto = Some(SessionCrypto::from_keys([1; 32], [2; 32]));
        rx.crypto = Some(SessionCrypto::from_keys([2; 32], [1; 32]));
    }
    Net::new(tx, rx)
}

fn is_close(head: &CommonHeader) -> bool {
    head.pkt_type == PacketType::Close
}

#[test]
fn both_ends_report_the_reason() {
    for encrypted in [false, true] {
        for from_tx in [false, true] {
            let mut n = net(encrypted);
            n.run(SEC);
            let reason = CloseReason(CloseReason::APPLICATION.0 + 7);
            let at = n.now;
            let (a, b) = if from_tx {
                (&mut n.tx.s, &n.rx.s)
            } else {
                (&mut n.rx.s, &n.tx.s)
            };
            assert_eq!((a.closed(), b.closed()), (None, None));
            assert!(a.close(at, reason));
            assert!(!a.close(at, CloseReason::NORMAL), "the first reason stays");
            n.silence(300 * MS);
            let (a, b) = if from_tx {
                (&n.tx.s, &n.rx.s)
            } else {
                (&n.rx.s, &n.tx.s)
            };
            let (a, b) = (a.closed().unwrap(), b.closed().unwrap());
            assert_eq!((a.origin, a.reason), (CloseOrigin::Local, reason));
            assert_eq!((b.origin, b.reason), (CloseOrigin::Peer, reason));
            assert_eq!(a.at_us, at);
            assert_eq!(b.at_us, at + 5 * MS);
            assert!(n.tx.s.is_close_complete(n.now) && n.rx.s.is_close_complete(n.now));
            assert_eq!(n.tx.s.next_timeout_us(n.now), None);
            assert_eq!(n.rx.s.next_timeout_us(n.now), None);
        }
    }
}

#[test]
fn sends_after_a_close_return_an_error() {
    let mut n = net(true);
    n.run(100 * MS);
    let at = n.now;
    assert!(n.rx.s.close(at, CloseReason::NORMAL));
    n.silence(50 * MS);
    for s in [&mut n.tx.s, &mut n.rx.s] {
        assert_eq!(
            s.try_send_unit(at, 0, 0, 1, Priority::Audio, &[1; 8]),
            Err(SendError::Closed)
        );
        assert_eq!(s.send_unit(at, 0, 0, 1, Priority::Audio, &[1; 8]), None);
        assert_eq!(s.send_frame(at, 0, Priority::Audio, &[1; 8]), None);
    }
}

#[test]
fn queued_media_leaves_before_the_close() {
    // The pacer needs 80 ms for this frame. The close waits for it.
    let cfg = SessionConfig {
        max_bw_bps: 1_250_000,
        latency_us: 200 * MS,
        ..audio()
    };
    let mut n = Net::new(cfg.clone(), cfg);
    let at = n.now;
    let sent = n.tx.s.send_frame(at, 0, Priority::Audio, &vec![9; 100_000]);
    n.sent.push(at);
    assert!(n.tx.s.close(at, CloseReason::GOING_AWAY));
    n.silence(SEC);
    assert_eq!(n.got.len(), sent.unwrap());
    let closed = n.rx.s.closed().unwrap();
    assert_eq!(closed.reason, CloseReason::GOING_AWAY);
    assert!(closed.at_us >= at + 80 * MS);
}

#[test]
fn the_last_packets_are_repaired_after_a_close() {
    let mut n = net(true);
    n.run(SEC);
    let last = n.sent.len() as u32;
    let lost = Rc::new(Cell::new(0));
    let count = lost.clone();
    n.drop = Box::new(move |p| {
        let hit =
            p.is_original() && u32::from_be_bytes(p.bytes[16..20].try_into().unwrap()) >= last + 2;
        count.set(count.get() + u32::from(hit));
        hit
    });
    n.run(20 * MS);
    let at = n.now;
    assert!(n.tx.s.close(at, CloseReason::NORMAL));
    n.silence(300 * MS);
    assert!(lost.get() >= 2);
    assert_eq!(n.missing(0), Vec::<u32>::new());
    assert!(n.rx.s.closed().is_some());
}

#[test]
fn a_close_shows_which_last_packets_are_lost() {
    // The end of the stream is lost, with every repair for it. 6,000 packets
    // are more than half of the receive window.
    for lost in [5, 6_000] {
        let mut n = Net::new(audio(), audio().with_unordered_delivery(true));
        n.period = MS;
        n.run(SEC);
        let last = n.sent.len() as u32;
        n.drop = Box::new(move |p| {
            p.head.pkt_type == PacketType::CodedRepair
                || p.head.pkt_type == PacketType::SourceData
                    && u32::from_be_bytes(p.bytes[16..20].try_into().unwrap()) >= last
        });
        n.run(lost * MS);
        let at = n.now;
        n.tx.s.close(at, CloseReason::NORMAL);
        n.silence(300 * MS);
        assert_eq!(n.sent.len() as u64, u64::from(last) + lost);
        let mut given_up = Vec::new();
        while let Some(r) = n.rx.s.pop_given_up() {
            given_up.extend((0..r.count()).map(|i| r.first + i));
        }
        assert_eq!(given_up, n.missing(0));
        assert_eq!(n.rx.s.stats().pkts_dropped, lost);
        assert!(n.rx.s.is_close_complete(n.now));
    }
}

#[test]
fn a_lost_close_is_sent_again() {
    let mut n = net(true);
    n.run(SEC);
    let seen = Rc::new(Cell::new(0));
    let count = seen.clone();
    n.drop = Box::new(move |p| {
        if is_close(&p.head) && p.to_rx {
            count.set(count.get() + 1);
            return count.get() <= 2;
        }
        false
    });
    let at = n.now;
    n.tx.s.close(at, CloseReason::NORMAL);
    n.silence(SEC);
    assert!(n.rx.s.closed().is_some());
    // The reply stops the copies.
    assert_eq!(seen.get(), 3);
    assert!(n.tx.s.is_close_complete(n.now));
}

#[test]
fn a_peer_that_ignores_close_still_works() {
    // Revision 51cda64 and the Blood port accept a Close packet and do nothing.
    let mut n = net(true);
    n.run(SEC);
    let closes = Rc::new(Cell::new(0));
    let count = closes.clone();
    n.drop = Box::new(move |p| {
        let hit = is_close(&p.head);
        count.set(count.get() + u32::from(hit));
        hit
    });
    let at = n.now;
    n.rx.s.close(at, CloseReason::NORMAL);
    // The peer continues to send. The closed end still delivers and answers.
    n.run(3 * SEC);
    n.silence(200 * MS);
    assert_eq!(n.missing(0), Vec::<u32>::new());
    assert!(n.tx.s.closed().is_none());
    assert_eq!(closes.get(), 5, "copies are bounded");
    assert!(n.rx.s.is_close_complete(n.now));
    assert!(!n.rx.s.is_close_complete(at));
}

#[test]
fn both_ends_can_close_at_the_same_time() {
    let mut n = net(true);
    n.run(SEC);
    let at = n.now;
    n.tx.s.close(at, CloseReason::NORMAL);
    n.rx.s.close(at, CloseReason::GOING_AWAY);
    n.silence(200 * MS);
    for (s, reason) in [
        (&n.tx.s, CloseReason::NORMAL),
        (&n.rx.s, CloseReason::GOING_AWAY),
    ] {
        let c = s.closed().unwrap();
        assert_eq!((c.origin, c.reason), (CloseOrigin::Local, reason));
        assert!(s.is_close_complete(n.now));
        assert_eq!(s.next_timeout_us(n.now), None);
    }
}

#[test]
fn a_close_by_the_peer_does_not_cut_off_queued_media() {
    // Both ends close. The pacer still holds media of the first end.
    let cfg = SessionConfig {
        max_bw_bps: 1_250_000,
        latency_us: 200 * MS,
        ..audio()
    };
    let mut n = Net::new(cfg.clone(), cfg);
    let at = n.now;
    let sent = n.tx.s.send_frame(at, 0, Priority::Audio, &vec![9; 100_000]);
    n.sent.push(at);
    n.tx.s.close(at, CloseReason::NORMAL);
    n.rx.s.close(at, CloseReason::NORMAL);
    n.silence(20 * MS);
    assert!(!n.tx.s.is_close_complete(n.now));
    n.silence(SEC);
    assert_eq!(n.got.len(), sent.unwrap());
    assert!(n.tx.s.is_close_complete(n.now) && n.rx.s.is_close_complete(n.now));
}

#[test]
fn a_session_can_close_before_media() {
    let mut n = net(true);
    n.tx.s.close(SEC, CloseReason::UNAUTHORIZED);
    n.silence(200 * MS);
    assert_eq!(n.rx.s.closed().unwrap().reason, CloseReason::UNAUTHORIZED);
    assert!(n.tx.s.is_close_complete(n.now) && n.rx.s.is_close_complete(n.now));
}

/// Takes the first Close packet that `s` sends.
fn close_packet(s: &mut Session, reason: CloseReason) -> Vec<u8> {
    assert!(s.close(SEC, reason));
    let mut buf = [0; MAX_DATAGRAM_LEN];
    while let Some((_, n)) = s.poll_transmit(SEC, &mut buf) {
        if is_close(&CommonHeader::decode(&buf[..n]).unwrap()) {
            return buf[..n].to_vec();
        }
    }
    panic!("no Close packet");
}

fn session(l: u32, p: u32, keys: Option<(u8, u8)>) -> Session {
    Session::new(SessionConfig {
        local_conn_id: l,
        peer_conn_id: p,
        crypto: keys.map(|(a, b)| SessionCrypto::from_keys([a; 32], [b; 32])),
        ..audio()
    })
}

#[test]
fn an_encrypted_session_ignores_a_forged_close() {
    let mut rx = session(2, 1, Some((2, 1)));
    let good = close_packet(&mut session(1, 2, Some((1, 2))), CloseReason(300));
    let clear = close_packet(&mut session(1, 2, None), CloseReason(300));
    let other_key = close_packet(&mut session(1, 2, Some((9, 2))), CloseReason(300));
    let mut forged = vec![clear, other_key, good[..good.len() - 1].to_vec()];
    // Any changed byte fails, header included.
    for i in 0..good.len() {
        let mut p = good.clone();
        p[i] ^= 1;
        forged.push(p);
    }
    for (i, mut p) in forged.into_iter().enumerate() {
        rx.on_datagram(SEC, &mut p);
        assert_eq!(rx.closed(), None, "forged packet {i}");
        assert_eq!(rx.last_authenticated_rx_us(), None);
    }
    assert!(rx.on_datagram(SEC, &mut good.clone()));
    assert_eq!(rx.closed().unwrap().reason, CloseReason(300));
}

#[test]
fn the_wire_format_is_fixed() {
    // The reason, two reserved bytes, and the sequence number after the last
    // source packet.
    let mut tx = session(1, 0x0102_0304, None);
    tx.send_frame(SEC, 0, Priority::Audio, &[1; 8]).unwrap();
    let p = close_packet(&mut tx, CloseReason(0x0203));
    assert_eq!(p.len(), 24);
    assert_eq!(p[..8], [0x68, 0, 0, 8, 1, 2, 3, 4]);
    assert_eq!(p[16..], [2, 3, 0, 0, 0, 0, 0, 1]);
    let mut rx = session(0x0102_0304, 1, None);
    assert!(!rx.on_datagram(SEC, &mut p[..23].to_vec()), "short packet");
    let mut empty = p[..16].to_vec();
    empty[3] = 0;
    assert!(!rx.on_datagram(SEC, &mut empty), "no reason");
    assert_eq!(rx.closed(), None);
    // A later revision can append fields.
    let mut longer = p.clone();
    longer[3] = 12;
    longer.extend([1, 2, 3, 4]);
    assert!(rx.on_datagram(SEC, &mut longer));
    assert_eq!(rx.closed().unwrap().reason, CloseReason(0x0203));
}

#[test]
fn a_stray_reply_does_not_close_a_session() {
    let mut a = session(1, 2, Some((1, 2)));
    let mut b = session(2, 1, Some((2, 1)));
    let mut close = close_packet(&mut a, CloseReason::NORMAL);
    assert!(b.on_datagram(SEC, &mut close));
    let mut buf = [0; MAX_DATAGRAM_LEN];
    let (_, n) = b.poll_transmit(SEC, &mut buf).unwrap();
    let mut reply = buf[..n].to_vec();
    assert_eq!(CommonHeader::decode(&reply).unwrap().flags, 1);
    let mut fresh = session(1, 2, Some((1, 2)));
    fresh.on_datagram(SEC, &mut reply);
    assert_eq!(fresh.closed(), None);
}

/// Collects each report with its time.
fn unordered_net(latency: u64) -> (Net, Rc<Cell<u64>>) {
    let cfg = SessionConfig::mesh_audio(latency);
    let mut n = Net::new(cfg.clone(), cfg.with_unordered_delivery(true));
    let count = Rc::new(Cell::new(0));
    let sink = count.clone();
    n.after_rx = Box::new(move |s, _| {
        while let Some(r) = s.pop_given_up() {
            sink.set(sink.get() + u64::from(r.count()));
        }
    });
    (n, count)
}

#[test]
fn the_last_packets_have_the_full_latency_after_the_close() {
    // One host sleeps, or nothing is sent for a time. The last packets are
    // lost, and the Close is the first packet that shows them.
    for (tx, rx, pause) in [
        (false, false, 0),
        (false, false, 5 * SEC),
        (true, false, 5 * SEC),
        (true, false, 80 * MS),
        (false, true, 5 * SEC),
        (false, true, 60 * SEC),
    ] {
        let (mut n, gone) = unordered_net(100 * MS);
        n.run(3 * SEC);
        n.silence(200 * MS);
        n.sleep(tx, rx);
        n.silence(pause);
        n.wake();
        let first = n.sent.len() as u32;
        n.drop = Box::new(move |p| {
            p.is_original() && u32::from_be_bytes(p.bytes[16..20].try_into().unwrap()) >= first
        });
        n.run(12 * MS);
        let t = n.tx.local(n.now);
        n.tx.s.close(t, CloseReason::NORMAL);
        n.silence(500 * MS);
        assert_eq!(n.sent.len() as u32, first + 3);
        assert_eq!((n.missing(0), gone.get()), (Vec::new(), 0), "pause {pause}");
        let t = n.rx.local(n.now);
        assert!(n.rx.s.is_close_complete(t));
    }
}

#[test]
fn a_stream_of_lost_packets_is_repaired_or_reported() {
    // No packet of the stream arrives before the Close.
    for repair in [false, true] {
        let (mut n, gone) = unordered_net(100 * MS);
        n.drop = Box::new(move |p| {
            p.to_rx
                && !is_close(&p.head)
                && (p.is_original() || !repair)
                && p.head.pkt_type != PacketType::Feedback
        });
        n.run(12 * MS);
        let at = n.now;
        n.tx.s.close(at, CloseReason::NORMAL);
        n.silence(500 * MS);
        let want = if repair { (3, 0) } else { (0, 3) };
        assert_eq!((n.got.len(), gone.get()), want);
        assert!(n.rx.s.is_close_complete(n.now));
    }
}

#[test]
fn a_close_is_complete_after_the_last_report() {
    // The last packets and all their repairs are lost.
    let cfg = SessionConfig::mesh_audio(100 * MS);
    let mut n = Net::new(cfg.clone(), cfg.with_unordered_delivery(true));
    n.run(SEC);
    let first = n.sent.len() as u32;
    n.drop = Box::new(move |p| {
        p.head.pkt_type == PacketType::CodedRepair
            || p.head.pkt_type == PacketType::SourceData
                && u32::from_be_bytes(p.bytes[16..20].try_into().unwrap()) >= first
    });
    n.run(20 * MS);
    let at = n.now;
    n.tx.s.close(at, CloseReason::NORMAL);
    n.silence(105 * MS);
    let end = at + 105 * MS;
    assert!(!n.rx.s.is_close_complete(end - 1));
    n.rx.s.on_timer(end);
    // The report waits for the application, but for 1 s at most.
    assert!(!n.rx.s.is_close_complete(end));
    assert!(n.rx.s.next_timeout_us(end).unwrap() <= end + SEC);
    assert!(n.rx.s.is_close_complete(end + SEC));
    assert_eq!(n.rx.s.pop_given_up().map(|r| r.count()), Some(5));
    assert!(n.rx.s.is_close_complete(end));
}

#[test]
fn a_closed_session_ends_with_any_latency() {
    // The handshake takes the larger latency of both ends.
    for latency in [60 * SEC, u64::from(u32::MAX), u64::MAX / 4] {
        for by_peer in [false, true] {
            let mut a = session(1, 2, None);
            a.set_latency_us(latency);
            for i in 0..3 {
                a.send_unit(SEC, i, 0, 1, Priority::Audio, &[1; 8]).unwrap();
            }
            if by_peer {
                let mut b = session(2, 1, None);
                b.send_unit(SEC, 0, 0, 1, Priority::Audio, &[1; 8]).unwrap();
                let mut p = close_packet(&mut b, CloseReason::NORMAL);
                assert!(a.on_datagram(SEC, &mut p));
            } else {
                a.close(SEC, CloseReason::NORMAL);
            }
            let mut t = SEC;
            let mut buf = [0; MAX_DATAGRAM_LEN];
            while !a.is_close_complete(t) {
                a.on_timer(t);
                while a.poll_transmit(t, &mut buf).is_some() {}
                t = a.next_timeout_us(t).unwrap_or(t).max(t + 1);
                assert!(t < 30 * SEC, "latency {latency}, by the peer {by_peer}");
            }
        }
    }
}

#[test]
fn only_the_newest_packet_of_a_type_can_show_an_address() {
    // Without pacing, all packets leave at one time.
    let mut a = Session::new(SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        max_bw_bps: 0,
        crypto: Some(SessionCrypto::from_keys([1; 32], [2; 32])),
        ..audio()
    });
    let mut b = session(2, 1, Some((2, 1)));
    let mut buf = [0; MAX_DATAGRAM_LEN];
    let mut all = Vec::new();
    for i in 0..4u32 {
        a.send_unit(SEC, i, 0, 1, Priority::Audio, &[1; 8]).unwrap();
        a.queue_keepalive(SEC);
        while let Some((_, n)) = a.poll_transmit(SEC, &mut buf) {
            all.push(buf[..n].to_vec());
        }
    }
    all.push(close_packet(&mut a, CloseReason::NORMAL));
    assert_eq!(all.len(), 9);
    // The second media packet comes late.
    let late = all.remove(2);
    for p in &all {
        assert!(b.on_datagram(SEC, &mut p.clone()));
        assert!(b.is_newest_rx());
    }
    for p in all.iter().chain([&late]) {
        b.on_datagram(SEC, &mut p.clone());
        assert!(!b.is_newest_rx(), "a copy or an old packet");
    }
    let mut c = session(2, 1, Some((2, 1)));
    let mut bad = all[0].clone();
    *bad.last_mut().unwrap() ^= 1;
    assert!(!c.on_datagram(SEC, &mut bad));
    assert!(!c.is_newest_rx());
}
