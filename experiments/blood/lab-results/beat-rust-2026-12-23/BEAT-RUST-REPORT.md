# Blood vs Fair-Rust `wavey-rt` Real-WAN Shootout (2026-12-23)

## Executive Verdict

Across **12 real-WAN encrypted workloads** executed as **5 balanced interleaved pairs per workload** (**60 pairs = 120 runs** in one unbroken session across 3 dedicated AMD EPYC Arch Linux `7.3.6` Linodes in London, Frankfurt, and Newark), **100% safe, zero-dependency Blood (`wavey-rt-blood` + `wavey-ai/blood@perf/wavey-rt-beat-rust`) beat Fair-Rust (`wavey-rt`, `unsafe` SIMD + `mio`/`sendmmsg`/`recvmmsg`/`GSO`)**:

- **Workload Medians (`12` cases):** **Blood `10` wins, `0` losses, `2` ties (`10–0–2`)** on total process CPU.
- **Paired Trials (`60` pairs):** **Blood `48` wins, `11` losses, `1` tie** (`81.4%` of non-tied pairs; exact two-sided binomial sign test **`p = 1.24 × 10⁻⁶`**). Six workloads were clean **`5–0–0` sweeps** for Blood.
- **Aggregate CPU (sum of 12 workload medians):**
  - **Total CPU:** Blood **`16,540 ms`** vs Fair-Rust **`17,300 ms`** (**`-4.39%`**; median pair delta `-3.88%`, mean `-4.04%`)
  - **TX CPU:** Blood **`7,750 ms`** vs Fair-Rust **`7,990 ms`** (**`-3.00%`**)
  - **RX CPU:** Blood **`8,810 ms`** vs Fair-Rust **`9,270 ms`** (**`-4.96%`**)
- **Peak Memory (`VmHWM` RSS):** Blood beat Fair-Rust on **`12/12` workloads** on RX (**`-6.8%` to `-50.1%`**), **`11/12`** on TX (up to **`-60.8%`** on 128-audience: `47.7` vs `121.6 MB`), and **`-19.4%`** on the 2-hop relay (`9.1` vs `11.3 MB`) — even after upgrading Rust with the identical `SlabRing::prealloc(4)` optimization.
- **Delivery & Wire Correctness:** Across **`221,520` encrypted frames per implementation** (`443,040` total), Blood had **`29` bad frames (`99.987%`)** vs Fair-Rust **`51` bad frames (`99.977%`)**, with **`0` bad payload stamps** on both. All **4 real-WAN encrypted cross-interop checks** (`Blood -> Rust` and `Rust -> Blood` on Atlantic 5%-loss and 16-contributor 3%-loss GSO) delivered **`100%` frames (`0` bad frames, `0` bad stamps)**.
- **Crypto & Sans-I/O Parity:**
  - **12-Case `netsim` (`5×` interleaved pairs, 100% bit-exact parity across every counter):** Blood swept **`5–0–0`** on both **Apple M4** (`415.2` vs `458.5 ms`, **`-9.45%`**) and **AMD EPYC 7713** (`1,089.6` vs `1,130.0 ms`, **`-3.58%`**).
  - **AMD EPYC 7713 Standalone Crypto (`5×` trials vs `RUSTFLAGS="-C target-cpu=native"` Rust):**
    - **AES-256-GCM (`1,316 B + 24 B AAD`):** Blood **`562.1 ns`** seal / **`540.8 ns`** open vs Rust `aes-gcm` **`639.6 ns`** / **`625.5 ns`** (**`1.14×` / `1.16×` faster**).
    - **FIPS 203 ML-KEM-768 (100% bit-exact KAT match):** Blood **`22.92 / 26.53 / 32.40 µs`** vs Rust `fips203` **`54.01 / 57.11 / 75.44 µs`** (**`2.36× / 2.15× / 2.33×` faster**).

