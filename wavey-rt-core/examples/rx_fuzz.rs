//! Differential fuzzer of the receive path: the same source, built in two
//! trees, must print the same lines.
//!
//! Each seed draws a configuration (ring, latency, delivery mode, FEC,
//! encryption, starting sequence next to the 32-bit wrap) and a network (loss
//! in bursts, reordering, duplicates, outages, corruption, forged headers,
//! late timers), runs a sender and a receiver over it for a few simulated
//! seconds and prints one line: a hash over every datagram either side sends,
//! every delivery with its bytes, every `next_timeout_us` answer and the final
//! statistics, and some counts. Up to three more receivers of other shapes
//! live on the same thread and take copies of the same datagrams, so storage
//! passes from session to session; now and then one is closed on another
//! thread and a new one takes its place.
//!
//! ```text
//! cargo build --release -p wavey-rt-core --example rx_fuzz   # in both trees
//! for p in mixed holes full fec credit audio; do
//!   diff <($A/rx_fuzz 0 2000 $p) <($B/rx_fuzz 0 2000 $p) && echo "$p same"
//! done
//!
//! rx_fuzz [from [to [profile]]]     seeds from..to (0 100 mixed)
//!   NOFORGE=1   no forged and no corrupted datagrams
//!   ALONE=1     no other receivers on the thread
//!   SECS=n      simulated seconds of sending (3)
//!   V=1         print each configuration, and panics with their backtrace
//!   TRACE=1     print every value that is hashed (to find where two differ)
//! ```
//!
//! A panic is reported as the seed's line instead of ending the run. In
//! cleartext a forged or corrupted sequence number can pull the receive window
//! half the number space away, which shows as `drop=` of about 2^31.

use std::collections::BinaryHeap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, PacketType, COMMON_HDR_LEN, MEDIA_HDR_LEN};
use wavey_rt_core::{
    DeliveredPacket, DeliveryMode, FecMode, Priority, Session, SessionConfig, SessionCrypto,
};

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
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
    fn chance(&mut self, ppm: u64) -> bool {
        self.below(1_000_000) < ppm
    }
    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len() as u64) as usize]
    }
}

static TRACE: AtomicBool = AtomicBool::new(false);

struct Hasher(u64);

impl Hasher {
    fn mix(&mut self, v: u64) {
        if TRACE.load(Relaxed) {
            println!("m {v:x}");
        }
        self.0 = (self.0 ^ v).wrapping_mul(0x0000_0100_0000_01b3);
        self.0 ^= self.0 >> 29;
    }
    fn mix_bytes(&mut self, data: &[u8]) {
        self.mix(data.len() as u64);
        for ch in data.chunks(8) {
            let mut b = [0u8; 8];
            b[..ch.len()].copy_from_slice(ch);
            self.mix(u64::from_le_bytes(b));
        }
    }
}

#[derive(Eq, PartialEq)]
struct InFlight {
    arrive_us: u64,
    order: u64,
    to_rx: bool,
    data: Vec<u8>,
}
impl Ord for InFlight {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        o.arrive_us
            .cmp(&self.arrive_us)
            .then_with(|| o.order.cmp(&self.order))
    }
}
impl PartialOrd for InFlight {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}
fn put32(b: &mut [u8], v: u32) {
    b[..4].copy_from_slice(&v.to_be_bytes());
}

/// Shifts sequence numbers of a sender->receiver datagram by `off`.
fn shift_fwd(d: &mut [u8], off: u32) {
    if off == 0 {
        return;
    }
    let Some(c) = CommonHeader::decode(d) else {
        return;
    };
    match c.pkt_type {
        PacketType::SourceData => {
            let v = be32(&d[8..12]).wrapping_add(off);
            put32(&mut d[8..12], v);
        }
        PacketType::CodedRepair if d.len() >= MEDIA_HDR_LEN => {
            let v = be32(&d[16..20]).wrapping_add(off);
            put32(&mut d[16..20], v);
        }
        _ => {}
    }
}

