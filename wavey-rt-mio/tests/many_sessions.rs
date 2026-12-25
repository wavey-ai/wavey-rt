//! Many sessions on one engine, with sessions closed and replaced while
//! their datagrams are on the way and datagrams of no session in between:
//! everything for the live ones is delivered, once. An engine with this many
//! sessions looks ahead in each batch for the ones that come next, on both
//! I/O backends.

use std::collections::HashSet;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, SessionConfig, SessionCrypto};
use wavey_rt_mio::{Engine, EngineConfig, IoBackend};

const SESSIONS: usize = 300;

fn backends() -> Vec<IoBackend> {
    #[cfg(target_os = "linux")]
    match wavey_rt_mio::uring::probe() {
        Ok(_) => return vec![IoBackend::Epoll, IoBackend::Uring],
        Err(e) => eprintln!("SKIP io_uring: {e}"),
    }
    vec![IoBackend::Epoll]
}

fn open(io: IoBackend) -> Engine {
    let mut cfg = EngineConfig::default();
    cfg.io = io;
    let eng = Engine::open("127.0.0.1:0".parse().unwrap(), &cfg).unwrap();
    assert_eq!(eng.io_backend(), io);
    eng
}

/// Both ends of session `k` as it is for the `gen`th time.
fn connect(a: &mut Engine, b: &mut Engine, k: usize, gen: u8) -> (u32, u32) {
    let known = 0x4000_0000 + (usize::from(gen) * SESSIONS + k) as u32;
    let cfg = |peer: u32, tx: u8, rx: u8| {
        let key = |side: u8| {
            let mut key = [side; 32];
            key[..4].copy_from_slice(&known.to_le_bytes());
            key
        };
        SessionConfig {
            peer_conn_id: peer,
            latency_us: 5_000_000,
            ring_slots: 256,
            fec_mode: FecMode::Off,
            delivery_mode: DeliveryMode::Immediate,
            crypto: (k % 2 == 0).then(|| SessionCrypto::from_keys(key(tx), key(rx))),
            ..SessionConfig::default()
        }
    };
    let (at_a, at_b) = (a.local_addr(), b.local_addr());
    let id_b = b.add_session(at_a, cfg(known, 1, 2), None);
    let id_a = a.add_session(at_b, cfg(id_b, 2, 1), Some(known));
    (id_a, id_b)
}

/// Datagrams of no session: too short for an id, an id nobody has, or that
/// of a session, with nothing valid behind it.
fn junk(from: &UdpSocket, to: SocketAddr, id: u32, i: usize) {
    let mut d = [0xA5u8; 64];
    d[4..8].copy_from_slice(&[0u32, id, id ^ 0x55, u32::MAX][i % 4].to_be_bytes());
    from.send_to(&d[..[0, 3, 7, 8, 40, 64][i % 6]], to).unwrap();
}

fn churn(io: IoBackend) {
    let (mut a, mut b) = (open(io), open(io));
    let noise = UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = b.local_addr();
    let mut live: Vec<(u32, u32)> = (0..SESSIONS)
        .map(|k| connect(&mut a, &mut b, k, 0))
        .collect();
    let mut expected: HashSet<(u32, u8)> = HashSet::new();
    let mut got = 0usize;
    // A clock of the test's own, with time enough between two frames of a
    // session that none waits for the pacer.
    let mut now = Instant::now() + Duration::from_secs(1);
    for round in 0..12usize {
        // 64 at a time, less than one socket buffer: nothing is lost.
        for part in 0..SESSIONS.div_ceil(64) {
            now += Duration::from_millis(5);
            let mut closed = Vec::new();
            for i in part * 64..((part + 1) * 64).min(SESSIONS) {
                let k = (i * 7 + round) % SESSIONS;
                let (id_a, id_b) = live[k];
                let tag = (round * 31 + k) as u8;
                let sent = a.send_unit(now, id_a, round as u32, 0, 1, Priority::Ref, &[tag; 100]);
                assert!(sent.is_some());
                a.service(now).unwrap();
                if i % 5 == 0 {
                    junk(&noise, to, id_b, i / 5 + round);
                }
                if (i + round) % 11 == 0 {
                    closed.push(k);
                } else {
                    expected.insert((id_b, tag));
                }
            }
            // What was sent to these is in the socket already.
            for k in closed {
                assert!(b.remove_session(live[k].1) && a.remove_session(live[k].0));
                live[k] = connect(&mut a, &mut b, k, round as u8 + 1);
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while !expected.is_empty() {
                assert!(Instant::now() < deadline, "{} missing", expected.len());
                b.service(now).unwrap();
                got += b.drain_ready(now, 64, usize::MAX, |id, _, d| {
                    assert!(d.len() == 100 && d.iter().all(|&x| x == d[0]));
                    assert!(expected.remove(&(id, d[0])), "round {round}: {id} {}", d[0]);
                });
                std::thread::yield_now();
            }
        }
    }
    assert!(got > 12 * SESSIONS * 8 / 10);
}

#[test]
fn sessions_come_and_go_between_the_datagrams_of_a_batch() {
    for io in backends() {
        churn(io);
    }
}
