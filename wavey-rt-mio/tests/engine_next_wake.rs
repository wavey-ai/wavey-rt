//! An engine sleeps by `Session::next_wake_us`: the last batch of a paced
//! frame leaves when all of it may, not at the end of a pacing quantum.
//!
//! The clock is the test's own (every call of the engine takes the time), so
//! nothing here depends on how fast the machine is.

use std::net::UdpSocket;
use std::time::{Duration, Instant};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{DeliveryMode, FecMode, Priority, Session, SessionConfig};
use wavey_rt_mio::{Engine, EngineConfig, IoBackend};

/// The wakes of an engine that sends one frame of `len` bytes, against those
/// a session of its own asks for. Returns when the last datagram left, and
/// when it would have for a caller that sleeps by `next_timeout_us`.
fn play(io: IoBackend, cfg: &SessionConfig, len: usize) -> Option<(u64, u64)> {
    let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut config = EngineConfig::default();
    config.io = io;
    // Without a ring on this machine there is nothing to test it on.
    let mut eng = Engine::open("127.0.0.1:0".parse().unwrap(), &config).ok()?;
    let id = eng.add_session(sink.local_addr().unwrap(), cfg.clone(), None);
    let frame = vec![7u8; len];
    let start = Instant::now();
    let at = |us: u64| start + Duration::from_micros(us);

    // What the same session does on its own, woken by `wake`.
    let alone = |wake: fn(&Session, u64) -> Option<u64>| {
        const T0: u64 = 1_000_000;
        let mut s = Session::new(cfg.clone());
        s.send_frame(T0, 1, Priority::Ref, &frame).unwrap();
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        let (mut now, mut wakes) = (T0, Vec::new());
        loop {
            while s.poll_transmit(now, &mut buf).is_some() {}
            match s.next_timeout_us(now) {
                Some(t) if t <= now + 1_000 => now = wake(&s, now).unwrap(),
                // The probe for a lost tail, or nothing.
                _ => return (wakes, s.stats()),
            }
            wakes.push(now - T0);
        }
    };
    let (wakes, sent) = alone(|s, now| s.next_wake_us(now));
    let (before, _) = alone(|s, now| s.next_timeout_us(now));

    let mut now = 0;
    eng.send_frame(at(now), id, 1, Priority::Ref, &frame)
        .unwrap();
    for &wake in &wakes {
        eng.service(at(now)).unwrap();
        let wait = eng.next_timeout(at(now)).expect("more to send");
        assert_eq!(
            now + wait.as_micros() as u64,
            wake,
            "{io:?}, {len} bytes, at {now}"
        );
        now = wake;
    }
    eng.service(at(now)).unwrap();
    let stats = eng.stats(id).unwrap();
    assert_eq!(stats.pkts_sent, sent.pkts_sent);
    assert_eq!(stats.repairs_proactive_sent, sent.repairs_proactive_sent);
    Some((now, before.last().copied().unwrap_or(0)))
}

#[test]
fn an_engine_wakes_for_the_last_batch_when_all_of_it_may_leave() {
    for io in [IoBackend::Epoll, IoBackend::Uring] {
        for (delivery_mode, ppm) in [
            (DeliveryMode::Tsbpd, 0),
            (DeliveryMode::Immediate, 0),
            (DeliveryMode::Immediate, 100_000),
        ] {
            let cfg = SessionConfig {
                max_bw_bps: 125_000_000,
                pacer_quantum_us: 350,
                delivery_mode,
                fec_mode: FecMode::FixedPpm(ppm),
                ..SessionConfig::default()
            };
            let (mut earlier, mut frames) = (0, 0);
            for len in (60_000..200_000).step_by(9_001) {
                let Some((done, before)) = play(io, &cfg, len) else {
                    println!("no {io:?} here");
                    continue;
                };
                assert!(done <= before, "{io:?}, {len} bytes: {done} {before}");
                earlier += u32::from(done < before);
                frames += 1;
            }
            println!("{io:?} {delivery_mode:?} {ppm} ppm: {earlier} of {frames} frames earlier");
            assert!(earlier * 2 >= frames, "{earlier} of {frames}");
        }
    }
}
