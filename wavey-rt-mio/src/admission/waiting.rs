//! Which of the callers that only wait gives way when a table is full.
//!
//! A caller that has been heard reads what is sent to its address, so that
//! address is its own. Whoever wants to fill a table needs many sessions but
//! has few addresses, while honest callers come from many. So the place is
//! taken from the host with the most callers waiting, of its sockets from the
//! one with the most, and there from the caller that has waited longest. A
//! crowd behind one address (a relay, a carrier's NAT) is at a disadvantage
//! only when it is the largest there is, and not against itself.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::hash::Hash;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};

/// What one party has of its own: an IPv4 address, or an IPv6 network of 2^80
/// (the most that is commonly given to one).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Host(u64);

impl Host {
    fn of(addr: SocketAddr) -> Self {
        // (A socket for both families shows IPv4 as ::ffff:a.b.c.d.)
        match addr.ip().to_canonical() {
            IpAddr::V4(ip) => Self(ip.to_bits().into()),
            IpAddr::V6(ip) => Self(1 << 48 | (ip.to_bits() >> 80) as u64),
        }
    }
}

/// Callers in groups, and the groups in order within what they belong to
/// (`O`): the last one is the largest, and of those as large the one whose
/// oldest caller has waited longest.
struct Groups<O, K> {
    /// Callers are numbered as they come.
    members: BTreeSet<(K, u64)>,
    sizes: HashMap<K, u32>,
    order: BTreeSet<(O, u32, Reverse<u64>, K)>,
}

impl<O: Copy + Ord, K: Copy + Ord + Hash> Groups<O, K> {
    fn new() -> Self {
        Self {
            members: BTreeSet::new(),
            sizes: HashMap::new(),
            order: BTreeSet::new(),
        }
    }

    fn oldest(&self, group: K) -> Option<u64> {
        let first = self.members.range((group, 0)..).next()?;
        (first.0 == group).then_some(first.1)
    }

    fn place(&self, of: O, group: K) -> Option<(O, u32, Reverse<u64>, K)> {
        let size = *self.sizes.get(&group)?;
        Some((of, size, Reverse(self.oldest(group)?), group))
    }

    fn insert(&mut self, of: O, group: K, number: u64) {
        if let Some(place) = self.place(of, group) {
            self.order.remove(&place);
        }
        self.members.insert((group, number));
        *self.sizes.entry(group).or_default() += 1;
        self.order.extend(self.place(of, group));
    }

    fn remove(&mut self, of: O, group: K, number: u64) {
        if let Some(place) = self.place(of, group) {
            self.order.remove(&place);
        }
        self.members.remove(&(group, number));
        if let Some(size) = self.sizes.get_mut(&group) {
            *size -= 1;
            if *size == 0 {
                self.sizes.remove(&group);
            }
        }
        self.order.extend(self.place(of, group));
    }
}

/// The callers of one engine that have been heard, by slot.
pub(super) struct Waiting {
    /// Where the caller of a slot was heard, and its number while it has not
    /// proven its keys.
    slots: HashMap<u32, (SocketAddr, Option<u64>)>,
    numbers: HashMap<u64, u32>,
    next: u64,
    hosts: Groups<(), Host>,
    sockets: Groups<Host, SocketAddr>,
    /// Sessions of a host, those included that need not fear for their place.
    all: HashMap<Host, u32>,
}

impl Waiting {
    pub(super) fn new() -> Self {
        Self {
            slots: HashMap::new(),
            numbers: HashMap::new(),
            next: 0,
            hosts: Groups::new(),
            sockets: Groups::new(),
            all: HashMap::new(),
        }
    }

    /// The caller of `slot` has been heard at `from`.
    pub(super) fn heard(&mut self, slot: u32, from: SocketAddr) {
        self.gone(slot);
        let (host, number) = (Host::of(from), self.next);
        self.next += 1;
        self.slots.insert(slot, (from, Some(number)));
        self.numbers.insert(number, slot);
        self.hosts.insert((), host, number);
        self.sockets.insert(host, from, number);
        *self.all.entry(host).or_default() += 1;
    }

    /// It has proven its keys and keeps its place from here on. `from` is where
    /// it is now, for one that was not heard before.
    pub(super) fn proven(&mut self, slot: u32, from: SocketAddr) {
        match self.slots.get(&slot).copied() {
            Some((at, number)) => {
                self.wait_no_more(at, number);
                self.slots.insert(slot, (at, None));
            }
            None => {
                self.slots.insert(slot, (from, None));
                *self.all.entry(Host::of(from)).or_default() += 1;
            }
        }
    }

    pub(super) fn gone(&mut self, slot: u32) {
        let Some((at, number)) = self.slots.remove(&slot) else {
            return;
        };
        self.wait_no_more(at, number);
        let host = Host::of(at);
        if let Some(n) = self.all.get_mut(&host) {
            *n -= 1;
            if *n == 0 {
                self.all.remove(&host);
            }
        }
    }

    fn wait_no_more(&mut self, at: SocketAddr, number: Option<u64>) {
        if let Some(number) = number {
            let host = Host::of(at);
            self.numbers.remove(&number);
            self.hosts.remove((), host, number);
            self.sockets.remove(host, at, number);
        }
    }

