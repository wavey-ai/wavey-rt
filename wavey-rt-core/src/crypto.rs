//! Post-quantum 1-RTT cryptography for `wavey-rt`:
//! - **Hybrid X25519 + FIPS 203 ML-KEM-768** key exchange + optional PSK mixed
//!   via **BLAKE3** (`derive_key`) in a single 1-RTT UDP exchange (ClientHello
//!   1,276 B, ServerHello 1,180 B — both fit inside a 1,280 B IPv6 MTU).
//! - **Stateless BLAKE3 Retry Cookies** bound to `(peer_addr, client_pubkey,
//!   minute_bucket)` — zero server memory allocated before address proof.
//! - **Single-pass AES-256-GCM** AEAD (128-bit post-quantum symmetric security)
//!   over wire header AAD + payload with per-path nonce separation, cached
//!   expanded key schedules, and authenticated preconfigured-key hellos.
//!
//! # AEAD backends
//!
//! The per-packet AES-256-GCM runs on one of three interchangeable backends
//! (same key, nonce, AAD and tag layout: the wire bytes are identical):
//!
//! | build                                             | backend                    |
//! |---------------------------------------------------|----------------------------|
//! | `fast-aead` (default), `x86_64`                   | `ring` (stitched AES-NI / VAES + VPCLMULQDQ assembly) |
//! | `fast-aead` (default), `aarch64` Linux and macOS  | `aws-lc-rs` (stitched ARMv8 AES + PMULL assembly) for payloads of 768 B and more, `aes-gcm` below |
//! | any other target, or `--no-default-features`      | RustCrypto `aes-gcm` (pure Rust, two passes)          |
//!
//! [`AEAD_BACKEND`] names the one compiled in.
//!
//! # Handshake primitives
//!
//! - **ML-KEM-768** (FIPS 203): `libcrux-ml-kem`, formally verified, with AVX2
//!   (x86_64) and NEON (aarch64) code selected at run time. Key generation and
//!   encapsulation randomness comes straight from the OS CSPRNG.
//! - **X25519**: `aws-lc-rs` where it is already linked for the AEAD (aarch64
//!   Linux and macOS with `fast-aead`), `x25519-dalek` everywhere else (`ring`
//!   cannot express the reusable secrets this API needs).
//!
//! Both are byte-compatible with the previous `fips203` + `x25519-dalek`
//! implementation and with the Blood port; the tests cross-check them.

use fips204::ml_dsa_65;
use fips204::traits::{KeyGen as DsaKeyGen, SerDes as DsaSerDes, Signer as DsaSigner, Verifier as DsaVerifier};
use fips205::slh_dsa_sha2_128s;
use fips205::traits::{KeyGen as SlhKeyGen, SerDes as SlhSerDes, Signer as SlhSigner, Verifier as SlhVerifier};
use std::net::SocketAddr;
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

/// AES-256-GCM authentication tag size in bytes.
pub const AEAD_TAG_LEN: usize = 16;

/// Name of the AES-256-GCM backend compiled into this build:
/// `"ring"`, `"aws-lc-rs"` or `"aes-gcm"` (pure Rust).
pub const AEAD_BACKEND: &str = aead::NAME;

/// Overwrites every byte of `*slot` with zero (through `zeroize`, so the
/// stores cannot be optimised away), so that an AEAD key (AES round keys and
/// GHASH key powers) does not stay readable in freed memory. This runs once
/// per session, when the last `SessionCrypto` clone drops; nothing is wiped
/// per packet.
///
/// # Safety
///
/// The value in `slot` must never be used again in any way: not read, not
/// called and not dropped. Call this only from `Drop::drop` of the type that
/// owns `slot` (a `ManuallyDrop` field has no drop glue, so nothing touches the
/// zeroed bytes afterwards). `T` must own no heap allocation or other
/// resource, since its destructor is skipped.
unsafe fn wipe_key<T>(slot: &mut std::mem::ManuallyDrop<T>) {
    use std::mem::{size_of, ManuallyDrop, MaybeUninit};
    // SAFETY: `slot` is a live, exclusive borrow of `size_of::<T>()` bytes;
    // `MaybeUninit<u8>` has alignment 1 and admits any byte, padding
    // included, and `slot` is not touched again while `bytes` is alive.
    // Zeroing creates no value of type `T`, and the zeroed bytes are never
    // interpreted as a `T` again (caller's contract), so it does not matter
    // that all zeroes may be an invalid `T` (references, enum tags).
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            (slot as *mut ManuallyDrop<T>).cast::<MaybeUninit<u8>>(),
            size_of::<T>(),
        )
    };
    bytes.zeroize();
}

/// Pure-Rust AES-256-GCM (RustCrypto `aes-gcm`): the fallback backend, and the
/// reference the assembly backends are cross-checked against in the tests.
#[cfg_attr(
    all(
        feature = "fast-aead",
        any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
        )
    ),
    allow(dead_code)
)]
mod aead_portable {
    use super::AEAD_TAG_LEN;
    use aes_gcm::aead::consts::U12;
    use aes_gcm::aead::inout::InOutBuf;
    use aes_gcm::aead::KeyInit;
    use aes_gcm::aes::Aes256Enc;
    use aes_gcm::{AeadInOut, AesGcm};
    use std::mem::ManuallyDrop;

    pub(super) const NAME: &str = "aes-gcm";

    /// GCM only ever runs the block cipher forwards, so the key holds the
    /// encryption schedule alone (`Aes256Gcm` also carries 240 B of decryption
    /// round keys that are never read).
    ///
    /// Wiped once, when the key is dropped. `aes-gcm`'s own `zeroize` feature
    /// is deliberately off: `aes-gcm` clones its GHASH state for every seal
    /// and open, and with that feature each clone is volatile-wiped when it
    /// drops, which costs 6-12 ns per packet (measured, Apple M4).
    pub(super) struct Key(ManuallyDrop<AesGcm<Aes256Enc, U12>>);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: `self.0` is not used after this (it is `ManuallyDrop`,
            // and `self` is being dropped); `AesGcm<Aes256Enc, _>` is plain
            // inline data (round keys and GHASH key powers), no allocation.
            unsafe { super::wipe_key(&mut self.0) }
        }
    }

    impl Key {
        pub(super) fn new(key: &[u8; 32]) -> Self {
            Self(ManuallyDrop::new(AesGcm::new(key.into())))
        }

        #[inline]
        pub(super) fn seal(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            plain: &[u8],
            out: &mut [u8],
        ) -> [u8; AEAD_TAG_LEN] {
            let buf = InOutBuf::new(plain, out).expect("len match");
            self.0
                .encrypt_inout_detached(&nonce.into(), aad, buf)
                .expect("AES-256-GCM encrypt")
                .into()
        }

        #[inline]
        pub(super) fn seal_in_place(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            payload: &mut [u8],
        ) -> [u8; AEAD_TAG_LEN] {
            self.0
                .encrypt_inout_detached(&nonce.into(), aad, payload.into())
                .expect("AES-256-GCM encrypt")
                .into()
        }

        #[inline]
        pub(super) fn open(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            cipher: &[u8],
            out: &mut [u8],
            tag: &[u8; AEAD_TAG_LEN],
        ) -> bool {
            let buf = InOutBuf::new(cipher, out).expect("len match");
            self.0
                .decrypt_inout_detached(&nonce.into(), aad, buf, &(*tag).into())
                .is_ok()
        }

        #[inline]
        pub(super) fn open_in_place(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            payload: &mut [u8],
            tag: &[u8; AEAD_TAG_LEN],
        ) -> bool {
            self.0
                .decrypt_inout_detached(&nonce.into(), aad, payload.into(), &(*tag).into())
                .is_ok()
        }
    }
}

/// `ring` AES-256-GCM for x86_64: one stitched AES-CTR + GHASH pass in
/// assembly (AES-NI + PCLMULQDQ, or VAES + VPCLMULQDQ on AVX2 where the CPU has
/// them, e.g. Zen 3). `ring` seals and opens in place only, so the out-of-place
/// calls pay one `copy_from_slice` of the payload first.
#[cfg(all(feature = "fast-aead", target_arch = "x86_64"))]
mod aead_ring {
    use super::AEAD_TAG_LEN;
    use ring::aead::{Aad, LessSafeKey, Nonce, Tag, UnboundKey, AES_256_GCM};
    use std::mem::ManuallyDrop;

    pub(super) const NAME: &str = "ring";

    /// `ring` (0.17) neither wipes its AEAD keys on drop nor offers an API to
    /// do so, so this wrapper overwrites the whole `LessSafeKey` (AES round
    /// keys and GHASH key table, held inline) when it is dropped.
    pub(super) struct Key(ManuallyDrop<LessSafeKey>);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: `self.0` is not used after this (it is `ManuallyDrop`,
            // and `self` is being dropped). `LessSafeKey` has no `Drop` and
            // owns no allocation: it is the inline key state plus a `&'static`
            // to the algorithm descriptor, so skipping its destructor leaks
            // nothing, and the zeroed reference is never read.
            unsafe { super::wipe_key(&mut self.0) }
        }
    }

    impl Key {
        pub(super) fn new(key: &[u8; 32]) -> Self {
            Self(ManuallyDrop::new(LessSafeKey::new(
                UnboundKey::new(&AES_256_GCM, key).expect("AES-256-GCM key"),
            )))
        }

        #[inline]
        pub(super) fn seal(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            plain: &[u8],
            out: &mut [u8],
        ) -> [u8; AEAD_TAG_LEN] {
            out.copy_from_slice(plain);
            self.seal_in_place(nonce, aad, out)
        }

        #[inline]
        pub(super) fn seal_in_place(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            payload: &mut [u8],
        ) -> [u8; AEAD_TAG_LEN] {
            let tag = self
                .0
                .seal_in_place_separate_tag(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::from(aad),
                    payload,
                )
                .expect("AES-256-GCM encrypt");
            let mut t = [0u8; AEAD_TAG_LEN];
            t.copy_from_slice(tag.as_ref());
            t
        }

        #[inline]
        pub(super) fn open(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            cipher: &[u8],
            out: &mut [u8],
            tag: &[u8; AEAD_TAG_LEN],
        ) -> bool {
            out.copy_from_slice(cipher);
            self.open_in_place(nonce, aad, out, tag)
        }

        #[inline]
        pub(super) fn open_in_place(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            payload: &mut [u8],
            tag: &[u8; AEAD_TAG_LEN],
        ) -> bool {
            self.0
                .open_in_place_separate_tag(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::from(aad),
                    Tag::from(*tag),
                    payload,
                    0..,
                )
                .is_ok()
        }
    }
}

/// `aws-lc-rs` AES-256-GCM for aarch64: one stitched AES-CTR + GHASH pass in
/// assembly (ARMv8 AES + PMULL), truly out of place for the slab <-> datagram
/// calls (`seal_out_of_place_scatter` / `open_separate_gather`).
///
/// Its per-call fixed cost (the `EVP_AEAD` layer) is about 25 ns higher than
/// the pure-Rust backend's, so it only wins on large payloads: measured on an
/// Apple M4 it is 1.2x faster at 1316 B but 1.6-2x slower at 48-256 B, with the
/// crossover between 640 and 1024 B. Payloads below [`FAST_MIN_LEN`] (feedback,
/// audio, short tails) therefore stay on the pure-Rust backend; both produce
/// the same bytes, so the split is invisible on the wire.
#[cfg(all(
    feature = "fast-aead",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "macos")
))]
mod aead_aws_lc {
    use super::AEAD_TAG_LEN;
    use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};

    pub(super) const NAME: &str = "aws-lc-rs";

    /// Smallest payload sealed / opened by aws-lc-rs; shorter ones use the
    /// pure-Rust backend (see the module comment for the measurement).
    pub(super) const FAST_MIN_LEN: usize = 768;

    /// `LessSafeKey` owns a heap `EVP_AEAD_CTX`, which AWS-LC cleanses when
    /// it is freed (`OPENSSL_free`); it is immutable and `Send + Sync`. The
    /// pure-Rust key wipes itself on drop.
    pub(super) struct Key {
        pub(super) fast: LessSafeKey,
        pub(super) small: super::aead_portable::Key,
    }

    impl Key {
        pub(super) fn new(key: &[u8; 32]) -> Self {
            Self {
                fast: LessSafeKey::new(
                    UnboundKey::new(&AES_256_GCM, key).expect("AES-256-GCM key"),
                ),
                small: super::aead_portable::Key::new(key),
            }
        }

        #[inline]
        pub(super) fn seal(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            plain: &[u8],
            out: &mut [u8],
        ) -> [u8; AEAD_TAG_LEN] {
            if plain.len() < FAST_MIN_LEN {
                return self.small.seal(nonce, aad, plain, out);
            }
            let mut tag = [0u8; AEAD_TAG_LEN];
            self.fast
                .seal_out_of_place_scatter(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::from(aad),
                    plain,
                    out,
                    &[],
                    &mut tag,
                )
                .expect("AES-256-GCM encrypt");
            tag
        }

        #[inline]
        pub(super) fn seal_in_place(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            payload: &mut [u8],
        ) -> [u8; AEAD_TAG_LEN] {
            if payload.len() < FAST_MIN_LEN {
                return self.small.seal_in_place(nonce, aad, payload);
            }
            let tag = self
                .fast
                .seal_in_place_separate_tag(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::from(aad),
                    payload,
                )
                .expect("AES-256-GCM encrypt");
            let mut t = [0u8; AEAD_TAG_LEN];
            t.copy_from_slice(tag.as_ref());
            t
        }

        #[inline]
        pub(super) fn open(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            cipher: &[u8],
            out: &mut [u8],
            tag: &[u8; AEAD_TAG_LEN],
        ) -> bool {
            if cipher.len() < FAST_MIN_LEN {
                return self.small.open(nonce, aad, cipher, out, tag);
            }
            self.fast
                .open_separate_gather(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::from(aad),
                    cipher,
                    tag,
                    out,
                )
                .is_ok()
        }

        #[inline]
        pub(super) fn open_in_place(
            &self,
            nonce: [u8; 12],
            aad: &[u8],
            payload: &mut [u8],
            tag: &[u8; AEAD_TAG_LEN],
        ) -> bool {
            if payload.len() < FAST_MIN_LEN {
                return self.small.open_in_place(nonce, aad, payload, tag);
            }
            self.fast
                .open_in_place_separate_tag(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::from(aad),
                    tag,
                    payload,
                )
                .is_ok()
        }
    }
}

