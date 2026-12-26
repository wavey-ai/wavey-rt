//! The state as four rows of four words, each row in 128 bits: a round is G on all four
//! columns, the rows turned against each other so that the diagonals are columns, G once
//! more, and the rows turned back. A wider register has the same row of several states.
//!
//! The idea is old (it is how the SSE2 code of BLAKE and BLAKE2 works), and so is the one to
//! leave the second row where it is, on which the most depends, and to turn the other three.
//! How the words of the message are brought into the order of the next round follows
//! `rust_sse41.rs` of the crate `blake3`, with one instruction less.

use super::clear::{after_xmm, after_ymm, after_zmm};
use super::{last_row, load, quarters, rotations, Tail};
use crate::kernels::{Flags, Lanes};
use crate::portable::IV;
use crate::{Cv, BLOCK_LEN};
use core::arch::x86_64::*;
use core::mem::MaybeUninit;

/// Which word each of the four becomes, for the shuffles.
const fn order(a: i32, b: i32, c: i32, d: i32) -> i32 {
    a | b << 2 | c << 4 | d << 6
}

/// The compression of one state in each 128 bits of `$V`.
///
/// `$ror`, given a vector, the masks of [`rotations`] and the numbers of bits to the right
/// and to the left, rotates every word. The rest are the instructions of the width.
macro_rules! rows {
    ($name:ident, $feature:literal, $V:ident, $ror:ident, $each:ident,
     $add:ident $xor:ident $shuffle:ident $pick:ident $low32:ident $high32:ident $low64:ident
     $blend:ident $second_and_fourth:literal $fourth:literal) => {
        mod $name {
            use super::*;

            type V = $V;

            /// The first half of G in all columns, with rotations by 16 and 12, or the
            /// second, with 8 and 7.
            #[inline]
            #[target_feature(enable = $feature)]
            fn half<const D: i32, const DL: i32, const B: i32, const BL: i32>(
                s: &mut [V; 4],
                m: V,
                by: &[V; 2],
            ) {
                s[0] = $add($add(s[0], m), s[1]);
                s[3] = $ror::<D, DL>($xor(s[3], s[0]), by);
                s[2] = $add(s[2], s[3]);
                s[1] = $ror::<B, BL>($xor(s[1], s[2]), by);
            }

            /// `N` states next to each other: the processor does nothing for most of the
            /// time if there is only one.
            #[inline]
            #[target_feature(enable = $feature)]
            fn round<const N: usize>(s: &mut [[V; 4]; N], m: &[[V; 4]; N], by: &[V; 2]) {
                each!(N, i, half::<16, 16, 12, 20>(&mut s[i], m[i][0], by));
                each!(N, i, half::<8, 24, 7, 25>(&mut s[i], m[i][1], by));
                each!(N, i, {
                    s[i][0] = $shuffle::<{ order(3, 0, 1, 2) }>(s[i][0]);
                    s[i][3] = $shuffle::<{ order(2, 3, 0, 1) }>(s[i][3]);
                    s[i][2] = $shuffle::<{ order(1, 2, 3, 0) }>(s[i][2]);
                });
                each!(N, i, half::<16, 16, 12, 20>(&mut s[i], m[i][2], by));
                each!(N, i, half::<8, 24, 7, 25>(&mut s[i], m[i][3], by));
                each!(N, i, {
                    s[i][0] = $shuffle::<{ order(1, 2, 3, 0) }>(s[i][0]);
                    s[i][3] = $shuffle::<{ order(2, 3, 0, 1) }>(s[i][3]);
                    s[i][2] = $shuffle::<{ order(3, 0, 1, 2) }>(s[i][2]);
                });
            }

            /// The message in the order of the first round: the words of the first half of G
            /// in the columns, of the second half, and the same for the diagonals. Those
            /// are turned by one, as the second row stays.
            #[inline]
            #[target_feature(enable = $feature)]
            fn first(w: [V; 4]) -> [V; 4] {
                [
                    $pick::<{ order(0, 2, 0, 2) }>(w[0], w[1]),
                    $pick::<{ order(1, 3, 1, 3) }>(w[0], w[1]),
                    $shuffle::<{ order(3, 0, 1, 2) }>($pick::<{ order(0, 2, 0, 2) }>(w[2], w[3])),
                    $shuffle::<{ order(3, 0, 1, 2) }>($pick::<{ order(1, 3, 1, 3) }>(w[2], w[3])),
                ]
            }

            /// From the order of one round to that of the next.
            #[inline]
            #[target_feature(enable = $feature)]
            fn next(m: [V; 4]) -> [V; 4] {
                let a = $pick::<{ order(2, 1, 1, 3) }>(m[0], m[1]);
                let b = $pick::<{ order(2, 2, 3, 3) }>(m[2], m[3]);
                let c = $low64(m[3], m[1]);
                let d = $low32(m[2], $high32(m[1], m[3]));
                let turned = $shuffle::<{ order(3, 3, 0, 0) }>(m[0]);
                [
                    $shuffle::<{ order(1, 2, 3, 0) }>(a),
                    $blend::<$second_and_fourth>(turned, b),
                    $shuffle::<{ order(0, 2, 3, 1) }>($blend::<$fourth>(c, m[2])),
                    $shuffle::<{ order(2, 3, 1, 0) }>(d),
                ]
            }

            /// Compresses a block into each of the `N` sets of chaining values. `m` is the
            /// blocks, `last` the last rows of the states. Returns the states, for the
            /// other half of an output.
            ///
            /// `CALLER` is another one for each place where it is called. A function that is
            /// called from one place only is always made a part of that, and this one has to
            /// be: a call would take the registers away. (`inline(always)` cannot be said of
            /// a function that needs instructions which not every processor has.)
            #[inline]
            #[target_feature(enable = $feature)]
            pub(super) fn compress<const N: usize, const CALLER: usize>(
                h: [&mut [V; 2]; N],
                m: [[V; 4]; N],
                last: [V; N],
                by: &[V; 2],
            ) -> [[V; 4]; N] {
                let iv = $each(_mm_setr_epi32(
                    IV[0] as i32,
                    IV[1] as i32,
                    IV[2] as i32,
                    IV[3] as i32,
                ));
                let mut s = [[iv; 4]; N];
                let mut m = m;
                each!(N, i, {
                    s[i] = [h[i][0], h[i][1], iv, last[i]];
                    m[i] = first(m[i]);
                });
                round(&mut s, &m, by);
                // Not as a loop: the compiler would then add the words of the message to
                // the second row, and that sum to the first, one after the other.
                each!(N, i, m[i] = next(m[i]));
                round(&mut s, &m, by);
                each!(N, i, m[i] = next(m[i]));
                round(&mut s, &m, by);
                each!(N, i, m[i] = next(m[i]));
                round(&mut s, &m, by);
                each!(N, i, m[i] = next(m[i]));
                round(&mut s, &m, by);
                each!(N, i, m[i] = next(m[i]));
                round(&mut s, &m, by);
                each!(N, i, m[i] = next(m[i]));
                round(&mut s, &m, by);
                each!(
                    N,
                    i,
                    *h[i] = [$xor(s[i][0], s[i][2]), $xor(s[i][1], s[i][3])]
                );
                s
            }
        }
    };
}

