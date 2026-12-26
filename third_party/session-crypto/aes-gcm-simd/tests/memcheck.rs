//! No branch and no address depends on the key or on the plaintext, says
//! valgrind, for every kernel that it can run: `aesni`, `aesni-avx`, the four
//! `bitsliced-*` and `portable` on x86-64 (valgrind 3.25 has no VAES, no
//! VPCLMULQDQ on 256-bit vectors and no AVX-512, and tells the program so),
//! `neon-aes` and `portable` on AArch64. Run it with `tools/memcheck.sh aes-gcm-simd`; in a normal build
//! there is nothing here.
//!
//! The answer of `open`, whether the tag matched, is made public on purpose
//! (`Mask::declassify`), and so is everything that follows from it.

#![cfg(secret_bytes_memcheck)]

use aes_gcm_simd::{Aes256Gcm, Kernel};
use secret_bytes::memcheck::{findings, is_secret, mark_public, mark_secret};

const LENS: [usize; 14] = [
    0, 1, 15, 16, 17, 64, 100, 128, 129, 255, 256, 600, 1316, 2100,
];

#[test]
fn nothing_depends_on_the_key_or_the_plaintext() {
    let mut ran = Vec::new();
    for kernel in Kernel::all().filter(|k| k.is_supported()) {
        let mut key = [0x5Au8; 32];
        mark_secret(&mut key);
        let mut made = None;
        let found = findings(|| made = Aes256Gcm::with_kernel(kernel, &key));
        assert_eq!(found, 0, "{kernel}: key setup");
        let made = made.unwrap();
        for len in LENS {
            let aad = [9u8; 24];
            let nonce = [3u8; 12];
            let mut plain = vec![7u8; len];
            mark_secret(&mut plain[..]);
            let (mut sealed, mut buf) = (vec![0u8; len], plain.clone());
            let (mut tag, mut in_place) = ([0u8; 16], [1u8; 16]);
            let found = findings(|| {
                tag = made.seal(nonce, &aad, &plain, &mut sealed);
                in_place = made.seal_in_place(nonce, &aad, &mut buf);
            });
            assert_eq!(found, 0, "{kernel}, {len} bytes: seal");
            assert!(is_secret(&tag), "{kernel}: the marks are followed");
            assert!(
                len == 0 || is_secret(&sealed[..]),
                "{kernel}: the marks are followed"
            );
            // What goes over the network is public.
            for x in [&mut sealed[..], &mut buf[..], &mut tag, &mut in_place] {
                mark_public(x);
            }
            assert!(tag == in_place && sealed == buf, "{kernel}, {len} bytes");

            let mut out = vec![0u8; len];
            let found = findings(|| {
                assert!(made.open(nonce, &aad, &sealed, &mut out, &tag).is_ok());
                buf.copy_from_slice(&sealed);
                assert!(made.open_in_place(nonce, &aad, &mut buf, &tag).is_ok());
            });
            assert_eq!(found, 0, "{kernel}, {len} bytes: open");

            let mut forged = tag;
            forged[len % 16] ^= 1;
            let found = findings(|| {
                assert!(made.open(nonce, &aad, &sealed, &mut out, &forged).is_err());
                buf.copy_from_slice(&sealed);
                assert!(made.open_in_place(nonce, &aad, &mut buf, &forged).is_err());
            });
            assert_eq!(found, 0, "{kernel}, {len} bytes: refused open");
        }
        ran.push(kernel.name());
    }
    println!("looked at {ran:?}");
    assert!(ran.contains(&"portable"));
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::is_x86_feature_detected as has;
        if has!("ssse3") {
            assert!(ran.contains(&"bitsliced-ssse3"));
        }
        if has!("avx2") && has!("pclmulqdq") {
            assert!(ran.contains(&"bitsliced-avx2-pclmulqdq"));
        }
    }
}
