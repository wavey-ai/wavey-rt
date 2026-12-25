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

**Packets sent.** Not in the report: with `epoll`, Rust sent more packets than the others in five of the
point-to-point cases with loss, nearly all of them repairs. Medians of three runs:

| Case | Rust, 23 December | Blood | Rust, `io_uring` | Rust, `epoll` |
|---|---:|---:|---:|---:|
| `s6_usuk5g`, 1 stream, 5% loss | 67,702 | 67,657 | 67,786 | 73,485 |
| `s8_64aud`, 64 streams, 5% loss | 273,433 | 273,396 | 273,142 | 299,586 |
| `s8_32dc`, 32 streams from two senders, 5% loss | 269,833 | 269,968 | 270,312 | 286,381 |
| `s7_16cg`, 16 streams, 3% loss | 127,537 | 127,571 | 127,590 | 130,053 |
| `s7_16cn`, 16 streams, 3% loss | 127,560 | 127,587 | 127,585 | 129,640 |

In the other seven cases the difference is below 0.5%. The reason is the way the lab lost packets.

## How the lab lost packets, and what that did to the figures

*Measured after the run, on 25 December, on two other machines (Zen 5, 8 CPUs, Linux 7.3.6).*

**Trains instead of packets.** In these five cases the loss was applied on the receiving machine, with `netem`,
behind the point where Linux joins packets of one stream into a train. Linux does that only for a program that asks for it
(`UDP_GRO`), and only Rust with `epoll` asked. `netem` then dropped whole trains: 2.7 to 4.6 packets at a time in our
repeat, against one at a time for the other programs. The share of packets lost was the same. A network
loses packets before the receiving machine can join them. Our error correction answers bursts with more repairs, and
so Rust with `epoll` sent more and used more CPU.

**The same cases with packets lost one by one.** We repeated three kinds of case with the old rule and with a new one that
drops single packets in the network card's driver, before Linux joins them. With the new rule all Rust programs sent the
same number of repairs. CPU of both ends, Rust with `epoll` (`c2f7d10`) against Blood, medians of 10 runs a side, 95%
interval in brackets:

| Case | Old rule | One by one |
|---|---:|---:|
| 1 stream, 80 Mbit/s, 5% loss (like `s6_usuk5g`) | +17.8% (+11.0 to +20.8) | −8.6% (−13.1 to −3.7) |
| 16 streams, 160 Mbit/s, 3% loss (like `s7_16cg`) | −25.1% (−27.0 to −22.4) | −26.7% (−28.8 to −24.9) |
| 32 streams, 160 Mbit/s, 5% loss (like the Newark half of `s8_64aud`) | −27.6% (−29.8 to −24.5) | −28.6% (−30.9 to −25.4) |

These runs were made on one machine, over a virtual link, for 4 seconds each. Between two machines, over their network cards, packets,
repairs and trains came out the same way (one or two runs a side, without Blood). In the cases with 16 and 32 streams Blood
delivered only 92 to 93% of the frames, in every run and with either rule. In the lab it delivered all of them, and we do not know the
reason, so the last two rows are less certain than the first.

**Which way it moves the comparison.** Against Rust with `epoll`, in these five cases. The published figures
for them, and the 15.1% over all twelve, stay as they were measured. With the three
changes of the table and nothing else, the 15.1% would be about 17%; that is a calculation, not a measurement. The comparison of Blood
with Rust with `io_uring` and with the Rust of 23 December is not affected: none of these asked for trains. In
the other three point-to-point cases with loss (`s1_loss5`, `s2_usuk5`, `s4_relay`) the senders sent single packets and lost
them on their own side, one by one, whichever program ran.

**The fan-out cases lost far less than their names say.** There `netem` was given a rate and a correlation,
`loss 5% 25%`. With a correlation it does not keep to the rate. Measured on the same kernel version:

| Asked for | Lost |
|---|---:|
| 5%, correlation 25% | 0.2% |
| 10%, correlation 25% | 1.7% |
| 15%, correlation 25% | 5.0% |
| 3%, correlation 25% (`F6`, towards the server) | 0.04% |

This was the same for every server. So were the trains: the viewers are one program for all servers, it asks
for trains, and it lost 2.6 to 2.7 packets at a time from each of the four servers we tried. On the way in to the server
(`F6`) no server asks for trains. In a small repeat of `F1` (256 viewers, five runs a side, one machine), Rust with `epoll` used 36% less CPU
than Blood with `io_uring` with the lab's rule, and 35% less with true losses of 5 and 10%; against Blood with its pool 31%
and 34%. We have not repeated the other fan-out cases. The published figures hold for the loss that there was, not
for 5, 10 or 15%.

**The next run** loses packets one by one, at the rate it states, and counts them.

**What CPU means here.** The processor time that the system charges to the processes under test. Work
that the machine does for them elsewhere, such as network interrupts, is not in it, so the whole machine
saves a smaller share than these processes do.
