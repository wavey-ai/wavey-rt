# Repairs behind the frame, against Blood, 26 December 2026

[`experiments/blood`](../../../../experiments/blood/README.md) is this transport written in the language Blood, with the same
packets. The [lab run just before this one](../2026-12-26-rust-vs-blood/README.md#where-blood-is-better) left one thing
that Blood does better: when viewers lose packets, slightly fewer frames come late from its pool server than from ours.
We have a setting that is meant for this, `RepairTiming::FrameEnd`. By default (`Spread`) the repairs of a frame leave
between its packets. With `FrameEnd` they leave behind its last packet, so that each can mend any loss in the frame, and
a viewer asks for what is still missing right behind them ([how it works](../../../PROTOCOL.md#3-recovery-and-pacing)).
It had only been measured on virtual links. The question here: does it close the gap on real paths?

**Yes.** With the setting at both ends 51% fewer frames were late than with Blood's pool server, and our server used
52% less CPU. Without it we still had 1.6% more late frames. It is an option and not the default,
[for reasons that this run does not touch](#why-it-is-not-the-default).

| File | What |
|---|---|
| [report.md](report.md) | The report of the lab's program for both labs together, with the comparisons of the rule below, every case and check, and the machines of each lab. Addresses were replaced by names |
| [runs.csv](runs.csv) | One line for each of the 320 runs, with the columns of the [earlier run's file](../2026-12-26-rust-vs-blood/runs.csv); `late_pct` is the share of late frames |

**The run.** Two labs at the same time, each with machines of its own: three Linodes with 8 dedicated CPUs
(AMD EPYC 9845), Linux, AES-256-GCM. The server was in Frankfurt, the viewers in London (a round trip of 13 ms) and
Washington (77 ms), the contributors in London; the report calls these machines `fra-srv`, `lon-tx` and `new-aud`.
Four rounds in each lab. A block is one case in one round: the five servers one after the other, in changing order.
In 42 of the 64 blocks the programs ran as they were built, in the others with their functions shuffled. 320 runs,
none without a result and none repeated.

The computer from which the labs were started restarted in the middle of the run, and both were fetched after that, at
15:05 UTC. The measurements were not affected. They ran on one of the lab's own machines, which went on
until 14:47 with at most 0.2 seconds between two runs.

**The programs.** Rust at `fc5fbb7` with `-C target-cpu=native`, Blood 0.0.23 also built for the processor it runs
on (`BLOOD_CPU=native`), both as in the earlier run. The contributors and the viewers are the same Rust program for every
server. The contributors always send with `Spread`.

| Name | Server | Repairs of the server | Setting of the viewers |
|---|---|---|---|
| `final-epoll` | Rust, `epoll` | `Spread` | `Spread` |
| `final-epoll-fe` | Rust, `epoll` | `FrameEnd` | `FrameEnd` |
| `blood-uring` | Blood, `io_uring` | between the packets; it has no such setting | `Spread` |
| `blood-pool` | Blood, work-stealing pool | the same | `Spread` |
| `blood-pool-fe` | Blood, work-stealing pool | the same | `FrameEnd` |

**The cases.** The eight fan-out cases of the earlier run in which viewers lose packets: 8 seconds of video at 24 frames a
second, each viewer with one stream. Half of the viewers are in each region, in `F1` all in Washington. Their latency
budget was 80 to 100 ms in London and 200 to 220 ms in Washington. Packets are dropped where they arrive, before the
kernel can join them, with a correlation of 25%, and counted: 4.97 to 5.02% were lost where 5% was asked for, 9.99 to
10.02% for 10%, 15.00% for 15% and 3.00 to 3.01% for 3%.

| Case | Viewers | Packets a frame | Loss |
|---|---:|---:|---|
| `F1` | 256 | 16 | a quarter of the viewers 5%, a quarter 10% |
| `F2` | 512 | 16 | the same |
| `F3a` | 1,024 | 16 | the same |
| `F3b` | 1,536 | 10 | a third 5% |
| `F3c` | 2,048 | 8 | a quarter 5%, a quarter 10% |
| `F3d` | 1,280 | 16 | a fifth 5%; the server sends 4.1 Gbit/s |
| `F4` | 512 | 16, and 48 for 128 of them | those 128, all in Washington, 15% |
| `F6` | 512 | 16 | half 5%; 16 contributors, and 3% on the way to the server |

## The rule, written before the runs

The text as it was, but for the names of two folders:

> **Written 14:06 UTC, 26 December, before the first paid run**
>
> Question: does RepairTiming::FrameEnd (both ends) close the gap in late frames to Blood's pool server?
> Two labs, four rounds each, eight fan-out cases with loss or many viewers, five engines.
>
> Main comparisons, geometric mean over the eight cases, 95% interval, as built:
> 1. p99 of final-epoll-fe against blood-pool. "Closed" = interval includes 0 or is below it, and its upper end is under +5%.
> 2. p99 and p95 of final-epoll-fe against final-epoll. "Better" = interval wholly below 0.
> 3. CPU of final-epoll-fe against final-epoll, and against blood-uring.
>
> F4 (15% loss) on its own: p99 of final-epoll-fe against both Blood servers.
>
> blood-pool-fe changes only the viewers (Rust programs). If it moves as much as final-epoll-fe does, the viewers' requests are what counts.
> It is described, not judged. All five engines and all eight cases are reported, whatever comes out.
>
> **Added 14:13 UTC, before any counted run of this lab**
>
> The delays come in steps (on time, one frame interval, two), so p95 and p99 over several cases jump when the share of late frames
> hardly moves. In the run of the morning (its two labs) final-epoll had 2.8% more late frames than blood-pool (1.3 to 4.1, relative)
> and 3.1% fewer than blood-uring (0.4 to 5.8 fewer), although the p95 at 2,048 viewers was 37 against 4 ms.
> So the share of late frames (late_frames / settled_frames of the viewers) becomes the main measure, with the same readings:
> "closed" = final-epoll-fe against blood-pool includes 0 or is below it. p95 and p99 are still reported as announced.

"The run of the morning" is the earlier run, 12:26 to 13:55 UTC. So the main measure was changed because of its
figures, seven minutes after the rule was written, when the labs had been started. The new text was saved at 14:13:37.
The first counted run began at 14:13:51 in one lab and at 14:14:44 in the other. The program that computes the figures
was finished at 14:14:05, before the first block had ended. Both measures give the same answer. (The page of the
earlier run has wider intervals for the two figures that the rule quotes: 1.1 to 4.5 more, and no difference shown
against `io_uring`. A bootstrap over all its blocks gives about those of the rule.)

## Results

Change of the first against the second, mean over the eight cases as built, 95% interval in brackets. Negative means
fewer late frames, less CPU or sooner. A frame is late if it comes more than half a frame interval after the viewer's
quickest frame. The p99 counts from that frame too, and is the one of the region where it is higher. A seventh comparison
and the p50 and p95 are in the report.

| | Late frames | CPU of the server | p99 of the delay |
|---|---:|---:|---:|
| `FrameEnd` against Blood with its pool | **−50.9%** (−52.1 to −49.7) | −52.1% (−52.6 to −51.7) | −32.0% (−36.2 to −27.5) |
| `FrameEnd` against Blood with `io_uring` | −52.8% (−53.8 to −51.8) | −44.0% (−44.5 to −43.5) | −36.8% (−40.8 to −32.6) |
| `FrameEnd` against `Spread` | −51.7% (−52.9 to −50.5) | −29.0% (−29.8 to −28.2) | −39.7% (−43.8 to −35.3) |
| `Spread` against Blood with its pool | **+1.6%** (+0.4 to +2.9) | −32.6% (−33.4 to −31.8) | +12.8% (+5.8 to +20.3) |
| `Spread` against Blood with `io_uring` | −2.3% (−3.8 to −0.7) | −21.1% (−22.0 to −20.2) | no difference shown (−1.8 to +11.8) |
| Blood with its pool, `FrameEnd` only at the viewers, against without | −9.9% (−10.9 to −8.9) | no difference shown (−0.8 to +0.3) | no difference shown (−4.0 to +3.2) |

By the rule:

1. The gap to Blood's pool server is closed, by the share of late frames and by the p99.
2. `FrameEnd` is better than `Spread`: the p99 as above, the p95 82.5% lower (80.1 to 84.6).
3. The server needs less CPU than with `Spread` and than Blood with `io_uring`, in every case.

With 15% loss (`F4`) no difference in the p99 is shown against either Blood server: 28.3% lower to 9.2% higher
against the pool, 18.9% lower to 6.1% higher against `io_uring` (all eight rounds). The late frames there are 59 and 61%
fewer.

**The p95 and p99 do not measure the gain.** They jump, as the rule says. Of the eight cases only one shows a difference
in the p99 against the pool, `F3d`: 1.6 of 100 frames were late in Washington and are 0.9 now, and so the p99
falls from 43 to 3 ms. In none of the other seven is a difference shown; together they are 8.5% sooner (3.4 to 13.3). The
32% is mostly that one jump.

Late frames of 100, median of the eight rounds:

| Case | Rust, `Spread` | Rust, `FrameEnd` | Blood, `io_uring` | Blood, pool | Blood, pool, `FrameEnd` at the viewers |
|---|---:|---:|---:|---:|---:|
| `F1`, 256 viewers | 5.66 | **2.68** | 5.68 | 5.40 | 5.33 |
| `F2`, 512 | 3.33 | **1.37** | 3.31 | 3.26 | 2.86 |
| `F3a`, 1,024 | 3.48 | **1.37** | 3.58 | 3.38 | 2.85 |
| `F3b`, 1,536 | 1.50 | **0.94** | 1.55 | 1.50 | 1.27 |
| `F3c`, 2,048 | 3.31 | **1.97** | 3.47 | 3.21 | 2.69 |
| `F3d`, 1,280, 4 Gbit/s | 0.97 | **0.46** | 1.01 | 0.96 | 0.84 |
| `F4`, 512, 15% loss | 2.09 | **0.75** | 1.94 | 1.80 | 1.78 |
| `F6`, 512, 16 contributors | 4.01 | **2.30** | 4.48 | 4.66 | 4.62 |

**With `Spread`, the default, the small gap is still there.** Case by case, over all rounds, we had more late frames
than the pool in four of the eight: 16% more with 15% loss (`F4`, 12.7 to 19.5), 5% in `F1`, 3% in `F3a` and `F3c`.
In `F6` we had 13% fewer (8.0 to 18.5), and in the other three no difference is shown. The 1.6% hides two
regions that differ (looked at afterwards). In Washington, where most of the late frames are, we had 5.1% more than the
pool (3.9 to 6.3), and more in every case but `F6`; in London 17% fewer (14.5 to 19.7, the six cases with loss there).

With 15% loss `Spread` is behind both Blood servers: 10.5% more late frames than `io_uring` too (5.5 to 15.7), and a p99
that is 27% higher than with the pool (16 to 40) and 33% higher than with `io_uring` (22 to 45).

**Most of the gain is the sender's.** Blood's pool server has about as many late frames as ours with `Spread`. With the
setting only at its viewers they were 10% fewer, not 51%.

## Looked at afterwards

Not in the rule; as built where a mean over cases is given.

- **Near and far viewers.** The setting at the viewers alone helps only in London: 64.3% fewer late frames from Blood's
  pool server (63.0 to 65.6, six cases), and no difference shown in Washington (2.0% fewer to 0.5% more, eight cases).
  A round trip of 13 ms fits into the 21 ms after which a frame is late, one of 77 ms does not. It did not help in
  `F6`, where packets are also lost on the way to the server (7.3% fewer to 2.8% more in London). With the setting at
  both ends our server had 91.8% fewer than the pool in London (91.1 to 92.5) and 43.1% fewer in Washington (41.9 to
  44.3): there only repairs help. The gain in Washington was smallest with small frames: 18% in `F3c` (8 packets) and
  24% in `F3b` (10), against 42 to 59% in the other cases.
- **Traffic.** Against `Spread` our server sent 0.7% fewer packets (0.6 to 0.8), and repeated 34% fewer. It made 21%
  fewer system calls, and the viewers used 5% less CPU.
- **The typical frame is not later.** Late frames are counted from each viewer's own quickest frame, which would hide a
  delay that all frames share. From the contributor's stamp to the whole frame the median was between 2.9 ms sooner
  and 0.02 ms later than with `Spread`, for each case and region (median of the eight pairs).
- **Longer bursts.** In `F4`, which has frames of 48 packets, the machine of the viewers in Washington dropped 132 to 367
  buffers in each run with `FrameEnd` because a socket was full, 1,959 in all; the server sent 23 million packets.
  With `Spread` it was 0 to 4 a run, with Blood none. The figures above contain these losses. (Corrected later the same
  day: this page called them packets. The kernel can join several packets into one such buffer, so more may have been
  lost.) The lab's viewer asks for only 128 KiB a socket, and `FrameEnd` sends a frame and its repairs in one go. On a
  virtual link the same viewer dropped 138 buffers with 64 KiB and none with 128 (six runs each); the library's own
  client dropped none with 64 KiB, 128 KiB or its default.
- **Lost for good** were 79 to 92 of the 11.8 million frames of each server.

## Why it is not the default

[PROTOCOL.md](../../../PROTOCOL.md#3-recovery-and-pacing) has four cases in which `FrameEnd` is worse than `Spread`. None of
them was set up in this run:

- keyframes that do not fit the queue of the link: many more were lost for good with the code of this run. The code
  since then has a rule for such a queue, and loses fewer than `Spread` in nearly all of these cases;
- many viewers served at the same moment through a queue that is counted in packets;
- a server that limits its own rate on its card, with a burst smaller than a frame and its repairs;
- a limit in the middle of the path that leaves some room: the typical frame then comes later.

Both ends can be set by themselves and nothing is negotiated. But a viewer without the setting asks for packets too
early where a frame and its repairs take more than about 4 ms. So give it to the viewers first.

## What this does not show

- **Our server with `FrameEnd` and viewers without it** was not run.
- **Links without room to spare, large keyframes, frames of fewer than 8 or more than 48 packets** were not part of it.
  PROTOCOL.md has what was measured of them on virtual links and in simulators.
- **Short latency budgets** were not either. Ours were six round trips or more in London and 2.6 to 2.9 in Washington.
- **It is not a matter of the language.** Where the repairs go is a rule of the sender. Blood's server could follow it
  too, and was not changed for this.
- The programs are the lab's own. The library's `Engine` and `Runtime` have not been compared with Blood.
- CPU is the time that the system charges to the processes under test. Work that the machine does elsewhere, such as
  network interrupts, is not in it.
- One kind of processor, and one build of each program; another build may differ by about 1%.
- Loss was made by us. A real path loses in other patterns.
