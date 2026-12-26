//! Transport profiles, frame reassembly and single-upstream packet forwarding.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::ops::Range;
use std::time::{Duration, Instant};
use wavey_rt_core::{
    DeliveredPacket, FeedbackMode, Priority, SessionConfig, SessionStats, SharedPayload,
};
#[cfg(test)]
use wavey_rt_mio::Events;
use wavey_rt_mio::{Engine, Poll, Token, Waiter};

/// Media transport lane profile for Needletail contributor and inter-mesh hops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaLane {
    /// Inter-mesh 4K/8K video backbone (zero-TSBPD immediate release, W=48 RLNC + coded ARQ).
    Video4k,
    /// 1 ms Opus Custom ultra-low-latency audio (zero-quantum, W=24 RLNC, 0% clean tax).
    AudioOpus1ms,
    /// 2.5 ms Opus low-latency audio.
    AudioOpus2_5ms,
    /// 48 kHz 24-bit studio lossless PCM audio.
    AudioPcm24,
    /// Broadcast contribution ingest (fixed TSBPD playout buffer, replaces SRT/RIST).
    BroadcastIngest,
}

impl MediaLane {
    /// Builds the tuned [`SessionConfig`] for this lane with `max_recovery_ms` ceiling.
    ///
    /// It serves both ends, so [`SessionConfig::feedback`] is
    /// [`FeedbackMode::Steady`] as in every bare configuration. An end that
    /// receives from a sender with many receivers sets
    /// [`FeedbackMode::OnChange`]; [`ClientConfig`](crate::ClientConfig) and
    /// [`MeshRelay`] do so by themselves.
    pub fn session_config(self, max_recovery_ms: u64) -> SessionConfig {
        let us = max_recovery_ms.max(1) * 1_000;
        match self {
            Self::Video4k => SessionConfig {
                ring_slots: 32_768,
                ..SessionConfig::mesh_video(us)
            },
            Self::AudioOpus1ms | Self::AudioOpus2_5ms | Self::AudioPcm24 => {
                SessionConfig::mesh_audio(us)
            }
            Self::BroadcastIngest => SessionConfig {
                ring_slots: 32_768,
                ..SessionConfig::broadcast_video(us)
            },
        }
    }

    /// Default [`Priority`] tag for packets sent on this lane.
    #[inline]
    pub const fn default_priority(self, is_keyframe: bool) -> Priority {
        match self {
            Self::AudioOpus1ms | Self::AudioOpus2_5ms | Self::AudioPcm24 => Priority::Audio,
            Self::Video4k | Self::BroadcastIngest => {
                if is_keyframe {
                    Priority::Idr
                } else {
                    Priority::Ref
                }
            }
        }
    }
}

/// Completed media object reassembled from `wavey-rt` fragments.
#[derive(Clone, Debug)]
pub struct ReassembledObject {
    pub conn_id: u32,
    pub frame_id: u32,
    pub priority: Priority,
    pub sender_ts_us: u32,
    pub payload: Vec<u8>,
    pub fec_healed_frags: u16,
    pub rexmit_frags: u16,
}

struct PartialObject {
    frag_count: u16,
    received: u16,
    priority: Priority,
    sender_ts_us: u32,
    fec_healed: u16,
    rexmits: u16,
    payload: Vec<u8>,
    // What of its connection's reserve the payload was given in advance.
    reserved: usize,
    // Where each fragment is, by index, once one has arrived out of order (0
    // allocs on in-order 4K frames): `spans` those that came behind all
    // others, `late` the rest. Offsets fit in u32 even for 65535 fragments.
    spans: Vec<(u16, u32, u32)>,
    late: BTreeMap<u16, (u32, u32)>,
    ordered: bool,
    // Remember per-fragment lengths for fast backfill if an out-of-order
    // fragment arrives mid-frame (only needed when transitioning ordered -> unordered).
    ordered_ends: Vec<u32>,
}

impl PartialObject {
    /// Notes the fragment `fi` that is about to be appended to the payload
    /// of an object whose fragments do not come in order. False if it was
    /// here before.
    fn place(&mut self, fi: u16, len: usize) -> bool {
        let start = self.payload.len() as u32;
        let end = start + len as u32;
        if self.spans.last().is_none_or(|s| s.0 < fi) {
            self.spans.push((fi, start, end));
            return true;
        }
        if self.spans.binary_search_by_key(&fi, |s| s.0).is_ok() || self.late.contains_key(&fi) {
            return false;
        }
        self.late.insert(fi, (start, end));
        true
    }

    /// Where the fragments are, in order of their index.
    fn in_order(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let mut late = self.late.iter().map(|(&i, &(a, z))| (i, a, z)).peekable();
        let mut spans = self.spans.iter().copied().peekable();
        std::iter::from_fn(move || {
            let (_, start, end) = match (late.peek(), spans.peek()) {
                (Some(l), Some(s)) if l.0 < s.0 => late.next(),
                (Some(_), None) => late.next(),
                _ => spans.next(),
            }?;
            Some(start as usize..end as usize)
        })
    }
}

