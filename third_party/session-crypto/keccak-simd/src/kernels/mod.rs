//! The permutation on `N` states: the kernels this processor has, and how the
//! states are shared out among them.
//!
//! Every kernel is the same 24 rounds, on 25 values of a type with one lane of each
//! state that it permutes: `u64` for one state, a vector register for 2, 4 or 8. A
//! kernel says what five operations are for its type. The round is written twice,
//! and both forms make their lanes with `plane!`:
//!
//! * `round!`, for all the vector kernels: `kernel!` calls it through `rounds!`;
//! * `round_with_parity!`, for the scalar kernels, `x1` and `x1_bmi` in `scalar.rs`,
//!   through `rounds_with_parity!`: the parity of the columns is carried from one
//!   round to the next. This is what runs for one input, and for a state that is
//!   left over, but where AVX-512 has a kernel for that.
//!
//! Which kernels there are is found out once, when the first state is permuted, and
//! is no secret; nothing that is hashed changes which instructions run.
//!
//! At its end a kernel puts zeroes into the registers, see `clear.rs`.
//!
//! | Processor | Kernels, states at once |
//! |---|---|
//! | any | 1, in general registers |
//! | x86-64 with BMI1 and BMI2 | 1, with `andn` and `rorx` |
//! | x86-64 with AVX2 | 4 |
//! | x86-64 with AVX-512 F and VL | 8, 4 and 2, with `vprolq` and `vpternlogq` |
//! | AArch64 with the SHA-3 instructions | 2, with `eor3`, `rax1`, `xar` and `bcax` |
//!
//! `N` states are taken in groups of the widest kernel; what is left goes to a
//! narrower one, or to a wider one with lanes of zeroes where that is cheaper,
//! as [`Set`] says. Each kernel is compiled for each number of states it may be
//! given, so that the lanes of zeroes are made in registers, not copied.

use crate::permutation::{PI, RHO, ROUND_CONSTANTS};

/// One round of KECCAK-p\[1600\] (FIPS 202, 3.2), from `$a` to `$e`, both arrays
/// of 25 values of the kernel's type; `$rc` is the round constant in every lane. For
/// the vector kernels; those for general registers use [`round_with_parity!`].
///
/// It calls the functions of the kernel where it is used, all of the type of a
/// lane `V`:
///
/// * `xor5(a, b, c, d, e)`, the parity of a column, and `theta(c, d)`, which is
///   `c ^ d.rotate_left(1)`, or `rol1(d)`, which is `d.rotate_left(1)`, and
///   `xor`: theta, 3.2.1;
/// * `xor_rol::<R, L>(a, d)`, which is `(a ^ d).rotate_left(R)` with `L` equal to
///   `(64 - R) % 64`: the end of theta and rho, 3.2.2, with pi, 3.2.3, in which
///   lane is taken;
/// * `chi(a, b, c)`, which is `a ^ (!b & c)`: chi, 3.2.4;
/// * `xor(a, b)`: iota, 3.2.5.
///
/// Where the kernel's `REORDERED` says so, the parities are rotated first, and
/// iota comes after the last plane of chi, not the first.
///
/// The rotations and which lane goes where come from [`RHO`] and [`PI`], which
/// are computed from the standard's definitions.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
macro_rules! round {
    ($a:ident -> $e:ident, $rc:expr) => {{
        let a = &$a;
        let c = [
            xor5(a[0], a[5], a[10], a[15], a[20]),
            xor5(a[1], a[6], a[11], a[16], a[21]),
            xor5(a[2], a[7], a[12], a[17], a[22]),
            xor5(a[3], a[8], a[13], a[18], a[23]),
            xor5(a[4], a[9], a[14], a[19], a[24]),
        ];
        let d = if REORDERED {
            let r = [rol1(c[0]), rol1(c[1]), rol1(c[2]), rol1(c[3]), rol1(c[4])];
            [
                xor(c[4], r[1]),
                xor(c[0], r[2]),
                xor(c[1], r[3]),
                xor(c[2], r[4]),
                xor(c[3], r[0]),
            ]
        } else {
            [
                theta(c[4], c[1]),
                theta(c[0], c[2]),
                theta(c[1], c[3]),
                theta(c[2], c[4]),
                theta(c[3], c[0]),
            ]
        };
        let e = &mut $e;
        plane!(a, d, e, 0, 1, 2, 3, 4);
        if !REORDERED {
            e[0] = xor(e[0], $rc);
        }
        plane!(a, d, e, 5, 6, 7, 8, 9);
        plane!(a, d, e, 10, 11, 12, 13, 14);
        plane!(a, d, e, 15, 16, 17, 18, 19);
        plane!(a, d, e, 20, 21, 22, 23, 24);
        if REORDERED {
            e[0] = xor(e[0], $rc);
        }
    }};
}

