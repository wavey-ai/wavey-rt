//! Compares every GF(2^8) kernel level this CPU supports, side by side in one
//! process: retired instructions, core cycles and time per call, on the shapes
//! that FEC encoding and decoding produce.
//!
//! ```text
//! cargo run --release -p wavey-rt-core --example gf_levels -- [count|align|idle|mix|width] [filter]
//! ```
//!
//! - `count` (default): one block per shape, one line per level. On Linux the
//!   instruction and cycle columns come from the CPU's own counters (user
//!   mode only) through `perf_event_open`; instructions are exact, so they can
//!   be compared between busy machines. Everywhere else only time is shown.
//!   Payloads lie as in a session's ring (copied sends, everything received);
//!   the shapes marked `packed` lie back to back, as in a frame of 2 KiB or
//!   more that is sent by reference, where no two share an alignment.
//! - `align`: the same columns with sources and destination at chosen offsets
//!   from a 64-byte boundary. Wide vectors that straddle cache lines cost more
//!   than the instruction count shows.
//! - `idle`: how long the first repair after a pause takes. A sender paced by
//!   its media sleeps between packets, and some CPUs power their wide vector
//!   units down meanwhile.
//! - `mix`: how fast plain integer code runs right after each level's kernels
//!   and what clock the core held, to show a frequency cost that the kernels'
//!   own timing hides.
//! - `width`: 512-bit micro-ops per window, which every level but `gfni512`
//!   must keep at zero. Counted by the CPU, on Linux on AMD family 1Ah only.

use std::hint::black_box;
use std::time::{Duration, Instant};
use wavey_rt_core::fec::{encode_repair, FecDecoder, SourceMeta, MAX_SYMBOL_LEN};
use wavey_rt_core::gf256::{self, Level};

