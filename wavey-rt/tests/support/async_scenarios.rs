//! What the `_async` methods promise, checked under any executor: the
//! scenarios know only [`Exec`]. `tests/async_api.rs` runs them on threads
//! with nothing but `std`, `tools/async-check` under tokio and smol.
//!
//! Loopback, no tight times: a scenario that has not ended after
//! [`GENEROUS`] is declared stalled (a lost wake-up), nothing else is timed.

use std::future::Future;
use std::net::{SocketAddr, UdpSocket};
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};
use wavey_rt::client::{ClientConfig, Listener, Receiver, Sender};
use wavey_rt::{MediaLane, Priority, Runtime, RuntimeConfig, SessionConfig};

const GENEROUS: Duration = Duration::from_secs(60);

type Task = Pin<Box<dyn Future<Output = ()> + Send>>;

pub trait Exec: Clone + Send + Sync + 'static {
    /// Runs `task` beside the caller; the returned future ends with it.
    fn spawn(&self, task: Task) -> Task;
    fn sleep(&self, d: Duration) -> Task;
}

/// `fut`, or `None` when `limit` ends first: then `fut` is dropped, however
/// far it had got.
async fn timeout<F: Future>(ex: &impl Exec, limit: Duration, fut: F) -> Option<F::Output> {
    let (mut fut, mut limit) = (pin!(fut), ex.sleep(limit));
    std::future::poll_fn(move |cx| {
        if let Poll::Ready(v) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(v));
        }
        limit.as_mut().poll(cx).map(|()| None)
    })
    .await
}

/// The limit's own wake-up polls `fut` as well, so a result that was there
/// all along, its wake-up lost, shows only in the time it took.
async fn in_time<F: Future>(ex: &impl Exec, what: &str, fut: F) -> F::Output {
    let began = Instant::now();
    let out = timeout(ex, GENEROUS, fut).await;
    match (out, began.elapsed() < GENEROUS) {
        (Some(v), true) => v,
        (Some(_), false) => panic!("lost wake-up: {what} was ready, nobody said so"),
        (None, _) => panic!("stalled: {what}"),
    }
}

/// The next frame. A frame the transport gave up as too late (a machine far
/// too busy for the test) is told apart from one that got stuck here.
async fn next_frame(ex: &impl Exec, receiver: &Receiver) -> Vec<u8> {
    match timeout(ex, GENEROUS / 2, receiver.recv_frame_async()).await {
        Some(obj) => obj.unwrap().payload.to_vec(),
        None => panic!("no frame came: queued {}, {:?}", receiver.queued_frames(), receiver.stats()),
    }
}

fn local() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn config() -> ClientConfig {
    // A long budget and room for every frame: on a busy machine nothing is
    // given up for lateness, so every frame sent has to come out.
    ClientConfig::for_lane(MediaLane::BroadcastIngest, 2_000)
        .with_receive_queue(1_000_000, usize::MAX)
}

/// A sender held to a rate far below what its task produces. [`MANY`] frames
/// of one small datagram are more than its session's window and its queue
/// hold, so the task has to wait, while the receiver has little to do and
/// loses nothing.
fn paced() -> ClientConfig {
    config().with_max_bitrate_bps(30_000_000)
}

const MANY: u32 = 24_000;
const SMALL: usize = 60;

fn payload(sender: u32, frame: u32, len: usize) -> Vec<u8> {
    let mut p = vec![(sender * 31 + frame) as u8; len];
    p[..4].copy_from_slice(&sender.to_le_bytes());
    p[4..8].copy_from_slice(&frame.to_le_bytes());
    p
}

/// The frame number, once the bytes are those `payload` made.
fn check(p: &[u8]) -> (u32, u32) {
    let sender = u32::from_le_bytes(p[..4].try_into().unwrap());
    let frame = u32::from_le_bytes(p[4..8].try_into().unwrap());
    assert_eq!(p, payload(sender, frame, p.len()));
    (sender, frame)
}

