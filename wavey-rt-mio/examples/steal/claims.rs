//! Who may work on which chunk of state, when several threads share it.
//!
//! [`Claims`] holds a fixed set of values ("chunks"), each at home with one
//! worker thread. Any thread may *mark* a chunk: there is work for it. Any
//! worker may *take* a marked chunk: a [`Claim`] gives it `&mut T` until it
//! drops it. A worker looks at its own chunks first and at the others' when it
//! has nothing left; that is the stealing.
//!
//! All of a home's scheduling state is one 64-bit word: for each of its at
//! most [`MAX_PER_HOME`] chunks a *marked* bit (low half) and a *held* bit
//! (high half).
//!
//! - `mark` sets marked bits: one `fetch_or` however many chunks it is for.
//! - `take` moves a chunk from marked to held if it is marked and not held:
//!   one compare-exchange. Marking a chunk that is held is remembered, and
//!   nobody else can take it meanwhile.
//! - dropping a claim clears its held bit: one `fetch_and`. If the chunk was
//!   marked again meanwhile, it can be taken again from then on.
//!
//! Because every transition is on the same word, there is one order of
//! events per chunk and no window in which a mark is lost: it lands either
//! before the holder lets go (who finds it on its next look) or after (and the
//! chunk can be taken by whoever looks). Nothing here blocks, spins, allocates or makes
//! a system call; a compare-exchange is repeated only when another thread
//! changed the word, that is, made progress.
//!
//! Sleeping is the caller's business, with one rule. A worker that wants to
//! sleep announces it (a `SeqCst` store), *then* looks at
//! [`can_take`](Claims::can_take) once more, and sleeps only if that says no.
//! Whoever marks does so *before* it looks for the announcement (`SeqCst`).
//! Then one of the two sees the other. A holder must look again after
//! dropping a claim, as any worker loop does: a mark that came while it held
//! the chunk woke, if anybody, the home thread, which could not take it.
//!
//! For that reason a thief takes whatever it finds. A version that left a
//! worker its only marked chunk (`min_backlog` 2) broke the rule: the home
//! thread slept because the chunk was held, and the thief, having let go,
//! because it was not allowed to take it.
//!
//! What a deque of task ids (crossbeam-deque, st3) would add is an order and
//! room for tasks that come into being. Chunks here are fixed and a chunk is
//! at most once in the set, so a bit says all there is to say; and only a
//! deque's owner can push to it, while here the threads that find the work
//! (ingest, key exchange) are never the ones that do it.

use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};

/// Most chunks one worker can be home to.
pub const MAX_PER_HOME: usize = 32;

const HELD: u32 = 32;

/// Aligned so that neither a home's word nor a chunk shares a cache line (or
/// its prefetched neighbour) with another thread's.
#[repr(align(128))]
struct Padded<T>(T);

struct Home<T> {
    word: Padded<AtomicU64>,
    chunks: Box<[Padded<UnsafeCell<T>>]>,
}

/// See the [module](self) text.
pub struct Claims<T> {
    homes: Box<[Home<T>]>,
}

// SAFETY: a `&Claims<T>` gives access to a `T` only through a `Claim`, and a
// chunk's held bit is set by exactly one claim at a time (`Claims::acquire`).
// So `T` moves between threads, which `Send` allows, and is never shared. The
// bit is taken with `Acquire` and given back with `Release`.
unsafe impl<T: Send> Sync for Claims<T> {}

#[inline]
fn free(word: u64) -> u32 {
    word as u32 & !((word >> HELD) as u32)
}

impl<T> Claims<T> {
    /// `homes[w]`: the chunks of worker `w`. Nothing is marked.
    ///
    /// # Panics
    /// If a worker has more than [`MAX_PER_HOME`].
    pub fn new(homes: Vec<Vec<T>>) -> Self {
        let homes = homes
            .into_iter()
            .map(|chunks| {
                assert!(chunks.len() <= MAX_PER_HOME, "{} chunks for one worker, at most {MAX_PER_HOME}", chunks.len());
                Home {
                    word: Padded(AtomicU64::new(0)),
                    chunks: chunks.into_iter().map(|c| Padded(UnsafeCell::new(c))).collect(),
                }
            })
            .collect();
        Self { homes }
    }

