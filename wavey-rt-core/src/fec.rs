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
//!   packets solve via on-the-fly sparse banded Gaussian elimination with
//!   domino back-substitution whenever either a repair OR a late/ARQ source
//!   packet arrives.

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

    #[inline]
    pub fn encode_prefix_16(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..2].copy_from_slice(&self.payload_len.to_be_bytes());
        out[2..6].copy_from_slice(&self.frame_id.to_be_bytes());
        out[6..8].copy_from_slice(&self.frag_idx.to_be_bytes());
        out[8..10].copy_from_slice(&self.frag_count.to_be_bytes());
        out[10..14].copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[14] = self.flags;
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
    let mut srcs = [const { MaybeUninit::<(SourceMeta, &'a [u8])>::uninit() }; MAX_WINDOW];
    let mut max_pay = 0usize;
    for (i, slot) in srcs[..w].iter_mut().enumerate() {
        let (meta, pay) = get_src(win_base.wrapping_add(i as u32))?;
        let plen = meta.payload_len as usize;
        if plen > MAX_PAYLOAD_LEN || plen > pay.len() {
            return None;
        }
        max_pay = max_pay.max(plen);
        slot.write((meta, &pay[..plen]));
    }
    let sym_len = META_PREFIX_LEN + max_pay;
    if out.len() < sym_len {
        return None;
    }
    let sym = &mut out[..sym_len];
    let pay_out = &mut sym[META_PREFIX_LEN..];

    let mut pref_acc = [0u8; 16];
    let mut i = 0usize;
    if w >= 4 {
        // SAFETY: Every element in `srcs[..w]` was written in the loop above.
        let (m0, p0) = unsafe { srcs[0].assume_init() };
        let (m1, p1) = unsafe { srcs[1].assume_init() };
        let (m2, p2) = unsafe { srcs[2].assume_init() };
        let (m3, p3) = unsafe { srcs[3].assume_init() };
        let (c0, c1, c2, c3) = (
            coeff_for(seed, 0),
            coeff_for(seed, 1),
            coeff_for(seed, 2),
            coeff_for(seed, 3),
        );
        gf256::mul_add_16(&mut pref_acc, &m0.encode_prefix_16(), c0);
        gf256::mul_add_16(&mut pref_acc, &m1.encode_prefix_16(), c1);
        gf256::mul_add_16(&mut pref_acc, &m2.encode_prefix_16(), c2);
        gf256::mul_add_16(&mut pref_acc, &m3.encode_prefix_16(), c3);
        let min_l = p0.len().min(p1.len()).min(p2.len()).min(p3.len());
        gf256::mul_copy_4(&mut pay_out[..min_l], p0, c0, p1, c1, p2, c2, p3, c3);
        if min_l < max_pay {
            pay_out[min_l..].fill(0);
            for (p, c) in [(p0, c0), (p1, c1), (p2, c2), (p3, c3)] {
                if p.len() > min_l {
                    gf256::mul_add(&mut pay_out[min_l..p.len()], &p[min_l..], c);
                }
            }
        }
        i = 4;
        while i + 4 <= w {
            let (m0, p0) = unsafe { srcs[i].assume_init() };
            let (m1, p1) = unsafe { srcs[i + 1].assume_init() };
            let (m2, p2) = unsafe { srcs[i + 2].assume_init() };
            let (m3, p3) = unsafe { srcs[i + 3].assume_init() };
            let (c0, c1, c2, c3) = (
                coeff_for(seed, i as u16),
                coeff_for(seed, (i + 1) as u16),
                coeff_for(seed, (i + 2) as u16),
                coeff_for(seed, (i + 3) as u16),
            );
            gf256::mul_add_16(&mut pref_acc, &m0.encode_prefix_16(), c0);
            gf256::mul_add_16(&mut pref_acc, &m1.encode_prefix_16(), c1);
            gf256::mul_add_16(&mut pref_acc, &m2.encode_prefix_16(), c2);
            gf256::mul_add_16(&mut pref_acc, &m3.encode_prefix_16(), c3);
            let min_l = p0.len().min(p1.len()).min(p2.len()).min(p3.len());
            gf256::mul_add_4(&mut pay_out[..min_l], p0, c0, p1, c1, p2, c2, p3, c3);
            if (p0.len() | p1.len() | p2.len() | p3.len()) != min_l {
                for (p, c) in [(p0, c0), (p1, c1), (p2, c2), (p3, c3)] {
                    if p.len() > min_l {
                        gf256::mul_add(&mut pay_out[min_l..p.len()], &p[min_l..], c);
                    }
                }
            }
            i += 4;
        }
    }
    while i < w {
        // SAFETY: Every element in `srcs[..w]` was written in the loop above.
        let (meta, pay) = unsafe { srcs[i].assume_init() };
        let coeff = coeff_for(seed, i as u16);
        let prefix = meta.encode_prefix_16();
        gf256::mul_add_16(&mut pref_acc, &prefix, coeff);
        if i == 0 {
            gf256::mul_copy(&mut pay_out[..pay.len()], pay, coeff);
            if pay.len() < max_pay {
                pay_out[pay.len()..].fill(0);
            }
        } else {
            gf256::mul_add(&mut pay_out[..pay.len()], pay, coeff);
        }
        i += 1;
    }
    sym[..META_PREFIX_LEN].copy_from_slice(&pref_acc[..META_PREFIX_LEN]);
    Some(sym_len)
}

/// Fused 4-way scaled subtraction of all present window sources into `pay_dst`
/// (`pay_dst[j] ^= sum_k gf_mul(src_k[j], gf_mul(c_k, scale))`) capped at `pay_dst.len()`.
///
/// # Safety
/// Every element of `present` must have been initialized.
#[inline]
unsafe fn xor_present_payload_scaled(
    pay_dst: &mut [u8],
    seed: u16,
    scale: u8,
    present: &[MaybeUninit<(u16, SourceMeta, &[u8])>],
) {
    let lim = pay_dst.len();
    let n = present.len();
    let mut i = 0usize;
    while i + 4 <= n {
        let (i0, _, p0) = present[i].assume_init();
        let (i1, _, p1) = present[i + 1].assume_init();
        let (i2, _, p2) = present[i + 2].assume_init();
        let (i3, _, p3) = present[i + 3].assume_init();
        let (c0, c1, c2, c3) = (
            gf256::mul(coeff_for(seed, i0), scale),
            gf256::mul(coeff_for(seed, i1), scale),
            gf256::mul(coeff_for(seed, i2), scale),
            gf256::mul(coeff_for(seed, i3), scale),
        );
        let l0 = p0.len().min(lim);
        let l1 = p1.len().min(lim);
        let l2 = p2.len().min(lim);
        let l3 = p3.len().min(lim);
        let min_l = l0.min(l1).min(l2).min(l3);
        gf256::mul_add_4(&mut pay_dst[..min_l], p0, c0, p1, c1, p2, c2, p3, c3);
        if (l0 | l1 | l2 | l3) != min_l {
            for (p, l, c) in [(p0, l0, c0), (p1, l1, c1), (p2, l2, c2), (p3, l3, c3)] {
                if l > min_l {
                    gf256::mul_add(&mut pay_dst[min_l..l], &p[min_l..l], c);
                }
            }
        }
        i += 4;
    }
    while i < n {
        let (idx, _, pay) = present[i].assume_init();
        let l = pay.len().min(lim);
        let c = gf256::mul(coeff_for(seed, idx), scale);
        gf256::mul_add(&mut pay_dst[..l], &pay[..l], c);
        i += 1;
    }
}

/// Fused 4-way subtraction of all present window sources from `(pref_acc, pay_dst)`.
///
/// # Safety
/// Every element of `present` must have been initialized.
#[inline]
unsafe fn xor_present_sources(
    pref_acc: &mut [u8; 16],
    pay_dst: &mut [u8],
    seed: u16,
    present: &[MaybeUninit<(u16, SourceMeta, &[u8])>],
) {
    let n = present.len();
    let mut i = 0usize;
    while i + 4 <= n {
        let (i0, m0, p0) = present[i].assume_init();
        let (i1, m1, p1) = present[i + 1].assume_init();
        let (i2, m2, p2) = present[i + 2].assume_init();
        let (i3, m3, p3) = present[i + 3].assume_init();
        let (c0, c1, c2, c3) = (
            coeff_for(seed, i0),
            coeff_for(seed, i1),
            coeff_for(seed, i2),
            coeff_for(seed, i3),
        );
        gf256::mul_add_16(pref_acc, &m0.encode_prefix_16(), c0);
        gf256::mul_add_16(pref_acc, &m1.encode_prefix_16(), c1);
        gf256::mul_add_16(pref_acc, &m2.encode_prefix_16(), c2);
        gf256::mul_add_16(pref_acc, &m3.encode_prefix_16(), c3);
        let min_l = p0.len().min(p1.len()).min(p2.len()).min(p3.len());
        gf256::mul_add_4(&mut pay_dst[..min_l], p0, c0, p1, c1, p2, c2, p3, c3);
        if (p0.len() | p1.len() | p2.len() | p3.len()) != min_l {
            for (p, c) in [(p0, c0), (p1, c1), (p2, c2), (p3, c3)] {
                if p.len() > min_l {
                    gf256::mul_add(&mut pay_dst[min_l..p.len()], &p[min_l..], c);
                }
            }
        }
        i += 4;
    }
    while i < n {
        let (idx, meta, pay) = present[i].assume_init();
        let c = coeff_for(seed, idx);
        gf256::mul_add_16(pref_acc, &meta.encode_prefix_16(), c);
        gf256::mul_add(&mut pay_dst[..pay.len()], pay, c);
        i += 1;
    }
}

/// One active sparse row in the Gaussian elimination table.
///
/// Invariant: `terms` is sorted by ascending sequence number (relative to the
/// active window), all coefficients are non-zero, and `terms[0].1 == 1` once
/// inserted into `pivots`.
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

    /// Eliminates `other` (multiplied by `factor`) from `self`:
    /// `self ^= factor * other`.
    fn xor_scaled(&mut self, other: &Equation, factor: u8, scratch: &mut Vec<(u32, u8)>) {
        if factor == 0 {
            return;
        }
        if other.data.len() > self.data.len() {
            self.data.resize(other.data.len(), 0);
        }
        gf256::mul_add(&mut self.data, &other.data, factor);

        // Merge sorted sparse term vectors.
        scratch.clear();
        let (mut i, mut j) = (0usize, 0usize);
        while i < self.terms.len() && j < other.terms.len() {
            let (sa, ca) = self.terms[i];
            let (sb, cb) = other.terms[j];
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
                let c = gf256::mul(cb, factor);
                if c != 0 {
                    scratch.push((sb, c));
                }
                j += 1;
            }
        }
        while i < self.terms.len() {
            scratch.push(self.terms[i]);
            i += 1;
        }
        while j < other.terms.len() {
            let (sb, cb) = other.terms[j];
            let c = gf256::mul(cb, factor);
            if c != 0 {
                scratch.push((sb, c));
            }
            j += 1;
        }
        std::mem::swap(&mut self.terms, scratch);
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

    #[inline]
    fn contains_seq(&self, seq: u32) -> bool {
        self.find_term(seq).is_some()
    }

    /// Finds and removes `seq`, returning its coefficient if present.
    #[inline]
    fn take_term(&mut self, seq: u32) -> Option<u8> {
        let pos = self.find_term(seq)?;
        Some(self.terms.remove(pos).1)
    }
}

/// On-the-fly sliding-window RLNC decoder with zero-alloc buffer recycling.
pub struct FecDecoder {
    /// Active pivot rows keyed by their leading missing sequence number.
    /// Keys are stored as `u64` monotonic offsets or wrapped `u32` (ordered
    /// via `BTreeMap` using relative unwrapped key `u64` so wrap-around is exact).
    pivots: BTreeMap<u64, Equation>,
    /// Reusable spare equations to avoid per-burst heap allocation.
    spare: Vec<Equation>,
    /// Reusable merge scratch for `xor_scaled`.
    merge_scratch: Vec<(u32, u8)>,
    /// Reusable missing list for `on_repair`.
    missing_scratch: Vec<(u32, u8)>,
    /// Reusable buffer for single-missing fast path.
    fast_buf: Vec<u8>,
    /// Reusable scratch buffers to eliminate per-burst heap allocations.
    keys_scratch: Vec<u64>,
    touched_scratch: Vec<Equation>,
    cascade_queue: Vec<Equation>,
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
    pub fn new() -> Self {
        Self {
            pivots: BTreeMap::new(),
            spare: Vec::new(),
            merge_scratch: Vec::new(),
            missing_scratch: Vec::new(),
            fast_buf: Vec::new(),
            keys_scratch: Vec::new(),
            touched_scratch: Vec::new(),
            cascade_queue: Vec::new(),
            max_term_key: 0,
            unwrap_base_seq: 0,
            unwrap_base_u64: 0,
            unwrap_init: false,
            recovered_fast: 0,
            recovered_matrix: 0,
            redundant_repairs: 0,
        }
    }

    /// Pre-warms scratch buffers so hot-path bursts allocate nothing.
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
        if self.touched_scratch.capacity() < 16 {
            self.touched_scratch.reserve(16);
        }
        if self.cascade_queue.capacity() < 16 {
            self.cascade_queue.reserve(16);
        }
        if self.fast_buf.capacity() < MAX_SYMBOL_LEN {
            self.fast_buf.reserve(MAX_SYMBOL_LEN);
        }
        while self.spare.len() < 16 {
            self.spare.push(Equation::new());
        }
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

    /// Substitutes a newly arrived source packet (original or ARQ) into any
    /// pending pivot equations, triggering a domino cascade if equations
    /// become solvable. Calls `on_recovered(seq, meta, payload)` for each
    /// packet recovered.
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
        let mut keys = std::mem::take(&mut self.keys_scratch);
        keys.clear();
        for (&k, eq) in self.pivots.range(..=seq_key) {
            if eq.contains_seq(seq) {
                keys.push(k);
            }
        }
        if keys.is_empty() {
            self.keys_scratch = keys;
            return 0;
        }

        let mut prefix = [0u8; META_PREFIX_LEN];
        meta.encode_prefix(&mut prefix);
        let plen = (meta.payload_len as usize).min(payload.len());

        let mut touched = std::mem::take(&mut self.touched_scratch);
        touched.clear();
        for &k in &keys {
            if let Some(mut eq) = self.pivots.remove(&k) {
                if let Some(c) = eq.take_term(seq) {
                    if eq.data.len() < META_PREFIX_LEN + plen {
                        eq.data.resize(META_PREFIX_LEN + plen, 0);
                    }
                    gf256::mul_add(&mut eq.data[..META_PREFIX_LEN], &prefix, c);
                    gf256::mul_add(
                        &mut eq.data[META_PREFIX_LEN..META_PREFIX_LEN + plen],
                        &payload[..plen],
                        c,
                    );
                }
                touched.push(eq);
            }
        }
        keys.clear();
        self.keys_scratch = keys;

        let mut recovered = 0usize;
        for eq in touched.drain(..) {
            recovered += self.insert_and_cascade(eq, &mut on_recovered);
        }
        self.touched_scratch = touched;
        if self.pivots.is_empty() {
            self.max_term_key = 0;
        }
        recovered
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
        mut on_recovered: R,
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
            self.missing_scratch.push((seq, coeff_for(seed, i as u16)));
        }

        // Fast path #1: 0 missing packets -> drop in O(1), zero GF ops!
        if self.missing_scratch.is_empty() {
            self.redundant_repairs += 1;
            return 0;
        }

        // Fast path #2: exactly 1 missing packet -> instant single-pass O(1) recovery!
        // Decode 15-byte SourceMeta first and fuse `inv_c` into the initial `mul_copy`
        // and source coefficients so we skip the entire second 1,316 B `mul_assign` pass!
        if self.missing_scratch.len() == 1 {
            let (miss_seq, miss_coeff) = self.missing_scratch[0];
            let mut pref_acc = [0u8; 16];
            pref_acc[..META_PREFIX_LEN].copy_from_slice(&symbol[..META_PREFIX_LEN]);
            for item in &present[..present_len] {
                let (idx, m, _) = unsafe { item.assume_init() };
                gf256::mul_add_16(&mut pref_acc, &m.encode_prefix_16(), coeff_for(seed, idx));
            }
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
            self.fast_buf.resize(plen, 0);
            gf256::mul_copy(
                &mut self.fast_buf[..plen],
                &symbol[META_PREFIX_LEN..META_PREFIX_LEN + plen],
                inv,
            );
            // SAFETY: Every element in `present[..present_len]` was written above.
            unsafe {
                xor_present_payload_scaled(
                    &mut self.fast_buf[..plen],
                    seed,
                    inv,
                    &present[..present_len],
                );
            }
            self.recovered_fast += 1;
            if self.pivots.is_empty() {
                on_recovered(miss_seq, meta, &self.fast_buf[..plen]);
                return 1;
            }
            let mut eq = self.take_eq();
            eq.data.extend_from_slice(&self.fast_buf[..plen]);
            on_recovered(miss_seq, meta, &eq.data[..plen]);
            let total = 1 + self.on_source_received(miss_seq, meta, &eq.data[..plen], on_recovered);
            self.recycle(eq);
            return total;
        }

        // General burst path (k >= 2 missing): build reduced equation and solve.
        if self.pivots.len() >= MAX_PIVOTS {
            return 0;
        }
        let mut eq = self.take_eq();
        eq.terms.extend_from_slice(&self.missing_scratch);
        eq.data.extend_from_slice(symbol);
        let mut pref_acc = [0u8; 16];
        pref_acc[..META_PREFIX_LEN].copy_from_slice(&symbol[..META_PREFIX_LEN]);
        // SAFETY: Every element in `present[..present_len]` was written above.
        unsafe {
            xor_present_sources(
                &mut pref_acc,
                &mut eq.data[META_PREFIX_LEN..],
                seed,
                &present[..present_len],
            );
        }
        eq.data[..META_PREFIX_LEN].copy_from_slice(&pref_acc[..META_PREFIX_LEN]);
        self.insert_and_cascade(eq, &mut on_recovered)
    }

    fn insert_and_cascade<R>(&mut self, eq: Equation, on_recovered: &mut R) -> usize
    where
        R: FnMut(u32, SourceMeta, &[u8]),
    {
        let mut recovered = 0usize;
        let mut queue = std::mem::take(&mut self.cascade_queue);
        queue.clear();
        queue.push(eq);

        while let Some(mut cur) = queue.pop() {
            // Forward-eliminate against existing pivots.
            while let Some(piv_seq) = cur.pivot() {
                let key = self.unwrap_seq(piv_seq);
                if let Some(existing) = self.pivots.get(&key) {
                    let factor = cur.terms[0].1;
                    let mut scratch = std::mem::take(&mut self.merge_scratch);
                    cur.xor_scaled(existing, factor, &mut scratch);
                    self.merge_scratch = scratch;
                } else {
                    break;
                }
            }
            if cur.terms.is_empty() {
                self.redundant_repairs += 1;
                self.recycle(cur);
                continue;
            }
            cur.normalize();

            // Check if this equation itself is already solved (1 unknown)!
            if cur.terms.len() == 1 {
                let solved_seq = cur.terms[0].0;
                if let Some(meta) = SourceMeta::decode_prefix(&cur.data) {
                    let plen = meta.payload_len as usize;
                    if meta.frag_idx < meta.frag_count
                        && META_PREFIX_LEN + plen <= cur.data.len()
                        && plen <= MAX_PAYLOAD_LEN
                    {
                        self.recovered_matrix += 1;
                        recovered += 1;
                        on_recovered(
                            solved_seq,
                            meta,
                            &cur.data[META_PREFIX_LEN..META_PREFIX_LEN + plen],
                        );
                        // Substitute solved_seq into all remaining pivots!
                        let solved_key = self.unwrap_seq(solved_seq);
                        let mut keys = std::mem::take(&mut self.keys_scratch);
                        keys.clear();
                        for (&k, e) in self.pivots.range(..=solved_key) {
                            if e.contains_seq(solved_seq) {
                                keys.push(k);
                            }
                        }
                        for &k in &keys {
                            if let Some(mut other) = self.pivots.remove(&k) {
                                if let Some(c) = other.take_term(solved_seq) {
                                    let len = META_PREFIX_LEN + plen;
                                    if other.data.len() < len {
                                        other.data.resize(len, 0);
                                    }
                                    gf256::mul_add(&mut other.data[..len], &cur.data[..len], c);
                                }
                                queue.push(other);
                            }
                        }
                        keys.clear();
                        self.keys_scratch = keys;
                    }
                }
                self.recycle(cur);
                continue;
            }

            // Back-substitute this new pivot into any earlier pivot equations
            // that contain `new_piv` (maintaining reduced row-echelon form!).
            let new_piv = cur.terms[0].0;
            let new_key = self.unwrap_seq(new_piv);
            let mut earlier_keys = std::mem::take(&mut self.keys_scratch);
            earlier_keys.clear();
            for (&k, e) in self.pivots.range(..new_key) {
                if e.contains_seq(new_piv) {
                    earlier_keys.push(k);
                }
            }
            for &k in &earlier_keys {
                if let Some(mut earlier) = self.pivots.remove(&k) {
                    if let Some(pos) = earlier.find_term(new_piv) {
                        let factor = earlier.terms[pos].1;
                        let mut scratch = std::mem::take(&mut self.merge_scratch);
                        earlier.xor_scaled(&cur, factor, &mut scratch);
                        self.merge_scratch = scratch;
                    }
                    queue.push(earlier);
                }
            }
            earlier_keys.clear();
            self.keys_scratch = earlier_keys;
            if self.pivots.len() < MAX_PIVOTS {
                if let Some(&(last_seq, _)) = cur.terms.last() {
                    let lk = self.unwrap_seq(last_seq);
                    if lk > self.max_term_key {
                        self.max_term_key = lk;
                    }
                }
                self.pivots.insert(new_key, cur);
            } else {
                self.recycle(cur);
            }
        }
        queue.clear();
        self.cascade_queue = queue;
        if self.pivots.is_empty() {
            self.max_term_key = 0;
        }
        recovered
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
