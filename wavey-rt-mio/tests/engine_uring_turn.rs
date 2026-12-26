//! `Engine::open` + `Engine::turn`: the loop of an engine that waits by
//! itself, on both I/O backends. Every test runs once per backend that
//! works here: the poller always, io_uring where `uring::probe` passes
//! (Linux, not under Docker's default seccomp profile; a run that skipped
//! it prints `SKIP`).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, SessionConfig};
use wavey_rt_mio::{Engine, EngineConfig, HandshakeWorker, IoBackend, ShardGroup, Turn};

const ANY: &str = "127.0.0.1:0";

fn any() -> SocketAddr {
    ANY.parse().unwrap()
}

fn session_cfg() -> SessionConfig {
    SessionConfig {
        latency_us: 20_000,
        fec_mode: FecMode::Off,
        ring_slots: 256,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    }
}

/// For tests that count every datagram: a budget no pause of a busy machine
/// uses up. (Without FEC a fragment that waits longer than the budget is
/// given up, by design; delivery is immediate, so nothing gets slower.)
fn patient_cfg() -> SessionConfig {
    SessionConfig {
        latency_us: 5_000_000,
        ..session_cfg()
    }
}

/// The backends to run a test on.
fn backends() -> Vec<IoBackend> {
    #[cfg(target_os = "linux")]
    match wavey_rt_mio::uring::probe() {
        Ok(_) => return vec![IoBackend::Epoll, IoBackend::Uring],
        Err(e) => eprintln!("SKIP io_uring: {e}"),
    }
    vec![IoBackend::Epoll]
}

fn config(io: IoBackend) -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.io = io;
    cfg
}

fn open(io: IoBackend) -> Engine {
    let eng = Engine::open(any(), &config(io)).unwrap();
    assert_eq!(eng.io_backend(), io);
    eng
}

/// System calls the engine made for I/O and waiting.
fn syscalls(eng: &Engine) -> u64 {
    let st = eng.io_stats();
    st.uring_enters + st.recv_syscalls + st.send_syscalls + st.wait_syscalls
}

/// Turns `eng` until `done` says so (at most 5 s).
fn turn_until(eng: &mut Engine, what: &str, mut done: impl FnMut(&mut Engine, Turn) -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let now = Instant::now();
        assert!(now < end, "{what}: timed out");
        let turn = eng
            .turn(now, Some(now + Duration::from_millis(2)))
            .unwrap();
        if done(eng, turn) {
            return;
        }
    }
}

/// A caller and a listener, each with its own wait, joined by the real
/// handshake on one thread (each turn is bounded by its deadline).
fn pair(io: IoBackend) -> (Engine, u32, Engine, u32) {
    pair_with(io, &session_cfg())
}

fn pair_with(io: IoBackend, cfg: &SessionConfig) -> (Engine, u32, Engine, u32) {
    let mut rx = open(io);
    rx.set_listen_config(cfg.clone());
    let mut tx = open(io);
    // The first hello leaves inside connect(), before any turn.
    let tx_id = tx.connect(Instant::now(), rx.local_addr(), cfg.clone());
    let mut rx_id = None;
    let end = Instant::now() + Duration::from_secs(5);
    while !(tx.is_connected(tx_id) && rx_id.is_some()) {
        let now = Instant::now();
        assert!(now < end, "handshake timed out");
        let limit = Some(now + Duration::from_micros(500));
        rx.turn(now, limit).unwrap();
        rx_id = rx_id.or_else(|| rx.pop_accepted());
        tx.turn(Instant::now(), limit).unwrap();
    }
    (tx, tx_id, rx, rx_id.unwrap())
}

#[test]
fn turn_needs_an_engine_that_waits_by_itself() {
    let poll = wavey_rt_mio::Poll::new().unwrap();
    let mut bound = Engine::bind(poll.registry(), wavey_rt_mio::Token(0), any(), false).unwrap();
    let err = bound.turn(Instant::now(), None).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    assert!(bound.waker().is_none(), "its wait belongs to the caller's poll");
    // It still works the old way.
    bound.service(Instant::now()).unwrap();
}

#[cfg(not(target_os = "linux"))]
#[test]
fn io_uring_is_refused_where_it_does_not_exist() {
    let kind = |built: std::io::Result<Engine>| built.err().map(|e| e.kind());
    let unsupported = Some(std::io::ErrorKind::Unsupported);
    assert_eq!(kind(Engine::open(any(), &config(IoBackend::Uring))), unsupported);
    let poll = wavey_rt_mio::Poll::new().unwrap();
    let cfg = config(IoBackend::Uring);
    assert_eq!(
        kind(Engine::bind_with(poll.registry(), wavey_rt_mio::Token(0), any(), &cfg)),
        unsupported
    );
}

/// `Auto` is the poller, for engines that wait by themselves too.
#[test]
fn auto_is_the_poller() {
    if std::env::var_os("WAVEY_RT_ENGINE_IO").is_some() {
        eprintln!("SKIP: WAVEY_RT_ENGINE_IO replaces Auto in this run");
        return;
    }
    let poll = wavey_rt_mio::Poll::new().unwrap();
    let bound = Engine::bind(poll.registry(), wavey_rt_mio::Token(0), any(), false).unwrap();
    assert_eq!(bound.io_backend(), IoBackend::Epoll);
    let own = Engine::open(any(), &EngineConfig::default()).unwrap();
    assert_eq!(own.io_backend(), IoBackend::Epoll);
    assert!(own.waker().is_some());
}

