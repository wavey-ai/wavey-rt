# Lab run 2

CPU = rusage of the processes under test. Intervals are 95%, from runs paired inside a block; `not resolved` = no difference shown. For a single, noisy case they are nearer to 90%. Method: head of driver/analyze.py.


## In short

WAN, CPU of both ends, mean change over the cases, 3 rounds:

`As built` is the figure to quote: from the blocks that ran the programs with their functions in the order the build gave them. It holds for these builds; another build of the same source may differ by about 1% an engine, which is not in the interval.

* final-epoll against orig: as built -16.1% [-18.9, -13.1]; shuffled blocks included -16.5% [-18.9, -14.1], 12 cases
* final-uring against orig: as built -14.4% [-17.6, -11.1]; shuffled blocks included -15.5% [-18.1, -12.9], 12 cases
* final-epoll against blood: as built -15.1% [-19.1, -10.8]; shuffled blocks included -15.3% [-18.6, -11.8], 12 cases
* final-uring against blood: as built -13.4% [-16.2, -10.4]; shuffled blocks included -14.3% [-16.6, -12.0], 12 cases
* final-uring against final-epoll: as built +2.0% [-1.1, +5.2] not resolved; shuffled blocks included +1.2% [-1.4, +3.7] not resolved, 12 cases
* orig against blood: as built +1.2% [-3.1, +5.6] not resolved; shuffled blocks included +1.5% [-2.0, +5.1] not resolved, 12 cases
* collapsed runs: none

**Is our own loop at least 7% cheaper in CPU than the same server waiting on tokio?** **No.** server-mio on its own epoll loop used 4.1% more CPU (95% interval: 2.0% more to 6.3% more) than the same server waiting on tokio, over 9 fan-out cases and 3 rounds, at equal delivery (100.00% against 100.00% of the frames). That is the whole server. The shards alone, whose wait is the only difference, used 4.3% more CPU (95% interval: 2.1% more to 6.6% more). These figures are of the programs as they were built. In the blocks with their functions shuffled server-mio used 1.4% more CPU (95% interval: 1.6% less to 4.4% more).

Fan-out, CPU of the server, mean change over the cases, 3 rounds:

`As built` is the figure to quote: from the blocks that ran the programs with their functions in the order the build gave them. It holds for these builds; another build of the same source may differ by about 1% an engine, which is not in the interval.

* final-epoll against orig: as built -34.2% [-35.4, -32.9]; shuffled blocks included -34.4% [-35.4, -33.4], 9 cases
* final-uring against orig: as built -11.5% [-12.8, -10.3]; shuffled blocks included -11.7% [-12.7, -10.6], 9 cases
* final-uring-b256 against orig: as built -41.8% [-42.9, -40.7]; shuffled blocks included -41.6% [-42.5, -40.7], 9 cases
* final-epoll against blood-uring: as built -16.4% [-17.6, -15.1]; shuffled blocks included -17.0% [-18.0, -16.0], 9 cases
* final-uring against blood-uring: as built +12.3% [+10.5, +14.2]; shuffled blocks included +11.8% [+10.3, +13.3], 9 cases
* final-uring-b256 against blood-uring: as built -26.1% [-27.1, -25.1]; shuffled blocks included -26.1% [-26.9, -25.3], 9 cases
* final-epoll against blood-pool: as built -28.4% [-29.0, -27.8]; shuffled blocks included -28.7% [-29.2, -28.2], 9 cases
* final-uring against blood-pool: as built -3.8% [-5.1, -2.5]; shuffled blocks included -3.9% [-5.0, -2.8], 9 cases
* final-uring against final-epoll: as built +34.4% [+32.4, +36.4]; shuffled blocks included +34.7% [+33.1, +36.4], 9 cases
* final-uring-b256 against final-epoll: as built -11.6% [-12.8, -10.3]; shuffled blocks included -10.9% [-12.0, -9.9], 9 cases
* final-uring-b256 against final-uring: as built -34.2% [-35.0, -33.3]; shuffled blocks included -33.9% [-34.6, -33.2], 9 cases
* final-epoll against final-tokio-local: as built +4.1% [+2.0, +6.3]; shuffled blocks included +3.2% [+1.4, +5.0], 9 cases
* final-uring against final-tokio-local: as built +39.9% [+37.2, +42.7]; shuffled blocks included +39.0% [+36.8, +41.3], 9 cases
* collapsed runs: none

Commits: orig ce92d123b23d, final c2f7d1085bac, Blood's std 559b4d3ce32a.


## Machines and builds

| node | CPU | CPUs | memory MB | relevant instructions |
|---|---|---|---|---|
| lon-tx | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |
| new-aud | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |
| fra-srv | AMD EPYC 9845 160-Core Processor | 8 | 15981 | ssse3 avx2 aes pclmulqdq vaes vpclmulqdq gfni avx512f avx512bw avx512vbmi sha_ni |

Path RTTs: lon-tx -> new-aud: rtt min/avg/max/mdev = 66.502/66.519/66.552/0.017 ms; fra-srv -> lon-tx: rtt min/avg/max/mdev = 12.250/12.329/12.375/0.043 ms; fra-srv -> new-aud: rtt min/avg/max/mdev = 77.479/77.521/77.554/0.024 ms

Self-test: all ok

Independent builds: nodes with the same CPU model built identical binaries

* fra-srv: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16
* lon-tx: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16
* new-aud: ENGINE-TURN-NIC ok; NATIVE-OBJECTS orig: 0af7afa8371890fd-blake3_avx2_x86-64_unix.o libblake3_avx512_assembly.a 0af7afa8371890fd-blake3_sse41_x86-64_unix.o 0af7afa8371890fd-blake3_avx512_x86-64_unix.o 0af7afa8371890fd-blake3_sse2_x86-64_unix; NATIVE-OBJECTS final: ; BLOOD built (attempt 1); LAYOUTS blood/blood_bin: 16; LAYOUTS final/engine_io_probe: 16; LAYOUTS final/engine_turn_nic: 16; LAYOUTS final/fanout-tokio: 16; LAYOUTS final/fanout_bench: 16; LAYOUTS final/netsim_bench: 16; LAYOUTS final/wan_bench: 16; LAYOUTS orig/fanout_bench: 16; LAYOUTS orig/netsim_bench: 16; LAYOUTS orig/wan_bench: 16

## WAN workloads

144 runs, 3 rounds, 12 cases.

### Change in CPU over all cases

Each line: mean change over the cases, every case weighing the same, with its 95% interval. Negative = the first engine uses less CPU.

| comparison | CPU | cases (95% each) | pairs | typical spread of one pair |
|---|---|---|---|---|
| final-epoll against orig | -16.5% [-18.9, -14.1] | 7 lower, 0 higher, 5 not resolved | 36 | 8.0% |
| final-uring against orig | -15.5% [-18.1, -12.9] | 7 lower, 0 higher, 5 not resolved | 36 | 7.7% |
| final-epoll against blood | -15.3% [-18.6, -11.8] | 8 lower, 0 higher, 4 not resolved | 36 | 9.5% |
| final-uring against blood | -14.3% [-16.6, -12.0] | 8 lower, 0 higher, 4 not resolved | 36 | 6.4% |
| final-uring against final-epoll | +1.2% [-1.4, +3.7] not resolved | 1 lower, 4 higher, 7 not resolved | 36 | 6.8% |
| orig against blood | +1.5% [-2.0, +5.1] not resolved | 0 lower, 2 higher, 10 not resolved | 36 | 9.0% |

### CPU per case, ms: median (range) of the runs that count

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s1_loss5 | 963 (836 to 976) | 962 (832 to 1,073) | 1,038 (968 to 1,081) | 1,056 (893 to 1,066) |
| s8_128aud | 1,831 (1,744 to 1,912) | 1,697 (1,643 to 1,755) | 2,523 (2,492 to 2,550) | 2,143 (2,096 to 2,298) |
| s1_clean | 1,204 (1,125 to 1,294) | 1,224 (1,128 to 1,264) | 1,247 (1,119 to 1,304) | 1,110 (883 to 1,339) |
| s4_relay | 1,750 (1,736 to 1,897) | 1,812 (1,721 to 1,962) | 1,995 (1,890 to 2,113) | 2,044 (2,019 to 2,060) |
| s2_usuk5 | 947 (926 to 1,029) | 937 (932 to 984) | 950 (946 to 1,071) | 1,043 (952 to 1,080) |
| s6_gso160 | 234 (230 to 250) | 279 (278 to 288) | 362 (361 to 374) | 362 (361 to 374) |
| s6_gso320 | 338 (338 to 339) | 375 (368 to 381) | 494 (492 to 498) | 521 (499 to 523) |
| s8_32dc | 2,421 (2,275 to 2,446) | 2,296 (2,293 to 2,347) | 2,731 (2,715 to 2,780) | 2,764 (2,742 to 2,798) |
| s6_usuk5g | 376 (324 to 429) | 246 (241 to 247) | 387 (374 to 396) | 317 (309 to 318) |
| s7_16cg | 954 (903 to 963) | 1,061 (1,049 to 1,065) | 1,225 (1,190 to 1,255) | 1,280 (1,252 to 1,308) |
| s8_64aud | 2,933 (2,854 to 2,969) | 3,036 (3,019 to 3,054) | 3,523 (3,489 to 3,559) | 3,457 (3,453 to 3,474) |
| s7_16cn | 1,541 (1,386 to 1,578) | 1,874 (1,601 to 2,064) | 1,751 (1,650 to 1,875) | 2,131 (1,878 to 2,304) |

### CPU change per case, with 95% intervals

| case | final-epoll / orig | final-uring / orig | final-epoll / blood | final-uring / blood | final-uring / final-epoll | orig / blood |
|---|---|---|---|---|---|---|
| s1_loss5 | -10.2% [-18.6, -1.0] | -7.5% [-19.1, +5.8] not resolved | -7.9% [-16.6, +1.7] not resolved | -5.1% [-14.4, +5.2] not resolved | +3.1% [-7.7, +15.1] not resolved | +2.6% [-8.9, +15.5] not resolved |
| s8_128aud | -27.5% [-34.2, -20.2] | -32.7% [-38.4, -26.4] | -16.1% [-24.9, -6.2] | -22.0% [-30.6, -12.4] | -7.1% [-15.3, +1.9] not resolved | +15.8% [+3.7, +29.3] |
| s1_clean | -1.3% [-22.0, +25.1] not resolved | -1.4% [-18.9, +19.8] not resolved | +10.1% [-24.9, +61.5] not resolved | +10.0% [-15.6, +43.2] not resolved | -0.1% [-12.8, +14.3] not resolved | +11.5% [-19.1, +53.7] not resolved |
| s4_relay | -10.2% [-24.3, +6.4] not resolved | -8.4% [-18.2, +2.5] not resolved | -12.2% [-21.7, -1.5] | -10.4% [-20.0, +0.4] not resolved | +2.0% [-11.7, +17.8] not resolved | -2.1% [-13.9, +11.3] not resolved |
| s2_usuk5 | -2.1% [-10.3, +6.7] not resolved | -3.7% [-12.9, +6.4] not resolved | -5.6% [-19.4, +10.6] not resolved | -7.1% [-17.1, +4.1] not resolved | -1.6% [-9.4, +6.8] not resolved | -3.5% [-17.2, +12.4] not resolved |
| s6_gso160 | -34.9% [-42.4, -26.5] | -22.9% [-29.7, -15.6] | -35.0% [-41.4, -27.9] | -23.0% [-29.1, -16.4] | +18.5% [+6.3, +32.0] | -0.1% [-10.1, +11.0] not resolved |
| s6_gso320 | -31.7% [-37.0, -25.9] | -24.2% [-30.2, -17.8] | -34.2% [-40.7, -27.0] | -27.1% [-31.9, -21.9] | +10.8% [+3.0, +19.3] | -3.7% [-12.8, +6.3] not resolved |
| s8_32dc | -13.2% [-20.9, -4.7] | -15.7% [-22.5, -8.2] | -14.0% [-23.1, -3.8] | -16.5% [-22.4, -10.0] | -2.8% [-11.1, +6.2] not resolved | -0.9% [-9.6, +8.6] not resolved |
| s6_usuk5g | -2.9% [-19.4, +16.9] not resolved | -36.6% [-42.6, -29.9] | +19.0% [-7.3, +52.7] not resolved | -22.3% [-27.2, -16.9] | -34.7% [-48.5, -17.1] | +22.6% [+9.7, +37.0] |
| s7_16cg | -23.1% [-29.5, -16.2] | -13.4% [-21.1, -5.1] | -26.5% [-33.5, -18.8] | -17.3% [-23.1, -11.0] | +12.6% [+3.0, +23.1] | -4.4% [-13.3, +5.4] not resolved |
| s8_64aud | -17.2% [-24.4, -9.2] | -13.8% [-20.4, -6.7] | -15.7% [-23.8, -6.8] | -12.3% [-18.0, -6.2] | +4.0% [-4.0, +12.7] not resolved | +1.8% [-7.2, +11.7] not resolved |
| s7_16cn | -14.6% [-31.0, +5.7] not resolved | +4.6% [-22.5, +41.0] not resolved | -28.5% [-36.1, -20.0] | -12.4% [-18.8, -5.5] | +22.5% [+8.9, +37.7] | -16.2% [-35.8, +9.3] not resolved |

### Collapsed and incomplete runs

Collapsed: steady viewers got under 98% of their frames (s1_loss5: 90%). p: Fisher's exact test against orig on the same cases.

