//! The systems with `kqueue`: Apple's, FreeBSD, DragonFly, NetBSD, OpenBSD.

use super::*;

pub type nfds_t = c_uint;
pub type sa_family_t = u8;
#[cfg(target_vendor = "apple")]
pub type time_t = c_long;
#[cfg(all(target_os = "freebsd", target_arch = "x86"))]
pub type time_t = i32;
#[cfg(not(any(
    target_vendor = "apple",
    all(target_os = "freebsd", target_arch = "x86")
)))]
pub type time_t = i64;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct timespec {
    pub tv_sec: time_t,
    pub tv_nsec: c_long,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct in_addr {
    pub s_addr: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct sockaddr_in {
    pub sin_len: u8,
    pub sin_family: sa_family_t,
    pub sin_port: u16,
    pub sin_addr: in_addr,
    pub sin_zero: [u8; 8],
}

#[repr(C, align(4))]
#[derive(Clone, Copy, Debug)]
pub struct in6_addr {
    pub s6_addr: [u8; 16],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct sockaddr_in6 {
    pub sin6_len: u8,
    pub sin6_family: sa_family_t,
    pub sin6_port: u16,
    pub sin6_flowinfo: u32,
    pub sin6_addr: in6_addr,
    pub sin6_scope_id: u32,
}

pub const AF_INET: c_int = 2;
pub const SOCK_DGRAM: c_int = 2;
pub const IPPROTO_IP: c_int = 0;
pub const IPPROTO_UDP: c_int = 17;
pub const IPPROTO_IPV6: c_int = 41;
pub const SOL_SOCKET: c_int = 0xffff;
pub const SO_REUSEPORT: c_int = 0x200;
pub const SO_SNDBUF: c_int = 0x1001;
pub const SO_RCVBUF: c_int = 0x1002;
pub const IP_TOS: c_int = 3;

pub const EINTR: c_int = 4;
pub const EPIPE: c_int = 32;
pub const ENOENT: c_int = 2;
pub const ENOBUFS: c_int = 55;

// ---- kqueue: what all of them share --------------------------------------
pub const EV_ADD: ev_flags_t = 0x1;
pub const EV_DELETE: ev_flags_t = 0x2;
pub const EV_ONESHOT: ev_flags_t = 0x10;
pub const EV_CLEAR: ev_flags_t = 0x20;
pub const EV_RECEIPT: ev_flags_t = 0x40;
pub const EV_ERROR: ev_flags_t = 0x4000;
pub const EV_EOF: ev_flags_t = 0x8000;
pub const NOTE_TRIGGER: u32 = 0x0100_0000;

/// The type of `kevent`'s two counts.
#[cfg(not(target_os = "netbsd"))]
pub type kevent_count_t = c_int;
#[cfg(target_os = "netbsd")]
pub type kevent_count_t = usize;

extern "C" {
    #[cfg_attr(target_os = "netbsd", link_name = "__socket30")]
    pub fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
    /// `addr` leads to a `sockaddr_in` or `sockaddr_in6` of `len` bytes.
    pub fn bind(socket: c_int, addr: *const c_void, len: socklen_t) -> c_int;
    pub fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
    pub fn kqueue() -> c_int;
    #[cfg_attr(target_os = "netbsd", link_name = "__kevent50")]
    pub fn kevent(
        queue: c_int,
        changes: *const kevent,
        change_count: kevent_count_t,
        events: *mut kevent,
        room: kevent_count_t,
        timeout: *const timespec,
    ) -> c_int;
}
pub const F_SETFD: c_int = 2;
pub const FD_CLOEXEC: c_int = 1;

#[cfg(target_vendor = "apple")]
mod os {
    use super::*;

    pub const AF_INET6: c_int = 30;
    pub const IPV6_TCLASS: c_int = 36;
    pub const SO_NOSIGPIPE: c_int = 0x1022;

    pub type ev_filter_t = i16;
    pub type ev_flags_t = u16;
    pub const EVFILT_READ: ev_filter_t = -1;
    pub const EVFILT_WRITE: ev_filter_t = -2;
    pub const EVFILT_USER: ev_filter_t = -10;

    /// `udata` is a pointer in C.
    #[repr(C, packed(4))]
    #[derive(Clone, Copy)]
    pub struct kevent {
        pub ident: usize,
        pub filter: ev_filter_t,
        pub flags: ev_flags_t,
        pub fflags: u32,
        pub data: isize,
        pub udata: usize,
    }
}

#[cfg(target_os = "freebsd")]
mod os {
    use super::*;

    pub const AF_INET6: c_int = 28;
    pub const IPV6_TCLASS: c_int = 61;
    pub const SOCK_CLOEXEC: c_int = 0x1000_0000;

    pub type ev_filter_t = i16;
    pub type ev_flags_t = u16;
    pub const EVFILT_READ: ev_filter_t = -1;
    pub const EVFILT_WRITE: ev_filter_t = -2;
    pub const EVFILT_USER: ev_filter_t = -11;

    /// FreeBSD 12 and later. `udata` is a pointer in C.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct kevent {
        pub ident: usize,
        pub filter: ev_filter_t,
        pub flags: ev_flags_t,
        pub fflags: u32,
        pub data: i64,
        pub udata: usize,
        pub ext: [u64; 4],
    }
}

#[cfg(target_os = "dragonfly")]
mod os {
    use super::*;

    pub const AF_INET6: c_int = 28;
    pub const IPV6_TCLASS: c_int = 61;
    pub const SOCK_CLOEXEC: c_int = 0x1000_0000;

    pub type ev_filter_t = i16;
    pub type ev_flags_t = u16;
    pub const EVFILT_READ: ev_filter_t = -1;
    pub const EVFILT_WRITE: ev_filter_t = -2;
    pub const EVFILT_USER: ev_filter_t = -9;

    /// `udata` is a pointer in C.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct kevent {
        pub ident: usize,
        pub filter: ev_filter_t,
        pub flags: ev_flags_t,
        pub fflags: u32,
        pub data: isize,
        pub udata: usize,
    }
}

#[cfg(target_os = "netbsd")]
mod os {
    use super::*;

    pub const AF_INET6: c_int = 24;
    pub const IPV6_TCLASS: c_int = 61;
    pub const SOCK_CLOEXEC: c_int = 0x1000_0000;

    pub type ev_filter_t = u32;
    pub type ev_flags_t = u32;
    pub const EVFILT_READ: ev_filter_t = 0;
    pub const EVFILT_WRITE: ev_filter_t = 1;
    pub const EVFILT_USER: ev_filter_t = 8;

    /// `udata` is a pointer in C.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct kevent {
        pub ident: usize,
        pub filter: ev_filter_t,
        pub flags: ev_flags_t,
        pub fflags: u32,
        pub data: i64,
        pub udata: usize,
    }
}

#[cfg(target_os = "openbsd")]
mod os {
    use super::*;

    pub const AF_INET6: c_int = 24;
    pub const IPV6_TCLASS: c_int = 61;
    pub const SOCK_CLOEXEC: c_int = 0x8000;

    pub type ev_filter_t = i16;
    pub type ev_flags_t = u16;
    pub const EVFILT_READ: ev_filter_t = -1;
    pub const EVFILT_WRITE: ev_filter_t = -2;
    pub const EVFILT_USER: ev_filter_t = -10;

    /// `udata` is a pointer in C.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct kevent {
        pub ident: usize,
        pub filter: ev_filter_t,
        pub flags: ev_flags_t,
        pub fflags: u32,
        pub data: i64,
        pub udata: usize,
    }
}
pub use os::*;
