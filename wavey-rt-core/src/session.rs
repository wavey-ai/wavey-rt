//! Sans-I/O `wavey-rt` session uniting:
//! - Frame-native media fragmentation & reassembly with priority (`Audio > Idr > Ref > NonRef`)
//! - Instant frame-tail loss detection via `frag_count` (eliminates SRT's 41.7 ms tail blind spot)
//! - Closed-loop Adaptive Sliding-Window Convolutional RLNC FEC + Coded ARQ
//! - Redundant sub-holdoff NAKs + asymmetric RTT readouts + 1-second min-delay crystal drift
//! - AES-256-GCM with preconfigured directional keys
//! - Native Connection-ID multipath bonding & zero-copy `recv_with` delivery
//! - Optional unordered delivery with a deadline for each missing packet
//! - An authenticated Close packet with a reason

use crate::crypto::{SessionCrypto, AEAD_TAG_LEN};
use crate::fec::{encode_repair, seq_lt, FecDecoder, SourceMeta, MAX_PAYLOAD_LEN, MAX_SYMBOL_LEN};
use crate::pacer::{Pacer, DEFAULT_QUANTUM_US};
use crate::path::{PathManager, PathPolicy};
use crate::rtt::{PlayoutClock, RttEstimator};
use crate::wire::{
    ClosePayload, CommonHeader, Feedback, PacketType, Priority, RepairHeader, SourceHeader,
    CLOSE_PAYLOAD_LEN, COMMON_HDR_LEN, DEFAULT_MTU_PAYLOAD, MAX_FEEDBACK_NAKS, MEDIA_HDR_LEN,
};
use std::collections::{BTreeMap, VecDeque};

/// Default ring buffer slots (power of 2; holds ~680 ms at 160 Mbit/s or ~1.35 s at 80 Mbit/s).
pub const DEFAULT_RING_SLOTS: usize = 16_384;
/// Cache-line-aligned per-slot slab stride (>= MAX_PAYLOAD_LEN = 1456).
const SLOT_STRIDE: usize = 1472;
/// Recycled 64-slot slab chunks (`64 * 1472 = 94,208` bytes ≈ 92 KiB/chunk).
/// Keeps physical memory bounded to the active in-flight window (~1–6 MiB, L3-resident)
/// even with `ring_slots = 32,768`, eliminating monolithic 48 MiB page-fault storms!
const CHUNK_SHIFT: usize = 6;
const CHUNK_SLOTS: usize = 1 << CHUNK_SHIFT;
const CHUNK_MASK: usize = CHUNK_SLOTS - 1;
const CHUNK_BYTES: usize = CHUNK_SLOTS * SLOT_STRIDE;

struct SlabRing {
    chunks: Vec<Vec<u8>>,
    live: Vec<u16>,
    pool: Vec<Vec<u8>>,
}

impl SlabRing {
    fn new(slots: usize) -> Self {
        let n_chunks = (slots >> CHUNK_SHIFT).max(1);
        Self {
            chunks: vec![Vec::new(); n_chunks],
            live: vec![0; n_chunks],
            pool: Vec::with_capacity(64),
        }
    }

    fn prealloc(&mut self, max_chunks: usize) {
        let want = max_chunks.min(self.chunks.len());
        while self.pool.len() < want {
            self.pool.push(vec![0u8; CHUNK_BYTES]);
        }
    }

    #[inline]
    fn prepare_slot_mut(&mut self, idx: usize, len: usize) -> &mut [u8] {
        let ci = idx >> CHUNK_SHIFT;
        if self.chunks[ci].is_empty() {
            self.chunks[ci] = self.pool.pop().unwrap_or_else(|| vec![0u8; CHUNK_BYTES]);
        }
        let off = (idx & CHUNK_MASK) * SLOT_STRIDE;
        &mut self.chunks[ci][off..off + len]
    }

    #[inline]
    fn mark_live(&mut self, idx: usize) {
        self.live[idx >> CHUNK_SHIFT] += 1;
    }

    #[inline]
    fn write(&mut self, idx: usize, data: &[u8], was_live: bool) {
        let ci = idx >> CHUNK_SHIFT;
        if self.chunks[ci].is_empty() {
            self.chunks[ci] = self.pool.pop().unwrap_or_else(|| vec![0u8; CHUNK_BYTES]);
        }
        let off = (idx & CHUNK_MASK) * SLOT_STRIDE;
        self.chunks[ci][off..off + data.len()].copy_from_slice(data);
        if !was_live {
            self.live[ci] += 1;
        }
    }

    #[inline]
    fn release(&mut self, idx: usize) {
        let ci = idx >> CHUNK_SHIFT;
        let rem = self.live[ci].saturating_sub(1);
        self.live[ci] = rem;
        if rem == 0 && !self.chunks[ci].is_empty() {
            let buf = std::mem::take(&mut self.chunks[ci]);
            if self.pool.len() < 128 {
                self.pool.push(buf);
            }
        }
    }

    #[inline]
    fn slice(&self, idx: usize, len: usize) -> &[u8] {
        let ci = idx >> CHUNK_SHIFT;
        let off = (idx & CHUNK_MASK) * SLOT_STRIDE;
        &self.chunks[ci][off..off + len]
    }

    fn clear_all(&mut self) {
        for (ci, live) in self.live.iter_mut().enumerate() {
            *live = 0;
            if !self.chunks[ci].is_empty() {
                let buf = std::mem::take(&mut self.chunks[ci]);
                if self.pool.len() < 128 {
                    self.pool.push(buf);
                }
            }
        }
    }
}
/// Maximum datagram size produced by [`Session::poll_transmit`].
pub const MAX_DATAGRAM_LEN: usize = MEDIA_HDR_LEN + MAX_SYMBOL_LEN + AEAD_TAG_LEN;
/// Full feedback cadence (µs).
const FEEDBACK_INTERVAL_US: u64 = 10_000;
/// Fast feedback every N packets received.
const FAST_FEEDBACK_PKTS: u32 = 64;
/// Frame tail grace period before declaring trailing fragments missing (µs).
const TAIL_GRACE_US: u64 = 4_000;
/// Minimum re-NAK interval (µs).
const MIN_RENAK_US: u64 = 4_000;
/// Maximum pending proactive/reactive repairs queued.
const MAX_PENDING_REPAIRS: usize = 512;
/// Unread ranges of lost packets that the session keeps.
const MAX_GIVEN_UP_RANGES: usize = 1_024;
/// Copies of a Close packet that a peer does not answer.
const CLOSE_COPIES: u8 = 5;
/// Limit for the latency in the times of a close. The peer can raise the
/// latency in the handshake, and a closed session must end.
const MAX_LINGER_US: u64 = 10_000_000;
/// Time for the application to read the last reports of lost packets.
const REPORT_WAIT_US: u64 = 1_000_000;

/// Receiver packet release policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeliveryMode {
    /// Fixed TSBPD playout clock (broadcast contribution mode, matching SRT/RIST):
    /// holds packets until `origin + latency_us` for sub-millisecond playout jitter.
    #[default]
    Tsbpd,
    /// Immediate zero-TSBPD release (Needletail inter-mesh & ultra-low-latency audio
    /// mode): delivers contiguous packets immediately on arrival (`OWD + <0.5 ms`),
    /// uses adaptive sliding-window RLNC to heal losses at 0 RTT, and holds behind
    /// an active hole only up to `latency_us` while FEC or coded ARQ heals it.
    Immediate,
    /// Self-tuning playout policy: delivers contiguous packets immediately on clean,
    /// low-jitter links (`loss < 0.1%` and `rttvar < 5 ms`) for minimum glass-to-glass
    /// latency, and automatically engages TSBPD playout smoothing + adaptive RLNC
    /// when real loss or jitter appears.
    Auto,
}

impl DeliveryMode {
    /// Compact wire tag for handshake agreement (`0 = Tsbpd`, `1 = Immediate`, `2 = Auto`).
    #[inline]
    pub const fn wire_tag(self) -> u8 {
        match self {
            Self::Tsbpd => 0,
            Self::Immediate => 1,
            Self::Auto => 2,
        }
    }
}

/// High-level optimization target for [`SessionConfig::with_optimize_for`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OptimizeFor {
    /// Minimize glass-to-glass latency (`DeliveryMode::Immediate` + adaptive RLNC).
    Latency,
    /// Maximize playout smoothness (`DeliveryMode::Tsbpd` + adaptive RLNC).
    Stability,
    /// Self-tune between immediate release on clean links and TSBPD + RLNC under loss.
    #[default]
    Auto,
}

/// FEC control mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FecMode {
    /// Closed-loop adaptive: 0% overhead on clean links and ≥2.2× RTT links;
    /// automatically injects sliding-window RLNC symbols at tight latency
    /// (`< 2.2× RTT`) proportional to measured loss & burst length, plus
    /// coded ARQ for multi-packet bursts.
    Adaptive,
    /// Always emit proactive sliding-window FEC at the given ratio (ppm,
    /// e.g. `100_000` = 10%), useful for unidirectional or zero-feedback links.
    FixedPpm(u32),
    /// Pure ARQ (no proactive or coded repairs).
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    TooLarge,
    InvalidFragment,
    Full,
    UnknownConnection,
    /// One endpoint closed the session.
    Closed,
}

/// Why an endpoint closed a session. The wire carries the 16-bit code.
///
/// Codes from [`APPLICATION`](Self::APPLICATION) up belong to the application.
/// The transport reserves the codes below it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CloseReason(pub u16);

impl CloseReason {
    /// The application has no more data.
    pub const NORMAL: Self = Self(0);
    /// The host or the process stops.
    pub const GOING_AWAY: Self = Self(1);
    /// The peer has no permission for this session.
    pub const UNAUTHORIZED: Self = Self(2);
    /// The endpoint heard nothing from the peer for too long.
    pub const TIMEOUT: Self = Self(3);
    /// First application code.
    pub const APPLICATION: Self = Self(0x100);
}

/// The endpoint that closed a session first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseOrigin {
    Local,
    Peer,
}

/// Closed state of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloseInfo {
    pub origin: CloseOrigin,
    pub reason: CloseReason,
    /// Local clock (µs) at the call to `close` or at the receipt of the packet.
    pub at_us: u64,
}

/// Inclusive range of source sequence numbers. It can cross the 32-bit wrap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeqRange {
    pub first: u32,
    pub last: u32,
}

impl SeqRange {
    /// Number of packets in the range.
    #[inline]
    pub const fn count(&self) -> u32 {
        self.last.wrapping_sub(self.first).wrapping_add(1)
    }
}

/// Configuration for a [`Session`].
#[derive(Clone, Debug)]
pub struct SessionConfig {
    /// Local connection ID (used to demux incoming packets).
    pub local_conn_id: u32,
    /// Peer connection ID (written into outgoing packet headers).
    pub peer_conn_id: u32,
    /// Target playout latency (µs).
    pub latency_us: u64,
    /// Maximum media fragment payload size (bytes, default 1316).
    pub max_payload: usize,
    /// Pacing bandwidth ceiling in bytes/sec (default 125 MB/s = 1 Gbit/s; 0 = unpaced).
    pub max_bw_bps: u64,
    /// Pacing batching quantum (µs, default 350).
    pub pacer_quantum_us: u64,
    /// Ring buffer slot capacity (rounded up to power of 2).
    pub ring_slots: usize,
    /// Receiver delivery policy (`Tsbpd` for broadcast ingest; `Immediate` for
    /// zero-wait inter-mesh backbone and sub-frame studio audio).
    pub delivery_mode: DeliveryMode,
    /// FEC control policy.
    pub fec_mode: FecMode,
    /// Maximum sliding-window width for proactive FEC symbols.
    pub fec_window: u16,
    /// Protect `Audio` and `Idr` frames with light proactive FEC even at normal
    /// latency when loss >= 2%.
    pub protect_critical_frames: bool,
    /// Multipath scheduling policy.
    pub path_policy: PathPolicy,
    /// Delivers each received packet at once, in arrival order. The default is
    /// `false`: the receiver delivers in sequence order.
    ///
    /// The option applies to packets that this endpoint receives. The peer
    /// needs no setting for it, and the handshake does not carry it.
    /// `delivery_mode` still selects the sender's FEC policy and must match
    /// the peer. See [`Session::pop_given_up`] for the packets that never came.
    pub unordered_delivery: bool,
    /// Optional established AES-256-GCM session crypto (`None` = cleartext).
    pub crypto: Option<SessionCrypto>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            local_conn_id: 1,
            peer_conn_id: 1,
            latency_us: 120_000,
            max_payload: DEFAULT_MTU_PAYLOAD,
            max_bw_bps: 125_000_000, // 1 Gbit/s
            pacer_quantum_us: DEFAULT_QUANTUM_US,
            ring_slots: DEFAULT_RING_SLOTS,
            delivery_mode: DeliveryMode::Tsbpd,
            fec_mode: FecMode::Adaptive,
            fec_window: 32,
            protect_critical_frames: true,
            path_policy: PathPolicy::BestPath,
            unordered_delivery: false,
            crypto: None,
        }
    }
}

impl SessionConfig {
    /// Sets [`unordered_delivery`](Self::unordered_delivery).
    pub fn with_unordered_delivery(mut self, on: bool) -> Self {
        self.unordered_delivery = on;
        self
    }

    /// Applies a high-level [`OptimizeFor`] profile (`Latency`, `Stability`, or `Auto`).
    pub fn with_optimize_for(mut self, target: OptimizeFor) -> Self {
        match target {
            OptimizeFor::Latency => {
                self.delivery_mode = DeliveryMode::Immediate;
                self.fec_mode = FecMode::Adaptive;
                self.pacer_quantum_us = self.pacer_quantum_us.min(100);
            }
            OptimizeFor::Stability => {
                self.delivery_mode = DeliveryMode::Tsbpd;
                self.fec_mode = FecMode::Adaptive;
            }
            OptimizeFor::Auto => {
                self.delivery_mode = DeliveryMode::Auto;
                self.fec_mode = FecMode::Adaptive;
            }
        }
        self
    }

    /// Preset for broadcast 4K video contribution (fixed TSBPD playout clock).
    pub fn broadcast_video(latency_us: u64) -> Self {
        Self {
            latency_us,
            delivery_mode: DeliveryMode::Tsbpd,
            fec_mode: FecMode::Adaptive,
            fec_window: 32,
            ..Self::default()
        }
    }

    /// Preset for inter-mesh 4K video backbone (zero-TSBPD immediate release,
    /// 0% clean overhead, 4 Gbit/s backbone micro-pacing, adaptive W=64
    /// sliding-window RLNC + coded ARQ).
    pub fn mesh_video(max_recovery_us: u64) -> Self {
        Self {
            latency_us: max_recovery_us,
            max_bw_bps: 500_000_000, // 4 Gbit/s inter-mesh backbone micro-pacer
            pacer_quantum_us: 100,
            delivery_mode: DeliveryMode::Immediate,
            fec_mode: FecMode::Adaptive,
            fec_window: 64,
            ..Self::default()
        }
    }

    /// Preset for ultra-low-latency audio (1 ms Opus Custom, 2.5 ms Opus, 24-bit PCM):
    /// immediate zero-quantum transmit, zero-TSBPD release, sliding-window RLNC
    /// (`W = 32`) healing single & burst-4 packet drops in flight without ARQ RTT wait.
    pub fn mesh_audio(max_recovery_us: u64) -> Self {
        Self {
            latency_us: max_recovery_us,
            pacer_quantum_us: 0,
            delivery_mode: DeliveryMode::Immediate,
            fec_mode: FecMode::Adaptive,
            fec_window: 32,
            ring_slots: 4_096,
            ..Self::default()
        }
    }
}

/// Metadata delivered alongside a received packet or reassembled frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeliveredPacket {
    /// Local connection that delivered the fragment.
    pub conn_id: u32,
    pub seq: u32,
    pub frame_id: u32,
    pub frag_idx: u16,
    pub frag_count: u16,
    pub priority: Priority,
    pub len: usize,
    pub sender_ts_us: u32,
    pub delivery_us: i64,
    pub recovered_by_fec: bool,
    pub retransmitted: bool,
}

/// Session statistics snapshot.
#[derive(Clone, Copy, Debug, Default)]
pub struct SessionStats {
    /// Session datagrams the socket accepted, including feedback and path
    /// duplicates. Excludes handshake messages. Engine only.
    pub wire_sent: u64,
    /// Datagrams lost to socket errors or retry expiry. Engine only.
    pub wire_dropped: u64,
    /// Frame or unit requests this session refused. Engine only.
    pub enqueue_rejected: u64,
    /// Arrivals beyond the receive window before a safe restart.
    pub out_of_window: u64,
    pub pkts_sent: u64,
    pub bytes_sent: u64,
    pub pkts_rexmit: u64,
    pub repairs_proactive_sent: u64,
    pub repairs_coded_arq_sent: u64,
    pub pkts_recv: u64,
    pub bytes_recv: u64,
    pub pkts_dup: u64,
    pub pkts_belated: u64,
    pub pkts_dropped: u64,
    pub pkts_fec_recovered: u64,
    pub tail_naks_triggered: u64,
    pub feedback_sent: u64,
    pub feedback_recv: u64,
    pub srtt_us: u32,
    pub rttvar_us: u32,
    pub loss_ppm: u32,
    pub burst_fp8: u16,
    /// False until the session has its first RTT sample. `srtt_us` and
    /// `rttvar_us` hold default values until then.
    pub rtt_measured: bool,
    /// Newest RTT sample.
    pub rtt_last_us: u32,
    /// Smallest RTT sample.
    pub rtt_min_us: u32,
    /// Packets whose original did not arrive in time: the sum of
    /// `pkts_fec_recovered`, `pkts_rexmit_recovered` and `pkts_dropped`.
    pub pkts_lost: u64,
    /// Received packets whose accepted copy was a retransmission.
    pub pkts_rexmit_recovered: u64,
    /// Local clock (µs) at the newest packet that proves that the peer is
    /// alive. See [`Session::last_authenticated_rx_us`].
    pub last_authenticated_rx_us: Option<u64>,
}

/// A flat power-of-2 ring slot for the sender (payload lives in `snd_slab`).
#[derive(Clone, Copy)]
struct SndSlot {
    occupied: bool,
    seq: u32,
    data_len: u16,
    meta: SourceMeta,
    origin_us: u64,
    last_tx_us: u64,
    rexmits: u16,
    rexmit_queued: bool,
}

impl SndSlot {
    fn empty() -> Self {
        Self {
            occupied: false,
            seq: 0,
            data_len: 0,
            meta: SourceMeta::default(),
            origin_us: 0,
            last_tx_us: 0,
            rexmits: 0,
            rexmit_queued: false,
        }
    }
}

/// A flat power-of-2 ring slot for the receiver (payload lives in `rcv_slab`).
#[derive(Clone, Copy)]
struct RcvSlot {
    occupied: bool,
    has_payload: bool,
    /// Unordered delivery: the receiver gave this packet up.
    dropped: bool,
    /// Unordered delivery: the packet is delivered or given up.
    done: bool,
    seq: u32,
    data_len: u16,
    meta: SourceMeta,
    fec_recovered: bool,
    fec_credit_pending: bool,
    fec_loss_confirmed: bool,
    retransmitted: bool,
    hole_detected_us: u64,
}

impl RcvSlot {
    fn empty() -> Self {
        Self {
            occupied: false,
            has_payload: false,
            dropped: false,
            done: false,
            seq: 0,
            data_len: 0,
            meta: SourceMeta::default(),
            fec_recovered: false,
            fec_credit_pending: false,
            fec_loss_confirmed: false,
            retransmitted: false,
            hole_detected_us: 0,
        }
    }
}

