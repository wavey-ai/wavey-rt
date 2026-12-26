//! Client SDK hand-off between the I/O threads and the application:
//! bounded queues with their overflow policy, shareable handles, coalesced
//! wake-ups, on-demand statistics, buffer reuse.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use wavey_rt::{ClientConfig, Listener, ListenerLimits, MediaLane, Priority, Receiver, Sender};

const GENEROUS: Duration = Duration::from_secs(40);

fn body(frame: u32, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u32 * 17 + frame * 29) as u8).collect()
}

fn connect(cfg: &ClientConfig) -> (Listener, Sender, Receiver) {
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap();
    let sender = Sender::connect(listener.local_addr(), cfg.clone()).unwrap();
    let receiver = listener.accept_timeout(GENEROUS).unwrap().expect("accepted");
    (listener, sender, receiver)
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + GENEROUS;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// A consumer that does not read: the queue stops at its bound, the oldest
/// frames are dropped and counted, the newest are the ones kept, and the
/// I/O thread goes on receiving (it delivered all sixty frames).
#[test]
fn a_slow_consumer_keeps_the_newest_frames_and_counts_the_dropped() {
    const SENT: u32 = 60;
    let cfg = ClientConfig::for_lane(MediaLane::BroadcastIngest, 150).with_receive_queue(8, usize::MAX);
    let (listener, sender, receiver) = connect(&cfg);
    for f in 0..SENT {
        sender
            .send_frame_with_id(f, Priority::Ref, body(f, 3_000))
            .unwrap();
    }
    wait_for("all frames delivered or dropped", || {
        receiver.dropped_frames() + receiver.queued_frames() as u64 == u64::from(SENT)
    });
    assert_eq!(receiver.queued_frames(), 8);
    assert_eq!(receiver.dropped_frames(), u64::from(SENT) - 8);
    for f in SENT - 8..SENT {
        let obj = receiver.try_recv_frame().expect("a kept frame");
        assert_eq!(obj.frame_id, f, "the newest frames, in order");
        assert_eq!(obj.payload, body(f, 3_000));
    }
    assert!(receiver.try_recv_frame().is_none());

    // The transport itself lost nothing: a reader that keeps up gets
    // every frame from here on.
    for f in SENT..SENT + 5 {
        sender
            .send_frame_with_id(f, Priority::Ref, body(f, 3_000))
            .unwrap();
        let obj = receiver.recv_frame_timeout(GENEROUS).unwrap().unwrap();
        assert_eq!((obj.frame_id, obj.payload), (f, body(f, 3_000)));
    }
    assert_eq!(receiver.dropped_frames(), u64::from(SENT) - 8);
    sender.close();
    listener.close();
}

/// The byte bound: three 3,000-byte frames fit in 10,000 bytes.
#[test]
fn the_receive_queue_is_bounded_in_bytes_too() {
    const SENT: u32 = 20;
    let cfg = ClientConfig::for_lane(MediaLane::BroadcastIngest, 150).with_receive_queue(1_000, 10_000);
    let (_listener, sender, receiver) = connect(&cfg);
    for f in 0..SENT {
        sender
            .send_frame_with_id(f, Priority::Ref, body(f, 3_000))
            .unwrap();
    }
    wait_for("all frames delivered or dropped", || {
        receiver.dropped_frames() + receiver.queued_frames() as u64 == u64::from(SENT)
    });
    assert_eq!(receiver.queued_frames(), 3);
    let kept: Vec<u32> = std::iter::from_fn(|| receiver.try_recv_frame())
        .map(|o| o.frame_id)
        .collect();
    assert_eq!(kept, [SENT - 3, SENT - 2, SENT - 1]);
}

/// Nobody accepts for a while and more callers connect than the backlog
/// holds. `Sender::connect` has returned for every one of them, so every
/// one of them must be a working connection: those over the backlog wait
/// in line, are handed over as `accept` makes room, in the order they
/// connected, and deliver what their callers sent meanwhile. The listener
/// used to close them after the handshake: the callers went on sending
/// into nothing and were never told.
#[test]
fn connections_over_the_accept_backlog_wait_in_line_and_are_not_closed() {
    const WAITED: Duration = Duration::from_secs(10);
    let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 30).with_accept_backlog(1);
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap();
    let senders: Vec<Sender> = (0..3)
        .map(|i| {
            let sender = Sender::connect(listener.local_addr(), cfg.clone()).unwrap();
            sender.send_audio(vec![i as u8; 40]).unwrap();
            sender
        })
        .collect();
    // Two of them found the queue full; their first frames are in before
    // anybody accepts.
    wait_for("two connections in line", || {
        listener.backlogged_connections() == 2
    });
    thread::sleep(Duration::from_millis(100));

    let mut seen = HashSet::new();
    for n in 0..3 {
        let receiver = listener
            .accept_timeout(WAITED)
            .unwrap()
            .unwrap_or_else(|| panic!("connection {n} was never handed to accept"));
        let first = receiver
            .recv_frame_timeout(WAITED)
            .unwrap()
            .unwrap_or_else(|| panic!("connection {n} delivered nothing"));
        assert_eq!(first.payload.len(), 40);
        let who = first.payload[0] as usize;
        assert!(seen.insert(who), "caller {who} was handed over twice");
        // And it stays a working connection.
        senders[who].send_audio(vec![0xEE; 8]).unwrap();
        let next = receiver.recv_frame_timeout(WAITED).unwrap().expect("a second frame");
        assert_eq!(next.payload, [0xEE; 8]);
    }
    assert!(listener.try_accept().is_none());
    assert_eq!(listener.backlogged_connections(), 2);
}

