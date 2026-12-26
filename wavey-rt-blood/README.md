# `wavey-rt-blood` (Parallel Pure-Blood Implementation on `main`)

Zero-dependency, 100% safe [Blood](https://github.com/anomalyco/blood) (`0.0.19`) parallel implementation of `wavey-rt` living side-by-side with the production Rust workspace on `main`:

- **Zero third-party packages, zero C libraries, zero `std.Unsafe`** (declaring only 5 libc socket symbols in `package.blood` and consuming our own pure-Blood NIST PQC suite — [`wavey-ai/ml-kem-blood@v0.2.0`](https://github.com/wavey-ai/ml-kem-blood), [`wavey-ai/ml-dsa-blood@v0.1.0`](https://github.com/wavey-ai/ml-dsa-blood), and [`wavey-ai/slh-dsa-blood@v0.1.0`](https://github.com/wavey-ai/slh-dsa-blood) — each locked by BLAKE3 hash with `caps: [.Random]`).
- **Safe SIMD GF(2^8):** `gf256.blood` uses 4-way single-pass 256-bit AVX2 `u8x32` / 128-bit NEON `u8x16` swizzles (`mul_copy_4_slab` / `mul_add_4_slab`, 13 live YMM registers on x86-64, zero inner-loop bounds checks).
- **Sliding-Window RLNC FEC:** `fec.blood` implements `FecEncoder` + `FecDecoder` (O(1) 0-loss / 1-loss fast paths + sparse banded Gaussian elimination & late-ARQ domino cascade).
- **Sans-I/O `Session` & 3-Layer NIST PQC Crypto:** `wire.blood`, `crypto.blood` (hybrid X25519 + FIPS 203 ML-KEM-768 key exchange + FIPS 204 ML-DSA-65 handshake transcript auth + FIPS 205 SLH-DSA-SHA2-128s offline root-CA identity certification + BLAKE3 KDF/IPv4+IPv6 cookies + fused `AesGcmKey.seal_into`/`open_into` + `ct_eq_fixed` + `Wipe`/`SecretStruct` redaction and volatile zeroization), `rtt.blood`, `pacer.blood`, `path.blood`, `session.blood` (lazy per-direction `SlabRing::prealloc(4)` chunk pools).
- **Pure `io_uring` Linux WAN Harness, 4-Engine Fanout Lab & Non-blocking UDP Engine:** `engine.blood` (`std.sys.Net` + `std.sys.Poll`), `wan_lab.blood` (`std.sys.Uring.open_dgram`, zero-copy `buf_view`, inline `UDP_SEGMENT` GSO, `push_send_range`, `push_send_to`, `push_recvmsg_mshot`), and `fanout_lab.blood` (`server-uring` sharded `io_uring` + `Shared<FanoutBatch>` and `server-pool` `PoolTasks` dynamic chunk work-stealing).

> **Pre-alpha notice:** Blood `0.0.19` and its `std.crypto` / `std.hash` BLAKE3 modules are early pre-alpha and **unaudited — do not use in production**. Use the Rust workspace (`wavey-rt-core`, `wavey-rt-mio`, `wavey-rt`) for production deployments; its cryptography has not been audited either ([what it was tested against](../docs/crypto-dependencies.md)). Our standalone pure-Blood NIST PQC suite (running on stock `blood 0.0.19`) is published at [`wavey-ai/ml-kem-blood`](https://github.com/wavey-ai/ml-kem-blood), [`wavey-ai/ml-dsa-blood`](https://github.com/wavey-ai/ml-dsa-blood), and [`wavey-ai/slh-dsa-blood`](https://github.com/wavey-ai/slh-dsa-blood).

## Reports & Verbatim Evidence Logs

> **These reports are of 23 December 2026 and earlier.** Since 25 December the Rust version uses less CPU than this one: on average 20% serving 256 to 2,048 viewers, 21% point to point. See [where things stand](../README.md#where-things-stand-26-december-2026).

- **4-Engine `256 → 2,048`-Viewer Fanout & Work-Stealing Shootout (`mio` vs. `tokio` vs. `blood-uring` vs. `blood-pool`, 102 runs):** [`lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md`](lab-results/fanout-concurrency-2026-12-23/FANOUT-CONCURRENCY-REPORT.md) (`blood-uring` `-8.51%` vs `rust-mio` / `-20.17%` vs `rust-tokio`, `8/8` wins; `blood-pool` `-15.50%` vs `rust-tokio`, `8/8` wins, `3.5–7.0×` fewer vol_ctx)
- **Final 12×5 (120-run) Real-WAN Shootout vs. Fair-Rust (Iters 5–10):** [`lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md`](lab-results/beat-rust-2026-12-23/BEAT-RUST-REPORT.md) (10–0–2 workload medians, `-4.39%` aggregate CPU, `12/12` RX RSS wins up to `-60.8%` TX RSS, `4/4` encrypted WAN cross-interop)
- **Earlier Iterations 0–4 Lab Analysis (Stock `0.0.19` → HW/Kernel I/O Fixes):** [`LAB-LOG.md`](LAB-LOG.md)
- **Raw JSON & Text Evidence:** [`lab-results/`](lab-results/), [`lab-results/beat-rust-2026-12-23/`](lab-results/beat-rust-2026-12-23/), and [`lab-results/fanout-concurrency-2026-12-23/`](lab-results/fanout-concurrency-2026-12-23/)

## Quick start

Building `wavey-rt-blood` with the full `io_uring` + `UdpBatch` + `open_into` stdlib features requires sealing `BLOOD_STD_STORE` from [`wavey-ai/blood@perf/wavey-rt-beat-rust`](https://github.com/wavey-ai/blood/tree/perf/wavey-rt-beat-rust):

```sh
# Seal std-store from wavey-ai/blood@perf/wavey-rt-beat-rust
(cd /path/to/blood && blood build --std-store /tmp/wavey-std-store)
export BLOOD_STD_STORE=/tmp/wavey-std-store

# Run all 12 native tests (GF256, RLNC burst + domino cascade, crypto, 10% loss Session, 127.0.0.1 4K encrypted UDP loopback)
cd wavey-rt-blood
blood test --engine native

# Run the 12-case 4K sans-I/O netsim parity benchmark
blood build wavey_rt.netsim_main --release --opt 3 --lto thin -o /tmp/wavey-rt-blood-netsim
/tmp/wavey-rt-blood-netsim

# Run the local benchmark suite (GF256, RLNC, clear/AES-256-GCM Session, UDP loopback, 8x PoolTasks)
blood build wavey_rt.main --release --opt 3 --lto thin -o /tmp/wavey-rt-blood
/tmp/wavey-rt-blood
```

### Blood 0.0.23

The same sources build and pass their tests with Blood `0.0.23`; nothing in this folder had to change. The library does: a release seals only its own library sources, so `0.0.23` needs our library commits on top of tag `v0.0.23` (branch `wip/std-0.0.23`, head `3202d133`, not pushed yet), not `perf/wavey-rt-beat-rust`, which belongs to `0.0.22` and older.

- `AesGcmKey.open_into` had to follow `0.0.23`'s AES-GCM key, which now keeps the powers of the GHASH key.
- `0.0.23` keeps its caches in `~/.cache/blood/v1`, no longer in `.blood` beside the sources, and even `blood --version` writes a file there.
- The pool server (`server-pool`) wakes the runtime's helper thread as it queues work, about 500 times a second with 256 viewers. That costs it about 14% more CPU time (6 to 7% more cycles) than with our `0.0.22` library on a Zen 3 machine. It is upstream's change `178ae9ab` in `std/rt/sync.blood`, not ours; our `0.0.22` library is based on an older commit and does not have it. With the old condition put back the difference is gone. The io_uring servers do not use the pool.
- Blood compiles for `x86-64-v3` unless `BLOOD_CPU` names another CPU. Set `BLOOD_CPU=native` for the build of the program only: `blood build --std-store` refuses to work with it. On Zen 3 it gave no clear gain (512 viewers 3.6% fewer cycles; 256 viewers and single streams no measurable difference). It has not been tried on a CPU with AVX-512.
