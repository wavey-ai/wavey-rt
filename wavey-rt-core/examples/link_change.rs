//! What a stream does when its link changes: the round trip grows or shrinks
//! in one step, or the rate drops for a while and comes back. Simulated, so
//! the figures are the same on every machine.
//!
//! `link_change trace-step | trace-squeeze`   one run, line by line
//! `link_change steps | squeezes`             tables
//! `link_change plain | bursts [seeds] [jitter]`   tables of links that lose
//!                                            packets and do not change

#[path = "../tests/support/linksim.rs"]
mod linksim;

use linksim::{quantile, run, LinkCase, Run};
use wavey_rt_core::{DeliveryMode, FecMode, FeedbackMode, SessionConfig};

const S: u64 = 1_000_000;
const MODES: [FeedbackMode; 2] = [FeedbackMode::Steady, FeedbackMode::OnChange];

/// Media at `mbps`, 24 frames a second and a keyframe every second that is
/// `key` times as long as the others.
fn video(cfg: SessionConfig, mbps: f64, key: usize, frames: u32) -> LinkCase {
    let second = (mbps * 125_000.0) as usize;
    let frame = second / (23 + key);
    LinkCase {
        key_every: 24,
        key_bytes: frame * key,
        ..LinkCase::new(cfg, S / 24, frame, frames)
    }
}

fn trace(r: &Run, from_us: u64, to_us: u64, every_us: u64) {
    println!(
        "    ms  media repeat  ahead asked   dup | lost in queue, repairs | queue ms | loss % burst | srtt tx, rx ms | late frames"
    );
    let mut t = from_us;
    while t < to_us {
        let (a, b) = (r.at(t), r.at(t + every_us));
        let (x, y) = (&a.tx, &b.tx);
        let (delays, lost) = r.delays(t, t + every_us);
        println!(
            "{:6} {:6} {:6} {:6} {:5} {:5} | {:6} {:6} | {:5.1} | {:5.1} {:4.1} | {:6.1} {:6.1} | {} of {}, worst {:.1} ms",
            t / 1000,
            y.pkts_sent - x.pkts_sent,
            y.pkts_rexmit - x.pkts_rexmit,
            y.repairs_proactive_sent - x.repairs_proactive_sent,
            y.repairs_coded_arq_sent - x.repairs_coded_arq_sent,
            b.rx.pkts_dup - a.rx.pkts_dup + b.rx.pkts_belated - a.rx.pkts_belated,
            b.overflow - a.overflow,
            b.overflow_repairs - a.overflow_repairs,
            b.queue_us as f64 / 1e3,
            y.loss_ppm as f64 / 1e4,
            f64::from(y.burst_fp8) / 256.0,
            y.srtt_us as f64 / 1e3,
            b.rx.srtt_us as f64 / 1e3,
            lost,
            lost + delays.len(),
            delays.last().map_or(0.0, |&d| d as f64 / 1e3),
        );
        t += every_us;
    }
}

struct Sum {
    media: u64,
    extra: u64,
    delays: Vec<u64>,
    lost: usize,
    reports: u64,
}

fn sum(runs: &[Run], from_us: u64, to_us: u64) -> Sum {
    let mut s = Sum {
        media: 0,
        extra: 0,
        delays: Vec::new(),
        lost: 0,
        reports: 0,
    };
    for r in runs {
        let (m, e) = r.sent(from_us, to_us);
        let (d, l) = r.delays(from_us, to_us);
        s.media += m;
        s.extra += e;
        s.lost += l;
        s.delays.extend(d);
        s.reports += r.at(to_us).rx.feedback_sent - r.at(from_us).rx.feedback_sent;
    }
    s.delays.sort_unstable();
    s
}

impl std::fmt::Display for Sum {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let q = |p| quantile(&self.delays, p) as f64 / 1e3;
        write!(
            f,
            "{:6} +{:5} ({:5.1} %) reports {:5} | {:6.1} {:6.1} {:6.1} ms, lost {:3} of {}",
            self.media,
            self.extra,
            self.extra as f64 * 100.0 / self.media.max(1) as f64,
            self.reports,
            q(0.5),
            q(0.95),
            q(0.99),
            self.lost,
            self.lost + self.delays.len(),
        )
    }
}

