//! Sessions that still have something to prove.
//!
//! A UDP source address is whatever the sender writes, and the 1-RTT
//! handshake is over before either side has seen the other answer. So:
//!
//! * a **listener** has created a session, and may be sending media to it,
//!   on the strength of one datagram that anybody can send with anybody's
//!   address on it;
//! * a **caller** that offers a key exchange cannot tell from a ServerHello
//!   alone who wrote it: ML-KEM answers a wrong ciphertext with a wrong
//!   secret, not with an error.
//!
//! Both are settled by the first datagram that could only come from the
//! right peer, normally one round trip later. Until then the slot is
//! `unsettled` and takes the paths in this file; a settled session never
//! enters it, so none of this costs the data path anything. The message
//! format is the one every earlier release speaks.
//!
//! # What proves what
//!
//! Every session a listener accepts is encrypted (pre-shared keys or the
//! key exchange; clear sessions exist only as static pairings of
//! [`Engine::add_session`], which need no proof). Two things can arrive:
//!
//! * A datagram that names the listener's own connection id. That id is
//!   picked at random for the session and travels only in the ServerHello,
//!   so whoever names it reads what is sent to that address. Callers of
//!   every release send one 16-byte path probe with it in the very pass
//!   that handles the ServerHello, one round trip after the ServerHello
//!   left (not when they measured a round trip under 50 us; and it is not
//!   repeated by releases that lack this file). The session is `Heard`:
//!   somebody is at that address, and no more. Whoever says hello from an
//!   address of his own can send this probe, also with a recorded hello.
//! * Media, a repair or feedback that verifies under the session's keys.
//!   A viewer of any release sends feedback within 10 ms of the first
//!   media it receives. The session is `Proven`.
//!
//! A peer that has nothing to send or to acknowledge says nothing after its
//! probe: a viewer whose stream has not begun, and an uploader that waits
//! for its source, stay `Heard` for as long as that lasts, and no message
//! makes them say more. They look exactly like a caller that has left, and
//! releases that lack this file never notice that a session of theirs has
//! gone. So time alone does not remove a `Heard` session unless the
//! application asks for it ([`AdmissionLimits::heard_timeout`]); it gives
//! way when its place is needed ([`waiting`] says which one).
//!
//! Such a caller of an earlier release looks like nobody at all when its one
//! probe was lost. It stays `Silent`, and the same holds for that: only media
//! that goes unanswered shows that nobody is there. What a hello with a false
//! address leaves behind is therefore a session until the table is full, and
//! then the first to go. It can fill a quarter of the table: callers whose
//! probe was lost are never that many.

mod waiting;

use super::*;
use waiting::Waiting;
use wavey_rt_core::SessionCrypto;

/// Limits on what a hello alone can make an engine do
/// ([`EngineConfig::admission`]). They apply to each engine by itself: a
/// [`ShardGroup`] of `n` engines holds `n` times as much.
///
/// Build one with `AdmissionLimits::default()` and change the fields you
/// need; new limits are added here without breaking callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AdmissionLimits {
    /// Most sessions accepted from hellos that the engine holds at once.
    /// At the limit one whose peer never sent an authenticated datagram
    /// makes room: the oldest that has not been heard from at all, or else
    /// one from the address that has the most of them (an IPv6 /48 counts
    /// as one address), the oldest first. If there is none, or if the new
    /// caller's address has more sessions than that one, the hello is not
    /// answered and its caller tries again
    /// ([`EngineStats::hello_no_room`]). Sessions of
    /// [`Engine::add_session`] and [`Engine::connect`] do not count. An idle
    /// session takes 8 KB, 4.4 KB of it for its keys, also when it has sent a
    /// stream that ended some ten seconds ago. One that has received a stream
    /// keeps the last hundred packets of it, up to 150 KB. Default 65,536.
    pub max_sessions: usize,
    /// Most new callers at once that have not been heard from at all
    /// (normally one round trip's worth of them). One that has been silent
    /// for a second does not count any more: it goes if it was sent media
    /// and did not answer, and otherwise stays, as its first datagram may
    /// have been lost and releases before this one send that only once. Of
    /// those that stay there are [`max_sessions`](Self::max_sessions) / 4 at
    /// most, and the oldest makes room. While all are newer than a second, a
    /// hello is not answered and its caller tries again in 50 ms, so this
    /// many new callers are let in per second at least. Default 1,024.
    pub max_unproven: usize,
    /// How long media may go to a session with nothing at all coming back
    /// from its caller, ever, before the engine removes it
    /// ([`Engine::pop_expired`]); ten times as long if none could be sent
    /// ([`unproven_media_total`](Self::unproven_media_total)). A session
    /// that there was no media for has asked nothing of its caller, and goes
    /// only when [`heard_timeout`](Self::heard_timeout) is over as well.
    /// Default 30 s. `Duration::MAX`: never.
    pub unproven_timeout: Duration,
    /// How long a session may wait, once its caller has been heard from,
    /// for the first datagram that verifies under its keys, before the
    /// engine removes it ([`Engine::pop_expired`]). Default
    /// `Duration::MAX`, for ever: a caller that has connected and waits for
    /// a stream to begin sends nothing, so it cannot be told from one that
    /// has left, and it would not learn that its session is gone. (Such a
    /// session gives way when [`max_sessions`](Self::max_sessions) is
    /// reached.) Where every caller sends media soon after it connects, set
    /// it to a little more than the longest pause before that: callers that
    /// connect and stay silent then go by themselves.
    pub heard_timeout: Duration,
    /// Bytes of datagrams a session may be sent before its caller has been
    /// heard from. It exists so that a viewer's first frame is on its way
    /// at once and not a round trip later, so it should hold the largest
    /// frame and a round trip of the stream. What is queued beyond it
    /// waits for the caller's first datagram. Once that has come, eight
    /// times as much may leave until the first authenticated one; after
    /// that there is no limit. Default 1 MiB.
    pub unproven_media: usize,
    /// The same for all sessions together whose caller has not been heard
    /// from. A caller that is heard gives its share back at once; the share
    /// of one that never is stays taken for ten times
    /// [`unproven_timeout`](Self::unproven_timeout) (an hour at most),
    /// which bounds what
    /// hellos with false addresses can draw from the engine over time
    /// (with the defaults 64 MiB, then 1.8 Mbit/s). When it is used up, a
    /// new viewer's first frame waits for its first datagram: one round
    /// trip. Default 64 MiB.
    pub unproven_media_total: usize,
    /// How long media may go to an accepted session with nothing at all
    /// coming back before the engine takes the peer for gone and removes
    /// the session ([`Engine::pop_expired`]). A receiver answers media
    /// within 10 ms. Time in which nothing is sent does not count: a quiet
    /// session stays for ever.
    ///
    /// Default 120 s. A receiver whose link was down for longer while the
    /// stream went on gets nothing more when it is back, and neither side's
    /// application is told by the protocol: it has to connect again when
    /// media stays away. `Duration::MAX` never gives a peer up, and goes on
    /// sending to every one that has left.
    pub peer_timeout: Duration,
    /// Longest latency the engine lets a hello ask for. A listener does not
    /// answer a hello that asks for more
    /// ([`EngineStats::hello_refused`]), a caller ignores such an answer.
    /// The engine's own configuration may name a longer one, which is then
    /// the limit. Default 60 s.
    pub max_latency: Duration,
}

impl Default for AdmissionLimits {
    fn default() -> Self {
        Self {
            max_sessions: 65_536,
            max_unproven: 1_024,
            unproven_timeout: Duration::from_secs(30),
            heard_timeout: Duration::MAX,
            unproven_media: 1 << 20,
            unproven_media_total: 64 << 20,
            peer_timeout: Duration::from_secs(120),
            max_latency: Duration::from_secs(60),
        }
    }
}

