//! When a receiver reports to the sender: [`FeedbackMode`].
//!
//! A report (a Feedback datagram) that asks for lost packets always leaves at
//! once and has timers of its own. This module is about the plain ones, which
//! say what has arrived.

use super::{Session, FEEDBACK_INTERVAL_US};

/// The first repeat of a report that has nothing to add, counted from that
/// report (µs). The next one leaves twice that later. No shorter than the
/// time between two frames, or a stream of 24 frames a second would have one
/// for each.
const FIRST_REPEAT_US: u64 = 50_000;
/// How often a report that has nothing to add is repeated.
const REPEATS: u8 = 2;

/// When a receiver reports to the sender ([`SessionConfig::feedback`]).
///
/// In every mode a loss is reported at once, new packets are acknowledged
/// within 10 ms, and reports leave every 10 ms while packets are missing.
/// The modes differ in what follows when there is nothing to add.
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
    /// The last report again after 50 ms and after another 100 ms, and only
    /// if nothing new arrived by then. That makes one report per frame: 24 a
    /// second for film, 50 for audio in 20 ms packets.
    ///
    /// Meant for the viewers of a server that sends to many. There, taking
    /// in reports costs more than sending media: between two 8-core virtual
    /// machines a server with 512 viewers of 2 Mbit/s video needed 18 % of
    /// one processor instead of 53 %, and one with 1,280 viewers of audio
    /// 113 % instead of 170 %. The viewers saved 30 to 55 %. They all
    /// answered at the same moment there, just behind the frame; probably for
    /// that, the last viewer of a frame had it 0.1 to 0.4 ms later (95th
    /// percentile).
    ///
    /// A lost report is not made up for 10 ms later. The next frame's does
    /// that, or the sender repeats its newest packet after a round trip and
    /// some 14 ms, which is answered with a report: one datagram more for
    /// each lost report, at worst. The sender measures the round trip once a
    /// frame.
    OnChange,
}

/// What the newest report said, and how often it has been repeated.
#[derive(Default)]
pub(super) struct Reported {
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
            FeedbackMode::OnChange if self.has_news() => Some(self.next_fb_us),
            FeedbackMode::OnChange => {
                let last_us = self.next_fb_us - FEEDBACK_INTERVAL_US;
                let repeats = self.reported.repeats;
                (repeats < REPEATS).then(|| last_us + (FIRST_REPEAT_US << repeats))
            }
        }
    }

    /// A report sent now would say something the last one did not, or
    /// packets are missing.
    #[inline]
    fn has_news(&self) -> bool {
        // Any source packet counts, a duplicate too: with it the sender asks
        // for a report. The rest changes without one, when a repair fills a
        // gap or a gap is given up.
        self.fb_pkts_since != 0
            || self.has_holes()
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

    /// A receiver that got one packet at 20 ms and reported it.
    fn reported() -> Session {
        let cfg = SessionConfig {
            feedback: FeedbackMode::OnChange,
            ..SessionConfig::mesh_video(100_000)
        };
        let (mut tx, mut rx) = (Session::new(cfg.clone()), Session::new(cfg));
        let mut buf = [0; MAX_DATAGRAM_LEN];
        tx.send_frame(0, 0, Priority::Ref, &[1; 500]).unwrap();
        let (_, n) = tx.poll_transmit(0, &mut buf).unwrap();
        assert!(rx.on_datagram(20_000, &mut buf[..n]));
        rx.on_timer(20_000);
        assert_eq!(rx.feedback_sent, 1);
        rx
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
