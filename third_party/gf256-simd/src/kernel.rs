//! Generic vector kernels and the window driver.

use crate::field::nib;

// How the `unsafe` in this crate is organised.
//
// Three facts have to hold for a kernel call to be sound, and each is
// established in one place:
//
// 1. The CPU has the instructions. The public functions pass `level()` to a
//    `*_lv` function in `dispatch`; only levels that passed `self_test`, which
//    asks the CPU first, are ever stored behind `level()`. `dispatch!` then
//    calls a `#[target_feature]` function made by `vector_level!`, and every
//    `Backend` method is `#[inline(always)]` into such a function.
// 2. Pointers are in bounds. The `*_lv` functions and the window driver take
//    slices and derive one `len` that no source and no destination is shorter
//    than; the kernels only touch `..len` of each pointer they are given.
// 3. Nothing aliases. `dst` comes from `&mut [u8]` and the sources from
//    `&[u8]`, so the borrow checker has already ruled it out. The exception is
//    `mul_assign_lv`, which passes `dst` as its own single source.
//
// The bodies of `unsafe fn`s rely on their `# Safety` section throughout; the
// `// SAFETY:` comments mark the places where a fact is established.

/// One SIMD flavour: how to load, store, combine and multiply byte vectors.
///
/// Every method is `#[inline(always)]` and is only ever instantiated inside a
/// `#[target_feature]` function of the matching level, which is what makes the
/// intrinsic calls sound and lets them inline.
///
/// # Safety
/// For every method: the CPU must support the back end's instructions. `load`
/// and `store` need `p` valid for `WIDTH` bytes, at any alignment; `pre` and
/// `tail` have the pointer contract of [`kern`].
#[allow(clippy::missing_safety_doc)] // stated once, above
pub(crate) trait Backend {
    /// A vector of `WIDTH` bytes.
    type V: Copy;
    /// Per-coefficient multiplier state (nibble tables or an affine matrix).
    type K: Copy;
    const WIDTH: usize;
    /// Sources fused per pass over `dst` (bounded by the register file).
    const BATCH: usize;
    /// Whether [`Backend::xor3`] is a single instruction.
    const XOR3: bool = false;
    /// 16-byte backends: remainders of at least this many bytes (1 to 15) are
    /// finished with one overlapping vector, shorter ones with a byte loop.
    const TAIL_VEC_MIN: usize = 1;
    /// Whether [`kern`] shifts its loops so that sources sharing one offset
    /// from a vector boundary are loaded aligned (from [`align_min`] bytes).
    const ALIGN: bool = false;

    unsafe fn konst(c: u8) -> Self::K;
    unsafe fn load(p: *const u8) -> Self::V;
    unsafe fn store(p: *mut u8, v: Self::V);
    unsafe fn zero() -> Self::V;
    unsafe fn xor(a: Self::V, b: Self::V) -> Self::V;
    /// `c * v` in every byte lane.
    unsafe fn mul(k: Self::K, v: Self::V) -> Self::V;
    #[inline(always)]
    unsafe fn xor3(a: Self::V, b: Self::V, c: Self::V) -> Self::V {
        Self::xor(a, Self::xor(b, c))
    }
    /// What [`Backend::pre`] hands to [`Backend::tail`].
    type Pre: Copy;
    /// Runs before [`kern`]'s loops, while `dst` is still untouched: the
    /// part of the tail that must not read bytes the loops have just stored.
    unsafe fn pre<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: &[*const u8; N],
        k: &[Self::K; N],
        len: usize,
    ) -> Self::Pre;
    /// Finishes bytes `i..len` (fewer than `2 * WIDTH`) of [`kern`].
    unsafe fn tail<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: &[*const u8; N],
        k: &[Self::K; N],
        c: &[u8; N],
        i: usize,
        len: usize,
        pre: Self::Pre,
    );
}

/// Most sources one pass of a many-source kernel takes.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
pub(crate) const WIDE_CAP: usize = 32;