/// A silent session is not removed to make room before this age: a genuine
/// caller's first datagram takes one round trip.
const EVICT_AGE_US: u64 = 1_000_000;
/// A session whose media could not be sent, and the share of the media budget
/// of a session that never answered, last this many times the timeout.
const LONG: u64 = 10;
/// The latter no longer than this, also where sessions never time out.
const DEBT_MAX_US: u64 = 3_600_000_000;
/// What a caller that has been heard may be sent until it proves its keys,
/// in units of [`AdmissionLimits::unproven_media`].
const HEARD_SHARE: u64 = 8;
/// How long media is still queued on a session whose share is used up. It
/// covers the round trip a genuine caller needs; after it, sends are
/// refused as if the send buffer were full.
const CLOSED_QUEUE_US: u64 = 250_000;
/// When a session held up by the engine-wide budget looks again.
const STARVED_RETRY_US: u64 = 100_000;
/// A single-place listener answers no other caller for this long after a
/// first one appeared.
const SINGLE_HEAD_START_US: u64 = 100_000;
/// Callers that may compete for that place at once, silent or heard.
const SINGLE_CANDIDATES: usize = 256;
/// A peer is gone after this many looks, a quarter of
/// [`AdmissionLimits::peer_timeout`] apart, that each found media sent and
/// nothing received since the look before.
const STRIKES: u8 = 4;
/// Entries of each queue handled in one pass.
const PER_PASS: usize = 64;
/// Ids kept for [`Engine::pop_expired`].
const EXPIRED_KEPT: usize = 65_536;

/// Path probes a caller sends again, 200 ms and a second after it connected,
/// for as long as it has heard nothing from its peer.
const PROBES: u8 = 2;
const PROBE_RETRY_US: u64 = 200_000;
/// Timestamps of sent hellos a caller remembers: 6.4 s of retries.
const HELLOS_KEPT: usize = 128;
/// Answers a caller keeps the keys of until one of them is confirmed.
const ANSWERS: usize = 16;
/// Answers after a caller's first that wait for their key exchange, and
/// the least time between two of these. One takes about a quarter of a
/// millisecond, so whatever arrives they take an eighth of the thread's time
/// at most, and never delay the engine's other sessions by more than one.
const ANSWERS_WAITING: usize = 32;
const ANSWERS_GAP_US: u64 = 2_000;
/// Answers a caller remembers having seen without keeping their keys.
const TAGS: usize = 256;
/// Longest time between two hellos of a caller that is in doubt.
const DOUBT_RETRY_MAX_US: u64 = 500_000;

/// What a listener knows about the peer of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Standing {
    /// Not accepted from a hello: this side chose the peer.
    Own,
    /// Nothing has arrived but the hello.
    Silent,
    /// It named the session's id, so it reads what is sent to its address.
    Heard,
    /// It holds the session's keys.
    Proven,
}

/// `(when, slot, session id)`: the queues are in order of time because each
/// is filled as things happen, or with one constant delay. An entry whose
/// session has moved on is skipped when it comes up.
type Watch = (u64, u32, u32);

/// Admission state of one engine.
pub(crate) struct Admission {
    limits: AdmissionLimits,
    unproven_us: u64,
    heard_us: u64,
    /// How long a caller may be silent that there was no media for, and how
    /// many callers may be.
    quiet_us: u64,
    most_silent: usize,
    look_us: u64,
    /// [`Engine::set_accepting`].
    accepting: bool,
    /// [`Engine::set_report_unproven`].
    report_unproven: bool,
    /// Live sessions accepted from hellos, and those of them that are
    /// `Silent` and `Heard`; and the new ones among the silent, which count
    /// against `max_unproven`.
    sessions: usize,
    silent: usize,
    heard: usize,
    fresh: usize,
    /// Silent sessions with the time they were accepted: the new ones, and
    /// before them those that do not count as new any more.
    fresh_q: VecDeque<Watch>,
    quiet_q: VecDeque<Watch>,
    /// Those that there was media for.
    asked_q: VecDeque<Watch>,
    heard_q: VecDeque<Watch>,
    waiting: Waiting,
    patrol_q: VecDeque<Watch>,
    /// Of `unproven_media_total`: in use, and when shares of sessions that
    /// never answered come back.
    pool_used: u64,
    debts: VecDeque<(u64, u64)>,
    /// When `run_admission` has something to do, and when the engine has to
    /// be woken for it.
    pub(crate) check_at: u64,
    pub(crate) wake_at: u64,
    pub(crate) expired: VecDeque<u32>,
    /// Counts what the application should look at: sessions reported late,
    /// sessions removed.
    pub(crate) events: u64,
    /// Single-place listener: since when somebody wants the place, and the
    /// caller the application goes by, the last it was told about (0: none).
    single_since_us: u64,
    single_reported: u32,
    /// Answers after a caller's first, waiting for their key exchange, and
    /// how many have come since the list was last empty. The next is done
    /// at `answers_at`.
    answers: Vec<RawAnswer>,
    answers_seen: u64,
    answers_at: u64,
    pub(crate) stats: AdmissionStats,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct AdmissionStats {
    pub refused: u64,
    pub no_room: u64,
    pub answers_ignored: u64,
    pub expired: u64,
    pub evicted: u64,
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

impl Admission {
    pub(crate) fn new(limits: &AdmissionLimits) -> Self {
        let unproven_us = micros(limits.unproven_timeout).max(1);
        let heard_us = micros(limits.heard_timeout).max(1);
        Self {
            limits: *limits,
            unproven_us,
            heard_us,
            quiet_us: heard_us.max(unproven_us),
            most_silent: (limits.max_sessions / 4).max(limits.max_unproven),
            look_us: (micros(limits.peer_timeout) / u64::from(STRIKES)).max(1),
            accepting: true,
            report_unproven: true,
            sessions: 0,
            silent: 0,
            heard: 0,
            fresh: 0,
            fresh_q: VecDeque::new(),
            quiet_q: VecDeque::new(),
            asked_q: VecDeque::new(),
            heard_q: VecDeque::new(),
            waiting: Waiting::new(),
            patrol_q: VecDeque::new(),
            pool_used: 0,
            debts: VecDeque::new(),
            check_at: u64::MAX,
            wake_at: u64::MAX,
            expired: VecDeque::new(),
            events: 0,
            single_since_us: 0,
            single_reported: 0,
            answers: Vec::new(),
            answers_seen: 0,
            answers_at: 0,
            stats: AdmissionStats::default(),
        }
    }

    pub(crate) fn unproven(&self) -> usize {
        self.silent
    }

    pub(crate) fn sessions(&self) -> usize {
        self.sessions
    }

    /// When [`Engine::complete_answers`] has something to do.
    fn answers_due(&self) -> u64 {
        if self.answers.is_empty() {
            u64::MAX
        } else {
            self.answers_at
        }
    }

    /// The longest latency a peer may ask for where this side wants `own`.
    pub(crate) fn latency_limit(&self, own: u64) -> u64 {
        micros(self.limits.max_latency).max(own)
    }

    fn rearm(&mut self) {
        let front = |q: &VecDeque<Watch>| q.front().map_or(u64::MAX, |w| w.0);
        let silent = front(&self.quiet_q).min(front(&self.fresh_q));
        self.wake_at = front(&self.asked_q)
            .min(silent.saturating_add(self.quiet_us))
            .min(front(&self.heard_q))
            .min(self.answers_due());
        self.check_at = self
            .wake_at
            .min(front(&self.patrol_q))
            .min(self.debts.front().map_or(u64::MAX, |d| d.0));
    }
}

// ---------------------------------------------------------------------------
// The caller's side
// ---------------------------------------------------------------------------

/// What a caller keeps until its peer is confirmed: from `connect` to the
/// first datagram that verifies under the session's keys.
pub(crate) struct Opening {
    /// The key exchange that was offered; `None` with pre-shared keys. It
    /// is given up only when an answer has been confirmed, so no answer,
    /// forged or not, can use it up.
    pub kp: Option<HybridKeypair>,
    /// The latency the application asked for (a taken answer raises the
    /// session's).
    asked_us: u64,
    /// Timestamps of the hellos sent, newest last: an answer returns one.
    hellos: VecDeque<u32>,
    /// Answers whose key exchange gave keys. Which of them are the
    /// listener's shows when a datagram verifies.
    answers: Vec<Answer>,
    active: usize,
    /// Answers seen, with how often, and how far they got, without their
    /// keys.
    tags: Vec<(u64, u8, Turn)>,
    /// A key exchange has been completed or has failed.
    tried: bool,
    probes: u8,
    next_probe_us: u64,
    /// The packets sent before the active answer was taken, and since when
    /// media has gone out under it.
    sent_before: u64,
    trial_since_us: Option<u64>,
    /// Something arrived that no answer's keys open.
    doubt: bool,
    next_hello_us: u64,
    backoff_us: u64,
}

struct Answer {
    tag: u64,
    crypto: SessionCrypto,
    peer_id: u32,
    latency_us: u32,
    rtt_us: u64,
    seen: u8,
    echoed: bool,
    failed: bool,
}

/// Which answers go first: those that return a timestamp of the caller's,
/// and of them those that have come more than once. How much more often
/// does not count, or an attacker could buy the first place with copies.
type Rank = (bool, bool);

impl Answer {
    fn rank(&self) -> Rank {
        (self.echoed, self.seen > 1)
    }
}

/// How far an answer got. The least go first, so that the same forged
/// answers over and over cannot keep the listener's from having its turn.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Turn {
    None,
    /// Its key exchange was done, but it gave way to others before media
    /// had been sent under its keys for long enough.
    Opened,
    /// Media under its keys stayed unanswered.
    Failed,
}

struct RawAnswer {
    slot: u32,
    id: u32,
    tag: u64,
    seen: u8,
    turn: Turn,
    echoed: bool,
    rtt_us: u64,
    hs: HandshakePayload,
    ct: Box<[u8; MLKEM768_CT_LEN]>,
}

impl RawAnswer {
    fn rank(&self) -> (Rank, std::cmp::Reverse<Turn>) {
        ((self.echoed, self.seen > 1), std::cmp::Reverse(self.turn))
    }
}

impl Opening {
    pub(crate) fn new(kp: Option<HybridKeypair>, asked_us: u64) -> Self {
        Self {
            kp,
            asked_us,
            hellos: VecDeque::new(),
            answers: Vec::new(),
            active: 0,
            tags: Vec::new(),
            tried: false,
            probes: 0,
            next_probe_us: 0,
            sent_before: 0,
            trial_since_us: None,
            doubt: false,
            next_hello_us: 0,
            backoff_us: 2 * HS_RETRY_US,
        }
    }

