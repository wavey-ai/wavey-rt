//! Randomised model check of the `io_uring` datapath: sockets come and go
//! (with sends still queued, receives armed or not), datagrams and GSO
//! trains flow both ways through small queues, completions are taken a few
//! at a time. The invariants:
//!
//! * a peer receives exactly what was queued for it, byte for byte and in
//!   order: nothing lost (also not what was queued on a socket that then
//!   left), altered, reordered or delivered to someone else. Two of the
//!   sockets refuse GSO
//!   (`SO_NO_CHECK`): their trains are re-sent as plain datagrams, which
//!   may leave after later sends of the same batch, so for them the order
//!   is not checked, only that everything arrives exactly once;
//! * a datagram is only delivered for a live handle, with that socket's
//!   token and the bytes its peer sent (half of the peers send trains, to
//!   sockets that take them whole);
//! * a handle is refused from the moment of deregistration;
//! * nothing panics, hangs or reports a receive error.
//!
//! The operations follow the seed; the kernel's timing can still shift
//! when a slot comes free. Skips (and passes) where io_uring is
//! unavailable.
#![cfg(target_os = "linux")]

use std::collections::VecDeque;
use std::net::UdpSocket;
use std::os::fd::AsRawFd;
use std::time::Duration;

use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::uring::{self, BufferMode, Config, Event, Ring, SockId};

fn udp() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").unwrap()
}

fn pair() -> (UdpSocket, UdpSocket) {
    let (a, b) = (udp(), udp());
    a.connect(b.local_addr().unwrap()).unwrap();
    b.connect(a.local_addr().unwrap()).unwrap();
    (a, b)
}

struct Slot {
    peer: UdpSocket,
    local: UdpSocket,
    id: Option<SockId>,
    token: u64,
    connected: bool,
    /// The kernel refuses `UDP_SEGMENT` on this socket.
    no_gso: bool,
    /// Receives what the kernel joined, and its peer sends trains.
    trains: bool,
    /// What was queued for the peer and not yet seen there, oldest first.
    expect_at_peer: VecDeque<Vec<u8>>,
}

#[derive(Default, Debug)]
struct Tally {
    sent: u64,
    backpressure: u64,
    table_full: u64,
    recvs: u64,
    send_errors: u64,
    gso_events: u64,
    joins: u64,
    leaves: u64,
    leaves_with_queue: u64,
}

/// Fewer slots than sockets that want one: joins wait for leaves.
const MAX_SOCKETS: usize = 10;

