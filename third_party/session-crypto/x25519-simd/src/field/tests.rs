//! The limits of `field.rs`, proved, and its results, checked.

use crate::ranges::{R, R128};
use crate::reference;

/// The arithmetic of `field.rs` once more, on ranges.
mod on_ranges {
    use super::super::{A24, MASK, TWO_P};
    use crate::ranges::{R, R128};

    fn wide(a: impl Into<R>, b: impl Into<R>) -> R128 {
        a.into().wide(b)
    }
    fn low(x: R128) -> R {
        x.low_word() >> 13
    }
    fn high(x: R128) -> R {
        x.above(64)
    }

    arithmetic!([] R, R128);
}

use on_ranges::{Fe, Loose};

const TIGHT: u64 = super::TIGHT;
const LOOSE: u64 = super::LOOSE;

fn fe() -> Fe {
    Fe([R::upto(TIGHT); 5])
}
fn loose() -> Loose {
    Loose([R::upto(LOOSE); 5])
}

#[track_caller]
fn assert_tight(x: &Fe) {
    for l in x.0 {
        assert!(l.hi <= TIGHT, "{l:?} > TIGHT");
    }
}

#[track_caller]
fn assert_loose(x: &Loose) {
    for l in x.0 {
        assert!(l.hi <= LOOSE, "{l:?} > LOOSE");
    }
}

/// Every operation, for all operands that its types allow: no overflow, nothing
/// below zero, and a result within the limits of its type.
#[test]
fn limits_hold() {
    assert_loose(&fe().loose());
    assert_loose(&fe().add(&fe()));
    assert_loose(&fe().sub(&fe()));
    assert_loose(&fe().add_a24_times(&loose()));
    assert_tight(&loose().tight());
    assert_tight(&loose().mul(&loose()));
    assert_tight(&loose().square());
    // That `sub` gives no negative limb: the limbs of 2·p are at least `TIGHT`.
    for l in super::TWO_P {
        assert!(l >= TIGHT);
    }
}

/// Where a number is made from limbs that did not come from the arithmetic.
#[test]
fn limits_of_what_comes_from_elsewhere() {
    // `Fe::from_words`, through which the table comes in too, and the constants: each
    // limb has 51 bits.
    const { assert!(super::MASK <= TIGHT) };
    // Zero minus a number of such limbs, 2·p minus them. (The table's entries are
    // negated in words, before `Fe::from_words`: `edwards::look_up`.)
    assert!(super::TWO_P.iter().all(|l| *l <= LOOSE));
    // `to_scalars` of the ten limbs: two limbs of `tens::TIGHT` in one.
    const { assert!(crate::tens::TIGHT[0] + (crate::tens::TIGHT[1] << 26) <= LOOSE) };
    // `to_scalars` of the five limbs of `fives.rs`.
    const { assert!(crate::fives::TIGHT <= LOOSE) };
}

/// Limbs to try, from the bound of the type down.
fn limbs(bound: u64, seed: &mut u64) -> Vec<[u64; 5]> {
    let mut all = vec![
        [bound; 5],
        [0; 5],
        [bound, 0, bound, 0, bound],
        [0, bound, 0, bound, 0],
    ];
    all.push([super::MASK; 5]);
    for _ in 0..200 {
        all.push(core::array::from_fn(|_| match reference::next(seed) % 4 {
            0 => bound,
            1 => bound - reference::next(seed) % 1024,
            _ => reference::next(seed) % (bound + 1),
        }));
    }
    all
}

fn value(limbs: &[u64; 5]) -> [u64; 4] {
    reference::of_limbs(limbs, &[51])
}

/// The results at and near the limits are those of the reference.
#[test]
fn results_at_the_limits() {
    use super::{Fe, Loose};
    let mut seed = 1;
    let (tight, loose) = (limbs(TIGHT, &mut seed), limbs(LOOSE, &mut seed));
    for (i, a) in loose.iter().enumerate() {
        let b = &loose[(i * 7 + 3) % loose.len()];
        let (x, y) = (Loose(*a), Loose(*b));
        assert_eq!(value(&x.mul(&y).0), reference::mul(&value(a), &value(b)));
        assert_eq!(value(&x.square().0), reference::mul(&value(a), &value(a)));
        assert_eq!(value(&x.tight().0), value(a));
    }
    for (i, a) in tight.iter().enumerate() {
        let b = &tight[(i * 5 + 1) % tight.len()];
        let e = &loose[i % loose.len()];
        let (x, y) = (Fe(*a), Fe(*b));
        assert_eq!(value(&x.add(&y).0), reference::add(&value(a), &value(b)));
        assert_eq!(value(&x.sub(&y).0), reference::sub(&value(a), &value(b)));
        let scaled = reference::mul(&value(e), &[121_665, 0, 0, 0]);
        assert_eq!(
            value(&x.add_a24_times(&Loose(*e)).0),
            reference::add(&value(a), &scaled)
        );
        // The canonical form.
        assert_eq!(x.to_words(), value(a));
    }
}

