//! `wavey_rt::Runtime` over loopback: shards on one port, shared-payload
//! sends and broadcasts, coalesced wake-ups, listening, placement.
//!
//! Nothing here asserts a tight time: deadlines are tens of seconds and
//! only decide when a stalled run is declared failed.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use wavey_rt::{
    FecMode, FrameReassembler, Priority, ReassembledObject, Runtime, RuntimeConfig, SessionConfig,
    SessionCrypto,
};
use wavey_rt_mio::os::udp::{self, Buffer};
use wavey_rt_mio::{Engine, Events, Poll, Token};

const GENEROUS: Duration = Duration::from_secs(40);

fn local() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

/// A receiving engine driven by the test thread, with every session's
/// frames reassembled and kept in arrival order.
struct Edge {
    poll: Poll,
    events: Events,
    eng: Engine,
    reasm: FrameReassembler,
    frames: HashMap<u32, Vec<ReassembledObject>>,
}

impl Edge {
    fn new() -> Self {
        let poll = Poll::new().unwrap();
        let eng = Engine::bind(poll.registry(), Token(1), local(), false).unwrap();
        Self {
            poll,
            events: Events::with_capacity(256),
            eng,
            reasm: FrameReassembler::new(4096),
            frames: HashMap::new(),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.eng.local_addr()
    }

    /// One service pass, delivery of everything ready, and a short wait.
    fn pump(&mut self) {
        let now = Instant::now();
        let _ = self.eng.service(now);
        let (reasm, frames) = (&mut self.reasm, &mut self.frames);
        while self.eng.drain_ready(now, 64, usize::MAX, |cid, meta, data| {
            if let Some(obj) = reasm.push(meta, data) {
                frames.entry(cid).or_default().push(obj);
            }
        }) != 0
        {}
        let _ = self.poll.poll(&mut self.events, Some(Duration::from_millis(1)));
    }

    fn pump_until(&mut self, what: &str, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + GENEROUS;
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.pump();
        }
    }

    fn count(&self, cid: u32) -> usize {
        self.frames.get(&cid).map_or(0, Vec::len)
    }
}

fn pattern(session: u32, frame: u32, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u32).wrapping_mul(31).wrapping_add(session * 7 + frame * 13) as u8)
        .collect()
}

/// Pure ARQ with a long playout budget: a lost datagram is recovered only
/// if the receiver's NAK reaches the session that sent it.
fn arq(peer_conn_id: u32) -> SessionConfig {
    SessionConfig {
        peer_conn_id,
        latency_us: 1_500_000,
        fec_mode: FecMode::Off,
        ring_slots: 2_048,
        ..SessionConfig::default()
    }
}

/// Forwards runtime -> edge, dropping every `drop_every`-th datagram, and
/// edge -> runtime untouched. Returns the proxy's address.
fn lossy_proxy(
    runtime: SocketAddr,
    edge: SocketAddr,
    drop_every: u64,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
) -> (SocketAddr, thread::JoinHandle<()>) {
    let sock = UdpSocket::bind(local()).unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let addr = sock.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let mut seen = 0u64;
        while !stop.load(Ordering::Relaxed) {
            let Ok((n, from)) = sock.recv_from(&mut buf) else {
                continue;
            };
            if from == edge {
                let _ = sock.send_to(&buf[..n], runtime);
            } else {
                seen += 1;
                if seen % drop_every == 0 {
                    dropped.fetch_add(1, Ordering::Relaxed);
                } else {
                    let _ = sock.send_to(&buf[..n], edge);
                }
            }
        }
    });
    (addr, handle)
}

