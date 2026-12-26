//! The Montgomery ladder: X25519 of any point (RFC 7748, section 5).
//!
//! P. L. Montgomery, "Speeding the Pollard and elliptic curve methods of
//! factorization", Mathematics of Computation 48 (1987), section 10.3.1; the formulas
//! are those of RFC 7748. One step for each bit of the scalar, from the top: it
//! doubles one of two points and adds the two, and which one is doubled depends on
//! the bit. Here that is a selection of the factors, without a branch, and not a swap
//! of the points: the points are left where they are, and `swapped` says whether
//! they are the other way round.

use crate::field::{Fe, Loose};
#[cfg(any(target_arch = "x86_64", test))]
use crate::four::Four;
use secret_bytes::Mask;

/// Bit `i` of the scalar. The ladder reads bits 0 to 254; for X25519 the scalar is
/// clamped, but it need not be.
#[inline(always)]
fn bit(scalar: &[u64; 4], i: usize) -> u64 {
    scalar[i / 64] >> (i % 64) & 1
}

/// x/z, in words.
#[inline(always)]
fn affine(x: &Loose, z: &Loose) -> [u64; 4] {
    x.mul(&z.tight().inverse().loose()).to_words()
}

/// The u-coordinate of the scalar times a point with this u, in five limbs of 64 bits.
#[inline(always)]
pub(crate) fn scalar(k: &[u64; 4], u: &[u64; 4]) -> [u64; 4] {
    let x1 = Fe::from_words(u);
    let (mut x2, mut z2, mut x3, mut z3) = (Fe::ONE, Fe::ZERO, x1, Fe::ONE);
    let mut swapped = 0;
    for i in (0..255).rev() {
        let bit = bit(k, i);
        let swap = Mask::from_bit(bit ^ swapped);
        swapped = bit;
        let (a, b, c, d) = (x2.add(&z2), x2.sub(&z2), x3.add(&z3), x3.sub(&z3));
        let (da, cb) = (d.mul(&a), c.mul(&b));
        // The point that is doubled: the second instead of the first if `swap`.
        let (mut a, mut b) = (a, b);
        swap.assign(&mut a.0, &c.0);
        swap.assign(&mut b.0, &d.0);
        let (aa, bb) = (a.square(), b.square());
        let e = aa.sub(&bb);
        x2 = aa.times(&bb);
        z2 = e.mul(&aa.add_a24_times(&e));
        x3 = da.add(&cb).square();
        z3 = da.sub(&cb).square().times(&x1);
    }
    // The last swap of RFC 7748. For a clamped scalar bit 0 is clear and nothing
    // moves; the tests use others.
    let (mut x, mut z) = (x2.loose(), z2.loose());
    let swap = Mask::from_bit(swapped);
    swap.assign(&mut x.0, &x3.0);
    swap.assign(&mut z.0, &z3.0);
    affine(&x, &z)
}

/// The same with four numbers side by side: (x2, z2, x3, z3) in the lanes. A step is two
/// multiplications of four numbers and between them two squarings, side by side with the
/// multiplication by the constant of the curve.
///
/// This way to do four numbers at a time in the ladder of a Montgomery curve is
/// published. H. Hisil, B. Egrice and M. Yassi, "Fast 4 way vectorized ladder for the
/// complete set of Montgomery curves" (International Journal of Information Security
/// Science 11, 2022, pages 12 to 24; ePrint 2020/388), have the first multiplication and
/// the grouping of the additions and subtractions, with four squarings in the middle,
/// where the constant is hidden in one more sum. K. Nath and P. Sarkar, "Efficient 4-way
/// vectorizations of the Montgomery ladder" (IEEE Transactions on Computers, 2022, pages
/// 712 to 723; ePrint 2020/378), spend a multiplication by the constant to have fewer of
/// the other operations, as is done here.
#[cfg(any(target_arch = "x86_64", test))]
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
#[inline(always)]
pub(crate) fn four<F: Four>(f: F, k: &[u64; 4], u: &[u64; 4]) -> [u64; 4] {
    let mut x1 = *u;
    x1[3] &= u64::MAX >> 1;
    let one = [1, 0, 0, 0];
    let mut points = f.load(&[one, [0; 4], x1, one]);
    let one_x1 = f.loose(f.load(&[one, one, one, x1]));
    let mut swapped = 0;
    for i in (0..255).rev() {
        let bit = bit(k, i);
        points = step(f, points, one_x1, Mask::from_bit(bit ^ swapped));
        swapped = bit;
    }
    // The last swap, as in `scalar`.
    let [mut x, mut z, x3, z3] = f.to_scalars(points);
    let swap = Mask::from_bit(swapped);
    swap.assign(&mut x.0, &x3.0);
    swap.assign(&mut z.0, &z3.0);
    affine(&x, &z)
}

