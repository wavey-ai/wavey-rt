//! A chain of blocks in general registers: for processors of the family of Zen 5, and for
//! those without SSE4.1.
//!
//! The words of a state depend on each other in such a way that 168 instructions have to
//! come one after the other, twelve in each half of a round. What limits a chain is how long
//! each of them takes, not how many there are. On Zen 5 an addition, a rotation or an
//! exclusive or takes two cycles in a vector and one in a general register, of which it can
//! do six at once: with this code a block takes 200 cycles there, with vectors 335.
//!
//! What is to be had depends on what the compiler does with 16 words of state and 15 registers:
//!
//! * Two of the state's words, `c1` and `c3`, are put away on the stack by hand while the
//!   round does not need them. Left to itself the compiler moves twice as many.
//! * The words of the message are read where they are added, by the same instruction. The
//!   compiler would load all of them first and then store them again elsewhere, for want of
//!   registers. It may not if the reads are volatile.
//! * Two calls of G are interleaved, as the processor looks only so far ahead.

use super::{clear, load, quarters, Tail};
use crate::kernels::Flags;
use crate::portable::{IV, SCHEDULE};
use crate::{Cv, BLOCK_LEN};
use core::arch::x86_64::__m128i;
use core::mem::MaybeUninit;
use secret_bytes::wipe;

/// The message, for the instructions that add its words.
#[repr(align(16))]
struct Message([u32; 16]);

/// See [`crate::kernels::Kernel::chain`].
///
/// # Safety
///
/// As there. No instructions are needed that an x86-64 processor could lack.
#[inline(never)]
#[target_feature(enable = "sse2")]
pub(in crate::kernels) unsafe fn chain(
    cv: &Cv,
    mut input: &[u8],
    counter: u64,
    flags: Flags,
    out: *mut u8,
) {
    static FIRST: [u32; 8] = IV;
    /// A word, read from memory by the instruction that needs it.
    macro_rules! read {
        ($word:expr) => {
            // SAFETY: a reference says that it can be read.
            unsafe { (&raw const $word).read_volatile() }
        };
    }
    macro_rules! put_away {
        ($word:expr, $value:ident) => {
            // SAFETY: a variable says that it can be written.
            unsafe { (&raw mut $word).write_volatile($value) }
        };
    }
    /// Two times G, on words that have nothing to do with each other.
    macro_rules! g2 {
        ($m:ident, $r:literal, $i:literal, $a:ident $b:ident $c:ident $d:ident, $e:ident $f:ident $g:ident $h:ident) => {
            $a = $a
                .wrapping_add(read!($m.0[SCHEDULE[$r][$i]]))
                .wrapping_add($b);
            $e = $e
                .wrapping_add(read!($m.0[SCHEDULE[$r][$i + 2]]))
                .wrapping_add($f);
            $d = ($d ^ $a).rotate_right(16);
            $h = ($h ^ $e).rotate_right(16);
            $c = $c.wrapping_add($d);
            $g = $g.wrapping_add($h);
            $b = ($b ^ $c).rotate_right(12);
            $f = ($f ^ $g).rotate_right(12);
            $a = $a
                .wrapping_add(read!($m.0[SCHEDULE[$r][$i + 1]]))
                .wrapping_add($b);
            $e = $e
                .wrapping_add(read!($m.0[SCHEDULE[$r][$i + 3]]))
                .wrapping_add($f);
            $d = ($d ^ $a).rotate_right(8);
            $h = ($h ^ $e).rotate_right(8);
            $c = $c.wrapping_add($d);
            $g = $g.wrapping_add($h);
            $b = ($b ^ $c).rotate_right(7);
            $f = ($f ^ $g).rotate_right(7);
        };
    }

    let mut tail = Tail(MaybeUninit::uninit());
    let tail = tail.of(input);
    let mut m = Message([0; 16]);
    // From here on somebody else might look at it, for all the compiler knows: so it has to
    // be written as a whole, and not word by word to wherever there is room.
    wipe(&mut m.0);
    let mut away = [0; 2];
    let mut h = crate::portable::words::<8>(cv);
    let mut flag = flags.every() | flags.first();
    loop {
        let whole = input.first_chunk::<BLOCK_LEN>();
        let rest = input.get(BLOCK_LEN..).unwrap_or(&[]);
        let block = quarters::<4>(whole.unwrap_or(tail));
        for (words, part) in m.0.as_chunks_mut::<4>().0.iter_mut().zip(block) {
            // Four stores, whatever the processor could do at once: one that goes over the end
            // of a cache line keeps the words waiting that are read from it.
            // SAFETY: there is room for 16 bytes, aligned to 16.
            unsafe {
                words
                    .as_mut_ptr()
                    .cast::<__m128i>()
                    .write_volatile(load(part))
            };
        }
        if rest.is_empty() {
            flag |= flags.last();
        }

        let [mut a0, mut a1, mut a2, mut a3, mut b0, mut b1, mut b2, mut b3] = h;
        // Not as constants: added to something else, the compiler would add them last.
        let (mut c0, mut c1) = (read!(FIRST[0]), read!(FIRST[1]));
        let (mut c2, mut c3) = (read!(FIRST[2]), read!(FIRST[3]));
        let (mut d0, mut d1) = (counter as u32, (counter >> 32) as u32);
        let (mut d2, mut d3) = (input.len().min(BLOCK_LEN) as u32, flag);
        put_away!(away[1], c3);
        macro_rules! round {
            ($r:literal) => {
                g2!(m, $r, 0, a0 b0 c0 d0, a1 b1 c1 d1);
                put_away!(away[0], c1);
                c3 = read!(away[1]);
                g2!(m, $r, 4, a2 b2 c2 d2, a3 b3 c3 d3);
                g2!(m, $r, 8, a0 b1 c2 d3, a1 b2 c3 d0);
                if $r < 6 {
                    put_away!(away[1], c3);
                }
                c1 = read!(away[0]);
                g2!(m, $r, 12, a2 b3 c0 d1, a3 b0 c1 d2);
            };
        }
        round!(0);
        round!(1);
        round!(2);
        round!(3);
        round!(4);
        round!(5);
        round!(6);
        h = [
            a0 ^ c0,
            a1 ^ c1,
            a2 ^ c2,
            a3 ^ c3,
            b0 ^ d0,
            b1 ^ d1,
            b2 ^ d2,
            b3 ^ d3,
        ];

        if rest.is_empty() {
            if flags.wide() {
                let before = crate::portable::words::<8>(cv);
                let mut upper = [c0, c1, c2, c3, d0, d1, d2, d3];
                for (word, before) in upper.iter_mut().zip(before) {
                    *word ^= before;
                }
                // SAFETY: the caller says that there is room for 64 bytes, and that this is
                // the only block.
                unsafe { out.add(32).cast::<[u32; 8]>().write_unaligned(upper) };
            }
            break;
        }
        input = rest;
        flag = flags.every();
    }
    // SAFETY: the caller says that there is room for 32 bytes.
    unsafe { out.cast::<[u32; 8]>().write_unaligned(h) };
    clear::after_general();
}
