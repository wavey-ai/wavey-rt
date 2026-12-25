//! Join storms against a listener that also carries established media:
//! handshake work is budgeted per turn (or moved to a worker thread), and
//! every caller is answered in the end.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};
use wavey_rt_core::{DeliveryMode, FecMode, Priority, SessionConfig};
#[cfg(unix)]
use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::{Engine, EngineConfig, HandshakeWorker, Poll, Token, Waiter, Waker};

const ANY: &str = "127.0.0.1:0";
const LISTENER: Token = Token(1);
const WAKER: Token = Token(9);

fn session_cfg() -> SessionConfig {
    SessionConfig {
        latency_us: 20_000,
        fec_mode: FecMode::Off,
        ring_slots: 256,
        delivery_mode: DeliveryMode::Immediate,
        ..SessionConfig::default()
    }
}

/// CPU time consumed so far by the calling thread, in microseconds.
#[cfg(not(unix))]
fn thread_cpu_us() -> u64 {
    // No per-thread CPU clock here: wall time stands in.
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// CPU time consumed so far by the calling thread, in microseconds.
#[cfg(unix)]
fn thread_cpu_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes the timespec it is given.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    assert_eq!(rc, 0);
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1_000
}

struct Storm {
    connected: usize,
    /// Wall time of each listener `service()` call, sorted (microseconds).
    passes_us: Vec<u64>,
    /// CPU time the listener thread spent in each `service()` call, sorted
    /// (microseconds). Unlike wall time it does not grow when the test
    /// machine is oversubscribed, so it is what the tests assert on.
    pass_cpu_us: Vec<u64>,
    /// Most sessions one `service()` call accepted.
    max_accepted_per_turn: u64,
    worst_media_gap: Duration,
    media_sent: u64,
    media_delivered: u64,
    stats: wavey_rt_mio::EngineStats,
}

