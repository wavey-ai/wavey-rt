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
//! missing is when that one left ([`Session::note_probe`]). The first report
//! after the change then corrects the estimate.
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
//! Either the loss came with a queue, and the round trip tells that this queue
//! has gone. Or a queue stands, and all that the receiver asks for are packets
//! of frames much longer than the others. If one of them holds, repairs are
//! many and the receiver has asked for no packet of an ordinary frame when some
//! were due, then the sender does without repairs ([`Session::doubt_repairs`]).
//! That settles it, for now a receiver has to ask for whatever is lost. On a
//! link that does lose packets the repairs are back with the first requests,
//! after about a round trip, and the next attempt waits twice as long.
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

use super::{seq_lt, Priority, Session, SndSlot, SourceMeta, NO_LOSS_PPM};

/// Probed packets whose first transmission is remembered: the oldest that wait
/// for a report. One that gets its report is enough to correct the estimate.
const MAX_PROBED: usize = 8;

/// Repairs for a million packets from which on it is worth a doubt: more than
/// a loss of 10 % ever calls for.
const MANY_PPM: u32 = 400_000;
/// A round trip this much above the shortest one means a queue, and this much
/// a long one, of which a quarter or less is left when it has gone (µs).
const QUEUE_US: u32 = 2_000;
const LONG_QUEUE_US: u32 = 10_000;
/// What is lost of an attempt's packets counts among the last so many.
const LATELY: u32 = 512;
/// How long the sender believes in the loss before it does without repairs for
/// the first time (µs), and at most, after attempts that failed.
const FIRST_WAIT_US: u64 = 300_000;
const MAX_WAIT_US: u64 = 32_000_000;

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

/// See [`Session::doubt_repairs`].
#[derive(Default)]
pub(super) struct Doubt {
    /// The sender does without repairs.
    pub(super) without: bool,
    /// Packets of a frame, on average, times 16. 0 while repairs are few.
    frame_fp4: u32,
    /// Packets that reports have spoken for since one was last asked for, or
    /// since the attempt began, and then also how many were asked for.
    told: u32,
    asked: u32,
    /// The newest packet a report has echoed.
    echo: u32,
    /// Since the last attempt began a window of the receiver's had next to no
    /// loss.
    calm: bool,
    /// What was asked for since were packets of longer frames.
    long: bool,
    /// The longest round trip since then (µs).
    peak_us: u32,
    began_us: u64,
    /// When the next attempt may begin, and how long the one after it waits.
    next_us: u64,
    wait_us: u64,
}

impl Doubt {
    /// Frames of more packets than this say nothing about the link: what is
    /// lost of a keyframe may be what did not fit a queue.
    #[inline]
    pub(super) fn ordinary(&self) -> u32 {
        self.frame_fp4 / 8
    }

