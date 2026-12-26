//! Engine datapath tests over real loopback UDP sockets.

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use wavey_rt_core::{
    crypto::AEAD_TAG_LEN, wire::MEDIA_HDR_LEN, FecMode, Priority, SessionConfig, DEFAULT_MTU_PAYLOAD,
};
#[cfg(target_os = "linux")]
use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::{
    Engine, EngineConfig, EngineStats, Events, Interest, IoBackend, Poll, Token, Waiter, Waker,
};

const ANY: &str = "127.0.0.1:0";

fn session_cfg() -> SessionConfig {
    SessionConfig {
        latency_us: 20_000,
        fec_mode: FecMode::Off,
        ..SessionConfig::default()
    }
}

struct Pair {
    poll: Poll,
    events: Events,
    tx: Engine,
    rx: Engine,
    tx_id: u32,
    rx_id: u32,
}

/// A caller engine and a listener engine joined by the real 1-RTT handshake.
fn connected_pair(tx_cfg: &EngineConfig, rx_cfg: &EngineConfig) -> Pair {
    let mut poll = Poll::new().unwrap();
    let mut events = Events::with_capacity(64);
    let any: SocketAddr = ANY.parse().unwrap();
    let mut rx = Engine::bind_with(poll.registry(), Token(1), any, rx_cfg).unwrap();
    let mut tx = Engine::bind_with(poll.registry(), Token(2), any, tx_cfg).unwrap();
    rx.set_listen_config(session_cfg());
    let tx_id = tx.connect(Instant::now(), rx.local_addr(), session_cfg());
    let mut rx_id = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(tx.is_connected(tx_id) && rx_id.is_some()) {
        assert!(Instant::now() < deadline, "handshake timed out");
        let now = Instant::now();
        rx.service(now).unwrap();
        tx.service(now).unwrap();
        rx_id = rx_id.or_else(|| rx.pop_accepted());
        let _ = poll.poll(&mut events, Some(Duration::from_millis(1)));
    }
    Pair {
        poll,
        events,
        tx,
        rx,
        tx_id,
        rx_id: rx_id.unwrap(),
    }
}

/// Sends `frames` frames of `frame_len` patterned bytes and returns the
/// bytes delivered, checking every byte against the pattern.
fn pump_frames(p: &mut Pair, frames: u32, frame_len: usize) -> usize {
    let payload: Vec<u8> = (0..frame_len).map(|i| (i * 31 + 7) as u8).collect();
    let mut want_frags = 0usize;
    for fid in 0..frames {
        want_frags +=
            p.tx.send_frame(Instant::now(), p.tx_id, fid, Priority::Ref, &payload)
                .expect("frame queued");
    }
    let (mut frags, mut bytes) = (0usize, 0usize);
    let deadline = Instant::now() + Duration::from_secs(5);
    let rx_id = p.rx_id;
    while frags < want_frags {
        assert!(
            Instant::now() < deadline,
            "delivered {frags} of {want_frags} fragments"
        );
        let now = Instant::now();
        p.tx.service(now).unwrap();
        p.rx.service(now).unwrap();
        while let Some(n) = p.rx.recv_packet_with(now, rx_id, |meta, data| {
            let off = meta.frag_idx as usize * 1316;
            assert_eq!(
                data,
                &payload[off..off + data.len()],
                "frame {} frag {}",
                meta.frame_id,
                meta.frag_idx
            );
            data.len()
        }) {
            frags += 1;
            bytes += n;
        }
        let _ = p.poll.poll(&mut p.events, Some(Duration::from_millis(1)));
    }
    bytes
}

#[test]
fn gso_trains_deliver_identical_bytes_with_fewer_messages() {
    let mut on = connected_pair(&EngineConfig::default(), &EngineConfig::default());
    let bytes = pump_frames(&mut on, 12, 40_000);
    assert_eq!(bytes, 12 * 40_000);
    let st = on.tx.io_stats();
    assert!(st.send_packets >= 12 * 31);
    assert_eq!(st.gso_rejects, 0);
    if cfg!(target_os = "linux") {
        assert!(st.gso_active, "Linux 4.18+ has UDP_SEGMENT");
        assert!(st.gso_trains > 0, "{st:?}");
        // A 31-fragment frame leaves in a handful of trains.
        assert!(st.gso_segments * 2 > st.send_packets, "{st:?}");
        assert!(st.gso_segments >= st.gso_trains * 2);
    } else {
        assert!(!st.gso_active);
        assert_eq!(st.gso_trains, 0);
    }
}

#[test]
fn gso_opt_out_sends_plain_datagrams() {
    let mut cfg = EngineConfig::default();
    cfg.gso = false;
    let mut off = connected_pair(&cfg, &EngineConfig::default());
    assert_eq!(pump_frames(&mut off, 12, 40_000), 12 * 40_000);
    let st = off.tx.io_stats();
    assert!(!st.gso_active);
    assert_eq!(st.gso_trains, 0);
    assert_eq!(st.gso_segments, 0);
    // Run-time switch back on (a no-op where the kernel has no UDP_SEGMENT).
    off.tx.set_gso(true);
    assert_eq!(pump_frames(&mut off, 4, 40_000), 4 * 40_000);
    assert_eq!(
        off.tx.io_stats().gso_active,
        cfg!(target_os = "linux"),
        "set_gso(true) follows kernel support"
    );
}

/// `EngineConfig::max_train_bytes` holds on every back end, can be changed
/// while the engine runs, and changes nothing about what arrives.
#[test]
fn no_train_is_longer_than_the_engine_may_make_it() {
    // A frame of 30 full datagrams and a shorter one.
    const FRAME: usize = 30 * DEFAULT_MTU_PAYLOAD + 200;
    const FULL: u32 = (MEDIA_HDR_LEN + DEFAULT_MTU_PAYLOAD + AEAD_TAG_LEN) as u32;
    for io in [IoBackend::Epoll, IoBackend::Uring] {
        let mut cfg = EngineConfig::default();
        assert_eq!(cfg.max_train_bytes, 0, "off by default");
        cfg.io = io;
        // Three full datagrams to the byte: not the last one of a frame too,
        // which is shorter and could end their train.
        cfg.max_train_bytes = 3 * FULL;
        let any: SocketAddr = ANY.parse().unwrap();
        if let Err(e) = Engine::open(any, &cfg) {
            assert_eq!((io, e.kind()), (IoBackend::Uring, ErrorKind::Unsupported));
            eprintln!("SKIP: {e}");
            continue;
        }
        let mut p = connected_pair(&cfg, &EngineConfig::default());
        let trains = |p: &mut Pair| {
            let before = p.tx.io_stats();
            assert_eq!(pump_frames(p, 4, FRAME), 4 * FRAME);
            let after = p.tx.io_stats();
            let sent = after.send_packets - before.send_packets;
            assert!(sent >= 4 * 31, "{sent} datagrams");
            let trains = after.gso_trains - before.gso_trains;
            (trains, after.gso_segments - before.gso_segments)
        };
        let (short, in_them) = trains(&mut p);
        if !cfg!(target_os = "linux") {
            assert_eq!(short, 0);
            continue;
        }
        assert!(in_them <= 3 * short, "{io:?}: {in_them} in {short}");
        assert!(2 * in_them > 5 * short, "{io:?}: {in_them} in {short}: three fit");
        // (The last one of a frame goes alone, and so does what the pacer lets
        // go alone.)
        assert!(in_them >= 4 * 20, "{io:?}: {in_them} in trains");
        // As long as the kernel takes them, which is a whole frame here.
        p.tx.set_max_train_bytes(0);
        let (long, in_them) = trains(&mut p);
        assert!(in_them > 10 * long, "{io:?}: {in_them} in {long}");
        // Less than any datagram: each goes alone.
        p.tx.set_max_train_bytes(1);
        assert_eq!(trains(&mut p), (0, 0), "{io:?}");
    }
}

