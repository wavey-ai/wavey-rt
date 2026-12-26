//! Deterministic two-session link simulation that hashes every protocol
//! decision: each datagram either side emits (bytes, direction, emission
//! time) and each delivery (time, frame). Two builds that make the same
//! protocol decisions produce the same hash, so it is a differential oracle
//! for optimisations that must not change behaviour.
//!
//! Shared by `tests/wire_golden.rs` (pinned hashes) and
//! `examples/wire_diffsim.rs` (large grids compared between two builds).

use std::collections::BinaryHeap;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{
    DeliveredPacket, DeliveryMode, EphemeralKeypair, FecMode, FeedbackMode, Priority, RepairTiming,
    Session, SessionConfig, SessionLimits, DEFAULT_MTU_PAYLOAD as MTU,
};

#[derive(Clone)]
pub struct Rng(pub u64);
impl Rng {
    #[inline]
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    #[inline]
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// How the receiver drains ready packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drain {
    /// One `recv_packet_with` call per packet.
    PerPacket,
    /// `recv_batch_with` with this many packets per call.
    Batch(usize),
}

#[derive(Clone, Copy, Debug)]
pub struct SimCase {
    pub rtt_ms: u64,
    pub latency_ms: u64,
    pub loss_pct: f64,
    pub burst_len: f64,
    pub outage_ms: u64,
    pub outage_every_ms: u64,
    pub rate_mbps: f64,
    pub secs: u64,
    /// With AES-GCM the keys are random, so datagram bytes are left out of
    /// the hash (sizes, directions and times still go in).
    pub encrypted: bool,
    pub fec_mode: FecMode,
    /// Forward-path arrival jitter (uniform, µs): reorders packets.
    pub jitter_us: u64,
    pub mode: DeliveryMode,
    pub ring_slots: usize,
    pub drain: Drain,
    pub limits: SessionLimits,
    /// Paced as `SessionConfig::mesh_video` is, with its repair window, or not
    /// at all, instead of at the default 1 Gbit/s.
    pub pace: Pace,
    /// The receiver takes in what has arrived every so many µs (0: at once),
    /// as an engine does whose thread is busy.
    pub turn_us: u64,
    /// When the receiver reports.
    pub feedback: FeedbackMode,
    /// Where repairs go: at the sender and at the receiver.
    pub repair_timing: [RepairTiming; 2],
    /// Frames per second.
    pub fps: u64,
    /// The narrowest link on the way to the receiver (Mbit/s, 0 for none):
    /// the packets of a frame leave it one after the other.
    pub link_mbps: f64,
    /// What becomes of the link for a while.
    pub squeeze: Option<Squeeze>,
}

/// From `from_ms` to `to_ms` the link has these rates (Mbit/s, 0 for no
/// limit) instead of `SimCase::link_mbps` and no limit back to the sender.
/// While a case has one, neither way queues more than `queue_bytes`: what
/// does not fit is lost.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct Squeeze {
    pub from_ms: u64,
    pub to_ms: u64,
    pub down_mbps: f64,
    pub up_mbps: f64,
    pub queue_bytes: u64,
}

impl SimCase {
    /// The rates to the receiver and back at `now_us`.
    fn rates(&self, now_us: u64) -> (f64, f64) {
        match self.squeeze {
            Some(s) if (s.from_ms * 1_000..s.to_ms * 1_000).contains(&now_us) => {
                (s.down_mbps, s.up_mbps)
            }
            _ => (self.link_mbps, 0.0),
        }
    }
}

/// One way through the link: how long `n` bytes take to leave it, or `None`
/// if its queue is full.
fn through(c: &SimCase, free_us: &mut f64, now_us: u64, n: usize, mbps: f64) -> Option<u64> {
    if mbps <= 0.0 {
        return Some(0);
    }
    let begins = free_us.max(now_us as f64);
    if let Some(s) = c.squeeze {
        let queued = (begins - now_us as f64) * mbps / 8.0;
        if queued + n as f64 > s.queue_bytes as f64 {
            return None;
        }
    }
    *free_us = begins + n as f64 * 8.0 / mbps;
    Some(*free_us as u64 - now_us)
}

