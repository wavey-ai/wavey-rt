//! `SessionConfig::unordered_delivery`, in simulated time. RTT is 10 ms.
//! The sender has default options in each test unless the test says otherwise.
//! `legacy_trace.rs` shows that such a sender equals revision 51cda64.
#[path = "support/link.rs"]
mod link;

use link::{Net, MS, SEC};
use std::cell::RefCell;
use std::rc::Rc;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, PacketType};
use wavey_rt_core::{
    DeliveryMode, FecMode, PathPolicy, Priority, SeqRange, Session, SessionConfig, SessionCrypto,
};

const BUDGET: u64 = 100 * MS;
const OWD: u64 = 5 * MS;
type GivenUp = Rc<RefCell<Vec<(SeqRange, u64)>>>;

fn audio() -> SessionConfig {
    SessionConfig::mesh_audio(BUDGET)
}

fn frame_id(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[16..20].try_into().unwrap())
}

/// A default sender and an unordered receiver. The second value collects each
/// report of lost packets with its time.
fn net(cfg: SessionConfig) -> (Net, GivenUp) {
    let mut n = Net::new(cfg.clone(), cfg.with_unordered_delivery(true));
    let out = GivenUp::default();
    let sink = out.clone();
    n.after_rx = Box::new(move |s, t| {
        while let Some(r) = s.pop_given_up() {
            sink.borrow_mut().push((r, t));
        }
    });
    (n, out)
}

/// Each sequence number is delivered once or given up once. Returns the
/// number of packets given up.
fn assert_all_accounted(n: &Net, given_up: &GivenUp) -> usize {
    let mut seen = vec![0u8; n.sent.len()];
    for g in &n.got {
        assert_eq!(g.meta.seq, g.meta.frame_id);
        assert_eq!(
            g.meta.sender_ts_us,
            n.tx.local(n.sent[g.meta.seq as usize]) as u32
        );
        seen[g.meta.seq as usize] += 1;
    }
    let mut lost = 0;
    for (r, _) in given_up.borrow().iter() {
        for i in 0..r.count() {
            seen[r.first.wrapping_add(i) as usize] += 1;
            lost += 1;
        }
    }
    let wrong: Vec<_> = (0..seen.len()).filter(|&i| seen[i] != 1).collect();
    assert!(wrong.is_empty(), "not exactly one outcome: {wrong:?}");
    assert_eq!(n.rx.s.stats().pkts_dropped, lost as u64);
    lost
}

#[test]
fn packets_after_a_gap_arrive_at_once() {
    let (mut n, lost) = net(audio());
    n.drop = Box::new(|p| p.is_original() && frame_id(p.bytes) % 50 == 25);
    n.run(10 * SEC);
    n.silence(300 * MS);
    let mut repaired = 0;
    for g in &n.got {
        let delay = g.at - n.sent[g.meta.seq as usize];
        if g.meta.seq % 50 == 25 {
            repaired += 1;
            assert!(g.meta.retransmitted || g.meta.recovered_by_fec);
            assert!(delay <= 40 * MS, "repair after {delay} us");
        } else {
            assert_eq!(delay, OWD, "sequence {} waited", g.meta.seq);
        }
    }
    assert_eq!(repaired, 50);
    assert_eq!(assert_all_accounted(&n, &lost), 0);
}

#[test]
fn each_missing_packet_has_its_own_deadline() {
    // 60 originals in a row are lost: 240 ms of audio, with a 100 ms budget.
    let (mut n, lost) = net(audio());
    n.drop = Box::new(|p| p.is_original() && (1_000..1_060).contains(&frame_id(p.bytes)));
    n.run(8 * SEC);
    n.silence(300 * MS);
    let gone = assert_all_accounted(&n, &lost);
    // The gap ends at the arrival of 1,060. A request then needs 5 ms and a
    // repair 5 ms, so packets less than 90 ms older than 1,060 can come back.
    assert_eq!(gone, 38, "{:?}", lost.borrow());
    for g in &n.got {
        let delay = g.at - n.sent[g.meta.seq as usize];
        if (1_000..1_060).contains(&g.meta.seq) {
            assert!(delay <= OWD + BUDGET, "late repair: {delay} us");
        } else {
            assert_eq!(delay, OWD, "sequence {} waited", g.meta.seq);
        }
    }
    // The receiver gives up the old part of the gap when it finds the gap.
    for &(r, at) in lost.borrow().iter() {
        let due = n.sent[r.last as usize] + OWD + BUDGET;
        let found = n.sent[1_060] + OWD;
        assert!(
            (due..=due.max(found) + MS).contains(&at),
            "{r:?} at {at}, due {due}, found {found}"
        );
    }
}

