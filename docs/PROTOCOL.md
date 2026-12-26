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

Where these repairs go within a frame is the sender's choice, and a receiver takes them in any order.
By default (`RepairTiming::Spread`) one leaves as soon as the rate calls for it, so some leave in the middle of a frame and cannot mend a loss behind them.
From a reported loss of 12% on, with immediate delivery, the repairs of a frame's last packets, half of `fec_window`, leave behind the frame with `Spread` too. There are about as many as before. Behind a frame longer than `fec_window` they also cover the packets they were kept back for, 72 instead of 48 if that is `fec_window`; without that a few frames in a thousand waited a round trip longer. Measured on real sockets with 256 viewers, 15% loss for half of them (each loss made the next one more likely, by 25%), 48 packets a frame and a round trip of 90 ms (40 pairs of runs of 8 seconds, EPYC 9845, 26 December 2026): of the frames of those viewers 5.6% and not 8.5% came more than half a frame interval late, and from the third second on, when the sender knows of the loss, 2.1% and not 5.4%. The server sent 1.4% more packets and needed 15% less CPU time, because a repair among the packets ends a train of them: with every datagram sent on its own it needed 1% more, and with 330 packets a frame, most of whose repairs stay among the packets, as much as before. Shorter frames gain more: from the third second on 4.3% and not 20.5% were late with 24 packets, and 7.4% and not 19.4% with 16 (10 pairs each).
Of a frame whose last packet the sender does not get, as in a relay, the repairs kept back leave with the next frame.
This holds only while the round trip is less than 5 ms above the shortest one. A full queue drops the repairs behind a frame first and the packets less often, so the receiver reports less loss, and the sender did not see that its own repairs filled the queue: after two seconds on a narrow link it went on with 1.6 repairs a packet for seconds (simulated). Below 12% loss and with playout-time delivery the sender does what it did.
The limit does not find every queue: viewers behind one link are a queue for each other, and what one of them takes for the shortest round trip can be behind the frames of the others. With 4 viewers of 4 Mbit/s behind 30 Mbit/s and 15% loss 23.4% of the frames were late or lost, and 21.9% without the rule (1,376 pairs of runs of 8 seconds, difference 0.8 to 2.2 points): in the first three seconds, and because more runs ended with the queue full of repairs. Behind 50 Mbit/s with 10 for 2 seconds as many were late or lost as without it (704 pairs of 12 seconds). A link that drops what is above its rate and delays nothing gains instead: with the same rates 52% were late or lost and not 79% (320 pairs).
With `RepairTiming::FrameEnd` they leave behind the last packet of the frame, and each can mend any loss in it.
With immediate delivery each of them also covers the frame before, as far as the receiver has not acknowledged it: up to twice `fec_window`, and no more than 96 packets if `fec_window` is smaller. So the repairs of the next frame can complete a frame that lost more than its own can mend. (The repairs of a frame of more than 200 packets cover `fec_window`: wider ones cost the server more than they save.) Of a frame of more than two thirds of what a repair covers, only the last quarter keeps its repairs back, or the last half from 25 repairs per 100 packets on.
The rates above are set by what a receiver reports whose sender spreads the repairs, and that is less than what is lost: a repair in the middle of a burst takes the place of a packet, and one right behind it can mend a loss before it is counted. With all repairs behind the frame the receiver reports every loss at its full length. So for frames of 8 packets or more the sender takes up to a twentieth off the loss and three tenths off the burst beyond its first packet. At the same loss it then sends about as many repairs as with `Spread`.
If the budget leaves no time to ask for a lost frame once the next one arrives, the repairs of a frame of 2 to 15 packets leave as with `Spread`: they are the last help for the frame before, and one burst could take them all. That needs losses in bursts, of 1.5 packets or more on average. Single losses take one repair as well as another, and all repairs stay behind the frame. So they do with 40 repairs per 100 packets or more, for one burst does not take so many.
(Simulated on 26 December 2026, frames of 2 to 14 packets, round trips 30 to 90 ms, budgets 55 to 100 ms. Frames later than the budget or lost: with 5% single losses 4,473 of 437,760, and 5,600 if those repairs leave as with `Spread`; with 10% 8,810 and 13,051; with 15 to 30%, single or in bursts of 4, 3 to 7% and 6 to 18% of the frames of 6 to 14 packets. With 5% in bursts of 4 it is a trade: 2,614 instead of 2,708 of 218,880 frames are lost for good, and 12,163 instead of 10,590 are later than the budget or lost.)
With playout-time delivery, frames of more than two thirds of the window are sent as with `Spread`: with no time for a request, the repairs of the next frame are their last help, and those reach back only if they leave early.
A frame whose last packet the sender never gets, as in a relay, gets no repairs, and no more than one frame's worth is carried over to the next.
A repair covers only packets that have been sent. So it also tells a receiver that they were, and, if its window ends with the frame, that nothing of the frame follows but other repairs.
A receiver with `RepairTiming::FrameEnd` and immediate delivery uses that: it asks for what is missing about 1 ms after the last repair of a frame, or 8 ms at most where they arrive slowly. If the end of a frame and all its repairs are lost, it asks after 4 ms of silence. What is missing of an earlier frame it asks for at once if the answer would come less than 25 ms before the playout time. In a session that carries only frames of one packet, as audio, both settings send the same. Audio between video frames is affected, see below. Where packets overtake each other by more than about 6 ms it does not wait for the end of a frame.
Neither setting is negotiated and either works with any peer. Where a frame and its repairs take more than about 4 ms, on a slow link or because the sender spreads the frame over time, a receiver without the setting asks before all repairs are there, which costs resends that were not needed. Give such receivers the setting first.

