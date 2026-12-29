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
//! them mends any loss. At the same loss there are about as many of them
//! ([`Session::repair_rate_ppm`]).
//! From a loss of 12% on `Spread` does the same for the last packets of a
//! frame, unless a queue stands ([`Session::held_len`]).
//!
//! The second is the receiver's. A repair names the newest packet it covers:
//! that packet has been sent, whether it arrived or not, and if it ends the
//! frame nothing follows but the other repairs of the frame. So the receiver
//! can ask as soon as they stop coming, instead of waiting to see whether
//! more of the frame arrives and then whether a repair does. (It does not
//! count a packet as lost on the word of a repair alone: with a sender that
//! spreads its repairs, many of those are on their way or mended at once, and
//! the higher loss it would report calls for more repairs.)

use super::change::{MANY_PPM, QUEUE_US};
use super::rcv_slot::Slot;
use super::{
    DeliveryMode, FecMode, PendingRepair, Priority, Session, SourceMeta, MAX_PENDING_REPAIRS,
    NO_LOSS_PPM,
};
use crate::fec::{seq_lt, MAX_WINDOW};

/// A frame is over when nothing of it has come for this long (µs), if its
/// last packet or a repair that covers it was seen.
const QUIET_MIN_US: u64 = 1_000;
/// The same on a slow link, where the repairs of a frame come one by one: at
/// most this long.
const QUIET_MAX_US: u64 = 8_000;
/// How long a packet missing in the middle of a frame may wait for the end of
/// it (µs). (Silence before that ends the wait: `TAIL_GRACE_US`.)
const FRAME_WAIT_US: u64 = 25_000;
/// The most packets a repair covers if `fec_window` is smaller. A receiver
/// keeps 64 packets more behind the first missing one than its own
/// `fec_window`, and that is 32 or more in every preset.
const TWO_FRAMES: u16 = 96;
/// So many packets more than its own `fec_window` a receiver keeps behind the
/// first missing one (`fec_keep_back`): while a queue shows a repair covers as
/// many ([`Session::shows_queue`]). One with a smaller `fec_window` than the
/// sender's keeps fewer. But the repair begins at the first packet that is not
/// acknowledged, and behind a queue that is the first missing one, or close to
/// it: with 32 at the receiver and 64 at the sender as much is saved.
const KEPT_BEHIND: u16 = 64;
/// A repair covers no more than so many frames before its own, except as far
/// as `fec_window` reaches. In a queue that never drains older ones are
/// already given up, and what is missing of them is only in the way.
const FRAMES_BEFORE: u32 = 5;
/// Repairs of a longer frame cover no more than `fec_window`. Such a frame has
/// many repairs, and a wider one takes the sender more work. Measured with 5%
/// loss and 8% in bursts of 4 (EPYC 9845, 26 December 2026): with 96 packets a
/// repair the server needed as much as with `Spread` at 200 packets a frame
/// and 4% more at 330, with 64 packets a repair 1 to 4% less than `Spread` at
/// 330. (Of still longer frames the receiver has more work than
/// [`SessionLimits`](super::SessionLimits) allows a peer to cause.)
const LONG_FRAME: u16 = 200;
/// From so many packets a frame on `Spread` puts repairs between them often
/// enough to change what the receiver reports ([`Session::repair_rate_ppm`]).
const MIXED_FRAME: u16 = 8;
/// Frames of fewer packets are often lost whole, and then the repairs of the
/// next one can be the last help
/// ([`Session::is_last_help_for_frame_before`]).
const SHORT_FRAME: u16 = 16;
/// From this loss on (packets in a million) `Spread` too keeps the repairs of
/// a frame's last packets back until it ends ([`Session::held_len`]). There
/// the sender also puts a third repair behind a longer frame.
pub(super) const HEAVY_LOSS_PPM: u32 = 120_000;
/// But not while the round trip is this much longer than the shortest one (µs):
/// see [`Session::keeps_repairs_back`].
const OWN_QUEUE_US: u32 = 5_000;
/// The losses come in bursts if this many packets are lost in a row on
/// average, times 256: 1.5. (Of single losses at 30% it is 1.4.)
const BURSTS_FP8: u16 = 384;

/// Where the repairs of a frame go that are sent ahead of any request
/// ([`SessionConfig::repair_timing`](super::SessionConfig::repair_timing)).
///
/// Each end decides for itself and nothing is negotiated: either end works
/// with a peer of any release and any setting. A session that carries only
/// frames of one packet, audio for instance, sends the same with both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RepairTiming {
    /// As soon as the loss rate calls for the next one, between the packets
    /// of a frame, and one or more behind its last packet. Losses are mended
    /// while a long frame still arrives, which is of use where the receiver
    /// works on parts of a frame.
    ///
    /// From a reported loss of 12% on, and with [`DeliveryMode::Immediate`],
    /// those of the last packets of a frame, half of
    /// [`fec_window`](super::SessionConfig::fec_window), leave behind it. (Not
    /// while the round trip is 5 ms or more above the shortest one: a queue.)
    #[default]
    Spread,
    /// Behind the last packet of the frame. About as many as with `Spread`, but
    /// each one mends any loss of the frame, so that more frames are complete when
    /// the last packet is in, instead of a round trip or a frame later.
    ///
    /// With [`DeliveryMode::Immediate`] each also covers the frames before, as
    /// far as the receiver has not acknowledged them: up to twice
    /// [`fec_window`](super::SessionConfig::fec_window), and no more than 96
    /// packets if `fec_window` is smaller. It reaches back five frames at most,
    /// unless `fec_window` is more than they are. And if it would cover less than
    /// half of what is not acknowledged of a frame more than twice as long, as a
    /// keyframe, it covers `fec_window` or twice the length of its own frame.
    /// (The repairs of a frame of more than 200 packets, or of a single one,
    /// cover `fec_window`.) Of a frame of more than two thirds of what a repair
    /// covers, only the last quarter keeps its repairs back, or the last half
    /// from 25 repairs per 100 packets on; up to there they leave as with
    /// `Spread`. With playout-time delivery frames of more than two thirds of
    /// `fec_window` are sent as with `Spread`.
    ///
    /// While the link seems to drop what does not fit its queue it is
    /// different, for the sake of keyframes: the reports call for 40 or more
    /// repairs per 100 packets, and the round trip is 2 ms or more above the
    /// shortest one. Then each covers up to `fec_window` and 64 packets, also of
    /// a long frame before. A frame of up to so many packets goes before all its
    /// repairs, and the five frames behind one more than twice as long send
    /// theirs as with `Spread`. (Frames of one packet, such as audio, do not
    /// count.)
    ///
    /// A receiver with `FrameEnd` and [`DeliveryMode::Immediate`] also asks
    /// for what is still missing about 1 ms after the last repair of the
    /// frame, instead of 4 to 12 ms after the last packet.
    FrameEnd,
}