/// The same, with the parity of the columns of `$a` given in `$c`, which is left
/// with that of `$e`: each lane goes into it as soon as it is made, while it is
/// in a register, instead of being loaded again at the start of the next round. For
/// the scalar kernels.
///
/// In general registers that saves about 3% of the instructions; with AVX-512,
/// where the parity of five lanes is two instructions, it costs some.
macro_rules! round_with_parity {
    ($a:ident -> $e:ident, $c:ident, $rc:expr) => {{
        let a = &$a;
        let c = $c;
        let d = [
            theta(c[4], c[1]),
            theta(c[0], c[2]),
            theta(c[1], c[3]),
            theta(c[2], c[4]),
            theta(c[3], c[0]),
        ];
        let e = &mut $e;
        plane!(a, d, e, 0, 1, 2, 3, 4);
        e[0] = xor(e[0], $rc);
        let mut p = [e[0], e[1], e[2], e[3], e[4]];
        plane!(a, d, e, 5, 6, 7, 8, 9);
        p = [
            xor(p[0], e[5]),
            xor(p[1], e[6]),
            xor(p[2], e[7]),
            xor(p[3], e[8]),
            xor(p[4], e[9]),
        ];
        plane!(a, d, e, 10, 11, 12, 13, 14);
        p = [
            xor(p[0], e[10]),
            xor(p[1], e[11]),
            xor(p[2], e[12]),
            xor(p[3], e[13]),
            xor(p[4], e[14]),
        ];
        plane!(a, d, e, 15, 16, 17, 18, 19);
        p = [
            xor(p[0], e[15]),
            xor(p[1], e[16]),
            xor(p[2], e[17]),
            xor(p[3], e[18]),
            xor(p[4], e[19]),
        ];
        plane!(a, d, e, 20, 21, 22, 23, 24);
        $c = [
            xor(p[0], e[20]),
            xor(p[1], e[21]),
            xor(p[2], e[22]),
            xor(p[3], e[23]),
            xor(p[4], e[24]),
        ];
    }};
}

/// [`rounds!`] with [`round_with_parity!`].
macro_rules! rounds_with_parity {
    ($a:ident, $splat:expr) => {{
        let mut e = $a;
        let mut c = [
            xor5($a[0], $a[5], $a[10], $a[15], $a[20]),
            xor5($a[1], $a[6], $a[11], $a[16], $a[21]),
            xor5($a[2], $a[7], $a[12], $a[17], $a[22]),
            xor5($a[3], $a[8], $a[13], $a[18], $a[23]),
            xor5($a[4], $a[9], $a[14], $a[19], $a[24]),
        ];
        for rc in ROUND_CONSTANTS.as_chunks::<2>().0 {
            round_with_parity!($a -> e, c, $splat(rc[0]));
            round_with_parity!(e -> $a, c, $splat(rc[1]));
        }
        let _ = c;
    }};
}

/// Lanes `$k0` to `$k4` of the output, one plane.
macro_rules! plane {
    ($a:ident, $d:ident, $e:ident, $k0:literal, $k1:literal, $k2:literal, $k3:literal, $k4:literal) => {{
        let b = [
            moved!($a, $d, $k0),
            moved!($a, $d, $k1),
            moved!($a, $d, $k2),
            moved!($a, $d, $k3),
            moved!($a, $d, $k4),
        ];
        $e[$k0] = chi(b[0], b[1], b[2]);
        $e[$k1] = chi(b[1], b[2], b[3]);
        $e[$k2] = chi(b[2], b[3], b[4]);
        $e[$k3] = chi(b[3], b[4], b[0]);
        $e[$k4] = chi(b[4], b[0], b[1]);
    }};
}

