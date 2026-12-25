//! Which hosts get no GSO trains for now: the one rule of both I/O backends.
//!
//! A host is put here when the kernel refused a train to it and then took
//! the same datagrams singly. Anybody who watches can bring that about for
//! his own address, by having the path MTU to it lowered (ICMP). So a
//! refusal counts for that host only, however many hosts there are.
//!
//! Times are the engine's clock, in microseconds.

use std::net::{IpAddr, Ipv4Addr};

/// How long a refusal is remembered. After it a train is tried again: where
/// the path still refuses, that costs one more system call per host, and
/// nothing is lost or late (the datagrams leave singly at once).
pub const GSO_RETRY_US: u64 = 60_000_000;

const SETS: usize = 128;
/// (Neighbouring addresses spread evenly over the sets, others do not: with
/// four places to a set, and as many in all, some of 200 scattered hosts
/// would already push each other out. With eight that begins near 300.)
const WAYS: usize = 8;
/// How many hosts can be remembered at a time, at best.
pub const PLACES: usize = SETS * WAYS;

/// `EIO` means that the route cannot segment, whatever the size: IPsec, or
/// on older kernels a device without checksum offload. As long as there is
/// a place for every such host, each costs one refused train a minute, and
/// nothing is gained by looking further. But it may hold for every route of
/// this machine, and with more viewers than places their trains would be
/// refused again and again. So when this many hosts in a row have refused
/// one with `EIO` and pushed out another that was still remembered...
const PUSHED_OUT: u32 = 8;
/// ... and that has gone on for this long without one train leaving, nobody
/// gets trains for [`GSO_RETRY_US`]. (Without a time, viewers behind a
/// tunnel who are served one after the other would cost all others theirs:
/// a whole round of them comes before the first train that can leave.) No
/// ICMP message leads to this error.
const WITHOUT_US: u64 = 1_000_000;

pub struct Refusals {
    /// Hosts, and when each entry lapses (0: free). A host is kept in one of
    /// the `WAYS` places its address selects, where the one that lapses
    /// first makes room for a new one. A host that is pushed out is merely
    /// tried again too early.
    places: Box<[(IpAddr, u64)]>,
    /// When the last entry lapses.
    until: u64,
    /// No trains to anybody before this time.
    off_until: u64,
    /// The hosts in a row that refused with `EIO` and found no free place:
    /// how many, since when, and how many trains had left by then.
    without: (u32, u64, u64),
}

impl Refusals {
    pub fn new() -> Self {
        Self {
            places: vec![(Ipv4Addr::UNSPECIFIED.into(), 0); PLACES].into(),
            until: 0,
            off_until: 0,
            without: (0, 0, 0),
        }
    }

    /// Forgets everything: trains to everybody again.
    pub fn clear(&mut self) {
        self.places.fill((Ipv4Addr::UNSPECIFIED.into(), 0));
        self.until = 0;
        self.off_until = 0;
        self.without.0 = 0;
    }

    /// No trains to anybody until `until`.
    #[cfg(target_os = "linux")]
    pub fn switch_off(&mut self, until: u64) {
        self.off_until = until;
    }

    /// Whether nobody gets trains now.
    #[inline]
    pub fn off(&self, now: u64) -> bool {
        now < self.off_until
    }

    /// Whether [`contains`](Self::contains) is true for some host.
    #[inline]
    pub fn any(&self, now: u64) -> bool {
        now < self.until
    }

    /// Whether `host` refused a train within the last [`GSO_RETRY_US`].
    pub fn contains(&self, host: IpAddr, now: u64) -> bool {
        self.places[places_of(host)]
            .iter()
            .any(|&(h, until)| h == host && now < until)
    }

