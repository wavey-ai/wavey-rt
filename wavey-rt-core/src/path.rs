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

/// Silence of the current address after which a path with copied packets moves.
const QUIET_US: u64 = 500_000;
/// Time in which the earlier address of a path can get the path back.
const RETURN_US: u64 = 3_000_000;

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

/// What the packets of a path show about its address.
#[derive(Clone, Debug, Default)]
struct Address {
    /// Address before the changes of the last 3 s, and the arrival and send
    /// time of the packet that made the first one.
    moved: Option<(SocketAddr, u64, u32)>,
    /// Somebody sent copies of the packets from another address.
    is_copied: bool,
    /// Arrival and send time of the newest packet from the current address.
    heard: Option<(u64, u32)>,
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
    address: Address,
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
            address: Address::default(),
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
            p.address = Address::default();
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

    /// Handles a packet that passed the authentication. The peer sent it at
    /// `sent_us` of its own clock. `is_newest` is false for a packet that is
    /// older than another one of its type, and for a copy.
    ///
    /// The newest packet from a new address moves the path at once. That packet
    /// can be a copy from somebody else that arrived first. The packet itself
    /// then comes from the earlier address and moves the path back, for 3 s at
    /// most after the change. After that, the path moves only when its address
    /// has sent nothing new for 500 ms.
    pub fn on_authentic_rx(
        &mut self,
        path_id: u8,
        from: SocketAddr,
        now_us: u64,
        sent_us: u32,
        is_newest: bool,
    ) {
        if let Some(p) = self.paths.iter_mut().find(|p| p.id == path_id) {
            let age = |other: u32| sent_us.wrapping_sub(other) as i32;
            let a = &mut p.address;
            a.moved = a.moved.filter(|&(_, at, _)| now_us < at + RETURN_US);
            let is_quiet = a.heard.is_none_or(|(at, _)| now_us >= at + QUIET_US);
            let is_new = if p.peer == from {
                // An old packet can come again at any time.
                a.heard.is_none_or(|(_, sent)| age(sent) > 0)
            } else if matches!(a.moved, Some((old, _, sent)) if old == from && age(sent) >= 0) {
                a.moved = None;
                a.is_copied |= !is_newest;
                true
            } else if is_newest && (!a.is_copied || is_quiet) {
                a.moved.get_or_insert((p.peer, now_us, sent_us));
                true
            } else {
                return;
            };
            if is_new {
                a.heard = Some((now_us, sent_us));
            }
        } else if !is_newest {
            return;
        }
        self.on_rx(path_id, from, now_us);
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

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, 1], port))
    }

    /// One path with the address 1. The sender clock starts before its wrap.
    struct Path(PathManager);

    impl Path {
        fn new() -> Self {
            let mut m = PathManager::new(PathPolicy::BestPath);
            m.add_or_update(0, addr(1), 0);
            Self(m)
        }
        /// A packet that left at `sent` arrives at `now`.
        fn rx(&mut self, port: u16, now: u64, sent: u64, is_newest: bool) -> u16 {
            let ts = (sent as u32).wrapping_sub(100_000);
            let m = &mut self.0;
            m.on_authentic_rx(0, addr(port), now, ts, is_newest);
            m.peer_of(0).unwrap().port()
        }
    }

    #[test]
    fn a_new_address_of_the_peer_moves_the_path_at_once() {
        let mut p = Path::new();
        for t in 1..100 {
            assert_eq!(p.rx(1, t * MS, t * MS, true), 1);
        }
        assert_eq!(p.rx(2, 100 * MS, 100 * MS, true), 2);
        // Packets that left before the change arrive late.
        assert_eq!(p.rx(1, 101 * MS, 98 * MS, false), 2);
        assert_eq!(p.rx(1, 102 * MS, 99 * MS, false), 2);
        // A recorded packet from the earlier address comes too late.
        for t in 103..3_200 {
            assert_eq!(p.rx(2, t * MS, t * MS, true), 2);
        }
        assert_eq!(p.rx(1, 3_200 * MS, 3_190 * MS, false), 2);
        // The peer goes back, and then to a third address.
        assert_eq!(p.rx(1, 3_201 * MS, 3_201 * MS, true), 1);
        assert_eq!(p.rx(3, 3_202 * MS, 3_202 * MS, true), 3);
    }

    #[test]
    fn copies_that_arrive_first_do_not_hold_the_path() {
        // The interval of the packets, and how early the copies are.
        for (every, lead) in [(5, 1), (5, 14), (250, 14), (900, 30)] {
            let mut p = Path::new();
            let mut away = 0;
            for t in 0..20_000u64 {
                if t % every == 0 && t > 0 && t < 19_000 {
                    p.rx(9, t * MS, t * MS, true);
                }
                if t >= lead && (t - lead) % every == 0 && t > lead {
                    let sent = (t - lead) * MS;
                    assert_eq!(p.rx(1, t * MS, sent, false), 1, "{every} {lead} {t}");
                }
                away += u64::from(p.0.peer_of(0) != Some(addr(1)));
            }
            // Below the limit of 500 ms, only the first copy has an effect.
            let limit = if every < 500 { lead } else { 21 * lead };
            assert!(away <= limit, "{every} {lead}: {away} ms");
        }
    }

    #[test]
    fn a_path_with_copied_packets_moves_after_silence() {
        let mut p = Path::new();
        p.rx(1, MS, MS, true);
        assert_eq!(p.rx(9, 5 * MS, 5 * MS, true), 9);
        assert_eq!(p.rx(1, 6 * MS, 5 * MS, false), 1);
        // The peer gets the address 2. A recorded packet does not hold the old one.
        for t in (10..505).step_by(5) {
            assert_eq!(p.rx(2, t * MS, t * MS, true), 1);
            assert_eq!(p.rx(1, t * MS, 4 * MS, false), 1);
        }
        assert_eq!(p.rx(2, 510 * MS, 510 * MS, true), 2);
        assert_eq!(p.rx(1, 511 * MS, 4 * MS, false), 2);
    }

    #[test]
    fn copies_from_several_addresses_do_not_hold_the_path() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rng = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for run in 0..200 {
            let every = [2, 5, 20, 250][run % 4];
            let mut packets = Vec::new();
            for i in 0..5_000 / every {
                let sent = i * every;
                packets.push((sent + 20 + rng(10), 1, sent));
                for _ in 0..rng(3) {
                    packets.push((sent + rng(200), 5 + rng(3) as u16, sent));
                }
            }
            packets.sort_unstable();
            let mut p = Path::new();
            let (mut newest, mut last, mut away) = (0, 0, 0);
            for (now, port, sent) in packets {
                if p.0.peer_of(0) != Some(addr(1)) {
                    away += now - last;
                }
                last = now;
                p.rx(port, now * MS, sent * MS, sent > newest);
                newest = newest.max(sent);
            }
            // The path is away from the first copy to the packet itself.
            assert!(away <= 60, "run {run}: {away} ms");
        }
    }
}