#[test]
fn a_request_that_fails_ends_at_the_deadline_of_the_packet() {
    // Every copy of five neighbors is lost, so only the deadline closes the gap.
    let (mut n, lost) = net(audio());
    n.drop = Box::new(|p| {
        p.head.pkt_type == PacketType::CodedRepair
            || p.head.pkt_type == PacketType::SourceData && (500..505).contains(&frame_id(p.bytes))
    });
    n.run(3 * SEC);
    n.silence(300 * MS);
    assert_eq!(assert_all_accounted(&n, &lost), 5);
    for &(r, at) in lost.borrow().iter() {
        assert_eq!(r.count(), 1, "one deadline for {r:?}");
        let due = n.sent[r.first as usize] + OWD + BUDGET;
        assert!((due..=due + MS).contains(&at), "{r:?} at {at}, due {due}");
    }
    assert!(n
        .got
        .iter()
        .all(|g| g.at - n.sent[g.meta.seq as usize] == OWD));
}

#[test]
fn silence_after_the_gap_does_not_shorten_the_deadline() {
    // The first packet after 2 s of silence is lost and the second arrives.
    let (mut n, lost) = net(audio());
    n.run(SEC);
    n.silence(2 * SEC);
    let first = n.sent.len() as u32;
    n.drop = Box::new(move |p| p.is_original() && (first..first + 3).contains(&frame_id(p.bytes)));
    n.run(SEC);
    n.silence(300 * MS);
    assert_eq!(assert_all_accounted(&n, &lost), 0);
}

#[test]
fn proactive_fec_repairs_without_feedback() {
    let cfg = SessionConfig {
        fec_mode: FecMode::FixedPpm(250_000),
        ..audio()
    };
    let (mut n, lost) = net(cfg);
    // No packet returns to the sender.
    n.drop = Box::new(|p| {
        !p.to_rx || p.head.pkt_type == PacketType::SourceData && frame_id(p.bytes) % 20 == 7
    });
    n.run(10 * SEC);
    n.silence(300 * MS);
    let fec = n.got.iter().filter(|g| g.meta.recovered_by_fec).count();
    assert_eq!(fec, 125);
    assert_eq!(assert_all_accounted(&n, &lost), 0);
    assert_eq!(n.rx.s.stats().pkts_rexmit_recovered, 0);
}

#[test]
fn coded_arq_repairs_a_burst() {
    // Bursts of three, and every direct retransmission is lost.
    let (mut n, lost) = net(audio());
    n.drop = Box::new(|p| {
        p.to_rx
            && match p.head.pkt_type {
                PacketType::SourceData => {
                    !p.is_original() || (30..33).contains(&(frame_id(p.bytes) % 100))
                }
                PacketType::CodedRepair => p.head.flags & 1 == 0,
                _ => false,
            }
    });
    n.run(10 * SEC);
    n.silence(300 * MS);
    let gone = assert_all_accounted(&n, &lost);
    assert!(n.tx.s.stats().repairs_coded_arq_sent > 0);
    let fec = n.got.iter().filter(|g| g.meta.recovered_by_fec).count();
    assert!(fec >= 60, "{fec} of 75 repaired, {gone} given up");
}

