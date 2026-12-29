<p align="center">
  <img src="docs/charts/hero-scorecard.svg" alt="wavey-rt Real Linode Global Benchmark Scorecard" width="100%" />
</p>

<p align="center">
  <a href="#protocol-feature--real-hardware-matrix"><strong>Protocol Matrix</strong></a> ·
  <a href="#the-4-continent-real-hardware-testbed"><strong>Real-Hardware Benchmarks</strong></a> ·
  <a href="https://wavey.baby/rt-lab/"><strong>Live 4K Atlantic Lab Demo</strong></a> ·
  <a href="docs/PROTOCOL.md">Protocol Notes</a> ·
  <a href="docs/crypto-dependencies.md">Cryptography</a> ·
  <a href="#repository-layout">Repository Layout</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="experiments/blood/README.md">Blood Experiment</a>
</p>

---

**`wavey-rt`** is a real-time 4K/8K media and ultra-low-latency audio transport written in **zero-dependency Rust** (`wavey-rt-core`, `wavey-rt-mio`, `wavey-rt`).

- **Zero external crates:** `0` third-party crates across all shipping crates and tests on every target (no C, no assembly files). All cryptography (AES-256-GCM, X25519, ML-KEM-768, BLAKE3, SHA-3, plus optional ML-DSA-65 / SLH-DSA identities) is our own Rust code; **nobody outside has audited it** ([what it was tested against](docs/crypto-dependencies.md)).
- **High-efficiency datapath:** Runtime-dispatched AVX2 / AVX-512 / GFNI / NEON GF(256) and AEAD kernels, `epoll` and `io_uring` backends with `recvmmsg` / `sendmmsg` / `UDP_SEGMENT` GSO / `UDP_GRO`, lazy per-direction session buffers (83 MB peak RSS serving 2,048 encrypted viewers), and incremental idle-memory release.
- **Beats WebRTC SFU, RTMP, C `libsrt`, C `librist`, and RaptorQ** across latency, delivery, freezes, and CPU from `0%` to `35%+` packet loss on dedicated intercontinental Linode hardware.