const RX_TOKEN: Token = Token(1);
const TX_TOKEN: Token = Token(2);
/// Linux batches with recvmmsg/sendmmsg; elsewhere it is one call per datagram.
const BATCHED: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// True when `eng` runs on io_uring (`WAVEY_RT_ENGINE_IO=uring`): it then
/// makes no receive or send calls, and its system calls are counted in
/// `uring_enters` (one enter submits the sends and reads the datagrams).
fn on_ring(eng: &Engine) -> bool {
    eng.io_backend() == IoBackend::Uring
}

fn delta(after: EngineStats, before: EngineStats) -> (u64, u64, u64, u64) {
    (
        after.recv_syscalls - before.recv_syscalls,
        after.recv_packets - before.recv_packets,
        after.send_syscalls - before.send_syscalls,
        after.send_packets - before.send_packets,
    )
}

/// Runs both engines off one `Waiter` until neither has anything to read
/// or send, leaving both sockets drained and both engines gated.
fn settle(p: &mut Pair, waiter: &mut Waiter) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut quiet = 0;
    while quiet < 3 {
        assert!(Instant::now() < deadline, "engines never went quiet");
        let n = waiter.wait(&mut p.poll, Some(Duration::from_millis(15))).unwrap();
        p.tx.observe(waiter);
        p.rx.observe(waiter);
        let (a, b) = (p.tx.io_stats(), p.rx.io_stats());
        let now = Instant::now();
        p.tx.service(now).unwrap();
        p.rx.service(now).unwrap();
        while p.rx.recv_any_with(now, |_, _, _| ()).is_some() {}
        while p.tx.recv_any_with(now, |_, _, _| ()).is_some() {}
        let sent = p.tx.io_stats().send_packets - a.send_packets + p.rx.io_stats().send_packets
            - b.send_packets;
        quiet = if n == 0 && sent == 0 { quiet + 1 } else { 0 };
    }
}

#[test]
fn syscall_budget_for_idle_receive_and_send_turns() {
    let mut p = connected_pair(&EngineConfig::default(), &EngineConfig::default());
    let mut waiter = Waiter::new(16);
    settle(&mut p, &mut waiter);

    // Idle wake: the wait times out, nothing is readable, nothing is due.
    let w0 = waiter.stats();
    let n = waiter.wait(&mut p.poll, Some(Duration::from_micros(300))).unwrap();
    assert_eq!(n, 0);
    let w1 = waiter.stats();
    assert_eq!(w1.waits - w0.waits, 1);
    assert_eq!(w1.timeouts - w0.timeouts, 1);
    assert_eq!(w1.syscalls - w0.syscalls, 1, "one wait is one system call");
    for eng in [&mut p.rx, &mut p.tx] {
        eng.observe(&waiter);
        let before = eng.io_stats();
        eng.service(Instant::now()).unwrap();
        let (recv_calls, recv_pkts, send_calls, send_pkts) = delta(eng.io_stats(), before);
        assert_eq!(eng.io_stats().turns - before.turns, 1);
        assert_eq!(recv_calls, 0, "no receive call when the socket is not readable");
        assert_eq!(recv_pkts, 0);
        assert_eq!((send_calls, send_pkts), (0, 0), "nothing due, nothing sent");
        assert_eq!(
            eng.io_stats().uring_enters - before.uring_enters,
            0,
            "an idle turn makes no system call on the ring either"
        );
    }

    // Send-only turn: one frame of a dozen fragments leaves in one sendmmsg.
    let payload = vec![0xA5u8; 15_000];
    let frags =
        p.tx.send_frame(Instant::now(), p.tx_id, 1, Priority::Ref, &payload)
            .unwrap() as u64;
    assert!((10..=20).contains(&frags));
    let before = p.tx.io_stats();
    p.tx.service(Instant::now()).unwrap();
    let (recv_calls, _, send_calls, send_pkts) = delta(p.tx.io_stats(), before);
    assert_eq!(recv_calls, 0, "send-only turn must not touch the receive path");
    assert_eq!(send_pkts, frags);
    if on_ring(&p.tx) {
        let enters = p.tx.io_stats().uring_enters - before.uring_enters;
        assert_eq!((send_calls, enters), (0, 1), "one enter for the frame");
    } else {
        assert_eq!(send_calls, if BATCHED { 1 } else { frags });
    }

    // Receive-only turn: one wait, one receive call for the whole burst.
    let w0 = waiter.stats();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        assert!(Instant::now() < deadline, "rx socket never became readable");
        waiter.wait(&mut p.poll, Some(Duration::from_millis(50))).unwrap();
        if waiter.fired(RX_TOKEN) {
            break;
        }
    }
    let w1 = waiter.stats();
    assert_eq!(w1.syscalls - w0.syscalls, w1.waits - w0.waits);
    assert!(!waiter.fired(TX_TOKEN));
    // Give the loopback path time to queue the whole burst.
    std::thread::sleep(Duration::from_millis(20));
    p.rx.observe(&waiter);
    let before = p.rx.io_stats();
    p.rx.service(Instant::now()).unwrap();
    let (recv_calls, recv_pkts, send_calls, send_pkts) = delta(p.rx.io_stats(), before);
    assert_eq!(recv_pkts, frags);
    if on_ring(&p.rx) {
        // One enter reads the burst; feedback, if any is due in this turn,
        // costs one more.
        let enters = p.rx.io_stats().uring_enters - before.uring_enters;
        assert_eq!((recv_calls, send_calls), (0, 0));
        assert_eq!(enters, 1 + u64::from(send_pkts != 0), "{send_pkts} packets sent");
    } else {
        assert_eq!(recv_calls, if BATCHED { 1 } else { frags + 1 });
        // Feedback, if any is due in this turn, costs at most one more call.
        assert!(send_calls <= 1, "{send_calls} send calls for {send_pkts} packets");
        assert_eq!(send_calls == 0, send_pkts == 0);
    }

    // With nothing new the next turn makes no receive call at all. (If this
    // thread did not run for a while a report is due by now: one datagram.)
    assert_eq!(waiter.wait(&mut p.poll, Some(Duration::ZERO)).unwrap_or(0) * 0, 0);
    p.rx.observe(&waiter);
    let fired = waiter.fired(RX_TOKEN);
    let before = p.rx.io_stats();
    p.rx.service(Instant::now()).unwrap();
    let (recv_calls, recv_pkts, send_calls, send_pkts) = delta(p.rx.io_stats(), before);
    assert_eq!(recv_pkts, 0);
    assert!(recv_calls <= u64::from(fired));
    assert!(send_pkts <= 1, "{send_pkts} packets sent");
    let enters = p.rx.io_stats().uring_enters - before.uring_enters;
    let calls = if on_ring(&p.rx) { (0, send_pkts) } else { (send_pkts, 0) };
    assert_eq!((send_calls, enters), calls, "a call for a report and none without");
}

