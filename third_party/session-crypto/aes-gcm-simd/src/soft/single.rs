//! AES-256 a block at a time, for the two parts of a key setup that have no use for
//! eight blocks: the key schedule, each word of which is made from the one before
//! it, and `AES_K(0)`, the key of GHASH. For processors with an instruction that
//! looks sixteen bytes up in a register: `PSHUFB` of SSSE3 and `TBL` of AArch64.
//!
//! The S-box is a table here, but no address depends on a secret: all of its 256
//! bytes are loaded into registers, each time, and every byte is looked up in all of
//! them. The instruction gives 0 for a number that is out of its range, so that the
//! lookups only have to be added up. For one block that is a fraction of the
//! instructions of the circuit in `aes.rs`, which does eight blocks in the same time.
//! (To move bytes about by such instructions is the idea of Hamburg, "Accelerating
//! AES with Vector Permute Instructions", CHES 2009, who needs fewer lookups, in
//! tables of 16 bytes for the arithmetic of GF(2^4).)

/// The S-box (FIPS 197 §5.1.1), at a multiple of 64 bytes.
#[repr(C, align(64))]
struct SBox([u8; 256]);

static S_BOX: SBox = SBox({
    // `p` runs through the powers of 3, which are all numbers but 0, and `q` through
    // their inverses.
    let (mut s, mut p, mut q) = ([0u8; 256], 1u8, 1u8);
    loop {
        // Times 3, and divided by 3.
        p ^= (p << 1) ^ if p & 0x80 != 0 { 0x1b } else { 0 };
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        q ^= if q & 0x80 != 0 { 0x09 } else { 0 };
        let turned = q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4);
        s[p as usize] = q ^ turned ^ 0x63;
        if p == 1 {
            break;
        }
    }
    s[0] = 0x63;
    s
});

/// The state of one block in a register.
///
/// # Safety
///
/// A type may use instructions that not every processor of its architecture has. Its
/// values are made only by [`Block::load`], whose callers vouch that this processor
/// has them; every other method may then rely on it.
pub(super) unsafe trait Block: Copy {
    /// # Safety
    ///
    /// This processor has the instructions of the type.
    unsafe fn load(bytes: &[u8; 16]) -> Self;
    fn store(self, bytes: &mut [u8; 16]);
    fn xor(self, other: Self) -> Self;
    /// Byte `from[i]` at each `i`, or zero if `from[i]` is [`NONE`].
    fn moved(self, from: &[u8; 16]) -> Self;
    /// Every byte times 2 in GF(2^8).
    fn double(self) -> Self;
    /// The S-box on every byte.
    fn sub_bytes(self) -> Self;
}

/// Not a byte of the block: see [`Block::moved`].
const NONE: u8 = 0x80;

