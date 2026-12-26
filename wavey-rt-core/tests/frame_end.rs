//! Where the repairs of a frame go ([`RepairTiming`]) and how soon the
//! receiver asks for what they did not mend.

use std::collections::VecDeque;

#[path = "support/wiresim.rs"]
#[allow(dead_code)]
mod wiresim;

use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{
    CommonHeader, Feedback, FeedbackView, PacketType, RepairHeader, COMMON_HDR_LEN,
};
use wavey_rt_core::{DeliveryMode, Priority, RepairTiming, Session, SessionConfig};
use wiresim::{simulate, SimCase, SimOutcome};

use RepairTiming::{FrameEnd, Spread};

const PAYLOAD: usize = 1_000;

fn session(repair_timing: RepairTiming) -> Session {
    session_for(DeliveryMode::Immediate, 200_000, repair_timing)
}

fn session_for(mode: DeliveryMode, latency_us: u64, repair_timing: RepairTiming) -> Session {
    let mut s = Session::new(SessionConfig {
        max_bw_bps: 0,
        fec_window: 48,
        repair_timing,
        delivery_mode: mode,
        ..SessionConfig::mesh_video(latency_us)
    });
    s.seed_rtt_us(90_000);
    s
}

/// Tells `tx` that its peer lost this many packets of a million.
fn report_loss(tx: &mut Session, loss_ppm: u32) {
    feed(tx, 0, loss_ppm, 1, 0);
}

fn feed(tx: &mut Session, ack_seq: u32, loss_ppm: u32, seq: u32, now: u64) {
    feed_bursts(tx, ack_seq, (loss_ppm, 256), seq, now);
}

/// The same with the mean length of a burst, times 256.
fn feed_bursts(tx: &mut Session, ack_seq: u32, loss: (u32, u16), seq: u32, now: u64) {
    let (loss_ppm, burst_fp8) = loss;
    let fb = Feedback {
        ack_seq,
        echo_ts_us: u32::MAX,
        echo_delay_us: 0,
        sack_bits: 0,
        loss_ppm,
        burst_fp8,
        avail_slots: 1_000,
        naks: Vec::new(),
    };
    let mut d = vec![0u8; 256];
    let n = fb.encode(&mut d[COMMON_HDR_LEN..]).unwrap();
    let hdr = CommonHeader {
        pkt_type: PacketType::Feedback,
        flags: 0,
        path_id: 0,
        payload_len: n as u16,
        conn_id: 1,
        seq,
        timestamp_us: now as u32,
    };
    hdr.encode(&mut d).unwrap();
    assert!(tx.on_datagram(now, &mut d[..COMMON_HDR_LEN + n]));
}

/// Tells `tx` that its peer has every packet before `ack_seq`, and of 10% loss.
fn acknowledge(tx: &mut Session, ack_seq: u32, now: u64) {
    feed(tx, ack_seq, 100_000, 2, now);
}

fn sent(s: &mut Session, now: u64) -> Vec<Vec<u8>> {
    let mut buf = [0; MAX_DATAGRAM_LEN];
    std::iter::from_fn(|| {
        s.poll_transmit(now, &mut buf)
            .map(|(_, n)| buf[..n].to_vec())
    })
    .collect()
}

/// The datagrams of frame `id`, `packets` long.
fn frame(tx: &mut Session, now: u64, id: u32, packets: usize) -> Vec<Vec<u8>> {
    tx.send_frame(now, id, Priority::Ref, &vec![id as u8; PAYLOAD * packets]);
    sent(tx, now)
}

fn is_repair(d: &[u8]) -> bool {
    CommonHeader::decode(d).unwrap().pkt_type == PacketType::CodedRepair
}

/// The NAK ranges `rx` sends from `now` to `until`, with the times they left.
fn asked(rx: &mut Session, mut now: u64, until: u64) -> Vec<(u64, (u32, u32))> {
    let mut out = Vec::new();
    while now < until {
        rx.on_timer(now);
        for d in sent(rx, now) {
            if CommonHeader::decode(&d).unwrap().pkt_type == PacketType::Feedback {
                let naks = FeedbackView::decode(&d[COMMON_HDR_LEN..]).unwrap();
                out.extend(naks.naks().map(|r| (now, r)));
            }
        }
        now = rx.next_timeout_us(now).map_or(until, |t| t.max(now + 1));
    }
    out
}

/// A sender that knows of 10% loss, and a receiver that has the first frame.
fn pair(timing: RepairTiming, packets: usize) -> (Session, Session) {
    let (mut tx, mut rx) = (session(timing), session(timing));
    report_loss(&mut tx, 100_000);
    // (Not at 0, which the receiver takes for "no repair yet".)
    for mut d in frame(&mut tx, 0, 0, packets) {
        assert!(rx.on_datagram(8_333, &mut d));
    }
    while rx.recv_packet_with(8_333, |_, _| ()).is_some() {}
    (tx, rx)
}

#[test]
fn spread_is_the_default() {
    for cfg in [
        SessionConfig::default(),
        SessionConfig::mesh_video(80_000),
        SessionConfig::mesh_audio(80_000),
        SessionConfig::broadcast_video(80_000),
    ] {
        assert_eq!(cfg.repair_timing, Spread);
    }
}

#[test]
fn the_repairs_leave_behind_the_frame_and_are_about_as_many() {
    for (bytes, loss_ppm) in [2, 3, 10, 16, 31, 36, 60, 150]
        .into_iter()
        .flat_map(|b| [(b, 100_000), (b, 10_000)])
    {
        let packets = (PAYLOAD * bytes).div_ceil(1_316);
        let mut count = [0; 2];
        let mut nearest = usize::MAX;
        for (timing, n) in [Spread, FrameEnd].into_iter().zip(&mut count) {
            let mut tx = session(timing);
            report_loss(&mut tx, loss_ppm);
            for id in 0..50 {
                let out = frame(&mut tx, 1_000 * u64::from(id), id, bytes);
                let sources = out.iter().filter(|d| !is_repair(d)).count();
                assert_eq!(sources, packets);
                let repairs = out.len() - sources;
                *n += repairs;
                // A window of up to 96 packets: of frames of more than 64 the
                // last 48, or 24 where repairs are few.
                let held = match loss_ppm {
                    _ if packets <= 64 => packets,
                    100_000 => 48,
                    _ => 24,
                };
                if timing == FrameEnd && packets <= 64 {
                    assert!(out[sources..].iter().all(|d| is_repair(d)));
                } else if timing == FrameEnd {
                    let last = out.iter().rposition(|d| !is_repair(d)).unwrap();
                    if let Some(at) = out[..last].iter().rposition(|d| is_repair(d)) {
                        nearest = nearest.min(last - at);
                    }
                    assert!(out[last + 1 - held..=last].iter().all(|d| !is_repair(d)));
                    // (Two close the frame, and what is held: 48 x 28.8%.)
                    let behind = out.len() - 1 - last;
                    assert!(behind >= if held == 48 { 13 } else { 2 }, "{behind}");
                }
                // Every one behind the frame covers its end.
                for d in out.iter().rev().take_while(|d| is_repair(d)) {
                    let h = CommonHeader::decode(d).unwrap();
                    let r = RepairHeader::decode_with_common(h, d).unwrap();
                    let end = r.win_base + u32::from(r.win_len);
                    assert_eq!(end, (id + 1) * packets as u32);
                }
            }
        }
        // Not more of a long frame is without repairs than that.
        let held = if loss_ppm == 100_000 { 48 } else { 24 };
        if packets > 64 {
            assert!((held..2 * held).contains(&nearest), "{packets}: {nearest}");
        }
        // A receiver whose sender spreads the repairs would have reported
        // less, so the same report calls for a few less. (How many leave at
        // the same loss: `bursts_do_not_call_for_more_repairs_than_with_spread`.
        // The two round differently, which counts most in short frames.)
        let [spread, frame_end] = count;
        assert!(frame_end <= spread + 1, "{packets} packets: {count:?}");
        let (least, of) = match packets {
            ..8 => (19, 20),
            8..16 => (16, 20),
            _ => (18, 20),
        };
        assert!(
            frame_end * of >= spread * least,
            "{packets} packets: {count:?}"
        );
    }
}

