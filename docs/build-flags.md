# Build flags

What the settings of the final program are worth to `wavey-rt`, measured on 25 December 2026 with
`nightly-2026-12-23` (1.103, LLVM 23.1.8) on AMD EPYC 9845 (Zen 5), 8 dedicated CPUs, Linux 7.3.
The code itself uses nothing that Rust 1.92 does not have.

## What to use

1. **`lto = "fat"`** in the release profile of the program (Cargo takes profiles only from the
   workspace that is built). This workspace has it. It takes longer to link: building all tests of the
   workspace from nothing took 350 s instead of 324 on 8 CPUs. For quicker builds while you work:
   `CARGO_PROFILE_RELEASE_LTO=thin`.
2. **A profile (PGO)**: the largest gain of all, and it needs no nightly. For the programs of this
   workspace:

   ```bash
   rustup component add llvm-tools
   scripts/pgo.sh --example fanout_bench
   ```

   For your own program, with the same packages and features in both builds (otherwise the
   functions have other names and the profile is ignored without a word):

   ```bash
   T=x86_64-unknown-linux-gnu; F=-Cllvm-args=-disable-preinline
   # code that handles secrets
   S='6crypto|aes_gcm_simd|blake3_simd|keccak_simd|ml_dsa_simd|ml_kem_simd|secret_bytes|slh_dsa_simd|x25519_simd|wavey_rt_identity'
   RUSTFLAGS="$F -Cprofile-generate=$PWD/raw" cargo build --release --target $T
   # run it under a load like the real one, and let it exit
   $(rustc --print sysroot)/lib/rustlib/$T/bin/llvm-profdata merge \
     --no-function="$S" -o merged.profdata raw
   RUSTFLAGS="$F -Cprofile-use=$PWD/merged.profdata" cargo build --release --target $T
   ```

   **Leave out neither `-disable-preinline` nor `--no-function`.** Without the first, three of the five
   AES-GCM kernels for x86-64 (`vaes-avx2`, `aesni-avx`, `aesni`) leave round keys or a power of the
   hash key on the stack. Without the second, `sign_hello` uses 192 bytes more of the stack than are
   wiped after it, and the compiler may turn conditional moves on secrets into branches. The
   cryptography is then compiled as without a profile, and loses nothing by it: its hot parts are
   written with the processor's own instructions. `scripts/pgo.sh` does both and runs
   `tests/residue.rs`, `tests/handshake_residue.rs` and `stack_moves.sh` on its own build. PGO on
   AArch64 has not been checked.

Why a profile does so much: a shard wakes, sends to its viewers and sleeps again, so it runs code that
is not in the caches. More than half of the user cycles of `engine_fan` went by waiting for instructions
(about 2,700 per datagram). With a profile that is about 1,700, and 24 branches per datagram are
mispredicted instead of 45. (Counted before the cryptography became our own.)

## A server with 512 viewers

4 threads on 4 CPUs, loopback, sealed; against `lto = "thin"`, medians of paired runs with 95 %
intervals.

| | runs | server's CPU time | all cycles on its CPUs | median delay | last viewer |
| --- | --- | --- | --- | --- | --- |
| `engine_fan`, epoll: PGO and fat LTO | 24 | **-12.2 % [-13.4, -10.8]** | -5.8 % [-7.9, -4.2] | -5.7 % | -7.4 % [-10.2, -2.7] |
| fat LTO alone | 24 | -3.5 % [-4.9, -1.3] | -2.7 % [-5.1, +0.3] | -1.9 % | -1.9 % [-5.1, +2.0] |
| `engine_fan`, io_uring: PGO and fat LTO | 24 | **-10.5 % [-13.5, -9.7]** | -4.5 % [-6.2, -3.4] | -10.6 % | -13.5 % [-15.8, -11.7] |
| fat LTO alone | 23 | +0.8 % [-1.2, +2.1] | +1.9 % [-0.1, +3.9] | -1.6 % | -1.8 % [-3.9, +1.0] |
| `runtime_fan`, epoll: PGO and fat LTO | 27 | -7.1 % [-12.9, -0.3] | -4.7 % [-14.5, +2.4] | -2.1 % [-5.6, +4.0] | +1.0 % [-10.2, +8.0] |
| fat LTO alone | 27 | -1.3 % [-5.4, +1.5] | -0.3 % [-4.5, +4.5] | -2.3 % [-6.0, +5.1] | +4.3 % [-2.8, +9.5] |
| `fanout_bench`, epoll: PGO and fat LTO | 12 | -5.7 % [-10.0, -2.6] | -5.7 % [-15.5, +3.4] | -5.5 % [-7.0, -3.8] | -9.8 % [-21.0, -2.7] |
| fat LTO alone | 12 | -3.6 % [-6.8, +0.7] | -5.4 % [-10.0, +1.7] | -2.9 % [-4.8, -0.4] | -7.6 % [-17.5, -2.7] |

"All cycles" includes the kernel's work for the viewers' sockets, which over loopback is done on the
server's CPUs. `engine_fan` (24 frames a second of 8 datagrams) is what `scripts/pgo.sh` trains with.
It never runs `runtime_fan` (50 frames of 160 bytes) nor `fanout_bench` (4 contributors, 24 frames a
second); training with `fanout_bench` as well gave that program no more than chance.

