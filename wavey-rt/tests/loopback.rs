//! End-to-end UDP loopback tests for `wavey-rt-mio::Engine` and `wavey-rt::Runtime`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wavey_rt::Runtime;
use wavey_rt_core::{EphemeralKeypair, FecMode, Priority, SessionConfig};
use wavey_rt_mio::{Engine, Events, Poll, Token};

#[test]
fn engine_udp_loopback_encrypted_4k_frames() {
    let mut poll = Poll::new().unwrap();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut tx_eng = Engine::bind(poll.registry(), Token(1), bind, false).unwrap();
    let mut rx_eng = Engine::bind(poll.registry(), Token(2), bind, false).unwrap();
    let tx_addr = tx_eng.local_addr();
    let rx_addr = rx_eng.local_addr();

    let c_kp = EphemeralKeypair::generate();
    let s_kp = EphemeralKeypair::generate();
    let c_crypto = c_kp.derive_session(&s_kp.public_bytes(), Some(b"loopback-psk"), true);
    let s_crypto = s_kp.derive_session(&c_kp.public_bytes(), Some(b"loopback-psk"), false);

    let rx_id = rx_eng.add_session(
        tx_addr,
        SessionConfig {
            peer_conn_id: 100,
            latency_us: 20_000,
            fec_mode: FecMode::Adaptive,
            crypto: Some(s_crypto),
            ..SessionConfig::default()
        },
        Some(200),
    );
    let tx_id = tx_eng.add_session(
        rx_addr,
        SessionConfig {
            peer_conn_id: rx_id,
            latency_us: 20_000,
            fec_mode: FecMode::Adaptive,
            crypto: Some(c_crypto),
            ..SessionConfig::default()
        },
        Some(100),
    );
    assert_eq!(rx_id, 200);
    assert_eq!(tx_id, 100);

    // Send 10 simulated 4K frames (~40 KB each = ~31 fragments/frame = ~310 encrypted UDP packets).
    let frame_size = 40_000usize;
    let payload: Vec<u8> = (0..frame_size).map(|i| (i * 13 + 7) as u8).collect();
    let mut expected_frags = 0usize;
    for fid in 0..10u32 {
        let prio = if fid == 0 {
            Priority::Idr
        } else {
            Priority::Ref
        };
        expected_frags += tx_eng
            .send_frame(Instant::now(), tx_id, fid, prio, &payload)
            .unwrap();
    }

    let mut events = Events::with_capacity(64);
    let mut got_frags = 0usize;
    let mut got_bytes = 0usize;
    let deadline = Instant::now() + Duration::from_secs(2);
    while got_frags < expected_frags && Instant::now() < deadline {
        let now = Instant::now();
        tx_eng.service(now).unwrap();
        rx_eng.service(now).unwrap();
        while let Some(len) = rx_eng.recv_packet_with(now, rx_id, |meta, data| {
            assert_eq!(meta.len, data.len());
            data.len()
        }) {
            got_frags += 1;
            got_bytes += len;
        }
        let _ = poll.poll(&mut events, Some(Duration::from_millis(1)));
    }

    assert_eq!(got_frags, expected_frags);
    assert_eq!(got_bytes, frame_size * 10);
}

#[test]
fn runtime_multi_shard_broadcast_starts_and_shuts_down_cleanly() {
    let rt = Runtime::bind("127.0.0.1:0".parse().unwrap(), 2).unwrap();
    assert_eq!(rt.shard_count(), 2);
    let peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let _c0 = rt.add_session(0, peer, SessionConfig::default());
    let _c1 = rt.add_session(1, peer, SessionConfig::default());
    let frame: Arc<[u8]> = vec![0x47u8; 4096].into();
    rt.broadcast_frame(1, Priority::Idr, frame);
    std::thread::sleep(Duration::from_millis(10));
    rt.shutdown();
}