| engine | collapsed | p | incomplete | where (delivery to steady viewers) |
|---|---|---|---|---|
| orig | 0 of 36 |  | 0 |  |
| final-epoll | 0 of 36 | 1.00 | 0 |  |
| final-uring | 0 of 36 | 1.00 | 0 |  |
| blood | 0 of 36 | 1.00 | 0 |  |

### Frames delivered to steady viewers, %, where some run lost any: median (range), collapsed runs included

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s1_loss5 | 99.0 (99.0 to 99.5) | 98.4 (97.9 to 100.0) | 97.4 (95.8 to 99.0) | 96.9 (96.4 to 98.4) |
| s2_usuk5 | 100.0 (100.0 to 100.0) | 100.0 (99.5 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (99.5 to 100.0) |
| s8_32dc | 100.0 (99.9 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) |
| s6_usuk5g | 99.5 (98.4 to 99.5) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) |

### Delivery delay, p50, ms: median (range)

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s1_loss5 | 0.11 (0.06 to 0.16) | 0.09 (0.09 to 0.10) | 0.08 (0.06 to 0.12) | 0.13 (0.12 to 0.13) |
| s8_128aud | 0.11 (0.11 to 0.12) | 0.08 (0.08 to 0.08) | 0.12 (0.12 to 0.12) | 0.10 (0.10 to 0.11) |
| s1_clean | 0.39 (0.37 to 0.44) | 0.26 (0.25 to 0.52) | 0.31 (0.28 to 0.32) | 0.80 (0.58 to 0.85) |
| s4_relay | 1.11 (1.09 to 1.35) | 1.05 (0.69 to 1.11) | 1.32 (1.09 to 1.78) | 1.57 (1.41 to 1.78) |
| s2_usuk5 | 0.11 (0.06 to 0.12) | 0.09 (0.08 to 0.10) | 0.09 (0.08 to 0.11) | 0.12 (0.05 to 0.13) |
| s6_gso160 | 0.13 (0.09 to 0.14) | 0.10 (0.05 to 0.16) | 0.10 (0.06 to 0.24) | 0.21 (0.19 to 0.22) |
| s6_gso320 | 0.23 (0.13 to 0.28) | 0.17 (0.13 to 0.17) | 0.18 (0.13 to 0.20) | 0.23 (0.17 to 0.24) |
| s8_32dc | 0.11 (0.10 to 0.13) | 0.07 (0.07 to 0.09) | 0.11 (0.09 to 0.12) | 0.08 (0.07 to 0.08) |
| s6_usuk5g | 0.13 (0.09 to 0.15) | 0.09 (0.07 to 0.10) | 0.09 (0.09 to 0.09) | 0.12 (0.10 to 0.16) |
| s7_16cg | 0.10 (0.10 to 0.10) | 0.07 (0.07 to 0.08) | 0.09 (0.09 to 0.10) | 0.07 (0.07 to 0.12) |
| s8_64aud | 0.13 (0.11 to 0.13) | 0.10 (0.10 to 0.12) | 0.13 (0.11 to 0.14) | 0.10 (0.10 to 0.11) |
| s7_16cn | 0.10 (0.09 to 0.10) | 0.08 (0.08 to 0.09) | 0.12 (0.11 to 0.13) | 0.09 (0.09 to 0.11) |

### Delivery delay, p95, ms: median (range)

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s1_loss5 | 0.30 (0.25 to 0.62) | 0.19 (0.19 to 0.21) | 0.14 (0.14 to 0.25) | 0.27 (0.25 to 0.28) |
| s8_128aud | 0.30 (0.27 to 0.32) | 0.44 (0.40 to 0.47) | 0.39 (0.34 to 0.54) | 0.54 (0.46 to 0.56) |
| s1_clean | 1.24 (1.18 to 1.62) | 1.25 (0.86 to 2.18) | 1.05 (0.89 to 1.62) | 1.36 (1.15 to 1.47) |
| s4_relay | 2.82 (2.42 to 2.93) | 2.37 (2.07 to 2.38) | 2.96 (2.56 to 3.35) | 2.86 (2.78 to 2.93) |
| s2_usuk5 | 0.24 (0.13 to 0.25) | 0.19 (0.17 to 0.20) | 0.17 (0.17 to 0.21) | 0.28 (0.24 to 0.58) |
| s6_gso160 | 0.22 (0.16 to 0.23) | 0.18 (0.12 to 0.23) | 0.16 (0.14 to 0.33) | 0.28 (0.27 to 0.28) |
| s6_gso320 | 0.32 (0.21 to 0.34) | 0.23 (0.22 to 0.26) | 0.27 (0.22 to 0.27) | 0.31 (0.26 to 0.31) |
| s8_32dc | 0.29 (0.29 to 0.29) | 0.29 (0.25 to 0.75) | 0.27 (0.24 to 0.34) | 0.30 (0.28 to 0.32) |
| s6_usuk5g | 0.29 (0.21 to 0.30) | 0.21 (0.14 to 0.21) | 0.15 (0.14 to 0.17) | 0.21 (0.20 to 0.31) |
| s7_16cg | 0.24 (0.24 to 0.27) | 0.28 (0.23 to 0.29) | 0.27 (0.25 to 0.30) | 0.28 (0.25 to 0.33) |
| s8_64aud | 0.36 (0.27 to 0.39) | 0.33 (0.31 to 0.48) | 0.35 (0.31 to 0.39) | 0.42 (0.35 to 0.52) |
| s7_16cn | 0.30 (0.27 to 0.31) | 0.34 (0.31 to 0.38) | 0.29 (0.28 to 0.34) | 0.33 (0.29 to 0.34) |

### Delivery delay, p99, ms: median (range)

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s1_loss5 | 0.30 (0.25 to 0.62) | 0.19 (0.19 to 0.21) | 0.16 (0.15 to 0.26) | 0.28 (0.26 to 0.30) |
| s8_128aud | 0.78 (0.64 to 1.03) | 1.04 (0.76 to 1.33) | 0.81 (0.61 to 0.95) | 0.88 (0.73 to 1.03) |
| s1_clean | 2.03 (1.65 to 2.30) | 1.47 (1.06 to 2.52) | 1.31 (1.01 to 2.12) | 1.63 (1.46 to 1.70) |
| s4_relay | 79.48 (78.76 to 84.68) | 78.74 (77.31 to 81.37) | 77.57 (63.88 to 87.23) | 81.98 (77.01 to 82.11) |
| s2_usuk5 | 0.25 (0.13 to 0.26) | 0.19 (0.17 to 0.20) | 0.17 (0.17 to 0.22) | 0.28 (0.24 to 0.59) |
| s6_gso160 | 0.29 (0.21 to 0.33) | 0.25 (0.17 to 0.26) | 0.23 (0.19 to 0.37) | 0.31 (0.28 to 0.33) |
| s6_gso320 | 0.36 (0.24 to 0.42) | 0.32 (0.25 to 0.70) | 0.29 (0.24 to 0.30) | 0.33 (0.31 to 0.35) |
| s8_32dc | 0.34 (0.33 to 0.68) | 0.81 (0.67 to 1.08) | 0.55 (0.34 to 0.59) | 0.72 (0.69 to 0.86) |
| s6_usuk5g | 0.29 (0.23 to 0.31) | 0.21 (0.15 to 0.21) | 0.15 (0.14 to 0.18) | 0.22 (0.22 to 0.32) |
| s7_16cg | 0.38 (0.29 to 0.69) | 0.77 (0.55 to 0.88) | 0.57 (0.50 to 0.57) | 0.86 (0.73 to 0.88) |
| s8_64aud | 0.59 (0.49 to 0.63) | 0.72 (0.68 to 1.01) | 0.66 (0.60 to 0.88) | 0.86 (0.85 to 1.14) |
| s7_16cn | 0.82 (0.57 to 0.83) | 0.67 (0.67 to 0.84) | 0.34 (0.33 to 0.43) | 0.74 (0.62 to 0.79) |

### p99 delay over all cases

| comparison | p99 |
|---|---|
| final-epoll against orig | +19.1% [+3.8, +36.8] |
| final-uring against orig | +23.4% [+7.4, +41.7] |
| final-epoll against blood | -14.2% [-23.7, -3.5] |
| final-uring against blood | -11.1% [-21.0, -0.1] |
| final-uring against final-epoll | +3.6% [-9.7, +18.8] not resolved |
| orig against blood | -28.0% [-35.4, -19.7] |

### Peak memory (the larger end), MB

| case | final-epoll | final-uring | orig | blood |
|---|---|---|---|---|
| s1_loss5 | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) |
| s8_128aud | 30 (29 to 36) | 32 (30 to 38) | 84 (83 to 86) | 48 (47 to 50) |
| s1_clean | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) |
| s4_relay | 7 (7 to 7) | 7 (7 to 7) | 8 (8 to 8) | 10 (10 to 10) |
| s2_usuk5 | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) | 8 (8 to 8) |
| s6_gso160 | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) |
| s6_gso320 | 7 (7 to 7) | 8 (7 to 8) | 8 (8 to 8) | 9 (9 to 9) |
| s8_32dc | 20 (20 to 20) | 19 (19 to 19) | 30 (30 to 30) | 33 (32 to 35) |
| s6_usuk5g | 7 (7 to 7) | 7 (7 to 7) | 7 (7 to 7) | 8 (8 to 8) |
| s7_16cg | 12 (11 to 12) | 12 (11 to 12) | 17 (16 to 17) | 21 (20 to 23) |
| s8_64aud | 25 (21 to 26) | 27 (23 to 27) | 50 (49 to 50) | 40 (36 to 41) |
| s7_16cn | 12 (11 to 12) | 11 (11 to 12) | 15 (15 to 16) | 20 (17 to 20) |


## Fan-out server

228 runs, 3 rounds, 9 cases.

CPU and delay of engines that have no column here: final-epoll-contiguous, final-epoll-join0, final-epoll-join1, final-epoll-join4, final-epoll-striped, final-uring-b64, final-uring-conn, final-uring-contiguous, final-uring-striped under "One option at a time"; final-tokio-tasks under "Why is the p95 delay of one task per viewer lower?".

### Change in CPU over all cases

Each line: mean change over the cases, every case weighing the same, with its 95% interval. Negative = the first engine uses less CPU.

| comparison | CPU | cases (95% each) | pairs | typical spread of one pair |
|---|---|---|---|---|
| final-epoll against orig | -34.4% [-35.4, -33.4] | 9 lower, 0 higher, 0 not resolved | 27 | 3.3% |
| final-uring against orig | -11.7% [-12.7, -10.6] | 9 lower, 0 higher, 0 not resolved | 27 | 2.8% |
| final-uring-b256 against orig | -41.6% [-42.5, -40.7] | 9 lower, 0 higher, 0 not resolved | 27 | 3.7% |
| final-epoll against blood-uring | -17.0% [-18.0, -16.0] | 9 lower, 0 higher, 0 not resolved | 27 | 2.9% |
| final-uring against blood-uring | +11.8% [+10.3, +13.3] | 0 lower, 8 higher, 1 not resolved | 27 | 3.3% |
| final-uring-b256 against blood-uring | -26.1% [-26.9, -25.3] | 9 lower, 0 higher, 0 not resolved | 27 | 2.6% |
| final-epoll against blood-pool | -28.7% [-29.2, -28.2] | 9 lower, 0 higher, 0 not resolved | 27 | 1.8% |
| final-uring against blood-pool | -3.9% [-5.0, -2.8] | 5 lower, 1 higher, 3 not resolved | 27 | 2.7% |
| final-uring against final-epoll | +34.7% [+33.1, +36.4] | 0 lower, 9 higher, 0 not resolved | 27 | 2.7% |
| final-uring-b256 against final-epoll | -10.9% [-12.0, -9.9] | 7 lower, 0 higher, 2 not resolved | 27 | 2.7% |
| final-uring-b256 against final-uring | -33.9% [-34.6, -33.2] | 9 lower, 0 higher, 0 not resolved | 27 | 2.6% |
| final-epoll against final-tokio-local | +3.2% [+1.4, +5.0] | 0 lower, 2 higher, 7 not resolved | 27 | 4.1% |
| final-uring against final-tokio-local | +39.0% [+36.8, +41.3] | 0 lower, 9 higher, 0 not resolved | 27 | 3.9% |

