#!/bin/bash
# Tests wavey-rt-core and wavey-rt-mio on Linux as 32-bit and big-endian
# processors have it, where engines run on epoll alone: on 32-bit x86, which an
# x86-64 Linux runs by itself; and in QEMU's user mode on ARMv7 and on a 64-bit
# big-endian POWER.
#
#   rustup target add i686-unknown-linux-musl armv7-unknown-linux-musleabihf \
#                     powerpc64-unknown-linux-musl
#   scripts/linux_32_bit.sh [x86|arm|power...]           (without arguments: x86)
#
# QEMU is slow, and hands on fewer socket options than Linux has: tests that
# measure time or need those options can fail there and be right.
#
# Everything is linked by the `rust-lld` that comes with Rust. The target
# directories go into CARGO_TARGET_DIR, or else `target/`. The declarations of
# the C library are checked by scripts/os_check.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
host=$(rustc -vV | sed -n 's/^host: //p')
lld="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$PWD/target}/linux-32-bit
export RUSTFLAGS="-Clinker-flavor=ld.lld -Clink-self-contained=yes -Ctarget-feature=+crt-static"
export CARGO_TARGET_I686_UNKNOWN_LINUX_MUSL_LINKER=$lld
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=$lld
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUNNER=${QEMU_ARM:-qemu-arm}
export CARGO_TARGET_POWERPC64_UNKNOWN_LINUX_MUSL_LINKER=$lld
export CARGO_TARGET_POWERPC64_UNKNOWN_LINUX_MUSL_RUNNER=${QEMU_PPC64:-qemu-ppc64}
[ $# -gt 0 ] || set -- x86
failed=0
for name in "$@"; do
  case $name in
    x86) target=i686-unknown-linux-musl ;;
    arm) target=armv7-unknown-linux-musleabihf ;;
    power) target=powerpc64-unknown-linux-musl ;;
    *) sed -n '2,/^set/s/^# \{0,1\}//p' "$0" >&2; exit 2 ;;
  esac
  cargo test --release -p wavey-rt-core -p wavey-rt-mio --lib --tests --no-fail-fast \
    --target "$target" || failed=1
done
exit "$failed"
