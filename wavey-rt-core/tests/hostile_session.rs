//! What a peer that breaks the rules, or a stranger who records and repeats
//! datagrams, can do to one session: nothing that outlives the datagram, and
//! nothing out of proportion to what was sent.
//!
//! Costs are counted in instructions, not time. Where the machine has no
//! counter those assertions are skipped with a note.

#[path = "support/hostile.rs"]
mod hostile;

use hostile::{self as w, alloc_calls, live, Counter, Fb};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use wavey_rt_core::fec::{encode_repair, MAX_SYMBOL_LEN};
use wavey_rt_core::wire::{CommonHeader, PacketType, COMMON_HDR_LEN};
use wavey_rt_core::{
    Arrival, DeliveredPacket, DeliveryMode, FecMode, Priority, RepairTiming, Session,
    SessionConfig, SessionCrypto, SessionLimits, SourceMeta,
};

#[global_allocator]
static ALLOC: hostile::Counting = hostile::Counting;

fn peer_addr() -> SocketAddr {
    "192.0.2.1:9000".parse().unwrap()
}

fn keys(own: u8, peer: u8) -> SessionCrypto {
    SessionCrypto::from_keys([own; 32], [peer; 32])
}

/// An encrypted session with id 1, and what its peer seals with.
fn session(cfg: SessionConfig) -> (Session, SessionCrypto) {
    let mut s = Session::new(SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        crypto: Some(keys(1, 2)),
        ..cfg
    });
    s.paths_mut().add_or_update(0, peer_addr(), 1);
    (s, keys(2, 1))
}

fn source(seq: u32, ts: u32, payload: &[u8], k: &SessionCrypto) -> Vec<u8> {
    let h = w::header(PacketType::SourceData, 0, 1, seq, ts);
    w::source(h, (seq, 0, 1), payload, Some(k))
}

/// Everything the session wants to send at `t`.
fn sent(s: &mut Session, t: u64) -> Vec<Vec<u8>> {
    let mut out = [0u8; 2048];
    let mut all = Vec::new();
    while let Some((_, n)) = s.poll_transmit(t, &mut out) {
        all.push(out[..n].to_vec());
    }
    all
}

/// Mean instructions of 1,000 source packets that arrive in order.
fn honest_source(c: &mut Counter, s: &mut Session, k: &SessionCrypto) -> u64 {
    let total: u64 = (0..1_000)
        .map(|q| {
            let mut d = source(q, 1_000, &[3; 1_316], k);
            c.of(|| {
                s.on_datagram(2_000, &mut d);
            })
        })
        .sum();
    total / 1_000
}

// ----- Replays -----

/// Repeated datagrams are not observations of the playout clock: fifteen
/// copies of one datagram, 39 ms late, must not delay the stream, whether
/// they come as they were or with the retransmit flag, which no tag
/// protects, turned over.
#[test]
fn replayed_copies_do_not_move_the_playout_clock() {
    let run = |copies: usize, flag: u8| {
        let (mut rx, k) = session(SessionConfig::default());
        let mut late = HashMap::new();
        // 25 frames a second, 10 ms on the way, 120 ms of latency.
        for f in 0..300u32 {
            let ts = 1_000_000 + f * 40_000;
            let mut d = source(f, ts, &[3; 100], &k);
            d[0] ^= flag;
            let at = u64::from(ts) + 10_000;
            rx.on_datagram(at, &mut d.clone());
            if f == 0 {
                d[0] &= !1;
                for _ in 0..copies {
                    rx.on_datagram(at + 39_000, &mut d.clone());
                }
            }
            for t in (at..at + 40_000).step_by(500) {
                let took = |m: DeliveredPacket, _: &[u8]| (m.seq, t - u64::from(m.sender_ts_us));
                while let Some((seq, us)) = rx.recv_packet_with(t, took) {
                    late.insert(seq, us);
                }
            }
        }
        [5, 25, 250].map(|f| late[&f])
    };
    let clean = run(0, 0);
    assert_eq!(clean, run(15, 0));
    // The first came as a retransmission; its copies say they are originals.
    assert_eq!(run(0, 1), run(15, 1));
}

/// The retransmit flag is not authenticated: a retransmission that is sent
/// again as an original is still a repetition.
#[test]
fn a_replayed_retransmission_is_no_original() {
    let (mut rx, k) = session(SessionConfig::default());
    for seq in [0, 1, 3] {
        assert!(rx.on_datagram(1_000, &mut source(seq, 1_000, &[1; 100], &k)));
        assert_eq!(rx.last_arrival(), Arrival::Newest);
    }
    let original = source(2, 1_000, &[1; 100], &k);
    let mut resent = original.clone();
    resent[0] |= 1;
    rx.on_datagram(30_000, &mut resent);
    assert_eq!(rx.last_arrival(), Arrival::Late);
    rx.on_datagram(31_000, &mut original.clone());
    assert_eq!(rx.last_arrival(), Arrival::Unproven);
}

/// What the last Feedback `rx` sends within 100 ms echoes: the sequence
/// number of a source packet, and when that came.
fn echo(rx: &mut Session, from: u64, k: Option<&SessionCrypto>) -> (u32, u32) {
    let mut last = None;
    for t in (from..from + 100_000).step_by(1_000) {
        rx.on_timer(t);
        for mut d in sent(rx, t) {
            let h = CommonHeader::decode(&d).unwrap();
            if h.pkt_type != PacketType::Feedback {
                continue;
            }
            let end = COMMON_HDR_LEN + h.payload_len as usize;
            if let Some(k) = k {
                let (head, body) = d.split_at_mut(COMMON_HDR_LEN);
                let (body, tag) = body.split_at_mut(end - COMMON_HDR_LEN);
                let kind = PacketType::Feedback as u8;
                let tag = tag[..16].try_into().unwrap();
                assert!(k.decrypt_in_place(h.conn_id, h.seq, kind, head, body, &tag));
            }
            let u32_at = |i: usize| u32::from_be_bytes(d[i..i + 4].try_into().unwrap());
            let at = COMMON_HDR_LEN + 4;
            last = Some((u32_at(at), u32_at(at + 4)));
        }
    }
    last.expect("a Feedback")
}

/// A packet that was overtaken on the way is echoed like any other: the
/// sender measures the round trip by it. A repeated one is not.
#[test]
fn an_overtaken_packet_is_echoed_and_a_repeated_one_is_not() {
    let run = |encrypted: bool, order: &[u32]| {
        let (mut rx, k) = session(SessionConfig::default());
        if !encrypted {
            rx = Session::new(SessionConfig {
                local_conn_id: 1,
                peer_conn_id: 2,
                ..SessionConfig::default()
            });
            rx.paths_mut().add_or_update(0, peer_addr(), 1);
        }
        for (i, &seq) in order.iter().enumerate() {
            let h = w::header(PacketType::SourceData, 0, 1, seq, 1_000);
            let mut d = w::source(h, (seq, 0, 1), &[1; 100], encrypted.then_some(&k));
            rx.on_datagram(10_000 + i as u64, &mut d);
        }
        echo(&mut rx, 10_000 + order.len() as u64, encrypted.then_some(&k))
    };
    for order in [&[0, 1, 2, 3][..], &[0, 1, 3, 2], &[0, 3, 1]] {
        assert_eq!(run(true, order), run(false, order), "{order:?}");
        assert_eq!(run(true, order).0, *order.last().unwrap(), "{order:?}");
    }
    assert_eq!(run(true, &[0, 1, 2, 3, 1]).0, 3);
}