#[test]
fn frames_cross_a_pair_of_turn_loops() {
    for io in backends() {
        let (mut tx, tx_id, mut rx, rx_id) = pair_with(io, &patient_cfg());
        let payload: Vec<u8> = (0..20_000).map(|i| (i * 31 + 7) as u8).collect();
        // 12 frames of 16 fragments: inside the 256-packet send window.
        let frames = 12u32;
        let mut want = 0usize;
        let (mut got, mut bytes, mut bad) = (0usize, 0usize, 0usize);
        let mut next = 0u32;
        let end = Instant::now() + Duration::from_secs(10);
        while got < want || next < frames {
            let now = Instant::now();
            assert!(now < end, "{io:?}: {got} of {want} fragments");
            if next < frames {
                want += tx
                    .send_frame(now, tx_id, next, Priority::Ref, &payload)
                    .expect("frame queued");
                next += 1;
            }
            // The sender only flushes; the receiver sleeps a little.
            tx.turn(now, Some(now)).unwrap();
            let now = Instant::now();
            let turn = rx.turn(now, Some(now + Duration::from_micros(300))).unwrap();
            if turn.ready {
                let now = Instant::now();
                while rx.drain_ready(now, 64, usize::MAX, |conn, meta, data| {
                    assert_eq!(conn, rx_id);
                    got += 1;
                    bytes += data.len();
                    // Fragments of a frame are 1,316 bytes but the last.
                    let off = meta.frag_idx as usize * 1316;
                    bad += usize::from(payload.get(off..off + data.len()) != Some(data));
                }) != 0
                {}
            }
        }
        assert_eq!((got, bad), (want, 0), "{io:?}");
        assert_eq!(bytes, frames as usize * payload.len(), "{io:?}");
        let (st, sr) = (tx.stats(tx_id).unwrap(), rx.stats(rx_id).unwrap());
        assert_eq!(st.wire_dropped, 0, "{io:?}");
        assert!(sr.pkts_recv as usize >= want, "{io:?}");
        // The ring made no send call of its own.
        let io_st = tx.io_stats();
        if io == IoBackend::Uring {
            assert_eq!(io_st.send_syscalls, 0);
            assert!(io_st.uring_enters > 0 && io_st.gso_trains > 0, "{io_st:?}");
        } else {
            assert_eq!(io_st.uring_enters, 0);
            assert!(io_st.wait_syscalls > 0, "{io_st:?}");
        }
    }
}

/// The budget the ring is there for: a turn is one system call. Sends
/// queued before the turn leave in the enter that then waits, and a burst
/// that arrives is read by the enter that waited for it.
#[test]
fn a_turn_is_one_system_call_on_the_ring() {
    if !backends().contains(&IoBackend::Uring) {
        return;
    }
    let (mut tx, tx_id, mut rx, _) = pair(IoBackend::Uring);
    // Let both sides go quiet (handshake confirmations, first feedback).
    let quiet = Instant::now() + Duration::from_millis(60);
    while Instant::now() < quiet {
        let now = Instant::now();
        let limit = Some(now + Duration::from_millis(1));
        tx.turn(now, limit).unwrap();
        rx.turn(Instant::now(), limit).unwrap();
        while rx.drain_ready(Instant::now(), 64, usize::MAX, |_, _, _| {}) != 0 {}
    }

    // Send turns: a frame of a dozen datagrams, then a turn that sleeps
    // out its deadline. One enter does both.
    let payload = vec![0xA5u8; 15_000];
    let (mut enters, mut sent, mut turns) = (0u64, 0u64, 0u64);
    for fid in 0..20u32 {
        let now = Instant::now();
        let frags = tx
            .send_frame(now, tx_id, fid, Priority::Ref, &payload)
            .unwrap() as u64;
        let before = tx.io_stats();
        let turn = tx.turn(now, Some(now + Duration::from_micros(400))).unwrap();
        let after = tx.io_stats();
        sent += after.send_packets - before.send_packets;
        if turn.datagrams == 0 {
            // (A turn that also received feedback may answer it with a
            // second enter; those are counted by the receive check below.)
            enters += after.uring_enters - before.uring_enters;
            turns += after.turns - before.turns;
            assert!(after.send_packets - before.send_packets >= frags.min(1));
        }
        // Keep the receiver's socket from filling.
        rx.turn(Instant::now(), Some(Instant::now())).unwrap();
        while rx.drain_ready(Instant::now(), 64, usize::MAX, |_, _, _| {}) != 0 {}
    }
    assert!(sent >= 20 * 10, "{sent} datagrams sent");
    assert!(turns >= 10, "too few undisturbed send turns: {turns}");
    assert_eq!(enters, turns, "one enter per turn, sends included");

    // A receive turn: the burst is already queued in the socket, so the
    // enter that would wait reads it at once; a second one follows only to
    // send what the burst called for. (The kernel hands a burst over in
    // portions, at most 32 datagrams before it yields: the rest of one is
    // read straight from the socket, 64 datagrams a call.)
    let now = Instant::now();
    tx.send_frame(now, tx_id, 99, Priority::Ref, &payload).unwrap();
    tx.turn(now, Some(now)).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let before = rx.io_stats();
    let turn = rx.turn(Instant::now(), None).unwrap();
    let after = rx.io_stats();
    assert!(turn.datagrams >= 10 && turn.ready && !turn.timed_out, "{turn:?}");
    let answered = u64::from(after.send_packets != before.send_packets);
    let enters = after.uring_enters - before.uring_enters;
    assert!((1..=1 + answered).contains(&enters), "{enters} enters");
    assert!(after.recv_syscalls - before.recv_syscalls <= 1);
    assert_eq!((after.send_syscalls, after.wait_syscalls), (0, 0));
}

