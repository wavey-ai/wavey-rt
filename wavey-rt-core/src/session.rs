//! Sans-I/O `wavey-rt` session uniting:
//! - Frame-native media fragmentation & reassembly with priority (`Audio > Idr > Ref > NonRef`)
//! - Instant frame-tail loss detection via `frag_count` (eliminates SRT's 41.7 ms tail blind spot)
//! - Closed-loop Adaptive Sliding-Window Convolutional RLNC FEC + Coded ARQ
//! - Redundant sub-holdoff NAKs + asymmetric RTT readouts + 1-second min-delay crystal drift
//! - AES-128-GCM with preconfigured directional keys
//! - Native Connection-ID multipath bonding & zero-copy `recv_with` delivery

use crate::crypto::{SessionCrypto, AEAD_TAG_LEN};
use crate::fec::{
    encode_repair, seq_lt, FecDecoder, SourceMeta, MAX_PAYLOAD_LEN, MAX_SYMBOL_LEN, META_PREFIX_LEN,
};
use crate::pacer::{Pacer, DEFAULT_QUANTUM_US};
use crate::payload::SharedPayload;
use crate::path::{PathManager, PathPolicy};
use crate::rtt::{PlayoutClock, RttEstimator};
use crate::wire::{
    CommonHeader, Feedback, PacketType, Priority, RepairHeader, SourceHeader, COMMON_HDR_LEN,
    DEFAULT_MTU_PAYLOAD, MAX_FEEDBACK_NAKS, MEDIA_HDR_LEN,
};
use std::collections::VecDeque;
use std::ops::Range;

/// Default ring buffer slots (power of 2; holds ~680 ms at 160 Mbit/s or ~1.35 s at 80 Mbit/s).
pub const DEFAULT_RING_SLOTS: usize = 16_384;
/// Cache-line-aligned per-slot slab stride (>= MAX_PAYLOAD_LEN = 1456).
const SLOT_STRIDE: usize = 1472;
/// Slots per span of the send ring (`64 * 1472 = 94,208` payload bytes).
const CHUNK_SHIFT: usize = 6;
const CHUNK_SLOTS: usize = 1 << CHUNK_SHIFT;
const CHUNK_MASK: usize = CHUNK_SLOTS - 1;
const CHUNK_BYTES: usize = CHUNK_SLOTS * SLOT_STRIDE;
/// Packets kept behind the receive window beyond the FEC window.
const RCV_KEEP_EXTRA: usize = 64;

/// Maximum datagram size produced by [`Session::poll_transmit`].
pub const MAX_DATAGRAM_LEN: usize = MEDIA_HDR_LEN + MAX_SYMBOL_LEN + AEAD_TAG_LEN;
/// Full feedback cadence (µs).
const FEEDBACK_INTERVAL_US: u64 = 10_000;
/// An RTT echo for a packet last transmitted this long ago (µs) or longer is
/// not a sample.
const ECHO_MAX_RTT_US: u64 = 10_000_000;
/// Shortest time (µs) age reclaim keeps an unacknowledged packet after its
/// last transmission; see `Session::reclaim_send_by_age`.
const SND_MIN_KEEP_US: u64 = 500_000;
/// Control buffers `warm_up` parks: one feedback burst is at most 4 datagrams.
const WARM_CTRL_BUFS: usize = 4;
/// Capacity of a control buffer: the largest feedback datagram
/// (header + 28 fixed + 64 NAK ranges + AEAD tag), so it never regrows.
const CTRL_BUF_CAP: usize = COMMON_HDR_LEN + 28 + MAX_FEEDBACK_NAKS * 8 + AEAD_TAG_LEN;
/// Fast feedback every N packets received.
const FAST_FEEDBACK_PKTS: u32 = 64;
/// Frame tail grace period before declaring trailing fragments missing (µs).
const TAIL_GRACE_US: u64 = 4_000;
/// A reported loss below this counts as none.
const NO_LOSS_PPM: u32 = 1_000;
/// Minimum re-NAK interval (µs).
const MIN_RENAK_US: u64 = 4_000;
/// Maximum pending proactive/reactive repairs queued.
const MAX_PENDING_REPAIRS: usize = 512;
/// Largest feedback datagram: header, fixed body, every NAK range, AEAD tag.
const MAX_FEEDBACK_DGRAM_LEN: usize = COMMON_HDR_LEN + 28 + MAX_FEEDBACK_NAKS * 8 + AEAD_TAG_LEN;
/// Simultaneous holes [`Session::prealloc_rx`] makes room for.
const PREALLOC_HOLES: usize = 64;
/// FEC loss credits a receiver has room for from the start.
const WARM_CREDITS: usize = 14;
/// FEC loss credits [`Session::prealloc_rx`] makes room for.
const PREALLOC_CREDITS: usize = 224;
/// Packets [`Session::prealloc_rx`] takes storage for.
const PREALLOC_RCV_PACKETS: usize = 256;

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
    /// Optional established AES-128-GCM session crypto (`None` = cleartext).
    pub crypto: Option<SessionCrypto>,
    /// How much work and memory the peer may take. The defaults suit every
    /// preset.
    pub limits: SessionLimits,
    /// When a receiver reports to the sender. Ends that only send ignore it.
    /// The default is [`FeedbackMode::Steady`], because a session does not
    /// know which end it is. Whoever receives from a server with many
    /// receivers sets [`FeedbackMode::OnChange`] here; `wavey-rt`'s
    /// `ClientConfig` and `MeshRelay` do so by themselves.
    pub feedback: FeedbackMode,
    /// Where the proactive repairs of a frame go, and how soon a receiver
    /// asks for what they did not mend.
    pub repair_timing: RepairTiming,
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
            crypto: None,
            limits: SessionLimits::default(),
            feedback: FeedbackMode::default(),
            repair_timing: RepairTiming::default(),
        }
    }
}

impl SessionConfig {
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
}

/// One sender ring slot: 32 bytes, two per cache line (was 48).
///
/// The payload bytes live either in the session's private chunk (`run == 0`,
/// the copying API) or in a caller-owned [`SharedPayload`] described by a
/// [`SharedRun`] (`run != 0`). Occupancy is not stored here: it is one bit per slot in [`SndRing::occ`], so
/// a cumulative ACK clears whole 64-slot words without touching the slots.
/// The fields the wire needs that used to be stored twice are derived:
/// `payload_len == len()`, `timestamp_us == origin_us as u32`, and the old
/// `rexmits` counter was only ever compared with zero, so it is one bit.
#[derive(Clone, Copy)]
#[repr(C)]
struct SndSlot {
    origin_us: u64,
    last_tx_us: u64,
    seq: u32,
    frame_id: u32,
    frag_idx: u16,
    frag_count: u16,
    /// `data_len << 5 | named << 4 | priority << 2 | rexmit_queued << 1 |
    /// rexmitted` (`data_len <= MAX_PAYLOAD_LEN = 1456` fits the 11 high
    /// bits).
    bits: u16,
    /// `0`: payload is in the private chunk. Otherwise `1 +` the cyclic tag of
    /// the [`SharedRun`] that holds it (see [`SndRing::run_pos`]).
    run: u16,
}

const _: () = assert!(std::mem::size_of::<SndSlot>() == 32);
const _: () = assert!(MAX_PAYLOAD_LEN < (1 << 11));

impl SndSlot {
    const EMPTY: Self = Self {
        origin_us: 0,
        last_tx_us: 0,
        seq: 0,
        frame_id: 0,
        frag_idx: 0,
        frag_count: 0,
        bits: 0,
        run: 0,
    };
    const REXMITTED: u16 = 1;
    const REXMIT_QUEUED: u16 = 2;
    const NAMED: u16 = 16;