    /// The slots that give way, first to last, one for each socket.
    fn order(&self) -> impl Iterator<Item = (Host, u32)> + '_ {
        const LOWEST: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
        self.hosts.order.iter().rev().flat_map(move |&(.., host)| {
            let from = |host| (host, 0, Reverse(u64::MAX), LOWEST);
            self.sockets
                .order
                .range(from(host)..from(Host(host.0 + 1)))
                .rev()
                .map(move |&(_, _, Reverse(number), _)| (host, self.numbers[&number]))
        })
    }

    /// The slot that gives way to a caller at `newcomer`, one that `last`
    /// names only if there is no other. None if there is nobody, or if the
    /// newcomer's host has more sessions than the one that would lose its
    /// place: such a host takes no more from those that have fewer.
    pub(super) fn gives_way(
        &self,
        newcomer: SocketAddr,
        last: impl Fn(u32) -> bool,
    ) -> Option<u32> {
        let (host, slot) = self
            .order()
            .find(|&(_, slot)| !last(slot))
            .or_else(|| self.order().next())?;
        let all = |host| self.all.get(&host).copied().unwrap_or(0);
        let theirs = Host::of(newcomer);
        (theirs == host || all(theirs) <= all(host)).then_some(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ip: &str, port: u16) -> SocketAddr {
        SocketAddr::new(ip.parse().unwrap(), port)
    }

    fn next(w: &Waiting) -> Option<u32> {
        w.gives_way(at("203.0.113.9", 9), |_| false)
    }

    #[test]
    fn the_largest_crowd_gives_way() {
        let mut w = Waiting::new();
        assert_eq!(next(&w), None);
        // Everybody has one: the oldest goes, whatever its address.
        for (slot, ip) in ["192.0.2.7", "192.0.2.200", "2001:db8::1", "192.0.2.1"]
            .iter()
            .enumerate()
        {
            w.heard(slot as u32, at(ip, 5_000));
        }
        assert_eq!(next(&w), Some(0));
        // Two from one address: the older of those.
        w.heard(4, at("192.0.2.200", 5_001));
        assert_eq!(next(&w), Some(1));
        // The address counts, not the port, and of its sockets the fullest.
        w.heard(5, at("192.0.2.200", 5_001));
        assert_eq!(next(&w), Some(4));
        // An IPv6 network is one host, and an IPv4 address in IPv6 is not one.
        for n in 0..4 {
            w.heard(10 + n, at(&format!("2001:db8:0:{n}::{n}"), 7));
            w.heard(20 + n, at(&format!("::ffff:198.51.100.{n}"), 7));
        }
        assert_eq!(next(&w), Some(2));
        // The one to spare goes when it is alone.
        assert_eq!(w.gives_way(at("192.0.2.1", 1), |s| s == 2), Some(10));
        for slot in (0..30).filter(|&s| s != 2) {
            w.gone(slot);
        }
        assert_eq!(w.gives_way(at("192.0.2.1", 1), |s| s == 2), Some(2));
        w.gone(2);
        assert_eq!(next(&w), None);
        assert!(w.all.is_empty() && w.slots.is_empty() && w.numbers.is_empty());
    }

    /// Those that proved their keys keep their places, and count against more
    /// from the same host.
    #[test]
    fn a_host_does_not_take_from_those_with_fewer() {
        let mut w = Waiting::new();
        w.heard(0, at("192.0.2.1", 1));
        for slot in 1..=5 {
            w.heard(slot, at("192.0.2.2", 1));
            w.proven(slot, at("192.0.2.77", 1));
        }
        w.proven(6, at("192.0.2.3", 1));
        assert_eq!(w.gives_way(at("192.0.2.2", 9), |_| false), None);
        assert_eq!(w.gives_way(at("192.0.2.3", 9), |_| false), Some(0));
        assert_eq!(w.gives_way(at("192.0.2.77", 9), |_| false), Some(0));
        w.heard(7, at("192.0.2.2", 1));
        w.gone(0);
        assert_eq!(w.gives_way(at("192.0.2.2", 9), |_| false), Some(7));
    }

    /// Against a list of all, over callers that come, prove themselves and go.
    #[test]
    fn equals_a_search_through_all() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |n: u64| {
            x = x.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            (x >> 33) % n
        };
        let mut w = Waiting::new();
        // (slot, address, waits), oldest first.
        let mut all: Vec<(u32, SocketAddr, bool)> = Vec::new();
        for step in 0..30_000u32 {
            let slot = rnd(60) as u32;
            let known = all.iter().position(|c| c.0 == slot);
            match (rnd(4), known) {
                (0 | 1, None) => {
                    let ip = format!("192.0.2.{}", rnd(3) * rnd(4));
                    let from = at(&ip, rnd(3) as u16);
                    w.heard(slot, from);
                    all.push((slot, from, true));
                }
                (2, Some(i)) => {
                    w.proven(slot, at("198.51.100.1", 1));
                    all[i].2 = false;
                }
                (3, Some(i)) => {
                    w.gone(slot);
                    all.remove(i);
                }
                _ => {}
            }
            let count =
                |f: &dyn Fn(&SocketAddr) -> bool| all.iter().filter(|c| c.2 && f(&c.1)).count();
            let waits = || all.iter().filter(|c| c.2);
            let first = |f: &dyn Fn(&SocketAddr) -> bool| waits().position(|c| f(&c.1));
            let want = waits()
                .enumerate()
                .max_by_key(|(n, (_, a, _))| {
                    let host = |b: &SocketAddr| b.ip() == a.ip();
                    let socket = |b: &SocketAddr| b == a;
                    (
                        (count(&host), Reverse(first(&host))),
                        (count(&socket), Reverse(first(&socket))),
                        Reverse(*n),
                    )
                })
                .map(|(_, c)| c.0);
            assert_eq!(next(&w), want, "step {step}");
        }
    }
}