/// A burst longer than the kernel hands over at once is taken whole by
/// one turn, on either backend: the poller reads 64 datagrams a call
/// while batches come back full; the ring's enter brings the first
/// portion (at most 33 datagrams) and the rest is read the same way.
#[test]
fn a_long_burst_is_taken_by_one_turn() {
    for io in backends() {
        let mut eng = open(io);
        eng.turn(Instant::now(), Some(Instant::now())).unwrap();
        let src = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        // Strays (unknown connection): read, looked up, dropped.
        let mut stray = [0u8; 32];
        stray[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
        for burst in [150u64, 128, 10, 64, 1, 150] {
            for _ in 0..burst {
                src.send_to(&stray, eng.local_addr()).unwrap();
            }
            std::thread::sleep(Duration::from_millis(20));
            let before = eng.io_stats();
            let turn = eng.turn(Instant::now(), None).unwrap();
            let after = eng.io_stats();
            assert_eq!(turn.datagrams as u64, burst, "{io:?}");
            assert_eq!(after.recv_packets - before.recv_packets, burst, "{io:?}");
            let reads = after.recv_syscalls - before.recv_syscalls;
            if io == IoBackend::Uring {
                // One enter (nothing had to be answered), then the rest.
                assert_eq!(after.uring_enters - before.uring_enters, 1, "burst {burst}");
                assert!(reads <= burst / 64 + 1, "{reads} reads for {burst}");
                // (Linux 7.3 takes a burst of any length in that enter.)
            } else if cfg!(any(target_os = "linux", target_os = "android")) {
                assert_eq!(reads, burst / 64 + 1, "burst {burst}");
            } else {
                // One datagram a call, and the call that finds none.
                assert_eq!(reads, burst + 1, "burst {burst}");
            }
            assert_eq!(after.send_packets, before.send_packets);
        }
    }
}

/// An engine on a ring inside its caller's poller goes quiet after a burst
/// of any length: the kernel's "I have work" flag outlives a long one on
/// Linux 7.3, and a caller told to come straight back for it would spin.
#[test]
fn a_ring_in_the_callers_poller_goes_quiet_after_a_long_burst() {
    if !backends().contains(&IoBackend::Uring) {
        return;
    }
    let mut poll = wavey_rt_mio::Poll::new().unwrap();
    let mut events = wavey_rt_mio::Events::with_capacity(8);
    let cfg = config(IoBackend::Uring);
    let mut eng = Engine::bind_with(poll.registry(), wavey_rt_mio::Token(0), any(), &cfg).unwrap();
    assert_eq!(eng.io_backend(), IoBackend::Uring);
    eng.service(Instant::now()).unwrap();
    let src = std::net::UdpSocket::bind(ANY).unwrap();
    let mut stray = [0u8; 32];
    stray[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
    for burst in [150u64, 33, 1, 64, 34, 200] {
        for _ in 0..burst {
            src.send_to(&stray, eng.local_addr()).unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
        let before = eng.io_stats();
        // The caller's loop: it sleeps when the engine asks for nothing.
        let mut turns = 0u64;
        let mut quiet = false;
        while !quiet {
            let wait = eng.next_timeout(Instant::now());
            quiet = wait.is_none();
            // (The ring's own work may interrupt the sleep, as a signal does.)
            match poll.poll(&mut events, wait.or(Some(Duration::from_millis(20)))) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    quiet = false;
                    continue;
                }
                polled => polled.unwrap(),
            }
            if !events.is_empty() || wait.is_some() {
                quiet = false;
                eng.service(Instant::now()).unwrap();
                turns += 1;
            }
            assert!(turns < 50, "burst {burst}: the caller spins");
        }
        let after = eng.io_stats();
        assert_eq!(after.recv_packets - before.recv_packets, burst);
        // One portion of up to 33 datagrams per enter at worst.
        let enters = after.uring_enters - before.uring_enters;
        assert!(enters <= burst / 33 + 6, "burst {burst}: {enters} enters");
    }
}

/// The same loop on the poller costs a wait plus a call per direction: the
/// figure the ring's single call is measured against.
#[test]
fn a_turn_on_the_poller_waits_once() {
    let (mut tx, tx_id, mut rx, _) = pair(IoBackend::Epoll);
    let now = Instant::now();
    tx.send_frame(now, tx_id, 1, Priority::Ref, &vec![1u8; 15_000]).unwrap();
    tx.turn(now, Some(now)).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let before = rx.io_stats();
    let turn = rx.turn(Instant::now(), None).unwrap();
    let after = rx.io_stats();
    assert!(turn.datagrams >= 10 && turn.ready, "{turn:?}");
    assert!(after.wait_syscalls - before.wait_syscalls <= 1);
    assert!(after.recv_syscalls > before.recv_syscalls);
    assert_eq!(after.uring_enters, 0);
}

#[test]
fn a_deadline_ends_a_quiet_turn_and_a_waker_ends_any() {
    for io in backends() {
        let mut eng = open(io);
        // (An engine on the poller reads its socket once before it trusts
        // the poller's edges.)
        eng.turn(Instant::now(), Some(Instant::now())).unwrap();
        // Nothing to do: a turn sleeps until its deadline, in one call.
        // (A virtual machine's timer now and then fires a few microseconds
        // early by the clock the engine reads; the turn then sleeps again,
        // hence the allowance of two.)
        let before = syscalls(&eng);
        for _ in 0..5 {
            let t0 = Instant::now();
            let turn = eng.turn(t0, Some(t0 + Duration::from_millis(8))).unwrap();
            let slept = t0.elapsed();
            assert!(turn.timed_out && !turn.woken && turn.datagrams == 0, "{io:?} {turn:?}");
            assert!(slept >= Duration::from_millis(8), "{io:?}: woke after {slept:?}");
        }
        let calls = syscalls(&eng) - before;
        assert!((5..=7).contains(&calls), "{io:?}: {calls} system calls for 5 waits");
        // A deadline that has passed does not sleep at all.
        let t0 = Instant::now();
        let turn = eng.turn(t0, Some(t0)).unwrap();
        assert!(turn.timed_out, "{io:?}");
        assert!(t0.elapsed() < Duration::from_millis(15), "{io:?}");

        // A wake from another thread ends a turn that has no deadline.
        let waker = eng.waker().expect("an engine that waits has a waker");
        let fired = Arc::new(AtomicBool::new(false));
        let thread = {
            let fired = fired.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                fired.store(true, Ordering::SeqCst);
                waker.wake().unwrap();
            })
        };
        let t0 = Instant::now();
        let turn = eng.turn(t0, None).unwrap();
        assert!(fired.load(Ordering::SeqCst), "{io:?}: woke before the wake");
        assert!(turn.woken && !turn.timed_out, "{io:?} {turn:?}");
        assert!(t0.elapsed() < Duration::from_secs(3), "{io:?}");
        thread.join().unwrap();
        // A wake that comes while the engine is not waiting ends the next
        // turn; several of them end one.
        let waker = eng.waker().unwrap();
        for _ in 0..5 {
            waker.clone().wake().unwrap();
        }
        let turn = eng.turn(Instant::now(), None).unwrap();
        assert!(turn.woken, "{io:?} {turn:?}");
        let t0 = Instant::now();
        let turn = eng.turn(t0, Some(t0 + Duration::from_millis(10))).unwrap();
        assert!(turn.timed_out && !turn.woken, "{io:?} {turn:?}");
    }
}

