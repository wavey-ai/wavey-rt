//! Watching a socket instead of receiving from it: a multishot poll that
//! ends the ring's wait when datagrams are there, for an owner that reads
//! them itself with `recvmmsg`, and so in the kernel's `UDP_GRO` trains. The
//! ring's ordinary receive has no room for trains. The one that has
//! ([`Ring::arm_recv_trains`]) costs the same as these reads, so the watch
//! stays.

use super::*;

impl Ring {
    /// Starts to watch the socket. From the next submit on,
    /// [`take_readable`](Self::take_readable) reports when datagrams have
    /// arrived; no [`Event::Recv`] comes for this socket. The poll is
    /// edge-triggered: read until the socket is empty, or come back without
    /// waiting. An error that ends it is an [`Event::RecvError`].
    pub(crate) fn watch(&mut self, sock: SockId) -> io::Result<()> {
        self.arm(sock, WANT_POLL)
    }

    /// Whether a watched socket became readable since the last call, as far
    /// as the completions taken so far tell. (One flag for the whole ring:
    /// its user has one socket.)
    #[inline]
    pub(crate) fn take_readable(&mut self) -> bool {
        std::mem::take(&mut self.rx.readable)
    }

    /// Queues the poll of socket `idx`; there is room in the queue.
    pub(super) fn push_watch(&mut self, idx: usize, gen: u32) {
        self.tx.push_sqe(Sqe {
            opcode: sys::OP_POLL_ADD,
            flags: self.tx.file_flag,
            ioprio: 0,
            fd: self.tx.socks[idx].fd,
            off: 0,
            addr: 0,
            len: sys::POLL_ADD_MULTI,
            op_flags: POLL_READABLE,
            user_data: ud(K_POLL, idx, gen, 0),
            buf_group: 0,
            personality: 0,
            addr_len: 0,
            addr3: 0,
            pad2: 0,
        });
    }
}

/// `POLLIN`.
const POLL_READABLE: u32 = 1;

impl RxState {
    /// A completion of a watch. Returns the error that ended it, and
    /// whether it is armed again all the same.
    pub(super) fn watch_fired(&mut self, idx: usize, gen: u8, res: i32, flags: u32) -> Option<(i32, bool)> {
        let s = self.socks.get(idx).copied()?;
        if s.gen as u8 != gen {
            return None;
        }
        // It can end without an error (no room for its completion): the one
        // that follows looks at the socket as it is armed.
        let rearmed = flags & sys::CQE_F_MORE == 0 && self.recv_ended(idx, if res < 0 { -res } else { 0 });
        if s.state != RX_ACTIVE {
            return None;
        }
        if res < 0 {
            return (-res != libc::ECANCELED).then_some((-res, rearmed));
        }
        self.readable = true;
        None
    }
}
