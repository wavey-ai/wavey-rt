//! Receive cost against the number of sessions.
//!
//! One thread takes the same stream into `SESSIONS` receive sessions the way
//! an engine does: a batch of datagrams for different sessions goes through
//! `on_datagram`, then each of those sessions gets its timer, delivery, sends
//! and next deadline. The sessions are visited in a fixed random order, so
//! what grows with their number is the cost of finding a session's state cold.
//!
//! ```text
//! SESSIONS=2048 cargo run --release -p wavey-rt-core --example rx_scale
//!   SESSIONS=n   receive sessions (128)
//!   PAY=n        payload bytes per datagram (100)
//!   FRAGS=n      datagrams per frame (1)
//!   IV=us        time between datagrams of one session (5,000)
//!   LAT=ms       latency (120)              RING=n   ring slots (16,384)
//!   MODE=t|i|a   Tsbpd, Immediate or Auto delivery (t)
//!   LOSS=ppm     datagrams lost (0); each comes back `RTT` later (RTT=ms, 30)
//!   ENC=1        AES-GCM
//!   WARM=n       datagrams per session before measuring (0: from the first)
//!   MEAS=n       datagrams per session measured (512)
//!   BATCH=n      datagrams per receive batch (64)
//!   PREALLOC=1   call prealloc_rx
//!   PF1=k PF2=j  call prefetch_rx for the session k datagrams ahead, and
//!                prefetch_rx_buffers for the one j ahead (0: off)
//!   COPY=1       copy each delivered payload, as a socket or a decoder's
//!                input does, instead of reading its first and last byte
//!   PHASE=1      time on_datagram and the session turn apart
//!   PERF_CTL=fifo PERF_ACK=fifo   bracket the measured part for
//!                `perf stat -D -1 --control fifo:ctl,ack`
//! ```
//!
//! Page faults and resident memory come from `/proc` (0 elsewhere).

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::time::Instant;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, PacketType, SourceHeader, MEDIA_HDR_LEN};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, Session, SessionConfig, SessionCrypto};

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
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
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Minor page faults and resident KiB of this process.
fn proc_mem() -> (u64, u64) {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let minflt = stat
        .rsplit(')')
        .next()
        .and_then(|s| s.split_whitespace().nth(7))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let rss = status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    (minflt, rss)
}

struct Perf(Option<(std::fs::File, std::fs::File)>);
impl Perf {
    fn open() -> Self {
        let (Ok(ctl), Ok(ack)) = (std::env::var("PERF_CTL"), std::env::var("PERF_ACK")) else {
            return Self(None);
        };
        let ctl = std::fs::OpenOptions::new().write(true).open(ctl).unwrap();
        let ack = std::fs::File::open(ack).unwrap();
        Self(Some((ctl, ack)))
    }
    fn send(&mut self, cmd: &[u8]) {
        if let Some((ctl, ack)) = &mut self.0 {
            ctl.write_all(cmd).unwrap();
            let mut b = [0u8; 5];
            ack.read_exact(&mut b).unwrap();
        }
    }
}