/// Pending coded repair job on the sender.
#[derive(Clone, Copy, Debug)]
struct PendingRepair {
    due_us: u64,
    win_base: u32,
    win_len: u16,
    seed: u16,
    reactive: bool,
    priority: Priority,
}

/// Pending hole record on the receiver.
#[derive(Clone, Copy, Debug)]
struct Hole {
    // Inclusive unwrapped end. A range shares one retry and delivery schedule.
    end: u64,
    detected_us: u64,
    last_nak_us: u64,
    /// Deadline of the first packet in the range.
    deadline_us: i64,
    /// Added for each later packet. Zero in ordered delivery.
    deadline_step_us: i64,
    naks_sent: u16,
    is_outage: bool,
}

impl Hole {
    #[inline]
    fn deadline_at(&self, start: u64, key: u64) -> i64 {
        self.deadline_us + (key - start) as i64 * self.deadline_step_us
    }

    /// First key with a deadline at `t` or later, or `end + 1`.
    #[inline]
    fn first_due_from(&self, start: u64, t: i64) -> u64 {
        let short = t - self.deadline_us;
        if short <= 0 {
            start
        } else if self.deadline_step_us == 0 {
            self.end + 1
        } else {
            let n = (short as u64).div_ceil(self.deadline_step_us as u64);
            start.saturating_add(n).min(self.end + 1)
        }
    }
}

/// The received packet with the highest sequence number.
#[derive(Clone, Copy, Debug)]
struct NewestSource {
    seq: u32,
    timestamp_us: u32,
    /// Fragments of its frame that follow it.
    rest: u32,
    single: bool,
}

/// Packets that measure the send interval, at least.
const INTERVAL_PKTS: u32 = 8;

/// Average interval of single-packet frames in a dense stream.
///
/// Several streams can send almost at the same time, so many intervals can be
/// much shorter than the others. One measurement thus covers at least eight
/// packets, the time of the shortest pause, and four times the longest interval.
#[derive(Clone, Copy, Debug, Default)]
struct SendInterval {
    /// The last average and its longest interval (µs).
    known: Option<(i64, i64)>,
    count: u32,
    sum_us: u64,
    longest_us: u32,
}

impl SendInterval {
    /// Adds the interval between two packets in sequence. A pause is longer
    /// than `pause_us` and starts a new measurement. Two pauses in sequence
    /// show that the stream is not dense.
    fn add(&mut self, gap_us: u32, pause_us: u64) {
        let is_pause = u64::from(gap_us) > pause_us;
        if !is_pause {
            self.count += 1;
            self.sum_us += u64::from(gap_us);
            self.longest_us = self.longest_us.max(gap_us);
            let time = pause_us.max(4 * u64::from(self.longest_us));
            if self.count < INTERVAL_PKTS || self.sum_us < time {
                return;
            }
        }
        let known = if is_pause && self.count == 0 {
            None
        } else if is_pause {
            self.known
        } else {
            self.average()
        };
        *self = Self {
            known,
            ..Self::default()
        };
    }

    fn average(&self) -> Option<(i64, i64)> {
        let average = self.sum_us.checked_div(u64::from(self.count))?;
        (self.longest_us > 0).then_some((average.max(1) as i64, i64::from(self.longest_us)))
    }

    /// The average and the longest interval, or `None` without a dense stream.
    fn get(&self) -> Option<(i64, i64)> {
        self.known.or_else(|| self.average())
    }
}

/// Close packets that this endpoint still has to send.
#[derive(Clone, Copy, Debug)]
struct PendingClose {
    copies: u8,
    due_us: u64,
    /// Queued media can delay the first copy up to this time.
    flush_by_us: u64,
}

/// Complete sans-I/O `wavey-rt` session.
pub struct Session {
    cfg: SessionConfig,
    rtt: RttEstimator,
    playout: PlayoutClock,
    pacer: Pacer,
    paths: PathManager,
    // At most one encoded backup waits behind its primary.
    duplicate: (u8, Vec<u8>),
    stats: SessionStats,

    // ----- Sender state -----
    snd_ring: Vec<SndSlot>,
    snd_slab: SlabRing,
    snd_mask: usize,
    snd_first: u32,
    snd_next_new: u32,
    snd_next_seq: u32,
    /// Direct ARQ retransmit queue `(due_us, seq, priority)`.
    snd_rexmit: VecDeque<(u64, u32, Priority)>,
    /// Last-chance copy queue `(due_us, seq, priority)`.
    snd_copies: VecDeque<(u64, u32, Priority)>,
    /// Reactive coded ARQ repair queue.
    snd_reactive_repairs: VecDeque<PendingRepair>,
    /// Proactive sliding-window FEC repair queue (always FIFO in `due_us` order).
    snd_proactive_repairs: VecDeque<PendingRepair>,
    /// Fixed-point accumulator for proactive FEC rate (0..1_000_000).
    fec_credit: u32,
    /// Monotonic repair seed counter.
    repair_seed: u16,
    /// Monotonic repair packet sequence counter (for GCM nonce uniqueness).
    repair_pkt_seq: u32,
    /// Peer-reported loss rate (ppm) & mean burst length (8.8 fixed-point).
    peer_loss_ppm: u32,
    peer_burst_fp8: u16,
    /// Sender tail-loss probe (covers full-frame outages where the receiver
    /// never saw fragment 0 of a frame).
    snd_tail_open: bool,
    snd_tail_last_us: u64,
    snd_tail_probes: u8,

    // ----- Receiver state -----
    rcv_ring: Vec<RcvSlot>,
    rcv_slab: SlabRing,
    rcv_mask: usize,
    rcv_init: bool,
    last_insert_us: u64,
    buffered: usize,
    rcv_start: u32,
    rcv_reclaim_seq: u32,
    rcv_contig: u32,
    rcv_highest: u32,
    /// Active missing sequence holes keyed by unwrapped monotonic seq.
    holes: BTreeMap<u64, Hole>,
    holes_max_key: u64,
    holes_min_due_us: u64,
    holes_due_dirty: bool,
    holes_due_iv: u64,
    holes_due_min_rtt: i64,
    holes_due_rw: u64,
    /// Sub-holdoff redundant NAK copy queue `(due_us, seq)`.
    nak_copies: VecDeque<(u64, u32)>,
    /// Instant frame-tail detection state.
    expected_tail_seq: u32,
    tail_armed: bool,
    tail_deadline_us: u64,
    /// Sliding-window RLNC decoder.
    fec_dec: FecDecoder,
    /// Last timestamp (µs) a proactive `CodedRepair` was received (used to
    /// hold immediate NAKs briefly so in-band FEC heals holes before ARQ fires).
    last_proactive_repair_us: u64,
    /// Smoothed inter-arrival spacing (µs) between proactive `CodedRepair`
    /// symbols (adapts `fec_wait` to actual bitrate / FEC cadence).
    proactive_repair_gap_us: u64,
    /// Reusable scratch list for NAK processing inside `on_feedback`.
    eligible_scratch: Vec<(u32, Priority, bool, i64)>,
    /// Unwrap reference for `holes` BTreeMap.
    rcv_unwrap_base_seq: u32,
    rcv_unwrap_base_u64: u64,
    /// Feedback scheduling & loss/burst telemetry.
    next_fb_us: u64,
    fb_pkts_since: u32,
    fb_pending_immediate: bool,
    last_echo_ts_us: u32,
    last_echo_rx_us: u64,
    last_rx_path: u8,
    fb_seq: u32,
    /// Loss window counters (EWMA every 128 packets).
    win_expected: u32,
    win_net_lost: i32,
    win_start_us: u64,
    win_false_lost: u32,
    clean_windows: u16,
    rcv_loss_ppm: u32,
    rcv_burst_fp8: u16,
    /// Deferred FEC-loss confirmation queue `(confirm_at_us, seq)` used on
    /// reordering paths so FEC beating a reordered original never inflates loss.
    pending_fec_losses: VecDeque<(u64, u32)>,
    /// Decaying observed reorder delay (µs) for non-retransmitted out-of-order
    /// arrivals (avoids spurious NAKs on jittery paths while staying 0 on clean
    /// ordered paths).
    observed_reorder_us: u64,
    /// Peak reorder delay (µs) observed during the current 1-second window so
    /// active jitter never decays prematurely while clean spells still decay to 0.
    recent_reorder_max_us: u64,
    last_reorder_decay_us: u64,
    /// Preallocated queue for control datagrams ready to leave immediately.
    ctrl_queue: VecDeque<(u8, Vec<u8>)>,
    /// Spare control buffers to avoid allocations on feedback packets.
    ctrl_spare: Vec<Vec<u8>>,
    /// Sender-to-receiver RTT synchronization via 16-byte `PathProbe` packets.
    last_rtt_sync_us: u64,
    rtt_sync_pending: bool,
    /// Reusable scratch buffer for Feedback NAK range assembly (zero per-feedback alloc).
    naks_scratch: Vec<(u32, u32)>,
    /// Reusable flat buffers for collecting FEC recoveries inside `on_datagram`
    /// without per-packet heap allocations.
    fec_recovered_meta: Vec<(u32, SourceMeta, usize, usize)>,
    fec_recovered_slab: Vec<u8>,

    // ----- Unordered delivery -----
    /// Accepted packets that the application has not read.
    arrivals: VecDeque<u32>,
    given_up: VecDeque<SeqRange>,
    newest_source: Option<NewestSource>,
    send_interval: SendInterval,
    /// Earliest deadline in `holes`. The real value can be later.
    holes_expiry_us: i64,
    expired_scratch: Vec<(u64, u64)>,

    // ----- Liveness and close -----
    newest_rx: bool,
    /// Newest sequence number of each control counter, to find replays.
    newest_repair: Option<u32>,
    newest_feedback: Option<u32>,
    newest_close: Option<u32>,
    closed: Option<CloseInfo>,
    pending_close: Option<PendingClose>,
    close_seq: u32,
    close_answered: bool,
    /// Latest time at which this endpoint still has a duty to the peer.
    linger_until_us: u64,
    /// Sequence number after the last packet of a peer that closed.
    peer_end_seq: u32,
    /// The peer closed, and packets from this one on have no place in the
    /// window. The session refuses them.
    lost_tail: Option<u32>,
    lost_tail_open: bool,
}

/// Records a control sequence number. Returns false for a replay.
#[inline]
fn is_new(newest: &mut Option<u32>, seq: u32) -> bool {
    let new = newest.is_none_or(|n| seq_lt(n, seq));
    if new {
        *newest = Some(seq);
    }
    new
}

impl Session {
    pub fn new(mut cfg: SessionConfig) -> Self {
        cfg.max_payload = cfg.max_payload.clamp(1, MAX_PAYLOAD_LEN);
        cfg.fec_window = cfg.fec_window.clamp(1, crate::fec::MAX_WINDOW as u16);
        let slots = cfg.ring_slots.max(64).next_power_of_two();
        let mut snd_ring = Vec::with_capacity(slots);
        let mut rcv_ring = Vec::with_capacity(slots);
        for _ in 0..slots {
            snd_ring.push(SndSlot::empty());
            rcv_ring.push(RcvSlot::empty());
        }
        let playout = PlayoutClock::new(cfg.latency_us);
        let pacer = Pacer::new(cfg.max_bw_bps, cfg.pacer_quantum_us);
        let paths = PathManager::new(cfg.path_policy);
        Self {
            cfg,
            rtt: RttEstimator::new(),
            playout,
            pacer,
            paths,
            duplicate: (0, Vec::new()),
            stats: SessionStats::default(),
            snd_ring,
            snd_slab: SlabRing::new(slots),
            snd_mask: slots - 1,
            snd_first: 0,
            snd_next_new: 0,
            snd_next_seq: 0,
            snd_rexmit: VecDeque::with_capacity(128),
            snd_copies: VecDeque::with_capacity(128),
            snd_reactive_repairs: VecDeque::with_capacity(32),
            snd_proactive_repairs: VecDeque::with_capacity(64),
            fec_credit: 0,
            repair_seed: 1,
            repair_pkt_seq: 1,
            peer_loss_ppm: 0,
            peer_burst_fp8: 256,
            snd_tail_open: false,
            snd_tail_last_us: 0,
            snd_tail_probes: 0,
            rcv_ring,
            rcv_slab: SlabRing::new(slots),
            rcv_mask: slots - 1,
            rcv_init: false,
            last_insert_us: 0,
            buffered: 0,
            rcv_start: 0,
            rcv_reclaim_seq: 0,
            rcv_contig: 0,
            rcv_highest: 0,
            holes: BTreeMap::new(),
            holes_max_key: 0,
            holes_min_due_us: u64::MAX,
            holes_due_dirty: false,
            holes_due_iv: 0,
            holes_due_min_rtt: 0,
            holes_due_rw: 0,
            nak_copies: VecDeque::with_capacity(128),
            expected_tail_seq: 0,
            tail_armed: false,
            tail_deadline_us: u64::MAX,
            fec_dec: FecDecoder::new(),
            last_proactive_repair_us: 0,
            proactive_repair_gap_us: 2_000,
            eligible_scratch: Vec::with_capacity(64),
            rcv_unwrap_base_seq: 0,
            rcv_unwrap_base_u64: 1u64 << 32,
            next_fb_us: FEEDBACK_INTERVAL_US,
            fb_pkts_since: 0,
            fb_pending_immediate: false,
            last_echo_ts_us: 0,
            last_echo_rx_us: 0,
            last_rx_path: 0,
            fb_seq: 1,
            win_expected: 0,
            win_net_lost: 0,
            win_start_us: 0,
            win_false_lost: 0,
            clean_windows: 0,
            rcv_loss_ppm: 0,
            rcv_burst_fp8: 256,
            pending_fec_losses: VecDeque::with_capacity(64),
            observed_reorder_us: 0,
            recent_reorder_max_us: 0,
            last_reorder_decay_us: 0,
            ctrl_queue: VecDeque::with_capacity(16),
            ctrl_spare: Vec::with_capacity(16),
            last_rtt_sync_us: 0,
            rtt_sync_pending: false,
            naks_scratch: Vec::with_capacity(MAX_FEEDBACK_NAKS),
            fec_recovered_meta: Vec::with_capacity(16),
            fec_recovered_slab: Vec::with_capacity(4 * MAX_PAYLOAD_LEN),
            arrivals: VecDeque::new(),
            given_up: VecDeque::new(),
            newest_source: None,
            send_interval: SendInterval::default(),
            holes_expiry_us: i64::MAX,
            expired_scratch: Vec::new(),
            newest_rx: false,
            newest_repair: None,
            newest_feedback: None,
            newest_close: None,
            closed: None,
            pending_close: None,
            close_seq: 1,
            close_answered: false,
            linger_until_us: 0,
            peer_end_seq: 0,
            lost_tail: None,
            lost_tail_open: false,
        }
    }

    /// Pre-warms lightweight control and FEC buffers without blocking the I/O
    /// thread on huge per-slot `snd_ring`/`rcv_ring` allocations (ring slot
    /// payload buffers allocate lazily on first use, cutting accept latency
    /// from ~300 ms to <1 ms and halving unidirectional connection memory).
    pub fn warm_up(&mut self) {
        self.fec_dec.warm_up();
        while self.ctrl_spare.len() < 16 {
            self.ctrl_spare.push(Vec::with_capacity(512));
        }
    }

    pub fn prealloc_tx(&mut self) {
        self.snd_slab.prealloc(4);
    }

    pub fn prealloc_rx(&mut self) {
        self.rcv_slab.prealloc(4);
    }

    /// Seeds RTT from the 1-RTT handshake so timers and adaptive FEC start accurate.
    pub fn seed_rtt_us(&mut self, rtt_us: u64) {
        self.rtt.seed(rtt_us);
        self.rtt_sync_pending = true;
    }

    #[inline]
    pub fn latency_us(&self) -> u64 {
        self.cfg.latency_us
    }

    #[inline]
    pub fn fec_mode(&self) -> FecMode {
        self.cfg.fec_mode
    }

    #[inline]
    pub fn set_peer_conn_id(&mut self, peer_conn_id: u32) {
        self.cfg.peer_conn_id = peer_conn_id;
    }

    #[inline]
    pub fn set_crypto(&mut self, crypto: SessionCrypto) {
        self.cfg.crypto = Some(crypto);
    }

    #[inline]
    pub fn is_encrypted(&self) -> bool {
        self.cfg.crypto.is_some()
    }

    /// True while at least one received packet still needs a consumer.
    pub fn has_buffered_media(&self) -> bool {
        self.buffered != 0
    }

    pub fn config(&self) -> &SessionConfig {
        &self.cfg
    }

    pub fn set_latency_us(&mut self, us: u64) {
        self.cfg.latency_us = us;
        self.playout.set_latency_us(us);
    }

    pub fn paths_mut(&mut self) -> &mut PathManager {
        &mut self.paths
    }

    pub fn stats(&self) -> SessionStats {
        let mut s = self.stats;
        s.srtt_us = self.rtt.srtt_us();
        s.rttvar_us = self.rtt.rttvar_us();
        s.loss_ppm = self.rcv_loss_ppm.max(self.peer_loss_ppm);
        s.burst_fp8 = self.rcv_burst_fp8.max(self.peer_burst_fp8);
        s.pkts_lost = s.pkts_fec_recovered + s.pkts_rexmit_recovered + s.pkts_dropped;
        s.rtt_measured = self.rtt.is_measured();
        s.rtt_last_us = self.rtt.last_sample_us();
        s.rtt_min_us = self.rtt.min_rtt_us();
        s
    }

    /// Local clock (µs) at the newest packet that proves that the peer is
    /// alive, or `None` before the first one.
    ///
    /// Media, repairs, feedback and Close packets count after their tag passes.
    /// A replayed packet does not count, and neither does a `PathProbe`, which
    /// has no tag. In a cleartext session the value follows each new packet
    /// that passes the format checks.
    #[inline]
    pub fn last_authenticated_rx_us(&self) -> Option<u64> {
        self.stats.last_authenticated_rx_us
    }

    /// True if the last datagram passed the authentication and has the newest
    /// sequence number of its type.
    ///
    /// Only such a datagram can show a new address of the peer. An attacker can
    /// send an old datagram again from another address.
    #[inline]
    pub fn is_newest_rx(&self) -> bool {
        self.newest_rx
    }

    /// Takes the next range of packets that the receiver gave up. The ranges
    /// come from [`SessionConfig::unordered_delivery`] and are in the order of
    /// their deadlines. Neighboring ranges that wait here become one range.
    ///
    /// The session delivers each source packet once, or it reports it here. A
    /// later packet or a Close shows that a packet is missing. The end of a
    /// stream without a Close can thus be lost with no report.
    ///
    /// The deadline is `latency_us` after the send time. The session estimates
    /// the send time of a missing packet from the received packets around it.
    /// Where a pause makes the send time uncertain, it uses the later time.
    ///
    /// The session finds the end of a deadline in `on_timer` or in
    /// `recv_packet_with`. A packet that arrives before that call is received,
    /// also when its deadline has passed.
    ///
    /// `SessionStats::pkts_dropped` counts the packets. The session keeps the
    /// newest 1,024 ranges.
    pub fn pop_given_up(&mut self) -> Option<SeqRange> {
        self.given_up.pop_front()
    }

    // =========================================================================
    // CLOSE
    // =========================================================================

