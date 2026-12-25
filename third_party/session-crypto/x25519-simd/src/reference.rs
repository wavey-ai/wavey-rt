//! For the tests: numbers modulo p in the plainest way, four words of 64 bits below
//! p, and the multiplication by the school method. Slow, and short enough to be read
//! at a glance.

/// p = 2^255 - 19.
pub(crate) const P: [u64; 4] = [
    0xffff_ffff_ffff_ffed,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0x7fff_ffff_ffff_ffff,
];

/// `a >= b`
fn at_least(a: &[u64; 4], b: &[u64; 4]) -> bool {
    for i in (0..4).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

fn minus(a: &mut [u64; 4], b: &[u64; 4]) {
    let mut borrow = 0;
    for i in 0..4 {
        let (d, b1) = a[i].overflowing_sub(b[i]);
        let (d, b2) = d.overflowing_sub(borrow);
        a[i] = d;
        borrow = u64::from(b1 | b2);
    }
    assert_eq!(borrow, 0);
}

/// The number of `x` words modulo p, any number of words: 2^256 = 38.
pub(crate) fn reduce(x: &[u64]) -> [u64; 4] {
    let mut x = x.to_vec();
    while x.len() > 4 {
        // high·2^256 + low = 38·high + low
        let high = x.split_off(4);
        let mut carry = 0u128;
        for (i, h) in high.iter().enumerate() {
            let mut sum = u128::from(*h) * 38 + carry;
            if i < x.len() {
                sum += u128::from(x[i]);
                x[i] = sum as u64;
            } else {
                x.push(sum as u64);
            }
            carry = sum >> 64;
        }
        let mut i = high.len();
        while carry != 0 {
            if i == x.len() {
                x.push(0);
            }
            let sum = u128::from(x[i]) + carry;
            x[i] = sum as u64;
            carry = sum >> 64;
            i += 1;
        }
    }
    x.resize(4, 0);
    let mut x: [u64; 4] = x.try_into().unwrap();
    while at_least(&x, &P) {
        minus(&mut x, &P);
    }
    x
}

/// `a·b mod p`
pub(crate) fn mul(a: &[u64; 4], b: &[u64; 4]) -> [u64; 4] {
    let mut product = [0u64; 8];
    for i in 0..4 {
        let mut carry = 0u128;
        for j in 0..4 {
            let t = u128::from(a[i]) * u128::from(b[j]) + u128::from(product[i + j]) + carry;
            product[i + j] = t as u64;
            carry = t >> 64;
        }
        product[i + 4] = carry as u64;
    }
    reduce(&product)
}

/// `a + b mod p`
pub(crate) fn add(a: &[u64; 4], b: &[u64; 4]) -> [u64; 4] {
    let mut sum = [0u64; 5];
    let mut carry = 0u128;
    for i in 0..4 {
        let t = u128::from(a[i]) + u128::from(b[i]) + carry;
        sum[i] = t as u64;
        carry = t >> 64;
    }
    sum[4] = carry as u64;
    reduce(&sum)
}

/// `a - b mod p`
pub(crate) fn sub(a: &[u64; 4], b: &[u64; 4]) -> [u64; 4] {
    let mut minus_b = P;
    minus(&mut minus_b, &reduce(b));
    add(a, &minus_b)
}

/// The number of limbs of `bits` bits each, the lowest first: Σ l[i]·2^(bits·i).
pub(crate) fn of_limbs(limbs: &[u64], bits: &[u32]) -> [u64; 4] {
    let mut sum = [0u64; 6];
    let mut at = 0;
    for (l, b) in limbs.iter().zip(bits.iter().cycle()) {
        // l·2^at, added in
        let (word, shift) = (at / 64, at % 64);
        let wide = u128::from(*l) << shift;
        let mut carry = 0u128;
        for (i, part) in [wide as u64, (wide >> 64) as u64].into_iter().enumerate() {
            let t = u128::from(sum[word + i]) + u128::from(part) + carry;
            sum[word + i] = t as u64;
            carry = t >> 64;
        }
        let mut i = word + 2;
        while carry != 0 {
            let t = u128::from(sum[i]) + carry;
            sum[i] = t as u64;
            carry = t >> 64;
            i += 1;
        }
        at += *b as usize;
    }
    reduce(&sum)
}

/// Numbers to try: small, large, and near p, 2p and the powers of two, and some
/// that look random, from `seed`.
pub(crate) fn interesting(seed: u64) -> Vec<[u64; 4]> {
    let mut all = vec![
        [0; 4],
        [1, 0, 0, 0],
        [2, 0, 0, 0],
        [19, 0, 0, 0],
        P,
        [u64::MAX; 4],
    ];
    let mut below = P;
    minus(&mut below, &[1, 0, 0, 0]);
    all.push(below);
    let mut x = seed;
    for _ in 0..40 {
        all.push(core::array::from_fn(|_| {
            // splitmix64
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }));
    }
    all
}

/// The same in a word of 64 bits: splitmix64, for random numbers in tests.
pub(crate) fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}
