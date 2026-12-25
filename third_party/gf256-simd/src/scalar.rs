//! The portable level: split-nibble tables, one byte at a time.

use crate::field::nib;
use crate::kernel::{window, xor_short, KernelSet};

#[inline]
pub(crate) fn mul_copy_scalar(dst: &mut [u8], src: &[u8], coeff: u8) {
    let t = nib(coeff);
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = t[(s & 0x0F) as usize] ^ t[16 + (s >> 4) as usize];
    }
}

#[inline]
pub(crate) fn mul_add_scalar(dst: &mut [u8], src: &[u8], coeff: u8) {
    let t = nib(coeff);
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d ^= t[(s & 0x0F) as usize] ^ t[16 + (s >> 4) as usize];
    }
}

#[inline]
pub(crate) fn mul_assign_scalar(dst: &mut [u8], coeff: u8) {
    let t = nib(coeff);
    for d in dst.iter_mut() {
        let s = *d;
        *d = t[(s & 0x0F) as usize] ^ t[16 + (s >> 4) as usize];
    }
}

pub(crate) struct Ks;
impl KernelSet for Ks {
    const BATCH: usize = 4;
    #[inline(always)]
    unsafe fn k<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    ) {
        k::<N, COPY>(dst, s, c, len)
    }
    #[inline(always)]
    unsafe fn k_inline<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    ) {
        k::<N, COPY>(dst, s, c, len)
    }
}

/// # Safety
/// See [`kern`](crate::kernel::kern).
pub(crate) unsafe fn k<const N: usize, const COPY: bool>(
    dst: *mut u8,
    s: [*const u8; N],
    c: [u8; N],
    len: usize,
) {
    for j in 0..N {
        // SAFETY: per the contract `dst` and `s[j]` are valid for `len`
        // bytes; they alias only for the in-place case, which takes the
        // branch that never creates a second slice.
        let d = core::slice::from_raw_parts_mut(dst, len);
        if COPY && j == 0 {
            if core::ptr::eq(s[0], dst) {
                mul_assign_scalar(d, c[0]);
            } else {
                mul_copy_scalar(d, core::slice::from_raw_parts(s[0], len), c[0]);
            }
        } else {
            mul_add_scalar(d, core::slice::from_raw_parts(s[j], len), c[j]);
        }
    }
}

/// # Safety
/// As [`k`].
pub(crate) unsafe fn small<const N: usize, const COPY: bool>(
    dst: *mut u8,
    s: [*const u8; N],
    c: [u8; N],
    len: usize,
) {
    k::<N, COPY>(dst, s, c, len)
}

/// # Safety
/// `dst[..len]` valid for reads and writes, `src[..len]` for reads, no overlap.
pub(crate) unsafe fn xor(dst: *mut u8, src: *const u8, len: usize) {
    xor_short(dst, src, len)
}

/// # Safety
/// None beyond the types (portable code); `unsafe` to match the other levels.
pub(crate) unsafe fn win_add(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    window::<Ks, false>(dst, srcs, coeffs)
}

/// # Safety
/// As [`win_add`].
pub(crate) unsafe fn win_copy(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    window::<Ks, true>(dst, srcs, coeffs)
}

/// # Safety
/// As [`win_add`].
pub(crate) unsafe fn prefix<I: Iterator<Item = (u8, [u8; 16])>>(acc: &mut [u8; 16], terms: I) {
    for (c, p) in terms {
        mul_add_scalar(acc, &p, c);
    }
}
