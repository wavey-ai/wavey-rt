//! UDP sockets: making one with options set before it is bound, and the
//! options `std` has no call for.

use super::libc;
use std::ffi::c_int;
use std::io;
use std::net::{SocketAddr, UdpSocket};

/// A non-blocking UDP socket bound to `addr`. `prepare` can set options that
/// have to be in place by then ([`share_port`]).
///
/// On systems without any such option (Windows, illumos, Solaris) the socket
/// is bound already when `prepare` gets it.
pub fn bind(addr: SocketAddr, prepare: impl FnOnce(&UdpSocket)) -> io::Result<UdpSocket> {
    imp::bind(addr, prepare)
}

/// Reads an option whose value is an `int`.
pub fn option(socket: &UdpSocket, level: c_int, name: c_int) -> io::Result<c_int> {
    imp::option(socket, level, name)
}

/// Sets an option whose value is an `int`.
pub fn set_option(socket: &UdpSocket, level: c_int, name: c_int, value: c_int) -> io::Result<()> {
    imp::set_option(socket, level, name, value)
}

/// Which of a socket's two buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Buffer {
    Receive,
    Send,
}

impl Buffer {
    fn name(self) -> c_int {
        match self {
            Buffer::Receive => libc::SO_RCVBUF,
            Buffer::Send => libc::SO_SNDBUF,
        }
    }
}

/// The size of a buffer as the system reports it (Linux: twice the usable
/// size).
pub fn buffer_size(socket: &UdpSocket, which: Buffer) -> io::Result<usize> {
    let bytes = option(socket, libc::SOL_SOCKET, which.name())?;
    Ok(bytes.try_into().unwrap_or(0))
}

/// Asks for a buffer of `bytes`. What the system made of it is for
/// [`buffer_size`] to tell.
pub fn set_buffer_size(socket: &UdpSocket, which: Buffer, bytes: usize) -> io::Result<()> {
    let bytes = bytes.try_into().unwrap_or(c_int::MAX);
    set_option(socket, libc::SOL_SOCKET, which.name(), bytes)
}

