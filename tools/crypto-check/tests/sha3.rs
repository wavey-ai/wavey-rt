//! `keccak-simd` against RustCrypto `sha3`.

use crypto_check::{below, random, random_vec, rounds};
use keccak_simd::{sha3_256, sha3_512, shake128, shake128_batch, shake256, shake256_batch};
use sha3::digest::{Digest, ExtendableOutput, XofReader};

fn xof<X: ExtendableOutput + Default>(input: &[u8], len: usize) -> Vec<u8> {
    let mut out = vec![0; len];
    let mut hasher = X::default();
    hasher.update(input);
    hasher.finalize_xof().read(&mut out);
    out
}

#[test]
fn the_same_bytes() {
    for round in 0..rounds(20_000) {
        let input = random_vec(if round % 2 == 0 {
            below(300)
        } else {
            below(3000)
        });
        let (one, two) = input.split_at(below(input.len() + 1));
        let mut hash = [0; 32];
        sha3_256(&[one, two], &mut hash);
        assert_eq!(hash[..], sha3::Sha3_256::digest(&input)[..]);
        let mut hash = [0; 64];
        sha3_512(&[one, two], &mut hash);
        assert_eq!(hash[..], sha3::Sha3_512::digest(&input)[..]);

        let mut out = vec![0; below(1000)];
        shake128(&[one, two], &mut out);
        assert_eq!(out, xof::<sha3::Shake128>(&input, out.len()));
        shake256(&[one, two], &mut out);
        assert_eq!(out, xof::<sha3::Shake256>(&input, out.len()));
    }
    several_at_once::<34, 504>();
    several_at_once::<33, 128>();
    several_at_once::<33, 136>();
    several_at_once::<0, 1>();
    several_at_once::<167, 168>();
    several_at_once::<168, 169>();
    several_at_once::<135, 272>();
    several_at_once::<136, 137>();
    several_at_once::<1000, 1000>();
}

/// Seven, which no register has room for: every width of the vectors gets its turn.
fn several_at_once<const L: usize, const M: usize>() {
    for _ in 0..rounds(200) {
        let inputs: [[u8; L]; 7] = std::array::from_fn(|_| random());
        let mut outs = [[0; M]; 7];
        shake128_batch(inputs.each_ref(), outs.each_mut());
        for (input, out) in inputs.iter().zip(&outs) {
            assert!(out[..] == xof::<sha3::Shake128>(input, M));
        }
        shake256_batch(inputs.each_ref(), outs.each_mut());
        for (input, out) in inputs.iter().zip(&outs) {
            assert!(out[..] == xof::<sha3::Shake256>(input, M));
        }
    }
}