/// `d ^ sum_j k[j] * s[j][off..off + WIDTH]`.
///
/// # Safety
/// Every `s[j]` valid for reads of `off + WIDTH` bytes; the CPU must support
/// `B`'s instruction set.
#[inline(always)]
unsafe fn fold<B: Backend, const N: usize>(
    mut d: B::V,
    s: &[*const u8; N],
    k: &[B::K; N],
    off: usize,
) -> B::V {
    let mut j = 0;
    // Pair sources only where a true three-input XOR exists.
    while B::XOR3 && j + 2 <= N {
        d = B::xor3(
            d,
            B::mul(k[j], B::load(s[j].add(off))),
            B::mul(k[j + 1], B::load(s[j + 1].add(off))),
        );
        j += 2;
    }
    while j < N {
        d = B::xor(d, B::mul(k[j], B::load(s[j].add(off))));
        j += 1;
    }
    d
}

/// [`fold`] for two adjacent vectors at once, source by source, so each
/// source's loads and lookups stay together in the instruction stream.
///
/// # Safety
/// As [`fold`], with `off + 2 * WIDTH`.
#[inline(always)]
unsafe fn fold2<B: Backend, const N: usize>(
    mut d0: B::V,
    mut d1: B::V,
    s: &[*const u8; N],
    k: &[B::K; N],
    off: usize,
) -> (B::V, B::V) {
    let w = B::WIDTH;
    let mut j = 0;
    while B::XOR3 && j + 2 <= N {
        d0 = B::xor3(
            d0,
            B::mul(k[j], B::load(s[j].add(off))),
            B::mul(k[j + 1], B::load(s[j + 1].add(off))),
        );
        d1 = B::xor3(
            d1,
            B::mul(k[j], B::load(s[j].add(off + w))),
            B::mul(k[j + 1], B::load(s[j + 1].add(off + w))),
        );
        j += 2;
    }
    while j < N {
        d0 = B::xor(d0, B::mul(k[j], B::load(s[j].add(off))));
        d1 = B::xor(d1, B::mul(k[j], B::load(s[j].add(off + w))));
        j += 1;
    }
    (d0, d1)
}

/// Shortest destination for which [`kern`] aligns its loads to the sources:
/// from here on the extra head vector costs less than the line-crossing loads
/// it saves. Always at least two vectors, so head and tail never overlap.
///
/// Core cycles on an EPYC 9845 (Zen 5c), sources 16 bytes past a cache line
/// (as in a heap-allocated ring chunk), `dst` at an odd offset; plain loops ->
/// shifted loops, whether or not the thresholds below choose them:
///
/// ```text
///   sources x bytes       512-bit         256-bit, VL
///   1 x 1316             75 -> 65         85 -> 78
///   4 x 188              43 -> 50         47 -> 52
///   4 x 564              85 -> 63         83 -> 80
///   8 x 316              90 -> 73         92 -> 86
///   8 x 1316            249 -> 141       316 -> 224
///   32 x 188            234 -> 249       233 -> 244
///   32 x 1316          1188 -> 718      1444 -> 983
/// ```
///
/// (From wavey-rt ac6da38; indicative, as the machine was shared.) Packets cut
/// from one buffer start one payload length apart, 1316 bytes say, so eight of
/// them have no common boundary and take the plain loops.
///
/// The table levels do not do this: they are bound by their shuffles, and
/// aligned sources made AVX2 only 1% faster there.
pub(crate) const fn align_min(width: usize, sources: usize) -> usize {
    if sources >= 8 {
        256
    } else if width >= 64 {
        512
    } else {
        1024
    }
}

