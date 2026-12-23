# `wavey-rt-blood` (Experimental Pure-Blood Port)

Zero-dependency, 100% safe [Blood](https://github.com/anomalyco/blood) (`0.0.19`) rewrite of `wavey-rt`:
- **Zero external packages, zero C libraries, zero `std.Unsafe`** (`763 KB` native macOS arm64 binary linking only `libSystem.B.dylib`).
- **Safe SIMD GF(2^8):** `gf256.blood` uses `std.simd.u8x16.swizzle` (64B-unrolled 4-way fused `mul_copy_4_slab` / `mul_add_4_slab`, compiling to ARM64 NEON `tbl` + `eor3.16b` with zero inner-loop bounds checks).
- **Sliding-Window RLNC FEC:** `fec.blood` implements `FecEncoder` + `FecDecoder` (O(1) 0-loss / 1-loss fast paths + sparse banded Gaussian elimination & late-ARQ domino cascade).
- **Sans-I/O `Session` & Crypto:** `wire.blood`, `crypto.blood` (X25519 + BLAKE3 KDF/cookies + hardware AES-256-GCM fused `seal_into`), `rtt.blood`, `pacer.blood`, `path.blood`, `session.blood` (flat 64B-aligned SoA ring slabs).
- **Non-blocking UDP Engine:** `engine.blood` (`std.sys.Net` + `std.sys.Poll` `kqueue`/`epoll`, linear `std.os.Fd` ownership).

> **Pre-alpha notice:** Blood `0.0.19` and its `std.crypto` / `std.hash` BLAKE3 modules are early pre-alpha and unaudited — for lab benchmarking and research only, not production use.

## Quick start

```sh
# Install Blood toolchain (~/.blood/bin/blood)
curl -fsSLO https://github.com/anomalyco/blood/raw/HEAD/tools/install/install.sh && sh install.sh
export PATH="$HOME/.blood/bin:$PATH"

# Run all 9 native tests (GF256, RLNC burst + domino cascade, crypto, 10% loss Session, 127.0.0.1 4K encrypted UDP loopback)
cd wavey-rt-blood
blood test --engine native

# Build and run the full benchmark suite (GF256, RLNC, clear/AES-256-GCM Session, UDP loopback, 8x PoolTasks)
blood build wavey_rt.main --opt 3 --lto thin -o /tmp/wavey-rt-blood
/tmp/wavey-rt-blood
```
