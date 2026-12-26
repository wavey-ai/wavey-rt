//! What a session gives back when its stream has stopped, so that a quiet one
//! takes no more than one that never had a stream.
//!
//! Both directions keep the storage of their packets for the packets to come:
//! that is right while a stream goes on, and costs a server with thousands of
//! quiet viewers two to fifty times what the sessions themselves take. A
//! direction that has rested for [`SessionLimits::memory_hold_us`] frees all of
//! it and is as it was before its first packet; the next one takes it again,
//! which is a dozen calls of the allocator. What has been set up on purpose
//! ([`Session::prealloc_tx`], [`Session::prealloc_rx`]) stays.

use super::*;

/// Payload chunks (92 KiB each) freed in one call: other sessions of the thread
/// wait for it.
const CHUNKS_AT_ONCE: usize = 4;

impl SndRing {
    /// Frees up to `most` of the parked payload chunks, and returns how many
    /// bytes they had.
    fn free_chunks(&mut self, most: usize) -> usize {
        let free = self.data_pool.len().min(most).min(CHUNKS_AT_ONCE);
        self.data_pool.drain(self.data_pool.len() - free..).for_each(Chunk::park);
        free * CHUNK_BYTES
    }

    /// Frees what was parked all the time since the last call.
    fn trim(&mut self) -> usize {
        let freed = self.free_chunks(self.data_least as usize);
        let unused = self.block_pool.len().min(self.block_least as usize);
        self.block_pool.truncate(self.block_pool.len() - unused);
        self.data_least = self.data_pool.len() as u32;
        self.block_least = self.block_pool.len() as u32;
        freed
    }
}

/// Payload chunks of sessions that are gone. Each has to be unmapped by itself,
/// 5 µs, and a server's sessions may all go at the same instant.
#[doc(hidden)]
pub struct Leftover(Vec<Chunk>);

impl Leftover {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    #[allow(clippy::len_without_is_empty)]
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Drops the session, but keeps its payload chunks.
    pub fn take(&mut self, mut s: Box<Session>) {
        self.0.append(&mut s.snd.data_pool);
        self.0.extend(s.snd.chunks.iter_mut().filter_map(|c| c.data.take()));
    }

    /// Gives up to `most` of them to the thread's next senders or back to the
    /// system.
    pub fn free(&mut self, most: usize) {
        self.0.drain(self.0.len().saturating_sub(most)..).for_each(Chunk::park);
        if self.0.is_empty() {
            self.0 = Vec::new();
        }
    }
}

impl Session {
    /// Frees what the send direction keeps for its next packets and has not
    /// needed for [`SessionLimits::memory_hold_us`]. Once nothing has been sent
    /// for that long and all of it is acknowledged or given up, that is
    /// everything: slots, payload chunks, tables and queues. While the stream
    /// goes on it is what a larger burst had taken: a frame of one's own that a
    /// viewer once got next to a broadcast no longer costs it 92 KiB for good.
    /// Returns how many bytes of payload chunks went, and whether to call again
    /// later: `false` once there is nothing left to free, until the next send.
    ///
    /// For a loop that looks at its sessions every few seconds, as the engine of
    /// `wavey-rt-mio` does. It changes nothing that the peer can observe, and
    /// without it only the memory stays. A call frees four chunks at most. On
    /// 64-bit Linux the thread keeps some of them for its next senders, until
    /// [`release_spare_chunks`](super::release_spare_chunks).
    pub fn release_send_memory(&mut self, now_us: u64) -> (usize, bool) {
        let hold = self.memory_hold_us();
        if !self.tx_used || self.tx_kept || hold == u64::MAX {
            return (0, false);
        }
        if now_us >= self.snd_reclaim_at_us {
            self.reclaim_send_by_age(now_us);
        }
        if now_us.saturating_sub(self.snd_tail_last_us) < hold
            || self.snd_first != self.snd_next_seq
            || self.has_unsent_media()
        {
            if now_us < self.snd.trim_at_us {
                return (0, true);
            }
            self.snd.trim_at_us = now_us.saturating_add(hold);
            return (self.snd.trim(), true);
        }
        let freed = self.snd.free_chunks(usize::MAX);
        // As an idle `poll_transmit`, which leaves out what an unused direction
        // cannot have: until its time line has ended, the pacer is at work.
        self.pacer.on_idle(now_us);
        if !self.snd.data_pool.is_empty()
            || !self.snd_echo_memo.is_empty()
            || !self.pacer.is_idle()
        {
            return (freed, true);
        }
        // Every slot is free, so nothing refers to a run of packets either.
        self.snd.release_runs(self.snd_first);
        debug_assert!(self.snd.occ.iter().all(|&w| w == 0) && self.snd.runs.is_empty());
        self.snd = SndRing::new();
        self.snd_rexmit = VecDeque::new();
        self.snd_copies = VecDeque::new();
        self.snd_reactive_repairs = VecDeque::new();
        self.snd_proactive_repairs = VecDeque::new();
        self.eligible_scratch = Vec::new();
        self.duplicate.1 = Vec::new();
        self.snd_echo_memo = EchoMemo::new();
        if self.snd_probed.is_empty() {
            self.snd_probed = EchoMemo::new();
        }
        self.tx_used = false;
        (freed, false)
    }