/// Bounded sliding-window object reassembler for Needletail edges.
///
/// Reassembles variable-size 4K fMP4 frames (up to 1,500+ fragments) and
/// single-packet 1 ms Opus / PCM audio frames with bounded memory (`max_active`).
///
/// The buffer of a frame is allocated once, at the size its first fragment
/// announces. A header can announce anything, so what is allocated ahead of
/// the bytes is bounded over all frames a connection has in progress: see
/// [`with_reserve`](Self::with_reserve).
///
/// Frame buffers can be reused: hand a finished frame's `payload` back with
/// [`recycle`](Self::recycle) and a later frame is assembled in it instead
/// of in a fresh allocation.
pub struct FrameReassembler {
    max_active: usize,
    active: BTreeMap<(u32, u32), PartialObject>,
    order: VecDeque<(u32, u32)>,
    /// The frame the previous fragment belonged to, while it is in `active`:
    /// consecutive fragments of one frame cost one map lookup, not two.
    current: Option<(u32, u32)>,
    /// Buffers handed back by [`recycle`](Self::recycle).
    spare: Vec<Vec<u8>>,
    /// See [`with_reserve`](Self::with_reserve).
    reserve: usize,
    pub completed: u64,
    pub evicted_incomplete: u64,
}

/// Most buffers a [`FrameReassembler`] keeps for reuse.
const SPARE_BUFFERS: usize = 4;
/// Largest buffer allocated for a frame before its bytes are there.
const MAX_AHEAD: usize = 4 * 1024 * 1024;
/// Frames of one connection that are looked through when another begins. A
/// connection with more in progress gets nothing ahead of the bytes.
const MAX_COUNTED: usize = 256;

impl FrameReassembler {
    pub fn new(max_active: usize) -> Self {
        Self {
            max_active: max_active.max(1),
            active: BTreeMap::new(),
            order: VecDeque::with_capacity(max_active.max(1)),
            current: None,
            spare: Vec::new(),
            reserve: Self::DEFAULT_RESERVE,
            completed: 0,
            evicted_incomplete: 0,
        }
    }

    /// What [`with_reserve`](Self::with_reserve) is unless set: 4 MiB, one
    /// frame of the largest size that is allocated in one piece.
    pub const DEFAULT_RESERVE: usize = MAX_AHEAD;

    /// Bounds the memory taken for what the fragment headers of one
    /// connection announce: `bytes`, and twice what has been received of its
    /// frames in progress. A frame that finds this used up still arrives,
    /// but its buffer grows with its fragments, by doubling: a few more
    /// allocations and copies, and up to twice its size at the end. With the
    /// default that begins when more than 4 MiB of frames of one connection
    /// start at the same moment.
    ///
    /// Each connection has its own reserve, so that none can use up that of
    /// the others: a reassembler many of them share can take this much for
    /// each that has frames in progress.
    pub fn with_reserve(mut self, bytes: usize) -> Self {
        self.reserve = bytes;
        self
    }

    /// Discard pending objects when a connection closes, before reusing its ID.
    pub fn clear_connection(&mut self, conn_id: u32) {
        self.active.retain(|&(cid, _), _| cid != conn_id);
        self.order.retain(|&(cid, _)| cid != conn_id);
        self.current = None;
    }

    /// Gives a buffer (typically the `payload` of a frame the application
    /// is done with) back for reuse by a later frame. Its contents are
    /// discarded; a few buffers are kept, further ones are freed.
    pub fn recycle(&mut self, mut buf: Vec<u8>) {
        if buf.capacity() != 0 && self.spare.len() < SPARE_BUFFERS {
            buf.clear();
            self.spare.push(buf);
        }
    }

    /// Keeps the buffer of a frame that is over for reuse, unless it is
    /// larger than the bytes that arrived in it warrant.
    fn recycle_used(&mut self, buf: Vec<u8>) {
        if !oversized(&buf) {
            self.recycle(buf);
        }
    }

    /// True while a recycled buffer is waiting to be reused.
    pub fn has_spare(&self) -> bool {
        !self.spare.is_empty()
    }

    /// An empty buffer with room for `capacity` bytes: a recycled one when
    /// its size is in proportion (a 400 KB buffer is not handed out for an
    /// 80-byte audio frame, which would pin that memory in the
    /// application's queue).
    fn buffer(&mut self, capacity: usize) -> Vec<u8> {
        if let Some(buf) = self.spare.last() {
            if buf.capacity() <= capacity.saturating_mul(4).max(4096) {
                let mut buf = self.spare.pop().expect("checked non-empty");
                buf.reserve(capacity);
                return buf;
            }
        }
        Vec::with_capacity(capacity)
    }

    /// What may still be allocated for `conn_id` ahead of the bytes.
    fn warranted(&self, conn_id: u32) -> usize {
        let (mut reserved, mut held, mut frames) = (0, 0, 0);
        let of_conn = self.active.range((conn_id, 0)..=(conn_id, u32::MAX));
        for (_, obj) in of_conn.take(MAX_COUNTED + 1) {
            reserved += obj.reserved;
            held += obj.payload.len();
            frames += 1;
        }
        if frames > MAX_COUNTED {
            return 0;
        }
        let most = self.reserve.saturating_add(2 * held);
        most.saturating_sub(reserved)
    }

