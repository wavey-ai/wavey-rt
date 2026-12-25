//! The poller of Apple's systems and the BSDs.

use super::{check, libc, Interest, Token};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr;
use std::time::Duration;

pub type Handle = OwnedFd;
pub type Ref<'a> = BorrowedFd<'a>;
pub type Raw = libc::kevent;
pub type List = Vec<Raw>;
/// (The kernel forgets a socket when it is closed.)
pub type Place = ();
pub fn keep((): Place) {}

pub fn create() -> io::Result<OwnedFd> {
    // SAFETY: no memory is passed; the call makes a descriptor, which
    // nothing else owns.
    unsafe {
        let queue = OwnedFd::from_raw_fd(check(libc::kqueue())?);
        check(libc::fcntl(
            queue.as_raw_fd(),
            libc::F_SETFD,
            libc::FD_CLOEXEC,
        ))?;
        Ok(queue)
    }
}

pub fn borrow(poll: &OwnedFd) -> BorrowedFd<'_> {
    poll.as_fd()
}

pub fn duplicate(poll: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    poll.try_clone_to_owned()
}

fn note(
    ident: usize,
    filter: libc::ev_filter_t,
    flags: libc::ev_flags_t,
    token: usize,
) -> libc::kevent {
    libc::kevent {
        ident,
        filter,
        flags,
        udata: token,
        // SAFETY: integers, for which zero is a value.
        ..unsafe { std::mem::zeroed() }
    }
}

/// Makes the changes to the queue; errors in `ignore` are as good as none.
fn apply(poll: BorrowedFd<'_>, changes: &mut [libc::kevent], ignore: &[i32]) -> io::Result<()> {
    let n = changes.len() as libc::kevent_count_t;
    let list = changes.as_mut_ptr();
    // SAFETY: the list has `n` entries, which the call may read and then
    // write (`EV_RECEIPT`: one answer for each).
    let rc = check(unsafe { libc::kevent(poll.as_raw_fd(), list, n, list, n, ptr::null()) });
    match rc {
        // A signal came when the changes had been made.
        Err(e) if e.raw_os_error() != Some(libc::EINTR) => return Err(e),
        _ => {}
    }
    for answer in changes {
        let errno = answer.data as i32;
        if answer.flags & libc::EV_ERROR != 0 && errno != 0 && !ignore.contains(&errno) {
            return Err(io::Error::from_raw_os_error(errno));
        }
    }
    Ok(())
}

/// `EV_CLEAR`: an event is reported once, when it happens.
const EDGE: libc::ev_flags_t = libc::EV_CLEAR | libc::EV_RECEIPT;

fn fd(socket: BorrowedFd<'_>) -> usize {
    socket.as_raw_fd() as usize
}

pub fn add(
    poll: BorrowedFd<'_>,
    socket: BorrowedFd<'_>,
    token: usize,
    interest: Interest,
) -> io::Result<Place> {
    let one = |filter| note(fd(socket), filter, EDGE | libc::EV_ADD, token);
    let mut both = [one(libc::EVFILT_WRITE), one(libc::EVFILT_READ)];
    let changes = match (interest.is_writable(), interest.is_readable()) {
        (true, true) => &mut both[..],
        (true, false) => &mut both[..1],
        _ => &mut both[1..],
    };
    // (EPIPE: old versions of macOS say so of a pipe whose other end is
    // gone, and report on it all the same.)
    apply(poll, changes, &[libc::EPIPE])
}

pub fn change(
    poll: BorrowedFd<'_>,
    socket: BorrowedFd<'_>,
    token: usize,
    interest: Interest,
) -> io::Result<()> {
    let one = |filter, wanted| {
        let op = if wanted {
            libc::EV_ADD
        } else {
            libc::EV_DELETE
        };
        note(fd(socket), filter, EDGE | op, token)
    };
    let mut changes = [
        one(libc::EVFILT_WRITE, interest.is_writable()),
        one(libc::EVFILT_READ, interest.is_readable()),
    ];
    // (ENOENT: what is to go was not there.)
    apply(poll, &mut changes, &[libc::ENOENT, libc::EPIPE])
}