    /// Number of chunks at home with worker `home`.
    pub fn len(&self, home: usize) -> usize {
        self.homes[home].chunks.len()
    }

    /// There is work for the chunks of `home` whose bits are set in `mask`.
    /// What the caller wrote before is visible to whoever takes them.
    #[inline]
    pub fn mark(&self, home: usize, mask: u32) {
        debug_assert!(self.len(home) == MAX_PER_HOME || mask >> self.len(home) == 0, "no such chunk: {mask:#x}");
        self.homes[home].word.0.fetch_or(u64::from(mask), Ordering::SeqCst);
    }

    /// Chunks of `home` that can be taken now.
    #[inline]
    pub fn ready(&self, home: usize) -> u32 {
        free(self.homes[home].word.0.load(Ordering::SeqCst))
    }

    /// Takes the first marked chunk of `home` after index `after`, going
    /// round: a worker that passes the index it took last serves its chunks
    /// in turn, however often some of them are marked.
    #[inline]
    pub fn take(&self, home: usize, after: u32) -> Option<Claim<'_, T>> {
        let from = (after + 1) % MAX_PER_HOME as u32;
        self.acquire(home, |free| (free.rotate_right(from).trailing_zeros() + from) % MAX_PER_HOME as u32)
    }

    /// Takes a chunk from the worker (not `me`) with the most of them waiting.
    #[inline]
    pub fn steal(&self, me: usize) -> Option<Claim<'_, T>> {
        // A victim can lose its chunk to somebody else between the look and
        // the attempt; as many looks as there are workers, then leave it.
        for _ in 0..self.homes.len() {
            let victim = self.victim(me)?;
            // From the far end: the owner goes up from the last it took.
            if let Some(c) = self.acquire(victim, |free| 31 - free.leading_zeros()) {
                return Some(c);
            }
        }
        None
    }

    fn victim(&self, me: usize) -> Option<usize> {
        let n = self.homes.len();
        // Starting at the neighbour, so that thieves do not all pick the same.
        (1..n)
            .map(|d| (me + d) % n)
            .map(|h| (self.ready(h).count_ones(), h))
            .filter(|&(ready, _)| ready > 0)
            .reduce(|best, x| if x.0 > best.0 { x } else { best })
            .map(|(_, h)| h)
    }

    /// Whether `me` would get a chunk now, its own or one to steal: the look
    /// before sleeping.
    #[inline]
    pub fn can_take(&self, me: usize) -> bool {
        self.ready(me) != 0 || self.victim(me).is_some()
    }

    /// Takes chunk `i` of `home` whether it is marked or not (for work the
    /// caller finds by itself, such as timers), or marks it if somebody
    /// holds it, who will then see that there is more to do.
    ///
    /// # Panics
    /// If `home` has no chunk `i`. (Not only for debugging: the bit of a chunk
    /// 32 would be the held bit of chunk 0.)
    #[inline]
    pub fn take_or_mark(&self, home: usize, i: usize) -> Option<Claim<'_, T>> {
        assert!(i < self.len(home), "worker {home} has no chunk {i}");
        let word = &self.homes[home].word.0;
        let (marked, held) = (1u64 << i, 1u64 << (HELD as usize + i));
        let mut w = word.load(Ordering::Relaxed);
        loop {
            let next = if w & held != 0 { w | marked } else { (w & !marked) | held };
            match word.compare_exchange_weak(w, next, Ordering::SeqCst, Ordering::Relaxed) {
                Ok(_) if w & held != 0 => return None,
                Ok(_) => return Some(Claim::new(self, home, i)),
                Err(now) => w = now,
            }
        }
    }

    /// Moves one free chunk of `home`, `pick`ed from their mask (never 0),
    /// from marked to held.
    #[inline]
    fn acquire(&self, home: usize, pick: impl Fn(u32) -> u32) -> Option<Claim<'_, T>> {
        let word = &self.homes[home].word.0;
        let mut w = word.load(Ordering::Relaxed);
        loop {
            let ready = free(w);
            if ready == 0 {
                return None;
            }
            let i = pick(ready);
            let next = (w & !(1u64 << i)) | 1u64 << (HELD + i);
            match word.compare_exchange_weak(w, next, Ordering::SeqCst, Ordering::Relaxed) {
                Ok(_) => return Some(Claim::new(self, home, i as usize)),
                Err(now) => w = now,
            }
        }
    }

    /// The chunks, once no thread shares them any more.
    pub fn into_chunks(self) -> impl Iterator<Item = T> {
        self.homes.into_vec().into_iter().flat_map(|h| h.chunks.into_vec()).map(|c| c.0.into_inner())
    }
}