/// One step of [`four`]: `swap` says whether the second point is doubled, and
/// `one_x1` is (1, 1, 1, x1).
#[cfg(any(target_arch = "x86_64", test))]
#[inline(always)]
pub(crate) fn step<F: Four>(f: F, points: F::Tight, one_x1: F::Loose, swap: Mask) -> F::Tight {
    // (a, b, c, d)
    let sums = f.sums_and_differences(points);
    // (c, d, a, b)
    let other = f.swap_halves(sums);
    // (a, b) or (c, d) first, for the point that is doubled.
    let chosen = f.select(swap, other, sums);
    // (aa, bb, da, cb)
    let products = f.mul(
        f.low_high(chosen, other),
        f.low_high(chosen, f.swap_pairs(sums)),
    );
    // (aa + bb, e, da + cb, da - cb), with e = aa - bb
    let t = f.sums_and_differences(products);
    // (bb, bb + 121666·e, x3, z3/x1)
    let m = f.middle(t, products);
    // (aa·bb, e·(bb + 121666·e), x3, z3), which is RFC 7748's z2 = e·(aa + 121665·e).
    f.mul(
        f.low_high(f.alternate(f.loose(products), t), m),
        f.low_high(m, one_x1),
    )
}

#[cfg(test)]
mod tests {
    use crate::kernel::{run, Kernel};
    use crate::reference::next;

    /// The prime order of the subgroup of Curve25519 that the base point makes (RFC
    /// 7748, section 4.1): 2^252 + 27742317777372353535851937790883648493.
    const ORDER: [u64; 4] = [
        0x5812_631a_5cf5_d3ed,
        0x14de_f9de_a2f7_9cd6,
        0,
        0x1000_0000_0000_0000,
    ];

    /// The same of its twist: 2^253 - 55484635554744707071703875581767296995. Four times
    /// this and eight times [`ORDER`] are together 2·p + 2, as they have to be: every u
    /// belongs to two points of one or the other.
    const ORDER_OF_TWIST: [u64; 4] = [
        0x4fdb_39cb_4614_581d,
        0xd642_0c42_ba10_c653,
        0xffff_ffff_ffff_ffff,
        0x1fff_ffff_ffff_ffff,
    ];

    fn random(state: &mut u64) -> [u64; 4] {
        core::array::from_fn(|_| next(state))
    }

    /// Every ladder gives the same as the scalar one for scalars that are not clamped,
    /// half of them odd, where the last swap does something.
    #[test]
    fn any_scalar() {
        let mut state = 7;
        let mut scalars: Vec<[u64; 4]> = (0..40).map(|n| [n, 0, 0, 0]).collect();
        scalars.extend([ORDER, ORDER_OF_TWIST, [u64::MAX; 4]]);
        for _ in 0..500 {
            scalars.push(random(&mut state));
        }
        assert!(scalars.iter().filter(|k| k[0] & 1 == 1).count() > 200);
        for (i, k) in scalars.iter().enumerate() {
            let u = random(&mut state);
            let want = run(Kernel::Scalar, k, &u);
            for kernel in Kernel::available() {
                assert_eq!(run(kernel, k, &u), want, "{kernel:?} {k:x?} {u:x?}");
            }
            if i == 1 {
                // Once the point is the point.
                let mut u = u;
                u[3] &= u64::MAX >> 1;
                assert_eq!(want, crate::reference::reduce(&u));
            }
        }
    }

    /// What the comment in `kernel::shared_secret` says of the orders, which is why it
    /// may tell everybody whether the result is all zero. (That both are primes is not
    /// tested here.)
    #[test]
    fn a_clamped_scalar_sends_only_points_of_low_order_to_zero() {
        // 8·m is a multiple of a prime above 2 only if m is, and m < 2^252.
        for order in [ORDER, ORDER_OF_TWIST] {
            assert!(order[3] >= 1 << 60, "2^252 at least");
        }
        // 8·P has one order or the other, for any P but those of low order.
        let mut state = 8;
        let mut on_the_curve = 0;
        for _ in 0..200 {
            let u = random(&mut state);
            let p8 = run(Kernel::Scalar, &[8, 0, 0, 0], &u);
            assert_ne!(p8, [0; 4]);
            let curve = run(Kernel::Scalar, &ORDER, &p8) == [0; 4];
            let twist = run(Kernel::Scalar, &ORDER_OF_TWIST, &p8) == [0; 4];
            assert!(curve != twist, "{u:x?}");
            on_the_curve += usize::from(curve);
        }
        assert!((50..150).contains(&on_the_curve), "{on_the_curve}");
        // The scalars that come nearest: the multiples of 8 next to every multiple of an
        // order that a clamped scalar can reach. One of them would be the multiple itself
        // if there were a clamped one.
        for (order, u) in [(ORDER, 9), (ORDER_OF_TWIST, 2)] {
            for n in 1..8u64 {
                let mut carry = 0;
                let multiple = order.map(|w| {
                    let t = u128::from(w) * u128::from(n) + carry;
                    carry = t >> 64;
                    t as u64
                });
                if carry != 0 || multiple[3] >> 62 != 1 {
                    continue;
                }
                assert_ne!(multiple[0] & 7, 0);
                let mut out = [0; 32];
                let mut peer = [0; 32];
                peer[0] = u;
                for low in [multiple[0] & !7, (multiple[0] & !7).wrapping_add(8)] {
                    let mut secret = [0; 32];
                    crate::field::bytes(&[low, multiple[1], multiple[2], multiple[3]], &mut secret);
                    assert_eq!(crate::shared_secret(&secret, &peer, &mut out), Ok(()));
                    assert_ne!(out, [0; 32]);
                }
            }
        }
    }
}
