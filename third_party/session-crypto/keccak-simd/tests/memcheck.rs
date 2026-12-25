//! No branch and no address depends on what is hashed, says valgrind. Run it with
//! `tools/memcheck.sh keccak-simd`; in a normal build there is nothing here.
#![cfg(secret_bytes_memcheck)]

use keccak_simd::{
    sha3_256, sha3_512, sha3_512_batch, shake128, shake256, Shake128Batch, Shake256Batch,
};
use secret_bytes::memcheck::{findings, is_secret, mark_secret};

#[test]
fn one_input() {
    let mut message = [3u8; 500];
    mark_secret(&mut message);
    for len in [0, 1, 7, 33, 64, 71, 72, 135, 136, 137, 168, 500] {
        let (mut a, mut b, mut c) = ([0; 32], [0; 64], [0; 341]);
        let found = findings(|| {
            let parts = [&message[..len / 3], &message[len / 3..len]];
            sha3_256(&parts, &mut a);
            sha3_512(&parts, &mut b);
            shake128(&parts, &mut c[..170]);
            shake256(&parts, &mut c[170..]);
        });
        assert_eq!(found, 0, "{len}");
        assert_eq!([is_secret(&a), is_secret(&b), is_secret(&c)], [len > 0; 3]);
    }
}

fn batch<const N: usize>() {
    let mut seed = [3u8; 64];
    mark_secret(&mut seed);
    let last = core::array::from_fn(|j| [j as u8, 0]);
    let (mut a, mut b, mut c) = ([[0u8; 640]; N], [[0u8; 504]; N], [[0; 64]; N]);
    let found = findings(|| {
        let mut streams = Shake256Batch::<N>::new();
        streams.start_seeded(&seed, &last);
        streams.squeeze(a.each_mut());
        let mut streams = Shake128Batch::<N>::new();
        streams.start([&seed; N]);
        streams.squeeze(b.each_mut());
        sha3_512_batch([&seed; N], c.each_mut());
    });
    assert_eq!(found, 0, "{N}");
    assert!(is_secret(&a[N - 1]) && is_secret(&b[N - 1]) && is_secret(&c[N - 1]));
}

#[test]
fn batches() {
    batch::<1>();
    batch::<3>();
    batch::<4>();
    batch::<7>();
    batch::<8>();
    batch::<9>();
}