/// Lane `$k` after theta, rho and pi.
macro_rules! moved {
    ($a:ident, $d:ident, $k:literal) => {
        xor_rol::<{ RHO[PI[$k]] as i32 }, { ((64 - RHO[PI[$k]]) % 64) as i32 }>(
            $a[PI[$k]],
            $d[PI[$k] % 5],
        )
    };
}

/// The 24 rounds on `$a`, an array of 25 lanes, with `$splat` to put a round
/// constant into every lane.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
macro_rules! rounds {
    ($a:ident, $splat:expr) => {{
        let mut e = $a;
        for rc in ROUND_CONSTANTS.as_chunks::<2>().0 {
            round!($a -> e, $splat(rc[0]));
            round!(e -> $a, $splat(rc[1]));
        }
    }};
}

/// `[f(0), f(1), .., f(24)]`, with the indices as constants: an array that the
/// compiler can keep in registers, unlike one made by a loop.
macro_rules! each_lane {
    ($f:expr) => {{
        #[allow(unused_mut)]
        let mut f = $f;
        [
            f(0),
            f(1),
            f(2),
            f(3),
            f(4),
            f(5),
            f(6),
            f(7),
            f(8),
            f(9),
            f(10),
            f(11),
            f(12),
            f(13),
            f(14),
            f(15),
            f(16),
            f(17),
            f(18),
            f(19),
            f(20),
            f(21),
            f(22),
            f(23),
            f(24),
        ]
    }};
}

/// A kernel's function: loads lanes `j..j + USED` of each word into a vector
/// with `W` lanes, permutes, and writes them back.
///
/// `$forget`, if given, is [`forget_place`]: for a stride and a place that are
/// known only when the kernel runs. Where they are constants, as for states stored
/// by themselves, the compiler does well without.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
macro_rules! kernel {
    ($w:literal, $used:expr, $splat:expr, $flat:expr, $stride:expr, $j:expr $(, $forget:path)?) => {{
        let (flat, stride, j): (&mut [u64], usize, usize) = ($flat, $stride, $j);
        let mut a: [V; 25] = each_lane!(|i| cast(lanes::<$w, { $used }>(flat, stride, i, j)));
        rounds!(a, $splat);
        $(let (flat, stride, j) = $forget((flat, stride, j));)?
        let _: [(); 25] = each_lane!(|i: usize| {
            // SAFETY: `lanes` took the same lanes before the rounds, from the same
            // `flat`, `stride` and `j`: `forget_place` returns what it is given.
            unsafe { set_lanes::<$w, { $used }>(flat, stride, i, j, cast(a[i])) }
        });
        clear_registers();
    }};
}

/// Where the states are, as the compiler cannot see through: for after the rounds of
/// a kernel that is given a stride and a place at run time.
///
/// Without it, the compiler works out where each of the 25 lanes goes back before
/// the rounds, and keeps that through them, in registers that the lanes need, or
/// on the stack, from where it is loaded in every round. So the scalar kernel took
/// 1,081 cycles on Zen 5, against 898 with this and 865 for a state stored by
/// itself; a vector of two 882 cycles against 775 and 767 (see the README).
#[inline(always)]
fn forget_place<T>(place: T) -> T {
    core::hint::black_box(place)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod clear;
mod scalar;

#[cfg(target_arch = "x86_64")]
mod x86;

/// The kernels that need instructions which not every processor has, each called through a
/// function that is never inlined: how deep the stack is, and so how much of it has to be
/// wiped, depends on which functions there are.
///
/// `#[inline(never)]` at the kernels themselves is not enough: Rust 1.92 loses it next to
/// `#[target_feature]`, and may inline them where the whole program is built for their
/// instructions (`-C target-cpu`). In blake3-simd that left secrets on the stack (26 December
/// 2026); here nothing was found. Each of these is one jump, or, in such a build, the kernel
/// itself.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod frames {
    /// # Safety
    ///
    /// The processor has the instructions of the kernel.
    macro_rules! frames {
        ($($name:ident $(<$USED:ident>)? ($($arg:ident: $t:ty),*) = $kernel:path;)*) => {$(
            #[inline(never)]
            pub(super) unsafe fn $name $(<const $USED: usize>)? ($($arg: $t),*) {
                // SAFETY: as the caller says.
                unsafe { $kernel($($arg),*) }
            }
        )*};
    }

    #[cfg(target_arch = "x86_64")]
    use super::{scalar, x86};
    #[cfg(target_arch = "x86_64")]
    frames! {
        x1_bmi<USED>(flat: &mut [u64], stride: usize, j: usize) = scalar::x1_bmi::<USED>;
        x1_bmi_one(state: &mut [u64; 25]) = scalar::x1_bmi_one;
        avx2_x4<USED>(flat: &mut [u64], stride: usize, j: usize) = x86::avx2::x4::<USED>;
        avx2_x4_whole(states: &mut [u64; 100]) = x86::avx2::x4_whole;
        avx512_x8<USED>(flat: &mut [u64], stride: usize, j: usize) = x86::avx512_x8::permute::<USED>;
        avx512_x8_whole(states: &mut [u64; 200]) = x86::avx512_x8::whole;
        avx512_x4<USED>(flat: &mut [u64], stride: usize, j: usize) = x86::avx512_x4::permute::<USED>;
        avx512_x4_whole(states: &mut [u64; 100]) = x86::avx512_x4::whole;
        avx512_x2<USED>(flat: &mut [u64], stride: usize, j: usize) = x86::avx512_x2::permute::<USED>;
        avx512_x2_whole(states: &mut [u64; 50]) = x86::avx512_x2::whole;
        avx512_x2_one(state: &mut [u64; 25]) = x86::avx512_x2::permute_one;
    }

    #[cfg(target_arch = "aarch64")]
    frames! {
        neon_x2<USED>(flat: &mut [u64], stride: usize, j: usize) = super::arm::x2::<USED>;
    }
}

