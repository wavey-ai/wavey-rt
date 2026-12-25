//! `wavey-rt-identity` signs the handshake of this crate, and is not in the
//! workspace, so that the crates it needs stay out of ours. Its test runs here,
//! with those of the workspace: a change to this crate could break it unseen.
#![cfg(unix)]

use std::io::Write;
use std::path::Path;
use std::process::Command;

/// What cargo says when a crate is not on this machine and cannot be fetched.
const NO_NETWORK: [&str; 3] = [
    "failed to download",
    "download of ",
    "offline mode (via `--offline`)",
];

#[test]
fn the_signatures_still_work() {
    let krate = Path::new(env!("CARGO_MANIFEST_DIR")).join("../wavey-rt-identity");
    if !krate.exists() {
        eprintln!("skipped: this is the packaged crate, without wavey-rt-identity");
        return;
    }
    let out = Command::new(env!("CARGO"))
        .args(["test", "--tests", "--locked", "--manifest-path"])
        .arg(krate.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(Path::new(env!("CARGO_TARGET_TMPDIR")).join("identity"))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    if !out.status.success() && NO_NETWORK.iter().any(|s| said.contains(s)) {
        // Past the test harness, which would keep it to itself.
        let note = "\nSKIP wavey-rt-identity: its crates are not here, and there is no network. \
                    `cargo fetch --manifest-path wavey-rt-identity/Cargo.toml` gets them.\n";
        std::io::stderr().write_all(note.as_bytes()).unwrap();
        return;
    }
    assert!(out.status.success(), "{said}");
}
