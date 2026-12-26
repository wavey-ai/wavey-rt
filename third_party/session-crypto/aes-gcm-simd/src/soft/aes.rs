//! AES-256 encryption (FIPS 197) in bitsliced form, eight blocks at a time,
//! without a table and without a branch.
//!
//! # Bitslicing
//!
//! After Käsper and Schwabe, "Faster and Timing-Attack Resistant AES-GCM" (CHES
//! 2009): the state of eight blocks is held in eight 128-bit *planes*, plane `i`
//! made of bit `i` of every byte. In a plane, the 32-bit lane `r` is row `r` of
//! the AES state, byte `c` of the lane its column `c`, and bit `b` of that byte
//! belongs to block `b`. SubBytes is then a circuit of logical operations on
//! whole planes, the one with 115 gates (32 AND, 83 XOR) of Boyar and Peralta ("A
//! new combinational logic minimization technique with applications to
//! cryptology", SEA 2010, IACR ePrint 2009/191), here without its four
//! negations: those add the constant 0x63, which is added to the round keys
//! instead. (Through ShiftRows and MixColumns, a state of 0x63 in every byte
//! stays what it is.)
//!
//! # Fixslicing
//!
//! After Adomnicai and Peyrin, "Fixslicing AES-like Ciphers" (TCHES 2021/1):
//! ShiftRows, which would move bytes differently in each row, is never done.
//! After round `i` the state is kept as `rep_j(x)[r][c] = x[r][c - j*r]` with
//! `j = i mod 4`: its rows are as many ShiftRows behind as there were rounds
//! modulo four. MixColumns of the next round, on the true state, is then on the
//! stored one
//!
//! ```text
//! out = 2*a + 3*rho(a) + rho^2(a) + rho^3(a),   rho(a)[r][c] = a[r+1][c+K]
//! ```
//!
//! with `K = (j + 1) mod 4`: a rotation of the whole plane by a row and of each
//! row by `K` columns, the same for every row, which is a lane shuffle and a
//! rotation of each lane. Round key `i` is stored in the form `rep_(i mod 4)`.
//! After the fourteenth round the state is in the form `rep_2` and rows 1 and 3
//! are turned by two columns ([`Plane::last`]).

use core::ops::{BitAnd, BitXor};

/// A plane of the state, as the module documentation describes it, on a type
/// that holds 128 bits, or two such planes of 8 blocks each in 256 bits.
///
/// # Safety
///
/// A type may use instructions that not every processor of its architecture
/// has. Its values are made only by [`Plane::pack`] and [`Plane::key`], whose
/// callers vouch that this processor has them; every other method may then rely
/// on it, as the operators do.
pub(crate) unsafe trait Plane:
    Copy + BitXor<Output = Self> + BitAnd<Output = Self>
{
    /// Blocks in a set of eight planes.
    const BLOCKS: usize = 8;
    /// Whether [`mix_columns`] turns all planes first and then adds them, or each by
    /// itself: the order in which the compiler moves less of them about, by up to
    /// 0.5 % of the instructions of a message.
    const TURNED_AT_ONCE: bool = true;
    /// A plane of a round key as the key keeps it.
    type Key: Copy;
    /// That plane as this type.
    ///
    /// # Safety
    ///
    /// This processor has the instructions of the type.
    unsafe fn key(k: &Self::Key) -> Self;
    /// `[r][c] <- [r+1][c+K]`.
    fn rho<const K: u32>(self) -> Self;
    /// `[r][c] <- [r+2][c+2K]`.
    fn rho2<const K: u32>(self) -> Self;
    /// `[r][c] <- [r][c+2r]`.
    fn last(self) -> Self;
    /// [`sub_bytes`] on the planes.
    #[inline(always)]
    fn sub_bytes(s: &mut [Self; 8]) {
        sub_bytes(s);
    }
    /// [`mix_columns`] on the planes.
    #[inline(always)]
    fn mix_columns<const K: u32>(s: &mut [Self; 8], key: &[Self::Key; 8]) {
        mix_columns::<Self, K>(s, key);
    }
    /// The planes of `BLOCKS` blocks.
    ///
    /// # Safety
    ///
    /// As [`Plane::key`]; `blocks` holds `BLOCKS` blocks.
    unsafe fn pack(blocks: &[[u8; 16]]) -> [Self; 8];
    /// The `BLOCKS` blocks of eight planes.
    fn unpack(planes: &[Self; 8], blocks: &mut [[u8; 16]]);
}

/// A plane in which a key keeps its round keys: one that every processor of its
/// architecture can work with.
pub(crate) trait Stored: Plane<Key = Self> {
    /// The planes of eight copies of `block`: every bit spread to all blocks.
    fn broadcast(block: &[u8; 16]) -> [Self; 8];

    /// Round key `rk` in the form `rep_j` (see "Fixslicing"), plus `constant` in
    /// every byte, as [`Stored::broadcast`] gives it.
    #[inline(always)]
    fn round_key(rk: &[u8; 16], j: u32, constant: u8) -> [Self; 8] {
        // Row `r` of the state, bytes `r + 4c`, turned by `j * r` columns:
        // `rep[r][c] = rk[r][c - j * r]`, with column `c` in byte `c` of a word.
        let mut rep = [0u8; 16];
        for r in 0..4 {
            let row = u32::from_le_bytes([rk[r], rk[r + 4], rk[r + 8], rk[r + 12]]);
            let row = row.rotate_left(8 * ((j * r as u32) % 4)).to_le_bytes();
            for c in 0..4 {
                rep[r + 4 * c] = row[c] ^ constant;
            }
        }
        let planes = Self::broadcast(&rep);
        secret_bytes::wipe(&mut rep);
        planes
    }
}

