//! GHASH (SP 800-38D §6.4) without a table and without the instructions for the
//! carry-less product of 64 by 64 bits.
//!
//! # Carry-less products from integer products
//!
//! An integer product of two numbers whose set bits are at least `s` apart, and
//! of which no position of the product collects `2^s` or more partial products,
//! has the carry-less product in those positions: the carries only reach the
//! `s - 1` positions above, which belong to other classes. So each operand is
//! split into the `s` classes of its bits by position modulo `s`, every pair of
//! classes is multiplied, and of each product only the class it belongs to is
//! kept. This is the "multiplication with holes" that Thomas Pornin describes
//! in "Constant-Time Mul" (BearSSL documentation, bearssl.org/ctmul.html).
//!
//! It is here in two sizes:
//!
//! * [`narrow`]: 32 by 32 bits, four classes. A class of 32 bits has eight, so
//!   that no position collects more than 8 < 2^4 partial products. 16
//!   multiplications for each product, two of them at once: with SSE2 on x86 and
//!   x86-64 (`PMULUDQ`), or one after the other on other processors with 32 bits.
//! * [`wide::Integers`]: 64 by 64 bits, five classes of at most 13 bits,
//!   13 < 2^5. 25 multiplications. For the other processors with 64 bits.
//!
//! (BearSSL's own code takes four classes of 64 bits and the low half of the
//! product, with the operands' bits reversed for the high half.)
//!
//! Integer multiplication takes the same time for all operands on the processors
//! that this is for (x86, x86-64, AArch64, the application processors among the
//! 32-bit Arm ones, RISC-V 64 and the like); it does not on some small
//! microcontrollers, which this crate is not for.
//!
//! # Carry-less products from those of bytes
//!
//! AArch64 has the carry-less products of eight pairs of bytes in one instruction
//! (`PMULL` on bytes, a part of NEON itself and not of the cryptography extension).
//! Eight of them, with one operand rotated by 0 to 7 bytes, are all 64 products of
//! the bytes of two 64-bit numbers. That use of it is from Câmara, Gouvêa, López
//! and Dahab, "Fast Software Polynomial Multiplication on ARM Processors Using the
//! NEON Engine" (MoCrySEN 2013). [`wide::Bytes`] keeps a sum for each of the eight
//! rotations and puts the products in their places once for a whole group.
//!
//! # The field
//!
//! As in the kernels (`accel/gcm.rs`): a block loaded as a big-endian 128-bit
//! integer, `phi(a)`; the product of two such values, Montgomery-reduced by
//! `y^128` modulo the reflected polynomial `P = y^128 + y^127 + y^126 + y^121 +
//! 1`, is `phi(a) * phi(b) * y^-128`; so the key holds `phi(H^p) * y`. The
//! reduction is written out with shifts (see [`reduce`]).

/// The hash key's powers, and the products with them, that this target uses.
#[cfg(any(
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ),
    not(target_pointer_width = "64")
))]
pub(crate) use narrow::{group, Powers};
#[cfg(not(any(
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ),
    not(target_pointer_width = "64")
)))]
pub(crate) use wide::{group, Powers};

/// `T * y^-128 mod P` for the 256-bit `T = hi * 2^128 + lo`.
///
/// `Q = lo * P^-1 mod y^128` makes `T + Q * P` a multiple of `y^128`. Because
/// `P = 1 + y^121 + y^126 + y^127` modulo `y^128`, and the shifts are large, `Q`
/// is `lo ^ lo << 121 ^ lo << 126 ^ lo << 127`. The quotient is then `hi`, plus
/// `Q` (from `y^128`) and the parts of `Q * (y^127 + y^126 + y^121)` above
/// `y^128`: `Q >> 1`, `Q >> 2` and `Q >> 7`.
#[inline(always)]
fn reduce(hi: u128, lo: u128) -> u128 {
    let q = lo ^ (lo << 121) ^ (lo << 126) ^ (lo << 127);
    hi ^ q ^ (q >> 1) ^ (q >> 2) ^ (q >> 7)
}

/// `phi(H) * y mod P` from `phi(H)`, the entry of `H` itself: a shift, and the bit
/// shifted out reduced by `P`'s lower terms, selected by a mask and not by a
/// branch.
fn first_entry(h: u128) -> u128 {
    let carry = 0u128.wrapping_sub(h >> 127);
    (h << 1) ^ (carry & ((0xC2 << 120) | 1))
}

