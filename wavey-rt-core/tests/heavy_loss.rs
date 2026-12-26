//! Links that lose more than the repairs make up for.
//!
//! Hundreds of repair equations then wait in the decoder for resends, and what
//! it does with them decides how many frames are whole at their deadline. The
//! limits are the bad frames of commit c3cdaf9 on the same runs. The decoder
//! has 0, 0, 20 and 23; one that gave up its oldest equations first had 207
//! and 358 in the cases with a fixed ratio.

#[allow(dead_code)]
#[path = "support/wiresim.rs"]
mod wiresim;

use wavey_rt_core::{DeliveryMode, FecMode, RepairTiming, SessionLimits};
use wiresim::{no_limits, simulate, Pace, SimCase};

fn bad_frames(c: &SimCase, seeds: std::ops::Range<u64>) -> u64 {
    std::thread::scope(|s| {
        let runs: Vec<_> = seeds
            .map(|seed| s.spawn(move || simulate(c, 0xABCD ^ seed).frames_bad))
            .collect();
        runs.into_iter().map(|run| run.join().unwrap()).sum()
    })
}

#[test]
fn bad_frames_are_no_more_than_before() {
    let fixed = |rtt, latency, loss, ppm| SimCase {
        fec_mode: FecMode::FixedPpm(ppm),
        ..SimCase::new(rtt, latency, loss, 80.0)
    };
    let bursty = |rtt, latency, loss, rate| SimCase {
        burst_len: 4.0,
        secs: 2,
        ..SimCase::new(rtt, latency, loss, rate)
    };
    let cases = [
        (
            "25% loss, 20% repairs, latency 625",
            fixed(250, 625, 25.0, 200_000),
            33,
        ),
        (
            "25% loss, 20% repairs, latency 312",
            fixed(250, 312, 25.0, 200_000),
            120,
        ),
        (
            "35% loss in bursts, adaptive, 320M",
            bursty(150, 375, 35.0, 320.0),
            66,
        ),
        (
            "25% loss in bursts, adaptive, 500M",
            bursty(150, 375, 25.0, 500.0),
            151,
        ),
    ];
    for (name, case, limit) in cases {
        let bad = bad_frames(&case, 11..15);
        println!("{name}: {bad} bad frames, limit {limit}");
        assert!(bad <= limit, "{name}: {bad} bad frames, limit {limit}");
    }
}

/// What a hostile peer may cost is limited; an honest one must not notice.
/// Fast streams that lose a quarter and arrive 9 ms out of order ask the most
/// of the decoder: each of these was changed by 4,096 row operations a
/// millisecond, the first from 30 late frames of 48 to 43.
#[test]
fn the_limits_on_hostile_work_change_no_honest_stream() {
    let free = no_limits();
    // Numbers and seeds of the full grid of `examples/wire_diffsim.rs`.
    for (n, rtt, latency) in [
        (2_874u64, 3, 32),
        (4_314, 6, 44),
        (6_330, 100, 250),
        (7_194, 100, 420),
    ] {
        let case = |limits| SimCase {
            burst_len: 4.0,
            outage_ms: 30,
            outage_every_ms: 1_500,
            secs: 2,
            jitter_us: 9_000,
            limits,
            ..SimCase::new(rtt, latency, 25.0, 320.0)
        };
        let run = |limits| simulate(&case(limits), 0xCAFE_BABE ^ n);
        let (with, without) = (run(SessionLimits::default()), run(free));
        println!(
            "stream {n}: {} late frames, {} without limits",
            with.frames_bad, without.frames_bad
        );
        assert_eq!(with.wire_hash, without.wire_hash, "stream {n}");
    }
}

/// The same for streams that are not held to the default 1 Gbit/s, which is
/// how `MediaLane::Video4k` sends: what is lost and arrives out of order grows
/// with the rate, and so does what the decoder has to do. (A limit by time
/// alone made half to nearly all frames of these late.) A receiver that takes
/// a turn every millisecond has the losses of a whole frame to recover in one.
/// Nor does it matter where the repairs of a frame leave.
#[test]
fn nor_does_a_stream_that_is_faster() {
    let video = SimCase {
        pace: Pace::MeshVideo,
        mode: DeliveryMode::Immediate,
        jitter_us: 9_000,
        ..SimCase::new(30, 60, 25.0, 600.0)
    };
    let unpaced = |rate| SimCase {
        pace: Pace::None,
        jitter_us: 9_000,
        ..SimCase::new(30, 60, 25.0, rate)
    };
    let cases = [
        ("mesh video, 600 Mbit/s", video),
        ("not paced, 250 Mbit/s", unpaced(250.0)),
        ("not paced, 300 Mbit/s", unpaced(300.0)),
        (
            "not paced, 300 Mbit/s, a receiver that is busy",
            SimCase {
                turn_us: 10_000,
                ..unpaced(300.0)
            },
        ),
        (
            "mesh video, 600 Mbit/s, bursts, turns of a millisecond",
            SimCase {
                burst_len: 4.0,
                jitter_us: 20_000,
                turn_us: 1_000,
                ..video
            },
        ),
        (
            "mesh video, 100 Mbit/s",
            SimCase {
                rate_mbps: 100.0,
                ..video
            },
        ),
    ];
    std::thread::scope(|s| {
        let timings = [RepairTiming::Spread, RepairTiming::FrameEnd];
        for ((name, case), timing) in cases.iter().flat_map(|c| timings.map(|t| (c, t))) {
            s.spawn(move || {
                let run = |limits| {
                    let case = SimCase {
                        secs: 1,
                        limits,
                        repair_timing: [timing; 2],
                        ..*case
                    };
                    simulate(&case, 7)
                };
                let (with, without) = (run(SessionLimits::default()), run(no_limits()));
                println!(
                    "{name}, {timing:?}: {} of {} late, {} without limits",
                    with.frames_bad, with.frames_total, without.frames_bad
                );
                assert_eq!(with, without, "{name}, {timing:?}");
            });
        }
    });
}

/// Packets that overtake each other by up to 20 ms: most of a frame still
/// comes in behind its first repairs. Waiting for its end then costs more
/// frames than it saves (107 late of 576, and 85 with `Spread`).
/// (How many are late in 24 streams is chance: from 70 to 87 with `FrameEnd`
/// for a tenth of a percent more repairs. In 480 streams it was 1,597, and
/// 1,753 with `Spread`.)
#[test]
fn frame_end_makes_no_more_frames_late_where_packets_overtake_each_other_widely() {
    let late = |timing| {
        let case = SimCase {
            pace: Pace::MeshVideo,
            mode: DeliveryMode::Immediate,
            jitter_us: 20_000,
            secs: 1,
            repair_timing: [timing; 2],
            ..SimCase::new(30, 60, 25.0, 200.0)
        };
        let next = std::sync::atomic::AtomicU64::new(100);
        std::thread::scope(|s| {
            let runs: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        let mut late = 0;
                        loop {
                            let seed = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if seed >= 220 {
                                return late;
                            }
                            late += simulate(&case, seed).frames_bad;
                        }
                    })
                })
                .collect();
            runs.into_iter().map(|r| r.join().unwrap()).sum::<u64>()
        })
    };
    let (spread, frame_end) = (late(RepairTiming::Spread), late(RepairTiming::FrameEnd));
    println!("late: {spread} with Spread, {frame_end} with FrameEnd");
    assert!(frame_end <= spread, "{frame_end} > {spread}");
}