### CPU per case, ms: median (range) of the runs that count

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F3d-1280v-4gbps-cliff | 12,793 (12,783 to 12,923) | 17,062 (16,845 to 17,288) | 11,848 (11,530 to 12,076) | 20,527 (20,442 to 20,565) | 16,281 (15,471 to 16,446) | 18,326 (18,274 to 18,900) | 12,306 (11,512 to 12,644) |
| F6-16c-512v-lossy-m2m | 8,104 (8,003 to 8,388) | 9,940 (9,724 to 10,268) | 7,700 (7,641 to 8,098) | 10,804 (10,539 to 10,818) | 9,389 (9,383 to 9,431) | 9,541 (9,305 to 9,684) | 7,957 (7,947 to 8,221) |
| F3b-1536v-hetero | 12,957 (12,831 to 13,270) | 17,790 (17,197 to 17,882) | 12,459 (12,458 to 12,699) | 20,868 (20,797 to 21,017) | 16,219 (15,777 to 16,465) | 18,138 (17,869 to 18,151) | 12,544 (11,868 to 12,916) |
| F2-512v-2region-hetero | 8,543 (8,337 to 8,573) | 11,614 (11,485 to 11,686) | 7,386 (7,065 to 7,459) | 12,515 (12,400 to 13,058) | 9,970 (9,713 to 10,249) | 11,780 (11,748 to 11,934) | 8,042 (8,035 to 8,046) |
| F5-512v-pq-churn | 6,108 (6,011 to 6,264) | 7,326 (7,272 to 7,522) | 6,043 (5,971 to 6,068) | 9,337 (9,314 to 9,369) | 7,019 (7,015 to 7,119) | 7,859 (7,835 to 7,863) | 6,103 (5,839 to 6,150) |
| F4-512v-skew-15pct | 14,835 (14,166 to 14,885) | 21,196 (20,614 to 21,240) | 10,711 (10,540 to 11,084) | 22,081 (22,081 to 22,538) | 17,286 (17,151 to 17,871) | 23,014 (22,583 to 23,025) | 14,213 (13,959 to 14,814) |
| F1-256v-hetero | 4,523 (4,296 to 4,566) | 6,270 (6,055 to 6,341) | 3,913 (3,843 to 3,935) | 7,018 (6,847 to 7,404) | 5,396 (5,079 to 5,401) | 6,813 (6,634 to 6,920) | 4,422 (4,330 to 4,440) |
| F3a-1024v-hetero | 14,700 (14,524 to 14,710) | 20,961 (20,844 to 21,002) | 12,318 (12,145 to 12,955) | 23,202 (23,193 to 23,243) | 18,537 (18,053 to 18,546) | 22,023 (21,721 to 22,712) | 14,655 (13,568 to 15,075) |
| F3c-2048v-hetero | 17,907 (17,472 to 17,966) | 25,238 (24,571 to 25,580) | 15,744 (15,644 to 16,352) | 27,124 (26,649 to 27,542) | 22,059 (21,953 to 22,573) | 24,637 (24,633 to 25,502) | 17,009 (16,864 to 17,049) |

### CPU change per case, with 95% intervals

| case | final-epoll / orig | final-uring / orig | final-uring-b256 / orig | final-epoll / blood-uring | final-uring / blood-uring | final-uring-b256 / blood-uring | final-epoll / blood-pool | final-uring / blood-pool | final-uring / final-epoll | final-uring-b256 / final-epoll | final-uring-b256 / final-uring | final-epoll / final-tokio-local | final-uring / final-tokio-local |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| F3d-1280v-4gbps-cliff | -37.4% [-39.6, -35.2] | -16.8% [-19.8, -13.7] | -42.4% [-45.5, -39.2] | -20.1% [-24.5, -15.5] | +6.2% [+0.0, +12.9] | -26.4% [-28.8, -24.0] | -30.6% [-32.4, -28.8] | -7.8% [-12.6, -2.7] | +33.0% [+27.8, +38.4] | -7.9% [-12.0, -3.6] | -30.8% [-33.6, -27.8] | +5.7% [-2.4, +14.4] not resolved | +40.5% [+28.5, +53.7] |
| F6-16c-512v-lossy-m2m | -23.8% [-28.8, -18.5] | -6.9% [-13.1, -0.3] | -27.1% [-32.7, -21.1] | -13.2% [-17.3, -8.8] | +6.1% [+0.5, +12.0] | -16.9% [-21.6, -12.0] | -14.1% [-17.1, -11.0] | +4.9% [+0.1, +10.0] | +22.2% [+18.6, +25.9] | -4.3% [-7.5, -1.0] | -21.7% [-24.5, -18.8] | +1.5% [-5.7, +9.3] not resolved | +24.1% [+14.8, +34.1] |
| F3b-1536v-hetero | -37.7% [-40.1, -35.2] | -15.7% [-19.2, -11.9] | -40.0% [-42.5, -37.4] | -19.4% [-24.5, -13.9] | +9.1% [+3.0, +15.6] | -22.4% [-25.7, -18.9] | -27.9% [-29.8, -25.9] | -2.4% [-7.2, +2.6] not resolved | +35.4% [+29.0, +42.0] | -3.7% [-7.8, +0.7] not resolved | -28.8% [-32.7, -24.8] | +4.7% [-5.3, +15.7] not resolved | +41.7% [+30.3, +54.1] |
| F2-512v-2region-hetero | -33.0% [-37.6, -27.9] | -8.4% [-13.9, -2.5] | -42.3% [-47.4, -36.7] | -15.0% [-19.4, -10.3] | +16.2% [+9.7, +23.1] | -26.8% [-31.1, -22.3] | -28.2% [-30.0, -26.4] | -1.9% [-5.0, +1.3] not resolved | +36.7% [+32.5, +41.0] | -13.9% [-16.9, -10.9] | -37.0% [-39.7, -34.3] | +5.5% [+0.5, +10.8] | +44.2% [+38.1, +50.5] |
| F5-512v-pq-churn | -34.4% [-37.4, -31.3] | -21.1% [-24.2, -17.8] | -35.5% [-37.9, -32.9] | -13.1% [-17.5, -8.5] | +4.6% [-0.2, +9.6] not resolved | -14.5% [-17.6, -11.3] | -22.0% [-24.9, -18.9] | -6.1% [-9.9, -2.2] | +20.3% [+16.3, +24.5] | -1.6% [-5.3, +2.2] not resolved | -18.2% [-21.4, -14.9] | +1.6% [-5.0, +8.8] not resolved | +22.3% [+15.9, +29.0] |
| F4-512v-skew-15pct | -34.2% [-37.4, -30.9] | -5.5% [-10.2, -0.5] | -51.5% [-54.3, -48.6] | -16.1% [-22.5, -9.1] | +20.5% [+15.0, +26.4] | -38.2% [-39.9, -36.4] | -36.1% [-38.0, -34.0] | -8.1% [-12.3, -3.8] | +43.7% [+34.4, +53.6] | -26.3% [-32.2, -19.9] | -48.7% [-51.1, -46.2] | +2.1% [-7.3, +12.5] not resolved | +46.7% [+39.4, +54.4] |
| F1-256v-hetero | -37.1% [-43.7, -29.6] | -12.2% [-16.0, -8.3] | -45.0% [-49.5, -40.1] | -15.7% [-18.3, -12.9] | +17.6% [+7.6, +28.6] | -26.3% [-29.5, -23.0] | -34.3% [-36.4, -32.1] | -8.4% [-14.7, -1.5] | +39.5% [+28.6, +51.3] | -12.6% [-16.2, -8.9] | -37.4% [-40.7, -33.8] | +1.4% [-3.8, +6.9] not resolved | +41.5% [+32.3, +51.3] |
| F3a-1024v-hetero | -36.9% [-39.1, -34.6] | -9.8% [-12.4, -7.1] | -46.3% [-49.5, -42.8] | -20.3% [-22.9, -17.6] | +13.9% [+9.2, +18.9] | -32.2% [-35.8, -28.3] | -33.9% [-36.3, -31.3] | -5.5% [-9.2, -1.6] | +43.0% [+38.5, +47.5] | -14.9% [-19.5, -10.0] | -40.4% [-43.6, -37.2] | +1.6% [-6.5, +10.4] not resolved | +45.2% [+32.5, +59.1] |
| F3c-2048v-hetero | -34.4% [-36.8, -31.9] | -7.3% [-12.9, -1.3] | -41.3% [-44.7, -37.7] | -19.9% [-22.8, -16.8] | +13.2% [+6.3, +20.6] | -28.3% [-32.3, -24.1] | -28.7% [-30.8, -26.4] | +0.8% [-3.9, +5.8] not resolved | +41.3% [+33.5, +49.6] | -10.5% [-14.3, -6.6] | -36.7% [-39.6, -33.6] | +4.8% [+0.1, +9.6] | +48.0% [+40.0, +56.5] |

### Collapsed and incomplete runs

Collapsed: steady viewers got under 98% of their frames (s1_loss5: 90%). p: Fisher's exact test against orig on the same cases.

| engine | collapsed | p | incomplete | where (delivery to steady viewers) |
|---|---|---|---|---|
| orig | 0 of 27 |  | 0 |  |
| final-epoll | 0 of 27 | 1.00 | 0 |  |
| final-uring | 0 of 27 | 1.00 | 0 |  |
| final-uring-b256 | 0 of 27 | 1.00 | 0 |  |
| blood-uring | 0 of 27 | 1.00 | 0 |  |
| blood-pool | 0 of 27 | 1.00 | 0 |  |
| final-tokio-local | 0 of 27 | 1.00 | 0 |  |
| final-epoll-contiguous | 0 of 3 | 1.00 | 0 |  |
| final-epoll-join0 | 0 of 3 | 1.00 | 0 |  |
| final-epoll-join1 | 0 of 3 | 1.00 | 0 |  |
| final-epoll-join4 | 0 of 3 | 1.00 | 0 |  |
| final-epoll-striped | 0 of 3 | 1.00 | 0 |  |
| final-tokio-tasks | 0 of 3 | 1.00 | 0 |  |
| final-uring-b64 | 0 of 9 | 1.00 | 0 |  |
| final-uring-conn | 0 of 6 | 1.00 | 0 |  |
| final-uring-contiguous | 0 of 3 | 1.00 | 0 |  |
| final-uring-striped | 0 of 3 | 1.00 | 0 |  |

### Frames delivered to steady viewers, %, where some run lost any: median (range), collapsed runs included

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F4-512v-skew-15pct | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) | 100.0 (100.0 to 100.0) |

### Delivery delay, p50, ms: median (range)

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F3d-1280v-4gbps-cliff | 0.65 (0.64 to 0.65) | 0.83 (0.80 to 0.83) | 0.62 (0.61 to 0.69) | 0.74 (0.73 to 0.74) | 0.70 (0.66 to 0.74) | 0.82 (0.81 to 0.83) | 0.67 (0.61 to 0.70) |
| F6-16c-512v-lossy-m2m | 0.19 (0.19 to 0.20) | 0.21 (0.20 to 0.21) | 0.20 (0.19 to 0.20) | 0.21 (0.20 to 0.21) | 0.20 (0.20 to 0.21) | 0.24 (0.23 to 0.24) | 0.20 (0.20 to 0.21) |
| F3b-1536v-hetero | 0.54 (0.52 to 0.58) | 0.81 (0.76 to 0.82) | 0.52 (0.49 to 0.53) | 0.69 (0.68 to 0.74) | 0.60 (0.60 to 0.62) | 0.84 (0.83 to 0.84) | 0.52 (0.52 to 0.59) |
| F2-512v-2region-hetero | 0.33 (0.32 to 0.34) | 0.39 (0.37 to 0.40) | 0.31 (0.30 to 0.34) | 0.36 (0.35 to 0.37) | 0.32 (0.32 to 0.32) | 0.40 (0.40 to 0.44) | 0.32 (0.31 to 0.34) |
| F5-512v-pq-churn | 0.35 (0.32 to 0.37) | 0.47 (0.46 to 0.51) | 0.34 (0.33 to 0.35) | 0.42 (0.42 to 0.42) | 0.39 (0.37 to 0.39) | 0.53 (0.53 to 0.54) | 0.37 (0.35 to 0.39) |
| F4-512v-skew-15pct | 0.45 (0.42 to 0.60) | 1.35 (1.32 to 1.48) | 0.40 (0.39 to 0.40) | 2.49 (2.41 to 2.50) | 0.94 (0.85 to 1.31) | 3.52 (3.11 to 3.60) | 0.49 (0.49 to 0.51) |
| F1-256v-hetero | 0.32 (0.30 to 0.32) | 0.38 (0.36 to 0.38) | 0.31 (0.31 to 0.32) | 0.37 (0.35 to 0.38) | 0.34 (0.34 to 0.34) | 0.44 (0.43 to 0.44) | 0.32 (0.30 to 0.33) |
| F3a-1024v-hetero | 0.64 (0.63 to 0.64) | 0.82 (0.80 to 0.82) | 0.58 (0.56 to 0.58) | 0.75 (0.73 to 0.76) | 0.64 (0.62 to 0.66) | 0.74 (0.72 to 0.80) | 0.63 (0.61 to 0.64) |
| F3c-2048v-hetero | 0.71 (0.67 to 0.73) | 1.11 (1.08 to 1.17) | 0.62 (0.58 to 0.70) | 1.00 (0.86 to 1.00) | 0.75 (0.72 to 0.81) | 0.54 (0.48 to 0.68) | 0.69 (0.69 to 0.71) |

