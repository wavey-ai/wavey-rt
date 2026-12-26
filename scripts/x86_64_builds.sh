#!/bin/bash
# What the AES-GCM kernels and a handshake leave on the stack, in registers and in
# freed memory depends on the build, and a program that uses the library is built
# with a profile of its own, not with the one of this workspace. Runs
# `tests/residue.rs`, for every kernel this CPU has, `tests/handshake_residue.rs`, the
# test of the signatures in `wavey-rt-identity` and `stack_moves.sh` in the builds below. x86-64, with `objdump`. Takes a few
# minutes; only a CPU with AVX-512 has all ten kernels.
#
#   rustup toolchain install 1.92.0
#   scripts/x86_64_builds.sh [name...]     all builds, or those that are named
#
# The target directories go into CARGO_TARGET_DIR, or else `target/`.
set -euo pipefail
cd "$(dirname "$0")/.."
root=${CARGO_TARGET_DIR:-$PWD/target}
here=$(rustup show active-toolchain | cut -d' ' -f1)
oldest=$(sed -n 's/^rust-version = "\(.*\)"/\1.0/p' Cargo.toml)
export WAVEY_RT_RESIDUE_LONG=1

# Name, compiler, compiler flags, and what the release profile has instead of
# its own `lto = "fat"` and Cargo's `opt-level` 3 and 16 codegen units. With
# `lto = false` Cargo still does thin LTO among the units of one crate, so with
# one unit there is none at all.
#
# Not here, because it does leave something: `opt-level` 1 and "s", and
# `lto = "off"` with more than one unit. The same goes for a profile
# (`-Cprofile-use`) unless it is made as in `pgo.sh`, which looks at that build.
#
# On a Zen 3 `native` and `oldest-native` fail in `stack_moves.sh`: the AVX-512 open, which that CPU
# cannot run, then has one move of 64 bytes of received ciphertext. That is no secret, and
# costs time where it crosses a page.
builds="
thin                $here    -                           LTO=thin
thin-1-unit         $here    -                           LTO=thin  CODEGEN_UNITS=1
fat                 $here    -                           LTO=fat
fat-1-unit          $here    -                           LTO=fat   CODEGEN_UNITS=1
no-lto              $here    -                           LTO=false
no-lto-1-unit       $here    -                           LTO=false CODEGEN_UNITS=1
frame-pointers      $here    -Cforce-frame-pointers=yes  LTO=thin
frame-pointers-fat  $here    -Cforce-frame-pointers=yes  LTO=fat
v3                  $here    -Ctarget-cpu=x86-64-v3      LTO=thin
v3-fat              $here    -Ctarget-cpu=x86-64-v3      LTO=fat
native              $here    -Ctarget-cpu=native         LTO=thin
native-fat          $here    -Ctarget-cpu=native         LTO=fat
overflow-checks     $here    -                           LTO=thin  OVERFLOW_CHECKS=true
opt-2               $here    -                           LTO=thin  OPT_LEVEL=2
opt-2-fat-1-unit    $here    -                           OPT_LEVEL=2 LTO=fat CODEGEN_UNITS=1
opt-2-no-lto        $here    -                           OPT_LEVEL=2 LTO=false
oldest              $oldest  -                           LTO=thin
oldest-1-unit       $oldest  -                           LTO=thin  CODEGEN_UNITS=1
oldest-fat          $oldest  -                           LTO=fat
oldest-fat-1-unit   $oldest  -                           LTO=fat   CODEGEN_UNITS=1
oldest-no-lto       $oldest  -                           LTO=false
oldest-no-lto-1     $oldest  -                           LTO=false CODEGEN_UNITS=1
oldest-no-lto-1-v3  $oldest  -Ctarget-cpu=x86-64-v3      LTO=false CODEGEN_UNITS=1
oldest-fat-1-v3     $oldest  -Ctarget-cpu=x86-64-v3      LTO=fat   CODEGEN_UNITS=1
oldest-native       $oldest  -Ctarget-cpu=native         LTO=thin
oldest-opt-2        $oldest  -                           LTO=thin  OPT_LEVEL=2
"

look() { # name, compiler, flags or `-`, settings of the profile
  local name=$1 flags=${3:--} setting bin
  export RUSTUP_TOOLCHAIN=$2 CARGO_TARGET_DIR="$root/build-$name"
  [ "$flags" = - ] || export RUSTFLAGS=$flags
  for setting in "${@:4}"; do export "CARGO_PROFILE_RELEASE_$setting"; done
  cargo test --release -p wavey-rt-core --test residue --test handshake_residue --no-run \
    --message-format=json > "$root/build-$name.json" || return 1
  bin=$(sed -n 's/.*"executable":"\([^"]*\/handshake_residue-[^"]*\)".*/\1/p' "$root/build-$name.json")
  "$bin" || return 1
  bin=$(sed -n 's/.*"executable":"\([^"]*\/residue-[^"]*\)".*/\1/p' "$root/build-$name.json")
  "$bin" --nocapture || return 1
  scripts/stack_moves.sh "$bin" || return 1
  # It has a workspace, and with that a profile, of its own.
  CARGO_PROFILE_RELEASE_LTO=${CARGO_PROFILE_RELEASE_LTO:-fat} CARGO_TARGET_DIR="$root/build-$name/identity" \
    cargo test --release --manifest-path wavey-rt-identity/Cargo.toml --test residue
}

mkdir -p "$root"
bad=0 names=() ids=()
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
while read -r name rest; do
  [ -n "$name" ] || continue
  [ $# = 0 ] || [[ " $* " = *" $name "* ]] || continue
  # Four at a time.
  while [ "$(jobs -rp | wc -l)" -ge 4 ]; do sleep 0.2; done
  # shellcheck disable=SC2086
  look $name $rest > "$root/build-$name.log" 2>&1 & ids+=($!) names+=("$name")
done <<< "$builds"
[ ${#names[@]} -gt 0 ] || { echo "no such build: $*"; exit 1; }
for i in "${!ids[@]}"; do
  name=${names[$i]} log="$root/build-${names[$i]}.log"
  if wait "${ids[$i]}"; then
    echo "$name: $(grep -c 'calls, left on the stack: nothing' "$log") kernels, a handshake and signatures, nothing left"
  else
    bad=1; echo "$name: FAILED"
    grep -vE '^ *(Compiling|Finished)|: not on this CPU$' "$log" | tail -40 | cut -c1-300
  fi
done
[ $bad = 0 ] || { echo "X86-64 BUILDS: FAILED"; exit 1; }
echo "X86-64 BUILDS: OK"
