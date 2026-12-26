//! The kernels: which there are, which of them the processor can run, and which is used for
//! what.
//!
//! A kernel is two things. `Kernel::chain` compresses blocks one after the other, as one
//! chunk needs it: 1024 bytes and less are nothing else. `Kernel::side_by_side` takes several
//! chunks, or several parent nodes, at once; which code does that depends on how many there
//! are.
//!
//! | Kernel | A chain | Side by side |
//! |---|---|---|
//! | `Portable` | `portable.rs` | |
//! | `Scalar` (x86-64) | general registers | |
//! | `Sse41` | rows of the state in vectors | 3 or 4 in columns |
//! | `Avx2` | the same | 2 to 4 in rows, 5 to 8 in columns |
//! | `Avx512` | the same with `vprord` | 2 to 8 in rows, 9 to 16 in columns |
//! | `Avx512Scalar` | general registers | the same |
//! | `Neon` | `portable.rs` | 3 or 4 in columns |
//!
//! Which one it is is found out once, and is no secret; nothing that is hashed changes which
//! instructions run, only how long it is.
//!
//! # Frames
//!
//! What a kernel leaves on the stack is overwritten when it has returned, by another function
//! with the same caller. For that both have to be functions of their own in the machine code
//! too. A kernel that has become a part of its caller leaves what it leaves in the frame of
//! that, and a wipe that has become one overwrites a part of that frame, and nothing below it.
//!
//! `#[inline(never)]` sees to that, but not next to `#[target_feature]`: Rust 1.92 then says it
//! to LLVM only for calls from functions that have the features by the same attribute. Where the
//! whole program is built for the instructions (`-C target-cpu`) nothing else is in the way, and
//! wipes did become parts of their callers (26 December 2026). The nightly of 23 December 2026
//! does not do this. So everything here that has to have its frame is called through a function
//! without features: see `frames!`.

// What is there for the vectors is of no use where there are none.
#![cfg_attr(
    not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )),
    allow(dead_code, unused_variables)
)]

use crate::{portable, Cv, Mode, BLOCK_LEN};
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod clear;
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_endian = "little")
))]
mod columns;

/// Functions that are never inlined, in any build, for code that needs instructions which not
/// every processor has: see "Frames" above. Each is one jump, or, where the whole program is
/// built for the instructions, that code itself.
///
/// # Safety
///
/// As for the code that is called, and the processor has its instructions.
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_endian = "little")
))]
macro_rules! frames {
    ($($name:ident $(<$S:ident>)? ($($arg:ident: $t:ty),*) = $code:path;)*) => {$(
        #[inline(never)]
        pub(super) unsafe fn $name $(<const $S: usize>)? ($($arg: $t),*) {
            // SAFETY: as the caller says.
            unsafe { $code($($arg),*) }
        }
    )*};
}

#[cfg(target_arch = "x86_64")]
mod x86;

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod arm;

/// The flags of the blocks of a chain, and how much comes out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Flags {
    every: u8,
    first: u8,
    last: u8,
    wide: bool,
}

impl Flags {
    /// `every` block has the flags of the mode; the `first` and the `last` have others besides.
    #[inline(always)]
    pub(crate) const fn new(every: u8, first: u8, last: u8) -> Self {
        Self {
            every,
            first,
            last,
            wide: false,
        }
    }

    #[inline(always)]
    pub(crate) fn every(self) -> u32 {
        u32::from(self.every)
    }

    #[inline(always)]
    pub(crate) fn first(self) -> u32 {
        u32::from(self.first)
    }

    #[inline(always)]
    pub(crate) fn last(self) -> u32 {
        u32::from(self.last)
    }

    /// All 64 bytes of the output are wanted, not only the chaining value.
    #[inline(always)]
    pub(crate) fn wide(self) -> bool {
        self.wide
    }
}

