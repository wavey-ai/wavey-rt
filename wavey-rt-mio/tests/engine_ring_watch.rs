//! An engine that waits in its own ring has the ring watch the socket and
//! reads it itself. What that must keep: every datagram is noticed, in
//! trains too, and nothing is noticed twice over (an engine with nothing to
//! do sleeps). Both backends run the same tests.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, SessionConfig};
use wavey_rt_mio::{Engine, EngineConfig, IoBackend, UdpGro};

fn any() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

/// Patient: these tests count datagrams, and a busy machine may pause.
fn session_cfg() -> SessionConfig {
    SessionConfig {
        latency_us: 5_000_000,
        fec_mode: FecMode::Off,
        ring_slots: 256,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    }
}

fn backends() -> Vec<IoBackend> {
    #[cfg(target_os = "linux")]
    match wavey_rt_mio::uring::probe() {
        Ok(_) => return vec![IoBackend::Epoll, IoBackend::Uring],
        Err(e) => eprintln!("SKIP io_uring: {e}"),
    }
    vec![IoBackend::Epoll]
}

fn open(io: IoBackend, gro: UdpGro) -> Engine {
    let mut cfg = EngineConfig::default();
    cfg.io = io;
    cfg.gro = gro;
    cfg.handshakes_per_turn = u32::MAX;
    let eng = Engine::open(any(), &cfg).unwrap();
    assert_eq!(eng.io_backend(), io);
    eng
}

fn turn(eng: &mut Engine, us: u64) {
    let now = Instant::now();
    eng.turn(now, Some(now + Duration::from_micros(us))).unwrap();
}

/// `n` callers on one engine, all joined to one listener.
fn joined(io: IoBackend, gro: UdpGro, n: usize) -> (Engine, Vec<u32>, Engine) {
    let mut rx = open(io, gro);
    rx.set_listen_config(session_cfg());
    let mut tx = open(io, gro);
    let to = rx.local_addr();
    let ids: Vec<u32> = (0..n)
        .map(|_| tx.connect(Instant::now(), to, session_cfg()))
        .collect();
    let end = Instant::now() + Duration::from_secs(30);
    let mut accepted = 0;
    while accepted < n || !ids.iter().all(|&id| tx.is_connected(id)) {
        assert!(Instant::now() < end, "handshakes timed out");
        turn(&mut rx, 500);
        while rx.pop_accepted().is_some() {
            accepted += 1;
        }
        turn(&mut tx, 500);
    }
    (tx, ids, rx)
}

/// Bytes delivered and ready now.
fn take(rx: &mut Engine) -> usize {
    let mut got = 0;
    while rx.drain_ready(Instant::now(), 64, usize::MAX, |_, _, d| got += d.len()) != 0 {}
    got
}

/// Frames arrive whole and, where the kernel can, in trains; when they stop
/// the engine sleeps. (Trains take memory that is given back afterwards: an
/// engine that is asked to and does not must not go round for it.)
#[test]
fn frames_come_in_trains_and_then_the_engine_sleeps() {
    let trains_exist = cfg!(target_os = "linux");
    for io in backends() {
        for gro in [UdpGro::Off, UdpGro::On, UdpGro::Auto] {
            let (mut tx, ids, mut rx) = joined(io, gro, 1);
            let frame = vec![0x5A; 30_000];
            let end = Instant::now() + Duration::from_secs(30);
            let (mut fid, mut got) = (0u32, 0usize);
            while fid < 50 || (trains_exist && gro == UdpGro::Auto && rx.io_stats().gro_trains < 10) {
                assert!(Instant::now() < end, "{io:?} {gro:?}: no trains");
                tx.send_frame(Instant::now(), ids[0], fid, Priority::Ref, &frame).unwrap();
                fid += 1;
                while got < fid as usize * frame.len() {
                    assert!(Instant::now() < end, "{io:?} {gro:?}: {got} bytes of {fid} frames");
                    turn(&mut tx, 0);
                    turn(&mut rx, 200);
                    got += take(&mut rx);
                }
            }
            assert_eq!(got, fid as usize * frame.len());
            let st = rx.io_stats();
            if trains_exist {
                assert_eq!(st.gro_active, gro != UdpGro::Off, "{io:?} {gro:?}");
                assert_eq!(st.gro_trains >= 10, gro != UdpGro::Off, "{io:?} {gro:?} {st:?}");
            }
            // Quiet: its own timers, a few hundred a second, and nothing else.
            for eng in [&mut tx, &mut rx] {
                turn(eng, 20_000);
                let before = eng.io_stats().turns;
                let until = Instant::now() + Duration::from_millis(100);
                while Instant::now() < until {
                    eng.turn(Instant::now(), Some(until)).unwrap();
                }
                let passes = eng.io_stats().turns - before;
                assert!(passes < 200, "{io:?} {gro:?}: {passes} passes in 100 ms");
            }
        }
    }
}

