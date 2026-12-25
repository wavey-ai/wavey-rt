//! Payloads that application threads have lent to an I/O thread.
//!
//! Memory goes back to the heap it came from, and with many allocators
//! (glibc's among them) `free` takes that heap's lock: an I/O thread that
//! frees an application's buffer waits for the application thread that is
//! in the allocator just then, for as long as it is descheduled there. So
//! the application side keeps a handle to each payload it hands over and
//! lets go of it, in a later send, once the I/O thread's handles are gone:
//! the last handle, and with it the memory, is an application thread's.
//!
//! # How much memory that is
//!
//! There is no limit to how much is kept, because a limit would be reached
//! when the I/O side holds the most, and from then on it would free payloads
//! itself. None is needed: a handle to a payload that the I/O thread still
//! holds costs nothing (the command budget and the sessions' send windows
//! bound those), so what counts is the payloads it has finished with and
//! nobody has collected. A send adds one payload and first looks at the
//! [`LOOKS`] of about the same size that were looked at longest ago. While
//! at most `n` of that size are under way, one round through what is kept
//! leaves those `n` and the ones added during the round, which are half as
//! many as there were; so there are never more than about `2.5 n`, and when
//! payloads finish in the order they were sent no more than `n + 1` of them
//! are finished ones. In bytes that is the same give or take the factor of
//! four within a [class](class_of). Without the classes a few thousand
//! small payloads that one silent peer holds up would hide the large ones
//! that all others have acknowledged.
//!
//! Up to 1 MiB in a class a send frees one payload and leaves it at that: no
//! more come in than go out, and an allocator that gets back one block for
//! each it gives has less to do than one that gets two and then none.
//!
//! What was under way when the application stopped sending stays until it
//! sends again, or calls [`collect`](Lent::collect).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use wavey_rt_core::SharedPayload;

/// Shelves are taken with `try_lock`, the first free one each time. A
/// thread stopped with one in its hands holds nobody up, and with fewer
/// sending threads than this at once each finds a free one. (36 kB for
/// each shard or client.)
const SHELVES: usize = 128;
const CLASSES: usize = 8;
/// Payloads looked at per send: more than one, so that a shelf empties
/// faster than it fills.
const LOOKS: usize = 2;
/// As many payloads as this in a class of a shelf, 1 MiB of them, may be
/// finished ones.
const fn few(class: usize) -> usize {
    256 >> (2 * class)
}

type Finished = [Option<SharedPayload>; LOOKS];

/// Under 4 KiB, under 16 KiB and so on, up to 16 MiB and more.
fn class_of(bytes: usize) -> usize {
    let class = (bytes | 1).ilog2().saturating_sub(10) / 2;
    (class as usize).min(CLASSES - 1)
}

#[derive(Default)]
struct Shelf {
    /// Those looked at longest ago first.
    classes: [VecDeque<SharedPayload>; CLASSES],
    /// Payloads in all classes.
    len: usize,
    /// The class [`collect_next`](Self::collect_next) begins with.
    next: usize,
}

impl Shelf {
    /// Looks at the next payloads of `class` and takes out the finished, for
    /// the caller to free when it has let go of the shelf: that can take
    /// long.
    #[inline]
    fn collect(&mut self, class: usize) -> Finished {
        let kept = &mut self.classes[class];
        let mut finished = Finished::default();
        for place in &mut finished {
            let Some(oldest) = kept.pop_front() else {
                break;
            };
            if oldest.handle_count() > 1 {
                // Not finished; it must not hide the ones behind it.
                kept.push_back(oldest);
            } else {
                self.len -= 1;
                *place = Some(oldest);
                if kept.len() < few(class) {
                    break;
                }
            }
        }
        finished
    }

    /// The same in the classes that have something, in turn.
    fn collect_next(&mut self) -> Finished {
        for class in (self.next..self.next + CLASSES).map(|c| c % CLASSES) {
            if !self.classes[class].is_empty() {
                self.next = class + 1;
                return self.collect(class);
            }
        }
        Finished::default()
    }
}

/// The handles that the application side keeps. No I/O thread touches it.
pub(crate) struct Lent {
    shelves: Box<[Mutex<Shelf>]>,
    /// No shelf after this one has anything. Changed with the lock of the
    /// shelf concerned held.
    last: AtomicUsize,
    unkept: AtomicU64,
}

impl Default for Lent {
    fn default() -> Self {
        Self {
            shelves: (0..SHELVES).map(|_| Mutex::default()).collect(),
            last: AtomicUsize::new(0),
            unkept: AtomicU64::new(0),
        }
    }
}

