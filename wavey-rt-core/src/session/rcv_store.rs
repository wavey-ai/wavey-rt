//! Receive storage: packet slots and payload bytes for the live window only.
//!
//! Two halves, both sized by what is buffered rather than by the ring:
//!
//! - **Slots.** The ring of `ring_slots` packet slots is cut into blocks of 64
//!   (1.5 KiB). A block exists only while the window (or the packets kept
//!   behind it for FEC) reaches into it. The table that finds a block is sized
//!   by the window too: up to 8 blocks it is part of the session, so a slot is
//!   one step away; a longer window gets a table of its own.
//! - **Payloads.** Bytes are appended to pages in order of arrival, each
//!   packet rounded up to 64 bytes, and a slot records where its payload
//!   starts. A page is given back once the highest sequence stored in it has
//!   passed out of use, so 100-byte packets take 128 bytes each and not a full
//!   datagram's stride. A page comes free as a whole, so its size follows the
//!   stream: 4 KiB when a small packet opens it, else 16 KiB, and 64 KiB once
//!   the session buffers half a megabyte.
//!   The page being filled and the page being delivered from are held in the
//!   session itself, one step from their bytes; the rest are in a queue.
//!
//! Blocks and pages come from, and return to, a small pool of the current
//! thread that all its sessions share, so a page one session has finished with
//! serves the next instead of every session keeping its own spares. The pool
//! is thread-local: no lock, nothing to wait for. A session may move between
//! threads; what it frees goes to the pool of the thread it runs on. What the
//! pool has not needed for a while is freed (`trim_pool`).
//!
//! A recycled page still holds old payload bytes (of any session of the
//! thread, as recycled heap memory does). They are never readable: a slot only
//! ever names bytes its own packet wrote, and a packet that fails
//! authentication gets no slot.

use super::prefetch;
use super::rcv_slot::{RcvSlot, Slot, EMPTY_SLOT};
use crate::fec::{seq_lt, SourceMeta, MAX_PAYLOAD_LEN};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;

const BLOCK_SHIFT: u32 = 6;
/// Slots in one block.
pub(super) const BLOCK_SLOTS: usize = 1 << BLOCK_SHIFT;
/// Bytes in a payload page: 32 packets of 100 bytes, 12 or 48 of 1,316.
pub(super) const PAGE_BYTES: [usize; 3] = [4 * 1024, 16 * 1024, 64 * 1024];
/// A payload of up to this many bytes opens a page of the smallest size.
const SMALL_PAYLOAD: usize = 256;
/// A session that buffers about this many bytes opens pages of the largest
/// size, a small part of what it holds by then: fewer changes of page, and
/// longer runs of memory for the CPU to fetch ahead.
const LONG_WINDOW: usize = 512 * 1024;
/// Payload start positions within a page are multiples of this.
const PAYLOAD_ALIGN: usize = 64;
/// Blocks the session itself has room for: a cache line of pointers, for a
/// window of at least 448 packets with those kept behind it.
const NEAR_BLOCKS: usize = 8;

/// A payload's place: page number (22 bits, wrapping) and start / 64 (10 bits).
const OFF_BITS: u32 = 10;
const OFF_MASK: u32 = (1 << OFF_BITS) - 1;
const PAGE_NO_MASK: u32 = u32::MAX >> OFF_BITS;
/// Not a page number.
const NO_PAGE: u32 = u32::MAX;
const _: () = assert!(PAGE_BYTES[2] / PAYLOAD_ALIGN == 1 << OFF_BITS);
const _: () = assert!(MAX_PAYLOAD_LEN <= PAGE_BYTES[0]);

/// Pages of each size (1, 4 and 4 MiB) and blocks (384 KiB) a thread's pool
/// may always keep.
const POOL_PAGES: [usize; 3] = [256, 256, 64];
const POOL_BLOCKS: usize = 256;
/// Above that it keeps at most this many per session living on the thread (up
/// to 64 KiB of a size): streams that run in step give back and take storage
/// in step too.
const SESSION_PAGES: [usize; 3] = [4, 4, 1];
const SESSION_BLOCKS: usize = 4;
/// Most buffers freed at a time by `trim_pool`, and of each kind when a
/// session closes: other sessions of the thread wait for it.
const TRIM_AT_ONCE: usize = 256;
const CLOSE_AT_ONCE: usize = 16;
/// Buffers of each kind that `trim_pool` keeps although they were not needed.
const TRIM_KEEPS: usize = 4;
/// Pages of each size and blocks (0.6 MB) that a thread keeps when its last
/// session has closed: enough for the start of the next one.
const LAST_PAGES: [usize; 3] = [16, 16, 4];
const LAST_BLOCKS: usize = 16;

type Block = [RcvSlot; BLOCK_SLOTS];
/// One of `PAGE_BYTES`, and `PAGE_PAD` to start on a cache line.
type PageBuf = Box<[u8]>;
const PAGE_PAD: usize = PAYLOAD_ALIGN;

/// Storage no session of the thread is using.
struct Pool {
    /// By size.
    pages: [Vec<PageBuf>; 3],
    #[allow(clippy::vec_box)]
    blocks: Vec<Box<Block>>,
    /// Sessions with a receive store that live on this thread. Shared with
    /// them because one that has moved away tells it so from its new thread.
    /// Only a session's first use, its move and its end touch it.
    sessions: Arc<AtomicUsize>,
    /// The fewest pages of each size and blocks parked at once since the last
    /// trim: that many were not needed.
    least: [usize; 4],
    /// How many trims there were (wrapping).
    trims: u32,
}

impl Pool {
    /// With room for what it may always keep, so that giving storage back does
    /// not grow the lists of a thread with up to 64 sessions.
    fn new() -> Self {
        Self {
            pages: POOL_PAGES.map(Vec::with_capacity),
            blocks: Vec::with_capacity(POOL_BLOCKS),
            sessions: Arc::new(AtomicUsize::new(0)),
            least: [0; 4],
            trims: 0,
        }
    }

    #[inline]
    fn take_page(&mut self, size: usize) -> Option<PageBuf> {
        let page = self.pages[size].pop();
        self.least[size] = self.least[size].min(self.pages[size].len());
        page
    }

    #[inline]
    fn take_block(&mut self) -> Option<Box<Block>> {
        let block = self.blocks.pop();
        self.least[3] = self.least[3].min(self.blocks.len());
        block
    }

    /// Frees what has stayed parked since the last trim, if there was none
    /// since the caller's last look, at which it was told `seen`.
    fn trim(&mut self, seen: u32) -> u32 {
        if seen == self.trims {
            let mut left = TRIM_AT_ONCE;
            for (shelf, least) in self.pages.iter_mut().zip(&mut self.least) {
                free_oldest(shelf, least, &mut left);
            }
            free_oldest(&mut self.blocks, &mut self.least[3], &mut left);
            if left == 0 {
                return self.trims; // The next caller goes on.
            }
            self.least = [0; 4];
            for (least, shelf) in self.least.iter_mut().zip(&self.pages) {
                *least = shelf.len();
            }
            self.least[3] = self.blocks.len();
            self.trims = self.trims.wrapping_add(1);
        }
        self.trims
    }

