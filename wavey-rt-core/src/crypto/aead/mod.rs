//! The per-packet AEAD: AES-256-GCM with a 96-bit nonce and a 128-bit tag.
//!
//! Pure Rust. The fast paths are single-pass kernels written with
//! `core::arch` intrinsics (`gcm.rs` is the algorithm, `aarch64.rs` and
//! `x86.rs` the instruction sets, `x86_avx512.rs` a pass of its own for
//! 512-bit vectors); RustCrypto `aes-gcm` (`portable.rs`) is the
//! fallback on every other CPU and the oracle the kernels are tested against.
//! All of them produce the same bytes.
//!
//! # Kernels
//!
//! | name                   | target  | CPU features                              | automatic |
//! |------------------------|---------|-------------------------------------------|-----------|
//! | `vaes-vpclmulqdq-avx512` | x86_64 | AVX-512F/BW/VL, VAES, VPCLMULQDQ, BMI2 (Zen 4, Ice Lake, later) | on Zen 5 |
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
//! `vaes-vpclmulqdq-avx512` is chosen automatically only on the processor
//! family it was measured on, AMD Zen 5 (on an EPYC 9845). Zen 4, which splits
//! 512-bit vectors in two, and Intel, where some cores lower their clock for
//! everything that runs on them while such vectors are in use, are to be
//! measured first (`measured_with_avx512`).
//!
//! `neon-aes-eor3` is never chosen automatically: it runs and is tested, but
//! has not been compared with `neon-aes` on a target where the two differ (see
//! `aarch64.rs`).
//!
//! The environment variable `WAVEY_RT_AEAD=<name>` forces any kernel in the
//! table (for tests and lab runs). A name that is unknown, not supported by
//! the CPU, or whose self-test fails is ignored and the automatic choice
//! applies; [`crate::crypto::aead_kernel`] reports what is actually in use.

#![deny(unsafe_op_in_unsafe_fn)]

use super::wipe::wipe_value;
use super::AEAD_TAG_LEN;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
use gcm::Nonce;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::sync::atomic::{AtomicU8, Ordering};
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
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
            pub(in super::super) unsafe fn key_setup(k: &mut KeyData, key: &[u8; 32]) {
                // SAFETY: the features are enabled here and present per the
                // caller's contract.
                unsafe { gcm::key_setup::<$backend>(k, key) }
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
mod portable;
#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(target_arch = "x86_64")]
mod x86_avx512;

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
    #[cfg(target_arch = "x86_64")]
    VaesVpclmulAvx512 = 8,
}

impl Kernel {
    /// Every kernel compiled for this target.
    pub(crate) const ALL: &'static [Kernel] = &[
        #[cfg(target_arch = "x86_64")]
        Kernel::VaesVpclmulAvx512,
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
        Kernel::VaesVpclmulAvx512,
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
            #[cfg(target_arch = "x86_64")]
            Kernel::VaesVpclmulAvx512 => "vaes-vpclmulqdq-avx512",
        }
    }

    /// [`Kernel::AUTOMATIC`] without those that are only for other processors
    /// (see the module documentation).
    pub(crate) fn automatic() -> impl Iterator<Item = Kernel> {
        Kernel::AUTOMATIC.iter().copied().filter(|k| match k {
            #[cfg(target_arch = "x86_64")]
            Kernel::VaesVpclmulAvx512 => k.is_supported() && measured_with_avx512(processor()),
            _ => true,
        })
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
            #[cfg(target_arch = "x86_64")]
            Kernel::VaesVpclmulAvx512 => {
                use std::arch::is_x86_feature_detected as has;
                Kernel::VaesVpclmulAvx2.is_supported()
                    && has!("bmi2")
                    && has!("avx512f")
                    && has!("avx512bw")
                    && has!("avx512vl")
            }
        }
    }
}

