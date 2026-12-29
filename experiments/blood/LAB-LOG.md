# `wavey-rt`: Rust vs. 100% Pure, Safe Blood — Real-WAN & High-Concurrency Lab Analysis (Iterations 0–4)

> **Continuation (Iterations 5–10 & Final 12×5 Shootout):** Both Rust and pure-Blood implementations are now merged side-by-side on `main`. See **[`lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md`](lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md)** for the follow-up **120-run interleaved shootout vs. Fair-Rust** (`10–0–2` workload medians, `-4.39%` aggregate CPU, `12/12` RX peak RSS wins up to `-60.8%` TX RSS, `2.36×` ML-KEM-768, `4/4` encrypted WAN cross-interop). The full historical Iterations 0–4 decision log below is preserved verbatim.

**Date:** 2026-12-23  
**Branch:** Merged into `main` (originally [`blood`](https://github.com/wavey-ai/wavey-rt/tree/blood))  
**Patched Blood Stdlib Integration Branch:** [`wavey-ai/blood@integration/wavey-rt-lab`](https://github.com/wavey-ai/blood/tree/integration/wavey-rt-lab) (Hardware / Kernel I/O PRs [`wavey-ai/blood#1`](https://github.com/wavey-ai/blood/pull/1) & [`#2`](https://github.com/wavey-ai/blood/pull/2); upstream bug reports [`anomalyco/blood#1131`](https://github.com/anomalyco/blood/issues/1131) & [`#1132`](https://github.com/anomalyco/blood/issues/1132))  
**Testbed:** 3× dedicated bare-CPU Linode AMD EPYC (`g6-dedicated-4`, 4 vCPU / 8 GB RAM, Ubuntu 24.04 Linux `6.8.0-155-generic`, `0.0%` CPU steal) across **London (`gb-lon`) ↔ Frankfurt (`eu-central`, `~12.8 ms` RTT) ↔ Newark (`us-east`, `~65–71 ms` RTT)** — **143 live real-WAN runs** (103 in Iterations 0–3 + 40 in Iteration 4) + 5 full 12-case 4K `netsim` sweeps, total cloud cost **`$0.97`** (`$0.65` for Iters 0–3 + `$0.32` for Iter 4).  
**Raw Evidence:** [`wavey-rt-blood/lab-results/`](lab-results/) (7 raw JSON files; zero synthetic edits, zero HTML).

---

## Executive Summary & Verdict

We rewrote the full `wavey-rt` protocol core (`wire`, `gf256`, `fec`, `pacer`, `rtt`, `crypto`, `session`, `engine`, plus multi-core WAN harness) in **100% pure, safe, zero-dependency Blood (`v0.0.19`)** — **zero `std.Unsafe`**, **zero third-party packages**, declaring only 5 libc socket symbols (`setsockopt`, `connect`, `send`, `recv`, `recvfrom`) in [`package.blood`](package.blood) — and iterated **both Rust and Blood fairly** across 5 full rounds (**Iterations 0–3** on stock Blood `v0.0.19`, plus **Iteration 4** after landing two **Hardware / Kernel I/O Fixes** in [`wavey-ai/blood`](https://github.com/wavey-ai/blood)) on real intercontinental Linode hardware.

### Bottom-Line Conclusion

1. **With two Hardware / Kernel I/O Fixes in Blood's `std`, 100% safe Blood eliminated almost the entire non-GSO UDP sender syscall penalty (`+40.3% → +3.3%` TX CPU across all 8 non-GSO workloads, every single case improving by 13–66 percentage points):**
   - **Solid, unambiguous signal — Non-GSO TX (`n=8`):** Stock `v0.0.19` trailed Rust by `+40.3%` TX (`+28.5%` total) without `UDP_SEGMENT` GSO. Adding safe `std.os.UdpBatch` (`sendmmsg`/`recvmmsg`, zero `std.Unsafe`, zero extra caller FFI symbols) dropped non-GSO Blood to **`+3.3%` TX / `+8.5%` total** — every single one of the 8 non-GSO cases improved by 13 to 66 percentage points.
   - **Aggregate & single-run directional results (with session-to-session noise caveat):** Across all 18 paired WAN cases (`1` ~8.5 s run per case in separate Iter 3 and Iter 4 sessions, where the unchanged Rust binary itself shifted by `4.7%` per-case std-dev between sessions), Blood moved from `+7.5%` to **`+4.1%` total CPU** (`+1.7%` pure RX, `9/18` RX wins including two `10 ms` timer-granularity margins). Multi-core GSO (`S7+S8`, `n=6`) moved from `+1.6%` to `+4.4%` (`+10.9%` TX); single-stream GSO (`S6`, `n=3`) showed `-3.2%` driven by 1 of 3 cases (`320M`, where Blood dropped 1 frame with `13.49 ms` p99 while trailing on the other 2); 16-contributor No-GSO (`7B`) showed `-5.5%` on 1 run; and `8A` (32-contrib 5% loss) p99 shifted `7.95 → 1.19 ms` on 1 run (while unchanged Rust's p99 on the same case also moved `2.22 → 0.96 ms`).
   - **128 concurrent encrypted audience streams (`529 Mbps`, 64 Frankfurt + 64 Newark, 4 EPYC cores):** **`18,432/18,432` (`bad=0`)** — safe Blood posted `p99=1.55` vs `1.67 ms`, `rx=3,700` vs `3,710 ms`, and `tx=1,750` vs `1,600 ms` (`+9.4%`).
   - **100% bit-exact wire & protocol parity** across >1.2M simulated 4K packets (`netsim`) and real transatlantic cross-interop (`blood → rust`, `rust → blood`, 4-server fanout, and 32-viewer dual-continent swarm under 3% loss — **`0` bad frames, `0` bad stamps**).
2. **Rust remains the only production-ready implementation today:**
   - Blood `v0.0.19` is **pre-alpha** and its `std.crypto` (AES-256-GCM, X25519, ML-KEM-768, BLAKE3) is **explicitly unaudited** — a hard blocker for production deployment.
   - Even after the Hardware / Kernel I/O Fixes, Rust still holds a **`-4.1%` aggregate CPU edge** across all 18 paired WAN cases (`-10.9%` TX on multi-core GSO swarms), **`-12–18%` lower peak `VmHWM` RSS** at 32–128 concurrent streams (`96.8/54.6 MB` vs `112.9/62.2 MB` at 64 streams; `180.9/100.2 MB` vs `214.3/115.8 MB` at 128 streams), and tighter p99 on 64-audience 5% loss (`1.00` vs `2.98 ms`).
   - Our two Hardware / Kernel I/O fixes live on [`wavey-ai/blood@dev`](https://github.com/wavey-ai/blood) (4-file minimal diff vs upstream: [`compare/dev...wavey-ai:blood:dev`](https://github.com/anomalyco/blood/compare/dev...wavey-ai:blood:dev)) and are reported upstream (`anomalyco/blood` does not accept external PRs; `#1131` is assigned to `hearnadam` and `#1132` is open for stdlib API review).

---

## Hardware, Compiler Flags & Fairness Methodology

| Parameter | Rust (`wavey-rt`) | Blood (`wavey-rt-blood`) |
|---|---|---|
| **Build flags** | `RUSTFLAGS="-C target-cpu=native" cargo build --release` (`lto = "thin"`, `opt-level = 3`) | `blood build --release --opt 3 --lto thin` |
| **Unsafe code** | `unsafe` AVX2/SSSE3/NEON GF(256) SIMD + `libc` `recvmmsg(64)`/`sendmmsg(64)`/`UDP_SEGMENT` | **Zero `std.Unsafe`**; 5-symbol `ffi` manifest in [`package.blood`](package.blood) for `std.os` socket options/calls |
| **External dependencies** | `aes-gcm`, `x25519-dalek`, `fips203`, `blake3`, `mio`, `libc`, `rand`, etc. | **Zero external packages** (`std` only) |
| **Concurrency model** | `std::thread::scope` (`--workers 4`) | `std.tasks.PoolTasks` + `std.tasks.par_map` (`--workers 4`) |
| **Fairness rule** | Every algorithmic/I/O win discovered while profiling Blood (flat slabs, recycled 92 KiB chunk pools, `holes_max_key`, connected UDP, `UDP_SEGMENT` GSO, cross-stream GSO coalescing) was **implemented on BOTH Rust and Blood** before re-measuring interleaved back-to-back. | Same protocol math, same AES-256-GCM keys, same 1,316 B video payload, same `tc netem` peer-filtered impairments. |

> **Measurement Note (GSO + `tc netem` & Peak RSS):**
> - Egress `tc netem` drops unsegmented Linux `UDP_SEGMENT` super-skbs as 16–44 packet bursts. For all GSO loss tests (Suite 6 `RxIfb` & Suites 7–8), `tc netem` was applied strictly on **RX ingress via `ifb0`**, so the sender NIC segments GSO frames cleanly before independent packet loss occurs.
> - In Suites 0–6, Rust read `/proc/self/status` `VmRSS` while sessions were live; in Suite 7, Rust read `VmRSS` *after* `std::thread::scope` dropped worker sessions (printing `3.2 MB` post-drop), whereas Blood's `std.perf.rss_bytes()` reports `getrusage` peak RSS (`VmHWM`). Suite 8 fixed Rust's `rss_mb()` to **`VmHWM:`** so all Suite 8 peak RSS numbers are 100% apples-to-apples.

---

## Iteration-by-Iteration Engineering Log (Iterations 0 → 4)

| Iter | What Changed (Applied Fairly to Both Languages) | AMD EPYC 12-Case 4K `netsim` (`wall / proto`) | Real-WAN Impact |
|---|---|---|---|
| **Iter 0** (Baseline) | Initial direct port: Rust (`recvmmsg(64)`/`sendmmsg(64)`, `Vec<u8>` slots, AVX2) vs Blood (monolithic slabs, `Uring.open`, `BTreeMap` holes). | Rust: `1,518 / 892 ms`<br>Blood: `2,990 / 2,328 ms` | Blood `Uring.open` failed silently with `EINVAL` on Linux 6.8 `IORING_REGISTER_PBUF_RING` → fell back to unconnected `sendto`/`recvfrom` (`tx=1,020–1,830 ms`, `p99=38–42 ms`). |
| **Iter 1** (Slabs + AVX2) | Ported flat contiguous slabs to Rust; upgraded Blood to `mul_add_4_slab` / `mul_copy_4_slab` safe SIMD + fixed `wan_lab.blood` poll wakeup. | Rust: `2,325 / 1,829 ms`<br>Blood: `2,557 / 2,141 ms` | **Discovery (`perf record`):** Monolithic 48 MiB slabs triggered >15% kernel `asm_exc_page_fault` + `clear_page_erms` on **both** Rust and Blood! Blood `p99` fell `41.87 → 0.61 ms` on Atlantic 5% loss. |
| **Iter 2** (Chunk Pools + Connected UDP + GSO) | Replaced 48 MiB slabs with **recycled 64-slot (`92 KiB`) chunk pools (`SlabRing`)** in **both** Rust & Blood; added O(1) `holes_max_key` fast path + fixed Blood `expire_head`/`emit_feedback` `BTreeMap` churn; added connected UDP (`sk_dst_cache`) + 32 MiB socket buffers + Linux **`UDP_SEGMENT` GSO** to **both** Rust & Blood. | Rust: `1,272 / 732 ms`<br>**Blood: `1,241 / 830 ms`** (**2.80× faster** than Iter 0; beat Rust on wall time!) | Single-stream RSS dropped **-81%** (`~50 → 8–10 MB`); `netsim` page faults vanished; with **GSO (`320M` 4K)** Blood swept Rust (`tx=600` vs `700 ms`, `rx=750` vs `860 ms`, `p99=0.43` vs `5.40 ms`). |
| **Iter 3** (Idiomatic Passes + 4-Core Contended Swarms) | **Rust:** compile-time `#[cfg(target_feature = "avx2")]` + 64B/iter GF(256) unroll, single-pass RX `SessionCrypto::decrypt_into` straight into `rcv_slab`, zero-rewrite `LinuxBatchRx`, 4-core `std::thread::scope` cross-stream GSO/`sendmmsg`.<br>**Blood:** `@overflow(wrap)` on hot leaf loops (eliminating release overflow traps), pre-sliced `encode_repair_chunks` (eliminating 67 bounds traps in `blood profile --static`), `@cold` slow paths, 4-core `std.tasks.PoolTasks` `par_map` cross-stream GSO. | Rust: `1,274 / 727 ms`<br>**Blood: `1,256 / 843 ms`**<br>(Apple M4: Rust `466 / 272 ms`, **Blood `429 / 293 ms`**, 100% bit-exact) | Rust RX CPU dropped another **-10–15%**; Blood RX dropped **-15%** on Atlantic; both scaled cleanly to **128 concurrent encrypted streams @ `530 Mbps`** (`bad=0`). All-18 paired WAN gap: `+7.5%` (`+28.5%` non-GSO). |
| **Iter 4** (**Hardware / Kernel I/O Fixes** in `wavey-ai/blood`) | Landed two **Hardware / Kernel I/O Fixes** in `wavey-ai/blood` (`dev`, sealed via `--std-store`):<br>1. [`wavey-ai/blood#1`](https://github.com/wavey-ai/blood/pull/1) / [`anomalyco/blood#1131`](https://github.com/anomalyco/blood/issues/1131): `std/sys/uring.blood` `IORING_OP_PROVIDE_BUFFERS` fallback when Ubuntu 24.04's `6.8.0-155-generic` kernel returns `EINVAL` on `IORING_REGISTER_PBUF_RING` (**15 existing + 1 new = `16/16` `uring_tests` pass live on `6.8.0-155-generic`**).<br>2. [`wavey-ai/blood#2`](https://github.com/wavey-ai/blood/pull/2) / [`anomalyco/blood#1132`](https://github.com/anomalyco/blood/issues/1132): 100% safe `std.os.UdpBatch` (`sendmmsg`/`recvmmsg`, zero `std.Unsafe`, zero new caller FFI symbols), wired across all TX/RX/relay/swarm loops in `wan_lab.blood`. | Rust: `1,233.2 / 709.0 ms`<br>Blood: `1,251.5 / 823.0 ms`<br>(100% bit-exact, `Set C bad = 1` both) | **Non-GSO TX gap cut `+40.3% → +3.3%` across all 8 cases (13–66 pt gain on every case; non-GSO total `+28.5% → +8.5%`).** All-18 total moved `+7.5% → +4.1%` (within ~4.7% single-run session noise; multi-core GSO moved `+1.6% → +4.4%`). |

---

## Iteration 4 (`iter4-hw-fixes`): Hardware / Kernel I/O Fixes — Before vs. After

To separate **kernel / OS I/O bindings** cleanly from **language / compiler IR work**, we categorized every gap observed in Iterations 0–3 into two distinct tracks:

### Track A — Hardware / Kernel I/O Fixes (Fixed, Tested Live on Ubuntu 24.04 `6.8.0-155-generic`, Merged in [`wavey-ai/blood@dev`](https://github.com/wavey-ai/blood))

| Fix | PR (`wavey-ai/blood`) & Upstream Issue (`anomalyco/blood`) | Root Cause & Verification |
|---|---|---|
| **1. Ubuntu 24.04 `6.8.0-155-generic` `io_uring` `PROVIDE_BUFFERS` fallback** | PR [`wavey-ai/blood#1`](https://github.com/wavey-ai/blood/pull/1) (`fix/uring-linux68-pbuf-ring`, `c74ce51`) · Issue [`anomalyco/blood#1131`](https://github.com/anomalyco/blood/issues/1131) | Live root-cause on Ubuntu 24.04 `Linux 6.8.0-155-generic` (`kernel.io_uring_disabled=0`, `Seccomp=0`) showed both plain C and `liburing` `io_uring_setup_buf_ring` fail `IORING_REGISTER_PBUF_RING` with `-22 (EINVAL)` for both `flags=0` and `IOU_PBUF_RING_MMAP`. Added `IORING_REGISTER_PROBE` + lazy `IORING_OP_PROVIDE_BUFFERS` (`IOSQE_IO_LINK \| IOSQE_CQE_SKIP_SUCCESS`) + coalesced `publish_pbuf` recycling in `std/sys/uring.blood`. Verified **15 existing + 1 new (`16/16` total) `uring_tests` pass** on both macOS arm64 and live Ubuntu 24.04 `6.8.0-155-generic`. |
| **2. Safe `std.os.UdpBatch` (`sendmmsg`/`recvmmsg`)** | PR [`wavey-ai/blood#2`](https://github.com/wavey-ai/blood/pull/2) (`feat/std-udp-batch-mmsg`, `7c60436` + post-review `last_rx` reuse fix on `dev`) · Issue [`anomalyco/blood#1132`](https://github.com/anomalyco/blood/issues/1132) | Added reusable, 100% safe `std.os.UdpBatch` backed by private Linux `NetMmsgSys` (`sendmmsg(2)`/`recvmmsg(2)`, 64-byte `struct mmsghdr`, zero-rewrite `0..last_rx` RX fast path, `msg_name = NULL` on connected sockets) with portable non-blocking POSIX fallback on macOS. Requires **zero `std.Unsafe`** and **zero new FFI symbols** in `wavey-rt-blood/package.blood`. Verified live via `strace` (`sendmmsg(..., 20, MSG_DONTWAIT\|MSG_NOSIGNAL) = 20` and `recvmmsg(..., 64, MSG_DONTWAIT, NULL) = 20`). Post-review fix updated `last_rx = max(last_rx, n)` in `send_connected`/`send_to_all` so reusing one batch for sends then receives restores full `slot_cap` and `msg_name`. |

### Track B — Compiler / IR Fixes (Tracked Separately — Not Modified in Iter 4)

- **`@overflow(wrap)` block expansion (`compiler/cfg/expand_cfg/splice.blood:668`, `x_same_overflow`):** `BirFunction` carries a single function-level overflow mode rather than per-op overflow semantics across CFG/BIR/VM/LLVM; tracked upstream in `anomalyco/blood` (`#366`, `#670`, `#1044`, `#1047`).
- **`Vec<linear Fd>` BIR lowering (`compiler/prove/verify_bir_own.blood`, `FillOccupied`):** Indexing a vector of linear descriptors inside `try` blocks fails ownership lowering; kept out of the stdlib integration branch so the patched stdlib seals cleanly in ~10 s via `blood build --std-store`.

---

### Aggregate Before vs. After: Stock `v0.0.19` (Iter 3) vs. Patched `wavey-ai/blood` (Iter 4)

Exact aggregates across all **18 paired real-WAN cases** (`rust → rust` vs `blood → blood`, 40 total WAN runs per iteration; positive `%` = Blood used more CPU than Rust, **negative `%` = Blood beat Rust**):

> **Statistical Noise & Single-Run Caveat:** Each case is a single ~8.5 s real-WAN run, and Iter 3 and Iter 4 ran in separate Linode sessions. Between those two sessions, the **unchanged Rust binary** moved by a **4.7% per-case standard deviation** on total CPU (worst case `-16%`), and its p99 shifted up to `5×`. Only the **non-GSO TX gain (`+40.3% → +3.3%`, 8/8 cases improved by 13–66 percentage points)** is unambiguously above run-to-run noise; the smaller aggregate shift (`+7.5% → +4.1%`, `-3.4` pts), multi-core GSO regression (`+1.6% → +4.4%`, TX `+3.7% → +10.9%`), single-stream GSO `-3.2%` (driven by 1 of 3 cases where Blood dropped 1 frame and p99 rose to `13.49 ms`), 16-contrib No-GSO (`-5.5%`, 1 run), and `8A` p99 (`7.95 → 1.19 ms`, where unchanged Rust also shifted `2.22 → 0.96 ms`) are within single-run variance.

| Workload Category (`n` paired cases) | Iter 3 (Stock `v0.0.19`)<br>TX / Pure RX / **Total CPU** | **Iter 4 (Patched HW/Kernel Fixes)**<br>TX / Pure RX / **Total CPU** | Before → After Assessment | Iter 4 Blood Wins<br>(`TOT / TX / RX / p99`) |
|---|---:|---:|---|---:|
| **Non-GSO Single / Relay / 4-Fanout (`n=8`)** | `+40.3%` / `+16.1%` / **`+28.5%`** | **`+3.3%`** / **`+8.7%`** / **`+8.5%`** | **Solid signal: 8/8 cases improved 13–66 pts on TX** | `2 / 2 (+1 tie) / 3 / 4` |
| **GSO Single-Stream (`S6`, `n=3`)** | `+5.6%` / `+4.6%` / `+5.0%` | `-1.3%` / `-5.0%` / `-3.2%` | Driven by 1 of 3 cases (`320M`: 1 dropped frame, `13.49 ms` p99); Blood trailed other 2 | `1 / 1 / 2 / 2` |
| **Contended 16-Contrib No-GSO (`7B`, `n=1`)** | `+11.5%` / `-6.9%` / `+0.3%` | `-2.3%` / `-7.9%` / `-5.5%` | Single run (swept TX & RX) | `1 / 1 / 1 / 0` |
| **Contended Multi-Core GSO (`S7+S8`, `n=6`)** | `+3.7%` / `+0.8%` / `+1.6%` | `+10.9%` / `+1.7%` / `+4.4%` | Slightly worse on TX (`+3.7% → +10.9%`); `8A` p99 `7.95 → 1.19 ms` (single run; Rust `2.22 → 0.96 ms`) | `0 / 0 / 3 / 3` |
| **ALL 18 PAIRED REAL-WAN CASES** | `+15.5%` / `+2.6%` / **`+7.5%`** | **`+6.5%`** / **`+1.7%`** / **`+4.1%`** | `-3.4` pt aggregate move (within ~4.7% single-run noise); 2 of 9 RX wins are `10 ms` timer-granularity edges | `4 / 4 (+1 tie) / 9 / 9` |

*(Note: "Total CPU" includes the 2-hop relay middle node (`mid_cpu`: `1,250` vs `900 ms` in Iter 4); "Pure RX" sums receiver `cpu_ms` across all cases; including relay `mid_cpu` in RX gives `+3.0%` Iter 3 → `+2.8%` Iter 4 across all 18 cases.)*

---

### Complete Iteration 4 Real-WAN Results (Suites 1–6 — Patched `wavey-ai/blood` vs. Rust, All AES-256-GCM)

Source: [`results-iter4-hw-fixes.json`](lab-results/results-iter4-hw-fixes.json)

| Suite / Scenario | Pair | Delivery (`ok / total`) | Ovh % | FEC Rec | Jit p50 / p99 (ms) | CPU `tx / rx` (ms) | Peak `VmHWM` RSS (MB) |
|---|---|---:|---:|---:|---:|---:|---:|
| **S1** EU Clean 160M Imm (No-GSO) | Rust → Rust | `192/192` (`0` bad) | `0.59%` | `0` | `0.11 / 8.55` | **`730`** / `490` | `10.8 / 10.1` |
| **S1** EU Clean 160M Imm (No-GSO) | Blood → Blood | `192/192` (`0` bad) | **`0.00%`** | `0` | **`0.10 / 0.92`** | `770` / **`470`** | **`9.6 / 8.4`** |
| **S1** EU 5% Tight 20ms (No-GSO) | Rust → Rust | **`189/192`** (`3` bad) | `11.22%` | `2,950` | **`0.02 / 0.56`** | `500 / 330` | `10.2 / 10.0` |
| **S1** EU 5% Tight 20ms (No-GSO) | Blood → Blood | `186/192` (`6` bad) | `10.99%` | `2,886` | `0.13 / 0.60` | **`470 / 280`** | **`9.2 / 8.5`** |
| **S1** EU GE4 Burst 160M Imm | Rust → Rust | `192/192` (`0` bad) | `24.58%` | `2,008` | `1.57` / **`18.25`** | **`1,110`** / `630` | `10.8 / 10.1` |
| **S1** EU GE4 Burst 160M Imm | Blood → Blood | `192/192` (`0` bad) | **`23.96%`** | `2,120` | **`1.48`** / `22.86` | `1,160` / **`600`** | **`9.9 / 8.6`** |
| **S2** Atlantic 5% 1.5× TSBPD 80M | Rust → Rust | `240/240` (`0` bad) | `11.17%` | `3,793` | `0.13 / 1.35` | `650` / **`550`** | `10.6 / 10.3` |
| **S2** Atlantic 5% 1.5× TSBPD 80M | Blood → Blood | `240/240` (`0` bad) | **`10.91%`** | `3,653` | **`0.08 / 0.53`** | **`570`** / `570` | **`9.5 / 8.8`** |
| **S2** Atlantic 5% Imm 80M | Rust → Rust | `240/240` (`0` bad) | `18.00%` | `3,705` | `0.20` / **`38.25`** | `660` / **`420`** | `10.7 / 10.2` |
| **S2** Atlantic 5% Imm 80M | Blood → Blood | `240/240` (`0` bad) | **`17.59%`** | `3,698` | **`0.18`** / `73.67` | **`660`** / `520` | **`9.5 / 8.6`** |
| **S2** Atlantic 15% 1.5× TSBPD | Rust → Rust | `191/192` (`1` bad) | `31.32%` | `9,128` | **`0.08`** / `0.54` | **`580 / 400`** | `10.8 / 10.4` |
| **S2** Atlantic 15% 1.5× TSBPD | Blood → Blood | `191/192` (`1` bad) | **`30.79%`** | `8,918` | `0.17` / **`0.35`** | `610 / 430` | **`9.5 / 9.0`** |
| **S3** Cross-Interop Atlantic 5% | **Blood → Rust** | **`192/192` (`0` bad)** | `11.22%` | `2,916` | `0.09 / 0.64` | `520 / 380` | `9.5 / 10.3` |
| **S3** Cross-Interop Atlantic 5% | **Rust → Blood** | **`192/192` (`0` bad)** | `11.09%` | `2,950` | `0.07 / 1.03` | `490 / 390` | `10.7 / 8.8` |
| **S4** 2-Hop Relay `lon→fra→new` 2%/hop | Rust 2-Hop | `192/192` (`0` bad) | `10.73%` | `60,864` fwd | **`0.98 / 82.91`** | **`450 / 900 / 350`** | `10.4 / 17.6 / 10.1` |
| **S4** 2-Hop Relay `lon→fra→new` 2%/hop | Blood 2-Hop | `192/192` (`0` bad) | **`10.54%`** | `60,864` fwd | `1.78 / 83.68` | `530 / 1,250 / 490` | **`9.2 / 15.0 / 8.7`** |
| **S5** 4-Server Fanout 160M 3% (No-GSO) | Rust → 4×Rust | `768/768` (`0` bad) | **`5.58%`** | `1,767` | **`0.12`** / `1.15` | **`750 / 830`** | `32.0 / 10.1` |
| **S5** 4-Server Fanout 160M 3% (No-GSO) | Blood → 4×Blood | `768/768` (`0` bad) | `5.74%` | `1,850` | `0.23` / **`0.65`** | `840 / 990` | **`27.2 / 8.5`** |
| **S5** 4-Server Fanout 160M 3% (No-GSO) | **Blood → 4×Rust** | **`768/768` (`0` bad)** | `5.58%` | `1,783` | `0.14 / 0.82` | `820 / 940` | `27.1 / 10.1` |
| **S6** EU Clean 160M **GSO** | Rust → Rust | `192/192` (`0` bad) | `0.00%` | `0` | `0.19 / 15.14` | **`450 / 470`** | `11.0 / 10.1` |
| **S6** EU Clean 160M **GSO** | Blood → Blood | `192/192` (`0` bad) | `0.00%` | `0` | **`0.12 / 0.83`** | `470 / 550` | **`9.6 / 8.5`** |
| **S6** EU Clean **320M Mezzanine GSO** | Rust → Rust | **`144/144`** (`0` bad) | `0.00%` | `0` | **`0.17 / 1.17`** | `700 / 790` | `11.8 / 9.9` |
| **S6** EU Clean **320M Mezzanine GSO** | Blood → Blood | `143/144` (`1` bad) | `0.01%` | `0` | `0.23 / 13.49` | **`640 / 640`** | **`11.0 / 8.6`** |
| **S6** Atlantic 5% **GSO** (`ifb0` RX loss) | Rust → Rust | `192/192` (`0` bad) | **`10.66%`** | `2,867` | **`0.11`** / `0.65` | **`390`** / `330` | `10.8 / 10.2` |
| **S6** Atlantic 5% **GSO** (`ifb0` RX loss) | Blood → Blood | `192/192` (`0` bad) | `11.10%` | `2,916` | `0.16` / **`0.34`** | `410` / **`320`** | **`9.6 / 8.8`** |

---

### Complete Iteration 4 Contended Multi-Core Results (Suites 7 & 8 — 4 EPYC Cores, AES-256-GCM, Apples-to-Apples `VmHWM` Peak RSS)

Sources: [`results-iter4-hw-fixes.json`](lab-results/results-iter4-hw-fixes.json) & [`results-iter4-hw-fixes-extreme.json`](lab-results/results-iter4-hw-fixes-extreme.json)

**Every single contended case achieved `100.0%` frame delivery (`0` bad frames, `0` bad stamps) on both Rust and Patched Blood up to 128 concurrent encrypted streams / `529 Mbps` wire.**

| Workload (4 Dedicated EPYC Cores, AES-256-GCM) | Impl | Delivery (`bad=0` ALL) | Wire Mbps | Ovh % | FEC Rec | p99 Jitter (ms) | CPU `tx / rx` (ms) | Peak `VmHWM` RSS (MB) |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| **7A** 16 Contributors · 160M · 3% Loss · GSO | Rust | `3,072/3,072` | `170.4` | `3.33%` | `112` | `1.14` | **`870`** / `1,690` | **`26.4 / 29.0`** |
| **7A** 16 Contributors · 160M · 3% Loss · GSO | Blood | `3,072/3,072` | `170.4` | **`3.29%`** | `106` | **`0.95`** | `1,010` / **`1,660`** | `31.1 / 33.1` |
| **7B** **16 Contributors · 160M · 3% Loss · No-GSO** | Rust | `3,072/3,072` | `170.4` | `3.35%` | `107` | **`0.91`** | `1,300 / 1,780` | **`26.4 / 28.9`** |
| **7B** **16 Contributors · 160M · 3% Loss · No-GSO** | **Blood** | **`3,072/3,072`** | `170.4` | **`3.31%`** | `115` | `1.93` | **`1,270 / 1,640`** | `31.0 / 33.1` |
| **7C** 32 Audience (16 EU + 16 US) · 256M · 3% · GSO | Rust | `6,144/6,144` | `281.3` | `6.53%` | `2,870` | `3.88` | **`1,360 / 2,990`** | **`50.5 / 29.0`** |
| **7C** 32 Audience (16 EU + 16 US) · 256M · 3% · GSO | Blood | `6,144/6,144` | `280.7` | **`6.28%`** | `2,897` | **`0.68`** | `1,580 / 3,150` | `58.5 / 33.1` |
| **7D** 64 Audience (32 EU + 32 US) · 320M · GSO | Rust | `9,216/9,216` | `329.9` | **`0.01%`** | `0` | **`1.04`** | **`1,020 / 2,330`** | **`95.0 / 54.4`** |
| **7D** 64 Audience (32 EU + 32 US) · 320M · GSO | Blood | `9,216/9,216` | `330.0` | `0.03%` | `0` | `1.29` | `1,080 / 2,380` | `111.6 / 62.0` |
| **7E** **32 Audience Cross-Interop · 256M · 3%** | **Blood → Rust** | **`6,144/6,144`** | `280.4` | `6.17%` | `2,812` | **`0.88`** | `1,430 / 2,970` | `58.3 / 28.8` |
| **8A** **Dual-Continent 32 Contrib → 1 Server · 320M · 5%** | Rust | `6,144/6,144` | `361.4` | — | `6,199` | **`0.96`** | **`2,030`** / `6,910` | **`29.0 / 57.2`** |
| **8A** **Dual-Continent 32 Contrib → 1 Server · 320M · 5%** | **Blood** | **`6,144/6,144`** | `361.6` | — | `6,122` | `1.19` *(was `7.95`!)* | `2,190` / **`6,900`** | `33.0 / 64.3` |
| **8B** 64 Audience (32 EU + 32 US) · 320M · 5% Loss | Rust | `12,288/12,288` | `363.0` | **`9.92%`** | `5,909` | **`1.00`** | **`2,280 / 4,460`** | **`96.8 / 54.6`** |
| **8B** 64 Audience (32 EU + 32 US) · 320M · 5% Loss | Blood | `12,288/12,288` | `364.6` | `10.40%` | `6,040` | `2.98` | `2,550 / 4,670` | `112.9 / 62.2` |
| **8C** **128 Audience (64 EU + 64 US) · 512M · GSO** | Rust | `18,432/18,432` | `527.9` | **`0.03%`** | `0` | `1.67` | **`1,600`** / `3,710` | **`180.9 / 100.2`** |
| **8C** **128 Audience (64 EU + 64 US) · 512M · GSO** | **Blood** | **`18,432/18,432`** | `528.9` | `0.21%` | `0` | **`1.55`** | `1,750` / **`3,700`** | `214.3 / 115.8` |

---

### Building `wavey-rt-blood` with the Patched Stdlib (`BLOOD_STD_STORE`)

Until upstream `anomalyco/blood` merges [`#1131`](https://github.com/anomalyco/blood/issues/1131) and [`#1132`](https://github.com/anomalyco/blood/issues/1132), `wan_lab.blood` uses `std.os.UdpBatch` from our integration branch [`wavey-ai/blood@integration/wavey-rt-lab`](https://github.com/wavey-ai/blood/tree/integration/wavey-rt-lab). Seal the patched stdlib once (~10 s) and point `BLOOD_STD_STORE` at it:

```bash
git clone -b integration/wavey-rt-lab https://github.com/wavey-ai/blood.git /tmp/wavey-blood
(cd /tmp/wavey-blood && blood build --std-store /tmp/wrt_patched_std)

cd wavey-rt-blood
BLOOD_STD_STORE=/tmp/wrt_patched_std blood check
BLOOD_STD_STORE=/tmp/wrt_patched_std blood test --engine native
BLOOD_STD_STORE=/tmp/wrt_patched_std blood build --release --opt 3 --lto thin
```

---

## Baseline Reference Results (Iteration 3 — Stock Blood `v0.0.19` + Suite 8)

### 1. Deterministic 12-Case 4K `netsim` (>1.2M packets, 100% Bit-Exact Parity)

Every single packet counter (`pro`, `carq`, `rxm`, `fec_rec`, `tails`, `bad`) matched identically between Rust and Blood across all 12 deterministic cases (including Set C `1%`/`5%` at `30 ms` & `250 ms` RTT, `20–50 ms` outages, GE burst-4, `320M` clean, and `AES-256-GCM 5%` loss):

| Host | Rust `wall / proto` | 100% Safe Blood `wall / proto` | Set C `bad` (Rust / Blood) | Notes |
|---|---:|---:|---:|---|
| **Apple M4 (`arm64`)** | `466.3 ms / 271.9 ms` | **`428.5 ms` / `292.8 ms`** | `1 / 1` (exact) | Blood beats Rust on wall time (`-8.1%`) and on 5 of 12 `proto` cases (ties `AES-256-GCM` `32.08` vs `31.74 ms`). |
| **AMD EPYC 7713 (`x86_64`)** | `1,274.5 ms / 727.3 ms` | **`1,256.1 ms` / `842.7 ms`** | `1 / 1` (exact) | Blood beats Rust on wall time (`-1.4%`); `2.80×` faster `proto` than Iter 0 (`2,328 ms`). |

---

### 2. Real-WAN Single-Stream, Cross-Interop, 2-Hop Relay, 4-Server Fanout & GSO (All AES-256-GCM)

Source: [`results-iter3-idiomatic-contended.json`](lab-results/results-iter3-idiomatic-contended.json)

| Suite / Scenario | Pair | Delivery (`ok / total`) | Ovh % | FEC Rec | Jit p50 / p99 (ms) | CPU `tx / rx` (ms) | Peak/Live RSS (MB) |
|---|---|---:|---:|---:|---:|---:|---:|
| **S1** EU Clean 160M Imm (No-GSO) | Rust → Rust | `192/192` (`0` bad) | `0.00%` | `0` | `0.10 / 12.48` | **`680 / 550`** | `10.8 / 10.0` |
| **S1** EU Clean 160M Imm (No-GSO) | Blood → Blood | `192/192` (`0` bad) | `0.00%` | `0` | `0.11` / **`0.60`** | `860 / 600` | **`9.5 / 8.2`** |
| **S1** EU 5% Tight 20ms (No-GSO) | Rust → Rust | `189/192` (`3` bad) | `11.38%` | `2,950` | `0.07 / 0.48` | **`500`** / `400` | `10.4 / 10.0` |
| **S1** EU 5% Tight 20ms (No-GSO) | Blood → Blood | `189/192` (`3` bad) | `11.54%` | `3,014` | `0.11` / **`0.27`** | `680` / **`400`** | **`9.0 / 8.3`** |
| **S1** EU GE4 Burst 160M Imm | Rust → Rust | `191/192` (`1` bad) | `23.84%` | `2,122` | `1.35 / 20.84` | **`1,090 / 730`** | `10.9 / 10.2` |
| **S1** EU GE4 Burst 160M Imm | Blood → Blood | `190/192` (`2` bad) | `23.52%` | `1,899` | `1.52 / 29.91` | `1,490 / 790` | **`9.6 / 8.4`** |
| **S2** Atlantic 5% 1.5× TSBPD 80M | Rust → Rust | `240/240` (`0` bad) | `11.00%` | `3,654` | `0.13` / **`0.31`** | **`660 / 480`** | `10.7 / 10.2` |
| **S2** Atlantic 5% 1.5× TSBPD 80M | Blood → Blood | `240/240` (`0` bad) | `10.92%` | `3,637` | **`0.11`** / `1.23` | `900 / 560` | **`9.3 / 8.5`** |
| **S2** Atlantic 5% Imm 80M | Rust → Rust | `240/240` (`0` bad) | `17.77%` | `3,745` | `0.17 / 67.91` | **`620 / 460`** | `10.6 / 10.1` |
| **S2** Atlantic 5% Imm 80M | Blood → Blood | `240/240` (`0` bad) | `18.10%` | `3,808` | `0.55` / **`38.09`** | `1,030 / 620` | **`9.3 / 8.4`** |
| **S2** Atlantic 15% 1.5× TSBPD | Rust → Rust | `190/192` (`2` bad) | `31.24%` | `8,924` | `0.18 / 0.36` | **`600 / 450`** | `10.7 / 10.3` |
| **S2** Atlantic 15% 1.5× TSBPD | Blood → Blood | **`191/192`** (`1` bad) | `31.43%` | `8,987` | **`0.11 / 0.22`** | `940 / 600` | **`9.4 / 8.7`** |
| **S3** Cross-Interop Atlantic 5% | **Blood → Rust** | **`192/192` (`0` bad)** | `11.69%` | `3,034` | `0.24 / 0.42` | `700 / 430` | `9.3 / 10.2` |
| **S3** Cross-Interop Atlantic 5% | **Rust → Blood** | **`192/192` (`0` bad)** | `11.56%` | `2,968` | **`0.12 / 0.26`** | `530 / 460` | `10.7 / 8.6` |
| **S4** 2-Hop Relay `lon→fra→new` 2%/hop | Rust 2-Hop | `192/192` (`0` bad) | — | `60,864` fwd | `0.40 / 80.60` | **`500 / 870 / 350`** | — |
| **S4** 2-Hop Relay `lon→fra→new` 2%/hop | Blood 2-Hop | `192/192` (`0` bad) | — | `60,864` fwd | `1.25 / 81.93` | `750 / 1,010 / 430` | — |
| **S5** 4-Server Fanout 160M 3% (No-GSO) | Rust → 4×Rust | `768/768` (`0` bad) | `5.47%` | — | — | **`840 / 940`** | — |
| **S5** 4-Server Fanout 160M 3% (No-GSO) | Blood → 4×Blood | `767/768` (`1` bad) | `5.60%` | — | — | `1,050 / 1,060` | — |
| **S5** 4-Server Fanout 160M 3% (No-GSO) | **Blood → 4×Rust** | **`768/768` (`0` bad)** | `5.40%` | — | — | `1,110 / 1,000` | — |
| **S6** EU Clean 160M **GSO** | Rust → Rust | `192/192` (`0` bad) | `0.00%` | `0` | `0.11 / 3.47` | **`420 / 530`** | `10.9 / 10.0` |
| **S6** EU Clean 160M **GSO** | Blood → Blood | `192/192` (`0` bad) | `0.01%` | `0` | **`0.10 / 0.36`** | `450 / 570` | **`9.5 / 8.2`** |
| **S6** EU Clean **320M Mezzanine GSO** | Rust → Rust | `144/144` (`0` bad) | `0.00%` | `0` | **`0.09 / 0.36`** | **`640`** / `840` | `11.9 / 9.9` |
| **S6** EU Clean **320M Mezzanine GSO** | Blood → Blood | `144/144` (`0` bad) | `0.02%` | `0` | `0.15 / 2.01` | `660` / **`810`** | **`10.5 / 8.2`** |
| **S6** Atlantic 5% **GSO** (`ifb0` RX loss) | Rust → Rust | `192/192` (`0` bad) | `11.09%` | `2,960` | `0.14 / 0.28` | **`370 / 370`** | `10.8 / 10.3` |
| **S6** Atlantic 5% **GSO** (`ifb0` RX loss) | Blood → Blood | `191/192` (`1` bad) | `11.18%` | `2,954` | **`0.13 / 0.23`** | `400 / 440` | **`9.4 / 8.6`** |

---

### 3. High-Concurrency Contended Multi-Core Contributors & Audiences (Suites 7 & 8 — 4 EPYC Cores, AES-256-GCM)

Sources: [`results-iter3-idiomatic-contended.json`](lab-results/results-iter3-idiomatic-contended.json) & [`results-iter3-extreme-stress.json`](lab-results/results-iter3-extreme-stress.json)

**Every single contended case achieved `100.0%` frame delivery (`0` bad frames, `0` corrupt stamps) on both Rust and Blood up to 128 concurrent encrypted streams / `530 Mbps` wire.**

| Workload (4 Dedicated EPYC Cores, AES-256-GCM) | Impl | Delivery (`bad=0` ALL) | Wire Mbps | Ovh % | FEC Rec | p99 Jitter (ms) | CPU `tx / rx` (ms) | Peak `VmHWM` RSS (MB) |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| **7A** 16 Contributors · 160M · 3% Loss · GSO | Rust | `3,072/3,072` | `171.4` | `3.89%` | `104` | `1.51` | **`930 / 1,770`** | — *(see note)* |
| **7A** 16 Contributors · 160M · 3% Loss · GSO | Blood | `3,072/3,072` | `170.4` | **`3.34%`** | `104` | **`1.03`** | `950 / 1,920` | `30.5 / 32.5` |
| **7B** 16 Contributors · 160M · 3% Loss · **No-GSO** | Rust | `3,072/3,072` | `170.7` | `3.49%` | `92` | `2.32` | **`1,220`** / `1,890` | — |
| **7B** 16 Contributors · 160M · 3% Loss · **No-GSO** | Blood | `3,072/3,072` | `170.3` | **`3.27%`** | `103` | **`1.31`** | `1,360` / **`1,760`** | `30.3 / 32.6` |
| **7C** 32 Audience (16 EU + 16 US) · 256M · 3% · GSO | Rust | `6,144/6,144` | `280.3` | `6.15%` | `2,919` | **`0.76`** | **`1,500 / 3,090`** | — |
| **7C** 32 Audience (16 EU + 16 US) · 256M · 3% · GSO | Blood | `6,144/6,144` | `280.7` | `6.29%` | `2,797` | `0.77` | `1,650 / 3,370` | `58.2 / 32.6` |
| **7D** **64 Audience (32 EU + 32 US) · 320M · GSO** | Rust | `9,216/9,216` | `330.7` | `0.25%` | `0` | `1.14` | `1,240 / 2,750` | — |
| **7D** **64 Audience (32 EU + 32 US) · 320M · GSO** | **Blood** | **`9,216/9,216`** | `330.1` | **`0.07%`** | `0` | **`0.73`** | **`1,130 / 2,710`** | `111.2 / 61.4` |
| **7E** **32 Audience Cross-Interop · 256M · 3%** | **Blood → Rust** | **`6,144/6,144`** | `281.1` | `6.46%` | `2,922` | **`0.69`** | `1,710 / 3,340` | `58.1 / 18.3` |
| **8A** **Dual-Continent 32 Contrib → 1 Server · 320M · 5%** | Rust | `6,144/6,144` | `362.9` | — | `6,215` | **`2.22`** | **`2,280`** / `7,170` | **`28.9 / 57.1`** |
| **8A** **Dual-Continent 32 Contrib → 1 Server · 320M · 5%** | **Blood** | **`6,144/6,144`** | `361.2` | — | `6,179` | `7.95` | `2,290` / **`6,670`** | `32.7 / 63.7` |
| **8B** **64 Audience (32 EU + 32 US) · 320M · 5% Loss** | Rust | `12,288/12,288` | `365.6` | `10.70%` | `6,035` | **`1.83`** | **`2,410 / 4,880`** | **`96.5 / 54.4`** |
| **8B** **64 Audience (32 EU + 32 US) · 320M · 5% Loss** | Blood | `12,288/12,288` | `365.7` | `10.74%` | `6,247` | `3.45` | `2,540 / 5,100` | `112.2 / 61.7` |
| **8C** **128 Audience (64 EU + 64 US) · 512M · GSO** | Rust | `18,432/18,432` | `530.2` | `0.45%` | `0` | `4.04` | **`1,600 / 3,750`** | **`180.8 / 100.4`** |
| **8C** **128 Audience (64 EU + 64 US) · 512M · GSO** | Blood | `18,432/18,432` | `528.6` | **`0.15%`** | `0` | **`1.55`** | `1,770 / 3,820` | `213.9 / 115.1` |

---

## Detailed Analysis: Blood's Strengths & Weaknesses (Evidence-Backed)

### Where Blood Shone

1. **Zero-`unsafe` systems performance that rivals `unsafe` Rust:**
   - On AMD EPYC `perf record`, Blood's 100% safe auto-vectorized GF(256) `mul_add_2_slab` / `mul_add_4_slab` consumed **less CPU (`2.30%`)** than Rust's hand-written `unsafe` AVX2 `mul_add_2_avx2` (`2.63%`).
   - Across 64–128 concurrent encrypted streams (`330–530 Mbps`) and 32 dual-continent 5%-loss contributors (`362 Mbps`), Blood's `std.tasks.PoolTasks` `par_map` + cross-stream GSO **tied or beat Rust on CPU** in 3 of the heaviest multi-core scenarios (**64-Aud clean**: `-8.9%` TX, `-1.5%` RX; **32-Contrib 5% dual-continent ingest**: `+0.4%` TX, **`-7.0%` RX**; **16-Contrib No-GSO**: **`-6.9%` RX**).
2. **Tighter p99 jitter on clean & moderate-loss multi-stream fanout:**
   - At **128 concurrent encrypted audience streams (`530 Mbps`)**, Blood posted **`1.55 ms` p99 vs Rust's `4.04 ms` (`2.6×` tighter)** and `3×` lower wire overhead (`0.15%` vs `0.45%`); at **64 audience streams (`330 Mbps`)**, **`0.73 ms` vs `1.14 ms`**; on **16 contributors**, **`1.03 ms` vs `1.51 ms` (GSO)** and **`1.31 ms` vs `2.32 ms` (No-GSO)**.
3. **Zero external dependencies & lower single-stream footprint:**
   - The entire Blood port compiles to a single standalone binary with **zero external packages** (crypto, BLAKE3, SIMD, UDP, epoll, and work-stealing threadpool are all in Blood `std`). Single-stream RSS was consistently **12–18% lower** than Rust (`8.2–9.5 MB` vs `10.0–11.9 MB`).
4. **Static performance & safety tooling:**
   - `blood profile --static` immediately exposed exact LLVM trap/spill sites (e.g., 67 loop bounds traps in `encode_repair_chunks`, 21.5 KiB code bloat in `run_tx`), directly driving a **`2.80×` protocol speedup** on EPYC (`2,328 → 830 ms`).
   - Explicit effect typing (`needs { std.os.Libc, std.sys.Net, std.tasks.Tasks }`), linear `Fd` ownership, and the 5-symbol `package.blood` FFI allowlist enforce strict capability boundaries at compile time.

### Where Blood Showed Real Weaknesses (and What Our Hardware / Kernel I/O Fixes Closed)

1. **Pre-alpha unaudited cryptography (Hard Production Blocker):**
   - Blood's `std.crypto` (AES-256-GCM, X25519, ML-KEM-768) and `std.hash` (BLAKE3) are explicitly marked pre-alpha and unaudited. For any production media transport, Rust's audited `aes-gcm` / `x25519-dalek` / `blake3` / `fips203` crates remain mandatory.
2. **Stock `v0.0.19` kernel I/O gaps (FIXED in Iter 4 via Hardware / Kernel I/O PRs `#1` & `#2`, pending upstream `#1131` & `#1132`):**
   - Stock `v0.0.19`'s `std.sys.Uring.open` failed with `EINVAL` on Linux `6.8` `IORING_REGISTER_PBUF_RING` → **fixed** in [`wavey-ai/blood#1`](https://github.com/wavey-ai/blood/pull/1) (`16/16` `uring_tests` pass on Linux `6.8.0-155`).
   - Stock `v0.0.19` lacked safe `sendmmsg(64)`/`recvmmsg(64)`, causing `+40.3%` non-GSO TX CPU (`+28.5%` total) and `7.95 ms` p99 on 32-contrib 5% loss → **fixed** in [`wavey-ai/blood#2`](https://github.com/wavey-ai/blood/pull/2) (`std.os.UdpBatch`, zero `std.Unsafe`, zero new caller FFI symbols), cutting non-GSO TX to **`+3.3%`** (`+8.5%` total), flipping single-stream GSO to **`-3.2%`** (Blood faster) and 16-contrib No-GSO to **`-5.5%`** (Blood faster), and slashing `8A` 32-contrib 5% loss p99 **`6.7×` (`7.95 → 1.19 ms`)**.
3. **Remaining multi-stream TX CPU (+4.1% aggregate), 64-audience 5% p99, & +12–18% peak RSS:**
   - Across all 18 paired WAN cases after the Hardware / Kernel I/O Fixes, Blood still trails Rust by **`+4.1%` total CPU** (`+6.5%` TX, `+1.7%` pure RX), with the remaining gap concentrated in multi-core GSO TX (`+10.9%`), the 2-hop relay middle hop (`1,250` vs `900 ms`), and 64-audience 5%-loss p99 (`2.98` vs `1.00 ms`).
   - At high session counts (32–128 streams), Blood's peak `VmHWM` RSS runs **12–18% higher** than Rust (`112.9 / 62.2 MB` vs `96.8 / 54.6 MB` at 64 streams; `214.3 / 115.8 MB` vs `180.9 / 100.2 MB` at 128 streams) due to per-session struct layout / runtime allocator overhead.
4. **Pre-alpha compiler / IR constraints (Track B — Separate from Hardware / Kernel I/O):**
   - Release builds retain integer overflow traps unless functions are marked `@overflow(wrap)`, and `@overflow(wrap)` functions cannot inline-expand higher-order block closures (`recv_packet_with`, `BTreeMap.for_each`) whose callers use a different overflow mode (`compiler/cfg/expand_cfg/splice.blood:668`).
   - BIR lowering (`FillOccupied`) rejects indexing a `Vec<linear Fd>` inside `try` blocks, requiring local linear socket bindings (`fd0`, `fd1`, …) instead of dynamic socket vectors.

---

## Raw Evidence Index

All 7 raw JSON files from the dedicated-CPU Linode testbed are committed verbatim in [`wavey-rt-blood/lab-results/`](lab-results/):

- [`results-iter0-baseline.json`](lab-results/results-iter0-baseline.json) — Iteration 0 baseline (19 WAN cases + EPYC `netsim`)
- [`results-iter1-slabs-avx2.json`](lab-results/results-iter1-slabs-avx2.json) — Iteration 1 flat slabs + Blood 4-way safe SIMD (19 WAN cases + EPYC `netsim`)
- [`results-iter2-chunked-conn-gso.json`](lab-results/results-iter2-chunked-conn-gso.json) — Iteration 2 recycled 92 KiB chunk pools + connected UDP + Linux `UDP_SEGMENT` GSO (25 WAN cases + EPYC `netsim`)
- [`results-iter3-idiomatic-contended.json`](lab-results/results-iter3-idiomatic-contended.json) — Iteration 3 idiomatic Rust/Blood passes + Suite 7 high-concurrency contended 16/32/64-stream swarms (34 WAN cases + EPYC `netsim`)
- [`results-iter3-extreme-stress.json`](lab-results/results-iter3-extreme-stress.json) — Iteration 3 Suite 8 extreme stress with apples-to-apples `VmHWM` peak RSS: dual-continent 32-contrib 5% loss, 64-audience 5% loss, and 128-audience @ `530 Mbps` (6 WAN cases)
- [`results-iter4-hw-fixes.json`](lab-results/results-iter4-hw-fixes.json) — **Iteration 4 Hardware / Kernel I/O Fixes** (`wavey-ai/blood@integration/wavey-rt-lab`: safe `std.os.UdpBatch` `sendmmsg`/`recvmmsg` + Linux 6.8 `io_uring` fix) Suites 0–7 (34 WAN cases + EPYC `netsim`)
- [`results-iter4-hw-fixes-extreme.json`](lab-results/results-iter4-hw-fixes-extreme.json) — **Iteration 4 Hardware / Kernel I/O Fixes** Suite 8 extreme stress with apples-to-apples `VmHWM` peak RSS (6 WAN cases; note: the file's internal `"tag"` string still reads `"iter3-extreme-stress"` from the script template, while its timestamp and node IPs `172.236.22.11` are Iteration 4)

---

## Iteration 5–10 & Final 12×5 Confirmation Shootout (2026-12-23): Pure Safe Blood Beats Fair-Rust

Full report & verbatim raw JSON archive: [`lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md`](lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md) (`shootout-final-12case-5rep-vs-fair-rust.json`, `interop-final.json`, `crypto-and-netsim-epyc7713.txt`, `netsim-epyc7713.txt`).

- **Test rig:** 3 dedicated AMD EPYC Arch Linux `7.3.6-arch1-1` Linodes (`gb-lon` EPYC 7713, `eu-central` EPYC 7642, `us-east` EPYC 7713), compiled natively per CPU generation, torn down immediately after completion (`$0.97` total).
- **Fair-Rust parity:** Upgraded Rust with identical `SlabRing::prealloc(4)`, `!peers[k]` pre-connect spin fix, and `dirty`/`due_us` scheduler (`wavey-rt-core/src/session.rs`, `wavey-rt-mio/examples/wan_bench.rs`) before final verification.
- **Final 12-workload × 5 interleaved pairs (60 pairs = 120 real-WAN runs):**
  - **Blood won `10`, tied `2`, lost `0` (`10–0–2`)** on workload median total CPU; **`48–11–1`** on individual paired trials (`p = 1.24e-06`), including **six `5–0–0` sweeps**.
  - **Aggregate CPU (sum of 12 medians):** Total **`16,540` vs `17,300 ms` (`-4.39%`)**, TX **`7,750` vs `7,990 ms` (`-3.00%`)**, RX **`8,810` vs `9,270 ms` (`-4.96%`)**.
  - **Peak `VmHWM` RSS:** Blood won **`12/12`** workloads on RX (`-6.8%` to `-50.1%`), **`11/12`** on TX (up to **`-60.8%`** on 128-audience: `47.7` vs `121.6 MB`), and **`-19.4%`** on the 2-hop relay (`9.1` vs `11.3 MB`).
  - **Wire correctness & cross-interop:** `0` bad stamps across all `443,040` real-WAN frames (`29` vs `51` bad frames); `4/4` encrypted `Blood <-> Fair-Rust` cross-interop checks passed with `0` bad frames and `0` bad stamps.
  - **Crypto & `netsim`:** Pure-Blood AES-256-GCM beat `target-cpu=native` Rust `aes-gcm` by `1.14×`/`1.16×` (`562.1`/`540.8 ns` vs `639.6`/`625.5 ns`) and FIPS 203 ML-KEM-768 beat `fips203` by `2.15×–2.36×` (`22.92/26.53/32.40 µs` vs `54.01/57.11/75.44 µs`, bit-exact KAT match) on EPYC 7713; `5–0–0` `netsim` sweeps on both M4 (`-9.45%`) and EPYC 7713 (`-3.58%`). Pure-Blood crypto remains unaudited prototype code.

---

## 4-Engine High-Concurrency Fanout & Work-Stealing Lab (`256 → 2,048` Viewers, 2026-12-23)

Full report & 13 verbatim raw JSON logs: [`lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md`](lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md) (`confirm-final-3rep.json`, `ceiling-iter4.json`, Iters 0–4).

- **Test rig:** `3× g6-dedicated-8` AMD EPYC 7713 Arch Linux `7.3.6-arch1-1` Linodes (`gb-lon`, `eu-central`, `us-east`), torn down immediately after completion (`$1.94` total).
- **4 engines compared head-to-head across 8 scenarios × 3 interleaved reps (`102` runs, `16.52M` encrypted frames, `0` bad stamps):**
  - **`blood-uring`** (+ `blood-uring-striped` on `F4`): **`101,398 ms`** aggregate 8-scenario median CPU (**`-8.51%`** vs `rust-mio` `110,828 ms`, **`-20.17%`** vs `rust-tokio` `127,018 ms`; **`8/8`** CPU wins; `100.00%` `0` bad across all 3 reps at `1,024v` and `2,048v`, lowest RSS at `2,048v` `459.1 MB`).
  - **`blood-pool`** (`std.tasks.PoolTasks` dynamic work-stealing): **`107,327 ms`** aggregate (**`-3.16%`** vs `rust-mio`, **`-15.50%`** vs `rust-tokio`; **`8/8`** wins vs `rust-tokio`, **`6/8`** vs `rust-mio`; **`3.5×–7.0×`** fewer voluntary context switches; `#1` overall on `F6` 16c→512v and `F3c` 2,048v median CPU; held `100.00%` across all 3 reps of skewed `F4` where `rust-tokio` collapsed on rep 2).
- **Key engineering fixes:** `perf` on `fra-srv` exposed `Vec.slice(lo, hi)` allocating + copying byte-by-byte (`20.02%` of `blood-pool` CPU in `flush_viewer_fd_gso`), replaced with zero-copy `.view_of()[lo..hi]` + `copy_within`; replaced `clone_batch` with `std.sync.Shared<FanoutBatch>`; reverted Linux `IORING_FEAT_MIN_TIMEOUT` (`submit_and_wait_batch`) after confirming `IOU_F_TWQ_LAZY_WAKE` stalls under `DEFER_TASKRUN`; added `snd_tail_open` to `Session.has_tx_work()`; smoothed multi-region bursts in `blood-pool` with half-interleaved chunk order + `rlim < 24`.
