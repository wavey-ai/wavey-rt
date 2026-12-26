//! Looks for inputs that break the receive path of wavey-rt.
//!
//! ```text
//! hostile-input search LAYER SECONDS [SEED [CORPUS]]   parser, session, middle, inject, engines
//! hostile-input run LAYER FILE...                      the same inputs again
//! hostile-input cost LAYER FILE...                     instructions for each
//! hostile-input flood SECONDS PER_MS [SEED [media]]    hellos from hundreds of ports
//! ```
//!
//! With `TELL=1` the last two say what each input does step by step, and with `TRACE=1`
//! where a panic came from.
//!
//! What an input is and which rules it is held to is in
//! `wavey-rt-core/tests/support/hostile_input.rs`, for `engines` in
//! `wavey-rt-mio/tests/support/hostile_engine.rs`; the tests of both crates run a few
//! seconds of the same. `search` makes inputs of its own and changes those it
//! has kept: an input is kept if it reached code no other did, for which the program
//! has to be built with counters (without them it makes new ones only):
//!
//! ```text
//! RUSTFLAGS="-Cpasses=sancov-module -Cllvm-args=-sanitizer-coverage-level=3 \
//!   -Cllvm-args=-sanitizer-coverage-inline-8bit-counters" \
//!   cargo build --release --target x86_64-unknown-linux-gnu
//! ```
//!
//! Start one process for each processor, each with a seed of its own and all with one
//! CORPUS directory: they take in what the others kept. `SANITIZE=address` is worth
//! an hour as well (`-Zsanitizer=address`). An input that fails, or takes more than
//! 20 seconds, is made as short as it can be and written to CORPUS/failed; the
//! process goes on. The costliest inputs are kept in CORPUS/costly.

#[path = "../../../wavey-rt-core/tests/support/hostile.rs"]
mod hostile;
#[path = "../../../wavey-rt-core/tests/support/hostile_input.rs"]
mod hostile_input;
#[path = "../../../wavey-rt-mio/tests/support/hostile_engine.rs"]
mod hostile_engine;
mod flood;

use hostile::Counter;
use hostile_input::{Layer, Report, LAYERS};
use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[global_allocator]
static ALLOC: hostile::Counting = hostile::Counting;

// ----- Which code was reached -----

const MODULES: usize = 512;
static STARTS: [AtomicPtr<u8>; MODULES] = [const { AtomicPtr::new(std::ptr::null_mut()) }; MODULES];
static LENS: [AtomicUsize; MODULES] = [const { AtomicUsize::new(0) }; MODULES];
static COUNT: AtomicUsize = AtomicUsize::new(0);

/// Called before `main` for the counters of each object file, if there are any.
#[no_mangle]
extern "C" fn __sanitizer_cov_8bit_counters_init(start: *mut u8, stop: *mut u8) {
    let n = COUNT.load(Relaxed);
    let known = STARTS[..n].iter().any(|s| s.load(Relaxed) == start);
    if start < stop && !known && n < MODULES {
        STARTS[n].store(start, Relaxed);
        LENS[n].store(stop as usize - start as usize, Relaxed);
        COUNT.store(n + 1, Relaxed);
    }
}

/// What was reached so far: for each counter which powers of two it has come to.
struct Reached(Vec<u8>);

impl Reached {
    fn each(mut f: impl FnMut(&mut u8)) {
        for m in 0..COUNT.load(Relaxed) {
            let (start, len) = (STARTS[m].load(Relaxed), LENS[m].load(Relaxed));
            for i in 0..len {
                // SAFETY: the compiler's table of `len` counters, which only this
                // thread's code adds to.
                f(unsafe { &mut *start.add(i) });
            }
        }
    }

    fn clear() {
        Self::each(|c| *c = 0);
    }

    /// Notes what the last input reached; how much of it is new.
    fn note(&mut self) -> usize {
        let (mut new, mut i) = (0, 0);
        let seen = &mut self.0;
        Self::each(|c| {
            if i == seen.len() {
                seen.push(0);
            }
            if *c != 0 {
                let bit = 1u8 << c.ilog2();
                if seen[i] & bit == 0 {
                    seen[i] |= bit;
                    new += 1;
                }
            }
            i += 1;
        });
        new
    }
}

// ----- Inputs -----

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        self.next() as usize % n.max(1)
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

const LONGEST: usize = 8_192;

