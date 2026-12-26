//! Compact, zero-allocation big-endian wire codec for `wavey-rt` v1.
//!
//! - Common header: **16 bytes** (`V=1`, `Type`, `Flags`, `PathId`,
//!   `PayloadLen`, `ConnId`, `Seq`, `TimestampUs`).
//! - `SourceData` header: **24 bytes** (+ `frame_id`, `frag_idx`, `frag_count`).
//! - `CodedRepair` header: **24 bytes** (+ `win_base`, `win_len`, `seed`).
//! - `Feedback`: cumulative ACK + 64-bit SACK bitmap + loss/burst telemetry +
//!   up to 64 NAK ranges in one UDP datagram.

use crate::fec::SourceMeta;

/// Protocol version (2-bit field in byte 0).
pub const VERSION: u8 = 1;
/// Common header size in bytes.
pub const COMMON_HDR_LEN: usize = 16;
/// Full header size for `SourceData` and `CodedRepair`.
pub const MEDIA_HDR_LEN: usize = 24;
/// Maximum payload bytes in a `SourceData` packet (default 1316 for MPEG-TS,
/// up to 1432 for raw NAL/OBU frames inside a 1500-byte Ethernet MTU).
pub const DEFAULT_MTU_PAYLOAD: usize = 1316;
/// Maximum NAK ranges packed into a single `Feedback` packet.
pub const MAX_FEEDBACK_NAKS: usize = 64;

/// Media priority embedded in `SourceData` flags (bits 1..2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Priority {
    /// Non-reference video frame (e.g. disposable B-frame).
    NonRef = 0,
    /// Reference video frame (P-frame / referenced B-frame).
    #[default]
    Ref = 1,
    /// Keyframe / IDR / CRA (random-access point).
    Idr = 2,
    /// Audio / metadata (highest priority, smallest bitrate).
    Audio = 3,
}

impl Priority {
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0x03 {
            0 => Self::NonRef,
            1 => Self::Ref,
            2 => Self::Idr,
            _ => Self::Audio,
        }
    }

    #[inline]
    pub const fn to_flags(self, retransmitted: bool) -> u8 {
        ((self as u8) << 1) | (retransmitted as u8)
    }

    #[inline]
    pub const fn from_flags(flags: u8) -> (Self, bool) {
        (Self::from_bits(flags >> 1), (flags & 1) != 0)
    }
}

/// 3-bit packet type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    SourceData = 0,
    CodedRepair = 1,
    Feedback = 2,
    Handshake = 3,
    PathProbe = 4,
    Close = 5,
}

impl PacketType {
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::SourceData),
            1 => Some(Self::CodedRepair),
            2 => Some(Self::Feedback),
            3 => Some(Self::Handshake),
            4 => Some(Self::PathProbe),
            5 => Some(Self::Close),
            _ => None,
        }
    }
}

/// Decoded 16-byte common header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommonHeader {
    pub pkt_type: PacketType,
    pub flags: u8,
    pub path_id: u8,
    pub payload_len: u16,
    pub conn_id: u32,
    pub seq: u32,
    pub timestamp_us: u32,
}

/// Bit 0 of the flags in the first word of a header ([`CommonHeader::words`]): in
/// `SourceData` the retransmit bit, which is not authenticated.
const FLAG_0: u64 = 1 << 56;
/// The path in that word.
const PATH_SHIFT: u32 = 48;

/// Two 32-bit fields as one word of a header, `a` first on the wire.
#[inline(always)]
const fn word(a: u32, b: u32) -> u64 {
    (a as u64) << 32 | b as u64
}

/// Two 16-bit fields as half a word, `a` first on the wire.
#[inline(always)]
const fn half(a: u16, b: u16) -> u32 {
    (a as u32) << 16 | b as u32
}

