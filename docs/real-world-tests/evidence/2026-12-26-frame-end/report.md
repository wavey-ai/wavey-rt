# Repairs behind the frame, 2 labs together

CPU = rusage of the processes under test. Intervals are 95%, from runs paired inside a block; `not resolved` = no difference shown. For a single, noisy case they are nearer to 90%. Method: head of driver/analyze.py.


## In short

Fan-out, CPU of the server, mean change over the cases, 8 rounds:

`As built` is the figure to quote: from the blocks that ran the programs with their functions in the order the build gave them. It holds for these builds; another build of the same source may differ by about 1% an engine, which is not in the interval.

* final-epoll-fe against final-epoll: as built -29.0% [-29.9, -28.1]; shuffled blocks included -29.2% [-30.0, -28.5], 8 cases; lab 1 alone -28.8% [-30.5, -27.2]; lab 2 alone -29.3% [-30.6, -27.9]
* final-epoll-fe against blood-pool: as built -52.1% [-52.7, -51.6]; shuffled blocks included -52.1% [-52.5, -51.7], 8 cases; lab 1 alone -52.4% [-53.4, -51.3]; lab 2 alone -52.1% [-52.7, -51.5]
* final-epoll-fe against blood-uring: as built -44.0% [-44.5, -43.4]; shuffled blocks included -43.8% [-44.3, -43.4], 8 cases; lab 1 alone -44.1% [-45.2, -43.1]; lab 2 alone -44.0% [-44.8, -43.2]
* final-epoll against blood-pool: as built -32.6% [-33.5, -31.7]; shuffled blocks included -32.4% [-33.1, -31.6], 8 cases; lab 1 alone -33.1% [-34.7, -31.4]; lab 2 alone -32.2% [-33.7, -30.8]
* final-epoll against blood-uring: as built -21.1% [-22.1, -20.1]; shuffled blocks included -20.6% [-21.4, -19.8], 8 cases; lab 1 alone -21.5% [-23.4, -19.6]; lab 2 alone -20.9% [-22.1, -19.5]
* blood-pool-fe against blood-pool: as built -0.2% [-0.8, +0.3] not resolved; shuffled blocks included -0.3% [-0.7, +0.1] not resolved, 8 cases; lab 1 alone -0.4% [-1.1, +0.4] not resolved; lab 2 alone -0.1% [-1.0, +0.9] not resolved
* final-epoll-fe against blood-pool-fe: as built -52.0% [-52.6, -51.5]; shuffled blocks included -52.0% [-52.4, -51.5], 8 cases; lab 1 alone -52.2% [-53.3, -51.1]; lab 2 alone -52.0% [-52.7, -51.3]
* these intervals assume that the labs are alike, and contain no difference between them; `not resolved` in the table of the labs is weak evidence that they are
* collapsed runs: none

Commits: orig ce92d123b23d, final fc5fbb760f32, Blood's std 3202d133cdc6.


## The comparisons of the rule

By the program written for the rule (README.md has the rule). A frame is late if it comes more than half a frame interval after the viewer's quickest frame; the figure is the share of all viewers' frames. `Worse region`: the same among the viewers of the region where it is larger; p50, p95 and p99 come from there too. Relative changes, mean over the 8 cases, 95% intervals. Each table takes a case's spread from its own runs only. The lab program's `as built` figures, above and below, take it from all runs of the case, so their intervals are a little different.

### As built, the figures to quote: 42 of the 64 blocks

| comparison | late frames | late frames, worse region | p99 | p95 | p50 | CPU |
|---|---|---|---|---|---|---|
| final-epoll-fe against final-epoll | -51.7% [-52.9, -50.5] | -45.9% [-47.1, -44.7] | -39.7% [-43.8, -35.3] | -82.5% [-84.6, -80.1] | -21.7% [-24.8, -18.5] | -29.0% [-29.8, -28.2] |
| final-epoll-fe against blood-pool | -50.9% [-52.1, -49.7] | -43.1% [-44.3, -41.9] | -32.0% [-36.2, -27.5] | -80.8% [-81.8, -79.7] | -28.6% [-31.5, -25.5] | -52.1% [-52.6, -51.7] |
| final-epoll-fe against blood-uring | -52.8% [-53.8, -51.8] | -46.6% [-47.6, -45.6] | -36.8% [-40.8, -32.6] | -85.5% [-87.0, -83.8] | -31.6% [-33.7, -29.4] | -44.0% [-44.5, -43.5] |
| final-epoll against blood-pool | +1.6% [+0.4, +2.9] | +5.1% [+3.9, +6.3] | +12.8% [+5.8, +20.3] | +9.7% [-3.2, +24.4] not resolved | -8.8% [-12.2, -5.2] | -32.6% [-33.4, -31.8] |
| final-epoll against blood-uring | -2.3% [-3.8, -0.7] | -1.3% [-2.9, +0.3] not resolved | +4.8% [-1.8, +11.8] not resolved | -17.0% [-31.0, -0.2] | -12.6% [-15.4, -9.6] | -21.1% [-22.0, -20.2] |
| blood-pool-fe against blood-pool | -9.9% [-10.9, -8.9] | -0.8% [-2.0, +0.5] not resolved | -0.5% [-4.0, +3.2] not resolved | -5.9% [-20.1, +10.7] not resolved | +0.8% [-3.4, +5.2] not resolved | -0.2% [-0.8, +0.3] not resolved |
| final-epoll-fe against blood-pool-fe | -45.5% [-46.9, -44.1] | -42.7% [-44.1, -41.2] | -31.7% [-36.3, -26.7] | -79.6% [-82.8, -75.7] | -29.2% [-31.5, -26.7] | -52.0% [-52.6, -51.5] |

### All 64 blocks

| comparison | late frames | late frames, worse region | p99 | p95 | p50 | CPU |
|---|---|---|---|---|---|---|
| final-epoll-fe against final-epoll | -51.7% [-52.5, -50.8] | -45.8% [-46.7, -44.9] | -38.4% [-41.5, -35.1] | -83.1% [-84.7, -81.4] | -22.0% [-24.0, -20.0] | -29.2% [-30.0, -28.5] |
| final-epoll-fe against blood-pool | -51.0% [-51.8, -50.1] | -43.1% [-44.0, -42.2] | -31.3% [-34.4, -28.2] | -81.0% [-82.1, -79.9] | -28.6% [-31.0, -26.2] | -52.1% [-52.5, -51.7] |
| final-epoll-fe against blood-uring | -53.4% [-54.8, -51.9] | -47.3% [-49.1, -45.4] | -36.2% [-39.3, -32.9] | -86.0% [-87.1, -84.8] | -31.8% [-33.5, -30.1] | -43.8% [-44.3, -43.4] |
| final-epoll against blood-pool | +1.4% [+0.4, +2.5] | +5.0% [+4.0, +6.1] | +11.4% [+6.2, +16.8] | +12.5% [+2.5, +23.5] | -8.4% [-11.2, -5.6] | -32.4% [-33.1, -31.6] |
| final-epoll against blood-uring | -3.5% [-6.2, -0.8] | -2.7% [-5.9, +0.7] not resolved | +3.5% [-2.0, +9.4] not resolved | -16.8% [-25.3, -7.4] | -12.6% [-14.8, -10.2] | -20.6% [-21.4, -19.8] |
| blood-pool-fe against blood-pool | -9.6% [-10.4, -8.8] | -0.4% [-1.5, +0.7] not resolved | +0.8% [-2.2, +4.0] not resolved | -3.5% [-11.9, +5.7] not resolved | +0.3% [-2.7, +3.3] not resolved | -0.3% [-0.7, +0.1] not resolved |
| final-epoll-fe against blood-pool-fe | -45.7% [-46.8, -44.7] | -42.9% [-44.0, -41.7] | -31.9% [-35.2, -28.5] | -80.3% [-82.2, -78.2] | -28.8% [-30.7, -26.8] | -52.0% [-52.4, -51.5] |