Measured with 24 frames a second, a latency budget of 200 ms and both ends with the same setting, `Spread` → `FrameEnd`. Late means more than half a frame interval. A quarter of the viewers each had no loss, 5%, 10%, and 8% in bursts of 4 on average. Round trip 40 ms, no limit on the rate, 10 runs of 4 seconds a side: the late frames of all runs, and medians of the rest (EPYC 9845, 26 December 2026):

| Packets a frame | Viewers | Late at 5% | Late at 10% | Late at 8% in bursts | Slowest 1%, in bursts (ms) | CPU of the server (ms) | CPU of the viewers (ms) |
|---|---|---|---|---|---|---|---|
| 2 | 192 | 0.77 → 0.86% | 3.23 → 3.07% | 12.7 → 11.5% | 87.5 → 84.7 | 341 → 335 | 450 → 454 |
| 5 | 128 | 2.27 → 2.30% | 5.23 → 4.74% | 13.3 → 10.9% | 84.7 → 84.2 | 326 → 300 | 426 → 387 |
| 16 | 96 | 2.57 → 1.10% | 6.08 → 1.74% | 14.9 → 7.0% | 47.6 → 43.7 | 535 → 342 | 627 → 414 |
| 40 | 48 | 0.79 → 0.14% | 1.81 → 0.07% | 10.2 → 1.5% | 44.3 → 42.2 | 614 → 395 | 675 → 411 |
| 120 | 20 | 0.33 → 0.17% | 1.77 → 0.03% | 11.5 → 2.5% | 43.0 → 41.9 | 761 → 683 | 810 → 692 |
| 330 | 8 | 0.58 → 0.33% | 2.25 → 0.08% | 10.8 → 8.1% | 38.4 → 47.0 | 905 → 860 | 903 → 842 |

Without loss one frame of 330 packets was late with `FrameEnd` and none with `Spread`. At round trips of 13 and 90 ms, and for the late frames also behind a link with room for the stream and 90% more, the picture is the same. (Behind such a link the typical frame of some viewers comes later, see below.) The number of packets was the same within 3%.
On links that the stream and its repairs nearly fill `FrameEnd` helps most, as fewer packets have to be sent again: with 4 viewers, 40-packet frames and 10% loss in bursts of 4, 21% of the frames were late at 80 Mbit/s and 1.6% with `FrameEnd`; at 72 Mbit/s 76% and 43%.
`Spread` stays the default. In three cases `FrameEnd` is worse, or not shown to be as good (same day and processor):

