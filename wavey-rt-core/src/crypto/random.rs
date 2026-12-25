//! Random bytes for keys, straight from the operating system.
//!
//! | System | Source |
//! | --- | --- |
//! | Linux, Android | `getrandom(2)` with no flags: it blocks until the kernel's generator is seeded (early boot) and never gives less than that. Where the call does not exist (before 3.17) or a sandbox forbids it: `/dev/urandom`, after `/dev/random` has reported that the generator is seeded |
//! | macOS | `getentropy(2)` |
//! | iOS, tvOS, watchOS, visionOS | `CCRandomGenerateBytes` |
//! | anything else | the `getrandom` crate, which only those systems depend on |
//!
//! These are the sources, the flags and the fallback of the `getrandom` crate
//! (0.2), which this replaces, with one difference: `/dev/urandom` is opened for
//! each call and not kept, so a program that closes descriptors that are not its
//! own cannot make us read another file. There is no generator of our own, no seed
//! kept in the process and no weaker source to fall back to: every byte is the
//! system's, or the call fails. The cfgs below are those of `Cargo.toml`; if the two
//! disagree, the crate does not compile.

/// Fills `buf` with random bytes from the operating system.
///
/// Panics if the system has none to give: a key must not be made then.
pub(crate) fn fill(buf: &mut [u8]) {
    if let Err(e) = os::fill(buf) {
        panic!("the operating system gives no random bytes: {e}");
    }
}