/// The one kernel behind every vector level:
/// `dst[..len] (= | ^=) sum_j c[j] * s[j][..len]` in a single pass over `dst`
/// (`COPY` selects `=`, which never reads `dst`).
///
/// # Safety
/// - `dst` must be valid for writes (and reads unless `COPY`) of `len` bytes
///   and every `s[j]` valid for reads of `len` bytes.
/// - No source may overlap `dst`, except that with `N == 1 && COPY` the source
///   may be exactly `dst` (in-place multiply).
/// - The CPU must support `B`'s instruction set.
#[inline(always)]
pub(crate) unsafe fn kern<B: Backend, const N: usize, const COPY: bool>(
    dst: *mut u8,
    s: [*const u8; N],
    c: [u8; N],
    len: usize,
) {
    let mut k = [B::konst(0); N];
    let mut j = 0;
    while j < N {
        k[j] = B::konst(c[j]);
        j += 1;
    }
    let w = B::WIDTH;
    // Where every source sits at the same distance from a vector boundary (the
    // slots of one ring chunk do), start the loops at their first boundary, so
    // that no load straddles a cache line. The bytes before it come from one
    // vector over the first `w` bytes, computed now and stored last: like
    // `pre`, it agrees with the loops wherever the two overlap.
    let (mut dst, mut s, mut len) = (dst, s, len);
    let start = dst;
    let mut head = B::zero();
    let mut shifted = false;
    if B::ALIGN && len >= align_min(w, N) {
        let at = s[0] as usize;
        let mut apart = 0;
        let mut j = 1;
        while j < N {
            apart |= s[j] as usize ^ at;
            j += 1;
        }
        // `w` is a power of two.
        if apart & (w - 1) == 0 && at & (w - 1) != 0 {
            let d = if COPY { B::zero() } else { B::load(dst) };
            head = fold::<B, N>(d, &s, &k, 0);
            let by = w - (at & (w - 1));
            // SAFETY: `by < w <= len / 2`.
            dst = dst.add(by);
            len -= by;
            let mut j = 0;
            while j < N {
                s[j] = s[j].add(by);
                j += 1;
            }
            shifted = true;
        }
    }
    let pre = B::pre::<N, COPY>(dst, &s, &k, len);
    let mut i = 0usize;
    // A single source leaves the 16-byte backends short of work per
    // iteration: take four vectors at a time.
    // Loop bounds are computed up front so each loop is a plain
    // `add / cmp / jne` on the index (no extra address arithmetic competing
    // with the vector ports).
    let end4 = if N == 1 && w == 16 { len - len % 64 } else { 0 };
    while i < end4 {
        // All four results are computed before the first store, so the
        // in-place form reads every byte before it is overwritten.
        let mut d = [B::zero(); 4];
        let mut u = 0;
        while u < 4 {
            if !COPY {
                d[u] = B::load(dst.add(i + 16 * u));
            }
            d[u] = fold::<B, N>(d[u], &s, &k, i + 16 * u);
            u += 1;
        }
        u = 0;
        while u < 4 {
            B::store(dst.add(i + 16 * u), d[u]);
            u += 1;
        }
        i += 64;
    }
    let end2 = len - (len - i) % (2 * w);
    while i < end2 {
        let (d0, d1) = if COPY {
            (B::zero(), B::zero())
        } else {
            (B::load(dst.add(i)), B::load(dst.add(i + w)))
        };
        let (d0, d1) = fold2::<B, N>(d0, d1, &s, &k, i);
        B::store(dst.add(i), d0);
        B::store(dst.add(i + w), d1);
        i += 2 * w;
    }
    // 128-bit backends take their last whole vector in `tail128`.
    if w > 16 && i + w <= len {
        let d = if COPY { B::zero() } else { B::load(dst.add(i)) };
        B::store(dst.add(i), fold::<B, N>(d, &s, &k, i));
        i += w;
    }
    B::tail::<N, COPY>(dst, &s, &k, &c, i, len, pre);
    if shifted {
        B::store(start, head);
    }
}

/// The last 16 bytes of the result, for lengths that end in a vector tail
/// (`len % 16 >= B::TAIL_VEC_MIN`): computed here, before the loops store
/// anything, and written by [`tail128`] after them.
///
/// Doing it first keeps the load of `dst[len - 16..]` clear of the loop's
/// last store, which it would partly overlap (a store-forwarding stall), and
/// makes one rule cover all three forms: the overlapped bytes get the value
/// the loop also gives them, whether that is `old ^ products`, the products
/// alone, or `c * old` in place.
///
/// # Safety
/// As [`kern`], with `B::WIDTH == 16`.
#[inline(always)]
pub(crate) unsafe fn pre128<B: Backend, const N: usize, const COPY: bool>(
    dst: *mut u8,
    s: &[*const u8; N],
    k: &[B::K; N],
    len: usize,
) -> B::V {
    if len % 16 >= B::TAIL_VEC_MIN && len >= 16 {
        let off = len - 16;
        let d = if COPY {
            B::zero()
        } else {
            B::load(dst.add(off))
        };
        fold::<B, N>(d, s, k, off)
    } else {
        B::zero()
    }
}

