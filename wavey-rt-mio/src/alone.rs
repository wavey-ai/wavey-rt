//! Tests that need a process of their own.
//!
//! The tests of a program share one process, and that is more than its
//! processor time. The threads of a process share the lock of its memory map:
//! one that touches a new page waits while another maps or unmaps memory, on a
//! busy machine 10 to 20 ms. And a process that one test starts holds a copy
//! of every open socket for a moment, so that a port is not free yet when
//! another test has closed its socket.

use std::process::Command;

const ALONE: &str = "WAVEY_RT_TEST_ALONE";

/// Runs the test that calls this again, in a process of its own, and passes on
/// how that ended. `false`: that has been done, and the caller returns.
/// `true`: this is that process, or one that runs its tests one by one.
pub(crate) fn alone() -> bool {
    let thread = std::thread::current();
    // (Without other test threads the tests run on the thread "main".)
    let test = thread.name().expect("called by the test's own thread");
    if test == "main" || std::env::var_os(ALONE).is_some() {
        return true;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let [said, errors] = [out.stdout, out.stderr].map(|o| String::from_utf8_lossy(&o).into_owned());
    print!("{said}{errors}");
    assert!(out.status.success(), "{test}: {}", out.status);
    assert!(
        said.contains("test result: ok. 1 passed"),
        "{test} did not run"
    );
    false
}
