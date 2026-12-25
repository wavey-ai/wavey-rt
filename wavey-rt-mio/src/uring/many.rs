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
use std::ptr;

use super::{sys, Ring, Sqe};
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

/// Fills `h` for the send that `sqe` asks for, if it is one to a named
/// address. (On a connected socket the report of an earlier datagram's fate
/// ends the call, and would be lost where the ring gives it to the next send.)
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
        let mut done = 0u32;
        while done < pending {
            let many = &mut *self.many;
            let mut n = 0usize;
            while n < CALL && done + (n as u32) < pending {
                let sqe = entry(done + n as u32);
                // SAFETY: entries come from `push_sqe`; the arena and slots
                // are not reset while one is queued (`sends_done`).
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
            // messages and bytes in the arena, the slots and `many`, all alive
            // and unchanged until the call returns. The kernel only reads them.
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
