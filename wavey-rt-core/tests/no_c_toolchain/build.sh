#!/bin/sh
# Proof that wavey-rt builds with no C compiler, no assembler and no system
# linker: the whole workspace, every target (libraries, examples, tests,
# build scripts, proc macros), for aarch64 and x86_64 Linux, in a container
# that has none of them. Run from the repository root on an arm64 machine:
#
#   docker run --rm -v "$PWD":/src:ro -e CARGO_TARGET_DIR=/target -w /src \
#     debian:trixie wavey-rt-core/tests/no_c_toolchain/build.sh
#
# What the container gets besides the Rust toolchain (rustup, with rust-lld):
#   libc6-dev, libgcc-14-dev                      crt*.o, libc.so, libgcc_s.so (aarch64)
#   libc6-dev-amd64-cross, libgcc-14-dev-amd64-cross   the same for x86_64
# Those packages hold start files, link stubs and headers; none contains a
# compiler, an assembler or a linker (the script checks).
set -e
TOOLCHAIN=${RUSTUP_TOOLCHAIN:-nightly-2026-12-23}
here=$(cd "$(dirname "$0")" && pwd)
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends ca-certificates curl \
  libc6-dev libgcc-14-dev libc6-dev-amd64-cross libgcc-14-dev-amd64-cross >/dev/null

echo "== C toolchain programs on PATH (must be none):"
found=0
for p in cc gcc g++ c++ clang clang++ cpp tcc as ld ld.bfd ld.gold nasm yasm make cmake \
         aarch64-linux-gnu-gcc x86_64-linux-gnu-gcc x86_64-linux-gnu-as x86_64-linux-gnu-ld; do
  if command -v "$p"; then found=1; fi
done
[ "$found" = 0 ] || { echo "a C toolchain is installed: this proves nothing"; exit 1; }
echo "(none)"

if ! command -v rustup >/dev/null; then
  curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none >/dev/null 2>&1
  . "${CARGO_HOME:-$HOME/.cargo}/env"
fi
rustup toolchain install "$TOOLCHAIN" --profile minimal -t x86_64-unknown-linux-gnu >/dev/null 2>&1
export RUSTUP_TOOLCHAIN="$TOOLCHAIN"
rustc -vV | grep -E '^(rustc|host)'

export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$here/aarch64/ld.lld"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$here/x86_64/ld.lld"
for target in aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu; do
  echo "== $target: cargo build --release --workspace --all-targets"
  cargo build --release --workspace --all-targets --target "$target" 2>&1 | tail -1
  echo "== $target: cargo test --release --workspace --no-run"
  cargo test --release --workspace --no-run --target "$target" 2>&1 | grep -c Executable
done
echo "== aarch64 (native): cargo test --release -p wavey-rt-core --lib crypto::"
cargo test --release -p wavey-rt-core --lib --target aarch64-unknown-linux-gnu crypto:: 2>&1 | grep 'test result'
echo "NO-C-TOOLCHAIN BUILD: OK"