- A server that limits its rate on its own card, with a `tbf` whose burst is smaller than a frame and its repairs. The kernel cuts a train of packets (GSO) that is longer than the burst into single packets, and lets shorter ones pass whole. The trains of `Spread` are shorter, as its repairs leave between the packets. The length of the trains is up to the program that sends, and shorter ones cure this for the viewers. `fanout_bench server-mio --max-train 18000` limits them to 18,000 bytes. With a burst of 20 kB, 4 viewers, 5% loss and a round trip of 40 ms (7 to 10 runs of 3 seconds a side, medians in ms of CPU time):

  | Packets a frame, limit | Who | `Spread` | `Spread`, short trains | `FrameEnd` | `FrameEnd`, short trains |
  |---|---|---|---|---|---|
  | 16, 40 Mbit/s | viewers | 86 | 88 | 85 | 83 |
  | | server | 102 | 101 | 101 | 98 |
  | 40, 100 Mbit/s | viewers | 114 | 113 | 136 | 94 |
  | | server | 112 | 114 | 110 | 107 |
  | 120, 300 Mbit/s | viewers | 208 | 198 | 231 | 192 |
  | | server | 156 | 154 | 172 | 165 |

  Short trains are not for every server: without a limit on the rate (40 packets, 48 viewers) the server needed 309 ms with `FrameEnd`, 348 with short trains, and 471 with `Spread`.

  The engines of `wavey-rt-mio` and the shards of a `wavey-rt` `Runtime` have the setting too, `EngineConfig::max_train_bytes`, off by default. (The relays and clients of `wavey-rt` have no way to set it.) The same limits and loss with a server that sends through them (`engine_fan`, 4 viewers, 4 shards, 12 runs of 4 seconds a side, Zen 5, network namespaces, medians in ms of CPU time):

  | Packets a frame, limit | Who | `Spread` | `FrameEnd` | `FrameEnd`, 18,000 bytes |
  |---|---|---|---|---|
  | 16, 40 Mbit/s | viewers | 61 | 78 | 45 |
  | | server | 53 | 54 | 51 |
  | 40, 100 Mbit/s | viewers | 116 | 146 | 63 |
  | | server | 70 | 71 | 66 |
  | 120, 300 Mbit/s | viewers | 236 | 271 | 216 |
  | | server | 113 | 122 | 117 |

  With `Spread` the setting changes little for these viewers, as their trains have 3 datagrams on average. Those of viewers without loss are as long as with `FrameEnd`, for there are no repairs to cut them, and are cut as well: 4 such viewers needed 123 ms with `Spread` and 133 with `FrameEnd`, and 49 and 48 with 18,000 bytes (40 packets, 100 Mbit/s, 8 runs a side).

  What counts is whether a train fits the burst, headers included. With 40 packets at 100 Mbit/s and `FrameEnd`, 18,000 bytes took 59% off the viewers' CPU time with a burst of 20 kB and 53% with 40 kB. With 10 kB, which cuts such trains too, they took off 7%, and 9,000 bytes 58%. With 64 kB, which cuts nothing, they added 21% (8 pairs of runs each).

  Where nothing cuts long trains the setting does harm. Without a limit (16, 40 and 120 packets, 96, 48 and 20 viewers) the server needed 2 to 5% more CPU time and the viewers 4 to 7%. Behind an `htb` of 100 Mbit/s, which lets long trains pass, 4 viewers needed 64 ms instead of 54 (`Spread` 112).

  The engine does not find out by itself. A rule for that was measured and left out: at most once a millisecond the engine asked the kernel what it still held of the socket's datagrams (`SO_MEMINFO`), and if some were older than a millisecond its trains had 18,000 bytes at most for the next second. Without a limit it found nothing. Behind the three limits of the table it did what the setting does. But an `htb` looks the same from the socket, and there the viewers needed 16% more CPU time (95% interval 12 to 20%, 8 pairs of runs). Nor does the pace of a session tell: it says how fast one viewer may be sent to, not how fast the card is. (It does bound the trains. At the default of 1 Gbit/s the pacer lets go 32 full datagrams at once.)
