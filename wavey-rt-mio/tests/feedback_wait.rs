//! `EngineConfig::feedback_wait_us`: datagrams do not end an engine's sleep
//! while many arrive, wakes and deadlines do, and nothing is lost by it. Run
//! on both back ends (the ring where the kernel has one).
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::time::{Duration, Instant};

use wavey_rt_core::{DeliveryMode, Priority, SessionConfig};
use wavey_rt_mio::{uring, Engine, EngineConfig, Gate, IoBackend, Poll, Token};

const ANY: &str = "127.0.0.1:0";

/// Whether this system's polls can hold one another. Those of the portable
/// poller (`scripts/portable_poller.sh`) cannot: every wait is open there.
fn polls_nest() -> bool {
    let asked = config(IoBackend::Epoll, 1_000);
    Gate::new(&Poll::new().unwrap(), Token(0), &asked)
        .unwrap()
        .is_some()
}

/// Those whose sleep can be kept from datagrams.
fn backends() -> Vec<IoBackend> {
    let mut all = Vec::new();
    if polls_nest() {
        all.push(IoBackend::Epoll);
    } else {
        eprintln!("SKIP: polls that do not nest");
    }
    match uring::probe() {
        Ok(caps) if caps.defer_taskrun => all.push(IoBackend::Uring),
        Ok(_) => eprintln!("SKIP: io_uring: no DEFER_TASKRUN"),
        Err(e) => eprintln!("SKIP: io_uring: {e}"),
    }
    all
}

fn config(io: IoBackend, feedback_wait_us: u32) -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.io = io;
    cfg.feedback_wait_us = feedback_wait_us;
    cfg
}

/// Sets its flag when it goes, also when a failed assertion takes it down:
/// the scope that waits for the thread would never end otherwise.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

/// Runs `f` while another thread sends `to` a datagram that means nothing
/// every 200 µs or so.
fn with_noise<T>(to: SocketAddr, f: impl FnOnce() -> T) -> T {
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let sock = UdpSocket::bind(ANY).unwrap();
            while !stop.load(Relaxed) {
                let _ = sock.send_to(&[0x55; 40], to);
                std::thread::sleep(Duration::from_micros(150));
            }
        });
        let _stop = Stop(&stop);
        f()
    })
}

/// A test that fails says so instead of hanging.
#[test]
fn a_failure_amid_the_noise_ends_the_noise() {
    let sink = UdpSocket::bind(ANY).unwrap();
    let to = sink.local_addr().unwrap();
    let (done, failed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let failed = std::panic::catch_unwind(|| with_noise(to, || panic!("on purpose")));
        let _ = done.send(failed.is_err());
    });
    assert_eq!(failed.recv_timeout(Duration::from_secs(10)), Ok(true));
}

/// Turns until the rule has closed the waits.
fn close_waits(eng: &mut Engine) {
    let end = Instant::now() + Duration::from_secs(10);
    let before = eng.io_stats().quiet_waits;
    while eng.io_stats().quiet_waits < before + 2 {
        assert!(
            Instant::now() < end,
            "the waits stay open: {:?}",
            eng.io_stats()
        );
        eng.turn(Instant::now(), None).unwrap();
    }
}

#[test]
fn only_wakes_and_deadlines_end_a_quiet_wait() {
    const CAP: Duration = Duration::from_millis(400);
    for io in backends() {
        let mut eng =
            Engine::open(ANY.parse().unwrap(), &config(io, CAP.as_micros() as u32)).unwrap();
        assert_eq!(eng.io_backend(), io);
        let waker = eng.waker().unwrap();
        with_noise(eng.local_addr(), || {
            close_waits(&mut eng);

            // Datagrams keep coming: the turn lasts as long as it may.
            let t = Instant::now();
            let turn = eng.turn(t, None).unwrap();
            assert!(t.elapsed() >= CAP * 9 / 10, "{io:?}: {:?}", t.elapsed());
            assert!(turn.datagrams > 20 && !turn.woken, "{io:?}: {turn:?}");

            // A deadline is kept, and what came until then is read.
            let t = Instant::now();
            let turn = eng.turn(t, Some(t + CAP / 8)).unwrap();
            let took = t.elapsed();
            assert!(took >= CAP / 8 && took < CAP * 3 / 4, "{io:?}: {took:?}");
            assert!(turn.datagrams > 0, "{io:?}: {turn:?}");

            // So does a wake, whenever it comes: before the wait ...
            waker.wake().unwrap();
            let t = Instant::now();
            assert!(eng.turn(t, None).unwrap().woken, "{io:?}");
            assert!(t.elapsed() < CAP * 3 / 4, "{io:?}: {:?}", t.elapsed());
            // ... or in the middle of it.
            for _ in 0..3 {
                let t = Instant::now();
                std::thread::scope(|s| {
                    s.spawn(|| {
                        std::thread::sleep(CAP / 8);
                        waker.wake().unwrap();
                    });
                    // (A turn that finds datagrams from the time between two
                    // turns ends with them.)
                    while !eng.turn(Instant::now(), None).unwrap().woken {}
                });
                assert!(t.elapsed() < CAP * 3 / 4, "{io:?}: {:?}", t.elapsed());
            }
        });

        // Silence: the waits open again, and a single datagram ends one.
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let n = eng.io_stats().quiet_waits;
            let t = Instant::now();
            eng.turn(t, Some(t + CAP / 4)).unwrap();
            if eng.io_stats().quiet_waits == n {
                break;
            }
            assert!(Instant::now() < end, "{io:?}: the waits stay closed");
        }
        let sock = UdpSocket::bind(ANY).unwrap();
        let to = eng.local_addr();
        let t = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(CAP / 8);
                sock.send_to(&[1; 40], to).unwrap();
            });
            assert_eq!(eng.turn(t, None).unwrap().datagrams, 1, "{io:?}");
        });
        assert!(t.elapsed() < CAP * 3 / 4, "{io:?}: {:?}", t.elapsed());
        eng.shutdown().unwrap();
    }
}