fn fuzz(seed: u64, cfg: Config, iters: usize) {
    const N: usize = 12;
    let mut ring = Ring::new(&cfg).unwrap();
    // Few, so that they run out.
    ring.set_train_buffers(4, [80 << 10, 0][(seed % 2) as usize]);
    let mut slots: Vec<Slot> = (0..N)
        .map(|i| {
            let connected = i % 2 == 0;
            let (local, peer) = if connected { pair() } else { (udp(), udp()) };
            peer.set_nonblocking(true).unwrap();
            let no_gso = i % 6 == 4;
            if no_gso {
                let one: libc::c_int = 1;
                // SAFETY: plain setsockopt with a live int.
                let rc = unsafe {
                    libc::setsockopt(
                        local.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_NO_CHECK,
                        (&raw const one).cast(),
                        4,
                    )
                };
                assert_eq!(rc, 0);
            }
            Slot {
                peer,
                local,
                id: None,
                token: 0,
                connected,
                no_gso,
                trains: i % 4 >= 2,
                expect_at_peer: VecDeque::new(),
            }
        })
        .collect();
    let mut x = seed | 1;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut next_token = 1000u64;
    let mut t = Tally::default();
    let mut buf = vec![0u8; 70_000];
    for it in 0..iters {
        let i = (rnd() % N as u64) as usize;
        let op = rnd() % 100;
        let live = slots.iter().filter(|s| s.id.is_some()).count();
        let s = &mut slots[i];
        match op {
            // Join.
            0..=9 => {
                if s.id.is_none() {
                    next_token += 1;
                    match ring.register_socket(&s.local, next_token) {
                        Ok(id) => {
                            s.token = next_token;
                            if rnd() % 4 != 0 {
                                if s.trains {
                                    ring.arm_recv_trains(id, &s.local).unwrap();
                                } else if s.connected {
                                    ring.arm_recv(id).unwrap();
                                } else {
                                    ring.arm_recv_from(id).unwrap();
                                }
                            }
                            s.id = Some(id);
                            t.joins += 1;
                        }
                        Err(e) => {
                            // Full: for good while ten sockets are live,
                            // for now while sockets that left hold slots.
                            let want = if live == MAX_SOCKETS {
                                std::io::ErrorKind::OutOfMemory
                            } else {
                                std::io::ErrorKind::WouldBlock
                            };
                            assert_eq!(e.kind(), want, "{e} with {live} live");
                            t.table_full += 1;
                        }
                    }
                }
            }
            // Leave, with whatever is queued.
            10..=14 => {
                if let Some(id) = s.id.take() {
                    t.leaves += 1;
                    t.leaves_with_queue += (ring.pending_sqes() > 0) as u64;
                    ring.deregister_socket(id).unwrap();
                    assert!(ring.push_send(id, b"x").is_err());
                    assert!(ring.deregister_socket(id).is_err());
                }
            }
            // Send a datagram or a train to the peer.
            15..=54 => {
                if let Some(id) = s.id {
                    let gso = rnd() % 2 == 0;
                    let seg = 1 + (rnd() % 1400) as usize;
                    let nseg = 1 + (rnd() % 10) as usize;
                    let len = if gso {
                        seg * (nseg - 1) + 1 + (rnd() as usize % seg)
                    } else {
                        (rnd() % 1400) as usize + 16
                    };
                    let mut data = vec![0u8; len];
                    for (k, b) in data.iter_mut().enumerate() {
                        *b = (i as u8)
                            .wrapping_mul(31)
                            .wrapping_add(k as u8)
                            .wrapping_add(it as u8);
                    }
                    let dst = (!s.connected).then(|| s.peer.local_addr().unwrap());
                    let r = if gso {
                        ring.push_send_gso(id, dst, &data, seg)
                    } else if let Some(d) = dst {
                        ring.push_send_to(id, d, &data)
                    } else {
                        ring.push_send(id, &data)
                    };
                    match r {
                        Ok(()) => {
                            t.sent += 1;
                            if gso {
                                for c in data.chunks(seg) {
                                    s.expect_at_peer.push_back(c.to_vec());
                                }
                            } else {
                                s.expect_at_peer.push_back(data);
                            }
                        }
                        Err(e) => {
                            assert!(e.is_backpressure(), "{e:?} len={len} seg={seg}");
                            t.backpressure += 1;
                            ring.submit().unwrap();
                        }
                    }
                }
            }
            // The peer sends to the ring's socket.
            55..=74 => {
                let len = (rnd() % 1500) as usize + 9;
                let mut d = vec![i as u8; len];
                d[..8].copy_from_slice(&(i as u64).to_le_bytes());
                if s.trains {
                    d = d.repeat((rnd() % 40) as usize + 1);
                    let seg = len as libc::c_int;
                    // SAFETY: plain setsockopt with a live int.
                    let rc = unsafe {
                        let (level, name) = (libc::SOL_UDP, 103);
                        libc::setsockopt(s.peer.as_raw_fd(), level, name, (&raw const seg).cast(), 4)
                    };
                    assert_eq!(rc, 0);
                }
                let _ = if s.connected {
                    s.peer.send(&d)
                } else {
                    s.peer.send_to(&d, s.local.local_addr().unwrap())
                };
            }
            // A turn of the loop.
            75..=89 => {
                let min = (rnd() % 2) as u32;
                ring.submit_and_wait(min, Some(Duration::from_micros(rnd() % 50)))
                    .unwrap();
            }
            _ => {}
        }
        if op >= 60 {
            // Take completions, sometimes only the first two.
            let partial = rnd() % 8 == 0;
            let mut cq = ring.completions();
            let mut n = 0;
            while let Some(ev) = cq.next() {
                n += 1;
                match ev {
                    Event::Recv {
                        sock,
                        token,
                        data,
                        addr,
                        ..
                    } => {
                        t.recvs += 1;
                        let si = slots
                            .iter()
                            .position(|s| s.id == Some(sock))
                            .unwrap_or_else(|| {
                                panic!("datagram for a dead handle {sock:?}, token {token}")
                            });
                        let sl = &slots[si];
                        assert_eq!(sl.token, token);
                        assert!(data.len() >= 9);
                        assert_eq!(
                            u64::from_le_bytes(data[..8].try_into().unwrap()),
                            si as u64,
                            "datagram of another socket"
                        );
                        assert!(data[8..].iter().all(|b| *b == si as u8), "payload");
                        assert_eq!(addr.is_some(), !sl.connected || sl.trains);
                        data.fill(0xee); // ours to scribble on
                    }
                    Event::SendError { .. } => t.send_errors += 1,
                    Event::GsoDisabled { .. } | Event::GsoRefused { .. } => t.gso_events += 1,
                    Event::RecvError { errno, .. } => panic!("RecvError {errno}"),
                    Event::Wake => {}
                }
                if partial && n == 2 {
                    break;
                }
            }
        }
        // The peers check what reached them (often enough that their
        // receive buffers cannot overflow in between).
        if it % 4 == 0 || it == iters - 1 {
            if it == iters - 1 {
                ring.submit().unwrap();
            }
            for (pi, s) in slots.iter_mut().enumerate() {
                while let Ok(n) = s.peer.recv(&mut buf) {
                    if s.no_gso {
                        // Any order, exactly once.
                        let at = s
                            .expect_at_peer
                            .iter()
                            .position(|want| want[..] == buf[..n])
                            .unwrap_or_else(|| {
                                panic!("peer {pi}: unexpected datagram of {n} bytes at {it}")
                            });
                        s.expect_at_peer.remove(at);
                        continue;
                    }
                    // The next one queued, nothing lost before it.
                    let Some(want) = s.expect_at_peer.pop_front() else {
                        panic!("peer {pi}: unexpected datagram of {n} bytes at {it}");
                    };
                    assert!(
                        want[..] == buf[..n],
                        "peer {pi} at {it}: got {n} bytes, the next queued has {} \
                         (lost, reordered or another socket's)",
                        want.len()
                    );
                }
            }
        }
    }
    // Loopback hands every datagram to its receiver inside the send (the
    // peers are read often enough to have room), so no send fails and
    // whatever was queued has arrived, also what was queued on a socket
    // that left before the next submit.
    let waiting: usize = slots.iter().map(|s| s.expect_at_peer.len()).sum();
    assert_eq!(waiting, 0, "seed {seed:#x}: datagrams never arrived, {t:?}");
    assert_eq!(t.send_errors, 0, "seed {seed:#x}: {t:?}");
    eprintln!("fuzz seed={seed:#x}: {t:?} {:?} {:?}", ring.stats(), ring.trains());
}

#[test]
fn random_joins_leaves_sends_and_receives() {
    if let Err(e) = uring::probe() {
        eprintln!("SKIP: {e}");
        return;
    }
    let small = Config {
        sq_entries: 128,
        cq_entries: 128,
        recv_buffers: 8,
        recv_buffer_len: 2048,
        send_arena_bytes: 16 << 10,
        send_slots: 4,
        max_sockets: MAX_SOCKETS as u32,
        ..Config::default()
    };
    for seed in 1..=3u64 {
        fuzz(
            seed.wrapping_mul(0x9e37_79b9_7f4a_7c15),
            small.clone(),
            40_000,
        );
        fuzz(
            seed * 0x0123_4567,
            Config {
                fixed_files: true,
                registered_ring_fd: true,
                ..small.clone()
            },
            20_000,
        );
        fuzz(
            seed * 0x0765_4321,
            Config {
                buffer_mode: BufferMode::Legacy,
                defer_taskrun: false,
                ..small.clone()
            },
            20_000,
        );
    }
}
