//! Fan-out with the production [`Engine`] between two hosts: one thread per
//! shard sends the same frames to its share of the viewers and sleeps in
//! `Engine::turn` between them. For measuring what a server pays for its
//! viewers' feedback (`EngineConfig::feedback_wait_us`); what it costs is to
//! be read from outside (`perf stat -a`), as most of it is the kernel's.
//!
//! ```text
//! engine_fan serve listen=0.0.0.0:21480 viewers=512 shards=8 io=epoll|uring
//!                  [feedback_wait_us=1000] [frame=10528] [fps=24] [secs=4]
//!                  [repairs=spread|frame-end] [max_train=18000] [latency_ms=80]
//! engine_fan view  peer=HOST:21480 viewers=512 [threads=8] [fps=24] [secs=4]
//!                  [feedback=on-change|steady] [repairs=...] [latency_ms=80]
//!                  [bind=ADDRESS:PORT] [skip_ms=1000]
//! ```
//!
//! The viewers connect first, each from a socket of its own (512 of them need
//! `ulimit -n` above 1,024). When all are there the server prints `ready`,
//! waits a second and sends. Both print one JSON line. The viewers' delays are
//! measured from the server's clock and given without the smallest one
//! (`least_ms`), which contains the difference of the clocks; `last` is the
//! viewer that had a frame last. `late` counts the frames that came more than
//! half a frame interval after the quickest one of the same viewer. With
//! `skip_ms` the frames of so long at the start count nowhere, and `bind` gives
//! the viewers the ports from that one upwards, so that a filter on the way can
//! treat them differently. The viewers report as `FeedbackMode::OnChange` says,
//! as viewers of a server should; figures from before 25 December 2026 are
//! `feedback=steady`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wavey_rt_core::{
    DeliveryMode, FecMode, FeedbackMode, Priority, RepairTiming, SessionConfig,
    DEFAULT_MTU_PAYLOAD as MTU,
};
use wavey_rt_mio::{Engine, EngineConfig, IoBackend, Poll, ShardGroup, Token, Waiter};

/// Streams, their frames spread evenly over the frame interval.
const STREAMS: usize = 4;

fn arg<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::args()
        .skip(2)
        .find_map(|a| a.strip_prefix(key)?.strip_prefix('=')?.parse().ok())
        .unwrap_or(default)
}

fn wall_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

fn session() -> SessionConfig {
    SessionConfig {
        latency_us: arg("latency_ms", 80u64) * 1_000,
        delivery_mode: DeliveryMode::Immediate,
        fec_mode: FecMode::Adaptive,
        ring_slots: 1_024,
        repair_timing: match arg("repairs", String::from("spread")).as_str() {
            "spread" => RepairTiming::Spread,
            "frame-end" => RepairTiming::FrameEnd,
            other => panic!("repairs={other}: spread or frame-end"),
        },
        ..SessionConfig::default()
    }
}

/// A viewer's side of [`session`]: when it reports is its own matter.
fn viewer() -> SessionConfig {
    SessionConfig {
        feedback: match arg("feedback", String::from("on-change")).as_str() {
            "steady" => FeedbackMode::Steady,
            "on-change" => FeedbackMode::OnChange,
            other => panic!("feedback={other}: steady or on-change"),
        },
        ..session()
    }
}

fn engine() -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.io = match arg("io", String::new()).as_str() {
        "epoll" => IoBackend::Epoll,
        "uring" => IoBackend::Uring,
        _ => IoBackend::Auto,
    };
    cfg.feedback_wait_us = arg("feedback_wait_us", 0);
    cfg.max_train_bytes = arg("max_train", 0);
    cfg.handshakes_per_turn = u32::MAX;
    cfg.admission.max_sessions = 1 << 20;
    cfg.admission.max_unproven = 1 << 20;
    cfg
}