    /// The latency to ask for, whatever a taken answer has made of it.
    pub(crate) fn asked_us(&self) -> u64 {
        self.asked_us
    }

    fn note_turn(&mut self, tag: u64, turn: Turn) {
        if let Some(t) = self.tags.iter_mut().find(|t| t.0 == tag) {
            t.2 = turn;
        } else if self.tags.len() < TAGS {
            self.tags.push((tag, 1, turn));
        }
    }

    pub(crate) fn note_hello(&mut self, ts: u32) {
        if self.hellos.len() == HELLOS_KEPT {
            self.hellos.pop_front();
        }
        self.hellos.push_back(ts);
    }

    /// How long media may go unanswered under the active answer before
    /// another is tried: several of the round trips measured with it.
    fn patience_us(&self) -> u64 {
        let rtt = self.answers.get(self.active).map_or(0, |a| a.rtt_us);
        (4 * rtt + 50_000).clamp(100_000, 2_000_000)
    }

    /// When [`Engine::tend_opening`] has something to do.
    fn due_us(&self) -> u64 {
        let mut due = u64::MAX;
        if self.probes != 0 {
            due = self.next_probe_us;
        }
        if self.kp.is_some() {
            if let Some(since) = self.trial_since_us {
                due = due.min(since + self.patience_us());
            }
            if self.doubt {
                due = due.min(self.next_hello_us);
            }
        }
        due
    }
}

impl Engine {
    /// A ServerHello for slot `idx`; `hs` is its decoded body.
    #[cold]
    #[inline(never)]
    pub(crate) fn server_hello(
        &mut self,
        idx: usize,
        now_us: u64,
        from: SocketAddr,
        hs: &HandshakePayload,
        data: &[u8],
    ) {
        let Some(common) = CommonHeader::decode(data) else {
            return;
        };
        let e = &mut self.slots[idx];
        if e.peer != from || !e.is_caller {
            return;
        }
        // Gone once the peer is confirmed: later answers change nothing.
        let Some(op) = e.opening.as_mut() else {
            return;
        };
        let latency = u64::from(hs.latency_us);
        if latency < op.asked_us || latency > self.adm.latency_limit(op.asked_us) {
            self.adm.stats.answers_ignored += u64::from(latency > op.asked_us);
            return;
        }
        let rtt_us = u64::from((now_us as u32).wrapping_sub(common.timestamp_us));
        if op.kp.is_none() {
            // Pre-shared keys: the answer is signed with them. (A clear
            // caller does not exist: without keys `connect` offers a key
            // exchange.)
            let sess = e.session.as_mut().unwrap();
            if e.connected
                || sess.config().crypto.is_none()
                || data.len() != HELLO_LEN
                || common.payload_len as usize != HANDSHAKE_PAYLOAD_LEN
                || !matches_hello(sess.config(), hs, data)
            {
                return;
            }
            self.take_peer(idx, now_us, hs.peer_conn_id, latency, rtt_us);
            return;
        }
        // A key exchange was offered, so only a key exchange is an answer,
        // whatever happened before.
        if data.len() != HELLO_LEN + MLKEM768_CT_LEN
            || common.payload_len as usize != HANDSHAKE_PAYLOAD_LEN + MLKEM768_CT_LEN
            || !matches_pqc_params(e.session.as_ref().unwrap().config(), hs)
        {
            self.adm.stats.answers_ignored += 1;
            return;
        }
        // A listener returns the timestamp of the hello it answers. An
        // answer without one of this caller's comes second to any with.
        let echoed = op.hellos.contains(&common.timestamp_us);
        let rtt_us = if echoed { rtt_us } else { 0 };
        let ct: Box<[u8; MLKEM768_CT_LEN]> = Box::new(
            data[HELLO_LEN..HELLO_LEN + MLKEM768_CT_LEN]
                .try_into()
                .unwrap(),
        );
        // The listener repeats its answer unchanged (but for the
        // timestamp) for every hello.
        let tag = self.hello_index.hasher().hash_one(&data[COMMON_HDR_LEN..]);
        if let Some(k) = op.answers.iter().position(|a| a.tag == tag) {
            let a = &mut op.answers[k];
            a.seen = a.seen.saturating_add(1);
            if echoed && !a.echoed {
                (a.echoed, a.rtt_us) = (true, rtt_us);
            }
            let better = !a.failed && a.rank() > op.answers[op.active].rank();
            if better {
                self.use_answer(idx, now_us, k);
            }
            return;
        }
        let mut raw = RawAnswer {
            slot: idx as u32,
            id: common.conn_id,
            tag,
            seen: 1,
            turn: Turn::None,
            echoed,
            rtt_us,
            hs: hs.clone(),
            ct,
        };
        if echoed && !op.tried {
            // The first answer, in practice the only one: at once.
            op.tried = true;
            self.complete_answer(now_us, &raw);
            return;
        }
        // Another one. Which is the listener's cannot be told from the
        // message, so none is refused; but each costs a key exchange, so
        // these are done one at a time, spread out, and few wait: picked at
        // random from all that came (an attacker that puts any number in
        // front of the listener's does not keep that out), those seen
        // before first (the listener's comes again with every hello), and
        // of these the ones that have not had their turn.
        if let Some(t) = op.tags.iter_mut().find(|t| t.0 == tag) {
            t.1 = t.1.saturating_add(1);
            (raw.seen, raw.turn) = (t.1, t.2);
        } else if op.tags.len() < TAGS {
            op.tags.push((tag, 1, Turn::None));
        } else {
            let at = self.hello_index.hasher().hash_one((tag, now_us)) as usize % TAGS;
            op.tags[at] = (tag, 1, Turn::None);
        }
        self.adm.answers_seen += 1;
        let waiting = &mut self.adm.answers;
        if let Some(w) = waiting.iter_mut().find(|w| w.tag == tag) {
            if raw.rank() > w.rank() {
                *w = raw;
            }
            return;
        }
        if waiting.len() < ANSWERS_WAITING {
            waiting.push(raw);
            self.adm.rearm();
            return;
        }
        self.adm.stats.answers_ignored += 1;
        let pick = self
            .hello_index
            .hasher()
            .hash_one((tag, now_us, self.adm.answers_seen))
            % self.adm.answers_seen;
        let least = (0..waiting.len()).min_by_key(|&i| waiting[i].rank()).unwrap();
        if waiting[least].rank() < raw.rank() {
            waiting[least] = raw;
        } else if let Some(w) = waiting.get_mut(pick as usize).filter(|w| w.rank() == raw.rank()) {
            *w = raw;
        }
    }