/// The make and the family of this processor, from CPUID leaves 0 and 1: what
/// Linux shows as `vendor_id` and `cpu family`.
#[cfg(target_arch = "x86_64")]
fn processor() -> ([u8; 12], u32) {
    use std::arch::x86_64::__cpuid;
    // SAFETY: every x86_64 processor has the instruction and these two leaves.
    #[allow(unused_unsafe)] // The minimum Rust version still asks for `unsafe`.
    let (id, version) = unsafe { (__cpuid(0), __cpuid(1).eax) };
    let mut vendor = [0u8; 12];
    let words = [id.ebx, id.edx, id.ecx];
    for (bytes, word) in vendor.as_chunks_mut().0.iter_mut().zip(words) {
        *bytes = word.to_le_bytes();
    }
    let (mut family, extended) = ((version >> 8) & 0xF, (version >> 20) & 0xFF);
    if family == 0xF {
        family += extended;
    }
    (vendor, family)
}

/// The processors on which `vaes-vpclmulqdq-avx512` has been measured against
/// `vaes-vpclmulqdq-avx2` and is the automatic choice: AMD family 0x1A, Zen 5.
#[cfg(target_arch = "x86_64")]
fn measured_with_avx512(processor: ([u8; 12], u32)) -> bool {
    processor == (*b"AuthenticAMD", 0x1A)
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
    Kernel::automatic()
        .find(|k| usable(*k))
        .unwrap_or(Kernel::Portable)
}

/// GCM's input limits (SP 800-38D §5.2.1.1), as `aes-gcm` enforces them.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn within_limits(aad: &[u8], len: usize) -> bool {
    len as u64 <= gcm::P_MAX && aad.len() as u64 <= gcm::A_MAX
}

/// One direction's AES-256-GCM key: a kernel and its key tables, in one flat
/// piece of memory that owns nothing else. Wiped whole on drop.
///
/// A key is built where it is to stay ([`Key::init`]), not moved there: a move
/// copies the tables and leaves the original behind on the stack.
#[repr(C, align(16))]
pub(super) struct Key {
    /// The field that belongs to `kernel` is initialised.
    store: Store,
    /// Invariant: supported by this CPU (checked in `init`).
    kernel: Kernel,
}

/// The key material: `portable` for [`Kernel::Portable`], `fast` for the rest.
#[repr(C)]
union Store {
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fast: ManuallyDrop<gcm::KeyData>,
    portable: ManuallyDrop<portable::Key>,
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: `self` is being dropped, so nothing uses it again; it has no
        // field with a destructor that would run after this one (`Kernel` is
        // plain data and `Store` holds `ManuallyDrop`s) and owns nothing:
        // `KeyData` is plain data, and so is an `aes_gcm::AesGcm` (inline round
        // keys and GHASH key powers).
        unsafe { wipe_value(self) }
    }
}

impl Key {
    /// Builds a key in `slot`, all of which is overwritten (padding and the
    /// unused rest of the union with zeroes). Returns `false`, and leaves no
    /// key there, if this CPU does not support `kernel`.
    #[must_use]
    pub(super) fn init(slot: &mut MaybeUninit<Self>, kernel: Kernel, key: &[u8; 32]) -> bool {
        if !kernel.is_supported() {
            return false;
        }
        let p = slot.as_mut_ptr();
        // SAFETY: `p` is valid for writes of a whole `Key`. `store.fast` is
        // borrowed after the zeroes are written, and all zeroes is a valid
        // `KeyData`. `is_supported` has just detected, at run time, every CPU
        // feature that the entry point of `kernel` enables. At the end the
        // store matches `kernel`, which makes the `Key` complete.
        unsafe {
            p.write_bytes(0, 1);
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            let k = (&raw mut (*p).store.fast).cast::<gcm::KeyData>();
            match kernel {
                Kernel::Portable => {
                    (&raw mut (*p).store.portable)
                        .write(ManuallyDrop::new(portable::Key::new(key)));
                }
                #[cfg(target_arch = "aarch64")]
                Kernel::NeonAes => aarch64::neon_aes::key_setup(&mut *k, key),
                #[cfg(target_arch = "aarch64")]
                Kernel::NeonAesEor3 => aarch64::neon_aes_eor3::key_setup(&mut *k, key),
                #[cfg(target_arch = "x86_64")]
                Kernel::AesNi => x86::aesni::key_setup(&mut *k, key),
                #[cfg(target_arch = "x86_64")]
                Kernel::AesNiAvx => x86::aesni_avx::key_setup(&mut *k, key),
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesAvx2 => x86::vaes_avx2::key_setup(&mut *k, key),
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesVpclmulAvx2 => x86::vaes_vpclmul_avx2::key_setup(&mut *k, key),
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesVpclmulAvx512 => x86_avx512::key_setup(&mut *k, key),
            }
            (&raw mut (*p).kernel).write(kernel);
        }
        true
    }

