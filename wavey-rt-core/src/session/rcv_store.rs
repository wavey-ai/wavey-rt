//! Receive storage: packet slots and payload bytes for the live window only.
//!
//! Two halves, both sized by what is buffered rather than by the ring:
//!
//! - **Slots.** The ring of `ring_slots` packet slots is cut into blocks of 64
//!   (1.5 KiB). A block exists only while the window (or the packets kept
//!   behind it for FEC) reaches into it; the session holds one pointer per
//!   block of the ring.
//! - **Payloads.** Bytes are appended to pages in order of arrival, each
//!   packet rounded up to 64 bytes, and a slot records where its payload
//!   starts. A page is given back once the highest sequence stored in it has
//!   passed out of use, so 100-byte packets take 128 bytes each and not a full
//!   datagram's stride. A page is 16 KiB, or 4 KiB when a small packet opens
//!   it: a page comes free as a whole, so a slow stream of small packets would
//!   otherwise walk through twice the memory it needs, and out of the cache.
//!
//! Blocks and pages come from, and return to, a small pool of the current
//! thread that all its sessions share, so a page one session has finished with
//! serves the next instead of every session keeping its own spares. The pool
//! is thread-local: no lock, no atomic, nothing to wait for. A session may
//! move between threads; what it frees goes to the pool of the thread it runs
//! on.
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

const BLOCK_SHIFT: u32 = 6;
/// Slots in one block.
pub(super) const BLOCK_SLOTS: usize = 1 << BLOCK_SHIFT;
/// Bytes in a large payload page: 12 packets of 1,316 bytes.
pub(super) const PAGE_BYTES: usize = 16 * 1024;
/// Bytes in a small one: 32 packets of 100 bytes.
const SMALL_PAGE_BYTES: usize = 4 * 1024;
/// A payload of up to this many bytes opens a small page.
const SMALL_PAYLOAD: usize = 256;
/// Payload start positions within a page are multiples of this.
const PAYLOAD_ALIGN: usize = 64;

/// A payload's place: page number (24 bits, wrapping) and start / 64 (8 bits).
const OFF_BITS: u32 = 8;
const OFF_MASK: u32 = (1 << OFF_BITS) - 1;
const PAGE_NO_MASK: u32 = u32::MAX >> OFF_BITS;
const _: () = assert!(PAGE_BYTES / PAYLOAD_ALIGN == 1 << OFF_BITS);
const _: () = assert!(MAX_PAYLOAD_LEN <= SMALL_PAGE_BYTES);

/// Large pages (4 MiB), small pages (1 MiB) and blocks (384 KiB) a thread's
/// pool may always keep, of each. Above that it keeps at most half as many as its sessions have in use: streams that
/// run in step give back and take storage in step too, one piece per session.
const POOL_MIN: usize = 256;

type Block = [RcvSlot; BLOCK_SLOTS];
/// `PAGE_BYTES` or `SMALL_PAGE_BYTES`, and `PAGE_PAD` to start on a cache line.
type PageBuf = Box<[u8]>;
const PAGE_PAD: usize = PAYLOAD_ALIGN;

/// Storage no session of the thread is using, and how much they do use.
struct Shelf<T> {
    parked: Vec<T>,
    /// Taken and not yet given back. A session that moves to another thread
    /// takes its storage along, so this is an estimate there.
    in_use: usize,
}

impl<T> Shelf<T> {
    const fn new() -> Self {
        Self {
            parked: Vec::new(),
            in_use: 0,
        }
    }

    #[inline]
    fn take(&mut self) -> Option<T> {
        self.in_use += 1;
        self.parked.pop()
    }

    #[inline]
    fn give(&mut self, x: T) {
        self.in_use = self.in_use.saturating_sub(1);
        let max = POOL_MIN.max(self.in_use / 2);
        if self.parked.len() < max {
            if self.parked.capacity() == 0 {
                self.parked.reserve_exact(POOL_MIN);
            }
            self.parked.push(x);
        } else {
            // `x` goes, and one more while there are too many: the shelf
            // shrinks as the sessions that filled it close.
            self.parked.truncate(max.max(self.parked.len() - 1));
        }
    }
}

