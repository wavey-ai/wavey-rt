//! When a receiver reports ([`FeedbackMode`]): what `OnChange` leaves out,
//! and what it must not.

#[path = "support/wiresim.rs"]
#[allow(dead_code)]
mod wiresim;

use std::collections::VecDeque;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, FeedbackView, PacketType, COMMON_HDR_LEN};
use wavey_rt_core::{DeliveryMode, FecMode, FeedbackMode, Priority, Session, SessionConfig};
use wiresim::{simulate, Rng, SimCase, SimOutcome, Squeeze};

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

/// The sums of what matters over `cases`, for each mode: frames that came
/// late or not whole, packets sent beside the media, reports, and the mean of
/// the mean delay (µs).
fn sums(cases: &[SimCase]) -> [[u64; 4]; 2] {
    MODES.map(|feedback| {
        let mut sum = [0; 4];
        for (i, c) in cases.iter().enumerate() {
            let o: SimOutcome = simulate(&SimCase { feedback, ..*c }, 0xBEEF ^ i as u64);
            let extra = o.pkts_rexmit + o.repairs_pro + o.repairs_arq;
            let all = [o.frames_bad, extra, o.feedback, o.delay_mean_us];
            for (s, v) in sum.iter_mut().zip(all) {
                *s += v;
            }
        }
        sum[3] /= cases.len() as u64;
        sum
    })
}

/// `b` is no more than `a`, but for chance. A report some ms sooner or later
/// changes which packets a lossy or full link drops, so a run differs from
/// the next by a few late frames either way. Over 16,000 pairs of runs like
/// those below, the modes differed by less than 0.2 late frames a run.
fn no_worse(a: u64, b: u64) -> bool {
    b * 100 <= a * 125 + 1_000
}

/// Delivery at a playout time: the time is kept and as much is recovered,
/// also with jitter, which a report can fall into.
#[test]
fn timed_delivery_keeps_its_time() {
    for mode in [DeliveryMode::Tsbpd, DeliveryMode::Auto] {
        let mut cases = Vec::new();
        for (rtt, latency) in [(10u64, 40u64), (20, 60), (40, 120), (80, 200)] {
            for loss in [0.0f64, 1.0, 4.0] {
                for jitter_us in [0u64, 2_000, 8_000] {
                    for (rate, fps) in [(4.0f64, 30u64), (0.1, 50)] {
                        cases.push(SimCase {
                            mode,
                            jitter_us,
                            fps,
                            secs: 8,
                            ..SimCase::new(rtt, latency, loss, rate)
                        });
                    }
                }
            }
        }
        let [a, b] = sums(&cases);
        println!("{mode:?}: late, beside the media, reports, mean delay: {a:?} {b:?}");
        assert!(no_worse(a[0], b[0]), "{mode:?}: {a:?} {b:?}");
        assert!(b[1] * 100 <= a[1] * 105, "{mode:?}: {a:?} {b:?}");
        assert!(b[2] * 100 <= a[2] * 70, "{mode:?}: {a:?} {b:?}");
        // `Auto` holds packets for the playout time from the first loss it
        // notices. When that is, a run's mean delay turns on.
        if mode == DeliveryMode::Tsbpd {
            assert!(b[3].abs_diff(a[3]) <= 100, "{a:?} {b:?}");
        }
    }
}

/// A link that shrinks for two seconds and grows again, with a queue that
/// overflows, for the media or for the reports.
#[test]
fn a_link_that_shrinks_and_grows_does_as_well() {
    let squeezed = |down_mbps: f64, up_mbps: f64| {
        let mut cases = Vec::new();
        for mode in [DeliveryMode::Immediate, DeliveryMode::Tsbpd] {
            for rtt in [10u64, 40, 80] {
                for i in 0..6u64 {
                    cases.push(SimCase {
                        mode,
                        fps: [24, 30][i as usize % 2],
                        secs: 6,
                        link_mbps: 20.0,
                        squeeze: Some(Squeeze {
                            from_ms: 1_500 + i * 7,
                            to_ms: 3_500,
                            down_mbps,
                            up_mbps,
                            queue_bytes: [16_000, 64_000][i as usize / 2 % 2],
                        }),
                        ..SimCase::new(rtt, rtt * 2 + 60, 0.0, 3.6 + i as f64 * 0.13)
                    });
                }
            }
        }
        sums(&cases)
    };
    // To the receiver enough for the media, and not enough; then hardly
    // enough for the reports that come every 10 ms.
    for (down, up) in [(6.0, 0.0), (3.0, 0.0), (20.0, 0.03)] {
        let [a, b] = squeezed(down, up);
        let what = format!("{down} Mbit/s there, {up} back: {a:?} {b:?}");
        println!("{what}");
        assert!(no_worse(a[0], b[0]), "{what}");
        assert!(b[1] * 100 <= a[1] * 105 + 1_000, "{what}");
        assert!(b[2] < a[2], "{what}");
        assert!(b[3] * 100 <= a[3] * 102, "{what}");
    }
}

