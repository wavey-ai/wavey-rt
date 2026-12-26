//! Tests of how ended receives are armed again: the order against a simple
//! model, and whether any socket is ever forgotten, with real sockets, few
//! buffers and queues that fill up.

use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};

use super::*;

fn random(seed: u64) -> impl FnMut(usize) -> usize {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    move |n| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 8) as usize % n
    }
}

fn udp() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").unwrap()
}

fn addr(s: &UdpSocket) -> SocketAddr {
    s.local_addr().unwrap()
}

/// `false`, and says so, where there is no io_uring.
fn there_is_uring() -> bool {
    probe().map_err(|e| eprintln!("SKIP: {e}")).is_ok()
}

/// Held by tests that open hundreds of sockets: side by side on a machine with
/// many cores they would need more than the 1,024 files that a process may
/// usually have, and take them from other tests, too.
pub(super) fn many_sockets() -> std::sync::MutexGuard<'static, ()> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Waits for `min` completions without a timeout as a caller does it: again and
/// again until they are there, or until a wait brings nothing new.
pub(super) fn wait_for(ring: &mut Ring, min: u32) -> io::Result<usize> {
    let mut had = None;
    loop {
        let ready = ring.submit_and_wait(min, None)?;
        if ready >= min as usize || had == Some(ready) {
            return Ok(ready);
        }
        had = Some(ready);
    }
}

/// What always holds between two calls: the list has every receive that is to
/// be armed, once, and nothing else but slots that were struck off, once as
/// well; the ring knows that it has something to do; and a socket that is to
/// receive is either armed or on the list.
fn check(ring: &Ring) {
    let rx = &ring.rx;
    let mut listed: Vec<_> = rx.rearm.iter().map(|&i| i as usize).collect();
    listed.sort_unstable();
    let on_it = |s: &RxSock| s.arm == ARM_LISTED || s.arm == ARM_STRUCK;
    let due = |(i, s): (usize, &RxSock)| on_it(s).then_some(i);
    let want: Vec<_> = rx.socks.iter().enumerate().filter_map(due).collect();
    assert_eq!(listed, want, "the list");
    assert!(rx.left <= listed.len());
    assert!(
        listed.is_empty() || rx.hk,
        "nobody would come back for them"
    );
    for (i, s) in rx.socks.iter().enumerate() {
        let receives = s.state == RX_ACTIVE && s.want != WANT_NONE;
        let comes = s.arm == ARM_LISTED || s.arm == ARM_ARMED;
        assert!(!receives || comes, "socket {i} is forgotten");
        assert!(s.arm != ARM_LISTED || receives, "socket {i} is not wanted");
    }
}

const GSO: libc::c_int = 103;

fn segments_of(s: &UdpSocket, bytes: usize) {
    let value = bytes as libc::c_int;
    // SAFETY: plain setsockopt with a live int.
    let rc = unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            sys::SOL_UDP,
            GSO,
            (&raw const value).cast(),
            4,
        )
    };
    assert_eq!(rc, 0);
}

/// A receive that waits to be armed, in the model.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Due {
    idx: usize,
    want: u8,
    /// Not armed at the last submit (or new since), or ended since.
    left: bool,
    fed: bool,
}

