//! Level-explicit entry points: one `match` on the level, then straight into
//! that level's code.

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
use crate::aarch64::{neon, neon_clmul};
use crate::kernel::xor_short;
use crate::level::Level;
use crate::scalar;
#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    target_feature = "sse2"
))]
use crate::x86::{avx2, gfni, gfni512, gfni_vl, ssse3};

/// Calls `$f` of the module implementing `$lv`.
macro_rules! dispatch {
    ($lv:expr, $f:ident $(::<$($g:tt),*>)? ($($a:expr),* $(,)?)) => {
        match $lv {
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Level::Neon => neon::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Level::NeonClmul => neon_clmul::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "sse2"))]
            Level::Ssse3 => ssse3::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "sse2"))]
            Level::Avx2 => avx2::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "sse2"))]
            Level::Gfni => gfni::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "sse2"))]
            Level::GfniVl => gfni_vl::$f $(::<$($g),*>)? ($($a),*),
            #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "sse2"))]
            Level::Gfni512 => gfni512::$f $(::<$($g),*>)? ($($a),*),
            _ => scalar::$f $(::<$($g),*>)? ($($a),*),
        }
    };
}

// The public functions pass `level()` to the functions below.

/// # Safety
/// `lv.is_supported()` must hold on this CPU, as it does for every level that
/// `level()` and `supported_levels()` yield.
#[inline]
pub(crate) unsafe fn mul_add_lv(lv: Level, dst: &mut [u8], src: &[u8], coeff: u8) {
    let len = dst.len().min(src.len());
    if len == 0 || coeff == 0 {
        return;
    }
    if coeff == 1 {
        // SAFETY: as below.
        return xor_call(lv, dst.as_mut_ptr(), src.as_ptr(), len);
    }
    // SAFETY: both pointers are valid for `len` bytes and cannot overlap
    // (`&mut` versus `&`).
    dispatch!(
        lv,
        k::<1, false>(dst.as_mut_ptr(), [src.as_ptr()], [coeff], len)
    )
}

/// # Safety
/// As [`mul_add_lv`].
#[inline]
pub(crate) unsafe fn mul_assign_lv(lv: Level, dst: &mut [u8], coeff: u8) {
    if dst.is_empty() || coeff == 1 {
        return;
    }
    if coeff == 0 {
        dst.fill(0);
        return;
    }
    let p = dst.as_mut_ptr();
    // SAFETY: the one aliasing form the kernels allow: a single source that
    // is exactly `dst`, write-only form.
    dispatch!(lv, k::<1, true>(p, [p as *const u8], [coeff], dst.len()))
}

/// # Safety
/// As [`mul_add_lv`].
#[inline]
pub(crate) unsafe fn mul_copy_lv(lv: Level, dst: &mut [u8], src: &[u8], coeff: u8) {
    let len = dst.len().min(src.len());
    if len == 0 {
        return;
    }
    if coeff == 0 {
        dst[..len].fill(0);
        return;
    }
    if coeff == 1 {
        dst[..len].copy_from_slice(&src[..len]);
        return;
    }
    // SAFETY: as in `mul_add_lv`.
    dispatch!(
        lv,
        k::<1, true>(dst.as_mut_ptr(), [src.as_ptr()], [coeff], len)
    )
}

/// `dst ^= src` out of line, so that `mul_add` does not make its callers save
/// registers for a coefficient that few calls have.
///
/// # Safety
/// As [`mul_add_lv`]; `dst[..len]` valid for reads and writes, `src[..len]`
/// for reads, no overlap.
#[inline(never)]
unsafe fn xor_call(lv: Level, dst: *mut u8, src: *const u8, len: usize) {
    if len < XOR_LEVEL_MIN {
        xor_short(dst, src, len)
    } else {
        dispatch!(lv, xor(dst, src, len))
    }
}