#[test]
fn as_many_losses_as_repairs_are_mended_wherever_they_are() {
    for start in 0..13 {
        let (mut tx, mut rx) = pair(FrameEnd, 16);
        let out = frame(&mut tx, 41_667, 1, 16);
        let sources = out.iter().filter(|d| !is_repair(d)).count();
        let repairs = out.len() - sources;
        assert_eq!((sources, repairs), (13, 4));
        for (i, mut d) in out.into_iter().enumerate() {
            // Four in a row, or, from place 10 on, repairs among them.
            if !(start..start + repairs).contains(&i) {
                assert!(rx.on_datagram(50_000, &mut d));
            }
        }
        let mut got = 0;
        while rx.recv_packet_with(50_000, |_, _| ()).is_some() {
            got += 1;
        }
        assert_eq!(got, sources, "lost from {start}");
    }
}

#[test]
fn the_receiver_asks_once_the_repairs_have_stopped_coming() {
    for (timing, soonest, latest) in [(FrameEnd, 1_000, 1_000), (Spread, 4_000, 12_000)] {
        let (mut tx, mut rx) = pair(timing, 16);
        let out = frame(&mut tx, 41_667, 1, 16);
        let first = 13;
        // Three packets, and all repairs but the last: it cannot mend them.
        let mut lost = Vec::new();
        let last = out.len() - 1;
        for (i, mut d) in out.into_iter().enumerate() {
            let h = CommonHeader::decode(&d).unwrap();
            let gone = match h.pkt_type {
                PacketType::SourceData => [3, 11, 12].contains(&(h.seq - first)),
                _ => i != last,
            };
            if gone {
                lost.extend((h.pkt_type == PacketType::SourceData).then_some(h.seq));
            } else {
                assert!(rx.on_datagram(50_000, &mut d));
            }
        }
        let asked = asked(&mut rx, 50_000, 80_000);
        let mut seqs: Vec<u32> = asked.iter().flat_map(|a| a.1 .0..=a.1 .1).collect();
        seqs.sort_unstable();
        seqs.dedup();
        assert_eq!(seqs, lost, "{timing:?}");
        let last_first_asked = lost
            .iter()
            .map(|s| {
                asked
                    .iter()
                    .find(|a| (a.1 .0..=a.1 .1).contains(s))
                    .unwrap()
                    .0
            })
            .max()
            .unwrap();
        let after = last_first_asked - 50_000;
        assert!(
            (soonest..=latest).contains(&after),
            "{timing:?}: {after} us"
        );
    }
}

/// A relay sends on what it has of a frame. What the frames that never end
/// would have called for is not sent behind the next whole one.
#[test]
fn frames_without_an_end_save_up_no_repairs() {
    let payload = [7; PAYLOAD];
    for (loss_ppm, unfinished) in [
        (100_000, 1),
        (100_000, 10),
        (100_000, 1_100),
        (300_000, 400),
    ] {
        let mut most = [0; 2];
        for (timing, most) in [Spread, FrameEnd].into_iter().zip(&mut most) {
            let mut tx = session(timing);
            report_loss(&mut tx, loss_ppm);
            for id in 0..unfinished + 6 {
                let now = 41_667 * u64::from(id);
                for i in 0..if id < unfinished { 15 } else { 16 } {
                    tx.send_unit(now, id, i, 16, Priority::Ref, &payload)
                        .unwrap();
                }
                let repairs = sent(&mut tx, now).iter().filter(|d| is_repair(d)).count();
                if id >= unfinished {
                    *most = repairs.max(*most);
                }
            }
        }
        assert!(
            most[1] <= most[0] + 1,
            "{loss_ppm}, {unfinished} unfinished: {most:?} repairs"
        );
    }
}

/// The window of each repair of a frame.
fn windows(out: &[Vec<u8>]) -> Vec<(u32, u32)> {
    let repairs = out.iter().filter(|d| is_repair(d));
    repairs
        .map(|d| {
            let r = RepairHeader::decode_with_common(CommonHeader::decode(d).unwrap(), d).unwrap();
            (r.win_base, u32::from(r.win_len))
        })
        .collect()
}

/// Behind a frame of 2 to 200 packets a repair also covers the five frames
/// before, up to 96 packets, unless the receiver has acknowledged them.
/// `fec_window` is 48.
#[test]
fn a_repair_behind_a_frame_covers_the_frames_before() {
    for (packets, most) in [
        (1, 48),
        (2, 48),
        (8, 48),
        (10, 60),
        (14, 84),
        (24, 96),
        (30, 96),
        (48, 96),
        (60, 96),
        (200, 96),
        (201, 48),
        (600, 48),
    ] {
        for timing in [Spread, FrameEnd] {
            let mut tx = session(timing);
            report_loss(&mut tx, 100_000);
            let most = if timing == Spread { 48 } else { most };
            for id in 0..8 {
                let out = frame(
                    &mut tx,
                    10_000 * u64::from(id),
                    id,
                    packets as usize * 1_316 / PAYLOAD,
                );
                let widths = windows(&out);
                let packets_sent = out.iter().filter(|d| !is_repair(d)).count();
                assert_eq!(packets_sent, packets as usize);
                assert!(widths.iter().all(|w| w.1 <= most), "{packets}: {widths:?}");
                if timing == FrameEnd && !widths.is_empty() {
                    let widest = most.min((id + 1) * packets);
                    assert_eq!(widths.last().unwrap().1, widest, "{packets}: {widths:?}");
                }
            }
            // The receiver has it all: nothing before the next frame is covered.
            acknowledge(&mut tx, 8 * packets, 400_000);
            let out = frame(&mut tx, 400_000, 8, packets as usize * 1_316 / PAYLOAD);
            assert!(windows(&out).iter().all(|w| w.0 >= 8 * packets));
        }
    }
}

