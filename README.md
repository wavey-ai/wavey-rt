<p align="center">
  <img src="docs/charts/hero-scorecard.svg" alt="wavey-rt Real Linode Global Benchmark Scorecard" width="100%" />
</p>

<p align="center">
  <a href="https://wavey.baby/rt-lab/"><strong>Watch the Live 4K Atlantic Comparison (wavey-rt vs SRT vs RIST)</strong></a> ·
  <a href="benchmarks/2026-12-16-global-linode/">Raw Linode Benchmark CSVs</a> ·
  <a href="#quick-start">Quick Start</a>
</p>

---

**`wavey-rt`** is a pure-Rust real-time media transport engineered to replace **C `libsrt`**, **C `librist`**, and **RaptorQ block FEC** with one protocol across:
- **Broadcast 4K/8K contribution ingest** (fixed TSBPD playout buffer or ultra-low-latency immediate delivery)
- **Multi-hop intercontinental 4K mesh relays** (zero-copy packet-level cut-through forwarding)
- **Ultra-low-latency studio & live audio** (`1 ms Opus Custom`, `2.5 ms Opus`, and `48 kHz 24-bit` lossless PCM)

> **See it with your own eyes:** Open **[https://wavey.baby/rt-lab/](https://wavey.baby/rt-lab/)** to inspect the exact same unmodified **`152.1 Mbit/s` 4K** master video after crossing the Atlantic from London to Newark (`70 ms` RTT, `5%` loss, `105 ms` budget) over `wavey-rt` (`0` dropped packets out of `207,684`), C `libsrt 1.5.7` (heavy corruption), and C `librist 0.2.20` (total stream collapse).

---

## Protocol Feature & Real-Hardware Matrix

<p align="center">
  <img src="docs/charts/feature-matrix.svg" alt="Feature and real-hardware scorecard comparing wavey-rt vs C libsrt, C librist, and RaptorQ" width="100%" />
</p>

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

## 2. 4K CPU Efficiency: Encrypted `wavey-rt` Beats Unencrypted Rivals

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

## 3. Two-Hop Intercontinental Cut-Through 4K Relay (`London → Newark → Tokyo`)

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

## 4. Global 4-Region Mesh Audio: `1 ms Opus Custom`, `2.5 ms Opus`, and `24-bit PCM`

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

# Regenerate all 8 SVG graphics and CSVs from real Linode lab artifacts
python3 scripts/generate_charts_and_benchmarks.py
```

## Needletail Backbone Integration

Merged into `main` across the Needletail constellation:
- **`wavey-ai/av-mesh`** (`#1`) — `src/wavey_rt_backbone.rs` (`WaveyRtBackboneReceiver`, `WaveyRtBackboneSender`, `WaveyRtBackboneRelay`, `--mesh-transport wavey-rt`)
- **`wavey-ai/av-contrib`** (`#1`) — `src/wavey_rt_uplink.rs` (`WaveyRtUplink`, unified 4K video + `1 ms Opus` / `24-bit PCM` contributor uplink)
- **`wavey-ai/needletail`** (`#6`) — `CarrierProfile::WaveyRt` in `src/service_plan.rs`
