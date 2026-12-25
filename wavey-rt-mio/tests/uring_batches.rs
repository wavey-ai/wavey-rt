//! Sends that wait together leave in one `sendmmsg`
//! (`Ring::set_send_batches`): nobody can tell from what arrives or from what
//! is reported.
//!
//! Like `uring_loopback.rs`, every test prints `SKIP` and passes where the
//! probe says io_uring is unavailable.
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::Duration;

use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::uring::{self, Config, Event, Ring};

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
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s
}

fn to(s: &UdpSocket) -> Option<SocketAddr> {
    Some(s.local_addr().unwrap())
}

/// The next datagram on `s` is `want`.
fn expect(s: &UdpSocket, want: &[u8], what: &str) {
    let mut buf = [0u8; 4096];
    let n = s.recv(&mut buf).unwrap_or_else(|e| panic!("{what}: {e}"));
    assert_eq!(&buf[..n], want, "{what}");
}

fn expect_nothing(s: &UdpSocket) {
    s.set_nonblocking(true).unwrap();
    assert!(s.recv(&mut [0u8; 4096]).is_err(), "one datagram too many");
    s.set_nonblocking(false).unwrap();
}

/// (tag, errno, address, sent again) of every report.
type Reports = Vec<(u16, i32, Option<SocketAddr>, bool)>;

fn reports(ring: &mut Ring) -> Reports {
    let mut out = Vec::new();
    let mut cq = ring.completions();
    while let Some(ev) = cq.next() {
        out.push(match ev {
            Event::SendError { errno, tag, .. } => (tag, errno, None, false),
            Event::GsoRefused {
                errno,
                tag,
                addr,
                resent,
                ..
            } => (tag, errno, addr, resent),
            ev => panic!("unexpected {ev:?}"),
        });
    }
    out
}

/// Trains and single datagrams to several peers, more of them than one call
/// takes and in numbers that move round a small queue: all arrive, in order,
/// and the ring is entered for none of them.
#[test]
fn sends_that_wait_together_leave_in_few_calls_and_in_order() {
    let cfg = Config {
        sq_entries: 128,
        ..Config::default()
    };
    let Some(mut ring) = ring_with(&cfg) else {
        return;
    };
    let sock = udp();
    let peers = [udp(), udp(), udp()];
    let id = ring.register_socket(&sock, 7).unwrap();
    ring.submit().unwrap();
    let before = ring.stats();
    let (mut calls, mut sends) = (0, 0);
    for (round, n) in [2usize, 3, 63, 64, 65, 100, 128, 7, 127]
        .into_iter()
        .enumerate()
    {
        for k in 0..n {
            let peer = &peers[k % 3];
            let mark = [round as u8, k as u8];
            if k % 5 == 1 {
                let train = [&mark[..], &[1; 98], &mark, &[2; 98], &mark, &[3; 9]].concat();
                ring.push_send_gso(id, to(peer), &train, 100).unwrap();
            } else {
                ring.push_send_to(id, to(peer).unwrap(), &mark).unwrap();
            }
        }
        assert_eq!(ring.pending_sqes(), n);
        assert_eq!(
            ring.submit().unwrap(),
            0,
            "successful sends leave no completion"
        );
        assert_eq!(ring.pending_sqes(), 0);
        // (Nothing waits here, so a single one that is left over is a call too.)
        calls += n.div_ceil(64) as u64;
        sends += n as u64;
        assert_eq!(ring.send_batches(), calls, "{n} sends");
        for k in 0..n {
            let mark = [round as u8, k as u8];
            let what = format!("round {round}, send {k}");
            if k % 5 == 1 {
                for tail in [&[1u8; 98][..], &[2; 98], &[3; 9]] {
                    expect(&peers[k % 3], &[&mark, tail].concat(), &what);
                }
            } else {
                expect(&peers[k % 3], &mark, &what);
            }
        }
    }
    let after = ring.stats();
    assert_eq!(after.sends - before.sends, sends);
    assert_eq!(after.sqes - before.sqes, sends);
    assert_eq!(after.enters - before.enters, 0);
    peers.iter().for_each(expect_nothing);
}

