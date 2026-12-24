//! Receive ring slot: 20 bytes of packet metadata per sequence (the payload
//! lives in the slab ring).
//!
//! A slot is five plain `u32` words rather than a struct so the ring can be
//! created with `vec![[0u32; 5]; n]`: for all-zero integer arrays the standard
//! library asks the allocator for zeroed memory instead of writing every
//! element, so a new ring costs about a microsecond and its pages only become
//! resident as sequence numbers reach them. An all-zero slot is an empty slot.
//!
//! A slot keeps its sequence number after delivery (`occupied`, payload kept
//! for a while for the FEC decoder, then reclaimed), and a window restart
//! clears payloads but not sequence numbers. So "this sequence is stored in
//! the receive window" is [`Slot::present`] (sequence matches and the payload
//! is there), never [`Slot::holds`] alone: a slot that only `holds` a sequence
//! inside the window is a leftover from before a restart or a sequence wrap.
//!
//! Layout:
//! - word 0: sequence number
//! - word 1: frame id
//! - word 2: sender timestamp (µs)
//! - word 3: fragment index (low 16 bits), fragment count (high 16 bits)
//! - word 4: payload length (low 16 bits), wire flags (bits 16-23), state
//!   bits (bits 24-31)

use crate::fec::SourceMeta;

pub(super) const SLOT_WORDS: usize = 5;
pub(super) type RcvSlot = [u32; SLOT_WORDS];

const OCCUPIED: u32 = 1 << 24;
const HAS_PAYLOAD: u32 = 1 << 25;
const FEC_RECOVERED: u32 = 1 << 26;
const FEC_CREDIT_PENDING: u32 = 1 << 27;
const FEC_LOSS_CONFIRMED: u32 = 1 << 28;
const RETRANSMITTED: u32 = 1 << 29;

/// A ring of empty slots whose memory is not touched until used.
#[inline]
pub(super) fn zeroed_ring(slots: usize) -> Vec<RcvSlot> {
    vec![[0u32; SLOT_WORDS]; slots]
}

/// Field access for a packed [`RcvSlot`].
pub(super) trait Slot {
    /// A packet was stored here (it may since have been delivered; its
    /// payload may since have been reclaimed).
    fn occupied(&self) -> bool;
    /// `occupied()` and the stored packet is `seq` (its payload may be gone:
    /// use this only for sequences behind the window).
    fn holds(&self, seq: u32) -> bool;
    /// `holds(seq)` and the payload is still there: the packet is stored.
    fn present(&self, seq: u32) -> bool;
    /// The slab still holds this slot's payload.
    fn has_payload(&self) -> bool;
    fn seq(&self) -> u32;
    fn payload_len(&self) -> usize;
    fn timestamp_us(&self) -> u32;
    fn meta(&self) -> SourceMeta;
    fn fec_recovered(&self) -> bool;
    fn retransmitted(&self) -> bool;
    /// FEC filled a never-NAKed hole; the loss is credited after the reorder
    /// wait unless the original shows up first.
    fn fec_credit_pending(&self) -> bool;
    /// The FEC-recovered packet was counted as lost.
    fn fec_loss_confirmed(&self) -> bool;

    /// Stores a packet: occupied, payload present, no FEC loss credit.
    fn store(&mut self, seq: u32, meta: SourceMeta, fec_recovered: bool, retransmitted: bool);
    fn clear_payload(&mut self);
    fn set_fec_credit_pending(&mut self);
    /// Turns a pending credit into a confirmed loss.
    fn confirm_fec_loss(&mut self);
    fn set_fec_loss_confirmed(&mut self);
    fn clear_fec_credit(&mut self);
}

