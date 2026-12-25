//! `aes-gcm-simd`, every kernel of it that this processor has, against RustCrypto.

use aes_gcm::aead::KeyInit;
use aes_gcm::AeadInOut;
use aes_gcm_simd::{Aes256Gcm, Kernel};
use crypto_check::{below, cases, random, random_vec, rounds, BLAKE3};

fn theirs(key: &[u8; 32], nonce: [u8; 12], aad: &[u8], plain: &[u8]) -> (Vec<u8>, [u8; 16]) {
    let mut buf = plain.to_vec();
    let tag = aes_gcm::Aes256Gcm::new(key.into())
        .encrypt_inout_detached(&nonce.into(), aad, buf.as_mut_slice().into())
        .unwrap();
    (buf, tag.into())
}

fn theirs_open(
    key: &[u8; 32],
    nonce: [u8; 12],
    aad: &[u8],
    cipher: &[u8],
    tag: &[u8; 16],
) -> Option<Vec<u8>> {
    let mut buf = cipher.to_vec();
    aes_gcm::Aes256Gcm::new(key.into())
        .decrypt_inout_detached(
            &nonce.into(),
            aad,
            buf.as_mut_slice().into(),
            &(*tag).into(),
        )
        .ok()?;
    Some(buf)
}

fn kernels() -> impl Iterator<Item = Kernel> {
    Kernel::all().filter(|k| k.is_supported())
}

#[test]
fn the_recorded_answers_are_theirs() {
    assert_eq!(cases::aes_256_gcm(BLAKE3, theirs), cases::AES_256_GCM);
}

#[test]
fn the_same_bytes_and_the_same_refusals() {
    for round in 0..rounds(20_000) {
        let key = random();
        let nonce = random();
        let aad = random_vec(if round % 3 == 0 { below(300) } else { 24 });
        let plain = random_vec(match round % 50 {
            0 => below(70_000),
            1..=9 => below(65),
            _ => below(1501),
        });
        let (cipher, tag) = theirs(&key, nonce, &aad, &plain);
        // One bit of what goes over the network.
        let (mut bad_cipher, mut bad_tag) = (cipher.clone(), tag);
        let bit = below(8 * (cipher.len() + 16));
        match bad_cipher.get_mut(bit / 8) {
            Some(b) => *b ^= 1 << (bit % 8),
            None => bad_tag[bit / 8 - cipher.len()] ^= 1 << (bit % 8),
        }
        assert_eq!(theirs_open(&key, nonce, &aad, &bad_cipher, &bad_tag), None);
        for kernel in kernels() {
            let ours = Aes256Gcm::with_kernel(kernel, &key).unwrap();
            let mut buf = plain.clone();
            assert_eq!(ours.seal_in_place(nonce, &aad, &mut buf), tag, "{kernel}");
            assert!(buf == cipher, "{kernel}, {} bytes", plain.len());
            assert_eq!(ours.open_in_place(nonce, &aad, &mut buf, &tag), Ok(()));
            assert!(buf == plain, "{kernel}, {} bytes", plain.len());
            let mut out = vec![1; plain.len()];
            assert!(ours
                .open(nonce, &aad, &bad_cipher, &mut out, &bad_tag)
                .is_err());
            assert!(out.iter().all(|b| *b == 0));
        }
    }
    let names: Vec<_> = kernels().map(Kernel::name).collect();
    println!("compared: {names:?}");
}