/// A backup path that carried media once is idle for billions of packets
/// and then needed: Feedback has to go out over it.
#[test]
fn a_backup_path_is_followed_after_any_time() {
    for idle in [100_000u32, (1 << 31) + 1_000, 3 << 30] {
        let (mut rx, k) = session(SessionConfig::default());
        rx.paths_mut()
            .add_or_update(1, "192.0.2.2:9000".parse().unwrap(), 1);
        let mut out = [0u8; 2048];
        let mut t = 1_000u64;
        let mut over = [0u32; 2];
        let mut step = |path: u8, seq: u32, over: &mut [u32; 2]| {
            t += 1_000;
            let mut h = w::header(PacketType::SourceData, 0, 1, seq, t as u32);
            h.path_id = path;
            let mut d = w::source(h, (seq, 0, 1), &[1; 100], Some(&k));
            assert!(rx.on_datagram(t, &mut d));
            // The quiet spell a restart of the receive window asks for.
            for _ in 0..if seq % 100 == 99 { 400 } else { 1 } {
                rx.on_timer(t);
                while let Some((p, _)) = rx.poll_transmit(t, &mut out) {
                    over[p as usize] += 1;
                }
                while rx.recv_packet_with(t, |_, _| ()).is_some() {}
                t += 1_000;
            }
        };
        for seq in 0..100 {
            step((seq % 2) as u8, seq, &mut over);
        }
        // (In steps no longer than an outage may be.)
        for eighth in 1..=8 {
            let from = idle / 8 * eighth;
            (0..100).for_each(|seq| step(0, from + seq, &mut over));
        }
        over = [0; 2];
        (100..600).for_each(|seq| step(1, idle + seq, &mut over));
        println!("idle for {idle} packets: Feedbacks over each path {over:?}");
        assert!(over[0] == 0 && over[1] >= 20, "{idle}: {over:?}");
    }
}

/// A Feedback that was already taken asks for nothing and says nothing: no
/// second retransmission, no loss figure of long ago, no round trip.
#[test]
fn a_replayed_feedback_changes_nothing() {
    let run = |replay: bool| {
        let (mut tx, k) = session(SessionConfig {
            fec_mode: FecMode::Off,
            latency_us: 2_000_000,
            ..SessionConfig::default()
        });
        for f in 0..10u32 {
            let t = 1_000 + u64::from(f) * 1_000;
            tx.send_frame(t, f, Priority::Ref, &[1; 1_000]).unwrap();
            assert_eq!(sent(&mut tx, t).len(), 1);
        }
        let fb = |seq: u32, f: &Fb| {
            let h = w::header(PacketType::Feedback, 0, 1, seq, 0);
            w::feedback(h, f, Some(&k))
        };
        let first = fb(
            1,
            &Fb {
                ack: 3,
                echo_seq: 9,
                loss_ppm: 300_000,
                naks: vec![(3, 3)],
                ..Fb::default()
            },
        );
        assert!(tx.on_datagram(30_000, &mut first.clone()));
        let mut out = vec![sent(&mut tx, 31_000).len()];
        let clean = fb(
            2,
            &Fb {
                ack: 3,
                echo_seq: 9,
                echo_delay: 30_000,
                ..Fb::default()
            },
        );
        assert!(tx.on_datagram(60_000, &mut clean.clone()));
        for n in 1..=20u64 {
            let t = 60_000 + n * 60_000;
            if replay {
                assert!(!tx.on_datagram(t, &mut first.clone()), "replay {n}");
            }
            out.push(sent(&mut tx, t + 1_000).len());
        }
        let (s, loss) = (tx.stats(), tx.paths_mut().paths()[0].loss_ppm);
        (
            out,
            s.pkts_rexmit,
            s.srtt_us,
            s.rttvar_us,
            loss,
            s.feedback_recv,
        )
    };
    let clean = run(false);
    assert_eq!((clean.4, clean.5), (0, 2));
    assert_eq!(run(true), clean);
}

/// A peer whose numbers have come round to the other half of their range, and
/// a datagram recorded at the start. It is as far behind as ever: it says
/// nothing about where the peer is, and what the peer sends next arrives.
#[test]
fn a_datagram_recorded_billions_of_packets_ago_is_not_new() {
    for ahead in [1u32 << 30, (1 << 31) - 5_000, (1 << 31) + 5_000, 3 << 30] {
        let (mut rx, k) = session(SessionConfig {
            delivery_mode: DeliveryMode::Immediate,
            ..SessionConfig::default()
        });
        let mut t = 1_000;
        let mut give = |rx: &mut Session, seq: u32| {
            t += 1_000;
            rx.on_datagram(t, &mut source(seq, t as u32, &[1; 100], &k));
            let arrival = rx.last_arrival();
            let mut n = 0;
            while rx.recv_packet_with(t, |_, _| ()).is_some() {
                n += 1;
            }
            (arrival, n)
        };
        let recorded = source(5, 6_000, &[1; 100], &k);
        for seq in 0..10 {
            assert_eq!(give(&mut rx, seq), (Arrival::Newest, 1));
        }
        // (In steps no longer than an outage may be, and media in between.)
        let (mut seq, mut before) = (9, 0);
        while seq < ahead {
            seq = ahead.min(seq + (1 << 28));
            for _ in 0..500 {
                seq += 1;
                before += give(&mut rx, seq).1;
            }
        }
        assert!(before > 1_000, "{before}");
        rx.on_datagram(20_000_000, &mut recorded.clone());
        let arrival = rx.last_arrival();
        let mut after = (0, 0);
        for _ in 0..500 {
            seq += 1;
            let (a, n) = give(&mut rx, seq);
            after.0 += u32::from(a == Arrival::Newest);
            after.1 += n;
        }
        println!("{ahead} packets later: {arrival:?}, then {after:?} of 500, before {before}");
        assert_eq!((arrival, after), (Arrival::Unproven, (500, 500)), "{ahead}");
    }
}

/// The same at the distances where a number turns from behind to ahead, for the guard
/// and for the window of the receiver, and for one of another path that never arrived
/// there and has none after it. In a pause of the stream the window would follow it.
#[test]
fn nothing_of_long_ago_moves_the_window() {
    const HALF: u32 = 1 << 31;
    let far = [HALF - 1, HALF, HALF + 1, 5 << 27, (5 << 27) + 1, (27 << 27) - 1];
    for (by, path) in far.iter().flat_map(|&by| [(by, 0u8), (by, 1)]) {
        let (mut rx, k) = session(SessionConfig {
            delivery_mode: DeliveryMode::Immediate,
            ..SessionConfig::default()
        });
        rx.paths_mut().add_or_update(1, "192.0.2.2:9000".parse().unwrap(), 1);
        let packet = |seq: u32, path: u8, t: u64| {
            let mut h = w::header(PacketType::SourceData, 0, 1, seq, t as u32);
            h.path_id = path;
            w::source(h, (seq, 0, 1), &[1; 100], Some(&k))
        };
        let mut give = |mut d: Vec<u8>, t: u64| {
            rx.on_datagram(t, &mut d);
            let mut n = 0;
            while rx.recv_packet_with(t, |_, _| ()).is_some() {
                n += 1;
            }
            (rx.last_arrival(), n)
        };
        let (mut t, mut seq) = (1_000, 0);
        for n in 0..10 {
            give(packet(n, (n % 2) as u8, t), t);
        }
        // On path 1 it is the one after the newest. On path 0 it did arrive.
        let recorded = packet(11, path, t);
        give(packet(11, 0, t), t);
        let last = 11 + by;
        while seq < last {
            seq = last.min(seq + (1 << 28));
            t += 1_000_000;
            for n in (0..100).rev() {
                give(packet(seq - n, 0, t), t);
            }
        }
        let old = give(recorded, t + 1_000_000);
        let after = (1..=500).filter(|n| {
            let t = t + 1_000_000 + u64::from(*n) * 1_000;
            give(packet(seq + n, 0, t), t) == (Arrival::Newest, 1)
        });
        assert_eq!((old.1, after.count()), (0, 500), "{by} packets ago, path {path}");
        if by > 5 << 27 {
            assert_eq!(old.0, Arrival::Unproven, "{by} packets ago, path {path}");
        }
    }
}

