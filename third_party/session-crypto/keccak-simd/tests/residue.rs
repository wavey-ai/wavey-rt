//! What is left on the stack: nothing that was made from the input. Run it with
//! `--release`, and also without LTO (`CARGO_PROFILE_RELEASE_LTO=off`), which gives
//! the kernels larger frames: `tools/check.sh` does both.
//!
//! Every case ends with the operation that it is about. What comes after an operation
//! can write over what it left, and wipe the same part of the stack again.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]

use core::array::from_fn;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use keccak_simd::{
    sha3_256, sha3_256_batch, sha3_512, sha3_512_batch, shake128, shake128_batch, shake256,
    shake256_batch, Sha3_256, Sha3_512, Shake128, Shake256, Shake256Batch, State, XofBatch,
    SHAKE128_RATE, SHAKE256_RATE,
};
use std::hint::black_box;
use test_support::residue::{after_a_table, left_behind, Left};

/// The longest input here: an encapsulation key of ML-KEM-768.
const LONGEST: usize = 1184;
type Secret = [u8; LONGEST];

/// Different in every word, or the same word of two lanes could not be told apart
/// from one that is public.
fn secrets() -> [Secret; 2] {
    [1u64, 0xDEAD_BEEF].map(|mut x| {
        from_fn(|_| {
            x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29) ^ 0x55;
            (x >> 13) as u8
        })
    })
}

fn part<const L: usize>(secret: &Secret, at: usize) -> &[u8; L] {
    secret[at..].first_chunk().expect("a shorter part")
}

/// How much further down the stack `call` went than the bytes that it wiped at its end,
/// which are more than `wiped`; `None` if there are not as many zeroes in a row where it
/// stopped. A few bytes, up to [`OF_THE_WIPE`], are of the function that wipes.
///
/// The first time the stack is painted before the call, the second time nothing is done,
/// which leaves it all zeroes: what `left_behind` returns is then every word that is not
/// zero after the call, and those with paint were never written to.
fn deeper_than_wiped(wiped: usize, mut call: impl FnMut()) -> Option<usize> {
    const PAINT: [u8; 8] = [0xA5; 8];
    #[inline(never)]
    fn paint() {
        black_box(&mut [PAINT; 3 * 1024]);
    }
    // The first use of the library finds out what the processor has.
    call();
    let left = left_behind([true, false], |now| {
        if *now {
            paint();
            call();
        }
    });
    let mut deeper = 0;
    // For each position of the stack, from the lowest address up.
    for left in left.chunk_by(|a, b| a.depth > b.depth) {
        let is_painted = |l: &Left| l.bytes[0] == PAINT;
        // Below the paint there may be something of the function that painted.
        let paint = left.iter().position(is_painted).expect("no paint");
        let left = &left[paint..];
        let untouched = left.iter().take_while(|l| is_painted(l)).count();
        let deepest = left[untouched - 1].depth - 8;
        // The highest address at which the zeroes, `wiped` bytes of them, may begin.
        let mut from = deepest;
        for l in &left[untouched..] {
            if from >= l.depth + wiped {
                break;
            }
            from = l.depth - 8;
        }
        if from < wiped {
            return None;
        }
        deeper = deeper.max(deepest - from);
    }
    Some(deeper)
}

/// The address that `memset` returns to, and room to align it.
const OF_THE_WIPE: usize = 64;

/// Everything that was found, so that a failure says all of it.
#[derive(Default)]
struct Report {
    cases: usize,
    found: Vec<String>,
}

impl Report {
    /// After `call` nothing is left that was made from the secret.
    fn nothing_left(&mut self, what: &str, call: impl FnMut(&Secret)) {
        self.nothing_left_but(what, |_| false, call);
    }

    fn nothing_left_but(
        &mut self,
        what: &str,
        allowed: impl Fn(&Left) -> bool,
        call: impl FnMut(&Secret),
    ) {
        let mut left = left_behind(secrets(), call);
        left.retain(|l| !allowed(l));
        self.cases += 1;
        if let Some(first) = left.first() {
            self.found
                .push(format!("{what}: {} words, first {first:?}", left.len()));
        }
    }