    /// Closes the session and tells the peer why. Returns false if one of the
    /// endpoints closed it before.
    ///
    /// The session refuses new media from this point. It first sends the media
    /// that is queued, for `latency_us` at most, and then the Close packet. It
    /// sends the packet again until the peer answers, five times at most. In a
    /// close, a latency of more than 10 s counts as 10 s.
    ///
    /// Continue to service the session until
    /// [`is_close_complete`](Self::is_close_complete) returns true. The peer
    /// can still request repairs in that time.
    pub fn close(&mut self, now_us: u64, reason: CloseReason) -> bool {
        if self.closed.is_some() {
            return false;
        }
        self.closed = Some(CloseInfo {
            origin: CloseOrigin::Local,
            reason,
            at_us: now_us,
        });
        self.pending_close = Some(PendingClose {
            copies: CLOSE_COPIES,
            due_us: now_us,
            flush_by_us: now_us.saturating_add(self.linger_us()),
        });
        true
    }

    /// Closes the session as [`close`](Self::close) does, and discards the
    /// media that is queued. The peer can request no repairs.
    pub fn abort(&mut self, now_us: u64, reason: CloseReason) -> bool {
        self.drop_unsent();
        self.release_sent();
        self.close(now_us, reason)
    }

    /// Sends the Close packet again, five times at most. Call it when the peer
    /// gets the keys of this session after the close, because it could not
    /// read the earlier copies.
    pub fn repeat_close(&mut self, now_us: u64) {
        let is_local = matches!(self.closed, Some(c) if c.origin == CloseOrigin::Local);
        if is_local && !self.close_answered && self.pending_close.is_none() {
            self.pending_close = Some(PendingClose {
                copies: CLOSE_COPIES,
                due_us: now_us,
                flush_by_us: now_us,
            });
        }
    }

    /// The reason and the origin of the close, or `None` for an open session.
    ///
    /// Packets that arrived before the close stay readable.
    #[inline]
    pub fn closed(&self) -> Option<CloseInfo> {
        self.closed
    }

    /// True when a closed session has no more work and can be removed.
    ///
    /// After a local close, the peer has answered and has all media, or the
    /// time for both has passed. After a close by the peer, the application
    /// has read all packets, and each missing packet has a report. The session
    /// waits 1 s at most for the application to read the reports.
    pub fn is_close_complete(&self, now_us: u64) -> bool {
        let Some(info) = self.closed else {
            return false;
        };
        match info.origin {
            CloseOrigin::Local => {
                self.pending_close.is_none()
                    && (now_us >= self.linger_until_us
                        || self.close_answered && self.snd_first == self.snd_next_seq)
            }
            CloseOrigin::Peer => {
                self.ctrl_queue.is_empty()
                    && self.buffered == 0
                    && self.holes.is_empty()
                    && !self.lost_tail_open
                    && (self.given_up.is_empty() || now_us >= self.report_until_us())
            }
        }
    }

    #[inline]
    fn linger_us(&self) -> u64 {
        self.cfg.latency_us.min(MAX_LINGER_US)
    }

    #[inline]
    fn report_until_us(&self) -> u64 {
        self.linger_until_us.saturating_add(REPORT_WAIT_US)
    }

    /// Queues the next Close copy when it is due.
    fn pump_close(&mut self, now_us: u64) {
        let Some(mut p) = self.pending_close else {
            return;
        };
        let unsent = self.snd_next_new != self.snd_next_seq;
        if now_us < p.due_us || unsent && now_us < p.flush_by_us {
            return;
        }
        self.drop_unsent();
        let srtt = self.rtt.srtt_us() as u64;
        let wait = (srtt + 4 * self.rtt.rttvar_us() as u64).clamp(20_000, 250_000);
        if p.copies == CLOSE_COPIES {
            self.linger_until_us = now_us.saturating_add(self.linger_us());
        }
        self.linger_until_us = self.linger_until_us.max(now_us + wait);
        p.copies -= 1;
        p.due_us = now_us + wait;
        self.pending_close = (p.copies > 0).then_some(p);
        let reason = self.closed.map_or(CloseReason::NORMAL, |c| c.reason);
        self.queue_close(now_us, reason, false);
    }

    fn queue_close(&mut self, now_us: u64, reason: CloseReason, reply: bool) {
        let tag_len = if self.cfg.crypto.is_some() {
            AEAD_TAG_LEN
        } else {
            0
        };
        let mut buf = self.ctrl_spare.pop().unwrap_or_default();
        buf.clear();
        buf.resize(COMMON_HDR_LEN + CLOSE_PAYLOAD_LEN + tag_len, 0);
        let (path_id, _) = self.paths.select_paths(Priority::Audio, now_us);
        let hdr = CommonHeader {
            pkt_type: PacketType::Close,
            flags: u8::from(reply),
            path_id,
            payload_len: CLOSE_PAYLOAD_LEN as u16,
            conn_id: self.cfg.peer_conn_id,
            seq: self.close_seq,
            timestamp_us: now_us as u32,
        };
        self.close_seq = self.close_seq.wrapping_add(1);
        hdr.encode(&mut buf);
        ClosePayload {
            reason: reason.0,
            end_seq: self.snd_next_new,
        }
        .encode(&mut buf[COMMON_HDR_LEN..]);
        if let Some(crypto) = &self.cfg.crypto {
            let (aad, body) = buf.split_at_mut(COMMON_HDR_LEN);
            let (body, tag) = body.split_at_mut(CLOSE_PAYLOAD_LEN);
            tag.copy_from_slice(&crypto.encrypt_in_place(
                hdr.conn_id,
                hdr.seq,
                PacketType::Close as u8,
                aad,
                body,
            ));
        }
        self.ctrl_queue.push_back((path_id, buf));
    }

    fn on_close(&mut self, now_us: u64, common: CommonHeader, dgram: &mut [u8]) -> bool {
        let plen = common.payload_len as usize;
        let tag_len = if self.cfg.crypto.is_some() {
            AEAD_TAG_LEN
        } else {
            0
        };
        if COMMON_HDR_LEN + plen + tag_len > dgram.len() {
            return false;
        }
        let (aad, body) = dgram.split_at_mut(COMMON_HDR_LEN);
        let (body, rest) = body.split_at_mut(plen);
        if let Some(crypto) = &self.cfg.crypto {
            let mut tag = [0u8; AEAD_TAG_LEN];
            tag.copy_from_slice(&rest[..AEAD_TAG_LEN]);
            if !crypto.decrypt_in_place(
                self.cfg.local_conn_id,
                common.seq,
                PacketType::Close as u8,
                aad,
                body,
                &tag,
            ) {
                return false;
            }
        }
        let Some(close) = ClosePayload::decode(body) else {
            return false;
        };
        if !is_new(&mut self.newest_close, common.seq) {
            return true;
        }
        self.stats.last_authenticated_rx_us = Some(now_us);
        self.newest_rx = true;
        if common.flags & 1 != 0 {
            // The peer answers a Close from this endpoint.
            if matches!(self.closed, Some(c) if c.origin == CloseOrigin::Local) {
                self.close_answered = true;
                self.pending_close = None;
            }
            return true;
        }
        match self.closed {
            None => {
                self.closed = Some(CloseInfo {
                    origin: CloseOrigin::Peer,
                    reason: CloseReason(close.reason),
                    at_us: now_us,
                });
                self.drop_unsent();
                self.release_sent();
                self.peer_end_seq = close.end_seq;
                self.linger_until_us = now_us.saturating_add(self.linger_us());
                self.find_lost_tail(now_us, close.end_seq);
            }
            // Both endpoints closed. The peer needs no more copies from here.
            Some(c) if c.origin == CloseOrigin::Local => {
                self.close_answered = true;
                self.pending_close = None;
                let end = now_us.saturating_add(self.linger_us());
                self.linger_until_us = self.linger_until_us.max(end);
            }
            Some(_) => {}
        }
        self.queue_close(now_us, CloseReason(close.reason), true);
        true
    }

    /// The end of the stream shows which last packets are missing. They have
    /// the full latency from now on, because the sender can send the Close long
    /// after the last packet.
    fn find_lost_tail(&mut self, now_us: u64, end_seq: u32) {
        let deadline = self.linger_until_us as i64;
        // The other deadlines come from timestamps, which can be wrong.
        for (&start, h) in &mut self.holes {
            if h.deadline_at(start, h.end) > deadline {
                h.deadline_us = deadline;
                h.deadline_step_us = 0;
            }
        }
        self.holes_expiry_us = self.holes_expiry_us.min(deadline);
        self.holes_due_dirty = true;
        if !self.rcv_init {
            if !seq_lt(self.rcv_start, end_seq) {
                return;
            }
            self.init_receiver(now_us);
        }
        let mut first = self.rcv_highest.wrapping_add(1);
        if !seq_lt(first, end_seq) {
            return;
        }
        if self.buffered == 0 && self.is_far(end_seq) {
            self.restart_window_near(end_seq);
            first = self.rcv_start;
        }
        let missing = end_seq.wrapping_sub(first);
        let used = first.wrapping_sub(self.rcv_start);
        let count = missing.min((self.rcv_ring.len() as u32).saturating_sub(used));
        if count > 0 {
            self.record_loss_gap(now_us, first, count, deadline, None);
            self.rcv_highest = first.wrapping_add(count - 1);
        }
        self.tail_armed = false;
        self.tail_deadline_us = u64::MAX;
        if count < missing {
            self.lost_tail = Some(first.wrapping_add(count));
            self.lost_tail_open = true;
        }
    }

    /// Discards queued media that was never sent.
    fn drop_unsent(&mut self) {
        while self.snd_next_seq != self.snd_next_new {
            self.snd_next_seq = self.snd_next_seq.wrapping_sub(1);
            self.release_send_slot(self.snd_next_seq);
        }
    }

    /// Discards sent media and every repair that waits.
    fn release_sent(&mut self) {
        while self.snd_first != self.snd_next_new {
            self.release_send_slot(self.snd_first);
            self.snd_first = self.snd_first.wrapping_add(1);
        }
        self.snd_tail_open = false;
        self.snd_rexmit.clear();
        self.snd_copies.clear();
        self.snd_reactive_repairs.clear();
        self.snd_proactive_repairs.clear();
        self.duplicate.1.clear();
    }

    fn release_send_slot(&mut self, seq: u32) {
        let idx = (seq as usize) & self.snd_mask;
        if self.snd_ring[idx].occupied {
            self.snd_ring[idx].occupied = false;
            self.snd_slab.release(idx);
        }
    }

    // =========================================================================
    // SENDER API
    // =========================================================================

    /// Queues a complete video or audio frame, automatically fragmenting it
    /// into `SourceData` packets carrying `(frame_id, frag_idx, frag_count,
    /// priority)`. Returns the number of fragments queued, or `None` if the
    /// send buffer lacks space, the frame exceeds 65535 fragments, or the
    /// session is closed.
    pub fn send_frame(
        &mut self,
        now_us: u64,
        frame_id: u32,
        priority: Priority,
        payload: &[u8],
    ) -> Option<usize> {
        if self.closed.is_some() {
            return None;
        }
        let mtu = self.cfg.max_payload;
        let frag_count = payload.len().max(1).div_ceil(mtu);
        if frag_count > u16::MAX as usize {
            return None;
        }
        let used = self.snd_next_seq.wrapping_sub(self.snd_first) as usize;
        if used + frag_count >= self.snd_ring.len() {
            // Reclaim any packets older than 2x latency before refusing.
            self.reclaim_expired_send(now_us);
            let used2 = self.snd_next_seq.wrapping_sub(self.snd_first) as usize;
            if used2 + frag_count >= self.snd_ring.len() {
                return None;
            }
        }

        let flags = priority.to_flags(false);
        let ts32 = now_us as u32;
        for frag_idx in 0..frag_count {
            let start = frag_idx * mtu;
            let end = (start + mtu).min(payload.len());
            let chunk = &payload[start..end];
            let seq = self.snd_next_seq;
            self.snd_next_seq = seq.wrapping_add(1);

            let idx = (seq as usize) & self.snd_mask;
            let slot = &mut self.snd_ring[idx];
            let was_live = slot.occupied;
            self.snd_slab.write(idx, chunk, was_live);
            slot.occupied = true;
            slot.seq = seq;
            slot.data_len = chunk.len() as u16;
            slot.origin_us = now_us;
            slot.last_tx_us = 0;
            slot.rexmits = 0;
            slot.rexmit_queued = false;
            slot.meta = SourceMeta {
                payload_len: chunk.len() as u16,
                frame_id,
                frag_idx: frag_idx as u16,
                frag_count: frag_count as u16,
                timestamp_us: ts32,
                flags,
            };
        }
        Some(frag_count)
    }

    /// Returns None for invalid geometry, oversize payloads or a full send ring.
    /// Use try_send_unit to distinguish the causes.
    pub fn send_unit(
        &mut self,
        now_us: u64,
        frame_id: u32,
        frag_idx: u16,
        frag_count: u16,
        priority: Priority,
        payload: &[u8],
    ) -> Option<u32> {
        self.try_send_unit(now_us, frame_id, frag_idx, frag_count, priority, payload)
            .ok()
    }

    /// Queue exactly one fragment, preserving every byte or returning an error.
    pub fn try_send_unit(
        &mut self,
        now_us: u64,
        frame_id: u32,
        frag_idx: u16,
        frag_count: u16,
        priority: Priority,
        payload: &[u8],
    ) -> Result<u32, SendError> {
        if self.closed.is_some() {
            return Err(SendError::Closed);
        }
        if payload.len() > self.cfg.max_payload {
            return Err(SendError::TooLarge);
        }
        if frag_idx >= frag_count {
            return Err(SendError::InvalidFragment);
        }
        let used = self.snd_next_seq.wrapping_sub(self.snd_first) as usize;
        if used + 1 >= self.snd_ring.len() {
            self.reclaim_expired_send(now_us);
            if self.snd_next_seq.wrapping_sub(self.snd_first) as usize + 1 >= self.snd_ring.len() {
                return Err(SendError::Full);
            }
        }
        let seq = self.snd_next_seq;
        self.snd_next_seq = seq.wrapping_add(1);
        let idx = (seq as usize) & self.snd_mask;
        let plen = payload.len();
        let slot = &mut self.snd_ring[idx];
        let was_live = slot.occupied;
        self.snd_slab.write(idx, payload, was_live);
        slot.occupied = true;
        slot.seq = seq;
        slot.data_len = plen as u16;
        slot.origin_us = now_us;
        slot.last_tx_us = 0;
        slot.rexmits = 0;
        slot.rexmit_queued = false;
        slot.meta = SourceMeta {
            payload_len: plen as u16,
            frame_id,
            frag_idx,
            frag_count,
            timestamp_us: now_us as u32,
            flags: priority.to_flags(false),
        };
        Ok(seq)
    }

    fn reclaim_expired_send(&mut self, now_us: u64) {
        let keep_us = self.cfg.latency_us.saturating_mul(2).max(500_000);
        while self.snd_first != self.snd_next_new {
            let idx = (self.snd_first as usize) & self.snd_mask;
            let slot = &self.snd_ring[idx];
            if !slot.occupied || now_us.saturating_sub(slot.origin_us) > keep_us {
                if slot.occupied {
                    self.snd_ring[idx].occupied = false;
                    self.snd_slab.release(idx);
                }
                self.snd_first = self.snd_first.wrapping_add(1);
            } else {
                break;
            }
        }
    }

    /// Computes target proactive FEC rate in parts-per-million (`0..=1_600_000`).
    #[inline]
    fn target_proactive_fec_ppm(&self, priority: Priority) -> u32 {
        match self.cfg.fec_mode {
            FecMode::Off => 0,
            FecMode::FixedPpm(ppm) => ppm.min(400_000),
            FecMode::Adaptive => {
                let p = self.peer_loss_ppm.min(1_000_000);
                if p < 1_000 {
                    return 0;
                }
                let srtt = self.rtt.srtt_us() as u64;
                let rttvar = self.rtt.rttvar_us() as u64;
                let immediate = self.cfg.delivery_mode == DeliveryMode::Immediate;
                let tight_latency = self.cfg.latency_us <= srtt.saturating_mul(2) + 5_000;
                let no_arq_budget =
                    self.cfg.latency_us <= srtt + (srtt / 5).min(15_000) + 2 * rttvar;
                if immediate && priority == Priority::Audio {
                    // On LAN / metro links where the audio recovery budget spans
                    // >= 2x RTT, ARQ can heal drops in a few milliseconds; use
                    // light proactive FEC instead of paying the 15% WAN floor!
                    if !tight_latency && p < 80_000 {
                        let burst = (self.peer_burst_fp8 as u32).max(256);
                        let burst_extra = (((burst - 256) as u64 * 25_000) / 256) as u32;
                        return ((p * 140) / 100 + 20_000 + burst_extra).min(180_000);
                    }
                    // Ultra-low-latency WAN audio (1 ms / 2.5 ms Opus, PCM):
                    // sliding-window RLNC heals single & burst-4 drops at 0 RTT
                    // with far less overhead than 100% K=1 duplication.
                    let burst = (self.peer_burst_fp8 as u32).max(256);
                    let burst_extra = (((burst - 256) as u64 * 125_000) / 256) as u32;
                    if p <= 100_000 {
                        let base = (p * 260) / 100 + 125_000 + burst_extra;
                        base.clamp(150_000, 700_000)
                    } else {
                        let p_clamped = p.min(650_000) as u64;
                        let shannon = (p_clamped * 1_000_000) / (1_000_000 - p_clamped);
                        let base = ((shannon * 165) / 100 + 125_000 + burst_extra as u64) as u32;
                        base.max((385_000 + burst_extra).min(700_000)).min(950_000)
                    }
                } else if immediate {
                    // Immediate Zero-TSBPD Mesh mode: size sliding-window RLNC (W=64)
                    // so single drops & burst-4 drops heal in flight at 0 RTT without
                    // stalling for cross-ocean ARQ!
                    let burst = (self.peer_burst_fp8 as u32).max(256);
                    let burst_extra = (((burst - 256) as u64 * p as u64) / 192) as u32;
                    if p <= 100_000 {
                        let base = (p * 240) / 100 + 48_000 + burst_extra;
                        base.min(350_000)
                    } else {
                        let p_clamped = p.min(650_000) as u64;
                        let shannon = (p_clamped * 1_000_000) / (1_000_000 - p_clamped);
                        let base = ((shannon * 155) / 100 + 50_000 + burst_extra as u64) as u32;
                        // Keep the low-loss branch's terminal rate as a floor.
                        base.max((288_000 + burst_extra).min(350_000))
                            .min(1_600_000)
                    }
                } else if no_arq_budget {
                    // Ultra-tight budget (<= ~1.2x RTT): ARQ cannot physically
                    // return before playout, so RLNC must carry a 0-RTT safety
                    // floor covering 2-3 packet coincidences inside W=64.
                    let burst = (self.peer_burst_fp8 as u32).max(256);
                    let burst_extra = (((burst - 256) as u64 * p as u64) / 384) as u32;
                    if p <= 100_000 {
                        let base = (p * 200) / 100 + 38_000 + burst_extra;
                        base.min(350_000)
                    } else {
                        let p_clamped = p.min(650_000) as u64;
                        let shannon = (p_clamped * 1_000_000) / (1_000_000 - p_clamped);
                        let base = ((shannon * 155) / 100 + 50_000 + burst_extra as u64) as u32;
                        base.max((238_000 + burst_extra).min(350_000))
                            .min(1_600_000)
                    }
                } else if tight_latency {
                    // Tight latency (<= 2.0x RTT) TSBPD broadcast mode: proactive
                    // sliding-window RLNC repairs losses in-band with 0 RTT penalty!
                    // For <=10% loss: exact p * 1.55 + 1.2% + burst guard.
                    // Above 10% loss: track true erasure-channel capacity p / (1 - p)
                    // so extreme-loss paths (15%–45% loss) stay decodable in flight.
                    let burst = (self.peer_burst_fp8 as u32).max(256); // 256 = 1.0
                    let burst_extra = (((burst - 256) as u64 * p as u64) / 512) as u32;
                    if p <= 100_000 {
                        let base = (p * 155) / 100 + 12_000 + burst_extra;
                        base.min(300_000)
                    } else {
                        let p_clamped = p.min(650_000) as u64;
                        let shannon = (p_clamped * 1_000_000) / (1_000_000 - p_clamped);
                        let base = ((shannon * 145) / 100 + 40_000 + burst_extra as u64) as u32;
                        base.min(1_600_000)
                    }
                } else if p >= 120_000 {
                    // Extreme loss (>=12%) even at relaxed latency: pure ARQ stalls
                    // under repeated retransmit drops, so engage capacity-scaled RLNC.
                    let p_clamped = p.min(650_000) as u64;
                    let shannon = (p_clamped * 1_000_000) / (1_000_000 - p_clamped);
                    let base = ((shannon * 125) / 100 + 20_000) as u32;
                    base.min(1_400_000)
                } else if self.cfg.protect_critical_frames
                    && matches!(priority, Priority::Audio | Priority::Idr)
                    && p >= 20_000
                {
                    ((p * 110) / 100).min(120_000)
                } else {
                    // Normal latency (> 2.0x RTT): pure ARQ-first -> 0% proactive FEC!
                    0
                }
            }
        }
    }