    /// Completes one of the key exchanges left by
    /// [`server_hello`](Self::server_hello). The next has to wait for
    /// `ANSWERS_GAP_US`: the engine sleeps in between, however fast forged
    /// answers come in.
    fn complete_answers(&mut self, now_us: u64) {
        loop {
            let waiting = &mut self.adm.answers;
            let Some(next) = (0..waiting.len()).max_by_key(|&i| waiting[i].rank()) else {
                break;
            };
            let raw = waiting.swap_remove(next);
            let e = &self.slots[raw.slot as usize];
            // (Those of a caller that is confirmed or gone cost nothing.)
            if e.local_id == raw.id && e.opening.is_some() {
                self.complete_answer(now_us, &raw);
                self.adm.answers_at = now_us.saturating_add(ANSWERS_GAP_US);
                break;
            }
        }
        if self.adm.answers.is_empty() {
            self.adm.answers_seen = 0;
        }
    }

    fn complete_answer(&mut self, now_us: u64, raw: &RawAnswer) {
        let idx = raw.slot as usize;
        let e = &mut self.slots[idx];
        let Some(op) = e.opening.as_mut() else {
            return;
        };
        op.note_turn(raw.tag, raw.turn.max(Turn::Opened));
        let Some(crypto) = op
            .kp
            .as_ref()
            .and_then(|kp| kp.decapsulate(&raw.hs.pubkey, &raw.ct, None))
        else {
            self.adm.stats.answers_ignored += 1;
            return;
        };
        if op.answers.len() == ANSWERS {
            let active = op.active;
            let others = || (0..ANSWERS).filter(move |&i| i != active);
            let at = others()
                .find(|&i| op.answers[i].failed)
                .or_else(|| others().min_by_key(|&i| op.answers[i].rank()))
                .unwrap();
            op.answers.remove(at);
            op.active -= usize::from(at < active);
        }
        op.answers.push(Answer {
            tag: raw.tag,
            crypto,
            peer_id: raw.hs.peer_conn_id,
            latency_us: raw.hs.latency_us,
            rtt_us: raw.rtt_us,
            seen: raw.seen,
            echoed: raw.echoed,
            // (One that is back must not push out those still waiting for
            // their turn.)
            failed: raw.turn == Turn::Failed,
        });
        // The one in use stays until it has had its chance, unless this
        // one has come again and that one has not.
        let new = op.answers.len() - 1;
        let current = &op.answers[op.active];
        if !e.connected || current.failed || op.answers[new].rank() > current.rank() {
            self.use_answer(idx, now_us, new);
        }
    }

    /// Goes on under answer `k` of the key exchange.
    fn use_answer(&mut self, idx: usize, now_us: u64, k: usize) {
        let e = &mut self.slots[idx];
        let op = e.opening.as_mut().unwrap();
        op.active = k;
        let a = &op.answers[k];
        let sess = e.session.as_mut().unwrap();
        sess.set_crypto(a.crypto.clone());
        let (peer_id, latency, rtt) = (a.peer_id, a.latency_us.into(), a.rtt_us);
        self.take_peer(idx, now_us, peer_id, latency, rtt);
    }

    /// The caller's session is connected, to `peer_id`.
    fn take_peer(&mut self, idx: usize, now_us: u64, peer_id: u32, latency: u64, rtt_us: u64) {
        let e = &mut self.slots[idx];
        let sess = e.session.as_mut().unwrap();
        let op = e.opening.as_mut().unwrap();
        e.peer_id = peer_id;
        e.connected = true;
        sess.set_peer_conn_id(peer_id);
        sess.set_latency_us(latency);
        let measured = (50..5_000_000).contains(&rtt_us);
        if measured {
            // (The session sends its first path probe with it.)
            sess.seed_rtt_us(rtt_us);
        }
        op.probes = PROBES + u8::from(!measured);
        op.next_probe_us = now_us + if measured { PROBE_RETRY_US } else { 0 };
        op.sent_before = sess.stats().pkts_sent;
        op.trial_since_us = None;
        self.schedule(idx, Some(0));
    }

    /// The caller's timers between connecting and the confirmation.
    fn tend_opening(&mut self, idx: usize, now_us: u64) {
        let e = &mut self.slots[idx];
        let (peer, peer_id) = (e.peer, e.peer_id);
        let Some(op) = e.opening.as_mut() else {
            return;
        };
        if op.probes != 0 && now_us >= op.next_probe_us {
            // Until something comes back the listener may not know that its
            // answer arrived (the first probe can be lost, and is not sent
            // at all when no round trip was measured).
            op.probes -= 1;
            op.next_probe_us = now_us + (PROBE_RETRY_US << (2 * (PROBES - op.probes)));
            let last = op.probes == 0 && op.kp.is_none();
            let st = e.session.as_ref().unwrap().stats();
            let mut probe = [0u8; COMMON_HDR_LEN];
            CommonHeader {
                pkt_type: PacketType::PathProbe,
                flags: 0,
                path_id: 0,
                payload_len: 0,
                conn_id: peer_id,
                seq: st.srtt_us,
                timestamp_us: st.rttvar_us,
            }
            .encode(&mut probe);
            if last {
                // Pre-shared keys: the answer was authentic, nothing else
                // is open.
                e.opening = None;
                e.unsettled = false;
            }
            self.queue_hello(now_us, peer, &probe);
        }
        let e = &mut self.slots[idx];
        let Some(op) = e.opening.as_mut().filter(|op| op.kp.is_some()) else {
            return;
        };
        let failed = op
            .trial_since_us
            .is_some_and(|since| now_us >= since + op.patience_us());
        if failed {
            // A listener with these keys would have sent feedback.
            let active = op.active;
            op.answers[active].failed = true;
            op.note_turn(op.answers[active].tag, Turn::Failed);
            op.doubt = true;
            op.trial_since_us = Some(now_us);
            let fresh = |op: &Opening| {
                (0..op.answers.len())
                    .filter(|&i| !op.answers[i].failed)
                    .max_by_key(|&i| op.answers[i].rank())
            };
            let next = fresh(op).or_else(|| {
                // All had their turn: round again (the path may have been
                // down while the right one was tried).
                op.answers.iter_mut().for_each(|a| a.failed = false);
                (op.answers.len() > 1).then_some((active + 1) % op.answers.len())
            });
            if let Some(k) = next {
                self.use_answer(idx, now_us, k);
            }
        }
        let e = &mut self.slots[idx];
        let op = e.opening.as_mut().unwrap();
        if op.doubt && now_us >= op.next_hello_us {
            // The listener's answer may have been lost: ask again. It
            // repeats what it said.
            op.doubt = false;
            op.next_hello_us = now_us + op.backoff_us;
            op.backoff_us = (2 * op.backoff_us).min(DOUBT_RETRY_MAX_US);
            self.send_client_hello(idx, now_us);
        }
    }