/// The line itself has a limit: while it is full, new callers are not
/// answered and their `connect` fails, instead of connections nobody
/// accepts piling up in memory; when `accept` makes room they get in.
#[test]
fn the_line_behind_the_accept_queue_is_bounded() {
    let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 30).with_accept_backlog(1);
    let mut limits = ListenerLimits::default();
    assert_eq!(limits.max_waiting, 4_096);
    limits.max_waiting = 2;
    let addr = "127.0.0.1:0".parse().unwrap();
    let listener = Listener::bind_with(addr, cfg.clone(), limits).unwrap();
    let hasty = cfg.clone().with_handshake_timeout(Duration::from_millis(400));
    let mut senders = Vec::new();
    for n in 0..3u64 {
        senders.push(Sender::connect(listener.local_addr(), cfg.clone()).unwrap());
        wait_for("the connection is in line", || {
            listener.backlogged_connections() >= n
        });
        // (The first leaves the line for the queue.)
        thread::sleep(Duration::from_millis(50));
    }
    for _ in 0..3 {
        assert!(Sender::connect(listener.local_addr(), hasty.clone()).is_err());
    }
    assert_eq!(listener.backlogged_connections(), 2);
    let receivers: Vec<Receiver> = (0..3)
        .map(|_| listener.accept_timeout(GENEROUS).unwrap().expect("a connection"))
        .collect();
    let late = Sender::connect(listener.local_addr(), cfg).unwrap();
    late.send_audio(vec![4; 40]).unwrap();
    let receiver = listener.accept_timeout(GENEROUS).unwrap().expect("the late one");
    let frame = receiver.recv_frame_timeout(GENEROUS).unwrap().expect("its frame");
    assert_eq!(frame.payload, [4; 40]);
    drop(receivers);
}

/// `accept` returns callers, not hellos: a caller is handed over when its
/// first datagram has arrived (every caller sends one by itself, without
/// media), and one that never sends any is not handed over at all.
#[test]
fn hellos_with_nobody_behind_them_do_not_reach_accept() {
    let cfg = ClientConfig::for_lane(MediaLane::BroadcastIngest, 150);
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap();
    let ghost = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    ghost.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    for own_id in 1..=50 {
        ghost.send_to(&lone_hello(own_id), listener.local_addr()).unwrap();
        let mut buf = [0u8; 2048];
        let answer = loop {
            match ghost.recv(&mut buf) {
                // Setting up an io_uring interrupts a wait of the thread that
                // did it, once.
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                answer => break answer,
            }
        };
        assert!(answer.expect("a ServerHello") > 1_000);
    }
    assert!(listener.accept_timeout(Duration::from_millis(300)).unwrap().is_none());
    // A caller that has sent nothing yet is there all the same.
    let sender = Sender::connect(listener.local_addr(), cfg).unwrap();
    let receiver = listener.accept_timeout(GENEROUS).unwrap().expect("the caller");
    sender.send_keyframe(body(1, 3_000)).unwrap();
    let frame = receiver.recv_frame_timeout(GENEROUS).unwrap().expect("its frame");
    assert_eq!(frame.payload, body(1, 3_000));
    assert!(listener.try_accept().is_none());
}

