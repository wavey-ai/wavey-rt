//! Build, then send: the trains of a shard's turn are built one behind the
//! other in one buffer and handed to the kernel back to back, instead of
//! each as soon as it is built.
//!
//! What a send costs depends on when the one before it was. The host's side
//! of a virtual network card goes to sleep when it finds nothing more to do.
//! A send that finds it asleep has to wake it (a VM exit) and is answered
//! with an interrupt when it is done; one that comes while it still works on
//! the last needs neither. Between two viewers lies the encryption of a
//! train (3 to 10 microseconds), which is long enough for the host to fall
//! asleep: sent one by one, most trains pay for both. How many trains one
//! system call carries does not matter (measured), so this makes one
//! ordinary `sendmsg` per train.
//!
//! The price is that the first viewer waits while the trains of the others
//! are built, so there is a limit to what is held ([`Hold`];
//! `DEFAULT_HOLD` says what was measured). A session takes the moment its
//! train was built for the moment it was sent, so round-trip samples include
//! that wait: by estimate up to 0.1 ms with the default limits.
//!
//! The other price is that the kernel's answer comes late. A flush that is
//! refused a send must end there, or it takes a whole frame out of the
//! session for a socket that is full. So a train that is sent at once
//! reports its own refusal ([`HeldTrains::push`]), and a socket that refused
//! a held datagram is remembered ([`HeldTrains::has_refused`]).
//!
//! No kernel feature is involved, and no system call can block here
//! (`MSG_DONTWAIT`).

use super::{send_fd_gso, MAX_DATAGRAM_LEN, MAX_GSO_BYTES};
use std::io;
use std::os::fd::RawFd;

/// What a shard may build before it sends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Hold {
    /// 1: every train leaves as soon as it is built.
    pub(crate) trains: usize,
    pub(crate) bytes: usize,
    /// A train of more datagrams than this does not wait, and takes along
    /// what does. Without GSO every datagram is a train.
    pub(crate) pkts: usize,
}

impl Hold {
    pub(crate) const NONE: Hold = Hold { trains: 1, bytes: 0, pkts: 0 };
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) const EMPTY: Hold = Hold { trains: 0, bytes: 0, pkts: 0 };

    /// Whether `trains` with `bytes` in all, the last of them of `n_pkts`
    /// datagrams, are to be sent now.
    #[inline]
    pub(crate) fn is_reached(&self, trains: usize, bytes: usize, n_pkts: usize) -> bool {
        trains >= self.trains || bytes >= self.bytes || n_pkts > self.pkts
    }
}

#[derive(Clone, Copy)]
struct Train {
    /// A socket of the shard. It outlives the train: nothing is held from one
    /// turn to the next, and a shard closes its sockets when it ends.
    fd: RawFd,
    off: usize,
    len: usize,
    seg_len: usize,
    n_pkts: usize,
}

/// The trains of one sending thread: the one being built and those held.
pub(crate) struct HeldTrains {
    /// The held trains, then the one being built.
    buf: Vec<u8>,
    /// Where the train being built starts.
    base: usize,
    held: Vec<Train>,
    hold: Hold,
    /// Send system calls made.
    pub(crate) sends: u64,
    /// Sends the kernel refused. Their datagrams are lost; ARQ recovers them.
    pub(crate) send_errors: u64,
    /// Datagrams and bytes in held trains the kernel refused. Whoever pushed
    /// them had been told that they were on their way.
    pub(crate) refused: (u64, u64),
    /// Sockets that refused a datagram sent without GSO, see
    /// [`HeldTrains::has_refused`]. Almost always none.
    full: Vec<RawFd>,
}

impl HeldTrains {
    pub(crate) fn new(hold: Hold) -> Self {
        let held_bytes = if hold.trains > 1 { hold.bytes } else { 0 };
        Self {
            // A train is held only while less than `hold.bytes` are, so the
            // next one always has room for `MAX_GSO_BYTES` and the datagram
            // that finds it full.
            buf: vec![0u8; held_bytes + MAX_GSO_BYTES + 2 * MAX_DATAGRAM_LEN],
            base: 0,
            held: Vec::with_capacity(if hold.trains > 1 { hold.trains.min(4096) } else { 0 }),
            hold,
            sends: 0,
            send_errors: 0,
            refused: (0, 0),
            full: Vec::new(),
        }
    }