/// A pass that stages more than one batch submits in the middle, and that
/// submit may be the one that brings a wake: the turn must report it and
/// return, not sleep until something else happens.
#[test]
fn a_wake_that_arrives_in_the_middle_of_a_pass_ends_the_turn() {
    for io in backends() {
        let sink = std::net::UdpSocket::bind(ANY).unwrap();
        let mut eng = open(io);
        let ids: Vec<u32> = (0..8u32)
            .map(|k| {
                let cfg = SessionConfig {
                    peer_conn_id: 0x4000_0001 + k,
                    ..session_cfg()
                };
                eng.add_session(sink.local_addr().unwrap(), cfg, None)
            })
            .collect();
        let waker = eng.waker().unwrap();
        for round in 0..3u32 {
            // Everything quiet, the waker armed.
            let t0 = Instant::now();
            eng.turn(t0, Some(t0 + Duration::from_millis(60))).unwrap();
            waker.wake().unwrap();
            let now = Instant::now();
            for &id in &ids {
                for k in 0..12 {
                    eng.send_unit(now, id, round * 12 + k, 0, 1, Priority::Ref, &[7u8; 200])
                        .expect("unit queued");
                }
            }
            let before = eng.io_stats();
            let turn = eng.turn(now, Some(now + Duration::from_secs(4))).unwrap();
            let sent = eng.io_stats().send_packets - before.send_packets;
            assert!(turn.woken, "{io:?} {turn:?}");
            assert!(sent > 64, "{io:?}: {sent} datagrams, not enough for a second batch");
            // A turn that sleeps through the wake stays until its deadline.
            let took = now.elapsed();
            assert!(took < Duration::from_secs(2), "{io:?}: slept {took:?} through a wake");
        }
    }
}

/// A wake is reported however busy the socket is. A turn that finds
/// datagrams returns before it would sleep, so on the poller it never asks
/// the poll, and the wake must reach it another way.
#[test]
fn a_wake_is_seen_while_every_turn_finds_datagrams() {
    for io in backends() {
        let mut eng = open(io);
        let src = std::net::UdpSocket::bind(ANY).unwrap();
        let mut stray = [0u8; 32];
        stray[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
        // One turn with a datagram already waiting in the socket.
        let busy_turn = |eng: &mut Engine| {
            src.send_to(&stray, eng.local_addr()).unwrap();
            std::thread::sleep(Duration::from_micros(200));
            eng.note_readable();
            let now = Instant::now();
            eng.turn(now, Some(now + Duration::from_millis(1))).unwrap()
        };
        let waker = eng.waker().unwrap();
        for _ in 0..5 {
            busy_turn(&mut eng);
        }
        for round in 0..20 {
            waker.wake().unwrap();
            // The next turn; one more for a wake the ring is still arming.
            let seen = busy_turn(&mut eng).woken || busy_turn(&mut eng).woken;
            assert!(seen, "{io:?}: wake {round} not reported by a busy engine");
            // And once: the poll may still hold its event.
            let again = (0..3).filter(|_| busy_turn(&mut eng).woken).count();
            assert_eq!(again, 0, "{io:?}: wake {round} reported again");
        }
        // Nor does a quiet turn end on what is left of it.
        let now = Instant::now();
        let turn = eng.turn(now, Some(now + Duration::from_millis(10))).unwrap();
        assert!(!turn.woken, "{io:?} {turn:?}");
    }
}

/// The same under a real flood from other threads, which on enough cores
/// keeps the receive queue from ever running dry.
#[test]
fn a_flood_does_not_hold_a_wake_back() {
    for io in backends() {
        let mut eng = open(io);
        let dst = eng.local_addr();
        let stop = Arc::new(AtomicBool::new(false));
        let floods: Vec<_> = (0..8)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let s = std::net::UdpSocket::bind(ANY).unwrap();
                    let mut stray = [0u8; 32];
                    stray[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
                    while !stop.load(Ordering::Relaxed) {
                        let _ = s.send_to(&stray, dst);
                    }
                })
            })
            .collect();
        let waker = eng.waker().unwrap();
        let start = Instant::now();
        let turn = |eng: &mut Engine| {
            let now = Instant::now();
            eng.turn(now, Some(now + Duration::from_millis(1))).unwrap()
        };
        while start.elapsed() < Duration::from_millis(100) {
            turn(&mut eng);
        }
        let mut worst = Duration::ZERO;
        for _ in 0..10 {
            let woke = Instant::now();
            waker.wake().unwrap();
            while !turn(&mut eng).woken {
                if woke.elapsed() > Duration::from_secs(2) {
                    break;
                }
            }
            worst = worst.max(woke.elapsed());
        }
        stop.store(true, Ordering::Relaxed);
        for f in floods {
            f.join().unwrap();
        }
        assert!(worst < Duration::from_secs(2), "{io:?}: a wake was held back");
    }
}

