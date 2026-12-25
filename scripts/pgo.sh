#!/bin/bash
# Builds with profile-guided optimisation: the compiler is told which code a
# server and a receiver run, keeps that together and in line, and puts the rest
# out of the way. A shard that wakes, sends and sleeps again waits more for its
# instructions than for anything else, so this is worth more than any other
# setting of the build (docs/build-flags.md).
#
#   rustup component add llvm-tools
#   scripts/pgo.sh --example fanout_bench [more arguments for cargo build, but no -p]
#
# Trains with programs of this repository over the loopback interface (about
# half a minute, 512 sessions; needs `ulimit -n` of 2,048), then runs `cargo
# build --release` with the arguments and prints the flags it used. Linux.
#
# The profile fits the crates as this workspace builds them, not a program
# elsewhere that depends on them: such a program is trained by running itself,
# with the same three steps.
set -euo pipefail
cd "$(dirname "$0")/.."
[ $# -gt 0 ] || { sed -n 2,20p "$0"; exit 2; }
ulimit -n 2048
target=$(rustc -vV | sed -n 's/^host: //p')
root=${CARGO_TARGET_DIR:-$PWD/target}
out=$root/pgo
profdata=$(rustc --print sysroot)/lib/rustlib/$target/bin/llvm-profdata
[ -x "$profdata" ] || { echo "rustup component add llvm-tools"; exit 1; }
rm -rf "$out/raw"
mkdir -p "$out/raw"

# What the cryptography may leave on the stack was checked for the order in which
# the compiler usually works. With a profile it inlines once more before all
# else, and then the AES-GCM kernel `vaes-avx2` leaves a power of the hash key
# behind, and `aesni-avx` and `aesni` round keys (`tests/residue.rs`). So not that:
# neither here nor below, as a profile fits only code that was prepared alike.
flags="${RUSTFLAGS:-} -Cllvm-args=-disable-preinline"

# `--target` keeps the flags away from build scripts. `--workspace` in all three
# builds: Cargo joins the features of the packages it is asked for, another
# choice of them gives every function another name, and then the profile is for
# nothing, without a word.
RUSTFLAGS="$flags -Cprofile-generate=$out/raw" CARGO_TARGET_DIR=$out/generate \
  cargo build --release --target "$target" --workspace --example engine_fan --example engine_scale \
  --example netsim_bench
bin=$out/generate/$target/release/examples

trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
port=${PGO_PORT:-21480}
for io in epoll uring; do
  "$bin/engine_fan" serve listen=127.0.0.1:$port viewers=512 shards=4 io=$io secs=3 & server=$!
  sleep 0.3
  "$bin/engine_fan" view peer=127.0.0.1:$port viewers=512 threads=4 secs=3
  wait $server
  port=$((port + 1))
  for run in "SIDE=tx RUN=8 SHARED=1 PAY=1316" "SIDE=tx RUN=1 SHARED=1 PAY=160" \
    "SIDE=rx RUN=8 PAY=1316" "SIDE=rx RUN=1 PAY=1316" "SIDE=rx RUN=1 PAY=160"; do
    env $run IO=$io ENC=1 WARM=20 MEAS=40 EVENTS=0 "$bin/engine_scale"
  done
done
# Losses and what is done about them: what has not run is compiled as code that
# never does, and would be slower than without a profile.
"$bin/netsim_bench"

# The profile says nothing about code that handles secrets, `crypto.rs` with its
# modules and every crate of session-crypto: that is compiled as without one.
# With a profile `sign_hello` needs more of the stack than is wiped after it
# (`tests/handshake_residue.rs`), conditional moves may become branches, and a
# kernel that this CPU did not use would count as code that never runs.
secret=6crypto
for manifest in third_party/session-crypto/*/Cargo.toml; do
  crate=$(basename "$(dirname "$manifest")" | tr - _)
  secret="$secret|${#crate}$crate"
done
"$profdata" merge --no-function="$secret" -o "$out/merged.profdata" "$out/raw"

export RUSTFLAGS="$flags -Cprofile-use=$out/merged.profdata"
cargo build --release --target "$target" --workspace "$@"

# What the build that was asked for leaves behind. The two tests are built like it.
tests=$(CARGO_TARGET_DIR=$out/residue cargo test --release --target "$target" --workspace \
  --test residue --test handshake_residue --no-run --message-format=json 2>/dev/null |
  sed -n 's/.*"executable":"\([^"]*\)".*/\1/p')
residue=$(grep '/residue-' <<< "$tests") handshake=$(grep '/handshake_residue-' <<< "$tests")
crate() { grep -oE 'Cs[0-9A-Za-z]+_13wavey_rt_core' | sort -u; }
[ "$(nm "$residue" | crate)" = "$("$profdata" show --all-functions "$out/merged.profdata" | crate)" ] ||
  { echo "the profile does not fit the build"; exit 1; }
export WAVEY_RT_RESIDUE_LONG=1
"$residue" --nocapture | grep 'left on the stack'
"$handshake" > "$out/handshake.log" 2>&1 ||
  { grep -E '^(thread|test) |goes deeper' "$out/handshake.log"; echo "handshake_residue.rs FAILED: a handshake may leave a secret behind"; exit 1; }
echo "a handshake: nothing left behind"
[ "$(uname -m)" != x86_64 ] || scripts/stack_moves.sh "$residue"
echo "built in $root/$target/release with RUSTFLAGS='$RUSTFLAGS'"
