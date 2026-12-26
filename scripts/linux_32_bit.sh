#!/bin/bash
# Tests wavey-rt-core and wavey-rt-mio on Linux as 32-bit and big-endian
# processors have it, where engines run on epoll alone.
#
#   scripts/linux_32_bit.sh          32-bit x86, which an x86-64 Linux runs by itself
#   scripts/linux_32_bit.sh arm      ARMv7 in QEMU's user mode
#   scripts/linux_32_bit.sh power    64-bit big-endian POWER in QEMU's user mode
#
#   rustup target add i686-unknown-linux-musl armv7-unknown-linux-musleabihf \
#                     powerpc64-unknown-linux-musl
#
# In user mode QEMU stands in for the kernel as well, and wavey-rt-mio's tests
# find its faults (seen with 11.2): on ARM epoll_pwait2 returns 0 at once, on
# big-endian processors the segment size of a UDP_SEGMENT message reaches the
# host with its bytes swapped, SO_ATTACH_REUSEPORT_CBPF is refused, and waits
# are late. So only wavey-rt-core is tested there, the wire format with it; for
# the engine, boot a kernel of that processor (qemu-system-arm,
# qemu-system-s390x) with the test programs in its initramfs.
#
# Everything is linked by the `rust-lld` that comes with Rust. The target
# directory goes into CARGO_TARGET_DIR, or else `target/`. The declarations of
# the C library are checked by scripts/os_check.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
crates=(-p wavey-rt-core)
case ${1:-x86} in
  x86) target=i686-unknown-linux-musl runner=; crates+=(-p wavey-rt-mio) ;;
  arm) target=armv7-unknown-linux-musleabihf runner=${QEMU_ARM:-qemu-arm} ;;
  power) target=powerpc64-unknown-linux-musl runner=${QEMU_PPC64:-qemu-ppc64} ;;
  *) sed -n '2,/^set/s/^# \{0,1\}//p' "$0" >&2; exit 2 ;;
esac
[ $# -eq 0 ] || shift
host=$(rustc -vV | sed -n 's/^host: //p')
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$PWD/target}
# (For this target alone: one of the tests builds a program for the host.)
name=CARGO_TARGET_$(echo "$target" | tr a-z- A-Z_)
export "${name}_LINKER=$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
export "${name}_RUSTFLAGS=-Clinker-flavor=ld.lld -Clink-self-contained=yes -Ctarget-feature=+crt-static"
[ -z "$runner" ] || export "${name}_RUNNER=$runner"
exec cargo test --release "${crates[@]}" --target "$target" --no-fail-fast "$@"
