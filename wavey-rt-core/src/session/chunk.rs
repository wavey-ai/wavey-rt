//! A payload chunk of the send direction, in a memory mapping of its own.
//!
//! The chunks are nearly all the memory a sender takes, and a server's sessions
//! give theirs back when their streams rest. From the system's allocator that
//! could stop the thread: glibc keeps what is freed until the end of its heap is
//! free, and then returns all of it in one call, which took 14 to 24 ms when
//! 10,000 sessions had each sent 120 KB. Unmapping a chunk returns its 92 KiB,
//! never more, in some microseconds, and at once.
//!
//! Linux allows a process 65,530 mappings unless told otherwise
//! (`vm.max_map_count`), for everything in it. Neighbouring chunks become one
//! mapping, but a freed one between two others divides it again, so the chunks
//! may count one by one. Hence at most `MOST_MAPPED` of them are mapped; more,
//! and those the kernel refuses, come from the allocator, as they do on every
//! other system.
//!
//! A new mapping costs the first frame after a rest 2 to 4 µs, with the pages it
//! touches first, and where hundreds of sessions wake together each waits for
//! those before it. So what resting sessions give back stays with their
//! thread for a while, up to `MOST_SPARE` chunks for all of them, and serves
//! whoever sends next. A recycled chunk still holds old payload bytes, of any
//! session of the thread. They are never sent or read: a slot only ever names
//! bytes that its own packet wrote.

use super::{DataChunk, CHUNK_BYTES};
use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;

/// The smallest page of any system that maps them. A mapping starts on one, and
/// a chunk of the allocator never does, which tells them apart.
const PAGE: usize = 4_096;
/// What a chunk of the allocator has before its first byte: this, or twice this
/// where it would begin a page. The byte before the first one says which.
const HEAD: usize = 16;

pub(super) struct Chunk(NonNull<DataChunk>);

// SAFETY: it owns its bytes, as a `Box` does.
unsafe impl Send for Chunk {}
unsafe impl Sync for Chunk {}

impl Chunk {
    #[cold]
    #[inline(never)]
    pub fn new() -> Self {
        Self(map::take().unwrap_or_else(Self::from_heap))
    }

    const fn heap_layout() -> Layout {
        match Layout::from_size_align(CHUNK_BYTES + 2 * HEAD, HEAD) {
            Ok(l) => l,
            Err(_) => panic!("a chunk is small"),
        }
    }

    fn from_heap() -> NonNull<DataChunk> {
        // SAFETY: the layout has a size. `head` is 16 or 32, and the block is 32
        // bytes longer than a chunk, so all of the chunk and the byte before it
        // are within the block.
        unsafe {
            let block = alloc_zeroed(Self::heap_layout());
            if block.is_null() {
                handle_alloc_error(Self::heap_layout());
            }
            let begins_page = (block as usize + HEAD) % PAGE == 0;
            let head = HEAD << u32::from(begins_page);
            let first = block.add(head);
            first.sub(1).write(head as u8);
            NonNull::new_unchecked(first.cast())
        }
    }

    /// A session that rests gives it to the thread's next sender, or to the
    /// system if there are enough of them.
    pub fn park(self) {
        if self.is_mapped() && map::park(self.0) {
            std::mem::forget(self);
        }
    }

    #[inline]
    fn is_mapped(&self) -> bool {
        self.0.as_ptr() as usize % PAGE == 0
    }
}

impl Drop for Chunk {
    #[inline(never)]
    fn drop(&mut self) {
        if self.is_mapped() {
            map::give(self.0);
            return;
        }
        // SAFETY: from `from_heap`, which wrote the distance to the start of the
        // block before the first byte, and nobody else has the chunk.
        unsafe {
            let first = self.0.as_ptr().cast::<u8>();
            let head = usize::from(first.sub(1).read());
            dealloc(first.sub(head), Self::heap_layout());
        }
    }
}

impl Deref for Chunk {
    type Target = DataChunk;
    #[inline(always)]
    fn deref(&self) -> &DataChunk {
        // SAFETY: valid and initialized (zeroed by the system) until the drop.
        unsafe { self.0.as_ref() }
    }
}

impl DerefMut for Chunk {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut DataChunk {
        // SAFETY: as in `deref`, and nobody else has the chunk.
        unsafe { self.0.as_mut() }
    }
}

/// How many payload chunks of all sessions of this process have a mapping of
/// their own now. (The memory of those does not pass through the program's
/// allocator, so what counts allocations does not see it.)
#[doc(hidden)]
pub fn mapped_chunks() -> usize {
    map::mapped()
}