/// `callers` engines-worth of real post-quantum ClientHellos hit a listener
/// at once, from their own thread with the real 50 ms retry. The listener
/// thread also receives one media unit per turn on an established session.
fn run_storm(callers: usize, cfg: &EngineConfig, worker_threads: usize) -> Storm {
    let mut poll = Poll::new().unwrap();
    let any: SocketAddr = ANY.parse().unwrap();
    let mut lst = Engine::bind_with(poll.registry(), LISTENER, any, cfg).unwrap();
    lst.set_listen_config(session_cfg());
    if worker_threads != 0 {
        let waker = Arc::new(Waker::new(poll.registry(), WAKER).unwrap());
        let worker = HandshakeWorker::spawn(worker_threads, 256).unwrap();
        lst.set_handshake_worker(&worker, waker);
    }
    let mpoll = Poll::new().unwrap();
    let mut media = Engine::bind(mpoll.registry(), Token(2), any, false).unwrap();
    let mid = media.connect(Instant::now(), lst.local_addr(), session_cfg());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !media.is_connected(mid) {
        assert!(Instant::now() < deadline, "media session handshake");
        let now = Instant::now();
        media.service(now).unwrap();
        lst.service(now).unwrap();
        std::thread::sleep(Duration::from_micros(300));
    }
    assert!(lst.pop_accepted().is_some());

    let connected = Arc::new(AtomicUsize::new(0));
    let go = Arc::new(Barrier::new(2));
    let dst = lst.local_addr();
    let caller_thread = {
        let (connected, go) = (connected.clone(), go.clone());
        std::thread::spawn(move || {
            let mut poll = Poll::new().unwrap();
            let mut eng = Engine::bind(poll.registry(), Token(3), any, false).unwrap();
            let mut waiter = Waiter::new(8);
            go.wait();
            let ids: Vec<u32> = (0..callers)
                .map(|_| eng.connect(Instant::now(), dst, session_cfg()))
                .collect();
            let end = Instant::now() + Duration::from_secs(60);
            loop {
                eng.service(Instant::now()).unwrap();
                let n = ids.iter().filter(|&&id| eng.is_connected(id)).count();
                connected.store(n, Ordering::Relaxed);
                if n == callers || Instant::now() > end {
                    break;
                }
                waiter.wait(&mut poll, Some(Duration::from_millis(1))).unwrap();
                eng.observe(&waiter);
            }
        })
    };
    go.wait();

    let mut waiter = Waiter::new(8);
    let unit = [0x33u8; 900];
    let mut out = Storm {
        connected: 0,
        passes_us: Vec::new(),
        pass_cpu_us: Vec::new(),
        max_accepted_per_turn: 0,
        worst_media_gap: Duration::ZERO,
        media_sent: 0,
        media_delivered: 0,
        stats: lst.io_stats(),
    };
    let mut last_delivery = Instant::now();
    let end = Instant::now() + Duration::from_secs(60);
    let mut settle_turns = 0;
    // Run until every caller is connected, then a little longer so the
    // last media units arrive.
    while settle_turns < 50 && Instant::now() < end {
        if connected.load(Ordering::Relaxed) == callers {
            settle_turns += 1;
        } else {
            let now = Instant::now();
            if media
                .send_unit(now, mid, out.media_sent as u32, 0, 1, Priority::Ref, &unit)
                .is_some()
            {
                out.media_sent += 1;
            }
        }
        media.service(Instant::now()).unwrap();
        let before = lst.io_stats().hello_accepted;
        let cpu0 = thread_cpu_us();
        let t = Instant::now();
        lst.service(t).unwrap();
        out.passes_us.push(t.elapsed().as_micros() as u64);
        out.pass_cpu_us.push(thread_cpu_us() - cpu0);
        out.max_accepted_per_turn = out
            .max_accepted_per_turn
            .max(lst.io_stats().hello_accepted - before);
        let now = Instant::now();
        let mut got = 0;
        while lst.recv_any_with(now, |_, _, _| ()).is_some() {
            got += 1;
        }
        if got != 0 {
            out.media_delivered += got;
            out.worst_media_gap = out.worst_media_gap.max(now.duration_since(last_delivery));
            last_delivery = now;
        }
        while lst.pop_accepted().is_some() {}
        let wait = lst
            .next_timeout(Instant::now())
            .unwrap_or(Duration::from_micros(200))
            .min(Duration::from_micros(200));
        waiter.wait(&mut poll, Some(wait)).unwrap();
        lst.observe(&waiter);
    }
    caller_thread.join().unwrap();
    out.connected = connected.load(Ordering::Relaxed);
    out.passes_us.sort_unstable();
    out.pass_cpu_us.sort_unstable();
    out.stats = lst.io_stats();
    out
}

fn report(name: &str, s: &Storm) {
    println!(
        "{name} storm: passes={} wall p50={}us p99={}us max={}us | cpu p50={}us p90={}us p99={}us max={}us | handshake phase max={}us, one handshake max={}us | worst media gap={:?} {:?}",
        s.passes_us.len(),
        pct(&s.passes_us, 0.5),
        pct(&s.passes_us, 0.99),
        pct(&s.passes_us, 1.0),
        pct(&s.pass_cpu_us, 0.5),
        pct(&s.pass_cpu_us, 0.9),
        pct(&s.pass_cpu_us, 0.99),
        pct(&s.pass_cpu_us, 1.0),
        s.stats.hello_slice_max_us,
        s.stats.hello_one_max_us,
        s.worst_media_gap,
        s.stats
    );
}

/// What a storm must not do to established sessions, in quantities the
/// scheduler cannot inflate (the wall-clock and CPU figures `report`
/// prints are charged every preemption of the test machine):
///
/// * no turn sets up more than `handshakes_per_turn` sessions;
/// * no turn starts a handshake once `handshake_budget_us` is spent. The
///   engine reads its clock once after each handshake, so its longest
///   handshake phase is at most the budget plus its longest single
///   handshake, exactly (one microsecond of rounding);
/// * turns are short as a rule: nine in ten use less CPU time than ten
///   budgets (a percentile this low does not move with the tail; in the
///   Linux VM under six CPU hogs it measured 298 to 356 us).
///
/// That established media read in a turn is delivered by that same turn,
/// ahead of the handshake work, is asserted on its own by
/// `media_queued_behind_a_hello_burst_is_delivered_by_the_same_pass`.
fn assert_budget_held(s: &Storm, cfg: &EngineConfig) {
    assert!(s.max_accepted_per_turn <= u64::from(cfg.handshakes_per_turn));
    let (slice, one) = (s.stats.hello_slice_max_us, s.stats.hello_one_max_us);
    assert!(slice > 0 && one > 0, "handshake phases were timed: {:?}", s.stats);
    assert!(
        slice <= u64::from(cfg.handshake_budget_us) + one + 1,
        "longest handshake phase {slice} us exceeds the {} us budget plus one handshake ({one} us)",
        cfg.handshake_budget_us
    );
    let p90 = pct(&s.pass_cpu_us, 0.9);
    assert!(
        p90 < 10 * u64::from(cfg.handshake_budget_us),
        "p90 turn used {p90} us of CPU"
    );
}