/// The right to work on one chunk, for as long as the claim lives. A panic lets go
/// of the chunk like any other end of the claim: the next holder finds it as
/// the panic left it.
pub struct Claim<'a, T> {
    claims: &'a Claims<T>,
    /// Private, and never changed: `deref` relies on them naming the chunk
    /// whose held bit this claim set.
    home: usize,
    i: usize,
    /// A claim is to its chunk what a `&mut T` is, also in what may be sent
    /// or shared between threads. (Without this it would be `Sync` for a `T`
    /// that is not.)
    own: PhantomData<&'a mut T>,
}

impl<'a, T> Claim<'a, T> {
    #[inline]
    fn new(claims: &'a Claims<T>, home: usize, i: usize) -> Self {
        Self { claims, home, i, own: PhantomData }
    }

    /// The worker the chunk is at home with.
    #[inline]
    pub fn home(&self) -> usize {
        self.home
    }

    /// The chunk's index there.
    #[inline]
    pub fn index(&self) -> usize {
        self.i
    }
}

impl<T> Deref for Claim<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: this claim set the held bit of this very chunk (`home` and
        // `i` are as they were then), no other claim on it can come into
        // being until `drop` clears it (nothing else clears a held bit), and
        // claims are the only way to the cell while `Claims` is shared.
        unsafe { &*self.claims.homes[self.home].chunks[self.i].0.get() }
    }
}