    /// The same for the room for loss recovery and reports, when nothing has
    /// arrived for the hold time; the next loss takes it again (`set_lossy`).
    /// The last packets stay: the application may not have read them.
    pub(super) fn release_receive_scratch(&mut self) {
        if self.rx_kept
            || !(self.holes.is_empty()
                && self.nak_copies.is_empty()
                && self.pending_fec_losses.is_empty()
                && self.fec_dec.active_pivots() == 0)
        {
            return;
        }
        // Credits are for originals that were overtaken by a repair, and none
        // is that late.
        self.credits = Credits::default();
        self.settle_lossy();
        self.rcv.ready = false;
        self.fec_dec = FecDecoder::new();
        self.holes.shrink(0);
        self.nak_copies = VecDeque::new();
        self.pending_fec_losses = VecDeque::new();
        self.naks_scratch = Vec::new();
        self.fec_recovered_meta = Vec::new();
        self.fec_recovered_slab = Vec::new();
        self.ctrl_spare = Vec::new();
        if self.ctrl_queue.is_empty() {
            self.ctrl_queue = VecDeque::new();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything that leaves two sessions and everything they deliver.
    #[derive(PartialEq, Debug, Default)]
    struct Seen {
        datagrams: Vec<(u64, bool, u8, Vec<u8>)>,
        delivered: Vec<(u64, u32, u16, usize)>,
    }

    #[derive(Clone, Debug)]
    struct Case {
        cfg: SessionConfig,
        encrypted: bool,
        /// Datagrams lost, per mille.
        loss: u64,
        /// The first sequence number.
        first: u32,
        /// Frames, and the pause after them (ms).
        bursts: Vec<(u32, u32)>,
        /// Between these times (ms) nothing that this end sends arrives.
        silent: Vec<(Range<u64>, usize)>,
    }

    impl Case {
        fn new(encrypted: bool, loss: u64, first: u32) -> Self {
            let mut cfg = SessionConfig {
                latency_us: 200_000,
                ring_slots: 1_024,
                ..SessionConfig::default()
            };
            cfg.limits.memory_hold_us = 1_000_000;
            let bursts = [(3, 20_000), (40, 900), (2, 7_000), (90, 3_000), (1, 20_000), (30, 20_000)];
            Self { cfg, encrypted, loss, first, bursts: bursts.to_vec(), silent: Vec::new() }
        }

        /// Any configuration, with pauses around the hold time.
        fn random(seed: u64) -> Self {
            let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut below = |n: u64| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 20) % n
            };
            let mut c = Self::new(below(2) == 0, [0, 5, 30, 150, 400][below(5) as usize], below(1 << 32) as u32);
            c.cfg.latency_us = [20_000, 80_000, 200_000, 700_000][below(4) as usize];
            c.cfg.delivery_mode = [DeliveryMode::Tsbpd, DeliveryMode::Immediate][below(2) as usize];
            c.cfg.fec_mode = [FecMode::Off, FecMode::Adaptive, FecMode::FixedPpm(200_000)][below(3) as usize];
            c.cfg.feedback = [FeedbackMode::Steady, FeedbackMode::OnChange][below(2) as usize];
            c.cfg.ring_slots = [256, 1_024, 16_384][below(3) as usize];
            c.cfg.limits.memory_hold_us = 2 * c.cfg.latency_us + below(1_500_000);
            for b in &mut c.bursts {
                *b = (1 + below(40) as u32, below(5_000) as u32);
            }
            // In every other case an end is not heard for a while, so that the
            // other one gives packets up by their age.
            for _ in 0..below(2) * 3 {
                let from = 1_000 + below(20_000);
                c.silent.push((from..from + 300 + below(7_000), below(2) as usize));
            }
            c
        }
    }

