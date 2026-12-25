# Rust against Blood, 25 December 2026

What the figures in the README's "Where things stand" are taken from.

| File | What |
|---|---|
| [report.md](report.md) | The report of the lab run, as its program wrote it: every case, interval and check |
| [runs.csv](runs.csv) | One line for each of its 384 runs. `scripts/generate_rust_progress_chart.py` draws the chart from it |
| [after-the-lab.md](after-the-lab.md) | What was changed in Rust after that run, and what we measured of it |

**The run.** Three Linodes with 8 dedicated CPUs each (AMD EPYC 9845) in London, Frankfurt and Newark,
Linux, AES-256-GCM, everything built with `-C target-cpu=native`. Three rounds, the engines of a block
one after the other in changing order.

**The programs.** `orig` is Rust at `ce92d12` (23 December), `final` is Rust at `c2f7d10`
(25 December, 12:33 UTC), each with the I/O that the name says (`final-uring-b256`: io_uring with
`--uring-batch-kb 256`). `blood`, `blood-uring` and `blood-pool` are `wavey-rt-blood` with Blood 0.0.22 and
the standard library of `wavey-ai/blood` at `559b4d3`. `final-tokio-local` is the server of `final` with its
wait on tokio. The programs that send to the fan-out server and watch it are the same for all: those of
`final`.

The scripts that ran the lab and computed the report (`driver/`) are not in this repository. The
point-to-point cases (`s1_` to `s8_`) are those of
[`run_beat_rust_shootout.py`](../../../../scripts/run_beat_rust_shootout.py).

**Which figures are quoted.** The README's changes in CPU are the report's `as built` figures: two of the
three rounds of each case. In the third round the functions of every program were shuffled. The p99 delay,
the memory and the chart use all three rounds.

**Packets sent.** Not in the report: with `epoll`, Rust sent more packets than the others in four of the
point-to-point cases with loss, nearly all of them repairs. Medians of three runs:

| Case | Rust, 23 December | Blood | Rust, `io_uring` | Rust, `epoll` |
|---|---:|---:|---:|---:|
| `s6_usuk5g`, 1 stream, 5% loss | 67,702 | 67,657 | 67,786 | 73,485 |
| `s8_64aud`, 64 streams, 5% loss | 273,433 | 273,396 | 273,142 | 299,586 |
| `s7_16cg`, 16 streams, 3% loss | 127,537 | 127,571 | 127,590 | 130,053 |
| `s7_16cn`, 16 streams, 3% loss | 127,560 | 127,587 | 127,585 | 129,640 |

In seven of the other eight cases the difference is below 0.5%; `s8_32dc` has two senders and was not counted.
The reason is not known yet.

**What CPU means here.** The processor time that the system charges to the processes under test. Work
that the machine does for them elsewhere, such as network interrupts, is not in it, so the whole machine
saves a smaller share than these processes do.