/// Writes the words of a header, or of the associated data made of it, each with
/// one store.
///
/// The cipher loads its associated data right after it was written, and in larger
/// pieces than a header has fields. A processor passes what is still in its store
/// buffer on to a load only if a single store wrote all of it; otherwise the load
/// waits until the stores have left the core, 50 to 100 cycles on Zen 5. So a
/// header is put together in registers, and the cipher's copy is made from those
/// and not read back from the datagram.
///
/// This and what makes the words is `inline(always)`. Where the compiler left one
/// of them a function of its own, the header lay in memory after all, field by
/// field, was copied in larger pieces, and every datagram took 40 to 60 cycles more
/// than before.
#[inline(always)]
fn put_words(out: &mut [u8], words: &[u64]) {
    for (bytes, word) in out.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *bytes = word.to_be_bytes();
    }
}

/// The associated data made of a header's words, for a datagram that leaves on `path`.
#[inline(always)]
fn aad_on([first, second, third]: [u64; 3], path: u8) -> [u8; MEDIA_HDR_LEN] {
    let first = first & !(0xff << PATH_SHIFT) | u64::from(path) << PATH_SHIFT;
    let mut aad = [0; MEDIA_HDR_LEN];
    put_words(&mut aad, &[first, second, third]);
    aad
}

impl CommonHeader {
    /// The header as big-endian words.
    #[inline(always)]
    fn words(&self) -> [u64; 2] {
        let first = (VERSION << 6) | ((self.pkt_type as u8) << 3) | (self.flags & 0x07);
        let start = half(u16::from_be_bytes([first, self.path_id]), self.payload_len);
        [word(start, self.conn_id), word(self.seq, self.timestamp_us)]
    }

    #[inline(always)]
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        put_words(out.get_mut(..COMMON_HDR_LEN)?, &self.words());
        Some(COMMON_HDR_LEN)
    }

    #[inline]
    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < COMMON_HDR_LEN {
            return None;
        }
        let b0 = buf[0];
        if (b0 >> 6) != VERSION {
            return None;
        }
        let pkt_type = PacketType::from_u8((b0 >> 3) & 0x07)?;
        Some(Self {
            pkt_type,
            flags: b0 & 0x07,
            path_id: buf[1],
            payload_len: u16::from_be_bytes([buf[2], buf[3]]),
            conn_id: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            seq: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            timestamp_us: u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
        })
    }

    /// Fast 4-byte peek of `conn_id` for O(1) Engine slab demux without full decode.
    #[inline]
    pub fn peek_conn_id(buf: &[u8]) -> Option<u32> {
        if buf.len() < COMMON_HDR_LEN || (buf[0] >> 6) != VERSION {
            return None;
        }
        Some(u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]))
    }
}

/// Decoded 24-byte `SourceData` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceHeader {
    pub common: CommonHeader,
    pub frame_id: u32,
    pub frag_idx: u16,
    pub frag_count: u16,
}

impl SourceHeader {
    /// The header as big-endian words.
    #[inline(always)]
    fn words(&self) -> [u64; 3] {
        let [a, b] = self.common.words();
        [a, b, word(self.frame_id, half(self.frag_idx, self.frag_count))]
    }

    #[inline(always)]
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        put_words(out.get_mut(..MEDIA_HDR_LEN)?, &self.words());
        Some(MEDIA_HDR_LEN)
    }

    /// The associated data of the datagram with this header that leaves on `path`:
    /// the retransmit bit is not authenticated.
    #[inline(always)]
    pub(crate) fn aad(&self, path: u8) -> [u8; MEDIA_HDR_LEN] {
        let [first, second, third] = self.words();
        aad_on([first & !FLAG_0, second, third], path)
    }

    #[inline]
    pub fn decode_with_common(common: CommonHeader, buf: &[u8]) -> Option<Self> {
        if buf.len() < MEDIA_HDR_LEN {
            return None;
        }
        Some(Self {
            common,
            frame_id: u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]),
            frag_idx: u16::from_be_bytes([buf[20], buf[21]]),
            frag_count: u16::from_be_bytes([buf[22], buf[23]]),
        })
    }

    #[inline]
    pub fn to_source_meta(&self) -> SourceMeta {
        SourceMeta {
            payload_len: self.common.payload_len,
            frame_id: self.frame_id,
            frag_idx: self.frag_idx,
            frag_count: self.frag_count,
            timestamp_us: self.common.timestamp_us,
            flags: self.common.flags & !1, // strip rexmit bit for canonical coding
        }
    }

    #[inline]
    pub fn priority(&self) -> Priority {
        Priority::from_flags(self.common.flags).0
    }

    #[inline]
    pub fn is_retransmitted(&self) -> bool {
        (self.common.flags & 1) != 0
    }
}

