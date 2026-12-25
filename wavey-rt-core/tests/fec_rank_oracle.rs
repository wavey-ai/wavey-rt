//! The sliding-window decoder against an exact-rank oracle.
//!
//! The decoder has to deliver a lost packet at the very event (repair or late
//! source) that makes it solvable, and never one that is not. The oracle here
//! shares nothing with the decoder but the coefficient function, which is
//! part of the wire format: it keeps every raw equation, multiplies in the
//! field one bit at a time and starts its elimination over after each event.

use std::collections::{BTreeMap, BTreeSet};
use wavey_rt_core::fec::{coeff_for, encode_repair, FecDecoder, SourceMeta, MAX_SYMBOL_LEN};

/// Equations the decoder keeps pending at most.
const TABLE: usize = 512;

/// Most heap a decoder may hold: every buffer of a full table at its largest,
/// and as much again for the lists.
const HEAP: usize = TABLE * (256 + MAX_SYMBOL_LEN) + 128 * 1024;

/// Product in GF(2^8) modulo x^8 + x^4 + x^3 + x^2 + 1, one bit at a time.
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        a = (a << 1) ^ if a & 0x80 != 0 { 0x1D } else { 0 };
        b >>= 1;
    }
    p
}

/// Multiplicative inverse as `a^254`.
fn gf_inv(a: u8) -> u8 {
    let mut r = 1;
    for _ in 0..254 {
        r = gf_mul(r, a);
    }
    r
}

/// 64-bit xorshift*.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 33) as usize) % n
    }
    fn between(&mut self, lo: usize, hi: usize) -> usize {
        lo + self.below(hi - lo + 1)
    }
    fn chance(&mut self, permille: usize) -> bool {
        self.below(1000) < permille
    }
}

/// An equation: coefficient by packet position.
type Row = BTreeMap<usize, u8>;

/// `row -= f * other`, dropping zero coefficients.
fn subtract(row: &mut Row, other: &Row, f: u8) {
    for (&q, &c) in other {
        let v = row.entry(q).or_insert(0);
        *v ^= gf_mul(c, f);
        if *v == 0 {
            row.remove(&q);
        }
    }
}

/// Everything the receiver was told, and what follows from it.
#[derive(Default)]
struct Oracle {
    known: BTreeSet<usize>,
    /// The part of `known` a receiver has: a packet that becomes solvable
    /// after it was given up is not delivered.
    held: BTreeSet<usize>,
    rows: Vec<Row>,
}

impl Oracle {
    /// Packets that `rows` and `known` determine. Rebuilt from the raw
    /// equations every time; only equations that say nothing new are dropped.
    fn solvable(&mut self) -> BTreeSet<usize> {
        let mut basis: BTreeMap<usize, Row> = BTreeMap::new();
        let known = &self.known;
        self.rows.retain_mut(|raw| {
            raw.retain(|q, _| !known.contains(q));
            let mut row = raw.clone();
            for (&pivot, b) in &basis {
                if let Some(&f) = row.get(&pivot) {
                    subtract(&mut row, b, f);
                }
            }
            let Some((&pivot, &lead)) = row.iter().next() else {
                return false;
            };
            let inv = gf_inv(lead);
            row.values_mut().for_each(|c| *c = gf_mul(*c, inv));
            for b in basis.values_mut() {
                if let Some(&f) = b.get(&pivot) {
                    subtract(b, &row, f);
                }
            }
            basis.insert(pivot, row);
            true
        });
        basis
            .iter()
            .filter(|(_, row)| row.len() == 1)
            .map(|(&q, _)| q)
            .collect()
    }

    /// Records everything solvable as known and returns the part of it the
    /// receiver still wants.
    fn settle(&mut self, floor: usize) -> BTreeSet<usize> {
        let mut all = self.solvable();
        self.known.extend(&all);
        all.retain(|&q| q >= floor);
        self.held.extend(&all);
        all
    }

