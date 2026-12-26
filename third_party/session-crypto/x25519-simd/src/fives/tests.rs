//! The limits of `fives.rs`, proved on ranges, and its results at the limits, checked
//! with AVX-512 IFMA where the processor has it.

use super::{FiveLimbs, Fives, TIGHT};
use crate::four::Four as _;
use crate::ranges::{Four, R};
use secret_bytes::Mask;

type OnRanges = Fives<Four>;

fn tight() -> FiveLimbs<Four> {
    FiveLimbs([Four([R::upto(TIGHT); 4]); 5])
}

#[track_caller]
fn assert_within(limbs: &[Four; 5], bound: u64) {
    for (i, l) in limbs.iter().enumerate() {
        for r in l.0 {
            assert!(r.hi <= bound, "limb {i}: {r:?} > {bound}");
        }
    }
}

/// Each operation, for all operands that its types allow, and a whole step of the
/// ladder: from points within the limits, the next points are within them too,
/// which proves it for every step.
#[test]
fn limits_hold() {
    let f = OnRanges::default_for_ranges();
    // One type for both: the multiplication takes no more than 52 bits.
    const { assert!(TIGHT < 1 << 52) };
    assert_within(&f.mul(tight(), tight()).0, TIGHT);
    assert_within(&f.sums_and_differences(tight()).0, TIGHT);
    assert_within(&f.middle(tight(), tight()).0, TIGHT);
    let all_ones = [u64::MAX, u64::MAX, u64::MAX, u64::MAX >> 1];
    let from_words = f.load(&[all_ones; 4]);
    assert_within(&from_words.0, TIGHT);
    let next = crate::ladder::step(f, tight(), f.loose(from_words), Mask::NO);
    assert_within(&next.0, TIGHT);
    // A difference has no negative limb.
    for two_p in super::TWO_P {
        assert!(two_p >= TIGHT);
    }
}

/// The same for the fixed base (`edwards.rs`): an entry is at most 2^255 - 1 in each
/// number, and from a point within the limits, the sum with an entry and the double
/// are within them too, which proves it for every addition and doubling.
#[test]
fn limits_hold_for_the_fixed_base() {
    let f = OnRanges::default_for_ranges();
    let all_ones = [u64::MAX, u64::MAX, u64::MAX, u64::MAX >> 1];
    let entry = f.loose(f.load(&[all_ones; 4]));
    assert_within(&crate::edwards::add_four(f, tight(), entry).0, TIGHT);
    assert_within(&crate::edwards::double_four(f, tight()).0, TIGHT);
}

impl OnRanges {
    fn default_for_ranges() -> Self {
        Fives(())
    }
}

/// The results at the limits are those of the reference.
#[cfg(target_arch = "x86_64")]
#[test]
fn results_at_the_limits() {
    use crate::lanes::ifma::{Cpu, Ifma};
    use crate::lanes::Words;
    use crate::reference;
    let Some(cpu) = Cpu::detect() else {
        eprintln!("SKIPPED: no AVX-512 IFMA here");
        return;
    };
    let f = Fives::<Ifma>(cpu);
    let mut seed = 5;
    let mut limbs = |bound: u64| -> [[u64; 4]; 5] {
        core::array::from_fn(|_| {
            core::array::from_fn(|_| match reference::next(&mut seed) % 3 {
                0 => bound,
                1 => bound - reference::next(&mut seed) % 64,
                _ => reference::next(&mut seed) % (bound + 1),
            })
        })
    };
    let value = |l: &[[u64; 4]; 5], lane: usize| {
        let limbs: [u64; 5] = core::array::from_fn(|i| l[i][lane]);
        reference::of_limbs(&limbs, &[51])
    };
    let lanes = |l: &[[u64; 4]; 5]| l.map(|x| <Ifma as Words>::new(cpu, x));
    let out = |l: [Ifma; 5]| l.map(Words::array);
    for _ in 0..2000 {
        let (a, b, t) = (limbs(TIGHT), limbs(TIGHT), limbs(TIGHT));
        let product = out(f.mul(FiveLimbs(lanes(&a)), FiveLimbs(lanes(&b))).0);
        let sums = out(f.sums_and_differences(FiveLimbs(lanes(&t))).0);
        let middle = out(f.middle(FiveLimbs(lanes(&a)), FiveLimbs(lanes(&t))).0);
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