/// Decoded 24-byte `CodedRepair` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepairHeader {
    pub common: CommonHeader,
    pub win_base: u32,
    pub win_len: u16,
    pub seed: u16,
}

impl RepairHeader {
    /// The header as big-endian words.
    #[inline(always)]
    fn words(&self) -> [u64; 3] {
        let [a, b] = self.common.words();
        [a, b, word(self.win_base, half(self.win_len, self.seed))]
    }

    #[inline(always)]
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        put_words(out.get_mut(..MEDIA_HDR_LEN)?, &self.words());
        Some(MEDIA_HDR_LEN)
    }

    /// The associated data of the datagram with this header that leaves on `path`.
    #[inline(always)]
    pub(crate) fn aad(&self, path: u8) -> [u8; MEDIA_HDR_LEN] {
        aad_on(self.words(), path)
    }

    #[inline]
    pub fn decode_with_common(common: CommonHeader, buf: &[u8]) -> Option<Self> {
        if buf.len() < MEDIA_HDR_LEN {
            return None;
        }
        Some(Self {
            common,
            win_base: u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]),
            win_len: u16::from_be_bytes([buf[20], buf[21]]),
            seed: u16::from_be_bytes([buf[22], buf[23]]),
        })
    }

    #[inline]
    pub fn is_reactive(&self) -> bool {
        (self.common.flags & 1) != 0
    }
}

/// Combined receiver feedback payload (ACK + 64-bit SACK + telemetry + NAKs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Feedback {
    /// Highest contiguous sequence delivered/held (`contig`, next expected).
    pub ack_seq: u32,
    /// Echoed sender timestamp from the triggering packet (for instant RTT).
    pub echo_ts_us: u32,
    /// Receiver hold delay (µs) between receiving the echoed packet and
    /// sending this feedback (subtracted by sender for exact RTT).
    pub echo_delay_us: u32,
    /// 64-bit SACK bitmap for `ack_seq + 1 ..= ack_seq + 64`.
    pub sack_bits: u64,
    /// Receiver's measured packet loss rate (parts per million, 0..=1_000_000).
    pub loss_ppm: u32,
    /// Receiver's measured mean burst length (fixed-point 8.8: 256 = 1.0).
    pub burst_fp8: u16,
    /// Available receive buffer slots.
    pub avail_slots: u16,
    /// Missing sequence ranges `(first, last)` inclusive.
    pub naks: Vec<(u32, u32)>,
}

/// Fixed body bytes before NAK range list inside a `Feedback` payload.
const FEEDBACK_FIXED_LEN: usize = 28;

impl Feedback {
    /// Encodes a `Feedback` payload directly from fields + NAK slice without
    /// allocating a temporary `Vec<(u32, u32)>`.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_parts(
        ack_seq: u32,
        echo_ts_us: u32,
        echo_delay_us: u32,
        sack_bits: u64,
        loss_ppm: u32,
        burst_fp8: u16,
        avail_slots: u16,
        naks: &[(u32, u32)],
        out: &mut [u8],
    ) -> Option<usize> {
        let count = naks.len().min(MAX_FEEDBACK_NAKS);
        let need = FEEDBACK_FIXED_LEN + count * 8;
        if out.len() < need {
            return None;
        }
        out[0..4].copy_from_slice(&ack_seq.to_be_bytes());
        out[4..8].copy_from_slice(&echo_ts_us.to_be_bytes());
        out[8..12].copy_from_slice(&echo_delay_us.to_be_bytes());
        out[12..20].copy_from_slice(&sack_bits.to_be_bytes());
        out[20..24].copy_from_slice(&loss_ppm.to_be_bytes());
        out[24..26].copy_from_slice(&burst_fp8.to_be_bytes());
        out[26..28].copy_from_slice(&avail_slots.to_be_bytes());
        let mut off = FEEDBACK_FIXED_LEN;
        for &(lo, hi) in &naks[..count] {
            out[off..off + 4].copy_from_slice(&lo.to_be_bytes());
            out[off + 4..off + 8].copy_from_slice(&hi.to_be_bytes());
            off += 8;
        }
        Some(need)
    }

    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        Self::encode_parts(
            self.ack_seq,
            self.echo_ts_us,
            self.echo_delay_us,
            self.sack_bits,
            self.loss_ppm,
            self.burst_fp8,
            self.avail_slots,
            &self.naks,
            out,
        )
    }

    /// Decodes into an owned `Feedback` (allocates when NAK ranges are
    /// present; [`FeedbackView::decode`] does not).
    pub fn decode(buf: &[u8]) -> Option<Self> {
        FeedbackView::decode(buf).map(|v| v.to_feedback())
    }
}

