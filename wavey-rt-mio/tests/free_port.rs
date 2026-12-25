//! Port 0 asks for a free port. A socket that carries `SO_REUSEPORT` while
//! it is bound may be given one that another `SO_REUSEPORT` socket of the
//! same user holds, and the two then share its datagrams.
#![cfg(unix)]

use std::collections::HashSet;
use std::net::{SocketAddr, UdpSocket};
use wavey_rt_mio::os::udp;
use wavey_rt_mio::{Engine, EngineConfig, Poll, ShardGroup, Token};

fn any() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

/// For the end of a test that has closed thousands of sockets. A Mac cleans
/// up after them for some seconds, and loses datagrams on loopback meanwhile:
/// every one for 0.3 s, also those of other programs, when others send much.
/// The test program that runs next would fail.
fn let_the_system_clean_up() {
    if cfg!(target_vendor = "apple") {
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
}

/// Strangers' sockets on ports of their own, open to sharing.
fn strangers(n: usize) -> (Vec<UdpSocket>, HashSet<u16>) {
    let mut sockets = Vec::new();
    let mut ports = HashSet::new();
    while sockets.len() < n {
        let s = UdpSocket::bind(any()).unwrap();
        udp::share_port(&s).unwrap();
        assert!(ports.insert(s.local_addr().unwrap().port()));
        sockets.push(s);
    }
    (sockets, ports)
}

/// With 150 of about 28,000 ports held, 2,500 binds that may share meet a
/// held port 13 times on average.
const HELD: usize = 150;
const BINDS: usize = 2_500;

#[test]
fn a_shard_group_on_port_0_gets_a_port_of_its_own() {
    let (_held, ports) = strangers(HELD);
    let mut shared = 0;
    for i in 0..BINDS {
        let count = 1 + i % 3;
        let group = ShardGroup::bind(any(), count, &EngineConfig::default()).unwrap();
        assert_eq!(group.count(), count);
        shared += usize::from(ports.contains(&group.local_addr().port()));
    }
    assert_eq!(shared, 0, "of {BINDS} groups shared a stranger's port");
    let_the_system_clean_up();
}

#[test]
fn an_engine_that_allows_sharing_gets_a_port_of_its_own_on_port_0() {
    let (_held, ports) = strangers(HELD);
    let mut shared = 0;
    for _ in 0..BINDS {
        let poll = Poll::new().unwrap();
        let engine = Engine::bind(poll.registry(), Token(0), any(), true).unwrap();
        let addr = engine.local_addr();
        shared += usize::from(ports.contains(&addr.port()));
        // The option is on afterwards: a second engine may join by number.
        let second = Engine::bind(poll.registry(), Token(1), addr, true).unwrap();
        assert_eq!(second.local_addr(), addr);
    }
    assert_eq!(shared, 0, "of {BINDS} engines shared a stranger's port");
    let_the_system_clean_up();
}

/// The kernel steers, or trivially cannot missteer, whatever the count:
/// the first socket joins the port's group only after it is bound.
#[cfg(target_os = "linux")]
#[test]
fn a_shard_group_on_port_0_is_still_steered_by_the_kernel() {
    for count in 1..=4 {
        let by_kernel = ShardGroup::bind(any(), count, &EngineConfig::default()).unwrap();
        let addr = by_kernel.local_addr();
        assert!(by_kernel.kernel_steering(), "port 0, {count} shards");
        drop(by_kernel);
        let named = ShardGroup::bind(addr, count, &EngineConfig::default()).unwrap();
        assert!(named.kernel_steering(), "port by number, {count} shards");
        let mut off = EngineConfig::default();
        off.shard_kernel_steering = false;
        let forwarded = ShardGroup::bind(any(), count, &off).unwrap();
        assert!(!forwarded.kernel_steering());
    }
}
