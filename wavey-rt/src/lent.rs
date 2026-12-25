//! Payloads that application threads have lent to an I/O thread.
//!
//! Memory goes back to the heap it came from, and with many allocators
//! (glibc's among them) `free` takes that heap's lock: an I/O thread that
//! frees an application's buffer waits for the application thread that is
//! in the allocator just then, for as long as it is descheduled there. So
//! the application side keeps a handle to each payload it hands over and
//! lets go of it, in a later send, once the I/O thread's handles are gone:
//! the last handle, and with it the memory, is an application thread's.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use wavey_rt_core::SharedPayload;

/// Shelves are taken with `try_lock`, the first free one each time. A
/// thread stopped with one in its hands holds nobody up, and with fewer
/// sending threads than this at once each finds a free one.
const SHELVES: usize = 32;
/// Most bytes kept, counting [`OVERHEAD`] per payload. What exceeds this is
/// not kept: the I/O thread frees it. As much as a shard's command queue may
/// hold ([`MAX_QUEUED_BYTES`](crate::MAX_QUEUED_BYTES)).
const MAX_BYTES: usize = crate::MAX_QUEUED_BYTES;
const OVERHEAD: usize = 64;
/// Payloads looked at per send: more than one, so that a shelf empties
/// faster than it fills.
const LOOKS: usize = 2;

type Finished = [Option<SharedPayload>; LOOKS];

/// The handles that the application side keeps. No I/O thread touches it.
#[derive(Default)]
pub(crate) struct Lent {
    /// The longest kept first.
    shelves: [Mutex<VecDeque<SharedPayload>>; SHELVES],
    /// No shelf after this one has anything. Changed with the lock of the
    /// shelf concerned held.
    last: AtomicUsize,
    bytes: AtomicUsize,
}

impl Lent {
    /// Keeps a handle to `payload`, which is about to go to the I/O thread,
    /// and frees some of those that the I/O thread has finished with.
    pub(crate) fn keep(&self, payload: &SharedPayload) {
        let free = |i: usize| Some((i, self.shelves[i].try_lock().ok()?));
        let Some((at, mut shelf)) = (0..SHELVES).find_map(free) else {
            return;
        };
        let finished = self.take_back(&mut shelf);
        let size = payload.len() + OVERHEAD;
        if self.bytes.load(Ordering::Relaxed) + size <= MAX_BYTES {
            self.bytes.fetch_add(size, Ordering::Relaxed);
            shelf.push_back(payload.clone());
            if at > self.last.load(Ordering::Relaxed) {
                self.last.fetch_max(at, Ordering::Relaxed);
            }
        }
        // Freed with the shelf open to others again.
        drop(shelf);
        drop(finished);

        // What several threads at once have left on later shelves.
        let last = self.last.load(Ordering::Relaxed);
        if last != 0 {
            if let Ok(mut shelf) = self.shelves[last].try_lock() {
                let finished = self.take_back(&mut shelf);
                if shelf.is_empty() {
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
    }

    fn take_back(&self, shelf: &mut MutexGuard<'_, VecDeque<SharedPayload>>) -> Finished {
        std::array::from_fn(|_| {
            let oldest = shelf.pop_front()?;
            if oldest.handle_count() > 1 {
                // Not finished; it must not hide the ones behind it.
                shelf.push_back(oldest);
                return None;
            }
            self.bytes.fetch_sub(oldest.len() + OVERHEAD, Ordering::Relaxed);
            Some(oldest)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn payload(len: usize) -> SharedPayload {
        SharedPayload::from_vec(vec![1; len])
    }

    /// Payloads kept, after a check of the books.
    fn kept(lent: &Lent) -> usize {
        let last = lent.last.load(Ordering::Relaxed);
        let (mut n, mut bytes) = (0, 0);
        for (i, shelf) in lent.shelves.iter().enumerate() {
            let shelf = shelf.lock().unwrap();
            assert!(i <= last || shelf.is_empty(), "shelf {i} is forgotten");
            n += shelf.len();
            bytes += shelf.iter().map(|p| p.len() + OVERHEAD).sum::<usize>();
        }
        assert_eq!(bytes, lent.bytes.load(Ordering::Relaxed));
        n
    }

    #[test]
    fn a_payload_is_kept_until_the_io_thread_has_finished() {
        let lent = Lent::default();
        let bytes: Arc<[u8]> = vec![7u8; 100].into();
        let io = SharedPayload::from_arc(bytes.clone());
        lent.keep(&io);
        // Many more sends, each finished with at once.
        for _ in 0..100 {
            lent.keep(&payload(10));
        }
        assert_eq!(io.handle_count(), 2, "still kept");
        assert_eq!(kept(&lent), 2, "it and the latest");
        drop(io);
        assert_eq!(Arc::strong_count(&bytes), 2, "the I/O side was not the last");
        lent.keep(&payload(10));
        assert_eq!(Arc::strong_count(&bytes), 1, "freed by the next send");
        assert_eq!(kept(&lent), 1);
    }

    #[test]
    fn what_is_kept_is_bounded() {
        let lent = Lent::default();
        let large: Vec<_> = (0..12).map(|_| payload(MAX_BYTES / 10)).collect();
        large.iter().for_each(|p| lent.keep(p));
        assert_eq!(kept(&lent), 9);
        assert_eq!(large.iter().filter(|p| p.handle_count() == 1).count(), 3);
        drop(large);
        for _ in 0..10 {
            lent.keep(&payload(0));
        }
        assert_eq!(kept(&lent), 1);
    }

    #[test]
    fn a_thread_stopped_with_a_shelf_in_its_hands_holds_nobody_up() {
        let lent = Lent::default();
        let mut held: Vec<_> = lent.shelves.iter().map(|s| s.lock().unwrap()).collect();
        let one = payload(1);
        lent.keep(&one);
        assert_eq!(one.handle_count(), 1, "none is free: not kept");
        held.pop();
        lent.keep(&one);
        assert_eq!(one.handle_count(), 2, "the free shelf was found");
        drop((held, one));
        // One thread alone empties the later shelves too.
        for _ in 0..2 * SHELVES {
            lent.keep(&payload(1));
        }
        assert_eq!(kept(&lent), 1);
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
                        let p = payload(i % 50);
                        lent.keep(&p);
                        assert_eq!(p.handle_count(), 2, "a free shelf was not found");
                        out.push_back(p);
                        if out.len() > 20 {
                            out.pop_front();
                        }
                    }
                });
            }
        });
        for _ in 0..8 * 25 * SHELVES {
            lent.keep(&payload(1));
        }
        assert_eq!(kept(&lent), 1);
    }
}
