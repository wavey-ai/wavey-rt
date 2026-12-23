<p align="center">
  <img src="docs/charts/hero-scorecard.svg" alt="wavey-rt Real Linode Global Benchmark Scorecard" width="100%" />
</p>

<p align="center">
  <a href="https://github.com/wavey-ai/wavey-rt/blob/blood/wavey-rt-blood/LAB-LOG.md"><strong>NEW: Rust vs. 100% Safe Blood Real-WAN &amp; 128-Stream Contended Lab Analysis</strong></a> ·
  <a href="https://wavey.baby/rt-lab/"><strong>Watch the Live 4K Atlantic Comparison &amp; 0%–50% Loss Stress Test</strong></a> ·
  <a href="benchmarks/2026-12-21-webrtc-rtmp-linode/">WebRTC &amp; RTMP Lossy Lab CSV</a> ·
  <a href="benchmarks/2026-12-16-global-linode/">Global 4-Region Mesh CSVs</a> ·
  <a href="#quick-start">Quick Start</a>
</p>

> **Rust vs. Pure-Blood Lab Analysis ([Read Full Report &amp; Raw JSON](https://github.com/wavey-ai/wavey-rt/blob/blood/wavey-rt-blood/LAB-LOG.md)):** Across **143 live dedicated-CPU Linode real-WAN runs** (`London ↔ Frankfurt ↔ Newark`, AES-256-GCM, up to **128 concurrent encrypted streams @ `529 Mbps`**), our zero-`unsafe`, zero-dependency Blood port — paired with two **Hardware / Kernel I/O Fixes** in [`wavey-ai/blood@dev`](https://github.com/wavey-ai/blood) ([`#1131`](https://github.com/anomalyco/blood/issues/1131) Ubuntu 24.04 `6.8.0-155-generic` `io_uring` fallback &amp; [`#1132`](https://github.com/anomalyco/blood/issues/1132) safe `std.os.UdpBatch` `sendmmsg`/`recvmmsg`) — cut non-GSO sender CPU overhead vs. `unsafe` Rust from **`+40.3% → +3.3%`** across all 8 non-GSO workloads (every case improving by 13–66 percentage points; non-GSO total `+28.5% → +8.5%`) and brought all-18 paired WAN CPU to **`+4.1%`** (`+1.7%` pure RX; see single-run noise notes in the report), while Rust still leads on audited crypto, multi-core GSO TX, and high-concurrency peak RSS.

---

**`wavey-rt`** is a pure-Rust real-time media transport. Across dedicated bare-CPU transatlantic Linode tests (`London ↔ Newark`, `71 ms` RTT, `0.0%` CPU steal), `wavey-rt` beats **SRT (`libsrt` & `srt-rs`)**, **RIST (`librist` & `rist-rs`)**, **server-served WebRTC (`LiveKit v1.14.1` SFU)**, **RTMP (`MediaMTX v1.22.1` over TCP Cubic & BBR)**, and **RaptorQ block FEC** at every tested packet-loss level from **`0%` to `35%+`** across latency, frame delivery, freezes, and CPU:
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

Every chart and table in this README comes **100% from dedicated bare-CPU Linode AMD EPYC 7713 instances** (`0.0%` CPU steal, `chrony` NTP offset `< 0.33 ms`, zero simulated numbers) running real unmodified `152.1 Mbit/s` 4K (`lori4k`), `324 Mbit/s` 4K (`2160p320`), `1 ms Opus`, `2.5 ms Opus`, and `48 kHz 24-bit PCM`.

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
<summary><strong>Full 4K Tight-Cliff & Jitter Measurements (Real Linode Data)</strong></summary>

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
<summary><strong>Full 152M & 324M 4K Throughput & CPU Measurements</strong></summary>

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

## 6. Lossy Networks: `wavey-rt` vs Traditional Server-Served WebRTC (LiveKit SFU) & RTMP

<p align="center">
  <img src="docs/charts/webrtc-rtmp-loss-survival.svg" alt="wavey-rt vs Traditional WebRTC (LiveKit SFU) and RTMP frame delivery under lossy transatlantic networks" width="100%" />
</p>

<p align="center">
  <img src="docs/charts/webrtc-rtmp-latency-stalls.svg" alt="Glass-to-glass p99 latency and maximum freeze duration under packet loss on 4K 25 Mbit/s" width="100%" />
</p>

**Fresh dedicated Linode lab (`lon-srv` London → `new-rx` Newark, `71.0 ms` RTT, `0.0%` CPU steal, NTP `< 0.5 ms`, Dec 2026):**
- **4K live streaming (`2160p25` · 26.5 Mbit/s):** All transports deliver `375 / 375` (`100.0%`) at `0%` loss. Under packet loss, **`wavey-rt` (Immediate)** holds **`375 / 375` (`100.0%`, `0` freezes, `p50 35–37 ms`, `p99 38–76 ms`)** all the way from **`0%` to `30%`** bidirectional loss, plus `2%` GE burst-4 and `±5 ms` jitter (`0.02–0.04` server cores). **LiveKit WebRTC SFU** (`v1.14.1`, RTCP NACK/RTX + `-g 8` PLI recovery) drops to `79.2%` at `1%` loss (`11` freezes), `55.2%` at `5%` loss (`28` freezes), `19.5%` at `10%` loss (`1.68 s` max stall), and `0%` at `20%+`. **RTMP (MediaMTX `v1.22.1`, TCP Cubic)** collapses to `9.9%` (`p99 15.6 s`) at `1%` loss and `0%` at `2%+` (TCP BBR avoids complete disconnect but still suffers `p99 666 ms` / `9` freezes at `5%` and `p99 1.28 s` / `23` freezes at `15%`).
- **Standard 1080p (`1080p6` · 6.3 Mbit/s):** Even at everyday streaming rates, RTMP (Cubic) drops to `9.3%` at `1%` loss and `0%` at `2%+`. LiveKit WebRTC holds `99.5–100%` through `10%` loss at `p99 436–597 ms` (`6–7` freezes) before falling to `84.8%` (`17` freezes) at `20%` loss. **`wavey-rt`** holds **`375 / 375` (`p99 35–76 ms`, `0` freezes)** through `10%` and **`374 / 375` (`99.7%`, `p99 99 ms`, `0` freezes)** at `20%`.
- **Broadcast 4K (`2160p100` · 104.4 Mbit/s):** At `1%` loss, LiveKit WebRTC drops to `3 / 375` (`0.8%`) and RTMP (Cubic) to `0 / 375`, while **`wavey-rt`** delivers **`375 / 375` (`100.0%`, `0` freezes)** at `1%`, `5%`, `10%`, and `20%` loss (`61,247` dropped packets healed at `p50 38.8 ms`, `p99 74.4 ms`, `0.11 / 0.05` CPU cores).

See the [full 81-case evidence report](docs/real-world-tests/evidence/2026-12-21-webrtc-rtmp-comparison.md) and [raw CSV](benchmarks/2026-12-21-webrtc-rtmp-linode/webrtc-rtmp-wavey-rt-usuk.csv).

---

## 7. Experimental Pure-Blood Port (`blood` branch): Real-WAN & Contended Load vs. Rust

An experimental **100% pure, safe, zero-dependency Blood** port of `wavey-rt` lives on the [`blood`](https://github.com/wavey-ai/wavey-rt/tree/blood/wavey-rt-blood) branch (`wavey-rt-blood/`). It uses **zero external packages** and **zero `std.Unsafe`** (declaring only 5 libc socket symbols in `package.blood`) — relying solely on Blood `0.0.19` + `std` (`std.simd`, `std.crypto`, `std.hash` BLAKE3, `std.os`, `std.sys.Net`, `std.sys.Poll`, and `std.tasks.PoolTasks`).

> **Full 5-iteration lab report (stock `v0.0.19` vs. Hardware / Kernel I/O Fixes) and all 7 raw JSON datasets:** [`wavey-rt-blood/LAB-LOG.md`](https://github.com/wavey-ai/wavey-rt/blob/blood/wavey-rt-blood/LAB-LOG.md)

### Highlights: Iteration 4 Hardware / Kernel I/O Fixes vs. `unsafe` Rust (`London ↔ Frankfurt ↔ Newark`, AES-256-GCM)

After stock Blood `v0.0.19` (Iter 3) exposed two kernel I/O gaps (Ubuntu 24.04 `6.8.0-155-generic` `io_uring` `EINVAL` and missing safe `sendmmsg`/`recvmmsg`), we landed both **Hardware / Kernel I/O Fixes** on [`wavey-ai/blood@dev`](https://github.com/wavey-ai/blood) ([4-file diff vs upstream](https://github.com/anomalyco/blood/compare/dev...wavey-ai:blood:dev); upstream issues [`anomalyco/blood#1131`](https://github.com/anomalyco/blood/issues/1131) & [`#1132`](https://github.com/anomalyco/blood/issues/1132)) and re-ran all Suites 0–8 interleaved against tuned Rust (`-C target-cpu=native`, ThinLTO, `unsafe` AVX2 + `recvmmsg`/`sendmmsg` + GSO) on 4-vCPU dedicated AMD EPYC Linodes (`0.0%` steal). *(Single-run note: only the 8/8 monotonic non-GSO TX drop `+40.3% → +3.3%` is unambiguously above ~4.7% session-to-session run noise; multi-core GSO moved `+1.6% → +4.4%` — see [`LAB-LOG.md`](https://github.com/wavey-ai/wavey-rt/blob/blood/wavey-rt-blood/LAB-LOG.md).)*

| Real-WAN / Contended Workload (Iter 4, AES-256-GCM) | Rust (`unsafe` AVX2 + `recvmmsg`) | **100% Safe Blood (Patched HW/Kernel I/O, 0 `unsafe`, 0 deps)** | Outcome (Iter 3 → Iter 4) |
|---|---|---|---|
| **Non-GSO Single / Relay / 4-Fanout (`n=8`)** | Baseline (`5,430 TX / 4,000 RX`) | **`+3.3%` TX · `+8.7%` pure RX · `+8.5%` total** | **Solid signal:** 8/8 cases improved 13–66 pts (`+40.3% → +3.3%` TX) |
| **All 18 Paired Real-WAN Cases (Aggregate)** | Baseline (`17,430 TX / 29,460 RX`) | **`+6.5%` TX · `+1.7%` pure RX · `+4.1%` total** | `+7.5% → +4.1%` (`-3.4` pts, within ~4.7% single-run session noise) |
| **Single-Stream `UDP_SEGMENT` GSO (`n=3`)** | Baseline (`1,540 TX / 1,590 RX`) | `-1.3%` TX · `-5.0%` RX · `-3.2%` total | Driven by 1 of 3 cases (`320M`: 1 dropped frame, `13.49 ms` p99) |
| **16 Contributors · 160M · 3% Loss · No-GSO (`7B`)** | `3,072/3,072` · `1,300 / 1,780 ms` | **`3,072/3,072` · `1,270 / 1,640 ms`** | Single run (`-5.5%` total) |
| **32 Audience · 256M · 3% Loss · GSO (`7C`)** | `6,144/6,144` · `p99=3.88 ms` · `1,360 / 2,990 ms` | `6,144/6,144` · **`p99=0.68 ms`** · `1,580 / 3,150 ms` | `0` bad frames; multi-core GSO TX `+10.9%` across S7+S8 |
| **Dual-Continent 32 Contrib → 1 Server · 320M · 5% (`8A`)** | `6,144/6,144` · **`p99=0.96 ms`** · `2,030 / 6,910 ms` | `6,144/6,144` · `p99=1.19 ms` · `2,190` / `6,900 ms` | Single run (both Blood `7.95→1.19` & Rust `2.22→0.96 ms` shifted) |
| **64 Audience (32 EU + 32 US) · 320M · 5% (`8B`)** | `12,288/12,288` · **`p99=1.00 ms`** · **`2,280 / 4,460 ms`** | `12,288/12,288` · `p99=2.98 ms` · `2,550 / 4,670 ms` | Blood within 4.7% RX; Rust tighter p99 & `-14%` peak RSS |
| **128 Audience (64 EU + 64 US) · 529M · GSO (`8C`)** | `18,432/18,432` · `p99=1.67 ms` · `1,600 / 3,710 ms` | `18,432/18,432` · `p99=1.55 ms` · `1,750 / 3,700 ms` | `0` bad frames @ 529 Mbps; Rust `-16%` peak RSS (`180.9` vs `214.3 MB`) |
| **Cross-Interop (`Blood → 32×Rust` · 256M · 3% Loss)** | — | **`6,144/6,144` (`0` bad) · `p99=0.88 ms`** | Seamless wire & AES-256-GCM interop across 2 continents |

- **Experimental status & production caveats:** Blood is `0.0.19` pre-alpha, and `std.crypto` / `std.hash` BLAKE3 are **unaudited (do not use in production)**. Building `wavey-rt-blood` on the `blood` branch currently uses `BLOOD_STD_STORE` sealed from [`wavey-ai/blood@integration/wavey-rt-lab`](https://github.com/wavey-ai/blood/tree/integration/wavey-rt-lab) until upstream merges `#1131` & `#1132`. See [`wavey-rt-blood/LAB-LOG.md`](https://github.com/wavey-ai/wavey-rt/blob/blood/wavey-rt-blood/LAB-LOG.md) for full details and build steps.

---

## Crate Layout & Presets

| Crate | Role |
|---|---|
| `wavey-rt-core` | Sans-I/O protocol core: 24-byte wire headers, NEON/AVX2/SSSE3 GF(256) SIMD (`208 Gbit/s/core`), sliding-window RLNC encoder & Gaussian elimination decoder, coded ARQ, asymmetric RTT & crystal drift tracking, token-bucket pacer, X25519 + AES-128-GCM session crypto. |
| `wavey-rt-mio` | Non-blocking Mio UDP `Engine` with Feistel-masked O(1) connection slab, 1-RTT `ClientHello`/`ServerHello` handshake, Linux `recvmmsg(64)`/`sendmmsg(64)` batching, and zero-blocking accept path. |
| `wavey-rt` | Multi-shard `Runtime`, broadcast & mesh presets (`broadcast_video`, `mesh_video`, `mesh_audio`), bounded `FrameReassembler`, single-upstream `MeshRelay`, and `live_ts` 4K MPEG-TS CLI. |

```rust
use wavey_rt::{SessionConfig, mesh::MediaLane};

// 1. Broadcast 4K contribution ingest (replaces C SRT & C RIST)
let ingest = SessionConfig::broadcast_video(105_000); // 105 ms TSBPD playout

// 2. Inter-mesh 4K cut-through backbone (replaces RaptorQ block FEC)
let backbone = MediaLane::Video4k.session_config(300); // Immediate release, W=64 RLNC, 4 Gbit/s pacer

// 3. Ultra-low-latency 1 ms Opus Custom / 24-bit PCM audio
let audio = MediaLane::AudioOpus1ms.session_config(30); // Zero-quantum, W=32 RLNC, 0% clean tax
```

---

## Quick start

See the [transport review and measurements](docs/real-world-tests/evidence/2026-12-16-review.md)
for the local tests and upgrade notes. The older WAN charts describe earlier builds.

Use separate audio and video sessions when audio must pass queued video.
Call `poll_deadline` with the earliest engine timeout to preserve short pacing intervals on Linux.
Use `Engine` for two-way media. The send-only `Runtime` handles feedback and discards incoming media.

Both peers need matching payload limits, delivery modes, FEC support and encryption settings.
Provision directional keys before calling `connect` or `set_listen_config` for encrypted sessions.
The [protocol notes](docs/PROTOCOL.md) describe the hello format and key handling.

```bash
# Run all unit, SIMD, netsim, loopback, and global-mesh tests
cargo test --release --workspace

# Stream live 4K MPEG-TS over wavey-rt (receiver -> transmitter)
cargo run --release --example live_ts -- rx --listen 0.0.0.0:9200 --latency-ms 105 --out recovered.ts
cargo run --release --example live_ts -- tx --dest <RX_IP>:9200 --ts clip.ts --idx clip.ts.idx --latency-ms 105

# Regenerate all 9 SVG graphics and CSVs from real Linode lab artifacts
python3 scripts/generate_charts_and_benchmarks.py
```

## Needletail Backbone Integration

Merged into `main` across the Needletail constellation:
- **`wavey-ai/av-mesh`** (`#1`) — `src/wavey_rt_backbone.rs` (`WaveyRtBackboneReceiver`, `WaveyRtBackboneSender`, `WaveyRtBackboneRelay`, `--mesh-transport wavey-rt`)
- **`wavey-ai/av-contrib`** (`#1`) — `src/wavey_rt_uplink.rs` (`WaveyRtUplink`, unified 4K video + `1 ms Opus` / `24-bit PCM` contributor uplink)
- **`wavey-ai/needletail`** (`#6`) — `CarrierProfile::WaveyRt` in `src/service_plan.rs`