/// The datagrams of frame `id` in exactly `packets` packets.
fn frame_of(tx: &mut Session, now: u64, id: u32, packets: usize) -> Vec<Vec<u8>> {
    let out = frame(tx, now, id, packets * 1_316 / PAYLOAD);
    assert_eq!(out.iter().filter(|d| !is_repair(d)).count(), packets);
    out
}

/// The sequences a repair covers behind a frame of `packets` that follows a
/// keyframe of `key`, of which the receiver has `acked`, and `between` frames
/// of one packet.
fn covered_behind(key: usize, acked: u32, between: u32, packets: usize) -> Vec<(u32, u32)> {
    let mut tx = session(FrameEnd);
    report_loss(&mut tx, 100_000);
    frame_of(&mut tx, 0, 0, key);
    if acked > 0 {
        acknowledge(&mut tx, acked, 30_000);
    }
    for id in 1..=between {
        frame_of(&mut tx, 30_000 + 1_000 * u64::from(id), id, 1);
    }
    let mut out = windows(&frame_of(&mut tx, 41_667, between + 1, packets));
    out.dedup();
    out
}

/// A repair reaches further back than two frames for half of a keyframe, not
/// for less. Two frames, or `fec_window`, it covers in any case.
#[test]
fn a_repair_reaches_back_for_half_of_a_keyframe() {
    // 82 of 84 packets, and 56 of 110.
    assert_eq!(covered_behind(84, 0, 0, 14), [(2, 96)]);
    assert_eq!(covered_behind(110, 0, 0, 40), [(54, 96)]);
    // 56 of 240 is less than half, but not if the receiver has 130 of them.
    assert_eq!(covered_behind(240, 0, 0, 40), [(200, 80)]);
    assert_eq!(covered_behind(240, 130, 0, 40), [(184, 96)]);
    assert_eq!(covered_behind(240, 0, 0, 14), [(206, 48)]);
    // A frame twice as long is no keyframe.
    assert_eq!(covered_behind(120, 0, 0, 60), [(84, 96)]);
    // Single packets between two frames, as audio, are frames too.
    assert_eq!(covered_behind(84, 0, 4, 14), [(6, 96)]);
    assert_eq!(covered_behind(84, 0, 6, 14), [(56, 48)]);
    assert_eq!(covered_behind(84, 0, 6, 40), [(50, 80)]);

    // The frame behind the next one covers both, and nothing of the keyframe.
    let mut tx = session(FrameEnd);
    report_loss(&mut tx, 100_000);
    frame_of(&mut tx, 0, 0, 240);
    frame_of(&mut tx, 41_667, 1, 40);
    let out = windows(&frame_of(&mut tx, 83_333, 2, 40));
    assert!(out.iter().all(|w| *w == (240, 80)), "{out:?}");
}

/// Of a frame that a relay did not have whole only what it sent counts: the
/// repairs behind the next one reach back over the five frames before.
#[test]
fn a_frame_without_an_end_is_as_long_as_what_was_sent_of_it() {
    let mut tx = session(FrameEnd);
    report_loss(&mut tx, 100_000);
    for id in 0..10 {
        frame_of(&mut tx, 1_000 * u64::from(id), id, 12);
    }
    for i in 0..4 {
        tx.send_unit(10_000, 10, i, 20, Priority::Ref, &[7; PAYLOAD])
            .unwrap();
    }
    sent(&mut tx, 10_000);
    let out = windows(&frame_of(&mut tx, 11_000, 11, 12));
    assert!(!out.is_empty() && out.iter().all(|w| *w == (72, 64)), "{out:?}");
}

/// The end of a keyframe did not come, nor did a repair behind it. The repairs
/// of the frames behind it bring it, without a request.
#[test]
fn the_frames_behind_a_keyframe_bring_its_end() {
    // `cut` packets are missing, and `whole` says how many frames later the
    // keyframe is complete.
    for (key, packets, loss_ppm, cut, whole) in [
        (84, 14, 400_000, 40, 3),
        (180, 30, 100_000, 5, 1),
        (240, 40, 100_000, 5, 1),
    ] {
        let (mut tx, mut rx) = (session(FrameEnd), session(FrameEnd));
        report_loss(&mut tx, loss_ppm);
        let mut got = 0;
        for id in 0..5u32 {
            let now = 50_000 + 41_667 * u64::from(id);
            let count = if id == 0 { key } else { packets };
            for mut d in frame_of(&mut tx, now - 45_000, id, count) {
                let seq = CommonHeader::decode(&d).unwrap().seq as usize;
                if id > 0 || !is_repair(&d) && seq < key - cut {
                    rx.on_datagram(now, &mut d);
                }
            }
            while let Some(f) = rx.recv_packet_with(now, |p, _| p.frame_id) {
                got += usize::from(f == 0);
            }
            assert_eq!(got == key, id >= whole, "{key}, {id}: {got}");
        }
    }
}

/// Of a frame of 40 more is lost than its own repairs can mend. The next one
/// brings what is missing, long before an answer to a request could, also to
/// a receiver whose `fec_window` is the smallest of the presets.
#[test]
fn the_repairs_of_the_next_frame_mend_the_frame_before() {
    for (rx_window, packets, lost) in [(48, 40usize, 2..16), (32, 40, 2..16), (32, 48, 0..16)] {
        let mut tx = session(FrameEnd);
        let mut rx = Session::new(SessionConfig {
            fec_window: rx_window,
            max_bw_bps: 0,
            repair_timing: FrameEnd,
            ..SessionConfig::mesh_video(200_000)
        });
        rx.seed_rtt_us(90_000);
        report_loss(&mut tx, 100_000);
        let mut got = [0; 4];
        for id in 0..4u32 {
            let now = 50_000 + 41_667 * u64::from(id);
            let bytes = packets * 1_316 / PAYLOAD;
            for (i, mut d) in frame(&mut tx, now - 45_000, id, bytes)
                .into_iter()
                .enumerate()
            {
                if id != 2 || !lost.contains(&i) {
                    assert!(rx.on_datagram(now, &mut d));
                }
            }
            while let Some(f) = rx.recv_packet_with(now, |p, _| p.frame_id) {
                got[f as usize] += 1;
            }
            if id == 2 {
                assert!(got[2] < packets, "{got:?}");
            }
        }
        assert_eq!(got, [packets; 4], "window {rx_window}");
    }
}

