#!/bin/bash
# Tests the two NEON kernels and the portable one (whose planes are NEON
# registers there) as they are compiled for AArch64 Linux, in QEMU's user mode on
# another machine: the quick tests, and above all what is left on the stack,
# which depends on the target and on the build. For a generic CPU and three
# others, and for the ways to link that `x86_64_builds.sh` also tries.
#
#   rustup target add aarch64-unknown-linux-musl
#   QEMU_AARCH64=/path/to/qemu-aarch64 scripts/aarch64_linux.sh
#
# Everything is linked by the `rust-lld` that comes with Rust. The target
# directories go into CARGO_TARGET_DIR, or else `target/`.
set -euo pipefail
cd "$(dirname "$0")/.."
qemu=${QEMU_AARCH64:-qemu-aarch64}
"$qemu" --version | head -1
target=aarch64-unknown-linux-musl
host=$(rustc -vV | sed -n 's/^host: //p')
root=${CARGO_TARGET_DIR:-$PWD/target}
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUNNER="$qemu -cpu max"
export AES_GCM_SIMD_TEST_REQUIRE=neon-aes,neon-aes-eor3 AES_GCM_SIMD_TEST_EMULATED=1
flags="-Clinker-flavor=ld.lld -Clink-self-contained=yes"
mkdir -p "$root"
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT

run() { # name, compiler flags, then the arguments of cargo test
  local name=$1 more=$2; shift 2
  CARGO_TARGET_DIR="$root/arm-$name" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="$flags $more" \
    cargo test --release -p aes-gcm-simd --target $target "$@"
}
residue() { # name, compiler flags
  # Once for each kernel, to run them side by side.
  for k in neon-aes neon-aes-eor3 portable; do
    AES_GCM_SIMD_KERNEL=$k run "$1" "$2" --test residue -- --nocapture || return 1
  done
}
profile() { # name, compiler flags, what the release profile has instead of its own
  local setting
  for setting in "${@:3}"; do export "CARGO_PROFILE_RELEASE_$setting"; done
  residue "$1" "$2"
}

names=() ids=()
start() { # a function and its arguments, the first of them a name
  "$@" > "$root/arm-$2.log" 2>&1 & ids+=($!); names+=("$2")
}
start run tests "" --lib -- --nocapture \
  --skip every_ --skip soak --skip long_inputs --skip counter_blocks --skip single_bit
start residue generic ""
start profile fat "" LTO=fat
start profile fat-1-unit "" LTO=fat CODEGEN_UNITS=1
start profile no-lto "" LTO=false
start profile no-lto-1-unit "" LTO=false CODEGEN_UNITS=1
start profile opt-2 "" OPT_LEVEL=2
start profile opt-2-fat "" OPT_LEVEL=2 LTO=fat
start profile opt-2-fat-1-unit "" OPT_LEVEL=2 LTO=fat CODEGEN_UNITS=1
start profile opt-2-no-lto "" OPT_LEVEL=2 LTO=false
start residue neoverse-n1 -Ctarget-cpu=neoverse-n1
start residue neoverse-v2 -Ctarget-cpu=neoverse-v2
start profile neoverse-v2-opt-2 -Ctarget-cpu=neoverse-v2 OPT_LEVEL=2 LTO=fat
start residue apple-m1 -Ctarget-cpu=apple-m1
bad=0
for i in "${!ids[@]}"; do
  name=${names[$i]} log="$root/arm-${names[$i]}.log"
  if wait "${ids[$i]}"; then
    if [ "$name" = tests ]; then
      sed -n "s/^test result/$name: &/p" "$log"
    else
      # Three kernels were looked at, not none.
      [ "$(grep -cE '^(neon-|portable).*calls, left on the stack: nothing' "$log")" = 3 ] || bad=1
      sed -nE "s/^(neon-|portable).*calls/$name: &/p" "$log"
    fi
  else
    bad=1; echo "$name: FAILED"; tail -30 "$log" | cut -c1-400
  fi
done
[ $bad = 0 ] || { echo "AARCH64 LINUX: FAILED"; exit 1; }
echo "AARCH64 LINUX: OK"