/// Four shards on ONE port, sixteen sessions spread over them, one datagram
/// in nine lost on the way out and no FEC: every frame of every session
/// must still arrive, which takes each session's NAKs reaching the shard
/// that owns the session. The kernel does that steering on Linux; elsewhere
/// (macOS) the shard that reads a datagram forwards it to its owner.
///
/// Before the shards shared a `ShardGroup` this could not pass: with a
/// fixed port the kernel handed each datagram to whichever socket it liked
/// (on macOS: all of them to one), the other shards' sessions never saw an
/// ACK or a NAK and retransmitted nothing.
#[test]
fn four_shards_on_one_port_recover_loss_on_every_session() {
    const SESSIONS: u32 = 16;
    const FRAMES: u32 = 12;
    const LEN: usize = 8_000;

    let rt = Runtime::bind(local(), 4).unwrap();
    assert_eq!(rt.shard_count(), 4);
    let rt_addr = rt.local_addr();
    for shard in 0..4 {
        assert_eq!(rt.shard_addr(shard), Some(rt_addr), "one port for all shards");
    }

    let mut edge = Edge::new();
    let stop = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicU64::new(0));
    let (proxy, proxy_thread) =
        lossy_proxy(rt_addr, edge.addr(), 9, stop.clone(), dropped.clone());

    // (shard, runtime-side id, edge-side id)
    let mut sessions = Vec::new();
    for i in 0..SESSIONS {
        let edge_id = 1_000 + i;
        let (shard, id) = match i % 3 {
            // The caller names the shard.
            0 => {
                let shard = (i as usize / 3) % 4;
                (shard, rt.add_session(shard, proxy, arq(edge_id)))
            }
            // The runtime picks the least-loaded shard.
            1 => rt.add_session_balanced(proxy, arq(edge_id)).unwrap(),
            // The caller names the connection id; its owner follows from it.
            _ => {
                let id = 0x00C0_FFEE + i * 7;
                let shard = rt.add_session_with_id(id, proxy, arq(edge_id)).unwrap();
                assert_eq!(shard, rt.shard_of(id));
                (shard, id)
            }
        };
        assert_eq!(rt.shard_of(id), shard, "id {id:#x} is steered to its shard");
        edge.eng.add_session(proxy, arq(id), Some(edge_id));
        sessions.push((shard, id, edge_id));
    }
    let used: std::collections::HashSet<usize> = sessions.iter().map(|s| s.0).collect();
    assert_eq!(used.len(), 4, "sessions on every shard");

    for frame in 0..FRAMES {
        for (i, &(shard, id, _)) in sessions.iter().enumerate() {
            assert!(rt.try_send_frame(
                shard,
                id,
                frame,
                Priority::Ref,
                pattern(i as u32, frame, LEN)
            ));
        }
        for _ in 0..5 {
            edge.pump();
        }
    }

    edge.pump_until("every frame on every session", |e| {
        sessions.iter().all(|s| e.count(s.2) >= FRAMES as usize)
    });
    assert!(dropped.load(Ordering::Relaxed) > 50, "the proxy dropped datagrams");

    let mut rexmit = 0;
    let (mut forwarded, mut received) = (0, 0);
    for (i, &(shard, id, edge_id)) in sessions.iter().enumerate() {
        let got = &edge.frames[&edge_id];
        assert_eq!(got.len(), FRAMES as usize, "session {i}");
        for (frame, obj) in got.iter().enumerate() {
            assert_eq!(obj.frame_id, frame as u32, "session {i} order");
            assert_eq!(
                obj.payload,
                pattern(i as u32, frame as u32, LEN),
                "session {i} frame {frame}"
            );
        }
        let stats = rt.session_stats(shard, id).expect("session exists");
        assert!(
            stats.feedback_recv > 0,
            "session {i} on shard {shard} never heard from its peer"
        );
        rexmit += stats.pkts_rexmit;
    }
    assert!(rexmit > 0, "losses were repaired by retransmission");
    for shard in 0..4 {
        let io = rt.engine_stats(shard).unwrap();
        forwarded += io.shard_forwarded;
        received += io.shard_received;
        assert_eq!(io.shard_dropped, 0);
    }
    if rt.kernel_steering() {
        // Linux: each datagram went straight to its owner's socket.
        assert_eq!(forwarded, 0, "the kernel steered every datagram");
    } else {
        // One socket gets everything and hands three quarters over.
        assert!(forwarded > 0 && forwarded == received);
    }
    // A caller-chosen id that belongs to another shard cannot be forced
    // onto the wrong one: the runtime always routes it to its owner.
    let foreign = (1..5).map(|k| 0x0BAD_0000 + k).find(|id| rt.shard_of(*id) == 3).unwrap();
    assert_eq!(rt.add_session_with_id(foreign, proxy, arq(1)).unwrap(), 3);

    stop.store(true, Ordering::Relaxed);
    proxy_thread.join().unwrap();
    rt.shutdown();
}

fn keyed(peer_conn_id: u32) -> SessionConfig {
    SessionConfig {
        peer_conn_id,
        latency_us: 300_000,
        ring_slots: 2_048,
        crypto: None,
        ..SessionConfig::default()
    }
}

/// Runtime sessions paired with sessions of `edge`, each direction keyed.
fn pair(rt: &Runtime, edge: &mut Edge, n: u32, shards: usize) -> Vec<(usize, u32, u32)> {
    (0..n)
        .map(|i| {
            let edge_id = 5_000 + i;
            let shard = i as usize % shards;
            let mut cfg = keyed(edge_id);
            cfg.crypto = Some(SessionCrypto::from_keys([3; 32], [4; 32]));
            let id = rt.add_session(shard, edge.addr(), cfg);
            let mut back = keyed(id);
            back.crypto = Some(SessionCrypto::from_keys([4; 32], [3; 32]));
            edge.eng.add_session(rt.local_addr(), back, Some(edge_id));
            (shard, id, edge_id)
        })
        .collect()
}

