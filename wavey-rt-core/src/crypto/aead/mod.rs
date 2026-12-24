//! The per-packet AEAD: AES-256-GCM with a 96-bit nonce and a 128-bit tag.
//!
//! Pure Rust. The fast paths are single-pass kernels written with
//! `core::arch` intrinsics (`gcm.rs` is the algorithm, `aarch64.rs` and
//! `x86.rs` the instruction sets); RustCrypto `aes-gcm` (`portable.rs`) is the
//! fallback on every other CPU and the oracle the kernels are tested against.
//! All of them produce the same bytes.
//!
//! # Kernels
//!
//! | name                   | target  | CPU features                              | automatic |
//! |------------------------|---------|-------------------------------------------|-----------|
//! | `vaes-vpclmulqdq-avx2` | x86_64  | AVX2, VAES, VPCLMULQDQ (Zen 3, Ice Lake, later) | yes |
//! | `vaes-avx2`            | x86_64  | AVX2, VAES, PCLMULQDQ                     | yes       |
//! | `aesni-avx`            | x86_64  | AES-NI, PCLMULQDQ, AVX                    | yes       |
//! | `aesni`                | x86_64  | AES-NI, PCLMULQDQ, SSSE3, SSE4.1          | yes       |
//! | `neon-aes`             | aarch64 | NEON, AES, PMULL                          | yes       |
//! | `neon-aes-eor3`        | aarch64 | NEON, AES, PMULL, SHA3 (for `EOR3`)       | no        |
//! | `portable`             | any     | none (RustCrypto `aes-gcm`)               | yes       |
//!
//! # Selection
//!
//! The kernel is chosen once per process, the first time a key is built: the
//! first automatic kernel in the order above whose CPU features are detected
//! at run time and which passes a known-answer self-test on this machine. A
//! kernel that computes anything but the expected bytes is never used; the
//! next one is tried, down to `portable`.
//!
//! `neon-aes-eor3` is never chosen automatically: it runs and is tested, but
//! did not measure faster than `neon-aes` (see `aarch64.rs`).
//!
//! The environment variable `WAVEY_RT_AEAD=<name>` forces any kernel in the
//! table (for tests and lab runs). A name that is unknown, not supported by
//! the CPU, or whose self-test fails is ignored and the automatic choice
//! applies; [`crate::crypto::aead_kernel`] reports what is actually in use.

#![deny(unsafe_op_in_unsafe_fn)]

use super::AEAD_TAG_LEN;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
use gcm::Nonce;
use std::sync::atomic::{AtomicU8, Ordering};
use zeroize::Zeroize;

/// Defines the `#[target_feature]` entry points of one kernel: the generic
/// code in `gcm.rs` is inlined into them and compiled with those features.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
macro_rules! kernel {
    ($name:ident, $backend:ty, $features:literal) => {
        pub(super) mod $name {
            use super::*;

            /// # Safety
            ///
            /// The CPU must support this kernel's features.
            #[target_feature(enable = $features)]
            pub(in super::super) unsafe fn key_setup(key: &[u8; 32]) -> KeyData {
                // SAFETY: the features are enabled here and present per the
                // caller's contract.
                unsafe { gcm::key_setup::<$backend>(key) }
            }

            /// # Safety
            ///
            /// As `gcm::seal`, on a CPU with this kernel's features.
            #[target_feature(enable = $features)]
            pub(in super::super) unsafe fn seal(
                k: &KeyData,
                nonce: Nonce,
                aad: &[u8],
                src: *const u8,
                dst: *mut u8,
                len: usize,
            ) -> [u8; 16] {
                // SAFETY: forwarded contract.
                unsafe { gcm::seal::<$backend>(k, nonce, aad, src, dst, len) }
            }

            /// # Safety
            ///
            /// As `gcm::open`, on a CPU with this kernel's features.
            #[target_feature(enable = $features)]
            pub(in super::super) unsafe fn open(
                k: &KeyData,
                nonce: Nonce,
                aad: &[u8],
                src: *const u8,
                dst: *mut u8,
                len: usize,
                tag: &[u8; 16],
            ) -> bool {
                // SAFETY: forwarded contract.
                unsafe { gcm::open::<$backend>(k, nonce, aad, src, dst, len, tag) }
            }

            /// Test support; see `gcm::keystream` and `gcm::encrypt_blocks`:
            /// what the kernel's routes make of the counter blocks after the
            /// skipped ones, and `AES_K` of the blocks in `want`.
            ///
            /// # Safety
            ///
            /// The CPU must support this kernel's features.
            #[cfg(test)]
            #[target_feature(enable = $features)]
            pub(in super::super) unsafe fn keystream(
                k: &KeyData,
                nonce: Nonce,
                singles: usize,
                eights: u64,
                want: &mut Vec<[u8; 16]>,
            ) -> Vec<[u8; 16]> {
                // SAFETY: the features are enabled here and present per the
                // caller's contract.
                unsafe {
                    let got = gcm::keystream::<$backend>(k, nonce, singles, eights);
                    want.truncate(got.len());
                    gcm::encrypt_blocks::<$backend>(k, want);
                    got
                }
            }
        }
    };
}

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
mod gcm;
pub(super) mod portable;
#[cfg(target_arch = "x86_64")]
mod x86;