    /// A datagram for a caller whose peer is not confirmed yet. True when
    /// the session took it.
    fn caller_dgram(&mut self, idx: usize, now_us: u64, authentic: bool, data: &mut [u8]) -> bool {
        let waited_us = self.quiet.waited_us;
        let e = &mut self.slots[idx];
        let sess = e.session.as_mut().unwrap();
        let Some(op) = e.opening.as_mut() else {
            return sess.on_datagram_waited(now_us, waited_us, data);
        };
        if !authentic {
            return sess.on_datagram_waited(now_us, waited_us, data);
        }
        let mut ok = false;
        let mut other = None;
        if op.answers.len() <= 1 {
            ok = sess.on_datagram_waited(now_us, waited_us, data);
        } else {
            // Whose keys open it? A failed attempt spoils the bytes.
            let mut copy = [0u8; MAX_DATAGRAM_LEN + 64];
            let n = data.len().min(copy.len());
            let first = op.active;
            let order = std::iter::once(first).chain((0..op.answers.len()).filter(|&i| i != first));
            for k in order {
                let a = &op.answers[k];
                sess.set_crypto(a.crypto.clone());
                sess.set_peer_conn_id(a.peer_id);
                copy[..n].copy_from_slice(&data[..n]);
                if sess.on_datagram_waited(now_us, waited_us, &mut copy[..n]) {
                    ok = true;
                    other = (k != first).then_some(k);
                    break;
                }
            }
            if !ok {
                let a = &op.answers[first];
                sess.set_crypto(a.crypto.clone());
                sess.set_peer_conn_id(a.peer_id);
            }
        }
        if let Some(k) = other {
            self.use_answer(idx, now_us, k);
        }
        let e = &mut self.slots[idx];
        if ok {
            // Confirmed. The key pair and the other answers are dropped.
            e.opening = None;
            e.unsettled = false;
        } else if let Some(op) = e.opening.as_mut().filter(|op| op.kp.is_some()) {
            op.doubt = true;
            self.schedule(idx, Some(0));
        }
        ok
    }

    // -----------------------------------------------------------------------
    // Both sides: the paths of an unsettled slot
    // -----------------------------------------------------------------------

    /// [`handle_local_dgram`](Self::handle_local_dgram) for the media,
    /// feedback and probes of an unsettled slot.
    #[cold]
    #[inline(never)]
    pub(crate) fn unsettled_dgram(
        &mut self,
        idx: usize,
        now_us: u64,
        from: SocketAddr,
        data: &mut [u8],
    ) {
        // Decoded once more, so that the data path need not keep it.
        let Some(common) = CommonHeader::decode(data) else {
            return;
        };
        let e = &mut self.slots[idx];
        if !e.connected {
            return;
        }
        let s = e.session.as_mut().unwrap();
        // These three are taken only if they verify under the session's
        // keys; a probe is taken from anybody.
        let authentic = s.is_encrypted()
            && matches!(
                common.pkt_type,
                PacketType::SourceData | PacketType::CodedRepair | PacketType::Feedback
            );
        let known = if common.path_id == 0 {
            e.peer == from
        } else {
            s.paths_mut().peer_of(common.path_id) == Some(from)
        };
        if !known && !authentic {
            return;
        }
        let ok = if e.is_caller {
            self.caller_dgram(idx, now_us, authentic, data)
        } else {
            s.on_datagram_waited(now_us, self.quiet.waited_us, data)
        };
        // A probe shows that somebody reads what is sent to its address, also
        // when the session does not believe the round trip it claims.
        let probe = common.pkt_type == PacketType::PathProbe;
        if !ok && !probe {
            return;
        }
        if ok && self.slots[idx].follow(&common, from, known, now_us) {
            self.move_peer(idx, from);
        }
        match self.slots[idx].standing {
            Standing::Silent | Standing::Heard if authentic => self.prove(idx, now_us),
            Standing::Silent if probe => self.hear(idx, now_us),
            _ => {}
        }
        self.schedule(idx, Some(0));
    }

    /// The turn of an unsettled slot in a pass.
    #[cold]
    #[inline(never)]
    pub(crate) fn serve_unsettled(&mut self, idx: usize, now_us: u64) -> io::Result<()> {
        let e = &self.slots[idx];
        if !e.connected {
            // (Media queued meanwhile asks for a turn too.)
            if now_us >= e.last_hs_us.saturating_add(HS_RETRY_US) {
                self.send_client_hello(idx, now_us);
            }
            return Ok(());
        }
        let is_caller = e.is_caller;
        if is_caller {
            self.tend_opening(idx, now_us);
        }
        let s = self.slots[idx].session.as_mut().unwrap();
        s.on_timer(now_us);
        self.media_ticks += u64::from(s.has_buffered_media());
        if self.blocked {
            return Ok(());
        }
        for _ in 0..MAX_SEND_PER_SESSION {
            if self.media_room(idx) == 0 {
                let e = &mut self.slots[idx];
                if e.closed_since_us == 0 && e.session.as_ref().unwrap().has_tx_work() {
                    e.closed_since_us = now_us.max(1);
                    if e.media_since_us == 0 {
                        self.expect_answer(idx, now_us);
                    }
                }
                break;
            }
            let Some(n) = self.stage_one(idx, now_us)? else {
                break;
            };
            let e = &mut self.slots[idx];
            let held_up = std::mem::take(&mut e.closed_since_us) != 0;
            e.spent += n as u64;
            if e.standing == Standing::Silent {
                self.adm.pool_used += n as u64;
            }
            if e.media_since_us == 0 {
                e.media_since_us = now_us.max(1);
                if !held_up {
                    self.expect_answer(idx, now_us);
                }
            }
        }
        if is_caller {
            let e = &mut self.slots[idx];
            let sent = e.session.as_ref().unwrap().stats().pkts_sent;
            if let Some(op) = e.opening.as_mut() {
                if op.trial_since_us.is_none() && sent != op.sent_before {
                    op.trial_since_us = Some(now_us);
                }
            }
        }
        Ok(())
    }

    /// Stages the session's next datagram; its length, or `None` when there
    /// is none or no room for it.
    fn stage_one(&mut self, idx: usize, now: u64) -> io::Result<Option<usize>> {
        #[cfg(target_os = "linux")]
        if self.ring_mode {
            return self.stage_one_ring(idx, now);
        }
        if self.outbox.full() {
            self.flush_pending(now)?;
            if self.blocked {
                return Ok(None);
            }
        }
        let e = &mut self.slots[idx];
        let s = e.session.as_mut().unwrap();
        let Some((path, n)) = s.poll_transmit(now, self.outbox.slot()) else {
            return Ok(None);
        };
        let expires = now.saturating_add(s.latency_us().clamp(1, 100_000));
        let dst = destination(s, path, &e.peer);
        self.outbox.commit(n, dst, idx, e.local_id, expires);
        Ok(Some(n))
    }

    /// The next deadline of an unsettled slot.
    #[cold]
    #[inline(never)]
    pub(crate) fn unsettled_due(&self, idx: usize, now_us: u64) -> Option<u64> {
        let e = &self.slots[idx];
        if !e.connected {
            return Some(e.last_hs_us.saturating_add(HS_RETRY_US));
        }
        let own = e.opening.as_ref().map_or(u64::MAX, |op| op.due_us());
        if !e.is_caller && self.media_room(idx) == 0 {
            // Nothing has arrived but probes, so all this session could do
            // is send media, and it may not. Its peer's next datagram gives
            // it a turn; the engine-wide budget has to be looked at.
            let starved = e.standing == Standing::Silent
                && e.spent < self.adm.limits.unproven_media as u64;
            return starved.then_some(now_us + STARVED_RETRY_US);
        }
        let due = e
            .session
            .as_ref()
            .and_then(|s| s.next_timeout_us(now_us))
            .unwrap_or(u64::MAX)
            .min(own);
        (due != u64::MAX).then_some(if due <= now_us { 0 } else { due })
    }

    /// Whether media for an unsettled slot is still queued.
    #[cold]
    #[inline(never)]
    pub(crate) fn queue_open(&self, idx: usize, now_us: u64) -> bool {
        let since = self.slots[idx].closed_since_us;
        since == 0 || now_us.saturating_sub(since) <= CLOSED_QUEUE_US
    }

