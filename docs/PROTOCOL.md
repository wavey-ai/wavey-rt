# Wavey-rt transport protocol

## 1. Sessions and delivery

Each session has independent sequence numbers, pacing and recovery.
New sessions expect sequence zero. Set `Session::start_receiver_at` before receiving to join at an agreed sequence.
If an opening fragment arrives late, the receiver holds its successors until recovery or expiry.

The receiver stores consecutive missing sequences as ranges with shared retry deadlines.
Per-range feedback covers at most 2,048 packets.
After a quiet period of at least one recovery budget, a source can restart an empty ring.
The gap must span at least half the ring.
A clock step to an earlier local time counts as a quiet period. See section 1.1.
The receiver counts skipped sequences, advances the acknowledgment and clears pending repairs.
With ordered delivery, the window then starts at the new packet.
With unordered delivery, it starts half a ring before that packet, so the receiver can still repair the newest packets.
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

### 1.1 Clocks and clock steps

The application gives the session its local time in microseconds as `now_us`.
Use a monotonic clock. The clock can stop while the host sleeps.

The receiver compares its clock with the sender timestamp of each packet that it accepts.
A difference of 500 ms or more from the current time base is a clock step.

- An early packet moves the time base at once. A receiver that slept sees early packets.
- Late packets move the time base after at least 4 packets and 500 ms. A sender that slept causes late packets.
- The new time base follows the least late packet of the last 100 ms of that run.
- In the first 16 frames and after the first step, a packet that is 50 ms early also moves the time base.

The time base follows a smaller change at 250 µs each second.
Until then, repair deadlines use the earliest packet of the last 100 ms:

- With unordered or immediate delivery, when the change is larger than the jitter by a quarter of the recovery budget.
- With timed delivery, when the packets arrive after their playout time.
- For a later time, after 4 packets or for a clock step.

Late packets can also come from a queue in the network.
Timed delivery releases late packets at once until the time base moves.
Only accepted packets can cause a step, so a replayed packet cannot.

The receiver unwraps the 32-bit timestamp against its own clock.
A pause can thus be longer than 35.8 minutes, which is half of the timestamp range.

### 1.2 Unordered delivery

Set `SessionConfig::unordered_delivery` on the receiver. The default is `false`.
The sender needs no setting for it, and the handshake does not carry it.

The receiver then delivers each packet once, as soon as it arrives or is repaired.
Each packet has its sequence number and its sender timestamp.
Later packets do not wait for a gap.

Each missing packet has its own deadline, `latency_us` after its send time.
The receiver estimates that send time from the packets around the gap.

- Single-packet frames have even intervals between the two received packets, if the average interval is a quarter of the recovery budget or less.
- The average includes the packets of all streams of the session. Several streams can send at the same time.
- Fragments have the send time of their frame.
- After a pause in the stream, missing packets belong to the part after the pause.
- Where the send time is unknown, the receiver uses the time of the packet after the gap.

The receiver requests only packets that can arrive before their deadline.
It gives up a packet at the deadline and reports it through `Session::pop_given_up`.
Each report is a range of sequence numbers. `SessionStats::pkts_dropped` counts the packets.
A copy that arrives after the report goes only to the FEC decoder.
`Session::on_timer` and `Session::recv_packet_with` find the deadlines that have passed.
A repair that arrives before that call counts as received, also when its deadline has passed.

The receiver finds a missing packet when a later packet or a `Close` arrives.
The packets that a `Close` shows have the full recovery budget from its arrival.
A false fragment count or `End Sequence` can show one receive window of missing packets at most.
If the last packets of a stream are lost and no `Close` arrives, no report follows.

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
  - `5` = `Close` (reason and end of the stream, section 2.4)
- `Flags` (3 bits):
  - On `SourceData`: bit 0 = `retransmitted`, bits 1..2 = `Priority` (`0=NonRef`, `1=Ref`, `2=Idr`, `3=Audio`).
  - On `CodedRepair`: bit 0 = `reactive` (`0=proactive FEC`, `1=coded ARQ`), bit 1 = `has_extra`.
  - On `Close`: bit 0 = `reply`.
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

### 2.4 `Close` Body (Bytes 16..24, 8 bytes)

