//! Runs the unit tests of the netsim benchmark harness
//! (`examples/netsim_bench.rs`): `cargo test` builds examples but does not run
//! the tests inside them, so the example is compiled here as a module.

#[allow(dead_code)]
#[path = "../examples/netsim_bench.rs"]
mod netsim_bench;