    /// Equations a complete decoder has to hold: those left after every
    /// expired packet has been eliminated from the others.
    fn pending(&mut self, floor: usize) -> usize {
        let rank = |rows: &mut dyn Iterator<Item = Row>| {
            let mut basis: BTreeMap<usize, Row> = BTreeMap::new();
            for mut row in rows {
                while let Some((&q, &c)) = row.iter().next() {
                    if let Some(b) = basis.get(&q) {
                        subtract(&mut row, b, gf_mul(c, gf_inv(b[&q])));
                    } else {
                        basis.insert(q, row);
                        break;
                    }
                }
            }
            basis.len()
        };
        let known = &self.known;
        let live = |lo: usize, hi: usize| {
            self.rows.iter().map(move |r| -> Row {
                r.range(lo..hi)
                    .filter(|(q, _)| !known.contains(q))
                    .map(|(&q, &c)| (q, c))
                    .collect()
            })
        };
        rank(&mut live(0, usize::MAX)) - rank(&mut live(0, floor))
    }
}

/// Shape of one family of random streams.
#[derive(Clone, Copy, Debug)]
struct Link {
    /// Packets per stream.
    packets: usize,
    /// Widest repair window.
    window: usize,
    /// One repair after this many packets (upper bound, drawn per stream).
    every: usize,
    /// Loss per thousand, and the mean length of a loss burst.
    loss: usize,
    burst: usize,
    /// Thousandths of the packets that are held back, and by how many slots.
    held: usize,
    hold: usize,
    /// Thousandths of the lost packets that are sent again.
    again: usize,
    /// Packets this far behind the newest are given up. 0: never.
    keep: usize,
}

#[derive(Clone, Copy)]
enum Event {
    Source(usize),
    Repair { base: usize, len: usize, seed: u16 },
}

#[derive(Default, Debug)]
struct Tally {
    lost: usize,
    solvable: usize,
    late: usize,
    never: usize,
    /// Packets handed out although the receiver already had them.
    again: usize,
    first: Option<String>,
}

fn packet(pos: usize, salt: u64) -> (SourceMeta, Vec<u8>) {
    let mut r = Rng::new(salt ^ (pos as u64) << 20);
    let len = if r.chance(100) { 0 } else { r.between(1, 48) };
    let meta = SourceMeta {
        payload_len: len as u16,
        frame_id: r.next() as u32,
        frag_idx: (pos % 7) as u16,
        frag_count: 7,
        timestamp_us: r.next() as u32,
        flags: r.next() as u8,
    };
    (meta, (0..len).map(|_| r.next() as u8).collect())
}

/// Arrival order of one stream: lost, late, repeated and overtaking packets.
/// Sources leave in the even slots, repairs in the odd ones.
fn schedule(l: &Link, r: &mut Rng) -> (Vec<Event>, usize) {
    let mut wire: Vec<(usize, u64, Event)> = Vec::new();
    let mut lost = 0;
    let mut bad = false;
    // Two-state loss with the wanted rate and mean burst length.
    let enter = l.loss * 1000 / (l.burst * (1000 - l.loss));
    let every = r.between(1, l.every);
    for pos in 0..l.packets {
        let mut drop = |r: &mut Rng| {
            bad = if bad {
                !r.chance(1000 / l.burst)
            } else {
                r.chance(enter)
            };
            bad
        };
        let mut send = |r: &mut Rng, slot: usize, ev: Event| {
            let late = if r.chance(l.held) {
                r.between(1, l.hold)
            } else {
                0
            };
            wire.push((slot + late, r.next(), ev));
            if r.chance(20) {
                wire.push((slot + late + r.below(9), r.next(), ev));
            }
        };
        if drop(r) {
            lost += 1;
            if r.chance(l.again) {
                let after = r.between(1, 2 * l.window);
                send(r, 2 * (pos + after), Event::Source(pos));
            }
        } else {
            send(r, 2 * pos, Event::Source(pos));
        }
        if (pos + 1) % every == 0 {
            // Mostly the newest packets, sometimes an older stretch.
            let len = r.between(1, l.window.min(pos + 1));
            let end = if r.chance(250) {
                r.between(len, pos + 1)
            } else {
                pos + 1
            };
            let seed = r.next() as u16;
            if !drop(r) {
                send(
                    r,
                    2 * pos + 1,
                    Event::Repair {
                        base: end - len,
                        len,
                        seed,
                    },
                );
            }
        }
    }
    wire.sort_by_key(|&(slot, tie, _)| (slot, tie));
    (wire.into_iter().map(|(_, _, ev)| ev).collect(), lost)
}

