//! What this repository's tests and lab programs call and the crates do not:
//! resource counters, raw sockets, seccomp, signals. With all the rest, so
//! that they need only this module. (Linux with a glibc or musl, macOS and
//! the BSDs.)

pub use super::*;

#[cfg(not(any(target_vendor = "apple", target_os = "netbsd")))]
pub type suseconds_t = c_long;
#[cfg(any(target_vendor = "apple", target_os = "netbsd"))]
pub type suseconds_t = i32;
#[cfg(not(any(target_os = "freebsd", target_os = "dragonfly")))]
pub type rlim_t = u64;
#[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
pub type rlim_t = i64;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct timeval {
    pub tv_sec: time_t,
    pub tv_usec: suseconds_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct rusage {
    pub ru_utime: timeval,
    pub ru_stime: timeval,
    pub ru_maxrss: c_long,
    pub ru_ixrss: c_long,
    pub ru_idrss: c_long,
    pub ru_isrss: c_long,
    pub ru_minflt: c_long,
    pub ru_majflt: c_long,
    pub ru_nswap: c_long,
    pub ru_inblock: c_long,
    pub ru_oublock: c_long,
    pub ru_msgsnd: c_long,
    pub ru_msgrcv: c_long,
    pub ru_nsignals: c_long,
    pub ru_nvcsw: c_long,
    pub ru_nivcsw: c_long,
    #[cfg(any(target_env = "musl", target_env = "ohos"))]
    reserved: [c_long; 16],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct rlimit {
    pub rlim_cur: rlim_t,
    pub rlim_max: rlim_t,
}

/// (glibc's `enum` has no negative values.)
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub type rlimit_t = c_uint;
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub type rlimit_t = c_int;

pub const RUSAGE_SELF: c_int = 0;

#[cfg(not(target_os = "linux"))]
pub const RLIMIT_NOFILE: rlimit_t = 8;
#[cfg(not(target_os = "linux"))]
pub const SIGUSR1: c_int = 30;
#[cfg(not(target_os = "linux"))]
pub use bsd::*;
#[cfg(not(target_os = "linux"))]
mod bsd {
    use super::c_int;
    pub const EBADF: c_int = 9;
    pub const ENOMEM: c_int = 12;
    pub const EFAULT: c_int = 14;
    pub const EINVAL: c_int = 22;
    pub const EAGAIN: c_int = 35;
    pub const ENOTSOCK: c_int = 38;
    pub const EOPNOTSUPP: c_int = if cfg!(target_vendor = "apple") {
        102
    } else {
        45
    };
    pub const ENETDOWN: c_int = 50;
    pub const ECONNREFUSED: c_int = 61;
    pub const EHOSTUNREACH: c_int = 65;
}
/// A function, as the number of its address.
pub type sighandler_t = usize;
pub const SIG_ERR: sighandler_t = !0;
#[cfg(not(target_os = "linux"))]
pub const MSG_DONTWAIT: c_int = 0x80;
#[cfg(not(target_os = "linux"))]
pub const SO_REUSEADDR: c_int = 4;
#[cfg(target_vendor = "apple")]
pub type clockid_t = c_uint;
#[cfg(target_os = "dragonfly")]
pub type clockid_t = c_ulong;
#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "dragonfly")))]
pub type clockid_t = c_int;
/// `(CLOCK_PROCESS_CPUTIME_ID, CLOCK_THREAD_CPUTIME_ID)`.
#[cfg(not(target_os = "linux"))]
const CPU_CLOCKS: (clockid_t, clockid_t) = if cfg!(target_vendor = "apple") {
    (12, 16)
} else if cfg!(target_os = "netbsd") {
    (0x4000_0000, 0x2000_0000)
} else if cfg!(target_os = "openbsd") {
    (2, 4)
} else {
    (15, 14)
};
#[cfg(not(target_os = "linux"))]
pub const CLOCK_PROCESS_CPUTIME_ID: clockid_t = CPU_CLOCKS.0;
#[cfg(not(target_os = "linux"))]
pub const CLOCK_THREAD_CPUTIME_ID: clockid_t = CPU_CLOCKS.1;

extern "C" {
    #[cfg_attr(target_os = "netbsd", link_name = "__getrusage50")]
    pub fn getrusage(who: c_int, usage: *mut rusage) -> c_int;
    pub fn getrlimit(resource: rlimit_t, limit: *mut rlimit) -> c_int;
    pub fn setrlimit(resource: rlimit_t, limit: *const rlimit) -> c_int;
    pub fn send(socket: c_int, buf: *const c_void, len: usize, flags: c_int) -> isize;
    #[cfg_attr(target_os = "netbsd", link_name = "__nanosleep50")]
    pub fn nanosleep(time: *const timespec, left: *mut timespec) -> c_int;
    pub fn signal(signal: c_int, handler: sighandler_t) -> sighandler_t;
    /// A `pthread_t` is an integer or a pointer, as wide as a `usize`.
    pub fn pthread_kill(thread: usize, signal: c_int) -> c_int;
}
#[cfg(not(target_os = "linux"))]
extern "C" {
    pub fn recv(socket: c_int, buf: *mut c_void, len: usize, flags: c_int) -> isize;
    pub fn pthread_self() -> usize;
    #[cfg_attr(target_os = "netbsd", link_name = "__clock_gettime50")]
    pub fn clock_gettime(clock: clockid_t, now: *mut timespec) -> c_int;
}

#[cfg(target_os = "macos")]
pub use macos::*;
/// For a look at the stack of another thread.
#[cfg(target_os = "macos")]
mod macos {
    use super::{c_int, c_uint, c_void};
    pub use std::ffi::c_char;

    pub const SIGUSR2: c_int = 31;

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct Dl_info {
        pub dli_fname: *const c_char,
        pub dli_fbase: *mut c_void,
        pub dli_sname: *const c_char,
        pub dli_saddr: *mut c_void,
    }

    extern "C" {
        /// This process, as Mach calls it.
        pub static mach_task_self_: c_uint;
        /// Gives the caller a list of the threads' ports, and its length.
        pub fn task_threads(task: c_uint, threads: *mut *mut c_uint, n: *mut c_uint) -> c_int;
        pub fn pthread_from_mach_thread_np(port: c_uint) -> usize;
        pub fn pthread_getname_np(thread: usize, name: *mut c_char, len: usize) -> c_int;
        pub fn backtrace(frames: *mut *mut c_void, len: c_int) -> c_int;
        pub fn dladdr(address: *const c_void, info: *mut Dl_info) -> c_int;
    }
}

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    const MIPS: bool = cfg!(any(target_arch = "mips64", target_arch = "mips64r6"));

    pub const RUSAGE_THREAD: c_int = 1;
    pub const RLIMIT_NOFILE: rlimit_t = if MIPS { 5 } else { 7 };
    pub const CLOCK_PROCESS_CPUTIME_ID: c_int = 2;
    pub const CLOCK_THREAD_CPUTIME_ID: c_int = 3;

    pub const SO_REUSEADDR: c_int = if MIPS { 4 } else { 2 };
    pub const SOCK_RAW: c_int = 3;
    pub const IPPROTO_ICMP: c_int = 1;
    pub const IPPROTO_ICMPV6: c_int = 58;
    pub const SOL_IP: c_int = 0;
    pub const IP_RECVERR: c_int = 11;
    pub const IP_MTU: c_int = 14;
    pub const IPV6_MTU: c_int = 24;
    pub const MSG_ERRQUEUE: c_int = 0x2000;
    pub const SO_TIMESTAMPING: c_int = 37;
    pub const SO_PREFER_BUSY_POLL: c_int = 69;
    pub const SOF_TIMESTAMPING_TX_SOFTWARE: c_uint = 1 << 1;
    pub const SOF_TIMESTAMPING_SOFTWARE: c_uint = 1 << 4;
    pub const SOF_TIMESTAMPING_OPT_ID: c_uint = 1 << 7;
    pub const SOF_TIMESTAMPING_OPT_TSONLY: c_uint = 1 << 11;
    /// (glibc's `ioctl` takes an `unsigned long` here, musl's an `int`.)
    #[cfg(target_env = "gnu")]
    pub type ioctl_t = c_ulong;
    #[cfg(not(target_env = "gnu"))]
    pub type ioctl_t = c_int;
    pub const TIOCOUTQ: ioctl_t = if MIPS {
        0x7472
    } else if cfg!(target_arch = "powerpc64") {
        0x4004_7473
    } else {
        0x5411
    };

    pub const PR_SET_SECCOMP: c_int = 22;
    pub const PR_SET_TIMERSLACK: c_int = 29;
    pub const PR_SET_NO_NEW_PRIVS: c_int = 38;
    pub const SECCOMP_MODE_FILTER: c_uint = 2;
    pub const SECCOMP_RET_ERRNO: c_uint = 0x0005_0000;
    pub const SECCOMP_RET_ALLOW: c_uint = 0x7fff_0000;
    pub const CLONE_NEWNET: c_int = 0x4000_0000;

    pub const SIGUSR1: c_int = if MIPS { 16 } else { 10 };

    pub const _SC_PAGESIZE: c_int = 30;
    #[cfg(target_env = "gnu")]
    pub const M_ARENA_MAX: c_int = -8;

    /// `(futex, setsockopt)`.
    const SYS: (c_long, c_long) = if cfg!(target_arch = "x86_64") {
        (202, 54)
    } else if cfg!(target_arch = "powerpc64") {
        (221, 339)
    } else if MIPS {
        (5194, 5053)
    } else {
        // The numbers of `asm-generic/unistd.h`: aarch64, riscv64,
        // loongarch64.
        (98, 208)
    };
    pub const SYS_futex: c_long = SYS.0;
    pub const SYS_setsockopt: c_long = SYS.1;

    /// `linux/errqueue.h`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct sock_extended_err {
        pub ee_errno: u32,
        pub ee_origin: u8,
        pub ee_type: u8,
        pub ee_code: u8,
        pub ee_pad: u8,
        pub ee_info: u32,
        pub ee_data: u32,
    }

    extern "C" {
        /// `addr` leads to a socket address of `addr_len` bytes.
        pub fn sendto(
            socket: c_int,
            buf: *const c_void,
            len: usize,
            flags: c_int,
            addr: *const c_void,
            addr_len: socklen_t,
        ) -> isize;
        pub fn sendmsg(socket: c_int, msg: *const msghdr, flags: c_int) -> isize;
        pub fn recvmsg(socket: c_int, msg: *mut msghdr, flags: c_int) -> isize;
        pub fn ioctl(fd: c_int, request: ioctl_t, ...) -> c_int;
        pub fn prctl(option: c_int, ...) -> c_int;
        pub fn unshare(flags: c_int) -> c_int;
        pub fn sysconf(name: c_int) -> c_long;
        pub fn mincore(addr: *mut c_void, len: usize, resident: *mut u8) -> c_int;
        #[cfg(target_env = "gnu")]
        pub fn mallopt(parameter: c_int, value: c_int) -> c_int;
    }
}