/// The reduced sum of the products of the halves of 128-bit operands: of the low
/// halves, of the high ones, and of the sums of the two (Karatsuba).
#[inline(always)]
fn reduce_halves(lo: u128, mid: u128, hi: u128) -> u128 {
    let mid = mid ^ lo ^ hi;
    reduce(hi ^ (mid >> 64), lo ^ (mid << 64))
}

/// Products of 64 by 64 bits, for processors with 64-bit registers.
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "one of the two sizes is not used")
)]
mod wide {
    use super::{first_entry, reduce_halves};

    #[cfg(all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ))]
    pub(super) use neon::Bytes;
    #[cfg(all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ))]
    use Bytes as Native;
    #[cfg(not(all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    )))]
    use Integers as Native;

    /// The sum of carry-less products of 64 by 64 bits.
    pub(super) trait Sum: Copy {
        fn new() -> Self;
        /// Adds `x * y`.
        fn add(&mut self, x: u64, y: u64);
        fn total(&self) -> u128;
    }

    /// Products made of integer products.
    #[derive(Clone, Copy)]
    pub(super) struct Integers(u128);

    impl Sum for Integers {
        #[inline(always)]
        fn new() -> Self {
            Integers(0)
        }
        #[inline(always)]
        fn add(&mut self, x: u64, y: u64) {
            self.0 ^= clmul(x, &classes(y));
        }
        #[inline(always)]
        fn total(&self) -> u128 {
            self.0
        }
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ))]
    mod neon {
        use super::Sum;
        use core::arch::aarch64::*;

        /// Products made of those of bytes: number `r` has, in its 16-bit lane `i`,
        /// the products of byte `i` of one operand and byte `(i + r) % 8` of the
        /// other.
        #[derive(Clone, Copy)]
        pub(crate) struct Bytes([uint8x16_t; 8]);

        impl Sum for Bytes {
            #[inline(always)]
            fn new() -> Self {
                // SAFETY: NEON is enabled for the whole build: the module is
                // compiled only then.
                Bytes([unsafe { vdupq_n_u8(0) }; 8])
            }

            #[inline(always)]
            fn add(&mut self, x: u64, y: u64) {
                // SAFETY: as above.
                unsafe {
                    let (x, y) = (vcreate_p8(x), vcreate_p8(y));
                    macro_rules! products {
                        ($($r:literal)*) => {$({
                            let product = vmull_p8(x, vext_p8::<$r>(y, y));
                            self.0[$r] = veorq_u8(self.0[$r], vreinterpretq_u8_p16(product));
                        })*};
                    }
                    products!(0 1 2 3 4 5 6 7);
                }
            }

            #[inline(always)]
            fn total(&self) -> u128 {
                let mut sum = 0;
                for (r, products) in self.0.iter().enumerate() {
                    let mut bytes = [0u8; 16];
                    // SAFETY: as above; the store is of the 16 bytes of `bytes`.
                    unsafe { vst1q_u8(bytes.as_mut_ptr(), *products) };
                    let x = u128::from_le_bytes(bytes);
                    // Lane `i` is at bit `16 * i`. The product belongs at bit
                    // `8 * (i + r)` more than `8 * i`, or at 64 less than that if
                    // the rotation has brought byte `i + r - 8` there.
                    if r == 0 {
                        sum ^= x;
                    } else {
                        let low = x & (u128::MAX >> (16 * r));
                        sum ^= (low << (8 * r)) ^ ((x ^ low) >> (64 - 8 * r));
                    }
                }
                sum
            }
        }
    }

    /// Bits 0, 5, 10, .. 60: the first of the five classes of a 64-bit word.
    const CLASS: u64 = 0x1084_2108_4210_8421;

    /// The positions of the five classes in a product of 128 bits.
    const PRODUCT_CLASS: [u128; 5] = {
        let mut m = [0u128; 5];
        let mut pos = 0;
        while pos < 128 {
            m[pos % 5] |= 1 << pos;
            pos += 1;
        }
        m
    };

    /// The carry-less product of `x` and `y`, of which `ys` are the five classes.
    #[inline(always)]
    fn clmul(x: u64, ys: &[u64; 5]) -> u128 {
        let xs = [
            x & CLASS,
            x & (CLASS << 1),
            x & (CLASS << 2),
            x & (CLASS << 3),
            x & (CLASS << 4),
        ];
        let mut z = 0;
        // Written out by the compiler: the indices are constants.
        for c in 0..5 {
            let mut sum = 0u128;
            for (i, x) in xs.iter().enumerate() {
                sum ^= u128::from(*x) * u128::from(ys[(c + 5 - i) % 5]);
            }
            z |= sum & PRODUCT_CLASS[c];
        }
        z
    }

    /// The five classes of `y`.
    #[inline(always)]
    fn classes(y: u64) -> [u64; 5] {
        [
            y & CLASS,
            y & (CLASS << 1),
            y & (CLASS << 2),
            y & (CLASS << 3),
            y & (CLASS << 4),
        ]
    }

    /// A power of the hash key as the products need it: the two halves of
    /// `phi(H^p) * y` and their sum, for Karatsuba's three products.
    #[derive(Clone, Copy)]
    #[repr(C)]
    struct Power {
        halves: [u64; 3],
    }

    impl Power {
        fn new(x: u128) -> Self {
            let (hi, lo) = ((x >> 64) as u64, x as u64);
            Power {
                halves: [lo, hi, lo ^ hi],
            }
        }

        fn value(&self) -> u128 {
            (u128::from(self.halves[1]) << 64) | u128::from(self.halves[0])
        }
    }

    /// Entry `p - 1` is that of `H^p`.
    #[derive(Clone, Copy)]
    #[repr(C)]
    pub(crate) struct Powers([Power; 8]);

    // SAFETY: numbers, of which all zeroes are a value, and which own nothing.
    unsafe impl secret_bytes::Plain for Powers {}

    /// The partial products of a group of blocks, in Karatsuba's form, before the
    /// reduction: of the low halves, of the high ones, and of their sums.
    #[derive(Clone, Copy)]
    struct Sums<S>([S; 3]);

    impl<S: Sum> Sums<S> {
        #[inline(always)]
        fn new() -> Self {
            Sums([S::new(); 3])
        }

        /// Adds `x * H^p`, with `power` the table entry of `H^p`.
        #[inline(always)]
        fn add(&mut self, x: u128, power: &Power) {
            let (x1, x0) = ((x >> 64) as u64, x as u64);
            for ((sum, x), h) in self.0.iter_mut().zip([x0, x1, x0 ^ x1]).zip(power.halves) {
                sum.add(x, h);
            }
        }

        /// The reduced sum.
        #[inline(always)]
        fn reduce(&self) -> u128 {
            let [lo, hi, mid] = self.0.each_ref().map(S::total);
            reduce_halves(lo, mid, hi)
        }
    }

    impl Powers {
        /// Fills the table from `h = phi(AES_K(0))`.
        pub(crate) fn fill(&mut self, h: u128) {
            let powers = &mut self.0;
            powers[0] = Power::new(first_entry(h));
            for p in 2..=8 {
                // The product of two entries is the entry of the summed exponent.
                let mut sums = Sums::<Native>::new();
                sums.add(powers[p / 2 - 1].value(), &powers[p - p / 2 - 1]);
                powers[p - 1] = Power::new(sums.reduce());
            }
        }
    }

    /// Absorbs the first `count` blocks, `1 <= count <= 8`, into the GHASH state
    /// `y`: `(y ^ B0) * H^count ^ B1 * H^(count - 1) ^ .. ^ B(count-1) * H`.
    #[inline(always)]
    pub(crate) fn group(powers: &Powers, y: u128, blocks: &[[u8; 16]; 8], count: usize) -> u128 {
        group_with::<Native>(powers, y, blocks, count)
    }

    #[inline(always)]
    pub(super) fn group_with<S: Sum>(
        powers: &Powers,
        y: u128,
        blocks: &[[u8; 16]; 8],
        count: usize,
    ) -> u128 {
        debug_assert!((1..=8).contains(&count));
        let mut sums = Sums::<S>::new();
        for (i, block) in blocks.iter().enumerate().take(count) {
            let mut x = u128::from_be_bytes(*block);
            if i == 0 {
                x ^= y;
            }
            sums.add(x, &powers.0[count - 1 - i]);
        }
        sums.reduce()
    }

    #[cfg(test)]
    pub(super) fn product<S: Sum>(x: u64, y: u64) -> u128 {
        let mut sum = S::new();
        sum.add(x, y);
        sum.total()
    }

    #[cfg(test)]
    pub(super) type Best = Native;
}

