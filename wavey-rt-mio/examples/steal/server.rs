//! `server-mio --shard-mode steal`: the fan-out with idle threads taking work
//! from busy ones. An experiment, not the default.
//!
//! Viewers are assigned to threads as in `split` (`--steal-home` picks
//! another assignment) and cut into chunks of at most `--steal-chunk` (2)
//! viewers of one stream. A chunk owns everything that serves its viewers:
//! sessions with their timers and keys, the connected sockets, its place in
//! the streams, the key exchanges on their way back. [`Claims`] sees to it
//! that one thread at a time works on it. What moves between threads is
//! therefore only the right to a chunk; nothing is copied and nothing in a
//! session knows about threads.
//!
//! - A stream's batches go into a [`feed`](FeedTail): one list per
//!   contributor that every chunk of its audience reads at its own pace. The
//!   ingest thread appends once, marks the audience's chunks (one atomic `or`
//!   per thread, not one channel operation) and wakes the threads that sleep.
//! - A viewer's socket stays registered with the epoll instance of its home
//!   thread, wherever its chunk is being served. The home thread hears that
//!   it is readable, notes that in the chunk's `rx_ready` bits and marks the
//!   chunk; whoever takes the chunk reads the socket until it is empty. The
//!   registration is edge-triggered and the bit is cleared before the read,
//!   so a datagram that comes later raises it again.
//! - The 2 ms timer sweep is the home thread's: it takes each of its chunks
//!   for it, marked or not. Timers run on one clock whoever runs them; a
//!   holder reads it after it has the chunk, so a session never sees time go
//!   backwards.
//! - A thread serves its own chunks first and then takes the last chunk of
//!   the thread with the most of them waiting, if that thread has at least
//!   `--steal-min` (1) marked or in work. When a batch marks more than one
//!   chunk of a thread, ingest wakes that many sleeping threads to help.
//!
//! **With io_uring** the ring stays with its thread (`SINGLE_ISSUER`,
//! `DEFER_TASKRUN`: one thread submits and enters, others get `EEXIST`), and
//! need not move: what a thief needs is the chunk, plus a way to send from the
//! chunk's socket. It would send through its own ring, in which the sockets
//! of the other threads are registered too: one per thread with the shared
//! socket model, all of the server's with connected ones. (A viewer must hear
//! from the port it always heard from, so the thief cannot use its own
//! socket.) Receiving is harder: a multishot receive delivers into the
//! buffers of the ring it was armed on, so the home thread would have to copy
//! each datagram into an inbox of a chunk that is away. That is not written:
//! with epoll, where stealing is cheap, dealing every stream's viewers to all
//! threads beforehand (`--shard-mode dealt`) balances as well or better, at
//! the price of more wake-ups. The figures are in this file's commits.

#[path = "claims.rs"]
mod claims;

use super::*;
use claims::{Claim, Claims, MAX_PER_HOME};
use std::sync::OnceLock;

/// Longest a thread serves chunks without asking its epoll again (µs).
const TURN_US: u64 = 500;
/// A chunk that is being served this shortly before its timers are due (µs)
/// runs them at once.
const SWEEP_SLACK_US: u64 = 500;

pub(super) struct StealOpts {
    /// Viewers per chunk, at most.
    chunk: usize,
    /// See [`Claims::steal`].
    min_backlog: u32,
    /// The assignment of viewers to threads that stealing starts from.
    home: String,
}

impl StealOpts {
    pub(super) fn parse(args: &[String]) -> Self {
        Self {
            chunk: (arg_u64(args, "--steal-chunk", 2) as usize).clamp(1, 64),
            min_backlog: arg_u64(args, "--steal-min", 1) as u32,
            home: arg_str(args, "--steal-home", "split"),
        }
    }
}

/// A batch in a contributor's feed, and the one after it when there is one.
struct Node {
    batch: Option<Arc<FanoutBatch>>,
    next: OnceLock<Arc<Node>>,
}

