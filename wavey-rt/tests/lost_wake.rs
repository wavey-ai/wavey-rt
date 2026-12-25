//! The network loses what one thread sends to wake another. Only the portable
//! poller (`--cfg wavey_rt_scan`, see `scripts/portable_poller.sh`) sends its
//! wakes through the network; the others have to pass as well.
#![cfg(target_os = "linux")]

use std::process::Command;
use std::sync::{mpsc, Arc};
use std::time::Duration;
use wavey_rt::Runtime;
use wavey_rt_mio::os::libc::lab as libc;

/// Runs a program in the calling thread's network namespace.
fn run(command: &str) -> bool {
    let mut words = command.split(' ');
    let program = words.next().expect("a program");
    let status = Command::new(program).args(words).status();
    status.is_ok_and(|s| s.success())
}

/// An idle shard is asked something while loopback loses every datagram, and
/// again when it is whole. The first answer may be late; none is missing.
#[test]
fn an_idle_runtime_answers_after_a_wake_was_lost() {
    let test = || {
        // SAFETY: moves only this thread (and those it starts, the runtime's
        // among them), which ends with the test.
        if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
            eprintln!("SKIP: {}", std::io::Error::last_os_error());
            return;
        }
        if !run("ip link set lo up") || !run("tc qdisc add dev lo root netem loss 0%") {
            eprintln!("SKIP: no iproute2, or a kernel without netem");
            return;
        }
        let runtime = Arc::new(Runtime::bind("127.0.0.1:0".parse().unwrap(), 1).unwrap());
        assert!(runtime.engine_stats(0).is_some());
        // (It is asleep again.)
        std::thread::sleep(Duration::from_millis(50));

        let (answers, answered) = mpsc::channel();
        let ask = || {
            let (runtime, answers) = (Arc::clone(&runtime), answers.clone());
            std::thread::spawn(move || {
                let _ = answers.send(runtime.engine_stats(0).is_some());
            });
        };
        assert!(run("tc qdisc change dev lo root netem loss 100%"));
        ask();
        std::thread::sleep(Duration::from_millis(50));
        assert!(run("tc qdisc change dev lo root netem loss 0%"));
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(20));
            ask();
        }
        for n in 0..4 {
            let answer = answered.recv_timeout(Duration::from_secs(10));
            assert_eq!(answer, Ok(true), "after {n} answers");
        }
    };
    std::thread::spawn(test).join().expect("the test above");
}
