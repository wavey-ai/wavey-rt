//! GSO trains the kernel refuses: which sends are tried again as plain
//! datagrams, when a socket stops using GSO, and how it comes back.
//!
//! Like `uring_loopback.rs`, every test prints `SKIP` and passes where the
//! probe says io_uring is unavailable. `train_over_the_path_mtu...` also
//! needs `ip` (iproute2) and `CAP_NET_ADMIN` to give one loopback address
//! a small MTU, e.g.
//! `docker run --cap-add NET_ADMIN --security-opt seccomp=unconfined ...`
//! after `apt-get install -y iproute2`; without them it skips.
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::Duration;

use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::uring::{self, Config, Event, Ring, SockId};

fn ring_with(cfg: &Config) -> Option<Ring> {
    match uring::probe() {
        Ok(_) => Some(Ring::new(cfg).expect("probe passed but Ring::new failed")),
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

fn pair() -> (UdpSocket, UdpSocket) {
    let (a, b) = (udp(), udp());
    a.connect(b.local_addr().unwrap()).unwrap();
    b.connect(a.local_addr().unwrap()).unwrap();
    (a, b)
}

/// `SO_NO_CHECK`: the kernel refuses `UDP_SEGMENT` on the socket (EINVAL)
/// while plain datagrams still work.
fn set_no_check(sock: &UdpSocket, on: bool) {
    let v: libc::c_int = on as libc::c_int;
    // SAFETY: plain setsockopt with a live int.
    let rc = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NO_CHECK,
            (&raw const v).cast(),
            4,
        )
    };
    assert_eq!(rc, 0);
}

fn train(segs: usize, seg: usize, salt: u8) -> Vec<u8> {
    (0..segs * seg)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add((i / seg) as u8) ^ salt)
        .collect()
}

/// The next `bytes.len() / seg` datagrams on `sock` are the train's
/// segments, in order.
fn expect_train(sock: &UdpSocket, bytes: &[u8], seg: usize, what: &str) {
    let mut buf = [0u8; 4096];
    for (i, want) in bytes.chunks(seg).enumerate() {
        let n = sock
            .recv(&mut buf)
            .unwrap_or_else(|e| panic!("{what}: segment {i}: {e}"));
        assert_eq!(&buf[..n], want, "{what}: segment {i}");
    }
}

fn expect_nothing(sock: &UdpSocket, what: &str) {
    sock.set_nonblocking(true).unwrap();
    let mut buf = [0u8; 4096];
    if let Ok(n) = sock.recv(&mut buf) {
        panic!("{what}: unexpected datagram of {n} bytes");
    }
    sock.set_nonblocking(false).unwrap();
}

#[derive(Debug, PartialEq)]
enum Seen {
    Refused {
        addr: Option<SocketAddr>,
        errno: i32,
        resent: bool,
        bytes: u32,
    },
    Disabled {
        errno: i32,
        resent: bool,
    },
    SendError {
        errno: i32,
        bytes: u32,
    },
}

/// Submits and returns the events for `sock`.
fn submit(ring: &mut Ring, sock: SockId) -> Vec<Seen> {
    ring.submit().unwrap();
    let mut out = Vec::new();
    let mut cq = ring.completions();
    while let Some(ev) = cq.next() {
        out.push(match ev {
            Event::GsoRefused {
                sock: s,
                addr,
                errno,
                resent,
                bytes,
                ..
            } if s == sock => Seen::Refused {
                addr,
                errno,
                resent,
                bytes,
            },
            Event::GsoDisabled {
                sock: s,
                errno,
                resent,
                ..
            } if s == sock => Seen::Disabled { errno, resent },
            Event::SendError {
                sock: s,
                errno,
                bytes,
                ..
            } if s == sock => Seen::SendError { errno, bytes },
            other => panic!("unexpected {other:?}"),
        });
    }
    out
}

