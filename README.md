# wavey-rt

A pure-Rust real-time media transport built to replace C SRT, C RIST, and RaptorQ block FEC with a single protocol for broadcast 4K contribution, multi-hop intercontinental 4K mesh relays, and ultra-low-latency audio (`1 ms Opus Custom`, `2.5 ms Opus`, and `48 kHz 24-bit PCM`).

**Live 4K Atlantic Audience Viewer:** [https://wavey.baby/rt-lab/](https://wavey.baby/rt-lab/) — watch the exact same unmodified `152 Mbit/s` 4K master video after crossing the Atlantic from London to Newark over `wavey-rt`, C `libsrt 1.5.7`, and C `librist 0.2.20` side by side.

---

## Why one protocol beats all three

Broadcast and live mesh systems normally stitch together three separate stacks — SRT or RIST at contribution ingest, RaptorQ per-object block FEC across the backbone, and a separate low-latency audio path — because each legacy design hits a hard wall:

- **SRT & RIST (pure ARQ)** fall off a cliff whenever latency drops below `2× RTT` under packet loss, because one lost retransmission misses the playout deadline. On real 152 Mbit/s 4K across the Atlantic at `1.5× RTT` (`105 ms`) and `5%` loss, C `libsrt 1.5.7` loses `267 / 360` frames and C `librist 0.2.20` collapses completely (`360 / 360` lost).
- **RaptorQ block FEC** forces every relay hop to reassemble and re-encode whole frames, pays a `2.5–3.1%` clean-link tax on video, requires `+100%` overhead to protect single-packet `1 ms Opus` / `24-bit PCM` audio (`K = 1`), and burns `0.60–0.77` cores per hop decoding 4K frames under loss.

`wavey-rt` combines a **24-byte wire header**, **zero-allocation Mio + `recvmmsg(64)`/`sendmmsg(64)` engine**, **1-RTT X25519 + AES-128-GCM encryption**, **asymmetric holdoff + coded GF(256) ARQ**, and **adaptive sliding-window RLNC** that stays at **`0.00%` overhead on clean links** and engages in-flight `0-RTT` repair only when loss or tight latency demands it.

---

## Measured Linode Lab Results (100% Real Hardware, Zero Simulated Data)

All benchmarks below were executed on dedicated bare-CPU Linode AMD EPYC 7713 nodes (`0.0%` CPU steal, `chrony` synced within `0.33 ms`) across **London (`gb-lon`)**, **Newark (`us-east`)**, **Tokyo (`ap-northeast`)**, and **Sydney (`ap-southeast`)** using unmodified `152.1 Mbit/s` 4K (`lori4k`), `324 Mbit/s` 4K (`2160p320`), `1 ms Opus Custom`, `2.5 ms Opus`, and `48 kHz 24-bit PCM`.

Raw CSVs and methodology: [`benchmarks/2026-12-16-global-linode/`](benchmarks/2026-12-16-global-linode/).

### 1. Tight 1.5× RTT 5% Loss Cliff — 4K Video

![Tight 1.5x RTT 5% Loss Cliff](docs/charts/usuk-tight-cliff.svg)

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

---

### 2. 4K CPU Efficiency, Clean Latency, and Jitter Resilience

![4K CPU Efficiency](docs/charts/cpu-efficiency-4k.svg)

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
| **Needletail Set E · ±5 ms Jitter · 161M · 1%** | **wavey-rt** | 1 / 360 | 121.4 | 123.5 | **1.71%** | **0.088** | 0.110 |
| Needletail Set E · ±5 ms Jitter · 161M · 1% | C libsrt 1.5.7 | 0 / 360 | 126.2 | 127.0 | 52.89% | 0.236 | 0.077 |
| Needletail Set E · ±5 ms Jitter · 161M · 1% | C librist 0.2.20 | 10 / 360 | 125.9 | 128.8 | 26.20% | 0.104 | 0.155 |

*Notice that AES-128-GCM encrypted `wavey-rt` (`0.140` total cores at 152M Atlantic, `0.212` total cores at 324M) uses less CPU than **unencrypted** C `libsrt 1.5.7` (`0.157` / `0.239`), C `librist 0.2.20` (`0.232` / `0.335`), and Needletail RaptorQ (`0.200` / `0.367`).*

---

### 3. Global 4-Region Intercontinental Mesh — 1 ms Opus, 2.5 ms Opus, and 24-bit PCM

Measured across dedicated Linode regions: **London → Newark (`69.7 ms` RTT)**, **London → Tokyo (`213.8 ms` RTT)**, and **London → Sydney (`250.3 ms` RTT)**.

![Global 4-Region Mesh Audio Overhead](docs/charts/global-mesh-audio.svg)

| Path & Media Profile | Protocol | Lost / Total | p50 (ms) | p99 (ms) | Repair Ovh | TX Cores | RX Cores |
|---|---|---:|---:|---:|---:|---:|---:|
| **Opus 1 ms · LON → EWR (clean)** | **wavey-rt** | **0 / 12,000** | **34.92** | **35.04** | **0.00%** | **0.033** | 0.008 |
| Opus 1 ms · LON → EWR (clean) | RaptorQ | 0 / 12,000 | 35.12 | 35.33 | 0.00% | 0.197 | 0.007 |
| **Opus 1 ms · LON → SYD (clean)** | **wavey-rt** | **0 / 12,000** | **122.57** | **122.77** | **0.00%** | **0.032** | 0.009 |
| Opus 1 ms · LON → SYD (clean) | RaptorQ | 0 / 12,000 | 124.26 | 124.72 | 0.00% | 0.205 | 0.008 |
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

---

### 4. Two-Hop Intercontinental Cut-Through 4K Relay (`London → Newark → Tokyo`)

Unmodified `152.1 Mbit/s` 4K (`lori4k`) crossing two oceans (`LON → EWR 69.7 ms RTT` + `EWR → TYO 144.2 ms RTT`, combined one-way speed of light `106.9 ms`). `wavey-rt` forwards fragments immediately at Newark (`MeshRelay`) without block reassembly, while canonical RaptorQ decodes and re-encodes each 4K frame at Newark.

![2-Hop Intercontinental Cut-Through 4K Relay](docs/charts/two-hop-4k-relay.svg)

| Condition (Both Hops) | Protocol | Lost / 288 | p50 (ms) | p99 (ms) | TX Cores | Relay Cores | Edge RX Cores |
|---|---|---:|---:|---:|---:|---:|---:|
| **Clean WAN** | **wavey-rt Cut-Through** | **0 / 288** | **112.7** | **122.3** | **0.092** | **0.053** | **0.022** |
| Clean WAN | Needletail RaptorQ | 0 / 288 | 122.0 | 138.0 | 0.160 | 0.099 | 0.042 |
| **1% Random Loss (both hops)** | **wavey-rt Cut-Through** | **0 / 288** | **114.0** | **253.2** | **0.090** | **0.064** | **0.026** |
| 1% Random Loss (both hops) | Needletail RaptorQ | 17 / 288 | 180.8 | 2,174.8 | 0.165 | 0.598 | 0.765 |
| **2% GE Burst-4 (both hops)** | **wavey-rt Cut-Through** | **0 / 288** | 189.6 | **343.7** | **0.106** | **0.071** | **0.034** |
| 2% GE Burst-4 (both hops) | Needletail RaptorQ | 37 / 288 | 182.0 | 1,923.9 | 0.168 | 0.596 | 0.716 |

---

## Architecture

| Crate | Purpose |
|---|---|
| `wavey-rt-core` | Sans-I/O protocol core: 24-byte wire headers, GF(256) NEON/AVX2/SSSE3 SIMD arithmetic (`208 Gbit/s/core`), sliding-window RLNC encoder & Gaussian elimination decoder, coded ARQ, asymmetric RTT & crystal drift tracking, token-bucket pacer, X25519 + AES-128-GCM session crypto. |
| `wavey-rt-mio` | Non-blocking Mio UDP `Engine` with Feistel-masked O(1) connection slab, 1-RTT `ClientHello`/`ServerHello` handshake, Linux `recvmmsg(64)`/`sendmmsg(64)` batching, and zero-blocking accept path. |
| `wavey-rt` | High-level multi-shard `Runtime`, broadcast presets (`broadcast_video`), inter-mesh presets (`mesh_video`, `mesh_audio`), bounded `FrameReassembler`, zero-copy cut-through `MeshRelay`, and `live_ts` 4K MPEG-TS CLI. |

### Delivery Presets

- `SessionConfig::broadcast_video(latency_us)` — Fixed TSBPD playout clock for broadcast contribution ingest (`0%` clean overhead, adaptive RLNC at `<= 2× RTT`, coded ARQ for bursts).
- `SessionConfig::mesh_video(max_recovery_us)` — Zero-TSBPD immediate release for inter-mesh 4K/8K backbones (`4 Gbit/s` micro-pacer, `W = 64` adaptive RLNC, `< 6 ms` above speed of light across 2 oceans).
- `SessionConfig::mesh_audio(max_recovery_us)` — Zero-quantum immediate transmit for `1 ms Opus Custom`, `2.5 ms Opus`, and `48 kHz 24-bit PCM` (`W = 32` sliding-window RLNC, `0%` clean overhead, `6×` less overhead than RaptorQ under loss).

---

## Quick Start & Verification

```bash
# Run all unit, SIMD, netsim, loopback, and global-mesh tests
cargo test --release --workspace

# Live 4K MPEG-TS transatlantic transport CLI (receiver -> transmitter)
cargo run --release --example live_ts -- rx --listen 0.0.0.0:9200 --latency-ms 105 --out recovered.ts
cargo run --release --example live_ts -- tx --dest <RX_IP>:9200 --ts clip.ts --idx clip.ts.idx --latency-ms 105

# Regenerate charts and CSVs from real Linode lab artifacts
python3 scripts/generate_charts_and_benchmarks.py
```

## Needletail Backbone Promotion

`wavey-rt` is integrated into Needletail on feature branch `feat/wavey-rt-backbone` in:
- `wavey-ai/av-mesh` (`src/wavey_rt_backbone.rs`, selectable via `--mesh-transport wavey-rt`)
- `wavey-ai/av-contrib` (`src/wavey_rt_uplink.rs`, unified 4K video + `1 ms Opus` / `24-bit PCM` contributor uplink)