### Delivery delay, p95, ms: median (range)

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F3d-1280v-4gbps-cliff | 1.61 (1.61 to 1.70) | 2.05 (1.96 to 2.07) | 1.26 (1.21 to 1.44) | 1.99 (1.93 to 2.07) | 1.52 (1.46 to 1.61) | 1.77 (1.59 to 4.44) | 1.55 (1.38 to 4.83) |
| F6-16c-512v-lossy-m2m | 0.56 (0.50 to 0.64) | 0.74 (0.65 to 0.89) | 0.54 (0.49 to 0.55) | 0.67 (0.65 to 0.70) | 0.54 (0.53 to 0.56) | 0.53 (0.51 to 0.61) | 0.68 (0.62 to 0.77) |
| F3b-1536v-hetero | 2.06 (1.88 to 2.17) | 2.23 (2.12 to 2.58) | 1.67 (1.31 to 1.78) | 2.09 (1.94 to 2.15) | 1.79 (1.59 to 2.11) | 2.18 (2.11 to 2.24) | 1.98 (1.83 to 2.05) |
| F2-512v-2region-hetero | 1.29 (1.24 to 1.33) | 1.88 (1.78 to 1.91) | 0.99 (0.95 to 1.01) | 1.83 (1.65 to 2.39) | 1.28 (1.26 to 1.32) | 0.87 (0.85 to 0.89) | 1.24 (1.21 to 1.28) |
| F5-512v-pq-churn | 0.77 (0.76 to 0.80) | 0.90 (0.90 to 0.94) | 0.72 (0.70 to 0.73) | 0.86 (0.83 to 0.86) | 0.77 (0.77 to 0.78) | 0.91 (0.90 to 0.91) | 0.78 (0.75 to 0.81) |
| F4-512v-skew-15pct | 5.48 (4.96 to 5.51) | 8.92 (7.69 to 9.73) | 3.82 (3.81 to 3.87) | 13.08 (12.88 to 13.92) | 9.50 (9.46 to 10.82) | 11.39 (10.34 to 12.55) | 5.26 (4.94 to 5.59) |
| F1-256v-hetero | 1.05 (1.03 to 1.12) | 1.62 (1.50 to 1.68) | 0.84 (0.81 to 0.86) | 1.51 (1.37 to 1.60) | 0.98 (0.87 to 1.05) | 0.94 (0.91 to 1.01) | 1.05 (1.05 to 1.09) |
| F3a-1024v-hetero | 2.54 (2.52 to 2.62) | 3.92 (3.79 to 4.22) | 1.79 (1.73 to 1.87) | 3.78 (3.69 to 3.87) | 2.56 (2.44 to 2.63) | 1.61 (1.59 to 1.75) | 2.65 (2.42 to 2.73) |
| F3c-2048v-hetero | 2.67 (2.49 to 2.71) | 7.33 (6.83 to 14.74) | 2.30 (2.20 to 2.38) | 4.72 (3.98 to 16.42) | 2.74 (2.57 to 3.77) | 2.66 (2.43 to 2.92) | 2.50 (2.43 to 2.57) |

### Delivery delay, p99, ms: median (range)

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F3d-1280v-4gbps-cliff | 2.34 (2.26 to 3.00) | 2.77 (2.67 to 2.81) | 1.97 (1.91 to 2.00) | 2.95 (2.72 to 3.15) | 2.32 (2.03 to 2.32) | 2.57 (2.47 to 24.20) | 2.29 (2.02 to 5.59) |
| F6-16c-512v-lossy-m2m | 1.05 (0.80 to 1.10) | 1.46 (1.33 to 1.58) | 0.97 (0.86 to 1.13) | 1.27 (1.16 to 2.44) | 1.08 (1.00 to 1.28) | 2.38 (2.06 to 12.53) | 2.96 (1.31 to 16.80) |
| F3b-1536v-hetero | 2.77 (2.63 to 2.81) | 2.96 (2.81 to 3.16) | 2.42 (1.94 to 2.47) | 2.78 (2.75 to 2.81) | 2.68 (2.42 to 5.33) | 2.92 (2.92 to 2.97) | 2.63 (2.61 to 2.71) |
| F2-512v-2region-hetero | 34.97 (15.07 to 39.63) | 6.93 (3.55 to 39.09) | 35.45 (8.38 to 35.52) | 35.29 (13.81 to 39.87) | 35.25 (2.85 to 35.85) | 36.59 (36.46 to 36.66) | 5.97 (2.63 to 12.36) |
| F5-512v-pq-churn | 1.04 (1.01 to 1.08) | 1.18 (1.16 to 1.21) | 1.00 (0.97 to 1.01) | 1.10 (1.09 to 1.12) | 1.01 (0.98 to 1.03) | 1.22 (1.13 to 1.22) | 1.05 (0.99 to 1.08) |
| F4-512v-skew-15pct | 43.15 (43.02 to 43.43) | 44.80 (44.30 to 45.62) | 42.77 (42.58 to 42.87) | 46.87 (46.22 to 47.68) | 43.35 (43.32 to 43.40) | 43.78 (42.98 to 43.97) | 43.33 (42.93 to 43.38) |
| F1-256v-hetero | 35.74 (2.44 to 36.31) | 38.59 (3.15 to 39.56) | 38.99 (35.49 to 39.67) | 11.33 (6.80 to 36.02) | 35.41 (2.41 to 37.47) | 36.42 (35.54 to 41.21) | 39.83 (35.67 to 39.92) |
| F3a-1024v-hetero | 12.78 (4.78 to 35.92) | 39.05 (8.06 to 40.28) | 4.86 (4.46 to 37.73) | 36.41 (9.64 to 36.72) | 35.10 (5.24 to 35.81) | 39.04 (37.80 to 40.80) | 35.37 (4.92 to 39.42) |
| F3c-2048v-hetero | 4.58 (4.47 to 4.85) | 19.07 (17.70 to 39.49) | 3.84 (3.64 to 4.17) | 9.52 (6.44 to 45.54) | 4.93 (4.64 to 27.79) | 4.04 (3.84 to 4.14) | 4.56 (4.49 to 4.90) |

### Delivery delay, last viewer p95, ms: median (range)

Time from the first viewer of a frame to the last one, 95th percentile of the frames; viewers that re-key left out.

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F3d-1280v-4gbps-cliff | 50.01 (49.80 to 78.16) | 49.34 (48.17 to 53.50) | 77.29 (49.84 to 78.17) | 78.65 (51.42 to 81.97) | 51.00 (48.51 to 78.43) | 78.95 (53.71 to 84.33) | 50.06 (48.28 to 78.11) |
| F6-16c-512v-lossy-m2m | 8.54 (7.85 to 35.42) | 41.35 (39.85 to 45.06) | 42.65 (42.61 to 43.86) | 40.81 (35.39 to 44.98) | 40.97 (35.31 to 41.86) | 41.88 (41.53 to 43.74) | 41.86 (41.29 to 44.88) |
| F3b-1536v-hetero | 87.15 (86.88 to 89.80) | 87.44 (86.23 to 88.96) | 86.60 (85.79 to 86.98) | 90.05 (87.43 to 91.38) | 89.39 (86.86 to 90.72) | 87.72 (87.39 to 89.48) | 86.95 (86.29 to 87.21) |
| F2-512v-2region-hetero | 86.59 (85.64 to 88.01) | 86.23 (85.79 to 86.44) | 85.11 (83.95 to 87.85) | 86.77 (83.80 to 86.85) | 85.98 (84.09 to 86.95) | 86.89 (86.12 to 88.12) | 85.39 (84.28 to 86.19) |
| F5-512v-pq-churn | 5.45 (5.44 to 5.50) | 5.55 (5.50 to 5.65) | 5.29 (5.25 to 5.32) | 5.65 (5.60 to 5.69) | 5.31 (5.27 to 5.37) | 5.32 (5.22 to 5.43) | 5.34 (5.30 to 5.49) |
| F4-512v-skew-15pct | 48.86 (48.63 to 48.91) | 50.53 (50.15 to 51.39) | 47.84 (47.72 to 48.09) | 54.46 (53.82 to 54.95) | 49.42 (49.33 to 49.65) | 45.11 (44.97 to 45.25) | 49.15 (48.42 to 49.17) |
| F1-256v-hetero | 90.69 (90.29 to 91.06) | 90.00 (89.73 to 91.42) | 90.25 (88.85 to 90.66) | 91.06 (89.51 to 91.18) | 89.45 (87.26 to 90.23) | 91.31 (89.58 to 91.72) | 89.91 (89.11 to 90.98) |
| F3a-1024v-hetero | 90.94 (90.83 to 92.30) | 95.36 (93.53 to 96.09) | 91.10 (90.34 to 91.50) | 92.29 (92.17 to 92.61) | 91.41 (91.04 to 91.51) | 90.16 (90.14 to 92.04) | 91.16 (91.01 to 91.99) |
| F3c-2048v-hetero | 128.88 (127.75 to 128.94) | 133.14 (132.50 to 136.41) | 128.46 (127.58 to 128.49) | 131.68 (130.38 to 134.47) | 128.74 (128.43 to 131.88) | 130.31 (130.07 to 131.06) | 128.28 (128.27 to 129.06) |

### Delivery delay, join p99, ms: median (range)

| case | final-epoll | final-uring | final-uring-b256 | orig | blood-uring | blood-pool | final-tokio-local |
|---|---|---|---|---|---|---|---|
| F5-512v-pq-churn | 86.09 (81.99 to 86.42) | 86.46 (82.17 to 86.58) | 86.21 (82.03 to 86.38) | 86.27 (82.20 to 86.29) | 86.31 (81.99 to 86.39) | 87.59 (83.67 to 87.82) | 86.29 (81.96 to 86.48) |

### p99 delay over all cases

| comparison | p99 |
|---|---|
| final-epoll against orig | -23.4% [-44.6, +5.9] not resolved |
| final-uring against orig | -3.6% [-32.8, +38.2] not resolved |
| final-uring-b256 against orig | -25.7% [-46.0, +2.3] not resolved |
| final-epoll against blood-uring | -6.0% [-48.2, +70.3] not resolved |
| final-uring against blood-uring | +18.3% [-33.2, +109.4] not resolved |
| final-uring-b256 against blood-uring | -8.8% [-47.9, +59.4] not resolved |
| final-epoll against blood-pool | -39.7% [-58.7, -11.9] |
| final-uring against blood-pool | -24.1% [-48.9, +12.6] not resolved |
| final-uring against final-epoll | +25.8% [-29.2, +123.6] not resolved |
| final-uring-b256 against final-epoll | -3.0% [-40.3, +57.6] not resolved |
| final-uring-b256 against final-uring | -22.9% [-51.3, +22.0] not resolved |
| final-epoll against final-tokio-local | -13.8% [-46.8, +39.7] not resolved |
| final-uring against final-tokio-local | +8.5% [-29.6, +67.2] not resolved |

### The server: system calls, memory and errors, median per run

