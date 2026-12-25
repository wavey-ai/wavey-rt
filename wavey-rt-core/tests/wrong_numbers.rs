//! A peer with the session keys can send wrong sequence numbers, fragment
//! counts and end numbers. The receiver must stay correct for the packets that
//! it has, and it must not use the processor without a pause.
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{ClosePayload, CommonHeader, PacketType, SourceHeader};
use wavey_rt_core::{Priority, SeqRange, Session, SessionConfig};

const MS: u64 = 1_000;
const RING: u32 = 4_096;

fn cfg() -> SessionConfig {
    SessionConfig {
        ring_slots: RING as usize,
        max_bw_bps: 0,
        ..SessionConfig::mesh_audio(40 * MS)
    }
}

fn head(pkt_type: PacketType, seq: u32, len: u16, t: u64) -> CommonHeader {
    CommonHeader {
        pkt_type,
        flags: 0,
        path_id: 0,
        payload_len: len,
        conn_id: 1,
        seq,
        timestamp_us: t as u32,
    }
}

fn media(seq: u32, t: u64, frag_count: u16) -> Vec<u8> {
    let mut b = vec![seq as u8; 24 + 80];
    let mut common = head(PacketType::SourceData, seq, 80, t);
    common.flags = Priority::Audio.to_flags(false);
    SourceHeader {
        common,
        frame_id: seq,
        frag_idx: 0,
        frag_count,
    }
    .encode(&mut b)
    .unwrap();
    b
}

fn close(t: u64, end_seq: u32) -> Vec<u8> {
    let mut b = vec![0u8; 24];
    head(PacketType::Close, 1, 8, t).encode(&mut b);
    ClosePayload { reason: 0, end_seq }.encode(&mut b[16..]);
    b
}

/// Serves the session at each deadline for 100 ms, and at most each 100 us.
/// Returns the packets, and asserts that the deadlines do not stay due.
fn serve(rx: &mut Session, from: u64) -> Vec<u32> {
    let (mut t, mut passes) = (from, 0);
    let mut got = Vec::new();
    let mut out = [0u8; MAX_DATAGRAM_LEN];
    while t < from + 100 * MS {
        passes += 1;
        rx.on_timer(t);
        while rx.poll_transmit(t, &mut out).is_some() {}
        while let Some(seq) = rx.recv_packet_with(t, |m, p| {
            assert_eq!(p, [m.seq as u8; 80]);
            m.seq
        }) {
            got.push(seq);
        }
        let Some(next) = rx.next_timeout_us(t) else {
            break;
        };
        t = next.max(t + 100);
    }
    assert!(passes < 200, "{passes} passes in 100 ms");
    got
}

fn reports(rx: &mut Session) -> Vec<SeqRange> {
    std::iter::from_fn(|| rx.pop_given_up()).collect()
}

#[test]
fn a_close_keeps_the_unread_packets() {
    // The application reads nothing while packets arrive. The packets after
    // them are lost, and their numbers need more room than the window has.
    let half = RING / 2;
    for (unread, lost) in [
        (half + 52, half - 8),
        (10, half + 10),
        (10, 3 * RING),
        (RING - 1, 1),
        (RING - 1, 2),
        (10, 0x7000_0000),
        (0, 5),
        (0, 0x7000_0000),
    ] {
        let mut rx = Session::new(cfg().with_unordered_delivery(true));
        let mut t = 1_000 * MS;
        for seq in 0..unread {
            rx.on_datagram(t, &mut media(seq, t, 1));
            t += 500;
        }
        rx.on_datagram(t, &mut close(t, unread + lost));
        // A late copy of a packet after the window changes nothing.
        rx.on_datagram(t, &mut media(unread + lost - 1, t, 1));
        let late = lost < half || unread + lost <= RING;
        t += 41 * MS;
        let mut got = serve(&mut rx, t);
        let mut want: Vec<_> = (0..unread).collect();
        if late || unread == 0 {
            want.push(unread + lost - 1);
            got.sort_unstable();
        }
        if unread + lost > RING && unread > 0 {
            want.truncate(unread as usize);
        }
        assert_eq!(got.len(), want.len(), "{unread} unread, {lost} lost");
        assert_eq!(got, want);
        let gone: u64 = reports(&mut rx).iter().map(|r| u64::from(r.count())).sum();
        assert_eq!(gone + got.len() as u64, u64::from(unread + lost));
        assert_eq!(rx.stats().pkts_dropped, gone);
        assert!(rx.is_close_complete(t + 100 * MS));
        assert_eq!(rx.next_timeout_us(t + 100 * MS), None);
    }
}

