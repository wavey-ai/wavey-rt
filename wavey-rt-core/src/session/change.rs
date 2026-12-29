//! What a sender learns from reports when the link has changed.
//!
//! **A longer round trip.** The sender repeats its newest packet when no
//! report has come for it in the time one should take. If the round trip has
//! grown past that time, every such report comes after the repeat. A repeated
//! packet gives no measurement where nobody knows which of its copies a report
//! speaks of (Karn's rule), and at 24 frames a second or fewer the repeated
//! packet is the one that every report names: the estimate stayed at the old
//! value, and one packet of every frame was sent twice, for ever.
//!
//! Here it is known. The packet that a report echoes is the newest one that
//! came WITHOUT the retransmit flag: receivers of every release, and the Blood
//! port, note no other. So the echo speaks of the first copy, and all that was
//! missing is when that one left ([`Session::note_probe`]). The second report
//! after the change then corrects the estimate.
//!
//! The second, for one packet that comes late is no longer round trip. Where a
//! link holds packets up now and then, a single long sample made the sender
//! wait longer before it repeated the next packet, and with frames of one
//! packet more of them came too late: of 3,420,000 frames 2,098 were lost, and
//! 390 by a sender that took no such samples. So of two samples in a row the
//! shorter one counts ([`Session::lasting_rtt_us`]), and it is 875 (10 frames a
//! second, 60 ms, delays of 100 ms, 10 % loss, simulated).
//!
//! The second copies had a use that nobody meant: they stood in for lost first
//! ones. Without them a link that loses packets is as slow as one that always
//! had this round trip. With 24 frames a second of one packet each, 3 % loss
//! and 20 ms that become 80, 95 % of the frames came within 40 ms and 99 %
//! within 78; now it is 78 and 162 ms, on a link of 80 ms from the start too
//! (simulated). Where the latency leaves no time for a repeat such a stream
//! loses what the link loses, as on a link that always was so long: see the
//! protocol notes, section 3.
//!
//! **Repairs that cause the loss they are for.** The loss that a report states
//! is an average over seconds. While a link is too narrow it rises to 50 % and
//! more, and with bursts the sender adds 1.6 repairs to each packet. Once the
//! link is back nothing is lost between keyframes. But a keyframe that would
//! fit the queue of the link does not fit with its repairs: some of it is
//! lost, the average rises again, and so on for ten seconds and more.
//!
//! The average alone does not tell that from a link that loses packets by
//! itself. Nor does a receiver that asks for nothing: repairs may have rebuilt
//! what was lost, a burst of 24 packets even. But here one of two things shows.
//! Either the loss rose to such a height while the round trip was long, and
//! that queue has gone. Or a queue stands, and all that the receiver asks for
//! are packets of frames much longer than the others. If one of them holds,
//! repairs are many and the receiver has asked for no packet of an ordinary
//! frame when some were due, then the sender makes an attempt without repairs
//! ([`Session::doubt_repairs`]).
//!
//! That settles it, for now a receiver has to ask for whatever is lost. The
//! requests for ordinary frames tell how much the link loses by itself, and
//! from the first one on there are the repairs that such a loss calls for: 11 to
//! 13 for 100 packets where one in 100 is lost, not 160. Where that comes to
//! half of what the reports state, they were right: all repairs are back, and
//! the next attempt waits twice as long. An attempt also ends when a repeat
//! would come too late, and when the reports themselves call for few repairs.
//!
//! With repairs behind the frame there are more attempts, for the receiver
//! asks for less. Over a queue that holds a third of a keyframe or less they
//! did harm: what is missing does not fit the queue either when it is sent
//! again, and after two or three rounds the frame was too late, each of them.
//! The repairs of the frames behind it had completed it. So the first
//! keyframe that shows this ends the attempt ([`Doubt::note_long_frame`]).
//!
//! Audio takes no part in this. It is too little to fill a queue, and keeps its
//! repairs while the video beside it does without.
//!
//! **Repeats that are still on their way.** A receiver asks again for a packet
//! about a round trip after its first request. What a keyframe lost in a queue
//! can be 30 packets. Their repeats queue behind each other, the last of them
//! arrive milliseconds after that second or third request, and all of those
//! went out twice. (How many depended on some tenths of a millisecond in the
//! receiver's estimate of how much the round trip varies. With reports on
//! change that is steadier, the requests come 2 to 3 ms sooner, and the repeats
//! were 1 % of the packets more.) But the report itself tells: if the newest
//! packet it has seen left before the repeat did, it cannot speak of the
//! repeat. If that was one of many, the sender waits a little longer
//! ([`Repeats`]).

use super::{seq_lt, Priority, RttEstimator, Session, SndSlot, SourceMeta, NO_LOSS_PPM};

/// Probed packets whose first transmission is remembered: the oldest that wait
/// for a report. One that gets its report is enough to correct the estimate.
const MAX_PROBED: usize = 8;

/// Repairs for a million packets from which on it is worth a doubt: more than
/// a loss of 10 % ever calls for. And below which it is not any more: what a
/// loss of 2 % calls for.
pub(super) const MANY_PPM: u32 = 400_000;
const FEW_PPM: u32 = 100_000;
/// A round trip this much above the shortest one means a queue, and this much
/// a long one, of which a quarter or less is left when it has gone (µs).
pub(super) const QUEUE_US: u32 = 2_000;
const LONG_QUEUE_US: u32 = 10_000;
/// So many long frames in a row that lost packets where no other did: where
/// one packet in three is of a long frame, chance does that once in 27 times.
const LONG_FRAMES: u32 = 3;
/// A link too narrow for a stream with all its repairs loses more than this.
const STORM_PPM: u32 = 400_000;
/// The packets of an attempt are counted in rows of so many, and in short ones
/// for a loss that begins all at once: it takes this many requests.
const ROW: u32 = 256;
const SHORT_ROW: u32 = 64;
const AT_ONCE: u32 = 3;
/// How long the sender believes in the loss before its first attempt (µs), and
/// at most, after attempts that failed.
const FIRST_WAIT_US: u64 = 300_000;
const MAX_WAIT_US: u64 = 32_000_000;
/// If more than half (or two thirds) of a frame are missing, a queue that
/// passed the rest passes them in two (or three) rounds at best. The last one
/// arrives this many halves of a round trip after the request, and a little
/// later (µs).
const TWO_ROUNDS: i64 = 3;
const THREE_ROUNDS: i64 = 5;
const ROUNDS_MARGIN_US: i64 = 5_000;