| case | engine | system calls | voluntary switches | involuntary switches | peak MB | send errors | send queue full | busiest / idlest thread |
|---|---|---|---|---|---|---|---|---|
| F3d-1280v-4gbps-cliff | final-epoll | 2,263,568 (2,243,167 to 2,263,749) | 532,248 (526,791 to 549,519) | 109 (101 to 120) | 51 (51 to 52) | 0 (0 to 0) | 0 (0 to 0) | 1.31 (1.24 to 1.37) |
| F3d-1280v-4gbps-cliff | final-uring | 1,121,821 (1,119,199 to 1,131,712) | 468,495 (464,433 to 474,863) | 157 (149 to 194) | 68 (68 to 68) | 0 (0 to 0) | 0 (0 to 0) | 1.52 (1.50 to 1.52) |
| F3d-1280v-4gbps-cliff | final-uring-b256 | 650,351 (628,324 to 670,756) | 545,674 (518,623 to 566,856) | 103 (97 to 109) | 70 (70 to 70) | 0 (0 to 0) | 0 (0 to 0) | 1.23 (1.22 to 1.23) |
| F3d-1280v-4gbps-cliff | orig | n/a | 471,355 (468,123 to 480,999) | 357 (327 to 389) | 292 (292 to 293) | n/a | n/a | 1.44 (1.40 to 1.45) |
| F3d-1280v-4gbps-cliff | blood-uring | n/a | 504,222 (475,418 to 507,348) | 144 (135 to 166) | 299 (286 to 303) | n/a | n/a | 1.41 (1.28 to 1.46) |
| F3d-1280v-4gbps-cliff | blood-pool | n/a | 62,077 (60,987 to 62,309) | 63 (56 to 76) | 423 (422 to 430) | n/a | n/a | 1.31 (1.29 to 1.31) |
| F3d-1280v-4gbps-cliff | final-tokio-local | 2,330,870 (2,275,919 to 2,343,756) | 567,086 (530,059 to 570,854) | 60 (55 to 63) | 52 (52 to 53) | 0 (0 to 0) | 0 (0 to 0) | 1.30 (1.26 to 1.39) |
| F3d-1280v-4gbps-cliff | final-uring-b64 | 667,700 (666,419 to 675,670) | 515,503 (514,309 to 516,740) | 113 (91 to 132) | 69 (69 to 69) | 0 (0 to 0) | 0 (0 to 0) | 1.40 (1.32 to 1.42) |
| F6-16c-512v-lossy-m2m | final-epoll | 1,075,874 (1,062,655 to 1,097,017) | 371,500 (354,165 to 374,999) | 225 (210 to 251) | 29 (29 to 29) | 0 (0 to 0) | 0 (0 to 0) | 1.49 (1.36 to 1.49) |
| F6-16c-512v-lossy-m2m | final-uring | 639,502 (633,035 to 656,174) | 349,498 (344,941 to 357,610) | 196 (188 to 227) | 34 (33 to 35) | 0 (0 to 0) | 0 (0 to 0) | 1.61 (1.46 to 1.89) |
| F6-16c-512v-lossy-m2m | final-uring-b256 | 401,556 (389,711 to 404,062) | 374,273 (363,408 to 379,353) | 234 (199 to 237) | 35 (34 to 35) | 0 (0 to 0) | 0 (0 to 0) | 1.41 (1.37 to 1.51) |
| F6-16c-512v-lossy-m2m | orig | n/a | 377,204 (376,980 to 380,130) | 256 (242 to 262) | 137 (136 to 137) | n/a | n/a | 1.45 (1.43 to 1.45) |
| F6-16c-512v-lossy-m2m | blood-uring | n/a | 366,460 (360,167 to 366,563) | 200 (200 to 214) | 154 (145 to 155) | n/a | n/a | 1.28 (1.25 to 1.32) |
| F6-16c-512v-lossy-m2m | blood-pool | n/a | 86,014 (85,494 to 86,545) | 39 (29 to 47) | 212 (212 to 214) | n/a | n/a | 1.85 (1.79 to 1.86) |
| F6-16c-512v-lossy-m2m | final-tokio-local | 1,142,550 (1,139,308 to 1,149,795) | 372,680 (372,505 to 378,867) | 154 (133 to 166) | 30 (30 to 30) | 0 (0 to 0) | 0 (0 to 0) | 1.54 (1.54 to 1.57) |
| F3b-1536v-hetero | final-epoll | 2,593,955 (2,527,125 to 2,605,117) | 591,929 (551,564 to 615,454) | 110 (102 to 130) | 59 (59 to 59) | 0 (0 to 0) | 0 (0 to 0) | 1.20 (1.17 to 1.21) |
| F3b-1536v-hetero | final-uring | 1,232,504 (1,231,633 to 1,257,858) | 510,446 (510,323 to 544,804) | 166 (140 to 171) | 76 (76 to 77) | 0 (0 to 0) | 0 (0 to 0) | 1.31 (1.26 to 1.33) |
| F3b-1536v-hetero | final-uring-b256 | 738,006 (719,627 to 766,199) | 610,457 (586,368 to 637,086) | 114 (107 to 116) | 78 (78 to 78) | 0 (0 to 0) | 0 (0 to 0) | 1.13 (1.13 to 1.14) |
| F3b-1536v-hetero | orig | n/a | 527,272 (523,262 to 528,348) | 382 (366 to 423) | 410 (390 to 411) | n/a | n/a | 1.27 (1.26 to 1.29) |
| F3b-1536v-hetero | blood-uring | n/a | 554,549 (551,652 to 565,547) | 148 (143 to 170) | 409 (394 to 411) | n/a | n/a | 1.25 (1.22 to 1.25) |
| F3b-1536v-hetero | blood-pool | n/a | 60,591 (60,457 to 60,746) | 90 (60 to 115) | 505 (505 to 505) | n/a | n/a | 1.32 (1.32 to 1.33) |
| F3b-1536v-hetero | final-tokio-local | 2,629,324 (2,624,501 to 2,635,365) | 607,190 (605,629 to 622,383) | 57 (44 to 57) | 60 (60 to 61) | 0 (0 to 0) | 0 (0 to 0) | 1.21 (1.17 to 1.23) |
| F2-512v-2region-hetero | final-epoll | 1,186,557 (1,182,111 to 1,190,994) | 330,092 (326,642 to 337,080) | 52 (48 to 56) | 26 (26 to 26) | 0 (0 to 0) | 0 (0 to 0) | 2.46 (2.35 to 2.57) |
| F2-512v-2region-hetero | final-uring | 754,406 (749,148 to 754,935) | 314,001 (309,079 to 314,947) | 37 (35 to 44) | 30 (30 to 31) | 0 (0 to 0) | 0 (0 to 0) | 3.02 (2.88 to 3.11) |
| F2-512v-2region-hetero | final-uring-b256 | 370,790 (367,799 to 373,719) | 344,007 (340,306 to 349,394) | 39 (35 to 49) | 32 (31 to 32) | 0 (0 to 0) | 0 (0 to 0) | 2.00 (1.88 to 2.05) |
| F2-512v-2region-hetero | orig | n/a | 340,485 (331,582 to 345,886) | 78 (64 to 98) | 134 (134 to 135) | n/a | n/a | 2.64 (2.51 to 2.74) |
| F2-512v-2region-hetero | blood-uring | n/a | 333,204 (328,601 to 334,144) | 45 (44 to 51) | 150 (150 to 151) | n/a | n/a | 2.43 (2.30 to 2.48) |
| F2-512v-2region-hetero | blood-pool | n/a | 66,453 (65,912 to 67,885) | 29 (26 to 39) | 208 (208 to 208) | n/a | n/a | 1.47 (1.47 to 1.47) |
| F2-512v-2region-hetero | final-tokio-local | 1,246,103 (1,224,945 to 1,247,976) | 338,538 (337,407 to 344,574) | 27 (27 to 39) | 26 (26 to 26) | 0 (0 to 0) | 0 (0 to 0) | 2.43 (2.42 to 2.58) |
| F2-512v-2region-hetero | final-uring-b64 | 386,248 (385,252 to 387,507) | 337,213 (335,866 to 340,861) | 45 (38 to 59) | 31 (30 to 31) | 0 (0 to 0) | 0 (0 to 0) | 2.20 (2.20 to 2.36) |
| F2-512v-2region-hetero | final-uring-conn | 792,739 (785,922 to 802,255) | 318,360 (317,463 to 322,653) | 40 (36 to 54) | 31 (30 to 31) | 0 (0 to 0) | 0 (0 to 0) | 2.78 (2.74 to 2.91) |
| F5-512v-pq-churn | final-epoll | 962,318 (960,389 to 968,565) | 340,529 (329,958 to 344,052) | 33 (33 to 45) | 25 (25 to 25) | 0 (0 to 0) | 0 (0 to 0) | 1.17 (1.13 to 1.19) |
| F5-512v-pq-churn | final-uring | 523,855 (521,796 to 529,790) | 319,020 (318,503 to 324,695) | 34 (30 to 35) | 30 (30 to 30) | 0 (0 to 0) | 0 (0 to 0) | 1.16 (1.13 to 1.17) |
| F5-512v-pq-churn | final-uring-b256 | 361,098 (359,035 to 363,036) | 337,799 (334,552 to 340,248) | 26 (24 to 33) | 31 (31 to 31) | 0 (0 to 0) | 0 (0 to 0) | 1.23 (1.16 to 1.23) |
| F5-512v-pq-churn | orig | n/a | 317,974 (315,256 to 322,903) | 76 (73 to 86) | 203 (200 to 205) | n/a | n/a | 1.32 (1.32 to 1.35) |
| F5-512v-pq-churn | blood-uring | n/a | 292,727 (289,305 to 298,725) | 27 (26 to 31) | 225 (220 to 225) | n/a | n/a | 1.31 (1.27 to 1.32) |
| F5-512v-pq-churn | blood-pool | n/a | 59,103 (58,643 to 59,184) | 31 (29 to 33) | 331 (331 to 332) | n/a | n/a | 1.69 (1.69 to 1.70) |
| F5-512v-pq-churn | final-tokio-local | 1,004,651 (1,004,643 to 1,012,384) | 346,281 (343,395 to 352,362) | 25 (21 to 30) | 26 (25 to 26) | 0 (0 to 0) | 0 (0 to 0) | 1.13 (1.12 to 1.16) |
| F5-512v-pq-churn | final-epoll-join0 | 957,007 (948,301 to 958,755) | 324,572 (310,306 to 327,471) | 34 (27 to 37) | 25 (25 to 25) | 0 (0 to 0) | 0 (0 to 0) | 1.38 (1.34 to 1.38) |
| F5-512v-pq-churn | final-epoll-join1 | 965,887 (961,075 to 971,821) | 336,334 (326,370 to 340,552) | 32 (30 to 37) | 25 (25 to 25) | 0 (0 to 0) | 0 (0 to 0) | 1.16 (1.13 to 1.19) |
| F5-512v-pq-churn | final-epoll-join4 | 962,183 (947,013 to 962,875) | 341,831 (330,794 to 346,192) | 33 (26 to 40) | 25 (25 to 25) | 0 (0 to 0) | 0 (0 to 0) | 1.17 (1.16 to 1.18) |
| F4-512v-skew-15pct | final-epoll | 1,619,288 (1,601,312 to 1,624,932) | 295,054 (287,504 to 303,283) | 382 (238 to 397) | 27 (26 to 27) | 0 (0 to 0) | 0 (0 to 0) | 1.14 (1.10 to 1.16) |
| F4-512v-skew-15pct | final-uring | 1,138,362 (1,136,519 to 1,150,603) | 247,148 (246,208 to 253,632) | 1,249 (988 to 1,283) | 31 (31 to 32) | 0 (0 to 0) | 0 (0 to 0) | 1.09 (1.06 to 1.12) |
| F4-512v-skew-15pct | final-uring-b256 | 356,338 (355,714 to 360,569) | 324,145 (323,680 to 327,579) | 111 (89 to 113) | 33 (33 to 34) | 0 (0 to 0) | 0 (0 to 0) | 1.16 (1.11 to 1.24) |
| F4-512v-skew-15pct | orig | n/a | 268,904 (268,735 to 271,147) | 2,575 (2,019 to 2,762) | 159 (158 to 160) | n/a | n/a | 1.13 (1.06 to 1.14) |
| F4-512v-skew-15pct | blood-uring | n/a | 266,448 (266,183 to 275,049) | 222 (155 to 480) | 173 (172 to 173) | n/a | n/a | 1.10 (1.10 to 1.12) |
| F4-512v-skew-15pct | blood-pool | n/a | 55,339 (55,184 to 55,522) | 112 (109 to 114) | 215 (214 to 215) | n/a | n/a | 1.20 (1.19 to 1.21) |
| F4-512v-skew-15pct | final-tokio-local | 1,649,646 (1,643,297 to 1,662,315) | 301,629 (299,981 to 302,610) | 284 (271 to 434) | 28 (27 to 28) | 0 (0 to 0) | 0 (0 to 0) | 1.16 (1.12 to 1.22) |
| F4-512v-skew-15pct | final-epoll-contiguous | 1,643,277 (1,634,076 to 1,645,221) | 300,624 (296,118 to 309,507) | 51 (50 to 54) | 26 (26 to 27) | 57 (19 to 127) | 0 (0 to 0) | 4.63 (4.38 to 5.22) |
| F4-512v-skew-15pct | final-epoll-striped | 1,619,941 (1,617,209 to 1,633,862) | 292,090 (286,975 to 296,488) | 79 (76 to 80) | 27 (26 to 27) | 0 (0 to 0) | 0 (0 to 0) | 1.21 (1.17 to 1.29) |
| F4-512v-skew-15pct | final-uring-contiguous | 1,212,172 (1,199,692 to 1,227,077) | 258,449 (250,605 to 258,715) | 79 (73 to 106) | 34 (33 to 34) | 0 (0 to 0) | 0 (0 to 0) | 8.02 (7.99 to 8.33) |
| F4-512v-skew-15pct | final-uring-striped | 1,147,565 (1,147,246 to 1,155,232) | 244,679 (241,539 to 244,802) | 481 (382 to 639) | 31 (31 to 32) | 0 (0 to 0) | 0 (0 to 0) | 1.11 (1.10 to 1.16) |
| F1-256v-hetero | final-epoll | 647,728 (639,370 to 651,320) | 214,323 (208,858 to 214,844) | 21 (8 to 26) | 15 (15 to 15) | 0 (0 to 0) | 0 (0 to 0) | 2.39 (2.20 to 2.47) |
| F1-256v-hetero | final-uring | 438,494 (425,066 to 442,705) | 209,416 (206,888 to 209,786) | 21 (20 to 30) | 20 (20 to 20) | 0 (0 to 0) | 0 (0 to 0) | 2.95 (2.69 to 3.15) |
| F1-256v-hetero | final-uring-b256 | 226,983 (225,695 to 227,376) | 219,416 (218,152 to 220,270) | 17 (10 to 19) | 21 (21 to 22) | 0 (0 to 0) | 0 (0 to 0) | 1.81 (1.77 to 1.88) |
| F1-256v-hetero | orig | n/a | 244,179 (241,991 to 246,604) | 32 (25 to 38) | 80 (79 to 86) | n/a | n/a | 2.63 (2.60 to 2.74) |
| F1-256v-hetero | blood-uring | n/a | 219,898 (217,673 to 220,556) | 26 (25 to 27) | 86 (86 to 91) | n/a | n/a | 2.20 (2.07 to 2.36) |
| F1-256v-hetero | blood-pool | n/a | 58,666 (58,191 to 59,775) | 28 (21 to 29) | 109 (108 to 109) | n/a | n/a | 1.63 (1.59 to 1.66) |
| F1-256v-hetero | final-tokio-local | 688,371 (687,527 to 688,423) | 217,957 (216,913 to 218,381) | 17 (14 to 19) | 16 (16 to 16) | 0 (0 to 0) | 0 (0 to 0) | 2.42 (2.31 to 2.52) |
| F3a-1024v-hetero | final-epoll | 2,200,959 (2,199,560 to 2,214,368) | 453,415 (452,767 to 472,254) | 125 (101 to 145) | 43 (42 to 43) | 0 (0 to 0) | 0 (0 to 0) | 2.51 (2.47 to 2.54) |
| F3a-1024v-hetero | final-uring | 1,259,623 (1,236,173 to 1,269,674) | 376,599 (362,149 to 382,545) | 221 (207 to 221) | 51 (51 to 52) | 0 (0 to 0) | 0 (0 to 0) | 3.09 (3.09 to 3.25) |
| F3a-1024v-hetero | final-uring-b256 | 555,757 (551,096 to 567,865) | 475,279 (469,546 to 488,415) | 91 (76 to 102) | 53 (53 to 53) | 0 (0 to 0) | 0 (0 to 0) | 2.05 (1.96 to 2.09) |
| F3a-1024v-hetero | orig | n/a | 396,296 (394,930 to 398,588) | 432 (403 to 457) | 237 (237 to 237) | n/a | n/a | 2.78 (2.73 to 2.81) |
| F3a-1024v-hetero | blood-uring | n/a | 421,945 (420,435 to 436,097) | 151 (120 to 163) | 247 (240 to 250) | n/a | n/a | 2.69 (2.63 to 2.73) |
| F3a-1024v-hetero | blood-pool | n/a | 59,253 (59,081 to 59,813) | 84 (73 to 86) | 342 (341 to 342) | n/a | n/a | 1.23 (1.23 to 1.24) |
| F3a-1024v-hetero | final-tokio-local | 2,262,314 (2,261,825 to 2,265,522) | 473,638 (469,162 to 479,636) | 73 (55 to 97) | 44 (43 to 44) | 0 (0 to 0) | 0 (0 to 0) | 2.58 (2.46 to 2.68) |
| F3a-1024v-hetero | final-tokio-tasks | n/a | 294,941 (291,065 to 300,035) | 40 (40 to 50) | 75 (74 to 79) | n/a | n/a | 1.04 (1.02 to 1.04) |
| F3a-1024v-hetero | final-uring-b64 | 588,055 (583,308 to 589,421) | 466,822 (465,113 to 470,472) | 94 (85 to 111) | 52 (52 to 52) | 0 (0 to 0) | 0 (0 to 0) | 2.24 (2.16 to 2.31) |
| F3a-1024v-hetero | final-uring-conn | 1,383,879 (1,361,208 to 1,393,963) | 404,792 (404,669 to 412,549) | 149 (142 to 155) | 51 (51 to 51) | 0 (0 to 0) | 0 (0 to 0) | 2.91 (2.81 to 2.95) |
| F3c-2048v-hetero | final-epoll | 3,394,544 (3,381,770 to 3,422,017) | 601,172 (573,290 to 630,186) | 263 (260 to 266) | 76 (76 to 77) | 0 (0 to 0) | 0 (0 to 0) | 1.71 (1.69 to 1.74) |
| F3c-2048v-hetero | final-uring | 1,510,597 (1,509,917 to 1,524,175) | 441,429 (418,404 to 444,225) | 410 (378 to 440) | 93 (93 to 94) | 0 (0 to 0) | 0 (0 to 0) | 2.25 (2.16 to 2.25) |
| F3c-2048v-hetero | final-uring-b256 | 799,239 (792,248 to 818,600) | 627,246 (617,929 to 643,430) | 199 (169 to 211) | 95 (95 to 95) | 0 (0 to 0) | 0 (0 to 0) | 1.55 (1.53 to 1.58) |
| F3c-2048v-hetero | orig | n/a | 456,895 (451,442 to 475,108) | 943 (843 to 1,141) | 466 (465 to 466) | n/a | n/a | 2.01 (1.99 to 2.08) |
| F3c-2048v-hetero | blood-uring | n/a | 521,534 (503,088 to 530,424) | 315 (313 to 324) | 475 (472 to 475) | n/a | n/a | 2.02 (1.94 to 2.06) |
| F3c-2048v-hetero | blood-pool | n/a | 51,479 (51,138 to 51,716) | 103 (102 to 125) | 666 (666 to 667) | n/a | n/a | 1.22 (1.20 to 1.22) |
| F3c-2048v-hetero | final-tokio-local | 3,436,683 (3,430,847 to 3,454,956) | 618,337 (607,027 to 632,473) | 169 (155 to 206) | 78 (77 to 78) | 0 (0 to 0) | 0 (0 to 0) | 1.82 (1.77 to 1.88) |


