//! What server-uring holds ([`Hold`]) when the options do not say.
//!
//! It holds what server-mio holds (`DEFAULT_HOLD`), and with one shard also
//! the trains of several datagrams that video makes. Between two machines
//! with virtio cards, one shard, against a submit for every train (CPU of
//! the server process, 8 interleaved runs a side, 95% intervals):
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
//! servers with more shards hold (`DEFAULT_HOLD`; same machines, 8 to 10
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
//! With 8 shards it is a trade, so it stays an option (`--hold-pkts 64
//! --hold-kb 64`): 128 viewers of 4 Mbit/s took 6% less CPU, 512 some 14%
//! less (2 runs), but p99 came up to 0.03 ms later with 128, and the median
//! 0.06 and 0.17 ms later with 512 and 1,280 (see `DEFAULT_HOLD`). From 2 to
//! 7 shards nothing was measured between machines.

use super::{parse_hold_or, Hold, DEFAULT_HOLD};

/// One shard: any trains, up to 32 or 64 kB.
const ONE_SHARD: Hold =
    if cfg!(target_os = "linux") { Hold { trains: 32, bytes: 64 << 10, pkts: usize::MAX } } else { Hold::NONE };

/// The limits of a server-uring with `shards` shards.
pub(crate) fn parse_ring_hold(args: &[String], shards: usize) -> Hold {
    parse_hold_or(args, if shards == 1 { ONE_SHARD } else { DEFAULT_HOLD })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shard_holds_video_and_options_win() {
        let hold = |s: &str, shards| parse_ring_hold(&s.split_whitespace().map(str::to_string).collect::<Vec<_>>(), shards);
        assert_eq!(hold("", 1), ONE_SHARD);
        assert_eq!(hold("", 2), DEFAULT_HOLD);
        assert_eq!(hold("", 8), DEFAULT_HOLD);
        assert_eq!(hold("--hold-pkts 1", 1), Hold { pkts: 1, ..ONE_SHARD });
        assert_eq!(hold("--hold-trains 1", 1).trains, 1);
        for shards in [1, 8] {
            assert_eq!(hold("--uring-batch-kb 0", shards), Hold::NONE);
            assert_eq!(hold("--uring-batch-kb 256", shards), Hold { trains: usize::MAX, bytes: 256 << 10, pkts: usize::MAX });
        }
    }
}
