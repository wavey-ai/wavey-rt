# Lab run 2, 2 labs together

CPU = rusage of the processes under test. Intervals are 95%, from runs paired inside a block; `not resolved` = no difference shown. For a single, noisy case they are nearer to 90%. Method: head of driver/analyze.py.


## In short

WAN, CPU of both ends, mean change over the cases, 6 rounds:

`As built` is the figure to quote: from the blocks that ran the programs with their functions in the order the build gave them. It holds for these builds; another build of the same source may differ by about 1% an engine, which is not in the interval.

* final-epoll against orig: as built -20.1% [-23.6, -16.3]; shuffled blocks included -21.1% [-23.9, -18.1], 12 cases; lab 1 alone -20.0% [-27.5, -11.8]; lab 2 alone -20.1% [-25.5, -14.3]
* final-uring against orig: as built -11.7% [-14.0, -9.3]; shuffled blocks included -11.9% [-13.8, -9.9], 12 cases; lab 1 alone -10.5% [-14.2, -6.6]; lab 2 alone -12.9% [-16.1, -9.6]
* final-epoll against blood: as built -20.6% [-23.8, -17.2]; shuffled blocks included -21.6% [-24.2, -18.9], 12 cases; lab 1 alone -22.8% [-26.6, -18.8]; lab 2 alone -18.2% [-22.9, -13.3]
* final-uring against blood: as built -12.3% [-15.6, -8.8]; shuffled blocks included -12.5% [-15.2, -9.6], 12 cases; lab 1 alone -13.7% [-20.9, -5.8]; lab 2 alone -10.8% [-13.1, -8.5]
* final-uring against final-epoll: as built +10.4% [+5.7, +15.4]; shuffled blocks included +11.6% [+7.7, +15.7], 12 cases; lab 1 alone +11.8% [+4.3, +19.9]; lab 2 alone +9.1% [+2.0, +16.6]
* orig against blood: as built -0.6% [-4.0, +2.9] not resolved; shuffled blocks included -0.7% [-3.4, +2.2] not resolved, 12 cases; lab 1 alone -3.5% [-10.0, +3.4] not resolved; lab 2 alone +2.4% [-2.4, +7.3] not resolved
* these intervals assume that the labs are alike, and contain no difference between them; `not resolved` in the table of the labs is weak evidence that they are
* collapsed runs: none

**Is our own loop at least 7% cheaper in CPU than the same server waiting on tokio?** **No.** server-mio on its own epoll loop used 4.6% less CPU (95% interval: 6.1% less to 3.2% less) than the same server waiting on tokio, over 9 fan-out cases and 6 rounds, at equal delivery (100.00% against 100.00% of the frames). That is the whole server. The shards alone, whose wait is the only difference, used 4.8% less CPU (95% interval: 6.2% less to 3.2% less). These figures are of the programs as they were built. In the blocks with their functions shuffled server-mio used 4.3% less CPU (95% interval: 6.3% less to 2.2% less).

Fan-out, CPU of the server, mean change over the cases, 6 rounds:

`As built` is the figure to quote: from the blocks that ran the programs with their functions in the order the build gave them. It holds for these builds; another build of the same source may differ by about 1% an engine, which is not in the interval.

* final-epoll against orig: as built -34.5% [-35.6, -33.5]; shuffled blocks included -34.8% [-35.6, -33.9], 9 cases; lab 1 alone -33.5% [-37.7, -29.1]; lab 2 alone -35.4% [-37.2, -33.5]
* final-uring against orig: as built -16.3% [-17.3, -15.4]; shuffled blocks included -16.5% [-17.2, -15.7], 9 cases; lab 1 alone -16.1% [-20.0, -12.0]; lab 2 alone -16.4% [-17.9, -15.0]
* final-uring-b256 against orig: as built -44.9% [-45.7, -44.1]; shuffled blocks included -44.9% [-45.6, -44.3], 9 cases; lab 1 alone -44.0% [-45.9, -42.1]; lab 2 alone -45.7% [-46.9, -44.4]
* final-epoll against blood-uring: as built -20.4% [-21.6, -19.2]; shuffled blocks included -20.5% [-21.4, -19.5], 9 cases; lab 1 alone -20.4% [-21.7, -19.0]; lab 2 alone -20.4% [-22.7, -18.0]
* final-uring against blood-uring: as built +1.4% [+0.2, +2.7]; shuffled blocks included +1.6% [+0.6, +2.6], 9 cases; lab 1 alone -0.1% [-1.7, +1.5] not resolved; lab 2 alone +3.0% [+1.1, +4.9]
* final-uring-b256 against blood-uring: as built -33.1% [-34.0, -32.1]; shuffled blocks included -32.9% [-33.7, -32.2], 9 cases; lab 1 alone -33.1% [-34.2, -32.0]; lab 2 alone -33.0% [-34.8, -31.2]
* final-epoll against blood-pool: as built -31.3% [-32.4, -30.2]; shuffled blocks included -31.7% [-32.6, -30.8], 9 cases; lab 1 alone -29.8% [-31.1, -28.4]; lab 2 alone -32.8% [-34.6, -31.0]
* final-uring against blood-pool: as built -12.5% [-13.6, -11.4]; shuffled blocks included -12.7% [-13.6, -11.8], 9 cases; lab 1 alone -11.9% [-13.4, -10.4]; lab 2 alone -13.1% [-14.7, -11.4]
* final-uring against final-epoll: as built +27.4% [+25.5, +29.3]; shuffled blocks included +27.7% [+26.2, +29.3], 9 cases; lab 1 alone +25.4% [+23.0, +27.9]; lab 2 alone +29.4% [+26.3, +32.5]
* final-uring-b256 against final-epoll: as built -16.0% [-16.9, -15.0]; shuffled blocks included -15.7% [-16.5, -14.9], 9 cases; lab 1 alone -16.0% [-17.3, -14.8]; lab 2 alone -15.9% [-17.1, -14.6]
* final-uring-b256 against final-uring: as built -34.0% [-35.0, -33.0]; shuffled blocks included -34.0% [-34.8, -33.2], 9 cases; lab 1 alone -33.1% [-34.1, -32.0]; lab 2 alone -35.0% [-36.4, -33.5]
* final-epoll against final-tokio-local: as built -4.6% [-6.1, -3.2]; shuffled blocks included -4.5% [-5.7, -3.3], 9 cases; lab 1 alone -4.2% [-6.2, -2.2]; lab 2 alone -5.0% [-8.0, -2.0]
* final-uring against final-tokio-local: as built +21.5% [+19.5, +23.5]; shuffled blocks included +22.0% [+20.4, +23.6], 9 cases; lab 1 alone +20.1% [+17.4, +22.9]; lab 2 alone +22.9% [+19.6, +26.3]
* these intervals assume that the labs are alike, and contain no difference between them; `not resolved` in the table of the labs is weak evidence that they are
* collapsed runs: orig 1 of 54, final-uring-contiguous 3 of 6

Commits: orig ce92d123b23d, final fc5fbb760f32, Blood's std 3202d133cdc6.


## WAN workloads

288 runs, 6 rounds, 12 cases.

### Change in CPU over all cases

Each line: mean change over the cases, every case weighing the same, with its 95% interval. Negative = the first engine uses less CPU.

| comparison | CPU | cases (95% each) | pairs | typical spread of one pair |
|---|---|---|---|---|
| final-epoll against orig | -21.1% [-23.9, -18.1] | 9 lower, 0 higher, 3 not resolved | 72 | 15.6% |
| final-uring against orig | -11.9% [-13.8, -9.9] | 7 lower, 2 higher, 3 not resolved | 72 | 9.3% |
| final-epoll against blood | -21.6% [-24.2, -18.9] | 10 lower, 0 higher, 2 not resolved | 72 | 14.7% |
| final-uring against blood | -12.5% [-15.2, -9.6] | 9 lower, 0 higher, 3 not resolved | 72 | 13.2% |
| final-uring against final-epoll | +11.6% [+7.7, +15.7] | 1 lower, 5 higher, 6 not resolved | 72 | 15.7% |
| orig against blood | -0.7% [-3.4, +2.2] not resolved | 1 lower, 2 higher, 9 not resolved | 72 | 12.1% |

### CPU per case, ms: median (range) of the runs that count

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s8_128aud | 2,074 (1,968 to 2,276) | 1,822 (1,667 to 1,926) | 2,862 (2,720 to 3,058) | 2,301 (2,204 to 2,537) |
| s1_clean | 844 (575 to 1,357) | 1,052 (892 to 1,294) | 992 (885 to 1,148) | 1,078 (736 to 1,295) |
| s8_64aud | 2,885 (2,784 to 3,022) | 3,113 (3,031 to 3,299) | 3,648 (3,521 to 3,877) | 3,500 (3,420 to 3,720) |
| s1_loss5 | 504 (370 to 817) | 596 (400 to 819) | 530 (418 to 639) | 616 (502 to 707) |
| s6_gso320 | 334 (310 to 341) | 398 (380 to 414) | 510 (499 to 538) | 507 (492 to 533) |
| s4_relay | 1,072 (784 to 1,385) | 1,185 (1,110 to 1,554) | 1,316 (1,056 to 1,586) | 1,486 (1,304 to 1,513) |
| s6_gso160 | 238 (227 to 256) | 293 (284 to 305) | 370 (361 to 377) | 376 (368 to 388) |
| s8_32dc | 2,354 (2,213 to 2,429) | 2,442 (2,395 to 2,545) | 2,847 (2,741 to 3,080) | 2,781 (2,732 to 2,958) |
| s6_usuk5g | 275 (260 to 304) | 277 (254 to 296) | 406 (384 to 428) | 343 (325 to 349) |
| s2_usuk5 | 551 (413 to 642) | 687 (609 to 786) | 603 (470 to 715) | 684 (461 to 761) |
| s7_16cn | 1,553 (1,454 to 1,959) | 1,680 (1,529 to 1,972) | 1,883 (1,571 to 1,939) | 2,021 (1,879 to 2,282) |
| s7_16cg | 1,004 (986 to 1,039) | 1,075 (1,062 to 1,111) | 1,219 (1,202 to 1,257) | 1,234 (1,220 to 1,295) |

### CPU change per case, with 95% intervals

| case | final-epoll / orig | final-uring / orig | final-epoll / blood | final-uring / blood | final-uring / final-epoll | orig / blood |
|---|---|---|---|---|---|---|
| s8_128aud | -27.3% [-31.5, -22.8] | -37.4% [-40.4, -34.3] | -10.2% [-16.0, -4.1] | -22.7% [-27.3, -17.9] | -13.9% [-19.8, -7.7] | +23.5% [+16.7, +30.6] |
| s1_clean | -15.3% [-40.9, +21.4] not resolved | +5.6% [-9.9, +23.9] not resolved | -19.1% [-34.8, +0.3] not resolved | +0.9% [-12.9, +16.8] not resolved | +24.7% [-9.5, +71.9] not resolved | -4.5% [-24.5, +20.7] not resolved |
| s8_64aud | -20.6% [-25.5, -15.4] | -14.1% [-17.4, -10.6] | -17.6% [-22.4, -12.6] | -10.8% [-15.5, -5.9] | +8.3% [+1.8, +15.2] | +3.8% [-1.1, +8.9] not resolved |
| s1_loss5 | -3.3% [-19.1, +15.7] not resolved | +14.1% [+2.5, +27.1] | -14.9% [-35.8, +12.8] not resolved | +0.4% [-26.0, +36.1] not resolved | +18.0% [-1.7, +41.6] not resolved | -12.1% [-28.7, +8.5] not resolved |
| s6_gso320 | -35.9% [-40.4, -31.1] | -22.3% [-25.3, -19.2] | -35.4% [-39.6, -30.9] | -21.7% [-26.0, -17.1] | +21.2% [+13.4, +29.7] | +0.8% [-4.3, +6.1] not resolved |
| s4_relay | -17.4% [-24.3, -9.9] | -3.3% [-16.7, +12.2] not resolved | -25.5% [-36.1, -13.1] | -12.7% [-21.5, -3.0] | +17.1% [-3.6, +42.2] not resolved | -9.7% [-18.9, +0.4] not resolved |
| s6_gso160 | -35.4% [-39.6, -30.8] | -20.4% [-23.8, -16.9] | -36.8% [-41.2, -32.1] | -22.2% [-27.0, -17.2] | +23.1% [+14.2, +32.7] | -2.3% [-7.3, +2.9] not resolved |
| s8_32dc | -18.7% [-23.7, -13.3] | -14.7% [-18.6, -10.6] | -17.0% [-21.8, -11.9] | -12.9% [-17.4, -8.1] | +4.9% [-1.6, +11.9] not resolved | +2.1% [-2.8, +7.2] not resolved |
| s6_usuk5g | -31.8% [-37.2, -25.9] | -31.6% [-34.5, -28.6] | -18.3% [-24.0, -12.3] | -18.1% [-22.8, -13.1] | +0.3% [-7.6, +9.0] not resolved | +19.8% [+13.8, +26.0] |
| s2_usuk5 | -9.9% [-26.0, +9.8] not resolved | +18.3% [+5.9, +32.0] | -19.3% [-31.7, -4.7] | +5.8% [-6.3, +19.6] not resolved | +31.2% [+8.8, +58.2] | -10.5% [-19.3, -0.8] |
| s7_16cn | -12.2% [-21.3, -2.0] | -7.4% [-16.8, +3.0] not resolved | -21.0% [-30.7, -9.9] | -16.7% [-27.8, -3.8] | +5.4% [-5.4, +17.5] not resolved | -10.0% [-21.3, +2.9] not resolved |
| s7_16cg | -17.6% [-22.4, -12.5] | -11.6% [-14.9, -8.2] | -19.1% [-23.6, -14.3] | -13.2% [-17.5, -8.6] | +7.3% [+1.0, +13.9] | -1.8% [-6.3, +3.0] not resolved |

### Collapsed and incomplete runs

Collapsed: steady viewers got under 98% of their frames (s1_loss5: 90%). p: Fisher's exact test against orig on the same cases.

| engine | collapsed | p | incomplete | where (delivery to steady viewers) |
|---|---|---|---|---|
| orig | 0 of 72 |  | 0 |  |
| final-epoll | 0 of 72 | 1.00 | 0 |  |
| final-uring | 0 of 72 | 1.00 | 0 |  |
| blood | 0 of 72 | 1.00 | 0 |  |