#[cfg(all(feature = "fast-aead", target_arch = "x86_64"))]
use aead_ring as aead;

#[cfg(all(
    feature = "fast-aead",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "macos")
))]
use aead_aws_lc as aead;

#[cfg(not(all(
    feature = "fast-aead",
    any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
    )
)))]
use aead_portable as aead;

/// FIPS 203 ML-KEM-768 encapsulation (public) key length in bytes.
pub const MLKEM768_EK_LEN: usize = 1184;

/// FIPS 203 ML-KEM-768 ciphertext length in bytes.
pub const MLKEM768_CT_LEN: usize = 1088;

/// FIPS 204 ML-DSA-65 verifying (public) key length in bytes.
pub const MLDSA65_PK_LEN: usize = ml_dsa_65::PK_LEN;

/// FIPS 204 ML-DSA-65 signature length in bytes.
pub const MLDSA65_SIG_LEN: usize = ml_dsa_65::SIG_LEN;

/// FIPS 205 SLH-DSA-SHA2-128s root CA public key length in bytes.
pub const SLH128S_PK_LEN: usize = slh_dsa_sha2_128s::PK_LEN;

/// FIPS 205 SLH-DSA-SHA2-128s signature length in bytes.
pub const SLH128S_SIG_LEN: usize = slh_dsa_sha2_128s::SIG_LEN;

const HANDSHAKE_SIG_CTX: &[u8] = b"wavey-rt-v1-handshake";
const IDENTITY_CERT_CTX: &[u8] = b"wavey-rt-v1-identity-cert";

/// Stateless retry cookie generator & verifier (shared across `SO_REUSEPORT` shards).
#[derive(Clone)]
pub struct CookieKey {
    secret: [u8; 32],
}

impl Drop for CookieKey {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl std::fmt::Debug for CookieKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CookieKey(<redacted>)")
    }
}

impl CookieKey {
    pub fn random() -> Self {
        let mut secret = [0u8; 32];
        getrandom::getrandom(&mut secret).expect("OS CSPRNG getrandom failed");
        Self { secret }
    }

    pub const fn from_bytes(secret: [u8; 32]) -> Self {
        Self { secret }
    }

    /// Computes a 32-byte stateless cookie for `(peer, client_pubkey, bucket)`.
    pub fn compute(&self, peer: SocketAddr, client_pubkey: &[u8; 32], bucket: u64) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_keyed(&self.secret);
        match peer {
            SocketAddr::V4(v4) => {
                hasher.update(&[4]);
                hasher.update(&v4.ip().octets());
                hasher.update(&v4.port().to_be_bytes());
            }
            SocketAddr::V6(v6) => {
                hasher.update(&[6]);
                hasher.update(&v6.ip().octets());
                hasher.update(&v6.port().to_be_bytes());
            }
        }
        hasher.update(client_pubkey);
        hasher.update(&bucket.to_be_bytes());
        *hasher.finalize().as_bytes()
    }

    /// Validates a cookie against the current or previous minute bucket without
    /// short-circuiting on the current bucket comparison.
    pub fn verify(
        &self,
        peer: SocketAddr,
        client_pubkey: &[u8; 32],
        bucket: u64,
        cookie: &[u8; 32],
    ) -> bool {
        let mut cur = self.compute(peer, client_pubkey, bucket);
        let cur_ok = constant_time_eq(&cur, cookie);
        cur.zeroize();
        if bucket == 0 {
            return cur_ok;
        }
        let mut prev = self.compute(peer, client_pubkey, bucket - 1);
        let prev_ok = constant_time_eq(&prev, cookie);
        prev.zeroize();
        cur_ok | prev_ok
    }
}

#[inline]
fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.ct_eq(b).into()
}

/// X25519 on `x25519-dalek` (pure Rust): the default backend, and the
/// reference the `aws-lc-rs` one is cross-checked against in the tests.
#[cfg_attr(
    all(
        feature = "fast-aead",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "macos")
    ),
    allow(dead_code)
)]
mod xdh_dalek {
    use x25519_dalek::{PublicKey, StaticSecret};
    use zeroize::Zeroizing;

    /// Reusable X25519 secret scalar (zeroized on drop by `x25519-dalek`).
    pub(super) struct Secret(StaticSecret);

    impl Secret {
        /// Builds the secret from 32 raw bytes (clamped when used, RFC 7748)
        /// and returns it with its public key.
        pub(super) fn from_bytes(bytes: &[u8; 32]) -> (Self, [u8; 32]) {
            let secret = StaticSecret::from(*bytes);
            let public = PublicKey::from(&secret).to_bytes();
            (Self(secret), public)
        }

        /// X25519 shared secret, or `None` if it is all zero, i.e. `peer` is a
        /// low-order point (RFC 7748 §6.1).
        pub(super) fn dh(&self, peer: &[u8; 32]) -> Option<Zeroizing<[u8; 32]>> {
            let shared = self.0.diffie_hellman(&PublicKey::from(*peer));
            if !shared.was_contributory() {
                return None;
            }
            Some(Zeroizing::new(*shared.as_bytes()))
        }
    }
}

/// X25519 on `aws-lc-rs` (already linked for the AEAD on these targets):
/// measured on an Apple M4, public-key derivation 4.5 us against 9.0 us and
/// the shared secret 12.6 us against 20.8 us for `x25519-dalek`.
#[cfg(all(
    feature = "fast-aead",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "macos")
))]
mod xdh_aws_lc {
    use aws_lc_rs::agreement::{agree, PrivateKey, UnparsedPublicKey, X25519};
    use zeroize::Zeroizing;

    /// Reusable X25519 private key (an `EVP_PKEY`, cleansed when freed).
    pub(super) struct Secret(PrivateKey);

    impl Secret {
        /// Builds the secret from 32 raw bytes (clamped when used, RFC 7748)
        /// and returns it with its public key.
        pub(super) fn from_bytes(bytes: &[u8; 32]) -> (Self, [u8; 32]) {
            let key = PrivateKey::from_private_key(&X25519, bytes).expect("X25519 private key");
            let mut public = [0u8; 32];
            public.copy_from_slice(
                key.compute_public_key()
                    .expect("X25519 public key")
                    .as_ref(),
            );
            (Self(key), public)
        }

        /// X25519 shared secret, or `None` if it is all zero, i.e. `peer` is a
        /// low-order point (RFC 7748 §6.1): AWS-LC's `X25519()` fails on an
        /// all-zero output, the same condition as dalek's `was_contributory`.
        pub(super) fn dh(&self, peer: &[u8; 32]) -> Option<Zeroizing<[u8; 32]>> {
            agree(
                &self.0,
                UnparsedPublicKey::new(&X25519, &peer[..]),
                (),
                |shared| {
                    let mut out = Zeroizing::new([0u8; 32]);
                    out.copy_from_slice(shared);
                    Ok(out)
                },
            )
            .ok()
        }
    }
}

#[cfg(all(
    feature = "fast-aead",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "macos")
))]
use xdh_aws_lc as xdh;

#[cfg(not(all(
    feature = "fast-aead",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "macos")
)))]
use xdh_dalek as xdh;

/// Fresh X25519 secret from the OS CSPRNG, with its public key.
fn xdh_generate() -> (xdh::Secret, [u8; 32]) {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::getrandom(&mut bytes[..]).expect("OS CSPRNG getrandom failed");
    xdh::Secret::from_bytes(&bytes)
}

/// ML-KEM-768 (FIPS 203) on `libcrux-ml-kem`: formally verified, AVX2 on
/// x86_64 and NEON on aarch64 chosen at run time by the crate, portable code
/// otherwise. All randomness is passed in, so the same functions serve the
/// OS-CSPRNG paths and the deterministic known-answer tests.
mod kem {
    use super::{MLKEM768_CT_LEN, MLKEM768_EK_LEN};
    use libcrux_ml_kem::mlkem768::{
        self, MlKem768Ciphertext, MlKem768PrivateKey, MlKem768PublicKey,
    };
    use zeroize::Zeroizing;

    /// Decapsulation (private) key; `libcrux` zeroizes it on drop.
    pub(super) struct DecapKey(MlKem768PrivateKey);

    /// A parsed encapsulation key that passed the FIPS 203 §7.2 modulus check.
    pub(super) struct EncapKey(MlKem768PublicKey);

    /// `ML-KEM.KeyGen_internal(d, z)` with `seed = d || z`.
    pub(super) fn generate_from_seed(seed: &[u8; 64]) -> (DecapKey, [u8; MLKEM768_EK_LEN]) {
        // `generate_key_pair` takes the seed by value and zeroizes its copy.
        let (sk, pk) = mlkem768::generate_key_pair(*seed).into_parts();
        (DecapKey(sk), *pk.as_slice())
    }

    /// Fresh key pair from the OS CSPRNG.
    pub(super) fn generate() -> (DecapKey, [u8; MLKEM768_EK_LEN]) {
        let mut seed = Zeroizing::new([0u8; 64]);
        getrandom::getrandom(&mut seed[..]).expect("OS CSPRNG getrandom failed");
        generate_from_seed(&seed)
    }

    impl EncapKey {
        /// Parses `bytes`, rejecting keys with a coefficient >= q (FIPS 203
        /// §7.2 encapsulation key check).
        pub(super) fn parse(bytes: &[u8; MLKEM768_EK_LEN]) -> Option<Self> {
            let pk = MlKem768PublicKey::from(bytes);
            mlkem768::validate_public_key(&pk).then_some(Self(pk))
        }

        /// `ML-KEM.Encaps_internal(ek, m)`: returns `(ciphertext, shared secret)`.
        pub(super) fn encapsulate_with(
            &self,
            m: &[u8; 32],
        ) -> ([u8; MLKEM768_CT_LEN], Zeroizing<[u8; 32]>) {
            // `encapsulate` takes `m` by value and zeroizes its copy.
            let (ct, ss) = mlkem768::encapsulate(&self.0, *m);
            (*ct.as_slice(), Zeroizing::new(ss))
        }

        /// Encapsulates with fresh randomness from the OS CSPRNG.
        pub(super) fn encapsulate(&self) -> ([u8; MLKEM768_CT_LEN], Zeroizing<[u8; 32]>) {
            let mut m = Zeroizing::new([0u8; 32]);
            getrandom::getrandom(&mut m[..]).expect("OS CSPRNG getrandom failed");
            self.encapsulate_with(&m)
        }
    }

    impl DecapKey {
        /// `ML-KEM.Decaps`: never fails; an invalid ciphertext yields the
        /// implicit-rejection secret (FIPS 203 §6.3).
        pub(super) fn decapsulate(&self, ct: &[u8; MLKEM768_CT_LEN]) -> Zeroizing<[u8; 32]> {
            Zeroizing::new(mlkem768::decapsulate(
                &self.0,
                &MlKem768Ciphertext::from(ct),
            ))
        }
    }
}

/// Ephemeral X25519 keypair (classical fallback / unit helper; derives AES-256-GCM keys).
pub struct EphemeralKeypair {
    secret: xdh::Secret,
    public: [u8; 32],
}

impl std::fmt::Debug for EphemeralKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EphemeralKeypair(<redacted>)")
    }
}

impl EphemeralKeypair {
    pub fn generate() -> Self {
        let (secret, public) = xdh_generate();
        Self { secret, public }
    }

    #[inline]
    pub fn public_bytes(&self) -> [u8; 32] {
        self.public
    }

