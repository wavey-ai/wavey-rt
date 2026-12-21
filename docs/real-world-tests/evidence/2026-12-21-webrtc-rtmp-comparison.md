# Real-Hardware Transatlantic Comparison: `wavey-rt` vs Traditional Server-Served WebRTC (LiveKit SFU) vs RTMP (MediaMTX)

**Run ID:** `wrt-webrtc-rtmp-20261221` · **Completed:** `2026-12-21T01:56:46.566293+00:00`

## Testbed & Methodology

- **Hardware (100% dedicated bare CPU, `0.0%` CPU steal):**
  - Server (`lon-srv`, London `gb-lon`, `g6-dedicated-4`): `AMD EPYC 7713 64-Core Processor`, kernel `7.3.6-arch1-1`, steal `0.0%`
  - Receiver (`new-rx`, Newark `us-east`, `g6-dedicated-4`): `AMD EPYC 7713 64-Core Processor`, kernel `7.3.6-arch1-1`, steal `0.0%`
  - Real transatlantic WAN RTT: `rtt min/avg/max/mdev = 70.964/71.072/71.326/0.114 ms` (NTP synchronized via `chronyd` to `< 0.5 ms`)
- **Protocols compared in complete isolation (one active per run, 64 MiB socket buffers on all hosts):**
  1. **`wavey-rt` (Immediate & TSBPD 105 ms)**: Pure-Rust adaptive sliding-window GF(256) RLNC + coded ARQ (`ad92d12`, 105 ms = `1.5× RTT` budget).
  2. **Traditional Server-Served WebRTC (`livekit-server v1.14.1` SFU + official Go/Pion WebRTC SDK)**: Local zero-loss publish into `livekit-server` on `lon-srv`, subscribed from `new-rx` over ICE + DTLS-SRTP + RTP + RTCP NACK (`8192/16384` pkt buffers) + TWCC + PLI with active `-g 8` recovery IDR stream.
  3. **Traditional Server-Served RTMP (`mediamtx v1.22.1` TCP `:1935` + `ffmpeg`)**: Local zero-loss FLV publish into `mediamtx` on `lon-srv`, pulled over transatlantic TCP from `new-rx` (`cubic` default plus `bbr` checks).
- **Media:** Real zero-B-frame H.264 encoded from `lori_4k_no_grain.mp4` (`25 fps`, 1 s GOP `-g 25`, 450 frames = 18.0 s loop) at three rungs: **1080p @ 6 Mbit/s** (`6.3 Mbit/s`), **4K @ 25 Mbit/s** (`26.5 Mbit/s`), and **4K @ 100 Mbit/s** (`104.4 Mbit/s`).
- **Uniform Scorer:** Every transport sends frames on the exact same NTP-synced wall-clock schedule and is scored over the exact same **15.0 s steady-state window (375 expected frames)** after a 2.5 s warmup.

## Visual Charts

![Lossy Transatlantic Frame Survival](../../charts/webrtc-rtmp-loss-survival.svg)

![Glass Latency and Freeze Stalls](../../charts/webrtc-rtmp-latency-stalls.svg)

## 1. Primary 4K Live Stream (`2160p25` · 26.5 Mbit/s)