#[test]
fn heavy_loss_gives_each_packet_one_outcome() {
    // 20% loss in both directions, 8 ms of jitter, and 150 ms blackouts.
    for seed in 1..=6u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut rng = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let (mut n, lost) = net(SessionConfig::mesh_audio(60 * MS));
        let mut jitter = rng;
        n.drop = Box::new(move |p| {
            // The first packet and the last second arrive, so that both ends
            // of the sequence space are known.
            p.at < 14 * SEC
                && frame_id_or(p.bytes) != 0
                && (rng() % 100 < 20 || p.at % (2 * SEC) < 150 * MS)
        });
        n.delay = Box::new(move |_| jitter() % (8 * MS));
        n.run(15 * SEC);
        n.silence(300 * MS);
        let gone = assert_all_accounted(&n, &lost);
        let s = n.rx.s.stats();
        assert!(
            s.pkts_fec_recovered > 50 && s.pkts_rexmit_recovered > 50,
            "{s:?}"
        );
        assert!(
            gone < 350,
            "seed {seed}: {gone} of {} given up",
            n.sent.len()
        );
    }
}

fn frame_id_or(bytes: &[u8]) -> u32 {
    if bytes.len() >= 24 {
        frame_id(bytes)
    } else {
        1
    }
}

#[test]
fn copies_are_suppressed_in_any_order() {
    let keys = |a, b| Some(SessionCrypto::from_keys([a; 32], [b; 32]));
    let mut cfg = SessionConfig {
        path_policy: PathPolicy::FullDuplicate,
        crypto: keys(1, 2),
        ..audio()
    };
    let (mut n, lost) = net(cfg.clone());
    cfg.crypto = keys(2, 1);
    n.rx.s.set_crypto(cfg.crypto.unwrap());
    for id in 0..2 {
        let peer = format!("127.0.0.1:900{id}").parse().unwrap();
        n.tx.s.paths_mut().add_or_update(id, peer, 60 * SEC);
    }
    let old = Rc::new(RefCell::new(Vec::new()));
    let keep = old.clone();
    let mut i = 0u64;
    n.drop = Box::new(move |p| {
        if p.is_original() {
            keep.borrow_mut().push(p.bytes.to_vec());
        }
        false
    });
    // The second path is 9 ms slower, and packets change places on both.
    n.delay = Box::new(move |p| {
        i += 1;
        u64::from(p.head.path_id) * 9 * MS + (i * 7_919) % (6 * MS)
    });
    n.run(2 * SEC);
    n.silence(200 * MS);
    let t = n.rx.local(n.now);
    let before = n.rx.s.stats();
    for d in old.borrow_mut().iter_mut() {
        n.rx.s.on_datagram(t, d);
    }
    assert_eq!(n.rx.s.recv_packet_with(t, |m, _| m.seq), None);
    let after = n.rx.s.stats();
    assert!(before.pkts_dup + before.pkts_belated >= 450);
    assert_eq!(
        after.pkts_dup + after.pkts_belated - before.pkts_dup - before.pkts_belated,
        1_000
    );
    assert_eq!(assert_all_accounted(&n, &lost), 0);
}

fn packet(tx: &mut Session, t: u64, seq: u32) -> Vec<u8> {
    tx.send_unit(t, seq, 0, 1, Priority::Audio, &[seq as u8; 80])
        .unwrap();
    let mut buf = [0; MAX_DATAGRAM_LEN];
    let (_, n) = tx.poll_transmit(t, &mut buf).unwrap();
    buf[8..12].copy_from_slice(&seq.to_be_bytes());
    buf[..n].to_vec()
}

