//! Throughput benchmarks for `wavey-rt-core`:
//! - SIMD GF(2^8) `mul_add` (Gbit/s per core)
//! - Sliding-window RLNC encode + decode (1-loss fast path & 8-packet burst)
//! - Full `Session` clear & AES-256-GCM data path (ns/packet & Gbit/s per core)
//!
//! Each figure is one timed loop. On a shared machine a single run is noisy, so
//! `WAVEY_BENCH_REPEAT=N` times every loop N times and reports the fastest run
//! (the least disturbed one), with the median and slowest appended. The default
//! is one run and the same lines as before.

use std::hint::black_box;
use std::time::{Duration, Instant};
use wavey_rt_core::fec::{encode_repair, FecDecoder, SourceMeta, MAX_SYMBOL_LEN};
use wavey_rt_core::gf256;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{EphemeralKeypair, FecMode, Priority, Session, SessionConfig};

/// Runs of each timed loop: `WAVEY_BENCH_REPEAT`, default 1.
fn bench_repeat() -> usize {
    match std::env::var("WAVEY_BENCH_REPEAT") {
        Ok(v) => match v.trim().parse::<usize>() {
            Ok(n) if n >= 1 => n,
            _ => panic!("WAVEY_BENCH_REPEAT={v}: expected an integer >= 1"),
        },
        Err(_) => 1,
    }
}

/// Calls `run` (which returns the duration of its timed loop) `reps` times.
/// Returns the fastest run and, when `reps > 1`, a suffix for the report line
/// giving the median and slowest run as multiples of the fastest.
fn fastest_of(reps: usize, mut run: impl FnMut() -> Duration) -> (Duration, String) {
    assert!(reps >= 1);
    let mut runs: Vec<Duration> = (0..reps).map(|_| run()).collect();
    runs.sort_unstable();
    let fastest = runs[0];
    let suffix = if reps == 1 {
        String::new()
    } else {
        let rel = |d: Duration| d.as_secs_f64() / fastest.as_secs_f64().max(1e-12);
        format!(
            "   [fastest of {reps}; median x{:.2}, slowest x{:.2}]",
            rel(runs[reps / 2]),
            rel(runs[reps - 1])
        )
    };
    (fastest, suffix)
}

#[test]
fn fastest_of_reports_the_minimum_and_the_spread() {
    let mut calls = 0;
    let (d, suffix) = fastest_of(1, || {
        calls += 1;
        Duration::from_millis(7)
    });
    assert_eq!((d, suffix.as_str(), calls), (Duration::from_millis(7), "", 1));

    let mut samples = [30u64, 10, 20, 40, 25].into_iter();
    let (d, suffix) = fastest_of(5, || Duration::from_millis(samples.next().unwrap()));
    assert_eq!(d, Duration::from_millis(10));
    assert_eq!(suffix, "   [fastest of 5; median x2.50, slowest x4.00]");
    assert!(samples.next().is_none());
}