/// How long the calling thread has been ready to run and had no core (zero
/// from a system that does not say).
fn without_core() -> Duration {
    let ns = std::fs::read_to_string("/proc/thread-self/schedstat")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse().ok());
    Duration::from_nanos(ns.unwrap_or(0))
}

/// What `work` takes: its processor time, or all of its time on a system that
/// is not asked for that.
fn cost(work: impl FnOnce()) -> Duration {
    #[cfg(target_os = "linux")]
    let clock = || {
        use wavey_rt_mio::os::libc::lab as libc;
        let mut ran = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: the clock is the caller's own, `ran` a live timespec.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut ran) };
        assert_eq!(rc, 0);
        Duration::new(ran.tv_sec as u64, ran.tv_nsec as u32)
    };
    #[cfg(not(target_os = "linux"))]
    let clock = {
        let start = Instant::now();
        move || start.elapsed()
    };
    let before = clock();
    work();
    clock() - before
}

/// A turn's work comes out of its deadline, not on top of it: after a pass
/// that took long (many sessions to seal and send for) the engine sleeps
/// only for what is left. The same clock times the engine's own timers.
///
/// Time that the thread waits for a core counts neither for the pass nor for
/// the turn: on a machine with four threads to a core that alone made each of
/// a dozen turns end 1 to 4 ms late. (What is taken off lies within the turn,
/// so a turn that is a whole pass late stays that late.)
#[test]
fn a_long_pass_does_not_push_the_deadline_back() {
    const SESSIONS: u32 = 384;
    for io in backends() {
        let sink = std::net::UdpSocket::bind(ANY).unwrap();
        let mut eng = open(io);
        let ids: Vec<u32> = (0..SESSIONS)
            .map(|k| {
                let cfg = SessionConfig {
                    peer_conn_id: 0x4000_0001 + k,
                    crypto: Some(wavey_rt_core::SessionCrypto::from_keys([1; 32], [2; 32])),
                    max_bw_bps: 0,
                    latency_us: 1_000_000,
                    ring_slots: 4096,
                    ..session_cfg()
                };
                eng.add_session(sink.local_addr().unwrap(), cfg, None)
            })
            .collect();
        let quiet = |eng: &mut Engine| {
            let now = Instant::now();
            eng.turn(now, Some(now + Duration::from_millis(3))).unwrap();
        };
        quiet(&mut eng);
        let mut frame = 0u32;
        let mut queue = |eng: &mut Engine| {
            let now = Instant::now();
            for &id in &ids {
                eng.send_frame(now, id, frame, Priority::Ref, &[7; 6000])
                    .expect("frame queued");
            }
            frame += 1;
        };
        // What the pass alone takes, on this machine and under its load.
        let mut passes = Vec::new();
        let mut late = Vec::new();
        for _ in 0..12 {
            queue(&mut eng);
            let t = Instant::now();
            passes.push(cost(|| eng.service(t).unwrap()));
            let pass = t.elapsed();
            quiet(&mut eng);
            queue(&mut eng);
            let t = Instant::now();
            let deadline = t + pass * 3;
            let before = without_core();
            let turn = eng.turn(t, Some(deadline)).unwrap();
            let waited = without_core() - before;
            let end = Instant::now();
            assert!(end >= deadline || !turn.timed_out, "{io:?} {turn:?}");
            if turn.timed_out {
                late.push((end - deadline).saturating_sub(waited));
            }
            quiet(&mut eng);
        }
        // A sleep measured from before the pass ends a whole pass late
        // every time. The best of a dozen is what a busy machine leaves
        // undisturbed.
        let (pass, best) = (passes.iter().min().unwrap(), late.iter().min().unwrap());
        assert!(
            best < &(*pass / 2),
            "{io:?}: turns end {best:?} late or more; the pass takes {pass:?}"
        );
    }
}

/// A pass that takes longer than the latency budget (many sessions, a
/// preempted thread) still sends all it has sealed: the budget counts the
/// time a datagram waits for a full socket, and nothing has waited here.
#[test]
fn a_pass_longer_than_the_latency_budget_sheds_nothing() {
    // Not a whole number of batches (64 datagrams): the pass must end with
    // some staged that only the turn's own submit sends.
    const SESSIONS: u32 = 390;
    for io in backends() {
        let sink = std::net::UdpSocket::bind(ANY).unwrap();
        let mut eng = open(io);
        let ids: Vec<u32> = (0..SESSIONS)
            .map(|k| {
                let cfg = SessionConfig {
                    peer_conn_id: 0x4000_0001 + k,
                    crypto: Some(wavey_rt_core::SessionCrypto::from_keys([1; 32], [2; 32])),
                    max_bw_bps: 0,
                    latency_us: 200,
                    ..session_cfg()
                };
                eng.add_session(sink.local_addr().unwrap(), cfg, None)
            })
            .collect();
        for frame in 0..5u32 {
            let now = Instant::now();
            for &id in &ids {
                eng.send_frame(now, id, frame, Priority::Ref, &[7; 6000])
                    .expect("frame queued");
            }
            let now = Instant::now();
            eng.turn(now, Some(now)).unwrap();
            let shed: u64 = ids.iter().map(|&id| eng.stats(id).unwrap().wire_dropped).sum();
            if cfg!(target_os = "linux") {
                assert_eq!(shed, 0, "{io:?}, frame {frame}, turn of {:?}", now.elapsed());
            }
        }
        assert!(eng.io_stats().send_packets >= u64::from(SESSIONS) * 5, "{io:?}");
    }
}