fn lone_hello(own_id: u32) -> Vec<u8> {
    use wavey_rt_core::wire::{
        CommonHeader, HandshakeKind, HandshakePayload, PacketType, COMMON_HDR_LEN,
        HANDSHAKE_PAYLOAD_LEN,
    };
    let cfg = ClientConfig::for_lane(MediaLane::BroadcastIngest, 150).to_session_config();
    let kp = wavey_rt_core::HybridKeypair::generate();
    let ek = kp.mlkem_ek_bytes();
    let mut d = vec![0u8; COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN];
    CommonHeader {
        pkt_type: PacketType::Handshake,
        flags: HandshakeKind::ClientHello as u8,
        path_id: 0,
        payload_len: (HANDSHAKE_PAYLOAD_LEN + ek.len()) as u16,
        conn_id: 0,
        seq: 0,
        timestamp_us: 7,
    }
    .encode(&mut d);
    let mut cookie = [0u8; 32];
    cookie[0] = cfg.delivery_mode.wire_tag();
    HandshakePayload {
        pubkey: kp.x25519_public_bytes(),
        cookie,
        latency_us: cfg.latency_us as u32,
        max_payload: cfg.max_payload as u16,
        fec_enabled: true,
        encrypted: true,
        peer_conn_id: own_id,
    }
    .encode(&mut d[COMMON_HDR_LEN..]);
    d.extend_from_slice(&ek);
    d
}