    /// `host` refused a train (`eio`: with that error) and took its
    /// datagrams singly; `trains` have left so far. False if that was known
    /// (its next train had been built already): then only the time starts
    /// again.
    #[cold]
    pub fn insert(&mut self, host: IpAddr, eio: bool, trains: u64, now: u64) -> bool {
        let known = self.contains(host, now);
        let place = self.places[places_of(host)]
            .iter_mut()
            .min_by_key(|(h, until)| (*h != host, *until))
            .expect("a set has places");
        let pushes_out = !known && now < place.1;
        self.until = now.saturating_add(GSO_RETRY_US);
        *place = (host, self.until);
        if eio && pushes_out {
            let (hosts, since, then) = self.without;
            let age = now.saturating_sub(since);
            // (Older than a minute: the same hosts come round again.)
            if hosts == 0 || then != trains || age >= GSO_RETRY_US {
                self.without = (1, now, trains);
            } else if hosts + 1 >= PUSHED_OUT && age >= WITHOUT_US {
                self.without.0 = 0;
                self.off_until = self.until;
            } else {
                self.without.0 = hosts + 1;
            }
        }
        !known
    }
}

/// The places `host` may be kept in.
fn places_of(host: IpAddr) -> std::ops::Range<usize> {
    let bits = match host {
        IpAddr::V4(a) => u64::from(u32::from(a)),
        IpAddr::V6(a) => {
            let a = u128::from(a);
            (a >> 64) as u64 ^ a as u64
        }
    };
    // Fibonacci hashing: neighbouring addresses land far apart.
    let hash = bits.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let set = (hash >> (u64::BITS - SETS.trailing_zeros())) as usize;
    set * WAYS..(set + 1) * WAYS
}