impl Slot for RcvSlot {
    #[inline]
    fn occupied(&self) -> bool {
        self[4] & OCCUPIED != 0
    }
    #[inline]
    fn holds(&self, seq: u32) -> bool {
        self[4] & OCCUPIED != 0 && self[0] == seq
    }
    #[inline]
    fn present(&self, seq: u32) -> bool {
        // The payload bit is only ever set together with the occupied bit
        // (`store`) and nothing clears the occupied bit, so one bit test is
        // enough: the same cost as `holds`.
        self[4] & HAS_PAYLOAD != 0 && self[0] == seq
    }
    #[inline]
    fn has_payload(&self) -> bool {
        self[4] & HAS_PAYLOAD != 0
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
    fn fec_credit_pending(&self) -> bool {
        self[4] & FEC_CREDIT_PENDING != 0
    }
    #[inline]
    fn fec_loss_confirmed(&self) -> bool {
        self[4] & FEC_LOSS_CONFIRMED != 0
    }

    #[inline]
    fn store(&mut self, seq: u32, meta: SourceMeta, fec_recovered: bool, retransmitted: bool) {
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
        ];
    }
    #[inline]
    fn clear_payload(&mut self) {
        self[4] &= !HAS_PAYLOAD;
    }
    #[inline]
    fn set_fec_credit_pending(&mut self) {
        self[4] |= FEC_CREDIT_PENDING;
    }
    #[inline]
    fn confirm_fec_loss(&mut self) {
        self[4] = (self[4] & !FEC_CREDIT_PENDING) | FEC_LOSS_CONFIRMED;
    }
    #[inline]
    fn set_fec_loss_confirmed(&mut self) {
        self[4] |= FEC_LOSS_CONFIRMED;
    }
    #[inline]
    fn clear_fec_credit(&mut self) {
        self[4] &= !(FEC_CREDIT_PENDING | FEC_LOSS_CONFIRMED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_is_20_bytes_and_zero_is_empty() {
        assert_eq!(std::mem::size_of::<RcvSlot>(), 20);
        let ring = zeroed_ring(64);
        assert_eq!(ring.len(), 64);
        for s in &ring {
            assert!(!s.occupied() && !s.has_payload() && !s.holds(0) && !s.present(0));
            assert!(!s.fec_recovered() && !s.retransmitted());
            assert!(!s.fec_credit_pending() && !s.fec_loss_confirmed());
            assert_eq!((s.seq(), s.payload_len()), (0, 0));
            assert_eq!(s.meta(), SourceMeta::default());
        }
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
                for (fec, rexmit) in [(false, false), (true, false), (false, true), (true, true)] {
                    let mut s: RcvSlot = [u32::MAX; SLOT_WORDS];
                    s.store(seq, meta, fec, rexmit);
                    assert!(s.occupied() && s.has_payload() && s.holds(seq) && s.present(seq));
                    assert!(!s.holds(seq.wrapping_add(1)) && !s.present(seq.wrapping_add(1)));
                    assert_eq!(s.seq(), seq);
                    assert_eq!(s.meta(), meta);
                    assert_eq!(s.payload_len(), meta.payload_len as usize);
                    assert_eq!(s.timestamp_us(), meta.timestamp_us);
                    assert_eq!((s.fec_recovered(), s.retransmitted()), (fec, rexmit));
                    // A fresh packet never inherits the previous occupant's credit.
                    assert!(!s.fec_credit_pending() && !s.fec_loss_confirmed());
                }
            }
        }
    }

    #[test]
    fn state_bits_change_independently() {
        let meta = SourceMeta {
            payload_len: 700,
            frame_id: 9,
            frag_idx: 3,
            frag_count: 8,
            timestamp_us: 77,
            flags: 4,
        };
        let mut s: RcvSlot = [0; SLOT_WORDS];
        s.store(41, meta, true, false);

        s.set_fec_credit_pending();
        assert!(s.fec_credit_pending() && !s.fec_loss_confirmed());
        s.confirm_fec_loss();
        assert!(!s.fec_credit_pending() && s.fec_loss_confirmed());
        s.clear_fec_credit();
        assert!(!s.fec_credit_pending() && !s.fec_loss_confirmed());
        s.set_fec_loss_confirmed();
        assert!(s.fec_loss_confirmed());

        // `present` tests the payload bit alone, which is sound because no
        // state has a payload without being occupied.
        for step in 0..6 {
            match step {
                0 => s.store(41, meta, false, true),
                1 => s.set_fec_credit_pending(),
                2 => s.confirm_fec_loss(),
                3 => s.clear_fec_credit(),
                4 => s.set_fec_loss_confirmed(),
                _ => s.store(41, meta, true, false),
            }
            assert!(s.has_payload() && s.occupied() && s.present(41) && !s.present(42));
        }
        s.set_fec_loss_confirmed();

        s.clear_payload();
        assert!(s.occupied() && !s.has_payload() && s.holds(41));
        // Without its payload the packet no longer counts as stored.
        assert!(!s.present(41));
        // Nothing else moved.
        assert_eq!(s.meta(), meta);
        assert!(s.fec_recovered() && !s.retransmitted() && s.fec_loss_confirmed());
    }
}