/// Fills `buf` by as many calls of `read` as that takes. `read` returns how many
/// bytes it wrote to the start of what it was given.
///
/// A call a signal interrupts is repeated. Any other error ends it, and so does a
/// call that claims to have written nothing, or more than there was room for.
#[allow(dead_code)] // not every system is read in parts
fn fill_by(
    mut buf: &mut [u8],
    mut read: impl FnMut(&mut [u8]) -> std::io::Result<usize>,
) -> std::io::Result<()> {
    use std::io::ErrorKind;
    while !buf.is_empty() {
        match read(buf) {
            Ok(n) if n > 0 && n <= buf.len() => buf = &mut buf[n..],
            Ok(_) => return Err(ErrorKind::UnexpectedEof.into()),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        all(target_arch = "x86_64", target_pointer_width = "64"),
        target_arch = "aarch64",
        target_arch = "x86",
        target_arch = "arm",
        target_arch = "riscv64"
    )
))]
mod os {
    use super::fill_by;
    use std::ffi::{c_int, c_long, c_short, c_ulong};
    use std::fs::File;
    use std::io::{Error, ErrorKind, Read, Result};
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    /// The number of `getrandom(2)`. By number, because the C library's function
    /// is younger than the oldest C libraries that Rust supports.
    const SYS_GETRANDOM: c_long = if cfg!(target_arch = "x86_64") {
        318
    } else if cfg!(target_arch = "x86") {
        355
    } else if cfg!(target_arch = "arm") {
        384
    } else {
        278 // aarch64, riscv64: the table every newer architecture shares
    };

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: c_short,
        revents: c_short,
    }
    const POLLIN: c_short = 1;

    #[cfg(target_os = "android")]
    type Count = std::ffi::c_uint;
    #[cfg(not(target_os = "android"))]
    type Count = c_ulong;

    extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
        fn poll(fds: *mut PollFd, count: Count, timeout_ms: c_int) -> c_int;
    }

    pub(super) fn fill(buf: &mut [u8]) -> Result<()> {
        match fill_by(buf, getrandom) {
            Err(e) if call_is_missing(&e) => from_device(buf),
            done => done,
        }
    }

    fn getrandom(buf: &mut [u8]) -> Result<usize> {
        let no_flags: c_ulong = 0;
        // SAFETY: the kernel writes at most `buf.len()` bytes to `buf`, which is
        // borrowed exclusively. All three arguments are as wide as a register.
        let n = unsafe { syscall(SYS_GETRANDOM, buf.as_mut_ptr(), buf.len(), no_flags) };
        usize::try_from(n).map_err(|_| Error::last_os_error())
    }

    /// No such call, or a sandbox that forbids it. On Android no sandbox does.
    fn call_is_missing(e: &Error) -> bool {
        const EPERM: i32 = 1;
        const ENOSYS: i32 = 38;
        e.raw_os_error() == Some(ENOSYS)
            || (cfg!(target_os = "linux") && e.raw_os_error() == Some(EPERM))
    }

    /// What `getrandom(2)` does, on a system without it.
    pub(super) fn from_device(buf: &mut [u8]) -> Result<()> {
        static SEEDED: AtomicBool = AtomicBool::new(false);
        if !SEEDED.load(Relaxed) {
            wait_until_seeded()?;
            SEEDED.store(true, Relaxed);
        }
        let mut device = File::open("/dev/urandom")?;
        fill_by(buf, |rest| device.read(rest))
    }

    /// `/dev/urandom` never blocks, not even before the generator is seeded.
    /// `/dev/random` is readable once it is.
    fn wait_until_seeded() -> Result<()> {
        let device = File::open("/dev/random")?;
        let mut fd = PollFd {
            fd: device.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: one valid `pollfd`, whose descriptor `device` keeps open.
            if unsafe { poll(&mut fd, 1, -1) } < 0 {
                let e = Error::last_os_error();
                match e.kind() {
                    ErrorKind::Interrupted | ErrorKind::WouldBlock => continue,
                    _ => return Err(e),
                }
            }
            return if fd.revents & POLLIN != 0 {
                Ok(())
            } else {
                Err(Error::other("/dev/random cannot be polled"))
            };
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::ffi::c_int;
    use std::io::{Error, Result};

    extern "C" {
        fn getentropy(buf: *mut u8, len: usize) -> c_int;
    }

    /// The most that one call of `getentropy` gives.
    const MOST: usize = 256;

    pub(super) fn fill(buf: &mut [u8]) -> Result<()> {
        for part in buf.chunks_mut(MOST) {
            // SAFETY: `part` is `part.len()` writable bytes, borrowed exclusively.
            // The call fills all of them or fails.
            if unsafe { getentropy(part.as_mut_ptr(), part.len()) } != 0 {
                return Err(Error::last_os_error());
            }
        }
        Ok(())
    }
}

#[cfg(all(target_vendor = "apple", not(target_os = "macos")))]
mod os {
    use std::ffi::c_int;
    use std::io::{Error, Result};

    extern "C" {
        fn CCRandomGenerateBytes(buf: *mut u8, len: usize) -> c_int;
    }

    pub(super) fn fill(buf: &mut [u8]) -> Result<()> {
        // SAFETY: `buf` is `buf.len()` writable bytes, borrowed exclusively. The
        // call fills all of them or fails.
        match unsafe { CCRandomGenerateBytes(buf.as_mut_ptr(), buf.len()) } {
            0 => Ok(()),
            code => Err(Error::other(format!("CCRandomGenerateBytes: {code}"))),
        }
    }
}

#[cfg(not(any(
    target_vendor = "apple",
    all(
        any(target_os = "linux", target_os = "android"),
        any(
            all(target_arch = "x86_64", target_pointer_width = "64"),
            target_arch = "aarch64",
            target_arch = "x86",
            target_arch = "arm",
            target_arch = "riscv64"
        )
    )
)))]
mod os {
    pub(super) fn fill(buf: &mut [u8]) -> Result<(), getrandom::Error> {
        getrandom::getrandom(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::{fill, fill_by};
    use std::io::{Error, ErrorKind};

    /// The bytes asked for are written, all of them and no others, at every length
    /// around the most that one system call gives.
    #[test]
    fn fills_exactly_what_was_asked_for() {
        const GUARD: u8 = 0xA5;
        for len in (0..=520).chain([1023, 1024, 1025, 4096, 65_537]) {
            // A byte that stays what it was in 8 calls has not been written (or is
            // a coincidence of 1 in 2^64, for each byte).
            let mut written = vec![false; len];
            for _ in 0..8 {
                let mut buf = vec![GUARD; 16 + len + 16];
                fill(&mut buf[16..16 + len]);
                assert!(
                    buf[..16]
                        .iter()
                        .chain(&buf[16 + len..])
                        .all(|&b| b == GUARD),
                    "{len}"
                );
                for (seen, &b) in written.iter_mut().zip(&buf[16..]) {
                    *seen |= b != GUARD;
                }
            }
            assert!(written.iter().all(|&w| w), "{len}: bytes left as they were");
        }
    }

    /// Not a test of randomness: it catches a source that repeats itself or gives
    /// a constant.
    #[test]
    fn no_two_keys_are_alike() {
        let mut keys: Vec<[u8; 32]> = Vec::new();
        for _ in 0..4096 {
            let mut key = [0u8; 32];
            fill(&mut key);
            keys.push(key);
        }
        let ones: u32 = keys.iter().flatten().map(|b| b.count_ones()).sum();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), 4096);
        // 1,048,576 fair bits: 512 is one standard deviation.
        assert!(ones.abs_diff(524_288) < 512 * 8, "{ones} ones");
    }

    /// Short reads and interrupted calls, in any order, still fill the buffer from
    /// front to back.
    #[test]
    fn short_and_interrupted_reads_are_continued() {
        for step in [1usize, 2, 3, 31, 32, 33, 1000] {
            let (mut next, mut calls) = (0u8, 0);
            let mut buf = [0u8; 100];
            fill_by(&mut buf, |rest| {
                calls += 1;
                if calls % 3 == 1 {
                    return Err(ErrorKind::Interrupted.into());
                }
                let n = step.min(rest.len());
                for b in &mut rest[..n] {
                    next += 1;
                    *b = next;
                }
                Ok(n)
            })
            .unwrap();
            assert!(buf.iter().copied().eq(1..=100), "step {step}: {buf:?}");
        }
        fill_by(&mut [], |_| panic!("nothing to read")).unwrap();
    }

