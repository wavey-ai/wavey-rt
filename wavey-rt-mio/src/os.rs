//! The operating system, as far as this crate needs more of it than `std`
//! offers: a poller ([`Poll`], [`Registry`], [`Waker`]), UDP socket options
//! ([`udp`]) and the CPUs of a thread ([`thread`]).
//!
//! The declarations of the C library are in [`libc`], one file per platform.
//! The calls that take raw pointers stay behind the safe functions here,
//! except for the batched I/O of `batch` and `uring`, which fill in the
//! kernel's structs themselves.
//!
//! There are three pollers:
//!
//! * `epoll` on Linux and Android, `kqueue` on Apple's systems and the BSDs.
//!   Both report an event once, when it happens (edge-triggered): read a
//!   socket until it is empty, or the rest is not reported again.
//! * `scan` elsewhere (Windows, illumos, Solaris), on `WSAPoll` or
//!   `ppoll(2)`. It reports a socket for as long as it is readable
//!   (level-triggered), and each wait costs time in proportion to the number
//!   of sockets. A thread with nothing to do wakes up ten times a second
//!   inside its wait. Building with `--cfg wavey_rt_scan` selects it on any
//!   Unix, which is how it is tested (`scripts/portable_poller.sh`).
//!
//! Shared with `wavey-rt`, the tests and the lab programs. What applications
//! use of it is exported at the root of the crate; the rest is not part of
//! the public interface.

use std::io;
use std::net::UdpSocket;
use std::time::Duration;

pub mod libc;
pub mod thread;
pub mod udp;

/// For the poller on `poll(2)`.
macro_rules! cfg_scan {
    ($($item:item)*) => { $(
        #[cfg(any(
            wavey_rt_scan,
            not(any(
                target_os = "linux",
                target_os = "android",
                target_vendor = "apple",
                target_os = "freebsd",
                target_os = "dragonfly",
                target_os = "netbsd",
                target_os = "openbsd"
            ))
        ))]
        $item
    )* };
}
/// For the pollers that are a descriptor.
macro_rules! cfg_kernel {
    ($($item:item)*) => { $(
        #[cfg(not(any(
            wavey_rt_scan,
            not(any(
                target_os = "linux",
                target_os = "android",
                target_vendor = "apple",
                target_os = "freebsd",
                target_os = "dragonfly",
                target_os = "netbsd",
                target_os = "openbsd"
            ))
        )))]
        $item
    )* };
}

cfg_kernel! {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod epoll;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    use epoll as imp;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    mod kqueue;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    use kqueue as imp;
    /// (Compiled for the tests, which run both.)
    #[cfg(test)]
    #[allow(dead_code)]
    mod scan;
}
cfg_scan! {
    mod scan;
    use scan as imp;
}

#[cfg(unix)]
use std::os::fd::{AsFd as AsSource, BorrowedFd as Source};
#[cfg(windows)]
use std::os::windows::io::{AsSocket as AsSource, BorrowedSocket as Source};

#[cfg(unix)]
fn source<S: AsSource + ?Sized>(socket: &S) -> Source<'_> {
    socket.as_fd()
}
#[cfg(windows)]
fn source<S: AsSource + ?Sized>(socket: &S) -> Source<'_> {
    socket.as_socket()
}

/// A number of the caller's choice that comes back with the events of what
/// was registered under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Token(pub usize);

impl From<Token> for usize {
    fn from(token: Token) -> usize {
        token.0
    }
}

/// What to report about a socket: [`READABLE`](Self::READABLE),
/// [`WRITABLE`](Self::WRITABLE), or both (`READABLE | WRITABLE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Interest(u8);

impl Interest {
    pub const READABLE: Interest = Interest(1);
    pub const WRITABLE: Interest = Interest(2);

    /// Both. (`|` does the same, but not in a constant.)
    #[allow(clippy::should_implement_trait)]
    pub const fn add(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    pub const fn is_readable(self) -> bool {
        self.0 & 1 != 0
    }
    pub const fn is_writable(self) -> bool {
        self.0 & 2 != 0
    }
}

impl std::ops::BitOr for Interest {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        self.add(other)
    }
}

/// One thing a wait has to report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    token: Token,
    what: imp::What,
}

impl Event {
    #[inline]
    fn of(raw: &imp::Raw) -> Self {
        let (token, what) = imp::event(raw);
        Self { token, what }
    }

    /// The token of the socket or [`Waker`] this is about.
    #[inline]
    pub fn token(&self) -> Token {
        self.token
    }
    #[inline]
    pub fn is_readable(&self) -> bool {
        self.what.is_readable()
    }
    #[inline]
    pub fn is_writable(&self) -> bool {
        self.what.is_writable()
    }
    /// The socket has an error to report; the next call on it returns it.
    #[inline]
    pub fn is_error(&self) -> bool {
        self.what.is_error()
    }
    /// The other side will send nothing more (not on a UDP socket).
    #[inline]
    pub fn is_read_closed(&self) -> bool {
        self.what.is_read_closed()
    }
}

/// Room for the events of one wait, and those of the last.
pub struct Events(imp::List);

