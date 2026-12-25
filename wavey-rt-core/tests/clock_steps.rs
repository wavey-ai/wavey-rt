//! Clock steps between two hosts, in simulated time.
//!
//! `std::time::Instant` stops during system sleep on macOS and iOS, so a wake
//! moves one host clock relative to the other. RTT is 10 ms and one original
//! packet in 50 is lost. A repair needs one RTT.
#[path = "support/link.rs"]
mod link;

use link::{Net, MIN, MS, SEC};
use wavey_rt_core::{DeliveryMode, SessionConfig, SessionCrypto};

const BUDGET: u64 = 40 * MS;

fn audio() -> SessionConfig {
    SessionConfig::mesh_audio(BUDGET)
}

fn net(cfg: SessionConfig) -> Net {
    let mut n = Net::new(cfg.clone(), cfg);
    n.drop = Box::new(|p| p.is_original() && frame_id(p.bytes) % 50 == 25);
    n
}

fn frame_id(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[16..20].try_into().unwrap())
}

/// Runs media for 10 s after a step. Delivery must restart in one budget and
/// the receiver must repair the packets that are lost after the first 100 ms.
fn assert_recovers(n: &mut Net, what: &str) {
    let at = n.now;
    n.run(100 * MS);
    let from = n.sent.len();
    n.run(10 * SEC);
    n.silence(200 * MS);
    let gap = n.longest_gap(at, n.now - 200 * MS);
    let missing = n.missing(from);
    assert!(gap <= 2 * BUDGET, "{what}: no delivery for {} ms", gap / MS);
    assert!(missing.is_empty(), "{what}: missing {missing:?}");
    n.assert_no_duplicates();
}

#[test]
fn steady_clocks_repair_every_loss() {
    let mut n = net(audio());
    n.run(5 * SEC);
    assert_recovers(&mut n, "steady");
}

#[test]
fn receiver_sleep() {
    for s in [1, 5, 60, 600, 3_000] {
        let mut n = net(audio());
        n.run(5 * SEC);
        n.sleep(false, true);
        n.run(s * SEC);
        n.wake();
        assert_recovers(&mut n, &format!("receiver slept {s} s"));
    }
}

#[test]
fn sender_sleep() {
    for s in [1, 5, 60, 600, 2_400, 4_200] {
        let mut n = net(audio());
        n.run(5 * SEC);
        n.sleep(true, false);
        n.run(s * SEC);
        n.wake();
        assert_recovers(&mut n, &format!("sender slept {s} s"));
    }
}

#[test]
fn loss_in_the_first_packets_after_a_sender_wake() {
    for first_lost in 0..4 {
        let mut n = Net::new(audio(), audio());
        n.run(5 * SEC);
        n.sleep(true, false);
        n.run(20 * SEC);
        n.wake();
        let at = n.sent.len() as u32 + first_lost;
        n.drop = Box::new(move |p| p.is_original() && (at..at + 2).contains(&frame_id(p.bytes)));
        n.run(SEC);
        n.silence(200 * MS);
        assert_eq!(n.missing(0), Vec::<u32>::new());
    }
}

#[test]
fn both_hosts_sleep_for_different_times() {
    // The first host sleeps `lead` s before the second one, and wakes first or last.
    for (tx_first, lead, both, tail_tx) in [
        (true, 2, 60, true),
        (true, 20, 60, false),
        (false, 2, 60, true),
        (false, 20, 60, false),
    ] {
        let mut n = net(audio());
        n.run(5 * SEC);
        n.sleep(tx_first, !tx_first);
        n.run(lead * SEC);
        n.sleep(!tx_first, tx_first);
        n.run(both * SEC);
        n.wake();
        // One host stays asleep for 3 s more.
        n.sleep(tail_tx, !tail_tx);
        n.run(3 * SEC);
        n.wake();
        assert_recovers(
            &mut n,
            &format!("both slept, sender first {tx_first}, lead {lead} s"),
        );
    }
}

#[test]
fn repeated_steps() {
    let mut n = net(audio());
    for (i, s) in [1, 7, 2, 40, 3, 900].into_iter().enumerate() {
        n.run(3 * SEC);
        n.sleep(i % 2 == 0, i % 2 == 1);
        n.run(s * SEC);
        n.wake();
        assert_recovers(&mut n, &format!("step {i}, {s} s"));
    }
    // Two receiver sleeps in a row with little media between them.
    for _ in 0..3 {
        n.sleep(false, true);
        n.run(2 * SEC);
        n.wake();
        n.run(30 * MS);
    }
    assert_recovers(&mut n, "three short sleeps");
}

