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
//! # AEAD
//!
//! The per-packet AES-256-GCM is this crate's own single-pass implementation
//! in Rust (`core::arch` intrinsics: ARMv8 AES + PMULL on aarch64, AES-NI or
//! VAES with (V)PCLMULQDQ on x86_64), chosen once per process by run-time CPU
//! detection and a known-answer self-test, with RustCrypto `aes-gcm` as the
//! portable fallback. Every kernel produces the bytes RustCrypto produces.
//! See the `aead` module for the kernels and for the `WAVEY_RT_AEAD`
//! override; [`aead_kernel`] names the one in use.
//!
//! No C and no assembly is compiled into this crate or any of its
//! dependencies; BLAKE3 is in-tree.
//!
//! # Handshake primitives
//!
//! - **ML-KEM-768** (FIPS 203): `libcrux-ml-kem`, formally verified, with AVX2
//!   (x86_64) and NEON (aarch64) code selected at run time. Key generation and
//!   encapsulation randomness comes straight from the OS CSPRNG.
//! - **X25519**: `x25519-dalek`.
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

mod aead;
mod blake3;
mod wipe;

use wipe::wipe;

/// AES-256-GCM authentication tag size in bytes.
pub const AEAD_TAG_LEN: usize = 16;

/// The AES-256-GCM implementation compiled into this build: this crate's own
/// Rust kernels with RustCrypto `aes-gcm` as the portable fallback. Which
/// kernel runs is decided at run time: see [`aead_kernel`].
pub const AEAD_BACKEND: &str = "wavey-rt-gcm";

/// Name of the AES-256-GCM kernel this process uses: on x86_64
/// `"vaes-vpclmulqdq-avx512"` (AMD Zen 5),
/// `"vaes-vpclmulqdq-avx2"` (AMD Zen 3, Intel Ice Lake and later),
/// `"vaes-avx2"`, `"aesni-avx"` or `"aesni"`, on aarch64 `"neon-aes"`, or
/// `"portable"` (RustCrypto `aes-gcm`) where none of those is supported by
/// the CPU or passes its self-test.
///
/// The choice is made once, on first use, and can be forced with the
/// environment variable `WAVEY_RT_AEAD=<name>` (ignored if the CPU cannot run
/// that kernel or the kernel fails its self-test). Only behind that variable:
/// `"neon-aes-eor3"`, which is `"neon-aes"` with the three-way XOR of
/// FEAT_SHA3, and `"vaes-vpclmulqdq-avx512"` on the other processors that can
/// run it (AMD Zen 4, Intel Ice Lake and later), where it has not been measured.
pub fn aead_kernel() -> &'static str {
    aead::selected().name()
}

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

/// The program's key-derivation contexts, one per use (computed at compile time).
const SESSION_KEY: blake3::DeriveKey = blake3::DeriveKey::new("wavey-rt v1 aes256 session key");
const HYBRID_KEY: blake3::DeriveKey = blake3::DeriveKey::new("wavey-rt v1 x25519+mlkem768 aes256");
const HELLO_KEY: blake3::DeriveKey = blake3::DeriveKey::new("wavey-rt v1 hello confirmation");
const TRANSCRIPT: blake3::DeriveKey =
    blake3::DeriveKey::new("wavey-rt v1 ml-dsa-65 handshake transcript");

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
        // family || address || port || client key || bucket: one block of input.
        let mut message = [0u8; 1 + 16 + 2 + 32 + 8];
        let mut len = 0;
        let mut put = |bytes: &[u8]| {
            message[len..len + bytes.len()].copy_from_slice(bytes);
            len += bytes.len();
        };
        match peer {
            SocketAddr::V4(v4) => {
                put(&[4]);
                put(&v4.ip().octets());
            }
            SocketAddr::V6(v6) => {
                put(&[6]);
                put(&v6.ip().octets());
            }
        }
        put(&peer.port().to_be_bytes());
        put(client_pubkey);
        put(&bucket.to_be_bytes());
        blake3::keyed_hash(&self.secret, &message[..len])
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