impl Events {
    /// `capacity` is the most events one wait reports; further ones are
    /// reported by the next.
    pub fn with_capacity(capacity: usize) -> Self {
        Self(imp::List::with_capacity(capacity.max(1)))
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Takes the event registered under `token` out; the others keep their
    /// order. False if there was none.
    #[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
    pub(crate) fn take(&mut self, token: Token) -> bool {
        let at = self.0.iter().position(|raw| imp::event(raw).0 == token);
        at.map(|at| self.0.remove(at)).is_some()
    }

    /// Waits like [`Poll::poll`], but to the nanosecond where the system can.
    /// Returns the number of system calls it took as well. After an error
    /// there are no events.
    #[inline]
    pub(crate) fn collect(
        &mut self,
        poll: PollRef<'_>,
        timeout: Option<Duration>,
    ) -> (u32, io::Result<()>) {
        imp::wait_exactly(poll, &mut self.0, timeout)
    }
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = Event> + '_ {
        self.0.iter().map(Event::of)
    }
}

impl<'a> IntoIterator for &'a Events {
    type Item = Event;
    type IntoIter = Iter<'a>;
    #[inline]
    fn into_iter(self) -> Iter<'a> {
        Iter(self.0.iter())
    }
}

/// [`Events::iter`] under a name, for `for event in &events`. (Not its type:
/// that would cost a loop over a [`Waiter`](crate::Waiter) an instruction.)
pub struct Iter<'a>(std::slice::Iter<'a, imp::Raw>);

impl Iterator for Iter<'_> {
    type Item = Event;
    #[inline]
    fn next(&mut self) -> Option<Event> {
        self.0.next().map(Event::of)
    }
    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// What sockets and wakers are registered with; belongs to a [`Poll`].
#[derive(Debug)]
pub struct Registry(imp::Handle);

impl Registry {
    /// Reports on `socket` from now on. The socket must be non-blocking, and
    /// registered with one poll at most once.
    ///
    /// It leaves the poll when it is closed. (On the systems without epoll
    /// and kqueue, [`deregister`](Self::deregister) it before that.)
    pub fn register(
        &self,
        socket: &impl AsSource,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        imp::add(imp::borrow(&self.0), source(socket), token.0, interest).map(imp::keep)
    }

    /// Changes what is reported on a registered socket. What is already the
    /// case is reported anew.
    pub fn reregister(
        &self,
        socket: &impl AsSource,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        imp::change(imp::borrow(&self.0), source(socket), token.0, interest)
    }

    /// Reports nothing on `socket` any more.
    pub fn deregister(&self, socket: &impl AsSource) -> io::Result<()> {
        imp::remove(imp::borrow(&self.0), source(socket))
    }

    /// A second handle to the same poll.
    pub fn try_clone(&self) -> io::Result<Self> {
        imp::duplicate(imp::borrow(&self.0)).map(Self)
    }
}

/// Waits for sockets and [`Waker`]s, on the thread that has it.
///
/// ```
/// # use std::time::Duration;
/// # use wavey_rt_mio::{Events, Interest, Poll, Token};
/// # fn main() -> std::io::Result<()> {
/// let socket = std::net::UdpSocket::bind("127.0.0.1:0")?;
/// socket.set_nonblocking(true)?;
/// let mut poll = Poll::new()?;
/// poll.registry().register(&socket, Token(7), Interest::READABLE)?;
///
/// socket.send_to(b"hello", socket.local_addr()?)?;
/// let mut events = Events::with_capacity(8);
/// poll.poll(&mut events, Some(Duration::from_secs(5)))?;
/// for event in &events {
///     assert_eq!(event.token(), Token(7));
/// }
/// # assert_eq!(events.iter().count(), 1);
/// # Ok(()) }
/// ```
#[derive(Debug)]
pub struct Poll {
    registry: Registry,
}

impl Poll {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            registry: Registry(imp::create()?),
        })
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Waits until there is something to report or `timeout` has passed
    /// (`None`: no limit). Fails with [`io::ErrorKind::Interrupted`] when a
    /// signal ended the wait.
    ///
    /// The timeout is rounded up to a millisecond on Linux:
    /// [`poll_deadline`](crate::poll_deadline) and
    /// [`Waiter`](crate::Waiter) are exact.
    pub fn poll(&mut self, events: &mut Events, timeout: Option<Duration>) -> io::Result<()> {
        imp::wait(imp::borrow(&self.registry.0), &mut events.0, timeout)
    }
}