/// The order, the number armed at once, the room in the queue and the two kinds
/// of buffers, against a model that sorts a list, for 400 random histories.
/// (Nothing reaches the kernel here: the test plays its part.)
#[test]
fn receives_are_armed_as_in_the_model() {
    if !there_is_uring() {
        return;
    }
    let sock = udp();
    for seed in 0..400 {
        let mut rnd = random(seed);
        let mut ring = Ring::new(&Config {
            sq_entries: 16,
            max_sockets: 24,
            ..Config::default()
        })
        .unwrap();
        let room = ring.sq_free();
        let mut ids: Vec<(SockId, u8)> = vec![];
        let mut due: Vec<Due> = vec![];
        // Armed, and whether they brought something since.
        let mut armed: Vec<(usize, u8, bool)> = vec![];
        for step in 0..120 {
            match rnd(8) {
                // A new socket, often in the slot of one that has just gone.
                0 | 1 => {
                    let Ok(id) = ring.register_socket(&sock, 0) else {
                        continue;
                    };
                    match rnd(4) {
                        0 => ring.arm_recv(id).unwrap(),
                        1 => ring.watch(id).unwrap(),
                        2 => drop(ring.arm_recv_wide(id).unwrap()),
                        _ => ring.arm_recv_from(id).unwrap(),
                    }
                    let (idx, want) = (id.index(), ring.rx.socks[id.index()].want);
                    ids.push((id, want));
                    let at = due.iter().filter(|d| d.left).count();
                    let mut new = Due {
                        idx,
                        want,
                        left: true,
                        fed: false,
                    };
                    if let Some(old) = due.iter_mut().find(|d| d.idx == idx) {
                        // It takes the place of the slot's last socket.
                        assert_eq!(old.want, WANT_NONE);
                        new.left = old.left;
                        *old = new;
                    } else {
                        due.insert(at, new);
                    }
                }
                // One leaves, armed or not.
                2 if !ids.is_empty() => {
                    let (id, _) = ids.swap_remove(rnd(ids.len()));
                    ring.deregister_socket(id).unwrap();
                    if let Some(d) = due.iter_mut().find(|d| d.idx == id.index()) {
                        d.want = WANT_NONE;
                    }
                    if let Some(at) = armed.iter().position(|a| a.0 == id.index()) {
                        // (The kernel confirms.)
                        armed.remove(at);
                        assert!(!ring.rx.recv_ended(id.index(), libc::ECANCELED));
                    }
                    ring.cancels.clear();
                }
                // Something arrives, or the receive ends.
                3..=5 if !armed.is_empty() => {
                    for _ in 0..=rnd(6).min(armed.len() - 1) {
                        let at = rnd(armed.len());
                        if rnd(2) == 0 {
                            armed[at].2 = true;
                            ring.rx.socks[armed[at].0].fed = true;
                        } else {
                            let (idx, want, fed) = armed.remove(at);
                            assert!(ring.rx.recv_ended(idx, libc::ENOBUFS));
                            due.push(Due {
                                idx,
                                want,
                                left: false,
                                fed,
                            });
                            if armed.is_empty() {
                                break;
                            }
                        }
                    }
                }
                // A submit.
                _ => {
                    let at_once = [1, 3, 16, usize::MAX][rnd(4)];
                    let dry = [rnd(3) == 0, rnd(3) == 0];
                    let taken = [0, rnd(room), room - rnd(4)][rnd(3)];
                    ring.rx.dry = dry;
                    let from = ring.tx.sq_tail.wrapping_add(taken as u32);
                    ring.tx.sq_tail = from;
                    let done = ring.queue_receives(at_once);
                    // The model: those that got nothing first, of these the
                    // ones that had been armed; then the ones left; and so on.
                    due.retain(|d| d.want != WANT_NONE);
                    due.sort_by_key(|d| match (d.fed, d.left) {
                        (false, false) => 0,
                        (false, true) => 1,
                        (true, true) => 2,
                        (true, false) => 3,
                    });
                    let mut want = vec![];
                    due.retain_mut(|d| {
                        let out = match d.want {
                            WANT_POLL => false,
                            WANT_TRAIN => dry[1],
                            _ => dry[0],
                        };
                        d.left = true;
                        let stays = out || want.len() == at_once || want.len() + taken == room;
                        if !stays {
                            want.push(d.idx);
                            armed.push((d.idx, d.want, false));
                        }
                        stays
                    });
                    let mut got = vec![];
                    while ring.tx.sq_tail.wrapping_sub(from) as usize != got.len() {
                        let at = from.wrapping_add(got.len() as u32) & ring.tx.sq_mask;
                        // SAFETY: masked, and `push_sqe` has written it.
                        let sqe = unsafe { *ring.tx.sqes.add(at as usize) };
                        got.push((sqe.user_data >> 32) as usize & 0xffff);
                    }
                    ring.tx.sq_head = ring.tx.sq_tail;
                    assert_eq!(got, want, "seed {seed}, step {step}");
                    assert_eq!(done, due.is_empty());
                    let left: Vec<_> = ring.rx.rearm.iter().map(|&i| i as usize).collect();
                    let want: Vec<_> = due.iter().map(|d| d.idx).collect();
                    assert_eq!(left, want, "seed {seed}, step {step}: left");
                    ring.rx.hk = !left.is_empty();
                }
            }
            check(&ring);
            for &(idx, _, fed) in &armed {
                let s = ring.rx.socks[idx];
                assert_eq!((s.arm, s.fed), (ARM_ARMED, fed), "seed {seed}, step {step}");
            }
        }
        (ring.tx.sq_head, ring.tx.sq_tail) = (0, 0);
        ring.rx.multishots = 0;
    }
}

struct Peer {
    id: SockId,
    sock: UdpSocket,
    /// Sends to it. (Its own, so that a ring's connected socket hears it.)
    from: UdpSocket,
    want: u8,
    seq: u32,
    due: VecDeque<u32>,
    /// Turns that brought others something, and it nothing.
    passed: u32,
}

struct World {
    ring: Ring,
    waker: Waker,
    peers: Vec<Peer>,
    next: u32,
    sink: UdpSocket,
}

