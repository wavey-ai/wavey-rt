//! Helpers shared by the integration tests. Nothing here uses the crate: the
//! reference multiply is written from the field's definition.
#![allow(dead_code)]

/// `a * b` in `GF(2)[x] / 0x11D`, one bit at a time.
pub fn slow_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        let carry = a & 0x80 != 0;
        a <<= 1;
        if carry {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    p
}

/// `dst ^= c * src` over the shorter length.
pub fn slow_mul_add(dst: &mut [u8], src: &[u8], c: u8) {
    for (d, &s) in dst.iter_mut().zip(src) {
        *d ^= slow_mul(s, c);
    }
}

/// `sum c[k] * s[k]`, on top of `init`.
pub fn slow_sum(init: &[u8], srcs: &[&[u8]], coeffs: &[u8]) -> Vec<u8> {
    let mut out = init.to_vec();
    for (s, &c) in srcs.iter().zip(coeffs) {
        slow_mul_add(&mut out, s, c);
    }
    out
}

/// xorshift64.
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn byte(&mut self) -> u8 {
        (self.next() >> 24) as u8
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() >> 11) as usize % n
    }
    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.byte()).collect()
    }
}
