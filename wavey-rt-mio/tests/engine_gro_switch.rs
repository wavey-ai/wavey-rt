//! `UdpGro::Auto` turns `UDP_GRO` on while media flows. The first socket of
//! a host to do so holds its caller for a fraction of a millisecond in the
//! kernel, so the call is made by another thread. Alone in its process,
//! because it looks at the process's threads.
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::os::thread::CpuSet;
use wavey_rt_mio::{Engine, EngineConfig, Events, IoBackend, Poll, ShardGroup, Token, Waker};

/// From here on `setsockopt(.., SOL_UDP, UDP_GRO, ..)` fails with `EPERM`
/// on the calling thread, and on no other that exists already. (On 32-bit
/// x86 and s390x every `setsockopt` that glibc makes: there it goes through
/// `socketcall`, whose arguments are in memory, where a filter does not see
/// them.)
fn forbid_udp_gro_on_this_thread() -> bool {
    let low = if cfg!(target_endian = "little") { 0 } else { 4 };
    let load = |offset| libc::sock_filter { code: 0x20, jt: 0, jf: 0, k: offset };
    let unless = |value, jf| libc::sock_filter { code: 0x15, jt: 0, jf, k: value };
    let answer = |value| libc::sock_filter { code: 0x06, jt: 0, jf: 0, k: value };
    // `struct seccomp_data`: the call's number, then its arguments from 16.
    let mut program = Vec::new();
    if cfg!(any(target_arch = "x86", target_arch = "s390x")) {
        let (socketcall, its_setsockopt) = (102, 14);
        program.extend([
            load(0),
            unless(socketcall, 3),
            load(16 + low),
            unless(its_setsockopt, 1),
            answer(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
        ]);
    }
    program.extend([
        load(0),
        unless(libc::SYS_setsockopt as u32, 5),
        load(16 + 8 + low),
        unless(libc::SOL_UDP as u32, 3),
        load(16 + 16 + low),
        unless(104, 1),
        answer(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
        answer(libc::SECCOMP_RET_ALLOW),
    ]);
    let program = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: a valid program that lives through the call; both settings
    // are the calling thread's alone.
    unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const program,
            ) == 0
    }
}

fn setsockopt(s: &impl AsRawFd, name: libc::c_int, value: libc::c_int) -> std::io::Result<()> {
    // SAFETY: plain setsockopt with a live int.
    let rc = unsafe {
        libc::setsockopt(s.as_raw_fd(), libc::SOL_UDP, name, (&raw const value).cast(), 4)
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// How many descriptors this process may have; those it has stay. Returns the
/// limit before.
fn limit_descriptors(to: libc::rlim_t) -> libc::rlim_t {
    // SAFETY: plain data, for which zeros are valid, live for both calls.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit), 0);
        let before = std::mem::replace(&mut limit.rlim_cur, to);
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit), 0);
        before
    }
}

/// The thread that turns the option on, by its name.
fn helper() -> Option<i32> {
    std::fs::read_dir("/proc/self/task").unwrap().find_map(|t| {
        let t = t.unwrap();
        let name = std::fs::read_to_string(t.path().join("comm")).unwrap_or_default();
        (name.trim() == "udp-gro-0").then(|| t.file_name().to_str().unwrap().parse().unwrap())
    })
}

fn cpus(thread: i32) -> Vec<usize> {
    CpuSet::of(thread).unwrap().iter().collect()
}

/// Sends trains for `connection` until `engine` receives them whole.
fn until_trains(src: &UdpSocket, engine: &mut Engine, to: SocketAddr, connection: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut bytes = [0x55; 4_000];
    for d in bytes.chunks_mut(100) {
        d[4..8].copy_from_slice(&connection.to_be_bytes());
    }
    while engine.io_stats().gro_trains == 0 {
        let want = engine.io_stats().recv_packets + 40;
        src.send_to(&bytes, to).unwrap();
        while engine.io_stats().recv_packets < want {
            assert!(Instant::now() < deadline, "{:?}", engine.io_stats());
            engine.service(Instant::now()).unwrap();
        }
    }
    assert!(engine.io_stats().gro_active);
}

#[test]
fn another_thread_turns_gro_on() {
    // An I/O thread with a core of its own.
    let all = cpus(std::process::id() as i32);
    CpuSet::one(all[0]).unwrap().apply().unwrap();
    assert_eq!(helper(), None);
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut cfg = EngineConfig::default();
    // A ring-backed engine receives without trains.
    cfg.io = IoBackend::Epoll;
    let (p1, p2, mut p3) = (Poll::new().unwrap(), Poll::new().unwrap(), Poll::new().unwrap());
    let mut e = Engine::bind_with(p1.registry(), Token(0), any, &cfg).unwrap();
    // The shards of a group follow the first of them that wants trains.
    let group = ShardGroup::bind(any, 2, &cfg).unwrap();
    let shard = |i, p: &Poll| {
        let waker = Arc::new(Waker::new(p.registry(), Token(1)).unwrap());
        group.engine(i, p.registry(), Token(0), waker).unwrap()
    };
    let (mut s0, mut s1) = (shard(0, &p2), shard(1, &p3));
    // One for all, and it does not sit on the I/O thread's core.
    let deadline = Instant::now() + Duration::from_secs(10);
    let thread = loop {
        if let Some(thread) = helper() {
            break thread;
        }
        assert!(Instant::now() < deadline, "no thread that turns GRO on");
        std::thread::sleep(Duration::from_millis(1));
    };
    while cpus(thread) != all {
        assert!(Instant::now() < deadline, "{:?} of {all:?}", cpus(thread));
        std::thread::sleep(Duration::from_millis(1));
    }

    let src = UdpSocket::bind("127.0.0.1:0").unwrap();
    setsockopt(&src, libc::UDP_SEGMENT, 100).unwrap();
    if !forbid_udp_gro_on_this_thread() {
        println!("skipped: no seccomp filters here");
        return;
    }
    let refused = setsockopt(&src, 104, 0).unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::EPERM));
    // Nor does an I/O thread make a descriptor for it: the kernel may have to
    // enlarge the process's table first, and that takes milliseconds. (All
    // below the lowest free one are taken. Not 0: `poll` refuses a list that
    // is longer than the limit.)
    let free = src.try_clone().unwrap().as_raw_fd();
    let limit = limit_descriptors(free as libc::rlim_t);
    assert!(src.try_clone().is_err());
    let to = e.local_addr();
    until_trains(&src, &mut e, to, 7);
    until_trains(&src, &mut s0, group.local_addr(), 2);
    // This one hears of it without a datagram: woken by the other shard,
    // and by the thread when its memory is there.
    let mut events = Events::with_capacity(4);
    s1.set_rx_gating(true);
    while !s1.io_stats().gro_active {
        p3.poll(&mut events, Some(Duration::from_secs(5))).unwrap();
        assert!(!events.is_empty(), "never woken");
        s1.service(Instant::now()).unwrap();
    }
    assert_eq!(s1.io_stats().recv_packets, 0);
    s1.set_rx_gating(false);
    until_trains(&src, &mut s1, group.local_addr(), 3);
    limit_descriptors(limit);
    // The thread goes with the last engine.
    drop((e, s0));
    assert_eq!(helper(), Some(thread));
    drop(s1);
    while helper().is_some() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
}