    #[inline]
    fn maybe_schedule_proactive_fec(&mut self, now_us: u64, last_sent_seq: u32, meta: SourceMeta) {
        let (prio, _) = Priority::from_flags(meta.flags);
        let rate_ppm = self.target_proactive_fec_ppm(prio);
        if rate_ppm == 0 {
            self.fec_credit = 0;
            return;
        }
        self.fec_credit = self.fec_credit.saturating_add(rate_ppm);
        let multi_frag_end = meta.frag_count > 1 && meta.frag_idx + 1 >= meta.frag_count;
        let srtt = self.rtt.srtt_us() as u64;
        let rttvar = self.rtt.rttvar_us() as u64;
        let close_tail_always = multi_frag_end
            && (self.cfg.delivery_mode == DeliveryMode::Immediate
                || self.cfg.latency_us <= srtt + (srtt / 5).min(15_000) + 2 * rttvar);
        let threshold = if close_tail_always {
            1
        } else if multi_frag_end {
            350_000
        } else {
            1_000_000
        };
        let max_age_us = if self.cfg.latency_us > 0 {
            self.cfg
                .latency_us
                .saturating_sub(3_000)
                .max((self.cfg.latency_us * 3) / 4)
        } else {
            u64::MAX
        };
        let max_tail_repairs = if close_tail_always && meta.frag_count >= 32 {
            if self.peer_burst_fp8 >= 768 {
                4usize // mean burst >= 3.0: close burst-4 tail drops without 41.7 ms inter-frame stall
            } else if self.peer_burst_fp8 >= 448 || self.peer_loss_ppm >= 120_000 {
                3usize // burst >= 1.75 or >= 12% loss
            } else {
                2usize
            }
        } else {
            1usize
        };
        let mut tail_emitted = 0usize;
        while (self.fec_credit >= threshold
            || (close_tail_always && tail_emitted < max_tail_repairs))
            && self.snd_proactive_repairs.len() < MAX_PENDING_REPAIRS
        {
            self.fec_credit = self.fec_credit.saturating_sub(1_000_000);
            let avail = last_sent_seq.wrapping_sub(self.snd_first).wrapping_add(1) as usize;
            let mut w = (self.cfg.fec_window as usize).min(avail).max(1);
            let mut win_base = last_sent_seq.wrapping_sub((w - 1) as u32);
            // Time-bound the sliding window so proactive repairs never mix in
            // already-expired source packets (prevents window poisoning on low-rate
            // audio and tight-budget inter-frame boundaries).
            while w > 1 {
                let s = &self.snd_ring[(win_base as usize) & self.snd_mask];
                if !s.occupied
                    || s.seq != win_base
                    || now_us.saturating_sub(s.origin_us) > max_age_us
                {
                    win_base = win_base.wrapping_add(1);
                    w -= 1;
                } else {
                    break;
                }
            }
            let seed = self.next_seed();
            self.snd_proactive_repairs.push_back(PendingRepair {
                due_us: now_us,
                win_base,
                win_len: w as u16,
                seed,
                reactive: false,
                priority: prio,
            });
            if multi_frag_end {
                tail_emitted += 1;
                if tail_emitted >= max_tail_repairs {
                    break;
                }
            }
        }
    }

    #[inline]
    fn next_seed(&mut self) -> u16 {
        let s = self.repair_seed;
        self.repair_seed = self.repair_seed.wrapping_add(1).max(1);
        s
    }

    /// Computes when a sender tail-loss probe is due (covers full-frame
    /// outages where the receiver never observed fragment 0 of a frame).
    #[inline]
    fn snd_tail_probe_due_us(&self) -> Option<u64> {
        if !self.snd_tail_open
            || self.snd_next_new != self.snd_next_seq
            || self.snd_next_new == self.snd_first
        {
            return None;
        }
        let newest = self.snd_next_new.wrapping_sub(1);
        let s = &self.snd_ring[(newest as usize) & self.snd_mask];
        if !s.occupied || s.seq != newest {
            return None;
        }
        let srtt = self.rtt.srtt_us() as u64;
        if self.cfg.latency_us <= srtt {
            // Sub-RTT recovery budget (e.g. 1 ms audio on intercontinental link):
            // an ARQ tail probe cannot return in time; rely on 0-RTT sliding-window RLNC.
            return None;
        }
        let rttvar = self.rtt.rttvar_us() as u64;
        let rto = srtt + 4 * rttvar + 2_000;
        let deadline = s.origin_us.saturating_add(self.cfg.latency_us);
        // Never fire the initial tail probe before 1 RTT + receiver feedback
        // cadence has elapsed — otherwise every frame on a clean WAN triggers
        // a spurious retransmission before its ACK can physically return!
        let min_ack_round = srtt + 2 * rttvar + FEEDBACK_INTERVAL_US + 4_000;
        let latest = deadline.saturating_sub(rto);
        let wait = if self.snd_tail_probes == 0 {
            (rto + FEEDBACK_INTERVAL_US + 5_000)
                .min(self.cfg.latency_us / 2)
                .max(min_ack_round)
        } else {
            rto.max(4_000)
        };
        let min_gap = if self.snd_tail_probes == 0 {
            min_ack_round
        } else {
            (srtt / 2).max(4_000)
        };
        let due = self
            .snd_tail_last_us
            .saturating_add(wait)
            .min(latest.max(self.snd_tail_last_us.saturating_add(min_gap)));
        if due >= deadline {
            return None;
        }
        Some(due)
    }

    /// Produces the next datagram ready to transmit at `now_us` into `out`,
    /// returning `Some((path_id, written_len))`.
    ///
    /// Order:
    /// 1. Urgent control packets (`Feedback` / `PathProbe` / `Close`) — unpaced.
    /// 2. Reactive coded ARQ repairs & direct retransmissions — paced, zero-quantum wake.
    /// 3. Last-chance retransmission copies — paced, zero-quantum wake.
    /// 4. Proactive sliding-window FEC symbols — paced.
    /// 5. New `SourceData` packets — paced.
    pub fn poll_transmit(&mut self, now_us: u64, out: &mut [u8]) -> Option<(u8, usize)> {
        self.pump_close(now_us);
        // 1. Control queue (Feedback / Probes / Close): never delayed by media pacer.
        if self
            .ctrl_queue
            .front()
            .is_some_and(|(_, v)| v.len() > out.len())
        {
            return None;
        }
        if let Some((path_id, buf)) = self.ctrl_queue.pop_front() {
            let n = buf.len();
            out[..n].copy_from_slice(&buf[..n]);
            if self.ctrl_spare.len() < 32 {
                self.ctrl_spare.push(buf);
            }
            return Some((path_id, n));
        }

        if !self.pacer.can_send(now_us) {
            return None;
        }

        if !self.duplicate.1.is_empty() {
            let (path, bytes) = &mut self.duplicate;
            let n = bytes.len();
            out.get_mut(..n)?.copy_from_slice(bytes);
            bytes.clear();
            self.paths.sent_duplicate(*path, now_us);
            self.pacer.on_sent(now_us, n + 28);
            return Some((*path, n));
        }

        // 2. Reactive coded ARQ repairs due now.
        if !self.snd_reactive_repairs.is_empty() {
            if let Some(pos) = self
                .snd_reactive_repairs
                .iter()
                .position(|r| r.due_us <= now_us)
            {
                let r = self.snd_reactive_repairs.remove(pos).unwrap();
                if let Some(res) = self.emit_repair(now_us, r, out) {
                    return Some(res);
                }
            }
        }

        // 3. Direct retransmissions due now.
        while let Some(&(due, seq, prio)) = self.snd_rexmit.front() {
            if due > now_us {
                break;
            }
            self.snd_rexmit.pop_front();
            if let Some(res) = self.emit_source(now_us, seq, true, prio, out) {
                return Some(res);
            }
        }

        // 4. Last-chance copies due now.
        while let Some(&(due, seq, prio)) = self.snd_copies.front() {
            if due > now_us {
                break;
            }
            self.snd_copies.pop_front();
            if let Some(res) = self.emit_source(now_us, seq, true, prio, out) {
                return Some(res);
            }
        }

        // 5. Proactive sliding-window FEC symbols due now (FIFO in `due_us` order).
        while let Some(r) = self.snd_proactive_repairs.front() {
            if r.due_us > now_us {
                break;
            }
            let r = self.snd_proactive_repairs.pop_front().unwrap();
            if let Some(res) = self.emit_repair(now_us, r, out) {
                return Some(res);
            }
        }

        // 6. Fresh source packet.
        if self.snd_next_new != self.snd_next_seq {
            let seq = self.snd_next_new;

            let meta = self.snd_ring[(seq as usize) & self.snd_mask].meta;
            let (prio, _) = Priority::from_flags(meta.flags);
            let res = self.emit_source(now_us, seq, false, prio, out);
            if res.is_some() {
                self.snd_next_new = seq.wrapping_add(1);
                self.snd_tail_open = true;
                self.snd_tail_last_us = now_us;
                self.snd_tail_probes = 0;
                self.maybe_schedule_proactive_fec(now_us, seq, meta);
                return res;
            }
        }

        // 7. Sender-side tail-loss probe (recovers complete-frame outages when
        //    no new packets are waiting and the newest packet is unacknowledged).
        if let Some(due) = self.snd_tail_probe_due_us() {
            if now_us >= due && self.snd_next_new != self.snd_first {
                let newest = self.snd_next_new.wrapping_sub(1);
                let s = &self.snd_ring[(newest as usize) & self.snd_mask];
                if s.occupied && s.seq == newest {
                    let (prio, _) = Priority::from_flags(s.meta.flags);
                    if let Some(res) = self.emit_source(now_us, newest, true, prio, out) {
                        self.snd_tail_last_us = now_us;
                        self.snd_tail_probes = self.snd_tail_probes.saturating_add(1);
                        if self.snd_tail_probes >= 8 {
                            self.snd_tail_open = false;
                        }
                        return Some(res);
                    }
                }
            }
        }

        self.pacer.on_idle(now_us);
        None
    }

    fn emit_source(
        &mut self,
        now_us: u64,
        seq: u32,
        is_rexmit: bool,
        priority: Priority,
        out: &mut [u8],
    ) -> Option<(u8, usize)> {
        if seq_lt(seq, self.snd_first) || !seq_lt(seq, self.snd_next_seq) {
            return None;
        }
        let idx = (seq as usize) & self.snd_mask;
        let slot = &mut self.snd_ring[idx];
        if !slot.occupied || slot.seq != seq {
            return None;
        }
        let plen = slot.data_len as usize;
        let tag_len = if self.cfg.crypto.is_some() {
            AEAD_TAG_LEN
        } else {
            0
        };
        let wire_len = MEDIA_HDR_LEN + plen + tag_len;
        if out.len() < wire_len {
            return None;
        }

        slot.last_tx_us = now_us;
        if is_rexmit {
            slot.rexmits = slot.rexmits.saturating_add(1);
            slot.rexmit_queued = false;
            self.stats.pkts_rexmit += 1;
        } else {
            self.stats.pkts_sent += 1;
            self.stats.bytes_sent += plen as u64;
        }
        let meta = slot.meta;
        let (path_id, dup_path) = self.paths.select_paths(priority, now_us);

        let hdr = SourceHeader {
            common: CommonHeader {
                pkt_type: PacketType::SourceData,
                flags: priority.to_flags(is_rexmit),
                path_id,
                payload_len: plen as u16,
                conn_id: self.cfg.peer_conn_id,
                seq,
                timestamp_us: meta.timestamp_us,
            },
            frame_id: meta.frame_id,
            frag_idx: meta.frag_idx,
            frag_count: meta.frag_count,
        };
        hdr.encode(out)?;
        let plain = self.snd_slab.slice(idx, plen);

        if let Some(crypto) = &self.cfg.crypto {
            let mut aad = [0u8; MEDIA_HDR_LEN];
            aad.copy_from_slice(&out[..MEDIA_HDR_LEN]);
            aad[0] &= !1;
            if let Some(dp) = dup_path {
                self.duplicate.0 = dp;
                let bytes = &mut self.duplicate.1;
                bytes.resize(wire_len, 0);
                bytes[..MEDIA_HDR_LEN].copy_from_slice(&out[..MEDIA_HDR_LEN]);
                bytes[1] = dp;
                let mut aad2 = aad;
                aad2[1] = dp;
                let tag2 = crypto.encrypt_into(
                    hdr.common.conn_id,
                    hdr.common.seq,
                    PacketType::SourceData as u8,
                    &aad2,
                    plain,
                    &mut bytes[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen],
                );
                bytes[MEDIA_HDR_LEN + plen..wire_len].copy_from_slice(&tag2);
            }
            // Single-pass fused encrypt straight from `snd_slab` into `out`!
            let tag = crypto.encrypt_into(
                hdr.common.conn_id,
                hdr.common.seq,
                PacketType::SourceData as u8,
                &aad,
                plain,
                &mut out[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen],
            );
            out[MEDIA_HDR_LEN + plen..wire_len].copy_from_slice(&tag);
        } else {
            out[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen].copy_from_slice(plain);
            if let Some(dp) = dup_path {
                self.duplicate.0 = dp;
                let bytes = &mut self.duplicate.1;
                bytes.clear();
                bytes.extend_from_slice(&out[..wire_len]);
                bytes[1] = dp;
            }
        }
        self.pacer.on_sent(now_us, wire_len + 28);
        Some((path_id, wire_len))
    }

    fn finish_media(&mut self, backup: Option<u8>, out: &mut [u8], common: CommonHeader) {
        let seal = |packet: &mut [u8]| {
            if let Some(crypto) = &self.cfg.crypto {
                let mut aad = [0; MEDIA_HDR_LEN];
                aad.copy_from_slice(&packet[..MEDIA_HDR_LEN]);
                if common.pkt_type == PacketType::SourceData {
                    aad[0] &= !1;
                }
                let (body, tag) = packet[MEDIA_HDR_LEN..].split_at_mut(common.payload_len as usize);
                tag.copy_from_slice(&crypto.encrypt_in_place(
                    common.conn_id,
                    common.seq,
                    common.pkt_type as u8,
                    &aad,
                    body,
                ));
            }
        };
        if let Some(id) = backup {
            self.duplicate.0 = id;
            let bytes = &mut self.duplicate.1;
            bytes.clear();
            bytes.extend_from_slice(out);
            bytes[1] = id;
            seal(bytes);
        }
        seal(out);
    }

    fn emit_repair(
        &mut self,
        now_us: u64,
        r: PendingRepair,
        out: &mut [u8],
    ) -> Option<(u8, usize)> {
        let tag_len = if self.cfg.crypto.is_some() {
            AEAD_TAG_LEN
        } else {
            0
        };
        if out.len() < MEDIA_HDR_LEN + MAX_SYMBOL_LEN + tag_len {
            return None;
        }
        let snd_ring = &self.snd_ring;
        let snd_slab = &self.snd_slab;
        let snd_mask = self.snd_mask;
        let snd_first = self.snd_first;
        let snd_next_new = self.snd_next_new;
        // ACKs can reclaim a prefix between scheduling and emission.
        // Shift both the coefficient origin and the wire header together.
        let mut r = r;
        if seq_lt(r.win_base, snd_first) {
            let trim = snd_first.wrapping_sub(r.win_base);
            if trim >= u32::from(r.win_len) {
                return None;
            }
            r.win_base = snd_first;
            r.win_len -= trim as u16;
        }
        let out_limit = out.len() - tag_len;
        let sym_len = encode_repair(
            r.win_base,
            r.win_len,
            r.seed,
            |seq| {
                if seq_lt(seq, snd_first) || !seq_lt(seq, snd_next_new) {
                    return None;
                }
                let idx = (seq as usize) & snd_mask;
                let s = &snd_ring[idx];
                if s.occupied && s.seq == seq {
                    Some((s.meta, snd_slab.slice(idx, s.data_len as usize)))
                } else {
                    None
                }
            },
            &mut out[MEDIA_HDR_LEN..out_limit],
        )?;
        let wire_len = MEDIA_HDR_LEN + sym_len + tag_len;
        let (path_id, dup_path) = self.paths.select_paths(r.priority, now_us);
        let rseq = self.repair_pkt_seq;
        self.repair_pkt_seq = rseq.wrapping_add(1);

        let hdr = RepairHeader {
            common: CommonHeader {
                pkt_type: PacketType::CodedRepair,
                flags: r.reactive as u8,
                path_id,
                payload_len: sym_len as u16,
                conn_id: self.cfg.peer_conn_id,
                seq: rseq,
                timestamp_us: now_us as u32,
            },
            win_base: r.win_base,
            win_len: r.win_len,
            seed: r.seed,
        };
        hdr.encode(out)?;
        self.finish_media(dup_path, &mut out[..wire_len], hdr.common);

        if r.reactive {
            self.stats.repairs_coded_arq_sent += 1;
        } else {
            self.stats.repairs_proactive_sent += 1;
        }
        self.pacer.on_sent(now_us, wire_len + 28);
        Some((path_id, wire_len))
    }

    // =========================================================================
    // INPUT PATH (DATA, CODED REPAIRS, FEEDBACK)
    // =========================================================================

    /// Processes one incoming UDP datagram at `now_us` (decrypts in place).
    pub fn on_datagram(&mut self, now_us: u64, dgram: &mut [u8]) -> bool {
        self.newest_rx = false;
        let Some(common) = CommonHeader::decode(dgram) else {
            return false;
        };
        if common.conn_id != self.cfg.local_conn_id {
            return false;
        }
        match common.pkt_type {
            PacketType::SourceData => self.on_source_data(now_us, common, dgram),
            PacketType::CodedRepair => self.on_coded_repair(now_us, common, dgram),
            PacketType::Feedback => self.on_feedback(now_us, common, dgram),
            PacketType::PathProbe => {
                if common.flags == 0 && (50..10_000_000).contains(&common.seq) {
                    self.rtt
                        .sync_from_peer(common.seq as u64, common.timestamp_us as u64);
                }
                true
            }
            PacketType::Close => self.on_close(now_us, common, dgram),
            PacketType::Handshake => true,
        }
    }

