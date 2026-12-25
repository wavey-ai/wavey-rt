//! Implementation levels and one-time runtime detection.

use crate::selftest::self_test;
use core::sync::atomic::{AtomicU8, Ordering};

/// A kernel implementation. Every level computes byte-identical results; they
/// differ only in speed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
#[non_exhaustive]
pub enum Level {
    /// Portable split-nibble table code, one byte at a time.
    Scalar = 1,
    /// aarch64 NEON `tbl` kernels (baseline on every aarch64 target with
    /// hardware floating point).
    Neon = 2,
    /// x86 SSSE3 `pshufb` kernels, 16 bytes per vector.
    Ssse3 = 3,
    /// x86 AVX2 `vpshufb` kernels, 32 bytes per vector.
    Avx2 = 4,
    /// x86 GFNI `vgf2p8affineqb` on 256-bit vectors, for CPUs without AVX-512.
    Gfni = 5,
    /// x86 GFNI on 512-bit vectors with masked tails (AVX-512F/BW/VL). The
    /// default on AMD Zen 5 (family 1Ah), opt-in elsewhere: see [`detect`].
    Gfni512 = 6,
    /// [`Level::Neon`] plus a carry-less-multiply kernel with deferred
    /// reduction for sums of 20 or more sources of 512 bytes or more
    /// (baseline NEON instructions). The default on Apple targets only.
    NeonClmul = 7,
    /// x86 GFNI on 256-bit vectors with the AVX-512VL encodings: three-input
    /// XOR and masked tails, but no 512-bit register, neither in the kernels
    /// nor in the code that drives them. (Nothing here can keep that promise in
    /// a program compiled with AVX-512 switched on throughout, as by
    /// `-C target-cpu=native`: the compiler then chooses vector widths itself.)
    GfniVl = 8,
}

impl Level {
    /// Every level, slowest first. Later versions may have more of them.
    pub const ALL: &'static [Level] = &[
        Level::Scalar,
        Level::Neon,
        Level::NeonClmul,
        Level::Ssse3,
        Level::Avx2,
        Level::Gfni,
        Level::GfniVl,
        Level::Gfni512,
    ];

    /// Lower-case name, as accepted by [`Level::from_name`].
    pub const fn name(self) -> &'static str {
        match self {
            Level::Scalar => "scalar",
            Level::Neon => "neon",
            Level::Ssse3 => "ssse3",
            Level::Avx2 => "avx2",
            Level::Gfni => "gfni",
            Level::GfniVl => "gfni-vl",
            Level::Gfni512 => "gfni512",
            Level::NeonClmul => "neon-clmul",
        }
    }

    /// Parses a name produced by [`Level::name`].
    pub fn from_name(name: &str) -> Option<Level> {
        Level::ALL.iter().copied().find(|l| l.name() == name)
    }

    /// Whether this CPU (and operating system) can run the level.
    pub fn is_supported(self) -> bool {
        match self {
            Level::Scalar => true,
            Level::Neon | Level::NeonClmul => {
                cfg!(all(target_arch = "aarch64", target_feature = "neon"))
            }
            #[cfg(all(
                any(target_arch = "x86", target_arch = "x86_64"),
                target_feature = "sse2"
            ))]
            Level::Ssse3 => is_x86_feature_detected!("ssse3"),
            #[cfg(all(
                any(target_arch = "x86", target_arch = "x86_64"),
                target_feature = "sse2"
            ))]
            Level::Avx2 => is_x86_feature_detected!("avx2"),
            #[cfg(all(
                any(target_arch = "x86", target_arch = "x86_64"),
                target_feature = "sse2"
            ))]
            Level::Gfni => is_x86_feature_detected!("avx2") && is_x86_feature_detected!("gfni"),
            #[cfg(all(
                any(target_arch = "x86", target_arch = "x86_64"),
                target_feature = "sse2"
            ))]
            Level::GfniVl | Level::Gfni512 => {
                is_x86_feature_detected!("avx512f")
                    && is_x86_feature_detected!("avx512bw")
                    && is_x86_feature_detected!("avx512vl")
                    && is_x86_feature_detected!("avx2")
                    && is_x86_feature_detected!("gfni")
            }
            #[allow(unreachable_patterns)]
            _ => false,
        }
    }

    #[inline(always)]
    fn from_u8(v: u8) -> Level {
        match v {
            2 => Level::Neon,
            3 => Level::Ssse3,
            4 => Level::Avx2,
            5 => Level::Gfni,
            6 => Level::Gfni512,
            7 => Level::NeonClmul,
            8 => Level::GfniVl,
            _ => Level::Scalar,
        }
    }
}

