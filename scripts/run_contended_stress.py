#!/usr/bin/env python3
"""Suite 8: Extreme Contended Stress (Dual-Continent 32-Contributor Ingest + 64-Aud 5% Loss + 128-Aud 512M).

The Rust harness picks its datapath itself (io_uring where the kernel allows
it, else epoll). Set WRT_RUST_IO=epoll or WRT_RUST_IO=uring to pin it.
"""
from __future__ import annotations

import json
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from run_blood_vs_rust_lab import (
    DATA_DIR,
    bin_for,
    clear_netem,
    load_ips,
    parse_json_line,
    run_swarm,
    set_rx_ingress_netem,
    ssh,
)


def set_rx_ingress_netem_multi(rx_ip: str, src_ips: list[str], netem_expr: str) -> None:
    clear_netem([rx_ip])
    cmds = [
        "modprobe ifb numifbs=1 2>/dev/null || true",
        "ip link add ifb0 type ifb 2>/dev/null || true",
        "ip link set dev ifb0 up",
        "tc qdisc add dev eth0 handle ffff: ingress",
    ]
    for idx, src_ip in enumerate(src_ips, start=1):
        cmds.append(
            f"tc filter add dev eth0 parent ffff: protocol ip prio {idx} u32 match ip src {src_ip}/32 action mirred egress redirect dev ifb0"
        )
    cmds.append(f"tc qdisc add dev ifb0 root handle 1: netem limit 600000 {netem_expr}")
    ssh(rx_ip, " && ".join(cmds))