/// Runs one stream and adds its comparison to `t`.
fn run(l: &Link, seed: u64, t: &mut Tally) {
    let mut r = Rng::new(seed);
    let first_seq = match r.below(3) {
        0 => 0,
        1 => (r.next() as u32) | 1,
        _ => u32::MAX - r.below(l.packets) as u32,
    };
    let (events, lost) = schedule(l, &mut r);
    t.lost += lost;
    let sent: Vec<_> = (0..l.packets).map(|p| packet(p, seed)).collect();
    let pos_of = |seq: u32| seq.wrapping_sub(first_seq) as usize;
    let seq_of = |pos: usize| first_seq.wrapping_add(pos as u32);

    let mut dec = FecDecoder::new();
    let mut oracle = Oracle::default();
    let mut have: BTreeSet<usize> = BTreeSet::new();
    let mut owed: BTreeSet<usize> = BTreeSet::new();
    let (mut newest, mut floor) = (0usize, 0usize);
    let mut sym = [0u8; MAX_SYMBOL_LEN];

    for (step, &ev) in events.iter().enumerate() {
        let mut got = BTreeSet::new();
        let take = |q: u32, m: SourceMeta, p: &[u8]| {
            let pos = pos_of(q);
            assert_eq!(
                m, sent[pos].0,
                "{l:?} seed {seed} step {step}: metadata of {pos}"
            );
            assert_eq!(
                p, sent[pos].1,
                "{l:?} seed {seed} step {step}: payload of {pos}"
            );
            assert!(got.insert(pos), "{pos} delivered twice in one call");
        };
        let n;
        match ev {
            Event::Source(pos) => {
                newest = newest.max(pos);
                if pos >= floor && have.insert(pos) {
                    oracle.known.insert(pos);
                    oracle.held.insert(pos);
                }
                let (m, p) = &sent[pos];
                n = dec.on_source_received(seq_of(pos), *m, p, take);
            }
            Event::Repair { base, len, seed: s } => {
                let sym_len = encode_repair(
                    seq_of(base),
                    len as u16,
                    s,
                    |q| sent.get(pos_of(q)).map(|(m, p)| (*m, p.as_slice())),
                    &mut sym,
                )
                .unwrap();
                n = dec.on_repair(
                    seq_of(base),
                    len as u16,
                    s,
                    &sym[..sym_len],
                    |q| {
                        let pos = pos_of(q);
                        have.contains(&pos)
                            .then(|| (sent[pos].0, sent[pos].1.as_slice()))
                    },
                    |q| pos_of(q) < floor,
                    take,
                );
                // A window that reaches back to a packet already given up is
                // refused by contract, so the oracle does not see it either.
                if (base..base + len).all(|q| q >= floor || oracle.held.contains(&q)) {
                    let row = (0..len)
                        .map(|i| (base + i, coeff_for(s, i as u16)))
                        .collect();
                    oracle.rows.push(row);
                }
            }
        }
        assert_eq!(
            n,
            got.len(),
            "{l:?} seed {seed} step {step}: returned count"
        );
        let due = oracle.settle(floor);
        t.solvable += due.len();
        owed.extend(&due);
        let delivered = got.len();
        got.retain(|q| !have.contains(q));
        t.again += delivered - got.len();
        for q in &got {
            assert!(
                owed.contains(q),
                "{l:?} seed {seed} step {step}: {q} is not solvable"
            );
        }
        have.extend(&got);
        if (got != due || got.len() != delivered) && t.first.is_none() {
            t.first = Some(format!(
                "{l:?} seed {seed} step {step}: solvable now {due:?}, delivered {got:?}"
            ));
        }
        t.late += got.difference(&due).count();
        owed.retain(|q| !have.contains(q));
        if t.first.is_none() && step % 16 == 0 {
            let pending = oracle.pending(floor);
            assert_eq!(
                dec.active_pivots(),
                pending,
                "{l:?} seed {seed} step {step}: equations held"
            );
        }
        if l.keep > 0 && newest + 1 > floor + l.keep {
            floor = newest + 1 - l.keep;
            dec.evict_before(seq_of(floor));
        }
    }
    t.never += owed.len();
}

