//! How late media arrives when the egress is slower than the sender, with
//! and without a send buffer forced past `net.core.wmem_max`
//! ([`EngineConfig::force_send_buffer`]).
//!
//! One process, two engines over loopback. Shape the loopback first (needs
//! `CAP_NET_ADMIN`; inside a container this touches only its own namespace):
//!
//! ```text
//! tc qdisc add dev lo root tbf rate 10mbit burst 32kbit limit 100mb
//! egress_backlog_probe mbps=20 secs=4 force=0
//! egress_backlog_probe mbps=20 secs=4 force=1
//! tc qdisc del dev lo root
//! ```
//!
//! Every unit carries its send time; the receiver reports how old units are
//! when they are delivered, and the sender how many datagrams it shed.

use mio::{Poll, Token};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, SessionConfig};
use wavey_rt_mio::{Engine, EngineConfig, Waiter};

fn arg<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::args()
        .filter_map(|a| a.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .find(|(k, _)| k == name)
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let mbps: f64 = arg("mbps", 20.0);
    let secs: f64 = arg("secs", 4.0);
    let drain_secs: f64 = arg("drain", 6.0);
    let force = arg("force", 0u8) != 0;
    let latency_ms: u64 = arg("latency_ms", 60);

    let session = SessionConfig {
        latency_us: latency_ms * 1_000,
        fec_mode: FecMode::Off,
        delivery_mode: DeliveryMode::Immediate,
        max_bw_bps: 1_000_000_000 / 8,
        ring_slots: 8_192,
        ..SessionConfig::default()
    };
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut poll = Poll::new().unwrap();
    let mut tx_cfg = EngineConfig::default();
    tx_cfg.force_send_buffer = force;
    let mut tx = Engine::bind_with(poll.registry(), Token(1), any, &tx_cfg).unwrap();
    let mut rx = Engine::bind(poll.registry(), Token(2), any, false).unwrap();
    rx.set_listen_config(session.clone());
    let id = tx.connect(Instant::now(), rx.local_addr(), session);
    let start = Instant::now();
    while !tx.is_connected(id) {
        assert!(start.elapsed() < Duration::from_secs(10), "handshake");
        let now = Instant::now();
        tx.service(now).unwrap();
        rx.service(now).unwrap();
        std::thread::sleep(Duration::from_micros(300));
    }

    const UNIT: usize = 1_200;
    let mut unit = [0x5Au8; UNIT];
    let per_sec = mbps * 1_000_000.0 / 8.0 / UNIT as f64;
    let mut waiter = Waiter::new(8);
    let epoch = Instant::now();
    let (mut sent, mut rejected) = (0u64, 0u64);
    let mut ages_us: Vec<u64> = Vec::new();
    let mut last_arrival = Duration::ZERO;
    loop {
        let now = Instant::now();
        let t = now.duration_since(epoch);
        if t.as_secs_f64() >= secs + drain_secs {
            break;
        }
        if t.as_secs_f64() < secs {
            // Catch up to the schedule: a steady `mbps`.
            let due = (t.as_secs_f64() * per_sec) as u64;
            while sent + rejected < due {
                unit[..8].copy_from_slice(&(t.as_micros() as u64).to_be_bytes());
                let n = (sent + rejected) as u32;
                if tx.send_unit(now, id, n, 0, 1, Priority::Ref, &unit).is_some() {
                    sent += 1;
                } else {
                    rejected += 1;
                }
            }
        }
        let _ = tx.service(now);
        let _ = rx.service(now);
        let now = Instant::now();
        let at = now.duration_since(epoch);
        while rx
            .recv_any_with(now, |_, _, data| {
                let mut ts = [0u8; 8];
                ts.copy_from_slice(&data[..8]);
                ages_us.push((at.as_micros() as u64).saturating_sub(u64::from_be_bytes(ts)));
            })
            .is_some()
        {
            last_arrival = at;
        }
        let wait = [tx.next_timeout(now), rx.next_timeout(now)]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(Duration::from_millis(1))
            .min(Duration::from_millis(1));
        waiter.wait(&mut poll, Some(wait)).unwrap();
        tx.observe(&waiter);
        rx.observe(&waiter);
    }
    ages_us.sort_unstable();
    let pct = |p: f64| {
        if ages_us.is_empty() {
            0.0
        } else {
            ages_us[((ages_us.len() - 1) as f64 * p) as usize] as f64 / 1_000.0
        }
    };
    let st = tx.stats(id).unwrap();
    let late = ages_us
        .iter()
        .filter(|&&a| a > 2 * latency_ms * 1_000)
        .count();
    println!(
        "force_send_buffer={force} send_buffer={} offered={mbps}Mbit/s for {secs}s: units queued={sent} refused={rejected} | wire sent={} shed by the engine={} | delivered={} age p50={:.0}ms p99={:.0}ms max={:.0}ms, older than 2x latency ({}ms)={late} | last arrival at {:.2}s",
        tx.socket_tuning().send_buffer,
        st.wire_sent,
        st.wire_dropped,
        ages_us.len(),
        pct(0.5),
        pct(0.99),
        pct(1.0),
        2 * latency_ms,
        last_arrival.as_secs_f64(),
    );
}