/// Many sessions to one host whose path refuses GSO trains (a tunnel, a
/// small MTU) cost only that host its trains, on either backend. Needs
/// `ip` and `CAP_NET_ADMIN` to give a loopback address a small MTU.
#[cfg(target_os = "linux")]
#[test]
fn one_host_that_refuses_trains_does_not_cost_others_theirs() {
    let _forks = FORKS.lock().unwrap_or_else(|e| e.into_inner());
    // An address of this process's own: another run of this test beside it
    // would take the route away.
    let [_, a, b, c] = std::process::id().to_be_bytes();
    let host = std::net::Ipv4Addr::new(127, 128 | a, b, c);
    let ip = |verb: &str| {
        std::process::Command::new("ip")
            .args(["route", verb, "local", &format!("{host}/32"), "dev", "lo"])
            .args(["mtu", "lock", "1200", "table", "local"])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if !ip("replace") {
        eprintln!("SKIP: cannot add a low-MTU route (needs iproute2 and CAP_NET_ADMIN)");
        return;
    }
    struct Cleanup<F: Fn()>(F);
    impl<F: Fn()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)()
        }
    }
    let _cleanup = Cleanup(|| {
        ip("del");
    });
    for io in backends() {
        for sessions in [1u32, 9, 24] {
            let mut eng = Engine::open("0.0.0.0:0".parse().unwrap(), &config(io)).unwrap();
            let small = std::net::UdpSocket::bind((host, 0)).unwrap();
            let good = std::net::UdpSocket::bind(ANY).unwrap();
            let mut add = |k: u32, to: &std::net::UdpSocket| {
                let cfg = SessionConfig {
                    peer_conn_id: 0x4000_0001 + k,
                    latency_us: 1_000_000,
                    ..session_cfg()
                };
                eng.add_session(to.local_addr().unwrap(), cfg, None)
            };
            let behind: Vec<u32> = (0..sessions).map(|k| add(k, &small)).collect();
            let healthy = add(1000, &good);
            for frame in 0..2 {
                let now = Instant::now();
                for &id in &behind {
                    eng.send_frame(now, id, frame, Priority::Ref, &[1; 2600])
                        .expect("frame queued");
                }
                eng.turn(now, Some(now)).unwrap();
                let st = eng.io_stats();
                let what = format!("{io:?}, {sessions} sessions, frame {frame}: {st:?}");
                assert_eq!((st.gso_rejects, st.gso_active), (1, true), "{what}");
                assert_eq!((st.gso_trains, st.gso_segments), (0, 0), "{what}");
                assert_eq!(
                    st.send_packets,
                    u64::from((frame + 1) * sessions * 2),
                    "{what}: every datagram left singly"
                );
            }
            let now = Instant::now();
            eng.send_frame(now, healthy, 0, Priority::Ref, &[1; 12_000])
                .expect("frame queued");
            eng.turn(now, Some(now)).unwrap();
            let st = eng.io_stats();
            assert_eq!(st.gso_trains, 1, "{io:?}, {sessions} sessions: {st:?}");
        }
    }
}

/// An engine's own timers do not end a turn: a caller whose listener
/// never answers retries every 50 ms inside one long turn.
#[test]
fn engine_timers_run_inside_a_turn() {
    for io in backends() {
        let sink = std::net::UdpSocket::bind(ANY).unwrap();
        sink.set_nonblocking(true).unwrap();
        let mut eng = open(io);
        let id = eng.connect(Instant::now(), sink.local_addr().unwrap(), session_cfg());
        // The first hello left inside connect(), before any turn.
        let mut buf = [0u8; 2048];
        std::thread::sleep(Duration::from_millis(2));
        assert!(sink.recv(&mut buf).is_ok(), "{io:?}: no hello yet");
        let t0 = Instant::now();
        let turn = eng.turn(t0, Some(t0 + Duration::from_millis(230))).unwrap();
        assert!(turn.timed_out, "{io:?} {turn:?}");
        assert!(t0.elapsed() >= Duration::from_millis(230), "{io:?}");
        assert!(!eng.is_connected(id));
        let mut hellos = 1;
        while sink.recv(&mut buf).is_ok() {
            hellos += 1;
        }
        // One from connect(), then one per 50 ms.
        assert!((4..=6).contains(&hellos), "{io:?}: {hellos} hellos");
        let st = eng.io_stats();
        if io == IoBackend::Uring {
            // Each retry left in the enter that then slept until the next.
            assert!(st.uring_enters <= 8, "{io:?} {st:?}");
        }
    }
}