/// Contributors and receivers, a task each. The contributors push frames as
/// fast as `send_frame_async` lets them, several queues' worth, so they wait
/// for places again and again; every frame arrives once.
pub async fn frames_flow_and_a_full_queue_is_waited_for(ex: impl Exec) {
    const SENDERS: u32 = 2;
    const FRAMES: u32 = MANY;
    let listener = Arc::new(Listener::bind(local(), config()).unwrap());
    let addr = listener.local_addr();
    let waited = Arc::new(AtomicU64::new(0));
    let open = Arc::new(Mutex::new(Vec::new()));
    let mut tasks = Vec::new();
    for s in 0..SENDERS {
        let (waited, open) = (waited.clone(), open.clone());
        tasks.push(ex.spawn(Box::pin(async move {
            let sender = Sender::connect_async(addr, paced()).await.unwrap();
            for f in 0..FRAMES {
                let mut send = pin!(sender.send_frame_async(Priority::Ref, payload(s, f, SMALL)));
                std::future::poll_fn(|cx| {
                    let r = send.as_mut().poll(cx);
                    waited.fetch_add(u64::from(r.is_pending()), Ordering::Relaxed);
                    r
                })
                .await
                .unwrap();
            }
            // The session has to outlive its last repair.
            open.lock().unwrap().push(sender);
        })));
    }
    for _ in 0..SENDERS {
        let receiver = in_time(&ex, "accept_async", listener.accept_async()).await.unwrap();
        let ex2 = ex.clone();
        tasks.push(ex.spawn(Box::pin(async move {
            let mut seen = vec![false; FRAMES as usize];
            let mut from = None;
            for _ in 0..FRAMES {
                let (sender, frame) = check(&next_frame(&ex2, &receiver).await);
                assert_eq!(*from.get_or_insert(sender), sender);
                assert!(!std::mem::replace(&mut seen[frame as usize], true), "twice");
            }
            assert_eq!(receiver.dropped_frames(), 0);
        })));
    }
    for t in tasks {
        in_time(&ex, "a task", t).await;
    }
    assert!(waited.load(Ordering::Relaxed) > 0, "no sender ever waited: nothing was tested");
}

/// Four tasks with timeouts far shorter than the gaps between frames, and a
/// thread in the blocking call, share one receiver: futures are dropped all
/// the time, with and without a wake-up in hand, and no frame is lost or
/// left lying.
pub async fn cancelled_receives_lose_no_frame(ex: impl Exec) {
    const FRAMES: u64 = 1_200;
    let listener = Listener::bind(local(), config()).unwrap();
    let sender = Sender::connect_async(listener.local_addr(), config()).await.unwrap();
    let receiver = Arc::new(in_time(&ex, "accept", listener.accept_async()).await.unwrap());
    let got = Arc::new(AtomicU64::new(0));
    let sum = Arc::new(AtomicU64::new(0));
    let cancelled = Arc::new(AtomicU64::new(0));
    let take = |got: &AtomicU64, sum: &AtomicU64, p: &[u8]| {
        sum.fetch_add(u64::from(check(p).1), Ordering::Relaxed);
        got.fetch_add(1, Ordering::SeqCst);
    };
    let mut tasks = Vec::new();
    for i in 0..4u64 {
        let (ex2, rx) = (ex.clone(), receiver.clone());
        let (got, sum, cancelled) = (got.clone(), sum.clone(), cancelled.clone());
        tasks.push(ex.spawn(Box::pin(async move {
            let began = Instant::now();
            let mut n = i;
            while got.load(Ordering::SeqCst) < FRAMES {
                assert!(began.elapsed() < GENEROUS, "stalled at {got:?}");
                n = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                let limit = Duration::from_micros((n >> 33) % 700);
                match timeout(&ex2, limit, rx.recv_frame_async()).await {
                    Some(obj) => take(&got, &sum, &obj.unwrap().payload),
                    None => _ = cancelled.fetch_add(1, Ordering::Relaxed),
                }
            }
        })));
    }
    let blocking = {
        let (rx, got, sum) = (receiver.clone(), got.clone(), sum.clone());
        std::thread::spawn(move || {
            while got.load(Ordering::SeqCst) < FRAMES {
                if let Some(obj) = rx.recv_frame_timeout(Duration::from_millis(3)).unwrap() {
                    take(&got, &sum, &obj.payload);
                }
            }
        })
    };
    for f in 0..FRAMES {
        sender.send_frame_async(Priority::Ref, payload(9, f as u32, 900)).await.unwrap();
        if f % 8 == 0 {
            ex.sleep(Duration::from_micros(300)).await;
        }
    }
    for t in tasks {
        in_time(&ex, "a receiving task", t).await;
    }
    blocking.join().unwrap();
    assert_eq!(got.load(Ordering::SeqCst), FRAMES);
    assert_eq!(sum.load(Ordering::SeqCst), FRAMES * (FRAMES - 1) / 2);
    assert!(cancelled.load(Ordering::Relaxed) > 0, "nothing was cancelled");
}