### Late frames by case, all blocks

| case | final-epoll-fe / final-epoll | final-epoll-fe / blood-pool | final-epoll-fe / blood-uring | final-epoll / blood-pool | final-epoll / blood-uring | blood-pool-fe / blood-pool | final-epoll-fe / blood-pool-fe |
|---|---|---|---|---|---|---|---|
| F1-256v-hetero | -52.2% [-54.5, -49.8] | -49.6% [-51.6, -47.6] | -52.3% [-54.6, -49.9] | +5.4% [+2.5, +8.3] | -0.2% [-4.0, +3.9] not resolved | -1.6% [-3.6, +0.5] not resolved | -48.8% [-50.6, -47.1] |
| F2-512v-2region-hetero | -57.7% [-59.0, -56.4] | -57.2% [-58.7, -55.6] | -57.8% [-59.9, -55.7] | +1.3% [-1.2, +3.8] not resolved | -0.3% [-4.0, +3.5] not resolved | -11.3% [-13.9, -8.6] | -51.7% [-54.2, -49.0] |
| F3a-1024v-hetero | -60.4% [-61.8, -59.0] | -59.3% [-60.5, -58.0] | -61.7% [-63.3, -60.0] | +3.0% [+0.5, +5.5] | -3.2% [-6.8, +0.6] not resolved | -15.3% [-17.0, -13.7] | -51.9% [-53.3, -50.4] |
| F3b-1536v-hetero | -37.2% [-38.9, -35.6] | -37.5% [-39.3, -35.6] | -39.4% [-42.1, -36.7] | -0.4% [-2.3, +1.6] not resolved | -3.5% [-6.8, -0.0] | -15.6% [-17.9, -13.2] | -25.9% [-28.7, -23.0] |
| F3c-2048v-hetero | -39.6% [-41.2, -38.0] | -37.9% [-39.4, -36.3] | -48.3% [-58.1, -36.2] | +2.9% [+0.9, +4.9] | -14.3% [-29.9, +4.6] not resolved | -15.5% [-17.0, -13.9] | -26.5% [-28.8, -24.1] |
| F3d-1280v-4gbps-cliff | -51.6% [-53.5, -49.7] | -52.1% [-53.8, -50.2] | -54.3% [-56.8, -51.8] | -0.9% [-3.0, +1.3] not resolved | -5.6% [-9.1, -1.9] | -13.9% [-15.4, -12.2] | -44.4% [-46.6, -42.0] |
| F4-512v-skew-15pct | -64.4% [-65.9, -62.8] | -58.6% [-60.9, -56.3] | -60.6% [-62.9, -58.2] | +16.0% [+12.7, +19.5] | +10.5% [+5.5, +15.7] | -1.9% [-5.1, +1.4] not resolved | -57.8% [-59.9, -55.7] |
| F6-16c-512v-lossy-m2m | -43.0% [-49.5, -35.5] | -50.6% [-56.2, -44.3] | -48.5% [-53.5, -43.0] | -13.4% [-18.5, -8.0] | -9.7% [-16.0, -2.9] | -0.1% [-4.8, +4.9] not resolved | -50.6% [-56.8, -43.5] |

### Late frames, of 100: median (range)

| case | final-epoll | final-epoll-fe | blood-uring | blood-pool | blood-pool-fe |
|---|---|---|---|---|---|
| F1-256v-hetero | 5.66 (5.55 to 6.06) | 2.68 (2.57 to 2.90) | 5.68 (5.59 to 5.86) | 5.40 (5.28 to 5.56) | 5.33 (5.19 to 5.52) |
| F2-512v-2region-hetero | 3.33 (3.13 to 3.37) | 1.37 (1.32 to 1.49) | 3.31 (3.20 to 3.35) | 3.26 (3.10 to 3.33) | 2.86 (2.74 to 3.04) |
| F3a-1024v-hetero | 3.48 (3.35 to 3.56) | 1.37 (1.28 to 1.42) | 3.58 (3.47 to 3.65) | 3.38 (3.29 to 3.41) | 2.85 (2.75 to 2.93) |
| F3b-1536v-hetero | 1.50 (1.44 to 1.54) | 0.94 (0.89 to 0.97) | 1.55 (1.49 to 1.59) | 1.50 (1.47 to 1.53) | 1.27 (1.19 to 1.31) |
| F3c-2048v-hetero | 3.31 (3.14 to 3.37) | 1.97 (1.93 to 2.06) | 3.47 (3.28 to 7.33) | 3.21 (3.12 to 3.22) | 2.69 (2.63 to 2.81) |
| F3d-1280v-4gbps-cliff | 0.97 (0.92 to 0.98) | 0.46 (0.44 to 0.49) | 1.01 (0.94 to 1.08) | 0.96 (0.93 to 1.00) | 0.84 (0.79 to 0.85) |
| F4-512v-skew-15pct | 2.09 (2.05 to 2.16) | 0.75 (0.72 to 0.81) | 1.94 (1.72 to 1.99) | 1.80 (1.69 to 1.91) | 1.78 (1.68 to 1.86) |
| F6-16c-512v-lossy-m2m | 4.01 (3.83 to 4.40) | 2.30 (1.91 to 2.82) | 4.48 (4.11 to 4.84) | 4.66 (4.43 to 4.96) | 4.62 (4.19 to 5.05) |

### Late frames, worse region, of 100: median (range)

| case | final-epoll | final-epoll-fe | blood-uring | blood-pool | blood-pool-fe |
|---|---|---|---|---|---|
| F1-256v-hetero | 5.66 (5.55 to 6.06) | 2.68 (2.57 to 2.90) | 5.68 (5.59 to 5.86) | 5.40 (5.28 to 5.56) | 5.33 (5.19 to 5.52) |
| F2-512v-2region-hetero | 5.76 (5.46 to 5.89) | 2.68 (2.57 to 2.88) | 5.72 (5.58 to 5.87) | 5.39 (5.15 to 5.60) | 5.39 (5.21 to 5.74) |
| F3a-1024v-hetero | 5.65 (5.53 to 5.78) | 2.67 (2.49 to 2.78) | 5.73 (5.51 to 5.88) | 5.24 (5.08 to 5.36) | 5.26 (4.98 to 5.41) |
| F3b-1536v-hetero | 2.52 (2.39 to 2.56) | 1.85 (1.74 to 1.91) | 2.57 (2.51 to 2.66) | 2.41 (2.34 to 2.46) | 2.39 (2.23 to 2.47) |
| F3c-2048v-hetero | 4.98 (4.82 to 5.09) | 3.80 (3.72 to 3.98) | 5.14 (4.99 to 12.68) | 4.69 (4.54 to 4.73) | 4.67 (4.45 to 4.76) |
| F3d-1280v-4gbps-cliff | 1.65 (1.57 to 1.66) | 0.90 (0.87 to 0.97) | 1.68 (1.58 to 1.81) | 1.56 (1.49 to 1.64) | 1.59 (1.51 to 1.61) |
| F4-512v-skew-15pct | 4.19 (4.10 to 4.33) | 1.49 (1.44 to 1.62) | 3.88 (3.44 to 3.97) | 3.60 (3.38 to 3.81) | 3.57 (3.35 to 3.73) |
| F6-16c-512v-lossy-m2m | 4.61 (4.40 to 5.00) | 2.84 (2.44 to 3.50) | 5.11 (4.59 to 5.46) | 5.08 (4.80 to 5.35) | 5.08 (4.45 to 5.63) |


