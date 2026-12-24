//! A broadcast through a socket whose send buffer fills.
//!
//! Loopback never refuses a datagram, so this needs a queueing discipline
//! that keeps datagrams charged to the sending socket: the test installs a
//! token bucket on `lo` for its duration. It therefore runs only on Linux,
//! only when `WAVEY_RT_TEST_TBF=1` is set, and wants `CAP_NET_ADMIN`, the
//! `tc` tool and a network namespace of its own (a container):
//!
//! ```text
//! docker run --rm --cap-add NET_ADMIN ... sh -c \
//!   'apt-get install -y iproute2 && WAVEY_RT_TEST_TBF=1 cargo test --release -p wavey-rt --test backpressure'
//! ```
//!
//! Without the variable the test reports that it was skipped and passes;
//! the same logic is covered without a kernel in the unit tests of
//! `wavey_rt` (`a_broadcast_resumes_in_the_pass_that_unblocks_the_socket`).

#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use wavey_rt::{Priority, Runtime, SessionConfig};

const SESSIONS: usize = 250;
const LEN: usize = 60_000;

fn tc(args: &[&str]) -> bool {
    Command::new("tc")
        .args(args)
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Removes the token bucket again, also when the test fails.
struct Qdisc;

impl Drop for Qdisc {
    fn drop(&mut self) {
        tc(&["qdisc", "del", "dev", "lo", "root"]);
    }
}

/// Gives the socket of this process that is bound to `addr` a send buffer
/// of `bytes`. The runtime asks for 32 MiB: where the operator's
/// `net.core.wmem_max` grants that, the whole broadcast fits and the socket
/// never fills, so the test would depend on the host's settings.
fn limit_send_buffer(addr: SocketAddr, bytes: usize) {
    let mut found = 0;
    for fd in 3..1_024 {
        // SAFETY: the descriptor is only borrowed for the calls below, by
        // the only test of this process; one that is not open or not a
        // socket makes them fail, and nothing closes descriptors meanwhile.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let sock = socket2::SockRef::from(&fd);
        if sock.local_addr().ok().and_then(|a| a.as_socket()) == Some(addr) {
            sock.set_send_buffer_size(bytes).unwrap();
            found += 1;
        }
    }
    assert_eq!(found, 1, "sockets bound to {addr}");
}

/// 250 sessions x 60 KB through 400 Mbit/s take about 0.3 s, and the
/// shard's socket is refused datagrams (`EAGAIN`) dozens of times on the
/// way. Each time, once the kernel takes datagrams again the next slice of
/// the broadcast must follow at once. Before the fix the shard slept until
/// the next session timer instead, about 65 ms, nine times per broadcast:
/// silences of 57-73 ms at the sink and 0.6 s for the whole fan-out.
#[test]
fn a_blocked_socket_does_not_stall_a_broadcast() {
    if std::env::var("WAVEY_RT_TEST_TBF").as_deref() != Ok("1") {
        eprintln!("skipped: set WAVEY_RT_TEST_TBF=1 (Linux, CAP_NET_ADMIN, own network namespace)");
        return;
    }
    tc(&["qdisc", "del", "dev", "lo", "root"]);
    assert!(
        tc(&[
            "qdisc", "add", "dev", "lo", "root", "tbf", "rate", "400mbit", "burst", "1mb",
            "limit", "256mb"
        ]),
        "could not install the token bucket on lo (tc missing, or no CAP_NET_ADMIN)"
    );
    let _qdisc = Qdisc;

    // A sink that cannot drop: what it sees is what the runtime sent.
    let sock = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .unwrap();
    extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, val: *const i32, len: u32) -> i32;
    }
    let bytes: i32 = 256 * 1024 * 1024;
    // SAFETY: `bytes` is a live `int` of the length passed, and the
    // descriptor is open. SOL_SOCKET = 1, SO_RCVBUFFORCE = 33.
    let forced = unsafe { setsockopt(sock.as_raw_fd(), 1, 33, &bytes, 4) };
    assert_eq!(forced, 0, "SO_RCVBUFFORCE needs CAP_NET_ADMIN");
    sock.bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())
        .unwrap();
    let sock: UdpSocket = sock.into();
    sock.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
    let sink = sock.local_addr().unwrap();

    let epoch = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    // Source datagrams, silences of 30 ms and more between two datagrams,
    // and the arrival of the last source datagram, in microseconds.
    let stats = Arc::new([AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)]);
    let (t_stop, t_stats) = (stop.clone(), stats.clone());
    let reader = thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let mut last = None::<Instant>;
        let mut worst = Duration::ZERO;
        while !t_stop.load(Ordering::Relaxed) {
            let Ok(n) = sock.recv(&mut buf) else {
                continue;
            };
            // SourceData is packet type 0 (bits 3..6 of the first byte).
            if n < 24 || (buf[0] >> 3) & 7 != 0 {
                continue;
            }
            let now = Instant::now();
            if let Some(prev) = last {
                let gap = now - prev;
                worst = worst.max(gap);
                if gap >= Duration::from_millis(30) {
                    t_stats[1].fetch_add(1, Ordering::Relaxed);
                }
            }
            last = Some(now);
            t_stats[0].fetch_add(1, Ordering::Relaxed);
            t_stats[2].store((now - epoch).as_micros() as u64, Ordering::Relaxed);
        }
        worst
    });

    let rt = Runtime::bind("127.0.0.1:0".parse().unwrap(), 1).unwrap();
    // What a stock kernel grants (the kernel doubles the figure).
    limit_send_buffer(rt.local_addr(), 212_992);
    for i in 0..SESSIONS {
        let mut cfg = SessionConfig::broadcast_video(80_000);
        cfg.max_bw_bps = 4_000_000_000;
        cfg.ring_slots = 1_024;
        cfg.peer_conn_id = i as u32 + 1;
        rt.add_session(0, sink, cfg);
    }
    thread::sleep(Duration::from_millis(50));

    let frame: Arc<[u8]> = vec![9u8; LEN].into();
    let fragments = LEN.div_ceil(SessionConfig::broadcast_video(80_000).max_payload) as u64;
    let want = SESSIONS as u64 * fragments;
    let sent_at = epoch.elapsed();
    assert_eq!(rt.try_broadcast_frame(0, Priority::Ref, frame), 1);
    let deadline = Instant::now() + Duration::from_secs(60);
    while stats[0].load(Ordering::Relaxed) < want {
        assert!(
            Instant::now() < deadline,
            "{} of {want} source datagrams arrived",
            stats[0].load(Ordering::Relaxed)
        );
        thread::sleep(Duration::from_millis(5));
    }
    let took = Duration::from_micros(stats[2].load(Ordering::Relaxed)).saturating_sub(sent_at);
    let run = rt.stats();
    stop.store(true, Ordering::Relaxed);
    let worst = reader.join().unwrap();
    let stalls = stats[1].load(Ordering::Relaxed);
    eprintln!(
        "fan-out took {took:?}, longest silence {worst:?}, silences >= 30 ms: {stalls}, \
         passes that ended blocked: {}",
        run.blocked_turns
    );
    assert!(
        run.blocked_turns > 0,
        "the socket never filled: the token bucket is not in the path"
    );
    assert_eq!(run.rejected_frames, 0);
    // Nine before the fix. Two are allowed for a reader or a shard thread
    // that a loaded machine kept off the CPU.
    assert!(
        stalls <= 2,
        "the broadcast stalled {stalls} times for 30 ms or more (longest {worst:?})"
    );
}