| Impairment | Protocol | Delivered / 375 | Delivery | p50 Lat | p99 Lat | Max Stall | Freezes | Overhead | Srv/RX CPU |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 0% Clean WAN | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 36.9 ms | 38.8 ms | 3 ms | 0 | 0.0% | 0.02 / 0.01c |
| 0% Clean WAN | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 141.2 ms | 142.6 ms | 2 ms | 0 | 0.0% | 0.02 / 0.01c |
| 0% Clean WAN | WebRTC SFU (LiveKit) | 375 / 375 | 100.0% | 50.0 ms | 91.9 ms | 51 ms | 0 | 6.5% | 0.11 / 0.10c |
| 0% Clean WAN | RTMP (MediaMTX · Cubic) | 375 / 375 | 100.0% | 38.1 ms | 40.0 ms | 6 ms | 0 | 0.0% | 0.05 / 0.04c |
| 1% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 36.0 ms | 38.3 ms | 3 ms | 0 | 9.1% | 0.02 / 0.01c |
| 1% Random Loss | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 140.8 ms | 142.5 ms | 3 ms | 0 | 3.7% | 0.02 / 0.01c |
| 1% Random Loss | WebRTC SFU (LiveKit) | 297 / 375 | 79.2% | 154.7 ms | 235.2 ms | 347 ms | 11 | 0.7% | 0.12 / 0.10c |
| 1% Random Loss | RTMP (MediaMTX · Cubic) | 37 / 375 | 9.9% | 9144.9 ms | 15569.0 ms | 609 ms | 38 | 0.8% | 0.03 / 0.02c |
| 1% Random Loss | RTMP (MediaMTX · BBR) | 375 / 375 | 100.0% | 39.9 ms | 182.6 ms | 291 ms | 1 | 0.9% | 0.04 / 0.04c |
| 2% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 36.0 ms | 38.5 ms | 3 ms | 0 | 11.6% | 0.02 / 0.02c |
| 2% Random Loss | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 142.4 ms | 144.1 ms | 2 ms | 0 | 5.6% | 0.02 / 0.02c |
| 2% Random Loss | WebRTC SFU (LiveKit) | 272 / 375 | 72.5% | 233.9 ms | 235.2 ms | 561 ms | 12 | 1.5% | 0.12 / 0.10c |
| 2% Random Loss | RTMP (MediaMTX · Cubic) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 0.9% | 0.00 / 0.02c |
| 2% Random Loss | RTMP (MediaMTX · BBR) | 374 / 375 | 99.7% | 105.8 ms | 375.9 ms | 297 ms | 2 | 1.9% | 0.04 / 0.04c |
| 5% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 35.2 ms | 37.8 ms | 39 ms | 0 | 19.2% | 0.02 / 0.02c |
| 5% Random Loss | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 140.0 ms | 142.0 ms | 2 ms | 0 | 11.4% | 0.02 / 0.02c |
| 5% Random Loss | WebRTC SFU (LiveKit) | 207 / 375 | 55.2% | 235.4 ms | 236.5 ms | 640 ms | 28 | 3.8% | 0.20 / 0.11c |
| 5% Random Loss | RTMP (MediaMTX · Cubic) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 1.5% | 0.00 / 0.00c |
| 5% Random Loss | RTMP (MediaMTX · BBR) | 375 / 375 | 100.0% | 138.1 ms | 666.4 ms | 374 ms | 9 | 4.8% | 0.04 / 0.04c |
| 10% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 35.3 ms | 74.2 ms | 39 ms | 0 | 29.2% | 0.03 / 0.02c |
| 10% Random Loss | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 141.3 ms | 143.7 ms | 4 ms | 0 | 23.0% | 0.03 / 0.02c |
| 10% Random Loss | WebRTC SFU (LiveKit) | 73 / 375 | 19.5% | 234.6 ms | 235.2 ms | 1680 ms | 30 | 7.0% | 0.21 / 0.11c |
| 10% Random Loss | RTMP (MediaMTX · Cubic) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 2.4% | 0.00 / 0.00c |
| 10% Random Loss | RTMP (MediaMTX · BBR) | 375 / 375 | 100.0% | 152.8 ms | 599.9 ms | 346 ms | 10 | 10.0% | 0.04 / 0.03c |
| 15% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 36.7 ms | 76.0 ms | 40 ms | 0 | 36.6% | 0.03 / 0.02c |
| 15% Random Loss | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 141.4 ms | 144.0 ms | 3 ms | 0 | 32.2% | 0.03 / 0.02c |
| 15% Random Loss | WebRTC SFU (LiveKit) | 18 / 375 | 4.8% | 236.3 ms | 236.9 ms | 1960 ms | 19 | 11.2% | 0.12 / 0.11c |
| 15% Random Loss | RTMP (MediaMTX · BBR) | 369 / 375 | 98.4% | 378.0 ms | 1283.0 ms | 211 ms | 23 | 16.4% | 0.04 / 0.03c |
| 20% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 35.2 ms | 74.9 ms | 40 ms | 0 | 47.5% | 0.03 / 0.02c |
| 20% Random Loss | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 141.6 ms | 144.6 ms | 4 ms | 0 | 42.4% | 0.03 / 0.02c |
| 20% Random Loss | WebRTC SFU (LiveKit) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 11.6% | 0.11 / 0.09c |
| 30% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 35.7 ms | 75.1 ms | 71 ms | 0 | 74.1% | 0.04 / 0.02c |
| 30% Random Loss | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 142.4 ms | 145.4 ms | 5 ms | 0 | 66.7% | 0.04 / 0.03c |
| 30% Random Loss | WebRTC SFU (LiveKit) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 0.0% | 0.15 / 0.01c |
| 2% GE Burst-4 | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 37.3 ms | 76.5 ms | 40 ms | 0 | 26.0% | 0.03 / 0.02c |
| 2% GE Burst-4 | **wavey-rt (TSBPD 105ms)** | **373 / 375** | **99.5%** | 141.8 ms | 143.9 ms | 40 ms | 0 | 10.5% | 0.02 / 0.02c |
| 2% GE Burst-4 | WebRTC SFU (LiveKit) | 328 / 375 | 87.5% | 50.1 ms | 235.0 ms | 185 ms | 6 | 1.5% | 0.20 / 0.10c |
| 2% GE Burst-4 | RTMP (MediaMTX · Cubic) | 97 / 375 | 25.9% | 163.7 ms | 10448.9 ms | 1412 ms | 33 | 1.1% | 0.03 / 0.03c |
| ±5ms Jitter + 1% | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 49.9 ms | 52.3 ms | 5 ms | 0 | 17.0% | 0.02 / 0.03c |
| ±5ms Jitter + 1% | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 148.7 ms | 150.3 ms | 2 ms | 0 | 8.4% | 0.02 / 0.03c |
| ±5ms Jitter + 1% | WebRTC SFU (LiveKit) | 95 / 375 | 25.3% | 236.9 ms | 254.5 ms | 1868 ms | 26 | 10.0% | 0.11 / 0.18c |
| ±5ms Jitter + 1% | RTMP (MediaMTX · Cubic) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 0.7% | 0.00 / 0.00c |