/// So many repeats may well queue behind each other.
const MANY_REPEATS: u32 = 8;

/// Repeats that receivers asked for within a round trip or so.
#[derive(Clone, Copy, Default)]
pub(super) struct Repeats {
    /// When the first of them was asked for, and how many there have been.
    from_us: u64,
    n: u32,
}

impl Repeats {
    /// `n` more, asked for at `now_us`.
    #[inline]
    pub(super) fn add(&mut self, now_us: u64, n: u32, within_us: u64) {
        if now_us.saturating_sub(self.from_us) > within_us {
            (self.from_us, self.n) = (now_us, 0);
        }
        self.n = self.n.saturating_add(n);
    }

    /// A repeat that left at `tx_us` is one of many.
    #[inline]
    pub(super) fn queued(&self, tx_us: u64, within_us: u64) -> bool {
        self.n >= MANY_REPEATS && tx_us.wrapping_sub(self.from_us) <= within_us
    }
}

/// Packets that reports have spoken for, and how many of them were asked for:
/// the last one to two rows of them.
#[derive(Clone, Copy, Default)]
struct Row {
    told: u32,
    asked: u32,
}

impl Row {
    fn tell(&mut self, n: u32) {
        self.told = self.told.saturating_add(n);
    }

    /// The share that was asked for (ppm). A row that has only begun counts as
    /// a whole one.
    fn share_ppm(&self, len: u32) -> u64 {
        u64::from(self.asked) * 1_000_000 / u64::from(self.told.max(len))
    }

    /// Forgets half of it once there are two rows of `len`.
    fn trim(&mut self, len: u32) -> bool {
        let full = self.told >= 2 * len;
        if full {
            (self.told, self.asked) = (self.told / 2, self.asked / 2);
        }
        full
    }
}

/// See [`Session::doubt_repairs`].
#[derive(Default)]
pub(super) struct Doubt {
    /// An attempt: the repairs are for a loss of `own_ppm`, whatever the
    /// reports state.
    pub(super) trying: bool,
    /// The loss of ordinary frames as the requests since tell it, and how many
    /// packets in a row it took at most, times 256.
    own_ppm: u32,
    own_burst_fp8: u32,
    /// Packets of a frame, on average, times 16. 0 while repairs are few.
    frame_fp4: u32,
    /// Before an attempt: the packets told of since one was last asked for.
    row: Row,
    short_row: Row,
    /// The newest packet a report has echoed.
    echo: u32,
    /// Since the last attempt began a window of the receiver's had next to no
    /// loss.
    calm: bool,
    /// What was asked for since were packets of longer frames: of how many,
    /// and when the last of them was sent.
    long: u32,
    long_us: u64,
    /// The storm came with a long queue: there was one when the loss rose to
    /// `STORM_PPM`, and whenever it rose further.
    queued: bool,
    /// The longest round trip since the last attempt began, and since the
    /// reported loss last changed (µs).
    peak_us: u32,
    window_us: u32,
    /// When the attempt began.
    began_us: u64,
    /// Since then: when the last longer frame was sent that packets were asked
    /// for, and how many of them. And whether repeats alone are too slow for
    /// such a frame. (Longer frames that were handed over at the same moment
    /// count as one, and the attempt ends sooner: they share the queue.)
    torn_us: u64,
    torn: u32,
    in_vain: bool,
    /// When the next attempt may begin, and how long the one after it waits.
    next_us: u64,
    wait_us: u64,
}

impl Doubt {
    /// There is a loss worth a look at the requests.
    #[inline]
    pub(super) fn watches(&self) -> bool {
        self.frame_fp4 != 0
    }

    /// Whether requests so far have named packets of longer frames only.
    #[inline]
    pub(super) fn has_long_loss(&self) -> bool {
        self.long != 0
    }

    /// Whether [`Session::doubt_repairs`] has to see a packet that calls for
    /// `rate_ppm` repairs. Of a frame with few of them the first one will do.
    #[inline]
    pub(super) fn concerns(&self, meta: SourceMeta, rate_ppm: u32) -> bool {
        self.trying || rate_ppm >= MANY_PPM || (rate_ppm != 0 && meta.frag_idx == 0)
    }

    /// Frames of more packets than this say nothing about the link: what is
    /// lost of a keyframe may be what did not fit a queue.
    fn ordinary(&self) -> u32 {
        self.frame_fp4 / 8
    }

    /// A report echoes packet `echo` and states a loss that `was` another.
    ///
    /// Receivers count losses in windows of 128 packets or more, and a window
    /// with less loss than the average moves it an eighth of the way. An average
    /// that sinks as far as this took in a window with less than an eighth of
    /// its loss.
    #[inline]
    pub(super) fn note_report(&mut self, echo: u32, was_ppm: u32, ppm: u32, rtt: &RttEstimator) {
        if ppm < NO_LOSS_PPM {
            *self = Self::default();
            return;
        }
        if seq_lt(self.echo, echo) {
            self.row.tell(echo.wrapping_sub(self.echo));
            self.short_row.tell(echo.wrapping_sub(self.echo));
            self.echo = echo;
        }
        self.calm |= ppm < was_ppm - was_ppm / 8 + was_ppm / 64;
        self.peak_us = self.peak_us.max(rtt.srtt_us());
        self.window_us = self.window_us.max(rtt.srtt_us());
        if ppm != was_ppm {
            if ppm > was_ppm && ppm >= STORM_PPM {
                let long = self.window_us.saturating_sub(rtt.min_rtt_us()) >= LONG_QUEUE_US;
                self.queued = long && (was_ppm < STORM_PPM || self.queued);
            }
            self.window_us = 0;
        }
    }

    /// In an attempt a packet of a longer frame of `count` is asked for, which
    /// was sent at `sent_us`. Whether there is time for two or three rounds of
    /// repeats: see `TWO_ROUNDS` and `THREE_ROUNDS`.
    fn note_long_frame(
        &mut self,
        sent_us: u64,
        count: u16,
        time_for_two: bool,
        time_for_three: bool,
    ) {
        if sent_us != self.torn_us {
            (self.torn_us, self.torn) = (sent_us, 0);
        }
        self.torn += 1;
        let count = u32::from(count);
        self.in_vain |= (!time_for_two && self.torn * 2 > count)
            || (!time_for_three && self.torn * 3 > count * 2);
    }

