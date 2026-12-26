//! [`Receiver::stats_now`](wavey_rt::Receiver::stats_now) while the I/O thread
//! is at work. In a process of its own, because it keeps many threads busy.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use wavey_rt::{ClientConfig, Listener, MediaLane, Sender};

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
const PATIENCE: Duration = Duration::from_secs(4);

fn ask_while_frames_flow() {
    let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 30);
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap();
    let sender = Sender::connect(listener.local_addr(), cfg).unwrap();
    let receiver = listener.accept().unwrap();
    let done = AtomicBool::new(false);
    thread::scope(|s| {
        // Keeps the I/O thread out of its waits.
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                // (A full queue will do as well.)
                let _ = sender.send_audio(vec![7; 120]);
                thread::sleep(Duration::from_micros(30));
            }
        });
        let began = Instant::now();
        let mut longest = Duration::ZERO;
        while began.elapsed() < Duration::from_secs(4) {
            let asked = Instant::now();
            receiver.stats_now(PATIENCE).expect("published at accept");
            longest = longest.max(asked.elapsed());
        }
        done.store(true, Ordering::Relaxed);
        assert!(longest < PATIENCE, "a request was forgotten");
    });
}

/// A request is answered at once however it falls. (The I/O thread used to
/// look at its clock and only then for a request: one made in between got
/// figures from before it, nobody asked again, and the caller waited for as
/// long as it had said. One request in some 200,000 fell in there, hence the
/// six listeners.)
#[test]
fn no_request_for_statistics_is_forgotten_while_frames_flow() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    thread::scope(|s| {
        for _ in 0..6 {
            s.spawn(ask_while_frames_flow);
        }
    });
}

/// The figures are as of the call, not of the time before it: every frame
/// that the caller has taken by then is counted. (Several receivers of one
/// listener, because their figures are published one after another and the
/// time once for all of them, last.)
#[test]
fn figures_count_what_was_received_before_the_call() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 30);
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap();
    let behind = |pause: Duration| {
        let sender = Sender::connect(listener.local_addr(), cfg.clone()).unwrap();
        let receiver = listener.accept().unwrap();
        move || {
            let (mut taken, mut asked, mut behind) = (0, 0, 0);
            let began = Instant::now();
            while began.elapsed() < Duration::from_secs(4) {
                // (One datagram each.)
                let _ = sender.send_audio(vec![7; 120]);
                thread::sleep(pause);
                while receiver.try_recv_frame().is_some() {
                    taken += 1;
                }
                let figures = receiver.stats_now(PATIENCE).expect("published at accept");
                asked += 1;
                behind += u64::from(figures.pkts_recv < taken);
            }
            assert!(taken > 0);
            (behind, asked)
        }
    };
    let askers = [1, 11, 23, 37].map(|us| behind(Duration::from_micros(us)));
    thread::scope(|s| {
        for asker in askers.map(|a| s.spawn(a)) {
            let (behind, asked) = asker.join().unwrap();
            assert_eq!(behind, 0, "of {asked} calls got figures from before");
        }
    });
}