    /// Brings the shelves nearer to what the sessions left on the thread may
    /// keep. When there are none left nobody waits, and nobody would come by
    /// to free the rest later.
    fn session_closed(&mut self) {
        if self.sessions.load(Relaxed) == 0 {
            for (shelf, keep) in self.pages.iter_mut().zip(LAST_PAGES) {
                shelf.truncate(keep);
            }
            self.blocks.truncate(LAST_BLOCKS);
            return;
        }
        for size in 0..PAGE_BYTES.len() {
            let max = self.at_most(POOL_PAGES[size], SESSION_PAGES[size]);
            let shelf = &mut self.pages[size];
            shelf.truncate(max.max(shelf.len().saturating_sub(CLOSE_AT_ONCE)));
        }
        let max = self.at_most(POOL_BLOCKS, SESSION_BLOCKS);
        let len = self.blocks.len();
        self.blocks
            .truncate(max.max(len.saturating_sub(CLOSE_AT_ONCE)));
    }

    #[inline]
    fn give_page(&mut self, buf: PageBuf) {
        let size = size_of_page(buf.len() - PAGE_PAD);
        let max = self.at_most(POOL_PAGES[size], SESSION_PAGES[size]);
        park(&mut self.pages[size], buf, max);
    }

    #[inline]
    fn give_block(&mut self, block: Box<Block>) {
        let max = self.at_most(POOL_BLOCKS, SESSION_BLOCKS);
        park(&mut self.blocks, block, max);
    }

    #[inline]
    fn at_most(&self, always: usize, per_session: usize) -> usize {
        always.max(self.sessions.load(Relaxed) * per_session)
    }
}

/// Parks `x` unless `max` are there already.
#[inline]
fn park<T>(shelf: &mut Vec<T>, x: T, max: usize) {
    if shelf.len() < max {
        shelf.push(x);
    } else {
        // `x` goes, and one more while there are too many: the shelf shrinks
        // as the sessions that filled it close or move away.
        shelf.truncate(max.max(shelf.len() - 1));
    }
}

/// Frees up to `least` of the buffers that were parked first, and no more
/// than `left` allows. A few stay in any case: the next burst may begin
/// elsewhere in a page and be a little larger.
fn free_oldest<T>(shelf: &mut Vec<T>, least: &mut usize, left: &mut usize) {
    // Parking may have dropped some of them since.
    let unused = (*least).min(shelf.len());
    let spare = TRIM_KEEPS + (shelf.len() - unused) / 4;
    let n = unused.saturating_sub(spare).min(*left);
    shelf.drain(..n);
    *least -= n;
    *left -= n;
}

/// Frees the storage that the sessions of this thread have not needed for a
/// while. Returns another number each time it has freed all of that: what was
/// not needed between two such times is freed at the second. Each session
/// looks once in its hold time and says what it was told then (0 the first
/// time): if that number still holds, nobody has done it for as long. No clock
/// is compared, because engines that share a thread do not share one.
pub(super) fn trim_pool(seen: u32) -> u32 {
    with_pool(|p| p.trim(seen)).unwrap_or(0)
}

thread_local! {
    static POOL: RefCell<Pool> = RefCell::new(Pool::new());
}

/// Runs `f` on the thread's pool; `None` once the thread is exiting and the
/// pool is gone (storage is then allocated and freed as if there were none).
#[inline]
fn with_pool<R>(f: impl FnOnce(&mut Pool) -> R) -> Option<R> {
    POOL.try_with(|p| f(&mut p.borrow_mut())).ok()
}

/// Counts a session among those of the thread it was last seen on.
#[derive(Default)]
struct Home(Option<Arc<AtomicUsize>>);

impl Home {
    /// The session runs on the thread of `pool` now.
    #[inline]
    fn settle(&mut self, pool: &Pool) {
        if !matches!(&self.0, Some(home) if Arc::ptr_eq(home, &pool.sessions)) {
            self.leave();
            pool.sessions.fetch_add(1, Relaxed);
            self.0 = Some(Arc::clone(&pool.sessions));
        }
    }

    fn leave(&mut self) {
        if let Some(home) = self.0.take() {
            home.fetch_sub(1, Relaxed);
        }
    }
}

#[cold]
#[inline(never)]
fn new_page(bytes: usize) -> PageBuf {
    // Zeroed heap memory (never built on the stack).
    vec![0u8; bytes + PAGE_PAD].into_boxed_slice()
}

#[cold]
#[inline(never)]
fn new_block() -> Box<Block> {
    Box::new([EMPTY_SLOT; BLOCK_SLOTS])
}

struct Page {
    /// Empty when there is no page, or when it is held in `RcvStore::out`.
    buf: PageBuf,
    /// Highest sequence stored in the page.
    max_seq: u32,
    /// Where in `buf` the first cache line starts. The allocator gives 16-byte
    /// alignment; payload copies and AES run fewest steps from a full line.
    pad: u32,
}

impl Page {
    /// Allocates nothing.
    fn none() -> Self {
        Self {
            buf: PageBuf::default(),
            max_seq: 0,
            pad: 0,
        }
    }

    #[inline]
    fn bytes(&self) -> &[u8] {
        &self.buf[self.pad as usize..]
    }
}

/// Laid out by use. The first two cache lines are what storing a packet reads,
/// the third is delivery's; the rest is for a session with a long window.
#[repr(C)]
pub(super) struct RcvStore {
    /// The block table while the window fits in it: block `n` (sequence / 64)
    /// is at `n & block_mask`.
    near: [Option<Box<Block>>; NEAR_BLOCKS],
    // Line 2.
    /// The page being filled.
    tail: Page,
    /// Bytes used in it, and its size (0 when there is none).
    tail_used: u32,
    tail_size: u32,
    /// Its number.
    tail_no: u32,
    /// Number of the page in `out`, or `NO_PAGE`.
    out_no: u32,
    /// Everything below this sequence is out of use (see `advance`).
    floor: u32,
    /// Entries of the block table less one.
    block_mask: u32,
    /// A block this many or fewer ahead of the floor's has a place in the
    /// table: `block_mask`, or anything once the table covers the ring.
    block_reach: u32,
    /// `max_seq` of the first of `pages`.
    front_max: u32,
    home: Home,
    // Line 3.
    /// The page last delivered from, unless that was the tail. Its place in
    /// `pages` is kept, without its buffer.
    out: Page,
    /// The full payload pages in order of arrival, numbered up to `tail_no - 1`.
    pages: VecDeque<Page>,
    /// Pages and blocks this session keeps for itself (`prealloc`).
    own: Option<Box<Own>>,
    // Line 4.
    /// The block table of a longer window (more than `NEAR_BLOCKS` entries);
    /// empty until one needs it.
    far: Vec<Option<Box<Block>>>,
    /// Blocks in the whole ring; 0 until `init`.
    ring_blocks: u32,
    /// The store is set up, and the session has its room for loss recovery and
    /// reports, which it gives back when the stream rests.
    pub ready: bool,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::offset_of;
    assert!(std::mem::size_of::<Page>() == 24);
    assert!(offset_of!(RcvStore, tail) == 64);
    assert!(offset_of!(RcvStore, out) == 2 * 64);
    assert!(offset_of!(RcvStore, far) == 3 * 64);
};

