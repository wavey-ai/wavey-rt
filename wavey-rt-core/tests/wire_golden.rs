//! Pinned protocol-decision hashes.
//!
//! Each case runs a deterministic lossy link between two sessions and hashes
//! every emitted datagram (bytes, direction, time) and every delivery (see
//! `support/wiresim.rs`). The expected values were recorded at commit ce92d12,
//! before the receive-path optimisations, so any change that alters a wire
//! byte, a NAK or feedback time, a repair, or a delivery time fails here.
//!
//! Cases 4 ("12% burst4 25M rtt100 lat250") and 6 ("2% 25M rtt6 lat16 reorder
//! 9ms") were recorded again when the FEC decoder became complete: both have
//! repairs from which it used to miss packets, or deliver them late, and what
//! it recovers decides the feedback and everything after it. Before that they
//! were 0xeffba1f500419869 and 0x994f964d4f24c14c.
//!
//! Case 5 ("5% 25M rtt30 lat75 reorder 1.5ms") was recorded again when the
//! playout clock stopped waiting for the drift tracking to make good a late
//! first frame (`PlayoutClock::late_start_us`, `tests/late_start.rs`): with
//! its jitter the first frame starts some 20 us late, its frames now play that
//! much earlier (mean delay 90,018 us, before 90,024) and the feedback moves
//! with them. The same packets are delivered. Before that it was
//! 0x14f7419c843405bd.
//!
//! Case 6 was recorded once more when coded repairs that had come to nothing
//! stopped costing a `poll_transmit` each: a repair behind one now leaves in
//! the same call. Over 40 seeds the case delivers the same packets with the
//! same mean and 99th percentile delay, and repeats 83,044 packets, before
//! 83,039; the other 13 cases are the same to the byte. Before that it was
//! 0x233100b31162cf36.
//!
//! To re-record after an intended protocol change:
//! `WIRE_GOLDEN_PRINT=1 cargo test --release -p wavey-rt-core --test wire_golden -- --nocapture`

#[path = "support/wiresim.rs"]
mod wiresim;

use wavey_rt_core::{DeliveryMode, FecMode};
use wiresim::{simulate, Drain, SimCase};

fn cases() -> Vec<(&'static str, SimCase)> {
    let base = |rtt, lat, loss, rate| SimCase {
        secs: 2,
        ..SimCase::new(rtt, lat, loss, rate)
    };
    vec![
        ("clean 25M rtt30 lat120", base(30, 120, 0.0, 25.0)),
        ("5% 25M rtt30 lat45 fec", base(30, 45, 5.0, 25.0)),
        ("5% 80M rtt250 lat625 arq", base(250, 625, 5.0, 80.0)),
        (
            "5% 320M rtt250 lat625 arq",
            SimCase {
                secs: 1,
                ..base(250, 625, 5.0, 320.0)
            },
        ),
        (
            "12% burst4 25M rtt100 lat250",
            SimCase {
                burst_len: 4.0,
                ..base(100, 250, 12.0, 25.0)
            },
        ),
        (
            "5% 25M rtt30 lat75 reorder 1.5ms",
            SimCase {
                jitter_us: 1_500,
                ..base(30, 75, 5.0, 25.0)
            },
        ),
        (
            "2% 25M rtt6 lat16 reorder 9ms",
            SimCase {
                jitter_us: 9_000,
                ..base(6, 16, 2.0, 25.0)
            },
        ),
        (
            "1% 80M rtt100 lat150 outage 30ms",
            SimCase {
                outage_ms: 30,
                outage_every_ms: 500,
                secs: 4,
                ..base(100, 150, 1.0, 80.0)
            },
        ),
        (
            "25% 25M rtt30 lat120 fec off",
            SimCase {
                fec_mode: FecMode::Off,
                ..base(30, 120, 25.0, 25.0)
            },
        ),
        (
            "5% 25M rtt30 lat45 immediate",
            SimCase {
                mode: DeliveryMode::Immediate,
                ..base(30, 45, 5.0, 25.0)
            },
        ),
        (
            "1% 25M rtt30 lat75 auto reorder",
            SimCase {
                mode: DeliveryMode::Auto,
                jitter_us: 1_500,
                ..base(30, 75, 1.0, 25.0)
            },
        ),
        (
            "5% 80M rtt30 lat75 ring 2048 (wraps)",
            SimCase {
                ring_slots: 2_048,
                secs: 3,
                ..base(30, 75, 5.0, 80.0)
            },
        ),
        (
            "5% 25M rtt30 lat45 aes",
            SimCase {
                encrypted: true,
                ..base(30, 45, 5.0, 25.0)
            },
        ),
        (
            "5% 80M rtt250 lat375 aes immediate",
            SimCase {
                encrypted: true,
                mode: DeliveryMode::Immediate,
                ..base(250, 375, 5.0, 80.0)
            },
        ),
    ]
}