/// Many streams of one family; `streams` is scaled down for debug builds.
fn check(name: &str, l: Link, streams: u64) {
    let streams = if cfg!(debug_assertions) {
        streams.div_ceil(8)
    } else {
        streams
    };
    let mut t = Tally::default();
    for seed in 1..=streams {
        run(&l, seed, &mut t);
    }
    println!(
        "{name}: {streams} streams, {} lost, {} solvable from repairs, {} delivered late, {} never, {} twice",
        t.lost, t.solvable, t.late, t.never, t.again
    );
    assert!(t.solvable > 0);
    assert!(
        t.late + t.never + t.again == 0,
        "{name}: of {} solvable packets {} came late, {} never and {} twice; first: {}",
        t.solvable,
        t.late,
        t.never,
        t.again,
        t.first.unwrap_or_default()
    );
}

const BASE: Link = Link {
    packets: 300,
    window: 64,
    every: 8,
    loss: 50,
    burst: 1,
    held: 0,
    hold: 1,
    again: 0,
    keep: 0,
};

#[test]
fn random_loss_in_order() {
    check("random loss, in order", Link { loss: 120, ..BASE }, 400);
}

#[test]
fn burst_loss_in_order() {
    check("bursts, in order", Link { burst: 5, ..BASE }, 400);
}

#[test]
fn burst_loss_giving_up() {
    check(
        "bursts, giving up",
        Link {
            burst: 5,
            loss: 100,
            keep: 128,
            ..BASE
        },
        400,
    );
}

/// Few unknowns and many equations: coefficients cancel by chance once in
/// 255 times, so short dense streams see every order of cancellation.
#[test]
fn small_dense_windows() {
    let l = Link {
        packets: 120,
        window: 6,
        every: 2,
        loss: 420,
        burst: 2,
        ..BASE
    };
    check("small windows", l, 4000);
}

#[test]
fn small_dense_windows_giving_up() {
    let l = Link {
        packets: 120,
        window: 6,
        every: 2,
        loss: 420,
        burst: 2,
        ..BASE
    };
    check(
        "small windows, giving up",
        Link {
            keep: 7,
            held: 200,
            hold: 8,
            ..l
        },
        4000,
    );
}

/// Held-back, repeated and resent packets; repairs that overtake sources.
const UNRULY: Link = Link {
    held: 300,
    hold: 80,
    again: 500,
    loss: 150,
    burst: 3,
    every: 4,
    ..BASE
};

#[test]
fn reordered_repeated_and_resent() {
    check(
        "reordered",
        Link {
            packets: 200,
            window: 24,
            ..UNRULY
        },
        800,
    );
}

#[test]
fn reordered_giving_up() {
    check(
        "reordered, giving up",
        Link {
            packets: 200,
            window: 24,
            keep: 30,
            ..UNRULY
        },
        800,
    );
}

#[test]
fn reordered_wide_windows() {
    check("reordered, wide", UNRULY, 100);
}

/// The smallest event orders that need complete elimination. Packets 0.. are
/// all lost; the last event has to deliver exactly `due`.
#[test]
fn minimal_orders() {
    use Event::{Repair, Source};
    let r = |base, len, seed| Repair { base, len, seed };
    let cases: [(&str, &[Event], &[usize]); 4] = [
        (
            "a packet solved while another row waits its turn reaches that row",
            &[r(1, 2, 66), r(0, 3, 108), r(0, 3, 104)],
            &[0, 1, 2],
        ),
        (
            "a packet solved by a late source reaches every row the source touched",
            &[r(0, 4, 263), r(2, 2, 223), r(0, 4, 51), Source(1)],
            &[0, 2, 3],
        ),
        (
            "a new row is reduced at its later terms, not only at its lead",
            &[r(1, 2, 94), r(0, 3, 205)],
            &[0],
        ),
        (
            "the same, seen when a late source arrives",
            &[r(2, 2, 165), r(0, 4, 85), Source(1)],
            &[0],
        ),
    ];
    for (what, events, due) in cases {
        let mut rx = Receiver::new(4, 0);
        for (i, &ev) in events.iter().enumerate() {
            let mut got = rx.feed(ev);
            got.sort();
            let want = if i + 1 == events.len() { due } else { &[] };
            assert_eq!(got, want, "{what}: event {i}");
        }
    }
}