/// The fifteen round keys of `key` (FIPS 197 §5.2), as `aes::schedule` writes them,
/// and `AES_K(0)`, which is returned. Each round is encrypted as soon as its key is
/// there: the two chains of S-boxes, which are what takes the time, run side by side.
///
/// # Safety
///
/// This processor has the instructions of `B`.
#[inline(always)]
pub(super) unsafe fn keys_and_zero<B: Block>(
    key: &[u8; 32],
    round_keys: &mut [[u8; 16]; 15],
) -> [u8; 16] {
    // The last word of a block in all four, as it is and turned by a byte (RotWord).
    const LAST: [u8; 16] = [
        12, 13, 14, 15, 12, 13, 14, 15, 12, 13, 14, 15, 12, 13, 14, 15,
    ];
    const TURNED: [u8; 16] = [
        13, 14, 15, 12, 13, 14, 15, 12, 13, 14, 15, 12, 13, 14, 15, 12,
    ];
    const SHIFT_ROWS: [u8; 16] = [0, 5, 10, 15, 4, 9, 14, 3, 8, 13, 2, 7, 12, 1, 6, 11];
    // Each word one further, and two further.
    const WORD: [u8; 16] = [NONE, NONE, NONE, NONE, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
    const WORDS: [u8; 16] = [
        NONE, NONE, NONE, NONE, NONE, NONE, NONE, NONE, 0, 1, 2, 3, 4, 5, 6, 7,
    ];
    // Each column up by one row, and by two.
    const ROW: [u8; 16] = [1, 2, 3, 0, 5, 6, 7, 4, 9, 10, 11, 8, 13, 14, 15, 12];
    const ROWS: [u8; 16] = [2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13];
    const RCON: [u8; 16] = [1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];
    let [key0, key1] = key.as_chunks::<16>().0 else {
        unreachable!("32 bytes are two blocks")
    };
    // SAFETY: the caller's processor.
    let (mut keys, mut rcon) = unsafe { ([B::load(key0), B::load(key1)], B::load(&RCON)) };
    let mut state = keys[0];
    keys[0].store(&mut round_keys[0]);
    keys[1].store(&mut round_keys[1]);
    for r in 1..15 {
        if r > 1 {
            // Round keys come from the two halves of the key in turn. Word `i` of the
            // new one is the sum of words `0..=i` of the one before the last and of the
            // last word of the last one, through the S-box.
            let (old, last) = (keys[r % 2], keys[(r + 1) % 2]);
            let t = if r % 2 == 0 {
                let t = last.moved(&TURNED).sub_bytes().xor(rcon);
                // Six times, from 1.
                rcon = rcon.double();
                t
            } else {
                last.moved(&LAST).sub_bytes()
            };
            let sums = old.xor(old.moved(&WORD));
            let sums = sums.xor(sums.moved(&WORDS));
            keys[r % 2] = sums.xor(t);
            keys[r % 2].store(&mut round_keys[r]);
        }
        state = state.moved(&SHIFT_ROWS).sub_bytes();
        if r < 14 {
            // MixColumns: `2 * (a + b) + b + (c + d)` for the rows `a b c d` from each
            // one on.
            let b = state.moved(&ROW);
            let ab = state.xor(b);
            state = ab.double().xor(b.xor(ab.moved(&ROWS)));
        }
        state = state.xor(keys[r % 2]);
    }
    let mut h = [0; 16];
    state.store(&mut h);
    h
}

#[cfg(target_arch = "x86_64")]
pub(super) mod x86 {
    use super::{Block, S_BOX};
    use core::arch::x86_64::*;

    /// What the two types have in common: SSE2 and SSSE3.
    macro_rules! common {
        () => {
            #[inline(always)]
            unsafe fn load(bytes: &[u8; 16]) -> Self {
                // SAFETY: SSE2; 16 bytes.
                Self(unsafe { _mm_loadu_si128(bytes.as_ptr().cast()) })
            }
            #[inline(always)]
            fn store(self, bytes: &mut [u8; 16]) {
                // SAFETY: as above.
                unsafe { _mm_storeu_si128(bytes.as_mut_ptr().cast(), self.0) }
            }
            #[inline(always)]
            fn xor(self, other: Self) -> Self {
                // SAFETY: SSE2.
                Self(unsafe { _mm_xor_si128(self.0, other.0) })
            }
            #[inline(always)]
            fn moved(self, from: &[u8; 16]) -> Self {
                // SAFETY: SSSE3, which this processor has if there is a value of the
                // type; 16 bytes.
                Self(unsafe { _mm_shuffle_epi8(self.0, _mm_loadu_si128(from.as_ptr().cast())) })
            }
            #[inline(always)]
            fn double(self) -> Self {
                // SAFETY: SSE2.
                unsafe {
                    let over = _mm_cmpgt_epi8(_mm_setzero_si128(), self.0);
                    let reduce = _mm_and_si128(over, _mm_set1_epi8(0x1b));
                    Self(_mm_xor_si128(_mm_add_epi8(self.0, self.0), reduce))
                }
            }
        };
    }

    /// For SSSE3: the table's sixteen rows one after the other.
    ///
    /// `PSHUFB` takes the low half of each byte for the place in the row, and gives 0 if
    /// the byte's top bit is set. A number with row `r` in its high half becomes 0 to 15
    /// by adding (XOR) `r << 4`, and any other 16 or more; 0x70 more, without going
    /// over 255, leaves the top bit clear in the first case and sets it in the other.
    #[derive(Clone, Copy)]
    pub(crate) struct OneRow(__m128i);

    // SAFETY: SSE2, and SSSE3 as its documentation says.
    unsafe impl Block for OneRow {
        common!();

        #[inline(always)]
        fn sub_bytes(self) -> Self {
            // SAFETY: SSSE3, as above; the loads are of the 16 rows of the table, which
            // is aligned.
            unsafe {
                let mut sum = _mm_setzero_si128();
                macro_rules! rows {
                    ($($r:literal)*) => {$(
                        let row = _mm_load_si128(S_BOX.0.as_ptr().add(16 * $r).cast());
                        let at = _mm_xor_si128(self.0, _mm_set1_epi8(($r << 4) as u8 as i8));
                        let at = _mm_adds_epu8(at, _mm_set1_epi8(0x70));
                        sum = _mm_xor_si128(sum, _mm_shuffle_epi8(row, at));
                    )*};
                }
                rows!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
                Self(sum)
            }
        }
    }

    /// For AVX2: the same two rows at a time.
    #[derive(Clone, Copy)]
    pub(crate) struct TwoRows(__m128i);

    // SAFETY: SSE2, and AVX2 (with which every processor has SSSE3) as its
    // documentation says.
    unsafe impl Block for TwoRows {
        common!();

        #[inline(always)]
        fn sub_bytes(self) -> Self {
            // SAFETY: AVX2, which this processor has if there is a value of the type;
            // the loads are of the 8 pairs of rows of the table, which is aligned.
            unsafe {
                let x = _mm256_broadcastsi128_si256(self.0);
                let mut sum = _mm256_setzero_si256();
                macro_rules! rows {
                    ($($r:literal)*) => {$(
                        let rows = _mm256_load_si256(S_BOX.0.as_ptr().add(32 * $r).cast());
                        let (even, odd) = (($r << 5) as u8 as i8, ($r << 5 | 0x10) as u8 as i8);
                        let number = _mm256_set_m128i(_mm_set1_epi8(odd), _mm_set1_epi8(even));
                        let at = _mm256_xor_si256(x, number);
                        let at = _mm256_adds_epu8(at, _mm256_set1_epi8(0x70));
                        sum = _mm256_xor_si256(sum, _mm256_shuffle_epi8(rows, at));
                    )*};
                }
                rows!(0 1 2 3 4 5 6 7);
                Self(_mm_xor_si128(
                    _mm256_castsi256_si128(sum),
                    _mm256_extracti128_si256::<1>(sum),
                ))
            }
        }
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_endian = "little",
    target_feature = "neon"
))]
pub(super) mod neon {
    use super::{Block, S_BOX};
    use core::arch::aarch64::*;