## Is our own loop at least 7% cheaper in CPU than the same server waiting on tokio?

**No.** server-mio on its own epoll loop used 4.1% more CPU (95% interval: 2.0% more to 6.3% more) than the same server waiting on tokio, over 9 fan-out cases and 3 rounds, at equal delivery (100.00% against 100.00% of the frames). That is the whole server. The shards alone, whose wait is the only difference, used 4.3% more CPU (95% interval: 2.1% more to 6.6% more). These figures are of the programs as they were built. In the blocks with their functions shuffled server-mio used 1.4% more CPU (95% interval: 1.6% less to 4.4% more).

The runtime plan's bar (gate 2, first half) is not met by final-epoll or final-uring. It asks one of our two servers for a mean of 7% less CPU, or a p99 delay 25% lower, with the whole interval below zero. final-epoll: 4.1% more CPU (95% interval: 2.0% more to 6.3% more), p99 delay -13.8% [-46.8, +39.7] not resolved; final-uring: 39.9% more CPU (95% interval: 37.2% more to 42.7% more), p99 delay +8.5% [-29.6, +67.2] not resolved. With two servers and two ways to pass, passing by chance is likelier than one interval says.

The two servers differ in what the shards wait on, and in nothing else: the same shard code, sockets, wake-ups and options (tools/fanout-tokio of the final commit), built with the same flags and with the same versions of all 54 crates that both use (compared on fra-srv, lon-tx, new-aud). The threads that receive from the contributors and those that exchange keys wait as they always did, in both servers. They are part of both totals (1 to 14% of the CPU of these runs), so a saving in the shards looks a little smaller in the total. The question, and the plan's bar, go by the total.

Negative = ours uses less. `yes` or `no` only if the whole interval is on that side of -7%. Left out: pairs with a collapsed or incomplete run, or whose delivery to steady viewers differs by more than 0.5 points.

| ours | CPU against final-tokio-local | at least 7% less? | the same, functions shuffled | CPU of the shards alone | p99 delay | pairs | delivered, ours / tokio |
|---|---|---|---|---|---|---|---|
| final-epoll | +4.1% [+2.0, +6.3] | no | +1.4% [-1.6, +4.4] not resolved | +4.3% [+2.1, +6.6] | -13.8% [-46.8, +39.7] not resolved | 27, 0 left out | 100.00% / 100.00% |
| final-uring | +39.9% [+37.2, +42.7] | no | +37.4% [+33.6, +41.2] | +41.5% [+38.6, +44.4] | +8.5% [-29.6, +67.2] not resolved | 27, 0 left out | 100.00% / 100.00% |
| final-uring-b256 | -8.0% [-9.5, -6.4] | cannot tell | -8.4% [-10.6, -6.2] | -8.2% [-9.8, -6.5] | -16.3% [-42.7, +22.3] not resolved | 27, 0 left out | 100.00% / 100.00% |

| case | final-epoll, ms | final-tokio-local, ms | change | in the shards, % | change of the shards | delivered, % | packets sent | turns | system calls |
|---|---|---|---|---|---|---|---|---|---|
| F1-256v-hetero | 4,523 (4,296 to 4,566) | 4,422 (4,330 to 4,440) | +0.5% [-5.7, +7.2] not resolved | 97 / 97 | +0.6% [-5.8, +7.4] not resolved | 100.00 / 100.00 | 908,949 / 897,844 | 221,308 / 224,907 | 647,728 / 688,371 |
| F2-512v-2region-hetero | 8,543 (8,337 to 8,573) | 8,042 (8,035 to 8,046) | +6.4% [+0.3, +13.0] | 97 / 97 | +6.8% [+0.2, +13.9] | 100.00 / 100.00 | 1,781,548 / 1,776,559 | 358,747 / 367,231 | 1,186,557 / 1,246,103 |
| F3a-1024v-hetero | 14,700 (14,524 to 14,710) | 14,655 (13,568 to 15,075) | +3.6% [-6.4, +14.7] not resolved | 98 / 98 | +3.8% [-6.5, +15.2] not resolved | 100.00 / 100.00 | 3,578,174 / 3,588,937 | 531,527 / 544,629 | 2,200,959 / 2,262,314 |
| F3b-1536v-hetero | 12,957 (12,831 to 13,270) | 12,544 (11,868 to 12,916) | +5.4% [-6.8, +19.1] not resolved | 98 / 98 | +5.5% [-6.8, +19.6] not resolved | 100.00 / 100.00 | 3,113,015 / 3,123,624 | 739,130 / 748,335 | 2,593,955 / 2,629,324 |
| F3c-2048v-hetero | 17,907 (17,472 to 17,966) | 17,009 (16,864 to 17,049) | +5.3% [-0.4, +11.4] not resolved | 99 / 99 | +5.4% [-0.5, +11.7] not resolved | 100.00 / 100.00 | 3,553,265 / 3,559,926 | 796,777 / 800,631 | 3,394,544 / 3,436,683 |
| F3d-1280v-4gbps-cliff | 12,793 (12,783 to 12,923) | 12,306 (11,512 to 12,644) | +6.6% [-3.3, +17.4] not resolved | 98 / 98 | +6.8% [-3.2, +17.9] not resolved | 100.00 / 100.00 | 4,109,226 / 4,094,324 | 646,029 / 677,958 | 2,263,568 / 2,330,870 |
| F4-512v-skew-15pct | 14,835 (14,166 to 14,885) | 14,213 (13,959 to 14,814) | +5.5% [-6.3, +18.8] not resolved | 98 / 98 | +5.6% [-6.4, +19.3] not resolved | 100.00 / 100.00 | 2,838,169 / 2,836,146 | 322,211 / 327,406 | 1,619,288 / 1,649,646 |
| F5-512v-pq-churn | 6,108 (6,011 to 6,264) | 6,103 (5,839 to 6,150) | +0.2% [-7.8, +8.8] not resolved | 87 / 87 | +0.1% [-8.6, +9.7] not resolved | 100.00 / 100.00 | 1,598,213 / 1,598,814 | 362,493 / 367,904 | 962,318 / 1,004,651 |
| F6-16c-512v-lossy-m2m | 8,104 (8,003 to 8,388) | 7,957 (7,947 to 8,221) | +3.7% [-5.3, +13.5] not resolved | 93 / 93 | +4.1% [-5.2, +14.4] not resolved | 100.00 / 100.00 | 1,680,882 / 1,681,985 | 397,499 / 400,556 | 1,075,874 / 1,142,550 |


## Why is the p95 delay of one task per viewer lower?

final-tokio-tasks is server-tokio, one task per viewer. The runtime plan saw its p95 delay 34 to 42% below our shards', for up to 30% more CPU, on loopback with four shards. `behind`: how long after the first viewer of its stream a viewer had the frame; `last`: the same for the last one.

### F7-512v-clean-p95

No loss, the near host only, 8 streams to 64 viewers each. Not in any average above.

| server | p50 ms | p95 ms | p99 ms | behind, p50 | behind, p95 | last, p50 | last, p95 | CPU ms | voluntary switches | involuntary | runs that count |
|---|---|---|---|---|---|---|---|---|---|---|---|
| final-epoll | 0.30 (0.29 to 0.30) | 0.67 (0.65 to 0.73) | 1.40 (1.31 to 1.43) | 0.53 (0.51 to 0.55) | 1.10 (1.10 to 1.17) | 1.20 (1.18 to 1.21) | 2.13 (2.02 to 2.16) | 6,029 (5,995 to 6,063) | 338,261 (331,322 to 340,757) | 61 (54 to 84) | 3 of 3 |
| final-epoll-pin | 0.30 (0.30 to 0.31) | 0.66 (0.66 to 0.74) | 1.34 (1.24 to 1.55) | 0.53 (0.52 to 0.55) | 1.13 (1.09 to 1.14) | 1.19 (1.16 to 1.21) | 2.02 (2.01 to 2.16) | 5,284 (5,278 to 5,343) | 327,517 (325,248 to 330,989) | 89 (86 to 97) | 3 of 3 |
| final-tokio-local | 0.29 (0.29 to 0.31) | 0.74 (0.69 to 0.77) | 1.51 (1.37 to 1.57) | 0.54 (0.54 to 0.55) | 1.11 (1.11 to 1.20) | 1.19 (1.17 to 1.25) | 2.21 (2.15 to 2.23) | 5,620 (5,411 to 5,710) | 337,148 (329,047 to 342,657) | 46 (42 to 68) | 3 of 3 |
| final-tokio-tasks | 0.36 (0.36 to 0.38) | 0.75 (0.73 to 0.75) | 1.38 (1.29 to 1.46) | 0.55 (0.54 to 0.55) | 1.12 (1.11 to 1.14) | 1.20 (1.19 to 1.21) | 2.05 (1.95 to 2.10) | 7,475 (7,474 to 7,501) | 248,301 (239,245 to 253,842) | 13 (11 to 17) | 3 of 3 |

| comparison | p95 delay | last viewer, p95 | CPU |
|---|---|---|---|
| final-tokio-tasks against final-epoll | +8.9% [-2.4, +21.4] not resolved | -3.3% [-8.7, +2.5] not resolved | +24.1% [+21.5, +26.8] |
| final-tokio-local against final-epoll | +6.9% [-1.8, +16.4] not resolved | +4.6% [-2.0, +11.7] not resolved | -7.5% [-12.3, -2.4] |
| final-epoll-pin against final-epoll | -0.1% [-15.8, +18.5] not resolved | -1.7% [-13.0, +11.0] not resolved | -12.1% [-14.4, -9.7] |
| final-tokio-tasks against final-epoll-pin | +9.0% [-2.6, +22.0] not resolved | -1.6% [-13.3, +11.7] not resolved | +41.2% [+37.9, +44.4] |

One task per viewer against our shards: +8.9% [-2.4, +21.4] not resolved. This run does not show it to be lower, so it cannot tell a reason either.

### F3a-1024v-hetero

Is it lower in a case like the lab's others? With loss and a far host, repairs are part of these delays, so this case cannot tell a reason.