#[test]
fn engine_1rtt_handshake_and_send_unit_loopback() {
    let mut poll = Poll::new().unwrap();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut rx_eng = Engine::bind(poll.registry(), Token(1), bind, false).unwrap();
    let mut tx_eng = Engine::bind(poll.registry(), Token(2), bind, false).unwrap();
    let rx_addr = rx_eng.local_addr();

    rx_eng.set_listen_config(SessionConfig {
        latency_us: 20_000,
        fec_mode: FecMode::Adaptive,
        ..SessionConfig::default()
    });

    let now = Instant::now();
    let tx_id = tx_eng.connect(
        now,
        rx_addr,
        SessionConfig {
            latency_us: 20_000,
            fec_mode: FecMode::Adaptive,
            ..SessionConfig::default()
        },
    );

    let mut events = Events::with_capacity(64);
    let mut accepted_id = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while (!tx_eng.is_connected(tx_id) || accepted_id.is_none()) && Instant::now() < deadline {
        let now = Instant::now();
        rx_eng.service(now).unwrap();
        tx_eng.service(now).unwrap();
        if accepted_id.is_none() {
            accepted_id = rx_eng.pop_accepted();
        }
        let _ = poll.poll(&mut events, Some(Duration::from_millis(1)));
    }
    assert!(tx_eng.is_connected(tx_id));
    assert!(accepted_id.is_some());

    // Send 5 frames of 8 TS-sized 1316-byte units each using `send_unit`.
    let unit = vec![0x47u8; 1316];
    let total_units = 40usize;
    for fid in 0..5u32 {
        for part in 0..8u16 {
            tx_eng
                .send_unit(
                    Instant::now(),
                    tx_id,
                    fid,
                    part,
                    8,
                    if fid == 0 {
                        Priority::Idr
                    } else {
                        Priority::Ref
                    },
                    &unit,
                )
                .unwrap();
        }
    }

    let mut got = 0usize;
    let deadline = Instant::now() + Duration::from_secs(2);
    while got < total_units && Instant::now() < deadline {
        let now = Instant::now();
        tx_eng.service(now).unwrap();
        rx_eng.service(now).unwrap();
        while let Some(len) = rx_eng.recv_any_with(now, |_cid, meta, data| {
            assert_eq!(meta.len, 1316);
            assert_eq!(data.len(), 1316);
            data.len()
        }) {
            assert_eq!(len, 1316);
            got += 1;
        }
        let _ = poll.poll(&mut events, Some(Duration::from_millis(1)));
    }
    assert_eq!(got, total_units);
}

fn small_audio() -> SessionConfig {
    SessionConfig {
        ring_slots: 64,
        ..SessionConfig::mesh_audio(30_000)
    }
}

#[test]
fn handshake_confirms_keys_settings_and_maximum_latency() {
    use wavey_rt::{DeliveryMode, SessionCrypto};
    let poll = Poll::new().unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let mut rx = Engine::bind(poll.registry(), Token(1), bind, false).unwrap();
    let mut tx = Engine::bind(poll.registry(), Token(2), bind, false).unwrap();
    rx.set_listen_config(SessionConfig {
        latency_us: 60_000,
        crypto: Some(SessionCrypto::from_keys([2; 32], [1; 32])),
        ..small_audio()
    });
    let good = SessionConfig {
        crypto: Some(SessionCrypto::from_keys([1; 32], [2; 32])),
        ..small_audio()
    };
    let now = Instant::now();
    let mut bad = Vec::new();
    for cfg in [
        small_audio(),
        SessionConfig {
            crypto: Some(SessionCrypto::from_keys([1; 32], [3; 32])),
            ..good.clone()
        },
        SessionConfig {
            max_payload: 55,
            ..good.clone()
        },
        SessionConfig {
            fec_mode: FecMode::Off,
            ..good.clone()
        },
        SessionConfig {
            delivery_mode: DeliveryMode::Tsbpd,
            ..good.clone()
        },
    ] {
        bad.push(tx.connect(now, rx.local_addr(), cfg));
    }
    let id = tx.connect(now, rx.local_addr(), good);
    let deadline = now + Duration::from_secs(1);
    while !tx.is_connected(id) && Instant::now() < deadline {
        rx.service(Instant::now()).unwrap();
        tx.service(Instant::now()).unwrap();
    }
    assert!(tx.is_connected(id));
    for i in bad {
        assert!(!tx.is_connected(i));
    }
    let peer = rx.pop_accepted().unwrap();
    assert!(rx.pop_accepted().is_none());
    assert_eq!(tx.latency_us(id), Some(60_000));
    assert_eq!(rx.latency_us(peer), Some(60_000));
    tx.send_frame(Instant::now(), id, 0, Priority::Audio, b"voice")
        .unwrap();
    tx.service(Instant::now()).unwrap();
    rx.service(Instant::now()).unwrap();
    while rx.stats(peer).unwrap().pkts_recv == 0 && Instant::now() < deadline {
        rx.service(Instant::now()).unwrap();
    }
    assert_eq!(
        rx.recv_any_with(Instant::now(), |cid, m, p| (cid, m.conn_id, p.to_vec())),
        Some((peer, peer, b"voice".to_vec()))
    );
}

