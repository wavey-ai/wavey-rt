//! Health figures in `SessionStats`, in simulated time. RTT is 10 ms.
#[path = "support/link.rs"]
mod link;

use link::{Net, MS, SEC};
use std::cell::RefCell;
use std::rc::Rc;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::wire::{CommonHeader, PacketType};
use wavey_rt_core::{Priority, Session, SessionConfig, SessionCrypto};

fn net(cfg: SessionConfig) -> Net {
    let (mut tx, mut rx) = (cfg.clone(), cfg);
    tx.crypto = Some(SessionCrypto::from_keys([1; 32], [2; 32]));
    rx.crypto = Some(SessionCrypto::from_keys([2; 32], [1; 32]));
    Net::new(tx, rx)
}

#[test]
fn counts_match_the_losses_on_the_link() {
    for unordered in [false, true] {
        let mut n = net(SessionConfig::mesh_audio(60 * MS).with_unordered_delivery(unordered));
        let lost = Rc::new(RefCell::new(0u64));
        let count = lost.clone();
        let mut i = 0u64;
        n.drop = Box::new(move |p| {
            i += 1;
            let hit = p.to_rx && p.at < 9 * SEC && (i * i) % 23 == 3;
            if hit && p.is_original() {
                *count.borrow_mut() += 1;
            }
            hit
        });
        n.run(10 * SEC);
        n.silence(300 * MS);
        let s = n.rx.s.stats();
        assert!(*lost.borrow() > 150);
        assert_eq!(s.pkts_lost, *lost.borrow(), "{s:?}");
        assert_eq!(
            s.pkts_rexmit_recovered + s.pkts_fec_recovered + s.pkts_dropped,
            s.pkts_lost
        );
        assert_eq!(n.missing(0).len() as u64, s.pkts_dropped);
        assert!(s.pkts_rexmit_recovered > 0 && s.pkts_fec_recovered > 0);
        assert!(s.loss_ppm > 0);
    }
}

#[test]
fn rtt_figures_show_when_they_are_measured() {
    let s = Session::new(SessionConfig::mesh_audio(60 * MS)).stats();
    assert!(!s.rtt_measured);
    let mut n = net(SessionConfig::mesh_audio(60 * MS));
    let mut i = 0;
    n.delay = Box::new(move |_| {
        i += 1;
        (i % 5) * MS
    });
    n.run(5 * SEC);
    for s in [n.tx.s.stats(), n.rx.s.stats()] {
        assert!(s.rtt_measured);
        assert!((10 * MS..=18 * MS).contains(&u64::from(s.srtt_us)));
        assert!((500..=5_000).contains(&s.rttvar_us), "{}", s.rttvar_us);
        assert!((10 * MS..=22 * MS).contains(&u64::from(s.rtt_last_us)));
        assert!(s.rtt_min_us <= s.srtt_us && s.rtt_min_us >= 9_900);
    }
}

#[test]
fn receive_time_follows_authentic_packets() {
    let mut n = net(SessionConfig::mesh_audio(60 * MS));
    assert_eq!(n.tx.s.last_authenticated_rx_us(), None);
    assert_eq!(n.rx.s.last_authenticated_rx_us(), None);
    let copies = Rc::new(RefCell::new(Vec::new()));
    let keep = copies.clone();
    n.drop = Box::new(move |p| {
        keep.borrow_mut().push((p.to_rx, p.bytes.to_vec()));
        false
    });
    n.run(SEC);
    // Media drives the receiver figure, and feedback drives the sender figure.
    let (tx, rx) = (
        n.tx.s.last_authenticated_rx_us().unwrap(),
        n.rx.s.last_authenticated_rx_us().unwrap(),
    );
    assert!(n.now - rx <= 5 * MS && n.now - tx <= 20 * MS);
    assert_eq!(n.rx.s.stats().last_authenticated_rx_us, Some(rx));

    n.silence(2 * SEC);
    let (tx, rx) = (
        n.tx.s.last_authenticated_rx_us().unwrap(),
        n.rx.s.last_authenticated_rx_us().unwrap(),
    );
    assert!(n.now - rx > SEC && n.now - tx > SEC);
    // Old packets, changed packets, and unauthenticated packets do not count.
    for (to_rx, bytes) in copies.borrow().iter() {
        let s = if *to_rx { &mut n.rx.s } else { &mut n.tx.s };
        s.on_datagram(n.now, &mut bytes.clone());
        let mut bad = bytes.clone();
        *bad.last_mut().unwrap() ^= 1;
        s.on_datagram(n.now, &mut bad);
    }
    let mut probe = [0; 16];
    CommonHeader {
        pkt_type: PacketType::PathProbe,
        flags: 0,
        path_id: 0,
        payload_len: 0,
        conn_id: 2,
        seq: 10_000,
        timestamp_us: 1_000,
    }
    .encode(&mut probe);
    n.rx.s.on_datagram(n.now, &mut probe);
    assert_eq!(n.tx.s.last_authenticated_rx_us(), Some(tx));
    assert_eq!(n.rx.s.last_authenticated_rx_us(), Some(rx));

    n.run(100 * MS);
    assert!(n.now - n.rx.s.last_authenticated_rx_us().unwrap() <= 5 * MS);
    assert!(n.now - n.tx.s.last_authenticated_rx_us().unwrap() <= 20 * MS);
}

#[test]
fn a_repair_symbol_shows_that_the_peer_is_alive() {
    let cfg = SessionConfig {
        max_bw_bps: 0,
        fec_mode: wavey_rt_core::FecMode::FixedPpm(400_000),
        ..SessionConfig::mesh_audio(30 * MS)
    };
    let (mut tx, mut rx) = (Session::new(cfg.clone()), Session::new(cfg));
    let mut buf = [0; MAX_DATAGRAM_LEN];
    let mut repair = None;
    for i in 0..3u32 {
        tx.send_unit(SEC, i, 0, 1, Priority::Audio, &[1; 80])
            .unwrap();
        while let Some((_, n)) = tx.poll_transmit(SEC, &mut buf) {
            if CommonHeader::decode(&buf[..n]).unwrap().pkt_type == PacketType::CodedRepair {
                repair = Some(buf[..n].to_vec());
            }
        }
    }
    let repair = repair.unwrap();
    assert!(rx.on_datagram(2 * SEC, &mut repair.clone()));
    assert_eq!(rx.last_authenticated_rx_us(), Some(2 * SEC));
    rx.on_datagram(3 * SEC, &mut repair.clone());
    assert_eq!(rx.last_authenticated_rx_us(), Some(2 * SEC));
}