    /// Of the frames that count, `n` packets were asked for, up to `in_a_row`
    /// next to each other: how much the link loses by itself. Once there are
    /// repairs again, a receiver asks only for what they do not rebuild.
    fn note_own_loss(&mut self, n: u32, in_a_row: u32) {
        self.row.asked = self.row.asked.saturating_add(n);
        self.short_row.asked = self.short_row.asked.saturating_add(n);
        let mut seen = self.row.share_ppm(ROW);
        if self.own_ppm == 0 {
            seen = seen * 3 / 2;
            self.row = Row::default();
        } else {
            seen *= 4;
        }
        if self.short_row.asked >= AT_ONCE {
            seen = seen.max(self.short_row.share_ppm(SHORT_ROW) * 3 / 2);
        }
        self.own_ppm = self.own_ppm.max(seen.min(1_000_000) as u32);
        self.own_burst_fp8 = self.own_burst_fp8.max(in_a_row.min(64) * 256);
    }
}

impl Session {
    /// Notes that a tail-loss probe repeats `slot`, the newest packet.
    #[cold]
    pub(super) fn note_probe(&mut self, slot: SndSlot) {
        if !slot.rexmitted() && self.snd_probed.runs.len() < MAX_PROBED {
            let span = self.ring_slots as u32;
            self.snd_probed.push(slot.seq, slot.last_tx_us, span);
        }
    }

    /// When `seq` first left, which a report echoes: 0 if that is not known.
    #[cold]
    pub(super) fn probed_tx_us(&self, seq: u32) -> u64 {
        let memo = [&self.snd_probed, &self.snd_echo_memo];
        memo.iter().find_map(|m| m.tx_us(seq)).unwrap_or(0)
    }

    /// What a report that echoes `seq` tells of the round trip, which it
    /// measured as `sample_us`. If a probe has repeated the packet this is late
    /// news: the shorter of this sample and the last one of that kind.
    #[cold]
    pub(super) fn lasting_rtt_us(&mut self, seq: u32, sample_us: u64) -> u64 {
        if self.snd_probed.tx_us(seq).is_none() {
            return sample_us;
        }
        std::mem::replace(&mut self.snd_probed_rtt_us, sample_us).min(sample_us)
    }

    /// A packet of video has left that calls for `rate_ppm` repairs. Returns
    /// how many it gets: in an attempt those that the requests justify.
    ///
    /// Only where a request is answered in time, or the attempt would cost
    /// frames. Not for audio, which is too little to fill a queue.
    #[inline(never)]
    pub(super) fn doubt_repairs(&mut self, now_us: u64, meta: SourceMeta, rate_ppm: u32) -> u32 {
        let in_time = self.cfg.latency_us >= 2 * u64::from(self.rtt.srtt_us()) + 20_000;
        let loss_ppm = self.peer_loss_ppm.min(1_000_000);
        let min_us = self.rtt.min_rtt_us();
        let queue_us = self.rtt.srtt_us().saturating_sub(min_us);
        let d = &mut self.snd_doubt;
        let frame_fp4 = u32::from(meta.frag_count) * 16;
        if d.frame_fp4 == 0 {
            d.frame_fp4 = frame_fp4;
            d.wait_us = FIRST_WAIT_US;
            d.next_us = now_us + d.wait_us;
            d.echo = self.snd_first;
            d.queued = queue_us >= LONG_QUEUE_US && loss_ppm >= STORM_PPM;
        } else if meta.frag_idx == 0 {
            d.frame_fp4 = (d.frame_fp4 * 7 + frame_fp4) / 8;
        }
        if d.trying {
            // A longer round trip shows in its first sample, not in the average.
            let grown = self.cfg.latency_us < 2 * u64::from(self.rtt.srtt_for_renack());
            let failed = d.own_ppm >= loss_ppm / 2;
            if in_time && !grown && rate_ppm >= FEW_PPM && !failed && !d.in_vain {
                d.short_row.trim(SHORT_ROW);
                if d.row.trim(ROW) {
                    d.own_ppm -= d.own_ppm / 8;
                    d.own_burst_fp8 -= d.own_burst_fp8 / 8;
                    if d.own_ppm < NO_LOSS_PPM {
                        (d.own_ppm, d.own_burst_fp8) = (0, 0);
                    }
                }
                let (prio, _) = Priority::from_flags(meta.flags);
                let (loss_ppm, burst_fp8) = (d.own_ppm, d.own_burst_fp8 as u16);
                return rate_ppm.min(self.proactive_fec_ppm(prio, loss_ppm, burst_fp8));
            }
            if d.in_vain {
                // A queue does not get longer, and the next attempt would cost
                // a keyframe again.
                (d.in_vain, d.wait_us) = (false, MAX_WAIT_US);
            } else if failed {
                d.wait_us = (d.wait_us * 2).min(MAX_WAIT_US);
            }
            (d.trying, d.row) = (false, Row::default());
            d.next_us = now_us + d.wait_us;
        }
        if rate_ppm < MANY_PPM || now_us < d.next_us {
            return rate_ppm;
        }
        // Whether the loss may be one that has passed, or one of long frames.
        let was_us = d.peak_us.saturating_sub(min_us);
        let gone = d.queued && was_us >= LONG_QUEUE_US && queue_us <= was_us / 4;
        let long = d.long != 0 && queue_us >= QUEUE_US;
        // On a link that loses this much, about one packet in 1 / loss^2 is
        // lost together with the repair behind it. A receiver waits for later
        // repairs and asks for fewer, one in six or so.
        let both = u64::from(loss_ppm) * u64::from(loss_ppm) / 1_000_000;
        let due = u64::from(d.row.told) * both / 1_000_000;
        let sure = gone || d.calm || d.long >= LONG_FRAMES;
        let silent = due >= if sure { 8 } else { 64 };
        if (gone || long) && silent && in_time {
            *d = Doubt {
                trying: true,
                frame_fp4: d.frame_fp4,
                echo: d.echo,
                began_us: now_us,
                wait_us: d.wait_us,
                ..Doubt::default()
            };
            return 0;
        }
        rate_ppm
    }

