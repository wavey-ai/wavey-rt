//! The fan-out lab harness (`examples/fanout_bench.rs`) carries its own unit
//! and loopback tests; an example is not a test target, so this file pulls
//! the source in and `cargo test` runs them. The loopback tests start
//! contrib-tx, a server mode and aud-rx in this process, as the lab does
//! with three hosts.
#![allow(dead_code)]

#[path = "../examples/fanout_bench.rs"]
mod fanout_bench;