fn pct(sorted: &[u64], p: f64) -> u64 {
    sorted[((sorted.len() - 1) as f64 * p) as usize]
}

#[test]
fn hello_storm_is_budgeted_and_every_caller_is_answered() {
    let callers = 2_000;
    let cfg = EngineConfig::default();
    let s = run_storm(callers, &cfg, 0);
    report("budgeted", &s);
    assert_eq!(s.connected, callers, "every legitimate hello is answered");
    // One session per caller plus the media session: no duplicates.
    assert_eq!(s.stats.hello_accepted, callers as u64 + 1);
    assert_eq!(s.stats.hello_pending, 0);
    assert_eq!(s.stats.hello_rejected, 0);
    // The budget held in every turn, and the storm did exceed one turn.
    assert_budget_held(&s, &cfg);
    assert!(s.stats.hello_deferred > 0, "the storm did exceed one turn");
    // Established media kept flowing. (A few units may be lost to the
    // socket buffer the hello burst fills on hosts with a small rmem_max;
    // that is the network's doing.)
    assert!(s.media_delivered * 100 >= s.media_sent * 95, "{} of {}", s.media_delivered, s.media_sent);

    // The same storm without the budget does a whole burst's key exchanges
    // inside single turns.
    let mut open = EngineConfig::default();
    open.handshakes_per_turn = u32::MAX;
    open.handshake_budget_us = u32::MAX;
    let u = run_storm(callers, &open, 0);
    report("unbudgeted", &u);
    assert_eq!(u.connected, callers);
    assert_eq!(u.stats.hello_deferred, 0);
    assert!(u.max_accepted_per_turn > u64::from(cfg.handshakes_per_turn));
}

#[test]
fn handshake_worker_answers_every_caller_off_the_io_thread() {
    let callers = 600;
    let cfg = EngineConfig::default();
    let s = run_storm(callers, &cfg, 2);
    report("worker", &s);
    assert_eq!(s.connected, callers);
    assert_eq!(s.stats.hello_accepted, callers as u64 + 1);
    assert_eq!(s.stats.hello_pending, 0);
    assert!(s.stats.hello_offloaded >= callers as u64 / 2, "{:?}", s.stats);
    assert_budget_held(&s, &cfg);
    assert!(s.media_delivered * 100 >= s.media_sent * 95, "{} of {}", s.media_delivered, s.media_sent);
}