impl Drop for Node {
    /// The nodes only this one kept alive go in a loop: left to the compiler
    /// each would drop the next from inside its own drop, and a reader far
    /// behind would overflow the stack.
    fn drop(&mut self) {
        let mut next = self.next.take();
        while let Some(n) = next {
            next = Arc::into_inner(n).and_then(|mut n| n.next.take());
        }
    }
}

/// The writing end of a contributor's feed: one thread's.
///
/// The feed is a linked list whose nodes are freed when the slowest reader
/// has passed them. Appending is an allocation and one store; `OnceLock::set`
/// cannot wait here because nobody else sets. Reading the next batch is one
/// load when there is none. A reader that stops altogether would keep every
/// later batch alive, but there is none: each chunk's timers run every 2 ms,
/// and that run reads the feed.
struct FeedTail(Arc<Node>);

/// One reader's place in a feed: the last batch it has seen.
struct FeedCursor(Arc<Node>);

impl FeedTail {
    fn new() -> Self {
        Self(Arc::new(Node { batch: None, next: OnceLock::new() }))
    }

    /// A reader that sees what is pushed from now on.
    fn subscribe(&self) -> FeedCursor {
        FeedCursor(Arc::clone(&self.0))
    }

    #[inline]
    fn push(&mut self, batch: Arc<FanoutBatch>) {
        let node = Arc::new(Node { batch: Some(batch), next: OnceLock::new() });
        let _ = self.0.next.set(Arc::clone(&node));
        self.0 = node;
    }
}

impl FeedCursor {
    #[inline]
    fn next(&mut self) -> Option<Arc<FanoutBatch>> {
        let node = Arc::clone(self.0.next.get()?);
        self.0 = node;
        self.0.batch.clone()
    }
}

/// A few viewers and all that serves them. Whoever holds its claim owns it.
struct Chunk {
    /// The sessions and the bookkeeping of a shard, for these viewers only.
    st: ShardState,
    socks: Vec<mio::net::UdpSocket>,
    feeds: Vec<FeedCursor>,
    done_rx: mpsc::Receiver<JoinDone>,
    next_sweep_us: u64,
    /// The thread that served it last.
    server: usize,
    /// How often that changed.
    moves: u64,
}

/// What the threads share.
struct Shared {
    claims: Claims<Chunk>,
    /// Per chunk (`chunk_id`): its viewers whose sockets have something to read.
    rx_ready: Vec<Aligned<AtomicU64>>,
    /// Per thread: when a capped flush in one of its chunks can go on
    /// (`--continue-capped 1`); `u64::MAX` if none waits.
    cont_us: Vec<Aligned<AtomicU64>>,
    wakes: Vec<Arc<ShardWake>>,
    /// Per contributor: the chunks of its audience, as a mask per thread.
    audience: Vec<Vec<(usize, u32)>>,
    viewers_of: Vec<u32>,
    min_backlog: u32,
}

#[repr(align(128))]
struct Aligned<T>(T);

#[inline]
fn chunk_id(home: usize, i: usize) -> usize {
    home * MAX_PER_HOME + i
}

/// Cuts one thread's viewers into chunks of at most `size` viewers of one
/// contributor each. If that makes more chunks than a thread can be home to,
/// chunks are larger and mix contributors.
fn cut(mut viewers: Vec<ViewerSpec>, size: usize) -> Vec<Vec<ViewerSpec>> {
    viewers.sort_by_key(|v| v.contrib_id);
    let by_stream: Vec<Vec<ViewerSpec>> = viewers
        .chunk_by(|a, b| a.contrib_id == b.contrib_id)
        .flat_map(|same| same.chunks(size).map(<[_]>::to_vec))
        .collect();
    if by_stream.len() <= MAX_PER_HOME {
        return by_stream;
    }
    let size = viewers.len().div_ceil(MAX_PER_HOME).max(size);
    assert!(size <= 64, "{} viewers for one thread, at most {}", viewers.len(), 64 * MAX_PER_HOME);
    viewers.chunks(size).map(<[_]>::to_vec).collect()
}

