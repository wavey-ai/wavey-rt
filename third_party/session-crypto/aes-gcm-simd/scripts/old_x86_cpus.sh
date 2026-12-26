#!/bin/bash
# Runs the quick tests of AES-GCM on x86-64 processors that lack what the kernels
# need, in QEMU's user mode: that a kernel is offered only where the CPU has all
# of its instructions shows only on a CPU that has not. x86-64 Linux.
#
#   QEMU_X86_64=/path/to/qemu-x86_64 scripts/old_x86_cpus.sh
set -euo pipefail
cd "$(dirname "$0")/.."
qemu=${QEMU_X86_64:-qemu-x86_64}
"$qemu" --version | head -1

build() { # the arguments of cargo test
  cargo test --release -p aes-gcm-simd --no-run "$@" --message-format=json 2>/dev/null |
    sed -n 's/.*"executable":"\([^"]*\)".*/\1/p'
}
unit=$(build --lib) residue=$(build --test residue)
[ -x "$unit" ] && [ -x "$residue" ]

# Not under emulation: the tests that compare many thousands of inputs. The
# known answers, the self-test, the selection and the stack are what matters.
skip=(--skip every_ --skip soak --skip long_inputs --skip counter_blocks --skip single_bit)
out=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$out"' EXIT

run() { # CPU, the kernels that must be there; the first must be selected
  local log="$out/$1.log" want=${2%%,*} got k
  AES_GCM_SIMD_TEST_EMULATED=1 AES_GCM_SIMD_TEST_REQUIRE=$2 \
    "$qemu" -cpu "$1" "$unit" --nocapture "${skip[@]}" > "$log" 2>&1 || return 1
  got=$(sed -n 's/.*selected for this process: //p' "$log")
  echo "$1: selected $got; $(sed -n 's/^test result: //p' "$log")"
  [ "$got" = "$want" ] || { echo "expected $want" >> "$log"; return 1; }
  # Once for each kernel, the portable one too.
  for k in ${2//,/ }; do
    AES_GCM_SIMD_KERNEL=$k "$qemu" -cpu "$1" "$residue" --nocapture > "$log" 2>&1 || return 1
    grep "^$k: [0-9]* calls" "$log" | sed 's/^/  /' || return 1
  done
}

names=() ids=()
start() { run "$@" > "$out/$1" & ids+=($!); names+=("$1"); }
# The kernels without AES instructions: SSSE3 alone, with PCLMULQDQ, with AVX2.
soft_ssse3=bitsliced-ssse3,portable
soft_ssse3_clmul=bitsliced-ssse3-pclmulqdq,$soft_ssse3
soft_avx2=bitsliced-avx2-pclmulqdq,bitsliced-avx2,$soft_ssse3_clmul
start qemu64 portable
start core2duo $soft_ssse3
start Nehalem $soft_ssse3
start Westmere,aes=off $soft_ssse3_clmul
start Westmere,sse4.1=off $soft_ssse3_clmul
start Westmere aesni,$soft_ssse3_clmul
start Haswell,avx=off aesni,$soft_ssse3_clmul
start Haswell,aes=off bitsliced-avx2-pclmulqdq,bitsliced-avx2,$soft_ssse3_clmul
start Haswell,aes=off,pclmulqdq=off bitsliced-avx2,$soft_ssse3
start Haswell aesni-avx,aesni,$soft_avx2
# All that QEMU 11 can do, which is VAES without the wide VPCLMULQDQ.
start max vaes-avx2,aesni-avx,aesni,$soft_avx2
bad=0
for i in "${!ids[@]}"; do
  name=${names[$i]}
  if wait "${ids[$i]}"; then
    cat "$out/$name"
  else
    bad=1; cat "$out/$name"; echo "$name: FAILED"; tail -20 "$out/$name.log" | cut -c1-300
  fi
done
[ $bad = 0 ] || { echo "OLD CPUS: FAILED"; exit 1; }
echo "OLD CPUS: OK"