## Fan-out server

320 runs, 8 rounds, 8 cases.

### Change in CPU over all cases

Each line: mean change over the cases, every case weighing the same, with its 95% interval. Negative = the first engine uses less CPU.

| comparison | CPU | cases (95% each) | pairs | typical spread of one pair |
|---|---|---|---|---|
| final-epoll-fe against final-epoll | -29.2% [-30.0, -28.5] | 8 lower, 0 higher, 0 not resolved | 64 | 4.2% |
| final-epoll-fe against blood-pool | -52.1% [-52.5, -51.7] | 8 lower, 0 higher, 0 not resolved | 64 | 3.4% |
| final-epoll-fe against blood-uring | -43.8% [-44.3, -43.4] | 8 lower, 0 higher, 0 not resolved | 64 | 3.3% |
| final-epoll against blood-pool | -32.4% [-33.1, -31.6] | 8 lower, 0 higher, 0 not resolved | 64 | 4.6% |
| final-epoll against blood-uring | -20.6% [-21.4, -19.8] | 8 lower, 0 higher, 0 not resolved | 64 | 4.1% |
| blood-pool-fe against blood-pool | -0.3% [-0.7, +0.1] not resolved | 1 lower, 0 higher, 7 not resolved | 64 | 1.8% |
| final-epoll-fe against blood-pool-fe | -52.0% [-52.4, -51.5] | 8 lower, 0 higher, 0 not resolved | 64 | 3.8% |

### CPU per case, ms: median (range) of the runs that count

| case | final-epoll-fe | final-epoll | blood-pool-fe | blood-pool | blood-uring |
|---|---|---|---|---|---|
| F2-512v-2region-hetero | 7,250 (6,570 to 7,402) | 10,595 (9,899 to 11,679) | 15,433 (14,640 to 16,450) | 15,737 (14,971 to 16,514) | 13,279 (12,399 to 14,095) |
| F3c-2048v-hetero | 17,085 (15,882 to 18,809) | 22,646 (20,581 to 24,354) | 31,728 (30,757 to 33,421) | 31,798 (30,468 to 33,920) | 28,675 (26,624 to 30,092) |
| F3d-1280v-4gbps-cliff | 12,993 (11,806 to 13,856) | 14,286 (13,117 to 15,489) | 22,370 (21,523 to 23,611) | 22,258 (21,382 to 23,809) | 19,220 (17,931 to 20,354) |
| F1-256v-hetero | 3,944 (3,630 to 4,061) | 5,551 (4,923 to 6,173) | 8,173 (7,673 to 8,675) | 8,312 (7,952 to 8,569) | 6,571 (6,153 to 7,176) |
| F3b-1536v-hetero | 13,449 (12,443 to 14,970) | 15,179 (13,569 to 17,457) | 23,044 (22,528 to 24,665) | 23,387 (22,160 to 24,421) | 20,206 (19,293 to 22,172) |
| F3a-1024v-hetero | 12,933 (11,301 to 13,218) | 18,070 (15,925 to 19,962) | 28,215 (27,535 to 30,645) | 28,632 (27,891 to 30,876) | 23,779 (22,749 to 25,679) |
| F4-512v-skew-15pct | 8,812 (8,587 to 9,580) | 19,211 (18,132 to 21,153) | 27,802 (26,750 to 29,962) | 27,556 (26,504 to 29,632) | 23,753 (22,776 to 26,665) |
| F6-16c-512v-lossy-m2m | 8,550 (8,060 to 8,892) | 11,922 (11,457 to 12,797) | 15,626 (14,834 to 16,595) | 15,533 (14,805 to 16,426) | 13,484 (12,651 to 14,791) |

### CPU change per case, with 95% intervals

| case | final-epoll-fe / final-epoll | final-epoll-fe / blood-pool | final-epoll-fe / blood-uring | final-epoll / blood-pool | final-epoll / blood-uring | blood-pool-fe / blood-pool | final-epoll-fe / blood-pool-fe |
|---|---|---|---|---|---|---|---|
| F2-512v-2region-hetero | -33.5% [-35.8, -31.1] | -55.1% [-56.0, -54.2] | -46.7% [-47.7, -45.8] | -32.5% [-34.6, -30.2] | -19.9% [-22.6, -17.1] | -1.5% [-2.9, -0.1] | -54.4% [-55.4, -53.4] |
| F3c-2048v-hetero | -23.7% [-25.7, -21.6] | -46.9% [-48.8, -45.0] | -40.1% [-42.3, -37.9] | -30.5% [-32.6, -28.3] | -21.6% [-24.0, -19.0] | -0.6% [-1.5, +0.3] not resolved | -46.6% [-48.4, -44.7] |
| F3d-1280v-4gbps-cliff | -9.7% [-11.5, -7.9] | -42.6% [-44.4, -40.8] | -33.0% [-34.3, -31.7] | -36.4% [-38.1, -34.7] | -25.8% [-27.3, -24.3] | +0.4% [-1.1, +2.0] not resolved | -42.8% [-45.2, -40.4] |
| F1-256v-hetero | -30.1% [-33.3, -26.7] | -53.5% [-54.7, -52.2] | -41.8% [-43.9, -39.6] | -33.4% [-36.9, -29.7] | -16.7% [-20.1, -13.2] | -0.7% [-2.4, +1.0] not resolved | -53.1% [-54.2, -52.0] |
| F3b-1536v-hetero | -12.7% [-16.4, -8.8] | -42.4% [-43.9, -40.8] | -33.9% [-35.1, -32.7] | -34.0% [-37.4, -30.5] | -24.3% [-28.0, -20.5] | -0.8% [-2.5, +1.0] not resolved | -42.0% [-43.6, -40.3] |
| F3a-1024v-hetero | -31.0% [-33.8, -28.1] | -57.1% [-58.6, -55.5] | -48.1% [-49.9, -46.3] | -37.8% [-39.9, -35.7] | -24.8% [-27.3, -22.2] | -1.0% [-2.3, +0.3] not resolved | -56.7% [-58.6, -54.7] |
| F4-512v-skew-15pct | -53.9% [-54.8, -52.9] | -67.9% [-68.6, -67.2] | -63.0% [-63.6, -62.3] | -30.4% [-32.0, -28.6] | -19.7% [-21.2, -18.2] | +1.0% [-0.3, +2.3] not resolved | -68.2% [-68.8, -67.6] |
| F6-16c-512v-lossy-m2m | -29.3% [-30.6, -28.1] | -45.5% [-46.2, -44.8] | -37.3% [-38.7, -35.9] | -22.9% [-24.2, -21.5] | -11.3% [-13.2, -9.3] | +0.8% [-0.7, +2.4] not resolved | -45.9% [-47.0, -44.9] |