/// One socket for a whole shard: a destination the kernel rejects must not
/// cost the other viewers their GSO.
#[test]
fn bad_destination_does_not_switch_a_shared_socket_off() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let shard = udp();
    let good = udp();
    let good_addr = good.local_addr().unwrap();
    let id = ring.register_socket(&shard, 9).unwrap();
    let t = train(4, 1000, 0x21);
    ring.push_send_gso(id, Some(good_addr), &t, 1000).unwrap();
    assert_eq!(submit(&mut ring, id), vec![]);
    expect_train(&good, &t, 1000, "first train");

    // Port 0 is no destination: EINVAL for the train, and for the plain
    // datagrams the ring tries instead.
    let bad: SocketAddr = "127.0.0.1:0".parse().unwrap();
    for round in 0..3 {
        ring.push_send_gso(id, Some(bad), &t, 1000).unwrap();
        ring.push_send_gso(id, Some(good_addr), &t, 1000).unwrap();
        assert_eq!(ring.pending_sqes(), 2, "round {round}: one SQE per train");
        let mut want = vec![Seen::Refused {
            addr: Some(bad),
            errno: libc::EINVAL,
            resent: true,
            bytes: 4000,
        }];
        want.extend((0..4).map(|_| Seen::SendError {
            errno: libc::EINVAL,
            bytes: 1000,
        }));
        assert_eq!(submit(&mut ring, id), want, "round {round}");
        assert!(ring.gso_enabled(id), "round {round}");
        expect_train(&good, &t, 1000, "healthy peer");
    }
    expect_nothing(&good, "healthy peer");
    let st = ring.stats();
    assert_eq!((st.gso_fallbacks, st.gso_refused), (0, 3));
}

/// A viewer behind a path whose MTU is below the segment size: the kernel
/// refuses the train with EMSGSIZE, and plain datagrams of the same size
/// get through (fragmented). On a shared socket only that viewer's trains
/// are affected; a connected socket to it switches to plain sends.
#[test]
fn train_over_the_path_mtu_is_resent_as_plain_datagrams() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    // An address through a route with a locked MTU of 1200. It is this
    // process's own: another run of this test beside it would take the route
    // away.
    let [_, a, b, c] = std::process::id().to_be_bytes();
    let host = std::net::Ipv4Addr::new(127, 64 | a, b, c);
    let to = format!("{host}/32");
    let route = [
        "local",
        &to,
        "dev",
        "lo",
        "mtu",
        "lock",
        "1200",
        "table",
        "local",
    ];
    let ip = |verb: &str| {
        std::process::Command::new("ip")
            .args(["route", verb])
            .args(route)
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if !ip("replace") {
        eprintln!("SKIP: cannot add a low-MTU route (needs iproute2 and CAP_NET_ADMIN)");
        return;
    }
    struct Cleanup<F: Fn()>(F);
    impl<F: Fn()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)()
        }
    }
    let _cleanup = Cleanup(|| {
        ip("del");
    });

    let small = UdpSocket::bind((host, 0)).unwrap();
    small
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let small_addr = small.local_addr().unwrap();
    let good = udp();
    let good_addr = good.local_addr().unwrap();

    // Shared, unconnected socket.
    let shard = UdpSocket::bind("0.0.0.0:0").unwrap();
    let id = ring.register_socket(&shard, 9).unwrap();
    for round in 0..4u8 {
        let (tg, ts) = (train(8, 1316, round), train(8, 1316, round ^ 0x80));
        ring.push_send_gso(id, Some(good_addr), &tg, 1316).unwrap();
        ring.push_send_gso(id, Some(small_addr), &ts, 1316).unwrap();
        assert_eq!(ring.pending_sqes(), 2, "round {round}");
        assert_eq!(
            submit(&mut ring, id),
            vec![Seen::Refused {
                addr: Some(small_addr),
                errno: libc::EMSGSIZE,
                resent: true,
                bytes: 8 * 1316,
            }],
            "round {round}"
        );
        assert!(ring.gso_enabled(id));
        expect_train(&good, &tg, 1316, "healthy peer");
        expect_train(&small, &ts, 1316, "low-MTU peer");
    }
    // Segments that fit the small path still go as one train.
    let fits = train(8, 1100, 0x44);
    ring.push_send_gso(id, Some(small_addr), &fits, 1100)
        .unwrap();
    assert_eq!(submit(&mut ring, id), vec![]);
    expect_train(&small, &fits, 1100, "low-MTU peer, small segments");
    let st = ring.stats();
    assert_eq!((st.gso_fallbacks, st.gso_refused), (0, 4));

    // A connected socket to the same viewer: the path is the socket.
    let conn = UdpSocket::bind("0.0.0.0:0").unwrap();
    conn.connect(small_addr).unwrap();
    small.connect(conn.local_addr().unwrap()).unwrap();
    let ic = ring.register_socket(&conn, 10).unwrap();
    let t1 = train(8, 1316, 0x51);
    ring.push_send_gso(ic, None, &t1, 1316).unwrap();
    assert_eq!(
        submit(&mut ring, ic),
        vec![Seen::Disabled {
            errno: libc::EMSGSIZE,
            resent: true,
        }]
    );
    assert!(!ring.gso_enabled(ic));
    expect_train(&small, &t1, 1316, "connected, refused train");
    let t2 = train(8, 1316, 0x52);
    ring.push_send_gso(ic, None, &t2, 1316).unwrap();
    assert_eq!(ring.pending_sqes(), 8, "split when queued");
    assert_eq!(submit(&mut ring, ic), vec![]);
    expect_train(&small, &t2, 1316, "connected, split train");
    expect_nothing(&small, "low-MTU peer");
    assert_eq!(ring.stats().gso_fallbacks, 1);
}