    /// The same for a `call` that ends with [`save_registers`]. With the registers the
    /// system writes numbers of its own, which are others each time. Where something
    /// differs after the same secret twice is not looked at; and neither are two words that
    /// differ in their lower 47 bits only, as two addresses do, of the threads' own memory
    /// here, also when they are masked (macOS). Of two words of a state one pair in 2^17
    /// does so.
    fn nothing_saved_but(
        &mut self,
        what: &str,
        allowed: impl Fn(&Left) -> bool,
        mut call: impl FnMut(&Secret),
    ) {
        // By way of a pointer, so that it is the same code both times, with the same frames.
        let call: &mut dyn FnMut(&Secret) = &mut call;
        let same = left_behind([secrets()[0]; 2], &mut *call);
        let is_address = |l: &Left| {
            let [a, b] = l.bytes.map(u64::from_le_bytes);
            (a ^ b) >> 47 == 0
        };
        let is_other = |l: &Left| same.iter().any(|s| s.depth == l.depth);
        self.nothing_left_but(what, |l| allowed(l) || is_address(l) || is_other(l), call);
    }

    /// `call`, whose last wipe is of more than `wiped` bytes, needs no more of the
    /// stack than it wipes, whatever it is that it keeps there. This finds a wipe that
    /// is too short, or not done at all, even when by chance nothing secret is left.
    fn wiped_all(&mut self, what: &str, wiped: usize, call: impl FnMut()) {
        self.cases += 1;
        match deeper_than_wiped(wiped, call) {
            None => self.found.push(format!("{what}: not wiped, {wiped} bytes")),
            Some(deeper) if deeper > OF_THE_WIPE => self
                .found
                .push(format!("{what}: {deeper} bytes deeper than what is wiped")),
            Some(_) => {}
        }
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        println!("{} cases, {} found", self.cases, self.found.len());
        for found in &self.found {
            println!("  {found}");
        }
        // Without optimisation the arguments are copied about, and it is all left.
        if !cfg!(debug_assertions) && !std::thread::panicking() {
            assert!(self.found.is_empty(), "see above");
        }
    }
}

/// A little less than is wiped after permutations of several states, after those of one,
/// and after copying only, for several and for one: what comes after the wipe writes over
/// the upper end again.
const AFTER_BATCH: usize = 4096 - 512;
const AFTER_ONE: usize = 2048 - 512;
const AFTER_COPYING: usize = 1024 - 256;
const AFTER_COPYING_ONE: usize = 256 - 128;

#[test]
fn one_input() {
    let mut report = Report::default();
    let (mut a, mut b, mut long) = ([0; 32], [0; 64], [0; 700]);
    for (x, y) in [
        (0, 0),
        (1, 0),
        (7, 9),
        (32, 1),
        (33, 0),
        (64, 64),
        (71, 1),
        (100, 35),
        (100, 36),
        (136, 136),
        (32, 1088),
        (500, 600),
    ] {
        let parts = |s: &Secret, f: &mut dyn FnMut(&[&[u8]])| f(&[&s[..x], &s[x..x + y]]);
        report.nothing_left(&format!("sha3_256 of {x} and {y}"), |s| {
            parts(s, &mut |p| sha3_256(p, &mut a));
        });
        report.nothing_left(&format!("sha3_512 of {x} and {y}"), |s| {
            parts(s, &mut |p| sha3_512(p, &mut b));
        });
        for m in [1, 8, 31, 136, 137, 168, 169, 700] {
            report.nothing_left(&format!("shake128 of {x} and {y}, {m}"), |s| {
                parts(s, &mut |p| shake128(p, &mut long[..m]));
            });
            report.nothing_left(&format!("shake256 of {x} and {y}, {m}"), |s| {
                parts(s, &mut |p| shake256(p, &mut long[..m]));
            });
        }
    }
    for step in [1, 3, 8, 13, 135, 200] {
        let mut hash = Box::new(Sha3_256::new());
        report.nothing_left(&format!("Sha3_256::absorb by {step}"), |s| {
            *hash = Sha3_256::new();
            s[..400].chunks(step).for_each(|part| hash.absorb(part));
        });
        let mut hash = Sha3_512::new();
        report.nothing_left(&format!("Sha3_512 by {step}"), |s| {
            s[..400].chunks(step).for_each(|part| hash.absorb(part));
            hash.finish(&mut b);
        });
        let mut long = [0; 700];
        report.nothing_left(&format!("Shake256 by {step}"), |s| {
            let mut xof = Shake256::new();
            s[..400].chunks(step).for_each(|part| xof.absorb(part));
            long.chunks_mut(step).for_each(|part| xof.squeeze(part));
        });
    }
    let secret = secrets()[0];
    let mut hash = Sha3_256::new();
    report.wiped_all("Sha3_256::absorb", AFTER_ONE, || hash.absorb(&secret));
    report.wiped_all("Sha3_256::finish", AFTER_ONE, || hash.finish(&mut a));
    let mut xof = Shake128::new();
    xof.absorb(&secret);
    report.wiped_all("Shake128::squeeze", AFTER_ONE, || xof.squeeze(&mut long));
    let short = &secret[..9];
    report.wiped_all("Sha3_256::absorb, short", AFTER_COPYING_ONE, || {
        hash.absorb(short);
    });
    // From the middle of a block, and all in the same one.
    let mut xof = Shake128::new();
    xof.squeeze(&mut long[..1]);
    report.wiped_all("Shake128::squeeze, short", AFTER_COPYING_ONE, || {
        xof.squeeze(&mut long[..9]);
    });
    report.wiped_all("sha3_256", AFTER_ONE, || sha3_256(&[&secret], &mut a));
    report.wiped_all("shake256", AFTER_ONE, || shake256(&[&secret], &mut long));
}