    /// The receiver asks for the packets `named`. What counts are first
    /// requests of video, in an attempt for packets sent since it began.
    #[cold]
    pub(super) fn count_asked(&mut self, named: &[(u32, Priority, bool, i64)]) {
        let srtt = i64::from(self.rtt.srtt_us());
        let two = srtt * TWO_ROUNDS / 2 + ROUNDS_MARGIN_US;
        let three = srtt * THREE_ROUNDS / 2 + ROUNDS_MARGIN_US;
        // With `Spread` attempts are rare over such a queue, and it is not
        // clear that this is better there: see the protocol notes, section 3.
        let at_frame_end = self.repairs_at_frame_end();
        let d = &mut self.snd_doubt;
        let from_us = if d.trying { d.began_us } else { 0 };
        let mut n = 0;
        let (mut long, mut long_us) = (0, d.long_us);
        let (mut row, mut longest, mut last) = (0, 0, 0u32);
        for &(seq, prio, repeat, slack_us) in named {
            let slot = self.snd.get((seq as usize) & self.snd_mask);
            let Some(s) = slot.filter(|s| !repeat && s.origin_us >= from_us) else {
                continue;
            };
            let is_long = u32::from(s.frag_count) > d.ordinary();
            if is_long && s.origin_us > long_us {
                (long, long_us) = (long + 1, s.origin_us);
            }
            if is_long && d.trying && at_frame_end {
                d.note_long_frame(
                    s.origin_us,
                    s.frag_count,
                    slack_us >= two,
                    slack_us >= three,
                );
            }
            if !is_long && prio != Priority::Audio {
                n += 1;
                row = if seq == last.wrapping_add(1) {
                    row + 1
                } else {
                    1
                };
                (longest, last) = (longest.max(row), seq);
            }
        }
        if d.trying && n != 0 {
            d.note_own_loss(n, longest);
        } else if n != 0 {
            (d.row, d.long) = (Row::default(), 0);
        }
        (d.long, d.long_us) = (d.long.saturating_add(long), long_us);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{FecMode, SessionConfig, MAX_DATAGRAM_LEN};
    use super::*;
    use crate::wire::{CommonHeader, Feedback, FeedbackView, PacketType, COMMON_HDR_LEN};

    /// What the first fault's cure rests on: of a packet that was repeated a
    /// report echoes the first copy or nothing.
    #[test]
    fn a_report_echoes_first_copies_only() {
        let cfg = SessionConfig::mesh_video(200_000);
        let mut buf = [0; MAX_DATAGRAM_LEN];
        for first_arrives in [true, false] {
            let (mut tx, mut rx) = (Session::new(cfg.clone()), Session::new(cfg.clone()));
            let mut seqs = Vec::new();
            let mut now = 0;
            tx.send_frame(0, 0, Priority::Ref, &[1; 100]).unwrap();
            tx.send_frame(0, 1, Priority::Ref, &[1; 100]).unwrap();
            // Two packets, and the probe that repeats the second.
            while seqs.len() < 3 {
                tx.on_timer(now);
                while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
                    let h = CommonHeader::decode(&buf[..n]).unwrap();
                    if h.pkt_type != PacketType::SourceData {
                        continue;
                    }
                    seqs.push(h.seq);
                    if seqs.len() != 2 || first_arrives {
                        rx.on_datagram(now + 100, &mut buf[..n]);
                    }
                }
                now += 1_000;
            }
            assert_eq!(seqs[2], seqs[1], "a probe");
            let mut echo = None;
            for t in 0..30 {
                rx.on_timer(now + t * 1_000);
                while let Some((_, n)) = rx.poll_transmit(now + t * 1_000, &mut buf) {
                    let h = CommonHeader::decode(&buf[..n]).unwrap();
                    if h.pkt_type == PacketType::Feedback {
                        let f = FeedbackView::decode(&buf[COMMON_HDR_LEN..n]).unwrap();
                        assert!(first_arrives || f.ack_seq == seqs[1].wrapping_add(1));
                        // Counted from the first copy, which came at 100 us.
                        assert_eq!(u64::from(f.echo_delay_us), now + t * 1_000 - 100);
                        echo = Some(f.echo_ts_us);
                    }
                }
            }
            assert_eq!(echo, Some(seqs[usize::from(first_arrives)]));
        }
    }

    #[test]
    fn a_window_without_loss_shows_in_the_average() {
        let mut rtt = RttEstimator::new();
        for (was, ppm, calm) in [
            (400_000, 350_000, true),  // window: 0
            (400_000, 355_000, true),  // 4 %
            (400_000, 356_500, false), // 5.2 %
            (400_000, 400_000, false),
            (400_000, 450_000, false),
            (2_000, 1_750, true),
        ] {
            let mut d = Doubt::default();
            rtt.seed(5_000);
            d.note_report(10, was, ppm, &rtt);
            assert_eq!((d.calm, d.row.told), (calm, 10), "{was} to {ppm}");
            // An older report, or the same again, tells of no more packets.
            rtt.seed(7_000);
            d.note_report(9, ppm, ppm, &rtt);
            rtt.seed(6_000);
            d.note_report(10, ppm, ppm, &rtt);
            assert_eq!((d.calm, d.row.told, d.peak_us), (calm, 10, 7_000));
            d.wait_us = 1;
            d.note_report(20, ppm, NO_LOSS_PPM - 1, &rtt);
            assert_eq!((d.calm, d.row.told, d.wait_us, d.peak_us), (false, 0, 0, 0));
        }
    }

    /// A storm that came with a queue is one where the loss was reported to
    /// rise to it, and every time further, while the round trip was long.
    #[test]
    fn a_storm_comes_with_a_queue_or_without() {
        const LOW: u32 = 20_000;
        const HIGH: u32 = LOW + LONG_QUEUE_US;
        for (steps, queued) in [
            // The loss reported, and the round trip then.
            (&[(500_000, HIGH)][..], true),
            (&[(500_000, HIGH - 1)], false),
            (&[(5_000, LOW), (100_000, LOW), (450_000, HIGH)], true),
            (&[(450_000, HIGH), (500_000, HIGH), (440_000, LOW)], true),
            (&[(450_000, HIGH), (500_000, LOW)], false),
            (&[(450_000, LOW), (500_000, HIGH)], false),
            (&[(300_000, HIGH), (350_000, HIGH)], false),
            // The longest round trip since the last change counts.
            (&[(300_000, LOW), (300_000, HIGH), (450_000, LOW)], true),
            (&[(300_000, HIGH), (300_000, LOW), (450_000, LOW)], false),
        ] {
            let mut d = Doubt::default();
            let mut was = 2_000;
            for &(ppm, srtt_us) in steps {
                let mut rtt = RttEstimator::new();
                rtt.seed(LOW.into());
                while rtt.srtt_us() < srtt_us {
                    rtt.update(u64::from(srtt_us) + 7);
                }
                d.note_report(1, was, ppm, &rtt);
                was = ppm;
            }
            assert_eq!(d.queued, queued, "{steps:?}");
        }
    }