/// Several chains of blocks with the same key, which do not depend on each other: the chunks
/// of an input, or parent nodes, of one block each. The last may be shorter.
pub(crate) struct Lanes<'a> {
    pub(crate) key: &'a Cv,
    input: &'a [u8],
    /// How many chains.
    count: usize,
    /// How many blocks each has, but the last.
    steps: usize,
    /// How many the last has, and how many of them are whole blocks.
    last: usize,
    last_whole: usize,
    /// The counter of the first lane, and how much more it is for each of the next.
    counter: u64,
    counts: bool,
    flags: Flags,
    /// The last block of the last lane, with zeroes behind, if it is not a whole one.
    padded: [u8; BLOCK_LEN],
}

impl<'a> Lanes<'a> {
    /// The lanes have `steps` blocks each, a power of two, and the last what is left of
    /// `input`. `counter` is `None` for parent nodes: it is zero for all.
    #[inline]
    pub(crate) fn new(
        key: &'a Cv,
        input: &'a [u8],
        steps: usize,
        counter: Option<u64>,
        flags: Flags,
    ) -> Self {
        assert!(!input.is_empty() && steps.is_power_of_two() && !flags.wide);
        let (whole, rest) = input.as_chunks::<BLOCK_LEN>();
        let mut padded = [0; BLOCK_LEN];
        if !rest.is_empty() {
            padded[..rest.len()].copy_from_slice(rest);
        }
        let blocks = whole.len() + usize::from(!rest.is_empty());
        let count = ((blocks - 1) >> steps.trailing_zeros()) + 1;
        let before = (count - 1) * steps;
        Self {
            key,
            input,
            count,
            steps,
            last: blocks - before,
            last_whole: whole.len() - before,
            counter: counter.unwrap_or(0),
            counts: counter.is_some(),
            flags,
            padded,
        }
    }

    /// Where lane `j` begins. One that does not exist is the first again.
    #[inline(always)]
    fn start(&self, j: usize) -> *const u8 {
        let start = if j < self.count { j * self.steps } else { 0 };
        self.input.as_ptr().wrapping_add(start * BLOCK_LEN)
    }

    /// Has the last lane read from the block that was made for its end, if it is time for
    /// that in step `t`: also when there is nothing more to do in it. To be called for each
    /// step, before [`Self::block`].
    #[inline(always)]
    fn mind_the_end(&self, starts: &mut [*const u8], t: usize) {
        if t >= self.last_whole {
            starts[self.count - 1] = self.padded.as_ptr().wrapping_sub(t * BLOCK_LEN);
        }
    }

    /// Block `t` of each of the lanes that begin at `starts`.
    ///
    /// # Safety
    ///
    /// `starts` are what [`Self::start`] returned and [`Self::mind_the_end`], called for this
    /// step, has left of it; there is more than one lane; and `t` is less than `steps`.
    #[inline(always)]
    unsafe fn blocks<const L: usize>(
        &self,
        starts: &[*const u8; L],
        t: usize,
    ) -> [&[u8; BLOCK_LEN]; L] {
        let mut blocks = [&self.padded; L];
        for (block, start) in blocks.iter_mut().zip(starts) {
            // SAFETY: all lanes but the last have `steps` whole blocks in `input`; those that
            // do not exist are the first, which is not the last. The last has `last_whole`
            // there, and from then on this is `padded`.
            *block = unsafe { &*start.wrapping_add(t * BLOCK_LEN).cast() };
        }
        blocks
    }

    #[inline(always)]
    fn counter(&self, j: usize) -> u64 {
        self.counter
            .wrapping_add(if self.counts { j as u64 } else { 0 })
    }

    /// The flags of block `t` of any lane but the last. Those blocks are whole.
    #[inline(always)]
    fn flags(&self, t: usize) -> u32 {
        self.flags_if(t == 0, t + 1 == self.steps)
    }

    #[inline(always)]
    fn flags_if(&self, first: bool, last: bool) -> u32 {
        let mut flags = self.flags.every();
        if first {
            flags |= self.flags.first();
        }
        if last {
            flags |= self.flags.last();
        }
        flags
    }

