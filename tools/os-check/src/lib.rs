//! `wavey_rt_mio::os::libc` against the `libc` crate, and against
//! `windows-sys` on Windows. It is all done by the compiler: this crate
//! builds for a target when every declaration for it is right.
//!
//! A new declaration has to be added here; `tests/complete.rs` looks for ones
//! that are missing.

#![allow(clippy::missing_safety_doc)]

pub use wavey_rt_mio::os::libc as ours;

#[cfg(unix)]
pub use libc as theirs;
#[cfg(windows)]
pub use windows_sys::Win32::Networking::WinSock as theirs;

/// How a value is passed to a function: its size, and whether it is signed.
/// (That matters where a register is wider and has to be filled. Android's
/// `socklen_t` differs from the `libc` crate's in this; on its architectures
/// nobody may count on the rest of the register.)
pub trait Arg {
    const KIND: (usize, bool);
}
macro_rules! args {
    ($signed:literal $($int:ty)*) => { $(
        impl Arg for $int {
            const KIND: (usize, bool) = (
                size_of::<$int>(),
                $signed && size_of::<$int>() < size_of::<usize>() && !cfg!(target_os = "android"),
            );
        }
    )* };
}
args!(true i8 i16 i32 i64 isize);
args!(false u8 u16 u32 u64 usize);
impl<T> Arg for *const T {
    const KIND: (usize, bool) = (size_of::<usize>(), false);
}
impl<T> Arg for *mut T {
    const KIND: (usize, bool) = (size_of::<usize>(), false);
}

pub trait Signature: Copy {
    const KINDS: &'static [(usize, bool)];
    const VARIADIC: bool;
}
macro_rules! signatures {
    ($($arg:ident)*) => {
        impl<R: Arg $(, $arg: Arg)*> Signature for unsafe extern "C" fn($($arg),*) -> R {
            const KINDS: &'static [(usize, bool)] = &[R::KIND $(, $arg::KIND)*];
            const VARIADIC: bool = false;
        }
        #[cfg(windows)]
        impl<R: Arg $(, $arg: Arg)*> Signature for unsafe extern "system" fn($($arg),*) -> R {
            const KINDS: &'static [(usize, bool)] = &[R::KIND $(, $arg::KIND)*];
            const VARIADIC: bool = false;
        }
    };
}
signatures!();
signatures!(A);
signatures!(A B);
signatures!(A B C);
signatures!(A B C D);
signatures!(A B C D E);
signatures!(A B C D E F);
impl<A: Arg, R: Arg> Signature for unsafe extern "C" fn(A, ...) -> R {
    const KINDS: &'static [(usize, bool)] = &[R::KIND, A::KIND];
    const VARIADIC: bool = true;
}
impl<A: Arg, B: Arg, R: Arg> Signature for unsafe extern "C" fn(A, B, ...) -> R {
    const KINDS: &'static [(usize, bool)] = &[R::KIND, A::KIND, B::KIND];
    const VARIADIC: bool = true;
}

pub const fn same<F: Signature, G: Signature>(_: F, _: G) -> bool {
    if F::VARIADIC != G::VARIADIC || F::KINDS.len() != G::KINDS.len() {
        return false;
    }
    let mut i = 0;
    while i < F::KINDS.len() {
        let (a, b) = (F::KINDS[i], G::KINDS[i]);
        if a.0 != b.0 || a.1 != b.1 {
            return false;
        }
        i += 1;
    }
    true
}

pub const fn pointee<T, F>(_: fn(*const T) -> *const F) -> usize {
    size_of::<F>()
}