impl Lent {
    /// A handle to `bytes` for the I/O thread. Another one is kept here, and
    /// some of those that the I/O thread has finished with are freed.
    #[inline]
    pub(crate) fn share(&self, bytes: Vec<u8>) -> SharedPayload {
        let mut old = Vec::new();
        self.keep(bytes.capacity(), |finished| {
            // The handle of a finished payload can be this one's: that
            // saves an allocation.
            let Some(mut handle) = finished else {
                return SharedPayload::from_vec(bytes);
            };
            match handle.replace(bytes) {
                Ok(bytes) => {
                    old = bytes; // freed after the shelf
                    handle
                }
                Err(bytes) => SharedPayload::from_vec(bytes),
            }
        })
    }

    /// The same for bytes that the application shares already.
    pub(crate) fn share_arc(&self, bytes: Arc<[u8]>) -> SharedPayload {
        self.keep(bytes.len(), |_| SharedPayload::from_arc(bytes))
    }

    #[inline]
    fn keep(
        &self,
        bytes: usize,
        payload: impl FnOnce(Option<SharedPayload>) -> SharedPayload,
    ) -> SharedPayload {
        let mut shelves = self.shelves.iter().enumerate();
        let Some((at, mut shelf)) = shelves.find_map(|(i, s)| Some((i, s.try_lock().ok()?)))
        else {
            self.unkept.fetch_add(1, Ordering::Relaxed);
            return payload(None);
        };
        let class = class_of(bytes);
        let [first, second] = shelf.collect(class);
        let others = match shelf.len == shelf.classes[class].len() {
            true => Finished::default(),
            false => shelf.collect_next(),
        };
        let payload = payload(first);
        shelf.classes[class].push_back(payload.clone());
        shelf.len += 1;
        if at > self.last.load(Ordering::Relaxed) {
            self.last.fetch_max(at, Ordering::Relaxed);
        }
        drop(shelf);
        drop((second, others));

        let last = self.last.load(Ordering::Relaxed);
        if last != 0 {
            self.tidy(last);
        }
        payload
    }