#[test]
fn a_wrong_fragment_count_keeps_the_stream() {
    for unordered in [false, true] {
        for frags in [4_001, 5_000, u16::MAX] {
            let mut rx = Session::new(cfg().with_unordered_delivery(unordered));
            let mut t = 1_000 * MS;
            rx.on_datagram(t, &mut media(0, t, 1));
            assert_eq!(serve(&mut rx, t), [0]);
            t += 100 * MS;
            // The packets 1 to 1,999 are lost, and so are all "fragments".
            rx.on_datagram(t, &mut media(2_000, t, frags));
            t += 39 * MS;
            rx.on_timer(t);
            t += 2 * MS;
            for seq in 1_000..1_010 {
                rx.on_datagram(t, &mut media(seq, t - 41 * MS, 1));
            }
            serve(&mut rx, t);
            assert!(!rx.has_buffered_media());
            t += 200 * MS;
            for seq in 2_000 + u32::from(frags)..2_500 + u32::from(frags) {
                rx.on_datagram(t, &mut media(seq, t, 1));
                rx.on_timer(t);
                assert_eq!(rx.recv_packet_with(t, |m, _| m.seq), Some(seq));
                t += 4 * MS;
            }
        }
    }
}

#[test]
fn jumps_of_the_sequence_number_do_not_return_old_packets() {
    for unordered in [false, true] {
        for (pause, ahead) in [(50 * MS, 0), (0, 1_000 * MS)] {
            for jump in [RING, 0x7FFF_FFFF - RING, 0x7FFF_FFFF] {
                let mut rx = Session::new(cfg().with_unordered_delivery(unordered));
                let mut t = 1_000 * MS;
                for seq in 0..100 {
                    rx.on_datagram(t, &mut media(seq, t, 1));
                    assert_eq!(rx.recv_packet_with(t, |m, _| m.seq), Some(seq));
                    t += 4 * MS;
                }
                let mut seq = 99u32;
                for i in 1..=6 {
                    t += pause;
                    seq = seq.wrapping_add(jump);
                    rx.on_datagram(t, &mut media(seq, t + i * ahead, 1));
                    rx.on_timer(t);
                    // A jump of 2^31 or more is an old packet.
                    while let Some(s) = rx.recv_packet_with(t, |m, p| {
                        assert_eq!(p, [m.seq as u8; 80]);
                        m.seq
                    }) {
                        assert_eq!(s, seq);
                    }
                }
            }
        }
    }
}

#[test]
fn send_times_of_a_long_gap_stay_in_range() {
    // The values are at the ends of the 32-bit range.
    for (seq, ts) in [(0x7FFF_FFFE, 0x7FFF_FFFF), (4_000, 0x7FFF_FFFF), (3_000, 1)] {
        let mut rx = Session::new(cfg().with_unordered_delivery(true));
        let t = 1_000 * MS;
        for i in 0..2u32 {
            let at = t + u64::from(i) * MS;
            rx.on_datagram(at, &mut media(i, at, 1));
            assert_eq!(rx.recv_packet_with(at, |m, _| m.seq), Some(i));
        }
        let t = t + 100 * MS;
        rx.on_datagram(t, &mut media(seq, t + ts, 1));
        rx.on_timer(t + 41 * MS);
        // No deadline of a missing packet is later than the latency.
        let gone: u64 = reports(&mut rx).iter().map(|r| u64::from(r.count())).sum();
        assert_eq!(gone, u64::from(seq) - 2, "sequence {seq}, time {ts}");
    }
}
