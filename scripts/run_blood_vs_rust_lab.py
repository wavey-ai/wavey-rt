#!/usr/bin/env python3
"""Head-to-head real-WAN Linode lab runner: wavey-rt (Rust) vs wavey-rt-blood (100% safe Blood).

Runs interleaved Rust vs Blood benchmarks across our 3 dedicated-CPU Linode nodes:
  lon-tx (gb-lon) <-> fra-mid (eu-central, ~12.8 ms) <-> new-rx (us-east, ~65 ms)
with symmetric tc netem impairments (strictly filtered to lab peer IPs, never SSH),
measuring delivery completeness, bad frames, RLNC recovery, jitter/recovery p50/p95/p99,
wire overhead %, process CPU ms, and RSS MB.

The Rust harness picks its datapath itself (io_uring where the kernel allows
it, else epoll). Set WRT_RUST_IO=epoll or WRT_RUST_IO=uring to pin it.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

KEY = Path.home() / ".ssh/id_ed25519_codex_linode"
DATA_DIR = Path(os.environ.get("WRT_LAB_DATA_DIR", str(Path.home() / "needletail-data/wrt-blood-lab-20261223")))
STATE_FILE = DATA_DIR / "lab-state.json"
KH = DATA_DIR / "known_hosts"


def load_ips() -> dict[str, str]:
    st = json.loads(STATE_FILE.read_text())
    return {name: info["public_ipv4"] for name, info in st["nodes"].items()}


def ssh(ip: str, cmd: str, timeout: int = 120, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run(
        [
            "ssh", "-i", str(KEY), "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=no", "-o", f"UserKnownHostsFile={KH}",
            "-o", "ConnectTimeout=10", f"root@{ip}", cmd,
        ],
        check=check, capture_output=True, text=True, timeout=timeout,
    )


def clear_netem(ips: list[str]) -> None:
    for ip in ips:
        ssh(ip, "tc qdisc del dev eth0 root 2>/dev/null || true; tc qdisc del dev eth0 ingress 2>/dev/null || true; tc qdisc del dev ifb0 root 2>/dev/null || true", check=False)


def set_rx_ingress_netem(rx_ip: str, src_ip: str, netem_expr: str) -> None:
    """Applies tc netem strictly on RX ingress via ifb0 so TX-side UDP_SEGMENT GSO
    packets are segmented by the sender NIC BEFORE independent packet loss occurs!"""
    clear_netem([rx_ip])
    cmds = [
        "modprobe ifb numifbs=1 2>/dev/null || true",
        "ip link add ifb0 type ifb 2>/dev/null || true",
        "ip link set dev ifb0 up",
        "tc qdisc add dev eth0 handle ffff: ingress",
        f"tc filter add dev eth0 parent ffff: protocol ip prio 1 u32 match ip src {src_ip}/32 action mirred egress redirect dev ifb0",
        f"tc qdisc add dev ifb0 root handle 1: netem limit 400000 {netem_expr}",
    ]
    ssh(rx_ip, " && ".join(cmds))


def set_netem_pairs(pairs: list[tuple[str, str]], netem_expr: str | None) -> None:
    by_host: dict[str, list[str]] = {}
    for a, b in pairs:
        by_host.setdefault(a, []).append(b)
        by_host.setdefault(b, []).append(a)
    for ip in by_host:
        ssh(ip, "tc qdisc del dev eth0 root 2>/dev/null || true", check=False)
    if not netem_expr:
        return
    for ip, peers in by_host.items():
        cmds = [
            "tc qdisc add dev eth0 root handle 1: prio bands 3 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0",
            f"tc qdisc add dev eth0 parent 1:3 handle 30: netem limit 400000 {netem_expr}",
        ]
        for peer in sorted(set(peers)):
            cmds.append(f"tc filter add dev eth0 parent 1: protocol ip prio 1 u32 match ip dst {peer}/32 flowid 1:3")
        ssh(ip, " && ".join(cmds))


def parse_json_line(text: str) -> dict:
    for line in reversed(text.splitlines()):
        line = line.strip()
        if line.startswith("{") and line.endswith("}"):
            try:
                return json.loads(line)
            except Exception:
                pass
    return {"raw": text[-400:]}


# Datapath of the Rust harness (wan_bench --io). Empty: the binary decides
# (auto: io_uring where the kernel allows it, else epoll; it prints its
# choice on stderr). "epoll" or "uring" pin it for every Rust process of
# the run, through the binary's WAN_BENCH_IO variable, so the command
# lines below stay as they are. Set with WRT_RUST_IO, or --rust-io where a
# script has options.
RUST_IO = os.environ.get("WRT_RUST_IO", "")


def bin_for(impl: str) -> str:
    if impl == "blood":
        return "/opt/wrt/blood_bin"
    if RUST_IO:
        if RUST_IO not in ("auto", "uring", "epoll"):
            raise SystemExit(f"WRT_RUST_IO / --rust-io must be auto, uring or epoll, not {RUST_IO!r}")
        return f"env WAN_BENCH_IO={RUST_IO} /opt/wrt/rust_wan"
    return "/opt/wrt/rust_wan"


def run_1hop(
    tx_ip: str,
    rx_ip: str,
    label: str,
    tx_impl: str,
    rx_impl: str,
    rate_mbps: float,
    secs: int,
    latency_ms: int,
    rtt_ms: int,
    mode: str,
    encrypt: int,
    netem: str | None,
    port: int = 9500,
    gso: int = 0,
    rx_ingress_netem: bool = False,
) -> dict:
    if rx_ingress_netem and netem:
        clear_netem([tx_ip, rx_ip])
        set_rx_ingress_netem(rx_ip, tx_ip, netem)
    else:
        set_netem_pairs([(tx_ip, rx_ip)], netem)
    try:
        ssh(rx_ip, "pkill -f 'rust_wan|blood_bin' 2>/dev/null || true; rm -f /tmp/rx.out", check=False)
        rx_cmd = (
            f"nohup {bin_for(rx_impl)} wan-rx --listen 0.0.0.0:{port} "
            f"--rate-mbps {rate_mbps} --secs {secs} --latency-ms {latency_ms} "
            f"--rtt-ms {rtt_ms} --mode {mode} --encrypt {encrypt} --wait-s {secs + 12} "
            f">/tmp/rx.out 2>&1 </dev/null &"
        )
        ssh(rx_ip, rx_cmd)
        time.sleep(0.35)
        tx_cmd = (
            f"{bin_for(tx_impl)} wan-tx --dest {rx_ip}:{port} "
            f"--rate-mbps {rate_mbps} --secs {secs} --latency-ms {latency_ms} "
            f"--rtt-ms {rtt_ms} --mode {mode} --encrypt {encrypt} --gso {gso}"
        )
        tx_res = ssh(tx_ip, tx_cmd, timeout=secs + 30, check=False)
        # Wait for rx to flush its final JSON line after idle drain.
        for _ in range(30):
            chk = ssh(rx_ip, "pgrep -f '[w]an-rx' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
            if chk == "DONE":
                break
            time.sleep(0.25)
        rx_out = ssh(rx_ip, "cat /tmp/rx.out", check=False).stdout
        tx_j = parse_json_line(tx_res.stdout)
        rx_j = parse_json_line(rx_out)
        print(
            f"  [{label:<26} {tx_impl:>5}->{rx_impl:<5}] "
            f"ok={rx_j.get('frames_ok')}/{rx_j.get('frames_total')} bad={rx_j.get('frames_bad')} "
            f"ovh={tx_j.get('overhead_pct', 0):5.2f}% fec_rec={rx_j.get('pkts_fec_recovered', 0):>5} "
            f"srtt={tx_j.get('srtt_ms', 0):5.1f}ms "
            f"jit p50={rx_j.get('jit_p50_ms', 0):5.2f} p99={rx_j.get('jit_p99_ms', 0):5.2f}ms "
            f"cpu(tx={tx_j.get('cpu_ms', 0):5.0f} rx={rx_j.get('cpu_ms', 0):5.0f}ms) "
            f"rss(tx={tx_j.get('rss_mb', 0):4.1f} rx={rx_j.get('rss_mb', 0):4.1f}MB)"
        )
        return {"kind": "1hop", "label": label, "tx_impl": tx_impl, "rx_impl": rx_impl, "gso": gso, "netem": netem or "clean", "tx": tx_j, "rx": rx_j}
    finally:
        clear_netem([tx_ip, rx_ip])


def run_2hop(
    lon_ip: str,
    fra_ip: str,
    new_ip: str,
    label: str,
    impl: str,
    rate_mbps: float,
    secs: int,
    netem: str | None,
    encrypt: int = 1,
) -> dict:
    set_netem_pairs([(lon_ip, fra_ip), (fra_ip, new_ip)], netem)
    try:
        for ip in (fra_ip, new_ip):
            ssh(ip, "pkill -f 'rust_wan|blood_bin' 2>/dev/null || true; rm -f /tmp/rx.out /tmp/relay.out", check=False)
        b = bin_for(impl)
        ssh(new_ip, (
            f"nohup {b} wan-rx --listen 0.0.0.0:9602 --rate-mbps {rate_mbps} --secs {secs} "
            f"--latency-ms 140 --rtt-ms 80 --mode immediate --encrypt {encrypt} --wait-s {secs + 14} "
            f">/tmp/rx.out 2>&1 </dev/null &"
        ))
        ssh(fra_ip, (
            f"nohup {b} wan-relay --listen 0.0.0.0:9601 --dest {new_ip}:9602 --secs {secs} "
            f"--latency-in-ms 40 --latency-out-ms 140 --rtt-in-ms 13 --rtt-out-ms 80 "
            f"--encrypt {encrypt} --wait-s {secs + 14} >/tmp/relay.out 2>&1 </dev/null &"
        ))
        time.sleep(0.45)
        tx_res = ssh(lon_ip, (
            f"{b} wan-tx --dest {fra_ip}:9601 --rate-mbps {rate_mbps} --secs {secs} "
            f"--latency-ms 40 --rtt-ms 13 --mode immediate --encrypt {encrypt}"
        ), timeout=secs + 35, check=False)
        for _ in range(40):
            chk = ssh(new_ip, "pgrep -f '[w]an-rx' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
            if chk == "DONE":
                break
            time.sleep(0.25)
        relay_out = ssh(fra_ip, "cat /tmp/relay.out", check=False).stdout
        rx_out = ssh(new_ip, "cat /tmp/rx.out", check=False).stdout
        tx_j, rel_j, rx_j = parse_json_line(tx_res.stdout), parse_json_line(relay_out), parse_json_line(rx_out)
        print(
            f"  [{label:<26} 2hop={impl:<5}] "
            f"ok={rx_j.get('frames_ok')}/{rx_j.get('frames_total')} bad={rx_j.get('frames_bad')} "
            f"fwd={rel_j.get('forwarded', 0)} "
            f"jit p50={rx_j.get('jit_p50_ms', 0):5.2f} p99={rx_j.get('jit_p99_ms', 0):5.2f}ms "
            f"cpu(tx={tx_j.get('cpu_ms', 0):4.0f} rel={rel_j.get('cpu_ms', 0):4.0f} rx={rx_j.get('cpu_ms', 0):4.0f}ms)"
        )
        return {"kind": "2hop", "label": label, "impl": impl, "netem": netem or "clean", "tx": tx_j, "relay": rel_j, "rx": rx_j}
    finally:
        clear_netem([lon_ip, fra_ip, new_ip])


def run_fanout4(
    lon_ip: str,
    fra_ip: str,
    new_ip: str,
    label: str,
    tx_impl: str,
    rx_impl: str,
    rate_mbps: float,
    secs: int,
    netem: str | None,
    encrypt: int = 1,
) -> dict:
    """1 TX on London fanning out simultaneously to 4 separate server processes:
       2 servers on Frankfurt (ports 9701, 9702) + 2 servers on Newark (ports 9703, 9704)."""
    set_netem_pairs([(lon_ip, fra_ip), (lon_ip, new_ip)], netem)
    try:
        for ip in (fra_ip, new_ip):
            ssh(ip, "pkill -f 'rust_wan|blood_bin' 2>/dev/null || true; rm -f /tmp/rx_*.out", check=False)
        brx = bin_for(rx_impl)
        # conn_id/peer_id match wan_lab/wan_bench fanout offsets: i=0..3 -> tx(1+2i->2+2i), rx(2+2i->1+2i)
        targets = [
            (fra_ip, 9701, 13, 100, 0),
            (fra_ip, 9702, 13, 100, 1),
            (new_ip, 9703, 65, 100, 2),
            (new_ip, 9704, 65, 100, 3),
        ]
        for ip, port, rtt, lat, idx in targets:
            cid = 2 + idx * 2
            pid = 1 + idx * 2
            ssh(ip, (
                f"nohup {brx} wan-rx --listen 0.0.0.0:{port} --rate-mbps {rate_mbps} --secs {secs} "
                f"--latency-ms {lat} --rtt-ms {rtt} --mode tsbpd --encrypt {encrypt} "
                f"--conn-id {cid} --peer-id {pid} --wait-s {secs + 12} "
                f">/tmp/rx_{port}.out 2>&1 </dev/null &"
            ))
        time.sleep(0.45)
        dest_arg = ",".join(f"{ip}:{port}" for ip, port, _, _, _ in targets)
        tx_res = ssh(lon_ip, (
            f"{bin_for(tx_impl)} wan-tx --dest {dest_arg} --rate-mbps {rate_mbps} --secs {secs} "
            f"--latency-ms 100 --rtt-ms 65 --mode tsbpd --encrypt {encrypt}"
        ), timeout=secs + 35, check=False)
        for _ in range(35):
            c1 = ssh(fra_ip, "pgrep -f '[w]an-rx' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
            c2 = ssh(new_ip, "pgrep -f '[w]an-rx' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
            if c1 == "DONE" and c2 == "DONE":
                break
            time.sleep(0.25)
        rx_list = []
        for ip, port, _, _, _ in targets:
            rx_list.append(parse_json_line(ssh(ip, f"cat /tmp/rx_{port}.out", check=False).stdout))
        tx_j = parse_json_line(tx_res.stdout)
        tot_ok = sum(r.get("frames_ok", 0) for r in rx_list)
        tot_exp = sum(r.get("frames_total", 0) for r in rx_list)
        tot_bad = sum(r.get("frames_bad", 0) for r in rx_list)
        rx_cpu_sum = sum(r.get("cpu_ms", 0) for r in rx_list)
        print(
            f"  [{label:<26} {tx_impl:>5}->4x{rx_impl:<5}] "
            f"ok={tot_ok}/{tot_exp} bad={tot_bad} "
            f"wire={tx_j.get('wire_mbps', 0):6.1f}Mbps ovh={tx_j.get('overhead_pct', 0):5.2f}% "
            f"cpu(tx={tx_j.get('cpu_ms', 0):5.0f} 4xrx={rx_cpu_sum:5.0f}ms)"
        )
        return {"kind": "fanout4", "label": label, "tx_impl": tx_impl, "rx_impl": rx_impl, "netem": netem or "clean", "tx": tx_j, "rxs": rx_list}
    finally:
        clear_netem([lon_ip, fra_ip, new_ip])


def run_swarm(
    tx_ip: str,
    groups: list[tuple[str, int, int, int, int]],
    label: str,
    tx_impl: str,
    rx_impl: str,
    workers: int,
    rate_mbps: float,
    secs: int,
    netem: str | None,
    encrypt: int = 1,
    gso: int = 1,
    rx_ingress_netem: bool = True,
) -> dict:
    """High-concurrency multi-core contended load test (contributors or audience fanout).
    `groups` = list of `(rx_ip, base_port, streams, rtt_ms, lat_ms)`.
    """
    rx_ips = [g[0] for g in groups]
    all_ips = [tx_ip] + rx_ips
    clear_netem(all_ips)
    if netem:
        if rx_ingress_netem:
            for rip in rx_ips:
                set_rx_ingress_netem(rip, tx_ip, netem)
        else:
            set_netem_pairs([(tx_ip, rip) for rip in rx_ips], netem)
    try:
        for rip in rx_ips:
            ssh(rip, "pkill -f 'rust_wan|blood_bin' 2>/dev/null || true; rm -f /tmp/swarm_rx.out", check=False)
        brx = bin_for(rx_impl)
        for rip, bport, nst, rtt, lat in groups:
            ssh(rip, (
                f"nohup {brx} wan-swarm-rx --listen-ip 0.0.0.0 --base-port {bport} "
                f"--streams {nst} --workers {workers} --rate-mbps {rate_mbps} --secs {secs} "
                f"--latency-ms {lat} --rtt-ms {rtt} --mode tsbpd --encrypt {encrypt} "
                f"--wait-s {secs + 14} >/tmp/swarm_rx.out 2>&1 </dev/null &"
            ))
        time.sleep(0.55)
        dest_arg = ",".join(f"{rip}:{bport}:{nst}:{rtt}:{lat}" for rip, bport, nst, rtt, lat in groups)
        tx_res = ssh(tx_ip, (
            f"{bin_for(tx_impl)} wan-swarm-tx --dests {dest_arg} --workers {workers} "
            f"--rate-mbps {rate_mbps} --secs {secs} --mode tsbpd --encrypt {encrypt} --gso {gso}"
        ), timeout=secs + 40, check=False)
        for _ in range(45):
            done = True
            for rip in rx_ips:
                chk = ssh(rip, "pgrep -f '[w]an-swarm-rx' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
                if chk != "DONE":
                    done = False
            if done:
                break
            time.sleep(0.25)
        rx_list = [parse_json_line(ssh(rip, "cat /tmp/swarm_rx.out", check=False).stdout) for rip in rx_ips]
        tx_j = parse_json_line(tx_res.stdout)
        tot_ok = sum(r.get("frames_ok", 0) for r in rx_list)
        tot_exp = sum(r.get("frames_total", 0) for r in rx_list)
        tot_bad = sum(r.get("frames_bad", 0) for r in rx_list)
        tot_bad_s = sum(r.get("bad_stamps", 0) for r in rx_list)
        tot_fec = sum(r.get("pkts_fec_recovered", 0) for r in rx_list)
        rx_cpu = sum(r.get("cpu_ms", 0) for r in rx_list)
        rx_rss = max((r.get("rss_mb", 0) for r in rx_list), default=0)
        p99 = max((r.get("jit_p99_ms", 0) for r in rx_list), default=0)
        print(
            f"  [{label:<28} {tx_impl:>5}->{rx_impl:<5}] "
            f"ok={tot_ok}/{tot_exp} bad={tot_bad} bs={tot_bad_s} "
            f"wire={tx_j.get('wire_mbps', 0):5.1f}M ovh={tx_j.get('overhead_pct', 0):4.2f}% fec={tot_fec:>5} "
            f"p99={p99:5.2f}ms cpu(tx={tx_j.get('cpu_ms', 0):5.0f} rx={rx_cpu:5.0f}ms) "
            f"rss(tx={tx_j.get('rss_mb', 0):4.1f} rx={rx_rss:4.1f}MB)"
        )
        return {
            "kind": "swarm", "label": label, "tx_impl": tx_impl, "rx_impl": rx_impl,
            "workers": workers, "gso": gso, "netem": netem or "clean", "tx": tx_j, "rxs": rx_list,
        }
    finally:
        clear_netem(all_ips)


def main() -> None:
    tag = sys.argv[1] if len(sys.argv) > 1 else "iter0-baseline"
    ips = load_ips()
    lon, fra, new = ips["lon-tx"], ips["fra-mid"], ips["new-rx"]
    print(f"=== LINODE WAN LAB ({tag}) | lon={lon} fra={fra} new={new} ===")

    results = []

    print("\n--- Suite 0: AMD EPYC 7713 Linux x86_64 12-Case 4K netsim (lon-tx) ---")
    r_netsim = ssh(lon, "/opt/wrt/rust_netsim", timeout=120).stdout
    b_netsim = ssh(lon, "/opt/wrt/blood_bin netsim", timeout=120).stdout
    print("  RUST:", [l for l in r_netsim.splitlines() if "TOTAL" in l])
    print("  BLOOD:", [l for l in b_netsim.splitlines() if "TOTAL" in l])

    print("\n--- Suite 1: London -> Frankfurt (~12.8 ms real WAN RTT, AES-256-GCM) ---")
    for impl in ("rust", "blood"):
        results.append(run_1hop(lon, fra, "EU-Clean-160M-Imm", impl, impl, 160.0, 8, 30, 13, "immediate", 1, None, 9501))
    for impl in ("rust", "blood"):
        results.append(run_1hop(lon, fra, "EU-Loss5-Tight20ms", impl, impl, 80.0, 8, 20, 13, "tsbpd", 1, "loss 5%", 9502))
    for impl in ("rust", "blood"):
        results.append(run_1hop(lon, fra, "EU-GE4-160M-Imm", impl, impl, 160.0, 8, 45, 13, "immediate", 1, "loss gemodel 0.5% 25%", 9503))

    print("\n--- Suite 2: London -> Newark (~65 ms real Atlantic RTT, AES-256-GCM) ---")
    for impl in ("rust", "blood"):
        results.append(run_1hop(lon, new, "USUK-Loss5-1.5x-TSBPD", impl, impl, 80.0, 10, 100, 65, "tsbpd", 1, "loss 5%", 9504))
    for impl in ("rust", "blood"):
        results.append(run_1hop(lon, new, "USUK-Loss5-Imm-80M", impl, impl, 80.0, 10, 100, 65, "immediate", 1, "loss 5%", 9505))
    for impl in ("rust", "blood"):
        results.append(run_1hop(lon, new, "USUK-Loss15-1.5x-TSBPD", impl, impl, 80.0, 8, 100, 65, "tsbpd", 1, "loss 15%", 9506))

    print("\n--- Suite 3: Cross-Interop over Lossy Atlantic (5% loss, AES-256-GCM) ---")
    results.append(run_1hop(lon, new, "Interop-5%-Enc", "blood", "rust", 80.0, 8, 100, 65, "tsbpd", 1, "loss 5%", 9507))
    results.append(run_1hop(lon, new, "Interop-5%-Enc", "rust", "blood", 80.0, 8, 100, 65, "tsbpd", 1, "loss 5%", 9508))

    print("\n--- Suite 4: 2-Hop Cut-Through Relay (London -> Frankfurt -> Newark, 2% loss/hop, AES-256-GCM) ---")
    for impl in ("rust", "blood"):
        results.append(run_2hop(lon, fra, new, "Relay2Hop-80M-2pct", impl, 80.0, 8, "loss 2%", 1))

    print("\n--- Suite 5: Multi-Server Fanout (London -> 2x Frankfurt + 2x Newark = 4 servers, 4x40M = 160M, 3% loss, AES-256-GCM) ---")
    results.append(run_fanout4(lon, fra, new, "Fanout4-160M-3pct", "rust", "rust", 40.0, 8, "loss 3%", 1))
    results.append(run_fanout4(lon, fra, new, "Fanout4-160M-3pct", "blood", "blood", 40.0, 8, "loss 3%", 1))
    results.append(run_fanout4(lon, fra, new, "Fanout4-160M-3pct", "blood", "rust", 40.0, 8, "loss 3%", 1))

    print("\n--- Suite 6: Linux UDP GSO (UDP_SEGMENT) Clean + 320M Mezzanine + Rx-Ingress 5% Loss (AES-256-GCM) ---")
    for impl in ("rust", "blood"):
        results.append(run_1hop(lon, fra, "EU-Clean-160M-GSO", impl, impl, 160.0, 8, 30, 13, "immediate", 1, None, 9511, gso=1))
    for impl in ("rust", "blood"):
        results.append(run_1hop(lon, fra, "EU-Clean-320M-GSO", impl, impl, 320.0, 6, 30, 13, "immediate", 1, None, 9512, gso=1))
    for impl in ("rust", "blood"):
        results.append(run_1hop(lon, new, "USUK-Loss5-GSO-RxIfb", impl, impl, 80.0, 8, 100, 65, "tsbpd", 1, "loss 5%", 9513, gso=1, rx_ingress_netem=True))

    print("\n--- Suite 7: High-Concurrency Contended Contributors & Audiences (4 EPYC cores, AES-256-GCM) ---")
    for impl in ("rust", "blood"):
        results.append(run_swarm(lon, [(fra, 9710, 16, 13, 60)], "Contended-16Contrib-160M-3%", impl, impl, 4, 10.0, 8, "loss 3%", 1, gso=1, rx_ingress_netem=True))
    for impl in ("rust", "blood"):
        results.append(run_swarm(lon, [(fra, 9710, 16, 13, 60)], "Contended-16Contrib-NoGSO-3%", impl, impl, 4, 10.0, 8, "loss 3%", 1, gso=0, rx_ingress_netem=True))
    for impl in ("rust", "blood"):
        results.append(run_swarm(lon, [(fra, 9710, 16, 13, 60), (new, 9720, 16, 65, 110)], "Contended-32Audience-256M-3%", impl, impl, 4, 8.0, 8, "loss 3%", 1, gso=1, rx_ingress_netem=True))
    for impl in ("rust", "blood"):
        results.append(run_swarm(lon, [(fra, 9710, 32, 13, 60), (new, 9720, 32, 65, 110)], "Contended-64Audience-320M", impl, impl, 4, 5.0, 6, None, 1, gso=1, rx_ingress_netem=True))
    results.append(run_swarm(lon, [(fra, 9710, 16, 13, 60), (new, 9720, 16, 65, 110)], "Contended-32Aud-Interop-3%", "blood", "rust", 4, 8.0, 8, "loss 3%", 1, gso=1, rx_ingress_netem=True))

    out_path = DATA_DIR / f"results-{tag}.json"
    out_path.write_text(json.dumps({
        "tag": tag,
        "timestamp": datetime.now(timezone.utc).isoformat(),
        "nodes": ips,
        "rust_netsim": r_netsim,
        "blood_netsim": b_netsim,
        "wan_cases": results,
    }, indent=2))
    print(f"\nSaved full raw JSON results -> {out_path}")


if __name__ == "__main__":
    main()
