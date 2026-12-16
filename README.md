# wavey-rt

`wavey-rt` is a pure-Rust real-time video transport protocol for 4K and 8K contribution and distribution over lossy WAN paths. It combines frame-native headers, SIMD sliding-window RLNC forward error correction, coded ARQ, 1-RTT X25519 encryption, and Connection-ID multipath bonding.

> **Status:** Work in progress. The numbers below come from release builds of the local datapath benchmark (`wavey-rt-core/tests/bench.rs`) and the 4K 24fps network simulator (`wavey-rt-core/tests/netsim.rs`). Live US-UK Linode WAN benchmarks against C SRT, C RIST, and RaptorQ are in progress.

## Tight-latency 4K broadcast performance

In Set C of the 4K 24fps broadcast simulation (80 Mbit/s, 15 seconds, 358 delivered frames per cell across six tight-latency loss conditions), `wavey-rt` reduces total corrupted or dropped frames from **583** (`libsrt`) to **5**.

![Total Set C bad frames comparison](docs/charts/set-c-totals.svg)

![Set C per-cell bad frames comparison](docs/charts/set-c-bad-frames.svg)

| Cell (80 Mbit/s, 24 fps) | libsrt (sim) | srt-rs (before) | av-rs (lab) | srt-rs (upgraded) | wavey-rt | wavey-rt overhead |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| RTT 30 ms, 1% loss, 1.5x (45 ms) | 25 | 11 | 4 | 1 | **0 / 358** | 5.96% |
| RTT 30 ms, 5% loss, 1.5x (45 ms) | 267 | 144 | 36 | 23 | **1 / 358** | 13.35% |
| RTT 30 ms, 5% loss, 2.5x (75 ms) | 54 | 6 | 0 | 1 | **2 / 358** | 5.64% |
| RTT 250 ms, 1% loss, 1.5x (375 ms) | 12 | 10 | 1 | 1 | **0 / 358** | 3.53% |
| RTT 250 ms, 5% loss, 1.5x (375 ms) | 196 | 143 | 23 | 24 | **1 / 358** | 10.82% |
| RTT 250 ms, 5% loss, 2.5x (625 ms) | 29 | 12 | 2 | 2 | **1 / 358** | 5.66% |
| **Total Set C bad frames** | **583** | **326** | **66** | **52** | **5** | — |

### Additional 4K simulation profiles

| Scenario | Bitrate | Bad frames | Overhead | Playout latency |
| --- | ---: | ---: | ---: | ---: |
| RTT 1 ms, 5% loss, 40 ms budget (frame tails) | 160 Mbit/s | **0 / 118** | 5.34% | p50 = p99 = 40.5 ms |
| RTT 1 ms, 20 ms outage every 2 s, 40 ms budget | 25 Mbit/s | **0 / 190** | 1.84% | p50 = p99 = 40.5 ms |
| RTT 30 ms, 2% Gilbert-Elliott bursts (mean 4), 120 ms | 160 Mbit/s | **0 / 118** | 2.04% | — |
| RTT 1 ms, 0% loss (clean path), 40 ms budget | 320 Mbit/s | **0 / 70** | 0.00% | p50 = p99 = 40.5 ms |
| Set C with AES-128-GCM (RTT 30 ms, 5%, 45 ms) | 80 Mbit/s | **0 / 118** | 13.04% | — |

## Single-core datapath throughput

A single CPU core sustains 19.01 Gbit/s end-to-end with AES-128-GCM encryption and 55.9 to 62.4 Gbit/s in clear zero-copy mode on 1,316-byte packets. That leaves 59x headroom for encrypted 320 Mbit/s 4K and 8K streams on one core.

![Single-core datapath throughput](docs/charts/single-core-throughput.svg)

| Operation (1,316 B packets, release) | Latency | Throughput per core |
| --- | ---: | ---: |
| GF(256) NEON `mul_add` | 26.6–36.9 ns/pkt | 285–396 Gbit/s |
| Sliding-window RLNC encode (`W=32`) | 1.00–1.23 µs/sym | 171–210 Gbit/s effective at 5% FEC |
| Sliding-window RLNC 1-loss decode (`W=32`) | 1.02–1.13 µs/pkt | — |
| Full Session TX + RX (clear, zero-copy) | 168.7–188.4 ns/pkt | 55.9–62.4 Gbit/s |
| Full Session TX + RX (AES-128-GCM) | 553.7 ns/pkt | 19.01 Gbit/s |

## Protocol design

Read the wire and control-law specification in [docs/PROTOCOL.md](docs/PROTOCOL.md).

- **Frame-native 24-byte headers**: Each `SourceData` packet carries `frame_id`, `frag_idx`, `frag_count`, and priority (`Audio > Idr > Ref > NonRef`). The receiver knows the exact frame tail on fragment 0 and detects tail loss immediately.
- **Sliding-window convolutional RLNC**: Systematic source packets transmit with zero block delay. Each coded repair carries a 15-byte metadata prefix so short tail fragments recover their exact length and frame coordinates.
- **O(1) single-loss fast path**: Clean and single-loss windows decode directly. Sparse banded Gaussian elimination runs only across actual burst holes with ARQ domino cascade.
- **Closed-loop hybrid FEC and coded ARQ**: Tight-latency paths (`L < 2.2 x SRTT`) emit adaptive proactive repairs alongside sub-holdoff redundant NAKs. Clean and normal-latency paths default to 0% proactive FEC overhead.
- **1-RTT cryptography**: Ephemeral X25519 key exchange, optional PSK, BLAKE3 key derivation, stateless BLAKE3 retry cookies, and single-pass hardware AES-128-GCM.
- **Connection-ID multipath bonding**: Sessions migrate across IP changes and track per-path RTT, loss, and crystal drift independently.

## Workspace structure

- `wavey-rt-core`: Sans-I/O protocol core (`gf256.rs`, `fec.rs`, `wire.rs`, `crypto.rs`, `path.rs`, `rtt.rs`, `pacer.rs`, `session.rs`).
- `wavey-rt-mio`: Non-blocking `mio` engine with a Feistel-30 O(1) Connection-ID slab, `SO_REUSEPORT` support, and zero-copy packet delivery.
- `wavey-rt`: Multi-shard I/O runtime with lock-free command queues and zero-copy `Arc<[u8]>` frame broadcast.

## Reproducing benchmarks and tests

```bash
# Workspace tests
cargo test --workspace --release

# Single-core datapath benchmarks
cargo test --release -p wavey-rt-core --test bench -- --nocapture

# 4K 24fps broadcast network simulation
cargo test --release -p wavey-rt-core --test netsim -- --nocapture

# Encrypted UDP loopback integration test
cargo test --release -p wavey-rt --test loopback
```
