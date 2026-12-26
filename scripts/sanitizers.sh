#!/usr/bin/env bash
# ThreadSanitizer (`thread`) or AddressSanitizer with LeakSanitizer (`address`)
# over the tests of wavey-rt-mio and wavey-rt and over the example
# `thread_stress`, on epoll and on io_uring. The standard library is built with
# the sanitizer too (`rustup component add rust-src`), or it would report races
# in what it cannot see. Linux on x86-64 or AArch64.
#
#   scripts/sanitizers.sh thread|address [seconds of thread_stress, 60]
#
# It ends with the number of reports of the tool itself; the tests fail for
# other reasons as well. Failures that are no findings:
# * Limits on time, on system calls per datagram or on memory: everything takes
#   5 to 20 times as long, and freed memory is kept for a while.
#   (`runtime_end` under AddressSanitizer, `gated_loop_reads_every_datagram`,
#   `feedback_wait`, `handshake_storm`; `async_api` when no queue got full.)
# * `frozen_thread`: ThreadSanitizer hands a signal over only when the thread
#   next calls into its runtime. Under AddressSanitizer an I/O thread waits now
#   and then with a plain FUTEX_WAIT, which no lock of the standard library
#   uses: the runtime of the tool or the C library.
# * `msghdr` or `Trains` leaked by a test that drops a ring on another thread
#   than its own: given up on purpose (see `wavey_rt_mio::uring`, "Threads").
#   (All of the 13 reports of AddressSanitizer on 26 December 2026.)
#
# What the tools cannot see: what the kernel does with a ring's buffers (the
# tests `uring_*` compare what arrives), and a wake-up that is lost
# (`tools/model-check`, `tools/async-check`).
#
# The target directory goes into CARGO_TARGET_DIR, or else `target/`.
set -uo pipefail
cd "$(dirname "$0")/.."
kind=${1:?thread or address}
seconds=${2:-60}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$PWD/target}/sanitizer-$kind
export RUSTFLAGS="${RUSTFLAGS:-} -Zsanitizer=$kind"
export TSAN_OPTIONS=${TSAN_OPTIONS:-second_deadlock_stack=1}
export ASAN_OPTIONS=${ASAN_OPTIONS:-detect_stack_use_after_return=1}
build=(-Zbuild-std --target "$(uname -m)-unknown-linux-gnu" -p wavey-rt)
all=$CARGO_TARGET_DIR/output.txt
mkdir -p "$CARGO_TARGET_DIR"
failed=0
run() { "$@" 2>&1 | tee -a "$all" || failed=1; }
: > "$all"
for io in epoll uring; do
    export WAVEY_RT_ENGINE_IO=$io
    echo "== $kind, $io"
    # (Four at a time: a test for each CPU, and many miss their time limits.)
    run cargo test "${build[@]}" -p wavey-rt-mio --tests --no-fail-fast -- --test-threads=4
    run cargo run "${build[@]}" --example thread_stress -- secs="$seconds" io=$io stray=0
done
echo "== reports: $(grep -cE 'WARNING: ThreadSanitizer|ERROR: (Address|Leak)Sanitizer' "$all") (all output: $all)"
exit $failed
