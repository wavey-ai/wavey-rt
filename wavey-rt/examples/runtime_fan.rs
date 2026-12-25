//! Fan-out with a listening [`Runtime`] between two hosts: every frame is one
//! `try_broadcast_frame` to all viewers. The server that `engine_fan` is for
//! the `Engine`, for the same purpose: what a server pays for its viewers'
//! feedback (`EngineConfig::feedback_wait_us`), to be read from outside
//! (`perf stat -a`), as most of it is the kernel's.
//!
//! ```text
//! runtime_fan     listen=0.0.0.0:21480 viewers=512 shards=8 io=epoll|uring
//!                 [feedback_wait_us=1000] [frame=160] [fps=50] [secs=4]
//! engine_fan view peer=HOST:21480 viewers=512 [threads=8] fps=50 secs=4
//! ```
//!
//! The viewers connect (`engine_fan` is an example of `wavey-rt-mio`). When
//! all are there the server prints `ready`, waits a second and sends; then it
//! prints one JSON line.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wavey_rt::{
    DeliveryMode, EngineStats, FecMode, Priority, Runtime, RuntimeConfig, SessionConfig,
};
use wavey_rt_core::DEFAULT_MTU_PAYLOAD as MTU;
use wavey_rt_mio::IoBackend;

fn arg<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::args()
        .skip(1)
        .find_map(|a| a.strip_prefix(key)?.strip_prefix('=')?.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let (viewers, shards): (usize, usize) = (arg("viewers", 512), arg("shards", 8));
    let (fps, secs): (u32, u32) = (arg("fps", 50), arg("secs", 4));
    let mut cfg = RuntimeConfig::shards(shards);
    cfg.engine.io = match arg("io", String::new()).as_str() {
        "epoll" => IoBackend::Epoll,
        "uring" => IoBackend::Uring,
        _ => IoBackend::Auto,
    };
    cfg.engine.feedback_wait_us = arg("feedback_wait_us", 0);
    cfg.engine.handshakes_per_turn = u32::MAX;
    cfg.engine.admission.max_sessions = 1 << 20;
    cfg.engine.admission.max_unproven = 1 << 20;
    cfg.accept_backlog = viewers;
    cfg.listen = Some(SessionConfig {
        latency_us: arg("latency_ms", 80u64) * 1_000,
        delivery_mode: DeliveryMode::Immediate,
        fec_mode: FecMode::Adaptive,
        ring_slots: 1_024,
        ..SessionConfig::default()
    });
    let listen: SocketAddr = arg("listen", "0.0.0.0:21480".parse().unwrap());
    let rt = Runtime::bind_with(listen, cfg).expect("bind");
    for n in 0..viewers {
        if rt.accept_timeout(Duration::from_secs(20)).is_none() {
            panic!("{n} viewers came");
        }
    }
    println!("ready");
    let sum = |f: fn(&EngineStats) -> u64| -> u64 {
        let of = |i| rt.engine_stats(i).map_or(0, |s| f(&s));
        (0..rt.shard_count()).map(of).sum()
    };
    let start = Instant::now() + Duration::from_secs(1);
    let mut frame = vec![0u8; arg("frame", 160)];
    let before = [sum(|s| s.turns), sum(|s| s.quiet_waits)];
    let mut refused = 0;
    for fid in 0..fps * secs {
        let at = start + Duration::from_micros(u64::from(fid) * 1_000_000 / u64::from(fps));
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64)
            .to_le_bytes();
        for unit in frame.chunks_mut(MTU) {
            unit.iter_mut().zip(stamp).for_each(|(b, s)| *b = s);
        }
        refused += shards - rt.try_broadcast_frame(fid, Priority::Idr, Arc::from(&frame[..]));
    }
    let after = [sum(|s| s.turns), sum(|s| s.quiet_waits)];
    std::thread::sleep(Duration::from_millis(500));
    println!(
        "{{\"role\":\"runtime-fan\",\"viewers\":{viewers},\"shards\":{shards},\"turns\":{},\"quiet_waits\":{},\"recv_packets\":{},\"send_packets\":{},\"uring_enters\":{},\"refused\":{refused},\"wait_ms\":{}}}",
        after[0] - before[0],
        after[1] - before[1],
        sum(|s| s.recv_packets),
        sum(|s| s.send_packets),
        sum(|s| s.uring_enters),
        secs * 1_000,
    );
}
