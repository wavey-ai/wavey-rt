//! The shared-payload send API must be indistinguishable on the wire from the
//! copying API: two viewers fed through `send_frame_shared` /
//! `try_send_unit_shared` emit exactly the datagrams (bytes, order, time, path)
//! that two viewers fed through `send_frame` / `try_send_unit` emit, with the
//! same configuration, keys, clock and loss pattern, including retransmits,
//! coded repairs and path duplicates. Shared buffers must also be released
//! once every viewer has been acknowledged.

use std::collections::VecDeque;
use std::net::SocketAddr;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{
    FecMode, PathPolicy, Priority, Session, SessionConfig, SessionCrypto, SessionStats,
    SharedPayload,
};

const VIEWERS: usize = 2;
const MTU: usize = 1316;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Api {
    /// `send_frame(&[u8])`.
    CopyFrame,
    /// `send_frame_shared`, one handle for both viewers.
    SharedFrame,
    /// `send_frame` and `send_frame_shared` on alternate frames.
    MixedFrame,
    /// Caller-fragmented `try_send_unit(&[u8])`.
    CopyUnits,
    /// `try_send_unit_shared` over ranges of one batch buffer.
    SharedUnits,
    /// `send_frame_shared_range` over a buffer holding two frames.
    SharedFrameRange,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    name: &'static str,
    encrypted: bool,
    fec: FecMode,
    latency_us: u64,
    loss_pct: u64,
    ring_slots: usize,
    dup_paths: bool,
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// Everything a viewer's sender put on the wire: `(time, path, bytes)`.
type WireLog = Vec<(u64, u8, Vec<u8>)>;

struct Outcome {
    wire: [WireLog; VIEWERS],
    tx_stats: [SessionStats; VIEWERS],
    frames_delivered: [usize; VIEWERS],
    /// Handles still referenced by a session after the final drain.
    handles_pinned: usize,
}

fn frame_bytes(fid: u32) -> Vec<u8> {
    // Sizes cycle through: empty, sub-MTU, exact multiples, ragged tails.
    let len = match fid % 6 {
        0 => 17 * MTU + 77,
        1 => 3 * MTU,
        2 => 500,
        3 => 40 * MTU + 1,
        4 => MTU,
        _ => 0,
    };
    (0..len)
        .map(|i| (i as u32).wrapping_mul(31).wrapping_add(fid * 7) as u8)
        .collect()
}

fn run(case: Case, api: Api) -> Outcome {
    const OWD_US: u64 = 10_000;
    const STEP_US: u64 = 250;
    const FRAME_US: u64 = 20_000;
    const FRAMES: u32 = 200;
    let end_us = FRAMES as u64 * FRAME_US + 1_500_000;

    let mut txs = Vec::new();
    let mut rxs = Vec::new();
    for v in 0..VIEWERS {
        let id = 100 + v as u32;
        let base = SessionConfig {
            local_conn_id: id,
            peer_conn_id: id,
            latency_us: case.latency_us,
            ring_slots: case.ring_slots,
            max_bw_bps: 12_500_000,
            fec_mode: case.fec,
            path_policy: if case.dup_paths {
                PathPolicy::FullDuplicate
            } else {
                PathPolicy::BestPath
            },
            ..SessionConfig::default()
        };
        let (mut tc, mut rc) = (base.clone(), base);
        if case.encrypted {
            let (a, b) = ([v as u8 + 1; 32], [v as u8 + 51; 32]);
            tc.crypto = Some(SessionCrypto::from_keys(a, b));
            rc.crypto = Some(SessionCrypto::from_keys(b, a));
        }
        let mut tx = Session::new(tc);
        tx.warm_up();
        tx.seed_rtt_us(2 * OWD_US);
        if case.dup_paths {
            let a: SocketAddr = "10.0.0.1:5000".parse().unwrap();
            let b: SocketAddr = "10.0.1.1:5000".parse().unwrap();
            tx.paths_mut().add_or_update(0, a, 0);
            tx.paths_mut().add_or_update(1, b, 0);
        }
        let mut rx = Session::new(rc);
        rx.warm_up();
        rx.seed_rtt_us(2 * OWD_US);
        txs.push(tx);
        rxs.push(rx);
    }

    // One loss process per viewer and direction, identical across APIs. Media
    // loss is bursty (a lost packet takes the next one with it 40% of the
    // time) so NAKs arrive in groups and coded ARQ engages.
    let mut fwd_rng: Vec<Rng> = (0..VIEWERS).map(|v| Rng(0xF00D + v as u64)).collect();
    let mut rev_rng: Vec<Rng> = (0..VIEWERS).map(|v| Rng(0xBEEF + v as u64)).collect();
    let mut to_rx: Vec<VecDeque<(u64, Vec<u8>)>> = vec![VecDeque::new(); VIEWERS];
    let mut to_tx: Vec<VecDeque<(u64, Vec<u8>)>> = vec![VecDeque::new(); VIEWERS];
    let mut wire: [WireLog; VIEWERS] = Default::default();
    let mut got: Vec<Vec<Vec<u8>>> = vec![vec![Vec::new(); FRAMES as usize]; VIEWERS];
    let mut got_frags: Vec<Vec<u16>> = vec![vec![0; FRAMES as usize]; VIEWERS];
    let mut handles: Vec<SharedPayload> = Vec::new();
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    let mut next_fid = 0u32;
    let mut now = 1_000u64;
    let mut prev_lost = [false; VIEWERS];

    while now < end_us {
        // 1. A new frame for every viewer.
        if next_fid < FRAMES && now >= 1_000 + next_fid as u64 * FRAME_US {
            let fid = next_fid;
            next_fid += 1;
            let bytes = frame_bytes(fid);
            let prio = if fid.is_multiple_of(10) {
                Priority::Idr
            } else {
                Priority::Ref
            };
            let shared_frame = matches!(api, Api::SharedFrame)
                || (api == Api::MixedFrame && fid % 2 == 1);
            match api {
                Api::CopyFrame | Api::SharedFrame | Api::MixedFrame => {
                    if shared_frame {
                        let h = SharedPayload::from_vec(bytes.clone());
                        for tx in txs.iter_mut() {
                            tx.send_frame_shared(now, fid, prio, &h).expect("room");
                        }
                        handles.push(h);
                    } else {
                        for tx in txs.iter_mut() {
                            tx.send_frame(now, fid, prio, &bytes).expect("room");
                        }
                    }
                }
                Api::SharedFrameRange => {
                    // The frame sits after 333 bytes of something else.
                    let mut batch = vec![0xEEu8; 333];
                    batch.extend_from_slice(&bytes);
                    batch.extend_from_slice(&[0xDD; 91]);
                    let h = SharedPayload::from_vec(batch);
                    for tx in txs.iter_mut() {
                        tx.send_frame_shared_range(now, fid, prio, &h, 333..333 + bytes.len())
                            .expect("room");
                    }
                    handles.push(h);
                }
                Api::CopyUnits | Api::SharedUnits => {
                    let count = bytes.len().max(1).div_ceil(MTU) as u16;
                    let h = SharedPayload::from_vec(bytes.clone());
                    for tx in txs.iter_mut() {
                        for i in 0..count {
                            let lo = i as usize * MTU;
                            let hi = (lo + MTU).min(bytes.len());
                            if api == Api::SharedUnits {
                                tx.try_send_unit_shared(now, fid, i, count, prio, &h, lo..hi)
                                    .expect("room");
                            } else {
                                tx.try_send_unit(now, fid, i, count, prio, &bytes[lo..hi])
                                    .expect("room");
                            }
                        }
                    }
                    if api == Api::SharedUnits {
                        handles.push(h);
                    }
                }
            }
        }

        for v in 0..VIEWERS {
            // 2. Feedback reaching the sender.
            while to_tx[v].front().is_some_and(|(t, _)| *t <= now) {
                let (_, mut d) = to_tx[v].pop_front().unwrap();
                txs[v].on_datagram(now, &mut d);
            }
            // 3. Sender timers and everything it wants to transmit now.
            txs[v].on_timer(now);
            while let Some((path, n)) = txs[v].poll_transmit(now, &mut buf) {
                wire[v].push((now, path, buf[..n].to_vec()));
                let r = fwd_rng[v].next();
                let lost = r % 100 < case.loss_pct || (prev_lost[v] && (r >> 32) % 100 < 40);
                prev_lost[v] = lost && case.loss_pct > 0;
                if !lost {
                    to_rx[v].push_back((now + OWD_US, buf[..n].to_vec()));
                }
            }
            // 4. Media reaching the receiver, delivery, receiver feedback.
            while to_rx[v].front().is_some_and(|(t, _)| *t <= now) {
                let (_, mut d) = to_rx[v].pop_front().unwrap();
                rxs[v].on_datagram(now, &mut d);
            }
            rxs[v].on_timer(now);
            while rxs[v]
                .recv_packet_with(now, |m, data| {
                    let f = &mut got[v][m.frame_id as usize];
                    let off = m.frag_idx as usize * MTU;
                    if f.len() < off + data.len() {
                        f.resize(off + data.len(), 0);
                    }
                    f[off..off + data.len()].copy_from_slice(data);
                    got_frags[v][m.frame_id as usize] += 1;
                    assert_eq!(
                        m.frag_count as usize,
                        frame_bytes(m.frame_id).len().max(1).div_ceil(MTU)
                    );
                })
                .is_some()
            {}
            while let Some((_, n)) = rxs[v].poll_transmit(now, &mut buf) {
                let lost = rev_rng[v].next() % 100 < case.loss_pct / 2;
                if !lost {
                    to_tx[v].push_back((now + OWD_US, buf[..n].to_vec()));
                }
            }
        }
        now += STEP_US;
    }

    let mut frames_delivered = [0usize; VIEWERS];
    for v in 0..VIEWERS {
        for fid in 0..FRAMES {
            let want = frame_bytes(fid);
            let count = want.len().max(1).div_ceil(MTU) as u16;
            if got_frags[v][fid as usize] == count {
                assert_eq!(got[v][fid as usize], want, "{}: frame {fid}", case.name);
                frames_delivered[v] += 1;
            }
        }
    }
    Outcome {
        wire,
        tx_stats: [txs[0].stats(), txs[1].stats()],
        frames_delivered,
        handles_pinned: handles.iter().filter(|h| h.handle_count() != 1).count(),
    }
}

fn assert_same_wire(case: Case, reference: Api, shared: Api) -> Outcome {
    let a = run(case, reference);
    let b = run(case, shared);
    for v in 0..VIEWERS {
        assert_eq!(
            a.wire[v].len(),
            b.wire[v].len(),
            "{} viewer {v}: datagram count ({reference:?} vs {shared:?})",
            case.name
        );
        for (i, (x, y)) in a.wire[v].iter().zip(&b.wire[v]).enumerate() {
            assert!(
                x == y,
                "{} viewer {v}: datagram {i} differs ({reference:?} at t={} path {} len {}, {shared:?} at t={} path {} len {})",
                case.name, x.0, x.1, x.2.len(), y.0, y.1, y.2.len()
            );
        }
        assert_eq!(a.frames_delivered[v], b.frames_delivered[v]);
        let (s, t) = (a.tx_stats[v], b.tx_stats[v]);
        assert_eq!(
            (s.pkts_sent, s.pkts_rexmit, s.repairs_proactive_sent, s.repairs_coded_arq_sent),
            (t.pkts_sent, t.pkts_rexmit, t.repairs_proactive_sent, t.repairs_coded_arq_sent),
        );
    }
    assert_eq!(
        b.handles_pinned, 0,
        "{}: every shared buffer is released once acknowledged or expired",
        case.name
    );
    b
}

const LOSSY_TIGHT: Case = Case {
    name: "5% bursty loss, tight latency",
    encrypted: false,
    fec: FecMode::Adaptive,
    latency_us: 40_000,
    loss_pct: 5,
    ring_slots: 4096,
    dup_paths: false,
};

#[test]
fn shared_frames_match_copied_frames_on_a_clean_link() {
    for encrypted in [false, true] {
        let case = Case {
            name: "clean",
            encrypted,
            loss_pct: 0,
            latency_us: 120_000,
            ..LOSSY_TIGHT
        };
        let out = assert_same_wire(case, Api::CopyFrame, Api::SharedFrame);
        assert_eq!(out.frames_delivered, [200, 200]);
        assert_eq!(out.tx_stats[0].pkts_rexmit, 0);
    }
}

#[test]
fn shared_frames_match_copied_frames_under_loss_with_retransmits_and_repairs() {
    for encrypted in [false, true] {
        let case = Case {
            encrypted,
            ..LOSSY_TIGHT
        };
        let out = assert_same_wire(case, Api::CopyFrame, Api::SharedFrame);
        for s in out.tx_stats {
            // The comparison is only meaningful if recovery actually ran
            // through shared slots.
            assert!(s.pkts_rexmit > 50, "retransmits: {}", s.pkts_rexmit);
            assert!(s.repairs_proactive_sent > 50, "proactive repairs");
            assert!(s.repairs_coded_arq_sent > 0, "coded ARQ repairs");
        }
        assert!(out.frames_delivered.iter().all(|&n| n >= 180));
    }
}

#[test]
fn shared_frames_match_with_fixed_rate_fec_and_with_pure_arq() {
    for (fec, latency_us) in [
        (FecMode::FixedPpm(150_000), 120_000),
        (FecMode::Off, 120_000),
    ] {
        let case = Case {
            name: "fixed FEC / ARQ only",
            encrypted: true,
            fec,
            latency_us,
            ..LOSSY_TIGHT
        };
        let out = assert_same_wire(case, Api::CopyFrame, Api::SharedFrame);
        if fec == FecMode::Off {
            assert!(out.tx_stats[0].pkts_rexmit > 50);
            assert_eq!(out.tx_stats[0].repairs_proactive_sent, 0);
        } else {
            assert!(out.tx_stats[0].repairs_proactive_sent > 200);
        }
    }
}

#[test]
fn shared_units_from_one_batch_buffer_match_copied_units() {
    for encrypted in [false, true] {
        let case = Case {
            encrypted,
            ..LOSSY_TIGHT
        };
        let out = assert_same_wire(case, Api::CopyUnits, Api::SharedUnits);
        assert!(out.tx_stats[1].pkts_rexmit > 50);
        assert!(out.tx_stats[1].repairs_proactive_sent > 50);
    }
    // Caller-fragmented units are the same stream as session-fragmented frames.
    let a = run(LOSSY_TIGHT, Api::CopyFrame);
    let b = run(LOSSY_TIGHT, Api::SharedUnits);
    assert!(a.wire == b.wire);
}

#[test]
fn a_frame_inside_a_larger_shared_buffer_matches_a_copied_frame() {
    let case = Case {
        encrypted: true,
        ..LOSSY_TIGHT
    };
    assert_same_wire(case, Api::CopyFrame, Api::SharedFrameRange);
}

#[test]
fn alternating_copied_and_shared_frames_match_across_many_ring_wraps() {
    for encrypted in [false, true] {
        // 256 slots against ~2,070 packets: the ring wraps eight times with
        // private and shared slots interleaved in the same 64-slot spans.
        let case = Case {
            name: "mixed APIs, small ring",
            encrypted,
            ring_slots: 256,
            ..LOSSY_TIGHT
        };
        let out = assert_same_wire(case, Api::CopyFrame, Api::MixedFrame);
        assert!(out.tx_stats[0].pkts_sent > 8 * 256);
        assert!(out.tx_stats[0].pkts_rexmit > 50);
    }
}

#[test]
fn path_duplicates_of_shared_frames_match_copied_frames() {
    for encrypted in [false, true] {
        let case = Case {
            name: "full duplicate over two paths",
            encrypted,
            dup_paths: true,
            ..LOSSY_TIGHT
        };
        let out = assert_same_wire(case, Api::CopyFrame, Api::SharedFrame);
        let w = &out.wire[0];
        // Both paths carried media.
        assert!(w.iter().any(|d| d.1 == 0) && w.iter().any(|d| d.1 == 1));
    }
}

#[test]
fn shared_sends_validate_their_arguments() {
    use wavey_rt_core::SendError;
    let mut s = Session::new(SessionConfig {
        ring_slots: 64,
        ..SessionConfig::default()
    });
    let h = SharedPayload::from_vec(vec![1u8; 4000]);
    assert_eq!(
        s.try_send_unit_shared(0, 0, 0, 1, Priority::Ref, &h, 3990..4001),
        Err(SendError::InvalidFragment)
    );
    #[allow(clippy::reversed_empty_ranges)]
    let inverted = 10..5;
    assert_eq!(
        s.try_send_unit_shared(0, 0, 0, 1, Priority::Ref, &h, inverted),
        Err(SendError::InvalidFragment)
    );
    assert_eq!(
        s.try_send_unit_shared(0, 0, 0, 1, Priority::Ref, &h, 0..1317),
        Err(SendError::TooLarge)
    );
    assert_eq!(
        s.try_send_unit_shared(0, 0, 1, 1, Priority::Ref, &h, 0..10),
        Err(SendError::InvalidFragment)
    );
    assert!(s.send_frame_shared_range(0, 0, Priority::Ref, &h, 0..4001).is_none());
    assert_eq!(h.handle_count(), 1, "rejected sends keep no reference");
    // A frame larger than the ring is refused whole.
    let big = SharedPayload::from_vec(vec![0u8; 64 * 1316]);
    assert!(s.send_frame_shared(0, 0, Priority::Ref, &big).is_none());
    assert_eq!(big.handle_count(), 1);
    // Accepted: one reference for the whole 4-fragment frame.
    assert_eq!(s.send_frame_shared(0, 1, Priority::Ref, &h), Some(4));
    assert_eq!(h.handle_count(), 2);
    assert_eq!(s.send_unit_shared(0, 2, 0, 1, Priority::Ref, &h, 5..6), Some(4));
    drop(s);
    assert_eq!(h.handle_count(), 1, "dropping the session releases its handles");
}
