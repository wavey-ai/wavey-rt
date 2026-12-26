//! Two sessions over a link that changes: at given times its round trip, its
//! rate or its loss take new values. (`wiresim.rs` hashes what sessions do on
//! links that stay as they are.)
//!
//! Shared by `tests/link_change.rs` and `examples/link_change.rs`.

#![allow(dead_code)] // Neither program uses all of it.

use std::collections::BinaryHeap;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{Priority, Session, SessionConfig, SessionStats};

/// The link from `from_us` on, until the next one begins.
#[derive(Clone, Copy, Debug)]
pub struct Phase {
    pub from_us: u64,
    pub rtt_us: u64,
    /// To the receiver, 0 for no limit. (The way back has none.)
    pub mbps: f64,
    /// Share of the datagrams lost, each way.
    pub loss: f64,
}

#[derive(Clone, Debug)]
pub struct LinkCase {
    pub phases: Vec<Phase>,
    /// What does not fit into the queue of the link is lost (0 for no limit).
    pub queue_bytes: u64,
    /// Both ends, but that only the receiver has its `feedback`.
    pub cfg: SessionConfig,
    pub interval_us: u64,
    pub frame_bytes: usize,
    /// Every so many frames one of this size instead (0 for none).
    pub key_every: u32,
    pub key_bytes: usize,
    pub frames: u32,
    /// Every so many µs a packet of audio in the same session (0 for none).
    pub audio_us: u64,
    /// Datagrams lost in a row, on average (1: each on its own).
    pub burst: f64,
    /// Each datagram to the receiver waits up to so much longer, in order.
    pub jitter_us: u64,
    pub seed: u64,
    /// What both ends take the round trip for at first.
    pub seed_rtt_us: u64,
}

impl LinkCase {
    pub fn new(cfg: SessionConfig, interval_us: u64, frame_bytes: usize, frames: u32) -> Self {
        Self {
            phases: Vec::new(),
            queue_bytes: 0,
            cfg,
            interval_us,
            frame_bytes,
            key_every: 0,
            key_bytes: 0,
            frames,
            audio_us: 0,
            burst: 1.0,
            jitter_us: 0,
            seed: 1,
            seed_rtt_us: 0,
        }
    }

    /// The link takes these values from `from_us` on.
    pub fn then(mut self, from_us: u64, rtt_us: u64, mbps: f64, loss: f64) -> Self {
        self.phases.push(Phase {
            from_us,
            rtt_us,
            mbps,
            loss,
        });
        self
    }

    fn at(&self, now_us: u64) -> Phase {
        let later = self.phases.partition_point(|p| p.from_us <= now_us);
        self.phases[later.saturating_sub(1)]
    }
}

/// What had happened by `at_us`: read every 50 ms.
#[derive(Clone, Copy, Debug)]
pub struct Tick {
    pub at_us: u64,
    pub tx: SessionStats,
    pub rx: SessionStats,
    /// Datagrams to the receiver lost in the queue, and of those the repairs.
    pub overflow: u64,
    pub overflow_repairs: u64,
    pub queue_us: u64,
}

impl Tick {
    /// Everything sent beside the media.
    pub fn extra(&self) -> u64 {
        let s = &self.tx;
        s.pkts_rexmit + s.repairs_proactive_sent + s.repairs_coded_arq_sent
    }
}

pub struct Run {
    pub ticks: Vec<Tick>,
    /// When each frame was sent, and how much later all of it had been
    /// delivered.
    pub frames: Vec<(u64, Option<u64>)>,
    /// The same of the audio.
    pub audio: Vec<(u64, Option<u64>)>,
}

impl Run {
    /// The last tick at or before `at_us`.
    pub fn at(&self, at_us: u64) -> Tick {
        let later = self.ticks.partition_point(|t| t.at_us <= at_us);
        self.ticks[later.saturating_sub(1)]
    }

    /// Media packets and all others sent from `from_us` to `to_us`.
    pub fn sent(&self, from_us: u64, to_us: u64) -> (u64, u64) {
        let (a, b) = (self.at(from_us), self.at(to_us));
        (b.tx.pkts_sent - a.tx.pkts_sent, b.extra() - a.extra())
    }

    /// Of the frames sent from `from_us` to `to_us`: the delays in order, and
    /// how many never were complete.
    pub fn delays(&self, from_us: u64, to_us: u64) -> (Vec<u64>, usize) {
        delays(&self.frames, from_us, to_us)
    }
}

/// See [`Run::delays`].
pub fn delays(frames: &[(u64, Option<u64>)], from_us: u64, to_us: u64) -> (Vec<u64>, usize) {
    let of = frames.iter().filter(|f| (from_us..to_us).contains(&f.0));
    let (mut delays, mut lost) = (Vec::new(), 0);
    for f in of {
        match f.1 {
            Some(d) => delays.push(d),
            None => lost += 1,
        }
    }
    delays.sort_unstable();
    (delays, lost)
}

/// `p` of the values, which are in order, are no larger than this.
pub fn quantile(sorted: &[u64], p: f64) -> u64 {
    let i = (sorted.len() as f64 * p) as usize;
    sorted.get(i.min(sorted.len().max(1) - 1)).map_or(0, |&v| v)
}

fn unit(state: &mut u64) -> f64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
}

/// One way's loss: its dice, and whether it loses a row of datagrams now.
struct Loss(u64, bool);