pub fn remove(poll: BorrowedFd<'_>, socket: BorrowedFd<'_>) -> io::Result<()> {
    let gone = |filter| note(fd(socket), filter, libc::EV_DELETE | libc::EV_RECEIPT, 0);
    let mut changes = [gone(libc::EVFILT_WRITE), gone(libc::EVFILT_READ)];
    apply(poll, &mut changes, &[libc::ENOENT])
}

pub fn wait(poll: BorrowedFd<'_>, list: &mut List, timeout: Option<Duration>) -> io::Result<()> {
    list.clear();
    let timeout = timeout.map(|t| libc::timespec {
        // (The kernel refuses more, three years.)
        tv_sec: t.as_secs().min(100_000_000) as _,
        // (Under a thousand million: fits every `long`.)
        tv_nsec: t.subsec_nanos() as _,
    });
    let limit = timeout.as_ref().map_or(ptr::null(), ptr::from_ref);
    let room = list
        .capacity()
        .try_into()
        .unwrap_or(libc::kevent_count_t::MAX);
    // SAFETY: the list has room for `room` events; the kernel writes that
    // many at most and returns how many, all of them whole. The timeout is
    // null or live.
    unsafe {
        let n = libc::kevent(
            poll.as_raw_fd(),
            ptr::null(),
            0,
            list.as_mut_ptr(),
            room,
            limit,
        );
        list.set_len(check(n)? as usize);
    }
    Ok(())
}

/// [`wait`] is as exact as the system allows. (The number is that of the
/// system calls, usually.)
#[inline]
pub fn wait_exactly(
    poll: Ref<'_>,
    list: &mut List,
    timeout: Option<Duration>,
) -> (u32, io::Result<()>) {
    (1, wait(poll, list, timeout))
}

/// What a `kevent` says. A waker's counts as readable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct What {
    readable: bool,
    writable: bool,
    error: bool,
    eof: bool,
}

impl What {
    #[inline]
    pub fn is_readable(self) -> bool {
        self.readable
    }
    #[inline]
    pub fn is_writable(self) -> bool {
        self.writable
    }
    #[inline]
    pub fn is_error(self) -> bool {
        self.error
    }
    #[inline]
    pub fn is_read_closed(self) -> bool {
        self.readable && self.eof
    }
}

#[inline]
pub fn event(raw: &libc::kevent) -> (Token, What) {
    // (Copies: the struct is packed on some systems.)
    let (filter, flags, fflags) = (raw.filter, raw.flags, raw.fflags);
    let eof = flags & libc::EV_EOF != 0;
    let what = What {
        readable: filter == libc::EVFILT_READ || filter == libc::EVFILT_USER,
        writable: filter == libc::EVFILT_WRITE,
        error: flags & libc::EV_ERROR != 0 || (eof && fflags != 0),
        eof,
    };
    (Token(raw.udata), what)
}

/// An event of the queue's own (`EVFILT_USER`), under its token.
#[derive(Debug)]
pub struct Waker {
    poll: OwnedFd,
    token: usize,
}

impl Waker {
    pub fn new(poll: BorrowedFd<'_>, token: usize) -> io::Result<Self> {
        let event = note(token, libc::EVFILT_USER, EDGE | libc::EV_ADD, token);
        apply(poll, &mut [event], &[])?;
        Ok(Self {
            poll: duplicate(poll)?,
            token,
        })
    }

    pub fn wake(&self) -> io::Result<()> {
        let mut event = note(self.token, libc::EVFILT_USER, 0, self.token);
        event.fflags = libc::NOTE_TRIGGER;
        let queue = self.poll.as_raw_fd();
        // SAFETY: one change, live for the call; no room for events is
        // offered, so none is written (an error comes back as the result).
        check(unsafe {
            libc::kevent(queue, &raw const event, 1, ptr::null_mut(), 0, ptr::null())
        })?;
        Ok(())
    }
}
