//! What the post-quantum handshake costs an [`Engine`] on either side, and how many a
//! listener accepts per second, with and without a [`HandshakeWorker`].
//!
//! Two engines on one thread, joined by the loopback interface. `CALLS` callers connect at
//! once; the listener has no limit on handshakes per turn. Printed is the median over
//! `ROUNDS` rounds, with the least and the most:
//!
//! ```text
//! cargo run --release -p wavey-rt-mio --example handshake_rate
//!   CALLS=n     callers at once (128)
//!   ROUNDS=n    rounds, the first tenth of which is not counted (100)
//!   WORKERS=n   threads of the worker, 0 for none (0)
//! ```
//!
//! `connect`, `accept` and `finish` are the time per handshake inside the calls that make
//! the ClientHello, answer it, and take the answer in. That includes the system calls and
//! the sessions themselves. `per second` is of a listener that does nothing else, from the
//! first look at the socket until the last caller is accepted.

use std::sync::Arc;
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveryMode, FecMode, SessionConfig};
use wavey_rt_mio::{Engine, EngineConfig, HandshakeWorker, Poll, Token, Waiter, Waker};

fn env(name: &str, default: usize) -> usize {
    std::env::var(name).map_or(default, |v| v.parse().expect("a number"))
}

fn session_cfg() -> SessionConfig {
    SessionConfig {
        latency_us: 20_000,
        fec_mode: FecMode::Off,
        ring_slots: 64,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    }
}

/// Microseconds per handshake: `connect`, `accept`, `finish`, and the wall time of the
/// listener.
fn round(calls: usize, worker: Option<&HandshakeWorker>) -> [f64; 4] {
    let any = "127.0.0.1:0".parse().unwrap();
    let mut poll = Poll::new().unwrap();
    let mut config = EngineConfig::default();
    config.handshakes_per_turn = u32::MAX;
    config.handshake_budget_us = u32::MAX;
    config.handshake_queue = calls.max(1024);
    let mut listener = Engine::bind_with(poll.registry(), Token(1), any, &config).unwrap();
    listener.set_listen_config(session_cfg());
    if let Some(worker) = worker {
        let waker = Arc::new(Waker::new(poll.registry(), Token(9)).unwrap());
        listener.set_handshake_worker(worker, waker);
    }
    let callers_poll = Poll::new().unwrap();
    let mut caller = Engine::bind(callers_poll.registry(), Token(2), any, false).unwrap();
    let to = listener.local_addr();

    let start = Instant::now();
    let ids: Vec<u32> = (0..calls)
        .map(|_| caller.connect(Instant::now(), to, session_cfg()))
        .collect();
    let connect = start.elapsed();

    let (mut accept, mut accepted) = (Duration::ZERO, 0);
    let mut waiter = Waiter::new(8);
    let start = Instant::now();
    while accepted < calls {
        assert!(start.elapsed() < Duration::from_secs(5), "hellos were lost");
        let turn = Instant::now();
        listener.service(turn).unwrap();
        accept += turn.elapsed();
        while listener.pop_accepted().is_some() {
            accepted += 1;
        }
        if accepted < calls && worker.is_some() {
            let most = Some(Duration::from_millis(1));
            waiter.wait(&mut poll, most).unwrap();
            listener.observe(&waiter);
        }
    }
    let wall = start.elapsed();

    let start = Instant::now();
    while !ids.iter().all(|&id| caller.is_connected(id)) {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "answers were lost"
        );
        caller.service(Instant::now()).unwrap();
    }
    let finish = start.elapsed();
    [connect, accept, finish, wall].map(|t| t.as_secs_f64() * 1e6 / calls as f64)
}

fn main() {
    let (calls, rounds, workers) = (env("CALLS", 128), env("ROUNDS", 100), env("WORKERS", 0));
    let worker = (workers > 0).then(|| HandshakeWorker::spawn(workers, calls).unwrap());
    let mut all: Vec<[f64; 4]> = (0..rounds).map(|_| round(calls, worker.as_ref())).collect();
    all.drain(..rounds / 10);
    for (i, what) in ["connect", "accept", "finish"].into_iter().enumerate() {
        let mut us: Vec<f64> = all.iter().map(|t| t[i]).collect();
        us.sort_by(f64::total_cmp);
        let (least, median, most) = (us[0], us[us.len() / 2], us[us.len() - 1]);
        println!("{what:8} {median:7.2} us each ({least:.2} to {most:.2})");
    }
    let mut rate: Vec<f64> = all.iter().map(|t| 1e6 / t[3]).collect();
    rate.sort_by(f64::total_cmp);
    let median = rate[rate.len() / 2];
    println!("{median:.0} per second, {workers} worker threads");
}