/// Two threads, each driving one engine with nothing but `turn`: the
/// sender is woken to send, the receiver sleeps until datagrams arrive.
#[test]
fn two_threads_exchange_media_with_turn_loops() {
    for io in backends() {
        let mut rx = open(io);
        rx.set_listen_config(patient_cfg());
        let dst = rx.local_addr();
        let stop = Arc::new(AtomicBool::new(false));
        let delivered = Arc::new(AtomicU64::new(0));
        let bad = Arc::new(AtomicU64::new(0));
        let rx_waker = rx.waker().unwrap();
        let rx_thread = {
            let (stop, delivered, bad) = (stop.clone(), delivered.clone(), bad.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let turn = rx.turn(Instant::now(), None).unwrap();
                    while rx.pop_accepted().is_some() {}
                    if turn.ready {
                        let now = Instant::now();
                        while rx.drain_ready(now, 64, usize::MAX, |_, meta, data| {
                            let want = (meta.frame_id as u8).wrapping_add(meta.frag_idx as u8);
                            if data.iter().any(|&b| b != want) {
                                bad.fetch_add(1, Ordering::Relaxed);
                            }
                            delivered.fetch_add(1, Ordering::Relaxed);
                        }) != 0
                        {}
                    }
                }
                rx.io_stats()
            })
        };
        const SESSIONS: usize = 8;
        const UNITS: u32 = 200;
        let mut tx = open(io);
        let ids: Vec<u32> = (0..SESSIONS)
            .map(|_| tx.connect(Instant::now(), dst, patient_cfg()))
            .collect();
        turn_until(&mut tx, "handshakes", |tx, _| {
            ids.iter().all(|&id| tx.is_connected(id))
        });
        for unit in 0..UNITS {
            let now = Instant::now();
            for &id in &ids {
                tx.send_unit(now, id, unit, 0, 1, Priority::Ref, &[unit as u8; 900])
                    .expect("unit queued");
            }
            tx.turn(now, Some(now + Duration::from_micros(200))).unwrap();
        }
        let want = SESSIONS as u64 * UNITS as u64;
        turn_until(&mut tx, "delivery", |_, _| {
            delivered.load(Ordering::Relaxed) >= want
        });
        stop.store(true, Ordering::Relaxed);
        rx_waker.wake().unwrap();
        let rx_stats = rx_thread.join().unwrap();
        assert_eq!(delivered.load(Ordering::Relaxed), want, "{io:?}");
        assert_eq!(bad.load(Ordering::Relaxed), 0, "{io:?}");
        for &id in &ids {
            assert_eq!(tx.stats(id).unwrap().wire_dropped, 0, "{io:?}");
        }
        assert!(rx_stats.recv_packets >= want, "{io:?} {rx_stats:?}");
        assert_eq!(rx_stats.hello_accepted, SESSIONS as u64, "{io:?}");
    }
}

/// The handshake worker wakes an engine that waits by itself through the
/// engine's own waker: a ring-backed listener sleeps in its enter, the
/// worker's result ends that wait, and the same turn installs the session
/// and answers.
#[test]
fn handshake_worker_wakes_an_engine_that_waits_by_itself() {
    for io in backends() {
        let mut lst = open(io);
        lst.set_listen_config(SessionConfig {
            crypto: None, // post-quantum hello: the key exchange is the worker's
            ..session_cfg()
        });
        let worker = HandshakeWorker::spawn(1, 16).unwrap();
        let waker = lst.waker().unwrap();
        lst.set_handshake_worker_with(&worker, waker);
        let dst = lst.local_addr();
        let (done_tx, done_rx) = mpsc::channel();
        let caller = std::thread::spawn(move || {
            let mut eng = open(io);
            let id = eng.connect(
                Instant::now(),
                dst,
                SessionConfig {
                    crypto: None,
                    ..session_cfg()
                },
            );
            turn_until(&mut eng, "caller connects", |eng, _| eng.is_connected(id));
            done_tx.send(eng.is_encrypted(id)).unwrap();
        });
        // No deadline: only the hello's arrival and the worker's wake can
        // end these turns.
        let mut accepted = None;
        let mut woken = false;
        let end = Instant::now() + Duration::from_secs(5);
        while accepted.is_none() {
            assert!(Instant::now() < end, "{io:?}: no session");
            let turn = lst
                .turn(Instant::now(), Some(Instant::now() + Duration::from_secs(1)))
                .unwrap();
            woken |= turn.woken;
            accepted = lst.pop_accepted();
        }
        // The worker's wake ends a turn: the one that installed the session,
        // or (when a pass happened to find the result first) the next.
        if !woken {
            let now = Instant::now();
            woken = lst.turn(now, Some(now + Duration::from_secs(2))).unwrap().woken;
        }
        assert!(woken, "{io:?}: the worker's wake ended a turn");
        let st = lst.io_stats();
        assert_eq!((st.hello_offloaded, st.hello_accepted), (1, 1), "{io:?} {st:?}");
        assert!(lst.is_encrypted(accepted.unwrap()), "{io:?}");
        // The ServerHello left in that turn: the caller connects while the
        // listener only keeps turning.
        let encrypted = loop {
            match done_rx.try_recv() {
                Ok(v) => break v,
                Err(_) => {
                    assert!(Instant::now() < end, "{io:?}: caller never connected");
                    let now = Instant::now();
                    lst.turn(now, Some(now + Duration::from_millis(2))).unwrap();
                }
            }
        };
        assert!(encrypted, "{io:?}");
        caller.join().unwrap();
    }
}

