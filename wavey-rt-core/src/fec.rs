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
//!   packets solve via on-the-fly sparse banded Gaussian elimination whenever
//!   either a repair OR a late/ARQ source packet arrives.
//! - **Complete**: the pending equations are kept fully reduced, so a packet is
//!   delivered by the very repair or source that makes it solvable
//!   (`tests/fec_rank_oracle.rs` compares every step with an exact rank).

use crate::gf256;
use std::collections::BTreeMap;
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
/// Maximum active pivot equations kept in the decoder (caps worst-case work).
const MAX_PIVOTS: usize = 256;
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

/// One active sparse row in the Gaussian elimination table.
///
/// Invariant: `terms` is sorted by ascending sequence number (relative to the
/// active window) and all coefficients are non-zero. Once inserted into
/// `pivots`, `terms[0].1 == 1`, there are at least two terms, and no term but
/// the first leads any row (reduced row echelon form).
#[derive(Clone, Debug)]
struct Equation {
    terms: Vec<(u32, u8)>,
    data: Vec<u8>,
}

impl Equation {
    fn new() -> Self {
        Self {
            terms: Vec::with_capacity(16),
            data: Vec::with_capacity(MAX_SYMBOL_LEN),
        }
    }

    fn clear(&mut self) {
        self.terms.clear();
        self.data.clear();
    }

    #[inline]
    fn pivot(&self) -> Option<u32> {
        self.terms.first().map(|&(s, _)| s)
    }

    /// Clears the term at `pos`, which has to be the lead of the normalized
    /// `other`, by subtracting a multiple of `other`. Changes the terms only
    /// and returns the factor for the caller to apply to the data.
    fn clear_term(&mut self, pos: usize, other: &Equation, scratch: &mut Vec<(u32, u8)>) -> u8 {
        let factor = self.terms.remove(pos).1;
        let rest = &other.terms[1..];

        // Repairs of one burst cover the same losses, so nearly always every
        // other term of `other` is already here and only coefficients change.
        // (Neither the factor nor a stored coefficient is zero, so a term can
        // vanish but a product cannot.)
        let (mut i, mut j) = (pos, 0usize);
        let mut cancelled = false;
        while let (Some(own), Some(&(sb, cb))) = (self.terms.get_mut(i), rest.get(j)) {
            if own.0 == sb {
                own.1 ^= gf256::mul(cb, factor);
                cancelled |= own.1 == 0;
                j += 1;
            } else if !seq_lt(own.0, sb) {
                break;
            }
            i += 1;
        }
        if j == rest.len() {
            if cancelled {
                self.terms.retain(|&(_, c)| c != 0);
            }
            return factor;
        }

        // `other` has a term to add: merge the rest of the two sorted lists.
        scratch.clear();
        scratch.extend(self.terms[..i].iter().filter(|&&(_, c)| c != 0));
        while let (Some(&(sa, ca)), Some(&(sb, cb))) = (self.terms.get(i), rest.get(j)) {
            if sa == sb {
                let c = ca ^ gf256::mul(cb, factor);
                if c != 0 {
                    scratch.push((sa, c));
                }
                i += 1;
                j += 1;
            } else if seq_lt(sa, sb) {
                scratch.push((sa, ca));
                i += 1;
            } else {
                scratch.push((sb, gf256::mul(cb, factor)));
                j += 1;
            }
        }
        scratch.extend_from_slice(&self.terms[i..]);
        scratch.extend(rest[j..].iter().map(|&(s, c)| (s, gf256::mul(c, factor))));
        std::mem::swap(&mut self.terms, scratch);
        factor
    }

    /// Normalizes so the leading term has coefficient `1`.
    fn normalize(&mut self) {
        let Some(&(_, lead)) = self.terms.first() else {
            return;
        };
        if lead == 1 {
            return;
        }
        let inv = gf256::inv(lead);
        for (_, c) in &mut self.terms {
            *c = gf256::mul(*c, inv);
        }
        gf256::mul_assign(&mut self.data, inv);
    }