/// A broadcast reaches every session of every shard from one shared
/// buffer, spread over several loop passes, and frames keep the order they
/// were submitted in on every session: a frame sent to one session right
/// behind a broadcast is delivered after it, although the broadcast has
/// not reached that session yet when the frame is taken from the queue.
#[test]
fn broadcast_shares_one_buffer_and_keeps_frame_order() {
    const SESSIONS: u32 = 96;
    let rt = Runtime::bind(local(), 2).unwrap();
    let mut edge = Edge::new();
    let sessions = pair(&rt, &mut edge, SESSIONS, 2);

    let big: Arc<[u8]> = pattern(1, 1, 30_000).into();
    let small: Arc<[u8]> = pattern(2, 2, 200).into();
    // The last session of each shard is the furthest from the cursor.
    let tail: Vec<_> = sessions.iter().rev().take(2).copied().collect();

    assert_eq!(rt.try_broadcast_frame(0, Priority::Idr, big.clone()), 2);
    for &(shard, id, _) in &tail {
        assert!(rt.try_send_frame(shard, id, 1, Priority::Ref, pattern(9, 9, 5_000)));
        assert!(rt.try_send_frame(shard, id, 2, Priority::Audio, pattern(8, 8, 90)));
    }
    assert_eq!(rt.try_broadcast_frame(3, Priority::Audio, small.clone()), 2);

    edge.pump_until("the broadcasts on every session", |e| {
        sessions.iter().all(|s| {
            let want = if tail.contains(s) { 4 } else { 2 };
            e.count(s.2) >= want
        })
    });
    // Nothing more arrives (no frame twice).
    for _ in 0..50 {
        edge.pump();
    }
    for s in &sessions {
        let got = &edge.frames[&s.2];
        let ids: Vec<u32> = got.iter().map(|o| o.frame_id).collect();
        if tail.contains(s) {
            assert_eq!(ids, [0, 1, 2, 3], "submission order on session {:#x}", s.1);
            assert_eq!(got[1].payload, pattern(9, 9, 5_000));
            assert_eq!(got[2].payload, pattern(8, 8, 90));
        } else {
            assert_eq!(ids, [0, 3]);
        }
        assert_eq!(got[0].payload[..], big[..]);
        assert_eq!(got.last().unwrap().payload[..], small[..]);
    }

    let stats = rt.stats();
    assert_eq!(stats.sessions, u64::from(SESSIONS));
    assert_eq!(stats.rejected_frames, 0);
    // 48 sessions x 23 datagrams per shard is more than one slice of work.
    assert!(
        stats.broadcast_slices >= 6,
        "the broadcast was queued in {} slices",
        stats.broadcast_slices
    );
    drop(rt);
    // The sessions held the only other references to the frames.
    assert_eq!(Arc::strong_count(&big), 1);
    assert_eq!(Arc::strong_count(&small), 1);
}

/// `EngineConfig::max_train_bytes` reaches the engines of a runtime.
#[test]
fn a_broadcast_leaves_in_trains_no_longer_than_configured() {
    let trains = |most: u32| {
        let mut cfg = RuntimeConfig::shards(2);
        cfg.engine.max_train_bytes = most;
        let rt = Runtime::bind_with(local(), cfg).unwrap();
        let mut edge = Edge::new();
        let pairs = pair(&rt, &mut edge, 4, 2);
        let payload = pattern(0, 0, 30 * 1316);
        for f in 0..4 {
            rt.broadcast_frame(f, Priority::Idr, Arc::from(&payload[..]));
        }
        edge.pump_until("4 frames for everybody", |e| {
            pairs.iter().all(|&(_, _, id)| e.count(id) == 4)
        });
        for &(_, _, id) in &pairs {
            assert!(edge.frames[&id].iter().all(|f| f.payload == payload));
        }
        let io: Vec<_> = (0..2).map(|s| rt.engine_stats(s).unwrap()).collect();
        let sum = |f: fn(&wavey_rt::EngineStats) -> u64| io.iter().map(f).sum::<u64>();
        (sum(|s| s.gso_segments), sum(|s| s.gso_trains))
    };
    let (in_them, short) = trains(5_000);
    let (in_long, long) = trains(0);
    if cfg!(target_os = "linux") {
        assert!(in_them >= 4 * 4 * 29, "{in_them} in {short}");
        assert!(in_them <= 3 * short, "{in_them} in {short}");
        assert!(in_long > 8 * long, "{in_long} in {long}");
    }
}

/// The application can have the buffer of a broadcast back, to fill it again,
/// as soon as every shard has finished with it.
#[test]
fn a_broadcast_buffer_can_be_used_again() {
    let rt = Runtime::bind(local(), 3).unwrap();
    let mut buffer: Arc<[u8]> = vec![0; 20_000].into();
    for f in 0..10u32 {
        Arc::get_mut(&mut buffer).expect("nobody else has it")[0] = f as u8;
        assert_eq!(rt.try_broadcast_frame(f, Priority::Audio, buffer.clone()), 3);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut freed = 0;
        while Arc::strong_count(&buffer) != 1 {
            assert!(Instant::now() < deadline, "{freed} of 3 handles freed");
            freed += rt.free_sent_payloads();
            thread::yield_now();
        }
        assert_eq!(freed, 3);
    }
    assert_eq!(rt.stats().unkept_payloads, 0);
}

/// A sink that notes when the first datagram of each frame arrived.
fn frame_sink(frames: usize) -> (SocketAddr, Arc<Vec<AtomicU64>>, Arc<AtomicBool>, thread::JoinHandle<()>, Instant) {
    let sock = UdpSocket::bind(local()).unwrap();
    let _ = udp::set_buffer_size(&sock, Buffer::Receive, 8 * 1024 * 1024);
    sock.set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let addr = sock.local_addr().unwrap();
    let seen: Arc<Vec<AtomicU64>> = Arc::new((0..frames).map(|_| AtomicU64::new(0)).collect());
    let stop = Arc::new(AtomicBool::new(false));
    let epoch = Instant::now();
    let (t_seen, t_stop) = (seen.clone(), stop.clone());
    let handle = thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while !t_stop.load(Ordering::Relaxed) {
            let Ok(n) = sock.recv(&mut buf) else {
                continue;
            };
            // SourceData (type 0 in bits 3..6 of byte 0) carries its frame
            // id in bytes 16..20.
            if n < 24 || (buf[0] >> 3) & 7 != 0 {
                continue;
            }
            let frame = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]) as usize;
            if let Some(cell) = t_seen.get(frame) {
                if cell.load(Ordering::Relaxed) == 0 {
                    cell.store(epoch.elapsed().as_micros() as u64 + 1, Ordering::Relaxed);
                }
            }
        }
    });
    (addr, seen, stop, handle, epoch)
}

