//! When a receiver reports ([`FeedbackMode`]): what `OnChange` leaves out,
//! and what it must not.

#[path = "support/wiresim.rs"]
#[allow(dead_code)]
mod wiresim;

use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, FeedbackView, PacketType, COMMON_HDR_LEN};
use wavey_rt_core::{FecMode, FeedbackMode, Priority, Session, SessionConfig};
use wiresim::{simulate, Rng, SimCase};

/// When it left, the acknowledged sequence, the packets asked for.
type Report = (u64, u32, Vec<(u32, u32)>);

const MODES: [FeedbackMode; 2] = [FeedbackMode::Steady, FeedbackMode::OnChange];
/// Every report leaves this long after what it acknowledges, at most.
const REPORT_US: u64 = 10_000;
/// And this long after the first packet it acknowledges, at least, when the
/// receiver reports on change and nothing is missing.
const HOLD_US: u64 = 5_000;

fn session(feedback: FeedbackMode) -> Session {
    session_with(feedback, FecMode::Off)
}

fn session_with(feedback: FeedbackMode, fec_mode: FecMode) -> Session {
    let mut s = Session::new(SessionConfig {
        max_bw_bps: 0,
        fec_mode,
        feedback,
        ..SessionConfig::mesh_video(100_000)
    });
    s.seed_rtt_us(20_000);
    s
}

/// Everything `s` sends at `now`.
fn sent(s: &mut Session, now: u64) -> Vec<Vec<u8>> {
    let mut buf = [0; MAX_DATAGRAM_LEN];
    std::iter::from_fn(|| {
        s.poll_transmit(now, &mut buf)
            .map(|(_, n)| buf[..n].to_vec())
    })
    .collect()
}

/// The acknowledged sequence and the NAK ranges of a Feedback datagram.
fn report(d: &[u8]) -> Option<(u32, Vec<(u32, u32)>)> {
    if CommonHeader::decode(d)?.pkt_type != PacketType::Feedback {
        return None;
    }
    let f = FeedbackView::decode(&d[COMMON_HDR_LEN..])?;
    Some((f.ack_seq, f.naks().collect()))
}

/// Runs `rx` from `now` up to `until`, waking it when it asks to be, and
/// returns its reports with the times they left.
fn run(rx: &mut Session, mut now: u64, until: u64) -> Vec<Report> {
    let mut out = Vec::new();
    loop {
        rx.on_timer(now);
        while rx.recv_packet_with(now, |_, _| ()).is_some() {}
        out.extend(
            sent(rx, now)
                .iter()
                .filter_map(|d| report(d))
                .map(|(a, n)| (now, a, n)),
        );
        let next = rx.next_timeout_us(now).map_or(u64::MAX, |t| t.max(now + 1));
        if next >= until {
            return out;
        }
        now = next;
    }
}

/// `count` datagrams of `frames` frames that all leave at 0.
fn stream(frames: u32, frags: usize) -> Vec<Vec<u8>> {
    let mut tx = session(FeedbackMode::Steady);
    for f in 0..frames {
        tx.send_frame(0, f, Priority::Ref, &vec![f as u8; frags * 1_316])
            .unwrap();
    }
    sent(&mut tx, 0)
}

#[test]
fn steady_is_the_default() {
    assert_eq!(SessionConfig::default().feedback, FeedbackMode::Steady);
    assert_eq!(
        SessionConfig::mesh_video(80_000).feedback,
        FeedbackMode::Steady
    );
    assert_eq!(
        SessionConfig::mesh_audio(80_000).feedback,
        FeedbackMode::Steady
    );
}

#[test]
fn one_report_a_frame_and_two_repeats_at_the_end() {
    const FRAMES: u32 = 48;
    for (interval, steady_min) in [(41_667u64, 190), (20_000, 90), (33_333, 150)] {
        let mut counts = Vec::new();
        for mode in MODES {
            let mut rx = session(mode);
            let mut reports = Vec::new();
            for (f, frame) in stream(FRAMES, 4).chunks(4).enumerate() {
                let at = 20_000 + f as u64 * interval;
                for d in frame {
                    assert!(rx.on_datagram(at, &mut d.clone()));
                }
                reports.extend(run(&mut rx, at, at + interval));
            }
            let end = 20_000 + u64::from(FRAMES) * interval;
            reports.extend(run(&mut rx, end, end + 5_000_000));
            counts.push(reports.len());
            if mode == FeedbackMode::OnChange {
                let frames = (0..FRAMES).map(|f| 20_000 + u64::from(f) * interval + HOLD_US);
                let last = end - interval + HOLD_US;
                let due: Vec<u64> = frames.chain([last + 50_000, last + 150_000]).collect();
                assert_eq!(reports.iter().map(|r| r.0).collect::<Vec<_>>(), due);
                assert!(reports[reports.len() - 3..]
                    .iter()
                    .all(|r| r.1 == FRAMES * 4));
            }
        }
        assert_eq!(
            counts[1],
            FRAMES as usize + 2,
            "a frame every {interval} us"
        );
        assert!(
            counts[0] >= steady_min,
            "{} a frame every {interval} us",
            counts[0]
        );
    }
}

