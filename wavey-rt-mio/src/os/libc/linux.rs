//! Linux and Android.
//!
//! The message structs (`msghdr`, `cmsghdr`) are laid out as the kernel reads
//! them. glibc and bionic declare them the same way; musl declares the
//! lengths in them shorter, with padding, and copies each message to clear
//! it. [`sendmsg`], [`sendmmsg`] and [`recvmmsg`] therefore go straight to the
//! kernel on musl, where the C library would send a batch message by message.
//!
//! 32-bit systems: with pointers and lengths of 32 bits all of them agree on
//! the message structs. `time_t` is a `long` here, also with a musl from 1.2
//! on, whose own is 64 bits wide: its functions of that kind have other names
//! (`__ppoll_time64`), and those declared here are the ones that kept the
//! `long`. Nothing here is a date, so 2038 is of no matter: timeouts, and
//! clocks that count from the start of the machine or the process.
//! The one system call that has a `timespec` of its own, `epoll_pwait2`, takes
//! a [`KernelTimespec`] everywhere.

use super::*;

// ---- types ---------------------------------------------------------------
#[cfg(not(target_os = "android"))]
pub type nfds_t = c_ulong;
#[cfg(target_os = "android")]
pub type nfds_t = c_uint;
pub type sa_family_t = u16;
/// `__kernel_long_t`: a `long`, but 64 bits on x32 (x86-64 with pointers of 32
/// bits), which has the kernel's 64-bit system calls.
#[cfg(not(all(target_arch = "x86_64", target_pointer_width = "32")))]
pub type kernel_long_t = c_long;
#[cfg(all(target_arch = "x86_64", target_pointer_width = "32"))]
pub type kernel_long_t = i64;
pub type time_t = kernel_long_t;
/// (musl has no other than this, glibc and bionic have a second set of
/// functions for it on 32-bit systems.)
#[cfg(any(target_pointer_width = "64", target_env = "musl", target_env = "ohos"))]
pub type off_t = i64;
#[cfg(not(any(target_pointer_width = "64", target_env = "musl", target_env = "ohos")))]
pub type off_t = kernel_long_t;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct timespec {
    pub tv_sec: time_t,
    pub tv_nsec: kernel_long_t,
}

