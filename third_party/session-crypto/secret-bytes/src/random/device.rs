//! What `getrandom(2)` does, for Linux without it: a kernel before 3.17, or a sandbox
//! that forbids the call. The same generator of the kernel by another door, and only once
//! `/dev/random` says that it is seeded.
//!
//! The device is opened for each read and not kept, so that a program that closes
//! descriptors which are not its own cannot make this read another file.

use core::ffi::{c_int, c_short};
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Result};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// `struct pollfd` of <poll.h>.
#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}
const POLLIN: c_short = 1;

#[cfg(target_os = "android")]
type Count = core::ffi::c_uint;
#[cfg(not(target_os = "android"))]
type Count = core::ffi::c_ulong;

// SAFETY: as declared in <poll.h> of glibc, musl and bionic.
unsafe extern "C" {
    fn poll(fds: *mut PollFd, count: Count, timeout_ms: c_int) -> c_int;
}

/// Whether the error of `getrandom(2)` says that there is no such call, or that a
/// sandbox forbids it. On Android no sandbox does.
pub(super) fn call_is_missing(error: &Error) -> bool {
    const EPERM: i32 = 1;
    const ENOSYS: i32 = if cfg!(any(
        target_arch = "mips",
        target_arch = "mips32r6",
        target_arch = "mips64",
        target_arch = "mips64r6"
    )) {
        89
    } else if cfg!(any(target_arch = "sparc", target_arch = "sparc64")) {
        90
    } else {
        38
    };
    let code = error.raw_os_error();
    code == Some(ENOSYS) || cfg!(target_os = "linux") && code == Some(EPERM)
}

/// Writes random bytes to the beginning of `bytes`, and returns how many.
pub(super) fn read(bytes: &mut [u8]) -> Result<usize> {
    static SEEDED: AtomicBool = AtomicBool::new(false);
    if !SEEDED.load(Relaxed) {
        wait_until_seeded()?;
        SEEDED.store(true, Relaxed);
    }
    File::open("/dev/urandom")?.read(bytes)
}

/// `/dev/urandom` never waits, not even before the generator is seeded. `/dev/random` can
/// be read once it is.
fn wait_until_seeded() -> Result<()> {
    let device = File::open("/dev/random")?;
    let mut fd = PollFd {
        fd: device.as_raw_fd(),
        events: POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: one valid `pollfd`, whose descriptor `device` keeps open.
        if unsafe { poll(&raw mut fd, 1, -1) } < 0 {
            let error = Error::last_os_error();
            match error.kind() {
                ErrorKind::Interrupted | ErrorKind::WouldBlock => continue,
                _ => return Err(error),
            }
        }
        return if fd.revents & POLLIN != 0 {
            Ok(())
        } else {
            Err(Error::other("/dev/random cannot be polled"))
        };
    }
}