/// One engine sends 60 frames a second to 48 viewers. Returns the turns it
/// took and the closed waits among them, after every viewer has every unit.
fn fan_out(io: IoBackend, feedback_wait_us: u32) -> (u64, u64) {
    const VIEWERS: usize = 48;
    const FRAMES: u32 = 60;
    let cfg = SessionConfig {
        latency_us: 200_000,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    };
    let mut srv = Engine::open(ANY.parse().unwrap(), &config(io, feedback_wait_us)).unwrap();
    srv.set_listen_config(cfg.clone());
    let to = srv.local_addr();
    let up = AtomicBool::new(false);
    std::thread::scope(|s| {
        let viewers = s.spawn(|| {
            let mut eng = Engine::open(ANY.parse().unwrap(), &EngineConfig::default()).unwrap();
            let ids: Vec<u32> = (0..VIEWERS)
                .map(|_| eng.connect(Instant::now(), to, cfg.clone()))
                .collect();
            let end = Instant::now() + Duration::from_secs(30);
            let (mut got, mut wrong) = (0u32, 0);
            while got < VIEWERS as u32 * FRAMES {
                assert!(Instant::now() < end, "{got} units arrived");
                let now = Instant::now();
                eng.turn(now, Some(now + Duration::from_millis(20)))
                    .unwrap();
                while eng
                    .recv_any_with(Instant::now(), |_, meta, d| {
                        got += 1;
                        wrong += u32::from(d.iter().any(|&b| b != meta.frame_id as u8));
                    })
                    .is_some()
                {}
                if !up.load(Relaxed) && ids.iter().all(|&id| eng.is_connected(id)) {
                    up.store(true, Release);
                }
            }
            assert_eq!(wrong, 0);
            // The last acknowledgements.
            for _ in 0..5 {
                let now = Instant::now();
                eng.turn(now, Some(now + Duration::from_millis(10)))
                    .unwrap();
            }
        });
        let mut ids = Vec::new();
        let wait = Duration::from_millis(5);
        while ids.len() < VIEWERS || !up.load(Acquire) {
            let now = Instant::now();
            srv.turn(now, Some(now + wait)).unwrap();
            ids.extend(std::iter::from_fn(|| srv.pop_accepted()));
            assert!(!viewers.is_finished());
        }
        let before = srv.io_stats();
        let start = Instant::now();
        for f in 0..FRAMES {
            for &id in &ids {
                srv.send_unit(Instant::now(), id, f, 0, 1, Priority::Ref, &[f as u8; 900])
                    .unwrap();
            }
            let next = start + Duration::from_micros(16_667) * (f + 1);
            while Instant::now() < next {
                srv.turn(Instant::now(), Some(next)).unwrap();
            }
        }
        let after = srv.io_stats();
        while !viewers.is_finished() {
            let now = Instant::now();
            srv.turn(now, Some(now + wait)).unwrap();
        }
        viewers.join().unwrap();
        srv.shutdown().unwrap();
        (
            after.turns - before.turns,
            after.quiet_waits - before.quiet_waits,
        )
    })
}