### Collapsed and incomplete runs

Collapsed: steady viewers got under 98% of their frames (s1_loss5: 90%). p: Fisher's exact test against the first line on the same cases.

| engine | collapsed | p | incomplete | where (delivery to steady viewers) |
|---|---|---|---|---|
| final-epoll-fe | 0 of 64 |  | 0 |  |
| final-epoll | 0 of 64 | 1.00 | 0 |  |
| blood-pool-fe | 0 of 64 | 1.00 | 0 |  |
| blood-pool | 0 of 64 | 1.00 | 0 |  |
| blood-uring | 0 of 64 | 1.00 | 0 |  |

### Delivery delay, p50, ms: median (range)

| case | final-epoll-fe | final-epoll | blood-pool-fe | blood-pool | blood-uring |
|---|---|---|---|---|---|
| F2-512v-2region-hetero | 0.39 (0.33 to 0.49) | 0.43 (0.34 to 0.52) | 0.45 (0.41 to 0.50) | 0.43 (0.42 to 0.53) | 0.44 (0.36 to 0.49) |
| F3c-2048v-hetero | 0.98 (0.83 to 1.22) | 1.11 (0.95 to 1.33) | 0.83 (0.67 to 0.96) | 0.89 (0.67 to 1.06) | 1.06 (0.99 to 1.17) |
| F3d-1280v-4gbps-cliff | 0.91 (0.80 to 1.41) | 0.92 (0.83 to 1.06) | 0.98 (0.90 to 1.49) | 0.99 (0.89 to 1.34) | 1.00 (0.86 to 1.50) |
| F1-256v-hetero | 0.39 (0.34 to 0.57) | 0.41 (0.38 to 0.62) | 0.45 (0.43 to 0.62) | 0.49 (0.45 to 0.59) | 0.42 (0.36 to 0.60) |
| F3b-1536v-hetero | 0.76 (0.70 to 1.19) | 0.80 (0.74 to 1.15) | 0.92 (0.60 to 1.23) | 0.89 (0.60 to 1.19) | 0.83 (0.69 to 1.25) |
| F3a-1024v-hetero | 0.80 (0.74 to 1.05) | 0.88 (0.79 to 1.12) | 0.92 (0.81 to 1.01) | 0.91 (0.76 to 1.03) | 0.88 (0.79 to 1.16) |
| F4-512v-skew-15pct | 0.39 (0.38 to 0.42) | 1.70 (1.19 to 2.15) | 3.12 (2.86 to 3.57) | 3.24 (2.24 to 4.16) | 3.83 (3.41 to 5.85) |
| F6-16c-512v-lossy-m2m | 0.25 (0.24 to 0.28) | 0.31 (0.29 to 0.32) | 0.32 (0.30 to 0.36) | 0.32 (0.31 to 0.36) | 0.30 (0.28 to 0.35) |

### Delivery delay, p95, ms: median (range)

| case | final-epoll-fe | final-epoll | blood-pool-fe | blood-pool | blood-uring |
|---|---|---|---|---|---|
| F2-512v-2region-hetero | 0.92 (0.83 to 1.04) | 41.79 (41.65 to 41.93) | 41.28 (39.58 to 41.67) | 41.26 (39.19 to 41.68) | 41.81 (41.74 to 41.86) |
| F3c-2048v-hetero | 2.74 (2.61 to 3.04) | 11.06 (4.91 to 38.54) | 3.86 (3.34 to 8.87) | 3.92 (3.61 to 3.96) | 39.49 (8.73 to 46.59) |
| F3d-1280v-4gbps-cliff | 1.93 (1.81 to 5.17) | 2.27 (2.15 to 4.64) | 2.16 (1.90 to 2.74) | 2.20 (1.92 to 2.72) | 2.24 (2.00 to 2.90) |
| F1-256v-hetero | 0.90 (0.84 to 1.19) | 41.73 (41.71 to 41.88) | 40.99 (39.41 to 41.38) | 41.27 (40.80 to 41.51) | 41.73 (41.67 to 41.80) |
| F3b-1536v-hetero | 1.96 (1.78 to 5.19) | 2.35 (2.09 to 2.70) | 2.40 (1.98 to 2.73) | 2.23 (1.98 to 5.51) | 2.34 (2.14 to 2.84) |
| F3a-1024v-hetero | 1.88 (1.81 to 2.16) | 41.92 (41.81 to 42.06) | 40.54 (3.69 to 41.32) | 40.59 (38.83 to 41.40) | 42.00 (41.85 to 42.12) |
| F4-512v-skew-15pct | 1.75 (1.51 to 2.31) | 7.98 (7.64 to 10.11) | 10.99 (10.46 to 12.16) | 11.34 (9.72 to 12.98) | 12.96 (12.36 to 14.82) |
| F6-16c-512v-lossy-m2m | 14.20 (13.47 to 14.78) | 17.59 (17.13 to 20.65) | 21.13 (19.15 to 23.89) | 21.04 (20.09 to 21.70) | 21.14 (19.83 to 40.90) |

### Delivery delay, p99, ms: median (range)

| case | final-epoll-fe | final-epoll | blood-pool-fe | blood-pool | blood-uring |
|---|---|---|---|---|---|
| F2-512v-2region-hetero | 42.52 (42.41 to 42.66) | 53.39 (44.93 to 77.30) | 43.85 (42.77 to 78.21) | 44.18 (43.10 to 63.20) | 48.65 (44.99 to 76.85) |
| F3c-2048v-hetero | 80.40 (80.13 to 81.22) | 82.43 (81.28 to 82.78) | 81.54 (80.53 to 81.91) | 82.56 (81.29 to 83.39) | 82.70 (81.18 to 85.55) |
| F3d-1280v-4gbps-cliff | 3.07 (2.62 to 6.38) | 42.83 (42.75 to 42.87) | 42.62 (42.53 to 43.06) | 42.71 (42.44 to 42.91) | 42.97 (42.78 to 43.41) |
| F1-256v-hetero | 42.51 (42.33 to 42.71) | 48.14 (43.60 to 77.48) | 43.02 (42.61 to 63.39) | 43.20 (42.86 to 77.34) | 51.83 (43.91 to 77.08) |
| F3b-1536v-hetero | 42.74 (42.62 to 43.05) | 43.35 (43.10 to 43.58) | 43.12 (42.88 to 43.46) | 43.11 (42.94 to 43.74) | 43.47 (43.23 to 43.85) |
| F3a-1024v-hetero | 43.47 (43.25 to 43.56) | 64.61 (45.60 to 78.24) | 44.58 (44.17 to 47.68) | 45.02 (44.22 to 45.63) | 63.08 (44.69 to 78.98) |
| F4-512v-skew-15pct | 43.65 (43.19 to 63.22) | 68.69 (66.17 to 69.97) | 56.66 (44.97 to 60.02) | 55.89 (46.22 to 60.23) | 50.94 (45.96 to 58.16) |
| F6-16c-512v-lossy-m2m | 82.74 (60.77 to 92.44) | 83.70 (83.36 to 93.59) | 83.63 (60.40 to 93.78) | 83.61 (79.49 to 91.02) | 83.73 (78.86 to 92.04) |

### Delivery delay, last viewer p95, ms: median (range)

Time from the first viewer of a frame to the last one, 95th percentile of the frames; viewers that re-key left out.

