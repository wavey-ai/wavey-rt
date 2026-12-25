//! No branch and no address depends on a secret, says valgrind. Run it with
//! `tools/memcheck.sh ml-kem-simd`; in a normal build there is nothing here.
//! `src/tests/memcheck.rs` has the same for each set of kernels.
#![cfg(secret_bytes_memcheck)]

use ml_kem_simd::{internal, DecapsulationKey, EncapsulationKey};
use secret_bytes::memcheck::{findings, is_secret, mark_secret};

#[test]
fn every_operation() {
    // Among eight matrices there are some that need a fourth block.
    for i in 0..8 {
        let mut seed = [i; 64];
        mark_secret(&mut seed);
        let mut m = [i; 32];
        mark_secret(&mut m);
        let mut dk = [0; 2400];
        let (mut c, mut k, mut ours) = ([0; 1088], [0; 32], [0; 32]);

        let found = findings(|| {
            let key = DecapsulationKey::from_seed(&seed);
            key.write_bytes(&mut dk);
            assert!(!is_secret(key.encapsulation_key()));

            let ek = EncapsulationKey::new(key.encapsulation_key()).unwrap();
            internal::encapsulate(&ek, &m, &mut c, &mut k);
            assert!(is_secret(&k) && !is_secret(&c));
            key.decapsulate(&c, &mut ours);
            assert!(is_secret(&ours));

            internal::encapsulate_expanded(&ek.expand(), &m, &mut c, &mut k);
            assert!(is_secret(&k) && !is_secret(&c));
        });
        assert_eq!(found, 0, "seed {i}");
        // All of the private part, and `z`.
        assert!(is_secret(&dk[..1152]) && is_secret(&dk[2368..]));

        let found = findings(|| {
            let read = DecapsulationKey::from_bytes(&dk).unwrap();
            read.decapsulate(&c, &mut ours);
            assert!(is_secret(&ours));
            // One that is rejected, which nobody may notice.
            c[usize::from(i) * 100] ^= 1;
            read.decapsulate(&c, &mut ours);
            assert!(is_secret(&ours));
        });
        assert_eq!(found, 0, "seed {i}, read");
    }
}
