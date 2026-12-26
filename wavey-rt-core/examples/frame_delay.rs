//! When does a viewer have the whole frame, and if late, why?
//!
//! Simulates a stream of frames over a lossy link (each datagram lost by
//! itself, or in Gilbert-Elliott bursts, in both directions) and prints for
//! every case how long after its first possible moment a frame was complete at
//! the receiver, and what completed the late ones. Exact and repeatable: no
//! clock is read. Many independent streams make up one line.
//!
//! ```text
//! cargo run --release -p wavey-rt-core --example frame_delay -- [name=v1,v2,...]
//!   rtt=1,13,90      round trip, ms          loss=0,1,5,10   percent
//!   pkts=2,16,60     packets of a frame      burst=1,3       mean length of a loss
//!   fps=24           frames per second       lat=200         recovery budget, ms
//!   mode=immediate   or tsbpd, audio         window=48       of the sliding FEC
//!   rx_window=48     the receiver's, if it is another
//!   plan=spread      RepairTiming: or frame-end, or one for each end: frame-end/spread
//!   fec=adaptive     or off                  link=0          Mbit/s of the way there (0: no limit)
//!   queue=0          the longest wait in front of that link, ms (0: any); what would wait longer is lost
//!   tick=0           the receiver's timers run every so many us only (0: on time)
//!   streams=64       streams for each line   secs=20         length of each
//!   skip=1           leave out the first seconds, in which the sender learns of the loss
//!   why=1            also what the late frames had lost and what brought them
//! ```
//!
//! "Late" is a frame that took longer than half the time between two frames.
//! `extra` is everything sent beyond the frames themselves, in percent of
//! them; `rep` the reports of a receiver per second; `told` the loss and the
//! mean length of a loss the sender counts on; `over` the frames that came
//! later than the next frame could (by 1 ms) or never.

use std::collections::BinaryHeap;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{
    CommonHeader, FeedbackView, PacketType, RepairHeader, SourceHeader, COMMON_HDR_LEN,
};
use wavey_rt_core::{
    DeliveryMode, FecMode, FeedbackMode, Priority, RepairTiming, Session, SessionConfig,
};

const PAYLOAD: usize = 1_200;

#[derive(Clone, Copy)]
struct Case {
    rtt_us: u64,
    loss: f64,
    burst: f64,
    pkts: usize,
    fps: u64,
    lat_us: u64,
    mode: u8,
    fec: FecMode,
    /// Of the sender and of the receiver.
    window: [u16; 2],
    tick_us: u64,
    secs: u64,
    skip: usize,
    feedback: FeedbackMode,
    /// Of the sender and of the receiver.
    plan: [RepairTiming; 2],
    link_mbps: f64,
    /// The longest a datagram waits for the link (0: no limit).
    queue_us: f64,
}

struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) as f64 / (u64::MAX as f64 + 1.0)
    }
}

struct Loss {
    rng: Rng,
    p: f64,
    burst: f64,
    bad: bool,
}

impl Loss {
    fn lost(&mut self) -> bool {
        if self.p <= 0.0 {
            return false;
        }
        if self.burst <= 1.0 {
            return self.rng.unit() < self.p;
        }
        let leave = 1.0 / self.burst;
        let enter = self.p * leave / (1.0 - self.p);
        let u = self.rng.unit();
        self.bad = if self.bad { u >= leave } else { u < enter };
        self.bad
    }
}

#[derive(PartialEq, Eq)]
struct InFlight {
    at_us: u64,
    order: u64,
    to_rx: bool,
    data: Vec<u8>,
}

impl Ord for InFlight {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (o.at_us, o.order).cmp(&(self.at_us, self.order))
    }
}