/// With playout-time delivery only frames of up to two thirds of the window
/// keep their repairs for the end, and the receiver asks when it always did.
#[test]
fn playout_time_delivery_waits_for_the_end_of_short_frames_only() {
    let kinds = |timing, packets| {
        let mut tx = session_for(DeliveryMode::Tsbpd, 80_000, timing);
        report_loss(&mut tx, 100_000);
        (0..20)
            .flat_map(|id| {
                let now = 41_667 * u64::from(id);
                tx.send_frame(
                    now,
                    id,
                    Priority::Ref,
                    &vec![1u8; 1_316 * usize::from(packets)],
                );
                sent(&mut tx, now)
            })
            .map(|d| is_repair(&d))
            .collect::<Vec<_>>()
    };
    for packets in [2u16, 16, 32, 33, 40, 48, 60, 150] {
        let (spread, frame_end) = (kinds(Spread, packets), kinds(FrameEnd, packets));
        let split = |k: &[bool]| k.windows(2).filter(|w| w[0] && !w[1]).count();
        if packets <= 32 {
            // The one change from repairs to packets is that between frames.
            assert_eq!(split(&frame_end), 19, "{packets}");
        } else {
            assert_eq!(spread, frame_end, "{packets}");
        }
    }

    let mut tx = session(Spread);
    report_loss(&mut tx, 100_000);
    let mut rx = [Spread, FrameEnd].map(|t| session_for(DeliveryMode::Tsbpd, 300_000, t));
    let mut requests = [Vec::new(), Vec::new()];
    for id in 0..20 {
        let now = 41_667 * u64::from(id) + 45_000;
        for (i, d) in frame(&mut tx, now - 45_000, id, 16).iter().enumerate() {
            if ![3, 4, 5, 6, 7, 12, 13, 14, 15, 16].contains(&i) || id % 3 == 0 {
                for rx in &mut rx {
                    assert!(rx.on_datagram(now, &mut d.clone()));
                }
            }
        }
        for (rx, requests) in rx.iter_mut().zip(&mut requests) {
            requests.extend(asked(rx, now, now + 41_000));
        }
    }
    assert!(requests[0].len() > 20);
    assert_eq!(requests[0], requests[1]);
}

/// Gives `rx` the frame `out`, of which the packets `lost` (from 0) and all but
/// `repairs` of the repairs are lost, and returns when it first asked for each
/// of them, after `now`.
fn asked_after(
    rx: &mut Session,
    out: Vec<Vec<u8>>,
    now: u64,
    lost: &[u32],
    repairs: usize,
) -> Vec<u64> {
    let first = CommonHeader::decode(&out[0]).unwrap().seq;
    let mut taken = 0;
    for mut d in out {
        let seq = CommonHeader::decode(&d).unwrap().seq;
        let gone = if is_repair(&d) {
            taken += 1;
            taken > repairs
        } else {
            lost.contains(&(seq - first))
        };
        if !gone {
            assert!(rx.on_datagram(now, &mut d));
        }
    }
    let asked = asked(rx, now, now + 35_000);
    lost.iter()
        .map(|l| {
            let (at, _) = asked
                .iter()
                .find(|(_, r)| (r.0..=r.1).contains(&(first + l)))
                .unwrap_or_else(|| panic!("{l} not asked for: {asked:?}"));
            at - now
        })
        .collect()
}

#[test]
fn a_lost_end_is_asked_for_when_the_repairs_stop_or_do_not_come() {
    // Lost with what is before it: one repair cannot mend both.
    for (repairs, after) in [(1, 1_000), (0, 4_000)] {
        let (mut tx, mut rx) = pair(FrameEnd, 16);
        let out = frame(&mut tx, 41_667, 1, 16);
        let got = asked_after(&mut rx, out, 50_000, &[5, 11, 12], repairs);
        assert_eq!(got, [after; 3], "{repairs} repairs");
    }
}

/// The repairs of a frame come behind it, so between them and the next frame
/// is a whole frame interval. Also at 5 frames a second the receiver waits for
/// them before it asks.
#[test]
fn a_slow_stream_waits_for_its_repairs_too() {
    for interval in [41_667, 100_000, 200_000] {
        let (mut tx, mut rx) = pair(FrameEnd, 16);
        // More is lost than the one repair that comes can mend.
        let out = frame(&mut tx, interval, 1, 16);
        let got = asked_after(&mut rx, out, 8_333 + interval, &[3, 5], 1);
        assert_eq!(got, [1_000; 2], "{interval}");
    }
}

/// With no repairs to wait for, packets that overtake each other do not make
/// a receiver with `FrameEnd` ask later than one without.
#[test]
fn without_repairs_nothing_is_asked_for_later() {
    let ask = |timing| {
        let mut tx = session(timing);
        let mut rx = session(timing);
        let mut now = 50_000;
        for id in 0..2 {
            // One packet of a frame comes 4 ms after those behind it.
            let mut out = frame(&mut tx, now - 45_000, id, 16);
            let mut late = out.remove(3);
            for mut d in out {
                assert!(rx.on_datagram(now, &mut d));
            }
            assert!(rx.on_datagram(now + 4_000, &mut late));
            while rx.recv_packet_with(now + 4_000, |_, _| ()).is_some() {}
            now += 41_667;
        }
        // Of the third, two are lost and the rest is drawn out over 6 ms.
        let out = frame(&mut tx, now - 45_000, 2, 16);
        let mut first = [0; 2];
        for (i, mut d) in out.into_iter().enumerate() {
            let at = now + 500 * i as u64;
            if ![2, 5].contains(&i) {
                assert!(rx.on_datagram(at, &mut d));
            }
            let until = at + if i == 12 { 35_000 } else { 500 };
            for (t, r) in asked(&mut rx, at, until) {
                for (f, l) in first.iter_mut().zip([28, 31]) {
                    if *f == 0 && (r.0..=r.1).contains(&l) {
                        *f = t - now;
                    }
                }
            }
        }
        first
    };
    let (spread, frame_end) = (ask(Spread), ask(FrameEnd));
    assert!(spread.iter().all(|t| *t > 0), "{spread:?}");
    assert!(
        frame_end.iter().zip(&spread).all(|(f, s)| *f > 0 && f <= s),
        "{frame_end:?} {spread:?}"
    );
}

#[test]
fn packets_that_overtake_each_other_are_waited_for() {
    let after = [Spread, FrameEnd].map(|timing| {
        let (mut tx, mut rx) = pair(timing, 16);
        // One packet of a frame comes 4 ms after those behind it.
        let mut out = frame(&mut tx, 41_667, 1, 16);
        out.retain(|d| !is_repair(d));
        let mut late = out.remove(3);
        for mut d in out {
            assert!(rx.on_datagram(50_000, &mut d));
        }
        assert!(rx.on_datagram(54_000, &mut late));
        while rx.recv_packet_with(54_000, |_, _| ()).is_some() {}
        let out = frame(&mut tx, 83_333, 2, 16);
        asked_after(&mut rx, out, 92_000, &[5, 11, 12], 1)
    });
    assert!(after[1].iter().all(|t| *t >= 5_000), "{after:?}");
    // The end of a frame may still be on its way, as ever.
    assert_eq!(after[0][1..], after[1][1..]);
}

/// The repairs of a frame come at its end, but a sender may take long over it.
#[test]
fn a_packet_missing_early_in_a_slow_frame_is_asked_for_before_the_end() {
    const SPACING: u64 = 1_500;
    let (mut tx, mut rx) = pair(FrameEnd, 16);
    let payload = [7; PAYLOAD];
    let mut first_asked = None;
    for i in 0..40 {
        let now = 50_000 + SPACING * u64::from(i);
        tx.send_unit(now, 1, i, 40, Priority::Ref, &payload)
            .unwrap();
        for mut d in sent(&mut tx, now) {
            if i != 2 {
                assert!(rx.on_datagram(now, &mut d));
            }
        }
        let naks = asked(&mut rx, now, now + SPACING);
        first_asked = first_asked.or(naks.first().map(|n| n.0));
    }
    // It was missed when the packet behind it came.
    assert_eq!(first_asked, Some(50_000 + 3 * SPACING + 25_000));
}