thread_local! {
    static PAGES: RefCell<Shelf<PageBuf>> = const { RefCell::new(Shelf::new()) };
    static SMALL_PAGES: RefCell<Shelf<PageBuf>> = const { RefCell::new(Shelf::new()) };
    static BLOCKS: RefCell<Shelf<Box<Block>>> = const { RefCell::new(Shelf::new()) };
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
    buf: PageBuf,
    /// Highest sequence stored in the page. Kept in `RcvStore::tail_max`
    /// while the page is the one being filled.
    max_seq: u32,
    /// Where in `buf` the first cache line starts. The allocator gives 16-byte
    /// alignment; payload copies and AES run fewest steps from a full line.
    pad: u32,
}

const _: () = assert!(std::mem::size_of::<Page>() == 24);

#[repr(C)]
pub(super) struct RcvStore {
    /// One entry per 64 slots of the ring; empty until the first use.
    blocks: Vec<Option<Box<Block>>>,
    /// Payload pages in order of arrival; the last one is being filled.
    pages: VecDeque<Page>,
    /// Bytes used in the last page, and its size (0 when there is none).
    tail_used: u32,
    tail_size: u32,
    /// Number of the last page.
    tail_no: u32,
    /// Highest sequence stored in the last page.
    tail_max: u32,
    /// `max_seq` of the first page, when that is not the last one.
    front_max: u32,
    /// Everything below this sequence is out of use (see `advance`).
    floor: u32,
    /// `blocks.len() - 1` once built.
    block_mask: u32,
    /// Pages and blocks this session keeps for itself (`prealloc`).
    own: Option<Box<Own>>,
}

