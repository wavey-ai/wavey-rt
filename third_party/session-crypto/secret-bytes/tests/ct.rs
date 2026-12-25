//! That comparing and selecting give the right answers. That they do so in
//! constant time is for `memcheck.rs`.

use secret_bytes::{Mask, Word};

const NUMBERS: [u64; 13] = [
    0,
    1,
    2,
    0x7F,
    0x80,
    0xFF,
    0x1_0000,
    0x7FFF_FFFF_FFFF_FFFF,
    0x8000_0000_0000_0000,
    0x8000_0000_0000_0001,
    0xFFFF_FFFF_0000_0000,
    u64::MAX - 1,
    u64::MAX,
];

#[test]
fn numbers() {
    for a in NUMBERS {
        assert_eq!(Mask::is_zero(a).declassify(), a == 0);
        assert_eq!(Mask::from_bit(a).declassify(), a % 2 == 1);
        for b in NUMBERS {
            assert_eq!(Mask::equal(a, b).declassify(), a == b, "{a} {b}");
            assert_eq!(Mask::less(a, b).declassify(), a < b, "{a} {b}");
        }
    }
}

#[test]
fn logic() {
    for a in [false, true] {
        for b in [false, true] {
            let (x, y) = (Mask::from_bit(a.into()), Mask::from_bit(b.into()));
            assert_eq!((x & y).declassify(), a & b);
            assert_eq!((x | y).declassify(), a | b);
            assert_eq!((!x).declassify(), !a);
        }
        let all = if a { u64::MAX } else { 0 };
        assert_eq!(Mask::from_bit(a.into()).to_bits(), all);
    }
    assert!(Mask::YES.declassify() && !Mask::NO.declassify());
    assert_eq!(format!("{:?}{:?}", Mask::YES, Mask::NO), "Mask(..)Mask(..)");
}

/// Every length to 100, and a difference in any single bit.
#[test]
fn bytes() {
    let a: Vec<u8> = (0..100u8).map(|i| i.wrapping_mul(37) | 1).collect();
    for len in 0..=a.len() {
        // At another alignment.
        let mut b = [&[0], &a[..len]].concat();
        let b = &mut b[1..];
        assert!(Mask::equal_bytes(&a[..len], b).declassify());
        assert_eq!(Mask::all_zero(b).declassify(), len == 0);
        let mut zeroes = vec![0; len];
        assert!(Mask::all_zero(&zeroes).declassify());
        for bit in 0..8 * len {
            b[bit / 8] ^= 1 << (bit % 8);
            assert!(
                !Mask::equal_bytes(&a[..len], b).declassify(),
                "{len}: {bit}"
            );
            b[bit / 8] ^= 1 << (bit % 8);
            zeroes[bit / 8] ^= 1 << (bit % 8);
            assert!(!Mask::all_zero(&zeroes).declassify(), "{len}: {bit}");
            zeroes[bit / 8] = 0;
        }
        if len > 0 {
            assert!(!Mask::equal_bytes(&a[..len], &a[..len - 1]).declassify());
        }
    }
}

fn words<W: Word + PartialEq + std::fmt::Debug>(of: impl Fn(u64) -> W) {
    let a: Vec<W> = NUMBERS.iter().map(|x| of(*x)).collect();
    let b: Vec<W> = NUMBERS.iter().map(|x| of(x.wrapping_mul(77) ^ 5)).collect();
    for yes in [false, true] {
        let mask = Mask::from_bit(yes.into());
        for (a, b) in a.iter().zip(&b) {
            assert_eq!(mask.select(*a, *b), if yes { *a } else { *b });
        }
        let mut to = b.clone();
        mask.assign(&mut to, &a);
        assert_eq!(&to, if yes { &a } else { &b });
        let (mut x, mut y) = (a.clone(), b.clone());
        mask.swap(&mut x, &mut y);
        assert_eq!((&x, &y), if yes { (&b, &a) } else { (&a, &b) });
    }
    let table = [[a[1], a[4]], [a[5], a[7]], [a[12], a[2]]];
    for i in [0, 1, 2, 3, 100, u64::MAX] {
        let mut row = [a[12]; 2];
        Mask::look_up(&table, i, &mut row);
        assert_eq!(row, table.get(i as usize).copied().unwrap_or([a[0]; 2]));
    }
}

#[test]
fn every_kind_of_word() {
    words(|x| x as u8);
    words(|x| x as u16);
    words(|x| x as u32);
    words(|x| x);
    words(|x| x as usize);
    words(|x| x as i8);
    words(|x| x as i16);
    words(|x| x as i32);
    words(|x| x as i64);
    words(|x| x as isize);
}

#[test]
fn lengths_have_to_match() {
    assert!(std::panic::catch_unwind(|| Mask::YES.assign(&mut [1u8, 2], &[3])).is_err());
    assert!(std::panic::catch_unwind(|| Mask::NO.swap(&mut [1u8], &mut [3, 4])).is_err());
}
