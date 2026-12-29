# `wavey-rt` Blood Experiment (`experiments/blood/`)

<p align="center">
  <img src="../../docs/charts/rust-progress-fanout-cpu.svg" alt="CPU time of the fan-out server in nine cases from 256 to 2,048 viewers: Rust on 26 December used less than Blood and less than Rust on 23 December in every one" width="100%" />
</p>

<p align="center">
  <a href="#where-things-stand-26-december-2026"><strong>Where things stand (26 Dec)</strong></a> ·
  <a href="../../docs/real-world-tests/evidence/2026-12-26-rust-vs-blood/README.md"><strong>26 December lab run</strong></a> ·
  <a href="lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md">Rust vs. Blood, 23 December</a> ·
  <a href="lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md">2,048 viewers, 23 December</a> ·
  <a href="LAB-LOG.md"><strong>Engineering Log</strong></a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="../../README.md">Back to main README</a>
</p>

---

This folder holds the **frozen experimental, zero-dependency, 100% safe [Blood](https://github.com/anomalyco/blood) port of `wavey-rt`** and the full Rust-vs-Blood lab record.

- **Zero third-party packages, zero C libraries, zero `std.Unsafe`** (declaring only 5 libc socket symbols in [`package.blood`](package.blood) and consuming our pure-Blood NIST PQC suite — [`wavey-ai/ml-kem-blood@v0.2.0`](https://github.com/wavey-ai/ml-kem-blood), [`wavey-ai/ml-dsa-blood@v0.1.0`](https://github.com/wavey-ai/ml-dsa-blood), and [`wavey-ai/slh-dsa-blood@v0.1.0`](https://github.com/wavey-ai/slh-dsa-blood) — each locked by BLAKE3 hash with `caps: [.Random]`).
- **Safe SIMD GF(2^8):** `gf256.blood` uses 4-way single-pass 256-bit AVX2 `u8x32` / 128-bit NEON `u8x16` swizzles (`mul_copy_4_slab` / `mul_add_4_slab`, 13 live YMM registers on x86-64, zero inner-loop bounds checks).
- **Sliding-Window RLNC FEC:** `fec.blood` implements `FecEncoder` + `FecDecoder` (O(1) 0-loss / 1-loss fast paths + sparse banded Gaussian elimination & late-ARQ domino cascade).
- **Sans-I/O `Session` & 3-Layer NIST PQC Crypto:** `wire.blood`, `crypto.blood` (hybrid X25519 + FIPS 203 ML-KEM-768 key exchange + FIPS 204 ML-DSA-65 handshake transcript auth + FIPS 205 SLH-DSA-SHA2-128s offline root-CA identity certification + BLAKE3 KDF/IPv4+IPv6 cookies + fused `AesGcmKey.seal_into`/`open_into` + `ct_eq_fixed` + `Wipe`/`SecretStruct` redaction and volatile zeroization), `rtt.blood`, `pacer.blood`, `path.blood`, `session.blood` (lazy per-direction `SlabRing::prealloc(4)` chunk pools).
- **Pure `io_uring` Linux WAN Harness, 4-Engine Fanout Lab & Non-blocking UDP Engine:** `engine.blood` (`std.sys.Net` + `std.sys.Poll`), `wan_lab.blood` (`std.sys.Uring.open_dgram`, zero-copy `buf_view`, inline `UDP_SEGMENT` GSO, `push_send_range`, `push_send_to`, `push_recvmsg_mshot`), and `fanout_lab.blood` (`server-uring` sharded `io_uring` + `Shared<FanoutBatch>` and `server-pool` `PoolTasks` dynamic chunk work-stealing).

> **Pre-alpha / experimental notice:** Blood (`0.0.19`–`0.0.23`) and its `std.crypto` / `std.hash` BLAKE3 modules are early pre-alpha and **unaudited — do not use in production**. Use the Rust workspace (`wavey-rt-core`, `wavey-rt-mio`, `wavey-rt`) for production deployments; its cryptography is our own as well and has not been audited externally either ([what it was tested against](../../docs/crypto-dependencies.md)). Our standalone pure-Blood NIST PQC suite (running on stock `blood 0.0.19`) is published at [`wavey-ai/ml-kem-blood`](https://github.com/wavey-ai/ml-kem-blood), [`wavey-ai/ml-dsa-blood`](https://github.com/wavey-ai/ml-dsa-blood), and [`wavey-ai/slh-dsa-blood`](https://github.com/wavey-ai/slh-dsa-blood).

| Implementation | Directory | Safety & Dependencies | Status | Headline Strengths |
|---|---|---|---|---|
| **Rust (`wavey-rt`)** | [`wavey-rt-core/`](../../wavey-rt-core/), [`wavey-rt-mio/`](../../wavey-rt-mio/), [`wavey-rt/`](../../wavey-rt/) | `unsafe` NEON/AVX2/SSSE3 SIMD + `epoll` / `io_uring` / `sendmmsg` / `recvmmsg` / `UDP_SEGMENT` GSO, declared in the project itself: no third-party crates at all, on no system, cryptography included | **Production** *(unaudited crypto)* | [Less CPU than Blood](#where-things-stand-26-december-2026) since 25 December: on average 20% serving 256 to 2,048 viewers, 21% point to point. All cryptography our own, in Rust, no C; **nobody outside has audited it** ([what it was tested against](../../docs/crypto-dependencies.md)). Beats WebRTC SFU, RTMP, C `libsrt`, C `librist`, and RaptorQ from `0%` to `35%+` loss (measured 16 to 21 December). |
| **Pure Blood (`experiments/blood/`)** | [`experiments/blood/`](.) | **Zero `std.Unsafe`**, **zero third-party packages** (`std` only, pure `io_uring` datapath) | **Pre-alpha / Research** *(unaudited crypto)* | Against the Rust of 23 December ([since overtaken in CPU and memory](#where-things-stand-26-december-2026)): beat Fair-Rust on **10–0–2** real-WAN workload medians (**`-4.39%`** aggregate CPU, `p = 1.24e-6`), swept **12/12** RX peak RSS (up to **`-60.8%`** TX RSS at 128 streams), **`2.36×`** faster ML-KEM-768, **`1.16×`** faster AES-256-GCM, **`100%`** wire & encrypted cross-interop with Rust. |

---

## Where things stand (26 December 2026)

On 23 December Blood served our workloads with less CPU than Rust did. We took that as a list of things to fix in the Rust version. Three days later Rust uses less CPU than Blood in every fan-out case we ran (one server sending to many viewers). The packet format is the same: new Rust still talks to old Rust and to Blood.

| CPU of Rust, 26 December | Serving 256 to 2,048 viewers (9 cases) | Point to point between regions (12 cases) |
|---|---:|---:|
| against Rust, 23 December | **−34.5%** (−35.6 to −33.5) | **−20.1%** (−23.6 to −16.3) |
| against Blood with `io_uring` | **−20.4%** (−21.6 to −19.2) | **−20.6%** (−23.8 to −17.2) |
| against Blood with its work-stealing pool | **−31.3%** (−32.4 to −30.2) | not run |

*Processor time of the processes under test, mean change over the cases, 95% interval in brackets. Six Linodes in London, Frankfurt and Washington, 768 runs; [report, all runs and method](../../docs/real-world-tests/evidence/2026-12-26-rust-vs-blood/README.md). The programs are the lab's own ([`fanout_bench`](../../wavey-rt-mio/examples/fanout_bench.rs), [`wan_bench`](../../wavey-rt-mio/examples/wan_bench.rs) and the same in Blood 0.0.23), each built for the processor it ran on. The Rust ones wait with `epoll` and use the protocol core directly; the library's `Engine` and `Runtime` were not compared with Blood.*

Point to point, the slowest 1% of the frames come 56% sooner than Blood's (51 to 60) and 39% sooner than those of the Rust of 23 December (33 to 44). With 2,048 viewers the server's peak memory fell from 484 to 83 MB; Blood's was 479 MB.

**What is not better, or not settled:**

- **Late frames when viewers lose packets, with the default settings.** Blood's pool server needs the most CPU, but has slightly fewer of them: in two runs of 26 December 2.8% (1.1 to 4.5) and 1.6% (0.4 to 2.9) more of our frames were late, with 15% loss 2.1 of 100 instead of 1.8. With our option `RepairTiming::FrameEnd` it is the other way round: [51% fewer late frames than with Blood's pool (50 to 52), at 52% less CPU](../../docs/real-world-tests/evidence/2026-12-26-frame-end/README.md), for example 2.7 of 100 instead of 5.4 with 256 viewers. It is not the default, because behind a limit on the rate it can be worse, or is not shown to be as good ([where](../../docs/PROTOCOL.md#3-recovery-and-pacing)).
- **The larger lead in fan-out is not our doing.** It was 16.4% on 25 December. Against the Rust of 23 December we gained nothing since; the packets lost, now as many as stated, and the newer Blood changed the comparison. That earlier run lost far fewer packets than we said and favoured one side or the other in some cases ([details](../../docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/README.md#how-the-lab-lost-packets-and-what-that-did-to-the-figures)).
- **`io_uring`.** Our `io_uring` server used 1.4% more CPU than Blood's (0.2 to 2.7) when it handed each viewer's packets to the kernel at once, and 33% less (32 to 34) when it sent up to 256 kB together. With several shards that is its default since this run. (This page used to say that the first were its default settings. The run had asked for them, with `--uring-batch-kb 0`.)
- **One stream, point to point.** In 2 of the 12 cases the run shows no difference in CPU between Rust and Blood.
- **No audit.** [The cryptography](../../docs/crypto-dependencies.md) is now all our own. We tested it against the published vectors, OpenSSL and the crates that it replaces, but nobody outside has audited it.

### The libraries on their own

On 26 December we compared each library with the outside crate it replaced and with Blood's counterpart: the same work, the same bytes, on a Zen 3 and a Zen 5. A side wins a comparison if it needs at least 1% fewer processor cycles with 95% confidence for all of them together. **Ours won 195 of 224, Blood 5 and the outside crates 2; 22 had no winner.**

| Processor cycles, fewer is better (Zen 5, built as users build it) | Outside crate | Ours | Blood |
|---|---:|---:|---:|
| ML-KEM-768, key generation | 81,988 | **16,961** | 74,428 |
| ML-KEM-768, encapsulation | 75,093 | **14,486** | 67,728 |
| X25519, shared secret | 156,334 | **56,265** | 96,853 |
| AES-256-GCM, sealing 1,316 bytes | 2,276 | **325** | 1,572 |

- Ours won every comparison for ML-KEM, X25519, AES-GCM, ML-DSA, SLH-DSA and the arithmetic of the repairs.
- Blood's five are all single SHA-3 hashes on the Zen 3, with 3 to 13% fewer cycles than ours.
- Sending, receiving and polling cost about the same as with `mio`, `nix` and `quinn-udp`: 20 of 28 without a winner, 6 for ours, 2 for the others by 3%.
- Speed is all that this measures. Parts of `libcrux-ml-kem` are formally verified; nobody outside has audited ours. [All tables, builds and versions](../../docs/real-world-tests/evidence/2026-12-26-libraries/README.md).

### How we re-aligned Rust

Blood showed that this transport needs only a language, its standard library and the kernel. The Rust version moved to the same shape:

| Aim | Today on `main` | Still to do |
|---|---|---|
| **No code from others** | None left: 57 outside crates on 23 December (x86-64 Linux), 0 now, on every system and for tests too. Only the programs under [`tools/`](../../tools/) that compare us with others still use some. No C and no assembly files. [A check](../../scripts/check_dependencies.sh) stops new ones. The cryptography is ours, in [`session-crypto`](https://github.com/wavey-ai/session-crypto). Since 26 December it has newer code for X25519, BLAKE3 and SHA-3: each of the three large steps of a handshake takes 16 to 37% less time than before, on a Zen 5 | An audit by somebody outside |
| **Few calls into the kernel** | `Engine::turn` sends, sleeps and receives: usually one call for each with `epoll`; with `io_uring` one call to send and sleep, and one to receive. Our `io_uring` layer took 11 to 67% less CPU than `compio`, `monoio` and `tokio-uring` in every case we measured, and as much as the `io-uring` crate for relaying and for single packets. For a paced fan-out from one socket that crate needs 6 to 8% less if its user batches the sends. It can now receive packets that Linux has joined, too: in groups of 8 each took 42% less CPU than one at a time (a Zen 5, 26 December) | An engine on `io_uring` that lives in its caller's event loop takes joined packets only when told to (`UdpGro::On`). With 512 sessions served at the same instant by a sender on the same machine they cost the machine 12% more CPU, so it does not yet do so by itself |
| **Memory only when used** | A new session allocates nothing on the heap; buffers come with the first packets. A sender's are freed when the stream has stopped for some seconds, a few sessions at a time and each chunk by itself: when 10,000 sessions stopped together, the longest turn of the engine took 1.2 ms, not the 14 to 24 of freeing it all at once | A receiver keeps the last hundred packets of a stream, up to 150 KB, for as long as it is connected |
| **The right instructions at run time** | One build picks AVX2, AVX-512, GFNI or NEON code on the machine it runs on, written in Rust. x86-64 without AES instructions has code of its own since 26 December | The same for AArch64 without AES instructions |
| **Nothing blocks the network thread** | Our code never makes it wait for a thread of the application; tests freeze those threads to check | The system's memory allocator still can, where threads share a heap, as on macOS |
| **Nightly Rust** | Built with a pinned nightly. No unstable feature is used, so Rust 1.92 works too: we measured them, and [none was worth it](../../docs/build-flags.md). Linking the whole program as one and building it with a recorded profile are, and neither needs nightly | |

### What we have learnt

**From Blood**

- **Packages were a habit, not a need.** Blood uses none from others: its standard library has AES-GCM, X25519 and BLAKE3, and three packages of our own have ML-KEM and the signatures. In Rust, our own system layer makes the same system calls as `mio` did, in code we can change.
- **Ask for memory late.** Blood allocates a direction of a session when it is first used. Doing the same is a large part of the drop from 484 to 83 MB. Giving it back is the other half: until 26 December a session that had once sent a frame of its own, however small, kept at least 92 KB for it as long as it was connected.
- **Touch each packet once.** Blood encrypts and authenticates in one pass, and now Rust does too. We then went a step further: all viewers of a frame share one copy of it, where Blood and the old Rust copied it for each viewer.

**About Rust**

- **The language was not the limit.** Same compiler, same protocol, a third less CPU. What cost us was how we laid out memory, called the kernel and slept.
- **Reaching memory costs more than computing.** With 2,048 sessions a small packet took 1,039 cycles to receive, against 302 with one session. Keeping what a packet needs together brought that to 532, with only 5% fewer instructions.
- **`io_uring` is not faster by itself.** It cut our system calls by 43% on average and still used a third more CPU than `epoll`, until we batched the sends.
- **An async runtime is not slow by itself.** In the lab of 25 December the same server used 4% less CPU waiting on tokio than on our loop. The reason was one kernel timer that tokio reuses, while we started a new one for every sleep. Now we reuse it too, and a day later our loop used 5% less than tokio.
- **One machine talking to itself misleads.** Some settings that won over loopback lost over a real network card. And where the linker happens to put a function moved one small benchmark by 13 to 14%, so we also measure with the functions shuffled.

---

## 1. 23 December: Rust vs. 100% Safe Blood, 12×5 Real-WAN Shootout (`120` Encrypted Runs)

> **Sections 1 and 1b are the record of 23 December**, on EPYC 7713 machines, with the Rust of that day and Blood 0.0.19. Rust has overtaken these results: see [where things stand](#where-things-stand-26-december-2026). The figures here do not fit the chart at the top: for that one the Rust of 23 December (`ce92d12`) ran again on 26 December, on EPYC 9845 machines and against Blood 0.0.23, and was further behind Blood than here.

<p align="center">
  <img src="../../docs/charts/rust-vs-blood-hero.svg" alt="Scorecard of the 23 December comparison of Rust and Blood" width="100%" />
</p>

> **Bottom line on speed on 23 December (222 dedicated-CPU real-WAN runs, `1 → 2,048` encrypted streams): Blood wins — `blood-uring` > `blood-pool` > `rust-mio` > `rust-tokio`.**
> - **Fastest overall (CPU, throughput, density): `blood-uring`** — won **8 / 8** fanout scenarios up to `2,048` viewers (**`-8.51%`** vs `rust-mio`, **`-20.17%`** vs `rust-tokio`, **`-24.9%` / `-26.3%`** past the `4.3+ Gbps` NIC cliff), won the 12-case transport shootout **`10–0–2`** (**`-4.39%`** CPU vs Fair-Rust, `12/12` RX RSS wins), and posted the lowest RAM at `2,048` viewers (`459 MB` vs `465 MB` `rust-mio` / `496 MB` `rust-tokio`).
> - **Fastest per-consumer wait & work-stealing: `blood-pool`** — lowest per-consumer added wait of all 4 engines (**`1.62 ms` `p50` / `4.97 ms` `p95` / `24.46 ms` `p99`** vs `rust-mio` `1.93 / 7.37 / 29.75 ms` and `rust-tokio` `2.64 / 7.72 / 31.09 ms`), beat `rust-tokio` **8 / 8 (`-15.50%` CPU)** and beat `rust-mio` **6 / 8 (`-3.16%` CPU)** — taking **#1 overall** CPU on `16c→512v` (`F6`) and `2,048v` (`F3c`), with **`3.5–7.0×` fewer context switches** and `100%` delivery on `3/3` skewed `F4` reps where `rust-tokio` collapsed on rep 2.

Across **12 encrypted real-WAN workloads** (`AES-256-GCM`, up to **128 concurrent streams @ `512 Mbps`**) run as **5 balanced alternating pairs per workload** (**60 pairs = 120 runs** in one unbroken session on 3 dedicated bare-CPU AMD EPYC Arch Linux `7.3.6` Linodes across **London ↔ Frankfurt ↔ Newark**, `0.0%` CPU steal), **100% safe, zero-dependency Blood** (`experiments/blood/` + [`wavey-ai/blood@perf/wavey-rt-beat-rust`](https://github.com/wavey-ai/blood/tree/perf/wavey-rt-beat-rust)) beat **Fair-Rust** (upgraded with every shared memory/scheduler optimization including `SlabRing::prealloc(4)` and compiled natively per CPU with `RUSTFLAGS="-C target-cpu=native"`):

<p align="center">
  <img src="../../docs/charts/rust-vs-blood-cpu.svg" alt="Real-WAN CPU efficiency comparison between 100% safe Blood and Fair-Rust across all 12 workloads" width="100%" />
</p>

<p align="center">
  <img src="../../docs/charts/rust-vs-blood-latency-rss.svg" alt="Real-WAN jitter p99 latency trade-offs and Peak VmHWM RSS memory scaling from 1 to 128 streams" width="100%" />
</p>

<p align="center">
  <img src="../../docs/charts/rust-vs-blood-crypto-netsim.svg" alt="Standalone AES-256-GCM, FIPS 203 ML-KEM-768, and 12-case 4K sans-I/O netsim benchmarks" width="100%" />
</p>

### Key Takeaways & Honest Caveats

- **CPU (`10–0–2` workload medians, `48–11–1` paired wins, `p = 1.24 × 10⁻⁶`):** Blood's pure single-syscall `io_uring` datapath (`Uring.open_dgram` + zero-copy `buf_view` + inline `UDP_SEGMENT` `cmsghdr` + `IORING_OP_SEND` + `recvmsg_mshot`) plus 4-way single-pass AVX2 `gf256` and fused `AesGcmKey.seal_into`/`open_into` cut aggregate 12-workload CPU by **`-4.39%`** (`16,540` vs `17,300 ms`; `-3.00%` TX, `-4.96%` RX) with six clean **`5–0–0`** sweeps.
- **Peak Memory (`12/12` RX RSS & `11/12` TX RSS wins, strict Linux `VmHWM`):** Even after matching Rust's `SlabRing::prealloc(4)`, Blood's lazy per-direction slot pools cut peak RSS by **`-60.8%` TX** (`47.7` vs `121.6 MB`) and **`-50.1%` RX** (`35.6` vs `71.2 MB`) at 128 concurrent streams, and **`-19.4%`** on the 2-hop relay (`9.1` vs `11.3 MB`).
- **Latency Jitter `p99` Trade-Off (Where Fair-Rust Still Leads):** On tight-loss single-stream workloads (`EU-Loss5-Tight-NoGSO`, `USUK-Loss5`, `EU-Clean-160M-GSO`), **Fair-Rust** keeps tighter median `p99` (`0.51–0.75 ms` vs Blood `1.35–4.14 ms`), whereas Blood has lower median `p99` on `EU-Clean-160M-NoGSO` (`1.54` vs `3.50 ms`), `EU-Clean-320M-GSO` (`1.91` vs `2.70 ms`), and `Relay2Hop` (`80.77` vs `82.78 ms`).
- **Delivery & Wire Cross-Interop:** Across **`443,040` encrypted frames** (`221,520` per engine), Blood delivered **`99.987%`** (`29` bad frames) vs Fair-Rust **`99.977%`** (`51` bad frames) with **`0` bad payload stamps** on both. All **4/4 real-WAN encrypted cross-interop checks** (`Blood → Rust` and `Rust → Blood` on Atlantic 5%-loss and 16-contributor 3%-loss GSO) delivered **`100%` frames (`0` bad)**.
- **Production Boundary:** Blood `0.0.19` and its `std.crypto` (AES-256-GCM, X25519, BLAKE3, FIPS 203 ML-KEM-768) are **pre-alpha and unaudited** — use the **Rust** crates for production. (Their cryptography is our own as well and has not been audited either; it is not pre-alpha and is tested against published vectors and other implementations: [`docs/crypto-dependencies.md`](../../docs/crypto-dependencies.md). The Rust side of the measurements above, of 23 December 2026, still used the crates `aes-gcm` and `fips203`.) Our standalone pure-Blood FIPS 203 ML-KEM-768 package extracted from this work is also published separately on stock `blood 0.0.19` at **[`wavey-ai/ml-kem-blood`](https://github.com/wavey-ai/ml-kem-blood)**.

<details>
<summary><strong>Full 12-Workload Real-WAN Table &amp; 4× Cross-Interop Matrix (Verbatim 120-Run Data)</strong></summary>

| Workload (5× Interleaved Pairs, AES-256-GCM) | Blood TOT med (min–max) | Fair-Rust TOT med (min–max) | Δ TOT | Pairs (W-L-T) | Δ TX | Δ RX | Blood TX / RX RSS | Rust TX / RX RSS | Δ RX RSS (Δ TX RSS) | Med p99 (B / R) | Bad (B / R) |
|---|---:|---:|---:|:---:|---:|---:|---:|---:|---:|---:|:---:|
| `EU-Clean-160M-NoGSO` | **620** (610–630) | 660 (630–680) | **-6.1%** | **5-0-0** | -2.0% | -18.8% | 6.9 / 5.2 MB | 7.4 / 6.1 MB | **-15.9%** (-5.8%) | **1.54** / 3.50 ms | 0 / 0 |
| `EU-Loss5-Tight-NoGSO` | **490** (450–510) | 500 (480–510) | **-2.0%** | 4-1-0 | +0.0% | +0.0% | 6.2 / 5.5 MB | 6.8 / 6.4 MB | **-14.5%** (-8.0%) | 1.38 / **0.59** ms | 17 / 28 |
| `USUK-Loss5-1.5x-NoGSO` | **560** (550–580) | 590 (590–610) | **-5.1%** | **5-0-0** | -2.7% | -9.1% | 7.4 / 6.4 MB | 7.9 / 7.3 MB | **-13.6%** (-6.2%) | 1.80 / **0.62** ms | 0 / 1 |
| `Relay2Hop-80M-2pct` | **950** (930–970) | 950 (920–980) | **+0.0%** | 3-2-0 | +0.0% | -1.7% | 6.0 / 6.1 MB\* | 6.6 / 7.1 MB\* | **-13.5%** (-9.2%) | **80.77** / 82.78 ms | 0 / 0 |
| `EU-Clean-160M-GSO` | **460** (440–490) | 500 (470–510) | **-8.0%** | 4-1-0 | -5.7% | -6.7% | 7.2 / 5.2 MB | 7.4 / 6.0 MB | **-13.2%** (-2.7%) | 4.14 / **0.61** ms | 0 / 0 |
| `EU-Clean-320M-GSO` | **650** (590–680) | 650 (640–710) | **+0.0%** | 3-2-0 | +4.4% | -19.0% | 8.8 / 5.4 MB | 9.2 / 6.1 MB | **-12.6%** (-3.7%) | **1.91** / 2.70 ms | 9 / 1 |
| `USUK-Loss5-GSO-RxIfb` | **460** (440–470) | 490 (470–510) | **-6.1%** | **5-0-0** | -3.7% | -9.1% | 7.6 / 6.4 MB | 8.0 / 7.3 MB | **-13.1%** (-4.6%) | 1.35 / **0.51** ms | 1 / 0 |
| `16Contrib-160M-3%-GSO` | **1330** (1300–1430) | 1420 (1390–1450) | **-6.3%** | **5-0-0** | -3.4% | -7.2% | 20.9 / 20.0 MB | 20.1 / 21.5 MB | **-6.8%** (+3.8%) | 1.05 / **0.72** ms | 1 / 15 |
| `16Contrib-160M-3%-NoGSO` | **1620** (1550–1670) | 1630 (1470–1670) | **-0.6%** | 2-2-1 | +6.4% | -4.8% | 20.2 / 19.8 MB | 20.2 / 21.4 MB | **-7.6%** (-0.1%) | 0.80 / **0.76** ms | 0 / 4 |
| `DualCont-32Contrib-320M-5%` | **3020** (2970–3220) | 3100 (3010–3200) | **-2.6%** | 2-3-0 | -7.0% | +2.6% | 21.4 / 33.4 MB | 21.7 / 42.5 MB | **-21.6%** (-1.3%) | 1.46 / **0.75** ms | 1 / 0 |
| `Stress-64Aud-320M-5%-GSO` | **3900** (3790–3920) | 4030 (3920–4230) | **-3.2%** | **5-0-0** | -5.1% | -1.5% | 38.8 / 25.8 MB | 69.9 / 39.6 MB | **-34.9%** (-44.5%) | 3.24 / **2.87** ms | 0 / 2 |
| `Stress-128Aud-512M-GSO` | **2480** (2430–2590) | 2780 (2690–3000) | **-10.8%** | **5-0-0** | -5.9% | -13.0% | 47.7 / 35.6 MB | 121.6 / 71.2 MB | **-50.1%** (-60.8%) | 3.05 / **2.26** ms | 0 / 0 |
| **Aggregate (Sum of Medians)** | **16,540 ms** | **17,300 ms** | **-4.39%** | **48-11-1** | **-3.00%** | **-4.96%** | — | — | **12/12 RX wins** | — | **29 / 51** |

\*`Relay2Hop-80M-2pct` middle relay node (`fra-mid`) median Peak RSS: **Blood `9.1 MB` vs Fair-Rust `11.3 MB` (`-19.4%`)**.

| Real-WAN Cross-Interop (`interop-final.json`) | Direction | Frames OK | Bad Frames | Bad Stamps | Jitter p99 |
|---|---|---:|---:|---:|---:|
| `USUK-Loss5-80M-GSO` (`lon → new`, 5% loss) | `Blood → Fair-Rust` | `144 / 144` | `0` | `0` | `0.36 ms` |
| `USUK-Loss5-80M-GSO` (`lon → new`, 5% loss) | `Fair-Rust → Blood` | `144 / 144` | `0` | `0` | `0.67 ms` |
| `16Contrib-160M-3%-GSO` (`lon → fra`, 3% loss) | `Blood → Fair-Rust` | `2,304 / 2,304` | `0` | `0` | `2.19 ms` |
| `16Contrib-160M-3%-GSO` (`lon → fra`, 3% loss) | `Fair-Rust → Blood` | `2,304 / 2,304` | `0` | `0` | `0.61 ms` |

</details>

---

## 1b. 23 December: High-Concurrency 4-Engine Fanout & Work-Stealing Shootout (`256 → 2,048` Encrypted Viewers, `102` Runs)

To test multi-core scheduler scalability and work-stealing far beyond 128 streams, we built a wire-compatible 4-engine fanout shootout on **`3× g6-dedicated-8` AMD EPYC 7713** Arch Linux `7.3.6` Linodes (**London ↔ Frankfurt ↔ Newark**, `0.0%` steal) pitting **`rust-mio`** (8 thread-per-core sharded `epoll` workers), **`rust-tokio`** (8-worker multi-threaded work-stealing async tasks + `broadcast` + exact per-viewer timers), **`blood-uring`** (8 thread-per-core pure `io_uring` shards + `Shared<FanoutBatch>`), and **`blood-pool`** (unified dual-`Poll` reactor + `std.tasks.PoolTasks` dynamic atomic chunk work-stealing) head-to-head across **8 scenarios × 3 interleaved repetitions (`102` runs, `16,515,072` `AES-256-GCM` frames, `0` bad payload stamps)**:

<p align="center">
  <img src="../../docs/charts/fanout-4engine-cpu.svg" alt="4-engine real-WAN CPU shootout across 8 scenarios from 256 to 2,048 live encrypted viewers" width="100%" />
</p>

<p align="center">
  <img src="../../docs/charts/fanout-work-stealing-skew.svg" alt="6-engine F4 skewed work-stealing stress breakdown and voluntary context-switch comparison" width="100%" />
</p>

<p align="center">
  <img src="../../docs/charts/fanout-scale-2048v.svg" alt="CPU and Peak VmHWM RSS scaling from 256 to 2,048 encrypted viewers plus 4.3+ Gbps NIC-cliff probe" width="100%" />
</p>

### Key Takeaways & Honest Trade-Offs

> **Corrected on 25 December: these cases lost fewer packets than we first wrote.** The lab was told to drop 3, 5, 10 and 15% of the packets, with a correlation of 25%. Linux `netem` does not keep to the rate when it is given a correlation: it dropped about 0.04, 0.2, 1.7 and 5%. That was the same for every engine, so the comparison between them stands, but for light loss. `15pct` in the name of a case is what was asked for. The tests against SRT, RIST, WebRTC and RTMP did not use a correlation and are not affected. [Measurements](../../docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/README.md#how-the-lab-lost-packets-and-what-that-did-to-the-figures).

- **Both Blood Engines Beat Both Rust Engines on Aggregate CPU:** Across the sum of all 8 scenario medians (`F1–F6` + `F3a–F3c`), **`blood-uring`** (`101,398 ms`) beat **`rust-mio`** (`110,828 ms`) by **`-8.51%`** and **`rust-tokio`** (`127,018 ms`) by **`-20.17%`** (winning **`8 / 8`** medians). **`blood-pool`** (`107,327 ms`) beat **`rust-tokio`** on **`8 / 8`** scenarios (**`-15.50%`** aggregate, `-2.8%` to `-23.4%`) and beat **`rust-mio`** on **`6 / 8`** scenarios (**`-3.16%`** aggregate), while cutting voluntary context switches **`3.5×–7.0×`** (`56k–74k` vs Rust `166k–397k`).
- **2,048 Encrypted Viewers Across 2 Continents (`F3c`, `3.29 Gbps`):** **`blood-pool`** posted the lowest median CPU (**`19,754 ms`**, `-10.3%` vs `rust-mio`, `-23.4%` vs `rust-tokio`); **`blood-uring`** delivered **`100.00%` (`0 / 393,216` bad on all 3 reps)** at **`20,067 ms`** (`-8.8%` / `-22.1%`) with the **lowest Peak `VmHWM` RSS (`459.1 MB`** vs `rust-mio` `465.0 MB` and `rust-tokio` `495.6 MB`).
- **Extreme Skew & Work-Stealing (`F4`, `2.67 Gbps`, 25% viewers @ `3×` bitrate + `5%` loss):** Both static contiguous sharders cracked (`rust-mio`: `94.6%`, `230 ms` p99, `4.39×` skew; `blood-uring`: `91.9%`, `203 ms` p99, `4.86×` skew). **`blood-uring-striped`** took `#1` overall (`12,652 ms`, `100.00%`, `42.8 ms` p99 vs `rust-mio-striped` `13,873 ms` / `56.2 ms`), while dynamic work-stealing **`blood-pool`** held **`100.00%` (`1, 6, 4` bad) across all 3 reps** (`16,872 ms`, `44.0 ms` p99) where **`rust-tokio`** collapsed on rep 2 (`70.6%`, `28,933` bad, `35.2s` CPU).
- **Where Rust Still Leads:** `rust-mio` holds lower Peak `VmHWM` RSS from `256v` to `1,536v` (`78.8–409.8 MB` vs `blood-uring` `90.7–410.8 MB`; `blood-pool` trades `+19–200 MB` higher RSS for its `7×` context-switch reduction), `rust-tokio` keeps the flattest thread balance (`1.02–1.06×` skew), and on **`F5` live ML-KEM-768 churn** Rust retained more frames during the 250 ms key-rotation windows (`91.8–92.2%` overall vs Blood `87.1–89.3%`, though `blood-pool`, `rust-mio`, and `rust-tokio` all delivered `0` steady-viewer drops and `blood-pool` led steady jitter at `2.17 ms`).

### Per-Consumer Added Wait & Latency (`p50 / p95 / p99 / Peak`)

Each viewer records `(frame_done - send_ts) - min_viewer_delta` ([`fanout_bench.rs`](../../wavey-rt-mio/examples/fanout_bench.rs#L942-L957)), isolating **pure added wait above the physical wire floor** (server scheduling + `AES-256-GCM` + pacing + FEC/ARQ recovery). Add **`~13 ms`** (regional `lon → fra → lon`) or **`~50–52 ms`** (transatlantic `lon → fra → new`) for total glass-to-glass end-to-end latency.

| Engine / Regime | Typical (`p50`) | `p95` | `p99` | Typical Peak (`max`) | Notes |
|---|---:|---:|---:|---:|---|
| **`blood-pool`** *(8-scenario avg of medians)* | **`1.62 ms`** | **`4.97 ms`** | **`24.46 ms`** | `151.3 ms` | Lowest per-consumer wait across all 4 engines (`0.67 ms` p50 on F5, `0.96 / 2.27 ms` at 2,048v) |
| **`rust-mio`** *(8-scenario avg, striped F4)* | `1.93 ms` | `7.37 ms` | `29.75 ms` | **`145.8 ms`** | Tightest median peak across the 8 scenarios; `1.43 / 2.66 ms` p50 at 2,048v |
| **`blood-uring`** *(8-scenario avg, striped F4)* | `2.01 ms` | `6.22 ms` | `29.94 ms` | `173.2 ms` | `1.12 / 2.65 ms` p50 at 2,048v; lowest F4 striped p99 (`42.8 ms` vs Rust `56.2–58.9 ms`) |
| **`rust-tokio`** *(8-scenario avg)* | `2.64 ms` | `7.72 ms` | `31.09 ms` | `150.4 ms` | `+0.6–1.4 ms` higher `p50` scheduling wait than Blood/`mio`; tightest clean F5 peak (`5.9–7.0 ms`) |
| **Clean WAN (`S0` 256v · 0% loss)** | `0.76–1.16 ms` | `1.77–2.22 ms` | `2.25–2.83 ms` | `3.6–8.6 ms` | Pure server + pacing floor (`~51–55 ms` transatlantic E2E; rare `15 ms` spike on `uring` Iter 4) |
| **2,048v Regional (`F3c` `lon-tx`, `0.2–1.7%` loss)** | **`0.96–1.43 ms`** *(Tokio `2.32 ms`)* | `2.42–4.18 ms` | `4.45–5.32 ms` | `43.9–48.8 ms` | `~14–15 ms` typical E2E; peak set by 1–2 regional RTT (`~13 ms`) ARQ/FEC recovery |
| **2,048v Transatlantic (`F3c` `new-aud`, `0.2–1.7%` loss)** | **`2.27–2.66 ms`** *(Tokio `3.73 ms`)* | `7.05–8.33 ms` | `24.4–42.7 ms` | `195–208 ms` | `~52–56 ms` typical E2E; peak set by 1–2 Atlantic RTT (`~90 ms`) ARQ recovery across all 4 engines |
| **Live PQ Handshake Join (`F5`, true 1-RTT clock)** | — | — | **`84.3–85.2 ms`** *(`uring` `94.1 ms`)* | `84.4–85.4 ms` *(`uring` `166.4 ms`)* | `~85 ms` Frankfurt–Newark RTT + **`<1 ms`** server `X25519 + ML-KEM-768` encap |

*(Under static contiguous skew collapse on `F4`, peak wait blows up to `588–883 ms`. Isolated single-rep WAN/burst worst outliers across all 102 runs: `721 ms` `rust-mio`, `890 ms` `blood-pool`, `2,048 ms` `rust-tokio`, `2,113 ms` `blood-uring`.)*

<details>
<summary><strong>Full 8-Scenario × 3-Rep 4-Engine Fanout Matrix &amp; 4.3+ Gbps NIC-Cliff Probe (Verbatim 102-Run Data)</strong></summary>

| Scenario (3× Interleaved Reps) | `blood-uring` CPU (RSS · p99) | `blood-pool` CPU (vctx · p99) | `rust-mio` CPU (RSS · p99) | `rust-tokio` CPU (RSS · p99) | Blood Δ vs `mio` / `tokio` |
|---|---:|---:|---:|---:|---:|
| **`F1-256v-hetero`** (833M) | **5,634 ms** (90.7M · 42.2 ms) | 6,067 ms (56k · 39.4 ms) | 6,026 ms (**78.8M** · 41.7 ms) | 6,398 ms (84.8M · **39.3 ms**) | **-6.5%** / **-11.9%** (`uring`) |
| **`F2-512v-2region`** (1.64G) | **9,820 ms** (150.0M · 40.9 ms) | **10,291 ms** (63k · **31.4 ms**) | 10,340 ms (**132.3M** · 42.1 ms) | 11,792 ms (146.5M · 39.5 ms) | **-5.0%** / **-16.7%** (`uring`) |
| **`F4-512v-skew-15pct`**\* (2.67G) | **12,652 ms** (178.8M · **42.8 ms**) | **16,872 ms** (60k · 44.0 ms) | 13,873 ms (**165.3M** · 56.2 ms) | 17,356 ms (175.7M · 58.9 ms) | **-8.8%** (`striped`) / **-2.8%** (`pool` vs `tok`) |
| **`F5-512v-pq-churn`** (~7k PQ hs) | **9,044 ms** (259.6M · 9.1 ms) | **9,788 ms** (56k · **2.26 ms**) | 10,482 ms (**213.3M** · 3.47 ms) | 11,156 ms (243.1M · 3.46 ms) | **-13.7%** / **-18.9%** (`uring`) |
| **`F6-16c-512v-lossy`** (1.62G) | **10,510 ms** (154.0M · **12.6 ms**) | **10,415 ms** (74k · 12.9 ms) | 11,014 ms (**136.2M** · 13.0 ms) | 12,111 ms (150.8M · 13.0 ms) | **-5.4%** / **-14.0%** (`pool` #1) |
| **`F3a-1024v-hetero`** (3.30G) | **16,698 ms** (248.8M · 42.0 ms) | **17,083 ms** (60k · **15.9 ms**) | 18,425 ms (**236.2M** · 42.0 ms) | 20,808 ms (259.2M · 44.0 ms) | **-9.4%** / **-19.8%** (`uring`, both Blood 3/3 0 bad) |
| **`F3b-1536v-hetero`** (3.00G) | **16,971 ms** (410.8M · 7.8 ms) | **17,057 ms** (59k · **7.08 ms**) | 18,657 ms (**409.8M** · 15.2 ms) | 21,623 ms (435.7M · 8.5 ms) | **-9.0%** / **-21.5%** (`uring`; `pool` 3/3 0 bad) |
| **`F3c-2048v-hetero`** (3.29G) | **20,067 ms** (**459.1M** · 42.1 ms) | **19,754 ms** (57k · 42.7 ms) | 22,011 ms (465.0M · **24.4 ms**) | 25,774 ms (495.6M · 42.0 ms) | **-10.3%** / **-23.4%** (`pool` #1; `uring` 3/3 0 bad) |
| **Aggregate (Sum of 8 Medians)** | **101,398 ms** (`8 / 8` wins) | **107,327 ms** (`8 / 8` vs `tok`) | 110,828 ms | 127,018 ms | **`uring` -8.51% / -20.17%** · **`pool` -3.16% / -15.50%** |
| **`F3d-1280v-4gbps-cliff`** *(NIC cap)* | **18,741 ms** (94.25% · **528 ms**) | 21,808 ms (94.61% · 877 ms) | 24,949 ms (88.97% · 532 ms) | 25,420 ms (**94.75%** · 675 ms) | **-24.9%** / **-26.3%** (`uring`) |

\*`F4` compares `blood-uring-striped` vs `rust-mio-striped` and `blood-pool` vs `rust-tokio`; full 6-engine table and all per-rep arrays are in [`FANOUT-CONCURRENCY-REPORT.md`](lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md).

</details>

---

## Decision Logs & Verbatim Evidence Archive

Every experiment up to 23 December — including reverted regressions and raw per-run JSON/text logs (Markdown, JSON, CSV, and plain text only; zero HTML) — is preserved directly in this repository. For the runs of 25 and 26 December, the report and one line per run are in `docs/real-world-tests/evidence/`:

| Artifact | Scope |
|---|---|
| [`docs/real-world-tests/evidence/2026-12-26-frame-end/`](../../docs/real-world-tests/evidence/2026-12-26-frame-end/README.md) | **Repairs behind the frame, 26 December**: `RepairTiming::FrameEnd` against Blood and against our default, the rule written before the runs, the report and every run as CSV. |
| [`docs/real-world-tests/evidence/2026-12-26-rust-vs-blood/`](../../docs/real-world-tests/evidence/2026-12-26-rust-vs-blood/README.md) | **Rust and Blood, 26 December**: the report of two labs together and every run as CSV. |
| [`docs/real-world-tests/evidence/2026-12-26-libraries/`](../../docs/real-world-tests/evidence/2026-12-26-libraries/README.md) | **Three-way standalone library comparison, 26 December**: our Rust crates vs outside crates vs Blood across 224 cells on Zen 3 and Zen 5. |
| [`docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/`](../../docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/README.md) | **Rust and Blood, 25 December**: the report, every run as CSV, and [what changed in Rust since](../../docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/after-the-lab.md). |
| [`lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md`](lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md) | **4-Engine `256 → 2,048`-viewer concurrency & work-stealing shootout** (`rust-mio`, `rust-tokio`, `blood-uring`, `blood-pool`), `perf` hotspot findings, `IOU_F_TWQ_LAZY_WAKE` revert, and 13 raw JSON logs (`confirm-final-3rep.json`, `ceiling-iter4.json`, Iters 0–4). |
| [`lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md`](lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md) | **Final 12×5 (120-run) shootout**, Iterations 5–10 engineering decisions, reverted experiments, crypto & `netsim` tables, cross-interop verification. |
| [`lab-results/beat-rust-2026-12-23/`](lab-results/beat-rust-2026-12-23/) | Verbatim raw JSONs for Iterations 5–10 + `shootout-final-12case-5rep-vs-fair-rust.json` + `interop-final.json` + EPYC 7713 crypto/`netsim` logs. |
| [`LAB-LOG.md`](LAB-LOG.md) & [`lab-results/`](lab-results/) | **Iterations 0–4 decision log** (stock `0.0.19` baseline → slabs/AVX2 → chunk pools/GSO → 128-stream stress → HW/Kernel I/O fixes) + 7 raw JSON datasets. |

---

## Quick Start

Building `experiments/blood` with the full `io_uring` + `UdpBatch` + `open_into` stdlib features requires sealing `BLOOD_STD_STORE` from [`wavey-ai/blood@perf/wavey-rt-beat-rust`](https://github.com/wavey-ai/blood/tree/perf/wavey-rt-beat-rust):

```sh
# Seal std-store from wavey-ai/blood@perf/wavey-rt-beat-rust
(cd /path/to/blood && blood build --std-store /tmp/wavey-std-store)
export BLOOD_STD_STORE=/tmp/wavey-std-store

# Run all 12 native tests (GF256, RLNC burst + domino cascade, crypto, 10% loss Session, 127.0.0.1 4K encrypted UDP loopback)
cd experiments/blood
blood test --engine native

# Run the 12-case 4K sans-I/O netsim parity benchmark
blood build wavey_rt.netsim_main --release --opt 3 --lto thin -o /tmp/wavey-rt-blood-netsim
/tmp/wavey-rt-blood-netsim

# Run the local benchmark suite (GF256, RLNC, clear/AES-256-GCM Session, UDP loopback, 8x PoolTasks)
blood build wavey_rt.main --release --opt 3 --lto thin -o /tmp/wavey-rt-blood
/tmp/wavey-rt-blood
```

### Blood 0.0.23

The same sources build and pass their tests with Blood `0.0.23`; nothing in this folder had to change. The library does: a release seals only its own library sources, so `0.0.23` needs our library commits on top of tag `v0.0.23` (branch `wip/std-0.0.23`, head `3202d133`, not pushed yet), not `perf/wavey-rt-beat-rust`, which belongs to `0.0.22` and older.

- `AesGcmKey.open_into` had to follow `0.0.23`'s AES-GCM key, which now keeps the powers of the GHASH key.
- `0.0.23` keeps its caches in `~/.cache/blood/v1`, no longer in `.blood` beside the sources, and even `blood --version` writes a file there.
- The pool server (`server-pool`) wakes the runtime's helper thread as it queues work, about 500 times a second with 256 viewers. That costs it about 14% more CPU time (6 to 7% more cycles) than with our `0.0.22` library on a Zen 3 machine. It is upstream's change `178ae9ab` in `std/rt/sync.blood`, not ours; our `0.0.22` library is based on an older commit and does not have it. With the old condition put back the difference is gone. The io_uring servers do not use the pool.
- Blood compiles for `x86-64-v3` unless `BLOOD_CPU` names another CPU. Set `BLOOD_CPU=native` for the build of the program only: `blood build --std-store` refuses to work with it. On Zen 3 it gave no clear gain (512 viewers 3.6% fewer cycles; 256 viewers and single streams no measurable difference). It has not been tried on a CPU with AVX-512.

### Regenerating the Rust vs. Blood Charts

From the repository root:

```bash
# Regenerate the 26 December fan-out progress chart
python3 scripts/generate_rust_progress_chart.py

# Regenerate the 23 December Rust vs. Blood SVG charts from experiments/blood/lab-results/beat-rust-2026-12-23/
python3 scripts/generate_rust_vs_blood_charts.py

# Regenerate the 23 December 4-engine fan-out charts from experiments/blood/lab-results/fanout-concurrency-2026-12-23/
python3 scripts/generate_fanout_concurrency_charts.py
```