/// `N` streams from a seed of `L` bytes with suffixes of `T`, and `M` bytes of output.
fn streams<const RATE: usize, const N: usize, const L: usize, const T: usize, const M: usize>(
    report: &mut Report,
) {
    let what = |what: &str| format!("XofBatch<{RATE}, {N}>::{what}, {L} + {T} -> {M}");
    let last: Box<[[u8; T]; N]> = Box::new([[7; T]; N]);
    let mut out = Box::new([[0; M]; N]);
    let mut batch = Box::new(XofBatch::<RATE, N>::new());
    report.nothing_left(&what("start_seeded, the first time"), |s| {
        *batch = XofBatch::new();
        batch.start_seeded(part::<L>(s, 0), &last);
    });
    // From here on the states are not zeroes at the start.
    report.nothing_left(&what("start_seeded"), |s| {
        batch.start_seeded(part::<L>(s, 0), &last);
    });
    report.nothing_left(&what("start"), |s| batch.start([part::<L>(s, 0); N]));
    // From here on it is the output that is secret.
    report.nothing_left(&what("squeeze"), |s| {
        batch.start_seeded(part::<L>(s, 0), &last);
        batch.squeeze(out.each_mut());
    });
    report.nothing_left(&what("squeeze, twice"), |s| {
        batch.start_seeded(part::<L>(s, 0), &last);
        batch.squeeze(out.each_mut());
        batch.squeeze(out.each_mut());
    });
    let secret = secrets()[0];
    // Without LTO, arrays of slices are made by functions with frames of their own, before
    // any work is done. From some `N` on those are larger than what is wiped after copying.
    // There are only addresses in them.
    if N > 1 && N <= 32 {
        let wiped = |len| {
            if len < RATE {
                AFTER_COPYING
            } else {
                AFTER_BATCH
            }
        };
        report.wiped_all(&what("start_seeded"), wiped(L + T), || {
            batch.start_seeded(part::<L>(&secret, 0), &last);
        });
        report.wiped_all(&what("start"), wiped(L), || {
            batch.start([part::<L>(&secret, 0); N]);
        });
    }
    if N > 1 {
        report.wiped_all(&what("squeeze"), AFTER_BATCH, || {
            batch.squeeze([[0; RATE]; N].each_mut());
        });
        // From the middle of a block, and all in the same one.
        let mut few = Box::new([[0; 9]; N]);
        batch.start([&[1]; N]);
        batch.squeeze([[0; 3]; N].each_mut());
        report.wiped_all(&what("squeeze, short"), AFTER_COPYING, || {
            batch.squeeze(few.each_mut());
        });
        short_words::<RATE, N, 24>(report);
        short_words::<RATE, N, 128>(report);
    }
}