/// The requirement itself, without a clock: an established session's
/// datagram that sits in the socket queue *behind* a burst of ClientHellos
/// is handed to its session and deliverable when the pass that read it
/// returns, and that pass did only its budget of handshake work; the rest
/// of the burst waits for later turns.
#[test]
fn media_queued_behind_a_hello_burst_is_delivered_by_the_same_pass() {
    const BURST: usize = 40;
    const PER_TURN: u32 = 2;
    let poll = Poll::new().unwrap();
    let any: SocketAddr = ANY.parse().unwrap();
    let mut cfg = EngineConfig::default();
    cfg.handshakes_per_turn = PER_TURN;
    // Count budget only, so the numbers below do not depend on timing.
    cfg.handshake_budget_us = u32::MAX;
    let mut lst = Engine::bind_with(poll.registry(), LISTENER, any, &cfg).unwrap();
    lst.set_listen_config(session_cfg());
    let mpoll = Poll::new().unwrap();
    let mut media = Engine::bind(mpoll.registry(), Token(2), any, false).unwrap();
    let mid = media.connect(Instant::now(), lst.local_addr(), session_cfg());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !media.is_connected(mid) {
        assert!(Instant::now() < deadline, "media session handshake");
        let now = Instant::now();
        media.service(now).unwrap();
        lst.service(now).unwrap();
        std::thread::sleep(Duration::from_micros(300));
    }
    let lst_mid = lst.pop_accepted().expect("media session accepted");
    let hellos = capture_hellos(BURST);
    let client = std::net::UdpSocket::bind(ANY).unwrap();
    for round in 0..3u32 {
        // Let the session go quiet, so nothing but this round is queued.
        std::thread::sleep(Duration::from_millis(30));
        media.service(Instant::now()).unwrap();
        lst.service(Instant::now()).unwrap();
        while lst.recv_any_with(Instant::now(), |_, _, _| ()).is_some() {}
        // Loopback queues in send order: first the hellos (new callers in
        // round 0, their retransmits afterwards, mixed with whatever is
        // still waiting), then the media unit.
        for h in &hellos {
            client.send_to(h, lst.local_addr()).unwrap();
        }
        let unit = [0x40 + round as u8; 900];
        let now = Instant::now();
        assert!(media
            .send_unit(now, mid, round, 0, 1, Priority::Ref, &unit)
            .is_some());
        media.service(now).unwrap();
        // On Linux a loopback datagram is queued when the send returns. macOS
        // hands it to another thread: 4 to 10 us later as a rule, 2.5 ms at
        // worst in 200,000 sends on a busy machine.
        if !cfg!(target_os = "linux") {
            std::thread::sleep(Duration::from_millis(20));
        }
        let before = lst.io_stats();
        let rx_before = lst.stats(lst_mid).unwrap().pkts_recv;

        lst.service(Instant::now()).unwrap();

        let st = lst.io_stats();
        assert!(st.recv_packets - before.recv_packets > BURST as u64, "{st:?}");
        // (More than one only if the sender also repeated an earlier unit;
        // a repeat is not delivered again.)
        assert!(lst.stats(lst_mid).unwrap().pkts_recv > rx_before);
        let mut got = Vec::new();
        while lst
            .recv_any_with(Instant::now(), |id, _, data| got.push((id, data.to_vec())))
            .is_some()
        {}
        assert_eq!(got, [(lst_mid, unit.to_vec())], "round {round}: delivered by this pass");
        // This pass did its budget of handshakes and no more.
        let done = st.hello_accepted - before.hello_accepted;
        if round == 0 {
            assert_eq!(done, u64::from(PER_TURN));
            assert_eq!(st.hello_pending, BURST as u64 - done);
            assert_eq!(lst.next_timeout(Instant::now()), Some(Duration::ZERO));
        } else {
            assert!(done <= u64::from(PER_TURN));
        }
    }
    drain_handshakes(&mut lst, u64::from(PER_TURN));
    assert_eq!(lst.io_stats().hello_accepted, BURST as u64 + 1);
}

/// The time budget is checked between handshakes: with a budget of zero
/// every turn starts exactly one, whatever the count limit allows.
#[test]
fn spent_time_budget_admits_one_handshake_per_turn() {
    let poll = Poll::new().unwrap();
    let mut cfg = EngineConfig::default();
    cfg.handshakes_per_turn = u32::MAX;
    cfg.handshake_budget_us = 0;
    let mut lst = Engine::bind_with(poll.registry(), LISTENER, ANY.parse().unwrap(), &cfg).unwrap();
    lst.set_listen_config(session_cfg());
    let hellos = capture_hellos(12);
    let client = std::net::UdpSocket::bind(ANY).unwrap();
    for h in &hellos {
        client.send_to(h, lst.local_addr()).unwrap();
    }
    std::thread::sleep(Duration::from_millis(20));
    for turn in 1..=12u64 {
        lst.service(Instant::now()).unwrap();
        let st = lst.io_stats();
        assert_eq!(st.hello_accepted, turn, "one per turn: {st:?}");
        assert_eq!(st.hello_deferred, turn.min(11));
        assert_eq!(st.hello_pending, 12 - turn);
    }
    let st = lst.io_stats();
    // Each phase was one handshake long: the two maxima are one reading.
    assert_eq!(st.hello_slice_max_us, st.hello_one_max_us);
    assert_ne!(lst.next_timeout(Instant::now()), Some(Duration::ZERO));
}