    /// Frees what several threads at once have left on later shelves.
    fn tidy(&self, last: usize) {
        if let Ok(mut shelf) = self.shelves[last].try_lock() {
            let finished = shelf.collect_next();
            if shelf.len == 0 {
                let _ = self.last.compare_exchange(
                    last,
                    last - 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
            }
            drop(shelf);
            drop(finished);
        }
    }

    /// Frees everything the I/O thread has finished with; returns the
    /// number of payloads. (What is on a shelf in other hands stays.)
    pub(crate) fn collect(&self) -> usize {
        let mut freed = 0;
        for shelf in &self.shelves {
            let Ok(mut shelf) = shelf.try_lock() else {
                continue;
            };
            let before = shelf.len;
            for class in &mut shelf.classes {
                class.retain(|payload| payload.handle_count() > 1);
            }
            shelf.len = shelf.classes.iter().map(VecDeque::len).sum();
            freed += before - shelf.len;
        }
        freed
    }

    /// Payloads that found every shelf in other hands. The I/O thread frees
    /// those, and may wait for an application thread when it does.
    pub(crate) fn unkept(&self) -> u64 {
        self.unkept.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(lent: &Lent, len: usize) -> SharedPayload {
        let payload = lent.share(vec![len as u8; len]);
        assert_eq!(payload.as_slice(), vec![len as u8; len]);
        payload
    }

    /// Payloads kept, after a check of the books.
    fn kept(lent: &Lent) -> usize {
        let last = lent.last.load(Ordering::Relaxed);
        let mut n = 0;
        for (i, shelf) in lent.shelves.iter().enumerate() {
            let shelf = shelf.lock().unwrap();
            assert!(i <= last || shelf.len == 0, "shelf {i} is forgotten");
            assert_eq!(shelf.len, shelf.classes.iter().map(|c| c.len()).sum::<usize>());
            n += shelf.len;
        }
        n
    }

    #[test]
    fn a_payload_is_kept_until_the_io_thread_has_finished() {
        let lent = Lent::default();
        let bytes: Arc<[u8]> = vec![7u8; 100].into();
        let io = lent.share_arc(bytes.clone());
        // Many more sends, each finished with at once.
        for _ in 0..100 {
            send(&lent, 10);
        }
        assert_eq!(io.handle_count(), 2, "still kept");
        assert_eq!(kept(&lent), 2, "it and the latest");
        drop(io);
        assert_eq!(Arc::strong_count(&bytes), 2, "the I/O side was not the last");
        send(&lent, 10);
        send(&lent, 10);
        assert_eq!(Arc::strong_count(&bytes), 1, "freed when its turn came");
        assert_eq!(kept(&lent), 2, "no more than before");
        assert_eq!((lent.collect(), kept(&lent)), (2, 0));
    }

    /// However much the I/O side holds, it never has the last handle; and
    /// all of it is freed by as many sends.
    #[test]
    fn there_is_no_amount_from_which_payloads_are_not_kept() {
        let lent = Lent::default();
        let n = if cfg!(miri) { 40 } else { 4_000 };
        // (Up to 200 kB each.)
        let io: Vec<_> = (0..n).map(|i| send(&lent, i * 50)).collect();
        assert!(io.iter().all(|p| p.handle_count() == 2));
        assert_eq!((kept(&lent), lent.unkept()), (n, 0));
        drop(io);
        for _ in 0..n {
            send(&lent, 0);
        }
        // One of class 0 a send, two of another. 1 MiB may be left of each.
        let left = lent.shelves[0].lock().unwrap().classes.each_ref().map(VecDeque::len);
        let bounded = |c: usize| left[c] * (4_096 << (2 * c)) <= 1 << 20;
        assert!((0..CLASSES).all(bounded), "{left:?}");
    }

    /// The I/O side holds `held` small payloads for a peer that does not
    /// acknowledge, and a few large ones that come and go. The small ones
    /// do not hide the large ones that are finished.
    #[test]
    fn what_is_finished_is_bounded_by_what_is_under_way() {
        let lent = Lent::default();
        let (held, sends) = if cfg!(miri) { (50, 60) } else { (5_000, 3_000) };
        let silent: Vec<_> = (0..held).map(|_| send(&lent, 1_300)).collect();
        const UNDER_WAY: usize = 6;
        let mut io = VecDeque::new();
        for _ in 0..sends {
            io.push_back(send(&lent, 100_000));
            if io.len() > UNDER_WAY {
                io.pop_front();
            }
            let finished = kept(&lent) - held - io.len();
            assert!(finished <= UNDER_WAY + 1, "{finished} not collected");
        }
        assert!(silent.iter().all(|p| p.handle_count() == 2));
        // The application pauses: it can ask.
        drop((io, silent));
        assert!(lent.collect() >= held + UNDER_WAY);
        assert_eq!(kept(&lent), 0);
    }

    /// The memory of a burst does not stay for as long as there are sends of
    /// that size: they free more than they add.
    #[test]
    fn a_burst_is_given_back_by_as_many_sends() {
        let lent = Lent::default();
        let burst = if cfg!(miri) { 40 } else { 500 };
        let io: Vec<_> = (0..burst).map(|_| send(&lent, 20_000)).collect();
        assert_eq!(kept(&lent), burst);
        drop(io);
        for _ in 0..burst {
            send(&lent, 20_000);
        }
        assert!(kept(&lent) * 20_000 <= 1 << 20, "{} left", kept(&lent));
    }

    #[test]
    fn a_thread_stopped_with_a_shelf_in_its_hands_holds_nobody_up() {
        let lent = Lent::default();
        let mut held: Vec<_> = lent.shelves.iter().map(|s| s.lock().unwrap()).collect();
        let one = send(&lent, 1);
        assert_eq!((one.handle_count(), lent.unkept()), (1, 1), "none is free: not kept");
        assert_eq!(lent.collect(), 0);
        held.pop();
        let one = send(&lent, 1);
        assert_eq!((one.handle_count(), lent.unkept()), (2, 1), "the free shelf was found");
        drop((held, one));
        // One thread alone empties the later shelves too.
        for _ in 0..2 * SHELVES {
            send(&lent, 1);
        }
        assert!(kept(&lent) <= few(0));
        assert_eq!(lent.last.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn many_threads_at_once_lose_nothing() {
        let each = if cfg!(miri) { 50 } else { 20_000 };
        let lent = Lent::default();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let mut out = VecDeque::new();
                    for i in 0..each {
                        // Of three classes.
                        let p = send(&lent, (i % 50) * 400);
                        assert_eq!(p.handle_count(), 2, "a free shelf was not found");
                        out.push_back(p);
                        if out.len() > 20 {
                            out.pop_front();
                        }
                    }
                });
            }
        });
        assert_eq!(lent.unkept(), 0);
        for _ in 0..8 * 25 * SHELVES {
            send(&lent, 1);
        }
        assert_eq!(lent.last.load(Ordering::Relaxed), 0);
        assert!(kept(&lent) <= (0..CLASSES).map(few).sum());
    }

    /// A handle is used again only when nobody else has it, and its old
    /// bytes are freed then.
    #[test]
    fn a_finished_handle_carries_the_next_payload() {
        let lent = Lent::default();
        send(&lent, 100);
        let second = send(&lent, 100);
        let third = send(&lent, 200);
        assert!(!SharedPayload::ptr_eq(&second, &third));
        assert_ne!(second.as_slice().as_ptr(), third.as_slice().as_ptr());
        assert_eq!((second.len(), third.len(), kept(&lent)), (100, 200, 2));
        let bytes: Arc<[u8]> = vec![7u8; 100].into();
        drop((lent.share_arc(bytes.clone()), second, third));
        for _ in 0..3 {
            send(&lent, 1);
        }
        assert_eq!(Arc::strong_count(&bytes), 1);
    }
}
