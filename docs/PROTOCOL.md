# Wavey-rt transport protocol

## 1. Sessions and delivery

Each session has independent sequence numbers, pacing and recovery.
New sessions expect sequence zero. Set `Session::start_receiver_at` before receiving to join at an agreed sequence.
If an opening fragment arrives late, the receiver holds its successors until recovery or expiry.

The receiver stores consecutive missing sequences as ranges with shared retry deadlines.
Per-range feedback covers at most 2,048 packets.
After a quiet period of at least one recovery budget, a source can restart an empty ring.
The gap must span at least half the ring.
The receiver counts skipped sequences, advances the acknowledgment and clears pending repairs.
Arrivals beyond a busy ring increment `out_of_window`.

Use separate sessions for audio and video to give audio its own place in the engine's rotation.
Fresh media within a session follows sequence order.
Keep each frame's fragment indices consecutive. The receiver uses them to infer missing tails.
The initial tail check waits at least 4 ms. Longer tails above 16 packets can wait until playout.

The engine indexes session deadlines and rotates receivers with pending media.
On Linux it batches up to 64 datagrams per socket call.
Call `poll_deadline` to wait for readiness or the next service time.
The Linux implementation waits on the epoll descriptor with `ppoll` for fractional millisecond waits.
The pacer caps a timed burst at 64 packets. A zero bandwidth limit disables pacing.

## 2. Wire Format (Big-Endian, Fixed 24-Byte Data/Repair Header)

### 2.1 Common Header (16 bytes, authenticated as AEAD AAD)

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|V=1| Type|Flags|    Path ID    |          Payload Len          |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                        Connection ID                          |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                       Sequence Number                         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                    Sender Timestamp (µs)                      |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- `V` (2 bits): Protocol version (`1`).
- `Type` (3 bits):
  - `0` = `SourceData` (systematic media fragment)
  - `1` = `CodedRepair` (sliding-window GF(256) repair symbol)
  - `2` = `Feedback` (cumulative ACK + 64-bit SACK bitmap + NAK ranges + loss/RTT/path telemetry)
  - `3` = `Handshake` (`ClientHello` and `ServerHello`)
  - `4` = `PathProbe` (RTT synchronization)
  - `5` = `Close` (reserved)
- `Flags` (3 bits):
  - On `SourceData`: bit 0 = `retransmitted`, bits 1..2 = `Priority` (`0=NonRef`, `1=Ref`, `2=Idr`, `3=Audio`).
  - On `CodedRepair`: bit 0 = `reactive` (`0=proactive FEC`, `1=coded ARQ`), bit 1 = `has_extra`.
- `Path ID` (8 bits): Logical path index (`0..255`) for multipath bonding and per-path RTT/loss tracking.
- `Payload Len` (16 bits): Plaintext payload byte length (excluding the 24-byte header and optional 16-byte GCM tag).
- `Connection ID` (32 bits): Feistel-permuted session identifier for O(1) demux and IP-independent migration.
- `Sequence Number` (32 bits): Monotonic source-stream sequence number (wraps every 4.29 billion packets — >17 hours at 320 Mbit/s).
- `Sender Timestamp` (32 bits): Sender monotonic microsecond clock (used for TSBPD playout + crystal drift tracking).

### 2.2 `SourceData` Subheader (Bytes 16..24, 8 bytes)

```text
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                           Frame ID                            |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|        Fragment Index         |        Fragment Count         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- `Frame ID` (32 bits): Monotonic application frame number.
- `Fragment Index` (16 bits): Zero-based index of this fragment in the frame (`0..frag_count`).
- `Fragment Count` (16 bits): Total fragments in this frame (`>= 1`). Allows immediate tail-loss detection without waiting for the next frame.

### 2.3 `CodedRepair` Subheader (Bytes 16..24, 8 bytes)

```text
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                      Window Base Sequence                     |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|         Window Length         |         Coding Seed           |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- `Window Base Sequence` (32 bits): First `SourceData` sequence covered by this linear combination.
- `Window Length` (16 bits): Number of consecutive source packets `W` (`1..=256`) combined into this symbol.
- `Coding Seed` (16 bits): Seed for deterministic splitmix/xorshift generation of non-zero GF(256) coefficients `c_0..c_{W-1}` over `GF(2^8)` (primitive polynomial `0x11D`).
Each symbol carries a 15-byte coded metadata prefix followed by the coded media bytes.
The prefix contains the payload length, frame ID, fragment index, count, timestamp and flags in big-endian order.
At emission the sender removes acknowledged leading packets and regenerates the coefficients for the remaining window.
The sender skips empty windows and any window with a missing source.
The decoder checks the recovered length, flags and fragment geometry before delivery.

