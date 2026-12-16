//! Deterministic virtual link. Only media packets undergo periodic loss.
//! Place returning feedback on either side of the second sender poll.
use std::collections::VecDeque;
use wavey_rt_core::{
    session::MAX_DATAGRAM_LEN,
    wire::{CommonHeader, PacketType},
    Priority, Session, SessionConfig,
};
type Link = VecDeque<(u64, Vec<u8>)>;
fn transfer(q: &mut Link, to: &mut Session, now: u64) {
    while q.front().is_some_and(|(at, _)| *at <= now) {
        let (at, mut packet) = q.pop_front().unwrap();
        assert!(to.on_datagram(at, &mut packet));
    }
}
fn send(s: &mut Session, q: &mut Link, t: u64, owd: u64, loss: Option<u32>) {
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    while let Some((_, n)) = s.poll_transmit(t, &mut buf) {
        let h = CommonHeader::decode(&buf[..n]).unwrap();
        if h.pkt_type == PacketType::SourceData
            && h.flags & 1 == 0
            && loss.is_some_and(|k| h.seq % k == 3)
        {
            continue;
        }
        q.push_back((t + owd, buf[..n].to_vec()));
    }
}
fn run(period: u32, rev: u64) {
    let cfg = SessionConfig::mesh_audio(30_000);
    let (mut tx, mut rx) = (Session::new(cfg.clone()), Session::new(cfg));
    let (mut fwd, mut back) = (Link::new(), Link::new());
    tx.seed_rtt_us(5000 + rev);
    let mut got = 0;
    let mut bad = 0;
    let mut example = None;
    // Microsecond ticks around the sender poll. Paced audio packets charge >1 microsecond.
    for i in 0..5100u32 {
        let t = i as u64 * 1000 + 1000;
        transfer(&mut back, &mut tx, t);
        tx.on_timer(t);
        if i < 5000 {
            tx.send_unit(t, i, 0, 1, Priority::Audio, &[i as u8; 80])
                .unwrap();
        }
        send(&mut tx, &mut fwd, t, 5000, Some(period));
        for d in [0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30] {
            transfer(&mut fwd, &mut rx, t + d);
            rx.on_timer(t + d);
            while let Some((m, correct)) = rx.recv_packet_with(t + d, |m, p| {
                (
                    m,
                    m.frame_id == m.seq
                        && m.frag_idx == 0
                        && m.frag_count == 1
                        && m.priority == Priority::Audio
                        && m.sender_ts_us == m.seq * 1000 + 1000
                        && p == [m.seq as u8; 80],
                )
            }) {
                got += 1;
                if !correct {
                    bad += 1;
                    example.get_or_insert(m);
                }
            }
            send(&mut rx, &mut back, t + d, rev, None);
            if d > 0 {
                transfer(&mut back, &mut tx, t + d);
                tx.on_timer(t + d);
                send(&mut tx, &mut fwd, t + d, 5000, Some(period));
            }
        }
    }
    assert_eq!(
        (got, bad),
        (5000, 0),
        "loss period {period}, reverse {rev}, example {example:?}"
    );
}

#[test]
fn feedback_around_sender_deadline_preserves_all_audio() {
    for k in [53, 73, 97, 101] {
        for b in [5001, 5003] {
            run(k, b);
        }
    }
}
