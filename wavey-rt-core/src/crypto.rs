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
//! Everything here is code of our own, and **none of it has been audited** by anybody
//! outside: `docs/crypto-dependencies.md` in the repository says what it was tested
//! against. There is no C, no assembly and no crate from outside in it.
//!
//! # AEAD
//!
//! The per-packet AES-256-GCM is the `aes-gcm-simd` crate: single-pass kernels written
//! with `core::arch` intrinsics (ARMv8 AES + PMULL on aarch64, AES-NI or VAES with
//! (V)PCLMULQDQ on x86_64), bitsliced ones with SSSE3 or AVX2 for x86_64 without AES
//! instructions, and a portable one, all in constant time, chosen once per process by
//! run-time CPU detection and a known-answer self-test. Every kernel produces the same
//! bytes. The environment variable `WAVEY_RT_AEAD` overrides the choice; [`aead_kernel`]
//! names the one in use.
//!
//! # Handshake primitives
//!
//! - **ML-KEM-768** (FIPS 203): `ml-kem-simd`, with AVX2, AVX-512 (x86_64) and NEON
//!   (aarch64) code selected at run time. A client's key is kept expanded, so that
//!   answering does not make its matrix again.
//! - **X25519** (RFC 7748): `x25519-simd`, with AVX2 and AVX-512 IFMA.
//! - **BLAKE3**: `blake3-simd`, with SSE4.1, AVX2, AVX-512 and NEON code and a kernel in
//!   general registers, selected at run time.
//!
//! Randomness comes straight from the operating system. The bytes on the wire are those
//! of the implementations before (`fips203`, `libcrux-ml-kem`, `x25519-dalek`, RustCrypto
//! `aes-gcm`) and of the Blood port: `tools/crypto-check` compares them.
//!
//! # What is left of a secret
//!
//! Keys are wiped when they are dropped, and what a handshake has put on the stack and in
//! registers before it returns. **That holds for optimised builds.** An unoptimised one
//! needs many times as much of the stack as is wiped. Cargo takes profiles only from the
//! workspace that is built, so a program that runs debug builds with keys that matter
//! needs this in its own `Cargo.toml`:
//!
//! ```toml
//! [profile.dev.package.wavey-rt-core]
//! opt-level = 2
//! [profile.dev.package.secret-bytes]
//! opt-level = 3
//! [profile.dev.package.keccak-simd]
//! opt-level = 3
//! [profile.dev.package.ml-kem-simd]
//! opt-level = 3
//! [profile.dev.package.x25519-simd]
//! opt-level = 3
//! [profile.dev.package.aes-gcm-simd]
//! opt-level = 3
//! [profile.dev.package.blake3-simd]
//! opt-level = 3
//! ```

use aes_gcm_simd::{Aes256Gcm, Kernel};
use blake3_simd::{keyed_hash, DeriveKey};
use ml_kem_simd::{DecapsulationKey, EncapsulationKey};
use secret_bytes::{wipe, wipe_registers, with_clean_stack, Mask, Secret};
use std::net::SocketAddr;
use x25519_simd::SecretKey;

mod aead;
#[cfg(test)]
#[path = "../tests/support/crypto_cases.rs"]
mod cases;
mod random;

/// AES-256-GCM authentication tag size in bytes.
pub const AEAD_TAG_LEN: usize = 16;

/// The AES-256-GCM implementation compiled into this build: our own, in Rust. Which
/// kernel of it runs is decided at run time: see [`aead_kernel`].
pub const AEAD_BACKEND: &str = "wavey-rt-gcm";

/// Name of the AES-256-GCM kernel this process uses: on x86_64
/// `"vaes-vpclmulqdq-avx512"` (AMD Zen 5),
/// `"vaes-vpclmulqdq-avx2"` (AMD Zen 3, Intel Ice Lake and later),
/// `"vaes-avx2"`, `"aesni-avx"` or `"aesni"`, and without AES instructions
/// `"bitsliced-avx2-pclmulqdq"`, `"bitsliced-avx2"`, `"bitsliced-ssse3-pclmulqdq"` or
/// `"bitsliced-ssse3"`; on aarch64 `"neon-aes"`; or `"portable"` where none of
/// those is supported by the CPU or passes its self-test.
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

/// The program's key-derivation contexts, one per use (computed at compile time).
const SESSION_KEY: DeriveKey = DeriveKey::new("wavey-rt v1 aes256 session key");
const HYBRID_KEY: DeriveKey = DeriveKey::new("wavey-rt v1 x25519+mlkem768 aes256");
const HELLO_KEY: DeriveKey = DeriveKey::new("wavey-rt v1 hello confirmation");
const TRANSCRIPT: DeriveKey = DeriveKey::new("wavey-rt v1 ml-dsa-65 handshake transcript");

/// Stateless retry cookie generator & verifier (shared across `SO_REUSEPORT` shards).
#[derive(Clone)]
pub struct CookieKey {
    secret: [u8; 32],
}

impl Drop for CookieKey {
    fn drop(&mut self) {
        wipe(&mut self.secret);
    }
}

impl std::fmt::Debug for CookieKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CookieKey(<redacted>)")
    }
}

impl CookieKey {
    pub fn random() -> Self {
        Self::random_from(random::fill)
    }

    /// Here and below, where the random bytes come from is an argument, so that a test can
    /// say what is asked for: a key that is made from too few of them looks like any other.
    fn random_from(fill: impl FnOnce(&mut [u8])) -> Self {
        let mut key = Self { secret: [0; 32] };
        fill(&mut key.secret);
        key
    }

