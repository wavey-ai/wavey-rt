//! `Session::next_wake_us`: a caller that sleeps by it sends the same
//! datagrams as one that sleeps by `next_timeout_us`, has the last one of a
//! frame out earlier and wakes no more often.

use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{Priority, Session, SessionConfig};

struct Sent {
    datagrams: Vec<Vec<u8>>,
    done_us: u64,
    wakes: u32,
}

/// Sends one frame of `len` bytes, every wake `late` µs after it was asked for.
fn send(
    cfg: &SessionConfig,
    len: usize,
    late: u64,
    wake: fn(&Session, u64) -> Option<u64>,
) -> Sent {
    let mut tx = Session::new(cfg.clone());
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    let mut now = 1_000;
    let frags = tx
        .send_frame(now, 0, Priority::Ref, &vec![7u8; len])
        .unwrap() as usize;
    let mut sent = Sent {
        datagrams: Vec::new(),
        done_us: 0,
        wakes: 0,
    };
    loop {
        let before = sent.datagrams.len();
        while let Some((_, n)) = tx.poll_transmit(now, &mut buf) {
            sent.datagrams.push(buf[..n].to_vec());
        }
        assert!(sent.datagrams.len() > before, "a wake with nothing to send");
        if sent.datagrams.len() == frags {
            sent.done_us = now;
            return sent;
        }
        let at = wake(&tx, now).expect("more to send");
        assert!(at > now && at <= tx.next_timeout_us(now).unwrap());
        now = at + late;
        sent.wakes += 1;
    }
}

#[test]
fn the_last_datagram_of_a_frame_leaves_earlier_with_no_more_wakes() {
    for (bw, quantum) in [(125_000_000, 350), (500_000_000, 100), (12_500_000, 350)] {
        let cfg = SessionConfig {
            max_bw_bps: bw,
            pacer_quantum_us: quantum,
            ..SessionConfig::default()
        };
        let mut earlier = 0;
        for late in [0, 20, 70] {
            for len in (1_000..1_700_000).step_by(23_456) {
                let old = send(&cfg, len, late, |s, now| s.next_timeout_us(now));
                let new = send(&cfg, len, late, |s, now| s.next_wake_us(now));
                assert!(new.datagrams == old.datagrams);
                assert!(new.done_us <= old.done_us, "{len} bytes, {late} us late");
                assert!(new.wakes <= old.wakes, "{len} bytes, {late} us late");
                earlier += u32::from(new.done_us < old.done_us);
            }
        }
        assert!(earlier > 100, "{earlier} of 219 frames");
    }
}

#[test]
fn without_a_frame_to_send_it_is_the_timeout() {
    let mut s = Session::new(SessionConfig::default());
    assert_eq!(s.next_wake_us(5), s.next_timeout_us(5));
    s.send_frame(10, 0, Priority::Ref, &[1; 100]).unwrap();
    assert_eq!(s.next_wake_us(10), Some(10));
    let mut buf = [0u8; MAX_DATAGRAM_LEN];
    while s.poll_transmit(10, &mut buf).is_some() {}
    assert_eq!(s.next_wake_us(10), s.next_timeout_us(10));
}