impl World {
    fn join(&mut self, kind: usize) {
        let (sock, from) = (udp(), udp());
        from.connect(addr(&sock)).unwrap();
        self.next += 1;
        let Ok(id) = self.ring.register_socket(&sock, self.next.into()) else {
            return;
        };
        let want = match kind {
            0 => {
                sock.connect(addr(&from)).unwrap();
                self.ring.arm_recv(id).unwrap();
                WANT_RECV
            }
            1..=3 => {
                let trains = self.ring.arm_recv_trains(id, &sock).unwrap();
                if trains {
                    WANT_TRAIN
                } else {
                    WANT_RECVMSG
                }
            }
            4 => {
                self.ring.watch(id).unwrap();
                WANT_POLL
            }
            _ => {
                self.ring.arm_recv_from(id).unwrap();
                WANT_RECVMSG
            }
        };
        self.peers.push(Peer {
            id,
            sock,
            from,
            want,
            seq: 0,
            due: VecDeque::new(),
            passed: 0,
        });
    }

    /// `count` datagrams for one of them; at most 60 wait there.
    fn send(&mut self, at: usize, count: usize) {
        let p = &mut self.peers[at];
        let count = count.min(60 - p.due.len().min(60));
        if p.want == WANT_POLL || count == 0 {
            return;
        }
        let mut bytes = vec![0; 64 * count];
        for d in bytes.chunks_mut(64) {
            p.seq += 1;
            p.due.push_back(p.seq);
            d[..4].copy_from_slice(&p.seq.to_be_bytes());
        }
        if p.want == WANT_TRAIN {
            segments_of(&p.from, 64);
            p.from.send(&bytes).unwrap();
        } else {
            for d in bytes.chunks(64) {
                p.from.send(d).unwrap();
            }
        }
    }

    /// Takes at most `most` events. Returns how many there were.
    fn take(&mut self, most: usize, what: &str) -> usize {
        let mut got = vec![];
        let mut n = 0;
        {
            let mut cq = self.ring.completions();
            while n < most {
                match cq.next() {
                    Some(Event::Recv { sock, data, .. }) => {
                        assert_eq!(data.len(), 64);
                        let seq = u32::from_be_bytes(data[..4].try_into().unwrap());
                        got.push((sock, seq));
                    }
                    Some(Event::Wake) => {}
                    Some(ev) => panic!("{what}: {ev:?}"),
                    None => break,
                }
                n += 1;
            }
        }
        for &(sock, seq) in &got {
            let p = self.peers.iter_mut().find(|p| p.id == sock);
            let p = p.expect("a datagram for a socket that has gone");
            assert_eq!(p.due.pop_front(), Some(seq), "{what}");
        }
        if !got.is_empty() {
            for p in &mut self.peers {
                let served = p.due.is_empty() || got.iter().any(|g| g.0 == p.id);
                p.passed = if served { 0 } else { p.passed + 1 };
            }
        }
        n
    }
}

