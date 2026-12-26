//! What the path to some viewers does to the others, on both I/O backends:
//! nothing. Anybody who watches can send ICMP about his own flow, so what
//! that brings about must stay his own affair.
//!
//! Each test runs in a network namespace of its own. That needs Linux and
//! root; without root these tests print `SKIP` and pass.
#![cfg(target_os = "linux")]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::FromRawFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, SessionConfig};
use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::os::udp;
use wavey_rt_mio::{Engine, EngineConfig, EngineStats, IoBackend};

/// Runs `test` once per I/O backend that works here, each time on a thread
/// in a new network namespace where loopback is up with an MTU of 1500 and
/// `fd00:77::/64` belongs to it.
fn in_own_network(test: fn(IoBackend)) {
    let mut backends = vec![IoBackend::Epoll];
    match wavey_rt_mio::uring::probe() {
        Ok(_) => backends.push(IoBackend::Uring),
        Err(e) => eprintln!("SKIP io_uring: {e}"),
    }
    for io in backends {
        let run = move || {
            // SAFETY: moves only this thread, which ends with the test.
            if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
                eprintln!("SKIP: {}", std::io::Error::last_os_error());
                return;
            }
            let ready = ip("link set lo up mtu 1500")
                && ip("-6 route add local fd00:77::/64 dev lo mtu 1500");
            if ready {
                test(io);
            } else {
                eprintln!("SKIP: no iproute2");
            }
        };
        std::thread::spawn(run).join().expect("the test above");
    }
}

