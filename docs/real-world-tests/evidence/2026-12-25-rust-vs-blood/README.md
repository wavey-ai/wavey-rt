# Rust against Blood, 25 December 2026

> **Repeated on [26 December](../2026-12-26-rust-vs-blood/README.md)** with newer programs, twice as many runs and packets
> lost as stated. The main README now has the figures of that run.

What the README's "Where things stand" of 25 December was taken from.

| File | What |
|---|---|
| [report.md](report.md) | The report of the lab run, as its program wrote it: every case, interval and check |
| [runs.csv](runs.csv) | One line for each of its 384 runs. `scripts/generate_rust_progress_chart.py` draws the chart from it |
| [after-the-lab.md](after-the-lab.md) | What was changed in Rust after that run, and what we measured of it |

**The run.** Three Linodes with 8 dedicated CPUs each (AMD EPYC 9845) in London, Frankfurt and Washington
(`new-aud` in the report), Linux, AES-256-GCM, everything built with `-C target-cpu=native`. Three rounds, the engines of a block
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
behind the point where Linux joins packets of one stream into a train. Linux does that only for a program that
asks for it (`UDP_GRO`), and only Rust with `epoll` asked. `netem` then dropped whole trains: 1.3 to 4.4 packets
at a time in our repeat, against one at a time for the other programs. The share of packets lost was the same. A
network loses packets before the receiving machine can join them. Our error correction answers bursts with more
repairs, and so Rust with `epoll` sent more. The trains are the cause, not Rust's way of receiving: when we
dropped the sender's trains whole, half way, Blood and the Rust of 23 December sent almost twice as many repairs
too.

**The same cases with packets lost before they are joined.** We repeated the five kinds of case with the old
rule and with a new one that drops single packets in the network card's driver, at random and independently of
each other. That is a model: a real path can also lose several packets in a row, and we have not measured one.
CPU of all programs of a case, Rust with `epoll` (`c2f7d10`) against Blood, medians, 95% interval in brackets:

| Case | Runs a side | Old rule | New rule |
|---|---:|---:|---:|
| like `s6_usuk5g`: 1 stream, 5% loss | 16 | +23.6% (+20.7 to +28.0) | −8.2% (−11.2 to −4.7) |
| like `s7_16cg`: 16 streams, 3% loss | 10 | −23.9% (−27.2 to −20.0) | −22.5% (−24.4 to −20.2) |
| like `s7_16cn`: the same, sender without `UDP_SEGMENT` | 10 | −25.7% (−29.1 to −23.5) | −24.3% (−26.9 to −22.2) |
| like `s8_32dc`: 32 streams from two senders, 5% loss | 12 | −20.9% (−22.7 to −19.4) | −20.7% (−21.6 to −18.8) |
| like `s8_64aud`: 64 streams to two receivers, 5% loss | 12 | −23.0% (−23.6 to −21.1) | −20.9% (−22.0 to −19.2) |

All ends of a case ran on one machine, over virtual links, for 4 seconds a run, with 2 processors for the first
row, 4 for the next two and all 8 for the last two. Every program delivered at least 99% of the frames in every
row. The virtual link is not the lab. In the case like `s7_16cn` it hardly joined packets (1.3 at a time), and
Rust sent no more repairs than Blood, where in the lab it sent ten times as many. In the other three cases with
several streams the old rule caused more extra repairs here than in the lab.

**Which way it moves the comparison.** In the case with one stream the old rule made Rust with `epoll` look much
worse than it is. In the four cases with 16 to 64 streams we can show no difference in the comparison: in the
largest two the sender had more to do under the old rule and the receiver less. That is not so in every shape.
With all 32 streams from one sender, which the lab did not have, the old rule made Rust look better: 33.9% less
CPU than Blood (32.6 to 35.1), against 22.2% with the new rule (20.6 to 23.9), 12 runs a side.

The published figures, and the 15.1% over all twelve cases, stay as they were measured. With the changes of all
five cases put in, the 15.1% would be between 16 and 17%; that is a calculation from runs on one machine, not a
measurement. The comparison of Blood with Rust with `io_uring` and with the Rust of 23 December is not affected:
none of these asked for trains. In the other three point-to-point cases with loss (`s1_loss5`, `s2_usuk5`,
`s4_relay`) the senders sent single packets and lost them on their own side, one by one, whichever program ran.

**Repairs with the new rule.** In four of the five cases Rust with `epoll` then sent as many repairs as Blood.
In the case like `s8_64aud` it still sent more on the virtual link, 17,900 against 11,900. That is not the
trains: in a second set of runs (12 a side) it sent 21,000 when it asked for them, 25,800 when it did not, our
code of today (`5ce0773`) 13,300 and Blood 11,600. We have not found the reason. Between two machines, over
their network cards, the difference was not there: in the same case Rust with `epoll` sent 5,300 to 5,800
repairs and the Rust of 23 December 5,400 to 5,700; under the old rule Rust with `epoll` sent 27,600 (three, two
and one run of 3 seconds). In cases like `s6_usuk5g` and `s7_16cg` the network cards gave the same picture as
the virtual link (one or two runs a side). Blood was not part of the runs over the network cards.

**The fan-out cases lost far less than their names say.** There `netem` was given a rate and a correlation,
`loss 5% 25%`. With a correlation it does not keep to the rate. Measured on the same kernel version:

| Asked for | Lost |
|---|---:|
| 5%, correlation 25% | 0.2% |
| 10%, correlation 25% | 1.7% |
| 15%, correlation 25% | 5.0% |
| 3%, correlation 25% (`F6`, towards the server) | 0.04% |

This was the same for every server. So were the trains: the viewers are one program for all servers, it asks for
trains, and it lost 2.6 to 2.7 packets at a time from each of the four servers we tried. On the way in to the
server (`F6`) no server asks for trains.

In a small repeat of `F1` (256 viewers, 10 runs a side, one machine) the comparison of CPU did not change. Rust
with `epoll` used 34.8% less than Blood with `io_uring` with the lab's rule (31.9 to 38.6) and 34.5% less with
true losses of 5 and 10% (33.0 to 36.4); against Blood with its pool it was 34.0% (30.2 to 36.2) and 33.4% (30.8
to 35.0). The delays did change, for all three servers alike: the slowest 5% of the frames came at least 0.7 to
1.7 ms late with the lab's rule, and about 42 ms late with true losses, which is the time from one frame to the
next. So the fan-out figures in the report, the delays above all, hold for the loss that there was, not for 5,
10 or 15%. We have not repeated the other fan-out cases. The fan-out lab of 23 December set its loss in the same
way, so its percentages were too high as well. They have been corrected in the main README, and
[`run_fanout_lab.py`](../../../../scripts/run_fanout_lab.py) now gives the rate alone.

**The lab's driver has been changed** to lose packets one by one on the receiving machine, before they are
joined, at the rate it states, and to count them. That version has passed a dry run on one machine, not a run
between regions.

**What CPU means here.** The processor time that the system charges to the processes under test. Work
that the machine does for them elsewhere, such as network interrupts, is not in it, so the whole machine
saves a smaller share than these processes do.