/// What a [`viewer_sink`] notes for the first source datagram of each
/// `(frame, viewer)`.
#[derive(Clone, Copy)]
enum Note {
    /// Its number among all source datagrams, counted from 1.
    Order,
    /// Microseconds since the sink started, plus 1.
    Time,
}

struct ViewerSink {
    addr: SocketAddr,
    /// Source datagrams received so far.
    source: Arc<AtomicU64>,
    seen: Arc<Vec<AtomicU64>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    epoch: Instant,
    viewers: usize,
}

impl ViewerSink {
    /// The note for `frame` on `viewer` (from 0); 0 while not seen.
    fn at(&self, frame: usize, viewer: usize) -> u64 {
        self.seen[frame * self.viewers + viewer].load(Ordering::Relaxed)
    }

    /// Viewers that have seen `frame`.
    fn reached(&self, frame: usize) -> usize {
        (0..self.viewers).filter(|&v| self.at(frame, v) != 0).count()
    }

    fn micros(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64 + 1
    }

    fn finish(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

/// Past `net.core.rmem_max`, where the kernel lets us (CAP_NET_ADMIN): the
/// sink then loses little or nothing of a broadcast's burst.
#[cfg(target_os = "linux")]
fn force_receive_buffer(sock: &UdpSocket) {
    use wavey_rt_mio::os::libc::{SOL_SOCKET, SO_RCVBUFFORCE};
    let _ = udp::set_option(sock, SOL_SOCKET, SO_RCVBUFFORCE, 64 * 1024 * 1024);
}

#[cfg(not(target_os = "linux"))]
fn force_receive_buffer(_sock: &UdpSocket) {}

/// A sink for many viewers. The viewer is the `peer_conn_id` of its
/// session, counted from 1.
fn viewer_sink(frames: usize, viewers: usize, note: Note) -> ViewerSink {
    let sock = UdpSocket::bind(local()).unwrap();
    let _ = udp::set_buffer_size(&sock, Buffer::Receive, 8 * 1024 * 1024);
    force_receive_buffer(&sock);
    sock.set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let addr = sock.local_addr().unwrap();
    let source = Arc::new(AtomicU64::new(0));
    let t_source = source.clone();
    let seen: Arc<Vec<AtomicU64>> =
        Arc::new((0..frames * viewers).map(|_| AtomicU64::new(0)).collect());
    let stop = Arc::new(AtomicBool::new(false));
    let (t_seen, t_stop) = (seen.clone(), stop.clone());
    let epoch = Instant::now();
    let handle = thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let mut arrivals = 0u64;
        while !t_stop.load(Ordering::Relaxed) {
            let Ok(n) = sock.recv(&mut buf) else {
                continue;
            };
            // SourceData: connection id in bytes 4..8, frame id in 16..20.
            if n < 24 || (buf[0] >> 3) & 7 != 0 {
                continue;
            }
            arrivals += 1;
            t_source.store(arrivals, Ordering::Relaxed);
            let viewer = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
            let frame = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]) as usize;
            if viewer == 0 || viewer > viewers || frame >= frames {
                continue;
            }
            let cell = &t_seen[frame * viewers + viewer - 1];
            if cell.load(Ordering::Relaxed) == 0 {
                let value = match note {
                    Note::Order => arrivals,
                    Note::Time => epoch.elapsed().as_micros() as u64 + 1,
                };
                cell.store(value, Ordering::Relaxed);
            }
        }
    });
    ViewerSink {
        addr,
        source,
        seen,
        stop,
        thread: Some(handle),
        epoch,
        viewers,
    }
}

fn viewer(peer_conn_id: u32) -> SessionConfig {
    let mut cfg = SessionConfig::broadcast_video(80_000);
    cfg.max_bw_bps = 4_000_000_000;
    cfg.ring_slots = 1_024;
    cfg.peer_conn_id = peer_conn_id;
    cfg
}

