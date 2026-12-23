//! Post-quantum 1-RTT cryptography for `wavey-rt`:
//! - **Hybrid X25519 + FIPS 203 ML-KEM-768** key exchange + optional PSK mixed
//!   via **BLAKE3** (`derive_key`) in a single 1-RTT UDP exchange (ClientHello
//!   1,276 B, ServerHello 1,180 B — both fit inside a 1,280 B IPv6 MTU).
//! - **Stateless BLAKE3 Retry Cookies** bound to `(peer_addr, client_pubkey,
//!   minute_bucket)` — zero server memory allocated before address proof.
//! - **Single-pass AES-256-GCM** AEAD (128-bit post-quantum symmetric security)
//!   over wire header AAD + payload with per-path nonce separation, cached
//!   expanded key schedules, and authenticated preconfigured-key hellos.

use aes_gcm::aead::KeyInit;
use aes_gcm::{AeadInOut, Aes256Gcm};
use fips203::ml_kem_768;
use fips203::traits::{Decaps, Encaps, KeyGen, SerDes};
use fips204::ml_dsa_65;
use fips204::traits::{KeyGen as DsaKeyGen, SerDes as DsaSerDes, Signer as DsaSigner, Verifier as DsaVerifier};
use fips205::slh_dsa_sha2_128s;
use fips205::traits::{KeyGen as SlhKeyGen, SerDes as SlhSerDes, Signer as SlhSigner, Verifier as SlhVerifier};
use std::net::SocketAddr;
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize;

/// AES-256-GCM authentication tag size in bytes.
pub const AEAD_TAG_LEN: usize = 16;

/// FIPS 203 ML-KEM-768 encapsulation (public) key length in bytes.
pub const MLKEM768_EK_LEN: usize = ml_kem_768::EK_LEN;

/// FIPS 203 ML-KEM-768 ciphertext length in bytes.
pub const MLKEM768_CT_LEN: usize = ml_kem_768::CT_LEN;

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

/// Ephemeral X25519 keypair (classical fallback / unit helper; derives AES-256-GCM keys).
pub struct EphemeralKeypair {
    secret: StaticSecret,
    public: PublicKey,
}

impl std::fmt::Debug for EphemeralKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EphemeralKeypair(<redacted>)")
    }
}

impl EphemeralKeypair {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).expect("OS CSPRNG getrandom failed");
        let secret = StaticSecret::from(bytes);
        bytes.zeroize();
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    #[inline]
    pub fn public_bytes(&self) -> [u8; 32] {
        self.public.to_bytes()
    }

    /// Derives bidirectional AES-256-GCM session keys via X25519 + optional PSK + BLAKE3,
    /// returning `None` if `peer_public` is a low-order Curve25519 point (RFC 7748 §6.1).
    pub fn try_derive_session(
        &self,
        peer_public: &[u8; 32],
        psk: Option<&[u8]>,
        is_initiator: bool,
    ) -> Option<SessionCrypto> {
        let peer = PublicKey::from(*peer_public);
        let shared = self.secret.diffie_hellman(&peer);
        if !shared.was_contributory() {
            return None;
        }

        let mut h = blake3::Hasher::new_derive_key("wavey-rt v1 aes256 session key");
        h.update(shared.as_bytes());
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
    x25519_secret: StaticSecret,
    x25519_public: PublicKey,
    mlkem_ek: ml_kem_768::EncapsKey,
    mlkem_dk: ml_kem_768::DecapsKey,
}

impl std::fmt::Debug for HybridKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HybridKeypair(<redacted>)")
    }
}

impl HybridKeypair {
    /// Generates a fresh ephemeral X25519 + ML-KEM-768 keypair.
    pub fn generate() -> Self {
        let mut x_bytes = [0u8; 32];
        getrandom::getrandom(&mut x_bytes).expect("OS CSPRNG getrandom failed");
        let x25519_secret = StaticSecret::from(x_bytes);
        x_bytes.zeroize();
        let x25519_public = PublicKey::from(&x25519_secret);
        let (mlkem_ek, mlkem_dk) = ml_kem_768::KG::try_keygen().expect("ML-KEM-768 keygen");
        Self {
            x25519_secret,
            x25519_public,
            mlkem_ek,
            mlkem_dk,
        }
    }

    #[inline]
    pub fn x25519_public_bytes(&self) -> [u8; 32] {
        self.x25519_public.to_bytes()
    }

    #[inline]
    pub fn mlkem_ek_bytes(&self) -> [u8; MLKEM768_EK_LEN] {
        self.mlkem_ek.clone().into_bytes()
    }

