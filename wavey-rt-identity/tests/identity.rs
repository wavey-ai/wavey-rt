//! The signatures over the handshake and the certificate of the key that makes
//! them: one round trip through all of it, and the bytes of both.
use wavey_rt_core::HybridKeypair;
use wavey_rt_identity::{
    hybrid_decapsulate_authenticated, hybrid_encapsulate_authenticated, IdentityKeypair,
    RootCaKeypair,
};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn three_layer_pqc_auth_and_slh_dsa_root_cert_round_trip() {
    // Layer 3: Offline SLH-DSA-SHA2-128s Root CA certifies server's ML-DSA-65 identity key.
    let ca = RootCaKeypair::from_seeds(&[0x11u8; 16], &[0x22u8; 16], &[0x33u8; 16]);
    let ca_pk = ca.public_key();
    let server_id = IdentityKeypair::from_seed(&[0x77u8; 32]);
    let cert =
        ca.certify_identity_deterministic(&server_id.public_key(), 1_700_000_000, 1_900_000_000);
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
    let client_c =
        hybrid_decapsulate_authenticated(&client, &expected_server_pk, &server_x, &ct, &sig, None)
            .expect("auth decaps");

    let aad = [0x21u8; 24];
    let mut msg = b"3-layer NIST PQC verified broadcast frame".to_vec();
    let orig = msg.clone();
    let tag = client_c.encrypt_in_place(10, 1, 0, &aad, &mut msg);
    assert!(server_c.decrypt_in_place(10, 1, 0, &aad, &mut msg, &tag));
    assert_eq!(msg, orig);

    // Wrong server identity or MITM key swap must fail authentication.
    let rogue_id = IdentityKeypair::from_seed(&[0x88u8; 32]);
    assert!(hybrid_decapsulate_authenticated(
        &client,
        &rogue_id.public_key(),
        &server_x,
        &ct,
        &sig,
        None
    )
    .is_none());
    let mut bad_sx = server_x;
    bad_sx[0] ^= 1;
    assert!(hybrid_decapsulate_authenticated(
        &client,
        &expected_server_pk,
        &bad_sx,
        &ct,
        &sig,
        None
    )
    .is_none());

    // Redacted Debug on new keypair types.
    assert_eq!(
        format!("{:?}", server_id),
        "IdentityKeypair(ML-DSA-65, <redacted>)"
    );
    assert_eq!(
        format!("{:?}", ca),
        "RootCaKeypair(SLH-DSA-SHA2-128s, <redacted>)"
    );

    // The deterministic signatures, whole. The Blood port makes the same ones:
    // core_tests.blood checks four bytes of the BLAKE3 hash of each file.
    let d_sig = server_id.sign_handshake_deterministic(
        &[0x11u8; 32],
        &[0x22u8; 1184],
        &[0x33u8; 32],
        &[0x44u8; 1088],
    );
    assert!(d_sig[..] == include_bytes!("data/ml_dsa_65_handshake.sig")[..]);
    assert!(cert.sig[..] == include_bytes!("data/slh_dsa_sha2_128s_cert.sig")[..]);
    assert_eq!(
        hex(&ca.public_bytes()),
        "333333333333333333333333333333331f0c6d8adede25beae0ff6dc46686719"
    );
    assert!(server_id.public_key().verify_handshake(
        &[0x11u8; 32],
        &[0x22u8; 1184],
        &[0x33u8; 32],
        &[0x44u8; 1088],
        &d_sig,
    ));
}