/// X25519 on `x25519-dalek` (pure Rust).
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

        let mut h = SESSION_KEY.hasher();
        h.update(&shared[..]);
        if let Some(p) = psk {
            h.update(p);
        }
        let mut out = [0u8; 64];
        h.finalize_into(&mut out);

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
    let mut h = HYBRID_KEY.hasher();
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
    h.finalize_into(&mut out);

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
/// When the last clone drops, every byte of that allocation is zero before it
/// goes back to the allocator: the AES key schedules, the GHASH keys, the two
/// hello keys, and the padding between and before them. Nothing is wiped per
/// packet.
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
        // The AEAD keys wipe themselves right after this.
        wipe(&mut self.tx_hello);
        wipe(&mut self.rx_hello);
    }
}

impl SessionKeys {
    /// Builds the keys inside the allocation they stay in.
    ///
    /// `Arc::new(SessionKeys { .. })` would build them on the stack and copy
    /// the whole block into the heap: that leaves a second set of keys on the
    /// stack, and it takes along the stale stack bytes in the block's padding
    /// (there are 16 bytes of it between the reference counts and a 32-byte
    /// aligned key table), which no destructor can reach. So the block starts
    /// as zeroes and each field is written in place.
    ///
    /// Panics if this CPU does not support `kernel`.
    fn build(kernel: aead::Kernel, tx: &[u8; 32], rx: &[u8; 32]) -> std::sync::Arc<Self> {
        use std::mem::MaybeUninit;
        let mut keys = std::sync::Arc::<Self>::new_zeroed();
        let slot = std::sync::Arc::get_mut(&mut keys).expect("not shared yet");
        let p = slot.as_mut_ptr();
        // SAFETY: `p` points to the allocation's zeroed, exclusively borrowed
        // `SessionKeys`; the projections are to four disjoint fields of it.
        // `MaybeUninit<aead::Key>` has the layout of `aead::Key` and admits
        // any bytes; all zeroes is a valid `[u8; 32]`.
        let (tx_slot, rx_slot, tx_hello, rx_hello) = unsafe {
            (
                &mut *(&raw mut (*p).tx).cast::<MaybeUninit<aead::Key>>(),
                &mut *(&raw mut (*p).rx).cast::<MaybeUninit<aead::Key>>(),
                &mut (*p).tx_hello,
                &mut (*p).rx_hello,
            )
        };
        // Bind both configured directions to a distinct handshake context.
        let mut both = [0u8; 64];
        for (a, b, hello) in [(tx, rx, tx_hello), (rx, tx, rx_hello)] {
            both[..32].copy_from_slice(a);
            both[32..].copy_from_slice(b);
            *hello = HELLO_KEY.derive(&both);
        }
        wipe(&mut both);
        let built =
            aead::Key::init(tx_slot, kernel, tx) && aead::Key::init(rx_slot, kernel, rx);
        assert!(built, "the CPU does not support the AEAD kernel {}", kernel.name());
        // SAFETY: all four fields are initialised: both `init`s returned
        // `true`, and the hello keys are plain bytes.
        unsafe { keys.assume_init() }
    }
}

impl std::fmt::Debug for SessionCrypto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionCrypto(AES-256-GCM, <redacted>)")
    }
}

impl SessionCrypto {
    pub fn from_keys(mut tx_key: [u8; 32], mut rx_key: [u8; 32]) -> Self {
        let keys = SessionKeys::build(aead::selected(), &tx_key, &rx_key);
        tx_key.zeroize();
        rx_key.zeroize();
        Self { keys }
    }

    /// Authenticate the canonical hello bytes (confirmation field zeroed).
    pub fn sign_hello(&self, message: &[u8]) -> [u8; 32] {
        blake3::keyed_hash(&self.keys.tx_hello, message)
    }

    pub fn verify_hello(&self, message: &[u8], tag: &[u8; 32]) -> bool {
        let mut expected = blake3::keyed_hash(&self.keys.rx_hello, message);
        let ok = constant_time_eq(&expected, tag);
        expected.zeroize();
        ok
    }