impl<T> DerefMut for Claim<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`; `&mut self` rules out a second reference
        // through this claim.
        unsafe { &mut *self.claims.homes[self.home].chunks[self.i].0.get() }
    }
}

impl<T> Drop for Claim<'_, T> {
    #[inline]
    fn drop(&mut self) {
        let held = 1u64 << (HELD as usize + self.i);
        let was = self.claims.homes[self.home].word.0.fetch_and(!held, Ordering::SeqCst);
        debug_assert!(was & held != 0, "a claim let go of a chunk it did not hold");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    #[test]
    fn a_marked_chunk_is_taken_once_and_a_mark_while_it_is_held_is_kept() {
        let c = Claims::new(vec![vec![10, 11, 12], vec![20]]);
        assert!(c.take(0, 31).is_none() && !c.can_take(0));
        c.mark(0, 0b101);
        c.mark(0, 0b001); // twice is once
        assert_eq!(c.ready(0), 0b101);
        let mut a = c.take(0, 31).unwrap();
        assert_eq!((a.home(), a.index(), *a), (0, 0, 10));
        *a += 1;
        c.mark(0, 0b001);
        assert_eq!(c.ready(0), 0b100, "held: nobody else gets it");
        let b = c.take(0, 0).unwrap();
        assert_eq!(b.index(), 2);
        assert!(c.take(0, 31).is_none());
        drop(a);
        let a = c.take(0, 2).unwrap();
        assert_eq!((a.index(), *a), (0, 11), "marked again while it was held");
        drop((a, b));
        assert_eq!(c.ready(0), 0);
        assert_eq!(c.into_chunks().collect::<Vec<_>>(), [11, 11, 12, 20]);
    }

    #[test]
    fn a_worker_serves_its_chunks_in_turn_when_all_stay_marked() {
        let c = Claims::new(vec![(0..32).collect::<Vec<u32>>()]);
        let mut last = 31;
        for round in 0..3 {
            for want in 0..32 {
                c.mark(0, u32::MAX);
                let got = c.take(0, last).unwrap();
                assert_eq!(*got, want, "round {round}");
                last = got.index() as u32;
            }
        }
    }

    #[test]
    fn a_thief_goes_to_the_longest_queue_and_takes_what_its_owner_reaches_last() {
        let c = Claims::new(vec![vec![0; 4], vec![1; 4], vec![2; 4]]);
        assert!(c.steal(0).is_none() && !c.can_take(0));
        c.mark(1, 0b1);
        c.mark(2, 0b111);
        let a = c.steal(0).unwrap();
        assert_eq!((a.home(), a.index(), *a), (2, 2, 2));
        let (b, d, e) = (c.steal(0).unwrap(), c.steal(0).unwrap(), c.steal(0));
        assert_eq!((b.home(), d.home()), (2, 1));
        assert!(e.is_some_and(|x| x.home() == 2) && !c.can_take(1), "all of it, also a worker's only chunk");
        drop((a, b, d));
    }

    /// The sleep rule when a chunk is marked again in a thief's hands: its
    /// home thread cannot take it and sleeps, so the thief must find it.
    #[test]
    fn a_mark_on_a_stolen_chunk_is_found_by_the_thief_when_it_lets_go() {
        let c = Claims::new(vec![vec![0, 1], vec![9]]);
        c.mark(0, 0b10);
        let stolen = c.steal(1).unwrap();
        c.mark(0, 0b10);
        assert!(!c.can_take(0), "the home thread looks, finds nothing it can take and sleeps");
        drop(stolen);
        assert!(c.can_take(1), "the thief looks after letting go, and does not");
        assert_eq!(c.steal(1).map(|x| *x), Some(1));
    }

    /// The bit of a chunk 32 is the held bit of chunk 0: asking for it must not
    /// free a chunk somebody holds. (In a release build a shift by 64 wraps
    /// without a panic of its own.)
    #[test]
    fn a_chunk_that_does_not_exist_is_refused_and_frees_nothing() {
        let c = Claims::new(vec![vec![String::from("a"), String::from("b")]]);
        c.mark(0, 0b1);
        let mut held = c.take(0, 31).unwrap();
        for i in [2, 31, 32, 64] {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| c.take_or_mark(0, i).is_some()));
            assert!(r.is_err(), "chunk {i}");
        }
        c.mark(0, 0b1);
        assert!(c.take(0, 31).is_none(), "a second claim on a chunk that is held");
        held.push('z');
        assert_eq!(*held, "az");
    }

    #[test]
    fn a_chunk_is_taken_unmarked_or_left_to_its_holder() {
        let c = Claims::new(vec![vec![0, 1]]);
        let a = c.take_or_mark(0, 1).unwrap();
        assert_eq!(*a, 1);
        assert!(c.take_or_mark(0, 1).is_none());
        assert_eq!(c.ready(0), 0);
        drop(a);
        assert_eq!(c.ready(0), 0b10, "the holder is told to come back");
        c.mark(0, 0b10);
        drop(c.take_or_mark(0, 1).unwrap());
        assert_eq!(c.ready(0), 0, "taking it answers the mark");
    }

    #[test]
    fn a_panic_gives_the_chunk_back() {
        let c = Claims::new(vec![vec![AtomicUsize::new(0)]]);
        c.mark(0, 1);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = c.take(0, 31).unwrap();
            std::panic::resume_unwind(Box::new(()));
        }));
        assert!(r.is_err());
        c.mark(0, 1);
        assert!(c.take(0, 31).is_some());
    }

    /// Four producers mark, four workers take and steal and sleep by the
    /// rule of the module text. No mark is lost, no chunk is worked on by
    /// two threads, and what one holder wrote the next one reads. (Run with
    /// Miri and ThreadSanitizer as well: the chunks are plain memory.)
    #[test]
    fn no_mark_is_lost_and_no_chunk_is_shared_under_contention() {
        struct Chunk {
            served: u64,
            holder: Option<usize>,
        }
        let (workers, chunks) = (4usize, 3usize);
        let rounds: u64 = if cfg!(miri) { 40 } else { 20_000 };
        let c = Claims::new((0..workers).map(|_| (0..chunks).map(|_| Chunk { served: 0, holder: None }).collect()).collect());
        // Work items per chunk, counted up before the mark and drained under the claim.
        let todo: Vec<Vec<AtomicU64>> = (0..workers).map(|_| (0..chunks).map(|_| AtomicU64::new(0)).collect()).collect();
        let armed: Vec<AtomicBool> = (0..workers).map(|_| AtomicBool::new(false)).collect();
        let stop = AtomicBool::new(false);
        let steals = AtomicUsize::new(0);
        std::thread::scope(|sc| {
            let handles: Vec<_> = (0..workers)
                .map(|me| {
                    let (c, todo, armed, stop, steals) = (&c, &todo, &armed, &stop, &steals);
                    sc.spawn(move || {
                        let mut last = 31;
                        loop {
                            while let Some(mut ch) = c.take(me, last).or_else(|| c.steal(me)) {
                                assert_eq!(ch.holder.replace(me), None);
                                if ch.home() == me {
                                    last = ch.index() as u32;
                                } else {
                                    steals.fetch_add(1, Ordering::Relaxed);
                                }
                                let (home, i) = (ch.home(), ch.index());
                                ch.served += todo[home][i].swap(0, Ordering::Relaxed);
                                assert_eq!(ch.holder.take(), Some(me));
                            }
                            if stop.load(Ordering::SeqCst) {
                                break;
                            }
                            armed[me].store(true, Ordering::SeqCst);
                            // Everybody else may be asleep, so a sleeper
                            // looks at the others' chunks too.
                            while armed[me].load(Ordering::SeqCst) && !c.can_take(me) {
                                std::thread::park();
                            }
                            armed[me].store(false, Ordering::SeqCst);
                        }
                    })
                })
                .collect();
            let threads: Vec<_> = handles.iter().map(|h| h.thread().clone()).collect();
            let wake = |w: usize| {
                if armed[w].swap(false, Ordering::SeqCst) {
                    threads[w].unpark();
                }
            };
            std::thread::scope(|producers| {
                for p in 0..4usize {
                    let (c, todo, wake) = (&c, &todo, &wake);
                    producers.spawn(move || {
                        for r in 0..rounds {
                            // Two homes get most of the work.
                            let home = if r % 8 == 0 { (p + r as usize) % workers } else { p % 2 };
                            let mask = 1 + (r as u32 % 7);
                            for i in (0..chunks).filter(|i| mask >> i & 1 == 1) {
                                todo[home][i].fetch_add(1, Ordering::Relaxed);
                            }
                            c.mark(home, mask);
                            wake(home);
                        }
                    });
                }
            });
            stop.store(true, Ordering::SeqCst);
            (0..workers).for_each(|w| {
                armed[w].store(false, Ordering::SeqCst);
                threads[w].unpark();
            });
        });
        let sent: u64 = 4 * (0..rounds).map(|r| u64::from((1 + (r as u32 % 7)).count_ones())).sum::<u64>();
        assert_eq!(c.into_chunks().map(|ch| ch.served).sum::<u64>(), sent);
        assert!(cfg!(miri) || steals.load(Ordering::Relaxed) > 0);
    }
}
