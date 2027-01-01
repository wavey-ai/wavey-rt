//! Tests that need the internals of an engine.
use super::*;
use mio::Poll;

fn keys() -> RoomKeys {
    RoomKeys {
        psk: [1; 32],
        hello: [2; 32],
    }
}

fn engine(room: bool) -> (Poll, Engine) {
    let poll = Poll::new().unwrap();
    let mut e = Engine::bind(
        poll.registry(),
        Token(0),
        "127.0.0.1:0".parse().unwrap(),
        false,
    )
    .unwrap();
    e.set_listen_config(RoomKeys::session_config(5_000));
    if room {
        e.set_room(Some(keys()), 16);
    }
    (poll, e)
}

fn events(e: &mut Engine) -> Vec<Event> {
    std::iter::from_fn(|| e.next_event()).collect()
}

/// Serves both engines until `done`, for five seconds at most.
fn until(a: &mut Engine, b: &mut Engine, mut done: impl FnMut(&mut Engine) -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !done(a) {
        assert!(Instant::now() < end, "no result");
        a.service(Instant::now()).unwrap();
        b.service(Instant::now()).unwrap();
        std::thread::sleep(Duration::from_micros(200));
    }
}

#[test]
fn a_caller_with_another_version_gets_a_reason() {
    let ((_pa, mut a), (_pb, mut b)) = (engine(true), engine(true));
    a.room.as_mut().unwrap().version = 2;
    let to = b.local_addr();
    let id = a.connect(Instant::now(), to, RoomKeys::session_config(40_000));
    let mut got = Vec::new();
    until(&mut a, &mut b, |a| {
        got.extend(events(a));
        !got.is_empty()
    });
    let why = Refusal::Version { low: 1, high: 1 };
    assert_eq!(got, [Event::Refused(id, why), Event::Closed(id)]);
    let refused = Event::HelloRefused(a.local_addr(), HelloError::Version(2));
    assert_eq!(events(&mut b), [refused]);
    assert_eq!(b.hellos.accepted, 0);

    // A listener that knows both versions accepts the caller.
    b.room.as_mut().unwrap().versions = (1, 2);
    let id = a.connect(Instant::now(), to, RoomKeys::session_config(40_000));
    until(&mut a, &mut b, |a| a.is_connected(id));
}

#[test]
fn a_hello_without_an_answer_comes_less_often() {
    let ((_pa, mut a), (_pb, mut b)) = (engine(true), engine(true));
    let start = Instant::now();
    let id = a.connect(start, b.local_addr(), RoomKeys::session_config(40_000));
    let idx = a.slot_of(id).unwrap();
    let first = a.slots[idx].last_hs_us;
    // The times of the hellos in milliseconds after the dial
    let hellos = |a: &mut Engine, ms: std::ops::Range<u64>| {
        let mut times = Vec::new();
        for at in ms {
            a.service(start + Duration::from_millis(at)).unwrap();
            let last = (a.slots[idx].last_hs_us - first) / 1_000;
            if times.last() != Some(&last) {
                times.push(last);
            }
        }
        times
    };
    let expected = [0, 50, 150, 350, 750, 1_550, 2_350];
    assert_eq!(hellos(&mut a, 0..2_500), expected);

    // The proof of the keys can be lost, so the copies after an answer start again with the first interval.
    b.service(start + Duration::from_millis(2_500)).unwrap();
    assert_eq!(hellos(&mut a, 2_500..2_660), [2_500, 2_550, 2_650]);
    assert_eq!(a.slots[idx].phase, Phase::Confirming);
}

#[test]
fn a_false_refusal_does_not_stop_a_dial() {
    let ((_pa, mut a), (_pb, b)) = (engine(true), engine(true));
    let from = b.local_addr();
    let id = a.connect(Instant::now(), from, RoomKeys::session_config(40_000));
    let idx = a.slot_of(id).unwrap();
    let client = a.slots[idx]
        .hybrid_kp
        .as_ref()
        .unwrap()
        .x25519_public_bytes();
    let make = |key: &[u8; 32], caller, client: &[u8; 32]| {
        room::reject(key, (1, 1), Refusal::Full, caller, client)
    };
    let good = make(&keys().hello, id, &client);
    let mut bad = vec![
        make(&[9; 32], id, &client),
        make(&keys().hello, id, &[0; 32]),
        make(&keys().hello, id ^ 1, &client),
    ];
    for at in 1..good.len() {
        let mut d = good;
        d[at] ^= 0x10;
        bad.push(d);
    }
    for mut d in bad {
        a.handle_incoming_dgram(1, from, &mut d);
        assert!(a.events.pop().is_none());
    }
    a.handle_incoming_dgram(1, from, &mut good.clone());
    assert_eq!(
        events(&mut a),
        [Event::Refused(id, Refusal::Full), Event::Closed(id)]
    );
}