/// Packets that change places are not lost. Reports as such must not make
/// the sender repeat them, nor lead it to too short a round trip, after
/// which a lost one is asked for and sent twice.
#[test]
fn jitter_does_not_make_the_sender_repeat_more() {
    let mut cases = Vec::new();
    for loss in [1.0f64, 4.0] {
        for jitter_us in [2_000u64, 3_000, 4_000] {
            for i in 0..8u64 {
                cases.push(SimCase {
                    jitter_us,
                    fps: 30,
                    secs: 8,
                    ..SimCase::new(10, 40, loss, 3.6 + i as f64 * 0.1)
                });
            }
        }
    }
    let [a, b] = sums(&cases);
    println!("late, beside the media, reports, mean delay: {a:?} {b:?}");
    assert!(no_worse(a[0], b[0]), "{a:?} {b:?}");
    assert!(b[1] * 100 <= a[1] * 102, "{a:?} {b:?}");
}

/// A frame's report that gets lost costs one packet more, on a link the
/// sender knows: it repeats its newest packet, and the answer is back before
/// it would repeat that again. (With a latency below some three round trips
/// it repeats sooner, to be in time.)
#[test]
fn a_lost_report_costs_one_repeat() {
    const FRAMES: u32 = 200;
    for one_way_us in [500u64, 2_000, 5_000, 10_000] {
        let mut tx = session(FeedbackMode::Steady);
        let mut rx = session(FeedbackMode::OnChange);
        for s in [&mut tx, &mut rx] {
            s.seed_rtt_us(2 * one_way_us); // as the handshake does
        }
        let mut ways: [VecDeque<(u64, Vec<u8>)>; 2] = Default::default();
        let (mut frame, mut reports, mut lost) = (0, 0, 0);
        // 10 frames a second. Every fifth is reported in vain at first.
        let mut spoken_for = 0;
        let mut now = 0;
        while now < u64::from(FRAMES) * 100_000 {
            while ways[0].front().is_some_and(|d| d.0 <= now) {
                let mut d = ways[0].pop_front().unwrap().1;
                rx.on_datagram(now, &mut d);
            }
            while ways[1].front().is_some_and(|d| d.0 <= now) {
                let mut d = ways[1].pop_front().unwrap().1;
                tx.on_datagram(now, &mut d);
            }
            if now == u64::from(frame) * 100_000 {
                tx.send_frame(now, frame, Priority::Ref, &[1; 5_000])
                    .unwrap();
                frame += 1;
            }
            tx.on_timer(now);
            for d in sent(&mut tx, now) {
                ways[0].push_back((now + one_way_us, d));
            }
            rx.on_timer(now);
            while rx.recv_packet_with(now, |_, _| ()).is_some() {}
            for d in sent(&mut rx, now) {
                reports += 1;
                let first = spoken_for != frame;
                spoken_for = frame;
                if first && frame > 20 && frame.is_multiple_of(5) {
                    lost += 1;
                } else {
                    ways[1].push_back((now + one_way_us, d));
                }
            }
            now += 100;
        }
        let repeats = tx.stats().pkts_rexmit;
        assert_eq!((lost, repeats), (36, 36), "one way {one_way_us} us");
        // One for the frame, one after 50 ms, and the answer.
        assert!(reports <= FRAMES * 2 + 2 * 36, "{reports} reports");
    }
}