/// The S-box without its constant, `A * x^-1` (FIPS 197 §5.1.1), on bit `i`
/// of every byte in `s[i]`. Boyar and Peralta number bits from the top, so their
/// `x0` and `s0` are bit 7 here.
#[inline(always)]
#[allow(clippy::many_single_char_names, clippy::similar_names)]
pub(crate) fn sub_bytes<T: Copy + BitXor<Output = T> + BitAnd<Output = T>>(s: &mut [T; 8]) {
    let [x7, x6, x5, x4, x3, x2, x1, x0] = *s;
    let y14 = x3 ^ x5;
    let y13 = x0 ^ x6;
    let y9 = x0 ^ x3;
    let y8 = x0 ^ x5;
    let t0 = x1 ^ x2;
    let y1 = t0 ^ x7;
    let y4 = y1 ^ x3;
    let y12 = y13 ^ y14;
    let y2 = y1 ^ x0;
    let y5 = y1 ^ x6;
    let y3 = y5 ^ y8;
    let t1 = x4 ^ y12;
    let y15 = t1 ^ x5;
    let y20 = t1 ^ x1;
    let y6 = y15 ^ x7;
    let y10 = y15 ^ t0;
    let y11 = y20 ^ y9;
    let y7 = x7 ^ y11;
    let y17 = y10 ^ y11;
    let y19 = y10 ^ y8;
    let y16 = t0 ^ y11;
    let y21 = y13 ^ y16;
    let y18 = x0 ^ y16;
    let t2 = y12 & y15;
    let t3 = y3 & y6;
    let t4 = t3 ^ t2;
    let t5 = y4 & x7;
    let t6 = t5 ^ t2;
    let t7 = y13 & y16;
    let t8 = y5 & y1;
    let t9 = t8 ^ t7;
    let t10 = y2 & y7;
    let t11 = t10 ^ t7;
    let t12 = y9 & y11;
    let t13 = y14 & y17;
    let t14 = t13 ^ t12;
    let t15 = y8 & y10;
    let t16 = t15 ^ t12;
    let t17 = t4 ^ t14;
    let t18 = t6 ^ t16;
    let t19 = t9 ^ t14;
    let t20 = t11 ^ t16;
    let t21 = t17 ^ y20;
    let t22 = t18 ^ y19;
    let t23 = t19 ^ y21;
    let t24 = t20 ^ y18;
    let t25 = t21 ^ t22;
    let t26 = t21 & t23;
    let t27 = t24 ^ t26;
    let t28 = t25 & t27;
    let t29 = t28 ^ t22;
    let t30 = t23 ^ t24;
    let t31 = t22 ^ t26;
    let t32 = t31 & t30;
    let t33 = t32 ^ t24;
    let t34 = t23 ^ t33;
    let t35 = t27 ^ t33;
    let t36 = t24 & t35;
    let t37 = t36 ^ t34;
    let t38 = t27 ^ t36;
    let t39 = t29 & t38;
    let t40 = t25 ^ t39;
    let t41 = t40 ^ t37;
    let t42 = t29 ^ t33;
    let t43 = t29 ^ t40;
    let t44 = t33 ^ t37;
    let t45 = t42 ^ t41;
    let z0 = t44 & y15;
    let z1 = t37 & y6;
    let z2 = t33 & x7;
    let z3 = t43 & y16;
    let z4 = t40 & y1;
    let z5 = t29 & y7;
    let z6 = t42 & y11;
    let z7 = t45 & y17;
    let z8 = t41 & y10;
    let z9 = t44 & y12;
    let z10 = t37 & y3;
    let z11 = t33 & y4;
    let z12 = t43 & y13;
    let z13 = t40 & y5;
    let z14 = t29 & y2;
    let z15 = t42 & y9;
    let z16 = t45 & y14;
    let z17 = t41 & y8;
    let t46 = z15 ^ z16;
    let t47 = z10 ^ z11;
    let t48 = z5 ^ z13;
    let t49 = z9 ^ z10;
    let t50 = z2 ^ z12;
    let t51 = z2 ^ z5;
    let t52 = z7 ^ z8;
    let t53 = z0 ^ z3;
    let t54 = z6 ^ z7;
    let t55 = z16 ^ z17;
    let t56 = z12 ^ t48;
    let t57 = t50 ^ t53;
    let t58 = z4 ^ t46;
    let t59 = z3 ^ t54;
    let t60 = t46 ^ t57;
    let t61 = z14 ^ t57;
    let t62 = t52 ^ t58;
    let t63 = t49 ^ t58;
    let t64 = z4 ^ t59;
    let t65 = t61 ^ t62;
    let t66 = z1 ^ t63;
    let s0 = t59 ^ t63;
    let s6 = t56 ^ t62;
    let s7 = t48 ^ t60;
    let t67 = t64 ^ t65;
    let s3 = t53 ^ t66;
    let s4 = t51 ^ t66;
    let s5 = t47 ^ t65;
    let s1 = t64 ^ s3;
    let s2 = t55 ^ t67;
    *s = [s7, s6, s5, s4, s3, s2, s1, s0];
}

/// `2 * t` in GF(2^8) with `x^8 = x^4 + x^3 + x + 1`, on planes.
#[inline(always)]
fn xtime<P: Plane>(t: &[P; 8]) -> [P; 8] {
    [
        t[7],
        t[0] ^ t[7],
        t[1],
        t[2] ^ t[7],
        t[3] ^ t[7],
        t[4],
        t[5],
        t[6],
    ]
}

/// One round with MixColumns: `K` as in the module documentation, `i mod 4`
/// for round `i`.
#[inline(always)]
fn round<P: Plane, const K: u32>(s: &mut [P; 8], key: &[P::Key; 8]) {
    P::sub_bytes(s);
    P::mix_columns::<K>(s, key);
}

/// MixColumns, with what is left of ShiftRows, and AddRoundKey.
#[inline(always)]
fn mix_columns<P: Plane, const K: u32>(s: &mut [P; 8], key: &[P::Key; 8]) {
    // Loops and not `map`, which the compiler may leave a function of its own,
    // compiled without the instructions of `P`.
    let (mut ra, mut t) = (*s, *s);
    if P::TURNED_AT_ONCE {
        for ra in &mut ra {
            *ra = ra.rho::<K>();
        }
        for (t, ra) in t.iter_mut().zip(&ra) {
            *t = *t ^ *ra;
        }
    } else {
        for (t, ra) in t.iter_mut().zip(&mut ra) {
            *ra = ra.rho::<K>();
            *t = *t ^ *ra;
        }
    }
    let t2 = xtime(&t);
    for i in 0..8 {
        // SAFETY: the planes exist, so this processor has their instructions.
        s[i] = ra[i] ^ t[i].rho2::<K>() ^ t2[i] ^ unsafe { P::key(&key[i]) };
    }
}

#[inline(always)]
fn add<P: Plane>(s: &mut [P; 8], key: &[P::Key; 8]) {
    for (s, k) in s.iter_mut().zip(key) {
        // SAFETY: the planes exist, so this processor has their instructions.
        *s = *s ^ unsafe { P::key(k) };
    }
}

/// The round keys in plane form, as [`expand`] makes them.
pub(crate) type RoundKeys<P> = [[P; 8]; 15];

/// Encrypts `P::BLOCKS` blocks.
///
/// # Safety
///
/// This processor has the instructions of `P`; `blocks` holds `P::BLOCKS`
/// blocks.
#[inline(always)]
pub(crate) unsafe fn encrypt<P: Plane>(keys: &RoundKeys<P::Key>, blocks: &mut [[u8; 16]]) {
    debug_assert_eq!(blocks.len(), P::BLOCKS);
    // SAFETY: the caller's contract.
    let mut s = unsafe { P::pack(blocks) };
    add(&mut s, &keys[0]);
    for four in keys[1..13].as_chunks::<4>().0 {
        round::<P, 1>(&mut s, &four[0]);
        round::<P, 2>(&mut s, &four[1]);
        round::<P, 3>(&mut s, &four[2]);
        round::<P, 0>(&mut s, &four[3]);
    }
    round::<P, 1>(&mut s, &keys[13]);
    P::sub_bytes(&mut s);
    add(&mut s, &keys[14]);
    for s in &mut s {
        *s = s.last();
    }
    P::unpack(&s, blocks);
}