/// Products of 32 by 32 bits, two at once.
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "one of the two sizes is not used")
)]
mod narrow {
    use super::{first_entry, reduce_halves};
    use core::ops::{BitAnd, BitOr, BitXor};

    #[cfg(not(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    )))]
    use self::Scalar as Native;
    #[cfg(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ))]
    use sse2::V as Native;

    /// Two lanes of 64 bits.
    pub(super) trait Lanes:
        Copy + BitXor<Output = Self> + BitAnd<Output = Self> + BitOr<Output = Self>
    {
        fn new(a: u64, b: u64) -> Self;
        /// The product of the low 32 bits of each lane.
        fn mul(self, other: Self) -> Self;
        /// Each lane shifted by 32 bits.
        fn up(self) -> Self;
        fn down(self) -> Self;
        /// XOR of the lanes.
        fn fold(self) -> u64;
        /// Two blocks as `phi`: the low halves, and the high ones.
        fn load(a: &[u8; 16], b: &[u8; 16]) -> [Self; 2];
    }

    /// Two integers, for processors without vectors that this module uses, and for
    /// the tests everywhere.
    #[derive(Clone, Copy)]
    pub(super) struct Scalar([u64; 2]);

    impl BitXor for Scalar {
        type Output = Self;
        #[inline(always)]
        fn bitxor(self, o: Self) -> Self {
            Scalar([self.0[0] ^ o.0[0], self.0[1] ^ o.0[1]])
        }
    }