### Frames delivered to steady viewers, %, where some run lost any: median (range), collapsed runs included

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s1_loss5 | 98.2 (96.9 to 99.5) | 98.2 (97.4 to 99.5) | 97.9 (96.9 to 99.0) | 99.0 (99.0 to 100.0) |
| s6_usuk5g | 100.0 (99.5 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (99.5 to 100.0) |
| s2_usuk5 | 100.0 (100.0 to 100.0) | 100.0 (99.5 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (99.5 to 100.0) |

### Delivery delay, p50, ms: median (range)

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s8_128aud | 0.06 (0.06 to 0.07) | 0.03 (0.02 to 0.04) | 0.12 (0.09 to 0.13) | 0.09 (0.08 to 0.11) |
| s1_clean | 0.24 (0.20 to 0.78) | 0.32 (0.25 to 0.52) | 0.26 (0.20 to 0.31) | 0.88 (0.41 to 1.08) |
| s8_64aud | 0.07 (0.07 to 0.08) | 0.03 (0.02 to 0.05) | 0.13 (0.11 to 0.15) | 0.11 (0.09 to 0.12) |
| s1_loss5 | 0.05 (0.01 to 0.07) | 0.01 (0.01 to 0.01) | 0.12 (0.07 to 0.13) | 0.03 (0.02 to 0.15) |
| s6_gso320 | 0.15 (0.10 to 0.18) | 0.09 (0.06 to 0.12) | 0.18 (0.13 to 0.22) | 0.17 (0.11 to 0.21) |
| s4_relay | 0.53 (0.33 to 0.76) | 0.54 (0.35 to 1.63) | 0.80 (0.35 to 1.28) | 1.12 (0.90 to 1.74) |
| s6_gso160 | 0.10 (0.09 to 0.19) | 0.10 (0.07 to 0.13) | 0.13 (0.09 to 0.20) | 0.20 (0.10 to 0.22) |
| s8_32dc | 0.07 (0.07 to 0.07) | 0.02 (0.02 to 0.02) | 0.10 (0.10 to 0.12) | 0.08 (0.06 to 0.08) |
| s6_usuk5g | 0.08 (0.07 to 0.08) | 0.02 (0.01 to 0.04) | 0.10 (0.09 to 0.14) | 0.11 (0.04 to 0.17) |
| s2_usuk5 | 0.05 (0.02 to 0.08) | 0.01 (0.01 to 0.03) | 0.11 (0.04 to 0.15) | 0.05 (0.05 to 0.07) |
| s7_16cn | 0.07 (0.07 to 0.07) | 0.02 (0.02 to 0.03) | 0.11 (0.10 to 0.14) | 0.10 (0.06 to 0.13) |
| s7_16cg | 0.07 (0.06 to 0.07) | 0.02 (0.02 to 0.04) | 0.10 (0.07 to 0.11) | 0.09 (0.07 to 0.10) |

### Delivery delay, p95, ms: median (range)

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s8_128aud | 0.17 (0.14 to 0.19) | 0.15 (0.13 to 0.19) | 0.50 (0.28 to 0.58) | 0.65 (0.51 to 0.87) |
| s1_clean | 0.58 (0.40 to 2.05) | 0.87 (0.76 to 2.43) | 1.16 (0.70 to 1.38) | 1.46 (1.01 to 1.81) |
| s8_64aud | 0.16 (0.13 to 0.20) | 0.16 (0.10 to 0.18) | 0.36 (0.30 to 0.45) | 0.36 (0.31 to 0.60) |
| s1_loss5 | 0.06 (0.01 to 0.10) | 0.02 (0.01 to 0.04) | 0.25 (0.18 to 0.54) | 0.57 (0.26 to 0.79) |
| s6_gso320 | 0.21 (0.19 to 0.30) | 0.20 (0.16 to 0.28) | 0.26 (0.23 to 0.33) | 0.27 (0.20 to 0.28) |
| s4_relay | 1.67 (0.90 to 1.88) | 1.67 (1.04 to 11.55) | 2.00 (1.47 to 3.57) | 2.56 (2.28 to 3.08) |
| s6_gso160 | 0.19 (0.17 to 0.28) | 0.20 (0.16 to 0.23) | 0.20 (0.16 to 0.30) | 0.25 (0.23 to 0.30) |
| s8_32dc | 0.12 (0.10 to 0.15) | 0.11 (0.08 to 0.14) | 0.28 (0.25 to 0.31) | 0.29 (0.25 to 0.34) |
| s6_usuk5g | 0.10 (0.07 to 0.11) | 0.04 (0.03 to 0.05) | 0.19 (0.17 to 0.23) | 0.41 (0.32 to 0.60) |
| s2_usuk5 | 0.06 (0.02 to 0.09) | 0.02 (0.01 to 0.06) | 0.26 (0.18 to 0.51) | 0.62 (0.14 to 0.73) |
| s7_16cn | 0.15 (0.11 to 0.18) | 0.10 (0.08 to 0.19) | 0.30 (0.24 to 0.33) | 0.32 (0.24 to 0.43) |
| s7_16cg | 0.13 (0.11 to 0.15) | 0.11 (0.08 to 0.12) | 0.24 (0.21 to 0.30) | 0.30 (0.24 to 0.36) |

### Delivery delay, p99, ms: median (range)

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s8_128aud | 0.32 (0.29 to 0.44) | 0.38 (0.31 to 0.46) | 0.87 (0.56 to 1.23) | 1.20 (0.89 to 1.64) |
| s1_clean | 1.12 (0.52 to 2.31) | 1.66 (1.05 to 2.55) | 1.53 (0.96 to 2.16) | 1.63 (1.23 to 2.32) |
| s8_64aud | 0.27 (0.24 to 0.35) | 0.30 (0.27 to 0.34) | 0.71 (0.44 to 0.82) | 0.82 (0.71 to 0.94) |
| s1_loss5 | 0.08 (0.05 to 0.15) | 0.12 (0.06 to 0.56) | 0.27 (0.20 to 0.54) | 0.59 (0.28 to 0.79) |
| s6_gso320 | 0.28 (0.24 to 0.58) | 0.25 (0.21 to 0.33) | 0.30 (0.24 to 0.63) | 0.30 (0.23 to 0.32) |
| s4_relay | 81.59 (76.74 to 85.71) | 77.36 (76.24 to 90.52) | 81.28 (77.22 to 82.13) | 78.80 (77.47 to 87.10) |
| s6_gso160 | 0.27 (0.22 to 0.38) | 0.24 (0.21 to 0.32) | 0.34 (0.20 to 0.79) | 0.29 (0.27 to 0.64) |
| s8_32dc | 0.20 (0.15 to 0.21) | 0.18 (0.16 to 0.25) | 0.39 (0.31 to 0.48) | 0.64 (0.55 to 0.94) |
| s6_usuk5g | 0.17 (0.13 to 0.27) | 0.16 (0.14 to 0.22) | 0.20 (0.17 to 0.24) | 0.42 (0.33 to 0.61) |
| s2_usuk5 | 0.19 (0.13 to 0.22) | 0.15 (0.09 to 0.17) | 0.28 (0.18 to 0.51) | 0.63 (0.15 to 0.75) |
| s7_16cn | 0.29 (0.20 to 0.31) | 0.25 (0.12 to 0.29) | 0.50 (0.29 to 0.83) | 0.68 (0.47 to 1.33) |
| s7_16cg | 0.22 (0.18 to 0.27) | 0.19 (0.17 to 0.25) | 0.37 (0.25 to 0.52) | 0.70 (0.33 to 0.87) |

### p99 delay over all cases

| comparison | p99 |
|---|---|
| final-epoll against orig | -38.9% [-44.1, -33.3] |
| final-uring against orig | -39.0% [-45.2, -32.1] |
| final-epoll against blood | -55.5% [-59.5, -51.1] |
| final-uring against blood | -55.6% [-60.4, -50.1] |
| final-uring against final-epoll | -0.2% [-9.7, +10.4] not resolved |
| orig against blood | -27.2% [-34.4, -19.1] |

### Peak memory (the larger end), MB

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s8_128aud | 33 (30 to 38) | 34 (31 to 39) | 81 (80 to 86) | 48 (47 to 51) |
| s1_clean | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) |
| s8_64aud | 26 (21 to 26) | 27 (23 to 28) | 50 (46 to 50) | 39 (35 to 40) |
| s1_loss5 | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) |
| s6_gso320 | 7 (7 to 8) | 8 (7 to 8) | 8 (8 to 8) | 9 (9 to 9) |
| s4_relay | 7 (7 to 7) | 7 (7 to 7) | 8 (8 to 9) | 10 (10 to 10) |
| s6_gso160 | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) |
| s8_32dc | 20 (19 to 20) | 19 (19 to 20) | 30 (30 to 31) | 32 (31 to 32) |
| s6_usuk5g | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) | 8 (8 to 8) |
| s2_usuk5 | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) | 8 (8 to 8) |
| s7_16cn | 11 (11 to 12) | 12 (11 to 12) | 16 (15 to 17) | 19 (17 to 19) |
| s7_16cg | 12 (11 to 12) | 11 (11 to 12) | 17 (15 to 17) | 19 (17 to 19) |


## Fan-out server

456 runs, 6 rounds, 9 cases.

CPU and delay of engines that have no column here: final-epoll-contiguous, final-epoll-join0, final-epoll-join1, final-epoll-join4, final-epoll-striped, final-uring-b64, final-uring-conn, final-uring-contiguous, final-uring-striped under "One option at a time"; final-tokio-tasks under "Why is the p95 delay of one task per viewer lower?".

### Change in CPU over all cases

Each line: mean change over the cases, every case weighing the same, with its 95% interval. Negative = the first engine uses less CPU.

| comparison | CPU | cases (95% each) | pairs | typical spread of one pair |
|---|---|---|---|---|
| final-epoll against orig | -34.8% [-35.6, -33.9] | 9 lower, 0 higher, 0 not resolved | 53 | 4.8% |
| final-uring against orig | -16.5% [-17.2, -15.7] | 9 lower, 0 higher, 0 not resolved | 53 | 3.2% |
| final-uring-b256 against orig | -44.9% [-45.6, -44.3] | 9 lower, 0 higher, 0 not resolved | 53 | 4.4% |
| final-epoll against blood-uring | -20.5% [-21.4, -19.5] | 9 lower, 0 higher, 0 not resolved | 54 | 4.6% |
| final-uring against blood-uring | +1.6% [+0.6, +2.6] | 2 lower, 3 higher, 4 not resolved | 54 | 3.6% |
| final-uring-b256 against blood-uring | -32.9% [-33.7, -32.2] | 9 lower, 0 higher, 0 not resolved | 54 | 4.2% |
| final-epoll against blood-pool | -31.7% [-32.6, -30.8] | 9 lower, 0 higher, 0 not resolved | 54 | 4.9% |
| final-uring against blood-pool | -12.7% [-13.6, -11.8] | 9 lower, 0 higher, 0 not resolved | 54 | 3.7% |
| final-uring against final-epoll | +27.7% [+26.2, +29.3] | 0 lower, 9 higher, 0 not resolved | 54 | 4.5% |
| final-uring-b256 against final-epoll | -15.7% [-16.5, -14.9] | 8 lower, 0 higher, 1 not resolved | 54 | 3.5% |
| final-uring-b256 against final-uring | -34.0% [-34.8, -33.2] | 9 lower, 0 higher, 0 not resolved | 54 | 4.6% |
| final-epoll against final-tokio-local | -4.5% [-5.7, -3.3] | 6 lower, 0 higher, 3 not resolved | 54 | 4.5% |
| final-uring against final-tokio-local | +22.0% [+20.4, +23.6] | 0 lower, 9 higher, 0 not resolved | 54 | 5.0% |

### CPU per case, ms: median (range) of the runs that count

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F3c-2048v-hetero | 23,332 (19,539 to 25,475) | 29,297 (27,066 to 31,049) | 19,154 (16,818 to 20,210) | 32,385 (31,365 to 34,089) | 28,625 (26,858 to 30,522) | 32,325 (30,698 to 34,797) | 24,812 (21,085 to 26,332) |
| F5-512v-pq-churn | 6,026 (5,554 to 6,184) | 7,237 (6,479 to 7,584) | 6,009 (5,673 to 6,180) | 10,225 (9,417 to 10,545) | 7,649 (6,917 to 7,924) | 8,483 (7,950 to 8,643) | 6,421 (5,582 to 6,772) |
| F6-16c-512v-lossy-m2m | 11,731 (10,814 to 13,110) | 14,397 (13,791 to 15,942) | 10,306 (9,218 to 11,727) | 15,613 (14,821 to 17,268) | 13,410 (12,171 to 15,262) | 15,765 (15,119 to 16,738) | 12,435 (11,603 to 13,996) |
| F4-512v-skew-15pct | 19,898 (17,683 to 21,369) | 24,068 (22,448 to 25,463) | 14,543 (12,364 to 16,734) | 28,540 (26,225 to 30,105) | 25,140 (22,417 to 27,139) | 28,672 (27,425 to 30,995) | 20,796 (17,685 to 22,025) |
| F3b-1536v-hetero | 16,790 (14,994 to 17,382) | 21,529 (19,323 to 22,637) | 14,940 (13,818 to 15,313) | 25,676 (24,664 to 26,871) | 21,175 (19,718 to 22,242) | 24,045 (22,389 to 25,121) | 17,889 (15,690 to 18,976) |
| F3d-1280v-4gbps-cliff | 14,737 (12,844 to 16,155) | 19,084 (17,294 to 20,587) | 12,812 (12,251 to 13,667) | 24,592 (23,494 to 25,803) | 19,573 (17,829 to 20,851) | 22,664 (21,447 to 23,716) | 15,684 (13,864 to 17,185) |
| F1-256v-hetero | 5,680 (4,889 to 5,833) | 7,290 (6,673 to 7,819) | 4,617 (3,916 to 4,860) | 8,601 (7,867 to 9,039) | 6,796 (6,288 to 7,385) | 8,101 (7,984 to 8,571) | 5,548 (5,226 to 6,387) |
| F3a-1024v-hetero | 17,118 (16,347 to 21,005) | 23,849 (22,691 to 26,922) | 13,830 (13,008 to 15,685) | 27,903 (27,628 to 31,077) | 23,335 (22,531 to 26,383) | 28,323 (27,108 to 30,716) | 18,482 (16,553 to 21,196) |
| F2-512v-2region-hetero | 10,771 (9,606 to 11,624) | 13,677 (13,176 to 15,002) | 8,549 (7,842 to 9,421) | 15,847 (14,763 to 16,889) | 13,140 (12,176 to 14,011) | 15,593 (14,733 to 16,486) | 11,179 (9,631 to 12,145) |

### CPU change per case, with 95% intervals

| case | final-epoll / orig | final-uring / orig | final-uring-b256 / orig | final-epoll / blood-uring | final-uring / blood-uring | final-uring-b256 / blood-uring | final-epoll / blood-pool | final-uring / blood-pool | final-uring / final-epoll | final-uring-b256 / final-epoll | final-uring-b256 / final-uring | final-epoll / final-tokio-local | final-uring / final-tokio-local |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| F3c-2048v-hetero | -30.2% [-34.9, -25.1] | -10.7% [-13.1, -8.2] | -43.0% [-45.8, -40.2] | -20.4% [-24.7, -15.9] | +1.8% [-0.3, +4.0] not resolved | -35.1% [-37.5, -32.5] | -30.0% [-34.2, -25.6] | -10.4% [-12.5, -8.4] | +28.0% [+21.9, +34.3] | -18.4% [-21.0, -15.7] | -36.2% [-38.2, -34.2] | -4.8% [-7.8, -1.7] | +21.8% [+16.1, +27.9] |
| F5-512v-pq-churn | -40.8% [-43.8, -37.6] | -28.9% [-31.4, -26.4] | -40.6% [-43.6, -37.5] | -20.5% [-25.2, -15.5] | -4.6% [-7.0, -2.1] | -20.3% [-25.0, -15.3] | -29.3% [-31.4, -27.2] | -15.1% [-18.4, -11.8] | +20.1% [+14.1, +26.4] | +0.3% [-1.4, +2.0] not resolved | -16.5% [-20.8, -11.8] | -4.9% [-11.8, +2.5] not resolved | +14.2% [+10.3, +18.3] |
| F6-16c-512v-lossy-m2m | -25.0% [-27.6, -22.4] | -7.3% [-8.6, -5.9] | -34.5% [-37.6, -31.2] | -12.6% [-15.8, -9.4] | +8.1% [+3.4, +13.0] | -23.6% [-26.0, -21.2] | -25.0% [-28.1, -21.7] | -7.2% [-10.8, -3.5] | +23.7% [+20.0, +27.6] | -12.6% [-15.8, -9.3] | -29.3% [-32.5, -26.0] | -6.0% [-9.1, -2.7] | +16.3% [+13.1, +19.6] |
| F4-512v-skew-15pct | -30.3% [-32.2, -28.3] | -15.6% [-17.5, -13.8] | -48.6% [-51.4, -45.5] | -20.6% [-23.7, -17.5] | -3.9% [-7.4, -0.3] | -41.4% [-44.3, -38.4] | -31.7% [-34.4, -28.9] | -17.3% [-19.2, -15.3] | +21.0% [+16.5, +25.7] | -26.2% [-29.5, -22.7] | -39.0% [-43.0, -34.7] | -2.8% [-5.8, +0.3] not resolved | +17.6% [+13.0, +22.5] |
| F3b-1536v-hetero | -36.1% [-39.1, -32.9] | -16.7% [-20.1, -13.1] | -42.8% [-44.5, -41.0] | -22.0% [-25.7, -18.1] | +1.7% [-3.1, +6.8] not resolved | -30.1% [-32.6, -27.6] | -31.2% [-34.4, -27.9] | -10.3% [-14.6, -5.9] | +30.4% [+25.4, +35.5] | -10.5% [-12.7, -8.1] | -31.3% [-33.5, -29.0] | -5.8% [-9.7, -1.7] | +22.8% [+16.6, +29.2] |
| F3d-1280v-4gbps-cliff | -40.2% [-43.1, -37.1] | -22.8% [-25.2, -20.3] | -47.6% [-48.7, -46.4] | -24.0% [-26.7, -21.3] | -1.9% [-5.1, +1.4] not resolved | -33.5% [-35.9, -30.9] | -34.9% [-37.9, -31.7] | -15.9% [-18.4, -13.4] | +29.1% [+24.6, +33.9] | -12.4% [-16.3, -8.3] | -32.2% [-34.5, -29.7] | -4.8% [-9.0, -0.5] | +22.9% [+17.2, +28.8] |
| F1-256v-hetero | -35.6% [-38.5, -32.5] | -15.0% [-16.7, -13.2] | -47.4% [-49.6, -45.1] | -19.0% [-22.9, -15.0] | +6.8% [+3.5, +10.2] | -33.9% [-37.2, -30.5] | -33.0% [-37.0, -28.7] | -11.6% [-16.0, -7.1] | +31.9% [+26.4, +37.7] | -18.4% [-20.3, -16.4] | -38.1% [-40.8, -35.3] | -3.1% [-8.1, +2.3] not resolved | +27.8% [+20.9, +35.2] |
| F3a-1024v-hetero | -40.3% [-43.6, -36.8] | -17.2% [-21.7, -12.5] | -52.1% [-54.3, -49.7] | -25.5% [-28.5, -22.4] | +1.0% [-2.2, +4.4] not resolved | -40.9% [-42.5, -39.3] | -37.7% [-41.1, -34.1] | -15.4% [-18.3, -12.5] | +35.7% [+27.8, +43.9] | -20.7% [-23.6, -17.7] | -41.5% [-43.3, -39.6] | -4.7% [-8.0, -1.2] | +29.3% [+21.5, +37.7] |
| F2-512v-2region-hetero | -32.6% [-34.4, -30.8] | -11.9% [-14.8, -8.9] | -46.0% [-47.6, -44.4] | -18.6% [-20.8, -16.4] | +6.4% [+2.2, +10.7] | -34.8% [-36.4, -33.2] | -31.5% [-33.7, -29.2] | -10.5% [-13.1, -7.7] | +30.7% [+25.2, +36.5] | -19.9% [-22.2, -17.6] | -38.7% [-41.5, -35.8] | -3.6% [-6.4, -0.7] | +26.0% [+19.0, +33.4] |

### Collapsed and incomplete runs

Collapsed: steady viewers got under 98% of their frames (s1_loss5: 90%). p: Fisher's exact test against orig on the same cases.

