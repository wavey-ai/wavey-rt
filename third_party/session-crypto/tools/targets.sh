#!/bin/bash
# Type-checks the libraries for the systems and processors that wavey-rt builds
# for. It needs the standard library of each (rustup target add); what is not
# installed is named and skipped.
#
#   tools/targets.sh [cargo arguments]
#
# TARGETS   other targets
# SYSROOT   where the standard libraries are, if not in the toolchain
set -uo pipefail
cd "$(dirname "$0")/.."
TARGETS=${TARGETS:-"
  x86_64-unknown-linux-gnu x86_64-unknown-linux-musl i686-unknown-linux-gnu
  aarch64-unknown-linux-gnu aarch64-unknown-linux-musl aarch64-unknown-linux-ohos
  riscv64gc-unknown-linux-gnu loongarch64-unknown-linux-gnu powerpc64le-unknown-linux-gnu
  aarch64-linux-android x86_64-linux-android armv7-linux-androideabi i686-linux-android
  aarch64-apple-darwin x86_64-apple-darwin aarch64-apple-ios aarch64-apple-tvos
  x86_64-unknown-freebsd i686-unknown-freebsd
  x86_64-pc-windows-msvc x86_64-pc-windows-gnu aarch64-pc-windows-msvc i686-pc-windows-msvc"}
SYSROOT=${SYSROOT:-$(rustc --print sysroot)}
export RUSTFLAGS="--sysroot=$SYSROOT ${RUSTFLAGS:-}"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/targets
failed=0
for t in $TARGETS; do
  if [ ! -d "$SYSROOT/lib/rustlib/$t/lib" ]; then
    echo "SKIP  $t: no standard library"
  elif out=$(cargo check --quiet --workspace --exclude test-support --target "$t" "$@" 2>&1); then
    echo "ok    $t${out:+, with warnings: $(grep -m1 '^warning' <<< "$out")}"
  else
    failed=1
    echo "FAIL  $t"
    grep -A6 '^error' <<< "$out" | head -20
  fi
done
exit $failed