impl PartialOrd for InFlight {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

/// What the wire said about one frame.
#[derive(Clone, Default)]
struct Frame {
    sent_us: u64,
    done_us: u64,
    got: usize,
    /// Fragments whose first copy was lost.
    lost: Vec<u16>,
    /// The repairs that left right after the frame's packets, or between
    /// them: the last fragment each one covers, and whether it was lost.
    repairs: Vec<(u16, bool)>,
    /// When the receiver first asked for one of the frame's packets.
    asked_us: u64,
    /// What completed it.
    by: By,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum By {
    #[default]
    Never,
    Original,
    OwnRepair,
    NextFrame,
    Resent,
    Reactive,
    Timer,
}

#[derive(Default)]
struct Sum {
    delays_us: Vec<u64>,
    frames: usize,
    never: usize,
    late: usize,
    /// Late: as many repairs of the frame had arrived as packets were lost.
    misplaced: usize,
    /// Late: every lost packet was behind the last repair that arrived.
    behind: usize,
    lost_in_late: usize,
    by: [usize; 7],
    ask_us: Vec<u64>,
    sent: u64,
    extra: u64,
    proactive: u64,
    resent: u64,
    reactive: u64,
    reports: u64,
    dup: u64,
    /// What the sender was told, added up over the frames: loss (ppm), length
    /// of a loss (8.8 fixed point); and the frames.
    told: [u64; 3],
}

fn run(c: &Case, seed: u64) -> Sum {
    let mut cfg = match c.mode {
        2 => SessionConfig::mesh_audio(c.lat_us),
        _ => SessionConfig {
            // As the servers of `fanout_bench` send.
            max_bw_bps: 4_000_000_000,
            pacer_quantum_us: 2_000,
            fec_window: c.window[0],
            ..SessionConfig::mesh_video(c.lat_us)
        },
    };
    if c.mode == 1 {
        cfg.delivery_mode = DeliveryMode::Tsbpd;
    }
    cfg.fec_mode = c.fec;
    cfg.ring_slots = 4_096;
    cfg.feedback = c.feedback;
    let prio = if c.mode == 2 {
        Priority::Audio
    } else {
        Priority::Ref
    };
    let end = |repair_timing, fec_window| {
        Session::new(SessionConfig {
            repair_timing,
            fec_window: if c.mode == 2 {
                cfg.fec_window
            } else {
                fec_window
            },
            ..cfg.clone()
        })
    };
    let (mut tx, mut rx) = (end(c.plan[0], c.window[0]), end(c.plan[1], c.window[1]));
    let mut link_free_us = 0.0f64;
    tx.seed_rtt_us(c.rtt_us);
    rx.seed_rtt_us(c.rtt_us);
    let owd = c.rtt_us / 2;
    let frame_us = 1_000_000 / c.fps;
    let total = (c.secs * c.fps) as usize;
    let end = total as u64 * frame_us + c.lat_us + 2 * c.rtt_us + 100_000;
    let mut fwd = Loss {
        rng: Rng(seed ^ 0x1111),
        p: c.loss,
        burst: c.burst,
        bad: false,
    };
    let mut rev = Loss {
        rng: Rng(seed ^ 0x2222),
        p: c.loss,
        burst: c.burst,
        bad: false,
    };
    let mut wire: BinaryHeap<InFlight> = BinaryHeap::new();
    let mut order = 0u64;
    let mut frames = vec![Frame::default(); total];
    let bytes = vec![7u8; PAYLOAD * c.pkts];
    let mut buf = vec![0u8; MAX_DATAGRAM_LEN];
    // Frames may start at any phase of the timers.
    let start = (seed.wrapping_mul(0x9E37_79B9) >> 7) % 10_000 + 1_000;
    let mut next = 0usize;
    let mut now = 0u64;
    let mut tick = 0u64;
    let pkts = c.pkts as u32;
    let mut sum = Sum::default();
    while now <= end {
        while next < total && start + next as u64 * frame_us <= now {
            let units = bytes.chunks(PAYLOAD).enumerate();
            for (i, p) in units {
                tx.send_unit(now, next as u32, i as u16, c.pkts as u16, prio, p)
                    .expect("room");
            }
            if next >= c.skip {
                let s = tx.stats();
                let told = [u64::from(s.loss_ppm), u64::from(s.burst_fp8), 1];
                sum.told.iter_mut().zip(told).for_each(|(a, b)| *a += b);
            }
            frames[next].sent_us = now;
            next += 1;
        }
        let mut by = By::Timer;
        while wire.peek().is_some_and(|p| p.at_us <= now) {
            let mut p = wire.pop().unwrap();
            if !p.to_rx {
                tx.on_datagram(now, &mut p.data);
                continue;
            }
            let h = CommonHeader::decode(&p.data).unwrap();
            by = match h.pkt_type {
                PacketType::SourceData => {
                    let s = SourceHeader::decode_with_common(h, &p.data).unwrap();
                    if s.is_retransmitted() {
                        By::Resent
                    } else {
                        By::Original
                    }
                }
                PacketType::CodedRepair => {
                    let r = RepairHeader::decode_with_common(h, &p.data).unwrap();
                    if r.is_reactive() {
                        By::Reactive
                    } else {
                        By::OwnRepair
                    }
                }
                _ => By::Timer,
            };
            rx.on_datagram(now, &mut p.data);
            drain(&mut rx, now, by, c, &mut frames);
        }
        tx.on_timer(now);
        if c.tick_us == 0 || now >= tick {
            rx.on_timer(now);
            drain(&mut rx, now, by, c, &mut frames);
            tick = now + c.tick_us;
        }
        while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
            let lost = fwd.lost();
            let h = CommonHeader::decode(&buf[..n]).unwrap();
            match h.pkt_type {
                PacketType::SourceData => {
                    let s = SourceHeader::decode_with_common(h, &buf[..n]).unwrap();
                    if lost && !s.is_retransmitted() {
                        frames[s.frame_id as usize].lost.push(s.frag_idx);
                    }
                }
                PacketType::CodedRepair => {
                    let r = RepairHeader::decode_with_common(h, &buf[..n]).unwrap();
                    if !r.is_reactive() {
                        let last = r.win_base + u32::from(r.win_len) - 1;
                        frames[(last / pkts) as usize]
                            .repairs
                            .push(((last % pkts) as u16, lost));
                    }
                }
                _ => {}
            }
            // A queue in front of a link of that rate, then the loss.
            let mut at_us = now + owd;
            let full = c.queue_us > 0.0 && link_free_us - now as f64 > c.queue_us;
            if c.link_mbps > 0.0 && !full {
                link_free_us = link_free_us.max(now as f64) + (n + 28) as f64 * 8.0 / c.link_mbps;
                at_us = link_free_us as u64 + owd;
            }
            if !lost && !full {
                order += 1;
                wire.push(InFlight {
                    at_us,
                    order,
                    to_rx: true,
                    data: buf[..n].to_vec(),
                });
            }
        }
        while let Some((_, n)) = rx.poll_transmit(now, &mut buf) {
            let h = CommonHeader::decode(&buf[..n]).unwrap();
            if h.pkt_type == PacketType::Feedback {
                let body = &buf[COMMON_HDR_LEN..COMMON_HDR_LEN + usize::from(h.payload_len)];
                for (lo, hi) in FeedbackView::decode(body).unwrap().naks() {
                    for f in lo / pkts..=hi / pkts {
                        let f = &mut frames[f as usize];
                        f.asked_us = if f.asked_us == 0 { now } else { f.asked_us };
                    }
                }
            }
            if !rev.lost() {
                order += 1;
                wire.push(InFlight {
                    at_us: now + owd,
                    order,
                    to_rx: false,
                    data: buf[..n].to_vec(),
                });
            }
        }
        let mut at = end + 1;
        if next < total {
            at = at.min(start + next as u64 * frame_us);
        }
        if let Some(p) = wire.peek() {
            at = at.min(p.at_us);
        }
        if let Some(t) = tx.next_timeout_us(now) {
            at = at.min(t);
        }
        if let Some(t) = rx.next_timeout_us(now) {
            at = at.min(if c.tick_us == 0 { t } else { t.max(tick) });
        }
        now = at.max(now + 1);
    }
    let st = tx.stats();
    sum.sent = st.pkts_sent;
    sum.proactive = st.repairs_proactive_sent;
    sum.resent = st.pkts_rexmit;
    sum.reactive = st.repairs_coded_arq_sent;
    sum.extra = sum.proactive + sum.resent + sum.reactive;
    sum.reports = rx.stats().feedback_sent;
    sum.dup = rx.stats().pkts_dup + rx.stats().pkts_belated;
    for (i, f) in frames.iter().enumerate().skip(c.skip) {
        sum.frames += 1;
        if f.got < c.pkts {
            sum.never += 1;
            continue;
        }
        let d = f.done_us - f.sent_us - owd;
        sum.delays_us.push(d);
        if d <= frame_us / 2 {
            continue;
        }
        sum.late += 1;
        let next_at = frames.get(i + 1).map_or(u64::MAX, |n| n.sent_us + owd);
        let by = if f.by == By::OwnRepair && f.done_us >= next_at {
            By::NextFrame
        } else {
            f.by
        };
        sum.by[by as usize] += 1;
        let here = f.repairs.iter().filter(|r| !r.1);
        if here.clone().count() >= f.lost.len() {
            sum.misplaced += 1;
        }
        let last = here.map(|r| r.0).max();
        if f.lost.iter().all(|&l| last.is_none_or(|r| l > r)) {
            sum.behind += 1;
        }
        sum.lost_in_late += f.lost.len();
        if f.asked_us > 0 {
            sum.ask_us.push(f.asked_us.saturating_sub(f.sent_us + owd));
        }
    }
    sum
}

fn drain(rx: &mut Session, now: u64, by: By, c: &Case, frames: &mut [Frame]) {
    while let Some(id) = rx.recv_packet_with(now, |p, _| p.frame_id) {
        let f = &mut frames[id as usize];
        f.got += 1;
        if f.got == c.pkts {
            f.done_us = now;
            f.by = by;
        }
    }
}

fn pct(v: &[u64], p: f64) -> f64 {
    let at = (v.len() as f64 * p) as usize;
    v.get(at.min(v.len().saturating_sub(1)))
        .copied()
        .unwrap_or(0) as f64
        / 1_000.0
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let get = |name: &str, def: &str| -> Vec<String> {
        let hit = args
            .iter()
            .find_map(|a| a.strip_prefix(name)?.strip_prefix('='));
        hit.unwrap_or(def).split(',').map(str::to_owned).collect()
    };
    let num = |name: &str, def: &str| -> Vec<f64> {
        get(name, def)
            .iter()
            .map(|x| x.parse().unwrap_or_else(|_| panic!("{name}={x}")))
            .collect()
    };
    let one = |name: &str, def: &str| num(name, def)[0] as u64;
    let (streams, why) = (one("streams", "64"), one("why", "0") != 0);
    let threads = one("threads", "8") as usize;
    let timing = |s: &str| match s {
        "spread" => RepairTiming::Spread,
        "frame-end" => RepairTiming::FrameEnd,
        s => panic!("plan={s}"),
    };
    for mode in get("mode", "immediate") {
        for &fps in &num("fps", "24") {
            for &lat in &num("lat", "200") {
                for &rtt in &num("rtt", "1,13,90") {
                    for &pkts in &num("pkts", "2,16,60") {
                        for &burst in &num("burst", "1") {
                            for &loss in &num("loss", "0,1,5,10") {
                                for plan in get("plan", "spread") {
                                    let (a, b) = plan.split_once('/').unwrap_or((&plan, &plan));
                                    let c = Case {
                                        plan: [timing(a), timing(b)],
                                        link_mbps: num("link", "0")[0],
                                        queue_us: num("queue", "0")[0] * 1_000.0,
                                        rtt_us: (rtt * 1_000.0) as u64,
                                        loss: loss / 100.0,
                                        burst,
                                        pkts: pkts as usize,
                                        fps: fps as u64,
                                        lat_us: (lat * 1_000.0) as u64,
                                        mode: match mode.as_str() {
                                            "immediate" => 0,
                                            "tsbpd" => 1,
                                            "audio" => 2,
                                            m => panic!("mode={m}"),
                                        },
                                        fec: match get("fec", "adaptive")[0].as_str() {
                                            "off" => FecMode::Off,
                                            _ => FecMode::Adaptive,
                                        },
                                        window: [
                                            one("window", "48") as u16,
                                            one("rx_window", &get("window", "48")[0]) as u16,
                                        ],
                                        tick_us: one("tick", "0"),
                                        secs: one("secs", "20"),
                                        skip: (num("skip", "1")[0] * fps) as usize,
                                        feedback: match get("feedback", "steady")[0].as_str() {
                                            "on-change" => FeedbackMode::OnChange,
                                            _ => FeedbackMode::Steady,
                                        },
                                    };
                                    let label = format!("{mode} {fps}fps lat={lat} rtt={rtt} pkts={pkts} burst={burst} loss={loss} {plan}");
                                    line(&label, &c, streams, threads, why);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn line(label: &str, c: &Case, streams: u64, threads: usize, why: bool) {
    let next = std::sync::atomic::AtomicU64::new(0);
    let parts: Vec<Sum> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut all = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= streams {
                            return all;
                        }
                        all.push(run(c, 0x5EED_0000 + i * 7_919));
                    }
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    let mut t = Sum::default();
    for p in parts {
        t.delays_us.extend(p.delays_us);
        t.ask_us.extend(p.ask_us);
        for (a, b) in t.by.iter_mut().zip(p.by) {
            *a += b;
        }
        t.frames += p.frames;
        t.never += p.never;
        t.late += p.late;
        t.misplaced += p.misplaced;
        t.behind += p.behind;
        t.lost_in_late += p.lost_in_late;
        t.sent += p.sent;
        t.extra += p.extra;
        t.proactive += p.proactive;
        t.resent += p.resent;
        t.reactive += p.reactive;
        t.reports += p.reports;
        t.dup += p.dup;
        t.told.iter_mut().zip(p.told).for_each(|(a, b)| *a += b);
    }
    t.delays_us.sort_unstable();
    t.ask_us.sort_unstable();
    let d = &t.delays_us;
    let part = |n: u64| 100.0 * n as f64 / t.sent as f64;
    println!(
        "{label} | p50={:.2} p95={:.2} p99={:.2} p999={:.2} max={:.2} late={:.3}% never={} of {} | extra={:.2}% (fec {:.2} resent {:.2} coded {:.2}) dup={:.2}% told={:.2}%x{:.2} over={:.3}% rep={:.0}/s",
        pct(d, 0.5), pct(d, 0.95), pct(d, 0.99), pct(d, 0.999), pct(d, 1.0),
        100.0 * t.late as f64 / t.frames as f64, t.never, t.frames,
        part(t.extra), part(t.proactive), part(t.resent), part(t.reactive), part(t.dup),
        t.told[0] as f64 / t.told[2].max(1) as f64 / 1e4,
        t.told[1] as f64 / t.told[2].max(1) as f64 / 256.0,
        100.0 * (d.len() - d.partition_point(|&x| x <= 1_000_000 / c.fps + 1_000) + t.never) as f64
            / t.frames as f64,
        t.reports as f64 / (streams * c.secs) as f64,
    );
    if why && t.late > 0 {
        let p = |n: usize| 100.0 * n as f64 / t.late as f64;
        let by: Vec<String> = [
            By::OwnRepair,
            By::NextFrame,
            By::Resent,
            By::Reactive,
            By::Original,
            By::Timer,
        ]
        .iter()
        .filter(|b| t.by[**b as usize] > 0)
        .map(|b| format!("{b:?} {:.1}%", p(t.by[*b as usize])))
        .collect();
        println!(
            "    late frames: {:.2} packets lost of each; enough repairs arrived but too early in {:.1}%; all lost behind the last repair that arrived in {:.1}%; asked for in {:.1}%, after p50={:.2} p95={:.2} ms; completed by {}",
            t.lost_in_late as f64 / t.late as f64, p(t.misplaced), p(t.behind),
            100.0 * t.ask_us.len() as f64 / t.late as f64, pct(&t.ask_us, 0.5), pct(&t.ask_us, 0.95),
            by.join(", "),
        );
    }
}
