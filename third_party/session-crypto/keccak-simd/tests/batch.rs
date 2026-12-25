//! Several inputs at once give what each of them gives alone, and it does not
//! matter how input and output are divided.

use core::array::from_fn;
use keccak_simd::{
    sha3_256, sha3_256_batch, sha3_512, sha3_512_batch, shake128, shake128_batch, shake256,
    shake256_batch, Hash, Sha3_256, Sha3_512, Shake128, Shake128Batch, Shake256, Shake256Batch,
    State, Xof, XofBatch, SHAKE128_RATE, SHAKE256_RATE,
};

fn message(len: usize, start: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i + start) * 167 + (i >> 8)) as u8)
        .collect()
}

/// Every way to divide a message of up to three blocks in two, and in many.
#[test]
fn divided_input() {
    fn check<const RATE: usize, const LEN: usize>(one: fn(&[&[u8]], &mut [u8; LEN])) {
        for len in (0..=2 * RATE + 9)
            .step_by(5)
            .chain([RATE - 1, RATE, RATE + 1, 2 * RATE])
        {
            let m = message(len, len);
            let (mut whole, mut out) = ([0; LEN], [0; LEN]);
            one(&[&m], &mut whole);
            let mut hash = Hash::<RATE, LEN>::new();
            for cut in 0..=len {
                one(&[&m[..cut], &m[cut..]], &mut out);
                assert_eq!(out, whole, "{len} at {cut}");
                hash.absorb(&m[..cut]);
                hash.absorb(&[]);
                hash.absorb(&m[cut..]);
                // Which also makes it ready for the next one.
                hash.finish(&mut out);
                assert_eq!(out, whole, "{len} at {cut}");
            }
            for size in [1, 3, 7, 8, 9, 64] {
                m.chunks(size).for_each(|part| hash.absorb(part));
                hash.finish(&mut out);
                assert_eq!(out, whole, "{len} by {size}");
            }
        }
    }
    check::<136, 32>(sha3_256);
    check::<72, 64>(sha3_512);
}

#[test]
fn divided_output() {
    fn check<const RATE: usize>(one: fn(&[&[u8]], &mut [u8])) {
        let m = message(77, 3);
        let mut whole = vec![0; 3 * RATE + 11];
        one(&[&m], &mut whole);
        for size in 1..=whole.len() {
            let mut xof = Xof::<RATE>::new();
            m.chunks(size).for_each(|part| xof.absorb(part));
            let mut out = vec![0; whole.len()];
            for part in out.chunks_mut(size) {
                xof.squeeze(part);
                xof.squeeze(&mut []);
            }
            assert_eq!(out, whole, "by {size}");
        }
    }
    check::<SHAKE128_RATE>(shake128);
    check::<SHAKE256_RATE>(shake256);
}

#[test]
#[should_panic(expected = "absorb after squeeze")]
fn no_input_after_output() {
    let mut xof = Shake128::new();
    xof.squeeze(&mut []);
    xof.absorb(&[]);
}

#[test]
#[should_panic(expected = "squeeze before start")]
fn no_output_before_input() {
    Shake256Batch::<2>::new().squeeze([[0u8; 1]; 2].each_mut());
}