/// Datagrams that arrive while the engine reads, or between its reading and
/// its sleeping, wake it: another thread sends one at every moment of the
/// loop, and none may wait for the next.
#[test]
fn a_datagram_at_any_moment_wakes_the_engine() {
    for io in backends() {
        let mut eng = open(io, UdpGro::Auto);
        let to = eng.local_addr();
        let seen = Arc::new(AtomicU64::new(0));
        const N: u64 = 20_000;
        let sender = {
            let seen = seen.clone();
            std::thread::spawn(move || {
                let s = std::net::UdpSocket::bind(any()).unwrap();
                // A stray (unknown connection): read, looked up, dropped.
                let mut stray = [0u8; 32];
                stray[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
                for i in 0..N {
                    s.send_to(&stray, to).unwrap();
                    // Now and then wait for it, a different while each time.
                    if i % 3 == 0 {
                        while seen.load(Ordering::Acquire) <= i {
                            std::hint::spin_loop();
                        }
                        for _ in 0..i % 1024 {
                            std::hint::spin_loop();
                        }
                    }
                }
            })
        };
        let start = Instant::now();
        let mut got = 0;
        while got < N {
            let now = Instant::now();
            let turn = eng.turn(now, Some(now + Duration::from_secs(20))).unwrap();
            assert!(!turn.timed_out, "{io:?}: asleep with {got} of {N} read");
            got += turn.datagrams as u64;
            seen.store(got, Ordering::Release);
        }
        assert_eq!(got, N);
        sender.join().unwrap();
        // (One lost wake-up would cost 20 s by itself.)
        assert!(start.elapsed() < Duration::from_secs(20), "{io:?}");
    }
}

/// A turn reads part of what waits in the socket and answers a session in
/// the same turn. The submit of that answer reports nothing new, which must
/// not hide that the rest is still there: no other datagram may come for it.
#[test]
fn a_backlog_behind_an_answer_is_not_slept_over() {
    const STRAYS: u64 = 1_500;
    for io in backends() {
        let (mut tx, ids, mut rx) = joined(io, UdpGro::Auto, 1);
        let quiet = Instant::now() + Duration::from_millis(50);
        while Instant::now() < quiet {
            turn(&mut tx, 500);
            turn(&mut rx, 500);
        }
        // A frame to answer, then more strays than one turn reads.
        let frame = vec![0x77; 90_000];
        tx.send_frame(Instant::now(), ids[0], 0, Priority::Ref, &frame).unwrap();
        let sent = Instant::now() + Duration::from_millis(20);
        while Instant::now() < sent {
            tx.service(Instant::now()).unwrap();
        }
        let s = std::net::UdpSocket::bind(any()).unwrap();
        let mut stray = [0u8; 32];
        stray[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
        for _ in 0..STRAYS {
            s.send_to(&stray, rx.local_addr()).unwrap();
        }
        let before = rx.io_stats();
        let end = Instant::now() + Duration::from_secs(30);
        let mut most = 0;
        loop {
            assert!(Instant::now() < end, "{io:?}: never idle");
            let now = Instant::now();
            let turn = rx.turn(now, Some(now + Duration::from_millis(100))).unwrap();
            take(&mut rx);
            most = most.max(turn.datagrams);
            // (Media that became ready ends a turn too.)
            if turn.timed_out {
                break;
            }
        }
        let after = rx.io_stats();
        let read = after.recv_packets - before.recv_packets;
        // The engine believes the socket empty. If it is not, one datagram
        // more brings the forgotten ones with it. (Counted like this, a
        // small socket buffer that dropped some strays does not matter.)
        s.send_to(&stray, rx.local_addr()).unwrap();
        let mut last = 0;
        while last == 0 {
            assert!(Instant::now() < end, "{io:?}: the last one was not read");
            let now = Instant::now();
            last = rx.turn(now, Some(now + Duration::from_secs(1))).unwrap().datagrams;
        }
        assert_eq!(last, 1, "{io:?}: asleep with datagrams waiting, {read} read");
        if io == IoBackend::Uring {
            assert!(read > most as u64, "one turn read all {read}: nothing was tested");
            assert!(after.send_packets > before.send_packets, "nothing was answered");
        }
    }
}

/// A receiver of many sessions answers them in few calls, and all of them.
#[test]
fn many_sessions_are_answered_in_few_calls() {
    const N: usize = 64;
    for io in backends() {
        let (mut tx, ids, mut rx) = joined(io, UdpGro::Auto, N);
        let frame = vec![0xC3; 4_000];
        let before = rx.io_stats();
        let end = Instant::now() + Duration::from_secs(30);
        let mut got = 0;
        for fid in 0..20u32 {
            for &id in &ids {
                tx.send_frame(Instant::now(), id, fid, Priority::Ref, &frame).unwrap();
            }
            while got < (fid as usize + 1) * N * frame.len() {
                assert!(Instant::now() < end, "{io:?}: {got} bytes, frame {fid}");
                turn(&mut tx, 0);
                turn(&mut rx, 1_000);
                got += take(&mut rx);
            }
        }
        // Every session of the listener has answered.
        while !ids.iter().all(|&id| tx.stats(id).is_some_and(|s| s.feedback_recv > 0)) {
            assert!(Instant::now() < end, "{io:?}: sessions without an answer");
            turn(&mut rx, 1_000);
            turn(&mut tx, 1_000);
        }
        let st = rx.io_stats();
        let sent = st.send_packets - before.send_packets;
        assert!(sent >= N as u64, "{io:?}: {sent} answers");
        if io == IoBackend::Uring {
            let calls = st.send_syscalls - before.send_syscalls;
            assert!(calls > 0 && calls <= sent / 8, "{calls} calls for {sent} answers");
        }
    }
}