/// Shortest XOR that goes through a level's kernel: below it, finding and
/// calling that kernel takes more instructions than it saves.
pub(crate) const XOR_LEVEL_MIN: usize = 128;

/// `dst ^= src` over the shorter of the two.
///
/// # Safety
/// As [`mul_add_lv`].
#[inline]
pub(crate) unsafe fn xor_lv(lv: Level, dst: &mut [u8], src: &[u8]) {
    let len = dst.len().min(src.len());
    // SAFETY: as in `mul_add_lv`.
    dispatch!(lv, xor(dst.as_mut_ptr(), src.as_ptr(), len))
}

/// Most sources a window may have to skip the window driver ([`small_lv`]).
pub(crate) const SMALL_MAX: usize = 8;

/// The pointers and coefficients of a window that is exactly `N` sources,
/// each covering all of a non-empty `dst`: the shape an `N`-way kernel takes
/// directly, without the window driver's staging.
#[inline(always)]
fn exactly<const N: usize>(
    dst: &[u8],
    srcs: &[&[u8]],
    coeffs: &[u8],
) -> Option<([*const u8; N], [u8; N])> {
    let s: &[&[u8]; N] = srcs.try_into().ok()?;
    let c: &[u8; N] = coeffs.try_into().ok()?;
    let len = dst.len();
    if len == 0 {
        return None;
    }
    let mut p = [core::ptr::null::<u8>(); N];
    let mut j = 0;
    while j < N {
        if s[j].len() < len {
            return None;
        }
        p[j] = s[j].as_ptr();
        j += 1;
    }
    Some((p, *c))
}

/// Applies a window of one to [`SMALL_MAX`] sources that all cover `dst`
/// straight through the kernels and reports `true`; `false` (nothing done)
/// for every other window.
///
/// Through the window driver such a window would pay for the driver's staging
/// arrays, which is a noticeable share of the work for a few short sources.
///
/// # Safety
/// As [`mul_add_lv`].
#[inline(always)]
pub(crate) unsafe fn small_lv<const COPY: bool>(
    lv: Level,
    dst: &mut [u8],
    srcs: &[&[u8]],
    coeffs: &[u8],
) -> bool {
    macro_rules! arm {
        ($n:literal) => {{
            let Some((p, c)) = exactly::<$n>(dst, srcs, coeffs) else {
                return false;
            };
            // SAFETY: `$n` sources of at least `dst.len()` bytes, none
            // overlapping `dst` (`&` versus `&mut`).
            dispatch!(lv, small::<$n, COPY>(dst.as_mut_ptr(), p, c, dst.len()));
            true
        }};
    }
    match srcs.len() {
        1 => arm!(1),
        2 => arm!(2),
        3 => arm!(3),
        4 => arm!(4),
        5 => arm!(5),
        6 => arm!(6),
        7 => arm!(7),
        8 => arm!(8),
        _ => false,
    }
}

/// # Safety
/// As [`mul_add_lv`].
#[inline(always)]
pub(crate) unsafe fn mul_sum_add_lv(lv: Level, dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    if srcs.len() <= SMALL_MAX && small_lv::<false>(lv, dst, srcs, coeffs) {
        return;
    }
    dispatch!(lv, win_add(dst, srcs, coeffs))
}

/// # Safety
/// As [`mul_add_lv`].
#[inline(always)]
pub(crate) unsafe fn mul_sum_copy_lv(lv: Level, dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
    if srcs.len() <= SMALL_MAX && small_lv::<true>(lv, dst, srcs, coeffs) {
        return;
    }
    dispatch!(lv, win_copy(dst, srcs, coeffs))
}

/// # Safety
/// As [`mul_add_lv`].
#[inline]
pub(crate) unsafe fn mul_add_16_sum_lv<I: Iterator<Item = (u8, [u8; 16])>>(
    lv: Level,
    acc: &mut [u8; 16],
    terms: I,
) {
    dispatch!(lv, prefix(acc, terms))
}
