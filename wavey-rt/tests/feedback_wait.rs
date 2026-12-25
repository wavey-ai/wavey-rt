//! `EngineConfig::feedback_wait_us` in a [`Runtime`]: datagrams do not end a
//! shard's sleep while many arrive, commands do, and nothing is lost by it.
//! (`WAVEY_RT_ENGINE_IO` chooses the back end, as everywhere.)
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use wavey_rt::{DeliveryMode, Priority, Runtime, RuntimeConfig, SessionConfig};
use wavey_rt_mio::{uring, Engine, EngineConfig, Gate, Poll, Token};

const ANY: &str = "127.0.0.1:0";

/// Whether this system's polls can hold one another. Those of the portable
/// poller (`scripts/portable_poller.sh`) cannot: every wait is open there.
fn polls_nest() -> bool {
    let asked = config(1, Duration::from_millis(1));
    Gate::new(&Poll::new().unwrap(), Token(0), &asked.engine)
        .unwrap()
        .is_some()
}

/// Without `DEFER_TASKRUN` datagrams end every wait of a ring's thread.
fn skip() -> bool {
    let ring = std::env::var("WAVEY_RT_ENGINE_IO").is_ok_and(|v| v == "uring");
    let skip = ring && !uring::probe().is_ok_and(|caps| caps.defer_taskrun);
    if skip {
        eprintln!("SKIP: io_uring without DEFER_TASKRUN");
    }
    skip
}

fn config(shards: usize, feedback_wait: Duration) -> RuntimeConfig {
    let mut cfg = RuntimeConfig::shards(shards);
    cfg.engine.feedback_wait_us = feedback_wait.as_micros() as u32;
    cfg
}

/// Sends `to` a datagram that means nothing every 200 µs or so while it lives.
struct Noise(Arc<AtomicBool>, Option<thread::JoinHandle<()>>);

impl Noise {
    fn new(to: SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let sender = thread::spawn(move || {
            let sock = UdpSocket::bind(ANY).unwrap();
            while !stopped.load(Relaxed) {
                let _ = sock.send_to(&[0x55; 40], to);
                thread::sleep(Duration::from_micros(150));
            }
        });
        Self(stop, Some(sender))
    }
}

impl Drop for Noise {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
        if let Some(sender) = self.1.take() {
            let _ = sender.join();
        }
    }
}

#[test]
fn commands_end_a_quiet_wait_and_datagrams_do_not() {
    const CAP: Duration = Duration::from_millis(400);
    if skip() {
        return;
    }
    if !polls_nest() {
        return eprintln!("SKIP: polls that do not nest");
    }
    let rt = Runtime::bind_with(ANY.parse().unwrap(), config(1, CAP)).unwrap();
    let stats = || rt.engine_stats(0).expect("the shard answers");
    let noise = Noise::new(rt.local_addr());
    let end = Instant::now() + Duration::from_secs(20);
    while stats().quiet_waits < 3 {
        assert!(Instant::now() < end, "the waits stay open: {:?}", stats());
        thread::sleep(CAP / 8);
    }

    // Nobody asks for anything: a few turns for thousands of datagrams.
    let before = stats();
    thread::sleep(CAP * 5);
    let after = stats();
    let (turns, came) = (
        after.turns - before.turns,
        after.recv_packets - before.recv_packets,
    );
    assert!(came > 500, "{came} datagrams");
    assert!(turns < 50, "{turns} turns for {came} datagrams");

    // A command is not left waiting, whatever moment it comes at.
    for k in 0..8 {
        thread::sleep(CAP / 8 + Duration::from_millis(k));
        let asked = Instant::now();
        stats();
        assert!(asked.elapsed() < CAP * 3 / 4, "{:?}", asked.elapsed());
    }
    // Nor is the order to stop.
    thread::sleep(CAP / 8);
    let asked = Instant::now();
    drop(rt);
    assert!(asked.elapsed() < CAP * 3 / 4, "{:?}", asked.elapsed());
    drop(noise);
}

/// A listening runtime of two shards broadcasts 60 frames a second to 64
/// viewers. Returns the closed waits it took to give every viewer all of it.
fn fan_out(feedback_wait: Duration) -> u64 {
    const VIEWERS: usize = 64;
    const FRAMES: u32 = 60;
    let session = SessionConfig {
        latency_us: 200_000,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    };
    let mut cfg = config(2, feedback_wait);
    cfg.listen = Some(session.clone());
    let rt = Runtime::bind_with(ANY.parse().unwrap(), cfg).unwrap();
    let to = rt.local_addr();
    let up = Arc::new(AtomicBool::new(false));
    let viewers = {
        let up = Arc::clone(&up);
        thread::spawn(move || {
            let mut eng = Engine::open(ANY.parse().unwrap(), &EngineConfig::default()).unwrap();
            let ids: Vec<u32> = (0..VIEWERS)
                .map(|_| eng.connect(Instant::now(), to, session.clone()))
                .collect();
            let end = Instant::now() + Duration::from_secs(30);
            let mut got = 0;
            while got < VIEWERS as u32 * FRAMES {
                assert!(Instant::now() < end, "{got} frames arrived");
                let now = Instant::now();
                eng.turn(now, Some(now + Duration::from_millis(20)))
                    .unwrap();
                while eng
                    .recv_any_with(Instant::now(), |_, meta, d| {
                        assert!(d.iter().all(|&b| b == meta.frame_id as u8));
                        got += 1;
                    })
                    .is_some()
                {}
                if !up.load(Relaxed) && ids.iter().all(|&id| eng.is_connected(id)) {
                    up.store(true, Release);
                }
            }
        })
    };
    let mut accepted = 0;
    while accepted < VIEWERS || !up.load(Acquire) {
        accepted += usize::from(rt.accept_timeout(Duration::from_millis(5)).is_some());
        assert!(!viewers.is_finished());
    }
    let quiet = || -> u64 {
        (0..rt.shard_count())
            .map(|i| rt.engine_stats(i).unwrap().quiet_waits)
            .sum()
    };
    let before = quiet();
    let start = Instant::now();
    for f in 0..FRAMES {
        let shards = rt.try_broadcast_frame(f, Priority::Ref, Arc::from(vec![f as u8; 900]));
        assert_eq!(shards, 2);
        let next = start + Duration::from_micros(16_667) * (f + 1);
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    let waits = quiet() - before;
    viewers.join().unwrap();
    waits
}

#[test]
fn a_broadcast_with_quiet_waits_reaches_everybody() {
    if skip() {
        return;
    }
    assert_eq!(fan_out(Duration::ZERO), 0);
    let waits = fan_out(Duration::from_millis(2));
    // (Asked for in vain where polls do not nest: as without it.)
    assert_eq!(waits > 50, polls_nest(), "{waits} quiet waits");
}