/// `struct __kernel_timespec`: the same on every architecture, and the same as
/// a [`timespec`] on the 64-bit ones.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KernelTimespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct iovec {
    pub iov_base: *mut c_void,
    pub iov_len: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct msghdr {
    pub msg_name: *mut c_void,
    pub msg_namelen: socklen_t,
    pub msg_iov: *mut iovec,
    pub msg_iovlen: usize,
    pub msg_control: *mut c_void,
    pub msg_controllen: usize,
    pub msg_flags: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct mmsghdr {
    pub msg_hdr: msghdr,
    pub msg_len: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct cmsghdr {
    pub cmsg_len: usize,
    pub cmsg_level: c_int,
    pub cmsg_type: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct in_addr {
    pub s_addr: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct sockaddr_in {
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
    pub sin6_family: sa_family_t,
    pub sin6_port: u16,
    pub sin6_flowinfo: u32,
    pub sin6_addr: in6_addr,
    pub sin6_scope_id: u32,
}

/// Room for any address (only its size and alignment matter).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct sockaddr_storage {
    pub ss_family: sa_family_t,
    pad: [u8; 126 - size_of::<usize>()],
    align: usize,
}

/// `EPOLL_PACKED`: 12 bytes on x86-64.
#[cfg_attr(target_arch = "x86_64", repr(C, packed))]
#[cfg_attr(not(target_arch = "x86_64"), repr(C))]
#[derive(Clone, Copy)]
pub struct epoll_event {
    pub events: u32,
    pub u64: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct sock_filter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct sock_fprog {
    pub len: c_ushort,
    pub filter: *mut sock_filter,
}

/// What the kernel reads of it. (musl's has more fields, which it ignores.)
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct sched_param {
    pub sched_priority: c_int,
}

// ---- constants that are the same on every architecture -------------------
pub const EPERM: c_int = 1;
pub const EINTR: c_int = 4;
pub const EIO: c_int = 5;
pub const EBADF: c_int = 9;
pub const EAGAIN: c_int = 11;
pub const ENOMEM: c_int = 12;
pub const EFAULT: c_int = 14;
pub const EBUSY: c_int = 16;
pub const EINVAL: c_int = 22;

pub const AF_INET: c_int = 2;
pub const AF_INET6: c_int = 10;
pub const IPPROTO_IP: c_int = 0;
pub const IPPROTO_UDP: c_int = 17;
pub const IPPROTO_IPV6: c_int = 41;
pub const SOL_UDP: c_int = 17;
pub const UDP_SEGMENT: c_int = 103;
pub const IP_TOS: c_int = 1;
pub const IPV6_TCLASS: c_int = 67;
pub const IP_RECVERR: c_int = 11;
pub const IPV6_RECVERR: c_int = 25;

pub const MSG_PEEK: c_int = 0x2;
pub const MSG_CTRUNC: c_int = 0x8;
pub const MSG_TRUNC: c_int = 0x20;
pub const MSG_DONTWAIT: c_int = 0x40;
pub const MSG_NOSIGNAL: c_int = 0x4000;

pub const EPOLLIN: c_int = 0x1;
pub const EPOLLPRI: c_int = 0x2;
pub const EPOLLOUT: c_int = 0x4;
pub const EPOLLERR: c_int = 0x8;
pub const EPOLLHUP: c_int = 0x10;
pub const EPOLLRDHUP: c_int = 0x2000;
pub const EPOLLET: c_int = 1 << 31;
pub const EPOLL_CTL_ADD: c_int = 1;
pub const EPOLL_CTL_DEL: c_int = 2;
pub const EPOLL_CTL_MOD: c_int = 3;

pub const PROT_READ: c_int = 1;
pub const PROT_WRITE: c_int = 2;
pub const MAP_SHARED: c_int = 1;
pub const MAP_PRIVATE: c_int = 2;
pub const MAP_FAILED: *mut c_void = !0usize as *mut c_void;
pub const MADV_DONTNEED: c_int = 4;
pub const MADV_NOHUGEPAGE: c_int = 15;

pub const CLOCK_MONOTONIC: c_int = 1;
pub const SCHED_OTHER: c_int = 0;
#[cfg(target_os = "linux")]
pub const PR_SET_TIMERSLACK: c_int = 29;
#[cfg(target_os = "linux")]
pub const PR_GET_TIMERSLACK: c_int = 30;

// ---- constants that some architectures number differently -----------------
#[cfg(not(any(
    target_arch = "mips64",
    target_arch = "mips64r6",
    target_arch = "sparc64"
)))]
mod arch {
    use super::c_int;

    pub const ETIME: c_int = 62;
    pub const ENOSYS: c_int = 38;
    pub const ENOTSOCK: c_int = 88;
    pub const EMSGSIZE: c_int = 90;
    pub const ENOPROTOOPT: c_int = 92;
    pub const EOPNOTSUPP: c_int = 95;
    pub const ENETDOWN: c_int = 100;
    pub const ENETUNREACH: c_int = 101;
    pub const ENOBUFS: c_int = 105;
    pub const ECONNREFUSED: c_int = 111;
    pub const EHOSTUNREACH: c_int = 113;
    pub const ECANCELED: c_int = 125;

    pub const SOCK_DGRAM: c_int = 2;
    pub const SOCK_NONBLOCK: c_int = 0x800;
    pub const EFD_NONBLOCK: c_int = 0x800;
    /// (`O_CLOEXEC`, for whatever makes a descriptor.)
    pub const CLOEXEC: c_int = 0x8_0000;
    pub const SOL_SOCKET: c_int = 1;
    pub const SO_SNDBUF: c_int = 7;
    pub const SO_RCVBUF: c_int = 8;
    pub const SO_REUSEPORT: c_int = 15;
    pub const SO_SNDBUFFORCE: c_int = 32;
    pub const SO_RCVBUFFORCE: c_int = 33;
    pub const SO_TIMESTAMPNS: c_int = 35;
    pub const SO_BUSY_POLL: c_int = 46;
    pub const SO_ATTACH_REUSEPORT_CBPF: c_int = 51;
    pub const SO_MEMINFO: c_int = 55;

    pub const MAP_ANONYMOUS: c_int = 0x20;
    #[cfg(not(target_arch = "powerpc64"))]
    pub const MAP_NORESERVE: c_int = 0x4000;
    #[cfg(target_arch = "powerpc64")]
    pub const MAP_NORESERVE: c_int = 0x40;
    pub const MAP_POPULATE: c_int = 0x8000;