#[derive(Default)]
struct Own {
    /// All of `page_bytes`.
    pages: Vec<PageBuf>,
    page_bytes: usize,
    #[allow(clippy::vec_box)]
    blocks: Vec<Box<Block>>,
    keep_pages: usize,
    keep_blocks: usize,
}

impl RcvStore {
    /// Allocates nothing.
    pub fn new() -> Self {
        Self {
            near: [const { None }; NEAR_BLOCKS],
            tail: Page::none(),
            tail_used: 0,
            tail_size: 0,
            tail_no: PAGE_NO_MASK,
            out_no: NO_PAGE,
            floor: 0,
            block_mask: 0,
            block_reach: 0,
            front_max: 0,
            home: Home::default(),
            out: Page::none(),
            pages: VecDeque::new(),
            own: None,
            far: Vec::new(),
            ring_blocks: 0,
            ready: false,
        }
    }

    #[inline]
    pub fn is_init(&self) -> bool {
        self.ring_blocks != 0
    }

    /// Sets the store up for a ring of `slots` (a power of two >= 64).
    #[cold]
    #[inline(never)]
    pub fn init(&mut self, slots: usize) {
        let blocks = (slots >> BLOCK_SHIFT).max(1);
        self.ring_blocks = blocks as u32;
        self.set_table_len(blocks.min(NEAR_BLOCKS));
        self.pages.reserve(4);
        with_pool(|p| self.home.settle(p));
    }

    fn set_table_len(&mut self, len: usize) {
        debug_assert!(len.is_power_of_two() && len <= self.ring_blocks as usize);
        self.block_mask = len as u32 - 1;
        self.block_reach = if len as u32 == self.ring_blocks {
            u32::MAX
        } else {
            self.block_mask
        };
    }

    #[inline(always)]
    fn is_near(&self) -> bool {
        self.block_mask < NEAR_BLOCKS as u32
    }

    fn table(&self) -> &[Option<Box<Block>>] {
        if self.is_near() {
            &self.near
        } else {
            &self.far
        }
    }

    fn table_mut(&mut self) -> &mut [Option<Box<Block>>] {
        if self.is_near() {
            &mut self.near
        } else {
            &mut self.far
        }
    }

    /// Makes the block table one of at least `blocks` entries, or of the whole
    /// ring. Moves pointers only: at most one for every 64 packets buffered.
    #[cold]
    #[inline(never)]
    fn grow_table(&mut self, blocks: usize) {
        let ring = self.ring_blocks as usize;
        let old = self.block_mask as usize + 1;
        // In steps of four at least, so even the longest window grows it
        // only four times.
        let len = blocks.min(ring).next_power_of_two().max(old * 4).min(ring);
        let mut far = Vec::with_capacity(len);
        far.resize_with(len, || None);
        // Every block there is belongs to one of the `old` numbers from the
        // floor's on, so its number follows from its place.
        let first = (self.floor >> BLOCK_SHIFT) as usize;
        for (i, block) in self.table_mut().iter_mut().enumerate() {
            if let Some(block) = block.take() {
                let no = first.wrapping_add(i.wrapping_sub(first) & (old - 1));
                far[no & (len - 1)] = Some(block);
            }
        }
        self.far = far;
        self.set_table_len(len);
    }

    /// Takes storage for `packets` packets of up to `max_payload` bytes now
    /// and keeps that much for this session afterwards.
    pub fn prealloc(&mut self, packets: usize, max_payload: usize) {
        let page_bytes = PAGE_BYTES[size_for(max_payload, 0)];
        let per_page = page_bytes / max_payload.max(1).next_multiple_of(PAYLOAD_ALIGN);
        let ring = self.ring_blocks as usize;
        let packets = packets.min(ring << BLOCK_SHIFT);
        // One more of each: a window need not start on a boundary.
        let pages = packets.div_ceil(per_page) + 1;
        let blocks = (packets.div_ceil(BLOCK_SLOTS) + 1).min(ring);
        if blocks > self.block_mask as usize + 1 {
            self.grow_table(blocks);
        }
        let used = self.table().iter().flatten().count();
        let filled = self.pages.len() + usize::from(self.tail_size != 0);
        let own = self.own.get_or_insert_default();
        if own.keep_pages == 0 {
            own.page_bytes = page_bytes;
        }
        own.keep_pages = own.keep_pages.max(pages);
        own.keep_blocks = own.keep_blocks.max(blocks);
        own.pages.reserve(own.keep_pages - own.pages.len());
        own.blocks.reserve(own.keep_blocks - own.blocks.len());
        while own.pages.len() + filled < own.keep_pages {
            own.pages.push(new_page(own.page_bytes));
        }
        while own.blocks.len() + used < own.keep_blocks {
            own.blocks.push(new_block());
        }
        self.pages.reserve(own.keep_pages);
    }

    /// The block with the slot for `seq`.
    #[inline(always)]
    fn block(&self, seq: u32) -> Option<&Block> {
        let i = ((seq >> BLOCK_SHIFT) & self.block_mask) as usize;
        if self.is_near() {
            self.near[i & (NEAR_BLOCKS - 1)].as_deref()
        } else {
            self.far.get(i)?.as_deref()
        }
    }

    /// The slot at the place of `seq`, which may hold another packet or none;
    /// `None` if there is no block there.
    #[inline]
    pub fn slot(&self, seq: u32) -> Option<&RcvSlot> {
        Some(&self.block(seq)?[seq as usize & (BLOCK_SLOTS - 1)])
    }

    /// Prefetches the slots of `next` and `head`, and where the next payload
    /// will go.
    #[inline]
    pub fn prefetch(&self, next: u32, head: u32) {
        self.prefetch_slot(next);
        self.prefetch_slot(head);
        let at = self
            .tail
            .buf
            .as_ptr()
            .wrapping_add(self.tail.pad as usize + self.tail_used as usize);
        prefetch(at);
        prefetch(at.wrapping_add(64));
    }

    /// Prefetches the slot of `seq`.
    #[inline]
    pub fn prefetch_slot(&self, seq: u32) {
        if let Some(slot) = self.slot(seq) {
            prefetch(slot);
        }
    }

    /// Bit `i` says whether `first + i` is stored, for `i < n` (at most 64).
    pub fn present_bits(&self, first: u32, n: u32) -> u64 {
        debug_assert!(n <= 64);
        let (mut bits, mut done) = (0u64, 0u32);
        while done < n {
            let seq = first.wrapping_add(done);
            let at = seq as usize & (BLOCK_SLOTS - 1);
            let run = (BLOCK_SLOTS - at).min((n - done) as usize);
            if let Some(block) = self.block(seq) {
                let mut part = 0u64;
                for (i, s) in block[at..at + run].iter().enumerate() {
                    part |= u64::from(s.present(seq.wrapping_add(i as u32))) << i;
                }
                bits |= part << done;
            }
            done += run as u32;
        }
        bits
    }

    /// The slot of the stored packet `seq` (`seq` not below the floor).
    #[inline]
    pub fn get(&self, seq: u32) -> Option<&RcvSlot> {
        self.slot(seq).filter(|s| s.present(seq))
    }

    #[inline]
    pub fn present(&self, seq: u32) -> bool {
        self.slot(seq).is_some_and(|s| s.present(seq))
    }

