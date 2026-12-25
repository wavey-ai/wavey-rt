#!/bin/bash
# Fails if an AES-GCM kernel for x86-64 moves a 256-bit or 512-bit value to or
# from the stack at an address that need not be a multiple of its size. Such a
# value can lie across two pages, and at those positions of the caller's stack
# every message then takes up to twice as long (`gcm.rs`, "What may go to the
# stack"). No test of the results can notice it. Needs `objdump`; x86-64.
#
#   scripts/stack_moves.sh [program]
#
# Looks at a program that has the kernels in it, or else at the example
# `all_kernels`, which it builds with the release profile.
set -euo pipefail
cd "$(dirname "$0")/.."
bin=${1:-$(cargo build --release -p aes-gcm-simd --example all_kernels --message-format=json 2>/dev/null |
  sed -n 's/.*"executable":"\([^"]*\)".*/\1/p')}
objdump -d --no-show-raw-insn -M intel "$bin" | awk '
  /^[0-9a-f]+ <.*>:$/ {
    # The entry points themselves, not closures in them, in either mangling.
    kernel = $2 ~ /12aes_gcm_simd5accel(3x86|10x86_avx512).*4(seal|open)(17h[0-9a-f]+E)?(\.llvm\.[0-9]+)?>:$/
    if (kernel) { name = $2; count[name] = 0; entries++ }
    stack = "\\[rsp"
  }
  # In any other function `rbp` is a register like the rest.
  kernel && /mov +rbp,rsp/ { stack = "\\[r(sp|bp)" }
  kernel && /(vmovdqu[0-9]*|vmovup[sd]) .*[YZ]MMWORD PTR \[/ && $0 ~ stack { count[name]++ }
  END {
    for (name in count) if (count[name]) { bad = 1; print count[name], name }
    print entries + 0, "entry points looked at"
    # Five kernels, which seal and open.
    if (entries != 10 || bad) { print "STACK MOVES: FAILED"; exit 1 }
    print "STACK MOVES: OK"
  }'
