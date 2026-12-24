//! Sender-side memory and CPU probe for `wavey-rt-core` (public API only).
//!
//! ```text
//! cargo run --release -p wavey-rt-core --example tx_probe -- init     # first-send stall, start-up RSS, allocations
//! cargo run --release -p wavey-rt-core --example tx_probe -- steady   # RSS of long-lived acknowledged senders
//! cargo run --release -p wavey-rt-core --example tx_probe -- nofb     # RSS of senders whose receiver is silent
//! cargo run --release -p wavey-rt-core --example tx_probe -- hot      # send_frame / poll_transmit / feedback ns
//! cargo run --release -p wavey-rt-core --example tx_probe -- pacer    # pacer arithmetic per sent packet
//! cargo run --release -p wavey-rt-core --example tx_probe -- nak      # cost and allocations of NAK-bearing feedback
//! ```
//!
//! RSS is read with `ps -o rss=` (macOS and Linux), so run it on a quiet
//! machine and compare interleaved runs of two builds rather than one number.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;
use wavey_rt_core::crypto::{EphemeralKeypair, SessionCrypto};
use wavey_rt_core::session::{FecMode, Session, SessionConfig, MAX_DATAGRAM_LEN};
use wavey_rt_core::wire::{CommonHeader, Feedback, PacketType, Priority, COMMON_HDR_LEN};