#[test]
fn receive_repeats_only_while_batches_come_back_full() {
    let mut poll = Poll::new().unwrap();
    let mut eng = Engine::bind(poll.registry(), RX_TOKEN, ANY.parse().unwrap(), false).unwrap();
    let mut waiter = Waiter::new(8);
    let src = std::net::UdpSocket::bind(ANY).unwrap();
    // Strays (unknown connection): read, looked up in O(1), dropped.
    let mut stray = [0u8; 32];
    stray[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
    for (burst, calls) in [(150u64, 3u64), (128, 3), (10, 1), (64, 2)] {
        for _ in 0..burst {
            src.send_to(&stray, eng.local_addr()).unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
        waiter.wait(&mut poll, Some(Duration::from_millis(200))).unwrap();
        assert!(waiter.fired(RX_TOKEN));
        eng.observe(&waiter);
        let before = eng.io_stats();
        eng.service(Instant::now()).unwrap();
        let (recv_calls, recv_pkts, send_calls, _) = delta(eng.io_stats(), before);
        assert_eq!(recv_pkts, burst);
        if on_ring(&eng) {
            // The kernel hands a burst over in portions of up to 33
            // datagrams, one enter each (Linux 6.8) or all in one enter
            // (7.3), and the last enter finds nothing.
            let enters = eng.io_stats().uring_enters - before.uring_enters;
            assert_eq!(recv_calls, 0);
            assert!((1..=burst / 32 + 2).contains(&enters), "{enters} enters for {burst}");
        } else {
            assert_eq!(recv_calls, if BATCHED { calls } else { burst + 1 });
        }
        assert_eq!(send_calls, 0);
        assert!(eng.next_timeout(Instant::now()).is_none());
    }
    // Gating off again: every service call reads the socket.
    eng.set_rx_gating(false);
    let before = eng.io_stats();
    eng.service(Instant::now()).unwrap();
    // (The ring is never gated: a flag in shared memory tells it whether the
    // kernel holds anything. Linux 7.3 leaves that flag set after a long
    // burst, which costs one enter that finds nothing.)
    let ring = u64::from(on_ring(&eng));
    assert_eq!(eng.io_stats().recv_syscalls - before.recv_syscalls, 1 - ring);
    assert!(eng.io_stats().uring_enters - before.uring_enters <= ring);
    // Either way the caller is not told to come straight back.
    assert!(eng.next_timeout(Instant::now()).is_none());
}

#[test]
fn waiter_reports_tokens_with_one_syscall_per_wait() {
    let mut poll = Poll::new().unwrap();
    let waker = Waker::new(poll.registry(), Token(5)).unwrap();
    let sock = UdpSocket::bind(ANY).unwrap();
    sock.set_nonblocking(true).unwrap();
    poll.registry()
        .register(&sock, Token(0x7777), Interest::READABLE)
        .unwrap();
    let mut waiter = Waiter::new(8);
    assert_eq!(waiter.wait(&mut poll, Some(Duration::ZERO)).unwrap(), 0);
    assert_eq!(waiter.iter().count(), 0);

    waker.wake().unwrap();
    assert_eq!(waiter.wait(&mut poll, Some(Duration::from_secs(1))).unwrap(), 1);
    assert!(waiter.fired(Token(5)) && !waiter.fired(Token(0x7777)));

    let src = std::net::UdpSocket::bind(ANY).unwrap();
    src.send_to(b"x", sock.local_addr().unwrap()).unwrap();
    assert_eq!(waiter.wait(&mut poll, Some(Duration::from_secs(1))).unwrap(), 1);
    let ev: Vec<_> = waiter.iter().collect();
    assert_eq!(ev[0].token, Token(0x7777));
    assert!(ev[0].readable && !ev[0].writable);
    // (The portable poller would go on reporting it.)
    sock.recv(&mut [0; 4]).unwrap();

    // Sub-millisecond deadlines are honoured (`Poll::poll` rounds up to 1 ms).
    let mut fastest = Duration::MAX;
    for _ in 0..20 {
        let t = Instant::now();
        let n = waiter.wait(&mut poll, Some(Duration::from_micros(200)));
        assert_eq!(n.unwrap(), 0);
        fastest = fastest.min(t.elapsed());
    }
    assert!(fastest >= Duration::from_micros(200), "{fastest:?}");
    if cfg!(target_os = "linux") {
        assert!(fastest < Duration::from_micros(900), "{fastest:?}");
    }
    let st = waiter.stats();
    assert_eq!(st.waits, 23);
    assert_eq!(st.timeouts, 21);
    assert_eq!(st.syscalls, st.waits, "one system call per wait");
}

#[test]
fn gated_loop_reads_every_datagram() {
    let mut p = connected_pair(&EngineConfig::default(), &EngineConfig::default());
    let mut waiter = Waiter::new(16);
    let payload: Vec<u8> = (0..60_000).map(|i| (i * 7 + 3) as u8).collect();
    let (mut want, mut got, mut late) = (0u64, 0u64, 0u64);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut fid = 0u32;
    // A fragment that arrives after its 20 ms playout deadline (the test
    // thread was descheduled) is dropped by the protocol, not by the engine.
    while got + late < want || fid < 40 {
        assert!(
            Instant::now() < deadline,
            "delivered {got} + late {late} of {want}: tx {:?} rx {:?}",
            p.tx.io_stats(),
            p.rx.io_stats(),
        );
        let now = Instant::now();
        if fid < 40 {
            want += p.tx.send_frame(now, p.tx_id, fid, Priority::Ref, &payload).unwrap() as u64;
            fid += 1;
        }
        p.tx.service(now).unwrap();
        p.rx.service(now).unwrap();
        while p.rx.recv_any_with(now, |_, _, _| ()).is_some() {
            got += 1;
        }
        late = p.rx.stats(p.rx_id).unwrap().pkts_dropped;
        let now = Instant::now();
        let wait = [p.tx.next_timeout(now), p.rx.next_timeout(now)]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(Duration::from_millis(5))
            .min(Duration::from_millis(5));
        waiter.wait(&mut p.poll, Some(wait)).unwrap();
        p.tx.observe(&waiter);
        p.rx.observe(&waiter);
    }
    settle(&mut p, &mut waiter);
    let (tx, rx) = (p.tx.io_stats(), p.rx.io_stats());
    assert_eq!(rx.recv_packets, tx.send_packets, "media left unread");
    assert_eq!(tx.recv_packets, rx.send_packets, "feedback left unread");
    // Gating: a receive call needs a readable event. Where one call reads
    // one datagram, a datagram costs the call that reads it, the call that
    // finds the queue empty after it, and at most one more empty call for
    // an edge that fired while the datagram was already being read.
    assert!(tx.recv_syscalls <= 3 * tx.recv_packets + 2, "{tx:?}");
    if BATCHED {
        assert!(tx.recv_syscalls < tx.turns / 2, "{tx:?}");
    }
    // Ungated reads find nothing the gated loop missed.
    for eng in [&mut p.tx, &mut p.rx] {
        let before = eng.io_stats().recv_packets;
        eng.set_rx_gating(false);
        eng.service(Instant::now()).unwrap();
        assert_eq!(eng.io_stats().recv_packets, before);
    }
}

fn listener(poll: &Poll) -> Engine {
    let mut eng = Engine::bind(poll.registry(), RX_TOKEN, ANY.parse().unwrap(), false).unwrap();
    eng.set_listen_config(session_cfg());
    eng
}

/// A real post-quantum ClientHello, captured from a caller engine that was
/// pointed at a plain socket.
fn captured_hello() -> Vec<u8> {
    let fake = std::net::UdpSocket::bind(ANY).unwrap();
    fake.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let poll = Poll::new().unwrap();
    let mut caller = Engine::bind(poll.registry(), TX_TOKEN, ANY.parse().unwrap(), false).unwrap();
    caller.connect(Instant::now(), fake.local_addr().unwrap(), session_cfg());
    let mut buf = [0u8; 2048];
    let n = fake.recv(&mut buf).expect("the first hello leaves inside connect()");
    buf[..n].to_vec()
}

fn recv_all(sock: &std::net::UdpSocket) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];
    sock.set_nonblocking(true).unwrap();
    while let Ok(n) = sock.recv(&mut buf) {
        out.push(buf[..n].to_vec());
    }
    out
}

fn service_for(eng: &mut Engine, ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        eng.service(Instant::now()).unwrap();
        std::thread::sleep(Duration::from_micros(500));
    }
}