    /// Returns a complete frame on receipt of its last missing fragment.
    pub fn push(&mut self, meta: DeliveredPacket, data: &[u8]) -> Option<ReassembledObject> {
        let key = (meta.conn_id, meta.frame_id);
        let fc = meta.frag_count as usize;
        let fi = meta.frag_idx as usize;
        if fi >= fc || meta.len != data.len() || data.len() > wavey_rt_core::fec::MAX_PAYLOAD_LEN {
            return None;
        }
        if fc == 1 {
            if !self.active.is_empty() && self.active.contains_key(&key) {
                return None;
            }
            self.completed += 1;
            let mut payload = self.buffer(data.len());
            payload.extend_from_slice(data);
            return Some(ReassembledObject {
                conn_id: meta.conn_id,
                frame_id: meta.frame_id,
                priority: meta.priority,
                sender_ts_us: meta.sender_ts_us,
                payload,
                fec_healed_frags: u16::from(meta.recovered_by_fec),
                rexmit_frags: u16::from(meta.retransmitted),
            });
        }

        // `current == Some(key)` means the frame is in `active`: every
        // fragment after a frame's first goes straight to the one lookup.
        if self.current != Some(key) {
            if !self.active.contains_key(&key) {
                if self.active.len() == self.max_active {
                    let oldest = self
                        .order
                        .pop_front()
                        .expect("entry for each active object");
                    if let Some(old) = self.active.remove(&oldest) {
                        self.recycle_used(old.payload);
                    }
                    self.evicted_incomplete += 1;
                }
                let announced = (fc * data.len()).min(MAX_AHEAD);
                let reserved = announced.min(self.warranted(meta.conn_id));
                let payload = self.buffer(reserved.max(announced.min(4 * data.len())));
                self.active.insert(
                    key,
                    PartialObject {
                        frag_count: meta.frag_count,
                        received: 0,
                        priority: meta.priority,
                        sender_ts_us: meta.sender_ts_us,
                        fec_healed: 0,
                        rexmits: 0,
                        payload,
                        reserved,
                        spans: Vec::new(),
                        late: BTreeMap::new(),
                        ordered: true,
                        ordered_ends: Vec::new(),
                    },
                );
                self.order.push_back(key);
            }
            self.current = Some(key);
        }

        let entry = self.active.get_mut(&key)?;
        if entry.frag_count != meta.frag_count || entry.priority != meta.priority {
            return None;
        }
        if entry.ordered {
            if meta.frag_idx < entry.received {
                return None; // Duplicate of an already-received ordered fragment.
            }
            if meta.frag_idx == entry.received {
                if fi == 0 {
                    entry.sender_ts_us = meta.sender_ts_us;
                }
                entry.payload.extend_from_slice(data);
                // Track end offset only when a non-standard fragment length appears
                // (all fragments except possibly the last, which completes the
                // object, are uniform MTU on ordered streams).
                if fi + 1 < fc
                    && (!entry.ordered_ends.is_empty()
                        || (entry.received > 0
                            && data.len() * (entry.received as usize + 1) != entry.payload.len()))
                {
                    if entry.ordered_ends.is_empty() {
                        let unit = (entry.payload.len() - data.len()) / entry.received as usize;
                        entry.ordered_ends.reserve(fc.min(4 * (fi + 1)));
                        for i in 1..=entry.received as usize {
                            entry.ordered_ends.push((i * unit) as u32);
                        }
                    }
                    entry.ordered_ends.push(entry.payload.len() as u32);
                }
                entry.received += 1;
                entry.fec_healed += u16::from(meta.recovered_by_fec);
                entry.rexmits += u16::from(meta.retransmitted);
            } else {
                // Transition from ordered fast path to the `spans` list.
                entry.ordered = false;
                let received = entry.received as usize;
                entry.spans.reserve(fc.min(4 * received.max(16)));
                if entry.ordered_ends.is_empty() {
                    let unit = entry.payload.len() / received.max(1);
                    entry.spans.extend(
                        (0..received).map(|i| (i as u16, (i * unit) as u32, ((i + 1) * unit) as u32)),
                    );
                } else {
                    let mut prev = 0u32;
                    for (i, &end) in entry.ordered_ends.iter().enumerate() {
                        entry.spans.push((i as u16, prev, end));
                        prev = end;
                    }
                    entry.ordered_ends = Vec::new();
                }
            }
        }
        if !entry.ordered {
            if !entry.place(meta.frag_idx, data.len()) {
                return None;
            }
            if fi == 0 {
                entry.sender_ts_us = meta.sender_ts_us;
            }
            entry.payload.extend_from_slice(data);
            entry.received += 1;
            entry.fec_healed += u16::from(meta.recovered_by_fec);
            entry.rexmits += u16::from(meta.retransmitted);
        }
        if entry.received != entry.frag_count {
            return None;
        }

        let mut obj = self.active.remove(&key)?;
        self.current = None;
        if self.order.front() == Some(&key) {
            self.order.pop_front();
        } else if let Some(pos) = self.order.iter().position(|&k| k == key) {
            self.order.remove(pos);
        }
        // Sessions normally deliver in sequence, so transfer the original
        // allocation directly. Repack only shuffled or interleaved input.
        let payload = if obj.ordered {
            if oversized(&obj.payload) {
                obj.payload.shrink_to_fit();
            }
            obj.payload
        } else {
            let mut sorted = self.buffer(obj.payload.len());
            for at in obj.in_order() {
                sorted.extend_from_slice(&obj.payload[at]);
            }
            self.recycle_used(obj.payload);
            sorted
        };
        self.completed += 1;
        Some(ReassembledObject {
            conn_id: meta.conn_id,
            frame_id: meta.frame_id,
            priority: obj.priority,
            sender_ts_us: obj.sender_ts_us,
            payload,
            fec_healed_frags: obj.fec_healed,
            rexmit_frags: obj.rexmits,
        })
    }
}