/// `n` distinct real post-quantum ClientHellos, captured by pointing one
/// caller engine at a plain socket.
fn capture_hellos(n: usize) -> Vec<Vec<u8>> {
    let fake = std::net::UdpSocket::bind(ANY).unwrap();
    fake.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let poll = Poll::new().unwrap();
    let mut caller = Engine::bind(poll.registry(), Token(2), ANY.parse().unwrap(), false).unwrap();
    let mut buf = [0u8; 2048];
    (0..n)
        .map(|_| {
            caller.connect(Instant::now(), fake.local_addr().unwrap(), session_cfg());
            let len = fake.recv(&mut buf).expect("hello leaves inside connect()");
            buf[..len].to_vec()
        })
        .collect()
}

/// Services `lst` until `hello_accepted` stops growing.
fn drain_handshakes(lst: &mut Engine, max_per_turn: u64) {
    std::thread::sleep(Duration::from_millis(20));
    let mut idle = 0;
    while idle < 3 {
        let before = lst.io_stats().hello_accepted;
        lst.service(Instant::now()).unwrap();
        let got = lst.io_stats().hello_accepted - before;
        assert!(got <= max_per_turn, "{got} sessions in one turn");
        idle = if got == 0 && lst.next_timeout(Instant::now()) != Some(Duration::ZERO) {
            idle + 1
        } else {
            0
        };
    }
}

#[test]
fn full_queue_drops_hellos_and_retries_recover() {
    let poll = Poll::new().unwrap();
    let mut cfg = EngineConfig::default();
    cfg.handshake_queue = 16;
    cfg.handshakes_per_turn = 2;
    // Count budget only, so the numbers below do not depend on timing.
    cfg.handshake_budget_us = u32::MAX;
    let mut lst = Engine::bind_with(poll.registry(), LISTENER, ANY.parse().unwrap(), &cfg).unwrap();
    lst.set_listen_config(session_cfg());
    let hellos = capture_hellos(40);
    let client = std::net::UdpSocket::bind(ANY).unwrap();
    let burst = |lst: &Engine| {
        for h in &hellos {
            client.send_to(h, lst.local_addr()).unwrap();
        }
    };
    // First burst: 16 fit in the queue, 24 are dropped.
    burst(&lst);
    std::thread::sleep(Duration::from_millis(20));
    lst.service(Instant::now()).unwrap();
    let st = lst.io_stats();
    assert_eq!(st.recv_packets, 40);
    assert_eq!(st.hello_dropped, 24);
    assert_eq!(st.hello_accepted, 2, "two per turn");
    assert_eq!(st.hello_pending, 14);
    assert_eq!(lst.next_timeout(Instant::now()), Some(Duration::ZERO));
    drain_handshakes(&mut lst, 2);
    assert_eq!(lst.io_stats().hello_accepted, 16);
    // The callers' retries: the 16 are answered from their sessions, the
    // next 16 queue, 8 are dropped again; a third round finishes.
    burst(&lst);
    drain_handshakes(&mut lst, 2);
    assert_eq!(lst.io_stats().hello_accepted, 32);
    assert_eq!(lst.io_stats().hello_dropped, 32);
    burst(&lst);
    drain_handshakes(&mut lst, 2);
    let st = lst.io_stats();
    assert_eq!(st.hello_accepted, 40, "every caller is answered in the end");
    assert_eq!(st.hello_dropped, 32);
    assert_eq!(st.hello_pending, 0);
    let mut sessions = 0;
    while lst.pop_accepted().is_some() {
        sessions += 1;
    }
    assert_eq!(sessions, 40);
    // Every hello of every burst that had a session was answered: 16 + 32.
    client.set_nonblocking(true).unwrap();
    let mut replies = 0;
    let mut buf = [0u8; 2048];
    while client.recv(&mut buf).is_ok() {
        replies += 1;
    }
    assert_eq!(replies, 40 + 16 + 32);
}

