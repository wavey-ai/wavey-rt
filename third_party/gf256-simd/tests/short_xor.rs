//! An XOR of few bytes does without the active level: finding and calling its
//! kernel would cost more than the XOR. A file of its own, because it shows in
//! the level still being undecided afterwards.

mod common;
use common::Rng;
use gf256_simd::*;

#[test]
fn short_xors_leave_the_level_undecided() {
    let mut rng = Rng(0x082E_FA98_EC4E_6C89);
    let (a, b) = (rng.bytes(128), rng.bytes(128));
    for len in 0..128 {
        let want: Vec<u8> = a[..len].iter().zip(&b).map(|(a, b)| a ^ b).collect();
        let mut d = a[..len].to_vec();
        xor_slice(&mut d, &b);
        assert_eq!(d, want);
    }
    assert!(!level_resolved());
    // From here on the level's kernel is worth the call.
    xor_slice(&mut a.clone(), &b);
    assert!(level_resolved());
}