    const VIDEO: SourceMeta = SourceMeta {
        payload_len: 1_000,
        frame_id: 0,
        frag_idx: 0,
        frag_count: 8,
        timestamp_us: 0,
        flags: (Priority::Ref as u8) << 1,
    };

    const NO_REPORT: Feedback = Feedback {
        ack_seq: 0,
        echo_ts_us: 0,
        echo_delay_us: 0,
        sack_bits: 0,
        loss_ppm: 0,
        burst_fp8: 256,
        avail_slots: 2_048,
        naks: Vec::new(),
    };

    /// A sender told of a loss of 40 %, over a round trip of 20 ms with a queue
    /// of 5 ms. It was asked for packets of long frames only.
    fn told_of_loss() -> Session {
        let mut s = Session::new(SessionConfig::mesh_video(100_000));
        s.seed_rtt_us(20_000);
        for _ in 0..50 {
            s.rtt.update(25_000);
        }
        s.peer_loss_ppm = 400_000;
        assert_eq!(s.doubt_repairs(0, VIDEO, 900_000), 900_000);
        assert_eq!(s.snd_doubt.ordinary(), 16);
        s.snd_doubt.long = 1;
        s
    }

    /// The sender does without repairs once the receiver has been silent for
    /// long enough, and not a packet sooner.
    #[test]
    fn repairs_are_doubted_on_evidence_only() {
        const LATER: u64 = FIRST_WAIT_US;
        // Told of so many packets, whether a window had no loss, of how many
        // long frames packets were asked for, and the longest round trip: 64
        // (or 8) of the packets should have been lost with their repairs.
        for (told, calm, long, peak_us, attempt) in [
            (399, false, 2, 25_000, false),
            (400, false, 2, 25_000, true),
            (49, true, 1, 25_000, false),
            (50, true, 1, 25_000, true),
            (49, false, 3, 25_000, false),
            (50, false, 3, 25_000, true),
            (49, false, 0, 41_000, false),
            (50, false, 0, 41_000, true),
            (50, false, 0, 38_000, false), // more than a quarter of it is left
        ] {
            let mut s = told_of_loss();
            let d = &mut s.snd_doubt;
            (d.row.told, d.calm, d.long) = (told, calm, long);
            (d.peak_us, d.queued) = (peak_us, true);
            assert_eq!(s.doubt_repairs(LATER - 1, VIDEO, 900_000), 900_000);
            let rate = s.doubt_repairs(LATER, VIDEO, 900_000);
            let id = format!("{told}, {calm}, {long}, {peak_us}");
            assert_eq!((rate == 0, s.snd_doubt.trying), (attempt, attempt), "{id}");
        }
        // Everything else that has to be so.
        let refuses = |change: fn(&mut Session, &mut u32)| {
            let mut s = told_of_loss();
            let mut rate = 900_000;
            s.snd_doubt.row.told = 10_000;
            change(&mut s, &mut rate);
            s.doubt_repairs(LATER, VIDEO, rate) == rate
        };
        assert!(!refuses(|_, _| {}));
        assert!(refuses(|_, rate| *rate = MANY_PPM - 1));
        assert!(refuses(|s, _| s.cfg.latency_us = 60_000), "no time");
        assert!(refuses(|s, _| s.seed_rtt_us(20_000)), "no queue");
        // A receiver that asks for nothing at all: it may be the repairs that
        // rebuild what is lost. Only a long queue that has gone, and with which
        // the storm came, says otherwise.
        assert!(refuses(|s, _| s.snd_doubt.long = 0));
        for (peak_us, queued, gone) in [
            (25_000, true, false),
            (29_999, true, false),
            (30_000, true, true),
            (30_000, false, false),
        ] {
            let mut s = told_of_loss();
            s.seed_rtt_us(20_000);
            let d = &mut s.snd_doubt;
            (d.row.told, d.long) = (10_000, 0);
            (d.peak_us, d.queued) = (peak_us, queued);
            let rate = s.doubt_repairs(LATER, VIDEO, 900_000);
            assert_eq!(rate == 0, gone, "{peak_us}, {queued}");
            assert_eq!(s.snd_doubt.peak_us == 0, gone, "good for one attempt");
        }
    }

    /// Requests bring back the repairs that a loss like theirs calls for. Only
    /// if that is half of what the reports state the attempt has failed, and
    /// the next one waits twice as long.
    #[test]
    fn requests_bring_repairs_back() {
        let mut s = told_of_loss();
        let mut now = FIRST_WAIT_US;
        let mut wait = FIRST_WAIT_US;
        for _ in 0..10 {
            (s.snd_doubt.row.told, s.snd_doubt.long) = (10_000, 1);
            assert_eq!(s.doubt_repairs(now, VIDEO, 900_000), 0);
            assert_eq!((s.snd_doubt.trying, s.snd_doubt.began_us), (true, now));
            // One packet of 256: a loss of 0.6 %, for which there are 6 %.
            s.snd_doubt.note_own_loss(1, 1);
            assert_eq!(s.snd_doubt.own_ppm, 5_859);
            let few = s.doubt_repairs(now, VIDEO, 900_000);
            assert_eq!(few, s.proactive_fec_ppm(Priority::Ref, 5_859, 256));
            assert!((60_000..70_000).contains(&few), "{few}");
            // Now there are repairs, and requests count for more.
            s.snd_doubt.note_own_loss(1, 1);
            assert_eq!(s.snd_doubt.own_ppm, 15_624);
            assert!(s.doubt_repairs(now, VIDEO, 900_000) > few);
            // Many at once: more repairs than a loss of 20 % calls for.
            s.snd_doubt.note_own_loss(9, 1);
            assert!(s.snd_doubt.own_ppm > 200_000);
            assert_eq!(s.doubt_repairs(now, VIDEO, 900_000), 900_000);
            assert!(!s.snd_doubt.trying);
            wait = (2 * wait).min(MAX_WAIT_US);
            (s.snd_doubt.row.told, s.snd_doubt.long) = (10_000, 1);
            assert_eq!(s.doubt_repairs(now + wait - 1, VIDEO, 900_000), 900_000);
            now += wait;
        }
        assert_eq!(wait, MAX_WAIT_US);
    }