/// Random and changed datagrams at the only entry point for network data.
#[test]
fn no_datagram_stops_an_engine() {
    let rounds = if cfg!(debug_assertions) {
        100_000
    } else {
        1_000_000
    };
    // Answers go to these sockets of the test.
    let sinks: Vec<_> = (0..4)
        .map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
        .collect();
    let from: Vec<SocketAddr> = sinks.iter().map(|s| s.local_addr().unwrap()).collect();
    let start = Instant::now();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rng = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for in_room in [true, false] {
        let ((_pa, mut a), (_pb, mut b)) = (engine(in_room), engine(in_room));
        let cfg = || RoomKeys::session_config(40_000);
        let live = a.connect(start, b.local_addr(), cfg());
        until(&mut a, &mut b, |a| a.is_connected(live));
        a.set_raw_capacity(16);
        a.set_send_errors_as_events(true);
        a.set_listen_limits(ListenLimits {
            max_half_open: Some(8),
            half_open_timeout: Some(Duration::from_secs(2)),
            hellos_per_source: None,
        });
        let mut dial = a.connect(start, from[0], cfg());
        let (plain, timed) = (77, 78);
        // A changed Close can end these sessions. They then start again.
        let add = |a: &mut Engine| {
            let mut new = 0;
            for id in [plain, timed] {
                if a.stats(id).is_none() {
                    let c = SessionConfig {
                        unordered_delivery: id == timed,
                        ..cfg()
                    };
                    a.add_session(from[1], c, Some(id));
                    new += 1;
                }
            }
            new
        };
        add(&mut a);
        let (mut added, mut media) = (0, 0);

        // Correct packets of each type, as a start for the changes.
        let mut good: Vec<Vec<u8>> = Vec::new();
        let hello = |kind, len: usize, id: u32| {
            let mut d = vec![7u8; len];
            let hdr = CommonHeader {
                pkt_type: PacketType::Handshake,
                flags: kind as u8,
                path_id: 0,
                payload_len: (len - COMMON_HDR_LEN) as u16,
                conn_id: id,
                seq: 0,
                timestamp_us: 5,
            };
            hdr.encode(&mut d);
            HandshakePayload {
                pubkey: [9; 32],
                cookie: std::array::from_fn(|i| u8::from(i == 0)),
                latency_us: 40_000,
                max_payload: 1_176,
                fec_enabled: true,
                encrypted: true,
                peer_conn_id: 0x3FFF_FFFF,
            }
            .encode(&mut d[COMMON_HDR_LEN..]);
            d
        };
        good.push(hello(HandshakeKind::ClientHello, 1_276, 0));
        good.push(hello(HandshakeKind::ServerHello, 1_180, dial));
        good.push(hello(HandshakeKind::ClientHello, 92, 0));
        good.push(room::reject(&keys().hello, (1, 1), Refusal::Full, dial, &[0; 32]).to_vec());
        for unit in 0..40u32 {
            let mut s = Session::new(SessionConfig {
                peer_conn_id: plain,
                fec_mode: FecMode::FixedPpm(500_000),
                ..cfg()
            });
            let now = u64::from(unit) * 5_000;
            for i in 0..=unit % 5 {
                let _ = s.send_unit(now, i, 0, 1, Priority::Audio, &[unit as u8; 90]);
            }
            s.queue_keepalive(now);
            s.close(now, CloseReason::NORMAL);
            let mut buf = [0; MAX_DATAGRAM_LEN];
            for t in 0..20 {
                while let Some((_, n)) = s.poll_transmit(now + t * 5_000, &mut buf) {
                    good.push(buf[..n].to_vec());
                }
            }
        }
        let types: BTreeSet<u8> = good.iter().map(|d| d[0] >> 3).collect();
        assert!(types.len() >= 5, "{types:?}");

        let mut now = a.now_us(Instant::now());
        for round in 0..rounds / 2 {
            now += rng(40) as u64;
            let mut d = if rng(8) == 0 {
                (0..rng(1_500)).map(|_| rng(256) as u8).collect()
            } else {
                good[if rng(3) == 0 { rng(4) } else { rng(good.len()) }].clone()
            };
            for _ in 0..rng(6) * rng(2) {
                if d.is_empty() {
                    break;
                }
                // Most fields are in the first bytes.
                let end = if rng(2) == 0 {
                    d.len().min(92)
                } else {
                    d.len()
                };
                let at = rng(end);
                match rng(4) {
                    0 => d[at] ^= 1 << rng(8),
                    1 => d[at] = [0, 0xFF, 0x7F, 0x80][rng(4)],
                    2 => d.truncate(at),
                    _ => d[at] = rng(256) as u8,
                }
            }
            if d.len() >= 8 && rng(3) == 0 {
                let ids = [live, dial, plain, timed, 0];
                d[4..8].copy_from_slice(&ids[rng(ids.len())].to_be_bytes());
            }
            // A sender with the key can also send each value. The new X25519
            // key passes the memory of the listener.
            if d.len() >= HELLO_LEN && d[0] >> 3 == 0x0B && rng(2) == 0 {
                d[16] = rng(256) as u8;
                d[17] = rng(256) as u8;
                let version = if rng(8) == 0 { rng(256) as u8 } else { 1 };
                room::sign(&keys().hello, version, &mut d);
                // Later rounds repeat this key.
                if in_room {
                    good[0][16..18].copy_from_slice(&d[16..18]);
                    room::sign(&keys().hello, 1, &mut good[0]);
                }
            }
            a.handle_incoming_dgram(now, from[rng(from.len())], &mut d);
            if round % 64 == 0 {
                let at = a.epoch + Duration::from_micros(now);
                let _ = a.service(at);
                while a.recv_any_with(at, |_, _, _| ()).is_some() {
                    media += 1;
                }
                added += add(&mut a);
                if a.stats(dial).is_none() {
                    dial = a.connect(at, from[0], cfg());
                    good[1][4..8].copy_from_slice(&dial.to_be_bytes());
                    good[3] =
                        room::reject(&keys().hello, (1, 1), Refusal::Full, dial, &[0; 32]).to_vec();
                }
                while a.next_event().is_some() {}
                while a.next_raw().is_some() {}
                assert!(a.raw.len() <= 16);
                let sessions = a.slots.iter().filter(|e| e.session.is_some()).count();
                assert!(sessions <= 16, "{sessions} sessions");
            }
        }
        let h = a.hellos;
        let some = rounds as u64 / 10_000;
        assert!(h.accepted > some && h.repeated > some / 4, "{h:?}");
        println!("room {in_room}: {h:?}, {added} static sessions, {media} media packets");
        assert!(added > 1 && media > some);
        assert_eq!(h.wrong_version > some, in_room, "{h:?}");
        // The correct peer still has its session.
        assert!(a.is_connected(live));
        let at = a.epoch + Duration::from_micros(now);
        a.send_frame(at, live, 0, Priority::Audio, b"after")
            .unwrap();
        a.service(at).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let mut got = None;
        while got.is_none() && Instant::now() < end {
            b.service(Instant::now()).unwrap();
            got = b.recv_any_with(Instant::now(), |_, _, d| d.to_vec());
        }
        assert_eq!(got.as_deref(), Some(&b"after"[..]));
    }
}

