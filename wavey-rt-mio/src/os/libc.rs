//! The C library, as far as this crate calls it.
//!
//! Every Rust program already links the C library (on Windows, Winsock):
//! `std` does. What is declared here are the functions, constants and struct
//! layouts that `std` has no safe call for, in one file per platform, under
//! the names they have in C. Nothing here is compiled code but the `CMSG`
//! helpers.
//!
//! A wrong number in these files would go unnoticed by the compiler, so
//! `tools/os-check` compares each constant, size, alignment, field offset and
//! function signature with the `libc` crate (`windows-sys` on Windows), for
//! every target. Run `scripts/os_check.sh` after a change here.

#![allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    clippy::upper_case_acronyms
)]

#[cfg(unix)]
pub use std::ffi::{c_int, c_long, c_short, c_uint, c_ulong, c_ushort, c_void};

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use linux::*;

#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
mod bsd;
#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
pub use bsd::*;

#[cfg(any(target_os = "illumos", target_os = "solaris"))]
mod solarish;
#[cfg(any(target_os = "illumos", target_os = "solaris"))]
pub use solarish::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// Declarations that only this repository's tests and lab programs use.
#[cfg(any(
    all(target_os = "linux", not(target_env = "ohos")),
    target_os = "macos",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
pub mod lab;

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "illumos",
    target_os = "solaris",
    windows
)))]
compile_error!(
    "wavey-rt-mio has no declarations for this system's C library: add a file next to \
     src/os/libc/solarish.rs (the portable poller needs `poll`, `setsockopt` and `getsockopt`)"
);

/// One entry of `poll(2)`'s list.
#[cfg(unix)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct pollfd {
    pub fd: c_int,
    pub events: c_short,
    pub revents: c_short,
}

// The same on every Unix there is a file for here.
#[cfg(unix)]
pub const POLLIN: c_short = 0x1;
#[cfg(unix)]
pub const POLLOUT: c_short = 0x4;
#[cfg(unix)]
pub const POLLERR: c_short = 0x8;
#[cfg(unix)]
pub const POLLHUP: c_short = 0x10;
#[cfg(unix)]
pub const POLLNVAL: c_short = 0x20;

#[cfg(unix)]
pub type socklen_t = c_uint;

#[cfg(unix)]
extern "C" {
    pub fn setsockopt(
        socket: c_int,
        level: c_int,
        name: c_int,
        value: *const c_void,
        len: socklen_t,
    ) -> c_int;
    // (These two have a second one, for programs written to the X/Open
    // standard; `std` calls that.)
    #[cfg_attr(
        any(target_os = "illumos", target_os = "solaris"),
        link_name = "__xnet_getsockopt"
    )]
    pub fn getsockopt(
        socket: c_int,
        level: c_int,
        name: c_int,
        value: *mut c_void,
        len: *mut socklen_t,
    ) -> c_int;
    pub fn poll(fds: *mut pollfd, count: nfds_t, timeout_ms: c_int) -> c_int;
}