/// `$do` for `$i` 0 and, if `$n` is two, 1.
macro_rules! each {
    ($n:ident, $i:ident, $do:expr) => {{
        const { assert!($n == 1 || $n == 2) };
        {
            let $i = 0;
            $do;
        }
        if $n == 2 {
            let $i = 1;
            $do;
        }
    }};
}

macro_rules! rotate {
    ($name:ident, $feature:literal, $V:ident, $bytes:ident $or:ident $right:ident $left:ident) => {
        /// Bytes are moved, and anything else is two shifts.
        #[inline]
        #[target_feature(enable = $feature)]
        pub(super) fn $name<const R: i32, const L: i32>(x: $V, by: &[$V; 2]) -> $V {
            const { assert!(R + L == 32) };
            match R {
                16 => $bytes(x, by[0]),
                8 => $bytes(x, by[1]),
                _ => $or($right::<R>(x), $left::<L>(x)),
            }
        }
    };
}
rotate!(ror_xmm, "sse4.1", __m128i, _mm_shuffle_epi8 _mm_or_si128 _mm_srli_epi32 _mm_slli_epi32);
rotate!(ror_ymm, "avx2", __m256i,
    _mm256_shuffle_epi8 _mm256_or_si256 _mm256_srli_epi32 _mm256_slli_epi32);

