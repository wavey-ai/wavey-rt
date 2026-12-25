//! Defects of revision 51cda64. Each test uses only the interface of that
//! revision, so the same file fails there and passes here.
#![cfg(unix)]

use mio::{Poll, Token};
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use wavey_rt_core::{Priority, SessionConfig, MLKEM768_CT_LEN};
use wavey_rt_mio::Engine;

const MS: Duration = Duration::from_millis(1);

fn engine(addr: &str) -> Engine {
    let poll = Poll::new().unwrap();
    Engine::bind(poll.registry(), Token(0), addr.parse().unwrap(), false).unwrap()
}

/// Puts `/dev/null` in place of the socket of `e`. Each later call on the
/// socket fails with ENOTSOCK, as a socket fails that the system took away.
fn break_socket(e: &Engine) {
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
    let null = std::fs::File::open("/dev/null").unwrap();
    let fd = (3..4096)
        .find(|&fd| {
            let s = unsafe { UdpSocket::from_raw_fd(fd) };
            let hit = s.local_addr().is_ok_and(|a| a == e.local_addr());
            let _ = s.into_raw_fd();
            hit
        })
        .expect("socket of the engine");
    assert_eq!(unsafe { libc::dup2(null.as_raw_fd(), fd) }, fd);
}

#[test]
fn a_receive_error_does_not_cause_a_busy_loop() {
    let mut e = engine("127.0.0.1:0");
    let start = Instant::now();
    e.connect(
        start,
        "127.0.0.1:9".parse().unwrap(),
        SessionConfig::mesh_audio(40_000),
    );
    break_socket(&e);
    let (mut now, mut passes, mut errors) = (start, 0, 0);
    while now < start + Duration::from_secs(1) && passes < 5_000 {
        errors += u32::from(e.service(now).is_err());
        now += e.next_timeout(now).unwrap_or(MS * 50);
        passes += 1;
    }
    assert!(errors > 0, "service reports the error");
    assert!(passes < 500, "{passes} passes in one second");
}

#[test]
fn a_false_server_hello_keeps_the_key_of_the_caller() {
    let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
    relay.set_read_timeout(Some(MS * 500)).unwrap();
    let mut caller = engine("127.0.0.1:0");
    let mut listener = engine("127.0.0.1:0");
    let cfg = SessionConfig::mesh_audio(40_000);
    listener.set_listen_config(cfg.clone());
    let id = caller.connect(Instant::now(), relay.local_addr().unwrap(), cfg);

    let mut buf = [0u8; 2048];
    let mut first = true;
    let end = Instant::now() + Duration::from_secs(5);
    while !caller.is_connected(id) && Instant::now() < end {
        if let Ok((n, from)) = relay.recv_from(&mut buf) {
            if from == listener.local_addr() {
                if std::mem::take(&mut first) {
                    // An X25519 key of zero has low order. The decapsulation fails.
                    let mut bad = buf[..n].to_vec();
                    assert_eq!(bad.len(), 92 + MLKEM768_CT_LEN);
                    bad[16..48].fill(0);
                    relay.send_to(&bad, caller.local_addr()).unwrap();
                }
                relay.send_to(&buf[..n], caller.local_addr()).unwrap();
            } else {
                relay.send_to(&buf[..n], listener.local_addr()).unwrap();
            }
        }
        std::thread::sleep(MS);
        listener.service(Instant::now()).unwrap();
        caller.service(Instant::now()).unwrap();
    }
    assert!(!first, "the relay sent the false ServerHello");
    assert!(caller.is_connected(id));
}

#[test]
fn one_pass_serves_every_session_when_a_peer_is_unreachable() {
    let mut e = engine("[::]:0");
    let sink = UdpSocket::bind("[::1]:0").unwrap();
    // A link-local address without a scope has no route.
    let nowhere: SocketAddr = "[fe80::1]:9".parse().unwrap();
    let cfg = |peer_conn_id| SessionConfig {
        peer_conn_id,
        max_bw_bps: 0,
        ..SessionConfig::mesh_audio(40_000)
    };
    let bad = e.add_session(nowhere, cfg(1), None);
    let good = e.add_session(sink.local_addr().unwrap(), cfg(2), None);
    let now = Instant::now();
    for i in 0..5 {
        for id in [bad, good] {
            e.send_frame(now, id, i, Priority::Audio, &[7; 100])
                .unwrap();
        }
    }
    let _ = e.service(now);
    assert_eq!(e.stats(bad).unwrap().wire_sent, 0);
    assert_eq!(e.stats(good).unwrap().wire_sent, 5);
}