#[test]
fn ranges_cross_the_sequence_wrap() {
    let cfg = SessionConfig {
        ring_slots: 64,
        max_bw_bps: 0,
        ..SessionConfig::mesh_audio(30 * MS)
    };
    let mut tx = Session::new(cfg.clone());
    let mut rx = Session::new(cfg.with_unordered_delivery(true));
    assert!(rx.start_receiver_at(u32::MAX - 3));
    // The first two packets are lost before anything arrives. Then a gap of
    // four crosses the wrap.
    for (t, seq) in [(1_000, u32::MAX - 1), (21_000, 3), (25_000, 4)] {
        let mut p = packet(&mut tx, t, seq);
        assert!(rx.on_datagram(t + 500, &mut p));
        assert_eq!(rx.recv_packet_with(t + 500, |m, _| m.seq), Some(seq));
    }
    rx.on_timer(60_000);
    assert_eq!(
        (rx.pop_given_up(), rx.pop_given_up(), rx.pop_given_up()),
        (
            Some(SeqRange {
                first: u32::MAX - 3,
                last: u32::MAX - 2
            }),
            Some(SeqRange {
                first: u32::MAX,
                last: 2
            }),
            None
        )
    );
    // A copy that comes after the report stays unreported and undelivered.
    let mut late = packet(&mut tx, 21_000, 1);
    rx.on_datagram(61_000, &mut late);
    assert_eq!(rx.recv_packet_with(61_000, |m, _| m.seq), None);
    assert_eq!(rx.stats().pkts_belated, 1);
    assert_eq!(rx.stats().pkts_dropped, 6);
}

#[test]
fn a_late_copy_after_the_report_helps_fec() {
    // 10 is given up. A repair then covers 10 and 12. It recovers 12 only if
    // the late copy of 10 arrived. The application reads each packet at once,
    // or reads nothing before the end.
    for (late, reads) in [(false, true), (true, true), (false, false), (true, false)] {
        let cfg = SessionConfig {
            max_bw_bps: 0,
            fec_mode: FecMode::FixedPpm(400_000),
            ..SessionConfig::mesh_audio(200 * MS)
        };
        let mut tx = Session::new(cfg.clone());
        let mut rx = Session::new(SessionConfig {
            latency_us: 30 * MS,
            ..cfg.with_unordered_delivery(true)
        });
        let mut buf = [0; MAX_DATAGRAM_LEN];
        let mut held = Vec::new();
        let mut got = Vec::new();
        for i in 0..15u32 {
            // The deadline of 10 passes in the pause before 12.
            let t = u64::from(i) * MS + if i < 12 { 0 } else { 35 * MS };
            tx.send_unit(t, i, 0, 1, Priority::Audio, &[i as u8; 80])
                .unwrap();
            if i == 12 {
                rx.on_timer(t);
                assert_eq!(
                    rx.pop_given_up(),
                    Some(SeqRange {
                        first: 10,
                        last: 10
                    })
                );
                if late {
                    rx.on_datagram(t, &mut held);
                    assert_eq!(rx.stats().pkts_belated, 1);
                }
            }
            while let Some((_, n)) = tx.poll_transmit(t, &mut buf) {
                match CommonHeader::decode(&buf[..n]).unwrap().pkt_type {
                    PacketType::SourceData if i == 10 => held = buf[..n].to_vec(),
                    PacketType::SourceData if i == 12 => {}
                    // The repair that follows 14 covers 0..=14.
                    PacketType::CodedRepair if i < 14 => {}
                    _ => {
                        rx.on_datagram(t, &mut buf[..n]);
                    }
                }
            }
            if reads || i == 14 {
                while let Some(m) = rx.recv_packet_with(t, |m, p| {
                    assert_eq!(p, [m.seq as u8; 80]);
                    (m.seq, m.recovered_by_fec)
                }) {
                    got.push(m);
                }
            }
        }
        assert!(got.iter().all(|g| g.0 != 10), "10 has one outcome");
        assert_eq!(got.contains(&(12, true)), late, "{got:?}");
        assert_eq!(got.len(), 13 + usize::from(late));
    }
}