    /// Room for a datagram, `pos` bytes into the train being built.
    #[inline]
    pub(crate) fn slot(&mut self, pos: usize) -> &mut [u8] {
        let at = self.base + pos;
        &mut self.buf[at..at + MAX_DATAGRAM_LEN]
    }

    /// The first `len` bytes of the train being built are done: `n_pkts`
    /// datagrams of `seg_len` bytes (the last may be shorter) for `fd`. It is
    /// held, or sent now behind those that are. An error is that of this
    /// train: it is lost, and the socket takes no more for now, so the caller
    /// leaves the rest in the session. The next train begins with the `next`
    /// bytes behind this one (a datagram that did not fit in).
    #[inline]
    pub(crate) fn push(&mut self, fd: RawFd, len: usize, seg_len: usize, n_pkts: usize, next: usize) -> io::Result<()> {
        self.hold_or_send(Train { fd, off: self.base, len, seg_len, n_pkts }, true, next)
    }

    /// As [`HeldTrains::push`] without GSO: one datagram of `len` bytes.
    /// `may_wait` false: it is sent now, whatever the limits.
    #[inline]
    pub(crate) fn push_datagram(&mut self, fd: RawFd, len: usize, may_wait: bool) -> io::Result<()> {
        self.hold_or_send(Train { fd, off: self.base, len, seg_len: 0, n_pkts: 1 }, may_wait, 0)
    }

    /// Whether `fd` refused a datagram sent without GSO since
    /// [`HeldTrains::forgive`]. A flush may have many of those for one
    /// viewer, all of them lost if they are held for a socket that is full.
    /// So a flush ends when this turns true, and the next ones for that
    /// socket hold nothing, as each send says whether there is room for
    /// another, until one of them has gone through whole.
    #[inline]
    pub(crate) fn has_refused(&self, fd: RawFd) -> bool {
        self.full.contains(&fd)
    }

    pub(crate) fn forgive(&mut self, fd: RawFd) {
        self.full.retain(|&f| f != fd);
    }

    #[inline]
    fn hold_or_send(&mut self, train: Train, may_wait: bool, next: usize) -> io::Result<()> {
        let end = train.off + train.len;
        if may_wait && !self.hold.is_reached(self.held.len() + 1, end, train.n_pkts) {
            self.held.push(train);
            self.base = end;
            return Ok(());
        }
        self.release();
        let sent = self.send(&train);
        if next > 0 {
            self.buf.copy_within(end..end + next, 0);
        }
        sent
    }

    #[inline]
    fn send(&mut self, t: &Train) -> io::Result<()> {
        self.sends += 1;
        let r = send_fd_gso(t.fd, &self.buf[t.off..t.off + t.len], t.seg_len, t.n_pkts);
        if r.is_err() {
            self.send_errors += 1;
            if t.seg_len == 0 && !self.has_refused(t.fd) {
                self.full.push(t.fd);
            }
        }
        r.map(drop)
    }

    /// Sends the trains that are held, in the order in which they were built.
    /// The kernel has copied them when this returns.
    #[inline]
    pub(crate) fn release(&mut self) {
        for i in 0..self.held.len() {
            let t = self.held[i];
            if self.send(&t).is_err() {
                self.refused.0 += t.n_pkts as u64;
                self.refused.1 += t.len as u64;
            }
        }
        self.held.clear();
        self.base = 0;
    }