/// An audio frame broadcast right behind a video frame is on the wire for
/// the first viewers while the video frame is still on its way to the
/// last ones. A broadcast used to be queued on a session only when the
/// one before it had been queued on every session, so the audio left
/// after the last viewer's video.
///
/// That everything is sent is read from the sessions' counters; the sink
/// tells the order. One round that shows it is enough, since waiting for
/// the large frame would show in all of them, and a busy machine may spoil
/// a round: this thread loses the CPU between the two calls and the large
/// frame is done before the small one exists, or the sink is not read in
/// time and loses datagrams.
#[test]
fn a_small_broadcast_behind_a_large_one_does_not_wait_for_it() {
    const VIEWERS: usize = 120;
    const LEN: usize = 60_000;
    const ROUNDS: usize = 40;
    let mut sink = viewer_sink(2 * ROUNDS, VIEWERS, Note::Order);
    let rt = Runtime::bind(local(), 1).unwrap();
    let ids: Vec<u32> = (0..VIEWERS)
        .map(|i| {
            let mut cfg = viewer(i as u32 + 1);
            // Room for all rounds: nothing here acknowledges them.
            cfg.ring_slots = 4_096;
            rt.add_session(0, sink.addr, cfg)
        })
        .collect();
    let video: Arc<[u8]> = pattern(1, 0, LEN).into();
    let audio: Arc<[u8]> = pattern(1, 1, 80).into();
    let packets = LEN.div_ceil(viewer(1).max_payload) as u64 + 1;

    let deadline = Instant::now() + GENEROUS;
    let mut spoiled = Vec::new();
    let shown = (0..ROUNDS).any(|round| {
        let (big, small) = (2 * round, 2 * round + 1);
        let before = sink.source.load(Ordering::Relaxed);
        assert_eq!(rt.try_broadcast_frame(big as u32, Priority::Ref, video.clone()), 1);
        assert_eq!(rt.try_broadcast_frame(small as u32, Priority::Audio, audio.clone()), 1);
        let want = packets * (round as u64 + 1);
        while ids.iter().any(|&id| rt.session_stats(0, id).unwrap().pkts_sent < want) {
            assert!(Instant::now() < deadline, "the broadcasts were not sent");
            thread::sleep(Duration::from_millis(1));
        }
        // Time for the sink to read what crossed loopback.
        thread::sleep(Duration::from_millis(100));

        let arrived = sink.source.load(Ordering::Relaxed) - before;
        if arrived >= packets * VIEWERS as u64 {
            // Order on each viewer, in every round the sink saw whole: its
            // video began before its audio arrived.
            for v in 0..VIEWERS {
                let (vid, aud) = (sink.at(big, v), sink.at(small, v));
                assert!(vid < aud, "round {round}, viewer {v}: audio first");
            }
        }
        let video_last = (0..VIEWERS).map(|v| sink.at(big, v)).max().unwrap();
        let heard = sink.reached(small);
        let early = (0..VIEWERS)
            .filter(|&v| sink.at(small, v) != 0 && sink.at(small, v) < video_last)
            .count();
        spoiled.push((early, heard));
        early >= VIEWERS / 2
    });
    sink.finish();
    assert!(
        shown,
        "in no round had half of the {VIEWERS} viewers the audio before the video reached the \
         last one; (early, heard) by round: {spoiled:?}"
    );
    assert_eq!(rt.stats().rejected_frames, 0);
}

/// `bind` takes any count, as it did before the shards shared a port, so a
/// program that asks for one shard per hardware thread starts on a machine
/// with more than 64. The limit of the shared port is an error only where
/// it is documented as one: in an explicit configuration.
#[test]
fn bind_caps_the_shard_count_and_bind_with_refuses_it() {
    let rt = Runtime::bind(local(), 65).unwrap();
    assert_eq!(rt.shard_count(), 64);
    // Shard numbers wrap, so callers that count to 65 still reach a shard.
    let mut edge = Edge::new();
    let id = rt.add_session(64, edge.addr(), SessionConfig::default());
    assert_eq!(rt.shard_of(id), 0);
    assert!(rt.try_send_frame(64, id, 0, Priority::Ref, vec![1; 100]));
    edge.pump();
    drop(rt);
    let refused = Runtime::bind_with(local(), RuntimeConfig::shards(65)).err();
    assert_eq!(refused.unwrap().kind(), std::io::ErrorKind::InvalidInput);
}