/// Real sockets, more of them than there are buffers, with every kind of
/// receive on one ring: sockets come and go while they wait to be armed, the
/// queue is full of sends, completions are taken a few at a time or not at
/// all, waits of every kind lie in between. Nothing is lost or late, and
/// nobody waits for more than a turn of each of the others.
#[test]
fn no_receive_is_ever_forgotten() {
    if !there_is_uring() {
        return;
    }
    let seeds = std::env::var("WAVEY_RT_SEEDS").map_or(40, |s| s.parse().unwrap());
    let first = std::env::var("WAVEY_RT_FIRST_SEED").map_or(0, |s| s.parse().unwrap());
    let _alone = many_sockets();
    for seed in first..first + seeds {
        let mut rnd = random(seed);
        let cfg = Config {
            sq_entries: 128,
            cq_entries: [128, 256, 4096][rnd(3)],
            recv_buffers: [4, 8, 16, 64][rnd(4)],
            recv_buffer_len: 256,
            max_sockets: 90,
            defer_taskrun: rnd(3) != 0,
            buffer_mode: [BufferMode::Auto, BufferMode::Auto, BufferMode::Legacy][rnd(3)],
            ..Config::default()
        };
        let what = format!("seed {seed}, {cfg:?}");
        let mut ring = Ring::new(&cfg).unwrap();
        ring.set_train_buffers([1, 2, 8][rnd(3)], [0, 66 << 10, 80 << 10][rnd(3)]);
        let waker = ring.waker().unwrap();
        let mut w = World {
            ring,
            waker,
            peers: vec![],
            next: 0,
            sink: udp(),
        };
        for _ in 0..1 + rnd(80) {
            let kind = rnd(9);
            w.join(kind);
        }
        for _ in 0..200 {
            let n = w.peers.len();
            // (Now and then the kernel has no memory for a request.)
            w.ring.refused = if rnd(20) == 0 { 1 + rnd(3) as u32 } else { 0 };
            match rnd(16) {
                0..=4 if n != 0 => {
                    for _ in 0..rnd(12) {
                        let (at, count) = (rnd(n), 1 + rnd(24));
                        w.send(at, count);
                    }
                }
                5 if n > 1 => {
                    let p = w.peers.swap_remove(rnd(n));
                    w.ring.deregister_socket(p.id).unwrap();
                    assert!(w.ring.arm_recv_from(p.id).is_err());
                }
                6 | 7 => {
                    let kind = rnd(9);
                    w.join(kind);
                }
                8 => drop(w.ring.submit().unwrap()),
                9 | 10 => {
                    let wait = Duration::from_micros(rnd(2_000) as u64);
                    let min = 1 + rnd(5) as u32;
                    if rnd(2) == 0 {
                        w.ring.submit_and_wait(min, Some(wait)).unwrap();
                    } else {
                        let end = Instant::now() + wait;
                        w.ring.submit_and_wait_until(min, end).unwrap();
                    }
                }
                11 => {
                    let wait = Duration::from_micros(rnd(1_000) as u64);
                    w.ring.submit_and_wait_quiet(wait).unwrap();
                }
                12 if n != 0 => {
                    let to = addr(&w.sink);
                    for _ in 0..rnd(160) {
                        let p = &w.peers[rnd(n)];
                        if p.want != WANT_RECV && w.ring.push_send_to(p.id, to, &[1; 200]).is_err()
                        {
                            break;
                        }
                    }
                }
                13 => drop(w.waker.wake()),
                _ => {
                    let most = [1, 7, usize::MAX][rnd(3)];
                    w.take(most, &what);
                }
            }
            check(&w.ring);
        }
        // Now a caller that takes all there is each time: everything comes, and
        // no wait sleeps while something is due.
        w.ring.refused = 0;
        w.peers.iter_mut().for_each(|p| p.passed = 0);
        let turns = w.peers.iter().map(|p| p.due.len()).sum::<usize>() + 100;
        let mut turn = 0;
        while w.peers.iter().any(|p| !p.due.is_empty()) {
            turn += 1;
            assert!(turn < turns, "{what}: {:?}", w.ring.stats());
            let from = Instant::now();
            w.ring
                .submit_and_wait(1, Some(Duration::from_secs(20)))
                .unwrap();
            let took = from.elapsed();
            assert!(took < Duration::from_secs(10), "{what}: slept {took:?}");
            w.take(usize::MAX, &what);
            check(&w.ring);
            let most = w.peers.iter().map(|p| p.passed).max().unwrap_or(0);
            assert!(most as usize <= w.peers.len() + 1, "{what}: {most} turns");
        }
        // Everyone is still there, those as well that had nothing to take.
        while w.ring.wants_submit() || w.ring.ready() != 0 {
            w.ring.submit().unwrap();
            w.take(usize::MAX, &what);
        }
        assert!(w.ring.rx.rearm.is_empty());
        assert!((w.ring.rx.socks.iter()).all(|s| s.arm == ARM_IDLE || s.arm == ARM_ARMED));
        for at in 0..w.peers.len() {
            w.ring.take_readable();
            let p = &mut w.peers[at];
            if p.want == WANT_POLL {
                p.from.send(&[0; 64]).unwrap();
                let end = Instant::now() + Duration::from_secs(10);
                while !w.ring.take_readable() {
                    assert!(Instant::now() < end, "{what}: a watch is asleep");
                    let wait = Duration::from_millis(50);
                    w.ring.submit_and_wait(1, Some(wait)).unwrap();
                    w.take(usize::MAX, &what);
                }
                assert_eq!(w.peers[at].sock.recv(&mut [0; 99]).unwrap(), 64);
            } else {
                w.send(at, 1);
                let end = Instant::now() + Duration::from_secs(10);
                while !w.peers[at].due.is_empty() {
                    assert!(Instant::now() < end, "{what}: socket {at} is deaf");
                    let wait = Duration::from_millis(50);
                    w.ring.submit_and_wait(1, Some(wait)).unwrap();
                    w.take(usize::MAX, &what);
                }
            }
        }
        w.ring.shutdown().unwrap();
    }
}

/// So many busy sockets leave some to arm: more than go ahead at first.
const LEAVES_SOME: usize = FIRST_ARMS + 8;