    pub const fn from_bytes(secret: [u8; 32]) -> Self {
        Self { secret }
    }

    /// Computes a 32-byte stateless cookie for `(peer, client_pubkey, bucket)`.
    pub fn compute(&self, peer: SocketAddr, client_pubkey: &[u8; 32], bucket: u64) -> [u8; 32] {
        let mut cookie = [0; 32];
        cleanly::<HASHING, _>(|| self.mac(peer, client_pubkey, bucket, &mut cookie));
        cookie
    }

    /// The registers and the stack are for the caller to wipe: see [`HASHING`].
    fn mac(&self, peer: SocketAddr, client_pubkey: &[u8; 32], bucket: u64, out: &mut [u8; 32]) {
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
        keyed_hash(&self.secret, &message[..len], out);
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
        // The cookie that was expected is as good as the one that was sent.
        let answer = cleanly::<HASHING, _>(|| {
            let mut ok = false;
            // Bucket 0 has none before it.
            for bucket in (bucket.saturating_sub(1)..=bucket).rev() {
                let mut expected = Secret::zeroed();
                self.mac(peer, client_pubkey, bucket, &mut expected);
                ok |= constant_time_eq(&expected, cookie);
            }
            whole(ok)
        });
        answer != 0
    }
}

#[inline]
fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    // Whether a tag is right is what the peer learns anyway.
    Mask::equal_bytes(a, b).declassify()
}

/// A `bool` for a register of its own. As a `bool` it may share one with what the
/// comparison left above it, which would then be carried past the wiping.
#[inline(always)]
fn whole(answer: bool) -> u64 {
    std::hint::black_box(u64::from(answer))
}

/// More of the stack than the handshake functions of this file take, in an optimised
/// build, so that it can be overwritten after them: [`cleanly`]. Most of it is the 12 KB
/// of an encapsulation key with its matrix, which is public but in the way: what is secret
/// comes after it, up to 6 KB further down. The crates that they call overwrite what they
/// use themselves. `tests/handshake_residue.rs` finds out whether it is enough.
const HANDSHAKE: usize = 24 * 1024;
/// The same for [`SessionCrypto::from_keys`]. `aes-gcm-simd` and `blake3-simd` overwrite what
/// they use themselves, 1 KB with the kernels that have AES instructions. This is for what
/// lies between them, and for the allocator: glibc's went 1.4 KB down when it counted the
/// processors, which it does once, whoever asks for a block just then. The test counts a little
/// more than that for the allocator. With it, 6 of 32 builds for x86-64 went 3.1 to 3.2 KB down
/// on 26 December 2026, and the others less than 3 KB: Rust 1.92 with `lto = "fat"`, one codegen
/// unit and `-C target-cpu` for processors with AVX2 but without AVX-512 (`oldest-fat-1-v3` in
/// `scripts/x86_64_builds.sh`).
const KEYS: usize = 4 * 1024;
/// The same for a tag or a cookie, and for comparing it with the one that was expected.
///
/// `blake3-simd` overwrites what it takes to calculate it, but not in every build: Rust 1.92
/// for processors with AVX2 or AVX-512 (`-C target-cpu`) puts that into the function that
/// calls the kernel, so that the zeroes lie above the kernel's frame and not over it. What
/// stayed there depended on the key (`oldest-native` and `oldest-no-lto-1-v3` in
/// `scripts/x86_64_builds.sh`, 26 December 2026). After more than 1024 bytes the crate wipes
/// in another way, which holds there too.
const HASHING: usize = 2 * 1024;

/// Runs `f`, then overwrites what it has left on the stack and in the registers. What it
/// returns must be public.
#[inline(always)]
fn cleanly<const N: usize, R>(f: impl FnOnce() -> R) -> R {
    let result = with_clean_stack::<N, _>(f);
    wipe_registers();
    result
}

/// Ephemeral X25519 keypair (classical fallback / unit helper; derives AES-256-GCM keys).
pub struct EphemeralKeypair {
    secret: SecretKey,
    public: [u8; 32],
}

impl std::fmt::Debug for EphemeralKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EphemeralKeypair(<redacted>)")
    }
}

impl EphemeralKeypair {
    pub fn generate() -> Self {
        Self::generate_from(random::fill)
    }

    fn generate_from(fill: impl FnOnce(&mut [u8])) -> Self {
        let mut bytes = Secret::<[u8; 32]>::zeroed();
        fill(&mut bytes[..]);
        // It wipes the stack and the registers.
        let (secret, public) = SecretKey::from_bytes(&bytes);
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
        cleanly::<HANDSHAKE, _>(|| {
            let mut shared = Secret::<[u8; 32]>::zeroed();
            self.secret.shared_secret(peer_public, &mut shared).ok()?;
            let material = [&shared[..], psk.unwrap_or_default()];
            Some(session_of(&SESSION_KEY, &material, is_initiator))
        })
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
///
/// While it waits for that it takes about 10.5 KB of the heap: the ML-KEM key is kept
/// expanded, so that its matrix is not made a second time when the answer comes. A program
/// that opens many thousands of connections at once may notice.
pub struct HybridKeypair {
    x25519_secret: SecretKey,
    x25519_public: [u8; 32],
    /// Expanded, for a server may answer more than once. The encapsulation key, as sent
    /// in every `ClientHello` (re)send, is in it.
    mlkem: DecapsulationKey,
}

impl std::fmt::Debug for HybridKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HybridKeypair(<redacted>)")
    }
}

