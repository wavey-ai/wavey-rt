//! Recovering a frame within its own time: [`RepairTiming::FrameEnd`].
//!
//! A frame is of use when all of it is there, and between two frames nothing
//! is sent. So what is still missing when the last packet of a frame has
//! arrived waits for an answer to a request, a round trip away, or for the
//! repairs of the next frame. Two things decide how often that happens: how
//! many of the frame's repairs can mend a loss anywhere in it, and how soon
//! the receiver knows that no more of them will come.
//!
//! The first is the sender's. A repair covers what was sent before it, so one
//! that leaves in the middle of a frame is lost on the second half. With
//! `FrameEnd` the repairs of a frame leave behind its last packet and any of
//! them mends any loss. Their number stays the same.
//!
//! The second is the receiver's. A repair names the newest packet it covers:
//! that packet has been sent, whether it arrived or not, and if it ends the
//! frame nothing follows but the other repairs of the frame. So the receiver
//! can ask as soon as they stop coming, instead of waiting to see whether
//! more of the frame arrives and then whether a repair does.

use super::{
    DeliveryMode, PendingRepair, Priority, Session, Slot, SourceMeta, MAX_PENDING_REPAIRS,
};
use crate::fec::seq_lt;

/// A frame is over when nothing of it has come for this long (µs), if its
/// last packet or a repair that covers it was seen.
const QUIET_MIN_US: u64 = 1_000;
/// The same on a slow link, where the repairs of a frame come one by one: at
/// most this long.
const QUIET_MAX_US: u64 = 8_000;
/// How long a packet missing in the middle of a frame may wait for the end of
/// it (µs). (Silence before that ends the wait: `TAIL_GRACE_US`.)
const FRAME_WAIT_US: u64 = 25_000;

/// Where the repairs of a frame go that are sent ahead of any request
/// ([`SessionConfig::repair_timing`](super::SessionConfig::repair_timing)).
///
/// Each end decides for itself and nothing is negotiated: either end works
/// with a peer of any release and any setting. Frames of one packet, audio
/// for instance, are sent and recovered the same way with both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RepairTiming {
    /// As soon as the loss rate calls for the next one, between the packets
    /// of a frame, and one or more behind its last packet. Losses are mended
    /// while a long frame still arrives, which is of use where the receiver
    /// works on parts of a frame.
    #[default]
    Spread,
    /// Behind the last packet of the frame. As many as with `Spread`, but each
    /// one mends any loss of the frame, so that more frames are complete when
    /// the last packet is in, instead of a round trip or a frame later. (Of a
    /// frame of more packets than
    /// [`fec_window`](super::SessionConfig::fec_window) this holds for the
    /// last quarter of a window, or half of one from 25 repairs per 100
    /// packets on; up to there the repairs leave as with `Spread`.)
    ///
    /// A receiver with `FrameEnd` and [`DeliveryMode::Immediate`] also asks
    /// for what is still missing about 1 ms after the last repair of the
    /// frame, instead of 4 to 12 ms after the last packet.
    FrameEnd,
}

/// How many of the last packets of a frame of `count` share the repairs behind
/// it, if a repair covers `window`: all if they fit. Behind a longer frame a
/// repair no longer covers the first packets, so every repair kept back is one
/// less for them. With few repairs that costs more than it gains, and only a
/// quarter of a window keeps them back, not half.
#[inline]
fn tail_len(count: u16, window: u16, rate_ppm: u32) -> u16 {
    if count <= window {
        count
    } else if rate_ppm < 250_000 {
        window.div_ceil(4)
    } else {
        window.div_ceil(2)
    }
}

impl Session {
    #[inline]
    pub(super) fn repairs_at_frame_end(&self) -> bool {
        self.cfg.repair_timing == RepairTiming::FrameEnd
    }

    /// Whether the repairs this packet calls for wait for the end of its
    /// frame, at `rate_ppm` repairs per million packets. (A frame of one
    /// packet has no other end.)
    #[inline]
    pub(super) fn holds_repairs(&self, meta: SourceMeta, rate_ppm: u32) -> bool {
        self.repairs_at_frame_end()
            && meta.frag_count > 1
            && meta.frag_count - meta.frag_idx
                <= tail_len(meta.frag_count, self.cfg.fec_window, rate_ppm)
    }

    /// For a packet that [`holds_repairs`](Self::holds_repairs): queues all
    /// that `fec_credit` has come to if the packet ends its frame. Until then
    /// the credit is kept. `rate_ppm` is what the packet has added to it.
    pub(super) fn schedule_fec_at_frame_end(
        &mut self,
        now_us: u64,
        last_sent_seq: u32,
        meta: SourceMeta,
        prio: Priority,
        rate_ppm: u32,
    ) {
        if meta.frag_idx + 1 < meta.frag_count {
            return;
        }
        let n = if self.closes_tails() {
            // As many as `Spread` sends before the last packet and behind it.
            self.fec_credit.saturating_sub(rate_ppm) / 1_000_000
                + self.tail_repairs(meta.frag_count) as u32
        } else {
            self.fec_credit.saturating_add(650_000) / 1_000_000
        };
        self.fec_credit = self.fec_credit.saturating_sub(n * 1_000_000);
        for _ in 0..n {
            if self.snd_proactive_repairs.len() >= MAX_PENDING_REPAIRS {
                break;
            }
            self.queue_proactive_repair(now_us, last_sent_seq, prio);
        }
    }