/// One `Sender` shared by four threads, one `Receiver` read by two: every
/// frame arrives once, and the senders write the I/O thread's waker at
/// most once per sleep of that thread, not once per frame.
#[test]
fn shared_handles_deliver_every_frame_once_with_coalesced_wake_ups() {
    const THREADS: u32 = 4;
    const PER: u32 = 500;
    let cfg = ClientConfig::for_lane(MediaLane::BroadcastIngest, 400).with_receive_queue(4_096, usize::MAX);
    let (listener, sender, receiver) = connect(&cfg);
    let (sender, receiver) = (Arc::new(sender), Arc::new(receiver));

    let readers: Vec<_> = (0..2)
        .map(|_| {
            let receiver = receiver.clone();
            thread::spawn(move || {
                let mut got = Vec::new();
                let deadline = Instant::now() + GENEROUS;
                // Until the other reader and this one have them all.
                while Instant::now() < deadline {
                    match receiver.recv_frame_timeout(Duration::from_millis(500)) {
                        Ok(Some(obj)) => {
                            assert_eq!(obj.payload, body(obj.frame_id, 120));
                            got.push(obj.frame_id);
                        }
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
                got
            })
        })
        .collect();
    let writers: Vec<_> = (0..THREADS)
        .map(|t| {
            let sender = sender.clone();
            thread::spawn(move || {
                for i in 0..PER {
                    let f = t * PER + i;
                    // The queue holds 256 frames: wait when it is full.
                    while let Err(e) =
                        sender.send_frame_with_id(f, Priority::Audio, body(f, 120))
                    {
                        assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock);
                        thread::yield_now();
                    }
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    let mut all: Vec<u32> = readers.into_iter().flat_map(|r| r.join().unwrap()).collect();
    assert_eq!(all.len(), (THREADS * PER) as usize, "every frame, none twice");
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), (THREADS * PER) as usize);
    assert_eq!(receiver.dropped_frames(), 0);
    assert!(
        sender.wake_syscalls() < u64::from(THREADS * PER),
        "{} waker writes for {} sends",
        sender.wake_syscalls(),
        THREADS * PER
    );
    // Statistics are current without a lock on either I/O thread.
    wait_for("fresh statistics", || {
        let rx = receiver.stats().unwrap();
        let tx = sender.stats().unwrap();
        rx.pkts_recv >= u64::from(THREADS * PER) && tx.pkts_sent >= u64::from(THREADS * PER)
    });
    drop(listener);
}

/// `Receiver::stats` is a read: it returns what is published and never
/// waits for the I/O thread. Nobody has read this connection's statistics
/// yet, so what is published is the snapshot taken when it was accepted;
/// the first call returns that (and asks for a refresh), later calls find
/// the statistics current, and a reader that keeps reading finds them
/// kept current. The call used to wake the I/O thread and sleep-poll for
/// up to 2 ms whenever the snapshot was more than 20 ms old.
#[test]
fn reading_statistics_never_waits_for_the_io_thread() {
    let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 30);
    let (listener, sender, receiver) = connect(&cfg);
    sender.send_audio(body(0, 120)).unwrap();
    receiver.recv_frame_timeout(GENEROUS).unwrap().expect("the frame");
    thread::sleep(Duration::from_millis(40));

    let first = receiver.stats().expect("published at accept");
    assert_eq!(
        first.pkts_recv, 0,
        "the call waited for the I/O thread to bring the statistics up to date"
    );
    wait_for("the refresh the first call asked for", || {
        receiver.stats().unwrap().pkts_recv >= 1
    });

    // While somebody reads, the I/O thread keeps the snapshot current on
    // its own: a later frame shows up without the reader asking in time.
    for f in 1..=20 {
        sender.send_audio(body(f, 120)).unwrap();
        receiver.recv_frame_timeout(GENEROUS).unwrap().expect("a frame");
        thread::sleep(Duration::from_millis(5));
    }
    wait_for("current statistics", || {
        receiver.stats().unwrap().pkts_recv >= 21
    });
    drop(listener);
    // The last word is published when the listener closes.
    assert!(receiver.stats().unwrap().pkts_recv >= 21);
}

/// A caller that looks at the statistics once gets current ones from
/// `stats_now`, and is not held longer than it asked for.
#[test]
fn a_single_look_at_the_statistics_can_wait_for_current_ones() {
    let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 30);
    let (listener, sender, receiver) = connect(&cfg);
    for f in 0..5 {
        sender.send_audio(body(f, 120)).unwrap();
        receiver.recv_frame_timeout(GENEROUS).unwrap().expect("a frame");
    }
    // Every frame above was counted before it was handed over.
    let stats = receiver.stats_now(GENEROUS).expect("published at accept");
    assert!(stats.pkts_recv >= 5, "{} packets", stats.pkts_recv);
    // The listener is gone: the last word, without waiting.
    drop(listener);
    let began = Instant::now();
    assert!(receiver.stats_now(GENEROUS).unwrap().pkts_recv >= 5);
    assert!(began.elapsed() < GENEROUS / 2);
}

/// A request for statistics that comes while the I/O thread is at work is
/// answered at once too. (That thread used to look at its clock and only then
/// for a request: one made in between got figures from before it, nobody asked
/// again, and the caller waited for as long as it had said. One request in
/// some 200,000 fell in there, hence the six listeners.)
#[test]
fn no_request_for_statistics_is_forgotten_while_frames_flow() {
    const PATIENCE: Duration = Duration::from_secs(4);
    let one_listener = || {
        let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 30);
        let (_listener, sender, receiver) = connect(&cfg);
        let done = AtomicBool::new(false);
        thread::scope(|s| {
            // Keeps the I/O thread out of its waits.
            s.spawn(|| {
                for f in 0.. {
                    if done.load(Ordering::Relaxed) {
                        break;
                    }
                    sender.send_audio(body(f, 120)).unwrap();
                    thread::sleep(Duration::from_micros(30));
                }
            });
            let began = Instant::now();
            let mut longest = Duration::ZERO;
            while began.elapsed() < Duration::from_secs(4) {
                let asked = Instant::now();
                receiver.stats_now(PATIENCE).expect("published at accept");
                longest = longest.max(asked.elapsed());
            }
            done.store(true, Ordering::Relaxed);
            assert!(longest < PATIENCE, "a request was forgotten");
        });
    };
    thread::scope(|s| {
        for _ in 0..6 {
            s.spawn(one_listener);
        }
    });
}

/// Two threads wait in `accept`, two callers arrive: one each. A reader
/// blocked on a receiver is released when the listener closes.
#[test]
fn accept_from_several_threads_and_close_releases_blocked_readers() {
    let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 30).with_handshake_worker(false);
    let listener = Arc::new(Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap());
    let acceptors: Vec<_> = (0..2)
        .map(|_| {
            let listener = listener.clone();
            thread::spawn(move || listener.accept().unwrap())
        })
        .collect();
    let s1 = Sender::connect(listener.local_addr(), cfg.clone()).unwrap();
    let s2 = Sender::connect(listener.local_addr(), cfg).unwrap();
    let receivers: Vec<Receiver> = acceptors.into_iter().map(|a| a.join().unwrap()).collect();
    let ids: HashSet<u32> = receivers.iter().map(Receiver::conn_id).collect();
    assert_eq!(ids.len(), 2);

    let mut receivers = receivers.into_iter();
    let blocked = receivers.next().unwrap();
    let reader = thread::spawn(move || blocked.recv_frame());
    thread::sleep(Duration::from_millis(50));
    let listener = Arc::try_unwrap(listener).ok().expect("the acceptors are done");
    listener.close();
    let end = reader.join().unwrap();
    assert_eq!(end.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
    // Closed for the other receiver too, and for its statistics reader.
    let other = receivers.next().unwrap();
    assert!(other.recv_frame_timeout(Duration::from_secs(5)).is_err());
    let _ = other.stats();
    drop((s1, s2));
}

/// A buffer handed back with `recycle` carries the next frame. The buffer
/// is told apart by a capacity no frame of this size is given otherwise.
#[test]
fn recycled_buffers_are_reused_for_later_frames() {
    const MARK: usize = 77_777;
    let cfg = ClientConfig::for_lane(MediaLane::Video4k, 60);
    let (_listener, sender, receiver) = connect(&cfg);
    let len = 50_000;
    let next = |f: u32| {
        sender
            .send_frame_with_id(f, Priority::Ref, body(f, len))
            .unwrap();
        let obj = receiver.recv_frame_timeout(GENEROUS).unwrap().unwrap();
        assert_eq!((obj.frame_id, &obj.payload), (f, &body(f, len)));
        obj.payload
    };
    assert_ne!(next(0).capacity(), MARK, "a fresh buffer is sized to its frame");
    let mut marked = Vec::with_capacity(MARK);
    marked.extend_from_slice(b"contents are discarded");
    assert_eq!(marked.capacity(), MARK);
    receiver.recycle(marked);
    // An empty Vec is nothing to reuse and is ignored.
    receiver.recycle(Vec::new());
    assert_eq!(next(1).capacity(), MARK);
    assert_ne!(next(2).capacity(), MARK, "it is used once");

    // One that is far too large for the frame is not wasted on it, and
    // eight of them do not keep others out for good.
    for _ in 0..8 {
        receiver.recycle(Vec::with_capacity(10_000_000));
    }
    assert!(next(3).capacity() < 100_000);
    receiver.recycle(Vec::with_capacity(MARK));
    assert_eq!(next(4).capacity(), MARK);
}

/// The handles can be shared between threads: checked by the compiler.
#[test]
fn handles_are_send_and_sync() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Sender>();
    send_sync::<Listener>();
    send_sync::<Receiver>();
    send_sync::<ClientConfig>();
}