/// `count` sockets with much to take, on a ring that has few buffers and is
/// left with receives to arm if they are [`LEAVES_SOME`].
fn starved(count: usize) -> Option<(Ring, Vec<UdpSocket>)> {
    if !there_is_uring() {
        return None;
    }
    let mut ring = Ring::new(&Config {
        recv_buffers: 16,
        ..Config::default()
    })
    .unwrap();
    ring.waker().unwrap();
    let socks: Vec<_> = (0..count).map(|_| udp()).collect();
    let from = udp();
    for s in &socks {
        let id = ring.register_socket(s, 0).unwrap();
        ring.arm_recv_from(id).unwrap();
        (0..40).for_each(|_| assert!(from.send_to(&[1; 64], addr(s)).is_ok()));
    }
    ring.submit().unwrap();
    while ring.completions().next().is_some() {}
    Some((ring, socks))
}

/// To arm in turn costs a ring with few sockets, such as an engine's, nothing:
/// one system call a submit, and one receive armed for each that ended.
#[test]
fn few_sockets_that_run_dry_cost_no_call_more() {
    for count in [1, 16] {
        let Some((mut ring, socks)) = starved(count) else {
            return;
        };
        let (from, before) = (udp(), ring.stats());
        // (Both may still have some of the forty from before.)
        let mut submits = 0;
        for _ in 0..50 {
            for s in &socks {
                (0..20).for_each(|_| drop(from.send_to(&[1; 64], addr(s))));
            }
            submits += 1;
            assert!(ring.submit_and_wait(1, None).unwrap() > 0);
            while ring.completions().next().is_some() {}
        }
        let after = ring.stats();
        assert!(after.enobufs - before.enobufs >= 40, "{after:?}");
        assert_eq!(after.enters - before.enters, submits, "{count}");
        assert!(after.arms - before.arms <= after.enobufs, "{after:?}");
        assert_eq!(after.other_syscalls, before.other_syscalls);
    }
}

/// A quiet wait sleeps through datagrams, not over receives that are left to
/// arm: what arrives for those would come after yet another wait.
#[test]
fn a_quiet_wait_does_not_sleep_over_receives_that_are_left() {
    let Some((mut ring, _socks)) = starved(LEAVES_SOME) else {
        return;
    };
    for turn in 0..20 {
        let (from, long) = (Instant::now(), Duration::from_secs(10));
        assert!(ring.submit_and_wait_quiet(long).unwrap() > 0);
        assert!(from.elapsed() < long / 2, "turn {turn} slept");
        assert!(ring.rx.hk, "turn {turn}: nothing was left");
        while ring.completions().next().is_some() {}
        check(&ring);
    }
}

/// The caller has taken everything but the end of the only receive, of any
/// kind. A wait for two completions does not sleep over that: no other would
/// come.
#[test]
fn a_wait_for_several_does_not_sleep_over_a_receive_that_has_ended() {
    let waits: [fn(&mut Ring) -> io::Result<usize>; 3] = [
        |r| wait_for(r, 2),
        |r| r.submit_and_wait(2, Some(Duration::from_secs(20))),
        |r| r.submit_and_wait_until(2, Instant::now() + Duration::from_secs(20)),
    ];
    let each = [WANT_RECVMSG, WANT_RECV, WANT_TRAIN].map(|want| waits.map(|w| (want, w)));
    for (k, (want, wait)) in each.into_iter().flatten().enumerate() {
        if !there_is_uring() {
            return;
        }
        let mut ring = Ring::new(&Config {
            recv_buffers: 4,
            ..Config::default()
        })
        .unwrap();
        ring.set_train_buffers(1, 0);
        let waker = ring.waker().unwrap();
        let (sock, from) = (udp(), udp());
        from.connect(addr(&sock)).unwrap();
        let id = ring.register_socket(&sock, 0).unwrap();
        let (count, len) = match want {
            WANT_RECV => {
                sock.connect(addr(&from)).unwrap();
                ring.arm_recv(id).unwrap();
                (10, 64)
            }
            WANT_TRAIN => {
                if !ring.arm_recv_trains(id, &sock).unwrap() {
                    eprintln!("SKIP: no trains on this kernel");
                    continue;
                }
                (80, 1400)
            }
            _ => {
                ring.arm_recv_from(id).unwrap();
                (10, 64)
            }
        };
        for _ in 0..count {
            from.send(&vec![1; len]).unwrap();
        }
        ring.submit().unwrap();
        // All but the last one, which says that there is no buffer.
        while ring.ready() != 1 || ring.rx.train_begun() {
            let mut cq = ring.completions();
            assert!(matches!(cq.next(), Some(Event::Recv { .. })), "{want}");
        }
        // SAFETY: masked, and published: it is the one that is ready.
        let last = unsafe {
            *ring
                .rx
                .cqes
                .add((ring.rx.cq_head & ring.rx.cq_mask) as usize)
        };
        assert_eq!(last.res, -libc::ENOBUFS, "{want}");
        // (Ends the test where the wait does not end.)
        let (done, end) = std::sync::mpsc::channel::<()>();
        let late = std::thread::spawn(move || {
            let slept = end.recv_timeout(Duration::from_secs(8)).is_err();
            waker.wake();
            slept
        });
        assert_eq!(wait(&mut ring).unwrap(), 1);
        assert!(ring.completions().next().is_none());
        // It is armed again now, and two are there at once.
        assert!(wait(&mut ring).unwrap() >= 2);
        done.send(()).unwrap();
        assert!(!late.join().unwrap(), "wait {k} slept");
    }
}