#[test]
fn lookups_resolve_feistel_and_override_ids_and_miss_after_removal() {
    let poll = Poll::new().unwrap();
    let mut eng = Engine::bind(poll.registry(), RX_TOKEN, ANY.parse().unwrap(), false).unwrap();
    let peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let auto: Vec<u32> = (0..300)
        .map(|_| eng.add_session(peer, session_cfg(), None))
        .collect();
    let fixed = eng.add_session(peer, session_cfg(), Some(0x0BAD_CAFE));
    assert_eq!(fixed, 0x0BAD_CAFE);
    assert!(auto.iter().all(|&id| eng.is_connected(id)));
    assert!(eng.is_connected(fixed));
    assert!(eng.stats(fixed).is_some());
    // Unknown ids miss, with and without overrides present.
    for id in [0u32, 1, 0x0BAD_CAFF, 0x7FFF_FFFF, u32::MAX] {
        if !auto.contains(&id) {
            assert!(!eng.is_connected(id), "{id:#x}");
        }
    }
    // Two sessions given one id: the lowest slot answers, then the other.
    let twin_a = eng.add_session(peer, session_cfg(), Some(0x0D0D_0D0D));
    let twin_b = eng.add_session(peer, session_cfg(), Some(0x0D0D_0D0D));
    assert_eq!(twin_a, twin_b);
    assert!(eng.remove_session(twin_a));
    assert!(eng.is_connected(twin_b), "the second twin takes over");
    assert!(eng.remove_session(twin_b));
    assert!(!eng.is_connected(twin_b));
    assert!(!eng.remove_session(twin_b));
    // Removed ids miss; the recycled slot gets a fresh id.
    assert!(eng.remove_session(fixed));
    assert!(!eng.is_connected(fixed));
    assert!(eng.remove_session(auto[7]));
    assert!(!eng.is_connected(auto[7]));
    let again = eng.add_session(peer, session_cfg(), None);
    assert_ne!(again, auto[7]);
    assert!(eng.is_connected(again) && !eng.is_connected(auto[7]));
    // An override equal to a live automatic id never shadows it.
    assert!(eng.is_connected(auto[3]));
}

#[test]
fn retransmitted_hello_is_answered_once_accepted_and_again_after_removal() {
    let poll = Poll::new().unwrap();
    let mut eng = listener(&poll);
    // Unrelated sessions, some sharing one (peer, peer id) key.
    let other: SocketAddr = "127.0.0.1:9".parse().unwrap();
    for k in 0..200u32 {
        let mut cfg = session_cfg();
        cfg.peer_conn_id = 1 + k % 50;
        eng.add_session(other, cfg, None);
    }
    let hello = captured_hello();
    let client = std::net::UdpSocket::bind(ANY).unwrap();
    for _ in 0..5 {
        client.send_to(&hello, eng.local_addr()).unwrap();
        service_for(&mut eng, 10);
    }
    let first = eng.pop_accepted().expect("accepted");
    assert!(eng.pop_accepted().is_none(), "five hellos, one session");
    let replies = recv_all(&client);
    assert_eq!(replies.len(), 5, "every hello is answered");
    assert!(replies.iter().all(|r| r == &replies[0]), "idempotent ServerHello");

    // After removal the same hello is a new session with a new id.
    assert!(eng.remove_session(first));
    client.send_to(&hello, eng.local_addr()).unwrap();
    service_for(&mut eng, 10);
    let second = eng.pop_accepted().expect("accepted again");
    assert_ne!(first, second);
    assert!(eng.is_connected(second) && !eng.is_connected(first));
    let reply = recv_all(&client);
    assert_eq!(reply.len(), 1);
    assert_ne!(reply[0], replies[0], "fresh keys for the new session");
}

#[test]
fn single_listener_accepts_one_upstream_until_it_is_removed() {
    let poll = Poll::new().unwrap();
    let mut eng = Engine::bind(poll.registry(), RX_TOKEN, ANY.parse().unwrap(), false).unwrap();
    eng.set_single_listener(session_cfg());
    let (a, b) = (captured_hello(), captured_hello());
    let ca = std::net::UdpSocket::bind(ANY).unwrap();
    let cb = std::net::UdpSocket::bind(ANY).unwrap();
    // On a clock of its own: 100 ms after an upstream that has not shown yet
    // that it holds the keys, the place is open to others.
    let mut clock = Instant::now();
    let mut serve = |eng: &mut Engine| {
        for _ in 0..20 {
            clock += Duration::from_micros(500);
            eng.service(clock).unwrap();
            std::thread::sleep(Duration::from_micros(500));
        }
    };
    ca.send_to(&a, eng.local_addr()).unwrap();
    serve(&mut eng);
    cb.send_to(&b, eng.local_addr()).unwrap();
    ca.send_to(&a, eng.local_addr()).unwrap();
    serve(&mut eng);
    let first = eng.pop_accepted().expect("first upstream");
    assert!(eng.pop_accepted().is_none());
    assert_eq!(recv_all(&ca).len(), 2, "the upstream's retransmit is answered");
    assert_eq!(recv_all(&cb).len(), 0, "a second upstream is ignored");
    assert!(eng.remove_session(first));
    cb.send_to(&b, eng.local_addr()).unwrap();
    serve(&mut eng);
    assert!(eng.pop_accepted().is_some(), "replacement after removal");
    assert_eq!(recv_all(&cb).len(), 1);
}

/// The listener's view of a caller moves to a new source address (NAT
/// rebinding). A hello retransmitted from the new address must find the
/// existing session, not create a second one.
///
/// What it is answered with depends on the handshake. A pre-shared-key
/// session rebuilds its signed ServerHello whenever asked. A post-quantum
/// session keeps its ServerHello (with the ML-KEM ciphertext) only until
/// the caller has sent a packet that verified under the session keys; the
/// media that moved the path is such a packet, so the stale hello finds the
/// session and is owed nothing.
#[test]
fn hello_after_path_migration_finds_the_session() {
    hello_after_path_migration(false);
}

#[test]
fn hello_after_path_migration_is_answered_on_a_pre_shared_key_session() {
    hello_after_path_migration(true);
}