| server | p50 ms | p95 ms | p99 ms | behind, p50 | behind, p95 | last, p50 | last, p95 | CPU ms | voluntary switches | involuntary | runs that count |
|---|---|---|---|---|---|---|---|---|---|---|---|
| final-epoll | 0.64 (0.63 to 0.64) | 2.54 (2.52 to 2.62) | 12.78 (4.78 to 35.92) | 3.08 (1.22 to 4.28) | 6.49 (6.25 to 6.51) | 9.13 (8.47 to 9.19) | 90.94 (90.83 to 92.30) | 14,700 (14,524 to 14,710) | 453,415 (452,767 to 472,254) | 125 (101 to 145) | 3 of 3 |
| final-tokio-local | 0.63 (0.61 to 0.64) | 2.65 (2.42 to 2.73) | 35.37 (4.92 to 39.42) | 3.23 (1.49 to 4.29) | 6.57 (6.45 to 6.75) | 8.86 (8.76 to 10.46) | 91.16 (91.01 to 91.99) | 14,655 (13,568 to 15,075) | 473,638 (469,162 to 479,636) | 73 (55 to 97) | 3 of 3 |
| final-tokio-tasks | 0.92 (0.92 to 0.93) | 1.71 (1.70 to 1.72) | 36.29 (2.73 to 36.92) | 1.52 (1.27 to 1.79) | 5.90 (5.84 to 5.92) | 7.61 (6.31 to 7.70) | 88.91 (88.30 to 90.90) | 19,244 (19,097 to 19,277) | 294,941 (291,065 to 300,035) | 40 (40 to 50) | 3 of 3 |

| comparison | p95 delay | last viewer, p95 | CPU |
|---|---|---|---|
| final-tokio-tasks against final-epoll | -33.3% [-37.3, -29.0] | -2.2% [-3.3, -1.1] | +31.1% [+26.1, +36.4] |
| final-tokio-local against final-epoll | +1.5% [-7.8, +11.7] not resolved | +0.0% [-0.7, +0.8] not resolved | -1.5% [-9.1, +6.7] not resolved |

One task per viewer against our shards: p95 delay -33.3% [-37.3, -29.0], CPU +31.1% [+26.1, +36.4].


## Does the order of the functions change the answer?

Two blocks of three ran the programs in the order the build gave them, the third with their functions shuffled, every engine of a block the same way. The tables of the cases, above, take both together. `As built` is what the summary quotes: it holds for these builds, whose functions have one order each; another build of the same source has another. `Shuffled minus built`: inside each case, then over the cases. One in twenty is resolved by chance, and one that is not may still be there: its interval says how large.

| comparison | as built | shuffled | shuffled minus built |
|---|---|---|---|
| wan: final-epoll against orig | -16.1% [-18.9, -13.1], 24 pairs | -17.4% [-21.4, -13.2], 12 pairs | -1.6% [-7.9, +5.2] not resolved |
| wan: final-uring against orig | -14.4% [-17.6, -11.1], 24 pairs | -17.8% [-22.1, -13.3], 12 pairs | -4.0% [-9.9, +2.3] not resolved |
| wan: final-epoll against blood | -15.1% [-19.1, -10.8], 24 pairs | -15.7% [-21.4, -9.6], 12 pairs | -0.8% [-9.5, +8.7] not resolved |
| wan: final-uring against blood | -13.4% [-16.2, -10.4], 24 pairs | -16.2% [-20.0, -12.2], 12 pairs | -3.2% [-8.7, +2.5] not resolved |
| wan: final-uring against final-epoll | +2.0% [-1.1, +5.2] not resolved, 24 pairs | -0.5% [-4.8, +3.9] not resolved, 12 pairs | -2.5% [-8.1, +3.4] not resolved |
| wan: orig against blood | +1.2% [-3.1, +5.6] not resolved, 24 pairs | +2.0% [-4.0, +8.4] not resolved, 12 pairs | +0.8% [-5.9, +8.0] not resolved |
| fanout: final-epoll against orig | -34.2% [-35.4, -32.9], 18 pairs | -35.0% [-36.7, -33.2], 9 pairs | -1.3% [-3.9, +1.4] not resolved |
| fanout: final-uring against orig | -11.5% [-12.8, -10.3], 18 pairs | -11.9% [-13.7, -10.2], 9 pairs | -0.5% [-3.5, +2.7] not resolved |
| fanout: final-uring-b256 against orig | -41.8% [-42.9, -40.7], 18 pairs | -41.3% [-42.8, -39.7], 9 pairs | +0.9% [-2.8, +4.7] not resolved |
| fanout: final-epoll against blood-uring | -16.4% [-17.6, -15.1], 18 pairs | -18.2% [-20.0, -16.5], 9 pairs | -2.2% [-4.3, -0.1] |
| fanout: final-uring against blood-uring | +12.3% [+10.5, +14.2], 18 pairs | +10.8% [+8.2, +13.4], 9 pairs | -1.4% [-3.2, +0.5] not resolved |
| fanout: final-uring-b256 against blood-uring | -26.1% [-27.1, -25.1], 18 pairs | -26.1% [-27.5, -24.7], 9 pairs | -0.1% [-2.0, +1.9] not resolved |
| fanout: final-epoll against blood-pool | -28.4% [-29.0, -27.8], 18 pairs | -29.2% [-30.1, -28.4], 9 pairs | -1.1% [-2.7, +0.4] not resolved |
| fanout: final-uring against blood-pool | -3.8% [-5.1, -2.5], 18 pairs | -4.1% [-6.0, -2.2], 9 pairs | -0.3% [-3.0, +2.4] not resolved |
| fanout: final-uring against final-epoll | +34.4% [+32.4, +36.4], 18 pairs | +35.5% [+32.7, +38.3], 9 pairs | +0.8% [-1.7, +3.4] not resolved |
| fanout: final-uring-b256 against final-epoll | -11.6% [-12.8, -10.3], 18 pairs | -9.6% [-11.5, -7.8], 9 pairs | +2.2% [-0.5, +5.0] not resolved |
| fanout: final-uring-b256 against final-uring | -34.2% [-35.0, -33.3], 18 pairs | -33.3% [-34.5, -32.1], 9 pairs | +1.3% [-1.3, +4.1] not resolved |
| fanout: final-epoll against final-tokio-local | +4.1% [+2.0, +6.3], 18 pairs | +1.4% [-1.6, +4.4] not resolved, 9 pairs | -2.6% [-5.9, +0.7] not resolved |
| fanout: final-uring against final-tokio-local | +39.9% [+37.2, +42.7], 18 pairs | +37.4% [+33.6, +41.2], 9 pairs | -1.8% [-4.7, +1.1] not resolved |

**The order of the functions moves: fanout: final-epoll against blood-uring. For the programs as they are built, go by the first column.**


## One option at a time

Change against the same engine with its default, in the same blocks. Each spread is averaged with the typical one of all options.

| question | case | variant | CPU | p99 delay | join p99 | send errors |
|---|---|---|---|---|---|---|
| Pause for a batch of sends (--uring-batch-kb): 64 against 0 | all 3 fanout cases | final-uring-b64 | -30.2% [-31.7, -28.7] | +45.7% [-63.8, +486.9] not resolved |  |  |
| Pause for a batch of sends (--uring-batch-kb): 64 against 0 | F2-512v-2region-hetero | final-uring-b64 | -30.5% [-33.7, -27.1] | +130.8% [-89.7, +5064.8] not resolved |  | 0 (0 to 0) |
| Pause for a batch of sends (--uring-batch-kb): 64 against 0 | F3a-1024v-hetero | final-uring-b64 | -34.4% [-38.2, -30.5] | +64.3% [-68.0, +743.6] not resolved |  | 0 (0 to 0) |
| Pause for a batch of sends (--uring-batch-kb): 64 against 0 | F3d-1280v-4gbps-cliff | final-uring-b64 | -25.5% [-29.4, -21.4] | -18.4% [-65.0, +90.2] not resolved |  | 0 (0 to 0) |
| Connected against shared ring sockets (--uring-sock) | F2-512v-2region-hetero | final-uring-conn | -10.9% [-15.1, -6.4] | +60.5% [-75.3, +942.7] not resolved |  | 0 (0 to 0) |
| Connected against shared ring sockets (--uring-sock) | F3a-1024v-hetero | final-uring-conn | -10.3% [-15.5, -4.7] | +72.8% [-63.9, +727.6] not resolved |  | 0 (0 to 0) |
| Shard assignment on the skewed case: split (default) is the base | F4-512v-skew-15pct | final-epoll-contiguous | -28.0% [-36.0, -18.9] | +86.9% [-23.8, +358.8] not resolved |  | 57 (19 to 127) |
| Shard assignment on the skewed case: split (default) is the base | F4-512v-skew-15pct | final-epoll-striped | -16.3% [-22.6, -9.6] | +1.4% [-56.4, +135.8] not resolved |  | 0 (0 to 0) |
| Shard assignment on the skewed case: split (default) is the base | F4-512v-skew-15pct | final-uring-contiguous | -18.8% [-22.2, -15.4] | +423.5% [+118.4, +1155.0] |  | 0 (0 to 0) |
| Shard assignment on the skewed case: split (default) is the base | F4-512v-skew-15pct | final-uring-striped | -7.9% [-14.8, -0.5] | +2.7% [-55.9, +139.4] not resolved |  | 0 (0 to 0) |
| Join threads under churn (--join-workers): 2 (default) is the base | F5-512v-pq-churn | final-epoll-join0 | -4.7% [-8.3, -0.9] | -0.2% [-57.1, +132.2] not resolved | +0.0% [-0.4, +0.4] not resolved | 0 (0 to 0) |
| Join threads under churn (--join-workers): 2 (default) is the base | F5-512v-pq-churn | final-epoll-join1 | +0.5% [-4.5, +5.7] not resolved | +57.9% [-64.2, +596.5] not resolved | +0.5% [-0.7, +1.6] not resolved | 0 (0 to 0) |
| Join threads under churn (--join-workers): 2 (default) is the base | F5-512v-pq-churn | final-epoll-join4 | +0.8% [-5.6, +7.6] not resolved | -1.0% [-57.6, +131.1] not resolved | +0.0% [-0.5, +0.6] not resolved | 0 (0 to 0) |


## Engine::turn on epoll and on io_uring, one thread per end, 127.0.0.1

On fra-srv. `service` is the older drive-it-yourself loop on epoll. A run that did not deliver everything is counted under `short` and left out.

| sessions | loop | CPU ms, both ends | against epoll | tx ns/datagram | rx ns/datagram | tx calls | rx calls | p50 us | p99 us | p99 against epoll | short |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | epoll | 26.2 (25.2 to 27.2) |  | 8,977 (8,229 to 9,139) | 9,523 (9,253 to 10,131) | 1,212 (1,211 to 1,213) | 1,231 (1,228 to 1,234) | 58 (55 to 74) | 94 (82 to 103) |  | 0 |
| 1 | service | 26.7 (25.4 to 28.8) | +3.2% [-1.0, +7.6] not resolved | 8,978 (8,277 to 10,116) | 9,865 (9,480 to 10,254) | 1,212 (1,211 to 1,212) | 1,232 (1,231 to 1,233) | 59 (57 to 75) | 100 (90 to 118) | +8.2% [-5.3, +23.6] not resolved | 0 |
| 1 | uring | 27.2 (25.9 to 30.1) | +5.0% [+1.8, +8.4] | 9,168 (8,690 to 10,189) | 10,027 (9,608 to 10,974) | 618 (618 to 619) | 644 (641 to 645) | 61 (53 to 63) | 100 (89 to 135) | +13.6% [-2.6, +32.5] not resolved | 0 |
| 64 | epoll | 148.8 (143.1 to 192.6) |  | 701 (675 to 973) | 935 (901 to 1,152) | 10,430 (9,456 to 25,923) | 3,014 (2,899 to 3,069) | 185 (181 to 263) | 520 (448 to 628) |  | 0 |
| 64 | service | 153.9 (143.4 to 186.7) | +6.3% [-9.1, +24.2] not resolved | 737 (685 to 936) | 960 (897 to 1,123) | 12,178 (9,256 to 26,303) | 3,064 (2,885 to 3,239) | 215 (184 to 243) | 570 (530 to 645) | +9.6% [-4.6, +25.8] not resolved | 0 |
| 64 | uring | 161.2 (157.8 to 219.1) | +18.5% [-2.6, +44.0] not resolved | 736 (716 to 1,040) | 1,045 (1,021 to 1,376) | 5,522 (5,177 to 13,883) | 2,462 (2,383 to 2,644) | 227 (223 to 296) | 568 (481 to 583) | +2.8% [-11.5, +19.4] not resolved | 0 |
| 512 | epoll | 809.8 (791.0 to 996.0) |  | 910 (889 to 1,135) | 1,031 (1,003 to 1,253) | 178,726 (156,557 to 210,191) | 8,064 (6,992 to 8,889) | 1,460 (1,371 to 1,873) | 10,444 (9,774 to 11,612) |  | 0 |
| 512 | service | 799.6 (782.9 to 941.3) | -3.4% [-13.7, +8.0] not resolved | 916 (904 to 1,074) | 1,001 (979 to 1,182) | 176,243 (163,145 to 198,985) | 7,449 (6,879 to 7,841) | 1,403 (1,295 to 1,630) | 10,967 (10,205 to 11,491) | +2.9% [-5.1, +11.5] not resolved | 0 |
| 512 | uring | 882.5 (858.0 to 1,041) | +8.3% [-1.6, +19.2] not resolved | 959 (916 to 1,123) | 1,174 (1,135 to 1,379) | 73,923 (65,569 to 98,157) | 7,154 (6,657 to 8,613) | 1,580 (1,561 to 1,969) | 11,169 (10,597 to 13,591) | +10.0% [+2.9, +17.5] | 0 |

