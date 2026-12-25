#!/usr/bin/env bash
# Runs the tests of wavey-rt-mio and wavey-rt on the poller that Windows,
# illumos and Solaris get (wavey-rt-mio/src/os/scan.rs), on this machine: Linux,
# macOS or a BSD. On Linux as root it also covers a network that loses the
# datagrams which wake a thread (wavey-rt/tests/lost_wake.rs).
#
#   scripts/portable_poller.sh [arguments of cargo test...]
#
# The target directory goes into CARGO_TARGET_DIR, or else `target/`.
set -euo pipefail
cd "$(dirname "$0")/.."
# (A directory of its own: other flags, so everything is built again.)
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$PWD/target}/portable-poller
export RUSTFLAGS="${RUSTFLAGS:-} --cfg wavey_rt_scan"
# With the engines on it as well, not on io_uring.
export WAVEY_RT_ENGINE_IO=epoll
exec cargo test --release -p wavey-rt-mio -p wavey-rt --no-fail-fast "$@"