fn hello_after_path_migration(pre_shared: bool) {
    let mut poll = Poll::new().unwrap();
    let mut events = Events::with_capacity(16);
    let (k1, k2) = ([0x11u8; 32], [0x22u8; 32]);
    let side = |tx, rx| {
        let mut cfg = session_cfg();
        if pre_shared {
            cfg.crypto = Some(wavey_rt_core::SessionCrypto::from_keys(tx, rx));
        }
        cfg
    };
    let mut lst = Engine::bind(poll.registry(), RX_TOKEN, ANY.parse().unwrap(), false).unwrap();
    lst.set_listen_config(side(k2, k1));
    let mut caller = Engine::bind(poll.registry(), TX_TOKEN, ANY.parse().unwrap(), false).unwrap();
    // The caller talks to `near`; a relay re-sends its datagrams to the
    // listener from `far_a`, later from `far_b`, and carries replies back.
    let near = std::net::UdpSocket::bind(ANY).unwrap();
    let far_a = std::net::UdpSocket::bind(ANY).unwrap();
    let far_b = std::net::UdpSocket::bind(ANY).unwrap();
    for s in [&near, &far_a, &far_b] {
        s.set_nonblocking(true).unwrap();
    }
    let lst_addr = lst.local_addr();
    let caller_addr = caller.local_addr();
    let mut hello = Vec::new();
    let mut buf = [0u8; 2048];
    let mut relay = |use_b: bool, hello: &mut Vec<u8>| {
        while let Ok(n) = near.recv(&mut buf) {
            if hello.is_empty() {
                *hello = buf[..n].to_vec();
            }
            let out = if use_b { &far_b } else { &far_a };
            out.send_to(&buf[..n], lst_addr).unwrap();
        }
        for back in [&far_a, &far_b] {
            while let Ok(n) = back.recv(&mut buf) {
                near.send_to(&buf[..n], caller_addr).unwrap();
            }
        }
    };
    let id = caller.connect(Instant::now(), near.local_addr().unwrap(), side(k1, k2));
    let mut accepted = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(caller.is_connected(id) && accepted.is_some()) {
        assert!(Instant::now() < deadline, "handshake through the relay");
        let now = Instant::now();
        caller.service(now).unwrap();
        relay(false, &mut hello);
        lst.service(now).unwrap();
        accepted = accepted.or_else(|| lst.pop_accepted());
        let _ = poll.poll(&mut events, Some(Duration::from_millis(1)));
    }
    let accepted = accepted.unwrap();
    assert!(lst.is_encrypted(accepted));

    // Media now reaches the listener from far_b: path 0 migrates.
    let payload = vec![0x42u8; 4_000];
    let mut got = 0usize;
    let mut fid = 0u32;
    let deadline = Instant::now() + Duration::from_secs(5);
    while got < 8 {
        assert!(Instant::now() < deadline, "media through the new path");
        let now = Instant::now();
        if fid < 4 {
            caller.send_frame(now, id, fid, Priority::Ref, &payload).unwrap();
            fid += 1;
        }
        caller.service(now).unwrap();
        relay(true, &mut hello);
        lst.service(now).unwrap();
        while lst.recv_any_with(now, |_, _, _| ()).is_some() {
            got += 1;
        }
        let _ = poll.poll(&mut events, Some(Duration::from_millis(1)));
    }

    // The retransmitted hello arrives from the new address. (On a busy machine
    // the caller has sent its own again, before it was connected.)
    recv_all(&far_b);
    let before = lst.io_stats().hello_reanswered;
    far_b.send_to(&hello, lst_addr).unwrap();
    service_for(&mut lst, 10);
    assert!(lst.pop_accepted().is_none(), "no duplicate session after rebinding");
    let replies = recv_all(&far_b);
    // Version and packet type sit in the top five bits of the first byte.
    let hellos = replies
        .iter()
        .filter(|r| r.first().is_some_and(|b| b >> 3 == hello[0] >> 3))
        .count();
    if pre_shared {
        assert_eq!(
            lst.io_stats().hello_reanswered - before,
            1,
            "the existing session's ServerHello is resent to the new address"
        );
        assert!(hellos >= 1, "{} datagrams, none a ServerHello", replies.len());
    } else {
        // The caller proved it holds the keys: nothing is owed, and the
        // 1,088-byte ciphertext is no longer kept to answer with.
        assert_eq!(lst.io_stats().hello_reanswered - before, 0);
        assert!(!replies.iter().any(|r| r.len() > 1_000));
    }
    assert!(lst.is_connected(accepted));
}

/// One destination the kernel refuses (broadcast without `SO_BROADCAST`)
/// must not hold back other sessions: their datagrams leave in the same
/// `service` pass, and the error is still reported.
#[test]
fn failing_destination_does_not_hold_back_other_sessions() {
    let poll = Poll::new().unwrap();
    let mut a = Engine::bind(poll.registry(), Token(1), ANY.parse().unwrap(), false).unwrap();
    // Slot 0, staged first: the session whose sends fail.
    let bad = a.add_session("255.255.255.255:9".parse().unwrap(), session_cfg(), None);
    let sink = std::net::UdpSocket::bind(ANY).unwrap();
    sink.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
    let good = a.add_session(sink.local_addr().unwrap(), session_cfg(), None);
    let now = Instant::now();
    for i in 0..20 {
        a.send_unit(now, bad, i, 0, 1, Priority::Ref, &[1u8; 600])
            .expect("queued");
    }
    a.send_unit(now, good, 0, 0, 1, Priority::Ref, &[2u8; 600])
        .expect("queued");

    let mut buf = [0u8; 2048];
    let (mut passes, mut errors) = (0, 0);
    let t = Instant::now();
    let mut first_error = None;
    loop {
        passes += 1;
        if let Err(e) = a.service(Instant::now()) {
            errors += 1;
            first_error.get_or_insert(e);
        }
        if sink.recv(&mut buf).is_ok() {
            break;
        }
        assert!(
            passes < 200,
            "the good datagram never left: errors {errors} {first_error:?} bad {:?} good {:?}",
            a.stats(bad).map(|s| (s.wire_sent, s.wire_dropped)),
            a.stats(good).map(|s| (s.wire_sent, s.wire_dropped))
        );
    }
    let (bad_st, good_st) = (a.stats(bad).unwrap(), a.stats(good).unwrap());
    println!(
        "good datagram out after {passes} pass(es), {:?}; {errors} error(s) ({first_error:?}); bad dropped {} sent {}",
        t.elapsed(),
        bad_st.wire_dropped,
        bad_st.wire_sent
    );
    assert_eq!(passes, 1, "sent in the pass that hit the failing destination");
    assert_eq!(errors, 1, "the send error is still reported");
    assert!(bad_st.wire_dropped >= 1);
    assert_eq!(bad_st.wire_sent, 0);
    assert_eq!((good_st.wire_sent, good_st.wire_dropped), (1, 0));
    // The engine keeps working: later passes report each new failure once
    // and the good session is unaffected.
    for i in 1..=5 {
        let now = Instant::now();
        let _ = a.send_unit(now, bad, 100 + i, 0, 1, Priority::Ref, &[1u8; 600]);
        a.send_unit(now, good, i, 0, 1, Priority::Ref, &[2u8; 600])
            .expect("queued");
        let _ = a.service(Instant::now());
        assert!(sink.recv(&mut buf).is_ok(), "good unit {i}");
    }
    assert_eq!(a.stats(good).unwrap().wire_dropped, 0);
}