    /// A freshly queued, never transmitted source packet.
    #[inline]
    fn fresh(
        seq: u32,
        now_us: u64,
        frame_id: u32,
        frag_idx: u16,
        frag_count: u16,
        len: usize,
        priority: Priority,
    ) -> Self {
        Self {
            origin_us: now_us,
            last_tx_us: 0,
            seq,
            frame_id,
            frag_idx,
            frag_count,
            bits: ((len as u16) << 5) | ((priority as u16) << 2),
            run: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        (self.bits >> 5) as usize
    }

    #[inline]
    fn priority(&self) -> Priority {
        Priority::from_bits((self.bits >> 2) as u8)
    }

    /// At least one retransmission (direct or coded) has covered this packet.
    #[inline]
    fn rexmitted(&self) -> bool {
        self.bits & Self::REXMITTED != 0
    }

    #[inline]
    fn mark_rexmitted(&mut self) {
        self.bits |= Self::REXMITTED;
    }

    #[inline]
    fn rexmit_queued(&self) -> bool {
        self.bits & Self::REXMIT_QUEUED != 0
    }

    #[inline]
    fn set_rexmit_queued(&mut self, queued: bool) {
        self.bits = (self.bits & !Self::REXMIT_QUEUED) | ((queued as u16) << 1);
    }

    /// The Feedback in hand names the packet, which is not queued, and gets
    /// it. After the second time it counts as queued, so a third gets
    /// nothing.
    #[inline]
    fn name(&mut self) {
        self.bits |= match self.bits & Self::NAMED {
            0 => Self::NAMED,
            _ => Self::REXMIT_QUEUED,
        };
    }

    /// The first answer to it takes the marks of [`name`](Self::name) away.
    #[inline]
    fn answer(&mut self) {
        if self.bits & Self::NAMED != 0 {
            self.bits &= !(Self::NAMED | Self::REXMIT_QUEUED);
        }
    }

    /// The coded-metadata view of this packet (what `SourceData` headers and
    /// RLNC prefixes carry). `flags` is `priority.to_flags(false)`.
    #[inline]
    fn meta(&self) -> SourceMeta {
        SourceMeta {
            payload_len: self.len() as u16,
            frame_id: self.frame_id,
            frag_idx: self.frag_idx,
            frag_count: self.frag_count,
            timestamp_us: self.origin_us as u32,
            flags: self.priority().to_flags(false),
        }
    }
}

mod credits;
mod rcv_slot;
mod rcv_store;
use credits::{Credit, Credits};
use rcv_slot::Slot;
use rcv_store::RcvStore;
#[cfg(test)]
mod rx_tests;

type SlotBlock = [SndSlot; CHUNK_SLOTS];
type DataChunk = [u8; CHUNK_BYTES];

/// Recycled slot blocks kept per session (2 KiB each).
const SND_BLOCK_POOL_MAX: usize = 8;
/// Recycled payload chunks kept per session (92 KiB each).
const SND_DATA_POOL_MAX: usize = 128;

/// Cyclic tag space for shared runs: a slot stores `tag + 1` in 16 bits.
const RUN_TAGS: u32 = u16::MAX as u32;
/// Most shared runs a session references at once. Beyond this (only reachable
/// with a ring of more than 65,536 slots filled one buffer per packet) shared
/// sends fall back to copying into the private chunk.
const MAX_SHARED_RUNS: usize = RUN_TAGS as usize - 1;

/// A run of consecutive sequence numbers whose payloads sit back to back in one
/// shared buffer: packet `first_seq + i` starts at `base + i * stride`. Every
/// packet but the last is exactly `stride` bytes, so a whole frame (or a batch
/// of equal-sized units) costs one handle clone, not one per packet.
struct SharedRun {
    buf: SharedPayload,
    base: usize,
    stride: u32,
    first_seq: u32,
    last_seq: u32,
    /// Every packet so far is exactly `stride` long (another may be appended).
    full: bool,
}

/// Last transmission times of packets that age reclaim released while an RTT
/// echo could still name them (see `Session::reclaim_send_by_age`).
///
/// Stored as runs of consecutive sequence numbers that left at the same
/// instant, 16 bytes a run: a burst flushed in one call is one entry. Empty,
/// and never allocated, unless a peer has stayed silent past the keep time.
struct EchoMemo {
    /// `(first_seq, packets, tx_us)`, ascending in sequence.
    runs: VecDeque<(u32, u32, u64)>,
}

impl EchoMemo {
    const fn new() -> Self {
        Self {
            runs: VecDeque::new(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// Packets remembered.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.runs.iter().map(|r| r.1 as usize).sum()
    }

    /// Records that `seq` last left at `tx_us`. Sequence numbers arrive in
    /// ascending order. Nothing `span` or more sequence numbers older than
    /// `seq` is kept: the ring could not have held both.
    fn push(&mut self, seq: u32, tx_us: u64, span: u32) {
        while let Some(&mut (first, ref mut n, _)) = self.runs.front_mut() {
            let behind = seq.wrapping_sub(first);
            if behind < span {
                break;
            }
            // Keep the part of the run that is still within `span` of `seq`.
            let drop = (behind - span + 1).min(*n);
            if drop < *n {
                *n -= drop;
                self.runs.front_mut().unwrap().0 = first.wrapping_add(drop);
                break;
            }
            self.runs.pop_front();
        }
        match self.runs.back_mut() {
            Some((first, n, tx)) if *tx == tx_us && first.wrapping_add(*n) == seq => *n += 1,
            _ => self.runs.push_back((seq, 1, tx_us)),
        }
    }

    /// When `seq` last left, if it is remembered.
    fn tx_us(&self, seq: u32) -> Option<u64> {
        let front = self.runs.front()?.0;
        let off = seq.wrapping_sub(front);
        // The last run that starts at or before `seq`.
        let after = self.runs.partition_point(|r| r.0.wrapping_sub(front) <= off);
        let &(first, n, tx_us) = self.runs.get(after.checked_sub(1)?)?;
        (seq.wrapping_sub(first) < n).then_some(tx_us)
    }

    /// Forgets every packet below `floor` (they have been acknowledged).
    fn drop_below(&mut self, floor: u32) {
        while let Some(&(first, n, _)) = self.runs.front() {
            if !seq_lt(first, floor) {
                break;
            }
            let acked = floor.wrapping_sub(first);
            if acked < n {
                let front = self.runs.front_mut().unwrap();
                front.0 = floor;
                front.1 = n - acked;
                break;
            }
            self.runs.pop_front();
        }
    }

    /// Forgets packets that left `max_age_us` or longer before `now_us`.
    fn expire(&mut self, now_us: u64, max_age_us: u64) {
        while self
            .runs
            .front()
            .is_some_and(|r| now_us.saturating_sub(r.2) >= max_age_us)
        {
            self.runs.pop_front();
        }
    }

    fn clear(&mut self) {
        self.runs.clear();
    }

    /// When the most recently remembered packet left.
    fn newest_tx_us(&self) -> Option<u64> {
        self.runs.back().map(|r| r.2)
    }
}

/// Storage for one 64-slot span of the send ring. Both halves are absent while
/// no slot of the span is occupied.
#[derive(Default)]
struct SndChunk {
    slots: Option<Box<SlotBlock>>,
    /// Private payload bytes (`SLOT_STRIDE` per slot); absent while every
    /// occupied slot of the span references a shared buffer.
    data: Option<Chunk>,
}

/// The sender's slot ring, chunked so memory follows the live window.
///
/// The ring used to be one flat `Vec<SndSlot>` of `ring_slots` entries that was
/// written in full at first use (393 KiB at 8,192 slots, 1.5 MiB at 32,768) and
/// stayed resident for the life of the session. Now the session holds a table
/// of one word of occupancy bits plus two pointers per 64 slots (3 KiB at
/// 8,192 slots), and 2 KiB slot blocks plus 92 KiB payload chunks exist only
/// for spans that hold unacknowledged packets. A span whose last packet is
/// acknowledged or reclaimed returns both to small per-session pools.
struct SndRing {
    /// One bit per slot; `occ[c] != 0` implies `chunks[c].slots.is_some()`.
    occ: Vec<u64>,
    chunks: Vec<SndChunk>,
    // Boxed on purpose: blocks move between the table and the pool by pointer.
    #[allow(clippy::vec_box)]
    block_pool: Vec<Box<SlotBlock>>,
    data_pool: Vec<Chunk>,
    /// The fewest of each parked at once since `release_send_memory` last
    /// looked at that, and when it does next: so many were not needed.
    block_least: u32,
    data_least: u32,
    trim_at_us: u64,
    /// Shared buffers referenced by live slots, in sequence order.
    runs: VecDeque<SharedRun>,
    /// Cyclic tag (`0..RUN_TAGS`) of `runs.front()`.
    run_front_tag: u16,
}

impl SndRing {
    const fn new() -> Self {
        Self {
            occ: Vec::new(),
            chunks: Vec::new(),
            block_pool: Vec::new(),
            data_pool: Vec::new(),
            block_least: 0,
            data_least: 0,
            trim_at_us: 0,
            runs: VecDeque::new(),
            run_front_tag: 0,
        }
    }

    #[cfg(test)]
    fn is_init(&self) -> bool {
        !self.occ.is_empty()
    }

    /// Builds the per-span tables for a ring of `slots` (a power of two >= 64).
    #[cold]
    fn init(&mut self, slots: usize) {
        let n_chunks = (slots >> CHUNK_SHIFT).max(1);
        self.occ = vec![0; n_chunks];
        self.chunks = Vec::with_capacity(n_chunks);
        self.chunks.resize_with(n_chunks, SndChunk::default);
    }

    #[cold]
    #[inline(never)]
    fn new_block() -> Box<SlotBlock> {
        Box::new([SndSlot::EMPTY; CHUNK_SLOTS])
    }

    /// Parks up to `max_chunks` payload chunks and the slot blocks a full
    /// block pool holds, so the first sends do not allocate. Both pool
    /// vectors get their final capacity here: taking storage back from a
    /// released span must not allocate either.
    fn prealloc(&mut self, max_chunks: usize) {
        let spans = self.chunks.len();
        self.data_pool
            .reserve(spans.min(SND_DATA_POOL_MAX).saturating_sub(self.data_pool.len()));
        while self.data_pool.len() < max_chunks.min(spans) {
            self.data_pool.push(Chunk::new());
        }
        self.block_pool
            .reserve(SND_BLOCK_POOL_MAX.saturating_sub(self.block_pool.len()));
        while self.block_pool.len() < SND_BLOCK_POOL_MAX.min(spans) {
            self.block_pool.push(Self::new_block());
        }
    }

    #[inline]
    fn occupied(&self, idx: usize) -> bool {
        self.occ
            .get(idx >> CHUNK_SHIFT)
            .is_some_and(|w| (w >> (idx & CHUNK_MASK)) & 1 != 0)
    }

    /// The slot at ring index `idx`, if it holds an unacknowledged packet.
    #[inline]
    fn get(&self, idx: usize) -> Option<&SndSlot> {
        if !self.occupied(idx) {
            return None;
        }
        let block = self.chunks[idx >> CHUNK_SHIFT].slots.as_deref()?;
        Some(&block[idx & CHUNK_MASK])
    }

    #[inline]
    fn get_mut(&mut self, idx: usize) -> Option<&mut SndSlot> {
        if !self.occupied(idx) {
            return None;
        }
        let block = self.chunks[idx >> CHUNK_SHIFT].slots.as_deref_mut()?;
        Some(&mut block[idx & CHUNK_MASK])
    }

    #[inline]
    fn prefetch_tables(&self, idx: usize) {
        let ci = idx >> CHUNK_SHIFT;
        prefetch(self.occ.as_ptr().wrapping_add(ci));
        prefetch(self.chunks.as_ptr().wrapping_add(ci));
    }

    #[inline]
    fn prefetch_packet(&self, idx: usize) {
        if let Some(chunk) = self.chunks.get(idx >> CHUNK_SHIFT) {
            if let Some(slots) = &chunk.slots {
                prefetch(&slots[idx & CHUNK_MASK]);
            }
            if let Some(data) = &chunk.data {
                let at = data.as_ptr().wrapping_add((idx & CHUNK_MASK) * SLOT_STRIDE);
                prefetch(at);
                prefetch(at.wrapping_add(64));
            }
        }
    }

    /// One parked in `pool`, or a new one.
    #[inline]
    fn take<T>(pool: &mut Vec<T>, least: &mut u32, new: impl FnOnce() -> T) -> T {
        let parked = pool.pop();
        *least = (*least).min(pool.len() as u32);
        parked.unwrap_or_else(new)
    }

    /// Stores `slot` at `idx` with its payload copied into the private chunk.
    #[inline]
    fn put_copy(&mut self, idx: usize, slot: SndSlot, payload: &[u8]) {
        let ci = idx >> CHUNK_SHIFT;
        let si = idx & CHUNK_MASK;
        let (blocks, block_least) = (&mut self.block_pool, &mut self.block_least);
        let (chunks, data_least) = (&mut self.data_pool, &mut self.data_least);
        let chunk = &mut self.chunks[ci];
        let data = chunk
            .data
            .get_or_insert_with(|| Self::take(chunks, data_least, Chunk::new));
        let off = si * SLOT_STRIDE;
        data[off..off + payload.len()].copy_from_slice(payload);
        let block = chunk
            .slots
            .get_or_insert_with(|| Self::take(blocks, block_least, Self::new_block));
        block[si] = slot;
        self.occ[ci] |= 1u64 << si;
    }

    /// Stores `slot` at `idx`; its payload stays in the shared run it names.
    #[inline]
    fn put_shared(&mut self, idx: usize, slot: SndSlot) {
        let ci = idx >> CHUNK_SHIFT;
        let si = idx & CHUNK_MASK;
        let (blocks, block_least) = (&mut self.block_pool, &mut self.block_least);
        let block = self.chunks[ci]
            .slots
            .get_or_insert_with(|| Self::take(blocks, block_least, Self::new_block));
        block[si] = slot;
        self.occ[ci] |= 1u64 << si;
    }

    /// The private payload bytes of the occupied slot at `idx`.
    #[inline]
    fn payload(&self, idx: usize, len: usize) -> Option<&[u8]> {
        let data = self.chunks.get(idx >> CHUNK_SHIFT)?.data.as_deref()?;
        let off = (idx & CHUNK_MASK) * SLOT_STRIDE;
        data.get(off..off + len)
    }

    /// The payload of the occupied slot at `idx`, wherever it lives. `run`,
    /// `seq` and `len` are that slot's fields.
    #[inline]
    fn payload_of(&self, idx: usize, run: u16, seq: u32, len: usize) -> Option<&[u8]> {
        if run == 0 {
            self.payload(idx, len)
        } else {
            self.shared_payload(run, seq, len)
        }
    }

    /// Position in `runs` of the run a slot's `run` field (`tag + 1`) names.
    #[inline]
    fn run_pos(&self, run: u16) -> usize {
        let tag = run as u32 - 1;
        let front = self.run_front_tag as u32;
        (if tag >= front {
            tag - front
        } else {
            tag + RUN_TAGS - front
        }) as usize
    }

    #[inline]
    fn shared_payload(&self, run: u16, seq: u32, len: usize) -> Option<&[u8]> {
        let r = self.runs.get(self.run_pos(run))?;
        let n = seq.wrapping_sub(r.first_seq);
        if n > r.last_seq.wrapping_sub(r.first_seq) {
            return None;
        }
        let off = r.base + n as usize * r.stride as usize;
        r.buf.as_slice().get(off..off + len)
    }

    /// The slot `run` value for a run pushed at the back of `runs` now.
    #[inline]
    fn back_run_field(&self, pos: usize) -> u16 {
        ((self.run_front_tag as u32 + pos as u32) % RUN_TAGS) as u16 + 1
    }

    /// Opens a run for `count >= 1` packets starting at `first_seq`, laid out
    /// `stride` bytes apart from `base` in `buf`. `None` when the run table is
    /// full (the caller then copies instead).
    #[inline]
    fn open_run(
        &mut self,
        buf: &SharedPayload,
        base: usize,
        stride: usize,
        first_seq: u32,
        count: u32,
        full: bool,
    ) -> Option<u16> {
        if self.runs.len() >= MAX_SHARED_RUNS {
            return None;
        }
        let field = self.back_run_field(self.runs.len());
        self.runs.push_back(SharedRun {
            buf: buf.clone(),
            base,
            stride: stride as u32,
            first_seq,
            last_seq: first_seq.wrapping_add(count - 1),
            full,
        });
        Some(field)
    }

    /// The run for one unit at `seq` holding `buf[start..start + len]`:
    /// extends the newest run when the unit continues it (same handle, next
    /// sequence, next offset, no longer than the stride), else opens a run.
    #[inline]
    fn run_for_unit(
        &mut self,
        seq: u32,
        buf: &SharedPayload,
        start: usize,
        len: usize,
    ) -> Option<u16> {
        if let Some(back) = self.runs.back_mut() {
            let n = seq.wrapping_sub(back.first_seq) as usize;
            if back.full
                && back.last_seq.wrapping_add(1) == seq
                && len <= back.stride as usize
                && start == back.base + n * back.stride as usize
                && SharedPayload::ptr_eq(&back.buf, buf)
            {
                back.last_seq = seq;
                back.full = len == back.stride as usize;
                return Some(self.back_run_field(self.runs.len() - 1));
            }
        }
        self.open_run(buf, start, len, seq, 1, true)
    }

    /// Drops the handles of runs wholly below the ring floor `snd_first`.
    #[inline]
    fn release_runs(&mut self, snd_first: u32) {
        while let Some(front) = self.runs.front() {
            if !seq_lt(front.last_seq, snd_first) {
                break;
            }
            self.runs.pop_front();
            self.run_front_tag = ((self.run_front_tag as u32 + 1) % RUN_TAGS) as u16;
        }
    }

    /// Returns a span's storage to the pools once its last slot is released.
    #[inline]
    fn recycle(&mut self, ci: usize) {
        let chunk = &mut self.chunks[ci];
        if let Some(block) = chunk.slots.take() {
            if self.block_pool.len() < SND_BLOCK_POOL_MAX {
                self.block_pool.push(block);
            }
        }
        if let Some(data) = chunk.data.take() {
            if self.data_pool.len() < SND_DATA_POOL_MAX {
                self.data_pool.push(data);
            }
        }
    }

    /// Releases the slot at `idx` (no-op when it is not occupied).
    #[inline]
    fn clear(&mut self, idx: usize) {
        let ci = idx >> CHUNK_SHIFT;
        let Some(&word) = self.occ.get(ci) else {
            return;
        };
        let bit = 1u64 << (idx & CHUNK_MASK);
        if word & bit != 0 {
            let left = word & !bit;
            self.occ[ci] = left;
            if left == 0 {
                self.recycle(ci);
            }
        }
    }

    /// Releases the `count` consecutive slots starting at ring index
    /// `first_idx` (wrapping at `mask + 1`): one word operation per 64 slots.
    #[inline]
    fn clear_range(&mut self, first_idx: usize, count: usize, mask: usize) {
        let mut idx = first_idx & mask;
        let mut left = count;
        while left > 0 {
            let ci = idx >> CHUNK_SHIFT;
            let si = idx & CHUNK_MASK;
            let n = (CHUNK_SLOTS - si).min(left);
            let bits = (u64::MAX >> (CHUNK_SLOTS - n)) << si;
            let word = self.occ[ci];
            if word & bits != 0 {
                let rest = word & !bits;
                self.occ[ci] = rest;
                if rest == 0 {
                    self.recycle(ci);
                }
            }
            idx = (idx + n) & mask;
            left -= n;
        }
    }
}

/// The offsets `off` in `0..span` for which sequence `lo + off` lies in the
/// send window `[snd_first, snd_first + in_window)`, as one ascending range.
///
/// Equivalent to testing `!seq_lt(seq, snd_first) && seq_lt(seq, snd_next_new)`
/// for every offset (`in_window` is at most the ring size, far below 2^31, and
/// `span` at most 2048, so the range meets the window in a single piece), but
/// the cost is the overlap, not the span: a feedback datagram can name 64
/// ranges of 2048 sequences that are nowhere near the window.
#[inline]
fn nak_offsets_in_window(lo: u32, span: u32, snd_first: u32, in_window: u32) -> Range<u32> {
    let ahead = lo.wrapping_sub(snd_first);
    if ahead < in_window {
        // The range starts inside the window.
        0..span.min(in_window - ahead)
    } else {
        // It starts before the floor (or beyond the window): skip to the floor.
        let skip = snd_first.wrapping_sub(lo);
        if skip >= span {
            0..0
        } else {
            skip..span.min(skip + in_window)
        }
    }
}

#[cfg(test)]
#[path = "session_tx_tests.rs"]
mod tx_tests;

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

mod holes;
use holes::{DueKeys, HoleTab};
mod guard;
use guard::{Budget, Kind, ReplayGuard};
pub use guard::{Arrival, SessionLimits};
mod change;
use change::{Doubt, Repeats};
mod report;
pub use report::FeedbackMode;
use report::Reported;
mod at_rest;
#[doc(hidden)]
pub use at_rest::Leftover;
mod chunk;
use chunk::Chunk;
#[doc(hidden)]
pub use chunk::mapped_chunks;
pub use chunk::release_spare_chunks;
mod frame_end;
use frame_end::HEAVY_LOSS_PPM;
pub use frame_end::RepairTiming;

/// Largest control datagram held in the session itself: a feedback without
/// NAK ranges (60 bytes sealed) or an RTT sync.
const SMALL_CTRL_LEN: usize = 62;

/// One small control datagram waiting to leave.
#[repr(C, align(64))]
struct SmallCtrl {
    /// 0: none.
    len: u8,
    path: u8,
    buf: [u8; SMALL_CTRL_LEN],
}

/// Hints the CPU to load the cache line at `p`, which need not be valid.
/// (For the engine crates; not a stable interface.)
#[doc(hidden)]
#[inline(always)]
pub fn prefetch<T>(p: *const T) {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
        // SAFETY: SSE is part of x86-64, and a prefetch reads nothing: it has
        // no effect on the program for any address.
        unsafe { _mm_prefetch::<_MM_HINT_T0>(p.cast()) };
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = p;
}

/// A [`SourceMeta`] and the retransmission flag in two registers.
///
/// Passed through memory, the fields are written one by one and read back in
/// wider pieces. Such a read waits until every earlier store has left the
/// store queue: the previous packets' payloads, on their way to cold pages.
#[derive(Clone, Copy)]
struct PackedMeta {
    /// Frame id, sender timestamp.
    ids: u64,
    /// Payload length, fragment index, fragment count, flags, retransmitted.
    shape: u64,
}

impl PackedMeta {
    #[inline(always)]
    fn new(m: SourceMeta, retransmitted: bool) -> Self {
        Self {
            ids: u64::from(m.frame_id) | u64::from(m.timestamp_us) << 32,
            shape: u64::from(m.payload_len)
                | u64::from(m.frag_idx) << 16
                | u64::from(m.frag_count) << 32
                | u64::from(m.flags) << 48
                | u64::from(retransmitted) << 56,
        }
    }

    #[inline(always)]
    fn unpack(self) -> (SourceMeta, bool) {
        let meta = SourceMeta {
            payload_len: self.shape as u16,
            frame_id: self.ids as u32,
            frag_idx: (self.shape >> 16) as u16,
            frag_count: (self.shape >> 32) as u16,
            timestamp_us: (self.ids >> 32) as u32,
            flags: (self.shape >> 48) as u8,
        };
        (meta, self.shape >> 56 != 0)
    }
}

/// Control datagrams with their path.
type CtrlQueue = VecDeque<(u8, Vec<u8>)>;

/// Queues a control datagram of `len` bytes, all written by `fill`, behind
/// those already waiting in `small` and `queue`.
#[inline]
fn queue_ctrl(
    (small, queue, spare): (&mut SmallCtrl, &mut CtrlQueue, &mut Vec<Vec<u8>>),
    path: u8,
    len: usize,
    fill: impl FnOnce(&mut [u8]),
) {
    if len <= SMALL_CTRL_LEN && small.len == 0 && queue.is_empty() {
        fill(&mut small.buf[..len]);
        small.path = path;
        small.len = len as u8;
        return;
    }
    let mut buf = spare
        .pop()
        .unwrap_or_else(|| Vec::with_capacity(len.max(96)));
    buf.resize(len, 0);
    fill(&mut buf);
    queue.push_back((path, buf));
}

/// Complete sans-I/O `wavey-rt` session.
///
/// Laid out by use, not by subject: an engine with thousands of sessions finds
/// each one's state out of cache, so what a received datagram, a timer and an
/// idle poll touch comes first and is contiguous (11 cache lines, where it
/// used to be spread over 28), and the state of loss recovery and of the send
/// direction, which most sessions of a large receiver do not use at a given
/// moment, is behind `lossy` and `tx_used`.
#[repr(C, align(64))]
pub struct Session {
    // ----- Every received datagram, timer and poll -----
    cfg: SessionConfig,
    rcv_init: bool,
    /// Something of the loss-recovery state below is in use: a hole, a NAK
    /// copy, a pending or credited FEC loss, or a decoder equation. While it
    /// is false all of those are empty and nobody looks at them. Set where the
    /// first one appears, cleared by `on_timer` once the last one is gone.
    lossy: bool,
    /// The send direction's tables exist; while false nothing is queued or
    /// unacknowledged.
    tx_used: bool,
    /// Instant frame-tail detection state.
    tail_armed: bool,
    fb_pending_immediate: bool,
    rtt_sync_pending: bool,
    last_rx_path: u8,
    /// Sender tail-loss probe (covers full-frame outages where the receiver
    /// never saw fragment 0 of a frame).
    snd_tail_open: bool,
    rcv_start: u32,
    rcv_contig: u32,
    rcv_highest: u32,
    expected_tail_seq: u32,
    /// Feedback scheduling & loss/burst telemetry.
    fb_pkts_since: u32,
    last_echo_ts_us: u32,
    /// Loss window counters (EWMA every 128 packets).
    win_expected: u32,
    win_net_lost: i32,
    buffered: usize,
    /// What has arrived, by kind and path. Encrypted sessions only: without
    /// tags anybody can write a new sequence number.
    replay: ReplayGuard,
    // Line 3.
    last_insert_us: u64,
    last_echo_rx_us: u64,
    next_fb_us: u64,
    tail_deadline_us: u64,
    /// Decaying observed reorder delay (µs) for non-retransmitted out-of-order
    /// arrivals (avoids spurious NAKs on jittery paths while staying 0 on clean
    /// ordered paths).
    observed_reorder_us: u64,
    /// Earliest time the oldest sent packet can age out of the ring without
    /// an acknowledgement; see `reclaim_send_by_age`.
    snd_reclaim_at_us: u64,
    /// `SessionStats::pkts_recv` and `bytes_recv`.
    pkts_recv: u64,
    bytes_recv: u64,
    // Line 4.
    /// Slots and payloads of the buffered packets.
    rcv: RcvStore,
    playout: PlayoutClock,
    rtt: RttEstimator,
    fb_seq: u32,
    /// `SessionStats::feedback_sent`.
    feedback_sent: u64,
    /// Control datagrams ready to leave immediately: the first small one, then
    /// the queue. `ctrl_small` is only filled while the queue is empty, so it
    /// is always the oldest.
    ctrl_queue: CtrlQueue,
    win_start_us: u64,
    clean_windows: u16,
    rcv_burst_fp8: u16,
    ctrl_small: SmallCtrl,
    paths: PathManager,
    ring_slots: usize,
    /// When receive memory is next compared with its recent use; `u64::MAX`
    /// while nothing arrives and nothing is left to free.
    rcv_trim_at_us: u64,
    win_false_lost: u32,
    rcv_loss_ppm: u32,
    /// What the last datagram said about the peer's address.
    last_arrival: Arrival,
    /// Only kept in `FeedbackMode::OnChange`.
    reported: Reported,

    // ----- Less often -----
    /// `pkts_recv`, `bytes_recv` and `feedback_sent` are kept above.
    stats: SessionStats,
    /// Peak reorder delay (µs) observed during the current 1-second window so
    /// active jitter never decays prematurely while clean spells still decay to 0.
    recent_reorder_max_us: u64,
    last_reorder_decay_us: u64,
    /// Sender-to-receiver RTT synchronization via 16-byte `PathProbe` packets.
    last_rtt_sync_us: u64,
    /// Spare control buffers to avoid allocations on feedback packets.
    ctrl_spare: Vec<Vec<u8>>,
    /// The longest a round trip measured here has taken lately, decaying by
    /// a quarter with each measurement, and the shortest ever (µs; 0 before
    /// the first): what an unauthenticated PathProbe may claim.
    rtt_ceiling_us: u32,
    rtt_floor_us: u32,
    /// The shortest is only known to be no more than that: no measurement
    /// has been exact yet.
    rtt_floor_loose: bool,
    /// Packets the peer may still name in NAK ranges.
    nak_budget: Budget,
    /// What `trim_pool` returned at this session's last look, and at the first
    /// one since the stream stopped.
    pool_seen: u32,
    idle_trims: Option<u32>,
    /// The memory of the send, of the receive direction was taken ahead of its
    /// use, and stays.
    tx_kept: bool,
    rx_kept: bool,

    // ----- Loss recovery (receiver); all empty unless `lossy` -----
    /// Active missing sequence holes keyed by unwrapped monotonic seq.
    holes: HoleTab,
    holes_max_key: u64,
    holes_min_due_us: u64,
    holes_due_dirty: bool,
    /// Unwrap reference for the hole keys.
    rcv_unwrap_base_seq: u32,
    rcv_unwrap_base_u64: u64,
    holes_due_iv: u64,
    holes_due_min_rtt: i64,
    holes_due_rw: u64,
    /// Sub-holdoff redundant NAK copy queue `(due_us, seq)`.
    nak_copies: VecDeque<(u64, u32)>,
    /// Deferred FEC-loss confirmation queue `(confirm_at_us, seq)` used on
    /// reordering paths so FEC beating a reordered original never inflates loss.
    pending_fec_losses: VecDeque<(u64, u32)>,
    /// FEC-recovered packets counted (or about to be counted) as lost.
    credits: Credits,
    /// Last timestamp (µs) a proactive `CodedRepair` was received (used to
    /// hold immediate NAKs briefly so in-band FEC heals holes before ARQ fires).
    last_proactive_repair_us: u64,
    /// Smoothed inter-arrival spacing (µs) between proactive `CodedRepair`
    /// symbols (adapts `fec_wait` to actual bitrate / FEC cadence).
    proactive_repair_gap_us: u64,
    /// `RepairTiming::FrameEnd`: the newest packet the last proactive repair
    /// covered, when that came, and the time between repairs of one frame.
    frame_repair_end: u32,
    frame_repair_us: u64,
    frame_repair_gap_us: u64,
    /// The first packet of the newest frame of which anything has arrived.
    newest_frame_seq: u32,
    /// Sliding-window RLNC decoder.
    fec_dec: FecDecoder,
    /// Row operations the peer may still make it do.
    decoder_budget: Budget,
    /// Authentic repairs, and source packets and repairs that `decoder_budget`
    /// has been paid for.
    repairs_recv: u64,
    decoder_paid: u64,
    /// Reusable scratch buffer for Feedback NAK range assembly (zero per-feedback alloc).
    naks_scratch: Vec<(u32, u32)>,
    /// Reusable flat buffers for collecting FEC recoveries inside `on_datagram`
    /// without per-packet heap allocations.
    fec_recovered_meta: Vec<(u32, SourceMeta, usize, usize)>,
    fec_recovered_slab: Vec<u8>,

    // ----- Sender state; untouched unless `tx_used` -----
    pacer: Pacer,
    snd_mask: usize,
    snd_first: u32,
    snd_next_new: u32,
    snd_next_seq: u32,
    /// Sequence numbers just below `snd_first` that age reclaim released and
    /// that ring-full reclaim alone would still hold: they still count
    /// against the ring's capacity. Zero unless the peer has been silent for
    /// longer than the keep time; see `reclaim_send_by_age`.
    snd_aged: u32,
    snd_tail_last_us: u64,
    snd_tail_probes: u8,
    /// Peer-reported loss rate (ppm) & mean burst length (8.8 fixed-point).
    peer_burst_fp8: u16,
    peer_loss_ppm: u32,
    /// Fixed-point accumulator for proactive FEC rate (0..1_000_000).
    fec_credit: u32,
    /// Monotonic repair packet sequence counter (for GCM nonce uniqueness).
    repair_pkt_seq: u32,
    /// Monotonic repair seed counter.
    repair_seed: u16,
    // At most one encoded backup waits behind its primary.
    duplicate: (u8, Vec<u8>),
    /// Direct ARQ retransmit queue `(due_us, seq, priority)`.
    snd_rexmit: VecDeque<(u64, u32, Priority)>,
    /// Last-chance copy queue `(due_us, seq, priority)`.
    snd_copies: VecDeque<(u64, u32, Priority)>,
    /// Reactive coded ARQ repair queue.
    snd_reactive_repairs: VecDeque<PendingRepair>,
    /// Proactive sliding-window FEC repair queue (always FIFO in `due_us` order).
    snd_proactive_repairs: VecDeque<PendingRepair>,
    snd: SndRing,
    /// When the packets counted in `snd_aged` last left, for RTT echoes that
    /// may still name them.
    snd_echo_memo: EchoMemo,
    /// When packets first left that a tail-loss probe has repeated since.
    snd_probed: EchoMemo,
    /// The last round trip measured on one of them (µs).
    snd_probed_rtt_us: u64,
    /// Whether the proactive repairs are of use.
    snd_doubt: Doubt,
    /// Repeats that left close together.
    snd_repeats: Repeats,
    /// Reusable scratch list for NAK processing inside `on_feedback`.
    eligible_scratch: Vec<(u32, Priority, bool, i64)>,
}

/// What a clean datagram, its timer and an idle poll touch is one stretch of
/// the first eleven cache lines (the path in use is in the two after them).
#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::offset_of;
    assert!(offset_of!(Session, last_insert_us) == 3 * 64);
    assert!(offset_of!(Session, rcv) == 4 * 64);
    assert!(offset_of!(Session, ctrl_small) == 10 * 64);
    assert!(offset_of!(Session, paths) == offset_of!(Session, ctrl_small) + 64);
    assert!(offset_of!(Session, ring_slots) <= 13 * 64);
};

impl Session {
    pub fn new(mut cfg: SessionConfig) -> Self {
        cfg.max_payload = cfg.max_payload.clamp(1, MAX_PAYLOAD_LEN);
        cfg.fec_window = cfg.fec_window.clamp(1, crate::fec::MAX_WINDOW as u16);
        let slots = cfg.ring_slots.max(64).next_power_of_two();
        let playout = PlayoutClock::new(cfg.latency_us);
        let pacer = Pacer::new(cfg.max_bw_bps, cfg.pacer_quantum_us);
        let paths = PathManager::new(cfg.path_policy);
        let limits = cfg.limits;
        Self {
            cfg,
            rtt: RttEstimator::new(),
            playout,
            pacer,
            paths,
            duplicate: (0, Vec::new()),
            stats: SessionStats::default(),
            ring_slots: slots,
            snd: SndRing::new(),
            snd_mask: slots - 1,
            snd_first: 0,
            snd_next_new: 0,
            snd_next_seq: 0,
            snd_reclaim_at_us: 0,
            snd_aged: 0,
            snd_echo_memo: EchoMemo::new(),
            snd_probed: EchoMemo::new(),
            snd_probed_rtt_us: 0,
            snd_doubt: Doubt::default(),
            snd_repeats: Repeats::default(),
            snd_rexmit: VecDeque::new(),
            snd_copies: VecDeque::new(),
            snd_reactive_repairs: VecDeque::new(),
            snd_proactive_repairs: VecDeque::new(),
            fec_credit: 0,
            repair_seed: 1,
            repair_pkt_seq: 1,
            peer_loss_ppm: 0,
            peer_burst_fp8: 256,
            snd_tail_open: false,
            snd_tail_last_us: 0,
            snd_tail_probes: 0,
            rcv: RcvStore::new(),
            rcv_init: false,
            lossy: false,
            tx_used: false,
            pkts_recv: 0,
            bytes_recv: 0,
            ctrl_small: SmallCtrl {
                len: 0,
                path: 0,
                buf: [0; SMALL_CTRL_LEN],
            },
            last_insert_us: 0,
            buffered: 0,
            rcv_start: 0,
            rcv_contig: 0,
            rcv_highest: 0,
            holes: HoleTab::new(),
            credits: Credits::default(),
            holes_max_key: 0,
            holes_min_due_us: u64::MAX,
            holes_due_dirty: false,
            holes_due_iv: 0,
            holes_due_min_rtt: 0,
            holes_due_rw: 0,
            nak_copies: VecDeque::new(),
            expected_tail_seq: 0,
            tail_armed: false,
            tail_deadline_us: u64::MAX,
            fec_dec: FecDecoder::new(),
            last_proactive_repair_us: 0,
            proactive_repair_gap_us: 2_000,
            frame_repair_end: 0,
            frame_repair_us: 0,
            frame_repair_gap_us: 0,
            newest_frame_seq: 0,
            eligible_scratch: Vec::new(),
            rcv_unwrap_base_seq: 0,
            rcv_unwrap_base_u64: 1u64 << 32,
            next_fb_us: FEEDBACK_INTERVAL_US,
            fb_pkts_since: 0,
            fb_pending_immediate: false,
            last_echo_ts_us: 0,
            last_echo_rx_us: 0,
            last_rx_path: 0,
            fb_seq: 1,
            feedback_sent: 0,
            win_expected: 0,
            win_net_lost: 0,
            win_start_us: 0,
            win_false_lost: 0,
            clean_windows: 0,
            rcv_loss_ppm: 0,
            rcv_burst_fp8: 256,
            pending_fec_losses: VecDeque::new(),
            observed_reorder_us: 0,
            recent_reorder_max_us: 0,
            last_reorder_decay_us: 0,
            ctrl_queue: VecDeque::new(),
            ctrl_spare: Vec::new(),
            last_rtt_sync_us: 0,
            rtt_sync_pending: false,
            naks_scratch: Vec::new(),
            fec_recovered_meta: Vec::new(),
            fec_recovered_slab: Vec::new(),
            replay: ReplayGuard::new(limits.replay_window),
            last_arrival: Arrival::Unproven,
            reported: Reported::default(),
            rtt_ceiling_us: 0,
            rtt_floor_us: 0,
            rtt_floor_loose: true,
            decoder_budget: Budget::full(limits.decoder_rows_burst),
            repairs_recv: 0,
            decoder_paid: 0,
            nak_budget: Budget::full(limits.nak_lookups_burst),
            rcv_trim_at_us: u64::MAX,
            pool_seen: 0,
            idle_trims: None,
            tx_kept: false,
            rx_kept: false,
        }
    }

