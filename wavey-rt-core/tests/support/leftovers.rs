//! Looks for what a call leaves behind that was made from a secret: on the stack, in the
//! registers and in freed memory. For `tests/handshake_residue.rs` and the test of the same
//! name in `wavey-rt-identity`; the method is `test_support::residue`'s.
//!
//! Every call is made twice, with another secret each time. What differs afterwards was
//! made from it. It may only be a part of what the test says is public, or the address of
//! a block of memory.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::collections::HashSet;
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, PoisonError};
use test_support::registers::left_in_registers;
use test_support::residue::{deeper_than_wiped, left_behind, Left, OF_THE_WIPE};

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

const SIZE: usize = 8 * 1024 * 1024;

/// What the calls allocate, one block after the other: in one test never in the same place
/// again.
#[repr(align(64))]
struct Arena(UnsafeCell<[u8; SIZE]>);
// SAFETY: each block is handed out once, to one thread.
unsafe impl Sync for Arena {}
static ARENA: Arena = Arena(UnsafeCell::new([0; SIZE]));
static USED: AtomicUsize = AtomicUsize::new(0);

/// Where on the stack the call was made whose memory is to come from the arena, or 0.
///
/// No thread-local variable: the call runs in a thread of its own on macOS, where the
/// first use of one allocates memory, and that leaves something else on the stack each
/// time.
static INSIDE: AtomicUsize = AtomicUsize::new(0);

/// About where the stack is now.
#[inline(always)]
fn here() -> usize {
    let mark = 0_u8;
    black_box(&raw const mark) as usize
}

/// Whether this is that call, and not another thread, whose stack is elsewhere.
fn inside() -> bool {
    let from = INSIDE.load(Relaxed);
    from != 0 && (from + 4096).wrapping_sub(here()) < 128 * 1024
}

/// How far down the stack every request for memory goes here, at least. That of glibc does
/// once in a process, when it reads how many processors there are: 1.4 KB further than the
/// call that sets up a key, on x86-64 on 26 December 2026. Which of the calls it is depends on
/// what other threads do, and so did the result of this test.
const ALLOCATOR: usize = 1536;

#[inline(never)]
fn go_down() {
    black_box(&mut [0x5A_u8; ALLOCATOR]);
}

struct Watching;

// SAFETY: memory comes from the system allocator, or it is a part of `ARENA` that nobody
// has had before.
unsafe impl GlobalAlloc for Watching {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        go_down();
        if !inside() {
            return System.alloc(l);
        }
        let room = l.size().next_multiple_of(64);
        assert!(l.align() <= 64);
        let at = USED.fetch_add(room, Relaxed);
        assert!(at + room <= SIZE, "the arena is full");
        let p = ARENA.0.get().cast::<u8>().add(at);
        // Nobody may rely on a fresh block being zero.
        p.write_bytes(0xA5, l.size());
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // What is in a freed block stays there to be looked at.
        if !in_arena(p as usize) {
            System.dealloc(p, l);
        }
    }
}

#[global_allocator]
static ALLOC: Watching = Watching;

fn in_arena(address: usize) -> bool {
    let from = ARENA.0.get() as usize;
    (from..=from + SIZE).contains(&address)
}

/// What is in all blocks that were ever handed out. Only when all have been freed.
fn arena<'a>() -> &'a [[u8; 8]] {
    // SAFETY: nobody uses the memory any more.
    let all: &[u8] = unsafe { &*ARENA.0.get() };
    all[..USED.load(Relaxed)].as_chunks().0
}

/// Makes the arena as it was. Only when all blocks have been freed.
fn forget_arena() {
    // SAFETY: as in `arena`.
    unsafe {
        ARENA
            .0
            .get()
            .cast::<u8>()
            .write_bytes(0, USED.swap(0, Relaxed))
    };
}

// ---------------------------------------------------------------------------
// Looking
// ---------------------------------------------------------------------------

/// Where the memory of a process ends: Linux gives AArch64 48 bits of addresses.
const ADDRESSES: u64 = if cfg!(target_arch = "aarch64") {
    1 << 48
} else {
    1 << 47
};

