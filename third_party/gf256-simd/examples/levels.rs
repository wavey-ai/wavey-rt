//! Which implementation levels this CPU has, which one is used, and whether
//! each passes the built-in check.
//!
//! ```text
//! cargo run --release --example levels
//! cargo run --release --example levels -- avx2
//! ```
//!
//! The optional argument names a level to switch to, as a program could do
//! with a setting of its own; the crate itself reads no environment variable.

use gf256_simd::{detect, level, self_test, set_level, Level};

fn main() {
    if let Some(name) = std::env::args().nth(1) {
        let Some(wanted) = Level::from_name(&name) else {
            let known: Vec<&str> = Level::ALL.iter().map(|l| l.name()).collect();
            eprintln!("unknown level {name:?}; one of {}", known.join(", "));
            std::process::exit(2);
        };
        if !set_level(wanted) {
            eprintln!("this CPU cannot run {name}; nothing changed");
        }
    }
    for &l in Level::ALL {
        let state = match (l.is_supported(), self_test(l)) {
            (false, _) => "not on this CPU",
            (true, true) => "works",
            (true, false) => "FAILS ITS CHECK, never used",
        };
        let detected = if l == detect() { ", detected" } else { "" };
        let used = if l == level() { ", in use" } else { "" };
        println!("{:<11} {state}{detected}{used}", l.name());
    }
}