/// Finishes bytes `i..len` for a 16-byte backend: whole vectors, then either
/// the overlapping vector prepared by [`pre128`] or a byte loop.
///
/// # Safety
/// As [`kern`], with `B::WIDTH == 16`, `i % 16 == 0` and `pre` from
/// [`pre128`] for the same arguments.
#[inline(always)]
pub(crate) unsafe fn tail128<B: Backend, const N: usize, const COPY: bool>(
    dst: *mut u8,
    s: &[*const u8; N],
    k: &[B::K; N],
    c: &[u8; N],
    mut i: usize,
    len: usize,
    pre: B::V,
) {
    while i + 16 <= len {
        let d = if COPY { B::zero() } else { B::load(dst.add(i)) };
        B::store(dst.add(i), fold::<B, N>(d, s, k, i));
        i += 16;
    }
    // `i` is a multiple of 16, so this is `len % 16`, as in `pre128`.
    let r = len - i;
    if r == 0 {
        return;
    }
    if r >= B::TAIL_VEC_MIN && len >= 16 {
        B::store(dst.add(len - 16), pre);
        return;
    }
    // Byte loop: every source's product is folded into one write per byte.
    // Each source byte is read before the store to the same index, which
    // keeps the in-place form correct.
    let mut t = [nib(0); N];
    let mut j = 0;
    while j < N {
        t[j] = nib(c[j]);
        j += 1;
    }
    while i < len {
        let mut acc = if COPY { 0 } else { *dst.add(i) };
        let mut j = 0;
        while j < N {
            let v = *s[j].add(i);
            acc ^= t[j][(v & 0x0F) as usize] ^ t[j][16 + (v >> 4) as usize];
            j += 1;
        }
        *dst.add(i) = acc;
        i += 1;
    }
}

/// A level's out-of-line kernels, as used by the window driver.
pub(crate) trait KernelSet {
    /// Sources fused per pass over `dst`.
    const BATCH: usize;
    /// Whether runs of full-length sources skip the staging driver
    /// ([`direct_runs`]).
    const DIRECT: bool = false;
    /// The `N`-source kernel.
    ///
    /// # Safety
    /// See [`kern`]; the CPU must support this level.
    unsafe fn k<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    );
    /// [`Self::k`] expanded in place. Only for callers that are themselves
    /// compiled for this level (the window entry points), where it saves the
    /// call and the register saves of the hot full-batch pass.
    ///
    /// # Safety
    /// As [`Self::k`].
    unsafe fn k_inline<const N: usize, const COPY: bool>(
        dst: *mut u8,
        s: [*const u8; N],
        c: [u8; N],
        len: usize,
    );
}

/// Largest [`KernelSet::BATCH`]: eight with GFNI, four with table kernels
/// (the window driver's staging arrays are sized by it, so targets without
/// GFNI keep them small).
#[cfg(any(
    test,
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    )
))]
pub(crate) const MAX_BATCH: usize = 8;
#[cfg(not(any(
    test,
    all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    )
)))]
const MAX_BATCH: usize = 4;

/// Runs the `cnt`-way kernel over the first `cnt` batch entries, all advanced
/// by `off`.
///
/// # Safety
/// `1 <= cnt <= S::BATCH`, and entries `..cnt` satisfy [`kern`]'s contract for
/// `len` bytes starting at `off`.
#[inline(always)]
unsafe fn flush<S: KernelSet, const COPY: bool>(
    dst: *mut u8,
    bs: &[*const u8; MAX_BATCH],
    bc: &[u8; MAX_BATCH],
    cnt: usize,
    off: usize,
    len: usize,
) {
    /// # Safety
    /// As the enclosing function, with `N` sources.
    #[inline(always)]
    unsafe fn go<S: KernelSet, const N: usize, const COPY: bool>(
        dst: *mut u8,
        bs: &[*const u8; MAX_BATCH],
        bc: &[u8; MAX_BATCH],
        off: usize,
        len: usize,
    ) {
        let mut s = [core::ptr::null::<u8>(); N];
        let mut c = [0u8; N];
        let mut j = 0;
        while j < N {
            s[j] = bs[j].add(off);
            c[j] = bc[j];
            j += 1;
        }
        S::k::<N, COPY>(dst.add(off), s, c, len)
    }
    match cnt {
        1 => go::<S, 1, COPY>(dst, bs, bc, off, len),
        2 => go::<S, 2, COPY>(dst, bs, bc, off, len),
        3 if S::BATCH >= 3 => go::<S, 3, COPY>(dst, bs, bc, off, len),
        4 if S::BATCH >= 4 => go::<S, 4, COPY>(dst, bs, bc, off, len),
        5 if S::BATCH >= 8 => go::<S, 5, COPY>(dst, bs, bc, off, len),
        6 if S::BATCH >= 8 => go::<S, 6, COPY>(dst, bs, bc, off, len),
        7 if S::BATCH >= 8 => go::<S, 7, COPY>(dst, bs, bc, off, len),
        8 if S::BATCH >= 8 => go::<S, 8, COPY>(dst, bs, bc, off, len),
        _ => debug_assert!(false, "batch of {cnt} exceeds BATCH"),
    }
}

