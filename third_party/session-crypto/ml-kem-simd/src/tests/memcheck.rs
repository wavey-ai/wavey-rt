//! `tests/memcheck.rs` for each set of kernels that valgrind lets this processor run,
//! which is not AVX-512. With the flags of `tools/memcheck.sh`, and `--lib`.

use super::vectors::With;
use super::{for_each_backend, ForEach};
use crate::kem::Public;
use crate::simd::Backend;
use secret_bytes::memcheck::{findings, is_secret, mark_secret};

struct Memcheck;
impl ForEach for Memcheck {
    fn run<B: Backend>(&self, name: &str, b: B) {
        let b = With(b);
        for i in 0..8 {
            let mut seed = [i; 64];
            mark_secret(&mut seed);
            let mut m = [i; 32];
            mark_secret(&mut m);
            let found = findings(|| {
                let key = b.key_from_seed(&seed);
                assert!(!is_secret(&key.ek) && is_secret(&*key.private));
                let mut expanded = Public::ZERO;
                expanded.expand(b.0, &key.ek);
                let (mut c, k) = b.encapsulate_to(&expanded, &m);
                assert!(!is_secret(&c) && is_secret(&k));
                assert!(is_secret(&b.decapsulate_with(&key, &c)));
                c[5] ^= 1;
                assert!(is_secret(&b.decapsulate_with(&key, &c)));
            });
            assert_eq!(found, 0, "{name}, seed {i}");
        }
        println!("{name}: nothing found");
    }
}

#[test]
fn memcheck_every_backend() {
    for_each_backend(&Memcheck);
}