    /// Every one of the `n` packets from `first` on is stored and has at most
    /// `max_len` payload bytes. False when any is below the floor.
    pub fn holds_run(&self, first: u32, n: u32, max_len: usize) -> bool {
        if seq_lt(first, self.floor) {
            return false;
        }
        let mut done = 0u32;
        while done < n {
            let seq = first.wrapping_add(done);
            let at = seq as usize & (BLOCK_SLOTS - 1);
            let run = (BLOCK_SLOTS - at).min((n - done) as usize);
            let Some(block) = self.block(seq) else {
                return false;
            };
            let mut want = seq;
            for s in &block[at..at + run] {
                if !s.present(want) || s.payload_len() > max_len {
                    return false;
                }
                want = want.wrapping_add(1);
            }
            done += run as u32;
        }
        true
    }

    /// Looks packets up for the FEC decoder, which may ask for any sequence
    /// and asks for a repair's window in order: a block or page is found once
    /// for all the packets that share it.
    #[inline]
    pub fn sources<'a>(&'a self) -> impl FnMut(u32) -> Option<(SourceMeta, &'a [u8])> {
        const NONE: u32 = u32::MAX; // neither a block nor a page number
        static NO_BLOCK: Block = [EMPTY_SLOT; BLOCK_SLOTS];
        let (mut block_no, mut block) = (NONE, &NO_BLOCK);
        let (mut page_no, mut page) = (NONE, &[][..]);
        move |seq| {
            if seq >> BLOCK_SHIFT != block_no {
                block_no = seq >> BLOCK_SHIFT;
                block = self.block(seq).unwrap_or(&NO_BLOCK);
            }
            let s = &block[seq as usize & (BLOCK_SLOTS - 1)];
            if !s.present(seq) || seq_lt(seq, self.floor) {
                return None;
            }
            let at = s.payload_at();
            if at >> OFF_BITS != page_no {
                page_no = at >> OFF_BITS;
                page = self.page(page_no);
            }
            let off = (at & OFF_MASK) as usize * PAYLOAD_ALIGN;
            Some((s.meta(), page.get(off..off + s.payload_len())?))
        }
    }

    /// Page number `no`, which holds a stored packet's payload.
    #[inline]
    fn page(&self, no: u32) -> &[u8] {
        if no == self.tail_no {
            self.tail.bytes()
        } else if no == self.out_no {
            self.out.bytes()
        } else {
            self.pages[self.place_of(no)].bytes()
        }
    }

    /// Where in `pages` the full page number `no` is.
    #[inline]
    fn place_of(&self, no: u32) -> usize {
        let first = self.tail_no.wrapping_sub(self.pages.len() as u32);
        (no.wrapping_sub(first) & PAGE_NO_MASK) as usize
    }

    /// The payload bytes of a stored packet's slot.
    #[inline]
    pub fn payload(&self, s: &RcvSlot) -> &[u8] {
        let at = s.payload_at();
        let off = (at & OFF_MASK) as usize * PAYLOAD_ALIGN;
        &self.page(at >> OFF_BITS)[off..off + s.payload_len()]
    }

    /// Keeps the page of `s`, a stored packet about to be delivered, at hand:
    /// the packets after it are mostly in the same one.
    #[inline]
    pub fn deliver_from(&mut self, s: &RcvSlot) {
        let no = s.payload_at() >> OFF_BITS;
        if no != self.tail_no && no != self.out_no {
            self.change_out(no);
        }
    }

    #[inline(never)]
    fn change_out(&mut self, no: u32) {
        if self.out_no != NO_PAGE {
            let old = self.place_of(self.out_no);
            self.pages[old].buf = std::mem::take(&mut self.out.buf);
        }
        let i = self.place_of(no);
        let page = &mut self.pages[i];
        self.out = Page {
            buf: std::mem::take(&mut page.buf),
            max_seq: page.max_seq,
            pad: page.pad,
        };
        self.out_no = no;
    }

    /// Room for a payload of `len` bytes, not yet belonging to a packet:
    /// `store_reserved` keeps it, anything else abandons it.
    #[inline]
    pub fn reserve(&mut self, len: usize) -> &mut [u8] {
        if self.tail_used as usize + len.max(1) > self.tail_size as usize {
            self.open_page(len);
        }
        let off = self.tail.pad as usize + self.tail_used as usize;
        &mut self.tail.buf[off..off + len]
    }

    /// Stores packet `seq`, whose `meta.payload_len` payload bytes were
    /// written to the slice `reserve` returned last.
    #[inline(always)]
    pub fn store_reserved(
        &mut self,
        seq: u32,
        meta: SourceMeta,
        fec_recovered: bool,
        retransmitted: bool,
    ) {
        debug_assert!(!seq_lt(seq, self.floor));
        let off = self.tail_used;
        if off == 0 || seq_lt(self.tail.max_seq, seq) {
            self.tail.max_seq = seq;
        }
        let at = (self.tail_no << OFF_BITS) | (off / PAYLOAD_ALIGN as u32);
        // An empty payload takes a step too: the packet at the start of a page
        // is then always the first one in it, which `max_seq` relies on.
        let step = u32::from(meta.payload_len.max(1)) + (PAYLOAD_ALIGN as u32 - 1);
        self.tail_used = off + (step & !(PAYLOAD_ALIGN as u32 - 1));
        // Two live blocks never share a place in the table.
        let ahead = seq.wrapping_sub(self.floor & !(BLOCK_SLOTS as u32 - 1)) >> BLOCK_SHIFT;
        if ahead > self.block_reach {
            self.grow_table(ahead as usize + 1);
        }
        let i = ((seq >> BLOCK_SHIFT) & self.block_mask) as usize;
        let place = if self.is_near() {
            &mut self.near[i & (NEAR_BLOCKS - 1)]
        } else {
            &mut self.far[i]
        };
        let block = match place {
            Some(block) => block,
            none => none.insert(Self::take_block(&mut self.own, &mut self.home)),
        };
        block[seq as usize & (BLOCK_SLOTS - 1)].store(seq, meta, at, fec_recovered, retransmitted);
    }

    /// Stores packet `seq` with a copy of `payload` (`meta.payload_len` bytes).
    #[inline(always)]
    pub fn store(
        &mut self,
        seq: u32,
        meta: SourceMeta,
        payload: &[u8],
        fec_recovered: bool,
        retransmitted: bool,
    ) {
        debug_assert_eq!(payload.len(), usize::from(meta.payload_len));
        self.reserve(payload.len()).copy_from_slice(payload);
        self.store_reserved(seq, meta, fec_recovered, retransmitted);
    }

    /// Starts an empty window at `floor` (nothing may be stored).
    #[inline]
    pub fn start_at(&mut self, floor: u32) {
        self.floor = floor;
    }

    /// Everything below this sequence is out of use.
    #[cfg(test)]
    pub fn floor(&self) -> u32 {
        self.floor
    }

    /// Declares every sequence below `floor` out of use and gives back the
    /// blocks and pages that held nothing newer. `highest` is the highest
    /// sequence stored.
    #[inline]
    pub fn advance(&mut self, floor: u32, highest: u32) {
        let old = self.floor;
        if !seq_lt(old, floor) {
            return;
        }
        self.floor = floor;
        if (old ^ floor) >> BLOCK_SHIFT != 0 {
            self.release_blocks(old, highest);
        }
        if !self.pages.is_empty() && seq_lt(self.front_max, floor) {
            self.release_pages();
        }
    }

    #[cold]
    #[inline(never)]
    fn release_blocks(&mut self, old: u32, highest: u32) {
        let span = (self.block_mask + 1) << BLOCK_SHIFT;
        let floor = self.floor;
        let end = floor & !(BLOCK_SLOTS as u32 - 1);
        let mut at = old & !(BLOCK_SLOTS as u32 - 1);
        if end.wrapping_sub(at) > span {
            at = end.wrapping_sub(span);
        }
        while at != end {
            let i = ((at >> BLOCK_SHIFT) & self.block_mask) as usize;
            let place = &mut self.table_mut()[i];
            if seq_lt(highest, at.wrapping_add(span)) {
                if let Some(block) = place.take() {
                    self.give_block(block);
                }
            } else if let Some(block) = place {
                // The window spans the whole ring: the block already holds
                // packets of the next lap, so only its old slots are emptied.
                for s in block.iter_mut() {
                    if seq_lt(s.seq(), floor) {
                        s.clear_payload();
                    }
                }
            }
            at = at.wrapping_add(BLOCK_SLOTS as u32);
        }
    }

    #[cold]
    #[inline(never)]
    fn release_pages(&mut self) {
        while seq_lt(self.front_max, self.floor) {
            let first = self.tail_no.wrapping_sub(self.pages.len() as u32) & PAGE_NO_MASK;
            let Some(page) = self.pages.pop_front() else {
                break;
            };
            let buf = if first == self.out_no {
                self.out_no = NO_PAGE;
                std::mem::take(&mut self.out.buf)
            } else {
                page.buf
            };
            self.give_page(buf);
            match self.pages.front() {
                Some(front) => self.front_max = front.max_seq,
                None => break,
            }
        }
    }

    /// Makes the page being filled one with room for any payload, sized for
    /// packets like the one of `len` bytes that needs it.
    #[cold]
    #[inline(never)]
    fn open_page(&mut self, len: usize) {
        if self.tail_size != 0 && seq_lt(self.tail.max_seq, self.floor) {
            // Nothing in it is in use any more: fill it again.
            self.tail_used = 0;
            return;
        }
        // No page: nothing is buffered, and `max_seq` says nothing.
        let packets = match self.tail_size {
            0 => 0,
            _ => self.tail.max_seq.wrapping_sub(self.floor) as usize,
        };
        let buffered = packets.saturating_mul(len);
        let buf = self
            .own
            .as_mut()
            .and_then(|own| own.pages.pop())
            .unwrap_or_else(|| {
                let size = size_for(len, buffered);
                with_pool(|p| {
                    self.home.settle(p);
                    p.take_page(size)
                })
                .flatten()
                .unwrap_or_else(|| new_page(PAGE_BYTES[size]))
            });
        let size = (buf.len() - PAGE_PAD) as u32;
        let pad = buf.as_ptr().align_offset(PAGE_PAD).min(PAGE_PAD) as u32;
        let full = std::mem::replace(
            &mut self.tail,
            Page {
                buf,
                max_seq: 0,
                pad,
            },
        );
        if self.tail_size != 0 {
            if self.pages.is_empty() {
                self.front_max = full.max_seq;
            }
            self.pages.push_back(full);
        }
        self.tail_no = self.tail_no.wrapping_add(1) & PAGE_NO_MASK;
        self.tail_size = size;
        self.tail_used = 0;
    }

    #[cold]
    #[inline(never)]
    fn take_block(own: &mut Option<Box<Own>>, home: &mut Home) -> Box<Block> {
        let block = own.as_mut().and_then(|own| own.blocks.pop()).or_else(|| {
            with_pool(|p| {
                home.settle(p);
                p.take_block()
            })
            .flatten()
        });
        match block {
            Some(mut block) => {
                *block = [EMPTY_SLOT; BLOCK_SLOTS];
                block
            }
            None => new_block(),
        }
    }

    /// Gives a block back: to the session while it keeps some, else the pool.
    fn give_block(&mut self, block: Box<Block>) {
        match &mut self.own {
            Some(own) if own.blocks.len() < own.keep_blocks => own.blocks.push(block),
            _ => {
                with_pool(|p| p.give_block(block));
            }
        }
    }

    fn give_page(&mut self, buf: PageBuf) {
        match &mut self.own {
            Some(own)
                if own.pages.len() < own.keep_pages && own.page_bytes + PAGE_PAD == buf.len() =>
            {
                own.pages.push(buf);
            }
            _ => {
                with_pool(|p| p.give_page(buf));
            }
        }
    }

    /// Drops every stored packet and gives all blocks and pages back; the
    /// next window starts at `floor`.
    #[cold]
    #[inline(never)]
    pub fn reset(&mut self, floor: u32) {
        for i in 0..self.table().len() {
            if let Some(block) = self.table_mut()[i].take() {
                self.give_block(block);
            }
        }
        let tail = std::mem::replace(&mut self.tail, Page::none());
        let out = std::mem::replace(&mut self.out, Page::none());
        while let Some(page) = self.pages.pop_front() {
            if !page.buf.is_empty() {
                self.give_page(page.buf);
            }
        }
        for page in [out, tail] {
            if !page.buf.is_empty() {
                self.give_page(page.buf);
            }
        }
        self.out_no = NO_PAGE;
        (self.tail_used, self.tail_size) = (0, 0);
        self.floor = floor;
    }

    /// `(blocks, pages)` in use.
    #[cfg(test)]
    pub fn in_use(&self) -> (usize, usize) {
        (
            self.table().iter().flatten().count(),
            self.pages.len() + usize::from(self.tail_size != 0),
        )
    }

    /// `(blocks, pages)` kept for this session and not in use.
    #[cfg(test)]
    pub fn parked(&self) -> (usize, usize) {
        self.own
            .as_ref()
            .map_or((0, 0), |own| (own.blocks.len(), own.pages.len()))
    }
}