/// A frame whose future is dropped while it waits was not queued; those
/// awaited to the end were.
pub async fn cancelled_sends_queue_nothing(ex: impl Exec) {
    let listener = Listener::bind(local(), config()).unwrap();
    let sender = Sender::connect_async(listener.local_addr(), paced()).await.unwrap();
    let receiver = in_time(&ex, "accept", listener.accept_async()).await.unwrap();
    let (mut sent, mut given_up) = (Vec::new(), 0u32);
    for f in 0..MANY {
        let mut send = Box::pin(sender.send_frame_with_id_async(f, Priority::Ref, payload(1, f, SMALL)));
        // By polls, not by time: an executor's timer may be coarser than
        // the wait for a place.
        let first = std::future::poll_fn(|cx| Poll::Ready(send.as_mut().poll(cx))).await;
        let sent_it = match (first, f % 3) {
            (Poll::Ready(r), _) => Some(r),
            // Given up at once.
            (Poll::Pending, 0) => None,
            // Given up later, often with a wake-up in hand.
            (Poll::Pending, 1) => {
                ex.sleep(Duration::from_micros(300)).await;
                None
            }
            (Poll::Pending, _) => Some(in_time(&ex, "send_frame_with_id_async", send).await),
        };
        match sent_it {
            Some(r) => {
                r.unwrap();
                sent.push(f);
            }
            None => given_up += 1,
        }
    }
    let mut got = Vec::new();
    while got.len() < sent.len() {
        got.push(check(&next_frame(&ex, &receiver).await).1);
    }
    got.sort_unstable();
    assert_eq!(got, sent);
    assert!(given_up > 0, "the queue was never full: nothing was tested");
    ex.sleep(Duration::from_millis(50)).await;
    assert_eq!(receiver.queued_frames(), 0, "a frame given up arrived");
}

/// `connect_async` to a peer that never answers ends by itself, without a
/// timer of the executor; dropped, it lets go of its socket.
pub async fn a_connect_that_fails_or_is_dropped_cleans_up(ex: impl Exec) {
    let silent = UdpSocket::bind(local()).unwrap();
    let peer = silent.local_addr().unwrap();
    let cfg = config().with_handshake_timeout(Duration::from_millis(150));
    let err = in_time(&ex, "the handshake timeout", Sender::connect_async(peer, cfg))
        .await
        .err()
        .expect("nobody answered");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

    let port = UdpSocket::bind(local()).unwrap().local_addr().unwrap();
    let cfg = config().with_bind_addr(port).with_handshake_timeout(Duration::from_secs(600));
    let attempt = Sender::connect_async(peer, cfg);
    assert!(timeout(&ex, Duration::from_millis(20), attempt).await.is_none());
    let began = Instant::now();
    while UdpSocket::bind(port).is_err() {
        assert!(began.elapsed() < GENEROUS, "the I/O thread still holds {port}");
        ex.sleep(Duration::from_millis(5)).await;
    }
}