#[cfg(test)]
mod tests;

/// An AES-256-GCM implementation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Kernel {
    Portable = 1,
    #[cfg(target_arch = "aarch64")]
    NeonAes = 2,
    #[cfg(target_arch = "aarch64")]
    NeonAesEor3 = 3,
    #[cfg(target_arch = "x86_64")]
    AesNi = 4,
    #[cfg(target_arch = "x86_64")]
    AesNiAvx = 5,
    #[cfg(target_arch = "x86_64")]
    VaesAvx2 = 6,
    #[cfg(target_arch = "x86_64")]
    VaesVpclmulAvx2 = 7,
}

impl Kernel {
    /// Every kernel compiled for this target.
    pub(crate) const ALL: &'static [Kernel] = &[
        #[cfg(target_arch = "x86_64")]
        Kernel::VaesVpclmulAvx2,
        #[cfg(target_arch = "x86_64")]
        Kernel::VaesAvx2,
        #[cfg(target_arch = "x86_64")]
        Kernel::AesNiAvx,
        #[cfg(target_arch = "x86_64")]
        Kernel::AesNi,
        #[cfg(target_arch = "aarch64")]
        Kernel::NeonAes,
        #[cfg(target_arch = "aarch64")]
        Kernel::NeonAesEor3,
        Kernel::Portable,
    ];

    /// The kernels the automatic choice considers, in order of preference
    /// (see the module documentation for the one that is left out).
    pub(crate) const AUTOMATIC: &'static [Kernel] = &[
        #[cfg(target_arch = "x86_64")]
        Kernel::VaesVpclmulAvx2,
        #[cfg(target_arch = "x86_64")]
        Kernel::VaesAvx2,
        #[cfg(target_arch = "x86_64")]
        Kernel::AesNiAvx,
        #[cfg(target_arch = "x86_64")]
        Kernel::AesNi,
        #[cfg(target_arch = "aarch64")]
        Kernel::NeonAes,
        Kernel::Portable,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Kernel::Portable => "portable",
            #[cfg(target_arch = "aarch64")]
            Kernel::NeonAes => "neon-aes",
            #[cfg(target_arch = "aarch64")]
            Kernel::NeonAesEor3 => "neon-aes-eor3",
            #[cfg(target_arch = "x86_64")]
            Kernel::AesNi => "aesni",
            #[cfg(target_arch = "x86_64")]
            Kernel::AesNiAvx => "aesni-avx",
            #[cfg(target_arch = "x86_64")]
            Kernel::VaesAvx2 => "vaes-avx2",
            #[cfg(target_arch = "x86_64")]
            Kernel::VaesVpclmulAvx2 => "vaes-vpclmulqdq-avx2",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Kernel> {
        Kernel::ALL.iter().copied().find(|k| k.name() == name)
    }

    fn from_id(id: u8) -> Option<Kernel> {
        Kernel::ALL.iter().copied().find(|k| *k as u8 == id)
    }

    /// Whether this CPU has the instructions the kernel uses (run-time
    /// detection; nothing is assumed from compile-time flags).
    pub(crate) fn is_supported(self) -> bool {
        match self {
            Kernel::Portable => true,
            #[cfg(target_arch = "aarch64")]
            Kernel::NeonAes => {
                use std::arch::is_aarch64_feature_detected as has;
                has!("neon") && has!("aes") && has!("pmull")
            }
            #[cfg(target_arch = "aarch64")]
            Kernel::NeonAesEor3 => {
                use std::arch::is_aarch64_feature_detected as has;
                has!("neon") && has!("aes") && has!("pmull") && has!("sha3")
            }
            #[cfg(target_arch = "x86_64")]
            Kernel::AesNi => {
                use std::arch::is_x86_feature_detected as has;
                has!("sse2") && has!("ssse3") && has!("sse4.1") && has!("aes") && has!("pclmulqdq")
            }
            #[cfg(target_arch = "x86_64")]
            Kernel::AesNiAvx => {
                Kernel::AesNi.is_supported() && std::arch::is_x86_feature_detected!("avx")
            }
            #[cfg(target_arch = "x86_64")]
            Kernel::VaesAvx2 => {
                use std::arch::is_x86_feature_detected as has;
                Kernel::AesNiAvx.is_supported() && has!("avx2") && has!("vaes")
            }
            #[cfg(target_arch = "x86_64")]
            Kernel::VaesVpclmulAvx2 => {
                Kernel::VaesAvx2.is_supported() && std::arch::is_x86_feature_detected!("vpclmulqdq")
            }
        }
    }
}