/// Which completions are the end of a receive: one of each kind that brings
/// datagrams or readiness, and of those only the last of a request.
#[test]
fn the_end_of_every_kind_of_receive_is_known() {
    if !there_is_uring() {
        return;
    }
    let mut ring = Ring::new(&Config::default()).unwrap();
    let rx = &mut ring.rx;
    let receives = [K_RECV, K_RECVMSG, K_TRAIN, K_POLL];
    for kind in receives
        .into_iter()
        .chain([K_WAKE, K_ALARM, K_SEND, K_SEND_GSO])
    {
        for flags in [0, sys::CQE_F_MORE] {
            // SAFETY: the first two entries, of which the kernel, that has not
            // seen a request, knows nothing.
            unsafe {
                *rx.cqes = Cqe {
                    user_data: K_SEND << 56,
                    res: 0,
                    flags: 0,
                };
                *rx.cqes.add(1) = Cqe {
                    user_data: kind << 56,
                    res: 0,
                    flags,
                };
            }
            (rx.cq_head, rx.cq_tail) = (0, 2);
            let ended = flags == 0 && receives.contains(&kind);
            assert_eq!(rx.has_ended(2), ended, "{kind}, {flags}");
            assert!(!rx.has_ended(1), "that is behind the first");
        }
    }
    (ring.rx.cq_head, ring.rx.cq_tail) = (0, 0);
}

/// Datagrams that arrive one by one during waits for many without a timeout:
/// each wait is one system call, so that a signal cannot fall between two of
/// them and be missed, and each brings at least one more.
#[test]
fn a_wait_for_many_is_one_system_call() {
    if !there_is_uring() {
        return;
    }
    for defer_taskrun in [true, false] {
        let mut ring = Ring::new(&Config {
            defer_taskrun,
            ..Config::default()
        })
        .unwrap();
        let (sock, from) = (udp(), udp());
        let id = ring.register_socket(&sock, 0).unwrap();
        ring.arm_recv_from(id).unwrap();
        ring.submit().unwrap();
        let to = addr(&sock);
        let sender = std::thread::spawn(move || {
            for _ in 0..40 {
                std::thread::sleep(Duration::from_micros(300));
                from.send_to(&[1; 64], to).unwrap();
            }
        });
        let mut ready = 0;
        while ready < 40 {
            let before = ring.stats().enters;
            // (As many as come, so that a wait that goes on by itself ends too.)
            let now = ring.submit_and_wait(40, None).unwrap();
            assert_eq!(ring.stats().enters - before, 1, "{defer_taskrun}");
            assert!(now > ready, "{defer_taskrun}: {now} after {ready}");
            ready = now;
        }
        sender.join().unwrap();
    }
}

/// After the buffers ran out, the first few receives go ahead, then twice as
/// many, and so on; and once all are armed, those that come later go at once.
#[test]
fn twice_as_many_receives_are_armed_each_time() {
    if !there_is_uring() {
        return;
    }
    let mut ring = Ring::new(&Config::default()).unwrap();
    let sock = udp();
    ring.submit().unwrap();
    let arm = |ring: &mut Ring, count| {
        for _ in 0..count {
            let id = ring.register_socket(&sock, 0).unwrap();
            ring.arm_recv_from(id).unwrap();
        }
        let before = ring.stats();
        ring.submit().unwrap();
        let after = ring.stats();
        assert_eq!(after.arms - before.arms, count);
        after.enters - before.enters
    };
    ring.rx.enobufs += 1;
    assert_eq!(arm(&mut ring, 16 + 32 + 64), 3);
    assert_eq!(arm(&mut ring, 40), 1);
}