    /// Lengths and flags in the step in which the last lane has its last block: those of all
    /// others, and its own.
    #[inline(always)]
    fn ending(&self) -> [(u32, u32); 2] {
        let len = self.input.len() - ((self.count - 1) * self.steps + self.last - 1) * BLOCK_LEN;
        [
            (BLOCK_LEN as u32, self.flags(self.last - 1)),
            (len as u32, self.flags_if(self.last == 1, true)),
        ]
    }
}

impl Drop for Lanes<'_> {
    #[inline]
    fn drop(&mut self) {
        secret_bytes::wipe(&mut self.padded);
    }
}

/// See the table above.
///
/// Whoever has one got it from [`Kernel::detected`] or [`Kernel::available`]: that is why the
/// processor has the instructions of it, and why the field is private.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kernel(Which);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Which {
    /// The code that every processor can run.
    Portable = 1,
    /// Blocks in the general registers of x86-64.
    #[cfg(target_arch = "x86_64")]
    Scalar,
    /// Vectors of 128 bits.
    #[cfg(target_arch = "x86_64")]
    Sse41,
    /// Vectors of 256 bits for several chunks.
    #[cfg(target_arch = "x86_64")]
    Avx2,
    /// Vectors of 512 bits for several chunks, and `vprord`.
    #[cfg(target_arch = "x86_64")]
    Avx512,
    /// The same, but a chain is in general registers: for processors on which an instruction
    /// takes a cycle there and two in a vector.
    #[cfg(target_arch = "x86_64")]
    Avx512Scalar,
    /// Vectors of 128 bits for several chunks.
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    Neon,
}

/// What [`Kernel::detected`] found, or 0.
static DETECTED: AtomicU8 = AtomicU8::new(0);

impl Kernel {
    /// The best one for this processor; found out once.
    #[inline(always)]
    pub fn detected() -> Self {
        match DETECTED.load(Relaxed) {
            0 => Self::detect(),
            // SAFETY: only `detect` stores anything, and that is one of them.
            which => Self(unsafe { core::mem::transmute::<u8, Which>(which) }),
        }
    }

    #[cold]
    fn detect() -> Self {
        let kernel = *Self::available().last().expect("there is one");
        DETECTED.store(kernel.0 as u8, Relaxed);
        kernel
    }