    fn on_source_data(&mut self, now_us: u64, common: CommonHeader, dgram: &mut [u8]) -> bool {
        let Some(sh) = SourceHeader::decode_with_common(common, dgram) else {
            return false;
        };
        if sh.frag_idx >= sh.frag_count || common.payload_len as usize > self.cfg.max_payload {
            return false;
        }
        let plen = common.payload_len as usize;
        let tag_len = if self.cfg.crypto.is_some() {
            AEAD_TAG_LEN
        } else {
            0
        };
        if MEDIA_HDR_LEN + plen + tag_len > dgram.len() || plen > MAX_PAYLOAD_LEN {
            return false;
        }
        let seq = common.seq;
        let idx = (seq as usize) & self.rcv_mask;
        let mut decrypted_in_slab = false;
        if let Some(crypto) = &self.cfg.crypto {
            let mut aad = [0u8; MEDIA_HDR_LEN];
            aad.copy_from_slice(&dgram[..MEDIA_HDR_LEN]);
            aad[0] &= !1;
            let mut tag = [0u8; AEAD_TAG_LEN];
            tag.copy_from_slice(&dgram[MEDIA_HDR_LEN + plen..MEDIA_HDR_LEN + plen + AEAD_TAG_LEN]);
            let direct_ok = self.rcv_init
                && !seq_lt(seq, self.rcv_start)
                && (seq.wrapping_sub(self.rcv_start) as usize) < (self.rcv_ring.len() / 2)
                && !self.rcv_ring[idx].has_payload
                && !(self.rcv_ring[idx].occupied && self.rcv_ring[idx].seq == seq);
            if direct_ok {
                let dst = self.rcv_slab.prepare_slot_mut(idx, plen);
                if !crypto.decrypt_into(
                    self.cfg.local_conn_id,
                    seq,
                    PacketType::SourceData as u8,
                    &aad,
                    &dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen],
                    dst,
                    &tag,
                ) {
                    return false;
                }
                decrypted_in_slab = true;
            } else if !crypto.decrypt_in_place(
                self.cfg.local_conn_id,
                seq,
                PacketType::SourceData as u8,
                &aad,
                &mut dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen],
                &tag,
            ) {
                return false;
            }
        }

        self.newest_rx = !self.rcv_init || seq_lt(self.rcv_highest, seq);
        let is_rexmit = sh.is_retransmitted();
        if !is_rexmit {
            self.last_echo_ts_us = common.seq;
            self.last_echo_rx_us = now_us;
            self.last_rx_path = common.path_id;
            if sh.frag_idx == 0 || !self.playout.is_initialized() {
                self.playout.observe(now_us, common.timestamp_us);
            }
        }
        self.stats.pkts_recv += 1;
        self.stats.bytes_recv += plen as u64;
        self.fb_pkts_since += 1;

        let meta = sh.to_source_meta();

        let inserted = if decrypted_in_slab {
            self.insert_rcv_packet_in_slab(now_us, seq, meta, plen, false, is_rexmit)
        } else {
            self.insert_rcv_packet(
                now_us,
                seq,
                meta,
                &dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen],
                false,
                is_rexmit,
            )
        };
        let cached_belated = !inserted
            && !decrypted_in_slab
            && self.rcv_init
            && self.cache_belated_for_fec(
                seq,
                meta,
                &dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen],
                false,
                is_rexmit,
            );

        // If pending FEC pivot equations exist, feed this source packet (even a
        // recently belated arrival!) in for a possible domino cascade!
        if (inserted || cached_belated) && self.fec_dec.active_pivots() > 0 {
            self.fec_recovered_meta.clear();
            self.fec_recovered_slab.clear();
            let metas = &mut self.fec_recovered_meta;
            let slab = &mut self.fec_recovered_slab;
            let plain_ref: &[u8] = if decrypted_in_slab {
                self.rcv_slab.slice(idx, plen)
            } else {
                &dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen]
            };
            self.fec_dec
                .on_source_received(seq, meta, plain_ref, |rseq, rmeta, rpay| {
                    let off = slab.len();
                    slab.extend_from_slice(rpay);
                    metas.push((rseq, rmeta, off, rpay.len()));
                });
            let metas = std::mem::take(&mut self.fec_recovered_meta);
            let slab = std::mem::take(&mut self.fec_recovered_slab);
            for &(rseq, rmeta, off, len) in &metas {
                let rpay = &slab[off..off + len];
                if self.insert_rcv_packet(now_us, rseq, rmeta, rpay, true, false) {
                    self.stats.pkts_fec_recovered += 1;
                } else if self.rcv_init {
                    self.cache_belated_for_fec(rseq, rmeta, rpay, true, false);
                }
            }
            self.fec_recovered_meta = metas;
            self.fec_recovered_slab = slab;
            self.fec_recovered_meta.clear();
            self.fec_recovered_slab.clear();
        }

        if self.fb_pending_immediate || self.fb_pkts_since >= FAST_FEEDBACK_PKTS {
            self.emit_feedback(now_us, self.fb_pending_immediate);
        }
        true
    }

    fn on_coded_repair(&mut self, now_us: u64, common: CommonHeader, dgram: &mut [u8]) -> bool {
        let Some(rh) = RepairHeader::decode_with_common(common, dgram) else {
            return false;
        };
        let sym_len = common.payload_len as usize;
        let tag_len = if self.cfg.crypto.is_some() {
            AEAD_TAG_LEN
        } else {
            0
        };
        if MEDIA_HDR_LEN + sym_len + tag_len > dgram.len() || sym_len > MAX_SYMBOL_LEN {
            return false;
        }
        if let Some(crypto) = &self.cfg.crypto {
            let mut aad = [0u8; MEDIA_HDR_LEN];
            aad.copy_from_slice(&dgram[..MEDIA_HDR_LEN]);
            let mut tag = [0u8; AEAD_TAG_LEN];
            tag.copy_from_slice(
                &dgram[MEDIA_HDR_LEN + sym_len..MEDIA_HDR_LEN + sym_len + AEAD_TAG_LEN],
            );
            if !crypto.decrypt_in_place(
                self.cfg.local_conn_id,
                common.seq,
                PacketType::CodedRepair as u8,
                &aad,
                &mut dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + sym_len],
                &tag,
            ) {
                return false;
            }
        }

        if !(1..=crate::fec::MAX_WINDOW as u16).contains(&rh.win_len) {
            return false;
        }
        if is_new(&mut self.newest_repair, common.seq) {
            self.stats.last_authenticated_rx_us = Some(now_us);
            self.newest_rx = true;
        }
        if !rh.is_reactive() {
            if self.last_proactive_repair_us > 0 {
                let dt = now_us.saturating_sub(self.last_proactive_repair_us);
                if dt > 0 && dt <= 25_000 {
                    self.proactive_repair_gap_us = (self.proactive_repair_gap_us * 3 + dt) / 4;
                }
            }
            self.last_proactive_repair_us = now_us;
        }
        self.last_rx_path = common.path_id;

        let rcv_ring = &self.rcv_ring;
        let rcv_slab = &self.rcv_slab;
        let rcv_mask = self.rcv_mask;
        let expire_floor = self.rcv_start.wrapping_sub(self.fec_keep_back() as u32);
        self.fec_recovered_meta.clear();
        self.fec_recovered_slab.clear();
        let metas = &mut self.fec_recovered_meta;
        let slab = &mut self.fec_recovered_slab;
        self.fec_dec.on_repair(
            rh.win_base,
            rh.win_len,
            rh.seed,
            &dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + sym_len],
            |seq| {
                let idx = (seq as usize) & rcv_mask;
                let s = &rcv_ring[idx];
                if s.occupied && s.has_payload && !s.dropped && s.seq == seq {
                    Some((s.meta, rcv_slab.slice(idx, s.data_len as usize)))
                } else {
                    None
                }
            },
            |seq| seq_lt(seq, expire_floor),
            |rseq, rmeta, rpay| {
                let off = slab.len();
                slab.extend_from_slice(rpay);
                metas.push((rseq, rmeta, off, rpay.len()));
            },
        );
        let metas = std::mem::take(&mut self.fec_recovered_meta);
        let slab = std::mem::take(&mut self.fec_recovered_slab);
        for &(rseq, rmeta, off, len) in &metas {
            let rpay = &slab[off..off + len];
            if self.insert_rcv_packet(now_us, rseq, rmeta, rpay, true, false) {
                self.stats.pkts_fec_recovered += 1;
            } else if self.rcv_init {
                // Cache belatedly-solved packets so subsequent repairs covering
                // the same window subtract them in O(1) without poisoning!
                self.cache_belated_for_fec(rseq, rmeta, rpay, true, false);
            }
        }
        self.fec_recovered_meta = metas;
        self.fec_recovered_slab = slab;
        self.fec_recovered_meta.clear();
        self.fec_recovered_slab.clear();
        true
    }

    /// Select the agreed start position for a midstream join before receiving.
    /// New connections start at sequence zero even if packet zero arrives late.
    pub fn start_receiver_at(&mut self, seq: u32) -> bool {
        if self.rcv_init {
            return false;
        }
        self.rcv_start = seq;
        self.rcv_reclaim_seq = seq;
        self.rcv_contig = seq;
        self.rcv_highest = seq.wrapping_sub(1);
        self.rcv_unwrap_base_seq = seq;
        self.fec_dec.clear();
        true
    }

    #[inline]
    fn reclaim_rcv_chunks(&mut self) {
        let target = self
            .rcv_start
            .wrapping_sub((self.fec_keep_back() + CHUNK_SLOTS) as u32);
        while seq_lt(self.rcv_reclaim_seq, target) {
            let idx = (self.rcv_reclaim_seq as usize) & self.rcv_mask;
            let slot = &mut self.rcv_ring[idx];
            if slot.has_payload && seq_lt(slot.seq, target) {
                slot.has_payload = false;
                self.rcv_slab.release(idx);
            }
            self.rcv_reclaim_seq = self.rcv_reclaim_seq.wrapping_add(1);
        }
    }

    fn take_hole(&mut self, key: u64) -> Option<Hole> {
        let (&start, &hole) = self.holes.range(..=key).next_back()?;
        if key > hole.end {
            return None;
        }
        self.holes.remove(&start);
        if start < key {
            self.holes.insert(
                start,
                Hole {
                    end: key - 1,
                    ..hole
                },
            );
        }
        if key < hole.end {
            self.holes.insert(
                key + 1,
                Hole {
                    deadline_us: hole.deadline_at(start, key + 1),
                    ..hole
                },
            );
        }
        self.holes_due_dirty = true;
        Some(hole)
    }

    #[inline]
    fn fec_keep_back(&self) -> usize {
        (self.cfg.fec_window as usize).min(self.rcv_ring.len() / 4)
    }

    /// Stores a packet that is past delivery, so that the FEC decoder can use
    /// it. Rejects a packet that the receive window still handles.
    fn cache_belated_for_fec(
        &mut self,
        seq: u32,
        meta: SourceMeta,
        payload: &[u8],
        fec_recovered: bool,
        retransmitted: bool,
    ) -> bool {
        let age = self.rcv_start.wrapping_sub(seq) as usize;
        let recent = (1..=self.fec_keep_back()).contains(&age);
        let idx = (seq as usize) & self.rcv_mask;
        let slot = &mut self.rcv_ring[idx];
        // A given-up packet can stay in the window behind unread packets.
        let given_up = slot.occupied && slot.dropped && slot.seq == seq;
        if !recent && (!given_up || seq_lt(seq, self.rcv_start)) {
            return false;
        }
        if slot.occupied && !given_up && !seq_lt(slot.seq, seq) {
            return false;
        }
        let was_live = slot.has_payload;
        self.rcv_slab.write(idx, payload, was_live);
        slot.occupied = true;
        slot.has_payload = true;
        slot.dropped = false;
        slot.seq = seq;
        slot.data_len = payload.len() as u16;
        slot.meta = meta;
        slot.fec_recovered = fec_recovered;
        slot.fec_credit_pending = false;
        slot.fec_loss_confirmed = false;
        slot.retransmitted = retransmitted;
        slot.hole_detected_us = 0;
        true
    }

    fn flush_pending_fec_losses(&mut self, now_us: u64) {
        while let Some(&(confirm_at, seq)) = self.pending_fec_losses.front() {
            if confirm_at > now_us {
                break;
            }
            self.pending_fec_losses.pop_front();
            let slot = &mut self.rcv_ring[(seq as usize) & self.rcv_mask];
            if slot.occupied && slot.seq == seq && slot.fec_credit_pending {
                slot.fec_credit_pending = false;
                slot.fec_loss_confirmed = true;
                self.win_net_lost += 1;
            }
        }
    }

    fn note_reordered_original(
        &mut self,
        now_us: u64,
        detected_us: u64,
        undo_confirmed_loss: bool,
    ) {
        let reord = now_us.saturating_sub(detected_us);
        if reord < 80_000 {
            let clamped = reord.min(28_000);
            if clamped > self.recent_reorder_max_us {
                self.recent_reorder_max_us = clamped;
            }
            if clamped > self.observed_reorder_us {
                self.observed_reorder_us = clamped;
            }
        }
        if undo_confirmed_loss {
            self.win_net_lost = (self.win_net_lost - 1).max(-256);
            self.win_false_lost = self.win_false_lost.saturating_add(1);
            // If premature cold-start losses turned out to be packet reordering,
            // damp any false loss estimate immediately instead of spiraling into
            // a self-sustaining proactive-FEC loop!
            if self.win_net_lost <= 0 && self.win_false_lost >= 4 {
                self.rcv_loss_ppm /= 2;
                if self.win_false_lost >= 8 && self.rcv_loss_ppm < 20_000 {
                    self.rcv_loss_ppm = 0;
                }
            }
        }
    }

    #[inline]
    fn insert_rcv_packet_in_slab(
        &mut self,
        now_us: u64,
        seq: u32,
        meta: SourceMeta,
        plen: usize,
        fec_recovered: bool,
        retransmitted: bool,
    ) -> bool {
        self.insert_rcv_packet_impl(now_us, seq, meta, plen, None, fec_recovered, retransmitted)
    }

    #[inline]
    fn insert_rcv_packet(
        &mut self,
        now_us: u64,
        seq: u32,
        meta: SourceMeta,
        payload: &[u8],
        fec_recovered: bool,
        retransmitted: bool,
    ) -> bool {
        self.insert_rcv_packet_impl(
            now_us,
            seq,
            meta,
            payload.len(),
            Some(payload),
            fec_recovered,
            retransmitted,
        )
    }

    fn init_receiver(&mut self, now_us: u64) {
        self.rcv_init = true;
        self.rcv_reclaim_seq = self.rcv_start;
        self.rcv_highest = self.rcv_start.wrapping_sub(1);
        self.win_start_us = now_us;
    }

    /// True if `seq` is in the second half of the receive window or after it.
    #[inline]
    fn is_far(&self, seq: u32) -> bool {
        seq.wrapping_sub(self.rcv_start) as usize >= self.rcv_ring.len() / 2
    }

    fn insert_rcv_packet_impl(
        &mut self,
        now_us: u64,
        seq: u32,
        meta: SourceMeta,
        plen: usize,
        payload: Option<&[u8]>,
        fec_recovered: bool,
        retransmitted: bool,
    ) -> bool {
        if meta.frag_idx >= meta.frag_count
            || plen != meta.payload_len as usize
            || plen > self.cfg.max_payload
            || meta.flags & !6 != 0
        {
            return false;
        }
        if !self.rcv_init {
            self.init_receiver(now_us);
        }
        if !self.playout.is_initialized() {
            self.playout.observe(now_us, meta.timestamp_us);
        }
        self.flush_pending_fec_losses(now_us);

        // Check if a non-retransmitted original just arrived for a slot that
        // proactive FEC already recovered (whether still buffered OR already
        // delivered in Immediate mode!). That proves the packet was reordered,
        // NOT lost — undo any FEC loss credit and update observed_reorder_us!
        if !retransmitted && !fec_recovered {
            let idx = (seq as usize) & self.rcv_mask;
            let (was_pending, was_confirmed, det_us) = {
                let s = &mut self.rcv_ring[idx];
                if s.occupied && s.seq == seq && (s.fec_credit_pending || s.fec_loss_confirmed) {
                    let p = s.fec_credit_pending;
                    let c = s.fec_loss_confirmed;
                    let d = s.hole_detected_us;
                    s.fec_credit_pending = false;
                    s.fec_loss_confirmed = false;
                    (p, c, d)
                } else {
                    (false, false, 0)
                }
            };
            if was_pending || was_confirmed {
                self.note_reordered_original(now_us, det_us, was_confirmed);
            }
        }

        if seq_lt(seq, self.rcv_start) {
            self.stats.pkts_belated += 1;
            return false;
        }
        if self.lost_tail.is_some_and(|first| !seq_lt(seq, first)) {
            self.stats.out_of_window += 1;
            return false;
        }
        // With no playable data left, retire a stale window at once.
        // Leave headroom for new originals while the first gap is pending.
        // The local clock stops while the host sleeps. A sender timestamp that
        // is ahead of it shows the same quiet period.
        if self.is_far(seq)
            && self.buffered == 0
            && !fec_recovered
            && (!self.cfg.unordered_delivery || seq_lt(self.rcv_highest, seq))
            && (now_us.saturating_sub(self.last_insert_us) >= self.cfg.latency_us
                || self.playout.is_early_step(now_us, meta.timestamp_us))
        {
            self.restart_window_near(seq);
        } else if seq.wrapping_sub(self.rcv_start) as usize >= self.rcv_ring.len() {
            self.stats.out_of_window += 1;
            if !fec_recovered {
                self.stats.last_authenticated_rx_us = Some(now_us);
            }
            return false;
        }
        let idx = (seq as usize) & self.rcv_mask;
        let slot = &mut self.rcv_ring[idx];
        if slot.occupied && slot.seq == seq {
            if slot.dropped {
                self.stats.pkts_belated += 1;
            } else {
                self.stats.pkts_dup += 1;
            }
            return false;
        }
        if !fec_recovered {
            self.stats.last_authenticated_rx_us = Some(now_us);
        }
        self.stats.pkts_rexmit_recovered += u64::from(retransmitted);
        self.playout.accept(
            now_us,
            meta.timestamp_us,
            meta.frag_idx == 0 && !fec_recovered && !retransmitted,
        );
        let was_live = slot.has_payload;
        if let Some(p) = payload {
            self.rcv_slab.write(idx, p, was_live);
        } else if !was_live {
            self.rcv_slab.mark_live(idx);
        }
        slot.occupied = true;
        slot.has_payload = true;
        self.buffered += 1;
        self.last_insert_us = now_us;
        slot.dropped = false;
        slot.done = false;
        slot.seq = seq;
        slot.data_len = plen as u16;
        slot.meta = meta;
        slot.fec_recovered = fec_recovered;
        slot.fec_credit_pending = false;
        slot.fec_loss_confirmed = false;
        slot.retransmitted = retransmitted;
        slot.hole_detected_us = 0;
        if self.cfg.unordered_delivery {
            self.arrivals.push_back(seq);
        }

        // Update frame-tail expectation from `frag_count` (instant tail-loss detection!).
        // Refresh `tail_deadline_us` as packets of the frame keep arriving so we
        // only trigger after `TAIL_GRACE_US.max(reorder_wait)` of actual silence!
        if seq_lt(self.rcv_highest, seq) {
            let rem = (meta.frag_count - 1 - meta.frag_idx) as u32;
            self.expected_tail_seq = seq.wrapping_add(rem);
            self.tail_armed = rem > 0;
            self.tail_deadline_us = now_us + TAIL_GRACE_US.max(self.reorder_wait_us());
        }

        // Remove from holes if this fills a gap; O(1) bypass on fresh in-order
        // packets (`key > holes_max_key` can never exist in `holes`!).
        if !self.holes.is_empty() {
            let key = self.unwrap_rcv_seq(seq);
            if key <= self.holes_max_key {
                if let Some(h) = self.take_hole(key) {
                    if fec_recovered {
                        let s = &mut self.rcv_ring[idx];
                        s.hole_detected_us = h.detected_us;
                        if h.naks_sent == 0 && !h.is_outage {
                            if self.observed_reorder_us > 0 {
                                // Defer crediting loss until reorder_wait elapses so an
                                // in-flight reordered original arriving right after FEC
                                // never inflates the loss estimate.
                                s.fec_credit_pending = true;
                                let confirm_at = h
                                    .detected_us
                                    .saturating_add(self.reorder_wait_us().max(2_000));
                                if self.pending_fec_losses.len() < self.rcv_ring.len() {
                                    self.pending_fec_losses.push_back((confirm_at, seq));
                                }
                            } else {
                                s.fec_loss_confirmed = true;
                                self.win_net_lost += 1;
                            }
                        }
                    } else if retransmitted {
                        // First-NAK retransmission yields an exact receiver-side RTT sample.
                        if h.naks_sent == 1 {
                            let s = now_us.saturating_sub(h.last_nak_us);
                            if (50..5_000_000).contains(&s) {
                                self.rtt.update(s);
                            }
                        }
                    } else {
                        // Reordered original arrival, NOT a loss!
                        self.note_reordered_original(
                            now_us,
                            h.detected_us,
                            h.naks_sent > 0 && !h.is_outage,
                        );
                    }
                }
            }
        }
        // Two-bucket sliding decay: keep the live 1-second peak while jitter is
        // actively reordering packets, and decay 3/4 per second back to 0 once
        // the path stabilizes.
        if self.observed_reorder_us > 0
            && now_us.saturating_sub(self.last_reorder_decay_us) >= 1_000_000
        {
            self.observed_reorder_us =
                ((self.observed_reorder_us * 3) / 4).max(self.recent_reorder_max_us);
            self.recent_reorder_max_us = 0;
            if self.observed_reorder_us < 200 {
                self.observed_reorder_us = 0;
            }
            self.last_reorder_decay_us = now_us;
        }

        // Detect newly created gaps when advancing highest seen.
        if seq_lt(self.rcv_highest, seq) {
            let expected_next = self.rcv_highest.wrapping_add(1);
            if seq != expected_next {
                let gap = seq.wrapping_sub(expected_next);
                let deadline = self.repair_deadline_us(meta.timestamp_us);
                self.record_loss_gap(now_us, expected_next, gap, deadline, Some(meta));
            } else {
                self.record_loss_stats(now_us, 1, 0);
            }
            if self.cfg.unordered_delivery {
                self.note_newest_source(seq, meta);
            }
            self.rcv_highest = seq;
            if self.tail_armed && !seq_lt(self.rcv_highest, self.expected_tail_seq) {
                self.tail_armed = false;
                self.tail_deadline_us = u64::MAX;
            }
        }

        self.advance_contig();
        true
    }

    /// Moves an empty receive window so that the packet `next` has a place in
    /// it. Ordered delivery continues with `next`. Unordered delivery keeps the
    /// newest missing packets before `next`, because a repair can still bring
    /// them.
    fn restart_window_near(&mut self, next: u32) {
        let mut first = next;
        if self.cfg.unordered_delivery {
            let unseen = self.rcv_highest.wrapping_add(1);
            first = next.wrapping_sub(self.rcv_ring.len() as u32 / 2 - 1);
            if seq_lt(first, unseen) {
                first = unseen;
            }
        }
        self.restart_window(first);
    }

    /// Moves an empty receive window to `seq` and gives up all packets before it.
    fn restart_window(&mut self, seq: u32) {
        if self.cfg.unordered_delivery {
            for (key, hole) in std::mem::take(&mut self.holes) {
                self.report_given_up(self.seq_of(key), (hole.end - key + 1) as u32);
            }
            let unseen = self.rcv_highest.wrapping_add(1);
            self.report_given_up(unseen, seq.wrapping_sub(unseen));
            self.holes_expiry_us = i64::MAX;
        } else {
            self.stats.pkts_dropped += u64::from(seq.wrapping_sub(self.rcv_start));
        }
        self.holes.clear();
        self.holes_max_key = 0;
        self.holes_min_due_us = u64::MAX;
        self.holes_due_dirty = false;
        self.nak_copies.clear();
        self.pending_fec_losses.clear();
        self.fec_dec.clear();
        self.tail_armed = false;
        self.rcv_start = seq;
        self.rcv_reclaim_seq = seq;
        self.rcv_contig = seq;
        self.rcv_highest = seq.wrapping_sub(1);
        self.rcv_unwrap_base_seq = seq;
        self.rcv_unwrap_base_u64 = 1u64 << 32;
        // A later jump can return to old sequence numbers. A slot that still
        // holds one would show a packet without a payload.
        self.rcv_ring.fill(RcvSlot::empty());
        self.rcv_slab.clear_all();
        self.fb_pending_immediate = true;
    }

    /// Advances the contiguous ACK point.
    #[inline]
    fn advance_contig(&mut self) {
        while {
            let s = &self.rcv_ring[(self.rcv_contig as usize) & self.rcv_mask];
            s.occupied && s.seq == self.rcv_contig
        } {
            self.rcv_contig = self.rcv_contig.wrapping_add(1);
        }
    }

    fn note_newest_source(&mut self, seq: u32, meta: SourceMeta) {
        let single = meta.frag_count == 1;
        if let Some(p) = self.newest_source {
            if single && p.single && seq == p.seq.wrapping_add(1) {
                let gap = meta.timestamp_us.wrapping_sub(p.timestamp_us);
                // After a longer interval, a denser stream can start. An even
                // interval would make its missing packets too old.
                self.send_interval.add(gap, self.cfg.latency_us / 4);
            }
        }
        self.newest_source = Some(NewestSource {
            seq,
            timestamp_us: meta.timestamp_us,
            rest: u32::from(meta.frag_count - 1 - meta.frag_idx),
            single,
        });
    }

    /// Estimates when the sender sent `count` missing packets from `first` on.
    /// `next` is the packet that ended the gap, and `next_ts` its send time.
    ///
    /// Each part holds a packet count, the age of its first packet relative to
    /// `next_ts`, and the interval between its packets. Fragments have the
    /// send time of their frame. Single-packet frames of a dense stream have
    /// even intervals. With several streams, the last packets can have the same
    /// send time as `next`. Where the send time is unknown, the estimate is
    /// `next_ts`, which is the latest possible time.
    fn missing_send_times(&self, first: u32, count: u32, next: SourceMeta) -> [(u32, i64, i64); 3] {
        let Some(p) = self.newest_source else {
            return [(count, 0, 0), (0, 0, 0), (0, 0, 0)];
        };
        let span = next.timestamp_us.wrapping_sub(p.timestamp_us);
        let span = if span > u32::MAX / 2 { 0 } else { span };
        let known = first.wrapping_sub(p.seq).wrapping_sub(1);
        let tail = p.rest.saturating_sub(known).min(count);
        let rest = count - tail;
        let is_single = p.single && next.frag_count == 1;
        let (step, together) = match self.send_interval.get().filter(|_| is_single) {
            Some((interval, longest)) => {
                let even = i64::from(span) / (i64::from(known) + i64::from(count) + 1);
                // A longer average shows a pause. The missing packets then
                // belong to the start of the new part.
                let step = if even > interval * 2 { interval } else { even };
                let same = (longest - interval + step / 2).checked_div(step);
                (step, same.unwrap_or(0) as u32)
            }
            None => (0, 0),
        };
        let whole = rest.saturating_sub(u32::from(next.frag_idx).max(together));
        [
            (tail, i64::from(span), 0),
            (whole, i64::from(whole) * step, step),
            (rest - whole, 0, 0),
        ]
    }

    #[inline]
    fn unwrap_rcv_seq(&mut self, seq: u32) -> u64 {
        let delta = seq.wrapping_sub(self.rcv_unwrap_base_seq) as i32 as i64;
        let out = (self.rcv_unwrap_base_u64 as i64 + delta) as u64;
        if delta > 65_536 {
            self.rcv_unwrap_base_seq = seq;
            self.rcv_unwrap_base_u64 = out;
        }
        out
    }

    #[inline]
    fn reorder_wait_us(&self) -> u64 {
        if self.observed_reorder_us > 0 {
            let max_wait = (self.cfg.latency_us / 4).min(28_000);
            let rtt_jit = (self.rtt.rttvar_us() as u64).saturating_mul(3).min(20_000);
            ((self.observed_reorder_us * 5) / 4 + 1_000)
                .max(rtt_jit)
                .min(max_wait)
        } else {
            0
        }
    }

    /// Repair deadline of a packet with sender timestamp `ts32`.
    #[inline]
    fn repair_deadline_us(&self, ts32: u32) -> i64 {
        let timed =
            !self.cfg.unordered_delivery && self.cfg.delivery_mode != DeliveryMode::Immediate;
        self.playout.repair_deadline_us(ts32, timed)
    }

    /// Records missing packets. `next` is the packet that showed the gap, and
    /// `deadline` is the repair deadline at its send time.
    fn record_loss_gap(
        &mut self,
        now_us: u64,
        first_missing: u32,
        count: u32,
        deadline: i64,
        next: Option<SourceMeta>,
    ) {
        let count = count.min(self.rcv_ring.len() as u32);
        // A single contiguous outage exceeding the FEC sliding window cannot be
        // healed by proactive RLNC (only ARQ can heal a multi-10ms blackout).
        // Excluding blackout gaps from the proactive-FEC loss estimator avoids
        // blasting 100%+ wasted FEC after brief outages on otherwise clean links.
        let outage_thresh = (self.cfg.fec_window as u32).max(48);
        let is_outage = count > outage_thresh;
        if is_outage {
            self.record_loss_stats(now_us, 1, 0);
        } else {
            // Only increment expected here; `win_net_lost` is credited when a hole
            // is confirmed lost (first NAK sent, FEC-recovered, or expired),
            // keeping loss rate 0% on jitter/reordering-only links!
            self.record_loss_stats(now_us, count + 1, 0);
            if self.observed_reorder_us < 1_000 && count <= 16 {
                // EWMA burst length (8.8 fixed point, bounded to realistic bursts).
                let burst_sample = count * 256;
                self.rcv_burst_fp8 = ((self.rcv_burst_fp8 as u32 * 7 + burst_sample) / 8) as u16;
            }
        }

        // When proactive sliding-window FEC is actively arriving, hold the
        // initial NAK for a brief grace window so in-band repair symbols can
        // heal the hole at 0 RTT without sending a premature NAK!
        // Likewise, if real packet reordering has been observed (e.g. Set E
        // jitter paths), hold the first NAK by 1.5x observed reorder delay.
        let proactive_active = self.last_proactive_repair_us > 0
            && now_us.saturating_sub(self.last_proactive_repair_us) < 100_000;
        let reorder_wait = self.reorder_wait_us();
        let fec_wait = if proactive_active {
            let srtt = self.rtt.srtt_us() as u64;
            let rttvar = self.rtt.rttvar_us() as u64;
            let arq_slack = (deadline - now_us as i64) - (srtt as i64 + 2 * rttvar as i64 + 6_000);
            let gap = self.proactive_repair_gap_us;
            if self.cfg.delivery_mode == DeliveryMode::Immediate || self.cfg.unordered_delivery {
                // Immediate mode: wait just long enough for the next in-flight
                // proactive repair (sub-ms for 4K video, ~6-8 ms for 1 ms audio)
                // so FEC misses trigger ARQ as fast as possible!
                let want = (gap * 2).clamp(600, 8_000);
                if arq_slack > 0 {
                    want.min(arq_slack as u64)
                } else {
                    want.min(3_500)
                }
            } else if arq_slack > 0 {
                // TSBPD mode: waiting for in-band FEC costs 0 playout latency
                // as long as >1 RTT remains for ARQ fallback.
                let want = (gap * 3 / 2).clamp(3_000, 8_000);
                want.min(arq_slack as u64)
            } else {
                (srtt / 12).clamp(1_500, 3_500)
            }
        } else {
            0
        };
        let hold_us = reorder_wait.max(fec_wait);
        let first_nak_at = now_us + hold_us;
        let first_key = self.unwrap_rcv_seq(first_missing);
        // Ordered delivery holds later packets, so one deadline covers the gap.
        let parts = match next {
            Some(next) if self.cfg.unordered_delivery => {
                self.missing_send_times(first_missing, count, next)
            }
            _ => [(count, 0, 0), (0, 0, 0), (0, 0, 0)],
        };
        let mut key = first_key;
        for (len, age, step) in parts {
            // The sender accepts at most 2048 sequences per NAK range.
            for i in (0..len).step_by(2048) {
                let end_k = key + u64::from((i + 2048).min(len) - 1);
                if end_k > self.holes_max_key {
                    self.holes_max_key = end_k;
                }
                let deadline_us = deadline - age + i64::from(i) * step;
                self.holes_expiry_us = self.holes_expiry_us.min(deadline_us);
                self.holes.insert(
                    key + u64::from(i),
                    Hole {
                        end: end_k,
                        detected_us: now_us,
                        last_nak_us: first_nak_at,
                        deadline_us,
                        deadline_step_us: step,
                        naks_sent: 0,
                        is_outage,
                    },
                );
            }
            key += u64::from(len);
        }
        if hold_us == 0 {
            self.fb_pending_immediate = true;
        }
        self.holes_due_dirty = true;
    }

    #[inline]
    fn record_loss_stats(&mut self, now_us: u64, expected_inc: u32, lost_inc: i32) {
        self.win_expected += expected_inc;
        self.win_net_lost += lost_inc;
        let net_lost = self.win_net_lost.max(0) as u32;

        // Fast cold-start reaction on the first confirmed loss (only when no
        // packet reordering has been seen and the window isn't brand-new).
        if self.rcv_loss_ppm == 0
            && net_lost > 0
            && self.observed_reorder_us == 0
            && self.win_false_lost == 0
            && ((self.win_expected >= 32 && now_us.saturating_sub(self.win_start_us) >= 1_500)
                || (net_lost >= 2
                    && self.win_expected >= 16
                    && now_us.saturating_sub(self.win_start_us) >= 3_000))
        {
            let sample =
                (net_lost as u64 * 1_000_000 / self.win_expected as u64).min(1_000_000) as u32;
            self.rcv_loss_ppm = sample.max(5_000);
            self.clean_windows = 0;
            self.fb_pending_immediate = true;
        }

        // Use 256-packet windows whenever loss or bursty behavior is present
        // (low binomial variance so 2% GE-4 inter-burst gaps and 20-35% loss
        // links never dip below capacity), and 128-packet windows when cleanly
        // settled for fast ramp-down.
        let bursty = self.rcv_burst_fp8 >= 448;
        let win_target = if self.observed_reorder_us > 0 || net_lost > 0 || bursty {
            256
        } else {
            128
        };
        let min_win_us = if self.observed_reorder_us > 0 {
            self.reorder_wait_us().max(8_000)
        } else {
            0
        };
        if self.win_expected >= win_target && now_us.saturating_sub(self.win_start_us) >= min_win_us
        {
            let sample =
                (net_lost as u64 * 1_000_000 / self.win_expected as u64).min(1_000_000) as u32;
            if sample > 0 {
                self.clean_windows = 0;
                // Fast-attack (1/2) when loss rises, gentle-decay (7/8) while
                // loss remains active so random binomial dips never starve FEC.
                self.rcv_loss_ppm = if sample > self.rcv_loss_ppm {
                    ((self.rcv_loss_ppm as u64 + sample as u64) / 2) as u32
                } else {
                    ((self.rcv_loss_ppm as u64 * 7 + sample as u64) / 8) as u32
                };
            } else {
                // Keep decay gentle (7/8) for the first 3 clean windows (or 5
                // on bursty GE channels where inter-burst gaps span 200-600 pkts)
                // so sparse loss never under-protects, then accelerate ramp-down
                // so clean links shed overhead to 0.00% within ~1 second!
                self.clean_windows = self.clean_windows.saturating_add(1);
                let hold = if bursty { 5u16 } else { 3u16 };
                self.rcv_loss_ppm = if self.clean_windows <= hold {
                    ((self.rcv_loss_ppm as u64 * 7) / 8) as u32
                } else if self.clean_windows <= hold + 2 {
                    ((self.rcv_loss_ppm as u64 * 3) / 4) as u32
                } else if self.clean_windows <= hold + 4 {
                    self.rcv_loss_ppm / 2
                } else {
                    let v = self.rcv_loss_ppm / 4;
                    if v < 1_500 {
                        0
                    } else {
                        v
                    }
                };
                if self.rcv_burst_fp8 > 256 && self.clean_windows >= hold {
                    if self.clean_windows >= hold + 3 {
                        self.rcv_burst_fp8 = ((self.rcv_burst_fp8 as u32 * 3 + 256) / 4) as u16;
                    } else {
                        self.rcv_burst_fp8 = ((self.rcv_burst_fp8 as u32 * 7 + 256) / 8) as u16;
                    }
                }
            }
            // Carry any excess negative undo credit (from late reordered originals)
            // across at most one window boundary so premature spikes self-cancel.
            self.win_net_lost = self.win_net_lost.min(0).max(-(win_target as i32));
            self.win_expected = 0;
            self.win_false_lost = 0;
            self.win_start_us = now_us;
        }
    }

    fn on_feedback(&mut self, now_us: u64, common: CommonHeader, dgram: &mut [u8]) -> bool {
        let plen = common.payload_len as usize;
        let tag_len = if self.cfg.crypto.is_some() {
            AEAD_TAG_LEN
        } else {
            0
        };
        if COMMON_HDR_LEN + plen + tag_len > dgram.len() {
            return false;
        }
        if let Some(crypto) = &self.cfg.crypto {
            let mut aad = [0u8; COMMON_HDR_LEN];
            aad.copy_from_slice(&dgram[..COMMON_HDR_LEN]);
            let mut tag = [0u8; AEAD_TAG_LEN];
            tag.copy_from_slice(
                &dgram[COMMON_HDR_LEN + plen..COMMON_HDR_LEN + plen + AEAD_TAG_LEN],
            );
            if !crypto.decrypt_in_place(
                self.cfg.local_conn_id,
                common.seq,
                PacketType::Feedback as u8,
                &aad,
                &mut dgram[COMMON_HDR_LEN..COMMON_HDR_LEN + plen],
                &tag,
            ) {
                return false;
            }
        }
        let Some(fb) = Feedback::decode(&dgram[COMMON_HDR_LEN..COMMON_HDR_LEN + plen]) else {
            return false;
        };
        self.stats.feedback_recv += 1;
        if is_new(&mut self.newest_feedback, common.seq) {
            self.stats.last_authenticated_rx_us = Some(now_us);
            self.newest_rx = true;
        }

        // Karn-clean wire RTT measurement using the sender's exact wire
        // departure timestamp for the echoed non-retransmitted sequence!
        let echo_seq = fb.echo_ts_us;
        let slot = &self.snd_ring[(echo_seq as usize) & self.snd_mask];
        if slot.occupied && slot.seq == echo_seq && slot.rexmits == 0 && slot.last_tx_us > 0 {
            let raw_rtt = now_us.saturating_sub(slot.last_tx_us);
            if raw_rtt < 10_000_000 {
                let sample = raw_rtt.saturating_sub(fb.echo_delay_us as u64);
                if sample >= 50 {
                    self.rtt.update(sample);
                    self.paths.update_rtt(common.path_id, sample);
                    if self.last_rtt_sync_us == 0
                        || now_us.saturating_sub(self.last_rtt_sync_us) >= 200_000
                    {
                        self.queue_rtt_sync(now_us);
                    }
                }
            }
        }
        self.peer_loss_ppm = fb.loss_ppm;
        self.peer_burst_fp8 = fb.burst_fp8;
        self.paths.update_loss(common.path_id, fb.loss_ppm);

        // Advance sender ring floor (`snd_first`) up to `fb.ack_seq`.
        while seq_lt(self.snd_first, fb.ack_seq) && self.snd_first != self.snd_next_new {
            let idx = (self.snd_first as usize) & self.snd_mask;
            if self.snd_ring[idx].occupied {
                self.snd_ring[idx].occupied = false;
                self.snd_slab.release(idx);
            }
            self.snd_first = self.snd_first.wrapping_add(1);
        }
        if self.snd_first == self.snd_next_new {
            self.snd_tail_open = false;
        }
        if !fb.naks.is_empty() {
            // Peer already noticed the gap; postpone tail probe by one RTT.
            self.snd_tail_last_us = now_us;
        }

        // Process NAK ranges with 0.85*RTT holdoff: strictly above 0.55*RTT
        // NAK #2 (so successful NAK #1 absorbs both `nak_copy` and NAK #2 with
        // 0 duplicates), yet strictly below `2*iv - pacer_lag` (so NAK #3 after
        // a dropped rexmit #1 is ALWAYS honored on the first try!).
        let srtt_h = self.rtt.srtt_for_holdoff() as u64;
        let holdoff = ((srtt_h * 17) / 20)
            .min(srtt_h.saturating_sub(3_000))
            .max(500);
        let srtt = self.rtt.srtt_us() as u64;
        let late_limit = self.cfg.latency_us + srtt / 4 + self.rtt.rttvar_us() as u64 + 2_000;
        let tight = self.cfg.latency_us <= srtt * 2 + 5_000;
        let last_chance_round = (srtt * 3 / 2 + 5_000) as i64;
        let burst_parity_round = (srtt * 2 + 15_000) as i64;
        let copy_gap = (srtt / 16).clamp(1_000, 5_000);

        // Collect all eligible missing sequences across NAK ranges so nearby
        // isolated losses within 64 packets coalesce into one Coded ARQ group!
        let mut all_eligible = std::mem::take(&mut self.eligible_scratch);
        all_eligible.clear();
        for &(lo, hi) in &fb.naks {
            let span = hi.wrapping_sub(lo).wrapping_add(1);
            if span == 0 || span > 2048 {
                continue;
            }
            for off in 0..span {
                let seq = lo.wrapping_add(off);
                if seq_lt(seq, self.snd_first) || !seq_lt(seq, self.snd_next_new) {
                    continue;
                }
                let s = &self.snd_ring[(seq as usize) & self.snd_mask];
                if !s.occupied || s.seq != seq || s.rexmit_queued {
                    continue;
                }
                // First request always served; subsequent obey aligned holdoff.
                if s.rexmits > 0 && now_us.saturating_sub(s.last_tx_us) <= holdoff {
                    continue;
                }
                if now_us.saturating_sub(s.origin_us) > late_limit {
                    continue;
                }
                let slack = (s.origin_us + self.cfg.latency_us) as i64 - now_us as i64;
                let (prio, _) = Priority::from_flags(s.meta.flags);
                let repeat = s.rexmits > 0;
                all_eligible.push((seq, prio, repeat, slack));
            }
        }

        // Partition eligible sequences into tight groups (contiguous or <= 2-pkt
        // gap, matching repeat status, up to 16 pkts within 32-pkt span) so a
        // coded repair never spans across dozens of unrelated packets that might
        // contain unreported losses!
        let mut idx = 0usize;
        while idx < all_eligible.len() {
            let grp_start_seq = all_eligible[idx].0;
            let grp_repeat = all_eligible[idx].2;
            let mut end = idx + 1;
            while end < all_eligible.len() && end - idx < 16 {
                let s = all_eligible[end].0;
                let prev = all_eligible[end - 1].0;
                if all_eligible[end].2 == grp_repeat
                    && seq_lt(prev, s)
                    && s.wrapping_sub(prev) <= 3
                    && s.wrapping_sub(grp_start_seq) < 32
                {
                    end += 1;
                } else {
                    break;
                }
            }
            let group = &all_eligible[idx..end];
            idx = end;

            let k = group.len();
            let min_slack = group.iter().map(|e| e.3).min().unwrap_or(i64::MAX);
            let last_chance = min_slack < last_chance_round;
            let top_prio = group.iter().map(|e| e.1).max().unwrap_or(Priority::Ref);
            let win_base = group[0].0;
            let win_end = group[k - 1].0;
            let win_span = win_end.wrapping_sub(win_base).wrapping_add(1);

            if (2..=16).contains(&k) && win_span <= 32 && self.cfg.fec_mode != FecMode::Off {
                let win_len = win_span as u16;
                if grp_repeat && (last_chance || tight) && win_span as usize <= k + 4 {
                    // Repeat NAK at tight/last-chance on a contiguous burst: emit
                    // `k + extra` fresh coded symbols that combine linearly with any
                    // partial proactive or reactive FEC pivots already held by the receiver!
                    let extra = if self.peer_loss_ppm >= 35_000 && (last_chance || k >= 3) {
                        2
                    } else {
                        1
                    };
                    let n_syms = k + extra;
                    for i in 0..n_syms {
                        if self.snd_reactive_repairs.len() >= MAX_PENDING_REPAIRS {
                            break;
                        }
                        let seed = self.next_seed();
                        let due = if i >= k && min_slack > copy_gap as i64 {
                            now_us + copy_gap * (i - k + 1) as u64
                        } else {
                            now_us
                        };
                        self.snd_reactive_repairs.push_back(PendingRepair {
                            due_us: due,
                            win_base,
                            win_len,
                            seed,
                            reactive: true,
                            priority: top_prio,
                        });
                    }
                    for &(seq, _, _, _) in group {
                        let s = &mut self.snd_ring[(seq as usize) & self.snd_mask];
                        s.last_tx_us = now_us;
                        s.rexmits = s.rexmits.saturating_add(1);
                    }
                } else {
                    // First NAK (or slightly sparser group): SYSTEMATIC CODED ARQ!
                    // Send `k` direct retransmissions (0 GF CPU, instant per-packet
                    // delivery, partial recovery) + time-spaced MDS GF(256) parity!
                    for &(seq, prio, _, _) in group {
                        let s = &mut self.snd_ring[(seq as usize) & self.snd_mask];
                        s.last_tx_us = now_us;
                        s.rexmit_queued = true;
                        self.snd_rexmit.push_back((now_us, seq, prio));
                    }
                    let bursty = self.peer_burst_fp8 >= 448; // >= 1.75 mean burst
                    let want_parity = (last_chance && (tight || grp_repeat))
                        || (self.peer_loss_ppm >= 30_000 && min_slack < burst_parity_round)
                        || (bursty && k >= 3 && min_slack < burst_parity_round);
                    if want_parity {
                        let parities =
                            if last_chance && bursty && self.peer_burst_fp8 >= 1024 && k >= 4 {
                                // Heavy burst channel (mean burst >= 4, e.g. GE-4/GE-8)
                                // on a last-chance recovery: add time-spaced MDS parities
                                // sized to survive a secondary burst hitting the rexmits.
                                ((self.peer_burst_fp8 as usize) / 256).clamp(2, 5).min(k)
                            } else if (last_chance && self.peer_loss_ppm >= 150_000 && k >= 3)
                                || (bursty && k >= 4 && self.peer_loss_ppm >= 30_000)
                                || (last_chance && grp_repeat && k >= 3)
                            {
                                2
                            } else {
                                1
                            };
                        for i in 0..parities {
                            if self.snd_reactive_repairs.len() >= MAX_PENDING_REPAIRS {
                                break;
                            }
                            let seed = self.next_seed();
                            let due = if min_slack > copy_gap as i64 {
                                now_us + copy_gap * (i + 1) as u64
                            } else {
                                now_us
                            };
                            self.snd_reactive_repairs.push_back(PendingRepair {
                                due_us: due,
                                win_base,
                                win_len,
                                seed,
                                reactive: true,
                                priority: top_prio,
                            });
                        }
                    }
                }
            } else {
                // Direct retransmission for isolated single packet (zero GF cost!).
                for &(seq, prio, repeat, slack) in group {
                    let s = &mut self.snd_ring[(seq as usize) & self.snd_mask];
                    s.last_tx_us = now_us;
                    s.rexmit_queued = true;
                    self.snd_rexmit.push_back((now_us, seq, prio));
                    if slack < last_chance_round && (repeat || tight) {
                        let due = if slack > copy_gap as i64 {
                            now_us + copy_gap
                        } else {
                            now_us
                        };
                        self.snd_copies.push_back((due, seq, prio));
                        // On a final-chance retry under >=3.5% loss (~0.25% of
                        // packets at 5% loss), a 2nd time-spaced backup copy
                        // cuts drop probability from p^2 to p^3 (20x at 5% loss)
                        // for ~0.2% total overhead!
                        if repeat && self.peer_loss_ppm >= 35_000 {
                            let due2 = if slack > (copy_gap * 2) as i64 {
                                now_us + copy_gap * 2
                            } else {
                                due
                            };
                            self.snd_copies.push_back((due2, seq, prio));
                        }
                    }
                }
            }
        }
        all_eligible.clear();
        self.eligible_scratch = all_eligible;
        true
    }

    // =========================================================================
    // TIMERS & FEEDBACK GENERATION
    // =========================================================================

    /// Runs periodic timers due at `now_us` (tail-loss detection, redundant
    /// sub-holdoff NAK copies, per-hole re-NAKs, periodic feedback, expiry).
    pub fn on_timer(&mut self, now_us: u64) {
        // 0. Sync sender-measured RTT to receiver via 16-byte PathProbe.
        if self.rtt_sync_pending && self.rtt.is_measured() && self.cfg.peer_conn_id != 0 {
            self.queue_rtt_sync(now_us);
        }

        // 1. Instant frame-tail loss detection!
        if self.tail_armed && now_us >= self.tail_deadline_us && self.rcv_init {
            self.tail_armed = false;
            self.tail_deadline_us = u64::MAX;
            if seq_lt(self.rcv_highest, self.expected_tail_seq) {
                let first_miss = self.rcv_highest.wrapping_add(1);
                if self.cfg.unordered_delivery {
                    // A fragment count can be wrong. A packet after the window
                    // has no slot.
                    let end = self.rcv_start.wrapping_add(self.rcv_mask as u32);
                    if seq_lt(end, self.expected_tail_seq) {
                        self.expected_tail_seq = end;
                    }
                }
                let count = self
                    .expected_tail_seq
                    .wrapping_sub(first_miss)
                    .wrapping_add(1);
                let ref_ts = self.rcv_ring[(self.rcv_highest as usize) & self.rcv_mask]
                    .meta
                    .timestamp_us;
                let deadline = self.repair_deadline_us(ref_ts);
                // Large tails may still be in flight. Defer declaring them until playout.
                if count > 16 && (now_us as i64) < deadline {
                    self.tail_armed = true;
                    self.tail_deadline_us = deadline as u64;
                } else if count as usize <= self.rcv_ring.len() {
                    if count <= 16 {
                        self.stats.tail_naks_triggered += u64::from(count);
                    }
                    self.record_loss_gap(now_us, first_miss, count, deadline, None);
                    self.rcv_highest = self.expected_tail_seq;
                }
            }
        }

        self.flush_pending_fec_losses(now_us);
        self.expire_head(now_us);
        if self.lost_tail_open && now_us >= self.linger_until_us {
            self.lost_tail_open = false;
            if let Some(first) = self.lost_tail {
                self.report_given_up(first, self.peer_end_seq.wrapping_sub(first));
            }
        }

        // 3. Flush due sub-holdoff redundant NAK copies.
        if self
            .nak_copies
            .front()
            .is_some_and(|&(due, _)| due <= now_us)
        {
            self.flush_nak_copies(now_us);
        }

        // 4. Periodic feedback & per-hole re-NAK check.
        let need_periodic_fb = self.feedback_due() && now_us >= self.next_fb_us;
        let need_renak = self.has_due_renak(now_us);
        if self.fb_pending_immediate || need_renak || need_periodic_fb {
            self.emit_feedback(now_us, self.fb_pending_immediate || need_renak);
        }
        if !self.holes.is_empty() {
            self.refresh_hole_due_cache(now_us);
        }
    }

    // Preserve feedback between video frames and across a lost ACK.
    // A new source or tail probe restarts feedback after a quiet spell.
    #[inline]
    fn feedback_due(&self) -> bool {
        self.rcv_init
            && (self.fb_pkts_since != 0
                || !self.holes.is_empty()
                || self.next_fb_us.saturating_sub(self.last_insert_us) <= 5 * FEEDBACK_INTERVAL_US)
    }

    #[inline]
    fn renak_interval_us(&self) -> u64 {
        let srtt = self.rtt.srtt_for_renack() as u64;
        let rttvar = self.rtt.rttvar_us() as u64;
        // Half-RTT cadence (`iv = 0.5*srtt + 2*rttvar + margin`):
        // - Lost NAK #1 healed by NAK #2 in ~0.55*RTT (when s.rexmits == 0).
        // - Successful NAK #1 absorbs NAK #2 under 0.85*RTT holdoff (0 duplicates).
        // - Successful rexmit #1 closes hole at ~1.0*RTT + pacer_lag (< 2*iv).
        // - Lost rexmit #1 triggers NAK #3 at `2*iv > holdoff`, delivering
        //   rexmit #2 comfortably inside 2.5*RTT even on short 30ms RTT links.
        let margin = (srtt / 20).clamp(500, 2_500);
        (srtt / 2 + 2 * rttvar + margin).max(MIN_RENAK_US)
    }

    #[inline]
    fn hole_due_us(&self, start: u64, h: &Hole, iv: u64) -> u64 {
        if h.naks_sent == 0 {
            let rw = self.reorder_wait_us();
            if rw > 0 {
                h.last_nak_us.max(h.detected_us.saturating_add(rw))
            } else {
                h.last_nak_us
            }
        } else {
            let left = (h.deadline_at(start, h.end) - h.last_nak_us as i64).max(0) as u64;
            let srtt = self.rtt.srtt_us() as u64;
            // On tight budgets (e.g. 1.5x RTT), `left / 3` can exceed remaining
            // actionable slack `left - srtt`, preventing NAK #2 from ever firing
            // before the hopeless cutoff when NAK #1 is lost to a reverse burst!
            // Capping by `slack / 2` fires rescue NAK #2 inside the actionable
            // window (absorbed at 0% media overhead by sender 0.85*RTT holdoff
            // whenever NAK #1 succeeded!).
            let slack = left.saturating_sub(srtt);
            let tight_cap = if self.cfg.latency_us <= srtt * 2 + 5_000 && slack > MIN_RENAK_US {
                (slack / 2).max(MIN_RENAK_US)
            } else {
                u64::MAX
            };
            let capped_iv = iv.min((left / 3).max(MIN_RENAK_US)).min(tight_cap);
            h.last_nak_us.saturating_add(capped_iv)
        }
    }

    fn refresh_hole_due_cache(&mut self, now_us: u64) {
        if self.holes.is_empty() {
            self.holes_min_due_us = u64::MAX;
            self.holes_due_dirty = false;
            return;
        }
        let iv = self.renak_interval_us();
        let min_rtt = self.rtt.min_rtt_us() as i64;
        let rw = self.reorder_wait_us();
        if !self.holes_due_dirty
            && self.holes_due_iv == iv
            && self.holes_due_min_rtt == min_rtt
            && self.holes_due_rw == rw
            && now_us < self.holes_min_due_us
        {
            return;
        }
        let mut best = u64::MAX;
        for (&k, h) in &self.holes {
            let due = self.hole_due_us(k, h, iv);
            if now_us.max(due) as i64 + min_rtt <= h.deadline_at(k, h.end) && due < best {
                best = due;
            }
        }
        self.holes_min_due_us = best;
        self.holes_due_iv = iv;
        self.holes_due_min_rtt = min_rtt;
        self.holes_due_rw = rw;
        self.holes_due_dirty = false;
    }

    fn has_due_renak(&mut self, now_us: u64) -> bool {
        if self.holes.is_empty() {
            return false;
        }
        self.refresh_hole_due_cache(now_us);
        now_us >= self.holes_min_due_us
    }

    fn flush_nak_copies(&mut self, now_us: u64) {
        let mut ranges = std::mem::take(&mut self.naks_scratch);
        ranges.clear();
        while let Some(&(due, seq)) = self.nak_copies.front() {
            if due > now_us {
                break;
            }
            self.nak_copies.pop_front();
            let k = self.unwrap_rcv_seq(seq);
            if !self
                .holes
                .range(..=k)
                .next_back()
                .is_some_and(|(_, h)| k <= h.end)
            {
                continue; // Already recovered by FEC or first NAK!
            }
            if let Some(last) = ranges.last_mut() {
                if last.1.wrapping_add(1) == seq && seq.wrapping_sub(last.0) < 2048 {
                    last.1 = seq;
                    continue;
                }
            }
            if ranges.len() == MAX_FEEDBACK_NAKS {
                self.queue_feedback_packet(now_us, &ranges);
                ranges.clear();
            }
            ranges.push((seq, seq));
        }
        if !ranges.is_empty() {
            self.queue_feedback_packet(now_us, &ranges);
            ranges.clear();
        }
        self.naks_scratch = ranges;
    }

    fn emit_feedback(&mut self, now_us: u64, include_naks: bool) {
        self.fb_pending_immediate = false;
        self.fb_pkts_since = 0;
        self.next_fb_us = now_us + FEEDBACK_INTERVAL_US;

        if include_naks && !self.holes.is_empty() {
            let iv = self.renak_interval_us();
            let srtt = self.rtt.srtt_us() as u64;
            let min_rtt = self.rtt.min_rtt_us() as i64;
            let tight_copy = self.cfg.latency_us <= srtt * 3 + 10_000;
            let copy_gap = (srtt / 20).clamp(1_000, 5_000).min((srtt / 2).max(200));

            // Pack up to 4 Feedback datagrams if > MAX_FEEDBACK_NAKS (64) isolated
            // holes are simultaneously due (e.g. 324 Mbit/s 4K @ 1-5% loss!), and
            // NEVER mutate a hole that didn't fit into a packet!
            let mut naks = std::mem::take(&mut self.naks_scratch);
            let rw = self.reorder_wait_us();
            let tight_budget = self.cfg.latency_us <= srtt * 2 + 5_000;
            let mut sent_any = false;
            for _pkt in 0..4 {
                naks.clear();
                for (&k, h) in self.holes.iter_mut() {
                    let deadline = h.deadline_at(k, h.end);
                    if now_us as i64 + min_rtt > deadline {
                        continue; // Hopeless: cannot arrive before TSBPD playout.
                    }
                    let due_at = if h.naks_sent == 0 {
                        if rw > 0 {
                            h.last_nak_us.max(h.detected_us.saturating_add(rw))
                        } else {
                            h.last_nak_us
                        }
                    } else {
                        let left = (deadline - h.last_nak_us as i64).max(0) as u64;
                        let slack = left.saturating_sub(srtt);
                        let tight_cap = if tight_budget && slack > MIN_RENAK_US {
                            (slack / 2).max(MIN_RENAK_US)
                        } else {
                            u64::MAX
                        };
                        h.last_nak_us
                            .saturating_add(iv.min((left / 3).max(MIN_RENAK_US)).min(tight_cap))
                    };
                    if now_us < due_at {
                        continue;
                    }
                    if naks.len() == MAX_FEEDBACK_NAKS {
                        break;
                    }
                    if h.naks_sent == 0 && !h.is_outage {
                        self.win_net_lost += (h.end - k + 1) as i32;
                    }
                    // Request only the packets that can still arrive in time.
                    let from = h.first_due_from(k, now_us as i64 + min_rtt);
                    let seq = self
                        .rcv_unwrap_base_seq
                        .wrapping_add((from.wrapping_sub(self.rcv_unwrap_base_u64)) as u32);
                    let count = (h.end - from + 1) as u32;
                    h.last_nak_us = now_us;
                    h.naks_sent = h.naks_sent.saturating_add(1);
                    if tight_copy {
                        let copies = if (h.naks_sent >= 2 && self.rcv_loss_ppm >= 35_000)
                            || (self.rcv_burst_fp8 >= 768 && self.rcv_loss_ppm >= 20_000)
                        {
                            2u64
                        } else {
                            1u64
                        };
                        for c in 1..=copies {
                            for i in
                                0..count.min(256u32.saturating_sub(self.nak_copies.len() as u32))
                            {
                                self.nak_copies
                                    .push_back((now_us + copy_gap * c, seq.wrapping_add(i)));
                            }
                        }
                    }
                    naks.push((seq, seq.wrapping_add(count - 1)));
                }
                if naks.is_empty() {
                    break;
                }
                let full = naks.len() >= MAX_FEEDBACK_NAKS;
                self.queue_feedback_packet(now_us, &naks);
                sent_any = true;
                if !full {
                    break;
                }
            }
            naks.clear();
            self.naks_scratch = naks;
            if sent_any {
                self.holes_due_dirty = true;
                return;
            }
        }

        self.queue_feedback_packet(now_us, &[]);
    }

    /// Queues one feedback packet for an idle session. It carries no media.
    ///
    /// The packet passes the authentication of the peer. It proves that this
    /// endpoint is alive and has the session keys, and the peer learns the
    /// current address from it. A peer needs no support for it, because it is
    /// a normal feedback packet.
    ///
    /// The call has no effect while eight control packets wait.
    pub fn queue_keepalive(&mut self, now_us: u64) {
        if self.ctrl_queue.len() < 8 {
            self.emit_feedback(now_us, self.fb_pending_immediate);
        }
    }

    fn queue_feedback_packet(&mut self, now_us: u64, naks: &[(u32, u32)]) {
        // Build 64-bit SACK bitmap for `rcv_contig + 1 ..= rcv_contig + 64`
        // (skipping the 64-slot ring scan entirely on contiguous clean reception).
        let mut sack = 0u64;
        if self.rcv_init && seq_lt(self.rcv_contig, self.rcv_highest.wrapping_add(1)) {
            for bit in 0..64u32 {
                let seq = self.rcv_contig.wrapping_add(1 + bit);
                let s = &self.rcv_ring[(seq as usize) & self.rcv_mask];
                if s.occupied && !s.dropped && s.seq == seq {
                    sack |= 1u64 << bit;
                }
            }
        }
        let used = self
            .rcv_highest
            .wrapping_add(1)
            .wrapping_sub(self.rcv_start) as usize;
        let avail = self
            .rcv_ring
            .len()
            .saturating_sub(used)
            .min(u16::MAX as usize) as u16;

        let mut buf = self
            .ctrl_spare
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(512));
        let tag_len = if self.cfg.crypto.is_some() {
            AEAD_TAG_LEN
        } else {
            0
        };
        buf.resize(COMMON_HDR_LEN + 28 + MAX_FEEDBACK_NAKS * 8 + tag_len, 0);
        let Some(body_len) = Feedback::encode_parts(
            self.rcv_contig,
            self.last_echo_ts_us,
            if self.rcv_init {
                now_us
                    .saturating_sub(self.last_echo_rx_us)
                    .min(u32::MAX as u64) as u32
            } else {
                // Nothing to echo. This delay gives the peer no RTT sample.
                u32::MAX
            },
            sack,
            self.rcv_loss_ppm,
            self.rcv_burst_fp8,
            avail,
            naks,
            &mut buf[COMMON_HDR_LEN..],
        ) else {
            return;
        };
        let wire_len = COMMON_HDR_LEN + body_len + tag_len;
        buf.truncate(wire_len);

        let fseq = self.fb_seq;
        self.fb_seq = fseq.wrapping_add(1);
        let hdr = CommonHeader {
            pkt_type: PacketType::Feedback,
            flags: 0,
            path_id: self.last_rx_path,
            payload_len: body_len as u16,
            conn_id: self.cfg.peer_conn_id,
            seq: fseq,
            timestamp_us: now_us as u32,
        };
        hdr.encode(&mut buf);

        if let Some(crypto) = &self.cfg.crypto {
            let mut aad = [0u8; COMMON_HDR_LEN];
            aad.copy_from_slice(&buf[..COMMON_HDR_LEN]);
            let tag = crypto.encrypt_in_place(
                self.cfg.peer_conn_id,
                fseq,
                PacketType::Feedback as u8,
                &aad,
                &mut buf[COMMON_HDR_LEN..COMMON_HDR_LEN + body_len],
            );
            buf[COMMON_HDR_LEN + body_len..wire_len].copy_from_slice(&tag);
        }

        self.stats.feedback_sent += 1;
        self.ctrl_queue.push_back((self.last_rx_path, buf));
    }

    fn queue_rtt_sync(&mut self, now_us: u64) {
        self.rtt_sync_pending = false;
        self.last_rtt_sync_us = now_us;
        let mut buf = self
            .ctrl_spare
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(64));
        buf.resize(COMMON_HDR_LEN, 0);
        let hdr = CommonHeader {
            pkt_type: PacketType::PathProbe,
            flags: 0,
            path_id: 0,
            payload_len: 0,
            conn_id: self.cfg.peer_conn_id,
            seq: self.rtt.srtt_us(),
            timestamp_us: self.rtt.rttvar_us(),
        };
        hdr.encode(&mut buf);
        self.ctrl_queue.push_back((0, buf));
    }

    // =========================================================================
    // ZERO-COPY RECEIVER DELIVERY
    // =========================================================================

    // A missing final fragment has no successor to drive delivery. Expire
    // from the same deadline used by next_timeout_us, including terminal gaps.
    fn expire_head(&mut self, now_us: u64) {
        if self.holes.is_empty() {
            return;
        }
        if self.cfg.unordered_delivery {
            self.give_up_expired(now_us);
            return;
        }
        let mut advanced = false;
        while let Some((&first, h)) = self.holes.first_key_value() {
            if h.deadline_us > now_us as i64 {
                break;
            }
            let seq = self
                .rcv_unwrap_base_seq
                .wrapping_add((first.wrapping_sub(self.rcv_unwrap_base_u64)) as u32);
            if seq != self.rcv_start {
                break;
            }
            let count = (h.end - first + 1) as u32;
            if h.naks_sent == 0 && !h.is_outage {
                self.win_net_lost += count as i32;
            }
            self.stats.pkts_dropped += u64::from(count);
            self.rcv_start = self.rcv_start.wrapping_add(count);
            self.holes.pop_first();
            advanced = true;
        }
        if advanced {
            self.holes_due_dirty = true;
            // Acknowledge expired gaps even if media has stopped arriving.
            self.fb_pkts_since = self.fb_pkts_since.max(1);
            self.rcv_contig = self.rcv_start;
            self.advance_contig();
            self.fec_dec
                .evict_before(self.rcv_start.wrapping_sub(self.fec_keep_back() as u32));
            self.reclaim_rcv_chunks();
        }
    }

    #[inline]
    fn seq_of(&self, key: u64) -> u32 {
        self.rcv_unwrap_base_seq
            .wrapping_add(key.wrapping_sub(self.rcv_unwrap_base_u64) as u32)
    }

    fn report_given_up(&mut self, first: u32, count: u32) {
        if count == 0 {
            return;
        }
        self.stats.pkts_dropped += u64::from(count);
        if !self.cfg.unordered_delivery {
            return;
        }
        let last = first.wrapping_add(count - 1);
        match self.given_up.back_mut() {
            Some(r) if r.last.wrapping_add(1) == first => r.last = last,
            _ => {
                if self.given_up.len() == MAX_GIVEN_UP_RANGES {
                    self.given_up.pop_front();
                }
                self.given_up.push_back(SeqRange { first, last });
            }
        }
    }

    /// Unordered delivery: closes each missing packet whose deadline passed.
    /// Every range in `holes` lies in the receive window.
    fn give_up_expired(&mut self, now_us: u64) {
        let now = now_us as i64;
        if now < self.holes_expiry_us {
            return;
        }
        let mut expired = std::mem::take(&mut self.expired_scratch);
        self.holes_expiry_us = i64::MAX;
        for (&key, h) in &self.holes {
            let open = h.first_due_from(key, now + 1);
            if open > key {
                expired.push((key, open));
            }
            if open <= h.end {
                self.holes_expiry_us = self.holes_expiry_us.min(h.deadline_at(key, open));
            }
        }
        let any = !expired.is_empty();
        for (key, open) in expired.drain(..) {
            let Some(h) = self.holes.remove(&key) else {
                continue;
            };
            if open <= h.end {
                let deadline_us = h.deadline_at(key, open);
                self.holes.insert(open, Hole { deadline_us, ..h });
            }
            let (first, count) = (self.seq_of(key), (open - key) as u32);
            if h.naks_sent == 0 && !h.is_outage {
                self.win_net_lost += count as i32;
            }
            for i in 0..count {
                let seq = first.wrapping_add(i);
                let idx = (seq as usize) & self.rcv_mask;
                debug_assert!(seq.wrapping_sub(self.rcv_start) as usize <= self.rcv_mask);
                if self.rcv_ring[idx].has_payload {
                    self.rcv_slab.release(idx);
                }
                self.rcv_ring[idx] = RcvSlot {
                    occupied: true,
                    dropped: true,
                    done: true,
                    seq,
                    ..RcvSlot::empty()
                };
            }
            self.report_given_up(first, count);
        }
        self.expired_scratch = expired;
        if any {
            self.holes_due_dirty = true;
            // Acknowledge expired gaps even if media has stopped arriving.
            self.fb_pkts_since = self.fb_pkts_since.max(1);
            self.advance_contig();
            self.advance_past_done();
        }
    }

    /// Unordered delivery: moves the window start past completed packets.
    fn advance_past_done(&mut self) {
        let from = self.rcv_start;
        loop {
            let s = &self.rcv_ring[(self.rcv_start as usize) & self.rcv_mask];
            if !(s.occupied && s.done && s.seq == self.rcv_start) {
                break;
            }
            self.rcv_start = self.rcv_start.wrapping_add(1);
        }
        if self.rcv_start != from {
            if seq_lt(self.rcv_contig, self.rcv_start) {
                self.rcv_contig = self.rcv_start;
            }
            self.fec_dec
                .evict_before(self.rcv_start.wrapping_sub(self.fec_keep_back() as u32));
            self.reclaim_rcv_chunks();
        }
    }

    #[inline]
    fn is_immediate_now(&self) -> bool {
        match self.cfg.delivery_mode {
            DeliveryMode::Immediate => true,
            DeliveryMode::Tsbpd => false,
            DeliveryMode::Auto => {
                let loss = self.rcv_loss_ppm.max(self.peer_loss_ppm);
                let jitter_ok = !self.rtt.is_measured()
                    || self.rtt.rttvar_us() <= (self.rtt.srtt_us() / 4).max(5_000);
                loss < 1_000 && jitter_ok && self.holes.is_empty()
            }
        }
    }

    /// Borrows the next deliverable media packet directly from the receive
    /// ring without copying (dropping expired holes past TSBPD playout).
    ///
    /// With [`SessionConfig::unordered_delivery`], each accepted packet is
    /// deliverable at once.
    pub fn recv_packet_with<R>(
        &mut self,
        now_us: u64,
        f: impl FnOnce(DeliveredPacket, &[u8]) -> R,
    ) -> Option<R> {
        if !self.rcv_init {
            return None;
        }
        self.flush_pending_fec_losses(now_us);
        self.expire_head(now_us);
        let unordered = self.cfg.unordered_delivery;
        let head = if unordered {
            *self.arrivals.front()?
        } else {
            self.rcv_start
        };
        let idx = (head as usize) & self.rcv_mask;
        let head_present = {
            let s = &self.rcv_ring[idx];
            s.occupied && s.seq == head && !s.dropped
        };
        if head_present {
            let immediate = unordered || self.is_immediate_now();
            let s = &self.rcv_ring[idx];
            let due = self.playout.delivery_time_us(s.meta.timestamp_us);
            if !immediate && (now_us as i64) < due {
                return None;
            }
            let (prio, _) = Priority::from_flags(s.meta.flags);
            let plen = s.data_len as usize;
            let info = DeliveredPacket {
                conn_id: self.cfg.local_conn_id,
                seq: s.seq,
                frame_id: s.meta.frame_id,
                frag_idx: s.meta.frag_idx,
                frag_count: s.meta.frag_count,
                priority: prio,
                len: plen,
                sender_ts_us: s.meta.timestamp_us,
                delivery_us: due,
                recovered_by_fec: s.fec_recovered,
                retransmitted: s.retransmitted,
            };
            let ret = f(info, self.rcv_slab.slice(idx, plen));
            self.buffered -= 1;
            if unordered {
                self.arrivals.pop_front();
                self.rcv_ring[idx].done = true;
                self.advance_past_done();
                return Some(ret);
            }
            // Keep `s.occupied = true` and `s.seq` intact in the circular ring so
            // sliding-window RLNC repairs spanning across `rcv_start` can still
            // subtract already-delivered packets in O(1)! Payload chunks past
            // `fec_keep_back + 64` are recycled back to `rcv_slab.pool`.
            self.rcv_start = self.rcv_start.wrapping_add(1);
            if seq_lt(self.rcv_contig, self.rcv_start) {
                self.rcv_contig = self.rcv_start;
            }
            self.fec_dec
                .evict_before(self.rcv_start.wrapping_sub(self.fec_keep_back() as u32));
            self.reclaim_rcv_chunks();
            return Some(ret);
        }

        None
    }

    /// Next wake-up timestamp (µs) needed by timers, pacer, or TSBPD delivery.
    pub fn next_timeout_us(&self, now_us: u64) -> Option<u64> {
        let mut t: Option<u64> = None;
        let mut min = |v: u64| t = Some(t.map_or(v, |cur| cur.min(v)));

        if self.cfg.unordered_delivery && self.buffered > 0 {
            return Some(now_us);
        }
        if self.is_immediate_now() && self.buffered > 0 {
            let head = &self.rcv_ring[self.rcv_start as usize & self.rcv_mask];
            if head.occupied && head.seq == self.rcv_start && !head.dropped {
                return Some(now_us);
            }
        }
        if !self.ctrl_queue.is_empty() || self.fb_pending_immediate {
            return Some(now_us);
        }
        if !self.duplicate.1.is_empty() {
            min(self.pacer.earliest_send_us(now_us));
        }
        // Urgent repairs / rexmits wake at earliest pacer slot (no quantum delay).
        if !self.snd_reactive_repairs.is_empty() {
            if let Some(r) = self.snd_reactive_repairs.iter().min_by_key(|r| r.due_us) {
                min(self.pacer.earliest_send_us(now_us).max(r.due_us));
            }
        }
        if let Some(&(due, _, _)) = self.snd_rexmit.front() {
            min(self.pacer.earliest_send_us(now_us).max(due));
        }
        if let Some(&(due, _, _)) = self.snd_copies.front() {
            min(self.pacer.earliest_send_us(now_us).max(due));
        }
        if let Some(r) = self.snd_proactive_repairs.front() {
            min(self.pacer.next_send_us(now_us).max(r.due_us));
        }
        if self.snd_next_new != self.snd_next_seq {
            min(self.pacer.next_send_us(now_us));
        } else if let Some(due) = self.snd_tail_probe_due_us() {
            min(self.pacer.earliest_send_us(now_us).max(due));
        }
        if let Some(p) = self.pending_close {
            let unsent = self.snd_next_new != self.snd_next_seq;
            min(if unsent { p.flush_by_us } else { p.due_us });
        } else if self.closed.is_some() && !self.is_close_complete(now_us) {
            for t in [self.linger_until_us, self.report_until_us()] {
                if now_us < t {
                    min(t);
                    break;
                }
            }
        }
        if self.tail_armed {
            min(self.tail_deadline_us);
        }
        if let Some(&(due, _)) = self.nak_copies.front() {
            min(due);
        }
        if self.rcv_init {
            if self.feedback_due() {
                min(self.next_fb_us);
            }
            if !self.holes.is_empty() {
                let iv = self.renak_interval_us();
                let min_rtt = self.rtt.min_rtt_us() as i64;
                let rw = self.reorder_wait_us();
                if !self.holes_due_dirty
                    && self.holes_due_iv == iv
                    && self.holes_due_min_rtt == min_rtt
                    && self.holes_due_rw == rw
                    && now_us < self.holes_min_due_us
                {
                    if self.holes_min_due_us < u64::MAX {
                        min(self.holes_min_due_us);
                    }
                } else {
                    for (&k, h) in &self.holes {
                        let due = self.hole_due_us(k, h, iv);
                        if now_us.max(due) as i64 + min_rtt <= h.deadline_at(k, h.end) {
                            min(due);
                        }
                    }
                }
            }
            // Next delivery deadline (immediate when head is ready in Immediate mode).
            let idx = (self.rcv_start as usize) & self.rcv_mask;
            let s = &self.rcv_ring[idx];
            if self.cfg.unordered_delivery {
                if !self.holes.is_empty() {
                    min(self.holes_expiry_us.max(0) as u64);
                }
            } else if s.occupied && !s.dropped && s.seq == self.rcv_start {
                min(self.playout.delivery_time_us(s.meta.timestamp_us).max(0) as u64);
            } else if let Some(h) = self.holes.values().next() {
                min(h.deadline_us.max(0) as u64);
            }
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mesh_repair_rate_never_falls_as_loss_rises() {
        let mut s = Session::new(SessionConfig {
            ring_slots: 64,
            ..SessionConfig::mesh_video(100_000)
        });
        for burst in [256, 512, u16::MAX] {
            s.peer_burst_fp8 = burst;
            let mut last = 0;
            for p in [
                0, 999, 1_000, 99_999, 100_000, 100_001, 110_000, 150_000, 200_000, 450_000,
                650_000, 1_000_000,
            ] {
                s.peer_loss_ppm = p;
                let next = s.target_proactive_fec_ppm(Priority::Ref);
                assert!(
                    (last..=1_600_000).contains(&next),
                    "burst {burst}, loss {p}, {last} to {next}"
                );
                last = next;
            }
        }
    }

    #[test]
    fn delayed_coded_retry_trims_across_wrap_and_rejects_missing_sources() {
        let mut s = Session::new(SessionConfig {
            ring_slots: 64,
            max_bw_bps: 0,
            ..SessionConfig::mesh_video(100_000)
        });
        let base = u32::MAX - 1;
        s.snd_first = base;
        s.snd_next_new = base;
        s.snd_next_seq = base;
        let mut buf = [0; MAX_DATAGRAM_LEN];
        for i in 0..5 {
            s.send_unit(10, i, 0, 1, Priority::Ref, &vec![i as u8; 50 + i as usize])
                .unwrap();
            s.poll_transmit(10, &mut buf).unwrap();
        }
        let job = PendingRepair {
            win_base: base,
            win_len: 5,
            seed: 123,
            reactive: true,
            priority: Priority::Ref,
            due_us: 11,
        };
        s.snd_first = 0;
        let (_, n) = s.emit_repair(100, job, &mut buf).unwrap();
        let h =
            RepairHeader::decode_with_common(CommonHeader::decode(&buf[..n]).unwrap(), &buf[..n])
                .unwrap();
        assert_eq!((h.win_base, h.win_len, h.is_reactive()), (0, 3, true));
        s.snd_ring[1].occupied = false;
        assert!(s.emit_repair(101, job, &mut buf).is_none());
        s.snd_first = 3;
        assert!(s.emit_repair(102, job, &mut buf).is_none());
    }
}