/// A stream for the steps: name, time between frames, bytes of a frame.
const STREAMS: [(&str, u64, usize); 4] = [
    ("10/s x 1", 100_000, 1_000),
    ("24/s x 8", 41_667, 10_000),
    ("60/s x 8", 16_667, 10_000),
    ("400/s x 1", 2_500, 1_000),
];

fn steps() {
    println!("round trip in ms: from 20 to X at 2 s and back at 6 s. media + others (%) reports | delay p50 p95 p99");
    for (name, interval_us, bytes) in STREAMS {
        for to_ms in [40u64, 80, 200] {
            for loss in [0.0, 0.02] {
                for m in MODES {
                    let runs: Vec<Run> = (0..if loss > 0.0 { 20 } else { 1 })
                        .map(|seed| {
                            let cfg = SessionConfig {
                                feedback: m,
                                ..SessionConfig::mesh_video(400_000)
                            };
                            let frames = (10 * S / interval_us) as u32;
                            let c = LinkCase::new(cfg, interval_us, bytes, frames)
                                .then(0, 20_000, 0.0, loss)
                                .then(2 * S, to_ms * 1_000, 0.0, loss)
                                .then(6 * S, 20_000, 0.0, loss);
                            run(&LinkCase {
                                seed,
                                seed_rtt_us: 20_000,
                                ..c
                            })
                        })
                        .collect();
                    let id = format!("{name:9} 20-{to_ms:<3} loss {:.0} % {m:?}", loss * 100.0);
                    println!("{id:38} up   {}", sum(&runs, 2 * S, 6 * S));
                    println!("{id:38} back {}", sum(&runs, 6 * S, 10 * S));
                }
            }
        }
    }
}

/// Streams with a keyframe every second: Mbit/s, and how many times as long as
/// the others it is.
const VIDEO: [(&str, f64, usize); 2] = [("4 Mbit/s", 4.0, 6), ("1 Mbit/s", 1.0, 10)];

/// A stream, given how it is configured.
type Case = Box<dyn Fn(SessionConfig) -> LinkCase>;

/// A link that loses `loss` of the packets, `burst` in a row on average, and
/// does not change.
fn plain(losses: &[(f64, f64)], secs: u64, seeds: u64, jitter_us: u64, keys: bool) {
    println!("nothing changes. media + others (%) reports | delay p50 p95 p99");
    let mut streams: Vec<(&str, Case)> = Vec::new();
    for (name, interval_us, bytes) in STREAMS {
        let frames = (secs * S / interval_us) as u32;
        let case = move |cfg| LinkCase::new(cfg, interval_us, bytes, frames);
        streams.push((name, Box::new(case)));
    }
    for (name, mbps, key) in VIDEO.into_iter().filter(|_| keys) {
        let case = move |cfg| video(cfg, mbps, key, 24 * secs as u32);
        streams.push((name, Box::new(case)));
    }
    for (name, case) in &streams {
        for rtt_ms in [1u64, 20, 100] {
            for &(loss, burst) in losses {
                for m in MODES {
                    let runs: Vec<Run> = (0..if loss > 0.0 { seeds } else { 1 })
                        .map(|seed| {
                            let cfg = SessionConfig {
                                feedback: m,
                                ..SessionConfig::mesh_video(rtt_ms * 2_000 + 50_000)
                            };
                            run(&LinkCase {
                                burst,
                                jitter_us,
                                seed,
                                seed_rtt_us: rtt_ms * 1_000,
                                ..case(cfg).then(0, rtt_ms * 1_000, 0.0, loss)
                            })
                        })
                        .collect();
                    let id = format!(
                        "{name:9} rtt {rtt_ms:<3} {:.0} % x{burst} {m:?}",
                        loss * 100.0
                    );
                    println!("{id:38} {}", sum(&runs, 0, (secs + 1) * S));
                }
            }
        }
    }
}

const PLAIN: [(f64, f64); 7] = [
    (0.0, 1.0),
    (0.02, 1.0),
    (0.1, 1.0),
    (0.2, 1.0),
    (0.35, 1.0),
    (0.12, 4.0),
    (0.3, 4.0),
];
/// Long bursts with nothing lost between them.
const BURSTS: [(f64, f64); 7] = [
    (0.01, 8.0),
    (0.01, 24.0),
    (0.03, 8.0),
    (0.03, 24.0),
    (0.06, 24.0),
    (0.06, 64.0),
    (0.15, 24.0),
];

