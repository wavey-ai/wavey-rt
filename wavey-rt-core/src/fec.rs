//! Systematic Sliding-Window Convolutional RLNC over `GF(2^8)`.
//!
//! - **Zero block-buffering latency**: source packets leave immediately;
//!   repair symbols are interleaved continuously over a sliding window of up
//!   to [`MAX_WINDOW`] source packets.
//! - **Exact variable-length + metadata recovery**: every source packet's
//!   coding vector begins with a 15-byte [`META_PREFIX_LEN`] header encoding
//!   `(payload_len, frame_id, frag_idx, frag_count, timestamp_us, flags)` so
//!   even short tail fragments or packets whose siblings were all lost are
//!   recovered with exact length and frame coordinates.
//! - **O(1) common-case decode**: windows with 0 missing packets are dropped
//!   immediately with zero GF operations; windows with 1 missing packet
//!   recover in a single pass with zero matrix state; burst holes of `k >= 2`
//!   packets solve via on-the-fly banded Gaussian elimination whenever either a
//!   repair OR a late/ARQ source packet arrives.
//! - **Complete**: a packet is delivered by the very repair or source that
//!   makes it solvable (`tests/fec_rank_oracle.rs` compares every step with an
//!   exact rank), as long as at most `MAX_PIVOTS` (512) equations are pending.
//! - **Bounded**: no pending equation ever covers more than [`MAX_WINDOW`]
//!   consecutive packets, whatever repairs a peer sends (see `FecDecoder`).

use crate::gf256;
use std::mem::MaybeUninit;

/// Maximum sliding window width (consecutive source packets per repair).
pub const MAX_WINDOW: usize = 256;
/// Coded metadata prefix length prepended inside every GF(256) coding vector:
/// `payload_len (2) + frame_id (4) + frag_idx (2) + frag_count (2) +
/// timestamp_us (4) + flags (1)`.
pub const META_PREFIX_LEN: usize = 15;
/// Maximum payload bytes of a single media fragment.
pub const MAX_PAYLOAD_LEN: usize = 1456;
/// Maximum coded symbol length (`META_PREFIX_LEN + MAX_PAYLOAD_LEN`).
pub const MAX_SYMBOL_LEN: usize = META_PREFIX_LEN + MAX_PAYLOAD_LEN;
/// Maximum pending equations kept in the decoder. Caps worst-case work (a
/// repair uses each of them twice at most) and memory (0.9 MB when full).
///
/// When more is lost than the repairs make up for, equations wait for the
/// resends, about a round trip: at 25% loss, 20% repairs, 80 Mbit/s and an RTT
/// of 250 ms there are some 350 of them.
const MAX_PIVOTS: usize = 512;
/// Spare equations [`FecDecoder::warm_up`] allocates ahead of the first burst.
/// Larger bursts grow the pool on demand and keep what they grew.
const WARM_EQUATIONS: usize = 2;
/// Initial capacity of the decoder's small scratch vectors.
const SCRATCH_CAP: usize = 32;

/// Metadata recovered alongside a source packet's payload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceMeta {
    pub payload_len: u16,
    pub frame_id: u32,
    pub frag_idx: u16,
    pub frag_count: u16,
    pub timestamp_us: u32,
    pub flags: u8,
}

impl SourceMeta {
    #[inline]
    pub fn encode_prefix(&self, out: &mut [u8; META_PREFIX_LEN]) {
        out[0..2].copy_from_slice(&self.payload_len.to_be_bytes());
        out[2..6].copy_from_slice(&self.frame_id.to_be_bytes());
        out[6..8].copy_from_slice(&self.frag_idx.to_be_bytes());
        out[8..10].copy_from_slice(&self.frag_count.to_be_bytes());
        out[10..14].copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[14] = self.flags;
    }

    /// [`encode_prefix`](Self::encode_prefix) plus one zero pad byte, built
    /// as two big-endian words so it reaches a vector register without a
    /// byte-wise round trip through the stack.
    #[inline]
    pub fn encode_prefix_16(&self) -> [u8; 16] {
        let hi = ((self.payload_len as u64) << 48)
            | ((self.frame_id as u64) << 16)
            | self.frag_idx as u64;
        let lo = ((self.frag_count as u64) << 48)
            | ((self.timestamp_us as u64) << 16)
            | ((self.flags as u64) << 8);
        let mut out = [0u8; 16];
        out[..8].copy_from_slice(&hi.to_be_bytes());
        out[8..].copy_from_slice(&lo.to_be_bytes());
        out
    }

    #[inline]
    pub fn decode_prefix(buf: &[u8]) -> Option<Self> {
        if buf.len() < META_PREFIX_LEN {
            return None;
        }
        Some(Self {
            payload_len: u16::from_be_bytes([buf[0], buf[1]]),
            frame_id: u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]),
            frag_idx: u16::from_be_bytes([buf[6], buf[7]]),
            frag_count: u16::from_be_bytes([buf[8], buf[9]]),
            timestamp_us: u32::from_be_bytes([buf[10], buf[11], buf[12], buf[13]]),
            flags: buf[14],
        })
    }
}

/// Deterministic non-zero `GF(2^8)` coefficient for `(seed, index)`.
///
/// Uses a fast 32-bit mix mapped to `1..=255` (never zero, so every packet
/// in the sliding window participates in every repair covering it).
#[inline]
pub fn coeff_for(seed: u16, idx: u16) -> u8 {
    let mut x = ((seed as u32) << 16) | (idx as u32);
    x = x.wrapping_add(0x9E37_79B9);
    x = (x ^ (x >> 16)).wrapping_mul(0x85EB_CA6B);
    x = (x ^ (x >> 13)).wrapping_mul(0xC2B2_AE35);
    x ^= x >> 16;
    // Map uniformly to 1..=255.
    ((x % 255) as u8) + 1
}

/// Wrapping sequence comparison (`a` strictly before `b` in 32-bit space).
#[inline]
pub fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// Views the initialised prefix of a `MaybeUninit` array as plain values.
///
/// # Safety
/// Every element of `s` must have been written.
#[inline(always)]
unsafe fn assume_init<T>(s: &[MaybeUninit<T>]) -> &[T] {
    // SAFETY: `MaybeUninit<T>` has the layout of `T`; the caller guarantees
    // initialisation.
    &*(s as *const [MaybeUninit<T>] as *const [T])
}