/// One send alone before a wait, sends on a connected socket and a ring told
/// not to: no `sendmmsg`.
#[test]
fn what_is_not_a_batch_goes_through_the_ring() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let (sock, peer, connected) = (udp(), udp(), udp());
    connected.connect(peer.local_addr().unwrap()).unwrap();
    let id = ring.register_socket(&sock, 1).unwrap();
    let con = ring.register_socket(&connected, 2).unwrap();
    let wait = std::time::Duration::from_millis(1);
    ring.push_send_to(id, to(&peer).unwrap(), b"alone").unwrap();
    let enters = ring.stats().enters;
    ring.submit_and_wait(1, Some(wait)).unwrap();
    expect(&peer, b"alone", "one send that rides on a wait");
    assert_eq!(ring.stats().enters - enters, 1);
    for i in 0..9u8 {
        ring.push_send(con, &[i]).unwrap();
    }
    ring.submit().unwrap();
    (0..9u8).for_each(|i| expect(&peer, &[i], "connected"));
    assert_eq!(ring.send_batches(), 0);

    ring.set_send_batches(false);
    for on in [false, true] {
        ring.set_send_batches(on);
        for i in 0..9u8 {
            ring.push_send_to(id, to(&peer).unwrap(), &[i]).unwrap();
        }
        let enters = ring.stats().enters;
        ring.submit().unwrap();
        (0..9u8).for_each(|i| expect(&peer, &[i], "named"));
        assert_eq!(ring.send_batches(), u64::from(on));
        assert_eq!(ring.stats().enters - enters, u64::from(!on));
    }
    // Alone and with no wait to ride on: one call, and no enter.
    let before = (ring.stats().enters, ring.send_batches());
    ring.push_send_to(id, to(&peer).unwrap(), b"at once")
        .unwrap();
    ring.submit().unwrap();
    expect(&peer, b"at once", "one send and no wait");
    let after = (ring.stats().enters, ring.send_batches());
    assert_eq!(after, (before.0, before.1 + 1));
    // Fixed files have no descriptor to name in the call.
    let cfg = Config {
        fixed_files: true,
        ..Config::default()
    };
    let mut ring = Ring::new(&cfg).unwrap();
    if ring.fixed_files() {
        let id = ring.register_socket(&sock, 1).unwrap();
        for i in 0..9u8 {
            ring.push_send_to(id, to(&peer).unwrap(), &[i]).unwrap();
        }
        ring.submit().unwrap();
        (0..9u8).for_each(|i| expect(&peer, &[i], "fixed file"));
        assert_eq!(ring.send_batches(), 0);
    }
}

