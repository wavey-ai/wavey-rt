//! `wavey-rt-identity` signs the handshake of this crate, and is not in the
//! workspace, so that no program gets signature code that does not ask for it. Its
//! test runs here, with those of the workspace: a change to this crate could break it
//! unseen.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

#[test]
fn the_signatures_still_work() {
    let krate = Path::new(env!("CARGO_MANIFEST_DIR")).join("../wavey-rt-identity");
    if !krate.exists() {
        eprintln!("skipped: this is the packaged crate, without wavey-rt-identity");
        return;
    }
    let out = Command::new(env!("CARGO"))
        .args([
            "test",
            "--tests",
            "--locked",
            "--offline",
            "--manifest-path",
        ])
        .arg(krate.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(Path::new(env!("CARGO_TARGET_TMPDIR")).join("identity"))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    assert!(out.status.success(), "{said}");
}