/// Whether a buffer is far larger than what is in it. Never so for a frame
/// of equal fragments and a shorter last one, in a new or a recycled buffer.
fn oversized(buf: &Vec<u8>) -> bool {
    buf.capacity() > 8 * buf.len() + 16 * 1024
}

/// Forward one upstream to independent downstream sessions without waiting
/// for complete frames. Call reset_upstream when replacing the origin.
///
/// With two or more downstreams a forwarded unit is not copied per
/// downstream: each run of received units is gathered in one buffer that
/// every downstream session sends from in place.
///
/// To its upstream the relay is a receiver, and reports as
/// [`FeedbackMode::OnChange`] says: its upstream may serve many relays. Use
/// [`with_feedback`](Self::with_feedback) for another mode.
pub struct MeshRelay {
    poll: Poll,
    waiter: Waiter,
    /// The run of units being gathered for the downstreams.
    run: Vec<u8>,
    units: Vec<RelayUnit>,
    rx_engine: Engine,
    tx_engine: Engine,
    upstream: Option<u32>,
    peers: Vec<SocketAddr>,
    config: SessionConfig,
    tx_conns: Vec<u32>,
    forwarded_pkts: u64,
    forwarded_bytes: u64,
}

/// The relay's side of the session with its upstream.
fn upstream_config(cfg: &SessionConfig, feedback: FeedbackMode) -> SessionConfig {
    SessionConfig {
        feedback,
        ..cfg.clone()
    }
}

/// One received unit in `MeshRelay::run`.
struct RelayUnit {
    frame_id: u32,
    frag_idx: u16,
    frag_count: u16,
    priority: Priority,
    start: u32,
    end: u32,
}

/// Units forwarded between two send passes of the downstream engine.
const RELAY_RUN: usize = 32;

const RELAY_RX_TOK: Token = Token(10);
const RELAY_TX_TOK: Token = Token(11);

impl MeshRelay {
    pub fn bind(
        listen_addr: SocketAddr,
        downstream_peers: &[SocketAddr],
        lane: MediaLane,
        max_recovery_ms: u64,
    ) -> io::Result<Self> {
        let poll = Poll::new()?;
        let cfg = lane.session_config(max_recovery_ms);
        let mut rx_engine = Engine::bind(poll.registry(), RELAY_RX_TOK, listen_addr, false)?;
        rx_engine.set_single_listener(upstream_config(&cfg, FeedbackMode::OnChange));
        let tx_bind: SocketAddr = if listen_addr.is_ipv4() {
            "0.0.0.0:0".parse().unwrap()
        } else {
            "[::]:0".parse().unwrap()
        };
        let mut tx_engine = Engine::bind(poll.registry(), RELAY_TX_TOK, tx_bind, false)?;
        let now = Instant::now();
        let mut tx_conns = Vec::with_capacity(downstream_peers.len());
        for &peer in downstream_peers {
            tx_conns.push(tx_engine.connect(now, peer, cfg.clone()));
        }
        Ok(Self {
            waiter: Waiter::for_poll(&poll, 128),
            poll,
            run: Vec::new(),
            units: Vec::with_capacity(RELAY_RUN),
            rx_engine,
            tx_engine,
            upstream: None,
            peers: downstream_peers.to_vec(),
            config: cfg,
            tx_conns,
            forwarded_pkts: 0,
            forwarded_bytes: 0,
        })
    }

    /// Sets when the relay reports to its upstream (default
    /// [`FeedbackMode::OnChange`]). It holds for upstreams that connect from
    /// now on: call it before the first [`step`](Self::step). When the
    /// downstream receivers report is their own matter.
    pub fn with_feedback(mut self, mode: FeedbackMode) -> Self {
        self.rx_engine
            .set_single_listener(upstream_config(&self.config, mode));
        self
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.rx_engine.local_addr()
    }

    pub fn all_downstream_connected(&self) -> bool {
        self.tx_conns
            .iter()
            .all(|&cid| self.tx_engine.is_connected(cid))
    }

    /// Release the current upstream and give its replacement new downstream
    /// connection IDs. This isolates any incomplete frames at the edges.
    pub fn reset_upstream(&mut self) {
        if let Some(id) = self.upstream.take() {
            self.rx_engine.remove_session(id);
            let now = Instant::now();
            for (cid, &peer) in self.tx_conns.iter_mut().zip(&self.peers) {
                self.tx_engine.remove_session(*cid);
                *cid = self.tx_engine.connect(now, peer, self.config.clone());
            }
        }
    }