    /// Pre-warms the few control-packet buffers a receiver uses.
    ///
    /// `Session::new` allocates nothing for either direction and this call adds
    /// about 2.5 KiB. The first media datagram does it as well, so a session
    /// that waits for one, or only sends, does without: its reports and probes
    /// are held in the session itself. Everything else is created when its
    /// direction is first used: the first send builds the slot tables and the
    /// retransmit and repair queues, and the first media datagram received
    /// builds the receive ring and the loss-recovery scratch (the FEC
    /// decoder's equation pool, NAK and recovery buffers), so neither a NAK
    /// nor a repair is the first to allocate them. Callers that would rather
    /// pay before the first packet than on it (benchmarks, latency-critical
    /// single streams) call [`prealloc_tx`](Self::prealloc_tx) and/or
    /// [`prealloc_rx`](Self::prealloc_rx).
    pub fn warm_up(&mut self) {
        if self.ctrl_queue.capacity() < WARM_CTRL_BUFS {
            self.ctrl_queue.reserve(WARM_CTRL_BUFS);
        }
        while self.ctrl_spare.len() < WARM_CTRL_BUFS {
            self.ctrl_spare.push(Vec::with_capacity(CTRL_BUF_CAP));
        }
    }

    #[inline]
    fn ensure_snd_init(&mut self) {
        if !self.tx_used {
            self.init_snd();
        }
    }

    /// First use of the send direction: slot tables plus small queues, so the
    /// first NAK or repair of a stream does not allocate in the recovery path.
    #[cold]
    #[inline(never)]
    fn init_snd(&mut self) {
        self.snd.init(self.ring_slots);
        self.tx_used = true;
        self.reserve_snd_queues(16);
    }

    fn reserve_snd_queues(&mut self, n: usize) {
        self.snd_rexmit.reserve(n);
        self.snd_copies.reserve(n);
        self.snd_reactive_repairs.reserve(n);
        self.snd_proactive_repairs.reserve(n);
        self.eligible_scratch.reserve(n);
    }

    /// Reserves the receive-only scratch (NAK queues, FEC recovery buffers and
    /// the decoder's equation pool) that `Session::new` used to allocate for
    /// every session. Idempotent; meant for the first use of the receive
    /// direction so the loss-recovery path itself never allocates.
    #[cold]
    #[inline(never)]
    fn reserve_rcv_scratch(&mut self) {
        self.rcv.ready = true;
        self.warm_up();
        self.fec_dec.warm_up();
        // Room for 64 simultaneous holes, so the hole table does not grow
        // (five reallocations from empty) inside the first loss bursts.
        self.holes.reserve(PREALLOC_HOLES);
        if self.nak_copies.capacity() < 128 {
            self.nak_copies.reserve(128);
        }
        if self.pending_fec_losses.capacity() < 64 {
            self.pending_fec_losses.reserve(64);
        }
        if self.naks_scratch.capacity() < MAX_FEEDBACK_NAKS {
            self.naks_scratch.reserve(MAX_FEEDBACK_NAKS);
        }
        if self.fec_recovered_meta.capacity() < 16 {
            self.fec_recovered_meta.reserve(16);
        }
        if self.fec_recovered_slab.capacity() < 4 * MAX_PAYLOAD_LEN {
            self.fec_recovered_slab.reserve(4 * MAX_PAYLOAD_LEN);
        }
        self.credits.reserve(WARM_CREDITS, self.ring_slots);
    }

    #[inline(always)]
    fn ensure_rcv_init(&mut self) {
        if !self.rcv.is_init() {
            self.init_rcv();
        }
    }

    /// First media datagram (or `prealloc_rx`): the receive store's block
    /// table, and the loss-recovery scratch now rather than at the first loss.
    /// (After a long rest the table is still there, and the scratch comes back
    /// with the first loss, in `set_lossy`: when a broadcast goes on, the first
    /// packets of thousands of sessions wait for one another.)
    #[cold]
    #[inline(never)]
    fn init_rcv(&mut self) {
        self.reserve_rcv_scratch();
        self.rcv.init(self.ring_slots);
        self.rcv.start_at(self.rcv_floor());
    }

    /// Packets below this sequence are out of use: neither buffered nor kept
    /// for the FEC decoder.
    #[inline]
    fn rcv_floor(&self) -> u32 {
        self.rcv_start
            .wrapping_sub((self.fec_keep_back() + RCV_KEEP_EXTRA) as u32)
    }

    /// At least one sequence is missing.
    #[inline]
    fn has_holes(&self) -> bool {
        debug_assert!(self.lossy || self.holes.is_empty());
        self.lossy && !self.holes.is_empty()
    }

    /// Notes that the loss-recovery state is in use.
    #[inline]
    fn set_lossy(&mut self) {
        self.lossy = true;
        if !self.rcv.ready {
            self.reserve_rcv_scratch();
        }
    }

    /// Clears `lossy` once nothing of the loss-recovery state is in use.
    #[inline]
    fn settle_lossy(&mut self) {
        self.lossy = !(self.holes.is_empty()
            && self.nak_copies.is_empty()
            && self.pending_fec_losses.is_empty()
            && self.credits.is_empty()
            && self.fec_dec.active_pivots() == 0);
    }

    /// A control datagram is waiting to leave.
    #[inline]
    fn has_ctrl(&self) -> bool {
        self.ctrl_small.len != 0 || !self.ctrl_queue.is_empty()
    }

    /// Creates the send direction's state now instead of at the first send:
    /// slot tables, four parked payload chunks (256 packets) with eight
    /// parked slot blocks (512 packets, 16 KiB), and queues large enough for
    /// a heavy NAK burst. A window of up to 193 packets then costs no
    /// allocation from the first frame on; beyond four spans each further
    /// span takes one payload chunk (once: released spans are recycled).
    pub fn prealloc_tx(&mut self) {
        self.tx_kept = true;
        self.ensure_snd_init();
        self.reserve_snd_queues(128);
        self.snd.prealloc(4);
    }

    /// [`prealloc_tx`](Self::prealloc_tx) for a session that sends from
    /// shared buffers only ([`send_frame_shared`](Self::send_frame_shared),
    /// [`try_send_unit_shared`](Self::try_send_unit_shared)): the same slot
    /// tables, slot blocks and queues, and room for 32 buffers in flight, but
    /// not the four payload chunks (368 KiB), which such a session never
    /// writes to. They cost no memory while the allocator serves them from
    /// fresh pages; a session built in memory that was used before (one that
    /// replaces another, as at a re-key) clears them, and then all of it is
    /// resident. A copying send still works: it takes its chunk when it
    /// needs one.
    pub fn prealloc_tx_shared(&mut self) {
        self.tx_kept = true;
        self.ensure_snd_init();
        self.reserve_snd_queues(128);
        self.snd.prealloc(0);
        self.snd.runs.reserve(32);
    }