/// Sockets that go while they are listed are only struck off, and the list has
/// each slot once, however many come and go between two submits.
#[test]
fn a_list_has_a_place_for_each_slot() {
    if !there_is_uring() {
        return;
    }
    let mut ring = Ring::new(&Config {
        max_sockets: 8,
        ..Config::default()
    })
    .unwrap();
    let sock = udp();
    ring.submit().unwrap();
    for round in 0..100 {
        let ids = [(); 8].map(|()| ring.register_socket(&sock, 0).unwrap());
        // (Every other time some are never armed.)
        for id in &ids[round % 2 * 3..] {
            ring.arm_recv_from(*id).unwrap();
        }
        check(&ring);
        for id in ids {
            ring.deregister_socket(id).unwrap();
            check(&ring);
        }
        assert_eq!(ring.rx.rearm.len(), 8);
    }
    let id = ring.register_socket(&sock, 0).unwrap();
    ring.submit().unwrap();
    assert_eq!((ring.stats().arms, ring.rx.rearm.len()), (0, 0));
    ring.arm_recv_from(id).unwrap();
    ring.submit().unwrap();
    assert_eq!((ring.stats().arms, ring.rx.rearm.len()), (1, 0));
    check(&ring);
}

/// One socket takes all the buffers during a wait for more than they hold.
/// Without a timeout nothing else would end the wait.
#[test]
fn a_wait_for_several_ends_with_the_only_receive() {
    if !there_is_uring() {
        return;
    }
    for defer_taskrun in [true, false] {
        let mut ring = Ring::new(&Config {
            recv_buffers: 4,
            defer_taskrun,
            ..Config::default()
        })
        .unwrap();
        let from = udp();
        let socks = [(); 9].map(|()| udp());
        let to = socks.each_ref().map(addr);
        for s in &socks {
            let id = ring.register_socket(s, 0).unwrap();
            ring.arm_recv_from(id).unwrap();
        }
        ring.submit().unwrap();
        let (done, end) = std::sync::mpsc::channel::<()>();
        let sender = std::thread::spawn(move || {
            for _ in 0..10 {
                std::thread::sleep(Duration::from_millis(1));
                from.send_to(&[1; 64], to[0]).unwrap();
            }
            let slept = end.recv_timeout(Duration::from_secs(8)).is_err();
            if slept {
                // (Ends the wait: eight more receives that find no buffer.)
                for to in &to[1..] {
                    from.send_to(&[1; 64], to).unwrap();
                }
            }
            slept
        });
        let ready = wait_for(&mut ring, 8).unwrap();
        done.send(()).unwrap();
        assert!(!sender.join().unwrap(), "slept, {defer_taskrun}");
        assert_eq!(ready, 5, "four, and no buffer");
    }
}

/// No memory for the receives that are to be armed: the wait does not sleep
/// without them, and the next one arms them.
#[test]
fn a_wait_does_not_sleep_over_receives_that_were_refused() {
    let Some((mut ring, _socks)) = starved(LEAVES_SOME) else {
        return;
    };
    for _ in 0..3 {
        ring.refused = 1;
        let (from, long) = (Instant::now(), Duration::from_secs(10));
        ring.submit_and_wait(1, Some(long)).unwrap();
        assert!(from.elapsed() < long / 2, "slept");
        assert_eq!((ring.refused, ring.rx.hk), (0, true));
        check(&ring);
        assert!(ring.submit_and_wait(1, Some(long)).unwrap() > 0);
        while ring.completions().next().is_some() {}
    }
}

/// Receives that were queued and never submitted end with the ring: the kernel
/// has nothing to confirm for them.
#[test]
fn a_shutdown_forgets_receives_that_were_only_queued() {
    if !there_is_uring() {
        return;
    }
    // (The last is the timer's, which not every build has.)
    let timer = cfg!(all(target_pointer_width = "64", not(wavey_rt_scan)));
    for kind in 0..5 + usize::from(timer) {
        let mut ring = Ring::new(&Config::default()).unwrap();
        ring.submit().unwrap();
        let sock = udp();
        let id = ring.register_socket(&sock, 0).unwrap();
        match kind {
            0 => ring.arm_recv(id).unwrap(),
            1 => ring.arm_recv_from(id).unwrap(),
            2 => drop(ring.arm_recv_trains(id, &sock).unwrap()),
            3 => ring.watch(id).unwrap(),
            4 => drop(ring.waker().unwrap()),
            _ => ring.open_alarm(),
        }
        assert!(ring.queue_housekeeping(usize::MAX).unwrap());
        assert_eq!((ring.pending_sqes(), ring.rx.multishots), (1, 1), "{kind}");
        ring.shutdown()
            .unwrap_or_else(|e| panic!("kind {kind}: {e}"));
        assert_eq!(ring.rx.multishots, 0);
    }
}