How much a server gains depends on the program, and a little on the build. The table is of commit
054b299 with fat LTO. Three other builds, each trained by itself, gave for `engine_fan` with epoll:

| | runs | server's CPU time | all cycles on its CPUs |
| --- | --- | --- | --- |
| before the cryptography became our own | 10 | -12.6 % [-14.0, -11.8] | -6.8 % [-10.3, -5.9] |
| the same code, trained and measured by somebody else | 10 | -10.7 % [-12.0, -9.2] | -4.4 % [-7.5, -2.2] |
| commit 5e99a4a, later than the table | 24 | -9.4 % [-10.8, -6.9] | -3.8 % [-6.5, -0.2] |

`fanout_bench` gained 2.9 % [-5.8, -0.8] of its CPU time in the second of them (20 runs). The 99th
percentile of `engine_fan`'s delay was 4 % lower in the builds of the table ([-8.2, -2.5] with epoll,
[-7.3, -0.3] with io_uring), but not measurably so in the other three. Fat LTO alone is worth little to
a server, and with io_uring nothing that could be measured.

## One engine with 512 sessions

User cycles per datagram: medians over 4 shuffled code layouts with 3 runs each; and of the simulated
lossy links of `netsim_bench` (16 runs).

| | thin LTO | fat LTO | PGO and fat LTO |
| --- | --- | --- | --- |
| receive 1,316 B | 2,234 | -9.6 % [-14.7, -2.7] | -17.3 % [-21.6, -15.0] |
| receive 8 x 1,316 B | 1,122 | -1.8 % [-2.7, -0.8] | -5.0 % [-6.8, -4.1] |
| receive 160 B | 1,807 | -11.5 % [-17.6, -4.9] | -25.6 % [-27.7, -17.4] |
| receive 160 B, 2,048 sessions | 1,956 | -6.1 % [-15.2, -0.3] | -15.7 % [-20.4, -11.1] |
| send 8 x 1,316 B | 772 | -1.2 % [-2.1, -0.8] | -4.6 % [-4.8, -4.1] |
| send 1,316 B | 1,678 | -3.6 % [-4.3, -3.0] | -8.1 % [-8.5, -7.7] |
| send 160 B | 1,394 | -3.8 % [-5.2, -2.9] | -9.1 % [-9.6, -8.9] |
| `netsim_bench`, whole run | 1,729 M | -2.2 % [-2.8, -1.5] | -3.2 % [-3.6, -2.8] |

One layout of the same code differs from the next by up to 17 % on the receiving side, so a single build
proves nothing there. The handshake takes the same time in all three builds. So do the AES-GCM kernels,
but for 1 to 3 % either way with the same number of instructions.

The training has to run everything that matters: before `netsim_bench` was part of it, the code for
losses counted as code that never runs, and that line was 1.5 % slower than with thin LTO.

## What was not worth it

Measured before the cryptography became our own (commit 618aa77): user cycles per datagram of
`engine_scale` (512 sessions; the median of 4 shuffled code layouts, 3 runs each), against thin LTO.

| | receive 1,316 B | receive 160 B | send 8 x 1,316 B | send 1 x 1,316 B |
| --- | --- | --- | --- | --- |
| thin LTO, cycles | 2,202 | 1,484 | 801 | 1,762 |
| fat LTO | -5.8 % | -5.7 % | -2.1 % | -4.7 % |
| fat LTO, 1 codegen unit | -9.5 % | -9.0 % | +0.3 % | -2.4 % |
| fat LTO, `x86-64-v3` | -6.9 % | -6.7 % | -1.6 % | -5.6 % |
| `-Zbuild-std` | -1.3 % | +0.1 % | +1.3 % | +0.1 % |
| `-Zbuild-std`, `-Cpanic=immediate-abort`, fat LTO, 1 unit | +1.8 % | -4.7 % | -0.4 % | -7.1 % |
| a standard library without bounds checks (an experiment, unsound) | -1.1 % | -1.7 % | -0.5 % | -1.4 % |

* **Everything that only nightly has** is in the noise: `-Zbuild-std`, immediate abort,
  `-Ztune-cpu`, `-Zshare-generics`, `-Zlocation-detail=none`, `-Zcross-crate-inline-threshold`,
  `-Zmir-opt-level=3`, `-Zinline-mir`, `-Zllvm-writable`, `-Zmir-move-elimination` and
  `-Zmin-function-alignment`. (All but the first two were tried in one layout only, 6 runs each.)
* **Language features** that would remove bounds checks cannot give more than the last line of the
  table, about 0.5 % of a server's CPU time. Thread-locals did not appear in the profiles.
  Explicit tail calls and `loop_match` are marked incomplete.
* **`target-cpu`**: the hot kernels choose their instructions at run time already. With
  our own cryptography `x86-64-v3` still makes a handshake 3.4 % [-6.3, -3.0] cheaper, and opening 160
  bytes 2 % dearer. (It was 14 % with the ML-KEM library from outside, whose helpers were inlined only
  then.)
* **Huge pages for code** made no difference; `opt-level = "s"` costs 27 % more user cycles.
* **BOLT** was not measured: its instrumented programs crashed at the start, and the virtual machine has
  no branch records.