| engine | collapsed | p | incomplete | where (delivery to steady viewers) |
|---|---|---|---|---|
| orig | 1 of 54 |  | 0 | F3a-1024v-hetero: 95% |
| final-epoll | 0 of 54 | 1.00 | 0 |  |
| final-uring | 0 of 54 | 1.00 | 0 |  |
| final-uring-b256 | 0 of 54 | 1.00 | 0 |  |
| blood-uring | 0 of 54 | 1.00 | 0 |  |
| blood-pool | 0 of 54 | 1.00 | 0 |  |
| final-tokio-local | 0 of 54 | 1.00 | 0 |  |
| final-epoll-contiguous | 0 of 6 | 1.00 | 0 |  |
| final-epoll-join0 | 0 of 6 | 1.00 | 0 |  |
| final-epoll-join1 | 0 of 6 | 1.00 | 0 |  |
| final-epoll-join4 | 0 of 6 | 1.00 | 0 |  |
| final-epoll-striped | 0 of 6 | 1.00 | 0 |  |
| final-tokio-tasks | 0 of 6 | 1.00 | 0 |  |
| final-uring-b64 | 0 of 18 | 1.00 | 0 |  |
| final-uring-conn | 0 of 12 | 1.00 | 0 |  |
| final-uring-contiguous | 3 of 6 | 0.18 | 0 | F4-512v-skew-15pct: 94% (1,887 datagrams dropped at full sockets), 97% (510 datagrams dropped at full sockets), 97% (603 datagrams dropped at full sockets) |
| final-uring-striped | 0 of 6 | 1.00 | 0 |  |

### Frames delivered to steady viewers, %, where some run lost any: median (range), collapsed runs included

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F3c-2048v-hetero | 100.0 (100.0 to 100.0) | 100.0 (99.8 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (99.3 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) |
| F4-512v-skew-15pct | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) |
| F3a-1024v-hetero | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (94.9 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) |

### Delivery delay, p50, ms: median (range)

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F3c-2048v-hetero | 1.05 (0.95 to 1.21) | 1.31 (1.21 to 1.57) | 0.81 (0.73 to 0.92) | 1.34 (1.27 to 1.50) | 1.00 (0.84 to 1.21) | 0.81 (0.67 to 0.94) | 1.03 (0.92 to 1.28) |
| F5-512v-pq-churn | 0.39 (0.38 to 0.41) | 0.45 (0.41 to 0.48) | 0.33 (0.31 to 0.36) | 0.43 (0.41 to 0.46) | 0.37 (0.34 to 0.38) | 0.54 (0.43 to 0.59) | 0.39 (0.36 to 0.45) |
| F6-16c-512v-lossy-m2m | 0.29 (0.27 to 0.33) | 0.30 (0.28 to 0.33) | 0.27 (0.23 to 0.30) | 0.29 (0.26 to 0.33) | 0.29 (0.27 to 0.32) | 0.31 (0.28 to 0.34) | 0.31 (0.27 to 0.33) |
| F4-512v-skew-15pct | 1.53 (1.07 to 2.41) | 2.66 (2.44 to 3.45) | 0.42 (0.36 to 0.74) | 6.79 (5.33 to 8.00) | 5.04 (3.01 to 7.07) | 3.48 (2.82 to 3.99) | 1.59 (0.81 to 2.57) |
| F3b-1536v-hetero | 0.78 (0.74 to 0.86) | 0.92 (0.81 to 0.97) | 0.70 (0.59 to 0.81) | 0.87 (0.77 to 0.98) | 0.79 (0.65 to 0.88) | 0.78 (0.69 to 0.89) | 0.79 (0.70 to 0.90) |
| F3d-1280v-4gbps-cliff | 0.92 (0.76 to 0.96) | 0.98 (0.85 to 1.02) | 0.84 (0.70 to 0.91) | 0.98 (0.83 to 1.13) | 0.97 (0.75 to 1.03) | 0.90 (0.79 to 0.97) | 0.87 (0.79 to 1.01) |
| F1-256v-hetero | 0.39 (0.37 to 0.44) | 0.43 (0.39 to 0.48) | 0.35 (0.29 to 0.42) | 0.41 (0.36 to 0.47) | 0.38 (0.34 to 0.42) | 0.45 (0.42 to 0.53) | 0.38 (0.33 to 0.46) |
| F3a-1024v-hetero | 0.89 (0.69 to 0.96) | 0.96 (0.80 to 1.01) | 0.74 (0.59 to 0.83) | 1.03 (0.84 to 1.12) | 0.84 (0.68 to 0.84) | 0.79 (0.72 to 0.85) | 0.84 (0.71 to 0.87) |
| F2-512v-2region-hetero | 0.43 (0.35 to 0.46) | 0.46 (0.39 to 0.48) | 0.38 (0.29 to 0.39) | 0.43 (0.39 to 0.46) | 0.41 (0.34 to 0.44) | 0.44 (0.40 to 0.45) | 0.43 (0.36 to 0.47) |

### Delivery delay, p95, ms: median (range)

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F3c-2048v-hetero | 36.55 (10.35 to 41.69) | 43.08 (40.47 to 88.46) | 11.17 (3.90 to 37.11) | 95.14 (45.91 to 178.88) | 41.03 (39.96 to 44.52) | 3.75 (3.46 to 9.53) | 37.77 (7.61 to 41.42) |
| F5-512v-pq-churn | 0.82 (0.78 to 0.84) | 0.92 (0.84 to 0.96) | 0.70 (0.66 to 0.72) | 0.93 (0.85 to 0.93) | 0.77 (0.74 to 0.81) | 0.94 (0.91 to 1.00) | 0.84 (0.78 to 0.92) |
| F6-16c-512v-lossy-m2m | 17.57 (17.24 to 41.62) | 18.20 (17.29 to 20.89) | 18.32 (17.08 to 41.71) | 22.13 (19.86 to 41.45) | 20.50 (19.86 to 39.78) | 20.73 (19.06 to 22.66) | 17.56 (17.28 to 20.31) |
| F4-512v-skew-15pct | 8.48 (7.54 to 9.26) | 10.38 (9.21 to 11.06) | 6.29 (4.66 to 28.32) | 17.32 (15.85 to 18.46) | 13.73 (12.39 to 15.12) | 11.89 (11.53 to 12.11) | 8.43 (7.25 to 9.76) |
| F3b-1536v-hetero | 2.43 (2.04 to 2.63) | 2.87 (2.62 to 3.13) | 1.99 (1.75 to 8.01) | 3.19 (2.91 to 3.62) | 2.35 (2.11 to 2.59) | 2.27 (2.06 to 2.42) | 2.42 (2.10 to 2.73) |
| F3d-1280v-4gbps-cliff | 2.29 (1.98 to 2.50) | 2.70 (2.38 to 2.91) | 1.80 (1.59 to 2.05) | 3.08 (2.74 to 3.41) | 2.13 (1.90 to 2.31) | 2.00 (1.89 to 2.22) | 2.21 (2.07 to 2.57) |
| F1-256v-hetero | 41.83 (41.74 to 41.85) | 41.86 (41.75 to 41.92) | 41.78 (41.75 to 41.81) | 41.83 (41.74 to 41.89) | 41.82 (41.75 to 41.84) | 41.45 (41.05 to 41.70) | 41.78 (41.74 to 41.85) |
| F3a-1024v-hetero | 42.06 (42.00 to 42.15) | 42.24 (42.10 to 42.40) | 41.99 (41.85 to 42.09) | 42.29 (42.21 to 178.44) | 42.11 (42.05 to 42.16) | 41.09 (40.56 to 41.66) | 42.12 (41.97 to 42.23) |
| F2-512v-2region-hetero | 41.82 (41.75 to 41.92) | 41.89 (41.82 to 42.00) | 41.77 (41.68 to 41.89) | 41.88 (41.81 to 42.01) | 41.85 (41.76 to 41.93) | 41.41 (41.20 to 41.63) | 41.87 (41.79 to 41.94) |

### Delivery delay, p99, ms: median (range)

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F3c-2048v-hetero | 83.56 (83.23 to 84.30) | 85.44 (84.00 to 124.46) | 83.23 (82.34 to 83.86) | 139.53 (86.69 to 236.34) | 83.94 (83.82 to 85.97) | 83.49 (83.13 to 83.69) | 83.56 (82.82 to 84.32) |
| F5-512v-pq-churn | 1.08 (1.02 to 1.14) | 1.19 (1.14 to 1.74) | 0.96 (0.88 to 1.02) | 1.17 (1.13 to 1.19) | 1.07 (0.96 to 1.11) | 1.18 (1.16 to 1.28) | 1.11 (1.07 to 1.17) |
| F6-16c-512v-lossy-m2m | 83.87 (83.34 to 94.37) | 83.87 (77.31 to 90.11) | 83.89 (56.21 to 94.01) | 86.39 (82.87 to 94.30) | 83.63 (83.42 to 86.43) | 83.29 (48.70 to 86.37) | 84.79 (78.75 to 90.72) |
| F4-512v-skew-15pct | 71.77 (66.44 to 81.42) | 76.44 (74.74 to 79.39) | 72.18 (69.12 to 80.48) | 68.82 (60.84 to 72.38) | 61.54 (51.45 to 68.25) | 61.04 (46.30 to 64.12) | 73.32 (67.99 to 76.34) |
| F3b-1536v-hetero | 43.74 (43.28 to 43.86) | 44.04 (43.65 to 44.47) | 42.95 (42.85 to 43.34) | 44.46 (43.99 to 44.68) | 43.59 (43.26 to 43.87) | 43.15 (42.94 to 43.38) | 43.62 (43.24 to 43.94) |
| F3d-1280v-4gbps-cliff | 42.97 (42.67 to 43.09) | 43.22 (42.91 to 43.48) | 42.68 (42.55 to 42.77) | 43.54 (43.37 to 43.94) | 42.96 (42.71 to 43.07) | 42.59 (42.51 to 42.71) | 42.91 (42.65 to 43.16) |
| F1-256v-hetero | 77.17 (46.94 to 78.92) | 78.14 (44.18 to 79.27) | 77.21 (62.78 to 78.89) | 77.04 (76.79 to 77.86) | 76.91 (50.40 to 78.71) | 48.52 (45.36 to 78.91) | 78.26 (46.33 to 80.65) |
| F3a-1024v-hetero | 78.35 (77.51 to 79.76) | 79.32 (78.05 to 80.22) | 78.97 (77.74 to 79.37) | 79.08 (71.69 to 341.96) | 78.43 (51.97 to 80.16) | 49.26 (48.01 to 78.11) | 79.17 (77.70 to 80.49) |
| F2-512v-2region-hetero | 57.54 (43.70 to 79.28) | 77.07 (76.75 to 79.58) | 64.27 (47.37 to 78.72) | 76.71 (43.97 to 79.67) | 76.92 (48.56 to 79.25) | 55.75 (45.10 to 77.73) | 78.06 (77.10 to 79.93) |

### Delivery delay, last viewer p95, ms: median (range)

Time from the first viewer of a frame to the last one, 95th percentile of the frames; viewers that re-key left out.

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F3c-2048v-hetero | 103.59 (100.55 to 106.41) | 146.54 (110.62 to 240.35) | 100.57 (99.61 to 101.32) | 218.75 (158.93 to 283.80) | 102.63 (101.93 to 143.69) | 102.47 (102.18 to 103.98) | 104.10 (100.49 to 107.55) |
| F5-512v-pq-churn | 5.49 (5.43 to 5.56) | 5.60 (5.49 to 5.65) | 5.37 (5.32 to 5.42) | 5.64 (5.58 to 5.73) | 5.38 (5.24 to 5.51) | 5.39 (5.30 to 5.58) | 5.51 (5.42 to 5.63) |
| F6-16c-512v-lossy-m2m | 94.92 (90.35 to 100.36) | 96.16 (89.25 to 99.26) | 95.44 (88.05 to 100.31) | 97.00 (91.83 to 101.55) | 96.01 (91.34 to 101.23) | 96.41 (85.06 to 101.19) | 96.24 (88.83 to 99.91) |
| F4-512v-skew-15pct | 50.70 (50.44 to 51.53) | 51.69 (51.34 to 52.19) | 50.02 (48.51 to 50.99) | 57.33 (56.27 to 59.13) | 52.53 (51.71 to 54.29) | 45.73 (45.17 to 46.52) | 51.13 (50.32 to 52.09) |
| F3b-1536v-hetero | 92.76 (91.56 to 94.64) | 94.34 (91.76 to 96.78) | 93.31 (90.73 to 95.53) | 94.71 (91.92 to 96.40) | 93.27 (91.25 to 95.23) | 94.20 (91.37 to 95.58) | 93.56 (92.06 to 95.99) |
| F3d-1280v-4gbps-cliff | 89.56 (88.88 to 90.39) | 90.66 (88.97 to 90.98) | 89.38 (88.44 to 89.71) | 90.62 (89.26 to 91.67) | 90.20 (88.66 to 90.79) | 89.67 (88.82 to 89.70) | 89.88 (88.67 to 91.17) |
| F1-256v-hetero | 91.66 (90.57 to 92.81) | 92.60 (89.69 to 93.85) | 91.43 (89.63 to 92.49) | 91.70 (90.09 to 93.46) | 92.20 (90.49 to 93.83) | 93.26 (90.10 to 93.92) | 91.88 (89.80 to 93.00) |
| F3a-1024v-hetero | 93.40 (91.68 to 97.41) | 94.83 (94.22 to 100.58) | 92.94 (90.99 to 94.38) | 94.87 (93.10 to 856.65) | 94.62 (92.31 to 96.71) | 93.41 (91.62 to 95.48) | 93.25 (91.54 to 95.77) |
| F2-512v-2region-hetero | 89.14 (88.65 to 90.02) | 89.69 (89.46 to 91.18) | 88.91 (88.53 to 91.18) | 89.60 (88.95 to 90.65) | 89.49 (89.09 to 90.59) | 88.82 (88.72 to 89.87) | 89.28 (88.72 to 90.59) |

### Delivery delay, join p99, ms: median (range)

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F5-512v-pq-churn | 86.40 (86.17 to 86.58) | 86.39 (86.25 to 86.50) | 86.27 (86.21 to 86.40) | 86.51 (86.21 to 86.68) | 86.29 (85.88 to 86.48) | 88.01 (87.46 to 88.12) | 86.26 (86.07 to 86.36) |

### p99 delay over all cases

| comparison | p99 |
|---|---|
| final-epoll against orig | -12.2% [-20.1, -3.6] |
| final-uring against orig | -6.5% [-14.6, +2.4] not resolved |
| final-uring-b256 against orig | -13.2% [-20.9, -4.8] |
| final-epoll against blood-uring | +2.0% [-2.6, +6.7] not resolved |
| final-uring against blood-uring | +8.6% [+3.7, +13.8] |
| final-uring-b256 against blood-uring | +0.8% [-3.8, +5.6] not resolved |
| final-epoll against blood-pool | +9.8% [+3.9, +16.0] |
| final-uring against blood-pool | +17.0% [+11.1, +23.2] |
| final-uring against final-epoll | +6.6% [+3.0, +10.2] |
| final-uring-b256 against final-epoll | -1.1% [-4.1, +2.0] not resolved |
| final-uring-b256 against final-uring | -7.2% [-11.2, -3.0] |
| final-epoll against final-tokio-local | -3.0% [-7.3, +1.4] not resolved |
| final-uring against final-tokio-local | +3.4% [-1.0, +7.9] not resolved |

### The server: system calls, memory and errors, median per run