#[cfg(target_arch = "aarch64")]
mod arm;

/// Types of which every bit pattern is a value, without padding: integers,
/// arrays of them, and vectors.
///
/// # Safety
///
/// As said.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
unsafe trait AnyBits: Copy {}

// SAFETY: integers, and arrays of integers.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
unsafe impl<const W: usize> AnyBits for [u64; W] {}

/// The same bits as another type: a vector from lanes, lanes from a vector.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn cast<A: AnyBits, B: AnyBits>(a: A) -> B {
    const { assert!(size_of::<A>() == size_of::<B>()) };
    // SAFETY: of the same size, and any bits are a `B`.
    unsafe { core::mem::transmute_copy(&a) }
}

/// Lanes `j..j + USED` of word `i`, out of states stored as by `State`, word `i`
/// of state `j` at `i * stride + j`, and zeroes for the other `W - USED` lanes of
/// a kernel.
#[inline(always)]
fn lanes<const W: usize, const USED: usize>(
    flat: &[u64],
    stride: usize,
    i: usize,
    j: usize,
) -> [u64; W] {
    const { assert!(0 < USED && USED <= W) };
    let at = i * stride + j;
    let some: &[u64; USED] = flat[at..at + USED].first_chunk().expect("USED lanes");
    core::array::from_fn(|k| if k < USED { some[k] } else { 0 })
}

/// Writes lanes `j..j + USED` of word `i` back, without checking again that they
/// are in `flat`.
///
/// After the rounds of a kernel that does not know `stride` and `j` (see
/// [`forget_place`]), those checks were two branches a lane, and groups of 3, 5, 7
/// and 9 states took 3 to 5% more instructions on Zen 3 than before
/// `forget_place`; without them, as many. On Zen 5 the kernel of four with AVX-512
/// at a stride took 803 cycles against 824, that with AVX2 1,399 against 1,490.
///
/// # Safety
///
/// [`lanes`] has taken the same lanes of the same word, from the same `flat` at the
/// same `stride`, and so checked that they are there.
#[inline(always)]
unsafe fn set_lanes<const W: usize, const USED: usize>(
    flat: &mut [u64],
    stride: usize,
    i: usize,
    j: usize,
    v: [u64; W],
) {
    let at = i * stride + j;
    // SAFETY: `lanes` computed the same range in the same way, and checked it, as
    // the caller vouches.
    unsafe { flat.get_unchecked_mut(at..at + USED) }.copy_from_slice(&v[..USED]);
}

