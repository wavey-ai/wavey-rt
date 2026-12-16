//! End-to-end UDP loopback tests for `wavey-rt-mio::Engine` and `wavey-rt::Runtime`.

use mio::{Events, Poll, Token};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wavey_rt::Runtime;
use wavey_rt_core::{EphemeralKeypair, FecMode, Priority, SessionConfig};
use wavey_rt_mio::Engine;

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
            peer_conn_id: 0, // updated below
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