/// A repair from the middle of a frame (of a sender that spreads them) covers
/// a lost packet, and everything behind it is lost too: the end of the frame
/// is as urgent as the rest of it, not given up.
#[test]
fn the_end_behind_a_lost_packet_a_repair_covers_is_asked_for() {
    // Far from 0, which no timestamp must be taken for.
    const START: u64 = 10_000_000;
    let mut asked_for_end = 0;
    for upto in 0..12 {
        let mut tx = session(Spread);
        report_loss(&mut tx, 100_000);
        let mut rx = session(FrameEnd);
        for f in 0..2 {
            let (sent, now) = (START + 41_667 * u64::from(f), START + 50_000 * u64::from(f));
            for mut d in frame(&mut tx, sent, f, 16) {
                let h = CommonHeader::decode(&d).unwrap();
                let end = if is_repair(&d) {
                    let r = RepairHeader::decode_with_common(h, &d).unwrap();
                    r.win_base + u32::from(r.win_len) - 1
                } else {
                    h.seq
                };
                // Of the second frame: packets 0..upto, and the repairs that
                // end with one of the next.
                let taken = if is_repair(&d) {
                    end < 25
                } else {
                    end < 13 + upto
                };
                if f == 0 || taken {
                    assert!(rx.on_datagram(now, &mut d));
                }
            }
            while rx.recv_packet_with(now, |_, _| ()).is_some() {}
        }
        if upto == 0 {
            continue; // Nothing says how long the frame is.
        }
        let naks = asked(&mut rx, START + 50_000, START + 70_000);
        assert!(naks.iter().any(|n| n.1 .1 == 25), "{upto}: {naks:?}");
        assert!(rx.stats().pkts_dropped == 0, "{upto}");
        asked_for_end += 1;
    }
    assert_eq!(asked_for_end, 11);
}

#[test]
fn slow_repairs_are_waited_for() {
    // A link that takes 1.5 ms for each packet, and nothing missing in the
    // end: the receiver must not ask. (It learns the spacing from a frame.)
    let (mut tx, mut rx) = pair(FrameEnd, 16);
    let mut requests = 0;
    for id in 1..20u32 {
        let at = u64::from(id) * 60_000;
        for (i, mut d) in frame(&mut tx, at, id, 16).into_iter().enumerate() {
            let now = at + 10_000 + i as u64 * 1_500;
            let naks = asked(&mut rx, now - 1_500, now);
            requests += if id > 1 { naks.len() } else { 0 };
            let seq = CommonHeader::decode(&d).unwrap().seq;
            if is_repair(&d) || ![2, 7, 12].contains(&(seq % 13)) {
                assert!(rx.on_datagram(now, &mut d));
            }
            while rx.recv_packet_with(now, |_, _| ()).is_some() {}
        }
        let done = at + 10_000 + 17 * 1_500;
        requests += if id > 1 {
            asked(&mut rx, done, at + 58_000).len()
        } else {
            0
        };
        assert!(!rx.has_buffered_media());
    }
    assert_eq!(requests, 0);

    // More is missing than the repairs can mend: it asks behind the last one.
    let at = 20 * 60_000 + 10_000;
    let mut naks = Vec::new();
    let mut last = 0;
    for (i, mut d) in frame(&mut tx, at, 20, 16).into_iter().enumerate() {
        last = at + i as u64 * 1_500;
        naks.extend(asked(&mut rx, last - 1_500, last));
        if is_repair(&d) || ![1, 3, 5, 7, 9, 12].contains(&i) {
            assert!(rx.on_datagram(last, &mut d));
        }
    }
    assert!(naks.is_empty(), "{naks:?}");
    let first = asked(&mut rx, last, at + 58_000)[0].0;
    assert_eq!(first, last + 3_500);
    for mut d in frame(&mut tx, at + 48_000, 21, 16) {
        assert!(rx.on_datagram(at + 50_000, &mut d));
    }

    // The link is fast again: so is the request, some frames later.
    for id in 22..40 {
        let now = u64::from(id) * 60_000 + 10_000;
        for (i, mut d) in frame(&mut tx, now - 10_000, id, 16).into_iter().enumerate() {
            if ![2, 7, 12].contains(&i) {
                assert!(rx.on_datagram(now, &mut d));
            }
        }
        while rx.recv_packet_with(now, |_, _| ()).is_some() {}
    }
    let out = frame(&mut tx, 40 * 60_000, 40, 16);
    let got = asked_after(&mut rx, out, 40 * 60_000 + 10_000, &[5, 11, 12], 2);
    assert_eq!(got, [1_000; 3]);
}

fn total(timing: [RepairTiming; 2], rtt_ms: u64, burst_len: f64) -> [u64; 4] {
    let mut sum = [0; 4];
    for seed in 0..24 {
        let c = SimCase {
            mode: DeliveryMode::Immediate,
            repair_timing: timing,
            burst_len,
            secs: 10,
            pace: wiresim::Pace::MeshVideo,
            // 16 packets a frame.
            ..SimCase::new(rtt_ms, 200, 10.0, 4.0)
        };
        let o: SimOutcome = simulate(&c, 0xF4A3 + seed);
        assert!(o.delay_mean_us > 0);
        let extra = o.pkts_rexmit + o.repairs_pro + o.repairs_arq;
        for (s, v) in sum
            .iter_mut()
            .zip([o.delay_mean_us, extra, o.frames_bad, o.feedback])
        {
            *s += v;
        }
    }
    sum
}

/// A receiver whose sender keeps the repairs back sees every loss at its full
/// length and reports more. That calls for no more repairs: on a link that is
/// nearly full they would be lost too.
#[test]
fn bursts_do_not_call_for_more_repairs_than_with_spread() {
    let [spread, frame_end] = [Spread, FrameEnd].map(|t| total([t; 2], 40, 4.0));
    println!("{spread:?} {frame_end:?}");
    assert!(frame_end[1] <= spread[1], "{spread:?} {frame_end:?}");
    assert!(
        frame_end[1] * 10 >= spread[1] * 9,
        "{spread:?} {frame_end:?}"
    );
    assert!(frame_end[0] < spread[0], "{spread:?} {frame_end:?}");
}