/// The application submits four broadcasts for every one the shard gets
/// done with, whatever the speed of the machine. What the shard cannot
/// send in time it must refuse or drop, visibly, instead of queueing it:
/// the backlog stays within its limit, no viewer gets a frame later than
/// the start deadline plus the fan-outs in progress, every viewer misses
/// the same frames, and the shard is quiet soon after the application
/// stops. Before the bound every frame was accepted and sent, the last
/// ones tens of seconds late.
#[test]
fn broadcasts_faster_than_the_fan_out_are_refused_or_dropped_not_delayed() {
    const VIEWERS: usize = 40;
    const FRAMES: usize = 400;
    const LEN: usize = 60_000;
    let mut sink = viewer_sink(FRAMES, VIEWERS, Note::Time);
    let start = |max_wait: Duration| {
        let mut config = RuntimeConfig::shards(1);
        config.broadcast_max_wait = max_wait;
        let backlog = config.broadcast_backlog as u64;
        let rt = Runtime::bind_with(local(), config).unwrap();
        let ids: Vec<u32> = (0..VIEWERS)
            .map(|i| {
                let mut cfg = viewer(i as u32 + 1);
                // Room for every frame of the test: the sink acknowledges
                // nothing, and a session whose ring is full refuses frames
                // at next to no cost, which would hide the overload.
                cfg.ring_slots = 32_768;
                rt.add_session(0, sink.addr, cfg)
            })
            .collect();
        (rt, ids, backlog)
    };
    let frame: Arc<[u8]> = pattern(3, 3, LEN).into();
    let wait_for = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + GENEROUS;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_micros(200));
        }
    };

    // Broadcasts one at a time: how long a fan-out takes here and now, and
    // how many packets of it a viewer is sent.
    const ALONE: usize = 4;
    let (rt, ids, _) = start(Duration::MAX);
    let mut alone: Vec<Duration> = (0..ALONE)
        .map(|f| {
            let began = Instant::now();
            // Frame ids the sink does not note.
            let id = (FRAMES + f) as u32;
            assert_eq!(rt.try_broadcast_frame(id, Priority::Ref, frame.clone()), 1);
            wait_for("a broadcast on its own", &|| rt.stats().pending_broadcasts == 0);
            began.elapsed()
        })
        .collect();
    alone.sort_unstable();
    let (fastest, slowest) = (alone[0], alone[ALONE - 1]);
    let sent = |rt: &Runtime, id: u32| rt.session_stats(0, id).unwrap().pkts_sent;
    wait_for("the packets of the lone broadcasts", &|| {
        let n = sent(&rt, ids[0]);
        n >= (ALONE * LEN / 1_400) as u64
            && n % ALONE as u64 == 0
            && ids.iter().all(|&id| sent(&rt, id) == n)
    });
    let per_frame = sent(&rt, ids[0]) / ALONE as u64;
    drop(rt);

    // A full backlog takes 64 fan-outs; a frame may wait for about eight.
    let max_wait = fastest * 8;
    let (rt, ids, backlog) = start(max_wait);
    let mut submitted_at = vec![0u64; FRAMES];
    let (mut accepted, mut peak_pending) = (0u64, 0u64);
    for f in 0..FRAMES {
        wait_for("the shard to get on", &|| {
            let done = accepted - rt.stats().pending_broadcasts;
            f as u64 <= backlog + 8 + 4 * done
        });
        submitted_at[f] = sink.micros();
        accepted += rt.try_broadcast_frame(f as u32, Priority::Ref, frame.clone()) as u64;
        peak_pending = peak_pending.max(rt.stats().pending_broadcasts);
    }
    let stopped = Instant::now();
    wait_for("the shard to finish", &|| rt.stats().pending_broadcasts == 0);
    let drained = stopped.elapsed();

    let stats = rt.stats();
    let refused = FRAMES as u64 - accepted;
    let sent_frames = accepted - stats.dropped_broadcasts;
    assert_eq!(stats.rejected_commands, refused);
    assert_eq!(stats.rejected_frames, 0, "a session's ring was full");
    assert!(peak_pending <= backlog, "{peak_pending} broadcasts pending");
    assert!(
        refused + stats.dropped_broadcasts > FRAMES as u64 / 2,
        "{refused} refused and {} dropped of {FRAMES}, submitted four times as fast as the \
         shard got on (one fan-out took {fastest:?} to {slowest:?})",
        stats.dropped_broadcasts
    );
    // Whatever was not refused or dropped went to every viewer, whole.
    wait_for("every viewer to be sent the same frames", &|| {
        ids.iter().all(|&id| sent(&rt, id) == sent_frames * per_frame)
    });

    // A frame is started within `max_wait` of its submission or not at
    // all, and then shares the shard with the few that started before it.
    thread::sleep(Duration::from_millis(100));
    sink.finish();
    let bound = max_wait + 8 * slowest + Duration::from_secs(2);
    let (mut worst, mut seen) = (0u64, 0u64);
    for f in 0..FRAMES {
        seen += u64::from(sink.reached(f) != 0);
        for v in 0..VIEWERS {
            let at = sink.at(f, v);
            if at != 0 {
                worst = worst.max(at.saturating_sub(submitted_at[f]));
            }
        }
    }
    let worst = Duration::from_micros(worst);
    eprintln!(
        "one fan-out {fastest:?} to {slowest:?}; {FRAMES} submitted, {refused} refused, \
         {} dropped, {sent_frames} sent, {seen} seen; worst lag {worst:?}, quiet after \
         {drained:?}, bound {bound:?}",
        stats.dropped_broadcasts
    );
    // The sink's own socket may drop what the runtime sent.
    assert!(0 < seen && seen <= sent_frames, "{seen} of {sent_frames} frames seen");
    assert!(worst <= bound, "a viewer got a frame {worst:?} late (bound {bound:?})");
    assert!(drained <= bound, "the shard went on sending for {drained:?}");
}

/// Eight threads push 10,000 frames at one shard, pausing at random so the
/// shard goes to sleep thousands of times in between. A wake-up lost in
/// the race between "shard decides to sleep" and "producer queues a frame"
/// would leave that frame in the queue: every frame must have been taken
/// by the shard, and those the sink saw must have reached the wire well
/// within the bound. Sleeps cost at most one waker system call each.
#[test]
fn eight_producers_lose_no_wake_up_and_wake_at_most_once_per_sleep() {
    const THREADS: u64 = 8;
    const PER: u64 = 1_250;
    const TOTAL: u64 = THREADS * PER;
    let (sink, seen, stop, sink_thread, epoch) = frame_sink(TOTAL as usize);
    let rt = Arc::new(Runtime::bind(local(), 1).unwrap());
    let mut cfg = SessionConfig::mesh_audio(50_000);
    cfg.max_bw_bps = 0;
    cfg.ring_slots = 16_384;
    let id = rt.add_session(0, sink, cfg);
    let sent_at: Arc<Vec<AtomicU64>> = Arc::new((0..TOTAL).map(|_| AtomicU64::new(0)).collect());

    let producers: Vec<_> = (0..THREADS)
        .map(|t| {
            let (rt, sent_at) = (rt.clone(), sent_at.clone());
            thread::spawn(move || {
                let mut rng = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(t + 1);
                for i in 0..PER {
                    let frame = t * PER + i;
                    loop {
                        sent_at[frame as usize]
                            .store(epoch.elapsed().as_micros() as u64 + 1, Ordering::Relaxed);
                        if rt.try_send_frame(0, id, frame as u32, Priority::Audio, vec![frame as u8; 80]) {
                            break;
                        }
                        thread::yield_now();
                    }
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    match rng % 8 {
                        0 => thread::sleep(Duration::from_micros(rng % 400)),
                        1..=3 => thread::yield_now(),
                        _ => {}
                    }
                }
            })
        })
        .collect();
    for p in producers {
        p.join().unwrap();
    }

    // Read through atomics only: asking the shard would wake it and hide
    // a lost wake-up. One extra command: the add_session above.
    let deadline = Instant::now() + GENEROUS;
    while rt.stats().commands < TOTAL + 1 {
        assert!(
            Instant::now() < deadline,
            "the shard took {} of {} commands and then slept: a wake-up was lost",
            rt.stats().commands,
            TOTAL + 1
        );
        thread::sleep(Duration::from_millis(5));
    }
    let stats = rt.stats();
    assert_eq!(stats.commands, TOTAL + 1);
    assert_eq!(stats.rejected_frames, 0);
    assert!(stats.parks > 0, "the shard never slept: nothing was tested");
    assert!(
        stats.wakes <= stats.parks,
        "{} waker writes for {} sleeps",
        stats.wakes,
        stats.parks
    );
    assert!(
        stats.wakes < TOTAL,
        "{} waker writes for {TOTAL} sends: not coalesced",
        stats.wakes
    );

    // Give the last datagrams time to cross loopback, then look at the
    // delays. Loopback may drop under load, so absent frames only count
    // if there are many.
    thread::sleep(Duration::from_millis(300));
    let wire = rt.session_stats(0, id).unwrap();
    assert_eq!(wire.pkts_sent, TOTAL);
    let (mut seen_frames, mut worst) = (0u64, 0u64);
    for f in 0..TOTAL as usize {
        let at = seen[f].load(Ordering::Relaxed);
        if at != 0 {
            seen_frames += 1;
            worst = worst.max(at.saturating_sub(sent_at[f].load(Ordering::Relaxed)));
        }
    }
    assert!(seen_frames > TOTAL / 2, "the sink saw {seen_frames} frames");
    assert!(
        worst < GENEROUS.as_micros() as u64 / 4,
        "a frame took {worst} us from send() to the wire"
    );

    stop.store(true, Ordering::Relaxed);
    sink_thread.join().unwrap();
}