/// A decoded `Feedback` payload that borrows its NAK ranges from the datagram
/// instead of collecting them: the fixed fields are parsed, the ranges are
/// read on iteration. Accepts exactly what [`Feedback::decode`] accepts and
/// yields the same values, without allocating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeedbackView<'a> {
    /// See [`Feedback::ack_seq`].
    pub ack_seq: u32,
    /// See [`Feedback::echo_ts_us`].
    pub echo_ts_us: u32,
    /// See [`Feedback::echo_delay_us`].
    pub echo_delay_us: u32,
    /// See [`Feedback::sack_bits`].
    pub sack_bits: u64,
    /// See [`Feedback::loss_ppm`].
    pub loss_ppm: u32,
    /// See [`Feedback::burst_fp8`].
    pub burst_fp8: u16,
    /// See [`Feedback::avail_slots`].
    pub avail_slots: u16,
    /// The encoded NAK ranges: 8 bytes each, at most `MAX_FEEDBACK_NAKS`.
    naks: &'a [[u8; 8]],
}

impl<'a> FeedbackView<'a> {
    /// Parses a `Feedback` payload. `None` if it is shorter than the fixed
    /// part or the rest is not a whole number of 8-byte ranges. Ranges beyond
    /// `MAX_FEEDBACK_NAKS` are ignored, as in [`Feedback::decode`].
    #[inline]
    pub fn decode(buf: &'a [u8]) -> Option<Self> {
        let (fixed, rest) = buf.split_first_chunk::<FEEDBACK_FIXED_LEN>()?;
        let (ranges, partial) = rest.as_chunks::<8>();
        if !partial.is_empty() {
            return None;
        }
        let count = ranges.len().min(MAX_FEEDBACK_NAKS);
        let b = fixed;
        Some(Self {
            ack_seq: u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
            echo_ts_us: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
            echo_delay_us: u32::from_be_bytes([b[8], b[9], b[10], b[11]]),
            sack_bits: u64::from_be_bytes([
                b[12], b[13], b[14], b[15], b[16], b[17], b[18], b[19],
            ]),
            loss_ppm: u32::from_be_bytes([b[20], b[21], b[22], b[23]]),
            burst_fp8: u16::from_be_bytes([b[24], b[25]]),
            avail_slots: u16::from_be_bytes([b[26], b[27]]),
            naks: &ranges[..count],
        })
    }

    /// Number of NAK ranges carried.
    #[inline]
    pub fn nak_count(&self) -> usize {
        self.naks.len()
    }

    /// The missing sequence ranges `(first, last)` inclusive, in wire order.
    #[inline]
    pub fn naks(&self) -> NakRanges<'a> {
        NakRanges {
            ranges: self.naks.iter(),
        }
    }

    /// Collects into an owned [`Feedback`].
    pub fn to_feedback(&self) -> Feedback {
        Feedback {
            ack_seq: self.ack_seq,
            echo_ts_us: self.echo_ts_us,
            echo_delay_us: self.echo_delay_us,
            sack_bits: self.sack_bits,
            loss_ppm: self.loss_ppm,
            burst_fp8: self.burst_fp8,
            avail_slots: self.avail_slots,
            naks: self.naks().collect(),
        }
    }
}

