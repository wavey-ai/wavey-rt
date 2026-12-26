//! Many sends at once: one `sendmmsg` instead of a request each.
//!
//! A send that rides on the enter which waits anyway saves a system call,
//! and pays for it with a request: the kernel reads the queue entry, takes
//! the socket, sets the request up, copies the message header into it and
//! completes it. A `sendmmsg` has nothing of that to do for its second and
//! every further message. So a send that is alone goes through the ring, and
//! from [`FROM`] messages on they are handed over together before the enter.
//! (The commit that added this file has the measurements.)
//!
//! What the kernel does not take in that call stays queued and goes through
//! the ring like any other send. Every refusal is therefore reported, tagged
//! and, for a train, sent again as it always was: this file has no errors of
//! its own.

use std::mem;
use std::os::fd::RawFd;
use std::ptr;

use super::{sys, Ring, Sqe, TX_ERRS_LATE};
use crate::os::libc;

/// From so many messages on, before a wait.
const FROM: u32 = 2;
/// Messages a call.
const CALL: usize = 64;

pub(super) struct Many {
    /// See [`Ring::set_send_batches`].
    pub on: bool,
    calls: u64,
    hdrs: [libc::mmsghdr; CALL],
    iovs: [libc::iovec; CALL],
}

impl Many {
    pub fn new() -> Box<Self> {
        // SAFETY: all-zero headers and iovecs are valid values of these
        // plain structs, and so are `false` and 0.
        let mut many: Box<Self> = Box::new(unsafe { mem::zeroed() });
        many.on = true;
        many
    }
}

/// Whether the error that an earlier datagram met with can end a later send on
/// `fd`: it does on a connected socket, and on one that has asked for such
/// errors (`IP_RECVERR`). The ring reports it with the send it ended. A
/// `sendmmsg` that has sent something before says no word of it, and the error
/// is gone from the socket. So such a socket's sends are requests, always.
pub(super) fn errs_late(fd: RawFd) -> bool {
    let on = |level, name| {
        let mut value: libc::c_int = 0;
        let mut len = mem::size_of_val(&value) as libc::socklen_t;
        // SAFETY: `value` and `len` are live, and `len` is `value`'s size.
        let rc =
            unsafe { libc::getsockopt(fd, level, name, (&raw mut value).cast(), &raw mut len) };
        rc == 0 && value != 0
    };
    // SAFETY: all-zero is a valid value of this plain struct.
    let mut peer: libc::sockaddr_storage = unsafe { mem::zeroed() };
    let mut len = mem::size_of_val(&peer) as libc::socklen_t;
    // SAFETY: `peer` and `len` are live, and `len` is `peer`'s size.
    let connected = unsafe { libc::getpeername(fd, (&raw mut peer).cast(), &raw mut len) } == 0;
    let v4 = on(libc::IPPROTO_IP, libc::IP_RECVERR);
    let v6 = on(libc::IPPROTO_IPV6, libc::IPV6_RECVERR);
    connected | v4 | v6
}

/// System calls that [`errs_late`] takes.
pub(super) const ERRS_LATE_CALLS: u64 = 3;

/// Fills `h` for the send that `sqe` asks for, if it is one to a named
/// address.
///
/// # Safety
/// `sqe` was written by `TxState::queue_send` or `queue_gso`, or it is not a
/// send, and the arena and slots it names are still as they were then.
#[inline]
unsafe fn describe(sqe: &Sqe, h: &mut libc::msghdr, iov: &mut libc::iovec) -> bool {
    match sqe.opcode {
        sys::OP_SENDMSG => {
            // The slot's own header: it names an iovec and a control message
            // that live as long.
            *h = *(sqe.addr as *const libc::msghdr);
            !h.msg_name.is_null()
        }
        sys::OP_SEND if sqe.off != 0 => {
            *iov = libc::iovec {
                iov_base: sqe.addr as *mut _,
                iov_len: sqe.len as usize,
            };
            h.msg_name = sqe.off as *mut _;
            h.msg_namelen = sqe.addr_len as _;
            h.msg_iov = ptr::from_mut(iov);
            h.msg_iovlen = 1;
            h.msg_control = ptr::null_mut();
            h.msg_controllen = 0;
            true
        }
        _ => false,
    }
}