/// The size (an index of `PAGE_BYTES`) of the page that a payload of `len`
/// bytes opens in a session with about `buffered` bytes.
#[inline]
fn size_for(len: usize, buffered: usize) -> usize {
    if buffered >= LONG_WINDOW {
        2
    } else {
        usize::from(len > SMALL_PAYLOAD)
    }
}

/// The index of a page's size in `PAGE_BYTES`.
#[inline]
fn size_of_page(bytes: usize) -> usize {
    usize::from(bytes > PAGE_BYTES[0]) + usize::from(bytes > PAGE_BYTES[1])
}

impl Drop for RcvStore {
    /// A closed session's storage serves the thread's next one.
    fn drop(&mut self) {
        self.home.leave();
        self.own = None;
        self.reset(0);
        with_pool(Pool::session_closed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn meta(len: usize, tag: u32) -> SourceMeta {
        SourceMeta {
            payload_len: len as u16,
            frame_id: tag,
            frag_idx: 0,
            frag_count: 1,
            timestamp_us: tag,
            flags: 0,
        }
    }

    fn lookup(s: &RcvStore, seq: u32) -> Option<(SourceMeta, &[u8])> {
        s.sources()(seq)
    }

    fn body(seq: u32, len: usize) -> Vec<u8> {
        (0..len as u32)
            .map(|i| (seq.wrapping_mul(31) ^ i) as u8)
            .collect()
    }

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (z ^ (z >> 31)) % n
        }
    }