    /// Never more repairs than the reports call for, and a loss that has passed
    /// is forgotten.
    #[test]
    fn an_attempt_forgets_a_loss_that_has_passed() {
        let mut s = told_of_loss();
        s.snd_doubt.row.told = 10_000;
        assert_eq!(s.doubt_repairs(FIRST_WAIT_US, VIDEO, 900_000), 0);
        // Eight packets in a row: a loss in bursts.
        s.snd_doubt.note_own_loss(8, 8);
        let own = s.snd_doubt.own_ppm;
        assert!((100_000..200_000).contains(&own), "{own}");
        let rate = |s: &mut Session| s.doubt_repairs(FIRST_WAIT_US, VIDEO, 900_000);
        let single = s.proactive_fec_ppm(Priority::Ref, own, 256);
        assert!(rate(&mut s) > single && rate(&mut s) <= 900_000);
        assert_eq!(s.doubt_repairs(FIRST_WAIT_US, VIDEO, 250_000), 250_000);
        // Told of packets without a request, an eighth less for every 256.
        let mut told = 0;
        while rate(&mut s) != 0 {
            let e = s.snd_doubt.echo.wrapping_add(64);
            s.snd_doubt.note_report(e, 400_000, 400_000, &s.rtt.clone());
            told += 64;
            assert!(s.snd_doubt.row.told <= 2 * ROW, "counts are halved");
            assert!(s.snd_doubt.short_row.told <= 2 * SHORT_ROW);
        }
        assert!((5_000..15_000).contains(&told), "{told}");
        assert_eq!((s.snd_doubt.own_ppm, s.snd_doubt.own_burst_fp8), (0, 0));
        assert!(s.snd_doubt.trying);
    }

    /// An attempt ends when a repeat would come too late, or when the reported
    /// loss calls for few repairs, and the next one need not wait longer.
    #[test]
    fn an_attempt_ends_with_its_reasons() {
        let ends: [fn(&mut Session, &mut u32); 3] = [
            |s, _| s.seed_rtt_us(41_000),
            // The first long sample, while the average is 30 ms.
            |s, _| s.rtt.update(51_000),
            |_, rate| *rate = FEW_PPM - 1,
        ];
        for end in ends {
            let mut s = told_of_loss();
            s.snd_doubt.row.told = 10_000;
            let mut rate = 900_000;
            assert_eq!(s.doubt_repairs(FIRST_WAIT_US, VIDEO, rate), 0);
            s.rtt.update(49_000);
            assert_eq!(s.doubt_repairs(FIRST_WAIT_US, VIDEO, FEW_PPM), 0);
            end(&mut s, &mut rate);
            assert_eq!(s.doubt_repairs(FIRST_WAIT_US, VIDEO, rate), rate);
            assert_eq!(s.snd_doubt.wait_us, FIRST_WAIT_US);
            assert_eq!(s.snd_doubt.next_us, 2 * FIRST_WAIT_US);
        }
    }

    /// While repairs are few the first packet of a frame is enough to know how
    /// long frames are and when the loss began.
    #[test]
    fn which_packets_concern_a_doubt() {
        let mut d = Doubt::default();
        let later = SourceMeta {
            frag_idx: 1,
            ..VIDEO
        };
        for (rate, first, others) in [
            (0, false, false),
            (1, true, false),
            (MANY_PPM - 1, true, false),
            (MANY_PPM, true, true),
        ] {
            let concerns = |d: &Doubt| (d.concerns(VIDEO, rate), d.concerns(later, rate));
            d.trying = false;
            assert_eq!(concerns(&d), (first, others), "{rate}");
            d.trying = true;
            assert_eq!(concerns(&d), (true, true), "{rate}, in an attempt");
        }
    }

    /// Sends a frame of `len` bytes, and returns how many repairs left within
    /// 10 ms.
    fn sent_repairs(s: &mut Session, now_us: u64, prio: Priority, len: usize) -> usize {
        s.send_frame(now_us, 0, prio, &vec![1; len]).unwrap();
        let mut buf = [0; MAX_DATAGRAM_LEN];
        let mut repairs = 0;
        for t in 0..10 {
            while let Some((_, n)) = s.poll_transmit(now_us + t * 1_000, &mut buf) {
                let h = CommonHeader::decode(&buf[..n]).unwrap();
                repairs += usize::from(h.pkt_type == PacketType::CodedRepair);
            }
        }
        repairs
    }

    /// Audio beside the video keeps its repairs, and does not change what is a
    /// long frame. A fixed rate of repairs is not doubted.
    #[test]
    fn audio_and_fixed_rates_keep_their_repairs() {
        let mut s = told_of_loss();
        let mut now = 1_000;
        let mut send = |s: &mut Session, prio, len, times| {
            let mut repairs = 0;
            for _ in 0..times {
                now += 10_000;
                repairs += sent_repairs(s, now, prio, len);
            }
            repairs
        };
        assert_ne!(send(&mut s, Priority::Ref, 9_000, 30), 0);
        s.snd_doubt.row.told = 10_000;
        assert_eq!(send(&mut s, Priority::Ref, 9_000, 10), 0);
        assert!(s.snd_doubt.trying);
        let ordinary = s.snd_doubt.ordinary();
        assert!(send(&mut s, Priority::Audio, 100, 50) >= 25);
        assert_eq!(s.snd_doubt.ordinary(), ordinary);
        assert_eq!(send(&mut s, Priority::Ref, 9_000, 1), 0);
        // Of the video the average follows.
        assert_eq!(send(&mut s, Priority::Ref, 100, 40), 0);
        assert!(s.snd_doubt.ordinary() <= 4);

        let mut s = told_of_loss();
        s.cfg.fec_mode = FecMode::FixedPpm(400_000);
        s.snd_doubt.row.told = 10_000;
        assert!(send(&mut s, Priority::Ref, 9_000, 50) >= 100);
        assert!(!s.snd_doubt.trying);
    }