    /// All that this processor can run, the best last.
    #[must_use]
    pub fn available() -> Vec<Self> {
        use Which::*;
        #[allow(unused_mut)]
        let mut all = vec![Portable];
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::is_x86_feature_detected as has;
            all.push(Scalar);
            if has!("sse4.1") {
                all.push(Sse41);
            }
            if has!("sse4.1") && has!("avx2") {
                all.push(Avx2);
            }
            if has!("sse4.1") && has!("avx2") && has!("avx512f") && has!("avx512vl") {
                all.extend(if two_cycles_in_vectors() {
                    [Avx512, Avx512Scalar]
                } else {
                    [Avx512Scalar, Avx512]
                });
            }
        }
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        if std::arch::is_aarch64_feature_detected!("neon") {
            all.push(Neon);
        }
        all.into_iter().map(Self).collect()
    }

    /// Compresses the blocks of `input`, the last of which may be shorter, one after the
    /// other, starting from `cv`, and writes the first 32 bytes that come out to `out`.
    /// An `input` of no bytes is one block.
    ///
    /// Leaves words of what it worked on in its frame on the stack, but not in the registers.
    #[inline(always)]
    pub(crate) fn chain(self, cv: &Cv, input: &[u8], counter: u64, flags: Flags, out: &mut Cv) {
        debug_assert!(!flags.wide);
        // SAFETY: `out` is 32 bytes.
        unsafe { self.run(cv, input, counter, flags, out.as_mut_ptr()) }
    }

    /// The same for one block, with all 64 bytes that come out.
    #[inline(always)]
    pub(crate) fn wide(
        self,
        cv: &Cv,
        block: &[u8],
        counter: u64,
        flags: Flags,
        out: &mut [u8; 64],
    ) {
        assert!(block.len() <= BLOCK_LEN);
        let flags = Flags {
            wide: true,
            ..flags
        };
        // SAFETY: `out` is 64 bytes, and it is one block.
        unsafe { self.run(cv, block, counter, flags, out.as_mut_ptr()) }
    }

    /// # Safety
    ///
    /// 32 bytes can be written at `out`; if the output is to be wide, 64, and `input` is
    /// not more than one block then.
    #[inline(always)]
    unsafe fn run(self, cv: &Cv, input: &[u8], counter: u64, flags: Flags, out: *mut u8) {
        // SAFETY: the processor has the instructions, as said at `Kernel`; and as the caller says.
        unsafe {
            match self.0 {
                Which::Portable => portable_chain(cv, input, counter, flags, out),
                #[cfg(target_arch = "x86_64")]
                Which::Scalar | Which::Avx512Scalar => {
                    x86::chain_scalar(cv, input, counter, flags, out)
                }
                #[cfg(target_arch = "x86_64")]
                Which::Sse41 | Which::Avx2 => x86::chain_sse41(cv, input, counter, flags, out),
                #[cfg(target_arch = "x86_64")]
                Which::Avx512 => x86::chain_avx512(cv, input, counter, flags, out),
                #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
                Which::Neon => portable_chain(cv, input, counter, flags, out),
            }
        }
    }

    /// Overwrites what [`Self::chain`] or [`Self::two_blocks`] has left on the stack, called by
    /// the function that has called that: `secret_bytes::wipe_stack` for few bytes, with the
    /// largest vectors there are and without a call of `memset`. That would take longer than
    /// this and the output.
    ///
    /// Where this is the last thing in a function, the compiler gives up the frame of that and
    /// jumps to the wipe, so that the zeroes begin where the frame began. That is wanted: the
    /// frame of `derive_two` has the key in it in some builds. But the frame has to be a
    /// small one. So every function that is called from outside and ends with this is
    /// `#[inline(never)]`. Until 26 December 2026 they were not, and as a part of a caller with
    /// a table of 1 kB, say, they left words on the stack that depend on the key or the input.
    #[inline(always)]
    pub(crate) fn wipe_stack(self) {
        match self.0 {
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the processor has the instructions, as said at `Kernel`.
            Which::Avx512 | Which::Avx512Scalar => unsafe { x86::wipe_stack_by_zmm() },
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the same.
            Which::Avx2 => unsafe { x86::wipe_stack_by_ymm() },
            _ => wipe_stack(),
        }
    }

    /// How many of `lanes` lanes, the last of which has `last` blocks and the others
    /// `steps`, to take next: 1 is for [`Self::chain`], and more for [`Self::side_by_side`].
    #[inline(always)]
    pub(crate) fn takes(self, lanes: usize, steps: usize, last: usize) -> usize {
        let _ = (steps, last);
        match self.0 {
            Which::Portable => 1,
            #[cfg(target_arch = "x86_64")]
            Which::Scalar => 1,
            #[cfg(target_arch = "x86_64")]
            Which::Sse41 => {
                if lanes < 3 {
                    1
                } else {
                    lanes.min(4)
                }
            }
            #[cfg(target_arch = "x86_64")]
            Which::Avx2 => lanes.min(8),
            #[cfg(target_arch = "x86_64")]
            Which::Avx512 => lanes.min(16),
            // A step side by side takes as long as five thirds of a block alone.
            #[cfg(target_arch = "x86_64")]
            Which::Avx512Scalar => {
                if lanes == 2 && 3 * (steps + last) <= 5 * steps {
                    1
                } else {
                    lanes.min(16)
                }
            }
            #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
            Which::Neon => {
                if lanes < 3 {
                    1
                } else {
                    lanes.min(4)
                }
            }
        }
    }

    /// Compresses each lane into the entry of `out` with its number. There must be as many
    /// as [`Self::takes`] said, and more than one.
    ///
    /// Leaves words of what it worked on in its frame on the stack, but not in the registers.
    pub(crate) fn side_by_side(self, lanes: &Lanes, out: &mut [Cv]) {
        #[cfg(target_arch = "x86_64")]
        let n = lanes.count;
        // SAFETY: the processor has the instructions, as said at `Kernel`.
        #[allow(unused_unsafe)]
        unsafe {
            match self.0 {
                #[cfg(target_arch = "x86_64")]
                Which::Sse41 => x86::four(lanes, out),
                #[cfg(target_arch = "x86_64")]
                Which::Avx2 if n <= 2 => x86::few_avx2::<1>(lanes, out),
                #[cfg(target_arch = "x86_64")]
                Which::Avx2 if n <= 4 => x86::few_avx2::<2>(lanes, out),
                #[cfg(target_arch = "x86_64")]
                Which::Avx2 => x86::eight(lanes, out),
                #[cfg(target_arch = "x86_64")]
                Which::Avx512 | Which::Avx512Scalar if n <= 4 => x86::few_avx512::<1>(lanes, out),
                #[cfg(target_arch = "x86_64")]
                Which::Avx512 | Which::Avx512Scalar if n <= 8 => x86::few_avx512::<2>(lanes, out),
                #[cfg(target_arch = "x86_64")]
                Which::Avx512 | Which::Avx512Scalar => x86::sixteen(lanes, out),
                #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
                Which::Neon => arm::four(lanes, out),
                _ => unreachable!("{self:?} takes one after the other"),
            }
        }
    }

    /// Compresses two whole blocks that have nothing to do with each other, each into its
    /// own `out`: chains of one block. Together where there are vectors for both, which is not
    /// much more work than one.
    ///
    /// Leaves words of what it worked on in its frame on the stack, but not in the registers.
    #[inline(always)]
    pub(crate) fn two_blocks(
        self,
        key: &Cv,
        blocks: [&[u8; BLOCK_LEN]; 2],
        flags: Flags,
        out: [&mut Cv; 2],
    ) {
        match self.0 {
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the processor has the instructions, as said at `Kernel`.
            Which::Avx2 => unsafe { x86::two_blocks_avx2(key, blocks, flags, out) },
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the same.
            Which::Avx512 | Which::Avx512Scalar => unsafe {
                x86::two_blocks_avx512(key, blocks, flags, out);
            },
            _ => {
                for (block, out) in blocks.into_iter().zip(out) {
                    self.chain(key, block, 0, flags, out);
                }
            }
        }
    }
}