// ----- Feedback -----

/// A loss rate is a million at most. A greater one is taken for that, in every
/// way of sending repairs.
#[test]
fn an_impossible_loss_rate_is_no_more_than_all() {
    let run = |loss_ppm: u32, repair_timing, delivery_mode| {
        let (mut tx, k) = session(SessionConfig {
            repair_timing,
            delivery_mode,
            ..SessionConfig::default()
        });
        let mut out = Vec::new();
        for f in 0..200u32 {
            let t = 1_000 + u64::from(f) * 10_000;
            tx.send_frame(t, f, Priority::Ref, &[1; 20_000]).unwrap();
            tx.on_timer(t);
            out.push(sent(&mut tx, t).len());
            let h = w::header(PacketType::Feedback, 0, 1, f, 0);
            let fb = Fb {
                ack: tx.stats().pkts_sent as u32,
                loss_ppm,
                ..Fb::default()
            };
            assert!(tx.on_datagram(t + 2_000, &mut w::feedback(h, &fb, Some(&k))));
        }
        (out, tx.stats().repairs_proactive_sent)
    };
    for timing in [RepairTiming::Spread, RepairTiming::FrameEnd] {
        for mode in [DeliveryMode::Tsbpd, DeliveryMode::Immediate] {
            let all = run(1_000_000, timing, mode);
            assert!(all.1 > 100, "{timing:?}, {mode:?}: {} repairs", all.1);
            for loss in [1_000_001, 1 << 30, u32::MAX] {
                assert!(run(loss, timing, mode) == all, "{timing:?}, {mode:?}, {loss}");
            }
        }
    }
}

/// A Feedback gets a packet as often as it names it, but twice at most: an
/// honest one can carry a NAK and the copy of an earlier one, no receiver
/// asks for more. Naming the same 1,000 packets 64 times gets each of them
/// twice (and the parity that coded retransmission adds). The newest packet
/// is not among them: the tail probe sends it again by itself.
#[test]
fn a_feedback_gets_a_packet_twice_at_most() {
    for (fec_mode, max_bw_bps, named) in [
        (FecMode::Adaptive, 125_000_000, 1),
        (FecMode::Adaptive, 125_000_000, 2),
        (FecMode::Adaptive, 125_000_000, 64),
        (FecMode::Adaptive, 0, 64),
        (FecMode::Off, 0, 2),
        (FecMode::Off, 0, 3),
        (FecMode::Off, 0, 64),
    ] {
        let now = 10_000_000;
        let mut s = Session::new(SessionConfig {
            local_conn_id: 7,
            peer_conn_id: 8,
            fec_mode,
            max_bw_bps,
            ..SessionConfig::default()
        });
        s.paths_mut().add_or_update(0, peer_addr(), now);
        for f in 0..1_001u64 {
            let t = now + f * 20;
            s.send_frame(t, f as u32, Priority::Ref, &[1; 1_316])
                .unwrap();
            sent(&mut s, t);
        }
        let ask = |s: &mut Session, seq: u32, at: u64| {
            let h = w::header(PacketType::Feedback, 0, 7, seq, 0);
            let naks = vec![(0, 999); named];
            let f = Fb {
                naks,
                ..Fb::default()
            };
            s.on_datagram(at, &mut w::feedback(h, &f, None));
            let (mut n, mut times) = (0, vec![0usize; 1_001]);
            for t in (at..at + 400_000).step_by(10) {
                for d in sent(s, t) {
                    n += 1;
                    let c = CommonHeader::decode(&d).unwrap();
                    if c.pkt_type == PacketType::SourceData {
                        times[c.seq as usize] += 1;
                    }
                }
            }
            times.pop();
            (n, times)
        };
        let (n, times) = ask(&mut s, 1, now + 40_000);
        println!("{fec_mode:?}, {max_bw_bps} B/s, named {named} times: {n} datagrams");
        let other = times.iter().position(|&t| t != named.min(2));
        assert_eq!(other.map(|seq| (seq, times[seq])), None);
        assert!(n <= 2_100, "{n} datagrams for 1,000 packets");
        // Too late by now: none is sent again.
        let (_, times) = ask(&mut s, 2, now + 900_000);
        assert!(times.iter().all(|&t| t == 0));
    }
}

/// A gap in front of a packet that says it is from the future is asked for as long
/// as one in front of any other, and a second more. Its time to play may be half an
/// hour away.
#[test]
fn a_gap_before_a_packet_from_the_future_is_given_up() {
    let run = |ahead_us: u32, mode| {
        let (mut rx, k) = session(SessionConfig {
            delivery_mode: mode,
            ..SessionConfig::default()
        });
        rx.seed_rtt_us(10_000);
        let mut t = 1_000_000;
        for seq in 0..100 {
            t += 1_000;
            rx.on_datagram(t, &mut source(seq, t as u32, &[1; 100], &k));
            while rx.recv_packet_with(t, |_, _| ()).is_some() {}
        }
        for n in 0..256 {
            let ts = (t as u32).wrapping_add(ahead_us);
            rx.on_datagram(t, &mut source(101 + 2 * n, ts, &[], &k));
        }
        let (start, end) = (t, t + 60_000_000);
        let (mut reports, mut last) = (0, start);
        while t < end {
            rx.on_timer(t);
            while rx.recv_packet_with(t, |_, _| ()).is_some() {}
            // (Those that name nothing go on while a packet waits for its time.)
            let names = |d: &Vec<u8>| CommonHeader::decode(d).unwrap().payload_len > 28;
            let n = sent(&mut rx, t).iter().filter(|d| names(d)).count();
            if n != 0 {
                (reports, last) = (reports + n, t);
            }
            t = rx.next_timeout_us(t).unwrap_or(end).max(t + 1);
        }
        (reports, last - start)
    };
    for mode in [DeliveryMode::Tsbpd, DeliveryMode::Immediate] {
        for ahead_us in [0, 1_000_000, 60_000_000, 2_100_000_000] {
            let (reports, us) = run(ahead_us, mode);
            println!("{mode:?}, {ahead_us} us ahead: {reports} reports in {} ms", us / 1_000);
            assert!(us < 1_200_000 && reports < 1_500, "{ahead_us}: {reports} in {us} us");
        }
    }
}