/// A receiver that never gives up, for hand-written event orders.
struct Receiver {
    dec: FecDecoder,
    first: u32,
    sent: Vec<(SourceMeta, Vec<u8>)>,
    have: BTreeSet<usize>,
}

impl Receiver {
    fn new(packets: usize, first: u32) -> Self {
        Self {
            dec: FecDecoder::new(),
            first,
            sent: (0..packets).map(|p| packet(p, 9)).collect(),
            have: BTreeSet::new(),
        }
    }

    /// Feeds one event and returns what was delivered, in order of delivery.
    fn feed(&mut self, ev: Event) -> Vec<usize> {
        let Self {
            dec,
            first,
            sent,
            have,
        } = self;
        let first = *first;
        let pos_of = |q: u32| q.wrapping_sub(first) as usize;
        let get = |q: u32| sent.get(pos_of(q)).map(|(m, p)| (*m, p.as_slice()));
        let mut got = Vec::new();
        let take = |q: u32, m: SourceMeta, p: &[u8]| {
            assert_eq!(Some((m, p)), get(q), "bytes of {}", pos_of(q));
            got.push(pos_of(q));
        };
        let n = match ev {
            Event::Source(pos) => {
                have.insert(pos);
                let (m, p) = &sent[pos];
                dec.on_source_received(first.wrapping_add(pos as u32), *m, p, take)
            }
            Event::Repair { base, len, seed } => {
                let mut sym = [0u8; MAX_SYMBOL_LEN];
                let base = first.wrapping_add(base as u32);
                let n = encode_repair(base, len as u16, seed, get, &mut sym).unwrap();
                let known = |q| get(q).filter(|_| have.contains(&pos_of(q)));
                dec.on_repair(base, len as u16, seed, &sym[..n], known, |_| false, take)
            }
        };
        assert_eq!(n, got.len());
        for &q in &got {
            assert!(have.insert(q), "{q} delivered again");
        }
        got
    }
}

/// One lost packet more than the decoder keeps equations: the last equation
/// must still be used, not refused because the table is full.
#[test]
fn full_table_still_solves() {
    const LOST: usize = TABLE + 1;
    let run = |salt: usize| {
        let mut rx = Receiver::new(LOST, u32::MAX - 100);
        for i in 0..LOST {
            assert_eq!(rx.dec.active_pivots(), i);
            let got = rx.feed(Event::Repair {
                // Three overlapping stretches, none with enough equations of
                // its own.
                base: [0, 128, LOST - 256][i % 3],
                len: 256,
                seed: (salt * LOST + i) as u16,
            });
            if !got.is_empty() {
                return got;
            }
        }
        vec![]
    };
    // One equation short, each packet has a chance of 1 in 256 to be solvable
    // already. Take a stream where none is.
    let all = (0..100).map(run).find(|got| got.len() == LOST);
    // Newest first: see `deliver_solved` for what depends on it.
    assert_eq!(all.unwrap(), (0..LOST).rev().collect::<Vec<_>>());
}

/// With more equations pending than the decoder keeps, the oldest stay (their
/// resends come first) and so do those the repair window still covers. What
/// goes is what the window has just left behind.
#[test]
fn overflow_keeps_the_oldest_and_the_newest() {
    const PAIRS: usize = TABLE + 44;
    let mut rx = Receiver::new(2 * PAIRS, 0);
    // Where an earlier, abandoned stream got to is of no concern.
    let sym = [1; 100];
    rx.dec
        .on_repair(1_000_000, 2, 0, &sym, |_| None, |_| false, |_, _, _| ());
    assert_eq!(rx.dec.active_pivots(), 1);
    rx.dec.clear();
    for i in 0..PAIRS {
        let ev = Event::Repair {
            base: 2 * i,
            len: 2,
            seed: 7,
        };
        assert_eq!(rx.feed(ev), []);
        assert_eq!(rx.dec.active_pivots(), (i + 1).min(TABLE));
    }
    for i in 0..PAIRS {
        let got = rx.feed(Event::Source(2 * i));
        let kept = i < TABLE - 1 || i == PAIRS - 1;
        assert_eq!(got, if kept { vec![2 * i + 1] } else { vec![] }, "pair {i}");
    }
}