    /// A report echoes packet `echo` and states a loss that `was` another. The
    /// round trip takes `srtt_us`.
    ///
    /// Receivers count losses in windows of 128 packets or more, and a window
    /// with less loss than the average moves it an eighth of the way. An average
    /// that sinks as far as this took in a window with less than an eighth of
    /// its loss.
    #[inline]
    pub(super) fn note_report(&mut self, echo: u32, was_ppm: u32, ppm: u32, srtt_us: u32) {
        if ppm < NO_LOSS_PPM {
            *self = Self::default();
            return;
        }
        if seq_lt(self.echo, echo) {
            self.told = self.told.saturating_add(echo.wrapping_sub(self.echo));
            self.echo = echo;
        }
        self.calm |= ppm < was_ppm - was_ppm / 8 + was_ppm / 64;
        self.peak_us = self.peak_us.max(srtt_us);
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

    /// A packet has left that calls for `rate_ppm` repairs. Returns how many
    /// it gets: none during an attempt to do without.
    ///
    /// Only where a request is answered in time, or the attempt would cost
    /// frames, and never for audio, which is too little to fill a queue.
    #[inline(never)]
    pub(super) fn doubt_repairs(&mut self, now_us: u64, meta: SourceMeta, rate_ppm: u32) -> u32 {
        let d = &mut self.snd_doubt;
        let frame_fp4 = u32::from(meta.frag_count) * 16;
        if d.frame_fp4 == 0 {
            d.frame_fp4 = frame_fp4;
            d.wait_us = d.wait_us.max(FIRST_WAIT_US);
            d.next_us = now_us + d.wait_us;
            d.echo = self.snd_first;
        } else if meta.frag_idx == 0 {
            d.frame_fp4 = (d.frame_fp4 * 7 + frame_fp4) / 8;
        }
        if d.without {
            if d.told >= LATELY {
                (d.told, d.asked) = (d.told / 2, d.asked / 2);
            }
            return 0;
        }
        if rate_ppm < MANY_PPM || now_us < d.next_us {
            return rate_ppm;
        }
        // Whether the loss may be one that has passed, or one of long frames.
        let min_us = self.rtt.min_rtt_us();
        let queue_us = self.rtt.srtt_us().saturating_sub(min_us);
        let was_us = d.peak_us.saturating_sub(min_us);
        let gone = was_us >= LONG_QUEUE_US && queue_us <= was_us / 4;
        let long = d.long && queue_us >= QUEUE_US;
        // On a link that loses this much, about one packet in 1 / loss^2 is
        // lost together with the repair behind it. A receiver waits for later
        // repairs and asks for fewer, one in six or so.
        let loss = u64::from(self.peer_loss_ppm);
        let due = u64::from(d.told) * loss * loss / 1_000_000_000_000;
        let silent = due >= if gone || d.calm { 8 } else { 64 };
        if (gone || long)
            && silent
            && Priority::from_flags(meta.flags).0 != Priority::Audio
            && self.cfg.latency_us >= 2 * u64::from(self.rtt.srtt_us()) + 20_000
        {
            (d.without, d.calm, d.long) = (true, false, false);
            (d.told, d.asked, d.peak_us, d.began_us) = (0, 0, 0, now_us);
            return 0;
        }
        rate_ppm
    }

    /// The receiver asks for `n` packets of ordinary frames that it has not
    /// asked for before, sent since the attempt began if there is one, and
    /// (`long`) for such packets of longer frames.
    #[cold]
    pub(super) fn note_asked(&mut self, now_us: u64, n: u32, long: bool) {
        let d = &mut self.snd_doubt;
        if n != 0 && !d.without {
            (d.told, d.long) = (0, false);
        }
        d.long |= long;
        if !d.without {
            return;
        }
        d.asked += n;
        // One in a hundred: the link does lose packets.
        if n != 0 && d.asked * 100 >= d.told {
            (d.without, d.told) = (false, 0);
            d.wait_us = (d.wait_us * 2).min(MAX_WAIT_US);
            d.next_us = now_us + d.wait_us;
        }
    }

    /// Of frames of up to how many packets a first request counts, and for
    /// packets queued from when on.
    #[inline]
    pub(super) fn doubt_scope(&self) -> (u32, u64) {
        let d = &self.snd_doubt;
        (d.ordinary(), if d.without { d.began_us } else { 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{SessionConfig, MAX_DATAGRAM_LEN};
    use super::*;
    use crate::wire::{CommonHeader, FeedbackView, PacketType, COMMON_HDR_LEN};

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
        for (was, ppm, calm) in [
            (400_000, 350_000, true),  // window: 0
            (400_000, 355_000, true),  // 4 %
            (400_000, 356_500, false), // 5.2 %
            (400_000, 400_000, false),
            (400_000, 450_000, false),
            (2_000, 1_750, true),
        ] {
            let mut d = Doubt::default();
            d.note_report(10, was, ppm, 5_000);
            assert_eq!((d.calm, d.told), (calm, 10), "{was} to {ppm}");
            // An older report, or the same again, tells of no more packets.
            d.note_report(9, ppm, ppm, 7_000);
            d.note_report(10, ppm, ppm, 6_000);
            assert_eq!((d.calm, d.told, d.peak_us), (calm, 10, 7_000));
            d.wait_us = 1;
            d.note_report(20, ppm, NO_LOSS_PPM - 1, 5_000);
            assert_eq!((d.calm, d.told, d.wait_us, d.peak_us), (false, 0, 0, 0));
        }
    }

    /// A sender told of a loss of 40 %, over a round trip of 20 ms with a queue
    /// of 5 ms. It was asked for packets of long frames only.
    fn told_of_loss() -> (Session, SourceMeta) {
        let mut s = Session::new(SessionConfig::mesh_video(100_000));
        s.seed_rtt_us(20_000);
        for _ in 0..50 {
            s.rtt.update(25_000);
        }
        s.peer_loss_ppm = 400_000;
        let meta = SourceMeta {
            flags: (Priority::Ref as u8) << 1,
            frag_count: 8,
            ..Default::default()
        };
        assert_eq!(s.doubt_repairs(0, meta, 900_000), 900_000);
        assert_eq!(s.snd_doubt.ordinary(), 16);
        s.note_asked(0, 0, true);
        (s, meta)
    }

    /// The sender does without repairs once the receiver has been silent for
    /// long enough, and not a packet sooner.
    #[test]
    fn repairs_are_doubted_on_evidence_only() {
        const LATER: u64 = FIRST_WAIT_US;
        // Told of so many packets, whether a window had no loss, and the longest
        // round trip: 64 (or 8) of the packets should have been lost with their
        // repairs.
        for (told, calm, peak_us, attempt) in [
            (399, false, 25_000, false),
            (400, false, 25_000, true),
            (49, true, 25_000, false),
            (50, true, 25_000, true),
            (49, false, 41_000, false),
            (50, false, 41_000, true),
            (50, false, 38_000, false), // more than a quarter of it is left
        ] {
            let (mut s, meta) = told_of_loss();
            (s.snd_doubt.told, s.snd_doubt.calm) = (told, calm);
            s.snd_doubt.peak_us = peak_us;
            assert_eq!(s.doubt_repairs(LATER - 1, meta, 900_000), 900_000);
            let rate = s.doubt_repairs(LATER, meta, 900_000);
            let id = format!("{told}, {calm}, {peak_us}");
            assert_eq!((rate == 0, s.snd_doubt.without), (attempt, attempt), "{id}");
        }
        // Everything else that has to be so.
        let refuses = |change: fn(&mut Session, &mut SourceMeta, &mut u32)| {
            let (mut s, mut meta) = told_of_loss();
            let mut rate = 900_000;
            s.snd_doubt.told = 10_000;
            change(&mut s, &mut meta, &mut rate);
            s.doubt_repairs(LATER, meta, rate) == rate
        };
        assert!(!refuses(|_, _, _| {}));
        assert!(refuses(|_, _, rate| *rate = MANY_PPM - 1));
        assert!(refuses(|_, m, _| m.flags = (Priority::Audio as u8) << 1));
        assert!(refuses(|s, _, _| s.cfg.latency_us = 60_000), "no time");
        assert!(refuses(|s, _, _| s.seed_rtt_us(20_000)), "no queue");
        assert!(refuses(|s, _, _| s.note_asked(1, 1, false)), "a request");
        // A receiver that asks for nothing at all: it may be the repairs that
        // rebuild what is lost. Only a long queue that has gone says otherwise.
        assert!(refuses(|s, _, _| s.snd_doubt.long = false));
        for (peak_us, gone) in [(25_000, false), (29_999, false), (30_000, true)] {
            let (mut s, meta) = told_of_loss();
            s.seed_rtt_us(20_000);
            (s.snd_doubt.told, s.snd_doubt.long) = (10_000, false);
            s.snd_doubt.peak_us = peak_us;
            assert_eq!(
                s.doubt_repairs(LATER, meta, 900_000) == 0,
                gone,
                "{peak_us}"
            );
            assert_eq!(s.snd_doubt.peak_us == 0, gone, "good for one attempt");
        }
    }

    /// One packet in a hundred asked for: the repairs come back, and the next
    /// attempt waits twice as long.
    #[test]
    fn requests_bring_the_repairs_back() {
        let (mut s, meta) = told_of_loss();
        let mut now = FIRST_WAIT_US;
        let mut wait = FIRST_WAIT_US;
        for _ in 0..10 {
            (s.snd_doubt.told, s.snd_doubt.long) = (10_000, true);
            assert_eq!(s.doubt_repairs(now, meta, 900_000), 0);
            assert_eq!(s.doubt_scope(), (16, now), "of packets from now on");
            assert_eq!(s.target_proactive_fec_ppm(Priority::Ref), 0);
            // Six of 601 packets are too few, seven are not.
            s.snd_doubt.told = 601;
            s.note_asked(now, 6, false);
            s.note_asked(now, 0, true);
            assert!(s.snd_doubt.without);
            s.note_asked(now, 1, false);
            assert!(!s.snd_doubt.without);
            assert_ne!(s.target_proactive_fec_ppm(Priority::Ref), 0);
            wait = (2 * wait).min(MAX_WAIT_US);
            s.snd_doubt.told = 10_000;
            assert_eq!(s.doubt_repairs(now + wait - 1, meta, 900_000), 900_000);
            now += wait;
        }
        assert_eq!(wait, MAX_WAIT_US);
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