One idle session: from send_frame to the frame's first datagram handed to the kernel.

| loop | p50 ns | p99 ns | calls per frame | runs |
|---|---|---|---|---|
| epoll | 12,147 (11,649 to 12,208) | 37,105 (35,442 to 40,261) | 2.00 (2.00 to 2.00) | 7 |
| service | 13,310 (12,669 to 13,460) | 38,318 (37,106 to 41,402) | 2.00 (2.00 to 2.00) | 7 |
| uring | 12,679 (12,129 to 12,788) | 37,697 (35,723 to 38,278) | 1.00 (1.00 to 1.00) | 7 |


## Engine::turn between two nodes, over the network card

lon-tx sends to fra-srv, one thread each. 0 runs gave no result. A run that did not deliver everything is counted under `short` and left out.

| sessions | io | tx CPU ms | against epoll | rx CPU ms | against epoll | tx calls | rx calls | wait p50 us | wait p99 us | p99 against epoll | short |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | epoll | 10.0 (9.6 to 12.0) |  | 15.6 (14.2 to 16.6) |  | 1,210 (1,210 to 1,211) | 1,248 (1,231 to 1,393) | 58 (44 to 69) | 178 (133 to 412) |  | 0 |
| 1 | uring | 11.9 (10.6 to 12.2) | +10.5% [+2.5, +19.2] | 16.0 (15.0 to 16.6) | +2.2% [-4.5, +9.5] not resolved | 616 (615 to 617) | 642 (639 to 735) | 43 (33 to 57) | 134 (130 to 169) | -35.4% [-63.9, +15.7] not resolved | 0 |
| 64 | epoll | 86.5 (84.0 to 90.8) |  | 345.2 (331.7 to 374.8) |  | 8,229 (7,775 to 9,017) | 5,058 (4,742 to 5,544) | 986 (800 to 1,076) | 1,977 (1,786 to 2,190) |  | 0 |
| 64 | uring | 89.4 (84.8 to 100.6) | +4.0% [-4.6, +13.5] not resolved | 296.9 (209.4 to 377.6) | -17.8% [-40.5, +13.6] not resolved | 4,931 (4,699 to 7,115) | 3,342 (3,089 to 3,627) | 1,065 (1,011 to 1,187) | 2,360 (2,080 to 2,994) | +25.1% [-7.2, +68.6] not resolved | 0 |
| 512 | epoll | 446.0 (389.9 to 451.9) |  | 1,583 (1,336 to 1,778) |  | 31,070 (25,769 to 50,844) | 12,198 (10,830 to 13,113) | 7,768 (7,236 to 8,642) | 20,416 (19,946 to 23,409) |  | 0 |
| 512 | uring | 448.8 (445.3 to 487.2) | +7.8% [-5.7, +23.1] not resolved | 2,074 (1,870 to 2,148) | +31.1% [+14.8, +49.7] | 23,050 (22,626 to 36,382) | 5,845 (5,276 to 6,889) | 10,990 (10,153 to 12,287) | 20,419 (18,581 to 23,486) | -0.3% [-8.0, +8.0] not resolved | 0 |

wait: how much longer than the run's fastest fragment a fragment took from send_frame to delivery.


## netsim (12 cases, one thread, no network)

On lon-tx. Random order.

| build | wall ms | against orig | protocol ms | against orig | million instructions | runs |
|---|---|---|---|---|---|---|
| blood | 808.2 (804.6 to 815.1) | +5.2% [+4.8, +5.5] | 513.4 (510.1 to 519.3) | +13.0% [+12.6, +13.5] | 7,319 (7,319 to 7,319) | 15 |
| final-avx2 | 700.7 (694.5 to 705.4) | -8.9% [-9.1, -8.7] | 387.7 (384.1 to 391.4) | -14.7% [-14.9, -14.4] | 5,495 (5,495 to 5,495) | 15 |
| final-instant | 685.2 (680.1 to 691.9) | -10.8% [-11.1, -10.4] | 366.2 (364.0 to 371.7) | -19.3% [-19.6, -18.9] | 5,170 (5,170 to 5,171) | 15 |
| final | 678.3 (674.5 to 683.2) | -11.7% [-12.0, -11.5] | 366.0 (364.1 to 369.6) | -19.5% [-19.8, -19.1] | 4,994 (4,994 to 4,994) | 15 |
| orig | 769.1 (762.6 to 777.3) |  | 454.6 (450.2 to 459.9) |  | 6,322 (6,322 to 6,322) | 15 |

Protocol counters: blood: the same in every run, NOT equal to orig; final-avx2: the same in every run, NOT equal to orig; final-instant: the same in every run, NOT equal to orig; final: the same in every run, NOT equal to orig; orig: the same in every run.


## The receive path, one thread, no network

On lon-tx, pinned to one core. before = 8ebbca02078c, after = 361074ee2905. Median (range) per datagram. Every repetition runs both programs from new pages of memory, every other one with their functions shuffled, in another order each time, so the interval of a change contains where the code happened to lie; the two of a repetition ran one after the other. With 2,048 sessions that place is worth 13 to 14% of the cycles on Zen 5, so 10 repetitions leave about +-14% there; the rows with one session are far tighter.

### Many sessions, cold state (rx_scale)

|  | before, user cycles | after, user cycles | after against before | instructions |
|---|---|---|---|---|
| 1 sessions, 100 bytes | 301.7 (296.5 to 314.2) | 253.9 (245.8 to 268.5) | -16.0% [-17.3, -14.7] | -4.7% |
| 1 sessions, 1316 bytes | 778.0 (754.0 to 823.5) | 749.7 (731.0 to 758.2) | -4.0% [-5.7, -2.3] | -3.9% |
| 128 sessions, 100 bytes | 355.0 (348.6 to 372.6) | 270.2 (266.3 to 274.1) | -24.4% [-25.5, -23.2] | -5.0% |
| 128 sessions, 1316 bytes | 1,420 (1,350 to 1,480) | 1,075 (1,011 to 1,157) | -24.4% [-27.0, -21.6] | -4.2% |
| 2,048 sessions, 100 bytes | 1,039 (865.3 to 1,166) | 532.1 (441.3 to 662.1) | -47.2% [-52.3, -41.6] | -5.0% |
| 2,048 sessions, 1316 bytes | 1,653 (1,591 to 1,699) | 1,307 (1,227 to 1,335) | -21.4% [-23.5, -19.3] | -4.1% |
| all rows, each weighing the same |  |  | -24.1% [-25.4, -22.7] |  |
| the same, repetitions in the built order |  |  | -24.2% [-26.1, -22.3] |  |
| the same, shuffled repetitions |  |  | -23.8% [-26.3, -21.3] |  |

### One session, recorded streams, input in cache (rx_replay)

|  | before, ns | after, ns | after against before |
|---|---|---|---|
| case 0 | 52.8 (52.4 to 54.4) | 50.4 (50.1 to 52.0) | -4.6% [-5.2, -4.0] |
| case 1 | 123.8 (122.2 to 124.5) | 121.0 (119.6 to 121.8) | -2.2% [-2.7, -1.6] |
| case 2 | 123.6 (121.3 to 124.5) | 102.5 (100.7 to 103.8) | -16.8% [-17.6, -16.0] |
| case 3 | 295.1 (293.8 to 297.7) | 290.5 (289.0 to 292.7) | -1.6% [-1.9, -1.3] |
| case 4 | 365.5 (364.8 to 367.6) | 364.5 (363.8 to 365.6) | -0.4% [-0.6, -0.2] |
| case 5 | 354.7 (353.2 to 357.0) | 356.1 (355.3 to 379.6) | +1.1% [-0.4, +2.5] not resolved |
| case 6 | 151.0 (143.3 to 155.9) | 133.7 (127.9 to 138.9) | -11.2% [-12.5, -9.7] |
| case 7 | 91.6 (90.4 to 93.1) | 84.7 (84.0 to 86.9) | -7.2% [-8.1, -6.3] |
| case 8 | 174.3 (173.2 to 177.0) | 171.5 (170.9 to 173.8) | -1.7% [-2.0, -1.3] |
| case 9 | 90.3 (89.7 to 91.3) | 68.4 (67.3 to 69.5) | -24.1% [-24.6, -23.6] |
| all rows, each weighing the same |  |  | -7.2% [-7.4, -7.0] |
| the same, repetitions in the built order |  |  | -7.2% [-7.4, -7.0] |
| the same, shuffled repetitions |  |  | -7.2% [-7.9, -6.6] |


## What the place of the code in memory is worth for a whole program

On new-aud, with nothing else running, 127.0.0.1: one shard and 256 viewers, or one WAN sender and receiver, a core each, 4 at a time. `Built`: the program as it was built, from a new copy of the file every time. `New`: the same with one of its 16 shuffled layouts. These are the two kinds of blocks in the rounds. `One`: as built, always from the same file.

Shuffled against built, taken at the same moment. The programs need not lose the same: what one loses more than another moves their comparison in the shuffled blocks.

| program | moments | CPU | user cycles | user instructions |
|---|---|---|---|---|
| final-tokio-local | 37 | -0.4% [-2.5, +1.8] not resolved | -0.3% [-2.4, +1.9] not resolved | -0.1% [-0.5, +0.3] not resolved |
| wan-final-epoll | 37 | +0.7% [-0.3, +1.7] not resolved | +1.2% [-0.0, +2.4] not resolved | -0.0% [-0.0, +0.0] not resolved |
| final-epoll | 37 | +1.7% [-0.2, +3.7] not resolved | +2.0% [+0.0, +3.9] | +0.1% [-0.1, +0.3] not resolved |
| moves final-epoll against final-tokio-local by |  | +2.1% [-0.8, +5.1] not resolved | +2.2% [-0.7, +5.2] not resolved | +0.2% [-0.3, +0.7] not resolved |

| program |  | runs | spread, one | spread, new | the place of the code | mean of new against one |
|---|---|---|---|---|---|---|
| final-tokio-local | CPU | 111 | 21.01% | 20.82% | 0.00% [0.00, 17.85] | +2.0% [-6.2, +10.9] |
| final-tokio-local | user cycles | 111 | 5.23% | 6.26% | 3.44% [0.00, 6.43] | +2.9% [+0.7, +5.3] |
| final-tokio-local | user instructions | 111 | 0.65% | 0.99% | 0.74% [0.31, 1.14] | +0.2% [-0.1, +0.5] |
| wan-final-epoll | CPU | 111 | 26.53% | 26.11% | 0.00% [0.00, 22.17] | -0.6% [-10.6, +10.4] |
| wan-final-epoll | user cycles | 111 | 3.63% | 3.76% | 0.97% [0.00, 3.40] | +1.5% [-0.0, +3.0] |
| wan-final-epoll | user instructions | 111 | 0.02% | 0.02% | 0.01% [0.00, 0.02] | +0.0% [+0.0, +0.0] |
| final-epoll | CPU | 111 | 18.88% | 20.60% | 8.24% [0.00, 19.69] | +0.4% [-7.1, +8.5] |
| final-epoll | user cycles | 111 | 6.81% | 6.24% | 0.00% [0.00, 4.69] | +1.1% [-1.6, +3.8] |
| final-epoll | user instructions | 111 | 0.92% | 0.68% | 0.00% [0.00, 0.00] | -0.1% [-0.4, +0.3] |

What `new` spreads more than `one` is the place of the code; spreads are standard deviations of one run, the ranges 95% for normal noise, which this is not quite. So few runs see only a large effect: an upper limit near the noise of one run says nothing against a smaller one. The intervals of the rounds do not need this figure, they contain the place. The last column is how lucky or unlucky the one build was, against the average place.


## Interop: one build sends, another receives

| case | sender -> receiver | delivery | p99 ms | problem |
|---|---|---|---|---|
| s6_usuk5g | orig -> final-uring | 100.00% | 0.19 | none |
| s6_usuk5g | final-uring -> orig | 100.00% | 0.17 | none |
| s6_usuk5g | orig -> final-epoll | 99.48% | 0.25 | none |
| s6_usuk5g | final-epoll -> orig | 100.00% | 0.24 | none |
| s6_usuk5g | blood -> final-uring | 100.00% | 0.13 | none |
| s6_usuk5g | final-uring -> blood | 100.00% | 0.27 | none |


## Were the machines quiet?

| node | runs | CPU stolen by the host, s | share of the busy time | UDP datagrams dropped for a full buffer | runs that found a leftover process |
|---|---|---|---|---|---|
| fra-srv | 384 | 0.3 | 0.01% | 0 | 0 |
| lon-tx | 384 | 0.3 | 0.02% | 0 | 0 |
| new-aud | 384 | 0.4 | 0.03% | 1949 | 0 |

384 runs, 0 without a result (each was tried once more).

Seeds: 1149538164. Contributors and viewers of the fan-out cases: final/fanout_bench.

Of the 66 blocks 44 ran the programs as they were built, the others 13 different shuffled layouts, every engine of a block the same one, every run from a new copy of the file.

CPU of a round against the mean of all rounds, every engine together: round 1 +0.4%, round 2 +0.1%, round 3 -0.5%.