impl Session {
    #[inline]
    pub(super) fn repairs_at_frame_end(&self) -> bool {
        self.cfg.repair_timing == RepairTiming::FrameEnd
    }

    /// Whether the link seems to drop what does not fit its queue: the round
    /// trip is longer than the shortest one by `QUEUE_US`, and either the
    /// reports call for `MANY_PPM` repairs or more, or requests so far have
    /// named long frames only.
    ///
    /// Then it is the long frames that are lost, and the keyframes among them.
    /// A queue passes what comes first. So with `FrameEnd` a long frame goes
    /// before its repairs ([`holds_whole_frame`](Self::holds_whole_frame)).
    /// What is missing of it is its end, many packets in a row, and the frames
    /// behind it have to bring it: their repairs reach back as far as the
    /// receiver keeps packets ([`repair_window`](Self::repair_window)) and leave
    /// between their packets, not behind all of them, where the queue is full
    /// again ([`follows_long_frame`](Self::follows_long_frame)).
    ///
    /// On a link that only loses packets, and passes a frame in less than 2 ms,
    /// the round trip stays short, and nothing of this happens. (Nor with a
    /// fixed rate of repairs, which says nothing about the link.) On a slower
    /// one, or once the path has become longer, a high loss alone looks the
    /// same. That costs some work, and few frames are late for it.
    #[inline]
    fn shows_queue(&self) -> bool {
        self.asks_at_frame_end()
            && self.cfg.fec_mode == FecMode::Adaptive
            && self.rtt.srtt_us() >= self.rtt.min_rtt_us().saturating_add(QUEUE_US)
            && (self.target_proactive_fec_ppm(Priority::Ref) >= MANY_PPM
                || self.snd_doubt.has_long_loss())
    }

    /// Whether one of the frames that repairs reach back to is more than twice
    /// as long as the one that `last_sent_seq`, its packet `meta`, belongs to.
    /// (What is acknowledged or given up is no longer in `snd`.) Frames of one
    /// packet do not count, or two frames of audio for each of video would leave
    /// the keyframe to the next two frames of video, not five.
    fn follows_long_frame(&self, last_sent_seq: u32, meta: SourceMeta) -> bool {
        let mut last = last_sent_seq.wrapping_sub(u32::from(meta.frag_idx) + 1);
        let long = 2 * u32::from(meta.frag_count);
        let mut frames = 0;
        for _ in 0..KEPT_BEHIND {
            let slot = self.snd.get(last as usize & self.snd_mask);
            let Some(before) = slot.filter(|s| s.seq == last) else {
                return false;
            };
            if u32::from(before.frag_count) > long {
                return true;
            }
            frames += u32::from(before.frag_count > 1);
            if frames == FRAMES_BEFORE {
                return false;
            }
            last = last.wrapping_sub(u32::from(before.frag_idx) + 1);
        }
        false
    }

    /// How many packets a repair covers at most that is sent for a frame of
    /// `count`: with `FrameEnd` and immediate delivery up to twice
    /// `fec_window`, where the frame is not longer than `LONG_FRAME`. While a
    /// queue shows it is `fec_window` and `KEPT_BEHIND`.
    ///
    /// Over a round trip longer than the time between two frames nothing else
    /// can still mend the frames before when this one comes. With `Spread` the
    /// repairs early in a frame do that. Behind the frame a window of
    /// `fec_window` no longer reaches back far enough. (At emission the window
    /// loses what the receiver has acknowledged by then: on a short way, and
    /// without loss, it covers no more for this.)
    #[inline]
    pub(super) fn repair_window(&self, count: u16) -> u16 {
        let window = self.cfg.fec_window;
        if !self.asks_at_frame_end() || !(2..=LONG_FRAME).contains(&count) {
            return window;
        }
        if self.shows_queue() {
            return window.saturating_add(KEPT_BEHIND).min(MAX_WINDOW as u16);
        }
        TWO_FRAMES.min(window.saturating_mul(2)).max(window)
    }

