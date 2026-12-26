# Rust against Blood, 26 December 2026

What the figures in the README's "Where things stand" are taken from. The run of
[25 December](../2026-12-25-rust-vs-blood/README.md) was repeated with newer programs on both sides, with
twice as many runs, and with the fault corrected that made the lab lose packets in the wrong way.

| File | What |
|---|---|
| [report.md](report.md) | The report as the lab's program wrote it, for both labs together: every case, interval and check. Behind it, for each lab, its machines, the benchmarks on one machine and the exchange between old Rust, new Rust and Blood. Addresses were replaced by names |
| [runs.csv](runs.csv) | One line for each of the 768 runs. `scripts/generate_rust_progress_chart.py` draws the chart from it |

**The run.** Two labs at the same time, each with machines of its own: three Linodes with 8 dedicated CPUs
(AMD EPYC 9845) in London, Frankfurt and Washington (`new-aud` in the report), Linux, AES-256-GCM. Three rounds in
each lab, the engines of a block one after the other in changing order. No run was without a result.

**The programs.** `orig` is Rust at `ce92d12` (23 December), `final` is Rust at `fc5fbb7` (26 December), both
built with `-C target-cpu=native`. `blood`, `blood-uring` and `blood-pool` are `wavey-rt-blood` with Blood
0.0.23, the newest release, and our additions to its standard library (`3202d133`).

**What was done so that Blood gets its best chance.**

- It is now built for the processor it runs on (`BLOOD_CPU=native`), as Rust always was. On 25 December it was
  built for any x86-64 with AVX2. On one EPYC 9845 this saves it 1.7% of its processor cycles on average over
  six cases (95%: 0.5 to 2.8).
- Its release is unchanged. Since 0.0.21 its runtime wakes a helper thread each time work is queued, which
  costs the pool server about 14% more CPU time with 256 viewers than our library for 0.0.22 (measured on a Zen 3
  machine). So `blood-pool` is slower here than it could be. Its `io_uring` servers do not use the pool.

**Packets were lost one by one, at the stated rate.** They are dropped where they arrive, before the kernel can
join them, and counted. In the fan-out cases that was 4.98 to 5.01% where 5% was asked for, 9.97 to 10.02% for
10% and 14.99 to 15.01% for 15%. On 25 December the fan-out cases lost far less than their names say, and one program lost whole trains of
packets.

## Results

Mean change over the cases, 95% interval in brackets. Negative means that the first one uses less, or is sooner.

| CPU | Fan-out server (9 cases) | Point to point (12 cases) |
|---|---:|---:|
| Rust with `epoll` against Rust of 23 December | −34.5% (−35.6 to −33.5) | −20.1% (−23.6 to −16.3) |
| Rust with `epoll` against Blood with `io_uring` | −20.4% (−21.6 to −19.2) | −20.6% (−23.8 to −17.2) |
| Rust with `epoll` against Blood with its pool | −31.3% (−32.4 to −30.2) | not run |
| Rust with `io_uring` against Blood with `io_uring` (fan-out: each viewer's packets sent at once, `--uring-batch-kb 0`) | +1.4% (+0.2 to +2.7) | −12.3% (−15.6 to −8.8) |
| Rust with `io_uring` and batches of 256 kB against Blood with `io_uring` | −33.1% (−34.0 to −32.1) | not run |

| p99 of the delay | Fan-out (9 cases) | Point to point (12 cases) |
|---|---:|---:|
| Rust with `epoll` against Rust of 23 December | −12.2% (−20.1 to −3.6) | −38.9% (−44.1 to −33.3) |
| Rust with `epoll` against Blood with `io_uring` | no difference shown (−2.6 to +6.7) | −55.5% (−59.5 to −51.1) |
| Rust with `epoll` against Blood with its pool | **+9.8%** (+3.9 to +16.0), but see below | not run |

Rust with `epoll` used less CPU than both of Blood's servers in each of the nine fan-out cases, and than Blood in
ten of the twelve point-to-point cases. In the other two, `s1_clean` and `s1_loss5`, no difference is shown.

Peak memory of the server with 2,048 viewers: 83 MB, against 484 for the Rust of 23 December, 479 for Blood
with `io_uring` and 668 with its pool.

The protocol alone, one thread and no network (`netsim`): 671 ms, against 769 for the Rust of 23 December and
828 for Blood.

## Where Blood is better

*This is about our default. Right after this run we ran the same cases with `RepairTiming::FrameEnd`, an option:
[51% fewer late frames than with Blood's pool server](../2026-12-26-frame-end/README.md).*

Late frames, when viewers lose packets. A frame counts as late here if its delay is more than half a frame interval
longer than that of the viewer's quickest frame; `late_pct` in runs.csv is their share.

- **Against its pool:** 2.8% more of our frames were late (1.1 to 4.5) over the eight cases with loss. With 256
  viewers that is 5.8 of 100 frames against 5.4, with 2,048 viewers 3.4 against 3.2. Against Blood with
  `io_uring` no difference is shown (6.5% fewer to 0.4% more).
- **With 15% loss (`F4`):** 2.1 of 100 frames against 1.8 with the pool, 17% more (12 to 23), and 1.9 with
  `io_uring`. This is the one case where the difference is large enough to matter. Our server sent 2% fewer
  packets there. The typical frame came sooner from ours (1.5 ms behind against 3.5 and 5.0).

**Read the p95 and p99 of the lossy fan-out cases with care.** The delays come in steps: a frame is on time, or it
waits for one more frame (42 ms at 24 a second), or for two. If 4.7 of 100 frames are late, the p95 is that of
a frame on time; if 5.1 are, it is a step higher. That is what happened with 2,048 viewers, in the worse of the
two regions: a p95 of 3.8 ms with the pool and 36.6 with ours. The p99 with 256 and 1,024 viewers (49 against
77 and 78 ms) is of the same kind. The 9.8% above is an average over such jumps.

## Compared with 25 December

The lead over Blood in fan-out has grown from 16.4 to 20.4%, but the lead over the Rust of 23 December has not
changed (34.2 and 34.5%). So the change comes from the other conditions, the true losses and the newer Blood, and
not from what we did in between. Those changes were mostly meant for the library's `Engine` and `Runtime`, for
`io_uring` and for the slowest packets.

- **Point to point, slowest 1%.** On 25 December ours came 19% later than those of the Rust of 23 December. Now
  they come 39% sooner. The two fixes for late packets and the corrected way of losing packets both have a part in
  that; the run cannot tell how much.
- **Our `io_uring` server that sends each viewer's packets at once.** It used 12% more CPU than Blood's, now 1.4%.
  (Our default is `epoll`. This page first called these the default settings of the `io_uring` server. They were
  asked for, in both runs; its defaults held back single packets of up to 8 kB in all. Since then it holds
  256 kB, as in the last line of the first table.)
- **Our own loop against tokio.** The same server used 4% less CPU waiting on tokio. Now it uses 4.6% less
  waiting on our loop (3.2 to 6.1).
- **`s1_loss5`, frames in time.** Ours 98.2%, Blood's 99.0%. On 25 December it was the other way round, 99.0%
  and 96.9%. With so few late frames (20 and 10 of 1,152) both can be chance.

## What this does not show

- The programs are the lab's own. The library's `Engine` and `Runtime` have not been compared with Blood.
- CPU is the time that the system charges to the processes under test. Work that the machine does elsewhere,
  such as network interrupts, is not in it.
- One kind of processor, and one build of each program; another build may differ by about 1%.
- Loss was made by us, 5 to 15% at random with some correlation. A real path loses in other patterns.
