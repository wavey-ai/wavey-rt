# 4-Engine High-Concurrency Fanout & Work-Stealing Shootout (`256 → 2,048` Encrypted Viewers, 2026-12-23)

> **Corrected on 25 December 2026: the loss was lower than this report says.** Where it names 3, 5, 10 or 15% packet loss, about 0.04, 0.2, 1.7 and 5% of the packets were lost. `netem` was given the rate with a correlation of 25%, and then it does not keep to the rate. That was the same for every engine. [Measurements](../../../../docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/README.md#how-the-lab-lost-packets-and-what-that-did-to-the-figures).

## Executive Verdict

Across **8 real-WAN multi-continent encrypted fanout workloads** (`256`, `512`, `1,024`, `1,536`, and `2,048` live `AES-256-GCM` viewers; `4–16` contributors; heterogeneous `0% / 5% / 10% / 15%` packet loss; skewed `3×` heavy-bitrate tiers; and live `X25519 + FIPS 203 ML-KEM-768` churn storms) executed as **3 balanced interleaved repetitions (`102` total runs, `16,515,072` encrypted frames, `0` bad payload stamps)** on `3× g6-dedicated-8` AMD EPYC 7713 Arch Linux `7.3.6` Linodes (**London ↔ Frankfurt ↔ Newark**, `0.0%` CPU steal), **both pure-Blood engines (`blood-uring` and `blood-pool`) beat both Rust engines (`rust-mio` and `rust-tokio`)**:

- **Aggregate CPU (Sum of 8 Scenario Medians, `F1–F6` + `F3a–F3c`):**
  - **`blood-uring`** *(+ `blood-uring-striped` on skewed `F4`)*: **`101,398 ms`** — **`-8.51%` vs `rust-mio`** (`110,828 ms`) and **`-20.17%` vs `rust-tokio`** (`127,018 ms`), winning **`8 / 8`** scenario medians against both Rust engines.
  - **`blood-pool`** *(`std.tasks.PoolTasks` dynamic atomic chunk work-stealing)*: **`107,327 ms`** — **`-3.16%` vs `rust-mio`** and **`-15.50%` vs `rust-tokio`**, beating **`rust-tokio` on `8 / 8`** scenario medians (`-2.8%` to `-23.4%`) and beating **`rust-mio` on `6 / 8`** (`F2`, `F5`, `F6`, `F3a`, `F3b`, `F3c`), while cutting voluntary context switches **`3.5×–7.0×`** (`56k–74k` vs Rust `166k–397k`).
  - **`rust-mio`** *(+ `rust-mio-striped` on `F4`)*: `110,828 ms`.
  - **`rust-tokio`** *(multi-threaded async tasks + `broadcast` + exact per-viewer timers)*: `127,018 ms`.
- **2,048 Live Encrypted Viewers Across 2 Continents (`F3c-2048v-hetero`, `3.29 Gbps` wire):**
  - **`blood-uring`**: **`20,067 ms`** median (`-8.8%` vs `rust-mio` `22,011 ms`, `-22.1%` vs `rust-tokio` `25,774 ms`), **`100.00%` delivery (`0` bad out of `393,216` frames on all 3 reps)**, and the **lowest Peak `VmHWM` RSS of all 4 engines (`459.1 MB`** vs `rust-mio` `465.0 MB` and `rust-tokio` `495.6 MB`).
  - **`blood-pool`**: **`19,754 ms`** median (**#1 fastest overall**: `-10.3%` vs `rust-mio`, `-23.4%` vs `rust-tokio`), `56.8k` voluntary context switches (`7.0×` lower than `rust-mio`), `100.00%` (`0` bad) on reps 1 & 3 (`96.5%` on rep 2).
- **Extreme Skew & Work-Stealing Stress (`F4-512v-skew-15pct`, `2.67 Gbps`, viewers `0..127` at `3×` bitrate + `15%` loss):**
  - Both static contiguous sharders cracked under contiguous skew (`rust-mio`: `94.59%` med, `230.1 ms` p99, `4.39×` skew; `blood-uring`: `91.94%` med, `203.2 ms` p99, `4.86×` skew).
  - **`blood-uring-striped`** took **#1 overall** (`12,652 ms`, `-8.8%` vs `rust-mio-striped` `13,873 ms`, `100.00%` [`0, 1, 4` bad vs `16, 6, 10`], `42.8 ms` vs `56.2 ms` p99).
  - Among dynamic work-stealing engines (with no prior knowledge of which viewers are heavy), **`blood-pool`** held **`100.00%` (`1, 6, 4` bad) on all 3 reps** at **`16,872 ms`** median and **`44.0 ms` p99** (`1.38×` skew), whereas **`rust-tokio`** ran slower on clean reps (`17,356 ms` med, `58.9 ms` p99) and suffered a congestion collapse on rep 2 (`70.57%`, `28,933` bad, `35,164 ms` CPU).
- **16 Lossy Contributors → 512 Viewers (`F6-16c-512v-lossy-m2m`, `3%` ingress loss + `5%` audience loss):**
  - **`blood-pool`** took **#1 overall** at **`10,415 ms`** (`-5.4%` vs `rust-mio` `11,014 ms`, `-14.0%` vs `rust-tokio` `12,111 ms`), followed closely by **`blood-uring`** at **`10,510 ms`**, with **`100.00%` (`0` bad frames across all 3 reps)** on all four engines.
- **4.3+ Gbps Linode NIC-Cliff Stress (`F3d-1280v-4gbps-cliff`, [`ceiling-iter4.json`](ceiling-iter4.json)):**
  - Pushing past the Linode `g6-dedicated-8` ~4.5–5 Gbps egress shaper (`1,280v @ 4.0 Mbps`), **`blood-uring`** cut CPU by **`-24.9%` vs `rust-mio`** (`18,741` vs `24,949 ms`) and **`-26.3%` vs `rust-tokio`** (`25,420 ms`) while delivering **`94.25%`** (vs `rust-mio`'s `88.97%`) at the lowest p99 (`527.6 ms`); **`blood-pool`** delivered **`94.61%`** at `21,808 ms` (`-12.6%` / `-14.2%` CPU).

> **Honest Caveats & Where Rust Still Leads**
> 1. **Peak Memory (`VmHWM` RSS) at `256–1,536` Viewers & `blood-pool` Footprint:** `rust-mio` retains the lowest Peak `VmHWM` RSS from `256v` to `1,536v` (`78.8–409.8 MB` vs `blood-uring` `90.7–410.8 MB`), until `blood-uring` edges ahead at `2,048v` (`459.1` vs `465.0 MB`). `blood-pool` carries `+19–200 MB` higher peak RSS (`110 MB` at `256v`, `666 MB` at `2,048v`) due to per-chunk `UdpBatch` / GSO staging buffers and cross-thread allocator arena behavior.
> 2. **Live Post-Quantum Churn Window (`F5-512v-pq-churn`):** On the 256 steady (non-churning) viewers, `blood-pool`, `rust-mio`, and `rust-tokio` all had **`0` bad frames across all 3 reps** (`blood-uring` had `0` bad on reps 2–3, `309` on rep 1), and `blood-pool` posted the lowest steady jitter (`2.17 ms` vs Rust `3.02–3.44 ms`) and lower CPU (`9,044` / `9,788 ms` vs `10,482` / `11,156 ms`). However, during the 250 ms key-rotation blackout windows on the 256 churning viewers, Rust retained more in-flight frames (`91.8–92.2%` overall delivery vs `blood-uring` `89.3%` and `blood-pool` `87.1%`) because `blood-pool`'s 1.5 ms gated `chunk_poll` adds ~1 ms handshake turnaround latency.
> 3. **Transient Real-WAN Glitches at `3.0–3.3 Gbps`:** Live transatlantic WAN tests saw occasional single-rep loss spikes across both ecosystems (`rust-tokio` collapsed on `F4` rep 2 and `F3a` rep 2; `rust-mio` dropped `10,402` frames on `F3a` rep 3; `blood-uring` dropped `56,792` frames on `F3b` rep 2; `blood-pool` dropped `13,765` frames on `F3c` rep 2). Reporting all 3 verbatim reps (`min–max` and `bads` arrays) keeps these fully transparent.
> 4. **Worker Skew:** `rust-tokio` achieves the flattest thread balance across all 8 scenarios (`1.02×–1.06×` skew), vs `blood-uring` (`1.10×–1.30×` non-contiguous) and `blood-pool` (`1.38×–1.87×`, since slot 0 also executes the lightweight contributor `Poll` loop).
> 5. **Production Boundary:** Pure-Blood `std.crypto` (AES-256-GCM, X25519, BLAKE3, ML-KEM-768) used in the Blood fanout binary remains **pre-alpha and unaudited**; use the Rust workspace (`wavey-rt-core`, `wavey-rt-mio`, `wavey-rt`) for production.

---

## Lab Topology & Four-Engine Architecture

- **Hardware (`3× g6-dedicated-8`, 8 dedicated bare-CPU AMD EPYC 7713 cores / 16 GB RAM each, Arch Linux `7.3.6-arch1-1`, torn down immediately after completion; `$1.94` total billed):**
  - `lon-tx` (`gb-lon`, `172.236.19.57`): `4–16` live encrypted `contrib-tx` streams + EU audience half (`256–1,024` viewers, `~12 ms` RTT to Frankfurt)
  - `fra-srv` (`eu-central`, `172.104.141.56`): **8-core fanout server under test** (all 4 engines natively compiled per EPYC 7713: Rust `RUSTFLAGS="-C target-cpu=native"` with `lto = "thin"`, Blood `--release --opt 3 --lto thin`)
  - `new-aud` (`us-east`, `172.104.31.218`): transatlantic audience (`256–1,024` viewers, `~92 ms` RTT to Frankfurt) + per-port-bitmask Linux `tc netem` (`ifb0`) heterogeneous loss tiers (`0%`, `5%`, `10%`, `15%` with `25%` Gilbert correlation)
- **Strict Protocol & Wire Parity:** All 4 servers interop with the exact same Rust `contrib-tx` and `aud-rx` binaries (`wavey-rt-mio/examples/fanout_bench.rs`), running `AES-256-GCM`, sliding-window adaptive GF(256) RLNC FEC (`W = 48`), Linux `UDP_SEGMENT` GSO (`48 KB` max super-datagram), and live `X25519 + FIPS 203 ML-KEM-768` churn handshakes (`WVJN`/`WVJA`).

| Engine | Concurrency & I/O Architecture | Source |
|---|---|---|
| **`blood-uring`** (`contiguous` / `striped`) | 8 thread-per-core Linux `io_uring` shards (`Uring.open_dgram`, `push_recvmsg_mshot`, `push_send_to_gso`, `UringWake` eventfd) + 1–2 `Poll` ingest threads + zero-copy `std.sync.Shared<FanoutBatch>` | [`experiments/blood/fanout_lab.blood`](../../fanout_lab.blood) |
| **`blood-pool`** | Unified dual-`Poll` reactor + `std.tasks.PoolTasks` dynamic atomic work-stealing (`par_for_chunks_mut`) over half-interleaved contiguous `[lo..hi)` `ViewerChunk`s with per-chunk `UdpBatch` `recvmmsg` & `send_to_gso` | [`experiments/blood/fanout_lab.blood`](../../fanout_lab.blood) |
| **`rust-mio`** (`contiguous` / `striped`) | 8 thread-per-core `mio` `epoll` shards + `min(contribs, 4)` ingest threads + `Arc<FanoutBatch>` + `sendmsg(UDP_SEGMENT)` GSO | [`wavey-rt-mio/examples/fanout_bench.rs`](../../../../wavey-rt-mio/examples/fanout_bench.rs) |
| **`rust-tokio`** | 8-worker Tokio multi-threaded work-stealing runtime: 1 independent async task per contributor + 1 independent async task per viewer (`256–2,048` live tasks) + `tokio::sync::broadcast` + exact `sleep_until` timers + `sendmsg(UDP_SEGMENT)` GSO | [`wavey-rt-mio/examples/fanout_bench.rs`](../../../../wavey-rt-mio/examples/fanout_bench.rs) |

---

## Full 8-Scenario × 3-Rep Verbatim Confirmation Results (`102` Runs)

Source: [`confirm-final-3rep.json`](confirm-final-3rep.json). Every scenario ran `3` alternating reps (`[mio, tokio, uring, pool]`, reversed on rep 2, forward on rep 3).

| Scenario (Viewers · Wire) | Engine | CPU med (min–max) | User / Sys med | Δ vs `mio` | Δ vs `tokio` | Delivery med (`bad` / rep) | p99 med (steady) | Peak RSS med | Vol Ctx med | Skew |
|---|---|---:|---:|---:|---:|:---:|---:|---:|---:|---:|
| **`F1-256v-hetero`** (4c→256v · 833M) | **`blood-uring`** | **5,634** (5,500–5,694) | 2,091 / 3,559 | **-6.5%** | **-11.9%** | **100.00%** (`0, 0, 0`) | 42.18 ms | 90.7 MB | 198,171 | 1.30× |
| | `blood-pool` | 6,067 (6,063–7,386) | 2,309 / 3,765 | +0.7% | **-5.2%** | **100.00%** (`0, 0, 0`) | 39.40 ms | 110.0 MB | **56,263** | 1.87× |
| | `rust-mio` | 6,026 (5,886–6,105) | 2,016 / 4,026 | ref | -5.8% | **100.00%** (`0, 0, 0`) | 41.67 ms | **78.8 MB** | 234,198 | 1.28× |
| | `rust-tokio` | 6,398 (6,279–6,498) | 2,381 / 4,017 | +6.2% | ref | **100.00%** (`0, 0, 0`) | **39.33 ms** | 84.8 MB | 166,060 | **1.06×** |
| **`F2-512v-2region-hetero`** (8c→512v · 1.64G) | **`blood-uring`** | **9,820** (9,715–9,866) | 3,413 / 6,407 | **-5.0%** | **-16.7%** | **100.00%** (`0, 0, 0`) | 40.86 ms | 150.0 MB | 292,571 | 1.26× |
| | **`blood-pool`** | **10,291** (10,278–11,431) | 3,845 / 6,550 | **-0.5%** | **-12.7%** | **100.00%** (`0, 0, 0`) | **31.40 ms** | 208.2 MB | **62,741** | 1.65× |
| | `rust-mio` | 10,340 (10,221–10,418) | 3,403 / 6,929 | ref | -12.3% | **100.00%** (`0, 0, 0`) | 42.08 ms | **132.3 MB** | 325,677 | 1.26× |
| | `rust-tokio` | 11,792 (11,680–11,853) | 4,226 / 7,565 | +14.0% | ref | 100.00% (`0, 0, 1`) | 39.54 ms | 146.5 MB | 253,319 | **1.03×** |
| **`F4-512v-skew-15pct`** (8c→512v · 2.67G) | **`blood-uring-striped`** | **12,652** (12,425–12,986) | 4,919 / 7,722 | **-8.8%**\* | **-27.1%** | **100.00%** (`0, 1, 4`) | **42.78 ms** | 178.8 MB | 239,147 | 1.10× |
| | `rust-mio-striped` | 13,873 (13,669–14,396) | 5,293 / 8,589 | ref\* | -20.1% | 99.99% (`16, 6, 10`) | 56.20 ms | **165.3 MB** | 260,274 | 1.09× |
| | **`blood-pool`** *(WS)* | **16,872** (16,528–16,891) | 6,031 / 10,841 | — | **-2.8%** | **100.00%** (`1, 6, 4`) | **43.97 ms** | 222.4 MB | **59,974** | 1.38× |
| | `rust-tokio` *(WS)* | 17,356 (16,952–35,164) | 6,937 / 10,418 | — | ref | 99.99% (`11, 28933, 2`) | 58.94 ms | 175.7 MB | 211,318 | **1.02×** |
| | `blood-uring` *(contig)* | 15,154 (12,213–15,301) | 5,856 / 9,298 | — | — | 91.94% (`3, 8433, 7925`) | 203.19 ms | 255.2 MB | 215,215 | 4.86× |
| | `rust-mio` *(contig)* | 15,888 (13,052–16,390) | 6,730 / 8,906 | — | — | 94.59% (`11850, 22, 5322`) | 230.09 ms | 226.1 MB | 247,963 | 4.39× |
| **`F5-512v-pq-churn`** (4c→512v · ~7k PQ hs) | **`blood-uring`** | **9,044** (9,010–12,447) | 3,655 / 5,515 | **-13.7%** | **-18.9%** | 89.25% (`st: 309,0,0`) | 9.10 (8.96) ms | 259.6 MB | 252,864 | 1.28× |
| | **`blood-pool`** | **9,788** (9,691–9,794) | 4,000 / 5,788 | **-6.6%** | **-12.3%** | 87.08% (**`st: 0,0,0`**) | **2.26 (2.17) ms** | 345.4 MB | **56,298** | 1.63× |
| | `rust-mio` | 10,482 (10,324–10,579) | 4,311 / 6,167 | ref | -6.0% | 91.81% (**`st: 0,0,0`**) | 3.47 (3.02) ms | **213.3 MB** | 292,196 | 1.37× |
| | `rust-tokio` | 11,156 (11,089–11,357) | 5,166 / 5,951 | +6.4% | ref | **92.20%** (**`st: 0,0,0`**) | 3.46 (3.44) ms | 243.1 MB | 220,096 | **1.03×** |
| **`F6-16c-512v-lossy-m2m`** (16c→512v · 1.62G) | **`blood-pool`** | **10,415** (10,413–10,533) | 3,672 / 6,790 | **-5.4%** | **-14.0%** | **100.00%** (`0, 0, 0`) | 12.89 ms | 214.9 MB | **73,870** | 1.83× |
| | **`blood-uring`** | **10,510** (10,410–10,592) | 3,479 / 6,999 | **-4.6%** | **-13.2%** | **100.00%** (`0, 0, 0`) | **12.59 ms** | 154.0 MB | 321,348 | 1.18× |
| | `rust-mio` | 11,014 (11,011–11,068) | 3,352 / 7,660 | ref | -9.1% | **100.00%** (`0, 0, 0`) | 13.04 ms | **136.2 MB** | 352,048 | 1.18× |
| | `rust-tokio` | 12,111 (12,025–12,130) | 4,207 / 7,818 | +10.0% | ref | **100.00%** (`0, 0, 0`) | 13.04 ms | 150.8 MB | 264,732 | **1.03×** |
| **`F3a-1024v-hetero`** (8c→1,024v · 3.30G) | **`blood-uring`** | **16,698** (16,495–17,102) | 6,180 / 10,518 | **-9.4%** | **-19.8%** | **100.00%** (`0, 0, 0`) | 42.01 ms | 248.8 MB | 305,018 | 1.28× |
| | **`blood-pool`** | **17,083** (16,868–17,168) | 6,843 / 10,175 | **-7.3%** | **-17.9%** | **100.00%** (`0, 0, 0`) | **15.90 ms** | 341.5 MB | **59,884** | 1.40× |
| | `rust-mio` | 18,425 (18,181–18,505) | 6,777 / 11,707 | ref | -11.5% | 100.00% (`0, 3, 10402`) | 42.00 ms | **236.2 MB** | 345,369 | 1.27× |
| | `rust-tokio` | 20,808 (20,660–46,652) | 8,442 / 12,366 | +12.9% | ref | 100.00% (`1, 74000, 0`) | 43.95 ms | 259.2 MB | 228,724 | **1.02×** |
| **`F3b-1536v-hetero`** (8c→1,536v · 3.00G) | **`blood-uring`** | **16,971** (16,835–18,858) | 6,064 / 10,907 | **-9.0%** | **-21.5%** | 100.00% (`0, 56792, 0`) | 7.83 ms | 410.8 MB | 360,374 | 1.15× |
| | **`blood-pool`** | **17,057** (17,003–17,269) | 6,450 / 10,607 | **-8.6%** | **-21.1%** | **100.00%** (`0, 0, 0`) | **7.08 ms** | 505.8 MB | **59,140** | 1.46× |
| | `rust-mio` | 18,657 (18,428–18,817) | 6,101 / 12,556 | ref | -13.7% | **100.00%** (`0, 0, 0`) | 15.17 ms | **409.8 MB** | 396,141 | 1.14× |
| | `rust-tokio` | 21,623 (21,436–21,657) | 8,382 / 13,157 | +15.9% | ref | **100.00%** (`0, 0, 0`) | 8.49 ms | 435.7 MB | 256,246 | **1.02×** |
| **`F3c-2048v-hetero`** (8c→2,048v · 3.29G) | **`blood-pool`** | **19,754** (19,593–22,519) | 7,373 / 12,381 | **-10.3%** | **-23.4%** | 100.00% (`0, 13765, 0`) | 42.74 ms | 666.4 MB | **56,812** | 1.42× |
| | **`blood-uring`** | **20,067** (19,975–20,068) | 7,249 / 12,819 | **-8.8%** | **-22.1%** | **100.00%** (`0, 0, 0`) | 42.13 ms | **459.1 MB** | 373,332 | 1.19× |
| | `rust-mio` | 22,011 (21,977–22,353) | 7,115 / 14,911 | ref | -14.6% | 100.00% (`0, 0, 1`) | **24.40 ms** | 465.0 MB | 396,890 | 1.18× |
| | `rust-tokio` | 25,774 (25,761–26,734) | 9,916 / 15,964 | +17.1% | ref | 100.00% (`0, 0, 539`) | 41.99 ms | 495.6 MB | 224,891 | **1.02×** |
| **Aggregate (Sum of 8 Medians)** | **`blood-uring`**\* | **101,398 ms** | — | **-8.51%** | **-20.17%** | `8 / 8` CPU wins | — | Lowest at 2,048v | — | — |
| | **`blood-pool`** | **107,327 ms** | — | **-3.16%** | **-15.50%** | `8 / 8` vs tokio | — | +19–200 MB | **3.5–7.0× lower** | — |
| | `rust-mio`\* | 110,828 ms | — | ref | -12.75% | — | — | Lowest ≤1,536v | — | — |
| | `rust-tokio` | 127,018 ms | — | +14.61% | ref | — | — | — | — | **1.02–1.06×** |

\*For `F4`, the sharded aggregate uses `blood-uring-striped` vs `rust-mio-striped` (both contiguous sharders collapse under contiguous skew).

### 4.3+ Gbps NIC-Cliff Stress Probe (`F3d-1280v-4gbps-cliff`, [`ceiling-iter4.json`](ceiling-iter4.json))

| Engine | Delivery (`ok / 245,760`) | Out Wire | Server CPU (`user / sys`) | Δ vs `rust-mio` | p99 Jitter | Peak RSS |
|---|---:|---:|---:|---:|---:|---:|
| **`blood-uring`** | 94.25% (`231,629`) | 4,376.4 Mbps | **18,741 ms** (7,508 / 11,233) | **-24.9%** | **527.6 ms** | 468.9 MB |
| **`blood-pool`** | **94.61%** (`232,506`) | 4,328.5 Mbps | 21,808 ms (9,578 / 12,230) | **-12.6%** | 876.5 ms | 480.0 MB |
| `rust-mio` | 88.97% (`218,657`) | 4,747.6 Mbps | 24,949 ms (10,218 / 14,731) | ref | 532.4 ms | 459.8 MB |
| `rust-tokio` | 94.75% (`232,851`) | 4,290.2 Mbps | 25,420 ms (11,148 / 14,272) | +1.9% | 675.4 ms | **390.1 MB** |

---

## Per-Consumer Wait & Latency (`p50 / p95 / p99 / Peak`)

Because `lon-tx`, `fra-srv`, and `new-aud` are independent WAN hosts without hardware PTP clock sync, each audience viewer `k` computes `(frame_done_k - send_ts) - min_k(frame_done_k - send_ts)` ([`fanout_bench.rs`](../../../../wavey-rt-mio/examples/fanout_bench.rs#L942-L957)). That isolates **exact per-consumer added wait above the physical wire propagation floor** (server queuing, scheduling, `AES-256-GCM`, UDP pacing, and FEC/ARQ recovery). To get **total glass-to-glass latency**, add the physical one-way propagation floor: **`~13 ms`** regional (`lon → fra → lon`) or **`~50–52 ms`** transatlantic (`lon → fra → new`).

### 8-Scenario Aggregate & Clean-WAN Floor (`confirm-final-3rep.json`, `smoke.json`, `smoke-iter4.json`)

| Metric Scope | `blood-pool` | `blood-uring` | `rust-mio` | `rust-tokio` |
|---|---:|---:|---:|---:|
| **8-Scenario Mean of Median `p50` (Typical Wait)**\* | **`1.62 ms`** | `2.01 ms` | `1.93 ms` | `2.64 ms` |
| **8-Scenario Mean of Median `p95`**\* | **`4.97 ms`** | `6.22 ms` | `7.37 ms` | `7.72 ms` |
| **8-Scenario Mean of Median `p99`**\* | **`24.46 ms`** | `29.94 ms` | `29.75 ms` | `31.09 ms` |
| **8-Scenario Mean of Median Peak (`max`)**\* | `151.3 ms` | `173.2 ms` | **`145.8 ms`** | `150.4 ms` |
| **Clean WAN `S0` (256v, 0% loss): `p50 / p95 / p99 / max`** | **`0.93 / 1.99 / 2.56 / 3.62 ms`** *(Iter 4)* | `0.76 / 1.77 / 2.25 / 3.74 ms` *(base)*<br>`1.02 / 2.15 / 2.83 / 15.11 ms` *(Iter 4)* | `0.94 / 2.01 / 2.64 / 4.95 ms` | `1.16 / 2.22 / 2.70 / 3.63 ms` |
| **`F5` Steady Viewers (0% loss): `p50 / p95 / p99 / max` (peak)** | **`0.67 / 1.74 / 2.26 / 8.2 ms`** (`140.3`) | `0.90 / 4.46 / 9.10 / 184.9 ms` (`328.6`) | `1.04 / 2.67 / 3.47 / 8.1 ms` (`8.6`) | `1.66 / 2.98 / 3.46 / 5.9 ms` (**`7.0`**) |
| **`F5` Live PQ Join Latency (true 1-RTT clock `p99` / peak)** | `85.22 / 85.35 ms` | `94.11 / 166.43 ms` | `84.45 / 84.68 ms` | **`84.27 / 84.43 ms`** |
| **Worst Single-Rep Outlier Peak Across All 102 Runs** | `890.0 ms` (`F3c` r2) | `2,113.0 ms` (`F3b` r2) | **`721.2 ms`** (`F3a` r3) | `2,047.7 ms` (`F3a` r2) |

\*Using `blood-uring-striped` / `rust-mio-striped` on `F4` (static contiguous sharding collapses to `588.2 ms` / `861.7 ms` median peak and `755.0 ms` / `882.7 ms` worst peak under contiguous skew).

### Multi-Region Regional (`lon-tx`) vs. Transatlantic (`new-aud`) Split (`512 → 2,048` Viewers)

| Scenario | Engine | Regional `lon-tx` (`p50 / p95 / p99 / max`) | Transatlantic `new-aud` (`p50 / p95 / p99 / max`) |
|---|---|---:|---:|
| **`F2-512v`** | `blood-pool` | **`0.68 / 1.53 / 2.11 / 42.9 ms`** | **`1.41 / 2.53 / 31.40`** / `188.4 ms` |
| | `blood-uring` | `0.73 / 1.66 / 2.20 / 38.7 ms` | `1.51 / 2.71 / 40.86 / 189.6 ms` |
| | `rust-mio` | `0.71 / 1.62 / 2.20` / **`37.1 ms`** | `1.43 / 2.63 / 42.08` / **`91.4 ms`** |
| | `rust-tokio` | `1.14 / 2.03 / 3.03 / 38.5 ms` | `1.77 / 6.36 / 39.54 / 160.3 ms` |
| **`F3a-1024v`** | `blood-pool` | **`1.04 / 2.45 / 3.92`** / `43.0 ms` | **`2.77 / 5.63 / 15.90`** / `198.0 ms` |
| | `blood-uring` | `1.23 / 3.05 / 4.29` / **`41.0 ms`** | `3.16 / 7.39 / 42.01 / 196.2 ms` |
| | `rust-mio` | `1.48 / 3.38 / 6.26 / 42.6 ms` | `3.06 / 10.33 / 42.00 / 196.2 ms` |
| | `rust-tokio` | `2.24 / 3.89 / 4.93 / 44.8 ms` | `3.71 / 6.74 / 43.95 / 197.9 ms` |
| **`F3b-1536v`** | `blood-pool` | **`0.90 / 2.12 / 3.01`** / `27.8 ms` | **`1.96 / 4.47 / 7.08`** / `105.0 ms` |
| | `blood-uring` | `0.97 / 2.55 / 3.36 / 30.5 ms` | `2.60 / 5.17 / 7.83` / **`98.3 ms`** |
| | `rust-mio` | `1.29 / 3.31 / 4.04` / **`25.8 ms`** | `2.60 / 6.47 / 15.17 / 137.4 ms` |
| | `rust-tokio` | `2.06 / 3.61 / 4.26 / 28.2 ms` | `3.27 / 5.18 / 8.49 / 98.5 ms` |
| **`F3c-2048v`** | `blood-pool` | **`0.96 / 2.42 / 4.45 / 43.9 ms`** | **`2.27`** / `8.22 / 42.74 / 201.4 ms` |
| | `blood-uring` | `1.12 / 3.12 / 4.83 / 44.6 ms` | `2.65` / **`7.05`** / `42.13` / **`195.1 ms`** |
| | `rust-mio` | `1.43 / 3.62 / 4.77 / 48.8 ms` | `2.66 / 7.26` / **`24.40`** / `208.4 ms` |
| | `rust-tokio` | `2.32 / 4.18 / 5.32 / 45.8 ms` | `3.73 / 8.33 / 41.99 / 202.0 ms` |

Notice why `max` sits at `~26–49 ms` on regional `lon-tx` (`~13 ms` RTT) and `~188–208 ms` on transatlantic `new-aud` (`~90 ms` RTT) identically across all 4 engines: on `10%` Gilbert-bursty loss tiers, worst-case peak wait is governed by 1–2 link RTTs of ARQ recovery rather than server scheduling, while typical (`p50`) server wait stays **`0.96–2.66 ms`** for Blood/`mio` (`2.32–3.73 ms` for `tokio`) all the way to `2,048` encrypted viewers.

---

## Engineering Optimization Trail & Root-Cause Findings (Iters 0 → 4)

Every iteration was measured on the same 3 Linodes and archived verbatim below:

1. **Iter 0 Baseline ([`matrix-iter0-baseline.json`](matrix-iter0-baseline.json), [`ceiling-iter0-baseline.json`](ceiling-iter0-baseline.json)):**
   - `blood-uring` already beat `rust-mio` on `F5` (`-8.9%`) and `F3a-1024v` (`-5.2%`), but trailed `rust-mio` on `F6` (`+10.1%`, `12,091` vs `10,986 ms`) due to per-shard `clone_batch` copies and `16 + 8 = 24` OS threads on 8 cores.
   - `blood-pool` hit `100.00%` delivery everywhere (including skewed `F4`), but trailed `rust-tokio` by `+30–50%` CPU due to `1 + contribs` ingest threads, unconditional `recvmmsg` polling, and an undiscovered byte-copy bug.
2. **Iter 1–2 ([`smoke-iter1.json`](smoke-iter1.json), [`smoke-iter2.json`](smoke-iter2.json), [`matrix-iter2-blood.json`](matrix-iter2-blood.json)):**
   - Replaced `clone_batch` with zero-copy atomic `std.sync.Shared<FanoutBatch>` and multiplexed contributor ingest.
   - Replaced `blood-pool`'s multi-thread ingest with a unified dual-`Poll` reactor (`contrib_poll` blocking + `chunk_poll` 0 ns non-blocking), cutting `vol_ctx` `4.1×` (`44k` on S0) and beating Rust on kernel `sys_ms` on F2/F6, while exposing a remaining `+1.5–2.4 s` `user_ms` gap.
3. **EPYC `perf record` / `perf annotate` Breakthrough → Iter 3 ([`smoke-iter3.json`](smoke-iter3.json), [`matrix-iter3-blood.json`](matrix-iter3-blood.json)):**
   - `perf record -F 999` on `fra-srv` revealed that **`Vec.slice(lo, hi)` in Blood allocates a new `Vec` and copies byte-by-byte** — consuming **`20.02%` of `blood-pool`'s entire CPU** inside `flush_viewer_fd_gso` (93.1% of that function in one `movzbl`/`mov` bounds-checked loop!) and executing `3×` copies per incoming ACK in `uring_reap_fanout`. Meanwhile, Blood's AES-256-GCM (`10.93%` combined) already outperformed Rust's `aes-gcm` crate (`13.31%`).
   - Switching every `.slice(lo, hi)` to zero-copy `.view_of()[lo..hi]` + `copy_within` and reading `io_uring` provided buffers directly (`pv`) immediately cut `blood-pool` CPU by `25–33%` (flipping `blood-pool` ahead of `rust-tokio` on F4, F5, and F6).
   - **Reverted Regression Captured Honestly (`matrix-iter3-blood.json`):** Testing Linux 7.3.6 `submit_and_wait_batch(1, 7, ..., 150)` (`IORING_FEAT_MIN_TIMEOUT`) under `IORING_SETUP_DEFER_TASKRUN` triggered Linux's `IOU_F_TWQ_LAZY_WAKE` (`wait_min > 1`), delaying single `eventfd` wakes until the 2 ms timeout and causing synchronized microburst drops on F2/F4/F5 — **reverted** to `submit_and_wait_timeout(1, ...)`.
4. **Iter 4 & Final Polish ([`smoke-iter4.json`](smoke-iter4.json), [`matrix-iter4-blood.json`](matrix-iter4-blood.json), [`ceiling-iter4.json`](ceiling-iter4.json), [`f3a-verify.json`](f3a-verify.json), [`confirm-final-3rep.json`](confirm-final-3rep.json)):**
   - Restored `blood-uring` to `submit_and_wait_timeout(1, ...)` + `24` send buffers + `1–2` ingest threads, added `snd_tail_open` to `Session.has_tx_work()`, restored `blood-pool`'s `1.5 ms` gated `chunk_poll`, added half-interleaved chunk dispatch ordering (`0, H, 1, H+1, ...`) to smooth bursts across multi-region destinations without breaking contiguous `[lo..hi)` skew chunks, and capped per-wave contributor drain at `rlim < 24`.
   - Result: both `blood-uring` and `blood-pool` beat both `rust-mio` and `rust-tokio` in aggregate CPU across the 102-run 3-rep confirmation matrix up to `2,048` live encrypted viewers.

---

## Verbatim Raw Evidence Index

All 13 raw JSON files from the dedicated-CPU Linode session are committed verbatim in this directory:

- [`confirm-final-3rep.json`](confirm-final-3rep.json) — **Final 8-scenario × 3-rep interleaved confirmation shootout (`102` runs, `256 → 2,048` viewers)**
- [`ceiling-iter4.json`](ceiling-iter4.json) — 4-engine `1,024 / 1,536 / 2,048v` + `F3d-1280v` 4.3+ Gbps NIC-cliff probe (`16` runs)
- [`f3a-verify.json`](f3a-verify.json) — `F3a-1024v` 2-rep half-interleaved chunk verification (`4` runs)
- [`matrix-iter4-blood.json`](matrix-iter4-blood.json) & [`smoke-iter4.json`](smoke-iter4.json) — Iteration 4 verification (`13` runs)
- [`matrix-iter3-blood.json`](matrix-iter3-blood.json) & [`smoke-iter3.json`](smoke-iter3.json) — Iteration 3 zero-copy `.view_of()` + `IOU_F_TWQ_LAZY_WAKE` regression capture (`13` runs)
- [`matrix-iter2-blood.json`](matrix-iter2-blood.json) & [`smoke-iter2.json`](smoke-iter2.json) — Iteration 2 dual-`Poll` `blood-pool` + `Shared<FanoutBatch>` (`11` runs)
- [`smoke-iter1.json`](smoke-iter1.json) — Iteration 1 unified-`Poll` ACK-barrier discovery (`2` runs)
- [`matrix-iter0-baseline.json`](matrix-iter0-baseline.json), [`ceiling-iter0-baseline.json`](ceiling-iter0-baseline.json), [`smoke.json`](smoke.json) — Unoptimized Iteration 0 4-engine baselines (`64` runs)