    /// First requests for video count, in an attempt for packets sent since it
    /// began.
    #[test]
    fn what_requests_count() {
        let mut s = told_of_loss();
        // An ordinary frame, a long one, a packet of audio and a long frame:
        // where each begins.
        let mut at = Vec::new();
        for (t, prio, len) in [
            (10_000, Priority::Ref, 9_000),
            (20_000, Priority::Idr, 27_000),
            (30_000, Priority::Audio, 100),
            (40_000, Priority::Idr, 27_000),
        ] {
            at.push(s.snd_next_seq);
            sent_repairs(&mut s, t, prio, len);
        }
        let end = s.snd_next_seq;
        assert_eq!(end, s.snd_next_new);
        let ask = |s: &mut Session, seqs: std::ops::Range<u32>, repeat: bool| {
            let slot = |q: u32| s.snd.get(q as usize & s.snd_mask).unwrap().priority();
            let named: Vec<_> = seqs.map(|q| (q, slot(q), repeat, 0)).collect();
            s.count_asked(&named);
        };
        s.snd_doubt.frame_fp4 = 8 * 16;
        (s.snd_doubt.long, s.snd_doubt.long_us) = (0, 0);
        s.snd_doubt.row.told = 100;
        ask(&mut s, at[1] + 2..at[1] + 4, false);
        ask(&mut s, at[1] + 4..at[1] + 6, false);
        assert_eq!(s.snd_doubt.long, 1, "one long frame");
        ask(&mut s, at[2]..at[3] + 2, false);
        assert_eq!((s.snd_doubt.long, s.snd_doubt.row.told), (2, 100));
        ask(&mut s, 0..at[1], true);
        assert_eq!(s.snd_doubt.long, 2, "asked for before");
        ask(&mut s, at[1] - 1..at[1], false);
        assert_eq!((s.snd_doubt.long, s.snd_doubt.row.told), (0, 0));
        (s.snd_doubt.trying, s.snd_doubt.began_us) = (true, 5_000);
        ask(&mut s, at[1]..end, false);
        assert_eq!(s.snd_doubt.own_ppm, 0);
        ask(&mut s, 0..3, false);
        assert_eq!(s.snd_doubt.own_burst_fp8, 3 * 256);
        assert_ne!(s.snd_doubt.own_ppm, 0);
        (s.snd_doubt.own_ppm, s.snd_doubt.began_us) = (0, 10_001);
        ask(&mut s, 0..at[1], false);
        assert_eq!(s.snd_doubt.own_ppm, 0, "sent before the attempt");
    }

    /// With `FrameEnd` an attempt ends when more than two thirds of a longer
    /// frame are asked for and there is no time for three rounds of repeats.
    /// The next one waits as long as any.
    #[test]
    fn a_queue_too_short_for_repeats_ends_an_attempt() {
        use crate::session::RepairTiming::{self, FrameEnd, Spread};
        // The budget is 200 ms, and three rounds take 50 and 5 ms.
        const NO_TIME: i64 = 54_999;
        let asked = |timing: RepairTiming, len: usize, asked: &[std::ops::Range<u32>], slack| {
            let mut s = told_of_loss();
            s.seed_rtt_us(20_000);
            s.cfg.repair_timing = timing;
            (s.snd_doubt.trying, s.snd_doubt.wait_us) = (true, FIRST_WAIT_US);
            // Packets of a frame of 8 on average, and of one that is measured.
            sent_repairs(&mut s, 10_000, Priority::Idr, len);
            s.snd_doubt.frame_fp4 = 8 * 16;
            for r in asked {
                let named: Vec<_> = r.clone().map(|q| (q, Priority::Idr, false, slack)).collect();
                s.count_asked(&named);
            }
            assert!(s.snd_doubt.trying);
            s.peer_loss_ppm = 1_000_000;
            s.doubt_repairs(50_000, VIDEO, 900_000);
            (s.snd_doubt.trying, s.snd_doubt.wait_us)
        };
        let len = 30 * SessionConfig::mesh_video(1).max_payload;
        let goes_on = (true, FIRST_WAIT_US);
        let ended = (false, MAX_WAIT_US);
        assert_eq!(asked(FrameEnd, len, &[0..20], NO_TIME), goes_on, "two thirds");
        assert_eq!(asked(FrameEnd, len, &[0..21], NO_TIME), ended);
        assert_eq!(asked(FrameEnd, len, &[0..10, 10..21], NO_TIME), ended);
        assert_eq!(asked(FrameEnd, len, &[0..21], NO_TIME + 1), goes_on, "time");
        assert_eq!(asked(Spread, len, &[0..30], NO_TIME), goes_on);
        // Two rounds take 30 and 5 ms: more than half missing with no time for
        // two rounds also ends the attempt.
        const NO_TWO: i64 = 34_999;
        assert_eq!(asked(FrameEnd, len, &[0..15], NO_TWO), goes_on, "half");
        assert_eq!(asked(FrameEnd, len, &[0..16], NO_TWO), ended, "over half");
        assert_eq!(asked(FrameEnd, len, &[0..16], NO_TWO + 1), goes_on, "time for two");
        // Of twice the average, 16 packets, a frame is an ordinary one.
        let len = 16 * SessionConfig::mesh_video(1).max_payload;
        assert_eq!(asked(FrameEnd, len, &[0..16], NO_TIME), goes_on, "all of it");
    }

    /// Packets of two longer frames are not counted together.
    #[test]
    fn what_is_missing_is_counted_for_each_long_frame() {
        let mut d = Doubt::default();
        for sent_us in [1, 2, 3] {
            (0..20).for_each(|_| d.note_long_frame(sent_us, 30, true, false));
            assert!(!d.in_vain);
        }
        d.note_long_frame(3, 30, true, false);
        assert!(d.in_vain);
    }

    /// Any loss and any packet number in a report, whoever sends it.
    #[test]
    fn impossible_reports_do_no_harm() {
        for loss_ppm in [u32::MAX, 1_000_001, 1_000_000, 400_000] {
            let mut s = Session::new(SessionConfig::mesh_video(200_000));
            s.seed_rtt_us(20_000);
            for f in 0..400u64 {
                let now = 1_000 + f * 5_000;
                sent_repairs(&mut s, now, Priority::Ref, 9_000);
                s.snd_doubt.long = 1;
                let echo = (f as u32).wrapping_mul(0x4000_0001);
                let fb = Feedback {
                    ack_seq: s.snd_next_new,
                    echo_ts_us: echo,
                    echo_delay_us: 0,
                    loss_ppm: if f % 7 == 0 { 400_000 } else { loss_ppm },
                    burst_fp8: u16::MAX,
                    ..NO_REPORT
                };
                assert!(report(&mut s, now + 4_000, f as u32, &fb));
                s.snd_doubt
                    .note_own_loss(u32::MAX * u32::from(f % 50 == 49), 64);
            }
        }
    }