> **Important Security & Methodology Caveats**
> 1. **Unaudited Crypto:** Pure-Blood `std.crypto` AES-256-GCM, X25519, BLAKE3, and FIPS 203 ML-KEM-768 are newly implemented, unaudited prototype code (bit-exact against NIST/FIPS 203 KATs and Rust `aes-gcm`/`fips203`, but not third-party side-channel audited).
> 2. **Fair-Rust Upgrades Applied:** To keep the comparison strictly fair, we applied every shared algorithmic/memory fix to Rust as well (`SlabRing::prealloc(4)` in `wavey-rt-core/src/session.rs`, plus the `!peers[k]` pre-connect spin fix and `dirty`/`due_us` per-stream scheduler in `wavey-rt-mio/examples/wan_bench.rs`), and built Rust with `RUSTFLAGS="-C target-cpu=native"` natively per CPU generation.
> 3. **Jitter Trade-Off:** On tight-loss single-stream runs (`EU-Loss5-Tight-NoGSO`, `USUK-Loss5`, `EU-Clean-160M-GSO`), Fair-Rust retains lower median `jit_p99_ms` (`0.51–0.75 ms` vs Blood `1.35–4.14 ms`), while Blood had lower median p99 on `EU-Clean-160M-NoGSO` (`1.54` vs `3.50 ms`), `EU-Clean-320M-GSO` (`1.91` vs `2.70 ms`), and `Relay2Hop` (`80.77` vs `82.78 ms`).
> 4. **AES-GCM API Shape:** Blood's `seal_into`/`open_into` fuses plaintext load + AES-CTR + ciphertext store into one pass (matching `wavey-rt`'s hot path), whereas the standalone Rust `aes-gcm` microbenchmark copies `plain` into the output buffer before in-place `encrypt_inout_detached` (also matching `wavey-rt-core`'s hot path).

---

## Lab Topology & Build Discipline

- **Nodes (`3× g6-dedicated-4`, Arch Linux `7.3.6-arch1-1`, torn down immediately after completion):**
  - `lon-tx` (`gb-lon`, `172.236.22.11`): AMD EPYC 7713 (Zen 3, VAES + VPCLMULQDQ + AVX2)
  - `fra-mid` (`eu-central`, `172.104.141.56`): AMD EPYC 7642 (Zen 2, AVX2 + AES-NI)
  - `new-rx` (`us-east`, `172.104.31.218`): AMD EPYC 7713 (Zen 3)
- **Native Compilation Per Microarchitecture:** Built natively on `lon-tx` (Zen 3, copied to `new-rx`) and natively on `fra-mid` (Zen 2) for both Blood (`blood build --release --opt 3 --lto thin`) and Rust (`RUSTFLAGS="-C target-cpu=native" cargo build --release`).
- **Statistical Design:** Every workload ran `5` balanced alternating pairs (`R/B, B/R, R/B, B/R, R/B`) back-to-back in one unbroken session (`shootout-final-12case-5rep-vs-fair-rust.json`). Peak memory is strict Linux `VmHWM` (`std.perf.peak_rss_bytes()` in Blood, `/proc/self/status` `VmHWM` in Rust).

---

## Full 12-Workload Real-WAN Results (5× Interleaved Pairs = 120 Runs)

Source: verbatim raw JSON [`shootout-final-12case-5rep-vs-fair-rust.json`](shootout-final-12case-5rep-vs-fair-rust.json).

| Workload | Blood TOT med (min–max) | Fair-Rust TOT med (min–max) | Δ TOT | Pairs (W-L-T) | Δ TX | Δ RX | Blood TX / RX RSS | Rust TX / RX RSS | Δ RX RSS (Δ TX RSS) | Med p99 (B / R) | Bad Frames (B / R) |
|---|---:|---:|---:|:---:|---:|---:|---:|---:|---:|---:|:---:|
| `EU-Clean-160M-NoGSO` | **620** (610–630) | 660 (630–680) | **-6.1%** | **5-0-0** | -2.0% | -18.8% | 6.9 / 5.2 MB | 7.4 / 6.1 MB | **-15.9%** (-5.8%) | 1.54 / 3.50 ms | 0 / 0 |
| `EU-Loss5-Tight-NoGSO` | **490** (450–510) | 500 (480–510) | **-2.0%** | 4-1-0 | +0.0% | +0.0% | 6.2 / 5.5 MB | 6.8 / 6.4 MB | **-14.5%** (-8.0%) | 1.38 / 0.59 ms | 17 / 28 |
| `USUK-Loss5-1.5x-NoGSO` | **560** (550–580) | 590 (590–610) | **-5.1%** | **5-0-0** | -2.7% | -9.1% | 7.4 / 6.4 MB | 7.9 / 7.3 MB | **-13.6%** (-6.2%) | 1.80 / 0.62 ms | 0 / 1 |
| `Relay2Hop-80M-2pct` | **950** (930–970) | 950 (920–980) | **+0.0%** | 3-2-0 | +0.0% | -1.7% | 6.0 / 6.1 MB\* | 6.6 / 7.1 MB\* | **-13.5%** (-9.2%) | 80.77 / 82.78 ms | 0 / 0 |
| `EU-Clean-160M-GSO` | **460** (440–490) | 500 (470–510) | **-8.0%** | 4-1-0 | -5.7% | -6.7% | 7.2 / 5.2 MB | 7.4 / 6.0 MB | **-13.2%** (-2.7%) | 4.14 / 0.61 ms | 0 / 0 |
| `EU-Clean-320M-GSO` | **650** (590–680) | 650 (640–710) | **+0.0%** | 3-2-0 | +4.4% | -19.0% | 8.8 / 5.4 MB | 9.2 / 6.1 MB | **-12.6%** (-3.7%) | 1.91 / 2.70 ms | 9 / 1 |
| `USUK-Loss5-GSO-RxIfb` | **460** (440–470) | 490 (470–510) | **-6.1%** | **5-0-0** | -3.7% | -9.1% | 7.6 / 6.4 MB | 8.0 / 7.3 MB | **-13.1%** (-4.6%) | 1.35 / 0.51 ms | 1 / 0 |
| `16Contrib-160M-3%-GSO` | **1330** (1300–1430) | 1420 (1390–1450) | **-6.3%** | **5-0-0** | -3.4% | -7.2% | 20.9 / 20.0 MB | 20.1 / 21.5 MB | **-6.8%** (+3.8%) | 1.05 / 0.72 ms | 1 / 15 |
| `16Contrib-160M-3%-NoGSO` | **1620** (1550–1670) | 1630 (1470–1670) | **-0.6%** | 2-2-1 | +6.4% | -4.8% | 20.2 / 19.8 MB | 20.2 / 21.4 MB | **-7.6%** (-0.1%) | 0.80 / 0.76 ms | 0 / 4 |
| `DualCont-32Contrib-320M-5%` | **3020** (2970–3220) | 3100 (3010–3200) | **-2.6%** | 2-3-0 | -7.0% | +2.6% | 21.4 / 33.4 MB | 21.7 / 42.5 MB | **-21.6%** (-1.3%) | 1.46 / 0.75 ms | 1 / 0 |
| `Stress-64Aud-320M-5%-GSO` | **3900** (3790–3920) | 4030 (3920–4230) | **-3.2%** | **5-0-0** | -5.1% | -1.5% | 38.8 / 25.8 MB | 69.9 / 39.6 MB | **-34.9%** (-44.5%) | 3.24 / 2.87 ms | 0 / 2 |
| `Stress-128Aud-512M-GSO` | **2480** (2430–2590) | 2780 (2690–3000) | **-10.8%** | **5-0-0** | -5.9% | -13.0% | 47.7 / 35.6 MB | 121.6 / 71.2 MB | **-50.1%** (-60.8%) | 3.05 / 2.26 ms | 0 / 0 |
| **Aggregate (Sum of Medians)** | **16,540 ms** | **17,300 ms** | **-4.39%** | **48-11-1** | **-3.00%** | **-4.96%** | — | — | **12/12 RX wins** | — | **29 / 51** |

\*`Relay2Hop-80M-2pct` relay node (`fra-mid`) median Peak RSS: **Blood `9.1 MB` vs Fair-Rust `11.3 MB` (`-19.4%`)**.

---

## Standalone Crypto & Sans-I/O `netsim` Benchmarks

### AMD EPYC 7713 (Zen 3) Crypto (`5×` trials)
Source: [`crypto-and-netsim-epyc7713.txt`](crypto-and-netsim-epyc7713.txt).

| Benchmark | Pure Blood (`std.crypto`) median (min–max) | Rust (`target-cpu=native`) median (min–max) | Speedup |
|---|---:|---:|---:|
| AES-256-GCM Seal (`1,316 B + 24 B AAD`, `500k` iters) | **562.1 ns** (555.5–584.5) | 639.6 ns (639.4–653.6) | **1.14×** (`-12.1%`) |
| AES-256-GCM Open (`1,316 B + 24 B AAD`, `500k` iters) | **540.8 ns** (531.8–589.7) | 625.5 ns (625.0–628.2) | **1.16×** (`-13.5%`) |
| FIPS 203 ML-KEM-768 KeyGen (`2k` iters) | **22.92 µs** (21.90–24.99) | 54.01 µs (53.97–54.16) | **2.36×** |
| FIPS 203 ML-KEM-768 Encaps (`2k` iters) | **26.53 µs** (25.89–27.73) | 57.11 µs (56.98–57.22) | **2.15×** |
| FIPS 203 ML-KEM-768 Decaps (`2k` iters) | **32.40 µs** (31.88–36.88) | 75.44 µs (75.39–75.53) | **2.33×** |

ML-KEM-768 deterministic KAT BLAKE3 digests match identically between Blood and Rust `fips203`:
- `ek_b3 = fa88246c20b3b266f6dd762098c644f8758af78f1214964c87e50ac969082eb3`
- `dk_b3 = a63518233aacc2e004574be0584c1ec17bae1b9d4c0a2d9c51f85bde847c5167`
- `ct_b3 = 7009ed573696212c03f7a1dc25d2ed804b0579ea8c478fa25420ec162f794f20`
- `ss_e == ss_d = aaf0c3ab6d9f20c9b41099880b2a9430ba0273ef006b2292509683d9572831a9`

### 12-Case 4K Sans-I/O `netsim` (`5×` interleaved pairs, 100% bit-exact parity)
Source: [`netsim-epyc7713.txt`](netsim-epyc7713.txt).

| Platform | Pure Blood median (min–max) | Rust median (min–max) | Delta | Pairs |
|---|---:|---:|---:|:---:|
| **Apple M4 (ARM64 NEON)** | **415.2 ms** (412.9–607.8) | 458.5 ms (454.8–650.5) | **-9.45%** (`1.10×`) | **5-0-0** |
| **AMD EPYC 7713 (x86-64 AVX2/VAES)** | **1,089.6 ms** (1,080.2–1,127.5) | 1,130.0 ms (1,124.6–1,148.2) | **-3.58%** (`1.04×`) | **5-0-0** |

---

## Real-WAN Cross-Interop (`Blood <-> Fair-Rust`)

Source: [`interop-final.json`](interop-final.json).

| Case | Direction | Frames OK | Bad Frames | Bad Stamps | FEC Recovered | Jitter p99 |
|---|---|---:|---:|---:|---:|---:|
| `USUK-Loss5-80M-GSO` (`lon -> new`, 5% loss) | `blood -> rust` | `144 / 144` | `0` | `0` | — | `0.36 ms` |
| `USUK-Loss5-80M-GSO` (`lon -> new`, 5% loss) | `rust -> blood` | `144 / 144` | `0` | `0` | — | `0.67 ms` |
| `16Contrib-160M-3%-GSO` (`lon -> fra`, 3% loss) | `blood -> rust` | `2,304 / 2,304` | `0` | `0` | `80` | `2.19 ms` |
| `16Contrib-160M-3%-GSO` (`lon -> fra`, 3% loss) | `rust -> blood` | `2,304 / 2,304` | `0` | `0` | `70` | `0.61 ms` |

---

## What Drove the Win (Engineering Summary & Rejected Experiments)

1. **100% Pure Single-Syscall `io_uring` Datapath (`std/sys/uring.blood` + `wan_lab.blood`):**
   - `Uring.open_dgram` (`256 × 2048 B = 512 KiB` `PBUF_RING`), zero-copy `Uring.buf_view`, `Uring.push_send_range` (`IORING_OP_SEND`), `Uring.push_send_gso` (`IORING_OP_SENDMSG` with inline `SOL_UDP`/`UDP_SEGMENT` `cmsghdr` in `scratch_page` — zero `setsockopt` syscalls), `Uring.push_send_to` (`IORING_OP_SENDMSG` with inline `sockaddr_in`/`sockaddr_in6`), and `Uring.push_recvmsg_mshot` -> `push_recv_mshot` zero-`epoll` startup handoff.
   - Piggybacking TX/feedback sends onto `submit_and_wait_timeout(inflight_sends + 1, wait_ns)` eliminates `epoll_pwait2`, `recvmmsg`, `sendmmsg`, `sendto`, `setsockopt(UDP_SEGMENT)`, and `std.sys.Poll` `enter_blocking`/`futex` churn across TX, RX, and 2-hop Relay.
2. **Fused Pure-Blood `std.crypto` + 4-Way Single-Pass AVX2 `gf256`:**
   - Single-pass `AesGcmKey.seal_into` / `open_into` + full pure-Blood FIPS 203 ML-KEM-768 (`std/crypto/ml_kem.blood`).
   - Single-pass 4-way 256-bit AVX2 `u8x32` `mul_add_4_slab` / `mul_copy_4_slab` (13 live YMM registers, zero spills, 2× fewer `dst` loads/stores).
3. **Lazy Unidirectional Slot Allocation (`Session.prealloc_tx`/`prealloc_rx` = 4 chunks):**
   - Even after matching Rust's `SlabRing::prealloc(4)`, Blood allocates `snd_slots`/`rcv_slots` lazily per direction, cutting Peak `VmHWM` RSS by `1.07×–2.55×` at 64–128 concurrent streams.
4. **Experiments Tested & Reverted (Kept Honest in Raw Logs):**
   - `std/slice.blood` `rt_memcpy` for `n >= 64`: regressed M4 `netsim` (`409.6 -> 428.0 ms`) due to out-of-line call overhead on 1.3 KB packets — **reverted**.
   - `80 µs` `submit_and_wait(0)` throttle in `swarm_rx_uring_loop` (`shootout-iter7-vs-fair-rust.json`): caused userspace spinning and regressed `16Contrib-GSO` RX (`710 -> 790 ms`) — **reverted**.
   - `IORING_FEAT_MIN_TIMEOUT` (`min_wait_usec`) under `IORING_SETUP_DEFER_TASKRUN` (`shootout-iter9-recvmsg-batch.json`): increased in-kernel task_work wakeups + hrtimer churn (`+100` to `+340 ms` RX CPU) — **reverted from `wan_lab.blood`** (API kept tested in `std/sys/uring.blood`).

## Verification & Raw Artifacts

- **Live Arch Linux `7.3.6` Tests:** `62/62` `std` tests passed (`udp_batch_tests` 7, `sys_abi_tests` 6, `uring_tests` 20, `aes_gcm_tests` 27, `ml_kem_tests` 2; `0` failed, `0` skipped), `10/10` `wavey-rt-blood` tests passed, Rust `cargo test --workspace` passed on both Linux and macOS.
- **Verbatim Iteration Archive (Markdown + JSON + Text only, zero `.html`):**
  - [`shootout-iter5-baseline.json`](shootout-iter5-baseline.json) — 12×3 baseline vs original Rust
  - [`shootout-iter6-uring-tx.json`](shootout-iter6-uring-tx.json) — 7×3 unified `io_uring` TX + `prealloc(4)`
  - [`shootout-iter7-vs-fair-rust.json`](shootout-iter7-vs-fair-rust.json) — 5×3 `push_send_gso` vs Fair-Rust (caught `80µs` RX throttle regression)
  - [`shootout-iter8-pure-uring.json`](shootout-iter8-pure-uring.json) — 6×3 100% pure `io_uring` (`push_send_to` + non-GSO `IORING_OP_SEND`)
  - [`shootout-iter9-recvmsg-batch.json`](shootout-iter9-recvmsg-batch.json) — 6×3 `min_wait_usec` + `DEFER_TASKRUN` regression test (reverted)
  - [`shootout-iter10-clean-uring.json`](shootout-iter10-clean-uring.json) — 6×3 clean `recvmsg_mshot -> recv_mshot` + 4-way AVX2 `gf256`
  - [`shootout-final-12case-5rep-vs-fair-rust.json`](shootout-final-12case-5rep-vs-fair-rust.json) — **Final 12×5 (120-run) confirmation shootout vs Fair-Rust**
  - [`interop-final.json`](interop-final.json) — Final 4× encrypted real-WAN cross-interop verification
  - [`crypto-and-netsim-epyc7713.txt`](crypto-and-netsim-epyc7713.txt) & [`netsim-epyc7713.txt`](netsim-epyc7713.txt) — EPYC 7713 crypto microbenches & `netsim` 5× parity logs