/// SubWord (FIPS 197 §5.2) with the circuit, on the four bytes of a
/// little-endian word at once: bit `i` of every byte in `planes[i]`, at bits 0,
/// 8, 16 and 24 of a word. The circuit has no negation, so the other bits stay
/// zero.
fn sub_word(x: u32) -> u32 {
    let mut planes: [u32; 8] = core::array::from_fn(|i| (x >> i) & 0x0101_0101);
    sub_bytes(&mut planes);
    let mut out = 0x6363_6363u32;
    for (i, plane) in planes.iter().enumerate() {
        out ^= plane << i;
    }
    out
}

/// The fifteen round keys of AES-256 (FIPS 197 §5.2), in its byte order.
///
/// On little-endian words: the first byte of a word is its low byte, so RotWord
/// is a right rotation and Rcon lands in the low byte. `w` holds the last eight
/// words, which is as far back as `w[i] = w[i - 8] ^ f(w[i - 1])` looks. Which
/// word gets which treatment depends on the index only.
pub(crate) fn schedule(key: &[u8; 32], out: &mut [[u8; 16]; 15]) {
    let mut w = [0u32; 8];
    for (w, k) in w.iter_mut().zip(key.as_chunks::<4>().0) {
        *w = u32::from_le_bytes(*k);
    }
    let store = |rk: &mut [u8; 16], words: &[u32]| {
        for (dst, word) in rk.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *dst = word.to_le_bytes();
        }
    };
    store(&mut out[0], &w[..4]);
    store(&mut out[1], &w[4..]);
    let mut rcon = 1u32;
    for (r, rk) in out.iter_mut().enumerate().skip(2) {
        // Round keys come from the two halves in turn; the word before the first
        // of a half is the last of the other.
        let (new, before) = if r % 2 == 0 { (0, 7) } else { (4, 3) };
        let mut t = if new == 0 {
            // Seven times, from 1: no reduction needed.
            let t = sub_word(w[before].rotate_right(8)) ^ rcon;
            rcon <<= 1;
            t
        } else {
            sub_word(w[before])
        };
        for word in &mut w[new..new + 4] {
            t ^= *word;
            *word = t;
        }
        store(rk, &w[new..new + 4]);
    }
    secret_bytes::wipe(&mut w);
}

/// Round key `i` in the form `rep_(i mod 4)`, with the S-box constant for every
/// round but the first.
pub(crate) fn expand<P: Stored>(round_keys: &[[u8; 16]; 15], out: &mut RoundKeys<P>) {
    for (i, (rk, out)) in round_keys.iter().zip(out.iter_mut()).enumerate() {
        *out = P::round_key(rk, (i % 4) as u32, if i > 0 { 0x63 } else { 0 });
    }
}

/// The planes that this target uses.
#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    target_feature = "sse2"
))]
pub(crate) use sse2::V as Native;

#[cfg(all(
    target_arch = "aarch64",
    target_endian = "little",
    target_feature = "neon"
))]
pub(crate) use neon::V as Native;

#[cfg(not(any(
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ),
    all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    )
)))]
#[cfg_attr(target_pointer_width = "64", allow(unused_imports))]
pub(crate) use integers::Native;

/// The planes in integers, for targets without the vectors this module uses.
#[cfg(not(any(
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ),
    all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    )
)))]
mod integers {
    #[cfg(not(target_pointer_width = "64"))]
    pub(crate) use super::rows::Rows as Native;
    #[cfg(target_pointer_width = "64")]
    pub(crate) use super::wide::Wide as Native;
}

#[cfg(test)]
pub(crate) use rows::Rows;
#[cfg(test)]
pub(crate) use wide::Wide;

/// A plane in one integer: for targets with 64-bit registers and without the
/// vectors this module uses, and for the tests everywhere.
#[cfg_attr(not(test), allow(dead_code, reason = "not every target uses it"))]
mod wide {
    use super::Plane;
    use core::ops::{BitAnd, BitXor};

    /// A plane in an integer: lane `r` is bits `32r..32r+32`.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    #[repr(transparent)]
    pub(crate) struct Wide(u128);

    // SAFETY: all zeroes are a value, which owns nothing.
    unsafe impl secret_bytes::Plain for Wide {}

    impl BitXor for Wide {
        type Output = Self;
        #[inline(always)]
        fn bitxor(self, o: Self) -> Self {
            Wide(self.0 ^ o.0)
        }
    }

    impl BitAnd for Wide {
        type Output = Self;
        #[inline(always)]
        fn bitand(self, o: Self) -> Self {
            Wide(self.0 & o.0)
        }
    }

    /// The value with these bytes, the first the lowest.
    const fn bytes(v: [u8; 16]) -> u128 {
        u128::from_le_bytes(v)
    }

    const fn every_byte(b: u8) -> u128 {
        bytes([b; 16])
    }

    /// Exchanges the bits of `b` at `m` with those of `a` at `m << n`.
    #[inline(always)]
    fn swap_move(a: &mut u128, b: &mut u128, n: u32, m: u128) {
        let t = ((*a >> n) ^ *b) & m;
        *b ^= t;
        *a ^= t << n;
    }

    /// Exchanges the bits of `x` at `m` with those at `m << n`.
    #[inline(always)]
    fn swap_move_self(x: u128, n: u32, m: u128) -> u128 {
        let t = ((x >> n) ^ x) & m;
        x ^ t ^ (t << n)
    }

    /// Transposes the eight-by-eight bit matrix in each byte position of the eight
    /// values: bit `j` of byte `p` of `x[i]` and bit `i` of byte `p` of `x[j]`
    /// change places. Its own inverse.
    #[inline(always)]
    fn transpose_bits(x: &mut [u128; 8]) {
        let [m1, m2, m4] = [every_byte(0x55), every_byte(0x33), every_byte(0x0f)];
        for k in 0..4 {
            let (lo, hi) = x.split_at_mut(2 * k + 1);
            swap_move(&mut lo[2 * k], &mut hi[0], 1, m1);
        }
        for (a, b) in [(0, 2), (1, 3), (4, 6), (5, 7)] {
            let (lo, hi) = x.split_at_mut(b);
            swap_move(&mut lo[a], &mut hi[0], 2, m2);
        }
        for k in 0..4 {
            let (lo, hi) = x.split_at_mut(k + 4);
            swap_move(&mut lo[k], &mut hi[0], 4, m4);
        }
    }

    /// Byte `4r + c` from byte `r + 4c`, the order of the standard: its own inverse.
    #[inline(always)]
    fn transpose_bytes(x: u128) -> u128 {
        // Elements (2a, 2b+1) and (2a+1, 2b) of the 4x4 matrix are 3 bytes apart,
        // the 2x2 blocks off the diagonal 6.
        let x = swap_move_self(
            x,
            24,
            bytes([0, 0xff, 0, 0xff, 0, 0, 0, 0, 0, 0xff, 0, 0xff, 0, 0, 0, 0]),
        );
        swap_move_self(
            x,
            48,
            bytes([0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0]),
        )
    }