    /// What the thread's pool holds: blocks, and pages of each size.
    fn pooled() -> (usize, [usize; 3]) {
        with_pool(|p| (p.blocks.len(), p.pages.each_ref().map(Vec::len))).unwrap()
    }

    /// Sessions the pool counts as living on this thread.
    fn sessions_here() -> usize {
        with_pool(|p| p.sessions.load(Relaxed)).unwrap()
    }

    /// Runs `f` on a thread of its own, with a pool of its own.
    fn on_new_thread<R: Send>(f: impl FnOnce() -> R + Send) -> R {
        std::thread::scope(|s| s.spawn(f).join().unwrap())
    }

    /// A store holding packets `0..n` of `len` bytes.
    fn filled(ring: usize, n: u32, len: usize) -> RcvStore {
        let mut s = RcvStore::new();
        s.init(ring);
        for seq in 0..n {
            s.store(seq, meta(len, seq), &body(seq, len), false, false);
        }
        s
    }

    #[test]
    fn allocates_nothing_until_used() {
        let mut s = RcvStore::new();
        assert!(!s.is_init() && !s.present(0) && s.slot(5).is_none());
        s.advance(1_000, 0);
        s.init(1_024);
        assert!(s.is_init());
        assert_eq!((s.in_use(), s.parked()), ((0, 0), (0, 0)));
        assert_eq!((s.table().len(), s.far.capacity()), (NEAR_BLOCKS, 0));
        // An empty payload is a packet like any other.
        s.start_at(700);
        s.store(700, meta(0, 1), &[], false, false);
        assert!(s.present(700));
        assert_eq!(lookup(&s, 700), Some((meta(0, 1), &[][..])));
        assert_eq!(s.in_use(), (1, 1));
    }

    #[test]
    fn small_packets_share_a_page_and_large_ones_fill_it() {
        for (len, per_page) in [
            (1usize, 64u32),
            (64, 64),
            (100, 32),
            (256, 16),
            (257, 51),
            (1_316, 12),
            (1_456, 11),
        ] {
            let mut s = RcvStore::new();
            s.init(4_096);
            for seq in 0..per_page {
                s.store(seq, meta(len, seq), &body(seq, len), false, false);
            }
            assert_eq!(s.in_use().1, 1, "{len}");
            s.store(per_page, meta(len, 0), &body(per_page, len), false, false);
            assert_eq!(s.in_use().1, 2, "{len}");
            for seq in 0..=per_page {
                assert_eq!(lookup(&s, seq).unwrap().1, body(seq, len));
            }
        }
    }

    #[test]
    fn an_empty_packet_keeps_its_page_like_any_other() {
        // 40 is empty and the first in its page, then older packets fill the
        // page and others: it may go only once 40 itself is out of use.
        let mut s = RcvStore::new();
        s.init(256);
        s.store(40, meta(0, 40), &[], false, false);
        for seq in 0..40 {
            s.store(seq, meta(1_456, seq), &body(seq, 1_456), false, false);
        }
        // One small page (40 and two more), then four large ones.
        assert_eq!(s.in_use().1, 5);
        s.advance(40, 40);
        assert_eq!(lookup(&s, 40), Some((meta(0, 40), &[][..])));
        assert_eq!(s.payload(s.get(40).unwrap()), &[] as &[u8]);
        s.store(41, meta(1_456, 41), &body(41, 1_456), false, false);
        s.advance(41, 41);
        assert_eq!(lookup(&s, 41).unwrap().1, body(41, 1_456));
        assert!(lookup(&s, 40).is_none());
    }

    #[test]
    fn an_abandoned_reservation_leaves_no_trace() {
        let mut s = RcvStore::new();
        s.init(64);
        s.store(0, meta(10, 0), &body(0, 10), false, false);
        let to = s.reserve(1_456);
        assert_eq!(to.as_ptr().align_offset(64), 0);
        to.fill(0xEE);
        s.reserve(20).copy_from_slice(&body(1, 20));
        s.store_reserved(1, meta(20, 1), false, true);
        assert_eq!(lookup(&s, 0).unwrap().1, body(0, 10));
        assert_eq!(lookup(&s, 1).unwrap().1, body(1, 20));
        assert_eq!((s.in_use(), s.tail_used), ((1, 1), 128));
    }

    #[test]
    fn a_long_window_gets_a_table_of_its_own_and_large_pages() {
        on_new_thread(|| {
            let mut s = RcvStore::new();
            s.init(16_384);
            s.start_at(100);
            // Seven blocks and a bit from the floor's: still in the session.
            for seq in 100..64 * 8 {
                s.store(seq, meta(1_316, seq), &body(seq, 1_316), false, false);
            }
            assert!(s.is_near() && s.far.is_empty());
            assert_eq!((s.in_use().0, s.pages.len()), (7, 411 / 12));
            // One packet far ahead: the table grows, nothing else moves.
            s.store(6_000, meta(5, 9), b"ahead", false, false);
            assert_eq!((s.table().len(), s.in_use().0), (128, 8));
            assert_eq!(lookup(&s, 6_000).unwrap().1, b"ahead");
            for seq in 64 * 8..2_000 {
                s.store(seq, meta(1_316, seq), &body(seq, 1_316), false, false);
            }
            assert_eq!(s.table().len(), 128);
            for seq in 100..2_000 {
                assert_eq!(lookup(&s, seq).unwrap().1, body(seq, 1_316), "{seq}");
                s.deliver_from(&s.get(seq).copied().unwrap());
            }
            let large = s.pages.iter().filter(|p| p.buf.len() > PAGE_BYTES[1] * 2);
            assert!(large.count() >= (2_000 - 512) / 48 - 1);
            // The window is short again: so are the pages, and what is parked
            // of the large ones is bounded.
            for seq in 2_000..2_300 {
                s.advance(seq - 50, 6_000);
                s.store(seq, meta(1_316, seq), &body(seq, 1_316), false, false);
            }
            s.advance(6_000, 6_000);
            assert_eq!(lookup(&s, 6_000).unwrap().1, b"ahead");
            s.store(6_001, meta(1_316, 1), &body(1, 1_316), false, false);
            s.advance(6_001, 6_001);
            assert_eq!(s.in_use(), (1, 1));
            assert!(pooled().1[2] > 20 && pooled().1[2] <= POOL_PAGES[2]);
            for seq in 6_002..6_100 {
                s.store(seq, meta(1_316, seq), &body(seq, 1_316), false, false);
            }
            assert_eq!(s.tail_size as usize, PAGE_BYTES[1]);
        });
    }

