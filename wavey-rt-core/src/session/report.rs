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
    /// arrive, as behind a slow link, can need two. While packets are missing
    /// nothing waits.
    ///
    /// Meant for the viewers of a server that sends to many. There, taking
    /// in reports costs more than sending media. With server and viewers on
    /// one 8-core machine, joined by virtual links, a server with 512 viewers
    /// of 2 Mbit/s video needed 15 % of one processor instead of 41 %, and
    /// one with 1,280 viewers of audio 68 % instead of 102 %. The viewers
    /// saved 28 to 56 %. Their frames also came sooner, since few reports
    /// arrive while the server still sends: with 1,280 viewers of audio 99 of
    /// 100 within 1.3 ms instead of 4.4 ms. A single viewer changes nothing
    /// that can be measured.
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
            FeedbackMode::OnChange if self.has_holes() => Some(self.next_fb_us),
            FeedbackMode::OnChange if self.has_news() => {
                Some(self.next_fb_us.max(self.reported.first_us + HOLD_US))
            }
            FeedbackMode::OnChange => {
                let last_us = self.next_fb_us - FEEDBACK_INTERVAL_US;
                let repeats = self.reported.repeats;
                (repeats < REPEATS).then(|| last_us + (FIRST_REPEAT_US << repeats))
            }
        }
    }

    /// Notes that a source packet arrived. Called before `fb_pkts_since`
    /// counts it.
    #[inline]
    pub(super) fn note_arrival(&mut self, now_us: u64) {
        if self.fb_pkts_since == 0 && self.cfg.feedback != FeedbackMode::Steady {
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
                s.note_arrival(first_us + later_us);
                s.fb_pkts_since += 1;
                assert_eq!(s.report_due_us(), Some(due_us), "first at {first_us}");
            }
            assert!(due_us - first_us <= FEEDBACK_INTERVAL_US);
        }
    }

    /// While packets are missing nothing is held back.
    #[test]
    fn no_hold_with_a_gap() {
        let cfg = SessionConfig {
            feedback: FeedbackMode::OnChange,
            ..SessionConfig::mesh_video(100_000)
        };
        let (mut tx, mut rx) = (Session::new(cfg.clone()), Session::new(cfg));
        let mut buf = [0; MAX_DATAGRAM_LEN];
        for f in 0..3 {
            tx.send_frame(0, f, Priority::Ref, &[1; 500]).unwrap();
            let (_, n) = tx.poll_transmit(0, &mut buf).unwrap();
            if f != 1 {
                rx.on_datagram(40_000, &mut buf[..n]);
            }
        }
        assert!(rx.has_holes());
        assert_eq!(rx.report_due_us(), Some(rx.next_fb_us));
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