/// The same name with the same value. (The `libc` crate had nine of them wrong
/// for 64-bit MIPS up to 0.2.191; Cargo.toml asks for a later one.)
macro_rules! constants {
    ($($(#[$cfg:meta])* $name:ident)*) => { $(
        $(#[$cfg])*
        const _: () = assert!(
            ours::$name as i128 == theirs::$name as i128,
            concat!("the value of ", stringify!($name))
        );
    )* };
}

/// The same name for the same size and alignment, with fields of the same
/// size in the same places. The fields after a `+` have the same place only.
macro_rules! structs {
    ($($(#[$cfg:meta])* $name:ident { $($field:ident)* } $(+ { $($place:ident)* })?)*) => { $(
        $(#[$cfg])*
        const _: () = {
            use std::mem::offset_of;
            assert!(
                size_of::<ours::$name>() == size_of::<theirs::$name>(),
                concat!("the size of ", stringify!($name))
            );
            assert!(
                align_of::<ours::$name>() == align_of::<theirs::$name>(),
                concat!("the alignment of ", stringify!($name))
            );
            $(
                assert!(
                    pointee(|s: *const ours::$name| unsafe { &raw const (*s).$field })
                        == pointee(|s: *const theirs::$name| unsafe { &raw const (*s).$field }),
                    concat!("the size of ", stringify!($name), "::", stringify!($field))
                );
                assert!(
                    offset_of!(ours::$name, $field) == offset_of!(theirs::$name, $field),
                    concat!("the place of ", stringify!($name), "::", stringify!($field))
                );
            )*
            $($(
                assert!(
                    offset_of!(ours::$name, $place) == offset_of!(theirs::$name, $place),
                    concat!("the place of ", stringify!($name), "::", stringify!($place))
                );
            )*)?
        };
    )* };
}

/// The same name for arguments and a result that are passed the same way. The
/// two addresses go into a table: `scripts/os_check.sh` reads there whether
/// both are the same symbol of the C library, too.
macro_rules! functions {
    ($abi:literal $table:ident: $($(#[$cfg:meta])* $name:ident($($arg:tt)*))*) => {
        $(
            $(#[$cfg])*
            const _: () = assert!(
                same(
                    ours::$name as unsafe extern $abi fn($($arg)*) -> _,
                    theirs::$name as unsafe extern $abi fn($($arg)*) -> _
                ),
                concat!("the signature of ", stringify!($name))
            );
        )*
        pub static $table: &[[unsafe extern "C" fn(); 2]] = &[ $(
            $(#[$cfg])*
            // SAFETY: function pointers to function pointers; nobody calls
            // them.
            unsafe {
                [
                    std::mem::transmute::<unsafe extern $abi fn($($arg)*) -> _, _>(ours::$name),
                    std::mem::transmute::<unsafe extern $abi fn($($arg)*) -> _, _>(theirs::$name),
                ]
            },
        )* ];
    };
}

// ---- every system --------------------------------------------------------
constants! {
    POLLIN POLLOUT POLLERR POLLHUP POLLNVAL
    IPPROTO_IP SOL_SOCKET SO_SNDBUF SO_RCVBUF IP_TOS
}

#[cfg(windows)]
mod windows {
    use super::*;

    structs! { WSAPOLLFD { fd events revents } }
    functions! { "system" FUNCTIONS:
        WSAPoll(_, _, _) setsockopt(_, _, _, _, _) getsockopt(_, _, _, _, _)
    }
}
#[cfg(windows)]
pub use windows::FUNCTIONS;

#[cfg(unix)]
mod unix {
    use super::*;

    constants! { IPPROTO_IPV6 IPV6_TCLASS ENOBUFS }
    structs! { pollfd { fd events revents } timespec { tv_sec tv_nsec } }
    functions! { "C" UNIX:
        poll(_, _, _) setsockopt(_, _, _, _, _) getsockopt(_, _, _, _, _)
    }
}
#[cfg(unix)]
pub use unix::UNIX;

/// The systems on which this crate makes its sockets itself.
#[cfg(all(unix, not(any(target_os = "illumos", target_os = "solaris"))))]
mod sockets {
    use super::*;

    constants! {
        AF_INET AF_INET6 SOCK_DGRAM IPPROTO_UDP SO_REUSEPORT EINTR
        #[cfg(not(target_vendor = "apple"))] SOCK_CLOEXEC
    }
    structs! {
        in_addr { s_addr }
        in6_addr { s6_addr }
        sockaddr_in { sin_family sin_port sin_addr sin_zero }
        sockaddr_in6 { sin6_family sin6_port sin6_flowinfo sin6_addr sin6_scope_id }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux {
    use super::*;

    constants! {
        EPERM EIO EBADF EAGAIN ENOMEM EFAULT EBUSY EINVAL ETIME ENOSYS ENOTSOCK EMSGSIZE
        ENOPROTOOPT EOPNOTSUPP ENETDOWN ENETUNREACH ECONNREFUSED EHOSTUNREACH ECANCELED
        IP_RECVERR IPV6_RECVERR
        SOL_UDP UDP_SEGMENT MSG_PEEK MSG_CTRUNC MSG_TRUNC MSG_DONTWAIT MSG_NOSIGNAL
        EPOLLIN EPOLLPRI EPOLLOUT EPOLLERR EPOLLHUP EPOLLRDHUP EPOLLET
        EPOLL_CTL_ADD EPOLL_CTL_DEL EPOLL_CTL_MOD EPOLL_CLOEXEC EFD_CLOEXEC EFD_NONBLOCK
        PROT_READ PROT_WRITE MAP_SHARED MAP_PRIVATE MAP_ANONYMOUS MAP_NORESERVE MAP_POPULATE
        MADV_DONTNEED MADV_NOHUGEPAGE CLOCK_MONOTONIC SOCK_NONBLOCK
        SO_SNDBUFFORCE SO_RCVBUFFORCE SO_TIMESTAMPNS SO_BUSY_POLL SO_ATTACH_REUSEPORT_CBPF
        // (Unknown to the crate for Android, whose kernel is the same.)
        #[cfg(target_os = "linux")] SCHED_OTHER
        #[cfg(target_os = "linux")] SO_NO_CHECK
        #[cfg(target_os = "linux")] SO_MEMINFO
        #[cfg(target_os = "linux")] SYS_io_uring_setup
        #[cfg(target_os = "linux")] SYS_io_uring_enter
        #[cfg(target_os = "linux")] SYS_io_uring_register
        #[cfg(target_os = "linux")] SYS_epoll_pwait2
    }
    // SAFETY: a pointer made from an integer, back to that integer.
    const _: () = assert!(unsafe {
        std::mem::transmute::<*mut std::ffi::c_void, usize>(ours::MAP_FAILED)
            == std::mem::transmute::<*mut std::ffi::c_void, usize>(theirs::MAP_FAILED)
    });
    #[cfg(any(target_env = "musl", target_env = "ohos"))]
    const _: () = assert!(
        ours::SYS_MMSG.0 as i128 == theirs::SYS_recvmmsg as i128
            && ours::SYS_MMSG.1 as i128 == theirs::SYS_sendmmsg as i128
            && ours::SYS_sendmsg as i128 == theirs::SYS_sendmsg as i128
    );

    structs! {
        iovec { iov_base iov_len }
        #[cfg(not(all(target_arch = "x86", target_env = "gnu")))] epoll_event { events u64 }
        sock_filter { code jt jf k }
        sock_fprog { len filter }
        sockaddr_storage { ss_family }
    }
    // On 32-bit x86, where a `u64` stands on any fourth byte, glibc's is packed
    // and the kernel's is not: the same places.
    #[cfg(all(target_arch = "x86", target_env = "gnu"))]
    const _: () = {
        use std::mem::offset_of;
        assert!(size_of::<ours::epoll_event>() == size_of::<theirs::epoll_event>());
        assert!(align_of::<ours::epoll_event>() >= align_of::<theirs::epoll_event>());
        assert!(offset_of!(ours::epoll_event, events) == offset_of!(theirs::epoll_event, events));
        assert!(offset_of!(ours::epoll_event, u64) == offset_of!(theirs::epoll_event, u64));
    };
    // The kernel's own `timespec`, which that crate does not have: two 64-bit
    // fields. Where a `long` has 64 bits it is C's.
    const _: () = {
        use std::mem::offset_of;
        assert!(size_of::<ours::KernelTimespec>() == 16);
        assert!(offset_of!(ours::KernelTimespec, tv_sec) == 0);
        assert!(offset_of!(ours::KernelTimespec, tv_nsec) == 8);
        #[cfg(target_pointer_width = "64")]
        assert!(size_of::<theirs::timespec>() == 16 && offset_of!(theirs::timespec, tv_nsec) == 8);
    };

    #[cfg(not(any(target_env = "musl", target_env = "ohos")))]
    structs! {
        msghdr { msg_name msg_namelen msg_iov msg_iovlen msg_control msg_controllen msg_flags }
        mmsghdr { msg_hdr msg_len }
        cmsghdr { cmsg_len cmsg_level cmsg_type }
        sched_param { sched_priority }
    }
    // musl declares three lengths as 32 bits, on 64-bit systems with 32 bits of
    // padding, which the kernel reads as 64 bits: big-endian ones have the
    // padding first. (Its `sched_param` ends in fields that the
    // kernel does not know.)
    #[cfg(any(target_env = "musl", target_env = "ohos"))]
    structs! {
        msghdr { msg_name msg_namelen msg_iov msg_control msg_flags }
        mmsghdr { msg_hdr msg_len }
    }
    #[cfg(any(target_env = "musl", target_env = "ohos"))]
    const PADDING_FIRST: usize =
        if cfg!(all(target_endian = "big", target_pointer_width = "64")) { 4 } else { 0 };
    #[cfg(any(target_env = "musl", target_env = "ohos"))]
    const _: () = {
        use std::mem::offset_of;
        assert!(
            offset_of!(ours::msghdr, msg_iovlen) + PADDING_FIRST
                == offset_of!(theirs::msghdr, msg_iovlen)
                && offset_of!(ours::msghdr, msg_controllen) + PADDING_FIRST
                    == offset_of!(theirs::msghdr, msg_controllen)
        );
        assert!(size_of::<ours::sched_param>() <= size_of::<theirs::sched_param>());
        assert!(
            offset_of!(ours::sched_param, sched_priority)
                == offset_of!(theirs::sched_param, sched_priority)
        );
        // (With its shorter length it may stand on any fourth byte.)
        assert!(size_of::<ours::cmsghdr>() == size_of::<theirs::cmsghdr>());
        assert!(align_of::<ours::cmsghdr>() >= align_of::<theirs::cmsghdr>());
        assert!(
            offset_of!(ours::cmsghdr, cmsg_len) + PADDING_FIRST
                == offset_of!(theirs::cmsghdr, cmsg_len)
        );
        assert!(offset_of!(ours::cmsghdr, cmsg_level) == offset_of!(theirs::cmsghdr, cmsg_level));
        assert!(offset_of!(ours::cmsghdr, cmsg_type) == offset_of!(theirs::cmsghdr, cmsg_type));
    };

    functions! { "C" FUNCTIONS:
        socket(_, _, _) bind(_, _, _) getpeername(_, _, _) recv(_, _, _, _) close(_) write(_, _, _) eventfd(_, _)
        epoll_create1(_) epoll_ctl(_, _, _, _) epoll_wait(_, _, _, _) ppoll(_, _, _, _)
        mmap(_, _, _, _, _, _) munmap(_, _) madvise(_, _, _)
        clock_gettime(_, _) getpid()
        sched_getaffinity(_, _, _) sched_setaffinity(_, _, _)
        pthread_self() pthread_setschedparam(_, _, _)
        #[cfg(target_os = "linux")] syscall(_, ...)
        #[cfg(not(any(target_env = "musl", target_env = "ohos")))] recvmmsg(_, _, _, _, _)
        #[cfg(not(any(target_env = "musl", target_env = "ohos")))] sendmmsg(_, _, _, _)
        #[cfg(not(any(target_env = "musl", target_env = "ohos")))] sendmsg(_, _, _)
        sendto(_, _, _, _, _, _)
    }

    // The macros of C that are functions here (tests/complete.rs runs the
    // others).
    const _: () = {
        let mut len = 0;
        while len < 100 {
            assert!(ours::CMSG_SPACE(len) == unsafe { theirs::CMSG_SPACE(len) });
            assert!(ours::CMSG_LEN(len) == unsafe { theirs::CMSG_LEN(len) });
            len += 1;
        }
    };
}
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use linux::FUNCTIONS;

#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
mod bsd {
    use super::*;

    constants! {
        EPIPE ENOENT F_SETFD FD_CLOEXEC EV_ADD EV_DELETE EV_ONESHOT EV_CLEAR EV_RECEIPT EV_ERROR
        EV_EOF NOTE_TRIGGER EVFILT_READ EVFILT_WRITE EVFILT_USER
        #[cfg(target_vendor = "apple")] SO_NOSIGPIPE
    }
    structs! {
        kevent { ident filter flags fflags data udata }
        sockaddr_in { sin_len }
        sockaddr_in6 { sin6_len }
    }
    functions! { "C" FUNCTIONS:
        socket(_, _, _) bind(_, _, _) fcntl(_, _, ...) kqueue() kevent(_, _, _, _, _, _)
    }
}
#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
pub use bsd::FUNCTIONS;

/// What tests and lab programs use.
#[cfg(any(
    all(target_os = "linux", not(target_env = "ohos")),
    target_os = "macos",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
mod lab {
    use super::{pointee, same, theirs};
    use wavey_rt_mio::os::libc::lab as ours;

    constants! {
        RUSAGE_SELF RLIMIT_NOFILE CLOCK_PROCESS_CPUTIME_ID CLOCK_THREAD_CPUTIME_ID MSG_DONTWAIT
        SO_REUSEADDR SIGUSR1 SIG_ERR EBADF ENOMEM EFAULT EINVAL EAGAIN ENOTSOCK EOPNOTSUPP
        ENETDOWN ECONNREFUSED EHOSTUNREACH
    }
    structs! {
        timeval { tv_sec tv_usec }
        #[cfg(not(all(target_arch = "x86_64", target_pointer_width = "32")))]
        rusage {
            ru_utime ru_stime ru_maxrss ru_ixrss ru_idrss ru_isrss ru_minflt ru_majflt ru_nswap
            ru_inblock ru_oublock ru_msgsnd ru_msgrcv ru_nsignals ru_nvcsw ru_nivcsw
        }
        rlimit { rlim_cur rlim_max }
    }
    // (On x32 the counters have 64 bits; that crate declares the low half and
    // padding.)
    #[cfg(all(target_arch = "x86_64", target_pointer_width = "32"))]
    structs! {
        rusage { ru_utime ru_stime } + {
            ru_maxrss ru_ixrss ru_idrss ru_isrss ru_minflt ru_majflt ru_nswap ru_inblock
            ru_oublock ru_msgsnd ru_msgrcv ru_nsignals ru_nvcsw ru_nivcsw
        }
    }
    functions! { "C" LAB:
        getrusage(_, _) getrlimit(_, _) setrlimit(_, _) send(_, _, _, _) nanosleep(_, _)
        signal(_, _) pthread_kill(_, _) pthread_self() recv(_, _, _, _) clock_gettime(_, _)
    }

    #[cfg(target_os = "linux")]
    constants! {
        RUSAGE_THREAD SOCK_RAW IPPROTO_ICMP IPPROTO_ICMPV6 SOL_IP IP_MTU IPV6_MTU
        MSG_ERRQUEUE SO_TIMESTAMPING SO_PREFER_BUSY_POLL
        SOF_TIMESTAMPING_TX_SOFTWARE SOF_TIMESTAMPING_SOFTWARE SOF_TIMESTAMPING_OPT_ID
        SOF_TIMESTAMPING_OPT_TSONLY TIOCOUTQ
        PR_SET_SECCOMP PR_SET_TIMERSLACK PR_GET_TIMERSLACK PR_SET_NO_NEW_PRIVS
        SECCOMP_MODE_FILTER SECCOMP_RET_ERRNO SECCOMP_RET_ALLOW CLONE_NEWNET _SC_PAGESIZE
        #[cfg(target_env = "gnu")] M_ARENA_MAX
        SYS_futex SYS_setsockopt
    }
    #[cfg(target_os = "linux")]
    structs! {
        sock_extended_err { ee_errno ee_origin ee_type ee_code ee_pad ee_info ee_data }
    }
    #[cfg(target_os = "linux")]
    functions! { "C" LAB_LINUX:
        recvmsg(_, _, _) ioctl(_, _, ...) prctl(_, ...)
        unshare(_) sysconf(_) mincore(_, _, _)
        #[cfg(target_env = "gnu")] mallopt(_, _)
    }

    #[cfg(target_os = "macos")]
    constants! { SIGUSR2 }
    #[cfg(target_os = "macos")]
    structs! {
        Dl_info { dli_fname dli_fbase dli_sname dli_saddr }
    }
    #[cfg(target_os = "macos")]
    functions! { "C" LAB_MACOS:
        task_threads(_, _, _) pthread_from_mach_thread_np(_) pthread_getname_np(_, _, _)
        backtrace(_, _) dladdr(_, _)
    }
}
#[cfg(any(
    all(target_os = "linux", not(target_env = "ohos")),
    target_os = "macos",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
pub use lab::LAB;
#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
pub use lab::LAB_LINUX;
#[cfg(target_os = "macos")]
pub use lab::LAB_MACOS;