| case | final-epoll-fe | final-epoll | blood-pool-fe | blood-pool | blood-uring |
|---|---|---|---|---|---|
| F2-512v-2region-hetero | 87.87 (81.79 to 88.48) | 88.92 (87.64 to 89.28) | 88.67 (88.13 to 89.19) | 88.72 (88.44 to 89.06) | 88.89 (88.11 to 89.54) |
| F3c-2048v-hetero | 93.64 (91.78 to 95.73) | 99.71 (96.82 to 102.21) | 96.45 (94.88 to 97.67) | 99.16 (98.21 to 112.70) | 101.43 (97.78 to 146.83) |
| F3d-1280v-4gbps-cliff | 87.10 (82.83 to 88.64) | 88.75 (86.77 to 89.09) | 88.69 (84.61 to 89.38) | 88.45 (85.10 to 89.54) | 88.98 (85.27 to 89.62) |
| F1-256v-hetero | 88.41 (82.29 to 89.29) | 89.24 (88.68 to 89.84) | 89.42 (87.61 to 90.49) | 89.49 (86.53 to 91.35) | 89.61 (87.82 to 90.19) |
| F3b-1536v-hetero | 89.61 (85.81 to 90.28) | 90.80 (87.58 to 92.09) | 90.39 (88.37 to 90.86) | 90.64 (89.74 to 91.03) | 90.74 (87.85 to 91.47) |
| F3a-1024v-hetero | 89.18 (85.15 to 89.51) | 91.14 (88.49 to 91.72) | 90.26 (88.90 to 91.55) | 90.51 (89.32 to 91.39) | 90.81 (89.06 to 91.79) |
| F4-512v-skew-15pct | 43.31 (42.99 to 43.48) | 50.81 (50.08 to 51.20) | 45.70 (45.06 to 46.15) | 45.69 (44.94 to 47.23) | 52.98 (51.20 to 54.90) |
| F6-16c-512v-lossy-m2m | 91.41 (87.18 to 99.81) | 95.14 (92.40 to 100.54) | 94.77 (87.36 to 100.68) | 94.53 (86.55 to 96.38) | 95.43 (88.91 to 99.89) |

### p99 delay over all cases

| comparison | p99 |
|---|---|
| final-epoll-fe against final-epoll | -38.4% [-41.5, -35.1] |
| final-epoll-fe against blood-pool | -31.3% [-34.4, -28.2] |
| final-epoll-fe against blood-uring | -36.2% [-39.3, -32.9] |
| final-epoll against blood-pool | +11.4% [+6.2, +16.8] |
| final-epoll against blood-uring | +3.5% [-2.0, +9.4] not resolved |
| blood-pool-fe against blood-pool | +0.8% [-2.2, +4.0] not resolved |
| final-epoll-fe against blood-pool-fe | -31.9% [-35.2, -28.5] |

### The server: system calls, memory and errors, median per run