    /// `x` with each 32-bit lane rotated right by `n` bits, `0 < n < 32`.
    #[inline(always)]
    fn lanes_right(x: u128, n: u32) -> u128 {
        let keep = lane_mask(32 - n);
        ((x >> n) & keep) | ((x << (32 - n)) & !keep)
    }

    /// The low `k` bits of every 32-bit lane.
    #[inline(always)]
    const fn lane_mask(k: u32) -> u128 {
        let one = (1u128 << k) - 1;
        one | (one << 32) | (one << 64) | (one << 96)
    }

    // SAFETY: integer operations, which every processor has.
    unsafe impl Plane for Wide {
        type Key = Self;

        #[inline(always)]
        unsafe fn key(k: &Self) -> Self {
            *k
        }

        #[inline(always)]
        fn rho<const K: u32>(self) -> Self {
            let x = self.0.rotate_right(32);
            Wide(match K % 4 {
                0 => x,
                k => lanes_right(x, 8 * k),
            })
        }

        #[inline(always)]
        fn rho2<const K: u32>(self) -> Self {
            let x = self.0.rotate_right(64);
            Wide(match K % 2 {
                0 => x,
                _ => lanes_right(x, 16),
            })
        }

        #[inline(always)]
        fn last(self) -> Self {
            let odd = 0xffff_ffff_u128 << 32 | 0xffff_ffff_u128 << 96;
            Wide((self.0 & !odd) | (lanes_right(self.0, 16) & odd))
        }

        #[inline(always)]
        unsafe fn pack(blocks: &[[u8; 16]]) -> [Self; 8] {
            let blocks: &[[u8; 16]; 8] = blocks.try_into().expect("eight blocks");
            let mut x = blocks.map(|b| transpose_bytes(u128::from_le_bytes(b)));
            transpose_bits(&mut x);
            x.map(Wide)
        }

        #[inline(always)]
        fn unpack(planes: &[Self; 8], blocks: &mut [[u8; 16]]) {
            let blocks: &mut [[u8; 16]; 8] = blocks.try_into().expect("eight blocks");
            let mut x = planes.map(|p| p.0);
            transpose_bits(&mut x);
            for (b, x) in blocks.iter_mut().zip(x) {
                *b = transpose_bytes(x).to_le_bytes();
            }
        }
    }

    impl super::Stored for Wide {
        #[inline(always)]
        fn broadcast(block: &[u8; 16]) -> [Self; 8] {
            let x = transpose_bytes(u128::from_le_bytes(*block));
            // Bit `i` of each byte to all of it: a byte of 0 or 1 times 0xff has no
            // carry into the next.
            core::array::from_fn(|i| Wide(((x >> i) & every_byte(1)) * 0xff))
        }
    }
}

/// A plane in four integers, one for each row: for targets with 32-bit registers
/// and without the vectors this module uses, and for the tests everywhere.
///
/// The S-box is taken on one row after the other. With all rows at once there are
/// four times as many values to keep as there are in one.
#[cfg_attr(not(test), allow(dead_code, reason = "not every target uses it"))]
mod rows {
    use super::Plane;
    use core::array::from_fn;
    use core::ops::{BitAnd, BitXor};

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    #[repr(transparent)]
    pub(crate) struct Rows([u32; 4]);

    // SAFETY: all zeroes are a value, which owns nothing.
    unsafe impl secret_bytes::Plain for Rows {}

    impl BitXor for Rows {
        type Output = Self;
        #[inline(always)]
        fn bitxor(self, o: Self) -> Self {
            Rows(from_fn(|r| self.0[r] ^ o.0[r]))
        }
    }

    impl BitAnd for Rows {
        type Output = Self;
        #[inline(always)]
        fn bitand(self, o: Self) -> Self {
            Rows(from_fn(|r| self.0[r] & o.0[r]))
        }
    }

    /// Exchanges the bits of `b` at `m` with those of `a` at `m << n`.
    #[inline(always)]
    fn swap_move(x: &mut [u32; 8], a: usize, b: usize, n: u32, m: u32) {
        let t = ((x[a] >> n) ^ x[b]) & m;
        x[b] ^= t;
        x[a] ^= t << n;
    }

    /// As `wide::transpose_bits`, on one row.
    #[inline(always)]
    fn transpose_bits(x: &mut [u32; 8]) {
        for k in 0..4 {
            swap_move(x, 2 * k, 2 * k + 1, 1, 0x5555_5555);
        }
        for (a, b) in [(0, 2), (1, 3), (4, 6), (5, 7)] {
            swap_move(x, a, b, 2, 0x3333_3333);
        }
        for k in 0..4 {
            swap_move(x, k, k + 4, 4, 0x0f0f_0f0f);
        }
    }

    // SAFETY: integer operations, which every processor has.
    unsafe impl Plane for Rows {
        type Key = Self;

        #[inline(always)]
        unsafe fn key(k: &Self) -> Self {
            *k
        }

        #[inline(always)]
        fn rho<const K: u32>(self) -> Self {
            Rows(from_fn(|r| self.0[(r + 1) % 4].rotate_right(8 * K)))
        }

        #[inline(always)]
        fn rho2<const K: u32>(self) -> Self {
            Rows(from_fn(|r| self.0[(r + 2) % 4].rotate_right(16 * K)))
        }

        #[inline(always)]
        fn last(self) -> Self {
            Rows(from_fn(|r| self.0[r].rotate_right(16 * (r as u32 % 2))))
        }

        #[inline(always)]
        fn sub_bytes(s: &mut [Self; 8]) {
            for r in 0..4 {
                let mut row = from_fn(|i| s[i].0[r]);
                super::sub_bytes(&mut row);
                for (p, x) in s.iter_mut().zip(row) {
                    p.0[r] = x;
                }
            }
        }

        /// The same formula a word at a time and in place: with whole planes the
        /// compiler copies all of them from array to array.
        #[inline(always)]
        fn mix_columns<const K: u32>(s: &mut [Self; 8], key: &[Self; 8]) {
            let t: [[u32; 4]; 8] = from_fn(|i| {
                let a = &s[i].0;
                from_fn(|r| a[r] ^ a[(r + 1) % 4].rotate_right(8 * K))
            });
            for i in 0..8 {
                let a = s[i].0;
                for r in 0..4 {
                    // `t * x` in GF(2^8), as in `xtime`.
                    let double = match i {
                        0 => t[7][r],
                        1 | 3 | 4 => t[i - 1][r] ^ t[7][r],
                        _ => t[i - 1][r],
                    };
                    let others = t[i][(r + 2) % 4].rotate_right(16 * K);
                    s[i].0[r] = a[(r + 1) % 4].rotate_right(8 * K) ^ others ^ double ^ key[i].0[r];
                }
            }
        }

        #[inline(always)]
        unsafe fn pack(blocks: &[[u8; 16]]) -> [Self; 8] {
            let blocks: &[[u8; 16]; 8] = blocks.try_into().expect("eight blocks");
            let mut planes = [Rows([0; 4]); 8];
            for r in 0..4 {
                let mut row = from_fn(|i| {
                    let b = &blocks[i];
                    u32::from_le_bytes([b[r], b[r + 4], b[r + 8], b[r + 12]])
                });
                transpose_bits(&mut row);
                for (p, x) in planes.iter_mut().zip(row) {
                    p.0[r] = x;
                }
            }
            planes
        }

