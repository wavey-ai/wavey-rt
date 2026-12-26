#!/bin/bash
# Everything that has to hold before a commit, for the whole workspace or for the
# crates that are named. For a build machine: it builds several times.
#
#   tools/check.sh [crate...]
set -euo pipefail
cd "$(dirname "$0")/.."
if [ $# = 0 ]; then
  set -- secret-bytes keccak-simd ml-kem-simd x25519-simd aes-gcm-simd ml-dsa-simd slh-dsa-simd blake3-simd test-support
fi
packages=(); for c in "$@"; do packages+=(--package "$c"); done
step() { echo "== $*"; "$@"; }
residue_tests() {
  step cargo test --quiet --release --package "$1" --test residue
  step cargo test --quiet --release --package "$1" --lib residue
}
# A build for x86-64 with AVX-512 throughout keeps other values in other registers: a
# look-up of x25519-simd left a secret mask in k0 there, which nothing can wipe, and no
# other build showed it (25 December 2026). Where the processor can run such a build.
v4=yes
for flag in avx512f avx512bw avx512cd avx512dq avx512vl; do
  grep -qw "$flag" /proc/cpuinfo 2> /dev/null || v4=
done
# On AArch64 Linux the compiler uses x18, which other systems keep for themselves: a
# secret was left there, and only a build for that target showed it (25 December 2026).
# Its tests of the stack and the registers, under qemu-user, where the tools are here.
arm=aarch64-unknown-linux-gnu
if command -v qemu-aarch64 > /dev/null && command -v aarch64-linux-gnu-gcc > /dev/null &&
  [ -d "$(rustc --print sysroot)/lib/rustlib/$arm/lib" ]; then
  export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
  export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER="qemu-aarch64 -L /usr/aarch64-linux-gnu"
else
  arm=
fi

echo "== nothing from outside the workspace, no build script, no macro crate"
[ "$(grep -c '^source = ' Cargo.lock)" = 0 ]
! find . -path ./target -prune -o -name build.rs -print | grep .
! grep -n 'proc-macro' */Cargo.toml

step cargo fmt --all --check
step cargo clippy --quiet "${packages[@]}" --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" step cargo doc --quiet --no-deps "${packages[@]}"
step cargo test --quiet "${packages[@]}"
step cargo test --quiet --release "${packages[@]}"
# The oldest compiler that is allowed makes other code, of which the same has to hold:
# what is left on the stack, and below, what depends on secrets.
old=$(rustup toolchain list | grep -o -m1 '^1\.92\.0[^ ]*' || true)
if [ -n "$old" ]; then
  CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/msrv step cargo "+$old" test --quiet --release "${packages[@]}"
else
  echo "== SKIPPED: Rust 1.92 is not installed here"
fi
for c in "$@"; do
  [ "$c" = test-support ] && continue
  if [ -e "$c/tests/residue.rs" ]; then
    # Another build has other frames: without LTO they are larger, for one.
    units=()
    if [ "$c" = aes-gcm-simd ]; then
      units=(CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1)
      echo "== SKIPPED: $c leaves something on the stack without LTO in several codegen units (its README says so); one unit instead"
    fi
    CARGO_PROFILE_RELEASE_LTO=off CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/no_lto \
      step env ${units[@]+"${units[@]}"} cargo test --quiet --release --package "$c" --test residue
    CARGO_PROFILE_RELEASE_LTO=off CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/no_lto \
      step env ${units[@]+"${units[@]}"} cargo test --quiet --release --package "$c" --lib residue
  fi
  if [ ! -e "$c/tests/residue.rs" ]; then
    :
  elif [ -n "$v4" ]; then
    RUSTFLAGS="${RUSTFLAGS:-} -C target-cpu=x86-64-v4" CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/v4 \
      residue_tests "$c"
  else
    echo "== SKIPPED: $c for x86-64-v4: this processor cannot run it, or this is not Linux"
  fi
  if [ ! -e "$c/tests/residue.rs" ]; then
    :
  elif [ -n "$arm" ]; then
    tests=(); for t in residue registers secret_key; do
      [ -e "$c/tests/$t.rs" ] && tests+=(--test "$t")
    done
    CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/aarch64 \
      step cargo test --quiet --release --target "$arm" --package "$c" "${tests[@]}"
    # The same tests that are in the crate itself, for kernels that it would not choose.
    CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/aarch64 \
      step cargo test --quiet --release --target "$arm" --package "$c" --lib residue
  else
    echo "== SKIPPED: $c for $arm under qemu-user: no qemu-aarch64, aarch64-linux-gnu-gcc or standard library here"
  fi
  step tools/no_division.sh "$c"
  if [ ! -e "$c/tests/memcheck.rs" ]; then
    echo "== $c has no tests/memcheck.rs"
  elif command -v valgrind > /dev/null; then
    step tools/memcheck.sh "$c" 2> >(tail -n 3 >&2)
    if [ -n "$old" ]; then
      echo "== the same with Rust 1.92"
      RUSTUP_TOOLCHAIN=$old CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/msrv \
        step tools/memcheck.sh "$c" 2> >(tail -n 3 >&2)
    fi
  else
    echo "== SKIPPED: no valgrind here"
  fi
  # Builds for size need the most of the stack, up to two times as much.
  if [ "$c" = aes-gcm-simd ]; then
    echo "== SKIPPED: the kernels of $c with AES instructions leave something on the stack in builds for size (25 December 2026); the others must not"
    kernels=portable
    if [ "$(uname -m)" = x86_64 ]; then
      kernels="bitsliced-avx2-pclmulqdq bitsliced-avx2 bitsliced-ssse3-pclmulqdq bitsliced-ssse3 portable"
    fi
    for level in s z; do
      for kernel in $kernels; do
        echo "== opt-level $level, $kernel"
        AES_GCM_SIMD_KERNEL=$kernel CARGO_PROFILE_RELEASE_OPT_LEVEL=$level CARGO_PROFILE_RELEASE_LTO=off \
          CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/opt_$level \
          step cargo test --quiet --release --package "$c" --test residue
      done
    done
  elif [ -e "$c/tests/residue.rs" ]; then
    # And one with little optimisation keeps values in registers that no other does:
    # ml-dsa-simd left two bytes there after signing (26 December 2026).
    for level in 1 s z; do
      CARGO_PROFILE_RELEASE_OPT_LEVEL=$level CARGO_PROFILE_RELEASE_LTO=off \
        CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/opt_$level \
        residue_tests "$c"
    done
  fi
done
echo "== all done"
