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
    // Every advertised coefficient must have a corresponding source.
    let mut max_pay = 0;
    for i in 0..w {
        let (meta, pay) = get_src(win_base.wrapping_add(i as u32))?;
        let plen = meta.payload_len as usize;
        if plen > MAX_PAYLOAD_LEN || plen > pay.len() {
            return None;
        }
        max_pay = max_pay.max(plen);
    }
    let sym_len = META_PREFIX_LEN + max_pay;
    if out.len() < sym_len {
        return None;
    }
    let sym = &mut out[..sym_len];
    sym.fill(0);

    let mut prefix = [0u8; META_PREFIX_LEN];
    for i in 0..w {
        let seq = win_base.wrapping_add(i as u32);
        let (meta, pay) = get_src(seq)?;
        if meta.payload_len as usize > pay.len().min(max_pay) {
            return None;
        }
        let coeff = coeff_for(seed, i as u16);
        let plen = (meta.payload_len as usize).min(pay.len());
        meta.encode_prefix(&mut prefix);
        gf256::mul_add(&mut sym[..META_PREFIX_LEN], &prefix, coeff);
        gf256::mul_add(
            &mut sym[META_PREFIX_LEN..META_PREFIX_LEN + plen],
            &pay[..plen],
            coeff,
        );
    }
    Some(sym_len)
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

    /// Finds and removes `seq`, returning its coefficient if present.
    fn take_term(&mut self, seq: u32) -> Option<u8> {
        let pos = self.terms.iter().position(|&(s, _)| s == seq)?;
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
            merge_scratch: Vec::with_capacity(32),
            missing_scratch: Vec::with_capacity(32),
            fast_buf: Vec::new(),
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
        let mut to_remove = Vec::new();
        for &k in self.pivots.keys() {
            if k < min_key {
                to_remove.push(k);
            } else {
                break;
            }
        }
        for k in to_remove {
            if let Some(eq) = self.pivots.remove(&k) {
                self.recycle(eq);
            }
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
        let mut prefix = [0u8; META_PREFIX_LEN];
        meta.encode_prefix(&mut prefix);
        let plen = (meta.payload_len as usize).min(payload.len());

        // Find all pivots referencing `seq` and substitute it out.
        let mut touched: Vec<Equation> = Vec::new();
        let keys: Vec<u64> = self.pivots.keys().copied().collect();
        for k in keys {
            let has = self
                .pivots
                .get(&k)
                .is_some_and(|eq| eq.terms.iter().any(|&(s, _)| s == seq));
            if has {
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
        }
        if touched.is_empty() {
            return 0;
        }
        let mut recovered = 0usize;
        for eq in touched {
            recovered += self.insert_and_cascade(eq, &mut on_recovered);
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

        // Fast pass: identify which sequences in the window are missing.
        self.missing_scratch.clear();
        for i in 0..w {
            let seq = win_base.wrapping_add(i as u32);
            if let Some((m, p)) = get_src(seq) {
                if m.payload_len as usize > p.len().min(symbol.len() - META_PREFIX_LEN) {
                    return 0;
                }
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

        // Fast path #2: exactly 1 missing packet -> instant O(1) recovery!
        if self.missing_scratch.len() == 1 {
            let (miss_seq, miss_coeff) = self.missing_scratch[0];
            self.fast_buf.clear();
            self.fast_buf.extend_from_slice(symbol);
            let mut prefix = [0u8; META_PREFIX_LEN];
            for i in 0..w {
                let seq = win_base.wrapping_add(i as u32);
                if seq == miss_seq {
                    continue;
                }
                if let Some((meta, pay)) = get_src(seq) {
                    let c = coeff_for(seed, i as u16);
                    let plen = (meta.payload_len as usize).min(pay.len());
                    meta.encode_prefix(&mut prefix);
                    gf256::mul_add(&mut self.fast_buf[..META_PREFIX_LEN], &prefix, c);
                    if META_PREFIX_LEN + plen <= self.fast_buf.len() {
                        gf256::mul_add(
                            &mut self.fast_buf[META_PREFIX_LEN..META_PREFIX_LEN + plen],
                            &pay[..plen],
                            c,
                        );
                    }
                }
            }
            let inv = gf256::inv(miss_coeff);
            gf256::mul_assign(&mut self.fast_buf, inv);
            let Some(meta) = SourceMeta::decode_prefix(&self.fast_buf) else {
                return 0;
            };
            let plen = meta.payload_len as usize;
            if meta.frag_idx >= meta.frag_count
                || META_PREFIX_LEN + plen > self.fast_buf.len()
                || plen > MAX_PAYLOAD_LEN
            {
                return 0;
            }
            // Copy payload out of fast_buf so we can cascade into self.pivots.
            let mut eq = self.take_eq();
            eq.data
                .extend_from_slice(&self.fast_buf[..META_PREFIX_LEN + plen]);
            self.recovered_fast += 1;
            on_recovered(
                miss_seq,
                meta,
                &eq.data[META_PREFIX_LEN..META_PREFIX_LEN + plen],
            );
            let mut total = 1usize;
            if !self.pivots.is_empty() {
                total += self.on_source_received(
                    miss_seq,
                    meta,
                    &eq.data[META_PREFIX_LEN..META_PREFIX_LEN + plen],
                    on_recovered,
                );
            }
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
        let mut prefix = [0u8; META_PREFIX_LEN];
        for i in 0..w {
            let seq = win_base.wrapping_add(i as u32);
            if let Some((meta, pay)) = get_src(seq) {
                let c = coeff_for(seed, i as u16);
                let plen = (meta.payload_len as usize).min(pay.len());
                meta.encode_prefix(&mut prefix);
                gf256::mul_add(&mut eq.data[..META_PREFIX_LEN], &prefix, c);
                if META_PREFIX_LEN + plen <= eq.data.len() {
                    gf256::mul_add(
                        &mut eq.data[META_PREFIX_LEN..META_PREFIX_LEN + plen],
                        &pay[..plen],
                        c,
                    );
                }
            }
        }
        self.insert_and_cascade(eq, &mut on_recovered)
    }

    fn insert_and_cascade<R>(&mut self, eq: Equation, on_recovered: &mut R) -> usize
    where
        R: FnMut(u32, SourceMeta, &[u8]),
    {
        let mut recovered = 0usize;
        let mut queue = Vec::new();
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
                        let keys: Vec<u64> = self.pivots.keys().copied().collect();
                        for k in keys {
                            let has = self
                                .pivots
                                .get(&k)
                                .is_some_and(|e| e.terms.iter().any(|&(s, _)| s == solved_seq));
                            if has {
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
                        }
                    }
                }
                self.recycle(cur);
                continue;
            }

            // Back-substitute this new pivot into any earlier pivot equations
            // that contain `new_piv` (maintaining reduced row-echelon form!).
            let new_piv = cur.terms[0].0;
            let new_key = self.unwrap_seq(new_piv);
            let earlier_keys: Vec<u64> = self
                .pivots
                .range(..new_key)
                .filter_map(|(&k, e)| e.terms.iter().any(|&(s, _)| s == new_piv).then_some(k))
                .collect();
            for k in earlier_keys {
                if let Some(mut earlier) = self.pivots.remove(&k) {
                    if let Some(&(_, factor)) = earlier.terms.iter().find(|&&(s, _)| s == new_piv) {
                        let mut scratch = std::mem::take(&mut self.merge_scratch);
                        earlier.xor_scaled(&cur, factor, &mut scratch);
                        self.merge_scratch = scratch;
                    }
                    queue.push(earlier);
                }
            }
            if self.pivots.len() < MAX_PIVOTS {
                self.pivots.insert(new_key, cur);
            } else {
                self.recycle(cur);
            }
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