/// What an [`Engine`](crate::Engine) can join and a
/// [`Waiter`](crate::Waiter) can wait on: a [`Poll`] or its [`Registry`].
///
/// On Linux, Android, Apple's systems and the BSDs it is also anything else
/// that lends an `epoll` or `kqueue` descriptor (`AsFd`), so an engine can live
/// in an event loop this crate knows nothing about: a `&mio::Registry` for
/// one, from `mio` 1.2 on. The events there carry the token as their user data,
/// and are edge-triggered.
///
/// On Windows, illumos and Solaris there is no such descriptor. There an
/// engine can wait by itself on a thread of its own
/// ([`Engine::open`](crate::Engine::open)), next to another crate's loop.
#[diagnostic::on_unimplemented(
    message = "an engine cannot wait in a `{Self}` on this system",
    label = "neither this crate's `Poll` or `Registry` nor, where the system has them, \
             something that lends an `epoll` or `kqueue` descriptor (`AsFd`)",
    note = "`mio::Registry` lends one from mio 1.2 on, but not on Windows, illumos and Solaris"
)]
pub trait AsPoll {
    #[doc(hidden)]
    fn handle(&self) -> PollRef<'_>;
}

/// What [`AsPoll`] lends: a descriptor, or this crate's own list.
#[doc(hidden)]
pub type PollRef<'a> = imp::Ref<'a>;

cfg_kernel! {
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};

    impl<T: AsFd + ?Sized> AsPoll for T {
        fn handle(&self) -> PollRef<'_> {
            self.as_fd()
        }
    }
    impl AsFd for Registry {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.0.as_fd()
        }
    }
    impl AsRawFd for Registry {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }
    impl AsFd for Poll {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.registry.as_fd()
        }
    }
    impl AsRawFd for Poll {
        fn as_raw_fd(&self) -> RawFd {
            self.registry.as_raw_fd()
        }
    }
}
cfg_scan! {
    impl AsPoll for Registry {
        fn handle(&self) -> PollRef<'_> {
            imp::borrow(&self.0)
        }
    }
    impl AsPoll for Poll {
        fn handle(&self) -> PollRef<'_> {
            self.registry.handle()
        }
    }
    impl<T: AsPoll + ?Sized> AsPoll for &T {
        fn handle(&self) -> PollRef<'_> {
            (**self).handle()
        }
    }
    impl<T: AsPoll + ?Sized> AsPoll for &mut T {
        fn handle(&self) -> PollRef<'_> {
            (**self).handle()
        }
    }
}

/// Has `poll` report when `fd` becomes readable (a timer, for one).
#[cfg(all(target_os = "linux", target_pointer_width = "64", not(wavey_rt_scan)))]
pub(crate) fn watch(poll: PollRef<'_>, fd: &std::os::fd::OwnedFd, token: Token) -> io::Result<()> {
    imp::add(poll, fd.as_fd(), token.0, Interest::READABLE)
}

/// A socket's membership of a poll, which ends with this value. Drop it
/// before the socket is closed.
pub(crate) struct Member {
    poll: imp::Handle,
    #[allow(dead_code)]
    place: imp::Place,
}

impl Member {
    pub(crate) fn join(
        poll: PollRef<'_>,
        socket: &UdpSocket,
        token: Token,
        interest: Interest,
    ) -> io::Result<Self> {
        #[allow(clippy::let_unit_value)]
        let place = imp::add(poll, source(socket), token.0, interest)?;
        Ok(Self {
            poll: imp::duplicate(poll)?,
            place,
        })
    }

    /// Ends the membership of a socket that stays open. (Only the portable
    /// poller forgets it when `self` is dropped.)
    pub(crate) fn leave(self, socket: &UdpSocket) {
        // (Nothing to be done about a failure: then it was not a member.)
        let _ = imp::remove(imp::borrow(&self.poll), source(socket));
    }

    /// As [`Registry::reregister`]. (A call of its own: inlined, it costs the
    /// passes that do not need it.)
    #[inline(never)]
    pub(crate) fn reregister(
        &self,
        socket: &UdpSocket,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        imp::change(imp::borrow(&self.poll), source(socket), token.0, interest)
    }
}

/// Ends the wait of a [`Poll`] from another thread.
///
/// Keep it alive for as long as it is to have an effect: a wake whose
/// `Waker` is dropped before the poll reports it is lost.
#[derive(Debug)]
pub struct Waker(imp::Waker);

impl Waker {
    /// A waker whose event is reported as readable, under `token`.
    pub fn new(registry: &Registry, token: Token) -> io::Result<Self> {
        imp::Waker::new(imp::borrow(&registry.0), token.0).map(Self)
    }

    /// Ends the poll's current wait, or its next one if it is not waiting.
    /// Wakes that come before the poll has reported the first are reported
    /// together. What was written before the call is visible to the thread
    /// that gets the event.
    #[inline]
    pub fn wake(&self) -> io::Result<()> {
        self.0.wake()
    }
}

/// The result of a C function that returns a negative number (on Windows,
/// `SOCKET_ERROR`) for an error.
#[inline]
fn check(rc: std::ffi::c_int) -> io::Result<std::ffi::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// A timeout in whole milliseconds, rounded up (0 only for zero), -1 for
/// none. (`kevent` takes a `timespec`.)
#[allow(dead_code)]
fn whole_ms(timeout: Option<Duration>) -> std::ffi::c_int {
    timeout.map_or(-1, |t| {
        t.as_nanos()
            .div_ceil(1_000_000)
            .try_into()
            .unwrap_or(std::ffi::c_int::MAX)
    })
}

#[cfg(test)]
mod tests;
