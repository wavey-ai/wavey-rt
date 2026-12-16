use wavey_rt_core::{DeliveredPacket, Priority, DEFAULT_MTU_PAYLOAD as MTU};

/// Put the frame and fragment identity in each packet, including short tails.
pub fn stamp(frame: &mut [u8], fid: u32) {
    for (idx, part) in frame.chunks_mut(MTU).enumerate() {
        let id = (u64::from(fid) << 16) | idx as u64;
        for (dst, byte) in part.iter_mut().zip(id.to_le_bytes()) {
            *dst = byte;
        }
    }
}

pub fn check_video(m: DeliveredPacket, data: &[u8], frame: &[u8], sent: (u64, u16)) {
    let (ts, count) = sent;
    assert_eq!(m.frag_count, count);
    assert!(m.frag_idx < count);
    assert_eq!(m.seq, m.frame_id * u32::from(count) + u32::from(m.frag_idx));
    assert_eq!(m.sender_ts_us, ts as u32);
    assert_eq!(
        m.priority,
        if m.frame_id.is_multiple_of(24) {
            Priority::Idr
        } else {
            Priority::Ref
        }
    );
    let start = m.frag_idx as usize * MTU;
    let part = &frame[start..frame.len().min(start + MTU)];
    assert_eq!(data.len(), part.len());
    let n = part.len().min(8);
    let id = (u64::from(m.frame_id) << 16) | u64::from(m.frag_idx);
    assert_eq!(&data[..n], &id.to_le_bytes()[..n]);
    assert_eq!(&data[n..], &part[n..]);
}
