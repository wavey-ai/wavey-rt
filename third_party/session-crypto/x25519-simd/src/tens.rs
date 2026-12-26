//! Four numbers modulo p = 2^255 - 19 side by side, in ten limbs of 26 and 25 bits,
//! for processors that multiply 32 by 32 bits in every lane of a vector: AVX2.
//! (NEON could do the same; on the Apple M4 it was slower than the scalar code, 22
//! against 14 µs in one measurement, and is not here.)
//!
//! The way to write the numbers is that of D. J. Bernstein, "Curve25519: new
//! Diffie-Hellman speed records" (PKC 2006), section 3, without his signs: limb `i`
//! counts 2^⌈25.5·i⌉, so limbs 0, 2, 4, 6 and 8 have 26 bits and the others 25.
//!
//! As in [`crate::field`] there are two types, for what a multiplication gives
//! ([`TightTens`], limbs at most [`TIGHT`]) and what it takes ([`LooseTens`], [`LOOSE`]).

#[cfg(test)]
mod tests;

use crate::field;
use crate::four::Four;
use crate::lanes::{Lanes, Wide};
use secret_bytes::Mask;

/// The lowest 26 and 25 bits.
const M26: u64 = (1 << 26) - 1;
const M25: u64 = (1 << 25) - 1;

/// The largest limbs of [`TightTens`], even and odd.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TIGHT: [u64; 2] = [(1 << 26) + (1 << 13), (1 << 25) + (1 << 13)];

/// The largest limbs of [`LooseTens`]: 38 times an odd one and 19 times an even one
/// must fit into 32 bits.
#[cfg_attr(not(test), allow(dead_code))]
const LOOSE: [u64; 2] = [(3 << 26) + (1 << 13), (3 << 25) + (1 << 13)];

/// 2·p, in limbs that are all larger than those of [`TightTens`].
const TWO_P: [u32; 10] = {
    let (even, odd) = (2 * M26 as u32, 2 * M25 as u32);
    [even - 36, odd, even, odd, even, odd, even, odd, even, odd]
};

/// The arithmetic, on a processor that has the lanes `L`.
#[derive(Clone, Copy)]
pub(crate) struct Tens<L: Lanes>(pub(crate) L::Cpu);

/// Limbs at most [`TIGHT`].
#[derive(Clone, Copy)]
#[repr(transparent)]
pub(crate) struct TightTens<L>([L; 10]);

/// Limbs at most [`LOOSE`].
#[derive(Clone, Copy)]
#[repr(transparent)]
pub(crate) struct LooseTens<L>([L; 10]);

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
            { const $i: usize = 5; $e },
            { const $i: usize = 6; $e },
            { const $i: usize = 7; $e },
            { const $i: usize = 8; $e },
            { const $i: usize = 9; $e },
        ]
    };
}

impl<L: Lanes> Tens<L> {
    /// The even and the odd mask.
    #[inline(always)]
    fn masks(self) -> (L::Wide, L::Wide) {
        (Wide::new(self.0, [M26; 4]), Wide::new(self.0, [M25; 4]))
    }

    /// Two rounds of carries. In a round every limb gives what it has above its 26 or 25
    /// bits to the next, and the highest gives it to the lowest, 19 times (2^255 = 19).
    /// All at once, not one after the other: that is more instructions, but there
    /// is much less to wait for.
    #[inline(always)]
    fn carry(self, mut h: [L::Wide; 10]) -> TightTens<L> {
        let (m26, m25) = self.masks();
        for _ in 0..2 {
            let top = h[9].down::<25>();
            h = [
                h[0].and(m26).add(top).add(top.up::<1>()).add(top.up::<4>()),
                h[1].and(m25).add(h[0].down::<26>()),
                h[2].and(m26).add(h[1].down::<25>()),
                h[3].and(m25).add(h[2].down::<26>()),
                h[4].and(m26).add(h[3].down::<25>()),
                h[5].and(m25).add(h[4].down::<26>()),
                h[6].and(m26).add(h[5].down::<25>()),
                h[7].and(m25).add(h[6].down::<26>()),
                h[8].and(m26).add(h[7].down::<25>()),
                h[9].and(m25).add(h[8].down::<26>()),
            ];
        }
        TightTens(limbs!(I => h[I].narrow()))
    }
}

impl<L: Lanes> Four for Tens<L> {
    type Tight = TightTens<L>;
    type Loose = LooseTens<L>;