/// Repairs whose packets are acknowledged before they leave come to nothing,
/// all of them in one call: the session does not ask to be served again for
/// each.
#[test]
fn repairs_that_came_to_nothing_cost_one_poll() {
    let (mut tx, k) = session(SessionConfig {
        latency_us: 50_000,
        ..SessionConfig::default()
    });
    tx.send_frame(1_000, 0, Priority::Ref, &[1; 40_000]).unwrap();
    assert!(sent(&mut tx, 1_000).len() >= 31);
    let report = |tx: &mut Session, t: u64, seq: u32, ack: u32, naks: Vec<(u32, u32)>| {
        let h = w::header(PacketType::Feedback, 0, 1, seq, 0);
        let f = Fb {
            ack,
            naks,
            ..Fb::default()
        };
        assert!(tx.on_datagram(t, &mut w::feedback(h, &f, Some(&k))));
    };
    let runs: Vec<_> = (0..6).map(|n| (n * 5, n * 5 + 3)).collect();
    report(&mut tx, 5_000, 1, 0, runs.clone());
    assert!(sent(&mut tx, 5_000).len() >= 24);
    // Asked for once more when there is little time left: answered in code.
    report(&mut tx, 48_000, 2, 0, runs);
    assert!(tx.has_unsent_media());
    report(&mut tx, 48_000, 3, 31, Vec::new());
    tx.on_timer(48_000);
    assert_eq!(sent(&mut tx, 48_000).len(), 0);
    let due = tx.next_timeout_us(48_000);
    assert!(due.is_none_or(|t| t > 48_000), "due again at {due:?}");
}

/// A packet that was answered with coded repairs alone, which may all be
/// lost as well, can be asked for again.
#[test]
fn a_packet_answered_in_code_can_be_asked_for_again() {
    // Named once, twice as with the copy of an earlier NAK, or too often.
    for named in 1..=3 {
        answered_in_code_and_asked_for_again(named);
    }
}

fn answered_in_code_and_asked_for_again(named: usize) {
    let (mut tx, k) = session(SessionConfig {
        latency_us: 100_000,
        ..SessionConfig::default()
    });
    tx.seed_rtt_us(20_000);
    for f in 0..32u32 {
        let t = 1_000 + u64::from(f) * 10;
        tx.send_frame(t, f, Priority::Ref, &[1; 1_000]).unwrap();
        sent(&mut tx, t);
    }
    let mut rounds = Vec::new();
    for round in 0..4u32 {
        let t = 25_000 + u64::from(round) * 23_000;
        let f = Fb {
            ack: 8,
            loss_ppm: 50_000,
            naks: vec![(8, 11); named],
            ..Fb::default()
        };
        let h = w::header(PacketType::Feedback, 0, 1, round + 1, 0);
        assert!(tx.on_datagram(t, &mut w::feedback(h, &f, Some(&k))));
        let (mut direct, mut coded) = (0, 0);
        for t in (t..t + 15_000).step_by(500) {
            tx.on_timer(t);
            for d in sent(&mut tx, t) {
                match CommonHeader::decode(&d).unwrap().pkt_type {
                    PacketType::SourceData => direct += 1,
                    PacketType::CodedRepair => coded += 1,
                    _ => {}
                }
            }
        }
        rounds.push((direct, coded));
    }
    println!("named {named} times, retransmissions and repairs in each round: {rounds:?}");
    let in_code = rounds.iter().position(|r| r.0 == 0 && r.1 >= 4);
    let in_code = in_code.expect("a round answered in code alone");
    assert!(in_code < 3 && rounds[in_code + 1..].iter().all(|r| r.0 + r.1 >= 4));
}

/// Feedbacks that name the whole send window over and over cost about as
/// much as ordinary packets, not a walk through the window for each range.
#[test]
fn feedbacks_cost_bounded_work() {
    let Some(mut c) = Counter::new() else { return };
    let (mut rx, k) = session(SessionConfig::default());
    let honest = honest_source(&mut c, &mut rx, &k);
    let (mut tx, k) = session(SessionConfig::default());
    for f in 0..8_000u64 {
        let t = 1_000 + f * 10;
        tx.send_frame(t, f as u32, Priority::Ref, &[1; 1_000])
            .unwrap();
        sent(&mut tx, t);
    }
    let mut worst = 0;
    let mut total = 0;
    const N: u32 = 1_000;
    for seq in 1..=N {
        let h = w::header(PacketType::Feedback, 0, 1, seq, 0);
        let naks = (0..64)
            .map(|r| (r % 4 * 2_000, r % 4 * 2_000 + 1_999))
            .collect();
        let mut d = w::feedback(
            h,
            &Fb {
                naks,
                ..Fb::default()
            },
            Some(&k),
        );
        // 4,000 of them a second: 2.2 MB/s.
        let cost = c.of(|| {
            tx.on_datagram(100_000 + u64::from(seq) * 250, &mut d);
        });
        worst = worst.max(cost);
        total += cost;
    }
    let mean = total / u64::from(N);
    println!("source {honest}, feedback mean {mean}, highest {worst} instructions");
    // The first one does have 8,000 packets to look up and queue: 380
    // instructions each with the pinned nightly, 418 with Rust 1.92.
    assert!(worst <= 8_000 * 450, "{worst}");
    assert!(mean <= 20 * honest, "{mean} against {honest} for a source");
}

// ----- Probes -----

/// What one run of `lossy_link` comes to.
#[derive(Debug, PartialEq)]
struct Outcome {
    sent: u64,
    delivered: u64,
    datagrams: u64,
    last_srtt: u32,
    highest_srtt: u32,
}

/// A 20 ms round trip with one datagram in twelve lost on the way out. With
/// `forge_from`, a stranger without keys sends the receiver a PathProbe every
/// 20 ms from that time on: 9.9 s round trip, 5 s variance.
fn lossy_link(forge_from: Option<u64>) -> Outcome {
    let base = SessionConfig {
        fec_mode: FecMode::Off,
        latency_us: 120_000,
        ..SessionConfig::default()
    };
    let (mut rx, k) = session(base.clone());
    let mut tx = Session::new(SessionConfig {
        local_conn_id: 2,
        peer_conn_id: 1,
        crypto: Some(k),
        ..base
    });
    tx.paths_mut().add_or_update(0, peer_addr(), 1_000);
    let mut wire: Vec<(u64, bool, Vec<u8>)> = Vec::new();
    let mut o = Outcome {
        sent: 0,
        delivered: 0,
        datagrams: 0,
        last_srtt: 0,
        highest_srtt: 0,
    };
    for t in (1_000..5_001_000u64).step_by(500) {
        if t < 4_001_000 {
            o.sent += tx
                .send_frame(t, t as u32, Priority::Ref, &[0; 1_200])
                .unwrap() as u64;
        }
        if forge_from.is_some_and(|from| t >= from) && t % 20_000 == 1_000 {
            let h = w::header(PacketType::PathProbe, 0, 1, 9_900_000, 5_000_000);
            rx.on_datagram(t, &mut w::bare(h));
        }
        tx.on_timer(t);
        for d in sent(&mut tx, t) {
            o.datagrams += 1;
            if o.datagrams % 12 != 0 {
                wire.push((t + 10_000, true, d));
            }
        }
        rx.on_timer(t);
        for d in sent(&mut rx, t) {
            wire.push((t + 10_000, false, d));
        }
        for (_, to_rx, mut d) in wire.extract_if(.., |e| e.0 <= t).collect::<Vec<_>>() {
            if to_rx {
                rx.on_datagram(t, &mut d);
            } else {
                tx.on_datagram(t, &mut d);
            }
        }
        while rx.recv_packet_with(t, |_, _| ()).is_some() {
            o.delivered += 1;
        }
        o.last_srtt = rx.stats().srtt_us;
        o.highest_srtt = o.highest_srtt.max(o.last_srtt);
    }
    o
}