/// An ingest thread's way to the chunks.
struct StealLinks<'a> {
    sh: &'a Shared,
    /// By contributor; `None` for those of other ingest threads.
    tails: Vec<Option<FeedTail>>,
    /// Where the next search for a sleeping helper starts.
    helper: usize,
}

impl Publish for StealLinks<'_> {
    fn audience(&self, contrib: usize) -> u32 {
        self.sh.viewers_of[contrib]
    }

    fn publish(&mut self, contrib: usize, batch: Arc<FanoutBatch>) -> u64 {
        if let Some(tail) = &mut self.tails[contrib] {
            tail.push(batch);
        }
        let mut helpers = 0;
        for &(home, mask) in &self.sh.audience[contrib] {
            self.sh.claims.mark(home, mask);
            self.sh.wakes[home].notify();
            helpers += mask.count_ones() - 1;
        }
        // Threads that got nothing of this batch themselves and sleep.
        for _ in 0..self.sh.wakes.len() {
            if helpers == 0 {
                break;
            }
            self.helper = (self.helper + 1) % self.sh.wakes.len();
            helpers -= u32::from(self.sh.wakes[self.helper].notify());
        }
        0
    }

    fn wake_all(&self) {
        self.sh.wakes.iter().for_each(|w| w.force());
    }
}

/// What one thread needs besides the chunk it is working on.
struct Worker<'a> {
    me: usize,
    sh: &'a Shared,
    o: &'a ServerOpts,
    join_tx: Option<JoinTx>,
    t0: Instant,
    flusher: GsoFlusher,
    rxm: RxMulti,
    steals: u64,
    pkts: u64,
    fan_us: Vec<u32>,
}

