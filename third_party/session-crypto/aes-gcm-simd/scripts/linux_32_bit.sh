#!/bin/bash
# Tests the crate as it is compiled for processors with 32-bit registers: for
# 32-bit x86, which an x86-64 Linux runs by itself, with `aesni`, `aesni-avx` and
# the portable kernel; and for ARMv7, in QEMU's user mode, with the portable
# kernel, whose planes are plain integers there. The unit tests and the tests of
# the API, and what is left on the stack in the builds that differ the most.
#
#   rustup target add i686-unknown-linux-musl armv7-unknown-linux-musleabihf
#   QEMU_ARM=/path/to/qemu-arm scripts/linux_32_bit.sh
#
# Everything is linked by the `rust-lld` that comes with Rust. The target
# directories go into CARGO_TARGET_DIR, or else `target/`.
set -euo pipefail
cd "$(dirname "$0")/.."
qemu=${QEMU_ARM:-qemu-arm}
"$qemu" --version | head -1
x86=i686-unknown-linux-musl arm=armv7-unknown-linux-musleabihf
host=$(rustc -vV | sed -n 's/^host: //p')
root=${CARGO_TARGET_DIR:-$PWD/target}
lld="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_I686_UNKNOWN_LINUX_MUSL_LINKER=$lld
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=$lld
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUNNER=$qemu
flags="-Clinker-flavor=ld.lld -Clink-self-contained=yes"
mkdir -p "$root"
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT

run() { # name, target, compiler flags, settings of the release profile, `--`, the arguments of cargo test
  local name=$1 target=$2 more=$3; shift 3
  while [ "$1" != -- ]; do export "CARGO_PROFILE_RELEASE_$1"; shift; done
  shift
  CARGO_TARGET_DIR="$root/32-$name" RUSTFLAGS="$flags $more" \
    cargo test --release -p aes-gcm-simd --target "$target" "$@"
}

names=() ids=()
start() { # as `run`
  # Four at a time.
  while [ "$(jobs -rp | wc -l)" -ge 4 ]; do sleep 0.2; done
  run "$@" > "$root/32-$1.log" 2>&1 & ids+=($!); names+=("$1")
}
residue="--test residue -- --nocapture"
# shellcheck disable=SC2086
{
  start x86-tests $x86 "" -- --lib --test api -- --skip soak
  start arm-tests $arm "" -- --lib --test api -- \
    --skip every_ --skip soak --skip long_inputs --skip counter_blocks_wrap --skip single_bit
  start x86 $x86 "" -- $residue
  start x86-fat $x86 "" LTO=fat -- $residue
  start x86-no-lto-1-unit $x86 "" LTO=false CODEGEN_UNITS=1 -- $residue
  start x86-opt-2 $x86 "" OPT_LEVEL=2 -- $residue
  start x86-opt-2-fat $x86 "" OPT_LEVEL=2 LTO=fat -- $residue
  start x86-native $x86 -Ctarget-cpu=native -- $residue
  start arm $arm "" -- $residue
  start arm-fat $arm "" LTO=fat -- $residue
  start arm-opt-2-fat $arm "" OPT_LEVEL=2 LTO=fat -- $residue
  start arm-neon $arm -Ctarget-feature=+neon -- $residue
}
bad=0
for i in "${!ids[@]}"; do
  name=${names[$i]} log="$root/32-${names[$i]}.log"
  if wait "${ids[$i]}"; then
    if [[ $name = *-tests ]]; then
      sed -n "s/^test result/$name: &/p" "$log"
    else
      # The kernels were looked at, and not none.
      grep -q '^portable: .* calls, left on the stack: nothing' "$log" || bad=1
      sed -nE "s/^(aesni|portable).*calls/$name: &/p" "$log"
    fi
  else
    bad=1; echo "$name: FAILED"; tail -30 "$log" | cut -c1-400
  fi
done
[ $bad = 0 ] || { echo "32-BIT LINUX: FAILED"; exit 1; }
echo "32-BIT LINUX: OK"