    /// A key on a specific kernel, by value; `None` if this CPU does not
    /// support it. For the self-test and the unit tests, whose keys are no
    /// secret: returning the key copies its tables.
    pub(crate) fn with_kernel(kernel: Kernel, key: &[u8; 32]) -> Option<Self> {
        let mut slot = MaybeUninit::uninit();
        // SAFETY: `init` returned `true`, so `slot` holds a key.
        Self::init(&mut slot, kernel, key).then(|| unsafe { slot.assume_init() })
    }

    /// The kernel this key runs on.
    #[cfg(test)]
    pub(crate) fn kernel(&self) -> Kernel {
        self.kernel
    }

    /// The key material of the RustCrypto implementation, if that is what
    /// this key runs on.
    #[inline(always)]
    fn portable(&self) -> Option<&portable::Key> {
        // SAFETY: `init` writes `store.portable` exactly for this kernel.
        (self.kernel == Kernel::Portable).then(|| unsafe { &*self.store.portable })
    }

    /// The key tables of this crate's kernels.
    ///
    /// # Safety
    ///
    /// `self.kernel` is not `Portable`.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[inline(always)]
    unsafe fn tables(&self) -> &gcm::KeyData {
        debug_assert!(self.kernel != Kernel::Portable);
        // SAFETY: `init` writes `store.fast` for every kernel but `Portable`.
        unsafe { &self.store.fast }
    }

    /// # Safety
    ///
    /// `self.kernel` is not `Portable`; `src` valid for reads and `dst` for
    /// writes of `len` bytes; the two ranges identical or disjoint;
    /// `len <= P_MAX`, `aad.len() <= A_MAX`.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[inline]
    unsafe fn seal_raw(
        &self,
        nonce: Nonce,
        aad: &[u8],
        src: *const u8,
        dst: *mut u8,
        len: usize,
    ) -> [u8; AEAD_TAG_LEN] {
        // SAFETY: `self.kernel` was detected as supported when the key was
        // built (`init`), so its entry point's CPU features are present; the
        // rest is the caller's contract.
        unsafe {
            let k = self.tables();
            match self.kernel {
                Kernel::Portable => unreachable!("the caller has excluded it"),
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
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesVpclmulAvx512 => x86_avx512::seal(k, nonce, aad, src, dst, len),
            }
        }
    }