#[test]
fn an_overflow_of_events_releases_closed_sessions() {
    let ((_pa, mut a), (_pb, mut b)) = (engine(true), engine(true));
    let id = a.connect(
        Instant::now(),
        b.local_addr(),
        RoomKeys::session_config(5_000),
    );
    until(&mut a, &mut b, |a| a.is_connected(id));
    let ib = b.pop_accepted().unwrap();
    a.close(Instant::now(), id, CloseReason::NORMAL);
    until(&mut a, &mut b, |a| a.closed(id).is_none());
    assert_eq!(b.closed(ib).unwrap().origin, CloseOrigin::Peer);
    // The application reads nothing while sessions come and go.
    for other in 0..20_000 {
        b.push_event(Event::Closed(other));
    }
    until(&mut b, &mut a, |b| b.closed(ib).is_none());
    assert_eq!(events(&mut b).last(), Some(&Event::Closed(ib)));
    assert!(b.stats(ib).is_none());
}

#[test]
fn each_session_of_an_engine_has_its_own_connection_id() {
    let (_poll, mut e) = engine(false);
    let to = e.local_addr();
    let mut ids = std::collections::HashSet::new();
    // One slot has 1,024 generations.
    for i in 0..5_000 {
        let id = e.add_session(to, RoomKeys::session_config(5_000), None);
        assert!(ids.insert(id), "session {i} has an earlier connection ID");
        assert_eq!(e.slot_of(id), Some(i / 1_024));
        assert!(e.remove_session(id));
    }
}