| case | engine | system calls | voluntary switches | involuntary switches | peak MB | send errors | send queue full | busiest / idlest thread |
|---|---|---|---|---|---|---|---|---|
| F3c-2048v-hetero | final-epoll | 3,643,433 (3,519,096 to 3,765,315) | 511,159 (441,791 to 621,937) | 361 (225 to 451) | 83 (82 to 83) | 0 (0 to 0) | 0 (0 to 0) | 2.19 (2.11 to 2.43) |
| F3c-2048v-hetero | final-uring | 1,816,682 (1,695,622 to 1,883,351) | 377,306 (318,214 to 439,401) | 739 (535 to 844) | 100 (99 to 106) | 0 (0 to 0) | 0 (0 to 0) | 2.41 (2.34 to 2.45) |
| F3c-2048v-hetero | final-uring-b256 | 848,681 (796,237 to 912,296) | 619,872 (575,177 to 683,493) | 260 (183 to 327) | 102 (101 to 102) | 0 (0 to 0) | 0 (0 to 0) | 1.66 (1.57 to 1.79) |
| F3c-2048v-hetero | orig | n/a | 360,414 (318,633 to 396,029) | 2,701 (2,092 to 4,666) | 484 (484 to 491) | n/a | n/a | 2.30 (2.20 to 2.33) |
| F3c-2048v-hetero | blood-uring | n/a | 413,312 (363,182 to 468,387) | 564 (457 to 817) | 479 (468 to 493) | n/a | n/a | 2.41 (2.33 to 2.51) |
| F3c-2048v-hetero | blood-pool | n/a | 49,332 (44,873 to 51,249) | 294 (252 to 332) | 668 (668 to 669) | n/a | n/a | 1.24 (1.22 to 1.26) |
| F3c-2048v-hetero | final-tokio-local | 3,597,245 (3,533,884 to 3,750,297) | 470,602 (433,077 to 580,794) | 372 (271 to 496) | 84 (84 to 85) | 0 (0 to 0) | 0 (0 to 0) | 2.15 (2.05 to 2.31) |
| F5-512v-pq-churn | final-epoll | 990,556 (983,358 to 1,008,748) | 344,701 (341,967 to 359,077) | 26 (19 to 43) | 27 (27 to 27) | 0 (0 to 0) | 0 (0 to 0) | 1.16 (1.15 to 1.20) |
| F5-512v-pq-churn | final-uring | 558,498 (551,360 to 560,640) | 339,050 (334,115 to 343,399) | 36 (20 to 54) | 32 (32 to 32) | 0 (0 to 0) | 0 (0 to 0) | 1.19 (1.18 to 1.20) |
| F5-512v-pq-churn | final-uring-b256 | 384,956 (368,374 to 389,603) | 351,212 (331,084 to 355,513) | 28 (19 to 41) | 33 (33 to 34) | 0 (0 to 0) | 0 (0 to 0) | 1.24 (1.21 to 1.27) |
| F5-512v-pq-churn | orig | n/a | 315,363 (311,624 to 325,771) | 85 (77 to 95) | 211 (206 to 221) | n/a | n/a | 1.34 (1.33 to 1.39) |
| F5-512v-pq-churn | blood-uring | n/a | 293,089 (278,119 to 298,853) | 29 (25 to 36) | 226 (217 to 233) | n/a | n/a | 1.32 (1.29 to 1.35) |
| F5-512v-pq-churn | blood-pool | n/a | 63,964 (63,464 to 66,241) | 138 (113 to 172) | 330 (324 to 345) | n/a | n/a | 1.84 (1.79 to 1.88) |
| F5-512v-pq-churn | final-tokio-local | 1,006,262 (994,181 to 1,023,415) | 344,701 (335,894 to 358,745) | 28 (17 to 47) | 28 (28 to 29) | 0 (0 to 0) | 0 (0 to 0) | 1.20 (1.15 to 1.21) |
| F5-512v-pq-churn | final-epoll-join0 | 990,562 (977,434 to 1,002,704) | 335,370 (323,514 to 345,667) | 24 (17 to 30) | 27 (27 to 27) | 0 (0 to 0) | 0 (0 to 0) | 1.25 (1.21 to 1.27) |
| F5-512v-pq-churn | final-epoll-join1 | 985,044 (962,463 to 996,435) | 341,064 (324,446 to 348,598) | 29 (24 to 38) | 27 (27 to 28) | 0 (0 to 0) | 0 (0 to 0) | 1.17 (1.16 to 1.21) |
| F5-512v-pq-churn | final-epoll-join4 | 993,078 (987,005 to 1,002,722) | 349,082 (344,920 to 359,459) | 30 (21 to 35) | 27 (27 to 28) | 0 (0 to 0) | 0 (0 to 0) | 1.18 (1.15 to 1.20) |
| F6-16c-512v-lossy-m2m | final-epoll | 1,373,196 (1,343,161 to 1,387,845) | 352,136 (335,171 to 362,000) | 79 (50 to 90) | 32 (31 to 33) | 0 (0 to 0) | 0 (0 to 0) | 2.41 (2.31 to 2.48) |
| F6-16c-512v-lossy-m2m | final-uring | 926,530 (893,397 to 943,103) | 332,642 (314,643 to 335,874) | 144 (118 to 156) | 37 (36 to 38) | 0 (0 to 0) | 0 (0 to 0) | 2.41 (2.37 to 2.51) |
| F6-16c-512v-lossy-m2m | final-uring-b256 | 452,164 (436,932 to 461,779) | 373,106 (354,120 to 381,083) | 148 (118 to 185) | 38 (37 to 39) | 0 (0 to 0) | 0 (0 to 0) | 1.86 (1.60 to 2.03) |
| F6-16c-512v-lossy-m2m | orig | n/a | 350,651 (334,144 to 360,201) | 174 (139 to 190) | 148 (147 to 149) | n/a | n/a | 2.25 (2.15 to 2.38) |
| F6-16c-512v-lossy-m2m | blood-uring | n/a | 344,328 (323,275 to 354,253) | 146 (135 to 154) | 160 (157 to 165) | n/a | n/a | 2.16 (1.88 to 2.27) |
| F6-16c-512v-lossy-m2m | blood-pool | n/a | 94,648 (92,116 to 95,737) | 148 (100 to 196) | 216 (215 to 216) | n/a | n/a | 1.60 (1.58 to 1.64) |
| F6-16c-512v-lossy-m2m | final-tokio-local | 1,389,845 (1,365,673 to 1,407,270) | 349,124 (336,613 to 362,804) | 84 (70 to 91) | 32 (32 to 33) | 0 (0 to 0) | 0 (0 to 0) | 2.34 (2.20 to 2.48) |
| F4-512v-skew-15pct | final-epoll | 1,762,996 (1,745,916 to 1,775,392) | 255,722 (246,038 to 270,328) | 1,086 (875 to 1,357) | 28 (28 to 29) | 0 (0 to 0) | 0 (0 to 0) | 1.06 (1.04 to 1.07) |
| F4-512v-skew-15pct | final-uring | 1,302,521 (1,278,187 to 1,328,528) | 225,131 (216,489 to 244,115) | 1,742 (1,429 to 2,097) | 33 (33 to 34) | 0 (0 to 0) | 0 (0 to 0) | 1.04 (1.03 to 1.07) |
| F4-512v-skew-15pct | final-uring-b256 | 367,278 (343,402 to 395,928) | 297,886 (273,883 to 325,358) | 337 (168 to 512) | 35 (35 to 36) | 0 (0 to 0) | 0 (0 to 0) | 1.16 (1.10 to 1.21) |
| F4-512v-skew-15pct | orig | n/a | 228,072 (217,013 to 248,951) | 5,830 (4,118 to 6,924) | 170 (168 to 172) | n/a | n/a | 1.06 (1.04 to 1.07) |
| F4-512v-skew-15pct | blood-uring | n/a | 220,395 (210,916 to 247,381) | 1,743 (1,032 to 2,036) | 179 (176 to 184) | n/a | n/a | 1.04 (1.03 to 1.09) |
| F4-512v-skew-15pct | blood-pool | n/a | 51,366 (48,289 to 54,366) | 887 (832 to 1,048) | 228 (227 to 229) | n/a | n/a | 1.19 (1.15 to 1.20) |
| F4-512v-skew-15pct | final-tokio-local | 1,775,022 (1,749,671 to 1,799,916) | 253,649 (242,467 to 280,504) | 1,122 (726 to 1,423) | 29 (29 to 30) | 0 (0 to 0) | 0 (0 to 0) | 1.05 (1.03 to 1.08) |
| F4-512v-skew-15pct | final-epoll-contiguous | 1,838,444 (1,818,719 to 1,860,076) | 266,368 (260,460 to 291,242) | 78 (60 to 103) | 29 (28 to 29) | 4,016 (175 to 4,585) | 0 (0 to 0) | 8.51 (8.02 to 9.37) |
| F4-512v-skew-15pct | final-epoll-striped | 1,794,519 (1,767,043 to 1,825,384) | 250,600 (242,733 to 268,641) | 571 (331 to 735) | 29 (28 to 29) | 0 (0 to 0) | 0 (0 to 0) | 1.08 (1.03 to 1.13) |
| F4-512v-skew-15pct | final-uring-contiguous | 1,503,764 (1,477,936 to 1,505,442) | 261,170 (245,953 to 264,103) | 111 (74 to 132) | 36 (36 to 37) | 0 (0 to 354) | 0 (0 to 0) | 8.18 (7.77 to 8.42) |
| F4-512v-skew-15pct | final-uring-striped | 1,354,058 (1,330,392 to 1,362,897) | 215,139 (198,434 to 238,628) | 1,208 (658 to 1,414) | 33 (33 to 34) | 0 (0 to 0) | 0 (0 to 0) | 1.05 (1.03 to 1.09) |
| F3b-1536v-hetero | final-epoll | 2,805,466 (2,735,118 to 2,865,601) | 567,398 (522,536 to 632,396) | 124 (87 to 159) | 65 (64 to 65) | 0 (0 to 0) | 0 (0 to 0) | 1.76 (1.65 to 1.87) |
| F3b-1536v-hetero | final-uring | 1,483,272 (1,440,707 to 1,571,921) | 477,420 (447,455 to 546,378) | 320 (255 to 352) | 81 (81 to 82) | 0 (0 to 0) | 0 (0 to 0) | 1.92 (1.85 to 1.99) |
| F3b-1536v-hetero | final-uring-b256 | 766,335 (733,284 to 797,297) | 600,397 (567,326 to 632,477) | 135 (115 to 143) | 83 (83 to 84) | 0 (0 to 0) | 0 (0 to 0) | 1.46 (1.37 to 1.58) |
| F3b-1536v-hetero | orig | n/a | 453,788 (412,485 to 488,717) | 681 (517 to 820) | 411 (389 to 412) | n/a | n/a | 1.81 (1.74 to 1.95) |
| F3b-1536v-hetero | blood-uring | n/a | 497,168 (461,741 to 539,252) | 274 (178 to 322) | 393 (392 to 412) | n/a | n/a | 1.98 (1.88 to 2.15) |
| F3b-1536v-hetero | blood-pool | n/a | 62,101 (59,815 to 64,141) | 211 (173 to 219) | 507 (507 to 507) | n/a | n/a | 1.32 (1.32 to 1.34) |
| F3b-1536v-hetero | final-tokio-local | 2,811,011 (2,740,444 to 2,872,932) | 549,690 (494,256 to 602,246) | 148 (85 to 202) | 65 (65 to 66) | 0 (0 to 0) | 0 (0 to 0) | 1.74 (1.58 to 1.85) |
| F3d-1280v-4gbps-cliff | final-epoll | 2,441,402 (2,385,231 to 2,497,617) | 535,418 (492,177 to 566,850) | 94 (57 to 152) | 55 (55 to 56) | 0 (0 to 0) | 0 (0 to 0) | 1.80 (1.69 to 1.95) |
| F3d-1280v-4gbps-cliff | final-uring | 1,352,653 (1,307,976 to 1,391,446) | 452,474 (428,835 to 492,480) | 244 (198 to 310) | 73 (72 to 73) | 0 (0 to 0) | 0 (0 to 0) | 2.00 (1.89 to 2.09) |
| F3d-1280v-4gbps-cliff | final-uring-b256 | 691,563 (664,654 to 713,228) | 552,488 (521,369 to 575,285) | 101 (95 to 130) | 74 (74 to 75) | 0 (0 to 0) | 0 (0 to 0) | 1.47 (1.39 to 1.55) |
| F3d-1280v-4gbps-cliff | orig | n/a | 423,102 (392,088 to 451,151) | 618 (492 to 809) | 298 (280 to 299) | n/a | n/a | 2.05 (1.98 to 2.09) |
| F3d-1280v-4gbps-cliff | blood-uring | n/a | 466,966 (438,952 to 504,237) | 217 (161 to 282) | 299 (289 to 310) | n/a | n/a | 2.05 (1.90 to 2.14) |
| F3d-1280v-4gbps-cliff | blood-pool | n/a | 65,040 (62,994 to 68,085) | 208 (184 to 251) | 424 (422 to 427) | n/a | n/a | 1.34 (1.33 to 1.34) |
| F3d-1280v-4gbps-cliff | final-tokio-local | 2,435,614 (2,413,588 to 2,501,232) | 511,725 (487,612 to 571,547) | 108 (42 to 151) | 57 (56 to 57) | 0 (0 to 0) | 0 (0 to 0) | 1.77 (1.69 to 1.97) |
| F3d-1280v-4gbps-cliff | final-uring-b64 | 723,842 (695,175 to 742,590) | 536,554 (506,416 to 558,369) | 119 (86 to 137) | 73 (73 to 74) | 0 (0 to 0) | 0 (0 to 0) | 1.61 (1.48 to 1.72) |
| F1-256v-hetero | final-epoll | 743,617 (739,368 to 749,380) | 215,768 (212,465 to 218,760) | 18 (13 to 19) | 16 (16 to 17) | 0 (0 to 0) | 0 (0 to 0) | 2.92 (2.85 to 3.24) |
| F1-256v-hetero | final-uring | 508,569 (506,391 to 514,208) | 211,070 (207,613 to 213,042) | 16 (14 to 34) | 21 (21 to 22) | 0 (0 to 0) | 0 (0 to 0) | 3.11 (3.04 to 3.20) |
| F1-256v-hetero | final-uring-b256 | 244,666 (240,615 to 247,435) | 224,164 (219,488 to 226,117) | 15 (13 to 18) | 22 (22 to 23) | 0 (0 to 0) | 0 (0 to 0) | 2.05 (1.86 to 2.23) |
| F1-256v-hetero | orig | n/a | 244,744 (242,363 to 247,112) | 37 (30 to 39) | 79 (78 to 80) | n/a | n/a | 2.89 (2.78 to 2.92) |
| F1-256v-hetero | blood-uring | n/a | 216,365 (210,761 to 219,394) | 18 (13 to 23) | 90 (86 to 91) | n/a | n/a | 2.76 (2.66 to 2.91) |
| F1-256v-hetero | blood-pool | n/a | 63,831 (62,802 to 66,429) | 136 (113 to 166) | 109 (108 to 110) | n/a | n/a | 1.71 (1.67 to 1.75) |
| F1-256v-hetero | final-tokio-local | 765,264 (756,595 to 770,005) | 220,045 (215,560 to 223,777) | 16 (13 to 23) | 17 (17 to 18) | 0 (0 to 0) | 0 (0 to 0) | 2.95 (2.78 to 2.99) |
| F3a-1024v-hetero | final-epoll | 2,513,430 (2,443,867 to 2,524,405) | 455,520 (392,477 to 460,670) | 135 (101 to 211) | 46 (46 to 47) | 0 (0 to 0) | 0 (0 to 0) | 3.07 (2.99 to 3.40) |
| F3a-1024v-hetero | final-uring | 1,592,583 (1,517,802 to 1,598,967) | 359,796 (304,584 to 375,528) | 324 (244 to 470) | 55 (55 to 55) | 0 (0 to 0) | 0 (0 to 0) | 3.30 (3.21 to 3.46) |
| F3a-1024v-hetero | final-uring-b256 | 610,390 (583,376 to 625,268) | 487,260 (458,561 to 502,697) | 91 (79 to 120) | 57 (56 to 58) | 0 (0 to 0) | 0 (0 to 0) | 2.13 (1.98 to 2.39) |
| F3a-1024v-hetero | orig | n/a | 344,740 (300,707 to 363,133) | 654 (561 to 1,076) | 249 (237 to 257) | n/a | n/a | 3.02 (2.99 to 3.18) |
| F3a-1024v-hetero | blood-uring | n/a | 381,648 (323,871 to 400,052) | 264 (218 to 344) | 256 (249 to 259) | n/a | n/a | 3.26 (3.12 to 3.52) |
| F3a-1024v-hetero | blood-pool | n/a | 60,128 (56,564 to 62,162) | 214 (190 to 248) | 342 (340 to 343) | n/a | n/a | 1.23 (1.22 to 1.23) |
| F3a-1024v-hetero | final-tokio-local | 2,517,150 (2,444,786 to 2,532,552) | 437,576 (381,035 to 447,842) | 159 (101 to 253) | 47 (47 to 48) | 0 (0 to 0) | 0 (0 to 0) | 2.93 (2.80 to 3.26) |
| F3a-1024v-hetero | final-tokio-tasks | n/a | 253,875 (222,406 to 283,365) | 86 (56 to 135) | 79 (76 to 83) | n/a | n/a | 1.02 (1.02 to 1.03) |
| F3a-1024v-hetero | final-uring-b64 | 632,894 (608,973 to 650,624) | 477,979 (451,157 to 496,553) | 94 (82 to 145) | 55 (55 to 57) | 0 (0 to 0) | 0 (0 to 0) | 2.29 (2.18 to 2.49) |
| F3a-1024v-hetero | final-uring-conn | 1,599,856 (1,532,252 to 1,622,229) | 346,094 (303,754 to 365,660) | 357 (278 to 408) | 55 (55 to 55) | 0 (0 to 0) | 0 (0 to 0) | 3.38 (3.32 to 3.51) |
| F2-512v-2region-hetero | final-epoll | 1,361,381 (1,356,313 to 1,378,601) | 322,176 (312,398 to 333,536) | 32 (27 to 45) | 28 (27 to 28) | 0 (0 to 0) | 0 (0 to 0) | 3.06 (2.89 to 3.29) |
| F2-512v-2region-hetero | final-uring | 918,426 (899,298 to 928,860) | 298,942 (290,907 to 309,579) | 47 (40 to 57) | 33 (32 to 33) | 0 (0 to 0) | 0 (0 to 0) | 3.22 (3.18 to 3.38) |
| F2-512v-2region-hetero | final-uring-b256 | 397,483 (391,264 to 406,514) | 341,402 (335,305 to 350,952) | 46 (35 to 53) | 34 (33 to 34) | 0 (0 to 0) | 0 (0 to 0) | 2.20 (2.05 to 2.43) |
| F2-512v-2region-hetero | orig | n/a | 323,362 (314,802 to 333,664) | 93 (58 to 119) | 138 (137 to 140) | n/a | n/a | 2.93 (2.84 to 3.00) |
| F2-512v-2region-hetero | blood-uring | n/a | 314,327 (305,614 to 327,025) | 54 (45 to 84) | 153 (144 to 155) | n/a | n/a | 2.87 (2.74 to 3.10) |
| F2-512v-2region-hetero | blood-pool | n/a | 70,406 (68,781 to 71,524) | 167 (158 to 193) | 210 (209 to 211) | n/a | n/a | 1.46 (1.43 to 1.46) |
| F2-512v-2region-hetero | final-tokio-local | 1,376,956 (1,366,797 to 1,391,405) | 325,034 (312,886 to 335,494) | 30 (21 to 37) | 28 (28 to 29) | 0 (0 to 0) | 0 (0 to 0) | 2.98 (2.73 to 3.13) |
| F2-512v-2region-hetero | final-uring-b64 | 412,038 (403,301 to 421,082) | 336,239 (325,203 to 348,079) | 48 (41 to 51) | 33 (33 to 33) | 0 (0 to 0) | 0 (0 to 0) | 2.48 (2.32 to 2.56) |
| F2-512v-2region-hetero | final-uring-conn | 918,773 (908,570 to 932,896) | 301,218 (287,660 to 307,929) | 50 (40 to 57) | 32 (32 to 33) | 0 (0 to 0) | 0 (0 to 0) | 3.23 (3.09 to 3.33) |


## Is our own loop at least 7% cheaper in CPU than the same server waiting on tokio?