/// The process-wide choice; 0 until the first key is built.
static SELECTED: AtomicU8 = AtomicU8::new(0);

/// The kernel new keys use.
#[inline]
pub(crate) fn selected() -> Kernel {
    match Kernel::from_id(SELECTED.load(Ordering::Relaxed)) {
        Some(kernel) => kernel,
        None => select(),
    }
}

#[cold]
fn select() -> Kernel {
    let forced = std::env::var("WAVEY_RT_AEAD").ok();
    let kernel = choose(forced.as_deref());
    // Two threads may get here at once; both compute the same answer.
    SELECTED.store(kernel as u8, Ordering::Relaxed);
    kernel
}

/// The forced kernel if it is known, supported and passes its self-test;
/// otherwise the first automatic kernel that does.
fn choose(forced: Option<&str>) -> Kernel {
    choose_with(forced, |k| k.is_supported() && self_test(k))
}

/// [`choose`] with the usability check as a parameter (the tests fail
/// kernels on purpose).
fn choose_with(forced: Option<&str>, usable: impl Fn(Kernel) -> bool) -> Kernel {
    if let Some(kernel) = forced.and_then(|name| Kernel::from_name(name.trim())) {
        if usable(kernel) {
            return kernel;
        }
    }
    Kernel::AUTOMATIC
        .iter()
        .copied()
        .find(|k| usable(*k))
        .unwrap_or(Kernel::Portable)
}