    /// Input packets queued for at least one downstream. See downstream_stats
    /// for per-peer enqueue refusals, socket sends and drops.
    pub fn forwarded_pkts(&self) -> u64 {
        self.forwarded_pkts
    }

    pub fn forwarded_bytes(&self) -> u64 {
        self.forwarded_bytes
    }

    /// What the relay has received from its current upstream, and reported.
    pub fn upstream_stats(&self) -> Option<SessionStats> {
        self.rx_engine.stats(self.upstream?)
    }

    pub fn downstream_stats(&self, idx: usize) -> Option<SessionStats> {
        let cid = *self.tx_conns.get(idx)?;
        self.tx_engine.stats(cid)
    }

    /// Runs one non-blocking service + cut-through forward pass and sleeps up to
    /// `max_wait` waiting for socket readability or next timer.
    pub fn step(&mut self, max_wait: Duration) -> io::Result<usize> {
        let now = Instant::now();
        self.rx_engine.service(now)?;
        self.tx_engine.service(now)?;
        while let Some(id) = self.rx_engine.pop_expired() {
            // A caller that said hello and was never heard from; or it was
            // heard from and stopped answering.
            if self.upstream == Some(id) {
                self.upstream = None;
            }
        }
        // (The last one named is the upstream: `Engine::set_single_listener`.)
        while let Some(id) = self.rx_engine.pop_accepted() {
            self.upstream = Some(id);
        }
        // The downstream side only consumes control traffic.
        while self.tx_engine.drain_ready(now, 64, usize::MAX, |_, _, _| ()) != 0 {}

        let mut moved = 0usize;
        let mut ts = Instant::now();
        loop {
            // A run of up to RELAY_RUN units, then a send pass: the first
            // units are on the wire while later ones are still being read.
            let taken = if self.tx_conns.len() >= 2 {
                self.forward_shared(ts, &mut moved)
            } else {
                self.forward_copied(ts, &mut moved)
            };
            if taken == 0 {
                break;
            }
            ts = Instant::now();
            self.tx_engine.service(ts)?;
        }

        let now = Instant::now();
        let w1 = self.rx_engine.next_timeout(now).unwrap_or(max_wait);
        let w2 = self.tx_engine.next_timeout(now).unwrap_or(max_wait);
        let wait = w1.min(w2).min(max_wait);
        if wait.is_zero() {
            // Coming straight back: no poll, both engines read their
            // sockets on the next step.
            self.rx_engine.note_readable();
            self.tx_engine.note_readable();
        } else {
            // From here on an engine reads its socket only after the
            // poller reported it readable.
            self.waiter
                .wait_until(&mut self.poll, now, now.checked_add(wait))?;
            self.rx_engine.observe(&self.waiter);
            self.tx_engine.observe(&self.waiter);
        }
        Ok(moved)
    }

    /// Ends the relay's I/O, on the thread that has driven it: nothing is
    /// received or forwarded any more, and [`step`](Self::step) fails from
    /// here on. The counters stay readable.
    ///
    /// For a relay that is to be dropped on another thread. Dropped there
    /// without this call, it leaves some 1.4 MB of address space mapped for
    /// good on the io_uring backend, and its port is free only a little later
    /// (see [`Engine::shutdown`]).
    ///
    /// Fails on another thread than the relay's own (io_uring backend); the
    /// relay is then as it was.
    pub fn shutdown(&mut self) -> io::Result<()> {
        self.rx_engine.shutdown()?;
        self.tx_engine.shutdown()
    }

    /// Forwards the next run of units by copying each into the downstream
    /// session (none or one downstream: nothing to share).
    fn forward_copied(&mut self, ts: Instant, moved: &mut usize) -> usize {
        let tx_engine = &mut self.tx_engine;
        let tx_conns = &self.tx_conns;
        let forwarded_pkts = &mut self.forwarded_pkts;
        let forwarded_bytes = &mut self.forwarded_bytes;
        self.rx_engine
            .drain_ready(ts, RELAY_RUN, RELAY_RUN, |_cid, meta, data| {
                let mut queued = false;
                for &dcid in tx_conns {
                    queued |= tx_engine
                        .send_unit(
                            ts,
                            dcid,
                            meta.frame_id,
                            meta.frag_idx,
                            meta.frag_count,
                            meta.priority,
                            data,
                        )
                        .is_some();
                }
                if queued {
                    *forwarded_pkts += 1;
                    *forwarded_bytes += data.len() as u64;
                    *moved += 1;
                }
            })
    }