        #[inline(always)]
        fn unpack(planes: &[Self; 8], blocks: &mut [[u8; 16]]) {
            let blocks: &mut [[u8; 16]; 8] = blocks.try_into().expect("eight blocks");
            for r in 0..4 {
                let mut row = from_fn(|i| planes[i].0[r]);
                transpose_bits(&mut row);
                for (b, x) in blocks.iter_mut().zip(row) {
                    [b[r], b[r + 4], b[r + 8], b[r + 12]] = x.to_le_bytes();
                }
            }
        }
    }

    impl super::Stored for Rows {
        #[inline(always)]
        fn broadcast(block: &[u8; 16]) -> [Self; 8] {
            // Bit `i` of each byte to all of it: a byte of 0 or 1 times 0xff has no
            // carry into the next.
            from_fn(|i| {
                Rows(from_fn(|r| {
                    let b = [block[r], block[r + 4], block[r + 8], block[r + 12]];
                    ((u32::from_le_bytes(b) >> i) & 0x0101_0101) * 0xff
                }))
            })
        }
    }
}

#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    target_feature = "sse2"
))]
mod sse2 {
    //! The planes in SSE2 registers, which every x86-64 processor has, and every
    //! x86 one that the usual 32-bit targets of Rust are for.

    use super::Plane;
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    use core::ops::{BitAnd, BitXor};

    #[derive(Clone, Copy)]
    #[repr(transparent)]
    pub(crate) struct V(pub(super) __m128i);

    // SAFETY: all zeroes is a valid vector, which owns nothing.
    unsafe impl secret_bytes::Plain for V {}

    impl BitXor for V {
        type Output = Self;
        #[inline(always)]
        fn bitxor(self, o: Self) -> Self {
            // SAFETY: SSE2 is enabled for the whole build (the module is compiled
            // only then); pointers are to 16 bytes.
            unsafe { V(_mm_xor_si128(self.0, o.0)) }
        }
    }

    impl BitAnd for V {
        type Output = Self;
        #[inline(always)]
        fn bitand(self, o: Self) -> Self {
            // SAFETY: SSE2 is enabled for the whole build (the module is compiled
            // only then); pointers are to 16 bytes.
            unsafe { V(_mm_and_si128(self.0, o.0)) }
        }
    }

    #[inline(always)]
    fn right8(x: __m128i) -> __m128i {
        // SAFETY: SSE2 is enabled for the whole build (the module is compiled
        // only then); pointers are to 16 bytes.
        unsafe { _mm_or_si128(_mm_srli_epi32::<8>(x), _mm_slli_epi32::<24>(x)) }
    }

    #[inline(always)]
    fn right16(x: __m128i) -> __m128i {
        // SAFETY: SSE2 is enabled for the whole build (the module is compiled
        // only then); pointers are to 16 bytes.
        unsafe { _mm_shufflehi_epi16::<0xB1>(_mm_shufflelo_epi16::<0xB1>(x)) }
    }

    #[inline(always)]
    fn right24(x: __m128i) -> __m128i {
        // SAFETY: SSE2 is enabled for the whole build (the module is compiled
        // only then); pointers are to 16 bytes.
        unsafe { _mm_or_si128(_mm_srli_epi32::<24>(x), _mm_slli_epi32::<8>(x)) }
    }

    /// Byte `4r + c` from byte `r + 4c`.
    #[inline(always)]
    fn transpose_bytes(x: __m128i) -> __m128i {
        // SAFETY: SSE2 is enabled for the whole build (the module is compiled
        // only then); pointers are to 16 bytes.
        unsafe {
            let a = _mm_unpacklo_epi8(x, _mm_srli_si128::<8>(x));
            _mm_unpacklo_epi8(a, _mm_srli_si128::<8>(a))
        }
    }

    #[inline(always)]
    pub(super) fn swap_move<const N: i32>(a: &mut __m128i, b: &mut __m128i, m: __m128i) {
        // SAFETY: SSE2 is enabled for the whole build (the module is compiled
        // only then); pointers are to 16 bytes.
        unsafe {
            let t = _mm_and_si128(_mm_xor_si128(_mm_srli_epi64::<N>(*a), *b), m);
            *b = _mm_xor_si128(*b, t);
            *a = _mm_xor_si128(*a, _mm_slli_epi64::<N>(t));
        }
    }

    /// As `super::transpose_bits`.
    #[inline(always)]
    pub(super) fn transpose_bits(x: &mut [__m128i; 8]) {
        // SAFETY: SSE2 is enabled for the whole build (the module is compiled
        // only then); pointers are to 16 bytes.
        unsafe {
            let m1 = _mm_set1_epi8(0x55);
            let m2 = _mm_set1_epi8(0x33);
            let m4 = _mm_set1_epi8(0x0f);
            let [x0, x1, x2, x3, x4, x5, x6, x7] = x;
            swap_move::<1>(x0, x1, m1);
            swap_move::<1>(x2, x3, m1);
            swap_move::<1>(x4, x5, m1);
            swap_move::<1>(x6, x7, m1);
            swap_move::<2>(x0, x2, m2);
            swap_move::<2>(x1, x3, m2);
            swap_move::<2>(x4, x6, m2);
            swap_move::<2>(x5, x7, m2);
            swap_move::<4>(x0, x4, m4);
            swap_move::<4>(x1, x5, m4);
            swap_move::<4>(x2, x6, m4);
            swap_move::<4>(x3, x7, m4);
        }
    }

    // SAFETY: SSE2, which the whole build has (the module is compiled only then).
    unsafe impl Plane for V {
        type Key = Self;

        #[inline(always)]
        unsafe fn key(k: &Self) -> Self {
            *k
        }

        #[inline(always)]
        fn rho<const K: u32>(self) -> Self {
            // SAFETY: SSE2 is enabled for the whole build (the module is compiled
            // only then); pointers are to 16 bytes.
            unsafe {
                let x = _mm_shuffle_epi32::<0x39>(self.0);
                V(match K % 4 {
                    0 => x,
                    1 => right8(x),
                    2 => right16(x),
                    _ => right24(x),
                })
            }
        }

        #[inline(always)]
        fn rho2<const K: u32>(self) -> Self {
            // SAFETY: SSE2 is enabled for the whole build (the module is compiled
            // only then); pointers are to 16 bytes.
            unsafe {
                let x = _mm_shuffle_epi32::<0x4E>(self.0);
                V(match K % 2 {
                    0 => x,
                    _ => right16(x),
                })
            }
        }

        #[inline(always)]
        fn last(self) -> Self {
            // SAFETY: SSE2 is enabled for the whole build (the module is compiled
            // only then); pointers are to 16 bytes.
            unsafe {
                // Exchanges the two 16-bit halves of lanes 1 and 3.
                V(_mm_shufflehi_epi16::<0xB4>(_mm_shufflelo_epi16::<0xB4>(
                    self.0,
                )))
            }
        }