## 3. Recovery and pacing

The adaptive sender uses the peer's loss and burst estimates.
For immediate video, a 10% loss estimate with single-packet bursts gives 28.8% proactive repairs.
Above 10%, the sender takes the higher of that floor with its burst adjustment and the high-loss formula.
The ceiling is 160 repairs per 100 originals. See `Session::target_proactive_fec_ppm` for each preset.

The receiver sends feedback after 64 packets or at 10 ms intervals during traffic.
It keeps sending between video frames for up to 50 ms after the most recent insertion.
Outstanding gaps or new data can extend that period.
A retransmission can restart feedback after an idle interval.

## 4. Connection setup and encryption

`Engine::connect` sends a client hello. The listener replies with a server hello.
Both ends check the maximum payload, delivery mode, FEC enablement and encryption setting.
Both use the larger requested latency in microseconds.
The caller retries every 50 ms. Set an application timeout for peers that fail to reply.
`Engine::add_session` creates a static session and skips these checks.

The 76-byte hello body retains the original field layout.
Byte 0 selects timed delivery (0) or immediate delivery (1). Bytes 1 through 31 are reserved.
Bytes 32 through 63 hold a keyed BLAKE3 tag for encrypted sessions.
The tag covers the common header and hello body with the tag field zeroed.
The sender derives its confirmation key from both configured directional keys, transmit key first.
The receiver verifies with the reverse ordering.
The final fields carry latency, payload limit, capability bits and the sender's connection ID.

Provision matching directional keys through `SessionConfig::crypto` before connecting, or
establish them via the wire-compatible 3-layer NIST post-quantum `crypto` helpers (shared
identically across Rust `wavey-rt-core` and pure Blood `wavey-rt-blood`):

- **Layer 1 — Ephemeral Confidentiality:** Hybrid **X25519 + NIST FIPS 203 ML-KEM-768** + optional
  PSK mixed via `BLAKE3::derive_key("wavey-rt v1 x25519+mlkem768 aes256")` (ClientHello 1,276 B,
  ServerHello 1,180 B — both fit inside a 1,280 B IPv6 MTU).
- **Layer 2 — Handshake Authentication:** **NIST FIPS 204 ML-DSA-65** (`IdentityKeypair` /
  `IdentityPublicKey`, 1,952 B pk, 3,309 B sig) signs the 64-byte canonical BLAKE3 handshake
  transcript (`"wavey-rt v1 ml-dsa-65 handshake transcript"` over
  `client_x25519 || client_mlkem_ek || server_x25519 || mlkem_ct`, context
  `"wavey-rt-v1-handshake"`), preventing active MITM attacks without shared PSKs.
- **Layer 3 — Root-of-Trust Key Certification:** **NIST FIPS 205 SLH-DSA-SHA2-128s**
  (`RootCaKeypair` / `RootCaPublicKey` / `IdentityCert`, 32 B root pk, 7,856 B sig) signs
  `subject_ml_dsa65_pk[1952] || not_before_be[8] || not_after_be[8]` with context
  `"wavey-rt-v1-identity-cert"`, anchoring peer identity keys to a conservative hash-based root
  with zero lattice assumptions.
- **Stateless Retry Cookies:** Keyed BLAKE3 over `[4|6, ip_bytes, port_be, client_pubkey, bucket_be]`
  validated in constant time across the current and previous minute buckets.

Clear sessions accept packets from configured path addresses. An encrypted session moves a path to
a new address only for the newest authentic media, repair or feedback datagram on that path. It
remembers the sequence numbers that have arrived, per path and packet type (4,096 behind the newest
by default), and a repeated or older datagram moves no address and feeds no clock. A path probe is
not authenticated: an encrypted session uses one only while it agrees with the round trips the
session has measured itself.

**AES-256-GCM** (128-bit post-quantum symmetric security) uses a 12-byte nonce containing
destination connection ID, sequence, packet type, zero epoch, path ID and a zero byte.
The header supplies the associated data. Source retransmissions clear the retry flag for authentication.
Use fresh keys for each session and rotate before any sequence counter wraps.
Upgrade both endpoints together for immediate delivery, encrypted hellos and encrypted secondary paths.
