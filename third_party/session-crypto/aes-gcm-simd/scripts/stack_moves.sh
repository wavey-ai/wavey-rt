#!/bin/bash
# Fails if an AES-GCM kernel for x86-64 moves a 256-bit or 512-bit value to or
# from the stack at an address that need not be a multiple of its size: the
# entry points of the kernels with AES instructions, key setup included, and all
# functions of the `bitsliced-avx2` kernels that are compiled with AVX2, whose
# frames are aligned to 32 bytes for this. Such a value can lie across two pages,
# and at those positions of the caller's stack every message then takes up to twice
# as long (`gcm.rs`, "What may go to the stack"). No test of the results can notice
# it. Needs `objdump`; x86-64.
#
#   scripts/stack_moves.sh [program]
#
# Looks at a program that has the kernels in it, or else at the example
# `all_kernels`, which it builds with the release profile.
set -euo pipefail
cd "$(dirname "$0")/.."
# In the build made here every function must be there.
all=$(($# == 0))
bin=${1:-$(cargo build --release -p aes-gcm-simd --example all_kernels --message-format=json 2>/dev/null |
  sed -n 's/.*"executable":"\([^"]*\)".*/\1/p')}
objdump -d --no-show-raw-insn -M intel "$bin" | awk -v all=$all '
  /^[0-9a-f]+ <.*>:$/ {
    # The entry points themselves, not closures in them, in either mangling.
    kernel = $2 ~ /12aes_gcm_simd5accel(3x86|10x86_avx512).*(4seal|4open)(17h[0-9a-f]+E)?(\.llvm\.[0-9]+)?>:$/ ||
      $2 ~ /12aes_gcm_simd4soft3x86[0-9]+avx2_(clmul|only)(4wide|5group)(17h[0-9a-f]+E)?(\.llvm\.[0-9]+)?>:$/
    # Key setup. Of the kernels with AES: a function of its own, or in the one that
    # overwrites the stack after it; the compiler may make one of several.
    setup = $2 ~ /12aes_gcm_simd5accel(3x86|10x86_avx512).*10setup_here(17h[0-9a-f]+E)?(\.llvm\.[0-9]+)?>:$/ ||
      $2 ~ /with_clean_stack.*12aes_gcm_simd5accel(3x86|10x86_avx512).*5setup/
    # Of the two others: the first part, and the powers of H.
    own = $2 ~ /12aes_gcm_simd4soft3x86[0-9]+avx2_(clmul|only)(5first|4fill)(17h[0-9a-f]+E)?(\.llvm\.[0-9]+)?>:$/
    if (kernel) entries++
    if (setup) setups++
    if (own) owns++
    kernel = kernel || setup || own
    if (kernel) { name = $2; count[name] = 0 }
    stack = "\\[rsp"
  }
  # In any other function `rbp` is a register like the rest.
  kernel && /mov +rbp,rsp/ { stack = "\\[r(sp|bp)" }
  kernel && /(vmovdqu[0-9]*|vmovup[sd]) .*[YZ]MMWORD PTR \[/ && $0 ~ stack { count[name]++ }
  END {
    for (name in count) if (count[name]) { bad = 1; print count[name], name }
    print entries + 0, "entry points looked at, and", setups + owns, "of key setup"
    # Five kernels, which seal and open; two with 16 blocks at a time, and GHASH.
    # In another program the compiler may have put key setup into its callers, where
    # no name leads to it: Rust 1.92 does at `opt-level` 2 with full LTO for Zen 5.
    if (entries != 14 || all && (setups < 5 || owns != 4) || bad) { print "STACK MOVES: FAILED"; exit 1 }
    print "STACK MOVES: OK"
  }'
