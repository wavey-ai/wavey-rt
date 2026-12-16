# wavey-rt Global Linode Benchmark Report (16 Dec 2026)

All measurements in this directory were collected on dedicated bare-CPU Linode AMD EPYC 7713 instances (`g6-dedicated-4` and `g6-dedicated-8`, `0.0%` CPU steal, `chrony` NTP sync within `0.33 ms`) across two ephemeral labs totaling **$3.02** in Linode compute:

- **Lab 1 (`wrt-20261216a`, `$2.16`, 1.86 h)**: `lon-tx` (`gb-lon`), `lon-rx` (`gb-lon` private VLAN), `new-rx` (`us-east`, real measured RTT `69.9 ms`, `mdev 0.05 ms`). Ran 89 real benchmark cells plus 6 real unmodified 152 Mbit/s 4K transatlantic captures published to [https://wavey.baby/rt-lab/](https://wavey.baby/rt-lab/).
- **Lab 2 (`wrt-global-20261216`, `$0.86`, 0.49 h)**: 4-continent mesh — `lon-tx` (`gb-lon`), `new-rx` (`us-east`, `69.7 ms`), `tok-rx` (`ap-northeast`, `213.8 ms` from London, `144.2 ms` from Newark), and `syd-rx` (`ap-southeast`, `250.3 ms` from London). Ran 28 real-UDP intercontinental tests across 1 ms Opus Custom, 2.5 ms Opus, 48 kHz 24-bit stereo PCM, and 2-hop cut-through 152 Mbit/s 4K relay (`London -> Newark -> Tokyo`).

## Data Files

- `us-uk-and-needletail.csv` — US-UK Atlantic 152 Mbit/s 4K (`lori4k`) and Needletail 81–324 Mbit/s 4K matrix (`wavey-rt`, C `libsrt 1.5.7`, C `librist 0.2.20`, Needletail `raptorq-datagram-fec 0.1.6`).
- `global-4region-mesh.csv` — Global 4-region intercontinental audio (`1 ms Opus`, `2.5 ms Opus`, `24-bit PCM`) and 2-hop cut-through 4K relay (`London -> Newark -> Tokyo`) comparing `wavey-rt` against canonical Needletail RaptorQ.

## Key Conclusions

1. **Contributor Ingest (vs C `libsrt 1.5.7` & C `librist 0.2.20`)**: Across all three tight `1.5× RTT` 5% loss cliffs (real Atlantic 152M 4K @ 105 ms, Needletail 30 ms RTT @ 45 ms, Needletail 250 ms RTT @ 375 ms), `wavey-rt` lost **`0 / 360` frames** (including with AES-128-GCM encryption on the Atlantic), while C `libsrt 1.5.7` lost `231–291 / 360` frames and C `librist 0.2.20` collapsed (`360 / 360` lost). On Needletail Set E (`±5 ms` normal jitter at 161 Mbit/s), `wavey-rt` held `1.71%` overhead versus C `libsrt`'s `52.89%`.
2. **Inter-Mesh 4K Backbone (vs Needletail RaptorQ)**: On 2-hop cut-through 152 Mbit/s 4K (`London -> Newark -> Tokyo`, speed of light `106.9 ms`), `wavey-rt` delivered **`0 / 288` lost** across clean, 1% loss on both hops, and 2% GE burst-4 on both hops — cutting clean p50 from `122.0 ms` to `112.7 ms`, 1%-loss p99 by **`8.6×`** (`253.2 ms` vs `2,174.8 ms`), relay CPU by **`9.3×`** (`0.064` vs `0.598` cores), and edge RX CPU by **`29.4×`** (`0.026` vs `0.765` cores).
3. **Inter-Mesh Ultra-Low-Latency Audio (vs Needletail RaptorQ)**: Across London to Newark, Tokyo, and Sydney on `1 ms Opus Custom`, `2.5 ms Opus`, and `48 kHz 24-bit PCM`, `wavey-rt` (`W=32` sliding-window RLNC) cut repair overhead **`6.2×–6.5×`** (`15–16%` vs `100%`), TX CPU **`5×–6.5×`**, RX CPU **`12×–14×`**, and London->Tokyo GE burst-4 losses **`5.4×`** (`33` vs `179` of `12,000`).
4. **Backbone Promotion**: Based on these results, `wavey-rt` has been promoted into Needletail on feature branch `feat/wavey-rt-backbone` in both `av-mesh` (`src/wavey_rt_backbone.rs`, `--mesh-transport wavey-rt`) and `av-contrib` (`src/wavey_rt_uplink.rs`).
