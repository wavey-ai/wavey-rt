//! Fan-out cost per viewer-packet: copying API vs shared-payload API.
//!
//! One thread plays a fan-out shard: every batch of 16 x 1316-byte units is
//! queued to each of N viewer sessions, every viewer is flushed with
//! `poll_transmit`, and every viewer then acknowledges the batch (a crafted
//! cumulative ACK, as a healthy viewer would within one RTT).
//!
//! - `copy`:   `try_send_unit(&[u8])`, the payload is copied into each
//!   viewer's private slab.
//! - `shared`: `try_send_unit_shared(&SharedPayload, range)`, each viewer
//!   references the one batch buffer.
//!
//! ```text
//! cargo run --release -p wavey-rt-core --example fanout_probe            # 1, 512, 2048 viewers, clear + AES, 5 rounds
//! cargo run --release -p wavey-rt-core --example fanout_probe -- 7 4096  # 7 rounds, also 4096 viewers
//! ```
//!
//! `fanout_probe idle` times a sweep over fully acknowledged viewers: an idle
//! `poll_transmit` per viewer against the `has_tx_work` check that can skip it.
//!
//! Every (viewers, cipher, API) cell runs in its own process so RSS is clean,
//! and the two APIs alternate round by round so a busy machine hits both
//! alike. The table reports the minimum over the rounds with the maximum in
//! brackets.

use std::time::Instant;
use wavey_rt_core::crypto::SessionCrypto;
use wavey_rt_core::session::{FecMode, Session, SessionConfig, MAX_DATAGRAM_LEN};
use wavey_rt_core::wire::{CommonHeader, Feedback, PacketType, Priority, COMMON_HDR_LEN};
use wavey_rt_core::SharedPayload;

const UNITS: usize = 16;
const UNIT_LEN: usize = 1316;

fn rss_kb() -> u64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

/// One measurement: prints `enqueue_ns poll_ns ack_ns rss_idle_kb rss_steady_kb`.
fn child(n: usize, enc: bool, shared: bool) {
    let r0 = rss_kb();
    let mut sess = Vec::with_capacity(n);
    let mut rxc: Vec<Option<SessionCrypto>> = Vec::with_capacity(n);
    for k in 0..n {
        let (txc, rc) = if enc {
            let (a, b) = ([k as u8; 32], [(k >> 8) as u8 ^ 0x5A; 32]);
            (
                Some(SessionCrypto::from_keys(a, b)),
                Some(SessionCrypto::from_keys(b, a)),
            )
        } else {
            (None, None)
        };
        // The fan-out lab's viewer configuration.
        let mut cfg = SessionConfig::broadcast_video(120_000);
        cfg.local_conn_id = 10_000 + k as u32;
        cfg.peer_conn_id = 10_000 + k as u32;
        cfg.fec_mode = FecMode::Adaptive;
        cfg.ring_slots = 1024;
        cfg.max_bw_bps = 4_000_000_000;
        cfg.pacer_quantum_us = 2_000;
        cfg.crypto = txc;
        let mut s = Session::new(cfg);
        s.seed_rtt_us(30_000);
        sess.push(s);
        rxc.push(rc);
    }
    let r1 = rss_kb();
    let batches = (4_000_000 / (n * UNITS)).clamp(200, 20_000);
    let mut out = vec![0u8; 64 * MAX_DATAGRAM_LEN];
    let mut fb = [0u8; 128];
    let (mut t_enq, mut t_poll, mut t_ack) = (0u128, 0u128, 0u128);
    let mut now = 1_000u64;
    let mut pkts = 0u64;
    for b in 0..batches {
        // What ingest hands the shard: one contiguous batch of units. Building
        // it is the one copy both variants pay and is not timed.
        let mut batch = vec![0u8; UNITS * UNIT_LEN];
        for (i, x) in batch.iter_mut().enumerate() {
            *x = (i as u32).wrapping_mul(2_654_435_761).wrapping_add(b as u32) as u8;
        }
        let t = Instant::now();
        if shared {
            let handle = SharedPayload::from_vec(batch);
            for s in sess.iter_mut() {
                for f in 0..UNITS {
                    s.try_send_unit_shared(
                        now,
                        b as u32,
                        f as u16,
                        UNITS as u16,
                        Priority::Ref,
                        &handle,
                        f * UNIT_LEN..(f + 1) * UNIT_LEN,
                    )
                    .unwrap();
                }
            }
        } else {
            for s in sess.iter_mut() {
                for f in 0..UNITS {
                    s.try_send_unit(
                        now,
                        b as u32,
                        f as u16,
                        UNITS as u16,
                        Priority::Ref,
                        &batch[f * UNIT_LEN..(f + 1) * UNIT_LEN],
                    )
                    .unwrap();
                }
            }
        }
        t_enq += t.elapsed().as_nanos();

        let t = Instant::now();
        for s in sess.iter_mut() {
            let mut pos = 0;
            while let Some((_, w)) = s.poll_transmit(now, &mut out[pos..pos + MAX_DATAGRAM_LEN]) {
                pos += w;
                pkts += 1;
                if pos + MAX_DATAGRAM_LEN > out.len() {
                    pos = 0;
                }
            }
        }
        t_poll += t.elapsed().as_nanos();

        now += 8_000;
        let next_seq = ((b + 1) * UNITS) as u32;
        let fseq = b as u32 + 1;
        let t = Instant::now();
        for (k, s) in sess.iter_mut().enumerate() {
            let cid = 10_000 + k as u32;
            let blen = Feedback::encode_parts(
                next_seq,
                next_seq - 1,
                0,
                0,
                0,
                256,
                1000,
                &[],
                &mut fb[COMMON_HDR_LEN..],
            )
            .unwrap();
            CommonHeader {
                pkt_type: PacketType::Feedback,
                flags: 0,
                path_id: 0,
                payload_len: blen as u16,
                conn_id: cid,
                seq: fseq,
                timestamp_us: now as u32,
            }
            .encode(&mut fb);
            let mut len = COMMON_HDR_LEN + blen;
            if let Some(c) = &rxc[k] {
                let mut aad = [0u8; COMMON_HDR_LEN];
                aad.copy_from_slice(&fb[..COMMON_HDR_LEN]);
                let tag = c.encrypt_in_place(
                    cid,
                    fseq,
                    PacketType::Feedback as u8,
                    &aad,
                    &mut fb[COMMON_HDR_LEN..len],
                );
                fb[len..len + 16].copy_from_slice(&tag);
                len += 16;
            }
            assert!(s.on_datagram(now, &mut fb[..len]));
            // Drain the RTT-sync probe the ACK may have queued.
            while s.poll_transmit(now, &mut out[..MAX_DATAGRAM_LEN]).is_some() {}
        }
        t_ack += t.elapsed().as_nanos();
    }
    let r2 = rss_kb();
    let vp = (n * batches * UNITS) as f64;
    assert_eq!(pkts as f64, vp);
    println!(
        "{:.2} {:.2} {:.2} {} {}",
        t_enq as f64 / vp,
        t_poll as f64 / vp,
        t_ack as f64 / (n * batches) as f64,
        r1.saturating_sub(r0) / n as u64,
        r2.saturating_sub(r0) / n as u64,
    );
}