    fn report(s: &mut Session, now_us: u64, seq: u32, f: &Feedback) -> bool {
        let mut d = [0; MAX_DATAGRAM_LEN];
        let n = f.encode(&mut d[COMMON_HDR_LEN..]).unwrap();
        let h = CommonHeader {
            pkt_type: PacketType::Feedback,
            flags: 0,
            path_id: 0,
            payload_len: n as u16,
            conn_id: s.cfg.local_conn_id,
            seq,
            timestamp_us: 0,
        };
        h.encode(&mut d[..COMMON_HDR_LEN]).unwrap();
        s.on_datagram(now_us, &mut d[..COMMON_HDR_LEN + n])
    }

    /// Of packets that probes have repeated the first transmission is known, of
    /// eight at most, until they are acknowledged. One that was repeated on
    /// request before has no such time.
    #[test]
    fn what_is_remembered_of_probes() {
        let mut s = Session::new(SessionConfig::mesh_video(200_000));
        for t in 1..=12 {
            sent_repairs(&mut s, t * 1_000, Priority::Ref, 100);
        }
        let slot = |s: &Session, q: usize| *s.snd.get(q).unwrap();
        let mut asked = slot(&s, 0);
        asked.mark_rexmitted();
        s.note_probe(asked);
        assert!(s.snd_probed.is_empty());
        for q in 1..12 {
            let p = slot(&s, q);
            s.note_probe(p);
        }
        for q in 1..12 {
            let first = if q <= MAX_PROBED as u32 {
                u64::from(q + 1) * 1_000
            } else {
                0
            };
            assert_eq!(s.probed_tx_us(q), first, "{q}");
        }
        let ack = |ack_seq| Feedback {
            ack_seq,
            echo_ts_us: 12,
            ..NO_REPORT
        };
        assert!(report(&mut s, 20_000, 0, &ack(5)));
        assert_eq!((s.probed_tx_us(4), s.probed_tx_us(5)), (0, 6_000));
        assert!(report(&mut s, 21_000, 1, &ack(12)));
        assert!(s.snd_probed.is_empty());
    }

    /// One packet that comes late does not change the round trip, two in a row
    /// do. Of packets that no probe has repeated every sample counts, also while
    /// one that a probe has repeated waits for its report.
    #[test]
    fn one_late_packet_is_no_longer_round_trip() {
        // How many packets, from the first one on, a probe has repeated.
        for (probed, samples_ms, learnt) in [
            (4, [160, 20, 160, 20], false),
            (4, [20, 160, 160, 160], true),
            (0, [20, 20, 20, 160], true),
            (1, [20, 20, 20, 160], true),
        ] {
            let mut s = Session::new(SessionConfig::mesh_video(400_000));
            s.seed_rtt_us(20_000);
            for (q, ms) in samples_ms.into_iter().enumerate() {
                let at = 1_000 + q as u64 * 500_000;
                sent_repairs(&mut s, at, Priority::Ref, 100);
                if q < probed {
                    let slot = s.snd.get_mut(q).unwrap();
                    let first = *slot;
                    slot.mark_rexmitted();
                    s.note_probe(first);
                }
                // Nothing is acknowledged, so that what is noted stays so.
                let f = Feedback {
                    echo_ts_us: q as u32,
                    ..NO_REPORT
                };
                assert!(report(&mut s, at + ms * 1_000, q as u32, &f));
            }
            let id = format!("probed {probed}, {samples_ms:?}");
            let srtt = s.rtt.srtt_us();
            assert_eq!(srtt > 25_000, learnt, "{id}: {srtt}");
        }
    }

    /// A request for one of many repeats that no report can have seen waits
    /// for about a round trip. Not longer, not if the report has seen it, not
    /// for one of a few, and not where there is no time to wait.
    #[test]
    fn requests_for_repeats_on_their_way() {
        // How many were asked for, when again after the repeats, whether the
        // report echoes a packet newer than these, the budget; whether they are
        // answered.
        for (n, again_us, seen, latency_us, answered) in [
            (10, 18_000, false, 200_000, false),
            (10, 20_400, false, 200_000, false),
            (10, 23_000, false, 200_000, true),
            (10, 18_000, true, 200_000, true),
            (7, 18_000, false, 200_000, true),
            (10, 18_000, false, 59_000, true),
        ] {
            let mut s = Session::new(SessionConfig {
                fec_mode: FecMode::Off,
                ..SessionConfig::mesh_video(latency_us)
            });
            s.seed_rtt_us(20_000);
            // Forty packets at once, and one later that a report may echo.
            sent_repairs(&mut s, 1_000, Priority::Ref, 40 * 1_100);
            let last = s.snd_next_new - 1;
            let mut fb = Feedback {
                ack_seq: 0,
                echo_ts_us: last,
                naks: vec![(0, n - 1)],
                ..NO_REPORT
            };
            assert!(report(&mut s, 21_000, 0, &fb));
            let repeats = |s: &mut Session, now: u64| {
                let before = s.stats().pkts_rexmit;
                let mut buf = [0; MAX_DATAGRAM_LEN];
                while s.poll_transmit(now, &mut buf).is_some() {}
                s.stats().pkts_rexmit - before
            };
            assert_eq!(repeats(&mut s, 21_000), u64::from(n));
            sent_repairs(&mut s, 22_000, Priority::Ref, 100);
            if seen {
                fb.echo_ts_us = last + 1;
            }
            // The second report does not change what the round trip is.
            let now = 21_000 + again_us;
            let left = if seen { 22_000 } else { 1_000 };
            fb.echo_delay_us = u32::saturating_sub(now as u32 - left, 20_000);
            assert!(report(&mut s, now, 1, &fb));
            let id = format!("{n} again after {again_us}, seen {seen}, {latency_us}");
            assert_eq!(repeats(&mut s, now) != 0, answered, "{id}");
        }
    }

    #[test]
    fn repeats_are_many_if_they_left_close_together() {
        let mut r = Repeats::default();
        assert!(!r.queued(0, 30_000));
        r.add(1_000_000, 5, 30_000);
        assert!(!r.queued(1_000_100, 30_000));
        r.add(1_004_000, 3, 30_000);
        for (tx_us, queued) in [
            (999_999, false), // before them
            (1_000_000, true),
            (1_030_000, true),
            (1_030_001, false),
        ] {
            assert_eq!(r.queued(tx_us, 30_000), queued, "{tx_us}");
        }
        r.add(1_030_001, 7, 30_000);
        assert!(!r.queued(1_030_001, 30_000), "a new count");
    }
}