    /// Derives bidirectional AES-256-GCM session keys via X25519 + optional PSK + BLAKE3,
    /// returning `None` if `peer_public` is a low-order Curve25519 point (RFC 7748 §6.1).
    pub fn try_derive_session(
        &self,
        peer_public: &[u8; 32],
        psk: Option<&[u8]>,
        is_initiator: bool,
    ) -> Option<SessionCrypto> {
        let shared = self.secret.dh(peer_public)?;

        let mut h = blake3::Hasher::new_derive_key("wavey-rt v1 aes256 session key");
        h.update(&shared[..]);
        if let Some(p) = psk {
            h.update(p);
        }
        let mut out = [0u8; 64];
        h.finalize_xof().fill(&mut out);

        let (mut tx_key, mut rx_key) = ([0u8; 32], [0u8; 32]);
        if is_initiator {
            tx_key.copy_from_slice(&out[0..32]);
            rx_key.copy_from_slice(&out[32..64]);
        } else {
            tx_key.copy_from_slice(&out[32..64]);
            rx_key.copy_from_slice(&out[0..32]);
        }
        out.zeroize();
        let crypto = SessionCrypto::from_keys(tx_key, rx_key);
        tx_key.zeroize();
        rx_key.zeroize();
        Some(crypto)
    }

    /// Derives bidirectional AES-256-GCM session keys via X25519 + optional PSK + BLAKE3.
    ///
    /// Panics if `peer_public` is a low-order Curve25519 point (use
    /// [`Self::try_derive_session`] for untrusted network peers).
    pub fn derive_session(
        &self,
        peer_public: &[u8; 32],
        psk: Option<&[u8]>,
        is_initiator: bool,
    ) -> SessionCrypto {
        self.try_derive_session(peer_public, psk, is_initiator)
            .expect("X25519 peer public key is a low-order point")
    }
}

/// Post-quantum hybrid ephemeral keypair: **X25519 + FIPS 203 ML-KEM-768**.
///
/// The client generates a `HybridKeypair`, sends `(x25519_public_bytes(),
/// mlkem_ek_bytes())` in `ClientHello`, and completes the handshake in 1 RTT
/// upon receiving `(server_x25519, mlkem_ct)` in `ServerHello`.
pub struct HybridKeypair {
    x25519_secret: xdh::Secret,
    x25519_public: [u8; 32],
    /// Encoded encapsulation key, as sent in every `ClientHello` (re)send.
    mlkem_ek: [u8; MLKEM768_EK_LEN],
    mlkem_dk: kem::DecapKey,
}

impl std::fmt::Debug for HybridKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HybridKeypair(<redacted>)")
    }
}

impl HybridKeypair {
    /// Generates a fresh ephemeral X25519 + ML-KEM-768 keypair.
    pub fn generate() -> Self {
        let (x25519_secret, x25519_public) = xdh_generate();
        let (mlkem_dk, mlkem_ek) = kem::generate();
        Self {
            x25519_secret,
            x25519_public,
            mlkem_ek,
            mlkem_dk,
        }
    }

    #[inline]
    pub fn x25519_public_bytes(&self) -> [u8; 32] {
        self.x25519_public
    }

    #[inline]
    pub fn mlkem_ek_bytes(&self) -> [u8; MLKEM768_EK_LEN] {
        self.mlkem_ek
    }

    /// Client-side completion of the 1-RTT hybrid X25519 + ML-KEM-768 handshake.
    /// Returns `None` on invalid ciphertext or low-order `server_x25519` (RFC 7748 §6.1).
    pub fn decapsulate(
        &self,
        server_x25519: &[u8; 32],
        mlkem_ct: &[u8; MLKEM768_CT_LEN],
        psk: Option<&[u8]>,
    ) -> Option<SessionCrypto> {
        let pq_ss = self.mlkem_dk.decapsulate(mlkem_ct);
        let x_ss = self.x25519_secret.dh(server_x25519)?;
        Some(derive_hybrid_aes256(
            &x_ss,
            &pq_ss,
            &self.x25519_public,
            server_x25519,
            &self.mlkem_ek,
            mlkem_ct,
            psk,
            true,
        ))
    }

    /// Client-side completion of an ML-DSA-65 authenticated 1-RTT hybrid handshake.
    /// Verifies `sig` against `expected_server_pk` over the canonical transcript BEFORE decapsulating.
    pub fn decapsulate_authenticated(
        &self,
        expected_server_pk: &IdentityPublicKey,
        server_x25519: &[u8; 32],
        mlkem_ct: &[u8; MLKEM768_CT_LEN],
        sig: &[u8; MLDSA65_SIG_LEN],
        psk: Option<&[u8]>,
    ) -> Option<SessionCrypto> {
        let client_x = self.x25519_public_bytes();
        let client_ek = self.mlkem_ek_bytes();
        if !expected_server_pk.verify_handshake(&client_x, &client_ek, server_x25519, mlkem_ct, sig)
        {
            return None;
        }
        self.decapsulate(server_x25519, mlkem_ct, psk)
    }
}

/// Server-side 1-RTT hybrid X25519 + ML-KEM-768 encapsulation.
///
/// Validates `client_mlkem_ek` before drawing ephemeral entropy and rejects
/// low-order `client_x25519` keys (RFC 7748 §6.1).
/// Returns `(server_x25519_public, mlkem_ciphertext, server_session_crypto)`.
pub fn hybrid_encapsulate(
    client_x25519: &[u8; 32],
    client_mlkem_ek: &[u8; MLKEM768_EK_LEN],
    psk: Option<&[u8]>,
) -> Option<([u8; 32], [u8; MLKEM768_CT_LEN], SessionCrypto)> {
    // FIPS 203 modulus check first: an invalid key costs no entropy and no
    // scalar multiplication.
    let ek = kem::EncapKey::parse(client_mlkem_ek)?;
    let (server_secret, server_x_pub) = xdh_generate();
    let x_ss = server_secret.dh(client_x25519)?;
    let (ct_bytes, pq_ss) = ek.encapsulate();
    let crypto = derive_hybrid_aes256(
        &x_ss,
        &pq_ss,
        client_x25519,
        &server_x_pub,
        client_mlkem_ek,
        &ct_bytes,
        psk,
        false,
    );
    Some((server_x_pub, ct_bytes, crypto))
}

#[allow(clippy::too_many_arguments)]
fn derive_hybrid_aes256(
    x25519_ss: &[u8; 32],
    mlkem_ss: &[u8; 32],
    client_x25519: &[u8; 32],
    server_x25519: &[u8; 32],
    client_mlkem_ek: &[u8; MLKEM768_EK_LEN],
    mlkem_ct: &[u8; MLKEM768_CT_LEN],
    psk: Option<&[u8]>,
    is_initiator: bool,
) -> SessionCrypto {
    let mut h = blake3::Hasher::new_derive_key("wavey-rt v1 x25519+mlkem768 aes256");
    h.update(x25519_ss);
    h.update(mlkem_ss);
    h.update(client_x25519);
    h.update(server_x25519);
    h.update(client_mlkem_ek);
    h.update(mlkem_ct);
    if let Some(p) = psk {
        h.update(p);
    }
    let mut out = [0u8; 64];
    h.finalize_xof().fill(&mut out);

    let (mut tx_key, mut rx_key) = ([0u8; 32], [0u8; 32]);
    if is_initiator {
        tx_key.copy_from_slice(&out[0..32]);
        rx_key.copy_from_slice(&out[32..64]);
    } else {
        tx_key.copy_from_slice(&out[32..64]);
        rx_key.copy_from_slice(&out[0..32]);
    }
    out.zeroize();
    let crypto = SessionCrypto::from_keys(tx_key, rx_key);
    tx_key.zeroize();
    rx_key.zeroize();
    crypto
}

/// Cached AES-256-GCM cipher schedules for one established session.
///
/// One pointer wide: the key material lives in a single shared, immutable
/// allocation, so a `SessionConfig` or `Session` carries 8 bytes of crypto
/// state instead of 1.3 KB, cloning is a reference-count increment, and the
/// keys are wiped when the last clone drops. `Clone + Send + Sync`; any number
/// of threads may seal and open through clones at once.
///
/// The wipe covers every backend: the pure-Rust and `ring` key schedules and
/// GHASH keys are overwritten by this crate (neither library does it in this
/// configuration), AWS-LC cleanses its own context when it is freed, and the
/// two hello keys are zeroized. Nothing is wiped per packet.
#[derive(Clone)]
pub struct SessionCrypto {
    keys: std::sync::Arc<SessionKeys>,
}

/// The per-session secrets: only what the data path and the hello
/// confirmation need after the handshake (no KEM or X25519 material).
struct SessionKeys {
    tx: aead::Key,
    rx: aead::Key,
    tx_hello: [u8; 32],
    rx_hello: [u8; 32],
}

impl Drop for SessionKeys {
    fn drop(&mut self) {
        // The AEAD keys are wiped by their own `Drop` right after this: the
        // pure-Rust and `ring` wrappers overwrite the key in place (neither
        // library wipes it), and AWS-LC cleanses its context on free.
        self.tx_hello.zeroize();
        self.rx_hello.zeroize();
    }
}

impl std::fmt::Debug for SessionCrypto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionCrypto(AES-256-GCM, <redacted>)")
    }
}

impl SessionCrypto {
    pub fn from_keys(mut tx_key: [u8; 32], mut rx_key: [u8; 32]) -> Self {
        // Bind both configured directions to a distinct handshake context.
        let hello = |a: &[u8; 32], b: &[u8; 32]| {
            let mut hash = blake3::Hasher::new_derive_key("wavey-rt v1 hello confirmation");
            hash.update(a).update(b);
            *hash.finalize().as_bytes()
        };
        let tx_hello = hello(&tx_key, &rx_key);
        let rx_hello = hello(&rx_key, &tx_key);
        let tx = aead::Key::new(&tx_key);
        let rx = aead::Key::new(&rx_key);
        tx_key.zeroize();
        rx_key.zeroize();
        Self {
            keys: std::sync::Arc::new(SessionKeys {
                tx,
                rx,
                tx_hello,
                rx_hello,
            }),
        }
    }

    /// Authenticate the canonical hello bytes (confirmation field zeroed).
    pub fn sign_hello(&self, message: &[u8]) -> [u8; 32] {
        *blake3::keyed_hash(&self.keys.tx_hello, message).as_bytes()
    }

    pub fn verify_hello(&self, message: &[u8], tag: &[u8; 32]) -> bool {
        let mut expected = *blake3::keyed_hash(&self.keys.rx_hello, message).as_bytes();
        let ok = constant_time_eq(&expected, tag);
        expected.zeroize();
        ok
    }

    #[inline]
    fn make_nonce(conn_id: u32, seq: u32, pkt_type: u8, epoch: u8) -> [u8; 12] {
        let mut n = [0u8; 12];
        n[0..4].copy_from_slice(&conn_id.to_be_bytes());
        n[4..8].copy_from_slice(&seq.to_be_bytes());
        n[8] = pkt_type;
        n[9] = epoch;
        n[10] = 0;
        n[11] = 0;
        n
    }

    /// Encrypts `plain` directly into `out` in a single pass (zero intermediate
    /// `copy_from_slice`) and returns the 16-byte GCM tag.
    ///
    /// Panics if `plain` and `out` differ in length.
    #[inline]
    pub fn encrypt_into(
        &self,
        conn_id: u32,
        seq: u32,
        pkt_type: u8,
        aad: &[u8],
        plain: &[u8],
        out: &mut [u8],
    ) -> [u8; AEAD_TAG_LEN] {
        assert_eq!(plain.len(), out.len());
        let mut nonce_bytes = Self::make_nonce(conn_id, seq, pkt_type, 0);
        nonce_bytes[10] = aad.get(1).copied().unwrap_or(0);
        self.keys.tx.seal(nonce_bytes, aad, plain, out)
    }

    /// Encrypts `payload` in place and returns the 16-byte GCM tag.
    /// Authenticates `aad` (wire header with rexmit bit cleared).
    #[inline]
    pub fn encrypt_in_place(
        &self,
        conn_id: u32,
        seq: u32,
        pkt_type: u8,
        aad: &[u8],
        payload: &mut [u8],
    ) -> [u8; AEAD_TAG_LEN] {
        let mut nonce_bytes = Self::make_nonce(conn_id, seq, pkt_type, 0);
        // Each authenticated media path has a separate nonce space.
        nonce_bytes[10] = aad.get(1).copied().unwrap_or(0);
        self.keys.tx.seal_in_place(nonce_bytes, aad, payload)
    }

