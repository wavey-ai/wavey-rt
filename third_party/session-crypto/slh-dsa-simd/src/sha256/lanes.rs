//! SHA-256 with one word of each message in a register. Written once, for a
//! register of one word, of eight and of sixteen.

use super::{Chains, Lanes, F_BITS, K};

/// A register with one word for each of `L` lanes.
pub trait Words<const L: usize>: Copy {
    /// That the processor has such registers.
    type Proof: Copy;

    fn all(proof: Self::Proof, word: u32) -> Self;
    fn load(proof: Self::Proof, from: &[u32; L]) -> Self;
    fn store(self, to: &mut [u32; L]);
    fn plus(self, other: Self) -> Self;
    fn and(self, other: Self) -> Self;
    fn or(self, other: Self) -> Self;
    fn xor(self, other: Self) -> Self;
    /// `n` is a constant everywhere.
    fn left(self, n: u32) -> Self;
    /// `n` is a constant everywhere.
    fn right(self, n: u32) -> Self;

    /// The same, and the compiler must not move additions from before it to after it.
    /// With AVX-512 the order decides over a tenth of the time.
    #[inline(always)]
    fn so_far(self) -> Self {
        self
    }
    #[inline(always)]
    fn rotate(self, n: u32) -> Self {
        self.right(n).or(self.left(32 - n))
    }
    #[inline(always)]
    fn xor3(self, b: Self, c: Self) -> Self {
        self.xor(b).xor(c)
    }
    /// The bit of `yes` where `self` has a one, else that of `no`.
    #[inline(always)]
    fn choose(self, yes: Self, no: Self) -> Self {
        no.xor(self.and(yes.xor(no)))
    }
    /// The bit that at least two of the three have. In the round before, `self` and
    /// `b` were `b` and `c`, and the compiler sees that it has the second half of this.
    #[inline(always)]
    fn majority(self, b: Self, c: Self) -> Self {
        b.xor(self.xor(b).and(b.xor(c)))
    }
    /// The words of `self` and `next` one after the other, 16 bits on.
    #[inline(always)]
    fn joined(self, next: Self) -> Self {
        self.left(16).or(next.right(16))
    }
}

impl Words<1> for u32 {
    type Proof = ();

    #[inline(always)]
    fn all((): (), word: u32) -> Self {
        word
    }
    #[inline(always)]
    fn load((): (), from: &[u32; 1]) -> Self {
        from[0]
    }
    #[inline(always)]
    fn store(self, to: &mut [u32; 1]) {
        to[0] = self;
    }
    #[inline(always)]
    fn plus(self, other: Self) -> Self {
        self.wrapping_add(other)
    }
    #[inline(always)]
    fn and(self, other: Self) -> Self {
        self & other
    }
    #[inline(always)]
    fn or(self, other: Self) -> Self {
        self | other
    }
    #[inline(always)]
    fn xor(self, other: Self) -> Self {
        self ^ other
    }
    #[inline(always)]
    fn left(self, n: u32) -> Self {
        self << n
    }
    #[inline(always)]
    fn right(self, n: u32) -> Self {
        self >> n
    }
}

/// The compression function. Of the 64 rounds, all is written out: the compiler
/// then leaves out what does not change from one call to the next in a loop, and
/// what is done to words that are zero.
#[inline(always)]
fn compressed<V: Words<L>, const L: usize>(
    proof: V::Proof,
    before: [V; 8],
    mut w: [V; 16],
) -> [V; 8] {
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = before;
    macro_rules! round {
        ($a:ident $b:ident $c:ident $d:ident $e:ident $f:ident $g:ident $h:ident, $t:expr) => {
            if $t >= 16 {
                let (x, y) = (w[($t + 1) % 16], w[($t + 14) % 16]);
                let x = x.rotate(7).xor3(x.rotate(18), x.right(3));
                let y = y.rotate(17).xor3(y.rotate(19), y.right(10));
                w[$t % 16] = w[$t % 16].plus(x).plus(w[($t + 9) % 16].plus(y));
            }
            let k = V::all(proof, K[$t]);
            let sum = $e.rotate(6).xor3($e.rotate(11), $e.rotate(25));
            let one = $h.plus(k.plus(w[$t % 16])).so_far();
            let one = one.plus($e.choose($f, $g)).so_far().plus(sum);
            let sum = $a.rotate(2).xor3($a.rotate(13), $a.rotate(22));
            $d = $d.plus(one);
            $h = one.plus($a.majority($b, $c)).so_far().plus(sum);
        };
    }
    macro_rules! eight_rounds {
        ($($t:literal)*) => {$(
            round!(a b c d e f g h, $t);
            round!(h a b c d e f g, $t + 1);
            round!(g h a b c d e f, $t + 2);
            round!(f g h a b c d e, $t + 3);
            round!(e f g h a b c d, $t + 4);
            round!(d e f g h a b c, $t + 5);
            round!(c d e f g h a b, $t + 6);
            round!(b c d e f g h a, $t + 7);
        )*};
    }
    eight_rounds!(0 8 16 24 32 40 48 56);
    let mut after = [a, b, c, d, e, f, g, h];
    for (after, before) in after.iter_mut().zip(before) {
        *after = after.plus(before);
    }
    after
}

/// Not with `map`, which the compiler makes a function of its own for so many words.
#[inline(always)]
fn load<V: Words<L>, const L: usize, const W: usize>(
    proof: V::Proof,
    words: &Lanes<L, W>,
) -> [V; W] {
    let mut loaded = [V::all(proof, 0); W];
    for (to, from) in loaded.iter_mut().zip(&words.0) {
        *to = V::load(proof, from);
    }
    loaded
}

/// [`super::Engine::compress`].
#[inline(always)]
pub fn compress<V: Words<L>, const L: usize>(
    proof: V::Proof,
    state: &mut Lanes<L, 8>,
    block: &Lanes<L, 16>,
) {
    let after = compressed::<V, L>(proof, load(proof, state), load(proof, block));
    for (to, from) in state.0.iter_mut().zip(after) {
        from.store(to);
    }
}

/// [`super::Engine::chain`].
#[inline(always)]
pub fn chain<V: Words<L>, const L: usize>(
    proof: V::Proof,
    seed: &[u32; 8],
    chains: &mut Chains<L>,
    steps: u32,
) {
    let seed = seed.map(|w| V::all(proof, w));
    let [a0, a1, a2, a3, a4]: [V; 5] = load(proof, &chains.address);
    let [mut step]: [V; 1] = load(proof, &chains.step);
    let mut value: [V; 4] = load(proof, &chains.value);
    let [one, end, zero, bits] = [1, 0x8000_0000, 0, F_BITS].map(|w| V::all(proof, w));
    for _ in 0..steps {
        let [v0, v1, v2, v3] = value;
        let block = [
            a0,
            a1,
            a2,
            a3,
            a4,
            step.joined(v0),
            v0.joined(v1),
            v1.joined(v2),
            v2.joined(v3),
            v3.joined(end),
            zero,
            zero,
            zero,
            zero,
            zero,
            bits,
        ];
        [value[0], value[1], value[2], value[3], ..] = compressed::<V, L>(proof, seed, block);
        step = step.plus(one);
    }
    step.store(&mut chains.step.0[0]);
    for (to, from) in chains.value.0.iter_mut().zip(value) {
        from.store(to);
    }
}

/// [`super::Engine::compress_one`].
pub fn compress_one(state: &mut [u32; 8], block: &[u32; 16]) {
    *state = compressed::<u32, 1>((), *state, *block);
}
