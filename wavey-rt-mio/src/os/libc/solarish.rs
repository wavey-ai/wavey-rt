//! illumos and Solaris: the portable poller, and sockets made by `std`.

use super::*;

pub type nfds_t = c_ulong;
pub type time_t = c_long;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct timespec {
    pub tv_sec: time_t,
    pub tv_nsec: c_long,
}

extern "C" {
    /// `mask` is null: the thread's signal mask stays as it is. (From
    /// `<poll.h>` of illumos; the `libc` crate has none to compare it with.)
    pub fn ppoll(
        fds: *mut pollfd,
        count: nfds_t,
        timeout: *const timespec,
        mask: *const c_void,
    ) -> c_int;
}

pub const IPPROTO_IP: c_int = 0;
pub const IPPROTO_IPV6: c_int = 41;
pub const SOL_SOCKET: c_int = 0xffff;
pub const SO_SNDBUF: c_int = 0x1001;
pub const SO_RCVBUF: c_int = 0x1002;
pub const IP_TOS: c_int = 3;
pub const IPV6_TCLASS: c_int = 0x26;

pub const ENOBUFS: c_int = 132;
