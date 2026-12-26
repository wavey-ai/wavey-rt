//! The limits of `tens.rs`, proved on ranges, and its results at the limits, checked
//! with AVX2 where the processor has it.

use super::{LooseTens, Tens, TightTens, LOOSE, TIGHT};
use crate::four::Four as _;
use crate::ranges::{Four, R};
use secret_bytes::Mask;

type OnRanges = Tens<Four>;

fn tight() -> TightTens<Four> {
    TightTens(core::array::from_fn(|i| Four([R::upto(TIGHT[i % 2]); 4])))
}

fn loose() -> LooseTens<Four> {
    LooseTens(core::array::from_fn(|i| Four([R::upto(LOOSE[i % 2]); 4])))
}

#[track_caller]
fn assert_within(limbs: &[Four; 10], bound: [u64; 2]) {
    for (i, l) in limbs.iter().enumerate() {
        for r in l.0 {
            assert!(r.hi <= bound[i % 2], "limb {i}: {r:?} > {}", bound[i % 2]);
        }
    }
}

/// Each operation, for all operands that its types allow, and a whole step of the
/// ladder: from points within the limits, the next points are within them too,
/// which proves it for every step.
#[test]
fn limits_hold() {
    let f = OnRanges::default_for_ranges();
    assert_within(&f.mul(loose(), loose()).0, TIGHT);
    assert_within(&f.sums_and_differences(tight()).0, LOOSE);
    assert_within(&f.middle(loose(), tight()).0, LOOSE);
    assert_within(&f.loose(tight()).0, LOOSE);
    let all_ones = [u64::MAX, u64::MAX, u64::MAX, u64::MAX >> 1];
    let from_words = f.load(&[all_ones; 4]);
    assert_within(&from_words.0, TIGHT);
    let next = crate::ladder::step(f, tight(), f.loose(from_words), Mask::NO);
    assert_within(&next.0, TIGHT);
    // A difference has no negative limb.
    for (i, two_p) in super::TWO_P.iter().enumerate() {
        assert!(u64::from(*two_p) >= TIGHT[i % 2]);
    }
}

/// The same for the fixed base (`edwards.rs`): an entry is at most 2^255 - 1 in each
/// number, and from a point within the limits, the sum with an entry and the double
/// are within them too, which proves it for every addition and doubling.
#[test]
fn limits_hold_for_the_fixed_base() {
    let f = OnRanges::default_for_ranges();
    assert_within(&f.tight(loose()).0, TIGHT);
    let all_ones = [u64::MAX, u64::MAX, u64::MAX, u64::MAX >> 1];
    let entry = f.loose(f.load(&[all_ones; 4]));
    assert_within(&crate::edwards::add_four(f, tight(), entry).0, TIGHT);
    assert_within(&crate::edwards::double_four(f, tight()).0, TIGHT);
}

impl OnRanges {
    fn default_for_ranges() -> Self {
        Tens(())
    }
}

/// The results at the limits are those of the reference.
#[cfg(target_arch = "x86_64")]
#[test]
fn results_at_the_limits() {
    use crate::lanes::avx2::{Avx2, Cpu};
    use crate::lanes::Wide;
    use crate::reference;
    let Some(cpu) = Cpu::detect() else {
        eprintln!("SKIPPED: no AVX2 here");
        return;
    };
    let f = Tens::<Avx2>(cpu);
    let mut seed = 5;
    let mut limbs = |bound: [u64; 2]| -> [[u64; 4]; 10] {
        core::array::from_fn(|i| {
            core::array::from_fn(|_| match reference::next(&mut seed) % 3 {
                0 => bound[i % 2],
                1 => bound[i % 2] - reference::next(&mut seed) % 64,
                _ => reference::next(&mut seed) % (bound[i % 2] + 1),
            })
        })
    };
    let value = |l: &[[u64; 4]; 10], lane: usize| {
        let limbs: [u64; 10] = core::array::from_fn(|i| l[i][lane]);
        reference::of_limbs(&limbs, &[26, 25])
    };
    let lanes = |l: &[[u64; 4]; 10]| l.map(|x| <Avx2 as Wide>::new(cpu, x));
    let out = |l: [Avx2; 10]| l.map(Wide::array);
    for _ in 0..2000 {
        let (a, b, t) = (limbs(LOOSE), limbs(LOOSE), limbs(TIGHT));
        let product = out(f.mul(LooseTens(lanes(&a)), LooseTens(lanes(&b))).0);
        let sums = out(f.sums_and_differences(TightTens(lanes(&t))).0);
        let middle = out(f.middle(LooseTens(lanes(&a)), TightTens(lanes(&t))).0);
        for lane in 0..4 {
            let (x, y) = (value(&a, lane), value(&b, lane));
            assert_eq!(value(&product, lane), reference::mul(&x, &y));
            let (t0, t1) = (value(&t, lane & 2), value(&t, lane | 1));
            let want = if lane % 2 == 0 {
                reference::add(&t0, &t1)
            } else {
                reference::sub(&t0, &t1)
            };
            assert_eq!(value(&sums, lane), want);
            let want = match lane {
                0 => value(&t, 1),
                1 => reference::add(&value(&t, 1), &reference::mul(&x, &[121_666, 0, 0, 0])),
                _ => reference::mul(&x, &x),
            };
            assert_eq!(value(&middle, lane), want, "lane {lane}");
        }
    }
}