/// A frame that is lost whole shows when the next one begins. With a short
/// budget its time is nearly over then.
#[test]
fn a_frame_lost_whole_is_asked_for_at_once_if_time_is_short() {
    for (latency_us, after) in [(150_000, 0), (400_000, 1_000)] {
        let new = || session_for(DeliveryMode::Immediate, latency_us, FrameEnd);
        let (mut tx, mut rx) = (new(), new());
        report_loss(&mut tx, 100_000);
        for id in 0..3 {
            let now = 41_667 * u64::from(id);
            let out = frame(&mut tx, now, id, 16);
            for mut d in out {
                // The next frame and its repairs come all together.
                if id != 1 {
                    assert!(rx.on_datagram(now + 45_000, &mut d));
                }
            }
        }
        let now = 2 * 41_667 + 45_000;
        let asked = asked(&mut rx, now, now + 30_000);
        let first = asked.first().map(|(at, r)| (at - now, *r));
        assert_eq!(first, Some((after, (13, 25))), "budget {latency_us}");
    }
}

/// The same, to the microsecond: it asks at once if the answer would come less
/// than 25 ms before the playout time of what arrived last, not only when it
/// would come too late.
#[test]
fn a_request_leaves_at_once_if_its_answer_would_come_in_the_last_25_ms() {
    // How long after the third frame the second, lost whole, is asked for.
    let asked_after = |latency_us| {
        let new = || session_for(DeliveryMode::Immediate, latency_us, FrameEnd);
        let (mut tx, mut rx) = (new(), new());
        report_loss(&mut tx, 100_000);
        for id in [0, 1, 2] {
            let now = 41_667 * u64::from(id);
            for mut d in frame(&mut tx, now, id, 16) {
                if id != 1 {
                    assert!(rx.on_datagram(now + 45_000, &mut d));
                }
            }
        }
        let now = 2 * 41_667 + 45_000;
        asked(&mut rx, now, now + 30_000)[0].0 - now
    };
    // The first frame is due `latency_us` after it arrived at 45 ms, and an
    // answer comes a round trip after the third frame.
    let edge = 2 * 41_667 + 90_000 + 25_000;
    for (latency_us, after) in [
        (edge - 25_001, 0),
        (edge - 20_000, 0),
        (edge - 10_000, 0),
        (edge - 1, 0),
        (edge, 1_000),
        (edge + 20_000, 1_000),
    ] {
        assert_eq!(asked_after(latency_us), after, "{latency_us}");
    }
}

/// The receiver of a short frame lost whole can get no answer in time: only
/// the repairs of the next frame help, and one burst must not take them all.
/// Of 40 repairs for 100 packets or more it does not, and they stay behind the
/// frame: 11% of loss in bursts of 2 calls for 38, and 12% for 42. And so they
/// do where there are no bursts, but single losses.
#[test]
fn repairs_that_are_the_last_help_leave_as_with_spread() {
    const PAIRS: (u32, u16) = (110_000, 512);
    let second_at = |loss, timing, latency_us, packets: usize, acknowledged| {
        let mut tx = session_for(DeliveryMode::Immediate, latency_us, timing);
        feed_bursts(&mut tx, 0, loss, 1, 0);
        let bytes = packets * 1_316 / PAYLOAD;
        frame(&mut tx, 0, 0, bytes);
        if acknowledged {
            feed_bursts(&mut tx, packets as u32, loss, 2, 41_000);
        }
        let out = frame(&mut tx, 41_667, 1, bytes);
        assert_eq!(out.iter().filter(|d| !is_repair(d)).count(), packets);
        out.iter().map(|d| is_repair(d)).collect::<Vec<_>>()
    };
    let second = |timing, latency_us, packets, acknowledged| {
        second_at(PAIRS, timing, latency_us, packets, acknowledged)
    };
    let behind = |kinds: &[bool]| kinds.is_sorted();
    for packets in [6, 10, 15] {
        for loss in [(120_000, 512), (300_000, 512), (180_000, 256), (110_000, 383)] {
            let kinds = second_at(loss, FrameEnd, 60_000, packets, false);
            assert!(behind(&kinds), "{loss:?}: {kinds:?}");
        }
        assert!(!behind(&second_at((110_000, 384), FrameEnd, 60_000, packets, false)));
        // An answer would come after 132 ms, and none is sent after 85.
        let kinds = [Spread, FrameEnd].map(|t| second(t, 60_000, packets, false));
        let [spread, frame_end] = kinds.each_ref().map(|k| {
            // The repairs in front of the last packet, and all.
            let last = k.iter().rposition(|r| !r).unwrap();
            let repairs = |k: &[bool]| k.iter().filter(|r| **r).count();
            (repairs(&k[..last]), repairs(k))
        });
        // (What the frame before left over can move one.)
        assert!(frame_end.0 >= 1 && frame_end.0 + 1 >= spread.0, "{kinds:?}");
        assert!(frame_end.1.abs_diff(spread.1) <= 1, "{kinds:?}");
        // The frame before is there, over, or can be asked for.
        assert!(behind(&second(FrameEnd, 60_000, packets, true)));
        assert!(behind(&second(FrameEnd, 40_000, packets, false)));
        assert!(behind(&second(FrameEnd, 200_000, packets, false)));
    }
    // Longer ones lose less with all repairs behind them.
    assert!(behind(&second(FrameEnd, 60_000, 16, false)));
}

/// Frames of one packet, as audio, have no end to wait for: every datagram of
/// both ends is the same with either setting, and leaves at the same time.
#[test]
fn frames_of_one_packet_are_sent_and_asked_for_as_with_spread() {
    for (rtt_ms, loss, burst_len) in [(13, 5.0, 1.0), (40, 10.0, 4.0), (90, 5.0, 1.0)] {
        for seed in 0..8 {
            let [spread, frame_end] = [Spread, FrameEnd].map(|timing| {
                let c = SimCase {
                    mode: DeliveryMode::Immediate,
                    repair_timing: [timing; 2],
                    burst_len,
                    secs: 20,
                    pace: wiresim::Pace::MeshVideo,
                    ..SimCase::new(rtt_ms, 200, loss, 0.2)
                };
                simulate(&c, 0xA0D1 + seed)
            });
            assert!(spread.repairs_pro > 0 && spread.pkts_rexmit > 0);
            // One packet each: 24 frames a second and nothing more.
            assert!((400..=spread.frames_total).contains(&spread.delivered));
            assert_eq!(spread.wire_hash, frame_end.wire_hash, "{rtt_ms} ms");
            assert_eq!(spread.delay_mean_us, frame_end.delay_mean_us, "{rtt_ms} ms");
        }
    }
}

