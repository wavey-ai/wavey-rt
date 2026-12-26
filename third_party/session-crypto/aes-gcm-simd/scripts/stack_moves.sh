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
    kernel = $2 ~ /12aes_gcm_simd5accel(3x86|10x86_avx512).*(4seal|4open)(17h[0-9a-f]+E)?(\.llvm\.[0-9]+)?>:$/
    if (kernel) entries++
    # Of the two others, whose functions are called through `impl Engine for E`: where the
    # whole program is built for AVX2, the compiler may put them into those callers.
    soft = $2 ~ /12aes_gcm_simd4soft3x86[0-9]+avx2_(clmul|only)(NtB[0-9A-Za-z]*_1ENtB[0-9A-Za-z]*_6Engine)?(4wide|5group|5first|4keys|4fill|6powers)(17h[0-9a-f]+E)?(\.llvm\.[0-9]+)?>:$/ ||
      $2 ~ /aes_gcm_simd\.\.soft\.\.x86\.\.avx2_(clmul|only)\.\.E\$.*Engine\$GT\$(4wide|5group|4keys|6powers)17h[0-9a-f]+E(\.llvm\.[0-9]+)?>:$/
    # 16 blocks at a time and GHASH; the first part of key setup, and the powers of H.
    own = soft && $2 !~ /(4wide|5group)(17h|\.llvm|>)/
    if (soft) {
      what = ($2 ~ /4wide/ ? "wide" : $2 ~ /5group/ ? "group" : $2 ~ /5first|4keys/ ? "first" : "fill") ($2 ~ /avx2_clmul/ ? 1 : 2)
      # Counted once, whether it is a function of its own, in its caller, or both.
      if (!(what in seen)) { seen[what] = 1; if (own) owns++; else entries++ }
    }
    # Key setup. Of the kernels with AES: a function of its own, or in the one that
    # overwrites the stack after it; the compiler may make one of several.
    setup = $2 ~ /12aes_gcm_simd5accel(3x86|10x86_avx512).*10setup_here(17h[0-9a-f]+E)?(\.llvm\.[0-9]+)?>:$/ ||
      $2 ~ /with_clean_stack.*12aes_gcm_simd5accel(3x86|10x86_avx512).*5setup/
    if (setup) setups++
    kernel = kernel || setup || soft
    if (kernel) { name = $2; count[name] = 0 }
    stack = "\\[rsp"
  }
  # In any other function `rbp` is a register like the rest.
  kernel && /mov +rbp,rsp/ { stack = "\\[r(sp|bp)" }
  kernel && /(vmovdqu[0-9]*|vmovup[sd]) .*[YZ]MMWORD PTR \[/ && $0 ~ stack { count[name]++ }
  END {
    # `keys` also copies the 240 bytes of the round keys, once for a key and never for a
    # message: up to 8 moves where the whole program is built for AVX2.
    for (name in count) if (count[name] > (name ~ /Engine(\$GT\$)?4keys/ ? 8 : 0)) { bad = 1; print count[name], name }
    # The two are the same code for 16 blocks at a time. For Zen 3 and Zen 5 with full LTO
    # the compiler makes one of them, which both kernels call.
    if (("wide1" in seen) != ("wide2" in seen)) { entries++; merged = " (one stands for two)" }
    print entries + 0, "entry points looked at" merged ", and", setups + owns, "of key setup"
    # Five kernels, which seal and open; two with 16 blocks at a time, and GHASH.
    # In another program the compiler may have put key setup into its callers, where
    # no name leads to it: Rust 1.92 does at `opt-level` 2 with full LTO for Zen 5.
    if (entries != 14 || all && (setups < 5 || owns != 4) || bad) { print "STACK MOVES: FAILED"; exit 1 }
    print "STACK MOVES: OK"
  }'