/// Shifts sequence numbers of a receiver->sender feedback back by `off`.
fn shift_rev(d: &mut [u8], off: u32) {
    if off == 0 {
        return;
    }
    let Some(c) = CommonHeader::decode(d) else {
        return;
    };
    if c.pkt_type != PacketType::Feedback {
        return;
    }
    let body = &mut d[COMMON_HDR_LEN..];
    if body.len() < 28 {
        return;
    }
    let v = be32(&body[0..4]).wrapping_sub(off);
    put32(&mut body[0..4], v);
    let v = be32(&body[4..8]).wrapping_sub(off);
    put32(&mut body[4..8], v);
    let mut o = 28;
    while o + 8 <= body.len() {
        let lo = be32(&body[o..o + 4]).wrapping_sub(off);
        let hi = be32(&body[o + 4..o + 8]).wrapping_sub(off);
        put32(&mut body[o..o + 4], lo);
        put32(&mut body[o + 4..o + 8], hi);
        o += 8;
    }
}

#[derive(Debug, Clone)]
struct Case {
    ring: usize,
    latency_ms: u64,
    rtt_ms: u64,
    mode: DeliveryMode,
    fec: FecMode,
    fec_window: u16,
    enc: bool,
    seq_off: u32,
    loss_ppm: u64,
    rev_loss_ppm: u64,
    burst_stay_ppm: u64,
    dup_ppm: u64,
    jitter_us: u64,
    corrupt_ppm: u64,
    forge_ppm: u64,
    outage_ppm: u64,
    outage_max_ms: u64,
    max_frags: u64,
    frame_iv_us: u64,
    pause_ppm: u64,
    late_timer_us: u64,
    secs: u64,
    max_payload: usize,
    batch: usize,
    seed_rtt: bool,
    multipath: bool,
    /// Other receivers on the thread.
    others: usize,
    prealloc: bool,
    warm_up: bool,
}

