//! When the receiving roles of this crate report to their sender
//! ([`FeedbackMode`]): on change where the role is known, steadily where only
//! a session is, and as the application says where it says something. The
//! mode is not negotiated, so every mode is tried against every sender.

use std::net::SocketAddr;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use wavey_rt::mesh::{MediaLane, MeshRelay};
use wavey_rt::{
    ClientConfig, DeliveryMode, FeedbackMode, Listener, Priority, Receiver, Runtime, RuntimeConfig,
    Sender, SessionConfig,
};
use wavey_rt_mio::{Engine, EngineConfig};

const MODES: [FeedbackMode; 2] = [FeedbackMode::Steady, FeedbackMode::OnChange];
const LANES: [MediaLane; 3] = [
    MediaLane::Video4k,
    MediaLane::AudioOpus1ms,
    MediaLane::BroadcastIngest,
];
const FRAMES: u32 = 30;
/// Four reports a frame if they leave every 10 ms.
const EVERY: Duration = Duration::from_millis(40);
const PATIENCE: Duration = Duration::from_secs(20);

fn local() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn payload(f: u32) -> Vec<u8> {
    vec![f as u8; 3_000]
}

/// Calls `send` for each frame, one every [`EVERY`].
fn stream(mut send: impl FnMut(u32)) {
    let start = Instant::now();
    for f in 0..FRAMES {
        send(f);
        let next = start + EVERY * (f + 1);
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
}

/// Whether `reports` for the whole stream are what a receiver of `mode`
/// sends. A packet that came twice (`again`) is answered once more.
#[track_caller]
fn assert_mode(mode: FeedbackMode, reports: u64, again: u64, what: &str) {
    let frames = u64::from(FRAMES);
    println!("{what}: {mode:?}, {reports} reports, {again} packets again");
    if mode == FeedbackMode::Steady {
        assert!(reports * 2 > frames * 5, "{what}: {reports} reports");
    } else {
        // One a frame and two repeats. On a busy machine the packets of a
        // frame can take more than 5 ms: then two.
        assert!(
            (frames / 2..=frames * 2 + 2 + again).contains(&reports),
            "{what}: {reports} reports"
        );
    }
}

#[test]
fn only_a_known_receiver_reports_on_change_by_itself() {
    assert_eq!(SessionConfig::default().feedback, FeedbackMode::Steady);
    for lane in LANES {
        // It serves both ends.
        assert_eq!(lane.session_config(40).feedback, FeedbackMode::Steady);
        let cfg = ClientConfig::for_lane(lane, 40);
        assert_eq!(cfg.feedback, FeedbackMode::OnChange);
        assert_eq!(cfg.to_session_config().feedback, FeedbackMode::OnChange);
        // The role changes nothing else.
        let (bare, known) = (lane.session_config(40), cfg.to_session_config());
        assert_eq!(bare.delivery_mode, known.delivery_mode);
        assert_eq!(bare.latency_us, known.latency_us);
        for mode in MODES {
            // However the choice is made, and whatever is set after it.
            let mut by_field = cfg.clone();
            by_field.feedback = mode;
            for chosen in [cfg.clone().with_feedback(mode), by_field] {
                let chosen = chosen
                    .with_max_bitrate_bps(8_000_000)
                    .with_receive_queue(64, 1 << 20);
                assert_eq!(chosen.to_session_config().feedback, mode);
            }
        }
    }
}

fn accept(listener: &Listener) -> Receiver {
    listener
        .accept_timeout(PATIENCE)
        .unwrap()
        .expect("a sender connects")
}

/// Streams from a `Sender` to a `Listener` and returns the reports.
fn sdk(sender: ClientConfig, listener: ClientConfig) -> (u64, u64) {
    let listener = Listener::bind(local(), listener).unwrap();
    let tx = Sender::connect(listener.local_addr(), sender).unwrap();
    let rx = accept(&listener);
    thread::scope(|s| {
        s.spawn(|| {
            for f in 0..FRAMES {
                let got = rx.recv_frame_timeout(PATIENCE).unwrap().expect("a frame");
                assert_eq!((got.frame_id, got.payload), (f, payload(f)));
            }
        });
        stream(|f| {
            assert_eq!(tx.send_video(payload(f), f == 0).unwrap(), f);
        });
    });
    let stats = rx.stats_now(PATIENCE).expect("the connection is up");
    assert_eq!(stats.pkts_dropped, 0);
    (stats.feedback_sent, stats.pkts_dup)
}

/// The receiver's mode counts and the sender's does not, in all four pairs.
#[test]
fn a_listener_reports_on_change_unless_told_otherwise() {
    let default = || ClientConfig::for_lane(MediaLane::Video4k, 200);
    thread::scope(|s| {
        s.spawn(|| {
            let (reports, again) = sdk(default(), default());
            assert_mode(FeedbackMode::OnChange, reports, again, "both as they come");
        });
        for sender in MODES {
            for receiver in MODES {
                s.spawn(move || {
                    let (reports, again) = sdk(
                        default().with_feedback(sender),
                        default().with_feedback(receiver),
                    );
                    let what = format!("a sender told {sender:?}");
                    assert_mode(receiver, reports, again, &what);
                });
            }
        }
    });
}

/// An origin with a bare session streams through a relay to a `Listener`.
fn relayed(relay_mode: Option<FeedbackMode>, edge_mode: FeedbackMode) {
    let edge_cfg = ClientConfig::for_lane(MediaLane::Video4k, 200).with_feedback(edge_mode);
    let edge = Listener::bind(local(), edge_cfg).unwrap();
    let mut relay =
        MeshRelay::bind(local(), &[edge.local_addr()], MediaLane::Video4k, 200).unwrap();
    if let Some(mode) = relay_mode {
        relay = relay.with_feedback(mode);
    }
    let what = format!("a relay told {relay_mode:?} before an edge told {edge_mode:?}");
    let expected = relay_mode.unwrap_or(FeedbackMode::OnChange);
    assert!(relay.upstream_stats().is_none(), "nobody has connected");

    // The second origin takes the place of the first: the choice stays. The
    // edge has a connection of its own for each.
    for _ in 0..2 {
        let mut eng = Engine::open(local(), &EngineConfig::default()).unwrap();
        let cfg = MediaLane::Video4k.session_config(200);
        let id = eng.connect(Instant::now(), relay.listen_addr(), cfg);
        let end = Instant::now() + PATIENCE;
        let ms = Duration::from_millis(1);
        while !eng.is_connected(id) || !relay.all_downstream_connected() {
            assert!(Instant::now() < end, "{what}: no connection");
            eng.turn(Instant::now(), Some(Instant::now() + ms)).unwrap();
            relay.step(ms).unwrap();
        }
        let (mut sent, mut next) = (0, Instant::now());
        // Until the repeats after the last frame are out as well.
        while sent < FRAMES || Instant::now() < next + Duration::from_millis(250) {
            let now = Instant::now();
            assert!(now < end + PATIENCE);
            if sent < FRAMES && now >= next {
                eng.send_frame(now, id, sent, Priority::Ref, &payload(sent))
                    .unwrap();
                sent += 1;
                next = now + EVERY;
            }
            eng.turn(now, Some(now + ms)).unwrap();
            relay.step(ms).unwrap();
        }
        let up = relay.upstream_stats().expect("an upstream");
        assert_mode(expected, up.feedback_sent, up.pkts_dup, &what);
        // What it says is what the origin hears.
        let heard = eng.stats(id).unwrap().feedback_recv;
        assert!(heard > 0 && heard <= up.feedback_sent, "{what}: {heard}");
        assert_eq!(up.pkts_dropped, 0, "{what}");
        let edge = accept(&edge);
        for f in 0..FRAMES {
            let got = edge.recv_frame_timeout(PATIENCE).unwrap().expect("a frame");
            assert_eq!((got.frame_id, got.payload), (f, payload(f)));
        }
        relay.reset_upstream();
    }
}

#[test]
fn a_relay_reports_on_change_to_its_upstream_unless_told_otherwise() {
    thread::scope(|s| {
        for (relay, edge) in [
            (None, FeedbackMode::OnChange),
            (Some(FeedbackMode::Steady), FeedbackMode::OnChange),
            (Some(FeedbackMode::OnChange), FeedbackMode::Steady),
            (None, FeedbackMode::Steady),
        ] {
            s.spawn(move || relayed(relay, edge));
        }
    });
}

/// A runtime broadcasts to viewers of both modes, as while a service moves
/// from one release to the next. Whatever its own template says.
#[test]
fn a_runtime_serves_viewers_of_both_modes_at_once() {
    const EACH: usize = 4;
    for template in MODES {
        let cfg = |feedback| SessionConfig {
            latency_us: 200_000,
            delivery_mode: DeliveryMode::Immediate,
            feedback,
            ..SessionConfig::default()
        };
        let mut served = RuntimeConfig::shards(2);
        served.listen = Some(cfg(template));
        let rt = Runtime::bind_with(local(), served).unwrap();
        let mut eng = Engine::open(local(), &EngineConfig::default()).unwrap();
        let viewers: Vec<(FeedbackMode, u32)> = (0..EACH * 2)
            .map(|i| {
                let mode = MODES[i % 2];
                (
                    mode,
                    eng.connect(Instant::now(), rt.local_addr(), cfg(mode)),
                )
            })
            .collect();
        let end = Instant::now() + PATIENCE;
        let turn = |eng: &mut Engine| {
            let now = Instant::now();
            assert!(now < end, "out of time");
            eng.turn(now, Some(now + Duration::from_millis(5))).unwrap();
        };
        while !viewers.iter().all(|v| eng.is_connected(v.1)) {
            turn(&mut eng);
        }
        for _ in &viewers {
            assert!(rt.accept_timeout(PATIENCE).is_some());
        }
        let bytes = thread::scope(|s| {
            let sending = s.spawn(|| {
                stream(|f| {
                    let frame = Arc::from(payload(f));
                    assert_eq!(rt.try_broadcast_frame(f, Priority::Ref, frame), 2);
                });
            });
            let mut bytes = vec![0; viewers.len()];
            let all = payload(0).len() * FRAMES as usize;
            while !sending.is_finished() || bytes.iter().any(|&b| b < all) {
                turn(&mut eng);
                while eng
                    .recv_any_with(Instant::now(), |id, meta, d| {
                        assert!(d.iter().all(|&b| b == meta.frame_id as u8));
                        bytes[viewers.iter().position(|v| v.1 == id).unwrap()] += d.len();
                    })
                    .is_some()
                {}
            }
            bytes
        });
        for (&(mode, id), bytes) in viewers.iter().zip(bytes) {
            let st = eng.stats(id).unwrap();
            assert_eq!(bytes, payload(0).len() * FRAMES as usize);
            let what = format!("a viewer of a runtime told {template:?}");
            assert_mode(mode, st.feedback_sent, st.pkts_dup, &what);
        }
    }
}
