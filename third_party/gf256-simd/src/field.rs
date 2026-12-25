//! Scalar field arithmetic and the tables every kernel is built from.

/// Primitive polynomial `x^8 + x^4 + x^3 + x^2 + 1`.
const POLY: u16 = 0x11D;

const fn build_exp_log() -> ([u8; 512], [u8; 256], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut inv = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0usize;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= POLY;
        }
        i += 1;
    }
    exp[510] = exp[0];
    exp[511] = exp[1];

    let mut a = 1usize;
    while a < 256 {
        inv[a] = exp[255 - log[a] as usize];
        a += 1;
    }
    (exp, log, inv)
}

pub(crate) const TABLES: ([u8; 512], [u8; 256], [u8; 256]) = build_exp_log();
const EXP: [u8; 512] = TABLES.0;
const LOG: [u8; 256] = TABLES.1;
const INV: [u8; 256] = TABLES.2;

/// Scalar multiply in `GF(2^8)`.
#[inline]
pub const fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        EXP[LOG[a as usize] as usize + LOG[b as usize] as usize]
    }
}

/// Multiplicative inverse in `GF(2^8)` (`inv(0) == 0`).
#[inline]
pub const fn inv(a: u8) -> u8 {
    INV[a as usize]
}

/// Division `a / b` in `GF(2^8)` (panics in debug if `b == 0`).
#[inline]
pub const fn div(a: u8, b: u8) -> u8 {
    debug_assert!(b != 0);
    mul(a, inv(b))
}

/// Split-nibble product tables: row `c` holds `c * n` for the 16 low-nibble
/// values `n` in bytes `0..16` and `c * (n << 4)` in bytes `16..32`, so one
/// coefficient's two lookup tables share a single cache line.
const fn build_nibble_tables() -> [[u8; 32]; 256] {
    let mut t = [[0u8; 32]; 256];
    let mut c = 0usize;
    while c < 256 {
        let mut n = 0usize;
        while n < 16 {
            t[c][n] = mul(c as u8, n as u8);
            t[c][16 + n] = mul(c as u8, (n as u8) << 4);
            n += 1;
        }
        c += 1;
    }
    t
}

#[repr(C, align(64))]
struct NibbleTables([[u8; 32]; 256]);
static NIB: NibbleTables = NibbleTables(build_nibble_tables());

#[inline(always)]
pub(crate) fn nib(c: u8) -> &'static [u8; 32] {
    &NIB.0[c as usize]
}

/// `GF2P8AFFINEQB` matrices: `GF_AFFINE[c]` is the 8x8 bit matrix over GF(2)
/// of the linear map `x -> c * x` in `GF(2^8)/0x11D`.
///
/// `GF2P8MULB` cannot be used for this field: it hard-codes the AES polynomial
/// `0x11B`. The affine instruction computes output bit `i` as
/// `parity(matrix.byte[7 - i] & x)`, so byte `7 - i` of the qword holds, for
/// each input bit `j`, bit `i` of `c * 2^j`.
#[cfg(any(
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ),
    test
))]
const fn build_affine() -> [u64; 256] {
    let mut m = [0u64; 256];
    let mut c = 0usize;
    while c < 256 {
        let mut q = 0u64;
        let mut i = 0;
        while i < 8 {
            let mut row = 0u8;
            let mut j = 0;
            while j < 8 {
                if (mul(c as u8, 1u8 << j) >> i) & 1 != 0 {
                    row |= 1 << j;
                }
                j += 1;
            }
            q |= (row as u64) << (8 * (7 - i));
            i += 1;
        }
        m[c] = q;
        c += 1;
    }
    m
}

#[cfg(any(
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ),
    test
))]
pub(crate) static GF_AFFINE: [u64; 256] = build_affine();
