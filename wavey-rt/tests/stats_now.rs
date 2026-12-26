//! [`Receiver::stats_now`](wavey_rt::Receiver::stats_now) while the I/O thread
//! is at work. In a process of its own, because it keeps many threads busy.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use wavey_rt::{ClientConfig, Listener, MediaLane, Sender};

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
    thread::scope(|s| {
        for _ in 0..6 {
            s.spawn(ask_while_frames_flow);
        }
    });
}