/// A kernel: what it does to states `j..j + width` of `flat`, as above, or to
/// fewer, with lanes of zeroes for the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kernel {
    /// One state, in general registers.
    Scalar,
    /// The same, compiled for BMI1 and BMI2.
    #[cfg(target_arch = "x86_64")]
    ScalarBmi,
    /// Four, in AVX2 registers.
    #[cfg(target_arch = "x86_64")]
    Avx2x4,
    /// Eight, in AVX-512 registers.
    #[cfg(target_arch = "x86_64")]
    Avx512x8,
    /// Four, in the 256-bit registers of AVX-512.
    #[cfg(target_arch = "x86_64")]
    Avx512x4,
    /// Two, in the 128-bit registers of AVX-512.
    #[cfg(target_arch = "x86_64")]
    Avx512x2,
    /// Two, with the SHA-3 instructions of Armv8.2.
    #[cfg(target_arch = "aarch64")]
    NeonSha3x2,
}

impl Kernel {
    /// How many states it permutes at once.
    #[inline(always)]
    fn width(self) -> usize {
        match self {
            Self::Scalar => 1,
            #[cfg(target_arch = "x86_64")]
            Self::ScalarBmi => 1,
            #[cfg(target_arch = "x86_64")]
            Self::Avx2x4 | Self::Avx512x4 => 4,
            #[cfg(target_arch = "x86_64")]
            Self::Avx512x8 => 8,
            #[cfg(target_arch = "x86_64")]
            Self::Avx512x2 => 2,
            #[cfg(target_arch = "aarch64")]
            Self::NeonSha3x2 => 2,
        }
    }

    /// How many states it may be given: those for which the sets below use it.
    #[inline(always)]
    fn fills(self) -> core::ops::RangeInclusive<usize> {
        match self {
            Self::Scalar => 1..=1,
            #[cfg(target_arch = "x86_64")]
            Self::ScalarBmi => 1..=1,
            #[cfg(target_arch = "x86_64")]
            Self::Avx2x4 => 2..=4,
            #[cfg(target_arch = "x86_64")]
            Self::Avx512x8 => 5..=8,
            #[cfg(target_arch = "x86_64")]
            Self::Avx512x4 => 3..=4,
            #[cfg(target_arch = "x86_64")]
            Self::Avx512x2 => 1..=2,
            #[cfg(target_arch = "aarch64")]
            Self::NeonSha3x2 => 2..=2,
        }
    }

    /// Permutes states `j..j + used`.
    ///
    /// # Safety
    ///
    /// The processor has the instructions of the kernel: it is in a [`Set`].
    ///
    /// # Panics
    ///
    /// If `used` is not in `self.fills()`.
    #[inline(always)]
    unsafe fn run(self, used: usize, flat: &mut [u64], stride: usize, j: usize) {
        /// Calls `$f::<USED>` for the `used` that is given, among those listed.
        macro_rules! with {
            ($f:ident, $($used:literal)*) => {
                match used {
                    $($used => $f::<$used>(flat, stride, j),)*
                    _ => unreachable!("{self:?} for {used} states"),
                }
            };
        }
        debug_assert!(self.fills().contains(&used));
        #[cfg(target_arch = "aarch64")]
        use frames::neon_x2;
        #[cfg(target_arch = "x86_64")]
        use frames::{avx2_x4, avx512_x2, avx512_x4, avx512_x8, x1_bmi};
        use scalar::x1;
        // SAFETY: for all but the first two, the caller vouches for the
        // instructions. (Where there are only those two, nothing is unsafe.)
        #[allow(unused_unsafe)]
        unsafe {
            match self {
                Self::Scalar => with!(x1, 1),
                #[cfg(target_arch = "x86_64")]
                Self::ScalarBmi => with!(x1_bmi, 1),
                #[cfg(target_arch = "x86_64")]
                Self::Avx2x4 => with!(avx2_x4, 2 3 4),
                #[cfg(target_arch = "x86_64")]
                Self::Avx512x8 => with!(avx512_x8, 5 6 7 8),
                #[cfg(target_arch = "x86_64")]
                Self::Avx512x4 => with!(avx512_x4, 3 4),
                #[cfg(target_arch = "x86_64")]
                Self::Avx512x2 => with!(avx512_x2, 1 2),
                #[cfg(target_arch = "aarch64")]
                Self::NeonSha3x2 => with!(neon_x2, 2),
            }
        }
    }
}

