//! The table of implementations and the choice between them.

use crate::soft;
use core::fmt;
use core::sync::atomic::{AtomicU8, Ordering};

/// A 96-bit nonce as two little-endian words, bytes 0..8 and 8..12.
///
/// The caller assembles a nonce from small fields. As an array it would go to
/// the kernel through memory, written in pieces and read back as a vector,
/// which a processor cannot forward from its store buffer (about 18 cycles on
/// Zen 3, a tenth of a small packet); as two integers it stays in registers.
pub(crate) type Nonce = (u64, u32);

/// See [`Nonce`].
#[inline(always)]
pub(crate) fn nonce_words(n: [u8; 12]) -> Nonce {
    (
        u64::from_le_bytes([n[0], n[1], n[2], n[3], n[4], n[5], n[6], n[7]]),
        u32::from_le_bytes([n[8], n[9], n[10], n[11]]),
    )
}

/// The lengths in bits, of which GCM's last block is made (SP 800-38D §7.1, step
/// 5): 64 bits each. Every kernel takes them from here.
#[inline(always)]
pub(crate) fn bit_lengths(aad_len: usize, len: usize) -> (u64, u64) {
    ((aad_len as u64) * 8, (len as u64) * 8)
}

/// The key material of one key. Which field is initialised depends on the
/// [`Ops`] that set it up. Every field is plain data that owns nothing, and all
/// zeroes is a value of each.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union Store {
    #[cfg(any(
        all(
            target_arch = "aarch64",
            target_endian = "little",
            target_feature = "neon"
        ),
        all(
            any(target_arch = "x86", target_arch = "x86_64"),
            target_feature = "sse2"
        ),
    ))]
    pub(crate) fast: crate::accel::KeyData,
    pub(crate) soft: soft::KeyData,
}

// SAFETY: a union of plain data, of which all zeroes is a valid value, that owns
// nothing.
unsafe impl secret_bytes::Plain for Store {}

/// The entry points of one implementation.
///
/// They may be called only on a CPU that supports the kernel they belong to
/// (`Imp::supported`), and with a [`Store`] that was set up by the same `Ops`.
#[allow(clippy::type_complexity)]
pub(crate) struct Ops {
    /// Expands `key` into the store, which holds zeroes and is valid for writes,
    /// and overwrites what it put on the stack before it returns.
    pub(crate) setup: unsafe fn(store: *mut Store, key: &[u8; 32]),
    /// How many bytes at the start of the store `setup` may write: the field of
    /// the union that the kernel uses. The rest keeps the zeroes it was given.
    pub(crate) used: usize,
    /// Encrypts `len` bytes from `src` to `dst` and returns the tag. `src`
    /// must be valid for reads and `dst` for writes of `len` bytes, the two
    /// identical or disjoint, and the lengths within GCM's limits.
    pub(crate) seal: unsafe fn(&Store, Nonce, &[u8], *const u8, *mut u8, usize) -> [u8; 16],
    /// Decrypts `len` bytes from `src` to `dst` and verifies the tag; the
    /// contract is that of `seal`. On `false`, `dst` is as it was if it is
    /// `src`, and all zeroes if not.
    pub(crate) open: unsafe fn(&Store, Nonce, &[u8], *const u8, *mut u8, usize, &[u8; 16]) -> bool,
    /// Test support, see `gcm::keystream`.
    #[cfg(test)]
    pub(crate) keystream: unsafe fn(&Store, Nonce, usize, u64, &mut Vec<[u8; 16]>) -> Vec<[u8; 16]>,
}

/// What a [`Kernel`] points to.
pub(crate) struct Imp {
    pub(crate) name: &'static str,
    /// Whether the automatic choice considers it on this CPU, which supports it.
    pub(crate) automatic: fn() -> bool,
    /// Whether this CPU has every instruction the kernel uses.
    pub(crate) supported: fn() -> bool,
    pub(crate) ops: Ops,
}

#[cfg(any(
    all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ),
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ),
))]
use crate::accel::KERNELS;
#[cfg(not(any(
    all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ),
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ),
)))]
static KERNELS: [&Imp; 0] = [];