/// A stream of audio, a packet every 20 ms, between 24 video frames a second
/// of `sizes` packets in turn, with 10% single losses both ways. Returns how
/// many audio packets came more than 10 ms late or never, how many video
/// frames more than half a frame interval late or never, and what was sent.
fn audio_and_video(timing: RepairTiming, rtt_ms: u64, sizes: &[usize], seed: u64) -> [u64; 3] {
    const SECS: u64 = 20;
    struct Unit {
        sent_us: u64,
        left: usize,
        audio: bool,
        late: bool,
    }
    let mut ends = [timing; 2].map(|t| {
        let mut s = session_for(DeliveryMode::Immediate, 200_000, t);
        s.seed_rtt_us(rtt_ms * 1_000);
        s
    });
    let mut rng = wiresim::Rng(seed);
    let mut wire = [const { VecDeque::<(u64, Vec<u8>)>::new() }; 2];
    let mut units: Vec<Unit> = Vec::new();
    let (mut frames, mut sounds, mut packets) = (0, 0, 0);
    // (Not from 0, which no timestamp must be taken for.)
    const START: u64 = 1_000_000;
    let mut now = START;
    while now < START + SECS * 1_000_000 + 600_000 {
        let sending = now < START + SECS * 1_000_000;
        if sending && now >= START + frames * 41_667 {
            let left = sizes[frames as usize % sizes.len()];
            let id = units.len() as u32;
            let frags = ends[0].send_frame(now, id, Priority::Ref, &vec![7; 1_316 * left]);
            assert_eq!(frags.unwrap(), left);
            units.push(Unit {
                sent_us: now,
                left,
                audio: false,
                late: true,
            });
            frames += 1;
        }
        if sending && now >= START + sounds * 20_000 {
            let id = units.len() as u32;
            let sound = [7; 160];
            ends[0]
                .send_unit(now, id, 0, 1, Priority::Audio, &sound)
                .unwrap();
            units.push(Unit {
                sent_us: now,
                left: 1,
                audio: true,
                late: true,
            });
            sounds += 1;
        }
        for end in 0..2 {
            while wire[end].front().is_some_and(|d| d.0 <= now) {
                let mut d = wire[end].pop_front().unwrap().1;
                ends[end].on_datagram(now, &mut d);
            }
            ends[end].on_timer(now);
        }
        while let Some(id) = ends[1].recv_packet_with(now, |m, _| m.frame_id) {
            let u = &mut units[id as usize];
            u.left -= 1;
            let most = if u.audio { 10_000 } else { 20_833 };
            u.late = u.left > 0 || now - u.sent_us > rtt_ms * 500 + most;
        }
        for (end, to) in [(0, 1), (1, 0)] {
            for d in sent(&mut ends[end], now) {
                packets += u64::from(end == 0);
                if rng.next() % 10 != 0 {
                    wire[to].push_back((now + rtt_ms * 500, d));
                }
            }
        }
        now += 250;
    }
    let late = |audio| units.iter().filter(|u| u.audio == audio && u.late).count() as u64;
    [late(true), late(false), packets]
}

/// Audio in a session of its own is the same with either setting. Between
/// video frames it is not: the repairs around it leave at other times, and so
/// do the requests. (With 200 streams instead of 12, late of 200,000 packets
/// with `Spread` and `FrameEnd`: 21,060 and 21,061 at 5 ms, 23,426 and 22,113
/// at 13 ms, 28,893 and 25,691 at 40 ms, for the first three cases.)
#[test]
fn audio_between_video_frames_is_no_later() {
    let of = |timing, rtt_ms, sizes| {
        (0..12).fold([0; 3], |mut sum, seed| {
            let one = audio_and_video(timing, rtt_ms, sizes, 0xAB01 + seed);
            sum.iter_mut().zip(one).for_each(|(s, n)| *s += n);
            sum
        })
    };
    let mixed: &[usize] = &[60, 1, 1, 1, 12];
    for (rtt_ms, sizes) in [
        (5, mixed),
        (13, mixed),
        (40, mixed),
        (40, &[40]),
        (90, &[8, 3]),
    ] {
        let [spread, frame_end] = [Spread, FrameEnd].map(|t| of(t, rtt_ms, sizes));
        println!("rtt {rtt_ms} frames {sizes:?}: [late audio, late video, packets] {spread:?} {frame_end:?}");
        // Of 12,000 audio packets. Over a short way both are level, and one
        // in twenty more is chance.
        let of_twenty = if rtt_ms < 40 { 21 } else { 20 };
        assert!(
            frame_end[0] * 20 <= spread[0] * of_twenty,
            "{sizes:?}: {spread:?} {frame_end:?}"
        );
        assert!(
            frame_end[1] <= spread[1],
            "{sizes:?}: {spread:?} {frame_end:?}"
        );
        assert!(
            frame_end[2] * 50 <= spread[2] * 51,
            "{sizes:?}: {spread:?} {frame_end:?}"
        );
    }
}

/// Every mix of ends works, and `FrameEnd` at the sender is what counts.
#[test]
fn frames_come_sooner_with_any_peer() {
    for (rtt_ms, burst_len) in [(13, 1.0), (90, 1.0), (90, 2.0)] {
        let owd = rtt_ms * 500;
        let all = [
            [Spread; 2],
            [FrameEnd, Spread],
            [Spread, FrameEnd],
            [FrameEnd; 2],
        ]
        .map(|t| total(t, rtt_ms, burst_len));
        // What a frame waits on average, beyond the way there.
        let wait = all.map(|t| t[0] / 24 - owd);
        println!("rtt {rtt_ms} burst {burst_len}: wait {wait:?} us, {all:?}");
        // (The first frames are late with both: no repairs before a report.)
        assert!(
            wait[1] * 3 < wait[0] * 2 && wait[3] * 3 < wait[0] * 2,
            "{wait:?}"
        );
        assert!(wait[2] <= wait[0] * 21 / 20, "{wait:?}");
        // Of 11,520 packets in ten seconds.
        let packets = 24 * 240 * 16;
        assert!(all[3][1] < all[0][1] + packets / 25, "{all:?}");
        assert!(all[3][2] <= all[0][2] + 2, "{all:?}");
        // There is time for many requests: no frame is ever given up.
        assert!(rtt_ms != 13 || all.iter().all(|t| t[2] == 0), "{all:?}");
    }
}

/// From here on `Spread` keeps the repairs of the last 24 packets back, with a
/// window of 48.
const HEAVY: u32 = 120_000;

/// The datagrams of 20 frames at this loss.
fn frames_at(mode: DeliveryMode, loss_ppm: u32, packets: usize) -> Vec<Vec<Vec<u8>>> {
    let mut tx = session_for(mode, 200_000, Spread);
    report_loss(&mut tx, loss_ppm);
    let bytes = packets * 1_316 / PAYLOAD;
    (0..20)
        .map(|id| frame(&mut tx, 41_667 * u64::from(id), id, bytes))
        .collect()
}

/// How many packets at the end of a frame have no repair between them.
fn undivided(out: &[Vec<u8>]) -> usize {
    let last = out.iter().rposition(|d| !is_repair(d)).unwrap();
    let before = out[..last].iter().rev();
    1 + before.take_while(|d| !is_repair(d)).count()
}

