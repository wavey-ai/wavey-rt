//! The handshake of `wavey-rt-core` with the one that wavey-rt had before, which is
//! written out here on the crates from outside: X25519 and ML-KEM-768, the key derivation
//! with BLAKE3, the hello tags and AES-256-GCM. Each end takes both roles.

use aes_gcm::aead::KeyInit;
use aes_gcm::AeadInOut;
use crypto_check::{cases, random, random_vec, rounds, BLAKE3};
use libcrux_ml_kem::mlkem768;
use wavey_rt_core::crypto::hybrid_encapsulate;
use wavey_rt_core::{HybridKeypair, SessionCrypto};
use x25519_dalek::{PublicKey, StaticSecret};

/// A session of the build before.
struct Session {
    tx: [u8; 32],
    rx: [u8; 32],
}

impl Session {
    /// `sent`: both X25519 keys, the client's first, the ML-KEM key and the ciphertext.
    fn derive(secrets: [&[u8]; 2], sent: [&[u8]; 4], psk: Option<&[u8]>, client: bool) -> Self {
        let mut h = blake3::Hasher::new_derive_key("wavey-rt v1 x25519+mlkem768 aes256");
        for part in secrets.into_iter().chain(sent).chain(psk) {
            h.update(part);
        }
        let mut out = [0; 64];
        h.finalize_xof().fill(&mut out);
        let (first, second) = out.split_at(32);
        let (first, second) = (first.try_into().unwrap(), second.try_into().unwrap());
        match client {
            true => Self {
                tx: first,
                rx: second,
            },
            false => Self {
                tx: second,
                rx: first,
            },
        }
    }

    fn sign_hello(&self, message: &[u8]) -> [u8; 32] {
        let both = [self.tx, self.rx].concat();
        let key = blake3::derive_key("wavey-rt v1 hello confirmation", &both);
        blake3::keyed_hash(&key, message).into()
    }

    fn nonce(conn_id: u32, seq: u32, kind: u8, aad: &[u8]) -> [u8; 12] {
        let mut nonce = [0; 12];
        nonce[..4].copy_from_slice(&conn_id.to_be_bytes());
        nonce[4..8].copy_from_slice(&seq.to_be_bytes());
        nonce[8] = kind;
        nonce[10] = aad[1];
        nonce
    }

    fn seal(&self, conn_id: u32, seq: u32, kind: u8, aad: &[u8], data: &mut [u8]) -> [u8; 16] {
        let nonce = Self::nonce(conn_id, seq, kind, aad);
        aes_gcm::Aes256Gcm::new(&self.tx.into())
            .encrypt_inout_detached(&nonce.into(), aad, data.into())
            .unwrap()
            .into()
    }

    fn open(
        &self,
        conn_id: u32,
        seq: u32,
        kind: u8,
        aad: &[u8],
        data: &mut [u8],
        tag: [u8; 16],
    ) -> bool {
        let nonce = Self::nonce(conn_id, seq, kind, aad);
        aes_gcm::Aes256Gcm::new(&self.rx.into())
            .decrypt_inout_detached(&nonce.into(), aad, data.into(), &tag.into())
            .is_ok()
    }
}

struct Client {
    secret: StaticSecret,
    x: [u8; 32],
    dk: mlkem768::MlKem768PrivateKey,
    ek: [u8; 1184],
}

impl Client {
    fn new(x25519: [u8; 32], seed: [u8; 64]) -> Self {
        let secret = StaticSecret::from(x25519);
        let x = PublicKey::from(&secret).to_bytes();
        let (dk, ek) = mlkem768::generate_key_pair(seed).into_parts();
        Self {
            secret,
            x,
            dk,
            ek: *ek.as_slice(),
        }
    }

    fn finish(&self, server_x: &[u8; 32], ct: &[u8; 1088], psk: Option<&[u8]>) -> Session {
        let x = self.secret.diffie_hellman(&PublicKey::from(*server_x));
        let pq = mlkem768::decapsulate(&self.dk, &mlkem768::MlKem768Ciphertext::from(ct));
        let sent = [&self.x[..], server_x, &self.ek, ct];
        Session::derive([x.as_bytes(), &pq], sent, psk, true)
    }
}

fn answer(
    x: &[u8; 32],
    ek: &[u8; 1184],
    x25519: [u8; 32],
    m: [u8; 32],
    psk: Option<&[u8]>,
) -> ([u8; 32], [u8; 1088], Session) {
    let secret = StaticSecret::from(x25519);
    let server_x = PublicKey::from(&secret).to_bytes();
    let shared = secret.diffie_hellman(&PublicKey::from(*x));
    let (ct, pq) = mlkem768::encapsulate(&mlkem768::MlKem768PublicKey::from(ek), m);
    let ct = *ct.as_slice();
    let sent = [&x[..], &server_x, ek, &ct];
    let session = Session::derive([shared.as_bytes(), &pq], sent, psk, false);
    (server_x, ct, session)
}

fn talk(new: &SessionCrypto, old: &Session) {
    let message = b"canonical hello bytes";
    assert!(new.verify_hello(message, &old.sign_hello(message)));
    let (conn_id, seq) = (u32::from_le_bytes(random()), u32::from_le_bytes(random()));
    let aad: [u8; 24] = random();
    for len in [0, 1, 16, 188, 1200, 1456, 1500] {
        let plain = random_vec(len);
        let mut data = plain.clone();
        let tag = new.encrypt_in_place(conn_id, seq, 3, &aad, &mut data);
        assert!(old.open(conn_id, seq, 3, &aad, &mut data, tag));
        assert_eq!(data, plain);
        let tag = old.seal(conn_id, seq, 3, &aad, &mut data);
        assert!(new.decrypt_in_place(conn_id, seq, 3, &aad, &mut data, &tag));
        assert_eq!(data, plain);
    }
}

#[test]
fn the_recorded_answers_are_theirs() {
    let theirs = cases::handshake(BLAKE3, |random, psk| {
        let part = |i: usize| random[32 * i..][..32].try_into().unwrap();
        let client = Client::new(part(0), random[32..96].try_into().unwrap());
        let (server_x, ct, server) = answer(&client.x, &client.ek, part(3), part(4), psk);
        let mut out = [&client.x[..], &client.ek, &server_x, &ct].concat();
        for end in [client.finish(&server_x, &ct, psk), server] {
            out.extend(end.sign_hello(b"hello"));
            let mut data = [0x3C; 1200];
            let tag = end.seal(0x0102_0304, 0x0506_0708, 9, &[7; 24], &mut data);
            out.extend(data);
            out.extend(tag);
        }
        out
    });
    assert_eq!(theirs, cases::HANDSHAKE);
}

#[test]
fn old_and_new_ends_agree_in_both_roles() {
    for round in 0..rounds(500) {
        let psk = random_vec(round % 70);
        let psk = (round % 3 != 0).then_some(&psk[..]);

        let client = HybridKeypair::generate();
        let (x, ek) = (client.x25519_public_bytes(), client.mlkem_ek_bytes());
        let (server_x, ct, old) = answer(&x, &ek, random(), random(), psk);
        talk(&client.decapsulate(&server_x, &ct, psk).unwrap(), &old);

        let client = Client::new(random(), random());
        let (server_x, ct, new) = hybrid_encapsulate(&client.x, &client.ek, psk).unwrap();
        talk(&new, &client.finish(&server_x, &ct, psk));
    }
}