/// A listening runtime: callers connect with the 1-RTT handshake, are
/// spread over the shards by their own connection id, have their key
/// exchange run on the handshake worker, and receive broadcasts.
#[test]
fn listening_runtime_accepts_on_all_shards_through_the_handshake_worker() {
    const CALLERS: usize = 24;
    let template = SessionConfig {
        latency_us: 300_000,
        ring_slots: 1_024,
        ..SessionConfig::default()
    };
    let mut config = RuntimeConfig::shards(4);
    config.listen = Some(template.clone());
    let rt = Runtime::bind_with(local(), config).unwrap();
    assert!(rt.socket_tuning(0).unwrap().requested_buffer > 0);
    assert!(rt.socket_tuning(4).is_none());

    let mut edge = Edge::new();
    let now = Instant::now();
    let callers: Vec<u32> = (0..CALLERS)
        .map(|_| edge.eng.connect(now, rt.local_addr(), template.clone()))
        .collect();
    edge.pump_until("every caller connected", |e| {
        callers.iter().all(|&c| e.eng.is_connected(c))
    });

    let mut accepted = Vec::new();
    while accepted.len() < CALLERS {
        let (shard, id) = rt
            .accept_timeout(GENEROUS)
            .expect("an accepted connection is reported");
        assert_eq!(rt.shard_of(id), shard);
        accepted.push((shard, id));
    }
    assert!(rt.try_accept().is_none());
    let shards_used: std::collections::HashSet<usize> = accepted.iter().map(|a| a.0).collect();
    assert!(shards_used.len() >= 2, "callers landed on {shards_used:?}");

    let (mut offloaded, mut hellos) = (0, 0);
    for shard in 0..4 {
        let io = rt.engine_stats(shard).unwrap();
        offloaded += io.hello_offloaded;
        hellos += io.hello_accepted;
    }
    assert_eq!(hellos, CALLERS as u64);
    assert_eq!(
        offloaded, CALLERS as u64,
        "every key exchange ran on the worker, none on an I/O thread"
    );

    let frame: Arc<[u8]> = pattern(4, 4, 20_000).into();
    assert_eq!(rt.try_broadcast_frame(7, Priority::Idr, frame.clone()), 4);
    edge.pump_until("the broadcast on every caller", |e| {
        callers.iter().all(|&c| e.count(c) >= 1)
    });
    for c in &callers {
        assert_eq!(edge.frames[c][0].payload[..], frame[..]);
    }
    assert_eq!(rt.stats().sessions, CALLERS as u64);
    assert_eq!(rt.stats().accept_overflow, 0);

    // Without the worker the same handshakes run on the I/O threads.
    let mut inline = RuntimeConfig::shards(1);
    inline.listen = Some(template.clone());
    inline.handshake_worker = false;
    inline.accept_backlog = 1;
    let rt2 = Runtime::bind_with(local(), inline).unwrap();
    let more: Vec<u32> = (0..3)
        .map(|_| edge.eng.connect(Instant::now(), rt2.local_addr(), template.clone()))
        .collect();
    edge.pump_until("callers of the second runtime", |e| {
        more.iter().all(|&c| e.eng.is_connected(c))
    });
    let deadline = Instant::now() + GENEROUS;
    while rt2.stats().sessions < 3 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
    let io = rt2.engine_stats(0).unwrap();
    assert_eq!((io.hello_accepted, io.hello_offloaded), (3, 0));
    // A backlog of one: the first is reported, the others only counted
    // (they are live sessions all the same).
    assert!(rt2.accept_timeout(GENEROUS).is_some());
    assert!(rt2.try_accept().is_none());
    assert_eq!(rt2.stats().accept_overflow, 2);
}

