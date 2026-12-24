//! The shared-payload sends of `Engine` (one reference-counted buffer for
//! many sessions) against the copying sends: same bytes on the wire.

use mio::{Poll, Token};
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use wavey_rt_core::{Priority, SendError, SessionConfig, SessionCrypto, SharedPayload};
use wavey_rt_mio::Engine;

fn sink() -> (UdpSocket, SocketAddr) {
    let sock = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .unwrap();
    let _ = sock.set_recv_buffer_size(4 * 1024 * 1024);
    sock.bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())
        .unwrap();
    let sock: UdpSocket = sock.into();
    let addr = sock.local_addr().unwrap();
    (sock, addr)
}

/// Every datagram that arrives until the socket has been quiet for a while.
fn drain(sock: &UdpSocket) -> Vec<Vec<u8>> {
    sock.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];
    while let Ok(n) = sock.recv(&mut buf) {
        out.push(buf[..n].to_vec());
    }
    out
}

fn keyed(peer_conn_id: u32) -> SessionConfig {
    SessionConfig {
        peer_conn_id,
        max_bw_bps: 0,
        crypto: Some(SessionCrypto::from_keys([0x11; 32], [0x22; 32])),
        ..SessionConfig::mesh_audio(50_000)
    }
}

/// Two engines, each with one session that has the same keys and the same
/// connection ids. One is fed through the copying calls, the other through
/// the shared calls. The clock both see is an instant taken before either
/// engine exists, which each engine reads as its time zero, so the two
/// sessions make the same decisions and stamp the same times: the datagrams
/// must be equal byte for byte, encrypted payloads and tags included.
#[test]
fn shared_sends_put_the_same_bytes_on_the_wire_as_copied_sends() {
    let frozen = Instant::now();
    let frame: Vec<u8> = (0..40_000u32).map(|i| (i * 31 + 7) as u8).collect();
    let units = 6u16;
    let unit_len = 700usize;

    let wire = |shared: bool| -> Vec<Vec<u8>> {
        let (sock, addr) = sink();
        let poll = Poll::new().unwrap();
        let bind = "127.0.0.1:0".parse().unwrap();
        let mut eng = Engine::bind(poll.registry(), Token(1), bind, false).unwrap();
        let id = eng.add_session(addr, keyed(77), Some(4242));
        if shared {
            let payload = SharedPayload::from_vec(frame.clone());
            let frags = eng
                .send_frame_shared(frozen, id, 9, Priority::Idr, &payload)
                .unwrap();
            assert!(frags >= 28, "{frags} fragments");
            for i in 0..units {
                let at = i as usize * unit_len;
                let range = at..at + unit_len;
                if i % 2 == 0 {
                    eng.try_send_unit_shared(
                        frozen,
                        id,
                        10,
                        i,
                        units,
                        Priority::Audio,
                        &payload,
                        range,
                    )
                    .unwrap();
                } else {
                    eng.send_unit_shared(
                        frozen,
                        id,
                        10,
                        i,
                        units,
                        Priority::Audio,
                        &payload,
                        range,
                    )
                    .unwrap();
                }
            }
            // The session reads the caller's buffer in place: it holds a
            // reference instead of a copy.
            assert!(payload.handle_count() > 1);
        } else {
            eng.send_frame(frozen, id, 9, Priority::Idr, &frame)
                .unwrap();
            for i in 0..units {
                let at = i as usize * unit_len;
                eng.try_send_unit(
                    frozen,
                    id,
                    10,
                    i,
                    units,
                    Priority::Audio,
                    &frame[at..at + unit_len],
                )
                .unwrap();
            }
        }
        for _ in 0..64 {
            eng.service(frozen).unwrap();
        }
        assert_eq!(eng.stats(id).unwrap().enqueue_rejected, 0);
        drain(&sock)
    };

    let copied = wire(false);
    let shared = wire(true);
    assert!(
        copied.len() >= 28 + units as usize,
        "only {} datagrams left the copying engine",
        copied.len()
    );
    assert_eq!(copied.len(), shared.len());
    for (i, (a, b)) in copied.iter().zip(&shared).enumerate() {
        assert_eq!(a, b, "datagram {i} differs");
    }
}

#[test]
fn shared_sends_report_refusals_like_the_copying_sends() {
    let poll = Poll::new().unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let mut eng = Engine::bind(poll.registry(), Token(1), bind, false).unwrap();
    let (_sock, addr) = sink();
    let id = eng.add_session(addr, keyed(5), None);
    let payload = SharedPayload::from_vec(vec![7u8; 4_000]);
    let now = Instant::now();

    // Unknown connection.
    assert!(eng
        .send_frame_shared(now, id ^ 0x5A5A, 0, Priority::Ref, &payload)
        .is_none());
    assert_eq!(
        eng.try_send_unit_shared(now, id ^ 0x5A5A, 0, 0, 1, Priority::Ref, &payload, 0..100),
        Err(SendError::UnknownConnection)
    );
    assert!(eng
        .send_unit_shared(now, id ^ 0x5A5A, 0, 0, 1, Priority::Ref, &payload, 0..100)
        .is_none());

    // A range outside the buffer is refused and counted, as any refusal.
    assert!(eng
        .try_send_unit_shared(now, id, 0, 0, 1, Priority::Ref, &payload, 3_990..4_100)
        .is_err());
    assert_eq!(eng.stats(id).unwrap().enqueue_rejected, 1);

    // A good one is queued and leaves on the next pass.
    eng.try_send_unit_shared(now, id, 1, 0, 1, Priority::Ref, &payload, 0..1_000)
        .unwrap();
    eng.service(now).unwrap();
    assert_eq!(eng.stats(id).unwrap().wire_sent, 1);
}
