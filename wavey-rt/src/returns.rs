//! Frame buffers on their way back to the I/O thread that allocated them.
//!
//! The mirror image of [`lent`](crate::lent). An application thread that
//! frees memory of the I/O thread takes, with many allocators, the lock of
//! the I/O thread's heap; stopped there by the scheduler it holds up that
//! thread's next `malloc`, and with it every session of the listener. So a
//! frame leaves the library in memory of the thread that takes it, and the
//! buffer it was assembled in goes back, for the I/O thread to use again or
//! to free. Nobody but the I/O thread is ever in its heap.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::TrySendError;
use std::sync::{Mutex, PoisonError};
use wavey_rt_mio::queue;

/// Buffers that can be on their way between two passes of the I/O thread.
/// More wait with the readers.
const ON_THE_WAY: usize = 1_024;

/// The readers' end; the I/O thread has the other one.
pub(crate) struct Returns {
    way: queue::Sender<Vec<u8>>,
    /// Buffers that found the way full. No I/O thread touches this.
    left: Mutex<Vec<Vec<u8>>>,
    /// Their number.
    left_len: AtomicUsize,
    /// Buffers given back so far.
    #[cfg(test)]
    pub(crate) given: AtomicUsize,
}

impl Returns {
    pub(crate) fn new() -> (Self, queue::Receiver<Vec<u8>>) {
        let (way, home) = queue::bounded(ON_THE_WAY);
        let returns = Self {
            way,
            left: Mutex::new(Vec::new()),
            left_len: AtomicUsize::new(0),
            #[cfg(test)]
            given: AtomicUsize::new(0),
        };
        (returns, home)
    }

    /// Sends a buffer home. False when the way is full: the I/O thread
    /// should be told, and what is left goes with a later buffer.
    #[inline]
    #[must_use = "false means the I/O thread should be woken"]
    pub(crate) fn give(&self, buffer: Vec<u8>) -> bool {
        if buffer.capacity() == 0 {
            return true;
        }
        #[cfg(test)]
        self.given.fetch_add(1, Ordering::Relaxed);
        let refused = match self.way.try_send(buffer) {
            Err(TrySendError::Full(back)) => Some(back),
            // (Once the I/O thread has ended nobody needs its heap: the
            // buffer is freed here.)
            Ok(()) | Err(TrySendError::Disconnected(_)) => None,
        };
        if refused.is_none() && self.left_len.load(Ordering::Relaxed) == 0 {
            return true;
        }
        self.send_left(refused)
    }

    /// Buffers that wait with the readers.
    #[cfg(test)]
    pub(crate) fn left(&self) -> usize {
        self.left_len.load(Ordering::Relaxed)
    }

    #[cold]
    fn send_left(&self, refused: Option<Vec<u8>>) -> bool {
        let mut left = self.left.lock().unwrap_or_else(PoisonError::into_inner);
        left.extend(refused);
        while let Some(buffer) = left.pop() {
            if let Err(TrySendError::Full(back)) = self.way.try_send(buffer) {
                left.push(back);
                break;
            }
        }
        self.left_len.store(left.len(), Ordering::Relaxed);
        left.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_way_loses_no_buffer() {
        let (returns, mut home) = Returns::new();
        let buffer = |i: usize| vec![i as u8; 1 + i % 7];
        assert!(returns.give(Vec::new()), "nothing to free");
        assert!(home.try_recv().is_none());
        for i in 0..ON_THE_WAY {
            assert!(returns.give(buffer(i)));
        }
        for i in 0..10 {
            assert!(!returns.give(buffer(i)), "buffer {i}: nobody would come for it");
        }
        let mut back = 0;
        while home.try_recv().is_some() {
            back += 1;
        }
        assert_eq!(back, ON_THE_WAY);
        // The next one takes the rest along.
        assert!(returns.give(buffer(1)));
        while home.try_recv().is_some() {
            back += 1;
        }
        assert_eq!(back, ON_THE_WAY + 11);

        for i in 0..ON_THE_WAY + 1 {
            let _ = returns.give(buffer(i));
        }
        drop(home);
        assert!(returns.give(buffer(1)), "freed here, with what was left");
        assert_eq!(returns.left_len.load(Ordering::Relaxed), 0);
    }
}
