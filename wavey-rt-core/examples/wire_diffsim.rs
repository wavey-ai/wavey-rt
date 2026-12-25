//! Differential protocol oracle: runs large grids of simulated links and
//! prints, per case, the protocol counters and a hash of every emitted
//! datagram and delivery (see `tests/support/wiresim.rs`). Run it on two
//! builds and diff the output: identical output means identical protocol
//! decisions.
//!
//! ```text
//! cargo run --release -p wavey-rt-core --example wire_diffsim -- [grid] [options]
//!   grid:    full (default, 8,640 cases: RTT 1-250 ms, loss 1-25 %, reorder, outages)
//!            tight (6,912 cases: RTT 1-12 ms with latency 6-24 ms)
//!            ext   (Immediate / Auto delivery, AES-GCM, small rings)
//!            fast  (288 cases: 200-600 Mbit/s, not paced or as mesh video is, loss 10-25 %,
//!                   arrivals 9-20 ms out of order, a receiver that is busy)
//!            thin  (6,400 cases of 20 s: audio and video of 0.1 to 4 Mbit/s)
//!   options: quick        every 7th case of the full grid
//!            shard=K/N    only cases with n % N == K (run N processes in parallel)
//!            only=a,b,c   only these case numbers
//!            batch=N      drain with recv_batch_with(N) instead of recv_packet_with
//!            free         no limits on what a peer may ask for (`SessionLimits`): the output
//!                         has to be the same as with them
//!            seed=N       other losses (thin grid only)
//!            feedback=on-change  the receiver reports on change only
//!            repairs=frame-end   the repairs of a frame behind it (`RepairTiming`); /spread: at the sender only
//!            link=N       a link of N Mbit/s on the way to the receiver (thin grid only)
//! ```

#[path = "../tests/support/wiresim.rs"]
mod wiresim;

use wavey_rt_core::{DeliveryMode, FecMode, FeedbackMode, RepairTiming, SessionLimits};
use wiresim::{no_limits, simulate, Drain, Pace, SimCase};

struct Sel {
    quick: bool,
    shard: Option<(u64, u64)>,
    only: Option<Vec<u64>>,
}

impl Sel {
    fn take(&self, n: u64) -> bool {
        if self.quick && n % 7 != 0 {
            return false;
        }
        if let Some((k, m)) = self.shard {
            if n % m != k {
                return false;
            }
        }
        if let Some(only) = &self.only {
            if !only.contains(&n) {
                return false;
            }
        }
        true
    }
}