| case | engine | system calls | voluntary switches | involuntary switches | peak MB | send errors | send queue full | busiest / idlest thread |
|---|---|---|---|---|---|---|---|---|
| F2-512v-2region-hetero | final-epoll-fe | 1,046,713 (1,038,296 to 1,056,522) | 346,006 (341,117 to 355,926) | 37 (26 to 48) | 28 (27 to 28) | 0 (0 to 0) | 0 (0 to 0) | 1.48 (1.44 to 1.51) |
| F2-512v-2region-hetero | final-epoll | 1,363,777 (1,347,746 to 1,380,612) | 323,644 (307,225 to 327,818) | 34 (25 to 51) | 28 (27 to 28) | 0 (0 to 0) | 0 (0 to 0) | 3.18 (3.03 to 3.29) |
| F2-512v-2region-hetero | blood-pool-fe | n/a | 70,424 (68,877 to 72,373) | 162 (154 to 243) | 209 (208 to 209) | n/a | n/a | 1.46 (1.44 to 1.48) |
| F2-512v-2region-hetero | blood-pool | n/a | 70,615 (69,242 to 72,382) | 172 (135 to 224) | 209 (208 to 211) | n/a | n/a | 1.44 (1.43 to 1.47) |
| F2-512v-2region-hetero | blood-uring | n/a | 311,894 (298,183 to 321,353) | 54 (49 to 67) | 148 (144 to 153) | n/a | n/a | 2.90 (2.80 to 2.97) |
| F3c-2048v-hetero | final-epoll-fe | 3,287,492 (3,222,650 to 3,361,634) | 648,855 (591,251 to 703,892) | 125 (89 to 161) | 83 (82 to 83) | 0 (0 to 0) | 0 (0 to 0) | 1.41 (1.36 to 1.46) |
| F3c-2048v-hetero | final-epoll | 3,653,726 (3,590,655 to 3,722,566) | 526,982 (471,393 to 582,177) | 330 (240 to 426) | 83 (82 to 83) | 0 (0 to 0) | 0 (0 to 0) | 2.22 (2.08 to 2.32) |
| F3c-2048v-hetero | blood-pool-fe | n/a | 49,570 (46,081 to 50,534) | 266 (221 to 348) | 668 (667 to 672) | n/a | n/a | 1.23 (1.22 to 1.25) |
| F3c-2048v-hetero | blood-pool | n/a | 49,784 (45,625 to 51,680) | 268 (199 to 418) | 668 (668 to 668) | n/a | n/a | 1.24 (1.22 to 1.25) |
| F3c-2048v-hetero | blood-uring | n/a | 419,169 (361,032 to 446,874) | 583 (464 to 728) | 489 (473 to 493) | n/a | n/a | 2.35 (2.30 to 2.51) |
| F3d-1280v-4gbps-cliff | final-epoll-fe | 2,188,742 (2,157,301 to 2,224,739) | 544,356 (519,655 to 581,650) | 61 (44 to 85) | 55 (55 to 56) | 0 (0 to 0) | 0 (0 to 0) | 1.29 (1.25 to 1.30) |
| F3d-1280v-4gbps-cliff | final-epoll | 2,462,232 (2,418,619 to 2,508,404) | 530,250 (503,537 to 562,321) | 76 (49 to 116) | 55 (55 to 56) | 0 (0 to 0) | 0 (0 to 0) | 1.78 (1.70 to 1.94) |
| F3d-1280v-4gbps-cliff | blood-pool-fe | n/a | 65,836 (63,925 to 68,009) | 184 (153 to 224) | 423 (423 to 424) | n/a | n/a | 1.34 (1.32 to 1.35) |
| F3d-1280v-4gbps-cliff | blood-pool | n/a | 66,541 (63,586 to 67,285) | 210 (157 to 231) | 424 (423 to 424) | n/a | n/a | 1.33 (1.33 to 1.34) |
| F3d-1280v-4gbps-cliff | blood-uring | n/a | 467,406 (437,685 to 493,486) | 186 (166 to 266) | 299 (287 to 308) | n/a | n/a | 1.99 (1.81 to 2.09) |
| F1-256v-hetero | final-epoll-fe | 579,878 (564,179 to 582,329) | 218,882 (212,805 to 221,854) | 19 (14 to 36) | 16 (16 to 17) | 0 (0 to 0) | 0 (0 to 0) | 1.51 (1.46 to 1.53) |
| F1-256v-hetero | final-epoll | 747,051 (742,104 to 753,839) | 214,146 (211,217 to 219,421) | 13 (9 to 20) | 16 (16 to 17) | 0 (0 to 0) | 0 (0 to 0) | 3.07 (2.84 to 3.17) |
| F1-256v-hetero | blood-pool-fe | n/a | 63,216 (62,063 to 65,208) | 139 (103 to 176) | 109 (109 to 109) | n/a | n/a | 1.72 (1.67 to 1.75) |
| F1-256v-hetero | blood-pool | n/a | 63,256 (62,408 to 64,847) | 129 (113 to 157) | 109 (109 to 110) | n/a | n/a | 1.72 (1.68 to 1.77) |
| F1-256v-hetero | blood-uring | n/a | 215,062 (211,589 to 217,785) | 18 (12 to 24) | 86 (85 to 91) | n/a | n/a | 2.75 (2.51 to 2.83) |
| F3b-1536v-hetero | final-epoll-fe | 2,590,932 (2,547,838 to 2,625,927) | 610,544 (580,432 to 648,139) | 63 (52 to 95) | 64 (64 to 65) | 0 (0 to 0) | 0 (0 to 0) | 1.33 (1.29 to 1.35) |
| F3b-1536v-hetero | final-epoll | 2,816,732 (2,754,417 to 2,879,403) | 575,162 (535,959 to 632,005) | 94 (47 to 142) | 64 (64 to 65) | 0 (0 to 0) | 0 (0 to 0) | 1.73 (1.56 to 1.81) |
| F3b-1536v-hetero | blood-pool-fe | n/a | 63,154 (60,767 to 64,829) | 200 (167 to 239) | 508 (507 to 510) | n/a | n/a | 1.33 (1.32 to 1.34) |
| F3b-1536v-hetero | blood-pool | n/a | 62,976 (59,646 to 64,261) | 207 (166 to 249) | 507 (505 to 510) | n/a | n/a | 1.33 (1.32 to 1.34) |
| F3b-1536v-hetero | blood-uring | n/a | 516,710 (477,605 to 541,884) | 221 (190 to 305) | 402 (391 to 413) | n/a | n/a | 1.94 (1.91 to 2.04) |
| F3a-1024v-hetero | final-epoll-fe | 1,867,053 (1,857,159 to 1,904,016) | 484,804 (477,389 to 522,279) | 44 (40 to 74) | 46 (46 to 47) | 0 (0 to 0) | 0 (0 to 0) | 1.49 (1.44 to 1.50) |
| F3a-1024v-hetero | final-epoll | 2,485,208 (2,439,190 to 2,516,614) | 424,994 (391,830 to 457,530) | 171 (96 to 225) | 46 (46 to 47) | 0 (0 to 0) | 0 (0 to 0) | 3.11 (2.84 to 3.31) |
| F3a-1024v-hetero | blood-pool-fe | n/a | 60,352 (55,574 to 61,156) | 236 (205 to 284) | 342 (342 to 345) | n/a | n/a | 1.24 (1.23 to 1.25) |
| F3a-1024v-hetero | blood-pool | n/a | 58,804 (56,415 to 62,990) | 226 (198 to 309) | 342 (340 to 345) | n/a | n/a | 1.23 (1.22 to 1.24) |
| F3a-1024v-hetero | blood-uring | n/a | 367,259 (335,676 to 380,989) | 246 (195 to 334) | 257 (250 to 262) | n/a | n/a | 3.23 (3.11 to 3.34) |
| F4-512v-skew-15pct | final-epoll-fe | 1,051,496 (1,044,327 to 1,054,497) | 334,924 (330,885 to 338,646) | 61 (47 to 77) | 29 (28 to 29) | 0 (0 to 0) | 0 (0 to 0) | 1.06 (1.03 to 1.08) |
| F4-512v-skew-15pct | final-epoll | 1,763,556 (1,746,314 to 1,781,190) | 261,046 (242,647 to 271,148) | 1,102 (914 to 1,261) | 28 (28 to 29) | 0 (0 to 0) | 0 (0 to 0) | 1.04 (1.02 to 1.07) |
| F4-512v-skew-15pct | blood-pool-fe | n/a | 53,934 (49,058 to 54,818) | 867 (816 to 1,001) | 226 (224 to 227) | n/a | n/a | 1.18 (1.17 to 1.21) |
| F4-512v-skew-15pct | blood-pool | n/a | 52,918 (50,375 to 56,691) | 906 (838 to 945) | 226 (225 to 228) | n/a | n/a | 1.19 (1.17 to 1.22) |
| F4-512v-skew-15pct | blood-uring | n/a | 236,432 (209,452 to 243,425) | 1,439 (1,118 to 1,823) | 180 (174 to 181) | n/a | n/a | 1.06 (1.04 to 1.08) |
| F6-16c-512v-lossy-m2m | final-epoll-fe | 1,106,004 (1,089,446 to 1,116,038) | 378,249 (366,204 to 385,933) | 94 (59 to 101) | 32 (31 to 32) | 0 (0 to 0) | 0 (0 to 0) | 1.39 (1.38 to 1.42) |
| F6-16c-512v-lossy-m2m | final-epoll | 1,368,488 (1,348,121 to 1,384,638) | 348,478 (334,056 to 355,535) | 73 (58 to 96) | 32 (32 to 33) | 0 (0 to 0) | 0 (0 to 0) | 2.43 (2.33 to 2.50) |
| F6-16c-512v-lossy-m2m | blood-pool-fe | n/a | 94,137 (92,874 to 97,730) | 142 (117 to 170) | 216 (215 to 217) | n/a | n/a | 1.62 (1.60 to 1.66) |
| F6-16c-512v-lossy-m2m | blood-pool | n/a | 92,938 (90,485 to 96,644) | 142 (110 to 164) | 216 (216 to 217) | n/a | n/a | 1.63 (1.61 to 1.64) |
| F6-16c-512v-lossy-m2m | blood-uring | n/a | 342,166 (322,876 to 351,273) | 148 (144 to 163) | 164 (156 to 166) | n/a | n/a | 2.02 (1.93 to 2.22) |


## Does the order of the functions change the answer?

Two blocks of three ran the programs in the order the build gave them, the third with their functions shuffled, every engine of a block the same way. The tables of the cases, above, take both together. `As built` is what the summary quotes: it holds for these builds, whose functions have one order each; another build of the same source has another. `Shuffled minus built`: inside each case, then over the cases. One in twenty is resolved by chance, and one that is not may still be there: its interval says how large.

| comparison | as built | shuffled | shuffled minus built |
|---|---|---|---|
| fanout: final-epoll-fe against final-epoll | -29.0% [-29.9, -28.1], 42 pairs | -29.5% [-30.8, -28.3], 22 pairs | -0.8% [-3.4, +1.9] not resolved |
| fanout: final-epoll-fe against blood-pool | -52.1% [-52.7, -51.6], 42 pairs | -52.2% [-52.8, -51.5], 22 pairs | -0.0% [-1.9, +1.9] not resolved |
| fanout: final-epoll-fe against blood-uring | -44.0% [-44.5, -43.4], 42 pairs | -43.4% [-44.3, -42.6], 22 pairs | +1.0% [-0.9, +2.9] not resolved |
| fanout: final-epoll against blood-pool | -32.6% [-33.5, -31.7], 42 pairs | -32.1% [-33.4, -30.7], 22 pairs | +0.8% [-2.7, +4.3] not resolved |
| fanout: final-epoll against blood-uring | -21.1% [-22.1, -20.1], 42 pairs | -19.7% [-21.1, -18.3], 22 pairs | +1.8% [-1.0, +4.6] not resolved |
| fanout: blood-pool-fe against blood-pool | -0.2% [-0.8, +0.3] not resolved, 42 pairs | -0.7% [-1.5, +0.1] not resolved, 22 pairs | -0.5% [-2.3, +1.3] not resolved |
| fanout: final-epoll-fe against blood-pool-fe | -52.0% [-52.6, -51.5], 42 pairs | -51.8% [-52.6, -51.0], 22 pairs | +0.5% [-1.8, +2.8] not resolved |