struct Squeeze {
    mbps: f64,
    key: usize,
    rtt_us: u64,
    down: f64,
    queue: u64,
    latency_us: u64,
    mode: DeliveryMode,
    fec: FecMode,
    feedback: FeedbackMode,
    seed: u64,
}

fn squeeze(q: &Squeeze) -> Run {
    let cfg = SessionConfig {
        feedback: q.feedback,
        fec_mode: q.fec,
        delivery_mode: q.mode,
        ..SessionConfig::mesh_video(q.latency_us)
    };
    let c = video(cfg, q.mbps * (1.0 + q.seed as f64 * 0.013), q.key, 16 * 24)
        .then(0, q.rtt_us, 20.0, 0.0)
        .then(3 * S + q.seed * 97_000, q.rtt_us, q.down, 0.0)
        .then(5 * S + q.seed * 131_000, q.rtt_us, 20.0, 0.0);
    run(&LinkCase {
        queue_bytes: q.queue,
        seed_rtt_us: q.rtt_us,
        ..c
    })
}

fn squeezes() {
    println!("20 Mbit/s, X from 3 to 5 s. media + others (%) reports | delay p50 p95 p99");
    for (name, mode, key) in [
        ("Immediate", DeliveryMode::Immediate, 6),
        ("Tsbpd", DeliveryMode::Tsbpd, 6),
        ("no key", DeliveryMode::Immediate, 1),
    ] {
        for fec in [FecMode::Adaptive, FecMode::Off] {
            for down in [3.0, 4.5, 6.0] {
                for (rtt_us, latency_us) in [(20_000u64, 200_000u64), (80_000, 220_000)] {
                    for queue in [64_000u64, 128_000] {
                        for feedback in MODES {
                            let runs: Vec<Run> = (0..8)
                                .map(|seed| {
                                    squeeze(&Squeeze {
                                        mbps: 4.0,
                                        key,
                                        rtt_us,
                                        down,
                                        queue,
                                        latency_us,
                                        mode,
                                        fec,
                                        feedback,
                                        seed,
                                    })
                                })
                                .collect();
                            let id = format!(
                                "{name:9} fec {:8} to {down} rtt {:2} queue {:3} {feedback:?}",
                                format!("{fec:?}"),
                                rtt_us / 1000,
                                queue / 1000
                            );
                            println!("{id:62} during {}", sum(&runs, 3 * S, 6 * S));
                            println!("{id:62} after  {}", sum(&runs, 6 * S, 15 * S));
                        }
                    }
                }
            }
        }
    }
}

fn arg(i: usize, or: f64) -> f64 {
    let a = std::env::args().nth(i);
    a.and_then(|v| v.parse().ok()).unwrap_or(or)
}

fn main() {
    let what = std::env::args().nth(1).unwrap_or_default();
    match what.as_str() {
        "trace-step" => {
            let c = LinkCase::new(SessionConfig::mesh_video(400_000), 41_667, 10_000, 96)
                .then(0, 20_000, 0.0, 0.0)
                .then(S, 60_000, 0.0, 0.0);
            let r = run(&LinkCase {
                seed_rtt_us: 20_000,
                ..c
            });
            trace(&r, S / 2, 4 * S, 100_000);
        }
        "trace-squeeze" => {
            let r = squeeze(&Squeeze {
                mbps: arg(5, 4.0),
                key: arg(6, 6.0) as usize,
                rtt_us: 20_000,
                down: arg(2, 3.0),
                queue: arg(3, 64_000.0) as u64,
                latency_us: 200_000,
                mode: DeliveryMode::Immediate,
                fec: if arg(4, 1.0) > 0.0 {
                    FecMode::Adaptive
                } else {
                    FecMode::Off
                },
                feedback: MODES[arg(7, 1.0) as usize],
                seed: arg(8, 0.0) as u64,
            });
            trace(&r, 2 * S, 14 * S, 250_000);
        }
        "steps" => steps(),
        "squeezes" => squeezes(),
        "plain" => plain(&PLAIN, 6, arg(2, 20.0) as u64, arg(3, 0.0) as u64, false),
        "bursts" => plain(&BURSTS, 20, arg(2, 40.0) as u64, arg(3, 0.0) as u64, true),
        _ => eprintln!("trace-step | trace-squeeze | steps | squeezes | plain | bursts"),
    }
}
