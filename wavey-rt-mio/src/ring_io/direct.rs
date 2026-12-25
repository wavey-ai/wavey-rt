//! Many messages at once: one `sendmmsg` instead of a request each.
//!
//! The ring's advantage is that a send costs no system call of its own: it
//! rides on the enter that waits anyway. For the few messages of an ordinary
//! turn that is worth having. A pass that serves hundreds of sessions stages
//! dozens of messages, each for another peer (a receiver's feedback), and
//! then the call is not what counts: the kernel sets up, looks up and
//! completes a request for every message, after the ring has copied it into
//! its arena. Handing them over in one `sendmmsg` took 17% (12 to 21) off the
//! CPU time of a receiver of 512 sessions between two machines (25 pairs of
//! runs), and 13% (11 to 14) over loopback. Between machines, at 20 frames a
//! second, that was all the CPU time such an engine saved against the ring's
//! own receive: with these calls switched off it took as much (+0.3%, -4 to
//! +5).
//!
//! It also keeps their order when the socket fills: `sendmmsg` stops at the
//! first message that finds no room.

use super::*;
use std::mem;
use std::os::fd::RawFd;

/// So many messages must be waiting. Every one saves its request, against
/// one system call for up to [`CALL`] of them. (1 and 2 were tried with 512
/// sessions and did no better. From 8 on, the call is a small part of it.)
pub(super) const FROM: usize = 8;
/// Messages a call.
const CALL: usize = batch::BATCH;

/// `UDP_SEGMENT` control message, padded to `CMSG_SPACE(2)`.
#[repr(C)]
#[derive(Clone, Copy)]
struct SegCmsg {
    hdr: libc::cmsghdr,
    seg: u16,
}

/// Scratch for the calls, and what they did.
pub(super) struct Direct {
    addrs: [libc::sockaddr_storage; CALL],
    iovs: [libc::iovec; CALL],
    hdrs: [libc::mmsghdr; CALL],
    cmsgs: [SegCmsg; CALL],
    pub calls: u64,
    /// Messages the kernel took.
    #[cfg(test)]
    pub sent: u64,
}

// SAFETY: the raw pointers in `iovs` and `hdrs` are scratch: `send` rewrites
// every one it hands to the kernel before the synchronous call, and none is
// read afterwards.
unsafe impl Send for Direct {}
// SAFETY: a shared `&Direct` reaches the plain counters only.
unsafe impl Sync for Direct {}

/// Writes `addr` to the head of `to` and nothing behind it, and returns its
/// length: the kernel reads no further, so the rest need not be cleared for
/// every message.
#[inline]
fn write_addr(to: &mut libc::sockaddr_storage, addr: SocketAddr) -> libc::socklen_t {
    let at = ptr::from_mut(to);
    // SAFETY: the storage is larger than either address and as aligned.
    // Neither has padding, so all of the storage stays initialized.
    let len = unsafe {
        match addr {
            SocketAddr::V4(v4) => {
                at.cast::<libc::sockaddr_in>().write(v4.into());
                mem::size_of::<libc::sockaddr_in>()
            }
            SocketAddr::V6(v6) => {
                at.cast::<libc::sockaddr_in6>().write(v6.into());
                mem::size_of::<libc::sockaddr_in6>()
            }
        }
    };
    len as libc::socklen_t
}

impl Direct {
    pub fn new() -> Box<Self> {
        // SAFETY: zeroed addresses, iovecs, headers and counters are valid
        // values of these plain structs.
        Box::new(unsafe { mem::zeroed() })
    }

    /// Sends the messages `recs`, whose bytes are in `buf`, in order and
    /// without blocking. Returns how many the kernel took, and the error of
    /// the one behind them if it refused that.
    pub fn send(&mut self, fd: RawFd, buf: &[u8], recs: &[TxRec]) -> (usize, Option<i32>) {
        let mut done = 0;
        while done < recs.len() {
            let some = &recs[done..recs.len().min(done + CALL)];
            for (i, r) in some.iter().enumerate() {
                let bytes = &buf[r.off as usize..(r.off + r.len) as usize];
                self.iovs[i] = libc::iovec {
                    iov_base: bytes.as_ptr().cast_mut().cast(),
                    iov_len: bytes.len(),
                };
                let h = &mut self.hdrs[i].msg_hdr;
                h.msg_namelen = write_addr(&mut self.addrs[i], r.dst);
                h.msg_name = ptr::from_mut(&mut self.addrs[i]).cast();
                h.msg_iov = &mut self.iovs[i];
                h.msg_iovlen = 1;
                h.msg_control = ptr::null_mut();
                h.msg_controllen = 0;
                if r.count > 1 {
                    let c = &mut self.cmsgs[i];
                    c.hdr.cmsg_len = (mem::size_of::<libc::cmsghdr>() + 2) as _;
                    c.hdr.cmsg_level = libc::SOL_UDP;
                    c.hdr.cmsg_type = libc::UDP_SEGMENT;
                    c.seg = r.seg;
                    h.msg_control = ptr::from_mut(c).cast();
                    h.msg_controllen = mem::size_of::<SegCmsg>() as _;
                }
            }
            self.calls += 1;
            // SAFETY: the first `some.len()` headers point at addresses,
            // iovecs and control data in `self` and at bytes of `buf`, all
            // alive and not otherwise used until the call returns. The
            // kernel only reads the bytes.
            let n = unsafe {
                libc::sendmmsg(
                    fd,
                    self.hdrs.as_mut_ptr(),
                    some.len() as _,
                    libc::MSG_DONTWAIT as _,
                )
            };
            if n < 0 {
                return (done, io::Error::last_os_error().raw_os_error());
            }
            // Fewer than offered: the next call says why.
            done += n as usize;
            #[cfg(test)]
            {
                self.sent += n as u64;
            }
        }
        (done, None)
    }
}
