#!/bin/bash
# Tests the cryptography as it is compiled for AArch64 Linux, in QEMU's user mode on
# another machine: the quick tests, with the known answers of all of it, and above all
# what the two NEON kernels, a handshake and the signatures of `wavey-rt-identity` leave
# behind, which depends on the target and on the build. For a generic CPU and three
# others, and for the ways to link that `x86_64_builds.sh` also tries. (The kernels' own
# tests: `scripts/aarch64_linux.sh` in third_party/session-crypto/aes-gcm-simd.)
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
export WAVEY_RT_TEST_REQUIRE=neon-aes,neon-aes-eor3 WAVEY_RT_TEST_EMULATED=1
flags="-Clinker-flavor=ld.lld -Clink-self-contained=yes"
mkdir -p "$root"
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT

run() { # name, compiler flags, then the arguments of cargo test
  local name=$1 more=$2; shift 2
  CARGO_TARGET_DIR="$root/arm-$name" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="$flags $more" \
    cargo test --release -p wavey-rt-core --target $target "$@"
}
residue() { # name, compiler flags
  # Once for each kernel: a program that starts itself does not start in QEMU.
  for k in neon-aes neon-aes-eor3; do
    WAVEY_RT_AEAD=$k run "$1" "$2" --test residue --test handshake_residue -- --nocapture ||
      return 1
  done
  # It has a workspace, and with that a profile, of its own.
  CARGO_TARGET_DIR="$root/arm-$1/identity" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="$flags $2" \
    CARGO_PROFILE_RELEASE_LTO=${CARGO_PROFILE_RELEASE_LTO:-fat} \
    cargo test --release --manifest-path wavey-rt-identity/Cargo.toml --target $target \
    --test residue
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
start run tests "" --lib -- --nocapture crypto::
start profile thin "" LTO=thin
start profile fat "" LTO=fat
start profile fat-1-unit "" LTO=fat CODEGEN_UNITS=1
start profile no-lto "" LTO=false
start profile no-lto-1-unit "" LTO=false CODEGEN_UNITS=1
start profile opt-2 "" LTO=thin OPT_LEVEL=2
start profile opt-2-fat-1-unit "" OPT_LEVEL=2 LTO=fat CODEGEN_UNITS=1
start profile opt-2-no-lto "" OPT_LEVEL=2 LTO=false
start profile neoverse-n1 -Ctarget-cpu=neoverse-n1 LTO=thin
start profile neoverse-v2 -Ctarget-cpu=neoverse-v2 LTO=thin
start profile apple-m1 -Ctarget-cpu=apple-m1 LTO=thin
bad=0
for i in "${!ids[@]}"; do
  name=${names[$i]} log="$root/arm-${names[$i]}.log"
  if wait "${ids[$i]}"; then
    if [ "$name" = tests ]; then
      sed -n "s/^test result/$name: &/p" "$log"
    else
      # Two kernels were looked at, not none.
      [ "$(grep -c '^neon-.*calls, left on the stack: nothing' "$log")" = 2 ] || bad=1
      sed -n "s/^neon-.*calls/$name: &/p" "$log"
    fi
  else
    bad=1; echo "$name: FAILED"; tail -30 "$log" | cut -c1-400
  fi
done
[ $bad = 0 ] || { echo "AARCH64 LINUX: FAILED"; exit 1; }
echo "AARCH64 LINUX: OK"