/// The levels this CPU supports, slowest first.
pub fn supported_levels() -> impl Iterator<Item = Level> {
    Level::ALL.iter().copied().filter(|l| l.is_supported())
}

/// The level chosen for this CPU when [`set_level`] has not been called: the
/// first of the order below that the CPU supports and that passes
/// [`self_test`].
///
/// - **x86**: [`Level::Gfni512`] on AMD family 1Ah (Zen 5) only, then
///   [`Level::GfniVl`], [`Level::Gfni`], [`Level::Avx2`], [`Level::Ssse3`].
///   The GFNI kernels were tuned on one CPU, an AMD EPYC 9845 (Zen 5c); that
///   the rest of its family agrees is an assumption, and later families are
///   not assumed. 512-bit vectors stay opt-in everywhere else, because some
///   Intel CPUs lower their clock, or stall while they power up, when wide
///   vectors are used now and then. The 256-bit GFNI levels are chosen
///   wherever they exist, although no other CPU was measured: they replace the
///   six instructions of a table lookup with one.
/// - **aarch64**: [`Level::NeonClmul`] on Apple targets only, the one core
///   family its thresholds were tuned on; [`Level::Neon`] elsewhere.
/// - [`Level::Scalar`] where nothing else applies.
pub fn detect() -> Level {
    choose(Level::is_supported, self_test, cpuid)
}

/// The rule behind [`detect`], as a function of what is known about the CPU:
/// which levels it supports, which of those pass the self-test, and its CPUID
/// vendor and signature. `cpuid` is only called where [`Level::Gfni512`] is
/// supported: the instruction traps in a virtual machine, and elsewhere the
/// answer cannot matter.
pub(crate) fn choose(
    supported: impl Fn(Level) -> bool,
    passes: impl Fn(Level) -> bool,
    cpuid: impl Fn() -> (Vendor, u32),
) -> Level {
    let neon = if cfg!(target_vendor = "apple") {
        Level::NeonClmul
    } else {
        Level::Neon
    };
    let wide_by_default = || {
        let (vendor, signature) = cpuid();
        wide_vectors_for(vendor, signature)
    };
    [
        Level::Gfni512,
        Level::GfniVl,
        Level::Gfni,
        Level::Avx2,
        Level::Ssse3,
        neon,
    ]
    .into_iter()
    .filter(|&l| supported(l))
    .filter(|&l| l != Level::Gfni512 || wide_by_default())
    .find(|&l| passes(l))
    .unwrap_or(Level::Scalar)
}

/// The vendor string of CPUID leaf 0: `ebx`, `edx`, `ecx`.
pub(crate) type Vendor = (u32, u32, u32);

/// Vendor and signature (leaf 1 `eax`) of this CPU, which must have AVX-512.
#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    target_feature = "sse2",
    not(miri)
))]
fn cpuid() -> (Vendor, u32) {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::__cpuid;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::__cpuid;
    // SAFETY: a CPU with AVX-512 has the CPUID instruction, and leaves 0 and 1
    // exist on every CPU that has it. (Newer compilers declare it safe.)
    #[allow(unused_unsafe)]
    let (vendor, signature) = unsafe { (__cpuid(0), __cpuid(1).eax) };
    ((vendor.ebx, vendor.edx, vendor.ecx), signature)
}

