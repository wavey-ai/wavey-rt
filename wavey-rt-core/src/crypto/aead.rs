//! Which AES-256-GCM kernel this process uses.
//!
//! The kernels, the portable one included, are the `aes-gcm-simd` crate, and so is the
//! choice between them: the first of those meant for this processor that passes a
//! known-answer test on it, once per process, when the first key is made. This module
//! adds the environment variable `WAVEY_RT_AEAD`, which the crate does not read: it
//! forces any kernel of [`Kernel::all`] by its name, for tests and lab runs. A name that
//! is unknown, not supported by this CPU, or whose self-test fails is ignored, and the
//! automatic choice applies; [`crate::crypto::aead_kernel`] reports what is in use.

use aes_gcm_simd::Kernel;
use std::sync::atomic::{AtomicU8, Ordering};

/// The process-wide choice as its place in [`Kernel::all`], plus one; 0 until the first
/// key is made.
static SELECTED: AtomicU8 = AtomicU8::new(0);

/// The kernel new keys use.
#[inline]
pub(super) fn selected() -> Kernel {
    let place = SELECTED.load(Ordering::Relaxed);
    match Kernel::all().nth(usize::from(place).wrapping_sub(1)) {
        Some(kernel) => kernel,
        None => select(),
    }
}

#[cold]
fn select() -> Kernel {
    let kernel = choose(std::env::var("WAVEY_RT_AEAD").ok().as_deref());
    let place = Kernel::all().position(|k| k == kernel);
    // Two threads may get here at once; both compute the same answer, and neither
    // waits for the other.
    SELECTED.store(place.map_or(0, |p| p as u8 + 1), Ordering::Relaxed);
    kernel
}

/// The forced kernel if it is known, supported and passes its self-test; otherwise the
/// crate's choice.
fn choose(forced: Option<&str>) -> Kernel {
    choose_with(forced, Kernel::self_test)
}

/// [`choose`] with the test of a forced kernel as a parameter (the tests fail kernels on
/// purpose).
fn choose_with(forced: Option<&str>, usable: impl Fn(Kernel) -> bool) -> Kernel {
    forced
        .and_then(|name| Kernel::from_name(name.trim()))
        .filter(|kernel| usable(*kernel))
        .unwrap_or_else(Kernel::selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_automatic_choice_is_the_crates() {
        assert_eq!(choose(None), Kernel::selected());
        // The process-wide choice is that one too, unless the environment forces
        // another (the lab does that; then it must be a supported kernel).
        let forced = std::env::var("WAVEY_RT_AEAD").ok();
        assert_eq!(selected(), choose(forced.as_deref()));
        assert_eq!(selected(), selected());
        assert!(selected().self_test());
        println!("selected for this process: {}", selected());
        // An emulated or cross run names what has to be there, so that a kernel that is
        // silently missing is an error and not a quietly shorter test.
        if let Ok(required) = std::env::var("WAVEY_RT_TEST_REQUIRE") {
            for name in required.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                let kernel = Kernel::from_name(name).unwrap_or_else(|| panic!("no kernel {name}"));
                assert!(kernel.is_supported(), "{name} is not supported by this CPU");
            }
        }
    }

    /// The names are what the lab scripts and `aead_kernel`'s users go by.
    #[test]
    fn the_kernels_have_the_names_they_always_had() {
        let names: Vec<_> = Kernel::all().map(Kernel::name).collect();
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            names,
            [
                "vaes-vpclmulqdq-avx512",
                "vaes-vpclmulqdq-avx2",
                "vaes-avx2",
                "aesni-avx",
                "aesni",
                // Without AES instructions, since December 2026.
                "bitsliced-avx2-pclmulqdq",
                "bitsliced-avx2",
                "bitsliced-ssse3-pclmulqdq",
                "bitsliced-ssse3",
                "portable"
            ]
        );
        #[cfg(target_arch = "aarch64")]
        assert_eq!(names, ["neon-aes", "neon-aes-eor3", "portable"]);
        assert_eq!(names.last(), Some(&"portable"));
    }

    #[test]
    fn selection_honours_a_forced_kernel() {
        assert_eq!(choose(Some("portable")), Kernel::PORTABLE);
        assert_eq!(choose(Some("  portable\n")), Kernel::PORTABLE);
        for kernel in Kernel::all() {
            let want = if kernel.is_supported() {
                kernel
            } else {
                choose(None)
            };
            assert_eq!(choose(Some(kernel.name())), want, "forcing {kernel}");
        }
        // Unknown names fall back to the automatic choice.
        for name in ["", "fastest", "PORTABLE", "aws-lc", "neon aes"] {
            assert_eq!(choose(Some(name)), choose(None), "forcing {name:?}");
        }
    }

    #[test]
    fn a_forced_kernel_that_fails_its_self_test_is_not_used() {
        for kernel in Kernel::all() {
            let chosen = choose_with(Some(kernel.name()), |_| false);
            assert_eq!(chosen, Kernel::selected(), "forcing {kernel}");
        }
    }
}