#[test]
fn unbudgeted_engine_handles_a_burst_in_one_turn() {
    // The opt-out keeps the old behaviour: everything queued is handled in
    // the turn it arrived in.
    let mut cfg = EngineConfig::default();
    cfg.handshakes_per_turn = u32::MAX;
    cfg.handshake_budget_us = u32::MAX;
    let s = run_storm(64, &cfg, 0);
    assert_eq!(s.connected, 64);
    assert_eq!(s.stats.hello_deferred, 0);
    assert_eq!(s.stats.hello_accepted, 65);
}

/// Several copies of one hello in a single burst: one session, and the
/// copies that arrived while the first was queued are folded into it.
#[test]
fn duplicate_hellos_in_one_burst_create_one_session() {
    let poll = Poll::new().unwrap();
    let any: SocketAddr = ANY.parse().unwrap();
    let mut lst = Engine::bind(poll.registry(), LISTENER, any, false).unwrap();
    lst.set_listen_config(session_cfg());
    // Capture a real hello by pointing a caller at a plain socket.
    let fake = std::net::UdpSocket::bind(ANY).unwrap();
    fake.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let cpoll = Poll::new().unwrap();
    let mut caller = Engine::bind(cpoll.registry(), Token(2), any, false).unwrap();
    caller.connect(Instant::now(), fake.local_addr().unwrap(), session_cfg());
    let mut hello = [0u8; 2048];
    let n = fake.recv(&mut hello).unwrap();
    fake.set_nonblocking(true).unwrap();
    for _ in 0..5 {
        fake.send_to(&hello[..n], lst.local_addr()).unwrap();
    }
    std::thread::sleep(Duration::from_millis(20));
    lst.service(Instant::now()).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert!(lst.pop_accepted().is_some());
    assert!(lst.pop_accepted().is_none());
    assert_eq!(lst.io_stats().hello_accepted, 1);
    let mut replies = 0;
    let mut buf = [0u8; 2048];
    while fake.recv(&mut buf).is_ok() {
        replies += 1;
    }
    assert_eq!(replies, 1, "five copies in one burst, one ServerHello");
    // A later retransmit is still answered, from the session's cache.
    fake.send_to(&hello[..n], lst.local_addr()).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    lst.service(Instant::now()).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert!(fake.recv(&mut buf).is_ok());
    assert_eq!(lst.io_stats().hello_accepted, 1);
}

