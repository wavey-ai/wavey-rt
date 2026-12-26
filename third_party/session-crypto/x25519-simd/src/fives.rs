//! Four numbers modulo p = 2^255 - 19 side by side, in five limbs of 51 bits, for
//! processors that multiply 52 by 52 bits in every lane of a vector: AVX-512 IFMA.
//!
//! The product of two limbs comes in two halves of 52 bits. Limbs i and j count
//! 2^(51·(i + j)): so the low half belongs to limb i + j, and the high half counts
//! 2^(51·(i + j) + 52), twice as much as limb i + j + 1.
//!
//! The multiplication ignores what is above 52 bits, so that a limb cannot be much
//! longer than its 51: sums and differences are carried at once, and there are not
//! two types as in [`crate::tens`].

#[cfg(test)]
mod tests;

use crate::field;
use crate::four::Four;
use crate::lanes::Words;
use secret_bytes::Mask;

/// The lowest 51 bits.
const M51: u64 = (1 << 51) - 1;

/// The largest limb of [`FiveLimbs`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TIGHT: u64 = (1 << 51) + (1 << 15);

/// 2·p, in limbs that are all larger than [`TIGHT`].
const TWO_P: [u64; 5] = [2 * (M51 - 18), 2 * M51, 2 * M51, 2 * M51, 2 * M51];

/// The arithmetic, on a processor that has the words `W`.
#[derive(Clone, Copy)]
pub(crate) struct Fives<W: Words>(pub(crate) W::Cpu);

/// Limbs at most [`TIGHT`].
#[derive(Clone, Copy)]
#[repr(transparent)]
pub(crate) struct FiveLimbs<W>([W; 5]);

/// Does the same with every limb. A macro, because a closure would not always be
/// compiled for the processor that the function around it is for.
macro_rules! limbs {
    ($i:ident => $e:expr) => {
        [
            { const $i: usize = 0; $e },
            { const $i: usize = 1; $e },
            { const $i: usize = 2; $e },
            { const $i: usize = 3; $e },
            { const $i: usize = 4; $e },
        ]
    };
}

/// `19·a`
#[inline(always)]
fn times_19<W: Words>(a: W) -> W {
    a.add(a.up::<1>()).add(a.up::<4>())
}

impl<W: Words> Fives<W> {
    #[inline(always)]
    fn all(self, x: u64) -> W {
        W::new(self.0, [x; 4])
    }

    /// Every limb gives what it has above its 51 bits to the next, and the highest
    /// gives it to the lowest, 19 times (2^255 = 19). All at once.
    #[inline(always)]
    fn carry(self, h: [W; 5]) -> FiveLimbs<W> {
        let m = self.all(M51);
        FiveLimbs([
            h[0].and(m).add(times_19(h[4].down::<51>())),
            h[1].and(m).add(h[0].down::<51>()),
            h[2].and(m).add(h[1].down::<51>()),
            h[3].and(m).add(h[2].down::<51>()),
            h[4].and(m).add(h[3].down::<51>()),
        ])
    }
}

impl<W: Words> Four for Fives<W> {
    type Tight = FiveLimbs<W>;
    type Loose = FiveLimbs<W>;

    #[inline(always)]
    fn load(self, w: &[[u64; 4]; 4]) -> FiveLimbs<W> {
        let m = self.all(M51);
        let w0 = W::new(self.0, [w[0][0], w[1][0], w[2][0], w[3][0]]);
        let w1 = W::new(self.0, [w[0][1], w[1][1], w[2][1], w[3][1]]);
        let w2 = W::new(self.0, [w[0][2], w[1][2], w[2][2], w[3][2]]);
        let w3 = W::new(self.0, [w[0][3], w[1][3], w[2][3], w[3][3]]);
        FiveLimbs([
            w0.and(m),
            w0.down::<51>().or(w1.up::<13>().and(m)),
            w1.down::<38>().or(w2.up::<26>().and(m)),
            w2.down::<25>().or(w3.up::<39>().and(m)),
            w3.down::<12>(),
        ])
    }

    #[inline(always)]
    fn to_scalars(self, a: FiveLimbs<W>) -> [field::Loose; 4] {
        let l = limbs!(I => a.0[I].array());
        let lane = |j: usize| field::Loose([l[0][j], l[1][j], l[2][j], l[3][j], l[4][j]]);
        [lane(0), lane(1), lane(2), lane(3)]
    }

