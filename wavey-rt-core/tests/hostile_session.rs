//! What a peer that breaks the rules, or a stranger who records and repeats
//! datagrams, can do to one session: nothing that outlives the datagram, and
//! nothing out of proportion to what was sent.
//!
//! Costs are counted in instructions, not time. Where the machine has no
//! counter those assertions are skipped with a note.

#[path = "support/hostile.rs"]
mod hostile;

use hostile::{self as w, alloc_calls, live, Counter, Fb};
use std::collections::HashMap;
use std::net::SocketAddr;
use wavey_rt_core::fec::{encode_repair, MAX_SYMBOL_LEN};
use wavey_rt_core::wire::PacketType;
use wavey_rt_core::{
    DeliveredPacket, FecMode, Priority, Session, SessionConfig, SessionCrypto, SessionLimits,
    SourceMeta,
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
    assert_eq!(run(0, 0), run(15, 0));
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

// ----- Feedback -----

/// One Feedback that names the same 1,000 packets 64 times gets each of them
/// once (and the parity that coded retransmission adds).
#[test]
fn a_feedback_asks_for_each_packet_once() {
    for (fec_mode, max_bw_bps) in [
        (FecMode::Adaptive, 125_000_000),
        (FecMode::Adaptive, 0),
        (FecMode::Off, 0),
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
        for f in 0..1_000u64 {
            let t = now + f * 20;
            s.send_frame(t, f as u32, Priority::Ref, &[1; 1_316])
                .unwrap();
            sent(&mut s, t);
        }
        let h = w::header(PacketType::Feedback, 0, 7, 1, 0);
        let naks = vec![(0, 999); 64];
        s.on_datagram(
            now + 40_000,
            &mut w::feedback(
                h,
                &Fb {
                    naks,
                    ..Fb::default()
                },
                None,
            ),
        );
        let mut n = 0;
        for t in (now + 40_000..now + 440_000).step_by(10) {
            n += sent(&mut s, t).len();
        }
        println!("{fec_mode:?}, {max_bw_bps} B/s: {n} datagrams for 1,000 packets");
        assert!(n <= 2_100, "{n} datagrams for 1,000 packets");
        assert!(s.stats().pkts_rexmit >= 1_000);
    }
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
    // The first one does have 8,000 packets to look up and queue.
    assert!(worst <= 8_000 * 400, "{worst}");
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

/// One small packet for each 64 sequence numbers: authentic, but far fewer
/// bytes than the 92 KiB of receive memory each would take. What the session
/// holds stays small, and it goes on working.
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

/// Memory a burst took comes back: while the stream goes on at a lower rate,
/// and when it stops.
#[test]
fn receive_memory_is_given_back() {
    for goes_on in [true, false] {
        let (mut rx, k) = session(SessionConfig::default());
        let before = live();
        let mut t = 1_000u64;
        // 4,000 packets at once: 5.9 MB.
        for seq in 0..4_000 {
            rx.on_datagram(t, &mut source(seq, t as u32, &[1; 1_200], &k));
        }
        let peak = live() - before;
        assert!(peak > 5_000_000, "{peak}");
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

/// A stream whose frames come in very different sizes takes its memory once:
/// giving memory back must not turn into allocating it again for each large
/// frame of an ordinary group of pictures.
#[test]
fn a_steady_stream_does_not_allocate() {
    let (mut rx, k) = session(SessionConfig::default());
    let mut buf = [0u8; 2048];
    let (mut seq, mut late) = (0u32, 0);
    // 30 frames a second, a frame of 900 packets every 4 s, 60 s in all.
    for f in 0..1_800u32 {
        let ts = 1_000 + u64::from(f) * 33_333;
        let frags = if f % 120 == 0 { 900u16 } else { 40 };
        let mut dgrams: Vec<Vec<u8>> = (0..frags)
            .map(|i| {
                let h = w::header(PacketType::SourceData, 0, 1, seq + u32::from(i), ts as u32);
                w::source(h, (f, i, frags), &[1; 1_200], Some(&k))
            })
            .collect();
        seq += u32::from(frags);
        let before = alloc_calls();
        for d in &mut dgrams {
            assert!(rx.on_datagram(ts, d));
        }
        for t in (ts..ts + 33_333).step_by(3_000) {
            rx.on_timer(t);
            while rx.poll_transmit(t, &mut buf).is_some() {}
            while rx.recv_packet_with(t, |_, _| ()).is_some() {}
        }
        if ts > 9_000_000 {
            late += alloc_calls() - before;
        }
    }
    assert_eq!(late, 0, "allocations after the first groups of pictures");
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
    let one = noise(77);
    let mut again: Vec<u64> = (0..2_000)
        .map(|_| {
            let mut d = one.clone();
            c.of(|| {
                s.on_datagram(3_000, &mut d);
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

/// 4,096 repairs for 16 windows of 256 packets that never come, all of a
/// window at one instant. The mean cost, and the highest of one instant.
fn repairs_alone(limits: SessionLimits, c: &mut Counter) -> (u64, u64) {
    let (mut s, k) = session(SessionConfig {
        limits,
        ..SessionConfig::default()
    });
    honest_source(c, &mut s, &k);
    let media = |q: u32| {
        let meta = SourceMeta {
            payload_len: 1_316,
            frame_id: q,
            frag_idx: 0,
            frag_count: 1,
            timestamp_us: 1_000,
            flags: 2,
        };
        Some((meta, &[7u8; 1_316][..]))
    };
    let (mut total, mut highest, mut n) = (0, 0, 0u32);
    for win in 0..16u32 {
        let (base, now) = (1_000 + win * 256, 3_000 + u64::from(win) * 10_000);
        let mut turn = 0;
        for _ in 0..256 {
            n += 1;
            let mut sym = [0u8; MAX_SYMBOL_LEN];
            let len = encode_repair(base, 256, n as u16, media, &mut sym).unwrap();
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
    (total / u64::from(n), highest)
}

/// A peer that sends only repairs, each as costly as one can be, must not
/// take the thread the other sessions run on for long, and a server can
/// decide how much of it.
#[test]
fn repairs_alone_do_not_buy_unlimited_work() {
    let Some(mut c) = Counter::new() else { return };
    let limits = SessionLimits::default();
    let (each, turn) = repairs_alone(limits, &mut c);
    println!("defaults: {each} instructions a repair, {turn} in the longest turn");
    assert!(turn < 40_000_000, "{turn}");
    let (each, turn) = repairs_alone(
        SessionLimits {
            decoder_rows_per_ms: 512,
            decoder_rows_burst: 4_096,
            ..limits
        },
        &mut c,
    );
    println!("512 rows a ms: {each} instructions a repair, {turn} in the longest turn");
    assert!(turn < 10_000_000 && each < 60_000, "{turn} {each}");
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