/// [`crate::keyed_hash`] with a kernel that is not the one that would be used, and output of
/// any length: for the tests.
#[inline(never)]
pub fn keyed_hash(kernel: Kernel, key: &[u8; 32], input: &[u8], out: &mut [u8]) {
    crate::one_shot(kernel, key, Mode::KEYED_HASH, input, out);
}

/// The same with a [`crate::Hasher`], which gets `input` in pieces of `piece` bytes.
pub fn keyed_hash_by(kernel: Kernel, key: &[u8; 32], input: &[u8], piece: usize, out: &mut [u8]) {
    let mut hasher = crate::Hasher::keyed(key);
    for piece in input.chunks(piece) {
        hasher.update_with(kernel, piece);
    }
    hasher.finalize_with(kernel, out);
}

/// The same for [`crate::DeriveKey::derive_two`], with the key that is made of the context.
#[inline(never)]
pub fn derive_two(kernel: Kernel, key: &[u8; 32], material: [&[u8; 64]; 2], keys: [&mut Cv; 2]) {
    crate::two(kernel, key, material, keys);
}

/// Whether the simplest instructions on vectors take two cycles each, and not one, as on
/// AMD's family 1Ah: Zen 5, on which it was measured, and Zen 6, on which it was not.
#[cfg(target_arch = "x86_64")]
fn two_cycles_in_vectors() -> bool {
    use core::arch::x86_64::__cpuid;
    // SAFETY: every x86-64 processor has `cpuid`, and these two leaves. (The compiler of today
    // does not need to be told, that of Rust 1.92 does.)
    #[allow(unused_unsafe)]
    let (vendor, version) = unsafe { (__cpuid(0), __cpuid(1).eax) };
    let name = [vendor.ebx, vendor.edx, vendor.ecx].map(u32::to_le_bytes);
    let family = (version >> 8 & 0xF) + (version >> 20 & 0xFF);
    name.as_flattened() == b"AuthenticAMD" && family == 0x1A
}