/// A send the kernel refuses in the middle of a batch costs only itself, and
/// is reported as it is without batches: same order, tag, error and address,
/// and a refused train goes again as plain datagrams.
#[test]
fn refusals_in_a_batch_are_reported_as_ever() {
    let mut seen: Vec<Reports> = Vec::new();
    for on in [false, true] {
        let cfg = Config {
            sq_entries: 64,
            ..Config::default()
        };
        let Some(mut ring) = ring_with(&cfg) else {
            return;
        };
        ring.set_send_batches(on);
        let sock = udp();
        let peer = udp();
        let id = ring.register_socket(&sock, 1).unwrap();
        let nowhere = SocketAddr::from(([127, 0, 0, 1], 0)); // no such port
        let mut all = Reports::new();
        // (The queue is not at its start in the later rounds.)
        for bad in [0usize, 1, 11, 28, 29] {
            for k in 0..30usize {
                ring.set_send_tag((bad * 100 + k) as u16);
                let addr = if k == bad {
                    nowhere
                } else {
                    to(&peer).unwrap()
                };
                ring.push_send_to(id, addr, &[bad as u8, k as u8]).unwrap();
            }
            let ready = ring.submit().unwrap();
            assert_eq!(ready, 1, "refused: {bad}");
            all.extend(reports(&mut ring));
            for k in (0..30).filter(|&k| k != bad) {
                expect(&peer, &[bad as u8, k as u8], "the others");
            }
        }
        // The socket refuses every train and sends plain datagrams.
        let v: libc::c_int = 1;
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
        for k in 0..8u8 {
            ring.set_send_tag(900 + u16::from(k));
            if k % 4 == 3 {
                let train = [[k; 50], [k + 100; 50]].concat();
                ring.push_send_gso(id, to(&peer), &train, 50).unwrap();
            } else {
                ring.push_send_to(id, to(&peer).unwrap(), &[k]).unwrap();
            }
        }
        ring.submit().unwrap();
        let refused = reports(&mut ring);
        assert_eq!(refused.len(), 2, "{refused:?}");
        assert!(refused
            .iter()
            .all(|r| r.1 == libc::EINVAL && r.3 && r.2 == to(&peer)));
        assert_eq!(ring.stats().gso_refused, 2);
        // The addresses are other ones in each pass.
        all.extend(
            refused
                .into_iter()
                .map(|(tag, errno, _, again)| (tag, errno, None, again)),
        );
        let mut got: Vec<Vec<u8>> = Vec::new();
        for _ in 0..6 + 4 {
            let mut buf = [0u8; 100];
            let n = peer.recv(&mut buf).unwrap();
            got.push(buf[..n].to_vec());
        }
        // (A train that goes again comes behind the rest.)
        got.sort();
        let mut want: Vec<Vec<u8>> = [0, 1, 2, 4, 5, 6].map(|k| vec![k]).to_vec();
        want.extend([3u8, 7, 103, 107].map(|k| vec![k; 50]));
        want.sort();
        assert_eq!(got, want);
        expect_nothing(&peer);
        assert_eq!(ring.send_batches() > 0, on);
        assert_eq!(ring.pending_sqes(), 0);
        seen.push(all);
    }
    assert_eq!(seen[0], seen[1]);
}

/// Two sockets take turns: each run of one socket's sends is a batch if it is
/// long enough, and every datagram leaves by the socket it was given to.
#[test]
fn a_batch_ends_where_the_socket_changes() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let (a, b, peer) = (udp(), udp(), udp());
    let ids = [&a, &b].map(|s| ring.register_socket(s, 0).unwrap());
    let from = [&a, &b].map(|s| s.local_addr().unwrap());
    for runs in [[4usize, 4, 4], [1, 1, 1], [5, 1, 5], [1, 7, 2]] {
        for (r, &n) in runs.iter().enumerate() {
            for k in 0..n {
                ring.push_send_to(ids[r % 2], to(&peer).unwrap(), &[r as u8, k as u8])
                    .unwrap();
            }
        }
        assert_eq!(ring.submit().unwrap(), 0);
        for (r, &n) in runs.iter().enumerate() {
            for k in 0..n {
                let mut buf = [0u8; 8];
                let (len, src) = peer.recv_from(&mut buf).unwrap();
                assert_eq!((&buf[..len], src), (&[r as u8, k as u8][..], from[r % 2]));
            }
        }
    }
}

/// Receives armed behind the sends of the same submit are armed by it, and
/// what arrives meanwhile is there afterwards.
#[test]
fn what_is_queued_behind_a_batch_is_submitted_too() {
    let Some(mut ring) = ring_with(&Config::default()) else {
        return;
    };
    let sock = udp();
    let id = ring.register_socket(&sock, 5).unwrap();
    for i in 0..6u8 {
        // To itself.
        ring.push_send_to(id, to(&sock).unwrap(), &[i]).unwrap();
    }
    ring.arm_recv_from(id).unwrap();
    let mut got = Vec::new();
    for _ in 0..100 {
        ring.submit_and_wait(1, Some(Duration::from_millis(50)))
            .unwrap();
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::Recv { data, addr, .. } => {
                    assert_eq!(addr, to(&sock));
                    got.extend_from_slice(data);
                }
                ev => panic!("unexpected {ev:?}"),
            }
        }
        if got.len() == 6 {
            break;
        }
    }
    assert_eq!(got, [0, 1, 2, 3, 4, 5]);
    assert_eq!(ring.send_batches(), 1);
}