    impl BitAnd for Scalar {
        type Output = Self;
        #[inline(always)]
        fn bitand(self, o: Self) -> Self {
            Scalar([self.0[0] & o.0[0], self.0[1] & o.0[1]])
        }
    }

    impl BitOr for Scalar {
        type Output = Self;
        #[inline(always)]
        fn bitor(self, o: Self) -> Self {
            Scalar([self.0[0] | o.0[0], self.0[1] | o.0[1]])
        }
    }

    impl Lanes for Scalar {
        #[inline(always)]
        fn new(a: u64, b: u64) -> Self {
            Scalar([a, b])
        }
        #[inline(always)]
        fn mul(self, o: Self) -> Self {
            let mul = |a: u64, b: u64| u64::from(a as u32) * u64::from(b as u32);
            Scalar([mul(self.0[0], o.0[0]), mul(self.0[1], o.0[1])])
        }
        #[inline(always)]
        fn up(self) -> Self {
            Scalar(self.0.map(|x| x << 32))
        }
        #[inline(always)]
        fn down(self) -> Self {
            Scalar(self.0.map(|x| x >> 32))
        }
        #[inline(always)]
        fn fold(self) -> u64 {
            self.0[0] ^ self.0[1]
        }
        #[inline(always)]
        fn load(a: &[u8; 16], b: &[u8; 16]) -> [Self; 2] {
            let [a, b] = [a, b].map(|x| u128::from_be_bytes(*x));
            [
                Scalar([a as u64, b as u64]),
                Scalar([(a >> 64) as u64, (b >> 64) as u64]),
            ]
        }
    }

    #[cfg(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ))]
    mod sse2 {
        use super::Lanes;
        #[cfg(target_arch = "x86")]
        use core::arch::x86::*;
        #[cfg(target_arch = "x86_64")]
        use core::arch::x86_64::*;
        use core::ops::{BitAnd, BitOr, BitXor};

        #[derive(Clone, Copy)]
        pub(crate) struct V(__m128i);

        impl BitXor for V {
            type Output = Self;
            #[inline(always)]
            fn bitxor(self, o: Self) -> Self {
                // SAFETY: SSE2 is enabled for the whole build: the module is
                // compiled only then.
                unsafe { V(_mm_xor_si128(self.0, o.0)) }
            }
        }