/// The rotation of AVX-512.
#[inline]
#[target_feature(enable = "avx512f,avx512vl")]
fn vprord_xmm<const R: i32, const L: i32>(x: __m128i, _: &[__m128i; 2]) -> __m128i {
    _mm_ror_epi32::<R>(x)
}
#[inline]
#[target_feature(enable = "avx512f,avx512vl")]
fn vprord_ymm<const R: i32, const L: i32>(x: __m256i, _: &[__m256i; 2]) -> __m256i {
    _mm256_ror_epi32::<R>(x)
}
#[inline]
#[target_feature(enable = "avx512f")]
pub(super) fn vprord_zmm<const R: i32, const L: i32>(x: __m512i, _: &[__m512i; 2]) -> __m512i {
    _mm512_ror_epi32::<R>(x)
}

macro_rules! pick {
    ($name:ident, $feature:literal, $V:ident, $shuffle:ident $to:ident $from:ident) => {
        /// Two words of `a` and two of `b`.
        #[inline]
        #[target_feature(enable = $feature)]
        fn $name<const I: i32>(a: $V, b: $V) -> $V {
            $from($shuffle::<I>($to(a), $to(b)))
        }
    };
}
pick!(pick_xmm, "sse2", __m128i, _mm_shuffle_ps _mm_castsi128_ps _mm_castps_si128);
pick!(pick_ymm, "avx2", __m256i, _mm256_shuffle_ps _mm256_castsi256_ps _mm256_castps_si256);
pick!(pick_zmm, "avx512f", __m512i, _mm512_shuffle_ps _mm512_castsi512_ps _mm512_castps_si512);

#[inline]
#[target_feature(enable = "avx512f")]
fn shuffle_zmm<const I: i32>(x: __m512i) -> __m512i {
    pick_zmm::<I>(x, x)
}
/// Bit `i` of `I` says whether word `i` of each four comes from `b`.
#[inline]
#[target_feature(enable = "avx512f")]
fn blend_zmm<const I: i32>(a: __m512i, b: __m512i) -> __m512i {
    _mm512_mask_blend_epi32(0x1111 * I as u16, a, b)
}

#[inline]
#[target_feature(enable = "sse2")]
fn same(x: __m128i) -> __m128i {
    x
}
#[inline]
#[target_feature(enable = "avx2")]
fn each_ymm(x: __m128i) -> __m256i {
    _mm256_broadcastsi128_si256(x)
}
#[inline]
#[target_feature(enable = "avx512f")]
fn each_zmm(x: __m128i) -> __m512i {
    _mm512_broadcast_i32x4(x)
}

rows!(sse41, "sse4.1", __m128i, ror_xmm, same,
    _mm_add_epi32 _mm_xor_si128 _mm_shuffle_epi32 pick_xmm _mm_unpacklo_epi32 _mm_unpackhi_epi32
    _mm_unpacklo_epi64 _mm_blend_epi16 0b1100_1100 0b1100_0000);
rows!(avx512_xmm, "avx512f,avx512vl", __m128i, vprord_xmm, same,
    _mm_add_epi32 _mm_xor_si128 _mm_shuffle_epi32 pick_xmm _mm_unpacklo_epi32 _mm_unpackhi_epi32
    _mm_unpacklo_epi64 _mm_blend_epi16 0b1100_1100 0b1100_0000);
rows!(avx2, "avx2", __m256i, ror_ymm, each_ymm,
    _mm256_add_epi32 _mm256_xor_si256 _mm256_shuffle_epi32 pick_ymm _mm256_unpacklo_epi32
    _mm256_unpackhi_epi32 _mm256_unpacklo_epi64 _mm256_blend_epi32 0b1010_1010 0b1000_1000);
rows!(avx512_zmm, "avx512f", __m512i, vprord_zmm, each_zmm,
    _mm512_add_epi32 _mm512_xor_si512 shuffle_zmm pick_zmm _mm512_unpacklo_epi32
    _mm512_unpackhi_epi32 _mm512_unpacklo_epi64 blend_zmm 0b1010 0b1000);