const _: () = assert!(std::mem::size_of::<RcvStore>() == 96);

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
            blocks: Vec::new(),
            pages: VecDeque::new(),
            tail_used: 0,
            tail_size: 0,
            tail_no: PAGE_NO_MASK,
            tail_max: 0,
            front_max: 0,
            floor: 0,
            block_mask: 0,
            own: None,
        }
    }

    #[inline]
    pub fn is_init(&self) -> bool {
        !self.blocks.is_empty()
    }

    /// Builds the block table for a ring of `slots` (a power of two >= 64).
    #[cold]
    #[inline(never)]
    pub fn init(&mut self, slots: usize) {
        let n = (slots >> BLOCK_SHIFT).max(1);
        self.blocks = Vec::with_capacity(n);
        self.blocks.resize_with(n, || None);
        self.block_mask = n as u32 - 1;
        self.pages.reserve(4);
    }

    /// Takes storage for `packets` packets of up to `max_payload` bytes now
    /// and keeps that much for this session afterwards.
    pub fn prealloc(&mut self, packets: usize, max_payload: usize) {
        let page_bytes = page_bytes_for(max_payload);
        let per_page = page_bytes / max_payload.max(1).next_multiple_of(PAYLOAD_ALIGN);
        let packets = packets.min(self.blocks.len() << BLOCK_SHIFT);
        // One more of each: a window need not start on a boundary.
        let pages = packets.div_ceil(per_page) + 1;
        let blocks = (packets.div_ceil(BLOCK_SLOTS) + 1).min(self.blocks.len());
        let own = self.own.get_or_insert_default();
        if own.keep_pages == 0 {
            own.page_bytes = page_bytes;
        }
        own.keep_pages = own.keep_pages.max(pages);
        own.keep_blocks = own.keep_blocks.max(blocks);
        own.pages.reserve(own.keep_pages - own.pages.len());
        own.blocks.reserve(own.keep_blocks - own.blocks.len());
        while own.pages.len() + self.pages.len() < own.keep_pages {
            own.pages.push(new_page(own.page_bytes));
        }
        let used = self.blocks.iter().flatten().count();
        while own.blocks.len() + used < own.keep_blocks {
            own.blocks.push(new_block());
        }
        self.pages.reserve(own.keep_pages);
    }

    /// The block with the slot for `seq`.
    #[inline]
    fn block(&self, seq: u32) -> Option<&Block> {
        self.blocks
            .get(((seq >> BLOCK_SHIFT) & self.block_mask) as usize)?
            .as_deref()
    }

    /// The slot for `seq`, whatever it holds; `None` if its block is empty.
    #[inline]
    pub fn slot(&self, seq: u32) -> Option<&RcvSlot> {
        Some(&self.block(seq)?[seq as usize & (BLOCK_SLOTS - 1)])
    }

    /// Prefetches the slots of `next` and `head`, and where the next payload
    /// will go.
    #[inline]
    pub fn prefetch(&self, next: u32, head: u32) {
        for slot in [self.slot(next), self.slot(head)].into_iter().flatten() {
            prefetch(slot);
        }
        if let Some(last) = self.pages.back() {
            let at = last
                .buf
                .as_ptr()
                .wrapping_add(last.pad as usize + self.tail_used as usize);
            prefetch(at);
            prefetch(at.wrapping_add(64));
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
        let first_no = self.tail_no.wrapping_sub(self.pages.len() as u32 - 1);
        let page = &self.pages[(no.wrapping_sub(first_no) & PAGE_NO_MASK) as usize];
        &page.buf[page.pad as usize..]
    }

    /// The payload bytes of a stored packet's slot.
    #[inline]
    pub fn payload(&self, s: &RcvSlot) -> &[u8] {
        let at = s.payload_at();
        let off = (at & OFF_MASK) as usize * PAYLOAD_ALIGN;
        &self.page(at >> OFF_BITS)[off..off + s.payload_len()]
    }

    /// Room for a payload of `len` bytes, not yet belonging to a packet:
    /// `store_reserved` keeps it, anything else abandons it.
    #[inline]
    pub fn reserve(&mut self, len: usize) -> &mut [u8] {
        if self.tail_used as usize + len.max(1) > self.tail_size as usize {
            self.open_page(len);
        }
        let last = self.pages.len() - 1;
        let page = &mut self.pages[last];
        let off = page.pad as usize + self.tail_used as usize;
        &mut page.buf[off..off + len]
    }

    /// Stores packet `seq`, whose `meta.payload_len` payload bytes were
    /// written to the slice `reserve` returned last.
    #[inline]
    pub fn store_reserved(
        &mut self,
        seq: u32,
        meta: SourceMeta,
        fec_recovered: bool,
        retransmitted: bool,
    ) {
        let off = self.tail_used;
        if off == 0 || seq_lt(self.tail_max, seq) {
            self.tail_max = seq;
        }
        let at = (self.tail_no << OFF_BITS) | (off / PAYLOAD_ALIGN as u32);
        // An empty payload takes a step too: the packet at the start of a page
        // is then always the first one in it, which `tail_max` relies on.
        let step = u32::from(meta.payload_len.max(1)) + (PAYLOAD_ALIGN as u32 - 1);
        self.tail_used = off + (step & !(PAYLOAD_ALIGN as u32 - 1));
        let i = ((seq >> BLOCK_SHIFT) & self.block_mask) as usize;
        let block = match &mut self.blocks[i] {
            Some(block) => block,
            none => none.insert(Self::take_block(&mut self.own)),
        };
        block[seq as usize & (BLOCK_SLOTS - 1)].store(seq, meta, at, fec_recovered, retransmitted);
    }

    /// Stores packet `seq` with a copy of `payload` (`meta.payload_len` bytes).
    #[inline]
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
        if self.pages.len() > 1 && seq_lt(self.front_max, floor) {
            self.release_pages();
        }
    }

    #[cold]
    #[inline(never)]
    fn release_blocks(&mut self, old: u32, highest: u32) {
        let ring = (self.blocks.len() << BLOCK_SHIFT) as u32;
        let end = self.floor & !(BLOCK_SLOTS as u32 - 1);
        let mut at = old & !(BLOCK_SLOTS as u32 - 1);
        if end.wrapping_sub(at) > ring {
            at = end.wrapping_sub(ring);
        }
        while at != end {
            let i = ((at >> BLOCK_SHIFT) & self.block_mask) as usize;
            if seq_lt(highest, at.wrapping_add(ring)) {
                if let Some(block) = self.blocks[i].take() {
                    give_block(&mut self.own, block);
                }
            } else if let Some(block) = &mut self.blocks[i] {
                // The window spans the whole ring: the block already holds
                // packets of the next lap, so only its old slots are emptied.
                for s in block.iter_mut() {
                    if seq_lt(s.seq(), self.floor) {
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
        while self.pages.len() > 1 && seq_lt(self.front_max, self.floor) {
            if let Some(page) = self.pages.pop_front() {
                give_page(&mut self.own, page.buf);
            }
            if let Some(front) = self.pages.front() {
                self.front_max = front.max_seq;
            }
        }
    }

    /// Makes the page being filled one with room for any payload, sized for
    /// packets like the one of `len` bytes that needs it.
    #[cold]
    #[inline(never)]
    fn open_page(&mut self, len: usize) {
        let n = self.pages.len();
        if let Some(last) = self.pages.back_mut() {
            if seq_lt(self.tail_max, self.floor) {
                // Nothing in it is in use any more: fill it again.
                self.tail_used = 0;
                return;
            }
            last.max_seq = self.tail_max;
            if n == 1 {
                self.front_max = self.tail_max;
            }
        }
        let buf = self
            .own
            .as_mut()
            .and_then(|own| own.pages.pop())
            .unwrap_or_else(|| {
                let bytes = page_bytes_for(len);
                shelf_for(bytes)
                    .try_with(|p| p.borrow_mut().take())
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| new_page(bytes))
            });
        self.tail_size = (buf.len() - PAGE_PAD) as u32;
        let pad = buf.as_ptr().align_offset(PAGE_PAD).min(PAGE_PAD) as u32;
        self.pages.push_back(Page {
            buf,
            max_seq: 0,
            pad,
        });
        self.tail_no = self.tail_no.wrapping_add(1) & PAGE_NO_MASK;
        self.tail_used = 0;
    }

    #[cold]
    #[inline(never)]
    fn take_block(own: &mut Option<Box<Own>>) -> Box<Block> {
        let block = own
            .as_mut()
            .and_then(|own| own.blocks.pop())
            .or_else(|| BLOCKS.try_with(|p| p.borrow_mut().take()).ok().flatten());
        match block {
            Some(mut block) => {
                *block = [EMPTY_SLOT; BLOCK_SLOTS];
                block
            }
            None => new_block(),
        }
    }

    /// Drops every stored packet and gives all blocks and pages back; the
    /// next window starts at `floor`.
    #[cold]
    #[inline(never)]
    pub fn reset(&mut self, floor: u32) {
        for block in &mut self.blocks {
            if let Some(block) = block.take() {
                give_block(&mut self.own, block);
            }
        }
        while let Some(page) = self.pages.pop_front() {
            give_page(&mut self.own, page.buf);
        }
        (self.tail_used, self.tail_size) = (0, 0);
        self.floor = floor;
    }

    /// `(blocks, pages)` in use.
    #[cfg(test)]
    pub fn in_use(&self) -> (usize, usize) {
        (self.blocks.iter().flatten().count(), self.pages.len())
    }

    /// `(blocks, pages)` kept for this session and not in use.
    #[cfg(test)]
    pub fn parked(&self) -> (usize, usize) {
        self.own
            .as_ref()
            .map_or((0, 0), |own| (own.blocks.len(), own.pages.len()))
    }
}

/// Gives a block back: to the session while it keeps some, else the pool.
#[inline]
fn give_block(own: &mut Option<Box<Own>>, block: Box<Block>) {
    match own {
        Some(own) if own.blocks.len() < own.keep_blocks => own.blocks.push(block),
        // During thread exit the pool may be gone: then the block is freed.
        _ => {
            let _ = BLOCKS.try_with(|p| p.borrow_mut().give(block));
        }
    }
}

#[inline]
fn give_page(own: &mut Option<Box<Own>>, page: PageBuf) {
    match own {
        Some(own)
            if own.pages.len() < own.keep_pages && own.page_bytes + PAGE_PAD == page.len() =>
        {
            own.pages.push(page);
        }
        _ => {
            let _ = shelf_for(page.len() - PAGE_PAD).try_with(|p| p.borrow_mut().give(page));
        }
    }
}

/// The size of page that a payload of `len` bytes opens.
#[inline]
fn page_bytes_for(len: usize) -> usize {
    if len <= SMALL_PAYLOAD {
        SMALL_PAGE_BYTES
    } else {
        PAGE_BYTES
    }
}

#[inline]
fn shelf_for(page_bytes: usize) -> &'static std::thread::LocalKey<RefCell<Shelf<PageBuf>>> {
    if page_bytes == SMALL_PAGE_BYTES {
        &SMALL_PAGES
    } else {
        &PAGES
    }
}

impl Drop for RcvStore {
    /// A closed session's storage serves the thread's next one.
    fn drop(&mut self) {
        self.own = None;
        self.reset(0);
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

    #[test]
    fn allocates_nothing_until_used() {
        let mut s = RcvStore::new();
        assert!(!s.is_init() && !s.present(0) && s.slot(5).is_none());
        s.advance(1_000, 0);
        s.init(1_024);
        assert!(s.is_init());
        assert_eq!(
            (s.blocks.len(), s.in_use(), s.parked()),
            (16, (0, 0), (0, 0))
        );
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
    fn storage_follows_the_window_and_serves_the_next_session() {
        // A thread of its own: the pool is per thread.
        std::thread::spawn(|| {
            let pooled = || {
                (
                    BLOCKS.with(|p| p.borrow().parked.len()),
                    PAGES.with(|p| p.borrow().parked.len()),
                )
            };
            let mut s = RcvStore::new();
            s.init(16_384);
            for seq in 0..20_000u32 {
                s.store(seq, meta(1_316, seq), &body(seq, 1_316), false, false);
                s.advance(seq.wrapping_sub(150), seq);
                let (blocks, pages) = s.in_use();
                assert!(blocks <= 4 && pages <= 151 / 12 + 2, "{blocks} {pages}");
            }
            // Everything the window ever needed, and no more, was allocated.
            let (used, free) = (s.in_use(), pooled());
            assert!(
                used.0 + free.0 <= 5 && used.1 + free.1 <= 15,
                "{used:?} {free:?}"
            );
            drop(s);
            assert_eq!(pooled(), (used.0 + free.0, used.1 + free.1));
            let mut t = RcvStore::new();
            t.init(64);
            t.store(9, meta(900, 9), &body(9, 900), false, false);
            assert_eq!(pooled(), (used.0 + free.0 - 1, used.1 + free.1 - 1));
            // A recycled block shows nothing of its last user.
            assert!((0..64).all(|q| q == 9 || t.slot(q) == Some(&EMPTY_SLOT)));
            // Small packets take and give back small pages of their own pool.
            let small = || SMALL_PAGES.with(|p| p.borrow().parked.len());
            let mut a = RcvStore::new();
            a.init(1_024);
            for seq in 0..3_000u32 {
                a.store(seq, meta(100, seq), &body(seq, 100), false, false);
                a.advance(seq.wrapping_sub(150), seq);
                assert!(a.in_use().1 <= 151 / 32 + 2 && a.in_use().1 + small() <= 7);
            }
            assert_eq!(pooled().1, used.1 + free.1 - 1);
            let n = a.in_use().1 + small();
            drop(a);
            assert_eq!(small(), n);
            // Preallocated storage stays with its session.
            let mut own = RcvStore::new();
            own.init(1_024);
            own.prealloc(100, 1_316);
            assert_eq!(own.parked(), (3, 10));
            let before = pooled();
            for seq in 0..5_000u32 {
                own.store(seq, meta(1_316, seq), &body(seq, 1_316), false, false);
                own.advance(seq.wrapping_sub(80), seq);
            }
            assert_eq!(pooled(), before);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn the_pool_is_bounded_and_shrinks_as_sessions_close() {
        std::thread::spawn(|| {
            let parked = || {
                (
                    BLOCKS.with(|p| p.borrow().parked.len()),
                    PAGES.with(|p| p.borrow().parked.len()),
                )
            };
            // 40 sessions with 24 pages each give 11 back in step: half as
            // many as they still use are kept for them.
            let mut all: Vec<RcvStore> = (0..40)
                .map(|_| {
                    let mut s = RcvStore::new();
                    s.init(1_024);
                    for seq in 0..264u32 {
                        s.store(seq, meta(1_400, seq), &[7; 1_400], false, false);
                    }
                    s
                })
                .collect();
            for s in &mut all {
                s.advance(121, 263);
            }
            assert_eq!(parked(), (40, 40 * 13 / 2));
            // They close: what stays parked falls to the floor.
            drop(all);
            assert!(
                parked().0 <= POOL_MIN && parked().1 <= POOL_MIN + 40,
                "{:?}",
                parked()
            );

            let mut s = RcvStore::new();
            s.init(65_536);
            for seq in 0..65_536u32 {
                s.store(seq, meta(1_400, seq), &[7; 1_400], false, false);
            }
            assert_eq!(s.in_use().0, 1_024);
            s.reset(70_000);
            assert_eq!(s.in_use(), (0, 0));
            assert!(!s.present(65_535));
            assert_eq!(parked(), (POOL_MIN, POOL_MIN));
        })
        .join()
        .unwrap();
    }

    /// The store against a map of what a full ring of slots would hold, over
    /// random reordering, loss, window lengths up to the whole ring, sizes,
    /// restarts and sequence wrap.
    #[test]
    fn equals_a_full_ring() {
        for case in 0..60u64 {
            let mut r = Rng(case.wrapping_mul(0xA24B_AED4_963E_E407));
            let ring = 64u32 << r.below(5);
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
            let reach = 1 + r.below(u64::from(ring)) as u32;
            for step in 0..6_000u32 {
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
                if step % 16 == 0 {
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
                }
            }
        }
    }
}