    /// How many packets a repair covers that is queued behind `last_sent_seq`,
    /// a packet of the frame `meta`, when `avail` packets are not acknowledged.
    ///
    /// Behind a keyframe that did not fit the queue of the link its end is
    /// missing, and all repairs behind it too. The frames that follow are its
    /// last help, so their repairs reach back beyond the frame before. But a
    /// repair that covers only a small part of so long a frame may have more
    /// missing packets in it than the others can make up for, and then it mends
    /// nothing of its own frame either. So it does not reach further back for
    /// less than half of a frame more than twice as long. (Except while a queue
    /// shows: then nothing else brings the end of that frame.)
    ///
    /// `fec_window` and twice the length of its frame it covers in any case.
    /// Where a link only loses packets that is the last help for the end of a
    /// keyframe: with less, those of 180 and 240 packets were lost for good.
    fn covered(&self, last_sent_seq: u32, meta: SourceMeta, avail: u32) -> u32 {
        let window = u32::from(self.window_behind(meta)).min(avail);
        if !self.asks_at_frame_end() || !(2..=LONG_FRAME).contains(&meta.frag_count) {
            return window;
        }
        let base = self.cfg.fec_window;
        let normal = TWO_FRAMES.min(base.saturating_mul(2)).max(base);
        let queue = self.shows_queue();
        let for_long = queue && self.follows_long_frame(last_sent_seq, meta);
        let window = if queue && !for_long && meta.frag_count <= normal {
            window.min(u32::from(normal))
        } else {
            window
        };
        // The packets of this frame and of those before it, frame by frame.
        let mut own = u32::from(meta.frag_idx) + 1;
        let mut frames = 0;
        while frames < FRAMES_BEFORE {
            if own >= window {
                return window;
            }
            let last = last_sent_seq.wrapping_sub(own);
            let slot = self.snd.get(last as usize & self.snd_mask);
            let Some(before) = slot.filter(|s| s.seq == last) else {
                return window;
            };
            let count = u32::from(before.frag_idx) + 1;
            if before.frag_count > 2 * meta.frag_count
                && 2 * (window - own) < count.min(avail - own)
                && !for_long
            {
                break;
            }
            own += count;
            // (Of one packet: see `follows_long_frame`.)
            frames += u32::from(before.frag_count > 1 || !for_long);
        }
        let near = self.cfg.fec_window.max(2 * meta.frag_count);
        own.max(u32::from(near)).min(window)
    }

    /// How many of the last packets of a frame of `count` share the repairs
    /// behind it: all up to two thirds of the window of a repair, or up to the
    /// whole of it while a queue shows. Behind a
    /// longer frame a repair covers less and less of what came before, so every
    /// repair kept back is one less for that. With few repairs that costs more
    /// than it gains, and only a quarter of a window keeps them back, not half.
    ///
    /// With playout-time delivery and no time to ask, the repairs of the next
    /// frame are the last help, if they leave early in it and their window
    /// reaches back. Of frames of more than two thirds of a window as many are
    /// lost without that as better places save, or more: none is kept back.
    #[inline]
    fn tail_len(&self, count: u16, rate_ppm: u32) -> u16 {
        let window = self.repair_window(count);
        if self.holds_whole_frame(count) {
            count
        } else if self.cfg.delivery_mode != DeliveryMode::Immediate {
            0
        } else if rate_ppm < 250_000 {
            window.div_ceil(4)
        } else {
            window.div_ceil(2)
        }
    }

    #[inline]
    fn holds_whole_frame(&self, count: u16) -> bool {
        let window = self.repair_window(count);
        u32::from(count) * 3 <= u32::from(window) * 2 || (count <= window && self.shows_queue())
    }

    /// Whether any repairs wait for the end of their frame, with immediate
    /// delivery: with `FrameEnd`, or because the receiver reports a loss of
    /// `HEAVY_LOSS_PPM` or more and no queue stands. (That loss, also while the
    /// sender doubts it: `change.rs` decides how many repairs there are, not
    /// where they go.)
    ///
    /// A full queue drops what comes last, so with the repairs behind the frame
    /// it drops them and not the packets, and the receiver reports less loss.
    /// The sender then did not see that the loss came of its own repairs, and
    /// sent 1.6 for each packet for seconds after the link was wide again.
    /// (2 ms are too few: with 256 viewers on a server the round trip varies by
    /// as much, and two thirds of what this is good for were gone.)
    #[inline]
    pub(super) fn keeps_repairs_back(&self) -> bool {
        self.cfg.delivery_mode == DeliveryMode::Immediate
            && (self.repairs_at_frame_end()
                || (self.peer_loss_ppm >= HEAVY_LOSS_PPM
                    && self.rtt.srtt_us() < self.rtt.min_rtt_us().saturating_add(OWN_QUEUE_US)))
    }

    /// How many of the last packets of a frame of `count` share the repairs
    /// behind it, with either setting.
    ///
    /// With `Spread` none do up to a loss of 12%. From there on it is half of
    /// `fec_window`. The repairs among a frame's last packets cannot mend what
    /// is lost behind them, and at such a loss the two or three behind the
    /// frame are often too few for it: the frame waits for the next one or for
    /// a repeat. As many repairs, but these last ones all behind the frame,
    /// leave a third to a half as many frames late, in the simulator and in
    /// steady state (`examples/frame_delay.rs`, 15%, 90 ms, 48 to 330 packets).
    /// Before these packets a long frame has its repairs between them as ever.
    ///
    /// A loss reported now above and now below the line does no harm: what is
    /// kept back stays in `fec_credit` and leaves with the next packet, and the
    /// share of late frames lies between those of the two ways.
    #[inline]
    fn held_len(&self, count: u16, rate_ppm: u32) -> u16 {
        if self.repairs_at_frame_end() {
            self.tail_len(count, rate_ppm)
        } else if self.keeps_repairs_back() {
            count.min(self.cfg.fec_window.div_ceil(2))
        } else {
            0
        }
    }