    #[inline(always)]
    fn load(self, w: &[[u64; 4]; 4]) -> TightTens<L> {
        let cpu = self.0;
        let (m26, m25) = self.masks();
        let w0: L::Wide = Wide::new(cpu, [w[0][0], w[1][0], w[2][0], w[3][0]]);
        let w1: L::Wide = Wide::new(cpu, [w[0][1], w[1][1], w[2][1], w[3][1]]);
        let w2: L::Wide = Wide::new(cpu, [w[0][2], w[1][2], w[2][2], w[3][2]]);
        let w3: L::Wide = Wide::new(cpu, [w[0][3], w[1][3], w[2][3], w[3][3]]);
        TightTens([
            w0.and(m26).narrow(),
            w0.down::<26>().and(m25).narrow(),
            w0.down::<51>().add(w1.up::<13>().and(m26)).narrow(),
            w1.down::<13>().and(m25).narrow(),
            w1.down::<38>().narrow(),
            w2.and(m25).narrow(),
            w2.down::<25>().and(m26).narrow(),
            w2.down::<51>().add(w3.up::<13>().and(m25)).narrow(),
            w3.down::<12>().and(m26).narrow(),
            w3.down::<38>().narrow(),
        ])
    }

    #[inline(always)]
    fn to_scalars(self, a: TightTens<L>) -> [field::Loose; 4] {
        // Two limbs make one of 51 bits.
        let (one, up26) = (L::all(self.0, 1), L::all(self.0, 1 << 26));
        let pair = |i: usize| a.0[i].times(one).plus(a.0[i + 1], up26).array();
        let l = [pair(0), pair(2), pair(4), pair(6), pair(8)];
        let lane = |j: usize| field::Loose([l[0][j], l[1][j], l[2][j], l[3][j], l[4][j]]);
        [lane(0), lane(1), lane(2), lane(3)]
    }

    #[inline(always)]
    fn loose(self, a: TightTens<L>) -> LooseTens<L> {
        LooseTens(a.0)
    }

    #[inline(always)]
    fn mul(self, a: LooseTens<L>, b: LooseTens<L>) -> TightTens<L> {
        let (f, g) = (a.0, b.0);
        // Limbs i and j, both odd, count 2^(25.5·i + 0.5)·2^(25.5·j + 0.5): twice as much
        // as limb i + j.
        let f_2: [L; 10] = limbs!(I => f[I].add(f[I]));
        // 2^255 = 19: what belongs above limb 9 is added at the bottom, 19 times.
        let k = L::all(self.0, 19);
        let g_19: [L; 10] = limbs!(I => g[I].scaled(k));
        // Row by row: limb i of f times every limb of g, added where it belongs. In this
        // order only the ten sums are needed all the time, and g and g·19 can be read
        // from memory: with all products of a limb of the result at once, as before,
        // AVX2 has too few registers, and a fifth of the instructions were copies.
        let mut h: [L::Wide; 10] = limbs!(J => f[0].times(g[J]));
        macro_rules! row {
            ($i:literal) => {
                h = limbs!(J => {
                    let j = (J + 10 - $i) % 10;
                    let by = if J >= $i { g[j] } else { g_19[j] };
                    let limb = if $i % 2 == 1 && j % 2 == 1 { f_2[$i] } else { f[$i] };
                    h[J].plus(limb, by)
                });
            };
        }
        row!(1);
        row!(2);
        row!(3);
        row!(4);
        row!(5);
        row!(6);
        row!(7);
        row!(8);
        row!(9);
        self.carry(h)
    }