struct Counting;
static BYTES: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);
// SAFETY: forwards every call unchanged to the system allocator; the counters
// are plain atomics and never influence the returned memory.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        BYTES.fetch_add(l.size(), Relaxed);
        CALLS.fetch_add(1, Relaxed);
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        BYTES.fetch_add(l.size(), Relaxed);
        CALLS.fetch_add(1, Relaxed);
        System.alloc_zeroed(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        BYTES.fetch_add(n.saturating_sub(l.size()), Relaxed);
        CALLS.fetch_add(1, Relaxed);
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static A: Counting = Counting;

fn snap() -> (usize, usize) {
    (BYTES.load(Relaxed), CALLS.load(Relaxed))
}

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

fn keys(enc: bool) -> (Option<SessionCrypto>, Option<SessionCrypto>) {
    if !enc {
        return (None, None);
    }
    let a = EphemeralKeypair::generate();
    let b = EphemeralKeypair::generate();
    (
        Some(a.derive_session(&b.public_bytes(), Some(b"probe"), true)),
        Some(b.derive_session(&a.public_bytes(), Some(b"probe"), false)),
    )
}

fn cfg(ring: usize, crypto: Option<SessionCrypto>, fec: FecMode) -> SessionConfig {
    SessionConfig {
        local_conn_id: 7,
        peer_conn_id: 7,
        latency_us: 120_000,
        max_payload: 1316,
        max_bw_bps: 125_000_000,
        pacer_quantum_us: 350,
        ring_slots: ring,
        fec_mode: fec,
        fec_window: 32,
        crypto,
        ..SessionConfig::default()
    }
}

/// Builds a cumulative ACK (no NAKs) for `ack_seq`, echoing `ack_seq - 1`.
fn ack(buf: &mut [u8], rxc: &Option<SessionCrypto>, fseq: u32, now: u64, ack_seq: u32) -> usize {
    let body = Feedback {
        ack_seq,
        echo_ts_us: ack_seq.wrapping_sub(1),
        echo_delay_us: 0,
        sack_bits: 0,
        loss_ppm: 0,
        burst_fp8: 256,
        avail_slots: 1000,
        naks: Vec::new(),
    };
    let blen = body.encode(&mut buf[COMMON_HDR_LEN..]).unwrap();
    let hdr = CommonHeader {
        pkt_type: PacketType::Feedback,
        flags: 0,
        path_id: 0,
        payload_len: blen as u16,
        conn_id: 7,
        seq: fseq,
        timestamp_us: now as u32,
    };
    hdr.encode(buf);
    let mut len = COMMON_HDR_LEN + blen;
    if let Some(c) = rxc {
        let mut aad = [0u8; COMMON_HDR_LEN];
        aad.copy_from_slice(&buf[..COMMON_HDR_LEN]);
        let tag = c.encrypt_in_place(
            7,
            fseq,
            PacketType::Feedback as u8,
            &aad,
            &mut buf[COMMON_HDR_LEN..len],
        );
        buf[len..len + 16].copy_from_slice(&tag);
        len += 16;
    }
    len
}

/// One ring size per process (`init <ring_slots>`), so the allocator state of
/// one size does not colour the RSS of the next.
fn init(ring: usize) {
    {
        let n = 128usize;
        // The vector that holds the sessions is reserved first, so "new"
        // counts what `Session::new` takes from the heap and not the
        // sessions' own bytes (printed apart, as "struct").
        let mut v: Vec<Session> = Vec::with_capacity(n);
        let r0 = rss_kb();
        let a0 = snap();
        v.extend((0..n).map(|_| Session::new(cfg(ring, None, FecMode::Adaptive))));
        let a1 = snap();
        for s in v.iter_mut() {
            s.warm_up();
        }
        let a2 = snap();
        let r1 = rss_kb();
        let mut out = [0u8; MAX_DATAGRAM_LEN];
        let (mut tot, mut worst) = (0u128, 0u128);
        for s in v.iter_mut() {
            // What the engine's I/O thread pays on a session's first frame.
            let t = Instant::now();
            s.send_frame(0, 0, Priority::Ref, &[1u8; 1200]);
            s.poll_transmit(0, &mut out);
            let e = t.elapsed().as_nanos();
            tot += e;
            worst = worst.max(e);
        }
        let a3 = snap();
        let r2 = rss_kb();
        println!(
            "ring={ring:6}: struct {:5} B, new {:6} B/{:3} allocs, warm_up {:6} B/{:3} allocs, first send {:7} B/{:3} allocs | first send+poll mean {:7.2} us worst {:7.2} us | RSS/session: after warm_up {:4} KB, after first send {:4} KB",
            std::mem::size_of::<Session>(),
            (a1.0 - a0.0) / n,
            (a1.1 - a0.1) / n,
            (a2.0 - a1.0) / n,
            (a2.1 - a1.1) / n,
            (a3.0 - a2.0) / n,
            (a3.1 - a2.1) / n,
            tot as f64 / n as f64 / 1e3,
            worst as f64 / 1e3,
            (r1.saturating_sub(r0)) / n as u64,
            (r2.saturating_sub(r0)) / n as u64,
        );
        std::hint::black_box(&v);
    }
}

/// 128 senders at 4 Mbit/s, 24 fps. With `feedback` each frame is acknowledged
/// one frame interval later; without it the receiver is silent.
fn soak(feedback: bool, secs: u32) {
    let n = 128usize;
    let ring = 8192usize;
    let r0 = rss_kb();
    let mut v: Vec<Session> = (0..n)
        .map(|_| {
            let mut s = Session::new(cfg(ring, None, FecMode::Adaptive));
            s.warm_up();
            s.seed_rtt_us(30_000);
            s
        })
        .collect();
    let frame = vec![7u8; 4_000_000 / 8 / 24];
    let mut out = [0u8; MAX_DATAGRAM_LEN];
    let mut fb = [0u8; 128];
    let mut now = 1_000u64;
    let a0 = snap();
    let mut sent_seq = vec![0u32; n];
    let mut peak = 0u64;
    for f in 0..(secs * 24) {
        for (k, s) in v.iter_mut().enumerate() {
            if feedback && f > 0 {
                let len = ack(&mut fb, &None, f, now, sent_seq[k]);
                s.on_datagram(now, &mut fb[..len]);
            }
            s.on_timer(now);
            if let Some(c) = s.send_frame(now, f, Priority::Ref, &frame) {
                sent_seq[k] = sent_seq[k].wrapping_add(c as u32);
            }
            let mut t = now;
            loop {
                while s.poll_transmit(t, &mut out).is_some() {}
                match s.next_timeout_us(t) {
                    Some(nx) if nx < now + 41_000 && nx > t => {
                        t = nx;
                        s.on_timer(t);
                    }
                    _ => break,
                }
            }
        }
        now += 41_667;
        if f % 24 == 23 {
            peak = peak.max(rss_kb());
        }
    }
    let a1 = snap();
    let r1 = rss_kb();
    println!(
        "{} {secs} s @ 4 Mbit/s, ring {ring}: RSS/session end {} KB, peak {} KB | allocations after start-up: {} ({} KB)",
        if feedback { "steady (acked) " } else { "nofb (silent rx)" },
        r1.saturating_sub(r0) / n as u64,
        peak.saturating_sub(r0) / n as u64,
        a1.1 - a0.1,
        (a1.0 - a0.0) / 1024,
    );
    std::hint::black_box(&v);
}

fn hot(enc: bool, fec: FecMode, label: &str) {
    let (txc, rxc) = keys(enc);
    let mut s = Session::new(cfg(32_768, txc, fec));
    s.warm_up();
    s.prealloc_tx();
    s.seed_rtt_us(30_000);
    let frame = vec![7u8; 80_000_000 / 8 / 24];
    let mut out = [0u8; MAX_DATAGRAM_LEN];
    let mut fb = [0u8; 128];
    let mut now = 1_000u64;
    let (mut t_send, mut t_poll, mut t_fb) = (0u128, 0u128, 0u128);
    let (mut n_frag, mut n_pkt, mut n_fb) = (0u64, 0u64, 0u64);
    let mut sent = 0u32;
    let a0 = snap();
    for f in 0..1500u32 {
        if f > 0 {
            let len = ack(&mut fb, &rxc, f, now, sent);
            let t = Instant::now();
            assert!(s.on_datagram(now, &mut fb[..len]));
            t_fb += t.elapsed().as_nanos();
            n_fb += 1;
        }
        s.on_timer(now);
        let t = Instant::now();
        let c = s.send_frame(now, f, Priority::Ref, &frame).unwrap();
        t_send += t.elapsed().as_nanos();
        n_frag += c as u64;
        sent = sent.wrapping_add(c as u32);
        let mut cur = now;
        loop {
            let t = Instant::now();
            while s.poll_transmit(cur, &mut out).is_some() {
                n_pkt += 1;
            }
            t_poll += t.elapsed().as_nanos();
            match s.next_timeout_us(cur) {
                Some(nx) if nx < now + 41_000 && nx > cur => cur = nx,
                _ => break,
            }
        }
        now += 41_667;
    }
    let a1 = snap();
    println!(
        "{label}: send_frame {:6.1} ns/frag, poll_transmit {:6.1} ns/pkt ({n_pkt} pkts), ACK of one frame {:7.1} ns ({:.2} ns/pkt), steady allocs {}",
        t_send as f64 / n_frag as f64,
        t_poll as f64 / n_pkt as f64,
        t_fb as f64 / n_fb as f64,
        t_fb as f64 / n_frag as f64,
        a1.1 - a0.1,
    );
}

/// The pacer calls made for every sent packet (`can_send`, `on_sent`) and at
/// every wait (`next_send_us`, `earliest_send_us`).
fn pacer_probe() {
    use wavey_rt_core::pacer::Pacer;
    for (label, rate, quantum) in [
        ("1 Gbit/s, 350 us quantum ", 125_000_000u64, 350u64),
        ("4 Gbit/s, 2 ms quantum   ", 500_000_000, 2_000),
        ("4 Mbit/s, 350 us quantum ", 500_000, 350),
    ] {
        let mut best = f64::MAX;
        let mut sum = 0u64;
        for _ in 0..5 {
            let mut p = Pacer::new(std::hint::black_box(rate), std::hint::black_box(quantum));
            let (mut now, mut sent) = (0u64, 0u64);
            let t = Instant::now();
            for i in 0..4_000_000usize {
                if p.can_send(now) {
                    p.on_sent(now, 1_340 + (i & 15));
                    sent += 1;
                } else {
                    sum = sum.wrapping_add(p.earliest_send_us(now));
                    now = p.next_send_us(now);
                }
            }
            best = best.min(t.elapsed().as_nanos() as f64 / sent as f64);
            sum = sum.wrapping_add(sent).wrapping_add(now);
        }
        println!("pacer {label}: {best:6.2} ns per sent packet (checksum {sum})");
    }
}

/// Feedback that carries NAK ranges: an ordinary one (two short ranges inside
/// the window) and the largest one a peer can send (64 ranges of 2048
/// sequences, none of them in the window).
fn nak_probe() {
    let mut s = Session::new(cfg(8_192, None, FecMode::Adaptive));
    s.warm_up();
    s.prealloc_tx();
    s.seed_rtt_us(30_000);
    let frame = vec![7u8; 64 * 1316];
    let mut out = [0u8; MAX_DATAGRAM_LEN];
    let mut fb = [0u8; COMMON_HDR_LEN + 28 + 64 * 8];
    let mut now = 1_000u64;
    let mut base = 0u32;
    let (mut t_small, mut t_big, mut n) = (0u128, 0u128, 0u64);
    let (mut a_small, mut a_big) = (0usize, 0usize);
    let far: Vec<(u32, u32)> = (0..64u32)
        .map(|i| (0x4000_0000 + i * 4096, 0x4000_0000 + i * 4096 + 2047))
        .collect();
    for f in 0..4_000u32 {
        s.on_timer(now);
        s.send_frame(now, f, Priority::Ref, &frame).unwrap();
        while s.poll_transmit(now, &mut out).is_some() {}
        now += 20_000;
        for (which, naks) in [
            (0, &[(base + 5, base + 5), (base + 20, base + 22)][..]),
            (1, &far[..]),
        ] {
            let blen = Feedback::encode_parts(
                base,
                base.wrapping_sub(1),
                0,
                0,
                20_000,
                256,
                1000,
                naks,
                &mut fb[COMMON_HDR_LEN..],
            )
            .unwrap();
            CommonHeader {
                pkt_type: PacketType::Feedback,
                flags: 0,
                path_id: 0,
                payload_len: blen as u16,
                conn_id: 7,
                seq: f * 2 + which + 1,
                timestamp_us: now as u32,
            }
            .encode(&mut fb);
            let a = snap();
            let t = Instant::now();
            assert!(s.on_datagram(now, &mut fb[..COMMON_HDR_LEN + blen]));
            let e = t.elapsed().as_nanos();
            let calls = snap().1 - a.1;
            if f >= 100 {
                if which == 0 {
                    t_small += e;
                    a_small += calls;
                } else {
                    t_big += e;
                    a_big += calls;
                }
            }
        }
        if f >= 100 {
            n += 1;
        }
        while s.poll_transmit(now, &mut out).is_some() {}
        now += 21_000;
        base = base.wrapping_add(64);
    }
    println!(
        "nak feedback: 2 ranges in window {:7.1} ns, {:.2} allocs each | 64 x 2048 out of window {:9.1} ns, {:.2} allocs each (n={n})",
        t_small as f64 / n as f64,
        a_small as f64 / n as f64,
        t_big as f64 / n as f64,
        a_big as f64 / n as f64,
    );
}

fn main() {
    let what = std::env::args().nth(1).unwrap_or_default();
    match what.as_str() {
        "init" => match std::env::args().nth(2).and_then(|r| r.parse().ok()) {
            Some(ring) => init(ring),
            None => {
                // Re-run this binary once per ring size.
                let me = std::env::current_exe().unwrap();
                for ring in ["1024", "8192", "16384", "32768"] {
                    let _ = std::process::Command::new(&me)
                        .args(["init", ring])
                        .status();
                }
            }
        },
        "steady" => soak(true, 30),
        "nofb" => soak(false, 20),
        "hot" => {
            for _ in 0..3 {
                hot(false, FecMode::Off, "clear/fec-off  ");
                hot(true, FecMode::Off, "aes/fec-off    ");
                hot(false, FecMode::FixedPpm(100_000), "clear/fec-10pct");
            }
        }
        "pacer" => pacer_probe(),
        "nak" => {
            for _ in 0..5 {
                nak_probe();
            }
        }
        _ => eprintln!("usage: tx_probe init|steady|nofb|hot|pacer|nak"),
    }
}