    struct Link {
        ends: [Session; 2],
        seen: Seen,
        rng: u64,
        loss: u64,
        silent: Vec<(Range<u64>, usize)>,
        /// On their way: when they arrive, at which end.
        way: VecDeque<(u64, usize, Vec<u8>)>,
        frees: bool,
        /// How often it looks for what it may free (µs).
        every: u64,
        freed: usize,
        rested: u32,
    }

    impl Link {
        fn new(frees: bool, case: &Case) -> Self {
            let first = case.first;
            let one = |tx, rx| {
                let mut s = Session::new(SessionConfig {
                    crypto: case.encrypted.then(|| SessionCrypto::from_keys(tx, rx)),
                    peer_conn_id: 1,
                    local_conn_id: 1,
                    ..case.cfg.clone()
                });
                // (With the same hold time: past it both decoders forget the
                // equations that are of no use any more.)
                s.rx_kept = !frees;
                // As a stream that has gone on for long.
                s.snd_first = first;
                s.snd_next_new = first;
                s.snd_next_seq = first;
                assert!(s.start_receiver_at(first));
                s
            };
            Self {
                ends: [one([1; 32], [2; 32]), one([2; 32], [1; 32])],
                seen: Seen::default(),
                rng: 7,
                loss: case.loss,
                silent: case.silent.clone(),
                way: VecDeque::new(),
                frees,
                every: 500_000,
                freed: 0,
                rested: 0,
            }
        }

        fn turn(&mut self, now: u64) {
            let mut buf = [0u8; MAX_DATAGRAM_LEN];
            while self.way.front().is_some_and(|w| w.0 <= now) {
                let (_, to, mut d) = self.way.pop_front().unwrap();
                self.ends[to].on_datagram(now, &mut d);
            }
            for i in 0..2 {
                self.ends[i].on_timer(now);
                while let Some((path, n)) = self.ends[i].poll_transmit(now, &mut buf) {
                    self.seen.datagrams.push((now, i == 0, path, buf[..n].to_vec()));
                    self.rng = self.rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    let silent = |s: &(Range<u64>, usize)| s.1 == i && s.0.contains(&(now / 1_000));
                    if (self.rng >> 33) % 1_000 >= self.loss && !self.silent.iter().any(silent) {
                        self.way.push_back((now + 15_000, 1 - i, buf[..n].to_vec()));
                    }
                }
                let seen = &mut self.seen.delivered;
                while self.ends[i]
                    .recv_packet_with(now, |m, p| {
                        seen.push((now, m.frame_id, m.frag_idx, p.len()));
                    })
                    .is_some()
                {}
                if self.frees && now % self.every == 0 {
                    let was = self.ends[i].tx_used;
                    let (bytes, _) = self.ends[i].release_send_memory(now);
                    self.freed += bytes;
                    self.rested += u32::from(was && !self.ends[i].tx_used);
                }
            }
        }
    }

    /// Bursts of both ends with pauses between them.
    fn play(frees: bool, case: &Case) -> Link {
        play_on(Link::new(frees, case), case)
    }

    fn play_on(mut l: Link, case: &Case) -> Link {
        let mut now = 1_000_000;
        for &(burst, pause_ms) in &case.bursts {
            for n in 0..burst {
                let len = if n % 25 == 1 { 120_000 } else { 3_000 };
                let frame: Vec<u8> = (0..len).map(|i: u32| (i * 7 + n) as u8).collect();
                let _ = l.ends[0].send_frame(now, n, Priority::Ref, &frame);
                if n % 3 == 0 {
                    let shared = SharedPayload::from_vec(frame[..2_000].to_vec());
                    let _ = l.ends[1].send_frame_shared(now, n, Priority::Ref, &shared);
                }
                for _ in 0..20 {
                    now += 1_000;
                    l.turn(now);
                }
            }
            for _ in 0..pause_ms {
                now += 1_000;
                l.turn(now);
            }
        }
        l
    }

