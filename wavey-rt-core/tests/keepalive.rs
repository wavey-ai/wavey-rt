//! Keepalive packets of an idle session.
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, PacketType};
use wavey_rt_core::{Priority, Session, SessionConfig, SessionCrypto};

fn pair(latency_us: u64) -> (Session, Session) {
    let make = |local_conn_id, peer_conn_id, tx, rx| {
        Session::new(SessionConfig {
            local_conn_id,
            peer_conn_id,
            crypto: Some(SessionCrypto::from_keys([tx; 32], [rx; 32])),
            ..SessionConfig::mesh_audio(latency_us)
        })
    };
    (make(1, 2, 1, 2), make(2, 1, 2, 1))
}

fn next(s: &mut Session, now: u64) -> Option<Vec<u8>> {
    let mut buf = [0; MAX_DATAGRAM_LEN];
    let (_, n) = s.poll_transmit(now, &mut buf)?;
    Some(buf[..n].to_vec())
}

#[test]
fn a_keepalive_proves_life_and_carries_no_media() {
    let (mut a, mut b) = pair(40_000);
    for now in [1_000u64, 30_000_000, 90_000_000] {
        a.queue_keepalive(now);
        let mut p = next(&mut a, now).unwrap();
        assert_eq!(
            CommonHeader::decode(&p).unwrap().pkt_type,
            PacketType::Feedback
        );
        assert!(next(&mut a, now).is_none());
        assert!(b.on_datagram(now + 10, &mut p.clone()));
        assert_eq!(b.last_authenticated_rx_us(), Some(now + 10));
        // A copy proves nothing.
        assert!(b.on_datagram(now + 20, &mut p));
        assert_eq!(b.last_authenticated_rx_us(), Some(now + 10));
        assert!(b.recv_packet_with(now + 20, |_, _| ()).is_none());
        assert!(next(&mut b, now + 20).is_none(), "no packet in reply");
    }
    let mut p = {
        a.queue_keepalive(91_000_000);
        next(&mut a, 91_000_000).unwrap()
    };
    p[20] ^= 1;
    assert!(!b.on_datagram(91_000_010, &mut p));
}

#[test]
fn a_keepalive_gives_no_false_rtt_and_acknowledges_nothing() {
    let (mut a, mut b) = pair(200_000);
    // Packet 0 is lost. The receiver has nothing to echo.
    b.send_unit(3_000, 0, 0, 1, Priority::Audio, b"lost")
        .unwrap();
    next(&mut b, 3_000).unwrap();
    a.queue_keepalive(4_000);
    let mut p = next(&mut a, 4_000).unwrap();
    assert!(b.on_datagram(5_000, &mut p));
    assert!(!b.stats().rtt_measured);
    // The tail probe of the sender still repairs the packet.
    let mut now = 5_000;
    let mut got = 0;
    while got == 0 && now < 1_000_000 {
        now += 1_000;
        b.on_timer(now);
        a.on_timer(now);
        while let Some(mut p) = next(&mut b, now) {
            a.on_datagram(now, &mut p);
        }
        got += usize::from(
            a.recv_packet_with(now, |_, d| assert_eq!(d, b"lost"))
                .is_some(),
        );
    }
    assert_eq!(got, 1);
}

#[test]
fn keepalives_do_not_collect_while_the_socket_is_blocked() {
    let (mut a, _) = pair(40_000);
    for i in 0..1_000 {
        a.queue_keepalive(i * 1_000);
    }
    let sent = std::iter::from_fn(|| next(&mut a, 1_000_000)).count();
    assert_eq!(sent, 8);
}