/// A shard group whose engines wait by themselves, one thread each: the
/// sessions spread over the shards and every unit comes back, with and
/// without the kernel's steering (forwarding wakes the owner's own waker).
#[cfg(unix)]
#[test]
fn shards_that_wait_by_themselves_serve_one_port() {
    for io in backends() {
        for kernel in [true, false] {
            let mut cfg = config(io);
            cfg.shard_kernel_steering = kernel;
            let group = ShardGroup::bind(any(), 2, &cfg).unwrap();
            let dst = group.local_addr();
            let stop = Arc::new(AtomicBool::new(false));
            let delivered = Arc::new(AtomicU64::new(0));
            let mut wakers = Vec::new();
            let mut threads = Vec::new();
            for index in 0..group.count() {
                let mut eng = group.open_engine(index).unwrap();
                assert_eq!(eng.io_backend(), io);
                assert_eq!(eng.shard(), Some((index, 2)));
                eng.set_listen_config(patient_cfg());
                wakers.push(eng.waker().unwrap());
                let (stop, delivered) = (stop.clone(), delivered.clone());
                threads.push(std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let turn = eng.turn(Instant::now(), None).unwrap();
                        while eng.pop_accepted().is_some() {}
                        if turn.ready {
                            let now = Instant::now();
                            while eng.drain_ready(now, 64, usize::MAX, |_, _, _| {
                                delivered.fetch_add(1, Ordering::Relaxed);
                            }) != 0
                            {}
                        }
                    }
                    eng.io_stats()
                }));
            }
            assert!(
                group.open_engine(0).is_err(),
                "a shard's engine is built once"
            );
            const SESSIONS: usize = 16;
            let mut tx = open(io);
            let ids: Vec<u32> = (0..SESSIONS)
                .map(|_| tx.connect(Instant::now(), dst, patient_cfg()))
                .collect();
            turn_until(&mut tx, "handshakes", |tx, _| {
                ids.iter().all(|&id| tx.is_connected(id))
            });
            for unit in 0..50u32 {
                let now = Instant::now();
                for &id in &ids {
                    tx.send_unit(now, id, unit, 0, 1, Priority::Ref, &[7u8; 600])
                        .expect("unit queued");
                }
                tx.turn(now, Some(now + Duration::from_micros(200))).unwrap();
            }
            let want = SESSIONS as u64 * 50;
            turn_until(&mut tx, "delivery", |_, _| {
                delivered.load(Ordering::Relaxed) >= want
            });
            stop.store(true, Ordering::Relaxed);
            for w in &wakers {
                w.wake().unwrap();
            }
            let stats: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            assert_eq!(delivered.load(Ordering::Relaxed), want, "{io:?} kernel={kernel}");
            let accepted: u64 = stats.iter().map(|s| s.hello_accepted).sum();
            assert_eq!(accepted, SESSIONS as u64, "{io:?} kernel={kernel}");
            assert!(
                stats.iter().all(|s| s.hello_accepted > 0),
                "{io:?} kernel={kernel}: both shards took sessions: {stats:?}"
            );
            let forwarded: u64 = stats.iter().map(|s| s.shard_forwarded).sum();
            let received: u64 = stats.iter().map(|s| s.shard_received).sum();
            assert_eq!(forwarded, received, "{io:?} kernel={kernel}");
            if !group.kernel_steering() {
                assert!(forwarded > 0, "{io:?}: the engines had to forward");
            }
        }
    }
}

/// A ring belongs to the thread that first drives it. The engine can be
/// built elsewhere and moved before that; afterwards another thread gets
/// an error, not a silent stall.
#[test]
fn a_ring_backed_engine_stays_with_its_first_thread() {
    if !backends().contains(&IoBackend::Uring) {
        return;
    }
    // Built here, first driven there: fine.
    let mut eng = open(IoBackend::Uring);
    let mut eng = std::thread::spawn(move || {
        let now = Instant::now();
        eng.turn(now, Some(now)).unwrap();
        eng.service(Instant::now()).unwrap();
        eng
    })
    .join()
    .unwrap();
    // Back on this thread: refused.
    let now = Instant::now();
    assert!(eng.turn(now, Some(now)).is_err());
    assert!(eng.service(now).is_err());
    // Its plain accessors still work, and it can be dropped here.
    assert_eq!(eng.io_backend(), IoBackend::Uring);
    let _ = eng.io_stats();
}

/// Held by a test that starts a process and by one that binds a port again
/// at once: a child holds a copy of every open socket from its fork to its
/// exec, and with it the port of an engine that was just dropped.
static FORKS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The thread that drove an engine ends it with `shutdown` and hands it
/// back: the engine is dropped elsewhere, its counters read, and its port
/// bound again at once, on either backend.
#[test]
fn an_engine_shut_down_by_its_thread_can_be_dropped_on_another() {
    let _forks = FORKS.lock().unwrap_or_else(|e| e.into_inner());
    for io in backends() {
        let mut eng = open(io);
        let addr = eng.local_addr();
        for cycle in 0..20 {
            let mut eng_there = eng;
            let back = std::thread::spawn(move || {
                let now = Instant::now();
                eng_there.turn(now, Some(now)).unwrap();
                eng_there.shutdown().unwrap();
                eng_there.shutdown().expect("once more changes nothing");
                eng_there
            });
            let mut back = back.join().unwrap();
            assert!(back.io_stats().turns > 0);
            assert_eq!(back.io_backend(), io);
            let now = Instant::now();
            let kind = |r: std::io::Result<()>| r.map_err(|e| e.kind());
            let ended = Err(std::io::ErrorKind::NotConnected);
            assert_eq!(kind(back.turn(now, None).map(drop)), ended, "{io:?}");
            assert_eq!(kind(back.service(now)), ended, "{io:?}");
            drop(back);
            eng = Engine::open(addr, &config(io))
                .unwrap_or_else(|e| panic!("{io:?}, cycle {cycle}: port still held: {e}"));
        }
        // Only the thread that drives a ring can end it.
        let now = Instant::now();
        eng.turn(now, Some(now)).unwrap();
        let mut eng = std::thread::spawn(move || {
            let ended = eng.shutdown();
            assert_eq!(ended.is_err(), io == IoBackend::Uring, "{io:?} {ended:?}");
            eng
        })
        .join()
        .unwrap();
        // A refused call leaves the engine working where it belongs.
        if io == IoBackend::Uring {
            let now = Instant::now();
            eng.turn(now, Some(now)).unwrap();
            eng.shutdown().unwrap();
        }
    }
}