- Behind a limit in the middle of the path that leaves room for the stream and 90% more, the typical frame of some viewers comes later and that of others sooner. For 40 packets a frame, from the stamp of the contributor to the whole frame at the viewer, the median of the viewers without loss was 1.46 ms with `Spread` and 2.22 with `FrameEnd` (8 runs a side, ranges 1.30 to 1.51 and 2.03 to 2.30). The slowest 5% and 1% came at most 0.3 ms later. With at most 18,000 bytes a train it was 1.60 ms. Counted from each viewer's quickest frame the median of all rose from 0.31 to 0.68 ms with 16 packets a frame and from 0.57 to 1.39 with 40, and by 0.2 ms or less with 2, 5 and 120 packets (10 runs a side).

  Part of it is a matter of who comes first. A frame for all its viewers fills such a link for some milliseconds. With `Spread` a server takes longer to send to a viewer with loss, for the repairs cut its trains, and those without loss get in front if a shard has only them, as in the runs above. With every loss on every shard (`--shard-mode dealt`) it goes by the place of a viewer in its shard's list and not by its loss. With 16 packets a frame next to nothing is left then: no group of viewers is later by more than 0.14 ms, and most are sooner. With 40 packets the frames of those whom a shard serves first come 0.5 to 0.9 ms later, whether they have no loss or 8% in bursts, and those of the last ones sooner. `FrameEnd` less `Spread` for each group of viewers, in ms (the median of a run, mean over the pairs of runs with its 95% interval, 48 viewers with 40 packets and 96 with 16):

  | Server | Packets | No loss | 5% | 10% | 8% in bursts | Mean of the four |
  |---|---|---|---|---|---|---|
  | `fanout_bench`, a loss to a shard (as above), 8 pairs | 16 | +0.99 (0.90 to 1.08) | -0.31 | -0.59 | -0.62 | -0.13 (-0.16 to -0.10) |
  | | 40 | +1.27 (1.06 to 1.46) | +0.48 | -0.19 | -1.05 | +0.13 (0.04 to 0.21) |
  | the same, every loss on every shard, those without loss first, 8 pairs | 16 | +0.10 (0.07 to 0.12) | -0.52 | -0.44 | -0.86 | -0.43 (-0.46 to -0.40) |
  | | 40 | +0.79 (0.65 to 0.93) | +0.20 | 0.00 | -0.33 | +0.16 (0.09 to 0.25) |
  | the same, those without loss last and bursts first, 10 and 18 pairs | 16 | -0.22 (-0.33 to -0.12) | -0.32 | -0.61 | -0.68 | -0.46 (-0.54 to -0.36) |
  | | 40 | -0.14 (-0.20 to -0.08) | -0.28 | -0.06 | +0.51 (0.35 to 0.66) | +0.01 (-0.04 to 0.05) |
  | the engine (`engine_fan`), three orders of connecting, 64 pairs | 16 | +0.07 (-0.22 to 0.35) | -0.43 | -0.33 | -0.95 | -0.41 (-0.45 to -0.37) |
  | | 40 | +0.17 (0.02 to 0.32) | +0.09 | -0.10 | -0.56 | -0.10 (-0.15 to -0.05) |

  With the engine chance gives a viewer its shard, by the connection id. So the median of a group differs by 1 ms or so from run to run with either setting, and a few pairs of runs show little: 12 of the 64 alone had +0.74 (0.43 to 1.10) for the viewers without loss and 16 packets.

  The length of the trains is the other part, with 40 packets. With 18,000 bytes a train the viewers without loss had +0.67 and +0.31 ms in the first two arrangements of `fanout_bench` instead of +1.27 and +0.79, those with bursts -0.26 in the third instead of +0.51, and the mean of the four was -0.12, -0.18 and -0.23. With 16 packets short trains did not help. With the engine they are not needed for this. Fewer frames were late with `FrameEnd` in all of these runs, with the engine 2.6 instead of 5.5% (16 packets) and 1.0 instead of 3.5% (40).
- Frames of 8 packets on a link that is nearly full (16 Mbit/s for 4 viewers, 10% loss in bursts of 4). In most runs fewer frames were late, 13% against 17% at the median. But a queue that did not drain made more than 40% late in 6 of 42 runs, and in 2 of 42 with `Spread`. That may be chance.

Other differences:

- Frames of 330 packets with loss in bursts: fewer are late, but at a round trip of 40 ms the slowest 1% come up to 9 ms later. The server needs 3% more CPU at 13 ms, which is within the spread of the runs, and 3 to 5% less at 40 and 90 ms.
- Frames of 2 to 5 packets gain little, and audio in a session of its own nothing.
- Audio between video frames of the same session, a packet every 20 ms: in the simulator, with 10% single losses and video frames of 60, 1, 1, 1 and 12 packets in turn, 10.5% of the audio packets came more than 10 ms late with either setting at a round trip of 5 ms, 11.7% and with `FrameEnd` 11.1% at 13 ms, 14.4% and 12.8% at 40 ms (200,000 packets a case). In another simulator there were patterns in which it was worse, by one percentage point at most: 9.2% and 10.2% for the same frames at 5 ms, and 32.7% and 33.6% for frames of 60 and then 23 times 4 packets on a link of 6 Mbit/s at 40 ms.
- In the simulator, where a link drops nothing however long its queue is, frames of 8 and 12 packets on a link that is too narrow were lost for good about twice as often: 3.5% against 1.7% of the 8-packet frames at 3.6 Mbit/s and 5% loss, 4.0% against 2.2% of the 12-packet frames at 5.4 Mbit/s and 8%, both in bursts of 4. With a queue of at most 125 ms they were not.
- With budgets of 1.3 to 1.75 round trips about as many frames or fewer are lost for good as with `Spread` (simulator, 5% loss in bursts of 4, 2 to 64 packets).
- A viewer with `FrameEnd` asks at once for what is missing of an earlier frame when its time is nearly over. That saves frames that were lost whole: at a round trip of 40 ms and a budget of 70 ms 432 instead of 1,163 of 350,208 were lost for good. After a link was too narrow it can do harm: with keyframes six times as long, a queue of 64 kB, 40 ms and a budget of 60 ms 4,481 instead of 3,666 of 51,840 frames were lost or later than the budget, and 2,677 instead of 2,169 lost for good (simulated, 26 December 2026).

The loss estimate is an average over seconds, so after a link that was too narrow for a while it is still high.
Repairs can then cause the loss they are for: a keyframe fits the queue of the link, a keyframe with its repairs does not.
So the sender doubts them. It makes an attempt without them if they are 40 or more per 100 originals, the receiver has asked for no packet of an ordinary frame when some were due, and one of these holds:

- the reported loss rose to 40% while the round trip was at least 10 ms above the shortest one, and three quarters of that have gone since;
- the round trip is 2 ms or more above the shortest one, and the receiver has asked only for packets of frames more than twice as long as the average.

A receiver that asks for nothing is not enough: repairs may have rebuilt what was lost.

In an attempt the receiver has to ask for whatever is lost, so its requests tell what the link loses by itself.
From the first request for an ordinary frame on, the sender sends the repairs which that loss calls for by the formulas above, and never more than the reports call for.
An attempt ends when

- the requests come to half of the loss that the reports state: all repairs are back, and the next attempt waits twice as long, 300 ms at first and up to 32 s;
- a repeat may come too late, with a latency below twice the round trip, or below twice its average and 20 ms;
- the reports call for fewer than 10 repairs per 100 originals;
- with `RepairTiming::FrameEnd`: the receiver has asked for more than two thirds of a frame more than twice as long as the average, and there is no time for three rounds of repeats (two and a half round trips and 5 ms). The next attempt then waits 32 s.

Audio takes no part in this, also in a session with video: it is too little to fill a queue and keeps its repairs. `FecMode::FixedPpm` stays as it is set.

So a link that was too narrow for a while is treated like any other afterwards. With 1% random loss besides, a stream of 4 Mbit/s has 13 extra packets per 100 from 5 to 20 s after the squeeze (21 with keyframes six times as long as the other frames), where it had 27 and 176. On a link that never was too narrow it is 13 and 22.