    // -----------------------------------------------------------------------
    // The listener's side
    // -----------------------------------------------------------------------

    /// Pops the id of a session the engine removed by itself: an accepted
    /// one whose caller was never heard from
    /// ([`AdmissionLimits::unproven_timeout`]), had to make room for
    /// another, said nothing more
    /// ([`AdmissionLimits::heard_timeout`]), or stopped answering
    /// ([`AdmissionLimits::peer_timeout`]).
    /// Such an id is unknown to the engine from then on, as after
    /// [`remove_session`](Self::remove_session). A session that goes before
    /// [`pop_accepted`](Self::pop_accepted) has returned it is not reported
    /// by either. The newest 65,536 ids are kept.
    pub fn pop_expired(&mut self) -> Option<u32> {
        self.adm.expired.pop_front()
    }

    /// Stops (`false`) or resumes answering new callers. Existing sessions
    /// go on, and one whose ServerHello was lost still gets it again; a new
    /// caller hears nothing and repeats its hello every 50 ms, so it
    /// connects when the listener resumes.
    pub fn set_accepting(&mut self, on: bool) {
        self.adm.accepting = on;
    }

    /// Whether [`pop_accepted`](Self::pop_accepted) returns a session as
    /// soon as its ServerHello is on its way (`true`, the default: an
    /// application that sends to its callers then loses no time), or only
    /// when its caller has been heard from, one round trip later (`false`:
    /// what an application that receives from its callers wants, as hellos
    /// with false addresses then never reach it).
    pub fn set_report_unproven(&mut self, on: bool) {
        self.adm.report_unproven = on;
    }

    /// Bytes slot `idx` may be sent now, in view of what its peer has shown.
    fn media_room(&self, idx: usize) -> u64 {
        let e = &self.slots[idx];
        let share = self.adm.limits.unproven_media as u64;
        match e.standing {
            Standing::Silent => share.saturating_sub(e.spent).min(
                (self.adm.limits.unproven_media_total as u64).saturating_sub(self.adm.pool_used),
            ),
            Standing::Heard => share.saturating_mul(HEARD_SHARE).saturating_sub(e.spent),
            Standing::Own | Standing::Proven => u64::MAX,
        }
    }

    /// Whether a first hello, from `from`, may go on to a key exchange or a
    /// session.
    pub(crate) fn may_admit(&mut self, now_us: u64, from: SocketAddr) -> bool {
        let pending = self.hello_pending.len();
        if !self.adm.accepting {
            self.adm.stats.no_room += 1;
            return false;
        }
        if self.single_listener {
            let wanted = self.adm.silent + self.adm.heard + pending;
            if wanted == 0 {
                self.adm.single_since_us = now_us;
            }
            // The first caller to arrive gets a head start on the others,
            // so that an ordinary listener never answers two.
            if self.single_taken()
                || (wanted != 0
                    && now_us.saturating_sub(self.adm.single_since_us) < SINGLE_HEAD_START_US)
            {
                return false;
            }
        }
        let room = self.make_room(now_us, pending, from);
        self.adm.stats.no_room += u64::from(!room);
        room
    }

    /// The place of a single-place listener is held by a peer that has sent
    /// a datagram only it can write. A caller that has merely been heard is
    /// a candidate like any other: a stranger gets that far with two
    /// datagrams, and stays there without another word.
    fn single_taken(&self) -> bool {
        self.listener_sessions != self.adm.silent + self.adm.heard
    }

    /// Makes room for one more session, for a caller at `from`, beside
    /// `pending` that are on their way.
    fn make_room(&mut self, now_us: u64, pending: usize, from: SocketAddr) -> bool {
        if self.single_listener {
            // Two at least: the one the application goes by, and another.
            let most = self.adm.limits.max_unproven.clamp(2, SINGLE_CANDIDATES);
            while self.adm.silent + self.adm.heard + pending >= most {
                if !self.evict_silent(now_us) && !self.evict_heard(now_us, from) {
                    return false;
                }
            }
        }
        while self.adm.fresh + pending >= self.adm.limits.max_unproven {
            if !self.retire_fresh(now_us) {
                return false;
            }
        }
        while self.adm.silent + pending >= self.adm.most_silent {
            if !self.evict_silent(now_us) {
                return false;
            }
        }
        while self.adm.sessions + pending >= self.adm.limits.max_sessions {
            if !self.evict_silent(now_us) && !self.evict_heard(now_us, from) {
                return false;
            }
        }
        true
    }

    /// `accept_hello` asks again: things may have changed since the hello
    /// was taken in.
    pub(crate) fn may_accept(&mut self, now_us: u64, from: SocketAddr) -> bool {
        if self.single_listener && self.single_taken() {
            return false;
        }
        let room = self.adm.accepting && self.make_room(now_us, 0, from);
        self.adm.stats.no_room += u64::from(!room);
        room
    }

    /// Tells the application of accepted session `idx`, once.
    fn tell(&mut self, idx: usize) {
        let e = &mut self.slots[idx];
        if !std::mem::replace(&mut e.told, true) {
            self.accepted.push_back(e.local_id);
            self.adm.events += 1;
        }
    }

    /// Single-place listener: the application goes by `idx` from here on.
    /// If it was told of another since it was told of `idx`, it is told of
    /// `idx` again.
    fn go_by(&mut self, idx: usize) {
        let e = &mut self.slots[idx];
        let id = e.local_id;
        let was = std::mem::replace(&mut self.adm.single_reported, id);
        if was != id && e.told && !self.accepted.contains(&id) {
            e.told_again = true;
            self.accepted.push_back(id);
            self.adm.events += 1;
        } else {
            self.tell(idx);
        }
    }

    /// Single-place listener: the caller the application went by has gone.
    /// The oldest of the others takes over, one that was heard before any
    /// that was not.
    fn go_by_another(&mut self) {
        let heard = self
            .adm
            .heard_q
            .iter()
            .find(|&&(_, i, id)| self.slots[i as usize].is_now(id, Standing::Heard));
        let next = heard.or_else(|| {
            let quiet = self.adm.quiet_q.iter().chain(&self.adm.fresh_q);
            quiet.chain(&self.adm.asked_q).find(|&&(_, i, id)| {
                self.adm.report_unproven && self.slots[i as usize].is_now(id, Standing::Silent)
            })
        });
        if let Some(&(_, i, _)) = next {
            self.go_by(i as usize);
        }
    }

    /// Slot `idx` holds a session just made from a hello.
    pub(crate) fn admitted(&mut self, idx: usize, now_us: u64) {
        let e = &mut self.slots[idx];
        e.standing = Standing::Silent;
        e.unsettled = true;
        (e.told, e.told_again) = (false, false);
        // For a listener's session: when it was accepted.
        e.last_hs_us = now_us;
        let id = e.local_id;
        e.fresh = true;
        self.adm.sessions += 1;
        self.adm.silent += 1;
        self.adm.fresh += 1;
        if self.adm.fresh_q.len() > 2 * self.adm.fresh + 64 {
            let slots = &self.slots;
            self.adm
                .fresh_q
                .retain(|&(_, i, id)| slots[i as usize].is_now(id, Standing::Silent));
        }
        self.adm.fresh_q.push_back((now_us, idx as u32, id));
        self.adm.rearm();
        // One place: the application hears of the first candidate, as it
        // always did, and of another only if that one shows more.
        if !self.adm.report_unproven {
        } else if !self.single_listener {
            self.tell(idx);
        } else if self.adm.single_reported == 0 {
            self.go_by(idx);
        }
    }

    /// There is media for silent session `idx`, for the first time.
    fn expect_answer(&mut self, idx: usize, now_us: u64) {
        let e = &self.slots[idx];
        if e.standing == Standing::Silent {
            let due = now_us.saturating_add(self.adm.unproven_us);
            let id = e.local_id;
            if self.adm.asked_q.len() > 2 * self.adm.silent + 64 {
                let slots = &self.slots;
                self.adm
                    .asked_q
                    .retain(|&(_, i, id)| slots[i as usize].is_now(id, Standing::Silent));
            }
            self.adm.asked_q.push_back((due, idx as u32, id));
            self.adm.rearm();
        }
    }