    /// # Safety
    ///
    /// As [`Self::seal_raw`].
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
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
        // SAFETY: as in `seal_raw`.
        unsafe {
            let k = self.tables();
            match self.kernel {
                Kernel::Portable => unreachable!("the caller has excluded it"),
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
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesVpclmulAvx512 => x86_avx512::open(k, nonce, aad, src, dst, len, tag),
            }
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
        if let Some(k) = self.portable() {
            return k.seal(nonce, aad, plain, out);
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            assert_eq!(plain.len(), out.len(), "len match");
            assert!(within_limits(aad, plain.len()), "AES-256-GCM encrypt");
            // SAFETY: not `Portable` (above). `plain` is readable and `out`
            // writable for `plain.len()` bytes (lengths asserted equal), and a
            // shared and an exclusive slice cannot overlap. Limits asserted.
            unsafe {
                self.seal_raw(
                    gcm::nonce_words(nonce),
                    aad,
                    plain.as_ptr(),
                    out.as_mut_ptr(),
                    plain.len(),
                )
            }
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        unreachable!("only `portable` exists here")
    }

    /// Encrypts `payload` in place and returns the tag.
    #[inline]
    pub(super) fn seal_in_place(
        &self,
        nonce: [u8; 12],
        aad: &[u8],
        payload: &mut [u8],
    ) -> [u8; AEAD_TAG_LEN] {
        if let Some(k) = self.portable() {
            return k.seal_in_place(nonce, aad, payload);
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            assert!(within_limits(aad, payload.len()), "AES-256-GCM encrypt");
            let (p, len) = (payload.as_mut_ptr(), payload.len());
            // SAFETY: not `Portable` (above). Source and destination are the
            // same `len` bytes, readable and writable through the one pointer
            // derived from the exclusive slice. Limits asserted.
            unsafe { self.seal_raw(gcm::nonce_words(nonce), aad, p, p, len) }
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        unreachable!("only `portable` exists here")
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
        if let Some(k) = self.portable() {
            return k.open(nonce, aad, cipher, out, tag);
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            assert_eq!(cipher.len(), out.len(), "len match");
            if !within_limits(aad, cipher.len()) {
                return false;
            }
            // SAFETY: as in `seal`.
            unsafe {
                self.open_raw(
                    gcm::nonce_words(nonce),
                    aad,
                    cipher.as_ptr(),
                    out.as_mut_ptr(),
                    cipher.len(),
                    tag,
                )
            }
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        unreachable!("only `portable` exists here")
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
        if let Some(k) = self.portable() {
            return k.open_in_place(nonce, aad, payload, tag);
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            if !within_limits(aad, payload.len()) {
                return false;
            }
            let (p, len) = (payload.as_mut_ptr(), payload.len());
            // SAFETY: as in `seal_in_place`.
            unsafe { self.open_raw(gcm::nonce_words(nonce), aad, p, p, len, tag) }
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        unreachable!("only `portable` exists here")
    }
}

#[cfg(all(test, any(target_arch = "aarch64", target_arch = "x86_64")))]
impl Key {
    /// Test support: the keystream that every route through the kernel makes
    /// after `singles + 8 * eights` data blocks (see `gcm::keystream`), and
    /// what it should be, given the counter blocks `want` (which is cut to the
    /// same number of blocks). Not for `portable`.
    pub(super) fn keystream(
        &self,
        nonce: Nonce,
        singles: usize,
        eights: u64,
        mut want: Vec<[u8; 16]>,
    ) -> (Vec<[u8; 16]>, Vec<[u8; 16]>) {
        assert_ne!(self.kernel, Kernel::Portable);
        // SAFETY: not `Portable`; otherwise as in `seal_raw`.
        let got = unsafe {
            let (k, w) = (self.tables(), &mut want);
            match self.kernel {
                Kernel::Portable => unreachable!("asserted above"),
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
                #[cfg(target_arch = "x86_64")]
                Kernel::VaesVpclmulAvx512 => x86_avx512::keystream(k, nonce, singles, eights, w),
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
/// blocks, final batches of zero to four blocks, the four-block step, the
/// 128-byte step, one and several full chunks of either size, and AAD that is
/// empty, partial, a block and a half (the wire's 24 bytes), and longer than two
/// chunks of either size. A partial block is loaded, stored and masked in one of
/// several ways by its length, so the last blocks of the payloads (and of the
/// AAD) are 1, 2, 3, 4 to 7 and 8 to 15 bytes long as well as whole.
///
/// The last six are for `vaes-vpclmulqdq-avx512`, whose routes are others: the
/// whole message in one to four vectors, and one to nine vectors at the end of
/// a longer one, after AAD alone or after a chunk. The test suite checks the
/// list for all of that.
const SELF_TEST_CASES: [(usize, usize); 24] = [
    (0, 24),
    (1, 0),
    (2, 3),
    (3, 2),
    (18, 13),
    (35, 24),
    (48, 16),
    (64, 24),
    (69, 150),
    (127, 24),
    (128, 1),
    (139, 7),
    (255, 16),
    (263, 24),
    (357, 24),
    (636, 515),
    (1316, 24),
    (1448, 24),
    (30, 70),
    (188, 24),
    (240, 24),
    (448, 0),
    (560, 24),
    (561, 24),
];

/// The self-test's two keys, which take turns from case to case. Key setup
/// multiplies the hash key `H = AES_K(0)` by the field's generator, which is a
/// shift, and a reduction if the top bit of `H` was set: it is set for the
/// first key and clear for the second.
const SELF_TEST_KEYS: [[u8; 32]; 2] = [self_test_key(0xa7), self_test_key(0x33)];

const fn self_test_key(seed: u8) -> [u8; 32] {
    let mut key = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        key[i] = (i as u8).wrapping_mul(0x1d) ^ seed;
        i += 1;
    }
    key
}

/// BLAKE3 of every ciphertext and tag of [`self_test_digest`], as AES-256-GCM
/// defines them. Recorded from RustCrypto `aes-gcm`; the test suite checks
/// that the portable key still produces it.
const SELF_TEST_DIGEST: [u8; 32] = [
    0xb7, 0x9d, 0xb5, 0xc7, 0xd4, 0x06, 0xa8, 0x0e, 0xf9, 0xa5, 0xaa, 0x43, 0xe0, 0x86, 0x71, 0x2a,
    0x52, 0x24, 0x7a, 0x35, 0x5f, 0xdc, 0x17, 0xf6, 0xf3, 0x91, 0x03, 0x2f, 0x07, 0x4b, 0x34, 0xcd,
];

/// Seals the self-test cases with `kernel`, opens each result again and checks
/// that forgeries are refused with the output taken back. Returns the digest of
/// all ciphertexts and tags, or `None` if any open misbehaved.
fn self_test_digest(kernel: Kernel) -> Option<[u8; 32]> {
    self_test_digest_with(kernel, |key, nonce, aad, src, dst, tag| match src {
        Some(src) => key.open(nonce, aad, src, dst, tag),
        None => key.open_in_place(nonce, aad, dst, tag),
    })
}

/// [`self_test_digest`] with `open` in the place of [`Key::open`] and, without a
/// source, of [`Key::open_in_place`]: the tests give it one that makes mistakes.
fn self_test_digest_with(
    kernel: Kernel,
    open: impl Fn(&Key, [u8; 12], &[u8], Option<&[u8]>, &mut [u8], &[u8; 16]) -> bool,
) -> Option<[u8; 32]> {
    let keys = [
        Key::with_kernel(kernel, &SELF_TEST_KEYS[0])?,
        Key::with_kernel(kernel, &SELF_TEST_KEYS[1])?,
    ];
    let mut digest = super::blake3::Hasher::new();
    let mut nonce = [0x5au8; 12];
    for (n, &(len, aad_len)) in SELF_TEST_CASES.iter().enumerate() {
        let key = &keys[n % 2];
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
        if !open(key, nonce, &aad, Some(&cipher), &mut out, &tag) || out != plain {
            return None;
        }
        if !open(key, nonce, &aad, None, &mut in_place, &tag) || in_place != plain {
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
        if open(key, nonce, &aad, Some(&cipher), &mut stale, &bad_tag)
            || stale.iter().any(|&b| b != 0)
        {
            return None;
        }
        if len > 0 {
            stale.fill(0xa5);
            if open(key, nonce, &aad, Some(&bad_cipher), &mut stale, &tag)
                || stale.iter().any(|&b| b != 0)
            {
                return None;
            }
            let mut buf = bad_cipher.clone();
            if open(key, nonce, &aad, None, &mut buf, &tag) || buf != bad_cipher {
                return None;
            }
        }
        let mut buf = cipher.clone();
        if open(key, nonce, &aad, None, &mut buf, &bad_tag) || buf != cipher {
            return None;
        }
    }
    Some(digest.finalize())
}

/// Known-answer test of one kernel on this machine: the GCM specification's
/// test case 16 byte for byte, then the pinned digest over
/// [`SELF_TEST_CASES`]. Runs once per process, before a kernel is first used
/// (280 000 to 440 000 instructions, by kernel).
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