    #[inline(always)]
    fn mul(self, a: FiveLimbs<W>, b: FiveLimbs<W>) -> FiveLimbs<W> {
        let ([a0, a1, a2, a3, a4], [b0, b1, b2, b3, b4]) = (a.0, b.0);
        let zero = self.all(0);
        let l0 = zero.plus_low(a0, b0);
        let l1 = zero.plus_low(a0, b1).plus_low(a1, b0);
        let l2 = zero.plus_low(a0, b2).plus_low(a1, b1).plus_low(a2, b0);
        let l3 = zero
            .plus_low(a0, b3)
            .plus_low(a1, b2)
            .plus_low(a2, b1)
            .plus_low(a3, b0);
        let l4 = zero
            .plus_low(a0, b4)
            .plus_low(a1, b3)
            .plus_low(a2, b2)
            .plus_low(a3, b1)
            .plus_low(a4, b0);
        let l5 = zero
            .plus_low(a1, b4)
            .plus_low(a2, b3)
            .plus_low(a3, b2)
            .plus_low(a4, b1);
        let l6 = zero.plus_low(a2, b4).plus_low(a3, b3).plus_low(a4, b2);
        let l7 = zero.plus_low(a3, b4).plus_low(a4, b3);
        let l8 = zero.plus_low(a4, b4);
        let h1 = zero.plus_high(a0, b0);
        let h2 = zero.plus_high(a0, b1).plus_high(a1, b0);
        let h3 = zero.plus_high(a0, b2).plus_high(a1, b1).plus_high(a2, b0);
        let h4 = zero
            .plus_high(a0, b3)
            .plus_high(a1, b2)
            .plus_high(a2, b1)
            .plus_high(a3, b0);
        let h5 = zero
            .plus_high(a0, b4)
            .plus_high(a1, b3)
            .plus_high(a2, b2)
            .plus_high(a3, b1)
            .plus_high(a4, b0);
        let h6 = zero
            .plus_high(a1, b4)
            .plus_high(a2, b3)
            .plus_high(a3, b2)
            .plus_high(a4, b1);
        let h7 = zero.plus_high(a2, b4).plus_high(a3, b3).plus_high(a4, b2);
        let h8 = zero.plus_high(a3, b4).plus_high(a4, b3);
        let h9 = zero.plus_high(a4, b4);
        // 2^255 = 19: what belongs above limb 4 is added at the bottom, 19 times.
        let both = |l: W, h: W| l.add(h).add(h);
        self.carry([
            l0.add(times_19(both(l5, h5))),
            both(l1, h1).add(times_19(both(l6, h6))),
            both(l2, h2).add(times_19(both(l7, h7))),
            both(l3, h3).add(times_19(both(l8, h8))),
            both(l4, h4).add(times_19(h9.add(h9))),
        ])
    }

    #[inline(always)]
    fn middle(self, a: FiveLimbs<W>, b: FiveLimbs<W>) -> FiveLimbs<W> {
        let [f0, f1, f2, f3, f4] = a.0;
        // A square is the sum of l[i]·f[j] over i <= j, twice where i < j, for l = f.
        // With 121666 for l[0] and for 2·l[0] in lane 1, and zero for the others, the
        // same sum is 121666·f. In lane 0 it is zero.
        let zero = self.all(0);
        let l0 = zero.alternate(self.all(121_666)).low_high(f0);
        let l0_half = zero.alternate(self.all(121_666 / 2)).low_high(f0);
        let (l1, l2) = (zero.low_high(f1), zero.low_high(f2));
        let (l3, l4) = (zero.low_high(f3), zero.low_high(f4));
        // In x the products count once, in y twice, in z four times: as a high half
        // counts twice, those of i < j are in y and z, those of i = j in x and y.
        let y1 = zero.plus_low(l0_half, f1).plus_high(l0, f0);
        let y2 = zero.plus_low(l0_half, f2);
        let y3 = zero
            .plus_low(l0_half, f3)
            .plus_low(l1, f2)
            .plus_high(l1, f1);
        let y4 = zero.plus_low(l0_half, f4).plus_low(l1, f3);
        let y5 = zero.plus_low(l1, f4).plus_low(l2, f3).plus_high(l2, f2);
        let y6 = zero.plus_low(l2, f4);
        let y7 = zero.plus_low(l3, f4).plus_high(l3, f3);
        let y9 = zero.plus_high(l4, f4);
        let z2 = zero.plus_high(l0_half, f1);
        let z3 = zero.plus_high(l0_half, f2);
        let z4 = zero.plus_high(l0_half, f3).plus_high(l1, f2);
        let z5 = zero.plus_high(l0_half, f4).plus_high(l1, f3);
        let z6 = zero.plus_high(l1, f4).plus_high(l2, f3);
        let z7 = zero.plus_high(l2, f4);
        let z8 = zero.plus_high(l3, f4);
        let twice = |x: W| x.add(x);
        let c0 = zero.plus_low(l0, f0);
        let c1 = twice(y1);
        let c2 = twice(y2.add(twice(z2))).plus_low(l1, f1);
        let c3 = twice(y3.add(twice(z3)));
        let c4 = twice(y4.add(twice(z4))).plus_low(l2, f2);
        let c5 = twice(y5.add(twice(z5)));
        let c6 = twice(y6.add(twice(z6))).plus_low(l3, f3);
        let c7 = twice(y7.add(twice(z7)));
        let c8 = twice(twice(z8)).plus_low(l4, f4);
        let c9 = twice(y9);
        let b = limbs!(I => b.0[I].odd().low_high(zero));
        self.carry([
            c0.add(times_19(c5)).add(b[0]),
            c1.add(times_19(c6)).add(b[1]),
            c2.add(times_19(c7)).add(b[2]),
            c3.add(times_19(c8)).add(b[3]),
            c4.add(times_19(c9)).add(b[4]),
        ])
    }

