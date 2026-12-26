//! The kernels written with the AES and carry-less multiplication instructions
//! of a CPU: `gcm.rs` is the algorithm, `aarch64.rs` and `x86.rs` are the
//! instruction sets, and `x86_avx512.rs` is a pass of its own for 512-bit
//! vectors. They are those of wavey-rt at e054991, but for
//!
//! * two expressions that left a division in a copy the compiler keeps out of line
//!   (`tools/no_division.sh`): the key schedule's chunks of four bytes, and one
//!   test of a block count in `x86_avx512.rs`;
//! * places where a secret could reach the stack in some builds: the hash of the
//!   last blocks of a seal is written out (`GroupHash::all`), and so are the AES
//!   rounds and the products of `crypt_vectors` and `ghash_vectors`; `vaes-avx2`
//!   pins the hash of a chunk before it goes on; and the NEON kernels load the
//!   plaintext of a chunk only for the last AES round, and half of the ciphertext
//!   again;
//! * `bit_lengths`, from which all of them now take the length block; and what 32-bit
//!   x86 needs, which e054991 had no kernel for.
//!
//! Nothing overwrites the stack after a call of these kernels: they are written
//! so that the compiler has no reason to put a secret there ("What may go to the
//! stack" in `gcm.rs`), which `tests/residue.rs` checks for the build it runs in.
//! Only 32-bit x86 is different: see [`CLEANED`].

#[cfg(target_arch = "aarch64")]
mod aarch64;
// wavey-rt e054991's code: this lint is newer than it, and the loop it names is
// in key setup.
#[allow(clippy::needless_range_loop)]
pub(crate) mod gcm;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod x86;
#[cfg(target_arch = "x86_64")]
mod x86_avx512;

pub(crate) use gcm::KeyData;

/// How many bytes of the stack are overwritten after each call on 32-bit x86. It
/// has eight vector registers, too few for the AES states of a chunk alone, so
/// that there is no way to keep the states and the sums of GHASH off the stack.
#[cfg(target_arch = "x86")]
const CLEANED: usize = 2048;

/// How many bytes of the stack key setup may have used, which `setup` overwrites
/// before it returns: what the deepest of these kernels needs with room to spare
/// (`tests/residue.rs` finds what a deeper one leaves behind), more in builds
/// with debug assertions. With the overwriting taken out, they went 664 bytes down at
/// most in 23 release builds for x86-64 and AArch64 (`opt-level` "z" without LTO, with
/// Rust 1.92). It costs as much as a `memset` of this size, once per key.
const SETUP_STACK: usize = if cfg!(debug_assertions) {
    16 * 1024
} else {
    1024
};

