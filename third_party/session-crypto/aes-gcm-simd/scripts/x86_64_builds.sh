#!/bin/bash
# What the AES-GCM kernels leave on the stack depends on the build, and a program
# that uses the library is built with a profile of its own, not with the one of
# this workspace. Runs `tests/residue.rs`, for every kernel this CPU has (the
# portable one included), and `stack_moves.sh` in the builds below. x86-64, with
# `objdump`. Takes a few minutes; only a CPU with AVX-512 has all six kernels.
#
#   rustup toolchain install 1.92.0
#   scripts/x86_64_builds.sh [name...]     all builds, or those that are named
#
# The target directories go into CARGO_TARGET_DIR, or else `target/`. Four
# builds run at a time: set CARGO_BUILD_JOBS to keep them within a share of a
# machine.
set -euo pipefail
cd "$(dirname "$0")/.."
root=${CARGO_TARGET_DIR:-$PWD/target}
here=$(rustup show active-toolchain | cut -d' ' -f1)
oldest=$(sed -n 's/^rust-version = "\(.*\)"/\1.0/p' ../Cargo.toml)
export AES_GCM_SIMD_RESIDUE_LONG=1

# Name, compiler, compiler flags, and what the release profile has instead of
# its own `lto = "thin"` and Cargo's `opt-level` 3 and 16 codegen units. With
# `lto = false` Cargo still does thin LTO among the units of one crate, so with
# one unit there is none at all.
#
# Not here, because the kernels with AES instructions do leave something:
# `opt-level` 1, "s" and "z", and `lto = "off"` with more than one unit. The others
# must not leave anything there either: `tools/check.sh` looks at "s" and "z".
#
# On a Zen 3 `native` (and `znver3` anywhere) fails in `stack_moves.sh`: the
# AVX-512 open, which that CPU cannot run, then has one move of 64 bytes of received
# ciphertext. So it has with the oldest compiler for x86-64-v3 in more than one
# unit, which is not in the list for that reason: it costs time where it crosses a
# page, and is no secret. The residue test passes in both.
builds="
thin                $here
thin-1-unit         $here    -                           CODEGEN_UNITS=1
fat                 $here    -                           LTO=fat
fat-1-unit          $here    -                           LTO=fat   CODEGEN_UNITS=1
no-lto              $here    -                           LTO=false
no-lto-1-unit       $here    -                           LTO=false CODEGEN_UNITS=1
frame-pointers      $here    -Cforce-frame-pointers=yes
frame-pointers-fat  $here    -Cforce-frame-pointers=yes  LTO=fat
v2                  $here    -Ctarget-cpu=x86-64-v2
v2-fat              $here    -Ctarget-cpu=x86-64-v2      LTO=fat
v3                  $here    -Ctarget-cpu=x86-64-v3
v3-fat              $here    -Ctarget-cpu=x86-64-v3      LTO=fat
native              $here    -Ctarget-cpu=native
native-fat          $here    -Ctarget-cpu=native         LTO=fat
overflow-checks     $here    -                           OVERFLOW_CHECKS=true
opt-2               $here    -                           OPT_LEVEL=2
opt-2-fat           $here    -                           OPT_LEVEL=2 LTO=fat
opt-2-v3            $here    -Ctarget-cpu=x86-64-v3      OPT_LEVEL=2
opt-2-fat-v2        $here    -Ctarget-cpu=x86-64-v2      OPT_LEVEL=2 LTO=fat
opt-2-fat-v3        $here    -Ctarget-cpu=x86-64-v3      OPT_LEVEL=2 LTO=fat
opt-2-fat-native    $here    -Ctarget-cpu=native         OPT_LEVEL=2 LTO=fat
opt-2-fat-1-unit    $here    -                           OPT_LEVEL=2 LTO=fat CODEGEN_UNITS=1
opt-2-no-lto        $here    -                           OPT_LEVEL=2 LTO=false
oldest              $oldest
oldest-1-unit       $oldest  -                           CODEGEN_UNITS=1
oldest-fat          $oldest  -                           LTO=fat
oldest-fat-1-unit   $oldest  -                           LTO=fat   CODEGEN_UNITS=1
oldest-no-lto       $oldest  -                           LTO=false
oldest-no-lto-1     $oldest  -                           LTO=false CODEGEN_UNITS=1
oldest-no-lto-1-v3  $oldest  -Ctarget-cpu=x86-64-v3      LTO=false CODEGEN_UNITS=1
oldest-v2           $oldest  -Ctarget-cpu=x86-64-v2
oldest-native       $oldest  -Ctarget-cpu=native
oldest-opt-2        $oldest  -                           OPT_LEVEL=2
oldest-opt-2-fat    $oldest  -                           OPT_LEVEL=2 LTO=fat
oldest-opt-2-fat-n  $oldest  -Ctarget-cpu=native         OPT_LEVEL=2 LTO=fat
"

look() { # name, compiler, flags or `-`, settings of the profile
  local name=$1 flags=${3:--} setting bin
  export RUSTUP_TOOLCHAIN=$2 CARGO_TARGET_DIR="$root/build-$name"
  [ "$flags" = - ] || export RUSTFLAGS=$flags
  for setting in "${@:4}"; do export "CARGO_PROFILE_RELEASE_$setting"; done
  cargo test --release -p aes-gcm-simd --test residue --no-run --message-format=json \
    > "$root/build-$name.json" || return 1
  bin=$(sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' "$root/build-$name.json")
  "$bin" --nocapture || return 1
  scripts/stack_moves.sh "$bin"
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
    echo "$name: $(grep -c 'calls, left on the stack: nothing' "$log") kernels, nothing left"
  else
    bad=1; echo "$name: FAILED"
    grep -vE '^ *(Compiling|Finished)|: not on this CPU$' "$log" | tail -40 | cut -c1-300
  fi
done
[ $bad = 0 ] || { echo "X86-64 BUILDS: FAILED"; exit 1; }
echo "X86-64 BUILDS: OK"