    #[test]
    fn the_page_delivered_from_is_found_like_any_other() {
        let mut s = filled(1_024, 100, 1_316);
        assert_eq!(s.in_use().1, 9);
        // Back and forth over full pages and the one being filled.
        for seq in [0u32, 1, 12, 13, 50, 99, 3, 97, 40, 30, 11] {
            let slot = *s.get(seq).unwrap();
            s.deliver_from(&slot);
            assert_eq!(s.payload(&slot), body(seq, 1_316));
            assert_eq!(s.in_use().1, 9);
            assert!((0..100).all(|q| lookup(&s, q).unwrap().1 == body(q, 1_316)));
        }
        // Page 0 is held apart now, and is given back like the others.
        on_new_thread(move || {
            s.advance(12, 99);
            assert_eq!((s.in_use().1, pooled().1), (8, [0, 1, 0]));
            assert!(s.out.buf.is_empty() && s.out_no == NO_PAGE);
            s.deliver_from(&s.get(70).copied().unwrap());
            drop(s);
            assert_eq!(pooled(), (2, [0, 9, 0]));
        });
    }

    #[test]
    fn storage_follows_the_window_and_serves_the_next_session() {
        on_new_thread(|| {
            let mut s = RcvStore::new();
            s.init(16_384);
            for seq in 0..20_000u32 {
                s.advance(seq.saturating_sub(150), seq);
                s.store(seq, meta(1_316, seq), &body(seq, 1_316), false, false);
                let (blocks, pages) = s.in_use();
                assert!(blocks <= 4 && pages <= 151 / 12 + 2, "{blocks} {pages}");
            }
            // Everything the window ever needed, and no more, was allocated.
            let (used, free) = (s.in_use(), pooled());
            assert_eq!((free.1[0], free.1[2]), (0, 0));
            let all = (used.0 + free.0, used.1 + free.1[1]);
            assert!(all.0 <= 5 && all.1 <= 15, "{used:?} {free:?}");
            drop(s);
            assert_eq!(pooled(), (all.0, [0, all.1, 0]));
            let mut t = RcvStore::new();
            t.init(64);
            t.store(9, meta(900, 9), &body(9, 900), false, false);
            assert_eq!(pooled(), (all.0 - 1, [0, all.1 - 1, 0]));
            // A recycled block shows nothing of its last user.
            assert!((0..64).all(|q| q == 9 || t.slot(q) == Some(&EMPTY_SLOT)));
            // Small packets take and give back small pages.
            let mut a = RcvStore::new();
            a.init(1_024);
            for seq in 0..3_000u32 {
                a.advance(seq.saturating_sub(150), seq);
                a.store(seq, meta(100, seq), &body(seq, 100), false, false);
                assert!(a.in_use().1 <= 151 / 32 + 2 && a.in_use().1 + pooled().1[0] <= 7);
            }
            let n = a.in_use().1 + pooled().1[0];
            drop(a);
            assert_eq!(pooled().1, [n, all.1 - 1, 0]);
            // Preallocated storage stays with its session.
            let mut own = RcvStore::new();
            own.init(1_024);
            own.prealloc(100, 1_316);
            assert_eq!(own.parked(), (3, 10));
            let before = pooled();
            for seq in 0..5_000u32 {
                own.advance(seq.saturating_sub(80), seq);
                own.store(seq, meta(1_316, seq), &body(seq, 1_316), false, false);
            }
            assert_eq!(pooled(), before);
            assert_eq!(own.parked().1 + own.in_use().1, 10);
        });
    }

    #[test]
    fn the_pool_is_bounded_and_shrinks_as_sessions_close() {
        on_new_thread(|| {
            // 100 sessions with 24 pages and 5 blocks each give 11 and 1 back
            // in step; four pages for each are kept.
            let mut all: Vec<RcvStore> = (0..100).map(|_| filled(1_024, 264, 1_400)).collect();
            assert_eq!((all[0].in_use(), sessions_here()), ((5, 24), 100));
            for s in &mut all {
                s.advance(121, 263);
            }
            assert_eq!(pooled(), (100, [0, 400, 0]));
            // They close: what stays parked falls to what always may, and
            // with the last one to what the next begins with.
            all.truncate(1);
            assert_eq!(sessions_here(), 1);
            assert_eq!(pooled(), (POOL_BLOCKS, [0, POOL_PAGES[1], 0]));
            drop(all);
            assert_eq!(sessions_here(), 0);
            assert_eq!(pooled(), (LAST_BLOCKS, [0, LAST_PAGES[1], 0]));

            let mut s = filled(65_536, 65_536, 1_400);
            assert_eq!(s.in_use().0, 1_024);
            s.reset(70_000);
            assert_eq!(s.in_use(), (0, 0));
            assert!(!s.present(65_535));
            let (blocks, pages) = pooled();
            assert_eq!((blocks, pages[2]), (POOL_BLOCKS, POOL_PAGES[2]));
            drop(s);
            assert_eq!(pooled(), (LAST_BLOCKS, [0, LAST_PAGES[1], LAST_PAGES[2]]));
        });
    }

    /// Storage nobody needed for a while is freed, and nothing else.
    #[test]
    fn the_pool_gives_back_what_it_does_not_need() {
        on_new_thread(|| {
            let mut s = filled(4_096, 0, 0);
            let mut seq = 0;
            // Bursts of 240 packets (20 pages, 5 blocks at most) or 60.
            let mut burst = |s: &mut RcvStore, n: u32| {
                for q in seq..seq + n {
                    s.store(q, meta(1_316, q), &body(q, 1_316), false, false);
                }
                seq += n;
                s.advance(seq - 1, seq - 1);
            };
            burst(&mut s, 240);
            let all = (pooled().0 + s.in_use().0, pooled().1[1] + s.in_use().1);
            assert!(all.0 >= 4 && all.1 >= 20, "{all:?}");
            // The first look sees only the time before the burst.
            assert_eq!(trim_pool(0), 1);
            assert_eq!(pooled().1[1] + s.in_use().1, all.1);
            // Large bursts now and then keep what they need.
            for i in 2..5 {
                burst(&mut s, 60);
                burst(&mut s, 240);
                assert_eq!(trim_pool(i - 1), i);
                assert!(pooled().1[1] + s.in_use().1 >= all.1);
            }
            // Nothing happens at the look of a session that has not seen the
            // last trim yet.
            let before = pooled();
            assert_eq!((trim_pool(3), pooled()), (4, before));
            // Small bursts do not need all of it.
            burst(&mut s, 60);
            assert_eq!(trim_pool(4), 5);
            burst(&mut s, 60);
            assert_eq!(trim_pool(5), 6);
            let kept = pooled().1[1] + s.in_use().1;
            // They take 5 pages; a few to spare, and the one being filled.
            let most = 5 + (TRIM_KEEPS + 5 / 4) + 1;
            assert!((5..=most).contains(&kept) && most < all.1, "{kept}");
            // Without any, next to nothing is parked in the end.
            trim_pool(6);
            assert_eq!(trim_pool(7), 8);
            assert_eq!(pooled(), (TRIM_KEEPS, [0, TRIM_KEEPS, 0]));
            burst(&mut s, 240);
        });
    }