/// One direction's AEAD key for one of this crate's kernels: the kernel, the
/// AES-256 encryption schedule and the GHASH key powers. Wiped on drop.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(super) struct FastKey {
    /// Invariant: not `Portable`, and supported by this CPU (checked in `new`).
    kernel: Kernel,
    data: gcm::KeyData,
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
impl Drop for FastKey {
    fn drop(&mut self) {
        self.data.rk.zeroize();
        self.data.h.zeroize();
        #[cfg(target_arch = "aarch64")]
        self.data.hsw.zeroize();
        #[cfg(target_arch = "x86_64")]
        self.data.hx.zeroize();
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
impl FastKey {
    /// `None` for `Portable` or a kernel this CPU does not support.
    fn new(kernel: Kernel, key: &[u8; 32]) -> Option<Self> {
        if !kernel.is_supported() {
            return None;
        }
        // SAFETY: `is_supported` has just detected, at run time, every CPU
        // feature that the entry point of `kernel` enables.
        let data = unsafe {
            match kernel {
                Kernel::Portable => return None,
                #[cfg(target_arch = "aarch64")]
                Kernel::NeonAes => aarch64::neon_aes::key_setup(key),
                #[cfg(target_arch = "aarch64")]
                Kernel::NeonAesEor3 => aarch64::neon_aes_eor3::key_setup(key),
                #[cfg(target_arch = "x86_64")]
                Kernel::AesNi => x86::aesni::key_setup(key),
                #[cfg(target_arch = "x86_64")]
                Kernel::AesNiAvx => x86::aesni_avx::key_setup(key),
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesAvx2 => x86::vaes_avx2::key_setup(key),
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesVpclmulAvx2 => x86::vaes_vpclmul_avx2::key_setup(key),
            }
        };
        Some(Self { kernel, data })
    }

    /// # Safety
    ///
    /// `src` valid for reads and `dst` for writes of `len` bytes; the two
    /// ranges identical or disjoint; `len <= P_MAX`, `aad.len() <= A_MAX`.
    #[inline]
    unsafe fn seal_raw(
        &self,
        nonce: Nonce,
        aad: &[u8],
        src: *const u8,
        dst: *mut u8,
        len: usize,
    ) -> [u8; AEAD_TAG_LEN] {
        let k = &self.data;
        // SAFETY: `self.kernel` was detected as supported when the key was
        // built (`new`), so its entry point's CPU features are present; the
        // buffer contract is the caller's.
        unsafe {
            match self.kernel {
                Kernel::Portable => unreachable!("FastKey is never portable"),
                #[cfg(target_arch = "aarch64")]
                Kernel::NeonAes => aarch64::neon_aes::seal(k, nonce, aad, src, dst, len),
                #[cfg(target_arch = "aarch64")]
                Kernel::NeonAesEor3 => aarch64::neon_aes_eor3::seal(k, nonce, aad, src, dst, len),
                #[cfg(target_arch = "x86_64")]
                Kernel::AesNi => x86::aesni::seal(k, nonce, aad, src, dst, len),
                #[cfg(target_arch = "x86_64")]
                Kernel::AesNiAvx => x86::aesni_avx::seal(k, nonce, aad, src, dst, len),
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesAvx2 => x86::vaes_avx2::seal(k, nonce, aad, src, dst, len),
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesVpclmulAvx2 => {
                    x86::vaes_vpclmul_avx2::seal(k, nonce, aad, src, dst, len)
                }
            }
        }
    }

    /// # Safety
    ///
    /// As [`Self::seal_raw`].
    #[inline]
    unsafe fn open_raw(
        &self,
        nonce: Nonce,
        aad: &[u8],
        src: *const u8,
        dst: *mut u8,
        len: usize,
        tag: &[u8; AEAD_TAG_LEN],
    ) -> bool {
        let k = &self.data;
        // SAFETY: as in `seal_raw`.
        unsafe {
            match self.kernel {
                Kernel::Portable => unreachable!("FastKey is never portable"),
                #[cfg(target_arch = "aarch64")]
                Kernel::NeonAes => aarch64::neon_aes::open(k, nonce, aad, src, dst, len, tag),
                #[cfg(target_arch = "aarch64")]
                Kernel::NeonAesEor3 => {
                    aarch64::neon_aes_eor3::open(k, nonce, aad, src, dst, len, tag)
                }
                #[cfg(target_arch = "x86_64")]
                Kernel::AesNi => x86::aesni::open(k, nonce, aad, src, dst, len, tag),
                #[cfg(target_arch = "x86_64")]
                Kernel::AesNiAvx => x86::aesni_avx::open(k, nonce, aad, src, dst, len, tag),
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesAvx2 => x86::vaes_avx2::open(k, nonce, aad, src, dst, len, tag),
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesVpclmulAvx2 => {
                    x86::vaes_vpclmul_avx2::open(k, nonce, aad, src, dst, len, tag)
                }
            }
        }
    }
}

/// GCM's input limits (SP 800-38D §5.2.1.1), as `aes-gcm` enforces them.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn within_limits(aad: &[u8], len: usize) -> bool {
    len as u64 <= gcm::P_MAX && aad.len() as u64 <= gcm::A_MAX
}

/// One direction's AES-256-GCM key, on the kernel chosen for this process.
pub(super) enum Key {
    Portable(portable::Key),
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    Fast(FastKey),
}

impl Key {
    /// A key on the process-wide kernel (see the module documentation).
    pub(super) fn new(key: &[u8; 32]) -> Self {
        Self::with_kernel(selected(), key).expect("the selected kernel is supported")
    }

