#!/bin/bash
# Lists the divisions in the compiled code of a crate, by function: their time
# depends on the operands on most processors, and memcheck does not see them.
#
#   tools/no_division.sh <crate> [cargo arguments, e.g. --target aarch64-apple-darwin]
#
# It looks at an optimised build of the library by itself, and fails if there is a
# division, also one of lengths, which is harmless: write it in another way, then.
# Generic functions are compiled where they are used: look at the crate that uses
# them too, or at an example (--example NAME).
set -euo pipefail
cd "$(dirname "$0")/.."
[ $# -ge 1 ] || { sed -n '2,11p' "$0"; exit 2; }
crate=$1; shift
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/no_division
rm -rf "$CARGO_TARGET_DIR"
what=(--lib); name=${crate//-/_}; before=
for a in "$@"; do
  [ "$a" = --example ] && what=()
  [ "$before" = --example ] && name=$a
  before=$a
done
# Without the LTO of the profile. With it, cargo has the compiler stop before most of
# the optimisation, vectors included, which is then for the linker to do: the assembly is
# not what runs. `-C lto=off` alone does not change that.
export CARGO_PROFILE_RELEASE_LTO=off
# With link-dead-code the compiler does not leave out the functions that it would
# rather compile where they are used.
log=$(cargo rustc --verbose --release --package "$crate" "${what[@]}" "$@" -- --emit asm \
  -C codegen-units=1 -C link-dead-code=yes 2>&1) || { echo "$log" >&2; exit 2; }
if grep -q linker-plugin-lto <<< "$log"; then
  echo "the compiler left the optimisation to the linker" >&2
  exit 2
fi
files=$(find "$CARGO_TARGET_DIR" -name "$name*.s" | sort)
[ -n "$files" ] || { echo "no assembly found"; exit 2; }
# shellcheck disable=SC2086
awk '
  /^[^ \t.#]/ && !/^"?(Ltmp|Lfunc|LBB|LCPI|Lloh|l_)/ { name = $1 }
  /^[ \t]+(v?p?i?divs?[a-z]*|[us]div|[us]rem|v?div[ps][sd]|v?f?sqrt[a-z]*|fdiv)[ \t]/ { count++; print FILENAME ":" FNR ": " name " " $0 }
  END { print count + 0, "divisions"; exit count > 0 }
' $files