/// A chain of blocks.
macro_rules! chain {
    ($name:ident, $feature:literal, $rows:ident, $clear:ident) => {
        /// See [`crate::kernels::Kernel::chain`].
        ///
        /// # Safety
        ///
        /// As there, and the processor has the instructions of the kernel.
        #[inline(never)]
        #[target_feature(enable = $feature)]
        pub(in crate::kernels) unsafe fn $name(
            cv: &Cv,
            mut input: &[u8],
            counter: u64,
            flags: Flags,
            out: *mut u8,
        ) {
            let mut tail = Tail(MaybeUninit::uninit());
            let tail = tail.of(input);
            let by = rotations();
            let before = quarters::<2>(cv).each_ref().map(|part| load(part));
            let mut h = before;
            let mut flag = flags.every() | flags.first();
            loop {
                let whole = input.first_chunk::<BLOCK_LEN>();
                let rest = input.get(BLOCK_LEN..).unwrap_or(&[]);
                let block = quarters::<4>(whole.unwrap_or(tail));
                let m = block.each_ref().map(|part| load(part));
                if rest.is_empty() {
                    flag |= flags.last();
                }
                let last = last_row(counter, input.len().min(BLOCK_LEN) as u32, flag);
                let [s] = $rows::compress::<1, 0>([&mut h], [m], [last], &by);
                if rest.is_empty() {
                    if flags.wide() {
                        // SAFETY: the caller says that there is room for 64 bytes, and
                        // that this is the only block.
                        unsafe {
                            _mm_storeu_si128(out.add(32).cast(), _mm_xor_si128(s[2], before[0]));
                            _mm_storeu_si128(out.add(48).cast(), _mm_xor_si128(s[3], before[1]));
                        }
                    }
                    break;
                }
                input = rest;
                flag = flags.every();
            }
            // SAFETY: the caller says that there is room for 32 bytes.
            unsafe {
                _mm_storeu_si128(out.cast(), h[0]);
                _mm_storeu_si128(out.add(16).cast(), h[1]);
            }
            $clear();
        }
    };
}
chain!(chain_sse41, "sse4.1", sse41, after_xmm);
chain!(chain_avx512, "avx512f,avx512vl", avx512_xmm, after_zmm);

/// `half` of [`rows!`], for the two blocks below.
macro_rules! half_g {
    ($ror:ident $by:ident, $a:ident $b:ident $c:ident $d:ident, $m:expr,
     $right:literal $left:literal, $then_right:literal $then_left:literal) => {
        $a = _mm256_add_epi32(_mm256_add_epi32($a, $m), $b);
        $d = $ror::<$right, $left>(_mm256_xor_si256($d, $a), &$by);
        $c = _mm256_add_epi32($c, $d);
        $b = $ror::<$then_right, $then_left>(_mm256_xor_si256($b, $c), &$by);
    };
}