    /// Decrypts `cipher` directly into `out` in a single pass (zero intermediate
    /// `copy_from_slice`) and authenticates `aad` and `tag`.
    ///
    /// Returns `false` if authentication fails. `out` then never holds the
    /// unauthenticated plaintext: depending on the backend it is left as it was
    /// or zeroed, so pass a buffer whose previous contents are not needed (the
    /// session passes a free slab slot).
    ///
    /// Panics if `cipher` and `out` differ in length.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn decrypt_into(
        &self,
        conn_id: u32,
        seq: u32,
        pkt_type: u8,
        aad: &[u8],
        cipher: &[u8],
        out: &mut [u8],
        tag: &[u8; AEAD_TAG_LEN],
    ) -> bool {
        assert_eq!(cipher.len(), out.len());
        let mut nonce_bytes = Self::make_nonce(conn_id, seq, pkt_type, 0);
        nonce_bytes[10] = aad.get(1).copied().unwrap_or(0);
        self.keys.rx.open(nonce_bytes, aad, cipher, out, tag)
    }

    /// Decrypts and authenticates `payload` in place against `aad` and `tag`.
    ///
    /// Returns `false` if authentication fails; `payload` is then either the
    /// untouched ciphertext or zeroed (backend-dependent), never unauthenticated
    /// plaintext, and the datagram must be dropped.
    #[inline]
    pub fn decrypt_in_place(
        &self,
        conn_id: u32,
        seq: u32,
        pkt_type: u8,
        aad: &[u8],
        payload: &mut [u8],
        tag: &[u8; AEAD_TAG_LEN],
    ) -> bool {
        let mut nonce_bytes = Self::make_nonce(conn_id, seq, pkt_type, 0);
        // Each authenticated media path has a separate nonce space.
        nonce_bytes[10] = aad.get(1).copied().unwrap_or(0);
        self.keys.rx.open_in_place(nonce_bytes, aad, payload, tag)
    }
}

// ============================================================================
// Layer 2: Post-Quantum Handshake Authentication (NIST FIPS 204 ML-DSA-65)
// ============================================================================

fn handshake_transcript(
    client_x25519: &[u8; 32],
    client_mlkem_ek: &[u8; MLKEM768_EK_LEN],
    server_x25519: &[u8; 32],
    mlkem_ct: &[u8; MLKEM768_CT_LEN],
) -> [u8; 64] {
    let mut h = blake3::Hasher::new_derive_key("wavey-rt v1 ml-dsa-65 handshake transcript");
    h.update(client_x25519);
    h.update(client_mlkem_ek);
    h.update(server_x25519);
    h.update(mlkem_ct);
    let mut out = [0u8; 64];
    h.finalize_xof().fill(&mut out);
    out
}

/// Public NIST FIPS 204 ML-DSA-65 peer/server identity verifying key (`1,952` bytes).
#[derive(Clone)]
pub struct IdentityPublicKey {
    pk: ml_dsa_65::PublicKey,
    bytes: [u8; MLDSA65_PK_LEN],
}

impl std::fmt::Debug for IdentityPublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IdentityPublicKey(ML-DSA-65)")
    }
}

impl IdentityPublicKey {
    pub fn from_bytes(bytes: [u8; MLDSA65_PK_LEN]) -> Option<Self> {
        let pk = ml_dsa_65::PublicKey::try_from_bytes(bytes).ok()?;
        Some(Self { pk, bytes })
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8; MLDSA65_PK_LEN] {
        &self.bytes
    }

    /// Verifies an ML-DSA-65 handshake signature over the canonical 1-RTT hybrid transcript.
    pub fn verify_handshake(
        &self,
        client_x25519: &[u8; 32],
        client_mlkem_ek: &[u8; MLKEM768_EK_LEN],
        server_x25519: &[u8; 32],
        mlkem_ct: &[u8; MLKEM768_CT_LEN],
        sig: &[u8; MLDSA65_SIG_LEN],
    ) -> bool {
        let transcript =
            handshake_transcript(client_x25519, client_mlkem_ek, server_x25519, mlkem_ct);
        self.pk.verify(&transcript, sig, HANDSHAKE_SIG_CTX)
    }
}

/// Long-term NIST FIPS 204 ML-DSA-65 peer/server identity signing keypair.
/// Wire-compatible with `wavey-rt-blood/crypto.blood::IdentityKeypair`.
pub struct IdentityKeypair {
    pk: ml_dsa_65::PublicKey,
    pk_bytes: [u8; MLDSA65_PK_LEN],
    sk: ml_dsa_65::PrivateKey,
}

impl std::fmt::Debug for IdentityKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IdentityKeypair(ML-DSA-65, <redacted>)")
    }
}

impl IdentityKeypair {
    pub fn generate() -> Self {
        let (pk, sk) = ml_dsa_65::KG::try_keygen().expect("ML-DSA-65 keygen");
        let pk_bytes = pk.clone().into_bytes();
        Self { pk, pk_bytes, sk }
    }

    pub fn from_seed(xi: &[u8; 32]) -> Self {
        let (pk, sk) = ml_dsa_65::KG::keygen_from_seed(xi);
        let pk_bytes = pk.clone().into_bytes();
        Self { pk, pk_bytes, sk }
    }

    #[inline]
    pub fn public_bytes(&self) -> [u8; MLDSA65_PK_LEN] {
        self.pk_bytes
    }

    #[inline]
    pub fn public_key(&self) -> IdentityPublicKey {
        IdentityPublicKey {
            pk: self.pk.clone(),
            bytes: self.pk_bytes,
        }
    }

    /// Hedged (OS CSPRNG) ML-DSA-65 signature over the canonical 1-RTT hybrid transcript.
    pub fn sign_handshake(
        &self,
        client_x25519: &[u8; 32],
        client_mlkem_ek: &[u8; MLKEM768_EK_LEN],
        server_x25519: &[u8; 32],
        mlkem_ct: &[u8; MLKEM768_CT_LEN],
    ) -> [u8; MLDSA65_SIG_LEN] {
        let transcript =
            handshake_transcript(client_x25519, client_mlkem_ek, server_x25519, mlkem_ct);
        self.sk
            .try_sign(&transcript, HANDSHAKE_SIG_CTX)
            .expect("ML-DSA-65 sign")
    }

    /// Deterministic ML-DSA-65 signature (`rnd = 0^32`) over the canonical handshake transcript.
    pub fn sign_handshake_deterministic(
        &self,
        client_x25519: &[u8; 32],
        client_mlkem_ek: &[u8; MLKEM768_EK_LEN],
        server_x25519: &[u8; 32],
        mlkem_ct: &[u8; MLKEM768_CT_LEN],
    ) -> [u8; MLDSA65_SIG_LEN] {
        let transcript =
            handshake_transcript(client_x25519, client_mlkem_ek, server_x25519, mlkem_ct);
        self.sk
            .try_sign_with_seed(&[0u8; 32], &transcript, HANDSHAKE_SIG_CTX)
            .expect("ML-DSA-65 deterministic sign")
    }
}

/// Server-side ML-DSA-65 authenticated 1-RTT hybrid X25519 + ML-KEM-768 encapsulation.
pub fn hybrid_encapsulate_authenticated(
    server_id: &IdentityKeypair,
    client_x25519: &[u8; 32],
    client_mlkem_ek: &[u8; MLKEM768_EK_LEN],
    psk: Option<&[u8]>,
) -> Option<([u8; 32], [u8; MLKEM768_CT_LEN], [u8; MLDSA65_SIG_LEN], SessionCrypto)> {
    let (server_x_pub, ct, crypto) = hybrid_encapsulate(client_x25519, client_mlkem_ek, psk)?;
    let sig = server_id.sign_handshake(client_x25519, client_mlkem_ek, &server_x_pub, &ct);
    Some((server_x_pub, ct, sig, crypto))
}

// ============================================================================
// Layer 3: Offline Hash-Based Root-of-Trust Certification (FIPS 205 SLH-DSA-SHA2-128s)
// ============================================================================

fn cert_body_encode(subject_pk: &[u8; MLDSA65_PK_LEN], not_before: u64, not_after: u64) -> [u8; 1968] {
    let mut out = [0u8; 1968];
    out[0..MLDSA65_PK_LEN].copy_from_slice(subject_pk);
    out[MLDSA65_PK_LEN..MLDSA65_PK_LEN + 8].copy_from_slice(&not_before.to_be_bytes());
    out[MLDSA65_PK_LEN + 8..1968].copy_from_slice(&not_after.to_be_bytes());
    out
}

/// Offline-signed certificate binding a server's ML-DSA-65 identity key to a validity window
/// under an SLH-DSA-SHA2-128s hash-based root of trust (zero lattice assumptions at the root).
#[derive(Clone)]
pub struct IdentityCert {
    pub subject_pk: [u8; MLDSA65_PK_LEN],
    pub not_before: u64,
    pub not_after: u64,
    pub sig: [u8; SLH128S_SIG_LEN],
}

impl IdentityCert {
    pub fn subject_key(&self) -> Option<IdentityPublicKey> {
        IdentityPublicKey::from_bytes(self.subject_pk)
    }

    pub const fn is_valid_at(&self, now_unix_s: u64) -> bool {
        now_unix_s >= self.not_before && now_unix_s <= self.not_after
    }
}

/// Public NIST FIPS 205 SLH-DSA-SHA2-128s root CA verifying key (`32` bytes).
#[derive(Clone)]
pub struct RootCaPublicKey {
    pk: slh_dsa_sha2_128s::PublicKey,
    bytes: [u8; SLH128S_PK_LEN],
}

impl std::fmt::Debug for RootCaPublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RootCaPublicKey(SLH-DSA-SHA2-128s)")
    }
}

impl RootCaPublicKey {
    pub fn from_bytes(bytes: [u8; SLH128S_PK_LEN]) -> Option<Self> {
        let pk = slh_dsa_sha2_128s::PublicKey::try_from_bytes(bytes).ok()?;
        Some(Self { pk, bytes })
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8; SLH128S_PK_LEN] {
        &self.bytes
    }

    /// Verifies `cert`'s validity window and `SLH-DSA-SHA2-128s` signature against this root CA.
    pub fn verify_identity_cert(&self, cert: &IdentityCert, now_unix_s: u64) -> bool {
        if !cert.is_valid_at(now_unix_s) {
            return false;
        }
        let body = cert_body_encode(&cert.subject_pk, cert.not_before, cert.not_after);
        self.pk.verify(&body, &cert.sig, IDENTITY_CERT_CTX)
    }
}

/// Offline NIST FIPS 205 SLH-DSA-SHA2-128s root CA signing keypair (`32` B pk, `64` B sk).
/// Wire-compatible with `wavey-rt-blood/crypto.blood::RootCaKeypair`.
pub struct RootCaKeypair {
    pk: slh_dsa_sha2_128s::PublicKey,
    pk_bytes: [u8; SLH128S_PK_LEN],
    sk: slh_dsa_sha2_128s::PrivateKey,
}

impl std::fmt::Debug for RootCaKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RootCaKeypair(SLH-DSA-SHA2-128s, <redacted>)")
    }
}

impl RootCaKeypair {
    pub fn generate() -> Self {
        let (pk, sk) = slh_dsa_sha2_128s::try_keygen().expect("SLH-DSA-SHA2-128s keygen");
        let pk_bytes = pk.clone().into_bytes();
        Self { pk, pk_bytes, sk }
    }

    pub fn from_seeds(sk_seed: &[u8; 16], sk_prf: &[u8; 16], pk_seed: &[u8; 16]) -> Self {
        let (pk, sk) = slh_dsa_sha2_128s::KG::keygen_from_seed(sk_seed, sk_prf, pk_seed);
        let pk_bytes = pk.clone().into_bytes();
        Self { pk, pk_bytes, sk }
    }

    #[inline]
    pub fn public_bytes(&self) -> [u8; SLH128S_PK_LEN] {
        self.pk_bytes
    }

    #[inline]
    pub fn public_key(&self) -> RootCaPublicKey {
        RootCaPublicKey {
            pk: self.pk.clone(),
            bytes: self.pk_bytes,
        }
    }

    /// Signs a server's ML-DSA-65 identity public key with hedged OS CSPRNG `SLH-DSA-SHA2-128s`.
    pub fn certify_identity(
        &self,
        subject_pk: &IdentityPublicKey,
        not_before: u64,
        not_after: u64,
    ) -> IdentityCert {
        let body = cert_body_encode(subject_pk.as_bytes(), not_before, not_after);
        let sig = self
            .sk
            .try_sign(&body, IDENTITY_CERT_CTX, true)
            .expect("SLH-DSA-SHA2-128s sign");
        IdentityCert {
            subject_pk: *subject_pk.as_bytes(),
            not_before,
            not_after,
            sig,
        }
    }