    /// Queues a repair over the newest packets that are sent and not too old.
    pub(super) fn queue_proactive_repair(
        &mut self,
        now_us: u64,
        last_sent_seq: u32,
        priority: Priority,
    ) {
        let max_age_us = if self.cfg.latency_us > 0 {
            self.cfg
                .latency_us
                .saturating_sub(3_000)
                .max((self.cfg.latency_us * 3) / 4)
        } else {
            u64::MAX
        };
        let avail = last_sent_seq.wrapping_sub(self.snd_first).wrapping_add(1) as usize;
        let mut w = (self.cfg.fec_window as usize).min(avail).max(1);
        let mut win_base = last_sent_seq.wrapping_sub((w - 1) as u32);
        // Time-bound the sliding window so proactive repairs never mix in
        // already-expired source packets (prevents window poisoning on low-rate
        // audio and tight-budget inter-frame boundaries).
        while w > 1 {
            match self.snd.get((win_base as usize) & self.snd_mask) {
                Some(s)
                    if s.seq == win_base && now_us.saturating_sub(s.origin_us) <= max_age_us =>
                {
                    break
                }
                _ => {
                    win_base = win_base.wrapping_add(1);
                    w -= 1;
                }
            }
        }
        let seed = self.next_seed();
        self.snd_proactive_repairs.push_back(PendingRepair {
            due_us: now_us,
            win_base,
            win_len: w as u16,
            seed,
            reactive: false,
            priority,
        });
    }

    /// Whether this receiver asks as soon as a frame is over.
    #[inline]
    pub(super) fn asks_at_frame_end(&self) -> bool {
        self.repairs_at_frame_end() && self.cfg.delivery_mode == DeliveryMode::Immediate
    }

    /// A repair says that every packet up to `win_end` has been sent: those
    /// behind the newest one that arrived are lost, not on their way. To be
    /// called before the repair is used, so that a packet it brings back
    /// counts as one that was lost. (Not where packets overtake each other.)
    pub(super) fn note_sent_up_to(&mut self, now_us: u64, win_end: u32, sent_ts_us: u32) {
        if !self.asks_at_frame_end()
            || !seq_lt(self.rcv_highest, win_end)
            || self.observed_reorder_us > 0
        {
            return;
        }
        let first = self.rcv_highest.wrapping_add(1);
        let count = win_end.wrapping_sub(self.rcv_highest);
        let ahead = win_end.wrapping_sub(self.rcv_start) as usize;
        if count > crate::fec::MAX_WINDOW as u32 || ahead >= self.ring_slots / 2 {
            return;
        }
        // Of the same frame as the newest packet: due with it.
        let same_frame = !seq_lt(self.expected_tail_seq, win_end);
        let ts = if same_frame {
            self.newest_ts_us()
        } else {
            sent_ts_us
        };
        self.record_loss_gap(now_us, first, count, ts);
        self.rcv_highest = win_end;
        self.sent_up_to = Some((win_end, ts));
        if !seq_lt(win_end, self.expected_tail_seq) {
            self.tail_armed = false;
            self.tail_deadline_us = u64::MAX;
        }
    }

    /// The timestamp of the newest packet: `rcv_highest`. If only a repair has
    /// told of it, its slot is empty or holds a much older packet.
    pub(super) fn newest_ts_us(&self) -> u32 {
        match self.sent_up_to {
            Some((seq, ts)) if seq == self.rcv_highest => ts,
            // Its slot is never one given back.
            _ => self
                .rcv
                .slot(self.rcv_highest)
                .map_or(0, |s| s.timestamp_us()),
        }
    }

    /// The last packet of a frame of several, or a repair that covers the
    /// packets up to `end`, has been taken in. If they end the frame, only its
    /// (other) repairs are still to come: what is missing is asked for once
    /// they have stopped.
    pub(super) fn note_frame_end(&mut self, now_us: u64, end: u32) {
        if !self.asks_at_frame_end() {
            return;
        }
        let again = self.frame_repair_end == end;
        if again {
            let gap = now_us
                .saturating_sub(self.frame_repair_us)
                .min(QUIET_MAX_US);
            self.frame_repair_gap_us = gap.max(self.frame_repair_gap_us * 7 / 8);
        }
        self.frame_repair_end = end;
        self.frame_repair_us = now_us;
        if self.has_holes() && !seq_lt(end, self.expected_tail_seq) {
            let quiet = (2 * self.frame_repair_gap_us + QUIET_MIN_US / 2)
                .clamp(QUIET_MIN_US, QUIET_MAX_US)
                .max(self.reorder_wait_us());
            // A frame of one packet has one repair or none: nothing to wait
            // for that would come soon.
            let later = if again { FRAME_WAIT_US } else { 0 };
            if self.holes.first_naks_at(now_us + quiet, later) {
                self.holes_due_dirty = true;
            }
        }
    }

    /// Neither the end of the frame nor a repair has come: ask now.
    pub(super) fn note_frame_cut(&mut self, now_us: u64) {
        if self.asks_at_frame_end() && self.holes.first_naks_at(now_us, 0) {
            self.holes_due_dirty = true;
        }
    }

    /// How long a packet that is missing from `first` on waits for the end of
    /// its frame before it is asked for, if the repairs that can mend it leave
    /// there.
    pub(super) fn frame_wait_us(&self, first: u32) -> Option<u64> {
        let to_end = self.expected_tail_seq.wrapping_sub(first);
        let waits = self.tail_armed && to_end < u32::from(self.cfg.fec_window);
        (waits && self.asks_at_frame_end()).then_some(FRAME_WAIT_US)
    }
}