        impl BitAnd for V {
            type Output = Self;
            #[inline(always)]
            fn bitand(self, o: Self) -> Self {
                // SAFETY: as above.
                unsafe { V(_mm_and_si128(self.0, o.0)) }
            }
        }

        impl BitOr for V {
            type Output = Self;
            #[inline(always)]
            fn bitor(self, o: Self) -> Self {
                // SAFETY: as above.
                unsafe { V(_mm_or_si128(self.0, o.0)) }
            }
        }

        impl Lanes for V {
            #[inline(always)]
            fn new(a: u64, b: u64) -> Self {
                // SAFETY: as above.
                unsafe { V(_mm_set_epi64x(b as i64, a as i64)) }
            }
            #[inline(always)]
            fn mul(self, o: Self) -> Self {
                // SAFETY: as above.
                unsafe { V(_mm_mul_epu32(self.0, o.0)) }
            }
            #[inline(always)]
            fn up(self) -> Self {
                // SAFETY: as above.
                unsafe { V(_mm_slli_epi64::<32>(self.0)) }
            }
            #[inline(always)]
            fn down(self) -> Self {
                // SAFETY: as above.
                unsafe { V(_mm_srli_epi64::<32>(self.0)) }
            }
            #[inline(always)]
            fn fold(self) -> u64 {
                let mut x = 0;
                // SAFETY: as above; the store is of the 8 bytes of `x`.
                unsafe {
                    let v = _mm_xor_si128(self.0, _mm_unpackhi_epi64(self.0, self.0));
                    _mm_storel_epi64((&raw mut x).cast(), v);
                }
                x
            }
            #[inline(always)]
            fn load(a: &[u8; 16], b: &[u8; 16]) -> [Self; 2] {
                // SAFETY: as above; each load is of the 16 bytes of a block.
                unsafe {
                    // Reverses the bytes of each half, by pairs and then the pairs.
                    let load = |x: &[u8; 16]| {
                        let x = _mm_loadu_si128(x.as_ptr().cast());
                        let x = _mm_or_si128(_mm_slli_epi16::<8>(x), _mm_srli_epi16::<8>(x));
                        _mm_shufflehi_epi16::<0x1B>(_mm_shufflelo_epi16::<0x1B>(x))
                    };
                    let (a, b) = (load(a), load(b));
                    // The first eight bytes are the high half.
                    [V(_mm_unpackhi_epi64(a, b)), V(_mm_unpacklo_epi64(a, b))]
                }
            }
        }
    }

    /// Bits 0, 4, 8, .. 60: the first of the four classes, of each half of 32 bits
    /// as well as of the whole.
    const CLASS: u64 = 0x1111_1111_1111_1111;

    /// The classes of `x`.
    #[inline(always)]
    fn classes<V: Lanes>(x: V) -> [V; 4] {
        let class = |c| x & V::new(CLASS << c, CLASS << c);
        [class(0), class(1), class(2), class(3)]
    }

    /// Sums of products of 64 by 64 bits, each lane by itself, before the classes
    /// are picked out of them. Karatsuba again: the products of the low 32 bits,
    /// of the high ones, and of the sums of the two, each in four classes.
    ///
    /// A sum of *whole* products still has the right bits in the positions of its
    /// class: they are added with XOR, without a carry.
    #[derive(Clone, Copy)]
    struct Sums<V>([[V; 4]; 3]);

    impl<V: Lanes> Sums<V> {
        #[inline(always)]
        fn new() -> Self {
            Sums([[V::new(0, 0); 4]; 3])
        }

        /// Adds `x * y` in each lane.
        #[inline(always)]
        fn add(&mut self, x: V, y: V) {
            // (Not with `map`, of which the compiler makes calls on ARMv7.)
            let (x0, y0, sums) = (classes(x), classes(y), &mut self.0);
            let down = |v: &[V; 4]| [v[0].down(), v[1].down(), v[2].down(), v[3].down()];
            let (x1, y1) = (down(&x0), down(&y0));
            add_products(&mut sums[0], &x0, &y0);
            add_products(&mut sums[1], &x1, &y1);
            let both =
                |a: &[V; 4], b: &[V; 4]| [a[0] ^ b[0], a[1] ^ b[1], a[2] ^ b[2], a[3] ^ b[3]];
            add_products(&mut sums[2], &both(&x0, &x1), &both(&y0, &y1));
        }

