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

/// A direct `sendmmsg` flush during a pass makes no `io_uring_enter`, even
/// when a waiting datagram has set `SQ_TASKRUN` on the ring; and the next
/// turn still receives that waiting datagram without sleeping.
#[test]
fn direct_flush_skips_empty_enter_even_with_pending_arrival() {
    let Some(mut eng) = ring_engine(local(), 0) else {
        return;
    };
    let now = Instant::now();
    eng.turn(now, Some(now)).unwrap();
    let peer = std::net::UdpSocket::bind(local()).unwrap();
    peer.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let from = std::net::UdpSocket::bind(local()).unwrap();
    // Put a datagram in the engine's socket so the kernel marks SQ_TASKRUN.
    from.send_to(&[0x33; 40], eng.local_addr()).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while !eng.ring.as_ref().unwrap().ring.0.kernel_has_work() {
        assert!(Instant::now() < end, "watch never marked SQ_TASKRUN");
        std::thread::sleep(Duration::from_micros(50));
    }
    let to = peer.local_addr().unwrap();
    let tx = &mut eng.ring.as_mut().unwrap().tx;
    for n in 0..20u8 {
        stage(tx, n, to, 1_000_000);
    }
    let before = eng.io_stats();
    eng.ring_flush(10).unwrap();
    let after = eng.io_stats();
    assert_eq!(after.send_syscalls - before.send_syscalls, 1);
    assert_eq!(
        after.uring_enters, before.uring_enters,
        "direct flush must not make an empty io_uring_enter"
    );
    assert_eq!(received(&peer), (0..20).collect::<Vec<u8>>());
    // The waiting datagram still wakes the next turn immediately.
    let start = Instant::now();
    let turn = eng.turn(start, Some(start + Duration::from_secs(5))).unwrap();
    assert_eq!(turn.datagrams, 1);
    assert!(start.elapsed() < Duration::from_secs(2), "slept over waiting datagram");
}

/// Repeated undrained reads on a loopback engine lift the read cap to
/// `MAX_READ_PER_PASS` so sustained overload batches like epoll, and drop
/// back to the local cap once the socket drains.
#[test]
fn sustained_backlog_lifts_read_cap_and_resets_when_drained() {
    let Some(mut eng) = ring_engine(local(), 0) else {
        return;
    };
    assert_eq!(eng.read_most, READ_MOST_LOCAL);
    // Use a modest local cap so every test burst fits even in a 212 KiB buffer.
    eng.read_most = 64;
    let src = std::net::UdpSocket::bind(local()).unwrap();
    let mut stray = [0u8; 32];
    stray[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
    let dst = eng.local_addr();
    // Six consecutive undrained passes build rx_backlog to 6.
    for round in 1..=6u8 {
        for _ in 0..80 {
            src.send_to(&stray, dst).unwrap();
        }
        let before = eng.io_stats().recv_packets;
        eng.drain_rx(u64::from(round) * 1_000).unwrap();
        let read = eng.io_stats().recv_packets - before;
        assert_eq!(read, 64, "round {round} still capped at read_most");
        assert!(!eng.rx_batch.as_ref().unwrap().drained());
        assert_eq!(eng.rx_backlog, round);
    }
    // Seventh pass lifts to MAX_READ_PER_PASS and drains everything waiting.
    for _ in 0..100 {
        src.send_to(&stray, dst).unwrap();
    }
    let before = eng.io_stats().recv_packets;
    eng.drain_rx(7_000).unwrap();
    let read = eng.io_stats().recv_packets - before;
    assert!(read > 64, "expected lifted cap to read > 64, got {read}");
    assert_eq!(eng.rx_backlog, 0, "draining must restore normal local cap");
    assert!(!eng.rx_ready);
}

/// When `service()` on an `Engine::open` engine reads newly arrived media into
/// `ready` (as happens in echo/relay loops right before looping back to
/// `turn()`), the following `turn()` must return immediately with `ready: true`
/// instead of sleeping until its deadline.
#[test]
fn turn_does_not_sleep_over_media_read_by_service() {
    use wavey_rt_core::DeliveryMode;
    for io in [IoBackend::Epoll, IoBackend::Uring] {
        if io == IoBackend::Uring && uring::probe().is_err() {
            continue;
        }
        let cfg = EngineConfig {
            io,
            ..EngineConfig::default()
        };
        let mut rx = Engine::open(local(), &cfg).unwrap();
        let mut tx = Engine::open(local(), &cfg).unwrap();
        let scfg = SessionConfig {
            delivery_mode: DeliveryMode::Immediate,
            fec_mode: FecMode::Off,
            latency_us: 50_000,
            ..SessionConfig::default()
        };
        let rx_id = rx.add_session(
            tx.local_addr(),
            SessionConfig {
                peer_conn_id: 20,
                ..scfg.clone()
            },
            None,
        );
        let tx_id = tx.add_session(
            rx.local_addr(),
            SessionConfig {
                peer_conn_id: rx_id,
                ..scfg
            },
            None,
        );
        let now = Instant::now();
        rx.turn(now, Some(now)).unwrap();
        tx.send_unit(now, tx_id, 0, 0, 1, Priority::Ref, &[0xAB; 200])
            .unwrap();
        tx.service(now).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        // `service()` reads the incoming packet into `rx.ready`.
        rx.service(Instant::now()).unwrap();
        assert!(rx.holds_media(), "{io:?}: service() should have read media");
        // The following `turn()` must return immediately, not sleep 500 ms.
        let start = Instant::now();
        let turn = rx.turn(start, Some(start + Duration::from_millis(500))).unwrap();
        assert!(turn.ready, "{io:?}: {turn:?}");
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "{io:?}: slept {:?} over media read by service()",
            start.elapsed()
        );
        let mut got = 0;
        while rx.recv_any_with(Instant::now(), |id, _, _| {
            assert_eq!(id, rx_id);
            got += 1;
        }).is_some() {}
        assert_eq!(got, 1, "{io:?}");
        // Once drained, a subsequent turn sleeps normally.
        let start = Instant::now();
        let turn = rx.turn(start, Some(start + Duration::from_millis(10))).unwrap();
        assert!(turn.timed_out && !turn.ready, "{io:?}: {turn:?}");
        assert!(start.elapsed() >= Duration::from_millis(10));
    }
}
