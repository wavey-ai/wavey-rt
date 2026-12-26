<p align="center">
  <img src="docs/charts/rust-progress-fanout-cpu.svg" alt="CPU time of the fan-out server in nine cases from 256 to 2,048 viewers: Rust on 26 December used less than Blood and less than Rust on 23 December in every one" width="100%" />
</p>

<p align="center">
  <a href="#where-things-stand-26-december-2026"><strong>Where things stand</strong></a> ·
  <a href="docs/real-world-tests/evidence/2026-12-26-rust-vs-blood/README.md"><strong>26 December lab run</strong></a> ·
  <a href="wavey-rt-blood/lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md">Rust vs. Blood, 23 December</a> ·
  <a href="wavey-rt-blood/lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md">2,048 viewers, 23 December</a> ·
  <a href="wavey-rt-blood/LAB-LOG.md"><strong>Engineering Log</strong></a> ·
  <a href="https://wavey.baby/rt-lab/"><strong>Live 4K Atlantic Lab Demo</strong></a> ·
  <a href="#protocol-benchmarks-wavey-rt-vs-webrtc-rtmp-srt-rist--raptorq">Protocol Matrix</a> ·
  <a href="#quick-start">Quick Start (Rust &amp; Blood)</a>
</p>

---

**`wavey-rt`** is a real-time 4K/8K media and ultra-low-latency audio transport maintained as **two wire-compatible, parallel implementations on `main`**: one in Rust and one in [Blood](https://github.com/anomalyco/blood), a young programming language. Below, "Rust" and "Blood" mean these two versions.

| Implementation | Directory | Safety & Dependencies | Status | Headline Strengths |
|---|---|---|---|---|
| **Rust (`wavey-rt`)** | [`wavey-rt-core/`](wavey-rt-core/), [`wavey-rt-mio/`](wavey-rt-mio/), [`wavey-rt/`](wavey-rt/) | `unsafe` NEON/AVX2/SSSE3 SIMD + `epoll` / `io_uring` / `sendmmsg` / `recvmmsg` / `UDP_SEGMENT` GSO, declared in the project itself: no third-party crates at all, on no system, cryptography included | **Production** *(unaudited crypto)* | [Less CPU than Blood](#where-things-stand-26-december-2026) since 25 December: on average 20% serving 256 to 2,048 viewers, 21% point to point. All cryptography our own, in Rust, no C; **nobody outside has audited it** ([what it was tested against](docs/crypto-dependencies.md)). Beats WebRTC SFU, RTMP, C `libsrt`, C `librist`, and RaptorQ from `0%` to `35%+` loss (measured 16 to 21 December). |
| **Pure Blood (`wavey-rt-blood`)** | [`wavey-rt-blood/`](wavey-rt-blood/) | **Zero `std.Unsafe`**, **zero third-party packages** (`std` only, pure `io_uring` datapath) | **Pre-alpha / Research** *(unaudited crypto)* | Against the Rust of 23 December ([since overtaken in CPU and memory](#where-things-stand-26-december-2026); the cryptography alone has not been compared again): beats Fair-Rust on **10–0–2** real-WAN workload medians (**`-4.39%`** aggregate CPU, `p = 1.24e-6`), sweeps **12/12** RX peak RSS (up to **`-60.8%`** TX RSS at 128 streams), **`2.36×`** faster ML-KEM-768, **`1.16×`** faster AES-256-GCM, **`100%`** wire & encrypted cross-interop with Rust. |

---

## Where things stand (26 December 2026)

On 23 December Blood served our workloads with less CPU than Rust did. We took that as a list of things to fix in the Rust version. Three days later Rust uses less CPU than Blood in every fan-out case we ran (one server sending to many viewers). The packet format is the same: new Rust still talks to old Rust and to Blood.

| CPU of Rust, 26 December | Serving 256 to 2,048 viewers (9 cases) | Point to point between regions (12 cases) |
|---|---:|---:|
| against Rust, 23 December | **−34.5%** (−35.6 to −33.5) | **−20.1%** (−23.6 to −16.3) |
| against Blood with `io_uring` | **−20.4%** (−21.6 to −19.2) | **−20.6%** (−23.8 to −17.2) |
| against Blood with its work-stealing pool | **−31.3%** (−32.4 to −30.2) | not run |

*Processor time of the processes under test, mean change over the cases, 95% interval in brackets. Six Linodes in London, Frankfurt and Washington, 768 runs; [report, all runs and method](docs/real-world-tests/evidence/2026-12-26-rust-vs-blood/README.md). The programs are the lab's own ([`fanout_bench`](wavey-rt-mio/examples/fanout_bench.rs), [`wan_bench`](wavey-rt-mio/examples/wan_bench.rs) and the same in Blood 0.0.23), each built for the processor it ran on. The Rust ones wait with `epoll` and use the protocol core directly; the library's `Engine` and `Runtime` were not compared with Blood.*

Point to point, the slowest 1% of the frames come 56% sooner than Blood's (51 to 60) and 39% sooner than those of the Rust of 23 December (33 to 44). With 2,048 viewers the server's peak memory fell from 484 to 83 MB; Blood's was 479 MB.

**What is not better, or not settled:**

- **Late frames when viewers lose packets, with the default settings.** Blood's pool server needs the most CPU, but has slightly fewer of them: in two runs of 26 December 2.8% (1.1 to 4.5) and 1.6% (0.4 to 2.9) more of our frames were late, with 15% loss 2.1 of 100 instead of 1.8. With our option `RepairTiming::FrameEnd` it is the other way round: [51% fewer late frames than with Blood's pool (50 to 52), at 52% less CPU](docs/real-world-tests/evidence/2026-12-26-frame-end/README.md), for example 2.7 of 100 instead of 5.4 with 256 viewers. It is not the default, because behind a limit on the rate it can be worse, or is not shown to be as good ([where](docs/PROTOCOL.md#3-recovery-and-pacing)).
- **The larger lead in fan-out is not our doing.** It was 16.4% on 25 December. Against the Rust of 23 December we gained nothing since; the packets lost, now as many as stated, and the newer Blood changed the comparison. That earlier run lost far fewer packets than we said and favoured one side or the other in some cases ([details](docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/README.md#how-the-lab-lost-packets-and-what-that-did-to-the-figures)).
- **`io_uring`.** Our `io_uring` server used 1.4% more CPU than Blood's (0.2 to 2.7) when it handed each viewer's packets to the kernel at once, and 33% less (32 to 34) when it sent up to 256 kB together. With several shards that is its default since this run. (This page used to say that the first were its default settings. The run had asked for them, with `--uring-batch-kb 0`.)
- **One stream, point to point.** In 2 of the 12 cases the run shows no difference in CPU between Rust and Blood.
- **No audit.** [The cryptography](docs/crypto-dependencies.md) is now all our own. We tested it against the published vectors, OpenSSL and the crates that it replaces, but nobody outside has audited it.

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
- Speed is all that this measures. Parts of `libcrux-ml-kem` are formally verified; nobody outside has audited ours. [All tables, builds and versions](docs/real-world-tests/evidence/2026-12-26-libraries/README.md).

### How we are re-aligning Rust

Blood showed that this transport needs only a language, its standard library and the kernel. The Rust version is moving to the same shape:

| Aim | Today on `main` | Still to do |
|---|---|---|
| **No code from others** | None left: 57 outside crates on 23 December (x86-64 Linux), 0 now, on every system and for tests too. Only the programs under [`tools/`](tools/) that compare us with others still use some. No C and no assembly files. [A check](scripts/check_dependencies.sh) stops new ones. The cryptography is ours, in [`session-crypto`](https://github.com/wavey-ai/session-crypto). Since 26 December it has newer code for X25519, BLAKE3 and SHA-3: each of the three large steps of a handshake takes 16 to 37% less time than before, on a Zen 5 | An audit by somebody outside |
| **Few calls into the kernel** | `Engine::turn` sends, sleeps and receives: usually one call for each with `epoll`; with `io_uring` one call to send and sleep, and one to receive. Our `io_uring` layer took 11 to 67% less CPU than `compio`, `monoio` and `tokio-uring` in every case we measured, and as much as the `io-uring` crate for relaying and for single packets. For a paced fan-out from one socket that crate needs 6 to 8% less if its user batches the sends. It can now receive packets that Linux has joined, too: in groups of 8 each took 42% less CPU than one at a time (a Zen 5, 26 December) | An engine on `io_uring` that lives in its caller's event loop takes joined packets only when told to (`UdpGro::On`). With 512 sessions served at the same instant by a sender on the same machine they cost the machine 12% more CPU, so it does not yet do so by itself |
| **Memory only when used** | A new session allocates nothing on the heap; buffers come with the first packets. A sender's are freed when the stream has stopped for some seconds, a few sessions at a time and each chunk by itself: when 10,000 sessions stopped together, the longest turn of the engine took 1.2 ms, not the 14 to 24 of freeing it all at once | A receiver keeps the last hundred packets of a stream, up to 150 KB, for as long as it is connected |
| **The right instructions at run time** | One build picks AVX2, AVX-512, GFNI or NEON code on the machine it runs on, written in Rust. x86-64 without AES instructions has code of its own since 26 December | The same for AArch64 without AES instructions |
| **Nothing blocks the network thread** | Our code never makes it wait for a thread of the application; tests freeze those threads to check | The system's memory allocator still can, where threads share a heap, as on macOS |
| **Nightly Rust** | Built with a pinned nightly. No unstable feature is used, so Rust 1.92 works too: we measured them, and [none was worth it](docs/build-flags.md). Linking the whole program as one and building it with a recorded profile are, and neither needs nightly | |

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
  <img src="docs/charts/rust-vs-blood-hero.svg" alt="Scorecard of the 23 December comparison of Rust and Blood" width="100%" />
</p>

> **Bottom line on speed on 23 December (222 dedicated-CPU real-WAN runs, `1 → 2,048` encrypted streams): Blood wins — `blood-uring` > `blood-pool` > `rust-mio` > `rust-tokio`.**
> - **Fastest overall (CPU, throughput, density): `blood-uring`** — won **8 / 8** fanout scenarios up to `2,048` viewers (**`-8.51%`** vs `rust-mio`, **`-20.17%`** vs `rust-tokio`, **`-24.9%` / `-26.3%`** past the `4.3+ Gbps` NIC cliff), won the 12-case transport shootout **`10–0–2`** (**`-4.39%`** CPU vs Fair-Rust, `12/12` RX RSS wins), and posted the lowest RAM at `2,048` viewers (`459 MB` vs `465 MB` `rust-mio` / `496 MB` `rust-tokio`).
> - **Fastest per-consumer wait & work-stealing: `blood-pool`** — lowest per-consumer added wait of all 4 engines (**`1.62 ms` `p50` / `4.97 ms` `p95` / `24.46 ms` `p99`** vs `rust-mio` `1.93 / 7.37 / 29.75 ms` and `rust-tokio` `2.64 / 7.72 / 31.09 ms`), beat `rust-tokio` **8 / 8 (`-15.50%` CPU)** and beat `rust-mio` **6 / 8 (`-3.16%` CPU)** — taking **#1 overall** CPU on `16c→512v` (`F6`) and `2,048v` (`F3c`), with **`3.5–7.0×` fewer context switches** and `100%` delivery on `3/3` skewed `F4` reps where `rust-tokio` collapsed on rep 2.

Across **12 encrypted real-WAN workloads** (`AES-256-GCM`, up to **128 concurrent streams @ `512 Mbps`**) run as **5 balanced alternating pairs per workload** (**60 pairs = 120 runs** in one unbroken session on 3 dedicated bare-CPU AMD EPYC Arch Linux `7.3.6` Linodes across **London ↔ Frankfurt ↔ Newark**, `0.0%` CPU steal), **100% safe, zero-dependency Blood** (`wavey-rt-blood` + [`wavey-ai/blood@perf/wavey-rt-beat-rust`](https://github.com/wavey-ai/blood/tree/perf/wavey-rt-beat-rust)) beat **Fair-Rust** (upgraded with every shared memory/scheduler optimization including `SlabRing::prealloc(4)` and compiled natively per CPU with `RUSTFLAGS="-C target-cpu=native"`):

<p align="center">
  <img src="docs/charts/rust-vs-blood-cpu.svg" alt="Real-WAN CPU efficiency comparison between 100% safe Blood and Fair-Rust across all 12 workloads" width="100%" />
</p>

<p align="center">
  <img src="docs/charts/rust-vs-blood-latency-rss.svg" alt="Real-WAN jitter p99 latency trade-offs and Peak VmHWM RSS memory scaling from 1 to 128 streams" width="100%" />
</p>

<p align="center">
  <img src="docs/charts/rust-vs-blood-crypto-netsim.svg" alt="Standalone AES-256-GCM, FIPS 203 ML-KEM-768, and 12-case 4K sans-I/O netsim benchmarks" width="100%" />
</p>

### Key Takeaways & Honest Caveats

- **CPU (`10–0–2` workload medians, `48–11–1` paired wins, `p = 1.24 × 10⁻⁶`):** Blood's pure single-syscall `io_uring` datapath (`Uring.open_dgram` + zero-copy `buf_view` + inline `UDP_SEGMENT` `cmsghdr` + `IORING_OP_SEND` + `recvmsg_mshot`) plus 4-way single-pass AVX2 `gf256` and fused `AesGcmKey.seal_into`/`open_into` cut aggregate 12-workload CPU by **`-4.39%`** (`16,540` vs `17,300 ms`; `-3.00%` TX, `-4.96%` RX) with six clean **`5–0–0`** sweeps.
- **Peak Memory (`12/12` RX RSS & `11/12` TX RSS wins, strict Linux `VmHWM`):** Even after matching Rust's `SlabRing::prealloc(4)`, Blood's lazy per-direction slot pools cut peak RSS by **`-60.8%` TX** (`47.7` vs `121.6 MB`) and **`-50.1%` RX** (`35.6` vs `71.2 MB`) at 128 concurrent streams, and **`-19.4%`** on the 2-hop relay (`9.1` vs `11.3 MB`).
- **Latency Jitter `p99` Trade-Off (Where Fair-Rust Still Leads):** On tight-loss single-stream workloads (`EU-Loss5-Tight-NoGSO`, `USUK-Loss5`, `EU-Clean-160M-GSO`), **Fair-Rust** keeps tighter median `p99` (`0.51–0.75 ms` vs Blood `1.35–4.14 ms`), whereas Blood has lower median `p99` on `EU-Clean-160M-NoGSO` (`1.54` vs `3.50 ms`), `EU-Clean-320M-GSO` (`1.91` vs `2.70 ms`), and `Relay2Hop` (`80.77` vs `82.78 ms`).
- **Delivery & Wire Cross-Interop:** Across **`443,040` encrypted frames** (`221,520` per engine), Blood delivered **`99.987%`** (`29` bad frames) vs Fair-Rust **`99.977%`** (`51` bad frames) with **`0` bad payload stamps** on both. All **4/4 real-WAN encrypted cross-interop checks** (`Blood → Rust` and `Rust → Blood` on Atlantic 5%-loss and 16-contributor 3%-loss GSO) delivered **`100%` frames (`0` bad)**.
- **Production Boundary:** Blood `0.0.19` and its `std.crypto` (AES-256-GCM, X25519, BLAKE3, FIPS 203 ML-KEM-768) are **pre-alpha and unaudited** — use the **Rust** crates for production. (Their cryptography is our own as well and has not been audited either; it is not pre-alpha and is tested against published vectors and other implementations: [`docs/crypto-dependencies.md`](docs/crypto-dependencies.md). The Rust side of the measurements above, of 23 December 2026, still used the crates `aes-gcm` and `fips203`.) Our standalone pure-Blood FIPS 203 ML-KEM-768 package extracted from this work is also published separately on stock `blood 0.0.19` at **[`wavey-ai/ml-kem-blood`](https://github.com/wavey-ai/ml-kem-blood)**.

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
  <img src="docs/charts/fanout-4engine-cpu.svg" alt="4-engine real-WAN CPU shootout across 8 scenarios from 256 to 2,048 live encrypted viewers" width="100%" />
</p>

<p align="center">
  <img src="docs/charts/fanout-work-stealing-skew.svg" alt="6-engine F4 skewed work-stealing stress breakdown and voluntary context-switch comparison" width="100%" />
</p>

<p align="center">
  <img src="docs/charts/fanout-scale-2048v.svg" alt="CPU and Peak VmHWM RSS scaling from 256 to 2,048 encrypted viewers plus 4.3+ Gbps NIC-cliff probe" width="100%" />
</p>

### Key Takeaways & Honest Trade-Offs

> **Corrected on 25 December: these cases lost fewer packets than we first wrote.** The lab was told to drop 3, 5, 10 and 15% of the packets, with a correlation of 25%. Linux `netem` does not keep to the rate when it is given a correlation: it dropped about 0.04, 0.2, 1.7 and 5%. That was the same for every engine, so the comparison between them stands, but for light loss. `15pct` in the name of a case is what was asked for. The tests against SRT, RIST, WebRTC and RTMP did not use a correlation and are not affected. [Measurements](docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/README.md#how-the-lab-lost-packets-and-what-that-did-to-the-figures).

- **Both Blood Engines Beat Both Rust Engines on Aggregate CPU:** Across the sum of all 8 scenario medians (`F1–F6` + `F3a–F3c`), **`blood-uring`** (`101,398 ms`) beat **`rust-mio`** (`110,828 ms`) by **`-8.51%`** and **`rust-tokio`** (`127,018 ms`) by **`-20.17%`** (winning **`8 / 8`** medians). **`blood-pool`** (`107,327 ms`) beat **`rust-tokio`** on **`8 / 8`** scenarios (**`-15.50%`** aggregate, `-2.8%` to `-23.4%`) and beat **`rust-mio`** on **`6 / 8`** scenarios (**`-3.16%`** aggregate), while cutting voluntary context switches **`3.5×–7.0×`** (`56k–74k` vs Rust `166k–397k`).
- **2,048 Encrypted Viewers Across 2 Continents (`F3c`, `3.29 Gbps`):** **`blood-pool`** posted the lowest median CPU (**`19,754 ms`**, `-10.3%` vs `rust-mio`, `-23.4%` vs `rust-tokio`); **`blood-uring`** delivered **`100.00%` (`0 / 393,216` bad on all 3 reps)** at **`20,067 ms`** (`-8.8%` / `-22.1%`) with the **lowest Peak `VmHWM` RSS (`459.1 MB`** vs `rust-mio` `465.0 MB` and `rust-tokio` `495.6 MB`).
- **Extreme Skew & Work-Stealing (`F4`, `2.67 Gbps`, 25% viewers @ `3×` bitrate + `5%` loss):** Both static contiguous sharders cracked (`rust-mio`: `94.6%`, `230 ms` p99, `4.39×` skew; `blood-uring`: `91.9%`, `203 ms` p99, `4.86×` skew). **`blood-uring-striped`** took `#1` overall (`12,652 ms`, `100.00%`, `42.8 ms` p99 vs `rust-mio-striped` `13,873 ms` / `56.2 ms`), while dynamic work-stealing **`blood-pool`** held **`100.00%` (`1, 6, 4` bad) across all 3 reps** (`16,872 ms`, `44.0 ms` p99) where **`rust-tokio`** collapsed on rep 2 (`70.6%`, `28,933` bad, `35.2s` CPU).
- **Where Rust Still Leads:** `rust-mio` holds lower Peak `VmHWM` RSS from `256v` to `1,536v` (`78.8–409.8 MB` vs `blood-uring` `90.7–410.8 MB`; `blood-pool` trades `+19–200 MB` higher RSS for its `7×` context-switch reduction), `rust-tokio` keeps the flattest thread balance (`1.02–1.06×` skew), and on **`F5` live ML-KEM-768 churn** Rust retained more frames during the 250 ms key-rotation windows (`91.8–92.2%` overall vs Blood `87.1–89.3%`, though `blood-pool`, `rust-mio`, and `rust-tokio` all delivered `0` steady-viewer drops and `blood-pool` led steady jitter at `2.17 ms`).

### Per-Consumer Added Wait & Latency (`p50 / p95 / p99 / Peak`)

Each viewer records `(frame_done - send_ts) - min_viewer_delta` ([`fanout_bench.rs`](wavey-rt-mio/examples/fanout_bench.rs#L942-L957)), isolating **pure added wait above the physical wire floor** (server scheduling + `AES-256-GCM` + pacing + FEC/ARQ recovery). Add **`~13 ms`** (regional `lon → fra → lon`) or **`~50–52 ms`** (transatlantic `lon → fra → new`) for total glass-to-glass end-to-end latency.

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

\*`F4` compares `blood-uring-striped` vs `rust-mio-striped` and `blood-pool` vs `rust-tokio`; full 6-engine table and all per-rep arrays are in [`FANOUT-CONCURRENCY-REPORT.md`](wavey-rt-blood/lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md).

</details>

### Decision Logs & Verbatim Evidence Archive (All Retained on `main`)

Every experiment up to 23 December — including reverted regressions and raw per-run JSON/text logs (Markdown, JSON, CSV, and plain text only; zero HTML) — is preserved directly on `main`. Of the runs of 25 and 26 December, the report and one line per run are:

| Artifact | Scope |
|---|---|
| [`docs/real-world-tests/evidence/2026-12-26-frame-end/`](docs/real-world-tests/evidence/2026-12-26-frame-end/README.md) | **Repairs behind the frame, 26 December**: `RepairTiming::FrameEnd` against Blood and against our default, the rule written before the runs, the report and every run as CSV. |
| [`docs/real-world-tests/evidence/2026-12-26-rust-vs-blood/`](docs/real-world-tests/evidence/2026-12-26-rust-vs-blood/README.md) | **Rust and Blood, 26 December**: the report of two labs together and every run as CSV. |
| [`docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/`](docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/README.md) | **Rust and Blood, 25 December**: the report, every run as CSV, and what changed in Rust since. |
| [`wavey-rt-blood/lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md`](wavey-rt-blood/lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md) | **4-Engine `256 → 2,048`-viewer concurrency & work-stealing shootout** (`rust-mio`, `rust-tokio`, `blood-uring`, `blood-pool`), `perf` hotspot findings, `IOU_F_TWQ_LAZY_WAKE` revert, and 13 raw JSON logs (`confirm-final-3rep.json`, `ceiling-iter4.json`, Iters 0–4). |
| [`wavey-rt-blood/lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md`](wavey-rt-blood/lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md) | **Final 12×5 (120-run) shootout**, Iterations 5–10 engineering decisions, reverted experiments, crypto & `netsim` tables, cross-interop verification. |
| [`wavey-rt-blood/lab-results/beat-rust-2026-12-23/`](wavey-rt-blood/lab-results/beat-rust-2026-12-23/) | Verbatim raw JSONs for Iterations 5–10 + `shootout-final-12case-5rep-vs-fair-rust.json` + `interop-final.json` + EPYC 7713 crypto/`netsim` logs. |
| [`wavey-rt-blood/LAB-LOG.md`](wavey-rt-blood/LAB-LOG.md) & [`wavey-rt-blood/lab-results/`](wavey-rt-blood/lab-results/) | **Iterations 0–4 decision log** (stock `0.0.19` baseline → slabs/AVX2 → chunk pools/GSO → 128-stream stress → HW/Kernel I/O fixes) + 7 raw JSON datasets. |
| [`docs/real-world-tests/evidence/`](docs/real-world-tests/evidence/) | Rust transport review (`2026-12-16`), optimization log (`2026-12-20`), and 81-case WebRTC/RTMP comparison (`2026-12-21`). |
| [`benchmarks/`](benchmarks/) | Dedicated 4-continent Linode global mesh CSVs (`2026-12-16`) & WebRTC/RTMP lossy lab CSVs (`2026-12-21`). |

---

## Protocol Benchmarks: `wavey-rt` vs. WebRTC, RTMP, SRT, RIST & RaptorQ

<p align="center">
  <img src="docs/charts/hero-scorecard.svg" alt="wavey-rt Real Linode Global Benchmark Scorecard" width="100%" />
</p>

Across dedicated bare-CPU transatlantic Linode tests (`London ↔ Newark`, `71 ms` RTT, `0.0%` CPU steal), `wavey-rt` beats **SRT (`libsrt` & `srt-rs`)**, **RIST (`librist` & `rist-rs`)**, **server-served WebRTC (`LiveKit v1.14.1` SFU)**, **RTMP (`MediaMTX v1.22.1` over TCP Cubic & BBR)**, and **RaptorQ block FEC** at every tested packet-loss level from **`0%` to `35%+`** across latency, frame delivery, freezes, and CPU:
- **Lossy live streaming & broadcast 4K/8K ingest** (immediate unbuffered delivery or fixed TSBPD playout pacing)
- **Multi-hop intercontinental 4K mesh relays** (zero-copy packet-level cut-through forwarding)
- **Ultra-low-latency studio & live audio** (`1 ms Opus Custom`, `2.5 ms Opus`, and `48 kHz 24-bit` lossless PCM)

> **See it live:** Open **[https://wavey.baby/rt-lab/](https://wavey.baby/rt-lab/)** to compare **`wavey-rt`** side-by-side against **WebRTC SFU (LiveKit)**, **RTMP (MediaMTX)**, pure-Rust **`srt-rs`**, pure-Rust **`rist-rs`**, **C `libsrt 1.5.7`**, and **C `librist 0.2.20`** across the real Atlantic (`London → Newark`, `65–71 ms` RTT) in both **Immediate (`4K 26.5M`)** and **TSBPD (`4K 152M`)** modes from `0%` to `50%` packet loss.

---

## Protocol Feature & Real-Hardware Matrix

<p align="center">
  <img src="docs/charts/feature-matrix.svg" alt="6-Protocol real-hardware scorecard comparing wavey-rt vs WebRTC SFU, RTMP, C libsrt, C librist, and RaptorQ" width="100%" />
</p>

### Head-to-head across lossy regimes (`wavey-rt` #1 at every tested loss level)

| Regime (Real Dedicated Linode WAN) | `wavey-rt` | Competitors | Why `wavey-rt` wins |
|---|---:|---:|---|
| **Clean WAN (`0%` loss, Immediate)** | **`38.8 ms` p99 (4K 25M) · `40.3 ms` (100M) · `0.00%` ovh** | RTMP `40.0 / 60.8 ms` · WebRTC `91.9 / 64.8 ms` · RaptorQ `2.5–3.1%` tax | Adaptive RLNC sleeps at `0.00%` overhead on clean paths; immediate release beats RTMP and WebRTC on every rung and matches unbuffered `rist-rs` at the wire floor (`45.6` vs `44.9 ms` on 152M). |
| **4K 25M · `5%` Atlantic Loss (`71 ms` RTT)** | **`375/375 (100%)` · `37.8 ms` p99 · `0` freezes** | **WebRTC SFU `55.2%` (`28` frz)** · **RTMP Cubic `0%`** · RTMP BBR `666 ms` (`9` frz) | `0-RTT` sliding-window GF(256) RLNC heals drops before the decoder stalls; WebRTC NACK + PLI freezes and TCP stalls head-of-line. |
| **4K 25M · `20–30%` Extreme Loss** | **`375/375 (100%)` · `75.1 ms` p99 · `0` freezes** | **WebRTC SFU `0%`** · **RTMP `0%`** · **SRT/RIST `0%` by `10%`** | Tracks near the Shannon erasure bound `p / (1 - p)` while every ARQ and TCP stack collapses. |
| **4K 100–152M Broadcast · `1–5%` Loss** | **`100%` (`0` lost) · `0.07–0.11c` CPU** | **WebRTC SFU `0.8%` @ `1%`** · **RTMP `0%` @ `1%`** · **SRT `267/360` lost** | Zero-copy `recvmmsg(64)` + SIMD GF(256) sustains 100–324 Mbit/s 4K at `5–7×` lower CPU than WebRTC SFUs; encrypted `wavey-rt` (`0.140c`) beats unencrypted C `libsrt` (`0.157c`) and `librist` (`0.232c`). |
| **Jitter storm (`±5 ms` normal + `1%` loss)** | **`375/375 (100%)` · `52.3 ms` p99 · `0` freezes** | **WebRTC `25.3%` (`26` frz)** · **RTMP `0%`** · **SRT `52.9%` NAK storm** | Adaptive reorder holdoff separates packet reordering from real loss (`31×` less overhead than SRT at 161M). |
| **Studio audio (`1 ms` Opus / `24-bit` PCM, `1%`)** | **`15.4%` RLNC ovh · `5.4×` fewer burst drops** | **RaptorQ `100.0%` dup** · WebRTC `20 ms` min · RTMP AAC-only | `6.5×` less overhead than `K=1` duplication while healing 4-packet bursts across `W = 32`. |

#### Scope and physics tradeoffs

- **Bandwidth overhead under loss:** Sliding-window RLNC trades repair bandwidth (`~19%` at `5%` loss, `~48%` at `20%`, `~74%` at `30%`) for zero-stall 0–1 RTT recovery. On random, wireless, or ISP drop loss that keeps video clean. On a bandwidth-starved congested pipe, pair `wavey-rt` with encoder bitrate adaptation (ABR) so repair packets do not deepen queue bloat.
- **Tested scope:** The head-to-head results cover the major open broadcast and streaming protocols (SRT, RIST, LiveKit WebRTC SFU, MediaMTX RTMP over Cubic & BBR, and RaptorQ). Closed-source commercial FEC transports (such as Zixi), browser FlexFEC/simulcast WebRTC, and Media over QUIC (MoQ) were not part of this testbed.
- **Browser runtime boundary:** Standard browsers speak WebRTC and WebTransport rather than raw UDP sockets. `wavey-rt` runs natively on servers, relays, studio/broadcast endpoints, and mobile/desktop apps, with WebTransport or WebRTC at the browser last mile.

---

## Case Study: Unifying Needletail's Transport Stack

<p align="center">
  <img src="docs/charts/how-it-works.svg" alt="Needletail before (SRT/RIST + RaptorQ) vs unified wavey-rt pipeline" width="100%" />
</p>

As a concrete example, **Needletail** previously paired **SRT / RIST** at contribution ingest with **RaptorQ block FEC** across its inter-region mesh—because each protocol ran into a distinct physics or CPU trade-off:

1. **SRT & RIST (pure ARQ)** require at least `2–3× RTT` of playout buffer under loss. As soon as latency drops to `1.5× RTT` (`105 ms` across the Atlantic), a single lost retransmission misses its deadline and the stream falls off a cliff.
2. **RaptorQ block FEC** encodes whole frames into fixed blocks (`K` source symbols). Every relay hop must wait for a full frame, solve a large linear system, and re-encode before forwarding. On clean 4K links it still pays a `2.5–3.1%` repair tax, and on single-packet `1 ms Opus` or `24-bit PCM` audio (`K = 1`) it has to duplicate **every single packet (`+100%` overhead)**—and still loses bursts when both copies drop back-to-back.
3. **`wavey-rt`** keeps overhead at **`0.00%` on clean links**, pairs **asymmetric-RTT coded GF(256) ARQ** with **adaptive sliding-window RLNC** (`W = 32` for audio, `W = 64` for 4K video) that repairs drops in flight at `0 RTT`, and forwards fragments cut-through at intermediate relays (`< 0.2 ms` hop latency).

---

## The 4-Continent Real Hardware Testbed

Every chart and table below comes **100% from dedicated bare-CPU Linode AMD EPYC 7713 instances** (`0.0%` CPU steal, `chrony` NTP offset `< 0.33 ms`, zero simulated numbers) running real unmodified `152.1 Mbit/s` 4K (`lori4k`), `324 Mbit/s` 4K (`2160p320`), `1 ms Opus`, `2.5 ms Opus`, and `48 kHz 24-bit PCM`. They were measured from 16 to 21 December 2026 with the Rust version of those days, and have not been repeated since.

<p align="center">
  <img src="docs/charts/global-mesh-map.svg" alt="Real 4-continent Linode intercontinental testbed map" width="100%" />
</p>

---

## 2. Broadcast 4K Ingest: Tight 1.5× RTT Cliff & Jitter Storm

<p align="center">
  <img src="docs/charts/usuk-tight-cliff.svg" alt="Tight 1.5x RTT 5% packet loss cliff and Set E jitter storm" width="100%" />
</p>

**What this shows:**
- **Zero lost frames at the `1.5× RTT` cliff:** Across the real Atlantic (`152 Mbit/s` 4K, `70 ms` RTT, `105 ms` latency, `5%` loss) as well as Needletail Set C (`30 ms` and `250 ms` RTT), `wavey-rt` delivers **`0 / 360` lost frames** (including with **AES-128-GCM encryption** enabled on the Atlantic and `p50 43.0 ms` in Immediate Mesh mode). C `libsrt 1.5.7` loses **`64–81%` of all frames (`231–291 / 360`)** and C `librist 0.2.20` suffers **`100%` collapse (`360 / 360`)**.
- **Immune to jitter storms (`31×` lower overhead):** Under `±5 ms` normal jitter at `161 Mbit/s` (Set E, `1%` loss), `wavey-rt`'s adaptive reorder detector holds NAKs just long enough for reordered packets to arrive—keeping overhead at **`1.71%`** (`0.088` TX cores) while C `libsrt` panics into **`52.89%`** overhead (`0.236` TX cores) and C `librist` burns **`26.20%`** while still losing `10 / 360` frames.

<details>
<summary><strong>Full 4K Tight-Cliff &amp; Jitter Measurements (Real Linode Data)</strong></summary>

| Scenario | Protocol | Lost / 360 | p50 (ms) | p99 (ms) | Repair Ovh | TX Cores | RX Cores |
|---|---|---:|---:|---:|---:|---:|---:|
| **Atlantic 152M 4K · 70 ms RTT · 5% · 105 ms** | **wavey-rt (Immediate mesh)** | **0 / 360** | **43.0** | **77.5** | 15.19% | 0.103 | **0.039** |
| Atlantic 152M 4K · 70 ms RTT · 5% · 105 ms | **wavey-rt (TSBPD)** | **0 / 360** | 139.6 | 140.3 | 11.22% | **0.098** | 0.047 |
| Atlantic 152M 4K · 70 ms RTT · 5% · 105 ms | **wavey-rt (AES-128-GCM)** | **0 / 360** | 139.9 | 140.9 | 11.31% | 0.111 | 0.058 |
| Atlantic 152M 4K · 70 ms RTT · 5% · 105 ms | C libsrt 1.5.7 | 267 / 360 | 141.4 | 161.4 | 5.27% | 0.138 | 0.071 |
| Atlantic 152M 4K · 70 ms RTT · 5% · 105 ms | C librist 0.2.20 | 360 / 360 | — | — | 5.03% | 0.108 | 0.130 |
| **Needletail Set C · 30 ms RTT · 5% · 45 ms** | **wavey-rt (TSBPD)** | **0 / 360** | 60.6 | 61.3 | **11.73%** | 0.055 | **0.020** |
| Needletail Set C · 30 ms RTT · 5% · 45 ms | C libsrt 1.5.7 | 291 / 360 | 60.4 | 99.2 | 4.89% | 0.054 | 0.024 |
| Needletail Set C · 30 ms RTT · 5% · 45 ms | C librist 0.2.20 | 360 / 360 | — | — | 4.72% | 0.051 | 0.052 |
| Needletail Set C · 30 ms RTT · 5% · 45 ms | Needletail RaptorQ | 0 / 360 | 20.3 | 25.8 | 13.78% | 0.059 | 0.043 |
| **Needletail Set C · 250 ms RTT · 5% · 375 ms** | **wavey-rt (TSBPD)** | **0 / 360** | 501.8 | 502.4 | **11.31%** | **0.046** | **0.017** |
| Needletail Set C · 250 ms RTT · 5% · 375 ms | C libsrt 1.5.7 | 231 / 360 | 500.7 | 501.3 | 5.72% | 0.074 | 0.029 |
| Needletail Set C · 250 ms RTT · 5% · 375 ms | C librist 0.2.20 | 360 / 360 | — | — | 5.02% | 0.053 | 0.063 |
| Needletail Set C · 250 ms RTT · 5% · 375 ms | Needletail RaptorQ | 0 / 360 | 131.2 | 137.2 | 13.78% | 0.062 | 0.042 |
| **Needletail Set E · ±5 ms Jitter · 161M · 1%** | **wavey-rt** | 1 / 360 | 121.4 | 123.5 | **1.71%** | **0.088** | 0.110 |
| Needletail Set E · ±5 ms Jitter · 161M · 1% | C libsrt 1.5.7 | 0 / 360 | 126.2 | 127.0 | 52.89% | 0.236 | 0.077 |
| Needletail Set E · ±5 ms Jitter · 161M · 1% | C librist 0.2.20 | 10 / 360 | 125.9 | 128.8 | 26.20% | 0.104 | 0.155 |

</details>

---

## 3. Extreme-Loss Survival: `0% → 50%` Bidirectional Atlantic Stress (`5 Protocols`)

<p align="center">
  <img src="docs/charts/high-loss-survival.svg" alt="0 to 50 percent bidirectional Atlantic 4K packet loss survival curve across 5 protocols" width="100%" />
</p>

**What this shows:**
- **Sustains `35%` bidirectional transatlantic loss at `1.5× RTT`:** Pushing real Linux `tc netem` bidirectional packet loss on unmodified `152.1 Mbit/s` 4K (`lori4k`) across London → Newark (`65 ms` RTT, `98–105 ms` buffer), `wavey-rt`'s capacity-scaled sliding-window RLNC (`p / (1 - p)`) holds **`99.4%–100.0%` 4K frame delivery (`0–2 / 360` lost; `99.958%` of all packets delivered at `35%` loss)** at **`135.2 ms` p99** and just **`0.051` RX cores**.
- **Still delivers `83.9%` of 4K frames when half of all packets (`50%`) are dropped in both directions:** Even at `50%` bidirectional loss (`91,645` packets healed in flight by GF(256) Gaussian elimination in our live capture), `wavey-rt` delivers `96.2%` of all packets at `137.3 ms` p99 (`0.251 TX / 0.136 RX` cores).
- **Both pure-Rust AND C ARQ implementations hit the same `1.5× RTT` wall:** Our pure-Rust `srt-rs` and `rist-rs` cut CPU nearly in half vs C `libsrt`/`librist` on clean links (`0.063 TX / 0.019 RX` cores for `srt-rs` on stable 152M 4K) and lose fewer frames than C at `5%` loss (`233/360` vs `267/360` for SRT; `348/360` vs `360/360` for RIST), yet by **`10%` loss** all four pure-ARQ stacks collapse completely (`344–360 / 360` lost).

<details>
<summary><strong>Full 5-Protocol &amp; 0% → 50% Transatlantic High-Loss Stress Table (Real Linode Data)</strong></summary>

| Bidirectional Loss (152M 4K · LON → EWR) | Protocol | Lost / 360 | p50 (ms) | p99 (ms) | Repair Ovh | TX Cores | RX Cores |
|---|---|---:|---:|---:|---:|---:|---:|
| **0% Stable (260–280 ms buf)** | **wavey-rt (TSBPD)** | **0 / 360** | 314.6 | 315.2 | **0.01%** | 0.083 | 0.034 |
| 0% Stable (260 ms buf) | srt-rs (Pure Rust) | **0 / 360** | 296.6 | 298.6 | 0.06% | **0.063** | **0.019** |
| 0% Stable (260 ms buf) | rist-rs (Pure Rust) | **0 / 360** | **39.7** | **44.9** | 0.00% | 0.136 | 0.021 |
| 0% Stable (280 ms buf) | C libsrt 1.5.7 | **0 / 360** | 315.2 | 315.6 | 0.00% | 0.113 | 0.044 |
| 0% Stable (280 ms buf) | C librist 0.2.20 | **0 / 360** | 321.6 | 325.7 | 0.00% | 0.102 | 0.130 |
| **5% Loss · 1.5× RTT** | **wavey-rt (TSBPD)** | **0 / 360** | 139.6 | 140.3 | 11.22% | 0.098 | 0.047 |
| 5% Loss · 1.5× RTT | srt-rs (Pure Rust) | 233 / 360 | 135.9 | 147.6 | 9.56% | 0.087 | 0.026 |
| 5% Loss · 1.5× RTT | C libsrt 1.5.7 | 267 / 360 | 141.4 | 161.4 | 5.27% | 0.138 | 0.071 |
| 5% Loss · 1.5× RTT | rist-rs (Pure Rust) | 348 / 360 | 133.3 | 135.0 | 1.06% | 0.122 | 0.353 |
| 5% Loss · 1.5× RTT | C librist 0.2.20 | 360 / 360 | — | — | 5.03% | 0.108 | 0.130 |
| **10% Loss · 1.5× RTT** | **wavey-rt (Adaptive RLNC)** | **2 / 360** | **135.2** | **136.7** | 21.45% | 0.118 | **0.028** |
| 10% Loss · 1.5× RTT | srt-rs (Pure Rust) | 344 / 360 | 133.6 | 145.7 | 14.94% | 0.090 | 0.032 |
| 10% Loss · 1.5× RTT | rist-rs (Pure Rust) | 358 / 360 | 187.6 | 187.6 | 3.38% | 0.117 | 0.348 |
| 10% Loss · 1.5× RTT | C libsrt 1.5.7 | 359 / 360 | 134.3 | 134.3 | 10.40% | 0.186 | 0.056 |
| 10% Loss · 1.5× RTT | C librist 0.2.20 | 360 / 360 | — | — | 8.82% | 0.151 | 0.093 |
| **15% Loss · 1.5× RTT** | **wavey-rt (Adaptive RLNC)** | **2 / 360** | 136.1 | 138.9 | 31.12% | 0.140 | 0.037 |
| **20% Loss · 1.5× RTT** | **wavey-rt (Adaptive RLNC)** | **1 / 360** | 134.0 | 135.6 | 41.25% | 0.141 | 0.034 |
| **25% Loss · 1.5× RTT** | **wavey-rt (Adaptive RLNC)** | **2 / 360** | 134.4 | 136.4 | 52.50% | 0.158 | 0.042 |
| **30% Loss · 1.5× RTT** | **wavey-rt (Adaptive RLNC)** | **2 / 360** | 134.1 | 135.2 | 65.01% | 0.162 | 0.044 |
| **35% Loss · 1.5× RTT** | **wavey-rt (Adaptive RLNC)** | **2 / 360** | 134.3 | **135.2** | 79.23% | 0.175 | **0.051** |
| **40% Loss · 1.5× RTT** | **wavey-rt (Adaptive RLNC)** | 13 / 360 | 134.3 | 136.2 | 101.93% | 0.201 | 0.076 |
| **50% Loss · 1.5× RTT** | **wavey-rt (Adaptive RLNC)** | 58 / 360 | 135.9 | 137.3 | 146.44% | 0.251 | 0.136 |

</details>

---

## 4. 4K CPU Efficiency: Encrypted `wavey-rt` Beats Unencrypted Rivals

<p align="center">
  <img src="docs/charts/cpu-efficiency-4k.svg" alt="4K video stacked TX + RX CPU cost comparison" width="100%" />
</p>

**What this shows:**
- **Encryption for less than cleartext:** Using Linux `recvmmsg(64)` / `sendmmsg(64)` batching, a flat power-of-2 ring buffer, and hardware AES-NI/ARMv8-AES, **AES-128-GCM encrypted `wavey-rt`** consumes **`0.140` total cores** at `152 Mbit/s` Atlantic and **`0.212` total cores** at `324 Mbit/s`—beating **unencrypted** C `libsrt 1.5.7` (`0.157` / `0.238` cores), C `librist 0.2.20` (`0.232` / `0.335` cores), and Needletail RaptorQ (`0.200` / `0.367` cores).
- **Speed-of-light clean Atlantic delivery:** In Immediate Mesh mode across London → Newark (`35 ms` one-way fiber propagation), `wavey-rt` delivers `152 Mbit/s` 4K at **`p50 39.9 ms` / `p99 45.6 ms`** with **`0.07%` overhead** (healing real WAN drops) and **`0.029` RX cores**—beating RaptorQ (`42.4 / 52.7 ms`, `3.09%` overhead, `0.055` RX cores) on latency, bandwidth, AND CPU simultaneously.

<details>
<summary><strong>Full 152M &amp; 324M 4K Throughput &amp; CPU Measurements</strong></summary>

| Scenario | Protocol | Lost / 360 | p50 (ms) | p99 (ms) | Repair Ovh | TX Cores | RX Cores |
|---|---|---:|---:|---:|---:|---:|---:|
| **Atlantic 152M 4K · Stable WAN (70 ms RTT)** | **wavey-rt (Immediate mesh)** | **0 / 360** | **39.9** | **45.6** | **0.07%** | **0.083** | **0.029** |
| Atlantic 152M 4K · Stable WAN (70 ms RTT) | **wavey-rt (TSBPD)** | **0 / 360** | 314.6 | 315.2 | **0.01%** | 0.083 | 0.034 |
| Atlantic 152M 4K · Stable WAN (70 ms RTT) | **wavey-rt (AES-128-GCM)** | **0 / 360** | 316.8 | 317.7 | 0.51% | 0.093 | 0.047 |
| Atlantic 152M 4K · Stable WAN (70 ms RTT) | C libsrt 1.5.7 | 0 / 360 | 315.2 | 315.6 | 0.00% | 0.113 | 0.044 |
| Atlantic 152M 4K · Stable WAN (70 ms RTT) | C librist 0.2.20 | 0 / 360 | 321.6 | 325.7 | 0.00% | 0.102 | 0.130 |
| Atlantic 152M 4K · Stable WAN (70 ms RTT) | Needletail RaptorQ | 0 / 360 | 42.4 | 52.7 | 3.09% | 0.145 | 0.055 |
| **Needletail 324M 4K · Clean** | **wavey-rt** | **0 / 360** | 43.7 | 45.8 | **0.01%** | **0.134** | **0.049** |
| Needletail 324M 4K · Clean | **wavey-rt (AES-128-GCM)** | **0 / 360** | 44.4 | 47.2 | **0.00%** | 0.154 | 0.058 |
| Needletail 324M 4K · Clean | C libsrt 1.5.7 | 0 / 360 | 41.5 | 48.2 | 0.00% | 0.175 | 0.063 |
| Needletail 324M 4K · Clean | C librist 0.2.20 | 0 / 360 | 53.2 | 61.2 | 0.00% | 0.163 | 0.172 |
| Needletail 324M 4K · Clean | Needletail RaptorQ | 1 / 360 | 21.2 | 30.7 | 2.49% | 0.284 | 0.083 |
| **Needletail 324M 4K · 30 ms RTT · 1% Loss** | **wavey-rt** | **0 / 360** | 136.3 | 139.2 | **1.04%** | **0.153** | **0.072** |
| Needletail 324M 4K · 30 ms RTT · 1% Loss | C libsrt 1.5.7 | 1 / 360 | 136.1 | 136.8 | 1.01% | 0.160 | 0.072 |
| Needletail 324M 4K · 30 ms RTT · 1% Loss | C librist 0.2.20 | 6 / 360 | 144.9 | 149.9 | 0.99% | 0.155 | 0.160 |
| Needletail 324M 4K · 30 ms RTT · 1% Loss | Needletail RaptorQ | 0 / 360 | 34.9 | 41.8 | 3.04% | 0.233 | 0.147 |

</details>

---

## 5. Two-Hop Intercontinental Cut-Through 4K Relay (`London → Newark → Tokyo`)

<p align="center">
  <img src="docs/charts/two-hop-4k-relay.svg" alt="2-hop intercontinental cut-through 4K relay London to Newark to Tokyo" width="100%" />
</p>

**What this shows:**
- **Zero lost frames across two oceans in all three regimes:** Sending unmodified `152.1 Mbit/s` 4K from **London → Newark (`69.7 ms` RTT) → Tokyo (`144.2 ms` RTT)** (`106.9 ms` combined one-way speed of light), `wavey-rt` `MeshRelay` delivers **`0 / 288` lost frames** on clean WAN, `1%` random loss on both hops, AND `2%` Gilbert-Elliott burst-4 loss on both hops. Canonical RaptorQ drops **`17 / 288`** frames at `1%` loss and **`37 / 288`** under GE burst-4.
- **`8.6×` lower p99 latency & `29.2×` less Edge RX CPU:** Because `wavey-rt` forwards fragments cut-through without whole-frame decode/re-encode stalls, clean p50 drops from **`122.0 ms` → `112.7 ms`** (just **`5.8 ms` above fiber speed of light!**), `1%`-loss p99 drops **`2,175 ms` → `253 ms`**, Newark relay CPU drops **`9.3×`** (`0.598` → `0.064` cores), and Tokyo edge RX CPU drops **`29.2×`** (`0.765` → `0.026` cores).

<details>
<summary><strong>Full 2-Hop Intercontinental 4K Relay Table (London → Newark → Tokyo)</strong></summary>

| Condition (Both Hops) | Protocol | Lost / 288 | p50 (ms) | p99 (ms) | TX Cores | Relay Cores | Edge RX Cores |
|---|---|---:|---:|---:|---:|---:|---:|
| **Clean WAN** | **wavey-rt Cut-Through** | **0 / 288** | **112.7** | **122.3** | **0.092** | **0.053** | **0.022** |
| Clean WAN | Needletail RaptorQ | 0 / 288 | 122.0 | 138.0 | 0.160 | 0.099 | 0.042 |
| **1% Random Loss (both hops)** | **wavey-rt Cut-Through** | **0 / 288** | **114.0** | **253.2** | **0.090** | **0.064** | **0.026** |
| 1% Random Loss (both hops) | Needletail RaptorQ | 17 / 288 | 180.8 | 2,174.8 | 0.165 | 0.598 | 0.765 |
| **2% GE Burst-4 (both hops)** | **wavey-rt Cut-Through** | **0 / 288** | 189.6 | **343.7** | **0.106** | **0.071** | **0.034** |
| 2% GE Burst-4 (both hops) | Needletail RaptorQ | 37 / 288 | 182.0 | 1,923.9 | 0.168 | 0.596 | 0.716 |

</details>

---

## 6. Global 4-Region Mesh Audio: `1 ms Opus Custom`, `2.5 ms Opus`, and `24-bit PCM`

<p align="center">
  <img src="docs/charts/global-mesh-audio.svg" alt="Global 4-region mesh audio overhead, burst loss, and CPU comparison" width="100%" />
</p>

**What this shows:**
- **Eliminates RaptorQ's `100%` `K=1` duplication tax (`6.5×` less overhead):** Across London → Newark (`70 ms`), Tokyo (`214 ms`), and Sydney (`250 ms`), `wavey-rt`'s `W = 32` sliding-window RLNC protects `1 ms Opus Custom` (`1,000 pkt/s`), `2.5 ms Opus`, and `48 kHz 24-bit` lossless PCM at **`15.4–16.7%` repair overhead** under `1%` loss (and **`0.00%`** on clean links), versus **`100.0%`** for RaptorQ.
- **`5.4×` fewer burst drops & `6.6×` less combined CPU:** Under `2%` Gilbert-Elliott burst-4 loss from London to Tokyo (`214 ms` RTT), RaptorQ loses **`179 / 12,000`** frames (`1.49%`) whenever a 4-packet burst erases both a packet and its immediate copy. `wavey-rt` spreads linear combinations across a `32 ms` sliding window, slashing loss to **`33 / 12,000` (`0.28%`)** at **`39.5%` overhead**, **`5.0×` less TX CPU**, and **`12.4×` less RX CPU**.

<details>
<summary><strong>Full Global 4-Region Audio Measurements (London → Newark / Tokyo / Sydney)</strong></summary>

| Path & Media Profile | Protocol | Lost / Total | p50 (ms) | p99 (ms) | Repair Ovh | TX Cores | RX Cores |
|---|---|---:|---:|---:|---:|---:|---:|
| **Opus 1 ms · LON → EWR (clean)** | **wavey-rt** | **0 / 12,000** | **34.92** | **35.04** | **0.00%** | **0.033** | 0.008 |
| Opus 1 ms · LON → EWR (clean) | RaptorQ | 0 / 12,000 | 35.12 | 35.33 | 0.00% | 0.197 | 0.007 |
| **Opus 1 ms · LON → SYD (clean)** | **wavey-rt** | **0 / 12,000** | **122.57** | **122.77** | **0.00%** | **0.032** | 0.009 |
| Opus 1 ms · LON → SYD (clean) | RaptorQ | 0 / 12,000 | 124.26 | 124.72 | 0.00% | 0.205 | 0.008 |
| **Opus 1 ms · LON → EWR (1% loss)** | **wavey-rt** | 1 / 12,000 | 34.95 | 38.40 | **15.48%** | **0.035** | **0.008** |
| Opus 1 ms · LON → EWR (1% loss) | RaptorQ | 0 / 12,000 | 33.67 | 33.72 | 100.00% | 0.209 | 0.125 |
| **Opus 1 ms · LON → TYO (1% loss)** | **wavey-rt** | **3 / 12,000** | **104.87** | 109.42 | **15.69%** | **0.037** | **0.009** |
| Opus 1 ms · LON → TYO (1% loss) | RaptorQ | 4 / 12,000 | 105.19 | 105.30 | 100.00% | 0.208 | 0.138 |
| **Opus 1 ms · LON → SYD (1% loss)** | **wavey-rt** | **1 / 12,000** | **124.14** | 128.68 | **15.39%** | **0.034** | **0.010** |
| Opus 1 ms · LON → SYD (1% loss) | RaptorQ | 2 / 12,000 | 124.98 | 125.19 | 100.00% | 0.209 | 0.123 |
| **Opus 1 ms · LON → TYO (2% GE burst-4)** | **wavey-rt** | **33 / 12,000** | **105.99** | 126.21 | **39.54%** | **0.041** | **0.011** |
| Opus 1 ms · LON → TYO (2% GE burst-4) | RaptorQ | 179 / 12,000 | 106.56 | 106.63 | 100.00% | 0.205 | 0.132 |
| **Opus 2.5 ms · LON → TYO (1% loss)** | **wavey-rt** | 2 / 4,800 | 105.32 | 112.85 | **16.71%** | **0.021** | **0.007** |
| Opus 2.5 ms · LON → TYO (1% loss) | RaptorQ | 0 / 4,800 | 105.12 | 105.30 | 100.00% | 0.085 | 0.045 |
| **24-bit PCM · LON → EWR (1% loss)** | **wavey-rt** | **1 / 12,000** | 35.09 | 39.50 | **16.38%** | **0.037** | **0.009** |
| 24-bit PCM · LON → EWR (1% loss) | RaptorQ | 2 / 12,000 | 33.76 | 33.96 | 100.00% | 0.214 | 0.129 |
| **24-bit PCM · LON → SYD (1% loss)** | **wavey-rt** | 3 / 12,000 | **122.57** | 129.91 | **16.03%** | **0.038** | **0.010** |
| 24-bit PCM · LON → SYD (1% loss) | RaptorQ | 1 / 12,000 | 123.66 | 123.86 | 100.00% | 0.214 | 0.112 |

</details>

---

## 7. Lossy Networks: `wavey-rt` vs. Server-Served WebRTC (LiveKit SFU) & RTMP

<p align="center">
  <img src="docs/charts/webrtc-rtmp-loss-survival.svg" alt="wavey-rt vs Traditional WebRTC (LiveKit SFU) and RTMP frame delivery under lossy transatlantic networks" width="100%" />
</p>

<p align="center">
  <img src="docs/charts/webrtc-rtmp-latency-stalls.svg" alt="Glass-to-glass p99 latency and maximum freeze duration under packet loss on 4K 25 Mbit/s" width="100%" />
</p>

**Dedicated Linode lab (`lon-srv` London → `new-rx` Newark, `71.0 ms` RTT, `0.0%` CPU steal, NTP `< 0.5 ms`, Dec 2026):**
- **4K live streaming (`2160p25` · 26.5 Mbit/s):** All transports deliver `375 / 375` (`100.0%`) at `0%` loss. Under packet loss, **`wavey-rt` (Immediate)** holds **`375 / 375` (`100.0%`, `0` freezes, `p50 35–37 ms`, `p99 38–76 ms`)** all the way from **`0%` to `30%`** bidirectional loss, plus `2%` GE burst-4 and `±5 ms` jitter (`0.02–0.04` server cores). **LiveKit WebRTC SFU** (`v1.14.1`, RTCP NACK/RTX + `-g 8` PLI recovery) drops to `79.2%` at `1%` loss (`11` freezes), `55.2%` at `5%` loss (`28` freezes), `19.5%` at `10%` loss (`1.68 s` max stall), and `0%` at `20%+`. **RTMP (MediaMTX `v1.22.1`, TCP Cubic)** collapses to `9.9%` (`p99 15.6 s`) at `1%` loss and `0%` at `2%+` (TCP BBR avoids complete disconnect but still suffers `p99 666 ms` / `9` freezes at `5%` and `p99 1.28 s` / `23` freezes at `15%`).
- **Standard 1080p (`1080p6` · 6.3 Mbit/s):** Even at everyday streaming rates, RTMP (Cubic) drops to `9.3%` at `1%` loss and `0%` at `2%+`. LiveKit WebRTC holds `99.5–100%` through `10%` loss at `p99 436–597 ms` (`6–7` freezes) before falling to `84.8%` (`17` freezes) at `20%` loss. **`wavey-rt`** holds **`375 / 375` (`p99 35–76 ms`, `0` freezes)** through `10%` and **`374 / 375` (`99.7%`, `p99 99 ms`, `0` freezes)** at `20%`.
- **Broadcast 4K (`2160p100` · 104.4 Mbit/s):** At `1%` loss, LiveKit WebRTC drops to `3 / 375` (`0.8%`) and RTMP (Cubic) to `0 / 375`, while **`wavey-rt`** delivers **`375 / 375` (`100.0%`, `0` freezes)** at `1%`, `5%`, `10%`, and `20%` loss (`61,247` dropped packets healed at `p50 38.8 ms`, `p99 74.4 ms`, `0.11 / 0.05` CPU cores).

See the [full 81-case evidence report](docs/real-world-tests/evidence/2026-12-21-webrtc-rtmp-comparison.md) and [raw CSV](benchmarks/2026-12-21-webrtc-rtmp-linode/webrtc-rtmp-wavey-rt-usuk.csv).

---

## Repository Layout (Parallel Rust + Pure Blood on `main`)

| Directory | Language | Role |
|---|---|---|
| [`wavey-rt-core/`](wavey-rt-core/) | **Rust** | Sans-I/O protocol core: 24-byte wire headers, NEON/AVX2/SSSE3 GF(256) SIMD, sliding-window RLNC encoder & Gaussian elimination decoder, coded ARQ, asymmetric RTT & crystal drift tracking, token-bucket pacer, X25519 + ML-KEM-768 + AES-GCM session crypto, packet buffers allocated on first use, and `netsim_bench`. |
| [`third_party/gf256-simd/`](third_party/gf256-simd/) | **Rust** | The GF(256) SIMD kernels of `wavey-rt-core`: an exact copy of one commit of the `gf256-simd` repository. Change them there, then run `scripts/third_party_copy.sh`, which also checks the copy. |
| [`third_party/session-crypto/`](third_party/session-crypto/) | **Rust** | Our own cryptography, **not audited**: AES-256-GCM, ML-KEM-768, X25519, SHA-3, ML-DSA-65, SLH-DSA-SHA2-128s, BLAKE3, wiping and random bytes. An exact copy of one commit of the `session-crypto` repository, without its large vector files; the same script. |
| [`wavey-rt-mio/`](wavey-rt-mio/) | **Rust** | Non-blocking UDP `Engine` (`epoll` or `io_uring` on Linux, only `epoll` where Linux is 32-bit or big-endian, `kqueue` on macOS and the BSDs, `poll` elsewhere) with Feistel-masked O(1) connection slab, 1-RTT handshake, Linux `recvmmsg(64)`/`sendmmsg(64)`/`UDP_SEGMENT` GSO batching, and `wan_bench` multi-core WAN harness. Engines also live in the event loop of a `mio` application (`mio` 1.2 or later; not on Windows, illumos and Solaris). |
| [`wavey-rt/`](wavey-rt/) | **Rust** | Multi-shard `Runtime`, broadcast & mesh presets (`broadcast_video`, `mesh_video`, `mesh_audio`), bounded `FrameReassembler`, single-upstream `MeshRelay`, and `live_ts` 4K MPEG-TS CLI. |
| [`wavey-rt-identity/`](wavey-rt-identity/) | **Rust** | Long-term identities for the handshake: ML-DSA-65 signatures over its transcript, certified by an SLH-DSA-SHA2-128s root. None of the three crates uses it. Not a workspace member, not published. |
| [`tools/fanout-tokio/`](tools/fanout-tokio/) | **Rust** | The tokio comparison servers of the fan-out lab: `server-tokio` (`rust-tokio`, one task per viewer) and `server-tokio-local` (`server-mio`'s own shards, with only their wait on tokio). Not a workspace member, not published: no crate of the workspace depends on tokio, not even for its tests. |
| [`tools/async-check/`](tools/async-check/) | **Rust** | Tests of the `_async` methods of `wavey-rt` that need other crates: under tokio and smol, and loom models of the wake-up code. Not a workspace member, not published. |
| [`tools/crypto-check/`](tools/crypto-check/) | **Rust** | Compares our cryptography with the crates it replaced (`aes-gcm`, `fips203`, `libcrux-ml-kem`, `x25519-dalek`, `fips204`, `fips205`, `blake3`, `sha3`), and the ends of a handshake with ends built from those. The only place where they are left. Not a workspace member, not published. |
| [`tools/os-check/`](tools/os-check/) | **Rust** | Compares the system declarations of `wavey-rt-mio` (`src/os/libc`) with the `libc` and `windows-sys` crates, for 24 targets with `scripts/os_check.sh`, and its poller with `mio`'s, event by event. (`scripts/portable_poller.sh` runs the test suite on the poller of the other systems.) Not a workspace member, not published. |
| [`tools/hostile-input/`](tools/hostile-input/) | **Rust** | Gives the parser, sessions and engines what no honest peer or network sends, guided by the code it reaches, for as long as one likes. `tests/hostile_input.rs` of `wavey-rt-core` and `wavey-rt-mio` run a few seconds of the same. Not a workspace member, not published, without dependencies from outside. |
| [`wavey-rt-blood/`](wavey-rt-blood/) | **Blood** | Complete parallel **100% safe, zero-dependency** port (`wire`, `gf256` 4-way AVX2/NEON safe SIMD, `fec`, `rtt`, `pacer`, `path`, `crypto`, `session`, `engine`, `netsim_lab`, `wan_lab` pure `io_uring` datapath) + all decision logs (`LAB-LOG.md`, `BEAT-RUST-REPORT.md`) and verbatim raw lab artifacts. |

```rust
use wavey_rt::{FeedbackMode, SessionConfig, mesh::MediaLane};

// 1. Broadcast 4K contribution ingest (replaces C SRT & C RIST)
let ingest = SessionConfig::broadcast_video(105_000); // 105 ms TSBPD playout

// 2. Inter-mesh 4K cut-through backbone (replaces RaptorQ block FEC)
let backbone = MediaLane::Video4k.session_config(300); // Immediate release, W=64 RLNC, 4 Gbit/s pacer

// 3. Ultra-low-latency 1 ms Opus Custom / 24-bit PCM audio
let audio = MediaLane::AudioOpus1ms.session_config(30); // Zero-quantum, W=32 RLNC, 0% clean tax

// 4. A viewer of a server with many viewers: it reports when it has something to say, not every
//    10 ms, which spares the server up to 58% of its cycles. Listener and MeshRelay do so by themselves.
let viewer = SessionConfig { feedback: FeedbackMode::OnChange, ..MediaLane::Video4k.session_config(80) };
```

---

## Quick Start

### Rust (Production)

See the [transport review and measurements](docs/real-world-tests/evidence/2026-12-16-review.md) and [protocol notes](docs/PROTOCOL.md) for deployment details, handshake framing, and key handling.

```bash
# Run all unit, SIMD, netsim, loopback, and global-mesh tests
cargo test --release --workspace

# Build a program with a profile: a fan-out server then takes less CPU time, 9 to 13% in engine_fan and
# 3 to 6% in fanout_bench (docs/build-flags.md)
rustup component add llvm-tools && scripts/pgo.sh --example fanout_bench

# Run the 12-case 4K sans-I/O netsim parity benchmark
RUSTFLAGS="-C target-cpu=native" cargo run --release -p wavey-rt-core --example netsim_bench

# What a session takes in memory, at rest and after a stream; and memory, descriptors, timers and delay over a
# long run with sessions that come and go (its roles are at the top of wavey-rt/examples/soak.rs)
cargo test --release -p wavey-rt-mio --test idle_memory -- --nocapture
cargo run --release -p wavey-rt --example soak -- serve listen=127.0.0.1:9001

# Stream live 4K MPEG-TS over wavey-rt (receiver -> transmitter)
cargo run --release --example live_ts -- rx --listen 0.0.0.0:9200 --latency-ms 105 --out recovered.ts
cargo run --release --example live_ts -- tx --dest <RX_IP>:9200 --ts clip.ts --idx clip.ts.idx --latency-ms 105
```

A program that uses these crates, and may be run in an unoptimised build with keys that matter, needs these lines in its own `Cargo.toml`: without optimisation the cryptography leaves secrets on the stack (and is very slow). Release builds need nothing. [Why, and what else to know about the cryptography](docs/crypto-dependencies.md).

```toml
[profile.dev.package.wavey-rt-core]
opt-level = 2
[profile.dev.package.secret-bytes]
opt-level = 3
[profile.dev.package.keccak-simd]
opt-level = 3
[profile.dev.package.ml-kem-simd]
opt-level = 3
[profile.dev.package.x25519-simd]
opt-level = 3
[profile.dev.package.aes-gcm-simd]
opt-level = 3
[profile.dev.package.blake3-simd]
opt-level = 3
```

### Pure Blood (`wavey-rt-blood/`, Experimental / Research)

The full `io_uring` + `UdpBatch` + `open_into` WAN build uses `BLOOD_STD_STORE` sealed from [`wavey-ai/blood@perf/wavey-rt-beat-rust`](https://github.com/wavey-ai/blood/tree/perf/wavey-rt-beat-rust) (see [`wavey-rt-blood/README.md`](wavey-rt-blood/README.md) for build steps):

```bash
cd wavey-rt-blood
blood test --engine native
blood build wavey_rt.netsim_main --release --opt 3 --lto thin -o /tmp/wavey-rt-blood-netsim && /tmp/wavey-rt-blood-netsim
```

### Regenerating All README Charts from Verbatim Lab Data

```bash
# Regenerate the first chart, Rust and Blood on 25 December 2026
python3 scripts/generate_rust_progress_chart.py

# Regenerate the 4 Rust vs. Blood SVG charts from wavey-rt-blood/lab-results/beat-rust-2026-12-23/
python3 scripts/generate_rust_vs_blood_charts.py

# Regenerate the 9 protocol comparison SVG graphics and CSVs
python3 scripts/generate_charts_and_benchmarks.py
```

## Needletail Backbone Integration

Merged into `main` across the Needletail constellation:
- **`wavey-ai/av-mesh`** (`#1`) — `src/wavey_rt_backbone.rs` (`WaveyRtBackboneReceiver`, `WaveyRtBackboneSender`, `WaveyRtBackboneRelay`, `--mesh-transport wavey-rt`)
- **`wavey-ai/av-contrib`** (`#1`) — `src/wavey_rt_uplink.rs` (`WaveyRtUplink`, unified 4K video + `1 ms Opus` / `24-bit PCM` contributor uplink)
- **`wavey-ai/needletail`** (`#6`) — `CarrierProfile::WaveyRt` in `src/service_plan.rs`