/// Behind a slower link the packets of a frame arrive one by one. A frame
/// still takes one report, or two if it is spread over more than the hold.
#[test]
fn a_frame_that_arrives_in_pieces_takes_one_report() {
    const FRAMES: u32 = 48;
    for (at, per_frame) in [
        ([0, 20, 40, 60], 1),
        ([0, 1_500, 3_000, 4_500], 1),
        ([0, 2_000, 4_000, 8_000], 2),
    ] {
        for interval in [41_667u64, 33_333, 20_000, 16_667] {
            let mut rx = session(FeedbackMode::OnChange);
            let mut reports = Vec::new();
            let mut arrivals: Vec<(u64, Vec<u8>)> = Vec::new();
            for (f, frame) in stream(FRAMES, 4).into_iter().enumerate() {
                let (frame_no, i) = (f as u64 / 4, f % 4);
                arrivals.push((20_000 + frame_no * interval + at[i], frame));
            }
            for (i, (now, d)) in arrivals.iter().enumerate() {
                assert!(rx.on_datagram(*now, &mut d.clone()));
                let until = arrivals.get(i + 1).map_or(now + 5_000_000, |a| a.0);
                reports.extend(run(&mut rx, *now, until));
            }
            assert!(reports.iter().all(|r| r.2.is_empty()));
            assert_eq!(reports.last().unwrap().1, FRAMES * 4);
            let (n, most) = (reports.len(), FRAMES as usize * per_frame + 2);
            let what = format!("packets after {at:?} us, a frame every {interval} us");
            if per_frame == 1 {
                assert_eq!(n, most, "{what}");
            } else {
                // Two frames in quick succession can share one.
                assert!(n <= most, "{n} reports, {what}");
            }
        }
    }
}

/// The same datagrams, some lost, some late, some twice, at the same times
/// for a receiver of each mode.
#[test]
fn losses_are_reported_alike_and_packets_acknowledged_in_time() {
    let (mut total, mut fewer) = ([0usize; 2], 0);
    for seed in 0..200u64 {
        let mut rng = Rng(seed);
        let frames = 40;
        let frags = 1 + (seed % 9) as usize;
        let interval = [2_500, 10_000, 20_000, 41_667, 70_000][(seed % 5) as usize];
        let spread = [900, 900, 4_000, 9_000][(seed / 5 % 4) as usize];
        let mut arrivals: Vec<(u64, Vec<u8>)> = Vec::new();
        for (i, d) in stream(frames, frags).into_iter().enumerate() {
            let at = 15_000 + (i / frags) as u64 * interval + rng.next() % spread;
            match rng.next() % 100 {
                0..=4 => arrivals.push((at + 20_000 + rng.next() % 9_000, d)), // sent again
                5..=6 => {}                                                    // never comes
                7..=8 => arrivals.extend([(at, d.clone()), (at + 3_000, d)]),
                _ => arrivals.push((at, d)),
            }
        }
        arrivals.sort_by_key(|a| a.0);
        let end = arrivals.last().unwrap().0 + 1_000_000;

        let runs = MODES.map(|mode| {
            let mut rx = session(mode);
            let mut reports = Vec::new();
            let mut arrived = Vec::new();
            let mut i = 0;
            while i < arrivals.len() {
                let now = arrivals[i].0;
                while i < arrivals.len() && arrivals[i].0 == now {
                    rx.on_datagram(now, &mut arrivals[i].1.clone());
                    i += 1;
                }
                arrived.push(now);
                reports.extend(run(&mut rx, now, arrivals.get(i).map_or(end, |a| a.0)));
            }
            for at in &arrived {
                assert!(
                    reports
                        .iter()
                        .any(|r| (*at..=at + REPORT_US).contains(&r.0)),
                    "{mode:?}, seed {seed}: nothing follows the packet of {at} us in time"
                );
            }
            reports
        });
        let asks = |r: &[Report]| -> Vec<(u64, Vec<(u32, u32)>)> {
            r.iter()
                .filter(|r| !r.2.is_empty())
                .map(|r| (r.0, r.2.clone()))
                .collect()
        };
        assert_eq!(asks(&runs[0]), asks(&runs[1]), "seed {seed}");
        assert_eq!(
            runs[0].last().unwrap().1,
            runs[1].last().unwrap().1,
            "seed {seed}"
        );
        for (sum, r) in total.iter_mut().zip(&runs) {
            *sum += r.len();
        }
        // One more is possible: where the 10 ms begin differs.
        assert!(runs[1].len() <= runs[0].len() + 1, "seed {seed}");
        fewer += usize::from(runs[1].len() < runs[0].len());
    }
    assert!(
        fewer >= 160 && total[1] * 10 < total[0] * 7,
        "{total:?}, fewer in {fewer}"
    );
}

