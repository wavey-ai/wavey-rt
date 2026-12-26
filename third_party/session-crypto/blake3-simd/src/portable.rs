//! The compression function as the paper has it, for every processor and for the
//! compiler: [`crate::DeriveKey::new`] is a `const fn`.

use crate::{Cv, BLOCK_LEN};

/// The first eight words of the fractional parts of the square roots of 2, 3, 5 ..: the
/// initial values of SHA-256.
pub(crate) const IV: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];

/// The same as bytes: the key of the plain hash.
pub(crate) const IV_BYTES: Cv = {
    let mut bytes = [0; 32];
    let mut i = 0;
    while i < 32 {
        bytes[i] = IV[i / 4].to_le_bytes()[i % 4];
        i += 1;
    }
    bytes
};

/// What the message goes through from one round to the next.
const PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];

/// Which word of the message is added where: row `r` is [`PERMUTATION`] applied `r` times.
/// To look it up here is the same as to move the message, without the moves.
pub(crate) const SCHEDULE: [[usize; 16]; 7] = {
    let mut s = [[0; 16]; 7];
    let mut i = 0;
    while i < 16 {
        s[0][i] = i;
        i += 1;
    }
    let mut r = 1;
    while r < 7 {
        let mut i = 0;
        while i < 16 {
            s[r][i] = s[r - 1][PERMUTATION[i]];
            i += 1;
        }
        r += 1;
    }
    s
};

#[inline(always)]
const fn g(v: &mut [u32; 16], [a, b, c, d]: [usize; 4], x: u32, y: u32) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(12);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(8);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(7);
}

/// Round `R`; a constant, so that the places of the words are constants too.
#[inline(always)]
const fn round<const R: usize>(v: &mut [u32; 16], m: &[u32; 16]) {
    let s = &SCHEDULE[R];
    g(v, [0, 4, 8, 12], m[s[0]], m[s[1]]);
    g(v, [1, 5, 9, 13], m[s[2]], m[s[3]]);
    g(v, [2, 6, 10, 14], m[s[4]], m[s[5]]);
    g(v, [3, 7, 11, 15], m[s[6]], m[s[7]]);
    g(v, [0, 5, 10, 15], m[s[8]], m[s[9]]);
    g(v, [1, 6, 11, 12], m[s[10]], m[s[11]]);
    g(v, [2, 7, 8, 13], m[s[12]], m[s[13]]);
    g(v, [3, 4, 9, 14], m[s[14]], m[s[15]]);
}

/// `N` words of four bytes, the first byte the lowest.
#[inline(always)]
pub(crate) const fn words<const N: usize>(bytes: &[u8]) -> [u32; N] {
    let mut words = [0; N];
    let mut i = 0;
    while i < N {
        let at = 4 * i;
        words[i] = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        i += 1;
    }
    words
}

/// The compression function: all 16 words that come out.
#[inline(always)]
pub(crate) const fn compress(
    cv: &Cv,
    block: &[u8; BLOCK_LEN],
    counter: u64,
    len: u32,
    flags: u32,
) -> [u32; 16] {
    let m = words::<16>(block);
    let h = words::<8>(cv);
    let mut v = [
        h[0],
        h[1],
        h[2],
        h[3],
        h[4],
        h[5],
        h[6],
        h[7],
        IV[0],
        IV[1],
        IV[2],
        IV[3],
        counter as u32,
        (counter >> 32) as u32,
        len,
        flags,
    ];
    round::<0>(&mut v, &m);
    round::<1>(&mut v, &m);
    round::<2>(&mut v, &m);
    round::<3>(&mut v, &m);
    round::<4>(&mut v, &m);
    round::<5>(&mut v, &m);
    round::<6>(&mut v, &m);
    let mut i = 0;
    while i < 8 {
        v[i] ^= v[i + 8];
        v[i + 8] ^= h[i];
        i += 1;
    }
    v
}

/// The chaining value in what [`compress`] returned, as bytes.
pub(crate) const fn chaining_value(v: &[u32; 16]) -> Cv {
    let mut bytes = [0; 32];
    let mut i = 0;
    while i < 32 {
        bytes[i] = v[i / 4].to_le_bytes()[i % 4];
        i += 1;
    }
    bytes
}