What this does not cure: where the queue of the link holds 13 ms or less the round trip does not show it, and a stream with large keyframes keeps all its repairs. So it can be where the latency leaves little time after a keyframe has filled the queue, as with 220 ms at a round trip of 80 ms.
The last reason is for a queue that holds a third of a keyframe or less. The repeats do not fit it either, and each keyframe of the attempt came too late. The repairs of the frames behind it complete more of them. With `FrameEnd` such attempts are common, for with all repairs behind the frame the receiver asks for less. Simulated on 26 December 2026: 4 Mbit/s with keyframes six times as long, a queue of 32 kB, 80 ms, a budget of 220 ms, 6 to 15 s after the start, seven depths of the squeeze, without other loss. Of 18,144 frames 856 were lost or later than the budget with those attempts, 551 without any and 567 with this rule; 225, 97 and 96 were lost for good. The price is traffic: 88, 167 and 164 extra packets per 100. With a queue of 64 kB nothing changes (26 frames, 42 and 40 extra packets). On real sockets (Zen 5, network namespaces, the same stream over 20 Mbit/s after 2 seconds of 3, 12 runs a side) 5 of 216 frames came later than the budget at the median and none with the rule, the slowest 5% within 175 and 132 ms, with 110 and 193 extra packets per 100.
How much the rule helps depends on the queue (another simulator, the same day, six streams with keyframes 4 to 10 times as long, 776,736 frames a case, lost or later than the budget without and with the rule): 34,056 and 24,768 for a queue of 26% of a keyframe, 39,046 and 36,696 for a fifth. For a sixth it is 43,385 and 43,474, with 110 and 140 extra packets per 100: there neither repeats nor repairs save the keyframe, and the rule costs traffic for nothing. On real sockets that began sooner in one case: 24 kB, 23% of a keyframe, at 40 ms and a budget of 120 ms, had 97 and 161 extra packets per 100 and 18 of 216 frames late or lost with either.
Longer frames that are handed over at the same moment, as the layers of one picture, count as one here, and attempts end sooner. With two layers, a queue of 64 kB and 80 ms that means 146 instead of 16 extra packets per 100, for 17 of 20,736 frames that were lost or later than the budget and are not with the rule.
With `Spread` such attempts do the same harm, but are rarer: 518 of the 18,144 frames were lost or later than the budget and 182 lost for good, and in a trial of this rule 183 and 91. It is not used there, because it is a trade: 17,500 frames instead of 12,900 came more than half a frame interval late, with 236 instead of 169 extra packets per 100.
With a round trip of 90 ms and a budget of 200 ms there is no time for attempts, and `FrameEnd` loses more keyframes for good than `Spread`: in the five seconds after a squeeze 1,222 of 46,080 frames and 716 (the same stream, a queue of 32 kB, 0 to 5% loss). Fewer are late: 9,900 and 43,300. With a queue of 64 kB it is 650 and 33 that are lost for good, and 2,062 and 1,617 that are lost or later than the budget.

And it has a price. A sender in an attempt has no repairs on the way when a loss begins, like one whose link never was too narrow. (Simulated, 26 December 2026, except where it says otherwise.)

- Heavy loss begins during an attempt: the first requests have to come before the repairs do. With 20% from one second after the squeeze on, 24 frames a second and a round trip of 20 ms, 95% of the frames of the first half second come within 105 ms. On a link that never was too narrow it is 74 ms, and 33 ms with the 160 repairs per 100 that a squeeze used to leave behind. On real sockets it is 92 ms in the first second (56 to 137), 69 to 75 on a link that never was too narrow, and 32 before; no frame was lost (Zen 5, network namespaces, medians of 20 runs). Over many such cases 734 of 181,440 frames of the first second were lost or later than their latency, where it was 508; after that second it is 3,387 and was 3,500 of 1,179,360.
- The round trip jumps from 20 to 140 ms and 5% loss begins at the same moment, with a latency of 200 ms: the one frame that is on its way then cannot be repeated in time. In 121 of 200 runs it was lost, in none before. On a link that never was too narrow three times as many frames are lost in the same second and a half, now and before.
- After such a jump the attempt is over and the repairs are those that the reports call for. Their average has sunk more slowly than with 160 repairs per 100, so for some seconds there are more repairs than before: with the jump 4 s after the squeeze 43 to 91 per 100 for seven seconds, not 37 to 65, and for two of them twice as many. From the end of the squeeze on there are fewer in all: 38 to 66 per 100, not 69 to 104.