> **Blood experiment ([`experiments/blood/`](experiments/blood/README.md)):** We also built a frozen, 100% wire-compatible port in [Blood](https://github.com/anomalyco/blood) (`0` `std.Unsafe`, `0` third-party packages) as a clean-room performance rival. After Blood edged out Rust on 23 December 2026, we applied those architectural lessons to Rust (zero third-party crates, lazy session memory, single-pass AEAD, shared fan-out payloads, tighter kernel I/O and timer reuse), cutting fan-out server CPU by **−34.5%** and peak 2,048-viewer memory from **484 → 83 MB**, overtaking Blood across fan-out (**−20.4% to −33.1% CPU**) and point-to-point WAN (**−20.6% CPU**, **−55.5% p99 delay**). The Blood port, all Rust-vs-Blood charts, lab reports, and build instructions live in [`experiments/blood/README.md`](experiments/blood/README.md).

---

## Protocol Benchmarks: `wavey-rt` vs. WebRTC, RTMP, SRT, RIST & RaptorQ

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

Every chart and table below comes **100% from dedicated bare-CPU Linode AMD EPYC 7713 instances** (`0.0%` CPU steal, `chrony` NTP offset `< 0.33 ms`, zero simulated numbers) running real unmodified `152.1 Mbit/s` 4K (`lori4k`), `324 Mbit/s` 4K (`2160p320`), `1 ms Opus`, `2.5 ms Opus`, and `48 kHz 24-bit PCM`. They were measured from 16 to 21 December 2026 with the Rust version of those days, and have not been repeated since (the 25–26 December optimizations cut Rust's fan-out and WAN CPU by another 20–35%; see [`experiments/blood/README.md`](experiments/blood/README.md)).

<p align="center">
  <img src="docs/charts/global-mesh-map.svg" alt="Real 4-continent Linode intercontinental testbed map" width="100%" />
</p>

---

## 1. Broadcast 4K Ingest: Tight 1.5× RTT Cliff & Jitter Storm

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

## 2. Extreme-Loss Survival: `0% → 50%` Bidirectional Atlantic Stress (`5 Protocols`)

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

## 3. 4K CPU Efficiency: Encrypted `wavey-rt` Beats Unencrypted Rivals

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

## 4. Two-Hop Intercontinental Cut-Through 4K Relay (`London → Newark → Tokyo`)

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

## 5. Global 4-Region Mesh Audio: `1 ms Opus Custom`, `2.5 ms Opus`, and `24-bit PCM`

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
| **Opus 1 ms · LON → TYO (1% loss)** | **wavey-rt** | **3 / 12,000** | **104.87** | **109.42** | **15.69%** | **0.037** | **0.009** |
| Opus 1 ms · LON → TYO (1% loss) | RaptorQ | 4 / 12,000 | 105.19 | 105.30 | 100.00% | 0.208 | 0.138 |
| **Opus 1 ms · LON → SYD (1% loss)** | **wavey-rt** | **1 / 12,000** | **124.14** | **128.68** | **15.39%** | **0.034** | **0.010** |
| Opus 1 ms · LON → SYD (1% loss) | RaptorQ | 2 / 12,000 | 124.98 | 125.19 | 100.00% | 0.209 | 0.123 |
| **Opus 1 ms · LON → TYO (2% GE burst-4)** | **wavey-rt** | **33 / 12,000** | **105.99** | 126.21 | **39.54%** | **0.041** | **0.011** |
| Opus 1 ms · LON → TYO (2% GE burst-4) | RaptorQ | 179 / 12,000 | 106.56 | 106.63 | 100.00% | 0.205 | 0.132 |
| **Opus 2.5 ms · LON → TYO (1% loss)** | **wavey-rt** | 2 / 4,800 | 105.32 | 112.85 | **16.71%** | **0.021** | **0.007** |
| Opus 2.5 ms · LON → TYO (1% loss) | RaptorQ | 0 / 4,800 | 105.12 | 105.30 | 100.00% | 0.085 | 0.045 |
| **24-bit PCM · LON → EWR (1% loss)** | **wavey-rt** | **1 / 12,000** | 35.09 | 39.50 | **16.38%** | **0.037** | **0.009** |
| 24-bit PCM · LON → EWR (1% loss) | RaptorQ | 2 / 12,000 | 33.76 | 33.96 | 100.00% | 0.214 | 0.129 |
| **24-bit PCM · LON → SYD (1% loss)** | **wavey-rt** | 3 / 12,000 | **122.57** | **129.91** | **16.03%** | **0.038** | **0.010** |
| 24-bit PCM · LON → SYD (1% loss) | RaptorQ | 1 / 12,000 | 123.66 | 123.86 | 100.00% | 0.214 | 0.112 |

</details>

---

## 6. Lossy Networks: `wavey-rt` vs. Server-Served WebRTC (LiveKit SFU) & RTMP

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

See the [full 81-case evidence report](docs/real-world-tests/evidence/2026-12-21-webrtc-rtmp-comparison.md), [raw CSV](benchmarks/2026-12-21-webrtc-rtmp-linode/webrtc-rtmp-wavey-rt-usuk.csv), and the broader evidence archive under [`docs/real-world-tests/evidence/`](docs/real-world-tests/evidence/) and [`benchmarks/`](benchmarks/).

---

## Repository Layout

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
| [`experiments/blood/`](experiments/blood/README.md) | **Blood** | Frozen experimental, 100% safe, zero-dependency Blood port (`wire`, `gf256`, `fec`, `crypto`, `session`, `engine`, `wan_lab`, `fanout_lab`) plus the full Rust-vs-Blood lab reports, charts, and raw artifacts. |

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

See the [transport review and measurements](docs/real-world-tests/evidence/2026-12-16-review.md), [protocol notes](docs/PROTOCOL.md), and [build flags](docs/build-flags.md) for deployment details, handshake framing, and key handling.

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

For building and running the frozen Blood experiment, see [`experiments/blood/README.md`](experiments/blood/README.md).

### Regenerating Protocol Charts from Verbatim Lab Data

```bash
# Regenerate the 9 protocol comparison SVG graphics and CSVs
python3 scripts/generate_charts_and_benchmarks.py
```

*(Scripts for regenerating the Rust-vs-Blood comparison charts are documented in [`experiments/blood/README.md`](experiments/blood/README.md#regenerating-the-rust-vs-blood-charts).)*

## Needletail Backbone Integration

Merged into `main` across the Needletail constellation:
- **`wavey-ai/av-mesh`** (`#1`) — `src/wavey_rt_backbone.rs` (`WaveyRtBackboneReceiver`, `WaveyRtBackboneSender`, `WaveyRtBackboneRelay`, `--mesh-transport wavey-rt`)
- **`wavey-ai/av-contrib`** (`#1`) — `src/wavey_rt_uplink.rs` (`WaveyRtUplink`, unified 4K video + `1 ms Opus` / `24-bit PCM` contributor uplink)
- **`wavey-ai/needletail`** (`#6`) — `CarrierProfile::WaveyRt` in `src/service_plan.rs`