impl Ring {
    /// Whether sends that wait together go to the kernel in one `sendmmsg`
    /// (they do by default) rather than as a request each.
    ///
    /// It concerns sends to an address, on sockets held by descriptor
    /// ([`Config::fixed_files`](super::Config::fixed_files) off): two or more
    /// before a wait, and any number where nothing waits, which then takes no
    /// `io_uring_enter`. Nothing else can be told from it: they leave in
    /// the same order and before anything else that is queued, and one that
    /// fails is reported in the same [`Event`](super::Event). To switch it off
    /// is for measuring, and for a process that may not call `sendmmsg`.
    ///
    /// A socket that is connected or has `IP_RECVERR` (`IPV6_RECVERR`) set
    /// when it is registered never has batches: there the error that an
    /// earlier datagram met with ends a later send, and a batch would lose it.
    /// Connect the socket or set the option before
    /// [`Ring::register_socket`], or switch the batches off.
    pub fn set_send_batches(&mut self, on: bool) {
        self.many.on = on;
    }

    /// `sendmmsg` calls made for sends that waited together. (Not among
    /// [`Stats::enters`](super::Stats::enters).)
    pub fn send_batches(&self) -> u64 {
        self.many.calls
    }

    /// Hands the sends at the head of the queue over in as few calls as it
    /// takes, and leaves the rest of the queue to the enter that follows.
    #[inline]
    pub(super) fn send_many(&mut self, min: u32) {
        // (A batch the kernel has taken in part is being watched for refused
        // trains, and so is one that asks whether trains work again.)
        // (Without a wait there is no enter to ride on, and a single send is
        // cheaper as a call too.)
        let from = if min == 0 { 1 } else { FROM };
        if self.tx.sq_pending() >= from
            && self.many.on
            && self.tx.file_flag == 0
            && !self.scan_armed
            && self.tx.probing.is_empty()
        {
            self.send_many_now(from as usize);
        }
    }