        #[inline(always)]
        unsafe fn pack(blocks: &[[u8; 16]]) -> [Self; 8] {
            let blocks: &[[u8; 16]; 8] = blocks.try_into().expect("eight blocks");
            // SAFETY: SSE2 is enabled for the whole build (the module is compiled
            // only then); pointers are to 16 bytes.
            unsafe {
                // SAFETY: each block is 16 readable bytes.
                let mut x = blocks.map(|b| transpose_bytes(_mm_loadu_si128(b.as_ptr().cast())));
                transpose_bits(&mut x);
                x.map(V)
            }
        }

        #[inline(always)]
        fn unpack(planes: &[Self; 8], blocks: &mut [[u8; 16]]) {
            let blocks: &mut [[u8; 16]; 8] = blocks.try_into().expect("eight blocks");
            // SAFETY: SSE2 is enabled for the whole build (the module is compiled
            // only then); pointers are to 16 bytes.
            unsafe {
                let mut x = planes.map(|p| p.0);
                transpose_bits(&mut x);
                for (b, x) in blocks.iter_mut().zip(x) {
                    _mm_storeu_si128(b.as_mut_ptr().cast(), transpose_bytes(x));
                }
            }
        }
    }

    impl super::Stored for V {
        #[inline(always)]
        fn broadcast(block: &[u8; 16]) -> [Self; 8] {
            // SAFETY: SSE2 is enabled for the whole build (the module is compiled
            // only then); pointers are to 16 bytes.
            unsafe {
                // SAFETY: 16 readable bytes.
                let x = transpose_bytes(_mm_loadu_si128(block.as_ptr().cast()));
                spread(x)
            }
        }

        #[inline(always)]
        fn round_key(rk: &[u8; 16], j: u32, constant: u8) -> [Self; 8] {
            // SAFETY: as above.
            unsafe {
                // Lane `r` is row `r`, with column `c` in byte `c`: turning the row
                // by `j * r` columns rotates the lane left by `8 * j * r` bits.
                let x = transpose_bytes(_mm_loadu_si128(rk.as_ptr().cast()));
                let left = |n: u32| match n % 4 {
                    0 => x,
                    1 => _mm_or_si128(_mm_slli_epi32::<8>(x), _mm_srli_epi32::<24>(x)),
                    2 => _mm_or_si128(_mm_slli_epi32::<16>(x), _mm_srli_epi32::<16>(x)),
                    _ => _mm_or_si128(_mm_slli_epi32::<24>(x), _mm_srli_epi32::<8>(x)),
                };
                let lane = |r: i32| {
                    _mm_set_epi32(
                        -i32::from(r == 3),
                        -i32::from(r == 2),
                        -i32::from(r == 1),
                        -i32::from(r == 0),
                    )
                };
                let mut turned = _mm_and_si128(x, lane(0));
                for r in 1..4u32 {
                    turned = _mm_or_si128(turned, _mm_and_si128(left(j * r), lane(r as i32)));
                }
                spread(_mm_xor_si128(turned, _mm_set1_epi8(constant as i8)))
            }
        }
    }

    /// Bit `i` of every byte of `x` to all of plane `i`.
    #[inline(always)]
    fn spread(x: __m128i) -> [V; 8] {
        // SAFETY: as above.
        unsafe {
            core::array::from_fn(|i| {
                let bit = _mm_set1_epi8(1 << i);
                V(_mm_cmpeq_epi8(_mm_and_si128(x, bit), bit))
            })
        }
    }
}

/// The byte permutation of `[r][c] <- [r + dr][c + dc + by_row * r]` on a plane
/// whose byte `4r + c` is row `r`, column `c`: `out[i] = in[INDEX[i]]`, as
/// `PSHUFB` and `TBL` take it.
#[cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    allow(dead_code)
)]
const fn moved(dr: usize, dc: usize, by_row: usize) -> [u8; 16] {
    let mut index = [0u8; 16];
    let mut p = 0;
    while p < 16 {
        let (r, c) = (p / 4, p % 4);
        index[p] = (4 * ((r + dr) % 4) + (c + dc + by_row * r) % 4) as u8;
        p += 1;
    }
    index
}

/// Byte `4r + c` from byte `r + 4c`, as an index for `PSHUFB` and `TBL`.
#[cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    allow(dead_code)
)]
const TRANSPOSE: [u8; 16] = [0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15];

#[cfg(target_arch = "x86_64")]
pub(crate) mod ssse3 {
    //! The planes in SSE registers with `PSHUFB` (SSSE3), which moves the bytes of
    //! a row or a column in one instruction where SSE2 takes three or four. The
    //! same layout as `sse2::V`, whose values are the round keys. With AVX
    //! enabled the compiler writes the same in VEX form.

    use super::{moved, sse2, Plane, TRANSPOSE};
    use core::arch::x86_64::*;
    use core::ops::{BitAnd, BitXor};

    /// A plane of eight blocks. (No `Plain`: a value of it is the proof that
    /// this processor has SSSE3, see [`Plane`].)
    #[derive(Clone, Copy)]
    #[repr(transparent)]
    pub(crate) struct V(__m128i);

    impl BitXor for V {
        type Output = Self;
        #[inline(always)]
        fn bitxor(self, o: Self) -> Self {
            // SAFETY: SSE2, which every x86-64 processor has.
            unsafe { V(_mm_xor_si128(self.0, o.0)) }
        }
    }

    impl BitAnd for V {
        type Output = Self;
        #[inline(always)]
        fn bitand(self, o: Self) -> Self {
            // SAFETY: SSE2, which every x86-64 processor has.
            unsafe { V(_mm_and_si128(self.0, o.0)) }
        }
    }

    /// `PSHUFB` with a constant index.
    ///
    /// # Safety
    ///
    /// SSSE3.
    #[inline(always)]
    pub(super) unsafe fn permute(x: __m128i, index: [u8; 16]) -> __m128i {
        // SAFETY: the caller's SSSE3; the load is of the 16 bytes of `index`.
        unsafe { _mm_shuffle_epi8(x, _mm_loadu_si128(index.as_ptr().cast())) }
    }

    // SAFETY: SSE2 and SSSE3; a value exists only where the processor has them
    // (`key` and `pack` are the only ways to make one).
    unsafe impl Plane for V {
        const TURNED_AT_ONCE: bool = false;
        type Key = sse2::V;

        #[inline(always)]
        unsafe fn key(k: &sse2::V) -> Self {
            V(k.0)
        }

        #[inline(always)]
        fn rho<const K: u32>(self) -> Self {
            // SAFETY: a value exists, so the processor has SSSE3.
            V(unsafe { permute(self.0, const { moved(1, K as usize, 0) }) })
        }

        #[inline(always)]
        fn rho2<const K: u32>(self) -> Self {
            // SAFETY: as in `rho`.
            V(unsafe { permute(self.0, const { moved(2, 2 * K as usize, 0) }) })
        }