/// A PathProbe carries no tag. Once an encrypted session has timed a round
/// trip itself, a forged one changes nothing at all; before that, no more
/// than how often it asks again.
#[test]
fn a_forged_probe_does_not_set_an_encrypted_sessions_round_trip() {
    let clean = lossy_link(None);
    assert!(clean.delivered >= clean.sent * 99 / 100, "{clean:?}");
    let late = lossy_link(Some(1_000_000));
    println!("untouched {clean:?}\nforged after 1 s {late:?}");
    assert_eq!(late, clean);
    let early = lossy_link(Some(0));
    println!("forged from the start {early:?}");
    assert!(early.highest_srtt < 1_000_000);
    assert!(early.delivered >= clean.delivered * 99 / 100);
    assert!(early.last_srtt.abs_diff(20_000) < 5_000);
}

/// A probe that says far too little makes a receiver ask again before the
/// answer can be there, so that it never gets to time one answer to one
/// question. It has to find out all the same, with its first measurement.
#[test]
fn a_forged_low_probe_does_not_pin_the_round_trip() {
    const RTT: u64 = 200_000;
    let (mut rx, k) = session(SessionConfig {
        latency_us: 600_000,
        fec_mode: FecMode::Off,
        ..SessionConfig::default()
    });
    let mut on_the_way: VecDeque<(u64, u32)> = VecDeque::new();
    let (mut first, mut lowest) = (None, u32::MAX);
    for seq in 0..5_000u32 {
        let t = 1_000 + u64::from(seq) * 1_000;
        if seq % 20 == 0 {
            for _ in 0..40 {
                let h = w::header(PacketType::PathProbe, 0, 1, 50, 1);
                rx.on_datagram(t, &mut w::bare(h));
            }
        }
        if seq < 100 {
            assert!(rx.stats().srtt_us <= 40_000);
        }
        if seq % 20 == 7 {
            on_the_way.push_back((t + RTT, seq));
        } else {
            rx.on_datagram(t, &mut source(seq, t as u32, &[1; 100], &k));
        }
        while on_the_way.front().is_some_and(|p| p.0 <= t) {
            let (_, seq) = on_the_way.pop_front().unwrap();
            let mut d = source(seq, t as u32, &[1; 100], &k);
            d[0] |= 1;
            rx.on_datagram(t, &mut d);
            first = first.or(Some(rx.stats().srtt_us));
        }
        if first.is_some() {
            lowest = lowest.min(rx.stats().srtt_us);
        }
        rx.on_timer(t);
        sent(&mut rx, t);
        while rx.recv_packet_with(t, |_, _| ()).is_some() {}
    }
    println!("believed after the first answer {first:?}, at least {lowest} us");
    // At once, not by and by; and no later probe brings it back down.
    assert!(first.unwrap().abs_diff(RTT as u32) < 10_000, "{first:?}");
    assert!(lowest > RTT as u32 * 9 / 10, "{lowest}");
}

// ----- Memory -----

/// Datagrams that fail authentication leave nothing behind.
#[test]
fn a_forged_packet_leaves_no_memory_behind() {
    let (mut rx, k) = session(SessionConfig::default());
    assert!(rx.on_datagram(1_000, &mut source(0, 1_000, &[1; 100], &k)));
    while rx.recv_packet_with(10_000_000, |_, _| ()).is_some() {}
    let before = live();
    for seq in (64..8_192u32).step_by(64) {
        let h = w::header(PacketType::SourceData, 0, 1, seq, 1_000);
        let mut d = w::source(h, (0, 0, 1), &[0; 1][..(seq / 64 % 2) as usize], None);
        d.extend_from_slice(&[0; 16]);
        assert!(!rx.on_datagram(2_000, &mut d));
    }
    let held = live() - before;
    assert!(
        held <= 96 << 10,
        "{held} bytes held for 127 forged datagrams"
    );
}

/// One small packet for each 64 sequence numbers, authentic: what the session
/// holds follows the bytes that arrived, not the numbers they span, and it
/// goes on working.
#[test]
fn sparse_packets_do_not_hold_megabytes() {
    let (mut rx, k) = session(SessionConfig::default());
    let before = live();
    for seq in (0..8_192u32).step_by(64) {
        rx.on_datagram(1_000 + u64::from(seq), &mut source(seq, seq, &[1], &k));
    }
    let held = live() - before;
    println!("{held} bytes held for 128 packets of one byte");
    assert!(held <= 2 << 20, "{held} bytes");
    // The gaps expire; ordinary media behind them is received.
    let mut got = 0;
    for f in 0..2_000u32 {
        let t = 1_000_000 + u64::from(f) * 1_000;
        rx.on_timer(t);
        rx.on_datagram(t, &mut source(8_200 + f, t as u32, &[1; 1_200], &k));
        sent(&mut rx, t);
        while rx
            .recv_packet_with(t, |m, _| m.seq)
            .is_some_and(|q| q >= 8_200)
        {
            got += 1;
        }
    }
    assert!(got >= 1_800, "{got} of 2,000 packets after the gaps");
}

/// Payloads lie in pages in the order they came, and a page is held while one
/// packet in it is. A peer that puts one from far ahead into each keeps all
/// the others there as well, but no more than a window of them.
#[test]
fn a_packet_from_far_ahead_in_each_page_does_not_hold_everything() {
    for (len, apart, most) in [(1_200usize, 44u32, 12_000_000), (1, 63, 1_200_000)] {
        let (mut rx, k) = session(SessionConfig {
            delivery_mode: DeliveryMode::Immediate,
            ..SessionConfig::default()
        });
        let (before, mut held, mut got) = (live(), 0, 0);
        for i in 0..24_000u32 {
            let t = 1_000 + u64::from(i);
            let ahead = (i % apart == apart - 1).then_some(i + 8_100);
            for seq in [Some(i), ahead].into_iter().flatten() {
                rx.on_datagram(t, &mut source(seq, t as u32, &vec![1; len], &k));
            }
            while rx.recv_packet_with(t, |_, _| ()).is_some() {
                got += 1;
            }
            held = held.max(live() - before);
        }
        println!("{len} B: at most {held} bytes held");
        assert_eq!(got, 24_000, "{len} B");
        assert!(held <= most, "{held} bytes held, payloads of {len} B");
    }
}

/// Memory a burst took comes back: while the stream goes on at a lower rate,
/// and when it stops.
#[test]
fn receive_memory_is_given_back() {
    for goes_on in [true, false] {
        let (mut rx, k) = session(SessionConfig::default());
        let before = live();
        let mut t = 1_000u64;
        // 4,000 packets at once: 4.8 MB of payload.
        for seq in 0..4_000 {
            rx.on_datagram(t, &mut source(seq, t as u32, &[1; 1_200], &k));
        }
        let peak = live() - before;
        assert!(peak > 4_500_000, "{peak}");
        // As an engine does: timers when they are due, media when it is.
        let end = t + 30_000_000;
        let mut seq = 4_000;
        while t < end {
            let due = [rx.next_timeout_us(t), rx.next_receive_reclaim_us()];
            let due = due
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(u64::MAX)
                .max(t + 100);
            t = if goes_on {
                due.min(t + 20_000)
            } else {
                due.min(end)
            };
            if goes_on && t % 7 != 0 {
                rx.on_datagram(t, &mut source(seq, t as u32, &[1; 1_200], &k));
                seq += 1;
            }
            rx.on_timer(t);
            sent(&mut rx, t);
            while rx.recv_packet_with(t, |_, _| ()).is_some() {}
        }
        let held = live() - before;
        println!("goes on: {goes_on}; peak {peak}, after 30 s {held} bytes held");
        assert!(held <= 1 << 20, "{held} of {peak} bytes still held");
    }
}