/// A loss of 12% or more is where `Spread` keeps the repairs of the last half
/// window back, and only with immediate delivery. There are as many of them,
/// and of a longer frame the first ones leave between its packets as ever.
#[test]
fn at_a_heavy_loss_spread_keeps_the_last_repairs_back() {
    for packets in [2, 4, 8, 16, 24, 25, 40, 48, 49, 72, 150, 330] {
        let held = packets.min(24);
        let repairs = |frames: &[Vec<Vec<u8>>]| -> Vec<usize> {
            let of = |f: &Vec<Vec<u8>>| f.iter().filter(|d| is_repair(d)).count();
            frames.iter().map(of).collect()
        };
        let [below, heavy] = [HEAVY - 1, HEAVY].map(|loss_ppm| {
            let frames = frames_at(DeliveryMode::Immediate, loss_ppm, packets);
            let least = frames.iter().map(|f| undivided(f)).min().unwrap();
            if loss_ppm == HEAVY {
                assert!(least >= held, "{packets}: {least}");
            } else if packets >= 8 {
                assert!(least < 8, "{packets}: {least}");
            }
            // Before that they go on.
            assert!(least < held + 8, "{packets}: {least}");
            // Each reaches as far back as the first one that was kept back
            // would, if the window does not hold the frame anyway.
            let behind = frames.last().unwrap();
            let last = behind.iter().rposition(|d| !is_repair(d)).unwrap();
            let widths = windows(&behind[last + 1..]);
            let wide = if loss_ppm == HEAVY && packets > 48 { 72 } else { 48 };
            let sent = 20 * packets as u32;
            assert!(!widths.is_empty());
            for (base, width) in widths {
                assert_eq!(base + width, sent, "{packets}");
                // (Four short frames are not so long.)
                assert!(width == wide || packets < 16, "{packets}: {width}");
            }
            let among = windows(&behind[..last]);
            assert!(among.iter().all(|w| w.1 <= 48), "{packets}: {among:?}");
            repairs(&frames)
        });
        let sum = |v: &[usize]| v.iter().sum::<usize>();
        // (The formula calls for up to a twentieth less, and the credit left
        // over at the end of a short frame is counted differently.)
        let (a, b) = (sum(&below), sum(&heavy));
        assert!(b <= a + 20 && b * 10 >= a * 9, "{packets}: {a} and {b}");
        let (least, most) = (heavy.iter().min().unwrap(), heavy.iter().max().unwrap());
        assert!(most - least <= 1, "{packets}: {heavy:?}");
        if packets >= 8 {
            let frames = frames_at(DeliveryMode::Tsbpd, 3 * HEAVY, packets);
            assert!(frames.iter().any(|f| undivided(f) < held), "{packets}");
        }
    }
}

/// The loss reported can be above the line for one report and below it for the
/// next, also in the middle of a frame. No repair is lost on the way, and none
/// is sent for what another one was sent for already.
#[test]
fn a_loss_that_hovers_around_the_line_costs_no_repairs() {
    let payload = [7; PAYLOAD];
    for packets in [8u16, 40, 100] {
        // After how many packets the report changes: never, in every place of
        // a frame, with each frame, seldom.
        let count = |loss: [u32; 2], every: u32| -> i64 {
            let mut tx = session(Spread);
            let (mut n, mut repairs) = (0u32, 0);
            for id in 0..200u32 {
                let now = 41_667 * u64::from(id);
                for i in 0..packets {
                    if n % every == 0 {
                        feed(&mut tx, 0, loss[(n / every) as usize % 2], 1 + n, now);
                    }
                    n += 1;
                    tx.send_unit(now, id, i, packets, Priority::Ref, &payload)
                        .unwrap();
                    repairs += sent(&mut tx, now).iter().filter(|d| is_repair(d)).count();
                }
            }
            repairs as i64
        };
        let (below, above) = (HEAVY - 1, HEAVY);
        let steady = [below, above].map(|loss| count([loss; 2], 1));
        let (least, most) = (steady[0].min(steady[1]), steady[0].max(steady[1]));
        for every in [1, 3, 7, u32::from(packets), 611] {
            let got = count([below, above], every);
            println!("{packets} packets, every {every}: {got}, steady {steady:?}");
            // One more or less a frame at most.
            assert!((least - 200..=most + 200).contains(&got), "{packets}, {every}");
        }
    }
}

/// Of a long frame at a loss of 15% ten packets in a row are lost, and all the
/// repairs that leave between the packets behind them: the ones behind the
/// frame bring them back. They reach over the packets that were kept without
/// repairs, and 48 more.
#[test]
fn the_repairs_kept_back_mend_a_row_lost_before_them() {
    const PACKETS: usize = 150;
    for start in PACKETS - 24 - 48..=PACKETS - 10 {
        let (mut tx, mut rx) = (session(Spread), session(Spread));
        report_loss(&mut tx, 150_000);
        for id in 0..2 {
            let now = 50_000 + 41_667 * u64::from(id);
            let out = frame(&mut tx, now - 45_000, id, PACKETS * 1_316 / PAYLOAD);
            let mut n = 0;
            for mut d in out {
                let lost = if is_repair(&d) {
                    n > start && n < PACKETS
                } else {
                    n += 1;
                    (start..start + 10).contains(&(n - 1))
                };
                if id == 0 || !lost {
                    assert!(rx.on_datagram(now, &mut d));
                }
            }
            assert_eq!(n, PACKETS);
        }
        let mut got = 0;
        while rx.recv_packet_with(91_667, |_, _| ()).is_some() {
            got += 1;
        }
        assert_eq!(got, 2 * PACKETS, "lost from {start}");
    }
}

/// At 15 and 25% loss in bursts of 1.6 fewer frames wait for the next one or for
/// a repeat, with as many packets. The limits are halfway between what a frame
/// waits on average behind the 45 ms of the way with this rule and without it.
#[test]
fn at_a_heavy_loss_a_frame_waits_half_as_long() {
    for (packets, loss, limit_us, before_us, most_extra) in [
        (16, 15.0, 8_000, 11_383, 49),
        (16, 25.0, 10_500, 16_267, 73),
        (48, 15.0, 3_200, 4_423, 47),
        (48, 25.0, 4_600, 6_775, 73),
        (150, 15.0, 4_300, 5_531, 45),
        (150, 25.0, 5_400, 7_526, 68),
    ] {
        let runs: Vec<SimOutcome> = std::thread::scope(|s| {
            let runs: Vec<_> = (0..16)
                .map(|seed| {
                    let c = SimCase {
                        mode: DeliveryMode::Immediate,
                        burst_len: 1.6,
                        secs: 20,
                        pace: wiresim::Pace::MeshVideo,
                        ..SimCase::new(90, 220, loss, f64::from(packets) * 0.2527)
                    };
                    s.spawn(move || simulate(&c, 0x1A7E + seed))
                })
                .collect();
            runs.into_iter().map(|r| r.join().unwrap()).collect()
        });
        let sum = |of: fn(&SimOutcome) -> u64| runs.iter().map(of).sum::<u64>();
        let waits_us = sum(|r| r.delay_mean_us) / 16 - 45_000;
        let extra = sum(|r| r.pkts_rexmit + r.repairs_pro + r.repairs_arq) * 100;
        let extra = extra / sum(|r| r.delivered);
        println!("{packets} packets, {loss}%: {waits_us} us, {extra} extra");
        assert!(waits_us < limit_us && limit_us < before_us, "{packets}, {loss}%: {waits_us} us");
        assert!(extra <= most_extra, "{packets}, {loss}%: {extra} extra packets");
    }
}