    /// One datagram that belongs to no train, sent now.
    pub(crate) fn send_datagram(&mut self, fd: RawFd, bytes: &[u8]) -> io::Result<()> {
        self.sends += 1;
        let r = send_fd_gso(fd, bytes, 0, 1);
        if r.is_err() {
            self.send_errors += 1;
        }
        r.map(drop)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.held.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;

    fn pair() -> (UdpSocket, UdpSocket) {
        let (tx, rx) = (UdpSocket::bind("127.0.0.1:0").unwrap(), UdpSocket::bind("127.0.0.1:0").unwrap());
        tx.connect(rx.local_addr().unwrap()).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (tx, rx)
    }

    /// The next `n` datagrams, and that no other is there.
    fn take(rx: &UdpSocket, n: usize) -> Vec<Vec<u8>> {
        let mut buf = [0u8; 2048];
        let got = (0..n).map(|_| rx.recv(&mut buf).map(|len| buf[..len].to_vec()).unwrap()).collect();
        assert_none(rx);
        got
    }

    fn assert_none(rx: &UdpSocket) {
        rx.set_nonblocking(true).unwrap();
        assert!(rx.recv(&mut [0u8; 2048]).is_err(), "a datagram too many");
        rx.set_nonblocking(false).unwrap();
    }

    /// Units of sizes that make trains end early, grow and carry over.
    fn session(viewer: usize) -> Session {
        let mut s = make_session(77 + viewer as u32, 2, 80, 1024, 0, DeliveryMode::Immediate, FecMode::Off, None, true, false);
        for (i, &len) in [1100usize, 1100, 300, 1100, 40, 900, 1100, 1100, 7, 1100].iter().cycle().take(40).enumerate() {
            s.try_send_unit(1_000, i as u32, 0, 1, Priority::Ref, &vec![(i + viewer) as u8; len]).unwrap();
        }
        s
    }

    /// Whatever the limits, every viewer gets the datagrams, in the order,
    /// that it gets from trains sent as they are built. A train that waits
    /// is not overwritten by the next, and all have left after `release`.
    #[test]
    fn held_trains_are_those_sent_one_by_one() {
        const VIEWERS: usize = 5;
        for use_gso in [true, false] {
            let mut want: Vec<Vec<Vec<u8>>> = Vec::new();
            let mut sends = 0;
            for hold in [
                Hold::NONE,
                Hold { trains: 2, bytes: 1 << 20, pkts: usize::MAX },
                Hold { trains: 7, bytes: 1 << 20, pkts: usize::MAX },
                Hold { trains: 4096, bytes: 1 << 20, pkts: usize::MAX },
                Hold { trains: 4096, bytes: 1, pkts: usize::MAX },
                Hold { trains: 4096, bytes: 9_000, pkts: usize::MAX },
            ] {
                let mut f = GsoFlusher::holding(hold);
                let ends: Vec<_> = (0..VIEWERS).map(|_| pair()).collect();
                let mut sent = Vec::new();
                for (v, (tx, _)) in ends.iter().enumerate() {
                    sent.push(f.flush_fd(&mut session(v), 1_000, tx.as_raw_fd(), use_gso, 64));
                    assert!(f.out.is_empty() || (f.out.held.len() < hold.trains && f.out.base < hold.bytes), "{hold:?}");
                }
                if hold == (Hold { trains: 4096, bytes: 1 << 20, pkts: usize::MAX }) {
                    ends.iter().for_each(|(_, rx)| assert_none(rx));
                    assert_eq!(f.out.sends, 0, "all wait");
                }
                f.out.release();
                assert!(f.out.is_empty());
                assert_eq!((f.out.send_errors, f.out.refused), (0, (0, 0)));
                let got: Vec<_> = ends.iter().zip(&sent).map(|((_, rx), s)| take(rx, s.0 as usize)).collect();
                for (g, s) in got.iter().zip(&sent) {
                    assert_eq!(g.len(), 40);
                    assert_eq!(g.iter().map(Vec::len).sum::<usize>() as u64, s.1);
                }
                if hold == Hold::NONE {
                    (want, sends) = (got, f.out.sends);
                } else {
                    assert!(got == want, "gso {use_gso} {hold:?}");
                    assert_eq!(f.out.sends, sends, "the same trains, gso {use_gso} {hold:?}");
                }
            }
        }
    }

    /// A train the kernel refuses costs its own datagrams, which are counted,
    /// and holds up nobody else's.
    #[test]
    fn a_refused_train_does_not_stop_the_others() {
        let mut f = GsoFlusher::holding(Hold { trains: 4096, bytes: 1 << 20, pkts: usize::MAX });
        let nowhere = UdpSocket::bind("127.0.0.1:0").unwrap();
        let ends = [pair(), pair()];
        let (n0, _) = f.flush_fd(&mut session(0), 1_000, ends[0].0.as_raw_fd(), true, 64);
        let lost = f.flush_fd(&mut session(1), 1_000, nowhere.as_raw_fd(), true, 64);
        let (n1, _) = f.flush_fd(&mut session(2), 1_000, ends[1].0.as_raw_fd(), true, 64);
        assert_eq!(lost.0, 40, "told that they are on their way");
        assert_eq!(f.out.refused, (0, 0));
        f.out.release();
        assert_eq!(f.out.refused, lost);
        assert!(f.out.send_errors > 0);
        take(&ends[0].1, n0 as usize);
        take(&ends[1].1, n1 as usize);
    }

    /// A session with one unit for each of `lens`.
    fn units(lens: &[usize]) -> Session {
        let mut s = make_session(77, 2, 80, 1024, 0, DeliveryMode::Immediate, FecMode::Off, None, true, false);
        for (i, &len) in lens.iter().enumerate() {
            s.try_send_unit(1_000, i as u32, 0, 1, Priority::Ref, &vec![i as u8; len]).unwrap();
        }
        s
    }

    /// Viewers with one datagram wait, for each other or for one with a train
    /// of several, which leaves at once and behind them. Without GSO (which
    /// only Linux has) every datagram is a train of one.
    #[test]
    fn a_train_of_several_datagrams_does_not_wait() {
        for use_gso in [true, false] {
            let trains = use_gso && cfg!(target_os = "linux");
            let mut f = GsoFlusher::holding(Hold { trains: 32, bytes: 1 << 20, pkts: 1 });
            let ends = [pair(), pair(), pair(), pair()];
            let flush = |f: &mut GsoFlusher, v: usize, lens: &[usize]| {
                let (pkts, _) = f.flush_fd(&mut units(lens), 1_000, ends[v].0.as_raw_fd(), use_gso, 64);
                assert_eq!(pkts, lens.len() as u64);
            };
            flush(&mut f, 0, &[100]);
            flush(&mut f, 1, &[100]);
            ends.iter().for_each(|(_, rx)| assert_none(rx));
            flush(&mut f, 2, &[500; 5]);
            assert_eq!(f.out.is_empty(), trains, "gso {use_gso}");
            f.out.release();
            assert_eq!(f.out.sends, if trains { 3 } else { 7 });
            for (v, n) in [(0, 1), (1, 1), (2, 5)] {
                take(&ends[v].1, n);
            }
            flush(&mut f, 3, &[100]);
            assert_none(&ends[3].1);
            f.out.release();
            take(&ends[3].1, 1);
        }
    }

    /// A session with a frame of 150 datagrams.
    fn large_frame() -> Session {
        let mut s = make_session(77, 2, 80, 1024, 0, DeliveryMode::Immediate, FecMode::Off, None, true, false);
        assert_eq!(s.send_frame(1_000, 0, Priority::Idr, &vec![0x5a; 150 * MTU]), Some(150));
        s
    }

    /// A socket that takes no more ends the flush, trains held or not: what
    /// has not been built stays in the session, for a flush that may have
    /// more luck. The trains of others are not in it.
    #[test]
    fn a_refused_train_ends_its_flush() {
        for use_gso in [true, false] {
            let trains = use_gso && cfg!(target_os = "linux");
            // Datagrams taken from the session by a flush, and by the next.
            let cost = |hold: Hold| {
                let mut s = large_frame();
                let nowhere = UdpSocket::bind("127.0.0.1:0").unwrap();
                let (tx, rx) = pair();
                let mut f = GsoFlusher::holding(hold);
                f.flush_fd(&mut units(&[100]), 1_000, tx.as_raw_fd(), use_gso, FLUSH_CAP);
                let mut told = 0;
                let taken = [1_000, 2_000].map(|now| {
                    let before = s.stats().pkts_sent;
                    told += f.flush_fd(&mut s, now, nowhere.as_raw_fd(), use_gso, FLUSH_CAP).0;
                    assert!(!f.capped, "it did not end at its cap");
                    assert!(f.out.is_empty(), "nothing waits behind a refusal");
                    s.stats().pkts_sent - before
                });
                assert_eq!(told, f.out.refused.0, "gso {use_gso}: a refused datagram that was counted is counted out again");
                take(&rx, 1);
                taken
            };
            let at_once = cost(Hold::NONE);
            assert!(at_once.iter().all(|&n| if trains { n > 1 } else { n == 1 }), "a train, or one datagram: {at_once:?}");
            let held = cost(DEFAULT_HOLD);
            if trains || DEFAULT_HOLD == Hold::NONE {
                assert_eq!(held, at_once, "gso {use_gso}");
            } else {
                // As many as were held when the answer came, but only once.
                assert!(held[0] <= 1 + (DEFAULT_HOLD.bytes / MTU) as u64, "{held:?}");
                assert_eq!(held[1], 1);
            }
            assert_eq!(cost(Hold { trains: 5, bytes: 1 << 20, pkts: 1 }), if trains { at_once } else { [4, 1] });
        }
    }

    /// A flush also ends when a datagram that had waited is refused and the
    /// one it left with is not. Here nobody listens, so every other send is
    /// told of the one before it (ECONNREFUSED).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_datagram_that_had_waited_ends_the_flush() {
        let (tx, rx) = pair();
        drop(rx);
        // More than one try: the kernel limits how often it says so.
        let ended = (0..20).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            let _ = tx.send(b"first");
            let mut f = GsoFlusher::holding(Hold { trains: 4, bytes: 1 << 20, pkts: 1 });
            let (told, _) = f.flush_fd(&mut large_frame(), 1_000, tx.as_raw_fd(), false, FLUSH_CAP);
            (told, f.out.sends, f.out.refused.0, f.capped) == (4, 4, 2, false)
        });
        assert!(ended);
    }

    /// Without GSO a socket that refused gets every datagram by itself until
    /// a flush has gone through whole; then its datagrams wait again.
    #[test]
    fn a_socket_that_refused_is_asked_before_more_is_held_for_it() {
        let mut f = GsoFlusher::holding(Hold { trains: 32, bytes: 1 << 20, pkts: 1 });
        // It has no peer yet, so it refuses.
        let (tx, rx) = (UdpSocket::bind("127.0.0.1:0").unwrap(), UdpSocket::bind("127.0.0.1:0").unwrap());
        rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let flush = |s: &mut Session, f: &mut GsoFlusher| f.flush_fd(s, 1_000, tx.as_raw_fd(), false, 64);
        flush(&mut units(&[100]), &mut f);
        f.out.release();
        assert_eq!(f.out.refused.0, 1);
        assert_eq!(flush(&mut units(&[100; 3]), &mut f), (0, 0));
        assert_eq!((f.out.sends, f.out.send_errors), (2, 2), "one more, which got its answer");
        tx.connect(rx.local_addr().unwrap()).unwrap();
        assert_eq!(flush(&mut units(&[]), &mut f), (0, 0));
        assert!(f.out.has_refused(tx.as_raw_fd()), "nothing was sent, so nothing is known");
        assert_eq!(flush(&mut units(&[100; 3]), &mut f).0, 3);
        assert!(f.out.is_empty(), "sent at once");
        take(&rx, 3);
        assert_eq!(flush(&mut units(&[100; 3]), &mut f).0, 3);
        assert_none(&rx);
        f.out.release();
        take(&rx, 3);
        assert_eq!((f.out.send_errors, f.out.refused.0), (2, 1));
    }

    #[test]
    fn the_options_name_the_limits() {
        let hold = |s: &str| parse_hold(&s.split_whitespace().map(str::to_string).collect::<Vec<_>>());
        assert_eq!(hold(""), DEFAULT_HOLD);
        assert_eq!(hold("--hold-trains 1").trains, 1);
        assert_eq!(hold("--hold-trains 0").trains, 1);
        assert_eq!(hold("--hold-trains 8 --hold-kb 64"), Hold { trains: 8, bytes: 64 << 10, ..DEFAULT_HOLD });
        assert_eq!(hold("--hold-pkts 64"), Hold { pkts: 64, ..DEFAULT_HOLD });
        assert_eq!(hold("--uring-batch-kb 0"), Hold::NONE);
        assert_eq!(hold("--uring-batch-kb 256"), Hold { trains: usize::MAX, bytes: 256 << 10, pkts: usize::MAX });
    }
}