/// What was taken in advance stays, however long nothing arrives.
#[test]
fn memory_taken_in_advance_is_kept() {
    let (mut rx, k) = session(SessionConfig::default());
    rx.prealloc_rx();
    // Some of it may still hold packets of the burst before.
    let mut dgrams: Vec<Vec<u8>> = (0..256)
        .map(|seq| source(seq, 1_000, &[1; 1_200], &k))
        .collect();
    let burst = |rx: &mut Session, dgrams: &mut [Vec<u8>], t: u64| {
        let before = alloc_calls();
        for d in dgrams {
            assert!(rx.on_datagram(t, d));
        }
        let calls = alloc_calls() - before;
        for t in (t..t + 40_000_000).step_by(50_000) {
            rx.on_timer(t);
            sent(rx, t);
            while rx.recv_packet_with(t, |_, _| ()).is_some() {}
        }
        calls
    };
    let (first, second) = dgrams.split_at_mut(64);
    burst(&mut rx, first, 1_000);
    assert_eq!(burst(&mut rx, second, 50_000_000), 0);
}

/// `n` streams on one thread, each with 30 frames a second for 60 s and a
/// frame of 900 packets every 4 s, all at other times. Each has a clock of its
/// own, `apart` µs ahead of the one before, as the engines of a thread may
/// have. Allocator calls after the first 21 s.
fn steady_streams(n: u32, apart: u64) -> u64 {
    let run = move || {
        let mut buf = [0u8; 2048];
        let mut all: Vec<_> = (0..n)
            .map(|i| (session(SessionConfig::default()), 0u32, u64::from(i) * apart))
            .collect();
        let mut late = 0;
        for f in 0..1_800u32 {
            for (i, ((rx, k), seq, clock)) in all.iter_mut().enumerate() {
                let ts = *clock + 1_000 + u64::from(f) * 33_333;
                let frags = if (f + i as u32 * 7) % 120 == 0 { 900u16 } else { 40 };
                let mut dgrams: Vec<Vec<u8>> = (0..frags)
                    .map(|q| {
                        let h = w::header(PacketType::SourceData, 0, 1, *seq + u32::from(q), ts as u32);
                        w::source(h, (f, q, frags), &[1; 1_200], Some(k))
                    })
                    .collect();
                *seq += u32::from(frags);
                let before = alloc_calls();
                for d in &mut dgrams {
                    assert!(rx.on_datagram(ts, d));
                }
                for t in (ts..ts + 33_333).step_by(3_000) {
                    rx.on_timer(t);
                    while rx.poll_transmit(t, &mut buf).is_some() {}
                    while rx.recv_packet_with(t, |_, _| ()).is_some() {}
                }
                // Until then a group may still take a page more than those
                // before, as its frames begin elsewhere in one.
                if f > 630 {
                    late += alloc_calls() - before;
                }
            }
        }
        late
    };
    std::thread::spawn(run).join().unwrap()
}

/// A stream whose frames come in very different sizes takes its memory once:
/// giving memory back must not turn into allocating it again for each large
/// frame of an ordinary group of pictures. Nor must streams that share a
/// thread, and its spare memory, do that to each other, whether or not they
/// share a clock.
#[test]
fn a_steady_stream_does_not_allocate() {
    for (n, apart) in [(1, 0), (2, 0), (2, 6_000_000), (2, 3_600_000_000), (8, 0), (8, 6_000_000)] {
        let late = steady_streams(n, apart);
        println!("{n} streams, clocks {apart} us apart: {late} allocations");
        // (Of many streams the largest frames coincide now more, now less.)
        assert!(late <= u64::from(n / 4), "{n} streams, clocks {apart} us apart");
    }
}

/// When the last session of a thread has closed, nobody would come by to free
/// what it needed: that happens at once, but for a little for the next one.
#[test]
fn a_thread_without_sessions_holds_next_to_nothing() {
    for n in [1u32, 32] {
        let held = std::thread::spawn(move || {
            let before = live();
            let mut all: Vec<_> = (0..n).map(|_| session(SessionConfig::default())).collect();
            for (rx, k) in &mut all {
                for seq in 0..4_000 / n.min(8) {
                    assert!(rx.on_datagram(1_000, &mut source(seq, 1_000, &[1; 1_200], k)));
                }
            }
            let peak = live() - before;
            drop(all);
            (peak, live() - before)
        });
        let (peak, held) = held.join().unwrap();
        println!("{n} sessions: {peak} bytes, {held} once all have closed");
        assert!(peak > 4_500_000 && held < 1 << 20, "{n}: {held} of {peak}");
    }
}

// ----- Coded repairs -----

/// A receiver that lacks 256 packets and holds 255 equations over them runs
/// through all of those for a repair that says nothing new. The same repair
/// again must cost no more than opening it.
#[test]
fn a_repeated_repair_costs_no_elimination() {
    let Some(mut c) = Counter::new() else { return };
    let (mut s, k) = session(SessionConfig::default());
    let honest = honest_source(&mut c, &mut s, &k);
    let noise = |seed: u16| {
        let h = w::header(PacketType::CodedRepair, 1, 1, seed.into(), 1_000);
        w::repair(
            h,
            (1_000, 256, seed),
            &w::noise(seed.into(), 1_331),
            Some(&k),
        )
    };
    for seed in 1..=255 {
        s.on_datagram(3_000, &mut noise(seed));
    }
    // The copy that a bonded sender sends over another path, of each one,
    // when there would be work left to decode it again.
    let mut copies = 0;
    for seed in 1..=255u16 {
        let mut h = w::header(PacketType::CodedRepair, 1, 1, seed.into(), 1_000);
        h.path_id = 1;
        let sym = w::noise(seed.into(), 1_331);
        let mut d = w::repair(h, (1_000, 256, seed), &sym, Some(&k));
        copies += c.of(|| {
            assert!(s.on_datagram(100_000 + u64::from(seed) * 1_000, &mut d));
        });
    }
    println!("copy over another path {}", copies / 255);
    assert!(copies / 255 <= 5 * honest);
    let one = noise(77);
    let mut again: Vec<u64> = (0..2_000)
        .map(|_| {
            let mut d = one.clone();
            c.of(|| {
                s.on_datagram(400_000, &mut d);
            })
        })
        .collect();
    again.sort_unstable();
    println!(
        "source {honest}, repeated repair median {} highest {}",
        again[1_000], again[1_999]
    );
    assert!(again[1_999] <= 5 * honest);
}

/// A source packet of nothing but sevens.
fn seven(seq: u32) -> Option<(SourceMeta, &'static [u8])> {
    let meta = SourceMeta {
        payload_len: 1_316,
        frame_id: seq,
        frag_idx: 0,
        frag_count: 1,
        timestamp_us: 1_000,
        flags: 2,
    };
    Some((meta, &[7u8; 1_316]))
}