    #[inline(never)]
    fn send_many_now(&mut self, from: usize) {
        let tx = &mut self.tx;
        let pending = tx.sq_pending();
        let (head, mask) = (tx.sq_head, tx.sq_mask);
        let sqes = tx.sqes;
        let entry = |k: u32| {
            // SAFETY: masked into the entry array, and `k < pending`: written
            // by `push_sqe` and not yet the kernel's.
            unsafe { &*sqes.add((head.wrapping_add(k) & mask) as usize) }
        };
        let fd = entry(0).fd;
        let sock = (entry(0).user_data >> 32) as usize & 0xffff;
        // (An entry of the ring's own names some slot or none, and is no send.)
        if (tx.socks.get(sock)).is_some_and(|s| s.flags & TX_ERRS_LATE != 0) {
            return;
        }
        let mut done = 0u32;
        while done < pending {
            let many = &mut *self.many;
            let mut n = 0usize;
            while n < CALL && done + (n as u32) < pending {
                let sqe = entry(done + n as u32);
                // SAFETY: entries come from `push_sqe`; the arena and slots
                // are not reset while one is queued (`sends_done`), and what
                // was lent (`push_in_place`) stays as it is for so long.
                if sqe.fd != fd
                    || !unsafe { describe(sqe, &mut many.hdrs[n].msg_hdr, &mut many.iovs[n]) }
                {
                    break;
                }
                n += 1;
            }
            // The last few are not worth a call of their own.
            if n < from {
                break;
            }
            self.many.calls += 1;
            // SAFETY: the first `n` headers name addresses, iovecs, control
            // messages and bytes in the arena, the slots, `many` and lent
            // memory, all alive and unchanged until the call returns. The
            // kernel only reads them.
            let rc = unsafe {
                libc::sendmmsg(
                    fd,
                    self.many.hdrs.as_mut_ptr(),
                    n as _,
                    (libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) as _,
                )
            };
            done += rc.max(0) as u32;
            if rc < n as i32 {
                // The ring says why.
                break;
            }
        }
        if done == 0 {
            return;
        }
        self.sqes_consumed += u64::from(done);
        // What is left moves up to where the kernel reads next.
        let left = pending - done;
        for k in 0..left {
            // SAFETY: both indices are masked into the entry array; the
            // kernel has not been told of either.
            unsafe {
                let entry = sqes.add((head.wrapping_add(done + k) & mask) as usize);
                sqes.add((head.wrapping_add(k) & mask) as usize)
                    .write(*entry);
            }
        }
        self.tx.sq_tail = head.wrapping_add(left);
        if left == 0 {
            self.tx.gso_queued = false;
            self.sends_done();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{probe, Config, Event, SockId, TX_GSO_OFF};
    use super::*;
    use std::net::{SocketAddr, UdpSocket};
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    fn udp() -> (UdpSocket, SocketAddr) {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let addr = s.local_addr().unwrap();
        (s, addr)
    }

    /// A ring, and a socket of it that refuses trains.
    fn without_trains() -> Option<(Ring, UdpSocket, SockId)> {
        if let Err(e) = probe() {
            eprintln!("SKIP: {e}");
            return None;
        }
        let (sock, _) = udp();
        let on: libc::c_int = 1;
        const SO_NO_CHECK: libc::c_int = 11;
        // SAFETY: plain setsockopt with a live int.
        let rc = unsafe {
            let value = (&raw const on).cast();
            libc::setsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, SO_NO_CHECK, value, 4)
        };
        assert_eq!(rc, 0);
        let mut ring = Ring::new(&Config::default()).unwrap();
        let id = ring.register_socket(&sock, 0).unwrap();
        ring.submit().unwrap();
        Some((ring, sock, id))
    }

    /// The kernel took the first part of a batch, a train that it refused, and
    /// left the rest (as it does when it is short of memory for requests). The
    /// rest must not leave as a batch and free the memory: the train is still
    /// to be sent again from it.
    #[test]
    fn no_batch_before_refused_trains_are_seen_to() {
        let Some((mut ring, _sock, id)) = without_trains() else {
            return;
        };
        let (peer, to) = udp();
        ring.push_send_gso(id, Some(to), &[[7; 50], [8; 50]].concat(), 50)
            .unwrap();
        for k in 0..3 {
            ring.push_send_to(id, to, &[k]).unwrap();
        }
        assert_eq!(ring.enter(1, 0, None), 1);
        assert_eq!((ring.scan_armed, ring.tx.sq_pending()), (true, 3));
        ring.submit().unwrap();
        assert_eq!(ring.send_batches(), 0);
        let mut got: Vec<Vec<u8>> = Vec::new();
        for _ in 0..5 {
            let mut buf = [0; 100];
            let n = peer.recv(&mut buf).expect("the train was not sent again");
            got.push(buf[..n].to_vec());
        }
        got.sort();
        assert_eq!(got, [vec![0], vec![1], vec![2], vec![7; 50], vec![8; 50]]);
        let mut cq = ring.completions();
        assert!(matches!(
            cq.next(),
            Some(Event::GsoRefused { resent: true, .. })
        ));
        assert!(cq.next().is_none());
    }

    /// Trains read where the caller has them leave as a batch too, and the
    /// ring lets go of that memory afterwards. One that the kernel refuses in
    /// the batch is sent again from there.
    #[test]
    fn lent_memory_is_held_until_all_of_a_batch_has_left() {
        let Some((mut ring, _sock, refusing)) = without_trains() else {
            return;
        };
        let ((sock, _), (peer, to)) = (udp(), udp());
        let plain = ring.register_socket(&sock, 0).unwrap();
        let mut block = [0u8; 600];
        // The last round has the ring cut the train itself.
        for (id, trains) in [(plain, true), (refusing, true), (refusing, false)] {
            ring.set_gso(id, trains).unwrap();
            let refused = id == refusing && trains;
            let before = ring.send_batches();
            block.fill(0xEE);
            for (k, bytes) in block.chunks(200).enumerate() {
                // Singles first, so that the batch is under way when the
                // kernel comes to the train.
                let segment = if k == 2 { 50 } else { usize::MAX };
                // SAFETY: `block` lives until the submit below has left
                // nothing pending, and is written to only before it.
                unsafe { ring.push_in_place(id, to, bytes, segment) }.unwrap();
            }
            assert_eq!(ring.tx.lent.len(), block.len());
            for (i, x) in block.iter_mut().enumerate() {
                *x = (i / 50) as u8;
            }
            ring.submit().unwrap();
            assert!(ring.send_batches() > before);
            assert_eq!((ring.pending_sqes(), ring.tx.lent.clone()), (0, 0..0));
            let mut got: Vec<Vec<u8>> = Vec::new();
            for _ in 0..6 {
                let mut buf = [0; 300];
                let n = peer.recv(&mut buf).expect("a datagram is missing");
                got.push(buf[..n].to_vec());
            }
            let mut want: Vec<Vec<u8>> = block.chunks(200).take(2).map(<[u8]>::to_vec).collect();
            want.extend(block[400..].chunks(50).map(<[u8]>::to_vec));
            assert_eq!(got, want);
            let mut cq = ring.completions();
            if refused {
                assert!(matches!(
                    cq.next(),
                    Some(Event::GsoRefused { resent: true, .. })
                ));
            }
            assert!(cq.next().is_none());
        }
    }

    /// Trains that left as a batch leave no search for refused ones behind,
    /// and what refuses them is found all the same.
    #[test]
    fn a_batch_of_trains_leaves_nothing_to_look_for() {
        let Some((mut ring, sock, _)) = without_trains() else {
            return;
        };
        drop(sock);
        let ((sock, _), (peer, to)) = (udp(), udp());
        let id = ring.register_socket(&sock, 0).unwrap();
        for _ in 0..3 {
            ring.push_send_gso(id, Some(to), &[1; 100], 50).unwrap();
        }
        assert!(ring.tx.gso_queued);
        ring.submit().unwrap();
        assert_eq!(ring.send_batches(), 1);
        assert!(!ring.tx.gso_queued && !ring.scan_armed);
        for _ in 0..6 {
            assert_eq!(peer.recv(&mut [0; 100]).unwrap(), 50);
        }
    }

    /// A socket whose trains the kernel refused tries one again after a while:
    /// that batch is the ring's, which is told what became of the train.
    #[test]
    fn a_train_that_asks_whether_trains_work_again_is_a_request() {
        for on in [false, true] {
            if let Err(e) = probe() {
                return eprintln!("SKIP: {e}");
            }
            let mut ring = Ring::new(&Config::default()).unwrap();
            ring.set_send_batches(on);
            let ((sock, _), (peer, to)) = (udp(), udp());
            let id = ring.register_socket(&sock, 0).unwrap();
            // As after `EOPNOTSUPP`, which no kernel here answers.
            let s = &mut ring.tx.socks[id.index()];
            s.flags |= TX_GSO_OFF;
            s.countdown = 5;
            let mut calls = Vec::new();
            for _ in 0..4 {
                let before = ring.send_batches();
                for _ in 0..2 {
                    ring.push_send_gso(id, Some(to), &[1; 100], 50).unwrap();
                }
                assert_eq!(ring.submit().unwrap(), 0);
                calls.push(ring.send_batches() - before);
                for _ in 0..4 {
                    assert_eq!(peer.recv(&mut [0; 100]).unwrap(), 50);
                }
            }
            // Five are split, the sixth asks, and from then on they are trains.
            assert_eq!(calls, if on { [1, 1, 0, 1] } else { [0; 4] });
            assert_eq!(ring.stats().gso_restored, 1);
            assert!(ring.gso_enabled(id));
            assert!(ring.tx.probing.is_empty());
        }
    }

    /// Which sockets are left to the ring, and that they stay so for what is
    /// still queued when they are given up.
    #[test]
    fn sockets_whose_errors_come_late_are_known() {
        let ((plain, _), (connected, _), (peer, to)) = (udp(), udp(), udp());
        assert!(!errs_late(plain.as_raw_fd()));
        connected.connect(to).unwrap();
        assert!(errs_late(connected.as_raw_fd()));
        let option = |s: &UdpSocket, level, name| {
            let on: libc::c_int = 1;
            // SAFETY: plain setsockopt with a live int.
            unsafe { libc::setsockopt(s.as_raw_fd(), level, name, (&raw const on).cast(), 4) }
        };
        assert_eq!(option(&plain, libc::IPPROTO_IP, libc::IP_RECVERR), 0);
        assert!(errs_late(plain.as_raw_fd()));
        if let Ok(six) = UdpSocket::bind("[::1]:0") {
            assert!(!errs_late(six.as_raw_fd()));
            assert_eq!(option(&six, libc::IPPROTO_IPV6, libc::IPV6_RECVERR), 0);
            assert!(errs_late(six.as_raw_fd()));
        }
        if let Err(e) = probe() {
            return eprintln!("SKIP: {e}");
        }
        let mut ring = Ring::new(&Config::default()).unwrap();
        let id = ring.register_socket(&plain, 0).unwrap();
        // (Without a receive to cancel the ring sends them before all else.)
        ring.arm_recv_from(id).unwrap();
        ring.submit().unwrap();
        for k in 0..3 {
            ring.push_send_to(id, to, &[k]).unwrap();
        }
        ring.deregister_socket(id).unwrap();
        ring.submit().unwrap();
        assert_eq!(ring.send_batches(), 0);
        for k in 0..3 {
            let mut buf = [0; 4];
            assert_eq!((peer.recv(&mut buf).unwrap(), buf[0]), (1, k));
        }
        // The slot's next socket has nothing of it.
        while !ring.closing.is_empty() {
            ring.submit_and_wait(1, Some(Duration::from_millis(1)))
                .unwrap();
            assert!(ring.completions().next().is_none());
        }
        let (other, _) = udp();
        let next = ring.register_socket(&other, 0).unwrap();
        assert_eq!(next.index(), id.index());
        for k in 0..3 {
            ring.push_send_to(next, to, &[k]).unwrap();
        }
        ring.submit().unwrap();
        assert_eq!(ring.send_batches(), 1);
    }
}