/// Whole words from the middle of a block, and all in the same one: they are only copied,
/// for up to eight states either state by state (24 bytes) or word by word (128).
fn short_words<const RATE: usize, const N: usize, const M: usize>(report: &mut Report) {
    let what = |what: &str| format!("XofBatch<{RATE}, {N}>::squeeze, 8 bytes, then {M}{what}");
    let (mut first, mut out) = (Box::new([[0; 8]; N]), Box::new([[0; M]; N]));
    let mut batch = Box::new(XofBatch::<RATE, N>::new());
    report.nothing_left(&what(""), |s| {
        batch.start([part::<32>(s, 0); N]);
        batch.squeeze(first.each_mut());
        batch.squeeze(out.each_mut());
    });
    // One for each time that `deeper_than_wiped` makes the call.
    let mut batches: [_; 5] = from_fn(|_| {
        let mut batch = Box::new(XofBatch::<RATE, N>::new());
        batch.start([&[1]; N]);
        batch.squeeze(first.each_mut());
        batch
    });
    let mut batches = batches.iter_mut();
    report.wiped_all(&what(", depth"), AFTER_COPYING, || {
        let batch = batches.next().expect("a batch for each call");
        batch.squeeze(out.each_mut());
    });
}

/// The functions for a whole batch, of inputs of `L` bytes.
fn whole<const N: usize, const L: usize>(report: &mut Report) {
    let what = |what: &str| format!("{what}_batch<{N}, {L}>");
    let (mut a, mut b) = (Box::new([[0; 32]; N]), Box::new([[0; 64]; N]));
    let mut c = Box::new([[0; 200]; N]);
    report.nothing_left(&what("sha3_256"), |s| {
        sha3_256_batch([part::<L>(s, 0); N], a.each_mut());
    });
    report.nothing_left(&what("sha3_512"), |s| {
        sha3_512_batch([part::<L>(s, 0); N], b.each_mut());
    });
    report.nothing_left(&what("shake128"), |s| {
        shake128_batch([part::<L>(s, 0); N], c.each_mut());
    });
    report.nothing_left(&what("shake256"), |s| {
        shake256_batch([part::<L>(s, 0); N], c.each_mut());
    });
    report.nothing_left(&what("shake256, short,"), |s| {
        shake256_batch([part::<L>(s, 0); N], a.each_mut());
    });
    if N > 1 {
        let secret = secrets()[0];
        let input = [part::<L>(&secret, 0); N];
        report.wiped_all(&what("sha3_256"), AFTER_BATCH, || {
            sha3_256_batch(input, a.each_mut());
        });
        report.wiped_all(&what("sha3_512"), AFTER_BATCH, || {
            sha3_512_batch(input, b.each_mut());
        });
        report.wiped_all(&what("shake128"), AFTER_BATCH, || {
            shake128_batch(input, c.each_mut());
        });
        report.wiped_all(&what("shake256"), AFTER_BATCH, || {
            shake256_batch(input, c.each_mut());
        });
    }
}