/// 4,096 repairs for 16 windows of 256 packets that never come, all of a
/// window at one instant. The mean cost, the highest of one instant, and that
/// of an ordinary source packet.
fn repairs_alone(limits: SessionLimits, c: &mut Counter) -> (u64, u64, u64) {
    let (mut s, k) = session(SessionConfig {
        limits,
        ..SessionConfig::default()
    });
    let honest = honest_source(c, &mut s, &k);
    let (mut total, mut highest, mut n) = (0, 0, 0u32);
    for win in 0..16u32 {
        let (base, now) = (1_000 + win * 256, 3_000 + u64::from(win) * 10_000);
        let mut turn = 0;
        for _ in 0..256 {
            n += 1;
            let mut sym = [0u8; MAX_SYMBOL_LEN];
            let len = encode_repair(base, 256, n as u16, seven, &mut sym).unwrap();
            let h = w::header(PacketType::CodedRepair, 1, 1, n, 1_000);
            let mut d = w::repair(h, (base, 256, n as u16), &sym[..len], Some(&k));
            turn += c.of(|| {
                s.on_datagram(now, &mut d);
            });
        }
        total += turn;
        highest = highest.max(turn);
        while s.recv_packet_with(now + 5_000, |_, _| ()).is_some() {}
        s.on_timer(now + 5_000);
    }
    (total / u64::from(n), highest, honest)
}

/// A peer that sends only repairs, each as costly as one can be, must not
/// take the thread the other sessions run on for long, and a server can
/// decide how much of it.
#[test]
fn repairs_alone_do_not_buy_unlimited_work() {
    let Some(mut c) = Counter::new() else { return };
    let limits = SessionLimits::default();
    let (each, turn, honest) = repairs_alone(limits, &mut c);
    println!("defaults: {each} instructions a repair, {turn} in the longest turn");
    // Ten milliseconds after the last one, with nothing else to do between.
    // On AVX2 a turn is 21,200 ordinary packets, with GFNI 16,600; the bound
    // follows the ordinary packet, so it tightens when that gets cheaper.
    assert!(turn < 24_000 * honest && each < 25 * honest, "{turn} {each}");
    let (each, turn, honest) = repairs_alone(
        SessionLimits {
            decoder_rows_per_ms: 64,
            decoder_rows_per_packet: 0,
            decoder_rows_burst: 1_024,
            ..limits
        },
        &mut c,
    );
    println!("64 rows a ms: {each} instructions a repair, {turn} in the longest turn");
    assert!(turn < 2_000 * honest && each < 5 * honest, "{turn} {each}");
}

/// A second of 4K video as the mesh sends it, a fifth of it lost in bursts
/// of about four, to a receiver whose engine takes a turn every `turn_us`
/// and handles all that has come since at one time. Fragments
/// delivered, fragments recovered and retransmissions.
fn video_in_turns(turn_us: u64, limits: SessionLimits) -> (u64, u64, u64) {
    let base = SessionConfig {
        limits,
        ..SessionConfig::mesh_video(60_000)
    };
    let (mut rx, k) = session(base.clone());
    let mut tx = Session::new(SessionConfig {
        local_conn_id: 2,
        peer_conn_id: 1,
        crypto: Some(k),
        ..base
    });
    tx.paths_mut().add_or_update(0, peer_addr(), 1_000);
    tx.seed_rtt_us(30_000);
    rx.seed_rtt_us(30_000);
    // (when, datagram) towards the receiver and back, 15 ms on the way.
    let (mut there, mut back) = (VecDeque::new(), VecDeque::new());
    let dice = w::noise(4, 1 << 20);
    let (mut n, mut bad) = (0, false);
    let mut lost = || {
        n += 1;
        let d = dice[n % dice.len()];
        bad = if bad { d >= 64 } else { d < 16 };
        bad
    };
    let frame = vec![7; 1_687_500];
    let mut delivered = 0;
    for t in (0..1_250_000u64).step_by(100) {
        if t < 1_000_000 && t % 41_600 == 0 {
            tx.send_frame(t, (t / 41_600) as u32, Priority::Ref, &frame)
                .unwrap();
        }
        while back.front().is_some_and(|d: &(u64, Vec<u8>)| d.0 <= t) {
            tx.on_datagram(t, &mut back.pop_front().unwrap().1);
        }
        tx.on_timer(t);
        for d in sent(&mut tx, t) {
            if !lost() {
                there.push_back((t + 15_000, d));
            }
        }
        if t % turn_us != 0 {
            continue;
        }
        while there.front().is_some_and(|d: &(u64, Vec<u8>)| d.0 <= t) {
            rx.on_datagram(t, &mut there.pop_front().unwrap().1);
        }
        rx.on_timer(t);
        for d in sent(&mut rx, t) {
            back.push_back((t + 15_000, d));
        }
        while rx.recv_packet_with(t, |_, _| ()).is_some() {
            delivered += 1;
        }
    }
    (
        delivered,
        rx.stats().pkts_fec_recovered,
        tx.stats().pkts_rexmit,
    )
}

/// The limits are for hostile peers. A receiver whose thread is busy gets
/// several milliseconds of video at one time, and has to recover its losses
/// from that as if it had come in one by one.
#[test]
fn honest_video_meets_no_limit_whatever_a_turn_takes() {
    let free = SessionLimits {
        decoder_rows_per_ms: u32::MAX,
        decoder_rows_per_packet: u32::MAX,
        decoder_rows_burst: u32::MAX,
        decoder_rows_per_turn: u32::MAX,
        ..SessionLimits::default()
    };
    for turn_us in [1_000, 5_000, 10_000] {
        let got = video_in_turns(turn_us, SessionLimits::default());
        println!("turns of {turn_us} us: delivered, recovered, sent again {got:?}");
        assert!(got.1 > 3_000, "{turn_us}: {got:?}");
        assert_eq!(got, video_in_turns(turn_us, free), "{turn_us}");
    }
}

/// How a hostile sender may place the windows of its repairs. `n` counts
/// repairs, `turn` milliseconds; the answer is a window and a seed.
type Windows = fn(n: u32, turn: u32) -> (u32, u16, u16);

/// One second of `per_ms` repairs a millisecond, none of whose packets ever
/// come. The instructions of all, of the most costly turn, and of an ordinary
/// source packet.
fn a_second_of_repairs(at: Windows, per_ms: u32, limits: SessionLimits) -> Option<[u64; 3]> {
    let mut c = Counter::new()?;
    let (mut s, k) = session(SessionConfig {
        limits,
        ..SessionConfig::default()
    });
    let honest = honest_source(&mut c, &mut s, &k);
    let (mut total, mut highest, mut n) = (0, 0, 0u32);
    for turn in 0..1_000u32 {
        let now = 3_000 + u64::from(turn) * 1_000;
        let mut cost = 0;
        for _ in 0..per_ms {
            n += 1;
            let (base, len, seed) = at(n, turn);
            let mut sym = [0u8; MAX_SYMBOL_LEN];
            let len_sym = encode_repair(base, len, seed, seven, &mut sym).unwrap();
            let h = w::header(PacketType::CodedRepair, 1, 1, n, 1_000);
            let mut d = w::repair(h, (base, len, seed), &sym[..len_sym], Some(&k));
            cost += c.of(|| {
                s.on_datagram(now, &mut d);
            });
        }
        cost += c.of(|| s.on_timer(now));
        while s.recv_packet_with(now, |_, _| ()).is_some() {}
        total += cost;
        highest = highest.max(cost);
    }
    Some([total, highest, honest])
}

