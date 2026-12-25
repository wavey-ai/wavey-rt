//! Native multipath bonding & Connection-ID migration for `wavey-rt`.
//!
//! Up to [`MAX_PATHS`] concurrent WAN paths (e.g. fiber + 5G + Starlink) can
//! belong to a single session. Each path tracks its own RTT, loss rate,
//! address, and liveness:
//! - **Connection migration**: a validated packet with a known `conn_id` from
//!   a new `SocketAddr` updates the path's peer address with zero dropped
//!   frames (NAT rebinding / cellular handover).
//! - **Active-active bonding**: stripes normal packets across healthy paths
//!   weighted by inverse RTT/loss, and optionally duplicates `Audio` + `Idr`
//!   packets across the top-2 distinct paths for zero-drop failover.

use crate::rtt::RttEstimator;
use crate::wire::Priority;
use std::net::SocketAddr;

/// Maximum simultaneous WAN paths per session.
pub const MAX_PATHS: usize = 8;

/// Multipath scheduling policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PathPolicy {
    /// Use the lowest-score (best RTT + lowest loss) path, failing over
    /// automatically if it degrades or times out.
    #[default]
    BestPath,
    /// Stripe packets across all healthy paths weighted by quality, and
    /// duplicate `Audio` / `Idr` frames onto the top-2 paths.
    BondedWithCriticalDup,
    /// Duplicate every packet across the top-2 healthy paths (ultra-reliable
    /// live contribution over dual WANs).
    FullDuplicate,
}

/// What a received datagram reads and writes comes first, on one cache line.
#[derive(Clone, Debug)]
#[repr(C)]
pub struct PathState {
    pub peer: SocketAddr,
    pub last_rx_us: u64,
    pub packets_rx: u64,
    pub id: u8,
    pub active: bool,
    pub loss_ppm: u32,
    pub last_tx_us: u64,
    pub packets_tx: u64,
    pub rtt: RttEstimator,
}

const _: () = assert!(std::mem::offset_of!(PathState, last_tx_us) + 8 <= 64);

/// The paths of a session. Nearly every session has one, which is held in
/// place: finding it costs no pointer and no cache line of its own.
#[derive(Clone, Debug)]
enum PathTable {
    Empty,
    One(PathState),
    Many(Vec<PathState>),
}