fn main() {
    let n: usize = env("SESSIONS", 128);
    let pay: usize = env("PAY", 100);
    let frags: u16 = env("FRAGS", 1);
    let iv: u64 = env("IV", 5_000);
    let lat_ms: u64 = env("LAT", 120);
    let ring: usize = env("RING", 16_384);
    let loss: u64 = env("LOSS", 0);
    let rtt_us: u64 = env::<u64>("RTT", 30) * 1_000;
    let warm: usize = env("WARM", 0);
    let meas: usize = env("MEAS", 512);
    let batch: usize = env("BATCH", 64usize).clamp(1, 1024);
    let phase = env("PHASE", 0) == 1;
    let copy = env("COPY", 0) == 1;
    let mut sink = vec![0u8; MAX_DATAGRAM_LEN];
    let mode = match std::env::var("MODE").as_deref() {
        Ok("i") => DeliveryMode::Immediate,
        Ok("a") => DeliveryMode::Auto,
        _ => DeliveryMode::Tsbpd,
    };
    let (ka, kb) = ([0x11u8; 32], [0x22u8; 32]);
    let enc = env("ENC", 0) == 1;
    let tx_crypto = enc.then(|| SessionCrypto::from_keys(ka, kb));

    // The stream: (arrival, offset, length), in arrival order.
    let total = warm + meas;
    let mut rng = Rng(0x5EED);
    let mut evs: Vec<(u64, u32, bool)> = Vec::with_capacity(total + total / 8);
    let mut seq = 0u32;
    while evs.len() < total {
        let at = 1_000 + u64::from(seq) * iv;
        if rng.below(1_000_000) >= loss {
            evs.push((at, seq, false));
        } else if rng.below(1_000_000) >= loss {
            evs.push((at + rtt_us + iv, seq, true));
        }
        seq += 1;
    }
    evs.sort_by_key(|e| (e.0, e.1));
    let mut bytes: Vec<u8> = Vec::new();
    let mut trace: Vec<(u64, usize, usize)> = Vec::with_capacity(evs.len());
    let body: Vec<u8> = (0..pay).map(|i| (i * 37 % 251) as u8).collect();
    for &(at, seq, rexmit) in &evs {
        let mut d = vec![0u8; MEDIA_HDR_LEN];
        SourceHeader {
            common: CommonHeader {
                pkt_type: PacketType::SourceData,
                flags: Priority::Ref.to_flags(false),
                path_id: 0,
                payload_len: pay as u16,
                conn_id: 2,
                seq,
                timestamp_us: (u64::from(seq) * iv) as u32,
            },
            frame_id: seq / u32::from(frags),
            frag_idx: (seq % u32::from(frags)) as u16,
            frag_count: frags,
        }
        .encode(&mut d)
        .unwrap();
        d.extend_from_slice(&body);
        if let Some(c) = &tx_crypto {
            let aad: [u8; MEDIA_HDR_LEN] = d[..MEDIA_HDR_LEN].try_into().unwrap();
            let tag = c.encrypt_in_place(
                2,
                seq,
                PacketType::SourceData as u8,
                &aad,
                &mut d[MEDIA_HDR_LEN..],
            );
            d.extend_from_slice(&tag);
        }
        d[0] |= u8::from(rexmit);
        trace.push((at, bytes.len(), d.len()));
        bytes.extend_from_slice(&d);
    }

    let peer: SocketAddr = "10.0.0.2:5000".parse().unwrap();
    let mut order: Vec<u32> = (0..n as u32).collect();
    for i in (1..n).rev() {
        order.swap(i, rng.below(i as u64 + 1) as usize);
    }
    let mut bufs = vec![0u8; batch * 2048];
    let mut out = vec![0u8; MAX_DATAGRAM_LEN];
    let mut perf = Perf::open();
    let (pf1, pf2) = (env("PF1", 0usize), env("PF2", 0usize));

    let (_, rss0) = proc_mem();
    // Boxed, as the engine holds them.
    let mut ss: Vec<Box<Session>> = (0..n)
        .map(|_| {
            let mut s = Box::new(Session::new(SessionConfig {
                local_conn_id: 2,
                peer_conn_id: 1,
                latency_us: lat_ms * 1_000,
                ring_slots: ring,
                delivery_mode: mode,
                fec_mode: FecMode::Adaptive,
                crypto: enc.then(|| SessionCrypto::from_keys(kb, ka)),
                ..SessionConfig::default()
            }));
            s.paths_mut().add_or_update(0, peer, 0);
            s.warm_up();
            s.seed_rtt_us(rtt_us);
            if env("PREALLOC", 0) == 1 {
                s.prealloc_rx();
            }
            s
        })
        .collect();
    let (_, rss_new) = proc_mem();

    let (mut delivered, mut sum, mut sent) = (0u64, 0u64, 0u64);
    let (mut t_rx, mut t_turn) = (0u64, 0u64);
    let (mut flt0, mut rss_warm) = (0, 0);
    let mut t0 = Instant::now();
    for (i, &(now, off, len)) in trace.iter().enumerate() {
        if i == warm {
            (flt0, rss_warm) = proc_mem();
            (t_rx, t_turn) = (0, 0);
            perf.send(b"enable\n");
            t0 = Instant::now();
        }
        let d = &bytes[off..off + len];
        for group in order.chunks(batch) {
            for b in bufs.chunks_exact_mut(2048).take(group.len()) {
                b[..len].copy_from_slice(d);
            }
            let a = phase.then(Instant::now);
            for (i, (&s, b)) in group.iter().zip(bufs.chunks_exact_mut(2048)).enumerate() {
                if pf1 > 0 {
                    if let Some(&next) = group.get(i + pf1) {
                        ss[next as usize].prefetch_rx();
                    }
                }
                if pf2 > 0 {
                    if let Some(&next) = group.get(i + pf2) {
                        ss[next as usize].prefetch_rx_buffers();
                    }
                }
                let s = &mut ss[s as usize];
                let from = std::hint::black_box(peer);
                if s.paths_mut().peer_of(0) == Some(from) && s.on_datagram(now, &mut b[..len]) {
                    s.paths_mut().on_rx(0, from, now);
                }
            }
            let b = phase.then(Instant::now);
            for &s in group {
                let s = &mut ss[s as usize];
                s.on_timer(now);
                while let Some(x) = s.recv_packet_with(now, |m, d| {
                    if copy {
                        std::hint::black_box(&mut sink[..d.len()]).copy_from_slice(d);
                        return u64::from(m.frame_id);
                    }
                    u64::from(m.frame_id) + u64::from(d[0]) + u64::from(d[d.len() - 1])
                }) {
                    delivered += 1;
                    sum = sum.wrapping_add(x);
                }
                while s.poll_transmit(now, &mut out).is_some() {
                    sent += 1;
                }
                sum = sum.wrapping_add(s.next_timeout_us(now).unwrap_or(0));
            }
            if let (Some(a), Some(b)) = (a, b) {
                t_rx += (b - a).as_nanos() as u64;
                t_turn += b.elapsed().as_nanos() as u64;
            }
        }
    }
    let ns = t0.elapsed().as_nanos() as u64;
    perf.send(b"disable\n");
    let (flt1, rss1) = proc_mem();
    std::hint::black_box(sum);
    let dgrams = ((trace.len() - warm) * n) as f64;
    let per = |a: u64, b: u64| a.saturating_sub(b) as f64 / n as f64;
    print!(
        "sessions={n} pay={pay} ring={ring} warm={warm} dgrams={dgrams} delivered={delivered} sent={sent} sum={sum:x} | faults/dgram={:.4} | KiB/session new={:.1} warm={:.1} end={:.1} | indicative ns/dgram={:.1}",
        (flt1 - flt0) as f64 / dgrams,
        per(rss_new, rss0),
        per(rss_warm, rss0),
        per(rss1, rss0),
        ns as f64 / dgrams,
    );
    if phase {
        print!(
            " (on_datagram {:.1}, turn {:.1})",
            t_rx as f64 / dgrams,
            t_turn as f64 / dgrams
        );
    }
    println!();
}