/// Runs a full batch (`S::BATCH` sources) over `dst[..len]` with the kernel
/// expanded in place.
///
/// # Safety
/// As [`flush`] with `cnt == S::BATCH`, called from code compiled for `S`'s level.
#[inline(always)]
unsafe fn flush_full<S: KernelSet, const COPY: bool>(
    dst: *mut u8,
    bs: &[*const u8; MAX_BATCH],
    bc: &[u8; MAX_BATCH],
    len: usize,
) {
    /// # Safety
    /// As the enclosing function, with `N` sources.
    #[inline(always)]
    unsafe fn go<S: KernelSet, const N: usize, const COPY: bool>(
        dst: *mut u8,
        bs: &[*const u8; MAX_BATCH],
        bc: &[u8; MAX_BATCH],
        len: usize,
    ) {
        let mut s = [core::ptr::null::<u8>(); N];
        let mut c = [0u8; N];
        let mut j = 0;
        while j < N {
            s[j] = bs[j];
            c[j] = bc[j];
            j += 1;
        }
        S::k_inline::<N, COPY>(dst, s, c, len)
    }
    match S::BATCH {
        2 => go::<S, 2, COPY>(dst, bs, bc, len),
        4 => go::<S, 4, COPY>(dst, bs, bc, len),
        _ => go::<S, 8, COPY>(dst, bs, bc, len),
    }
}

/// Applies a batch of sources shorter than the destination, sorted longest
/// first, as a staircase: bytes `bl[m]..bl[m - 1]` are covered by sources
/// `0..m` in one `m`-way pass.
///
/// # Safety
/// `1 <= cnt <= S::BATCH`; entries `..cnt` are valid for `bl[..cnt]` bytes,
/// sorted by descending length; `dst` is valid for `bl[0]` bytes and already
/// initialised.
#[inline(always)]
unsafe fn stairs<S: KernelSet>(
    dst: *mut u8,
    bl: &[usize; MAX_BATCH],
    bs: &[*const u8; MAX_BATCH],
    bc: &[u8; MAX_BATCH],
    cnt: usize,
) {
    let mut from = 0usize;
    let mut m = cnt;
    while m > 0 {
        let to = bl[m - 1];
        if to > from {
            // SAFETY: sources `0..m` are at least `to` bytes long.
            flush::<S, false>(dst, bs, bc, m, from, to - from);
            from = to;
        }
        m -= 1;
    }
}

/// Window driver: `dst (= | ^=) sum_k coeffs[k] * srcs[k]`, every source
/// truncated to `dst.len()` and, for the `=` form, zero-extended to it.
///
/// One scan over the window. Sources that cover all of `dst` (the usual case:
/// equal-size fragments) are fused `BATCH` at a time over the whole of `dst`.
/// Shorter ones collect in a second batch that is applied as a staircase,
/// longest first, so every byte range is still covered by one multi-source
/// pass instead of per-source fix-ups.
///
/// # Safety
/// The CPU must support `S`'s instruction set.
#[inline(always)]
pub(crate) unsafe fn window<S: KernelSet, const COPY: bool>(
    dst: &mut [u8],
    srcs: &[&[u8]],
    coeffs: &[u8],
) {
    if !S::DIRECT {
        return window_from::<S, COPY>(dst, srcs, coeffs, false);
    }
    let done = direct_runs::<S, COPY>(dst, srcs, coeffs);
    if COPY && done == 0 {
        window_from::<S, true>(dst, srcs, coeffs, false)
    } else if done < srcs.len().min(coeffs.len()) {
        // SAFETY: with `done > 0` every byte of `dst` has been written.
        window_from::<S, false>(dst, &srcs[done..], &coeffs[done..], false)
    }
}