/// Everything that is public, of all calls so far: every eight bytes in a row of it, and
/// every four.
#[derive(Default)]
pub struct Public {
    words: HashSet<[u8; 8]>,
    halves: HashSet<[u8; 4]>,
}

impl Public {
    pub fn add(&mut self, bytes: &[u8]) {
        fn in_a_row<const N: usize>(bytes: &[u8]) -> impl Iterator<Item = [u8; N]> + '_ {
            bytes.windows(N).map(|w| w.try_into().unwrap())
        }
        self.words.extend(in_a_row(bytes));
        self.halves.extend(in_a_row(bytes));
    }

    /// What `make` puts on the heap is public, too, however it is laid out there: say, a
    /// public key that is kept expanded.
    #[allow(dead_code)]
    pub fn add_memory_of<T>(&mut self, make: impl FnOnce() -> T) {
        let from = USED.load(Relaxed);
        INSIDE.store(here(), Relaxed);
        let made = make();
        INSIDE.store(0, Relaxed);
        let words = arena()[from / 8..].as_flattened().to_vec();
        drop(made);
        self.add(&words);
    }

    /// Whether this half of a word says nothing: it is public, or zero, or what Linux puts
    /// after the registers of x86-64 (the usual rights of protection keys, and `EXPF`).
    fn half(&self, half: [u8; 4]) -> bool {
        half == [0; 4]
            || cfg!(target_arch = "x86_64") && [*b"TUUU", *b"EXPF"].contains(&half)
            || self.halves.contains(&half)
    }

    /// Whether all the bytes that differ are in one public piece of four bytes or more: a
    /// signature of an odd length, say, and next to it what was there both times.
    fn piece(&self, [a, b]: [[u8; 8]; 2]) -> bool {
        let differs = |i: &usize| a[*i] != b[*i];
        let (Some(first), Some(last)) = ((0..8).find(differs), (0..8).rfind(differs)) else {
            return true;
        };
        let known = |piece: &[u8]| {
            let mut fours = piece.windows(4);
            fours.all(|four| self.halves.contains(four))
        };
        (0..=first.min(4)).any(|from| {
            let ends = (last + 1).max(from + 4)..=8;
            ends.into_iter()
                .any(|to| known(&a[from..to]) && known(&b[from..to]))
        })
    }

    /// Whether each of the two words is an address or a number below 2^17, or has halves
    /// that say nothing or that are the same in both. Or the two are less than 2^17 apart:
    /// a loop of this test over its results may count that way, and copying a result
    /// leaves how far it is from one place to the other.
    fn explains(&self, left: &Left) -> bool {
        let halves = left.bytes.map(|w| {
            let [a, b, c, d, e, f, g, h] = w;
            [[a, b, c, d], [e, f, g, h]]
        });
        let [[a0, a1], [b0, b1]] = halves;
        let same = [a0 == b0, a1 == b1];
        let [a, b] = left.bytes.map(u64::from_le_bytes);
        let apart = a.wrapping_sub(b).min(b.wrapping_sub(a));
        apart < 1 << 17
            || self.piece(left.bytes)
            || halves.iter().zip(left.bytes).all(|(word, bytes)| {
                let number = u64::from_le_bytes(bytes);
                number < 1 << 17
                    || (1 << 32..ADDRESSES).contains(&number)
                    || word.iter().zip(same).all(|(h, same)| same || self.half(*h))
            })
    }

    #[track_caller]
    fn check(&self, what: &str, place: &str, left: Vec<Left>) {
        let secret: Vec<_> = left.iter().filter(|l| !self.explains(l)).collect();
        println!(
            "{what}, {place}: {} words differ, {} of them are not public",
            left.len(),
            secret.len()
        );
        if !cfg!(debug_assertions) {
            assert!(secret.is_empty(), "{what}, {place}: {secret:#?}");
        }
    }
}