    /// Whatever is not success is an error: never a buffer that is partly filled
    /// and called full, and never an endless loop.
    #[test]
    fn everything_else_fails() {
        type Reply = fn(usize) -> std::io::Result<usize>;
        let replies: [(&str, Reply); 5] = [
            ("nothing read", |_| Ok(0)),
            ("more than there is room for", |room| Ok(room + 1)),
            ("EIO", |_| Err(Error::from_raw_os_error(5))),
            ("EFAULT", |_| Err(Error::from_raw_os_error(14))),
            ("EAGAIN", |_| Err(ErrorKind::WouldBlock.into())),
        ];
        for (what, reply) in replies {
            for good_first in [0, 1, 3] {
                let mut calls = 0;
                let done = fill_by(&mut [0u8; 64], |rest| {
                    calls += 1;
                    if calls <= good_first {
                        Ok(16)
                    } else {
                        reply(rest.len())
                    }
                });
                assert!(done.is_err(), "{what} after {good_first}");
                assert_eq!(calls, good_first + 1, "{what}: tried again");
            }
        }
    }

    /// The same against the real kernel: threads for which `getrandom(2)`, or the
    /// opening of files as well, fails by a seccomp filter of their own.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    mod sandboxed {
        use super::super::os;
        use std::ffi::{c_int, c_ulong};

        const EPERM: u32 = 1;
        const EIO: u32 = 5;
        const EACCES: u32 = 13;
        const ENOSYS: u32 = 38;
        const GETRANDOM: u32 = if cfg!(target_arch = "x86_64") {
            318
        } else {
            278
        };
        const OPENAT: u32 = if cfg!(target_arch = "x86_64") {
            257
        } else {
            56
        };
        const OPEN: u32 = 2; // x86_64 only; `io_setup` on aarch64

        #[repr(C)]
        struct Insn {
            code: u16,
            jt: u8,
            jf: u8,
            k: u32,
        }
        #[repr(C)]
        struct Program {
            len: u16,
            insns: *const Insn,
        }
        extern "C" {
            fn prctl(option: c_int, ...) -> c_int;
        }

        /// Runs `f` on a thread whose system calls in `denied` return that error.
        fn with_denied<T: Send + 'static>(
            denied: &[(u32, u32)],
            f: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let mut insns = vec![Insn {
                code: 0x20,
                jt: 0,
                jf: 0,
                k: 0,
            }]; // load the number
            for &(number, errno) in denied {
                insns.push(Insn {
                    code: 0x15,
                    jt: 0,
                    jf: 1,
                    k: number,
                }); // the next one if equal
                insns.push(Insn {
                    code: 0x06,
                    jt: 0,
                    jf: 0,
                    k: 0x0005_0000 | errno,
                }); // RET_ERRNO
            }
            insns.push(Insn {
                code: 0x06,
                jt: 0,
                jf: 0,
                k: 0x7fff_0000,
            }); // RET_ALLOW
            std::thread::spawn(move || {
                let program = Program {
                    len: insns.len() as u16,
                    insns: insns.as_ptr(),
                };
                let zero: c_ulong = 0;
                // SAFETY: PR_SET_NO_NEW_PRIVS and PR_SET_SECCOMP (filter mode) with a
                // valid program. Both apply to this thread alone.
                unsafe {
                    assert_eq!(prctl(38, 1 as c_ulong, zero, zero, zero), 0);
                    assert_eq!(prctl(22, 2 as c_ulong, &raw const program), 0);
                }
                f()
            })
            .join()
            .unwrap()
        }

        fn filled() -> std::io::Result<[u8; 64]> {
            let mut buf = [0u8; 64];
            os::fill(&mut buf).map(|()| buf)
        }

        #[test]
        fn a_missing_or_forbidden_call_reads_the_device() {
            for errno in [ENOSYS, EPERM] {
                let (a, b) = with_denied(&[(GETRANDOM, errno)], || {
                    (filled().unwrap(), filled().unwrap())
                });
                assert!(
                    a != b && a[32..] != [0; 32] && b[32..] != [0; 32],
                    "errno {errno}"
                );
            }
        }

        #[test]
        fn any_other_error_is_final() {
            for errno in [EIO, EACCES] {
                let e = with_denied(&[(GETRANDOM, errno)], filled).unwrap_err();
                assert_eq!(e.raw_os_error(), Some(errno as i32));
            }
        }

        #[test]
        fn without_call_and_device_there_are_no_bytes() {
            let denied = [(GETRANDOM, ENOSYS), (OPENAT, EACCES), (OPEN, EACCES)];
            let e = with_denied(&denied, filled).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(EACCES as i32));
            // And no key: `fill` panics.
            let made_a_key = with_denied(&denied, || {
                std::panic::catch_unwind(|| super::fill(&mut [0u8; 32])).is_ok()
            });
            assert!(!made_a_key);
        }

        /// The device path fills any length, like the call.
        #[test]
        fn the_device_fills_every_length() {
            for len in [0usize, 1, 32, 64, 257, 100_000] {
                let mut buf = vec![0u8; len];
                os::from_device(&mut buf).unwrap();
                assert!(len < 32 || buf[len - 32..].iter().any(|&b| b != 0), "{len}");
            }
        }
    }
}