/// Applies the leading full-length sources of a window in passes of
/// [`KernelSet::BATCH`], reading pointers and coefficients straight from the
/// slices, and returns how many sources that covered (zero: nothing written).
/// What is left, shorter sources included, is for [`window_from`].
///
/// # Safety
/// As [`window`].
#[inline(always)]
unsafe fn direct_runs<S: KernelSet, const COPY: bool>(
    dst: &mut [u8],
    srcs: &[&[u8]],
    coeffs: &[u8],
) -> usize {
    /// One `N`-way pass over `srcs[at..at + N]` if all of them cover `dst`.
    ///
    /// # Safety
    /// As [`window`].
    #[inline(always)]
    unsafe fn pass<S: KernelSet, const N: usize, const COPY: bool>(
        dst: &mut [u8],
        srcs: &[&[u8]],
        coeffs: &[u8],
        at: usize,
    ) -> bool {
        let len = dst.len();
        let (Some(w), Some(cw)) = (srcs.get(at..at + N), coeffs.get(at..at + N)) else {
            return false;
        };
        let mut s = [core::ptr::null::<u8>(); N];
        let mut c = [0u8; N];
        let mut full = true;
        let mut j = 0;
        while j < N {
            full &= w[j].len() >= len;
            s[j] = w[j].as_ptr();
            c[j] = cw[j];
            j += 1;
        }
        if !full {
            return false;
        }
        // SAFETY: `N` sources of at least `len` bytes, none overlapping `dst`
        // (`&` versus `&mut`).
        if COPY && at == 0 {
            S::k_inline::<N, true>(dst.as_mut_ptr(), s, c, len);
        } else {
            S::k_inline::<N, false>(dst.as_mut_ptr(), s, c, len);
        }
        true
    }
    if dst.is_empty() {
        return 0;
    }
    let mut at = 0;
    if S::BATCH == 8 {
        while pass::<S, 8, COPY>(dst, srcs, coeffs, at) {
            at += 8;
        }
    } else if S::BATCH == 4 {
        while pass::<S, 4, COPY>(dst, srcs, coeffs, at) {
            at += 4;
        }
    }
    at
}

/// [`window`], optionally leaving out the full-length sources: with
/// `full_done` the caller has already applied every source that covers all of
/// `dst` (so `dst` is initialised and `COPY` must be `false`).
///
/// # Safety
/// As [`window`].
#[inline(always)]
pub(crate) unsafe fn window_from<S: KernelSet, const COPY: bool>(
    dst: &mut [u8],
    srcs: &[&[u8]],
    coeffs: &[u8],
    full_done: bool,
) {
    debug_assert!(!(COPY && full_done));
    let len = dst.len();
    if len == 0 {
        return;
    }
    // Everything below goes through this one pointer.
    let dp = dst.as_mut_ptr();
    let batch = S::BATCH;
    // Full-length batch.
    let mut bs = [core::ptr::null::<u8>(); MAX_BATCH];
    let mut bc = [0u8; MAX_BATCH];
    let mut cnt = 0usize;
    // Short batch, kept sorted by descending length.
    let mut sl = [0usize; MAX_BATCH];
    let mut ss = [core::ptr::null::<u8>(); MAX_BATCH];
    let mut sc = [0u8; MAX_BATCH];
    let mut scnt = 0usize;
    // `dst` still has to be initialised (write-only form, nothing written yet).
    let mut init = COPY;

    for (s, &c) in srcs.iter().zip(coeffs) {
        let l = s.len();
        if l >= len {
            if full_done {
                continue;
            }
            bs[cnt] = s.as_ptr();
            bc[cnt] = c;
            cnt += 1;
            if cnt == batch {
                // SAFETY: `cnt` sources of at least `len` bytes; `dst` is `len` bytes.
                if init {
                    flush_full::<S, true>(dp, &bs, &bc, len);
                    init = false;
                } else {
                    flush_full::<S, false>(dp, &bs, &bc, len);
                }
                cnt = 0;
            }
        } else if l != 0 {
            let mut j = scnt;
            while j > 0 && sl[j - 1] < l {
                sl[j] = sl[j - 1];
                ss[j] = ss[j - 1];
                sc[j] = sc[j - 1];
                j -= 1;
            }
            sl[j] = l;
            ss[j] = s.as_ptr();
            sc[j] = c;
            scnt += 1;
            if scnt == batch {
                if init {
                    // The staircase accumulates, so `dst` needs its first
                    // value now: the pending full-length sources, or zero.
                    if cnt > 0 {
                        flush::<S, true>(dp, &bs, &bc, cnt, 0, len);
                        cnt = 0;
                    } else {
                        core::ptr::write_bytes(dp, 0, len);
                    }
                    init = false;
                }
                // SAFETY: `scnt` sorted sources, each shorter than `len`.
                stairs::<S>(dp, &sl, &ss, &sc, scnt);
                scnt = 0;
            }
        }
    }
    if cnt > 0 {
        if init {
            flush::<S, true>(dp, &bs, &bc, cnt, 0, len);
            init = false;
        } else {
            flush::<S, false>(dp, &bs, &bc, cnt, 0, len);
        }
    }
    if init {
        // Write-only form with no full-length source.
        core::ptr::write_bytes(dp, 0, len);
    }
    if scnt > 0 {
        stairs::<S>(dp, &sl, &ss, &sc, scnt);
    }
}