impl Worker<'_> {
    #[inline]
    fn now_us(&self) -> u64 {
        self.t0.elapsed().as_micros() as u64
    }

    /// Sends what viewer `k` has for this instant, at most `cap` packets.
    #[inline]
    fn flush(&mut self, ch: &mut Chunk, k: usize, now_us: u64, cap: usize) {
        use std::os::fd::AsRawFd;
        let (wp, wb) = self.flusher.flush_fd(&mut ch.st.sessions[k], now_us, ch.socks[k].as_raw_fd(), self.o.use_gso, cap);
        ch.st.out.wire_pkts += wp;
        ch.st.out.wire_bytes += wb;
        self.pkts += wp;
        if self.flusher.capped && self.o.continue_capped {
            let due = ch.st.sessions[k].next_timeout_us(now_us).unwrap_or(now_us + 1);
            ch.st.mark_cont(k, due);
        }
    }

    /// One turn of a chunk: `shard_mio`'s, for the chunk's viewers.
    fn serve(&mut self, mut claim: Claim<'_, Chunk>) {
        use std::os::fd::AsRawFd;
        let (home, id) = (claim.home, chunk_id(claim.home, claim.i));
        let ch = &mut *claim;
        if ch.server != self.me {
            ch.server = self.me;
            ch.moves += 1;
        }
        // Not before the claim: the last holder may have read a later time.
        let mut cur_us = self.now_us();
        ch.st.begin_turn(cur_us);

        // 1. Viewer feedback and CHURN_JOIN, from the sockets epoll named.
        let mut ready = self.sh.rx_ready[id].0.swap(0, Ordering::SeqCst);
        while ready != 0 {
            let k = ready.trailing_zeros() as usize;
            ready &= ready - 1;
            let fd = ch.socks[k].as_raw_fd();
            loop {
                let got = self.rxm.recv(fd);
                for i in 0..got {
                    let d = self.rxm.dgram(i);
                    if is_churn_join(d) {
                        ch.st.request_join(id, k, d, self.join_tx.as_ref(), self.o);
                        continue;
                    }
                    ch.st.sessions[k].on_datagram(cur_us, d);
                    ch.st.mark_dirty(k);
                }
                if got < RxMulti::CAP {
                    break;
                }
            }
        }

        // 2. Key exchanges that are done: new session in, WVJA out.
        while let Ok(d) = ch.done_rx.try_recv() {
            ch.st.joins_done.push(d);
        }
        while let Some(d) = ch.st.joins_done.pop() {
            ch.st.install_join(d, self.o);
        }
        while let Some((k, wvja)) = ch.st.next_answer() {
            let _ = self.flusher.send_datagram(ch.socks[k].as_raw_fd(), wvja);
        }

        // 3. Batches from ingest: per viewer, queue and send in one go.
        for feed in &mut ch.feeds {
            while let Some(b) = feed.next() {
                ch.st.pend.push(b);
            }
        }
        if !ch.st.pend.is_empty() {
            ch.st.stage();
            for ci in 0..ch.st.staged_c.len() {
                let c = ch.st.staged_c[ci];
                for vi in 0..ch.st.by_contrib[c].len() {
                    let k = ch.st.by_contrib[c][vi];
                    cur_us = self.now_us();
                    ch.st.enqueue_staged(c, k, cur_us);
                    self.flush(ch, k, cur_us, FLUSH_CAP);
                }
                ch.st.staged_served(c, self.t0, &mut self.fan_us);
            }
            ch.st.unstage();
            cur_us = self.now_us();
        }

        // 4. Viewers that had feedback (or a flush due to continue).
        while let Some(k) = ch.st.dirty_q.pop_front() {
            ch.st.in_dirty[k] = false;
            if ch.st.flushed_at[k] != ch.st.out.turns && ch.st.sessions[k].has_tx_work() {
                self.flush(ch, k, cur_us, FLUSH_CAP);
            }
        }

        // 5. Timers.
        if cur_us + SWEEP_SLACK_US >= ch.next_sweep_us {
            ch.next_sweep_us = cur_us + SWEEP_US;
            for k in 0..ch.st.specs.len() {
                ch.st.sessions[k].on_timer(cur_us);
                if ch.st.sessions[k].has_tx_work() {
                    self.flush(ch, k, cur_us, SWEEP_FLUSH_CAP);
                }
            }
        }

        // The home thread keeps the time for a capped flush.
        let due = ch.st.cont_min_us;
        if due != u64::MAX {
            self.sh.cont_us[home].0.fetch_min(due, Ordering::SeqCst);
            if home != self.me {
                self.sh.wakes[home].notify();
            }
        }
    }

    fn run(&mut self, mut poll: Poll, stop: &AtomicBool, end_us: u64) -> WaitStats {
        let (me, sh) = (self.me, self.sh);
        let mut waiter = Waiter::new(256);
        let mut next_sweep_us = SWEEP_US;
        let mut last = MAX_PER_HOME as u32 - 1;
        loop {
            let now_us = self.now_us();
            if now_us >= end_us || stop.load(Ordering::Relaxed) {
                return waiter.stats();
            }
            let due_us = next_sweep_us.min(sh.cont_us[me].0.load(Ordering::SeqCst));
            let mut wait_us = due_us.saturating_sub(now_us).min(SWEEP_US);
            if wait_us > 0 {
                // About to sleep: say so, then look once more (see `Claims`).
                sh.wakes[me].arm();
                if sh.claims.can_take(me, sh.min_backlog) {
                    wait_us = 0;
                }
            }
            let _ = waiter.wait(&mut poll, Some(Duration::from_micros(wait_us)));
            sh.wakes[me].disarm();
            let turn_us = self.now_us();

            // Which chunks have something to read.
            let mut readable = 0u32;
            for ev in waiter.iter() {
                if ev.token != WAKE_TOKEN {
                    let (i, k) = ((ev.token.0 - 1) / 64, (ev.token.0 - 1) % 64);
                    sh.rx_ready[chunk_id(me, i)].0.fetch_or(1 << k, Ordering::SeqCst);
                    readable |= 1 << i;
                }
            }
            if readable != 0 {
                sh.claims.mark(me, readable);
            }
            // Capped flushes that may go on: the chunks know which.
            if sh.cont_us[me].0.load(Ordering::Relaxed) <= turn_us {
                sh.cont_us[me].0.store(u64::MAX, Ordering::SeqCst);
                sh.claims.mark(me, ((1u64 << sh.claims.len(me)) - 1) as u32);
            }

            // Own chunks in turn, then other threads', the timers in between
            // when they are due.
            loop {
                let now_us = self.now_us();
                if now_us >= next_sweep_us {
                    next_sweep_us = now_us + SWEEP_US;
                    for i in 0..sh.claims.len(me) {
                        if let Some(c) = sh.claims.take_or_mark(me, i) {
                            self.serve(c);
                        }
                    }
                } else if now_us > turn_us + TURN_US {
                    break;
                }
                if let Some(c) = sh.claims.take(me, last) {
                    last = c.i as u32;
                    self.serve(c);
                } else if let Some(c) = sh.claims.steal(me, sh.min_backlog) {
                    self.steals += 1;
                    self.serve(c);
                } else {
                    break;
                }
            }
        }
    }
}