fn change(r: &mut Rng, data: &mut Vec<u8>, other: &[u8]) {
    for _ in 0..1 << r.below(5) {
        let at = r.below(data.len());
        match r.below(10) {
            0 if !data.is_empty() => data[at] = r.next() as u8,
            1 if !data.is_empty() => data[at] ^= 1 << r.below(8),
            2 if !data.is_empty() => data[at] = data[at].wrapping_add(r.below(33) as u8).wrapping_sub(16),
            3 if !data.is_empty() => {
                let values = [0u8, 1, 0x7F, 0x80, 0xFF, 15, 16, 31, 64];
                data[at] = values[r.below(values.len())];
            }
            4 => {
                let n = 1 << r.below(6);
                let more = r.bytes(n);
                data.splice(at..at, more);
            }
            5 => {
                let end = (at + (1 << r.below(8))).min(data.len());
                data.drain(at..end);
            }
            6 | 7 => {
                // A piece of its own, again: what was once in it happens often.
                let end = (at + (1 << r.below(8))).min(data.len());
                let piece = data[at..end].to_vec();
                let to = r.below(data.len());
                for _ in 0..1 << r.below(4) {
                    data.splice(to..to, piece.iter().copied());
                }
            }
            8 if !other.is_empty() => {
                let from = r.below(other.len());
                let end = (from + (1 << r.below(9))).min(other.len());
                data.splice(at..at, other[from..end].iter().copied());
            }
            _ if !other.is_empty() => {
                data.truncate(at);
                data.extend_from_slice(&other[r.below(other.len())..]);
            }
            _ => {}
        }
        data.truncate(LONGEST);
    }
}

fn name(data: &[u8]) -> String {
    let h = data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{h:016x}")
}

// ----- Running them -----

/// What the last panic said, and where.
static SAID: Mutex<String> = Mutex::new(String::new());
/// Since when the current input runs, in milliseconds of `CLOCK` (0: none does).
static SINCE: AtomicU64 = AtomicU64::new(0);
static CURRENT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static CLOCK: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

fn attempt(layer: Layer, data: &[u8], c: &mut Option<Counter>) -> Result<Report, String> {
    {
        let mut current = CURRENT.lock().unwrap();
        current.clear();
        current.extend_from_slice(data);
    }
    SINCE.store(CLOCK.elapsed().as_millis() as u64 + 1, Relaxed);
    let run = catch_unwind(AssertUnwindSafe(|| layer(data, c)));
    SINCE.store(0, Relaxed);
    run.map_err(|_| SAID.lock().unwrap().clone())
}

/// Where a panic came from, without the values in what it said.
fn place(said: &str) -> &str {
    said.split('\n').next().unwrap_or("")
}

/// The shortest input found in `tries` that fails in the same place.
fn shorten(layer: Layer, mut data: Vec<u8>, said: &str, mut tries: usize) -> Vec<u8> {
    let mut piece = data.len() / 2;
    while piece > 0 && tries > 0 {
        let mut at = 0;
        while at < data.len() && tries > 0 {
            let mut less = data.clone();
            less.drain(at..(at + piece).min(data.len()));
            tries -= 1;
            match attempt(layer, &less, &mut None) {
                Err(e) if place(&e) == place(said) => data = less,
                _ => at += piece,
            }
        }
        piece /= 2;
    }
    data
}

fn write(dir: &Path, data: &[u8]) -> PathBuf {
    let _ = std::fs::create_dir_all(dir);
    let to = dir.join(name(data));
    if let Err(e) = std::fs::write(&to, data) {
        eprintln!("{}: {e}", to.display());
    }
    to
}