/// `dst[..len] ^= src[..len]`, four vectors per iteration.
///
/// The last vector ends where the slices end. It is computed before anything is
/// stored and written last, so the bytes it shares with the loops get the same
/// value twice, and no loop over single bytes is needed.
///
/// # Safety
/// `dst` valid for reads and writes and `src` for reads of `len` bytes, not
/// overlapping; the CPU must support `B`'s instruction set.
#[inline(always)]
pub(crate) unsafe fn xor_kern<B: Backend>(dst: *mut u8, src: *const u8, len: usize) {
    let w = B::WIDTH;
    if len < w {
        return xor_short(dst, src, len);
    }
    // Every use below keeps `at + w <= len`.
    let sum = |at: usize| B::xor(B::load(dst.add(at)), B::load(src.add(at)));
    let last = len - w;
    let end = sum(last);
    let mut i = 0usize;
    while i + 4 * w <= len {
        let mut u = 0;
        while u < 4 {
            B::store(dst.add(i + u * w), sum(i + u * w));
            u += 1;
        }
        i += 4 * w;
    }
    while i < last {
        B::store(dst.add(i), sum(i));
        i += w;
    }
    B::store(dst.add(last), end);
}

/// [`xor_kern`] for few bytes, without the instructions of any level: 16 bytes
/// at a time, or two overlapping words where there are fewer.
///
/// # Safety
/// As [`xor_kern`], on any CPU.
#[inline(always)]
pub(crate) unsafe fn xor_short(dst: *mut u8, src: *const u8, len: usize) {
    /// The sum of the `T` at `at` in both slices.
    macro_rules! sum {
        ($t:ty, $at:expr) => {
            (dst.add($at) as *const $t).read_unaligned()
                ^ (src.add($at) as *const $t).read_unaligned()
        };
    }
    /// The first and the last `T` of the slices, which cover all of them.
    macro_rules! ends {
        ($t:ty) => {{
            let last = len - size_of::<$t>();
            let (a, b) = (sum!($t, 0), sum!($t, last));
            (dst as *mut $t).write_unaligned(a);
            (dst.add(last) as *mut $t).write_unaligned(b);
        }};
    }
    if len >= 16 {
        let last = len - 16;
        let end = sum!(u128, last);
        let mut i = 0;
        while i < last {
            (dst.add(i) as *mut u128).write_unaligned(sum!(u128, i));
            i += 16;
        }
        (dst.add(last) as *mut u128).write_unaligned(end);
    } else if len >= 8 {
        ends!(u64)
    } else if len >= 4 {
        ends!(u32)
    } else if len >= 2 {
        ends!(u16)
    } else if len == 1 {
        *dst ^= *src;
    }
}

/// `acc ^= sum c * prefix` over `terms`, with the accumulator held in a
/// register across the whole window.
///
/// # Safety
/// `B::WIDTH == 16` and the CPU must support `B`'s instruction set.
#[inline(always)]
pub(crate) unsafe fn prefix_sum<B: Backend, I: Iterator<Item = (u8, [u8; 16])>>(
    acc: &mut [u8; 16],
    terms: I,
) {
    let mut a = B::load(acc.as_ptr());
    for (c, p) in terms {
        a = B::xor(a, B::mul(B::konst(c), B::load(p.as_ptr())));
    }
    B::store(acc.as_mut_ptr(), a);
}

