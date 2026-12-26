# Changed after the lab run

The lab measured Rust at `c2f7d10`. These changes came later, on 25 and 26 December. The figures here were
taken one change at a time and not against Blood. [The run of 26 December](../2026-12-26-rust-vs-blood/README.md)
compared the state with all of them but the last three (`fc5fbb7`) with Blood, but only in the lab's own programs: options that are
off by default, and what concerns the library's `Engine`, `Runtime` and `Listener`, were not part of it. One option
has been compared since, `RepairTiming::FrameEnd` in the same state: [51% fewer late frames than Blood's pool
server](../2026-12-26-frame-end/README.md). The commit messages have the details.

| Change | Measured where | Result |
|---|---|---|
| One kernel timer for a deadline that several waits share (`dab23b8`, `cb522ab`) | Fan-out server, two machines (Zen 5), eight cases with very small frames, 70 pairs of runs | 15.3% less CPU than before (95%: 14.8 to 15.8) and 7.3% less than the same server on tokio (6.8 to 7.7). In the lab ours had used 4.1% more |
| A session is visited only when its next packet is due (`362d4c6`), and the thread wakes up in time for it (`48425a9`) | One machine, table below | Half the CPU per packet or less with 1,024 sessions, about a third to a half less with 512; packets closer to their time |
| The first frame of a stream no longer delays the rest (`1951022`); the last batch of a frame leaves when it may (`49580eb`) | Simulator and single cases | Aimed at the later p99 of the lab's point-to-point cases. Not measured there again |
| Our own cryptography in place of the outside crates (`1424ecc`, `7d1133b`) | One Zen 5 machine | One thread that listens answers 24,886 new sessions a second instead of 11,637. Sealing and opening a datagram takes slightly fewer instructions at every length. Signing a hello takes 0.7 to 1.5% longer |
| Newer cryptography of our own: X25519 and SHA-3 in vector code, BLAKE3 as a crate, code for processors without AES instructions (`454a5bd`) | One Zen 5 machine | The same thread answers 32,511 new sessions a second instead of 24,835. A datagram costs the same. On a Zen 3 checking a cookie takes 7% longer, and all else less time than before |
| A `Listener` and a `MeshRelay` report on change instead of every 10 ms (`3dc4f7a`, `8c4d93e`, `2cbb18d`) | One Zen 5 machine, virtual links | The server needs 9 to 61% less CPU, the most for audio and the least when viewers join, re-key or have a narrow link; nothing changes for one stream of 77 Mbit/s or 400 audio packets a second through a relay. No frame was lost because of it. On a mostly idle server the median frame comes 0.1 to 0.35 ms later there; on a real card it was 0.02 to 0.04 ms |
| The io_uring engine watches its socket and sends feedback in one call (`394172d`, `96fe714`) | Two machines over a network card | Against epoll, receiving: 8% more CPU with 512 sessions (95%: 2 to 15), 27% less with 64 (20 to 32), 12% more with 16 (3 to 23). epoll stays the default |
| `io_uring`: sends that wait together leave in one `sendmmsg`, and waits that share a deadline keep one timer (`efb0ec9`, `32e98aa`, `1cf07e6`) | One Zen 5 machine, loopback | Relay, CPU of the server and of its interrupts: 5.5% less with 64 peers (95%: 1.2 to 12.0), 7.1% less with 512 (1.2 to 13.2). Engine: 3.5% less with 512 sessions (1.7 to 4.6), no difference with 16. The fan-out server needs about 13% less with epoll than with `io_uring` all the same |
| `io_uring` can receive packets that Linux has joined as one message (`24f738e`, `8443d26`). An engine does so in its caller's event loop, if told to (`UdpGro::On`) | One Zen 5 machine at a time, loopback, 64 senders, 26 December | CPU time of the receiving thread for each packet: 301 to 175 ns in groups of 8, 270 to 146 ns in groups of 48. Without joined packets nothing changes for a socket that did not ask for them; one that did takes 2% longer for each (0.4 to 3.7) at 3 million a second. When bursts for many sockets at once use up the buffers, a packet takes 11% less time than before with 24 packets for each of 200 sockets, and 2% less with 48 for each of 64 |
| Release builds are linked as one program (`lto = "fat"`, `a1c584b`) | One Zen 5 machine | 3.5% less CPU in a benchmark of the engine (95%: 1.3 to 4.9); in the fan-out server 3.6% less, which could be chance (6.8 less to 0.7 more). With a recorded profile as well (`scripts/pgo.sh`), against the old setting: 9 to 13% and 3 to 6% less |
| A sender follows a round trip that has grown, and doubts repairs that a link was too narrow for (`wip/rtt-step2`, `a79cc4f`) | Two Zen 5 machines, network namespaces, real sockets, 24 frames a second, one viewer, 10 runs a side | Needless packets after the round trip grew from 20 to 80 ms: 14.3% → 0%. In the seconds after a link was too narrow: 160% → 0%, with 1% loss 96% → 6%, and the slowest 5% of the frames took 28 → 18 ms. The price: streams of one packet a frame with little latency to spare, and heavy loss that begins just then, see [PROTOCOL.md](../../../PROTOCOL.md) |
| An option, off by default: the repairs of a frame leave behind its last packet, so that each can mend any loss in it (`RepairTiming::FrameEnd`, `b3bfab1`) | One Zen 5 machine, virtual links, 256 viewers, 16-packet frames, 24 a second, 10 runs a side | Frames more than half a frame interval late, at a round trip of 90 ms: 7.5% → 1.6% with 10% loss, 3.1% → 1.0% with 5%. A Blood server had 7.5% and 3.2%. The server needs 24% less CPU at 10% loss and 13 ms, and the same without loss. The price: with long bursts of loss up to 7% more packets, and with large frames the slowest 1% come later (p99 43.5 → 53.7 ms) |
| The same option: a repair behind a frame also covers the frame before it (`wip/frame-end-measure`, `e469d8d`) | As above, 40-packet frames, a round trip of 90 ms, 8% loss in bursts of 4 | Late frames 10.3% → 1.5%, and the slowest 1% no longer come later (p99 48.8 → 42.5 ms). Still an option: it costs more on links that are nearly full, for viewers behind a slow link and for very long frames, see [PROTOCOL.md](../../../PROTOCOL.md) |
| The same option: no more repairs than with `Spread`, requests in time for short budgets, and wide repairs only for frames of up to 200 packets (`wip/frame-end2`) | One Zen 5 machine at a time, virtual links, 26 December, 10 runs a side | 40-packet frames, a round trip of 40 ms, 8% loss in bursts of 4: late frames 10.2% → 1.5%. Over viewers with no loss, 5%, 10% and these the server needs 36% less CPU and the viewers 39% less. On a link of 80 Mbit/s that is nearly full 21% → 1.6%, where it had made more frames late before. Still an option: two cases are left, see [PROTOCOL.md](../../../PROTOCOL.md) |
| The same option together with the row on grown round trips (`wip/merge-rules`, `54ee664`) | Real sockets, 26 December, 12 runs a side, long keyframes over a queue of 32 kB, a round trip of 80 ms | Frames over their budget: 5 → 0 of 216, and the slowest 5% took 174 → 133 ms. The price: 111 → 193 packets more per 100, as repeats alone do not fit that queue. `Spread`, the default, sends exactly what it sent before |
| Newer than the run of 26 December as well: from 512 sessions on, an engine on epoll looks for arrivals while it makes the reports of many sessions, by itself (`Engine::set_arrivals_among_reports`, `6f604eb`, `ec06030`, `353cc6c`) | Two Zen 5 machines, both ends in one process over loopback, 26 December | 512 sessions of audio: runs of 3 s with a p99 above 0.8 ms 24 → 0 of 68, CPU +0.2% (-2.6 to +4.8). 1,024: p99 2.3 ms earlier (2.0 to 2.6). Below 512 it is an option, because it costs CPU there: with 384 sessions 6.9% (1.7 to 10.4). Fan-out to 1,024 viewers of one engine: no difference shown. Not cured: from 384 sessions that send back what they receive, and from 1,024 of audio, some runs still have such a p99 |
| Newer than that run as well: an engine on `io_uring` does the same from 512 sessions on (`wip/ring-late`) | Two Zen 5 machines, both ends in one process over loopback, 26 December, 30 or 60 pairs of runs | Runs of 3 s with a p99 above 0.8 ms: 512 sessions of audio 24 → 0 of 60, 1,024 of them 24 → 4 of 30 (p99 3.2 ms earlier, 2.3 to 4.0), 512 that send back 37 → 13 of 60. The price: the engine's thread takes 4.2% more time for audio (1.9 to 6.8) and 1.7% for what is sent back (0.4 to 3.1); the cycles of all processors together did not change |
| Newer than that run as well: an engine with more than 512 sessions looks for arrivals after 64 reports at the latest, no longer after an eighth of them (`wip/engine-tail`) | Two Zen 5 machines, one engine over loopback, 26 December, 12 pairs of runs | Runs of 3 s with a p99 above 0.8 ms, on epoll and on `io_uring`: 1,024 sessions of audio 9 → 1 and 7 → 0 of 12 (p99 0.32 and 0.35 ms earlier), 2,048 of them 12 → 6 and 12 → 4 (0.76 and 0.59 ms). The price: the engine's thread takes 2.5 to 4.3% more time for audio. With another load, each session at a place of its own in the 20 ms, both are larger: with 1,536 and 2,048 sessions 81 of 82 runs had such a p99 before and 3 have it now, for 6% more thread time. Packets at random times and fan-out to 1,024 viewers: no difference shown |
| Newer than that run as well: `wavey-rt-mio` builds and runs on 32-bit and big-endian Linux, with epoll (`wip/linux-32bit`, `fdd0736`) | 32-bit x86 on a real machine; ARMv7, s390x and POWER only emulated | All tests pass on 32-bit x86. The machine code for 64-bit x86 and ARM did not change |

