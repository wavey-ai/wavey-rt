//! Arrival times of datagrams from the system.
//!
//! An application that reads its socket at an interval gets a datagram some
//! time after its arrival. The system knows the time at which the socket got
//! it. macOS and iOS give that time with `SO_TIMESTAMP_MONOTONIC`.

use mio::net::UdpSocket;
use std::io;
use std::net::SocketAddr;

/// Media packets of a session with a known arrival time.
const PACKETS: usize = 1024;
/// Time of an entry without a packet.
const UNKNOWN: u64 = u64::MAX;

/// Arrival times of the newest media packets of one session.
#[derive(Default)]
pub struct Arrivals(Vec<(u32, u64)>);

impl Arrivals {
    /// The packet `seq` arrived at `at_us`.
    pub fn add(&mut self, seq: u32, at_us: u64) {
        if self.0.is_empty() {
            self.0 = vec![(0, UNKNOWN); PACKETS];
        }
        self.0[seq as usize % PACKETS] = (seq, at_us);
    }

    pub fn get(&self, seq: u32) -> Option<u64> {
        let &(known, at_us) = self.0.get(seq as usize % PACKETS)?;
        (known == seq && at_us != UNKNOWN).then_some(at_us)
    }
}

#[cfg(target_vendor = "apple")]
mod system {
    use super::*;
    use std::mem::{size_of, zeroed};
    use std::os::fd::AsRawFd;
    use std::time::Instant;

    /// `sys/socket.h`. `libc` has only the option.
    const SCM_TIMESTAMP_MONOTONIC: libc::c_int = 0x04;

    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }

    extern "C" {
        fn clock_gettime_nsec_np(clock: libc::clockid_t) -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    }

    /// Changes the ticks of the system into the time of the engine.
    #[derive(Clone, Copy)]
    pub struct Clock {
        numer: i128,
        denom: i128,
        ns: u64,
        us: u64,
    }

    impl Clock {
        pub fn new() -> Self {
            let mut base = Timebase { numer: 1, denom: 1 };
            // SAFETY: the pointer is valid for the call.
            unsafe { mach_timebase_info(&mut base) };
            Self {
                numer: base.numer.into(),
                denom: base.denom.max(1).into(),
                ns: 0,
                us: 0,
            }
        }

        /// Compares both clocks. The time of the engine starts at `epoch`.
        pub fn set(&mut self, epoch: Instant) {
            // The clock has the ticks of the system in nanoseconds. The thread
            // can stop between the two calls. This order then gives later
            // arrivals, and never a negative time on the network.
            // SAFETY: the function has no pointer.
            self.ns = unsafe { clock_gettime_nsec_np(libc::CLOCK_UPTIME_RAW) };
            self.us = crate::us(epoch.elapsed());
        }

        fn us(&self, ticks: u64) -> u64 {
            let ns = i128::from(ticks) * self.numer / self.denom;
            let us = i128::from(self.us) + (ns - i128::from(self.ns)) / 1_000;
            us.clamp(0, i128::from(u64::MAX / 4)) as u64
        }
    }

    pub fn enable(sock: &UdpSocket, on: bool) -> io::Result<()> {
        let on = libc::c_int::from(on);
        // SAFETY: the pointer and the length belong to one integer.
        let result = unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_TIMESTAMP_MONOTONIC,
                (&raw const on).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Space for the control messages, with their alignment.
    #[repr(C, align(8))]
    struct Control([u8; 64]);

    /// Reads one datagram, its source and the time at which the socket got it.
    pub fn recv_from(
        sock: &UdpSocket,
        clock: &Clock,
        buf: &mut [u8],
    ) -> io::Result<(usize, SocketAddr, Option<u64>)> {
        let mut control = Control([0; 64]);
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        // SAFETY: a header with zeros is valid.
        let mut msg: libc::msghdr = unsafe { zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.0.as_mut_ptr().cast();
        msg.msg_controllen = size_of::<Control>() as _;
        let mut len = 0;
        // SAFETY: `try_init` gives storage for an address. `msg` has pointers
        // to memory that stays valid for the call.
        let ((), from) = unsafe {
            socket2::SockAddr::try_init(|storage, size| {
                msg.msg_name = storage.cast();
                msg.msg_namelen = *size;
                let n = libc::recvmsg(sock.as_raw_fd(), &mut msg, 0);
                if n < 0 {
                    return Err(io::Error::last_os_error());
                }
                len = n as usize;
                *size = msg.msg_namelen;
                Ok(())
            })?
        };
        let from = from.as_socket().ok_or(io::ErrorKind::InvalidData)?;
        let mut ticks = None;
        // SAFETY: the system wrote complete control messages into `control`.
        unsafe {
            let mut next = libc::CMSG_FIRSTHDR(&msg);
            while let Some(c) = next.as_ref() {
                if (c.cmsg_level, c.cmsg_type) == (libc::SOL_SOCKET, SCM_TIMESTAMP_MONOTONIC) {
                    ticks = Some(libc::CMSG_DATA(c).cast::<u64>().read_unaligned());
                }
                next = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        Ok((len, from, ticks.map(|t| clock.us(t))))
    }
}

#[cfg(target_vendor = "apple")]
pub use system::{enable, recv_from, Clock};

#[cfg(not(target_vendor = "apple"))]
pub fn enable(_: &UdpSocket, on: bool) -> io::Result<()> {
    if on {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packet_keeps_its_time_until_another_one_takes_its_place() {
        let mut arrivals = Arrivals::default();
        assert_eq!(arrivals.get(0), None);
        arrivals.add(7, 70);
        assert_eq!((arrivals.get(7), arrivals.get(0)), (Some(70), None));
        assert_eq!(arrivals.get(u32::MAX), None);
        arrivals.add(7 + PACKETS as u32, 80);
        assert_eq!(arrivals.get(7), None);
        assert_eq!(arrivals.get(7 + PACKETS as u32), Some(80));
    }
}