    #[inline]
    fn make_nonce(conn_id: u32, seq: u32, pkt_type: u8, aad: &[u8]) -> [u8; 12] {
        let mut n = [0u8; 12];
        n[0..4].copy_from_slice(&conn_id.to_be_bytes());
        n[4..8].copy_from_slice(&seq.to_be_bytes());
        n[8] = pkt_type;
        // n[9], the key epoch, is always 0.
        // Each authenticated media path has a separate nonce space.
        n[10] = aad.get(1).copied().unwrap_or(0);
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
        let nonce_bytes = Self::make_nonce(conn_id, seq, pkt_type, aad);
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
        let nonce_bytes = Self::make_nonce(conn_id, seq, pkt_type, aad);
        self.keys.tx.seal_in_place(nonce_bytes, aad, payload)
    }

    /// Decrypts `cipher` directly into `out` in a single pass (zero intermediate
    /// `copy_from_slice`) and authenticates `aad` and `tag`.
    ///
    /// Returns `false` if authentication fails. `out` is then all zeroes: it
    /// never holds the unauthenticated plaintext, and it does not keep what
    /// it held before the call either (decryption is one pass, so the output
    /// is written before the tag is known and taken back if the tag is
    /// wrong). `cipher`, the datagram, is never modified.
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
        let nonce_bytes = Self::make_nonce(conn_id, seq, pkt_type, aad);
        self.keys.rx.open(nonce_bytes, aad, cipher, out, tag)
    }

    /// Hints the CPU to load the key that opens the peer's packets.
    #[inline]
    pub(crate) fn prefetch_rx(&self) {
        Self::prefetch_key(&self.keys.rx);
    }

    /// Hints the CPU to load the key that seals this side's packets.
    #[inline]
    pub(crate) fn prefetch_tx(&self) {
        Self::prefetch_key(&self.keys.tx);
    }

    #[inline]
    fn prefetch_key(key: &aead::Key) {
        const LINES: usize = std::mem::size_of::<aead::Key>().div_ceil(64);
        let first = std::ptr::from_ref(key).cast::<[u8; 64]>();
        for line in 0..LINES {
            crate::session::prefetch(first.wrapping_add(line));
        }
    }

    /// Decrypts and authenticates `payload` in place against `aad` and `tag`.
    ///
    /// Returns `false` if authentication fails; `payload` is then the
    /// ciphertext exactly as it was passed in, never unauthenticated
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
        let nonce_bytes = Self::make_nonce(conn_id, seq, pkt_type, aad);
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
    let mut h = TRANSCRIPT.hasher();
    h.update(client_x25519);
    h.update(client_mlkem_ek);
    h.update(server_x25519);
    h.update(mlkem_ct);
    let mut out = [0u8; 64];
    h.finalize_into(&mut out);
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

    /// What a cookie is the MAC of, spelled out: family, address, port, client
    /// key, minute bucket.
    #[test]
    fn cookie_covers_address_port_key_and_bucket() {
        let (secret, client, bucket) = ([0x31u8; 32], [0x7Cu8; 32], 0x0102_0304_0506_0708u64);
        let cases = [
            ("198.51.100.7:9000", hex("04c63364072328")),
            ("[2001:db8::a1]:65535", hex("0620010db80000000000000000000000a1ffff")),
        ];
        for (peer, mut message) in cases {
            message.extend_from_slice(&client);
            message.extend_from_slice(&hex("0102030405060708"));
            let cookie =
                CookieKey::from_bytes(secret).compute(peer.parse().unwrap(), &client, bucket);
            assert_eq!(cookie, blake3::keyed_hash(&secret, &message), "{peer}");
        }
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
        let ek_h = blake3::hash(&ek_bytes);
        let ct_h = blake3::hash(&ct_bytes);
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
            blake3::hash(&prod_ek).to_vec(),
            hex("fa88246c20b3b266f6dd762098c644f8758af78f1214964c87e50ac969082eb3")
        );
        assert_eq!(
            blake3::hash(&prod_ct).to_vec(),
            hex("7009ed573696212c03f7a1dc25d2ed804b0579ea8c478fa25420ec162f794f20")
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
        let mut state = blake3::hash(b"x25519 cross-check");
        let mut next = move || {
            state = blake3::hash(&state);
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
            let mut h = SESSION_KEY.hasher();
            h.update(&shared[..]);
            if let Some(p) = psk {
                h.update(p);
            }
            let mut out = [0u8; 64];
            h.finalize_into(&mut out);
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
        let d_sig_h = blake3::hash(&d_sig);
        let cert_sig_h = blake3::hash(&cert.sig);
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
        assert_eq!(AEAD_BACKEND, "wavey-rt-gcm");
        let kernel = aead::Kernel::from_name(aead_kernel()).expect("a known kernel");
        assert_eq!(kernel, aead::selected());
        assert!(kernel.is_supported());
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
        for kernel in [aead::selected(), aead::Kernel::Portable] {
            check!(aead::Key::with_kernel(kernel, &key).unwrap());
        }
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
        let reference = aead::Key::with_kernel(aead::Kernel::Portable, &k1).unwrap();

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
            h.finalize().to_vec(),
            hex("1a4668d183598222153045a9dbda96d3b08d666b257f3b226e6ddd632a843c92")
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
        // The RustCrypto key carries the encryption schedule only.
        type Portable = aes_gcm::AesGcm<aes_gcm::aes::Aes256Enc, aes_gcm::aead::consts::U12>;
        assert!(
            size_of::<Portable>() < size_of::<aes_gcm::Aes256Gcm>(),
            "{} vs {}",
            size_of::<Portable>(),
            size_of::<aes_gcm::Aes256Gcm>()
        );
        // The client's transient handshake state: X25519 key, cached ek, ML-KEM dk.
        assert!(size_of::<HybridKeypair>() <= 32 + 32 + MLKEM768_EK_LEN + 2400 + 16);
    }

    // ------------------------------------------------------------------
    // Key wipe: once per session, never per packet
    // ------------------------------------------------------------------

    /// `aes-gcm` clones its GHASH state on every seal and open; with its
    /// `zeroize` feature each clone is volatile-wiped as it drops, for every
    /// packet. The feature must stay off in this workspace: the key is wiped
    /// once by `aead::Key` instead (`key_material_is_wiped_on_drop`).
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

    /// Dropping the last `SessionCrypto` clone leaves no key material in the
    /// shared block, on any kernel: every byte of it is zero, from the first
    /// one after the reference counts to the last, padding included.
    ///
    /// A `Weak` keeps the block allocated after the keys in it have been
    /// dropped, so it can be read. (`tests/key_wipe.rs` checks the same of the
    /// process's own kernel, from the allocator's side.)
    #[test]
    fn session_keys_are_wiped_when_the_last_clone_drops() {
        use std::mem::{align_of, size_of};
        let (k1, k2) = test_keys();
        for &kernel in aead::Kernel::ALL.iter().filter(|k| k.is_supported()) {
            let name = kernel.name();
            let c = SessionCrypto { keys: SessionKeys::build(kernel, &k1, &k2) };
            assert_eq!((c.keys.tx.kernel(), c.keys.rx.kernel()), (kernel, kernel));
            let block = std::sync::Arc::downgrade(&c.keys);

            // `Arc` lays its block out in C order: two counts, padding up to
            // the value's alignment, the value.
            let counts = 2 * size_of::<usize>();
            let value_at = counts.next_multiple_of(align_of::<SessionKeys>());
            let base = block.as_ptr().cast::<u8>().wrapping_sub(value_at);
            // SAFETY: the counts are there (or this assertion fails): the block
            // is allocated as long as `block` lives. Nothing else uses it now.
            let refs = unsafe { base.cast::<[usize; 2]>().read_volatile() };
            assert_eq!(refs, [1, 2], "one strong reference, one weak and the implicit one");
            let read = || {
                // SAFETY: as above; the block was allocated zeroed, so all of
                // its bytes may be read, padding too. Volatile: as they are.
                let at = |i: usize| unsafe { base.add(i).read_volatile() };
                (counts..value_at + size_of::<SessionKeys>()).map(at).collect::<Vec<u8>>()
            };

            let live = read();
            assert!(live[..value_at - counts].iter().all(|&b| b == 0), "{name}: stale padding");
            let material = live.iter().filter(|&&b| b != 0).count();
            assert!(material > 2 * (240 + 16 + 32) * 9 / 10, "{name}: {material} B of keys");

            let clone = c.clone();
            drop(c);
            assert_eq!(read(), live, "{name}: a clone still holds the keys");
            drop(clone);
            let left = read().iter().filter(|&&b| b != 0).count();
            assert_eq!(left, 0, "{name}: bytes that survive the drop");
        }
    }
}
