#!/usr/bin/env bash
# Compares the declarations in wavey-rt-mio/src/os/libc with those of the
# `libc` crate (`windows-sys` on Windows): each constant, the size, alignment
# and fields of each struct, the arguments of each function and the symbol it
# calls. The compiler does it (tools/os-check), so no target has to run or
# link anything.
#
#   scripts/os_check.sh [target...]
#
# Without arguments: every target below. A target whose standard library is
# not installed (`rustup target add ...`) is reported and left out; or it is
# built, with BUILD_STD=1 (nightly and `rustup component add rust-src`), and
# then the targets that have none to install are checked as well. The script
# fails if a comparison does, or if no target could be checked. On the machine
# itself `cargo test --manifest-path tools/os-check/Cargo.toml` checks more.
set -euo pipefail
cd "$(dirname "$0")/../tools/os-check"

TARGETS=(
  x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu riscv64gc-unknown-linux-gnu
  loongarch64-unknown-linux-gnu powerpc64le-unknown-linux-gnu
  x86_64-unknown-linux-musl aarch64-unknown-linux-musl x86_64-unknown-linux-ohos
  i686-unknown-linux-gnu i686-unknown-linux-musl armv7-unknown-linux-gnueabihf
  armv7-unknown-linux-musleabihf x86_64-unknown-linux-gnux32
  s390x-unknown-linux-gnu sparc64-unknown-linux-gnu powerpc64-unknown-linux-musl
  aarch64-linux-android x86_64-linux-android armv7-linux-androideabi i686-linux-android
  aarch64-apple-darwin x86_64-apple-darwin aarch64-apple-ios aarch64-apple-tvos
  x86_64-unknown-freebsd i686-unknown-freebsd x86_64-unknown-netbsd
  x86_64-unknown-illumos sparcv9-sun-solaris
  x86_64-pc-windows-msvc aarch64-pc-windows-msvc i686-pc-windows-msvc
)
[ -z "${BUILD_STD:-}" ] || TARGETS+=(
  x86_64-unknown-openbsd x86_64-unknown-dragonfly aarch64-unknown-netbsd
  powerpc64le-unknown-freebsd x86_64-pc-solaris aarch64-unknown-illumos
  mips64el-unknown-linux-gnuabi64 mips64el-unknown-linux-muslabi64
  loongarch64-unknown-linux-ohos riscv64gc-unknown-linux-musl riscv64-linux-android
  aarch64-apple-visionos aarch64-apple-watchos
)
[ $# -eq 0 ] || TARGETS=("$@")

rustc=${RUSTC:-rustc}
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
checked=0 failed=0
for target in "${TARGETS[@]}"; do
  std=()
  if [ ! -d "$("$rustc" --print target-libdir --target "$target" 2>/dev/null)" ]; then
    if [ -z "${BUILD_STD:-}" ]; then
      echo "skipped  $target (its standard library is not installed)"
      continue
    fi
    std=(-Zbuild-std=std,panic_abort)
  fi
  if ! cargo rustc ${std[@]+"${std[@]}"} --quiet --lib --target "$target" -- -C no-prepopulate-passes \
      --emit "llvm-ir=$out/$target.ll" >"$out/log" 2>&1; then
    echo "FAILED   $target"
    grep -A 4 '^error' "$out/log" | head -60
    failed=1
    continue
  fi
  checked=$((checked + 1))
  # The tables of functions hold two pointers for each, ours and the other
  # crate's: the same symbol twice.
  if ! names=$(python3 -I - "$out/$target.ll" <<'PY'
import re, sys
text = open(sys.argv[1]).read()
count, wrong = 0, []
for line in text.splitlines():
    if not re.match(r"@\S+ = .*constant (<\{ ptr|\[\d+ x ptr)", line):
        continue
    names = re.findall(r'ptr @("[^"]*"|[\w.$?\\]+)', line)
    if len(names) < 2 or len(names) % 2 or any("alloc_" in n for n in names):
        continue
    for ours, theirs in zip(names[::2], names[1::2]):
        count += 1
        if ours != theirs:
            wrong.append(f"{ours} here, {theirs} there")
print(f"{count} functions" + "".join("\n         " + w for w in wrong))
sys.exit(bool(wrong) or count < 3)
PY
  ); then
    echo "FAILED   $target: $names"
    failed=1
    continue
  fi
  echo "ok       $target ($names)"
done
echo "$checked targets checked"
[ "$failed" = 0 ] && [ "$checked" -gt 0 ]