/// The costliest repairs there are, just enough to solve one window of 200
/// packets after the other, 20 a millisecond. What a peer saved up is spent
/// after a few; from then on none costs more than 20 source packets.
#[test]
fn repairs_that_solve_every_window_are_not_all_done() {
    let Some(mut c) = Counter::new() else { return };
    let (mut s, k) = session(SessionConfig::default());
    let honest = honest_source(&mut c, &mut s, &k);
    let (mut late, mut solved, mut n) = (0, 0, 0u32);
    for win in 0..24u32 {
        let (base, now) = (1_000 + win * 200, 3_000 + u64::from(win) * 10_000);
        for _ in 0..200 {
            n += 1;
            let mut sym = [0u8; MAX_SYMBOL_LEN];
            let len = encode_repair(base, 200, n as u16, seven, &mut sym).unwrap();
            let h = w::header(PacketType::CodedRepair, 1, 1, n, 1_000);
            let mut d = w::repair(h, (base, 200, n as u16), &sym[..len], Some(&k));
            let cost = c.of(|| {
                s.on_datagram(now, &mut d);
            });
            late += if win < 16 { 0 } else { cost };
        }
        if win == 1 {
            solved = s.stats().pkts_fec_recovered;
        }
        while s.recv_packet_with(now + 5_000, |_, _| ()).is_some() {}
        s.on_timer(now + 5_000);
    }
    let each = late / 1_600;
    println!("{solved} packets solved in the first two windows; later {each} instructions a repair, a source packet {honest}");
    assert!(solved >= 200, "{solved}");
    assert!(each <= 20 * honest, "{each}, a source packet {honest}");
}

/// Keeping at it buys no more than a fraction of a core, whether the windows
/// are solved in the end, can never be, or say nothing new; and never more
/// than it would without limits: refusing some repairs must not keep the
/// decoder from finishing a window and so make all others dearer.
#[test]
fn a_second_of_repairs_costs_bounded_work() {
    let attacks: [(&str, Windows); 5] = [
        ("a window for 50 ms", |n, turn| {
            (1_000 + turn / 50 * 256, 256, n as u16)
        }),
        ("a window for 5 ms", |n, turn| {
            (1_000 + turn / 5 * 256, 256, n as u16)
        }),
        ("each begins one later", |n, _| (1_000 + n, 256, n as u16)),
        ("each begins 100 later", |n, _| {
            (1_000 + n * 100, 256, n as u16)
        }),
        ("255 equations over and over", |n, _| {
            (1_000, 256, (n % 255) as u16)
        }),
    ];
    let free = SessionLimits {
        decoder_rows_per_ms: u32::MAX,
        decoder_rows_per_packet: u32::MAX,
        decoder_rows_burst: u32::MAX,
        decoder_rows_per_turn: u32::MAX,
        ..SessionLimits::default()
    };
    for (name, at) in attacks {
        for per_ms in [2, 8, 16, 32] {
            let limits = SessionLimits::default();
            let Some([total, highest, honest]) = a_second_of_repairs(at, per_ms, limits) else {
                return;
            };
            let without = a_second_of_repairs(at, per_ms, free).unwrap()[0];
            println!(
                "{name}, {per_ms} a ms: {} M instructions, {} M in the longest turn; \
                 without limits {} M",
                total / 1_000_000,
                highest / 1_000_000,
                without / 1_000_000
            );
            // What was saved up, 512 rows a millisecond and 32 for each
            // repair. (A row takes a quarter of what a source packet does.)
            // And what it takes to open a repair.
            let n = u64::from(per_ms) * 1_000;
            let most = (65_536 + 512_000 + 32 * n) * honest / 3 + 5 * n * honest;
            assert!(total < most, "{name} {per_ms}: {total}");
            assert!(highest < 12_000 * honest, "{name} {per_ms}: {highest}");
            assert!(total < without + without / 8, "{total} against {without}");
        }
        // A stricter limit holds for every kind of attack.
        let limits = SessionLimits {
            decoder_rows_per_ms: 64,
            decoder_rows_per_packet: 0,
            decoder_rows_burst: 2_048,
            ..SessionLimits::default()
        };
        let [total, _, honest] = a_second_of_repairs(at, 32, limits).unwrap();
        println!("{name}, 32 a ms, 64 rows a ms: {} M", total / 1_000_000);
        let most = 66_048 * honest / 3 + 32_000 * 3 * honest;
        assert!(total < most, "{name}: {total}");
    }
}

/// The packets that pending equations are about cost as much as repairs do:
/// each has to be taken out of all of them. They are charged for as well,
/// and those there is no work left for are received all the same.
#[test]
fn sources_for_pending_equations_cost_bounded_work() {
    let Some(mut c) = Counter::new() else { return };
    let mut run = |limits| {
        let (mut s, k) = session(SessionConfig {
            limits,
            ..SessionConfig::default()
        });
        honest_source(&mut c, &mut s, &k);
        for n in 0..200u32 {
            let mut sym = [0u8; MAX_SYMBOL_LEN];
            let len = encode_repair(1_001 + n, 256, n as u16, seven, &mut sym).unwrap();
            let h = w::header(PacketType::CodedRepair, 1, 1, n + 1, 1_000);
            let mut d = w::repair(h, (1_001 + n, 256, n as u16), &sym[..len], Some(&k));
            s.on_datagram(3_000 + u64::from(n) * 100, &mut d);
        }
        let before = s.stats().pkts_recv;
        // The last ones, which every equation has come to contain.
        let cost = c.of(|| {
            for seq in 1_201..1_255 {
                s.on_datagram(23_000, &mut source(seq, 1_000, &[7; 1_316], &k));
            }
        });
        assert_eq!(s.stats().pkts_recv - before, 54);
        cost
    };
    let free = run(SessionLimits {
        decoder_rows_per_ms: u32::MAX,
        decoder_rows_per_packet: u32::MAX,
        decoder_rows_burst: u32::MAX,
        decoder_rows_per_turn: u32::MAX,
        ..SessionLimits::default()
    });
    let strict = run(SessionLimits {
        decoder_rows_per_packet: 0,
        decoder_rows_per_turn: 256,
        ..SessionLimits::default()
    });
    println!("54 packets: {free} instructions without limits, {strict} with 256 rows a turn");
    assert!(strict < 3_000_000 && free > 2 * strict, "{strict} of {free}");
}

/// Repairs whose windows each begin where the one before ends: every pending
/// equation is then about the packets of all later ones as well. Neither the
/// next datagram nor the memory may pay for all of that.
#[test]
fn chained_repair_windows_cost_bounded_work_and_memory() {
    let Some(mut c) = Counter::new() else { return };
    let (mut s, k) = session(SessionConfig::default());
    let honest = honest_source(&mut c, &mut s, &k);
    let before = live();
    let (mut repair, mut source, mut held) = (0, 0, 0);
    for i in 0..300u32 {
        let now = 3_000 + u64::from(i) * 100;
        let base = 1_000 + i * 255;
        let sym = w::noise(u64::from(i) + 1, MAX_SYMBOL_LEN);
        let h = w::header(PacketType::CodedRepair, 1, 1, i + 1, 1_000);
        let mut d = w::repair(h, (base, 256, i as u16), &sym, Some(&k));
        repair = repair.max(c.of(|| {
            s.on_datagram(now, &mut d);
        }));
        held = held.max(live() - before);
    }
    for i in 0..50u32 {
        let h = w::header(PacketType::SourceData, 0, 1, 1_001 + i, 1_000);
        let mut d = w::source(h, (1_001 + i, 0, 1), &[3; 1_200], Some(&k));
        source = source.max(c.of(|| {
            s.on_datagram(40_000 + u64::from(i), &mut d);
        }));
    }
    println!(
        "source {honest}; chained windows: a repair up to {repair}, a source up to {source} \
         instructions, {held} bytes held"
    );
    assert!(held < 4 << 20, "{held} bytes");
    assert!(repair.max(source) < 10_000_000, "{repair} {source}");
}