/// Two whole blocks that have nothing to do with each other: what `compress` of [`rows!`]
/// does, in one function. In a build for size that one calls others, each with the state on the
/// stack, and then 1024 bytes would not be enough to overwrite, in any build.
macro_rules! two_blocks {
    ($name:ident, $feature:literal, $ror:ident, $clear:ident) => {
        /// See [`crate::kernels::Kernel::two_blocks`].
        ///
        /// # Safety
        ///
        /// The processor has the instructions of the kernel.
        #[inline(never)]
        #[target_feature(enable = $feature)]
        pub(in crate::kernels) unsafe fn $name(
            key: &Cv,
            blocks: [&[u8; BLOCK_LEN]; 2],
            flags: Flags,
            [first, second]: [&mut Cv; 2],
        ) {
            let [by_16, by_8] = rotations();
            let by = [each_ymm(by_16), each_ymm(by_8)];
            let [upper, lower] = quarters::<2>(key);
            let (mut a, mut b) = (each_ymm(load(upper)), each_ymm(load(lower)));
            let mut c = each_ymm(_mm_setr_epi32(
                IV[0] as i32,
                IV[1] as i32,
                IV[2] as i32,
                IV[3] as i32,
            ));
            let flag = flags.every() | flags.first() | flags.last();
            let mut d = each_ymm(last_row(0, BLOCK_LEN as u32, flag));

            // As `first` there.
            let [w0, w1, w2, w3] = quarters_ymm(blocks);
            let mut m0 = pick_ymm::<{ order(0, 2, 0, 2) }>(w0, w1);
            let mut m1 = pick_ymm::<{ order(1, 3, 1, 3) }>(w0, w1);
            let mut m2 = _mm256_shuffle_epi32::<{ order(3, 0, 1, 2) }>(pick_ymm::<
                { order(0, 2, 0, 2) },
            >(w2, w3));
            let mut m3 = _mm256_shuffle_epi32::<{ order(3, 0, 1, 2) }>(pick_ymm::<
                { order(1, 3, 1, 3) },
            >(w2, w3));
            macro_rules! round {
                                        () => {
                                            half_g!($ror by, a b c d, m0, 16 16, 12 20);
                                            half_g!($ror by, a b c d, m1, 8 24, 7 25);
                                            a = _mm256_shuffle_epi32::<{ order(3, 0, 1, 2) }>(a);
                                            d = _mm256_shuffle_epi32::<{ order(2, 3, 0, 1) }>(d);
                                            c = _mm256_shuffle_epi32::<{ order(1, 2, 3, 0) }>(c);
                                            half_g!($ror by, a b c d, m2, 16 16, 12 20);
                                            half_g!($ror by, a b c d, m3, 8 24, 7 25);
                                            a = _mm256_shuffle_epi32::<{ order(1, 2, 3, 0) }>(a);
                                            d = _mm256_shuffle_epi32::<{ order(2, 3, 0, 1) }>(d);
                                            c = _mm256_shuffle_epi32::<{ order(3, 0, 1, 2) }>(c);
                                        };
                                    }
            // As `next`, and then a round.
            macro_rules! another {
                () => {
                    let x = pick_ymm::<{ order(2, 1, 1, 3) }>(m0, m1);
                    let y = pick_ymm::<{ order(2, 2, 3, 3) }>(m2, m3);
                    let z = _mm256_unpacklo_epi64(m3, m1);
                    let w = _mm256_unpacklo_epi32(m2, _mm256_unpackhi_epi32(m1, m3));
                    let turned = _mm256_shuffle_epi32::<{ order(3, 3, 0, 0) }>(m0);
                    m0 = _mm256_shuffle_epi32::<{ order(1, 2, 3, 0) }>(x);
                    m1 = _mm256_blend_epi32::<0b1010_1010>(turned, y);
                    m2 = _mm256_shuffle_epi32::<{ order(0, 2, 3, 1) }>(_mm256_blend_epi32::<
                        0b1000_1000,
                    >(z, m2));
                    m3 = _mm256_shuffle_epi32::<{ order(2, 3, 1, 0) }>(w);
                    round!();
                };
            }
            round!();
            another!();
            another!();
            another!();
            another!();
            another!();
            another!();
            let [one, two] = both_ymm(_mm256_xor_si256(a, c), _mm256_xor_si256(b, d));
            // SAFETY: a chaining value is 32 bytes.
            unsafe {
                _mm256_storeu_si256(first.as_mut_ptr().cast(), one);
                _mm256_storeu_si256(second.as_mut_ptr().cast(), two);
            }
            $clear();
        }
    };
}
two_blocks!(two_blocks_avx2, "avx2", ror_ymm, after_ymm);
two_blocks!(
    two_blocks_avx512,
    "avx512f,avx512vl,avx2",
    vprord_ymm,
    after_zmm
);

