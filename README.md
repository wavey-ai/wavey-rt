# wavey-rt

`wavey-rt` is a pure-Rust real-time video transport protocol for 4K and 8K contribution and distribution over lossy WAN paths. It combines frame-native headers, SIMD sliding-window RLNC forward error correction, coded ARQ, 1-RTT X25519 encryption, and Connection-ID multipath bonding.

> **Status:** Work in progress. The head-to-head numbers below come from live C `libsrt 1.5.7` (`SRTT_LIVE`), live C `librist 0.2.21` (`RIST_PROFILE_MAIN`, `max_jitter=1ms`), and `wavey-rt` (`wavey-rt-mio::Engine`) running over real UDP sockets through the same impairment proxy (`tools/libsrt-bench`). Live US-UK Linode WAN runs against C SRT, C RIST, and RaptorQ are in progress.

## Live UDP 3-way head-to-head: librist 0.2.21 vs libsrt 1.5.7 vs wavey-rt

All three protocols transmit the same 80 Mbit/s 4K 24fps H.264-profile stream (1,316-byte units, 15 seconds, 358 evaluated frames per cell) over real UDP sockets through an identical delay and seeded packet-loss proxy.

Across all six Set C tight-latency cells (2,148 frames), `wavey-rt` drops **7** frames (0.33%) compared to **540** for C `libsrt 1.5.7` (-98.7%) and **1,989** for C `librist 0.2.21` (-99.6%). Across the four `1.5x RTT` cells (1,432 frames), `wavey-rt` drops **1** frame compared to **442** for `libsrt` and **1,407** for `librist`.

![Real-UDP 3-way Set C total bad frames](docs/charts/set-c-totals-3way.svg)

![Real-UDP 3-way Set C per-cell bad frames](docs/charts/set-c-bad-frames-3way.svg)

| Cell (80 Mbit/s, 24 fps, 15 s) | librist 0.2.21 bad | librist ovh | libsrt 1.5.7 bad | libsrt ovh | wavey-rt bad | wavey-rt ovh | wavey-rt p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| RTT 30 ms, 1% loss, 1.5x (45 ms) | 343 / 358 | 3.1% | 19 / 358 | 2.2% | **0 / 358** | 8.3% | 60.3 ms |
| RTT 30 ms, 5% loss, 1.5x (45 ms) | 358 / 358 | 7.0% | 209 / 358 | 6.6% | **0 / 358** | 22.9% | 60.3 ms |
| RTT 30 ms, 5% loss, 2.5x (75 ms) | 289 / 358 | 7.5% | 80 / 358 | 6.6% | **5 / 358** | 7.8% | 90.3 ms |
| RTT 250 ms, 1% loss, 1.5x (375 ms) | 348 / 358 | 3.2% | 17 / 358 | 2.3% | **0 / 358** | 8.7% | 500.3 ms |
| RTT 250 ms, 5% loss, 1.5x (375 ms) | 358 / 358 | 7.4% | 197 / 358 | 6.8% | **1 / 358** | 21.4% | 500.9 ms |
| RTT 250 ms, 5% loss, 2.5x (625 ms) | 293 / 358 | 7.5% | 18 / 358 | 7.0% | **1 / 358** | 7.9% | 750.3 ms |
| **Total Set C (all 6 cells)** | **1,989 / 2,148** | — | **540 / 2,148** | — | **7 / 2,148** | — | — |
| **Tight 1.5x RTT subtotal (4 cells)** | **1,407 / 1,432** | — | **442 / 1,432** | — | **1 / 1,432** | — | — |

At `2.5x RTT`, `wavey-rt` drops proactive FEC to 0% and runs pure ARQ-first at 7.8% to 7.9% wire overhead, while still cutting bad frames from 98 (`libsrt`) and 582 (`librist`) down to **6**. At `1.5x RTT`, `wavey-rt` activates sliding-window RLNC FEC so lost packets recover in-band before the playout deadline.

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
- `tools/libsrt-bench`: Real-UDP 3-way benchmark harness linking system C `libsrt` and C `librist` against `wavey-rt-mio::Engine`.

## Reproducing benchmarks and tests

```bash
# Live C libsrt vs C librist vs wavey-rt over real UDP sockets (requires libsrt + librist via pkg-config)
BENCH_SECS=15 cargo run --release --manifest-path tools/libsrt-bench/Cargo.toml

# Single-core datapath benchmarks
cargo test --release -p wavey-rt-core --test bench -- --nocapture

# Workspace unit and loopback tests
cargo test --workspace --release
```