    /// A key on a specific kernel; `None` if this CPU does not support it.
    /// Used by the self-test and by the tests, which run every kernel.
    pub(crate) fn with_kernel(kernel: Kernel, key: &[u8; 32]) -> Option<Self> {
        match kernel {
            Kernel::Portable => Some(Key::Portable(portable::Key::new(key))),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            _ => FastKey::new(kernel, key).map(Key::Fast),
        }
    }

    /// The kernel this key runs on.
    #[cfg(test)]
    pub(crate) fn kernel(&self) -> Kernel {
        match self {
            Key::Portable(_) => Kernel::Portable,
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            Key::Fast(k) => k.kernel,
        }
    }

    /// Encrypts `plain` into `out` (equal lengths) and returns the tag.
    #[inline]
    pub(super) fn seal(
        &self,
        nonce: [u8; 12],
        aad: &[u8],
        plain: &[u8],
        out: &mut [u8],
    ) -> [u8; AEAD_TAG_LEN] {
        match self {
            Key::Portable(k) => k.seal(nonce, aad, plain, out),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            Key::Fast(k) => {
                assert_eq!(plain.len(), out.len(), "len match");
                assert!(within_limits(aad, plain.len()), "AES-256-GCM encrypt");
                // SAFETY: `plain` is readable and `out` writable for
                // `plain.len()` bytes (lengths asserted equal), and a shared
                // and an exclusive slice cannot overlap. Limits asserted.
                unsafe {
                    k.seal_raw(
                        gcm::nonce_words(nonce),
                        aad,
                        plain.as_ptr(),
                        out.as_mut_ptr(),
                        plain.len(),
                    )
                }
            }
        }
    }

    /// Encrypts `payload` in place and returns the tag.
    #[inline]
    pub(super) fn seal_in_place(
        &self,
        nonce: [u8; 12],
        aad: &[u8],
        payload: &mut [u8],
    ) -> [u8; AEAD_TAG_LEN] {
        match self {
            Key::Portable(k) => k.seal_in_place(nonce, aad, payload),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            Key::Fast(k) => {
                assert!(within_limits(aad, payload.len()), "AES-256-GCM encrypt");
                let (p, len) = (payload.as_mut_ptr(), payload.len());
                // SAFETY: source and destination are the same `len` bytes,
                // readable and writable through the one pointer derived from
                // the exclusive slice. Limits asserted.
                unsafe { k.seal_raw(gcm::nonce_words(nonce), aad, p, p, len) }
            }
        }
    }

    /// Decrypts `cipher` into `out` (equal lengths) and verifies `tag` over
    /// `aad` and `cipher`. On `false`, `out` is all zeroes (never plaintext)
    /// and `cipher` is, as always, untouched.
    #[inline]
    pub(super) fn open(
        &self,
        nonce: [u8; 12],
        aad: &[u8],
        cipher: &[u8],
        out: &mut [u8],
        tag: &[u8; AEAD_TAG_LEN],
    ) -> bool {
        match self {
            Key::Portable(k) => k.open(nonce, aad, cipher, out, tag),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            Key::Fast(k) => {
                assert_eq!(cipher.len(), out.len(), "len match");
                if !within_limits(aad, cipher.len()) {
                    return false;
                }
                // SAFETY: as in `seal`.
                unsafe {
                    k.open_raw(
                        gcm::nonce_words(nonce),
                        aad,
                        cipher.as_ptr(),
                        out.as_mut_ptr(),
                        cipher.len(),
                        tag,
                    )
                }
            }
        }
    }

