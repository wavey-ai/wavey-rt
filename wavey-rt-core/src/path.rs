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

#[derive(Clone, Debug)]
pub struct PathState {
    pub id: u8,
    pub peer: SocketAddr,
    pub rtt: RttEstimator,
    pub loss_ppm: u32,
    pub last_rx_us: u64,
    pub last_tx_us: u64,
    pub packets_tx: u64,
    pub packets_rx: u64,
    pub active: bool,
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
pub struct PathManager {
    paths: Vec<PathState>,
    policy: PathPolicy,
    rr_cursor: usize,
    /// Path timeout (µs) before marking a path degraded/inactive.
    idle_timeout_us: u64,
}

impl PathManager {
    pub fn new(policy: PathPolicy) -> Self {
        Self {
            paths: Vec::with_capacity(2),
            policy,
            rr_cursor: 0,
            idle_timeout_us: 3_000_000,
        }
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
        if let Some(p) = self.paths.iter_mut().find(|p| p.id == id) {
            p.peer = peer;
            p.active = true;
            p.last_rx_us = now_us;
            return true;
        }
        if self.paths.len() >= MAX_PATHS {
            return false;
        }
        self.paths.push(PathState::new(id, peer, now_us));
        true
    }

    /// Handles incoming traffic on `path_id` from `from` (automatic NAT
    /// migration when the peer's IP/port changes for a valid `conn_id`).
    pub fn on_rx(&mut self, path_id: u8, from: SocketAddr, now_us: u64) {
        if let Some(p) = self.paths.iter_mut().find(|p| p.id == path_id) {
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
        if let Some(p) = self.paths.iter_mut().find(|p| p.id == path_id) {
            p.rtt.update(rtt_us);
        }
    }

    pub fn update_loss(&mut self, path_id: u8, loss_ppm: u32) {
        if let Some(p) = self.paths.iter_mut().find(|p| p.id == path_id) {
            p.loss_ppm = loss_ppm;
        }
    }

    pub(crate) fn sent_duplicate(&mut self, id: u8, now_us: u64) {
        if let Some(p) = self.paths.iter_mut().find(|p| p.id == id) {
            p.packets_tx += 1;
            p.last_tx_us = now_us;
        }
    }

    pub fn peer_of(&self, path_id: u8) -> Option<SocketAddr> {
        self.paths.iter().find(|p| p.id == path_id).map(|p| p.peer)
    }

    pub fn paths(&self) -> &[PathState] {
        &self.paths
    }

    /// Chooses the primary (and optional duplicate backup) path IDs for a
    /// packet of `priority` at `now_us`.
    pub fn select_paths(&mut self, priority: Priority, now_us: u64) -> (u8, Option<u8>) {
        if self.paths.is_empty() {
            return (0, None);
        }
        if self.paths.len() == 1 {
            let p = &mut self.paths[0];
            p.last_tx_us = now_us;
            p.packets_tx += 1;
            return (p.id, None);
        }

        // Find best two active paths by score.
        let mut best = (usize::MAX, u64::MAX);
        let mut second = (usize::MAX, u64::MAX);
        for (i, p) in self.paths.iter().enumerate() {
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
                    let n = self.paths.len();
                    let mut picked = b_idx;
                    for step in 0..n {
                        let idx = (self.rr_cursor + step) % n;
                        let p = &self.paths[idx];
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

        let p0 = self.paths[chosen.0].id;
        self.paths[chosen.0].last_tx_us = now_us;
        self.paths[chosen.0].packets_tx += 1;
        let p1 = chosen
            .1
            .filter(|&i| {
                self.paths[i].active
                    && now_us.saturating_sub(self.paths[i].last_rx_us) <= self.idle_timeout_us
            })
            .map(|idx| self.paths[idx].id);
        (p0, p1)
    }
}
