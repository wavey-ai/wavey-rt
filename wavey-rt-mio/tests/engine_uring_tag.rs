//! Send tags on the ring (`Ring::set_send_tag`): a send that fails names
//! the tag it was queued under, whether it was a plain datagram, a GSO
//! train, or one of the plain datagrams a refused train was re-sent as.
//! The engine numbers its sends with them to find the session a failed
//! datagram belonged to.
//!
//! Every test prints `SKIP` and passes where the probe says io_uring is
//! unavailable.
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::Duration;

use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::uring::{self, Config, Event, Ring, SockId, NO_TAG};

fn ring() -> Option<Ring> {
    match uring::probe() {
        Ok(_) => Some(Ring::new(&Config::default()).expect("probe passed but Ring::new failed")),
        Err(e) => {
            eprintln!("SKIP: {e}");
            None
        }
    }
}

fn udp() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s
}

/// Port 0 is no destination: every send to it fails with EINVAL.
fn bad() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

#[derive(Debug, PartialEq)]
enum Seen {
    /// (tag, bytes)
    Error(u16, u32),
    /// (tag, bytes, re-sent)
    Refused(u16, u32, bool),
    /// (tag, re-sent)
    Disabled(u16, bool),
}

/// Submits and returns the failed sends on `sock`, in order.
fn submit(ring: &mut Ring, sock: SockId) -> Vec<Seen> {
    ring.submit().unwrap();
    let mut out = Vec::new();
    let mut cq = ring.completions();
    while let Some(ev) = cq.next() {
        out.push(match ev {
            Event::SendError {
                sock: s,
                bytes,
                tag,
                ..
            } if s == sock => Seen::Error(tag, bytes),
            Event::GsoRefused {
                sock: s,
                bytes,
                resent,
                tag,
                ..
            } if s == sock => Seen::Refused(tag, bytes, resent),
            Event::GsoDisabled {
                sock: s,
                resent,
                tag,
                ..
            } if s == sock => Seen::Disabled(tag, resent),
            other => panic!("unexpected {other:?}"),
        });
    }
    out
}

#[test]
fn a_failed_datagram_names_its_tag() {
    let Some(mut ring) = ring() else {
        return;
    };
    let sock = udp();
    let good = udp();
    let good_addr = good.local_addr().unwrap();
    let id = ring.register_socket(&sock, 1).unwrap();

    // Before any tag is set, sends carry 0.
    ring.push_send_to(id, bad(), &[1u8; 10]).unwrap();
    assert_eq!(submit(&mut ring, id), vec![Seen::Error(0, 10)]);

    // Several tags in one batch, failures between deliveries; the largest
    // tag below the reserved one and the largest datagram keep both
    // halves of the request's user data apart.
    let big = vec![7u8; uring::MAX_UDP_PAYLOAD];
    for (tag, dst, bytes) in [
        (7u16, bad(), &[2u8; 100][..]),
        (8, good_addr, &[3u8; 200][..]),
        (NO_TAG - 1, bad(), &big[..]),
        (9, good_addr, &[4u8; 300][..]),
        (0x1234, bad(), &[5u8; 1][..]),
    ] {
        ring.set_send_tag(tag);
        ring.push_send_to(id, dst, bytes).unwrap();
    }
    assert_eq!(
        submit(&mut ring, id),
        vec![
            Seen::Error(7, 100),
            Seen::Error(NO_TAG - 1, uring::MAX_UDP_PAYLOAD as u32),
            Seen::Error(0x1234, 1),
        ]
    );
    let mut buf = [0u8; 2048];
    assert_eq!(good.recv(&mut buf).unwrap(), 200);
    assert_eq!(good.recv(&mut buf).unwrap(), 300);

    // The tag stays in force until it is changed, across batches and
    // through the send half of a split ring.
    ring.push_send_to(id, bad(), &[6u8; 20]).unwrap();
    assert_eq!(submit(&mut ring, id), vec![Seen::Error(0x1234, 20)]);
    {
        let (_cq, mut tx) = ring.split();
        tx.set_send_tag(77);
        tx.push_send_to(id, bad(), &[6u8; 30]).unwrap();
    }
    ring.push_send_to(id, bad(), &[6u8; 40]).unwrap();
    assert_eq!(
        submit(&mut ring, id),
        vec![Seen::Error(77, 30), Seen::Error(77, 40)]
    );
}

#[test]
fn a_refused_train_and_its_plain_datagrams_name_the_trains_tag() {
    let Some(mut ring) = ring() else {
        return;
    };
    let sock = udp();
    let good = udp();
    let good_addr = good.local_addr().unwrap();
    let id = ring.register_socket(&sock, 1).unwrap();
    let train = vec![0x5au8; 4000];

    for round in 0..3u16 {
        // Two refused trains with a healthy one between them, then a
        // plain datagram under a tag of its own.
        ring.set_send_tag(100 + round);
        ring.push_send_gso(id, Some(bad()), &train, 1000).unwrap();
        ring.set_send_tag(200 + round);
        ring.push_send_gso(id, Some(good_addr), &train, 1000)
            .unwrap();
        ring.set_send_tag(300 + round);
        ring.push_send_gso(id, Some(bad()), &train[..1500], 500)
            .unwrap();
        ring.set_send_tag(400 + round);
        ring.push_send_to(id, bad(), &[1u8; 64]).unwrap();

        let seen = submit(&mut ring, id);
        // The kernel answers in submission order; the plain datagrams of
        // the refused trains are queued behind everything else.
        let mut want = vec![
            Seen::Refused(100 + round, 4000, true),
            Seen::Refused(300 + round, 1500, true),
            Seen::Error(400 + round, 64),
        ];
        want.extend((0..4).map(|_| Seen::Error(100 + round, 1000)));
        want.extend((0..3).map(|_| Seen::Error(300 + round, 500)));
        assert_eq!(seen, want, "round {round}");

        // Re-sending under the trains' tags left the caller's in place.
        ring.push_send_to(id, bad(), &[2u8; 8]).unwrap();
        assert_eq!(
            submit(&mut ring, id),
            vec![Seen::Error(400 + round, 8)],
            "round {round}"
        );
        let mut buf = [0u8; 2048];
        for seg in 0..4 {
            assert_eq!(good.recv(&mut buf).unwrap(), 1000, "segment {seg}");
        }
    }
}

#[test]
fn a_socket_that_loses_gso_names_the_trains_tag() {
    let Some(mut ring) = ring() else {
        return;
    };
    let (a, b) = (udp(), udp());
    a.connect(b.local_addr().unwrap()).unwrap();
    // `SO_NO_CHECK`: the kernel refuses `UDP_SEGMENT` on the socket
    // (EINVAL) while plain datagrams still work.
    let on: libc::c_int = 1;
    // SAFETY: plain setsockopt with a live int.
    let rc = unsafe {
        libc::setsockopt(
            a.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NO_CHECK,
            (&raw const on).cast(),
            4,
        )
    };
    assert_eq!(rc, 0);
    let id = ring.register_socket(&a, 1).unwrap();
    ring.set_send_tag(4242);
    ring.push_send_gso(id, None, &[9u8; 3000], 1000).unwrap();
    assert_eq!(submit(&mut ring, id), vec![Seen::Disabled(4242, true)]);
    let mut buf = [0u8; 2048];
    for seg in 0..3 {
        assert_eq!(b.recv(&mut buf).unwrap(), 1000, "segment {seg}");
    }
}