/// Defines the `#[target_feature]` entry points of one kernel, into which the
/// generic code of `gcm.rs` is inlined and compiled with those features, and its
/// entry for the table of kernels. The features that are enabled and those that
/// are detected come from one list; `detect` adds some that rustc has no name of
/// its own for.
macro_rules! kernel {
    (
        $name:ident, $text:literal, automatic if $automatic:expr, $backend:ty,
        enable [$($feature:tt),+], detect [$($extra:tt),*]
    ) => {
        pub(crate) mod $name {
            use super::*;
            use crate::kernel::{Imp, Nonce, Ops, Store};

            pub(crate) static KERNEL: Imp = Imp {
                name: $text,
                automatic: || $automatic,
                supported: || $(has!($feature))&&+ $(&& has!($extra))*,
                ops: Ops {
                    setup,
                    used: size_of::<KeyData>(),
                    #[cfg(not(target_arch = "x86"))]
                    seal,
                    #[cfg(target_arch = "x86")]
                    seal: clean_seal,
                    #[cfg(not(target_arch = "x86"))]
                    open,
                    #[cfg(target_arch = "x86")]
                    open: clean_open,
                    #[cfg(test)]
                    keystream,
                },
            };

            /// `setup_here`, and nothing of it left on the stack.
            ///
            /// # Safety
            ///
            /// As `setup_here`.
            unsafe fn setup(store: *mut Store, key: &[u8; 32]) {
                secret_bytes::with_clean_stack::<{ crate::accel::SETUP_STACK }, _>(|| {
                    // SAFETY: the caller's contract.
                    unsafe { setup_here(store, key) }
                });
            }

            /// # Safety
            ///
            /// The CPU must support this kernel's features; `store` is valid for
            /// writes of a whole `Store` and holds zeroes.
            $(#[target_feature(enable = $feature)])+
            unsafe fn setup_here(store: *mut Store, key: &[u8; 32]) {
                // SAFETY: `store` has room for the union's largest field, is
                // aligned for all of them and is the caller's alone; all zeroes
                // is a valid `KeyData`. The features are enabled here and present
                // per the caller's contract.
                unsafe { gcm::key_setup::<$backend>(&mut *store.cast::<KeyData>(), key) }
            }

            /// # Safety
            ///
            /// As `gcm::seal`, on a CPU with this kernel's features, with a
            /// `store` set up by this kernel.
            $(#[target_feature(enable = $feature)])+
            unsafe fn seal(
                store: &Store,
                nonce: Nonce,
                aad: &[u8],
                src: *const u8,
                dst: *mut u8,
                len: usize,
            ) -> [u8; 16] {
                // SAFETY: forwarded contract; `fast` is the field that `setup`
                // made.
                unsafe { gcm::seal::<$backend>(&store.fast, nonce, aad, src, dst, len) }
            }

            /// # Safety
            ///
            /// As `gcm::open`, on a CPU with this kernel's features, with a
            /// `store` set up by this kernel.
            $(#[target_feature(enable = $feature)])+
            unsafe fn open(
                store: &Store,
                nonce: Nonce,
                aad: &[u8],
                src: *const u8,
                dst: *mut u8,
                len: usize,
                tag: &[u8; 16],
            ) -> bool {
                // SAFETY: as in `seal`.
                unsafe { gcm::open::<$backend>(&store.fast, nonce, aad, src, dst, len, tag) }
            }

            /// `seal`, and nothing of it left on the stack: see [`CLEANED`].
            ///
            /// # Safety
            ///
            /// As `seal`.
            #[cfg(target_arch = "x86")]
            unsafe fn clean_seal(
                store: &Store,
                nonce: Nonce,
                aad: &[u8],
                src: *const u8,
                dst: *mut u8,
                len: usize,
            ) -> [u8; 16] {
                let mut tag = [0; 16];
                secret_bytes::with_clean_stack::<{ crate::accel::CLEANED }, _>(|| {
                    // SAFETY: forwarded contract.
                    tag = unsafe { seal(store, nonce, aad, src, dst, len) };
                });
                tag
            }

            /// `open`, and nothing of it left on the stack: see [`CLEANED`].
            ///
            /// # Safety
            ///
            /// As `open`.
            #[cfg(target_arch = "x86")]
            unsafe fn clean_open(
                store: &Store,
                nonce: Nonce,
                aad: &[u8],
                src: *const u8,
                dst: *mut u8,
                len: usize,
                tag: &[u8; 16],
            ) -> bool {
                let mut authentic = false;
                secret_bytes::with_clean_stack::<{ crate::accel::CLEANED }, _>(|| {
                    // SAFETY: forwarded contract.
                    authentic = unsafe { open(store, nonce, aad, src, dst, len, tag) };
                });
                authentic
            }

            /// Test support; see `gcm::keystream` and `gcm::encrypt_blocks`:
            /// what the kernel's routes make of the counter blocks after the
            /// skipped ones, and `AES_K` of the blocks in `want`.
            ///
            /// # Safety
            ///
            /// The CPU must support this kernel's features; `store` was set up
            /// by this kernel.
            #[cfg(test)]
            $(#[target_feature(enable = $feature)])+
            unsafe fn keystream(
                store: &Store,
                nonce: Nonce,
                singles: usize,
                eights: u64,
                want: &mut Vec<[u8; 16]>,
            ) -> Vec<[u8; 16]> {
                // SAFETY: the features are enabled here and present per the
                // caller's contract.
                unsafe {
                    let got = gcm::keystream::<$backend>(&store.fast, nonce, singles, eights);
                    want.truncate(got.len());
                    gcm::encrypt_blocks::<$backend>(&store.fast, want);
                    got
                }
            }
        }
    };
}
use kernel;

/// Whether this CPU has a feature, detected at run time.
macro_rules! has {
    ($feature:tt) => {{
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        let has = std::arch::is_x86_feature_detected!($feature);
        #[cfg(target_arch = "aarch64")]
        let has = std::arch::is_aarch64_feature_detected!($feature);
        has
    }};
}
use has;

#[cfg(target_arch = "x86_64")]
pub(crate) use x86::{measured_with_avx512, processor};
#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) use x86_avx512::{CHUNK as AVX512_CHUNK, LAST as AVX512_LAST};

/// The kernels of this architecture, fastest first.
#[cfg(target_arch = "x86_64")]
pub(crate) static KERNELS: [&crate::kernel::Imp; 5] = [
    &x86_avx512::KERNEL,
    &x86::vaes_vpclmul_avx2::KERNEL,
    &x86::vaes_avx2::KERNEL,
    &x86::aesni_avx::KERNEL,
    &x86::aesni::KERNEL,
];

/// The kernels of this architecture, fastest first.
#[cfg(target_arch = "x86")]
pub(crate) static KERNELS: [&crate::kernel::Imp; 2] =
    [&x86::aesni_avx::KERNEL, &x86::aesni::KERNEL];

/// The kernels of this architecture: `neon-aes-eor3` is not chosen by itself
/// (see `aarch64.rs`).
#[cfg(target_arch = "aarch64")]
pub(crate) static KERNELS: [&crate::kernel::Imp; 2] =
    [&aarch64::neon_aes::KERNEL, &aarch64::neon_aes_eor3::KERNEL];
