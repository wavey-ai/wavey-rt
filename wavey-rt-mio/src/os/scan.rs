//! The poller of the systems that have neither epoll nor kqueue, on
//! `poll(2)` or Windows' `WSAPoll`.
//!
//! The list of sockets lives on this side and is handed to the kernel with
//! each wait. Two consequences: events are level-triggered, and a socket has
//! to leave the list before it is closed ([`Place`] sees to that for an
//! engine's).
//!
//! [`Bell`] is what ends a wait from another thread: a UDP socket on the
//! loopback interface that sends to itself, which needs nothing but `std` on
//! any system.

use super::{libc, Interest, Source, Token};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

#[cfg(unix)]
mod sys {
    use super::{libc, Duration, Source};
    use std::os::fd::AsRawFd;

    pub type Raw = std::ffi::c_int;
    pub use libc::pollfd as Entry;

    pub fn raw(socket: Source<'_>) -> Raw {
        socket.as_raw_fd()
    }
    /// To the nanosecond where there is `ppoll`.
    pub fn poll(list: &mut [Entry], timeout: Option<Duration>) -> std::ffi::c_int {
        let (first, count) = (list.as_mut_ptr(), list.len() as libc::nfds_t);
        #[cfg(any(
            target_os = "linux",
            target_os = "android",
            target_os = "illumos",
            target_os = "solaris"
        ))]
        {
            let limit = timeout.map(|t| libc::timespec {
                tv_sec: t.as_secs().try_into().unwrap_or(libc::time_t::MAX),
                // (Under a thousand million: fits every `long`.)
                tv_nsec: t.subsec_nanos() as _,
            });
            let limit = limit.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
            // SAFETY: the list is live and as long as said, the timeout live
            // or null, and the thread's signal mask stays as it is. The
            // kernel answers for a descriptor that is not open (`POLLNVAL`).
            unsafe { libc::ppoll(first, count, limit, std::ptr::null()) }
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "illumos",
            target_os = "solaris"
        )))]
        // SAFETY: as above.
        unsafe {
            libc::poll(first, count, crate::os::whole_ms(timeout))
        }
    }
}
#[cfg(windows)]
mod sys {
    use super::{libc, Duration, Source};
    use std::os::windows::io::AsRawSocket;

    pub type Raw = libc::SOCKET;
    pub use libc::WSAPOLLFD as Entry;

    pub fn raw(socket: Source<'_>) -> Raw {
        socket.as_raw_socket() as Raw
    }
    pub fn poll(list: &mut [Entry], timeout: Option<Duration>) -> std::ffi::c_int {
        let limit = crate::os::whole_ms(timeout);
        // SAFETY: the list is live and as long as said. The system answers
        // for a socket that is not open (`POLLNVAL`).
        unsafe { libc::WSAPoll(list.as_mut_ptr(), list.len() as u32, limit) }
    }
}
use sys::Entry;

pub type Handle = Arc<Shared>;
pub type Ref<'a> = &'a Arc<Shared>;

#[derive(Debug)]
pub struct Shared {
    members: Mutex<Members>,
    /// Counts the changes to `members`, for a wait that copied them before.
    version: AtomicU64,
    /// A wait may be in progress: a change has to ring.
    waiting: AtomicBool,
    bell: Bell,
}

#[derive(Debug, Default)]
struct Members {
    sockets: Vec<Member>,
    wakers: Vec<(Token, Weak<AtomicBool>)>,
    next: u64,
}

#[derive(Clone, Copy, Debug)]
struct Member {
    /// Names the registration: a later socket can have the same descriptor.
    id: u64,
    socket: sys::Raw,
    token: Token,
    interest: Interest,
}

impl Shared {
    /// (Nothing panics with the lock held but for want of memory.)
    fn members(&self) -> MutexGuard<'_, Members> {
        self.members.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets a wait in progress see what has changed.
    fn changed(&self) {
        // Either this sees that somebody waits, or the wait that begins
        // sees the new version (`wait` does the two in the other order).
        self.version.fetch_add(1, Ordering::SeqCst);
        if self.waiting.load(Ordering::SeqCst) {
            let _ = self.bell.ring();
        }
    }
}

/// Rung by any thread, heard by the one that waits.
#[derive(Debug)]
struct Bell {
    /// Connected to itself: the system takes no datagram from elsewhere.
    socket: UdpSocket,
    /// It was rung, and the wait that will hear it is not over. Later rings
    /// have nothing to add.
    rung: AtomicBool,
}