    /// Neither a trim nor a session's end frees thousands of buffers at once.
    #[test]
    fn storage_is_freed_a_little_at_a_time() {
        on_new_thread(|| {
            let mut all: Vec<RcvStore> = (0..200).map(|_| filled(1_024, 264, 1_400)).collect();
            for s in &mut all {
                s.advance(121, 263);
            }
            assert_eq!(pooled(), (200, [0, 800, 0]));
            assert_eq!(trim_pool(0), 1);
            assert_eq!(pooled(), (200, [0, 800, 0]));
            for parked in [800 - 256, 800 - 512, 800 - 768] {
                assert_eq!(trim_pool(1), 1);
                assert_eq!(pooled(), (200, [0, parked, 0]));
            }
            assert_eq!(trim_pool(1), 2);
            assert_eq!(pooled(), (TRIM_KEEPS, [0, TRIM_KEEPS, 0]));
            // A session with nothing stored lets the shelves shrink too.
            for s in &mut all {
                s.reset(300);
            }
            assert_eq!(pooled(), (800, [0, 800, 0]));
            while all.len() > 1 {
                let before = pooled();
                all.pop();
                let after = pooled();
                assert!(before.0 - after.0 <= CLOSE_AT_ONCE);
                assert!(before.1[1] - after.1[1] <= CLOSE_AT_ONCE);
                let may = (all.len() * SESSION_PAGES[1]).max(POOL_PAGES[1]);
                assert_eq!(after.1[1], may);
            }
            assert_eq!(pooled(), (POOL_BLOCKS, [0, POOL_PAGES[1], 0]));
            // Nobody waits for the last one.
            drop(all);
            assert_eq!(pooled(), (LAST_BLOCKS, [0, LAST_PAGES[1], 0]));
        });
    }

    /// Storage taken on one thread and given back on another (a session closed
    /// elsewhere, or moved) leaves no debt that lets a pool grow.
    #[test]
    fn the_pool_stays_bounded_when_sessions_leave_the_thread() {
        on_new_thread(|| {
            for _ in 0..3 {
                let gone: Vec<RcvStore> = (0..100).map(|_| filled(1_024, 264, 1_400)).collect();
                on_new_thread(move || {
                    drop(gone);
                    assert_eq!(sessions_here(), 0);
                    assert_eq!(pooled(), (LAST_BLOCKS, [0, LAST_PAGES[1], 0]));
                });
            }
            assert_eq!(sessions_here(), 0);
            // 40 sessions come and go: 960 pages pass through the pool.
            let here: Vec<RcvStore> = (0..40).map(|_| filled(1_024, 264, 1_400)).collect();
            assert_eq!(sessions_here(), 40);
            drop(here);
            let (blocks, pages) = pooled();
            assert_eq!((blocks, pages), (LAST_BLOCKS, [0, LAST_PAGES[1], 0]));
        });
    }

    /// A session counts once, on the thread it runs on.
    #[test]
    fn a_session_that_moves_is_counted_where_it_lives() {
        on_new_thread(|| {
            let mut s = filled(1_024, 10, 1_316);
            let stays = filled(1_024, 10, 1_316);
            assert_eq!(sessions_here(), 2);
            s = on_new_thread(move || {
                for seq in 10..40 {
                    s.store(seq, meta(1_316, seq), &body(seq, 1_316), false, false);
                }
                assert_eq!(sessions_here(), 1);
                s
            });
            // The other thread, with its pool, is gone. Back here:
            assert_eq!(sessions_here(), 1);
            for seq in 40..80 {
                s.store(seq, meta(1_316, seq), &body(seq, 1_316), false, false);
            }
            assert_eq!(sessions_here(), 2);
            assert!((0..80).all(|q| lookup(&s, q).unwrap().1 == body(q, 1_316)));
            drop(s);
            assert_eq!(sessions_here(), 1);
            drop(stays);
            assert_eq!(sessions_here(), 0);
        });
    }

    /// The store against a map of what a full ring of slots would hold, over
    /// random reordering, loss, window lengths up to the whole ring, sizes,
    /// restarts and sequence wrap.
    #[test]
    fn equals_a_full_ring() {
        for case in 0..70u64 {
            let mut r = Rng(case.wrapping_mul(0xA24B_AED4_963E_E407));
            let ring = 64u32 << r.below(7);
            let keep = 80 + r.below(64) as u32;
            let mut s = RcvStore::new();
            s.init(ring as usize);
            let mut start = if case % 3 == 0 {
                u32::MAX - 500
            } else {
                r.below(1 << 32) as u32
            };
            s.start_at(start.wrapping_sub(keep));
            // Ring index -> (sequence, payload); entries below the floor go.
            let mut model: BTreeMap<u32, (u32, Vec<u8>)> = BTreeMap::new();
            let mut highest = start.wrapping_sub(1);
            let mut reach = 1;
            for step in 0..6_000u32 {
                if step % 750 == 0 {
                    // Short windows grow long within one session.
                    let most = (ring >> r.below(6)).max(1);
                    reach = 1 + r.below(u64::from(most)) as u32;
                }
                let seq = start.wrapping_add(r.below(u64::from(reach)) as u32);
                if !s.present(seq) {
                    let len = [0, 1, 63, 64, 65, 100, 700, 1_316, 1_456][r.below(9) as usize];
                    let b = body(seq ^ step, len);
                    s.store(seq, meta(len, step), &b, false, step % 2 == 0);
                    model.insert(seq & (ring - 1), (seq, b));
                    if seq_lt(highest, seq) {
                        highest = seq;
                    }
                }
                if r.below(3) == 0 {
                    // The window never passes the highest packet by more than one.
                    let room = highest.wrapping_sub(start).wrapping_add(1);
                    start = start.wrapping_add(r.below(u64::from(room.min(40)) + 1) as u32);
                    let floor = start.wrapping_sub(keep);
                    s.advance(floor, highest);
                    model.retain(|_, (q, _)| !seq_lt(*q, floor));
                }
                if r.below(2_000) == 0 {
                    start = start.wrapping_add(ring + r.below(1 << 20) as u32);
                    highest = start.wrapping_sub(1);
                    s.reset(start.wrapping_sub(keep));
                    model.clear();
                }
                if step % (ring / 64).max(16) == 0 {
                    // In window order, as the decoder asks, and as a bitmap.
                    let from = start.wrapping_sub(r.below(64) as u32);
                    let n = 1 + r.below(64) as u32;
                    let mut want = 0u64;
                    let mut sources = s.sources();
                    for i in 0..n {
                        let q = from.wrapping_add(i);
                        want |= u64::from(s.present(q)) << i;
                        let got = sources(q);
                        assert_eq!(got, lookup(&s, q));
                        assert_eq!(got.is_some(), s.present(q));
                    }
                    drop(sources);
                    assert_eq!(s.present_bits(from, n), want);
                    let max = r.below(1_500) as usize;
                    let all = (0..n).all(|i| {
                        lookup(&s, from.wrapping_add(i)).is_some_and(|(_, p)| p.len() <= max)
                    });
                    assert_eq!(s.holds_run(from, n, max), all);
                    assert_eq!(s.present_bits(from, 0), 0);
                    for off in 0..keep + ring {
                        let q = start.wrapping_sub(keep).wrapping_add(off);
                        let want = model.get(&(q & (ring - 1))).filter(|e| e.0 == q);
                        assert_eq!(
                            lookup(&s, q).map(|(_, p)| p),
                            want.map(|e| &e.1[..]),
                            "case {case} step {step} seq {q}"
                        );
                    }
                    // Delivery takes a packet of any page.
                    if let Some(&slot) = s.get(from) {
                        s.deliver_from(&slot);
                        assert_eq!(Some(s.payload(&slot)), lookup(&s, from).map(|e| e.1));
                    }
                }
            }
        }
    }
}