```text
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|            Reason             |           Reserved            |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                         End Sequence                          |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- `Reason` (16 bits): `0` = normal, `1` = going away, `2` = unauthorized, `3` = timeout. Codes from `256` belong to the application.
- `Reserved` (16 bits): Zero. The receiver ignores the value.
- `End Sequence` (32 bits): Sequence number after the last source packet of the sender.

`Payload Len` is 8 and covers the body, which AES-256-GCM encrypts in an encrypted session.
The 16-byte common header supplies the associated data.
`Close` packets have their own sequence counter, which starts at 1.
A receiver accepts a longer body and ignores the added bytes. It rejects a shorter body.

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
The caller repeats its hello after 50, 100, 200 and 400 ms, and then every 800 ms. `Lifecycle::connect_timeout` ends a dial that gets no reply. See section 8.1.
The caller ignores a server hello with a wrong length, wrong settings or a wrong connection ID, and keeps its key pair.
Outside a room, the hybrid handshake has no authentication. The first complete server hello gives the keys, also when an attacker sent it.
In a room, the caller also examines the proof of section 7.1.
`Engine::add_session` creates a static session and skips these checks.

The 76-byte hello body retains the original field layout. The next lines describe sessions with configured keys.
In the hybrid handshake, bytes 0 through 31 hold the X25519 key, byte 32 holds the delivery mode, and bytes 33 through 63 are zero.
Section 7 gives a use to those zero bytes.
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
  ServerHello 1,180 B of UDP payload). The IP packet of a ClientHello has 1,304 B on IPv4 and
  1,324 B on IPv6. The path must carry that size, or fragments of it.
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

Clear sessions accept packets from configured path addresses. An encrypted session updates an
address when an authenticated media, repair, feedback or close packet arrives from a new one.
The packet must be the newest one of its type, so a recorded packet cannot move the address.

An attacker with a faster path can copy a packet, and the copy can arrive first from another address.
Three rules limit the effect:

- The packet itself then arrives from the earlier address and moves the path back. This is possible for 3 s after the change.
- A packet that arrives after its copy shows that somebody copies the packets. From then on, the path moves only when its address has sent nothing new for 500 ms.
- The send time of a packet shows if it is new. A recorded packet does not hold an address.

An attacker can still take the path in two cases, if each copy arrives before its packet.
In the first case, the copies start with the ClientHello. In the second case, the address of the peer changes during the attack.
The peer then receives nothing, and its session ends at the idle limit of section 8.1.

**AES-256-GCM** (128-bit post-quantum symmetric security) uses a 12-byte nonce containing
destination connection ID, sequence, packet type, zero epoch, path ID and a zero byte.
The header supplies the associated data. Source retransmissions clear the retry flag for authentication.
Use fresh keys for each session and rotate before any sequence counter wraps.
The handshake with ML-KEM-768 makes fresh keys. The application supplies the configured keys of `SessionConfig::crypto`.

A listener with configured keys gives the same keys to each of its sessions. Its connection IDs keep the nonces different.
An engine uses each connection ID once, for as many as 2^30 sessions.
Two callers can have the same connection ID, and so can an engine that starts again.
Use one caller for each pair of configured keys, and supply new keys when either engine starts again.

Upgrade both endpoints together for immediate delivery, encrypted hellos and encrypted secondary paths.

## 5. Session close

`Session::close` closes a session with a reason. Either endpoint can call it.

1. The session refuses new media from the call on.
2. It sends the media that is queued, for `latency_us` at most. In a close, a latency of more than 10 s counts as 10 s.
3. It sends a `Close`, and sends it again until a reply arrives. The limit is 5 copies.
4. The peer reports the closed state and the reason, and sends a `Close` with the `reply` flag.

The interval between copies is the smoothed RTT plus four times its variation, from 20 ms to 250 ms.
The peer discards its own queued media and its retransmission buffer.
It continues to deliver and repair the media of the closing endpoint for up to `latency_us`.
With unordered delivery, it reports the packets that are still missing after that time.
The close is complete when the application has read the reports, or 1 s later.
A peer that receives none of the 5 copies ends the session with its idle timeout. See section 8.1.

`Session::closed` gives the origin, the reason and the time.
Service the session until `Session::is_close_complete` returns true, and then remove it.
If both endpoints close at the same time, each one keeps its own reason.

An encrypted session ignores a `Close` that fails authentication, and a replayed `Close`.
A cleartext session has no protection against a forged `Close`.
Use new keys for each session. A recorded `Close` also ends a later session that has the same keys and the same connection IDs.

Revision `51cda64` and the Blood port accept a `Close` packet and ignore it.
Such a peer continues to send until its application stops it.
The endpoint that closed still delivers and acknowledges that media while the application services it.

## 6. Health figures

`Session::stats` returns these figures with its counters.

- `srtt_us`, `rttvar_us`: Smoothed RTT and its variation. They hold defaults until `rtt_measured` is true.
- `rtt_last_us`, `rtt_min_us`: Newest and smallest RTT sample.
- `pkts_lost`: Packets whose original did not arrive in time. This is the sum of the next three counters.
- `pkts_fec_recovered`, `pkts_rexmit_recovered`: Packets that a repair symbol or a retransmission replaced.
- `pkts_dropped`: Packets that the receiver gave up.
- `last_authenticated_rx_us`: Local time of the newest packet that proves that the peer is alive.

`SourceData`, `CodedRepair`, `Feedback` and `Close` update `last_authenticated_rx_us` after their tag passes.
Replayed packets and `PathProbe` packets have no effect on it. `PathProbe` has no tag.
In a cleartext session, each new packet that passes the format checks updates it.
The value stays the same while the peer sends nothing, so compare it with the interval of the media or of the keepalives.

An endpoint that only receives takes RTT samples from `PathProbe` and from retransmissions.
Treat its RTT as a measurement for display and tuning. An attacker can change it.

## 7. Room key

A room is a group of nodes that share two keys. `Engine::set_room` puts an engine into a room.
Without a room, all handshake bytes are equal to revision `51cda64`.

The application supplies both keys of 32 bytes in `RoomKeys`:

- `psk` is an input of the key derivation of the hybrid handshake.
- `hello` proves in each hello that the sender is a member of the room.

All nodes of a room use `RoomKeys::session_config`: the settings of `mesh_audio`, a `max_payload` of 1,176 and no bandwidth limit.
The handshake makes the session keys. The engine ignores `SessionConfig::crypto` in a room.

### 7.1 Hello proof

A ClientHello and a ServerHello of a room use the zero bytes of the hybrid hello. The offsets count from the start of the datagram.

| Offset | Bytes | Value |
|---|---|---|
| 48 | 1 | Delivery mode |
| 49 | 1 | Hello version, `1` |
| 50 | 6 | Zero |
| 56 | 24 | Proof |

The proof is the first 24 bytes of a keyed BLAKE3 hash with the `hello` key.
The hash covers the complete datagram with the proof bytes set to zero.
The sender calculates it for each transmission. The receiver compares it in constant time.

### 7.2 REJECT

REJECT is a datagram of 24 bytes. Its first two bits are `11`, so no other packet of this protocol starts in that way.

| Offset | Bytes | Value |
|---|---|---|
| 0 | 1 | `0xC1` |
| 1 | 1 | Reason: `1` = version, `2` = full |
| 2 | 1 | Lowest hello version of the listener |
| 3 | 1 | Highest hello version of the listener |
| 4 | 4 | Connection ID from the ClientHello |
| 8 | 16 | MAC |

The MAC is the first 16 bytes of a keyed BLAKE3 hash with the `hello` key.
The hash covers bytes 0 through 7 and then the X25519 key of the ClientHello.
A caller accepts REJECT for a dial that is not open, when the MAC is correct and the source is the address of the dial.
It then stops the dial. REJECT with reason 2 can arrive after the ServerHello.
A node ignores REJECT for a dial that has the keys of a hello of the peer. See section 7.5.

### 7.3 Listener checks

The listener does these checks in this order.

1. The length of the datagram and the payload length are correct.
2. The proof is correct. If not, the listener discards the hello and sends nothing.
3. The X25519 key belongs to a dial of this node. The listener then discards the hello, which came back to its sender.
4. The version is known. If not, the listener sends REJECT with reason 1.
5. The payload limit, FEC and delivery mode are equal. If not, the listener discards the hello.
6. A session with the same X25519 key and the same peer connection ID exists. The listener then sends its ServerHello again, to the source of this hello.
7. The number of open sessions is at `max_links`. The listener then sends REJECT with reason 2.
8. The listener remembers the X25519 key of the hello. It then discards the hello as a recorded one.
9. The listener has no place for a new session. It then discards the hello and does not remember it, so the next hello of the caller is valid.
10. The number of accepted sessions without an authenticated packet is at its limit. The listener then removes one of them.
11. The listener remembers the X25519 key, makes the session keys and sends the ServerHello.

In check 6, the address must also be equal after the first authenticated packet of the caller.
Before that packet, the address of the caller can change, and a copy of the hello can arrive first from another address.
The first authenticated packet sets the address of the session.

The memory holds the newest 16,384 keys, and it includes the keys of the dials of this node.
The number of open sessions includes dials. It excludes sessions that are not open or that one end closed.
The limit of check 10 is the larger value of 8 and `max_links`.
The listener removes the oldest session of the source that has the most of them. A source is an IPv4 address or an IPv6 network of 64 bits.

Each of these sessions keeps its place for 200 ms, so that the first packet of a correct caller can arrive.
The listener has no place in check 9 when the limit is reached and all of them are newer.
It also has no place after 8 new sessions in 5 ms. The calculation of the keys delays the media of the other sessions.
`Engine::hello_stats` counts the result of each hello.

An attacker can delay a new session with recorded hellos. Each hello of the caller can take a free place.
A dial of 3 s sends its hello at 0, 50, 150, 350, 750, 1,550 and 2,350 ms.
With 16 places of 200 ms, 80 recorded hellos each second keep all places in use, and each recorded hello is valid once.
On a path with a round trip of more than 200 ms, such a flood can end a dial.

This table is a test on loopback with 40 dials for each rate. The longest dial in the first row had 351 ms.

| Recorded hellos each second | Dials that opened |
|---|---|
| 160 | 40 |
| 320 | 31 |
| 640 | 13 |

The listener does check 7 again when the first authenticated packet of a caller arrives.
If the node is full, the listener sends REJECT with reason 2 and removes the session.

### 7.4 Key confirmation

A session opens when an authenticated packet of the peer arrives. That packet proves that the peer has the transport key.
A `Feedback` packet without NAK ranges serves this purpose.

1. The caller sends one when it has the keys. It repeats the packet and its ClientHello after 50, 100, 200 and 400 ms, and then every 800 ms, until the session opens.
2. The session of the listener opens when that packet arrives.
3. The listener then sends four copies at intervals of 50 ms, and one more for each repeated ClientHello.
4. The session of the caller opens when the first of them arrives.

An open session at the caller thus shows an open session at the listener. The caller needs two round trips.
A listener that closes the session before step 2 sends a `Close` in place of the copies.
The caller then reports `ClosedByPeer` without `Connected`.

The engine holds media until the session opens.
A dial fails after 3 s. The listener removes an accepted session after 2 s without an authenticated packet.
A caller that has the keys then sends a `Close` with the reason timeout, because the session of the listener can be open.

The proof and the keys show that the peer is a member of the room. They do not show which member it is.
Different `hello` keys give `NoAnswer` at the caller and `WrongKey` at the listener.
Different `psk` values give `Unauthenticated` at both ends.

### 7.5 Two dials at the same time

Two nodes of a room can dial each other at the same time. The result is one session.
The dial with the larger connection ID gives its keys.

- The node with the smaller connection ID answers the hello of the peer with the keys of its own dial.
- The node with the larger connection ID ignores the hello of the peer.

The hello of the peer shows that the path is open. The node with the larger connection ID then repeats its own hello 50 ms after its last one, and its intervals start again.
The node that answers has the part of the listener in section 7.4, so its end opens first.

Both applications keep the connection ID that `connect` returned. Both nodes can do this without a listener.
If the hello of the peer arrived in the 3 s before the dial, `connect` returns the connection ID of that session.
That session has the settings of the listener.

If the peer has sent no authenticated packet, that hello can be a recorded one. `connect` then also sends a hello with new keys for that session.
A correct answer replaces the earlier keys. A dial that has an answer of the peer ignores other hellos.

A dial that answered one hello also answers a different one that arrives at least 200 ms later. In that time, a different hello gets no answer and stays valid.
With 15 recorded hellos from the address of the peer, an attacker can thus delay such a dial until its limit of 3 s.
The rule needs the same address in both directions: the hello must come from the address that the node dials.

Outside a room, two dials give two sessions, as in revision `51cda64`. The hello has no field that announces the rule to an older peer.

## 8. Engine sessions

### 8.1 Events and time limits

`Engine::next_event` reports the life of each session.

| Event | Meaning |
|---|---|
| `Accepted` | A listener made a session for a caller. |
| `Connected` | The session is open. In a room, a dial is then open at both ends, unless it answered the hello of the peer. |
| `Refused` | REJECT ended the dial. |
| `ConnectFailed` | The session did not open: no answer, no authenticated packet, or a full listener. |
| `PeerLost` | No authenticated packet arrived for `idle_timeout`. |
| `ClosedByPeer` | The peer closed the session. The event has the reason. |
| `SendFailed` | The socket did not accept datagrams for this peer. |
| `HelloRefused` | A listener refused or ignored a hello. |
| `Closed` | The engine removed the session. This is its last event. |

A dial that answered the hello of the peer opens as the session of a listener does. See section 7.5.
The peer opens its end when the next packet arrives. If all packets to the peer are lost, that end does not open.
An application that needs an open session at both ends waits for a message of the peer.

Outside a room, an accepted session can send at once. Its `Connected` event follows with the first authenticated packet.
The engine keeps 16,384 unread events and discards the oldest ones above that number.
It keeps 1,024 unread `HelloRefused` and `SendFailed` events and discards the new ones above that number.
A discarded `ClosedByPeer` counts as read.
`close` and `connect` can also make an event. `Engine::next_timeout` is then zero until the application reads it.

`Engine::set_lifecycle` sets three limits. All are off by default. In a room, a dial has a limit of 3 s by default.

- `connect_timeout` ends a dial that did not open.
- `idle_timeout` ends an open session without a new authenticated packet. Set it above the keepalive interval of the peer.
- `keepalive` sends a `Feedback` packet when the engine sent nothing to the peer for that time.

A keepalive is a normal `Feedback` packet, so revision `51cda64` accepts it. It gives no RTT sample when the session received no media.
It also keeps a NAT mapping open, and an encrypted peer learns a new address from it.

In a room, the send times of the packets have a second limit. An attacker can hold packets and deliver them after the peer left.
The send times in such packets advance more slowly than the clock of the receiver.
The engine keeps a time for each session. When the send times advance, it moves that time by four times the advance, up to the present.
The session ends when that time is `2 * idle_timeout` in the past.
Packets with send times over 1 s thus extend a session by 4 s plus `2 * idle_timeout` at most.
A sleep of either computer stops its clock. A sleep that is shorter than `idle_timeout` does not end a session.

`Engine::close` closes a session as section 5 describes. The engine removes the session when the close is complete.
After a close by the peer, the engine waits until the application reads `ClosedByPeer` and the media that arrived before.
The limit for both cases is twice the recovery budget plus 2 s. A budget of more than 10 s counts as 10 s.
An application that reads no events keeps the closed session until it calls `remove_session`.
The limit for sessions in section 8.3 also applies to accepted sessions that are closed. The engine removes the oldest one above it.

Two sessions end at once and without a `Close`: a dial without an answer, and an accepted session with configured keys before the first authenticated packet.
A recorded hello can give the second one the keys and the connection ID of an earlier session. A packet would then repeat a nonce.
The engine sends no keepalive on such a session.

A listener of `set_single_listener` keeps the place of its session until the engine removes the session.
`MeshRelay` keeps it until `reset_upstream`, so the media of two origins cannot mix.

### 8.2 Socket and other datagrams

`Engine::from_socket` uses a UDP socket that the application bound. `Engine::local_addr` and `Engine::peer` give the addresses.

`Engine::send_raw` sends a datagram of the application on the same socket, for example STUN or a hole-punch packet.
`Engine::next_raw` returns datagrams that do not start with the bits `01`. `Engine::set_raw_capacity` sets the length of that queue.
The default length is 0, and the engine then discards such datagrams. In a room, the engine keeps datagrams of 24 bytes that start with `0xC1`.

### 8.3 Listener limits

`Engine::set_listen_limits` limits the accepted sessions without an authenticated packet, their life, and the new sessions of each source address.
All limits are off outside a room. In a room, the defaults are the limit of section 7.3 and 2 s. The source limit is off.
One IPv6 source is a network of 64 bits. A copy of a hello that has a session is always answered.
In a room, the source check follows check 9 of section 7.3. The limit of check 9 has no setting.

Outside a room, a caller sends its first authenticated packet with its first media or keepalive.
Set the life of such a session above that time.

### 8.4 Errors and fairness

Each call of `Engine::service` serves all sessions, also after an error.

- A send error belongs to its peer. `Engine::take_send_errors` gives the number and the newest kind, and `SendFailed` reports it once per second at most.
- `service` returns `Ok` for such an error in a room, and after `set_send_errors_as_events(true)`. In the default mode it returns the first error after the pass.
- An error of the socket is always a result of `service`.
- After repeated receive errors, the engine reads again after 10 ms. `Engine::next_timeout` includes that time.
- When the queue of an outgoing interface is full, only the packets to that destination wait. The engine tries again after 1 ms.