/// Handshake datagrams are best effort: a hello the kernel refuses to send
/// (here: broadcast without `SO_BROADCAST`) must not turn `service()` into
/// an error. The caller keeps retrying every 50 ms, quietly.
#[test]
fn refused_client_hello_keeps_service_ok() {
    let poll = Poll::new().unwrap();
    let mut a = Engine::bind(poll.registry(), Token(1), ANY.parse().unwrap(), false).unwrap();
    let id = a.connect(Instant::now(), "255.255.255.255:9".parse().unwrap(), session_cfg());
    let (mut ok, mut errors) = (0, Vec::new());
    let end = Instant::now() + Duration::from_millis(230);
    while Instant::now() < end {
        match a.service(Instant::now()) {
            Ok(()) => ok += 1,
            Err(e) => errors.push(e),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("refused hello: Ok={ok} Err={} {:?}", errors.len(), errors.first());
    assert!(errors.is_empty(), "{} errors, first {:?}", errors.len(), errors.first());
    assert!(ok >= 4);
    assert!(!a.is_connected(id));
    // The retries were attempted (and refused): nothing left, nothing sent.
    let st = a.io_stats();
    assert!(st.send_syscalls + st.uring_enters >= 4, "{st:?}");
    assert_eq!(st.send_packets, 0, "{st:?}");
    // The engine still works for a session whose destination is fine, and
    // a refused media datagram is still an error (see the test above).
    let sink = std::net::UdpSocket::bind(ANY).unwrap();
    sink.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let good = a.add_session(sink.local_addr().unwrap(), session_cfg(), None);
    a.send_unit(Instant::now(), good, 0, 0, 1, Priority::Ref, &[2u8; 600])
        .expect("queued");
    a.service(Instant::now()).unwrap();
    assert!(sink.recv(&mut [0u8; 2048]).is_ok());
}

/// A listener answers whatever address a ClientHello came from. One sent
/// from UDP source port 0 (anyone can, the handshake has no
/// return-routability check) gets a ServerHello the kernel refuses with
/// EINVAL: that must not surface from `service()`.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn hello_from_source_port_zero_keeps_the_listener_ok() {
    let poll = Poll::new().unwrap();
    let mut lst = listener(&poll);
    let hello = captured_hello();
    // SAFETY: plain socket call; the descriptor is closed below.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_UDP) };
    if fd < 0 {
        println!("skipped: no raw socket ({})", std::io::Error::last_os_error());
        return;
    }
    // A UDP header with source port 0 and no checksum, then the hello.
    let mut dgram = Vec::with_capacity(8 + hello.len());
    dgram.extend_from_slice(&0u16.to_be_bytes());
    dgram.extend_from_slice(&lst.local_addr().port().to_be_bytes());
    dgram.extend_from_slice(&((8 + hello.len()) as u16).to_be_bytes());
    dgram.extend_from_slice(&0u16.to_be_bytes());
    dgram.extend_from_slice(&hello);
    let dst = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes([127, 0, 0, 1]),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: `dgram` and `dst` are live for the call and the lengths are theirs.
    let sent = unsafe {
        libc::sendto(
            fd,
            dgram.as_ptr().cast(),
            dgram.len(),
            0,
            std::ptr::from_ref(&dst).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    // SAFETY: `fd` is the descriptor opened above.
    unsafe { libc::close(fd) };
    assert_eq!(sent, dgram.len() as isize, "{}", std::io::Error::last_os_error());
    let mut results = Vec::new();
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(10));
        results.push(lst.service(Instant::now()).map_err(|e| e.to_string()));
    }
    let accepted = lst.pop_accepted();
    println!("hello from port 0: service results={results:?} accepted={accepted:?}");
    if lst.io_stats().recv_packets == 0 {
        println!("skipped: this host does not deliver a datagram from source port 0");
        return;
    }
    assert!(accepted.is_some(), "the hello was read and accepted");
    assert!(results.iter().all(Result::is_ok), "{results:?}");
}

/// Destinations that fail for reasons of their own (port 0: EINVAL for a
/// plain datagram too) are not GSO rejections: nine of them must not turn
/// trains off for healthy peers.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn failing_destinations_do_not_turn_gso_off() {
    let poll = Poll::new().unwrap();
    let mut a = Engine::bind(poll.registry(), Token(1), ANY.parse().unwrap(), false).unwrap();
    assert!(a.io_stats().gso_active, "kernel lacks UDP_SEGMENT");
    let frame = vec![3u8; 6_000];
    for k in 1..=9u8 {
        let bad: SocketAddr = format!("127.0.0.{k}:0").parse().unwrap();
        let id = a.add_session(bad, session_cfg(), None);
        a.send_frame(Instant::now(), id, 0, Priority::Ref, &frame)
            .expect("queued");
        for _ in 0..4 {
            let _ = a.service(Instant::now());
        }
        let st = a.io_stats();
        println!(
            "after bad dst {k}: rejects={} active={} dropped={:?}",
            st.gso_rejects,
            st.gso_active,
            a.stats(id).map(|s| s.wire_dropped)
        );
        assert_eq!(st.gso_rejects, 0, "a failing destination is not a GSO rejection");
        assert!(st.gso_active);
        assert!(a.stats(id).unwrap().wire_dropped >= 5, "the frame's datagrams are dropped");
    }
    // A healthy destination still gets trains.
    let sink = std::net::UdpSocket::bind(ANY).unwrap();
    sink.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let good = a.add_session(sink.local_addr().unwrap(), session_cfg(), None);
    let before = a.io_stats();
    a.send_frame(Instant::now(), good, 0, Priority::Ref, &frame)
        .expect("queued");
    a.service(Instant::now()).unwrap();
    let st = a.io_stats();
    println!(
        "healthy dst: sent={} trains={} active={}",
        st.send_packets - before.send_packets,
        st.gso_trains - before.gso_trains,
        st.gso_active
    );
    assert!(st.gso_trains > before.gso_trains, "{st:?}");
    let mut got = 0;
    while sink.recv(&mut [0u8; 2048]).is_ok() {
        got += 1;
        if got == 5 {
            break;
        }
    }
    assert_eq!(got, 5);
}