const _: () = assert!(SETS.is_power_of_two() && SETS > 1);

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(n: u32) -> IpAddr {
        IpAddr::V4((0x0a00_0000 + n).into())
    }

    #[test]
    fn a_host_is_remembered_for_a_minute() {
        let t0 = 5_000_000;
        let mut r = Refusals::new();
        assert!(!r.any(t0));
        let six: IpAddr = "2001:db8::1".parse().unwrap();
        for (k, host) in (0..).zip([v4(1), six]) {
            assert!(!r.contains(host, t0));
            assert!(r.insert(host, false, 0, t0 + k));
            assert!(r.contains(host, t0 + k + GSO_RETRY_US - 1));
        }
        assert!(!r.contains(v4(1), t0 + GSO_RETRY_US));
        assert!(r.contains(six, t0 + GSO_RETRY_US), "a little younger");
        assert!(r.any(t0 + GSO_RETRY_US));
        assert!(!r.any(t0 + GSO_RETRY_US + 1));
        // Again while it is known: longer, in its place, nothing new.
        assert!(!r.insert(six, false, 0, t0 + 10));
        assert!(r.contains(six, t0 + 9 + GSO_RETRY_US));
        assert_eq!(r.places.iter().filter(|p| p.1 != 0).count(), 2);
        // And after it has lapsed.
        assert!(r.insert(six, false, 0, t0 + 10 + GSO_RETRY_US));
        assert_eq!(r.places.iter().filter(|p| p.1 != 0).count(), 2);
        r.clear();
        assert!(!r.any(t0) && !r.contains(six, t0));
    }

    /// 250 hosts have a place each at any addresses, not only neighbouring
    /// ones (in a few of these rounds one or two are unlucky).
    #[test]
    fn hosts_at_scattered_addresses_are_remembered_too() {
        let mut x = 0x1234_5678_9abc_def1u64;
        let mut random = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for round in 0..200 {
            let mut r = Refusals::new();
            let hosts: Vec<IpAddr> = (0..250)
                .map(|_| match round % 2 {
                    0 => IpAddr::V4((random() as u32).into()),
                    _ => IpAddr::V6((u128::from(random()) << 64 | u128::from(random())).into()),
                })
                .collect();
            for &host in &hosts {
                r.insert(host, false, 0, 5);
            }
            let forgotten = hosts.iter().filter(|&&h| !r.contains(h, 6)).count();
            assert!(forgotten <= 2, "round {round}: {forgotten} forgotten");
        }
    }

    /// Hundreds of neighbouring hosts fit. Any number of them changes only
    /// which ones are remembered, never what others get.
    #[test]
    fn any_number_of_hosts_is_those_hosts_affair() {
        let mut r = Refusals::new();
        let kept = |r: &Refusals, hosts: std::ops::Range<u32>, now| {
            hosts.filter(|&n| r.contains(v4(n), now)).count()
        };
        for round in 0..5 {
            (0..100).for_each(|n| _ = r.insert(v4(n), false, 0, round));
        }
        assert_eq!(kept(&r, 0..100, 5), 100);
        const TOTAL: u32 = 100_000;
        for n in 100..TOTAL {
            assert!(r.insert(v4(n), false, 0, n.into()));
            assert!(r.contains(v4(n), n.into()));
        }
        let now = TOTAL.into();
        assert!(!r.off(now));
        assert_eq!(kept(&r, 0..100, now), 0);
        assert_eq!(kept(&r, TOTAL - 100..TOTAL, now), 100);
        assert_eq!(kept(&r, 0..TOTAL, now), PLACES);
        assert_eq!(kept(&r, TOTAL..TOTAL + 1_000, now), 0);
    }

    /// Viewers behind a tunnel cost nobody else his trains while there is a
    /// place for each, also when they come one by one and nobody else is
    /// there: the next to come may well be on a path that takes trains.
    #[test]
    fn a_tunnel_alone_does_not_turn_trains_off() {
        for (hosts, apart) in [
            (1, 0),
            (8, 200_000),
            (12, 200_000),
            (300, 1_000),
            (900, 50_000),
        ] {
            let mut r = Refusals::new();
            for n in 0..hosts {
                let now = u64::from(n) * apart;
                assert!(r.insert(v4(n), true, 0, now));
                assert!(!r.off(now), "{hosts} hosts, {apart} us apart: off at {n}");
            }
        }
        // The same ones again, every minute.
        let mut r = Refusals::new();
        for minute in 0..20 {
            for n in 0..300 {
                let now = minute * GSO_RETRY_US + u64::from(n) * 10_000;
                assert!(r.insert(v4(n), true, 0, now));
                assert!(!r.off(now));
            }
        }
    }

    /// Off for all only when nothing but refusals comes back, for a second,
    /// from more hosts than can be remembered.
    #[test]
    fn a_machine_that_cannot_segment_stops_trying() {
        let t0 = 90_000_000;
        const VIEWERS: u32 = 4 * PLACES as u32;
        // Thousands of viewers, all refused, over and over.
        let mut r = Refusals::new();
        let mut now = t0;
        let mut refused = 0;
        while !r.off(now) {
            for n in 0..VIEWERS {
                if !r.off(now) && !r.contains(v4(n), now) {
                    r.insert(v4(n), true, 7, now);
                    refused += 1;
                }
            }
            now += 40_000;
            assert!(now <= t0 + 1_100_000, "still trying");
        }
        assert!(now >= t0 + WITHOUT_US);
        println!("{refused} trains refused until then");
        assert!(r.off(t0 + WITHOUT_US + GSO_RETRY_US - 1));
        assert!(!r.off(now + GSO_RETRY_US));
        // The same with an error that ICMP leads to: never.
        let mut r = Refusals::new();
        for round in 0..100 {
            (0..VIEWERS).for_each(|n| _ = r.insert(v4(n), false, 7, t0 + round * 40_000));
            assert!(!r.off(t0 + round * 40_000));
        }
    }

    /// More viewers behind a tunnel than there are places, and others,
    /// served in rounds, the tunnel's first: from the first frame on the
    /// others keep their trains.
    #[test]
    fn a_tunnel_does_not_cost_others_their_trains() {
        let mut r = Refusals::new();
        let mut trains = 0;
        for frame in 0..200 {
            let now = frame * 40_000;
            for n in 0..4 * PLACES as u32 {
                if !r.contains(v4(n), now) {
                    r.insert(v4(n), true, trains, now);
                }
                assert!(!r.off(now), "frame {frame}, viewer {n}");
            }
            trains += 50;
        }
    }
}