/// The functions of a state by itself, each for all the lanes.
fn state<const N: usize>(report: &mut Report) {
    let mut state = Box::new(State::<N>::new());
    for (at, len) in [(0, 136), (3, 101), (0, 200)] {
        report.nothing_left(&format!("State<{N}>::xor, {len} at {at}"), |s| {
            state.clear();
            (0..N).for_each(|j| state.xor(j, at, &s[j..j + len]));
        });
    }
    report.nothing_left(&format!("State<{N}>::xor_last"), |s| {
        state.clear();
        (0..N).for_each(|j| state.xor_last::<136>(j, &s[7..77 + j], 0x1F));
    });
    let mut out = Box::new([[0; 136]; N]);
    for (at, len) in [(0, 136), (5, 131)] {
        report.nothing_left(&format!("State<{N}>::read, {len} at {at}"), |s| {
            state.clear();
            (0..N).for_each(|j| state.xor(j, 0, &s[j..j + 200]));
            for (j, out) in out.iter_mut().enumerate() {
                state.read(j, at, &mut out[..len]);
            }
        });
    }
    report.nothing_left(&format!("State<{N}>::permute"), |s| {
        state.clear();
        for (w, s) in state.words_mut().iter_mut().zip(s.as_chunks::<8>().0) {
            for w in w {
                *w = u64::from_le_bytes(*s);
            }
        }
        state.permute();
    });
    let (secret, last) = (secrets()[0], N - 1);
    report.wiped_all(&format!("State<{N}>::xor"), AFTER_COPYING_ONE, || {
        state.xor(last, 0, &secret[..200]);
    });
    report.wiped_all(&format!("State<{N}>::xor_last"), AFTER_COPYING_ONE, || {
        state.xor_last::<136>(last, &secret[..135], 6);
    });
    report.wiped_all(&format!("State<{N}>::read"), AFTER_COPYING_ONE, || {
        state.read(last, 0, &mut out[last]);
    });
    let wiped = [AFTER_ONE, AFTER_BATCH][usize::from(N > 1)];
    report.wiped_all(&format!("State<{N}>::permute"), wiped, || state.permute());
}

/// Each as the last thing in a function that has a large frame: see `after_a_table`.
fn after_tables<const N: usize>(report: &mut Report) {
    let what = |what: &str| format!("after a table, {N}: {what}");
    let last: Box<[[u8; 2]; N]> = Box::new([[7; 2]; N]);
    let (mut a, mut out) = ([0; 136], Box::new([[0; 168]; N]));
    let mut state = Box::new(State::<N>::new());
    report.nothing_left(&what("permute"), |s| {
        state.clear();
        (0..N).for_each(|j| state.xor(j, 0, &s[j..j + 136]));
        after_a_table(|| state.permute());
    });
    report.nothing_left(&what("xor"), |s| {
        state.clear();
        after_a_table(|| state.xor(N - 1, 3, &s[..101]));
    });
    report.nothing_left(&what("xor_last"), |s| {
        state.clear();
        after_a_table(|| state.xor_last::<136>(N - 1, &s[..101], 0x1F));
    });
    report.nothing_left(&what("read"), |s| {
        state.clear();
        state.xor(N - 1, 0, &s[..200]);
        after_a_table(|| state.read(N - 1, 5, &mut a[..101]));
    });
    let mut batch = Box::new(XofBatch::<SHAKE128_RATE, N>::new());
    report.nothing_left(&what("start_seeded"), |s| {
        after_a_table(|| batch.start_seeded(part::<32>(s, 0), &last));
    });
    report.nothing_left(&what("squeeze"), |s| {
        batch.start_seeded(part::<32>(s, 0), &last);
        after_a_table(|| batch.squeeze(out.each_mut()));
    });
}

#[test]
fn at_the_end_of_a_function_with_a_table() {
    let mut report = Report::default();
    let (mut a, mut long) = ([0; 32], [0; 300]);
    for len in [32, 500] {
        report.nothing_left(&format!("after a table: sha3_256 of {len}"), |s| {
            after_a_table(|| sha3_256(&[&s[..len]], &mut a));
        });
        report.nothing_left(&format!("after a table: shake256 of {len}"), |s| {
            after_a_table(|| shake256(&[&s[..len]], &mut long));
        });
    }
    after_tables::<1>(&mut report);
    after_tables::<2>(&mut report);
    after_tables::<4>(&mut report);
    after_tables::<5>(&mut report);
    after_tables::<8>(&mut report);
    after_tables::<9>(&mut report);
}

unsafe extern "C" {
    fn signal(number: i32, handler: extern "C" fn(i32)) -> usize;
    fn raise(number: i32) -> i32;
}

/// Has the system write all registers to the stack, as it does whenever a signal comes.
fn save_registers() {
    static CAUGHT: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn caught(_: i32) {
        CAUGHT.fetch_add(1, Relaxed);
    }
    const SIGUSR1: i32 = if cfg!(target_os = "linux") { 10 } else { 30 };
    let before = CAUGHT.load(Relaxed);
    // SAFETY: as declared in <signal.h>; the handler does nothing that it must not.
    unsafe {
        signal(SIGUSR1, caught);
        assert_eq!(raise(SIGUSR1), 0);
    }
    assert!(CAUGHT.load(Relaxed) > before);
}