A report echoes the newest original packet, never a repeated copy (a datagram with the retransmit flag). A receiver has to keep to that: the sender measures the round trip by it, also when it has repeated the packet since.
So it follows a round trip that has grown, from the second report after the change on: of two such samples in a row the shorter one counts, for one packet that was held up is no longer round trip. Before, it repeated one packet of every frame for ever, and those copies also stood in for lost ones: a stream of small frames over a lossy link had a shorter delay than on a link that always had the longer round trip. Now both are the same.
That has a price where the longer round trip leaves no time for a repeat, that is with a latency below twice the round trip and 20 ms or so. A stream of one packet per frame and up to 24 frames a second then loses 0.6 to 1.8% of its frames at 1% loss, for as long as the link stays so. It lost next to none while every packet was sent two to four times. A link that always had the longer round trip loses as many, now and before.
On real sockets (24 frames a second, from 10 to 30 ms, a latency of 57 ms, 1% loss) 77 of 4,560 frames were lost or late, none before, and 68 on a link that always had 30 ms. With two packets per frame it is 0.03%.
Who needs those frames should ask for a longer latency, or for repairs: with `FecMode::FixedPpm(400_000)` it was 8 to 128 of 56,640 frames, not 366 to 789 (24 frames a second, from 20 to 80 ms, latencies of 104 to 152 ms, 1% loss, simulated).
Two smaller prices, for frames of one packet too. With 10 to 24 of them a second, 10% loss and delays that rise by 100 ms for moments, 0.12 to 0.27% are lost or late, not 0.04 to 0.13%. And second copies no longer stand in for lost reports: where 60% of the reports are lost, 189 of 191,160 frames are lost or late, not 42 (simulated).
A repeated request is answered if the last copy left 0.85 round trips ago. If that copy was one of eight or more that left within a round trip, and the newest packet the report has seen left before it did, the sender waits for the next request, as long as there is time for one.
These are rules for the sender alone. The Blood port's sender does not have them, and works with either end.

The receiver holds the first request for a packet back where packets have come later than it had expected, by as much as they did and a little more: at most 28 ms or a quarter of the latency, and a quarter less with each second in which none is late.
It does so too after a link that was too narrow, where nothing was out of order but the ends of frames came one by one, after it had given them up. That is why the first requests after a squeeze are slower than on another link.
Not to count those ends was tried and taken back. Where a link holds single packets up but keeps their order, the wait for the end of a frame alone is too short. The receiver then asked for packets that were on their way, for as long as the stream ran: 4 to 7 more per 100 without any loss, on real sockets with delays that vary by 6 to 10 ms (26 December 2026). On links with little room to spare the earlier requests cost frames too: 156,157 of 868,680 were lost or late, not 143,617 (simulated).

The receiver sends feedback after 64 packets or at 10 ms intervals during traffic.
It keeps sending between video frames for up to 50 ms after the most recent insertion.
Outstanding gaps or new data can extend that period.
A retransmission can restart feedback after an idle interval.
With `FeedbackMode::OnChange` a receiver acknowledges new packets within 10 ms and reports losses as above, but repeats an unchanged report only after 50 ms and after another 100 ms.
It holds a report back until 5 ms after the first packet that report acknowledges, so that a frame spread over up to 5 ms takes one report, also when its packets arrive out of order. Requests for missing packets do not wait for that, nor does the answer to a packet that an earlier report has already acknowledged: the sender repeats such a packet when it has missed that report.
`SessionConfig` starts with `Steady`, as a session does not know which end it is. The roles that receive start with `OnChange`: the connections a `Listener` accepts (`ClientConfig`) and a `MeshRelay` towards its upstream. The viewers of a `Runtime` or an `Engine` connect with a `SessionConfig` of their own and should set it.
The mode is not negotiated. A sender must not rely on a report every 10 ms: it can rely on one within 10 ms of a new packet or a repeated one.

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
establish them via the wire-compatible 3-layer NIST post-quantum helpers (shared identically
across Rust and pure Blood `wavey-rt-blood`). The engine's own handshake is layer 1. Layers 2 and 3
are for programs that carry the signature and the certificate themselves; in Rust they are in
[`wavey-rt-identity`](../wavey-rt-identity/), a crate outside the workspace, so that the three
crates do not depend on signature code. All of this cryptography is our own, and nobody outside
has audited it ([crypto-dependencies.md](crypto-dependencies.md)):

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

### 4.1 What an unanswered hello may do

A source address proves nothing, and one round trip ends before either side has seen the other's
answer. The engine therefore treats both ends of a new session as provisional. None of this changes
a message; peers of every release interoperate.

**Listener.** A session made from a hello may send at once, so a viewer's first frame is on its way
without waiting. Its limits are lifted in two steps:

1. A datagram that names the session's connection ID, which only the ServerHello carries. Every
   caller sends a 16-byte path probe with it in the pass that handles the ServerHello, one round trip
   after that left (a caller that measured a round trip under 50 us sends none; releases before this
   one do not repeat it if it is lost). It shows that somebody is at the address, no more: whoever
   says hello from an address of their own, even with a recorded hello, can send it.
