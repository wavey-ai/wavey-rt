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
use std::sync::Mutex;
use wavey_rt_core::SharedPayload;

/// Shelves are taken with `try_lock`: this many threads can send at once
/// and each finds one that is free, whoever is stopped holding another.
const SHELVES: usize = 8;
/// Most payloads kept on a shelf (1,024 in all), and most bytes, unless it
/// is a single payload (8 MiB in all). A payload beyond that is not kept:
/// the I/O thread frees it. Both are far above what is under way for the
/// sessions of one shard at media rates; they bound what stays allocated
/// when an application stops sending.
const SHELF_PAYLOADS: usize = 128;
const SHELF_BYTES: usize = 1024 * 1024;
/// Payloads looked at per send: more than one, so that the shelves empty
/// faster than they fill.
const LOOKS: usize = 2;

#[derive(Default)]
struct Shelf {
    /// The longest kept first.
    kept: VecDeque<SharedPayload>,
    bytes: usize,
}

/// The handles that the application side keeps. No I/O thread touches it.
#[derive(Default)]
pub(crate) struct Lent {
    turn: std::sync::atomic::AtomicUsize,
    shelves: [Mutex<Shelf>; SHELVES],
}

impl Lent {
    /// Keeps a handle to `payload`, which is about to go to the I/O thread,
    /// and frees some of those that the I/O thread has finished with.
    pub(crate) fn keep(&self, payload: &SharedPayload) {
        let first = self.turn.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for i in 0..SHELVES {
            if let Ok(mut shelf) = self.shelves[first.wrapping_add(i) % SHELVES].try_lock() {
                let finished = shelf.exchange(payload);
                // Freed with the shelf open to others again.
                drop(shelf);
                drop(finished);
                return;
            }
        }
    }
}

impl Shelf {
    fn exchange(&mut self, payload: &SharedPayload) -> [Option<SharedPayload>; LOOKS] {
        let finished = std::array::from_fn(|_| {
            let oldest = self.kept.pop_front()?;
            if oldest.handle_count() > 1 {
                // Not finished; it must not hide the ones behind it.
                self.kept.push_back(oldest);
                return None;
            }
            self.bytes -= oldest.len();
            Some(oldest)
        });
        let room = self.kept.len() < SHELF_PAYLOADS
            && (self.kept.is_empty() || self.bytes + payload.len() <= SHELF_BYTES);
        if room {
            self.bytes += payload.len();
            self.kept.push_back(payload.clone());
        }
        finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn kept(lent: &Lent) -> (usize, usize) {
        let shelves = lent.shelves.iter().map(|s| s.lock().unwrap());
        shelves.fold((0, 0), |(n, b), s| {
            assert_eq!(s.bytes, s.kept.iter().map(SharedPayload::len).sum::<usize>());
            (n + s.kept.len(), b + s.bytes)
        })
    }

    #[test]
    fn a_payload_is_kept_until_the_io_thread_has_finished() {
        let lent = Lent::default();
        let bytes: Arc<[u8]> = vec![7u8; 100].into();
        let io = SharedPayload::from_arc(bytes.clone());
        lent.keep(&io);
        // Many more sends, each finished with at once.
        for _ in 0..100 {
            lent.keep(&SharedPayload::from_vec(vec![0; 10]));
        }
        assert_eq!(io.handle_count(), 2, "still kept");
        drop(io);
        assert_eq!(Arc::strong_count(&bytes), 2, "the I/O side was not the last");
        for _ in 0..100 {
            lent.keep(&SharedPayload::from_vec(vec![0; 10]));
        }
        assert_eq!(Arc::strong_count(&bytes), 1, "freed by a later send");
        assert!(kept(&lent).0 <= SHELVES, "no more than one left on each shelf");
    }

    #[test]
    fn what_is_kept_is_bounded() {
        let lent = Lent::default();
        let small: Vec<_> = (0..5_000).map(|_| SharedPayload::from_vec(vec![1; 8])).collect();
        small.iter().for_each(|p| lent.keep(p));
        assert_eq!(kept(&lent).0, SHELVES * SHELF_PAYLOADS);
        drop(small);
        let large: Vec<_> = (0..500)
            .map(|_| SharedPayload::from_vec(vec![1; 300_000]))
            .collect();
        large.iter().for_each(|p| lent.keep(p));
        assert!(kept(&lent).1 <= SHELVES * SHELF_BYTES);
        drop(large);
        // One that is larger than a shelf is kept on an empty one.
        for _ in 0..2_000 {
            lent.keep(&SharedPayload::from_vec(Vec::new()));
        }
        let huge = SharedPayload::from_vec(vec![1; 2 * SHELF_BYTES]);
        for _ in 0..2 {
            lent.keep(&SharedPayload::from_vec(Vec::new()));
        }
        lent.keep(&huge);
        assert_eq!(huge.handle_count(), 2);
    }

    #[test]
    fn a_thread_stopped_with_a_shelf_in_its_hands_holds_nobody_up() {
        let lent = Lent::default();
        let held: Vec<_> = lent.shelves[1..].iter().map(|s| s.lock().unwrap()).collect();
        let payload = SharedPayload::from_vec(vec![1]);
        lent.keep(&payload);
        assert_eq!(payload.handle_count(), 2, "the free shelf was found");
        let last = lent.shelves[0].lock().unwrap();
        lent.keep(&payload);
        assert_eq!(payload.handle_count(), 2, "none is free: not kept");
        drop((held, last));
    }
}
