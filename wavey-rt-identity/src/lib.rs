//! Long-term identities for `wavey-rt`: who the other end of a handshake is.
//!
//! - **ML-DSA-65** (FIPS 204): a server signs the transcript of the hybrid
//!   X25519 + ML-KEM-768 handshake ([`wavey_rt_core::crypto::handshake_transcript`]), so
//!   that a client that knows its key cannot be talking to somebody in between.
//! - **SLH-DSA-SHA2-128s** (FIPS 205): an offline root certifies such keys for a
//!   period of time, on hashes alone.
//!
//! `wavey-rt-core`, `wavey-rt-mio` and `wavey-rt` do not use any of this: their
//! handshake carries no signature. A program that wants it sends the signature and
//! the certificate itself.
//!
//! Neither `fips204` nor `fips205` has been audited, and no other pure Rust
//! implementation of the two has: see `docs/crypto-dependencies.md`.

use fips204::ml_dsa_65;
use fips204::traits::{
    KeyGen as DsaKeyGen, SerDes as DsaSerDes, Signer as DsaSigner, Verifier as DsaVerifier,
};
use fips205::slh_dsa_sha2_128s;
use fips205::traits::{
    KeyGen as SlhKeyGen, SerDes as SlhSerDes, Signer as SlhSigner, Verifier as SlhVerifier,
};
use wavey_rt_core::crypto::{handshake_transcript, hybrid_encapsulate};
use wavey_rt_core::{HybridKeypair, SessionCrypto, MLKEM768_CT_LEN, MLKEM768_EK_LEN};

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

/// Client-side completion of an ML-DSA-65 authenticated 1-RTT hybrid handshake.
///
/// Verifies `sig` against `expected_server_pk` over the canonical transcript BEFORE decapsulating.
/// Returns `None` if it does not verify, and where [`HybridKeypair::decapsulate`] does.
pub fn hybrid_decapsulate_authenticated(
    client: &HybridKeypair,
    expected_server_pk: &IdentityPublicKey,
    server_x25519: &[u8; 32],
    mlkem_ct: &[u8; MLKEM768_CT_LEN],
    sig: &[u8; MLDSA65_SIG_LEN],
    psk: Option<&[u8]>,
) -> Option<SessionCrypto> {
    let client_x = client.x25519_public_bytes();
    let client_ek = client.mlkem_ek_bytes();
    if !expected_server_pk.verify_handshake(&client_x, &client_ek, server_x25519, mlkem_ct, sig) {
        return None;
    }
    client.decapsulate(server_x25519, mlkem_ct, psk)
}

/// Server-side ML-DSA-65 authenticated 1-RTT hybrid X25519 + ML-KEM-768 encapsulation.
pub fn hybrid_encapsulate_authenticated(
    server_id: &IdentityKeypair,
    client_x25519: &[u8; 32],
    client_mlkem_ek: &[u8; MLKEM768_EK_LEN],
    psk: Option<&[u8]>,
) -> Option<(
    [u8; 32],
    [u8; MLKEM768_CT_LEN],
    [u8; MLDSA65_SIG_LEN],
    SessionCrypto,
)> {
    let (server_x_pub, ct, crypto) = hybrid_encapsulate(client_x25519, client_mlkem_ek, psk)?;
    let sig = server_id.sign_handshake(client_x25519, client_mlkem_ek, &server_x_pub, &ct);
    Some((server_x_pub, ct, sig, crypto))
}

fn cert_body_encode(
    subject_pk: &[u8; MLDSA65_PK_LEN],
    not_before: u64,
    not_after: u64,
) -> [u8; 1968] {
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
