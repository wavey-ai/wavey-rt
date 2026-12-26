//! What server-uring holds ([`Hold`]) when the options do not say: video
//! trains as well, which server-mio sends one by one (`DEFAULT_HOLD`). With
//! several shards 32 trains or 256 kB, with one shard 128 kB.
//!
//! **Several shards.** Two labs of 26 December 2026, each a server with 8
//! shards and a real network card and viewers in two other regions, 256 to
//! 2,048 of them in nine cases, against a submit for every train
//! (`docs/real-world-tests/evidence/2026-12-26-rust-vs-blood`; 36 pairs of
//! runs, 95% intervals; delays from the contributor's stamp, in ms):
//!
//! ```text
//!                      256 kB, nine cases      64 kB, three of them
//! CPU               -34.0% [-34.9, -33.1]     -32.2% [-33.4, -30.8]
//! median            -0.35  [-0.51, -0.23]     -0.34  [-0.57, -0.25]
//! last viewer, p50  -1.7   [-2.3,  -1.1]      -1.5   [-2.0,  -1.0]
//! first viewer, p50 -0.04  [-0.13, +0.04]     -0.17  [-0.29, -0.06]
//! ```
//!
//! In those three cases 256 kB took 7.4% [6.4, 8.4] less CPU than 64 kB, and
//! the median came no later that could be shown (+0.11 [-0.06, +0.24]). Peak
//! memory: 3.4% more than without. (On 25 December, with fewer runs in one data
//! centre, 48 kB had delivered 0.06 to 0.17 ms later at the median.)
//!
//! Where a send costs next to nothing there is less to gain, and the wait
//! shows. Between two network namespaces (veth), 4 shards, video, against
//! what they held before (`DEFAULT_HOLD`, for video much the same as a submit
//! for every train; 12 pairs of runs a case):
//!
//! ```text
//! viewers x Mbit/s          CPU         median, ms        last viewer, p50
//! 64 x 2       -1.5% [-1.8, -0.6]     level              -13% [-15,  -7]
//! 256 x 2      -3.3% [-5.4, -3.0]     +0.02 [+0.01, +0.02]   -22% [-24, -19]
//! 1024 x 2     -3.9% [-6.5, -1.1]     -0.03 [-0.05, -0.00]    level
//! 512 x audio               level     level                   level
//! ```
//!
//! The first viewer of video got a frame 0.005 to 0.03 ms later there, and the
//! p99 of 256 viewers was 0.015 ms later. With a card there is more to win.
//!
//! With 2 shards there it saves more (another program, 14 pairs a case): 128 x 2
//! -16% [-18, -11], 400 x 2 -21% [-24, -11], 32 x 10 -5% [-7, -4], 400 x audio
//! level. The median came 0.08 and 0.21 ms sooner with 128 and 400 viewers of
//! video, the first viewer 0.02 to 0.03 ms later.
//!
//! **One shard.** 32 trains or 64 kB, between two machines with virtio cards,
//! against a submit for every train (CPU of the server process, 8 interleaved
//! runs a side, 95% intervals):
//!
//! ```text
//! viewers x Mbit/s          CPU                 p95                 last viewer, p95
//! 1 x 4                level                level                              -
//! 16 x 4       -3.0% [-4.5, -1.4]           level        -17% [-25,  -8]
//! 64 x 4        -16% [-18,  -15]    -9% [-13, -4]        -39% [-46, -32]
//! 32 x 15      -5.4% [-8.4, -2.4]           level                  level
//! ```
//!
//! The median and p99 were level or sooner; the first viewer of a frame got
//! it 0.01 to 0.03 ms later. With more viewers, and with loss, against what
//! servers with more shards held then (`DEFAULT_HOLD`; same machines, 8 to 10
//! pairs of runs):
//!
//! ```text
//! 128 x 4            -23% [-27, -20]   -22% [-24, -20]   -43% [-48, -39]
//! 256 x 4            -23% [-28, -17]   -33% [-36, -30]   -48% [-52, -44]
//! 512 x 4            -16% [-19, -14]   -38% [-41, -35]   -49% [-52, -46]
//! 16 x 4, 1% lost    -21% [-30, -12]   -18% [-27,  -8]   -37% [-50, -22]
//! 64 x 4, 1% lost    -42% [-47, -37]   -37% [-41, -32]             level
//! 512 x audio                  level             level             level
//! 8 x 40                       level             level                 -
//! ```
//!
//! p99 was 20 to 39% sooner with 128 to 512 viewers and not resolved with
//! loss. Over loopback the gain is smaller (128 viewers level, 256 -7%), and
//! the median of 32 x 15 was 0.004 ms later there.
//!
//! 128 kB of any trains against that, between two namespaces (veth, two series
//! of 12 pairs): 512 viewers of audio take 6 and 8% less CPU, for which the
//! limit of 32 trains is gone; of video 0 to 3% less, but for 16 viewers (+0.9%
//! [-0.5, +2.2], 48 pairs). The last viewer comes sooner and the median no
//! later, the first viewer up to 0.01 ms later (audio 0.02). With 256 kB the
//! median of 64 viewers came 0.007 ms later, for 3% less CPU.

use super::{parse_hold_or, Hold};

/// One shard: 128 kB of any trains.
const ONE_SHARD: Hold =
    if cfg!(target_os = "linux") { Hold { trains: usize::MAX, bytes: 128 << 10, pkts: usize::MAX } } else { Hold::NONE };

/// Several shards: 256 kB of any trains (what the ring's memory takes), which
/// is fewer than 32 of video. 32 of audio are what they held before: more had
/// gained nothing (`DEFAULT_HOLD`). The figures above are without that limit.
const SEVERAL_SHARDS: Hold =
    if cfg!(target_os = "linux") { Hold { trains: 32, bytes: 256 << 10, pkts: usize::MAX } } else { Hold::NONE };

/// The limits of a server-uring with `shards` shards.
pub(crate) fn parse_ring_hold(args: &[String], shards: usize) -> Hold {
    parse_hold_or(args, if shards == 1 { ONE_SHARD } else { SEVERAL_SHARDS })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_number_of_shards_holds_video_and_options_win() {
        let hold = |s: &str, shards| parse_ring_hold(&s.split_whitespace().map(str::to_string).collect::<Vec<_>>(), shards);
        // Frames of 4 Mbit/s (21 kB) for so many viewers wait for each other.
        #[cfg(target_os = "linux")]
        for (shards, viewers) in [(1, 6), (2, 12), (8, 12)] {
            let h = hold("", shards);
            assert!(h.trains > viewers && h.pkts >= 16 && h.bytes > viewers * 21_000, "{shards} shards: {h:?}");
        }
        assert_eq!(hold("", 1), ONE_SHARD);
        assert_eq!(hold("", 2), SEVERAL_SHARDS);
        assert_eq!(hold("", 8), SEVERAL_SHARDS);
        assert_eq!(hold("--hold-pkts 1", 1), Hold { pkts: 1, ..ONE_SHARD });
        assert_eq!(hold("--hold-trains 1", 1).trains, 1);
        assert_eq!(hold("--hold-kb 64", 8), Hold { bytes: 64 << 10, ..SEVERAL_SHARDS });
        for shards in [1, 8] {
            assert_eq!(hold("--uring-batch-kb 0", shards), Hold::NONE);
            assert_eq!(hold("--uring-batch-kb 256", shards), Hold { trains: usize::MAX, bytes: 256 << 10, pkts: usize::MAX });
        }
    }
}