    /// Slot `idx` is not `Silent` any more, or does not count as new.
    fn not_fresh(&mut self, idx: usize) {
        self.adm.fresh -= usize::from(std::mem::take(&mut self.slots[idx].fresh));
    }

    /// The caller of `idx` reads what is sent to its address.
    fn hear(&mut self, idx: usize, now_us: u64) {
        self.not_fresh(idx);
        let e = &mut self.slots[idx];
        e.standing = Standing::Heard;
        e.closed_since_us = 0;
        let id = e.local_id;
        self.adm.waiting.heard(idx as u32, e.peer);
        self.adm.pool_used -= e.spent;
        self.adm.silent -= 1;
        self.adm.heard += 1;
        if self.adm.heard_q.len() > 2 * self.adm.heard + 64 {
            let slots = &self.slots;
            self.adm
                .heard_q
                .retain(|&(_, i, id)| slots[i as usize].is_now(id, Standing::Heard));
        }
        let due = now_us.saturating_add(self.adm.heard_us);
        self.adm.heard_q.push_back((due, idx as u32, id));
        self.watch(idx, now_us);
        if !self.single_listener {
            self.tell(idx);
            return;
        }
        // An application that sends to the caller it goes by should not go
        // on with one that is silent when there is one that is not.
        let by = self.slot_of(self.adm.single_reported);
        if by.is_none_or(|i| self.slots[i].standing == Standing::Silent) {
            self.go_by(idx);
        }
    }

    /// The caller of `idx` holds the session's keys: nothing is open.
    fn prove(&mut self, idx: usize, now_us: u64) {
        self.not_fresh(idx);
        let e = &mut self.slots[idx];
        self.adm.waiting.proven(idx as u32, e.peer);
        let was = std::mem::replace(&mut e.standing, Standing::Proven);
        e.unsettled = false;
        e.closed_since_us = 0;
        // The ServerHello need not be repeated any more: its ciphertext
        // (1,088 bytes) goes, and a stale copy of the hello gets no answer.
        e.pqc_confirmed |= e.pqc_reply.take().is_some();
        if was == Standing::Silent {
            self.adm.pool_used -= e.spent;
            self.adm.silent -= 1;
            self.watch(idx, now_us);
        } else {
            self.adm.heard -= 1;
        }
        if self.single_listener {
            self.claim_place(idx);
        }
        self.tell(idx);
    }

    /// From here on the session goes when media stays unanswered.
    fn watch(&mut self, idx: usize, now_us: u64) {
        let e = &mut self.slots[idx];
        e.watch_sent = e.sent + e.dropped;
        e.strikes = 0;
        let due = now_us.saturating_add(self.adm.look_us);
        self.adm.patrol_q.push_back((due, idx as u32, e.local_id));
        // Entries of sessions that have been heard are at the front in the
        // ordinary case: the engine need not wake for them.
        for q in [&mut self.adm.asked_q, &mut self.adm.fresh_q] {
            while let Some(&(_, i, id)) = q.front() {
                if self.slots[i as usize].is_now(id, Standing::Silent) {
                    break;
                }
                q.pop_front();
            }
        }
        self.adm.rearm();
    }

    /// `idx` wins the place of a single-place listener.
    fn claim_place(&mut self, idx: usize) {
        self.go_by(idx);
        for i in 0..self.slots.len() {
            let e = &self.slots[i];
            if i != idx
                && e.session.is_some()
                && matches!(e.standing, Standing::Silent | Standing::Heard)
            {
                self.expire(i);
            }
        }
    }

    /// The silent session that has been there longest, and since when.
    fn oldest_silent(&mut self) -> Option<(u64, usize)> {
        for q in [&mut self.adm.quiet_q, &mut self.adm.fresh_q] {
            while let Some(&(since, i, id)) = q.front() {
                if self.slots[i as usize].is_now(id, Standing::Silent) {
                    return Some((since, i as usize));
                }
                q.pop_front();
            }
        }
        None
    }

    /// The oldest of the new callers does not count as one any longer if a
    /// genuine one would have been heard by now. It goes if there was media
    /// for it all the same: with a stream under way every session of a hello
    /// that nobody stands behind would otherwise be served for
    /// `unproven_timeout`.
    fn retire_fresh(&mut self, now_us: u64) -> bool {
        while let Some(&(since, i, id)) = self.adm.fresh_q.front() {
            let e = &self.slots[i as usize];
            if !e.is_now(id, Standing::Silent) {
                self.adm.fresh_q.pop_front();
                continue;
            }
            if now_us.saturating_sub(since) < EVICT_AGE_US {
                return false;
            }
            self.adm.fresh_q.pop_front();
            if e.unanswered_us(now_us) >= EVICT_AGE_US / 2 {
                self.adm.stats.evicted += 1;
                self.expire(i as usize);
                return true;
            }
            self.not_fresh(i as usize);
            if self.adm.quiet_q.len() > 2 * (self.adm.silent - self.adm.fresh) + 64 {
                let slots = &self.slots;
                self.adm
                    .quiet_q
                    .retain(|&(_, i, id)| slots[i as usize].is_now(id, Standing::Silent));
            }
            self.adm.quiet_q.push_back((since, i, id));
            return true;
        }
        false
    }

    fn evict_silent(&mut self, now_us: u64) -> bool {
        // First one that did not answer when there was media for it.
        let mut goes = None;
        while let Some(&(_, i, id)) = self.adm.asked_q.front() {
            let e = &self.slots[i as usize];
            if e.is_now(id, Standing::Silent) {
                goes = (e.unanswered_us(now_us) >= EVICT_AGE_US).then_some(i as usize);
                break;
            }
            self.adm.asked_q.pop_front();
        }
        let old = |&(since, _): &(u64, usize)| now_us.saturating_sub(since) >= EVICT_AGE_US;
        let Some(i) = goes.or_else(|| self.oldest_silent().filter(old).map(|o| o.1)) else {
            return false;
        };
        self.adm.stats.evicted += 1;
        self.expire(i);
        true
    }

    /// Room for a caller at `from` in the place of one that has been heard;
    /// the one a single-place listener goes by last of all.
    fn evict_heard(&mut self, now_us: u64, from: SocketAddr) -> bool {
        let by = self.adm.single_reported;
        let last = |i: u32| by != 0 && self.slots[i as usize].local_id == by;
        let Some(i) = self.adm.waiting.gives_way(from, last) else {
            return false;
        };
        if now_us.saturating_sub(self.slots[i as usize].last_hs_us) < EVICT_AGE_US {
            return false;
        }
        self.adm.stats.evicted += 1;
        self.expire(i as usize);
        true
    }

    /// Removes an accepted session on the engine's own account.
    fn expire(&mut self, idx: usize) {
        let e = &self.slots[idx];
        let id = e.local_id;
        let told = e.told && (e.told_again || !self.accepted.contains(&id));
        self.remove_session(id);
        self.adm.stats.expired += 1;
        if told {
            if self.adm.expired.len() == EXPIRED_KEPT {
                self.adm.expired.pop_front();
            }
            self.adm.expired.push_back(id);
            self.adm.events += 1;
        }
    }

