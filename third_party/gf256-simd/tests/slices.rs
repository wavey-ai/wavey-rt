//! The public slice functions at every level this CPU supports, against the
//! bit-by-bit reference, plus the documented rules for lengths.
//!
//! One test function: the active level is global, so the levels are walked
//! once and everything is checked under each.

mod common;
use common::{slow_mul, slow_sum, Rng};
use gf256_simd::*;

#[test]
fn every_function_at_every_level() {
    let mut rng = Rng(0x243F_6A88_85A3_08D3);
    let pool: Vec<Vec<u8>> = (0..70).map(|_| rng.bytes(9000)).collect();
    let mut ran = Vec::new();
    for lv in supported_levels() {
        assert!(set_level(lv), "{lv:?} is supported but was refused");
        assert_eq!(level(), lv);
        ran.push(lv.name());
        products(&pool);
        lengths(&pool);
        length_rules();
        sums(&pool, &mut rng);
        blocks(&mut rng);
    }
    println!("levels run: {ran:?}");
    for &lv in Level::ALL.iter().filter(|l| !l.is_supported()) {
        let before = level();
        assert!(!set_level(lv), "{lv:?} is not supported but was accepted");
        assert_eq!(level(), before);
    }
}

/// All 65,536 products through every one-source function.
fn products(pool: &[Vec<u8>]) {
    let all: Vec<u8> = (0..=255).collect();
    for c in 0..=255u8 {
        let want: Vec<u8> = all.iter().map(|&x| slow_mul(x, c)).collect();
        let mut d = pool[0][..256].to_vec();
        mul_copy(&mut d, &all, c);
        assert_eq!(d, want);
        let mut d = all.clone();
        mul_assign(&mut d, c);
        assert_eq!(d, want);
        let mut d = pool[1][..256].to_vec();
        mul_add(&mut d, &all, c);
        xor_slice(&mut d, &pool[1][..256]);
        assert_eq!(d, want);
    }
}

/// Every length up to 600 (all tails of all vector widths, with and without
/// whole steps before them) and some large ones, at shifting alignments.
fn lengths(pool: &[Vec<u8>]) {
    for len in (0..=600).chain([1023, 1316, 1456, 4096, 8191]) {
        let (a, b) = (len % 17, len % 5);
        let src = &pool[0][a..a + len];
        let base = &pool[1][b..b + len];
        for c in [1u8, 2, 0x8E] {
            let mut d = base.to_vec();
            mul_add(&mut d, src, c);
            assert_eq!(d, slow_sum(base, &[src], &[c]), "len={len} c={c}");
        }
        let mut d = base.to_vec();
        xor_slice(&mut d, src);
        assert!(d.iter().zip(base).zip(src).all(|((d, b), s)| *d == b ^ s));
    }
}

/// What the documentation says about slices of different lengths.
fn length_rules() {
    let s = [7u8; 40];
    // One source: only the common prefix is touched, whichever slice is the
    // longer one. Coefficients 0 and 1 have branches of their own, and so do
    // short and long slices.
    let long = [7u8; 400];
    for c in [0u8, 1, 3] {
        for (dst_len, src_len) in [(50, 40), (30, 40), (400, 390), (390, 400)] {
            let (src, n) = (&long[..src_len], src_len.min(dst_len));
            let what = format!("c={c} dst {dst_len} src {src_len}");
            let mut d = vec![0xAAu8; dst_len];
            mul_copy(&mut d, src, c);
            assert!(d[..n].iter().all(|&b| b == slow_mul(7, c)), "{what}");
            assert!(d[n..].iter().all(|&b| b == 0xAA), "{what}");
            let mut d = vec![0xAAu8; dst_len];
            mul_add(&mut d, src, c);
            assert!(d[..n].iter().all(|&b| b == 0xAA ^ slow_mul(7, c)), "{what}");
            assert!(d[n..].iter().all(|&b| b == 0xAA), "{what}");
            if c == 1 {
                let mut x = vec![0xAAu8; dst_len];
                xor_slice(&mut x, src);
                assert_eq!(x, d, "{what}");
            }
        }
    }
    // Sums: short sources are zero-padded, long ones cut, extras ignored.
    let mut d = [0xAAu8; 50];
    mul_sum_copy(&mut d, &[&s, &[1; 99]], &[3, 5, 9, 9]);
    assert_eq!(&d[..40], &[mul(7, 3) ^ 5; 40]);
    assert_eq!(&d[40..], &[5; 10]);
    mul_sum_copy(&mut d, &[&s, &s], &[]);
    assert_eq!(d, [0; 50], "no terms: zero");
    let mut d = [0xAAu8; 50];
    mul_sum_add(&mut d, &[], &[1, 2]);
    assert_eq!(d, [0xAA; 50], "no terms: unchanged");
    // Nothing to do.
    mul_sum_copy(&mut [], &[&s], &[1]);
    mul_sum_add(&mut [], &[&s], &[1]);
    mul_copy(&mut [], &s, 2);
    mul_add(&mut d, &[], 2);
    mul_assign(&mut [], 2);
    xor_slice(&mut [], &[]);
    assert_eq!(d, [0xAA; 50]);
}

/// Sums of 0 to 70 sources, equal and mixed lengths, any coefficients.
fn sums(pool: &[Vec<u8>], rng: &mut Rng) {
    for round in 0..400 {
        let n = if round < 142 {
            round / 2
        } else {
            rng.below(71)
        };
        let len = match round % 5 {
            0 => rng.below(200),
            1 => 1316,
            2 => 512 + rng.below(64),
            3 => rng.below(1500),
            _ => rng.below(5000),
        };
        let srcs: Vec<&[u8]> = (0..n)
            .map(|k| {
                let at = rng.below(64);
                let l = if round % 2 == 0 || rng.below(4) != 0 {
                    len
                } else {
                    rng.below(2 * len + 1)
                };
                &pool[k][at..(at + l).min(9000)]
            })
            .collect();
        let coeffs: Vec<u8> = (0..n)
            .map(|_| match rng.below(8) {
                0 => 0,
                1 => 1,
                _ => rng.byte(),
            })
            .collect();
        let base = rng.bytes(len);
        let mut d = base.clone();
        mul_sum_add(&mut d, &srcs, &coeffs);
        assert!(d == slow_sum(&base, &srcs, &coeffs), "add n={n} len={len}");
        let mut d = base;
        mul_sum_copy(&mut d, &srcs, &coeffs);
        assert!(
            d == slow_sum(&vec![0; len], &srcs, &coeffs),
            "copy n={n} len={len}"
        );
    }
}

fn blocks(rng: &mut Rng) {
    for n in [0usize, 1, 2, 7, 64, 300] {
        let terms: Vec<(u8, [u8; 16])> = (0..n)
            .map(|_| (rng.byte(), std::array::from_fn(|_| rng.byte())))
            .collect();
        let init: [u8; 16] = std::array::from_fn(|_| rng.byte());
        let mut want = init;
        for (c, b) in &terms {
            for (w, &b) in want.iter_mut().zip(b) {
                *w ^= slow_mul(b, *c);
            }
        }
        let mut acc = init;
        mul_add_16_sum(&mut acc, terms.iter().copied());
        assert_eq!(acc, want);
        let mut acc = init;
        for (c, b) in &terms {
            mul_add_16(&mut acc, b, *c);
        }
        assert_eq!(acc, want);
    }
}