No comparison is shown to depend on it.


## Do the labs agree?

2 labs, each with machines and boots of its own; the sections above take their rounds together. Here every comparison over all cases, as built, lab by lab, and the difference of the last lab from the first. The interval of the pooled figure assumes that the labs are alike: it takes the rounds of all of them as equally good draws. Where a difference is resolved they are not, and the pooled interval is too narrow; one in twenty is by chance. `Not resolved` is weak evidence that they are alike: two labs of 3 rounds that differ by 1% (standard deviation) are told apart in about 26 of 100 cases, and the pooled interval then holds the truth in only 70. If the labs' own figures lie further apart than the pooled interval is wide, quote them and not the pooled one.

| comparison | lab 1 | lab 2 | lab 2 against lab 1 |
|---|---|---|---|
| fanout: final-epoll-fe against final-epoll | -28.8% [-30.5, -27.2] | -29.3% [-30.6, -27.9] | -0.6% [-3.6, +2.5] not resolved |
| fanout: final-epoll-fe against blood-pool | -52.4% [-53.4, -51.3] | -52.1% [-52.7, -51.5] | +0.6% [-1.9, +3.2] not resolved |
| fanout: final-epoll-fe against blood-uring | -44.1% [-45.2, -43.1] | -44.0% [-44.8, -43.2] | +0.2% [-2.1, +2.6] not resolved |
| fanout: final-epoll against blood-pool | -33.1% [-34.7, -31.4] | -32.2% [-33.7, -30.8] | +1.2% [-2.1, +4.6] not resolved |
| fanout: final-epoll against blood-uring | -21.5% [-23.4, -19.6] | -20.9% [-22.1, -19.5] | +0.8% [-2.1, +3.8] not resolved |
| fanout: blood-pool-fe against blood-pool | -0.4% [-1.1, +0.4] not resolved | -0.1% [-1.0, +0.9] not resolved | +0.3% [-0.9, +1.5] not resolved |
| fanout: final-epoll-fe against blood-pool-fe | -52.2% [-53.3, -51.1] | -52.0% [-52.7, -51.3] | +0.3% [-2.3, +3.1] not resolved |

Labs: 1 = the first lab; 2 = the second lab.


## Loss, as counted

Datagrams are lost one by one as they arrive, before the receiving kernel can join them into trains (node/loss.py), so the same for every engine. A run whose rate chance does not explain (5 standard deviations) does not count.

