#!/bin/bash
# Counts per datagram for `rx_scale` (Linux, `perf`): instructions, L2 misses,
# fills from memory, dTLB misses that walk the page table, page faults.
#
#   [SESSIONS=.. PAY=.. RING=.. WARM=.. MEAS=.. ...] scripts/rx_scale_perf.sh <rx_scale binary>
#
# Only the measured part of the run is counted (after WARM datagrams per
# session). Event names are those of AMD Zen 3/4/5; set EVENTS for others.
set -euo pipefail
BIN=$1
EVENTS=${EVENTS:-instructions:u,l2_cache_misses_from_dc_misses:u,ls_dmnd_fills_from_sys.mem_io_local:u,l2_dtlb_misses:u,page-faults}
D=$(mktemp -d)
trap 'rm -rf "$D"' EXIT
mkfifo "$D/ctl" "$D/ack"
export PERF_CTL=$D/ctl PERF_ACK=$D/ack
perf stat -x, -o "$D/out" -e "$EVENTS" -D -1 --control "fifo:$D/ctl,$D/ack" -- "$BIN" > "$D/line"
cat "$D/line"
n=$(sed -E 's/.* dgrams=([0-9]+).*/\1/' "$D/line")
awk -F, -v n="$n" '/^[0-9]/{e=$3; sub(/:u$/,"",e); sub(/l2_cache_misses_from_dc_misses/,"L2miss",e); sub(/ls_dmnd_fills_from_sys.mem_io_local/,"DRAM",e); sub(/l2_dtlb_misses/,"dTLBwalk",e); printf "  %s/dgram=%.4g", e, $1/n; if ($5+0 < 99.9) printf "(%s%% counted)", $5} /not (counted|supported)/{printf "  %s=n/a", $3} END{print ""}' "$D/out"