/// Encodes one sliding-window RLNC repair symbol covering `win_base..win_base+win_len`
/// directly into `out` without allocating. Returns the exact written symbol
/// length (`META_PREFIX_LEN + max_payload_len`), or `None` if any source is missing
/// in the window or `out` is too small.
pub fn encode_repair<'a, F>(
    win_base: u32,
    win_len: u16,
    seed: u16,
    mut get_src: F,
    out: &mut [u8],
) -> Option<usize>
where
    F: FnMut(u32) -> Option<(SourceMeta, &'a [u8])>,
{
    let w = win_len as usize;
    if !(1..=MAX_WINDOW).contains(&w) {
        return None;
    }
    // Single pass: collect all source references and validate window bounds.
    let mut metas = [const { MaybeUninit::<SourceMeta>::uninit() }; MAX_WINDOW];
    let mut pays = [const { MaybeUninit::<&'a [u8]>::uninit() }; MAX_WINDOW];
    let mut coeffs = [const { MaybeUninit::<u8>::uninit() }; MAX_WINDOW];
    let mut max_pay = 0usize;
    for i in 0..w {
        let (meta, pay) = get_src(win_base.wrapping_add(i as u32))?;
        let plen = meta.payload_len as usize;
        if plen > MAX_PAYLOAD_LEN || plen > pay.len() {
            return None;
        }
        max_pay = max_pay.max(plen);
        metas[i].write(meta);
        pays[i].write(&pay[..plen]);
        coeffs[i].write(coeff_for(seed, i as u16));
    }
    let sym_len = META_PREFIX_LEN + max_pay;
    if out.len() < sym_len {
        return None;
    }
    // SAFETY: the loop above wrote the first `w` elements of all three arrays.
    let (metas, pays, coeffs) = unsafe {
        (
            assume_init(&metas[..w]),
            assume_init(&pays[..w]),
            assume_init(&coeffs[..w]),
        )
    };
    let (pref_out, pay_out) = out[..sym_len].split_at_mut(META_PREFIX_LEN);

    // One kernel dispatch for the metadata prefixes and one for the payloads.
    let mut pref_acc = [0u8; 16];
    gf256::mul_add_16_sum(
        &mut pref_acc,
        coeffs
            .iter()
            .zip(metas)
            .map(|(&c, m)| (c, m.encode_prefix_16())),
    );
    pref_out.copy_from_slice(&pref_acc[..META_PREFIX_LEN]);
    // The longest source spans all of `pay_out`, so this writes every byte;
    // shorter fragments count as zero-padded.
    gf256::mul_sum_copy(pay_out, pays, coeffs);
    Some(sym_len)
}

/// One pending equation: the sum of `coeffs[i]` times packet `start + i` is
/// `data`.
///
/// Packets are named by their unwrapped sequence number, whose low 32 bits are
/// the sequence number itself. The first and the last coefficient are never
/// zero, those between may be; in the table there are two at least, and the
/// first is 1.
#[derive(Clone, Debug)]
struct Equation {
    start: u64,
    coeffs: Vec<u8>,
    data: Vec<u8>,
}

/// `dst[i] ^= src[i] * factor` for coefficients: a burst has a handful, too
/// few for a kernel call to pay.
#[inline]
fn add_coeffs(dst: &mut [u8], src: &[u8], factor: u8) {
    if src.len() <= 16 {
        for (d, &s) in dst.iter_mut().zip(src) {
            *d ^= gf256::mul(s, factor);
        }
    } else {
        gf256::mul_add(dst, src, factor);
    }
}

impl Equation {
    fn new() -> Self {
        Self {
            start: 0,
            // Never more than a window, so this never grows.
            coeffs: Vec::with_capacity(MAX_WINDOW),
            data: Vec::with_capacity(MAX_SYMBOL_LEN),
        }
    }

    fn clear(&mut self) {
        self.coeffs.clear();
        self.data.clear();
    }

    /// The last packet it covers.
    #[inline]
    fn end(&self) -> u64 {
        self.start + self.coeffs.len() as u64 - 1
    }

    /// Whether it starts so far before `key` that it cannot reach it.
    #[inline]
    fn out_of_reach(&self, key: u64) -> bool {
        self.start + (MAX_WINDOW as u64) <= key
    }

    /// Drops leading zero coefficients (all of them if there is no other).
    #[inline]
    fn trim_start(&mut self) {
        let zeros = self.coeffs.iter().take_while(|&&c| c == 0).count();
        self.coeffs.drain(..zeros);
        self.start += zeros as u64;
    }

    /// Drops trailing zero coefficients.
    #[inline]
    fn trim_end(&mut self) {
        let zeros = self.coeffs.iter().rev().take_while(|&&c| c == 0).count();
        self.coeffs.truncate(self.coeffs.len() - zeros);
    }

    /// Clears the first packet with `other`, which starts with the same one.
    /// Changes the coefficients only and returns the factor for the caller to
    /// apply to the data. May leave nothing.
    #[inline]
    fn clear_start(&mut self, other: &Equation) -> u8 {
        let factor = self.coeffs[0]; // `other` is in the table: it has a 1.
        if self.coeffs.len() < other.coeffs.len() {
            self.coeffs.resize(other.coeffs.len(), 0);
        }
        add_coeffs(&mut self.coeffs, &other.coeffs, factor);
        self.trim_start();
        self.trim_end();
        factor
    }

    /// Clears the last packet with `other`, which ends with the same one and
    /// starts later.
    #[inline]
    fn clear_end(&mut self, other: &Equation) {
        let (own, last) = (
            self.coeffs[self.coeffs.len() - 1],
            other.coeffs[other.coeffs.len() - 1],
        );
        let factor = gf256::mul(own, gf256::inv(last));
        let offset = (other.start - self.start) as usize;
        add_coeffs(&mut self.coeffs[offset..], &other.coeffs, factor);
        self.trim_end();
        self.add_data(&other.data, factor);
    }

    /// `data += factor * other`.
    #[inline]
    fn add_data(&mut self, other: &[u8], factor: u8) {
        if self.data.len() < other.len() {
            self.data.resize(other.len(), 0);
        }
        gf256::mul_add(&mut self.data, other, factor);
    }

    /// Subtracts a packet that has become known, `coeff` being the
    /// coefficient it had here.
    fn subtract_source(&mut self, meta: &SourceMeta, payload: &[u8], coeff: u8) {
        let mut prefix = [0u8; META_PREFIX_LEN];
        meta.encode_prefix(&mut prefix);
        let payload = &payload[..(meta.payload_len as usize).min(payload.len())];
        let len = META_PREFIX_LEN + payload.len();
        if self.data.len() < len {
            self.data.resize(len, 0);
        }
        let (pref, pay) = self.data.split_at_mut(META_PREFIX_LEN);
        gf256::mul_add(pref, &prefix, coeff);
        gf256::mul_add(&mut pay[..payload.len()], payload, coeff);
    }

    /// The packet an equation with the single coefficient 1 holds, or `None`
    /// if its bytes cannot be one (a corrupt repair went into it).
    #[inline]
    fn solved(&self) -> Option<(SourceMeta, &[u8])> {
        let meta = SourceMeta::decode_prefix(&self.data)?;
        let plen = meta.payload_len as usize;
        if meta.frag_idx >= meta.frag_count || plen > MAX_PAYLOAD_LEN {
            return None;
        }
        let payload = self.data.get(META_PREFIX_LEN..META_PREFIX_LEN + plen)?;
        Some((meta, payload))
    }
}

/// On-the-fly sliding-window RLNC decoder with zero-alloc buffer recycling.
///
/// # The pending table
///
/// No two pending equations start with the same packet, and no two end with
/// the same one. So in any sum of them the earliest start and the latest end
/// stay: nothing else has that packet to cancel it with. Everything the
/// decoder relies on follows from that:
///
/// - An equation about a single packet can only be one of the rows itself, not
///   a sum of several. A packet is solvable exactly when a row holds nothing
///   else, and looking at the rows an event changed finds all it solved.
/// - Making a start or an end unique only ever moves a row's start forward or
///   its end back. No row outgrows the window of the repair it came from.
/// - What rows say about packets from some point on is said by the rows that
///   start there or later, so expiring the packets before it is dropping the
///   rows that start with one of them.
pub struct FecDecoder {
    /// The pending equations in ascending order of `start`.
    rows: Vec<Equation>,
    /// Reusable spare equations to avoid per-burst heap allocation.
    spare: Vec<Equation>,
    /// Reusable missing list for `on_repair`.
    missing_scratch: Vec<(u32, u8)>,
    /// Reusable buffer for single-missing fast path.
    fast_buf: Vec<u8>,
    /// Reusable buffer that takes the data of a new row.
    sum_buf: Vec<u8>,
    /// Reusable list of the rows an event has solved (by `start`).
    solved: Vec<u64>,
    /// No pending equation covers a packet after this one (enables O(1) skip
    /// in `on_source_received` when new packets are ahead).
    max_end: u64,
    /// First missing packet of the repair window furthest ahead. No proactive
    /// repair to come covers the packets before it.
    front: u64,
    /// Reference base for monotonic 64-bit sequence unwrapping.
    unwrap_base_seq: u32,
    unwrap_base_u64: u64,
    unwrap_init: bool,
    /// Row operations done: see [`work`](Self::work).
    work: u64,
    /// Statistics.
    pub recovered_fast: u64,
    pub recovered_matrix: u64,
    pub redundant_repairs: u64,
}

impl Default for FecDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FecDecoder {
    /// More than [`heap_bytes`](Self::heap_bytes) can be.
    pub(crate) const MAX_HEAP: usize = 2 * MAX_PIVOTS * (MAX_WINDOW + MAX_SYMBOL_LEN);

    /// Creates an empty decoder. Allocates nothing: every buffer is created
    /// the first time the path that needs it runs (or by [`warm_up`](Self::warm_up)),
    /// so send-only sessions and receivers on clean links never pay for
    /// decoder state.
    ///
    /// Also resolves the GF(256) kernel level ([`gf256::level`]) if nothing
    /// in the process has yet. That one-time detection and self-test would
    /// otherwise run inside the first repair a sender encodes or the first
    /// loss a receiver recovers; every session builds a decoder, so it runs
    /// when the first session is created instead. Afterwards this is one
    /// atomic load.
    pub fn new() -> Self {
        let _ = gf256::level();
        Self {
            rows: Vec::new(),
            spare: Vec::new(),
            missing_scratch: Vec::new(),
            fast_buf: Vec::new(),
            sum_buf: Vec::new(),
            solved: Vec::new(),
            max_end: 0,
            front: 0,
            unwrap_base_seq: 0,
            unwrap_base_u64: 0,
            unwrap_init: false,
            work: 0,
            recovered_fast: 0,
            recovered_matrix: 0,
            redundant_repairs: 0,
        }
    }

    /// Pre-warms the buffers of the common recovery paths so they allocate
    /// nothing on the hot path: the single-loss buffer, the scratch buffers
    /// and [`WARM_EQUATIONS`] spare equations (under 8 KiB in all, where this
    /// used to pin 16 equations, about 30 KiB, per session). Deeper bursts
    /// allocate their extra equations once and recycle them afterwards.
    ///
    /// Only worth calling for a session that receives media.
    pub fn warm_up(&mut self) {
        // `new` allocates nothing (a send-only session never decodes), so the
        // scratch capacities it used to reserve are created here.
        if self.missing_scratch.capacity() < 32 {
            self.missing_scratch.reserve(32);
        }
        if self.fast_buf.capacity() < MAX_SYMBOL_LEN {
            self.fast_buf.reserve(MAX_SYMBOL_LEN);
        }
        self.reserve_burst_scratch();
        if self.missing_scratch.capacity() == 0 {
            self.missing_scratch.reserve(SCRATCH_CAP);
        }
        while self.spare.len() < WARM_EQUATIONS {
            self.spare.push(Equation::new());
        }
    }

    /// Gives the burst-path scratch buffers their working capacity in one
    /// step (instead of letting each grow by doubling during the first burst).
    #[inline]
    fn reserve_burst_scratch(&mut self) {
        if self.rows.capacity() == 0 {
            self.rows.reserve(SCRATCH_CAP / 2);
            self.solved.reserve(SCRATCH_CAP / 2);
            self.sum_buf.reserve(MAX_SYMBOL_LEN);
        }
    }

    /// Heap bytes currently reserved by the decoder's reusable buffers
    /// (spare and pending equations, scratch vectors, single-loss buffer).
    pub fn heap_bytes(&self) -> usize {
        let eq = |e: &Equation| e.coeffs.capacity() + e.data.capacity();
        let slot = std::mem::size_of::<Equation>();
        self.spare.iter().chain(&self.rows).map(eq).sum::<usize>()
            + (self.spare.capacity() + self.rows.capacity()) * slot
            + self.missing_scratch.capacity() * std::mem::size_of::<(u32, u8)>()
            + self.solved.capacity() * std::mem::size_of::<u64>()
            + self.fast_buf.capacity()
            + self.sum_buf.capacity()
    }

    /// The row operations it has done: how often a packet or an equation was
    /// added to an equation, which is at most [`MAX_WINDOW`] coefficients and
    /// [`MAX_SYMBOL_LEN`] bytes of data. The packets of a repair's own window
    /// take less, eight count as one: those that are here are added all in one
    /// pass, the others are listed. So do rows that are only looked at.
    #[inline]
    pub(crate) fn work(&self) -> u64 {
        self.work
    }

    /// Active pivot equation count.
    #[inline]
    pub fn active_pivots(&self) -> usize {
        self.rows.len()
    }

    /// Clears all pending equations and recycles their buffers.
    pub fn clear(&mut self) {
        self.drop_first(self.rows.len());
        self.unwrap_init = false;
    }

    /// Gives up the first `n` rows.
    fn drop_first(&mut self, n: usize) {
        for eq in self.rows.drain(..n) {
            recycle(&mut self.spare, eq);
        }
        self.forget_if_empty();
    }

    /// Resets what only pending rows give a meaning to.
    #[inline]
    fn forget_if_empty(&mut self) {
        if self.rows.is_empty() {
            self.max_end = 0;
            self.front = 0;
        }
    }

    /// Extends `seq` to 64 bits so that comparison ignores wrap-around. The
    /// low 32 bits stay `seq`.
    #[inline]
    fn unwrap_seq(&mut self, seq: u32) -> u64 {
        if !self.unwrap_init {
            self.unwrap_base_seq = seq;
            self.unwrap_base_u64 = 1u64 << 32 | u64::from(seq);
            self.unwrap_init = true;
            return self.unwrap_base_u64;
        }
        let delta = seq.wrapping_sub(self.unwrap_base_seq) as i32 as i64;
        let out = (self.unwrap_base_u64 as i64 + delta) as u64;
        if delta > 65_536 {
            self.unwrap_base_seq = seq;
            self.unwrap_base_u64 = out;
        }
        out
    }

    fn take_eq(&mut self) -> Equation {
        if let Some(mut eq) = self.spare.pop() {
            eq.clear();
            eq
        } else {
            Equation::new()
        }
    }

    /// Evicts any pending equations whose first packet is older than
    /// `min_seq` (those holes have expired past the TSBPD playout deadline).
    pub fn evict_before(&mut self, min_seq: u32) {
        if self.rows.is_empty() {
            return;
        }
        let min_key = self.unwrap_seq(min_seq);
        if self.rows[0].start < min_key {
            self.drop_first(self.rows.partition_point(|row| row.start < min_key));
        }
    }

    /// Whether a pending equation may contain packet `seq`: false if there is
    /// none or it is newer than all they are about.
    #[inline]
    pub(crate) fn may_contain(&mut self, seq: u32) -> bool {
        !self.rows.is_empty() && self.unwrap_seq(seq) <= self.max_end
    }

    /// Substitutes a newly arrived source packet (original or ARQ) into the
    /// pending equations and calls `on_recovered(seq, meta, payload)` for each
    /// packet that solves.
    pub fn on_source_received<F>(
        &mut self,
        seq: u32,
        meta: SourceMeta,
        payload: &[u8],
        mut on_recovered: F,
    ) -> usize
    where
        F: FnMut(u32, SourceMeta, &[u8]),
    {
        if self.rows.is_empty() {
            return 0;
        }
        let key = self.unwrap_seq(seq);
        if key > self.max_end {
            return 0;
        }
        // At most one row starts with this packet and at most one ends with
        // it. Taking it out of the others leaves them as they are.
        let (mut started, mut ended) = (None, None);
        let mut at = self.rows.partition_point(|row| row.start <= key);
        let mut looked_at = 0;
        while at > 0 && !self.rows[at - 1].out_of_reach(key) {
            at -= 1;
            looked_at += 1;
            let row = &mut self.rows[at];
            let i = (key - row.start) as usize;
            let coeff = row.coeffs.get(i).copied().unwrap_or(0);
            if coeff == 0 {
                continue;
            }
            row.coeffs[i] = 0;
            row.subtract_source(&meta, payload, coeff);
            self.work += 1;
            if i == 0 {
                started = Some(at);
            } else if i + 1 == row.coeffs.len() {
                row.trim_end();
                ended = Some(at);
            }
        }
        self.work += looked_at / 8;
        // What is left of the row that started with it is a new equation.
        // (It comes after the row that ended with it.)
        let oldest_first = started.is_none();
        let rest = started.map(|at| self.rows.remove(at));
        if let Some(at) = ended {
            self.settle(at);
        }
        if let Some(mut eq) = rest {
            eq.trim_start();
            self.insert(eq);
        }
        self.deliver_solved(oldest_first, &mut on_recovered)
    }

    /// Processes an incoming `CodedRepair` symbol covering
    /// `win_base..win_base+win_len`.
    ///
    /// - `get_src(seq)` returns `Some((meta, payload))` for packets already in
    ///   the receiver buffer, or `None` for still-missing packets.
    /// - `is_expired(seq)` returns `true` for packets older than the receive
    ///   window (already delivered or dropped).
    /// - `on_recovered(seq, meta, payload)` is invoked for every packet
    ///   recovered (1 in the fast path, or up to `k` on a burst cascade).
    #[allow(clippy::too_many_arguments)]
    pub fn on_repair<'a, G, E, R>(
        &mut self,
        win_base: u32,
        win_len: u16,
        seed: u16,
        symbol: &[u8],
        mut get_src: G,
        mut is_expired: E,
        on_recovered: R,
    ) -> usize
    where
        G: FnMut(u32) -> Option<(SourceMeta, &'a [u8])>,
        E: FnMut(u32) -> bool,
        R: FnMut(u32, SourceMeta, &[u8]),
    {
        let w = win_len as usize;
        if !(1..=MAX_WINDOW).contains(&w)
            || symbol.len() < META_PREFIX_LEN
            || symbol.len() > MAX_SYMBOL_LEN
        {
            return 0;
        }
        let max_sym_pay = symbol.len() - META_PREFIX_LEN;

        // Single pass: classify every packet in the window into present vs missing.
        self.missing_scratch.clear();
        let mut present =
            [const { MaybeUninit::<(u16, SourceMeta, &'a [u8])>::uninit() }; MAX_WINDOW];
        let mut present_len = 0usize;
        for i in 0..w {
            let seq = win_base.wrapping_add(i as u32);
            if let Some((m, p)) = get_src(seq) {
                let plen = m.payload_len as usize;
                if plen > p.len().min(max_sym_pay) {
                    return 0;
                }
                present[present_len].write((i as u16, m, &p[..plen]));
                present_len += 1;
                continue;
            }
            if is_expired(seq) {
                // An expired packet is unrecoverable and unknown; this linear
                // combination cannot be reduced cleanly.
                return 0;
            }
            if self.missing_scratch.capacity() == 0 {
                self.missing_scratch.reserve(SCRATCH_CAP);
            }
            self.missing_scratch.push((seq, coeff_for(seed, i as u16)));
        }

        // Fast path #1: 0 missing packets -> drop in O(1), zero GF ops!
        if self.missing_scratch.is_empty() {
            self.redundant_repairs += 1;
            return 0;
        }
        // SAFETY: the classification loop wrote `present[..present_len]`.
        let present = unsafe { assume_init(&present[..present_len]) };
        self.reduce_and_solve(seed, symbol, present, on_recovered)
    }

    /// Counts a repair whose whole window the caller found present, which
    /// [`on_repair`](Self::on_repair) would have found out packet by packet.
    #[inline]
    pub(crate) fn note_redundant_repair(&mut self) {
        self.redundant_repairs += 1;
    }

    /// Second half of [`on_repair`](Self::on_repair), for a repair that covers
    /// at least one missing packet: subtracts the present sources from the
    /// symbol and recovers (one missing) or stores the equation (several).
    ///
    /// Kept out of line so the classification pass, which is all that most
    /// repairs on a clean link ever run, stays small.
    ///
    /// `present` lists the window's present sources in window order (index in
    /// the window, metadata, payload); `self.missing_scratch` holds the
    /// missing ones.
    #[inline(never)]
    fn reduce_and_solve<'p, R>(
        &mut self,
        seed: u16,
        symbol: &'p [u8],
        present: &[(u16, SourceMeta, &'p [u8])],
        mut on_recovered: R,
    ) -> usize
    where
        R: FnMut(u32, SourceMeta, &[u8]),
    {
        let present_len = present.len();
        let max_sym_pay = symbol.len() - META_PREFIX_LEN;
        self.work += 1 + (present_len + self.missing_scratch.len()) as u64 / 8;

        // Derive each present source's coefficient once (never on the
        // redundant-repair exit) and lay payloads and coefficients out as the
        // two parallel lists the window kernels take. Slot 0 of both is kept
        // for the repair symbol itself, so the single-loss path can hand
        // `symbol + present sources` to one write-only kernel pass.
        let mut coeffs = [const { MaybeUninit::<u8>::uninit() }; MAX_WINDOW + 1];
        let mut pays = [const { MaybeUninit::<&[u8]>::uninit() }; MAX_WINDOW + 1];
        for (k, &(idx, _, pay)) in present.iter().enumerate() {
            coeffs[k + 1].write(coeff_for(seed, idx));
            pays[k + 1].write(pay);
        }
        let mut pref_acc = [0u8; 16];
        pref_acc[..META_PREFIX_LEN].copy_from_slice(&symbol[..META_PREFIX_LEN]);
        {
            // SAFETY: written by the loop just above.
            let coeffs = unsafe { assume_init(&coeffs[1..=present_len]) };
            gf256::mul_add_16_sum(
                &mut pref_acc,
                coeffs
                    .iter()
                    .zip(present)
                    .map(|(&c, (_, m, _))| (c, m.encode_prefix_16())),
            );
        }

        // Fast path #2: exactly 1 missing packet -> instant single-pass O(1) recovery!
        // Decode 15-byte SourceMeta first and fuse `inv_c` into the symbol and
        // source coefficients so the whole payload is one write-only pass.
        if self.missing_scratch.len() == 1 {
            let (miss_seq, miss_coeff) = self.missing_scratch[0];
            let inv = gf256::inv(miss_coeff);
            gf256::mul_assign(&mut pref_acc, inv);
            let Some(meta) = SourceMeta::decode_prefix(&pref_acc) else {
                return 0;
            };
            let plen = meta.payload_len as usize;
            if meta.frag_idx >= meta.frag_count
                || plen > max_sym_pay
                || plen > MAX_PAYLOAD_LEN
            {
                return 0;
            }
            // payload = inv * symbol + sum_k (inv * c_k) * source_k, each
            // source cut to `plen` by the kernel.
            coeffs[0].write(inv);
            pays[0].write(&symbol[META_PREFIX_LEN..META_PREFIX_LEN + plen]);
            for c in &mut coeffs[1..=present_len] {
                // SAFETY: written above.
                let scaled = gf256::mul(unsafe { c.assume_init() }, inv);
                c.write(scaled);
            }
            // SAFETY: slot 0 of both was written just now, slots
            // `1..=present_len` above.
            let (pays, coeffs) = unsafe {
                (
                    assume_init(&pays[..=present_len]),
                    assume_init(&coeffs[..=present_len]),
                )
            };
            self.fast_buf.resize(plen, 0);
            gf256::mul_sum_copy(&mut self.fast_buf[..plen], pays, coeffs);
            self.recovered_fast += 1;
            if self.rows.is_empty() {
                on_recovered(miss_seq, meta, &self.fast_buf[..plen]);
                return 1;
            }
            // Pending equations may now cascade: lend the buffer out instead
            // of copying the payload into an equation.
            let buf = std::mem::take(&mut self.fast_buf);
            on_recovered(miss_seq, meta, &buf[..plen]);
            let total = 1 + self.on_source_received(miss_seq, meta, &buf[..plen], on_recovered);
            self.fast_buf = buf;
            return total;
        }

        // General burst path (k >= 2 missing): build reduced equation and solve.
        self.reserve_burst_scratch();
        let mut eq = self.take_eq();
        let first = self.missing_scratch[0].0;
        eq.start = self.unwrap_seq(first);
        self.front = self.front.max(eq.start);
        for &(seq, coeff) in &self.missing_scratch {
            eq.coeffs.resize(seq.wrapping_sub(first) as usize, 0);
            eq.coeffs.push(coeff);
        }
        eq.data.extend_from_slice(symbol);
        eq.data[..META_PREFIX_LEN].copy_from_slice(&pref_acc[..META_PREFIX_LEN]);
        // SAFETY: slots `1..=present_len` of both were written above.
        let (pays, coeffs) = unsafe {
            (
                assume_init(&pays[1..=present_len]),
                assume_init(&coeffs[1..=present_len]),
            )
        };
        gf256::mul_sum_add(&mut eq.data[META_PREFIX_LEN..], pays, coeffs);
        self.insert(eq);
        let recovered = self.deliver_solved(false, &mut on_recovered);
        if self.rows.len() > MAX_PIVOTS {
            self.drop_one();
        }
        recovered
    }

    /// Adds one equation to the pending rows and lists what that solves in
    /// `solved`.
    ///
    /// Bounded work: every row is used once at most to clear the start of the
    /// new one, and once at most to make the ends unique again (`settle`),
    /// on [`MAX_WINDOW`] coefficients each.
    fn insert(&mut self, mut cur: Equation) {
        // Coefficients first: nearly every repair turns out to need all the
        // rows of its burst, whose data then takes a single pass.
        let mut datas = [const { MaybeUninit::<&[u8]>::uninit() }; MAX_PIVOTS + 1];
        let mut factors = [const { MaybeUninit::<u8>::uninit() }; MAX_PIVOTS + 1];
        let mut n = 1usize; // Slot 0 is for `cur`; at most one more per row.
        let mut len = cur.data.len();
        let mut at = self.rows.partition_point(|row| row.start < cur.start);
        while let Some(row) = self.rows.get(at) {
            if row.start > cur.start {
                break;
            }
            if row.start == cur.start {
                let factor = cur.clear_start(row);
                self.work += 1;
                if cur.coeffs.is_empty() {
                    self.redundant_repairs += 1;
                    recycle(&mut self.spare, cur);
                    return;
                }
                datas[n].write(&row.data);
                factors[n].write(factor);
                n += 1;
                len = len.max(row.data.len());
            }
            at += 1;
        }

        // The first coefficient becomes 1.
        let inv = gf256::inv(cur.coeffs[0]);
        if inv != 1 {
            for c in &mut cur.coeffs {
                *c = gf256::mul(*c, inv);
            }
        }
        if n > 1 {
            datas[0].write(&cur.data);
            factors[0].write(inv);
            for f in &mut factors[1..n] {
                // SAFETY: the loop above wrote slots `1..n`.
                let scaled = gf256::mul(unsafe { f.assume_init() }, inv);
                f.write(scaled);
            }
            // SAFETY: slot 0 of both was written just now, the others above.
            let (datas, factors) =
                unsafe { (assume_init(&datas[..n]), assume_init(&factors[..n])) };
            self.sum_buf.resize(len, 0);
            gf256::mul_sum_copy(&mut self.sum_buf, datas, factors);
            std::mem::swap(&mut cur.data, &mut self.sum_buf);
        } else if inv != 1 {
            gf256::mul_assign(&mut cur.data, inv);
        }

        self.max_end = self.max_end.max(cur.end());
        self.rows.insert(at, cur);
        self.settle(at);
    }

    /// Makes the end of the row at `at` unique after that row has changed,
    /// and lists every row this leaves with a single packet in `solved`.
    fn settle(&mut self, mut at: usize) {
        loop {
            let row = &mut self.rows[at];
            let end = row.end();
            if row.start == end {
                let Some(len) = row.solved().map(|(_, pay)| META_PREFIX_LEN + pay.len()) else {
                    // Not a packet: keep its bytes out of the other rows.
                    let row = self.rows.remove(at);
                    recycle(&mut self.spare, row);
                    return;
                };
                // The rest of a repair longer than the packet is zero padding.
                row.data.truncate(len);
                self.solved.push(end);
            }
            let Some(other) = self.ending_with(end, at) else {
                return;
            };
            // The one that starts first gives way and keeps its start. Its
            // new end is before the old one, so this ends.
            let (first, second) = (at.min(other), at.max(other));
            let (before, after) = self.rows.split_at_mut(second);
            before[first].clear_end(&after[0]);
            self.work += 1;
            at = first;
        }
    }

    /// The row besides the one at `at` that ends with the packet `end`.
    #[inline]
    fn ending_with(&self, end: u64, at: usize) -> Option<usize> {
        // In a burst that is the row just before.
        let (before, after) = (&self.rows[..at], &self.rows[at + 1..]);
        let near = before.iter().rev().take_while(|row| !row.out_of_reach(end));
        if let Some(i) = near.map(Equation::end).position(|e| e == end) {
            return Some(at - 1 - i);
        }
        let near = after.iter().take_while(|row| row.start <= end);
        near.map(Equation::end)
            .position(|e| e == end)
            .map(|i| at + 1 + i)
    }

    /// Makes room in a full table by giving up one row: the newest of those
    /// the repair windows have left behind.
    ///
    /// The rows after it can still be completed by the next repairs. The ones
    /// before it wait for resends, which come in the order of the losses: the
    /// oldest row is the next to be of use, so it stays. Rows about sequence
    /// numbers that never come do not get in the way for long: they are the
    /// first to go if they are ahead of the stream, and expire behind it.
    fn drop_one(&mut self) {
        let left_behind = self.rows.partition_point(|row| row.start < self.front);
        let at = left_behind.checked_sub(1).unwrap_or(self.rows.len() - 1);
        let row = self.rows.remove(at);
        recycle(&mut self.spare, row);
    }

    /// Takes the rows listed in `solved` out of the table, subtracts their
    /// packets from the others and delivers them. Returns how many.
    ///
    /// Those solved by a repair go out newest first, and `Session` depends on
    /// it: when the end of a burst is recovered before anything newer has
    /// arrived, the newest packet opens the gap that the others then fill,
    /// which is how those losses reach the loss estimate that sizes the FEC.
    /// A source that no row starts with is newer than all it solves and has
    /// opened that gap itself; they go out in order (`oldest_first`).
    fn deliver_solved<R>(&mut self, oldest_first: bool, on_recovered: &mut R) -> usize
    where
        R: FnMut(u32, SourceMeta, &[u8]),
    {
        if self.solved.is_empty() {
            return 0;
        }
        let mut solved = std::mem::take(&mut self.solved);
        // They were found in descending order, or nearly.
        solved.sort_unstable_by(|a, b| b.cmp(a));
        if oldest_first {
            solved.reverse();
        }
        let others = self.rows.len() > solved.len();
        for &key in &solved {
            let at = self.rows.partition_point(|row| row.start < key);
            let eq = self.rows.remove(at);
            if others {
                for row in self.rows[..at].iter_mut().rev() {
                    if row.out_of_reach(key) {
                        break;
                    }
                    // It is neither the first nor the last packet of another
                    // row, so no row gets shorter and none is solved by this.
                    match row.coeffs.get_mut((key - row.start) as usize) {
                        Some(c) if *c != 0 => {
                            let coeff = std::mem::take(c);
                            row.add_data(&eq.data, coeff);
                            self.work += 1;
                        }
                        _ => {}
                    }
                }
            }
            if let Some((meta, payload)) = eq.solved() {
                self.recovered_matrix += 1;
                on_recovered(key as u32, meta, payload);
            }
            recycle(&mut self.spare, eq);
        }
        let recovered = solved.len();
        solved.clear();
        self.solved = solved;
        self.forget_if_empty();
        recovered
    }
}

/// Keeps the buffers of an equation that is done with for the next one.
#[inline]
fn recycle(spare: &mut Vec<Equation>, mut eq: Equation) {
    if spare.len() < MAX_PIVOTS {
        eq.clear();
        spare.push(eq);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pkts(n: usize) -> Vec<(u32, SourceMeta, Vec<u8>)> {
        (0..n)
            .map(|i| {
                // Mix full 1316-byte packets and short tail packets!
                let len = if i % 7 == 6 { 564 } else { 1316 };
                let meta = SourceMeta {
                    payload_len: len as u16,
                    frame_id: (i / 7) as u32,
                    frag_idx: (i % 7) as u16,
                    frag_count: 7,
                    timestamp_us: (i as u32) * 1000,
                    flags: (i % 4) as u8,
                };
                let pay: Vec<u8> = (0..len).map(|j| ((i * 31 + j * 17) ^ 0x5C) as u8).collect();
                (100 + i as u32, meta, pay)
            })
            .collect()
    }

    #[test]
    fn single_loss_recovers_short_tail_exact() {
        let pkts = make_pkts(16);
        let mut sym = [0u8; MAX_SYMBOL_LEN];
        let sym_len = encode_repair(
            100,
            16,
            42,
            |seq| {
                let idx = (seq - 100) as usize;
                pkts.get(idx).map(|(_, m, p)| (*m, p.as_slice()))
            },
            &mut sym,
        )
        .unwrap();

        // Drop packet 106 (a short 564-byte tail packet!).
        let mut dec = FecDecoder::new();
        let mut got = Vec::new();
        let n = dec.on_repair(
            100,
            16,
            42,
            &sym[..sym_len],
            |seq| {
                if seq == 106 {
                    return None;
                }
                let idx = (seq - 100) as usize;
                pkts.get(idx).map(|(_, m, p)| (*m, p.as_slice()))
            },
            |_| false,
            |seq, meta, pay| got.push((seq, meta, pay.to_vec())),
        );
        assert_eq!(n, 1);
        assert_eq!(dec.recovered_fast, 1);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, 106);
        assert_eq!(got[0].1, pkts[6].1);
        assert_eq!(got[0].2, pkts[6].2);
    }

    #[test]
    fn burst_of_eight_recovers_with_eight_repairs() {
        let pkts = make_pkts(32);
        let mut present = [true; 32];
        // Drop a contiguous burst of 8 packets (108..116), including a short tail!
        for p in &mut present[8..16] {
            *p = false;
        }
        let mut store: Vec<Option<(SourceMeta, Vec<u8>)>> = pkts
            .iter()
            .enumerate()
            .map(|(i, (_, m, p))| present[i].then(|| (*m, p.clone())))
            .collect();

        let mut dec = FecDecoder::new();
        let mut sym = [0u8; MAX_SYMBOL_LEN];
        let mut total_recovered = 0usize;
        for seed in 1u16..=10 {
            let sym_len = encode_repair(
                100,
                32,
                seed,
                |seq| {
                    let idx = (seq - 100) as usize;
                    pkts.get(idx).map(|(_, m, p)| (*m, p.as_slice()))
                },
                &mut sym,
            )
            .unwrap();
            let mut newly = Vec::new();
            let r = dec.on_repair(
                100,
                32,
                seed,
                &sym[..sym_len],
                |seq| {
                    let idx = (seq - 100) as usize;
                    store
                        .get(idx)
                        .and_then(|o| o.as_ref().map(|(m, p)| (*m, p.as_slice())))
                },
                |_| false,
                |seq, meta, pay| newly.push((seq, meta, pay.to_vec())),
            );
            total_recovered += r;
            for (seq, meta, pay) in newly {
                store[(seq - 100) as usize] = Some((meta, pay));
            }
            if total_recovered == 8 {
                break;
            }
        }
        assert_eq!(total_recovered, 8);
        for i in 0..32 {
            let (m, p) = store[i].as_ref().expect("every packet recovered");
            assert_eq!(*m, pkts[i].1);
            assert_eq!(*p, pkts[i].2);
        }
    }

    /// Reference repair symbol from the scalar field multiply alone.
    fn ref_symbol(pkts: &[(SourceMeta, Vec<u8>)], seed: u16) -> Vec<u8> {
        let max_pay = pkts.iter().map(|(_, p)| p.len()).max().unwrap();
        let mut sym = vec![0u8; META_PREFIX_LEN + max_pay];
        for (i, (m, p)) in pkts.iter().enumerate() {
            let c = coeff_for(seed, i as u16);
            let mut prefix = [0u8; META_PREFIX_LEN];
            m.encode_prefix(&mut prefix);
            for (d, s) in sym[..META_PREFIX_LEN].iter_mut().zip(prefix) {
                *d ^= gf256::mul(s, c);
            }
            for (d, s) in sym[META_PREFIX_LEN..].iter_mut().zip(p) {
                *d ^= gf256::mul(*s, c);
            }
        }
        sym
    }

    /// Windows of `w` packets with pseudo-random lengths (some full size,
    /// some short, some empty) and metadata.
    fn random_window(w: usize, salt: u64) -> Vec<(SourceMeta, Vec<u8>)> {
        let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ salt.wrapping_mul(0xD6E8_FEB8_6659_FD93);
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        (0..w)
            .map(|i| {
                let len = match next() % 6 {
                    0 => (next() % 1457) as usize,
                    1 => (next() % 40) as usize,
                    2 if salt % 3 == 0 => 0,
                    _ if salt % 2 == 0 => 1316,
                    _ => 1456,
                };
                let meta = SourceMeta {
                    payload_len: len as u16,
                    frame_id: next() as u32,
                    frag_idx: i as u16,
                    frag_count: w as u16,
                    timestamp_us: next() as u32,
                    flags: next() as u8,
                };
                (meta, (0..len).map(|_| (next() >> 17) as u8).collect())
            })
            .collect()
    }

    #[test]
    fn prefix_16_is_prefix_15_plus_zero() {
        for salt in 0..64u64 {
            for (m, _) in random_window(8, salt) {
                let mut p15 = [0u8; META_PREFIX_LEN];
                m.encode_prefix(&mut p15);
                let p16 = m.encode_prefix_16();
                assert_eq!(&p16[..META_PREFIX_LEN], &p15);
                assert_eq!(p16[15], 0);
                assert_eq!(SourceMeta::decode_prefix(&p16), Some(m));
            }
        }
    }

    /// Encode, single-loss decode and burst decode agree with the scalar
    /// reference on every GF(256) level this CPU supports, for ragged windows
    /// of every size class.
    #[test]
    fn encode_and_decode_match_reference_on_every_level() {
        let active = gf256::level();
        for lv in gf256::supported_levels() {
            assert!(gf256::set_level(lv));
            for (round, w) in [1usize, 2, 3, 4, 5, 7, 8, 9, 16, 17, 31, 32, 33, 48, 64, 255, 256]
                .into_iter()
                .enumerate()
            {
                let pkts = random_window(w, round as u64);
                let get = |seq: u32| {
                    pkts.get(seq.wrapping_sub(7_000) as usize)
                        .map(|(m, p)| (*m, p.as_slice()))
                };
                let seed = 100 + round as u16;
                let mut sym = [0xEEu8; MAX_SYMBOL_LEN + 1];
                let n = encode_repair(7_000, w as u16, seed, get, &mut sym[..MAX_SYMBOL_LEN])
                    .unwrap();
                let want = ref_symbol(&pkts, seed);
                assert_eq!(&sym[..n], &want[..], "encode level={lv:?} w={w}");
                assert!(sym[n..].iter().all(|&b| b == 0xEE), "encode overran");

                // Single loss at the first, a middle and the last position.
                for lost in [0, w / 2, w - 1] {
                    let mut dec = FecDecoder::new();
                    let mut got = Vec::new();
                    let r = dec.on_repair(
                        7_000,
                        w as u16,
                        seed,
                        &sym[..n],
                        |seq| if seq == 7_000 + lost as u32 { None } else { get(seq) },
                        |_| false,
                        |seq, meta, pay| got.push((seq, meta, pay.to_vec())),
                    );
                    assert_eq!(r, 1, "1-loss level={lv:?} w={w} lost={lost}");
                    assert_eq!(got[0].0, 7_000 + lost as u32);
                    assert_eq!(got[0].1, pkts[lost].0);
                    assert_eq!(got[0].2, pkts[lost].1, "1-loss level={lv:?} w={w} lost={lost}");
                }

                // Burst of up to five consecutive losses, one repair each.
                // What was recovered counts as present from then on, as in a
                // receiver: in the 255-wide round four repairs already
                // determine one of the five packets.
                let k = w.min(5);
                if k >= 2 {
                    let first = (w - k) / 2;
                    let mut dec = FecDecoder::new();
                    let mut got = std::collections::BTreeMap::new();
                    let mut total = 0;
                    for extra in 0..(k as u16 + 4) {
                        let s2 = seed.wrapping_mul(31).wrapping_add(extra);
                        let n2 =
                            encode_repair(7_000, w as u16, s2, get, &mut sym[..MAX_SYMBOL_LEN])
                                .unwrap();
                        let mut newly = Vec::new();
                        total += dec.on_repair(
                            7_000,
                            w as u16,
                            s2,
                            &sym[..n2],
                            |seq| {
                                let i = seq.wrapping_sub(7_000) as usize;
                                if (first..first + k).contains(&i) && !got.contains_key(&seq) {
                                    None
                                } else {
                                    get(seq)
                                }
                            },
                            |_| false,
                            |seq, meta, pay| newly.push((seq, (meta, pay.to_vec()))),
                        );
                        got.extend(newly);
                        if total == k {
                            break;
                        }
                    }
                    assert_eq!(total, k, "burst level={lv:?} w={w}");
                    for i in first..first + k {
                        let (m, p) = &got[&(7_000 + i as u32)];
                        assert_eq!(*m, pkts[i].0);
                        assert_eq!(*p, pkts[i].1, "burst level={lv:?} w={w} i={i}");
                    }
                }
            }
        }
        assert!(gf256::set_level(active));
    }

    /// A single-loss repair that arrives while burst equations are pending
    /// lends its buffer to the cascade (no copy into an equation) and the
    /// decoder stays reusable afterwards.
    #[test]
    fn single_loss_with_pending_equations_cascades() {
        let pkts = make_pkts(16);
        let get = |seq: u32| pkts.get((seq - 100) as usize).map(|(_, m, p)| (*m, p.as_slice()));
        let mut sym = [0u8; MAX_SYMBOL_LEN];
        let mut dec = FecDecoder::new();
        let mut got = std::collections::BTreeMap::new();

        // Window 100..116 with 104 and 105 missing, one repair: one pending equation.
        let n = encode_repair(100, 16, 5, get, &mut sym).unwrap();
        let r = dec.on_repair(
            100,
            16,
            5,
            &sym[..n],
            |seq| if seq == 104 || seq == 105 { None } else { get(seq) },
            |_| false,
            |_, _, _| panic!("nothing is solvable yet"),
        );
        assert_eq!(r, 0);
        assert_eq!(dec.active_pivots(), 1);

        // Window 100..105 covers only 104 of the two: single-loss fast path,
        // which then solves 105 through the pending equation.
        let n = encode_repair(100, 5, 9, get, &mut sym).unwrap();
        let r = dec.on_repair(
            100,
            5,
            9,
            &sym[..n],
            |seq| if seq == 104 || seq == 105 { None } else { get(seq) },
            |_| false,
            |seq, meta, pay| {
                got.insert(seq, (meta, pay.to_vec()));
            },
        );
        assert_eq!(r, 2);
        assert_eq!(dec.recovered_fast, 1);
        assert_eq!(dec.recovered_matrix, 1);
        assert_eq!(dec.active_pivots(), 0);
        for seq in [104u32, 105] {
            let (m, p) = &got[&seq];
            assert_eq!(*m, pkts[(seq - 100) as usize].1);
            assert_eq!(*p, pkts[(seq - 100) as usize].2);
        }

        // The lent buffer came back: the next single loss reuses it.
        let cap = dec.heap_bytes();
        let n = encode_repair(100, 16, 11, get, &mut sym).unwrap();
        let r = dec.on_repair(
            100,
            16,
            11,
            &sym[..n],
            |seq| if seq == 110 { None } else { get(seq) },
            |_| false,
            |seq, meta, pay| {
                assert_eq!((seq, meta), (110, pkts[10].1));
                assert_eq!(pay, pkts[10].2);
            },
        );
        assert_eq!(r, 1);
        assert_eq!(dec.heap_bytes(), cap);
    }

    /// The decoder's buffers are created by use, not by construction.
    #[test]
    fn decoder_buffers_are_lazy() {
        let pkts = make_pkts(16);
        let get = |seq: u32| pkts.get((seq - 100) as usize).map(|(_, m, p)| (*m, p.as_slice()));
        let mut sym = [0u8; MAX_SYMBOL_LEN];
        let n = encode_repair(100, 16, 3, get, &mut sym).unwrap();

        // A new decoder owns no heap memory, and redundant repairs keep it so.
        let mut dec = FecDecoder::new();
        assert_eq!(dec.heap_bytes(), 0);
        assert_eq!(dec.on_repair(100, 16, 3, &sym[..n], get, |_| false, |_, _, _| {}), 0);
        assert_eq!(dec.redundant_repairs, 1);
        assert_eq!(dec.heap_bytes(), 0);

        // A single loss allocates the recovery buffer and nothing else big.
        let r = dec.on_repair(
            100,
            16,
            3,
            &sym[..n],
            |seq| if seq == 103 { None } else { get(seq) },
            |_| false,
            |_, _, pay| assert_eq!(pay, pkts[3].2),
        );
        assert_eq!(r, 1);
        assert!(dec.heap_bytes() >= 1316 && dec.heap_bytes() < 2048, "{}", dec.heap_bytes());

        // warm_up pre-allocates a small pool, far below the old 27 KiB.
        let mut warm = FecDecoder::new();
        warm.warm_up();
        let warmed = warm.heap_bytes();
        assert!((MAX_SYMBOL_LEN * (1 + WARM_EQUATIONS)..8 * 1024).contains(&warmed), "{warmed}");
        // A burst within the warm pool allocates nothing more ...
        let burst = |dec: &mut FecDecoder, k: u32| {
            let mut sym = [0u8; MAX_SYMBOL_LEN];
            let mut total = 0;
            for seed in 20..40u16 {
                let n = encode_repair(100, 16, seed, get, &mut sym).unwrap();
                total += dec.on_repair(
                    100,
                    16,
                    seed,
                    &sym[..n],
                    |seq| if (104..104 + k).contains(&seq) { None } else { get(seq) },
                    |_| false,
                    |_, _, _| {},
                );
                if total == k as usize {
                    break;
                }
            }
            assert_eq!(total, k as usize);
            assert_eq!(dec.active_pivots(), 0);
        };
        burst(&mut warm, 2);
        assert_eq!(warm.heap_bytes(), warmed);
        // ... and a deeper one grows the pool once, then reuses it.
        burst(&mut warm, 6);
        let grown = warm.heap_bytes();
        assert!(grown > warmed);
        burst(&mut warm, 6);
        assert_eq!(warm.heap_bytes(), grown);
    }

    /// What completeness and bounded work rest on (see [`FecDecoder`]), after
    /// every event of streams that overlap, chain, run ahead and make no
    /// sense: starts in order and unique, ends unique, no row wider than a
    /// window or solved and left behind.
    #[test]
    fn pending_table_keeps_its_form() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut below = |n: u32| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 33) as u32 % n
        };
        let sym = [0xA7u8; MAX_SYMBOL_LEN];
        let (mut fullest, mut widest) = (0, 0);
        for stream in 0..60u32 {
            let mut dec = FecDecoder::new();
            let first = 0u32.wrapping_sub(below(4_000));
            let (step, win) =
                [(1, 8), (3, 40), (5, 64), (100, 256), (255, 256)][stream as usize % 5];
            let present = [0, 500, 900][stream as usize % 3];
            for i in 0..900u32 {
                let at = first.wrapping_add(i * step);
                match below(10) {
                    0..=6 => {
                        let len = 1 + below(win) as u16;
                        let base = at.wrapping_add(below(win));
                        let n = META_PREFIX_LEN + below(1457) as usize;
                        let known = |q: u32| {
                            let here = q.wrapping_mul(0x9E37_79B9) >> 16;
                            (here % 1000 < present).then_some((SourceMeta::default(), &[][..]))
                        };
                        dec.on_repair(
                            base,
                            len,
                            i as u16,
                            &sym[..n],
                            known,
                            |_| false,
                            |_, _, _| {},
                        );
                    }
                    7 | 8 => {
                        let meta = SourceMeta {
                            payload_len: 700,
                            ..SourceMeta::default()
                        };
                        let seq = at.wrapping_add(below(win));
                        dec.on_source_received(seq, meta, &sym[..700], |_, _, _| {});
                    }
                    _ => dec.evict_before(at.wrapping_sub(below(300_000))),
                }
                assert!(dec.rows.len() <= MAX_PIVOTS);
                assert!(dec.solved.is_empty());
                assert!(dec.rows.windows(2).all(|w| w[0].start < w[1].start));
                let mut ends: Vec<u64> = dec.rows.iter().map(Equation::end).collect();
                ends.sort_unstable();
                assert!(ends.windows(2).all(|w| w[0] < w[1]));
                assert!(ends.last().is_none_or(|&end| end <= dec.max_end));
                for row in &dec.rows {
                    assert!((2..=MAX_WINDOW).contains(&row.coeffs.len()));
                    assert_eq!(row.coeffs[0], 1);
                    assert_ne!(row.coeffs.last(), Some(&0));
                    assert!(row.data.len() <= MAX_SYMBOL_LEN);
                    // No buffer ever grew past what it was made with.
                    assert_eq!(row.coeffs.capacity(), MAX_WINDOW);
                    assert_eq!(row.data.capacity(), MAX_SYMBOL_LEN);
                    widest = widest.max(row.coeffs.len());
                }
                fullest = fullest.max(dec.rows.len());
            }
        }
        assert_eq!(
            (fullest, widest),
            (MAX_PIVOTS, MAX_WINDOW),
            "streams too tame"
        );
    }

    #[test]
    fn late_arq_source_triggers_domino_cascade() {
        let pkts = make_pkts(16);
        let mut store: Vec<Option<(SourceMeta, Vec<u8>)>> = pkts
            .iter()
            .enumerate()
            .map(|(i, (_, m, p))| (!(4..8).contains(&i)).then(|| (*m, p.clone())))
            .collect();
        let mut dec = FecDecoder::new();
        let mut sym = [0u8; MAX_SYMBOL_LEN];

        // 4 missing (104..108), give only 3 repairs -> 1 rank short!
        for seed in 1u16..=3 {
            let sym_len = encode_repair(
                100,
                16,
                seed,
                |seq| {
                    let idx = (seq - 100) as usize;
                    pkts.get(idx).map(|(_, m, p)| (*m, p.as_slice()))
                },
                &mut sym,
            )
            .unwrap();
            let r = dec.on_repair(
                100,
                16,
                seed,
                &sym[..sym_len],
                |seq| {
                    let idx = (seq - 100) as usize;
                    store
                        .get(idx)
                        .and_then(|o| o.as_ref().map(|(m, p)| (*m, p.as_slice())))
                },
                |_| false,
                |_, _, _| {},
            );
            assert_eq!(r, 0);
        }
        assert_eq!(dec.active_pivots(), 3);

        // Now ONE ARQ packet (106) arrives -> domino cascade solves the other 3!
        let mut newly = Vec::new();
        let r = dec.on_source_received(106, pkts[6].1, &pkts[6].2, |seq, meta, pay| {
            newly.push((seq, meta, pay.to_vec()));
        });
        assert_eq!(r, 3);
        store[6] = Some((pkts[6].1, pkts[6].2.clone()));
        for (seq, meta, pay) in newly {
            store[(seq - 100) as usize] = Some((meta, pay));
        }
        for i in 0..16 {
            let (m, p) = store[i].as_ref().unwrap();
            assert_eq!(*m, pkts[i].1);
            assert_eq!(*p, pkts[i].2);
        }
    }
}