/// Iterator over the NAK ranges of a [`FeedbackView`].
#[derive(Clone, Debug)]
pub struct NakRanges<'a> {
    ranges: std::slice::Iter<'a, [u8; 8]>,
}

impl Iterator for NakRanges<'_> {
    type Item = (u32, u32);

    #[inline]
    fn next(&mut self) -> Option<(u32, u32)> {
        let c = self.ranges.next()?;
        Some((
            u32::from_be_bytes([c[0], c[1], c[2], c[3]]),
            u32::from_be_bytes([c[4], c[5], c[6], c[7]]),
        ))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.ranges.size_hint()
    }
}

impl ExactSizeIterator for NakRanges<'_> {}

/// Handshake sub-type in `CommonHeader::flags`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum HandshakeKind {
    ClientHello = 0,
    RetryCookie = 1,
    ServerHello = 2,
    Finished = 3,
}

impl HandshakeKind {
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v & 0x07 {
            0 => Some(Self::ClientHello),
            1 => Some(Self::RetryCookie),
            2 => Some(Self::ServerHello),
            3 => Some(Self::Finished),
            _ => None,
        }
    }
}

/// Fixed hello layout. The engine stores the delivery mode in pubkey[0]
/// and the configured key confirmation tag in cookie. Other pubkey bytes
/// are reserved. See docs/PROTOCOL.md for the compatibility rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandshakePayload {
    pub pubkey: [u8; 32],
    pub cookie: [u8; 32],
    pub latency_us: u32,
    pub max_payload: u16,
    pub fec_enabled: bool,
    pub encrypted: bool,
    pub peer_conn_id: u32,
}

pub const HANDSHAKE_PAYLOAD_LEN: usize = 32 + 32 + 4 + 2 + 2 + 4;

impl HandshakePayload {
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        if out.len() < HANDSHAKE_PAYLOAD_LEN {
            return None;
        }
        out[0..32].copy_from_slice(&self.pubkey);
        out[32..64].copy_from_slice(&self.cookie);
        out[64..68].copy_from_slice(&self.latency_us.to_be_bytes());
        out[68..70].copy_from_slice(&self.max_payload.to_be_bytes());
        let caps = (self.fec_enabled as u16) | ((self.encrypted as u16) << 1);
        out[70..72].copy_from_slice(&caps.to_be_bytes());
        out[72..76].copy_from_slice(&self.peer_conn_id.to_be_bytes());
        Some(HANDSHAKE_PAYLOAD_LEN)
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < HANDSHAKE_PAYLOAD_LEN {
            return None;
        }
        let mut pubkey = [0u8; 32];
        let mut cookie = [0u8; 32];
        pubkey.copy_from_slice(&buf[0..32]);
        cookie.copy_from_slice(&buf[32..64]);
        let caps = u16::from_be_bytes([buf[70], buf[71]]);
        Some(Self {
            pubkey,
            cookie,
            latency_us: u32::from_be_bytes([buf[64], buf[65], buf[66], buf[67]]),
            max_payload: u16::from_be_bytes([buf[68], buf[69]]),
            fec_enabled: (caps & 1) != 0,
            encrypted: (caps & 2) != 0,
            peer_conn_id: u32::from_be_bytes([buf[72], buf[73], buf[74], buf[75]]),
        })
    }
}

/// Multipath probe / keepalive payload (16 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathProbePayload {
    /// Challenge token echoed back in response (`flags & 1 == 1`).
    pub token: u64,
    /// Echoed sender timestamp (µs) for per-path RTT measurement.
    pub echo_ts_us: u32,
    /// Measured path loss rate (ppm).
    pub path_loss_ppm: u32,
}

pub const PATH_PROBE_LEN: usize = 16;