/// More is lost than the repairs make up for, so equations pile up until the
/// resends come, and there are more than the table takes. The resends are lossy
/// too: what the kept equations are for is the packets lost twice. Giving up
/// the oldest equations, each just before its resends, recovers next to none.
#[test]
fn equations_kept_through_an_overflow_repair_lost_resends() {
    const PACKETS: usize = 20_000;
    const WINDOW: usize = 64;
    const RTT: usize = 5_000;
    let mut r = Rng::new(3);
    let mut rx = Receiver::new(PACKETS, u32::MAX - 9_000);
    let mut lost_twice = 0;
    let mut recovered = 0;
    let mut full = 0;
    for pos in 0..PACKETS {
        if !r.chance(250) {
            recovered += rx.feed(Event::Source(pos)).len();
        }
        if pos >= RTT && !rx.have.contains(&(pos - RTT)) {
            if r.chance(250) {
                lost_twice += 1;
            } else {
                recovered += rx.feed(Event::Source(pos - RTT)).len();
            }
        }
        if pos >= WINDOW && pos % 5 == 0 && !r.chance(250) {
            recovered += rx
                .feed(Event::Repair {
                    base: pos + 1 - WINDOW,
                    len: WINDOW,
                    seed: r.next() as u16,
                })
                .len();
            full += (rx.dec.active_pivots() == TABLE) as usize;
        }
    }
    println!("{recovered} recovered, {lost_twice} never, table full {full} times");
    assert!(full > 500, "the table never overflowed: {full}");
    assert!(recovered > 1_200, "recovered only {recovered}");
}

/// Repairs whose windows are chained, each starting on the last packet of the
/// one before with nothing received, or overlapping more. An equation reduced
/// by its neighbours must not come to cover all their windows: that takes tens
/// of megabytes and milliseconds per repair.
#[test]
fn chained_windows_stay_narrow() {
    for (step, len) in [(255u32, 256u16), (128, 256), (1, 256), (31, 32), (200, 256)] {
        let mut dec = FecDecoder::new();
        let sym = [0x5A; MAX_SYMBOL_LEN];
        for i in 0..2048u32 {
            let base = (u32::MAX - 100_000).wrapping_add(i * step);
            // Holes in some windows, so that not all starts are taken.
            let have = |q: u32| q.wrapping_mul(0x9E37_79B9) >> 30 == 0 && step == 200;
            let meta = SourceMeta {
                frag_count: 1,
                ..SourceMeta::default()
            };
            let known = |q: u32| have(q).then_some((meta, &[][..]));
            dec.on_repair(base, len, i as u16, &sym, known, |_| false, |_, _, _| {});
            assert!(dec.active_pivots() <= TABLE);
            assert!(
                dec.heap_bytes() <= HEAP,
                "step {step} repair {i}: {} bytes",
                dec.heap_bytes()
            );
        }
        assert!(dec.active_pivots() > 200, "{}", dec.active_pivots());
    }
}

/// An equation that solves to something that cannot be a packet, because a
/// corrupt repair went into it, is dropped before it reaches other rows.
#[test]
fn corrupt_solution_stays_out_of_the_other_rows() {
    let mut rx = Receiver::new(4, 77);
    let r = |base, len, seed| Event::Repair { base, len, seed };
    assert_eq!(rx.feed(r(0, 4, 1)), []);
    assert_eq!(rx.feed(r(2, 2, 2)), []);

    // Together with the second row this determines packet 3, as one with a
    // fragment index far beyond its fragment count.
    let mut sym = [0u8; MAX_SYMBOL_LEN];
    let sent = rx.sent.clone();
    let get = |q: u32| sent.get(q as usize - 77).map(|(m, p)| (*m, p.as_slice()));
    let n = encode_repair(79, 2, 3, get, &mut sym).unwrap();
    sym[6] ^= 0xFF;
    let none = |_: u32| None;
    let got = rx.dec.on_repair(
        79,
        2,
        3,
        &sym[..n],
        none,
        |_| false,
        |q, _, _| panic!("{q}"),
    );
    assert_eq!(got, 0);
    assert_eq!(rx.dec.active_pivots(), 2);

    // Both rows still say what they said (`feed` compares the bytes).
    assert_eq!(rx.feed(Event::Source(3)), [2]);
    assert_eq!(rx.feed(Event::Source(0)), [1]);
}