fn serve() {
    let (viewers, shards): (usize, usize) = (arg("viewers", 512), arg("shards", 8));
    let (fps, secs): (u64, u64) = (arg("fps", 24), arg("secs", 4));
    let listen: SocketAddr = arg("listen", "0.0.0.0:21480".parse().unwrap());
    let group = ShardGroup::bind(listen, shards, &engine()).expect("bind");
    let accepted = AtomicUsize::new(0);
    let start = std::sync::OnceLock::new();
    let outs = std::thread::scope(|s| {
        let threads: Vec<_> = (0..shards)
            .map(|i| {
                let (group, accepted, start) = (&group, &accepted, &start);
                s.spawn(move || {
                    shard(
                        group.open_engine(i).expect("engine"),
                        viewers,
                        fps,
                        secs,
                        accepted,
                        start,
                    )
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    let sum = |f: fn(&ShardOut) -> u64| outs.iter().map(f).sum::<u64>();
    println!(
        "{{\"role\":\"engine-fan\",\"io\":\"{:?}\",\"viewers\":{viewers},\"shards\":{shards},\"turns\":{},\"quiet_waits\":{},\"passes\":{},\"recv_packets\":{},\"send_packets\":{},\"trains\":{},\"in_trains\":{},\"rexmits\":{},\"srtt_us_max\":{},\"rttvar_us_max\":{},\"wait_ms\":{}}}",
        outs[0].io,
        sum(|o| o.turns),
        sum(|o| o.quiet),
        sum(|o| o.passes),
        sum(|o| o.recv),
        sum(|o| o.sent),
        sum(|o| o.trains),
        sum(|o| o.in_trains),
        sum(|o| o.rexmits),
        outs.iter().map(|o| o.srtt).max().unwrap_or(0),
        outs.iter().map(|o| o.rttvar).max().unwrap_or(0),
        secs * 1_000,
    );
}

struct ShardOut {
    io: IoBackend,
    turns: u64,
    quiet: u64,
    passes: u64,
    recv: u64,
    sent: u64,
    trains: u64,
    in_trains: u64,
    rexmits: u64,
    srtt: u32,
    rttvar: u32,
}

fn shard(
    mut eng: Engine,
    viewers: usize,
    fps: u64,
    secs: u64,
    accepted: &AtomicUsize,
    start: &std::sync::OnceLock<Instant>,
) -> ShardOut {
    eng.set_listen_config(session());
    let mut ids = Vec::new();
    let t0 = loop {
        let now = Instant::now();
        eng.turn(now, Some(now + Duration::from_millis(5))).unwrap();
        while let Some(id) = eng.pop_accepted() {
            ids.push(id);
            if accepted.fetch_add(1, Ordering::Relaxed) + 1 == viewers {
                println!("ready");
                start.set(Instant::now() + Duration::from_secs(1)).unwrap();
            }
        }
        if let Some(&t) = start.get() {
            break t;
        }
    };
    let mut frame = vec![0u8; arg("frame", 8 * MTU)];
    let before = eng.io_stats();
    let mut turns = 0;
    // A tick is one frame of one stream.
    for tick in 0..fps * secs * STREAMS as u64 {
        let at = t0 + Duration::from_micros(tick * 1_000_000 / (fps * STREAMS as u64));
        while Instant::now() < at {
            turns += 1;
            let _ = eng.turn(Instant::now(), Some(at));
        }
        let stamp = wall_us().to_le_bytes();
        frame
            .chunks_mut(MTU)
            .for_each(|u| u.iter_mut().zip(stamp).for_each(|(b, s)| *b = s));
        let fid = (tick / STREAMS as u64) as u32;
        for &id in ids.iter().skip(tick as usize % STREAMS).step_by(STREAMS) {
            let _ = eng.send_frame(Instant::now(), id, fid, Priority::Idr, &frame);
            // Viewer by viewer onto the wire: nobody waits for the others'
            // encryption.
            let _ = eng.service(Instant::now());
        }
    }
    let after = eng.io_stats();
    let end = Instant::now() + Duration::from_millis(500);
    while Instant::now() < end {
        let _ = eng.turn(Instant::now(), Some(end));
    }
    let stats: Vec<_> = ids.iter().filter_map(|&id| eng.stats(id)).collect();
    ShardOut {
        io: eng.io_backend(),
        turns,
        quiet: after.quiet_waits - before.quiet_waits,
        passes: after.turns - before.turns,
        recv: after.recv_packets - before.recv_packets,
        sent: after.send_packets - before.send_packets,
        trains: after.gso_trains - before.gso_trains,
        in_trains: after.gso_segments - before.gso_segments,
        rexmits: stats
            .iter()
            .map(|s| s.repairs_coded_arq_sent + s.pkts_rexmit)
            .sum(),
        srtt: stats.iter().map(|s| s.srtt_us).max().unwrap_or(0),
        rttvar: stats.iter().map(|s| s.rttvar_us).max().unwrap_or(0),
    }
}

fn view() {
    let (viewers, threads): (usize, usize) = (arg("viewers", 512), arg("threads", 8));
    let (fps, secs): (u64, u64) = (arg("fps", 24), arg("secs", 4));
    let peer: SocketAddr = arg("peer", "127.0.0.1:21480".parse().unwrap());
    let outs: Vec<(usize, Vec<Came>)> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..threads)
            .map(|t| {
                s.spawn(move || {
                    viewer_thread(
                        (t..viewers).step_by(threads),
                        peer,
                        (fps * secs) as usize,
                    )
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let connected: usize = outs.iter().map(|o| o.0).sum();
    let first = (arg("skip_ms", 0u64) * fps).div_ceil(1_000) as usize;
    let mut late: Vec<Came> = outs.into_iter().flat_map(|o| o.1).collect();
    late.retain(|l| l.0 >= first);
    let least = late.iter().map(|l| l.1).min().unwrap_or(0);
    let mut quickest = vec![i64::MAX; viewers];
    late.iter()
        .for_each(|&(_, at, v)| quickest[v] = quickest[v].min(at));
    let half = 500_000 / fps as i64;
    let slow = late.iter().filter(|l| l.1 - quickest[l.2] > half).count();
    // Every viewer's frames, and of each frame the viewer that had it last.
    let mut all: Vec<i64> = late.iter().map(|l| l.1 - least).collect();
    let mut last = vec![0; (fps * secs) as usize - first];
    late.iter()
        .for_each(|&(fid, at, _)| last[fid - first] = last[fid - first].max(at - least));
    all.sort_unstable();
    last.sort_unstable();
    let p = |of: &[i64], p: f64| {
        let i = (of.len() as f64 * p) as usize;
        of.get(i.min(of.len().saturating_sub(1)))
            .map_or(0.0, |&us| us as f64 / 1e3)
    };
    println!(
        "{{\"role\":\"engine-view\",\"connected\":{connected},\"frames_ok\":{},\"frames_total\":{},\"delay_p50_ms\":{:.3},\"delay_p95_ms\":{:.3},\"delay_p99_ms\":{:.3},\"delay_p999_ms\":{:.3},\"delay_mean_ms\":{:.4},\"last_p50_ms\":{:.3},\"last_p95_ms\":{:.3},\"late\":{slow},\"least_ms\":{:.3}}}",
        all.len(),
        viewers * last.len(),
        p(&all, 0.5),
        p(&all, 0.95),
        p(&all, 0.99),
        p(&all, 0.999),
        all.iter().sum::<i64>() as f64 / 1e3 / all.len().max(1) as f64,
        p(&last, 0.5),
        p(&last, 0.95),
        least as f64 / 1e3,
    );
}

/// A complete frame: its number, its age (µs, by two clocks) and the viewer.
type Came = (usize, i64, usize);

/// Runs the viewers `who` until nothing has come for a second; returns how many
/// connected and their complete frames.
fn viewer_thread(
    who: impl Iterator<Item = usize>,
    peer: SocketAddr,
    frames: usize,
) -> (usize, Vec<Came>) {
    let who: Vec<usize> = who.collect();
    let n = who.len();
    let mut poll = Poll::new().unwrap();
    let local: SocketAddr = if peer.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    }
    .parse()
    .unwrap();
    let first: SocketAddr = arg("bind", local);
    let at = |v: usize| match first.port() {
        0 => first,
        port => SocketAddr::new(first.ip(), port + v as u16),
    };
    let mut engs: Vec<(Engine, u32)> = (0..n)
        .map(|k| {
            let mut eng =
                Engine::bind_with(poll.registry(), Token(k), at(who[k]), &EngineConfig::default())
                    .unwrap();
            let id = eng.connect(Instant::now(), peer, viewer());
            (eng, id)
        })
        .collect();
    let mut waiter = Waiter::new(n + 1);
    let mut got = vec![0u16; n * frames];
    let mut late = Vec::with_capacity(n * frames);
    let mut last = Instant::now() + Duration::from_secs(8);
    let mut due = vec![Instant::now(); n];
    while Instant::now() < last {
        let next = due.iter().min().copied().unwrap_or(last).min(last);
        waiter
            .wait(
                &mut poll,
                Some(next.saturating_duration_since(Instant::now())),
            )
            .unwrap();
        let mut fired = vec![false; n];
        waiter.iter().for_each(|r| fired[r.token.0] = true);
        let now = Instant::now();
        for (k, (eng, _)) in engs.iter_mut().enumerate() {
            if !fired[k] && due[k] > now {
                continue;
            }
            if fired[k] {
                eng.note_readable();
            }
            let _ = eng.service(Instant::now());
            while let Some((fid, count, stamp)) = eng.recv_any_with(Instant::now(), |_, m, d| {
                let stamp = d.first_chunk().map_or(0, |s| u64::from_le_bytes(*s));
                (m.frame_id as usize, m.frag_count, stamp)
            }) {
                let have = &mut got[k * frames + fid];
                *have += 1;
                if *have == count {
                    late.push((fid, wall_us() as i64 - stamp as i64, who[k]));
                    last = Instant::now() + Duration::from_secs(1);
                }
            }
            let now = Instant::now();
            due[k] = now + eng.next_timeout(now).unwrap_or(Duration::from_millis(100));
        }
    }
    (
        engs.iter().filter(|(e, id)| e.is_connected(*id)).count(),
        late,
    )
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(),
        Some("view") => view(),
        _ => eprintln!("engine_fan serve|view key=value ... (see the top of the source)"),
    }
}