    /// How many packets a repair covers that is queued when `meta` has been
    /// sent.
    ///
    /// Of a frame longer than `fec_window` the ones that `Spread` keeps back
    /// reach as far back as the first of them would have among the packets.
    /// Without that nothing covered the packets just before a window once the
    /// frame was over. If more was missing there than the repairs up to then
    /// had made up for, the frame waited a round trip: with 330 packets, 15%
    /// loss in bursts of 1.6 and 90 ms 0.26% of the frames and not 0.05%.
    #[inline]
    fn window_behind(&self, meta: SourceMeta) -> u16 {
        let count = meta.frag_count;
        let window = self.repair_window(count);
        if self.repairs_at_frame_end() || meta.frag_idx + 1 < count || count <= window {
            return window;
        }
        let held = self.held_len(count, 0);
        window.saturating_add(held).min(TWO_FRAMES).max(window)
    }

    /// How many repairs per million packets go with a frame of `count`.
    ///
    /// The rates are set by what a receiver reports whose sender spreads the
    /// repairs, and that is less than what is lost. Repairs between the
    /// packets of a frame are part of its bursts, so fewer of its own packets
    /// are missing in a row, and one right behind a lost packet can mend it
    /// before the receiver counts it. When all repairs leave behind the frame,
    /// the receiver sees every loss at its full length, and the sender would
    /// answer with up to a fifth more repairs. On a link that is nearly full
    /// they are lost too, and call for more still. So take off what the
    /// receiver would not have seen: in the simulator 2 to 15% of the loss and
    /// a fifth to a quarter of a burst beyond its first packet. (A little more
    /// is taken off the burst, for as many packets as with `Spread` or fewer.)
    #[inline]
    pub(super) fn repair_rate_ppm(&self, priority: Priority, count: u16) -> u32 {
        let rate_ppm = self.target_proactive_fec_ppm(priority);
        if rate_ppm == 0 || count < MIXED_FRAME || !self.keeps_repairs_back() {
            return rate_ppm;
        }
        // Of a longer frame only the end is like that.
        let held = u32::from(self.held_len(count, rate_ppm)) * 256 / u32::from(count);
        let (loss, burst) = (self.peer_loss_ppm, self.peer_burst_fp8);
        let beyond = u32::from(burst.saturating_sub(256));
        let burst = burst - (beyond * 3 / 10 * held / 256) as u16;
        let loss = loss - loss / 20 * held / 256;
        self.proactive_fec_ppm(priority, loss.max(NO_LOSS_PPM), burst)
    }

    /// Whether the repairs of this frame are the last that can still complete
    /// the frame before it: that one is not acknowledged and still of use, but
    /// if the receiver asks when this frame arrives, it gets no answer
    /// (`late_limit_us`). Then they had better not leave all together, where
    /// one burst takes them all. That counts for frames of a few packets,
    /// which are often lost whole; a longer one loses less with its repairs
    /// behind it also here. (The budget is then longer than the time between
    /// two frames, by less than three quarters of a round trip.) It goes by
    /// when the two frames were handed over, so the pacer has no say in it.
    ///
    /// Not where the losses are single ones, which take one repair as well as
    /// another. With 10% of them half as many frames again came too late.
    ///
    /// Not where `rate_ppm`, what `Spread` would send, is `MANY_PPM` or more.
    /// So many outlast a burst together too. And after a link was too narrow
    /// they fill its queue, `FrameEnd` lets go of them soon, and `Spread` does
    /// not: it kept each frame half a frame interval longer for good.
    pub(super) fn is_last_help_for_frame_before(
        &self,
        last_sent_seq: u32,
        meta: SourceMeta,
        rate_ppm: u32,
    ) -> bool {
        if !(2..SHORT_FRAME).contains(&meta.frag_count)
            || rate_ppm >= MANY_PPM
            || self.peer_burst_fp8 < BURSTS_FP8
            || !self.asks_at_frame_end()
        {
            return false;
        }
        // (What is acknowledged or given up is no longer in `snd`.)
        let before = last_sent_seq.wrapping_sub(u32::from(meta.frag_idx) + 1);
        let origin_us = |seq: u32| {
            let slot = self.snd.get(seq as usize & self.snd_mask);
            slot.filter(|s| s.seq == seq).map(|s| s.origin_us)
        };
        let (Some(before), Some(this)) = (origin_us(before), origin_us(last_sent_seq)) else {
            return false;
        };
        let age = this.saturating_sub(before);
        age < self.cfg.latency_us && age + u64::from(self.rtt.srtt_us()) > self.late_limit_us()
    }