    /// Forwards the next run of units through one shared buffer: one copy
    /// of each unit in all, and one reference per downstream session for
    /// the whole run.
    fn forward_shared(&mut self, ts: Instant, moved: &mut usize) -> usize {
        let (run, units) = (&mut self.run, &mut self.units);
        let taken = self
            .rx_engine
            .drain_ready(ts, RELAY_RUN, RELAY_RUN, |_cid, meta, data| {
                let start = run.len() as u32;
                run.extend_from_slice(data);
                units.push(RelayUnit {
                    frame_id: meta.frame_id,
                    frag_idx: meta.frag_idx,
                    frag_count: meta.frag_count,
                    priority: meta.priority,
                    start,
                    end: run.len() as u32,
                });
            });
        if taken == 0 {
            return 0;
        }
        // The next run is likely about as long as this one.
        let next = Vec::with_capacity(self.run.len());
        let payload = SharedPayload::from_vec(std::mem::replace(&mut self.run, next));
        for unit in self.units.drain(..) {
            let range = unit.start as usize..unit.end as usize;
            let mut queued = false;
            for &dcid in &self.tx_conns {
                queued |= self
                    .tx_engine
                    .send_unit_shared(
                        ts,
                        dcid,
                        unit.frame_id,
                        unit.frag_idx,
                        unit.frag_count,
                        unit.priority,
                        &payload,
                        range.clone(),
                    )
                    .is_some();
            }
            if queued {
                self.forwarded_pkts += 1;
                self.forwarded_bytes += range.len() as u64;
                *moved += 1;
            }
        }
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fragment(conn_id: u32, frag_idx: u16) -> DeliveredPacket {
        DeliveredPacket {
            conn_id,
            seq: frag_idx.into(),
            frame_id: 0,
            frag_idx,
            frag_count: 2,
            priority: Priority::Ref,
            len: 1,
            sender_ts_us: frag_idx.into(),
            delivery_us: 0,
            recovered_by_fec: false,
            retransmitted: false,
        }
    }

    fn part(conn_id: u32, frame_id: u32, frag_idx: u16, frag_count: u16, len: usize) -> DeliveredPacket {
        DeliveredPacket {
            frame_id,
            frag_count,
            len,
            ..fragment(conn_id, frag_idx)
        }
    }

    /// Fragments of two frames arriving turn about: the remembered
    /// "current frame" follows each switch and both frames come out whole.
    #[test]
    fn interleaved_frames_and_evictions_keep_the_current_frame_right() {
        let mut r = FrameReassembler::new(2);
        let frag = |frame: u32, i: u16| vec![(frame * 16 + u32::from(i)) as u8; 3];
        for i in 0..3u16 {
            for frame in [7u32, 8] {
                let out = r.push(part(1, frame, i, 3, 3), &frag(frame, i));
                if i < 2 {
                    assert!(out.is_none());
                } else {
                    let want: Vec<u8> = (0..3).flat_map(|j| frag(frame, j)).collect();
                    assert_eq!(out.expect("complete").payload, want);
                }
            }
        }
        assert_eq!(r.completed, 2);

        // Frame 1 is current when frames 2 and 3 push it out: its later
        // fragments start a new object, they do not land in another frame.
        assert!(r.push(part(1, 1, 0, 2, 1), b"a").is_none());
        assert!(r.push(part(1, 2, 0, 2, 1), b"b").is_none());
        assert!(r.push(part(1, 1, 0, 2, 1), b"a").is_none(), "duplicate");
        assert!(r.push(part(1, 3, 0, 2, 1), b"c").is_none());
        assert_eq!(r.evicted_incomplete, 1, "frame 1 was the oldest");
        assert_eq!(r.push(part(1, 3, 1, 2, 1), b"C").unwrap().payload, b"cC");
        assert_eq!(r.push(part(1, 2, 1, 2, 1), b"B").unwrap().payload, b"bB");
        assert!(r.push(part(1, 1, 1, 2, 1), b"A").is_none(), "its first half is gone");

        // Closing a connection forgets its frame even when it is current.
        assert!(r.push(part(5, 9, 0, 2, 1), b"x").is_none());
        r.clear_connection(5);
        assert!(r.push(part(5, 9, 1, 2, 1), b"y").is_none());
        assert!(r.push(part(5, 9, 0, 2, 1), b"x").is_some(), "a new object, now whole");
    }

    /// A recycled buffer carries the next frame that it suits, in order or
    /// shuffled, and is never handed to a frame far smaller than it.
    #[test]
    fn recycled_buffers_carry_later_frames() {
        let mut r = FrameReassembler::new(4);
        assert!(!r.has_spare());
        r.recycle(Vec::new());
        assert!(!r.has_spare(), "nothing to reuse in an empty Vec");

        let mut big = Vec::with_capacity(100_000);
        big.extend_from_slice(b"old contents");
        let big_ptr = big.as_ptr();
        r.recycle(big);
        // A one-fragment audio frame does not take the 100 KB buffer.
        let audio = r.push(part(1, 1, 0, 1, 80), &[7u8; 80]).unwrap();
        assert_eq!(audio.payload, [7u8; 80]);
        assert_ne!(audio.payload.as_ptr(), big_ptr);
        assert!(r.has_spare());
        // A video frame does, with nothing left of the old contents.
        let data = [9u8; 1_000];
        for i in 0..39 {
            assert!(r.push(part(1, 2, i, 40, 1_000), &data).is_none());
        }
        let video = r.push(part(1, 2, 39, 40, 1_000), &data).unwrap();
        assert_eq!(video.payload.as_ptr(), big_ptr);
        assert_eq!(video.payload, vec![9u8; 40_000]);
        assert!(!r.has_spare());

        // A shuffled frame gathers its fragments in the recycled buffer,
        // is repacked in order, and leaves that buffer for the next frame.
        let small = Vec::with_capacity(4_000);
        let small_ptr = small.as_ptr();
        r.recycle(small);
        assert!(r.push(part(1, 3, 1, 2, 2), b"cd").is_none());
        assert!(!r.has_spare());
        let shuffled = r.push(part(1, 3, 0, 2, 2), b"ab").unwrap();
        assert_eq!(shuffled.payload, b"abcd");
        assert!(r.has_spare(), "the scratch buffer");
        assert!(r.push(part(1, 4, 0, 2, 2), b"ef").is_none());
        let after = r.push(part(1, 4, 1, 2, 2), b"gh").unwrap();
        assert_eq!(after.payload, b"efgh");
        assert_eq!(after.payload.as_ptr(), small_ptr);

        // No more than a few are kept.
        for _ in 0..10 {
            r.recycle(Vec::with_capacity(64));
        }
        assert_eq!(r.spare.len(), SPARE_BUFFERS);
    }

    #[test]
    fn separate_sessions_and_reject_inconsistent_fragments() {
        let mut r = FrameReassembler::new(2);
        let first = fragment(1, 0);
        let last = fragment(2, 1);
        assert!(r.push(first, b"A").is_none());
        assert!(r.push(last, b"B").is_none());
        assert!(r.push(first, b"x").is_none());
        for invalid in [
            DeliveredPacket {
                frag_count: 1,
                ..first
            },
            DeliveredPacket {
                frag_count: 0,
                ..first
            },
            DeliveredPacket {
                frag_count: 3,
                frag_idx: 1,
                ..first
            },
            DeliveredPacket {
                priority: Priority::Idr,
                frag_idx: 1,
                ..first
            },
            DeliveredPacket {
                len: 3,
                frag_idx: 1,
                ..first
            },
        ] {
            assert!(r.push(invalid, b"x").is_none());
        }
        let a = r.push(fragment(1, 1), b"a").unwrap();
        assert_eq!(a.conn_id, 1);
        assert_eq!(a.payload, b"Aa");
        let b = r
            .push(
                DeliveredPacket {
                    len: 2,
                    ..fragment(2, 0)
                },
                b"bb",
            )
            .unwrap();
        assert_eq!(b.conn_id, 2);
        assert_eq!(b.sender_ts_us, 0);
        assert_eq!(b.payload, b"bbB");
    }

    #[test]
    fn reassembler_lazy_spans_handles_ordered_and_midframe_reordering() {
        let mut r = FrameReassembler::new(8);
        // 1. Ordered 4-fragment frame with shorter tail fragment (0 spans allocated).
        for (fi, bytes) in [
            (0u16, b"AAAA".as_slice()),
            (1, b"BBBB"),
            (2, b"CCCC"),
            (3, b"DD"),
        ] {
            let meta = DeliveredPacket {
                conn_id: 10,
                seq: fi.into(),
                frame_id: 1,
                frag_idx: fi,
                frag_count: 4,
                priority: Priority::Idr,
                len: bytes.len(),
                sender_ts_us: 1000,
                delivery_us: 0,
                recovered_by_fec: false,
                retransmitted: false,
            };
            let out = r.push(meta, bytes);
            if fi < 3 {
                assert!(out.is_none());
            } else {
                assert_eq!(out.unwrap().payload, b"AAAABBBBCCCCDD");
            }
        }
        // 2. Mid-frame transition from ordered (0, 1) -> unordered (3, then 2) with variable lengths.
        let parts = [
            (0u16, b"1111".as_slice()),
            (1, b"22"),
            (3, b"444"),
            (2, b"33333"),
        ];
        for (step, &(fi, bytes)) in parts.iter().enumerate() {
            let meta = DeliveredPacket {
                conn_id: 10,
                seq: fi.into(),
                frame_id: 2,
                frag_idx: fi,
                frag_count: 4,
                priority: Priority::Ref,
                len: bytes.len(),
                sender_ts_us: 2000,
                delivery_us: 0,
                recovered_by_fec: false,
                retransmitted: false,
            };
            let out = r.push(meta, bytes);
            if step < 3 {
                assert!(out.is_none());
            } else {
                assert_eq!(out.unwrap().payload, b"11112233333444");
            }
        }
    }

    #[test]
    fn eviction_tracks_only_incomplete_objects() {
        let mut r = FrameReassembler::new(2);
        for frame_id in 0..10_000 {
            for idx in 0..2 {
                assert_eq!(
                    r.push(
                        DeliveredPacket {
                            frame_id,
                            ..fragment(1, idx)
                        },
                        b"x"
                    )
                    .is_some(),
                    idx == 1
                );
            }
        }
        assert!(r.order.is_empty());
        for id in 1..=3 {
            r.push(fragment(id, 0), b"x");
        }
        assert_eq!(r.evicted_incomplete, 1);
        assert_eq!(r.order.len(), 2);
        r.clear_connection(2);
        assert_eq!(r.order, [(3, 0)]);
        assert!(r.push(fragment(2, 1), b"y").is_none());
    }

    #[test]
    fn relay_limits_origins_and_does_not_count_unforwarded_media() {
        let p = Poll::new().unwrap();
        let bind = "127.0.0.1:0".parse().unwrap();
        let mut relay = MeshRelay::bind(bind, &[], MediaLane::AudioOpus1ms, 30).unwrap();
        let mut tx = Engine::bind(p.registry(), Token(3), bind, false).unwrap();
        let cfg = MediaLane::AudioOpus1ms.session_config(30);
        let one = tx.connect(Instant::now(), relay.listen_addr(), cfg.clone());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !tx.is_connected(one) && Instant::now() < deadline {
            relay.step(Duration::from_millis(1)).unwrap();
            tx.service(Instant::now()).unwrap();
        }
        assert!(tx.is_connected(one));
        let first = relay.upstream.unwrap();
        let two = tx.connect(Instant::now(), relay.listen_addr(), cfg);
        tx.send_frame(Instant::now(), one, 0, Priority::Audio, b"a")
            .unwrap();
        tx.service(Instant::now()).unwrap();
        while relay.rx_engine.stats(first).unwrap().pkts_recv == 0 && Instant::now() < deadline {
            relay.step(Duration::from_millis(1)).unwrap();
            tx.service(Instant::now()).unwrap();
        }
        assert_eq!(relay.rx_engine.stats(first).unwrap().pkts_recv, 1);
        assert!(!tx.is_connected(two));
        assert_eq!((relay.forwarded_pkts(), relay.forwarded_bytes()), (0, 0));
        relay.reset_upstream();
        while !tx.is_connected(two) && Instant::now() < deadline {
            relay.step(Duration::from_millis(1)).unwrap();
            tx.service(Instant::now()).unwrap();
        }
        assert!(tx.is_connected(two));
        assert_ne!(relay.upstream.unwrap(), first);
    }

    #[test]
    fn cut_through_mesh_relay_and_reassembler_4k_and_opus1ms() {
        let mut edge_poll = Poll::new().unwrap();
        let mut edge_events = Events::with_capacity(64);
        let mut edge = Engine::bind(
            edge_poll.registry(),
            Token(1),
            "127.0.0.1:0".parse().unwrap(),
            false,
        )
        .unwrap();
        edge.set_listen_config(MediaLane::Video4k.session_config(100));
        let edge_addr = edge.local_addr();

        let mut relay = MeshRelay::bind(
            "127.0.0.1:0".parse().unwrap(),
            &[edge_addr],
            MediaLane::Video4k,
            100,
        )
        .unwrap();
        let relay_addr = relay.listen_addr();

        let mut origin_poll = Poll::new().unwrap();
        let mut origin_events = Events::with_capacity(64);
        let mut origin = Engine::bind(
            origin_poll.registry(),
            Token(2),
            "127.0.0.1:0".parse().unwrap(),
            false,
        )
        .unwrap();
        let origin_cid = origin.connect(
            Instant::now(),
            relay_addr,
            MediaLane::Video4k.session_config(100),
        );

        let hs_deadline = Instant::now() + Duration::from_secs(2);
        while (!origin.is_connected(origin_cid) || !relay.all_downstream_connected())
            && Instant::now() < hs_deadline
        {
            origin.service(Instant::now()).unwrap();
            relay.step(Duration::from_millis(1)).unwrap();
            edge.service(Instant::now()).unwrap();
            let _ = origin_poll.poll(&mut origin_events, Some(Duration::from_millis(1)));
            let _ = edge_poll.poll(&mut edge_events, Some(Duration::from_millis(1)));
        }
        assert!(origin.is_connected(origin_cid));
        assert!(relay.all_downstream_connected());

        // Send 3 simulated 4K frames (60 KB each) + 5 Opus 1ms frames (80 B each).
        let big_frame: Vec<u8> = (0..60_000).map(|i| (i * 31 + 3) as u8).collect();
        let audio_pkt = vec![0x7Eu8; 80];
        for fid in 0..3u32 {
            origin
                .send_frame(Instant::now(), origin_cid, fid, Priority::Idr, &big_frame)
                .unwrap();
        }
        for fid in 3..8u32 {
            origin
                .send_unit(
                    Instant::now(),
                    origin_cid,
                    fid,
                    0,
                    1,
                    Priority::Audio,
                    &audio_pkt,
                )
                .unwrap();
        }

        let mut reasm = FrameReassembler::new(32);
        let mut objs = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while objs.len() < 8 && Instant::now() < deadline {
            origin.service(Instant::now()).unwrap();
            relay.step(Duration::from_millis(1)).unwrap();
            edge.service(Instant::now()).unwrap();
            while edge.pop_accepted().is_some() {}
            while edge
                .recv_any_with(Instant::now(), |_cid, meta, data| {
                    if let Some(obj) = reasm.push(meta, data) {
                        objs.push(obj);
                    }
                })
                .is_some()
            {}
            let _ = edge_poll.poll(&mut edge_events, Some(Duration::from_millis(1)));
        }
        assert_eq!(objs.len(), 8);
        assert_eq!(objs[0].payload, big_frame);
        assert_eq!(objs[3].payload, audio_pkt);
        assert!(relay.forwarded_pkts() >= 140);
        let old_id = objs[0].conn_id;
        relay.reset_upstream();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !relay.all_downstream_connected() && Instant::now() < deadline {
            relay.step(Duration::from_millis(1)).unwrap();
            edge.service(Instant::now()).unwrap();
        }
        assert!(relay.all_downstream_connected());
        assert_ne!(old_id, edge.pop_accepted().unwrap());
    }
}