    /// Where the system calls that have one number everywhere begin. (x32
    /// marks its own with this bit.)
    pub const SYS_BASE: super::c_long =
        if cfg!(all(target_arch = "x86_64", target_pointer_width = "32")) {
            0x4000_0000
        } else {
            0
        };
}
#[cfg(any(target_arch = "mips64", target_arch = "mips64r6"))]
mod arch {
    use super::c_int;

    pub const ETIME: c_int = 62;
    pub const ENOSYS: c_int = 89;
    pub const ENOTSOCK: c_int = 95;
    pub const EMSGSIZE: c_int = 97;
    pub const ENOPROTOOPT: c_int = 99;
    pub const EOPNOTSUPP: c_int = 122;
    pub const ENETDOWN: c_int = 127;
    pub const ENETUNREACH: c_int = 128;
    pub const ENOBUFS: c_int = 132;
    pub const ECONNREFUSED: c_int = 146;
    pub const EHOSTUNREACH: c_int = 148;
    pub const ECANCELED: c_int = 158;

    pub const SOCK_DGRAM: c_int = 1;
    pub const SOCK_NONBLOCK: c_int = 0x80;
    pub const EFD_NONBLOCK: c_int = 0x80;
    pub const CLOEXEC: c_int = 0x8_0000;
    pub const SOL_SOCKET: c_int = 0xffff;
    pub const SO_SNDBUF: c_int = 0x1001;
    pub const SO_RCVBUF: c_int = 0x1002;
    pub const SO_REUSEPORT: c_int = 0x200;
    pub const SO_SNDBUFFORCE: c_int = 31;
    pub const SO_RCVBUFFORCE: c_int = 33;
    pub const SO_TIMESTAMPNS: c_int = 35;
    pub const SO_BUSY_POLL: c_int = 46;
    pub const SO_ATTACH_REUSEPORT_CBPF: c_int = 51;
    pub const SO_MEMINFO: c_int = 55;

    pub const MAP_ANONYMOUS: c_int = 0x800;
    pub const MAP_NORESERVE: c_int = 0x400;
    pub const MAP_POPULATE: c_int = 0x1_0000;

    pub const SYS_BASE: super::c_long = 5000;
}
#[cfg(target_arch = "sparc64")]
mod arch {
    use super::c_int;

    pub const ETIME: c_int = 73;
    pub const ENOSYS: c_int = 90;
    pub const ENOTSOCK: c_int = 38;
    pub const EMSGSIZE: c_int = 40;
    pub const ENOPROTOOPT: c_int = 42;
    pub const EOPNOTSUPP: c_int = 45;
    pub const ENETDOWN: c_int = 50;
    pub const ENETUNREACH: c_int = 51;
    pub const ENOBUFS: c_int = 55;
    pub const ECONNREFUSED: c_int = 61;
    pub const EHOSTUNREACH: c_int = 65;
    pub const ECANCELED: c_int = 127;

    pub const SOCK_DGRAM: c_int = 2;
    pub const SOCK_NONBLOCK: c_int = 0x4000;
    pub const EFD_NONBLOCK: c_int = 0x4000;
    pub const CLOEXEC: c_int = 0x40_0000;
    pub const SOL_SOCKET: c_int = 0xffff;
    pub const SO_SNDBUF: c_int = 0x1001;
    pub const SO_RCVBUF: c_int = 0x1002;
    pub const SO_REUSEPORT: c_int = 0x200;
    pub const SO_SNDBUFFORCE: c_int = 0x100a;
    pub const SO_RCVBUFFORCE: c_int = 0x100b;
    pub const SO_TIMESTAMPNS: c_int = 0x21;
    pub const SO_BUSY_POLL: c_int = 0x30;
    pub const SO_ATTACH_REUSEPORT_CBPF: c_int = 0x35;
    pub const SO_MEMINFO: c_int = 0x39;

    pub const MAP_ANONYMOUS: c_int = 0x20;
    pub const MAP_NORESERVE: c_int = 0x40;
    pub const MAP_POPULATE: c_int = 0x8000;

    pub const SYS_BASE: super::c_long = 0;
}
pub use arch::*;

pub const SOCK_CLOEXEC: c_int = CLOEXEC;
pub const EPOLL_CLOEXEC: c_int = CLOEXEC;
pub const EFD_CLOEXEC: c_int = CLOEXEC;
pub const SO_NO_CHECK: c_int = 11;