/// `from_words` and `to_words`, around p and 2^255, where the reduction decides.
#[test]
fn words() {
    use super::Fe;
    for x in reference::interesting(2) {
        let fe = Fe::from_words(&x);
        let mut low = x;
        low[3] &= u64::MAX >> 1;
        assert_eq!(fe.to_words(), reference::reduce(&low));
        assert!(fe.0.iter().all(|l| *l <= super::MASK));
    }
    // Every number from p - 51 to p + 8211, with all that is more than p in limb 0, as
    // far as the type allows: where the canonical form is p less, or not.
    let p_limbs = [
        super::MASK - 18,
        super::MASK,
        super::MASK,
        super::MASK,
        super::MASK,
    ];
    let (first, last) = (p_limbs[0] - 51, TIGHT);
    assert_eq!((p_limbs[0] - first, last - p_limbs[0]), (51, 8211));
    for l0 in first..=last {
        let mut fe = Fe(p_limbs);
        fe.0[0] = l0;
        assert_eq!(fe.to_words(), value(&fe.0), "{l0:x}");
    }
    // Every number from 2^255 - 60 to 2^255 + 199, with the excess in limb 0.
    let one_more = super::MASK + 1;
    for d in 0..260 {
        let mut full = [super::MASK; 5];
        full[0] = one_more - 60 + d;
        assert_eq!(Fe(full).to_words(), value(&full), "{d}");
    }
    // 2^255 to 2^255 + 199 once more with it in each of the others: 2^51 in that limb,
    // nothing but the small number below it, and full limbs above.
    for (small, limb) in (0..200).flat_map(|small| (1..5).map(move |limb| (small, limb))) {
        let mut l = [0; 5];
        l[0] = small;
        l[limb] = one_more;
        l[limb + 1..].fill(super::MASK);
        assert_eq!(value(&l), [19 + small, 0, 0, 0]);
        assert_eq!(Fe(l).to_words(), value(&l), "{small} {limb}");
    }
    // The highest limb from 2^51 - 33 to its limit, the others full.
    for l4 in super::MASK - 32..=TIGHT {
        let mut full = [super::MASK; 5];
        full[4] = l4;
        assert_eq!(Fe(full).to_words(), value(&full), "{l4:x}");
    }
    // All limbs at their limit.
    assert_eq!(Fe([TIGHT; 5]).to_words(), value(&[TIGHT; 5]));
}

/// 1/x, and 0 for 0.
#[test]
fn invert() {
    use super::Fe;
    for x in reference::interesting(3) {
        let fe = Fe::from_words(&x);
        let inverse = fe.invert().to_words();
        let mut low = x;
        low[3] &= u64::MAX >> 1;
        let product = reference::mul(&inverse, &reference::reduce(&low));
        let zero = reference::reduce(&low) == [0; 4];
        assert_eq!(product, if zero { [0; 4] } else { [1, 0, 0, 0] });
    }
}

/// The ranges themselves: what they say of a sum and a product is so.
#[test]
fn ranges_are_sound() {
    let mut seed = 9;
    for _ in 0..10_000 {
        let (a, b) = (
            reference::next(&mut seed) >> 12,
            reference::next(&mut seed) >> 12,
        );
        let (ra, rb) = (R::new(a / 2, a), R::new(b / 3, b));
        let (x, y) = (a / 2 + (a - a / 2) / 3, b / 3 + (b - b / 3) / 5);
        let sum = ra + rb;
        assert!(sum.lo <= x + y && x + y <= sum.hi);
        let product: R128 = ra.wide(rb);
        let p = u128::from(x) * u128::from(y);
        assert!(product.lo <= p && p <= product.hi);
        let low = product.low_word();
        assert!(low.lo <= p as u64 && p as u64 <= low.hi);
        let masked = ra & ((1 << 40) - 1);
        assert!(masked.lo <= x & ((1 << 40) - 1) && x & ((1 << 40) - 1) <= masked.hi);
    }
}