/// The chunks that the sessions of this thread gave back when they came to rest
/// ([`Session::release_send_memory`](super::Session::release_send_memory)), up to
/// 512 of 92 KiB, wait for the next one that sends. This gives up to `most` of
/// them back to the system: those that nobody has needed between the last two
/// calls with `look`, and with `usize::MAX` all. Returns how many more of those
/// there are, and how many are kept in all.
///
/// The engine of `wavey-rt-mio` does it, with a `look` once a minute. Whoever
/// calls `release_send_memory` in a loop of his own should do it too, or a thread
/// keeps up to 48 MB until it ends.
pub fn release_spare_chunks(look: bool, most: usize) -> (usize, usize) {
    map::release(look, most)
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64"),
    target_pointer_width = "64",
    not(miri)
))]
mod map {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::{c_int, c_long, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    const PROT_READ_WRITE: c_int = 1 | 2;
    const MAP_PRIVATE: c_int = 0x02;
    const MAP_ANONYMOUS: c_int = 0x20;
    /// No huge pages (since Linux 6.7; without a meaning before): chunks of
    /// several sessions would share one, and none could be given back alone.
    const MAP_STACK: c_int = 0x2_0000;
    const MADV_DONTNEED: c_int = 4;

    unsafe extern "C" {
        fn mmap(at: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, from: c_long) -> *mut c_void;
        fn munmap(at: *mut c_void, len: usize) -> c_int;
        fn madvise(at: *mut c_void, len: usize, advice: c_int) -> c_int;
    }

    /// Half of the mappings that Linux allows a process by default: 3 GB of chunks.
    #[cfg(not(test))]
    const MOST_MAPPED: usize = 32_768;
    #[cfg(test)]
    const MOST_MAPPED: usize = 2_048;

    /// Chunks that a thread keeps for its next senders: 48 MB.
    const MOST_SPARE: usize = 512;

    /// Chunks that have a mapping now, the spare ones too.
    static MAPPED: AtomicUsize = AtomicUsize::new(0);

    pub fn mapped() -> usize {
        MAPPED.load(Relaxed)
    }

    /// Chunks that wait for the next sender of this thread, the coldest first.
    /// Also those that the kernel would not unmap, because that would have
    /// divided a mapping when there were as many as it allows: their memory is
    /// given back, only the addresses are still taken.
    struct Spare {
        chunks: Vec<NonNull<DataChunk>>,
        /// The fewest there were since the last look: so many nobody needed.
        least: usize,
        /// So many are to go.
        unused: usize,
    }

    thread_local! {
        static SPARE: RefCell<Spare> =
            const { RefCell::new(Spare { chunks: Vec::new(), least: 0, unused: 0 }) };
    }

    impl Drop for Spare {
        fn drop(&mut self) {
            for at in self.chunks.drain(..) {
                // (If it is refused, the addresses stay taken for good.)
                unmap(at);
            }
        }
    }

    impl Spare {
        fn pop(&mut self) -> Option<NonNull<DataChunk>> {
            let at = self.chunks.pop();
            self.least = self.least.min(self.chunks.len());
            self.unused = self.unused.min(self.chunks.len());
            at
        }
    }

    pub fn park(at: NonNull<DataChunk>) -> bool {
        let park = |s: &RefCell<Spare>| {
            let chunks = &mut s.borrow_mut().chunks;
            let room = chunks.len() < MOST_SPARE;
            if room {
                chunks.push(at);
            }
            room
        };
        SPARE.try_with(park).unwrap_or(false)
    }

    pub fn release(look: bool, most: usize) -> (usize, usize) {
        let release = |s: &RefCell<Spare>| {
            let mut s = s.borrow_mut();
            if look {
                s.unused = s.least;
                s.least = s.chunks.len();
            }
            if most == usize::MAX {
                s.unused = s.chunks.len();
            }
            let n = s.unused.min(most);
            s.unused -= n;
            s.least = s.least.saturating_sub(n);
            let refused: Vec<_> = s.chunks.drain(..n).filter(|&at| !unmap_or_empty(at)).collect();
            s.chunks.extend(refused);
            (s.unused, s.chunks.len())
        };
        SPARE.try_with(release).unwrap_or((0, 0))
    }

    fn unmap(at: NonNull<DataChunk>) -> bool {
        // SAFETY: a mapping of this length from `take`, which nobody uses.
        let gone = unsafe { munmap(at.as_ptr().cast(), CHUNK_BYTES) } == 0;
        if gone {
            MAPPED.fetch_sub(1, Relaxed);
        }
        gone
    }

