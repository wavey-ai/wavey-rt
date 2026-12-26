//! A sender whose link changes: the round trip grows in one step, or the link
//! is too narrow for a while. Afterwards it sends what it sent before.
//!
//! `examples/link_change.rs` prints the same cases as traces and tables.

#[path = "support/linksim.rs"]
mod linksim;

use linksim::{run, LinkCase, Run};
use wavey_rt_core::{FecMode, FeedbackMode, SessionConfig};

const S: u64 = 1_000_000;
const MODES: [FeedbackMode; 2] = [FeedbackMode::Steady, FeedbackMode::OnChange];

fn step(feedback: FeedbackMode, interval_us: u64, bytes: usize, rtt_ms: u64) -> Run {
    let cfg = SessionConfig {
        feedback,
        ..SessionConfig::mesh_video(600_000)
    };
    let frames = (7 * S / interval_us) as u32;
    let c = LinkCase::new(cfg, interval_us, bytes, frames)
        .then(0, 20_000, 0.0, 0.0)
        .then(2 * S, rtt_ms * 1_000, 0.0, 0.0);
    run(&LinkCase {
        seed_rtt_us: 20_000,
        ..c
    })
}

/// The first report that comes after the repeat of its packet corrects the
/// estimate. (The estimate stayed at 20 ms, and one packet of every frame was
/// sent twice or more often, for ever.)
#[test]
fn a_longer_round_trip_is_learnt() {
    for feedback in MODES {
        for (interval_us, bytes) in [(S / 24, 9_000), (S / 10, 100), (S / 5, 100)] {
            for rtt_ms in [40, 60, 80, 200] {
                let r = step(feedback, interval_us, bytes, rtt_ms);
                let id = format!("{feedback:?}, {interval_us} us, to {rtt_ms} ms");
                assert_eq!(r.sent(S, 2 * S).1, 0, "{id}: before");
                let (_, extra) = r.sent(2 * S, 7 * S);
                assert!(extra <= 16, "{id}: {extra} repeats");
                let (media, late) = r.sent(4 * S, 7 * S);
                assert!(media > 10 && late == 0, "{id}: still {late} repeats");
                let srtt = u64::from(r.at(7 * S).tx.srtt_us);
                let off = srtt.abs_diff(rtt_ms * 1_000);
                assert!(off < rtt_ms * 1_000 / 5, "{id}: srtt {srtt}");
                assert_eq!(r.delays(0, 7 * S).1, 0, "{id}: frames lost");
            }
        }
    }
}

/// 4 Mbit/s with a keyframe every second, `key` times as long as the other
/// frames, over 20 Mbit/s, of which 3 are left from 3 to 5 s.
fn squeeze(
    feedback: FeedbackMode,
    fec_mode: FecMode,
    queue_bytes: u64,
    key: usize,
    seed: u64,
) -> Run {
    let cfg = SessionConfig {
        feedback,
        fec_mode,
        ..SessionConfig::mesh_video(200_000)
    };
    let frame = (500_000.0 * (1.0 + seed as f64 * 0.013)) as usize / (23 + key);
    let c = LinkCase::new(cfg, S / 24, frame, 14 * 24)
        .then(0, 20_000, 20.0, 0.0)
        .then(3 * S + seed * 97_000, 20_000, 3.0, 0.0)
        .then(5 * S + seed * 131_000, 20_000, 20.0, 0.0);
    run(&LinkCase {
        queue_bytes,
        key_every: 24,
        key_bytes: key * frame,
        seed_rtt_us: 20_000,
        ..c
    })
}

/// Proactive repairs end soon after the link is back. (They were 1.6 for each
/// packet from then on: with them a keyframe did not fit the queue, and what
/// it lost kept them up. Without keyframes it took seconds until the average
/// had forgotten the loss.)
#[test]
fn repairs_do_not_outlast_a_squeeze() {
    for feedback in MODES {
        for (queue, key) in [(64_000, 6), (128_000, 6), (64_000, 1), (128_000, 1)] {
            let (mut media, mut ahead) = (0, 0);
            for seed in 0..4 {
                let r = squeeze(feedback, FecMode::Adaptive, queue, key, seed);
                media += r.sent(7 * S, 14 * S).0;
                let sent = |at| r.at(at).tx.repairs_proactive_sent;
                ahead += sent(14 * S) - sent(7 * S);
            }
            let id = format!("{feedback:?}, queue of {queue} bytes, keyframes x {key}");
            assert!(media > 10_000, "{id}: {media}");
            assert!(ahead * 50 < media, "{id}: {ahead} for {media} packets");
        }
    }
}

