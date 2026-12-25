//! Receive slot: 24 bytes of packet metadata per buffered sequence (the
//! payload lives in a page of the receive store, see `rcv_store`).
//!
//! An all-zero slot is an empty slot. A slot keeps its sequence number and its
//! payload after delivery, for the FEC decoder, until its block is given back
//! or the slot is written again. So "this sequence is stored in the receive
//! window" is [`Slot::present`], for a sequence that is not behind the window;
//! behind it the store's floor decides as well.
//!
//! Layout:
//! - word 0: sequence number
//! - word 1: frame id
//! - word 2: sender timestamp (µs)
//! - word 3: fragment index (low 16 bits), fragment count (high 16 bits)
//! - word 4: payload length (low 16 bits), wire flags (bits 16-23), state
//!   bits (bits 24-31)
//! - word 5: where the payload is (the store's business)

use crate::fec::SourceMeta;

pub(super) const SLOT_WORDS: usize = 6;
pub(super) type RcvSlot = [u32; SLOT_WORDS];
pub(super) const EMPTY_SLOT: RcvSlot = [0; SLOT_WORDS];

const OCCUPIED: u32 = 1 << 24;
const HAS_PAYLOAD: u32 = 1 << 25;
const FEC_RECOVERED: u32 = 1 << 26;
const RETRANSMITTED: u32 = 1 << 27;

/// Field access for a packed [`RcvSlot`].
pub(super) trait Slot {
    /// A packet was stored here (its payload may since have been dropped).
    fn occupied(&self) -> bool;
    /// Packet `seq` is stored here and its payload is still there.
    fn present(&self, seq: u32) -> bool;
    fn seq(&self) -> u32;
    fn payload_len(&self) -> usize;
    fn payload_at(&self) -> u32;
    fn timestamp_us(&self) -> u32;
    fn meta(&self) -> SourceMeta;
    fn fec_recovered(&self) -> bool;
    fn retransmitted(&self) -> bool;

    /// Stores a packet whose payload was placed at `at`.
    fn store(
        &mut self,
        seq: u32,
        meta: SourceMeta,
        at: u32,
        fec_recovered: bool,
        retransmitted: bool,
    );
    fn clear_payload(&mut self);
}

impl Slot for RcvSlot {
    #[inline]
    fn occupied(&self) -> bool {
        self[4] & OCCUPIED != 0
    }
    #[inline]
    fn present(&self, seq: u32) -> bool {
        self[4] & HAS_PAYLOAD != 0 && self[0] == seq
    }
    #[inline]
    fn seq(&self) -> u32 {
        self[0]
    }
    #[inline]
    fn payload_len(&self) -> usize {
        (self[4] & 0xffff) as usize
    }
    #[inline]
    fn payload_at(&self) -> u32 {
        self[5]
    }
    #[inline]
    fn timestamp_us(&self) -> u32 {
        self[2]
    }
    #[inline]
    fn meta(&self) -> SourceMeta {
        SourceMeta {
            payload_len: self[4] as u16,
            frame_id: self[1],
            frag_idx: self[3] as u16,
            frag_count: (self[3] >> 16) as u16,
            timestamp_us: self[2],
            flags: (self[4] >> 16) as u8,
        }
    }
    #[inline]
    fn fec_recovered(&self) -> bool {
        self[4] & FEC_RECOVERED != 0
    }
    #[inline]
    fn retransmitted(&self) -> bool {
        self[4] & RETRANSMITTED != 0
    }

    #[inline]
    fn store(
        &mut self,
        seq: u32,
        meta: SourceMeta,
        at: u32,
        fec_recovered: bool,
        retransmitted: bool,
    ) {
        let mut w4 = u32::from(meta.payload_len)
            | u32::from(meta.flags) << 16
            | OCCUPIED
            | HAS_PAYLOAD;
        if fec_recovered {
            w4 |= FEC_RECOVERED;
        }
        if retransmitted {
            w4 |= RETRANSMITTED;
        }
        *self = [
            seq,
            meta.frame_id,
            meta.timestamp_us,
            u32::from(meta.frag_idx) | u32::from(meta.frag_count) << 16,
            w4,
            at,
        ];
    }
    #[inline]
    fn clear_payload(&mut self) {
        self[4] &= !HAS_PAYLOAD;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_is_24_bytes_and_zero_is_empty() {
        assert_eq!(std::mem::size_of::<RcvSlot>(), 24);
        let s = EMPTY_SLOT;
        assert!(!s.occupied() && !s.present(0) && !s.fec_recovered() && !s.retransmitted());
        assert_eq!((s.seq(), s.payload_len(), s.payload_at()), (0, 0, 0));
        assert_eq!(s.meta(), SourceMeta::default());
    }

    #[test]
    fn store_round_trips_every_field_at_its_extremes() {
        let metas = [
            SourceMeta {
                payload_len: u16::MAX,
                frame_id: u32::MAX,
                frag_idx: u16::MAX,
                frag_count: u16::MAX,
                timestamp_us: u32::MAX,
                flags: u8::MAX,
            },
            SourceMeta {
                payload_len: 1316,
                frame_id: 0x0102_0304,
                frag_idx: 0x0506,
                frag_count: 0x0708,
                timestamp_us: 0x090a_0b0c,
                flags: 0b110,
            },
            SourceMeta::default(),
        ];
        for meta in metas {
            for seq in [0u32, 1, 0x8000_0000, u32::MAX] {
                for at in [0u32, 0x1234_5678, u32::MAX] {
                    for (fec, rexmit) in
                        [(false, false), (true, false), (false, true), (true, true)]
                    {
                        let mut s: RcvSlot = [u32::MAX; SLOT_WORDS];
                        s.store(seq, meta, at, fec, rexmit);
                        assert!(s.occupied() && s.present(seq) && !s.present(seq.wrapping_add(1)));
                        assert_eq!((s.seq(), s.payload_at()), (seq, at));
                        assert_eq!(s.meta(), meta);
                        assert_eq!(s.payload_len(), meta.payload_len as usize);
                        assert_eq!(s.timestamp_us(), meta.timestamp_us);
                        assert_eq!((s.fec_recovered(), s.retransmitted()), (fec, rexmit));
                        s.clear_payload();
                        assert!(s.occupied() && !s.present(seq));
                        // Nothing else moved.
                        assert_eq!((s.seq(), s.meta(), s.payload_at()), (seq, meta, at));
                        assert_eq!((s.fec_recovered(), s.retransmitted()), (fec, rexmit));
                    }
                }
            }
        }
    }
}
