# wavey-rt

`wavey-rt` is a pure-Rust real-time video transport protocol for 4K and 8K contribution and distribution over lossy WAN paths. It combines frame-native headers, SIMD sliding-window RLNC forward error correction, coded ARQ, 1-RTT X25519 encryption, and Connection-ID multipath bonding.

> **Status:** Work in progress. The head-to-head numbers below come from live C `libsrt 1.5.7` (`SRTT_LIVE`) and `wavey-rt` (`wavey-rt-mio::Engine`) running over real UDP sockets through the same impairment proxy (`tools/libsrt-bench`). Live US-UK Linode WAN runs against C SRT, C RIST, and RaptorQ are next.

## Live UDP head-to-head: libsrt 1.5.7 vs wavey-rt

Both protocols transmit the same 80 Mbit/s 4K 24fps H.264-profile stream (1,316-byte units, 15 seconds, 358 evaluated frames per cell) over real UDP sockets through an identical delay and seeded packet-loss proxy.

Across all six Set C tight-latency cells, `wavey-rt` cuts corrupted or dropped frames from **569** (`libsrt 1.5.7`) to **72** (-87.3%). Across the four tightest `1.5x RTT` cells, `wavey-rt` cuts bad frames from **449** to **3** (-99.3%).

![Real-UDP Set C bad frames comparison](docs/charts/set-c-totals-live.svg)

![Real-UDP per-cell bad frames comparison](docs/charts/set-c-bad-frames-live.svg)

| Cell (80 Mbit/s, 24 fps, 15 s) | libsrt 1.5.7 bad frames | libsrt overhead | libsrt p99 | wavey-rt bad frames | wavey-rt overhead | wavey-rt p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| RTT 30 ms, 1% loss, 1.5x (45 ms) | 23 / 358 | 2.25% | 61.0 ms | **2 / 358** | 6.77% | 60.3 ms |
| RTT 30 ms, 5% loss, 1.5x (45 ms) | 239 / 358 | 6.63% | 60.7 ms | **0 / 358** | 25.17% | 60.4 ms |
| RTT 30 ms, 5% loss, 2.5x (75 ms) | 81 / 358 | 6.66% | 90.5 ms | **67 / 358** | 8.03% | 90.3 ms |
| RTT 250 ms, 1% loss, 1.5x (375 ms) | 8 / 358 | 2.31% | 500.7 ms | **0 / 358** | 6.17% | 500.3 ms |
| RTT 250 ms, 5% loss, 1.5x (375 ms) | 179 / 358 | 6.75% | 500.6 ms | **1 / 358** | 23.61% | 500.3 ms |
| RTT 250 ms, 5% loss, 2.5x (625 ms) | 39 / 358 | 6.96% | 750.5 ms | **2 / 358** | 8.11% | 750.4 ms |
| **Total Set C (all 6 cells)** | **569 / 2,148** | — | — | **72 / 2,148** | — | — |
| **Tight 1.5x RTT subtotal (4 cells)** | **449 / 1,432** | — | — | **3 / 1,432** | — | — |

At `2.5x RTT`, `wavey-rt` drops proactive FEC to 0% and runs pure ARQ-first to match SRT wire overhead (8.03% vs 6.66% at 5% loss). At `1.5x RTT`, `wavey-rt` activates sliding-window RLNC FEC so lost packets recover in-band before the playout deadline.

## Single-core datapath throughput

A single CPU core sustains 19.01 Gbit/s end-to-end with AES-128-GCM encryption and 55.9 to 62.4 Gbit/s in clear zero-copy mode on 1,316-byte packets (`wavey-rt-core/tests/bench.rs`, release build). That provides 59x headroom for encrypted 320 Mbit/s 4K and 8K streams on one core.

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
- `tools/libsrt-bench`: Real-UDP head-to-head benchmark harness linking system `libsrt` against `wavey-rt-mio::Engine`.

## Reproducing benchmarks and tests

```bash
# Live C libsrt vs wavey-rt over real UDP sockets (requires libsrt via pkg-config)
BENCH_SECS=15 cargo run --release --manifest-path tools/libsrt-bench/Cargo.toml

# Single-core datapath benchmarks
cargo test --release -p wavey-rt-core --test bench -- --nocapture

# Workspace unit and loopback tests
cargo test --workspace --release
```
