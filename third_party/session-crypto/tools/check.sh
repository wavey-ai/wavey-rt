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
  step cargo test --quiet --release --package "$1" --test 'residue*'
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
arm_target=aarch64-unknown-linux-gnu
arm=$arm_target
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

# Rust 1.92 again, in builds for processors that have the instructions of the kernels. It
# loses `#[inline(never)]` next to `#[target_feature]`, and in such builds nothing else keeps
# a function from being inlined: blake3-simd left words of every short hash on the stack, and
# with one codegen unit those of the kernel of `derive_two` (26 December 2026). The nightly
# does not do that. The builds are side by side, each with a directory of its own.
#
# `opt-level` 2 for the machine's own processor: with AVX-512, keccak-simd left a part of the
# seed below what it wiped, and with `opt-level` 3 it did not (26 December 2026). Fat LTO and
# one codegen unit elsewhere: more is inlined there, also the functions of blake3-simd into
# their callers, for which it has a second build for the machine's own processor. For
# keccak-simd such a build takes minutes and has shown nothing; it gets thin LTO.
residue=() in_one=() keccak=() blake3=()
for c in "$@"; do
  if [ "$c" = test-support ] || [ ! -e "$c/tests/residue.rs" ]; then continue; fi
  residue+=(--package "$c")
  case $c in
    keccak-simd) keccak=(--package "$c") ;;
    blake3-simd) blake3=(--package "$c") in_one+=(--package "$c") ;;
    *) in_one+=(--package "$c") ;;
  esac
done
if [ -n "$old" ] && [ ${#residue[@]} -gt 0 ]; then
  names=() pids=()
  # A name, the processor, LTO, the codegen units, the opt-level, and what else cargo gets:
  # the crates, of which there may be none.
  start() {
    local name=$1 cpu=$2 lto=$3 units=$4 level=$5; shift 5
    [[ "$*" == *--package* ]] || return 0
    local dir=${CARGO_TARGET_DIR:-target}/msrv_$name
    mkdir -p "$dir"
    names+=("$name")
    RUSTFLAGS="${RUSTFLAGS:-} -C target-cpu=$cpu" CARGO_PROFILE_RELEASE_LTO=$lto \
      CARGO_PROFILE_RELEASE_CODEGEN_UNITS=$units CARGO_PROFILE_RELEASE_OPT_LEVEL=$level \
      CARGO_TARGET_DIR=$dir \
      cargo "+$old" test --quiet --release --no-fail-fast "$@" --test 'residue*' \
      > "$dir/log" 2>&1 &
    pids+=($!)
  }
  start native native thin 16 2 "${residue[@]}"
  start native_in_one native fat 1 3 ${blake3[@]+"${blake3[@]}"}
  if grep -qw avx2 /proc/cpuinfo 2> /dev/null; then
    start v3_in_one x86-64-v3 fat 1 3 ${in_one[@]+"${in_one[@]}"}
    start v3 x86-64-v3 thin 16 3 ${keccak[@]+"${keccak[@]}"}
  fi
  # There NEON is in every build, so that this one needs no processor of its own.
  if [ -n "$arm" ] && [ -d "$(rustc "+$old" --print sysroot)/lib/rustlib/$arm/lib" ]; then
    start arm_in_one generic fat 1 3 --target "$arm" ${in_one[@]+"${in_one[@]}"}
    start arm generic thin 16 3 --target "$arm" ${keccak[@]+"${keccak[@]}"}
  else
    echo "== SKIPPED: the residue tests with Rust 1.92 for $arm_target"
  fi
  failed=
  for i in "${!pids[@]}"; do
    log=${CARGO_TARGET_DIR:-target}/msrv_${names[$i]}/log
    if wait "${pids[$i]}"; then
      echo "== residue tests with Rust 1.92, ${names[$i]}: $(grep -c '^test result: ok' "$log") programs, all right"
    else
      failed=yes
      echo "== residue tests with Rust 1.92, ${names[$i]}: FAILED"
      cat "$log"
    fi
  done
  [ -z "$failed" ]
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
    tests=(); for t in residue residue_in_callers registers secret_key; do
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