/// What a keyframe lost is sent once more, not twice. (12 % of the repeats
/// were not needed, and 25 % with reports on change.)
#[test]
fn repeats_on_their_way_are_not_sent_again() {
    for feedback in MODES {
        let (mut repeats, mut twice) = (0, 0);
        for seed in 0..4 {
            let r = squeeze(feedback, FecMode::Off, 64_000, 6, seed);
            let (a, b) = (r.at(7 * S), r.at(14 * S));
            repeats += b.tx.pkts_rexmit - a.tx.pkts_rexmit;
            twice += b.rx.pkts_dup + b.rx.pkts_belated - a.rx.pkts_dup - a.rx.pkts_belated;
        }
        assert!(repeats > 500, "{feedback:?}: {repeats}");
        assert!(twice * 50 < repeats, "{feedback:?}: {twice} of {repeats}");
    }
}

/// A link that does lose packets keeps its repairs, though the round trip
/// varies as if there were a queue: a tenth fewer at most than from a sender
/// that never does without.
#[test]
fn a_lossy_link_keeps_its_repairs() {
    for feedback in MODES {
        for (loss, burst, percent) in [
            (0.1, 1.0, [39, 28]),
            (0.2, 1.0, [51, 41]),
            (0.35, 1.0, [90, 80]),
            (0.3, 4.0, [116, 134]),
        ] {
            let streams = [(S / 60, 9_000), (S / 400, 1_000)];
            for ((interval_us, bytes), percent) in streams.into_iter().zip(percent) {
                let (mut media, mut ahead) = (0, 0);
                for seed in 0..4 {
                    let cfg = SessionConfig {
                        feedback,
                        ..SessionConfig::mesh_video(150_000)
                    };
                    let frames = (6 * S / interval_us) as u32;
                    let c =
                        LinkCase::new(cfg, interval_us, bytes, frames).then(0, 20_000, 0.0, loss);
                    let r = run(&LinkCase {
                        burst,
                        jitter_us: 10_000,
                        seed,
                        seed_rtt_us: 20_000,
                        ..c
                    });
                    media += r.sent(S, 6 * S).0;
                    let sent = |at| r.at(at).tx.repairs_proactive_sent;
                    ahead += sent(6 * S) - sent(S);
                }
                let id = format!("{feedback:?}, loss {loss} x {burst}, {interval_us} us");
                let least = media * percent * 9 / 1_000;
                assert!(ahead >= least, "{id}: {ahead} of {least} for {media}");
            }
        }
    }
}

/// Bursts that the repairs rebuild, so that the receiver asks for nothing, and
/// clean spells between them. (Taking that silence for a link without loss
/// halved the repairs of the shorter bursts.)
#[test]
fn bursts_that_repairs_rebuild_keep_them() {
    for feedback in MODES {
        for (loss, burst, percent) in [(0.01, 24.0, 38), (0.06, 24.0, 87), (0.06, 64.0, 62)] {
            let (mut media, mut ahead) = (0, 0);
            for seed in 0..8 {
                let cfg = SessionConfig {
                    feedback,
                    ..SessionConfig::mesh_video(90_000)
                };
                let c = LinkCase::new(cfg, S / 400, 1_000, 20 * 400).then(0, 20_000, 0.0, loss);
                let r = run(&LinkCase {
                    burst,
                    jitter_us: 5_000,
                    seed,
                    seed_rtt_us: 20_000,
                    ..c
                });
                media += r.sent(S, 20 * S).0;
                let sent = |at| r.at(at).tx.repairs_proactive_sent;
                ahead += sent(20 * S) - sent(S);
            }
            let id = format!("{feedback:?}, loss {loss} x {burst}");
            let least = media * percent * 9 / 1_000;
            assert!(ahead >= least, "{id}: {ahead} of {least} for {media}");
        }
    }
}