/// Zeroes in 1024 bytes of the stack, right below what the caller has to keep: more than any
/// kernel needs for a chain, or for two blocks at once. A build for speed needs a third of it,
/// and one for size four fifths.
///
/// They are written in pieces for which the compiler does not call `memset`, and nearly all of
/// them to multiples of 64. A store that is in two lines of the cache takes twice as long, and
/// else it would be chance, where the stack is in this run of the program, whether that is none
/// of them or half. (The variable itself must not be aligned: then there may be a gap above it,
/// and that is where the frame was that is to be overwritten. For the same reason it is eight
/// bytes longer on x86-64, where the return address is above it, as in
/// `secret_bytes::wipe_stack`: a frame is a multiple of 16 with that.)
#[inline(always)]
fn wipe_below() {
    type Piece = MaybeUninit<[u64; 16]>;
    const { assert!(size_of::<Piece>() == 128) };
    const N: usize = 1024 / 128;
    const MORE: usize = cfg!(target_arch = "x86_64") as usize;
    #[repr(C)]
    struct Below([Piece; N], [u64; MORE]);
    let mut below = MaybeUninit::<Below>::uninit();
    let start = below.as_mut_ptr().cast::<u8>();
    let to_aligned = 64 - start.addr() % 64;
    // SAFETY: all of it is in `below`: `to_aligned` is not more than 64, so that the last of
    // the aligned pieces ends 64 bytes before the end at the latest, and the piece at the very
    // end begins before that. An address of numbers of 64 bits is a multiple of 8, and so is
    // that of every piece. Only one is borrowed at a time.
    unsafe {
        secret_bytes::wipe(&mut *start.cast::<MaybeUninit<[u64; 8]>>());
        for i in 0..N - 1 {
            secret_bytes::wipe(&mut *start.add(to_aligned + 128 * i).cast::<Piece>());
        }
        secret_bytes::wipe(&mut *start.add(size_of::<Below>() - 128).cast::<Piece>());
    }
}

/// See [`Kernel::wipe_stack`].
#[inline(never)]
fn wipe_stack() {
    wipe_below();
}

/// See [`Kernel::chain`].
///
/// # Safety
///
/// As for [`Kernel::run`].
#[inline(never)]
unsafe fn portable_chain(cv: &Cv, mut input: &[u8], counter: u64, flags: Flags, out: *mut u8) {
    let mut h = *cv;
    let mut flag = flags.every() | flags.first();
    loop {
        let len = input.len().min(BLOCK_LEN);
        let (now, rest) = input.split_at(len);
        if rest.is_empty() {
            flag |= flags.last();
        }
        let mut block = [0; BLOCK_LEN];
        block[..len].copy_from_slice(now);
        let v = portable::compress(&h, &block, counter, len as u32, flag);
        if flags.wide() {
            let all: [[u8; 4]; 16] = v.map(u32::to_le_bytes);
            // SAFETY: the caller says that there is room for 64 bytes.
            unsafe { out.cast::<[[u8; 4]; 16]>().write_unaligned(all) };
            break;
        }
        h = portable::chaining_value(&v);
        if rest.is_empty() {
            // SAFETY: the caller says that there is room for 32 bytes.
            unsafe { out.cast::<Cv>().write_unaligned(h) };
            break;
        }
        input = rest;
        flag = flags.every();
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: every system for AArch64 that has a standard library needs NEON.
    unsafe {
        clear::after_portable();
    }
    #[cfg(not(target_arch = "aarch64"))]
    secret_bytes::wipe_registers();
}