    /// A session that gives its memory back when it rests sends the same
    /// datagrams at the same times as one that never does, byte for byte, and
    /// delivers the same.
    #[test]
    fn nobody_can_tell_that_a_session_gave_its_memory_back() {
        for (encrypted, loss) in [(true, 0), (true, 20), (false, 100), (true, 250)] {
            for first in [0, u32::MAX - 150] {
                let case = Case::new(encrypted, loss, first);
                let (kept, gave) = (play(false, &case), play(true, &case));
                assert!(gave.freed >= CHUNK_BYTES, "{loss}: {} bytes", gave.freed);
                assert!(gave.rested >= 6, "{loss}: at rest {} times", gave.rested);
                assert!(gave.ends.iter().all(|s| !s.tx_used && !s.rcv.ready));
                assert!(kept.ends.iter().all(|s| s.tx_used && s.rcv.ready));
                same(&kept, &gave, &case);
            }
        }
    }

    fn same(kept: &Link, gave: &Link, case: &Case) {
        let (a, b) = (&kept.seen.datagrams, &gave.seen.datagrams);
        if let Some(i) = (0..a.len().max(b.len())).find(|&i| a.get(i) != b.get(i)) {
            let [a, b] = [a, b].map(|d| d.get(i).map(|d| (d.0, d.1, d.3.len(), d.3[1])));
            panic!("datagram {i} is {b:?}, not {a:?}: {case:?}");
        }
        assert!(kept.seen == gave.seen, "{case:?}");
        for i in 0..2 {
            let stats = |l: &Link| format!("{:?}", l.ends[i].stats());
            assert_eq!(stats(kept), stats(gave), "{case:?}");
        }
    }

    #[test]
    fn nor_with_any_configuration() {
        // (More: `REST_CASES=5000`.)
        let cases = std::env::var("REST_CASES").map_or(60, |n| n.parse().unwrap());
        let mut rested = 0;
        for seed in 0..cases {
            let case = Case::random(seed);
            let (kept, gave) = (play(false, &case), play(true, &case));
            same(&kept, &gave, &case);
            rested += gave.rested;
        }
        assert!(u64::from(rested) >= 3 * cases, "at rest {rested} times");
    }

    /// Nor with a hold time shorter than the pauses inside a stream, where the
    /// pacer may still be at work when everything is acknowledged. (Of the send
    /// direction only: a receiver that forgets so soon may take what comes after
    /// that for lost.)
    #[test]
    fn nor_with_a_slow_pacer_and_a_short_hold() {
        let cases = std::env::var("REST_CASES").map_or(60, |n| n.parse().unwrap());
        let mut rested = 0;
        for seed in 0..cases {
            let mut case = Case::random(seed ^ 0x5eed_0000);
            case.cfg.max_bw_bps = [0, 60_000, 250_000, 2_000_000, 125_000_000][seed as usize % 5];
            case.cfg.pacer_quantum_us = [0, 350, 5_000][seed as usize % 3];
            case.cfg.limits.memory_hold_us = [1_000, 20_000, 300_000][seed as usize / 3 % 3];
            case.cfg.repair_timing = [RepairTiming::Spread, RepairTiming::FrameEnd][seed as usize / 2 % 2];
            let run = |frees| {
                let mut l = Link::new(frees, &case);
                l.ends.iter_mut().for_each(|s| s.rx_kept = true);
                l.every = [1_000, 7_000, 500_000][seed as usize % 3];
                play_on(l, &case)
            };
            let (kept, gave) = (run(false), run(true));
            same(&kept, &gave, &case);
            rested += gave.rested;
        }
        assert!(u64::from(rested) >= 3 * cases, "at rest {rested} times");
    }

    /// Nor where packets are waited for longer than the hold time, or for ever.
    #[test]
    fn nor_with_more_latency_than_hold() {
        let cases = std::env::var("REST_CASES").map_or(40, |n| n.parse().unwrap());
        for seed in 0..cases {
            let mut case = Case::random(seed ^ 0x1a7e_0000);
            case.cfg.latency_us = [0, 3_000_000][seed as usize % 2];
            case.cfg.limits.memory_hold_us = 600_000 + 100_000 * (seed % 9);
            let (kept, gave) = (play(false, &case), play(true, &case));
            same(&kept, &gave, &case);
        }
    }