/// Closing the listener ends every waiting task, after what was queued.
pub async fn a_closed_listener_ends_the_waiting_tasks(ex: impl Exec) {
    let listener = Listener::bind(local(), config()).unwrap();
    let sender = Sender::connect_async(listener.local_addr(), config()).await.unwrap();
    let receiver: Arc<Receiver> =
        Arc::new(in_time(&ex, "accept", listener.accept_async()).await.unwrap());
    sender.send_frame(Priority::Idr, payload(3, 0, 5_000)).unwrap();
    let ended = Arc::new(AtomicU64::new(0));
    let frames = Arc::new(AtomicU64::new(0));
    let tasks: Vec<_> = (0..3)
        .map(|_| {
            let (rx, ended, frames) = (receiver.clone(), ended.clone(), frames.clone());
            ex.spawn(Box::pin(async move {
                loop {
                    match rx.recv_frame_async().await {
                        Ok(_) => _ = frames.fetch_add(1, Ordering::SeqCst),
                        Err(e) => {
                            assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
                            ended.fetch_add(1, Ordering::SeqCst);
                            return;
                        }
                    }
                }
            }))
        })
        .collect();
    let began = Instant::now();
    while frames.load(Ordering::SeqCst) == 0 {
        assert!(began.elapsed() < GENEROUS);
        ex.sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(ended.load(Ordering::SeqCst), 0);
    listener.close();
    for t in tasks {
        in_time(&ex, "the end of a receiver", t).await;
    }
    assert_eq!(ended.load(Ordering::SeqCst), 3);
}

/// The runtime's side: sessions added, asked about and given up; frames that
/// wait for room; connections accepted.
pub async fn a_runtime_serves_tasks(ex: impl Exec) {
    let mut rc = RuntimeConfig::shards(2);
    rc.listen = Some(SessionConfig::broadcast_video(80_000));
    let rt = Arc::new(Runtime::bind_with(local(), rc).unwrap());
    let sink = UdpSocket::bind(local()).unwrap();
    let peer = sink.local_addr().unwrap();
    let session = |id: u32| {
        let mut cfg = SessionConfig::broadcast_video(80_000);
        cfg.peer_conn_id = id;
        cfg.ring_slots = 1_024;
        cfg
    };

    // Half of these futures are dropped after one poll, that is before,
    // while or after the shard creates the session.
    let mut kept = Vec::new();
    for i in 0..200u32 {
        let add = rt.add_session_balanced_async(peer, session(i + 1));
        if i % 2 == 0 {
            kept.push(in_time(&ex, "add_session_balanced_async", add).await.unwrap());
        } else {
            _ = timeout(&ex, Duration::from_micros(u64::from(i % 7) * 10), add)
                .await
                .map(|r| kept.push(r.unwrap()));
        }
    }
    for &(shard, id) in &kept {
        assert_eq!(rt.shard_of(id), shard);
        let stats = in_time(&ex, "session_stats_async", rt.session_stats_async(shard, id)).await;
        assert!(stats.is_some(), "session {id} is missing");
    }
    let began = Instant::now();
    while rt.stats().sessions != kept.len() as u64 {
        assert!(began.elapsed() < GENEROUS, "{} sessions for {}", rt.stats().sessions, kept.len());
        ex.sleep(Duration::from_millis(1)).await;
    }
    assert!(in_time(&ex, "engine_stats_async", rt.engine_stats_async(1)).await.is_some());
    assert!(rt.engine_stats_async(99).await.is_none());
    // The places of the sessions given up are used again, and a broadcast
    // reaches exactly the sessions there are.
    let more = in_time(&ex, "add_session_async", rt.add_session_async(0, peer, session(900))).await;
    kept.push((0, more.unwrap()));
    let before = rt.rejected_frames();
    assert_eq!(rt.try_broadcast_frame(1, Priority::Idr, vec![7u8; 900].into()), 2);
    let began = Instant::now();
    while rt.stats().pending_broadcasts != 0 {
        assert!(began.elapsed() < GENEROUS);
        ex.sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(rt.rejected_frames(), before, "the broadcast went to a session that is gone");

    // Eight tasks submit more than queue and budget hold at a time.
    let taken = rt.stats().commands;
    let tasks: Vec<_> = (0..8u32)
        .map(|t| {
            let (rt, (shard, id)) = (rt.clone(), kept[t as usize]);
            ex.spawn(Box::pin(async move {
                for f in 0..200u32 {
                    rt.send_frame_async(shard, id, 1_000 + f, Priority::Audio, vec![t as u8; 1_000_000])
                        .await
                        .unwrap();
                }
            }))
        })
        .collect();
    for t in tasks {
        in_time(&ex, "send_frame_async", t).await;
    }
    let began = Instant::now();
    while rt.stats().commands < taken + 1_600 {
        assert!(began.elapsed() < GENEROUS);
        ex.sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(rt.rejected_commands(), 0, "waiting is not a refusal");
    // Handed to the shard is not sent. Nobody acknowledges anything here, so
    // a session has room for one such frame at a time; it dropped the rest,
    // and that is counted.
    assert!(rt.rejected_frames() > before, "the documentation of send_frame_async is wrong");
    let too_big = rt.send_frame_async(0, kept[0].1, 5, Priority::Ref, vec![0; 40 << 20]).await;
    assert_eq!(too_big.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);

    // Connections.
    let done = Arc::new(AtomicBool::new(false));
    let acceptor = {
        let (rt, done) = (rt.clone(), done.clone());
        ex.spawn(Box::pin(async move {
            for _ in 0..3 {
                rt.accept_async().await.expect("listening");
            }
            done.store(true, Ordering::SeqCst);
        }))
    };
    let mut senders = Vec::new();
    for _ in 0..3 {
        senders.push(Sender::connect_async(rt.local_addr(), config()).await.unwrap());
    }
    in_time(&ex, "accept_async", acceptor).await;
    assert!(done.load(Ordering::SeqCst));
    let deaf = Runtime::bind(local(), 1).unwrap();
    assert!(deaf.accept_async().await.is_none());
}

/// Sessions under ids the caller chose. An id in use is refused, and giving
/// up on such a request leaves the session that has it alone; after a
/// timeout the same id can be asked for again at once.
pub async fn a_chosen_id_names_one_session(ex: impl Exec) {
    let rt = Runtime::bind(local(), 2).unwrap();
    let sink = UdpSocket::bind(local()).unwrap();
    let peer = sink.local_addr().unwrap();
    let session = || {
        let mut cfg = SessionConfig::broadcast_video(80_000);
        cfg.peer_conn_id = 1;
        cfg.ring_slots = 1_024;
        cfg
    };
    let add = |id| rt.add_session_with_id_async(id, peer, session());
    let stats = |id| rt.session_stats_async(rt.shard_of(id), id);

    let shard = in_time(&ex, "add_session_with_id_async", add(4_242)).await.unwrap();
    rt.send_frame_async(shard, 4_242, 1, Priority::Idr, vec![1; 3_000]).await.unwrap();
    let began = Instant::now();
    while in_time(&ex, "session_stats_async", stats(4_242)).await.unwrap().pkts_sent == 0 {
        assert!(began.elapsed() < GENEROUS);
        ex.sleep(Duration::from_millis(1)).await;
    }
    for i in 0..40u32 {
        // Dropped before, while or after the shard looks at it.
        if let Some(r) = timeout(&ex, Duration::from_micros(u64::from(i % 5) * 20), add(4_242)).await {
            assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        }
        assert!(stats(4_242).await.unwrap().pkts_sent > 0, "another session took its place");

        let id = 10_000 + i;
        if timeout(&ex, Duration::from_micros(u64::from(i % 5) * 20), add(id)).await.is_none() {
            in_time(&ex, "the second attempt", add(id)).await.expect("the first left nothing");
        }
        assert!(stats(id).await.is_some());
    }
    let began = Instant::now();
    while rt.stats().sessions != 41 {
        assert!(began.elapsed() < GENEROUS, "{} sessions", rt.stats().sessions);
        ex.sleep(Duration::from_millis(1)).await;
    }
    for i in 0..40 {
        assert!(stats(10_000 + i).await.is_some(), "the clean-up of the first attempt took the second");
    }
}

/// Compiles only if the futures can move between an executor's threads.
#[allow(dead_code)]
fn futures_are_send(s: &Sender, l: &Listener, r: &Receiver, rt: &Runtime) {
    fn send<T: Send>(_: T) {}
    send(Sender::connect_async(local(), config()));
    send(s.send_frame_async(Priority::Ref, Vec::new()));
    send(l.accept_async());
    send(r.recv_frame_async());
    send(rt.accept_async());
    send(rt.send_frame_async(0, 0, 0, Priority::Ref, Vec::new()));
    send(rt.add_session_async(0, local(), SessionConfig::broadcast_video(1)));
    send(rt.session_stats_async(0, 0));
}