**No.** server-mio on its own epoll loop used 4.6% less CPU (95% interval: 6.1% less to 3.2% less) than the same server waiting on tokio, over 9 fan-out cases and 6 rounds, at equal delivery (100.00% against 100.00% of the frames). That is the whole server. The shards alone, whose wait is the only difference, used 4.8% less CPU (95% interval: 6.2% less to 3.2% less). These figures are of the programs as they were built. In the blocks with their functions shuffled server-mio used 4.3% less CPU (95% interval: 6.3% less to 2.2% less).

The runtime plan's bar (gate 2, first half) is not met by final-epoll or final-uring. It asks one of our two servers for a mean of 7% less CPU, or a p99 delay 25% lower, with the whole interval below zero. final-epoll: 4.6% less CPU (95% interval: 6.1% less to 3.2% less), p99 delay -3.0% [-7.3, +1.4] not resolved; final-uring: 21.5% more CPU (95% interval: 19.5% more to 23.5% more), p99 delay +3.4% [-1.0, +7.9] not resolved. With two servers and two ways to pass, passing by chance is likelier than one interval says.

The two servers differ in what the shards wait on, and in nothing else: the same shard code, sockets, wake-ups and options (tools/fanout-tokio of the final commit), built with the same flags; whether they hold the same crate versions is not known: there is no dependency tree of the builds here. The threads that receive from the contributors and those that exchange keys wait as they always did, in both servers. They are part of both totals (1 to 8% of the CPU of these runs), so a saving in the shards looks a little smaller in the total. The question, and the plan's bar, go by the total.

Negative = ours uses less. `yes` or `no` only if the whole interval is on that side of -7%. Left out: pairs with a collapsed or incomplete run, or whose delivery to steady viewers differs by more than 0.5 points.

| ours | CPU against final-tokio-local | at least 7% less? | the same, functions shuffled | CPU of the shards alone | p99 delay | pairs | delivered, ours / tokio |
|---|---|---|---|---|---|---|---|
| final-epoll | -4.6% [-6.1, -3.2] | no | -4.3% [-6.3, -2.2] | -4.8% [-6.2, -3.2] | -3.0% [-7.3, +1.4] not resolved | 54, 0 left out | 100.00% / 100.00% |
| final-uring | +21.5% [+19.5, +23.5] | no | +23.0% [+20.2, +25.9] | +22.2% [+20.1, +24.2] | +3.4% [-1.0, +7.9] not resolved | 54, 0 left out | 99.99% / 100.00% |
| final-uring-b256 | -19.8% [-21.2, -18.5] | yes | -18.8% [-20.7, -16.9] | -20.3% [-21.7, -18.9] | -4.1% [-7.6, -0.4] | 54, 0 left out | 100.00% / 100.00% |

| case | final-epoll, ms | final-tokio-local, ms | change | in the shards, % | change of the shards | delivered, % | packets sent | turns | system calls |
|---|---|---|---|---|---|---|---|---|---|
| F1-256v-hetero | 5,680 (4,889 to 5,833) | 5,548 (5,226 to 6,387) | -1.8% [-8.0, +4.9] not resolved | 97 / 97 | -1.9% [-8.2, +4.8] not resolved | 100.00 / 100.00 | 920,506 / 922,732 | 222,871 / 227,628 | 743,617 / 765,264 |
| F2-512v-2region-hetero | 10,771 (9,606 to 11,624) | 11,179 (9,631 to 12,145) | -3.6% [-7.0, -0.0] | 97 / 97 | -3.6% [-7.1, -0.1] | 100.00 / 100.00 | 1,842,438 / 1,840,530 | 349,116 / 354,689 | 1,361,381 / 1,376,956 |
| F3a-1024v-hetero | 17,118 (16,347 to 21,005) | 18,482 (16,553 to 21,196) | -4.9% [-9.0, -0.7] | 98 / 99 | -5.0% [-9.1, -0.7] | 100.00 / 100.00 | 3,683,552 / 3,686,328 | 518,280 / 507,904 | 2,513,430 / 2,517,150 |
| F3b-1536v-hetero | 16,790 (14,994 to 17,382) | 17,889 (15,690 to 18,976) | -4.8% [-9.6, +0.3] not resolved | 98 / 98 | -4.9% [-9.8, +0.3] not resolved | 100.00 / 100.00 | 3,270,426 / 3,274,064 | 689,122 / 684,494 | 2,805,466 / 2,811,011 |
| F3c-2048v-hetero | 23,332 (19,539 to 25,475) | 24,812 (21,085 to 26,332) | -5.7% [-9.3, -1.9] | 99 / 99 | -5.7% [-9.4, -1.9] | 100.00 / 100.00 | 3,774,554 / 3,773,473 | 663,381 / 633,214 | 3,643,433 / 3,597,245 |
| F3d-1280v-4gbps-cliff | 14,737 (12,844 to 16,155) | 15,684 (13,864 to 17,185) | -4.2% [-9.3, +1.1] not resolved | 98 / 98 | -4.3% [-9.4, +1.1] not resolved | 100.00 / 100.00 | 4,189,757 / 4,189,722 | 626,160 / 616,490 | 2,441,402 / 2,435,614 |
| F4-512v-skew-15pct | 19,898 (17,683 to 21,369) | 20,796 (17,685 to 22,025) | -2.7% [-6.4, +1.1] not resolved | 99 / 99 | -2.8% [-6.5, +1.2] not resolved | 100.00 / 100.00 | 2,909,926 / 2,906,862 | 278,674 / 277,806 | 1,762,996 / 1,775,022 |
| F5-512v-pq-churn | 6,026 (5,554 to 6,184) | 6,421 (5,582 to 6,772) | -7.8% [-15.9, +1.1] not resolved | 92 / 92 | -8.3% [-16.8, +1.1] not resolved | 100.00 / 100.00 | 1,598,393 / 1,598,180 | 362,208 / 364,874 | 990,556 / 1,006,262 |
| F6-16c-512v-lossy-m2m | 11,731 (10,814 to 13,110) | 12,435 (11,603 to 13,996) | -6.0% [-9.8, -2.0] | 94 / 95 | -6.2% [-10.2, -2.0] | 99.99 / 99.99 | 1,820,686 / 1,816,954 | 382,714 / 382,864 | 1,373,196 / 1,389,845 |


## Why is the p95 delay of one task per viewer lower?

final-tokio-tasks is server-tokio, one task per viewer. The runtime plan saw its p95 delay 34 to 42% below our shards', for up to 30% more CPU, on loopback with four shards. `behind`: how long after the first viewer of its stream a viewer had the frame; `last`: the same for the last one.

### F7-512v-clean-p95

No loss, the near host only, 8 streams to 64 viewers each. Not in any average above.

| server | p50 ms | p95 ms | p99 ms | behind, p50 | behind, p95 | last, p50 | last, p95 | CPU ms | voluntary switches | involuntary | runs that count |
|---|---|---|---|---|---|---|---|---|---|---|---|
| final-epoll | 0.31 (0.30 to 0.32) | 0.75 (0.71 to 0.76) | 1.49 (1.38 to 1.58) | 0.55 (0.54 to 0.57) | 1.18 (1.15 to 1.23) | 1.25 (1.21 to 1.29) | 2.13 (2.04 to 2.32) | 5,965 (5,277 to 6,272) | 332,648 (314,302 to 342,660) | 45 (21 to 58) | 6 of 6 |
| final-epoll-pin | 0.31 (0.30 to 0.33) | 0.72 (0.66 to 0.81) | 1.49 (1.39 to 1.55) | 0.54 (0.52 to 0.56) | 1.15 (1.11 to 1.20) | 1.20 (1.17 to 1.25) | 2.18 (2.05 to 2.21) | 5,168 (4,617 to 5,251) | 327,624 (322,295 to 333,174) | 88 (69 to 92) | 6 of 6 |
| final-tokio-local | 0.31 (0.28 to 0.32) | 0.72 (0.68 to 0.77) | 1.46 (1.24 to 1.55) | 0.55 (0.53 to 0.58) | 1.16 (1.11 to 1.20) | 1.22 (1.17 to 1.29) | 2.15 (2.00 to 2.22) | 6,369 (5,580 to 6,466) | 334,046 (328,135 to 342,146) | 46 (30 to 53) | 6 of 6 |
| final-tokio-tasks | 0.39 (0.36 to 0.40) | 0.79 (0.74 to 0.81) | 1.50 (1.41 to 1.55) | 0.55 (0.54 to 0.57) | 1.15 (1.12 to 1.18) | 1.21 (1.18 to 1.25) | 2.10 (2.03 to 2.15) | 8,174 (7,252 to 8,405) | 236,798 (222,496 to 253,817) | 11 (9 to 25) | 6 of 6 |

| comparison | p95 delay | last viewer, p95 | CPU |
|---|---|---|---|
| final-tokio-tasks against final-epoll | +5.4% [-0.6, +11.7] not resolved | -3.2% [-9.8, +3.9] not resolved | +36.7% [+34.7, +38.6] |
| final-tokio-local against final-epoll | -2.6% [-6.2, +1.1] not resolved | -1.4% [-6.3, +3.7] not resolved | +6.3% [+3.6, +9.1] |
| final-epoll-pin against final-epoll | -1.7% [-7.9, +4.9] not resolved | -0.5% [-5.8, +5.2] not resolved | -13.9% [-16.0, -11.7] |
| final-tokio-tasks against final-epoll-pin | +7.2% [-2.1, +17.3] not resolved | -2.8% [-6.9, +1.5] not resolved | +58.6% [+55.9, +61.5] |

One task per viewer against our shards: +5.4% [-0.6, +11.7] not resolved. This run does not show it to be lower, so it cannot tell a reason either.

### F3a-1024v-hetero

Is it lower in a case like the lab's others? With loss and a far host, repairs are part of these delays, so this case cannot tell a reason.

| server | p50 ms | p95 ms | p99 ms | behind, p50 | behind, p95 | last, p50 | last, p95 | CPU ms | voluntary switches | involuntary | runs that count |
|---|---|---|---|---|---|---|---|---|---|---|---|
| final-epoll | 0.89 (0.69 to 0.96) | 42.06 (42.00 to 42.15) | 78.35 (77.51 to 79.76) | 4.70 (1.63 to 5.13) | 42.48 (42.30 to 42.77) | 48.60 (47.88 to 49.16) | 93.40 (91.68 to 97.41) | 17,118 (16,347 to 21,005) | 455,520 (392,477 to 460,670) | 135 (101 to 211) | 6 of 6 |
| final-tokio-local | 0.84 (0.71 to 0.87) | 42.12 (41.97 to 42.23) | 79.17 (77.70 to 80.49) | 4.45 (1.86 to 5.03) | 42.60 (42.30 to 43.01) | 48.72 (47.70 to 49.27) | 93.25 (91.54 to 95.77) | 18,482 (16,553 to 21,196) | 437,576 (381,035 to 447,842) | 159 (101 to 253) | 6 of 6 |
| final-tokio-tasks | 1.30 (1.14 to 1.42) | 41.87 (41.76 to 41.93) | 63.67 (46.56 to 79.10) | 4.78 (1.66 to 4.94) | 42.02 (41.70 to 42.12) | 47.61 (47.21 to 47.95) | 92.12 (91.07 to 94.54) | 24,389 (22,037 to 26,929) | 253,875 (222,406 to 283,365) | 86 (56 to 135) | 6 of 6 |

| comparison | p95 delay | last viewer, p95 | CPU |
|---|---|---|---|
| final-tokio-tasks against final-epoll | -0.5% [-0.6, -0.3] | -1.3% [-2.9, +0.2] not resolved | +35.9% [+27.5, +44.8] |
| final-tokio-local against final-epoll | +0.1% [-0.0, +0.2] not resolved | -0.2% [-2.8, +2.4] not resolved | +4.9% [+1.0, +8.9] |

One task per viewer against our shards: p95 delay -0.5% [-0.6, -0.3], CPU +35.9% [+27.5, +44.8].


## Does the order of the functions change the answer?

Two blocks of three ran the programs in the order the build gave them, the third with their functions shuffled, every engine of a block the same way. The tables of the cases, above, take both together. `As built` is what the summary quotes: it holds for these builds, whose functions have one order each; another build of the same source has another. `Shuffled minus built`: inside each case, then over the cases. One in twenty is resolved by chance, and one that is not may still be there: its interval says how large.

| comparison | as built | shuffled | shuffled minus built |
|---|---|---|---|
| wan: final-epoll against orig | -20.1% [-23.6, -16.3], 48 pairs | -23.0% [-27.8, -17.9], 24 pairs | -3.7% [-10.8, +3.9] not resolved |
| wan: final-uring against orig | -11.7% [-14.0, -9.3], 48 pairs | -12.2% [-15.5, -8.9], 24 pairs | -0.6% [-4.7, +3.7] not resolved |
| wan: final-epoll against blood | -20.6% [-23.8, -17.2], 48 pairs | -23.6% [-27.9, -19.0], 24 pairs | -3.8% [-11.5, +4.6] not resolved |
| wan: final-uring against blood | -12.3% [-15.6, -8.8], 48 pairs | -12.8% [-17.5, -7.9], 24 pairs | -0.6% [-6.7, +5.8] not resolved |
| wan: final-uring against final-epoll | +10.4% [+5.7, +15.4], 48 pairs | +14.0% [+7.1, +21.4], 24 pairs | +3.3% [-5.2, +12.5] not resolved |
| wan: orig against blood | -0.6% [-4.0, +2.9] not resolved, 48 pairs | -0.7% [-5.5, +4.3] not resolved, 24 pairs | -0.1% [-5.1, +5.2] not resolved |
| fanout: final-epoll against orig | -34.5% [-35.6, -33.5], 35 pairs | -35.1% [-36.6, -33.6], 18 pairs | -0.9% [-3.7, +2.0] not resolved |
| fanout: final-uring against orig | -16.3% [-17.3, -15.4], 35 pairs | -16.6% [-17.9, -15.3], 18 pairs | -0.3% [-1.8, +1.1] not resolved |
| fanout: final-uring-b256 against orig | -44.9% [-45.7, -44.1], 35 pairs | -45.0% [-46.1, -43.8], 18 pairs | -0.1% [-2.2, +1.9] not resolved |
| fanout: final-epoll against blood-uring | -20.4% [-21.6, -19.2], 36 pairs | -20.6% [-22.3, -18.9], 18 pairs | -0.3% [-3.6, +3.1] not resolved |
| fanout: final-uring against blood-uring | +1.4% [+0.2, +2.7], 36 pairs | +2.0% [+0.2, +3.7], 18 pairs | +0.5% [-1.8, +2.9] not resolved |
| fanout: final-uring-b256 against blood-uring | -33.1% [-34.0, -32.1], 36 pairs | -32.7% [-34.0, -31.3], 18 pairs | +0.6% [-2.7, +3.9] not resolved |
| fanout: final-epoll against blood-pool | -31.3% [-32.4, -30.2], 36 pairs | -32.4% [-33.9, -30.8], 18 pairs | -1.6% [-4.4, +1.3] not resolved |
| fanout: final-uring against blood-pool | -12.5% [-13.6, -11.4], 36 pairs | -13.2% [-14.7, -11.6], 18 pairs | -0.8% [-2.8, +1.3] not resolved |
| fanout: final-uring against final-epoll | +27.4% [+25.5, +29.3], 36 pairs | +28.5% [+25.8, +31.2], 18 pairs | +0.8% [-2.2, +4.0] not resolved |
| fanout: final-uring-b256 against final-epoll | -16.0% [-16.9, -15.0], 36 pairs | -15.2% [-16.6, -13.8], 18 pairs | +0.9% [-1.2, +3.0] not resolved |
| fanout: final-uring-b256 against final-uring | -34.0% [-35.0, -33.0], 36 pairs | -34.0% [-35.4, -32.6], 18 pairs | +0.0% [-2.6, +2.7] not resolved |
| fanout: final-epoll against final-tokio-local | -4.6% [-6.1, -3.2], 36 pairs | -4.3% [-6.3, -2.2], 18 pairs | +0.4% [-2.6, +3.5] not resolved |
| fanout: final-uring against final-tokio-local | +21.5% [+19.5, +23.5], 36 pairs | +23.0% [+20.2, +25.9], 18 pairs | +1.2% [-1.5, +4.0] not resolved |

No comparison is shown to depend on it.


## One option at a time

Change against the same engine with its default, in the same blocks. Each spread is averaged with the typical one of all options.