    /// Whether the repairs this packet calls for wait for the end of its
    /// frame, at `rate_ppm` repairs per million packets, when `last_sent_seq`,
    /// its packet `meta`, has been sent. (A frame of one packet has no other
    /// end.)
    #[inline]
    pub(super) fn holds_repairs(
        &self,
        last_sent_seq: u32,
        meta: SourceMeta,
        rate_ppm: u32,
    ) -> bool {
        meta.frag_count > 1
            && meta.frag_count - meta.frag_idx <= self.held_len(meta.frag_count, rate_ppm)
            && !(self.shows_queue() && self.follows_long_frame(last_sent_seq, meta))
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
        // Of a frame whose last packet never comes (a relay sends on what it
        // has) the credit stays: no more of it than one frame can save up.
        let held = self.held_len(meta.frag_count, rate_ppm);
        let most = 1_000_000 + (u32::from(held) + 1) * rate_ppm;
        self.fec_credit = self.fec_credit.min(most);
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
            self.queue_proactive_repair(now_us, last_sent_seq, meta, prio);
        }
    }

    /// Queues a repair over the newest packets that are sent and not too old,
    /// for the frame that `last_sent_seq` belongs to.
    pub(super) fn queue_proactive_repair(
        &mut self,
        now_us: u64,
        last_sent_seq: u32,
        meta: SourceMeta,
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
        let avail = last_sent_seq.wrapping_sub(self.snd_first).wrapping_add(1);
        let mut w = self.covered(last_sent_seq, meta, avail).max(1);
        let mut win_base = last_sent_seq.wrapping_sub(w - 1);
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

    /// Whether the sender sends repairs ahead of any request, as far as this
    /// receiver can tell: the last one is not long ago. If they come behind a
    /// frame, it is a whole frame interval old when the next frame begins: at
    /// 10 frames a second, 100 ms.
    #[inline]
    pub(super) fn expects_repairs(&self, now_us: u64) -> bool {
        let recent_us = if self.asks_at_frame_end() && self.newest_frame_has_end() {
            250_000
        } else {
            100_000
        };
        self.last_proactive_repair_us > 0
            && now_us.saturating_sub(self.last_proactive_repair_us) < recent_us
    }

    /// The last packet of a frame of several, or a repair that covers the
    /// packets up to `end`, has been taken in. If they end the frame, only its
    /// (other) repairs are still to come: what is missing is asked for once
    /// they have stopped.
    pub(super) fn note_frame_end(&mut self, now_us: u64, end: u32) {
        if !self.asks_at_frame_end() || !self.newest_frame_has_end() {
            return;
        }
        if self.frame_repair_end == end {
            let gap = now_us
                .saturating_sub(self.frame_repair_us)
                .min(QUIET_MAX_US);
            self.frame_repair_gap_us = gap.max(self.frame_repair_gap_us * 7 / 8);
        }
        self.frame_repair_end = end;
        self.frame_repair_us = now_us;
        if seq_lt(end, self.expected_tail_seq) {
            return;
        }
        let quiet = (2 * self.frame_repair_gap_us + QUIET_MIN_US / 2)
            .clamp(QUIET_MIN_US, QUIET_MAX_US)
            .max(self.reorder_wait_us());
        if self.tail_armed {
            // What ends the frame was sent and did not come: it is given up
            // for lost when the repairs stop, not after `TAIL_GRACE_US`.
            self.tail_deadline_us = now_us + quiet;
        }
        // Without repairs on the way there is nothing to wait for: sooner than
        // it would have asked, but not later.
        let wait = if self.expects_repairs(now_us) && !self.repairs_overtake_frames() {
            FRAME_WAIT_US
        } else {
            0
        };
        if self.has_holes() && self.holes.first_naks_at(now_us + quiet, wait) {
            self.holes_due_dirty = true;
        }
    }

    /// Whether the newest frame has several packets. One of a single packet,
    /// as audio, has no end to wait for, and its repairs come at any time.
    #[inline]
    fn newest_frame_has_end(&self) -> bool {
        self.newest_frame_seq != self.expected_tail_seq
    }

    /// Whether packets overtake each other so widely that a frame still comes
    /// in behind its repairs. Then a repair says nothing about its end, and
    /// each one would put a request off once more.
    #[inline]
    fn repairs_overtake_frames(&self) -> bool {
        self.reorder_wait_us() > QUIET_MAX_US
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
    pub(super) fn frame_wait_us(&self, now_us: u64, first: u32) -> Option<u64> {
        if !self.asks_at_frame_end() {
            return None;
        }
        if self.is_too_late_to_wait(now_us, first) {
            return Some(0);
        }
        let to_end = self.expected_tail_seq.wrapping_sub(first);
        let waits = self.tail_armed && to_end < u32::from(self.cfg.fec_window);
        (waits && !self.repairs_overtake_frames()).then_some(FRAME_WAIT_US)
    }

    /// Whether packets are missing from a frame before the newest one, and to
    /// wait for the end of the newest could cost them the last request that is
    /// still answered. A frame that is lost whole shows only when the next one
    /// begins, and by then its time may be nearly over: with a budget of 70 ms,
    /// 24 frames a second and a 40 ms round trip a request 1 ms later came too
    /// late. How old the frame is the receiver cannot know, only that it is
    /// newer than the last packet that arrived before it.
    fn is_too_late_to_wait(&self, now_us: u64, first: u32) -> bool {
        if !self.newest_frame_has_end() || !seq_lt(first, self.newest_frame_seq) {
            return false;
        }
        let Some(last) = self.rcv.slot(self.rcv_highest) else {
            return false;
        };
        let due_us = self.playout.delivery_time_us(last.timestamp_us());
        let answered_us = (now_us + u64::from(self.rtt.srtt_us())) as i64;
        due_us - answered_us < FRAME_WAIT_US as i64
    }
}

#[cfg(test)]
mod tests {
    use super::super::SessionConfig;
    use super::*;
    use crate::wire::{CommonHeader, PacketType, RepairHeader};

    /// The rate for a frame of `count` after a report of this loss (packets
    /// of a million) and mean burst (packets).
    fn rate(timing: RepairTiming, count: u16, loss_ppm: u32, burst: u16) -> u32 {
        let mut s = Session::new(SessionConfig {
            fec_window: 48,
            repair_timing: timing,
            delivery_mode: DeliveryMode::Immediate,
            ..SessionConfig::mesh_video(200_000)
        });
        s.peer_loss_ppm = loss_ppm;
        s.peer_burst_fp8 = burst * 256;
        s.repair_rate_ppm(Priority::Ref, count)
    }

    /// Single losses at 5%: 2.4 repairs for each packet lost and 4.8% on top.
    /// Of a frame that is held back as a whole a twentieth of the loss is
    /// taken off, of a longer one in proportion to the part held back.
    #[test]
    fn a_twentieth_is_taken_off_the_loss_as_far_as_the_frame_is_held_back() {
        use RepairTiming::{FrameEnd, Spread};
        for count in [2, 8, 40, 330] {
            assert_eq!(rate(Spread, count, 50_000, 1), 168_000, "{count}");
        }
        for (count, loss_ppm) in [
            (7, 50_000),
            (8, 47_500),
            (16, 47_500),
            (40, 47_500),
            (64, 47_500),
            // Held back: the last 24 of 120, and the last 12 of 330.
            (120, 50_000 - 2_500 * 51 / 256),
            (330, 50_000 - 2_500 * 9 / 256),
        ] {
            let want = loss_ppm * 240 / 100 + 48_000;
            assert_eq!(rate(FrameEnd, count, 50_000, 1), want, "{count}");
        }
    }

    /// Bursts of 4 at 2%: three tenths of what is beyond the first packet are
    /// taken off, again in proportion to the part held back.
    #[test]
    fn three_tenths_are_taken_off_a_burst_as_far_as_the_frame_is_held_back() {
        use RepairTiming::{FrameEnd, Spread};
        let want = |loss_ppm: u32, beyond_fp8: u32| {
            loss_ppm * 240 / 100 + 48_000 + beyond_fp8 * loss_ppm / 192
        };
        for count in [2, 8, 40, 330] {
            assert_eq!(rate(Spread, count, 20_000, 4), want(20_000, 768), "{count}");
        }
        for (count, held) in [(8, 256), (40, 256), (64, 256), (120, 51), (330, 9)] {
            let loss_ppm = 20_000 - 1_000 * held / 256;
            let beyond = 768 - 230 * held / 256;
            let got = rate(FrameEnd, count, 20_000, 4);
            assert_eq!(got, want(loss_ppm, beyond), "{count}");
        }
    }

    /// A loss of 0.1% or more is answered. What is taken off must not hide
    /// one that is just above that.
    #[test]
    fn a_loss_just_above_the_threshold_still_brings_repairs() {
        use RepairTiming::FrameEnd;
        for loss_ppm in [1_000, 1_020, 1_052] {
            assert_eq!(rate(FrameEnd, 40, loss_ppm, 1), 50_400, "{loss_ppm}");
        }
        assert_eq!(rate(FrameEnd, 40, 999, 1), 0);
    }

    /// A sender with `FrameEnd` that is told of this loss, and whose round trip
    /// has grown from 90 ms by `queue_us`.
    fn behind_a_queue(window: u16, loss_ppm: u32, queue_us: u32) -> Session {
        let mut s = Session::new(SessionConfig {
            fec_window: window,
            max_bw_bps: 0,
            repair_timing: RepairTiming::FrameEnd,
            ..SessionConfig::mesh_video(200_000)
        });
        s.peer_loss_ppm = loss_ppm;
        s.seed_rtt_us(90_000);
        while s.rtt.srtt_us() < 90_000 + queue_us {
            s.rtt.update(u64::from(s.rtt.srtt_us()) + 8);
        }
        assert_eq!(s.rtt.srtt_us(), 90_000 + queue_us);
        s
    }

    /// Repairs reach as far back as a receiver keeps packets while the reports
    /// call for 40 per 100 and the round trip is 2 ms longer than it was, and
    /// only then. Up to that length a frame goes before its repairs.
    #[test]
    fn a_queue_widens_the_repairs() {
        for (window, ever, queue) in [(32, 64, 96), (48, 96, 112), (64, 96, 128), (256, 256, 256)] {
            let width = |loss_ppm, queue_us, count| {
                behind_a_queue(window, loss_ppm, queue_us).repair_window(count)
            };
            assert_eq!(width(300_000, 2_000, 14), queue);
            assert_eq!(width(300_000, 1_999, 14), ever);
            assert_eq!(width(100_000, 2_000, 14), ever);
            assert_eq!(width(300_000, 2_000, LONG_FRAME), queue);
            assert_eq!(width(300_000, 2_000, LONG_FRAME + 1), window);
            assert_eq!(width(300_000, 2_000, 1), window);
        }
        for (queue_us, longest) in [(1_999, 64), (2_000, 128)] {
            let s = behind_a_queue(64, 300_000, queue_us);
            assert!(s.holds_whole_frame(longest) && !s.holds_whole_frame(longest + 1));
        }
        let mut s = behind_a_queue(64, 300_000, 2_000);
        s.cfg.fec_mode = FecMode::FixedPpm(400_000);
        assert_eq!(s.repair_window(14), 96);
        // Not with playout-time delivery either: two thirds of a window.
        let mut s = behind_a_queue(64, 300_000, 2_000);
        s.cfg.delivery_mode = DeliveryMode::Tsbpd;
        assert!(s.holds_whole_frame(42) && !s.holds_whole_frame(43));
    }

    /// Behind a queue the repairs of the five frames after a keyframe leave
    /// between their packets, and each of them reaches back over 128 packets,
    /// also where that is less than half of the keyframe. Those of the keyframe,
    /// of the sixth frame, and of all of them without a queue leave behind the
    /// last packet.
    #[test]
    fn behind_a_queue_five_frames_repair_the_keyframe_before_them() {
        for (key, queue_us, widest, among) in [
            (84, 2_000, 98, 5),
            (240, 2_000, 128, 5),
            // Without one: two frames.
            (240, 1_999, 80, 0),
        ] {
            let mut s = behind_a_queue(64, 300_000, queue_us);
            let packets = key / 6;
            let mut buf = [0; crate::session::MAX_DATAGRAM_LEN];
            for id in 0..7u32 {
                let now = 40_000 * u64::from(id) / 3;
                let count = if id == 0 { key } else { packets };
                for i in 0..count {
                    let _ = s.send_unit(now, id, i, count, Priority::Ref, &[7; 1_000]);
                }
                let (mut media, mut before_the_end) = (0, 0);
                while let Some((_, n)) = s.poll_transmit(now, &mut buf) {
                    let h = CommonHeader::decode(&buf[..n]).unwrap();
                    if h.pkt_type != PacketType::CodedRepair {
                        media += 1;
                        continue;
                    }
                    let r = RepairHeader::decode_with_common(h, &buf[..n]).unwrap();
                    before_the_end += usize::from(media < count);
                    if id == 1 {
                        let covered = (key + media).min(widest);
                        assert_eq!(r.win_len, covered, "{key}, {queue_us}: {media}");
                    }
                }
                assert_eq!(media, count);
                if id > 0 {
                    assert_eq!(before_the_end > 0, id <= among, "{key}, {queue_us}: {id}");
                }
            }
        }
    }

    /// Audio between the frames does not count: with two packets of it behind
    /// each frame it is still five frames that repair the keyframe, and as far
    /// back as without. A frame up to twice as long as the others is no
    /// keyframe: behind it nothing changes.
    #[test]
    fn five_frames_repair_a_keyframe_also_with_audio_between_them() {
        for (first, sounds, among) in [(84, 0, 5), (84, 2, 5), (28, 0, 0), (28, 2, 0)] {
            let mut s = behind_a_queue(64, 300_000, 2_000);
            let mut buf = [0; crate::session::MAX_DATAGRAM_LEN];
            for id in 0..7u32 {
                let now = 40_000 * u64::from(id) / 3;
                let count = if id == 0 { first } else { 14 };
                for i in 0..count {
                    let _ = s.send_unit(now, 3 * id, i, count, Priority::Ref, &[7; 1_000]);
                }
                let (mut media, mut before_the_end, mut covered) = (0, 0, 0);
                while let Some((_, n)) = s.poll_transmit(now, &mut buf) {
                    let h = CommonHeader::decode(&buf[..n]).unwrap();
                    if h.pkt_type != PacketType::CodedRepair {
                        media += 1;
                        continue;
                    }
                    before_the_end += usize::from(media < count);
                    let r = RepairHeader::decode_with_common(h, &buf[..n]).unwrap();
                    covered = r.win_len;
                }
                assert_eq!(media, count);
                if id > 0 {
                    assert_eq!(before_the_end > 0, id <= among, "{first}, {sounds}: {id}");
                    // All since the first frame, or as many as a receiver keeps
                    // (for a keyframe; a non-keyframe keeps the normal window).
                    let sent = first + id as u16 * 14 + (id as u16) * sounds;
                    if id <= 5 && among > 0 {
                        assert_eq!(covered, sent.min(128), "{first}, {sounds}: {id}");
                    } else if id <= 5 {
                        assert!(covered <= 96, "{first}, {sounds}: {id}: {covered}");
                    }
                }
                for i in 0..u32::from(sounds) {
                    let _ = s.send_unit(now, 3 * id + 1 + i, 0, 1, Priority::Audio, &[7; 100]);
                }
                while s.poll_transmit(now, &mut buf).is_some() {}
            }
        }
    }

    /// Even when overall reported loss stays below `MANY_PPM` (a light squeeze
    /// where ordinary frames fit the queue and only keyframes overflow), long-
    /// frame-only loss reports engage queue handling while the queue stands.
    #[test]
    fn a_light_squeeze_with_long_frame_losses_widens_repairs() {
        let mut s = behind_a_queue(64, 100_000, 2_000);
        assert_eq!(s.repair_window(14), 96);
        assert!(!s.holds_whole_frame(84));
        // Simulate a long-frame-only NAK recorded by `Doubt`.
        let mut buf = [0; crate::session::MAX_DATAGRAM_LEN];
        for id in 0..4u32 {
            let now = 10_000 * u64::from(id);
            let count = if id == 3 { 84 } else { 14 };
            for i in 0..count {
                let _ = s.send_unit(now, id, i, count, Priority::Ref, &[7; 1_000]);
            }
            while s.poll_transmit(now, &mut buf).is_some() {}
        }
        let key_seq = s.snd_next_new - 1;
        s.count_asked(&[(key_seq, Priority::Idr, false, 100_000)]);
        assert!(s.snd_doubt.has_long_loss());
        assert_eq!(s.repair_window(14), 128);
        assert!(s.holds_whole_frame(84));
        // Once the queue drains, queue widening turns off.
        s.seed_rtt_us(90_000);
        assert_eq!(s.repair_window(14), 96);
    }

    /// Behind a queue, only frames following a keyframe (or a frame longer than
    /// the normal window) widen their repair coverage beyond the normal window;
    /// later P-frames in the GOP keep normal coverage and count audio frames,
    /// avoiding unnecessary GF(256) encode work.
    #[test]
    fn frames_past_a_keyframe_keep_the_normal_repair_window() {
        let mut s = behind_a_queue(64, 300_000, 2_000);
        let mut buf = [0; crate::session::MAX_DATAGRAM_LEN];
        let mut widths = Vec::new();
        for id in 0..8u32 {
            let now = 40_000 * u64::from(id) / 3;
            let count = if id == 0 { 84 } else { 14 };
            for i in 0..count {
                let _ = s.send_unit(now, 3 * id, i, count, Priority::Ref, &[7; 1_000]);
            }
            let mut last_w = 0;
            while let Some((_, n)) = s.poll_transmit(now, &mut buf) {
                let h = CommonHeader::decode(&buf[..n]).unwrap();
                if h.pkt_type == PacketType::CodedRepair {
                    last_w = RepairHeader::decode_with_common(h, &buf[..n]).unwrap().win_len;
                }
            }
            widths.push(last_w);
            for i in 0..2u32 {
                let _ = s.send_unit(now, 3 * id + 1 + i, 0, 1, Priority::Audio, &[7; 100]);
            }
            while s.poll_transmit(now, &mut buf).is_some() {}
        }
        // Frames 1..=5 follow the keyframe and widen to cover it (up to 128).
        assert_eq!(widths[1], 100);
        assert_eq!(widths[5], 128);
        // Frames 6 and 7 are past the keyframe: audio counts again and coverage
        // drops back to fec_window (64) instead of staying at 128.
        assert_eq!(widths[6], 64, "widths: {widths:?}");
        assert_eq!(widths[7], 64, "widths: {widths:?}");
    }

    /// `Spread` keeps repairs back from a loss of 12% on, while the round trip
    /// is less than 5 ms above the shortest one. With a queue they leave as
    /// ever: `tests/link_change.rs` has what that is for.
    #[test]
    fn a_queue_ends_what_a_heavy_loss_does() {
        let held = |timing, loss_ppm, rtt_us: u32| {
            let mut s = Session::new(SessionConfig {
                fec_window: 48,
                repair_timing: timing,
                delivery_mode: DeliveryMode::Immediate,
                ..SessionConfig::mesh_video(200_000)
            });
            s.peer_loss_ppm = loss_ppm;
            s.seed_rtt_us(20_000);
            while s.rtt.srtt_us() < rtt_us {
                s.rtt.update(u64::from(s.rtt.srtt_us()) + 8);
            }
            assert_eq!((s.rtt.srtt_us(), s.rtt.min_rtt_us()), (rtt_us, 20_000));
            s.held_len(40, 0)
        };
        use RepairTiming::{FrameEnd, Spread};
        assert_eq!(held(Spread, 120_000, 20_000), 24);
        assert_eq!(held(Spread, 120_000, 24_999), 24);
        assert_eq!(held(Spread, 120_000, 25_000), 0);
        assert_eq!(held(Spread, 119_999, 20_000), 0);
        assert_eq!(held(FrameEnd, 0, 25_000), 40);
    }

    /// With `FrameEnd` + `Immediate`, repairs behind a queue reach back up to
    /// `fec_window + KEPT_BEHIND` (capped at `MAX_WINDOW`), so a keyframe tail
    /// drop wider than `fec_window` is still healable and must count toward
    /// reported loss; a blackout beyond that reach stays excluded as an outage.
    /// `Spread` keeps the original `fec_window.max(48)` outage threshold.
    #[test]
    fn frame_end_counts_healable_keyframe_tail_drops_toward_loss() {
        use RepairTiming::{FrameEnd, Spread};
        let loss_after_gap = |timing: RepairTiming, gap: u16| -> u32 {
            let cfg = SessionConfig {
                fec_window: 48,
                max_bw_bps: 0,
                repair_timing: timing,
                delivery_mode: DeliveryMode::Immediate,
                ..SessionConfig::mesh_video(200_000)
            };
            let (mut tx, mut rx) = (Session::new(cfg.clone()), Session::new(cfg));
            let mut buf = [0; crate::session::MAX_DATAGRAM_LEN];
            let key_len = 84u16;
            for i in 0..key_len {
                let _ = tx.send_unit(0, 0, i, key_len, Priority::Idr, &[7; 200]);
            }
            for i in 0..14u16 {
                let _ = tx.send_unit(40_000, 1, i, 14, Priority::Ref, &[7; 200]);
            }
            for i in 0..gap {
                let _ = tx.send_unit(80_000, 2, i, gap, Priority::Ref, &[7; 200]);
            }
            for i in 0..14u16 {
                let _ = tx.send_unit(120_000, 3, i, 14, Priority::Ref, &[7; 200]);
            }
            // Drop `gap` consecutive packets starting after the first 29 of the
            // keyframe (for gap <= 55) or the whole middle frame (for gap > 55).
            let drop_lo = if gap <= 55 { 29u32 } else { u32::from(key_len) + 14 };
            let drop_hi = drop_lo + u32::from(gap);
            let mut now = 0u64;
            while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
                let h = CommonHeader::decode(&buf[..n]).unwrap();
                if !(drop_lo..drop_hi).contains(&h.seq) {
                    rx.on_datagram(now + 10_000, &mut buf[..n]);
                }
                now += 1_000;
            }
            rx.on_timer(now + 50_000);
            rx.stats().loss_ppm
        };
        // 55-packet drop at fec_window=48: counted under FrameEnd (<= 48+64),
        // excluded as an outage under Spread (> 48).
        assert!(loss_after_gap(FrameEnd, 55) > 0);
        assert_eq!(loss_after_gap(Spread, 55), 0);
        // 120-packet blackout (> 48+64 = 112): excluded as an outage under both.
        assert_eq!(loss_after_gap(FrameEnd, 120), 0);
        assert_eq!(loss_after_gap(Spread, 120), 0);
        // Under observed packet reordering, FrameEnd falls back to the narrower
        // outage threshold so out-of-order jumps do not inflate loss.
        let cfg = SessionConfig {
            fec_window: 48,
            max_bw_bps: 0,
            repair_timing: FrameEnd,
            delivery_mode: DeliveryMode::Immediate,
            ..SessionConfig::mesh_video(200_000)
        };
        let (mut tx, mut rx) = (Session::new(cfg.clone()), Session::new(cfg));
        rx.observed_reorder_us = 2_000;
        let mut buf = [0; crate::session::MAX_DATAGRAM_LEN];
        for i in 0..84u16 {
            let _ = tx.send_unit(0, 0, i, 84, Priority::Idr, &[7; 200]);
        }
        for i in 0..14u16 {
            let _ = tx.send_unit(40_000, 1, i, 14, Priority::Ref, &[7; 200]);
        }
        let mut now = 0u64;
        while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
            let h = CommonHeader::decode(&buf[..n]).unwrap();
            if !(29..84).contains(&h.seq) {
                rx.on_datagram(now + 10_000, &mut buf[..n]);
            }
            now += 1_000;
        }
        rx.on_timer(now + 50_000);
        assert_eq!(rx.stats().loss_ppm, 0);
    }
}