impl Bell {
    fn new() -> io::Result<Self> {
        let socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        socket.connect(socket.local_addr()?)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            rung: AtomicBool::new(false),
        })
    }

    fn ring(&self) -> io::Result<()> {
        if self.rung.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        loop {
            match self.socket.send(&[1]) {
                Ok(_) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.rung.store(false, Ordering::Release);
                    return Err(e);
                }
            }
        }
    }

    /// Makes it ready to be rung again. What was done before a ring that
    /// found it rung is visible after this.
    fn reset(&self) {
        while self.socket.recv(&mut [0; 8]).is_ok() {}
        self.rung.swap(false, Ordering::AcqRel);
        // A ring that came between the two lines has sent nothing: whoever
        // calls this looks at the wakers and the version afterwards.
    }
}

pub fn create() -> io::Result<Handle> {
    Ok(Arc::new(Shared {
        members: Mutex::default(),
        version: AtomicU64::new(0),
        waiting: AtomicBool::new(false),
        bell: Bell::new()?,
    }))
}

pub fn borrow(poll: &Handle) -> Ref<'_> {
    poll
}

pub fn duplicate(poll: Ref<'_>) -> io::Result<Handle> {
    Ok(Arc::clone(poll))
}

/// A registration, which ends when this is dropped.
#[derive(Debug)]
pub struct Place {
    poll: Weak<Shared>,
    id: u64,
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(poll) = self.poll.upgrade() {
            poll.members().sockets.retain(|m| m.id != self.id);
            poll.changed();
        }
    }
}

/// The registration goes on until [`remove`].
pub fn keep(mut place: Place) {
    place.poll = Weak::new();
}

pub fn add(
    poll: Ref<'_>,
    socket: Source<'_>,
    token: usize,
    interest: Interest,
) -> io::Result<Place> {
    let socket = sys::raw(socket);
    let mut members = poll.members();
    if members.sockets.iter().any(|m| m.socket == socket) {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let id = members.next;
    members.next += 1;
    members.sockets.push(Member {
        id,
        socket,
        token: Token(token),
        interest,
    });
    drop(members);
    poll.changed();
    Ok(Place {
        poll: Arc::downgrade(poll),
        id,
    })
}

pub fn change(
    poll: Ref<'_>,
    socket: Source<'_>,
    token: usize,
    interest: Interest,
) -> io::Result<()> {
    let socket = sys::raw(socket);
    let mut members = poll.members();
    let Some(member) = members.sockets.iter_mut().find(|m| m.socket == socket) else {
        return Err(io::ErrorKind::NotFound.into());
    };
    member.token = Token(token);
    member.interest = interest;
    drop(members);
    poll.changed();
    Ok(())
}

pub fn remove(poll: Ref<'_>, socket: Source<'_>) -> io::Result<()> {
    let socket = sys::raw(socket);
    let mut members = poll.members();
    let before = members.sockets.len();
    members.sockets.retain(|m| m.socket != socket);
    let gone = members.sockets.len() < before;
    drop(members);
    poll.changed();
    if gone {
        Ok(())
    } else {
        Err(io::ErrorKind::NotFound.into())
    }
}

/// The events of the last wait, and the lists of it.
pub struct List {
    events: Vec<(Token, What)>,
    room: usize,
    /// The bell first, then the sockets of `members`, as of `version`.
    entries: Vec<Entry>,
    members: Vec<Member>,
    version: Option<(Weak<Shared>, u64)>,
    /// Where the last wait stopped for want of room.
    from: usize,
}

impl List {
    pub fn with_capacity(room: usize) -> Self {
        Self {
            events: Vec::with_capacity(room),
            room,
            entries: Vec::new(),
            members: Vec::new(),
            version: None,
            from: 0,
        }
    }
    pub fn len(&self) -> usize {
        self.events.len()
    }
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
    pub fn clear(&mut self) {
        self.events.clear();
    }
    pub fn iter(&self) -> std::slice::Iter<'_, (Token, What)> {
        self.events.iter()
    }

    /// Copies the sockets of `poll`, if they are others than the last time.
    fn follow(&mut self, poll: Ref<'_>) {
        let now = poll.version.load(Ordering::SeqCst);
        if let Some((of, version)) = &self.version {
            if *version == now && std::ptr::eq(of.as_ptr(), Arc::as_ptr(poll)) {
                return;
            }
        }
        let members = poll.members();
        self.members.clone_from(&members.sockets);
        self.version = Some((Arc::downgrade(poll), now));
        drop(members);
        self.entries.clear();
        self.entries.push(Entry {
            fd: sys::raw(super::source(&poll.bell.socket)),
            events: libc::POLLIN,
            revents: 0,
        });
        self.entries.extend(self.members.iter().map(|m| Entry {
            fd: m.socket,
            events: if m.interest.is_readable() {
                libc::POLLIN
            } else {
                0
            } | if m.interest.is_writable() {
                libc::POLLOUT
            } else {
                0
            },
            revents: 0,
        }));
    }

    /// Lists what `poll` has to report. True if there is something. The
    /// wakers come first (if the bell rang): a wake must not wait for sockets
    /// that are always readable.
    fn gather(&mut self, poll: Ref<'_>, rung: bool) -> bool {
        if rung {
            self.gather_wakers(poll);
        }
        let count = self.members.len();
        let mut closed = Vec::new();
        for k in 0..count {
            let i = (self.from + k) % count;
            let got = self.entries[i + 1].revents;
            if got & libc::POLLNVAL != 0 {
                closed.push(self.members[i].id);
            } else if got != 0 {
                if self.events.len() == self.room {
                    self.from = i;
                    break;
                }
                self.events.push((self.members[i].token, What(got)));
            }
        }
        if !closed.is_empty() {
            // Closed without having left: forget it, as other systems do.
            poll.members().sockets.retain(|m| !closed.contains(&m.id));
            poll.version.fetch_add(1, Ordering::SeqCst);
        }
        !self.events.is_empty()
    }

    fn gather_wakers(&mut self, poll: Ref<'_>) {
        let mut left_over = false;
        poll.members().wakers.retain(|(token, fired)| {
            let Some(fired) = fired.upgrade() else {
                return false;
            };
            if self.events.len() == self.room {
                left_over |= fired.load(Ordering::Relaxed);
            } else if fired.swap(false, Ordering::AcqRel) {
                self.events.push((*token, What(libc::POLLIN)));
            }
            true
        });
        if left_over {
            let _ = poll.bell.ring();
        }
    }
}

