//! Timing probe (not a pass/fail test): what a burst of retransmitted
//! ClientHellos of accepted sessions costs one listener `service()` call.
//! Uses only API that exists since ce92d12, so the same file measures any
//! revision: `cargo test --release -p wavey-rt-mio --test hello_reply_cost
//! -- --ignored --nocapture`.

use mio::{Poll, Token};
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveryMode, FecMode, SessionConfig};
use wavey_rt_mio::Engine;

const ANY: &str = "127.0.0.1:0";

fn session_cfg() -> SessionConfig {
    SessionConfig {
        latency_us: 20_000,
        fec_mode: FecMode::Off,
        ring_slots: 256,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    }
}

/// `n` distinct real post-quantum ClientHellos.
fn capture_hellos(n: usize) -> Vec<Vec<u8>> {
    let fake = std::net::UdpSocket::bind(ANY).unwrap();
    fake.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let poll = Poll::new().unwrap();
    let mut caller = Engine::bind(poll.registry(), Token(2), ANY.parse().unwrap(), false).unwrap();
    let mut buf = [0u8; 2048];
    (0..n)
        .map(|_| {
            caller.connect(Instant::now(), fake.local_addr().unwrap(), session_cfg());
            let len = fake.recv(&mut buf).expect("hello leaves inside connect()");
            buf[..len].to_vec()
        })
        .collect()
}

fn drain(sock: &std::net::UdpSocket) -> usize {
    let mut n = 0;
    while sock.recv(&mut [0u8; 2048]).is_ok() {
        n += 1;
    }
    n
}

#[test]
#[ignore = "timing"]
fn duplicate_hello_burst_cost() {
    const SESSIONS: usize = 72;
    let poll = Poll::new().unwrap();
    let mut lst = Engine::bind(poll.registry(), Token(1), ANY.parse().unwrap(), false).unwrap();
    lst.set_listen_config(session_cfg());
    let hellos = capture_hellos(SESSIONS);
    let client = std::net::UdpSocket::bind(ANY).unwrap();
    client.set_nonblocking(true).unwrap();
    let dst = lst.local_addr();
    for h in &hellos {
        client.send_to(h, dst).unwrap();
    }
    let end = Instant::now() + Duration::from_secs(5);
    let mut accepted = 0;
    while accepted < SESSIONS && Instant::now() < end {
        lst.service(Instant::now()).unwrap();
        while lst.pop_accepted().is_some() {
            accepted += 1;
        }
    }
    assert_eq!(accepted, SESSIONS);
    std::thread::sleep(Duration::from_millis(20));
    drain(&client);
    // (label, datagrams in the burst, how to pick the hello for datagram i)
    let cases: [(&str, usize, fn(usize) -> usize); 2] = [
        ("93 copies of one session's hello", 93, |_| 0),
        ("72 sessions' hellos, one each", SESSIONS, |i| i),
    ];
    for (label, count, pick) in cases {
        let mut times = Vec::new();
        let mut replies = 0;
        for _ in 0..15 {
            for i in 0..count {
                client.send_to(&hellos[pick(i)], dst).unwrap();
            }
            std::thread::sleep(Duration::from_millis(5));
            let t = Instant::now();
            lst.service(t).unwrap();
            times.push(t.elapsed().as_micros() as u64);
            std::thread::sleep(Duration::from_millis(5));
            replies = drain(&client);
            // Let the callers' retry interval pass for the next round.
            lst.service(Instant::now()).unwrap();
        }
        times.sort_unstable();
        println!(
            "dup hello burst, {label}: service() min {} median {} max {} us, {replies} replies per burst",
            times[0],
            times[times.len() / 2],
            times[times.len() - 1]
        );
    }
}