#[test]
fn a_fan_out_with_quiet_waits_delivers_everything() {
    for io in backends() {
        let (open, none) = fan_out(io, 0);
        assert_eq!(none, 0);
        let (quiet, waits) = fan_out(io, 2_000);
        eprintln!("{io:?}: {open} turns, with quiet waits {quiet} ({waits})");
        assert!(waits > 50, "{io:?}: {waits} quiet waits");
    }
    if !polls_nest() {
        // Asked for in vain: as without it.
        assert_eq!(fan_out(IoBackend::Epoll, 2_000).1, 0);
    }
}

#[test]
fn a_ring_sleeps_through_datagrams_but_not_through_a_wake() {
    use uring::{Config, Event, Ring};
    let mut ring = match uring::probe() {
        Ok(_) => Ring::new(&Config::default()).unwrap(),
        Err(e) => return eprintln!("SKIP: {e}"),
    };
    const NAP: Duration = Duration::from_millis(60);
    let rx = UdpSocket::bind(ANY).unwrap();
    let to = rx.local_addr().unwrap();
    let id = ring.register_socket(&rx, 3).unwrap();
    ring.arm_recv_from(id).unwrap();
    let tx = UdpSocket::bind(ANY).unwrap();
    let count = |ring: &mut Ring| {
        let (mut data, mut wakes) = (0, 0);
        let mut cq = ring.completions();
        while let Some(ev) = cq.next() {
            match ev {
                Event::Recv { token: 3, .. } => data += 1,
                Event::Wake => wakes += 1,
                other => panic!("{other:?}"),
            }
        }
        (data, wakes)
    };

    // Without a waker it is the ordinary wait.
    ring.submit().unwrap();
    tx.send_to(b"a", to).unwrap();
    let t = Instant::now();
    ring.submit_and_wait_quiet(NAP * 20).unwrap();
    assert!(t.elapsed() < NAP * 10);
    assert_eq!((count(&mut ring), ring.quiet_waits()), ((1, 0), 0));

    let waker = ring.waker().unwrap();
    if !ring.defer_taskrun() {
        return eprintln!("SKIP: no DEFER_TASKRUN");
    }
    ring.submit().unwrap();
    // The kernel interrupts this thread once, some 10 ms after it dropped the
    // ring `probe` tried things on. Any wait may end like that.
    let mut full = 0;
    for _ in 0..50 {
        let t = Instant::now();
        assert_eq!(ring.submit_and_wait_quiet(NAP / 2).unwrap(), 0);
        full += u32::from(t.elapsed() >= NAP / 2);
        if full == 2 {
            break;
        }
    }
    assert_eq!(full, 2, "waits without an event end early");
    let waits = ring.quiet_waits();
    // Datagrams from before and during the sleep are there after it.
    tx.send_to(b"b", to).unwrap();
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(NAP / 4);
            tx.send_to(b"c", to).unwrap();
        });
        let t = Instant::now();
        ring.submit_and_wait_quiet(NAP).unwrap();
        assert!(t.elapsed() >= NAP, "{:?}", t.elapsed());
    });
    assert_eq!((count(&mut ring), ring.quiet_waits()), ((2, 0), waits + 1));

    // A wake that is pending is not slept through, one that comes ends it.
    for before in [true, false, false, true] {
        let t = Instant::now();
        std::thread::scope(|s| {
            if before {
                waker.wake();
            } else {
                s.spawn(|| {
                    std::thread::sleep(NAP / 4);
                    waker.wake();
                });
            }
            while count(&mut ring) != (0, 1) {
                ring.submit_and_wait_quiet(NAP * 20).unwrap();
                assert!(t.elapsed() < NAP * 10, "{:?}", t.elapsed());
            }
        });
    }

    // A send that the kernel turns down is reported at once, not after the
    // sleep: a full socket is to be offered its datagrams again soon.
    let nowhere = SocketAddr::from(([127, 0, 0, 1], 0));
    ring.push_send_to(id, nowhere, b"d").unwrap();
    let (t, waits) = (Instant::now(), ring.quiet_waits());
    assert!(ring.submit_and_wait_quiet(NAP * 20).unwrap() >= 1);
    assert!(t.elapsed() < NAP * 10, "{:?}", t.elapsed());
    assert_eq!(ring.quiet_waits(), waits);
    let mut refused = 0;
    let mut cq = ring.completions();
    while let Some(ev) = cq.next() {
        refused += u32::from(matches!(ev, Event::SendError { .. }));
    }
    drop(cq);
    assert_eq!(refused, 1);

    // It takes no time at all if it is given none, and ends with the ring.
    ring.submit_and_wait_quiet(Duration::ZERO).unwrap();
    ring.shutdown().unwrap();
    assert!(ring.submit_and_wait_quiet(NAP).is_err());
}