// ---- system calls without a function in every C library ------------------
#[cfg(target_os = "linux")]
pub const SYS_io_uring_setup: c_long = SYS_BASE + 425;
#[cfg(target_os = "linux")]
pub const SYS_io_uring_enter: c_long = SYS_BASE + 426;
#[cfg(target_os = "linux")]
pub const SYS_io_uring_register: c_long = SYS_BASE + 427;
#[cfg(target_os = "linux")]
pub const SYS_epoll_pwait2: c_long = SYS_BASE + 441;

/// `(recvmmsg, sendmmsg)`.
#[cfg(any(target_env = "musl", target_env = "ohos"))]
pub const SYS_MMSG: (c_long, c_long) = if cfg!(target_arch = "x86_64") {
    (299, 307)
} else if cfg!(target_arch = "x86") {
    (337, 345)
} else if cfg!(target_arch = "arm") {
    (365, 374)
} else if cfg!(target_arch = "powerpc64") {
    (343, 349)
} else if cfg!(target_arch = "s390x") {
    (357, 358)
} else if cfg!(any(target_arch = "mips64", target_arch = "mips64r6")) {
    (5294, 5302)
} else {
    // The numbers of `asm-generic/unistd.h`: aarch64, riscv64, loongarch64.
    (243, 269)
};

#[cfg(any(target_env = "musl", target_env = "ohos"))]
pub const SYS_sendmsg: c_long = if cfg!(target_arch = "x86_64") {
    46
} else if cfg!(target_arch = "arm") {
    296
} else if cfg!(target_arch = "powerpc64") {
    341
} else if cfg!(any(target_arch = "x86", target_arch = "s390x")) {
    370
} else if cfg!(any(target_arch = "mips64", target_arch = "mips64r6")) {
    5045
} else {
    211
};

// ---- functions -----------------------------------------------------------
extern "C" {
    pub fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
    /// `addr` leads to a `sockaddr_in` or `sockaddr_in6` of `len` bytes.
    pub fn bind(socket: c_int, addr: *const c_void, len: socklen_t) -> c_int;
    pub fn recv(socket: c_int, buf: *mut c_void, len: usize, flags: c_int) -> isize;
    /// `addr` leads to a socket address of `addr_len` bytes.
    pub fn sendto(
        socket: c_int,
        buf: *const c_void,
        len: usize,
        flags: c_int,
        addr: *const c_void,
        addr_len: socklen_t,
    ) -> isize;
    pub fn close(fd: c_int) -> c_int;
    pub fn getpeername(socket: c_int, addr: *mut c_void, len: *mut socklen_t) -> c_int;
    pub fn write(fd: c_int, buf: *const c_void, len: usize) -> isize;
    pub fn eventfd(value: c_uint, flags: c_int) -> c_int;

    pub fn epoll_create1(flags: c_int) -> c_int;
    pub fn epoll_ctl(epoll: c_int, op: c_int, fd: c_int, event: *mut epoll_event) -> c_int;
    pub fn epoll_wait(
        epoll: c_int,
        events: *mut epoll_event,
        room: c_int,
        timeout_ms: c_int,
    ) -> c_int;
    /// `mask` is null: the thread's signal mask stays as it is.
    pub fn ppoll(
        fds: *mut pollfd,
        count: nfds_t,
        timeout: *const timespec,
        mask: *const c_void,
    ) -> c_int;

    pub fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: off_t,
    ) -> *mut c_void;
    pub fn munmap(addr: *mut c_void, len: usize) -> c_int;
    pub fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int;

    pub fn clock_gettime(clock: c_int, now: *mut timespec) -> c_int;
    pub fn getpid() -> c_int;
    /// The mask is any whole number of `unsigned long`s, `size` in bytes.
    pub fn sched_getaffinity(thread: c_int, size: usize, mask: *mut c_ulong) -> c_int;
    pub fn sched_setaffinity(thread: c_int, size: usize, mask: *const c_ulong) -> c_int;
    /// A `pthread_t` is an integer or a pointer, as wide as a `usize`.
    pub fn pthread_self() -> usize;
    /// (musl has no working `sched_setscheduler`.) Returns the error.
    pub fn pthread_setschedparam(thread: usize, policy: c_int, param: *const sched_param) -> c_int;

    #[cfg(target_os = "linux")]
    pub fn syscall(number: c_long, ...) -> c_long;
    /// The kernel reads four `unsigned long`s after `option`.
    #[cfg(target_os = "linux")]
    pub fn prctl(option: c_int, ...) -> c_int;
}