/// Three callers on one listener, each sending the same frames.
fn fan_in() -> (Poll, Engine, Engine, Vec<u32>) {
    let poll = Poll::new().unwrap();
    let any: SocketAddr = ANY.parse().unwrap();
    let mut rx = Engine::bind(poll.registry(), Token(1), any, false).unwrap();
    let mut tx = Engine::bind(poll.registry(), Token(2), any, false).unwrap();
    let cfg = SessionConfig {
        delivery_mode: wavey_rt_core::DeliveryMode::Immediate,
        ..session_cfg()
    };
    rx.set_listen_config(cfg.clone());
    let ids: Vec<u32> = (0..3)
        .map(|_| tx.connect(Instant::now(), rx.local_addr(), cfg.clone()))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ids.iter().all(|&id| tx.is_connected(id)) {
        assert!(Instant::now() < deadline, "handshake timed out");
        tx.service(Instant::now()).unwrap();
        rx.service(Instant::now()).unwrap();
        std::thread::sleep(Duration::from_micros(200));
    }
    // 6 frames of 20 fragments on every session, all received before any
    // delivery.
    let frame: Vec<u8> = (0..20 * 1316).map(|i| (i % 251) as u8).collect();
    for fid in 0..6 {
        for &id in &ids {
            tx.send_frame(Instant::now(), id, fid, Priority::Ref, &frame)
                .expect("queued");
        }
        let settle = Instant::now() + Duration::from_millis(30);
        while Instant::now() < settle {
            tx.service(Instant::now()).unwrap();
            rx.service(Instant::now()).unwrap();
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    (poll, tx, rx, ids)
}

type Delivered = Vec<(u32, u32, u16, u16, Vec<u8>)>;

#[test]
fn drain_ready_delivers_what_recv_any_with_delivers() {
    // The same traffic twice; one receiver is drained a packet at a time,
    // the other in runs.
    let (_p1, _tx1, mut rx1, _) = fan_in();
    let (_p2, _tx2, mut rx2, _) = fan_in();
    let now = Instant::now();
    let mut single: Delivered = Vec::new();
    while rx1
        .recv_any_with(now, |cid, m, p| {
            single.push((cid, m.frame_id, m.frag_idx, m.frag_count, p.to_vec()))
        })
        .is_some()
    {}
    let mut batch: Delivered = Vec::new();
    let mut calls = Vec::new();
    loop {
        let before = batch.len();
        let n = rx2.drain_ready(now, 16, 40, |cid, m, p| {
            assert_eq!(m.conn_id, cid);
            batch.push((cid, m.frame_id, m.frag_idx, m.frag_count, p.to_vec()))
        });
        assert_eq!(n, batch.len() - before, "the count is what the closure saw");
        if n == 0 {
            break;
        }
        // The budgets: 40 a call, 16 a session a call, in unbroken runs.
        assert!(n <= 40);
        let run = &batch[before..];
        let mut seen: Vec<u32> = Vec::new();
        for chunk in run.chunk_by(|a, b| a.0 == b.0) {
            assert!(chunk.len() <= 16, "run of {}", chunk.len());
            assert!(!seen.contains(&chunk[0].0), "a session visited twice in one call");
            seen.push(chunk[0].0);
        }
        calls.push(n);
    }
    assert_eq!(single.len(), 3 * 6 * 20);
    assert_eq!(batch.len(), single.len());
    assert!(calls.len() >= 9, "{calls:?}");
    // Per session (in accept order on each receiver): the same packets in
    // the same order, byte for byte.
    let per_session = |all: &Delivered| {
        let mut order: Vec<u32> = Vec::new();
        for d in all {
            if !order.contains(&d.0) {
                order.push(d.0);
            }
        }
        order
            .iter()
            .map(|cid| {
                all.iter()
                    .filter(|d| d.0 == *cid)
                    .map(|d| (d.1, d.2, d.3, d.4.clone()))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let (a, b) = (per_session(&single), per_session(&batch));
    assert_eq!(a.len(), 3);
    assert_eq!(a, b);
    for s in &a {
        assert!(s.windows(2).all(|w| (w[0].0, w[0].1) < (w[1].0, w[1].1)));
    }
    // Nothing is left on either, by either call.
    assert_eq!(rx2.drain_ready(now, 16, 40, |_, _, _| ()), 0);
    assert!(rx2.recv_any_with(now, |_, _, _| ()).is_none());
    assert_eq!(rx1.drain_ready(now, 16, 40, |_, _, _| ()), 0);
}

#[test]
fn drain_ready_budget_of_zero_and_mixed_calls() {
    let (_p, _tx, mut rx, _) = fan_in();
    let now = Instant::now();
    assert_eq!(rx.drain_ready(now, 16, 0, |_, _, _| panic!("no budget")), 0);
    // A zero per-session budget still makes progress (treated as 1).
    assert_eq!(rx.drain_ready(now, 0, usize::MAX, |_, _, _| ()), 3);
    // The single-packet call and the batch call can be mixed.
    let mut n = 3;
    assert!(rx.recv_any_with(now, |_, _, _| ()).is_some());
    n += 1;
    loop {
        let k = rx.drain_ready(now, usize::MAX, usize::MAX, |_, _, _| ());
        if k == 0 {
            break;
        }
        n += k;
    }
    assert_eq!(n, 3 * 6 * 20);
}

#[test]
fn socket_tuning_reports_what_the_os_granted() {
    let poll = Poll::new().unwrap();
    let any: SocketAddr = ANY.parse().unwrap();
    let plain = Engine::bind(poll.registry(), Token(1), any, false).unwrap();
    let t = plain.socket_tuning();
    println!("default: {t:?}");
    assert_eq!(t.requested_buffer, wavey_rt_mio::DEFAULT_UDP_BUF_BYTES);
    // Whatever the host allows, the readback is a real size and never more
    // than was asked for.
    assert!(t.recv_buffer >= 64 * 1024 && t.recv_buffer <= t.requested_buffer, "{t:?}");
    assert!(t.send_buffer >= 64 * 1024 && t.send_buffer <= t.requested_buffer, "{t:?}");
    assert_eq!(t.recv_buffer_is_small(), t.recv_buffer < t.requested_buffer / 4);
    // Options are off unless asked for.
    assert_eq!(t.busy_poll_us, 0);
    assert_eq!(t.tos, Some(0));

    // DSCP EF on IPv4 and on IPv6.
    let mut cfg = EngineConfig::default();
    cfg.tos = Some(0xB8);
    let ef = Engine::bind_with(poll.registry(), Token(2), any, &cfg).unwrap();
    assert_eq!(ef.socket_tuning().tos, Some(0xB8));
    if let Ok(ef6) = Engine::bind_with(poll.registry(), Token(3), "[::1]:0".parse().unwrap(), &cfg)
    {
        assert_eq!(ef6.socket_tuning().tos, Some(0xB8));
    }
    // A marked socket still carries a session.
    let mut marked = connected_pair(&cfg, &cfg);
    assert_eq!(pump_frames(&mut marked, 3, 20_000), 3 * 20_000);
    assert_eq!(marked.tx.socket_tuning().tos, Some(0xB8));
}

/// The privileged options: with `CAP_NET_ADMIN` the full buffer request is
/// granted past `rmem_max` and busy polling can be switched on; without it
/// the engine binds all the same and reports what it got.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn privileged_socket_options_apply_when_allowed() {
    use std::os::fd::AsRawFd;
    // Find out what this process may do, on a socket of its own.
    let scratch = std::net::UdpSocket::bind(ANY).unwrap();
    let set = |name: libc::c_int, value: libc::c_int| {
        // SAFETY: the option value is a live `c_int` of the length passed.
        unsafe {
            libc::setsockopt(
                scratch.as_raw_fd(),
                libc::SOL_SOCKET,
                name,
                (&raw const value).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) == 0
        }
    };
    let may_force = set(libc::SO_RCVBUFFORCE, 1 << 20);
    let may_busy_poll = set(libc::SO_BUSY_POLL, 50);
    let poll = Poll::new().unwrap();
    let mut cfg = EngineConfig::default();
    cfg.busy_poll_us = 50;
    let eng = Engine::bind_with(poll.registry(), Token(1), ANY.parse().unwrap(), &cfg).unwrap();
    let t = eng.socket_tuning();
    println!("may_force={may_force} may_busy_poll={may_busy_poll} {t:?}");
    // What a plain SO_SNDBUF request for the same size is granted here:
    // the request clamped to net.core.wmem_max (the sysctl itself cannot
    // be read inside a container's network namespace).
    let unforced_send = {
        let plain = std::net::UdpSocket::bind(ANY).unwrap();
        let want = t.requested_buffer as libc::c_int;
        let mut got: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: both option values are live `c_int`s of the length passed.
        unsafe {
            assert_eq!(
                libc::setsockopt(
                    plain.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&raw const want).cast(),
                    len,
                ),
                0
            );
            assert_eq!(
                libc::getsockopt(
                    plain.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&raw mut got).cast(),
                    &raw mut len,
                ),
                0
            );
        }
        got as usize / 2
    };
    println!("unforced send buffer here: {unforced_send}");
    if may_force {
        assert_eq!(t.recv_buffer, t.requested_buffer);
        assert!(!t.recv_buffer_is_small());
        // The send buffer stays within the operator's wmem_max unless the
        // configuration asks for more: a send buffer of tens of megabytes
        // would queue late media in the kernel instead of pushing back.
        assert_eq!(t.send_buffer, unforced_send, "{t:?}");
        let mut big = cfg.clone();
        big.force_send_buffer = true;
        let forced =
            Engine::bind_with(poll.registry(), Token(5), ANY.parse().unwrap(), &big).unwrap();
        let f = forced.socket_tuning();
        println!("force_send_buffer: {f:?}");
        assert_eq!(f.send_buffer, f.requested_buffer);
        assert_eq!(f.recv_buffer, f.requested_buffer);
    } else {
        assert!(t.recv_buffer > 0 && t.send_buffer > 0);
        // Asking without the privilege changes nothing.
        let mut big = cfg.clone();
        big.force_send_buffer = true;
        let same =
            Engine::bind_with(poll.registry(), Token(5), ANY.parse().unwrap(), &big).unwrap();
        assert_eq!(same.socket_tuning(), t);
    }
    assert_eq!(t.busy_poll_us, if may_busy_poll { 50 } else { 0 });
    // Every shard of a group gets the same treatment.
    let group = wavey_rt_mio::ShardGroup::bind(ANY.parse().unwrap(), 2, &cfg).unwrap();
    let waker = std::sync::Arc::new(Waker::new(poll.registry(), Token(9)).unwrap());
    let shard = group.engine(1, poll.registry(), Token(2), waker).unwrap();
    assert_eq!(shard.socket_tuning(), t);
}

/// A waiter that keeps its deadlines reports what the other kind does, and
/// nothing of the timer it keeps them in.
#[test]
fn a_waiter_for_one_poll_keeps_its_deadline_between_waits() {
    let mut poll = Poll::new().unwrap();
    let waker = Waker::new(poll.registry(), Token(usize::MAX)).unwrap();
    let mut waiter = Waiter::for_poll(&poll, 8);
    assert_eq!(waiter.wait(&mut poll, Some(Duration::ZERO)).unwrap(), 0);

    // Many waits for one deadline: every one ends for the waker, the last
    // for the deadline, and never before it.
    const WAKES: u64 = 6;
    let mut fastest = Duration::MAX;
    for round in 0..10 {
        let from = Instant::now();
        let deadline = from + Duration::from_micros(20_300);
        let mut woken = 0;
        loop {
            if woken < WAKES {
                waker.wake().unwrap();
            }
            let n = waiter
                .wait_until(&mut poll, a_moment_ago(), Some(deadline))
                .unwrap();
            assert_eq!(waiter.iter().count(), n);
            if n == 0 {
                break;
            }
            assert!(n == 1 && waiter.fired(Token(usize::MAX)), "round {round}");
            woken += 1;
        }
        let took = from.elapsed();
        assert!(
            woken == WAKES && Instant::now() >= deadline,
            "round {round}: {woken} wakes, {took:?}"
        );
        fastest = fastest.min(took);
    }
    if cfg!(target_os = "linux") {
        assert!(fastest < Duration::from_micros(20_950), "{fastest:?}");
    }
    let st = waiter.stats();
    assert_eq!((st.waits, st.timeouts), (1 + 10 * (WAKES + 1), 11));
    if cfg!(all(
        target_os = "linux",
        target_pointer_width = "64",
        not(wavey_rt_scan)
    )) {
        assert_eq!(
            st.syscalls,
            st.waits + 10,
            "the timer is set once per deadline"
        );
    }

    // The deadline is moved out while the timer runs, and then taken away:
    // the timer set for the old one ends no wait.
    let from = Instant::now();
    let far = from + Duration::from_millis(60);
    for deadline in [from + Duration::from_millis(5), far] {
        share_a_deadline(&mut waiter, &mut poll, &waker, deadline);
    }
    assert_eq!(
        waiter
            .wait_until(&mut poll, Instant::now(), Some(far))
            .unwrap(),
        0
    );
    assert!(Instant::now() >= far);
    let near = Instant::now() + Duration::from_millis(5);
    share_a_deadline(&mut waiter, &mut poll, &waker, near);
    std::thread::scope(|sc| {
        sc.spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            waker.wake().unwrap();
        });
        let from = Instant::now();
        assert_eq!(
            waiter.wait(&mut poll, None).unwrap(),
            1,
            "without a deadline only the waker ends it"
        );
        assert!(from.elapsed() >= Duration::from_millis(40));
    });
}