| question | case | variant | CPU | p99 delay | join p99 | send errors |
|---|---|---|---|---|---|---|
| Pause for a batch of sends (--uring-batch-kb): 64 against 0 | all 3 fanout cases | final-uring-b64 | -32.7% [-34.1, -31.3] | -5.5% [-12.7, +2.4] not resolved |  |  |
| Pause for a batch of sends (--uring-batch-kb): 64 against 0 | F2-512v-2region-hetero | final-uring-b64 | -33.2% [-36.5, -29.8] | -7.6% [-23.6, +11.7] not resolved |  | 0 (0 to 0) |
| Pause for a batch of sends (--uring-batch-kb): 64 against 0 | F3a-1024v-hetero | final-uring-b64 | -38.0% [-40.7, -35.3] | -7.6% [-22.0, +9.4] not resolved |  | 0 (0 to 0) |
| Pause for a batch of sends (--uring-batch-kb): 64 against 0 | F3d-1280v-4gbps-cliff | final-uring-b64 | -26.5% [-28.3, -24.6] | -1.0% [-7.1, +5.4] not resolved |  | 0 (0 to 0) |
| Connected against shared ring sockets (--uring-sock) | F2-512v-2region-hetero | final-uring-conn | -0.2% [-3.4, +3.0] not resolved | -16.8% [-35.3, +7.1] not resolved |  | 0 (0 to 0) |
| Connected against shared ring sockets (--uring-sock) | F3a-1024v-hetero | final-uring-conn | +4.9% [+1.0, +8.9] | +0.0% [-6.2, +6.6] not resolved |  | 0 (0 to 0) |
| Shard assignment on the skewed case: split (default) is the base | F4-512v-skew-15pct | final-epoll-contiguous | -23.3% [-27.6, -18.7] | +164.3% [+93.0, +262.0] |  | 4,016 (175 to 4,585) |
| Shard assignment on the skewed case: split (default) is the base | F4-512v-skew-15pct | final-epoll-striped | -3.2% [-6.6, +0.2] not resolved | -3.3% [-10.0, +4.0] not resolved |  | 0 (0 to 0) |
| Shard assignment on the skewed case: split (default) is the base | F4-512v-skew-15pct | final-uring-contiguous | -26.0% [-32.2, -19.3] | +244.4% [+190.0, +309.1] |  | 0 (0 to 354) |
| Shard assignment on the skewed case: split (default) is the base | F4-512v-skew-15pct | final-uring-striped | +2.0% [-1.6, +5.7] not resolved | -7.4% [-14.3, +0.0] not resolved |  | 0 (0 to 0) |
| Join threads under churn (--join-workers): 2 (default) is the base | F5-512v-pq-churn | final-epoll-join0 | -9.0% [-12.8, -5.1] | -1.8% [-10.1, +7.2] not resolved | -0.2% [-0.4, +0.0] not resolved | 0 (0 to 0) |
| Join threads under churn (--join-workers): 2 (default) is the base | F5-512v-pq-churn | final-epoll-join1 | -4.2% [-12.9, +5.3] not resolved | -1.3% [-8.4, +6.4] not resolved | -0.1% [-0.3, +0.1] not resolved | 0 (0 to 0) |
| Join threads under churn (--join-workers): 2 (default) is the base | F5-512v-pq-churn | final-epoll-join4 | -5.3% [-8.4, -2.2] | -2.7% [-10.4, +5.6] not resolved | -0.1% [-0.3, +0.1] not resolved | 0 (0 to 0) |


## Do the labs agree?

2 labs, each with machines and boots of its own; the sections above take their rounds together. Here every comparison over all cases, as built, lab by lab, and the difference of the last lab from the first. The interval of the pooled figure assumes that the labs are alike: it takes the rounds of all of them as equally good draws. Where a difference is resolved they are not, and the pooled interval is too narrow; one in twenty is by chance. `Not resolved` is weak evidence that they are alike: two labs of 3 rounds that differ by 1% (standard deviation) are told apart in about 26 of 100 cases, and the pooled interval then holds the truth in only 70. If the labs' own figures lie further apart than the pooled interval is wide, quote them and not the pooled one.

| comparison | lab 1 | lab 2 | lab 2 against lab 1 |
|---|---|---|---|
| wan: final-epoll against orig | -20.0% [-27.5, -11.8] | -20.1% [-25.5, -14.3] | -0.2% [-11.5, +12.6] not resolved |
| wan: final-uring against orig | -10.5% [-14.2, -6.6] | -12.9% [-16.1, -9.6] | -2.6% [-8.0, +3.0] not resolved |
| wan: final-epoll against blood | -22.8% [-26.6, -18.8] | -18.2% [-22.9, -13.3] | +5.9% [-1.9, +14.4] not resolved |
| wan: final-uring against blood | -13.7% [-20.9, -5.8] | -10.8% [-13.1, -8.5] | +3.3% [-5.7, +13.2] not resolved |
| wan: final-uring against final-epoll | +11.8% [+4.3, +19.9] | +9.1% [+2.0, +16.6] | -2.5% [-11.4, +7.4] not resolved |
| wan: orig against blood | -3.5% [-10.0, +3.4] not resolved | +2.4% [-2.4, +7.3] not resolved | +6.1% [-2.5, +15.4] not resolved |
| fanout: final-epoll against orig | -33.5% [-37.7, -29.1] | -35.4% [-37.2, -33.5] | -2.8% [-9.5, +4.3] not resolved |
| fanout: final-uring against orig | -16.1% [-20.0, -12.0] | -16.4% [-17.9, -15.0] | -0.4% [-5.3, +4.7] not resolved |
| fanout: final-uring-b256 against orig | -44.0% [-45.9, -42.1] | -45.7% [-46.9, -44.4] | -2.9% [-6.8, +1.1] not resolved |
| fanout: final-epoll against blood-uring | -20.4% [-21.7, -19.0] | -20.4% [-22.7, -18.0] | -0.0% [-3.4, +3.4] not resolved |
| fanout: final-uring against blood-uring | -0.1% [-1.7, +1.5] not resolved | +3.0% [+1.1, +4.9] | +3.1% [+0.6, +5.7] |
| fanout: final-uring-b256 against blood-uring | -33.1% [-34.2, -32.0] | -33.0% [-34.8, -31.2] | +0.2% [-3.0, +3.4] not resolved |
| fanout: final-epoll against blood-pool | -29.8% [-31.1, -28.4] | -32.8% [-34.6, -31.0] | -4.3% [-7.4, -1.1] |
| fanout: final-uring against blood-pool | -11.9% [-13.4, -10.4] | -13.1% [-14.7, -11.4] | -1.3% [-3.8, +1.2] not resolved |
| fanout: final-uring against final-epoll | +25.4% [+23.0, +27.9] | +29.4% [+26.3, +32.5] | +3.1% [-0.0, +6.4] not resolved |
| fanout: final-uring-b256 against final-epoll | -16.0% [-17.3, -14.8] | -15.9% [-17.1, -14.6] | +0.2% [-1.9, +2.3] not resolved |
| fanout: final-uring-b256 against final-uring | -33.1% [-34.1, -32.0] | -35.0% [-36.4, -33.5] | -2.9% [-5.5, -0.1] |
| fanout: final-epoll against final-tokio-local | -4.2% [-6.2, -2.2] | -5.0% [-8.0, -2.0] | -0.8% [-4.5, +3.0] not resolved |
| fanout: final-uring against final-tokio-local | +20.1% [+17.4, +22.9] | +22.9% [+19.6, +26.3] | +2.3% [-1.3, +6.0] not resolved |

Labs: 1 = the first lab; 2 = the second lab. Single-node results and interop runs: in each lab's own report.


## Loss, as counted

Datagrams are lost one by one as they arrive, before the receiving kernel can join them into trains (node/loss.py), so the same for every engine. A run whose rate chance does not explain (5 standard deviations) does not count.

| case | at | from | asked for | datagrams | lost | lowest to highest engine |
|---|---|---|---|---|---|---|
| F1-256v-hetero | new-aud | fra-srv (lab 1), ports 0x5080/0xffc0 | 5%, correlation 25% | 5,216,534 | 4.99% | 4.95 to 5.03% |
| F1-256v-hetero | new-aud | fra-srv (lab 1), ports 0x50c0/0xffc0 | 10%, correlation 25% | 5,742,262 | 9.97% | 9.90 to 10.04% |
| F1-256v-hetero | new-aud | fra-srv (lab 2), ports 0x5080/0xffc0 | 5%, correlation 25% | 5,215,494 | 4.99% | 4.94 to 5.03% |
| F1-256v-hetero | new-aud | fra-srv (lab 2), ports 0x50c0/0xffc0 | 10%, correlation 25% | 5,739,659 | 10.00% | 9.96 to 10.06% |
| F2-512v-2region-hetero | lon-tx | fra-srv (lab 1), ports 0x5080/0xffc0 | 5%, correlation 25% | 6,715,761 | 5.00% | 4.96 to 5.06% |
| F2-512v-2region-hetero | lon-tx | fra-srv (lab 1), ports 0x50c0/0xffc0 | 10%, correlation 25% | 7,392,063 | 10.02% | 9.95 to 10.07% |
| F2-512v-2region-hetero | lon-tx | fra-srv (lab 2), ports 0x5080/0xffc0 | 5%, correlation 25% | 6,708,528 | 5.00% | 4.94 to 5.04% |
| F2-512v-2region-hetero | lon-tx | fra-srv (lab 2), ports 0x50c0/0xffc0 | 10%, correlation 25% | 7,372,480 | 10.01% | 9.93 to 10.08% |
| F2-512v-2region-hetero | new-aud | fra-srv (lab 1), ports 0x5080/0xffc0 | 5%, correlation 25% | 6,707,371 | 5.01% | 4.99 to 5.04% |
| F2-512v-2region-hetero | new-aud | fra-srv (lab 1), ports 0x50c0/0xffc0 | 10%, correlation 25% | 7,401,867 | 10.00% | 9.93 to 10.09% |
| F2-512v-2region-hetero | new-aud | fra-srv (lab 2), ports 0x5080/0xffc0 | 5%, correlation 25% | 6,717,687 | 5.00% | 4.96 to 5.08% |
| F2-512v-2region-hetero | new-aud | fra-srv (lab 2), ports 0x50c0/0xffc0 | 10%, correlation 25% | 7,392,141 | 10.02% | 9.95 to 10.12% |
| F3a-1024v-hetero | lon-tx | fra-srv (lab 1), ports 0x5100/0xff80 | 5%, correlation 25% | 14,936,745 | 5.01% | 4.98 to 5.04% |
| F3a-1024v-hetero | lon-tx | fra-srv (lab 1), ports 0x5180/0xff80 | 10%, correlation 25% | 16,563,507 | 9.98% | 9.91 to 10.02% |
| F3a-1024v-hetero | lon-tx | fra-srv (lab 2), ports 0x5100/0xff80 | 5%, correlation 25% | 14,904,541 | 5.00% | 4.97 to 5.04% |
| F3a-1024v-hetero | lon-tx | fra-srv (lab 2), ports 0x5180/0xff80 | 10%, correlation 25% | 16,433,913 | 10.02% | 9.97 to 10.05% |
| F3a-1024v-hetero | new-aud | fra-srv (lab 1), ports 0x5100/0xff80 | 5%, correlation 25% | 14,896,398 | 4.99% | 4.94 to 5.04% |
| F3a-1024v-hetero | new-aud | fra-srv (lab 1), ports 0x5180/0xff80 | 10%, correlation 25% | 16,413,071 | 10.01% | 9.98 to 10.07% |
| F3a-1024v-hetero | new-aud | fra-srv (lab 2), ports 0x5100/0xff80 | 5%, correlation 25% | 14,877,751 | 5.00% | 4.97 to 5.03% |
| F3a-1024v-hetero | new-aud | fra-srv (lab 2), ports 0x5180/0xff80 | 10%, correlation 25% | 16,380,344 | 10.00% | 9.95 to 10.04% |
| F3b-1536v-hetero | lon-tx | fra-srv (lab 1), ports 0x5200/0xff00 | 5%, correlation 25% | 13,310,935 | 5.01% | 5.00 to 5.04% |
| F3b-1536v-hetero | lon-tx | fra-srv (lab 2), ports 0x5200/0xff00 | 5%, correlation 25% | 13,297,522 | 5.01% | 4.96 to 5.04% |
| F3b-1536v-hetero | new-aud | fra-srv (lab 1), ports 0x5200/0xff00 | 5%, correlation 25% | 13,273,328 | 5.01% | 4.99 to 5.04% |
| F3b-1536v-hetero | new-aud | fra-srv (lab 2), ports 0x5200/0xff00 | 5%, correlation 25% | 13,263,991 | 5.00% | 4.97 to 5.02% |
| F3c-2048v-hetero | lon-tx | fra-srv (lab 1), ports 0x5200/0xff00 | 5%, correlation 25% | 10,840,150 | 5.00% | 4.94 to 5.03% |
| F3c-2048v-hetero | lon-tx | fra-srv (lab 1), ports 0x5300/0xff00 | 10%, correlation 25% | 11,839,824 | 10.00% | 9.96 to 10.02% |
| F3c-2048v-hetero | lon-tx | fra-srv (lab 2), ports 0x5200/0xff00 | 5%, correlation 25% | 10,830,370 | 5.01% | 4.98 to 5.05% |
| F3c-2048v-hetero | lon-tx | fra-srv (lab 2), ports 0x5300/0xff00 | 10%, correlation 25% | 11,837,709 | 9.99% | 9.96 to 10.02% |
| F3c-2048v-hetero | new-aud | fra-srv (lab 1), ports 0x5200/0xff00 | 5%, correlation 25% | 10,808,908 | 5.00% | 4.97 to 5.03% |
| F3c-2048v-hetero | new-aud | fra-srv (lab 1), ports 0x5300/0xff00 | 10%, correlation 25% | 11,830,771 | 10.00% | 9.96 to 10.06% |
| F3c-2048v-hetero | new-aud | fra-srv (lab 2), ports 0x5200/0xff00 | 5%, correlation 25% | 10,795,084 | 5.00% | 4.95 to 5.03% |
| F3c-2048v-hetero | new-aud | fra-srv (lab 2), ports 0x5300/0xff00 | 10%, correlation 25% | 11,849,002 | 10.00% | 9.95 to 10.04% |
| F3d-1280v-4gbps-cliff | lon-tx | fra-srv (lab 1), ports 0x5200/0xff80 | 5%, correlation 25% | 11,930,854 | 4.99% | 4.97 to 5.01% |
| F3d-1280v-4gbps-cliff | lon-tx | fra-srv (lab 2), ports 0x5200/0xff80 | 5%, correlation 25% | 11,922,121 | 4.99% | 4.96 to 5.02% |
| F3d-1280v-4gbps-cliff | new-aud | fra-srv (lab 1), ports 0x5200/0xff80 | 5%, correlation 25% | 11,908,232 | 5.00% | 4.96 to 5.04% |
| F3d-1280v-4gbps-cliff | new-aud | fra-srv (lab 2), ports 0x5200/0xff80 | 5%, correlation 25% | 11,916,089 | 5.00% | 4.98 to 5.03% |
| F4-512v-skew-15pct | new-aud | fra-srv (lab 1), ports 0x5000/0xff80 | 15%, correlation 25% | 58,281,056 | 14.99% | 14.97 to 15.03% |
| F4-512v-skew-15pct | new-aud | fra-srv (lab 2), ports 0x5000/0xff80 | 15%, correlation 25% | 57,772,596 | 15.01% | 14.97 to 15.05% |
| F6-16c-512v-lossy-m2m | fra-srv | lon-tx (lab 1) | 3%, correlation 25% | 5,462,386 | 3.00% | 2.97 to 3.03% |
| F6-16c-512v-lossy-m2m | fra-srv | lon-tx (lab 2) | 3%, correlation 25% | 5,462,832 | 3.02% | 2.99 to 3.04% |
| F6-16c-512v-lossy-m2m | lon-tx | fra-srv (lab 1), ports 0x5080/0xff80 | 5%, correlation 25% | 10,713,665 | 5.00% | 4.98 to 5.03% |
| F6-16c-512v-lossy-m2m | lon-tx | fra-srv (lab 2), ports 0x5080/0xff80 | 5%, correlation 25% | 10,700,985 | 4.98% | 4.94 to 5.01% |
| F6-16c-512v-lossy-m2m | new-aud | fra-srv (lab 1), ports 0x5080/0xff80 | 5%, correlation 25% | 10,686,318 | 5.01% | 4.99 to 5.04% |
| F6-16c-512v-lossy-m2m | new-aud | fra-srv (lab 2), ports 0x5080/0xff80 | 5%, correlation 25% | 10,660,356 | 4.99% | 4.98 to 5.02% |
| s1_loss5 | fra-srv | lon-tx (lab 1) | 5% | 813,825 | 5.04% | 4.99 to 5.08% |
| s1_loss5 | fra-srv | lon-tx (lab 2) | 5% | 813,917 | 5.05% | 5.02 to 5.09% |
| s1_loss5 | lon-tx | fra-srv (lab 1) | 5% | 21,293 | 5.13% | 4.72 to 5.58% |
| s1_loss5 | lon-tx | fra-srv (lab 2) | 5% | 21,484 | 4.98% | 4.68 to 5.37% |
| s2_usuk5 | lon-tx | new-aud (lab 1) | 5% | 30,972 | 5.17% | 4.85 to 5.30% |
| s2_usuk5 | lon-tx | new-aud (lab 2) | 5% | 30,809 | 5.03% | 4.66 to 5.25% |
| s2_usuk5 | new-aud | lon-tx (lab 1) | 5% | 812,318 | 5.01% | 4.95 to 5.09% |
| s2_usuk5 | new-aud | lon-tx (lab 2) | 5% | 812,639 | 5.02% | 5.01 to 5.05% |
| s4_relay | fra-srv | new-aud (lab 1) | 2% | 18,220 | 2.11% | 1.99 to 2.19% |
| s4_relay | fra-srv | new-aud (lab 2) | 2% | 18,023 | 1.76% | 1.43 to 1.93% |
| s4_relay | fra-srv | lon-tx (lab 1) | 2% | 810,247 | 2.01% | 1.94 to 2.04% |
| s4_relay | fra-srv | lon-tx (lab 2) | 2% | 809,334 | 1.96% | 1.94 to 1.98% |
| s4_relay | lon-tx | fra-srv (lab 1) | 2% | 16,530 | 1.98% | 1.79 to 2.11% |
| s4_relay | lon-tx | fra-srv (lab 2) | 2% | 16,514 | 1.95% | 1.69 to 2.14% |
| s4_relay | new-aud | fra-srv (lab 1) | 2% | 811,972 | 2.00% | 1.98 to 2.03% |
| s4_relay | new-aud | fra-srv (lab 2) | 2% | 810,936 | 2.00% | 1.96 to 2.06% |
| s6_usuk5g | new-aud | lon-tx (lab 1) | 5% | 812,644 | 5.01% | 4.98 to 5.05% |
| s6_usuk5g | new-aud | lon-tx (lab 2) | 5% | 812,058 | 4.99% | 4.95 to 5.02% |
| s7_16cg | fra-srv | lon-tx (lab 1) | 3% | 1,531,181 | 3.01% | 2.94 to 3.05% |
| s7_16cg | fra-srv | lon-tx (lab 2) | 3% | 1,531,245 | 3.00% | 2.97 to 3.02% |
| s7_16cn | fra-srv | lon-tx (lab 1) | 3% | 1,530,652 | 2.99% | 2.94 to 3.02% |
| s7_16cn | fra-srv | lon-tx (lab 2) | 3% | 1,530,905 | 3.01% | 2.98 to 3.04% |
| s8_32dc | fra-srv | new-aud (lab 1) | 5% | 1,671,790 | 4.97% | 4.96 to 5.00% |
| s8_32dc | fra-srv | new-aud (lab 2) | 5% | 1,675,094 | 5.03% | 4.99 to 5.09% |
| s8_32dc | fra-srv | lon-tx (lab 1) | 5% | 1,566,874 | 4.96% | 4.94 to 4.98% |
| s8_32dc | fra-srv | lon-tx (lab 2) | 5% | 1,567,497 | 5.01% | 4.94 to 5.08% |
| s8_64aud | fra-srv | lon-tx (lab 1) | 5% | 1,574,971 | 4.99% | 4.91 to 5.05% |
| s8_64aud | fra-srv | lon-tx (lab 2) | 5% | 1,575,585 | 5.02% | 4.99 to 5.05% |
| s8_64aud | new-aud | lon-tx (lab 1) | 5% | 1,703,002 | 5.02% | 5.00 to 5.04% |
| s8_64aud | new-aud | lon-tx (lab 2) | 5% | 1,706,011 | 4.99% | 4.97 to 5.00% |


