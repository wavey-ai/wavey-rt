//! Immutable, reference-counted payload bytes for zero-copy fan-out.
//!
//! [`Session::send_frame`](crate::Session::send_frame) copies every payload
//! into the session's private slab. That is right for one stream, but a
//! broadcast, a fan-out shard or a mesh relay hands the *same* bytes to hundreds
//! or thousands of sessions, and each private copy is a cold 1.3 KiB write per
//! packet per viewer plus the memory to hold it until it is acknowledged.
//!
//! A [`SharedPayload`] is a handle to one immutable buffer. Sessions queued
//! through [`Session::send_frame_shared`](crate::Session::send_frame_shared) or
//! [`Session::try_send_unit_shared`](crate::Session::try_send_unit_shared) keep
//! a clone of the handle (one reference-count increment per frame per session,
//! not per fragment) and read the bytes in place when a packet is encrypted,
//! retransmitted or folded into a coded repair. The buffer is freed when the
//! last session has had it acknowledged or has reclaimed it.

use std::sync::Arc;

/// Where the bytes of a [`SharedPayload`] live.
enum PayloadBytes {
    /// A buffer this handle took ownership of (no copy, no extra allocation
    /// for the bytes).
    Owned(Vec<u8>),
    /// A buffer the caller already shares for its own purposes.
    Shared(Arc<[u8]>),
}

/// A cheap-to-clone handle to immutable payload bytes that any number of
/// sessions, on any threads, can queue without copying.
///
/// Cloning costs one atomic increment. The handle is `Send + Sync`.
///
/// # Reference-count traffic across threads
///
/// The count that sessions touch belongs to the handle, not to the bytes, so
/// it never shares a cache line with the payload. When the sessions that will
/// send one buffer live on several threads, give each thread its own handle
/// built from the same `Arc<[u8]>`:
///
/// ```
/// use std::sync::Arc;
/// use wavey_rt_core::SharedPayload;
///
/// let frame: Arc<[u8]> = Arc::from(vec![0u8; 4096]);
/// // One of these per shard thread: the per-session increments and decrements
/// // then stay on a cache line only that thread writes.
/// let for_this_shard = SharedPayload::from_arc(frame.clone());
/// assert_eq!(for_this_shard.len(), 4096);
/// ```
#[derive(Clone)]
pub struct SharedPayload {
    inner: Arc<PayloadBytes>,
}

impl SharedPayload {
    /// Takes ownership of `bytes` without copying them.
    #[inline]
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Self {
            inner: Arc::new(PayloadBytes::Owned(bytes)),
        }
    }

    /// Wraps an existing shared buffer without copying it. The new handle has
    /// its own reference count (see the type-level note on threads).
    #[inline]
    pub fn from_arc(bytes: Arc<[u8]>) -> Self {
        Self {
            inner: Arc::new(PayloadBytes::Shared(bytes)),
        }
    }

    /// Copies `bytes` once into a new shared buffer.
    #[inline]
    pub fn copy_from_slice(bytes: &[u8]) -> Self {
        Self::from_vec(bytes.to_vec())
    }

    /// Makes this the handle to `bytes`, without another allocation for the
    /// handle, and returns the bytes it had (an empty `Vec` if those were in
    /// a shared buffer). Only when there are no clones of it; `Err` has
    /// `bytes` otherwise.
    #[inline]
    pub fn replace(&mut self, bytes: Vec<u8>) -> Result<Vec<u8>, Vec<u8>> {
        match Arc::get_mut(&mut self.inner) {
            Some(inner) => match std::mem::replace(inner, PayloadBytes::Owned(bytes)) {
                PayloadBytes::Owned(old) => Ok(old),
                PayloadBytes::Shared(_) => Ok(Vec::new()),
            },
            None => Err(bytes),
        }
    }

    /// The payload bytes.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match &*self.inner {
            PayloadBytes::Owned(v) => v,
            PayloadBytes::Shared(a) => a,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    /// `true` when both handles are clones of one another (same handle
    /// allocation), which is what lets consecutive units share one reference.
    #[inline]
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        Arc::ptr_eq(&a.inner, &b.inner)
    }

    /// Number of live clones of this handle (sessions still holding the
    /// buffer, plus the caller's own copies). For tests and diagnostics.
    #[inline]
    pub fn handle_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }
}