/// The kernel has taken only a part of the queue, or nothing: the memory that
/// the rest names is not given to later sends.
#[test]
fn sends_that_are_still_queued_keep_their_memory() {
    if !there_is_uring() {
        return;
    }
    for (refused, train) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut ring = Ring::new(&Config::default()).unwrap();
        ring.submit().unwrap();
        let (sock, peer) = (udp(), udp());
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let id = ring.register_socket(&sock, 0).unwrap();
        let to = addr(&peer);
        for k in 0..3 {
            ring.push_send_to(id, to, &[k; 100]).unwrap();
        }
        if train {
            ring.push_send_gso(id, Some(to), &[3; 200], 100).unwrap();
        } else {
            (0..2).for_each(|_| ring.push_send_to(id, to, &[3; 100]).unwrap());
        }
        let queued = ring.pending_sqes();
        let (arena, slots) = (ring.tx.arena_pos, ring.tx.slots_used);
        ring.refused = refused.into();
        let rc = ring.enter(1, 0, None);
        ring.after_enter(rc).unwrap();
        assert_eq!(ring.pending_sqes(), queued - usize::from(!refused));
        assert_eq!((ring.tx.arena_pos, ring.tx.slots_used), (arena, slots));
        for k in 5..8 {
            ring.push_send_to(id, to, &[k; 100]).unwrap();
        }
        ring.submit().unwrap();
        assert_eq!((ring.pending_sqes(), ring.tx.arena_pos), (0, 0));
        for want in [0, 1, 2, 3, 3, 5, 6, 7] {
            let mut got = [0; 300];
            assert_eq!(peer.recv(&mut got).unwrap(), 100);
            assert_eq!(got[..100], [want; 100], "refused {refused}, train {train}");
        }
    }
}

/// The same where a train was refused and its datagrams, queued anew, find the
/// kernel out of memory.
#[test]
fn a_train_that_is_sent_again_keeps_its_memory() {
    if !there_is_uring() {
        return;
    }
    let mut ring = Ring::new(&Config::default()).unwrap();
    ring.submit().unwrap();
    let (sock, peer) = (udp(), udp());
    let on: libc::c_int = 1;
    const SO_NO_CHECK: libc::c_int = 11;
    // SAFETY: plain setsockopt with a live int.
    let rc = unsafe {
        let value = (&raw const on).cast();
        libc::setsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, SO_NO_CHECK, value, 4)
    };
    assert_eq!(rc, 0);
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let id = ring.register_socket(&sock, 0).unwrap();
    let to = addr(&peer);
    ring.push_send_gso(id, Some(to), &[1; 200], 100).unwrap();
    let rc = ring.enter(1, 0, None);
    ring.refused = 1;
    ring.after_enter(rc).unwrap();
    assert_eq!((ring.pending_sqes(), ring.refused), (2, 0), "refused");
    ring.push_send_to(id, to, &[2; 100]).unwrap();
    ring.submit().unwrap();
    for want in [1, 1, 2] {
        let mut got = [0; 300];
        assert_eq!(peer.recv(&mut got).unwrap(), 100);
        assert_eq!(got[..100], [want; 100]);
    }
}

/// A train that the kernel cut short is handed out one datagram at a time, the
/// last one marked: in one piece nobody could be told. (The ring's buffers
/// hold the longest message, so the test does the kernel's part.)
#[test]
fn a_train_cut_short_is_not_given_in_one_piece() {
    if !there_is_uring() {
        return;
    }
    let mut ring = Ring::new(&Config::default()).unwrap();
    let (sock, from) = (udp(), udp());
    let id = ring.register_socket(&sock, 0).unwrap();
    if !ring.arm_recv_trains(id, &sock).unwrap() {
        eprintln!("SKIP: no trains on this kernel");
        return;
    }
    ring.submit().unwrap();
    segments_of(&from, 100);
    from.send_to(&[7; 400], addr(&sock)).unwrap();
    assert_eq!(
        ring.submit_and_wait(1, Some(Duration::from_secs(5)))
            .unwrap(),
        1
    );
    let t = ring.rx.trains.as_ref().unwrap();
    // SAFETY: the completion at the head has been published and is ours to
    // change, and so is the message in the buffer that it names, the first.
    unsafe {
        let cqe = &mut *ring
            .rx
            .cqes
            .add((ring.rx.cq_head & ring.rx.cq_mask) as usize);
        cqe.res -= 30;
        let bid = cqe.flags >> sys::CQE_BUFFER_SHIFT;
        let head = t.message(bid).cast::<[u32; 4]>();
        assert_eq!((*head)[2], 400);
        (*head)[3] |= libc::MSG_TRUNC as u32;
    }
    let mut cq = ring.completions();
    for (len, cut) in [(100, false), (100, false), (100, false), (70, true)] {
        match cq.next() {
            Some(Event::Recv {
                data, truncated, ..
            }) => assert_eq!((data.len(), truncated), (len, cut)),
            e => panic!("{e:?}"),
        }
        assert!(cq.rest_of_train().is_none(), "in one piece, cut");
    }
    assert!(cq.next().is_none());
}