## Were the machines quiet?

| node | runs | CPU stolen by the host, s | share of the busy time | UDP datagrams dropped for a full buffer | runs that found a leftover process |
|---|---|---|---|---|---|
| fra-srv | 768 | 0.9 | 0.01% | 0 | 0 |
| lon-tx | 768 | 0.6 | 0.01% | 0 | 0 |
| new-aud | 768 | 1.3 | 0.03% | 3567 | 0 |

768 runs, 0 without a result (each was tried once more).

Seeds: 831700555, 1933409586. Contributors and viewers of the fan-out cases: final/fanout_bench.

Of the 132 blocks 88 ran the programs as they were built, the others 15 different shuffled layouts, every engine of a block the same one, every run from a new copy of the file.

CPU of a round against the mean of all rounds, every engine together: round 1 +4.0%, round 2 +2.2%, round 3 +3.2%, round 1 of lab 2 +0.3%, round 2 of lab 2 -4.4%, round 3 of lab 2 -4.8%.

# Lab 1 alone: machines, single-machine benchmarks, interop

### Machines and builds

| node | CPU | CPUs | memory MB | relevant instructions |
|---|---|---|---|---|
| lon-tx | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |
| fra-srv | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |
| new-aud | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |

Path RTTs: lon-tx -> new-aud: rtt min/avg/max/mdev = 67.019/67.053/67.091/0.026 ms; fra-srv -> lon-tx: rtt min/avg/max/mdev = 12.806/12.847/12.873/0.022 ms; fra-srv -> new-aud: rtt min/avg/max/mdev = 81.478/81.521/81.556/0.028 ms

Self-test: all ok

Independent builds: nodes with the same CPU model built identical binaries

* fra-srv: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16
* lon-tx: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16
* new-aud: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16

### Engine::turn on epoll and on io_uring, one thread per end, 127.0.0.1

On fra-srv. `service` is the older drive-it-yourself loop on epoll. A run that did not deliver everything is counted under `short` and left out.

| sessions | loop | CPU ms, both ends | against epoll | tx ns/datagram | rx ns/datagram | tx calls | rx calls | p50 us | p99 us | p99 against epoll | short |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | epoll | 27.1 (26.2 to 29.4) |  | 9,133 (8,776 to 9,622) | 10,075 (9,731 to 11,171) | 1,212 (1,211 to 1,213) | 1,231 (1,231 to 1,232) | 60 (52 to 66) | 109 (94 to 128) |  | 0 |
| 1 | service | 27.9 (26.6 to 29.9) | +2.6% [+0.9, +4.4] | 9,231 (8,651 to 9,851) | 10,498 (10,108 to 11,344) | 1,212 (1,211 to 1,214) | 1,232 (1,232 to 1,235) | 63 (53 to 67) | 102 (92 to 132) | -4.5% [-19.1, +12.8] not resolved | 0 |
| 1 | uring | 30.1 (27.2 to 31.2) | +7.2% [+3.6, +10.8] | 9,798 (8,981 to 10,495) | 11,408 (10,239 to 11,745) | 1,017 (1,017 to 1,018) | 839 (837 to 840) | 68 (61 to 86) | 109 (100 to 128) | +0.3% [-7.2, +8.5] not resolved | 0 |
| 64 | epoll | 168.9 (150.1 to 213.1) |  | 781 (693 to 1,035) | 1,074 (963 to 1,315) | 12,819 (9,192 to 26,686) | 2,951 (2,789 to 3,116) | 225 (206 to 339) | 597 (511 to 719) |  | 0 |
| 64 | service | 156.9 (151.0 to 221.4) | -3.2% [-9.0, +2.9] not resolved | 721 (676 to 1,056) | 1,010 (963 to 1,385) | 9,874 (9,510 to 27,491) | 2,974 (2,694 to 3,025) | 216 (203 to 286) | 517 (483 to 686) | -12.0% [-20.8, -2.3] | 0 |
| 64 | uring | 163.9 (157.6 to 208.4) | +2.9% [-7.6, +14.5] not resolved | 751 (713 to 970) | 1,060 (1,024 to 1,353) | 9,728 (8,081 to 28,427) | 3,127 (2,770 to 3,787) | 248 (205 to 260) | 582 (468 to 755) | -3.5% [-20.5, +17.2] not resolved | 0 |
| 512 | epoll | 894.3 (805.8 to 1,015) |  | 1,005 (905 to 1,115) | 1,141 (1,028 to 1,319) | 154,860 (151,353 to 175,549) | 7,530 (6,423 to 7,992) | 1,653 (1,459 to 1,783) | 10,972 (9,838 to 11,276) |  | 0 |
| 512 | service | 861.9 (800.0 to 961.3) | -3.0% [-11.0, +5.6] not resolved | 982 (901 to 1,079) | 1,085 (1,019 to 1,228) | 171,936 (162,082 to 188,147) | 7,085 (6,521 to 7,811) | 1,622 (1,491 to 1,794) | 10,837 (10,236 to 11,813) | +1.3% [-4.0, +6.8] not resolved | 0 |
| 512 | uring | 851.0 (801.8 to 935.4) | -5.1% [-10.8, +0.9] not resolved | 944 (875 to 1,033) | 1,099 (1,048 to 1,213) | 150,203 (138,376 to 170,105) | 9,641 (8,487 to 11,169) | 1,566 (1,426 to 1,801) | 10,207 (9,629 to 10,508) | -5.8% [-8.9, -2.5] | 0 |

One idle session: from send_frame to the frame's first datagram handed to the kernel.

| loop | p50 ns | p99 ns | calls per frame | runs |
|---|---|---|---|---|
| epoll | 12,458 (11,388 to 13,100) | 39,720 (38,668 to 42,093) | 2.00 (2.00 to 2.00) | 7 |
| service | 13,570 (12,530 to 14,321) | 41,131 (37,696 to 43,786) | 2.00 (2.00 to 2.00) | 7 |
| uring | 13,250 (12,139 to 13,831) | 41,002 (37,385 to 42,072) | 1.00 (1.00 to 1.00) | 7 |


### Engine::turn between two nodes, over the network card

lon-tx sends to fra-srv, one thread each. 0 runs gave no result. A run that did not deliver everything is counted under `short` and left out.

| sessions | io | tx CPU ms | against epoll | rx CPU ms | against epoll | tx calls | rx calls | wait p50 us | wait p99 us | p99 against epoll | short |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | epoll | 11.9 (11.4 to 12.1) |  | 15.8 (15.8 to 16.9) |  | 1,210 (1,209 to 1,210) | 1,233 (1,223 to 1,308) | 56 (32 to 69) | 203 (151 to 274) |  | 0 |
| 1 | uring | 12.1 (11.5 to 12.5) | +2.2% [-4.1, +8.9] not resolved | 16.6 (16.1 to 17.4) | +3.2% [+0.4, +6.1] | 1,012 (1,012 to 1,013) | 844 (834 to 856) | 37 (29 to 50) | 147 (115 to 268) | -23.5% [-55.7, +32.3] not resolved | 0 |
| 64 | epoll | 81.6 (78.8 to 91.7) |  | 346.8 (276.9 to 389.6) |  | 7,690 (6,026 to 12,202) | 5,023 (4,667 to 6,021) | 956 (894 to 1,042) | 2,090 (1,783 to 2,348) |  | 0 |
| 64 | uring | 83.5 (75.7 to 90.6) | -0.2% [-13.2, +14.7] not resolved | 332.0 (254.0 to 356.9) | -6.1% [-24.4, +16.6] not resolved | 6,188 (4,716 to 12,449) | 4,637 (4,441 to 5,247) | 971 (894 to 1,019) | 2,339 (1,635 to 2,378) | +2.5% [-20.1, +31.5] not resolved | 0 |
| 512 | epoll | 413.4 (359.2 to 419.2) |  | 1,444 (1,330 to 1,901) |  | 52,178 (26,224 to 57,683) | 12,595 (10,251 to 13,391) | 8,307 (7,655 to 10,845) | 20,260 (17,827 to 22,839) |  | 0 |
| 512 | uring | 402.9 (389.9 to 441.7) | +3.0% [-2.7, +9.0] not resolved | 1,793 (1,690 to 1,848) | +13.5% [-6.7, +38.1] not resolved | 33,587 (31,389 to 59,538) | 10,476 (8,813 to 10,805) | 9,206 (8,112 to 9,332) | 20,617 (18,561 to 24,011) | +4.0% [-11.8, +22.7] not resolved | 0 |

wait: how much longer than the run's fastest fragment a fragment took from send_frame to delivery.


### netsim (12 cases, one thread, no network)

On lon-tx. Random order.

| build | wall ms | against orig | protocol ms | against orig | million instructions | runs |
|---|---|---|---|---|---|---|
| blood | 830.1 (825.3 to 834.9) | +7.7% [+7.4, +8.1] | 507.2 (502.8 to 511.7) | +11.1% [+10.7, +11.5] | 7,090 (7,090 to 7,090) | 15 |
| final-avx2 | 695.7 (688.4 to 708.4) | -9.6% [-10.0, -9.2] | 383.1 (378.6 to 387.3) | -15.9% [-16.3, -15.5] | 5,466 (5,465 to 5,466) | 15 |
| final-instant | 685.3 (679.8 to 690.1) | -11.1% [-11.5, -10.8] | 366.3 (363.5 to 369.9) | -19.8% [-20.1, -19.4] | 5,119 (5,119 to 5,119) | 15 |
| final | 671.0 (666.2 to 677.5) | -12.8% [-13.2, -12.4] | 360.9 (357.9 to 364.2) | -20.8% [-21.1, -20.4] | 4,951 (4,951 to 4,951) | 15 |
| orig | 768.9 (765.4 to 779.1) |  | 455.6 (453.3 to 462.6) |  | 6,322 (6,322 to 6,323) | 15 |

Protocol counters: blood: the same in every run, NOT equal to orig; final-avx2: the same in every run, NOT equal to orig; final-instant: the same in every run, NOT equal to orig; final: the same in every run, NOT equal to orig; orig: the same in every run.


### The receive path, one thread, no network

On lon-tx, pinned to one core. before = 8ebbca02078c, after = 361074ee2905. Median (range) per datagram. Every repetition runs both programs from new pages of memory, every other one with their functions shuffled, in another order each time, so the interval of a change contains where the code happened to lie; the two of a repetition ran one after the other. With 2,048 sessions that place is worth 13 to 14% of the cycles on Zen 5, so 10 repetitions leave about +-14% there; the rows with one session are far tighter.

#### Many sessions, cold state (rx_scale)

|  | before, user cycles | after, user cycles | after against before | instructions |
|---|---|---|---|---|
| 1 sessions, 100 bytes | 303.8 (295.2 to 313.1) | 248.0 (243.3 to 266.0) | -17.5% [-19.5, -15.3] | -4.7% |
| 1 sessions, 1316 bytes | 793.9 (775.4 to 844.9) | 777.0 (753.9 to 836.1) | -2.2% [-3.3, -1.2] | -3.9% |
| 128 sessions, 100 bytes | 354.6 (344.6 to 370.1) | 270.2 (267.5 to 275.6) | -23.8% [-25.1, -22.4] | -5.0% |
| 128 sessions, 1316 bytes | 1,465 (1,393 to 1,510) | 1,074 (1,002 to 1,130) | -26.7% [-28.1, -25.3] | -4.2% |
| 2,048 sessions, 100 bytes | 1,063 (806.1 to 1,234) | 528.3 (472.4 to 651.6) | -49.0% [-55.7, -41.3] | -5.0% |
| 2,048 sessions, 1316 bytes | 1,694 (1,667 to 1,765) | 1,309 (1,262 to 1,370) | -22.8% [-24.7, -20.8] | -4.1% |
| all rows, each weighing the same |  |  | -25.0% [-26.8, -23.2] |  |
| the same, repetitions in the built order |  |  | -25.1% [-26.9, -23.2] |  |
| the same, shuffled repetitions |  |  | -24.9% [-33.8, -14.8] |  |

#### One session, recorded streams, input in cache (rx_replay)

|  | before, ns | after, ns | after against before |
|---|---|---|---|
| case 0 | 53.2 (52.5 to 53.9) | 50.7 (50.5 to 52.1) | -4.4% [-4.9, -3.8] |
| case 1 | 124.9 (122.4 to 125.9) | 121.1 (119.8 to 122.5) | -2.9% [-3.3, -2.4] |
| case 2 | 124.2 (122.6 to 125.8) | 102.3 (101.5 to 105.7) | -17.2% [-18.3, -16.2] |
| case 3 | 296.3 (295.5 to 298.1) | 291.9 (291.3 to 292.2) | -1.6% [-1.9, -1.3] |
| case 4 | 367.5 (365.8 to 388.5) | 365.5 (364.5 to 370.2) | -0.9% [-1.9, +0.1] not resolved |
| case 5 | 356.0 (355.3 to 358.0) | 357.2 (356.5 to 358.6) | +0.3% [+0.1, +0.6] |
| case 6 | 152.3 (145.3 to 158.4) | 136.5 (131.0 to 142.0) | -10.2% [-12.1, -8.2] |
| case 7 | 91.8 (90.4 to 94.3) | 85.2 (83.6 to 86.8) | -7.3% [-8.7, -5.9] |
| case 8 | 175.2 (172.0 to 178.9) | 172.0 (169.3 to 175.7) | -1.5% [-2.2, -0.9] |
| case 9 | 90.2 (89.7 to 91.5) | 68.9 (67.6 to 70.1) | -23.7% [-24.5, -22.9] |
| all rows, each weighing the same |  |  | -7.3% [-7.5, -7.0] |
| the same, repetitions in the built order |  |  | -7.2% [-7.5, -6.8] |
| the same, shuffled repetitions |  |  | -7.4% [-8.1, -6.7] |


### What the place of the code in memory is worth for a whole program

On new-aud, with nothing else running, 127.0.0.1: one shard and 256 viewers, or one WAN sender and receiver, a core each, 4 at a time. `Built`: the program as it was built, from a new copy of the file every time. `New`: the same with one of its 16 shuffled layouts. These are the two kinds of blocks in the rounds. `One`: as built, always from the same file.

Shuffled against built, taken at the same moment. The programs need not lose the same: what one loses more than another moves their comparison in the shuffled blocks.

| program | moments | CPU | user cycles | user instructions |
|---|---|---|---|---|
| wan-final-epoll | 37 | +1.3% [+0.3, +2.3] | +2.6% [+1.0, +4.1] | -0.0% [-0.0, +0.0] not resolved |
| final-tokio-local | 37 | +3.5% [+0.6, +6.6] | +4.3% [+2.2, +6.4] | -0.0% [-0.3, +0.3] not resolved |
| final-epoll | 37 | +2.0% [-0.1, +4.1] not resolved | +1.2% [-0.7, +3.0] not resolved | +0.0% [-0.2, +0.2] not resolved |
| moves final-epoll against final-tokio-local by |  | -1.5% [-4.9, +2.1] not resolved | -3.0% [-5.6, -0.3] | +0.0% [-0.3, +0.4] not resolved |

| program |  | runs | spread, one | spread, new | the place of the code | mean of new against one |
|---|---|---|---|---|---|---|
| wan-final-epoll | CPU | 111 | 23.05% | 24.06% | 6.89% [0.00, 21.99] | -1.0% [-9.8, +8.7] |
| wan-final-epoll | user cycles | 111 | 4.36% | 5.04% | 2.52% [0.00, 5.05] | -1.1% [-2.9, +0.7] |
| wan-final-epoll | user instructions | 111 | 0.02% | 0.02% | 0.00% [0.00, 0.02] | +0.0% [-0.0, +0.0] |
| final-tokio-local | CPU | 111 | 20.38% | 19.72% | 0.00% [0.00, 16.33] | +0.2% [-7.6, +8.6] |
| final-tokio-local | user cycles | 111 | 6.90% | 5.68% | 0.00% [0.00, 3.00] | +0.4% [-2.2, +3.0] |
| final-tokio-local | user instructions | 111 | 1.13% | 0.81% | 0.00% [0.00, 0.00] | -0.3% [-0.7, +0.1] |
| final-epoll | CPU | 111 | 21.59% | 21.42% | 0.00% [0.00, 18.39] | +1.6% [-6.8, +10.7] |
| final-epoll | user cycles | 111 | 4.92% | 5.51% | 2.49% [0.00, 5.39] | +1.6% [-0.4, +3.7] |
| final-epoll | user instructions | 111 | 0.60% | 0.61% | 0.11% [0.00, 0.54] | -0.1% [-0.3, +0.2] |

