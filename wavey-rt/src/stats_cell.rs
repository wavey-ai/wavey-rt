//! A published [`SessionStats`] snapshot that the I/O thread writes and
//! any thread reads, without a lock on either side.
//!
//! There are two places for a snapshot, used in turn, and a sequence number
//! whose lowest bit says which of them holds the latest: the writer (one
//! thread) fills the other one and then counts the sequence up. A reader
//! takes the latest and looks at the sequence again; if it has not moved,
//! the writer has not begun to use that place again. So neither side waits
//! for the other: a writer stopped half-way through a publication leaves
//! the previous snapshot to be read, and a reader has to try again only if
//! a whole publication (one every 20 ms at most) was completed meanwhile.
//!
//! The places are atomic words, so there is no data race to reason about
//! and no `unsafe`. Every access is `SeqCst`, which gives all of them one
//! total order: a word written by the publication after next comes after
//! the next publication's sequence number, so a reader that reads such a
//! word finds the sequence changed.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
use wavey_rt_core::SessionStats;

const WORDS: usize = 20;

pub(crate) struct StatsCell {
    /// Publications so far; 0: none yet. The latest is in
    /// `places[seq & 1]`.
    seq: AtomicU32,
    places: [[AtomicU64; WORDS]; 2],
}

impl StatsCell {
    pub(crate) fn new() -> Self {
        Self {
            seq: AtomicU32::new(0),
            places: [const { [const { AtomicU64::new(0) }; WORDS] }; 2],
        }
    }

    pub(crate) fn with(stats: Option<SessionStats>) -> Self {
        let cell = Self::new();
        if let Some(s) = stats {
            cell.publish(&s);
        }
        cell
    }

    /// Single writer.
    pub(crate) fn publish(&self, stats: &SessionStats) {
        // Skip 0 on wrap-around: 0 means "never published".
        let next = match self.seq.load(SeqCst).wrapping_add(1) {
            0 => 2,
            n => n,
        };
        self.write(next, &pack(stats));
        self.seq.store(next, SeqCst);
    }

    /// Fills the place of publication `seq`.
    fn write(&self, seq: u32, words: &[u64]) {
        for (cell, w) in self.places[seq as usize & 1].iter().zip(words) {
            cell.store(*w, SeqCst);
        }
    }

    /// Any thread. `None` until the first publication.
    pub(crate) fn read(&self) -> Option<SessionStats> {
        let mut seq = self.seq.load(SeqCst);
        loop {
            if seq == 0 {
                return None;
            }
            let place = &self.places[seq as usize & 1];
            let words = std::array::from_fn(|i| place[i].load(SeqCst));
            match self.seq.load(SeqCst) {
                now if now == seq => return Some(unpack(&words)),
                now => seq = now,
            }
        }
    }
}

/// Field by field, with no `..`: a field added to `SessionStats` stops the
/// build here instead of silently reading as zero in every snapshot.
fn pack(s: &SessionStats) -> [u64; WORDS] {
    let SessionStats {
        wire_sent,
        wire_dropped,
        enqueue_rejected,
        out_of_window,
        pkts_sent,
        bytes_sent,
        pkts_rexmit,
        repairs_proactive_sent,
        repairs_coded_arq_sent,
        pkts_recv,
        bytes_recv,
        pkts_dup,
        pkts_belated,
        pkts_dropped,
        pkts_fec_recovered,
        tail_naks_triggered,
        feedback_sent,
        feedback_recv,
        srtt_us,
        rttvar_us,
        loss_ppm,
        burst_fp8,
    } = *s;
    [
        wire_sent,
        wire_dropped,
        enqueue_rejected,
        out_of_window,
        pkts_sent,
        bytes_sent,
        pkts_rexmit,
        repairs_proactive_sent,
        repairs_coded_arq_sent,
        pkts_recv,
        bytes_recv,
        pkts_dup,
        pkts_belated,
        pkts_dropped,
        pkts_fec_recovered,
        tail_naks_triggered,
        feedback_sent,
        feedback_recv,
        (u64::from(srtt_us) << 32) | u64::from(rttvar_us),
        (u64::from(loss_ppm) << 32) | u64::from(burst_fp8),
    ]
}