/// Nothing a peer asks for is refused. (Not `memory_hold_us`, which changes no
/// datagram.)
#[allow(dead_code)]
pub fn no_limits() -> SessionLimits {
    SessionLimits {
        decoder_rows_per_ms: u32::MAX,
        decoder_rows_per_packet: u32::MAX,
        decoder_rows_burst: u32::MAX,
        decoder_rows_per_turn: u32::MAX,
        decoder_bytes: u32::MAX,
        nak_lookups_per_ms: u32::MAX,
        nak_lookups_burst: u32::MAX,
        ..SessionLimits::default()
    }
}

/// (Not every program that includes this file uses all of them.)
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    Default,
    MeshVideo,
    None,
}

impl SimCase {
    pub fn new(rtt_ms: u64, latency_ms: u64, loss_pct: f64, rate_mbps: f64) -> Self {
        Self {
            rtt_ms,
            latency_ms,
            loss_pct,
            burst_len: 1.0,
            outage_ms: 0,
            outage_every_ms: 0,
            rate_mbps,
            secs: 4,
            encrypted: false,
            fec_mode: FecMode::Adaptive,
            jitter_us: 0,
            mode: DeliveryMode::Tsbpd,
            ring_slots: 32_768,
            drain: Drain::PerPacket,
            limits: SessionLimits::default(),
            pace: Pace::Default,
            turn_us: 0,
            feedback: FeedbackMode::Steady,
            repair_timing: [RepairTiming::Spread; 2],
            fps: 24,
            link_mbps: 0.0,
            squeeze: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimOutcome {
    pub wire_hash: u64,
    pub rx_stats_hash: u64,
    pub frames_total: u64,
    pub frames_bad: u64,
    pub pkts_rexmit: u64,
    pub repairs_pro: u64,
    pub repairs_arq: u64,
    pub pkts_fec_recovered: u64,
    pub tail_naks: u64,
    pub delivered: u64,
    /// Feedback datagrams the receiver sent.
    pub feedback: u64,
    /// Duplicates the receiver threw away.
    pub dup: u64,
    /// From sending a frame to its complete delivery (µs): the mean, and the
    /// time 99 of 100 complete frames took at most.
    pub delay_mean_us: u64,
    pub delay_p99_us: u64,
}

#[derive(Eq, PartialEq)]
struct InFlight {
    arrive_us: u64,
    order: u64,
    to_rx: bool,
    data: Vec<u8>,
}

impl Ord for InFlight {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .arrive_us
            .cmp(&self.arrive_us)
            .then_with(|| other.order.cmp(&self.order))
    }
}
impl PartialOrd for InFlight {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

struct LossModel {
    rng: Rng,
    p_loss: f64,
    burst_len: f64,
    in_burst: bool,
}

impl LossModel {
    fn new(seed: u64, loss_pct: f64, burst_len: f64) -> Self {
        Self {
            rng: Rng(seed),
            p_loss: loss_pct / 100.0,
            burst_len: burst_len.max(1.0),
            in_burst: false,
        }
    }

    #[inline]
    fn drop(&mut self) -> bool {
        if self.p_loss <= 0.0 {
            return false;
        }
        if self.burst_len <= 1.0 {
            return self.rng.unit() < self.p_loss;
        }
        let p_leave = 1.0 / self.burst_len;
        let p_enter = (self.p_loss * p_leave) / (1.0 - self.p_loss).max(1e-6);
        if self.in_burst {
            if self.rng.unit() < p_leave {
                self.in_burst = false;
            }
        } else if self.rng.unit() < p_enter {
            self.in_burst = true;
        }
        self.in_burst
    }
}

#[inline]
fn stamp(frame: &mut [u8], fid: u32) {
    for (idx, part) in frame.chunks_mut(MTU).enumerate() {
        let id = (u64::from(fid) << 16) | idx as u64;
        for (dst, byte) in part.iter_mut().zip(id.to_le_bytes()) {
            *dst = byte;
        }
    }
}

#[inline]
fn check_video(m: DeliveredPacket, data: &[u8], frame: &[u8], sent_ts: u64, sent_count: u16) {
    assert_eq!(m.frag_count, sent_count);
    assert!(m.frag_idx < sent_count);
    assert_eq!(
        m.seq,
        m.frame_id * u32::from(sent_count) + u32::from(m.frag_idx)
    );
    assert_eq!(m.sender_ts_us, sent_ts as u32);
    assert_eq!(
        m.priority,
        if m.frame_id % 24 == 0 {
            Priority::Idr
        } else {
            Priority::Ref
        }
    );
    let start = m.frag_idx as usize * MTU;
    let part = &frame[start..frame.len().min(start + MTU)];
    assert_eq!(data.len(), part.len());
    let n = part.len().min(8);
    let id = (u64::from(m.frame_id) << 16) | u64::from(m.frag_idx);
    assert_eq!(&data[..n], &id.to_le_bytes()[..n]);
    assert_eq!(&data[n..], &part[n..]);
}

struct Hasher(u64);
impl Hasher {
    #[inline]
    fn mix(&mut self, v: u64) {
        self.0 = (self.0 ^ v).wrapping_mul(0x0000_0100_0000_01b3);
    }
    #[inline]
    fn mix_bytes(&mut self, data: &[u8]) {
        for ch in data.chunks(8) {
            let mut b = [0u8; 8];
            b[..ch.len()].copy_from_slice(ch);
            self.mix(u64::from_le_bytes(b));
        }
    }
}

/// Runs one case. Panics (`send ring room`) when the sender ring cannot hold
/// the case; grid runners catch that.
pub fn simulate(c: &SimCase, seed: u64) -> SimOutcome {
    let mut wh = Hasher(0xcbf2_9ce4_8422_2325);
    let mut jit = Rng(seed ^ 0x3333);

    let (tx_crypto, rx_crypto) = if c.encrypted {
        let a = EphemeralKeypair::generate();
        let b = EphemeralKeypair::generate();
        (
            Some(a.derive_session(&b.public_bytes(), Some(b"lab-psk"), true)),
            Some(b.derive_session(&a.public_bytes(), Some(b"lab-psk"), false)),
        )
    } else {
        (None, None)
    };

    let mut base_cfg = SessionConfig {
        local_conn_id: 1,
        peer_conn_id: 2,
        latency_us: c.latency_ms * 1_000,
        max_payload: MTU,
        max_bw_bps: 125_000_000,
        pacer_quantum_us: 350,
        ring_slots: c.ring_slots,
        fec_mode: c.fec_mode,
        fec_window: 32,
        protect_critical_frames: true,
        delivery_mode: c.mode,
        limits: c.limits,
        ..SessionConfig::default()
    };
    match c.pace {
        Pace::Default => {}
        Pace::MeshVideo => {
            let preset = SessionConfig::mesh_video(base_cfg.latency_us);
            base_cfg.max_bw_bps = preset.max_bw_bps;
            base_cfg.pacer_quantum_us = preset.pacer_quantum_us;
            base_cfg.fec_window = preset.fec_window;
        }
        Pace::None => base_cfg.max_bw_bps = 0,
    }
    let mut tx_cfg = base_cfg.clone();
    tx_cfg.crypto = tx_crypto;
    let mut rx_cfg = base_cfg;
    rx_cfg.local_conn_id = 2;
    rx_cfg.peer_conn_id = 1;
    rx_cfg.crypto = rx_crypto;
    rx_cfg.feedback = c.feedback;
    [tx_cfg.repair_timing, rx_cfg.repair_timing] = c.repair_timing;

    let mut tx = Session::new(tx_cfg);
    let mut rx = Session::new(rx_cfg);
    tx.seed_rtt_us(c.rtt_ms * 1_000);
    rx.seed_rtt_us(c.rtt_ms * 1_000);

    let owd_us = (c.rtt_ms * 1_000) / 2;
    let frame_interval_us = (1_000_000 + c.fps - 1) / c.fps;
    let frame_bytes = ((c.rate_mbps * 1_000_000.0 / 8.0) / c.fps as f64).round() as usize;
    let total_frames = c.secs * c.fps;
    let end_us =
        total_frames * frame_interval_us + c.latency_ms * 1_000 + c.rtt_ms * 2_000 + 200_000;

    let mut wire: BinaryHeap<InFlight> = BinaryHeap::with_capacity(1024);
    let mut order = 0u64;
    let mut fwd_loss = LossModel::new(seed ^ 0x1111, c.loss_pct, c.burst_len);
    let mut rev_loss = LossModel::new(seed ^ 0x2222, c.loss_pct, c.burst_len);

    let mut next_frame_id = 0u32;
    let mut next_frame_us = 0u64;
    let mut frame_payload: Vec<_> = (0..frame_bytes)
        .map(|i| ((i * 37 + i / 7) % 251) as u8)
        .collect();
    let mut last_seq = None;
    let (mut link_free_us, mut back_free_us) = (0.0f64, 0.0f64);
    let mut tx_buf = vec![0u8; MAX_DATAGRAM_LEN];
    let mut delivered = 0u64;

    let mut frame_sent_ts = vec![0u64; total_frames as usize];
    let mut frame_sent_frags = vec![0u16; total_frames as usize];
    let mut frame_rx_got = vec![0u16; total_frames as usize];
    let mut frame_rx_done = vec![0u64; total_frames as usize];

    let in_outage = |t: u64| -> bool {
        if c.outage_ms == 0 || c.outage_every_ms == 0 || t < 2_000_000 {
            return false;
        }
        let phase = (t - 2_000_000) % (c.outage_every_ms * 1_000);
        phase < c.outage_ms * 1_000
    };

    let mut now_us = 0u64;
    while now_us <= end_us {
        while (next_frame_id as u64) < total_frames && next_frame_us <= now_us {
            let prio = if next_frame_id % 24 == 0 {
                Priority::Idr
            } else {
                Priority::Ref
            };
            stamp(&mut frame_payload, next_frame_id);
            let frags = tx
                .send_frame(now_us, next_frame_id, prio, &frame_payload)
                .expect("send ring room");
            let fid = next_frame_id as usize;
            frame_sent_ts[fid] = now_us;
            frame_sent_frags[fid] = frags as u16;
            next_frame_id += 1;
            next_frame_us = (next_frame_id as u64) * frame_interval_us;
        }

        while wire.peek().is_some_and(|p| p.arrive_us <= now_us) {
            let mut pkt = wire.pop().unwrap();
            if pkt.to_rx {
                rx.on_datagram(now_us, &mut pkt.data);
            } else {
                tx.on_datagram(now_us, &mut pkt.data);
            }
        }

        tx.on_timer(now_us);
        rx.on_timer(now_us);

        {
            let mut on_pkt = |m: DeliveredPacket, data: &[u8]| {
                let fidx = m.frame_id as usize;
                check_video(
                    m,
                    data,
                    &frame_payload,
                    frame_sent_ts[fidx],
                    frame_sent_frags[fidx],
                );
                assert!(last_seq.is_none_or(|last| m.seq > last));
                last_seq = Some(m.seq);
                wh.mix(now_us);
                wh.mix(3);
                wh.mix(u64::from(m.frame_id));
                frame_rx_got[fidx] += 1;
                frame_rx_done[fidx] = now_us;
                delivered += 1;
            };
            match c.drain {
                Drain::PerPacket => while rx.recv_packet_with(now_us, &mut on_pkt).is_some() {},
                Drain::Batch(max) => while rx.recv_batch_with(now_us, max, &mut on_pkt) == max {},
            }
        }

        while let Some((_path, n)) = tx.poll_transmit(now_us, &mut tx_buf) {
            wh.mix(now_us);
            wh.mix(1);
            wh.mix(n as u64);
            if !c.encrypted {
                wh.mix_bytes(&tx_buf[..n]);
            }
            if !in_outage(now_us) && !fwd_loss.drop() {
                order += 1;
                let jitter = if c.jitter_us > 0 {
                    jit.next() % c.jitter_us
                } else {
                    0
                };
                let down = c.rates(now_us).0;
                let Some(queued_us) = through(c, &mut link_free_us, now_us, n, down) else {
                    continue;
                };
                let mut arrive_us = now_us + owd_us + queued_us + jitter;
                if c.turn_us > 0 {
                    arrive_us = arrive_us.next_multiple_of(c.turn_us);
                }
                wire.push(InFlight {
                    arrive_us,
                    order,
                    to_rx: true,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }

        while let Some((_path, n)) = rx.poll_transmit(now_us, &mut tx_buf) {
            wh.mix(now_us);
            wh.mix(2);
            wh.mix(n as u64);
            if !c.encrypted {
                wh.mix_bytes(&tx_buf[..n]);
            }
            if !in_outage(now_us) && !rev_loss.drop() {
                order += 1;
                let up = c.rates(now_us).1;
                let Some(queued_us) = through(c, &mut back_free_us, now_us, n, up) else {
                    continue;
                };
                wire.push(InFlight {
                    arrive_us: now_us + owd_us + queued_us,
                    order,
                    to_rx: false,
                    data: tx_buf[..n].to_vec(),
                });
            }
        }

        let mut next = end_us + 1;
        if (next_frame_id as u64) < total_frames {
            next = next.min(next_frame_us);
        }
        if let Some(p) = wire.peek() {
            next = next.min(p.arrive_us);
        }
        if let Some(t) = tx.next_timeout_us(now_us) {
            next = next.min(t);
        }
        if let Some(t) = rx.next_timeout_us(now_us) {
            next = next.min(t);
        }
        if next <= now_us {
            now_us += 1;
        } else {
            now_us = next;
        }
    }

    let serial_us = (frame_bytes as u64 * 1_000_000) / 125_000_000;
    let late_limit_us = owd_us + c.latency_ms * 1_000 + serial_us + 10_000;
    let mut bad = 0u64;
    let mut delays: Vec<u64> = (0..total_frames as usize)
        .filter(|&f| frame_rx_got[f] == frame_sent_frags[f])
        .map(|f| frame_rx_done[f] - frame_sent_ts[f])
        .collect();
    delays.sort_unstable();
    for fid in 0..total_frames as usize {
        if frame_rx_got[fid] != frame_sent_frags[fid]
            || frame_rx_done[fid].saturating_sub(frame_sent_ts[fid]) > late_limit_us
        {
            bad += 1;
        }
    }

    let st = tx.stats();
    let sr = rx.stats();
    SimOutcome {
        wire_hash: wh.0,
        rx_stats_hash: sr.pkts_dropped
            ^ (sr.pkts_fec_recovered << 20)
            ^ (sr.tail_naks_triggered << 40),
        frames_total: total_frames,
        frames_bad: bad,
        pkts_rexmit: st.pkts_rexmit,
        repairs_pro: st.repairs_proactive_sent,
        repairs_arq: st.repairs_coded_arq_sent,
        pkts_fec_recovered: sr.pkts_fec_recovered,
        tail_naks: sr.tail_naks_triggered,
        delivered,
        feedback: sr.feedback_sent,
        dup: sr.pkts_dup,
        delay_mean_us: delays.iter().sum::<u64>() / (delays.len() as u64).max(1),
        delay_p99_us: delays.get(delays.len() * 99 / 100).map_or(0, |&d| d),
    }
}
