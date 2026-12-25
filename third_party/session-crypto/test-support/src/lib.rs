//! For the tests of this workspace only, as a dev-dependency.
//!
//! * [`Json`]: the files of NIST's ACVP and of C2SP's Wycheproof.
//! * [`rsp`]: the files of NIST's CAVP, and others with lines `name = value`.
//! * [`hex`] and [`unhex`].
//! * [`residue`]: what a call leaves on the stack that was made from a secret.
//! * [`registers`]: the same for the registers.
//! * `sandbox` (Linux): threads for which some system calls fail.
//! * `trace` (x86-64 Linux): whether the compiled code takes the same way and the same
//!   addresses for every secret, one instruction after the other.
//!
//! All of it panics if something is not as it should be, and says where.

pub mod json;
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
pub mod registers;
pub mod residue;
pub mod rsp;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub mod sandbox;
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
mod stack;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod trace;

pub use json::Json;

/// The path of a file in `tests/data` of the crate whose test this is in.
#[macro_export]
macro_rules! data {
    ($name:literal) => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/", $name)
    };
}

/// Lower-case hexadecimal digits.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The bytes that hexadecimal digits of either case stand for.
///
/// # Panics
///
/// If `digits` is anything else.
#[must_use]
pub fn unhex(digits: &str) -> Vec<u8> {
    let digit = |b: u8| {
        char::from(b)
            .to_digit(16)
            .unwrap_or_else(|| panic!("not hexadecimal: {digits:.80}")) as u8
    };
    let (pairs, rest) = digits.as_bytes().as_chunks::<2>();
    assert!(rest.is_empty(), "an odd number of digits: {digits:.80}");
    pairs
        .iter()
        .map(|[a, b]| digit(*a) << 4 | digit(*b))
        .collect()
}

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"))
}