#[test]
fn a_late_repair_after_a_stall_keeps_the_window() {
    // The window has 64 slots. The application reads each packet, then stalls
    // for longer than the budget. A copy of 40 is the first datagram after it.
    let cfg = SessionConfig {
        ring_slots: 64,
        max_bw_bps: 0,
        ..audio()
    };
    let mut tx = Session::new(cfg.clone());
    let mut rx = Session::new(cfg.with_unordered_delivery(true));
    let mut held = Vec::new();
    let mut outcomes = vec![0; 52];
    for seq in 0..52u32 {
        let t = SEC + u64::from(seq) * MS;
        let mut p = packet(&mut tx, t, seq);
        if seq == 40 {
            held = p;
        } else if seq == 51 {
            rx.on_datagram(t + 200 * MS, &mut held);
            rx.on_datagram(t + 200 * MS, &mut p);
        } else if seq != 1 {
            rx.on_datagram(t, &mut p);
        }
        while let Some(s) = rx.recv_packet_with(t, |m, _| m.seq) {
            outcomes[s as usize] += 1;
        }
    }
    rx.on_timer(2 * SEC);
    while let Some(r) = rx.pop_given_up() {
        assert_eq!((r.first, r.last), (1, 1));
        outcomes[1] += 1;
    }
    assert_eq!(outcomes, vec![1; 52]);
    assert_eq!(rx.stats().pkts_dropped, 1);
}

#[test]
fn an_unread_report_stays_bounded() {
    let mut n = Net::new(audio(), audio().with_unordered_delivery(true));
    // Two of three packets are lost for good.
    n.drop = Box::new(|p| {
        p.head.pkt_type == PacketType::CodedRepair
            || p.head.pkt_type == PacketType::SourceData && !frame_id(p.bytes).is_multiple_of(3)
    });
    n.period = MS;
    n.run(10 * SEC);
    n.silence(300 * MS);
    let mut ranges = 0;
    let mut last = None;
    while let Some(r) = n.rx.s.pop_given_up() {
        ranges += 1;
        last = Some(r);
    }
    assert!((100..=1_024).contains(&ranges), "{ranges} ranges");
    // The newest ranges remain. The count in the statistics is complete.
    assert_eq!(last.unwrap().last, 9_998);
    assert_eq!(n.rx.s.stats().pkts_dropped, 6_666);
}

#[test]
fn receiver_sleep_reports_the_missed_packets() {
    for s in [1u64, 7, 60, 600] {
        let (mut n, lost) = net(audio());
        n.run(3 * SEC);
        n.sleep(false, true);
        n.run(s * SEC);
        n.wake();
        let (at, from) = (n.now, n.sent.len() as u32);
        n.run(5 * SEC);
        n.silence(300 * MS);
        assert_all_accounted(&n, &lost);
        // Two packets left before the wake and arrived after it.
        assert!(n.got.iter().filter(|g| g.meta.seq >= from).count() == 1_250);
        assert!(n.longest_gap(at, at + 5 * SEC) <= 10 * MS);
        for g in n.got.iter().filter(|g| g.meta.seq >= from) {
            assert_eq!(g.at - n.sent[g.meta.seq as usize], OWD);
        }
    }
}

#[test]
fn sender_sleep_and_loss_after_it() {
    let (mut n, lost) = net(audio());
    n.run(3 * SEC);
    n.sleep(true, false);
    n.run(30 * SEC);
    n.wake();
    let first = n.sent.len() as u32;
    n.drop = Box::new(move |p| p.is_original() && (frame_id(p.bytes) - first) % 10 == 2);
    n.run(5 * SEC);
    n.silence(300 * MS);
    assert_eq!(n.missing(0), Vec::<u32>::new());
    assert!(lost.borrow().is_empty());
}

#[test]
fn a_timed_peer_needs_no_change() {
    // Both ends agree on timed delivery. The receiver alone selects unordered.
    let cfg = SessionConfig {
        delivery_mode: DeliveryMode::Tsbpd,
        ..audio()
    };
    assert_eq!(
        cfg.clone().with_unordered_delivery(true).delivery_mode,
        cfg.delivery_mode
    );
    let (mut n, lost) = net(cfg);
    n.drop = Box::new(|p| p.is_original() && frame_id(p.bytes) % 50 == 25);
    n.run(5 * SEC);
    n.silence(300 * MS);
    assert_eq!(assert_all_accounted(&n, &lost), 0);
    for g in n.got.iter().filter(|g| g.meta.seq % 50 != 25) {
        assert_eq!(g.at - n.sent[g.meta.seq as usize], OWD);
    }
}