/// Sessions the runtime places itself go to the shard with the fewest.
#[test]
fn balanced_placement_fills_the_emptiest_shard() {
    let rt = Runtime::bind(local(), 4).unwrap();
    let peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let cfg = || SessionConfig {
        ring_slots: 64,
        ..SessionConfig::mesh_audio(30_000)
    };
    // Skew: five sessions on shard 0, one on shard 2.
    for _ in 0..5 {
        rt.add_session(0, peer, cfg());
    }
    rt.add_session(2, peer, cfg());
    let mut load = [5usize, 0, 1, 0];
    for _ in 0..14 {
        let (shard, id) = rt.add_session_balanced(peer, cfg()).unwrap();
        assert_eq!(rt.shard_of(id), shard);
        assert_eq!(
            load[shard],
            *load.iter().min().unwrap(),
            "shard {shard} was not the emptiest of {load:?}"
        );
        load[shard] += 1;
    }
    assert_eq!(load, [5, 5, 5, 5]);
    assert_eq!(rt.stats().sessions, 20);
    assert!(rt.try_add_session(7, peer, cfg()).is_ok(), "index wraps as before");
}

/// Pinning is off unless asked for; when asked for, each shard runs on its
/// core where the platform can do it, and the runtime works either way.
#[test]
fn shards_can_be_pinned_to_cores() {
    let (sink, seen, stop, sink_thread, _epoch) = frame_sink(4);
    assert_eq!(Runtime::bind(local(), 2).unwrap().stats().pinned_shards, 0);

    let cores = wavey_rt::affinity::current_thread_cores();
    let mut config = RuntimeConfig::shards(2);
    config.pin_cores = cores.clone().unwrap_or_else(|| vec![0]);
    let rt = Runtime::bind_with(local(), config).unwrap();
    let id = rt.add_session(1, sink, SessionConfig::mesh_audio(30_000));
    assert!(rt.try_send_frame(1, id, 3, Priority::Audio, vec![1; 100]));
    let deadline = Instant::now() + GENEROUS;
    while seen[3].load(Ordering::Relaxed) == 0 {
        assert!(Instant::now() < deadline, "a pinned shard sent nothing");
        thread::sleep(Duration::from_millis(1));
    }
    match cores {
        Some(_) => {
            // Each thread pins itself as it starts.
            while rt.stats().pinned_shards != 2 {
                assert!(Instant::now() < deadline, "Linux: both shards pin");
                thread::sleep(Duration::from_millis(1));
            }
        }
        None => assert_eq!(rt.stats().pinned_shards, 0, "no affinity call here"),
    }
    stop.store(true, Ordering::Relaxed);
    sink_thread.join().unwrap();
}

/// The handles are shareable between threads on every platform.
#[test]
fn handles_are_send_and_sync() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Runtime>();
    send_sync::<RuntimeConfig>();
    send_sync::<wavey_rt::RuntimeStats>();
    send_sync::<wavey_rt::MeshRelay>();
    send_sync::<FrameReassembler>();
}

/// The first datagram of a caller that will never send another.
fn lone_hello(cfg: &SessionConfig, own_id: u32) -> Vec<u8> {
    use wavey_rt_core::wire::{
        CommonHeader, HandshakeKind, HandshakePayload, PacketType, COMMON_HDR_LEN,
        HANDSHAKE_PAYLOAD_LEN,
    };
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

/// One hello with nobody behind it used to be in every broadcast for ever.
/// It gets its share, leaves the broadcast set, and a real viewer that was
/// there all along misses nothing.
#[test]
fn a_hello_with_nobody_behind_it_leaves_the_broadcast_set() {
    let template = SessionConfig {
        ring_slots: 1_024,
        ..SessionConfig::default()
    };
    let mut config = RuntimeConfig::shards(2);
    config.listen = Some(template.clone());
    config.engine.admission.unproven_timeout = Duration::from_millis(500);
    config.engine.admission.unproven_media = 100_000;
    let rt = Runtime::bind_with(local(), config).unwrap();
    let mut edge = Edge::new();
    let viewer = edge.eng.connect(Instant::now(), rt.local_addr(), template.clone());
    edge.pump_until("the viewer is connected", |e| e.eng.is_connected(viewer));

    let victim = UdpSocket::bind(local()).unwrap();
    victim.set_nonblocking(true).unwrap();
    victim
        .send_to(&lone_hello(&template, 7), rt.local_addr())
        .unwrap();
    edge.pump_until("both are in the broadcast set", |_| rt.stats().sessions == 2);

    let (mut bytes, mut frames, mut quiet) = (0, 0u32, 0);
    let mut buf = [0u8; 2048];
    let started = Instant::now();
    while quiet < 100 {
        assert!(started.elapsed() < GENEROUS, "still sending to nobody");
        let sent = rt.try_broadcast_frame(frames, Priority::Ref, pattern(0, frames, 5_000).into());
        frames += u32::from(sent == 2);
        for _ in 0..5 {
            edge.pump();
        }
        let before = bytes;
        while let Ok(n) = victim.recv(&mut buf) {
            bytes += n;
        }
        let gone = rt.stats().expired_sessions == 1;
        quiet = if gone && bytes == before { quiet + 1 } else { 0 };
    }
    println!("{bytes} bytes to the silent address, {frames} frames broadcast");
    assert!(bytes <= 105_000, "{bytes}");
    assert_eq!(rt.stats().sessions, 1);
    edge.pump_until("the viewer has every frame", |e| e.count(viewer) == frames as usize);
}