/// Chains next to each other, `$width` in one register for each row.
macro_rules! few {
    ($name:ident, $feature:literal, $V:ident, $rows:ident, $width:literal, $each:ident,
     $join:ident, $quarters:ident, $split:ident, $add:ident, $clear:ident) => {
        /// See [`crate::kernels::Kernel::side_by_side`]. As many lanes as states fit into
        /// `S` registers, or fewer. `S` is 1 or 2: two states next to each other take little
        /// longer than one.
        ///
        /// # Safety
        ///
        /// The processor has the instructions of the kernel.
        #[inline(never)]
        #[target_feature(enable = $feature)]
        pub(in crate::kernels) unsafe fn $name<const S: usize>(lanes: &Lanes, out: &mut [Cv]) {
            const W: usize = $width;
            let (n, steps, shorter) = (lanes.count, lanes.steps, lanes.last);
            // One lane alone would be the last, and those that do not exist would be the same.
            assert!(1 < n && n <= S * W && out.len() == n);
            let by = rotations().map(|x| $each(x));
            let key = quarters::<2>(lanes.key)
                .each_ref()
                .map(|part| $each(load(part)));
            // For how long there is something to do in the second register.
            let both = if n == W + 1 { shorter } else { steps };
            let mut starts = [[core::ptr::null(); W]; S];
            // The last rows with nothing but the counters in them, and those of the step in
            // which the last lane ends, maybe before the others.
            let (mut counters, mut ending) = ([by[0]; S], [by[0]; S]);
            let [others, own] = lanes.ending();
            for s in 0..S {
                let mut rows = [[_mm_setzero_si128(); 2]; W];
                for (w, row) in rows.iter_mut().enumerate() {
                    let j = s * W + w;
                    starts[s][w] = lanes.start(j);
                    let (len, flags) = if j == n - 1 { own } else { others };
                    let counter = lanes.counter(j);
                    *row = [last_row(counter, 0, 0), last_row(counter, len, flags)];
                }
                counters[s] = $join(rows.map(|[counter, _]| counter));
                ending[s] = $join(rows.map(|[_, ending]| ending));
            }
            let mut h = [key; S];
            let mut done = h;
            for t in 0..steps {
                let every = $each(last_row(0, BLOCK_LEN as u32, lanes.flags(t)));
                let mut last = ending;
                if t + 1 != shorter {
                    last = counters;
                    for last in &mut last {
                        *last = $add(*last, every);
                    }
                }
                lanes.mind_the_end(starts.as_flattened_mut(), t);
                // SAFETY: the starts are those of the lanes, whose end has been minded, and
                // there is more than one.
                let m = $quarters(unsafe { lanes.blocks(&starts[0], t) });
                match &mut h[..] {
                    [h0, h1] if t < both => {
                        // SAFETY: the same.
                        let m1 = $quarters(unsafe { lanes.blocks(&starts[1], t) });
                        $rows::compress::<2, S>([h0, h1], [m, m1], [last[0], last[1]], &by);
                    }
                    [h0, ..] => {
                        $rows::compress::<1, S>([h0], [m], [last[0]], &by);
                    }
                    [] => {}
                }
                if t + 1 == shorter {
                    done = h;
                }
            }
            for (s, h) in h.iter().enumerate() {
                let out = &mut out[s * W..];
                let len = out.len().min(W);
                $split(h, &mut out[..len]);
            }
            if shorter < steps {
                // The last lane had ended before. What has become of it since is of no use.
                let mut all = [[0; 32]; W];
                $split(&done[(n - 1) / W], &mut all);
                out[n - 1] = all[(n - 1) % W];
            }
            $clear();
        }
    };
}
few!(
    few_avx2,
    "avx2",
    __m256i,
    avx2,
    2,
    each_ymm,
    join_ymm,
    quarters_ymm,
    split_ymm,
    _mm256_add_epi32,
    after_ymm
);
few!(
    few_avx512,
    "avx512f,avx2",
    __m512i,
    avx512_zmm,
    4,
    each_zmm,
    join_zmm,
    quarters_zmm,
    split_zmm,
    _mm512_add_epi32,
    after_zmm
);

#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn join_ymm(x: [__m128i; 2]) -> __m256i {
    _mm256_set_m128i(x[1], x[0])
}
#[inline]
#[target_feature(enable = "avx512f,avx2")]
fn join_zmm(x: [__m128i; 4]) -> __m512i {
    let low = _mm512_castsi256_si512(join_ymm([x[0], x[1]]));
    _mm512_inserti64x4::<1>(low, join_ymm([x[2], x[3]]))
}