impl Kernel {
    /// Permutes as many states as the kernel is wide, stored by themselves, word
    /// `i` of state `j` at `i * width + j`, as in a `State` of that many.
    ///
    /// The same as [`run`](Self::run) with all states of `width`, but compiled for
    /// that, as [`run_one`](Self::run_one) is. On Zen 5 the kernel of four states
    /// with AVX-512 took 768 cycles so against 803 through `run` (893 before
    /// [`forget_place`]); that with AVX2 on Zen 3, the shared machine, 1,338 to
    /// 1,364 against 1,438 to 1,462 (1,516 to 1,542), before `REORDERED`.
    ///
    /// # Safety
    ///
    /// As for `run`.
    ///
    /// # Panics
    ///
    /// If `flat` is not of `25 * self.width()` words.
    #[inline(always)]
    unsafe fn run_whole(self, flat: &mut [u64]) {
        /// The words as an array of their number, or a panic.
        fn words<const L: usize>(flat: &mut [u64]) -> &mut [u64; L] {
            flat.try_into()
                .expect("as many states as the kernel is wide")
        }
        // SAFETY: the caller vouches for the instructions.
        #[allow(unused_unsafe)]
        unsafe {
            match self {
                Self::Scalar => scalar::x1_one(words(flat)),
                #[cfg(target_arch = "x86_64")]
                Self::ScalarBmi => frames::x1_bmi_one(words(flat)),
                #[cfg(target_arch = "x86_64")]
                Self::Avx2x4 => frames::avx2_x4_whole(words(flat)),
                #[cfg(target_arch = "x86_64")]
                Self::Avx512x8 => frames::avx512_x8_whole(words(flat)),
                #[cfg(target_arch = "x86_64")]
                Self::Avx512x4 => frames::avx512_x4_whole(words(flat)),
                #[cfg(target_arch = "x86_64")]
                Self::Avx512x2 => frames::avx512_x2_whole(words(flat)),
                // Not measured on Arm, where there are 32 vector registers: as it
                // was.
                #[cfg(target_arch = "aarch64")]
                Self::NeonSha3x2 => self.run(2, flat, 2, 0),
            }
        }
    }

    /// Permutes a state that is stored by itself, lane `i` at `[i]`, as in a
    /// `State<1>`.
    ///
    /// The same as [`run`](Self::run) with one state of one, but compiled for
    /// that, without a stride and a place to look up. The scalar kernel took 865
    /// cycles so on Zen 5 against 898 through `run` (1,081 before
    /// [`forget_place`]).
    ///
    /// # Safety
    ///
    /// As for `run`.
    ///
    /// # Panics
    ///
    /// If the kernel does not take a state by itself: only those that may be the
    /// first of a [`Set`] do.
    #[inline(always)]
    unsafe fn run_one(self, state: &mut [u64; 25]) {
        // SAFETY: the caller vouches for the instructions. (Where there is only
        // the scalar kernel, nothing is unsafe.)
        #[allow(unused_unsafe)]
        unsafe {
            match self {
                Self::Scalar => scalar::x1_one(state),
                #[cfg(target_arch = "x86_64")]
                Self::ScalarBmi => frames::x1_bmi_one(state),
                #[cfg(target_arch = "x86_64")]
                Self::Avx512x2 => frames::avx512_x2_one(state),
                #[allow(unreachable_patterns)]
                _ => unreachable!("{self:?} for a state by itself"),
            }
        }
    }
}

/// The kernels of a processor: which one takes the next states when there are
/// `n` left, at `[n.min(8) - 1]`. A kernel wider than what is left gets lanes of
/// zeroes besides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Set([Kernel; 8]);

impl Set {
    /// Every processor.
    const SCALAR: Self = Self([Kernel::Scalar; 8]);

    /// What this processor has; found out once.
    #[inline]
    fn detected() -> Self {
        static DETECTED: std::sync::OnceLock<Set> = std::sync::OnceLock::new();
        *DETECTED.get_or_init(|| *Self::available().last().expect("at least one"))
    }