What `new` spreads more than `one` is the place of the code; spreads are standard deviations of one run, the ranges 95% for normal noise, which this is not quite. So few runs see only a large effect: an upper limit near the noise of one run says nothing against a smaller one. The intervals of the rounds do not need this figure, they contain the place. The last column is how lucky or unlucky the one build was, against the average place.


### Interop: one build sends, another receives

| case | sender -> receiver | delivery | p99 ms | problem |
|---|---|---|---|---|
| s6_usuk5g | orig -> final-uring | 100.00% | 0.08 | none |
| s6_usuk5g | final-uring -> orig | 99.48% | 0.17 | none |
| s6_usuk5g | orig -> final-epoll | 100.00% | 0.12 | none |
| s6_usuk5g | final-epoll -> orig | 100.00% | 0.26 | none |
| s6_usuk5g | blood -> final-uring | 100.00% | 0.15 | none |
| s6_usuk5g | final-uring -> blood | 100.00% | 0.52 | none |




# Lab 2 alone: machines, single-machine benchmarks, interop

### Machines and builds

| node | CPU | CPUs | memory MB | relevant instructions |
|---|---|---|---|---|
| lon-tx | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |
| fra-srv | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |
| new-aud | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |

Path RTTs: lon-tx -> new-aud: rtt min/avg/max/mdev = 71.492/71.555/71.592/0.033 ms; fra-srv -> lon-tx: rtt min/avg/max/mdev = 12.307/12.361/12.394/0.034 ms; fra-srv -> new-aud: rtt min/avg/max/mdev = 81.491/81.522/81.570/0.026 ms

Self-test: all ok

Independent builds: nodes with the same CPU model built identical binaries

* fra-srv: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16
* lon-tx: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16
* new-aud: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16

### Engine::turn on epoll and on io_uring, one thread per end, 127.0.0.1

On fra-srv. `service` is the older drive-it-yourself loop on epoll. A run that did not deliver everything is counted under `short` and left out.

| sessions | loop | CPU ms, both ends | against epoll | tx ns/datagram | rx ns/datagram | tx calls | rx calls | p50 us | p99 us | p99 against epoll | short |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | epoll | 37.3 (30.5 to 44.0) |  | 12,260 (9,898 to 14,074) | 14,013 (11,653 to 17,041) | 1,212 (1,209 to 1,213) | 1,232 (1,227 to 1,232) | 82 (66 to 86) | 174 (144 to 201) |  | 0 |
| 1 | service | 36.8 (28.3 to 45.5) | -2.6% [-21.1, +20.1] not resolved | 11,937 (9,305 to 14,704) | 14,059 (10,638 to 17,411) | 1,212 (1,209 to 1,213) | 1,232 (1,231 to 1,233) | 79 (60 to 95) | 166 (127 to 192) | -10.0% [-26.7, +10.4] not resolved | 0 |
| 1 | uring | 37.1 (30.8 to 50.5) | +3.5% [-16.0, +27.6] not resolved | 12,216 (10,544 to 16,300) | 14,024 (11,172 to 19,398) | 1,014 (1,014 to 1,017) | 836 (835 to 839) | 80 (66 to 104) | 183 (166 to 219) | +6.5% [-11.2, +27.7] not resolved | 0 |
| 64 | epoll | 178.3 (150.1 to 196.6) |  | 832 (693 to 922) | 1,134 (963 to 1,247) | 9,065 (5,498 to 12,022) | 3,054 (2,878 to 3,123) | 275 (210 to 288) | 624 (474 to 794) |  | 0 |
| 64 | service | 175.3 (163.7 to 222.0) | +3.4% [-8.9, +17.4] not resolved | 812 (752 to 1,044) | 1,122 (1,053 to 1,403) | 8,121 (5,059 to 25,943) | 2,950 (2,774 to 3,049) | 258 (238 to 338) | 611 (545 to 782) | +0.9% [-18.5, +24.8] not resolved | 0 |
| 64 | uring | 198.1 (171.4 to 225.2) | +8.8% [-3.1, +22.1] not resolved | 901 (795 to 1,073) | 1,264 (1,087 to 1,409) | 5,947 (3,795 to 10,423) | 3,243 (2,909 to 3,709) | 278 (248 to 361) | 636 (561 to 793) | +6.2% [-11.8, +27.9] not resolved | 0 |
| 512 | epoll | 808.9 (782.2 to 831.4) |  | 890 (879 to 928) | 1,051 (986 to 1,082) | 159,903 (150,168 to 174,031) | 8,817 (7,311 to 10,108) | 1,561 (1,519 to 1,633) | 10,173 (9,847 to 10,872) |  | 0 |
| 512 | service | 814.3 (794.4 to 980.1) | +5.4% [-2.3, +13.7] not resolved | 912 (876 to 1,073) | 1,047 (1,023 to 1,281) | 170,638 (165,825 to 190,257) | 8,704 (6,961 to 9,078) | 1,611 (1,562 to 2,183) | 10,089 (9,698 to 11,093) | -1.1% [-6.7, +4.9] not resolved | 0 |
| 512 | uring | 818.5 (795.0 to 866.0) | +2.0% [-1.8, +6.0] not resolved | 884 (863 to 935) | 1,078 (1,043 to 1,143) | 143,207 (136,125 to 156,153) | 10,416 (9,996 to 11,172) | 1,533 (1,462 to 1,613) | 9,994 (9,830 to 10,585) | -2.4% [-7.8, +3.3] not resolved | 0 |

One idle session: from send_frame to the frame's first datagram handed to the kernel.

| loop | p50 ns | p99 ns | calls per frame | runs |
|---|---|---|---|---|
| epoll | 11,467 (11,368 to 12,089) | 39,921 (36,644 to 42,874) | 2.00 (2.00 to 2.00) | 7 |
| service | 13,020 (12,359 to 13,230) | 39,039 (38,529 to 40,491) | 2.00 (2.00 to 2.00) | 7 |
| uring | 12,210 (12,068 to 12,869) | 39,520 (37,097 to 41,543) | 1.00 (1.00 to 1.00) | 7 |


### Engine::turn between two nodes, over the network card

lon-tx sends to fra-srv, one thread each. 0 runs gave no result. A run that did not deliver everything is counted under `short` and left out.

| sessions | io | tx CPU ms | against epoll | rx CPU ms | against epoll | tx calls | rx calls | wait p50 us | wait p99 us | p99 against epoll | short |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | epoll | 11.7 (10.6 to 12.0) |  | 15.1 (14.6 to 15.3) |  | 1,209 (1,209 to 1,211) | 1,226 (1,221 to 1,230) | 43 (29 to 48) | 132 (98 to 390) |  | 0 |
| 1 | uring | 12.2 (10.9 to 12.5) | +3.8% [+0.7, +7.1] | 16.4 (15.8 to 17.7) | +10.6% [+1.5, +20.5] | 1,012 (1,012 to 1,012) | 869 (837 to 1,015) | 57 (42 to 62) | 158 (133 to 188) | -5.3% [-56.9, +108.1] not resolved | 0 |
| 64 | epoll | 81.5 (76.9 to 89.9) |  | 274.1 (205.9 to 327.6) |  | 8,195 (5,600 to 11,869) | 4,873 (4,352 to 5,453) | 979 (817 to 1,095) | 1,976 (1,628 to 2,333) |  | 0 |
| 64 | uring | 82.2 (77.1 to 92.5) | +0.8% [-8.9, +11.5] not resolved | 248.7 (196.3 to 286.3) | -9.2% [-34.6, +25.9] not resolved | 7,567 (5,157 to 9,712) | 4,345 (4,054 to 4,723) | 916 (799 to 1,087) | 1,980 (1,879 to 2,403) | +2.7% [-17.3, +27.7] not resolved | 0 |
| 512 | epoll | 401.9 (364.2 to 418.6) |  | 1,414 (1,178 to 1,598) |  | 43,902 (35,181 to 55,016) | 11,897 (9,913 to 13,725) | 7,477 (7,101 to 8,890) | 22,405 (18,488 to 24,280) |  | 0 |
| 512 | uring | 397.9 (379.2 to 457.4) | +2.1% [-6.7, +11.7] not resolved | 1,441 (1,324 to 1,666) | +4.7% [-7.8, +18.9] not resolved | 35,221 (28,138 to 51,621) | 10,116 (9,689 to 13,353) | 8,532 (6,499 to 8,688) | 17,521 (16,507 to 21,811) | -15.9% [-24.8, -6.0] | 0 |

wait: how much longer than the run's fastest fragment a fragment took from send_frame to delivery.


### netsim (12 cases, one thread, no network)

On lon-tx. Random order.

| build | wall ms | against orig | protocol ms | against orig | million instructions | runs |
|---|---|---|---|---|---|---|
| blood | 826.8 (822.5 to 833.8) | +7.8% [+7.5, +8.1] | 505.4 (503.1 to 511.2) | +11.3% [+10.9, +11.7] | 7,090 (7,089 to 7,090) | 15 |
| final-avx2 | 693.4 (688.8 to 708.5) | -9.5% [-10.0, -9.1] | 381.9 (380.1 to 387.0) | -15.9% [-16.2, -15.6] | 5,466 (5,465 to 5,466) | 15 |
| final-instant | 684.7 (677.1 to 690.6) | -10.9% [-11.3, -10.5] | 365.8 (361.6 to 369.6) | -19.5% [-19.9, -19.1] | 5,119 (5,119 to 5,119) | 15 |
| final | 672.3 (667.7 to 687.0) | -12.3% [-12.7, -11.8] | 361.6 (358.8 to 366.0) | -20.4% [-20.8, -20.1] | 4,951 (4,951 to 4,951) | 15 |
| orig | 767.8 (762.1 to 774.5) |  | 454.0 (451.2 to 458.0) |  | 6,322 (6,322 to 6,322) | 15 |

Protocol counters: blood: the same in every run, NOT equal to orig; final-avx2: the same in every run, NOT equal to orig; final-instant: the same in every run, NOT equal to orig; final: the same in every run, NOT equal to orig; orig: the same in every run.


### The receive path, one thread, no network

On lon-tx, pinned to one core. before = 8ebbca02078c, after = 361074ee2905. Median (range) per datagram. Every repetition runs both programs from new pages of memory, every other one with their functions shuffled, in another order each time, so the interval of a change contains where the code happened to lie; the two of a repetition ran one after the other. With 2,048 sessions that place is worth 13 to 14% of the cycles on Zen 5, so 10 repetitions leave about +-14% there; the rows with one session are far tighter.

#### Many sessions, cold state (rx_scale)

|  | before, user cycles | after, user cycles | after against before | instructions |
|---|---|---|---|---|
| 1 sessions, 100 bytes | 302.9 (299.5 to 305.8) | 252.7 (243.9 to 258.4) | -16.8% [-18.1, -15.4] | -4.7% |
| 1 sessions, 1316 bytes | 797.6 (770.8 to 862.9) | 763.5 (741.8 to 822.6) | -4.4% [-5.7, -3.2] | -3.9% |
| 128 sessions, 100 bytes | 360.1 (349.0 to 369.0) | 269.9 (265.8 to 275.8) | -24.7% [-25.8, -23.6] | -5.0% |
| 128 sessions, 1316 bytes | 1,451 (1,392 to 1,504) | 1,093 (1,050 to 1,146) | -24.3% [-26.2, -22.3] | -4.2% |
| 2,048 sessions, 100 bytes | 1,025 (963.0 to 1,150) | 480.6 (464.2 to 593.2) | -51.5% [-53.9, -49.0] | -5.0% |
| 2,048 sessions, 1316 bytes | 1,683 (1,648 to 1,756) | 1,317 (1,266 to 1,432) | -21.4% [-24.4, -18.3] | -4.1% |
| all rows, each weighing the same |  |  | -25.4% [-26.2, -24.5] |  |
| the same, repetitions in the built order |  |  | -25.5% [-26.6, -24.4] |  |
| the same, shuffled repetitions |  |  | -25.1% [-26.6, -23.6] |  |

#### One session, recorded streams, input in cache (rx_replay)

|  | before, ns | after, ns | after against before |
|---|---|---|---|
| case 0 | 53.4 (52.5 to 54.4) | 50.6 (50.2 to 52.2) | -4.8% [-5.4, -4.2] |
| case 1 | 123.6 (122.2 to 125.4) | 120.4 (119.2 to 121.9) | -2.5% [-2.9, -2.1] |
| case 2 | 124.2 (123.0 to 124.9) | 102.2 (100.7 to 103.5) | -17.5% [-18.0, -17.1] |
| case 3 | 296.0 (294.2 to 298.1) | 291.5 (290.2 to 313.6) | -0.7% [-2.5, +1.0] not resolved |
| case 4 | 367.4 (364.2 to 368.9) | 364.7 (363.4 to 386.2) | +0.5% [-1.4, +2.4] not resolved |
| case 5 | 354.5 (353.6 to 356.8) | 356.8 (355.3 to 358.4) | +0.5% [+0.1, +0.9] |
| case 6 | 156.1 (150.8 to 161.2) | 137.0 (131.4 to 138.7) | -12.4% [-13.6, -11.1] |
| case 7 | 91.9 (90.6 to 92.8) | 85.4 (83.5 to 86.3) | -7.2% [-8.0, -6.4] |
| case 8 | 174.5 (172.4 to 177.9) | 171.7 (169.8 to 174.8) | -1.8% [-2.5, -1.2] |
| case 9 | 90.5 (89.1 to 91.5) | 68.5 (66.5 to 69.9) | -24.2% [-24.9, -23.5] |
| all rows, each weighing the same |  |  | -7.4% [-7.7, -7.1] |
| the same, repetitions in the built order |  |  | -7.6% [-7.9, -7.2] |
| the same, shuffled repetitions |  |  | -7.0% [-7.6, -6.4] |


### What the place of the code in memory is worth for a whole program

On new-aud, with nothing else running, 127.0.0.1: one shard and 256 viewers, or one WAN sender and receiver, a core each, 4 at a time. `Built`: the program as it was built, from a new copy of the file every time. `New`: the same with one of its 16 shuffled layouts. These are the two kinds of blocks in the rounds. `One`: as built, always from the same file.

Shuffled against built, taken at the same moment. The programs need not lose the same: what one loses more than another moves their comparison in the shuffled blocks.

| program | moments | CPU | user cycles | user instructions |
|---|---|---|---|---|
| wan-final-epoll | 37 | +1.7% [-0.1, +3.4] not resolved | +1.9% [+0.5, +3.4] | -0.0% [-0.0, +0.0] not resolved |
| final-tokio-local | 37 | +1.3% [-1.3, +4.0] not resolved | +1.7% [-1.1, +4.5] not resolved | -0.1% [-0.6, +0.3] not resolved |
| final-epoll | 37 | +2.4% [-0.5, +5.4] not resolved | +3.9% [+0.9, +6.9] | +0.0% [-0.3, +0.3] not resolved |
| moves final-epoll against final-tokio-local by |  | +1.0% [-2.8, +5.0] not resolved | +2.2% [-1.8, +6.4] not resolved | +0.2% [-0.4, +0.7] not resolved |

| program |  | runs | spread, one | spread, new | the place of the code | mean of new against one |
|---|---|---|---|---|---|---|
| wan-final-epoll | CPU | 111 | 25.05% | 25.37% | 3.99% [0.00, 22.38] | +0.3% [-9.3, +10.9] |
| wan-final-epoll | user cycles | 111 | 2.67% | 4.61% | 3.76% [2.06, 5.49] | +1.8% [+0.4, +3.2] |
| wan-final-epoll | user instructions | 111 | 0.01% | 0.02% | 0.01% [0.00, 0.02] | -0.0% [-0.0, +0.0] |
| final-tokio-local | CPU | 111 | 17.83% | 18.39% | 4.51% [0.00, 16.59] | -1.8% [-8.6, +5.5] |
| final-tokio-local | user cycles | 111 | 7.77% | 6.86% | 0.00% [0.00, 4.71] | -0.9% [-3.8, +2.1] |
| final-tokio-local | user instructions | 111 | 1.25% | 1.03% | 0.00% [0.00, 0.54] | -0.2% [-0.7, +0.3] |
| final-epoll | CPU | 111 | 23.55% | 23.97% | 4.48% [0.00, 21.29] | -1.7% [-10.5, +8.1] |
| final-epoll | user cycles | 111 | 7.10% | 8.43% | 4.54% [0.00, 8.61] | -0.8% [-3.8, +2.2] |
| final-epoll | user instructions | 111 | 0.98% | 1.05% | 0.38% [0.00, 0.99] | -0.1% [-0.5, +0.3] |

What `new` spreads more than `one` is the place of the code; spreads are standard deviations of one run, the ranges 95% for normal noise, which this is not quite. So few runs see only a large effect: an upper limit near the noise of one run says nothing against a smaller one. The intervals of the rounds do not need this figure, they contain the place. The last column is how lucky or unlucky the one build was, against the average place.


### Interop: one build sends, another receives

| case | sender -> receiver | delivery | p99 ms | problem |
|---|---|---|---|---|
| s6_usuk5g | orig -> final-uring | 100.00% | 0.06 | none |
| s6_usuk5g | final-uring -> orig | 100.00% | 0.13 | none |
| s6_usuk5g | orig -> final-epoll | 100.00% | 0.13 | none |
| s6_usuk5g | final-epoll -> orig | 100.00% | 0.21 | none |
| s6_usuk5g | blood -> final-uring | 100.00% | 0.14 | none |
| s6_usuk5g | final-uring -> blood | 100.00% | 0.22 | none |