/// `Duration::MAX` is how one says "no limit"; it used to panic (the
/// deadline overflowed the clock).
#[test]
fn an_endless_timeout_waits_instead_of_panicking() {
    let cfg = ClientConfig::for_lane(MediaLane::BroadcastIngest, 60)
        .with_handshake_timeout(Duration::MAX);
    let listener = Arc::new(Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap());
    let accepting = thread::spawn({
        let listener = Arc::clone(&listener);
        move || listener.accept_timeout(Duration::MAX).unwrap().expect("no limit")
    });
    thread::sleep(Duration::from_millis(20));
    let sender = Sender::connect(listener.local_addr(), cfg).unwrap();
    let receiver = accepting.join().expect("accept_timeout panicked");
    let reading = thread::spawn(move || {
        receiver.recv_frame_timeout(Duration::MAX).unwrap().expect("no limit")
    });
    thread::sleep(Duration::from_millis(20));
    sender.send_audio(vec![7; 90]).unwrap();
    assert_eq!(reading.join().expect("recv_frame_timeout panicked").payload, [7; 90]);

    let mut config = wavey_rt::RuntimeConfig::default();
    config.listen = Some(ClientConfig::default().to_session_config());
    // Almost no limit: the shard computes a sleep from it.
    config.broadcast_max_wait = Duration::MAX - Duration::from_nanos(1);
    let rt = Arc::new(wavey_rt::Runtime::bind_with("127.0.0.1:0".parse().unwrap(), config).unwrap());
    let accepting = thread::spawn({
        let rt = Arc::clone(&rt);
        move || rt.accept_timeout(Duration::MAX)
    });
    thread::sleep(Duration::from_millis(20));
    let _sender = Sender::connect(rt.local_addr(), ClientConfig::default()).unwrap();
    assert!(accepting.join().expect("Runtime::accept_timeout panicked").is_some());
}

/// An application that has stopped sending gets the memory of its last
/// frames back when it asks for it. Every frame is counted once, whether it
/// was long or short, taken with or without waiting: the sending side frees
/// them all.
#[test]
fn the_sending_side_frees_what_it_sent() {
    let cfg = ClientConfig::for_lane(MediaLane::BroadcastIngest, 60);
    let (_listener, sender, receiver) = connect(&cfg);
    for (f, len) in [80, 1_000, 5_000, 40_000].into_iter().enumerate() {
        sender.send_video(body(f as u32, len), false).unwrap();
        // Acknowledged or not, it is freed once and not before.
        let mut freed = 0;
        wait_for("the I/O thread to finish with a frame", || {
            freed += sender.free_sent_payloads();
            freed != 0
        });
        assert_eq!(freed, 1, "{len} B");
        assert_eq!(sender.free_sent_payloads(), 0);
        assert_eq!(receiver.recv_frame().unwrap().payload.len(), len);
    }
    assert_eq!(sender.unkept_payloads(), 0);
}
