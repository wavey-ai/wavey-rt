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
//! itself. Three things do. On a link that does, repairs get lost too, so that
//! the receiver goes on asking for a packet now and then; here it asks for
//! none. Here packets have waited in a queue, which the round trip shows. And
//! leaving the repairs out shows it for certain: then a receiver has to ask
//! for whatever is lost. So where repairs are many, a queue stands and the
//! receiver has stopped asking, the sender does without for as long as it is
//! not asked for much ([`Session::doubt_repairs`]). On a link that does lose
//! packets the attempt ends with the first requests, after about a round trip,
//! and the next one waits twice as long.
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
/// A round trip this much above the shortest one means a queue (µs).
const QUEUE_US: u32 = 2_000;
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
    /// When the first of them was asked for, and how many it were since.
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

    /// A report echoes packet `echo` and states a loss that `was` another.
    ///
    /// Receivers take each window of 128 packets or more into their average:
    /// with a quarter of the loss of a window or less, and more than an eighth
    /// of what is gone from the average, the window had little.
    #[inline]
    pub(super) fn note_report(&mut self, echo: u32, was_ppm: u32, ppm: u32) {
        if ppm < NO_LOSS_PPM {
            *self = Self::default();
            return;
        }
        if seq_lt(self.echo, echo) {
            self.told = self.told.saturating_add(echo.wrapping_sub(self.echo));
            self.echo = echo;
        }
        self.calm |= ppm < was_ppm - was_ppm / 8 + was_ppm / 64;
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
        // On a link that loses this much, about one packet in 1 / loss^2 is
        // lost together with the repair behind it. A receiver waits for later
        // repairs and asks for fewer, one in six or so.
        let loss = u64::from(self.peer_loss_ppm);
        let expected = u64::from(d.told) * loss * loss / 1_000_000_000_000;
        let silent = expected >= if d.calm { 8 } else { 64 };
        let queue = self.rtt.srtt_us() >= self.rtt.min_rtt_us().saturating_add(QUEUE_US);
        if rate_ppm >= MANY_PPM
            && silent
            && queue
            && now_us >= d.next_us
            && Priority::from_flags(meta.flags).0 != Priority::Audio
            && self.cfg.latency_us >= 2 * u64::from(self.rtt.srtt_us()) + 20_000
        {
            (d.without, d.calm) = (true, false);
            (d.told, d.asked, d.began_us) = (0, 0, now_us);
            return 0;
        }
        rate_ppm
    }

    /// The receiver asks for `n` packets of ordinary frames that it has not
    /// asked for before, sent since the attempt began if there is one.
    #[cold]
    pub(super) fn note_asked(&mut self, now_us: u64, n: u32) {
        let d = &mut self.snd_doubt;
        if !d.without {
            d.told = 0;
            return;
        }
        d.asked += n;
        // One in a hundred: the link does lose packets.
        if d.asked * 100 >= d.told {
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