/// Lets several sockets be bound to one port (`SO_REUSEPORT`); before the
/// socket is bound. `Unsupported` where there is no such option.
pub fn share_port(socket: &UdpSocket) -> io::Result<()> {
    #[cfg(not(any(windows, target_os = "illumos", target_os = "solaris")))]
    return set_option(socket, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1);
    #[cfg(any(windows, target_os = "illumos", target_os = "solaris"))]
    {
        let _ = socket;
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// The option with the TOS byte (IPv4) or traffic class (IPv6) of outgoing
/// datagrams, where there is one.
fn tos_option(v4: bool) -> Option<(c_int, c_int)> {
    if v4 {
        return Some((libc::IPPROTO_IP, libc::IP_TOS));
    }
    #[cfg(unix)]
    return Some((libc::IPPROTO_IPV6, libc::IPV6_TCLASS));
    #[cfg(not(unix))]
    None
}

/// The TOS byte or traffic class of a socket for IPv4 or IPv6.
pub fn tos(socket: &UdpSocket, v4: bool) -> io::Result<u8> {
    let (level, name) = tos_option(v4).ok_or(io::ErrorKind::Unsupported)?;
    Ok(option(socket, level, name)? as u8)
}

pub fn set_tos(socket: &UdpSocket, v4: bool, tos: u8) -> io::Result<()> {
    let (level, name) = tos_option(v4).ok_or(io::ErrorKind::Unsupported)?;
    set_option(socket, level, name, tos.into())
}

const INT: usize = size_of::<c_int>();

#[cfg(unix)]
mod imp {
    use super::{c_int, io, libc, UdpSocket, INT};
    use crate::os::check;
    use std::os::fd::AsRawFd;

    pub fn option(socket: &UdpSocket, level: c_int, name: c_int) -> io::Result<c_int> {
        let (mut value, mut len) = (0, INT as libc::socklen_t);
        // SAFETY: `value` and `len` are live, and `len` is `value`'s size.
        check(unsafe {
            let out = (&raw mut value).cast();
            libc::getsockopt(socket.as_raw_fd(), level, name, out, &raw mut len)
        })?;
        Ok(value)
    }

    pub fn set_option(
        socket: &UdpSocket,
        level: c_int,
        name: c_int,
        value: c_int,
    ) -> io::Result<()> {
        // SAFETY: the value is a live `c_int` of the length passed.
        check(unsafe {
            let value = (&raw const value).cast();
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                name,
                value,
                INT as libc::socklen_t,
            )
        })?;
        Ok(())
    }

    #[cfg(any(target_os = "illumos", target_os = "solaris"))]
    pub(super) use super::bind_first as bind;

    #[cfg(not(any(target_os = "illumos", target_os = "solaris")))]
    pub fn bind(
        addr: std::net::SocketAddr,
        prepare: impl FnOnce(&UdpSocket),
    ) -> io::Result<UdpSocket> {
        use std::os::fd::{FromRawFd, OwnedFd};

        let family = if addr.is_ipv4() {
            libc::AF_INET
        } else {
            libc::AF_INET6
        };
        #[cfg(not(target_vendor = "apple"))]
        let kind = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC;
        #[cfg(target_vendor = "apple")]
        let kind = libc::SOCK_DGRAM;
        // SAFETY: no memory is passed; the call makes a descriptor, which
        // nothing else owns.
        let fd = unsafe {
            let fd = check(libc::socket(family, kind, libc::IPPROTO_UDP))?;
            OwnedFd::from_raw_fd(fd)
        };
        let socket = UdpSocket::from(fd);
        #[cfg(target_vendor = "apple")]
        {
            // SAFETY: the command takes an integer, and no memory.
            check(unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
            set_option(&socket, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, 1)?;
        }
        socket.set_nonblocking(true)?;
        prepare(&socket);
        bind_to(&socket, addr)?;
        Ok(socket)
    }

    #[cfg(not(any(target_os = "illumos", target_os = "solaris")))]
    fn bind_to(socket: &UdpSocket, addr: std::net::SocketAddr) -> io::Result<()> {
        let fd = socket.as_raw_fd();
        // SAFETY (both calls): the address is live and of the length passed.
        let rc = match addr {
            std::net::SocketAddr::V4(addr) => {
                let name = libc::sockaddr_in::from(addr);
                unsafe { libc::bind(fd, (&raw const name).cast(), size_of_val(&name) as _) }
            }
            std::net::SocketAddr::V6(addr) => {
                let name = libc::sockaddr_in6::from(addr);
                unsafe { libc::bind(fd, (&raw const name).cast(), size_of_val(&name) as _) }
            }
        };
        check(rc)?;
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use super::{c_int, io, libc, UdpSocket, INT};
    use crate::os::check;
    use std::os::windows::io::AsRawSocket;

    pub(super) use super::bind_first as bind;

    pub fn option(socket: &UdpSocket, level: c_int, name: c_int) -> io::Result<c_int> {
        let (mut value, mut len) = (0, INT as c_int);
        // SAFETY: `value` and `len` are live, and `len` is `value`'s size.
        check(unsafe {
            let (raw, out) = (socket.as_raw_socket() as _, (&raw mut value).cast());
            libc::getsockopt(raw, level, name, out, &raw mut len)
        })?;
        Ok(value)
    }

    pub fn set_option(
        socket: &UdpSocket,
        level: c_int,
        name: c_int,
        value: c_int,
    ) -> io::Result<()> {
        // SAFETY: the value is a live `c_int` of the length passed.
        check(unsafe {
            let (raw, value) = (socket.as_raw_socket() as _, (&raw const value).cast());
            libc::setsockopt(raw, level, name, value, INT as c_int)
        })?;
        Ok(())
    }
}

#[cfg(all(unix, not(any(target_os = "illumos", target_os = "solaris"))))]
impl From<std::net::SocketAddrV4> for libc::sockaddr_in {
    fn from(addr: std::net::SocketAddrV4) -> Self {
        Self {
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            sin_len: size_of::<Self>() as u8,
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: addr.port().to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(addr.ip().octets()),
            },
            sin_zero: [0; 8],
        }
    }
}

#[cfg(all(unix, not(any(target_os = "illumos", target_os = "solaris"))))]
impl From<std::net::SocketAddrV6> for libc::sockaddr_in6 {
    fn from(addr: std::net::SocketAddrV6) -> Self {
        Self {
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            sin6_len: size_of::<Self>() as u8,
            sin6_family: libc::AF_INET6 as libc::sa_family_t,
            sin6_port: addr.port().to_be(),
            sin6_flowinfo: addr.flowinfo(),
            sin6_addr: libc::in6_addr {
                s6_addr: addr.ip().octets(),
            },
            sin6_scope_id: addr.scope_id(),
        }
    }
}

/// [`bind`] with nothing but `std`.
#[cfg(any(windows, target_os = "illumos", target_os = "solaris"))]
fn bind_first(addr: SocketAddr, prepare: impl FnOnce(&UdpSocket)) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(addr)?;
    socket.set_nonblocking(true)?;
    prepare(&socket);
    Ok(socket)
}