/// Runs `ip` in the calling thread's namespace (`-` is an empty argument).
fn ip(args: &str) -> bool {
    Command::new("ip")
        .args(
            args.split_whitespace()
                .map(|a| if a == "-" { "" } else { a }),
        )
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Datagrams a frame of [`FRAME`] bytes makes.
const DATAGRAMS: u64 = 6;
const FRAME: usize = DATAGRAMS as usize * 1316;

struct Viewer {
    /// None: nobody looks at what arrives.
    sink: Option<UdpSocket>,
    addr: SocketAddr,
    id: u32,
}

/// An engine that serves viewers which are plain sockets, one to a host.
struct Fanout {
    eng: Engine,
    frame: u32,
}

impl Fanout {
    fn new(io: IoBackend, bind: IpAddr) -> Self {
        let mut cfg = EngineConfig::default();
        cfg.io = io;
        let eng = Engine::open(SocketAddr::new(bind, 0), &cfg).unwrap();
        assert_eq!(eng.io_backend(), io);
        assert!(eng.io_stats().gso_active, "this kernel sends no trains");
        Self { eng, frame: 0 }
    }

    fn viewer(&mut self, host: IpAddr) -> Viewer {
        let any: IpAddr = match host {
            IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        let sink = UdpSocket::bind((any, 0)).unwrap();
        sink.set_nonblocking(true).unwrap();
        let port = sink.local_addr().unwrap().port();
        let mut viewer = self.unwatched(SocketAddr::new(host, port));
        viewer.sink = Some(sink);
        viewer
    }

    /// A viewer at `addr`, where nobody looks at what arrives.
    fn unwatched(&mut self, addr: SocketAddr) -> Viewer {
        let cfg = SessionConfig {
            peer_conn_id: 0x4000_0001,
            latency_us: 1_000_000,
            max_bw_bps: 0,
            fec_mode: FecMode::Off,
            delivery_mode: DeliveryMode::Immediate,
            ..SessionConfig::default()
        };
        let id = self.eng.add_session(addr, cfg, None);
        Viewer {
            sink: None,
            addr,
            id,
        }
    }

    /// One frame to each of `viewers`, in one turn, checked at both ends:
    /// no error, nothing dropped, every datagram there. Returns the
    /// engine's counters, how many of this frame's datagrams left in trains
    /// and how many hosts refused one.
    fn frame_to(&mut self, viewers: &[&Viewer], what: &str) -> (EngineStats, u64, u64) {
        let before = self.eng.io_stats();
        let now = Instant::now();
        for v in viewers {
            self.eng
                .send_frame(now, v.id, self.frame, Priority::Ref, &[7; FRAME])
                .expect("frame queued");
        }
        self.frame += 1;
        let turn = self.eng.turn(now, Some(now));
        assert!(turn.is_ok(), "{what}: {turn:?}");
        let mut buf = [0; 2048];
        for (k, v) in viewers.iter().enumerate() {
            assert_eq!(self.eng.stats(v.id).unwrap().wire_dropped, 0, "{what}");
            let Some(sink) = &v.sink else { continue };
            let limit = Instant::now() + Duration::from_secs(2);
            let mut got = 0;
            while got < DATAGRAMS && Instant::now() < limit {
                match sink.recv(&mut buf) {
                    Ok(_) => got += 1,
                    Err(_) => std::thread::sleep(Duration::from_micros(100)),
                }
            }
            assert_eq!(got, DATAGRAMS, "{what}: viewer {k}");
        }
        let after = self.eng.io_stats();
        let in_trains = after.gso_segments - before.gso_segments;
        (after, in_trains, after.gso_rejects - before.gso_rejects)
    }

    /// What a router on the way to `viewer` tells the engine's host about
    /// its datagrams; returns once the host has taken it in.
    fn icmp(&self, viewer: &Viewer, kind: u8, code: u8, mtu: u32) {
        let (from, to) = (self.eng.local_addr(), viewer.addr);
        let mut udp = Vec::new();
        udp.extend(from.port().to_be_bytes());
        udp.extend(to.port().to_be_bytes());
        udp.extend([4, 0, 0, 0]);
        let mut p = vec![kind, code, 0, 0];
        p.extend(mtu.to_be_bytes());
        let (domain, protocol) = match (from.ip(), to.ip()) {
            (IpAddr::V4(from), IpAddr::V4(to)) => {
                p.extend([0x45, 0, 4, 0, 0, 1, 0x40, 0, 64, 17, 0, 0]);
                p.extend(from.octets());
                p.extend(to.octets());
                p.extend(udp);
                let words = p.chunks(2).map(|w| u32::from(w[0]) << 8 | u32::from(w[1]));
                let sum = words.sum::<u32>();
                let sum = !((sum & 0xffff) + (sum >> 16)) as u16;
                p[2..4].copy_from_slice(&sum.to_be_bytes());
                (libc::AF_INET, libc::IPPROTO_ICMP)
            }
            (IpAddr::V6(from), IpAddr::V6(to)) => {
                p.extend([0x60, 0, 0, 0, 4, 0, 17, 64]);
                p.extend(from.octets());
                p.extend(to.octets());
                p.extend(udp);
                // (The kernel adds the checksum.)
                (libc::AF_INET6, libc::IPPROTO_ICMPV6)
            }
            _ => panic!("{from} and {to}"),
        };
        let (counter, seen) = match from {
            SocketAddr::V4(_) => ("Icmp: InMsgs", icmp_in("Icmp:")),
            SocketAddr::V6(_) => ("Icmp6InMsgs", icmp_in("Icmp6InMsgs")),
        };
        // SAFETY: the call makes a descriptor, which nothing else owns.
        // (`std`'s UDP socket sends on any socket with such addresses.)
        let raw = unsafe {
            let fd = libc::socket(domain, libc::SOCK_RAW | libc::SOCK_CLOEXEC, protocol);
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            UdpSocket::from_raw_fd(fd)
        };
        raw.send_to(&p, SocketAddr::new(from.ip(), 0)).unwrap();
        let limit = Instant::now() + Duration::from_secs(5);
        while icmp_in(counter.split(' ').next().unwrap()) == seen {
            assert!(Instant::now() < limit, "the ICMP message got lost");
            std::thread::yield_now();
        }
    }
}

/// ICMP messages this thread's namespace has received, by the line of the
/// kernel's statistics that says so.
fn icmp_in(line: &str) -> u64 {
    let v6 = line.ends_with("InMsgs");
    let file = if v6 { "snmp6" } else { "snmp" };
    let text = std::fs::read_to_string(format!("/proc/thread-self/net/{file}")).unwrap();
    // The IPv4 file has a line of names, then one of numbers.
    let row = text.lines().rfind(|l| l.starts_with(line)).unwrap();
    row.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// The path MTU this host has learned for `to`.
fn path_mtu(to: SocketAddr) -> libc::c_int {
    let s = UdpSocket::bind(match to {
        SocketAddr::V4(_) => "127.0.0.1:0",
        SocketAddr::V6(_) => "[::1]:0",
    })
    .unwrap();
    s.connect(to).unwrap();
    let (level, name) = match to {
        SocketAddr::V4(_) => (libc::IPPROTO_IP, libc::IP_MTU),
        SocketAddr::V6(_) => (libc::IPPROTO_IPV6, libc::IPV6_MTU),
    };
    udp::option(&s, level, name).unwrap()
}

fn v4(net: u8, host: u8) -> IpAddr {
    Ipv4Addr::new(127, 0, net, host).into()
}

fn v6(net: u16, host: u16) -> IpAddr {
    Ipv6Addr::new(0xfd00, 0x77, 0, 0, net, 0, 0, host).into()
}

/// "Fragmentation needed" about a hundred viewers. The kernel then refuses
/// trains to those, so their datagrams go one by one; everybody else's still
/// leave in trains.
fn small_paths(io: IoBackend, me: IpAddr, host: impl Fn(bool, u8) -> IpAddr, mtu: u32) {
    const SMALL: usize = 100;
    const HEALTHY: u64 = 20;
    let mut f = Fanout::new(io, me);
    let small: Vec<_> = (1..=SMALL as u8).map(|k| f.viewer(host(true, k))).collect();
    let healthy: Vec<_> = (1..=HEALTHY as u8)
        .map(|k| f.viewer(host(false, k)))
        .collect();
    let healthy: Vec<_> = healthy.iter().collect();
    let everybody: Vec<_> = small.iter().chain(healthy.iter().copied()).collect();
    let (_, in_trains, refused) = f.frame_to(&everybody, "before");
    let all = everybody.len() as u64 * DATAGRAMS;
    assert_eq!((in_trains, refused), (all, 0), "{io:?}, before");
    for (told, v) in (1..).zip(&small) {
        match v.addr {
            SocketAddr::V4(_) => f.icmp(v, 3, 4, mtu),
            SocketAddr::V6(_) => f.icmp(v, 2, 0, mtu),
        }
        // (A busy kernel takes the message in a little later.)
        let sent = Instant::now();
        while path_mtu(v.addr) != mtu as i32 && sent.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(path_mtu(v.addr), mtu as i32);
        if [1, 8, 9, 10, 50, SMALL].contains(&told) {
            let what = format!("{io:?}, {told} small paths");
            f.frame_to(&everybody, &what);
            let (st, in_trains, _) = f.frame_to(&healthy, &what);
            println!(
                "{what}: {in_trains} of {} datagrams to healthy viewers in trains, gso_active {}",
                HEALTHY * DATAGRAMS,
                st.gso_active
            );
            assert_eq!(in_trains, HEALTHY * DATAGRAMS, "{what}: {st:?}");
            assert!(st.gso_active, "{what}");
            assert_eq!(st.gso_rejects, told as u64, "{what}: {st:?}");
        }
    }
    // Known by now: nobody's train is refused again.
    let (st, in_trains, refused) = f.frame_to(&everybody, "known");
    assert_eq!(
        (in_trains, refused),
        (HEALTHY * DATAGRAMS, 0),
        "{io:?}: {st:?}"
    );
}

#[test]
fn viewers_with_a_small_path_mtu_do_not_cost_others_their_trains() {
    in_own_network(|io| small_paths(io, v4(0, 1), |small, k| v4(1 + u8::from(small), k), 600));
}

#[test]
fn viewers_with_a_small_path_mtu_do_not_cost_others_their_trains_on_ipv6() {
    in_own_network(|io| {
        let host = |small, k: u8| v6(1 + u16::from(small), k.into());
        small_paths(io, Ipv6Addr::LOCALHOST.into(), host, 1280);
    });
}

/// Puts 127.3.0.0/16 behind an IPsec tunnel, a route that takes no trains
/// (`EIO`). There is nothing at the tunnel's other end. False where the
/// kernel has no IPsec.
fn tunnel() -> bool {
    std::fs::write("/proc/sys/net/ipv4/conf/lo/disable_xfrm", "0").unwrap();
    let up = ip(
        "xfrm state add src 127.0.0.1 dst 127.0.0.2 proto esp spi 16 \
                 mode tunnel enc ecb(cipher_null) - auth digest_null -",
    ) && ip("xfrm policy add src 127.0.0.1/32 dst 127.3.0.0/16 dir out \
               tmpl src 127.0.0.1 dst 127.0.0.2 proto esp mode tunnel");
    if !up {
        eprintln!("SKIP: no IPsec here");
    }
    up
}

/// Number `k` of the hosts behind the [`tunnel`].
fn behind(k: u16) -> SocketAddr {
    let [high, low] = k.to_be_bytes();
    SocketAddr::from(([127, 3, high, low], 9))
}

/// Viewers behind a tunnel do not cost others their trains either, although
/// they are served first.
#[test]
fn viewers_behind_a_tunnel_do_not_cost_others_their_trains() {
    in_own_network(|io| {
        if !tunnel() {
            return;
        }
        for far in [1, 8, 12, 40] {
            let mut f = Fanout::new(io, v4(0, 1));
            let mut viewers: Vec<_> = (1..=far).map(|k| f.unwatched(behind(k))).collect();
            viewers.extend((1..=20).map(|k| f.viewer(v4(1, k))));
            let everybody: Vec<_> = viewers.iter().collect();
            for frame in 0..3 {
                let what = format!("{io:?}, {far} behind a tunnel, frame {frame}");
                let (st, in_trains, refused) = f.frame_to(&everybody, &what);
                println!(
                    "{what}: {in_trains} of {} datagrams to others in trains",
                    20 * DATAGRAMS
                );
                assert_eq!(in_trains, 20 * DATAGRAMS, "{what}: {st:?}");
                assert_eq!(refused, if frame == 0 { far.into() } else { 0 }, "{what}");
                assert!(st.gso_active, "{what}");
            }
        }
    });
}

/// Nor do they when they come one by one, over more than a second, while
/// nobody else is there: whoever comes next gets trains.
#[test]
fn viewers_behind_a_tunnel_who_come_first_cost_the_next_one_nothing() {
    in_own_network(|io| {
        if !tunnel() {
            return;
        }
        let mut f = Fanout::new(io, v4(0, 1));
        let mut far = Vec::new();
        for k in 1..=12 {
            far.push(f.unwatched(behind(k)));
            let all: Vec<_> = far.iter().collect();
            let what = format!("{io:?}, {k} behind a tunnel");
            let (st, in_trains, refused) = f.frame_to(&all, &what);
            assert_eq!((in_trains, refused), (0, 1), "{what}: {st:?}");
            std::thread::sleep(Duration::from_millis(150));
        }
        let next = f.viewer(v4(1, 1));
        let (st, in_trains, _) = f.frame_to(&[&next], "the next one");
        assert_eq!(in_trains, DATAGRAMS, "{io:?}: {st:?}");
        assert!(st.gso_active, "{io:?}");
    });
}

/// Nor do more of them than the engine can remember, whose trains are
/// refused again in every frame: the others' trains, which leave in between,
/// show that this machine can segment.
#[test]
fn more_viewers_behind_a_tunnel_than_are_remembered_cost_others_no_trains() {
    in_own_network(|io| {
        if !tunnel() {
            return;
        }
        let mut f = Fanout::new(io, v4(0, 1));
        let mut viewers: Vec<_> = (1..=1_500).map(|k| f.unwatched(behind(k))).collect();
        viewers.extend((1..=5).map(|k| f.viewer(v4(1, k))));
        let everybody: Vec<_> = viewers.iter().collect();
        let t0 = Instant::now();
        // (A second of nothing but refusals is what turns trains off.)
        let mut frames = 0;
        while frames < 4 || t0.elapsed() < Duration::from_millis(1_500) {
            let what = format!("{io:?}, frame {frames}, {:?}", t0.elapsed());
            let (st, in_trains, refused) = f.frame_to(&everybody, &what);
            assert_eq!(in_trains, 5 * DATAGRAMS, "{what}: {st:?}");
            assert!(st.gso_active, "{what}");
            assert!(
                refused >= 100,
                "{what}: only {refused} refused, all remembered?"
            );
            frames += 1;
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}

/// Whatever ICMP says about one viewer, nobody's datagrams are dropped for
/// it and no turn fails. (The kernel would report such an error to the next
/// send, whoever that is for, on a connected socket or one with
/// `IP_RECVERR`. The engine's is neither.)
#[test]
fn icmp_errors_about_one_viewer_are_charged_to_nobody() {
    in_own_network(|io| {
        for (me, a, b) in [
            (v4(0, 1), v4(2, 1), v4(1, 1)),
            (Ipv6Addr::LOCALHOST.into(), v6(2, 1), v6(1, 1)),
        ] {
            let mut f = Fanout::new(io, me);
            let (a, b) = (f.viewer(a), f.viewer(b));
            f.frame_to(&[&a, &b], "before");
            // Unreachable for every reason there is, time exceeded,
            // parameter problem.
            let told: Vec<(u8, u8)> = match me {
                IpAddr::V4(_) => (0..=15)
                    .map(|c| (3, c))
                    .chain([(11, 0), (11, 1), (12, 0)])
                    .collect(),
                IpAddr::V6(_) => (0..=8)
                    .map(|c| (1, c))
                    .chain([(3, 0), (3, 1), (4, 0), (4, 1), (4, 2)])
                    .collect(),
            };
            for (kind, code) in told {
                let what = format!("{io:?}, {me}: ICMP type {kind} code {code}");
                f.icmp(&a, kind, code, 1500);
                let (_, in_trains, refused) = f.frame_to(&[&b, &a], &what);
                assert_eq!((in_trains, refused), (2 * DATAGRAMS, 0), "{what}");
            }
        }
    });
}