| case | at | from | asked for | datagrams | lost | lowest to highest engine |
|---|---|---|---|---|---|---|
| F1-256v-hetero | new-aud | fra-srv (lab 1), ports 0x5080/0xffc0 | 5%, correlation 25% | 4,941,704 | 4.97% | 4.95 to 5.00% |
| F1-256v-hetero | new-aud | fra-srv (lab 1), ports 0x50c0/0xffc0 | 10%, correlation 25% | 5,441,810 | 10.00% | 9.93 to 10.04% |
| F1-256v-hetero | new-aud | fra-srv (lab 2), ports 0x5080/0xffc0 | 5%, correlation 25% | 4,959,760 | 5.02% | 5.01 to 5.03% |
| F1-256v-hetero | new-aud | fra-srv (lab 2), ports 0x50c0/0xffc0 | 10%, correlation 25% | 5,448,156 | 10.00% | 9.96 to 10.01% |
| F2-512v-2region-hetero | lon-tx | fra-srv (lab 1), ports 0x5080/0xffc0 | 5%, correlation 25% | 4,966,717 | 5.02% | 4.94 to 5.06% |
| F2-512v-2region-hetero | lon-tx | fra-srv (lab 1), ports 0x50c0/0xffc0 | 10%, correlation 25% | 5,447,862 | 9.99% | 9.94 to 10.04% |
| F2-512v-2region-hetero | lon-tx | fra-srv (lab 2), ports 0x5080/0xffc0 | 5%, correlation 25% | 4,965,772 | 4.99% | 4.96 to 5.04% |
| F2-512v-2region-hetero | lon-tx | fra-srv (lab 2), ports 0x50c0/0xffc0 | 10%, correlation 25% | 5,450,600 | 9.99% | 9.97 to 10.00% |
| F2-512v-2region-hetero | new-aud | fra-srv (lab 1), ports 0x5080/0xffc0 | 5%, correlation 25% | 4,949,776 | 5.01% | 4.99 to 5.02% |
| F2-512v-2region-hetero | new-aud | fra-srv (lab 1), ports 0x50c0/0xffc0 | 10%, correlation 25% | 5,455,507 | 10.02% | 9.97 to 10.05% |
| F2-512v-2region-hetero | new-aud | fra-srv (lab 2), ports 0x5080/0xffc0 | 5%, correlation 25% | 4,953,909 | 5.00% | 4.98 to 5.03% |
| F2-512v-2region-hetero | new-aud | fra-srv (lab 2), ports 0x50c0/0xffc0 | 10%, correlation 25% | 5,447,174 | 10.00% | 9.95 to 10.05% |
| F3a-1024v-hetero | lon-tx | fra-srv (lab 1), ports 0x5100/0xff80 | 5%, correlation 25% | 9,909,344 | 5.02% | 4.97 to 5.06% |
| F3a-1024v-hetero | lon-tx | fra-srv (lab 1), ports 0x5180/0xff80 | 10%, correlation 25% | 10,886,629 | 9.99% | 9.97 to 10.03% |
| F3a-1024v-hetero | lon-tx | fra-srv (lab 2), ports 0x5100/0xff80 | 5%, correlation 25% | 9,915,413 | 5.00% | 4.99 to 5.02% |
| F3a-1024v-hetero | lon-tx | fra-srv (lab 2), ports 0x5180/0xff80 | 10%, correlation 25% | 10,889,492 | 10.00% | 9.97 to 10.04% |
| F3a-1024v-hetero | new-aud | fra-srv (lab 1), ports 0x5100/0xff80 | 5%, correlation 25% | 9,885,737 | 4.99% | 4.96 to 5.03% |
| F3a-1024v-hetero | new-aud | fra-srv (lab 1), ports 0x5180/0xff80 | 10%, correlation 25% | 10,856,629 | 10.00% | 9.98 to 10.02% |
| F3a-1024v-hetero | new-aud | fra-srv (lab 2), ports 0x5100/0xff80 | 5%, correlation 25% | 9,892,077 | 5.00% | 4.99 to 5.02% |
| F3a-1024v-hetero | new-aud | fra-srv (lab 2), ports 0x5180/0xff80 | 10%, correlation 25% | 10,866,836 | 10.00% | 9.97 to 10.01% |
| F3b-1536v-hetero | lon-tx | fra-srv (lab 1), ports 0x5200/0xff00 | 5%, correlation 25% | 12,625,760 | 5.01% | 4.98 to 5.04% |
| F3b-1536v-hetero | lon-tx | fra-srv (lab 2), ports 0x5200/0xff00 | 5%, correlation 25% | 12,621,319 | 5.00% | 4.98 to 5.02% |
| F3b-1536v-hetero | new-aud | fra-srv (lab 1), ports 0x5200/0xff00 | 5%, correlation 25% | 12,593,520 | 5.00% | 4.96 to 5.01% |
| F3b-1536v-hetero | new-aud | fra-srv (lab 2), ports 0x5200/0xff00 | 5%, correlation 25% | 12,635,721 | 5.01% | 5.00 to 5.02% |
| F3c-2048v-hetero | lon-tx | fra-srv (lab 1), ports 0x5200/0xff00 | 5%, correlation 25% | 10,263,915 | 5.01% | 4.98 to 5.04% |
| F3c-2048v-hetero | lon-tx | fra-srv (lab 1), ports 0x5300/0xff00 | 10%, correlation 25% | 11,218,738 | 10.00% | 9.97 to 10.04% |
| F3c-2048v-hetero | lon-tx | fra-srv (lab 2), ports 0x5200/0xff00 | 5%, correlation 25% | 10,267,091 | 4.99% | 4.97 to 5.01% |
| F3c-2048v-hetero | lon-tx | fra-srv (lab 2), ports 0x5300/0xff00 | 10%, correlation 25% | 11,243,772 | 10.00% | 9.97 to 10.05% |
| F3c-2048v-hetero | new-aud | fra-srv (lab 1), ports 0x5200/0xff00 | 5%, correlation 25% | 10,256,628 | 4.99% | 4.98 to 5.02% |
| F3c-2048v-hetero | new-aud | fra-srv (lab 1), ports 0x5300/0xff00 | 10%, correlation 25% | 11,221,784 | 10.00% | 9.96 to 10.03% |
| F3c-2048v-hetero | new-aud | fra-srv (lab 2), ports 0x5200/0xff00 | 5%, correlation 25% | 10,254,372 | 5.00% | 4.96 to 5.02% |
| F3c-2048v-hetero | new-aud | fra-srv (lab 2), ports 0x5300/0xff00 | 10%, correlation 25% | 11,230,951 | 10.00% | 9.96 to 10.04% |
| F3d-1280v-4gbps-cliff | lon-tx | fra-srv (lab 1), ports 0x5200/0xff80 | 5%, correlation 25% | 9,918,396 | 5.00% | 4.99 to 5.03% |
| F3d-1280v-4gbps-cliff | lon-tx | fra-srv (lab 2), ports 0x5200/0xff80 | 5%, correlation 25% | 9,896,682 | 5.00% | 4.96 to 5.03% |
| F3d-1280v-4gbps-cliff | new-aud | fra-srv (lab 1), ports 0x5200/0xff80 | 5%, correlation 25% | 9,894,911 | 5.01% | 4.99 to 5.02% |
| F3d-1280v-4gbps-cliff | new-aud | fra-srv (lab 2), ports 0x5200/0xff80 | 5%, correlation 25% | 9,903,007 | 5.00% | 4.97 to 5.02% |
| F4-512v-skew-15pct | new-aud | fra-srv (lab 1), ports 0x5000/0xff80 | 15%, correlation 25% | 34,661,183 | 15.00% | 14.98 to 15.02% |
| F4-512v-skew-15pct | new-aud | fra-srv (lab 2), ports 0x5000/0xff80 | 15%, correlation 25% | 34,687,813 | 15.00% | 14.99 to 15.00% |
| F6-16c-512v-lossy-m2m | fra-srv | lon-tx (lab 2) | 3%, correlation 25% | 5,200,066 | 3.00% | 2.97 to 3.01% |
| F6-16c-512v-lossy-m2m | fra-srv | lon-tx (lab 1) | 3%, correlation 25% | 5,198,473 | 3.01% | 2.99 to 3.04% |
| F6-16c-512v-lossy-m2m | lon-tx | fra-srv (lab 1), ports 0x5080/0xff80 | 5%, correlation 25% | 10,133,805 | 5.01% | 4.98 to 5.03% |
| F6-16c-512v-lossy-m2m | lon-tx | fra-srv (lab 2), ports 0x5080/0xff80 | 5%, correlation 25% | 10,144,732 | 4.99% | 4.97 to 5.02% |
| F6-16c-512v-lossy-m2m | new-aud | fra-srv (lab 1), ports 0x5080/0xff80 | 5%, correlation 25% | 10,126,498 | 4.99% | 4.96 to 5.03% |
| F6-16c-512v-lossy-m2m | new-aud | fra-srv (lab 2), ports 0x5080/0xff80 | 5%, correlation 25% | 10,145,339 | 5.00% | 4.97 to 5.04% |


## Were the machines quiet?

| node | runs | CPU stolen by the host, s | share of the busy time | UDP datagrams dropped for a full buffer | runs that found a leftover process |
|---|---|---|---|---|---|
| fra-srv | 320 | 0.3 | 0.00% | 0 | 0 |
| lon-tx | 320 | 0.2 | 0.01% | 0 | 0 |
| new-aud | 320 | 0.8 | 0.03% | 1967 | 0 |

320 runs, 0 without a result (each was tried once more).

Seeds: 119654458, 1988272317. Contributors and viewers of the fan-out cases: final/fanout_bench.

Of the 64 blocks 42 ran the programs as they were built, the others 12 different shuffled layouts, every engine of a block the same one, every run from a new copy of the file.

CPU of a round against the mean of all rounds, every engine together: round 1 +0.5%, round 2 -3.4%, round 3 -4.3%, round 4 -3.8%, round 1 of lab 2 +4.7%, round 2 of lab 2 +1.1%, round 3 of lab 2 +2.4%, round 4 of lab 2 +3.3%.


# Lab 1 alone: machines

### Machines and builds

| node | CPU | CPUs | memory MB | relevant instructions |
|---|---|---|---|---|
| lon-tx | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |
| fra-srv | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |
| new-aud | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |

Path RTTs: lon-tx -> new-aud: rtt min/avg/max/mdev = 65.781/65.838/65.914/0.046 ms; fra-srv -> lon-tx: rtt min/avg/max/mdev = 12.492/12.569/12.608/0.042 ms; fra-srv -> new-aud: rtt min/avg/max/mdev = 76.979/77.024/77.105/0.044 ms

Self-test: all ok

Independent builds: nodes with the same CPU model built identical binaries

* fra-srv: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16
* lon-tx: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16
* new-aud: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16


# Lab 2 alone: machines

### Machines and builds

| node | CPU | CPUs | memory MB | relevant instructions |
|---|---|---|---|---|
| lon-tx | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |
| new-aud | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |
| fra-srv | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |

Path RTTs: lon-tx -> new-aud: rtt min/avg/max/mdev = 66.322/66.368/66.459/0.047 ms; fra-srv -> lon-tx: rtt min/avg/max/mdev = 12.683/12.714/12.744/0.024 ms; fra-srv -> new-aud: rtt min/avg/max/mdev = 76.872/76.909/76.942/0.024 ms

Self-test: all ok

Independent builds: nodes with the same CPU model built identical binaries

* fra-srv: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16
* lon-tx: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16
* new-aud: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16
