use super::*;
use crate::{EngineConfig, IoBackend};
use std::net::UdpSocket;
use std::time::Instant;
use wavey_rt_core::{DeliveryMode, FecMode, Priority, Session, SessionConfig};

const US: Duration = Duration::from_micros(1);
const LATENCY_US: u64 = 40_000;
/// For media that is to be held for as long as a test takes, on a machine that
/// is overloaded as well.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const LONG_US: u64 = 30_000_000;

/// An engine that waits in a poll.
fn engine() -> Engine {
    let cfg = EngineConfig {
        io: IoBackend::Epoll,
        ..EngineConfig::default()
    };
    Engine::open("127.0.0.1:0".parse().unwrap(), &cfg).unwrap()
}

/// For the tests of `alarm`.
#[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
pub(crate) fn engine_with_media() -> Engine {
    let mut eng = engine();
    give_media(&mut eng, LONG_US);
    eng
}

/// Has a peer of its own send it a packet, and serves it.
fn give_media(eng: &mut Engine, latency_us: u64) {
    give_media_as(eng, latency_us, DeliveryMode::Tsbpd, 0);
}

/// The same with this delivery, after `lost` packets that do not arrive.
fn give_media_as(eng: &mut Engine, latency_us: u64, delivery_mode: DeliveryMode, lost: usize) {
    let from = UdpSocket::bind("127.0.0.1:0").unwrap();
    let cfg = SessionConfig {
        latency_us,
        delivery_mode,
        fec_mode: FecMode::Off,
        ..SessionConfig::default()
    };
    let peer_conn_id = 0x0100_0000;
    let id = eng.add_session(
        from.local_addr().unwrap(),
        SessionConfig {
            peer_conn_id,
            ..cfg.clone()
        },
        None,
    );
    let mut peer = Session::new(SessionConfig {
        local_conn_id: peer_conn_id,
        peer_conn_id: id,
        ..cfg
    });
    peer.paths_mut().add_or_update(0, eng.local_addr(), 0);
    let mut buf = [0u8; 2048];
    for i in 0..=lost {
        peer.send_unit(10_000, i as u32, 0, 1, Priority::Ref, &[1; 60])
            .unwrap();
        let (_, n) = peer.poll_transmit(10_000, &mut buf).unwrap();
        if i == lost {
            from.send_to(&buf[..n], eng.local_addr()).unwrap();
        }
    }
    let end = Instant::now() + Duration::from_secs(20);
    while !eng.held.any() {
        assert!(Instant::now() < end);
        eng.service(Instant::now()).unwrap();
    }
}

#[test]
fn only_the_last_microseconds_before_media_are_no_sleep() {
    let mut eng = engine();
    let all = [
        None,
        Some(Duration::ZERO),
        Some(US),
        Some(LOOK - US),
        Some(LOOK),
        Some(500 * US),
    ];
    for wait in all {
        assert_eq!(eng.prepare_wait(wait), wait, "nothing is held");
    }
    give_media(&mut eng, LATENCY_US);
    let want = [
        None,
        Some(Duration::ZERO),
        Some(Duration::ZERO),
        Some(Duration::ZERO),
        Some(LOOK),
        Some(500 * US),
    ];
    for (wait, want) in all.into_iter().zip(want) {
        assert_eq!(eng.prepare_wait(wait), want);
    }
    // What was held has been taken.
    std::thread::sleep(Duration::from_micros(LATENCY_US));
    assert_eq!(
        eng.drain_ready(Instant::now(), 64, usize::MAX, |_, _, _| ()),
        1
    );
    assert_eq!(eng.prepare_wait(Some(US)), Some(US));
}

/// What an engine with immediate delivery holds waits behind a missing packet,
/// and the thread keeps its slack. A session with a playout time beside it
/// changes that.
#[cfg(target_os = "linux")]
#[test]
fn what_waits_behind_a_gap_leaves_the_slack_alone() {
    std::thread::spawn(|| {
        assert!(slack::set(slack::DEFAULT));
        let mut eng = engine();
        give_media_as(&mut eng, LONG_US, DeliveryMode::Immediate, 1);
        eng.prepare_wait(None);
        assert_eq!(slack::get(), slack::DEFAULT);
        give_media(&mut eng, LONG_US);
        eng.prepare_wait(None);
        assert_eq!(slack::get(), slack::OURS);
    })
    .join()
    .unwrap();
}

/// `turn` asks by itself, and what it changes goes with the engine.
#[cfg(target_os = "linux")]
#[test]
fn the_slack_is_set_for_media_and_goes_back() {
    std::thread::spawn(|| {
        assert!(slack::set(slack::DEFAULT));
        let (mut a, mut b) = (engine(), engine());
        let turn = |eng: &mut Engine| {
            let now = Instant::now();
            eng.turn(now, Some(now + Duration::from_millis(1))).unwrap()
        };
        turn(&mut a);
        assert_eq!(slack::get(), slack::DEFAULT, "nothing is held");
        for eng in [&mut a, &mut b] {
            give_media(eng, LONG_US);
            // (The first may end without a wait.)
            turn(eng);
            turn(eng);
            assert_eq!(slack::get(), slack::OURS);
        }
        // The one that did not set it leaves it alone, the other does not.
        drop(b);
        assert_eq!(slack::get(), slack::OURS);
        drop(a);
        assert_eq!(slack::get(), slack::DEFAULT);
        // And the next one starts anew. Dropped by another thread it can
        // change nothing here.
        let mut c = engine();
        give_media(&mut c, LONG_US);
        c.prepare_wait(None);
        assert_eq!(slack::get(), slack::OURS);
        std::thread::spawn(move || {
            assert!(slack::set(slack::DEFAULT));
            drop(c);
            assert_eq!(slack::get(), slack::DEFAULT);
        })
        .join()
        .unwrap();
        assert_eq!(slack::get(), slack::OURS);
    })
    .join()
    .unwrap();
}

/// A thread that has chosen its slack keeps it, before and after.
#[cfg(target_os = "linux")]
#[test]
fn a_slack_somebody_has_chosen_stays() {
    std::thread::spawn(|| {
        for ns in [1, 20_000, 1_000_000] {
            assert!(slack::set(ns));
            let mut eng = engine();
            give_media(&mut eng, LONG_US);
            eng.prepare_wait(None);
            assert_eq!(slack::get(), ns);
            drop(eng);
            assert_eq!(slack::get(), ns);
        }
    })
    .join()
    .unwrap();
}