    /// Takes, ahead of the first datagram, the memory a receiver otherwise
    /// takes on first use, and keeps it for this session: slots and payload
    /// pages for 256 packets of `max_payload` bytes, the FEC decoder's rows,
    /// room for 224 FEC loss credits, for 64 simultaneous holes, the NAK-copy
    /// queue and eight feedback buffers (counting any that
    /// [`warm_up`](Self::warm_up) already made). The pages (16 KiB, or 4 KiB
    /// if `max_payload` is at most 256 bytes) are zeroed memory, which is
    /// untouched where the allocator hands out fresh pages. Optional: without
    /// it the same memory is taken on first use, from a pool that the sessions
    /// of a thread share.
    ///
    /// What can still allocate on the receive path afterwards: a payload page
    /// or a block of 64 slots when more than 256 packets are held and the
    /// thread's pool is empty, the table of blocks when a window passes 448
    /// packets for the first time (at most four times up to 65,536), the
    /// thread's lists of parked storage beyond 64 sessions, the hole table beyond 64 holes at once, the
    /// credit table beyond 224 packets recovered by FEC within one lap of the
    /// ring, the deferred FEC-credit queue beyond 64 entries (reordering paths
    /// only), and the FEC decoder when a repair cannot be solved at once and
    /// is kept as an equation.
    pub fn prealloc_rx(&mut self) {
        self.rx_kept = true;
        self.reserve_rcv_scratch();
        self.ensure_rcv_init();
        self.rcv.prealloc(PREALLOC_RCV_PACKETS, self.cfg.max_payload);
        self.fec_dec.warm_up();
        self.credits.reserve(PREALLOC_CREDITS, self.ring_slots);
        self.holes.reserve(PREALLOC_HOLES);
        // `emit_feedback` stops queueing copies at 256.
        self.nak_copies
            .reserve(256usize.saturating_sub(self.nak_copies.len()));
        // The control queue itself (`Session::new` allocates nothing, so
        // without `warm_up` the first queued feedback would grow it).
        if self.ctrl_queue.capacity() < 8 {
            self.ctrl_queue.reserve(8);
        }
        // Sized for the largest feedback (64 NAK ranges and a tag).
        while self.ctrl_spare.len() < 8 {
            self.ctrl_spare
                .push(Vec::with_capacity(MAX_FEEDBACK_DGRAM_LEN));
        }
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

    /// Changes the latency bound (µs; 0 for none) in both directions.
    ///
    /// On the send side the new bound applies to packets still held. Packets
    /// the peer left unacknowledged for so long under the earlier bound that
    /// their storage was already released stay released: a larger bound does
    /// not bring them back for a tail-loss probe or a repair window.
    pub fn set_latency_us(&mut self, us: u64) {
        self.cfg.latency_us = us;
        self.playout.set_latency_us(us);
        // The age-reclaim deadline was computed for the old latency (never,
        // if there was none): have the next send or timer work it out again.
        self.snd_reclaim_at_us = 0;
    }

    pub fn paths_mut(&mut self) -> &mut PathManager {
        &mut self.paths
    }

    pub fn stats(&self) -> SessionStats {
        let mut s = self.stats;
        s.pkts_recv = self.pkts_recv;
        s.bytes_recv = self.bytes_recv;
        s.feedback_sent = self.feedback_sent;
        s.srtt_us = self.rtt.srtt_us();
        s.rttvar_us = self.rtt.rttvar_us();
        s.loss_ppm = self.rcv_loss_ppm.max(self.peer_loss_ppm);
        s.burst_fp8 = self.rcv_burst_fp8.max(self.peer_burst_fp8);
        s
    }

    // =========================================================================
    // SENDER API
    // =========================================================================

    /// Queues a complete video or audio frame, automatically fragmenting it
    /// into `SourceData` packets carrying `(frame_id, frag_idx, frag_count,
    /// priority)`. Returns the number of fragments queued, or `None` if the
    /// send buffer lacks space or the frame exceeds 65535 fragments.
    pub fn send_frame(
        &mut self,
        now_us: u64,
        frame_id: u32,
        priority: Priority,
        payload: &[u8],
    ) -> Option<usize> {
        self.ensure_snd_init();
        if now_us >= self.snd_reclaim_at_us {
            self.reclaim_send_by_age(now_us);
        }
        let mtu = self.cfg.max_payload;
        let frag_count = payload.len().max(1).div_ceil(mtu);
        if frag_count > u16::MAX as usize {
            return None;
        }
        let used = self.snd_used();
        if used + frag_count >= self.ring_slots {
            // Reclaim any packets older than 2x latency before refusing.
            self.reclaim_expired_send(now_us);
            let used2 = self.snd_next_seq.wrapping_sub(self.snd_first) as usize;
            if used2 + frag_count >= self.ring_slots {
                return None;
            }
        }

        for frag_idx in 0..frag_count {
            let start = frag_idx * mtu;
            let end = (start + mtu).min(payload.len());
            let chunk = &payload[start..end];
            let seq = self.snd_next_seq;
            self.snd_next_seq = seq.wrapping_add(1);

            let idx = (seq as usize) & self.snd_mask;
            let slot = SndSlot::fresh(
                seq,
                now_us,
                frame_id,
                frag_idx as u16,
                frag_count as u16,
                chunk.len(),
                priority,
            );
            self.snd.put_copy(idx, slot, chunk);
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
        self.ensure_snd_init();
        if now_us >= self.snd_reclaim_at_us {
            self.reclaim_send_by_age(now_us);
        }
        if payload.len() > self.cfg.max_payload {
            return Err(SendError::TooLarge);
        }
        if frag_idx >= frag_count {
            return Err(SendError::InvalidFragment);
        }
        let used = self.snd_used();
        if used + 1 >= self.ring_slots {
            self.reclaim_expired_send(now_us);
            if self.snd_next_seq.wrapping_sub(self.snd_first) as usize + 1 >= self.ring_slots {
                return Err(SendError::Full);
            }
        }
        let seq = self.snd_next_seq;
        self.snd_next_seq = seq.wrapping_add(1);
        let idx = (seq as usize) & self.snd_mask;
        let slot = SndSlot::fresh(
            seq,
            now_us,
            frame_id,
            frag_idx,
            frag_count,
            payload.len(),
            priority,
        );
        self.snd.put_copy(idx, slot, payload);
        Ok(seq)
    }

    /// Queues a complete frame whose bytes stay in `payload`: nothing is copied
    /// into this session. Fragmentation, sequence numbers and every datagram
    /// this session later emits (first transmission, retransmits, coded
    /// repairs, path duplicates) are byte-identical to
    /// [`send_frame`](Self::send_frame) with the same bytes.
    ///
    /// The session keeps one clone of the handle until every fragment has been
    /// acknowledged or reclaimed, so the same `payload` can be handed to any
    /// number of sessions (see [`SharedPayload`] for sessions on several
    /// threads). Returns the number of fragments queued, or `None` if the send
    /// buffer lacks space or the frame exceeds 65535 fragments.
    pub fn send_frame_shared(
        &mut self,
        now_us: u64,
        frame_id: u32,
        priority: Priority,
        payload: &SharedPayload,
    ) -> Option<usize> {
        self.send_frame_shared_range(now_us, frame_id, priority, payload, 0..payload.len())
    }

    /// [`send_frame_shared`](Self::send_frame_shared) for a frame that is the
    /// byte `range` of a larger shared buffer (for example one frame of an
    /// ingest batch). `None` also when `range` is not inside the buffer.
    pub fn send_frame_shared_range(
        &mut self,
        now_us: u64,
        frame_id: u32,
        priority: Priority,
        payload: &SharedPayload,
        range: Range<usize>,
    ) -> Option<usize> {
        let total = payload.as_slice().get(range.clone())?.len();
        self.ensure_snd_init();
        if now_us >= self.snd_reclaim_at_us {
            self.reclaim_send_by_age(now_us);
        }
        let mtu = self.cfg.max_payload;
        let frag_count = total.max(1).div_ceil(mtu);
        if frag_count > u16::MAX as usize {
            return None;
        }
        let used = self.snd_used();
        if used + frag_count >= self.ring_slots {
            self.reclaim_expired_send(now_us);
            let used2 = self.snd_next_seq.wrapping_sub(self.snd_first) as usize;
            if used2 + frag_count >= self.ring_slots {
                return None;
            }
        }
        let last_len = total - (frag_count - 1) * mtu;
        let Some(run) = self.snd.open_run(
            payload,
            range.start,
            mtu,
            self.snd_next_seq,
            frag_count as u32,
            last_len == mtu,
        ) else {
            return self.send_frame(now_us, frame_id, priority, &payload.as_slice()[range]);
        };
        for frag_idx in 0..frag_count {
            let len = if frag_idx + 1 == frag_count { last_len } else { mtu };
            let seq = self.snd_next_seq;
            self.snd_next_seq = seq.wrapping_add(1);
            let mut slot = SndSlot::fresh(
                seq,
                now_us,
                frame_id,
                frag_idx as u16,
                frag_count as u16,
                len,
                priority,
            );
            slot.run = run;
            self.snd.put_shared((seq as usize) & self.snd_mask, slot);
        }
        Some(frag_count)
    }

    /// [`try_send_unit_shared`](Self::try_send_unit_shared) returning `None`
    /// on any error.
    #[allow(clippy::too_many_arguments)]
    pub fn send_unit_shared(
        &mut self,
        now_us: u64,
        frame_id: u32,
        frag_idx: u16,
        frag_count: u16,
        priority: Priority,
        payload: &SharedPayload,
        range: Range<usize>,
    ) -> Option<u32> {
        self.try_send_unit_shared(
            now_us, frame_id, frag_idx, frag_count, priority, payload, range,
        )
        .ok()
    }

    /// Queues exactly one fragment whose bytes are `payload[range]`, without
    /// copying them. The datagrams emitted are byte-identical to
    /// [`try_send_unit`](Self::try_send_unit) with the same bytes.
    ///
    /// Consecutive units that sit back to back in one buffer (each as long as
    /// the first, except the last) share a single clone of the handle, so a
    /// relay that packs an ingest batch into one buffer pays one reference
    /// count per frame per session, not one per packet. Units that do not
    /// continue the previous one simply take their own clone.
    ///
    /// Errors: [`SendError::InvalidFragment`] also when `range` is not inside
    /// the buffer.
    #[allow(clippy::too_many_arguments)]
    pub fn try_send_unit_shared(
        &mut self,
        now_us: u64,
        frame_id: u32,
        frag_idx: u16,
        frag_count: u16,
        priority: Priority,
        payload: &SharedPayload,
        range: Range<usize>,
    ) -> Result<u32, SendError> {
        self.ensure_snd_init();
        if now_us >= self.snd_reclaim_at_us {
            self.reclaim_send_by_age(now_us);
        }
        let Some(len) = payload.as_slice().get(range.clone()).map(<[u8]>::len) else {
            return Err(SendError::InvalidFragment);
        };
        if len > self.cfg.max_payload {
            return Err(SendError::TooLarge);
        }
        if frag_idx >= frag_count {
            return Err(SendError::InvalidFragment);
        }
        let used = self.snd_used();
        if used + 1 >= self.ring_slots {
            self.reclaim_expired_send(now_us);
            if self.snd_next_seq.wrapping_sub(self.snd_first) as usize + 1 >= self.ring_slots {
                return Err(SendError::Full);
            }
        }
        let seq = self.snd_next_seq;
        let Some(run) = self.snd.run_for_unit(seq, payload, range.start, len) else {
            return self.try_send_unit(
                now_us,
                frame_id,
                frag_idx,
                frag_count,
                priority,
                &payload.as_slice()[range],
            );
        };
        self.snd_next_seq = seq.wrapping_add(1);
        let mut slot = SndSlot::fresh(seq, now_us, frame_id, frag_idx, frag_count, len, priority);
        slot.run = run;
        self.snd.put_shared((seq as usize) & self.snd_mask, slot);
        Ok(seq)
    }

    fn reclaim_expired_send(&mut self, now_us: u64) {
        if !self.tx_used {
            return;
        }
        let keep_us = self.cfg.latency_us.saturating_mul(2).max(500_000);
        while self.snd_first != self.snd_next_new {
            let idx = (self.snd_first as usize) & self.snd_mask;
            match self.snd.get(idx) {
                Some(slot) if now_us.saturating_sub(slot.origin_us) <= keep_us => break,
                Some(_) => self.snd.clear(idx),
                None => {}
            }
            self.snd_first = self.snd_first.wrapping_add(1);
        }
        self.snd.release_runs(self.snd_first);
        // Whatever age reclaim released earlier is older than all of that:
        // this pass releases those packets too, and their echoes with them.
        self.snd_aged = 0;
        self.snd_echo_memo.clear();
        self.close_tail_if_window_empty();
    }

    /// With no sent packet left there is no tail to probe, so the flag that
    /// keeps `has_tx_work` true for the probe can drop (an ACK that empties
    /// the window does the same). The next fresh packet sets it again, and
    /// `snd_tail_probe_due_us` answers `None` for an empty window either way,
    /// so nothing on the wire depends on this.
    #[inline]
    fn close_tail_if_window_empty(&mut self) {
        if self.snd_first == self.snd_next_new {
            self.snd_tail_open = false;
        }
    }

    /// Slots in use as the ring-full test counts them: everything from the
    /// floor to the newest queued packet, plus what age reclaim has already
    /// released but ring-full reclaim alone would still hold. Counting those
    /// keeps the ring filling, and `reclaim_expired_send` running, at exactly
    /// the calls where they would without age reclaim.
    #[inline]
    fn snd_used(&self) -> usize {
        self.snd_next_seq
            .wrapping_sub(self.snd_first)
            .wrapping_add(self.snd_aged) as usize
    }

    /// The last transmission time of `seq` if age reclaim released it while an
    /// RTT echo could still name it.
    #[cold]
    #[inline(never)]
    fn released_echo_tx_us(&self, seq: u32) -> Option<u64> {
        self.snd_echo_memo.tx_us(seq)
    }

    /// Applies a cumulative ACK to the packets age reclaim released
    /// (`snd_aged != 0`): the floor they are counted from moves as
    /// `snd_first` does on an ACK, to `ack_seq` but not past the first
    /// unsent packet, and what it passes is forgotten.
    #[cold]
    #[inline(never)]
    fn ack_aged(&mut self, ack_seq: u32) {
        let floor = self.snd_first.wrapping_sub(self.snd_aged);
        if seq_lt(floor, ack_seq) {
            let acked = ack_seq
                .wrapping_sub(floor)
                .min(self.snd_next_new.wrapping_sub(floor));
            self.snd_aged = self.snd_aged.saturating_sub(acked);
            self.snd_echo_memo.drop_below(floor.wrapping_add(acked));
        }
    }

    /// How many of the `in_window` sent packets, counted from `snd_first`, the
    /// sender itself can no longer transmit: no queued retransmission, copy or
    /// coded repair reads them, and no tail-loss probe is armed for the newest.
    fn snd_unqueued_prefix(&self, in_window: u32) -> u32 {
        let first = self.snd_first;
        let mut free = in_window;
        for &(_, seq, _) in self.snd_rexmit.iter().chain(self.snd_copies.iter()) {
            free = free.min(seq.wrapping_sub(first));
        }
        for r in self
            .snd_reactive_repairs
            .iter()
            .chain(self.snd_proactive_repairs.iter())
        {
            let below = first.wrapping_sub(r.win_base);
            if below == 0 || seq_lt(first, r.win_base) {
                free = free.min(r.win_base.wrapping_sub(first));
            } else if below < u32::from(r.win_len) {
                // Starts below the floor and reaches past it: `emit_repair`
                // trims the window to the floor and reads from there.
                free = 0;
            }
        }
        if free == in_window && in_window != 0 && self.snd_tail_probe_due_us().is_some() {
            free = in_window - 1;
        }
        free
    }

    /// Releases sent packets that have aged past any use, without waiting for
    /// the ring to fill. Without this a receiver that stops acknowledging (a
    /// dead viewer, or a one-way link) pins the whole ring: its slabs, and
    /// every shared buffer its slots reference.
    ///
    /// Age is counted from a packet's last transmission (first send,
    /// retransmission, or the NAK that queued one), not from when it was
    /// queued: a sender whose queue delay exceeds the keep time would
    /// otherwise release every packet just after first sending it, before its
    /// repair and its RTT echo. A packet is kept for the longest of: the
    /// ring-full bound (`max(2 x latency, 500 ms)`), the NAK lateness limit
    /// (beyond which `on_feedback` refuses to retransmit it), and the time its
    /// ACK and RTT echo may still be in flight (`2 x srtt + 4 x rttvar + 50 ms`,
    /// or 3 s while RTT is unmeasured, so a first echo on a slow link still
    /// finds its slot). It is also kept, whatever its age, while anything the
    /// sender has queued or armed can still transmit it: a retransmission, a
    /// last-chance copy, a coded repair whose window covers it, or the
    /// tail-loss probe (see `snd_unqueued_prefix`); a slow pacer delays those,
    /// and they must find their packets when their turn comes.
    ///
    /// What is released is storage only (slot blocks, payload chunks, shared
    /// buffer handles); nothing a peer can observe moves:
    /// - Capacity. Released packets still count against the ring
    ///   (`snd_aged`), so it fills, refuses and runs ring-full reclaim at
    ///   exactly the calls where it would without age reclaim.
    /// - RTT echoes. An echo may name a packet up to `ECHO_MAX_RTT_US` after
    ///   it left, so the transmit times of released packets stay in
    ///   `snd_echo_memo` (16 bytes a burst) until the packet is acknowledged,
    ///   ring-full reclaim passes it, or it is too old to give a sample.
    /// - NAKs. One for a packet this old is refused as late either way.
    ///
    /// Three things can still tell the difference, all needing a peer that
    /// left a packet unacknowledged past its keep time: a NAK for it after
    /// the RTT estimate has grown past the keep time (the lateness limit
    /// grows with it); a tail-loss probe that had lapsed and is re-armed by a
    /// much smaller RTT estimate (both would retransmit a packet whose
    /// deadline passed long before); and a latency raised by
    /// `set_latency_us` after the release. The new latency moves every
    /// deadline the keep time was worked out from, so a session that still
    /// held the packet would probe it again (a later tail-probe deadline),
    /// cover it in the next proactive repair (latency 0 lifts the FEC
    /// window's age bound) and keep it longer when the ring next fills. A
    /// released packet stays released. Differential fuzzing against the code
    /// before age reclaim finds only this last one: 2 cases in 4,000, both
    /// with a pause, lost feedback and then a latency change.
    /// Streams with no latency bound (`latency_us == 0`) are left to the
    /// ring-full path, because their FEC window is not age-bounded.
    ///
    /// Callers gate on `now_us >= snd_reclaim_at_us`, one compare, so this
    /// runs about once per `keep` on a healthy stream.
    #[cold]
    #[inline(never)]
    fn reclaim_send_by_age(&mut self, now_us: u64) {
        /// Echo allowance before the first RTT sample.
        const UNMEASURED_KEEP_US: u64 = 3_000_000;
        /// Next look while something queued still holds the oldest packet.
        const QUEUED_RECHECK_US: u64 = 20_000;
        if self.cfg.latency_us == 0 {
            self.snd_reclaim_at_us = u64::MAX;
            return;
        }
        if !self.tx_used {
            self.snd_reclaim_at_us = now_us.saturating_add(SND_MIN_KEEP_US);
            return;
        }
        // Echoes this old give no sample.
        self.snd_echo_memo.expire(now_us, ECHO_MAX_RTT_US);
        if self.snd_first == self.snd_next_new {
            // Nothing sent is waiting: whatever is sent next is younger than
            // the floor until `now + floor`.
            self.snd_reclaim_at_us = now_us.saturating_add(SND_MIN_KEEP_US);
            return;
        }
        let srtt = self.rtt.srtt_us() as u64;
        let rttvar = self.rtt.rttvar_us() as u64;
        // (`srtt` and `rttvar` are 32-bit values; only the latency can be huge.)
        let late_limit = self
            .cfg
            .latency_us
            .saturating_add(srtt / 4 + rttvar + 2_000);
        let echo = if self.rtt.is_measured() {
            2 * srtt + 4 * rttvar + 50_000
        } else {
            UNMEASURED_KEEP_US
        };
        let keep_us = self
            .cfg
            .latency_us
            .saturating_mul(2)
            .max(SND_MIN_KEEP_US)
            .max(late_limit)
            .max(echo);
        let in_window = self.snd_next_new.wrapping_sub(self.snd_first);
        let free = self.snd_unqueued_prefix(in_window);
        let mut next = now_us.saturating_add(SND_MIN_KEEP_US);
        let mut released = 0u32;
        while released < in_window {
            let idx = (self.snd_first as usize) & self.snd_mask;
            if let Some(slot) = self.snd.get(idx) {
                let sent_us = slot.origin_us.max(slot.last_tx_us);
                if now_us.saturating_sub(sent_us) <= keep_us {
                    next = sent_us.saturating_add(keep_us).saturating_add(1);
                    break;
                }
                if released == free {
                    next = now_us.saturating_add(QUEUED_RECHECK_US);
                    break;
                }
                if !slot.rexmitted() && slot.last_tx_us > 0 {
                    let span = self.ring_slots as u32;
                    self.snd_echo_memo.push(slot.seq, slot.last_tx_us, span);
                }
                self.snd.clear(idx);
            }
            self.snd_first = self.snd_first.wrapping_add(1);
            released += 1;
        }
        self.snd_aged += released;
        self.snd.release_runs(self.snd_first);
        self.close_tail_if_window_empty();
        self.snd_reclaim_at_us = next;
    }

    /// Computes target proactive FEC rate in parts-per-million (`0..=1_600_000`).
    #[inline]
    fn target_proactive_fec_ppm(&self, priority: Priority) -> u32 {
        self.proactive_fec_ppm(priority, self.peer_loss_ppm, self.peer_burst_fp8)
    }

    /// The same for a loss of `loss_ppm` in bursts of `burst_fp8` / 256.
    #[inline]
    fn proactive_fec_ppm(&self, priority: Priority, loss_ppm: u32, burst_fp8: u16) -> u32 {
        match self.cfg.fec_mode {
            FecMode::Off => 0,
            FecMode::FixedPpm(ppm) => ppm.min(400_000),
            FecMode::Adaptive => {
                let p = loss_ppm.min(1_000_000);
                if p < NO_LOSS_PPM {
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
                        let burst = u32::from(burst_fp8).max(256);
                        let burst_extra = (((burst - 256) as u64 * 25_000) / 256) as u32;
                        return ((p * 140) / 100 + 20_000 + burst_extra).min(180_000);
                    }
                    // Ultra-low-latency WAN audio (1 ms / 2.5 ms Opus, PCM):
                    // sliding-window RLNC heals single & burst-4 drops at 0 RTT
                    // with far less overhead than 100% K=1 duplication.
                    let burst = u32::from(burst_fp8).max(256);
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
                    let burst = u32::from(burst_fp8).max(256);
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
                    let burst = u32::from(burst_fp8).max(256);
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
                    let burst = u32::from(burst_fp8).max(256); // 256 = 1.0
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

    /// Whether the last packet of a frame is always followed by repairs,
    /// whatever `fec_credit` says.
    #[inline]
    fn closes_tails(&self) -> bool {
        let srtt = self.rtt.srtt_us() as u64;
        let rttvar = self.rtt.rttvar_us() as u64;
        self.cfg.delivery_mode == DeliveryMode::Immediate
            || self.cfg.latency_us <= srtt + (srtt / 5).min(15_000) + 2 * rttvar
    }

    /// How many repairs [`closes_tails`](Self::closes_tails) means for a frame
    /// of `frag_count` packets.
    #[inline]
    fn tail_repairs(&self, frag_count: u16) -> usize {
        if frag_count < 32 {
            1
        } else if self.peer_burst_fp8 >= 768 {
            4 // mean burst >= 3.0: close burst-4 tail drops without 41.7 ms inter-frame stall
        } else if self.peer_burst_fp8 >= 448 || self.peer_loss_ppm >= HEAVY_LOSS_PPM {
            3 // burst >= 1.75 or >= 12% loss
        } else {
            2
        }
    }

    #[inline]
    fn maybe_schedule_proactive_fec(&mut self, now_us: u64, last_sent_seq: u32, meta: SourceMeta) {
        let (prio, _) = Priority::from_flags(meta.flags);
        let mut rate_ppm = self.target_proactive_fec_ppm(prio);
        let mut as_spread = false;
        if self.keeps_repairs_back() {
            as_spread = self.is_last_help_for_frame_before(last_sent_seq, meta, rate_ppm);
            if !as_spread {
                rate_ppm = self.repair_rate_ppm(prio, meta.frag_count);
            }
        }
        if self.snd_doubt.concerns(meta, rate_ppm)
            && prio != Priority::Audio
            && self.cfg.fec_mode == FecMode::Adaptive
        {
            rate_ppm = self.doubt_repairs(now_us, meta, rate_ppm);
        }
        if rate_ppm == 0 {
            self.fec_credit = 0;
            return;
        }
        self.fec_credit = self.fec_credit.saturating_add(rate_ppm);
        if !as_spread && self.holds_repairs(last_sent_seq, meta, rate_ppm) {
            self.schedule_fec_at_frame_end(now_us, last_sent_seq, meta, prio, rate_ppm);
            return;
        }
        let multi_frag_end = meta.frag_count > 1 && meta.frag_idx + 1 >= meta.frag_count;
        let close_tail_always = multi_frag_end && self.closes_tails();
        let threshold = if close_tail_always {
            1
        } else if multi_frag_end {
            350_000
        } else {
            1_000_000
        };
        let max_tail_repairs = if close_tail_always {
            self.tail_repairs(meta.frag_count)
        } else {
            1usize
        };
        let mut tail_emitted = 0usize;
        while (self.fec_credit >= threshold
            || (close_tail_always && tail_emitted < max_tail_repairs))
            && self.snd_proactive_repairs.len() < MAX_PENDING_REPAIRS
        {
            self.fec_credit = self.fec_credit.saturating_sub(1_000_000);
            self.queue_proactive_repair(now_us, last_sent_seq, meta, prio);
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
        let s = self.snd.get((newest as usize) & self.snd_mask)?;
        if s.seq != newest {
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

    /// The earliest time (µs) at which [`on_timer`](Self::on_timer) can
    /// release send-side storage by age: packets a silent peer has left
    /// unacknowledged for longer than they are kept, with the payload chunks
    /// and shared buffers they hold. `None` when there is nothing to release
    /// (everything sent is acknowledged or already released), and always
    /// for a session without a latency bound, which does not release by age.
    ///
    /// [`next_timeout_us`](Self::next_timeout_us) leaves this deadline out
    /// on purpose: nothing is transmitted at it, and a wake-up there would
    /// only move the moments an engine polls. Every send runs the same
    /// release, so the deadline matters for one kind of session only: a
    /// peer that has gone silent on a stream that has paused. Until
    /// `on_timer` is called at or after this time (or the next send, or the
    /// session is dropped), such a session keeps the packets of its last
    /// keep time, at least 500 ms of stream. An engine that wants that
    /// memory back sooner folds this value into its timer; after
    /// `on_timer(now)` it is later than `now`, or `None`.
    pub fn next_send_reclaim_us(&self) -> Option<u64> {
        if self.cfg.latency_us == 0 {
            return None;
        }
        // Never before the cached deadline: `on_timer` does nothing until then.
        let due = if self.snd_first != self.snd_next_new {
            // A lower bound from the oldest packet (the cached deadline may be
            // stale and early on a stream whose ACKs flow; the pass at this
            // time works out the exact one).
            let slot = self.snd.get((self.snd_first as usize) & self.snd_mask)?;
            slot.origin_us
                .max(slot.last_tx_us)
                .saturating_add(SND_MIN_KEEP_US + 1)
        } else {
            // Only echo times are left; they all go once the newest is too old.
            self.snd_echo_memo
                .newest_tx_us()?
                .saturating_add(ECHO_MAX_RTT_US)
        };
        Some(due.max(self.snd_reclaim_at_us))
    }

    /// `false` only when [`poll_transmit`](Self::poll_transmit) cannot produce
    /// a datagram at any time until something else happens to the session (a
    /// send, a received datagram, or a timer): nothing is queued, nothing is
    /// unsent, and no tail-loss probe is armed. A few field loads, so a loop
    /// over many sessions can skip the flush of the idle ones.
    ///
    /// A peer that never acknowledges keeps this `true` only until its
    /// tail-loss probes are spent or its unacknowledged packets have been
    /// released (by age from a send or [`on_timer`](Self::on_timer), or by
    /// the ring-full path), whichever comes first.
    ///
    /// It gates transmission only. Keep calling [`on_timer`](Self::on_timer)
    /// (RTT sync and every receive timer live there, and they queue control
    /// packets that turn this `true`), and note that an idle `poll_transmit`
    /// also resets the pacer's timeline: a caller that skips it on a
    /// rate-limited session lets the next packet inherit up to one quantum of
    /// burst credit, unless it calls [`note_tx_idle`](Self::note_tx_idle).
    /// `true` does not promise a datagram now; pacing and due times still
    /// apply.
    #[inline]
    pub fn has_tx_work(&self) -> bool {
        self.has_ctrl() || self.snd_tail_open || self.has_unsent_media()
    }

    /// Whether media waits to be sent, due or not: packets of queued frames,
    /// repairs, repeats or copies. Reports and probes are not media.
    #[inline]
    pub fn has_unsent_media(&self) -> bool {
        self.tx_used
            && (!self.duplicate.1.is_empty()
                || !self.snd_reactive_repairs.is_empty()
                || !self.snd_rexmit.is_empty()
                || !self.snd_copies.is_empty()
                || !self.snd_proactive_repairs.is_empty()
                || self.snd_next_new != self.snd_next_seq)
    }

    /// Tells the pacer that the session had nothing to send at `idle_us`:
    /// what an idle [`poll_transmit`](Self::poll_transmit) at that time does,
    /// for loops that skip sessions with nothing due.
    ///
    /// Without it, the packets after a gap start with the burst credit of the
    /// packets before it (up to one quantum more than from a session that is
    /// polled on every turn). `idle_us` may lie in the past: a loop that
    /// visits a session when [`next_timeout_us`](Self::next_timeout_us) comes
    /// or something happens to it, calls this first on each visit with the
    /// last moment before both. It never delays a packet: a timeline that
    /// still runs at `idle_us` is kept.
    #[inline]
    pub fn note_tx_idle(&mut self, idle_us: u64) {
        self.pacer.on_idle(idle_us);
    }

    /// Produces the next datagram ready to transmit at `now_us` into `out`,
    /// returning `Some((path_id, written_len))`.
    ///
    /// Order:
    /// 1. Urgent control packets (`Feedback` / `PathProbe`) — unpaced.
    /// 2. Reactive coded ARQ repairs & direct retransmissions — paced, zero-quantum wake.
    /// 3. Last-chance retransmission copies — paced, zero-quantum wake.
    /// 4. Proactive sliding-window FEC symbols — paced.
    /// 5. New `SourceData` packets — paced.
    pub fn poll_transmit(&mut self, now_us: u64, out: &mut [u8]) -> Option<(u8, usize)> {
        // 1. Control queue (Feedback / Probes): never delayed by media pacer.
        if self.ctrl_small.len != 0 {
            let n = self.ctrl_small.len as usize;
            out.get_mut(..n)?.copy_from_slice(&self.ctrl_small.buf[..n]);
            self.ctrl_small.len = 0;
            return Some((self.ctrl_small.path, n));
        }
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

        // Nothing was ever queued to send: the rest is all empty, and the pacer
        // has no timeline to end.
        if !self.tx_used {
            return None;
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

        // 2. Reactive coded ARQ repairs due now, past those that came to nothing
        // because their packets have been acknowledged since.
        while let Some(pos) = self
            .snd_reactive_repairs
            .iter()
            .position(|r| r.due_us <= now_us)
        {
            let r = self.snd_reactive_repairs.remove(pos).unwrap();
            if let Some(res) = self.emit_repair(now_us, r, out) {
                return Some(res);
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

            if let Some(slot) = self.snd.get((seq as usize) & self.snd_mask) {
                let meta = slot.meta();
                let prio = slot.priority();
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
        }

        // 7. Sender-side tail-loss probe (recovers complete-frame outages when
        //    no new packets are waiting and the newest packet is unacknowledged).
        if let Some(due) = self.snd_tail_probe_due_us() {
            if now_us >= due && self.snd_next_new != self.snd_first {
                let newest = self.snd_next_new.wrapping_sub(1);
                let probe = self
                    .snd
                    .get((newest as usize) & self.snd_mask)
                    .filter(|s| s.seq == newest)
                    .copied();
                if let Some(slot) = probe {
                    let prio = slot.priority();
                    if let Some(res) = self.emit_source(now_us, newest, true, prio, out) {
                        self.note_probe(slot);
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
        let slot = self.snd.get_mut(idx)?;
        if slot.seq != seq {
            return None;
        }
        let plen = slot.len();
        let run = slot.run;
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
            slot.mark_rexmitted();
            slot.set_rexmit_queued(false);
            self.stats.pkts_rexmit += 1;
        } else {
            self.stats.pkts_sent += 1;
            self.stats.bytes_sent += plen as u64;
        }
        let meta = slot.meta();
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
        let plain = self.snd.payload_of(idx, run, seq, plen)?;

        if let Some(crypto) = &self.cfg.crypto {
            let aad = hdr.aad(path_id);
            if let Some(dp) = dup_path {
                self.duplicate.0 = dp;
                let bytes = &mut self.duplicate.1;
                bytes.resize(wire_len, 0);
                hdr.encode(bytes)?;
                bytes[1] = dp;
                let aad2 = hdr.aad(dp);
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
            // Single-pass fused encrypt straight from the stored payload into `out`!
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

    /// Seals the datagram `out`, whose header is `hdr`, and its copy for the path
    /// `backup`.
    fn finish_media(&mut self, backup: Option<u8>, out: &mut [u8], hdr: &RepairHeader) {
        let common = hdr.common;
        let seal = |path: u8, packet: &mut [u8]| {
            if let Some(crypto) = &self.cfg.crypto {
                let aad = hdr.aad(path);
                debug_assert_eq!(aad[..], packet[..MEDIA_HDR_LEN]);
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
            seal(id, bytes);
        }
        seal(common.path_id, out);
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
        let snd = &self.snd;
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
                let s = snd.get(idx)?;
                if s.seq == seq {
                    Some((s.meta(), snd.payload_of(idx, s.run, seq, s.len())?))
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
        self.finish_media(dup_path, &mut out[..wire_len], &hdr);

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
    ///
    /// Returns whether it was taken. A datagram that is not of this session,
    /// not authentic or repeated is not (a repeated source packet is counted
    /// and dropped, like a needless retransmission, and returns true). Ask
    /// [`last_arrival`](Self::last_arrival) before following the peer to the
    /// address a datagram came from.
    pub fn on_datagram(&mut self, now_us: u64, dgram: &mut [u8]) -> bool {
        self.on_datagram_waited(now_us, 0, dgram)
    }

    /// As [`on_datagram`](Self::on_datagram), for a datagram that may have
    /// lain in the socket for up to `waited_us` before it was read at `now_us`
    /// because nobody looked. What it says about the round trip is then a
    /// range `waited_us` wide, and the estimate is moved only as far as it
    /// lies outside of it: over several such reports it settles on the
    /// path's own value, not on that value plus the wait.
    pub fn on_datagram_waited(&mut self, now_us: u64, waited_us: u64, dgram: &mut [u8]) -> bool {
        self.last_arrival = Arrival::Unproven;
        let Some(common) = CommonHeader::decode(dgram) else {
            return false;
        };
        if common.conn_id != self.cfg.local_conn_id {
            return false;
        }
        match common.pkt_type {
            PacketType::SourceData => self.on_source_data(now_us, common, dgram),
            PacketType::CodedRepair => self.on_coded_repair(now_us, common, dgram),
            PacketType::Feedback => self.on_feedback(now_us, waited_us, common, dgram),
            PacketType::PathProbe => self.on_path_probe(common),
            PacketType::Handshake | PacketType::Close => {
                self.last_arrival = self.untagged_arrival();
                true
            }
        }
    }

    /// What the last datagram given to [`on_datagram`](Self::on_datagram)
    /// says about where the peer is: only [`Arrival::Newest`] is a reason to
    /// send to the address it came from. In a cleartext session every
    /// datagram it took counts as that: there is nothing to tell a repeated
    /// one by, so such a session must not follow new addresses at all.
    #[inline]
    pub fn last_arrival(&self) -> Arrival {
        self.last_arrival
    }

    /// Notes a datagram whose tag verified (or that needs none).
    #[inline]
    fn arrived(&mut self, kind: Kind, common: &CommonHeader) -> Arrival {
        let arrival = if self.cfg.crypto.is_none() {
            Arrival::Newest
        } else {
            self.replay.arrived(kind, common.path_id, common.seq)
        };
        self.last_arrival = arrival;
        arrival
    }

    fn untagged_arrival(&self) -> Arrival {
        if self.cfg.crypto.is_some() {
            Arrival::Unproven
        } else {
            Arrival::Newest
        }
    }

    /// The peer's smoothed round-trip time. Probes carry no tag, and peers
    /// send them that way, so in an encrypted session anybody who knows the
    /// connection id and forges the peer's address can write one. There it
    /// is taken only while it agrees with what the session has measured
    /// itself. A session that has measured nothing yet takes it, up to four
    /// times its latency, and starts over with its first measurement if the
    /// two do not agree.
    #[inline(never)]
    fn on_path_probe(&mut self, common: CommonHeader) -> bool {
        self.last_arrival = self.untagged_arrival();
        let (srtt, rttvar) = (common.seq, common.timestamp_us);
        let valid = common.flags == 0 && (50..10_000_000).contains(&srtt);
        if self.cfg.crypto.is_none() {
            if valid {
                self.rtt.sync_from_peer(srtt.into(), rttvar.into());
            }
            return true;
        }
        if !valid || !self.agrees_with_measured_rtt(srtt) {
            return false;
        }
        // With nothing to compare it to: past a few times the latency it only
        // says that a retransmission would come too late.
        let most = match self.rtt_ceiling_us {
            0 => (self.cfg.latency_us.saturating_mul(4)).clamp(200_000, 10_000_000),
            measured => u64::from(srtt.max(measured)),
        };
        self.rtt
            .sync_from_peer(u64::from(srtt).min(most), u64::from(rttvar).min(most));
        true
    }

    /// Whether a round-trip time could be true: no more than twice the
    /// longest measured here lately and 10 ms, no less than a quarter of the
    /// shortest.
    fn agrees_with_measured_rtt(&self, us: u32) -> bool {
        self.rtt_ceiling_us == 0
            || (us / 2 <= self.rtt_ceiling_us.saturating_add(5_000) && us >= self.rtt_floor_us / 4)
    }

    /// Notes a round trip that authentic datagrams show took `us` or less,
    /// and exactly `us` if `exact`.
    ///
    /// While the estimate is far too low every packet is asked for again
    /// before it can be here, and no measurement is exact. So the others
    /// count as the shortest too until there is one: or a forged probe that
    /// comes first and says 50 µs would be believed for good.
    #[inline(never)]
    fn note_measured_rtt(&mut self, us: u64, exact: bool) {
        if self.cfg.crypto.is_none() {
            return;
        }
        let us = us.clamp(50, 10_000_000) as u32;
        let first = self.rtt_ceiling_us == 0;
        self.rtt_ceiling_us = us.max(self.rtt_ceiling_us - self.rtt_ceiling_us / 4);
        if self.rtt_floor_loose && exact {
            (self.rtt_floor_us, self.rtt_floor_loose) = (us, false);
        } else if self.rtt_floor_us == 0
            || (us < self.rtt_floor_us && (exact || self.rtt_floor_loose))
        {
            self.rtt_floor_us = us;
        }
        if first && !self.agrees_with_measured_rtt(self.rtt.srtt_us()) {
            self.rtt = RttEstimator::new();
            self.rtt.update(us.into());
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
        let mut decrypted_in_slab = false;
        if let Some(crypto) = &self.cfg.crypto {
            let mut aad = [0u8; MEDIA_HDR_LEN];
            aad.copy_from_slice(&dgram[..MEDIA_HDR_LEN]);
            aad[0] &= !1;
            let mut tag = [0u8; AEAD_TAG_LEN];
            tag.copy_from_slice(&dgram[MEDIA_HDR_LEN + plen..MEDIA_HDR_LEN + plen + AEAD_TAG_LEN]);
            let direct_ok = self.rcv_init
                && !seq_lt(seq, self.rcv_start)
                && (seq.wrapping_sub(self.rcv_start) as usize) < self.ring_slots / 2
                && !self.rcv_stored(seq);
            if direct_ok {
                let dst = self.rcv.reserve(plen);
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
        // Only an authenticated packet creates the receive ring (the direct
        // path above needs `rcv_init`, so it never runs before this).
        self.ensure_rcv_init();

        let is_rexmit = sh.is_retransmitted();
        // The retransmit flag is not authenticated: retransmissions are
        // noted too, or one of them could be repeated as an original.
        let arrival = self.arrived(Kind::Source, &common);
        // (Older than the guard can tell may still be a retransmission in time. And
        // the newest of a path that was idle can be one of long ago on the others.)
        let ahead = seq.wrapping_sub(self.rcv_start) as usize;
        if (arrival == Arrival::Unproven || ahead >= self.ring_slots / 2)
            && self.replay.long_ago(Kind::Source, seq)
        {
            self.last_arrival = Arrival::Unproven;
            return false;
        }
        if !is_rexmit && arrival != Arrival::Unproven {
            self.last_echo_ts_us = common.seq;
            self.last_echo_rx_us = now_us;
            if arrival == Arrival::Newest {
                self.last_rx_path = common.path_id;
            }
            if sh.frag_idx == 0 || !self.playout.is_initialized() {
                self.playout.observe(now_us, common.timestamp_us);
            }
        }
        self.pkts_recv += 1;
        self.bytes_recv += plen as u64;
        self.note_arrival(now_us, seq);
        self.fb_pkts_since += 1;

        let meta = sh.to_source_meta();

        let payload = if decrypted_in_slab {
            None
        } else {
            Some(&dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen])
        };
        let inserted =
            self.insert_rcv_packet::<false>(now_us, seq, PackedMeta::new(meta, is_rexmit), payload);
        let cached_belated = !inserted
            && !decrypted_in_slab
            && self.rcv_init
            && seq_lt(seq, self.rcv_start)
            && self.cache_belated_for_fec(
                seq,
                meta,
                &dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen],
                false,
                is_rexmit,
            );

        // If pending FEC pivot equations exist, feed this source packet (even a
        // recently belated arrival!) in for a possible domino cascade!
        if self.lossy
            && (inserted || cached_belated)
            && self.fec_dec.may_contain(seq)
            && self.may_decode(now_us)
        {
            let work = self.fec_dec.work();
            self.fec_recovered_meta.clear();
            self.fec_recovered_slab.clear();
            let metas = &mut self.fec_recovered_meta;
            let slab = &mut self.fec_recovered_slab;
            let plain_ref: &[u8] = if decrypted_in_slab {
                let slot = self.rcv.get(seq).expect("inserted just now");
                self.rcv.payload(slot)
            } else {
                &dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen]
            };
            self.fec_dec.on_source_received(
                seq,
                meta,
                plain_ref,
                |rseq, rmeta, rpay| {
                    let off = slab.len();
                    slab.extend_from_slice(rpay);
                    metas.push((rseq, rmeta, off, rpay.len()));
                },
            );
            self.charge_decoder(work);
            let metas = std::mem::take(&mut self.fec_recovered_meta);
            let slab = std::mem::take(&mut self.fec_recovered_slab);
            for &(rseq, rmeta, off, len) in &metas {
                let rpay = &slab[off..off + len];
                if self.insert_recovered(now_us, rseq, rmeta, rpay) {
                    self.stats.pkts_fec_recovered += 1;
                } else if self.rcv_init && seq_lt(rseq, self.rcv_start) {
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
        let arrival = self.arrived(Kind::Repair, &common);
        if arrival == Arrival::Unproven {
            return false;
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
        if arrival == Arrival::Newest {
            self.last_rx_path = common.path_id;
        }
        self.ensure_rcv_init();
        if self.cfg.crypto.is_some()
            && self
                .replay
                .came_over_another_path(Kind::Repair, common.path_id, common.seq)
        {
            // The copy says what the first one said.
            return true;
        }

        // A sender has a ring of unacknowledged packets at most, so none of
        // its repairs reaches two rings past the packet we wait for. Such an
        // equation could not be of use before the stream got there, and would
        // take up room in the decoder until then.
        let win_end = rh.win_base.wrapping_add(u32::from(rh.win_len) - 1);
        let ahead = i64::from(win_end.wrapping_sub(self.rcv_start) as i32);
        if ahead >= 2 * self.ring_slots as i64 {
            self.stats.out_of_window += 1;
            return true;
        }
        self.repairs_recv += 1;

        let rcv = &self.rcv;
        // Most repairs find nothing missing: see that from the slots alone.
        if (META_PREFIX_LEN..=MAX_SYMBOL_LEN).contains(&sym_len)
            && rcv.holds_run(rh.win_base, u32::from(rh.win_len), sym_len - META_PREFIX_LEN)
        {
            self.fec_dec.note_redundant_repair();
            return true;
        }
        if !self.may_decode(now_us) {
            return true;
        }
        self.bound_decoder_memory();
        let rcv = &self.rcv;
        let work = self.fec_dec.work();
        let expire_floor = self.fec_floor();
        self.fec_recovered_meta.clear();
        self.fec_recovered_slab.clear();
        let metas = &mut self.fec_recovered_meta;
        let slab = &mut self.fec_recovered_slab;
        self.fec_dec.on_repair(
            rh.win_base,
            rh.win_len,
            rh.seed,
            &dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + sym_len],
            rcv.sources(),
            |seq| seq_lt(seq, expire_floor),
            |rseq, rmeta, rpay| {
                let off = slab.len();
                slab.extend_from_slice(rpay);
                metas.push((rseq, rmeta, off, rpay.len()));
            },
        );
        self.charge_decoder(work);
        if self.fec_dec.active_pivots() > 0 {
            self.set_lossy();
        }
        let metas = std::mem::take(&mut self.fec_recovered_meta);
        let slab = std::mem::take(&mut self.fec_recovered_slab);
        for &(rseq, rmeta, off, len) in &metas {
            let rpay = &slab[off..off + len];
            if self.insert_recovered(now_us, rseq, rmeta, rpay) {
                self.stats.pkts_fec_recovered += 1;
            } else if self.rcv_init && seq_lt(rseq, self.rcv_start) {
                // Cache belatedly-solved packets so subsequent repairs covering
                // the same window subtract them in O(1) without poisoning!
                self.cache_belated_for_fec(rseq, rmeta, rpay, true, false);
            }
        }
        self.fec_recovered_meta = metas;
        self.fec_recovered_slab = slab;
        self.fec_recovered_meta.clear();
        self.fec_recovered_slab.clear();
        if !rh.is_reactive() {
            self.note_frame_end(now_us, win_end);
        }
        true
    }

    /// Whether the peer may make the decoder do more now. What a datagram takes
    /// shows only when it is done: the caller notes it in `charge_decoder`,
    /// and the peer may be in debt after it. One that is refused is a repair
    /// that got lost, or a source packet the pending equations are not told
    /// of (it is received all the same): resends heal both.
    fn may_decode(&mut self, now_us: u64) -> bool {
        let l = &self.cfg.limits;
        let arrived = self.pkts_recv + self.repairs_recv;
        let earned = (arrived - self.decoder_paid) * u64::from(l.decoder_rows_per_packet);
        self.decoder_paid = arrived;
        self.decoder_budget
            .refill(now_us, earned, l.decoder_rows_per_ms, l.decoder_rows_burst);
        self.decoder_budget.allows(1, l.decoder_rows_per_turn)
    }

    /// The decoder has worked since its count was `before`.
    #[inline]
    fn charge_decoder(&mut self, before: u64) {
        self.decoder_budget.charge(self.fec_dec.work() - before);
    }

    /// Empties a decoder that holds more than the application wants it to.
    /// Unless it wants less than a decoder can hold there is nothing to do.
    fn bound_decoder_memory(&mut self) {
        let most = self.cfg.limits.decoder_bytes as usize;
        if most < FecDecoder::MAX_HEAP && self.fec_dec.heap_bytes() > most {
            self.fec_dec = FecDecoder::new();
            self.fec_dec.warm_up();
        }
    }

    /// The oldest packet the decoder may still be asked about.
    fn fec_floor(&self) -> u32 {
        self.rcv_start.wrapping_sub(self.fec_keep_back() as u32)
    }

    /// Frees receive memory that has not been needed for a while: of the
    /// storage the thread's sessions share, what their largest burst lately
    /// did not use, and once this stream has stopped, its own room for loss
    /// recovery beyond what every session has.
    #[cold]
    #[inline(never)]
    fn release_receive_memory(&mut self, now_us: u64) {
        let hold = self.memory_hold_us();
        let (every, step) = self.receive_looks();
        self.rcv_trim_at_us = self.next_receive_look(now_us);
        let trims = rcv_store::trim_pool(self.pool_seen);
        self.pool_seen = trims;
        if now_us.saturating_sub(self.last_insert_us) <= every.saturating_add(step) {
            self.idle_trims = None;
            return;
        }
        if self.fec_dec.active_pivots() == 0 || self.cfg.latency_us < hold {
            self.fec_dec = FecDecoder::new();
            if self.rcv.ready {
                self.fec_dec.warm_up();
            }
        }
        self.fec_recovered_slab.shrink_to(4 * MAX_PAYLOAD_LEN);
        self.fec_recovered_meta.shrink_to(16);
        self.holes.shrink(PREALLOC_HOLES);
        // The next look is the first that sees nothing of this stream, so it
        // is the last. `emit_feedback` sets another time when media arrives
        // again.
        if *self.idle_trims.get_or_insert(trims) != trims {
            self.idle_trims = None;
            self.rcv_trim_at_us = u64::MAX;
            self.release_receive_scratch();
        }
    }

    /// How often to look for receive memory that is not needed: after the hold
    /// time and up to a quarter of it more, another part of that for each
    /// session. The streams of thousands of sessions may stop at the same
    /// instant (a broadcast ends), and if each looked after the same time, one
    /// turn of their thread would free the memory of all. A few still come
    /// together, every four milliseconds, so that not each wakes the thread:
    /// that is the second value.
    fn receive_looks(&self) -> (u64, u64) {
        let hold = self.memory_hold_us();
        // (Numbers that follow one another are spread most evenly by this.)
        let part = u64::from(self.cfg.local_conn_id.wrapping_mul(0x9e37_79b9));
        let more = (u128::from(hold / 4) * u128::from(part) >> 32) as u64;
        (hold.saturating_add(more), (hold / 1_024).clamp(1, 4_096))
    }

    fn next_receive_look(&self, now_us: u64) -> u64 {
        let (every, step) = self.receive_looks();
        let at = now_us.saturating_add(every);
        at.checked_next_multiple_of(step).unwrap_or(u64::MAX)
    }

    /// [`SessionLimits::memory_hold_us`], and never a timer that is always due.
    #[inline]
    fn memory_hold_us(&self) -> u64 {
        self.cfg.limits.memory_hold_us.max(1_000)
    }

    /// Select the agreed start position for a midstream join before receiving.
    /// New connections start at sequence zero even if packet zero arrives late.
    pub fn start_receiver_at(&mut self, seq: u32) -> bool {
        if self.rcv_init {
            return false;
        }
        self.rcv_start = seq;
        self.rcv_contig = seq;
        self.rcv_highest = seq.wrapping_sub(1);
        self.rcv_unwrap_base_seq = seq;
        self.rcv.start_at(self.rcv_floor());
        self.fec_dec.clear();
        true
    }

    /// Gives back the storage of packets that are out of use.
    #[inline]
    fn reclaim_rcv(&mut self) {
        self.rcv.advance(self.rcv_floor(), self.rcv_highest);
    }

    #[inline]
    fn take_hole(&mut self, key: u64) -> Option<holes::Hole> {
        let hole = self.holes.take(key)?;
        self.holes_due_dirty = true;
        Some(hole)
    }

    #[inline]
    fn fec_keep_back(&self) -> usize {
        (self.cfg.fec_window as usize).min(self.ring_slots / 4)
    }

    #[cold]
    #[inline(never)]
    fn cache_belated_for_fec(
        &mut self,
        seq: u32,
        meta: SourceMeta,
        payload: &[u8],
        fec_recovered: bool,
        retransmitted: bool,
    ) -> bool {
        let age = self.rcv_start.wrapping_sub(seq) as usize;
        if age == 0 || age > self.fec_keep_back() {
            return false;
        }
        // Not over the packet itself, nor over one a full ring ahead of it.
        if self
            .rcv
            .slot(seq)
            .is_some_and(|s| s.occupied() && !seq_lt(s.seq(), seq))
        {
            return false;
        }
        if self.lossy {
            self.credits.remove(self.rcv_index(seq));
        }
        self.rcv.store(seq, meta, payload, fec_recovered, retransmitted);
        true
    }

    /// Position of `seq` in the ring.
    #[inline]
    fn rcv_index(&self, seq: u32) -> u32 {
        seq & (self.ring_slots - 1) as u32
    }

    fn flush_pending_fec_losses(&mut self, now_us: u64) {
        while let Some(&(confirm_at, seq)) = self.pending_fec_losses.front() {
            if confirm_at > now_us {
                break;
            }
            self.pending_fec_losses.pop_front();
            if self.credits.confirm(self.rcv_index(seq), seq) {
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

    /// Hints the CPU to load what receiving a datagram touches of the session
    /// itself. Changes nothing and never blocks.
    ///
    /// For an engine with many sessions that has a batch of datagrams in hand:
    /// call it for the session a few datagrams ahead of the one being
    /// processed, and [`prefetch_rx_buffers`](Self::prefetch_rx_buffers) for
    /// a nearer one (3 and 1 ahead in `wavey-rt-mio`, which does this by
    /// itself). With a few sessions, all in cache, it gains nothing. Does
    /// nothing on other CPUs than x86-64.
    #[inline]
    pub fn prefetch_rx(&self) {
        const HOT_LINES: usize = std::mem::offset_of!(Session, last_arrival).div_ceil(64);
        let first = std::ptr::from_ref(self).cast::<[u8; 64]>();
        for line in 0..HOT_LINES {
            prefetch(first.wrapping_add(line));
        }
    }

    /// Hints the CPU to load the slots of the next packet to arrive in order
    /// and of the next one to deliver, the place of the next payload and, if
    /// the session is encrypted, the key that opens it. Reads the session, so
    /// call [`prefetch_rx`](Self::prefetch_rx) first, some datagrams earlier.
    #[inline]
    pub fn prefetch_rx_buffers(&self) {
        self.rcv
            .prefetch(self.rcv_highest.wrapping_add(1), self.rcv_start);
        if let Some(crypto) = &self.cfg.crypto {
            crypto.prefetch_rx();
        }
    }

    /// Hints the CPU to load the slot of the next packet to deliver. Reads the
    /// session: call [`prefetch_rx`](Self::prefetch_rx) first, for a session
    /// a few places ahead of the one whose media is taken.
    #[inline]
    pub fn prefetch_delivery(&self) {
        self.rcv.prefetch_slot(self.rcv_start);
    }

    /// Hints the CPU to load what [`poll_transmit`](Self::poll_transmit)
    /// touches of the session itself on top of what
    /// [`prefetch_rx`](Self::prefetch_rx) loads. Changes nothing, reads
    /// nothing and never blocks.
    #[inline]
    pub fn prefetch_tx(&self) {
        const FIRST: usize = std::mem::offset_of!(Session, pacer) / 64;
        const END: usize = std::mem::offset_of!(Session, snd_echo_memo).div_ceil(64);
        let first = std::ptr::from_ref(self).cast::<[u8; 64]>();
        for line in FIRST..END {
            prefetch(first.wrapping_add(line));
        }
    }

    /// Hints the CPU to load the key that seals this side's packets and the
    /// tables that lead to the next packet to send. Reads the session, so call
    /// [`prefetch_rx`](Self::prefetch_rx) and
    /// [`prefetch_tx`](Self::prefetch_tx) first, some sessions earlier.
    #[inline]
    pub fn prefetch_tx_buffers(&self) {
        if let Some(crypto) = &self.cfg.crypto {
            crypto.prefetch_tx();
        }
        self.snd
            .prefetch_tables(self.snd_next_new as usize & self.snd_mask);
    }

    /// Hints the CPU to load the next packet to send. Reads the tables, so
    /// call [`prefetch_tx_buffers`](Self::prefetch_tx_buffers) first.
    #[inline]
    pub fn prefetch_tx_packet(&self) {
        self.snd
            .prefetch_packet(self.snd_next_new as usize & self.snd_mask);
    }

    /// Packet `seq`, not behind the window, is stored. Nothing is stored above
    /// `rcv_highest`, so a packet that arrives in order is not looked up.
    #[inline]
    fn rcv_stored(&self, seq: u32) -> bool {
        !seq_lt(self.rcv_highest, seq) && self.rcv.present(seq)
    }

    /// Inserts a packet the FEC decoder solved.
    #[inline]
    fn insert_recovered(
        &mut self,
        now_us: u64,
        seq: u32,
        meta: SourceMeta,
        payload: &[u8],
    ) -> bool {
        self.insert_rcv_packet::<true>(now_us, seq, PackedMeta::new(meta, false), Some(payload))
    }

    /// Inserts packet `seq` into the window; false if it is not wanted. Without
    /// a `payload`, its bytes are already where `RcvStore::reserve` said.
    ///
    /// Never inlined: with it compiled into `on_source_data` a clean single
    /// stream took a fifth longer on Zen 5 (`rx_replay`, `HOT=32`).
    #[inline(never)]
    fn insert_rcv_packet<const FEC: bool>(
        &mut self,
        now_us: u64,
        seq: u32,
        meta: PackedMeta,
        payload: Option<&[u8]>,
    ) -> bool {
        let (meta, retransmitted) = meta.unpack();
        let fec_recovered = FEC;
        if meta.frag_idx >= meta.frag_count
            || payload.is_some_and(|p| p.len() != usize::from(meta.payload_len))
            || usize::from(meta.payload_len) > self.cfg.max_payload
            || meta.flags & !6 != 0
        {
            return false;
        }
        if !self.rcv_init {
            self.rcv_init = true;
            self.rcv_highest = self.rcv_start.wrapping_sub(1);
            self.win_start_us = now_us;
            if fec_recovered || retransmitted {
                self.playout.observe(now_us, meta.timestamp_us);
            }
        }
        if self.lossy && !self.pending_fec_losses.is_empty() {
            self.flush_pending_fec_losses(now_us);
        }

        // Check if a non-retransmitted original just arrived for a slot that
        // proactive FEC already recovered (whether still buffered OR already
        // delivered in Immediate mode!). That proves the packet was reordered,
        // NOT lost — undo any FEC loss credit and update observed_reorder_us!
        let idx = self.rcv_index(seq);
        let mut old_credit = false;
        if self.lossy {
            if let Some(c) = self.credits.get(idx) {
                if !retransmitted && !fec_recovered && c.seq == seq {
                    self.credits.remove(idx);
                    self.note_reordered_original(now_us, c.detected_us, c.confirmed);
                } else {
                    old_credit = true;
                }
            }
        }

        if seq_lt(seq, self.rcv_start) {
            self.stats.pkts_belated += 1;
            return false;
        }
        let off = seq.wrapping_sub(self.rcv_start) as usize;
        // With no playable data left, retire a stale window in constant time.
        // Leave headroom for new originals while the first gap is pending.
        if off >= self.ring_slots / 2
            && self.buffered == 0
            && !fec_recovered
            && now_us.saturating_sub(self.last_insert_us) >= self.cfg.latency_us
        {
            self.stats.pkts_dropped += off as u64;
            self.holes.clear();
            self.holes_max_key = 0;
            self.holes_min_due_us = u64::MAX;
            self.holes_due_dirty = false;
            self.nak_copies.clear();
            self.pending_fec_losses.clear();
            self.fec_dec.clear();
            self.tail_armed = false;
            self.rcv_start = seq;
            self.rcv_contig = seq;
            self.rcv_highest = seq.wrapping_sub(1);
            self.rcv_unwrap_base_seq = seq;
            self.rcv_unwrap_base_u64 = 1u64 << 32;
            self.rcv.reset(self.rcv_floor());
            self.fb_pending_immediate = true;
        } else if off >= self.ring_slots {
            self.stats.out_of_window += 1;
            return false;
        }
        if self.rcv_stored(seq) {
            self.stats.pkts_dup += 1;
            return false;
        }
        // `plen == meta.payload_len` was checked on entry.
        if let Some(p) = payload {
            self.rcv.store(seq, meta, p, fec_recovered, retransmitted);
        } else {
            self.rcv
                .store_reserved(seq, meta, fec_recovered, retransmitted);
        }
        if old_credit {
            // It belonged to the packet a full ring earlier.
            self.credits.remove(idx);
        }
        self.buffered += 1;
        self.last_insert_us = now_us;

        // Update frame-tail expectation from `frag_count` (instant tail-loss detection!).
        // Refresh `tail_deadline_us` as packets of the frame keep arriving so we
        // only trigger after `TAIL_GRACE_US.max(reorder_wait)` of actual silence!
        if seq_lt(self.rcv_highest, seq) {
            let rem = (meta.frag_count - 1 - meta.frag_idx) as u32;
            self.expected_tail_seq = seq.wrapping_add(rem);
            self.newest_frame_seq = seq.wrapping_sub(u32::from(meta.frag_idx));
            self.tail_armed = rem > 0;
            self.tail_deadline_us = now_us + TAIL_GRACE_US.max(self.reorder_wait_us());
        }

        // Remove from holes if this fills a gap; O(1) bypass on fresh in-order
        // packets (`key > holes_max_key` can never exist in `holes`!).
        if self.has_holes() {
            let key = self.unwrap_rcv_seq(seq);
            if key <= self.holes_max_key {
                if let Some(h) = self.take_hole(key) {
                    if fec_recovered {
                        if h.naks_sent == 0 && !h.is_outage {
                            let confirmed = self.observed_reorder_us == 0;
                            self.credits.set(
                                idx,
                                Credit {
                                    detected_us: h.detected_us,
                                    seq,
                                    confirmed,
                                },
                            );
                            if !confirmed {
                                // Defer crediting loss until reorder_wait elapses so an
                                // in-flight reordered original arriving right after FEC
                                // never inflates the loss estimate.
                                let confirm_at = h
                                    .detected_us
                                    .saturating_add(self.reorder_wait_us().max(2_000));
                                if self.pending_fec_losses.len() < self.ring_slots {
                                    self.pending_fec_losses.push_back((confirm_at, seq));
                                }
                            } else {
                                self.win_net_lost += 1;
                            }
                        }
                    } else if retransmitted {
                        // First-NAK retransmission yields an exact receiver-side RTT sample.
                        if h.naks_sent == 1 {
                            let s = now_us.saturating_sub(h.last_nak_us);
                            if (50..5_000_000).contains(&s) {
                                self.rtt.update(s);
                                self.note_measured_rtt(s, true);
                            }
                        } else if h.naks_sent > 1 {
                            // Whichever NAK drew it, no more than this.
                            let s = now_us.saturating_sub(h.detected_us);
                            self.note_measured_rtt(s, false);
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
                self.record_loss_gap(now_us, expected_next, gap, meta.timestamp_us);
            } else {
                self.record_loss_stats(now_us, 1, 0);
            }
            self.rcv_highest = seq;
            if self.tail_armed && !seq_lt(self.rcv_highest, self.expected_tail_seq) {
                self.tail_armed = false;
                self.tail_deadline_us = u64::MAX;
            }
            if meta.frag_count > 1 && !self.tail_armed {
                self.note_frame_end(now_us, seq);
            }
        }

        // Advance contiguous ACK point. It stands on the first sequence that
        // is not stored, so only that one moves it, and nothing is stored
        // above `rcv_highest`.
        if seq == self.rcv_contig {
            let mut contig = seq.wrapping_add(1);
            while self.rcv_stored(contig) {
                contig = contig.wrapping_add(1);
            }
            self.rcv_contig = contig;
        }
        true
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

    fn record_loss_gap(&mut self, now_us: u64, first_missing: u32, count: u32, ref_ts32: u32) {
        let count = count.min(self.ring_slots as u32);
        // A single contiguous outage exceeding the FEC sliding window cannot be
        // healed by proactive RLNC (only ARQ can heal a multi-10ms blackout).
        // Excluding blackout gaps from the proactive-FEC loss estimator avoids
        // blasting 100%+ wasted FEC after brief outages on otherwise clean links.
        // With `FrameEnd` + `Immediate` on an in-order link (no wide packet
        // reordering), repairs behind a queue reach back up to
        // `fec_keep_back() + RCV_KEEP_EXTRA` (capped at `MAX_WINDOW`), so a
        // keyframe tail drop up to that width is still healable by the frames
        // behind it and must count toward reported loss. Under reordering,
        // keep the narrower threshold so out-of-order jumps are not miscounted.
        let outage_thresh = if self.asks_at_frame_end() && self.observed_reorder_us < 1_000 {
            ((self.fec_keep_back() + RCV_KEEP_EXTRA) as u32).min(crate::fec::MAX_WINDOW as u32)
        } else {
            (self.cfg.fec_window as u32).max(48)
        };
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

        // (The timestamp is the peer's word. One from the future does not keep the
        // gap open, and this side asking, for longer than a second more.)
        let latest = now_us
            .saturating_add(self.latency_us())
            .saturating_add(1_000_000);
        let deadline = self
            .playout
            .delivery_time_us(ref_ts32)
            .min(i64::try_from(latest).unwrap_or(i64::MAX));
        // When proactive sliding-window FEC is actively arriving, hold the
        // initial NAK for a brief grace window so in-band repair symbols can
        // heal the hole at 0 RTT without sending a premature NAK!
        // Likewise, if real packet reordering has been observed (e.g. Set E
        // jitter paths), hold the first NAK by 1.5x observed reorder delay.
        let proactive_active = self.expects_repairs(now_us);
        let reorder_wait = self.reorder_wait_us();
        let fec_wait = if proactive_active {
            let srtt = self.rtt.srtt_us() as u64;
            let rttvar = self.rtt.rttvar_us() as u64;
            let arq_slack = (deadline - now_us as i64) - (srtt as i64 + 2 * rttvar as i64 + 6_000);
            let gap = self.proactive_repair_gap_us;
            if self.cfg.delivery_mode == DeliveryMode::Immediate {
                // Immediate mode: wait just long enough for the next in-flight
                // proactive repair (sub-ms for 4K video, ~6-8 ms for 1 ms audio)
                // so FEC misses trigger ARQ as fast as possible!
                let want = self
                    .frame_wait_us(now_us, first_missing)
                    .unwrap_or((gap * 2).clamp(600, 8_000));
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
        self.set_lossy();
        let hold_us = reorder_wait.max(fec_wait);
        let first_nak_at = now_us + hold_us;
        let first_key = self.unwrap_rcv_seq(first_missing);
        // The sender accepts at most 2048 sequences per NAK range.
        for i in (0..count).step_by(2048) {
            let end_k = first_key + u64::from((i + 2048).min(count) - 1);
            if end_k > self.holes_max_key {
                self.holes_max_key = end_k;
            }
            self.holes.insert(
                first_key + u64::from(i),
                holes::Hole {
                    end: end_k,
                    detected_us: now_us,
                    last_nak_us: first_nak_at,
                    deadline_us: deadline,
                    naks_sent: 0,
                    is_outage,
                },
            );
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
        // Neither block below can fire: the cold-start reaction needs a
        // confirmed loss and a window closes at 128 packets or more.
        if self.win_net_lost <= 0 && self.win_expected < 128 {
            return;
        }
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

    fn on_feedback(
        &mut self,
        now_us: u64,
        waited_us: u64,
        common: CommonHeader,
        dgram: &mut [u8],
    ) -> bool {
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
        // Borrowed decode: the NAK ranges are read from the datagram in place.
        let Some(fb) =
            crate::wire::FeedbackView::decode(&dgram[COMMON_HDR_LEN..COMMON_HDR_LEN + plen])
        else {
            return false;
        };
        if self.arrived(Kind::Feedback, &common) == Arrival::Unproven {
            return false;
        }
        self.stats.feedback_recv += 1;
        // A rate is a million at most, whatever the peer writes: the sums made
        // of it go by that.
        let loss_ppm = fb.loss_ppm.min(1_000_000);

        // Karn-clean wire RTT measurement using the sender's exact wire
        // departure timestamp for the echoed non-retransmitted sequence!
        let echo_seq = fb.echo_ts_us;
        let echo_tx_us = match self.snd.get((echo_seq as usize) & self.snd_mask) {
            Some(slot) if slot.seq == echo_seq && !slot.rexmitted() => slot.last_tx_us,
            // Repeated by a probe since: only its first copy is ever echoed.
            _ if !self.snd_probed.is_empty() => self.probed_tx_us(echo_seq),
            Some(_) => 0,
            // Not in the ring: released by age, if the peer was silent that long.
            None if self.snd_echo_memo.is_empty() => 0,
            None => self.released_echo_tx_us(echo_seq).unwrap_or(0),
        };
        if echo_tx_us > 0 {
            let raw_rtt = now_us.saturating_sub(echo_tx_us);
            if raw_rtt < ECHO_MAX_RTT_US {
                let sample = raw_rtt.saturating_sub(fb.echo_delay_us as u64);
                let mut sample = self.rtt.nearest(sample.saturating_sub(waited_us), sample);
                if !self.snd_probed.is_empty() {
                    sample = self.lasting_rtt_us(echo_seq, sample);
                }
                if sample >= 50 {
                    self.rtt.update(sample);
                    self.note_measured_rtt(sample, true);
                    self.paths.update_rtt(common.path_id, sample);
                    if self.last_rtt_sync_us == 0
                        || now_us.saturating_sub(self.last_rtt_sync_us) >= 200_000
                    {
                        self.queue_rtt_sync(now_us);
                    }
                }
            }
        }
        if self.snd_doubt.watches() {
            self.snd_doubt
                .note_report(echo_seq, self.peer_loss_ppm, loss_ppm, &self.rtt);
        }
        self.peer_loss_ppm = loss_ppm;
        self.peer_burst_fp8 = fb.burst_fp8;
        self.paths.update_loss(common.path_id, loss_ppm);

        // Advance sender ring floor (`snd_first`) up to `fb.ack_seq`.
        // The floor stops at the first unsent sequence, so the acknowledged
        // span is `min(ack_seq, snd_next_new) - snd_first` slots, released a
        // 64-slot occupancy word at a time.
        if self.snd_aged != 0 {
            self.ack_aged(fb.ack_seq);
        }
        if !self.snd_probed.is_empty() {
            self.snd_probed.drop_below(fb.ack_seq);
        }
        if self.tx_used && seq_lt(self.snd_first, fb.ack_seq) {
            let acked = fb
                .ack_seq
                .wrapping_sub(self.snd_first)
                .min(self.snd_next_new.wrapping_sub(self.snd_first));
            self.snd
                .clear_range(self.snd_first as usize, acked as usize, self.snd_mask);
            self.snd_first = self.snd_first.wrapping_add(acked);
            self.snd.release_runs(self.snd_first);
        }
        if self.snd_first == self.snd_next_new {
            self.snd_tail_open = false;
        }
        if fb.nak_count() == 0 {
            // A plain ACK: nothing below applies.
            return true;
        }
        // Peer already noticed the gap; postpone tail probe by one RTT.
        self.snd_tail_last_us = now_us;

        // Process NAK ranges with 0.85*RTT holdoff: strictly above 0.55*RTT
        // NAK #2 (so successful NAK #1 absorbs both `nak_copy` and NAK #2 with
        // 0 duplicates), yet strictly below `2*iv - pacer_lag` (so NAK #3 after
        // a dropped rexmit #1 is ALWAYS honored on the first try!).
        let srtt_h = self.rtt.srtt_for_holdoff() as u64;
        let holdoff = ((srtt_h * 17) / 20)
            .min(srtt_h.saturating_sub(3_000))
            .max(500);
        let srtt = self.rtt.srtt_us() as u64;
        let late_limit = self.late_limit_us();
        let tight = self.cfg.latency_us <= srtt * 2 + 5_000;
        // For one of many repeats, while no report can speak of it: longer.
        let on_way = holdoff.max(srtt + 2 * u64::from(self.rtt.rttvar_us()));
        let repeats = self.snd_repeats;
        let last_chance_round = (srtt * 3 / 2 + 5_000) as i64;
        let burst_parity_round = (srtt * 2 + 15_000) as i64;
        let copy_gap = (srtt / 16).clamp(1_000, 5_000);

        // Collect all eligible missing sequences across NAK ranges so nearby
        // isolated losses within 64 packets coalesce into one Coded ARQ group!
        let mut all_eligible = std::mem::take(&mut self.eligible_scratch);
        all_eligible.clear();
        let in_window = self.snd_next_new.wrapping_sub(self.snd_first);
        for (lo, hi) in fb.naks() {
            let span = hi.wrapping_sub(lo).wrapping_add(1);
            if span == 0 || span > 2048 {
                continue;
            }
            // Walk only the part of the range inside the send window, in the
            // same ascending order as before.
            let offsets = nak_offsets_in_window(lo, span, self.snd_first, in_window);
            let l = &self.cfg.limits;
            if !self.nak_budget.take(
                now_us,
                offsets.len() as u32,
                l.nak_lookups_per_ms,
                l.nak_lookups_burst,
                l.nak_lookups_burst,
            ) {
                break;
            }
            for off in offsets {
                let seq = lo.wrapping_add(off);
                debug_assert!(!seq_lt(seq, self.snd_first) && seq_lt(seq, self.snd_next_new));
                let Some(s) = self.snd.get_mut((seq as usize) & self.snd_mask) else {
                    continue;
                };
                if s.seq != seq || s.rexmit_queued() {
                    continue;
                }
                // First request always served; subsequent obey aligned holdoff.
                if s.rexmitted() {
                    let ago = now_us.saturating_sub(s.last_tx_us);
                    if ago <= holdoff {
                        continue;
                    }
                    if ago <= on_way
                        && echo_tx_us != 0
                        && echo_tx_us < s.last_tx_us
                        && repeats.queued(s.last_tx_us, on_way)
                        && s.origin_us + self.cfg.latency_us > now_us + on_way
                    {
                        continue;
                    }
                }
                if now_us.saturating_sub(s.origin_us) > late_limit {
                    continue;
                }
                let slack = (s.origin_us + self.cfg.latency_us) as i64 - now_us as i64;
                let prio = s.priority();
                let repeat = s.rexmitted();
                // An honest Feedback can carry a NAK together with the copy
                // of an earlier one, and gets the packet for each. More than
                // that no receiver asks for.
                s.name();
                all_eligible.push((seq, prio, repeat, slack));
            }
        }

        if !all_eligible.is_empty() {
            self.snd_repeats
                .add(now_us, all_eligible.len() as u32, on_way);
            if self.snd_doubt.watches() {
                self.count_asked(&all_eligible);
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
                        if let Some(s) = self.snd.get_mut((seq as usize) & self.snd_mask) {
                            s.answer();
                            s.last_tx_us = now_us;
                            s.mark_rexmitted();
                        }
                    }
                } else {
                    // First NAK (or slightly sparser group): SYSTEMATIC CODED ARQ!
                    // Send `k` direct retransmissions (0 GF CPU, instant per-packet
                    // delivery, partial recovery) + time-spaced MDS GF(256) parity!
                    for &(seq, prio, _, _) in group {
                        if let Some(s) = self.snd.get_mut((seq as usize) & self.snd_mask) {
                            s.answer();
                            s.last_tx_us = now_us;
                            s.set_rexmit_queued(true);
                        }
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
                    if let Some(s) = self.snd.get_mut((seq as usize) & self.snd_mask) {
                        s.answer();
                        s.last_tx_us = now_us;
                        s.set_rexmit_queued(true);
                    }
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
        if now_us >= self.snd_reclaim_at_us {
            self.reclaim_send_by_age(now_us);
        }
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
                let count = self
                    .expected_tail_seq
                    .wrapping_sub(first_miss)
                    .wrapping_add(1);
                // The newest packet, so its slot is never one given back.
                let ref_ts = self
                    .rcv
                    .slot(self.rcv_highest)
                    .map_or(0, |s| s.timestamp_us());
                let deadline = self.playout.delivery_time_us(ref_ts).max(0) as u64;
                // Large tails may still be in flight. Defer declaring them until playout.
                if count > 16 && now_us < deadline {
                    self.tail_armed = true;
                    self.tail_deadline_us = deadline;
                } else if count as usize <= self.ring_slots {
                    if count <= 16 {
                        self.stats.tail_naks_triggered += u64::from(count);
                    }
                    self.record_loss_gap(now_us, first_miss, count, ref_ts);
                    self.rcv_highest = self.expected_tail_seq;
                    self.note_frame_cut(now_us);
                }
            }
        }

        if self.lossy {
            if !self.pending_fec_losses.is_empty() {
                self.flush_pending_fec_losses(now_us);
            }
            if !self.holes.is_empty() {
                self.expire_head(now_us);
            }

            // 3. Flush due sub-holdoff redundant NAK copies.
            if self
                .nak_copies
                .front()
                .is_some_and(|&(due, _)| due <= now_us)
            {
                self.flush_nak_copies(now_us);
            }
        }

        // 4. Periodic feedback & per-hole re-NAK check.
        let need_periodic_fb = self.report_due_us().is_some_and(|due| now_us >= due);
        let need_renak = self.lossy && self.has_due_renak(now_us);
        if self.fb_pending_immediate || need_renak || need_periodic_fb {
            self.emit_feedback(now_us, self.fb_pending_immediate || need_renak);
        }
        if self.lossy {
            if self.holes.is_empty() {
                self.settle_lossy();
            } else {
                self.refresh_hole_due_cache(now_us);
            }
        }
        if now_us >= self.rcv_trim_at_us {
            self.release_receive_memory(now_us);
        }
    }

    // Preserve feedback between video frames and across a lost ACK.
    // A new source or tail probe restarts feedback after a quiet spell.
    // (`FeedbackMode::Steady`; see `report_due_us`.)
    #[inline]
    fn feedback_due(&self) -> bool {
        self.rcv_init
            && (self.fb_pkts_since != 0
                || self.has_holes()
                || self.next_fb_us.saturating_sub(self.last_insert_us) <= 5 * FEEDBACK_INTERVAL_US)
    }

    /// A sender no longer answers requests for a packet older than this (µs).
    #[inline]
    fn late_limit_us(&self) -> u64 {
        self.cfg.latency_us + self.rtt.srtt_us() as u64 / 4 + self.rtt.rttvar_us() as u64 + 2_000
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

    /// Parameters the hole table's NAK schedule depends on.
    #[inline]
    fn due_keys(&self, iv: u64, min_rtt: i64, rw: u64) -> DueKeys {
        let srtt = self.rtt.srtt_us() as u64;
        DueKeys {
            iv,
            rw,
            srtt,
            min_rtt,
            tight: self.cfg.latency_us <= srtt * 2 + 5_000,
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
        let keys = self.due_keys(iv, min_rtt, rw);
        self.holes_min_due_us = self.holes.min_due_at(now_us, &keys);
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
            if !self.holes.contains(k) {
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
        self.note_report();
        self.fb_pending_immediate = false;
        self.fb_pkts_since = 0;
        self.next_fb_us = now_us + FEEDBACK_INTERVAL_US;
        if self.rcv_trim_at_us == u64::MAX {
            self.rcv_trim_at_us = self.next_receive_look(now_us);
        }

        if include_naks && self.has_holes() {
            let iv = self.renak_interval_us();
            let srtt = self.rtt.srtt_us() as u64;
            let min_rtt = self.rtt.min_rtt_us() as i64;
            let tight_copy = self.cfg.latency_us <= srtt * 3 + 10_000;
            let copy_gap = (srtt / 20).clamp(1_000, 5_000).min((srtt / 2).max(200));
            let keys = self.due_keys(iv, min_rtt, self.reorder_wait_us());

            // Pack up to 4 Feedback datagrams if > MAX_FEEDBACK_NAKS (64) isolated
            // holes are simultaneously due (e.g. 324 Mbit/s 4K @ 1-5% loss!), and
            // NEVER mutate a hole that didn't fit into a packet!
            //
            // `take_due` yields, in sequence order, exactly the holes a scan of
            // the whole table would NAK now: due, and not hopeless (a
            // retransmission could still arrive before TSBPD playout). Of more
            // than fit it takes those that have waited longest: thousands may
            // be due, and to look at all of them for each report is too much.
            let mut naks = std::mem::take(&mut self.naks_scratch);
            let due = self.holes.take_due(now_us, &keys, 4 * MAX_FEEDBACK_NAKS);
            let mut next = 0;
            let mut sent_any = false;
            for _pkt in 0..4 {
                naks.clear();
                while next < due.len() && naks.len() < MAX_FEEDBACK_NAKS {
                    let (k, idx) = due[next];
                    next += 1;
                    let h = self.holes.hole_mut(idx);
                    let seq = self
                        .rcv_unwrap_base_seq
                        .wrapping_add((k.wrapping_sub(self.rcv_unwrap_base_u64)) as u32);
                    let count = (h.end - k + 1) as u32;
                    if h.naks_sent == 0 && !h.is_outage {
                        self.win_net_lost += count as i32;
                    }
                    h.last_nak_us = now_us;
                    h.naks_sent = h.naks_sent.saturating_add(1);
                    let naks_sent = h.naks_sent;
                    self.holes.renaked(idx);
                    if tight_copy {
                        let copies = if (naks_sent >= 2 && self.rcv_loss_ppm >= 35_000)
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
            self.holes.finish_due(due, next);
            naks.clear();
            self.naks_scratch = naks;
            if sent_any {
                self.holes_due_dirty = true;
                return;
            }
        }

        self.queue_feedback_packet(now_us, &[]);
    }

    fn queue_feedback_packet(&mut self, now_us: u64, naks: &[(u32, u32)]) {
        // Build 64-bit SACK bitmap for `rcv_contig + 1 ..= rcv_contig + 64`
        // (skipping the 64-slot ring scan entirely on contiguous clean reception).
        let mut sack = 0u64;
        if self.rcv_init && seq_lt(self.rcv_contig, self.rcv_highest.wrapping_add(1)) {
            // No packet is stored above `rcv_highest`, so stop there. Stored
            // means `present`: a packet is stored by an insert, which raises
            // `rcv_highest` to it (or, behind the window, by the belated-FEC
            // cache), and a window retire (the one place `rcv_highest` moves
            // back) drops every payload. The sequence numbers a retire
            // leaves behind in the ring are not packets, below `rcv_highest`
            // or above it.
            let span = self.rcv_highest.wrapping_sub(self.rcv_contig);
            sack = self
                .rcv
                .present_bits(self.rcv_contig.wrapping_add(1), span.min(64));
        }
        let used = self
            .rcv_highest
            .wrapping_add(1)
            .wrapping_sub(self.rcv_start) as usize;
        let slots = if self.rcv.is_init() { self.ring_slots } else { 0 };
        let avail = slots.saturating_sub(used).min(u16::MAX as usize) as u16;

        let tag_len = if self.cfg.crypto.is_some() {
            AEAD_TAG_LEN
        } else {
            0
        };
        // Exact wire length: header, fixed feedback body, NAK ranges, tag.
        let body_len = 28 + naks.len().min(MAX_FEEDBACK_NAKS) * 8;
        let wire_len = COMMON_HDR_LEN + body_len + tag_len;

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
        let echo_delay_us = now_us
            .saturating_sub(self.last_echo_rx_us)
            .min(u32::MAX as u64) as u32;
        let (contig, echo) = (self.rcv_contig, self.last_echo_ts_us);
        let (loss, burst) = (self.rcv_loss_ppm, self.rcv_burst_fp8);
        let crypto = &self.cfg.crypto;
        let ctrl = (
            &mut self.ctrl_small,
            &mut self.ctrl_queue,
            &mut self.ctrl_spare,
        );
        queue_ctrl(ctrl, self.last_rx_path, wire_len, |buf| {
            hdr.encode(buf);
            let written = Feedback::encode_parts(
                contig,
                echo,
                echo_delay_us,
                sack,
                loss,
                burst,
                avail,
                naks,
                &mut buf[COMMON_HDR_LEN..],
            );
            debug_assert_eq!(written, Some(body_len));
            if let Some(crypto) = crypto {
                let mut aad = [0u8; COMMON_HDR_LEN];
                aad.copy_from_slice(&buf[..COMMON_HDR_LEN]);
                let tag = crypto.encrypt_in_place(
                    hdr.conn_id,
                    fseq,
                    PacketType::Feedback as u8,
                    &aad,
                    &mut buf[COMMON_HDR_LEN..COMMON_HDR_LEN + body_len],
                );
                buf[COMMON_HDR_LEN + body_len..].copy_from_slice(&tag);
            }
        });
        self.feedback_sent += 1;
    }

    fn queue_rtt_sync(&mut self, now_us: u64) {
        self.rtt_sync_pending = false;
        self.last_rtt_sync_us = now_us;
        let hdr = CommonHeader {
            pkt_type: PacketType::PathProbe,
            flags: 0,
            path_id: 0,
            payload_len: 0,
            conn_id: self.cfg.peer_conn_id,
            seq: self.rtt.srtt_us(),
            timestamp_us: self.rtt.rttvar_us(),
        };
        let ctrl = (
            &mut self.ctrl_small,
            &mut self.ctrl_queue,
            &mut self.ctrl_spare,
        );
        queue_ctrl(ctrl, 0, COMMON_HDR_LEN, |buf| {
            hdr.encode(buf);
        });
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
        let mut advanced = false;
        while let Some(&(first, h)) = self.holes.first() {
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
            while self.rcv.present(self.rcv_contig) {
                self.rcv_contig = self.rcv_contig.wrapping_add(1);
            }
            self.fec_dec
                .evict_before(self.rcv_start.wrapping_sub(self.fec_keep_back() as u32));
            self.reclaim_rcv();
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
                loss < 1_000 && jitter_ok && !self.has_holes()
            }
        }
    }

    /// Borrows the next deliverable media packet directly from the receive
    /// ring without copying (dropping expired holes past TSBPD playout).
    pub fn recv_packet_with<R>(
        &mut self,
        now_us: u64,
        f: impl FnOnce(DeliveredPacket, &[u8]) -> R,
    ) -> Option<R> {
        if !self.rcv_init {
            return None;
        }
        if self.lossy && !self.pending_fec_losses.is_empty() {
            self.flush_pending_fec_losses(now_us);
        }
        self.deliver_head(now_us, f)
    }

    /// Delivers every packet that is ready at `now_us`, up to `max`, in one
    /// call: exactly the packets, order, release times and side effects of
    /// calling [`recv_packet_with`](Self::recv_packet_with) until it returns
    /// `None` (or `max` times). Returns the number delivered.
    ///
    /// All fragments of a frame become due together, so a caller that drains
    /// with this and refreshes its timer once per batch (instead of once per
    /// packet) does the per-session bookkeeping once per frame. A return
    /// value equal to `max` means more may be ready: call again (after
    /// serving other sessions, if fairness matters).
    pub fn recv_batch_with(
        &mut self,
        now_us: u64,
        max: usize,
        mut f: impl FnMut(DeliveredPacket, &[u8]),
    ) -> usize {
        if !self.rcv_init || max == 0 {
            return 0;
        }
        // Nothing in the loop adds a pending FEC loss, so once is enough.
        if self.lossy && !self.pending_fec_losses.is_empty() {
            self.flush_pending_fec_losses(now_us);
        }
        let mut n = 0;
        while n < max && self.deliver_head(now_us, &mut f).is_some() {
            n += 1;
        }
        n
    }

    /// Expires a due head hole, then delivers the head packet if it is
    /// present and released (TSBPD deadline reached, or immediate mode).
    #[inline]
    fn deliver_head<R>(
        &mut self,
        now_us: u64,
        f: impl FnOnce(DeliveredPacket, &[u8]) -> R,
    ) -> Option<R> {
        if self.has_holes() {
            self.expire_head(now_us);
        }
        if let Some(&s) = self.rcv.get(self.rcv_start) {
            let meta = s.meta();
            let due = self.playout.delivery_time_us(meta.timestamp_us);
            if (now_us as i64) < due && !self.is_immediate_now() {
                return None;
            }
            let (prio, _) = Priority::from_flags(meta.flags);
            let plen = meta.payload_len as usize;
            let info = DeliveredPacket {
                conn_id: self.cfg.local_conn_id,
                seq: s.seq(),
                frame_id: meta.frame_id,
                frag_idx: meta.frag_idx,
                frag_count: meta.frag_count,
                priority: prio,
                len: plen,
                sender_ts_us: meta.timestamp_us,
                delivery_us: due,
                recovered_by_fec: s.fec_recovered(),
                retransmitted: s.retransmitted(),
            };
            self.rcv.deliver_from(&s);
            let ret = f(info, self.rcv.payload(&s));
            self.buffered -= 1;
            // The packet stays stored so sliding-window RLNC repairs spanning
            // across `rcv_start` can still subtract it in O(1); `reclaim_rcv`
            // lets go of it `fec_keep_back + 64` packets later.
            self.rcv_start = self.rcv_start.wrapping_add(1);
            if seq_lt(self.rcv_contig, self.rcv_start) {
                self.rcv_contig = self.rcv_start;
            }
            if self.lossy && self.fec_dec.active_pivots() > 0 {
                self.fec_dec
                    .evict_before(self.rcv_start.wrapping_sub(self.fec_keep_back() as u32));
            }
            self.reclaim_rcv();
            return Some(ret);
        }

        None
    }

    /// When [`on_timer`](Self::on_timer) next frees receive memory, if the
    /// stream has stopped: nothing else wakes the session then. `None` while
    /// it goes on, which needs no wake-up for this, and when everything has
    /// been freed. An engine folds this into its timer, or an idle session
    /// keeps the memory its last burst took.
    pub fn next_receive_reclaim_us(&self) -> Option<u64> {
        (self.rcv_trim_at_us != u64::MAX && self.report_due_us().is_none())
            .then_some(self.rcv_trim_at_us)
    }

    /// Next wake-up timestamp (µs) needed by timers, pacer, or TSBPD delivery.
    /// (Releasing a silent peer's unacknowledged packets by age is not a
    /// wake-up, nor is freeing receive memory: see
    /// [`next_send_reclaim_us`](Self::next_send_reclaim_us) and
    /// [`next_receive_reclaim_us`](Self::next_receive_reclaim_us).)
    pub fn next_timeout_us(&self, now_us: u64) -> Option<u64> {
        let mut t: Option<u64> = None;
        let mut min = |v: u64| t = Some(t.map_or(v, |cur| cur.min(v)));

        if self.is_immediate_now() && self.buffered > 0 {
            if self.rcv.present(self.rcv_start) {
                return Some(now_us);
            }
        }
        if self.has_ctrl() || self.fb_pending_immediate {
            return Some(now_us);
        }
        if self.tx_used {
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
        }
        if self.tail_armed {
            min(self.tail_deadline_us);
        }
        if self.lossy {
            if let Some(&(due, _)) = self.nak_copies.front() {
                min(due);
            }
        }
        if self.rcv_init {
            if let Some(due) = self.report_due_us() {
                min(due);
            }
            if self.has_holes() {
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
                    let keys = self.due_keys(iv, min_rtt, rw);
                    let due = self.holes.peek_min_due(now_us, &keys);
                    if due < u64::MAX {
                        min(due);
                    }
                }
            }
            // Next delivery deadline (immediate when head is ready in Immediate mode).
            if let Some(s) = self.rcv.get(self.rcv_start) {
                min(self.playout.delivery_time_us(s.timestamp_us()).max(0) as u64);
            } else if self.lossy {
                if let Some((_, h)) = self.holes.first() {
                    min(h.deadline_us.max(0) as u64);
                }
            }
        }
        t
    }

    /// When to call again, for a caller that sleeps until then:
    /// [`next_timeout_us`](Self::next_timeout_us), or earlier if the rest of
    /// the queued frames may leave before it.
    ///
    /// While a frame waits for the pacer, `next_timeout_us` is the moment a
    /// whole pacing quantum may leave. The last batch of a frame gains
    /// nothing by that wait and the frame is complete only with it, so this
    /// names the moment all of it may leave, the proactive repairs that go
    /// with it included: half a quantum (0.17 ms at the default 350 us)
    /// earlier on average for a frame without repairs, less with them. It is
    /// never more ahead of the pacer than any other batch, and asks for no
    /// more wakes than `next_timeout_us`: what is left is counted generously,
    /// and a batch that would not be the last waits as before.
    pub fn next_wake_us(&self, now_us: u64) -> Option<u64> {
        let at = self.next_timeout_us(now_us)?;
        if at <= now_us || !self.tx_used {
            return Some(at);
        }
        let left = self.snd_next_seq.wrapping_sub(self.snd_next_new) as usize;
        let repairs = self.snd_proactive_repairs.len();
        if left + repairs == 0 {
            return Some(at);
        }
        let bytes = self.unsent_wire_bytes(left, repairs);
        Some(at.min(self.pacer.next_send_all_us(now_us, bytes)))
    }

    /// What the pacer will count, at most, until the queued frames are out:
    /// `left` packets of them, the `repairs` that wait, those that sending
    /// the rest will add, and the copies of all these for a second path.
    fn unsent_wire_bytes(&self, left: usize, mut repairs: usize) -> usize {
        let slot = |seq: u32| self.snd.get(seq as usize & self.snd_mask);
        let next = slot(self.snd_next_new).filter(|_| left > 0);
        let prio = match (next, self.snd_proactive_repairs.front()) {
            (Some(s), _) => s.priority(),
            (None, Some(r)) => r.priority,
            (None, None) => Priority::Ref,
        };
        if let Some(next) = next {
            let ppm = u64::from(self.target_proactive_fec_ppm(prio));
            if ppm > 0 {
                let last = slot(self.snd_next_seq.wrapping_sub(1)).unwrap_or(next);
                let frames = last.frame_id.wrapping_sub(next.frame_id) as usize;
                let frames = frames.min(left - 1) + 1;
                let credit = u64::from(self.fec_credit) + left as u64 * ppm;
                // As `maybe_schedule_proactive_fec` will: one repair for each
                // million, and at the end of a frame those that close it, or
                // one for 350,000.
                repairs += if self.closes_tails() {
                    let frags = next.frag_count.max(last.frag_count);
                    (credit / 1_000_000) as usize + frames * self.tail_repairs(frags)
                } else {
                    ((credit + frames as u64 * 650_000) / 1_000_000) as usize
                };
            }
        }
        let each = MEDIA_HDR_LEN + self.cfg.max_payload + AEAD_TAG_LEN + 28;
        ((left + repairs) * each + repairs * META_PREFIX_LEN) * self.paths.copies(prio)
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
        s.snd.clear(1);
        assert!(s.emit_repair(101, job, &mut buf).is_none());
        s.snd_first = 3;
        assert!(s.emit_repair(102, job, &mut buf).is_none());
    }

    /// A repair about packets the sender cannot have sent yet is counted and
    /// dropped; one about packets a ring ahead still waits for them.
    #[test]
    fn repairs_beyond_any_send_window_stay_out_of_the_decoder() {
        const RING: u32 = 1024;
        let start = u32::MAX - 100; // The window crosses the sequence wrap.
        let mut s = Session::new(SessionConfig {
            ring_slots: RING as usize,
            ..SessionConfig::default()
        });
        assert!(s.start_receiver_at(start));
        let mut feed = |ahead: u32, win_len: u16| {
            let mut d = vec![0x5A; MEDIA_HDR_LEN + 200];
            RepairHeader {
                common: CommonHeader {
                    pkt_type: PacketType::CodedRepair,
                    flags: 0,
                    path_id: 0,
                    payload_len: 200,
                    conn_id: 1,
                    seq: 0,
                    timestamp_us: 0,
                },
                win_base: start.wrapping_add(ahead),
                win_len,
                seed: 7,
            }
            .encode(&mut d)
            .unwrap();
            assert!(s.on_datagram(1_000, &mut d));
            (s.fec_dec.active_pivots(), s.stats().out_of_window)
        };
        assert_eq!(feed(2 * RING - 255, 256), (0, 1), "the last packet is too far");
        for far in [2 * RING, 100_000, 1 << 30, i32::MAX as u32 - 255] {
            assert_eq!(feed(far, 256).0, 0, "{far}");
        }
        assert_eq!(feed(2 * RING - 256, 256), (1, 5));
        assert_eq!(feed(0, 256), (2, 5));
        assert_eq!(feed(RING, 32), (3, 5));
    }

    /// A caller that skips the idle polls and reports the idle time instead
    /// gets the schedule of one that polls all the time; one that does
    /// neither starts the next frame with a quantum of old credit.
    #[test]
    fn note_tx_idle_stands_in_for_an_idle_poll() {
        let run = |idle_poll: bool, note: bool| {
            let mut s = Session::new(SessionConfig {
                latency_us: 1_000,
                max_bw_bps: 62_500_000,
                pacer_quantum_us: 350,
                fec_mode: FecMode::Off,
                ..SessionConfig::default()
            });
            s.seed_rtt_us(13_000);
            let mut out = [0u8; MAX_DATAGRAM_LEN];
            let mut sent = Vec::new();
            let mut drain = |s: &mut Session, now: u64| {
                while let Some((_, n)) = s.poll_transmit(now, &mut out) {
                    sent.push((now, n));
                }
            };
            for frame in 0..3u32 {
                let t0 = u64::from(frame) * 40_000 + 7;
                if note {
                    s.note_tx_idle(t0 - 1);
                }
                s.send_frame(t0, frame, Priority::Ref, &[1; 40 * 1316]);
                // Three quanta: polled until the last packet, not beyond.
                for step in 0..3 {
                    drain(&mut s, t0 + step * 350);
                }
                // Nobody answers: the tail stays open.
                assert!(s.has_tx_work());
                if idle_poll {
                    drain(&mut s, t0 + 20_000);
                }
            }
            assert_eq!(sent.len(), 3 * 40);
            sent
        };
        let polled = run(true, false);
        assert_eq!(run(false, true), polled);
        assert_ne!(run(false, false), polled);

        // A timeline that still runs is kept: no packet leaves earlier for it.
        let mut p = Pacer::new(62_500_000, 350);
        for _ in 0..40 {
            p.on_sent(10, 1384);
        }
        let next = p.next_send_us(10);
        let mut s = Session::new(SessionConfig::default());
        s.pacer = p;
        s.note_tx_idle(next - 1);
        assert_eq!(s.pacer.next_send_us(10), next);
    }
}