impl HybridKeypair {
    /// Generates a fresh ephemeral X25519 + ML-KEM-768 keypair.
    pub fn generate() -> Self {
        Self::generate_from(random::fill)
    }

    fn generate_from(fill: impl FnOnce(&mut [u8])) -> Self {
        // The X25519 secret, and the seed `d || z` of the ML-KEM key.
        let mut bytes = Secret::<[u8; 32 + 64]>::zeroed();
        fill(&mut bytes[..]);
        Self::from_random(&bytes)
    }

    fn from_random(bytes: &[u8; 32 + 64]) -> Self {
        let (x25519, seed) = split(bytes);
        let (x25519_secret, x25519_public) = SecretKey::from_bytes(x25519);
        let mlkem = DecapsulationKey::from_seed(seed);
        // `ml-kem-simd` wipes the stack but not the registers.
        wipe_registers();
        Self {
            x25519_secret,
            x25519_public,
            mlkem,
        }
    }

    #[inline]
    pub fn x25519_public_bytes(&self) -> [u8; 32] {
        self.x25519_public
    }

    #[inline]
    pub fn mlkem_ek_bytes(&self) -> [u8; MLKEM768_EK_LEN] {
        *self.mlkem.encapsulation_key()
    }

    /// Client-side completion of the 1-RTT hybrid X25519 + ML-KEM-768 handshake.
    /// Returns `None` on invalid ciphertext or low-order `server_x25519` (RFC 7748 §6.1).
    pub fn decapsulate(
        &self,
        server_x25519: &[u8; 32],
        mlkem_ct: &[u8; MLKEM768_CT_LEN],
        psk: Option<&[u8]>,
    ) -> Option<SessionCrypto> {
        cleanly::<HANDSHAKE, _>(|| {
            let mut x_ss = Secret::<[u8; 32]>::zeroed();
            let mut pq_ss = Secret::<[u8; 32]>::zeroed();
            self.x25519_secret
                .shared_secret(server_x25519, &mut x_ss)
                .ok()?;
            self.mlkem.decapsulate(mlkem_ct, &mut pq_ss);
            Some(derive_hybrid_aes256(
                &x_ss,
                &pq_ss,
                &self.x25519_public,
                server_x25519,
                self.mlkem.encapsulation_key(),
                mlkem_ct,
                psk,
                true,
            ))
        })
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
    encapsulate_from(random::fill, client_x25519, client_mlkem_ek, psk)
}

fn encapsulate_from(
    fill: impl FnOnce(&mut [u8]),
    client_x25519: &[u8; 32],
    client_mlkem_ek: &[u8; MLKEM768_EK_LEN],
    psk: Option<&[u8]>,
) -> Option<([u8; 32], [u8; MLKEM768_CT_LEN], SessionCrypto)> {
    // FIPS 203 modulus check first: an invalid key costs no entropy and no
    // scalar multiplication.
    let ek = EncapsulationKey::new(client_mlkem_ek).ok()?;
    // The X25519 secret, and the message `m` of the encapsulation.
    let mut bytes = Secret::<[u8; 32 + 32]>::zeroed();
    fill(&mut bytes[..]);
    encapsulate_with(&ek, client_x25519, psk, &bytes)
}

fn encapsulate_with(
    client_mlkem_ek: &EncapsulationKey,
    client_x25519: &[u8; 32],
    psk: Option<&[u8]>,
    random: &[u8; 32 + 32],
) -> Option<([u8; 32], [u8; MLKEM768_CT_LEN], SessionCrypto)> {
    let (x25519_secret, m) = split(random);
    let (mut server_x25519, mut mlkem_ct) = ([0u8; 32], [0u8; MLKEM768_CT_LEN]);
    let crypto = cleanly::<HANDSHAKE, _>(|| {
        let mut x_ss = Secret::<[u8; 32]>::zeroed();
        let mut pq_ss = Secret::<[u8; 32]>::zeroed();
        // First what can fail. The key is used once: no need of a `SecretKey`, which
        // would be on the heap.
        x25519_simd::shared_secret(x25519_secret, client_x25519, &mut x_ss).ok()?;
        x25519_simd::public_key(x25519_secret, &mut server_x25519);
        // The function that takes `m` is not in the interface that `ml-kem-simd`
        // documents, because `m` must be random: whoever knows it knows the shared secret.
        // Here it is, from the caller above, and the tests below find out if it is not.
        // The documented one would ask the system a second time.
        ml_kem_simd::internal::encapsulate(client_mlkem_ek, m, &mut mlkem_ct, &mut pq_ss);
        Some(derive_hybrid_aes256(
            &x_ss,
            &pq_ss,
            client_x25519,
            &server_x25519,
            client_mlkem_ek.as_bytes(),
            &mlkem_ct,
            psk,
            false,
        ))
    })?;
    Some((server_x25519, mlkem_ct, crypto))
}

/// The first 32 bytes, and the rest.
fn split<const N: usize, const REST: usize>(bytes: &[u8; N]) -> (&[u8; 32], &[u8; REST]) {
    const { assert!(N == 32 + REST) }
    let (Some(first), Some(rest)) = (bytes.first_chunk(), bytes.last_chunk()) else {
        unreachable!("checked when compiled")
    };
    (first, rest)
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
    let material: [&[u8]; 7] = [
        x25519_ss,
        mlkem_ss,
        client_x25519,
        server_x25519,
        client_mlkem_ek,
        mlkem_ct,
        psk.unwrap_or_default(),
    ];
    session_of(&HYBRID_KEY, &material, is_initiator)
}

/// The session whose two keys, first the initiator's to send with, are the output of the
/// key derivation.
fn session_of(context: &DeriveKey, material: &[&[u8]], is_initiator: bool) -> SessionCrypto {
    let mut out = Secret::<[u8; 64]>::zeroed();
    context.derive_parts(material, &mut out[..]);
    let (initiator, responder) = split(&out);
    let (tx, rx) = if is_initiator {
        (initiator, responder)
    } else {
        (responder, initiator)
    };
    SessionCrypto {
        keys: SessionKeys::build(aead::selected(), tx, rx),
    }
}

/// Cached AES-256-GCM cipher schedules for one established session.
///
/// One pointer wide: the key material lives in a single shared, immutable
/// allocation, so a `SessionConfig` or `Session` carries 8 bytes of crypto
/// state instead of 4.4 KB, cloning is a reference-count increment, and the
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
///
/// Each hello key fills the half cache line after a cipher key, so that the tables of both
/// ciphers start at a cache line: none of it has to be read, and none of the vectors in it
/// lies, across two lines more than it must.
#[repr(C, align(64))]
struct SessionKeys {
    tx: Aes256Gcm,
    tx_hello: [u8; 32],
    rx: Aes256Gcm,
    rx_hello: [u8; 32],
}
const _: () = assert!(std::mem::offset_of!(SessionKeys, rx) % 64 == 0);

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
    fn build(kernel: Kernel, tx: &[u8; 32], rx: &[u8; 32]) -> std::sync::Arc<Self> {
        use std::mem::MaybeUninit;
        let mut keys = std::sync::Arc::<Self>::new_zeroed();
        let slot = std::sync::Arc::get_mut(&mut keys).expect("not shared yet");
        let p = slot.as_mut_ptr();
        // SAFETY: `p` points to the allocation's zeroed, exclusively borrowed
        // `SessionKeys`; the projections are to four disjoint fields of it.
        // `MaybeUninit<Aes256Gcm>` has the layout of `Aes256Gcm` and admits
        // any bytes; all zeroes is a valid `[u8; 32]`.
        let (tx_slot, rx_slot, tx_hello, rx_hello) = unsafe {
            (
                &mut *(&raw mut (*p).tx).cast::<MaybeUninit<Aes256Gcm>>(),
                &mut *(&raw mut (*p).rx).cast::<MaybeUninit<Aes256Gcm>>(),
                &mut (*p).tx_hello,
                &mut (*p).rx_hello,
            )
        };
        // Bind both configured directions to a distinct handshake context.
        let mut both = Secret::<[u8; 96]>::zeroed();
        both[..32].copy_from_slice(tx);
        both[32..64].copy_from_slice(rx);
        both[64..].copy_from_slice(tx);
        let of = |at: usize| both[at..].first_chunk().expect("64 bytes from here");
        HELLO_KEY.derive_two([of(0), of(32)], [tx_hello, rx_hello]);
        let built = Aes256Gcm::new_in(tx_slot, kernel, tx).is_some()
            && Aes256Gcm::new_in(rx_slot, kernel, rx).is_some();
        assert!(built, "the CPU does not support the AEAD kernel {kernel}");
        // SAFETY: all four fields are initialised: `new_in` has made both keys, and
        // the hello keys are plain bytes. The keys stay where they are, in the `Arc`,
        // until it drops them.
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
        let kernel = aead::selected();
        let keys = with_clean_stack::<KEYS, _>(|| SessionKeys::build(kernel, &tx_key, &rx_key));
        wipe(&mut tx_key);
        wipe(&mut rx_key);
        wipe_registers();
        Self { keys }
    }

