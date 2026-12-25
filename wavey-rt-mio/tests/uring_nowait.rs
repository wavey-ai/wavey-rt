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
//! no route from a private IPv4 address (a guess at an unused address of a
//! public network would send to a stranger), or when the kernel says that
//! the chosen address does answer.
#![cfg(target_os = "linux")]

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::uring::{self, Config, Event, Ring};

// The two measures below are this socket's own. (The kernel's counters of
// datagrams are the whole machine's, and other tests send too.)

/// Bytes of memory the datagrams take that `sock` has sent and the network
/// stack still holds, as it does for a neighbour nobody has resolved yet.
fn held(sock: &UdpSocket) -> i32 {
    let mut bytes: libc::c_int = -1;
    // SAFETY: `TIOCOUTQ` writes one int, to a live one.
    let rc = unsafe { libc::ioctl(sock.as_raw_fd(), libc::TIOCOUTQ, &raw mut bytes) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    bytes
}

/// From here on the kernel numbers the socket's sends, from 0.
fn number_sends(sock: &UdpSocket) {
    let flags: libc::c_uint = libc::SOF_TIMESTAMPING_TX_SOFTWARE
        | libc::SOF_TIMESTAMPING_SOFTWARE
        | libc::SOF_TIMESTAMPING_OPT_ID
        | libc::SOF_TIMESTAMPING_OPT_TSONLY;
    // SAFETY: plain setsockopt with a live int.
    let rc = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_TIMESTAMPING,
            (&raw const flags).cast(),
            4,
        )
    };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
}

/// How many sends there have been since [`number_sends`]: the number of one
/// more, to the socket's own address. (It leaves through loopback, which
/// reports it in the error queue at once; sends to the unresolved neighbour
/// never get as far as a device and are not reported.)
fn sends_since(sock: &UdpSocket) -> u32 {
    sock.send_to(&[0], sock.local_addr().unwrap()).unwrap();
    let t0 = Instant::now();
    loop {
        let mut control = [0u64; 64];
        // SAFETY: an all-zero msghdr is valid; `control` outlives the call
        // and the walk over it.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = std::mem::size_of_val(&control) as _;
            if libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_ERRQUEUE) >= 0 {
                let mut c = libc::CMSG_FIRSTHDR(&msg);
                while !c.is_null() {
                    if (*c).cmsg_level == libc::SOL_IP && (*c).cmsg_type == libc::IP_RECVERR {
                        let e: libc::sock_extended_err =
                            std::ptr::read_unaligned(libc::CMSG_DATA(c).cast());
                        return e.ee_data;
                    }
                    c = libc::CMSG_NXTHDR(&msg, c);
                }
            }
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "no report of a send");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Whether the kernel's neighbour table says that nobody has answered for
/// `host` (yet). False as well where there is nothing to resolve: a device
/// without ARP has no such entries.
fn unanswered(host: Ipv4Addr) -> bool {
    let table = std::fs::read_to_string("/proc/thread-self/net/arp").unwrap();
    let host = host.to_string();
    // Columns: address, hardware type, flags (2: complete), ...
    table.lines().any(|line| {
        let mut columns = line.split_whitespace();
        columns.next() == Some(&host)
            && columns
                .nth(1)
                .and_then(|flags| u32::from_str_radix(flags.trim_start_matches("0x"), 16).ok())
                .is_some_and(|flags| flags & 2 == 0)
    })
}

/// How often this thread has given its core away itself.
fn sleeps() -> i64 {
    // SAFETY: plain data, for which zeros are valid; the call fills it in.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        assert_eq!(libc::getrusage(libc::RUSAGE_THREAD, &raw mut usage), 0);
        usage.ru_nvcsw as i64
    }
}

#[test]
fn full_send_buffer_fails_at_submit_and_is_never_parked() {
    full_send_buffer(true);
}

/// The same with a request for every send.
#[test]
fn full_send_buffer_fails_at_submit_without_batches_too() {
    full_send_buffer(false);
}

fn full_send_buffer(batches: bool) {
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
        // On a public network the address next door is a stranger's.
        Ok(SocketAddr::V4(a)) if a.ip().is_private() => *a.ip(),
        other => {
            eprintln!("SKIP: no IPv4 route from a private address ({other:?})");
            return;
        }
    };
    // A neighbour in the same /24 that (we hope) does not exist.
    let o = local.octets();
    let last = if o[3] == 250 { 251 } else { 250 };
    let nobody = Ipv4Addr::new(o[0], o[1], o[2], last);
    let hole = SocketAddr::new(IpAddr::V4(nobody), 9);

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
    ring.set_send_batches(batches);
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
    assert_eq!(held(&sock), 0);
    let before = sleeps();
    let ready = ring.submit().unwrap();
    let slept = sleeps() - before;
    let sent = held(&sock);
    number_sends(&sock);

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
    // (A send that waits for room gives the core away, however short it is.)
    assert_eq!(slept, 0, "the submit waited for room");
    if eagain == 0 {
        // The buffer cannot hold them all. So either somebody answers there
        // and they were soon gone, or most are parked: neither made nor
        // refused. The kernel knows which. (How long it holds what it has
        // does not tell: an earlier datagram to that address, from anybody,
        // makes it give up sooner.)
        let t0 = Instant::now();
        while unanswered(nobody) {
            let waited = t0.elapsed();
            assert!(waited < Duration::from_secs(2), "sends neither made nor refused");
            std::thread::sleep(Duration::from_millis(1));
        }
        eprintln!("SKIP: {hole} took every datagram (it exists)");
        return;
    }
    let accepted = N - eagain;
    eprintln!("{N} sends to {hole}: {accepted} accepted, {eagain} EAGAIN at submit");
    // Every send was decided inside the one enter: the failures are all in
    // the completion queue already, and the rest were handed to the stack.
    assert_eq!(ready as u64, eagain);
    assert!((1..N).contains(&accepted));
    let bytes = accepted as i32 * payload.len() as i32;
    assert!(sent >= bytes, "{sent} of {bytes} accepted bytes were sent now");
    assert_eq!(ring.stats().sqes, N);
    assert_eq!(ring.send_batches() > 0, batches);
    assert_eq!(ring.pending_sqes(), 0);

    // Wait out neighbour resolution (about 3 s, then the kernel drops what
    // it holds) and a second more, entering the ring so that any parked
    // request would get to run. Nothing may be sent late and no further
    // completion may appear.
    let t0 = Instant::now();
    let mut room = None;
    while room.is_none_or(|t: Instant| t.elapsed() < Duration::from_secs(1)) {
        assert!(t0.elapsed() < Duration::from_secs(60), "still held: {}", held(&sock));
        let n = ring
            .submit_and_wait(1, Some(Duration::from_millis(100)))
            .unwrap();
        assert_eq!(n, 0, "late completion: {:?}", ring.completions().next());
        if held(&sock) < sent {
            room.get_or_insert_with(Instant::now);
        }
    }
    assert_eq!(sends_since(&sock), 0, "a send was parked and transmitted late");
    // The buffer has drained: the socket sends again.
    ring.push_send_to(id, hole, &payload).unwrap();
    assert_eq!(ring.submit().unwrap(), 0);
    assert!(held(&sock) >= payload.len() as i32);
    assert_eq!(sends_since(&sock), 2, "one send, and the one that counted before it");
}