    pub fn take() -> Option<NonNull<DataChunk>> {
        if let Ok(Some(at)) = SPARE.try_with(|s| s.borrow_mut().pop()) {
            return Some(at);
        }
        if MAPPED.fetch_add(1, Relaxed) < MOST_MAPPED {
            let flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_STACK;
            // SAFETY: a new mapping, where the kernel finds room for it.
            let at = unsafe { mmap(std::ptr::null_mut(), CHUNK_BYTES, PROT_READ_WRITE, flags, -1, 0) };
            // (`MAP_FAILED` is the last address, and no page begins there.)
            if at as usize % PAGE == 0 {
                if let Some(at) = NonNull::new(at.cast()) {
                    return Some(at);
                }
            }
        }
        MAPPED.fetch_sub(1, Relaxed);
        None
    }

    /// Gives the memory back, and if the kernel allows it the addresses too.
    fn unmap_or_empty(at: NonNull<DataChunk>) -> bool {
        let gone = unmap(at);
        if !gone {
            // SAFETY: as in `unmap`. The pages go, and are zero when used again.
            unsafe { madvise(at.as_ptr().cast(), CHUNK_BYTES, MADV_DONTNEED) };
        }
        gone
    }

    pub fn give(at: NonNull<DataChunk>) {
        if !unmap_or_empty(at) {
            // (While the thread ends there is no such list: the addresses stay
            // taken.)
            let _ = SPARE.try_with(|s| s.borrow_mut().chunks.push(at));
        }
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64"),
    target_pointer_width = "64",
    not(miri)
)))]
mod map {
    use super::*;

    pub fn mapped() -> usize {
        0
    }
    pub fn take() -> Option<NonNull<DataChunk>> {
        None
    }
    pub fn park(_: NonNull<DataChunk>) -> bool {
        false
    }
    pub fn release(_look: bool, _most: usize) -> (usize, usize) {
        (0, 0)
    }
    pub fn give(_: NonNull<DataChunk>) {
        unreachable!("no chunk is mapped here")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// More than may be mapped (2,048 in tests): the rest is the allocator's,
    /// and nobody can tell them apart.
    #[test]
    fn the_allocator_has_the_rest() {
        let mut all: Vec<Chunk> = (0..2_100).map(|_| Chunk::new()).collect();
        assert!(all.iter().any(|c| !c.is_mapped()));
        for (n, c) in all.iter_mut().enumerate() {
            c[0] = n as u8;
            c[CHUNK_BYTES - 1] = !(n as u8);
        }
        for (n, c) in all.iter().enumerate() {
            assert_eq!((c[0], c[CHUNK_BYTES - 1]), (n as u8, !(n as u8)));
        }
        // From another thread than the one that took them.
        std::thread::spawn(move || drop(all)).join().unwrap();
    }

    /// One that would begin a page begins 16 bytes later.
    #[test]
    fn what_the_allocator_gives_is_never_taken_for_a_mapping() {
        for _ in 0..64 {
            let some: Vec<Chunk> = (0..40).map(|_| Chunk(Chunk::from_heap())).collect();
            assert!(some.iter().all(|c| !c.is_mapped()));
        }
    }

    /// What nobody has needed between two looks goes, the rest stays.
    #[test]
    fn spare_chunks_go_when_they_are_not_needed() {
        // (A thread of its own: another test may have left some.)
        let check = || {
            let mut some: Vec<Chunk> = (0..40).map(|_| Chunk::new()).collect();
            some.retain(Chunk::is_mapped);
            let n = some.len();
            some.into_iter().for_each(Chunk::park);
            assert_eq!(release_spare_chunks(true, 3), (0, n));
            // Ten at once are needed.
            let used: Vec<Chunk> = (0..n.min(10)).map(|_| Chunk::new()).collect();
            let used = used.into_iter().filter(Chunk::is_mapped).map(Chunk::park).count();
            let unused = n - used;
            assert_eq!(release_spare_chunks(false, 3), (0, n));
            assert_eq!(release_spare_chunks(true, 3), (unused.saturating_sub(3), n - unused.min(3)));
            assert_eq!(release_spare_chunks(false, 1_000), (0, used));
            assert_eq!(release_spare_chunks(true, 0), (used, used));
            assert_eq!(release_spare_chunks(false, usize::MAX), (0, 0));
        };
        std::thread::spawn(check).join().unwrap();
    }
}