    /// Authenticate the canonical hello bytes (confirmation field zeroed).
    pub fn sign_hello(&self, message: &[u8]) -> [u8; 32] {
        let mut tag = [0; 32];
        cleanly::<HASHING, _>(|| keyed_hash(&self.keys.tx_hello, message, &mut tag));
        tag
    }

    pub fn verify_hello(&self, message: &[u8], tag: &[u8; 32]) -> bool {
        // Whoever sees the tag that was expected can send it.
        let answer = cleanly::<HASHING, _>(|| {
            let mut expected = Secret::zeroed();
            keyed_hash(&self.keys.rx_hello, message, &mut expected);
            whole(constant_time_eq(&expected, tag))
        });
        answer != 0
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
        let opened = self.keys.rx.open(nonce_bytes, aad, cipher, out, tag);
        opened.is_ok()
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

    /// The tables of the vector kernels come first in a key; what says which kernel it is
    /// comes last. Between the two is room for the tables of the kernels without AES
    /// instructions, which nobody waits for.
    #[inline]
    fn prefetch_key(key: &Aes256Gcm) {
        const TABLES: usize = if cfg!(target_arch = "aarch64") {
            752
        } else {
            640
        };
        let key = std::ptr::from_ref(key).cast::<u8>();
        // First: until the kernel is known, nothing of the tables is used.
        crate::session::prefetch(key.wrapping_add(size_of::<Aes256Gcm>() - 1));
        for line in 0..TABLES.div_ceil(64) {
            crate::session::prefetch(key.wrapping_add(64 * line));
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
        let opened = self.keys.rx.open_in_place(nonce_bytes, aad, payload, tag);
        opened.is_ok()
    }
}

/// Digest of everything both ends sent in the hybrid handshake (BLAKE3 with a
/// context of its own): what a long-term identity key signs to prove which server
/// the client is talking to. The handshake of `wavey-rt-mio` does not use it;
/// `wavey-rt-identity`, a crate of its own, signs it with ML-DSA-65.
pub fn handshake_transcript(
    client_x25519: &[u8; 32],
    client_mlkem_ek: &[u8; MLKEM768_EK_LEN],
    server_x25519: &[u8; 32],
    mlkem_ct: &[u8; MLKEM768_CT_LEN],
) -> [u8; 64] {
    let sent: [&[u8]; 4] = [client_x25519, client_mlkem_ek, server_x25519, mlkem_ct];
    let mut out = [0u8; 64];
    TRANSCRIPT.derive_parts(&sent, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blake3(input: &[u8]) -> [u8; 32] {
        let mut out = [0; 32];
        blake3_simd::hash(input, &mut out);
        out
    }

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

    /// The bytes an identity key signs: recorded from the release before the
    /// signatures moved to `wavey-rt-identity`. The Blood port signs the same.
    #[test]
    fn handshake_transcript_matches_golden() {
        let (mut ek, mut ct) = ([0u8; MLKEM768_EK_LEN], [0u8; MLKEM768_CT_LEN]);
        for (i, b) in ek.iter_mut().enumerate() {
            *b = (i * 7) as u8;
        }
        for (i, b) in ct.iter_mut().enumerate() {
            *b = (i * 11 + 3) as u8;
        }
        let client_x = std::array::from_fn(|i| i as u8);
        let server_x = std::array::from_fn(|i| 0x80 | i as u8);
        assert_eq!(
            handshake_transcript(&client_x, &ek, &server_x, &ct).to_vec(),
            hex(concat!(
                "84b2e10b8af6d13d0ef29800c0556336c4697a88a87c0d0df52aaee5a598fcdb",
                "c302ac4a8dbd03797d3144133ec02a71d9c2630cffdb53b5745b66427a0143ae"
            ))
        );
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
            let mut mac = [0; 32];
            keyed_hash(&secret, &message, &mut mac);
            assert_eq!(cookie, mac, "{peer}");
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

    fn kem_generate(seed: &[u8; 64]) -> ([u8; 1184], [u8; 2400], DecapsulationKey) {
        let key = DecapsulationKey::from_seed(seed);
        let mut dk = [0; 2400];
        key.write_bytes(&mut dk);
        (*key.encapsulation_key(), dk, key)
    }

    fn kem_encapsulate(ek: &[u8; 1184], m: &[u8; 32]) -> ([u8; 1088], [u8; 32]) {
        let (mut ct, mut ss) = ([0; 1088], [0; 32]);
        let ek = EncapsulationKey::new(ek).expect("valid ek");
        ml_kem_simd::internal::encapsulate(&ek, m, &mut ct, &mut ss);
        (ct, ss)
    }

    fn kem_decapsulate(key: &DecapsulationKey, ct: &[u8; 1088]) -> [u8; 32] {
        let mut ss = [0; 32];
        key.decapsulate(ct, &mut ss);
        ss
    }

    fn dh(secret: &[u8; 32], peer: &[u8; 32]) -> Option<[u8; 32]> {
        let mut shared = [0; 32];
        let (kept, public) = SecretKey::from_bytes(secret);
        let with_kept = kept.shared_secret(peer, &mut shared).ok().map(|()| shared);
        let once = x25519_simd::shared_secret(secret, peer, &mut shared);
        assert_eq!(once.ok().map(|()| shared), with_kept);
        assert_eq!(public, x25519_public(secret));
        with_kept
    }

    fn x25519_public(secret: &[u8; 32]) -> [u8; 32] {
        let mut public = [0; 32];
        x25519_simd::public_key(secret, &mut public);
        public
    }

    /// Byte for byte what fips203 0.4, libcrux-ml-kem 0.0.13 and the Blood port
    /// (wavey-rt-blood/core_tests.blood and crypto-and-netsim-epyc7713.txt,
    /// lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md) make of the same d, z and m.
    #[test]
    fn deterministic_mlkem768_kat_matches_blood() {
        let mut seed = [0x42u8; 64];
        seed[32..].fill(0x99);
        let (ek, _, dk) = kem_generate(&seed);
        let (ct, ss) = kem_encapsulate(&ek, &[0x5Au8; 32]);
        assert_eq!(kem_decapsulate(&dk, &ct), ss);
        assert_eq!(
            blake3(&ek).to_vec(),
            hex("fa88246c20b3b266f6dd762098c644f8758af78f1214964c87e50ac969082eb3")
        );
        assert_eq!(
            blake3(&ct).to_vec(),
            hex("7009ed573696212c03f7a1dc25d2ed804b0579ea8c478fa25420ec162f794f20")
        );
        assert_eq!(
            hex("aaf0c3ab6d9f20c9b41099880b2a9430ba0273ef006b2292509683d9572831a9"),
            ss.to_vec()
        );
        assert_eq!(MLKEM768_EK_LEN, ml_kem_simd::ENCAPSULATION_KEY_LEN);
        assert_eq!(MLKEM768_CT_LEN, ml_kem_simd::CIPHERTEXT_LEN);
    }

    /// Keys, ciphertexts, shared secrets and the secrets that corrupted ciphertexts
    /// decapsulate to (FIPS 203, section 6.3: what a tampered `ServerHello` does), ECDH
    /// with awkward secrets and peers, and sealed datagrams of every length, as the
    /// crates from outside had them: `tools/crypto-check` made the constants.
    #[test]
    fn everything_is_what_the_crates_from_outside_computed() {
        assert_eq!(
            cases::ml_kem_768(blake3, kem_generate, kem_encapsulate, kem_decapsulate),
            cases::ML_KEM_768
        );
        assert_eq!(
            cases::x25519(blake3, x25519_public, dh),
            cases::X25519
        );
        for kernel in Kernel::all().filter(|k| k.is_supported()) {
            let ours = cases::aes_256_gcm(blake3, |key, nonce, aad, plain| {
                let mut out = vec![0; plain.len()];
                let key = Aes256Gcm::with_kernel(kernel, key).unwrap();
                let tag = key.seal(nonce, aad, plain, &mut out);
                (out, tag)
            });
            assert_eq!(ours, cases::AES_256_GCM, "{kernel}");
        }
    }

    /// The whole handshake with given randomness, against what x25519-dalek,
    /// libcrux-ml-kem and the `blake3` and `aes-gcm` crates make of it: `ClientHello` and
    /// `ServerHello` keys, both directions' hello tags and a sealed datagram of each.
    /// Old and new builds have to talk to each other, in both roles.
    #[test]
    fn the_handshake_is_what_the_crates_from_outside_computed() {
        let ours = cases::handshake(blake3, |random, psk| {
            let (client_random, rest) = random.split_at(96);
            let client = HybridKeypair::from_random(client_random.try_into().unwrap());
            let (x, ek) = (client.x25519_public_bytes(), client.mlkem_ek_bytes());
            let (server_x, ct, server) = encapsulate_with(
                &EncapsulationKey::new(&ek).unwrap(),
                &x,
                psk,
                rest.try_into().unwrap(),
            )
            .unwrap();
            let client = client.decapsulate(&server_x, &ct, psk).unwrap();
            assert_same_session(&client, &server);
            let mut out = [&x[..], &ek, &server_x, &ct].concat();
            for end in [&client, &server] {
                out.extend(end.sign_hello(b"hello"));
                let mut data = [0x3C; 1200];
                let tag = end.encrypt_in_place(0x0102_0304, 0x0506_0708, 9, &[7; 24], &mut data);
                out.extend(data);
                out.extend(tag);
            }
            out
        });
        assert_eq!(ours, cases::HANDSHAKE);
    }

    /// The bytes that [`known`] gives, none of them zero and no two alike.
    const KNOWN: [u8; 96] = {
        let mut bytes = [0; 96];
        let mut i = 0;
        while i < 96 {
            bytes[i] = i as u8 + 1;
            i += 1;
        }
        bytes
    };

    /// A source of known bytes, once, that says how many were asked for.
    fn known(asked: &mut usize) -> impl FnOnce(&mut [u8]) + '_ {
        |bytes| {
            *asked = bytes.len();
            bytes.copy_from_slice(&KNOWN[..bytes.len()]);
        }
    }

    /// Everything about a key that depends on the random bytes: public keys, and the
    /// ML-KEM key in the form of the standard, which ends with `z`.
    fn all_of(key: &HybridKeypair) -> Vec<u8> {
        let mut dk = [0; 2400];
        key.mlkem.write_bytes(&mut dk);
        let mut shared = [0; 32];
        // Of the X25519 secret, more than its public key does not come out.
        let peer = x25519_public(&[7; 32]);
        key.x25519_secret.shared_secret(&peer, &mut shared).unwrap();
        [&key.x25519_public[..], &shared, &key.mlkem_ek_bytes(), &dk].concat()
    }

    /// All that a key needs is asked for, and all of it goes into the key. Nothing else
    /// would notice if it was less: such a key looks and works like any other, but anybody
    /// who knows of the mistake has the session keys.
    #[test]
    fn all_of_the_random_bytes_are_used() {
        let mut asked = 0;
        let key = HybridKeypair::generate_from(known(&mut asked));
        assert_eq!(asked, 96);
        assert_eq!(all_of(&key), all_of(&HybridKeypair::from_random(&KNOWN)));

        let peer = HybridKeypair::generate();
        let (x, ek) = (peer.x25519_public_bytes(), peer.mlkem_ek_bytes());
        let mut asked = 0;
        let ours = encapsulate_from(known(&mut asked), &x, &ek, None).unwrap();
        assert_eq!(asked, 64);
        let random = KNOWN[..64].try_into().unwrap();
        let ek = EncapsulationKey::new(&ek).unwrap();
        let expected = encapsulate_with(&ek, &x, None, random).unwrap();
        assert_eq!((ours.0, ours.1), (expected.0, expected.1));
        assert_eq!(ours.2.sign_hello(b"m"), expected.2.sign_hello(b"m"));

        let mut asked = 0;
        let key = EphemeralKeypair::generate_from(known(&mut asked));
        assert_eq!(asked, 32);
        assert_eq!(key.public, x25519_public(KNOWN[..32].try_into().unwrap()));

        let mut asked = 0;
        let key = CookieKey::random_from(known(&mut asked));
        assert_eq!(asked, 32);
        assert_eq!(key.secret, KNOWN[..32]);
    }

    /// Whether every 32 bytes of the one differ from those of the other.
    fn differ_everywhere(one: &[u8], other: &[u8]) -> bool {
        let mut parts = one.chunks(32).zip(other.chunks(32));
        one.len() == other.len() && parts.all(|(a, b)| a != b)
    }

    /// The same through the functions that everybody calls, with the system's bytes: two
    /// calls agree in nothing, and what they give is not what zeroes would.
    #[test]
    fn every_part_of_a_new_key_is_new() {
        let zeroes = HybridKeypair::from_random(&[0; 96]);
        let keys = [HybridKeypair::generate(), HybridKeypair::generate()];
        let [a, b, zero] = [&keys[0], &keys[1], &zeroes].map(all_of);
        assert!(differ_everywhere(&a, &b));
        assert!(differ_everywhere(&a, &zero) && differ_everywhere(&b, &zero));

        // The server's answers to one client.
        let (x, ek) = (keys[0].x25519_public_bytes(), keys[0].mlkem_ek_bytes());
        let answers = [(); 2].map(|()| hybrid_encapsulate(&x, &ek, None).unwrap());
        let ek = EncapsulationKey::new(&ek).unwrap();
        let zero = encapsulate_with(&ek, &x, None, &[0; 64]).unwrap();
        let [a, b, zero] = [&answers[0], &answers[1], &zero]
            .map(|(server_x, ct, crypto)| [&server_x[..], ct, &crypto.sign_hello(b"m")].concat());
        assert!(differ_everywhere(&a, &b));
        assert!(differ_everywhere(&a, &zero) && differ_everywhere(&b, &zero));

        let keys = [EphemeralKeypair::generate(), EphemeralKeypair::generate()];
        assert_ne!(keys[0].public, keys[1].public);
        assert!(keys.iter().all(|k| k.public != x25519_public(&[0; 32])));

        let keys = [CookieKey::random(), CookieKey::random()];
        for part in 0..4 {
            let [a, b] = [0, 1].map(|i| &keys[i].secret[8 * part..8 * part + 8]);
            assert!(a != b && a != [0; 8] && b != [0; 8]);
        }
    }

    /// Each of the 256 bits of a hello tag and of a cookie counts.
    #[test]
    fn a_tag_with_one_wrong_bit_is_refused() {
        let (tx, rx) = ([0x11; 32], [0x22; 32]);
        let ends = [
            SessionCrypto::from_keys(tx, rx),
            SessionCrypto::from_keys(rx, tx),
        ];
        let tag = ends[0].sign_hello(b"hello");
        assert!(ends[1].verify_hello(b"hello", &tag));

        let key = CookieKey::from_bytes([0x31; 32]);
        let (peer, client) = ("198.51.100.7:9000".parse().unwrap(), [0x7C; 32]);
        let cookie = key.compute(peer, &client, 100);
        for bucket in [100, 101] {
            assert!(key.verify(peer, &client, bucket, &cookie));
        }
        for bit in 0..256 {
            let (mut tag, mut cookie) = (tag, cookie);
            tag[bit / 8] ^= 1 << (bit % 8);
            assert!(!ends[1].verify_hello(b"hello", &tag), "bit {bit}");
            cookie[bit / 8] ^= 1 << (bit % 8);
            for bucket in [100, 101] {
                assert!(!key.verify(peer, &client, bucket, &cookie), "bit {bit}");
            }
        }
    }

    /// The key that every cookie of a server is made with is in the structure itself.
    #[test]
    fn a_dropped_cookie_key_is_zero() {
        let mut slot = std::mem::MaybeUninit::new(CookieKey::from_bytes([0xA7; 32]));
        let at = slot.as_mut_ptr();
        // SAFETY: there is a key, which is not used again: afterwards only its memory is
        // read, which is still ours, and of which any bytes are a value.
        let left = unsafe {
            std::ptr::drop_in_place(at);
            at.cast::<[u8; size_of::<CookieKey>()]>().read_volatile()
        };
        assert_eq!(left, [0; 32]);
    }

    /// Fresh keys agree, a corrupted ciphertext does not, and encapsulation keys with an
    /// out-of-range coefficient are rejected (FIPS 203 §7.2), wherever it sits.
    #[test]
    fn mlkem768_agrees_rejects_implicitly_and_checks_the_modulus() {
        for round in 0..16u8 {
            let key = HybridKeypair::generate().mlkem;
            let mut m = [0; 32];
            random::fill(&mut m);
            let (mut ct, ss) = kem_encapsulate(key.encapsulation_key(), &m);
            assert_eq!(kem_decapsulate(&key, &ct), ss);
            ct[usize::from(round) * 67] ^= 1 << (round % 8);
            assert_ne!(kem_decapsulate(&key, &ct), ss);
        }

        let ek = HybridKeypair::generate().mlkem_ek_bytes();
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
            assert!(EncapsulationKey::new(&bad).is_err(), "coeff {coeff}");
            assert!(hybrid_encapsulate(&[9u8; 32], &bad, None).is_none());
        }
        assert!(EncapsulationKey::new(&ek).is_ok());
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

    /// The whole 1-RTT hybrid handshake, with and without a PSK; a tampered ciphertext or
    /// PSK gives a different session. (With an end of the build before:
    /// `tools/crypto-check/tests/handshake.rs`.)
    #[test]
    fn both_ends_of_a_hybrid_handshake_hold_the_same_session() {
        for psk in [None, Some(&b"pqc-psk"[..])] {
            for _ in 0..4 {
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

    /// RFC 7748 §6.1 test vector.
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

        assert_eq!(x25519_public(&a).to_vec(), a_pub);
        assert_eq!(x25519_public(&b).to_vec(), b_pub);
        assert_eq!(dh(&a, &x25519_public(&b)).unwrap().to_vec(), shared);
        assert_eq!(dh(&b, &x25519_public(&a)).unwrap().to_vec(), shared);
    }

    /// RFC 7748 §5.2: the output fed back in as the scalar, a thousand times.
    #[test]
    fn x25519_rfc7748_iterated_vector() {
        let mut k = [0u8; 32];
        k[0] = 9;
        let mut u = k;
        for i in 0..1000 {
            let next = dh(&k, &u).unwrap();
            (k, u) = (next, k);
            if i == 0 {
                let once = "422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079";
                assert_eq!(k.to_vec(), hex(once));
            }
        }
        let thousand = "684cf59ba83309552800ef566f2f4d3c1c3887c49360e3875f2eb94d99532c51";
        assert_eq!(k.to_vec(), hex(thousand));
    }

    /// Project Wycheproof `x25519_test.json`, all 518 cases: twist points,
    /// non-canonical coordinates, edge cases of the field arithmetic, and the
    /// low-order points, which are refused.
    #[test]
    fn x25519_wycheproof_vectors() {
        let (mut agreed, mut refused) = (0, 0);
        for line in include_str!("../tests/data/x25519/wycheproof_x25519.txt").lines() {
            if line.starts_with('#') {
                continue;
            }
            let columns: Vec<&str> = line.split(' ').collect();
            let [private, public, shared]: [[u8; 32]; 3] =
                std::array::from_fn(|i| hex(columns[i]).try_into().unwrap());
            let got = dh(&private, &public);
            if shared == [0; 32] {
                assert!(got.is_none(), "case {}", columns[3]);
                refused += 1;
            } else {
                assert_eq!(got, Some(shared), "case {}", columns[3]);
                agreed += 1;
            }
        }
        assert_eq!((agreed, refused), (487, 31));
    }

    /// Peer keys of a low order are refused, by each function of the handshake.
    #[test]
    fn x25519_refuses_every_low_order_point() {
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
                for i in 0..4u8 {
                    assert!(dh(&blake3(&[i]), &peer).is_none());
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

    /// `EphemeralKeypair` sessions are X25519 and the KDF, spelled out.
    #[test]
    fn ephemeral_keypair_is_x25519_and_the_kdf() {
        let ours = EphemeralKeypair::generate();
        let their_pub = x25519_public(&[0x5Cu8; 32]);
        let shared = dh(&[0x5Cu8; 32], &ours.public_bytes()).unwrap();
        for psk in [None, Some(&b"broadcast-psk"[..])] {
            let mut h = SESSION_KEY.hasher();
            h.update(&shared[..]);
            if let Some(p) = psk {
                h.update(p);
            }
            let mut out = [0u8; 64];
            h.finalize(&mut out);
            let (first, second): ([u8; 32], [u8; 32]) =
                (out[..32].try_into().unwrap(), out[32..].try_into().unwrap());
            // We are the initiator: tx = first half; the peer mirrors it.
            let peer = SessionCrypto::from_keys(second, first);
            assert_same_session(&ours.derive_session(&their_pub, psk, true), &peer);
        }
    }

    // ------------------------------------------------------------------
    // AEAD backends (crypto-1): the selected kernel must be byte-identical
    // to the portable one for the session nonce / AAD / tag layout.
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
        let kernel = Kernel::from_name(aead_kernel()).expect("a known kernel");
        assert_eq!(kernel, aead::selected());
        assert!(kernel.is_supported());
    }

    /// McGrew & Viega GCM spec test case 16 (AES-256, 96-bit IV, AAD) on
    /// every kernel this CPU has, in all four call shapes.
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
                assert_eq!(k.open(nonce, &aad, &cipher, &mut back, &tag), Ok(()));
                assert_eq!(back, plain);
                assert_eq!(k.open_in_place(nonce, &aad, &mut buf, &tag), Ok(()));
                assert_eq!(buf, plain);
            }};
        }
        for kernel in Kernel::all().filter(|k| k.is_supported()) {
            check!(Aes256Gcm::with_kernel(kernel, &key).unwrap());
        }
    }

    /// Selected kernel vs the portable one over many lengths, both AAD
    /// sizes on the wire (16 B feedback header, 24 B media header), several
    /// connection ids / sequence numbers / packet types / path ids: identical
    /// ciphertext and tag, and each opens what the other sealed.
    #[test]
    fn aead_selected_kernel_is_byte_identical_to_the_portable_one() {
        let (k1, k2) = test_keys();
        let tx = SessionCrypto::from_keys(k1, k2);
        let rx = SessionCrypto::from_keys(k2, k1);
        let reference = Aes256Gcm::with_kernel(Kernel::PORTABLE, &k1).unwrap();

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
                    assert!(reference.open(nonce, &aad, &got, &mut out, &tag).is_ok());
                    assert_eq!(out, plain);
                    let mut buf = got.clone();
                    assert!(reference.open_in_place(nonce, &aad, &mut buf, &tag).is_ok());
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
        let mut h = blake3_simd::Hasher::new();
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
        let mut digest = [0; 32];
        h.finalize(&mut digest);
        assert_eq!(
            digest.to_vec(),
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
        assert_eq!(size_of::<SessionKeys>(), 2 * size_of::<Aes256Gcm>() + 64);
        // Room for the round keys and hash key of the kernels without AES instructions,
        // whose 128-bit planes take eight times a round key. A vector kernel uses 640 bytes of it.
        assert!(size_of::<Aes256Gcm>() <= 2144, "{}", size_of::<Aes256Gcm>());
        // The client's transient handshake state: its secrets are on the heap.
        assert!(size_of::<HybridKeypair>() <= 32 + 3 * size_of::<usize>());
    }

    // ------------------------------------------------------------------
    // Key wipe: once per session, never per packet
    // ------------------------------------------------------------------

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
        for kernel in Kernel::all().filter(|k| k.is_supported()) {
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