fn unpack(w: &[u64; WORDS]) -> SessionStats {
    SessionStats {
        wire_sent: w[0],
        wire_dropped: w[1],
        enqueue_rejected: w[2],
        out_of_window: w[3],
        pkts_sent: w[4],
        bytes_sent: w[5],
        pkts_rexmit: w[6],
        repairs_proactive_sent: w[7],
        repairs_coded_arq_sent: w[8],
        pkts_recv: w[9],
        bytes_recv: w[10],
        pkts_dup: w[11],
        pkts_belated: w[12],
        pkts_dropped: w[13],
        pkts_fec_recovered: w[14],
        tail_naks_triggered: w[15],
        feedback_sent: w[16],
        feedback_recv: w[17],
        srtt_us: (w[18] >> 32) as u32,
        rttvar_us: w[18] as u32,
        loss_ppm: (w[19] >> 32) as u32,
        burst_fp8: w[19] as u16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    /// A snapshot whose every field is a function of `n`, so a reader can
    /// tell a consistent one from a mix of two publications.
    fn stats(n: u64) -> SessionStats {
        unpack(&std::array::from_fn(|i| match i {
            18 => ((n & 0xFFFF_FFFF) << 32) | (n & 0xFFFF_FFFF),
            19 => ((n & 0xFFFF_FFFF) << 32) | (n & 0xFFFF),
            _ => n.wrapping_mul(i as u64 + 1),
        }))
    }

    #[test]
    fn every_field_round_trips() {
        let cell = StatsCell::new();
        assert!(cell.read().is_none());
        let s = stats(0x0123_4567_89AB_CDEF);
        cell.publish(&s);
        assert_eq!(pack(&cell.read().unwrap()), pack(&s));
        // All 22 fields are distinguishable in the packed form.
        let packed = pack(&stats(3));
        assert_eq!(packed[17], 3 * 18);
        assert_eq!(packed[19], (3 << 32) | 3);
    }

    /// Three readers against a writer that publishes as fast as it can.
    /// The writer goes on until every reader has taken a good number of
    /// snapshots (on a loaded machine a reader may not even have started
    /// when a fixed number of publications is over), and leaves the gap a
    /// real writer leaves between publications, only much shorter.
    #[test]
    fn readers_never_see_a_torn_snapshot() {
        const READS: u64 = if cfg!(miri) { 50 } else { 2_000 };
        const PUBLICATIONS: u64 = if cfg!(miri) { 500 } else { 200_000 };
        let cell = Arc::new(StatsCell::new());
        let stop = Arc::new(AtomicBool::new(false));
        let reads: Arc<[AtomicU64; 3]> = Arc::new([const { AtomicU64::new(0) }; 3]);
        cell.publish(&stats(1));
        let readers: Vec<_> = (0..3)
            .map(|r| {
                let (cell, stop, reads) = (cell.clone(), stop.clone(), reads.clone());
                std::thread::spawn(move || {
                    while !stop.load(SeqCst) {
                        let got = cell.read().unwrap();
                        assert_eq!(
                            pack(&got),
                            pack(&stats(got.wire_sent)),
                            "fields from two publications"
                        );
                        reads[r].fetch_add(1, SeqCst);
                    }
                })
            })
            .collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut n = 1u64;
        while n < PUBLICATIONS || reads.iter().any(|r| r.load(SeqCst) < READS) {
            n += 1;
            cell.publish(&stats(n));
            for _ in 0..16 {
                std::hint::spin_loop();
            }
            if n % 4_096 == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the readers made {reads:?} reads in {n} publications"
                );
                std::thread::yield_now();
            }
        }
        stop.store(true, SeqCst);
        for r in readers {
            r.join().expect("a reader saw a torn snapshot");
        }
        assert_eq!(cell.read().unwrap().wire_sent, n);
    }

    /// The writer is stopped half-way through a publication: readers get
    /// the one before, at once.
    #[test]
    fn a_reader_does_not_wait_for_a_writer_stopped_half_way() {
        let cell = Arc::new(StatsCell::new());
        for n in 1..=3 {
            cell.publish(&stats(n));
            cell.write(n as u32 + 1, &pack(&stats(n + 1))[..WORDS / 2]);
            let (tell, told) = std::sync::mpsc::channel();
            let reader = cell.clone();
            std::thread::spawn(move || {
                let _ = tell.send(reader.read().map(|s| pack(&s)));
            });
            let got = told
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the reader waits for the writer");
            assert_eq!(got, Some(pack(&stats(n))));
        }
    }

    #[test]
    fn the_sequence_skips_the_unpublished_value_on_wrap_around() {
        let cell = StatsCell::new();
        cell.seq.store(u32::MAX - 1, SeqCst);
        for n in 5..9 {
            cell.publish(&stats(n));
            assert_eq!(cell.read().unwrap().wire_sent, n);
        }
        assert_eq!(cell.seq.load(SeqCst), 4);
    }
}