/// More bytes than the ring has memory for, by a loop that only sends and
/// never waits: what has left makes room.
#[test]
fn a_loop_that_never_waits_gets_its_memory_back() {
    let cfg = Config {
        send_arena_bytes: 64 << 10,
        send_slots: 16,
        ..Config::default()
    };
    for on in [false, true] {
        let Some(mut ring) = ring_with(&cfg) else {
            return;
        };
        ring.set_send_batches(on);
        let (sock, peer) = (udp(), udp());
        let id = ring.register_socket(&sock, 0).unwrap();
        for round in 0..200u8 {
            for k in 0..3 {
                ring.push_send_to(id, to(&peer).unwrap(), &[k; 1200])
                    .unwrap_or_else(|e| panic!("round {round}, batches {on}: {e:?}"));
            }
            ring.push_send_gso(id, to(&peer), &[round; 1200], 600)
                .unwrap_or_else(|e| panic!("round {round}, batches {on}: {e:?}"));
            assert_eq!(ring.submit().unwrap(), 0);
            for k in 0..3 {
                expect(&peer, &[k; 1200], "a datagram");
            }
            expect(&peer, &[round; 600], "half a train");
            expect(&peer, &[round; 600], "the other half");
        }
        assert_eq!(ring.send_batches(), if on { 200 } else { 0 });
    }
}

/// The error that an earlier datagram met with ends the next send of a socket
/// that is connected or has asked for such errors, and is reported with it:
/// with batches as without them.
#[test]
fn an_error_that_comes_late_is_reported() {
    for on in [false, true] {
        for case in [
            "IP_RECVERR",
            "connected",
            "connected, named",
            "connected, trains",
            "connected late, trains",
        ] {
            let Some(mut ring) = ring_with(&Config::default()) else {
                return;
            };
            ring.set_send_batches(on);
            let (sock, peer) = (udp(), udp());
            let gone = to(&udp()).unwrap();
            if case == "IP_RECVERR" {
                let on: libc::c_int = 1;
                // SAFETY: plain setsockopt with a live int.
                let rc = unsafe {
                    let value = (&raw const on).cast();
                    libc::setsockopt(sock.as_raw_fd(), libc::SOL_IP, libc::IP_RECVERR, value, 4)
                };
                assert_eq!(rc, 0);
            } else if !case.contains("late") {
                sock.connect(gone).unwrap();
            }
            let id = ring.register_socket(&sock, 0).unwrap();
            // (Whoever connects it later has the reports of what goes to the
            // connected peer: a send without a name is never in a batch.)
            sock.connect(gone).ok().filter(|()| case != "IP_RECVERR");
            sock.send(b"gone").unwrap();
            let mut poll = libc::pollfd {
                fd: sock.as_raw_fd(),
                events: 0,
                revents: 0,
            };
            // SAFETY: `poll` is one live entry.
            let rc = unsafe { libc::poll(&raw mut poll, 1, 5000) };
            assert_eq!((rc, poll.revents), (1, libc::POLLERR), "{case}");
            for k in 0..4u8 {
                ring.set_send_tag(10 + u16::from(k));
                match case {
                    "connected" => ring.push_send(id, &[k]),
                    c if c.ends_with("trains") => ring.push_send_gso(id, None, &[k; 300], 100),
                    _ => ring.push_send_to(id, to(&peer).unwrap(), &[k]),
                }
                .unwrap();
            }
            ring.submit().unwrap();
            let seen = reports(&mut ring);
            let what = format!("{case}, batches {on}: {seen:?}");
            assert_eq!(
                seen.first(),
                Some(&(10, libc::ECONNREFUSED, None, false)),
                "{what}"
            );
            assert_eq!(ring.send_batches(), 0, "{what}");
            if matches!(case, "IP_RECVERR" | "connected, named") {
                // Those behind it reach somebody.
                assert_eq!(seen.len(), 1, "{what}");
                (1..4u8).for_each(|k| expect(&peer, &[k], &what));
                expect_nothing(&peer);
            }
        }
    }
}