        #[inline(always)]
        fn last(self) -> Self {
            // SAFETY: as in `rho`.
            V(unsafe { permute(self.0, const { moved(0, 0, 2) }) })
        }

        #[inline(always)]
        unsafe fn pack(blocks: &[[u8; 16]]) -> [Self; 8] {
            let blocks: &[[u8; 16]; 8] = blocks.try_into().expect("eight blocks");
            // SAFETY: the caller's SSSE3; each load is of one block. (Loops and
            // not `map`, as in `mix_columns`.)
            unsafe {
                let mut x = [_mm_setzero_si128(); 8];
                for (x, b) in x.iter_mut().zip(blocks) {
                    *x = permute(_mm_loadu_si128(b.as_ptr().cast()), TRANSPOSE);
                }
                sse2::transpose_bits(&mut x);
                let mut planes = [V(_mm_setzero_si128()); 8];
                for (p, x) in planes.iter_mut().zip(x) {
                    *p = V(x);
                }
                planes
            }
        }

        #[inline(always)]
        fn unpack(planes: &[Self; 8], blocks: &mut [[u8; 16]]) {
            let blocks: &mut [[u8; 16]; 8] = blocks.try_into().expect("eight blocks");
            let mut x = [planes[0].0; 8];
            for (x, p) in x.iter_mut().zip(planes) {
                *x = p.0;
            }
            sse2::transpose_bits(&mut x);
            for (b, x) in blocks.iter_mut().zip(x) {
                // SAFETY: a value exists, so the processor has SSSE3; the store
                // is of one block.
                unsafe { _mm_storeu_si128(b.as_mut_ptr().cast(), permute(x, TRANSPOSE)) };
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) mod avx2 {
    //! Sixteen blocks in 256-bit planes (AVX2): blocks 0 to 7 in the lower half of
    //! each, as in `sse2::V`, and 8 to 15 in the upper half. Every operation of
    //! the round keeps to its half (`VPSHUFB` shuffles each half by itself), and a
    //! round key, kept in 128 bits, is broadcast to both.

    use super::{moved, sse2, Plane, TRANSPOSE};
    use core::arch::x86_64::*;
    use core::ops::{BitAnd, BitXor};

    /// Two planes of eight blocks. (No `Plain`, as `ssse3::V`.)
    #[derive(Clone, Copy)]
    #[repr(transparent)]
    pub(crate) struct W(__m256i);

    impl BitXor for W {
        type Output = Self;
        #[inline(always)]
        fn bitxor(self, o: Self) -> Self {
            // SAFETY: a value exists, so the processor has AVX2 (see `Plane`).
            unsafe { W(_mm256_xor_si256(self.0, o.0)) }
        }
    }

    impl BitAnd for W {
        type Output = Self;
        #[inline(always)]
        fn bitand(self, o: Self) -> Self {
            // SAFETY: as above.
            unsafe { W(_mm256_and_si256(self.0, o.0)) }
        }
    }

    /// `VPSHUFB` with a constant index, the same for both halves.
    ///
    /// # Safety
    ///
    /// AVX2.
    #[inline(always)]
    unsafe fn permute(x: __m256i, index: [u8; 16]) -> __m256i {
        // SAFETY: the caller's AVX2; the load is of the 16 bytes of `index`.
        unsafe {
            let index = _mm256_broadcastsi128_si256(_mm_loadu_si128(index.as_ptr().cast()));
            _mm256_shuffle_epi8(x, index)
        }
    }

    /// Exchanges the bits of `b` at `m` with those of `a` at `m << N`.
    ///
    /// # Safety
    ///
    /// AVX2.
    #[inline(always)]
    unsafe fn swap_move<const N: i32>(a: &mut __m256i, b: &mut __m256i, m: __m256i) {
        // SAFETY: the caller's AVX2.
        unsafe {
            let t = _mm256_and_si256(_mm256_xor_si256(_mm256_srli_epi64::<N>(*a), *b), m);
            *b = _mm256_xor_si256(*b, t);
            *a = _mm256_xor_si256(*a, _mm256_slli_epi64::<N>(t));
        }
    }

    /// As `super::transpose_bits`, in each half.
    ///
    /// # Safety
    ///
    /// AVX2.
    #[inline(always)]
    unsafe fn transpose_bits(x: &mut [__m256i; 8]) {
        // SAFETY: the caller's AVX2.
        unsafe {
            let m1 = _mm256_set1_epi8(0x55);
            let m2 = _mm256_set1_epi8(0x33);
            let m4 = _mm256_set1_epi8(0x0f);
            let [x0, x1, x2, x3, x4, x5, x6, x7] = x;
            swap_move::<1>(x0, x1, m1);
            swap_move::<1>(x2, x3, m1);
            swap_move::<1>(x4, x5, m1);
            swap_move::<1>(x6, x7, m1);
            swap_move::<2>(x0, x2, m2);
            swap_move::<2>(x1, x3, m2);
            swap_move::<2>(x4, x6, m2);
            swap_move::<2>(x5, x7, m2);
            swap_move::<4>(x0, x4, m4);
            swap_move::<4>(x1, x5, m4);
            swap_move::<4>(x2, x6, m4);
            swap_move::<4>(x3, x7, m4);
        }
    }

    // SAFETY: AVX2; a value exists only where the processor has it (`key` and
    // `pack` are the only ways to make one).
    unsafe impl Plane for W {
        const BLOCKS: usize = 16;
        const TURNED_AT_ONCE: bool = false;
        type Key = sse2::V;

        #[inline(always)]
        unsafe fn key(k: &sse2::V) -> Self {
            // SAFETY: the caller's AVX2. Written as a load from the key, so that
            // the compiler makes one `VBROADCASTI128` of it.
            unsafe {
                W(_mm256_broadcastsi128_si256(_mm_loadu_si128(
                    (&raw const k.0).cast(),
                )))
            }
        }

        #[inline(always)]
        fn rho<const K: u32>(self) -> Self {
            // SAFETY: a value exists, so the processor has AVX2.
            W(unsafe { permute(self.0, const { moved(1, K as usize, 0) }) })
        }

        #[inline(always)]
        fn rho2<const K: u32>(self) -> Self {
            // SAFETY: as in `rho`.
            W(unsafe { permute(self.0, const { moved(2, 2 * K as usize, 0) }) })
        }

        #[inline(always)]
        fn last(self) -> Self {
            // SAFETY: as in `rho`.
            W(unsafe { permute(self.0, const { moved(0, 0, 2) }) })
        }

        #[inline(always)]
        unsafe fn pack(blocks: &[[u8; 16]]) -> [Self; 8] {
            let blocks: &[[u8; 16]; 16] = blocks.try_into().expect("sixteen blocks");
            // SAFETY: the caller's AVX2; each load is of one block.
            unsafe {
                let mut x = [_mm256_setzero_si256(); 8];
                for (i, x) in x.iter_mut().enumerate() {
                    let low = _mm_loadu_si128(blocks[i].as_ptr().cast());
                    let high = _mm_loadu_si128(blocks[i + 8].as_ptr().cast());
                    *x = permute(_mm256_set_m128i(high, low), TRANSPOSE);
                }
                transpose_bits(&mut x);
                let mut planes = [W(_mm256_setzero_si256()); 8];
                for (p, x) in planes.iter_mut().zip(x) {
                    *p = W(x);
                }
                planes
            }
        }

        #[inline(always)]
        fn unpack(planes: &[Self; 8], blocks: &mut [[u8; 16]]) {
            let blocks: &mut [[u8; 16]; 16] = blocks.try_into().expect("sixteen blocks");
            // SAFETY: a value exists, so the processor has AVX2; each store is of
            // one block.
            unsafe {
                let mut x = [planes[0].0; 8];
                for (x, p) in x.iter_mut().zip(planes) {
                    *x = p.0;
                }
                transpose_bits(&mut x);
                for (i, x) in x.into_iter().enumerate() {
                    let x = permute(x, TRANSPOSE);
                    _mm_storeu_si128(blocks[i].as_mut_ptr().cast(), _mm256_castsi256_si128(x));
                    let high = _mm256_extracti128_si256::<1>(x);
                    _mm_storeu_si128(blocks[i + 8].as_mut_ptr().cast(), high);
                }
            }
        }
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_endian = "little",
    target_feature = "neon"
))]
mod neon {
    //! The planes in NEON registers, which every AArch64 processor that this
    //! crate is for has.