    #[inline(always)]
    fn middle(self, a: LooseTens<L>, b: TightTens<L>) -> LooseTens<L> {
        let cpu = self.0;
        let [f0, f1, f2, f3, f4, f5, f6, f7, f8, f9] = a.0;
        // A square is the sum of l[i]·f[j] over i <= j, twice where i < j, for l = f.
        // With 121666 for l[0] and for 2·l[0] in lane 1, and zero for the others, the
        // same sum is 121666·f. In lane 0 it is zero.
        let zero = L::all(cpu, 0);
        let a24 = zero.alternate(L::all(cpu, 121_666));
        let (l0, l0_2) = (a24.low_high(f0), a24.low_high(f0.add(f0)));
        let (l1, l2, l3) = (zero.low_high(f1), zero.low_high(f2), zero.low_high(f3));
        let (l4, l5, l6) = (zero.low_high(f4), zero.low_high(f5), zero.low_high(f6));
        let (l7, l8, l9) = (zero.low_high(f7), zero.low_high(f8), zero.low_high(f9));
        let (l1_2, l2_2, l3_2, l4_2) = (l1.add(l1), l2.add(l2), l3.add(l3), l4.add(l4));
        let (l5_2, l6_2, l7_2) = (l5.add(l5), l6.add(l6), l7.add(l7));
        let (f3_2, f5_2, f7_2) = (f3.add(f3), f5.add(f5), f7.add(f7));
        let (k19, k38) = (L::all(cpu, 19), L::all(cpu, 38));
        let (f5_38, f6_19, f7_38) = (f5.scaled(k38), f6.scaled(k19), f7.scaled(k38));
        let (f8_19, f9_38) = (f8.scaled(k19), f9.scaled(k38));
        let h0 = l0
            .times(f0)
            .plus(l1_2, f9_38)
            .plus(l2_2, f8_19)
            .plus(l3_2, f7_38)
            .plus(l4_2, f6_19)
            .plus(l5, f5_38);
        let h1 = l0_2
            .times(f1)
            .plus(l2, f9_38)
            .plus(l3_2, f8_19)
            .plus(l4, f7_38)
            .plus(l5_2, f6_19);
        let h2 = l0_2
            .times(f2)
            .plus(l1_2, f1)
            .plus(l3_2, f9_38)
            .plus(l4_2, f8_19)
            .plus(l5_2, f7_38)
            .plus(l6, f6_19);
        let h3 = l0_2
            .times(f3)
            .plus(l1_2, f2)
            .plus(l4, f9_38)
            .plus(l5_2, f8_19)
            .plus(l6, f7_38);
        let h4 = l0_2
            .times(f4)
            .plus(l1_2, f3_2)
            .plus(l2, f2)
            .plus(l5_2, f9_38)
            .plus(l6_2, f8_19)
            .plus(l7, f7_38);
        let h5 = l0_2
            .times(f5)
            .plus(l1_2, f4)
            .plus(l2_2, f3)
            .plus(l6, f9_38)
            .plus(l7_2, f8_19);
        let h6 = l0_2
            .times(f6)
            .plus(l1_2, f5_2)
            .plus(l2_2, f4)
            .plus(l3_2, f3)
            .plus(l7_2, f9_38)
            .plus(l8, f8_19);
        let h7 = l0_2
            .times(f7)
            .plus(l1_2, f6)
            .plus(l2_2, f5)
            .plus(l3_2, f4)
            .plus(l8, f9_38);
        let h8 = l0_2
            .times(f8)
            .plus(l1_2, f7_2)
            .plus(l2_2, f6)
            .plus(l3_2, f5_2)
            .plus(l4, f4)
            .plus(l9, f9_38);
        let h9 = l0_2
            .times(f9)
            .plus(l1_2, f8)
            .plus(l2_2, f7)
            .plus(l3_2, f6)
            .plus(l4_2, f5);
        let c = self.carry([h0, h1, h2, h3, h4, h5, h6, h7, h8, h9]);
        LooseTens(limbs!(I => c.0[I].add(b.0[I].odd().low_high(zero))))
    }

    #[inline(always)]
    fn sums_and_differences(self, a: TightTens<L>) -> LooseTens<L> {
        LooseTens(limbs!(I => {
            let (v, w) = (a.0[I], a.0[I].swap_pairs());
            v.add(w).alternate(w.add(L::all(self.0, TWO_P[I])).sub(v))
        }))
    }

    #[inline(always)]
    fn swap_pairs(self, a: LooseTens<L>) -> LooseTens<L> {
        LooseTens(limbs!(I => a.0[I].swap_pairs()))
    }
    #[inline(always)]
    fn swap_halves(self, a: LooseTens<L>) -> LooseTens<L> {
        LooseTens(limbs!(I => a.0[I].swap_halves()))
    }
    #[inline(always)]
    fn low_high(self, a: LooseTens<L>, b: LooseTens<L>) -> LooseTens<L> {
        LooseTens(limbs!(I => a.0[I].low_high(b.0[I])))
    }
    #[inline(always)]
    fn alternate(self, a: LooseTens<L>, b: LooseTens<L>) -> LooseTens<L> {
        LooseTens(limbs!(I => a.0[I].alternate(b.0[I])))
    }
    #[inline(always)]
    fn select(self, mask: Mask, yes: LooseTens<L>, no: LooseTens<L>) -> LooseTens<L> {
        let mask = L::mask(self.0, mask);
        LooseTens(limbs!(I => no.0[I].or_if(yes.0[I], mask)))
    }

    #[inline(always)]
    fn tight(self, a: LooseTens<L>) -> TightTens<L> {
        self.carry(limbs!(I => a.0[I].wide()))
    }
    #[inline(always)]
    fn permute<const P: i32>(self, a: LooseTens<L>) -> LooseTens<L> {
        LooseTens(limbs!(I => a.0[I].permute::<P>()))
    }
    #[inline(always)]
    fn permute_tight<const P: i32>(self, a: TightTens<L>) -> TightTens<L> {
        TightTens(limbs!(I => a.0[I].permute::<P>()))
    }
    #[inline(always)]
    fn blend<const M: i32>(self, a: LooseTens<L>, b: LooseTens<L>) -> LooseTens<L> {
        LooseTens(limbs!(I => a.0[I].blend::<M>(b.0[I])))
    }
    #[inline(always)]
    fn blend_tight<const M: i32>(self, a: TightTens<L>, b: TightTens<L>) -> TightTens<L> {
        TightTens(limbs!(I => a.0[I].blend::<M>(b.0[I])))
    }
    #[inline(always)]
    fn select_row(self, table: &[[u64; 12]; 8], index: u64) -> [u64; 12] {
        L::select_row(self.0, table, index)
    }
}