impl PathTable {
    #[inline]
    fn as_slice(&self) -> &[PathState] {
        match self {
            Self::Empty => &[],
            Self::One(p) => std::slice::from_ref(p),
            Self::Many(v) => v,
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [PathState] {
        match self {
            Self::Empty => &mut [],
            Self::One(p) => std::slice::from_mut(p),
            Self::Many(v) => v,
        }
    }

    fn push(&mut self, path: PathState) {
        *self = match std::mem::replace(self, Self::Empty) {
            Self::Empty => Self::One(path),
            Self::One(first) => Self::Many(vec![first, path]),
            Self::Many(mut v) => {
                v.push(path);
                Self::Many(v)
            }
        };
    }
}

impl PathState {
    pub fn new(id: u8, peer: SocketAddr, now_us: u64) -> Self {
        Self {
            id,
            peer,
            rtt: RttEstimator::new(),
            loss_ppm: 0,
            last_rx_us: now_us,
            last_tx_us: now_us,
            packets_tx: 0,
            packets_rx: 0,
            active: true,
        }
    }

    /// Lower score is better: combines smoothed RTT (µs) with a steep loss penalty.
    #[inline]
    pub fn score(&self) -> u64 {
        let rtt = self.rtt.srtt_us() as u64;
        // Every 1% loss (10_000 ppm) adds 25 ms equivalent penalty.
        let loss_pen = (self.loss_ppm as u64 * 25) / 10;
        rtt.saturating_add(loss_pen)
    }
}

/// Manages the set of active WAN paths for a session.
#[derive(Clone, Debug)]
#[repr(C)]
pub struct PathManager {
    table: PathTable,
    policy: PathPolicy,
    rr_cursor: usize,
    /// Path timeout (µs) before marking a path degraded/inactive.
    idle_timeout_us: u64,
}

impl PathManager {
    pub fn new(policy: PathPolicy) -> Self {
        Self {
            table: PathTable::Empty,
            policy,
            rr_cursor: 0,
            idle_timeout_us: 3_000_000,
        }
    }

    #[inline]
    fn find_mut(&mut self, id: u8) -> Option<&mut PathState> {
        self.table.as_mut_slice().iter_mut().find(|p| p.id == id)
    }

    #[inline]
    pub fn policy(&self) -> PathPolicy {
        self.policy
    }

    #[inline]
    pub fn set_policy(&mut self, policy: PathPolicy) {
        self.policy = policy;
    }

    /// Registers a path with explicit `id` (or updates its peer address).
    pub fn add_or_update(&mut self, id: u8, peer: SocketAddr, now_us: u64) -> bool {
        if let Some(p) = self.find_mut(id) {
            p.peer = peer;
            p.active = true;
            p.last_rx_us = now_us;
            return true;
        }
        if self.paths().len() >= MAX_PATHS {
            return false;
        }
        self.table.push(PathState::new(id, peer, now_us));
        true
    }

    /// Handles incoming traffic on `path_id` from `from` (automatic NAT
    /// migration when the peer's IP/port changes for a valid `conn_id`).
    #[inline]
    pub fn on_rx(&mut self, path_id: u8, from: SocketAddr, now_us: u64) {
        if let Some(p) = self.find_mut(path_id) {
            if p.peer != from {
                p.peer = from;
            }
            p.last_rx_us = now_us;
            p.packets_rx += 1;
            p.active = true;
        } else {
            self.add_or_update(path_id, from, now_us);
        }
    }

    pub fn update_rtt(&mut self, path_id: u8, rtt_us: u64) {
        if let Some(p) = self.find_mut(path_id) {
            p.rtt.update(rtt_us);
        }
    }

    pub fn update_loss(&mut self, path_id: u8, loss_ppm: u32) {
        if let Some(p) = self.find_mut(path_id) {
            p.loss_ppm = loss_ppm;
        }
    }

    pub(crate) fn sent_duplicate(&mut self, id: u8, now_us: u64) {
        if let Some(p) = self.find_mut(id) {
            p.packets_tx += 1;
            p.last_tx_us = now_us;
        }
    }

    #[inline]
    pub fn peer_of(&self, path_id: u8) -> Option<SocketAddr> {
        self.paths()
            .iter()
            .find(|p| p.id == path_id)
            .map(|p| p.peer)
    }

    #[inline]
    pub fn paths(&self) -> &[PathState] {
        self.table.as_slice()
    }

    /// How many datagrams a packet of `priority` is at most: two if a second
    /// path may get a copy.
    #[inline]
    pub(crate) fn copies(&self, priority: Priority) -> usize {
        let twice = match self.policy {
            PathPolicy::BestPath => false,
            PathPolicy::FullDuplicate => true,
            PathPolicy::BondedWithCriticalDup => {
                matches!(priority, Priority::Audio | Priority::Idr)
            }
        };
        1 + usize::from(twice && self.paths().len() > 1)
    }

    /// Chooses the primary (and optional duplicate backup) path IDs for a
    /// packet of `priority` at `now_us`.
    pub fn select_paths(&mut self, priority: Priority, now_us: u64) -> (u8, Option<u8>) {
        let paths = self.table.as_mut_slice();
        if paths.is_empty() {
            return (0, None);
        }
        if let [p] = paths {
            p.last_tx_us = now_us;
            p.packets_tx += 1;
            return (p.id, None);
        }

        // Find best two active paths by score.
        let mut best = (usize::MAX, u64::MAX);
        let mut second = (usize::MAX, u64::MAX);
        for (i, p) in paths.iter().enumerate() {
            let alive = p.active && now_us.saturating_sub(p.last_rx_us) <= self.idle_timeout_us;
            let sc = if alive {
                p.score()
            } else {
                p.score().saturating_add(10_000_000)
            };
            if sc < best.1 {
                second = best;
                best = (i, sc);
            } else if sc < second.1 {
                second = (i, sc);
            }
        }
        let b_idx = if best.0 == usize::MAX { 0 } else { best.0 };
        let s_idx = if second.0 == usize::MAX {
            None
        } else {
            Some(second.0)
        };

        let chosen = match self.policy {
            PathPolicy::BestPath => (b_idx, None),
            PathPolicy::FullDuplicate => (b_idx, s_idx),
            PathPolicy::BondedWithCriticalDup => {
                if matches!(priority, Priority::Audio | Priority::Idr) {
                    (b_idx, s_idx)
                } else {
                    // Stripe across healthy paths whose score is within 2x of best.
                    let n = paths.len();
                    let mut picked = b_idx;
                    for step in 0..n {
                        let idx = (self.rr_cursor + step) % n;
                        let p = &paths[idx];
                        let alive =
                            p.active && now_us.saturating_sub(p.last_rx_us) <= self.idle_timeout_us;
                        if alive && p.score() <= best.1.saturating_mul(2).max(20_000) {
                            picked = idx;
                            self.rr_cursor = (idx + 1) % n;
                            break;
                        }
                    }
                    (picked, None)
                }
            }
        };

        let p0 = paths[chosen.0].id;
        paths[chosen.0].last_tx_us = now_us;
        paths[chosen.0].packets_tx += 1;
        let p1 = chosen
            .1
            .filter(|&i| {
                paths[i].active
                    && now_us.saturating_sub(paths[i].last_rx_us) <= self.idle_timeout_us
            })
            .map(|idx| paths[idx].id);
        (p0, p1)
    }
}