/// No vendor: there is no 512-bit level on this target, or Miri is running,
/// which cannot execute CPUID.
#[cfg(not(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    target_feature = "sse2",
    not(miri)
)))]
fn cpuid() -> (Vendor, u32) {
    ((0, 0, 0), 0)
}

/// Whether 512-bit vectors are the default on the CPU with this CPUID vendor
/// and signature: on AMD family 1Ah and nothing else. One member of it was
/// measured, without slowing anything beside it; families after it are
/// unknown, so they wait on [`Level::GfniVl`] until someone measures them.
pub(crate) fn wide_vectors_for(vendor: Vendor, signature: u32) -> bool {
    amd_family(vendor, signature) == 0x1A
}

/// The CPU family encoded in CPUID leaf 1 `eax`, or 0 unless the vendor string
/// (leaf 0 `ebx`, `edx`, `ecx`) is `AuthenticAMD`.
pub(crate) fn amd_family(vendor: Vendor, sig: u32) -> u32 {
    let amd = (
        u32::from_le_bytes(*b"Auth"),
        u32::from_le_bytes(*b"enti"),
        u32::from_le_bytes(*b"cAMD"),
    );
    if vendor != amd {
        return 0;
    }
    let base = (sig >> 8) & 0xF;
    // The extended field only counts on top of a saturated base family.
    if base == 0xF {
        base + ((sig >> 20) & 0xFF)
    } else {
        base
    }
}

/// The active level of a process, or `0` until the first use. A type, so that
/// a test can have one that no other test touches.
pub(crate) struct Active(AtomicU8);

impl Active {
    pub(crate) const fn new() -> Active {
        Active(AtomicU8::new(0))
    }

    /// The active level, chosen by `detect` if there is none yet.
    #[inline(always)]
    pub(crate) fn get(&self, detect: impl FnOnce() -> Level) -> Level {
        let v = self.0.load(Ordering::Relaxed);
        if v == 0 {
            return self.init(detect);
        }
        // Only levels that passed the self-test, and so are supported, are stored.
        Level::from_u8(v)
    }

    #[cold]
    #[inline(never)]
    fn init(&self, detect: impl FnOnce() -> Level) -> Level {
        let lv = detect();
        // A concurrent `set` wins over auto-detection.
        match self
            .0
            .compare_exchange(0, lv as u8, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => lv,
            Err(cur) => Level::from_u8(cur),
        }
    }

    /// Makes `level` the active one if it `passes`; reports whether it did.
    pub(crate) fn set(&self, level: Level, passes: impl FnOnce(Level) -> bool) -> bool {
        let ok = passes(level);
        if ok {
            self.0.store(level as u8, Ordering::Relaxed);
        }
        ok
    }

    pub(crate) fn resolved(&self) -> bool {
        self.0.load(Ordering::Relaxed) != 0
    }
}

static LEVEL: Active = Active::new();

/// The level every kernel in this crate currently dispatches to.
///
/// Chosen by [`detect`] on first use and cached; each call afterwards is one
/// relaxed atomic load. The first call in a process also runs [`self_test`],
/// some microseconds of work. A program that cares about the latency of its
/// first real call can make this one at start-up.
#[inline(always)]
pub fn level() -> Level {
    LEVEL.get(detect)
}

/// Whether [`level`] has already been resolved in this process, by a first
/// use or by [`set_level`], so that the next kernel call does no one-time
/// work.
#[inline]
pub fn level_resolved() -> bool {
    LEVEL.resolved()
}

/// Sets the level used from now on by every thread. Returns `false`, and
/// changes nothing, if this CPU does not support `level` or the level fails
/// [`self_test`] on it.
///
/// Safe to call at any time, also while other threads are inside a kernel:
/// all levels produce identical bytes.
///
/// ```
/// use gf256_simd::{level, set_level, Level};
///
/// // Opt in to GFNI where the CPU has it, keep the default elsewhere.
/// if set_level(Level::Gfni) {
///     assert_eq!(level(), Level::Gfni);
/// }
/// ```
pub fn set_level(level: Level) -> bool {
    LEVEL.set(level, self_test)
}