/// Retransmitted hellos of sessions that already exist are answered from
/// the session's cached reply, with the handshake work after the turn's
/// media: one ServerHello per session and turn however many copies came,
/// at most 64 per turn in all (one batched send), the rest left to the
/// callers' 50 ms retry.
#[test]
fn duplicate_hellos_get_one_reply_per_session_and_a_bounded_number_per_turn() {
    let poll = Poll::new().unwrap();
    let mut lst =
        Engine::bind(poll.registry(), LISTENER, ANY.parse().unwrap(), false).unwrap();
    lst.set_listen_config(session_cfg());
    // 72 callers: more than one turn answers, and few enough that their
    // datagrams fit a default-size socket buffer in one burst.
    const N: usize = 72;
    let hellos = capture_hellos(N);
    let client = std::net::UdpSocket::bind(ANY).unwrap();
    client.set_nonblocking(true).unwrap();
    let dst = lst.local_addr();
    let replies = |client: &std::net::UdpSocket| {
        std::thread::sleep(Duration::from_millis(20));
        let mut ids = Vec::new();
        let mut buf = [0u8; 2048];
        while let Ok(n) = client.recv(&mut buf) {
            assert!(n > 8);
            ids.push(u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]));
        }
        ids
    };
    for h in &hellos {
        client.send_to(h, dst).unwrap();
    }
    drain_handshakes(&mut lst, 8);
    assert_eq!(lst.io_stats().hello_accepted, N as u64);
    // Each ServerHello names its caller: the order of the first answers.
    let order = replies(&client);
    assert_eq!(order.len(), N);

    // Five copies each of three sessions' hellos, read in one pass.
    for _ in 0..5 {
        for h in &hellos[..3] {
            client.send_to(h, dst).unwrap();
        }
    }
    std::thread::sleep(Duration::from_millis(20));
    let before = lst.io_stats();
    lst.service(Instant::now()).unwrap();
    let st = lst.io_stats();
    assert_eq!(st.recv_packets - before.recv_packets, 15);
    let mut got = replies(&client);
    got.sort_unstable();
    let mut want = order[..3].to_vec();
    want.sort_unstable();
    assert_eq!(got, want, "one reply per session, not one per copy");
    assert_eq!(st.hello_reanswered - before.hello_reanswered, 3);
    assert_eq!(st.hello_reply_dropped, 0);
    assert_eq!(st.hello_accepted, N as u64);

    // Every caller retransmits at once: 64 answers in this pass.
    for h in &hellos {
        client.send_to(h, dst).unwrap();
    }
    std::thread::sleep(Duration::from_millis(20));
    let before = lst.io_stats();
    lst.service(Instant::now()).unwrap();
    let st = lst.io_stats();
    assert_eq!(st.recv_packets - before.recv_packets, N as u64);
    assert_eq!(st.hello_reanswered - before.hello_reanswered, 64);
    assert_eq!(st.hello_reply_dropped - before.hello_reply_dropped, N as u64 - 64);
    assert_eq!(st.send_packets - before.send_packets, 64);
    if cfg!(any(target_os = "linux", target_os = "android")) {
        // On io_uring (`WAVEY_RT_ENGINE_IO=uring`): the enters that read
        // the hellos (a burst comes in portions of 32 or more) and one
        // that submits all the answers.
        let calls = (
            st.send_syscalls - before.send_syscalls,
            st.uring_enters - before.uring_enters,
        );
        assert!(
            calls == (1, 0) || (calls.0 == 0 && (2..=N as u64 / 32 + 3).contains(&calls.1)),
            "one batched send: {calls:?}"
        );
    }
    assert_eq!(replies(&client), order[..64], "the first 64 to arrive, in order");
    // Nothing is owed after the pass; the others retry and are answered.
    assert_ne!(lst.next_timeout(Instant::now()), Some(Duration::ZERO));
    for h in &hellos[64..] {
        client.send_to(h, dst).unwrap();
    }
    std::thread::sleep(Duration::from_millis(20));
    lst.service(Instant::now()).unwrap();
    assert_eq!(replies(&client), order[64..]);
    assert_eq!(lst.io_stats().hello_accepted, N as u64, "no session was made twice");
}

/// A turn that accepts more sessions than the outbox holds sends its
/// ServerHellos in batches, not one system call each.
#[test]
fn accept_burst_sends_its_replies_in_batches() {
    let poll = Poll::new().unwrap();
    let mut cfg = EngineConfig::default();
    cfg.handshakes_per_turn = u32::MAX;
    cfg.handshake_budget_us = u32::MAX;
    let mut lst = Engine::bind_with(poll.registry(), LISTENER, ANY.parse().unwrap(), &cfg).unwrap();
    lst.set_listen_config(session_cfg());
    let hellos = capture_hellos(80);
    let client = std::net::UdpSocket::bind(ANY).unwrap();
    for h in &hellos {
        client.send_to(h, lst.local_addr()).unwrap();
    }
    std::thread::sleep(Duration::from_millis(20));
    lst.service(Instant::now()).unwrap();
    let st = lst.io_stats();
    assert_eq!(st.hello_accepted, 80);
    assert_eq!(st.send_packets, 80);
    if cfg!(any(target_os = "linux", target_os = "android")) {
        // sendmmsg takes 64 + 16; the ring reads the hellos with one or
        // two enters (a burst comes in portions) and sends all 80 answers
        // with one more.
        assert!(
            st.send_syscalls == 2 || (st.send_syscalls == 0 && st.uring_enters <= 4),
            "{st:?}"
        );
    }
    std::thread::sleep(Duration::from_millis(20));
    client.set_nonblocking(true).unwrap();
    let mut replies = 0;
    while client.recv(&mut [0u8; 2048]).is_ok() {
        replies += 1;
    }
    assert_eq!(replies, 80);
}
