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
//! that wait: some tens of microseconds with the default limits.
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
    /// what does.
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
    /// sent now or held; an error is that of a train sent now. The next
    /// train begins with the `next` bytes behind this one (a datagram that
    /// did not fit in).
    #[inline]
    pub(crate) fn push(&mut self, fd: RawFd, len: usize, seg_len: usize, n_pkts: usize, next: usize) -> io::Result<()> {
        let end = self.base + len;
        let mut sent = Ok(());
        if self.hold.trains > 1 {
            self.held.push(Train { fd, off: self.base, len, seg_len, n_pkts });
            self.base = end;
            if self.hold.is_reached(self.held.len(), self.base, n_pkts) {
                self.release();
            }
        } else {
            sent = self.send(fd, 0, len, seg_len, n_pkts);
        }
        if next > 0 && self.base != end {
            self.buf.copy_within(end..end + next, self.base);
        }
        sent
    }

    #[inline]
    fn send(&mut self, fd: RawFd, off: usize, len: usize, seg_len: usize, n_pkts: usize) -> io::Result<()> {
        self.sends += 1;
        let r = send_fd_gso(fd, &self.buf[off..off + len], seg_len, n_pkts);
        if r.is_err() {
            self.send_errors += 1;
        }
        r.map(drop)
    }

    /// Sends the trains that are held, in the order in which they were built.
    /// The kernel has copied them when this returns.
    #[inline]
    pub(crate) fn release(&mut self) {
        for i in 0..self.held.len() {
            let Train { fd, off, len, seg_len, n_pkts } = self.held[i];
            if self.send(fd, off, len, seg_len, n_pkts).is_err() {
                self.refused.0 += n_pkts as u64;
                self.refused.1 += len as u64;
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

    /// Trains of one datagram wait, for each other or for one of several
    /// datagrams, which leaves at once and behind them.
    #[test]
    fn a_train_of_several_datagrams_does_not_wait() {
        let mut f = GsoFlusher::holding(Hold { trains: 32, bytes: 1 << 20, pkts: 1 });
        let (tx, rx) = pair();
        let push = |f: &mut GsoFlusher, byte: u8, n: usize| {
            for i in 0..n {
                f.out.slot(i * 100)[..100].fill(byte);
            }
            f.out.push(tx.as_raw_fd(), n * 100, 100, n, 0).unwrap();
        };
        push(&mut f, 1, 1);
        push(&mut f, 2, 1);
        assert_none(&rx);
        push(&mut f, 3, 2);
        assert!(f.out.is_empty());
        assert_eq!(take(&rx, 4).iter().map(|d| d[0]).collect::<Vec<_>>(), [1, 2, 3, 3]);
        push(&mut f, 4, 1);
        assert_none(&rx);
        f.out.release();
        assert_eq!(take(&rx, 1), [vec![4u8; 100]]);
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
