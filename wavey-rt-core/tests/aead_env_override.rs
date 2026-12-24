//! `WAVEY_RT_AEAD` forces the AES-256-GCM kernel for the whole process.
//!
//! One test in its own binary: the variable has to be set before the first
//! key is built, and the choice is made once per process.

use wavey_rt_core::crypto::{aead_kernel, SessionCrypto};

#[test]
fn environment_variable_forces_the_portable_kernel() {
    // Nothing in this process has touched the AEAD yet, and no other thread
    // of this binary reads the environment while it is set.
    std::env::set_var("WAVEY_RT_AEAD", "portable");
    assert_eq!(aead_kernel(), "portable");

    // The choice is made once: changing the variable afterwards does nothing.
    std::env::set_var("WAVEY_RT_AEAD", "neon-aes");
    assert_eq!(aead_kernel(), "portable");

    // And the forced kernel carries real traffic.
    let (a, b) = ([0x11u8; 32], [0x22u8; 32]);
    let (tx, rx) = (
        SessionCrypto::from_keys(a, b),
        SessionCrypto::from_keys(b, a),
    );
    let aad = [0x5au8; 24];
    let mut buf = *b"forced kernel, same wire bytes..";
    let tag = tx.encrypt_in_place(7, 9, 0, &aad, &mut buf);
    assert_ne!(&buf, b"forced kernel, same wire bytes..");
    assert!(rx.decrypt_in_place(7, 9, 0, &aad, &mut buf, &tag));
    assert_eq!(&buf, b"forced kernel, same wire bytes..");
}