def run_dual_contrib(
    tx1_ip: str,
    tx2_ip: str,
    rx_ip: str,
    label: str,
    impl: str,
    workers: int,
    streams_per_tx: int,
    rate_mbps: float,
    secs: int,
    netem: str | None,
    gso: int = 1,
) -> dict:
    """True dual-continent contended ingest: tx1 (London, 13ms) + tx2 (Newark, ~80ms)
    simultaneously push into the SAME 4 worker ports on rx (Frankfurt)!"""
    all_ips = [tx1_ip, tx2_ip, rx_ip]
    clear_netem(all_ips)
    if netem:
        set_rx_ingress_netem_multi(rx_ip, [tx1_ip, tx2_ip], netem)
    try:
        for ip in all_ips:
            ssh(ip, "pkill -f 'rust_wan|blood_bin' 2>/dev/null || true; rm -f /tmp/dual_*.out", check=False)
        b = bin_for(impl)
        total_streams = streams_per_tx * 2
        per_w_tx1 = streams_per_tx // workers
        ssh(rx_ip, (
            f"nohup {b} wan-swarm-rx --listen-ip 0.0.0.0 --base-port 9730 "
            f"--streams {total_streams} --workers {workers} --rate-mbps {rate_mbps} --secs {secs} "
            f"--latency-ms 120 --rtt-ms 50 --mode tsbpd --encrypt 1 "
            f"--wait-s {secs + 16} >/tmp/dual_rx.out 2>&1 </dev/null &"
        ))
        time.sleep(0.55)
        # Launch tx1 (London, conn_offset=0) and tx2 (Newark, conn_offset=per_w_tx1) in parallel!
        cmd1 = (
            f"{b} wan-swarm-tx --dests {rx_ip}:9730:{streams_per_tx}:13:120 --workers {workers} "
            f"--conn-offset 0 --rate-mbps {rate_mbps} --secs {secs} --mode tsbpd --encrypt 1 --gso {gso}"
        )
        cmd2 = (
            f"{b} wan-swarm-tx --dests {rx_ip}:9730:{streams_per_tx}:80:120 --workers {workers} "
            f"--conn-offset {per_w_tx1} --rate-mbps {rate_mbps} --secs {secs} --mode tsbpd --encrypt 1 --gso {gso}"
        )
        key = str(Path.home() / ".ssh/id_ed25519_codex_linode")
        kh = str(DATA_DIR / "known_hosts")
        base_ssh = ["ssh", "-i", key, "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=no", "-o", f"UserKnownHostsFile={kh}"]
        p1 = subprocess.Popen(base_ssh + [f"root@{tx1_ip}", cmd1], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        p2 = subprocess.Popen(base_ssh + [f"root@{tx2_ip}", cmd2], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        out1, _ = p1.communicate(timeout=secs + 40)
        out2, _ = p2.communicate(timeout=secs + 40)
        for _ in range(45):
            chk = ssh(rx_ip, "pgrep -f '[w]an-swarm-rx' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
            if chk == "DONE":
                break
            time.sleep(0.25)
        tx1_j = parse_json_line(out1)
        tx2_j = parse_json_line(out2)
        rx_j = parse_json_line(ssh(rx_ip, "cat /tmp/dual_rx.out", check=False).stdout)
        wire_m = tx1_j.get("wire_mbps", 0) + tx2_j.get("wire_mbps", 0)
        tx_cpu = tx1_j.get("cpu_ms", 0) + tx2_j.get("cpu_ms", 0)
        print(
            f"  [{label:<30} {impl:>5}->{impl:<5}] "
            f"ok={rx_j.get('frames_ok')}/{rx_j.get('frames_total')} bad={rx_j.get('frames_bad')} bs={rx_j.get('bad_stamps')} "
            f"wire={wire_m:5.1f}M fec={rx_j.get('pkts_fec_recovered', 0):>5} "
            f"p99={rx_j.get('jit_p99_ms', 0):5.2f}ms cpu(2xtx={tx_cpu:5.0f} rx={rx_j.get('cpu_ms', 0):5.0f}ms) "
            f"rss(tx={max(tx1_j.get('rss_mb',0), tx2_j.get('rss_mb',0)):4.1f} rx={rx_j.get('rss_mb', 0):4.1f}MB)"
        )
        return {"kind": "dual_contrib", "label": label, "impl": impl, "netem": netem or "clean", "tx1": tx1_j, "tx2": tx2_j, "rx": rx_j}
    finally:
        clear_netem(all_ips)


def main() -> None:
    ips = load_ips()
    lon, fra, new = ips["lon-tx"], ips["fra-mid"], ips["new-rx"]
    print(f"=== SUITE 8: EXTREME CONTENDED STRESS (VmHWM Peak RSS) | lon={lon} fra={fra} new={new} ===")
    results = []

    print("\n--- 8A: True Dual-Continent Contended Ingest (16 London + 16 Newark -> 1 Frankfurt server, 320M, 5% loss, AES-256-GCM) ---")
    for impl in ("rust", "blood"):
        results.append(run_dual_contrib(lon, new, fra, "DualCont-32Contrib-320M-5%", impl, 4, 16, 10.0, 8, "loss 5%", gso=1))

    print("\n--- 8B: 64 Concurrent Encrypted Audience Streams UNDER 5% Dual-Continent Loss (320M, RLNC+ARQ+AES-256-GCM) ---")
    for impl in ("rust", "blood"):
        results.append(run_swarm(lon, [(fra, 9710, 32, 13, 80), (new, 9720, 32, 65, 110)], "Stress-64Aud-320M-5%", impl, impl, 4, 5.0, 8, "loss 5%", 1, gso=1, rx_ingress_netem=True))

    print("\n--- 8C: 128 Concurrent Encrypted Audience Streams @ 512 Mbps (64 Frankfurt + 64 Newark, 4 EPYC cores, AES-256-GCM) ---")
    for impl in ("rust", "blood"):
        results.append(run_swarm(lon, [(fra, 9710, 64, 13, 80), (new, 9720, 64, 65, 110)], "Stress-128Aud-512M", impl, impl, 4, 4.0, 6, None, 1, gso=1, rx_ingress_netem=True))

    out_path = DATA_DIR / "results-iter3-extreme-stress.json"
    out_path.write_text(json.dumps({
        "tag": "iter3-extreme-stress",
        "timestamp": datetime.now(timezone.utc).isoformat(),
        "nodes": ips,
        "cases": results,
    }, indent=2))
    print(f"\nSaved Suite 8 extreme stress JSON -> {out_path}")


if __name__ == "__main__":
    main()