#[test]
fn bench_gf256_and_fec_and_datapath() {
    let reps = bench_repeat();
    // Applies `WAVEY_RT_GF256`, which the kernels do not read.
    let _ = gf256::level();

    // 1. SIMD GF(2^8) mul_add throughput over 1316-byte video packets.
    let src = vec![0xABu8; 1316];
    let mut dst = vec![0x55u8; 1316];
    let iters = 200_000u64;
    let (dt, spread) = fastest_of(reps, || {
        let t0 = Instant::now();
        for i in 0..iters {
            let c = ((i % 253) + 2) as u8;
            gf256::mul_add(&mut dst, &src, c);
        }
        let dt = t0.elapsed();
        black_box(&dst);
        dt
    });
    let gbps = (iters as f64 * 1316.0 * 8.0) / dt.as_secs_f64() / 1e9;
    let ns_op = dt.as_nanos() as f64 / iters as f64;
    println!(
        "GF(256) SIMD mul_add (1316 B):         {ns_op:>6.1} ns/pkt   {gbps:>6.2} Gbit/s per core{spread}"
    );

    // 2. Sliding-window RLNC encode_repair (W=32) + single-loss decode.
    let pkts: Vec<(SourceMeta, Vec<u8>)> = (0..32)
        .map(|i| {
            (
                SourceMeta {
                    payload_len: 1316,
                    frame_id: 1,
                    frag_idx: i as u16,
                    frag_count: 32,
                    timestamp_us: i as u32 * 100,
                    flags: Priority::Ref.to_flags(false),
                },
                vec![(i * 17 + 3) as u8; 1316],
            )
        })
        .collect();
    let mut sym = [0u8; MAX_SYMBOL_LEN];
    let enc_iters = 10_000u64;
    let (dt1, spread) = fastest_of(reps, || {
        let t1 = Instant::now();
        for i in 0..enc_iters {
            let n = encode_repair(
                0,
                32,
                (i as u16).wrapping_add(1),
                |s| pkts.get(s as usize).map(|(m, p)| (*m, p.as_slice())),
                &mut sym,
            )
            .unwrap();
            black_box(n);
        }
        t1.elapsed()
    });
    let enc_us = dt1.as_nanos() as f64 / enc_iters as f64 / 1000.0;
    // At 5% FEC (1 repair per 20 source packets), amortized cost per source pkt:
    let amort_ns = (dt1.as_nanos() as f64 / enc_iters as f64) / 20.0;
    let equiv_gbps = (1316.0 * 8.0) / amort_ns;
    println!(
        "RLNC encode_repair (W=32, 1316 B):     {enc_us:>6.2} µs/sym   ({amort_ns:>5.1} ns/src pkt @ 5% FEC = {equiv_gbps:>6.1} Gbit/s){spread}"
    );

    let mut dec = FecDecoder::new();
    dec.warm_up();
    let sym_len = encode_repair(
        0,
        32,
        7,
        |s| pkts.get(s as usize).map(|(m, p)| (*m, p.as_slice())),
        &mut sym,
    )
    .unwrap();
    let (dt2, spread) = fastest_of(reps, || {
        let t2 = Instant::now();
        for _ in 0..enc_iters {
            let r = dec.on_repair(
                0,
                32,
                7,
                &sym[..sym_len],
                |s| {
                    if s == 15 {
                        None
                    } else {
                        pkts.get(s as usize).map(|(m, p)| (*m, p.as_slice()))
                    }
                },
                |_| false,
                |_, _, p| {
                    black_box(p.len());
                },
            );
            assert_eq!(r, 1);
        }
        t2.elapsed()
    });
    let dec_us = dt2.as_nanos() as f64 / enc_iters as f64 / 1000.0;
    println!("RLNC decode 1-loss fast path (W=32):   {dec_us:>6.2} µs/pkt{spread}");

    // 3. Full Session TX + RX (clear & AES-256-GCM, zero-copy recv_packet_with).
    for enc in [false, true] {
        let n_pkts = 100_000u64;
        // Fresh sessions for every run (set up outside the timed loop).
        let (dt_dp, spread) = fastest_of(reps, || {
            let (tx_c, rx_c) = if enc {
                let a = EphemeralKeypair::generate();
                let b = EphemeralKeypair::generate();
                (
                    Some(a.derive_session(&b.public_bytes(), Some(b"k"), true)),
                    Some(b.derive_session(&a.public_bytes(), Some(b"k"), false)),
                )
            } else {
                (None, None)
            };
            let mut tx = Session::new(SessionConfig {
                local_conn_id: 1,
                peer_conn_id: 2,
                latency_us: 0,
                max_bw_bps: 0,
                fec_mode: FecMode::Off,
                crypto: tx_c,
                ..SessionConfig::default()
            });
            let mut rx = Session::new(SessionConfig {
                local_conn_id: 2,
                peer_conn_id: 1,
                latency_us: 0,
                max_bw_bps: 0,
                fec_mode: FecMode::Off,
                crypto: rx_c,
                ..SessionConfig::default()
            });
            tx.warm_up();
            rx.warm_up();

            let payload = [0x47u8; 1316];
            let mut dgram = [0u8; MAX_DATAGRAM_LEN];
            let t_dp = Instant::now();
            let mut delivered = 0u64;
            for i in 0..n_pkts {
                let now = i * 10;
                tx.send_unit(
                    now,
                    (i / 32) as u32,
                    (i % 32) as u16,
                    32,
                    Priority::Ref,
                    &payload,
                )
                .unwrap();
                let (_, wlen) = tx.poll_transmit(now, &mut dgram).unwrap();
                assert!(rx.on_datagram(now, &mut dgram[..wlen]));
                if rx
                    .recv_packet_with(now, |m, p| m.len + p[0] as usize)
                    .is_some()
                {
                    delivered += 1;
                }
                if i % 64 == 63 {
                    while let Some((_, flen)) = rx.poll_transmit(now, &mut dgram) {
                        tx.on_datagram(now, &mut dgram[..flen]);
                    }
                }
            }
            let dt_dp = t_dp.elapsed();
            assert_eq!(delivered, n_pkts);
            dt_dp
        });
        let ns_pkt = dt_dp.as_nanos() as f64 / n_pkts as f64;
        let dp_gbps = (n_pkts as f64 * 1316.0 * 8.0) / dt_dp.as_secs_f64() / 1e9;
        let tag = if enc { "AES-256-GCM" } else { "clear      " };
        println!(
            "Session end-to-end TX+RX ({tag}): {ns_pkt:>6.1} ns/pkt   {dp_gbps:>6.2} Gbit/s per core{spread}"
        );
    }
}
