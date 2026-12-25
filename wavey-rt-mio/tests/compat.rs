//! Handshake bytes without a room. They are equal to revision 51cda64.
mod support;

use std::net::UdpSocket;
use std::time::Duration;
use support::*;
use wavey_rt_core::{SessionConfig, SessionCrypto};
use wavey_rt_mio::{Event, Lifecycle, ListenLimits};

fn socket() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(SEC * 5)).unwrap();
    s
}

fn recv(s: &UdpSocket) -> Vec<u8> {
    let mut b = [0; 2048];
    let n = s.recv(&mut b).unwrap();
    b[..n].to_vec()
}

/// All options that do not need a peer with the same revision.
fn options(n: &mut Node) {
    n.set_lifecycle(Lifecycle {
        connect_timeout: Some(SEC * 5),
        idle_timeout: Some(SEC * 5),
        keepalive: Some(SEC),
    });
    n.set_listen_limits(ListenLimits {
        max_half_open: Some(8),
        half_open_timeout: Some(SEC * 5),
        hellos_per_source: Some(100),
    });
    n.set_raw_capacity(16);
    n.set_send_errors_as_events(true);
}

#[test]
fn the_hybrid_hello_has_no_room_bytes() {
    for with_options in [false, true] {
        let net = Net::new();
        let mut a = Node::new();
        if with_options {
            options(&mut a);
        }
        // A room that the application removed leaves nothing.
        a.set_room(Some(keys(1)), 4);
        a.set_room(None, 0);
        let s = socket();
        let id = a.connect(
            net.now,
            s.local_addr().unwrap(),
            SessionConfig {
                latency_us: 0x0102_0304,
                max_payload: 1_000,
                ..SessionConfig::mesh_audio(1)
            },
        );
        let client = recv(&s);
        assert_eq!(client.len(), 1_276);
        assert_eq!(client[..12], [0x58, 0, 0x04, 0xEC, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(client[48], 1, "delivery mode");
        assert_eq!(client[49..80], [0; 31]);
        assert_eq!(client[80..88], [1, 2, 3, 4, 0x03, 0xE8, 0, 3]);
        assert_eq!(client[88..92], id.to_be_bytes());

        let mut b = Node::new();
        if with_options {
            options(&mut b);
        }
        b.set_listen_config(SessionConfig {
            max_payload: 1_000,
            ..SessionConfig::mesh_audio(1)
        });
        s.send_to(&client, b.local_addr()).unwrap();
        net.settle();
        b.service(net.now).unwrap();
        let server = recv(&s);
        let accepted = b.pop_accepted().unwrap();
        assert!(b.is_connected(accepted));
        assert_eq!(server.len(), 1_180);
        assert_eq!(server[..4], [0x5A, 0, 0x04, 0x8C]);
        assert_eq!(server[4..8], id.to_be_bytes());
        assert_eq!(server[8..12], [0; 4]);
        assert_eq!(server[12..16], client[12..16], "echo of the time stamp");
        assert_eq!(server[48], 1);
        assert_eq!(server[49..80], [0; 31]);
        assert_eq!(server[80..88], client[80..88]);
        assert_eq!(server[88..92], accepted.to_be_bytes());
        // The listener sends one datagram for one hello.
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        net.settle();
        assert!(s.recv(&mut [0; 2048]).is_err());
    }
}

#[test]
fn sessions_with_static_keys_work_without_a_room() {
    let mut net = Net::new();
    let (mut a, mut b) = (Node::new(), Node::new());
    let side = |tx, rx| SessionConfig {
        crypto: Some(SessionCrypto::from_keys([tx; 32], [rx; 32])),
        ..SessionConfig::mesh_audio(40_000)
    };
    b.set_listen_config(side(2, 1));
    let to = b.local_addr();
    let id = a.connect(net.now, to, side(1, 2));
    net.run(&mut [&mut a, &mut b], MS * 100);
    assert!(a.is_connected(id));
    a.send(net.now, id, 0, 5);
    net.run(&mut [&mut a, &mut b], MS * 100);
    let ib = b.accepted_ids()[0];
    assert_eq!(b.media, [(ib, 0, 5)]);
    // Other keys give an event at the listener.
    let wrong = a.connect(net.now, to, side(3, 4));
    net.run(&mut [&mut a, &mut b], MS * 100);
    assert!(!a.is_connected(wrong));
    let refused = Event::HelloRefused(a.local_addr(), wavey_rt_mio::HelloError::WrongKey);
    assert!(b.has(refused));
}

#[test]
fn a_listener_without_a_room_keeps_two_crossed_dials() {
    // Revision 51cda64 gives two sessions, and it cannot learn a rule.
    let mut net = Net::new();
    let (mut a, mut b) = (Node::listener(), Node::listener());
    let (ta, tb) = (a.local_addr(), b.local_addr());
    let ia = a.connect(net.now, tb, cfg());
    let ib = b.connect(net.now, ta, cfg());
    net.run(&mut [&mut a, &mut b], MS * 100);
    assert!(a.is_connected(ia) && b.is_connected(ib));
    assert_eq!((a.accepted_ids().len(), b.accepted_ids().len()), (1, 1));
}