#[test]
fn long_pause_across_the_timestamp_wrap() {
    // The 32-bit timestamp wraps after 71.6 min. Half of that is 35.8 min.
    for (up, pause) in [(0, 10), (0, 40), (0, 75), (30, 40), (30, 45), (60, 150)] {
        let mut n = net(audio());
        n.skip(up * MIN);
        n.run(5 * SEC);
        n.silence(SEC);
        n.skip(pause * MIN);
        assert_recovers(&mut n, &format!("up {up} min, pause {pause} min"));
        // The wrap itself, after the pause.
        n.skip(3 * MIN);
        n.run(5 * SEC);
        n.skip(20 * MIN);
        assert_recovers(&mut n, &format!("up {up}, pause {pause}, then 23 min"));
    }
}

#[test]
fn sleep_and_long_pause_together() {
    for asleep in [true, false] {
        let mut n = net(audio());
        n.skip(20 * MIN);
        n.run(5 * SEC);
        n.silence(SEC);
        n.sleep(asleep, !asleep);
        n.skip(50 * MIN);
        n.wake();
        n.skip(10 * MIN);
        assert_recovers(&mut n, &format!("sender asleep {asleep}"));
    }
}

#[test]
fn timed_playout_follows_the_new_clock() {
    let timed = SessionConfig {
        latency_us: 100 * MS,
        delivery_mode: DeliveryMode::Tsbpd,
        ..audio()
    };
    for tx in [true, false] {
        let mut n = net(timed.clone());
        n.run(5 * SEC);
        n.sleep(tx, !tx);
        n.run(5 * SEC);
        n.wake();
        let at = n.now;
        n.run(5 * SEC);
        assert!(n.longest_gap(at, n.now) <= 150 * MS);
        // The playout delay returns to one-way delay plus the budget.
        for g in n.got.iter().filter(|g| g.at > at + 2 * SEC) {
            let delay = g.at - n.sent[g.meta.frame_id as usize];
            assert!(
                (100 * MS..=115 * MS).contains(&delay),
                "sender slept {tx}: playout delay {delay} us"
            );
        }
        assert_recovers(&mut n, "timed playout");
    }
}

#[test]
fn receiver_wakes_in_the_middle_of_a_frame() {
    let cfg = SessionConfig {
        max_payload: 200,
        ..audio()
    };
    let mut n = Net::new(cfg.clone(), cfg);
    // Ten fragments for each frame. After the wake, the first frame loses its
    // first two fragments, so the first packet to arrive is not a frame start.
    n.payload = 2_000;
    n.period = 20 * MS;
    n.run(3 * SEC);
    n.sleep(false, true);
    n.run(30 * SEC);
    n.wake();
    let (at, first) = (n.now, n.sent.len() as u32);
    n.drop = Box::new(move |p| {
        p.is_original()
            && frame_id(p.bytes) == first
            && u16::from_be_bytes([p.bytes[20], p.bytes[21]]) < 2
    });
    n.run(3 * SEC);
    assert!(n.longest_gap(at, n.now) <= 100 * MS);
    assert!(n.got.iter().any(|g| g.meta.frame_id == first));
}

#[test]
fn a_queue_that_drains_leaves_the_clock_in_place() {
    // 700 ms of packets wait in the network and arrive together, three times.
    // The hosts keep their clocks, so the playout delay must not grow.
    let timed = SessionConfig {
        latency_us: 100 * MS,
        delivery_mode: DeliveryMode::Tsbpd,
        ..audio()
    };
    let mut n = Net::new(timed.clone(), timed);
    n.delay = Box::new(|p| {
        let held = p.at.saturating_sub(3 * SEC) % (4 * SEC);
        if p.to_rx && p.at > 3 * SEC && held < 700 * MS {
            700 * MS - held
        } else {
            0
        }
    });
    n.run(14 * SEC);
    n.delay = Box::new(|_| 0);
    let at = n.now;
    n.run(3 * SEC);
    for g in n.got.iter().filter(|g| g.at > at + 200 * MS) {
        let delay = g.at - n.sent[g.meta.frame_id as usize];
        assert!(
            (100 * MS..=112 * MS).contains(&delay),
            "playout delay {delay} us"
        );
    }
}