    /// O(1) range check + fast lookup for `seq` in sorted `terms`.
    #[inline]
    fn find_term(&self, seq: u32) -> Option<usize> {
        let len = self.terms.len();
        if len == 0 || seq_lt(seq, self.terms[0].0) || seq_lt(self.terms[len - 1].0, seq) {
            return None;
        }
        if len <= 8 {
            self.terms.iter().position(|&(s, _)| s == seq)
        } else {
            self.terms
                .binary_search_by(|&(s, _)| {
                    if s == seq {
                        std::cmp::Ordering::Equal
                    } else if seq_lt(s, seq) {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    }
                })
                .ok()
        }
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

    /// The packet a normalized equation with a single term holds, or `None`
    /// if its bytes cannot be one (a corrupt repair went into it).
    #[inline]
    fn solved(&self) -> Option<(u32, SourceMeta, &[u8])> {
        let &[(seq, _)] = self.terms.as_slice() else {
            return None;
        };
        let meta = SourceMeta::decode_prefix(&self.data)?;
        let plen = meta.payload_len as usize;
        if meta.frag_idx >= meta.frag_count || plen > MAX_PAYLOAD_LEN {
            return None;
        }
        let payload = self.data.get(META_PREFIX_LEN..META_PREFIX_LEN + plen)?;
        Some((seq, meta, payload))
    }
}

/// On-the-fly sliding-window RLNC decoder with zero-alloc buffer recycling.
pub struct FecDecoder {
    /// Active pivot rows keyed by their leading missing sequence number.
    /// Keys are stored as `u64` monotonic offsets or wrapped `u32` (ordered
    /// via `BTreeMap` using relative unwrapped key `u64` so wrap-around is exact).
    ///
    /// Always in reduced row echelon form: the packet that leads a row is a
    /// term of no other row. Two things follow, and the decoder relies on
    /// both. A packet is solvable exactly when its row has no second term, so
    /// looking at the rows an event changed finds everything it solved. And
    /// what an expired packet's row says cannot be said without that packet,
    /// so dropping the row loses nothing about the packets after it.
    pivots: BTreeMap<u64, Equation>,
    /// Reusable spare equations to avoid per-burst heap allocation.
    spare: Vec<Equation>,
    /// Reusable merge scratch for `Equation::clear_term`.
    merge_scratch: Vec<(u32, u8)>,
    /// Reusable missing list for `on_repair`.
    missing_scratch: Vec<(u32, u8)>,
    /// Reusable buffer for single-missing fast path.
    fast_buf: Vec<u8>,
    /// Reusable list of the rows an event has solved.
    keys_scratch: Vec<u64>,
    /// Highest unwrapped sequence key present in any active pivot equation
    /// (enables O(1) skip in `on_source_received` when new packets are ahead).
    max_term_key: u64,
    /// Reference base for monotonic 64-bit sequence unwrapping.
    unwrap_base_seq: u32,
    unwrap_base_u64: u64,
    unwrap_init: bool,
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
            pivots: BTreeMap::new(),
            spare: Vec::new(),
            merge_scratch: Vec::new(),
            missing_scratch: Vec::new(),
            fast_buf: Vec::new(),
            keys_scratch: Vec::new(),
            max_term_key: 0,
            unwrap_base_seq: 0,
            unwrap_base_u64: 0,
            unwrap_init: false,
            recovered_fast: 0,
            recovered_matrix: 0,
            redundant_repairs: 0,
        }
    }

    /// Pre-warms the buffers of the common recovery paths so they allocate
    /// nothing on the hot path: the single-loss buffer, the scratch vectors
    /// and [`WARM_EQUATIONS`] spare equations (about 7 KiB in all, where this
    /// used to pin 16 equations, about 30 KiB, per session). Deeper bursts
    /// allocate their extra equations once and recycle them afterwards.
    ///
    /// Only worth calling for a session that receives media.
    pub fn warm_up(&mut self) {
        // `new` allocates nothing (a send-only session never decodes), so the
        // scratch capacities it used to reserve are created here.
        if self.merge_scratch.capacity() < 32 {
            self.merge_scratch.reserve(32);
        }
        if self.missing_scratch.capacity() < 32 {
            self.missing_scratch.reserve(32);
        }
        if self.keys_scratch.capacity() < 32 {
            self.keys_scratch.reserve(32);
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

    /// Gives the burst-path scratch vectors their working capacity in one
    /// step (instead of letting each grow by doubling during the first burst).
    #[inline]
    fn reserve_burst_scratch(&mut self) {
        if self.merge_scratch.capacity() == 0 {
            self.merge_scratch.reserve(SCRATCH_CAP);
            self.keys_scratch.reserve(SCRATCH_CAP);
        }
    }

    /// Heap bytes currently reserved by the decoder's reusable buffers
    /// (spare and pending equations, scratch vectors, single-loss buffer).
    pub fn heap_bytes(&self) -> usize {
        let eq = |e: &Equation| {
            e.terms.capacity() * std::mem::size_of::<(u32, u8)>() + e.data.capacity()
        };
        let slot = std::mem::size_of::<Equation>();
        self.spare.iter().map(eq).sum::<usize>()
            + self.pivots.values().map(|e| eq(e) + slot).sum::<usize>()
            + self.spare.capacity() * slot
            + (self.merge_scratch.capacity() + self.missing_scratch.capacity())
                * std::mem::size_of::<(u32, u8)>()
            + self.keys_scratch.capacity() * std::mem::size_of::<u64>()
            + self.fast_buf.capacity()
    }

    /// Active pivot equation count.
    #[inline]
    pub fn active_pivots(&self) -> usize {
        self.pivots.len()
    }

    /// Clears all pending equations and recycles their buffers.
    pub fn clear(&mut self) {
        let pivots = std::mem::take(&mut self.pivots);
        for (_, eq) in pivots {
            self.recycle(eq);
        }
        self.max_term_key = 0;
        self.unwrap_init = false;
    }

    #[inline]
    fn unwrap_seq(&mut self, seq: u32) -> u64 {
        if !self.unwrap_init {
            self.unwrap_base_seq = seq;
            self.unwrap_base_u64 = 1u64 << 32;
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

    fn recycle(&mut self, mut eq: Equation) {
        if self.spare.len() < MAX_PIVOTS {
            eq.clear();
            self.spare.push(eq);
        }
    }

    /// Evicts any pending equations whose pivot sequence is older than
    /// `min_seq` (those holes have expired past the TSBPD playout deadline).
    pub fn evict_before(&mut self, min_seq: u32) {
        if self.pivots.is_empty() {
            return;
        }
        let min_key = self.unwrap_seq(min_seq);
        while let Some((&k, _)) = self.pivots.first_key_value() {
            if k < min_key {
                if let Some((_, eq)) = self.pivots.pop_first() {
                    self.recycle(eq);
                }
            } else {
                break;
            }
        }
        if self.pivots.is_empty() {
            self.max_term_key = 0;
        }
    }

    /// Substitutes a newly arrived source packet (original or ARQ) into the
    /// pending equations and calls `on_recovered(seq, meta, payload)` for each
    /// packet that makes solvable.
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
        if self.pivots.is_empty() {
            return 0;
        }
        let seq_key = self.unwrap_seq(seq);
        if seq_key > self.max_term_key {
            return 0;
        }
        // Usually the packet is a later term of some rows (or of none), and
        // taking it out of them leaves every row its lead.
        self.keys_scratch.clear();
        let mut led = None;
        for (&k, eq) in self.pivots.range_mut(..=seq_key) {
            let Some(pos) = eq.find_term(seq) else {
                continue;
            };
            let coeff = eq.terms.remove(pos).1;
            eq.subtract_source(&meta, payload, coeff);
            if pos == 0 {
                led = Some(k);
                break;
            }
            if eq.terms.len() == 1 {
                self.keys_scratch.push(k);
            }
        }
        if let Some(eq) = led.and_then(|k| self.pivots.remove(&k)) {
            // The packet led this row, so no other row had it. What is left
            // is a new equation about later packets.
            return self.insert_and_solve(eq, &mut on_recovered);
        }
        if self.keys_scratch.is_empty() {
            return 0;
        }
        self.deliver_solved(&mut on_recovered)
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
            if self.pivots.is_empty() {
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
        eq.terms.extend_from_slice(&self.missing_scratch);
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
        self.insert_and_solve(eq, &mut on_recovered)
    }

    /// Adds one equation to the pending rows, delivers every packet that
    /// makes solvable and returns how many there were.
    ///
    /// The packets go out newest first, and `Session` depends on it: when
    /// the end of a burst is recovered before anything newer has arrived, the
    /// newest packet opens the gap that the others then fill, which is how
    /// those losses reach the loss estimate that sizes the FEC.
    ///
    /// Bounded work: at most one row operation per pending row to reduce the
    /// new equation and one per pending row to clear its lead from them, so
    /// `2 * MAX_PIVOTS` of them whatever the equation holds.
    fn insert_and_solve<R>(&mut self, mut cur: Equation, on_recovered: &mut R) -> usize
    where
        R: FnMut(u32, SourceMeta, &[u8]),
    {
        self.reduce(&mut cur);
        let Some(new_piv) = cur.pivot() else {
            self.redundant_repairs += 1;
            self.recycle(cur);
            return 0;
        };
        cur.normalize();
        let solved_now = cur.terms.len() == 1;
        if solved_now {
            let Some(len) = cur.solved().map(|(_, _, pay)| META_PREFIX_LEN + pay.len()) else {
                // Not a packet: keep its bytes out of the other rows.
                self.recycle(cur);
                return 0;
            };
            // The rest of a repair longer than the packet is zero padding.
            cur.data.truncate(len);
        }

        // Clear the new lead from the rows before it (it cannot be in a later
        // one). They keep their own leads, which `cur` no longer contains.
        let new_key = self.unwrap_seq(new_piv);
        self.keys_scratch.clear();
        for (&k, row) in self.pivots.range_mut(..new_key) {
            if let Some(pos) = row.find_term(new_piv) {
                let factor = row.clear_term(pos, &cur, &mut self.merge_scratch);
                if row.data.len() < cur.data.len() {
                    row.data.resize(cur.data.len(), 0);
                }
                gf256::mul_add(&mut row.data, &cur.data, factor);
                if row.terms.len() <= 1 {
                    self.keys_scratch.push(k);
                }
            }
        }

        self.keys_scratch.reverse();

        if solved_now {
            return self.deliver(cur, on_recovered) + self.deliver_solved(on_recovered);
        }
        if let Some(&(last_seq, _)) = cur.terms.last() {
            self.max_term_key = self.max_term_key.max(self.unwrap_seq(last_seq));
        }
        self.pivots.insert(new_key, cur);
        let recovered = self.deliver_solved(on_recovered);
        if self.pivots.len() > MAX_PIVOTS {
            self.drop_furthest_from(new_key);
        }
        recovered
    }

    /// Makes room in a full table by giving up the row furthest from the one
    /// just added at `key`. In a stream that is the oldest, which the repair
    /// window has long left behind; if rows about sequence numbers that never
    /// come have piled up ahead, it is one of those.
    fn drop_furthest_from(&mut self, key: u64) {
        let first = self.pivots.first_key_value().map_or(key, |(&k, _)| k);
        let last = self.pivots.last_key_value().map_or(key, |(&k, _)| k);
        let gone = if key.abs_diff(first) >= key.abs_diff(last) {
            self.pivots.pop_first()
        } else {
            self.pivots.pop_last()
        };
        if let Some((_, eq)) = gone {
            self.recycle(eq);
        }
    }

    /// Eliminates from `cur` every packet that leads a pending row.
    ///
    /// A row holds no lead but its own, so subtracting one neither brings in
    /// another nor changes the coefficient at another: all factors are the
    /// coefficients `cur` starts with, and its data takes a single pass.
    fn reduce(&mut self, cur: &mut Equation) {
        if self.pivots.is_empty() {
            return;
        }
        let Some(first) = cur.pivot() else {
            return;
        };
        let first_key = self.unwrap_seq(first);
        let mut datas = [const { MaybeUninit::<&[u8]>::uninit() }; MAX_PIVOTS];
        let mut factors = [const { MaybeUninit::<u8>::uninit() }; MAX_PIVOTS];
        let mut n = 0usize; // At most one per row, and there are MAX_PIVOTS at most.
        let mut longest = cur.data.len();
        for row in self.pivots.range(first_key..).map(|(_, row)| row) {
            let (Some(lead), Some(&(last, _))) = (row.pivot(), cur.terms.last()) else {
                break;
            };
            if seq_lt(last, lead) {
                break;
            }
            if let Some(pos) = cur.find_term(lead) {
                let factor = cur.clear_term(pos, row, &mut self.merge_scratch);
                longest = longest.max(row.data.len());
                datas[n].write(&row.data);
                factors[n].write(factor);
                n += 1;
            }
        }
        if n > 0 {
            cur.data.resize(longest, 0);
            // SAFETY: the loop above wrote the first `n` elements of both.
            let (datas, factors) = unsafe { (assume_init(&datas[..n]), assume_init(&factors[..n])) };
            gf256::mul_sum_add(&mut cur.data, datas, factors);
        }
    }

    /// Delivers the rows listed in `keys_scratch`, which have one term left.
    fn deliver_solved<R>(&mut self, on_recovered: &mut R) -> usize
    where
        R: FnMut(u32, SourceMeta, &[u8]),
    {
        let mut recovered = 0usize;
        for i in 0..self.keys_scratch.len() {
            if let Some(eq) = self.pivots.remove(&self.keys_scratch[i]) {
                recovered += self.deliver(eq, on_recovered);
            }
        }
        if self.pivots.is_empty() {
            self.max_term_key = 0;
        }
        recovered
    }

    /// Hands out the packet a solved equation holds (1), or drops the
    /// equation if its bytes are not a packet (0).
    fn deliver<R>(&mut self, eq: Equation, on_recovered: &mut R) -> usize
    where
        R: FnMut(u32, SourceMeta, &[u8]),
    {
        let mut n = 0;
        if let Some((seq, meta, payload)) = eq.solved() {
            self.recovered_matrix += 1;
            on_recovered(seq, meta, payload);
            n = 1;
        }
        self.recycle(eq);
        n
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
