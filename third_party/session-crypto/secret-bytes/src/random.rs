//! Random bytes from the operating system.
//!
//! One source for each system, called through our own declarations:
//!
//! | System | Source |
//! |---|---|
//! | Linux, Android | system call `getrandom` (Linux 3.17), flags 0; where there is none, or a sandbox forbids it, `/dev/urandom` |
//! | FreeBSD, DragonFly, NetBSD, illumos | `getrandom` (12.0, 5.7, 10.0, 2015), flags 0 |
//! | Solaris | `getrandom` (11.3), `GRND_RANDOM`: without it, it does not wait |
//! | macOS, OpenBSD, WASI | `getentropy` (10.12, 5.6, wasi-libc) |
//! | iOS, tvOS, watchOS, visionOS | `CCRandomGenerateBytes`; `getentropy` is not public there |
//! | Windows | `ProcessPrng` (Windows 10) |
//!
//! They wait, once after the computer has started, until the system has gathered
//! enough entropy; `/dev/urandom` does not, so it is read only once `/dev/random` says
//! that this is so. It is the same generator of the kernel by another door, and only for
//! the errors `ENOSYS` and, but on Android, `EPERM`. There is no other source if one
//! fails, no processor instruction, and no state in the process that a `fork` would
//! duplicate (but for what `CCRandomGenerateBytes` does itself). A system that is
//! not in the table is a compile error. The tests of this workspace run on Linux,
//! macOS and Windows only; for the others it is checked that it compiles.

use crate::wipe_slice;
use std::io;

/// The operating system did not give random bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RandomError {
    code: Option<i32>,
}

impl RandomError {
    /// The system's error code; `None` if it reported success but did not do what
    /// it is documented to do.
    #[must_use]
    pub fn code(&self) -> Option<i32> {
        self.code
    }
}

impl core::fmt::Display for RandomError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("no random bytes from the operating system: ")?;
        match self.code {
            Some(code) => io::Error::from_raw_os_error(code).fmt(f),
            None => f.write_str("it gave an impossible answer"),
        }
    }
}

impl std::error::Error for RandomError {}

impl From<RandomError> for io::Error {
    fn from(e: RandomError) -> Self {
        Self::other(e)
    }
}

/// Fills `bytes` with random bytes from the operating system.
///
/// # Errors
///
/// If the system does not give them. Then `bytes` is all zeroes, also where
/// random bytes had been written already, and must not be used: a caller passes
/// the error on, or stops the program.
pub fn fill_random(bytes: &mut [u8]) -> Result<(), RandomError> {
    fill_from(bytes, system::MOST, system::fill)
}

/// Calls `source`, which writes some of the bytes it is given and returns how
/// many, until `bytes` is full; `most` is what it takes at once.
fn fill_from(
    bytes: &mut [u8],
    most: usize,
    mut source: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> Result<(), RandomError> {
    let mut done = 0;
    while done < bytes.len() {
        let end = bytes.len().min(done.saturating_add(most));
        let code = match source(&mut bytes[done..end]) {
            Ok(n) if n > 0 && n <= end - done => {
                done += n;
                continue;
            }
            // A signal arrived before there was anything to return.
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // Nothing, or more than was asked for.
            Ok(_) => None,
            Err(e) => e.raw_os_error(),
        };
        wipe_slice(bytes);
        return Err(RandomError { code });
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod device;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod system {
    use super::device;
    use core::ffi::{c_long, c_uint, c_void};
    use std::io;

    // The C library's function for any system call. Its own `getrandom` is not
    // in every version that Rust supports (glibc 2.25, Android 9).
    //
    // SAFETY: as declared in <unistd.h> of glibc, musl and bionic.
    unsafe extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
    }

    /// The number of `getrandom` in the kernel's table for this processor.
    const GETRANDOM: c_long = if cfg!(all(target_arch = "x86_64", target_pointer_width = "64")) {
        318
    } else if cfg!(target_arch = "x86") {
        355
    } else if cfg!(target_arch = "arm") {
        384
    } else if cfg!(all(target_arch = "x86_64", target_pointer_width = "32")) {
        // The bit that marks a call of the x32 interface.
        0x4000_0000 + 318
    } else if cfg!(any(
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "riscv32",
        target_arch = "loongarch64",
        target_arch = "csky",
        target_arch = "hexagon"
    )) {
        278
    } else if cfg!(any(target_arch = "powerpc64", target_arch = "powerpc")) {
        359
    } else if cfg!(target_arch = "s390x") {
        349
    } else if cfg!(any(target_arch = "mips", target_arch = "mips32r6")) {
        4000 + 353
    } else if cfg!(all(
        any(target_arch = "mips64", target_arch = "mips64r6"),
        target_pointer_width = "64"
    )) {
        5000 + 313
    } else if cfg!(any(target_arch = "sparc64", target_arch = "sparc")) {
        347
    } else if cfg!(target_arch = "m68k") {
        352
    } else {
        panic!("the number of the system call getrandom is not known for this processor")
    };

    /// The kernel returns at most 32 MiB less one byte for each call.
    pub const MOST: usize = 32 * 1024 * 1024 - 1;

    pub fn fill(bytes: &mut [u8]) -> io::Result<usize> {
        let flags: c_uint = 0;
        // SAFETY: the kernel writes at most `len` bytes to the pointer, which is
        // valid for as many.
        let n = unsafe {
            syscall(
                GETRANDOM,
                bytes.as_mut_ptr().cast::<c_void>(),
                bytes.len(),
                flags,
            )
        };
        usize::try_from(n).or_else(|_| match io::Error::last_os_error() {
            error if device::call_is_missing(&error) => device::read(bytes),
            error => Err(error),
        })
    }
}

#[cfg(any(
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "illumos"
))]
mod system {
    use core::ffi::{c_uint, c_void};
    use std::io;

