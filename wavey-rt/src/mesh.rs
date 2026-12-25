//! Transport profiles, frame reassembly and single-upstream packet forwarding.

use mio::{Events, Poll, Token};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveredPacket, Priority, SessionConfig, SessionStats};
use wavey_rt_mio::{poll_deadline, Engine};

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
    // Lazily allocated only if fragments arrive out of order (0 allocs on
    // in-order 4K frames). Offsets fit in u32 even for 65535 fragments.
    spans: Vec<Option<(u32, u32)>>,
    ordered: bool,
    // Remember per-fragment lengths for fast backfill if an out-of-order
    // fragment arrives mid-frame (only needed when transitioning ordered -> unordered).
    ordered_ends: Vec<u32>,
}

/// Bounded sliding-window object reassembler for Needletail edges.
///
/// Reassembles variable-size 4K fMP4 frames (up to 1,500+ fragments) and
/// single-packet 1 ms Opus / PCM audio frames with bounded memory (`max_active`).
pub struct FrameReassembler {
    max_active: usize,
    active: BTreeMap<(u32, u32), PartialObject>,
    order: VecDeque<(u32, u32)>,
    pub completed: u64,
    pub evicted_incomplete: u64,
}

impl FrameReassembler {
    pub fn new(max_active: usize) -> Self {
        Self {
            max_active: max_active.max(1),
            active: BTreeMap::new(),
            order: VecDeque::with_capacity(max_active.max(1)),
            completed: 0,
            evicted_incomplete: 0,
        }
    }

    /// Discard pending objects when a connection closes, before reusing its ID.
    pub fn clear_connection(&mut self, conn_id: u32) {
        self.active.retain(|&(cid, _), _| cid != conn_id);
        self.order.retain(|&(cid, _)| cid != conn_id);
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
            if self.active.contains_key(&key) {
                return None;
            }
            self.completed += 1;
            return Some(ReassembledObject {
                conn_id: meta.conn_id,
                frame_id: meta.frame_id,
                priority: meta.priority,
                sender_ts_us: meta.sender_ts_us,
                payload: data.to_vec(),
                fec_healed_frags: u16::from(meta.recovered_by_fec),
                rexmit_frags: u16::from(meta.retransmitted),
            });
        }