    /// `TBL` looks up in 64 bytes at a time, and gives 0 for 64 and more.
    #[derive(Clone, Copy)]
    pub(crate) struct Quarters(uint8x16_t);

    // SAFETY: NEON, which is enabled for the whole build: the module is compiled only
    // then.
    unsafe impl Block for Quarters {
        #[inline(always)]
        unsafe fn load(bytes: &[u8; 16]) -> Self {
            // SAFETY: NEON; 16 bytes.
            Self(unsafe { vld1q_u8(bytes.as_ptr()) })
        }
        #[inline(always)]
        fn store(self, bytes: &mut [u8; 16]) {
            // SAFETY: as above.
            unsafe { vst1q_u8(bytes.as_mut_ptr(), self.0) }
        }
        #[inline(always)]
        fn xor(self, other: Self) -> Self {
            // SAFETY: NEON.
            Self(unsafe { veorq_u8(self.0, other.0) })
        }
        #[inline(always)]
        fn moved(self, from: &[u8; 16]) -> Self {
            // SAFETY: NEON; 16 bytes.
            Self(unsafe { vqtbl1q_u8(self.0, vld1q_u8(from.as_ptr())) })
        }
        #[inline(always)]
        fn double(self) -> Self {
            // SAFETY: NEON.
            unsafe {
                let over = vcltzq_s8(vreinterpretq_s8_u8(self.0));
                let reduce = vandq_u8(over, vdupq_n_u8(0x1b));
                Self(veorq_u8(vshlq_n_u8::<1>(self.0), reduce))
            }
        }
        #[inline(always)]
        fn sub_bytes(self) -> Self {
            // SAFETY: NEON; the loads are of the 4 quarters of the table.
            unsafe {
                let quarter = |i: usize| vld1q_u8_x4(S_BOX.0.as_ptr().add(64 * i));
                // Less 64 at each step, modulo 256: only one of the four is below 64.
                let step = vdupq_n_u8(64);
                let x = self.0;
                let mut sum = vqtbl4q_u8(quarter(0), x);
                let x = vsubq_u8(x, step);
                sum = veorq_u8(sum, vqtbl4q_u8(quarter(1), x));
                let x = vsubq_u8(x, step);
                sum = veorq_u8(sum, vqtbl4q_u8(quarter(2), x));
                let x = vsubq_u8(x, step);
                Self(veorq_u8(sum, vqtbl4q_u8(quarter(3), x)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::aes::{self, Native, RoundKeys};
    use super::*;

    /// Each entry of the table is what the circuit makes of it, and is found by the
    /// lookup, in every place of a block.
    fn s_box<B: Block>() {
        for x in 0..=255u8 {
            let mut planes: [u8; 8] = core::array::from_fn(|i| x >> i & 1);
            aes::sub_bytes(&mut planes);
            let want = planes.iter().enumerate().fold(0x63, |y, (i, p)| y ^ p << i);
            assert_eq!(S_BOX.0[usize::from(x)], want, "{x:#04x}");
            let block: [u8; 16] = core::array::from_fn(|i| x.wrapping_add(i as u8 * 17));
            let mut got = [0u8; 16];
            // SAFETY: the caller's processor.
            unsafe { B::load(&block) }.sub_bytes().store(&mut got);
            assert_eq!(got, block.map(|x| S_BOX.0[usize::from(x)]), "{block:?}");
        }
    }

    /// The round keys of the circuit's schedule, and the ciphertext of a block of
    /// zeroes.
    fn schedule<B: Block>() {
        for n in 0..if cfg!(miri) { 4 } else { 2000u32 } {
            let key: [u8; 32] = core::array::from_fn(|i| {
                let x = (n * 32 + i as u32 + 1).wrapping_mul(0x9E37_79B1);
                match n {
                    0 => 0,
                    1 => 0xff,
                    _ => (x >> 24) as u8,
                }
            });
            let mut want = [[0u8; 16]; 15];
            aes::schedule(&key, &mut want);
            // SAFETY: planes that every processor of the architecture has.
            let mut expanded: RoundKeys<Native> = unsafe { core::mem::zeroed() };
            aes::expand(&want, &mut expanded);
            let mut zero = [[0u8; 16]; 8];
            // SAFETY: as above.
            unsafe { aes::encrypt::<Native>(&expanded, &mut zero) };
            let mut got = [[0u8; 16]; 15];
            // SAFETY: the caller's processor.
            assert_eq!(unsafe { keys_and_zero::<B>(&key, &mut got) }, zero[0]);
            assert_eq!(got, want);
        }
    }

    #[test]
    fn single_blocks_are_those_of_the_circuit() {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("ssse3") {
                s_box::<x86::OneRow>();
                schedule::<x86::OneRow>();
            }
            if std::arch::is_x86_feature_detected!("avx2") {
                s_box::<x86::TwoRows>();
                schedule::<x86::TwoRows>();
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            s_box::<neon::Quarters>();
            schedule::<neon::Quarters>();
        }
    }
}