/// Woken out of real sleeps by another thread, a waiter that keeps its
/// deadline takes to the timer.
#[test]
#[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
fn a_waiter_for_one_poll_takes_to_its_timer_when_it_sleeps() {
    let mut poll = Poll::new().unwrap();
    let waker = Waker::new(poll.registry(), Token(3)).unwrap();
    let mut waiter = Waiter::for_poll(&poll, 8);
    let end = Instant::now() + Duration::from_millis(400);
    std::thread::scope(|sc| {
        sc.spawn(|| {
            while Instant::now() < end {
                std::thread::sleep(Duration::from_millis(1));
                waker.wake().unwrap();
            }
        });
        while Instant::now() < end {
            let deadline = Instant::now() + Duration::from_millis(20);
            while waiter
                .wait_until(&mut poll, Instant::now(), Some(deadline))
                .unwrap()
                != 0
            {}
            assert!(Instant::now() >= deadline);
        }
    });
    let st = waiter.stats();
    assert!(st.syscalls > st.waits, "no wait used the timer: {st:?}");
}

/// With room for one event, that of the timer takes a wait to itself and
/// hides nothing: the wait counts as one that ended at its deadline.
#[test]
fn a_waiter_for_one_poll_with_room_for_one_event_loses_none() {
    let mut poll = Poll::new().unwrap();
    let waker = Waker::new(poll.registry(), Token(7)).unwrap();
    let mut waiter = Waiter::for_poll(&poll, 1);
    for _ in 0..5 {
        let deadline = Instant::now() + Duration::from_millis(50);
        share_a_deadline(&mut waiter, &mut poll, &waker, deadline);
        // The timer fires first, then the waker.
        std::thread::sleep(
            deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(2),
        );
        waker.wake().unwrap();
        let limit = Instant::now() + Duration::from_secs(5);
        let mut woken = 0;
        while woken == 0 {
            assert!(Instant::now() < limit, "the wake was lost");
            woken = waiter
                .wait_until(&mut poll, Instant::now(), Some(deadline))
                .unwrap();
        }
        assert!(waiter.fired(Token(7)));
    }
}

/// A wait that is given this as the time passes for a sleep, however soon an
/// event ends it, and only sleeps make a deadline worth a timer.
fn a_moment_ago() -> Instant {
    Instant::now() - Duration::from_micros(50)
}

/// Wakes and waits several times under one deadline, which then has the timer
/// set for it.
fn share_a_deadline(waiter: &mut Waiter, poll: &mut Poll, waker: &Waker, deadline: Instant) {
    for _ in 0..6 {
        waker.wake().unwrap();
        let woken = waiter.wait_until(poll, a_moment_ago(), Some(deadline));
        assert_eq!(woken.unwrap(), 1);
    }
}

/// Given another poll it still ends its waits in time, also those that share
/// a deadline: the timer is in the first poll and would not end them.
#[test]
fn a_waiter_for_one_poll_waits_on_another_like_any() {
    let (first, mut other) = (Poll::new().unwrap(), Poll::new().unwrap());
    let waker = Waker::new(other.registry(), Token(3)).unwrap();
    let mut waiter = Waiter::for_poll(&first, 8);
    let (done, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let from = Instant::now();
        for _ in 0..3 {
            waiter
                .wait(&mut other, Some(Duration::from_millis(3)))
                .unwrap();
        }
        assert!(from.elapsed() >= Duration::from_millis(9));
        let deadline = Instant::now() + Duration::from_millis(50);
        share_a_deadline(&mut waiter, &mut other, &waker, deadline);
        while waiter
            .wait_until(&mut other, Instant::now(), Some(deadline))
            .unwrap()
            != 0
        {}
        assert!(Instant::now() >= deadline);
        done.send(()).unwrap();
    });
    let ended = ended.recv_timeout(Duration::from_secs(10));
    assert!(ended.is_ok(), "a wait never ended, or the thread died");
}

/// The timer fires among other events: they are all reported, in the order in
/// which they came.
#[test]
fn a_waiter_for_one_poll_reports_what_came_before_and_after_its_timer() {
    let mut poll = Poll::new().unwrap();
    let wakers: Vec<Waker> = (1..4)
        .map(|i| Waker::new(poll.registry(), Token(i)).unwrap())
        .collect();
    let mut waiter = Waiter::for_poll(&poll, 8);
    for _ in 0..5 {
        let deadline = Instant::now() + Duration::from_millis(50);
        share_a_deadline(&mut waiter, &mut poll, &wakers[0], deadline);
        wakers[0].wake().unwrap();
        std::thread::sleep(
            deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(5),
        );
        wakers[1].wake().unwrap();
        wakers[2].wake().unwrap();
        // (Under the deadline that is over: for another one the timer would
        // be set anew, and what it did before forgotten.)
        let n = waiter
            .wait_until(&mut poll, Instant::now(), Some(deadline))
            .unwrap();
        let mut seen: Vec<usize> = waiter.iter().map(|ready| ready.token.0).collect();
        if !cfg!(all(target_os = "linux", not(wavey_rt_scan))) {
            seen.sort_unstable();
        }
        assert_eq!((n, &seen[..]), (3, &[1, 2, 3][..]));
    }
}

/// The timer ends a wait as late as the thread allows the kernel to end its
/// timeouts, so that no thread is woken earlier, and more often, than before.
#[test]
#[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
fn a_waiter_for_one_poll_has_the_slack_of_its_thread() {
    const SLACK: Duration = Duration::from_millis(20);
    std::thread::spawn(|| {
        let mut poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(3)).unwrap();
        let mut waiter = Waiter::for_poll(&poll, 8);
        // Set after the waiter was made: what counts is the wait.
        let slack = SLACK.as_nanos() as libc::c_ulong;
        // SAFETY: the call takes a number and changes this thread only.
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, slack) }, 0);
        let deadline = Instant::now() + Duration::from_millis(50);
        share_a_deadline(&mut waiter, &mut poll, &waker, deadline);
        let n = waiter
            .wait_until(&mut poll, Instant::now(), Some(deadline))
            .unwrap();
        assert_eq!(n, 0);
        assert!(Instant::now() >= deadline + SLACK, "the timer was set");
    })
    .join()
    .unwrap();
}
