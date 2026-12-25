//! `Session::next_wake_us`: a caller that sleeps by it sends the same
//! datagrams in the same order as one that sleeps by `next_timeout_us`, has
//! the last one of a frame out no later and wakes no more often: with and
//! without proactive repairs, and with a second path that gets copies.

use wavey_rt_core::path::PathPolicy;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{DeliveryMode, FecMode, Priority, RepairTiming, Session, SessionConfig};

#[derive(Default)]
struct Sent {
    /// Path, first byte (the kind) and sequence number of every datagram.
    datagrams: Vec<(u8, u8, [u8; 4])>,
    /// Per burst of frames, when its last datagram left, repairs and all.
    done_us: Vec<u64>,
    wakes: u32,
}

/// Sends the frames of `lens`, `at_once` of them every 40 ms, on `paths`
/// paths; every wake comes `late` µs after it was asked for.
fn send(
    cfg: &SessionConfig,
    (lens, at_once, paths): (&[usize], usize, u8),
    late: u64,
    wake: fn(&Session, u64) -> Option<u64>,
) -> Sent {
    let mut tx = Session::new(cfg.clone());
    for id in 0..paths {
        let peer = ([10, 0, 0, id], 9_000).into();
        assert!(tx.paths_mut().add_or_update(id, peer, 0));
    }
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    let mut sent = Sent::default();
    for (i, burst) in lens.chunks(at_once).enumerate() {
        let start = 1_000 + i as u64 * 40_000;
        tx.note_tx_idle(start);
        for (k, &len) in burst.iter().enumerate() {
            let prio = [Priority::Ref, Priority::Idr][(i + k) % 2];
            tx.send_frame(start, (i * at_once + k) as u32, prio, &vec![7u8; len])
                .unwrap();
        }
        let (mut now, mut done) = (start, start);
        loop {
            while let Some((path, n)) = tx.poll_transmit(now, &mut buf) {
                assert!(n > 12);
                let seq = [buf[8], buf[9], buf[10], buf[11]];
                sent.datagrams.push((path, buf[0], seq));
                done = now;
            }
            let timeout = tx.next_timeout_us(now).unwrap_or(u64::MAX);
            if timeout > now + 1_000 {
                // Nothing left but the probe for a lost tail, some ms away.
                break;
            }
            let at = wake(&tx, now).unwrap();
            assert!(at > now && at <= timeout);
            now = at + late;
            sent.wakes += 1;
        }
        sent.done_us.push(done);
    }
    sent
}

/// Plays both callers for frames of many sizes. Returns how many bursts had
/// their last datagram out earlier, of how many.
fn compare(cfg: &SessionConfig, at_once: usize, paths: u8) -> (u32, u32) {
    let (mut earlier, mut bursts) = (0, 0);
    for late in [0, 10, 30, 70] {
        for run in 0..12 {
            let lens: Vec<usize> = (0..24)
                .map(|i| 1_000 + (run * 24 + i) * 7_919 * 13 % 150_000 / at_once)
                .collect();
            let play = |wake| send(cfg, (&lens, at_once, paths), late, wake);
            let old = play(|s, now| s.next_timeout_us(now));
            let new = play(|s, now| s.next_wake_us(now));
            let what = format!(
                "{:?} {:?} {:?}, {} B/s, {at_once} frames at once on {paths} paths, {late} us late, run {run}: {} wakes, before {}",
                cfg.delivery_mode, cfg.fec_mode, cfg.path_policy, cfg.max_bw_bps, new.wakes, old.wakes
            );
            assert!(new.datagrams == old.datagrams, "{what}");
            assert!(new.wakes <= old.wakes, "{what}");
            for (n, o) in new.done_us.iter().zip(&old.done_us) {
                assert!(n <= o, "{what}: {n} > {o}");
                earlier += u32::from(n < o);
                bursts += 1;
            }
        }
    }
    (earlier, bursts)
}

const RATES: [(u64, u64); 4] = [
    (12_500_000, 350),
    (125_000_000, 350),
    (250_000_000, 100),
    (500_000_000, 100),
];

#[test]
fn the_last_datagram_of_a_frame_leaves_earlier_with_no_more_wakes() {
    for (max_bw_bps, pacer_quantum_us) in RATES {
        for at_once in [1, 3, 8] {
            let cfg = SessionConfig {
                max_bw_bps,
                pacer_quantum_us,
                fec_mode: FecMode::Off,
                ..SessionConfig::default()
            };
            let (earlier, bursts) = compare(&cfg, at_once, 1);
            assert!(earlier * 2 > bursts, "{max_bw_bps}: {earlier} of {bursts}");
        }
    }
}

/// Repairs leave with the frame they belong to: a caller that got up for the
/// last packets alone would have to sleep again for them.
#[test]
fn repairs_are_part_of_the_last_batch() {
    for (max_bw_bps, pacer_quantum_us) in RATES {
        let (mut earlier, mut bursts) = (0, 0);
        for delivery_mode in [
            DeliveryMode::Tsbpd,
            DeliveryMode::Immediate,
            DeliveryMode::Auto,
        ] {
            for ppm in [20_000, 50_000, 100_000, 250_000, 400_000] {
                // With 1 ms of latency every tail is closed in any mode.
                for (latency_us, repair_timing) in [
                    (1_000, RepairTiming::Spread),
                    (120_000, RepairTiming::Spread),
                    (1_000, RepairTiming::FrameEnd),
                    (120_000, RepairTiming::FrameEnd),
                ] {
                    let cfg = SessionConfig {
                        repair_timing,
                        max_bw_bps,
                        pacer_quantum_us,
                        delivery_mode,
                        latency_us,
                        fec_mode: FecMode::FixedPpm(ppm),
                        ..SessionConfig::default()
                    };
                    for at_once in [1, 3, 8] {
                        let (e, b) = compare(&cfg, at_once, 1);
                        (earlier, bursts) = (earlier + e, bursts + b);
                    }
                }
            }
        }
        println!("{max_bw_bps} B/s: {earlier} of {bursts} earlier");
    }
}

/// So are the copies for a second path.
#[test]
fn copies_are_part_of_the_last_batch() {
    for (max_bw_bps, pacer_quantum_us) in RATES {
        for path_policy in [
            PathPolicy::BestPath,
            PathPolicy::FullDuplicate,
            PathPolicy::BondedWithCriticalDup,
        ] {
            for ppm in [0, 100_000] {
                let cfg = SessionConfig {
                    max_bw_bps,
                    pacer_quantum_us,
                    path_policy,
                    fec_mode: FecMode::FixedPpm(ppm),
                    ..SessionConfig::default()
                };
                let (e, b) = compare(&cfg, 1, 2);
                println!("{max_bw_bps} B/s, {path_policy:?}, {ppm} ppm: {e} of {b} earlier");
            }
        }
    }
}

#[test]
fn without_a_frame_to_send_it_is_the_timeout() {
    let mut s = Session::new(SessionConfig::default());
    assert_eq!(s.next_wake_us(5), s.next_timeout_us(5));
    s.send_frame(10, 0, Priority::Ref, &[1; 100]).unwrap();
    assert_eq!(s.next_wake_us(10), Some(10));
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    while s.poll_transmit(10, &mut buf).is_some() {}
    assert_eq!(s.next_wake_us(10), s.next_timeout_us(10));
}