        /// The sum of the two lanes.
        #[inline(always)]
        fn total(&self) -> u128 {
            let (mut lo, mut hi) = (V::new(0, 0), V::new(0, 0));
            let [low, high, both] = &self.0;
            for (c, ((&low, &high), &both)) in low.iter().zip(high).zip(both).enumerate() {
                let mid = both ^ low ^ high;
                // A shift by 32 bits moves each class to itself.
                let mask = V::new(CLASS << c, CLASS << c);
                lo = lo | ((low ^ mid.up()) & mask);
                hi = hi | ((high ^ mid.down()) & mask);
            }
            u128::from(hi.fold()) << 64 | u128::from(lo.fold())
        }
    }

    /// Adds the 16 products of the low 32 bits of two sets of classes.
    #[inline(always)]
    fn add_products<V: Lanes>(sums: &mut [V; 4], x: &[V; 4], y: &[V; 4]) {
        // Written out by the compiler: the indices are constants.
        for (c, sum) in sums.iter_mut().enumerate() {
            let product = |i: usize| x[i].mul(y[(c + 4 - i) % 4]);
            *sum = *sum ^ (product(0) ^ product(1)) ^ (product(2) ^ product(3));
        }
    }

    /// The halves of `phi(H^p) * y`: the low ones, the high ones and their sums,
    /// with `H^p` at index `8 - p`, so that the blocks of a group and their powers
    /// sit in the same order in memory.
    #[derive(Clone, Copy)]
    #[repr(C)]
    pub(crate) struct Powers([[u64; 8]; 3]);

    // SAFETY: numbers, of which all zeroes are a value, and which own nothing.
    unsafe impl secret_bytes::Plain for Powers {}

    impl Powers {
        /// Fills the table from `h = phi(AES_K(0))`.
        pub(crate) fn fill(&mut self, h: u128) {
            self.set(1, first_entry(h));
            for p in 2..=8 {
                // The product of two entries is the entry of the summed exponent.
                let ([a, b], halves) = ([8 - p / 2, 8 - (p - p / 2)], &self.0);
                let mut sums = [Sums::<Native>::new(); 3];
                for (sums, half) in sums.iter_mut().zip(halves) {
                    sums.add(Lanes::new(half[a], 0), Lanes::new(half[b], 0));
                }
                let (lo, hi, mid) = (sums[0].total(), sums[1].total(), sums[2].total());
                self.set(p, reduce_halves(lo, mid, hi));
            }
        }

        fn set(&mut self, p: usize, x: u128) {
            let (hi, lo) = ((x >> 64) as u64, x as u64);
            for (halves, x) in self.0.iter_mut().zip([lo, hi, lo ^ hi]) {
                halves[8 - p] = x;
            }
        }
    }

    /// Absorbs the first `count` blocks, `1 <= count <= 8`, into the GHASH state
    /// `y`: `(y ^ B0) * H^count ^ B1 * H^(count - 1) ^ .. ^ B(count-1) * H`.
    #[inline(always)]
    pub(crate) fn group(powers: &Powers, y: u128, blocks: &[[u8; 16]; 8], count: usize) -> u128 {
        group_with::<Native>(powers, y, blocks, count)
    }

    #[inline(always)]
    pub(super) fn group_with<V: Lanes>(
        powers: &Powers,
        y: u128,
        blocks: &[[u8; 16]; 8],
        count: usize,
    ) -> u128 {
        debug_assert!((1..=8).contains(&count));
        let mut sums = [Sums::<V>::new(); 3];
        // Two blocks at a time. If they are an odd number, the first shares its
        // pair with a block of zeroes before it.
        let (mut i, mut y) = (count & 1, y);
        if i == 1 {
            let [lo, hi] = V::load(&[0; 16], &blocks[0]);
            let y0 = V::new(0, y as u64);
            let y1 = V::new(0, (y >> 64) as u64);
            add_pair(&mut sums, lo ^ y0, hi ^ y1, powers, 7 - count);
            y = 0;
        }
        while i < count {
            let [mut lo, mut hi] = V::load(&blocks[i], &blocks[i + 1]);
            if i == 0 {
                lo = lo ^ V::new(y as u64, 0);
                hi = hi ^ V::new((y >> 64) as u64, 0);
            }
            add_pair(&mut sums, lo, hi, powers, 8 - count + i);
            i += 2;
        }
        let (lo, hi, mid) = (sums[0].total(), sums[1].total(), sums[2].total());
        reduce_halves(lo, mid, hi)
    }

