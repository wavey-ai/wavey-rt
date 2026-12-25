# Build flags

What the settings of the final program are worth to `wavey-rt`, measured on 25 December 2026 with
`nightly-2026-12-23` (1.103, LLVM 23.1.8) on AMD EPYC 9845 (Zen 5), 8 dedicated CPUs, Linux 7.3.
The code itself uses nothing that Rust 1.92 does not have.

## What to use

1. **`lto = "fat"`** in the release profile of the program (Cargo takes profiles only from the
   workspace that is built). This workspace has it.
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
   RUSTFLAGS="$F -Cprofile-generate=$PWD/raw" cargo build --release --target $T
   # run it under a load like the real one, and let it exit
   $(rustc --print sysroot)/lib/rustlib/$T/bin/llvm-profdata merge \
     --no-function=6crypto4aead -o merged.profdata raw
   RUSTFLAGS="$F -Cprofile-use=$PWD/merged.profdata" cargo build --release --target $T
   ```

   **Do not leave out `-disable-preinline`.** Without it three of the five AES-GCM kernels for
   x86-64 (`vaes-avx2`, `aesni-avx`, `aesni`) leave round keys or a power of the hash key on the
   stack. `scripts/pgo.sh` checks its own build for that. PGO on AArch64 has not been checked.

Why a profile does so much: a shard wakes, sends to its viewers and sleeps again, so it runs code that
is not in the caches. More than half of its user cycles went by waiting for instructions (about 2,700
per datagram). With a profile that is about 1,700, and 24 branches per datagram are mispredicted
instead of 45.

## A server with 512 viewers

`engine_fan`, 4 shards on 4 CPUs, loopback, 24 frames a second of 8 datagrams, sealed; against
`lto = "thin"`, medians of paired runs with 95 % intervals.

| | server's CPU time | all cycles on its CPUs | median delay | last viewer |
| --- | --- | --- | --- | --- |
| fat LTO, epoll (10 runs) | -2.4 % [-4.5, -1.4] | -1.3 % [-3.6, -0.3] | -1.8 % | -4.5 % [-8.3, +2.9] |
| PGO and fat LTO, epoll (10) | **-12.6 % [-14.0, -11.8]** | **-6.8 % [-10.3, -5.9]** | -7.5 % | -9.4 % [-13.5, 0.0] |
| PGO and fat LTO, io_uring (10) * | **-9.7 % [-12.2, -7.1]** | -7.9 % [-14.8, -3.0] | -10.3 % | -14.8 % |
| PGO, `runtime_fan` with 160-byte frames (12) * | -5.3 % [-8.2, -1.3] | -5.1 % [-15.9, +6.1] | -1.7 % [-3.6, +9.6] | -4.7 % [-15.3, +6.9] |

"All cycles" includes the kernel's work for the viewers' sockets, which over loopback is done on the
server's CPUs. The training never ran `runtime_fan`. The 99th percentile did not change measurably.
(* Measured before `netsim_bench` was part of the training.)

User cycles per datagram of one engine with 512 sessions (10 runs each), and of the simulated lossy
links of `netsim_bench` (12):

| | thin LTO | fat LTO | PGO and fat LTO |
| --- | --- | --- | --- |
| receive 1,316 B | 2,124 | -6.8 % | -16.2 % |
| receive 8 x 1,316 B | 1,144 | -0.4 % | -3.8 % |
| receive 160 B | 1,484 | -6.9 % | -17.1 % |
| receive 160 B, 2,048 sessions | 1,821 | -5.3 % | -11.7 % |
| send 8 x 1,316 B | 808 | -2.6 % | -5.5 % |
| send 1,316 B | 1,732 | -7.0 % | -13.2 % |
| send 160 B | 1,452 | -9.2 % | -15.5 % |
| `netsim_bench`, whole run | 1,541 M | -1.9 % | -3.6 % |

The training has to run everything that matters: before `netsim_bench` was part of it, the code for
losses counted as code that never runs, and that line was 1.5 % slower than thin LTO.

## What was not worth it

User cycles per datagram of `engine_scale` (512 sessions; the median of 4 shuffled code layouts, 3
runs each), against thin LTO:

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
  `-Zmin-function-alignment`. One layout of the same code differs from the next by up to 8 % on the
  receiving side, so a single build proves nothing there.
* **Language features** that would remove bounds checks cannot give more than the last line of the
  table, about 0.5 % of a server's CPU time. Thread-locals did not appear in the profiles.
  Explicit tail calls and `loop_match` are marked incomplete.
* **`target-cpu`**: the hot kernels choose their instructions at run time already. `x86-64-v3` makes a
  handshake 14 % cheaper, because the ML-KEM library's helpers are inlined only then.
* **Huge pages for code** made no difference; `opt-level = "s"` costs 27 % more user cycles.
* **BOLT** was not measured: its instrumented programs crashed at the start, and the virtual machine has
  no branch records.