## 2. Standard 1080p Live Stream (`1080p6` · 6.3 Mbit/s)

| Impairment | Protocol | Delivered / 375 | Delivery | p50 Lat | p99 Lat | Max Stall | Freezes | Overhead | Srv/RX CPU |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 0% Clean WAN | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 35.5 ms | 36.0 ms | 1 ms | 0 | 0.0% | 0.01 / 0.01c |
| 0% Clean WAN | WebRTC SFU (LiveKit) | 375 / 375 | 100.0% | 50.1 ms | 84.8 ms | 41 ms | 0 | 0.0% | 0.04 / 0.04c |
| 0% Clean WAN | RTMP (MediaMTX · Cubic) | 375 / 375 | 100.0% | 36.5 ms | 37.2 ms | 1 ms | 0 | 0.0% | 0.02 / 0.02c |
| 1% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 34.1 ms | 34.9 ms | 40 ms | 0 | 10.0% | 0.01 / 0.01c |
| 1% Random Loss | WebRTC SFU (LiveKit) | 374 / 375 | 99.7% | 50.9 ms | 238.3 ms | 130 ms | 2 | 2.8% | 0.04 / 0.04c |
| 1% Random Loss | RTMP (MediaMTX · Cubic) | 35 / 375 | 9.3% | 9992.4 ms | 11959.8 ms | 11091 ms | 7 | 0.6% | 0.01 / 0.01c |
| 2% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 34.0 ms | 34.8 ms | 40 ms | 0 | 12.4% | 0.01 / 0.01c |
| 2% Random Loss | WebRTC SFU (LiveKit) | 375 / 375 | 100.0% | 73.2 ms | 317.7 ms | 115 ms | 1 | 6.0% | 0.08 / 0.04c |
| 2% Random Loss | RTMP (MediaMTX · Cubic) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 1.2% | 0.01 / 0.01c |
| 2% Random Loss | RTMP (MediaMTX · BBR) | 375 / 375 | 100.0% | 40.3 ms | 194.3 ms | 140 ms | 1 | 1.2% | 0.02 / 0.02c |
| 5% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 34.1 ms | 74.0 ms | 40 ms | 0 | 19.4% | 0.01 / 0.01c |
| 5% Random Loss | WebRTC SFU (LiveKit) | 375 / 375 | 100.0% | 235.5 ms | 436.3 ms | 186 ms | 7 | 14.4% | 0.04 / 0.04c |
| 5% Random Loss | RTMP (MediaMTX · Cubic) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 2.6% | 0.00 / 0.00c |
| 5% Random Loss | RTMP (MediaMTX · BBR) | 373 / 375 | 99.5% | 111.9 ms | 387.1 ms | 247 ms | 9 | 4.0% | 0.01 / 0.02c |
| 10% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 35.7 ms | 75.8 ms | 72 ms | 0 | 31.6% | 0.01 / 0.01c |
| 10% Random Loss | WebRTC SFU (LiveKit) | 373 / 375 | 99.5% | 236.5 ms | 596.6 ms | 160 ms | 6 | 28.7% | 0.05 / 0.05c |
| 10% Random Loss | RTMP (MediaMTX · Cubic) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 2.7% | 0.00 / 0.01c |
| 20% Random Loss | **wavey-rt (Immediate)** | **374 / 375** | **99.7%** | 34.3 ms | 99.1 ms | 69 ms | 0 | 50.1% | 0.01 / 0.01c |
| 20% Random Loss | WebRTC SFU (LiveKit) | 318 / 375 | 84.8% | 315.0 ms | 597.0 ms | 241 ms | 17 | 50.4% | 0.05 / 0.05c |
| 2% GE Burst-4 | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 34.2 ms | 74.3 ms | 75 ms | 0 | 25.4% | 0.01 / 0.01c |
| 2% GE Burst-4 | WebRTC SFU (LiveKit) | 375 / 375 | 100.0% | 49.3 ms | 234.8 ms | 90 ms | 0 | 6.6% | 0.04 / 0.04c |
| 2% GE Burst-4 | RTMP (MediaMTX · Cubic) | 156 / 375 | 41.6% | 3347.3 ms | 7008.0 ms | 2155 ms | 9 | 1.3% | 0.01 / 0.02c |