fn fec_tag(f: FecMode) -> u8 {
    u8::from(f != FecMode::Off)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let has = |s: &str| args.iter().any(|a| a == s);
    let sel = Sel {
        quick: has("quick"),
        shard: args.iter().find_map(|a| {
            let (k, m) = a.strip_prefix("shard=")?.split_once('/')?;
            Some((k.parse().ok()?, m.parse().ok()?))
        }),
        only: args.iter().find_map(|a| {
            Some(
                a.strip_prefix("only=")?
                    .split(',')
                    .filter_map(|x| x.parse().ok())
                    .collect(),
            )
        }),
    };
    let drain = match args.iter().find_map(|a| a.strip_prefix("batch=")) {
        Some(max) => Drain::Batch(max.parse().expect("batch=<packets per call>")),
        None => Drain::PerPacket,
    };
    let limits = if has("free") {
        no_limits()
    } else {
        SessionLimits::default()
    };
    let feedback = if has("feedback=on-change") {
        FeedbackMode::OnChange
    } else {
        FeedbackMode::Steady
    };
    let repair_timing = match args.iter().find_map(|a| a.strip_prefix("repairs=")) {
        Some("frame-end") => [RepairTiming::FrameEnd; 2],
        Some("frame-end/spread") => [RepairTiming::FrameEnd, RepairTiming::Spread],
        Some("spread/frame-end") => [RepairTiming::Spread, RepairTiming::FrameEnd],
        None | Some("spread") => [RepairTiming::Spread; 2],
        Some(r) => panic!("repairs={r}"),
    };
    // Another draw of the losses (thin grid).
    let seed: u64 = args.iter().find_map(|a| a.strip_prefix("seed=")?.parse().ok()).unwrap_or(0);
    let link_mbps: f64 = args.iter().find_map(|a| a.strip_prefix("link=")?.parse().ok()).unwrap_or(0.0);
    // Cases that overflow the sender ring panic by design; report, don't spam.
    std::panic::set_hook(Box::new(|_| {}));

    if has("tight") {
        let mut n = 0u64;
        for &rtt in &[1u64, 2, 3, 4, 5, 6, 8, 10, 12] {
            for &latency in &[6u64, 8, 10, 12, 14, 16, 19, 24] {
                for &loss in &[2.0f64, 5.0, 12.0, 25.0] {
                    for &burst in &[1.0f64, 4.0] {
                        for &rate in &[25.0f64, 80.0] {
                            for &fec in &[FecMode::Adaptive, FecMode::Off] {
                                for &jitter in &[0u64, 700, 2500] {
                                    n += 1;
                                    if !sel.take(n) {
                                        continue;
                                    }
                                    let c = SimCase {
                                        burst_len: burst,
                                        fec_mode: fec,
                                        jitter_us: jitter,
                                        drain,
                                        limits,
                                        feedback,
                                        repair_timing,
                                        ..SimCase::new(rtt, latency, loss, rate)
                                    };
                                    let Ok(o) = std::panic::catch_unwind(|| {
                                        simulate(&c, 0xFEED_F00D ^ n)
                                    }) else {
                                        println!("case {n} PANIC");
                                        continue;
                                    };
                                    println!("tcase {n} rtt={rtt} lat={latency} loss={loss} burst={burst} rate={rate} fec={} jit={jitter} | bad={}/{} pro={} carq={} rxm={} fecrec={} fb={} dup={} mean={} p99={} wh={:016x} sh={:x}",
                                        fec_tag(fec), o.frames_bad, o.frames_total, o.repairs_pro, o.repairs_arq, o.pkts_rexmit, o.pkts_fec_recovered, o.feedback, o.dup, o.delay_mean_us, o.delay_p99_us, o.wire_hash, o.rx_stats_hash);
                                }
                            }
                        }
                    }
                }
            }
        }
        return;
    }

    if has("thin") {
        let mut n = 0u64;
        for &rtt in &[2u64, 20, 80, 200] {
            for &latency in &[rtt / 2 + 6, rtt * 3 / 2, rtt * 2 + 30, rtt * 4 + 80] {
                for &loss in &[0.0f64, 0.5, 2.0, 5.0, 12.0] {
                    for &burst in &[1.0f64, 4.0] {
                        for &(rate, fps) in &[(0.1f64, 50u64), (0.1, 200), (0.5, 15), (4.0, 24), (4.0, 60)] {
                            for &fec in &[FecMode::Adaptive, FecMode::Off] {
                                for &jitter in &[0u64, 3000] {
                                    for &mode in &[DeliveryMode::Immediate, DeliveryMode::Tsbpd] {
                                        n += 1;
                                        if !sel.take(n) {
                                            continue;
                                        }
                                        let c = SimCase {
                                            burst_len: burst,
                                            fec_mode: fec,
                                            jitter_us: jitter,
                                            mode,
                                            secs: 20,
                                            fps,
                                            link_mbps,
                                            drain,
                                            feedback,
                                            repair_timing,
                                            ..SimCase::new(rtt, latency.max(6), loss, rate)
                                        };
                                        let Ok(o) = std::panic::catch_unwind(|| simulate(&c, 0x7417_FEED ^ n ^ (seed << 32))) else {
                                            println!("case {n} PANIC");
                                            continue;
                                        };
                                        println!("ncase {n} rtt={rtt} lat={} loss={loss} burst={burst} rate={rate} fps={fps} fec={} jit={jitter} mode={} | bad={}/{} pro={} carq={} rxm={} fecrec={} tails={} dlv={} fb={} dup={} mean={} p99={} wh={:016x} sh={:x}",
                                            c.latency_ms, fec_tag(fec), mode.wire_tag(), o.frames_bad, o.frames_total, o.repairs_pro, o.repairs_arq, o.pkts_rexmit, o.pkts_fec_recovered, o.tail_naks, o.delivered, o.feedback, o.dup, o.delay_mean_us, o.delay_p99_us, o.wire_hash, o.rx_stats_hash);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        return;
    }

    if has("fast") {
        let mut n = 0u64;
        for &(rtt, latency) in &[(30u64, 60u64), (100, 170)] {
            for &loss in &[10.0f64, 25.0] {
                for &burst in &[1.0f64, 4.0] {
                    for &rate in &[200.0f64, 300.0, 600.0] {
                        for &pace in &[Pace::None, Pace::MeshVideo] {
                            for &jitter in &[9_000u64, 20_000] {
                                for &turn_us in &[0u64, 1_000, 10_000] {
                                    n += 1;
                                    if !sel.take(n) {
                                        continue;
                                    }
                                    let c = SimCase {
                                        burst_len: burst,
                                        jitter_us: jitter,
                                        drain,
                                        limits,
                                        pace,
                                        turn_us,
                                        mode: if pace == Pace::MeshVideo {
                                            DeliveryMode::Immediate
                                        } else {
                                            DeliveryMode::Tsbpd
                                        },
                                        secs: 1,
                                        ..SimCase::new(rtt, latency, loss, rate)
                                    };
                                    let Ok(o) = std::panic::catch_unwind(|| {
                                        simulate(&c, 0xFA57_F00D ^ n)
                                    }) else {
                                        println!("fcase {n} PANIC");
                                        continue;
                                    };
                                    println!("fcase {n} rtt={rtt} lat={latency} loss={loss} burst={burst} rate={rate} pace={pace:?} jit={jitter} turn={turn_us} | bad={}/{} pro={} carq={} rxm={} fecrec={} wh={:016x} sh={:x}",
                                        o.frames_bad, o.frames_total, o.repairs_pro, o.repairs_arq, o.pkts_rexmit, o.pkts_fec_recovered, o.wire_hash, o.rx_stats_hash);
                                }
                            }
                        }
                    }
                }
            }
        }
        return;
    }

    if has("ext") {
        let mut n = 0u64;
        for &rtt in &[3u64, 30, 250] {
            for &(lat_num, lat_add) in &[(3u64, 0u64), (5, 0)] {
                let latency = (rtt * lat_num / 2 + lat_add).max(6);
                for &loss in &[1.0f64, 5.0, 12.0] {
                    for &burst in &[1.0f64, 4.0] {
                        for &rate in &[25.0f64, 80.0] {
                            for &fec in &[FecMode::Adaptive, FecMode::Off] {
                                for &jitter in &[0u64, 1500] {
                                    for &mode in &[
                                        DeliveryMode::Immediate,
                                        DeliveryMode::Auto,
                                        DeliveryMode::Tsbpd,
                                    ] {
                                        for &encrypted in &[false, true] {
                                            n += 1;
                                            if !sel.take(n) {
                                                continue;
                                            }
                                            let c = SimCase {
                                                burst_len: burst,
                                                fec_mode: fec,
                                                jitter_us: jitter,
                                                mode,
                                                encrypted,
                                                ring_slots: 8_192,
                                                secs: 3,
                                                outage_ms: if n % 5 == 0 { 30 } else { 0 },
                                                outage_every_ms: if n % 5 == 0 { 1500 } else { 0 },
                                                drain,
                                                limits,
                                                feedback,
                                                repair_timing,
                                                ..SimCase::new(rtt, latency, loss, rate)
                                            };
                                            let Ok(o) = std::panic::catch_unwind(|| {
                                                simulate(&c, 0xE47E_57ED ^ n)
                                            }) else {
                                                println!("case {n} PANIC");
                                                continue;
                                            };
                                            println!("xcase {n} rtt={rtt} lat={latency} loss={loss} burst={burst} rate={rate} fec={} jit={jitter} mode={} enc={} | bad={}/{} pro={} carq={} rxm={} fecrec={} tails={} dlv={} fb={} dup={} mean={} p99={} wh={:016x} sh={:x}",
                                                fec_tag(fec), mode.wire_tag(), u8::from(encrypted), o.frames_bad, o.frames_total, o.repairs_pro, o.repairs_arq, o.pkts_rexmit, o.pkts_fec_recovered, o.tail_naks, o.delivered, o.feedback, o.dup, o.delay_mean_us, o.delay_p99_us, o.wire_hash, o.rx_stats_hash);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        return;
    }

    let mut n = 0u64;
    for &rtt in &[1u64, 3, 6, 30, 100, 250] {
        for &(lat_num, lat_add) in &[(3u64, 0u64), (5, 0), (4, 4), (2, 3), (8, 20)] {
            let latency = (rtt * lat_num / 2 + lat_add).max(6);
            for &loss in &[1.0f64, 5.0, 12.0, 25.0] {
                for &burst in &[1.0f64, 4.0] {
                    for &rate in &[25.0f64, 80.0, 320.0] {
                        for &fec in &[FecMode::Adaptive, FecMode::Off] {
                            for &jitter in &[0u64, 1500, 9000] {
                                for &outage in &[0u64, 30] {
                                    n += 1;
                                    if !sel.take(n) {
                                        continue;
                                    }
                                    let c = SimCase {
                                        burst_len: burst,
                                        outage_ms: outage,
                                        outage_every_ms: if outage > 0 { 1500 } else { 0 },
                                        secs: if rate > 100.0 { 2 } else { 4 },
                                        fec_mode: fec,
                                        jitter_us: jitter,
                                        drain,
                                        limits,
                                        feedback,
                                        repair_timing,
                                        ..SimCase::new(rtt, latency, loss, rate)
                                    };
                                    let Ok(o) = std::panic::catch_unwind(|| {
                                        simulate(&c, 0xCAFE_BABE ^ n)
                                    }) else {
                                        println!("case {n} PANIC");
                                        continue;
                                    };
                                    println!("case {n} rtt={rtt} lat={latency} loss={loss} burst={burst} rate={rate} fec={} jit={jitter} out={outage} | bad={}/{} pro={} carq={} rxm={} fecrec={} tails={} fb={} dup={} mean={} p99={} wh={:016x} sh={:x}",
                                        fec_tag(fec), o.frames_bad, o.frames_total, o.repairs_pro, o.repairs_arq, o.pkts_rexmit, o.pkts_fec_recovered, o.tail_naks, o.feedback, o.dup, o.delay_mean_us, o.delay_p99_us, o.wire_hash, o.rx_stats_hash);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