    /// Adds the products of two blocks, given as the low halves and the high ones,
    /// with entries `at` and `at + 1` of the table.
    #[inline(always)]
    fn add_pair<V: Lanes>(sums: &mut [Sums<V>; 3], lo: V, hi: V, powers: &Powers, at: usize) {
        for ((sums, x), h) in sums.iter_mut().zip([lo, hi, lo ^ hi]).zip(&powers.0) {
            sums.add(x, V::new(h[at], h[at + 1]));
        }
    }

    #[cfg(test)]
    pub(super) fn products<V: Lanes>(x: [u64; 2], y: [u64; 2]) -> u128 {
        let mut sums = Sums::<V>::new();
        sums.add(V::new(x[0], x[1]), V::new(y[0], y[1]));
        sums.total()
    }

    #[cfg(test)]
    pub(super) type Vector = Native;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Carry-less product, a bit at a time.
    fn slow(x: u64, y: u64) -> u128 {
        let mut z = 0;
        for i in 0..64 {
            z ^= (u128::from(y) << i) * u128::from((x >> i) & 1);
        }
        z
    }

    fn random() -> impl FnMut() -> u64 {
        let mut s = 0x0123_4567_89AB_CDEFu64;
        move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        }
    }

    #[track_caller]
    fn check(x: u64, y: u64) {
        let want = slow(x, y);
        assert_eq!(wide::product::<wide::Integers>(x, y), want, "{x:x} {y:x}");
        assert_eq!(wide::product::<wide::Best>(x, y), want, "{x:x} {y:x}");
        // In each lane, with something else beside it.
        let (x1, y1) = (!x.rotate_left(17), y ^ x);
        let both = want ^ slow(x1, y1);
        for (x, y) in [([x, x1], [y, y1]), ([x1, x], [y1, y])] {
            assert_eq!(narrow::products::<narrow::Scalar>(x, y), both);
            assert_eq!(narrow::products::<narrow::Vector>(x, y), both);
        }
    }

    #[test]
    fn products_are_carry_less() {
        let mut next = random();
        let ones = [u64::MAX / 15, u64::MAX / 31, u64::MAX];
        let mut special = vec![0, 1, 1 << 63, u64::MAX >> 1, 0xffff_ffff, !0 << 32];
        for x in ones {
            // Each class full: the most that a position can collect.
            special.extend((0..5).flat_map(|c| [x << c, !(x << c)]));
        }
        for &x in &special {
            for &y in &special {
                check(x, y);
            }
        }
        for _ in 0..if cfg!(miri) { 20 } else { 100_000 } {
            check(next(), next());
        }
    }

    /// Both sizes, on the vectors and without them, for every length of a group;
    /// with keys and blocks that are all ones too.
    #[test]
    fn groups_agree() {
        let mut next = random();
        for n in 0..if cfg!(miri) { 2 } else { 1000 } {
            let mut number = || match n % 3 {
                0 => u128::MAX << (n / 3 % 128),
                _ => u128::from(next()) << 64 | u128::from(next()),
            };
            let (h, y) = (number(), number());
            let blocks: [[u8; 16]; 8] = std::array::from_fn(|_| number().to_be_bytes());
            // SAFETY: tables of numbers.
            let (mut a, mut b): (wide::Powers, narrow::Powers) =
                unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
            a.fill(h);
            b.fill(h);
            for count in 1..=8 {
                let want = wide::group_with::<wide::Integers>(&a, y, &blocks, count);
                assert_eq!(wide::group(&a, y, &blocks, count), want, "{count}");
                assert_eq!(narrow::group(&b, y, &blocks, count), want, "{count}");
                let scalar = narrow::group_with::<narrow::Scalar>(&b, y, &blocks, count);
                assert_eq!(scalar, want, "{count}");
            }
        }
    }
}
