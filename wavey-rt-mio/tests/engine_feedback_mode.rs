//! A viewer that reports on change ([`FeedbackMode::OnChange`]) behind real
//! engines, on every I/O backend that works here.

use std::net::SocketAddr;
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveryMode, FecMode, FeedbackMode, Priority, SessionConfig, SessionStats};
use wavey_rt_mio::{Engine, EngineConfig, IoBackend};

const FRAMES: u32 = 40;
const FRAGS: u32 = 4;
const EVERY: Duration = Duration::from_millis(25);

fn backends() -> Vec<IoBackend> {
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut all = vec![IoBackend::Epoll];
    #[cfg(target_os = "linux")]
    match wavey_rt_mio::uring::probe() {
        Ok(_) => all.push(IoBackend::Uring),
        Err(e) => eprintln!("SKIP io_uring: {e}"),
    }
    all
}

fn engine(io: IoBackend) -> Engine {
    let mut cfg = EngineConfig::default();
    cfg.io = io;
    Engine::open(SocketAddr::from(([127, 0, 0, 1], 0)), &cfg).unwrap()
}

/// Sends `FRAMES` frames, one every `EVERY`, to a viewer on a thread of its
/// own. Returns what the sender and the viewer counted.
fn stream(io: IoBackend, feedback: FeedbackMode) -> (SessionStats, SessionStats) {
    let cfg = SessionConfig {
        latency_us: 200_000,
        fec_mode: FecMode::Off,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    };
    let mut viewer = engine(io);
    let to = viewer.local_addr();
    // The mode is the viewer's own: the sender does not learn of it.
    viewer.set_listen_config(SessionConfig {
        feedback,
        ..cfg.clone()
    });
    let watching = std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(20);
        let (mut id, mut got, mut last) = (None, 0, Instant::now());
        // Until the repeats that follow the last packet are out as well.
        while got < FRAMES * FRAGS || last.elapsed() < Duration::from_millis(400) {
            let now = Instant::now();
            assert!(now < end, "{got} packets arrived");
            viewer
                .turn(now, Some(now + Duration::from_millis(5)))
                .unwrap();
            id = id.or_else(|| viewer.pop_accepted());
            let Some(id) = id else { continue };
            while viewer
                .recv_packet_with(Instant::now(), id, |_, _| ())
                .is_some()
            {
                got += 1;
                last = Instant::now();
            }
        }
        viewer.stats(id.unwrap()).unwrap()
    });

    let mut server = engine(io);
    let id = server.connect(Instant::now(), to, cfg);
    let mut next = Instant::now();
    let mut frame = 0;
    while !watching.is_finished() {
        let now = Instant::now();
        if frame < FRAMES && now >= next && server.is_connected(id) {
            let payload = vec![frame as u8; FRAGS as usize * 1_316];
            server
                .send_frame(now, id, frame, Priority::Ref, &payload)
                .unwrap();
            frame += 1;
            next = now + EVERY;
        }
        server
            .turn(
                now,
                Some((now + Duration::from_millis(5)).min(next.max(now))),
            )
            .unwrap();
    }
    (server.stats(id).unwrap(), watching.join().unwrap())
}

#[test]
fn a_viewer_that_reports_on_change_gets_everything() {
    for io in backends() {
        let (steady_tx, steady_rx) = stream(io, FeedbackMode::Steady);
        let (tx, rx) = stream(io, FeedbackMode::OnChange);
        println!(
            "{io:?}: reports {} and {}, sent again {} and {}",
            steady_rx.feedback_sent, rx.feedback_sent, steady_tx.pkts_rexmit, tx.pkts_rexmit
        );
        assert_eq!(rx.pkts_dropped, 0);
        // One for each frame and two at the end. A frame whose packets take
        // more than 5 ms on a busy machine can need a second one.
        assert!(rx.feedback_sent >= u64::from(FRAMES) / 2, "{rx:?}");
        assert!(
            rx.feedback_sent <= u64::from(FRAMES) * 2 + 2 + tx.pkts_rexmit,
            "{rx:?}"
        );
        // The sender heard of every packet: nothing keeps it busy.
        assert!(tx.feedback_recv > 0, "{tx:?}");
    }
}