fn make_case(seed: u64, profile: &str) -> Case {
    let mut r = Rng(seed.wrapping_mul(0x1234_5678_9abc_def1) ^ 0x55aa);
    let enc = r.chance(300_000);
    let wrap = !enc && r.chance(450_000);
    let ring = r.pick(&[64usize, 64, 128, 256, 512, 1024, 4096, 16384]);
    let latency_ms = r.pick(&[2u64, 5, 10, 20, 40, 80, 120, 250, 600]);
    let rtt_ms = r.pick(&[0u64, 1, 2, 5, 10, 20, 30, 60, 120, 250]);
    let mut c = Case {
        ring,
        latency_ms,
        rtt_ms,
        mode: r.pick(&[
            DeliveryMode::Tsbpd,
            DeliveryMode::Tsbpd,
            DeliveryMode::Immediate,
            DeliveryMode::Auto,
        ]),
        fec: r.pick(&[
            FecMode::Adaptive,
            FecMode::Adaptive,
            FecMode::Off,
            FecMode::FixedPpm(100_000),
            FecMode::FixedPpm(400_000),
        ]),
        fec_window: r.pick(&[4u16, 8, 16, 32, 64]),
        enc,
        seq_off: if wrap {
            // Start shortly before the 32-bit wrap (and near ring-index wrap).
            0u32.wrapping_sub(r.below(3_000) as u32 + 1)
        } else if !enc && r.chance(200_000) {
            r.next() as u32
        } else {
            0
        },
        loss_ppm: r.pick(&[0u64, 5_000, 20_000, 50_000, 100_000, 250_000, 450_000]),
        rev_loss_ppm: r.pick(&[0u64, 0, 20_000, 100_000, 400_000]),
        burst_stay_ppm: r.pick(&[0u64, 0, 300_000, 700_000, 920_000]),
        dup_ppm: r.pick(&[0u64, 0, 10_000, 100_000]),
        jitter_us: r.pick(&[0u64, 0, 300, 3_000, 15_000, 60_000, 300_000]),
        corrupt_ppm: r.pick(&[0u64, 0, 2_000, 30_000]),
        forge_ppm: r.pick(&[0u64, 0, 5_000, 50_000]),
        outage_ppm: r.pick(&[0u64, 0, 300, 3_000]),
        outage_max_ms: r.pick(&[20u64, 200, 1_500, 6_000]),
        max_frags: r.pick(&[1u64, 2, 6, 30, 90]),
        frame_iv_us: r.pick(&[500u64, 2_000, 10_000, 41_667]),
        pause_ppm: r.pick(&[0u64, 0, 5_000, 40_000]),
        late_timer_us: r.pick(&[0u64, 0, 0, 200, 3_000, 25_000]),
        secs: 3,
        max_payload: r.pick(&[1316usize, 1316, 1316, 1, 7, 200, 1400]),
        batch: r.pick(&[0usize, 0, 1, 3, 64, usize::MAX]),
        seed_rtt: r.chance(700_000),
        multipath: !enc && r.chance(200_000),
        others: r.pick(&[0usize, 1, 2, 3]),
        prealloc: r.chance(250_000),
        warm_up: r.chance(500_000),
    };
    match profile {
        // Many holes outstanding: big ring, high loss, long latency.
        "holes" => {
            c.ring = r.pick(&[4096usize, 16384, 32768]);
            c.latency_ms = r.pick(&[250u64, 600, 1_500]);
            c.rtt_ms = r.pick(&[30u64, 120, 250]);
            c.loss_ppm = r.pick(&[50_000u64, 100_000, 250_000, 450_000]);
            c.max_frags = r.pick(&[30u64, 90, 200]);
            c.frame_iv_us = r.pick(&[2_000u64, 10_000]);
            c.max_payload = 1316;
            c.outage_ppm = r.pick(&[0u64, 300]);
        }
        // Small ring kept full; window retire and out-of-window paths.
        "full" => {
            c.ring = r.pick(&[64usize, 128, 256]);
            c.latency_ms = r.pick(&[120u64, 600, 2_000]);
            c.max_frags = r.pick(&[6u64, 30, 90]);
            c.frame_iv_us = r.pick(&[500u64, 2_000]);
            c.outage_ppm = r.pick(&[300u64, 3_000, 10_000]);
        }
        "fec" => {
            c.fec = r.pick(&[
                FecMode::Adaptive,
                FecMode::FixedPpm(100_000),
                FecMode::FixedPpm(400_000),
                FecMode::FixedPpm(1_000_000),
            ]);
            c.loss_ppm = r.pick(&[20_000u64, 50_000, 100_000, 250_000]);
            c.jitter_us = r.pick(&[0u64, 300, 3_000, 15_000]);
            c.max_payload = r.pick(&[1316usize, 200]);
            c.latency_ms = r.pick(&[5u64, 10, 20, 40, 80]);
        }
        // Late originals after FEC recovery, on rings small enough to lap.
        "credit" => {
            c.fec = r.pick(&[FecMode::FixedPpm(200_000), FecMode::FixedPpm(400_000)]);
            c.fec_window = r.pick(&[4u16, 8, 32, 64]);
            c.loss_ppm = r.pick(&[5_000u64, 20_000, 50_000]);
            c.jitter_us = r.pick(&[3_000u64, 15_000, 60_000, 300_000]);
            c.ring = r.pick(&[64usize, 128, 256, 1024]);
            c.mode = r.pick(&[
                DeliveryMode::Immediate,
                DeliveryMode::Tsbpd,
                DeliveryMode::Auto,
            ]);
            c.latency_ms = r.pick(&[5u64, 20, 80]);
            c.max_frags = r.pick(&[2u64, 6, 30]);
            c.frame_iv_us = r.pick(&[500u64, 2_000, 10_000]);
            c.max_payload = r.pick(&[1316usize, 200]);
        }
        // Low-rate audio and telemetry: small packets, long keep.
        "audio" => {
            c.max_frags = 1;
            c.max_payload = r.pick(&[1usize, 60, 64, 65, 100, 128, 160]);
            c.frame_iv_us = r.pick(&[500u64, 1_250, 2_500]);
            c.ring = r.pick(&[256usize, 1024, 4096]);
        }
        "" | "mixed" => {}
        p => panic!("no profile {p}"),
    }
    if std::env::var("NOFORGE").is_ok() {
        c.forge_ppm = 0;
        c.corrupt_ppm = 0;
    }
    if std::env::var("ALONE").is_ok() {
        c.others = 0;
    }
    if let Ok(v) = std::env::var("SECS") {
        c.secs = v.parse().unwrap();
    }
    c
}

/// Receivers that share the thread, and its storage, with the one under test.
struct Others {
    r: Rng,
    cfg: SessionConfig,
    live: Vec<Session>,
    want: usize,
}

impl Others {
    fn session(&mut self, seq: u32) -> Session {
        let mut cfg = self.cfg.clone();
        cfg.ring_slots = self.r.pick(&[64usize, 256, 1024, 16_384]);
        cfg.latency_us = self.r.pick(&[2_000u64, 20_000, 120_000, 600_000]);
        cfg.fec_window = self.r.pick(&[4u16, 16, 64]);
        let mut s = Session::new(cfg);
        if self.r.chance(250_000) {
            s.prealloc_rx();
        }
        s.start_receiver_at(seq);
        s
    }