impl AsRef<[u8]> for SharedPayload {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl From<Vec<u8>> for SharedPayload {
    #[inline]
    fn from(bytes: Vec<u8>) -> Self {
        Self::from_vec(bytes)
    }
}

impl From<Box<[u8]>> for SharedPayload {
    #[inline]
    fn from(bytes: Box<[u8]>) -> Self {
        Self::from_vec(bytes.into_vec())
    }
}

impl From<Arc<[u8]>> for SharedPayload {
    #[inline]
    fn from(bytes: Arc<[u8]>) -> Self {
        Self::from_arc(bytes)
    }
}

impl From<&[u8]> for SharedPayload {
    #[inline]
    fn from(bytes: &[u8]) -> Self {
        Self::copy_from_slice(bytes)
    }
}

impl std::fmt::Debug for SharedPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedPayload")
            .field("len", &self.len())
            .field("handles", &self.handle_count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructors_share_without_copying() {
        let v = vec![1u8, 2, 3, 4];
        let p = v.as_ptr();
        let owned = SharedPayload::from_vec(v);
        assert_eq!(owned.as_slice().as_ptr(), p, "from_vec keeps the buffer");
        assert_eq!(owned.as_slice(), &[1, 2, 3, 4]);

        let arc: Arc<[u8]> = Arc::from(&[9u8, 8, 7][..]);
        let shared = SharedPayload::from_arc(arc.clone());
        assert_eq!(shared.as_slice().as_ptr(), arc.as_ptr());
        assert_eq!(Arc::strong_count(&arc), 2);
        // Clones of the handle touch the handle's count, not the buffer's.
        let c1 = shared.clone();
        let c2 = shared.clone();
        assert_eq!(Arc::strong_count(&arc), 2);
        assert_eq!(shared.handle_count(), 3);
        assert!(SharedPayload::ptr_eq(&c1, &c2));
        assert!(!SharedPayload::ptr_eq(&c1, &SharedPayload::from_arc(arc.clone())));
        drop((shared, c1, c2));
        assert_eq!(Arc::strong_count(&arc), 1, "last handle releases the buffer");

        let boxed: Box<[u8]> = vec![5u8; 10].into_boxed_slice();
        assert_eq!(SharedPayload::from(boxed).len(), 10);
        assert!(SharedPayload::from(&[][..]).is_empty());
        assert_eq!(SharedPayload::copy_from_slice(b"abc").as_ref(), b"abc");
    }

    #[test]
    fn only_the_sole_handle_takes_other_bytes() {
        let arc: Arc<[u8]> = Arc::from(&[9u8, 8, 7][..]);
        let mut p = SharedPayload::from_arc(arc.clone());
        let session = p.clone();
        assert_eq!(p.replace(vec![1, 2]), Err(vec![1, 2]));
        assert_eq!(session.as_slice(), [9, 8, 7]);
        drop(session);
        assert_eq!(p.replace(vec![1, 2]), Ok(vec![]));
        assert_eq!(Arc::strong_count(&arc), 1, "the old bytes are let go of");
        assert_eq!(p.replace(vec![3]), Ok(vec![1, 2]));
        assert_eq!(p.as_slice(), [3]);
    }

    #[test]
    fn handle_is_send_and_sync_and_usable_across_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SharedPayload>();
        let p = SharedPayload::from_vec((0..=255u8).collect());
        let sums: Vec<u32> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..4)
                .map(|_| {
                    let p = p.clone();
                    s.spawn(move || p.as_slice().iter().map(|&b| b as u32).sum::<u32>())
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(sums.iter().all(|&s| s == 255 * 128));
        assert_eq!(p.handle_count(), 1);
    }
}