## 3. Broadcast Mezzanine 4K (`2160p100` · 104.4 Mbit/s)

| Impairment | Protocol | Delivered / 375 | Delivery | p50 Lat | p99 Lat | Max Stall | Freezes | Overhead | Srv/RX CPU |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 0% Clean WAN | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 37.0 ms | 40.3 ms | 5 ms | 0 | 0.0% | 0.04 / 0.03c |
| 0% Clean WAN | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 142.3 ms | 144.1 ms | 3 ms | 0 | 0.0% | 0.05 / 0.03c |
| 0% Clean WAN | WebRTC SFU (LiveKit) | 375 / 375 | 100.0% | 49.5 ms | 64.8 ms | 20 ms | 0 | 0.0% | 0.33 / 0.28c |
| 0% Clean WAN | RTMP (MediaMTX · Cubic) | 375 / 375 | 100.0% | 38.7 ms | 60.8 ms | 30 ms | 0 | 0.0% | 0.13 / 0.07c |
| 1% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 37.3 ms | 40.8 ms | 4 ms | 0 | 8.1% | 0.07 / 0.04c |
| 1% Random Loss | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 142.8 ms | 144.7 ms | 3 ms | 0 | 3.4% | 0.06 / 0.04c |
| 1% Random Loss | WebRTC SFU (LiveKit) | 3 / 375 | 0.8% | 49.8 ms | 50.6 ms | 11539 ms | 3 | 0.0% | 0.36 / 0.32c |
| 1% Random Loss | RTMP (MediaMTX · Cubic) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 0.3% | 0.00 / 0.00c |
| 5% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 39.6 ms | 44.1 ms | 36 ms | 0 | 17.7% | 0.07 / 0.04c |
| 5% Random Loss | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 141.7 ms | 144.4 ms | 3 ms | 0 | 10.7% | 0.07 / 0.04c |
| 5% Random Loss | WebRTC SFU (LiveKit) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 0.0% | 0.36 / 0.34c |
| 5% Random Loss | RTMP (MediaMTX · Cubic) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 0.6% | 0.00 / 0.02c |
| 10% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 37.9 ms | 74.2 ms | 37 ms | 0 | 28.6% | 0.09 / 0.05c |
| 10% Random Loss | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 142.2 ms | 144.8 ms | 3 ms | 0 | 21.2% | 0.08 / 0.05c |
| 10% Random Loss | WebRTC SFU (LiveKit) | 0 / 375 | 0.0% | — | — | 15000 ms | 1 | 0.0% | 0.36 / 0.32c |
| 20% Random Loss | **wavey-rt (Immediate)** | **375 / 375** | **100.0%** | 38.8 ms | 74.4 ms | 37 ms | 0 | 45.9% | 0.11 / 0.05c |
| 20% Random Loss | **wavey-rt (TSBPD 105ms)** | **375 / 375** | **100.0%** | 144.6 ms | 148.9 ms | 6 ms | 0 | 41.5% | 0.10 / 0.06c |

