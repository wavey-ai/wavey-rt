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
    /// Meant for the viewers of a server that sends to many: there, taking
    /// in reports costs more than sending media.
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
    pub(super) fn note_report(&mut self, asks: bool) {
        if self.cfg.feedback == FeedbackMode::Steady {
            return;
        }
        let repeats = if asks || self.has_news() {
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