#[cfg(not(any(target_env = "musl", target_env = "ohos")))]
extern "C" {
    pub fn recvmmsg(
        socket: c_int,
        msgs: *mut mmsghdr,
        count: c_uint,
        flags: c_int,
        timeout: *mut timespec,
    ) -> c_int;
    pub fn sendmmsg(socket: c_int, msgs: *mut mmsghdr, count: c_uint, flags: c_int) -> c_int;
    pub fn sendmsg(socket: c_int, msg: *const msghdr, flags: c_int) -> isize;
}

/// # Safety
/// As in C.
#[cfg(any(target_env = "musl", target_env = "ohos"))]
#[inline]
pub unsafe fn recvmmsg(
    socket: c_int,
    msgs: *mut mmsghdr,
    count: c_uint,
    flags: c_int,
    timeout: *mut timespec,
) -> c_int {
    // SAFETY: the caller's; the kernel reads the structs as declared here.
    unsafe { syscall(SYS_MMSG.0, socket, msgs, count, flags, timeout) as c_int }
}

/// # Safety
/// As in C.
#[cfg(any(target_env = "musl", target_env = "ohos"))]
#[inline]
pub unsafe fn sendmmsg(socket: c_int, msgs: *mut mmsghdr, count: c_uint, flags: c_int) -> c_int {
    // SAFETY: the caller's; the kernel reads the structs as declared here.
    unsafe { syscall(SYS_MMSG.1, socket, msgs, count, flags) as c_int }
}

/// # Safety
/// As in C.
#[cfg(any(target_env = "musl", target_env = "ohos"))]
#[inline]
pub unsafe fn sendmsg(socket: c_int, msg: *const msghdr, flags: c_int) -> isize {
    // SAFETY: the caller's; the kernel reads the structs as declared here.
    unsafe { syscall(SYS_sendmsg, socket, msg, flags) as isize }
}

// ---- control messages (macros in C) --------------------------------------
const fn cmsg_align(len: usize) -> usize {
    (len + size_of::<usize>() - 1) & !(size_of::<usize>() - 1)
}

/// Room that a control message with `len` bytes of data takes.
pub const fn CMSG_SPACE(len: c_uint) -> c_uint {
    (cmsg_align(len as usize) + cmsg_align(size_of::<cmsghdr>())) as c_uint
}

/// The `cmsg_len` of a control message with `len` bytes of data.
pub const fn CMSG_LEN(len: c_uint) -> c_uint {
    cmsg_align(size_of::<cmsghdr>()) as c_uint + len
}

/// The first control message, or null.
///
/// # Safety
/// `msg` points to a header whose control pointer and length describe live
/// memory, aligned for a `cmsghdr`.
#[inline]
pub unsafe fn CMSG_FIRSTHDR(msg: *const msghdr) -> *mut cmsghdr {
    // SAFETY: the header is live (this function's contract).
    let (control, len) = unsafe { ((*msg).msg_control, (*msg).msg_controllen) };
    if len >= size_of::<cmsghdr>() {
        control.cast()
    } else {
        std::ptr::null_mut()
    }
}

/// The control message after `cmsg`, or null when there is no room for the
/// header of another. (Its data may still be cut off: see its `cmsg_len`.)
///
/// # Safety
/// As for [`CMSG_FIRSTHDR`], and `cmsg` is one of that header's messages.
#[inline]
pub unsafe fn CMSG_NXTHDR(msg: *const msghdr, cmsg: *const cmsghdr) -> *mut cmsghdr {
    // SAFETY: both are live (this function's contract).
    let (len, end) = unsafe {
        let end = (*msg).msg_control as usize + (*msg).msg_controllen;
        ((*cmsg).cmsg_len, end)
    };
    let left = end.saturating_sub(cmsg as usize);
    if len < size_of::<cmsghdr>() || len > left {
        return std::ptr::null_mut();
    }
    if left.saturating_sub(cmsg_align(len)) < size_of::<cmsghdr>() {
        return std::ptr::null_mut();
    }
    // SAFETY: that many bytes on, there are enough for a header.
    unsafe { cmsg.byte_add(cmsg_align(len)).cast_mut() }
}

/// The data of a control message.
///
/// # Safety
/// `cmsg` points into live memory with a whole `cmsghdr` in it.
#[inline]
pub unsafe fn CMSG_DATA(cmsg: *const cmsghdr) -> *mut u8 {
    // SAFETY: the data begins right behind the header.
    unsafe { cmsg.add(1).cast::<u8>().cast_mut() }
}