/// Two secrets, no two parts of which are alike: pre-shared keys, or what keys are made
/// from.
pub fn psks() -> [[u8; 40]; 2] {
    [3, 7].map(|n| std::array::from_fn(|i| (i * 151 + n * 89 + i * i * 3 + 1) as u8))
}

/// How often `left_behind` and `left_in_registers` make a call together, at the most.
const CALLS: usize = 24;

/// Looks at what `call` leaves on the stack and in the registers, and then at what
/// dropping its result does. `public` says what of a result is no secret.
///
/// `wiped` is a little less than what the call overwrites of the stack when it is done: it
/// must not have gone deeper, whatever it has left there. 0 if it overwrites nothing.
#[track_caller]
pub fn check<T>(
    what: &str,
    wiped: usize,
    mut call: impl FnMut(&[u8; 40]) -> T,
    public: impl Fn(&T, &mut Public),
) {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    // Another test may have failed before it got to this.
    forget_arena();

    // Some things are only done the first time, as finding out what this processor can do.
    drop(call(&psks()[0]));

    if wiped > 0 {
        // Kept, as dropping them would write to the same place.
        let mut made = Vec::with_capacity(CALLS);
        let deeper = deeper_than_wiped(wiped, || made.push(call(&psks()[0])));
        println!("{what}, stack: {deeper:?} bytes used below what is wiped");
        assert!(
            cfg!(debug_assertions) || deeper.is_some_and(|n| n <= OF_THE_WIPE),
            "{what} goes deeper than it wipes: {deeper:?}"
        );
    }

    let mut made: Vec<T> = Vec::with_capacity(CALLS);
    let mut one = |psk: &[u8; 40]| {
        // A call that refuses at once leaves most registers as they are. What was in them
        // before is not the call's: on AArch64 it was the number of another thread, now and
        // then.
        secret_bytes::wipe_registers();
        INSIDE.store(here(), Relaxed);
        let result = call(psk);
        INSIDE.store(0, Relaxed);
        assert!(made.len() < CALLS);
        made.push(result);
    };
    let stack = left_behind(psks(), &mut one);
    let registers = left_in_registers(psks(), &mut one);
    let mut known = Public::default();
    for result in &made {
        public(result, &mut known);
    }
    known.check(what, "stack", stack);
    known.check(what, "registers", registers);

    let dropped = format!("dropping what came of {what}");
    while made.len() < CALLS {
        INSIDE.store(here(), Relaxed);
        let result = call(&psks()[0]);
        INSIDE.store(0, Relaxed);
        public(&result, &mut known);
        made.push(result);
    }
    let mut one = |_: &[u8; 40]| {
        // Dropping may do nothing at all. Then this test's own registers are looked at.
        let result = made.pop().expect("one for each call");
        secret_bytes::wipe_registers();
        drop(result);
    };
    let stack = left_behind(psks(), &mut one);
    let registers = left_in_registers(psks(), &mut one);
    drop(made);
    known.check(&dropped, "stack", stack);
    known.check(&dropped, "registers", registers);

    // What is in the memory now that all of it has been freed.
    // (Where one block is kept in another says nothing either.)
    let nothing =
        |w: &[u8; 8]| [[0; 8], [0xA5; 8]].contains(w) || in_arena(usize::from_ne_bytes(*w));
    let not_zero = arena().iter().filter(|w| !nothing(w));
    let secret = not_zero
        .clone()
        .filter(|w| !known.words.contains(*w))
        .count();
    println!(
        "{what}, {} bytes of memory: {} words are not zero, {secret} of them are not public",
        8 * arena().len(),
        not_zero.count(),
    );
    if secret > 0 {
        let show = arena().iter().enumerate();
        let show = show.filter(|(_, w)| !nothing(w) && !known.words.contains(*w));
        for (at, word) in show.take(12) {
            println!("  at {}: {}", 8 * at, test_support::hex(word));
        }
    }
    forget_arena();
    if !cfg!(debug_assertions) {
        assert_eq!(secret, 0, "{what}: words left in freed memory");
    }
}
