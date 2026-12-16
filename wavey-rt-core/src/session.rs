//! Sans-I/O `wavey-rt` session uniting:
//! - Frame-native media fragmentation & reassembly with priority (`Audio > Idr > Ref > NonRef`)
//! - Instant frame-tail loss detection via `frag_count` (eliminates SRT's 41.7 ms tail blind spot)
//! - Closed-loop Adaptive Sliding-Window Convolutional RLNC FEC + Coded ARQ
//! - Redundant sub-holdoff NAKs + asymmetric RTT readouts + 1-second min-delay crystal drift
//! - AES-128-GCM with preconfigured directional keys
//! - Native Connection-ID multipath bonding & zero-copy `recv_with` delivery

use crate::crypto::{SessionCrypto, AEAD_TAG_LEN};
use crate::fec::{encode_repair, seq_lt, FecDecoder, SourceMeta, MAX_PAYLOAD_LEN, MAX_SYMBOL_LEN};
use crate::pacer::{Pacer, DEFAULT_QUANTUM_US};
use crate::path::{PathManager, PathPolicy};
use crate::rtt::{PlayoutClock, RttEstimator};
use crate::wire::{
    CommonHeader, Feedback, PacketType, Priority, RepairHeader, SourceHeader, COMMON_HDR_LEN,
    DEFAULT_MTU_PAYLOAD, MAX_FEEDBACK_NAKS, MEDIA_HDR_LEN,
};
use std::collections::{BTreeMap, VecDeque};

/// Default ring buffer slots (power of 2; holds ~680 ms at 160 Mbit/s or ~1.35 s at 80 Mbit/s).
pub const DEFAULT_RING_SLOTS: usize = 16_384;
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

/// A flat power-of-2 ring slot for the sender.
struct SndSlot {
    occupied: bool,
    seq: u32,
    meta: SourceMeta,
    origin_us: u64,
    last_tx_us: u64,
    rexmits: u16,
    data: Vec<u8>,
}

impl SndSlot {
    fn empty() -> Self {
        Self {
            occupied: false,
            seq: 0,
            meta: SourceMeta::default(),
            origin_us: 0,
            last_tx_us: 0,
            rexmits: 0,
            data: Vec::new(),
        }
    }
}

/// A flat power-of-2 ring slot for the receiver.
struct RcvSlot {
    occupied: bool,
    dropped: bool,
    seq: u32,
    meta: SourceMeta,
    fec_recovered: bool,
    retransmitted: bool,
    data: Vec<u8>,
}