## Packets held for a playout time

How long after its time a packet is delivered (microseconds), and processor time per packet
(microseconds). Two Zen 5 machines, each by itself over loopback, epoll, one packet every 20 ms and session;
medians of 18 runs a side, nine on each machine. Before is `209df79`, after is `618aa77`.

| Playout delay | Sessions | p50 | p99 | CPU per packet |
|---|---|---|---|---|
| 47 ms | 1 | 86.5 → 33.5 | 90 → 45.5 | 77.0 → 74.7 |
| 47 ms | 16 | 72 → 28 | 85 → 38 | 41.7 → 40.5 |
| 47 ms | 64 | 62 → 17 | 79 → 35 | 39.0 → 39.0 |
| 47 ms | 128 | 46 → 17.5 | 74 → 30 | 29.6 → 29.7 |
| 47 ms | 512 | 45 → 17 | 89.5 → 30.5 | 24.2 → 16.0 |
| 47 ms | 1,024 | 28 → 18 | 93.5 → 41.5 | 18.1 → 8.9 |
| 40 ms | 64 | 17 → 19 | 73.5 → 41.5 | 31.0 → 31.8 |
| 40 ms | 512 | 19 → 20.5 | 66 → 44.5 | 25.1 → 13.7 |
| 40 ms | 1,024 | 28 → 20.5 | 89.5 → 57 | 18.3 → 8.0 |

