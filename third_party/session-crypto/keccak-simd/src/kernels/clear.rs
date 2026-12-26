//! Zeroes in the registers, at the end of every kernel.
//!
//! Without that they keep most of the states, and words of the message that were
//! copied last before the kernel. The next thing that saves registers, a signal or a
//! panic, writes them to memory that nobody wipes, and from a whole state the input can
//! be computed back.
//!
//! These are all the registers that a function may change without restoring them, not
//! only those that the kernel uses. The others have the caller's values again when the
//! kernel returns. What an operation does after its last kernel, copying the output,
//! leaves words of that output in registers; see the README.

#[cfg(target_arch = "aarch64")]
use core::arch::aarch64::vdupq_n_u64;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::{_mm256_setzero_si256, _mm512_setzero_si512, _mm_setzero_si128};

/// Puts `$zero` into every register named, and the compiler cannot leave that out: for
/// all it knows, the empty block reads them. It may also read any memory, so that all
/// that was to be written is written before.
macro_rules! zeroes {
    ($zero:expr, $($register:tt)*) => {{
        let zero = $zero;
        // Miri has no `asm!`, and no registers.
        #[cfg(miri)]
        let _ = zero;
        #[cfg(not(miri))]
        // SAFETY: there is no instruction in the block.
        unsafe {
            core::arch::asm!(
                "", $(in($register) zero,)* options(readonly, nostack, preserves_flags)
            );
        }
    }};
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn general() {
    zeroes!(0u64, "rax" "rcx" "rdx" "rsi" "rdi" "r8" "r9" "r10" "r11");
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[inline]
fn sse2() {
    zeroes!(_mm_setzero_si128(),
            "xmm0" "xmm1" "xmm2" "xmm3" "xmm4" "xmm5" "xmm6" "xmm7"
            "xmm8" "xmm9" "xmm10" "xmm11" "xmm12" "xmm13" "xmm14" "xmm15");
}

/// The general registers, and the vector registers of every x86-64: bytes are copied with
/// those.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(super) fn after_scalar() {
    general();
    // SAFETY: every x86-64 processor has SSE2.
    unsafe { sse2() };
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
pub(super) fn after_avx2() {
    general();
    zeroes!(_mm256_setzero_si256(),
            "ymm0" "ymm1" "ymm2" "ymm3" "ymm4" "ymm5" "ymm6" "ymm7"
            "ymm8" "ymm9" "ymm10" "ymm11" "ymm12" "ymm13" "ymm14" "ymm15");
}

/// All of each, also after the kernels that use only a part: it is as many instructions.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[inline]
pub(super) fn after_avx512() {
    general();
    zeroes!(_mm512_setzero_si512(),
            "zmm0" "zmm1" "zmm2" "zmm3" "zmm4" "zmm5" "zmm6" "zmm7"
            "zmm8" "zmm9" "zmm10" "zmm11" "zmm12" "zmm13" "zmm14" "zmm15"
            "zmm16" "zmm17" "zmm18" "zmm19" "zmm20" "zmm21" "zmm22" "zmm23"
            "zmm24" "zmm25" "zmm26" "zmm27" "zmm28" "zmm29" "zmm30" "zmm31");
}

/// Without x18 on the systems that keep it for themselves: there the compiler does not
/// use it, and `asm!` does not take it. The list was compared with what rustc (nightly of
/// 22 December 2026) says for each of its targets for AArch64. On all others, Linux and
/// the BSDs, it is a register like any other, and the scalar kernel uses it: under
/// qemu-user, `tests/residue.rs` found words of the states in the frame of a signal.
///
/// If a system is missing in the list, this does not compile there. Nor does it in a build
/// with `-Zfixed-x18`, which no `cfg` tells of.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn general() {
    zeroes!(0u64, "x0" "x1" "x2" "x3" "x4" "x5" "x6" "x7" "x8"
            "x9" "x10" "x11" "x12" "x13" "x14" "x15" "x16" "x17");
    #[cfg(not(any(
        target_vendor = "apple",
        windows,
        target_os = "uefi",
        target_os = "android",
        target_env = "ohos",
        target_os = "fuchsia",
        target_os = "trusty",
        target_os = "vxworks",
    )))]
    zeroes!(0u64, "x18");
}

/// Without v8 to v15, of which half is the caller's: the scalar kernel does not use them,
/// and would have to save them.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[inline]
fn neon() {
    zeroes!(vdupq_n_u64(0),
            "v0" "v1" "v2" "v3" "v4" "v5" "v6" "v7" "v16" "v17" "v18" "v19" "v20" "v21"
            "v22" "v23" "v24" "v25" "v26" "v27" "v28" "v29" "v30" "v31");
}

/// The general registers, and the vector registers: bytes are copied with those.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub(super) fn after_scalar() {
    general();
    // SAFETY: every system for AArch64 that has a standard library needs NEON.
    unsafe { neon() };
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[inline]
pub(super) fn after_neon() {
    general();
    zeroes!(vdupq_n_u64(0),
            "v0" "v1" "v2" "v3" "v4" "v5" "v6" "v7" "v8" "v9" "v10" "v11" "v12" "v13"
            "v14" "v15" "v16" "v17" "v18" "v19" "v20" "v21" "v22" "v23" "v24" "v25"
            "v26" "v27" "v28" "v29" "v30" "v31");
}