/// `L` bytes of input, of which the last `T` for each, and `M` bytes of output.
fn like_one<const N: usize, const S: usize, const T: usize, const L: usize, const M: usize>() {
    assert_eq!(S + T, L);
    let seed: [u8; S] = message(S, 5).try_into().unwrap();
    let last: [[u8; T]; N] = from_fn(|j| from_fn(|i| (j * 31 + i * 7 + 1) as u8));
    let seeded: [[u8; L]; N] = from_fn(|j| [&seed[..], &last[j]].concat().try_into().unwrap());
    let inputs: [[u8; L]; N] = from_fn(|j| message(L, 1000 * j).try_into().unwrap());

    fn streams<const RATE: usize, const N: usize, const M: usize>(
        one: fn(&[&[u8]], &mut [u8]),
        inputs: [&[u8]; N],
        start: impl Fn(&mut XofBatch<RATE, N>),
    ) {
        // Used before, for something else.
        let mut batch = XofBatch::<RATE, N>::new();
        batch.start([&[1; 200]; N]);
        batch.squeeze([[0; 5]; N].each_mut());
        start(&mut batch);
        let (mut a, mut b, mut c) = ([[0u8; M]; N], [[0u8; 1]; N], [[0u8; RATE]; N]);
        batch.squeeze(a.each_mut());
        batch.squeeze([[0; 0]; N].each_mut());
        batch.squeeze(b.each_mut());
        batch.squeeze(c.each_mut());
        for j in 0..N {
            let mut whole = vec![0; M + 1 + RATE];
            one(&[inputs[j]], &mut whole);
            assert!(whole == [&a[j][..], &b[j], &c[j]].concat(), "{N}: {j}, {M}");
        }
    }
    let (i, s) = (inputs.each_ref(), seeded.each_ref());
    streams::<SHAKE128_RATE, N, M>(shake128, i.map(|i| &i[..]), |b| b.start(i));
    streams::<SHAKE256_RATE, N, M>(shake256, i.map(|i| &i[..]), |b| b.start(i));
    streams::<SHAKE128_RATE, N, M>(shake128, s.map(|i| &i[..]), |b| {
        b.start_seeded(&seed, &last)
    });
    streams::<SHAKE256_RATE, N, M>(shake256, s.map(|i| &i[..]), |b| {
        b.start_seeded(&seed, &last)
    });

    let (mut all, mut one) = ([[0u8; M]; N], [0u8; M]);
    shake128_batch(i, all.each_mut());
    for (i, all) in i.iter().zip(&all) {
        shake128(&[&i[..]], &mut one);
        assert_eq!(*all, one);
    }
    shake256_batch(i, all.each_mut());
    for (i, all) in i.iter().zip(&all) {
        shake256(&[&i[..]], &mut one);
        assert_eq!(*all, one);
    }
    let (mut all, mut one) = ([[0; 32]; N], [0; 32]);
    sha3_256_batch(i, all.each_mut());
    for (i, all) in i.iter().zip(&all) {
        sha3_256(&[&i[..]], &mut one);
        assert_eq!(*all, one);
    }
    let (mut all, mut one) = ([[0; 64]; N], [0; 64]);
    sha3_512_batch(i, all.each_mut());
    for (i, all) in i.iter().zip(&all) {
        sha3_512(&[&i[..]], &mut one);
        assert_eq!(*all, one);
    }
}

/// The lengths that ML-KEM and ML-DSA use, and those around a word and a block.
fn lengths<const N: usize>() {
    // FIPS 203: SampleNTT (SHAKE128), PRF (SHAKE256) for eta 2 and 3.
    like_one::<N, 32, 2, 34, 504>();
    like_one::<N, 32, 1, 33, 128>();
    like_one::<N, 32, 1, 33, 192>();
    // FIPS 204: RejNTTPoly, RejBoundedPoly, ExpandMask.
    like_one::<N, 32, 2, 34, 840>();
    like_one::<N, 64, 2, 66, 272>();
    like_one::<N, 64, 2, 66, 640>();
    // The seed ends in the last bytes of a block, or its suffix is in two.
    like_one::<N, 0, 0, 0, 1>();
    like_one::<N, 0, 8, 8, 8>();
    like_one::<N, 71, 1, 72, 7>();
    like_one::<N, 135, 1, 136, 135>();
    like_one::<N, 136, 0, 136, 136>();
    like_one::<N, 135, 2, 137, 137>();
    like_one::<N, 130, 40, 170, 167>();
    like_one::<N, 167, 1, 168, 168>();
    like_one::<N, 3, 166, 169, 169>();
    like_one::<N, 336, 1, 337, 337>();
    // An encapsulation key of ML-KEM-768.
    like_one::<N, 1184, 0, 1184, 32>();
}

#[test]
fn batches_of_1_to_9_and_more() {
    lengths::<1>();
    lengths::<2>();
    lengths::<3>();
    lengths::<4>();
    lengths::<5>();
    lengths::<6>();
    lengths::<7>();
    lengths::<8>();
    lengths::<9>();
    lengths::<11>();
    lengths::<16>();
    lengths::<17>();
}

