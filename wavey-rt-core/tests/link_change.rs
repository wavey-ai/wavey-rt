//! A sender whose link changes: the round trip grows in one step, or the link
//! is too narrow for a while. Afterwards it sends what it sent before.
//!
//! `examples/link_change.rs` prints the same cases as traces and tables.

#[path = "support/linksim.rs"]
mod linksim;

use linksim::{delays, quantile, run, LinkCase, Run};
use wavey_rt_core::{FecMode, FeedbackMode, RepairTiming, SessionConfig};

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

/// The second report that comes after the repeat of its packet corrects the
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

/// A link that loses nothing and keeps the order, but holds each packet up a
/// little, or is slow: the rest of a frame comes some ms after the receiver has
/// asked for it, once or twice. It waits longer then, and next to nothing is
/// sent twice. (With a first request that did not wait where the ends of frames
/// had only been slow it was 10 to 12 % of the packets with jitter, for ever.)
#[test]
fn a_frame_that_comes_slowly_is_not_asked_for() {
    for feedback in MODES {
        for (bytes, jitter_us, mbps) in [
            (9_000, 8_000, 0.0),
            (9_000, 15_000, 0.0),
            (20_833, 8_000, 0.0),
            (20_833, 15_000, 0.0),
            (3_400, 0, 0.93),
        ] {
            let (mut media, mut extra) = (0, 0);
            for seed in 0..4 {
                let cfg = SessionConfig {
                    feedback,
                    ..SessionConfig::mesh_video(200_000)
                };
                let c = LinkCase::new(cfg, S / 24, bytes, 20 * 24).then(0, 20_000, mbps, 0.0);
                let r = run(&LinkCase {
                    queue_bytes: 64_000,
                    jitter_us,
                    seed,
                    seed_rtt_us: 20_000,
                    ..c
                });
                let (m, e) = r.sent(2 * S, 20 * S);
                (media, extra) = (media + m, extra + e);
                assert_eq!(r.delays(0, 20 * S).1, 0, "seed {seed}: frames lost");
            }
            let id = format!("{feedback:?}, {bytes} bytes, {jitter_us} us, {mbps} Mbit/s");
            println!("{id}: {extra} for {media}");
            assert!(extra * 200 <= media, "{id}: {extra} for {media} packets");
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
    squeeze_with(feedback, fec_mode, queue_bytes, key, seed, 0.0)
}

/// The same on a link that loses `loss` of the packets besides.
fn squeeze_with(
    feedback: FeedbackMode,
    fec_mode: FecMode,
    queue_bytes: u64,
    key: usize,
    seed: u64,
    loss: f64,
) -> Run {
    let cfg = SessionConfig {
        feedback,
        fec_mode,
        ..SessionConfig::mesh_video(200_000)
    };
    let frame = (500_000.0 * (1.0 + seed as f64 * 0.013)) as usize / (23 + key);
    let c = LinkCase::new(cfg, S / 24, frame, 14 * 24)
        .then(0, 20_000, 20.0, loss)
        .then(3 * S + seed * 97_000, 20_000, 3.0, loss)
        .then(5 * S + seed * 131_000, 20_000, 20.0, loss);
    run(&LinkCase {
        queue_bytes,
        key_every: 24,
        key_bytes: key * frame,
        seed_rtt_us: 20_000,
        seed: seed + 1,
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

/// A round trip of 90 ms and 200 ms for a frame: there is time for one repeat
/// at best, and what completes a keyframe that did not fit the queue are the
/// repairs of the frames behind it. How many of the keyframes from 6 to 13 s
/// were never complete, one second after the link is back.
fn keyframes_lost(timing: RepairTiming, window: u16, mbps: f64, queue: u64, scale: usize) -> usize {
    let mut lost = 0;
    for seed in 0..6u64 {
        let cfg = SessionConfig {
            repair_timing: timing,
            fec_window: window,
            feedback: FeedbackMode::OnChange,
            ..SessionConfig::mesh_video(200_000)
        };
        let frame = scale * (16_700 + 200 * seed as usize);
        let c = LinkCase::new(cfg, S / 24, frame, 14 * 24)
            .then(0, 90_000, mbps, 0.0)
            .then(3 * S + seed * 97_000, 90_000, 3.0, 0.0)
            .then(5 * S + seed * 97_000, 90_000, mbps, 0.0);
        let r = run(&LinkCase {
            queue_bytes: queue,
            key_every: 24,
            key_bytes: 6 * frame,
            seed_rtt_us: 90_000,
            seed: seed + 1,
            ..c
        });
        let keys = r.frames.iter().step_by(24);
        lost += keys
            .filter(|f| (6 * S..13 * S).contains(&f.0) && f.1.is_none())
            .count();
    }
    lost
}

/// `FrameEnd` loses no more keyframes for good than `Spread` behind a queue
/// that holds less than half of one. (Of these 42 it lost up to all, for as
/// long as the stream went on: its repairs reached back 96 packets, or only
/// two frames for a keyframe of 235 packets, and left behind the frame, where
/// the queue was full again.)
#[test]
fn a_keyframe_that_does_not_fit_the_queue_is_brought_by_the_frames_behind_it() {
    use RepairTiming::{FrameEnd, Spread};
    for (window, mbps, queue, scale) in [
        (64, 20.0, 32_000, 1),
        (64, 10.0, 32_000, 1),
        (48, 20.0, 32_000, 1),
        (32, 20.0, 48_000, 1),
        (64, 60.0, 160_000, 3),
    ] {
        let [spread, frame_end] =
            [Spread, FrameEnd].map(|t| keyframes_lost(t, window, mbps, queue, scale));
        println!("{window} {mbps} {queue} {scale}: {spread} {frame_end}");
        assert!(
            frame_end <= spread + 1 && frame_end <= 6,
            "{window}, {mbps} Mbit/s, {queue}: {spread} {frame_end}"
        );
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

/// What the link is like after a squeeze, or after none.
#[derive(Clone, Copy)]
struct After {
    squeezed: bool,
    loss: f64,
    burst: f64,
    /// The round trip from 7 s on.
    rtt_us: u64,
    audio_us: u64,
}

const AFTER: After = After {
    squeezed: true,
    loss: 0.0,
    burst: 1.0,
    rtt_us: 20_000,
    audio_us: 0,
};

/// 24 frames a second of 18 packets over 20 Mbit/s, of which 3 are left from 3
/// to 5 s. From `loss_at` on the link loses packets.
fn after(feedback: FeedbackMode, a: After, loss_at: u64, seeds: u64) -> Vec<Run> {
    let mk = |seed| {
        let cfg = SessionConfig {
            feedback,
            ..SessionConfig::mesh_video(200_000)
        };
        let loss = |at| if at >= loss_at { a.loss } else { 0.0 };
        let mut c = LinkCase::new(cfg, S / 24, 20_833, 20 * 24).then(0, 20_000, 20.0, loss(0));
        if a.squeezed {
            c = c.then(3 * S, 20_000, 3.0, loss(3 * S));
        }
        c = c.then(5 * S, 20_000, 20.0, loss(5 * S));
        if loss_at > 5 * S && loss_at < 7 * S {
            c = c.then(loss_at, 20_000, 20.0, a.loss);
        }
        c = c.then(7 * S, a.rtt_us, 20.0, loss(7 * S));
        run(&LinkCase {
            queue_bytes: 64_000,
            burst: a.burst,
            audio_us: a.audio_us,
            seed_rtt_us: 20_000,
            seed,
            ..c
        })
    };
    (0..seeds).map(mk).collect()
}

/// `p` of the delays, and how many frames were lost, from `from_us` to
/// `to_us`, of the video or the audio of all these runs.
fn late(runs: &[Run], audio: bool, p: f64, from_us: u64, to_us: u64) -> (u64, usize) {
    let (mut all, mut lost) = (Vec::new(), 0);
    for r in runs {
        let (d, l) = delays(if audio { &r.audio } else { &r.frames }, from_us, to_us);
        all.extend(d);
        lost += l;
    }
    all.sort_unstable();
    (quantile(&all, p), lost)
}

/// Packets beside the media, in thousandths of it.
fn extra(runs: &[Run], from_us: u64, to_us: u64) -> u64 {
    let sent = runs.iter().map(|r| r.sent(from_us, to_us));
    let (media, extra) = sent.fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    extra * 1_000 / media
}

/// The link loses some packets after the squeeze, and there is audio in the same
/// session or none: the delays and the repairs are those of a link that never
/// was narrow. (The repairs went on for seconds, as the reports state a loss
/// that is an average, or there were none at all, for the audio neither.)
#[test]
fn a_link_once_squeezed_is_like_any_other() {
    for feedback in MODES {
        for loss in [0.003, 0.01, 0.03] {
            for audio_us in [0, 20_000] {
                let a = After {
                    loss,
                    audio_us,
                    ..AFTER
                };
                let runs = after(feedback, a, 5 * S, 12);
                let never = After {
                    squeezed: false,
                    ..a
                };
                let never = after(feedback, never, 5 * S, 12);
                let id = format!("{feedback:?}, loss {loss}, audio every {audio_us} us");
                for audio in [false, true] {
                    for p in [0.95, 0.99] {
                        let (x, lost) = late(&runs, audio, p, 7 * S, 20 * S);
                        let (y, _) = late(&never, audio, p, 7 * S, 20 * S);
                        assert!(x <= y + 3_000, "{id}, audio {audio}, {p}: {x} for {y}");
                        assert_eq!(lost, 0, "{id}, audio {audio}");
                    }
                }
                let (x, y) = (extra(&runs, 7 * S, 20 * S), extra(&never, 7 * S, 20 * S));
                assert!(x <= y * 3 / 2 + 50, "{id}: {x} other packets for {y}");
            }
        }
    }
}

/// With keyframes that do not fit the queue the reports state a loss of 20 %
/// and more for ever. Where packets get lost besides, that is no reason for
/// 1.7 repairs a packet either.
#[test]
fn a_squeeze_ends_where_packets_get_lost() {
    for feedback in MODES {
        for loss in [0.005, 0.01, 0.02] {
            let runs: Vec<Run> = (0..8)
                .map(|seed| squeeze_with(feedback, FecMode::Adaptive, 64_000, 6, seed, loss))
                .collect();
            let x = extra(&runs, 7 * S, 14 * S);
            assert!(x < 600, "{feedback:?}, loss {loss}: {x} for 1000 packets");
        }
    }
}

/// The round trip grows during an attempt to do without repairs, so that a
/// repeat comes too late: the repairs are back at once. (They stayed off.)
#[test]
fn a_longer_round_trip_ends_an_attempt() {
    for feedback in MODES {
        for (loss, loss_at) in [
            (0.005, 0),
            (0.002, 6_500_000),
            (0.005, 6_500_000),
            (0.01, 6_500_000),
        ] {
            let a = After {
                loss,
                rtt_us: 140_000,
                ..AFTER
            };
            let runs = after(feedback, a, loss_at, 12);
            let (p99, lost) = late(&runs, false, 0.99, 7 * S, 16 * S);
            let id = format!("{feedback:?}, loss {loss} from {loss_at}");
            assert!(lost <= 4, "{id}: {lost} frames lost");
            assert!(p99 <= 100_000, "{id}: {p99}");
        }
    }
}

/// The link begins to lose packets during an attempt: the requests bring the
/// repairs back within 200 ms, as many as on a link that never was narrow.
#[test]
fn loss_in_an_attempt_gets_its_repairs() {
    for feedback in MODES {
        for (loss, burst) in [(0.05, 1.0), (0.2, 1.0), (0.1, 24.0)] {
            let a = After {
                loss,
                burst,
                ..AFTER
            };
            let runs = after(feedback, a, 6 * S, 12);
            let never = After {
                squeezed: false,
                ..a
            };
            let never = after(feedback, never, 6 * S, 12);
            let id = format!("{feedback:?}, loss {loss} x {burst}");
            let before = extra(&runs, 5 * S + S / 2, 6 * S);
            assert!(before < 50, "{id}: {before}, no attempt");
            let first = |r: &[Run]| extra(r, 6 * S + S / 5, 7 * S);
            let (x, y) = (first(&runs), first(&never));
            assert!(x >= y, "{id}: {x} for {y} within the first second");
            let (x, lost) = late(&runs, false, 0.95, 6 * S + S / 2, 20 * S);
            let (y, never_lost) = late(&never, false, 0.95, 6 * S + S / 2, 20 * S);
            assert!(x <= y + 3_000, "{id}: {x} for {y}");
            assert!(lost <= never_lost + 5, "{id}: {lost} for {never_lost} lost");
        }
    }
}

/// Bursts that the repairs rebuild, over a delay that rises and falls all the
/// time, or a round trip that gets shorter: no queue came with this loss, so
/// none has gone. (A third of the repairs were missing, and a third more frames
/// were lost.)
#[test]
fn repairs_that_work_outlast_a_delay_that_falls() {
    for feedback in MODES {
        for (loss, rtt_ms, least) in [
            (0.06, None, 780),
            (0.15, None, 1_490),
            (0.15, Some(60), 1_490),
            (0.15, Some(80), 1_490),
        ] {
            let (mut media, mut ahead) = (0, 0);
            for seed in 0..12 {
                let cfg = SessionConfig {
                    feedback,
                    ..SessionConfig::mesh_video(170_000)
                };
                let mut c = LinkCase::new(cfg, S / 400, 1_000, 16 * 400);
                c = match rtt_ms {
                    Some(ms) => c
                        .then(0, ms * 1_000, 0.0, loss)
                        .then(4 * S, 20_000, 0.0, loss),
                    // From 20 to 96 ms and back, every 2 s.
                    None => (0..160).fold(c, |c, i| {
                        c.then(i * S / 10, 20_000 + i % 20 * 4_000, 0.0, loss)
                    }),
                };
                let r = run(&LinkCase {
                    burst: 24.0,
                    jitter_us: 5_000,
                    seed,
                    seed_rtt_us: 20_000,
                    ..c
                });
                media += r.sent(4 * S, 16 * S).0;
                let sent = |at| r.at(at).tx.repairs_proactive_sent;
                ahead += sent(16 * S) - sent(4 * S);
            }
            let x = ahead * 1_000 / media;
            let id = format!("{feedback:?}, loss {loss}, from {rtt_ms:?} ms");
            assert!(x >= least, "{id}: {x} of {least} for 1000 packets");
        }
    }
}

/// A fixed rate of repairs is what the application asks for, squeeze or not.
#[test]
fn a_fixed_rate_of_repairs_stays() {
    let r = squeeze(MODES[1], FecMode::FixedPpm(400_000), 64_000, 6, 0);
    let sent = |at| r.at(at).tx.repairs_proactive_sent;
    let (media, _) = r.sent(5 * S, 14 * S);
    let ahead = sent(14 * S) - sent(5 * S);
    assert!(ahead * 1_000 >= media * 390, "{ahead} for {media} packets");
}