    /// Every set that this processor can run, the best last. More than one only
    /// for tests.
    pub(crate) fn available() -> Vec<Self> {
        #[allow(unused_mut)]
        let mut sets = vec![Self::SCALAR];
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::is_x86_feature_detected as has;
            use Kernel::*;
            let one = if has!("bmi1") && has!("bmi2") {
                sets.push(Self([ScalarBmi; 8]));
                ScalarBmi
            } else {
                Scalar
            };
            if has!("avx2") {
                // A state alone costs less in general registers than in a vector
                // of four, two or three a little more.
                sets.push(Self([
                    one, Avx2x4, Avx2x4, Avx2x4, Avx2x4, Avx2x4, Avx2x4, Avx2x4,
                ]));
            }
            if has!("avx512f") && has!("avx512vl") {
                // Wider registers cost about as much as narrower ones, and a lone
                // state is faster in a vector of two than in general registers;
                // see the README.
                let x2 = Avx512x2;
                let (x4, x8) = (Avx512x4, Avx512x8);
                sets.push(Self([x2, x2, x4, x4, x8, x8, x8, x8]));
            }
        }
        #[cfg(target_arch = "aarch64")]
        if std::arch::is_aarch64_feature_detected!("sha3") {
            use Kernel::*;
            let x2 = NeonSha3x2;
            sets.push(Self([Scalar, x2, x2, x2, x2, x2, x2, x2]));
        }
        sets
    }

    /// Permutes one state that is stored by itself, as in a `State<1>`.
    #[inline]
    fn permute_one(self, state: &mut [u64; 25]) {
        // SAFETY: the kernel is in a set, as `run_one` asks, and the first of a
        // set is one that takes a state by itself.
        unsafe { self.0[0].run_one(state) };
    }

    /// Every kernel in the set, once.
    #[cfg(test)]
    pub(crate) fn kernels(self) -> Vec<Kernel> {
        let mut all = self.0.to_vec();
        all.dedup();
        all
    }

    /// Permutes all `stride` states of `flat`, stored as by `State`.
    #[inline]
    fn permute(self, flat: &mut [u64], stride: usize) {
        assert_eq!(flat.len(), 25 * stride);
        let mut j = 0;
        while j < stride {
            let left = stride - j;
            let kernel = self.0[left.min(8) - 1];
            let used = kernel.width().min(left);
            if kernel.width() == stride {
                // SAFETY: the kernel is in a set, as `run_whole` asks, and there are
                // as many states as it is wide.
                unsafe { kernel.run_whole(flat) };
            } else {
                // SAFETY: the kernel is in a set, as `run` asks.
                unsafe { kernel.run(used, flat, stride, j) };
            }
            j += used;
        }
    }
}

/// Permutes the `stride` states of `flat`, word `i` of state `j` at
/// `i * stride + j`, with the best kernels this processor has.
#[inline]
pub(crate) fn permute(flat: &mut [u64], stride: usize) {
    Set::detected().permute(flat, stride);
}

/// Permutes one state, stored by itself, with the best kernel this processor has for
/// one.
#[inline]
pub(crate) fn permute_one(state: &mut [u64; 25]) {
    Set::detected().permute_one(state);
}

/// The same with the kernels of `set`.
#[cfg(test)]
pub(crate) fn permute_with(set: Set, flat: &mut [u64], stride: usize) {
    set.permute(flat, stride);
}

/// Permutes states `j..j + used` with `kernel`, which must be of a set from
/// [`Set::available`].
#[cfg(test)]
pub(crate) fn run(kernel: Kernel, used: usize, flat: &mut [u64], stride: usize, j: usize) {
    assert!(Set::available().iter().any(|s| s.0.contains(&kernel)));
    assert!(j + used <= stride && kernel.fills().contains(&used));
    // SAFETY: as just checked.
    unsafe { kernel.run(used, flat, stride, j) };
}

/// The numbers of states that `kernel` may be given.
#[cfg(test)]
pub(crate) fn fills(kernel: Kernel) -> core::ops::RangeInclusive<usize> {
    kernel.fills()
}

/// How many states `kernel` permutes at once.
#[cfg(test)]
pub(crate) fn width(kernel: Kernel) -> usize {
    kernel.width()
}

/// Permutes a state stored by itself with `kernel`, which must be of a set from
/// [`Set::available`] and take one state.
#[cfg(test)]
pub(crate) fn run_one(kernel: Kernel, state: &mut [u64; 25]) {
    assert!(Set::available().iter().any(|s| s.0.contains(&kernel)));
    assert!(kernel.fills().contains(&1));
    // SAFETY: as just checked.
    unsafe { kernel.run_one(state) };
}