impl RcvSlot {
    fn empty() -> Self {
        Self {
            occupied: false,
            dropped: false,
            seq: 0,
            meta: SourceMeta::default(),
            fec_recovered: false,
            retransmitted: false,
            data: Vec::new(),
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
    deadline_us: i64,
    naks_sent: u16,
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
    snd_mask: usize,
    snd_first: u32,
    snd_next_new: u32,
    snd_next_seq: u32,
    /// Direct ARQ retransmit queue `(due_us, seq, priority)`.
    snd_rexmit: VecDeque<(u64, u32, Priority)>,
    /// Last-chance copy queue `(due_us, seq, priority)`.
    snd_copies: VecDeque<(u64, u32, Priority)>,
    /// Coded repair queue (proactive FEC + reactive coded ARQ).
    snd_repairs: VecDeque<PendingRepair>,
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
    rcv_mask: usize,
    rcv_init: bool,
    last_insert_us: u64,
    buffered: usize,
    rcv_start: u32,
    rcv_contig: u32,
    rcv_highest: u32,
    /// Active missing sequence holes keyed by unwrapped monotonic seq.
    holes: BTreeMap<u64, Hole>,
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
    win_lost: u32,
    rcv_loss_ppm: u32,
    rcv_burst_fp8: u16,
    /// Decaying observed reorder delay (µs) for non-retransmitted out-of-order
    /// arrivals (avoids spurious NAKs on jittery paths while staying 0 on clean
    /// ordered paths).
    observed_reorder_us: u64,
    last_reorder_decay_us: u64,
    /// Preallocated queue for control datagrams ready to leave immediately.
    ctrl_queue: VecDeque<(u8, Vec<u8>)>,
    /// Spare control buffers to avoid allocations on feedback packets.
    ctrl_spare: Vec<Vec<u8>>,
    /// Sender-to-receiver RTT synchronization via 16-byte `PathProbe` packets.
    last_rtt_sync_us: u64,
    rtt_sync_pending: bool,
    /// Reusable buffer for collecting FEC recoveries inside `on_datagram`.
    fec_recovered_tmp: Vec<(u32, SourceMeta, Vec<u8>)>,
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
            snd_mask: slots - 1,
            snd_first: 0,
            snd_next_new: 0,
            snd_next_seq: 0,
            snd_rexmit: VecDeque::with_capacity(128),
            snd_copies: VecDeque::with_capacity(128),
            snd_repairs: VecDeque::with_capacity(64),
            fec_credit: 0,
            repair_seed: 1,
            repair_pkt_seq: 1,
            peer_loss_ppm: 0,
            peer_burst_fp8: 256,
            snd_tail_open: false,
            snd_tail_last_us: 0,
            snd_tail_probes: 0,
            rcv_ring,
            rcv_mask: slots - 1,
            rcv_init: false,
            last_insert_us: 0,
            buffered: 0,
            rcv_start: 0,
            rcv_contig: 0,
            rcv_highest: 0,
            holes: BTreeMap::new(),
            nak_copies: VecDeque::with_capacity(128),
            expected_tail_seq: 0,
            tail_armed: false,
            tail_deadline_us: u64::MAX,
            fec_dec: FecDecoder::new(),
            last_proactive_repair_us: 0,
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
            win_lost: 0,
            rcv_loss_ppm: 0,
            rcv_burst_fp8: 256,
            observed_reorder_us: 0,
            last_reorder_decay_us: 0,
            ctrl_queue: VecDeque::with_capacity(16),
            ctrl_spare: Vec::with_capacity(16),
            last_rtt_sync_us: 0,
            rtt_sync_pending: false,
            fec_recovered_tmp: Vec::with_capacity(16),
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

            let slot = &mut self.snd_ring[(seq as usize) & self.snd_mask];
            slot.occupied = true;
            slot.seq = seq;
            slot.origin_us = now_us;
            slot.last_tx_us = 0;
            slot.rexmits = 0;
            slot.meta = SourceMeta {
                payload_len: chunk.len() as u16,
                frame_id,
                frag_idx: frag_idx as u16,
                frag_count: frag_count as u16,
                timestamp_us: ts32,
                flags,
            };
            slot.data.clear();
            slot.data.extend_from_slice(chunk);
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
        let slot = &mut self.snd_ring[(seq as usize) & self.snd_mask];
        slot.occupied = true;
        slot.seq = seq;
        slot.origin_us = now_us;
        slot.last_tx_us = 0;
        slot.rexmits = 0;
        slot.meta = SourceMeta {
            payload_len: payload.len() as u16,
            frame_id,
            frag_idx,
            frag_count,
            timestamp_us: now_us as u32,
            flags: priority.to_flags(false),
        };
        slot.data.clear();
        slot.data
            .extend_from_slice(&payload[..slot.meta.payload_len as usize]);
        Ok(seq)
    }

    fn reclaim_expired_send(&mut self, now_us: u64) {
        let keep_us = self.cfg.latency_us.saturating_mul(2).max(500_000);
        while self.snd_first != self.snd_next_new {
            let slot = &self.snd_ring[(self.snd_first as usize) & self.snd_mask];
            if !slot.occupied || now_us.saturating_sub(slot.origin_us) > keep_us {
                self.snd_ring[(self.snd_first as usize) & self.snd_mask].occupied = false;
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
                let immediate = self.cfg.delivery_mode == DeliveryMode::Immediate;
                let tight_latency = self.cfg.latency_us <= srtt.saturating_mul(2) + 5_000;
                if immediate && priority == Priority::Audio {
                    // Ultra-low-latency audio (1 ms Opus / PCM): sliding window W=32
                    // heals single & burst-4 packet drops in flight at 0 RTT with
                    // 2x-6x less overhead than per-packet RaptorQ duplication!
                    let burst = (self.peer_burst_fp8 as u32).max(256);
                    let burst_extra = (((burst - 256) as u64 * 115_000) / 256) as u32;
                    let base = (p * 250) / 100 + 125_000 + burst_extra;
                    base.clamp(150_000, 500_000)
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
        let threshold = if multi_frag_end { 550_000 } else { 1_000_000 };
        while self.fec_credit >= threshold && self.snd_repairs.len() < MAX_PENDING_REPAIRS {
            self.fec_credit = self.fec_credit.saturating_sub(1_000_000);
            let avail = last_sent_seq.wrapping_sub(self.snd_first).wrapping_add(1) as usize;
            let w = (self.cfg.fec_window as usize).min(avail).max(1) as u16;
            let win_base = last_sent_seq.wrapping_sub((w - 1) as u32);
            let seed = self.next_seed();
            self.snd_repairs.push_back(PendingRepair {
                due_us: now_us,
                win_base,
                win_len: w,
                seed,
                reactive: false,
                priority: prio,
            });
            if multi_frag_end {
                break;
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
        let rto = srtt + 4 * self.rtt.rttvar_us() as u64 + 2_000;
        let deadline = s.origin_us.saturating_add(self.cfg.latency_us);
        let latest = deadline.saturating_sub(rto);
        let wait = if self.snd_tail_probes == 0 {
            (rto + FEEDBACK_INTERVAL_US + 5_000)
                .min(self.cfg.latency_us / 2)
                .max(FEEDBACK_INTERVAL_US + 6_000)
        } else {
            rto.max(4_000)
        };
        let min_gap = if self.snd_tail_probes == 0 {
            (self.rtt.srtt_us() as u64 / 2).max(FEEDBACK_INTERVAL_US + 6_000)
        } else {
            (self.rtt.srtt_us() as u64 / 2).max(4_000)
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
    /// 1. Urgent control packets (`Feedback` / `PathProbe`) — unpaced.
    /// 2. Reactive coded ARQ repairs & direct retransmissions — paced, zero-quantum wake.
    /// 3. Last-chance retransmission copies — paced, zero-quantum wake.
    /// 4. Proactive sliding-window FEC symbols — paced.
    /// 5. New `SourceData` packets — paced.
    pub fn poll_transmit(&mut self, now_us: u64, out: &mut [u8]) -> Option<(u8, usize)> {
        // 1. Control queue (Feedback / Probes): never delayed by media pacer.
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
        if let Some(pos) = self
            .snd_repairs
            .iter()
            .position(|r| r.reactive && r.due_us <= now_us)
        {
            let r = self.snd_repairs.remove(pos).unwrap();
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

        // 5. Proactive sliding-window FEC symbols due now.
        if let Some(pos) = self
            .snd_repairs
            .iter()
            .position(|r| !r.reactive && r.due_us <= now_us)
        {
            let r = self.snd_repairs.remove(pos).unwrap();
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
        let plen = slot.data.len();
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
        out[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen].copy_from_slice(&slot.data);

        self.finish_media(dup_path, &mut out[..wire_len], hdr.common);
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
                let s = &snd_ring[(seq as usize) & snd_mask];
                (s.occupied && s.seq == seq).then_some((s.meta, s.data.as_slice()))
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
                if common.flags == 0 && (200..10_000_000).contains(&common.seq) {
                    self.rtt.update(common.seq as u64);
                }
                true
            }
            PacketType::Handshake | PacketType::Close => true,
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
        if let Some(crypto) = &self.cfg.crypto {
            let mut aad = [0u8; MEDIA_HDR_LEN];
            aad.copy_from_slice(&dgram[..MEDIA_HDR_LEN]);
            aad[0] &= !1;
            let mut tag = [0u8; AEAD_TAG_LEN];
            tag.copy_from_slice(&dgram[MEDIA_HDR_LEN + plen..MEDIA_HDR_LEN + plen + AEAD_TAG_LEN]);
            if !crypto.decrypt_in_place(
                self.cfg.local_conn_id,
                common.seq,
                PacketType::SourceData as u8,
                &aad,
                &mut dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen],
                &tag,
            ) {
                return false;
            }
        }

        let is_rexmit = sh.is_retransmitted();
        if !is_rexmit {
            self.last_echo_ts_us = common.seq;
            self.last_echo_rx_us = now_us;
            self.last_rx_path = common.path_id;
            self.playout.observe(now_us, common.timestamp_us);
        }
        self.stats.pkts_recv += 1;
        self.stats.bytes_recv += plen as u64;
        self.fb_pkts_since += 1;

        let seq = common.seq;
        let meta = sh.to_source_meta();

        let inserted = self.insert_rcv_packet(
            now_us,
            seq,
            meta,
            &dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen],
            false,
            is_rexmit,
        );

        // If pending FEC pivot equations exist, feed this source packet in for
        // a possible domino cascade!
        if inserted && self.fec_dec.active_pivots() > 0 {
            self.fec_recovered_tmp.clear();
            let tmp = &mut self.fec_recovered_tmp;
            self.fec_dec.on_source_received(
                seq,
                meta,
                &dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + plen],
                |rseq, rmeta, rpay| tmp.push((rseq, rmeta, rpay.to_vec())),
            );
            let recovered = std::mem::take(&mut self.fec_recovered_tmp);
            for (rseq, rmeta, rpay) in &recovered {
                if self.insert_rcv_packet(now_us, *rseq, *rmeta, rpay, true, false) {
                    self.stats.pkts_fec_recovered += 1;
                }
            }
            self.fec_recovered_tmp = recovered;
            self.fec_recovered_tmp.clear();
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
        if !rh.is_reactive() {
            self.last_proactive_repair_us = now_us;
        }
        self.last_rx_path = common.path_id;

        let rcv_ring = &self.rcv_ring;
        let rcv_mask = self.rcv_mask;
        let rcv_start = self.rcv_start;
        self.fec_recovered_tmp.clear();
        let tmp = &mut self.fec_recovered_tmp;
        self.fec_dec.on_repair(
            rh.win_base,
            rh.win_len,
            rh.seed,
            &dgram[MEDIA_HDR_LEN..MEDIA_HDR_LEN + sym_len],
            |seq| {
                // Keep recently delivered packets readable in `rcv_ring` so sliding-window
                // RLNC repairs spanning across `rcv_start` (especially in Immediate mode!)
                // subtract already-delivered packets cleanly in O(1)!
                let s = &rcv_ring[(seq as usize) & rcv_mask];
                (s.occupied && !s.dropped && s.seq == seq).then_some((s.meta, s.data.as_slice()))
            },
            |seq| seq_lt(seq, rcv_start),
            |rseq, rmeta, rpay| tmp.push((rseq, rmeta, rpay.to_vec())),
        );
        let recovered = std::mem::take(&mut self.fec_recovered_tmp);
        for (rseq, rmeta, rpay) in &recovered {
            if self.insert_rcv_packet(now_us, *rseq, *rmeta, rpay, true, false) {
                self.stats.pkts_fec_recovered += 1;
            }
        }
        self.fec_recovered_tmp = recovered;
        self.fec_recovered_tmp.clear();
        true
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
        self.fec_dec.clear();
        true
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
            self.holes.insert(key + 1, hole);
        }
        Some(hole)
    }

    fn insert_rcv_packet(
        &mut self,
        now_us: u64,
        seq: u32,
        meta: SourceMeta,
        payload: &[u8],
        fec_recovered: bool,
        retransmitted: bool,
    ) -> bool {
        if meta.frag_idx >= meta.frag_count
            || payload.len() != meta.payload_len as usize
            || payload.len() > self.cfg.max_payload
            || meta.flags & !6 != 0
        {
            return false;
        }
        if !self.rcv_init {
            self.rcv_init = true;
            self.rcv_highest = self.rcv_start.wrapping_sub(1);
            if fec_recovered || retransmitted {
                self.playout.observe(now_us, meta.timestamp_us);
            }
        }

        if seq_lt(seq, self.rcv_start) {
            self.stats.pkts_belated += 1;
            return false;
        }
        let off = seq.wrapping_sub(self.rcv_start) as usize;
        // With no playable data left, retire a stale window in constant time.
        // Leave headroom for new originals while the first gap is pending.
        if off >= self.rcv_ring.len() / 2
            && self.buffered == 0
            && !fec_recovered
            && now_us.saturating_sub(self.last_insert_us) >= self.cfg.latency_us
        {
            self.stats.pkts_dropped += off as u64;
            self.holes.clear();
            self.nak_copies.clear();
            self.fec_dec.clear();
            self.tail_armed = false;
            self.rcv_start = seq;
            self.rcv_contig = seq;
            self.rcv_highest = seq.wrapping_sub(1);
            self.rcv_unwrap_base_seq = seq;
            self.rcv_unwrap_base_u64 = 1u64 << 32;
            self.fb_pending_immediate = true;
        } else if off >= self.rcv_ring.len() {
            self.stats.out_of_window += 1;
            return false;
        }
        let idx = (seq as usize) & self.rcv_mask;
        let slot = &mut self.rcv_ring[idx];
        if slot.occupied && slot.seq == seq {
            self.stats.pkts_dup += 1;
            return false;
        }
        slot.occupied = true;
        self.buffered += 1;
        self.last_insert_us = now_us;
        slot.dropped = false;
        slot.seq = seq;
        slot.meta = meta;
        slot.fec_recovered = fec_recovered;
        slot.retransmitted = retransmitted;
        slot.data.clear();
        slot.data.extend_from_slice(payload);

        // Update frame-tail expectation from `frag_count` (instant tail-loss detection!).
        // Refresh `tail_deadline_us` as packets of the frame keep arriving so we
        // only trigger after `TAIL_GRACE_US.max(reorder_wait)` of actual silence!
        if seq_lt(self.rcv_highest, seq) {
            let rem = (meta.frag_count - 1 - meta.frag_idx) as u32;
            self.expected_tail_seq = seq.wrapping_add(rem);
            self.tail_armed = rem > 0;
            self.tail_deadline_us = now_us + TAIL_GRACE_US.max(self.reorder_wait_us());
        }

        // Remove from holes if this fills a gap; distinguish confirmed loss
        // (healed by FEC before NAK) from pure reordering (original arrival).
        let key = self.unwrap_rcv_seq(seq);
        if let Some(h) = self.take_hole(key) {
            if fec_recovered {
                if h.naks_sent == 0 {
                    self.win_lost += 1;
                }
            } else if retransmitted {
                // First-NAK retransmission yields an exact receiver-side RTT sample.
                if h.naks_sent == 1 {
                    let s = now_us.saturating_sub(h.last_nak_us);
                    if (200..5_000_000).contains(&s) {
                        self.rtt.update(s);
                    }
                }
            } else {
                // Reordered original arrival, NOT a loss!
                if h.naks_sent > 0 {
                    self.win_lost = self.win_lost.saturating_sub(1);
                }
                let reord = now_us.saturating_sub(h.detected_us);
                if reord < 50_000 {
                    self.observed_reorder_us = self.observed_reorder_us.max(reord);
                }
            }
        }
        // Decay observed_reorder_us with ~5s half-life so clean spells return to 0.
        if self.observed_reorder_us > 0
            && now_us.saturating_sub(self.last_reorder_decay_us) >= 1_000_000
        {
            self.observed_reorder_us = (self.observed_reorder_us * 3) / 4;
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
                self.record_loss_stats(1, 0);
            }
            self.rcv_highest = seq;
            if self.tail_armed && !seq_lt(self.rcv_highest, self.expected_tail_seq) {
                self.tail_armed = false;
                self.tail_deadline_us = u64::MAX;
            }
        }

        // Advance contiguous ACK point.
        while {
            let s = &self.rcv_ring[(self.rcv_contig as usize) & self.rcv_mask];
            s.occupied && s.seq == self.rcv_contig
        } {
            self.rcv_contig = self.rcv_contig.wrapping_add(1);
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
            let max_wait = (self.cfg.latency_us / 3).min(28_000);
            ((self.observed_reorder_us * 3) / 2 + 500).min(max_wait)
        } else {
            0
        }
    }

    fn record_loss_gap(&mut self, _now_us: u64, first_missing: u32, count: u32, ref_ts32: u32) {
        let count = count.min(self.rcv_ring.len() as u32);
        // Only increment expected here; `win_lost` is credited when a hole is
        // actually confirmed lost (first NAK sent, FEC-recovered, or expired),
        // keeping loss rate 0% on jitter/reordering-only links!
        self.record_loss_stats(count + 1, 0);
        if self.observed_reorder_us < 1_000 && count <= 16 {
            // EWMA burst length (8.8 fixed point, bounded to realistic bursts).
            let burst_sample = count * 256;
            self.rcv_burst_fp8 = ((self.rcv_burst_fp8 as u32 * 7 + burst_sample) / 8) as u16;
        }

        let deadline = self.playout.delivery_time_us(ref_ts32);
        // When proactive sliding-window FEC is actively arriving, hold the
        // initial NAK for a brief grace window (1.5–3.5 ms) so in-band repair
        // symbols can heal the hole at 0 RTT without sending a premature NAK!
        // Likewise, if real packet reordering has been observed (e.g. Set E
        // jitter paths), hold the first NAK by 1.5x observed reorder delay.
        let proactive_active = self.last_proactive_repair_us > 0
            && _now_us.saturating_sub(self.last_proactive_repair_us) < 100_000;
        let reorder_wait = self.reorder_wait_us();
        let fec_wait = if proactive_active {
            let srtt = self.rtt.srtt_us() as u64;
            (srtt / 12).clamp(1_500, 3_500)
        } else {
            0
        };
        let hold_us = reorder_wait.max(fec_wait);
        let first_nak_at = _now_us + hold_us;
        let first_key = self.unwrap_rcv_seq(first_missing);
        // The sender accepts at most 2048 sequences per NAK range.
        for i in (0..count).step_by(2048) {
            self.holes.insert(
                first_key + u64::from(i),
                Hole {
                    end: first_key + u64::from((i + 2048).min(count) - 1),
                    detected_us: _now_us,
                    last_nak_us: first_nak_at,
                    deadline_us: deadline,
                    naks_sent: 0,
                },
            );
        }
        if hold_us == 0 {
            self.fb_pending_immediate = true;
        }
    }

    #[inline]
    fn record_loss_stats(&mut self, expected_inc: u32, lost_inc: u32) {
        self.win_expected += expected_inc;
        self.win_lost += lost_inc;
        // Fast cold-start reaction on the first observed loss so adaptive
        // proactive RLNC engages immediately instead of waiting 256 packets.
        if self.rcv_loss_ppm == 0 && self.win_lost > 0 && self.win_expected >= 32 {
            let sample =
                (self.win_lost as u64 * 1_000_000 / self.win_expected as u64).min(1_000_000) as u32;
            self.rcv_loss_ppm = sample.max(5_000);
            self.fb_pending_immediate = true;
        }
        if self.win_expected >= 256 {
            let sample =
                (self.win_lost as u64 * 1_000_000 / self.win_expected as u64).min(1_000_000) as u32;
            // Fast-attack (1/2) when loss rises, gentle-decay (7/8) when it clears.
            self.rcv_loss_ppm = if sample > self.rcv_loss_ppm {
                ((self.rcv_loss_ppm as u64 + sample as u64) / 2) as u32
            } else {
                ((self.rcv_loss_ppm as u64 * 7 + sample as u64) / 8) as u32
            };
            if self.win_lost == 0 && self.rcv_burst_fp8 > 256 {
                self.rcv_burst_fp8 = ((self.rcv_burst_fp8 as u32 * 7 + 256) / 8) as u16;
            }
            self.win_expected = 0;
            self.win_lost = 0;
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

        // Karn-clean wire RTT measurement using the sender's exact wire
        // departure timestamp for the echoed non-retransmitted sequence!
        let echo_seq = fb.echo_ts_us;
        let slot = &self.snd_ring[(echo_seq as usize) & self.snd_mask];
        if slot.occupied && slot.seq == echo_seq && slot.rexmits == 0 && slot.last_tx_us > 0 {
            let raw_rtt = now_us.saturating_sub(slot.last_tx_us);
            if raw_rtt < 10_000_000 {
                let sample = raw_rtt.saturating_sub(fb.echo_delay_us as u64);
                if sample >= 200 {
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
            self.snd_ring[(self.snd_first as usize) & self.snd_mask].occupied = false;
            self.snd_first = self.snd_first.wrapping_add(1);
        }
        if self.snd_first == self.snd_next_new {
            self.snd_tail_open = false;
        }
        if !fb.naks.is_empty() {
            // Peer already noticed the gap; postpone tail probe by one RTT.
            self.snd_tail_last_us = now_us;
        }

        // Process NAK ranges with asymmetric holdoff + coded ARQ for bursts!
        let holdoff = self.rtt.srtt_for_holdoff() as u64;
        let srtt = self.rtt.srtt_us() as u64;
        let late_limit = self.cfg.latency_us + srtt / 4 + self.rtt.rttvar_us() as u64 + 2_000;
        let tight = self.cfg.latency_us <= srtt * 2 + 5_000;
        let last_chance_round = (srtt * 3 / 2 + 5_000) as i64;
        let copy_gap = (srtt / 16).clamp(1_000, 5_000);

        for &(lo, hi) in &fb.naks {
            let span = hi.wrapping_sub(lo).wrapping_add(1);
            if span == 0 || span > 2048 {
                continue;
            }
            // Collect eligible missing sequences in this NAK range.
            let mut eligible: Vec<(u32, Priority, bool, i64)> = Vec::new();
            for off in 0..span {
                let seq = lo.wrapping_add(off);
                if seq_lt(seq, self.snd_first) || !seq_lt(seq, self.snd_next_new) {
                    continue;
                }
                let s = &self.snd_ring[(seq as usize) & self.snd_mask];
                if !s.occupied || s.seq != seq {
                    continue;
                }
                // First request always served; subsequent obey asymmetric holdoff!
                if s.rexmits > 0 && now_us.saturating_sub(s.last_tx_us) <= holdoff {
                    continue;
                }
                if now_us.saturating_sub(s.origin_us) > late_limit {
                    continue;
                }
                let slack = (s.origin_us + self.cfg.latency_us) as i64 - now_us as i64;
                let (prio, _) = Priority::from_flags(s.meta.flags);
                let repeat = s.rexmits > 0;
                eligible.push((seq, prio, repeat, slack));
            }
            if eligible.is_empty() {
                continue;
            }

            // Use Coded ARQ when >= 2 packets in a burst are missing and FEC is not Off:
            // sending `k` (or `k+1` at last chance) linearly independent GF(256)
            // repair symbols over the span recovers ALL `k` packets even if any 1
            // repair packet is lost (only 1/k overhead instead of 2x duplication!).
            let k = eligible.len();
            let min_slack = eligible.iter().map(|e| e.3).min().unwrap_or(i64::MAX);
            let any_repeat = eligible.iter().any(|e| e.2);
            let last_chance = min_slack < last_chance_round;
            let top_prio = eligible.iter().map(|e| e.1).max().unwrap_or(Priority::Ref);

            let win_base = eligible[0].0;
            let win_end = eligible[k - 1].0;
            let win_span = win_end.wrapping_sub(win_base).wrapping_add(1);
            if (2..=16).contains(&k) && win_span <= 64 && self.cfg.fec_mode != FecMode::Off {
                let win_len = win_span as u16;
                let extra = usize::from(last_chance && (tight || any_repeat));
                let n_syms = k + extra;
                for i in 0..n_syms {
                    if self.snd_repairs.len() >= MAX_PENDING_REPAIRS {
                        break;
                    }
                    let seed = self.next_seed();
                    let due = if i == k && min_slack > copy_gap as i64 {
                        now_us + copy_gap
                    } else {
                        now_us
                    };
                    self.snd_repairs.push_back(PendingRepair {
                        due_us: due,
                        win_base,
                        win_len,
                        seed,
                        reactive: true,
                        priority: top_prio,
                    });
                }
                // Update `last_tx_us` & `rexmits` so holdoff absorbs duplicate NAK copies.
                for &(seq, _, _, _) in &eligible {
                    let s = &mut self.snd_ring[(seq as usize) & self.snd_mask];
                    s.last_tx_us = now_us;
                    s.rexmits = s.rexmits.saturating_add(1);
                }
            } else {
                // Direct retransmission for isolated single packet (zero GF cost!).
                for &(seq, prio, repeat, slack) in &eligible {
                    let s = &mut self.snd_ring[(seq as usize) & self.snd_mask];
                    s.last_tx_us = now_us;
                    self.snd_rexmit.push_back((now_us, seq, prio));
                    if slack < last_chance_round && (repeat || tight) {
                        let due = if slack > copy_gap as i64 {
                            now_us + copy_gap
                        } else {
                            now_us
                        };
                        self.snd_copies.push_back((due, seq, prio));
                    }
                }
            }
        }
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
                let count = self
                    .expected_tail_seq
                    .wrapping_sub(first_miss)
                    .wrapping_add(1);
                let ref_ts = self.rcv_ring[(self.rcv_highest as usize) & self.rcv_mask]
                    .meta
                    .timestamp_us;
                let deadline = self.playout.delivery_time_us(ref_ts).max(0) as u64;
                // Large tails may still be in flight. Defer declaring them until playout.
                if count > 16 && now_us < deadline {
                    self.tail_armed = true;
                    self.tail_deadline_us = deadline;
                } else if count as usize <= self.rcv_ring.len() {
                    if count <= 16 {
                        self.stats.tail_naks_triggered += u64::from(count);
                    }
                    self.record_loss_gap(now_us, first_miss, count, ref_ts);
                    self.rcv_highest = self.expected_tail_seq;
                }
            }
        }

        self.expire_head(now_us);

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
        (srtt / 2 + 2 * rttvar + 2_000).max(MIN_RENAK_US)
    }

    #[inline]
    fn hole_due_us(&self, h: &Hole, iv: u64) -> u64 {
        if h.naks_sent == 0 {
            h.last_nak_us
        } else {
            let left = (h.deadline_us - h.last_nak_us as i64).max(0) as u64;
            let capped_iv = iv.min((left / 3).max(MIN_RENAK_US));
            h.last_nak_us.saturating_add(capped_iv)
        }
    }

    fn has_due_renak(&self, now_us: u64) -> bool {
        if self.holes.is_empty() {
            return false;
        }
        let iv = self.renak_interval_us();
        let min_rtt = self.rtt.min_rtt_us() as i64;
        self.holes.values().any(|h| {
            if now_us as i64 + min_rtt > h.deadline_us {
                return false; // hopeless
            }
            now_us >= self.hole_due_us(h, iv)
        })
    }

    fn flush_nak_copies(&mut self, now_us: u64) {
        let mut ranges: Vec<(u32, u32)> = Vec::new();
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
                self.queue_feedback_packet(now_us, std::mem::take(&mut ranges));
            }
            ranges.push((seq, seq));
        }
        if !ranges.is_empty() {
            self.queue_feedback_packet(now_us, ranges);
        }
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
            let mut sent_any = false;
            for _pkt in 0..4 {
                let mut naks: Vec<(u32, u32)> = Vec::new();
                for (&k, h) in self.holes.iter_mut() {
                    if now_us as i64 + min_rtt > h.deadline_us {
                        continue; // Hopeless: cannot arrive before TSBPD playout.
                    }
                    let due_at = if h.naks_sent == 0 {
                        h.last_nak_us
                    } else {
                        let left = (h.deadline_us - h.last_nak_us as i64).max(0) as u64;
                        h.last_nak_us
                            .saturating_add(iv.min((left / 3).max(MIN_RENAK_US)))
                    };
                    if now_us < due_at {
                        continue;
                    }
                    let seq = self
                        .rcv_unwrap_base_seq
                        .wrapping_add((k.wrapping_sub(self.rcv_unwrap_base_u64)) as u32);
                    let count = (h.end - k + 1) as u32;
                    if naks.len() == MAX_FEEDBACK_NAKS {
                        break;
                    }
                    if h.naks_sent == 0 {
                        self.win_lost += count;
                    }
                    h.last_nak_us = now_us;
                    h.naks_sent = h.naks_sent.saturating_add(1);
                    if tight_copy {
                        for i in 0..count.min(256 - self.nak_copies.len() as u32) {
                            self.nak_copies
                                .push_back((now_us + copy_gap, seq.wrapping_add(i)));
                        }
                    }
                    naks.push((seq, seq.wrapping_add(count - 1)));
                }
                if naks.is_empty() {
                    break;
                }
                let full = naks.len() >= MAX_FEEDBACK_NAKS;
                self.queue_feedback_packet(now_us, naks);
                sent_any = true;
                if !full {
                    break;
                }
            }
            if sent_any {
                return;
            }
        }

        self.queue_feedback_packet(now_us, Vec::new());
    }

    fn queue_feedback_packet(&mut self, now_us: u64, naks: Vec<(u32, u32)>) {
        // Build 64-bit SACK bitmap for `rcv_contig + 1 ..= rcv_contig + 64`.
        let mut sack = 0u64;
        for bit in 0..64u32 {
            let seq = self.rcv_contig.wrapping_add(1 + bit);
            let s = &self.rcv_ring[(seq as usize) & self.rcv_mask];
            if s.occupied && !s.dropped && s.seq == seq {
                sack |= 1u64 << bit;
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
        let fb = Feedback {
            ack_seq: self.rcv_contig,
            echo_ts_us: self.last_echo_ts_us,
            echo_delay_us: now_us
                .saturating_sub(self.last_echo_rx_us)
                .min(u32::MAX as u64) as u32,
            sack_bits: sack,
            loss_ppm: self.rcv_loss_ppm,
            burst_fp8: self.rcv_burst_fp8,
            avail_slots: avail,
            naks,
        };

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
        let Some(body_len) = fb.encode(&mut buf[COMMON_HDR_LEN..]) else {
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
            if h.naks_sent == 0 {
                self.win_lost += count;
            }
            self.stats.pkts_dropped += u64::from(count);
            self.rcv_start = self.rcv_start.wrapping_add(count);
            self.holes.pop_first();
            advanced = true;
        }
        if advanced {
            // Acknowledge expired gaps even if media has stopped arriving.
            self.fb_pkts_since = self.fb_pkts_since.max(1);
            self.rcv_contig = self.rcv_start;
            loop {
                let s = &self.rcv_ring[self.rcv_contig as usize & self.rcv_mask];
                if !s.occupied || s.seq != self.rcv_contig {
                    break;
                }
                self.rcv_contig = self.rcv_contig.wrapping_add(1);
            }
            self.fec_dec.evict_before(self.rcv_start);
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
    pub fn recv_packet_with<R>(
        &mut self,
        now_us: u64,
        f: impl FnOnce(DeliveredPacket, &[u8]) -> R,
    ) -> Option<R> {
        if !self.rcv_init {
            return None;
        }
        self.expire_head(now_us);
        let idx = (self.rcv_start as usize) & self.rcv_mask;
        let head_present = {
            let s = &self.rcv_ring[idx];
            s.occupied && s.seq == self.rcv_start && !s.dropped
        };
        if head_present {
            let immediate = self.is_immediate_now();
            let s = &self.rcv_ring[idx];
            let due = self.playout.delivery_time_us(s.meta.timestamp_us);
            if !immediate && (now_us as i64) < due {
                return None;
            }
            let (prio, _) = Priority::from_flags(s.meta.flags);
            let info = DeliveredPacket {
                conn_id: self.cfg.local_conn_id,
                seq: s.seq,
                frame_id: s.meta.frame_id,
                frag_idx: s.meta.frag_idx,
                frag_count: s.meta.frag_count,
                priority: prio,
                len: s.data.len(),
                sender_ts_us: s.meta.timestamp_us,
                delivery_us: due,
                recovered_by_fec: s.fec_recovered,
                retransmitted: s.retransmitted,
            };
            let ret = f(info, &s.data);
            self.buffered -= 1;
            // Keep `s.occupied = true` and `s.seq` intact in the circular ring so
            // sliding-window RLNC repairs spanning across `rcv_start` can still
            // subtract already-delivered packets in O(1)! Slots are naturally
            // overwritten when `seq + rcv_ring.len()` wraps around.
            self.rcv_start = self.rcv_start.wrapping_add(1);
            if seq_lt(self.rcv_contig, self.rcv_start) {
                self.rcv_contig = self.rcv_start;
            }
            self.fec_dec.evict_before(self.rcv_start);
            return Some(ret);
        }

        None
    }

    /// Next wake-up timestamp (µs) needed by timers, pacer, or TSBPD delivery.
    pub fn next_timeout_us(&self, now_us: u64) -> Option<u64> {
        let mut t: Option<u64> = None;
        let mut min = |v: u64| t = Some(t.map_or(v, |cur| cur.min(v)));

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
        if let Some(r) = self
            .snd_repairs
            .iter()
            .filter(|r| r.reactive)
            .min_by_key(|r| r.due_us)
        {
            min(self.pacer.earliest_send_us(now_us).max(r.due_us));
        }
        if let Some(&(due, _, _)) = self.snd_rexmit.front() {
            min(self.pacer.earliest_send_us(now_us).max(due));
        }
        if let Some(&(due, _, _)) = self.snd_copies.front() {
            min(self.pacer.earliest_send_us(now_us).max(due));
        }
        if let Some(r) = self
            .snd_repairs
            .iter()
            .filter(|r| !r.reactive)
            .min_by_key(|r| r.due_us)
        {
            min(self.pacer.next_send_us(now_us).max(r.due_us));
        }
        if self.snd_next_new != self.snd_next_seq {
            min(self.pacer.next_send_us(now_us));
        } else if let Some(due) = self.snd_tail_probe_due_us() {
            min(self.pacer.earliest_send_us(now_us).max(due));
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
                for h in self.holes.values() {
                    let due = self.hole_due_us(h, iv);
                    if now_us.max(due) as i64 + min_rtt <= h.deadline_us {
                        min(due);
                    }
                }
            }
            // Next delivery deadline (immediate when head is ready in Immediate mode).
            let idx = (self.rcv_start as usize) & self.rcv_mask;
            let s = &self.rcv_ring[idx];
            if s.occupied && !s.dropped && s.seq == self.rcv_start {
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