/// `(wire_hash, delivered packets)` per case, in `cases()` order.
const EXPECTED: &[(u64, u64)] = &[
    (0xde871ef021b71eef, 4752), // clean 25M rtt30 lat120
    (0x497824421c358d9b, 4752), // 5% 25M rtt30 lat45 fec
    (0x1d858bbef37a4d30, 15216), // 5% 80M rtt250 lat625 arq
    (0xa4cae17e746f007c, 30408), // 5% 320M rtt250 lat625 arq
    (0x1adda469b5b1217e, 4752), // 12% burst4 25M rtt100 lat250
    (0xf83bf2186469eee4, 4752), // 5% 25M rtt30 lat75 reorder 1.5ms
    (0xa5c870666a811dab, 4744), // 2% 25M rtt6 lat16 reorder 9ms
    (0x3ad25589fdbaf944, 30426), // 1% 80M rtt100 lat150 outage 30ms
    (0xeeae75f706c19f09, 4741), // 25% 25M rtt30 lat120 fec off
    (0x7ce4f7cd43158475, 4752), // 5% 25M rtt30 lat45 immediate
    (0x38c9512906b84a18, 4752), // 1% 25M rtt30 lat75 auto reorder
    (0xe50d404a157377a2, 22824), // 5% 80M rtt30 lat75 ring 2048 (wraps)
    (0xa38b64c58f1999a2, 4752), // 5% 25M rtt30 lat45 aes
    (0xfe25ce6f98644ccb, 15215), // 5% 80M rtt250 lat375 aes immediate
];

#[test]
fn protocol_decisions_match_recorded_hashes() {
    let cases = cases();
    let print = std::env::var_os("WIRE_GOLDEN_PRINT").is_some();
    if !print {
        assert_eq!(cases.len(), EXPECTED.len());
    }
    for (i, (name, c)) in cases.iter().enumerate() {
        let o = simulate(c, 0x5EED_0000 + i as u64);
        if print {
            println!("    ({:#018x}, {}), // {name}", o.wire_hash, o.delivered);
            continue;
        }
        assert_eq!(
            (o.wire_hash, o.delivered),
            EXPECTED[i],
            "protocol decisions changed in case {i}: {name}"
        );
    }
}

/// Draining with `recv_batch_with` (any batch size) must release the same
/// packets at the same times as `recv_packet_with`, and leave every later
/// protocol decision unchanged.
#[test]
fn batch_delivery_makes_identical_decisions() {
    for (i, (name, c)) in cases().iter().enumerate() {
        for max in [1usize, 7, 64, 100_000] {
            let c = SimCase {
                drain: Drain::Batch(max),
                ..*c
            };
            let o = simulate(&c, 0x5EED_0000 + i as u64);
            assert_eq!(
                (o.wire_hash, o.delivered),
                EXPECTED[i],
                "batch of {max} diverged in case {i}: {name}"
            );
        }
    }
}