/// The server's line for `--shard-mode steal`.
pub(super) fn run_server(args: &[String], o: &ServerOpts, viewers: &[ViewerSpec]) -> String {
    let so = StealOpts::parse(args);
    let workers = o.workers;
    assert!(so.home != "steal", "--steal-home: contiguous, striped, split or dealt");
    let homes: Vec<Vec<Vec<ViewerSpec>>> = assign_shards(viewers, workers, &so.home).into_iter().map(|v| cut(v, so.chunk)).collect();

    let mut tails: Vec<Option<FeedTail>> = (0..o.contribs).map(|_| Some(FeedTail::new())).collect();
    let mut sizes = vec![0; workers * MAX_PER_HOME];
    let mut audience: Vec<Vec<(usize, u32)>> = vec![Vec::new(); o.contribs];
    let mut viewers_of = vec![0; o.contribs];
    for (home, chunks) in homes.iter().enumerate() {
        for (i, specs) in chunks.iter().enumerate() {
            sizes[chunk_id(home, i)] = specs.len();
            for v in specs {
                viewers_of[v.contrib_id] += 1;
                match audience[v.contrib_id].last_mut() {
                    Some((h, mask)) if *h == home => *mask |= 1 << i,
                    _ => audience[v.contrib_id].push((home, 1 << i)),
                }
            }
        }
    }
    let (join_tx, join_pool, done_rxs) = join_queues(&sizes);
    let mut done_rxs: Vec<_> = done_rxs.into_iter().map(Some).collect();
    let join_tx = (o.join_workers > 0).then_some(join_tx);

    let (mut polls, mut wakes) = (Vec::with_capacity(workers), Vec::with_capacity(workers));
    let mut owned: Vec<Vec<Chunk>> = Vec::with_capacity(workers);
    for (home, chunks) in homes.into_iter().enumerate() {
        let poll = Poll::new().expect("shard poll");
        let waker = Arc::new(Waker::new(poll.registry(), WAKE_TOKEN).expect("waker"));
        wakes.push(Arc::new(ShardWake::new(WakeHandle::Mio(waker))));
        let build = |(i, specs): (usize, Vec<ViewerSpec>)| {
            let socks = specs
                .iter()
                .enumerate()
                .map(|(k, v)| {
                    let mut s = mio::net::UdpSocket::from_std(bind_connected_std_udp(v.addr, SOCK_BUF_VIEWER));
                    poll.registry().register(&mut s, Token(1 + i * 64 + k), MioInterest::READABLE).unwrap();
                    s
                })
                .collect();
            let mut streams: Vec<usize> = specs.iter().map(|v| v.contrib_id).collect();
            streams.dedup();
            Chunk {
                st: ShardState::new(specs, o),
                socks,
                feeds: streams.iter().map(|&c| tails[c].as_ref().unwrap().subscribe()).collect(),
                done_rx: done_rxs[chunk_id(home, i)].take().unwrap(),
                next_sweep_us: SWEEP_US,
                server: home,
                moves: 0,
            }
        };
        owned.push(chunks.into_iter().enumerate().map(build).collect());
        polls.push(poll);
    }
    let sh = Shared {
        claims: Claims::new(owned),
        rx_ready: (0..workers * MAX_PER_HOME).map(|_| Aligned(AtomicU64::new(0))).collect(),
        cont_us: (0..workers).map(|_| Aligned(AtomicU64::new(u64::MAX))).collect(),
        wakes,
        audience,
        viewers_of,
        min_backlog: so.min_backlog,
    };

    let u0 = read_proc_usage();
    let t0 = Instant::now();
    let end_us = o.secs * 1_000_000;
    let stop = AtomicBool::new(false);
    let (mut outs, ins): (Vec<ShardOut>, Vec<IngestOut>) = std::thread::scope(|sc| {
        let (sh, stop) = (&sh, &stop);
        for _ in 0..o.join_workers {
            let pool = &join_pool;
            sc.spawn(move || {
                join_worker(pool, o.encrypt, stop, |id| {
                    sh.claims.mark(id / MAX_PER_HOME, 1 << (id % MAX_PER_HOME));
                    sh.wakes[id / MAX_PER_HOME].notify();
                });
            });
        }
        let threads: Vec<_> = polls
            .into_iter()
            .enumerate()
            .map(|(me, poll)| {
                let join_tx = join_tx.clone();
                sc.spawn(move || {
                    if o.pin && !pin_thread(me) {
                        eprintln!("server: thread {me} could not be pinned");
                    }
                    let cpu_start = thread_cpu_ms();
                    let mut w =
                        Worker { me, sh, o, join_tx, t0, flusher: GsoFlusher::new(), rxm: RxMulti::new(), steals: 0, pkts: 0, fan_us: Vec::new() };
                    let waits = w.run(poll, stop, end_us);
                    ShardOut {
                        turns: waits.waits,
                        syscalls: waits.syscalls + w.rxm.calls + w.flusher.sends,
                        send_errors: w.flusher.send_errors,
                        steals: w.steals,
                        worker_pkts: w.pkts,
                        fan_us: w.fan_us,
                        cpu_ms: thread_cpu_ms() - cpu_start,
                        ..ShardOut::default()
                    }
                })
            })
            .collect();
        drop(join_tx);

        let rx_threads = o.contribs.clamp(1, 4);
        let ingest: Vec<_> = (0..rx_threads)
            .map(|rt| {
                let mine = (0..o.contribs).map(|c| if c % rx_threads == rt { tails[c].take() } else { None }).collect();
                let links = StealLinks { sh, tails: mine, helper: rt };
                sc.spawn(move || run_ingest(rt, rx_threads, o, links, stop, t0, end_us))
            })
            .collect();
        (
            threads.into_iter().map(|h| h.join().expect("shard thread")).collect(),
            ingest.into_iter().map(|h| h.join().expect("ingest thread")).collect(),
        )
    });
    let u1 = read_proc_usage();
    let wall_s = t0.elapsed().as_secs_f64();

    // What was counted per chunk goes to the line's totals.
    let wakes = sh.wakes.iter().map(|w| w.writes.load(Ordering::Relaxed)).sum();
    let (mut moves, mut n_chunks) = (0, 0);
    for ch in sh.claims.into_chunks() {
        n_chunks += 1;
        moves += ch.moves;
        outs[0].add_counts(&ch.st.out);
    }
    let line = ServerLine { name: "rust-mio", datapath: "epoll", uring_sock: "", viewers: viewers.len(), wall_s, u0, u1, wakes };
    let more = format!(
        ",\"steal_home\":\"{}\",\"steal_chunk\":{},\"steal_min\":{},\"chunks\":{n_chunks},\"chunk_moves\":{moves}",
        so.home, so.chunk, so.min_backlog
    );
    server_line(o, &line, &outs, &ins, &more)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(n: u32) -> Arc<FanoutBatch> {
        let mut b = BatchBuilder::new();
        let pkt = DeliveredPacket {
            conn_id: 1,
            seq: n,
            frame_id: n,
            frag_idx: 0,
            frag_count: 1,
            priority: Priority::Idr,
            len: 4,
            sender_ts_us: 0,
            delivery_us: 0,
            recovered_by_fec: false,
            retransmitted: false,
        };
        b.push(pkt, &n.to_le_bytes());
        b.take(0).unwrap()
    }

    /// Every reader of a feed gets every batch from its subscription on,
    /// once and in order, while the writer goes on; a batch is freed when the
    /// last reader has passed it.
    #[test]
    fn a_feed_gives_every_reader_every_batch_in_order_and_frees_them() {
        let mut tail = FeedTail::new();
        tail.push(batch(999));
        const N: u32 = 20_000;
        std::thread::scope(|sc| {
            for _ in 0..3 {
                let mut cur = tail.subscribe();
                sc.spawn(move || {
                    let mut want = 0;
                    while want < N {
                        match cur.next() {
                            Some(b) => {
                                assert_eq!(b.frags[0].frame_id, want);
                                want += 1;
                            }
                            None => std::thread::yield_now(),
                        }
                    }
                    assert!(cur.next().is_none());
                });
            }
            for n in 0..N {
                tail.push(batch(n));
            }
        });

        let mut slow = tail.subscribe();
        let b = batch(0);
        tail.push(Arc::clone(&b));
        (1..4).for_each(|n| tail.push(batch(n)));
        assert_eq!(Arc::strong_count(&b), 2);
        assert_eq!(slow.next().unwrap().frags[0].frame_id, 0);
        slow.next().unwrap();
        assert_eq!(Arc::strong_count(&b), 1, "nobody can read it any more");
    }

    /// A reader dropped a long way behind frees what only it kept, without
    /// recursion.
    #[test]
    fn a_reader_far_behind_is_dropped_without_overflowing_the_stack() {
        let mut tail = FeedTail::new();
        let cur = tail.subscribe();
        let b = batch(0);
        (0..200_000).for_each(|_| tail.push(Arc::clone(&b)));
        drop(cur);
        assert_eq!(Arc::strong_count(&b), 2, "the last one stays with the writer");
    }

    #[test]
    fn chunks_hold_one_stream_each_until_there_are_too_many() {
        let args = |contribs: usize, n: usize| -> Vec<ViewerSpec> {
            let a = format!("--contribs {contribs} --aud-groups 127.0.0.1:10000:{n}:2:80");
            parse_server_opts(&a.split(' ').map(str::to_string).collect::<Vec<_>>(), DEFAULT_SHARD_MODE).1
        };
        for (contribs, n, size, want) in [(4, 64, 8, 8), (1, 64, 8, 8), (3, 10, 8, 3), (2, 256, 8, 32), (1, 0, 8, 0)] {
            let chunks = cut(args(contribs, n), size);
            assert_eq!(chunks.len(), want, "{contribs} {n} {size}");
            assert!(chunks.iter().all(|c| c.len() <= size && c.iter().all(|v| v.contrib_id == c[0].contrib_id)));
            assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), n);
        }
        for (contribs, n) in [(40, 40), (1, 2_048), (5, 1_000)] {
            let chunks = cut(args(contribs, n), 8);
            assert!(chunks.len() <= MAX_PER_HOME && chunks.iter().all(|c| c.len() <= 64), "{contribs} {n}");
            assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), n);
        }
    }
}