impl Loss {
    fn takes(&mut self, loss: f64, burst: f64) -> bool {
        let x = unit(&mut self.0);
        self.1 = match self.1 {
            _ if burst <= 1.0 || loss == 0.0 => x < loss,
            true => x >= 1.0 / burst,
            false => x < loss / (burst * (1.0 - loss)),
        };
        self.1
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct InFlight {
    /// Latest first in the ordering, for the heap.
    at: std::cmp::Reverse<(u64, u64)>,
    to_rx: bool,
    data: Vec<u8>,
}

/// Frame ids of audio have this bit.
const AUDIO: u32 = 1 << 31;

pub fn run(c: &LinkCase) -> Run {
    const TICK_US: u64 = 50_000;
    let mut tx_cfg = c.cfg.clone();
    tx_cfg.feedback = Default::default();
    let (mut tx, mut rx) = (Session::new(tx_cfg), Session::new(c.cfg.clone()));
    if c.seed_rtt_us > 0 {
        tx.seed_rtt_us(c.seed_rtt_us);
        rx.seed_rtt_us(c.seed_rtt_us);
    }
    let mut lose = [
        Loss(c.seed ^ 0x1111, false),
        Loss(c.seed ^ 0x2222_2222, false),
    ];
    let payload = vec![7u8; c.frame_bytes.max(c.key_bytes)];
    let mut wire: BinaryHeap<InFlight> = BinaryHeap::new();
    let mut frames: Vec<(u64, Option<u64>)> = Vec::new();
    let mut left: Vec<usize> = Vec::new();
    let mut audio: Vec<(u64, Option<u64>)> = Vec::new();
    let mut ticks = Vec::new();
    let (mut order, mut free_us, mut last_us) = (0u64, 0f64, 0u64);
    let mut wait = c.seed ^ 0x3333;
    let (mut overflow, mut overflow_repairs) = (0, 0);
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    let end = u64::from(c.frames) * c.interval_us + 1_000_000;
    let (mut now, mut tick_at) = (0u64, 0u64);
    let mut audio_at = if c.audio_us > 0 { 0 } else { u64::MAX };
    while now <= end {
        if now >= tick_at {
            ticks.push(Tick {
                at_us: now,
                tx: tx.stats(),
                rx: rx.stats(),
                overflow,
                overflow_repairs,
                queue_us: (free_us as u64).saturating_sub(now),
            });
            tick_at = (now / TICK_US + 1) * TICK_US;
        }
        while wire.peek().is_some_and(|d| d.at.0 .0 <= now) {
            let mut d = wire.pop().unwrap();
            let to = if d.to_rx { &mut rx } else { &mut tx };
            to.on_datagram(now, &mut d.data);
        }
        let f = frames.len() as u32;
        if f < c.frames && now >= u64::from(f) * c.interval_us {
            let key = c.key_every > 0 && f.is_multiple_of(c.key_every);
            let (prio, len) = match key {
                true => (Priority::Idr, c.key_bytes),
                false => (Priority::Ref, c.frame_bytes),
            };
            let n = tx.send_frame(now, f, prio, &payload[..len]);
            frames.push((now, None));
            left.push(n.unwrap_or(0));
        }
        if now >= audio_at && now < u64::from(c.frames) * c.interval_us {
            let id = AUDIO | audio.len() as u32;
            let _ = tx.send_frame(now, id, Priority::Audio, &payload[..100]);
            audio.push((now, None));
            audio_at = audio.len() as u64 * c.audio_us;
        }
        let link = c.at(now);
        tx.on_timer(now);
        while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
            let mut arrives = now + link.rtt_us / 2;
            if link.mbps > 0.0 {
                let begins = free_us.max(now as f64);
                let queued = (begins - now as f64) * link.mbps / 8.0;
                if c.queue_bytes > 0 && queued + n as f64 > c.queue_bytes as f64 {
                    overflow += 1;
                    let repair = buf[0] >> 3 & 7 == 1 || buf[0] & 1 == 1;
                    overflow_repairs += u64::from(repair);
                    continue;
                }
                free_us = begins + (n + 28) as f64 * 8.0 / link.mbps;
                arrives += free_us as u64 - now;
            }
            if c.jitter_us > 0 {
                arrives += (unit(&mut wait) * c.jitter_us as f64) as u64;
                arrives = arrives.max(last_us);
                last_us = arrives;
            }
            if !lose[0].takes(link.loss, c.burst) {
                order += 1;
                wire.push(InFlight {
                    at: std::cmp::Reverse((arrives, order)),
                    to_rx: true,
                    data: buf[..n].to_vec(),
                });
            }
        }
        rx.on_timer(now);
        let mut deliver = |id: u32| {
            if id & AUDIO != 0 {
                let (sent, done) = &mut audio[(id - AUDIO) as usize];
                *done = Some(now - *sent);
                return;
            }
            let (sent, done) = &mut frames[id as usize];
            left[id as usize] -= 1;
            if left[id as usize] == 0 {
                *done = Some(now - *sent);
            }
        };
        while rx
            .recv_packet_with(now, |m, _| deliver(m.frame_id))
            .is_some()
        {}
        while let Some((_, n)) = rx.poll_transmit(now, &mut buf) {
            if !lose[1].takes(link.loss, c.burst) {
                order += 1;
                wire.push(InFlight {
                    at: std::cmp::Reverse((now + link.rtt_us / 2, order)),
                    to_rx: false,
                    data: buf[..n].to_vec(),
                });
            }
        }
        let mut next = tick_at;
        if (frames.len() as u32) < c.frames {
            next = next.min(frames.len() as u64 * c.interval_us).min(audio_at);
        }
        if let Some(d) = wire.peek() {
            next = next.min(d.at.0 .0);
        }
        for s in [&tx, &rx] {
            next = next.min(s.next_timeout_us(now).unwrap_or(u64::MAX));
        }
        now = next.max(now + 1);
    }
    Run {
        ticks,
        frames,
        audio,
    }
}