    /// Decrypts `payload` in place and verifies `tag` over `aad` and the
    /// ciphertext. On `false`, `payload` holds the ciphertext exactly as it
    /// was passed in.
    #[inline]
    pub(super) fn open_in_place(
        &self,
        nonce: [u8; 12],
        aad: &[u8],
        payload: &mut [u8],
        tag: &[u8; AEAD_TAG_LEN],
    ) -> bool {
        match self {
            Key::Portable(k) => k.open_in_place(nonce, aad, payload, tag),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            Key::Fast(k) => {
                if !within_limits(aad, payload.len()) {
                    return false;
                }
                let (p, len) = (payload.as_mut_ptr(), payload.len());
                // SAFETY: as in `seal_in_place`.
                unsafe { k.open_raw(gcm::nonce_words(nonce), aad, p, p, len, tag) }
            }
        }
    }
}

#[cfg(test)]
impl Key {
    /// Where this key's secret material (round keys and GHASH key powers) is
    /// stored inside `self`: every byte of it must be zero after the drop.
    pub(crate) fn secret_storage(&self) -> (*const u8, usize) {
        match self {
            Key::Portable(k) => (
                (k as *const portable::Key).cast(),
                std::mem::size_of::<portable::Key>(),
            ),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            Key::Fast(k) => (
                (&k.data as *const gcm::KeyData).cast(),
                std::mem::size_of::<gcm::KeyData>(),
            ),
        }
    }
}

#[cfg(all(test, any(target_arch = "aarch64", target_arch = "x86_64")))]
impl FastKey {
    /// Test support: the keystream that every route through the kernel makes
    /// after `singles + 8 * eights` data blocks (see `gcm::keystream`), and
    /// what it should be, given the counter blocks `want` (which is cut to the
    /// same number of blocks).
    pub(super) fn keystream(
        &self,
        nonce: Nonce,
        singles: usize,
        eights: u64,
        mut want: Vec<[u8; 16]>,
    ) -> (Vec<[u8; 16]>, Vec<[u8; 16]>) {
        let (k, w) = (&self.data, &mut want);
        // SAFETY: as in `seal_raw`.
        let got = unsafe {
            match self.kernel {
                Kernel::Portable => unreachable!("FastKey is never portable"),
                #[cfg(target_arch = "aarch64")]
                Kernel::NeonAes => aarch64::neon_aes::keystream(k, nonce, singles, eights, w),
                #[cfg(target_arch = "aarch64")]
                Kernel::NeonAesEor3 => {
                    aarch64::neon_aes_eor3::keystream(k, nonce, singles, eights, w)
                }
                #[cfg(target_arch = "x86_64")]
                Kernel::AesNi => x86::aesni::keystream(k, nonce, singles, eights, w),
                #[cfg(target_arch = "x86_64")]
                Kernel::AesNiAvx => x86::aesni_avx::keystream(k, nonce, singles, eights, w),
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesAvx2 => x86::vaes_avx2::keystream(k, nonce, singles, eights, w),
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesVpclmulAvx2 => {
                    x86::vaes_vpclmul_avx2::keystream(k, nonce, singles, eights, w)
                }
            }
        };
        (got, want)
    }
}

// ---------------------------------------------------------------------------
// Self-test
// ---------------------------------------------------------------------------

/// McGrew & Viega, "The Galois/Counter Mode of Operation", test case 16
/// (AES-256, 96-bit IV, 20 bytes of AAD, 60 bytes of plaintext).
pub(crate) mod tc16 {
    pub(crate) const KEY: [u8; 32] = [
        0xfe, 0xff, 0xe9, 0x92, 0x86, 0x65, 0x73, 0x1c, 0x6d, 0x6a, 0x8f, 0x94, 0x67, 0x30, 0x83,
        0x08, 0xfe, 0xff, 0xe9, 0x92, 0x86, 0x65, 0x73, 0x1c, 0x6d, 0x6a, 0x8f, 0x94, 0x67, 0x30,
        0x83, 0x08,
    ];
    pub(crate) const NONCE: [u8; 12] = [
        0xca, 0xfe, 0xba, 0xbe, 0xfa, 0xce, 0xdb, 0xad, 0xde, 0xca, 0xf8, 0x88,
    ];
    pub(crate) const AAD: [u8; 20] = [
        0xfe, 0xed, 0xfa, 0xce, 0xde, 0xad, 0xbe, 0xef, 0xfe, 0xed, 0xfa, 0xce, 0xde, 0xad, 0xbe,
        0xef, 0xab, 0xad, 0xda, 0xd2,
    ];
    pub(crate) const PLAIN: [u8; 60] = [
        0xd9, 0x31, 0x32, 0x25, 0xf8, 0x84, 0x06, 0xe5, 0xa5, 0x59, 0x09, 0xc5, 0xaf, 0xf5, 0x26,
        0x9a, 0x86, 0xa7, 0xa9, 0x53, 0x15, 0x34, 0xf7, 0xda, 0x2e, 0x4c, 0x30, 0x3d, 0x8a, 0x31,
        0x8a, 0x72, 0x1c, 0x3c, 0x0c, 0x95, 0x95, 0x68, 0x09, 0x53, 0x2f, 0xcf, 0x0e, 0x24, 0x49,
        0xa6, 0xb5, 0x25, 0xb1, 0x6a, 0xed, 0xf5, 0xaa, 0x0d, 0xe6, 0x57, 0xba, 0x63, 0x7b, 0x39,
    ];
    pub(crate) const CIPHER: [u8; 60] = [
        0x52, 0x2d, 0xc1, 0xf0, 0x99, 0x56, 0x7d, 0x07, 0xf4, 0x7f, 0x37, 0xa3, 0x2a, 0x84, 0x42,
        0x7d, 0x64, 0x3a, 0x8c, 0xdc, 0xbf, 0xe5, 0xc0, 0xc9, 0x75, 0x98, 0xa2, 0xbd, 0x25, 0x55,
        0xd1, 0xaa, 0x8c, 0xb0, 0x8e, 0x48, 0x59, 0x0d, 0xbb, 0x3d, 0xa7, 0xb0, 0x8b, 0x10, 0x56,
        0x82, 0x88, 0x38, 0xc5, 0xf6, 0x1e, 0x63, 0x93, 0xba, 0x7a, 0x0a, 0xbc, 0xc9, 0xf6, 0x62,
    ];
    pub(crate) const TAG: [u8; 16] = [
        0x76, 0xfc, 0x6e, 0xce, 0x0f, 0x4e, 0x17, 0x68, 0xcd, 0xdf, 0x88, 0x53, 0xbb, 0x2d, 0x55,
        0x1b,
    ];
}

/// Payload and AAD lengths of the self-test's second part. Between them they
/// take every route through a kernel: empty, a single partial block, exact
/// blocks, the two-block and five-block final batches, the four-block step,
/// the 128-byte step, one and several full chunks of either size, with and
/// without a partial last block, and AAD that is empty, partial, a block and
/// a half (the wire's 24 bytes), and longer than 128 bytes.
const SELF_TEST_CASES: [(usize, usize); 14] = [
    (0, 24),
    (1, 0),
    (16, 13),
    (17, 24),
    (48, 16),
    (64, 24),
    (65, 150),
    (127, 24),
    (128, 1),
    (129, 24),
    (255, 16),
    (357, 24),
    (1316, 24),
    (1448, 24),
];

/// BLAKE3 of every ciphertext and tag of [`self_test_digest`], as AES-256-GCM
/// defines them. Recorded from RustCrypto `aes-gcm`; the test suite checks
/// that the portable key still produces it.
const SELF_TEST_DIGEST: [u8; 32] = [
    0x22, 0xa2, 0x4d, 0x05, 0x30, 0x15, 0x2b, 0x74, 0x5e, 0xca, 0x86, 0xdb, 0xb8, 0x81, 0xb8, 0xff,
    0x4b, 0x1b, 0x0e, 0x38, 0x03, 0x1b, 0x7a, 0xca, 0xe6, 0x76, 0x91, 0xc8, 0x74, 0x8a, 0x20, 0xd8,
];

/// Seals the self-test cases with `key`'s implementation, opens each result
/// again and checks that forgeries are refused with the output taken back.
/// Returns the digest of all ciphertexts and tags, or `None` if any open
/// misbehaved.
fn self_test_digest(kernel: Kernel) -> Option<[u8; 32]> {
    let mut key_bytes = [0u8; 32];
    for (i, b) in key_bytes.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(0x1d) ^ 0xa7;
    }
    let key = Key::with_kernel(kernel, &key_bytes)?;
    let mut digest = super::blake3::Hasher::new();
    let mut nonce = [0x5au8; 12];
    for (n, &(len, aad_len)) in SELF_TEST_CASES.iter().enumerate() {
        nonce[0] = n as u8;
        nonce[11] = len as u8;
        let aad: Vec<u8> = (0..aad_len).map(|i| (i * 7 + n) as u8).collect();
        let plain: Vec<u8> = (0..len).map(|i| (i * 131 + 7 * n + 3) as u8).collect();

        let mut cipher = vec![0u8; len];
        let tag = key.seal(nonce, &aad, &plain, &mut cipher);
        let mut in_place = plain.clone();
        if key.seal_in_place(nonce, &aad, &mut in_place) != tag || in_place != cipher {
            return None;
        }
        digest.update(&cipher).update(&tag);

        let mut out = vec![0xa5u8; len];
        if !key.open(nonce, &aad, &cipher, &mut out, &tag) || out != plain {
            return None;
        }
        if !key.open_in_place(nonce, &aad, &mut in_place, &tag) || in_place != plain {
            return None;
        }
        // A wrong tag, and a wrong ciphertext bit, must be refused; a separate
        // destination must come back zeroed and an in-place one unchanged.
        let mut bad_tag = tag;
        bad_tag[n % 16] ^= 1 << (n % 8);
        let mut bad_cipher = cipher.clone();
        if let Some(b) = bad_cipher.get_mut(len / 2) {
            *b ^= 0x40;
        }
        let mut stale = vec![0xa5u8; len];
        if key.open(nonce, &aad, &cipher, &mut stale, &bad_tag) || stale.iter().any(|&b| b != 0) {
            return None;
        }
        if len > 0 {
            stale.fill(0xa5);
            if key.open(nonce, &aad, &bad_cipher, &mut stale, &tag) || stale.iter().any(|&b| b != 0)
            {
                return None;
            }
            let mut buf = bad_cipher.clone();
            if key.open_in_place(nonce, &aad, &mut buf, &tag) || buf != bad_cipher {
                return None;
            }
        }
        let mut buf = cipher.clone();
        if key.open_in_place(nonce, &aad, &mut buf, &bad_tag) || buf != cipher {
            return None;
        }
    }
    Some(*digest.finalize().as_bytes())
}

/// Known-answer test of one kernel on this machine: the GCM specification's
/// test case 16 byte for byte, then the pinned digest over
/// [`SELF_TEST_CASES`]. Runs once per process, before a kernel is first used
/// (about 20 microseconds).
pub(crate) fn self_test(kernel: Kernel) -> bool {
    let Some(key) = Key::with_kernel(kernel, &tc16::KEY) else {
        return false;
    };
    let mut cipher = [0u8; 60];
    let tag = key.seal(tc16::NONCE, &tc16::AAD, &tc16::PLAIN, &mut cipher);
    let mut plain = [0u8; 60];
    let opened = key.open(
        tc16::NONCE,
        &tc16::AAD,
        &tc16::CIPHER,
        &mut plain,
        &tc16::TAG,
    );
    cipher == tc16::CIPHER
        && tag == tc16::TAG
        && opened
        && plain == tc16::PLAIN
        && self_test_digest(kernel) == Some(SELF_TEST_DIGEST)
}