/// Slab stride of the session's send and receive rings.
const STRIDE: usize = 1472;
const MAX_W: usize = 64;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod counters {
    use std::ffi::{c_int, c_long, c_ulong, c_void};
    extern "C" {
        fn syscall(num: c_long, ...) -> c_long;
        fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    }
    #[cfg(target_arch = "x86_64")]
    const PERF_EVENT_OPEN: c_long = 298;
    #[cfg(target_arch = "aarch64")]
    const PERF_EVENT_OPEN: c_long = 241;

    /// The first published layout of `perf_event_attr` (64 bytes).
    #[repr(C)]
    struct Attr {
        kind: u32,
        size: u32,
        config: u64,
        period: u64,
        sample_type: u64,
        read_format: u64,
        flags: u64,
        wakeup: u32,
        bp_type: u32,
        config1: u64,
    }

    /// User-mode instructions and cycles of this thread, counted as a group.
    pub struct Counters(c_int);
    impl Counters {
        pub fn open() -> Option<Self> {
            // Instructions, then cycles.
            Self::group(0, [1, 0])
        }
        /// Packed 512-bit micro-ops retired, and instructions, in the numbering
        /// of AMD family 1Ah (event 08h with unit mask 20h, event C0h).
        pub fn open_wide_uops() -> Option<Self> {
            let info = std::fs::read_to_string("/proc/cpuinfo").ok()?;
            let is = |name: &str, value: &str| {
                info.lines()
                    .find_map(|l| l.strip_prefix(name))
                    .is_some_and(|v| v.trim_start_matches([' ', '\t', ':']) == value)
            };
            if !is("vendor_id", "AuthenticAMD") || !is("cpu family", "26") {
                return None;
            }
            Self::group(4, [0x2008, 0x00C0])
        }
        /// Two events of one `perf_event_attr` type, counted together.
        fn group(kind: u32, configs: [u64; 2]) -> Option<Self> {
            let open = |config: u64, group: c_int| -> c_int {
                let attr = Attr {
                    kind,
                    size: std::mem::size_of::<Attr>() as u32,
                    config,
                    period: 0,
                    sample_type: 0,
                    read_format: 8,             // PERF_FORMAT_GROUP
                    flags: (1 << 5) | (1 << 6), // exclude kernel and hypervisor
                    wakeup: 0,
                    bp_type: 0,
                    config1: 0,
                };
                // SAFETY: `attr` is a valid, fully initialised attribute
                // block that outlives the call.
                unsafe {
                    syscall(
                        PERF_EVENT_OPEN,
                        &attr as *const Attr,
                        0 as c_int,
                        -1 as c_int,
                        group,
                        0 as c_ulong,
                    ) as c_int
                }
            };
            let lead = open(configs[0], -1);
            if lead < 0 || open(configs[1], lead) < 0 {
                return None;
            }
            Some(Self(lead))
        }
        /// The two counts so far, in the order they were opened.
        pub fn now(&self) -> (u64, u64) {
            let mut v = [0u64; 3];
            // SAFETY: the buffer holds the group header and two values.
            let n = unsafe { read(self.0, v.as_mut_ptr() as *mut c_void, 24) };
            assert_eq!(n, 24, "perf counter read");
            (v[1], v[2])
        }
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod counters {
    pub struct Counters;
    impl Counters {
        pub fn open() -> Option<Self> {
            None
        }
        pub fn open_wide_uops() -> Option<Self> {
            None
        }
        pub fn now(&self) -> (u64, u64) {
            (0, 0)
        }
    }
}
use counters::Counters;

/// One measured shape: instructions and cycles per call (0 when the machine
/// has no counters for us) and nanoseconds per call, each the smallest of
/// several batches.
#[derive(Clone, Copy)]
struct Row {
    ins: f64,
    cyc: f64,
    ns: f64,
    ghz: f64,
}

fn measure(ctr: &Option<Counters>, f: &mut dyn FnMut(u16)) -> Row {
    // Size a batch to about 200 us, long enough to drown the counter reads.
    let t = Instant::now();
    for i in 0..256u16 {
        f(i + 1);
    }
    let est = t.elapsed().as_nanos() as f64 / 256.0;
    let iters = ((200_000.0 / est.max(1.0)) as usize).clamp(64, 200_000);
    let mut r = Row {
        ins: f64::MAX,
        cyc: f64::MAX,
        ns: f64::MAX,
        ghz: 0.0,
    };
    for _ in 0..25 {
        let c0 = ctr.as_ref().map_or((0, 0), Counters::now);
        let t = Instant::now();
        for i in 0..iters {
            f(i as u16 + 1);
        }
        let ns = t.elapsed().as_nanos() as f64;
        let c1 = ctr.as_ref().map_or((0, 0), Counters::now);
        let (ins, cyc) = ((c1.0 - c0.0) as f64, (c1.1 - c0.1) as f64);
        r.ins = r.ins.min(ins / iters as f64);
        r.cyc = r.cyc.min(cyc / iters as f64);
        if ns / (iters as f64) < r.ns {
            r.ns = ns / iters as f64;
            r.ghz = cyc / ns;
        }
    }
    r
}

fn meta(i: usize, plen: usize) -> SourceMeta {
    SourceMeta {
        payload_len: plen as u16,
        frame_id: 9 + (i / 7) as u32,
        frag_idx: (i % 7) as u16,
        frag_count: 7,
        timestamp_us: 1000 * i as u32,
        flags: 1,
    }
}

fn coeff(seed: u16, k: usize) -> u8 {
    ((seed as usize * 31 + k * 97) % 254 + 2) as u8
}

struct Data {
    chunk: Vec<u8>,
}
impl Data {
    fn new() -> Self {
        let mut chunk = vec![0u8; MAX_W * STRIDE];
        let mut x = 0x1234_5678_9abc_def0u64;
        for v in chunk.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *v = x as u8;
        }
        Self { chunk }
    }
    fn src(&self, k: usize, len: usize) -> &[u8] {
        &self.chunk[k * STRIDE..k * STRIDE + len]
    }
    /// Packet `k` of a frame sent by reference: `len` bytes after the last.
    fn packed(&self, k: usize, len: usize) -> &[u8] {
        &self.chunk[k * len..(k + 1) * len]
    }
}

fn count(filter: &str) {
    let ctr = Counters::open();
    if ctr.is_none() {
        println!("no hardware counters here: time only");
    }
    let levels: Vec<Level> = gf256::supported_levels()
        .filter(|&l| l != Level::Scalar)
        .collect();
    let d = Data::new();
    let mut dst = vec![0x5Au8; STRIDE];
    let mut sym = [0u8; MAX_SYMBOL_LEN + 64];

    let show = |name: String, bytes: usize, f: &mut dyn FnMut(u16)| {
        if !name.contains(filter) {
            return;
        }
        let mut base = None;
        for &lv in &levels {
            assert!(gf256::set_level(lv));
            let r = measure(&ctr, f);
            let b = *base.get_or_insert(r);
            // Ratios are against AVX2 where there is one, else the first level.
            if lv == Level::Avx2 {
                base = Some(r);
            }
            let b = if lv == Level::Avx2 { r } else { b };
            println!(
                "{name:<30} {:<10} {:>8.1} ins {:>8.1} cyc {:>8.1} ns {:>5.2} GHz {:>6.1} GB/s | ins x{:.2} cyc x{:.2}",
                lv.name(),
                r.ins,
                r.cyc,
                r.ns,
                r.ghz,
                bytes as f64 / r.ns,
                b.ins / r.ins.max(1e-9),
                b.cyc / r.cyc.max(1e-9),
            );
        }
    };

    for len in [48usize, 100, 188, 564, 1200, 1316, 1456] {
        show(format!("mul_add {len}"), len, &mut |s| {
            gf256::mul_add(black_box(&mut dst[..len]), d.src(0, len), coeff(s, 0));
        });
        show(format!("mul_assign {len}"), len, &mut |s| {
            gf256::mul_assign(black_box(&mut dst[..len]), coeff(s, 0));
        });
        for w in [2usize, 3, 4, 6, 8, 10, 16, 32, 48, 64] {
            let srcs: Vec<&[u8]> = (0..w).map(|k| d.src(k, len)).collect();
            let mut cs = vec![0u8; w];
            show(format!("sum_copy W={w} {len}"), w * len, &mut |s| {
                for (k, c) in cs.iter_mut().enumerate() {
                    *c = coeff(s, k);
                }
                gf256::mul_sum_copy(black_box(&mut dst[..len]), &srcs, &cs);
            });
        }
        let srcs: Vec<&[u8]> = (0..32).map(|k| d.src(k, len)).collect();
        let cs: Vec<u8> = (0..32).map(|k| coeff(5, k)).collect();
        show(format!("sum_add W=32 {len}"), 32 * len, &mut |_| {
            gf256::mul_sum_add(black_box(&mut dst[..len]), &srcs, black_box(&cs));
        });
    }

    // Whole repairs, with the metadata prefix and coefficient generation.
    let rag = |i: usize| if i % 7 == 6 { 564 } else { 1316 };
    let shapes: [(&str, &dyn Fn(usize) -> usize); 4] = [
        ("188", &|_| 188),
        ("1316", &|_| 1316),
        ("1456", &|_| 1456),
        ("ragged7", &rag),
    ];
    for (label, plen) in shapes {
        for w in [4usize, 8, 16, 32, 48] {
            let bytes = (0..w).map(plen).sum();
            show(format!("encode W={w} {label}"), bytes, &mut |seed| {
                let n = encode_repair(
                    0,
                    w as u16,
                    seed,
                    |s| {
                        let i = s as usize;
                        (i < w).then(|| (meta(i, plen(i)), d.src(i, plen(i))))
                    },
                    black_box(&mut sym[24..]),
                );
                black_box(n);
            });
            // Every packet of a shared frame but its last is the full payload.
            if label == "ragged7" {
                continue;
            }
            show(format!("encode W={w} {label} packed"), bytes, &mut |seed| {
                let n = encode_repair(
                    0,
                    w as u16,
                    seed,
                    |s| {
                        let i = s as usize;
                        (i < w).then(|| (meta(i, plen(i)), d.packed(i, plen(i))))
                    },
                    black_box(&mut sym[24..]),
                );
                black_box(n);
            });
        }
        let w = 32usize;
        let get = |s: u32| {
            let i = s as usize;
            (i < w).then(|| (meta(i, plen(i)), d.src(i, plen(i))))
        };
        let mut pool = vec![[0u8; MAX_SYMBOL_LEN]; 16];
        let mut pool_len = [0usize; 16];
        for (k, p) in pool.iter_mut().enumerate() {
            pool_len[k] = encode_repair(0, w as u16, k as u16 + 1, get, p).unwrap();
        }
        let mut dec = FecDecoder::new();
        dec.warm_up();
        let bytes: usize = (0..w).map(plen).sum();
        show(format!("decode 1-loss W={w} {label}"), bytes, &mut |it| {
            let k = it as usize % 16;
            let lost = (it as u32 * 5) % w as u32;
            let n = dec.on_repair(
                0,
                w as u16,
                k as u16 + 1,
                black_box(&pool[k][..pool_len[k]]),
                |s| if s == lost { None } else { get(s) },
                |_| false,
                |_, _, p| {
                    black_box(p);
                },
            );
            assert_eq!(n, 1);
        });
        show(
            format!("decode burst8 W={w} {label}"),
            8 * bytes,
            &mut |it| {
                let first = 8 + (it as u32 % 8);
                let mut n = 0;
                for k in 0..8usize {
                    n += dec.on_repair(
                        0,
                        w as u16,
                        k as u16 + 1,
                        black_box(&pool[k][..pool_len[k]]),
                        |s| {
                            if (first..first + 8).contains(&s) {
                                None
                            } else {
                                get(s)
                            }
                        },
                        |_| false,
                        |_, _, p| {
                            black_box(p);
                        },
                    );
                }
                assert_eq!(n, 8);
            },
        );
    }
}

/// `len` bytes at `off` past a 64-byte boundary, inside `buf`.
fn at_offset(buf: &[u8], off: usize) -> usize {
    buf.as_ptr().align_offset(64) + off
}

fn align(filter: &str) {
    let ctr = Counters::open();
    let levels: Vec<Level> = gf256::supported_levels()
        .filter(|&l| l != Level::Scalar)
        .collect();
    let pool: Vec<u8> = (0..(MAX_W + 2) * STRIDE)
        .map(|i| (i * 37 + (i >> 8)) as u8)
        .collect();
    let mut out = vec![0x5Au8; STRIDE + 256];
    let d0 = at_offset(&out, 0);
    for len in [188usize, 316, 564, 1316, 1456] {
        for w in [0usize, 1, 2, 4, 8, 32] {
            // Offsets from a cache line: sources (`None`: every one its own),
            // then destination. 39 is where a repair's payload starts in an
            // aligned datagram buffer.
            for (so, dof) in [
                (Some(0usize), 0usize),
                (Some(0), 39),
                (Some(16), 0),
                (Some(16), 16),
                (Some(16), 39),
                (None, 39),
            ] {
                let srcs: Vec<&[u8]> = (0..w.max(1))
                    .map(|k| {
                        let o = so.unwrap_or(k * 36 % 64);
                        let a = at_offset(&pool, o) + k * STRIDE;
                        &pool[a..a + len]
                    })
                    .collect();
                let cs: Vec<u8> = (0..w.max(1)).map(|k| coeff(7, k)).collect();
                let name = format!(
                    "{} {len} src+{} dst+{dof}",
                    if w == 0 {
                        "mul_add".to_string()
                    } else {
                        format!("sum_copy W={w}")
                    },
                    so.map_or("mixed".to_string(), |o| o.to_string())
                );
                if !name.contains(filter) {
                    continue;
                }
                let dst = &mut out[d0 + dof..d0 + dof + len];
                print!("{name:<36}");
                for &lv in &levels {
                    assert!(gf256::set_level(lv));
                    let r = measure(&ctr, &mut |s| {
                        if w == 0 {
                            gf256::mul_add(black_box(&mut *dst), srcs[0], coeff(s, 0));
                        } else {
                            gf256::mul_sum_copy(black_box(&mut *dst), &srcs, black_box(&cs));
                        }
                    });
                    print!(
                        " | {} {:>6.0} ins {:>6.0} cyc {:>6.1} ns",
                        lv.name(),
                        r.ins,
                        r.cyc,
                        r.ns
                    );
                }
                println!();
            }
        }
    }
}

/// The first repair after a pause, per level, as the median and the 90th
/// percentile of many pauses. Levels take turns, so drift hits all alike.
fn idle() {
    let d = Data::new();
    let levels: Vec<Level> = gf256::supported_levels()
        .filter(|&l| l != Level::Scalar)
        .collect();
    let mut dst = vec![0u8; STRIDE];
    let srcs: Vec<&[u8]> = (0..16).map(|k| d.src(k, 1316)).collect();
    let cs: Vec<u8> = (0..16).map(|k| coeff(3, k)).collect();
    for pause_us in [50u64, 1000, 10_000] {
        let rounds = if pause_us > 5000 { 150 } else { 400 };
        let mut first = vec![Vec::new(); levels.len()];
        let mut second = vec![Vec::new(); levels.len()];
        for _ in 0..rounds {
            for (i, &lv) in levels.iter().enumerate() {
                // `set_level` runs the level's kernels (its self-test), so it
                // has to come before the pause.
                assert!(gf256::set_level(lv));
                std::thread::sleep(Duration::from_micros(pause_us));
                for out in [&mut first[i], &mut second[i]] {
                    let t = Instant::now();
                    gf256::mul_sum_copy(black_box(&mut dst[..1316]), &srcs, &cs);
                    out.push(t.elapsed().as_nanos() as u64);
                }
            }
        }
        for (i, lv) in levels.iter().enumerate() {
            first[i].sort_unstable();
            second[i].sort_unstable();
            let at = |v: &[u64], p: usize| v[v.len() * p / 100];
            println!(
                "after {pause_us:>5} us idle  {:<10} first repair {:>6} ns (p90 {:>6})  second {:>6} ns (p90 {:>6})",
                lv.name(),
                at(&first[i], 50),
                at(&first[i], 90),
                at(&second[i], 50),
                at(&second[i], 90),
            );
        }
    }
}

fn mix() {
    let ctr = Counters::open();
    let d = Data::new();
    let dst = vec![0u8; STRIDE];
    let srcs: Vec<&[u8]> = (0..32).map(|k| d.src(k, 1316)).collect();
    let cs: Vec<u8> = (0..32).map(|k| coeff(3, k)).collect();
    // Plain dependent integer work, one multiply per step.
    let plain = |n: u32| {
        let mut x = 0x9E37_79B9u64;
        for _ in 0..n {
            x = black_box(x.wrapping_mul(0x2545_F491_4F6C_DD1D) ^ 7);
        }
        x
    };
    println!("clock held in 400 ms of: plain code only, then kernels and plain code alternating every few us");
    let run = |name: &str, repairs: usize| {
        let (mut ck, mut nk, mut cp, mut np) = (0u64, 0u64, 0u64, 0u64);
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(400) {
            let c0 = ctr.as_ref().map_or((0, 0), Counters::now);
            let t = Instant::now();
            for _ in 0..repairs {
                gf256::mul_sum_copy(black_box(&mut dst.clone()[..1316]), &srcs, &cs);
            }
            nk += t.elapsed().as_nanos() as u64;
            let c1 = ctr.as_ref().map_or((0, 0), Counters::now);
            let t = Instant::now();
            black_box(plain(20_000));
            np += t.elapsed().as_nanos() as u64;
            let c2 = ctr.as_ref().map_or((0, 0), Counters::now);
            ck += c1.1 - c0.1;
            cp += c2.1 - c1.1;
        }
        let plain_ghz = cp as f64 / np.max(1) as f64;
        if repairs == 0 {
            println!("{name:<10} plain code alone       {plain_ghz:>5.3} GHz");
        } else {
            println!(
                "{name:<10} kernels {:>5.3} GHz   plain code beside them {plain_ghz:>5.3} GHz",
                ck as f64 / nk.max(1) as f64,
            );
        }
    };
    for round in 0..3 {
        println!("round {round}");
        run("none", 0);
        for lv in gf256::supported_levels() {
            assert!(gf256::set_level(lv));
            run(lv.name(), 100);
        }
    }
}

/// 512-bit micro-ops per window: uniform windows, and one with shorter sources
/// that goes through the staging driver.
fn width() {
    let Some(ctr) = Counters::open_wide_uops() else {
        println!("no counter for 512-bit micro-ops known for this CPU");
        return;
    };
    let d = Data::new();
    let mut dst = vec![0u8; STRIDE];
    const CALLS: u64 = 100_000;
    for (w, ragged) in [
        (1usize, false),
        (4, false),
        (8, false),
        (10, false),
        (32, false),
        (9, true),
    ] {
        let srcs: Vec<&[u8]> = (0..w)
            .map(|k| d.src(k, if ragged && k % 3 == 1 { 564 } else { 1316 }))
            .collect();
        let cs: Vec<u8> = (0..w).map(|k| coeff(3, k)).collect();
        for copy in [true, false] {
            let form = if copy { "sum_copy" } else { "sum_add" };
            print!(
                "{form:<8} W={w:<2} {:<8}",
                if ragged { "ragged" } else { "1316" }
            );
            for lv in gf256::supported_levels() {
                assert!(gf256::set_level(lv));
                let c0 = ctr.now();
                for _ in 0..CALLS {
                    let dst = black_box(&mut dst[..1316]);
                    if copy {
                        gf256::mul_sum_copy(dst, &srcs, black_box(&cs));
                    } else {
                        gf256::mul_sum_add(dst, &srcs, black_box(&cs));
                    }
                }
                let c1 = ctr.now();
                // A virtual machine's counters can be taken away; a zero from
                // one that does not run would read as a pass.
                assert!(c1.1 > c0.1, "the counters stand still: run it again");
                assert!(
                    lv != Level::Gfni512 || c1.0 > c0.0,
                    "512-bit micro-ops are not being counted"
                );
                let per = |n: u64| n as f64 / CALLS as f64;
                print!(
                    " | {} {:.2} of {:.0} ins",
                    lv.name(),
                    per(c1.0 - c0.0),
                    per(c1.1 - c0.1)
                );
            }
            println!();
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "count".into());
    let filter = args.next().unwrap_or_default();
    println!(
        "supported {:?}, automatic choice {:?}",
        gf256::supported_levels().collect::<Vec<_>>(),
        gf256::detect()
    );
    match mode.as_str() {
        "count" => count(&filter),
        "align" => align(&filter),
        "idle" => idle(),
        "mix" => mix(),
        "width" => width(),
        other => eprintln!("unknown mode {other}: count, align, idle, mix or width"),
    }
}