    // SAFETY: as declared in <sys/random.h>; `ssize_t` is an `isize`.
    unsafe extern "C" {
        fn getrandom(bytes: *mut c_void, len: usize, flags: c_uint) -> isize;
    }

    /// Any length will do. This is only so that all systems are used alike.
    pub const MOST: usize = 32 * 1024 * 1024 - 1;

    pub fn fill(bytes: &mut [u8]) -> io::Result<usize> {
        // SAFETY: it writes at most `len` bytes to the pointer, which is valid
        // for as many.
        let n = unsafe { getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
        usize::try_from(n).map_err(|_| io::Error::last_os_error())
    }
}

#[cfg(target_os = "solaris")]
mod system {
    use core::ffi::{c_uint, c_void};
    use std::io;

    // SAFETY: as declared in <sys/random.h>; `ssize_t` is an `isize`.
    unsafe extern "C" {
        fn getrandom(bytes: *mut c_void, len: usize, flags: c_uint) -> isize;
    }

    const GRND_RANDOM: c_uint = 2;

    /// It refuses to do more at once.
    pub const MOST: usize = 1024;

    pub fn fill(bytes: &mut [u8]) -> io::Result<usize> {
        // SAFETY: it writes at most `len` bytes to the pointer, which is valid
        // for as many.
        match unsafe { getrandom(bytes.as_mut_ptr().cast(), bytes.len(), GRND_RANDOM) } {
            // Here, and only here, that is how it reports an error.
            ..=0 => Err(io::Error::last_os_error()),
            n => Ok(n.unsigned_abs()),
        }
    }
}

#[cfg(any(target_os = "openbsd", target_os = "wasi"))]
use entropy as system;

#[cfg(any(target_os = "macos", target_os = "openbsd", target_os = "wasi"))]
mod entropy {
    use core::ffi::{c_int, c_void};
    use std::io;

    // SAFETY: as declared in <sys/random.h> or <unistd.h>.
    unsafe extern "C" {
        fn getentropy(bytes: *mut c_void, len: usize) -> c_int;
    }

    /// It refuses to do more at once.
    pub const MOST: usize = 256;

    pub fn fill(bytes: &mut [u8]) -> io::Result<usize> {
        // SAFETY: it writes `len` bytes to the pointer, which is valid for as
        // many.
        match unsafe { getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } {
            0 => Ok(bytes.len()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

#[cfg(target_vendor = "apple")]
mod system {
    #[cfg(target_os = "macos")]
    pub use super::entropy::{fill, MOST};
    #[cfg(all(target_os = "macos", test))]
    pub use common_crypto::fill as fill_common_crypto;
    #[cfg(not(target_os = "macos"))]
    pub use common_crypto::{fill, MOST};

    #[cfg(any(not(target_os = "macos"), test))]
    mod common_crypto {
        use core::ffi::c_void;
        use std::io;

        // SAFETY: as declared in <CommonCrypto/CommonRandom.h>; a `CCRNGStatus`
        // is an `int32_t`. It is in libSystem, which every program has.
        unsafe extern "C" {
            fn CCRandomGenerateBytes(bytes: *mut c_void, len: usize) -> i32;
        }

        /// Any length will do. This is only so that all systems are used alike.
        #[cfg_attr(target_os = "macos", expect(dead_code))]
        pub const MOST: usize = 32 * 1024 * 1024 - 1;

        pub fn fill(bytes: &mut [u8]) -> io::Result<usize> {
            // SAFETY: it writes `len` bytes to the pointer, which is valid for as
            // many.
            match unsafe { CCRandomGenerateBytes(bytes.as_mut_ptr().cast(), bytes.len()) } {
                0 => Ok(bytes.len()),
                // Not an `errno`, but the only number there is.
                status => Err(io::Error::from_raw_os_error(status)),
            }
        }
    }
}

#[cfg(windows)]
mod system {
    use std::io;

    // `BOOL ProcessPrng(PBYTE pbData, SIZE_T cbData)` in BCryptPrimitives.dll, says
    // Microsoft ("ProcessPrng function", learn.microsoft.com/windows/win32/seccng).
    // There is no import library for it, hence `raw-dylib`. On x86, and only there, a
    // `system` function is looked for as `ProcessPrng@8`; it is exported without the
    // suffix, which `import_name_type` is for, and that is an error for any other
    // processor ("External blocks" in the Rust reference). So there have to be two
    // attributes, and they look alike in everybody's code: getrandom has the same.
    #[cfg_attr(
        target_arch = "x86",
        link(
            name = "bcryptprimitives",
            kind = "raw-dylib",
            import_name_type = "undecorated"
        )
    )]
    #[cfg_attr(
        not(target_arch = "x86"),
        link(name = "bcryptprimitives", kind = "raw-dylib")
    )]
    // SAFETY: as documented; a `BOOL` is an `i32`, a `SIZE_T` a `usize`.
    unsafe extern "system" {
        fn ProcessPrng(bytes: *mut u8, len: usize) -> i32;
    }