/// A repair that says nothing new is counted, whether it is a copy of a
/// pending one or follows from several.
#[test]
fn repairs_that_say_nothing_new_are_counted() {
    let mut rx = Receiver::new(8, 5);
    let r = |base, len, seed| Event::Repair { base, len, seed };
    assert_eq!(rx.feed(r(0, 8, 1)), []);
    assert_eq!(rx.feed(r(2, 5, 9)), []);
    assert_eq!((rx.dec.active_pivots(), rx.dec.redundant_repairs), (2, 0));
    for (i, ev) in [r(0, 8, 1), r(2, 5, 9), r(0, 8, 1)].into_iter().enumerate() {
        assert_eq!(rx.feed(ev), []);
        assert_eq!(
            (rx.dec.active_pivots(), rx.dec.redundant_repairs),
            (2, i as u64 + 1)
        );
    }
    // Nothing missing in the window: no equation at all.
    for pos in 2..7 {
        rx.feed(Event::Source(pos));
    }
    let before = rx.dec.redundant_repairs;
    assert_eq!(rx.feed(r(2, 5, 4)), []);
    assert_eq!(rx.dec.redundant_repairs, before + 1);
}

/// Equations about sequence numbers far ahead, which nothing will ever
/// resolve, must not keep the decoder from repairing the present.
#[test]
fn far_ahead_equations_are_displaced() {
    let mut rx = Receiver::new(64, 1_000);
    let mut r = Rng::new(5);
    for i in 0..2 * TABLE as u32 {
        let mut sym = vec![0u8; 200];
        sym.iter_mut().for_each(|b| *b = r.next() as u8);
        let base = 1_000_000 + i * 300;
        let n = rx.dec.on_repair(
            base,
            200,
            i as u16,
            &sym,
            |_| None,
            |_| false,
            |_, _, _| panic!("nothing is solvable"),
        );
        assert_eq!(n, 0);
    }
    assert_eq!(rx.dec.active_pivots(), TABLE, "the table is full of them");
    for pos in (0..64).filter(|p| !(20..28).contains(p)) {
        assert_eq!(rx.feed(Event::Source(pos)), []);
    }
    let mut delivered = Vec::new();
    for seed in 0..8 {
        delivered.extend(rx.feed(Event::Repair {
            base: 0,
            len: 64,
            seed,
        }));
    }
    assert_eq!(delivered, (20..28).rev().collect::<Vec<_>>());
}

