//! What is left in the registers. Run it with `--release`.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]

use secret_bytes::wipe_registers;
use test_support::registers::left_in_registers;

/// More vectors than there are registers, all different.
const SECRETS: [[u64; 256]; 2] = {
    let mut all = [[0; 256]; 2];
    let mut i = 0;
    while i < 512 {
        all[i / 256][i % 256] = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        i += 1;
    }
    all
};

/// Reads the secret into as many registers as the compiler will use.
#[inline(always)]
fn sums(secret: &[u64; 256], out: &mut [u64; 64]) {
    for i in 0..64 {
        out[i] = out[i]
            .wrapping_add(secret[i] ^ secret[64 + i])
            .wrapping_add(secret[128 + i] ^ secret[192 + i]);
    }
}

#[inline(never)]
fn portable(secret: &[u64; 256], out: &mut [u64; 64]) {
    sums(secret, out);
}

/// Puts the secret into the registers for integers, by name.
#[inline(never)]
fn general(secret: &[u64; 256]) {
    macro_rules! load {
        ($($register:tt)*) => {
            let mut words = secret.iter();
            // SAFETY: there is no instruction in it.
            unsafe {
                core::arch::asm!("", $(in($register) *words.next().unwrap(),)*
                    options(nomem, nostack, preserves_flags));
            }
        };
    }
    #[cfg(target_arch = "x86_64")]
    load!("rax" "rcx" "rdx" "rsi" "rdi" "r8" "r9" "r10" "r11");
    #[cfg(target_arch = "aarch64")]
    load!("x0" "x1" "x2" "x3" "x4" "x5" "x6" "x7" "x8" "x9" "x10" "x11" "x12" "x13" "x14"
        "x15" "x16" "x17");
    // Where it is not the system's: see `wipe` in src/registers.rs. The compiler keeps
    // values in it there, and has been seen to leave a secret in it.
    #[cfg(all(target_arch = "aarch64", target_os = "linux", not(target_env = "ohos")))]
    load!("x18");
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
fn avx512(secret: &[u64; 256], out: &mut [u64; 64]) {
    // With their names, as the compiler takes the ones from 16 on last, and those are the
    // ones that `vzeroupper` does not touch.
    // SAFETY: there is no instruction in it.
    unsafe {
        let zmm: [core::arch::x86_64::__m512i; 4] =
            core::ptr::read_unaligned(secret.as_ptr().cast());
        core::arch::asm!("", in("zmm0") zmm[0], in("zmm15") zmm[1], in("zmm16") zmm[2],
            in("zmm31") zmm[3], in("k5") secret[0] as u16, options(nomem, nostack, preserves_flags));
    }
    sums(secret, out);
}

/// Leaves 64 bits of the secret in the mask register `k0`, which `asm!` cannot name: the
/// compiler takes it first. Nothing else is left by it that is not wiped as above.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
fn mask(secret: &[u64; 256], out: &mut u64) {
    use core::arch::x86_64::{__m512i, _mm512_movepi8_mask};
    // SAFETY: the secret has as many bytes, and any are a vector.
    let bytes: __m512i = unsafe { core::ptr::read_unaligned(secret.as_ptr().cast()) };
    *out = _mm512_movepi8_mask(bytes);
}

type Work = Box<dyn FnMut(&[u64; 256])>;

#[test]
fn registers_are_wiped() {
    let mut out = [0; 64];
    let mut work: Vec<(&str, Work)> = vec![
        ("portable", Box::new(move |s| portable(s, &mut out))),
        ("general", Box::new(general)),
    ];
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx512f") {
        // SAFETY: the processor has AVX-512F.
        work.push(("avx512", Box::new(move |s| unsafe { avx512(s, &mut out) })));
    }
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx512bw") {
        let mut out = 0;
        // SAFETY: the processor has AVX-512BW, and so AVX-512F.
        work.push(("mask", Box::new(move |s| unsafe { mask(s, &mut out) })));
    }
    for (name, work) in &mut work {
        let left = left_in_registers(SECRETS, &mut *work);
        println!("{name}: {} words, not wiped", left.len());
        assert!(!left.is_empty(), "{name}: this test finds nothing");
        let left = left_in_registers(SECRETS, |s| {
            work(s);
            wipe_registers();
        });
        assert!(left.is_empty(), "{name}: {left:?}");
    }
}