#[test]
fn independent_audio_is_ready_during_a_keyframe() {
    let poll = Poll::new().unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let mut rx = Engine::bind(poll.registry(), Token(1), bind, false).unwrap();
    let mut tx = Engine::bind(poll.registry(), Token(2), bind, false).unwrap();
    for (id, cfg) in [
        (
            1,
            SessionConfig {
                ring_slots: 1024,
                ..SessionConfig::mesh_video(100_000)
            },
        ),
        (2, small_audio()),
    ] {
        rx.add_session(
            tx.local_addr(),
            SessionConfig {
                peer_conn_id: id,
                ..cfg.clone()
            },
            Some(id + 10),
        );
        tx.add_session(
            rx.local_addr(),
            SessionConfig {
                peer_conn_id: id + 10,
                ..cfg
            },
            Some(id),
        );
    }
    let now = Instant::now();
    tx.send_frame(now, 1, 0, Priority::Idr, &vec![0; 792_188])
        .unwrap();
    tx.send_frame(now, 2, 0, Priority::Audio, b"voice").unwrap();
    tx.service(now).unwrap();
    rx.service(now).unwrap();
    let deadline = now + Duration::from_secs(1);
    while rx.stats(12).unwrap().pkts_recv == 0 && Instant::now() < deadline {
        rx.service(now).unwrap();
    }
    assert!(tx.stats(1).unwrap().wire_sent < 602);
    let mut first = Vec::new();
    for _ in 0..2 {
        first.push(
            rx.recv_any_with(now, |cid, m, p| {
                assert_eq!(cid, m.conn_id);
                if cid == 12 {
                    assert_eq!(p, b"voice");
                }
                cid
            })
            .unwrap(),
        );
    }
    first.sort();
    assert_eq!(first, [11, 12]);
    assert!(rx.remove_session(11));
    assert!(rx.recv_any_with(now, |_, _, _| ()).is_none());
}

#[test]
fn duplicate_policy_sends_on_both_udp_routes() {
    use wavey_rt_core::{wire::CommonHeader, PathPolicy};
    let poll = Poll::new().unwrap();
    let bind = "127.0.0.1:0".parse::<SocketAddr>().unwrap();
    let peers = [
        std::net::UdpSocket::bind(bind).unwrap(),
        std::net::UdpSocket::bind(bind).unwrap(),
    ];
    let mut tx = Engine::bind(poll.registry(), Token(1), bind, false).unwrap();
    let id = tx.add_session(
        peers[0].local_addr().unwrap(),
        SessionConfig {
            path_policy: PathPolicy::FullDuplicate,
            max_bw_bps: 0,
            ..small_audio()
        },
        None,
    );
    assert!(tx.add_path(id, 1, peers[1].local_addr().unwrap()));
    tx.send_frame(Instant::now(), id, 5, Priority::Audio, b"voice")
        .unwrap();
    tx.service(Instant::now()).unwrap();
    for (path, sock) in peers.iter().enumerate() {
        sock.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut b = [0; 1500];
        let n = sock.recv(&mut b).unwrap();
        let h = CommonHeader::decode(&b[..n]).unwrap();
        assert_eq!((h.path_id, h.seq), (path as u8, 0));
        assert!(b[..n].ends_with(b"voice"));
    }
    assert_eq!(tx.stats(id).unwrap().wire_sent, 2);
}

#[test]
fn submillisecond_wait_honors_waker_and_clears_stale_events() {
    let mut poll = Poll::new().unwrap();
    let mut events = Events::with_capacity(8);
    let waker = wavey_rt_mio::Waker::new(poll.registry(), Token(9)).unwrap();
    waker.wake().unwrap();
    wavey_rt_mio::poll_deadline(&mut poll, &mut events, Duration::from_micros(125)).unwrap();
    assert_eq!(events.iter().next().unwrap().token(), Token(9));
    wavey_rt_mio::poll_deadline(&mut poll, &mut events, Duration::from_micros(125)).unwrap();
    assert!(events.is_empty());
}

#[test]
fn runtime_distinguishes_admission_and_session_rejection() {
    let rt = Runtime::bind("127.0.0.1:0".parse().unwrap(), 1).unwrap();
    let peer = "127.0.0.1:9".parse().unwrap();
    let id = rt.add_session(0, peer, small_audio());
    assert!(!rt.try_send_frame(
        0,
        id,
        0,
        Priority::Idr,
        Vec::with_capacity(33 * 1024 * 1024)
    ));
    assert!(rt.try_send_frame(0, id, 1, Priority::Idr, vec![7; 64 * 1316]));
    // The synchronous reply fences earlier commands on the shard.
    rt.add_session(0, peer, small_audio());
    assert_eq!(rt.rejected_commands(), 1);
    assert_eq!(rt.rejected_frames(), 1);
}