/// Runs a session of a room for `run` with an idle limit of 3 s. The peer
/// sends a packet each 100 ms of its own clock. Each host sleeps at the times
/// in its list, and its clock stops then. The packet type changes from media to
/// keepalives after each `turn`. Returns true if the session ends.
fn ends(run: u64, turn: u64, asleep: [&[(u64, u64)]; 2]) -> bool {
    const LIMIT: u64 = 3_000_000;
    let clock = |t: u64, host: usize| {
        let slept = |&(at, time): &(u64, u64)| t.saturating_sub(at).min(time);
        t - asleep[host].iter().map(slept).sum::<u64>()
    };
    let sleeps = |t: u64, host: usize| {
        asleep[host]
            .iter()
            .any(|&(at, d)| (at..at + d).contains(&t))
    };
    // The send time wraps after 1 s.
    let sent = |t: u64| (clock(t, 1) as u32).wrapping_sub(1_000_000);
    let mut alive = Alive::start(0, sent(0));
    let mut next = 0;
    for t in (0..run).step_by(20_000) {
        let now = clock(t, 0);
        if !sleeps(t, 1) && clock(t, 1) >= next {
            next = clock(t, 1) + 100_000;
            if !sleeps(t, 0) {
                let kinds = [PacketType::SourceData, PacketType::Feedback];
                let kind = kinds[(clock(t, 1) / turn) as usize % 2];
                alive.on_rx(kind, now, sent(t));
            }
        }
        if !sleeps(t, 0) && now >= alive.until_us() + 2 * LIMIT {
            return true;
        }
    }
    false
}

#[test]
fn a_sleep_of_a_computer_keeps_the_peer_alive() {
    const S: u64 = 1_000_000;
    assert!(!ends(60 * S, S, [&[], &[]]));
    // The peer sleeps for less than the idle limit, many times.
    let often: Vec<_> = (1..60).map(|i| (i * 5 * S, 2_900_000)).collect();
    assert!(!ends(320 * S, S, [&[], &often]));
    // This computer sleeps for any time, also longer than the wrap.
    for time in [S, 10 * S, 3_600 * S, 2_000 * S, 4_400 * S] {
        let once = [(5 * S, time)];
        for turn in [S / 5, 7 * S, 10_000 * S] {
            let run = |peer| ends(time + 60 * S, turn, [&once, peer]);
            assert!(!run(&[]) && !run(&often) && !run(&once), "{time} {turn}");
        }
    }
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut rng = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for _ in 0..300 {
        let mut list = |awake: u64, asleep: u64| -> Vec<(u64, u64)> {
            let mut t = 0;
            (0..20)
                .map(|_| {
                    t += awake + rng(5 * S);
                    let time = rng(asleep);
                    t += time;
                    (t - time, time)
                })
                .collect()
        };
        let (here, there) = (list(S, 9 * S), list(2 * S, 3 * S));
        assert!(!ends(150 * S, S, [&here, &there]), "{here:?} {there:?}");
    }
}

#[test]
fn held_packets_keep_a_peer_alive_for_a_limited_time() {
    use PacketType::{CodedRepair, Feedback, SourceData};
    // The packets of 10 s arrive after the peer left. An outsider selects the
    // rate and the order of the types.
    for every in [20_000, 200_000, 1_000_000, 2_900_000] {
        for in_turn in [false, true] {
            let mut alive = Alive::start(0, 0);
            for i in 0..300u32 {
                let (kind, n) = if in_turn {
                    (i % 3, i / 3)
                } else {
                    (i / 100, i % 100)
                };
                let kind = [SourceData, Feedback, CodedRepair][kind as usize];
                alive.on_rx(kind, u64::from(i + 1) * every, (n + 1) * 100_000);
            }
            let end = alive.until_us();
            assert!(end <= 4 * 10_000_000, "{every} {in_turn}: {end}");
        }
    }
}

/// A socket that is full wakes the poller when it accepts packets again.
#[test]
fn the_poller_reports_only_the_readiness_that_the_engine_needs() {
    const READ: Interest = Interest::READABLE;
    const WRITE: Interest = Interest::WRITABLE;
    let (_poll, mut e) = engine(false);
    let interval = Some(Duration::from_millis(2));
    assert_eq!(e.interest, Some(READ));
    for (interval, blocked, interest) in [
        (interval, false, None),
        (interval, true, Some(WRITE)),
        (None, true, Some(READ | WRITE)),
        (interval, true, Some(WRITE)),
        (interval, false, None),
        (None, false, Some(READ)),
        (None, true, Some(READ | WRITE)),
        (None, false, Some(READ)),
    ] {
        e.set_read_interval(interval).unwrap();
        e.watch(blocked).unwrap();
        e.blocked = blocked;
        assert_eq!(e.interest, interest);
    }
}
