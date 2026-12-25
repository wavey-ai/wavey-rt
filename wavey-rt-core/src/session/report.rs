//! When a receiver reports to the sender: [`FeedbackMode`].
//!
//! A report (a Feedback datagram) that asks for lost packets always leaves at
//! once and has timers of its own. This module is about the plain ones, which
//! say what has arrived.

use super::{seq_lt, Session, FEEDBACK_INTERVAL_US};

/// The first repeat of a report that has nothing to add, counted from that
/// report (µs). The next one leaves twice that later. No shorter than the
/// time between two frames, or a stream of 24 frames a second would have one
/// for each.
const FIRST_REPEAT_US: u64 = 50_000;
/// How often a report that has nothing to add is repeated.
const REPEATS: u8 = 2;
/// How long after the first packet it acknowledges a report leaves at the
/// earliest (µs), if it asks for nothing. The rest of a frame that a slower
/// link has drawn out arrives in that time and needs no report of its own,
/// and a server that sends to many is done with the frame before the answers
/// come. No longer than `FEEDBACK_INTERVAL_US`, the time in which a sender
/// counts on an answer.
const HOLD_US: u64 = 5_000;
const _: () = assert!(HOLD_US <= FEEDBACK_INTERVAL_US);

/// When a receiver reports to the sender ([`SessionConfig::feedback`]).
///
/// In every mode a loss is reported at once, new packets are acknowledged
/// within 10 ms, and reports leave every 10 ms while packets are missing.
/// The modes differ in when a report leaves that asks for nothing.
///
/// The mode is the receiver's own matter: it is not negotiated, and a sender
/// of any release works with either.
///
/// [`SessionConfig::feedback`]: super::SessionConfig::feedback
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum FeedbackMode {
    /// The last report again every 10 ms until 50 ms after the last packet:
    /// some 100 reports a second for any stream with less than 50 ms between
    /// frames.
    #[default]
    Steady,
    /// A report 5 ms after the first packet it acknowledges, and 10 ms after
    /// the last report at the earliest, or as soon as 64 packets are in. With
    /// nothing new it is repeated after 50 ms and after another 100 ms, then
    /// no more. That makes one report per frame: 24 a second for film, 50 for
    /// audio in 20 ms packets. A frame that takes longer than those 5 ms to
    /// arrive, as behind a slow link, can need two. Requests for missing
    /// packets do not wait for any of this.
    ///
    /// Meant for the viewers of a server that sends to many. There, taking
    /// in reports costs more than sending media. Over a real network card
    /// between two machines, a server with 1,280 viewers of video needed 58 %
    /// fewer processor cycles, and one with 1,280 viewers of audio 23 to 29 %
    /// fewer. With a single viewer there is little to save: some 0.1 % of a
    /// processor, at most a third of what the process that sends needs.
    ///
    /// It is not a way to lower delay. On a server with processor time to
    /// spare frames come a little later. Over that card the median video
    /// frame came 0.02 to 0.04 ms later, and with 128 viewers the last
    /// viewer's 95th percentile moved no more than that. Where one machine
    /// played both ends, for frames of two packets to 32 to 512 viewers, the
    /// median came 0.1 to 0.35 ms later and the last viewer's 95th percentile
    /// 0.2 to 0.9 ms (with 128 viewers from 0.8 to 1.5 ms): with no reports
    /// in between, the server falls idle after each frame and starts the next
    /// one slower. 16 steady viewers among the others were enough to undo
    /// both. Where the server is short of processor time, frames do come
    /// sooner, since few reports arrive while it still sends: with 1,280
    /// viewers of video on one processor the last viewer had 95 of 100 frames
    /// within 4.7 ms instead of 7.6 ms. The same goes for one machine that
    /// plays many viewers.
    ///
    /// A lost report is not made up for 10 ms later. The next frame's does
    /// that, or the sender repeats its newest packet after a round trip and
    /// some 14 ms, which is answered at once: one datagram more for a report
    /// lost, or two if the latency is less than some three round trips. Slow
    /// streams with a lossy way back feel it most. At 10 frames a second and
    /// 20 % of the reports lost, a server sent 4 % of its packets again, not
    /// 0.7 %, and saved 6 to 17 % of its processor time; with 5 % lost it was
    /// 0.8 % instead of none, and 21 to 31 % of the processor time saved.
    /// The sender measures the round trip once a frame.
    ///
    /// A sender that is held up by its window gets less through if its ring
    /// ([`SessionConfig::ring_slots`]) is small, as the report that opens the
    /// window leaves up to 5 ms later: a fifth less with 64 slots and round
    /// trips of 8 to 20 ms, 2 % with 1,024. The presets have 4,096 or more
    /// and lose nothing.
    ///
    /// [`SessionConfig::ring_slots`]: super::SessionConfig::ring_slots
    OnChange,
}

/// What the newest report said, and how often it has been repeated.
#[derive(Default)]
pub(super) struct Reported {
    /// When the first packet arrived that no report has acknowledged; 0
    /// while there is none.
    first_us: u64,
    contig: u32,
    loss_ppm: u32,
    burst_fp8: u16,
    repeats: u8,
}