/// Sweep cost over idle (fully acknowledged) viewers, ns per viewer.
fn idle() {
    for n in [1usize, 512, 2048] {
        let mut sess: Vec<Session> = (0..n)
            .map(|k| {
                let mut cfg = SessionConfig::broadcast_video(120_000);
                cfg.local_conn_id = 10_000 + k as u32;
                cfg.peer_conn_id = 10_000 + k as u32;
                cfg.fec_mode = FecMode::Adaptive;
                cfg.ring_slots = 1024;
                cfg.max_bw_bps = 4_000_000_000;
                cfg.pacer_quantum_us = 2_000;
                let mut s = Session::new(cfg);
                s.seed_rtt_us(30_000);
                s
            })
            .collect();
        let mut out = [0u8; MAX_DATAGRAM_LEN];
        let mut fb = [0u8; 128];
        let now = 1_000u64;
        for (k, s) in sess.iter_mut().enumerate() {
            for f in 0..UNITS {
                s.try_send_unit(now, 0, f as u16, UNITS as u16, Priority::Ref, &[7u8; UNIT_LEN])
                    .unwrap();
            }
            while s.poll_transmit(now, &mut out).is_some() {}
            let blen = Feedback::encode_parts(
                UNITS as u32,
                UNITS as u32 - 1,
                0,
                0,
                0,
                256,
                1000,
                &[],
                &mut fb[COMMON_HDR_LEN..],
            )
            .unwrap();
            CommonHeader {
                pkt_type: PacketType::Feedback,
                flags: 0,
                path_id: 0,
                payload_len: blen as u16,
                conn_id: 10_000 + k as u32,
                seq: 1,
                timestamp_us: now as u32,
            }
            .encode(&mut fb);
            assert!(s.on_datagram(now + 8_000, &mut fb[..COMMON_HDR_LEN + blen]));
            while s.poll_transmit(now + 8_000, &mut out).is_some() {}
            assert!(!s.has_tx_work());
        }
        let sweeps = (2_000_000 / n).max(1_000);
        let (mut best_poll, mut best_gate) = (f64::MAX, f64::MAX);
        for round in 0..7u64 {
            let t0 = 20_000 + round * 1_000_000;
            let t = Instant::now();
            let mut some = 0usize;
            for i in 0..sweeps {
                for s in sess.iter_mut() {
                    some += s.poll_transmit(t0 + i as u64 * 2_000, &mut out).is_some() as usize;
                }
            }
            best_poll = best_poll.min(t.elapsed().as_nanos() as f64 / (sweeps * n) as f64);
            let t = Instant::now();
            for _ in 0..sweeps {
                for s in sess.iter() {
                    some += std::hint::black_box(s).has_tx_work() as usize;
                }
            }
            best_gate = best_gate.min(t.elapsed().as_nanos() as f64 / (sweeps * n) as f64);
            assert_eq!(some, 0);
        }
        println!(
            "idle sweep, {n:>5} viewers: poll_transmit {best_poll:6.2} ns/viewer, has_tx_work {best_gate:6.2} ns/viewer (min of 7)"
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("idle") {
        idle();
        return;
    }
    if args.get(1).map(String::as_str) == Some("child") {
        child(
            args[2].parse().unwrap(),
            args[3] == "aes",
            args[4] == "shared",
        );
        return;
    }
    let rounds: usize = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(5);
    let mut sizes = vec![1usize, 512, 2048];
    sizes.extend(args.iter().skip(2).filter_map(|a| a.parse::<usize>().ok()));
    let me = std::env::current_exe().unwrap();
    println!(
        "fan-out probe: {UNITS} x {UNIT_LEN} B units per batch, ring 1024, crafted ACK per batch, {rounds} interleaved rounds, min [max]"
    );
    println!(
        "{:>7} {:>5} {:>6} | {:>19} {:>19} {:>19} | {:>19} | {:>10}",
        "viewers",
        "",
        "api",
        "enqueue ns/pkt",
        "poll ns/pkt",
        "enqueue+poll",
        "ACK ns/viewer-batch",
        "RSS/viewer"
    );
    for &n in &sizes {
        for cipher in ["clear", "aes"] {
            // rows[api] = per-round [enq, poll, ack, rss_idle, rss_steady]
            let mut rows: [Vec<[f64; 5]>; 2] = [Vec::new(), Vec::new()];
            for _ in 0..rounds {
                for (i, api) in ["copy", "shared"].iter().enumerate() {
                    let o = std::process::Command::new(&me)
                        .args(["child", &n.to_string(), cipher, api])
                        .output()
                        .unwrap();
                    let v: Vec<f64> = String::from_utf8_lossy(&o.stdout)
                        .split_whitespace()
                        .filter_map(|x| x.parse().ok())
                        .collect();
                    if v.len() == 5 {
                        rows[i].push([v[0], v[1], v[2], v[3], v[4]]);
                    }
                }
            }
            let mut totals = [0.0f64; 2];
            for (i, api) in ["copy", "shared"].iter().enumerate() {
                let r = &rows[i];
                if r.is_empty() {
                    continue;
                }
                let stat = |f: &dyn Fn(&[f64; 5]) -> f64| {
                    let lo = r.iter().map(f).fold(f64::MAX, f64::min);
                    let hi = r.iter().map(f).fold(0.0, f64::max);
                    (lo, hi)
                };
                let (e, p, t, a) = (
                    stat(&|x| x[0]),
                    stat(&|x| x[1]),
                    stat(&|x| x[0] + x[1]),
                    stat(&|x| x[2]),
                );
                totals[i] = t.0;
                println!(
                    "{:>7} {:>5} {:>6} | {:>8.1} [{:>8.1}] {:>8.1} [{:>8.1}] {:>8.1} [{:>8.1}] | {:>8.1} [{:>8.1}] | {:>7.0} KB",
                    n, cipher, api, e.0, e.1, p.0, p.1, t.0, t.1, a.0, a.1, stat(&|x| x[4]).0,
                );
            }
            if totals[0] > 0.0 && totals[1] > 0.0 {
                println!(
                    "{:>7} {:>5} {:>6} | enqueue+poll {:+.0}% ({:.1} -> {:.1} ns per viewer-packet)",
                    n,
                    cipher,
                    "",
                    (totals[1] / totals[0] - 1.0) * 100.0,
                    totals[0],
                    totals[1]
                );
            }
        }
    }
}