/// One of this crate's implementations of AES-256-GCM. They all compute the same
/// bytes.
///
/// | name                     | target  | CPU features                         | automatic |
/// |--------------------------|---------|--------------------------------------|-----------|
/// | `vaes-vpclmulqdq-avx512` | x86_64  | AVX-512F/BW/VL, VAES, VPCLMULQDQ, BMI2 (AMD from Zen 4, Intel servers from Ice Lake) | on Zen 5 |
/// | `vaes-vpclmulqdq-avx2`   | x86_64  | AVX2, VAES, VPCLMULQDQ (AMD from Zen 3, Intel from Ice Lake) | yes |
/// | `vaes-avx2`              | x86_64  | AVX2, VAES, PCLMULQDQ                | yes       |
/// | `aesni-avx`              | x86_64, x86 | AES-NI, PCLMULQDQ, AVX               | yes       |
/// | `aesni`                  | x86_64, x86 | AES-NI, PCLMULQDQ, SSSE3, SSE4.1     | yes       |
/// | `neon-aes`               | aarch64 | NEON, AES, PMULL                     | yes       |
/// | `neon-aes-eor3`          | aarch64 | NEON, AES, PMULL, SHA3 (for `EOR3`)  | no        |
/// | `bitsliced-avx2-pclmulqdq` | x86_64 | AVX2, PCLMULQDQ: bitsliced AES on 16 blocks | yes |
/// | `bitsliced-avx2`         | x86_64  | AVX2: bitsliced AES, GHASH with integer multiplications | yes |
/// | `bitsliced-ssse3-pclmulqdq` | x86_64 | SSSE3, PCLMULQDQ: bitsliced AES on 8 blocks | yes |
/// | `bitsliced-ssse3`        | x86_64  | SSSE3: bitsliced AES, GHASH with integer multiplications | yes |
/// | `portable`               | any     | none: bitsliced AES, GHASH with integer multiplications | yes, last |
///
/// The `bitsliced-*` kernels and `portable` use no AES instruction; where the
/// processor has AES-NI they come after the kernels that use it, so they run
/// there only if they are asked for, or if all of those fail their self-test.
///
/// `vaes-vpclmulqdq-avx512` is chosen automatically only on AMD family 0x1A,
/// Zen 5, the one it was measured on. Zen 4 splits 512-bit vectors in two, and
/// some Intel processors lower their clock while such vectors are in use. It
/// runs there too, if it is asked for.
///
/// `new` picks one by itself, so most programs never name this type. It is
/// there to report which kernel runs, and to force one in a test or a
/// measurement:
///
/// ```
/// use aes_gcm_simd::{Aes256Gcm, Kernel};
///
/// println!("AES-GCM runs on {}", Kernel::selected());
/// let tag = Aes256Gcm::new(&[7; 32]).seal_in_place([0; 12], b"", &mut [1, 2, 3]);
/// for kernel in Kernel::all().filter(|k| k.is_supported()) {
///     let key = Aes256Gcm::with_kernel(kernel, &[7; 32]).unwrap();
///     assert_eq!(key.seal_in_place([0; 12], b"", &mut [1, 2, 3]), tag);
/// }
/// ```
///
/// This crate does not read the environment. A program that wants a switch can
/// feed a name to [`Kernel::from_name`] and check the result with
/// [`Kernel::self_test`].
#[derive(Clone, Copy)]
pub struct Kernel(&'static Imp);

/// The process-wide choice as an index into [`Kernel::all`], plus one; 0 until
/// the first key is built.
static SELECTED: AtomicU8 = AtomicU8::new(0);

impl Kernel {
    /// The implementation without instructions of a particular CPU: AES in a
    /// bitsliced form and GHASH with integer multiplications, both in constant
    /// time, written for this crate.
    pub const PORTABLE: Kernel = Kernel(&soft::KERNEL);

    /// Every kernel compiled for this target, in order of preference, whether
    /// or not this CPU supports it. The last one is [`Kernel::PORTABLE`].
    pub fn all() -> impl Iterator<Item = Kernel> {
        KERNELS
            .iter()
            .chain(soft::KERNELS.iter())
            .copied()
            .map(Kernel)
            .chain([Kernel::PORTABLE])
    }

    /// The kernel that `new` uses in this process.
    ///
    /// The choice is made once, on the first call or with the first key: the
    /// first automatic kernel, in the order of [`Kernel::all`], that this CPU
    /// supports and that passes [`Kernel::self_test`]. A kernel that computes
    /// anything but the expected bytes is therefore never used unless it is
    /// asked for by name.
    ///
    /// # Panics
    ///
    /// If no kernel passes, [`Kernel::PORTABLE`] neither. Then the compiler, the
    /// processor or an emulator has made a mistake, and there is nothing to
    /// encrypt with.
    #[must_use]
    pub fn selected() -> Kernel {
        // Two threads may both find nothing here; both compute the same.
        let index = SELECTED.load(Ordering::Relaxed);
        match Self::all().nth(usize::from(index).wrapping_sub(1)) {
            Some(kernel) => kernel,
            None => Self::select(),
        }
    }

    #[cold]
    fn select() -> Kernel {
        let (index, kernel) = Self::first_sound(Self::all());
        SELECTED.store(index as u8 + 1, Ordering::Relaxed);
        kernel
    }

    /// The first of `kernels` that is automatic here and passes its self-test, and
    /// its index. The kernels are a parameter so that the tests can put one there
    /// that makes mistakes.
    ///
    /// # Panics
    ///
    /// If there is none.
    pub(crate) fn first_sound(kernels: impl Iterator<Item = Kernel>) -> (usize, Kernel) {
        kernels
            .enumerate()
            .find(|(_, k)| k.is_automatic() && k.self_test())
            .expect("no implementation of AES-GCM passes its self-test on this machine")
    }

    /// A kernel that is in no table, for a test to make mistakes with.
    #[cfg(test)]
    pub(crate) fn made_up(imp: &'static Imp) -> Kernel {
        Kernel(imp)
    }

    /// Whether the automatic choice considers this kernel on this CPU.
    pub(crate) fn is_automatic(self) -> bool {
        self.is_supported() && (self.0.automatic)()
    }

    /// The kernel's name, as in the table above.
    #[must_use]
    pub fn name(self) -> &'static str {
        self.0.name
    }

    /// The kernel with this name, if it is compiled for this target.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Kernel> {
        Self::all().find(|k| k.name() == name)
    }

    /// Whether this CPU has the instructions the kernel uses, detected at run
    /// time.
    #[must_use]
    pub fn is_supported(self) -> bool {
        (self.0.supported)()
    }

    /// Runs known-answer tests on this kernel: test cases of the GCM
    /// specification, a set of messages that takes every route through the
    /// code, and forgeries that must be refused. `false` if any result is wrong
    /// or if this CPU does not support the kernel.
    ///
    /// The automatic choice does this by itself, once per process.
    #[must_use]
    pub fn self_test(self) -> bool {
        self.is_supported() && crate::self_test::passes(self)
    }

    /// The entry points.
    #[inline(always)]
    pub(crate) fn ops(self) -> &'static Ops {
        &self.0.ops
    }
}

impl PartialEq for Kernel {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self.0, other.0)
    }
}

impl Eq for Kernel {}

impl fmt::Debug for Kernel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Kernel({})", self.0.name)
    }
}

impl fmt::Display for Kernel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.0.name)
    }
}
