//! Runs the tests of the WAN lab harness (`examples/wan_bench.rs`): its
//! datapaths (epoll, and io_uring on Linux) against loopback sockets and
//! whole `wan-tx` / `wan-rx` / `wan-relay` / `wan-swarm-*` runs on each.
//! `cargo test` builds examples but does not run the tests inside them, so
//! the example is compiled here as a module.

#[allow(dead_code)]
#[path = "../examples/wan_bench.rs"]
mod wan_bench;
