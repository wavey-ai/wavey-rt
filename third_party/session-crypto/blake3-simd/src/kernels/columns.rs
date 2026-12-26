//! Many chains side by side: a vector for each word of the state and of the message, with one
//! lane for each chain. The four calls of G in half a round are done at once, and nothing has
//! to be moved between them; but it takes as long for one chain as for all.

/// The kernel for the vector `$V` with `$width` lanes. It calls, all of that type:
/// `$add(a, b)`, `$xor(a, b)`; `$ror::<R, L>(x, &by)`, which rotates every word to the right
/// by `R` = 32 - `L` bits, with `by` what `$by()` returned; `$set(x)`, the word `x` in every
/// lane; `$from(words)`, from an array; `$blocks(blocks)`, the message, a vector for each word;
/// `$split(&h, out)`, the chaining value of each lane, from a vector for each word, as many as
/// `out` has room for; and `$clear()` at the end. `$rounds` is [`rounds`], or
/// [`rounds_in_16`] if there are no more registers than that.
macro_rules! columns {
    ($(#[$features:meta])* $name:ident, $V:ident, $width:literal, $add:ident $xor:ident $ror:ident
     $by:ident $set:ident $from:ident $blocks:ident $split:ident $clear:ident, $rounds:ident) => {
        /// See [`crate::kernels::Kernel::side_by_side`]. Two to as many lanes as a vector
        /// has words.
        ///
        /// # Safety
        ///
        /// The processor has the instructions of the kernel.
        #[inline(never)]
        $(#[$features])*
        pub(in crate::kernels) unsafe fn $name(lanes: &Lanes, out: &mut [Cv]) {
            use crate::kernels::columns::$rounds;
            use crate::portable::{words, IV};

            const W: usize = $width;
            let (n, shorter) = (lanes.count, lanes.last);
            // One lane alone would be the last, and those that do not exist would be the same.
            assert!(1 < n && n <= W && out.len() == n);
            let by = $by();
            let key = words::<8>(lanes.key);
            let mut h = [$set(0); 8];
            for (h, word) in h.iter_mut().zip(key) {
                *h = $set(word);
            }
            let mut starts = [core::ptr::null(); W];
            for (j, start) in starts.iter_mut().enumerate() {
                *start = lanes.start(j);
            }
            let (mut low, mut high) = ($set(0), $set(0));
            if lanes.counts {
                let (mut lower, mut upper) = ([0; W], [0; W]);
                for (j, (lower, upper)) in lower.iter_mut().zip(&mut upper).enumerate() {
                    let counter = lanes.counter(j);
                    (*lower, *upper) = (counter as u32, (counter >> 32) as u32);
                }
                (low, high) = ($from(lower), $from(upper));
            }
            // Lengths and flags of the step in which the last lane ends, maybe before the
            // others.
            let [others, own] = lanes.ending();
            let mut ending = ($set(others.0), $set(others.1));
            if own != others {
                let (mut lens, mut flags) = ([others.0; W], [others.1; W]);
                (lens[n - 1], flags[n - 1]) = own;
                ending = ($from(lens), $from(flags));
            }
            let mut done = h;
            for t in 0..lanes.steps {
                lanes.mind_the_end(&mut starts, t);
                // SAFETY: the starts are those of the lanes, whose end has been minded, and
                // there is more than one.
                let m: [$V; 16] = $blocks(unsafe { lanes.blocks(&starts, t) });
                let (mut len, mut flags) = ending;
                if t + 1 != shorter {
                    (len, flags) = ($set(BLOCK_LEN as u32), $set(lanes.flags(t)));
                }
                let mut v = [
                    h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7],
                    $set(IV[0]), $set(IV[1]), $set(IV[2]), $set(IV[3]), low, high, len, flags,
                ];
                $rounds!(v m by $add $xor $ror);
                for (i, h) in h.iter_mut().enumerate() {
                    *h = $xor(v[i], v[i + 8]);
                }
                if t + 1 == shorter {
                    done = h;
                }
            }
            $split(&h, out);
            if shorter < lanes.steps {
                // The last lane had ended before. What has become of it since is of no use.
                let mut all = [[0; 32]; W];
                $split(&done, &mut all);
                out[n - 1] = all[n - 1];
            }
            $clear();
        }
    };
}
pub(super) use columns;

/// A word of the message, read where it is added: the compiler has too few registers to load
/// them all before, and would store them a second time.
macro_rules! read {
    ($word:expr) => {
        // SAFETY: a reference says that it can be read.
        unsafe { (&raw const $word).read_volatile() }
    };
}
pub(super) use read;

/// All seven rounds, each on the columns of the state and then on its diagonals. `$half` is
/// half a round: G four times, on words that have nothing to do with each other.
macro_rules! seven {
    ($half:ident $($with:ident)*) => {
        seven!(@ $half [$($with)*] 0);
        seven!(@ $half [$($with)*] 1);
        seven!(@ $half [$($with)*] 2);
        seven!(@ $half [$($with)*] 3);
        seven!(@ $half [$($with)*] 4);
        seven!(@ $half [$($with)*] 5);
        seven!(@ $half [$($with)*] 6);
    };
    (@ $half:ident [$($with:ident)*] $r:literal) => {
        $half!($($with)*, $r, [0 4 8 12, 0] [1 5 9 13, 2] [2 6 10 14, 4] [3 7 11 15, 6]);
        $half!($($with)*, $r, [2 7 8 13, 12] [3 4 9 14, 14] [0 5 10 15, 8] [1 6 11 12, 10]);
    };
}
pub(super) use seven;

macro_rules! rounds {
    ($($with:ident)*) => {
        use crate::kernels::columns::{four_g, read, seven};
        use crate::portable::SCHEDULE;
        seven!(four_g $($with)*);
    };
}
pub(super) use rounds;

macro_rules! four_g {
    ($v:ident $m:ident $by:ident $add:ident $xor:ident $ror:ident, $r:literal,
     $([$a:literal $b:literal $c:literal $d:literal, $x:literal])*) => {
        $( $v[$a] = $add($add($v[$a], read!($m[SCHEDULE[$r][$x]])), $v[$b]); )*
        $( $v[$d] = $ror::<16, 16>($xor($v[$d], $v[$a]), &$by); )*
        $( $v[$c] = $add($v[$c], $v[$d]); )*
        $( $v[$b] = $ror::<12, 20>($xor($v[$b], $v[$c]), &$by); )*
        $( $v[$a] = $add($add($v[$a], read!($m[SCHEDULE[$r][$x + 1]])), $v[$b]); )*
        $( $v[$d] = $ror::<8, 24>($xor($v[$d], $v[$a]), &$by); )*
        $( $v[$c] = $add($v[$c], $v[$d]); )*
        $( $v[$b] = $ror::<7, 25>($xor($v[$b], $v[$c]), &$by); )*
    };
}
pub(super) use four_g;

/// The state fills all 16 registers, and there have to be some to calculate in. So words 8
/// and 9 are in memory, `away`, whenever they are not needed, and the masks of the rotations
/// are always. The instructions that need them read them there. The compiler then moves a
/// quarter less to and from memory than if it is left to itself; with one word away, or four,
/// it is more. (The assembly of the crate `blake3` puts word 8 away.)
#[cfg(target_arch = "x86_64")]
macro_rules! rounds_in_16 {
    ($v:ident $($with:ident)*) => {
        use crate::kernels::columns::{four_g_in_16, read, seven, write};
        use crate::portable::SCHEDULE;
        let (mut away8, mut away9) = ($v[8], $v[9]);
        seven!(four_g_in_16 away8 away9 $v $($with)*);
        ($v[8], $v[9]) = (away8, away9);
    };
}
#[cfg(target_arch = "x86_64")]
pub(super) use rounds_in_16;

/// As `read`, so that it is not in a register afterwards.
#[cfg(target_arch = "x86_64")]
macro_rules! write {
    ($place:ident, $word:expr) => {
        // SAFETY: a reference says that it can be written.
        unsafe { (&raw mut $place).write_volatile($word) }
    };
}
#[cfg(target_arch = "x86_64")]
pub(super) use write;

#[cfg(target_arch = "x86_64")]
macro_rules! four_g_in_16 {
    ($away8:ident $away9:ident $v:ident $m:ident $by:ident $add:ident $xor:ident $ror:ident,
     $r:literal,
     [$a0:literal $b0:literal 8 $d0:literal, $x0:literal]
     [$a1:literal $b1:literal 9 $d1:literal, $x1:literal] $($rest:tt)*) => {
        four_g_in_16!(@ $v $m $by $add $xor $ror, SCHEDULE[$r], 0, 0, <16, 16> <12, 20>,
            { [$a0 $b0 $away8 $d0, $x0] [$a1 $b1 $away9 $d1, $x1] } $($rest)*);
        four_g_in_16!(@ $v $m $by $add $xor $ror, SCHEDULE[$r], 1, 1, <8, 24> <7, 25>,
            { [$a0 $b0 $away8 $d0, $x0] [$a1 $b1 $away9 $d1, $x1] } $($rest)*);
    };
    (@ $v:ident $m:ident $by:ident $add:ident $xor:ident $ror:ident, $order:expr,
     $second:literal, $mask:literal, <$dr:literal, $dl:literal> <$br:literal, $bl:literal>,
     { $([$ma:literal $mb:literal $mc:ident $md:literal, $mx:literal])* }
     $([$a:literal $b:literal $c:literal $d:literal, $x:literal])*) => {
        $( $v[$ma] = $add($add($v[$ma], read!($m[$order[$mx + $second]])), $v[$mb]); )*
        $( $v[$a] = $add($add($v[$a], read!($m[$order[$x + $second]])), $v[$b]); )*
        $( $v[$md] = $ror::<$dr, $dl>($xor($v[$md], $v[$ma]), &[read!($by[$mask]); 2]); )*
        $( $v[$d] = $ror::<$dr, $dl>($xor($v[$d], $v[$a]), &[read!($by[$mask]); 2]); )*
        $(
            let c = $add(read!($mc), $v[$md]);
            write!($mc, c);
            $v[$mb] = $ror::<$br, $bl>($xor($v[$mb], c), &$by);
        )*
        $( $v[$c] = $add($v[$c], $v[$d]); )*
        $( $v[$b] = $ror::<$br, $bl>($xor($v[$b], $v[$c]), &$by); )*
    };
}
#[cfg(target_arch = "x86_64")]
pub(super) use four_g_in_16;