#[test]
fn a_long_queue_raises_the_clock_and_its_end_lowers_it() {
    // The network adds 900 ms for 5 s. The queue then drains in 300 ms.
    let mut n = net(audio());
    n.delay = Box::new(|p| match p.at {
        t if !p.to_rx || t < 5 * SEC => 0,
        t if t < 10 * SEC => 900 * MS,
        t => (900 * MS).saturating_sub((t - 10 * SEC) * 3),
    });
    n.run(12 * SEC);
    n.delay = Box::new(|_| 0);
    n.run(200 * MS);
    assert_recovers(&mut n, "after the queue");
}

#[test]
fn replayed_packets_leave_the_clock_in_place() {
    let keys = |a, b| Some(SessionCrypto::from_keys([a; 32], [b; 32]));
    let mut n = net(audio());
    n = {
        let mut tx = audio();
        tx.crypto = keys(1, 2);
        let mut rx = audio();
        rx.crypto = keys(2, 1);
        let mut m = Net::new(tx, rx);
        m.drop = n.drop;
        m
    };
    let copies = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let keep = copies.clone();
    n.drop = Box::new(move |p| {
        if p.is_original() && keep.borrow().len() < 2_000 {
            keep.borrow_mut().push(p.bytes.to_vec());
        }
        p.is_original() && frame_id(p.bytes) % 50 == 25
    });
    n.run(10 * SEC);
    // An attacker sends old packets again for 3 s. Each one has a valid tag.
    let old = copies.borrow().clone();
    let mut i = 0;
    n.after_rx = Box::new(move |s, t| {
        for _ in 0..3 {
            if i < old.len() {
                s.on_datagram(t, &mut old[i].clone());
                i += 1;
            }
        }
    });
    let from = n.sent.len();
    n.run(3 * SEC);
    n.silence(200 * MS);
    assert_eq!(n.missing(from), Vec::<u32>::new());
    // A copy that is more than 35.8 min old looks like a packet from the future.
    n.skip(40 * MIN);
    n.run(SEC);
    let mut stale = copies.borrow()[10].clone();
    let t = n.rx.local(n.now);
    n.rx.s.on_datagram(t, &mut stale);
    assert_recovers(&mut n, "after a stale copy");
}

#[test]
fn a_step_below_500_ms_keeps_the_repairs() {
    // One host sleeps for longer than the budget, once or twice in a row.
    for unordered in [false, true] {
        for tx in [true, false] {
            for (first, between, second) in [
                (45, 0, 0),
                (60, 0, 0),
                (100, 0, 0),
                (300, 0, 0),
                (499, 0, 0),
                (3_000, 20, 100),
                (3_000, 100, 300),
                (3_000, 450, 300),
                (200, 200, 200),
            ] {
                let mut n = net(audio());
                n.rx.s = wavey_rt_core::Session::new(SessionConfig {
                    local_conn_id: 2,
                    peer_conn_id: 1,
                    ..audio().with_unordered_delivery(unordered)
                });
                n.run(5 * SEC);
                n.sleep(tx, !tx);
                n.run(first * MS);
                n.wake();
                n.run(between * MS);
                if second > 0 {
                    n.sleep(tx, !tx);
                    n.run(second * MS);
                    n.wake();
                }
                assert_recovers(
                    &mut n,
                    &format!("unordered {unordered}, sender {tx}, {first} ms, {between}, {second}"),
                );
            }
        }
    }
}

#[test]
fn a_stall_of_the_first_packets_keeps_the_repairs() {
    // The receiver starts late, so the first packets arrive together.
    for stall in [40, 52, 54, 60, 80, 100, 200, 400] {
        for delivery_mode in [DeliveryMode::Immediate, DeliveryMode::Tsbpd] {
            let mut n = net(SessionConfig {
                delivery_mode,
                ..audio()
            });
            n.delay = Box::new(move |p| {
                if p.to_rx {
                    (SEC + stall * MS).saturating_sub(p.at)
                } else {
                    0
                }
            });
            n.run(stall * MS);
            n.run(SEC);
            let from = n.sent.len();
            n.run(5 * SEC);
            n.silence(200 * MS);
            assert_eq!(n.missing(from), Vec::<u32>::new(), "stall {stall} ms");
            for g in n.got.iter().filter(|g| g.meta.frame_id as usize >= from) {
                let base = g.meta.delivery_us - (n.sent[g.meta.frame_id as usize]) as i64;
                assert!(
                    (45_000 - 2_000..=45_000 + 25_000).contains(&base),
                    "stall {stall} ms: playout after {base} us"
                );
            }
        }
    }
}