    /// Each takes a copy of `d` or loses it; `seq` is where a new one joins.
    fn on_datagram(&mut self, now: u64, d: &[u8], seq: u32, h: &mut Hasher) {
        while self.live.len() < self.want {
            let s = self.session(seq);
            self.live.push(s);
        }
        for s in &mut self.live {
            if self.r.chance(950_000) {
                h.mix(0x80 + u64::from(s.on_datagram(now, &mut d.to_vec())));
            }
        }
        if self.want > 0 && self.r.chance(2_000) {
            let i = self.r.below(self.want as u64) as usize;
            let new = self.session(seq);
            let old = std::mem::replace(&mut self.live[i], new);
            if self.r.chance(500_000) {
                std::thread::spawn(move || drop(old)).join().unwrap();
            }
        }
    }

    fn turn(&mut self, now: u64, buf: &mut [u8], h: &mut Hasher) {
        for s in &mut self.live {
            s.on_timer(now);
            while s
                .recv_packet_with(now, |m, d| {
                    h.mix(u64::from(m.seq) | 0x90 << 32);
                    h.mix_bytes(d);
                })
                .is_some()
            {}
            while let Some((_, n)) = s.poll_transmit(now, buf) {
                h.mix_bytes(&buf[..n]);
            }
            h.mix(s.next_timeout_us(now).unwrap_or(u64::MAX));
        }
    }
}