    /// Deterministic `SLH-DSA-SHA2-128s` identity certification (`opt_rand = PK.seed`).
    pub fn certify_identity_deterministic(
        &self,
        subject_pk: &IdentityPublicKey,
        not_before: u64,
        not_after: u64,
    ) -> IdentityCert {
        let body = cert_body_encode(subject_pk.as_bytes(), not_before, not_after);
        let sig = self
            .sk
            .try_sign(&body, IDENTITY_CERT_CTX, false)
            .expect("SLH-DSA-SHA2-128s deterministic sign");
        IdentityCert {
            subject_pk: *subject_pk.as_bytes(),
            not_before,
            not_after,
            sig,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x25519_and_gcm_round_trip() {
        let client = EphemeralKeypair::generate();
        let server = EphemeralKeypair::generate();
        let c = client.derive_session(&server.public_bytes(), Some(b"broadcast-psk"), true);
        let s = server.derive_session(&client.public_bytes(), Some(b"broadcast-psk"), false);

        let aad = [1u8; 24];
        let mut data = b"4K broadcast frame payload".to_vec();
        let orig = data.clone();
        let tag = c.encrypt_in_place(42, 7, 0, &aad, &mut data);
        assert_ne!(data, orig);
        assert!(s.decrypt_in_place(42, 7, 0, &aad, &mut data, &tag));
        assert_eq!(data, orig);
    }

    #[test]
    fn hybrid_x25519_mlkem768_and_aes256_gcm_round_trip() {
        let client = HybridKeypair::generate();
        let client_x = client.x25519_public_bytes();
        let client_ek = client.mlkem_ek_bytes();
        assert_eq!(client_ek.len(), 1184);

        let (server_x, ct, server_crypto) =
            hybrid_encapsulate(&client_x, &client_ek, Some(b"pqc-psk")).expect("encapsulate");
        assert_eq!(ct.len(), 1088);

        let client_crypto = client
            .decapsulate(&server_x, &ct, Some(b"pqc-psk"))
            .expect("decapsulate");

        let aad = [0x5Au8; 24];
        let mut data = b"post-quantum 4K broadcast frame".to_vec();
        let orig = data.clone();
        let tag = client_crypto.encrypt_in_place(99, 12, 0, &aad, &mut data);
        assert_ne!(data, orig);
        assert!(server_crypto.decrypt_in_place(99, 12, 0, &aad, &mut data, &tag));
        assert_eq!(data, orig);

        // Wrong PSK or tampered ciphertext must fail authentication.
        let wrong_crypto = client
            .decapsulate(&server_x, &ct, Some(b"wrong-psk"))
            .expect("decapsulate wrong psk");
        let mut bad = orig.clone();
        let bad_tag = wrong_crypto.encrypt_in_place(99, 13, 0, &aad, &mut bad);
        assert!(!server_crypto.decrypt_in_place(99, 13, 0, &aad, &mut bad, &bad_tag));
    }

    #[test]
    fn stateless_cookie_validates_ipv4_and_ipv6_buckets() {
        let ck = CookieKey::random();
        let peer4: SocketAddr = "198.51.100.7:9000".parse().unwrap();
        let pk = [0xABu8; 32];
        let c4 = ck.compute(peer4, &pk, 100);
        assert!(ck.verify(peer4, &pk, 100, &c4));
        assert!(ck.verify(peer4, &pk, 101, &c4));
        assert!(!ck.verify(peer4, &pk, 102, &c4));
        assert!(!ck.verify("198.51.100.8:9000".parse().unwrap(), &pk, 100, &c4));

        let peer6: SocketAddr = "[2001:db8::1]:9000".parse().unwrap();
        let c6 = ck.compute(peer6, &pk, 100);
        assert!(ck.verify(peer6, &pk, 100, &c6));
        assert!(ck.verify(peer6, &pk, 101, &c6));
        assert!(!ck.verify(peer6, &pk, 102, &c6));
        assert!(!ck.verify("[2001:db8::2]:9000".parse().unwrap(), &pk, 100, &c6));
        assert!(ck.verify(peer6, &pk, 0, &ck.compute(peer6, &pk, 0)));
    }

    #[test]
    fn rejects_low_order_x25519_and_invalid_mlkem_modulus_and_redacts_debug() {
        let low_order = [0u8; 32];
        let eph = EphemeralKeypair::generate();
        assert!(eph.try_derive_session(&low_order, None, true).is_none());

        let client = HybridKeypair::generate();
        let client_x = client.x25519_public_bytes();
        let client_ek = client.mlkem_ek_bytes();

        // Low-order X25519 rejected on both server encapsulate and client decapsulate.
        assert!(hybrid_encapsulate(&low_order, &client_ek, None).is_none());
        let (_sx, ct, sc) = hybrid_encapsulate(&client_x, &client_ek, None).expect("encapsulate");
        assert!(client.decapsulate(&low_order, &ct, None).is_none());

        // Invalid ML-KEM-768 encapsulation key (12-bit coeff 3329 >= q) rejected.
        let mut bad_ek = client_ek;
        bad_ek[0] = 0x01;
        bad_ek[1] = (bad_ek[1] & 0xf0) | 0x0d; // 0x0d01 == 3329
        assert!(hybrid_encapsulate(&client_x, &bad_ek, None).is_none());

        // Redacted Debug formatting across all secret-bearing types.
        assert_eq!(format!("{:?}", CookieKey::random()), "CookieKey(<redacted>)");
        assert_eq!(format!("{:?}", eph), "EphemeralKeypair(<redacted>)");
        assert_eq!(format!("{:?}", client), "HybridKeypair(<redacted>)");
        assert_eq!(
            format!("{:?}", sc),
            "SessionCrypto(AES-256-GCM, <redacted>)"
        );
    }

    #[test]
    fn deterministic_mlkem768_kat_matches_blood() {
        use fips203::ml_kem_768;
        use fips203::traits::{Decaps, Encaps, KeyGen, SerDes};

        // Matches wavey-rt-blood/core_tests.blood and crypto-and-netsim-epyc7713.txt byte-for-byte.
        let (ek, dk) = ml_kem_768::KG::keygen_from_seed([0x42u8; 32], [0x99u8; 32]);
        let ek_bytes = ek.clone().into_bytes();
        let (ss_e, ct) = ek.encaps_from_seed(&[0x5Au8; 32]);
        let ct_bytes = ct.clone().into_bytes();
        let ss_d = dk.try_decaps(&ct).expect("decaps");
        let ss_bytes = ss_e.into_bytes();
        assert_eq!(ss_bytes, ss_d.into_bytes());
        let ek_h = *blake3::hash(&ek_bytes).as_bytes();
        let ct_h = *blake3::hash(&ct_bytes).as_bytes();
        assert_eq!(
            (ek_h[0], ek_h[1], ek_h[30], ek_h[31]),
            (0xfa, 0x88, 0x2e, 0xb3)
        );
        assert_eq!(
            (ct_h[0], ct_h[1], ct_h[30], ct_h[31]),
            (0x70, 0x09, 0x4f, 0x20)
        );

        // The production implementation (libcrux-ml-kem) reproduces fips203 and
        // the Blood port bit for bit from the same d, z and m:
        // wavey-rt-blood/lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md.
        let mut seed = [0x42u8; 64];
        seed[32..].fill(0x99);
        let (prod_dk, prod_ek) = kem::generate_from_seed(&seed);
        assert_eq!(prod_ek, ek_bytes);
        let (prod_ct, prod_ss) = kem::EncapKey::parse(&prod_ek)
            .expect("valid ek")
            .encapsulate_with(&[0x5Au8; 32]);
        assert_eq!(prod_ct, ct_bytes);
        assert_eq!(*prod_ss, ss_bytes);
        assert_eq!(*prod_dk.decapsulate(&prod_ct), ss_bytes);
        assert_eq!(
            blake3::hash(&prod_ek).to_hex().as_str(),
            "fa88246c20b3b266f6dd762098c644f8758af78f1214964c87e50ac969082eb3"
        );
        assert_eq!(
            blake3::hash(&prod_ct).to_hex().as_str(),
            "7009ed573696212c03f7a1dc25d2ed804b0579ea8c478fa25420ec162f794f20"
        );
        assert_eq!(
            hex("aaf0c3ab6d9f20c9b41099880b2a9430ba0273ef006b2292509683d9572831a9"),
            prod_ss.to_vec()
        );
        assert_eq!(MLKEM768_EK_LEN, ml_kem_768::EK_LEN);
        assert_eq!(MLKEM768_CT_LEN, ml_kem_768::CT_LEN);
    }

    /// libcrux-ml-kem and fips203 interoperate in both directions on fresh
    /// random keys, and agree on the implicit-rejection secret for corrupted
    /// ciphertexts (FIPS 203 §6.3), which is what a tampered `ServerHello`
    /// decapsulates to.
    #[test]
    fn mlkem768_interoperates_with_fips203_both_directions() {
        use fips203::ml_kem_768;
        use fips203::traits::{Decaps, Encaps, KeyGen, SerDes};

        for round in 0..16u8 {
            // Production key pair, fips203 encapsulates to it.
            let (dk, ek_bytes) = kem::generate();
            let ek = ml_kem_768::EncapsKey::try_from_bytes(ek_bytes).expect("fips203 accepts ek");
            let (ss, ct) = ek.try_encaps().expect("fips203 encaps");
            let ct_bytes = ct.into_bytes();
            assert_eq!(*dk.decapsulate(&ct_bytes), ss.into_bytes());

            // fips203 key pair, production encapsulates to it.
            let (ek, dk) = ml_kem_768::KG::try_keygen().expect("fips203 keygen");
            let ek_bytes = ek.into_bytes();
            let (ct_bytes, ss) = kem::EncapKey::parse(&ek_bytes)
                .expect("libcrux accepts ek")
                .encapsulate();
            let ct = ml_kem_768::CipherText::try_from_bytes(ct_bytes).expect("ct");
            assert_eq!(dk.try_decaps(&ct).expect("decaps").into_bytes(), *ss);

            // Same seed in both: same keys, same implicit-rejection secret.
            let (d, z) = ([round; 32], [round ^ 0xC3; 32]);
            let mut seed = [0u8; 64];
            seed[..32].copy_from_slice(&d);
            seed[32..].copy_from_slice(&z);
            let (ref_ek, ref_dk) = ml_kem_768::KG::keygen_from_seed(d, z);
            let (prod_dk, prod_ek) = kem::generate_from_seed(&seed);
            assert_eq!(prod_ek, ref_ek.into_bytes());
            let (mut bad_ct, good_ss) = kem::EncapKey::parse(&prod_ek).unwrap().encapsulate();
            bad_ct[usize::from(round) * 67] ^= 1 << (round % 8);
            let rejected = prod_dk.decapsulate(&bad_ct);
            assert_ne!(*rejected, *good_ss);
            let ref_rejected = ref_dk
                .try_decaps(&ml_kem_768::CipherText::try_from_bytes(bad_ct).unwrap())
                .expect("implicit rejection never fails");
            assert_eq!(*rejected, ref_rejected.into_bytes());
        }

        // Encapsulation keys with an out-of-range coefficient are rejected by
        // both (FIPS 203 §7.2), wherever the coefficient sits.
        let (_dk, ek) = kem::generate();
        for coeff in [0usize, 1, 255, 256, 511, 767] {
            let mut bad = ek;
            // Coefficients are 12-bit little-endian, two per three bytes.
            let byte = coeff / 2 * 3;
            if coeff % 2 == 0 {
                bad[byte] = 0x01;
                bad[byte + 1] = (bad[byte + 1] & 0xf0) | 0x0d; // 0xd01 = 3329 = q
            } else {
                bad[byte + 1] = (bad[byte + 1] & 0x0f) | 0x10;
                bad[byte + 2] = 0xd0; // 0xd01 = 3329 = q
            }
            assert!(kem::EncapKey::parse(&bad).is_none(), "coeff {coeff}");
            assert!(ml_kem_768::EncapsKey::try_from_bytes(bad).is_err(), "coeff {coeff}");
            assert!(hybrid_encapsulate(&[9u8; 32], &bad, None).is_none());
        }
        assert!(kem::EncapKey::parse(&ek).is_some());
    }

    /// The hybrid handshake as the previous implementation computed it
    /// (fips203 + x25519-dalek, same BLAKE3 KDF), for interop tests.
    struct RefClient {
        x_secret: x25519_dalek::StaticSecret,
        x_public: [u8; 32],
        ek: [u8; MLKEM768_EK_LEN],
        dk: fips203::ml_kem_768::DecapsKey,
    }

    impl RefClient {
        fn generate() -> Self {
            use fips203::traits::{KeyGen, SerDes};
            let mut b = [0u8; 32];
            getrandom::getrandom(&mut b).unwrap();
            let x_secret = x25519_dalek::StaticSecret::from(b);
            let x_public = x25519_dalek::PublicKey::from(&x_secret).to_bytes();
            let (ek, dk) = fips203::ml_kem_768::KG::try_keygen().unwrap();
            Self {
                x_secret,
                x_public,
                ek: ek.into_bytes(),
                dk,
            }
        }

        fn decapsulate(
            &self,
            server_x: &[u8; 32],
            ct: &[u8; MLKEM768_CT_LEN],
            psk: Option<&[u8]>,
        ) -> Option<SessionCrypto> {
            use fips203::traits::{Decaps, SerDes};
            let ct_parsed = fips203::ml_kem_768::CipherText::try_from_bytes(*ct).ok()?;
            let pq = self.dk.try_decaps(&ct_parsed).ok()?.into_bytes();
            let x = self
                .x_secret
                .diffie_hellman(&x25519_dalek::PublicKey::from(*server_x));
            if !x.was_contributory() {
                return None;
            }
            Some(derive_hybrid_aes256(
                x.as_bytes(),
                &pq,
                &self.x_public,
                server_x,
                &self.ek,
                ct,
                psk,
                true,
            ))
        }
    }

    fn ref_hybrid_encapsulate(
        client_x: &[u8; 32],
        client_ek: &[u8; MLKEM768_EK_LEN],
        psk: Option<&[u8]>,
    ) -> Option<([u8; 32], [u8; MLKEM768_CT_LEN], SessionCrypto)> {
        use fips203::traits::{Encaps, SerDes};
        let ek = fips203::ml_kem_768::EncapsKey::try_from_bytes(*client_ek).ok()?;
        let mut b = [0u8; 32];
        getrandom::getrandom(&mut b).unwrap();
        let secret = x25519_dalek::StaticSecret::from(b);
        let server_x = x25519_dalek::PublicKey::from(&secret).to_bytes();
        let x = secret.diffie_hellman(&x25519_dalek::PublicKey::from(*client_x));
        if !x.was_contributory() {
            return None;
        }
        let (pq, ct) = ek.try_encaps().ok()?;
        let ct = ct.into_bytes();
        let crypto = derive_hybrid_aes256(
            x.as_bytes(),
            &pq.into_bytes(),
            client_x,
            &server_x,
            client_ek,
            &ct,
            psk,
            false,
        );
        Some((server_x, ct, crypto))
    }

    /// Both ends hold the same session: hello tags verify and packets flow in
    /// both directions.
    fn assert_same_session(client: &SessionCrypto, server: &SessionCrypto) {
        let msg = b"canonical hello bytes";
        assert!(server.verify_hello(msg, &client.sign_hello(msg)));
        assert!(client.verify_hello(msg, &server.sign_hello(msg)));
        let aad = [0x42u8; 24];
        for (a, b) in [(client, server), (server, client)] {
            let plain: Vec<u8> = (0..1316).map(|i| (i * 3) as u8).collect();
            let mut ct = vec![0u8; plain.len()];
            let tag = a.encrypt_into(5, 6, 0, &aad, &plain, &mut ct);
            let mut out = vec![0u8; plain.len()];
            assert!(b.decrypt_into(5, 6, 0, &aad, &ct, &mut out, &tag));
            assert_eq!(out, plain);
        }
    }

    /// Wire compatibility of the whole 1-RTT hybrid handshake with the
    /// previous implementation, in both roles, with and without a PSK.
    #[test]
    fn hybrid_handshake_interoperates_with_previous_implementation() {
        for psk in [None, Some(&b"pqc-psk"[..])] {
            for _ in 0..4 {
                // New client <-> old server.
                let client = HybridKeypair::generate();
                let (sx, ct, server) = ref_hybrid_encapsulate(
                    &client.x25519_public_bytes(),
                    &client.mlkem_ek_bytes(),
                    psk,
                )
                .expect("reference server accepts the new client's keys");
                let c = client.decapsulate(&sx, &ct, psk).expect("decapsulate");
                assert_same_session(&c, &server);

                // Old client <-> new server.
                let old = RefClient::generate();
                let (sx, ct, server) =
                    hybrid_encapsulate(&old.x_public, &old.ek, psk).expect("encapsulate");
                let c = old.decapsulate(&sx, &ct, psk).expect("reference decapsulate");
                assert_same_session(&c, &server);

                // New <-> new, and a tampered ciphertext or PSK gives a different session.
                let client = HybridKeypair::generate();
                let (sx, mut ct, server) = hybrid_encapsulate(
                    &client.x25519_public_bytes(),
                    &client.mlkem_ek_bytes(),
                    psk,
                )
                .unwrap();
                assert_same_session(&client.decapsulate(&sx, &ct, psk).unwrap(), &server);
                let other = client.decapsulate(&sx, &ct, Some(b"other")).unwrap();
                assert!(!server.verify_hello(b"m", &other.sign_hello(b"m")));
                ct[500] ^= 4;
                let other = client.decapsulate(&sx, &ct, psk).unwrap();
                assert!(!server.verify_hello(b"m", &other.sign_hello(b"m")));
            }
        }
        // The cached encapsulation key is stable across calls (it is re-sent
        // on every ClientHello retransmission).
        let kp = HybridKeypair::generate();
        assert_eq!(kp.mlkem_ek_bytes(), kp.mlkem_ek_bytes());
        assert_eq!(kp.x25519_public_bytes(), kp.x25519_public_bytes());
    }

    /// RFC 7748 §6.1 test vector on the selected X25519 backend and on dalek.
    #[test]
    fn x25519_rfc7748_vector() {
        let a: [u8; 32] = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a")
            .try_into()
            .unwrap();
        let a_pub = hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a");
        let b: [u8; 32] = hex("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb")
            .try_into()
            .unwrap();
        let b_pub = hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
        let shared = hex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");

        macro_rules! check {
            ($m:ident) => {{
                let (sa, pa) = $m::Secret::from_bytes(&a);
                let (sb, pb) = $m::Secret::from_bytes(&b);
                assert_eq!(pa.to_vec(), a_pub);
                assert_eq!(pb.to_vec(), b_pub);
                assert_eq!(sa.dh(&pb).unwrap().to_vec(), shared);
                assert_eq!(sb.dh(&pa).unwrap().to_vec(), shared);
            }};
        }
        check!(xdh);
        check!(xdh_dalek);
    }

    /// The selected X25519 backend agrees with x25519-dalek on public keys,
    /// shared secrets (including unclamped secrets, non-canonical peer
    /// u-coordinates and peers with the top bit set) and on which peer keys
    /// are rejected as low order.
    #[test]
    fn x25519_selected_backend_matches_dalek() {
        let mut state = *blake3::hash(b"x25519 cross-check").as_bytes();
        let mut next = move || {
            state = *blake3::hash(&state).as_bytes();
            state
        };
        for i in 0..200 {
            let mut secret = next();
            let mut peer = next();
            match i % 8 {
                1 => secret = [0xFF; 32],              // every clamped bit set the wrong way
                2 => secret = [0x00; 32],
                3 => peer[31] |= 0x80,                 // top bit must be ignored
                4 => {
                    // Non-canonical u in [p, 2^255): reduced mod p by both.
                    peer = [0xFF; 32];
                    peer[0] = 0xED + (i as u8 % 19);
                    peer[31] = 0x7F;
                    if peer[0] <= 0xEE {
                        peer[0] = 0xF0; // skip p and p + 1 (low order, checked below)
                    }
                }
                _ => {}
            }
            let (s1, p1) = xdh::Secret::from_bytes(&secret);
            let (s2, p2) = xdh_dalek::Secret::from_bytes(&secret);
            assert_eq!(p1, p2, "public key, case {i}");
            let (d1, d2) = (s1.dh(&peer), s2.dh(&peer));
            assert_eq!(d1.as_deref(), d2.as_deref(), "shared secret, case {i}");
            assert!(d1.is_some(), "case {i}");
        }

        // The small-order points of Curve25519 (and their non-canonical forms),
        // with and without the ignored top bit: no contribution from our key.
        let low_order = [
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0100000000000000000000000000000000000000000000000000000000000000",
            "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800",
            "5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157",
            "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
            "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
            "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        ];
        for point in low_order {
            for top_bit in [0u8, 0x80] {
                let mut peer: [u8; 32] = hex(point).try_into().unwrap();
                peer[31] |= top_bit;
                for _ in 0..4 {
                    let secret = next();
                    assert!(xdh::Secret::from_bytes(&secret).0.dh(&peer).is_none());
                    assert!(xdh_dalek::Secret::from_bytes(&secret).0.dh(&peer).is_none());
                }
                let eph = EphemeralKeypair::generate();
                assert!(eph.try_derive_session(&peer, None, true).is_none());
                let client = HybridKeypair::generate();
                assert!(hybrid_encapsulate(&peer, &client.mlkem_ek_bytes(), None).is_none());
                let (_sx, ct, _s) = hybrid_encapsulate(
                    &client.x25519_public_bytes(),
                    &client.mlkem_ek_bytes(),
                    None,
                )
                .unwrap();
                assert!(client.decapsulate(&peer, &ct, None).is_none());
            }
        }
    }

    /// `EphemeralKeypair` sessions interoperate with x25519-dalek + the same KDF.
    #[test]
    fn ephemeral_keypair_interoperates_with_dalek() {
        let ours = EphemeralKeypair::generate();
        let (theirs, their_pub) = xdh_dalek::Secret::from_bytes(&[0x5Cu8; 32]);
        let shared = theirs.dh(&ours.public_bytes()).unwrap();
        for psk in [None, Some(&b"broadcast-psk"[..])] {
            let mut h = blake3::Hasher::new_derive_key("wavey-rt v1 aes256 session key");
            h.update(&shared[..]);
            if let Some(p) = psk {
                h.update(p);
            }
            let mut out = [0u8; 64];
            h.finalize_xof().fill(&mut out);
            let (first, second): ([u8; 32], [u8; 32]) =
                (out[..32].try_into().unwrap(), out[32..].try_into().unwrap());
            // We are the initiator: tx = first half; the peer mirrors it.
            let peer = SessionCrypto::from_keys(second, first);
            assert_same_session(&ours.derive_session(&their_pub, psk, true), &peer);
        }
    }

    #[test]
    fn three_layer_pqc_auth_and_slh_dsa_root_cert_round_trip() {
        // Layer 3: Offline SLH-DSA-SHA2-128s Root CA certifies server's ML-DSA-65 identity key.
        let ca = RootCaKeypair::from_seeds(&[0x11u8; 16], &[0x22u8; 16], &[0x33u8; 16]);
        let ca_pk = ca.public_key();
        let server_id = IdentityKeypair::from_seed(&[0x77u8; 32]);
        let cert = ca.certify_identity_deterministic(&server_id.public_key(), 1_700_000_000, 1_900_000_000);
        assert!(ca_pk.verify_identity_cert(&cert, 1_800_000_000));
        assert!(!ca_pk.verify_identity_cert(&cert, 1_699_999_999)); // not yet valid
        assert!(!ca_pk.verify_identity_cert(&cert, 1_900_000_001)); // expired

        let mut bad_cert = cert.clone();
        bad_cert.not_after += 1;
        assert!(!ca_pk.verify_identity_cert(&bad_cert, 1_800_000_000));

        // Layer 2 + Layer 1: Authenticated 1-RTT hybrid X25519 + ML-KEM-768 + ML-DSA-65 handshake.
        let expected_server_pk = cert.subject_key().expect("valid subject pk");
        let client = HybridKeypair::generate();
        let client_x = client.x25519_public_bytes();
        let client_ek = client.mlkem_ek_bytes();
        let (server_x, ct, sig, server_c) =
            hybrid_encapsulate_authenticated(&server_id, &client_x, &client_ek, None)
                .expect("auth encaps");
        let client_c = client
            .decapsulate_authenticated(&expected_server_pk, &server_x, &ct, &sig, None)
            .expect("auth decaps");

        let aad = [0x21u8; 24];
        let mut msg = b"3-layer NIST PQC verified broadcast frame".to_vec();
        let orig = msg.clone();
        let tag = client_c.encrypt_in_place(10, 1, 0, &aad, &mut msg);
        assert!(server_c.decrypt_in_place(10, 1, 0, &aad, &mut msg, &tag));
        assert_eq!(msg, orig);

        // Wrong server identity or MITM key swap must fail authentication.
        let rogue_id = IdentityKeypair::from_seed(&[0x88u8; 32]);
        assert!(client
            .decapsulate_authenticated(&rogue_id.public_key(), &server_x, &ct, &sig, None)
            .is_none());
        let mut bad_sx = server_x;
        bad_sx[0] ^= 1;
        assert!(client
            .decapsulate_authenticated(&expected_server_pk, &bad_sx, &ct, &sig, None)
            .is_none());

        // Redacted Debug on new keypair types.
        assert_eq!(format!("{:?}", server_id), "IdentityKeypair(ML-DSA-65, <redacted>)");
        assert_eq!(format!("{:?}", ca), "RootCaKeypair(SLH-DSA-SHA2-128s, <redacted>)");

        // Deterministic Rust <-> Blood 3-layer PQC cross-interop KAT checks (mirrored in core_tests.blood).
        let d_sig = server_id.sign_handshake_deterministic(
            &[0x11u8; 32],
            &[0x22u8; 1184],
            &[0x33u8; 32],
            &[0x44u8; 1088],
        );
        let d_sig_h = *blake3::hash(&d_sig).as_bytes();
        let cert_sig_h = *blake3::hash(&cert.sig).as_bytes();
        let ca_pk_b = ca.public_bytes();
        assert_eq!(
            (d_sig_h[0], d_sig_h[1], d_sig_h[30], d_sig_h[31]),
            (0x94, 0x6c, 0xec, 0x9c)
        );
        assert_eq!(
            (cert_sig_h[0], cert_sig_h[1], cert_sig_h[30], cert_sig_h[31]),
            (0xf2, 0xd8, 0x8b, 0x97)
        );
        assert_eq!(
            (ca_pk_b[0], ca_pk_b[1], ca_pk_b[30], ca_pk_b[31]),
            (0x33, 0x33, 0x67, 0x19)
        );
    }

    // ------------------------------------------------------------------
    // AEAD backends (crypto-1): the selected backend must be byte-identical
    // to the pure-Rust reference for the session nonce / AAD / tag layout.
    // ------------------------------------------------------------------

    // Includes both sides of the aarch64 small / large payload split (768 B).
    const AEAD_TEST_LENS: [usize; 35] = [
        0, 1, 15, 16, 17, 31, 32, 33, 47, 48, 63, 64, 65, 127, 128, 129, 188, 255, 256, 257, 511,
        512, 751, 752, 767, 768, 769, 1023, 1024, 1316, 1448, 1456, 1471, 1472, 2048,
    ];

    fn test_keys() -> ([u8; 32], [u8; 32]) {
        let (mut k1, mut k2) = ([0u8; 32], [0u8; 32]);
        for i in 0..32 {
            k1[i] = i as u8;
            k2[i] = 0xA0 ^ (i as u8).wrapping_mul(7);
        }
        (k1, k2)
    }

    /// The session nonce layout, restated independently of `make_nonce`.
    fn ref_nonce(conn_id: u32, seq: u32, pkt_type: u8, aad: &[u8]) -> [u8; 12] {
        let c = conn_id.to_be_bytes();
        let q = seq.to_be_bytes();
        let path = if aad.len() > 1 { aad[1] } else { 0 };
        [c[0], c[1], c[2], c[3], q[0], q[1], q[2], q[3], pkt_type, 0, path, 0]
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn aead_backend_name_matches_build() {
        let expect = if cfg!(all(feature = "fast-aead", target_arch = "x86_64")) {
            "ring"
        } else if cfg!(all(
            feature = "fast-aead",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "macos")
        )) {
            "aws-lc-rs"
        } else {
            "aes-gcm"
        };
        assert_eq!(AEAD_BACKEND, expect);
        assert_eq!(aead_portable::NAME, "aes-gcm");
    }

    /// McGrew & Viega GCM spec test case 16 (AES-256, 96-bit IV, AAD) on the
    /// selected backend and on the pure-Rust one, in all four call shapes.
    #[test]
    fn aead_gcm_spec_test_case_16() {
        let key: [u8; 32] =
            hex("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308")
                .try_into()
                .unwrap();
        let nonce: [u8; 12] = hex("cafebabefacedbaddecaf888").try_into().unwrap();
        let aad = hex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let plain = hex(concat!(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72",
            "1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39"
        ));
        let cipher = hex(concat!(
            "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa",
            "8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662"
        ));
        let tag: [u8; 16] = hex("76fc6ece0f4e1768cddf8853bb2d551b").try_into().unwrap();

        macro_rules! check {
            ($key:expr) => {{
                let k = $key;
                let mut out = vec![0u8; plain.len()];
                assert_eq!(k.seal(nonce, &aad, &plain, &mut out), tag);
                assert_eq!(out, cipher);
                let mut buf = plain.clone();
                assert_eq!(k.seal_in_place(nonce, &aad, &mut buf), tag);
                assert_eq!(buf, cipher);
                let mut back = vec![0u8; plain.len()];
                assert!(k.open(nonce, &aad, &cipher, &mut back, &tag));
                assert_eq!(back, plain);
                assert!(k.open_in_place(nonce, &aad, &mut buf, &tag));
                assert_eq!(buf, plain);
            }};
        }
        check!(aead::Key::new(&key));
        check!(aead_portable::Key::new(&key));
    }

    /// Selected backend vs the pure-Rust reference over many lengths, both AAD
    /// sizes on the wire (16 B feedback header, 24 B media header), several
    /// connection ids / sequence numbers / packet types / path ids: identical
    /// ciphertext and tag, and each opens what the other sealed.
    #[test]
    fn aead_selected_backend_is_byte_identical_to_rustcrypto() {
        let (k1, k2) = test_keys();
        let tx = SessionCrypto::from_keys(k1, k2);
        let rx = SessionCrypto::from_keys(k2, k1);
        let reference = aead_portable::Key::new(&k1);

        for (n, &len) in AEAD_TEST_LENS.iter().enumerate() {
            for aad_len in [0usize, 1, 16, 24] {
                for round in 0..3u32 {
                    let aad: Vec<u8> = (0..aad_len)
                        .map(|i| (i as u8).wrapping_mul(29) ^ (n as u8) ^ (round as u8) << 6)
                        .collect();
                    let plain: Vec<u8> = (0..len).map(|i| (i * 131 + 7 + n) as u8).collect();
                    let conn = 0xDEAD_BEEFu32.wrapping_mul(round + 1).wrapping_add(n as u32);
                    let seq = 0xFFFF_FFF0u32.wrapping_add(len as u32).wrapping_add(round);
                    let pkt_type = ((n as u32 + round) % 4) as u8;
                    let nonce = ref_nonce(conn, seq, pkt_type, &aad);

                    let mut want = vec![0u8; len];
                    let want_tag = reference.seal(nonce, &aad, &plain, &mut want);

                    // Out of place.
                    let mut got = vec![0xEEu8; len];
                    let tag = tx.encrypt_into(conn, seq, pkt_type, &aad, &plain, &mut got);
                    assert_eq!(got, want, "encrypt_into len={len} aad={aad_len}");
                    assert_eq!(tag, want_tag, "encrypt_into tag len={len} aad={aad_len}");
                    // In place.
                    let mut buf = plain.clone();
                    let tag = tx.encrypt_in_place(conn, seq, pkt_type, &aad, &mut buf);
                    assert_eq!(buf, want, "encrypt_in_place len={len} aad={aad_len}");
                    assert_eq!(tag, want_tag);

                    // The selected backend opens the reference's output...
                    let mut out = vec![0xEEu8; len];
                    assert!(rx.decrypt_into(conn, seq, pkt_type, &aad, &want, &mut out, &want_tag));
                    assert_eq!(out, plain);
                    let mut buf = want.clone();
                    assert!(rx.decrypt_in_place(conn, seq, pkt_type, &aad, &mut buf, &want_tag));
                    assert_eq!(buf, plain);
                    // ...and the reference opens the selected backend's output.
                    let mut out = vec![0xEEu8; len];
                    assert!(reference.open(nonce, &aad, &got, &mut out, &tag));
                    assert_eq!(out, plain);
                    let mut buf = got.clone();
                    assert!(reference.open_in_place(nonce, &aad, &mut buf, &tag));
                    assert_eq!(buf, plain);
                }
            }
        }
    }

    /// Digest of the wire bytes the original (RustCrypto-only) implementation
    /// produced for these inputs, recorded from the commit before the backends
    /// were added: pins the nonce / AAD / tag layout itself.
    #[test]
    fn aead_wire_bytes_match_pre_backend_golden_digest() {
        let (k1, k2) = test_keys();
        let tx = SessionCrypto::from_keys(k1, k2);
        let mut h = blake3::Hasher::new();
        for (n, &len) in [0usize, 1, 15, 16, 17, 48, 188, 1316, 1448, 1456, 1472]
            .iter()
            .enumerate()
        {
            for aad_len in [16usize, 24] {
                let aad: Vec<u8> = (0..aad_len)
                    .map(|i| (i as u8).wrapping_mul(29) ^ (n as u8) ^ 0x40)
                    .collect();
                let plain: Vec<u8> = (0..len).map(|i| (i * 131 + 7 + n) as u8).collect();
                let conn = 0xDEAD_BEEFu32.wrapping_add(n as u32);
                let seq = 0xFFFF_FFF0u32.wrapping_add(len as u32);
                let pkt_type = (n % 4) as u8;
                let mut ct = vec![0u8; len];
                let tag = tx.encrypt_into(conn, seq, pkt_type, &aad, &plain, &mut ct);
                if len == 48 && aad_len == 24 {
                    assert_eq!(ct[..8], [0x5d, 0xec, 0xb2, 0x71, 0xb3, 0xc9, 0x41, 0xfc]);
                    assert_eq!(
                        tag,
                        [
                            0x21, 0x37, 0x3e, 0xfa, 0x4d, 0xaf, 0x80, 0xe4, 0x6f, 0xbe, 0xd2, 0x81,
                            0x13, 0x45, 0x3d, 0xaf
                        ]
                    );
                }
                h.update(&ct);
                h.update(&tag);
            }
        }
        assert_eq!(
            h.finalize().to_hex().as_str(),
            "1a4668d183598222153045a9dbda96d3b08d666b257f3b226e6ddd632a843c92"
        );
        assert_eq!(
            tx.sign_hello(b"wavey-rt hello")[..8],
            [0x63, 0x3d, 0x39, 0x1b, 0x85, 0x26, 0x9a, 0x28]
        );
    }

    /// A forged tag, AAD, ciphertext, sequence number, connection id, packet
    /// type or path id must fail on both open paths, and the destination must
    /// never be left holding the unauthenticated plaintext. `decrypt_into`'s
    /// destination models the session's free slab slot: stale bytes before,
    /// stale-or-zero bytes after a failure, and still usable for the next
    /// (genuine) packet.
    #[test]
    fn aead_forgeries_fail_and_never_expose_plaintext() {
        let (k1, k2) = test_keys();
        let tx = SessionCrypto::from_keys(k1, k2);
        let rx = SessionCrypto::from_keys(k2, k1);
        let (conn, seq, pt) = (0x0102_0304u32, 77u32, 0u8);

        for &len in &[1usize, 15, 16, 17, 48, 188, 767, 768, 1316, 1456] {
            for aad_len in [16usize, 24] {
                let aad: Vec<u8> = (0..aad_len).map(|i| 0x30 + i as u8).collect();
                let plain: Vec<u8> = (0..len).map(|i| (i * 31 + 3) as u8 | 1).collect();
                let mut cipher = vec![0u8; len];
                let tag = tx.encrypt_into(conn, seq, pt, &aad, &plain, &mut cipher);

                // (conn, seq, pkt_type, aad, cipher, tag) variants that must all fail.
                let mut bad_tag = tag;
                bad_tag[len % 16] ^= 0x01;
                let mut bad_tag_last = tag;
                bad_tag_last[15] ^= 0x80;
                let mut bad_aad = aad.clone();
                bad_aad[aad_len - 1] ^= 0x01;
                let mut bad_path = aad.clone();
                bad_path[1] ^= 0x01; // path id: changes AAD and nonce
                let mut bad_ct = cipher.clone();
                bad_ct[len / 2] ^= 0x10;
                let cases: Vec<(u32, u32, u8, &[u8], &[u8], [u8; 16])> = vec![
                    (conn, seq, pt, &aad, &cipher, bad_tag),
                    (conn, seq, pt, &aad, &cipher, bad_tag_last),
                    (conn, seq, pt, &aad, &cipher, [0u8; 16]),
                    (conn, seq, pt, &bad_aad, &cipher, tag),
                    (conn, seq, pt, &bad_path, &cipher, tag),
                    (conn, seq, pt, &aad[..aad_len - 1], &cipher, tag),
                    (conn, seq, pt, &aad, &bad_ct, tag),
                    (conn, seq.wrapping_add(1), pt, &aad, &cipher, tag),
                    (conn ^ 1, seq, pt, &aad, &cipher, tag),
                    (conn, seq, pt ^ 1, &aad, &cipher, tag),
                ];

                // One long-lived destination, like a slab slot that is reused.
                let stale: Vec<u8> = (0..len).map(|i| 0xA5 ^ (i as u8)).collect();
                let mut slot = stale.clone();
                for (i, (c, q, t, a, ct, tg)) in cases.iter().enumerate() {
                    assert!(
                        !rx.decrypt_into(*c, *q, *t, a, ct, &mut slot, tg),
                        "decrypt_into accepted forgery {i} len={len}"
                    );
                    let zeroed = slot.iter().all(|&b| b == 0);
                    assert!(
                        slot == stale || zeroed,
                        "decrypt_into left partial output after forgery {i} len={len}"
                    );
                    assert_ne!(slot, plain, "decrypt_into exposed plaintext, forgery {i}");
                    // A failed open may zero the slot; it stays stale-or-zero from here on.
                    slot.copy_from_slice(&stale);

                    let mut buf = ct.to_vec();
                    assert!(
                        !rx.decrypt_in_place(*c, *q, *t, a, &mut buf, tg),
                        "decrypt_in_place accepted forgery {i} len={len}"
                    );
                    let zeroed = buf.iter().all(|&b| b == 0);
                    assert!(
                        buf == *ct || zeroed,
                        "decrypt_in_place left partial output after forgery {i} len={len}"
                    );
                    assert_ne!(buf, plain, "decrypt_in_place exposed plaintext, forgery {i}");
                }

                // The same slot then takes the genuine packet.
                let mut slot = vec![0u8; len];
                assert!(!rx.decrypt_into(conn, seq, pt, &aad, &cipher, &mut slot, &bad_tag));
                assert!(rx.decrypt_into(conn, seq, pt, &aad, &cipher, &mut slot, &tag));
                assert_eq!(slot, plain);
                // Keys are directional: the sender's own rx key must not open it.
                let mut buf = cipher.clone();
                assert!(!tx.decrypt_in_place(conn, seq, pt, &aad, &mut buf, &tag));
            }
        }

        // Empty payload (tag-only packet): the tag still authenticates the AAD.
        let aad = [7u8; 16];
        let tag = tx.encrypt_into(conn, seq, pt, &aad, &[], &mut []);
        assert!(rx.decrypt_into(conn, seq, pt, &aad, &[], &mut [], &tag));
        assert!(rx.decrypt_in_place(conn, seq, pt, &aad, &mut [], &tag));
        let mut bad = tag;
        bad[0] ^= 1;
        assert!(!rx.decrypt_into(conn, seq, pt, &aad, &[], &mut [], &bad));
        assert!(!rx.decrypt_in_place(conn, seq, pt, &[8u8; 16], &mut [], &tag));
    }

    #[test]
    #[should_panic]
    fn encrypt_into_panics_on_length_mismatch() {
        let c = SessionCrypto::from_keys([1; 32], [2; 32]);
        let _ = c.encrypt_into(1, 1, 0, &[0u8; 24], &[0u8; 32], &mut [0u8; 31]);
    }

    #[test]
    #[should_panic]
    fn decrypt_into_panics_on_length_mismatch() {
        let c = SessionCrypto::from_keys([1; 32], [2; 32]);
        let _ = c.decrypt_into(1, 1, 0, &[0u8; 24], &[0u8; 32], &mut [0u8; 33], &[0u8; 16]);
    }

    /// `SessionCrypto` is `Clone + Send + Sync`; clones used from several
    /// threads at once produce the same bytes as the original.
    #[test]
    fn session_crypto_is_clone_send_sync_and_thread_safe() {
        fn assert_bounds<T: Clone + Send + Sync + 'static>() {}
        assert_bounds::<SessionCrypto>();
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<HybridKeypair>();
        assert_send_sync::<EphemeralKeypair>();
        assert_send_sync::<CookieKey>();

        let (k1, k2) = test_keys();
        let tx = SessionCrypto::from_keys(k1, k2);
        let rx = SessionCrypto::from_keys(k2, k1);
        let aad = [0x11u8; 24];
        let plain: Vec<u8> = (0..1316).map(|i| (i * 7) as u8).collect();
        let mut want = vec![0u8; plain.len()];
        let want_tag = tx.encrypt_into(9, 1234, 0, &aad, &plain, &mut want);

        let handles: Vec<_> = (0..8)
            .map(|t| {
                let (tx, rx) = (tx.clone(), rx.clone());
                let (plain, want) = (plain.clone(), want.clone());
                std::thread::spawn(move || {
                    for i in 0..200u32 {
                        let mut ct = vec![0u8; plain.len()];
                        let tag = tx.encrypt_into(9, 1234, 0, &aad, &plain, &mut ct);
                        assert_eq!(ct, want);
                        assert_eq!(tag, want_tag);
                        let mut out = vec![0u8; plain.len()];
                        assert!(rx.decrypt_into(9, 1234, 0, &aad, &ct, &mut out, &tag));
                        assert_eq!(out, plain);
                        // Per-thread distinct nonces as well.
                        let seq = t * 1000 + i;
                        let mut buf = plain.clone();
                        let tag = tx.encrypt_in_place(t, seq, 1, &aad, &mut buf);
                        assert!(rx.clone().decrypt_in_place(t, seq, 1, &aad, &mut buf, &tag));
                        assert_eq!(buf, plain);
                    }
                })
            })
            .collect();
        drop((tx, rx)); // the originals may go first
        for h in handles {
            h.join().unwrap();
        }
    }

    // ------------------------------------------------------------------
    // Per-session crypto state (crypto-6)
    // ------------------------------------------------------------------

    /// `SessionCrypto` is one pointer wide (so is `Option<SessionCrypto>`, as
    /// `SessionConfig` holds it), clones share one key block, and the block
    /// goes away with the last clone.
    #[test]
    fn session_crypto_is_one_pointer_and_clones_share_keys() {
        use std::mem::size_of;
        assert_eq!(size_of::<SessionCrypto>(), size_of::<usize>());
        assert_eq!(size_of::<Option<SessionCrypto>>(), size_of::<usize>());

        let a = SessionCrypto::from_keys([1; 32], [2; 32]);
        let weak = std::sync::Arc::downgrade(&a.keys);
        let b = a.clone();
        let c = b.clone();
        assert!(std::sync::Arc::ptr_eq(&a.keys, &b.keys));
        assert_eq!(weak.strong_count(), 3);

        // A clone keeps working after the original is gone.
        let peer = SessionCrypto::from_keys([2; 32], [1; 32]);
        let aad = [3u8; 24];
        let mut buf = *b"slim session state";
        let tag = a.encrypt_in_place(1, 2, 0, &aad, &mut buf);
        drop(a);
        drop(b);
        assert_eq!(weak.strong_count(), 1);
        assert!(peer.decrypt_in_place(1, 2, 0, &aad, &mut buf, &tag));
        assert_eq!(&buf, b"slim session state");
        let tag = c.encrypt_in_place(1, 3, 0, &aad, &mut buf);
        assert!(peer.decrypt_in_place(1, 3, 0, &aad, &mut buf, &tag));
        assert!(peer.verify_hello(b"hello", &c.sign_hello(b"hello")));
        drop(c);
        assert!(weak.upgrade().is_none(), "keys freed with the last clone");
    }

    /// The key block holds two AEAD keys and two 32-byte hello keys and
    /// nothing from the handshake (no KEM ciphertext, encapsulation key or
    /// X25519 material), and no AES decryption schedule.
    #[test]
    fn session_keys_hold_no_handshake_material() {
        use std::mem::size_of;
        assert_eq!(size_of::<SessionKeys>(), 2 * size_of::<aead::Key>() + 64);
        // The pure-Rust key carries the encryption schedule only.
        assert!(
            size_of::<aead_portable::Key>() < size_of::<aes_gcm::Aes256Gcm>(),
            "{} vs {}",
            size_of::<aead_portable::Key>(),
            size_of::<aes_gcm::Aes256Gcm>()
        );
        // The client's transient handshake state: X25519 key, cached ek, ML-KEM dk.
        assert!(size_of::<HybridKeypair>() <= 32 + 32 + MLKEM768_EK_LEN + 2400 + 16);
    }

    // ------------------------------------------------------------------
    // Key wipe: once per session, never per packet
    // ------------------------------------------------------------------

    /// Drops `value` in place and returns the bytes its storage holds
    /// afterwards. Only for types whose `Drop` writes every byte (the wiped
    /// key wrappers), so that all bytes read back are initialised.
    fn bytes_after_drop<T>(value: T) -> Vec<u8> {
        let mut slot = std::mem::MaybeUninit::new(value);
        // SAFETY: `slot` holds a valid `T`, dropped exactly once here; the
        // storage stays owned by `slot`, and the caller's `T` has written all
        // `size_of::<T>()` bytes in its `Drop`, so they may be read as `u8`.
        unsafe {
            std::ptr::drop_in_place(slot.as_mut_ptr());
            std::slice::from_raw_parts(slot.as_ptr().cast::<u8>(), std::mem::size_of::<T>())
                .to_vec()
        }
    }

    /// The pure-Rust key (the whole AES-256 encryption schedule and the GHASH
    /// key) is all zeroes after it is dropped, and it worked before that.
    #[test]
    fn portable_aead_key_is_wiped_on_drop() {
        let (k1, _) = test_keys();
        let key = aead_portable::Key::new(&k1);
        let mut buf = [0x5au8; 64];
        let tag = key.seal_in_place([7; 12], b"aad", &mut buf);
        assert_ne!(buf, [0x5au8; 64]);
        assert!(key.open_in_place([7; 12], b"aad", &mut buf, &tag));
        assert_eq!(buf, [0x5au8; 64]);

        let after = bytes_after_drop(key);
        assert!(after.len() >= 240 + 16, "schedule and GHASH key: {} B", after.len());
        assert!(after.iter().all(|&b| b == 0), "key bytes survive the drop");
    }

    /// `aes-gcm` clones its GHASH state on every seal and open; with its
    /// `zeroize` feature each clone is volatile-wiped as it drops, 6-12 ns per
    /// packet. The feature must stay off in this workspace: the key is wiped
    /// once by `aead_portable::Key` instead (test above).
    ///
    /// `needs_drop` cannot tell: `aes` and `polyval` always have a `Drop` impl
    /// and only its body depends on the feature. `ZeroizeOnDrop` is implemented
    /// exactly when the feature is on, so that is what is probed (an inherent
    /// associated const shadows the blanket trait one when its bound holds).
    #[test]
    fn portable_aead_pays_no_wipe_per_packet() {
        use aes_gcm::aead::consts::U12;
        struct Probe<T>(std::marker::PhantomData<T>);
        trait Fallback {
            const WIPES_ON_DROP: bool = false;
        }
        impl<T> Fallback for Probe<T> {}
        #[allow(dead_code)]
        impl<T: zeroize::ZeroizeOnDrop> Probe<T> {
            const WIPES_ON_DROP: bool = true;
        }
        // The probe itself works: `Zeroizing` is `ZeroizeOnDrop`, `u8` is not.
        let (yes, no, aes_gcm_wipes) = (
            <Probe<Zeroizing<[u8; 4]>>>::WIPES_ON_DROP,
            <Probe<u8>>::WIPES_ON_DROP,
            <Probe<aes_gcm::AesGcm<aes_gcm::aes::Aes256Enc, U12>>>::WIPES_ON_DROP,
        );
        assert!(yes && !no, "probe broken: {yes} {no}");
        assert!(
            !aes_gcm_wipes,
            "aes-gcm is built with `zeroize`: the per-packet GHASH wipe is back"
        );
    }

    /// `ring` never wipes its keys; the x86_64 wrapper does it on drop.
    #[cfg(all(feature = "fast-aead", target_arch = "x86_64"))]
    #[test]
    fn ring_aead_key_is_wiped_on_drop() {
        let (k1, _) = test_keys();
        let key = aead_ring::Key::new(&k1);
        let mut buf = [0x5au8; 64];
        let tag = key.seal_in_place([7; 12], b"aad", &mut buf);
        assert_ne!(buf, [0x5au8; 64]);
        assert!(key.open_in_place([7; 12], b"aad", &mut buf, &tag));
        assert_eq!(buf, [0x5au8; 64]);

        let after = bytes_after_drop(key);
        assert!(after.len() >= 240 + 16, "schedule and GHASH key: {} B", after.len());
        assert!(after.iter().all(|&b| b == 0), "ring key bytes survive the drop");
    }

    /// Dropping the last `SessionCrypto` clone leaves no key material in the
    /// shared block: both hello keys and both AEAD keys are zero. With
    /// aws-lc-rs the block also holds one pointer per direction to the AWS-LC
    /// context (cleansed by AWS-LC when freed); that pointer is not a secret
    /// and is the only part not checked here.
    #[test]
    fn session_keys_are_wiped_when_the_last_clone_drops() {
        use std::mem::{offset_of, size_of};
        let (k1, k2) = test_keys();
        let c = SessionCrypto::from_keys(k1, k2);
        assert_ne!(c.keys.tx_hello, [0u8; 32]);
        assert_ne!(c.keys.rx_hello, [0u8; 32]);
        let clone = c.clone();
        drop(clone);
        let keys = std::sync::Arc::try_unwrap(c.keys).ok().expect("last clone");

        let mut slot = std::mem::MaybeUninit::new(keys);
        let base = slot.as_ptr().cast::<u8>();
        // SAFETY: `slot` holds a valid `SessionKeys`, dropped exactly once.
        unsafe { std::ptr::drop_in_place(slot.as_mut_ptr()) };
        // SAFETY (each call): the range lies inside `slot`, which still owns
        // the storage, and the drop above wrote every byte of that range.
        let range = |off: usize, len: usize| unsafe {
            assert!(off + len <= size_of::<SessionKeys>());
            std::slice::from_raw_parts(base.add(off), len).to_vec()
        };
        let zero = |name: &str, off: usize, len: usize| {
            assert!(range(off, len).iter().all(|&b| b == 0), "{name} survives the drop");
        };
        zero("tx_hello", offset_of!(SessionKeys, tx_hello), 32);
        zero("rx_hello", offset_of!(SessionKeys, rx_hello), 32);
        for (name, off) in [
            ("tx", offset_of!(SessionKeys, tx)),
            ("rx", offset_of!(SessionKeys, rx)),
        ] {
            #[cfg(all(
                feature = "fast-aead",
                target_arch = "aarch64",
                any(target_os = "linux", target_os = "macos")
            ))]
            zero(
                name,
                off + offset_of!(aead_aws_lc::Key, small),
                size_of::<aead_portable::Key>(),
            );
            #[cfg(not(all(
                feature = "fast-aead",
                target_arch = "aarch64",
                any(target_os = "linux", target_os = "macos")
            )))]
            zero(name, off, size_of::<aead::Key>());
        }
    }
}