2. The first media, repair or feedback that verifies under the session's keys. A viewer sends
   feedback within 10 ms of its first media, an uploader sends its media.

`EngineConfig::admission` (`AdmissionLimits`) holds the limits, for each engine of a `ShardGroup` by
itself:

| Limit | Default | Applies to |
| --- | --- | --- |
| `unproven_media` | 1 MiB | bytes to one session before step 1; eight times as much before step 2 |
| `unproven_media_total` | 64 MiB | the same for all sessions before step 1 together |
| `unproven_timeout` | 30 s | a session before step 1 goes this long after its first media; ten times as long if none could leave; if there was none, not before `heard_timeout` |
| `heard_timeout` | none | a session between step 1 and step 2 goes after this time |
| `max_unproven` | 1,024 | sessions before step 1 that are less than a second old |
| `max_sessions` | 65,536 | sessions made from hellos at once |
| `peer_timeout` | 120 s | media sent with nothing at all coming back; quiet time does not count |
| `max_latency` | 60 s | latency a hello may ask for, unless the engine's own is longer |

A hello over `max_latency` is not answered. At a full table a session before step 2 makes room if it
is a second old: the oldest before step 1, or else one of the address (for IPv6, the /48) that has the
most between the steps, so that a stranger who fills the table takes only their own places. A caller
whose address has more sessions than that one takes none. Otherwise the hello is not answered and the
caller's retry finds room later. `Engine::pop_expired` names sessions the engine removed. Many
callers behind one address, one NAT for instance, count as one stranger here: when they are the
largest group at a full table they are the ones that give way, the oldest first.

A caller that waits for a stream to begin sends nothing after its probe, and nothing makes it answer.
It looks exactly like a caller that has left, so `heard_timeout` is off by default. Set it where every
caller sends media soon after it connects. If the probe of a caller of an earlier release was lost, it
looks like nobody at all, and still waits for its stream. So a session before step 1 that there was no
media for stays as well. Hellos with false addresses can leave a quarter of `max_sessions` of those
behind (or `max_unproven`, if that is more), at 6 to 8 KB each; then the oldest makes room.

While hellos with false addresses use up `unproven_media_total`, a genuine viewer's first frame comes
one round trip later than usual. While there are more of them than `max_unproven` a second, viewers
share the places that come free with them, and there is no bound: at N such hellos a second, one try
in N / `max_unproven` finds a place, and a caller tries every 50 ms. With the defaults half of 200
viewers that joined during 40,000 hellos a second were connected within a second and the last after
five; during 10,000 a second the last took two (one run, over loopback). Sessions that exist are not
affected.

A peer that nothing has come from for `peer_timeout` while it was sent media is gone for the engine.
If only its link was down for longer than that, it gets no more of the stream when it is back, and
no message tells it: its application has to connect again when media stays away. Earlier releases
went on sending for ever, to those that had left as well.

A listener for one upstream gives its place to the first caller to reach step 2, normally with its
first media. The first hello is reported at once and has a head start of 100 ms; then others are
answered as well, 256 candidates at most, until one of them takes the place. The place is then kept,
however quiet its holder is. With pre-shared keys only a peer that has them gets that far. Without,
any caller that completes a key exchange and sends media does, so a listener that strangers can reach
needs pre-shared keys to be sure of its upstream.

**Caller.** A caller that offered a key exchange takes no clear answer and never falls back to a
clear hello. ML-KEM answers a wrong ciphertext with a wrong secret and no error, so a forged
ServerHello shows only when nothing verifies. The caller keeps its key pair until a datagram from the
listener has verified. Until then it keeps up to sixteen different answers, tries the others when
something arrives that the current keys do not open or when its media stays unanswered for four round
trips, and asks again. The first answer's key exchange is done at once, those of further answers one
at a time and at least 2 ms apart (one takes about a quarter of a millisecond), so a flood of forged
answers neither keeps the engine awake nor holds up its other sessions. An active attacker that
completes a key exchange of its own is not detected here: that takes pre-shared keys or an
authenticated handshake. A caller whose listener sends nothing yet keeps its key pair, which is
4.4 KB more for each such session; with the first datagram from the listener it is freed.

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