fn run(seed: u64, c: &Case) -> (u64, String) {
    let mut h = Hasher(0xcbf2_9ce4_8422_2325);
    let mut r = Rng(seed ^ 0xdead_beef_0bad_f00d);

    let mk_crypto = |tx: bool| {
        if c.enc {
            let a = [0x11u8; 32];
            let b = [0x22u8; 32];
            Some(if tx {
                SessionCrypto::from_keys(a, b)
            } else {
                SessionCrypto::from_keys(b, a)
            })
        } else {
            None
        }
    };
    let base = SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        latency_us: c.latency_ms * 1_000,
        max_payload: c.max_payload,
        max_bw_bps: 125_000_000,
        pacer_quantum_us: 350,
        ring_slots: c.ring,
        fec_mode: c.fec,
        fec_window: c.fec_window,
        protect_critical_frames: true,
        delivery_mode: c.mode,
        ..SessionConfig::default()
    };
    let mut tx_cfg = base.clone();
    tx_cfg.crypto = mk_crypto(true);
    let mut rx_cfg = base;
    rx_cfg.local_conn_id = 2;
    rx_cfg.peer_conn_id = 1;
    rx_cfg.crypto = mk_crypto(false);
    let mut others = Others {
        r: Rng(seed ^ 0x0ddc_0ffe),
        cfg: rx_cfg.clone(),
        live: Vec::new(),
        want: c.others,
    };
    let mut tx = Session::new(tx_cfg);
    let mut rx = Session::new(rx_cfg);
    if c.warm_up {
        rx.warm_up();
    }
    if c.prealloc {
        rx.prealloc_rx();
    }
    if c.seed_rtt && c.rtt_ms > 0 {
        tx.seed_rtt_us(c.rtt_ms * 1_000);
        rx.seed_rtt_us(c.rtt_ms * 1_000);
    }
    if c.seq_off != 0 {
        rx.start_receiver_at(c.seq_off);
    }

    let owd = c.rtt_ms * 500;
    let end_us = c.secs * 1_000_000;
    let tail_us = end_us + c.latency_ms * 1_000 + c.rtt_ms * 3_000 + 300_000;
    let mut wire: BinaryHeap<InFlight> = BinaryHeap::new();
    let mut order = 0u64;
    let mut in_burst = false;
    let mut outage_until = 0u64;
    let mut next_frame_us = 0u64;
    let mut frame_id = 0u32;
    let mut buf = vec![0u8; MAX_DATAGRAM_LEN];
    let mut payload = Vec::new();
    let mut now = 0u64;
    let mut steps = 0u64;
    let mut delivered = 0u64;
    let mut last_rx_seq_seen = c.seq_off;

    while now <= tail_us && steps < 4_000_000 {
        steps += 1;
        // Sender application.
        while now < end_us && next_frame_us <= now {
            let frags = 1 + r.below(c.max_frags);
            let len = if r.chance(30_000) {
                0
            } else {
                let full = (frags - 1) as usize * c.max_payload;
                full + 1 + r.below(c.max_payload as u64) as usize
            };
            payload.clear();
            payload.extend((0..len).map(|i| (i as u32 ^ frame_id.wrapping_mul(131)) as u8));
            let prio = r.pick(&[Priority::Idr, Priority::Ref, Priority::Ref, Priority::Audio]);
            let got = tx.send_frame(now, frame_id, prio, &payload);
            h.mix(0x51);
            h.mix(got.map_or(u64::MAX, |n| n as u64));
            frame_id = frame_id.wrapping_add(1);
            next_frame_us = now + 1 + r.below(c.frame_iv_us * 2);
            if r.chance(c.pause_ppm) {
                next_frame_us += r.below(c.latency_ms * 3_000 + 50_000);
            }
        }

        while wire.peek().is_some_and(|p| p.arrive_us <= now) {
            let mut p = wire.pop().unwrap();
            let ok = if p.to_rx {
                if let Some(ch) = CommonHeader::decode(&p.data) {
                    if ch.pkt_type == PacketType::SourceData {
                        last_rx_seq_seen = ch.seq;
                    }
                }
                others.on_datagram(now, &p.data, last_rx_seq_seen, &mut h);
                rx.on_datagram(now, &mut p.data)
            } else {
                tx.on_datagram(now, &mut p.data)
            };
            h.mix(0x60 + u64::from(ok) + 2 * u64::from(p.to_rx));
        }

        // Forged cleartext source packets near the live window.
        if r.chance(c.forge_ppm) {
            let plen = r.pick(&[0usize, 1, 7, c.max_payload, c.max_payload + 1, 1400]);
            let fc = r.pick(&[1u16, 1, 2, 30, 0, 65535]);
            let fi = r.pick(&[0u16, 0, 1, 29, 65535]);
            let seq = last_rx_seq_seen.wrapping_add(r.pick(&[
                0u32,
                1,
                2,
                40,
                (c.ring / 2) as u32,
                c.ring as u32 - 1,
                c.ring as u32,
                c.ring as u32 * 3,
                0x7fff_ffff,
                0x8000_0000,
                0u32.wrapping_sub(1),
                0u32.wrapping_sub(5),
                0u32.wrapping_sub(c.ring as u32),
            ]));
            let mut d = vec![0u8; MEDIA_HDR_LEN + plen + 16];
            let ch = CommonHeader {
                pkt_type: PacketType::SourceData,
                flags: r.pick(&[0u8, 0, 1, 2, 4, 6, 7]),
                path_id: 0,
                payload_len: plen as u16,
                conn_id: 2,
                seq,
                timestamp_us: now as u32,
            };
            ch.encode(&mut d);
            put32(&mut d[16..20], frame_id);
            d[20..22].copy_from_slice(&fi.to_be_bytes());
            d[22..24].copy_from_slice(&fc.to_be_bytes());
            let ok = rx.on_datagram(now, &mut d);
            h.mix(0x70 + u64::from(ok));
        }

        let do_timer = c.late_timer_us == 0 || !r.chance(300_000);
        if do_timer {
            tx.on_timer(now);
            rx.on_timer(now);
        }

        {
            let mut on_pkt = |m: DeliveredPacket, data: &[u8]| {
                h.mix(now);
                h.mix(3);
                h.mix(u64::from(m.conn_id));
                h.mix(u64::from(m.seq));
                h.mix(u64::from(m.frame_id));
                h.mix(u64::from(m.frag_idx) | u64::from(m.frag_count) << 16);
                h.mix(m.priority as u64);
                h.mix(m.len as u64);
                h.mix(u64::from(m.sender_ts_us));
                h.mix(m.delivery_us as u64);
                h.mix(u64::from(m.recovered_by_fec) | 2 * u64::from(m.retransmitted));
                h.mix_bytes(data);
                delivered += 1;
            };
            drain(&mut rx, now, c.batch, &mut on_pkt);
        }
        others.turn(now, &mut buf, &mut h);
        h.mix(u64::from(rx.has_buffered_media()));

        while let Some((path, n)) = tx.poll_transmit(now, &mut buf) {
            h.mix(now);
            h.mix(1 | u64::from(path) << 8);
            h.mix_bytes(&buf[..n]);
            if now < outage_until {
                continue;
            }
            if r.chance(c.outage_ppm) {
                outage_until = now + r.below(c.outage_max_ms * 1_000);
                continue;
            }
            in_burst = if in_burst {
                r.chance(c.burst_stay_ppm)
            } else {
                r.chance(c.loss_ppm)
            };
            if in_burst {
                continue;
            }
            let copies = 1 + u64::from(r.chance(c.dup_ppm)) + u64::from(r.chance(c.dup_ppm / 4));
            for _ in 0..copies {
                let mut d = buf[..n].to_vec();
                shift_fwd(&mut d, c.seq_off);
                if c.multipath && r.chance(300_000) {
                    d[1] = 1;
                }
                if r.chance(c.corrupt_ppm) {
                    let i = r.below(d.len() as u64) as usize;
                    d[i] ^= 1 << r.below(8);
                }
                order += 1;
                wire.push(InFlight {
                    arrive_us: now + owd + r.below(c.jitter_us + 1),
                    order,
                    to_rx: true,
                    data: d,
                });
            }
        }
        while let Some((path, n)) = rx.poll_transmit(now, &mut buf) {
            h.mix(now);
            h.mix(2 | u64::from(path) << 8);
            h.mix_bytes(&buf[..n]);
            if now < outage_until || r.chance(c.rev_loss_ppm) {
                continue;
            }
            let mut d = buf[..n].to_vec();
            shift_rev(&mut d, c.seq_off);
            order += 1;
            wire.push(InFlight {
                arrive_us: now + owd + r.below(c.jitter_us / 4 + 1),
                order,
                to_rx: false,
                data: d,
            });
        }

        let tn = tx.next_timeout_us(now);
        let rn = rx.next_timeout_us(now);
        h.mix(tn.unwrap_or(u64::MAX));
        h.mix(rn.unwrap_or(u64::MAX));
        // A second query at a later time must not change anything either.
        let probe = now + r.below(5_000);
        h.mix(rx.next_timeout_us(probe).unwrap_or(u64::MAX));

        let mut next = tail_us + 1;
        if now < end_us {
            next = next.min(next_frame_us);
        }
        if let Some(p) = wire.peek() {
            next = next.min(p.arrive_us);
        }
        if let Some(t) = tn {
            next = next.min(t);
        }
        if let Some(t) = rn {
            next = next.min(t);
        }
        if c.late_timer_us > 0 && r.chance(200_000) {
            next += r.below(c.late_timer_us);
        }
        now = if next <= now { now + 1 } else { next };
    }

    let st = format!("{:?}", rx.stats());
    h.mix_bytes(st.as_bytes());
    let stt = format!("{:?}", tx.stats());
    h.mix_bytes(stt.as_bytes());
    let s = rx.stats();
    (
        h.0,
        format!(
            "dl={} recv={} dup={} bel={} drop={} fec={} tail={} oow={} fb={} steps={}",
            delivered,
            s.pkts_recv,
            s.pkts_dup,
            s.pkts_belated,
            s.pkts_dropped,
            s.pkts_fec_recovered,
            s.tail_naks_triggered,
            s.out_of_window,
            s.feedback_sent,
            steps
        ),
    )
}

fn drain(rx: &mut Session, now: u64, batch: usize, f: &mut impl FnMut(DeliveredPacket, &[u8])) {
    if batch == 0 {
        while rx.recv_packet_with(now, &mut *f).is_some() {}
    } else {
        loop {
            let n = rx.recv_batch_with(now, batch, &mut *f);
            if n < batch {
                break;
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let from: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let to: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(100);
    let profile = args.get(3).cloned().unwrap_or_default();
    let verbose = std::env::var("V").is_ok();
    TRACE.store(std::env::var("TRACE").is_ok(), Relaxed);
    std::panic::set_hook(Box::new(move |i| {
        if verbose {
            let trace = std::backtrace::Backtrace::force_capture();
            eprintln!("panic: {i}\n{trace}");
        }
    }));
    for seed in from..to {
        let c = make_case(seed, &profile);
        if verbose {
            eprintln!("{seed} {c:?}");
        }
        let res = catch_unwind(AssertUnwindSafe(|| run(seed, &c)));
        match res {
            Ok((hash, info)) => println!("{seed} {hash:016x} {info}"),
            Err(e) => {
                let msg = e
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                println!("{seed} PANIC {msg}");
            }
        }
    }
}