/// `N` sources over the whole of `dst` with no staging: one `N`-way pass where
/// the level fuses that many sources, otherwise full batches and a remainder
/// (which only GFNI's five to eight sources on table levels, and 32-bit x86,
/// ever need).
///
/// # Safety
/// As [`kern`], for `1 <= N <= 8`.
#[inline(always)]
pub(crate) unsafe fn kn<S: KernelSet, const N: usize, const COPY: bool>(
    dst: *mut u8,
    s: [*const u8; N],
    c: [u8; N],
    len: usize,
) {
    if N <= S::BATCH {
        return S::k::<N, COPY>(dst, s, c, len);
    }
    /// Sources `at..at + M` of the window.
    ///
    /// # Safety
    /// As [`kn`], with `at + M <= N`.
    #[inline(always)]
    unsafe fn part<S: KernelSet, const N: usize, const M: usize, const COPY: bool>(
        dst: *mut u8,
        s: &[*const u8; N],
        c: &[u8; N],
        at: usize,
        copy: bool,
        len: usize,
    ) {
        let mut ps = [core::ptr::null::<u8>(); M];
        let mut pc = [0u8; M];
        let mut j = 0;
        while j < M {
            ps[j] = s[at + j];
            pc[j] = c[at + j];
            j += 1;
        }
        if copy {
            S::k::<M, true>(dst, ps, pc, len)
        } else {
            S::k::<M, false>(dst, ps, pc, len)
        }
    }
    let mut at = 0;
    while at < N {
        let copy = COPY && at == 0;
        match (N - at).min(S::BATCH) {
            1 => part::<S, N, 1, COPY>(dst, &s, &c, at, copy, len),
            2 => part::<S, N, 2, COPY>(dst, &s, &c, at, copy, len),
            3 => part::<S, N, 3, COPY>(dst, &s, &c, at, copy, len),
            _ => part::<S, N, 4, COPY>(dst, &s, &c, at, copy, len),
        }
        at += S::BATCH.min(4);
    }
}

/// Stamps out one vector level: `#[target_feature]` entry points around the
/// generic kernels for payload backend `$B` and 16-byte prefix backend `$P`.
#[allow(unused_macros)]
macro_rules! vector_level {
    ($name:ident, $feat:literal, $B:ty, $P:ty $(, direct $direct:expr)?) => {
        pub(crate) mod $name {
            use super::*;

            pub(crate) struct Ks;
            impl KernelSet for Ks {
                const BATCH: usize = <$B as Backend>::BATCH;
                $(const DIRECT: bool = $direct;)?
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
                    kern::<$B, N, COPY>(dst, s, c, len)
                }
            }

            /// # Safety
            /// See [`kern`]; the CPU must support this level.
            #[target_feature(enable = $feat)]
            pub(crate) unsafe fn k<const N: usize, const COPY: bool>(
                dst: *mut u8,
                s: [*const u8; N],
                c: [u8; N],
                len: usize,
            ) {
                kern::<$B, N, COPY>(dst, s, c, len)
            }
            /// A whole window of `N` full-length sources (see [`kn`]).
            ///
            /// # Safety
            /// See [`kn`]; the CPU must support this level.
            #[target_feature(enable = $feat)]
            pub(crate) unsafe fn small<const N: usize, const COPY: bool>(
                dst: *mut u8,
                s: [*const u8; N],
                c: [u8; N],
                len: usize,
            ) {
                kn::<Ks, N, COPY>(dst, s, c, len)
            }
            /// # Safety
            /// See [`xor_kern`]; the CPU must support this level.
            #[target_feature(enable = $feat)]
            pub(crate) unsafe fn xor(dst: *mut u8, src: *const u8, len: usize) {
                xor_kern::<$B>(dst, src, len)
            }
            /// # Safety
            /// The CPU must support this level.
            #[target_feature(enable = $feat)]
            pub(crate) unsafe fn win_add(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
                window::<Ks, false>(dst, srcs, coeffs)
            }
            /// # Safety
            /// The CPU must support this level.
            #[target_feature(enable = $feat)]
            pub(crate) unsafe fn win_copy(dst: &mut [u8], srcs: &[&[u8]], coeffs: &[u8]) {
                window::<Ks, true>(dst, srcs, coeffs)
            }
            /// # Safety
            /// The CPU must support this level.
            #[target_feature(enable = $feat)]
            pub(crate) unsafe fn prefix<I: Iterator<Item = (u8, [u8; 16])>>(
                acc: &mut [u8; 16],
                terms: I,
            ) {
                prefix_sum::<$P, I>(acc, terms)
            }
        }
    };
}
pub(crate) use vector_level;