pub fn wait(poll: Ref<'_>, list: &mut List, timeout: Option<Duration>) -> io::Result<()> {
    list.events.clear();
    poll.waiting.store(true, Ordering::SeqCst);
    let result = wait_for_event(poll, list, timeout);
    poll.waiting.store(false, Ordering::Relaxed);
    result
}

fn wait_for_event(poll: Ref<'_>, list: &mut List, timeout: Option<Duration>) -> io::Result<()> {
    let end = timeout.and_then(|t| Instant::now().checked_add(t));
    let mut left = timeout;
    loop {
        list.follow(poll);
        // Rung already: do not count on its datagram.
        let early = poll.bell.rung.load(Ordering::Acquire);
        let limit = if early { Some(Duration::ZERO) } else { left };
        if sys::poll(&mut list.entries, limit) < 0 {
            return Err(io::Error::last_os_error());
        }
        let rung = early || list.entries[0].revents != 0;
        if rung {
            poll.bell.reset();
        }
        if list.gather(poll, rung) || !rung {
            return Ok(());
        }
        // The sockets are others now: wait on for the rest of the time.
        left = end
            .map(|end| end.saturating_duration_since(Instant::now()))
            .or(left);
    }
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

/// `pollfd::revents`. (A waker's is `POLLIN`.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct What(i16);

impl What {
    pub fn is_readable(self) -> bool {
        self.0 & libc::POLLIN != 0
    }
    pub fn is_writable(self) -> bool {
        self.0 & libc::POLLOUT != 0
    }
    pub fn is_error(self) -> bool {
        self.0 & libc::POLLERR != 0
    }
    pub fn is_read_closed(self) -> bool {
        self.0 & libc::POLLHUP != 0
    }
}

pub fn event(event: &(Token, What)) -> (Token, What) {
    *event
}

#[derive(Debug)]
pub struct Waker {
    fired: Arc<AtomicBool>,
    poll: Handle,
}

impl Waker {
    pub fn new(poll: Ref<'_>, token: usize) -> io::Result<Self> {
        let fired = Arc::new(AtomicBool::new(false));
        poll.members()
            .wakers
            .push((Token(token), Arc::downgrade(&fired)));
        Ok(Self {
            fired,
            poll: Arc::clone(poll),
        })
    }

    pub fn wake(&self) -> io::Result<()> {
        self.fired.store(true, Ordering::Release);
        self.poll.bell.ring()
    }
}