/// The two shortcuts of a batch are taken only where they may be: whole words are
/// copied as words, but not from the middle of one; and the states are not cleared
/// before the first input, but before any other, wherever in a block the output ended.
fn shortcuts<const RATE: usize, const N: usize>(one: fn(&[&[u8]], &mut [u8])) {
    fn check<const RATE: usize, const N: usize>(
        batch: &mut XofBatch<RATE, N>,
        one: fn(&[&[u8]], &mut [u8]),
        inputs: &[[u8; 40]; N],
        when: &str,
    ) {
        let mut out: [Vec<u8>; N] = from_fn(|_| Vec::new());
        macro_rules! squeeze {
            ($($len:expr)*) => {$(
                let mut now = [[0; $len]; N];
                batch.squeeze(now.each_mut());
                out.iter_mut().zip(&now).for_each(|(out, now)| out.extend(now));
            )*};
        }
        // From every byte of a word, and over the end of a block.
        squeeze!(1 8 16 1 24 8 1 8 1 8 1 8 1 8 1 8 1 8 RATE 8 RATE);
        for (j, (input, out)) in inputs.iter().zip(&out).enumerate() {
            let mut whole = vec![0; out.len()];
            one(&[input], &mut whole);
            assert!(*out == whole, "XofBatch<{RATE}, {N}>, {when}: {j}");
        }
    }
    let inputs = |start: usize| -> [[u8; 40]; N] {
        from_fn(|j| message(40, start + 1000 * j).try_into().unwrap())
    };
    let (before, now) = (inputs(1), inputs(77));
    // For the start from a seed: the same for all, but for the last byte.
    let last: [[u8; 1]; N] = from_fn(|j| [j as u8]);
    let seed: [u8; 39] = message(39, 5).try_into().unwrap();
    let seeded: [[u8; 40]; N] = from_fn(|j| [&seed[..], &last[j]].concat().try_into().unwrap());

    let mut batch = XofBatch::<RATE, N>::new();
    batch.start(now.each_ref());
    check(&mut batch, one, &now, "the first input");
    // How much output there was before the next input: whole blocks, too.
    for blocks in 0..3 {
        for more in [false, true] {
            let when = format!("after {blocks} blocks, and more: {more}");
            let use_before = |batch: &mut XofBatch<RATE, N>| {
                batch.start(before.each_ref());
                for _ in 0..blocks {
                    batch.squeeze([[0; RATE]; N].each_mut());
                }
                if more {
                    batch.squeeze([[0; 13]; N].each_mut());
                }
            };
            use_before(&mut batch);
            batch.start(now.each_ref());
            check(&mut batch, one, &now, &when);
            use_before(&mut batch);
            batch.start_seeded(&seed, &last);
            check(&mut batch, one, &seeded, &when);
        }
    }
}

#[test]
fn shortcuts_only_where_they_may_be() {
    shortcuts::<SHAKE128_RATE, 1>(shake128);
    shortcuts::<SHAKE256_RATE, 1>(shake256);
    shortcuts::<SHAKE128_RATE, 2>(shake128);
    shortcuts::<SHAKE256_RATE, 3>(shake256);
    shortcuts::<SHAKE128_RATE, 5>(shake128);
    shortcuts::<SHAKE256_RATE, 8>(shake256);
    shortcuts::<SHAKE128_RATE, 9>(shake128);
}

/// As ML-KEM may do it: different functions in one permutation.
#[test]
fn mixed_functions_in_one_batch() {
    let mut state = State::<4>::new();
    state.xor_last::<SHAKE128_RATE>(0, b"a matrix", 0x1F);
    state.xor_last::<SHAKE256_RATE>(1, b"some noise", 0x1F);
    state.xor_last::<136>(2, b"a hash", 0x06);
    state.xor_last::<72>(3, b"a long hash", 0x06);
    state.permute();
    let mut out = [[0u8; 168]; 4];
    for (j, out) in out.iter_mut().enumerate() {
        state.read(j, 0, out);
    }
    let mut one = [0; 168];
    shake128(&[b"a matrix"], &mut one);
    assert_eq!(out[0], one);
    shake256(&[b"some noise"], &mut one[..136]);
    assert_eq!(out[1][..136], one[..136]);
    let mut one = [0; 32];
    sha3_256(&[b"a hash"], &mut one);
    assert_eq!(out[2][..32], one);
    let mut one = [0; 64];
    sha3_512(&[b"a long hash"], &mut one);
    assert_eq!(out[3][..64], one);
    let part = std::panic::catch_unwind(|| State::<4>::new().xor(4, 0, &[]));
    assert!(part.is_err());
    let part = std::panic::catch_unwind(|| State::<1>::new().xor(0, 190, &[0; 11]));
    assert!(part.is_err());
}

#[test]
fn says_nothing() {
    let text = format!(
        "{:?} {:?} {:?} {:?} {:?} {:?} {:?}",
        State::<2>::new(),
        Shake128::new(),
        Shake256::new(),
        Sha3_256::new(),
        Sha3_512::new(),
        Shake128Batch::<4>::new(),
        Shake256Batch::<8>::new()
    );
    assert_eq!(
        text,
        "State<2>(..) Xof<168>(..) Xof<136>(..) Hash<136, 32>(..) Hash<72, 64>(..) \
         XofBatch<168, 4>(..) XofBatch<136, 8>(..)"
    );
}
