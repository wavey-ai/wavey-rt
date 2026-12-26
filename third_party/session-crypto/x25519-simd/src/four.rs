//! Four numbers modulo p = 2^255 - 19 side by side: what the ladder and the
//! multiples of the base point need of [`crate::tens`] and [`crate::fives`], which
//! are two ways to write the numbers.

use crate::field;
use secret_bytes::Mask;

/// The arithmetic of one kind of processor. A value of a type with this trait shows
/// that the processor has the instructions.
pub(crate) trait Four: Copy {
    /// Four numbers as a multiplication gives them.
    type Tight: Copy;
    /// Four numbers as a multiplication takes them: also sums and differences of two.
    type Loose: Copy;

    /// `words[lane]` is a number below 2^255, in words of 64 bits, the lowest first.
    fn load(self, words: &[[u64; 4]; 4]) -> Self::Tight;
    /// The number in each lane.
    fn to_scalars(self, a: Self::Tight) -> [field::Loose; 4];

    /// `a·b` in each lane.
    fn mul(self, a: Self::Loose, b: Self::Loose) -> Self::Tight;
    /// `(b1, b1 + 121666·a1, a2², a3²)`: the middle of a step of the ladder.
    fn middle(self, a: Self::Loose, b: Self::Tight) -> Self::Loose;

    fn loose(self, a: Self::Tight) -> Self::Loose;
    /// `(a0, a1, a2, a3)` becomes `(a0 + a1, a0 - a1, a2 + a3, a2 - a3)`.
    fn sums_and_differences(self, a: Self::Tight) -> Self::Loose;
    /// `(a1, a0, a3, a2)`
    fn swap_pairs(self, a: Self::Loose) -> Self::Loose;
    /// `(a2, a3, a0, a1)`
    fn swap_halves(self, a: Self::Loose) -> Self::Loose;
    /// `(a0, a1, b2, b3)`
    fn low_high(self, a: Self::Loose, b: Self::Loose) -> Self::Loose;
    /// `(a0, b1, a2, b3)`
    fn alternate(self, a: Self::Loose, b: Self::Loose) -> Self::Loose;
    /// `yes` or `no`, in constant time.
    fn select(self, mask: Mask, yes: Self::Loose, no: Self::Loose) -> Self::Loose;

    // What the multiples of the base point need besides (`crate::edwards`).

    /// The same numbers, as a multiplication gives them.
    fn tight(self, a: Self::Loose) -> Self::Tight;
    /// Lane `P >> 2·i & 3` of `a` in lane i: [`crate::lanes::Lanes::permute`].
    fn permute<const P: i32>(self, a: Self::Loose) -> Self::Loose;
    /// The same for the other kind.
    fn permute_tight<const P: i32>(self, a: Self::Tight) -> Self::Tight;
    /// Lane i of `b` where bits 2·i and 2·i + 1 of `M` are set, of `a` where they are
    /// clear: [`crate::lanes::Lanes::blend`].
    fn blend<const M: i32>(self, a: Self::Loose, b: Self::Loose) -> Self::Loose;
    /// The same for the other kind.
    fn blend_tight<const M: i32>(self, a: Self::Tight, b: Self::Tight) -> Self::Tight;
    /// Row `index` of `table`, or zeroes if there is none: all of the table is read.
    fn select_row(self, table: &[[u64; 12]; 8], index: u64) -> [u64; 12];
}