/// Quarter `i` of all blocks in vector `i`.
#[inline]
#[target_feature(enable = "avx2")]
fn quarters_ymm(blocks: [&[u8; BLOCK_LEN]; 2]) -> [__m256i; 4] {
    let [a, b] = blocks.map(|block| quarters::<4>(block));
    [
        join_ymm([load(&a[0]), load(&b[0])]),
        join_ymm([load(&a[1]), load(&b[1])]),
        join_ymm([load(&a[2]), load(&b[2])]),
        join_ymm([load(&a[3]), load(&b[3])]),
    ]
}
#[inline]
#[target_feature(enable = "avx512f")]
pub(super) fn quarters_zmm(blocks: [&[u8; BLOCK_LEN]; 4]) -> [__m512i; 4] {
    // SAFETY: a block is 64 bytes.
    turn_zmm(blocks.map(|block| unsafe { _mm512_loadu_si512(block.as_ptr().cast()) }))
}

/// Rows and columns exchanged, of four by four times 128 bits.
#[inline]
#[target_feature(enable = "avx512f")]
pub(super) fn turn_zmm([a, b, c, d]: [__m512i; 4]) -> [__m512i; 4] {
    let (ab, cd) = (
        _mm512_shuffle_i32x4::<{ order(0, 1, 0, 1) }>(a, b),
        _mm512_shuffle_i32x4::<{ order(0, 1, 0, 1) }>(c, d),
    );
    let (upper_ab, upper_cd) = (
        _mm512_shuffle_i32x4::<{ order(2, 3, 2, 3) }>(a, b),
        _mm512_shuffle_i32x4::<{ order(2, 3, 2, 3) }>(c, d),
    );
    [
        _mm512_shuffle_i32x4::<{ order(0, 2, 0, 2) }>(ab, cd),
        _mm512_shuffle_i32x4::<{ order(1, 3, 1, 3) }>(ab, cd),
        _mm512_shuffle_i32x4::<{ order(0, 2, 0, 2) }>(upper_ab, upper_cd),
        _mm512_shuffle_i32x4::<{ order(1, 3, 1, 3) }>(upper_ab, upper_cd),
    ]
}

/// The chaining value of every lane, as many as `out` has room for.
#[inline]
#[target_feature(enable = "avx2")]
fn split_ymm(h: &[__m256i; 2], out: &mut [Cv]) {
    store_ymm(both_ymm(h[0], h[1]), out);
}

/// The lower halves, and the upper ones.
#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn both_ymm(a: __m256i, b: __m256i) -> [__m256i; 2] {
    [
        _mm256_permute2x128_si256::<0x20>(a, b),
        _mm256_permute2x128_si256::<0x31>(a, b),
    ]
}

/// A chaining value from each vector, as many as `out` has room for.
#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn store_ymm<const N: usize>(all: [__m256i; N], out: &mut [Cv]) {
    for (out, one) in out.iter_mut().zip(all) {
        // SAFETY: a chaining value is 32 bytes.
        unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), one) };
    }
}

#[inline]
#[target_feature(enable = "avx512f")]
fn split_zmm(h: &[__m512i; 2], out: &mut [Cv]) {
    let lower = _mm512_setr_epi64(0, 1, 8, 9, 2, 3, 10, 11);
    let upper = _mm512_setr_epi64(4, 5, 12, 13, 6, 7, 14, 15);
    let [low, high] = [lower, upper].map(|which| _mm512_permutex2var_epi64(h[0], which, h[1]));
    store_zmm([low, high], out);
}

/// Two chaining values from each vector, as many as `out` has room for. They will be read in
/// blocks of two, and a processor that has to put a block together from two stores that have
/// not reached the cache yet waits until they have.
#[inline]
#[target_feature(enable = "avx512f")]
pub(super) fn store_zmm<const N: usize>(all: [__m512i; N], out: &mut [Cv]) {
    let (pairs, last) = out.as_chunks_mut::<2>();
    let single = all.get(pairs.len());
    for (out, two) in pairs.iter_mut().zip(all) {
        // SAFETY: two chaining values are 64 bytes.
        unsafe { _mm512_storeu_si512(out.as_mut_ptr().cast(), two) };
    }
    if let ([out], Some(two)) = (last, single) {
        // SAFETY: one is 32.
        unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), _mm512_castsi512_si256(*two)) };
    }
}