/// Permutes as many states as `kernel` is wide, stored by themselves, with
/// `kernel`, which must be of a set from [`Set::available`].
#[cfg(test)]
pub(crate) fn run_whole(kernel: Kernel, flat: &mut [u64]) {
    assert!(Set::available().iter().any(|s| s.0.contains(&kernel)));
    assert_eq!(flat.len(), 25 * kernel.width());
    // SAFETY: as just checked.
    unsafe { kernel.run_whole(flat) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The best kernels that this processor has are the ones that are used. All would be
    /// right without them, and slow.
    #[test]
    fn best_kernels_are_used() {
        use Kernel::*;
        #[cfg(target_arch = "x86_64")]
        let expected = {
            use std::arch::is_x86_feature_detected as has;
            let one = if has!("bmi1") && has!("bmi2") {
                ScalarBmi
            } else {
                Scalar
            };
            if has!("avx512f") && has!("avx512vl") {
                let (x2, x4, x8) = (Avx512x2, Avx512x4, Avx512x8);
                [x2, x2, x4, x4, x8, x8, x8, x8]
            } else if has!("avx2") {
                let x4 = Avx2x4;
                [one, x4, x4, x4, x4, x4, x4, x4]
            } else {
                [one; 8]
            }
        };
        #[cfg(target_arch = "aarch64")]
        let expected = if std::arch::is_aarch64_feature_detected!("sha3") {
            let x2 = NeonSha3x2;
            [Scalar, x2, x2, x2, x2, x2, x2, x2]
        } else {
            [Scalar; 8]
        };
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let expected = [Scalar; 8];
        println!("used here: {:?}", Set::detected());
        assert_eq!(Set::detected(), Set(expected));
    }

    /// No branch and no address depends on the states, says valgrind, in every
    /// set of kernels that it lets this processor run (not AVX-512). Run with the
    /// flags of `tools/memcheck.sh`, and `--lib`.
    #[cfg(secret_bytes_memcheck)]
    #[test]
    fn memcheck_every_set() {
        use secret_bytes::memcheck::{findings, is_secret, mark_secret};
        for set in Set::available() {
            for n in 1..=9 {
                let mut flat = vec![7u64; 25 * n];
                mark_secret(&mut flat[..]);
                let found = findings(|| set.permute(&mut flat, n));
                assert_eq!(found, 0, "{set:?}, {n}");
                assert!(is_secret(&flat[..]));
            }
            for kernel in set.kernels() {
                if kernel.fills().contains(&1) {
                    let mut one = [7u64; 25];
                    mark_secret(&mut one[..]);
                    // SAFETY: the kernel is in a set that this processor has, and
                    // takes one state.
                    let found = findings(|| unsafe { kernel.run_one(&mut one) });
                    assert_eq!(found, 0, "{kernel:?} by itself");
                    assert!(is_secret(&one[..]));
                }
                let mut flat = vec![7u64; 25 * kernel.width()];
                mark_secret(&mut flat[..]);
                // SAFETY: the kernel is in a set that this processor has, and there
                // are as many states as it is wide.
                let found = findings(|| unsafe { kernel.run_whole(&mut flat) });
                assert_eq!(found, 0, "{kernel:?} on states by themselves");
                assert!(is_secret(&flat[..]));
            }
            println!("{set:?}: nothing found");
        }
    }

    /// About how long each kernel takes, on a machine that nothing else uses:
    ///
    ///     cargo test --release -p keccak-simd --lib -- --ignored --nocapture
    #[test]
    #[ignore = "a measurement, not a test"]
    fn kernel_speed() {
        let mut kernels: Vec<Kernel> = Set::available().iter().flat_map(|s| s.kernels()).collect();
        kernels.sort_by_key(|k| format!("{k:?}"));
        kernels.dedup();
        for kernel in kernels {
            for used in kernel.fills() {
                let mut flat = vec![7u64; 25 * used];
                let mut best = f64::MAX;
                for _ in 0..7 {
                    let start = std::time::Instant::now();
                    for _ in 0..20_000 {
                        // SAFETY: the kernel is in a set that this processor has.
                        unsafe { kernel.run(used, &mut flat, used, 0) };
                    }
                    let ns = start.elapsed().as_nanos() as f64 / 20_000.0;
                    best = best.min(ns);
                }
                std::hint::black_box(&flat);
                let each = best / used as f64;
                println!("{kernel:?} with {used}: {best:.0} ns, {each:.0} ns for each state");
            }
        }
    }
}