impl Session {
    /// When the next report is due that asks for nothing; `None` while there
    /// is no reason for one.
    #[inline]
    pub(super) fn report_due_us(&self) -> Option<u64> {
        match self.cfg.feedback {
            FeedbackMode::Steady => self.feedback_due().then_some(self.next_fb_us),
            FeedbackMode::OnChange if !self.rcv_init => None,
            // Also with a gap open, or a report would leave for the first
            // packet of every frame that arrives out of order. What asks for
            // the missing packets does not wait for this one.
            FeedbackMode::OnChange if self.has_news() => {
                Some(self.next_fb_us.max(self.reported.first_us + HOLD_US))
            }
            FeedbackMode::OnChange if self.has_holes() => Some(self.next_fb_us),
            FeedbackMode::OnChange => {
                let last_us = self.next_fb_us - FEEDBACK_INTERVAL_US;
                let repeats = self.reported.repeats;
                (repeats < REPEATS).then(|| last_us + (FIRST_REPEAT_US << repeats))
            }
        }
    }

    /// Notes that the source packet `seq` arrived. Called before
    /// `fb_pkts_since` counts it.
    #[inline]
    pub(super) fn note_arrival(&mut self, now_us: u64, seq: u32) {
        if self.cfg.feedback == FeedbackMode::Steady {
            return;
        }
        if seq_lt(seq, self.reported.contig) {
            // Acknowledged, and here again: that report was lost, and the
            // sender asks for another. It repeats the packet once more if
            // the answer takes much longer than a round trip, so no hold.
            self.reported.first_us = now_us.saturating_sub(HOLD_US);
        } else if self.fb_pkts_since == 0 {
            self.reported.first_us = now_us;
        }
    }

    /// A report sent now would say something the last one did not.
    #[inline]
    fn has_news(&self) -> bool {
        // Any source packet counts, a duplicate too: with it the sender asks
        // for a report. The rest changes without one, when a repair fills a
        // gap or a gap is given up.
        self.fb_pkts_since != 0
            || self.rcv_contig != self.reported.contig
            || self.rcv_loss_ppm != self.reported.loss_ppm
            || self.rcv_burst_fp8 != self.reported.burst_fp8
    }