    /// Any length will do. This is only so that all systems are used alike.
    pub const MOST: usize = 32 * 1024 * 1024 - 1;

    pub fn fill(bytes: &mut [u8]) -> io::Result<usize> {
        // SAFETY: it writes `len` bytes to the pointer, which is valid for as
        // many.
        match unsafe { ProcessPrng(bytes.as_mut_ptr(), bytes.len()) } {
            // It is documented to return nothing but `TRUE`.
            0 => Err(io::Error::last_os_error()),
            _ => Ok(bytes.len()),
        }
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "illumos",
    target_os = "solaris",
    target_os = "openbsd",
    target_os = "wasi",
    target_vendor = "apple",
    windows
)))]
compile_error!("secret-bytes has no source of random bytes for this operating system");

#[cfg(test)]
mod tests {
    use super::*;

    fn error(code: i32) -> io::Error {
        io::Error::from_raw_os_error(code)
    }

    /// Four bytes at the most, now and then fewer, now and then a signal.
    #[test]
    fn goes_on_until_all_is_filled() {
        for len in 0..100 {
            let mut bytes = vec![0u8; len];
            let (mut calls, mut next) = (0, 0u8);
            let result = fill_from(&mut bytes, 4, |b| {
                calls += 1;
                assert!(!b.is_empty() && b.len() <= 4);
                if calls % 3 == 0 {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let n = b.len().min(1 + calls % 4);
                for x in &mut b[..n] {
                    next += 1;
                    *x = next;
                }
                Ok(n)
            });
            assert_eq!(result, Ok(()));
            assert!(bytes.iter().copied().eq(1..=len as u8));
        }
    }

    #[test]
    fn a_failure_leaves_zeroes() {
        type Answer = fn(usize) -> io::Result<usize>;
        let answers: [(Answer, Option<i32>); 4] = [
            (|_| Err(error(38)), Some(38)),
            (|_| Err(error(1)), Some(1)),
            (|_| Ok(0), None),
            (|n| Ok(n + 1), None),
        ];
        for (answer, code) in answers {
            for good_calls in 0..4 {
                let (mut bytes, mut calls) = ([7u8; 16], 0);
                let result = fill_from(&mut bytes, 5, |b| {
                    calls += 1;
                    b.fill(9);
                    if calls > good_calls {
                        answer(b.len())
                    } else {
                        Ok(b.len())
                    }
                });
                if good_calls * 5 < 16 {
                    assert_eq!(result, Err(RandomError { code }));
                    assert_eq!(bytes, [0; 16]);
                    assert_eq!(calls, good_calls + 1);
                }
            }
        }
    }

    #[test]
    fn the_error_says_what_happened() {
        let text = RandomError { code: Some(1) }.to_string();
        assert!(text.starts_with("no random bytes from the operating system: "));
        let text = io::Error::from(RandomError { code: None }).to_string();
        assert!(text.ends_with("impossible answer"));
    }

    /// Not a test of the randomness: only that all of the buffer is written to,
    /// and with something else each time.
    fn writes_all(fill: impl Fn(&mut [u8]) -> Result<(), RandomError>) {
        for len in [
            0, 1, 7, 8, 16, 32, 255, 256, 257, 511, 512, 513, 4096, 100_000,
        ] {
            // Whether each byte has been something else than zero, and than 0xFF.
            let mut seen = vec![[false; 2]; len];
            for round in 0..12 {
                let mut bytes = vec![0u8; len + 2];
                fill(&mut bytes[1..=len]).unwrap();
                assert_eq!((bytes[0], bytes[len + 1]), (0, 0), "{len}: outside");
                for (seen, b) in seen.iter_mut().zip(&bytes[1..=len]) {
                    seen[0] |= *b != 0;
                    seen[1] |= *b != 0xFF;
                }
                if round == 11 {
                    assert!(seen.iter().all(|s| s[0] && s[1]), "{len}");
                }
            }
        }
        let mut keys = std::collections::HashSet::new();
        for _ in 0..1000 {
            let mut key = [0u8; 32];
            fill(&mut key).unwrap();
            assert!(keys.insert(key));
        }
    }

    #[test]
    fn the_system_fills_all() {
        writes_all(fill_random);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_device_fills_all() {
        writes_all(|b| fill_from(b, usize::MAX, device::read));
    }

    /// What iOS uses is in macOS too.
    #[cfg(target_os = "macos")]
    #[test]
    fn common_crypto_fills_all() {
        writes_all(|b| fill_from(b, usize::MAX, system::fill_common_crypto));
    }
}