    /// What was set up ahead of its use, and a hold time without end, stay.
    #[test]
    fn what_was_taken_on_purpose_stays() {
        let mut l = Link::new(true, &Case::new(false, 0, 0));
        l.ends[0].prealloc_tx();
        l.ends[1].prealloc_rx();
        let _ = l.ends[0].send_frame(1_000_000, 1, Priority::Ref, &[1; 5_000]);
        for t in 1_000..30_000 {
            l.turn(t * 1_000);
        }
        assert_eq!((l.freed, l.rested), (0, 0));
        assert_eq!(l.ends[0].release_send_memory(u64::MAX), (0, false));
        assert!(l.ends[0].tx_used && l.ends[0].snd.data_pool.len() == 4);
        assert!(l.ends[1].rcv.ready && l.ends[1].ctrl_spare.len() == 8);
    }

    /// The end of a broadcast: the streams of many sessions of one thread stop
    /// at the same instant. Their memory is freed a few sessions at a time.
    #[test]
    fn streams_that_stop_together_do_not_free_together() {
        const N: u32 = 2_000;
        let cfg = |conn_id| SessionConfig {
            peer_conn_id: conn_id,
            local_conn_id: conn_id,
            ..SessionConfig::default()
        };
        let (mut now, mut buf) = (1_000_000, [0u8; MAX_DATAGRAM_LEN]);
        let mut viewers: Vec<Session> = (0..N)
            .map(|i| {
                let mut from = Session::new(cfg(0x4000_0000 + i));
                let mut s = Session::new(cfg(0x4000_0000 + i));
                from.send_frame(now, 1, Priority::Ref, &[1; 160]).unwrap();
                let (_, n) = from.poll_transmit(now, &mut buf).unwrap();
                assert!(s.on_datagram(now, &mut buf[..n]));
                while s.recv_packet_with(now, |_, _| ()).is_some() {}
                s
            })
            .collect();
        let hold = viewers[0].memory_hold_us();
        let ends = now + 4 * hold;
        let (mut looks, mut freed, mut wakes) = (0, 0, 0);
        while now <= ends {
            let (mut at_once, mut freed_at_once) = (0, 0);
            for s in &mut viewers {
                at_once += u32::from(s.rcv_trim_at_us <= now);
                let was = s.rcv.ready;
                s.on_timer(now);
                while s.poll_transmit(now, &mut buf).is_some() {}
                freed_at_once += u32::from(was && !s.rcv.ready);
            }
            looks = looks.max(at_once);
            wakes += u32::from(at_once > 0);
            freed = freed.max(freed_at_once);
            now += 1_000;
        }
        assert!(viewers.iter().all(|s| !s.rcv.ready && s.rcv_trim_at_us == u64::MAX));
        // (2,000 in the quarter of five seconds are 6.6 every four milliseconds.)
        assert!(looks <= 16 && freed <= 16, "{looks} look at once, {freed} free their memory");
        // Nor does each wake the thread: three looks of each are 6,000.
        assert!(wakes <= 2_000, "{wakes} times somebody looked");
    }

    /// A stream that goes on keeps what it needs, and gives back what a burst
    /// took beyond that, a few at a time.
    #[test]
    fn a_burst_does_not_keep_its_memory() {
        let mut l = Link::new(true, &Case::new(false, 0, 0));
        l.ends[0].snd_mask = 1_023;
        let mut now = 1_000_000;
        let mut most = 0;
        for n in 0..500 {
            let len = if n == 5 { 1_200_000 } else { 3_000 };
            assert!(l.ends[0].send_frame(now, n, Priority::Ref, &vec![1; len]).is_some());
            for _ in 0..20 {
                now += 1_000;
                let before = l.freed;
                l.turn(now);
                assert!(l.freed - before <= CHUNKS_AT_ONCE * CHUNK_BYTES);
                most = most.max(l.ends[0].snd.data_pool.len());
            }
        }
        assert!(most > 2 * CHUNKS_AT_ONCE, "{most}");
        assert_eq!(l.rested, 0);
        let snd = &l.ends[0].snd;
        assert!(snd.data_pool.len() <= 1 && snd.block_pool.len() <= 1);
    }
}