#[test]
fn fragments_keep_their_frame() {
    // Seven fragments for each frame. Whole frames and single fragments are lost.
    let cfg = SessionConfig {
        max_payload: 200,
        ..audio()
    };
    let (mut n, lost) = net(cfg);
    n.payload = 1_400;
    n.period = 20 * MS;
    n.drop = Box::new(|p| {
        let id = frame_id_or(p.bytes);
        let frag = if p.bytes.len() >= 24 { p.bytes[21] } else { 0 };
        p.is_original() && (id % 20 == 5 || id % 20 == 6 || id % 7 == 3 && frag >= 4)
    });
    n.run(6 * SEC);
    n.silence(300 * MS);
    let mut frames = vec![0u8; n.sent.len()];
    for g in &n.got {
        frames[g.meta.frame_id as usize] |= 1 << g.meta.frag_idx;
        assert!(g.at - n.sent[g.meta.frame_id as usize] <= OWD + BUDGET);
    }
    assert!(frames.iter().all(|&f| f == 0x7F), "{frames:?}");
    assert!(lost.borrow().is_empty());
}

#[test]
fn a_slow_application_loses_nothing() {
    let mut tx = Session::new(audio());
    let mut rx = Session::new(audio().with_unordered_delivery(true));
    let mut buf = [0; MAX_DATAGRAM_LEN];
    for i in 0..500u32 {
        let t = u64::from(i) * 4 * MS;
        tx.send_unit(t, i, 0, 1, Priority::Audio, &[i as u8; 80])
            .unwrap();
        while let Some((_, n)) = tx.poll_transmit(t, &mut buf) {
            if i % 100 != 50 {
                rx.on_datagram(t + OWD, &mut buf[..n]);
            }
        }
        rx.on_timer(t + OWD);
        assert!(rx.has_buffered_media());
        assert_eq!(rx.next_timeout_us(t + OWD), Some(t + OWD));
    }
    let mut got = Vec::new();
    while let Some(seq) = rx.recv_packet_with(3 * SEC, |m, p| {
        assert_eq!(p, [m.seq as u8; 80]);
        m.seq
    }) {
        got.push(seq);
    }
    assert_eq!(got, (0..500).filter(|i| i % 100 != 50).collect::<Vec<_>>());
    assert!(!rx.has_buffered_media());
}

#[test]
fn an_outage_of_any_length_keeps_the_newest_packets() {
    // 2,000 packets each second, and a ring of 4,096 slots. Everything is lost
    // for a time that is shorter or longer than half of the ring.
    let cfg = SessionConfig {
        ring_slots: 4_096,
        max_bw_bps: 0,
        ..audio()
    };
    for outage in [500, 1_000, 1_030, 1_100, 2_000, 3_000, 20_000] {
        let (mut n, lost) = net(cfg.clone());
        n.period = 500;
        n.run(3 * SEC);
        let (at, first) = (n.now, n.sent.len());
        n.drop = Box::new(move |p| p.at < at + outage * MS);
        n.run(outage * MS);
        let last = n.sent.len();
        n.run(2 * SEC);
        n.silence(300 * MS);
        let gone = assert_all_accounted(&n, &lost);
        // The packets of the last 90 ms can come back in time.
        let back = last - first - gone;
        assert!((170..=182).contains(&back), "{outage} ms: {back} came back");
    }
}

#[test]
fn audio_after_sparse_messages_keeps_its_repair_time() {
    // One message each `gap`, and then audio. The first audio packets are lost.
    // Their send times are between two received packets that are far apart.
    for latency in [37_500, 100 * MS] {
        for gap in [4 * MS, 50 * MS, 250 * MS, SEC] {
            for count in 1..=3 {
                let cfg = SessionConfig {
                    max_bw_bps: 0,
                    ..SessionConfig::mesh_audio(latency)
                };
                let (mut n, lost) = net(cfg);
                n.period = gap;
                n.run(20 * gap);
                let first = n.sent.len() as u32;
                n.period = 4 * MS;
                n.drop = Box::new(move |p| {
                    p.is_original() && (first..first + count).contains(&frame_id(p.bytes))
                });
                n.run(SEC);
                n.silence(300 * MS);
                assert_eq!(
                    assert_all_accounted(&n, &lost),
                    0,
                    "latency {latency}, messages each {gap}, {count} lost"
                );
            }
        }
    }
}