    #[inline(always)]
    fn loose(self, a: FiveLimbs<W>) -> FiveLimbs<W> {
        a
    }
    #[inline(always)]
    fn sums_and_differences(self, a: FiveLimbs<W>) -> FiveLimbs<W> {
        self.carry(limbs!(I => {
            let (v, w) = (a.0[I], a.0[I].swap_pairs());
            v.add(w).alternate(w.add(self.all(TWO_P[I])).sub(v))
        }))
    }
    #[inline(always)]
    fn swap_pairs(self, a: FiveLimbs<W>) -> FiveLimbs<W> {
        FiveLimbs(limbs!(I => a.0[I].swap_pairs()))
    }
    #[inline(always)]
    fn swap_halves(self, a: FiveLimbs<W>) -> FiveLimbs<W> {
        FiveLimbs(limbs!(I => a.0[I].swap_halves()))
    }
    #[inline(always)]
    fn low_high(self, a: FiveLimbs<W>, b: FiveLimbs<W>) -> FiveLimbs<W> {
        FiveLimbs(limbs!(I => a.0[I].low_high(b.0[I])))
    }
    #[inline(always)]
    fn alternate(self, a: FiveLimbs<W>, b: FiveLimbs<W>) -> FiveLimbs<W> {
        FiveLimbs(limbs!(I => a.0[I].alternate(b.0[I])))
    }
    #[inline(always)]
    fn select(self, mask: Mask, yes: FiveLimbs<W>, no: FiveLimbs<W>) -> FiveLimbs<W> {
        let mask = W::mask(self.0, mask);
        FiveLimbs(limbs!(I => no.0[I].or_if(yes.0[I], mask)))
    }

    #[inline(always)]
    fn tight(self, a: FiveLimbs<W>) -> FiveLimbs<W> {
        a
    }
    #[inline(always)]
    fn permute<const P: i32>(self, a: FiveLimbs<W>) -> FiveLimbs<W> {
        FiveLimbs(limbs!(I => a.0[I].permute::<P>()))
    }
    #[inline(always)]
    fn permute_tight<const P: i32>(self, a: FiveLimbs<W>) -> FiveLimbs<W> {
        self.permute::<P>(a)
    }
    #[inline(always)]
    fn blend<const M: i32>(self, a: FiveLimbs<W>, b: FiveLimbs<W>) -> FiveLimbs<W> {
        FiveLimbs(limbs!(I => a.0[I].blend::<M>(b.0[I])))
    }
    #[inline(always)]
    fn blend_tight<const M: i32>(self, a: FiveLimbs<W>, b: FiveLimbs<W>) -> FiveLimbs<W> {
        self.blend::<M>(a, b)
    }
    #[inline(always)]
    fn select_row(self, table: &[[u64; 12]; 8], index: u64) -> [u64; 12] {
        W::select_row(self.0, table, index)
    }
}
