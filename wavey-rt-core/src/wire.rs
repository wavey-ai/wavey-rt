//! Compact, zero-allocation big-endian wire codec for `wavey-rt` v1.
//!
//! - Common header: **16 bytes** (`V=1`, `Type`, `Flags`, `PathId`,
//!   `PayloadLen`, `ConnId`, `Seq`, `TimestampUs`).
//! - `SourceData` header: **24 bytes** (+ `frame_id`, `frag_idx`, `frag_count`).
//! - `CodedRepair` header: **24 bytes** (+ `win_base`, `win_len`, `seed`).
//! - `Feedback`: cumulative ACK + 64-bit SACK bitmap + loss/burst telemetry +
//!   up to 64 NAK ranges in one UDP datagram.
//! - `Close`: a reason code and the end of the sender's sequence.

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

impl CommonHeader {
    #[inline]
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        if out.len() < COMMON_HDR_LEN {
            return None;
        }
        out[0] = (VERSION << 6) | ((self.pkt_type as u8) << 3) | (self.flags & 0x07);
        out[1] = self.path_id;
        out[2..4].copy_from_slice(&self.payload_len.to_be_bytes());
        out[4..8].copy_from_slice(&self.conn_id.to_be_bytes());
        out[8..12].copy_from_slice(&self.seq.to_be_bytes());
        out[12..16].copy_from_slice(&self.timestamp_us.to_be_bytes());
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
    #[inline]
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        if out.len() < MEDIA_HDR_LEN {
            return None;
        }
        self.common.encode(out)?;
        out[16..20].copy_from_slice(&self.frame_id.to_be_bytes());
        out[20..22].copy_from_slice(&self.frag_idx.to_be_bytes());
        out[22..24].copy_from_slice(&self.frag_count.to_be_bytes());
        Some(MEDIA_HDR_LEN)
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
    #[inline]
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        if out.len() < MEDIA_HDR_LEN {
            return None;
        }
        self.common.encode(out)?;
        out[16..20].copy_from_slice(&self.win_base.to_be_bytes());
        out[20..22].copy_from_slice(&self.win_len.to_be_bytes());
        out[22..24].copy_from_slice(&self.seed.to_be_bytes());
        Some(MEDIA_HDR_LEN)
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

    pub fn decode(buf: &[u8]) -> Option<Self> {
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
        Some(Self {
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
}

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

/// `Close` payload. Bit 0 of the flags marks an answer to a `Close`.
/// Later revisions can add fields after these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClosePayload {
    pub reason: u16,
    /// Sequence number after the last source packet of the sender.
    pub end_seq: u32,
}

/// Reason (2 bytes), two reserved zero bytes, and `end_seq` (4 bytes).
pub const CLOSE_PAYLOAD_LEN: usize = 8;

impl ClosePayload {
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let out = out.get_mut(..CLOSE_PAYLOAD_LEN)?;
        out[0..2].copy_from_slice(&self.reason.to_be_bytes());
        out[2..4].fill(0);
        out[4..8].copy_from_slice(&self.end_seq.to_be_bytes());
        Some(CLOSE_PAYLOAD_LEN)
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        let buf = buf.get(..CLOSE_PAYLOAD_LEN)?;
        Some(Self {
            reason: u16::from_be_bytes([buf[0], buf[1]]),
            end_seq: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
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
}