    /// Slot `idx` is about to lose its session: takes it off the books.
    pub(crate) fn unadmit(&mut self, idx: usize) {
        self.not_fresh(idx);
        self.adm.waiting.gone(idx as u32);
        let e = &mut self.slots[idx];
        e.unsettled = false;
        e.opening = None;
        e.pqc_reply = None;
        match std::mem::replace(&mut e.standing, Standing::Own) {
            Standing::Own => return,
            Standing::Silent => {
                self.adm.silent -= 1;
                if e.spent != 0 {
                    // What was sent to an address nobody answered from
                    // counts for a while longer.
                    let long = self.adm.unproven_us.saturating_mul(LONG).min(DEBT_MAX_US);
                    let back = e.last_hs_us.saturating_add(long);
                    match self.adm.debts.back_mut() {
                        Some(d) if d.0.saturating_add(1_000_000) >= back => d.1 += e.spent,
                        _ => self.adm.debts.push_back((back, e.spent)),
                    }
                }
            }
            Standing::Heard => self.adm.heard -= 1,
            Standing::Proven => {}
        }
        self.adm.sessions -= 1;
        let id = e.local_id;
        self.adm.rearm();
        if self.adm.single_reported == id {
            self.adm.single_reported = 0;
            if self.single_listener {
                self.go_by_another();
            }
        }
    }

    /// A caller's further answers, and timeouts, at most `PER_PASS` of each
    /// kind.
    #[cold]
    pub(crate) fn run_admission(&mut self, now_us: u64) {
        if self.adm.answers_due() <= now_us {
            self.complete_answers(now_us);
        }
        while let Some(&(_, bytes)) = self.adm.debts.front().filter(|d| d.0 <= now_us) {
            self.adm.debts.pop_front();
            self.adm.pool_used -= bytes;
        }
        for _ in 0..PER_PASS {
            let Some(&(_, i, id)) = self.adm.asked_q.front().filter(|w| w.0 <= now_us) else {
                break;
            };
            self.adm.asked_q.pop_front();
            let e = &self.slots[i as usize];
            if !e.is_now(id, Standing::Silent) {
                continue;
            }
            let wait = self.adm.unproven_us;
            let most = wait.saturating_mul(if e.media_since_us == 0 { LONG } else { 1 });
            if e.unanswered_us(now_us) >= most {
                self.expire(i as usize);
            } else {
                self.adm.asked_q.push_back((now_us.saturating_add(wait), i, id));
            }
        }
        let quiet_end = self.adm.quiet_us != u64::MAX;
        for _ in 0..if quiet_end { PER_PASS } else { 0 } {
            let Some((since, i)) = self.oldest_silent() else {
                break;
            };
            if since.saturating_add(self.adm.quiet_us) > now_us {
                break;
            }
            if self.slots[i].unanswered_us(now_us) == 0 {
                self.expire(i);
            } else {
                // `asked_q` has it, and its time is not over.
                self.not_fresh(i);
                if self.adm.quiet_q.pop_front().is_none() {
                    self.adm.fresh_q.pop_front();
                }
            }
        }
        for _ in 0..PER_PASS {
            let Some(&(_, i, id)) = self.adm.heard_q.front().filter(|w| w.0 <= now_us) else {
                break;
            };
            self.adm.heard_q.pop_front();
            if self.slots[i as usize].is_now(id, Standing::Heard) {
                self.expire(i as usize);
            }
        }
        let look = self.adm.look_us;
        for _ in 0..PER_PASS {
            let Some(&(due, i, id)) = self.adm.patrol_q.front().filter(|w| w.0 <= now_us) else {
                break;
            };
            self.adm.patrol_q.pop_front();
            let e = &mut self.slots[i as usize];
            if !(e.is_now(id, Standing::Heard) || e.is_now(id, Standing::Proven)) {
                continue;
            }
            let paths = e.session.as_mut().unwrap().paths_mut().paths();
            let last_rx = paths.iter().map(|p| p.last_rx_us).max().unwrap_or(0);
            let sent = e.sent + e.dropped;
            if last_rx >= due.saturating_sub(look) {
                e.strikes = 0;
            } else if sent != e.watch_sent || e.closed_since_us != 0 {
                e.strikes += 1;
            }
            e.watch_sent = sent;
            if e.strikes >= STRIKES {
                self.expire(i as usize);
            } else {
                self.adm.patrol_q.push_back((now_us.saturating_add(look), i, id));
            }
        }
        self.adm.rearm();
    }
}

impl SlotEntry {
    /// The slot still holds session `id`, in this standing.
    fn is_now(&self, id: u32, standing: Standing) -> bool {
        self.local_id == id && self.standing == standing && self.session.is_some()
    }

    /// How long ago media first went to a silent session, or was to go and was
    /// held up; 0 if there was none.
    fn unanswered_us(&self, now_us: u64) -> u64 {
        match (self.media_since_us, self.closed_since_us) {
            (0, 0) => 0,
            (0, since) | (since, _) => now_us.saturating_sub(since).max(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wavey_rt_core::FecMode;

    /// An engine and a session in it that sends to `peer`; `None` (skip)
    /// where the kernel has no such interface.
    fn sender(io: IoBackend, peer: SocketAddr) -> Option<(Engine, u32)> {
        let cfg = EngineConfig {
            io,
            ..EngineConfig::default()
        };
        let mut eng = match Engine::open("127.0.0.1:0".parse().unwrap(), &cfg) {
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                eprintln!("SKIP {io:?}: {e}");
                return None;
            }
            eng => eng.unwrap(),
        };
        let id = eng.add_session(
            peer,
            SessionConfig {
                peer_conn_id: 0x4000_0001,
                latency_us: 5_000,
                max_bw_bps: 0, // no pacing
                fec_mode: FecMode::Off,
                ..SessionConfig::default()
            },
            None,
        );
        Some((eng, id))
    }

    fn sink() -> (UdpSocket, SocketAddr) {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let addr = s.local_addr().unwrap();
        (s, addr)
    }

    /// A session under a limit has its datagrams staged one by one. They go to
    /// the path the session chose, as everybody else's do.
    #[test]
    fn a_limited_session_uses_the_path_it_chose() {
        for io in [IoBackend::Epoll, IoBackend::Uring] {
            let ((first, a), (second, b)) = (sink(), sink());
            let Some((mut eng, id)) = sender(io, a) else {
                continue;
            };
            assert!(eng.add_path(id, 5, b));
            let now = Instant::now();
            let (idx, now_us) = (eng.slot_of(id).unwrap(), eng.now_us(now));
            // The first path loses most of what it is given.
            let paths = eng.slots[idx].session.as_mut().unwrap().paths_mut();
            let lossy = paths.paths()[0].id;
            paths.update_loss(lossy, 900_000);
            for unit in 0..8 {
                eng.send_unit(now, id, unit, 0, 1, Priority::Ref, &[7; 600])
                    .expect("unit queued");
            }
            let mut staged = 0;
            while eng.stage_one(idx, now_us).unwrap().is_some() {
                staged += 1;
            }
            #[cfg(target_os = "linux")]
            if eng.ring_mode {
                eng.ring_flush(now_us).unwrap();
            }
            eng.flush_pending(now_us).unwrap();
            // Until nothing comes for a while. (A ring's work can interrupt a
            // wait of its thread.)
            let count = |s: &UdpSocket| {
                let mut n = 0;
                loop {
                    match s.recv(&mut [0; 2048]) {
                        Ok(_) => n += 1,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => break n,
                    }
                }
            };
            let arrived = (count(&first), count(&second));
            assert_eq!((staged, arrived), (8, (0, 8)), "{io:?}");
        }
    }

    /// What waits for room in the socket is dropped when the session's latency
    /// is over, whichever way it was staged. (The ring's staging has the same
    /// test in `ring_io`.)
    #[test]
    fn a_queued_datagram_expires_with_the_latency() {
        let (_sink, peer) = sink();
        for one_by_one in [false, true] {
            let (mut eng, id) = sender(IoBackend::Epoll, peer).unwrap();
            let now = Instant::now();
            eng.send_unit(now, id, 0, 0, 1, Priority::Ref, &[1; 600])
                .expect("unit queued");
            let (idx, now_us) = (eng.slot_of(id).unwrap(), eng.now_us(now));
            if one_by_one {
                assert!(eng.stage_one(idx, now_us).unwrap().is_some());
            } else {
                eng.stage(idx, now_us).unwrap();
            }
            assert_eq!(eng.outbox.deadline(), Some(now_us + 5_000), "{one_by_one}");
        }
    }
}