/// Random bytes for repairs, windows anywhere ahead of the floor, sources
/// that contradict earlier ones: no panic, a bounded table, bounded buffers,
/// and a decoder that works again once the garbage has been given up.
#[test]
fn hostile_repairs_are_contained() {
    let rounds = if cfg!(debug_assertions) {
        3_000
    } else {
        40_000
    };
    for seed in 0..4u64 {
        let mut r = Rng::new(1_000 + seed);
        let mut dec = FecDecoder::new();
        let mut floor = r.next() as u32;
        let junk: Vec<u8> = (0..4096).map(|_| r.next() as u8).collect();
        let ahead = |r: &mut Rng, floor: u32| {
            // Mostly near, so that equations overlap; sometimes anywhere the
            // 32-bit comparison still calls "ahead".
            let far = if r.chance(20) {
                r.next() as u32 >> 1
            } else {
                r.below(400) as u32
            };
            floor.wrapping_add(far)
        };
        for _ in 0..rounds {
            let mut meta = SourceMeta::decode_prefix(&junk[r.below(4000)..]).unwrap();
            let at = r.below(2000);
            if r.chance(300) {
                meta.payload_len = r.below(1457) as u16;
                let pay = &junk[at..at + r.below(1457)];
                dec.on_source_received(ahead(&mut r, floor), meta, pay, |_, m, p| {
                    assert_eq!(m.payload_len as usize, p.len());
                });
            } else {
                let base = ahead(&mut r, floor);
                let len = if r.chance(900) {
                    r.between(1, 12)
                } else {
                    r.below(400)
                } as u16;
                let sym = &junk[at..at + r.below(1500)];
                let present = r.below(1000);
                let known = |q: u32| {
                    let c = q.wrapping_mul(0x9E37_79B9) >> 16;
                    let plen = c % 64;
                    let m = SourceMeta {
                        payload_len: plen as u16,
                        ..meta
                    };
                    (c as usize % 1000 < present).then(|| (m, &junk[..plen as usize]))
                };
                let gone = |q: u32| (q.wrapping_sub(floor) as i32) < 0;
                dec.on_repair(base, len, r.next() as u16, sym, known, gone, |_, m, p| {
                    assert_eq!(m.payload_len as usize, p.len());
                    assert!(m.frag_idx < m.frag_count);
                });
            }
            assert!(dec.active_pivots() <= TABLE);
            if r.chance(30) {
                floor = floor.wrapping_add(r.below(200) as u32);
                dec.evict_before(floor);
            }
        }
        assert!(dec.heap_bytes() <= HEAP, "{}", dec.heap_bytes());

        // Everything up to here is given up; the next burst decodes.
        let first = floor.wrapping_add(1 << 30);
        dec.evict_before(first);
        dec.evict_before(first.wrapping_add(1 << 30));
        assert_eq!(dec.active_pivots(), 0);
        let mut rx = Receiver {
            dec,
            ..Receiver::new(16, first.wrapping_add(1 << 30))
        };
        let mut delivered = Vec::new();
        for s in 0..16 {
            delivered.extend(rx.feed(Event::Repair {
                base: 0,
                len: 16,
                seed: s,
            }));
        }
        delivered.sort();
        assert_eq!(delivered, (0..16).collect::<Vec<_>>());
    }
}

/// The oracle itself, against the definition of "determined": removing the
/// packet's column lowers the rank by one.
#[test]
fn oracle_agrees_with_the_rank_definition() {
    fn rank(mut m: Vec<Vec<u8>>) -> usize {
        let cols = m.first().map_or(0, Vec::len);
        let mut r = 0;
        for c in 0..cols {
            let Some(p) = (r..m.len()).find(|&i| m[i][c] != 0) else {
                continue;
            };
            m.swap(r, p);
            let pivot = m[r].clone();
            let inv = gf_inv(pivot[c]);
            for row in &mut m[r + 1..] {
                let f = gf_mul(row[c], inv);
                for (d, s) in row.iter_mut().zip(&pivot) {
                    *d ^= gf_mul(*s, f);
                }
            }
            r += 1;
        }
        r
    }
    let mut r = Rng::new(77);
    let (mut some, mut none) = (0, 0);
    for _ in 0..2_000 {
        let (rows, cols) = (r.between(1, 6), r.between(1, 7));
        // Coefficients from a tiny set, so that rows often depend on each other.
        let m: Vec<Vec<u8>> = (0..rows)
            .map(|_| (0..cols).map(|_| r.below(3) as u8).collect())
            .collect();
        let mut oracle = Oracle::default();
        for row in &m {
            let row: Row = row
                .iter()
                .copied()
                .enumerate()
                .filter(|&(_, c)| c != 0)
                .collect();
            oracle.rows.push(row);
        }
        let solvable = oracle.solvable();
        let full = rank(m.clone());
        for c in 0..cols {
            let without: Vec<Vec<u8>> = m
                .iter()
                .map(|row| [&row[..c], &row[c + 1..]].concat())
                .collect();
            let determined = rank(without) + 1 == full;
            assert_eq!(solvable.contains(&c), determined, "{m:?} column {c}");
            if determined {
                some += 1;
            } else {
                none += 1;
            }
        }
    }
    assert!(some > 500 && none > 500, "{some} {none}");
}
