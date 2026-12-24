//! The invariant the ring's send memory rests on: a send SQE carrying
//! `MSG_DONTWAIT` is finished by the kernel inside the `io_uring_enter`
//! that submits it. When the socket's send buffer is full it fails with
//! `EAGAIN` there and then; it is never parked to be retried later (which
//! would read the send arena after the ring has reused it, and would
//! transmit late).
//!
//! Loopback never fills a send buffer (the packet is handed to the receiver
//! synchronously), so this test sends to an on-link address that nobody
//! answers ARP for: the kernel holds those packets, still charged to the
//! socket, until neighbour resolution gives up about three seconds later.
//!
//! Skips (and passes) when io_uring is unavailable, when the machine has
//! only a loopback interface, or when the chosen address does answer.
#![cfg(target_os = "linux")]

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use wavey_rt_mio::uring::{self, Config, Event, Ring};

/// `Udp: OutDatagrams` of this network namespace.
fn udp_out_datagrams() -> u64 {
    let snmp = std::fs::read_to_string("/proc/net/snmp").unwrap();
    let mut lines = snmp.lines().filter(|l| l.starts_with("Udp:"));
    let (names, values) = (lines.next().unwrap(), lines.next().unwrap());
    let col = names
        .split_whitespace()
        .position(|n| n == "OutDatagrams")
        .unwrap();
    values.split_whitespace().nth(col).unwrap().parse().unwrap()
}

#[test]
fn full_send_buffer_fails_at_submit_and_is_never_parked() {
    if let Err(e) = uring::probe() {
        eprintln!("SKIP: {e}");
        return;
    }
    // Which local address routes off-host?
    let scout = UdpSocket::bind("0.0.0.0:0").unwrap();
    let local = match scout
        .connect("192.0.2.1:9")
        .and_then(|()| scout.local_addr())
    {
        Ok(SocketAddr::V4(a)) if !a.ip().is_loopback() => *a.ip(),
        other => {
            eprintln!("SKIP: no non-loopback IPv4 route ({other:?})");
            return;
        }
    };
    // A neighbour in the same /24 that (we hope) does not exist.
    let o = local.octets();
    let last = if o[3] == 250 { 251 } else { 250 };
    let hole = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(o[0], o[1], o[2], last)), 9);

    let sock = UdpSocket::bind((local, 0)).unwrap();
    let tiny: libc::c_int = 1; // the kernel raises this to its minimum
    // SAFETY: plain setsockopt with a live int.
    let rc = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const tiny).cast(),
            4,
        )
    };
    assert_eq!(rc, 0);

    let mut ring = Ring::new(&Config::default()).unwrap();
    let id = ring.register_socket(&sock, 1).unwrap();
    const N: u64 = 48;
    let payload = [0x5au8; 1400];
    for i in 0..N {
        // Mix plain sends and GSO trains: both must obey the invariant.
        if i % 4 == 3 {
            ring.push_send_gso(id, Some(hole), &payload, 700).unwrap();
        } else {
            ring.push_send_to(id, hole, &payload).unwrap();
        }
    }
    let out0 = udp_out_datagrams();
    let ready = ring.submit().unwrap();
    let out1 = udp_out_datagrams();

    let mut eagain = 0u64;
    let mut other = Vec::new();
    {
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::SendError {
                    errno: libc::EAGAIN,
                    bytes: 1400,
                    token: 1,
                    ..
                } => eagain += 1,
                ev => other.push(format!("{ev:?}")),
            }
        }
    }
    assert!(other.is_empty(), "unexpected completions: {other:?}");
    if eagain == 0 {
        eprintln!("SKIP: {hole} took every datagram (it exists, or the send buffer is large)");
        return;
    }
    let accepted = N - eagain;
    eprintln!("{N} sends to {hole}: {accepted} accepted, {eagain} EAGAIN at submit");
    // Every send was decided inside the one enter: the failures are all in
    // the completion queue already, and the rest were handed to the stack.
    assert_eq!(ready as u64, eagain);
    assert!((1..N).contains(&accepted));
    // A GSO train counts once per segment in the kernel's counter.
    assert!(out1 - out0 >= accepted, "accepted sends were transmitted now");
    assert_eq!(ring.stats().sqes, N);
    assert_eq!(ring.pending_sqes(), 0);

    // Wait out neighbour resolution (about 3 s), entering the ring so that
    // any parked request would get to run. Nothing may be sent late and no
    // further completion may appear.
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(4500) {
        let n = ring
            .submit_and_wait(1, Some(Duration::from_millis(100)))
            .unwrap();
        assert_eq!(n, 0, "late completion: {:?}", ring.completions().next());
    }
    assert_eq!(
        udp_out_datagrams(),
        out1,
        "a send was parked and transmitted late"
    );
    // The buffer has drained by now: the socket sends again.
    ring.push_send_to(id, hole, &payload).unwrap();
    assert_eq!(ring.submit().unwrap(), 0);
    assert_eq!(udp_out_datagrams(), out1 + 1);
}
