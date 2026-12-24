//! Engine datapath tests over real loopback UDP sockets.

use mio::{Events, Poll, Token};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use wavey_rt_core::{FecMode, Priority, SessionConfig};
use wavey_rt_mio::{Engine, EngineConfig};

const ANY: &str = "127.0.0.1:0";

fn session_cfg() -> SessionConfig {
    SessionConfig {
        latency_us: 20_000,
        fec_mode: FecMode::Off,
        ..SessionConfig::default()
    }
}

struct Pair {
    poll: Poll,
    events: Events,
    tx: Engine,
    rx: Engine,
    tx_id: u32,
    rx_id: u32,
}

/// A caller engine and a listener engine joined by the real 1-RTT handshake.
fn connected_pair(tx_cfg: &EngineConfig, rx_cfg: &EngineConfig) -> Pair {
    let mut poll = Poll::new().unwrap();
    let mut events = Events::with_capacity(64);
    let any: SocketAddr = ANY.parse().unwrap();
    let mut rx = Engine::bind_with(poll.registry(), Token(1), any, rx_cfg).unwrap();
    let mut tx = Engine::bind_with(poll.registry(), Token(2), any, tx_cfg).unwrap();
    rx.set_listen_config(session_cfg());
    let tx_id = tx.connect(Instant::now(), rx.local_addr(), session_cfg());
    let mut rx_id = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(tx.is_connected(tx_id) && rx_id.is_some()) {
        assert!(Instant::now() < deadline, "handshake timed out");
        let now = Instant::now();
        rx.service(now).unwrap();
        tx.service(now).unwrap();
        rx_id = rx_id.or_else(|| rx.pop_accepted());
        let _ = poll.poll(&mut events, Some(Duration::from_millis(1)));
    }
    Pair {
        poll,
        events,
        tx,
        rx,
        tx_id,
        rx_id: rx_id.unwrap(),
    }
}

/// Sends `frames` frames of `frame_len` patterned bytes and returns the
/// bytes delivered, checking every byte against the pattern.
fn pump_frames(p: &mut Pair, frames: u32, frame_len: usize) -> usize {
    let payload: Vec<u8> = (0..frame_len).map(|i| (i * 31 + 7) as u8).collect();
    let mut want_frags = 0usize;
    for fid in 0..frames {
        want_frags +=
            p.tx.send_frame(Instant::now(), p.tx_id, fid, Priority::Ref, &payload)
                .expect("frame queued");
    }
    let (mut frags, mut bytes) = (0usize, 0usize);
    let deadline = Instant::now() + Duration::from_secs(5);
    let rx_id = p.rx_id;
    while frags < want_frags {
        assert!(
            Instant::now() < deadline,
            "delivered {frags} of {want_frags} fragments"
        );
        let now = Instant::now();
        p.tx.service(now).unwrap();
        p.rx.service(now).unwrap();
        while let Some(n) = p.rx.recv_packet_with(now, rx_id, |meta, data| {
            let off = meta.frag_idx as usize * 1316;
            assert_eq!(
                data,
                &payload[off..off + data.len()],
                "frame {} frag {}",
                meta.frame_id,
                meta.frag_idx
            );
            data.len()
        }) {
            frags += 1;
            bytes += n;
        }
        let _ = p.poll.poll(&mut p.events, Some(Duration::from_millis(1)));
    }
    bytes
}

#[test]
fn gso_trains_deliver_identical_bytes_with_fewer_messages() {
    let mut on = connected_pair(&EngineConfig::default(), &EngineConfig::default());
    let bytes = pump_frames(&mut on, 12, 40_000);
    assert_eq!(bytes, 12 * 40_000);
    let st = on.tx.io_stats();
    assert!(st.send_packets >= 12 * 31);
    assert_eq!(st.gso_rejects, 0);
    if cfg!(target_os = "linux") {
        assert!(st.gso_active, "Linux 4.18+ has UDP_SEGMENT");
        assert!(st.gso_trains > 0, "{st:?}");
        // A 31-fragment frame leaves in a handful of trains.
        assert!(st.gso_segments * 2 > st.send_packets, "{st:?}");
        assert!(st.gso_segments >= st.gso_trains * 2);
    } else {
        assert!(!st.gso_active);
        assert_eq!(st.gso_trains, 0);
    }
}

#[test]
fn gso_opt_out_sends_plain_datagrams() {
    let mut cfg = EngineConfig::default();
    cfg.gso = false;
    let mut off = connected_pair(&cfg, &EngineConfig::default());
    assert_eq!(pump_frames(&mut off, 12, 40_000), 12 * 40_000);
    let st = off.tx.io_stats();
    assert!(!st.gso_active);
    assert_eq!(st.gso_trains, 0);
    assert_eq!(st.gso_segments, 0);
    // Run-time switch back on (a no-op where the kernel has no UDP_SEGMENT).
    off.tx.set_gso(true);
    assert_eq!(pump_frames(&mut off, 4, 40_000), 4 * 40_000);
    assert_eq!(
        off.tx.io_stats().gso_active,
        cfg!(target_os = "linux"),
        "set_gso(true) follows kernel support"
    );
}
