//! SHA-256 with a processor's own instructions for it, which x86-64 and Arm have
//! alike: four rounds, and four words of the message schedule, at a time.

use super::{Chains, Lanes, F_BITS, K};

/// The instructions. An implementation is the proof that the processor has them.
pub trait Instructions: Copy {
    /// A register of four words. The first is the one with the lowest address.
    type Four: Copy;
    /// The eight words of the state, in whatever order the instructions want them.
    type State: Copy;

    fn load(self, from: &[u32; 4]) -> Self::Four;
    fn store(self, from: Self::Four, to: &mut [u32; 4]);
    fn plus(self, a: Self::Four, b: Self::Four) -> Self::Four;
    fn or(self, a: Self::Four, b: Self::Four) -> Self::Four;
    /// Byte `which[i]` of `a` in place `i`, or zero if that is 0x80.
    fn pick(self, a: Self::Four, which: &[u8; 16]) -> Self::Four;
    /// `[a0, a2, b0, b2]` and `[a1, a3, b1, b3]`.
    fn apart(self, a: Self::Four, b: Self::Four) -> [Self::Four; 2];
    /// `[a0, b0, a1, b1]` and `[a2, b2, a3, b3]`.
    fn together(self, a: Self::Four, b: Self::Four) -> [Self::Four; 2];

    fn state(self, abcd: Self::Four, efgh: Self::Four) -> Self::State;
    fn abcd(self, state: Self::State) -> Self::Four;
    fn efgh(self, state: Self::State) -> Self::Four;
    fn add_states(self, a: Self::State, b: Self::State) -> Self::State;
    /// Four rounds, given the words of the message plus the constants.
    fn rounds(self, state: Self::State, wk: Self::Four) -> Self::State;
    /// The four words after the sixteen in `w`.
    fn schedule(self, w: [Self::Four; 4]) -> Self::Four;
}

/// The compression function for `N` messages, four rounds of each in turn.
#[inline(always)]
fn compressed<I: Instructions, const N: usize>(
    i: I,
    before: [I::State; N],
    mut w: [[I::Four; 4]; N],
) -> [I::State; N] {
    let mut state = before;
    macro_rules! four_rounds {
        ($($t:literal)*) => {$(
            let k = i.load(&K.as_chunks().0[$t]);
            for (state, w) in state.iter_mut().zip(&mut w) {
                if $t >= 4 {
                    w[$t % 4] = i.schedule([
                        w[$t % 4],
                        w[($t + 1) % 4],
                        w[($t + 2) % 4],
                        w[($t + 3) % 4],
                    ]);
                }
                *state = i.rounds(*state, i.plus(w[$t % 4], k));
            }
        )*};
    }
    four_rounds!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
    for (state, before) in state.iter_mut().zip(before) {
        *state = i.add_states(*state, before);
    }
    state
}

/// Two rows of two lanes.
#[inline(always)]
fn load_rows<I: Instructions>(i: I, rows: &[[u32; 2]; 2]) -> I::Four {
    let [[a, b], [c, d]] = *rows;
    i.load(&[a, b, c, d])
}

/// Four rows of two lanes, as the four words of each lane.
#[inline(always)]
fn load_lanes<I: Instructions>(i: I, rows: &[[u32; 2]; 4]) -> [I::Four; 2] {
    let [a, b, c, d] = *rows;
    i.apart(load_rows(i, &[a, b]), load_rows(i, &[c, d]))
}

/// The reverse of [`load_lanes`].
#[inline(always)]
fn store_lanes<I: Instructions>(i: I, lanes: [I::Four; 2], rows: &mut [[u32; 2]; 4]) {
    let halves = i.together(lanes[0], lanes[1]);
    for (rows, half) in rows.as_chunks_mut::<2>().0.iter_mut().zip(halves) {
        let mut four = [0; 4];
        i.store(half, &mut four);
        let [a, b, c, d] = four;
        *rows = [[a, b], [c, d]];
    }
}

/// [`super::Engine::compress`].
#[inline(always)]
pub fn compress<I: Instructions>(i: I, state: &mut Lanes<2, 8>, block: &Lanes<2, 16>) {
    let [first, second] = state.0.as_chunks_mut::<4>().0 else {
        unreachable!()
    };
    let (abcd, efgh) = (load_lanes(i, first), load_lanes(i, second));
    let before = [i.state(abcd[0], efgh[0]), i.state(abcd[1], efgh[1])];
    let mut w = [[abcd[0]; 4]; 2];
    for (t, rows) in block.0.as_chunks::<4>().0.iter().enumerate() {
        [w[0][t], w[1][t]] = load_lanes(i, rows);
    }
    let after = compressed(i, before, w);
    store_lanes(i, after.map(|s| i.abcd(s)), first);
    store_lanes(i, after.map(|s| i.efgh(s)), second);
}

/// [`super::Engine::compress_one`].
#[inline(always)]
pub fn compress_one<I: Instructions>(i: I, state: &mut [u32; 8], block: &[u32; 16]) {
    let [abcd, efgh] = state.as_chunks_mut::<4>().0 else {
        unreachable!()
    };
    let before = i.state(i.load(abcd), i.load(efgh));
    let mut w = [i.load(abcd); 4];
    for (w, four) in w.iter_mut().zip(block.as_chunks::<4>().0) {
        *w = i.load(four);
    }
    let [after] = compressed(i, [before], [w]);
    i.store(i.abcd(after), abcd);
    i.store(i.efgh(after), efgh);
}

/// [`super::Engine::chain`].
#[inline(always)]
pub fn chain<I: Instructions>(i: I, seed: &[u32; 8], chains: &mut Chains<2>, steps: u32) {
    // Words 4 to 7 of the block: the last of the address, 16 bits of the number of
    // the step, and from there on the value, whose words are thus 16 bits off.
    const TO_4: [u8; 16] = [
        0x80, 0x80, 0x80, 0x80, 2, 3, 0x80, 0x80, 6, 7, 0, 1, 10, 11, 4, 5,
    ];
    // Words 8 to 11: the rest of the value.
    const TO_8: [u8; 16] = [
        14, 15, 8, 9, 0x80, 0x80, 12, 13, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80,
    ];
    let [a, b, c, d, e, f, g, h] = *seed;
    let seed = i.state(i.load(&[a, b, c, d]), i.load(&[e, f, g, h]));
    let [a0, a1, a2, a3, a4] = chains.address.0;
    let address = load_lanes(i, &[a0, a1, a2, a3]);
    let mut value = load_lanes(i, &chains.value.0);
    let end = i.load(&[0, 0x8000, 0, 0]);
    let bits = i.load(&[0, 0, 0, F_BITS]);
    let mut rest = [0, 1].map(|j| i.load(&[a4[j], chains.step.0[0][j] << 16, 0, 0]));
    let one = i.load(&[0, 1 << 16, 0, 0]);
    for _ in 0..steps {
        let w = [0, 1].map(|j| {
            [
                address[j],
                i.or(i.pick(value[j], &TO_4), rest[j]),
                i.or(i.pick(value[j], &TO_8), end),
                bits,
            ]
        });
        value = compressed(i, [seed; 2], w).map(|s| i.abcd(s));
        rest = rest.map(|r| i.plus(r, one));
    }
    store_lanes(i, value, &mut chains.value.0);
    for step in &mut chains.step.0[0] {
        *step += steps;
    }
}