/// No kernel leaves the states that it had in the registers, from where they would get
/// into memory that nobody wipes. What is still there after an operation are words of the
/// output, which were copied last.
fn registers_after<const N: usize>(report: &mut Report) {
    let mut state = Box::new(State::<N>::new());
    let what = format!("State<{N}>::permute, then a signal");
    report.nothing_saved_but(
        &what,
        |_| false,
        |s| {
            state.clear();
            for (w, s) in state.words_mut().iter_mut().zip(s.as_chunks::<8>().0) {
                for w in w {
                    *w = u64::from_le_bytes(*s);
                }
            }
            state.permute();
            save_registers();
        },
    );
    let last: [[u8; 2]; N] = from_fn(|j| [j as u8, 1]);
    let mut out = Box::new([[0; 160]; N]);
    let outputs = secrets().map(|s| {
        let mut batch = Shake256Batch::<N>::new();
        batch.start_seeded(part::<64>(&s, 0), &last);
        batch.squeeze(out.each_mut());
        out.as_flattened().to_vec()
    });
    let is_output = |l: &Left| l.is_part_of([&outputs[0], &outputs[1]]);
    report.nothing_saved_but(
        &format!("Shake256Batch<{N}>, then a signal"),
        is_output,
        |s| {
            let mut batch = Shake256Batch::<N>::new();
            batch.start_seeded(part::<64>(s, 0), &last);
            batch.squeeze(out.each_mut());
            save_registers();
        },
    );
}

#[test]
fn registers() {
    let mut report = Report::default();
    // The first call of `signal` returns something else than the others.
    save_registers();
    let mut out = [0; 32];
    let outputs = secrets().map(|s| {
        shake256(&[&s[..200]], &mut out);
        out
    });
    let is_output = |l: &Left| l.is_part_of([&outputs[0], &outputs[1]]);
    report.nothing_saved_but("shake256, then a signal", is_output, |s| {
        shake256(&[&s[..200]], &mut out);
        save_registers();
    });
    registers_after::<1>(&mut report);
    registers_after::<2>(&mut report);
    registers_after::<3>(&mut report);
    registers_after::<4>(&mut report);
    registers_after::<5>(&mut report);
    registers_after::<7>(&mut report);
    registers_after::<8>(&mut report);
}

/// Batches of any size: `N` is part of the interface, and nothing says that it is small.
/// The inputs are shorter than a block, as long, and longer.
fn batches<const N: usize>(report: &mut Report) {
    // As in ML-KEM and ML-DSA.
    streams::<SHAKE128_RATE, N, 32, 2, 504>(report);
    streams::<SHAKE256_RATE, N, 32, 1, 128>(report);
    streams::<SHAKE256_RATE, N, 64, 2, 640>(report);
    // Odd lengths, a block and more.
    streams::<SHAKE256_RATE, N, 33, 9, 7>(report);
    streams::<SHAKE256_RATE, N, 64, 200, 272>(report);
    streams::<SHAKE128_RATE, N, 168, 0, 9>(report);
    streams::<SHAKE128_RATE, N, 200, 3, 24>(report);
    streams::<SHAKE256_RATE, N, 1184, 48, 200>(report);
    whole::<N, 32>(report);
    whole::<N, 64>(report);
    whole::<N, 71>(report);
    whole::<N, 136>(report);
    whole::<N, 200>(report);
    whole::<N, 1184>(report);
    state::<N>(report);
}

macro_rules! batches {
    ($($name:ident: $($n:literal)*;)*) => {$(
        #[test]
        fn $name() {
            let mut report = Report::default();
            $(batches::<$n>(&mut report);)*
        }
    )*};
}
batches! {
    batches_of_1_to_4: 1 2 3 4;
    batches_of_5_to_8: 5 6 7 8;
    batches_of_9_to_12: 9 10 11 12;
    batches_of_13_to_17: 13 14 15 16 17;
    large_batches: 24 30 32 56;
}