impl PathProbePayload {
    #[inline]
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        if out.len() < PATH_PROBE_LEN {
            return None;
        }
        out[0..8].copy_from_slice(&self.token.to_be_bytes());
        out[8..12].copy_from_slice(&self.echo_ts_us.to_be_bytes());
        out[12..16].copy_from_slice(&self.path_loss_ppm.to_be_bytes());
        Some(PATH_PROBE_LEN)
    }

    #[inline]
    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < PATH_PROBE_LEN {
            return None;
        }
        Some(Self {
            token: u64::from_be_bytes([
                buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
            ]),
            echo_ts_us: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            path_loss_ppm: u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The headers are written in words. This is the same layout field by field, and
    /// what of it is authenticated.
    #[test]
    fn headers_have_the_bytes_of_the_wire() {
        let types = [
            PacketType::SourceData,
            PacketType::CodedRepair,
            PacketType::Feedback,
            PacketType::Handshake,
            PacketType::PathProbe,
            PacketType::Close,
        ];
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for i in 0..6000 {
            let mut next = || {
                x = (x ^ (x >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9).wrapping_add(i);
                (x >> 32) as u32
            };
            let common = CommonHeader {
                pkt_type: types[i as usize % types.len()],
                flags: next() as u8,
                path_id: next() as u8,
                payload_len: next() as u16,
                conn_id: next(),
                seq: next(),
                timestamp_us: next(),
            };
            let (frame, a, b) = (next(), next() as u16, next() as u16);
            let mut want = [0u8; MEDIA_HDR_LEN];
            want[0] = 1 << 6 | (common.pkt_type as u8) << 3 | common.flags & 7;
            want[1] = common.path_id;
            want[2..4].copy_from_slice(&common.payload_len.to_be_bytes());
            want[4..8].copy_from_slice(&common.conn_id.to_be_bytes());
            want[8..12].copy_from_slice(&common.seq.to_be_bytes());
            want[12..16].copy_from_slice(&common.timestamp_us.to_be_bytes());
            want[16..20].copy_from_slice(&frame.to_be_bytes());
            want[20..22].copy_from_slice(&a.to_be_bytes());
            want[22..24].copy_from_slice(&b.to_be_bytes());

            // Nothing is written past the header, nor anything if there is no room.
            let mut out = [0xAA; MEDIA_HDR_LEN + 8];
            assert_eq!(common.encode(&mut out[..COMMON_HDR_LEN - 1]), None);
            assert_eq!(out, [0xAA; MEDIA_HDR_LEN + 8]);
            assert_eq!(common.encode(&mut out), Some(COMMON_HDR_LEN));
            assert_eq!(out[..COMMON_HDR_LEN], want[..COMMON_HDR_LEN]);
            assert_eq!(out[COMMON_HDR_LEN..], [0xAA; MEDIA_HDR_LEN + 8 - COMMON_HDR_LEN]);

            let source = SourceHeader {
                common,
                frame_id: frame,
                frag_idx: a,
                frag_count: b,
            };
            let repair = RepairHeader {
                common,
                win_base: frame,
                win_len: a,
                seed: b,
            };
            for source_data in [true, false] {
                let encode = |out: &mut [u8]| {
                    if source_data {
                        source.encode(out)
                    } else {
                        repair.encode(out)
                    }
                };
                let mut out = [0xAA; MEDIA_HDR_LEN + 8];
                assert_eq!(encode(&mut out[..MEDIA_HDR_LEN - 1]), None);
                assert_eq!(out, [0xAA; MEDIA_HDR_LEN + 8]);
                assert_eq!(encode(&mut out), Some(MEDIA_HDR_LEN));
                assert_eq!(out[..MEDIA_HDR_LEN], want);
                assert_eq!(out[MEDIA_HDR_LEN..], [0xAA; 8]);
            }

            let path = next() as u8;
            let mut aad = want;
            aad[1] = path;
            assert_eq!(repair.aad(path), aad);
            aad[0] &= !1;
            assert_eq!(source.aad(path), aad);
        }
    }

    #[test]
    fn headers_round_trip() {
        let mut buf = [0u8; 256];
        let sh = SourceHeader {
            common: CommonHeader {
                pkt_type: PacketType::SourceData,
                flags: Priority::Idr.to_flags(true),
                path_id: 2,
                payload_len: 1316,
                conn_id: 0xDEAD_BEEF,
                seq: 42_000,
                timestamp_us: 1_234_567,
            },
            frame_id: 99,
            frag_idx: 3,
            frag_count: 14,
        };
        assert_eq!(sh.encode(&mut buf), Some(MEDIA_HDR_LEN));
        assert_eq!(CommonHeader::peek_conn_id(&buf), Some(0xDEAD_BEEF));
        let c = CommonHeader::decode(&buf).unwrap();
        let dec = SourceHeader::decode_with_common(c, &buf).unwrap();
        assert_eq!(dec, sh);
        assert_eq!(dec.priority(), Priority::Idr);
        assert!(dec.is_retransmitted());

        let fb = Feedback {
            ack_seq: 1000,
            echo_ts_us: 555_000,
            echo_delay_us: 120,
            sack_bits: 0xFFFF_0000_AAAA_5555,
            loss_ppm: 50_000,
            burst_fp8: 512,
            avail_slots: 4096,
            naks: vec![(1001, 1001), (1010, 1015)],
        };
        let n = fb.encode(&mut buf).unwrap();
        let fb2 = Feedback::decode(&buf[..n]).unwrap();
        assert_eq!(fb, fb2);
    }

    /// `Feedback::decode` as it was before it was built on `FeedbackView`.
    fn decode_reference(buf: &[u8]) -> Option<Feedback> {
        if buf.len() < FEEDBACK_FIXED_LEN {
            return None;
        }
        let rem = buf.len() - FEEDBACK_FIXED_LEN;
        if !rem.is_multiple_of(8) {
            return None;
        }
        let count = (rem / 8).min(MAX_FEEDBACK_NAKS);
        let mut naks = Vec::with_capacity(count);
        let mut off = FEEDBACK_FIXED_LEN;
        for _ in 0..count {
            let lo = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            let hi = u32::from_be_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]);
            naks.push((lo, hi));
            off += 8;
        }
        Some(Feedback {
            ack_seq: u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]),
            echo_ts_us: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            echo_delay_us: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            sack_bits: u64::from_be_bytes([
                buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
            ]),
            loss_ppm: u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]),
            burst_fp8: u16::from_be_bytes([buf[24], buf[25]]),
            avail_slots: u16::from_be_bytes([buf[26], buf[27]]),
            naks,
        })
    }

    #[test]
    fn feedback_view_accepts_and_yields_exactly_what_the_owned_decode_did() {
        // Every length from empty to past the 64-range cap, random bytes.
        let mut x = 0x1234_5678_9abc_def0u64;
        let mut buf = vec![0u8; FEEDBACK_FIXED_LEN + 70 * 8 + 9];
        for len in 0..=buf.len() {
            for b in buf.iter_mut() {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *b = x as u8;
            }
            let want = decode_reference(&buf[..len]);
            assert_eq!(Feedback::decode(&buf[..len]), want, "len {len}");
            let view = FeedbackView::decode(&buf[..len]);
            assert_eq!(view.is_some(), want.is_some(), "len {len}");
            let (Some(view), Some(want)) = (view, want) else {
                continue;
            };
            assert_eq!(view.to_feedback(), want);
            assert_eq!(view.nak_count(), want.naks.len());
            assert_eq!(view.naks().len(), want.naks.len());
            assert!(view.naks().eq(want.naks.iter().copied()));
            assert_eq!(
                (view.ack_seq, view.echo_ts_us, view.echo_delay_us, view.sack_bits),
                (want.ack_seq, want.echo_ts_us, want.echo_delay_us, want.sack_bits)
            );
            assert_eq!(
                (view.loss_ppm, view.burst_fp8, view.avail_slots),
                (want.loss_ppm, want.burst_fp8, want.avail_slots)
            );
        }
        // Accepted lengths: the fixed part plus whole ranges, capped at 64.
        assert!(FeedbackView::decode(&buf[..FEEDBACK_FIXED_LEN - 1]).is_none());
        assert_eq!(FeedbackView::decode(&buf[..FEEDBACK_FIXED_LEN]).unwrap().nak_count(), 0);
        assert!(FeedbackView::decode(&buf[..FEEDBACK_FIXED_LEN + 12]).is_none());
        let long = FeedbackView::decode(&buf[..FEEDBACK_FIXED_LEN + 70 * 8]).unwrap();
        assert_eq!(long.nak_count(), MAX_FEEDBACK_NAKS);
    }
}