    /// Client-side completion of the 1-RTT hybrid X25519 + ML-KEM-768 handshake.
    /// Returns `None` on invalid ciphertext or low-order `server_x25519` (RFC 7748 §6.1).
    pub fn decapsulate(
        &self,
        server_x25519: &[u8; 32],
        mlkem_ct: &[u8; MLKEM768_CT_LEN],
        psk: Option<&[u8]>,
    ) -> Option<SessionCrypto> {
        let ct = ml_kem_768::CipherText::try_from_bytes(*mlkem_ct).ok()?;
        let pq_ss = self.mlkem_dk.try_decaps(&ct).ok()?;
        let x_ss = self
            .x25519_secret
            .diffie_hellman(&PublicKey::from(*server_x25519));
        if !x_ss.was_contributory() {
            return None;
        }
        let mut pq_ss_bytes = pq_ss.into_bytes();
        let crypto = derive_hybrid_aes256(
            x_ss.as_bytes(),
            &pq_ss_bytes,
            &self.x25519_public.to_bytes(),
            server_x25519,
            &self.mlkem_ek.clone().into_bytes(),
            mlkem_ct,
            psk,
            true,
        );
        pq_ss_bytes.zeroize();
        Some(crypto)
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
    let ek = ml_kem_768::EncapsKey::try_from_bytes(*client_mlkem_ek).ok()?;
    let server_x = EphemeralKeypair::generate();
    let x_ss = server_x
        .secret
        .diffie_hellman(&PublicKey::from(*client_x25519));
    if !x_ss.was_contributory() {
        return None;
    }
    let (pq_ss, ct) = ek.try_encaps().ok()?;
    let server_x_pub = server_x.public.to_bytes();
    let ct_bytes = ct.into_bytes();
    let mut pq_ss_bytes = pq_ss.into_bytes();
    let crypto = derive_hybrid_aes256(
        x_ss.as_bytes(),
        &pq_ss_bytes,
        client_x25519,
        &server_x_pub,
        client_mlkem_ek,
        &ct_bytes,
        psk,
        false,
    );
    pq_ss_bytes.zeroize();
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
#[derive(Clone)]
pub struct SessionCrypto {
    tx_hello: [u8; 32],
    rx_hello: [u8; 32],
    tx: Aes256Gcm,
    rx: Aes256Gcm,
}

impl Drop for SessionCrypto {
    fn drop(&mut self) {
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
        let tx = Aes256Gcm::new(&tx_key.into());
        let rx = Aes256Gcm::new(&rx_key.into());
        tx_key.zeroize();
        rx_key.zeroize();
        Self {
            tx_hello,
            rx_hello,
            tx,
            rx,
        }
    }

    /// Authenticate the canonical hello bytes (confirmation field zeroed).
    pub fn sign_hello(&self, message: &[u8]) -> [u8; 32] {
        *blake3::keyed_hash(&self.tx_hello, message).as_bytes()
    }

    pub fn verify_hello(&self, message: &[u8], tag: &[u8; 32]) -> bool {
        let mut expected = *blake3::keyed_hash(&self.rx_hello, message).as_bytes();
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
        debug_assert_eq!(plain.len(), out.len());
        let mut nonce_bytes = Self::make_nonce(conn_id, seq, pkt_type, 0);
        nonce_bytes[10] = aad.get(1).copied().unwrap_or(0);
        let buf = aes_gcm::aead::inout::InOutBuf::new(plain, out).expect("len match");
        let tag = self
            .tx
            .encrypt_inout_detached(&nonce_bytes.into(), aad, buf)
            .expect("AES-256-GCM encrypt");
        let mut t = [0u8; AEAD_TAG_LEN];
        t.copy_from_slice(tag.as_slice());
        t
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
        let tag = self
            .tx
            .encrypt_inout_detached(&nonce_bytes.into(), aad, payload.into())
            .expect("AES-256-GCM encrypt");
        let mut out = [0u8; AEAD_TAG_LEN];
        out.copy_from_slice(tag.as_slice());
        out
    }

    /// Decrypts `cipher` directly into `out` in a single pass (zero intermediate
    /// `copy_from_slice`) and authenticates `aad` and `tag`.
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
        debug_assert_eq!(cipher.len(), out.len());
        let mut nonce_bytes = Self::make_nonce(conn_id, seq, pkt_type, 0);
        nonce_bytes[10] = aad.get(1).copied().unwrap_or(0);
        let buf = aes_gcm::aead::inout::InOutBuf::new(cipher, out).expect("len match");
        self.rx
            .decrypt_inout_detached(&nonce_bytes.into(), aad, buf, &(*tag).into())
            .is_ok()
    }

    /// Decrypts and authenticates `payload` in place against `aad` and `tag`.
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
        self.rx
            .decrypt_inout_detached(&nonce_bytes.into(), aad, payload.into(), &(*tag).into())
            .is_ok()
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
        // Matches wavey-rt-blood/core_tests.blood and crypto-and-netsim-epyc7713.txt byte-for-byte.
        let (ek, dk) = ml_kem_768::KG::keygen_from_seed([0x42u8; 32], [0x99u8; 32]);
        let ek_bytes = ek.clone().into_bytes();
        let (ss_e, ct) = ek.encaps_from_seed(&[0x5Au8; 32]);
        let ct_bytes = ct.clone().into_bytes();
        let ss_d = dk.try_decaps(&ct).expect("decaps");
        assert_eq!(ss_e.into_bytes(), ss_d.into_bytes());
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
}