/// While packets are missing, reports come as often in either mode.
#[test]
fn an_open_gap_keeps_reports_coming() {
    let runs = MODES.map(|mode| {
        let mut rx = session(mode);
        for (i, d) in stream(4, 1).iter().enumerate() {
            if i != 2 {
                assert!(rx.on_datagram(20_000, &mut d.clone()));
            }
        }
        // The gap is given up 100 ms after it opened.
        run(&mut rx, 20_000, 110_000)
    });
    assert!(runs[0].len() >= 9, "{:?}", runs[0]);
    assert_eq!(runs[0], runs[1]);
}

/// A repair brings no source packet, but what it completes is news.
#[test]
fn a_gap_filled_by_a_repair_is_acknowledged_in_time() {
    let fec = FecMode::FixedPpm(400_000);
    let mut tx = session_with(FeedbackMode::Steady, fec);
    let mut rx = session_with(FeedbackMode::OnChange, fec);
    // The last packet of the frame is lost. The repair comes when the first
    // is reported and nothing is due any more but that report's repeat.
    tx.send_frame(0, 0, Priority::Ref, &[7; 2_500]).unwrap();
    let all = sent(&mut tx, 0);
    let is = |d: &Vec<u8>, t| CommonHeader::decode(d).unwrap().pkt_type == t;
    let mut kinds = [PacketType::SourceData, PacketType::CodedRepair]
        .map(|t| all.iter().find(|d| is(d, t)).expect("sent").clone());
    assert!(rx.on_datagram(10_000, &mut kinds[0]));
    let before = run(&mut rx, 10_000, 16_000);
    assert_eq!(before.last().map(|r| r.1), Some(1));
    assert!(rx.on_datagram(16_000, &mut kinds[1]));
    let after = run(&mut rx, 16_000, 16_000 + REPORT_US + 1);
    assert_eq!(after.last().map(|r| r.1), Some(2), "{after:?}");
    assert_eq!(rx.stats().pkts_fec_recovered, 1);
}

/// The sender's own tail probe makes up for a lost report: one datagram.
#[test]
fn a_lost_report_costs_one_datagram() {
    let mut tx = session(FeedbackMode::Steady);
    let mut rx = session(FeedbackMode::OnChange);
    let (mut now, mut lost, mut sources, mut reports) = (0u64, false, 0, 0);
    let mut wire: Vec<(u64, bool, Vec<u8>)> = Vec::new();
    tx.send_frame(0, 0, Priority::Ref, &[1; 900]).unwrap();
    while now < 400_000 {
        let (due, later) = wire.into_iter().partition(|w| w.0 <= now);
        wire = later;
        for (_, to_rx, mut d) in due {
            let _ = if to_rx {
                rx.on_datagram(now, &mut d)
            } else {
                tx.on_datagram(now, &mut d)
            };
        }
        tx.on_timer(now);
        rx.on_timer(now);
        while rx.recv_packet_with(now, |_, _| ()).is_some() {}
        for d in sent(&mut tx, now) {
            sources +=
                usize::from(CommonHeader::decode(&d).unwrap().pkt_type == PacketType::SourceData);
            wire.push((now + 10_000, true, d));
        }
        for d in sent(&mut rx, now) {
            if report(&d).is_none() {
                continue;
            }
            reports += 1;
            if std::mem::replace(&mut lost, true) {
                wire.push((now + 10_000, false, d));
            }
        }
        now += 100;
    }
    assert_eq!(sources, 2);
    assert_eq!(
        reports, 4,
        "the lost one, the answer to the probe, two repeats"
    );
    assert!(!tx.has_tx_work());
}

/// Streams of all kinds over a lossy link: as many frames arrive in time.
#[test]
fn recovery_is_as_good() {
    let mut sums = [[0u64; 3]; 2];
    let mut n = 0u64;
    for rtt in [2u64, 20, 80] {
        for latency in [rtt * 3 / 2, rtt * 4 + 60] {
            for loss in [0.5f64, 2.0, 5.0, 12.0] {
                for (rate, fps) in [(0.1f64, 50u64), (4.0, 24), (4.0, 60)] {
                    for burst_len in [1.0, 4.0] {
                        n += 1;
                        for (mode, sum) in MODES.into_iter().zip(&mut sums) {
                            let c = SimCase {
                                burst_len,
                                fps,
                                secs: 10,
                                feedback: mode,
                                ..SimCase::new(rtt, latency.max(6), loss, rate)
                            };
                            let o = simulate(&c, 0xFEED ^ n);
                            let extra = o.pkts_rexmit + o.repairs_pro + o.repairs_arq;
                            for (s, v) in sum.iter_mut().zip([o.frames_bad, extra, o.feedback]) {
                                *s += v;
                            }
                        }
                    }
                }
            }
        }
    }
    let [[bad, extra, reports], [bad2, extra2, reports2]] = sums;
    println!(
        "bad {bad} {bad2}, repairs and repeats {extra} {extra2}, reports {reports} {reports2}"
    );
    assert!(bad2 * 100 <= bad * 103, "{sums:?}");
    assert!(extra2 * 100 <= extra * 103, "{sums:?}");
    assert!(reports2 * 100 <= reports * 80, "{sums:?}");
}