/// Each of `streams` sends one packet each 4 ms, `apart` after the one before.
/// An outage of 100 ms starts after 2 s. Returns the earliest and the latest
/// report, relative to the deadline of the packet.
fn report_times(latency: u64, streams: u64, apart: u64) -> (i64, i64) {
    let cfg = SessionConfig {
        latency_us: latency,
        ..audio()
    };
    let mut tx = Session::new(cfg.clone());
    let mut rx = Session::new(cfg.with_unordered_delivery(true));
    let mut sent = Vec::new();
    let mut buf = [0; 2_048];
    let (mut first, mut last) = (i64::MAX, i64::MIN);
    let sends: Vec<u64> = (0..streams).map(|i| i * apart).collect();
    let mut passes: Vec<u64> = (0..4 * MS).step_by(100).chain(sends.clone()).collect();
    passes.sort_unstable();
    passes.dedup();
    for (period, pass) in (0..750).flat_map(|p| passes.iter().map(move |t| (p, *t))) {
        let now = SEC + period * 4 * MS + pass;
        for _ in sends.iter().filter(|&&t| t == pass) {
            let id = sent.len() as u32;
            tx.send_unit(now, id, 0, 1, Priority::Audio, &[1; 50])
                .unwrap();
            sent.push(now);
        }
        // The path takes no time and has no return direction.
        while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
            if !(500..525).contains(&period) {
                rx.on_datagram(now, &mut buf[..n]);
            }
        }
        rx.on_timer(now);
        while rx.poll_transmit(now, &mut buf).is_some() {}
        while rx.recv_packet_with(now, |_, _| ()).is_some() {}
        while let Some(r) = rx.pop_given_up() {
            for i in 0..r.count() {
                let end = sent[(r.first + i) as usize] + latency;
                let late = now as i64 - end as i64;
                (first, last) = (first.min(late), last.max(late));
            }
        }
    }
    (first, last)
}

#[test]
fn several_streams_have_the_deadlines_of_their_packets() {
    for latency in [25 * MS, 37_500, 75 * MS] {
        for streams in [1, 2, 4, 16] {
            for apart in [0, 5, 60, 250] {
                let (first, last) = report_times(latency, streams, apart);
                // The next packet arrives 100 ms after the first missing one.
                let next = 100 * MS - latency;
                let case =
                    format!("{streams} streams, {apart} us, {latency} us: {first} to {last}");
                assert!(last <= (next + 4 * MS) as i64, "{case}");
                assert!(first >= -1_000, "{case}");
            }
        }
    }
}

#[test]
fn a_packet_counts_as_received_until_the_next_pass() {
    // The application stops for 1 s. A copy of 8 waits in the socket and
    // arrives in the pass that also finds the end of its deadline.
    for timer_first in [false, true] {
        let mut tx = Session::new(audio());
        let mut rx = Session::new(audio().with_unordered_delivery(true));
        let mut held = Vec::new();
        for seq in 0..10u32 {
            let t = SEC + u64::from(seq) * 4 * MS;
            let mut p = packet(&mut tx, t, seq);
            if seq == 8 {
                held = p;
            } else {
                rx.on_datagram(t, &mut p);
                assert_eq!(rx.recv_packet_with(t, |m, _| m.seq), Some(seq));
            }
        }
        let late = 2 * SEC;
        if timer_first {
            rx.on_timer(late);
        }
        rx.on_datagram(late, &mut held);
        rx.on_timer(late);
        let got = rx.recv_packet_with(late, |m, _| m.seq);
        let gone = rx.pop_given_up().map(|r| r.first);
        assert_eq!((got.is_some(), gone.is_some()), (!timer_first, timer_first));
    }
}
