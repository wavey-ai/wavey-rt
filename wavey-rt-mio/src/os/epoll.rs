//! The poller of Linux and Android.

use super::{check, libc, whole_ms, Interest, Token};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub type Handle = OwnedFd;
pub type Ref<'a> = BorrowedFd<'a>;
pub type Raw = libc::epoll_event;
pub type List = Vec<Raw>;
/// (The kernel forgets a socket when it is closed.)
pub type Place = ();
pub fn keep((): Place) {}

pub fn create() -> io::Result<OwnedFd> {
    // SAFETY: no memory is passed; the call makes a descriptor, which
    // nothing else owns.
    unsafe {
        let fd = check(libc::epoll_create1(libc::EPOLL_CLOEXEC))?;
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

pub fn borrow(poll: &OwnedFd) -> BorrowedFd<'_> {
    poll.as_fd()
}

pub fn duplicate(poll: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    poll.try_clone_to_owned()
}

fn control(
    poll: BorrowedFd<'_>,
    op: std::ffi::c_int,
    socket: BorrowedFd<'_>,
    token: usize,
    interest: Interest,
) -> io::Result<()> {
    let mut events = libc::EPOLLET;
    if interest.is_readable() {
        events |= libc::EPOLLIN | libc::EPOLLRDHUP;
    }
    if interest.is_writable() {
        events |= libc::EPOLLOUT;
    }
    let mut event = libc::epoll_event {
        events: events as u32,
        u64: token as u64,
    };
    // SAFETY: `event` is live for the call and the kernel keeps no pointer
    // to it; both descriptors are open.
    check(unsafe { libc::epoll_ctl(poll.as_raw_fd(), op, socket.as_raw_fd(), &raw mut event) })?;
    Ok(())
}

pub fn add(
    poll: BorrowedFd<'_>,
    socket: BorrowedFd<'_>,
    token: usize,
    interest: Interest,
) -> io::Result<Place> {
    control(poll, libc::EPOLL_CTL_ADD, socket, token, interest)
}

pub fn change(
    poll: BorrowedFd<'_>,
    socket: BorrowedFd<'_>,
    token: usize,
    interest: Interest,
) -> io::Result<()> {
    control(poll, libc::EPOLL_CTL_MOD, socket, token, interest)
}

pub fn remove(poll: BorrowedFd<'_>, socket: BorrowedFd<'_>) -> io::Result<()> {
    control(poll, libc::EPOLL_CTL_DEL, socket, 0, Interest::READABLE)
}

/// How many events fit in. (What this cuts off a larger number leaves a
/// smaller one, or one that the kernel refuses.)
#[inline]
fn room(list: &List) -> std::ffi::c_int {
    list.capacity() as std::ffi::c_int
}

pub fn wait(poll: BorrowedFd<'_>, list: &mut List, timeout: Option<Duration>) -> io::Result<()> {
    list.clear();
    let (first, room) = (list.as_mut_ptr(), room(list));
    // SAFETY: the kernel writes as many events as there is room for at most,
    // and returns how many, all of them whole.
    unsafe {
        let n = libc::epoll_wait(poll.as_raw_fd(), first, room, whole_ms(timeout));
        list.set_len(check(n)? as usize);
    }
    Ok(())
}

/// True once `epoll_pwait2` turned out to be missing (kernel before 5.11) or
/// filtered (old container seccomp profiles answer EPERM).
#[cfg(target_os = "linux")]
static PWAIT2_MISSING: AtomicBool = AtomicBool::new(false);

/// [`wait`] with a timeout to the nanosecond, and the number of system calls:
/// one with `epoll_pwait2`. (Not on Android: its sandbox ends a process that
/// makes a system call it does not know.)
#[inline]
pub fn wait_exactly(
    poll: BorrowedFd<'_>,
    list: &mut List,
    timeout: Option<Duration>,
) -> (u32, io::Result<()>) {
    #[cfg(target_os = "linux")]
    if !PWAIT2_MISSING.load(Ordering::Relaxed) {
        let limit = timeout.map(|t| libc::KernelTimespec {
            tv_sec: t.as_secs().try_into().unwrap_or(i64::MAX),
            tv_nsec: t.subsec_nanos().into(),
        });
        let limit = limit.as_ref().map_or(ptr::null(), ptr::from_ref);
        let no_mask = ptr::null::<std::ffi::c_void>();
        // SAFETY: the kernel writes as many events as there is room for at
        // most, and returns how many, all of them whole. The timeout is null
        // or live, and laid out as the kernel's own (two 64-bit fields, also
        // where a C library's `timespec` is less).
        let n = unsafe {
            let (number, poll) = (libc::SYS_epoll_pwait2, poll.as_raw_fd());
            libc::syscall(
                number,
                poll,
                list.as_mut_ptr(),
                room(list),
                limit,
                no_mask,
                8usize,
            )
        };
        if n >= 0 {
            // SAFETY: that many were written.
            unsafe { list.set_len(n as usize) };
            return (1, Ok(()));
        }
        let error = io::Error::last_os_error();
        list.clear();
        match error.raw_os_error() {
            Some(libc::ENOSYS | libc::EPERM) => PWAIT2_MISSING.store(true, Ordering::Relaxed),
            _ => return (1, Err(error)),
        }
    }
    wait_in_two(poll, list, timeout)
}

/// [`wait_exactly`] without `epoll_pwait2`. `epoll_wait` counts in
/// milliseconds; but the epoll descriptor is itself readable when there are
/// events, so `ppoll` can wait for it, and then they are only collected.
#[cold]
pub fn wait_in_two(
    poll: BorrowedFd<'_>,
    list: &mut List,
    timeout: Option<Duration>,
) -> (u32, io::Result<()>) {
    match timeout {
        Some(t) if !t.subsec_nanos().is_multiple_of(1_000_000) => {
            list.clear();
            let mut fd = libc::pollfd {
                fd: poll.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let limit = timespec(t);
            // SAFETY: descriptor and timeout live through the call, and the
            // calling thread's signal mask stays as it is.
            let n = unsafe { libc::ppoll(&raw mut fd, 1, &raw const limit, ptr::null()) };
            match check(n) {
                Err(e) => (1, Err(e)),
                Ok(0) => (1, Ok(())),
                Ok(_) => (2, wait(poll, list, Some(Duration::ZERO))),
            }
        }
        whole => (1, wait(poll, list, whole)),
    }
}

fn timespec(t: Duration) -> libc::timespec {
    libc::timespec {
        tv_sec: t.as_secs().try_into().unwrap_or(libc::time_t::MAX),
        // (Under a thousand million: fits every `long`.)
        tv_nsec: t.subsec_nanos() as _,
    }
}

/// `epoll_event::events`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct What(u32);

impl What {
    #[inline]
    fn has(self, any: std::ffi::c_int) -> bool {
        self.0 & any as u32 != 0
    }
    #[inline]
    pub fn is_readable(self) -> bool {
        self.has(libc::EPOLLIN | libc::EPOLLPRI)
    }
    #[inline]
    pub fn is_writable(self) -> bool {
        self.has(libc::EPOLLOUT)
    }
    #[inline]
    pub fn is_error(self) -> bool {
        self.has(libc::EPOLLERR)
    }
    #[inline]
    pub fn is_read_closed(self) -> bool {
        self.has(libc::EPOLLHUP) || self.has(libc::EPOLLIN) && self.has(libc::EPOLLRDHUP)
    }
}

#[inline]
pub fn event(raw: &libc::epoll_event) -> (Token, What) {
    (Token(raw.u64 as usize), What(raw.events))
}

/// An `eventfd`. Each write is a new edge, so nobody has to read it.
#[derive(Debug)]
pub struct Waker(File);

impl Waker {
    pub fn new(poll: BorrowedFd<'_>, token: usize) -> io::Result<Self> {
        // SAFETY: no memory is passed; the call makes a descriptor, which
        // nothing else owns.
        let counter = unsafe {
            let fd = check(libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK))?;
            File::from_raw_fd(fd)
        };
        add(poll, counter.as_fd(), token, Interest::READABLE)?;
        Ok(Self(counter))
    }

    #[inline]
    pub fn wake(&self) -> io::Result<()> {
        // (All eight bytes or none.)
        let written = (&self.0).write(&1u64.to_ne_bytes());
        written.map_or_else(|e| self.wake_again(e), |_| Ok(()))
    }

    #[cold]
    fn wake_again(&self, error: io::Error) -> io::Result<()> {
        match error.kind() {
            // The counter is full, after 2^64 wakes: start it again.
            io::ErrorKind::WouldBlock => {
                let _ = (&self.0).read(&mut [0; 8]);
            }
            io::ErrorKind::Interrupted => {}
            _ => return Err(error),
        }
        self.wake()
    }
}
