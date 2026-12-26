//! Overwriting registers.

/// Overwrites the registers in which the functions that were called may have left
/// something: all vector registers, whole, and the others that a function need not give
/// back as it found them. On x86-64 and AArch64; on other processors, and in Miri, it
/// does nothing.
///
/// Memory that was wiped is not all: raw bytes of a key that was copied may still be in
/// a vector register long after, as few functions use all of them. A signal has the
/// kernel write them to the stack. Call this last, after [`crate::with_clean_stack`],
/// with nothing after it that reads a secret again.
///
/// It is a few dozen instructions that each zero a register, of which there are none in
/// the source: the `asm!` blocks are empty and ask for zeroes in registers that they name.
/// `asm!` cannot name one of them, the mask register `k0` of AVX-512. There the compiler
/// is asked for a mask that is zero, and takes the first register that is free, which is
/// that one: `tests/registers.rs` finds out whether it was.
/// SVE registers above their lowest 128 bits are left alone, as nothing here uses them,
/// and so are those that a function gives back as it found them: what is in there is the
/// caller's. On AArch64, x18 is wiped where it is a scratch register (Linux, the BSDs and
/// others), and left alone where it belongs to the system (Apple, Android, Windows and a
/// few more), where no function may use it.
#[inline(always)]
pub fn wipe_registers() {
    #[cfg(all(not(miri), target_arch = "x86_64"))]
    x86_64::wipe();
    #[cfg(all(not(miri), target_arch = "aarch64"))]
    aarch64::wipe();
}

#[cfg(all(not(miri), target_arch = "x86_64"))]
mod x86_64 {
    use core::arch::asm;
    use core::arch::x86_64::{
        __m128i, __m256i, __m512i, _mm256_setzero_si256, _mm512_setzero_si512,
        _mm512_test_epi32_mask,
    };

    #[inline(always)]
    pub(super) fn wipe() {
        if std::is_x86_feature_detected!("avx512f") {
            // SAFETY: the processor has AVX-512F.
            unsafe { avx512() }
        } else if std::is_x86_feature_detected!("avx") {
            // SAFETY: the processor has AVX.
            unsafe { avx() }
        } else {
            sse2();
        }
        general();
    }

    /// Zeroes in all registers that are named, of the type of the value.
    macro_rules! zeroes {
        ($zero:expr => $($register:tt)*) => {
            // SAFETY: there is no instruction in it.
            unsafe {
                asm!("", $(in($register) $zero,)* options(nomem, nostack, preserves_flags));
            }
        };
    }

    #[target_feature(enable = "avx512f")]
    fn avx512() {
        let zero: __m512i = _mm512_setzero_si512();
        // `k0`. What writes a mask register clears all of its 64 bits.
        let mut vector = zero;
        // SAFETY: there is no instruction in it, only a comment. It keeps the compiler
        // from knowing the mask without asking the processor.
        unsafe {
            asm!("/* {0} */", inout(zmm_reg) vector, options(nomem, nostack, preserves_flags));
        }
        let mask = u64::from(_mm512_test_epi32_mask(vector, vector));
        // SAFETY: as above. It keeps the compiler from leaving out the mask.
        unsafe {
            asm!("/* {0} */", in(reg) mask, options(nomem, nostack, preserves_flags));
        }
        zeroes!(zero => "zmm0" "zmm1" "zmm2" "zmm3" "zmm4" "zmm5" "zmm6" "zmm7"
            "zmm8" "zmm9" "zmm10" "zmm11" "zmm12" "zmm13" "zmm14" "zmm15"
            "zmm16" "zmm17" "zmm18" "zmm19" "zmm20" "zmm21" "zmm22" "zmm23"
            "zmm24" "zmm25" "zmm26" "zmm27" "zmm28" "zmm29" "zmm30" "zmm31");
        zeroes!(0u16 => "k1" "k2" "k3" "k4" "k5" "k6" "k7");
    }

    #[target_feature(enable = "avx")]
    fn avx() {
        let zero: __m256i = _mm256_setzero_si256();
        zeroes!(zero => "ymm0" "ymm1" "ymm2" "ymm3" "ymm4" "ymm5" "ymm6" "ymm7"
            "ymm8" "ymm9" "ymm10" "ymm11" "ymm12" "ymm13" "ymm14" "ymm15");
    }

    fn sse2() {
        // SAFETY: all zeroes are a vector.
        let zero: __m128i = unsafe { core::mem::zeroed() };
        zeroes!(zero => "xmm0" "xmm1" "xmm2" "xmm3" "xmm4" "xmm5" "xmm6" "xmm7"
            "xmm8" "xmm9" "xmm10" "xmm11" "xmm12" "xmm13" "xmm14" "xmm15");
    }

    #[inline(always)]
    fn general() {
        zeroes!(0u64 => "rax" "rcx" "rdx" "rsi" "rdi" "r8" "r9" "r10" "r11");
    }
}

#[cfg(all(not(miri), target_arch = "aarch64"))]
mod aarch64 {
    use core::arch::aarch64::uint64x2_t;
    use core::arch::asm;

    /// Not inlined: a function gives the lower halves of v8 to v15 back as it found them,
    /// so the compiler saves and restores those here.
    #[inline(never)]
    pub(super) fn wipe() {
        // SAFETY: all zeroes are a vector.
        let zero: uint64x2_t = unsafe { core::mem::zeroed() };
        macro_rules! zeroes {
            ($zero:expr => $($register:tt)*) => {
                // SAFETY: there is no instruction in it.
                unsafe {
                    asm!("", $(in($register) $zero,)* options(nomem, nostack, preserves_flags));
                }
            };
        }
        zeroes!(zero => "v0" "v1" "v2" "v3" "v4" "v5" "v6" "v7"
            "v8" "v9" "v10" "v11" "v12" "v13" "v14" "v15"
            "v16" "v17" "v18" "v19" "v20" "v21" "v22" "v23"
            "v24" "v25" "v26" "v27" "v28" "v29" "v30" "v31");
        zeroes!(0u64 => "x0" "x1" "x2" "x3" "x4" "x5" "x6" "x7" "x8" "x9" "x10"
            "x11" "x12" "x13" "x14" "x15" "x16" "x17");
        // x18 belongs to the system on some targets, and Rust refuses it there; on the
        // others, Linux among them, it is a scratch register like x17, and the compiler
        // keeps values of the work in it (a limb of the public key, on 25 December 2026).
        // The targets left out are exactly those for which the compiler said "x18 is a
        // reserved register on this target", of all 111 AArch64 targets of the nightly
        // of 23 December 2026 and of Rust 1.92: wherever x18 can be named here, the
        // compiler may write to it in any function, so zeroing it is as safe as that.
        // With `-Zfixed-x18` (for a shadow call stack) the compiler refuses this line.
        #[cfg(not(any(
            target_vendor = "apple",
            target_os = "android",
            target_os = "windows",
            target_os = "fuchsia",
            target_os = "trusty",
            target_os = "uefi",
            target_os = "vxworks",
            target_env = "ohos"
        )))]
        zeroes!(0u64 => "x18");
    }
}