/// A socket that lost GSO tries it again after 64 trains, then 128, ...
/// A refused probe costs nothing but the try (the train still arrives, no
/// event); a probe that goes through switches GSO back on.
#[test]
fn gso_is_probed_again_and_comes_back() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let (a, b) = pair();
    set_no_check(&a, true);
    let id = ring.register_socket(&a, 5).unwrap();
    let mut salt = 0u8;
    // Queues one train, returns the SQEs it took and checks its delivery.
    let mut send = |ring: &mut Ring, want_events: Vec<Seen>| -> usize {
        salt = salt.wrapping_add(1);
        let t = train(3, 500, salt);
        ring.push_send_gso(id, None, &t, 500).unwrap();
        let sqes = ring.pending_sqes();
        assert_eq!(submit(ring, id), want_events, "train {salt}");
        expect_train(&b, &t, 500, &format!("train {salt}"));
        sqes
    };
    // Refused: switched off, the train itself re-sent.
    let off = vec![Seen::Disabled {
        errno: libc::EINVAL,
        resent: true,
    }];
    assert_eq!(send(&mut ring, off), 1);
    assert!(!ring.gso_enabled(id));
    // 64 trains split when queued, then a probe (one SQE), which is
    // refused again: silent, delivered, still off.
    for i in 0..64 {
        assert_eq!(send(&mut ring, vec![]), 3, "split train {i}");
    }
    assert_eq!(send(&mut ring, vec![]), 1, "first probe");
    assert!(!ring.gso_enabled(id));
    // The wait doubles: 128 split trains before the second probe.
    for i in 0..128 {
        assert_eq!(send(&mut ring, vec![]), 3, "split train {i} after probe");
    }
    // The cause goes away; the second probe goes through.
    set_no_check(&a, false);
    assert_eq!(send(&mut ring, vec![]), 1, "second probe");
    assert!(ring.gso_enabled(id));
    assert_eq!(send(&mut ring, vec![]), 1, "GSO again");
    let st = ring.stats();
    assert_eq!(
        (
            st.gso_fallbacks,
            st.gso_refused,
            st.gso_restored,
            st.send_errors
        ),
        (1, 2, 1, 0)
    );

    // By hand: off means off (no probes), on means the next train.
    ring.set_gso(id, false).unwrap();
    assert!(!ring.gso_enabled(id));
    for i in 0..200 {
        assert_eq!(send(&mut ring, vec![]), 3, "pinned off, train {i}");
    }
    ring.set_gso(id, true).unwrap();
    assert!(ring.gso_enabled(id));
    assert_eq!(send(&mut ring, vec![]), 1);
    expect_nothing(&b, "peer");
    assert_eq!(ring.stats().gso_restored, 1, "set_gso is not a probe");
}

/// More refused trains in one batch than the submission queue has room to
/// re-send at once: the scan flushes as it goes, nothing is lost.
#[test]
fn many_refused_trains_in_one_batch_are_all_resent() {
    let cfg = Config {
        sq_entries: 128,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    let mut socks = Vec::new();
    for k in 0..40u8 {
        let (a, b) = pair();
        set_no_check(&a, true);
        let id = ring.register_socket(&a, k as u64).unwrap();
        let t = train(8, 600, k);
        ring.push_send_gso(id, None, &t, 600).unwrap();
        socks.push((a, b, id, t));
    }
    assert_eq!(ring.pending_sqes(), 40);
    let enters = ring.stats().enters;
    ring.submit().unwrap();
    let mut disabled = 0;
    {
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::GsoDisabled {
                    errno: libc::EINVAL,
                    resent: true,
                    ..
                } => disabled += 1,
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    assert_eq!(disabled, 40);
    // 320 plain datagrams through a 128-entry queue.
    assert_eq!(ring.stats().enters - enters, 4);
    for (_, b, id, t) in &socks {
        assert!(!ring.gso_enabled(*id));
        expect_train(b, t, 600, "refused train");
        expect_nothing(b, "peer");
    }
    let st = ring.stats();
    assert_eq!((st.gso_fallbacks, st.gso_refused), (40, 40));
}