    /// Notes that a report leaves now. Called before `fb_pkts_since` is
    /// cleared.
    #[inline]
    pub(super) fn note_report(&mut self) {
        if self.cfg.feedback == FeedbackMode::Steady {
            return;
        }
        let repeats = if self.has_news() {
            0
        } else {
            self.reported.repeats.saturating_add(1)
        };
        self.reported = Reported {
            first_us: 0,
            contig: self.rcv_contig,
            loss_ppm: self.rcv_loss_ppm,
            burst_fp8: self.rcv_burst_fp8,
            repeats,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::super::{SessionConfig, MAX_DATAGRAM_LEN};
    use super::*;
    use crate::wire::Priority;

    /// A receiver that got one packet at 15 ms and reported it at 20 ms.
    fn reported() -> Session {
        let cfg = SessionConfig {
            feedback: FeedbackMode::OnChange,
            ..SessionConfig::mesh_video(100_000)
        };
        let (mut tx, mut rx) = (Session::new(cfg.clone()), Session::new(cfg));
        let mut buf = [0; MAX_DATAGRAM_LEN];
        tx.send_frame(0, 0, Priority::Ref, &[1; 500]).unwrap();
        let (_, n) = tx.poll_transmit(0, &mut buf).unwrap();
        assert!(rx.on_datagram(15_000, &mut buf[..n]));
        assert_eq!(rx.report_due_us(), Some(15_000 + HOLD_US));
        rx.on_timer(19_999);
        assert_eq!(rx.feedback_sent, 0);
        rx.on_timer(20_000);
        assert_eq!(rx.feedback_sent, 1);
        rx
    }

    /// The hold counts from the first packet, and never puts a report off
    /// that is due for longer.
    #[test]
    fn a_hold_starts_at_the_first_packet() {
        for (first_us, due_us) in [
            (21_000, 30_000),
            (25_000, 30_000),
            (28_000, 33_000),
            (30_000, 35_000),
            (60_000, 65_000),
        ] {
            let mut s = reported();
            for later_us in [0, 100, 4_000] {
                s.note_arrival(first_us + later_us, s.rcv_contig);
                s.fb_pkts_since += 1;
                assert_eq!(s.report_due_us(), Some(due_us), "first at {first_us}");
            }
            assert!(due_us - first_us <= FEEDBACK_INTERVAL_US);
        }
    }

    /// What asks for a missing packet leaves at once and starts the 10 ms
    /// anew: with a gap open a report follows every 10 ms, news or not.
    #[test]
    fn nothing_holds_a_request_back() {
        let cfg = SessionConfig {
            feedback: FeedbackMode::OnChange,
            ..SessionConfig::mesh_video(100_000)
        };
        let (mut tx, mut rx) = (Session::new(cfg.clone()), Session::new(cfg));
        let mut buf = [0; MAX_DATAGRAM_LEN];
        for f in 0..4 {
            tx.send_frame(0, f, Priority::Ref, &[1; 500]).unwrap();
            let (_, n) = tx.poll_transmit(0, &mut buf).unwrap();
            match f {
                0 | 2 => assert!(rx.on_datagram(40_000, &mut buf[..n])),
                1 => {} // lost
                _ => {
                    assert!(rx.has_holes());
                    rx.on_timer(40_000);
                    assert_eq!(rx.feedback_sent, 1, "the request");
                    assert_eq!(rx.report_due_us(), Some(50_000));
                    assert!(rx.on_datagram(41_000, &mut buf[..n]));
                    assert_eq!(rx.report_due_us(), Some(50_000));
                }
            }
        }
    }

    /// Packets that change places are no loss. The first of a frame to
    /// arrive seems to leave a gap: the report waits for the others all the
    /// same, and speaks for the frame.
    #[test]
    fn a_frame_out_of_order_takes_one_report() {
        let cfg = SessionConfig {
            feedback: FeedbackMode::OnChange,
            ..SessionConfig::mesh_video(100_000)
        };
        let (mut tx, mut rx) = (Session::new(cfg.clone()), Session::new(cfg));
        let mut buf = [0; MAX_DATAGRAM_LEN];
        let mut before = 0;
        for f in 0..40u32 {
            let sent = 20_000 + u64::from(f) * 33_000;
            tx.send_frame(sent, f, Priority::Ref, &[1; 5_000]).unwrap();
            let mut frame = Vec::new();
            while let Some((_, n)) = tx.poll_transmit(sent, &mut buf) {
                frame.push(buf[..n].to_vec());
            }
            // Four packets, the first of them last, 1 ms apart.
            frame.rotate_left(1);
            for (i, d) in frame.iter_mut().enumerate() {
                let now = sent + 5_000 + i as u64 * 1_000;
                rx.on_datagram(now, d);
                rx.on_timer(now);
            }
            // Then whenever it asks to be woken, until the next frame.
            let mut now = sent + 8_000;
            while let Some(due) = rx.next_timeout_us(now) {
                now = due.max(now + 1);
                if now >= sent + 33_000 {
                    break;
                }
                rx.on_timer(now);
                while rx.poll_transmit(now, &mut buf).is_some() {}
                while rx.recv_packet_with(now, |_, _| ()).is_some() {}
            }
            if f == 20 {
                before = rx.feedback_sent; // it knows the link by now
            }
        }
        assert_eq!(rx.feedback_sent - before, 19);
        assert!(!rx.has_holes());
    }

    /// A packet that comes again after a report acknowledged it is the
    /// sender's question where that report went: answered at once, or as
    /// soon as the 10 ms are over. One that comes before is no question.
    #[test]
    fn a_packet_acknowledged_before_is_answered_at_once() {
        for (again_us, due_us) in [(24_000, 30_000), (60_000, 60_000)] {
            let mut s = reported();
            let acked = s.rcv_contig.wrapping_sub(1);
            s.note_arrival(again_us, acked);
            s.fb_pkts_since += 1;
            assert_eq!(s.report_due_us(), Some(due_us));
        }
        // Also when it comes in the hold of a new frame.
        let mut s = reported();
        s.note_arrival(60_000, s.rcv_contig);
        s.fb_pkts_since += 1;
        assert_eq!(s.report_due_us(), Some(60_000 + HOLD_US));
        let new = s.rcv_contig;
        s.rcv_contig = new.wrapping_add(1);
        s.note_arrival(61_000, new); // twice, not reported yet
        assert_eq!(s.report_due_us(), Some(60_000 + HOLD_US));
        s.note_arrival(62_000, new.wrapping_sub(1));
        assert_eq!(s.report_due_us(), Some(62_000));
    }

    #[test]
    fn whatever_a_report_says_is_news() {
        let soon = Some(20_000 + FEEDBACK_INTERVAL_US);
        let changes: [fn(&mut Session); 4] = [
            |s| s.fb_pkts_since = 1,
            |s| s.rcv_contig += 1,
            |s| s.rcv_loss_ppm += 1,
            |s| s.rcv_burst_fp8 += 1,
        ];
        for (i, change) in changes.iter().enumerate() {
            let mut s = reported();
            assert_eq!(s.report_due_us(), Some(20_000 + FIRST_REPEAT_US));
            change(&mut s);
            assert_eq!(s.report_due_us(), soon, "change {i}");
            s.on_timer(30_000);
            assert_eq!(s.feedback_sent, 2, "change {i}");
            assert_eq!(s.report_due_us(), Some(30_000 + FIRST_REPEAT_US));
        }
        // Repeats, then silence.
        let mut s = reported();
        for due in [70_000, 170_000] {
            assert_eq!(s.report_due_us(), Some(due));
            s.on_timer(due);
        }
        assert_eq!((s.report_due_us(), s.feedback_sent), (None, 3));
    }
}
