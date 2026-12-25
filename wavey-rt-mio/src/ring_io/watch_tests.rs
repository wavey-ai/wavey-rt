//! What a watched socket and the calls past the ring must keep, where only
//! the inside of the engine shows it: the wait after a watch that has fired
//! already, the order of the two ways out, and the read limit.

use super::*;

fn local() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

fn ring_engine(at: SocketAddr, feedback_wait_us: u32) -> Option<Engine> {
    if let Err(e) = uring::probe() {
        eprintln!("SKIP: {e}");
        return None;
    }
    let cfg = EngineConfig {
        io: IoBackend::Uring,
        feedback_wait_us,
        ..EngineConfig::default()
    };
    Some(Engine::open(at, &cfg).unwrap())
}

/// A submit in the middle of a pass may take the watch's report. The watch
/// does not report the same datagrams again, so the wait at the end of that
/// turn must not be one that only they would end.
#[test]
fn a_watch_that_fired_in_a_submit_ends_the_next_wait() {
    let Some(mut eng) = ring_engine(local(), 0) else {
        return;
    };
    let now = Instant::now();
    eng.turn(now, Some(now)).unwrap();
    let from = std::net::UdpSocket::bind(local()).unwrap();
    for _ in 0..3 {
        from.send_to(&[0x55; 40], eng.local_addr()).unwrap();
        // As a submit of the pass does it: enter, harvest, no read.
        let end = Instant::now() + Duration::from_secs(10);
        while !eng.rx_ready {
            assert!(Instant::now() < end, "the watch did not fire");
            eng.ring_enter(0, Some(Duration::ZERO)).unwrap();
            assert_eq!(eng.ring_harvest(0, &mut None), 0);
        }
        let now = Instant::now();
        let turn = eng.turn(now, Some(now + Duration::from_secs(5))).unwrap();
        assert_eq!(turn.datagrams, 1);
        assert!(now.elapsed() < Duration::from_secs(2), "slept on it");
        assert!(!eng.rx_ready);
    }
}

/// Only an engine that hears nothing but its own machine reads a burst in
/// parts.
#[test]
fn the_read_limit_follows_the_address() {
    for (at, most) in [
        ("127.0.0.1:0", READ_MOST_LOCAL),
        ("0.0.0.0:0", MAX_READ_PER_PASS),
    ] {
        let Some(mut eng) = ring_engine(at.parse().unwrap(), 0) else {
            return;
        };
        assert_eq!(eng.read_most, most, "{at}");
        let now = Instant::now();
        eng.turn(now, Some(now)).unwrap();
        assert_eq!(eng.read_most, most, "{at}");
    }
    assert_eq!(read_most("[::1]:5000".parse().unwrap()), READ_MOST_LOCAL);
    assert_eq!(read_most("192.0.2.1:5000".parse().unwrap()), MAX_READ_PER_PASS);
}

/// After a wait that datagrams could not end a turn reads all there is; the
/// turns after it go back to the engine's own limit.
#[test]
fn the_read_limit_is_back_after_a_closed_wait() {
    let Some(mut eng) = ring_engine(local(), 2_000) else {
        return;
    };
    if !eng.can_be_quiet() {
        return eprintln!("SKIP: no DEFER_TASKRUN");
    }
    let from = std::net::UdpSocket::bind(local()).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while eng.quiet.waits < 3 {
        assert!(Instant::now() < end, "{:?}", eng.io_stats());
        for _ in 0..16 {
            from.send_to(&[0x55; 40], eng.local_addr()).unwrap();
        }
        eng.turn(Instant::now(), Some(end)).unwrap();
        assert_eq!(eng.read_most, READ_MOST_LOCAL);
    }
}

/// Stages a datagram that starts with `n` and expires at `expires`.
fn stage(tx: &mut RingTx, n: u8, to: SocketAddr, expires: u64) {
    let slot = tx.slot();
    slot[..100].fill(n);
    tx.commit(100, to, n as usize, 7, expires, 10);
}

/// A sender whose messages may go past the ring, its ring, and a receiver.
fn direct_sender() -> Option<(RingTx, Ring, SockId, std::net::UdpSocket, std::net::UdpSocket)> {
    if let Err(e) = uring::probe() {
        eprintln!("SKIP: {e}");
        return None;
    }
    let sock = std::net::UdpSocket::bind(local()).unwrap();
    let sink = std::net::UdpSocket::bind(local()).unwrap();
    sink.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let mut ring = Ring::new(&uring::Config::default()).unwrap();
    let id = ring.register_socket(&sock, 0).unwrap();
    let mut tx = RingTx::new(sock.as_raw_fd(), false, 0);
    tx.may_go_direct = true;
    Some((tx, ring, id, sock, sink))
}

/// The first byte of everything `sink` received, in order.
fn received(sink: &std::net::UdpSocket) -> Vec<u8> {
    let mut buf = [0u8; 2048];
    std::iter::from_fn(|| sink.recv(&mut buf).ok().map(|_| buf[0])).collect()
}

/// Sends that the ring has not submitted yet leave before what is staged
/// after them, however many that is.
#[test]
fn a_direct_call_does_not_overtake_what_the_ring_still_holds() {
    let Some((mut tx, mut ring, id, _sock, sink)) = direct_sender() else {
        return;
    };
    let to = sink.local_addr().unwrap();
    for n in 0..3 {
        stage(&mut tx, n, to, 1_000_000);
    }
    tx.push(&mut ring, id, 10, 3).unwrap();
    assert_eq!(ring.pending_sqes(), 3, "queued, not submitted");
    for n in 3..20 {
        stage(&mut tx, n, to, 1_000_000);
    }
    tx.push(&mut ring, id, 10, usize::MAX).unwrap();
    assert_eq!(tx.direct_calls(), 0);
    ring.submit().unwrap();
    assert!(!tx.settle(10, |_, _, _, _| {}));
    assert_eq!(received(&sink), (0..20).collect::<Vec<u8>>());
    // With nothing left in the ring, as many go past it.
    for n in 20..40 {
        stage(&mut tx, n, to, 1_000_000);
    }
    tx.push(&mut ring, id, 10, usize::MAX).unwrap();
    assert_eq!(tx.direct_calls(), 1);
    assert!(!tx.settle(10, |_, _, _, _| {}));
    assert_eq!(received(&sink), (20..40).collect::<Vec<u8>>());
}

/// A datagram past its latency budget is dropped, not sent, wherever it
/// stands among those of a direct call.
#[test]
fn a_direct_call_leaves_out_what_has_expired() {
    for late in [0u8, 9, 19] {
        let Some((mut tx, mut ring, id, _sock, sink)) = direct_sender() else {
            return;
        };
        let to = sink.local_addr().unwrap();
        for n in 0..20 {
            stage(&mut tx, n, to, if n == late { 15 } else { 1_000_000 });
        }
        tx.push(&mut ring, id, 15, usize::MAX).unwrap();
        ring.submit().unwrap();
        let mut dropped = Vec::new();
        let blocked = tx.settle(15, |owner, _, sent, lost| {
            assert_eq!(sent + lost, 1);
            if lost != 0 {
                dropped.push(owner as u8);
            }
        });
        assert!(!blocked);
        assert_eq!(dropped, [late]);
        let want: Vec<u8> = (0..20).filter(|&n| n != late).collect();
        assert_eq!(received(&sink), want, "late: {late}");
    }
}
