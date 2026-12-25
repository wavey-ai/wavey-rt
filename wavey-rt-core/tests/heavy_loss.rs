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

use wavey_rt_core::{FecMode, SessionLimits};
use wiresim::{simulate, SimCase};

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
    let free = SessionLimits {
        decoder_rows_per_ms: u32::MAX,
        decoder_rows_burst: u32::MAX,
        decoder_rows_per_turn: u32::MAX,
        decoder_bytes: u32::MAX,
        nak_lookups_per_ms: u32::MAX,
        nak_lookups_burst: u32::MAX,
        ..SessionLimits::default()
    };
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