    use super::{moved, Plane, TRANSPOSE};
    use core::arch::aarch64::*;
    use core::ops::{BitAnd, BitXor};

    #[derive(Clone, Copy)]
    #[repr(transparent)]
    pub(crate) struct V(uint8x16_t);

    // SAFETY: all zeroes is a valid vector, which owns nothing.
    unsafe impl secret_bytes::Plain for V {}

    impl BitXor for V {
        type Output = Self;
        #[inline(always)]
        fn bitxor(self, o: Self) -> Self {
            // SAFETY: NEON is enabled for the whole build (the module is compiled only
            // then); pointers are to 16 bytes.
            unsafe { V(veorq_u8(self.0, o.0)) }
        }
    }

    impl BitAnd for V {
        type Output = Self;
        #[inline(always)]
        fn bitand(self, o: Self) -> Self {
            // SAFETY: NEON is enabled for the whole build (the module is compiled only
            // then); pointers are to 16 bytes.
            unsafe { V(vandq_u8(self.0, o.0)) }
        }
    }

    /// The byte permutation `out[i] = x[INDEX[i]]`, a constant `TBL`.
    #[inline(always)]
    fn permute(x: uint8x16_t, index: [u8; 16]) -> uint8x16_t {
        // SAFETY: NEON is enabled for the whole build (the module is compiled only
        // then); pointers are to 16 bytes.
        unsafe {
            // SAFETY: 16 readable bytes.
            vqtbl1q_u8(x, vld1q_u8(index.as_ptr()))
        }
    }

    #[inline(always)]
    fn swap_move<const N: i32>(a: &mut uint8x16_t, b: &mut uint8x16_t, m: uint8x16_t) {
        // SAFETY: NEON is enabled for the whole build (the module is compiled only
        // then); pointers are to 16 bytes.
        unsafe {
            let a64 = vreinterpretq_u64_u8(*a);
            let t = vandq_u8(veorq_u8(vreinterpretq_u8_u64(vshrq_n_u64::<N>(a64)), *b), m);
            *b = veorq_u8(*b, t);
            let t = vreinterpretq_u8_u64(vshlq_n_u64::<N>(vreinterpretq_u64_u8(t)));
            *a = veorq_u8(*a, t);
        }
    }

    /// As `super::transpose_bits`.
    #[inline(always)]
    fn transpose_bits(x: &mut [uint8x16_t; 8]) {
        // SAFETY: NEON is enabled for the whole build (the module is compiled only
        // then); pointers are to 16 bytes.
        unsafe {
            let m1 = vdupq_n_u8(0x55);
            let m2 = vdupq_n_u8(0x33);
            let m4 = vdupq_n_u8(0x0f);
            let [x0, x1, x2, x3, x4, x5, x6, x7] = x;
            swap_move::<1>(x0, x1, m1);
            swap_move::<1>(x2, x3, m1);
            swap_move::<1>(x4, x5, m1);
            swap_move::<1>(x6, x7, m1);
            swap_move::<2>(x0, x2, m2);
            swap_move::<2>(x1, x3, m2);
            swap_move::<2>(x4, x6, m2);
            swap_move::<2>(x5, x7, m2);
            swap_move::<4>(x0, x4, m4);
            swap_move::<4>(x1, x5, m4);
            swap_move::<4>(x2, x6, m4);
            swap_move::<4>(x3, x7, m4);
        }
    }

    // SAFETY: NEON, which the whole build has (the module is compiled only then).
    unsafe impl Plane for V {
        type Key = Self;

        #[inline(always)]
        unsafe fn key(k: &Self) -> Self {
            *k
        }

        #[inline(always)]
        fn rho<const K: u32>(self) -> Self {
            V(permute(self.0, const { moved(1, K as usize, 0) }))
        }

        #[inline(always)]
        fn rho2<const K: u32>(self) -> Self {
            V(permute(self.0, const { moved(2, 2 * K as usize, 0) }))
        }

        #[inline(always)]
        fn last(self) -> Self {
            V(permute(self.0, const { moved(0, 0, 2) }))
        }

        #[inline(always)]
        unsafe fn pack(blocks: &[[u8; 16]]) -> [Self; 8] {
            let blocks: &[[u8; 16]; 8] = blocks.try_into().expect("eight blocks");
            // SAFETY: NEON is enabled for the whole build (the module is compiled only
            // then); pointers are to 16 bytes.
            unsafe {
                // SAFETY: each block is 16 readable bytes.
                let mut x = blocks.map(|b| permute(vld1q_u8(b.as_ptr()), TRANSPOSE));
                transpose_bits(&mut x);
                x.map(V)
            }
        }

        #[inline(always)]
        fn unpack(planes: &[Self; 8], blocks: &mut [[u8; 16]]) {
            let blocks: &mut [[u8; 16]; 8] = blocks.try_into().expect("eight blocks");
            // SAFETY: NEON is enabled for the whole build (the module is compiled only
            // then); pointers are to 16 bytes.
            unsafe {
                let mut x = planes.map(|p| p.0);
                transpose_bits(&mut x);
                for (b, x) in blocks.iter_mut().zip(x) {
                    vst1q_u8(b.as_mut_ptr(), permute(x, TRANSPOSE));
                }
            }
        }
    }

    impl super::Stored for V {
        #[inline(always)]
        fn broadcast(block: &[u8; 16]) -> [Self; 8] {
            // SAFETY: NEON is enabled for the whole build (the module is compiled only
            // then); pointers are to 16 bytes.
            unsafe {
                // SAFETY: 16 readable bytes.
                let x = permute(vld1q_u8(block.as_ptr()), TRANSPOSE);
                core::array::from_fn(|i| V(vtstq_u8(x, vdupq_n_u8(1 << i))))
            }
        }
    }
}