        if !self.active.contains_key(&key) {
            if self.active.len() == self.max_active {
                let oldest = self
                    .order
                    .pop_front()
                    .expect("entry for each active object");
                self.active.remove(&oldest);
                self.evicted_incomplete += 1;
            }
            self.active.insert(
                key,
                PartialObject {
                    frag_count: meta.frag_count,
                    received: 0,
                    priority: meta.priority,
                    sender_ts_us: meta.sender_ts_us,
                    fec_healed: 0,
                    rexmits: 0,
                    payload: Vec::with_capacity((fc * data.len()).min(4 * 1024 * 1024)),
                    spans: Vec::new(),
                    ordered: true,
                    ordered_ends: Vec::new(),
                },
            );
            self.order.push_back(key);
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
                // (all fragments except possibly the last are uniform MTU on ordered streams).
                if !entry.ordered_ends.is_empty()
                    || (entry.received > 0
                        && data.len() * (entry.received as usize + 1) != entry.payload.len())
                {
                    if entry.ordered_ends.is_empty() {
                        let unit = (entry.payload.len() - data.len()) / entry.received as usize;
                        entry.ordered_ends.reserve(fc);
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
                // Transition from ordered fast path to sparse `spans` table.
                entry.ordered = false;
                entry.spans = vec![None; fc];
                if entry.received > 0 {
                    if entry.ordered_ends.is_empty() {
                        let unit = entry.payload.len() / entry.received as usize;
                        for i in 0..entry.received as usize {
                            entry.spans[i] = Some(((i * unit) as u32, ((i + 1) * unit) as u32));
                        }
                    } else {
                        let mut prev = 0u32;
                        for (i, &end) in entry.ordered_ends.iter().enumerate() {
                            entry.spans[i] = Some((prev, end));
                            prev = end;
                        }
                        entry.ordered_ends.clear();
                    }
                }
                if fi == 0 {
                    entry.sender_ts_us = meta.sender_ts_us;
                }
                let start = entry.payload.len();
                entry.payload.extend_from_slice(data);
                entry.spans[fi] = Some((start as u32, entry.payload.len() as u32));
                entry.received += 1;
                entry.fec_healed += u16::from(meta.recovered_by_fec);
                entry.rexmits += u16::from(meta.retransmitted);
            }
        } else {
            if entry.spans[fi].is_some() {
                return None;
            }
            if fi == 0 {
                entry.sender_ts_us = meta.sender_ts_us;
            }
            let start = entry.payload.len();
            entry.payload.extend_from_slice(data);
            entry.spans[fi] = Some((start as u32, entry.payload.len() as u32));
            entry.received += 1;
            entry.fec_healed += u16::from(meta.recovered_by_fec);
            entry.rexmits += u16::from(meta.retransmitted);
        }
        if entry.received != entry.frag_count {
            return None;
        }

        let obj = self.active.remove(&key)?;
        if self.order.front() == Some(&key) {
            self.order.pop_front();
        } else if let Some(pos) = self.order.iter().position(|&k| k == key) {
            self.order.remove(pos);
        }
        // Sessions normally deliver in sequence, so transfer the original
        // allocation directly. Repack only shuffled or interleaved input.
        let payload = if obj.ordered {
            obj.payload
        } else {
            let mut sorted = Vec::with_capacity(obj.payload.len());
            for (start, end) in obj.spans.into_iter().flatten() {
                sorted.extend_from_slice(&obj.payload[start as usize..end as usize]);
            }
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

/// Forward one upstream to independent downstream sessions without waiting
/// for complete frames. Call reset_upstream when replacing the origin. The
/// relay refuses other origins until then, also when the origin closed its
/// session.
pub struct MeshRelay {
    poll: Poll,
    events: Events,
    rx_engine: Engine,
    tx_engine: Engine,
    upstream: Option<u32>,
    peers: Vec<SocketAddr>,
    config: SessionConfig,
    tx_conns: Vec<u32>,
    forwarded_pkts: u64,
    forwarded_bytes: u64,
}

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
        rx_engine.set_single_listener(cfg.clone());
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
            poll,
            events: Events::with_capacity(128),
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
        // A closed session keeps its place while its event is unread.
        // reset_upstream frees the place.
        if let Some(id) = self.rx_engine.pop_accepted() {
            self.upstream = Some(id);
        }
        // The downstream side only consumes control traffic.
        while self.tx_engine.recv_any_with(now, |_, _, _| ()).is_some() {}

        let mut moved = 0usize;
        let mut processed = 0usize;
        let mut ts = Instant::now();
        let tx_engine = &mut self.tx_engine;
        let tx_conns = &self.tx_conns;
        let forwarded_pkts = &mut self.forwarded_pkts;
        let forwarded_bytes = &mut self.forwarded_bytes;
        while self
            .rx_engine
            .recv_any_with(ts, |_cid, meta, data| {
                processed += 1;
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
                    moved += 1;
                }
            })
            .is_some()
        {
            if processed.is_multiple_of(32) {
                ts = Instant::now();
                tx_engine.service(ts)?;
            }
        }
        if moved > 0 {
            self.tx_engine.service(Instant::now())?;
        }

        let now = Instant::now();
        let w1 = self.rx_engine.next_timeout(now).unwrap_or(max_wait);
        let w2 = self.tx_engine.next_timeout(now).unwrap_or(max_wait);
        let wait = w1.min(w2).min(max_wait);
        if !wait.is_zero() {
            poll_deadline(&mut self.poll, &mut self.events, wait)?;
        }
        Ok(moved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wavey_rt_core::CloseReason;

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

    /// Serves the relay and its two neighbors until `done`.
    fn serve(
        relay: &mut MeshRelay,
        up: &mut Engine,
        edge: &mut Engine,
        mut done: impl FnMut(&mut MeshRelay, &mut Engine, &mut Engine) -> bool,
    ) {
        let end = Instant::now() + Duration::from_secs(5);
        while !done(relay, up, edge) {
            assert!(Instant::now() < end, "no result");
            up.service(Instant::now()).unwrap();
            relay.step(Duration::from_millis(1)).unwrap();
            edge.service(Instant::now()).unwrap();
        }
    }

    #[test]
    fn an_origin_that_closes_keeps_the_relay_until_a_reset() {
        let p = Poll::new().unwrap();
        let bind = "127.0.0.1:0".parse().unwrap();
        let cfg = MediaLane::AudioPcm24.session_config(40);
        let mut edge = Engine::bind(p.registry(), Token(4), bind, false).unwrap();
        edge.set_listen_config(cfg.clone());
        let to = [edge.local_addr()];
        let mut relay = MeshRelay::bind(bind, &to, MediaLane::AudioPcm24, 40).unwrap();
        let mut up = Engine::bind(p.registry(), Token(5), bind, false).unwrap();
        let mut frames = FrameReassembler::new(8);
        let mut objects = Vec::new();
        let mut packets = 0;
        let mut read = |edge: &mut Engine| {
            let now = Instant::now();
            while edge
                .recv_any_with(now, |_, meta, data| {
                    packets += 1;
                    objects.extend(frames.push(meta, data).map(|o| o.payload));
                })
                .is_some()
            {}
            (packets, objects.clone())
        };
        let send = |up: &mut Engine, id, parts: std::ops::Range<u16>, byte: u8| {
            for i in parts {
                up.send_unit(Instant::now(), id, 5, i, 3, Priority::Audio, &[byte; 10])
                    .unwrap();
            }
        };
        // The first origin leaves in the middle of frame 5.
        let one = up.connect(Instant::now(), relay.listen_addr(), cfg.clone());
        serve(&mut relay, &mut up, &mut edge, |r, up, _| {
            up.is_connected(one) && r.all_downstream_connected()
        });
        send(&mut up, one, 0..2, b'A');
        up.close(Instant::now(), one, CloseReason::GOING_AWAY);
        serve(&mut relay, &mut up, &mut edge, |_, up, edge| {
            read(edge).0 == 2 && up.closed(one).is_none()
        });
        let first = relay.upstream.unwrap();
        assert!(relay.rx_engine.closed(first).is_some());
        // The next origin waits for the reset, and the relay does not spin.
        let two = up.connect(Instant::now(), relay.listen_addr(), cfg);
        let end = Instant::now() + Duration::from_millis(150);
        serve(&mut relay, &mut up, &mut edge, |_, _, _| {
            Instant::now() > end
        });
        assert!(!up.is_connected(two));
        assert_eq!(relay.upstream, Some(first));
        let wait = relay.rx_engine.next_timeout(Instant::now());
        assert!(wait.is_none_or(|w| !w.is_zero()));
        relay.reset_upstream();
        serve(&mut relay, &mut up, &mut edge, |r, up, _| {
            up.is_connected(two) && r.all_downstream_connected()
        });
        assert!(relay.rx_engine.stats(first).is_none());
        send(&mut up, two, 0..3, b'B');
        serve(&mut relay, &mut up, &mut edge, |_, _, edge| {
            read(edge).0 == 5
        });
        // Frame 5 of the second origin has none of the earlier bytes.
        assert_eq!(read(&mut edge).1, [vec![b'B'; 30]]);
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