40 ms is a multiple of the time between packets, so that a packet arriving for one session often wakes the
thread just as another is due. That hides much of the lateness; with 47 ms nothing does.

## All of it together

The changes above were each measured alone. This is what they come to: `ded4a08` against the lab's
`c2f7d10`. Two Zen 5 machines, all traffic inside network namespaces, 26 December, 12 to 16 runs a side,
three code layouts, medians of the ratios within one round with their 95% intervals.

| Case | CPU time of the network thread for each packet | p99 of the delay |
|---|---|---|
| Fan-out, 512 viewers, video, io_uring | -12.0% (-28.1 to -6.1) | -15.9% (-33.7 to -5.4) |
| Fan-out, 512 viewers, audio, epoll | -7.8% (-10.2 to -5.9) | -15.4% (-21.3 to -3.7) |
| Fan-out, 512 viewers, audio, io_uring | -30.7% (-40.8 to -17.7) | -43.6% (-52.6 to -25.4) |
| Fan-out, 64 or 512 viewers, video, epoll | no clear difference | no clear difference |
| An `Engine` that sends each packet back, 64 sessions, epoll | -16.8% (-19.0 to -14.3) | **+14.7%** (+3.2 to +28.6) |
| The same with 20 ms of delay and 5% loss, io_uring | -5.9% (-6.4 to -5.4) | no clear difference |
| An `Engine` that receives audio, 512 sessions, epoll | -14.8% (-17.9 to -7.2) | no clear difference |
| An `Engine` that holds media for 60 ms, epoll | -18.0% (-36.3 to -4.1) | about 85 µs nearer to its time |
| The ring alone, sending each packet back, 64 peers | -45.0% (-48.3 to -27.2) | no clear difference |

What became worse:

- **The `Engine` that sends each packet back has a later tail on epoll.** A second set of builds and runs
  confirmed it: about 15 µs later at p99 (129 → 145 µs) and 36 µs at p99.9. About half of the 15 µs is the
  price of keeping one kernel timer instead of setting it anew, which also saves most of the CPU time. The
  cause of the rest is not known. `Engine::set_arrivals_among_reports` (its first row in the list above) brings the
  p99 41 µs and the p99.9 102 µs forward here, for 3.8% more CPU time; with so few sessions it is an option.
- An `Engine` on epoll that receives with 5% loss and delivers at once took 6 to 8% more CPU time. It shortened
  its thread's timer slack for packets that only waited behind a missing one. That is fixed (`6be64b9`):
  15.6% less CPU time than before the fix (12.8 to 16.6, 28 pairs of runs), at the same p50 and p99. With no
  loss, or with a playout time, nothing changes.
- 512 viewers on io_uring with 5% loss: not settled. The same program against itself differed by 6.6%.

What a viewer that reports on change saves the server, against steady reports: 6.7% of its CPU time with 64
viewers (4.9 to 8.8), 11.6% with 512 (6.4 to 14.6).

## Tried and not taken

**A socket of its own for each viewer** (26 December, one Zen 5 machine, two network namespaces, medians
of 12 pairs of runs). The server sends on a connected socket for each viewer instead of one for all.

- 100 datagrams a second to each of 512 or 2,048 viewers: 1 to 12% fewer processor cycles for the whole
  server. Pairs of runs often differed by 5 to 10% among themselves.
- Video, 8 datagrams a frame: from 10% fewer to 6% more. 40 datagrams a frame to 256 viewers: 1% fewer with
  the usual limit on send buffers (`wmem_max`), 7 to 10% fewer with 64 MB.
- With 2,048 viewers served one at a time, the median datagram was 24 to 50% later. We did not find out why.
- Such a socket keeps the address it sends from. The server then has to follow every change of routes and
  addresses, or a viewer gets nothing any more. That was about 2,600 lines with their tests.

The gain is too small and too uncertain for that. The code is not in this repository.