fn search(what: &str, layer: Layer, time: Duration, seed: u64, dir: Option<PathBuf>) {
    let started = Instant::now();
    let mut r = Rng(seed.wrapping_mul(0x1234_5678_9abc_def1));
    let mut reached = Reached(Vec::new());
    let (mut kept, mut known) = (Vec::<Vec<u8>>::new(), HashSet::new());
    let mut failed = HashSet::new();
    let (mut n, mut datagrams, mut look) = (0u64, 0u64, Duration::ZERO);
    let mut c = Counter::new();
    let mut most = [0u64; 12];
    let guided = COUNT.load(Relaxed) != 0;
    if let Some(dir) = dir.clone() {
        // A loop without an end is a failure too.
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let since = SINCE.load(Relaxed);
            if since != 0 && CLOCK.elapsed().as_millis() as u64 > since + 20_000 {
                let to = write(&dir.join("failed"), &CURRENT.lock().unwrap());
                println!("FAILED more than 20 s: {}", to.display());
                std::process::exit(3);
            }
        });
    }
    let mut waiting: Vec<Vec<u8>> = Vec::new();
    while started.elapsed() < time {
        if let Some(dir) = dir.as_ref().filter(|_| started.elapsed() >= look) {
            // What the others have found.
            look = started.elapsed() + Duration::from_secs(20);
            for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if f.file_type().is_ok_and(|t| t.is_file()) && known.insert(f.file_name()) {
                    waiting.extend(std::fs::read(f.path()));
                }
            }
        }
        let theirs = waiting.pop();
        let new = theirs.is_none();
        let mut make = || {
            if kept.is_empty() || r.below(20) == 0 {
                let most = 1 << (4 + r.below(9));
                let len = 1 + r.below(most);
                return r.bytes(len);
            }
            // The latest finds first, half of the time.
            let from = if r.below(2) == 0 { kept.len().saturating_sub(64) } else { 0 };
            let mut data = kept[from + r.below(kept.len() - from)].clone();
            let other = r.below(kept.len());
            change(&mut r, &mut data, &kept[other]);
            data
        };
        let data = theirs.unwrap_or_else(&mut make);
        Reached::clear();
        let run = attempt(layer, &data, &mut c);
        let new_code = reached.note();
        n += 1;
        match run {
            Ok(rep) => {
                datagrams += rep.datagrams;
                let mut costly = false;
                let mean = rep.total / rep.datagrams.max(100);
                let turn = [rep.worst_turn, mean, rep.held as u64, rep.back_ms];
                for (m, v) in most.iter_mut().zip(rep.worst.into_iter().chain(turn)) {
                    costly |= v > *m + *m / 4;
                    *m = v.max(*m);
                }
                if let Some(dir) = dir.as_ref().filter(|_| costly && new) {
                    write(&dir.join("costly"), &data);
                }
                if (new_code != 0 && guided) || costly {
                    if let Some(dir) = dir.as_ref().filter(|_| new && new_code != 0) {
                        let to = write(dir, &data);
                        known.insert(to.file_name().unwrap().to_owned());
                    }
                    kept.push(data);
                }
            }
            Err(said) => {
                if failed.insert(place(&said).to_owned()) {
                    let short = shorten(layer, data, &said, 2_000);
                    let to = dir.as_ref().map(|d| write(&d.join("failed"), &short));
                    println!("FAILED {what}, {} bytes, {to:?}: {}", short.len(), said.chars().take(900).collect::<String>());
                }
            }
        }
    }
    let code = reached.0.iter().filter(|&&b| b != 0).count();
    println!(
        "{what}, seed {seed}: {n} inputs, {datagrams} datagrams, {} failures; reached {code} of {} \
         places, kept {}; most instructions for a datagram of type 0 to 7 {:?}, a turn {}, the mean \
         datagram {}; most bytes {}; longest until media flowed again {} ms",
        failed.len(),
        reached.0.len(),
        kept.len(),
        &most[..8],
        most[8],
        most[9],
        most[10],
        most[11]
    );
    if !failed.is_empty() {
        std::process::exit(1);
    }
}

fn main() {
    std::panic::set_hook(Box::new(|p| {
        let at = p.location().map(|l| format!("{}:{}", l.file(), l.line()));
        let what = p.payload_as_str().unwrap_or("?");
        *SAID.lock().unwrap() = format!("{}\n{what}", at.unwrap_or_default());
        if std::env::var_os("TRACE").is_some() {
            eprintln!("{p}\n{}", std::backtrace::Backtrace::force_capture());
        }
    }));
    let args: Vec<String> = std::env::args().collect();
    let arg = |i: usize| args.get(i).map_or("", String::as_str);
    if arg(1) == "flood" {
        let n = |i: usize| arg(i).parse().ok();
        let per_ms = n(3).unwrap_or(40) as usize;
        return flood::flood(n(2).unwrap_or(10), per_ms, n(4).unwrap_or(1), arg(5) == "media");
    }
    let engines: (&str, Layer) = ("engines", hostile_engine::engines);
    let Some(&(name, layer)) = LAYERS.iter().chain([&engines]).find(|l| l.0 == arg(2)) else {
        eprintln!("hostile-input search|run|cost parser|session|middle|inject|engines ...");
        std::process::exit(2);
    };
    match arg(1) {
        "search" => {
            let time = Duration::from_secs(arg(3).parse().expect("seconds"));
            let seed = arg(4).parse().unwrap_or(1);
            search(name, layer, time, seed, args.get(5).map(PathBuf::from));
        }
        "run" | "cost" => {
            hostile_input::TELL.store(std::env::var_os("TELL").is_some(), Relaxed);
            let mut c = Counter::new().filter(|_| arg(1) == "cost");
            let mut bad = 0;
            for f in &args[3..] {
                let data = std::fs::read(f).expect("an input");
                match attempt(layer, &data, &mut c) {
                    Ok(r) => println!("{f}: {r:?}"),
                    Err(said) => {
                        bad += 1;
                        println!("{f}: FAILED {said}");
                    }
                }
            }
            std::process::exit(i32::from(bad != 0));
        }
        _ => std::process::exit(2),
    }
}
