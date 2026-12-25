//! Random bytes where `getrandom(2)` fails, and where files cannot be opened either:
//! against the real kernel, in threads with a seccomp filter of their own.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]

use secret_bytes::{fill_random, RandomError};
use test_support::sandbox::{with_denied, EACCES, EIO, ENOSYS, EPERM, GETRANDOM, OPEN};

fn filled() -> ([u8; 64], Result<(), RandomError>) {
    let mut bytes = [7; 64];
    let result = fill_random(&mut bytes);
    (bytes, result)
}

#[test]
fn a_missing_or_forbidden_call_reads_the_device() {
    for error in [ENOSYS, EPERM] {
        let [a, b] = with_denied(&[(GETRANDOM, error)], || [filled(), filled()]);
        assert_eq!((a.1, b.1), (Ok(()), Ok(())), "error {error}");
        for (a, b) in a.0.chunks(16).zip(b.0.chunks(16)) {
            assert!(a != b && a != [7; 16] && a != [0; 16], "error {error}");
        }
    }
}

#[test]
fn any_other_error_is_final() {
    for error in [EIO, EACCES] {
        let (bytes, result) = with_denied(&[(GETRANDOM, error)], filled);
        assert_eq!(result.unwrap_err().code(), Some(error as i32));
        assert_eq!(bytes, [0; 64]);
    }
}

#[test]
fn without_call_and_device_there_are_no_bytes() {
    let denied = [(GETRANDOM, ENOSYS), (OPEN[0], EACCES), (OPEN[1], EACCES)];
    let (bytes, result) = with_denied(&denied, filled);
    assert_eq!(result.unwrap_err().code(), Some(EACCES as i32));
    assert_eq!(bytes, [0; 64]);
}
