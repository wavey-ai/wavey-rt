#!/usr/bin/env python3
"""Statistically rigorous interleaved paired real-WAN shootout: Blood vs Rust wavey-rt.

Runs balanced alternating pairs (R/B, B/R, R/B, ...) in the SAME session across 3 dedicated
AMD EPYC Linodes (lon-tx gb-lon, fra-mid eu-central, new-rx us-east), reporting medians,
min-max ranges, paired win counts, and strict VmHWM peak RSS.
"""
from __future__ import annotations

import argparse
import json
import os
import statistics
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import run_blood_vs_rust_lab as base
import run_contended_stress as stress


def run_1hop_ext(
    tx_ip: str, rx_ip: str, label: str, tx_impl: str, rx_impl: str,
    rate_mbps: float, secs: int, latency_ms: int, rtt_ms: int, mode: str,
    encrypt: int, netem: str | None, port: int, gso: int = 0,
    rx_ingress_netem: bool = False, blood_uring: int = 1,
) -> dict:
    if rx_ingress_netem and netem:
        base.clear_netem([tx_ip, rx_ip])
        base.set_rx_ingress_netem(rx_ip, tx_ip, netem)
    else:
        base.set_netem_pairs([(tx_ip, rx_ip)], netem)
    try:
        base.ssh(rx_ip, "pkill -f 'rust_wan|blood_bin' 2>/dev/null || true; rm -f /tmp/rx.out", check=False)
        uring_flag = f" --uring {blood_uring}" if rx_impl == "blood" else ""
        rx_cmd = (
            f"nohup {base.bin_for(rx_impl)} wan-rx --listen 0.0.0.0:{port} "
            f"--rate-mbps {rate_mbps} --secs {secs} --latency-ms {latency_ms} "
            f"--rtt-ms {rtt_ms} --mode {mode} --encrypt {encrypt}{uring_flag} --wait-s {secs + 12} "
            f">/tmp/rx.out 2>&1 </dev/null &"
        )
        base.ssh(rx_ip, rx_cmd)
        time.sleep(0.35)
        tx_cmd = (
            f"{base.bin_for(tx_impl)} wan-tx --dest {rx_ip}:{port} "
            f"--rate-mbps {rate_mbps} --secs {secs} --latency-ms {latency_ms} "
            f"--rtt-ms {rtt_ms} --mode {mode} --encrypt {encrypt} --gso {gso}"
        )
        tx_res = base.ssh(tx_ip, tx_cmd, timeout=secs + 35, check=False)
        for _ in range(35):
            chk = base.ssh(rx_ip, "pgrep -f '[w]an-rx' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
            if chk == "DONE":
                break
            time.sleep(0.25)
        rx_out = base.ssh(rx_ip, "cat /tmp/rx.out", check=False).stdout
        tx_j = base.parse_json_line(tx_res.stdout)
        rx_j = base.parse_json_line(rx_out)
        print(
            f"  [{label:<26} {tx_impl:>5}->{rx_impl:<5}] "
            f"ok={rx_j.get('frames_ok')}/{rx_j.get('frames_total')} bad={rx_j.get('frames_bad')} bs={rx_j.get('bad_stamps', 0)} "
            f"p99={rx_j.get('jit_p99_ms', 0):5.2f}ms "
            f"cpu(tx={tx_j.get('cpu_ms', 0):5.0f} rx={rx_j.get('cpu_ms', 0):5.0f} tot={tx_j.get('cpu_ms', 0) + rx_j.get('cpu_ms', 0):5.0f}ms) "
            f"rss(tx={tx_j.get('rss_mb', 0):4.1f} rx={rx_j.get('rss_mb', 0):4.1f}MB)",
            flush=True,
        )
        return {
            "kind": "1hop", "label": label, "tx_impl": tx_impl, "rx_impl": rx_impl,
            "gso": gso, "blood_uring": blood_uring, "netem": netem or "clean",
            "tx": tx_j, "rx": rx_j,
        }
    finally:
        base.clear_netem([tx_ip, rx_ip])


def run_2hop_ext(
    lon_ip: str, fra_ip: str, new_ip: str, label: str, impl: str,
    rate_mbps: float, secs: int, netem: str | None, encrypt: int = 1,
    gso: int = 0, blood_uring: int = 1,
) -> dict:
    base.set_netem_pairs([(lon_ip, fra_ip), (fra_ip, new_ip)], netem)
    try:
        for ip in (fra_ip, new_ip):
            base.ssh(ip, "pkill -f 'rust_wan|blood_bin' 2>/dev/null || true; rm -f /tmp/rx.out /tmp/relay.out", check=False)
        b = base.bin_for(impl)
        uring_flag = f" --uring {blood_uring}" if impl == "blood" else ""
        base.ssh(new_ip, (
            f"nohup {b} wan-rx --listen 0.0.0.0:9602 --rate-mbps {rate_mbps} --secs {secs} "
            f"--latency-ms 140 --rtt-ms 80 --mode immediate --encrypt {encrypt}{uring_flag} --wait-s {secs + 14} "
            f">/tmp/rx.out 2>&1 </dev/null &"
        ))
        base.ssh(fra_ip, (
            f"nohup {b} wan-relay --listen 0.0.0.0:9601 --dest {new_ip}:9602 --secs {secs} "
            f"--latency-in-ms 40 --latency-out-ms 140 --rtt-in-ms 13 --rtt-out-ms 80 "
            f"--encrypt {encrypt} --gso {gso}{uring_flag} --wait-s {secs + 14} >/tmp/relay.out 2>&1 </dev/null &"
        ))
        time.sleep(0.45)
        tx_res = base.ssh(lon_ip, (
            f"{b} wan-tx --dest {fra_ip}:9601 --rate-mbps {rate_mbps} --secs {secs} "
            f"--latency-ms 40 --rtt-ms 13 --mode immediate --encrypt {encrypt} --gso {gso}"
        ), timeout=secs + 35, check=False)
        for _ in range(45):
            chk = base.ssh(new_ip, "pgrep -f '[w]an-rx' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
            if chk == "DONE":
                break
            time.sleep(0.25)
        relay_out = base.ssh(fra_ip, "cat /tmp/relay.out", check=False).stdout
        rx_out = base.ssh(new_ip, "cat /tmp/rx.out", check=False).stdout
        tx_j, rel_j, rx_j = base.parse_json_line(tx_res.stdout), base.parse_json_line(relay_out), base.parse_json_line(rx_out)
        tot = tx_j.get("cpu_ms", 0) + rel_j.get("cpu_ms", 0) + rx_j.get("cpu_ms", 0)
        print(
            f"  [{label:<26} 2hop={impl:<5}] "
            f"ok={rx_j.get('frames_ok')}/{rx_j.get('frames_total')} bad={rx_j.get('frames_bad')} bs={rx_j.get('bad_stamps', 0)} "
            f"fwd={rel_j.get('forwarded', 0)} p99={rx_j.get('jit_p99_ms', 0):5.2f}ms "
            f"cpu(tx={tx_j.get('cpu_ms', 0):4.0f} rel={rel_j.get('cpu_ms', 0):4.0f} rx={rx_j.get('cpu_ms', 0):4.0f} tot={tot:5.0f}ms) "
            f"rss(rel={rel_j.get('rss_mb', 0):4.1f} rx={rx_j.get('rss_mb', 0):4.1f}MB)",
            flush=True,
        )
        return {
            "kind": "2hop", "label": label, "impl": impl, "gso": gso,
            "blood_uring": blood_uring, "netem": netem or "clean",
            "tx": tx_j, "relay": rel_j, "rx": rx_j,
        }
    finally:
        base.clear_netem([lon_ip, fra_ip, new_ip])


def run_swarm_ext(
    tx_ip: str, groups: list[tuple[str, int, int, int, int]], label: str,
    tx_impl: str, rx_impl: str, workers: int, rate_mbps: float, secs: int,
    netem: str | None, encrypt: int = 1, gso: int = 1, rx_ingress_netem: bool = True,
    blood_uring: int = 1,
) -> dict:
    rx_ips = [g[0] for g in groups]
    all_ips = [tx_ip] + rx_ips
    base.clear_netem(all_ips)
    if netem:
        if rx_ingress_netem:
            for rip in rx_ips:
                base.set_rx_ingress_netem(rip, tx_ip, netem)
        else:
            base.set_netem_pairs([(tx_ip, rip) for rip in rx_ips], netem)
    try:
        for rip in rx_ips:
            base.ssh(rip, "pkill -f 'rust_wan|blood_bin' 2>/dev/null || true; rm -f /tmp/swarm_rx.out", check=False)
        brx = base.bin_for(rx_impl)
        uring_flag = f" --uring {blood_uring}" if rx_impl == "blood" else ""
        for rip, bport, nst, rtt, lat in groups:
            base.ssh(rip, (
                f"nohup {brx} wan-swarm-rx --listen-ip 0.0.0.0 --base-port {bport} "
                f"--streams {nst} --workers {workers} --rate-mbps {rate_mbps} --secs {secs} "
                f"--latency-ms {lat} --rtt-ms {rtt} --mode tsbpd --encrypt {encrypt}{uring_flag} "
                f"--wait-s {secs + 14} >/tmp/swarm_rx.out 2>&1 </dev/null &"
            ))
        time.sleep(0.55)
        dest_arg = ",".join(f"{rip}:{bport}:{nst}:{rtt}:{lat}" for rip, bport, nst, rtt, lat in groups)
        tx_res = base.ssh(tx_ip, (
            f"{base.bin_for(tx_impl)} wan-swarm-tx --dests {dest_arg} --workers {workers} "
            f"--rate-mbps {rate_mbps} --secs {secs} --mode tsbpd --encrypt {encrypt} --gso {gso}"
        ), timeout=secs + 45, check=False)
        for _ in range(50):
            done = True
            for rip in rx_ips:
                chk = base.ssh(rip, "pgrep -f '[w]an-swarm-rx' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
                if chk != "DONE":
                    done = False
            if done:
                break
            time.sleep(0.25)
        rx_list = [base.parse_json_line(base.ssh(rip, "cat /tmp/swarm_rx.out", check=False).stdout) for rip in rx_ips]
        tx_j = base.parse_json_line(tx_res.stdout)
        tot_ok = sum(r.get("frames_ok", 0) for r in rx_list)
        tot_exp = sum(r.get("frames_total", 0) for r in rx_list)
        tot_bad = sum(r.get("frames_bad", 0) for r in rx_list)
        tot_bs = sum(r.get("bad_stamps", 0) for r in rx_list)
        rx_cpu = sum(r.get("cpu_ms", 0) for r in rx_list)
        rx_rss = max((r.get("rss_mb", 0) for r in rx_list), default=0)
        p99 = max((r.get("jit_p99_ms", 0) for r in rx_list), default=0)
        tot_cpu = tx_j.get("cpu_ms", 0) + rx_cpu
        print(
            f"  [{label:<28} {tx_impl:>5}->{rx_impl:<5}] "
            f"ok={tot_ok}/{tot_exp} bad={tot_bad} bs={tot_bs} wire={tx_j.get('wire_mbps', 0):5.1f}M "
            f"p99={p99:5.2f}ms cpu(tx={tx_j.get('cpu_ms', 0):5.0f} rx={rx_cpu:5.0f} tot={tot_cpu:5.0f}ms) "
            f"rss(tx={tx_j.get('rss_mb', 0):4.1f} rx={rx_rss:4.1f}MB)",
            flush=True,
        )
        return {
            "kind": "swarm", "label": label, "tx_impl": tx_impl, "rx_impl": rx_impl,
            "workers": workers, "gso": gso, "blood_uring": blood_uring,
            "netem": netem or "clean", "tx": tx_j, "rxs": rx_list,
        }
    finally:
        base.clear_netem(all_ips)


def run_dual_contrib_ext(
    tx1_ip: str, tx2_ip: str, rx_ip: str, label: str, impl: str,
    workers: int, streams_per_tx: int, rate_mbps: float, secs: int,
    netem: str | None, gso: int = 1, blood_uring: int = 1,
) -> dict:
    all_ips = [tx1_ip, tx2_ip, rx_ip]
    base.clear_netem(all_ips)
    if netem:
        stress.set_rx_ingress_netem_multi(rx_ip, [tx1_ip, tx2_ip], netem)
    try:
        for ip in all_ips:
            base.ssh(ip, "pkill -f 'rust_wan|blood_bin' 2>/dev/null || true; rm -f /tmp/dual_*.out", check=False)
        b = base.bin_for(impl)
        uring_flag = f" --uring {blood_uring}" if impl == "blood" else ""
        total_streams = streams_per_tx * 2
        per_w_tx1 = streams_per_tx // workers
        base.ssh(rx_ip, (
            f"nohup {b} wan-swarm-rx --listen-ip 0.0.0.0 --base-port 9730 "
            f"--streams {total_streams} --workers {workers} --rate-mbps {rate_mbps} --secs {secs} "
            f"--latency-ms 120 --rtt-ms 50 --mode tsbpd --encrypt 1{uring_flag} "
            f"--wait-s {secs + 16} >/tmp/dual_rx.out 2>&1 </dev/null &"
        ))
        time.sleep(0.55)
        cmd1 = (
            f"{b} wan-swarm-tx --dests {rx_ip}:9730:{streams_per_tx}:13:120 --workers {workers} "
            f"--conn-offset 0 --rate-mbps {rate_mbps} --secs {secs} --mode tsbpd --encrypt 1 --gso {gso}"
        )
        cmd2 = (
            f"{b} wan-swarm-tx --dests {rx_ip}:9730:{streams_per_tx}:80:120 --workers {workers} "
            f"--conn-offset {per_w_tx1} --rate-mbps {rate_mbps} --secs {secs} --mode tsbpd --encrypt 1 --gso {gso}"
        )
        key = str(Path.home() / ".ssh/id_ed25519_codex_linode")
        kh = str(base.DATA_DIR / "known_hosts")
        base_ssh = ["ssh", "-i", key, "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=no", "-o", f"UserKnownHostsFile={kh}"]
        p1 = subprocess.Popen(base_ssh + [f"root@{tx1_ip}", cmd1], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        p2 = subprocess.Popen(base_ssh + [f"root@{tx2_ip}", cmd2], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        out1, _ = p1.communicate(timeout=secs + 45)
        out2, _ = p2.communicate(timeout=secs + 45)
        for _ in range(50):
            chk = base.ssh(rx_ip, "pgrep -f '[w]an-swarm-rx' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
            if chk == "DONE":
                break
            time.sleep(0.25)
        tx1_j = base.parse_json_line(out1)
        tx2_j = base.parse_json_line(out2)
        rx_j = base.parse_json_line(base.ssh(rx_ip, "cat /tmp/dual_rx.out", check=False).stdout)
        tx_cpu = tx1_j.get("cpu_ms", 0) + tx2_j.get("cpu_ms", 0)
        tot_cpu = tx_cpu + rx_j.get("cpu_ms", 0)
        print(
            f"  [{label:<28} {impl:>5}->{impl:<5}] "
            f"ok={rx_j.get('frames_ok')}/{rx_j.get('frames_total')} bad={rx_j.get('frames_bad')} bs={rx_j.get('bad_stamps', 0)} "
            f"p99={rx_j.get('jit_p99_ms', 0):5.2f}ms cpu(2xtx={tx_cpu:5.0f} rx={rx_j.get('cpu_ms', 0):5.0f} tot={tot_cpu:5.0f}ms) "
            f"rss(tx={max(tx1_j.get('rss_mb', 0), tx2_j.get('rss_mb', 0)):4.1f} rx={rx_j.get('rss_mb', 0):4.1f}MB)",
            flush=True,
        )
        return {
            "kind": "dual_contrib", "label": label, "impl": impl, "gso": gso,
            "blood_uring": blood_uring, "netem": netem or "clean",
            "tx1": tx1_j, "tx2": tx2_j, "rx": rx_j,
        }
    finally:
        base.clear_netem(all_ips)


def extract_metrics(r: dict) -> dict:
    k = r["kind"]
    if k == "1hop":
        tx_c = r["tx"].get("cpu_ms", 0.0)
        rx_c = r["rx"].get("cpu_ms", 0.0)
        return {
            "tx_cpu": tx_c, "rx_cpu": rx_c, "tot_cpu": tx_c + rx_c,
            "tx_rss": r["tx"].get("rss_mb", 0.0), "rx_rss": r["rx"].get("rss_mb", 0.0),
            "p99": r["rx"].get("jit_p99_ms", 0.0), "bad": r["rx"].get("frames_bad", 0),
        }
    if k == "2hop":
        tx_c = r["tx"].get("cpu_ms", 0.0)
        rel_c = r["relay"].get("cpu_ms", 0.0)
        rx_c = r["rx"].get("cpu_ms", 0.0)
        return {
            "tx_cpu": tx_c, "rx_cpu": rel_c + rx_c, "tot_cpu": tx_c + rel_c + rx_c,
            "tx_rss": r["relay"].get("rss_mb", 0.0), "rx_rss": r["rx"].get("rss_mb", 0.0),
            "p99": r["rx"].get("jit_p99_ms", 0.0), "bad": r["rx"].get("frames_bad", 0),
        }
    if k == "swarm":
        tx_c = r["tx"].get("cpu_ms", 0.0)
        rx_c = sum(x.get("cpu_ms", 0.0) for x in r["rxs"])
        return {
            "tx_cpu": tx_c, "rx_cpu": rx_c, "tot_cpu": tx_c + rx_c,
            "tx_rss": r["tx"].get("rss_mb", 0.0), "rx_rss": max((x.get("rss_mb", 0.0) for x in r["rxs"]), default=0.0),
            "p99": max((x.get("jit_p99_ms", 0.0) for x in r["rxs"]), default=0.0),
            "bad": sum(x.get("frames_bad", 0) for x in r["rxs"]),
        }
    tx_c = r["tx1"].get("cpu_ms", 0.0) + r["tx2"].get("cpu_ms", 0.0)
    rx_c = r["rx"].get("cpu_ms", 0.0)
    return {
        "tx_cpu": tx_c, "rx_cpu": rx_c, "tot_cpu": tx_c + rx_c,
        "tx_rss": max(r["tx1"].get("rss_mb", 0.0), r["tx2"].get("rss_mb", 0.0)),
        "rx_rss": r["rx"].get("rss_mb", 0.0),
        "p99": r["rx"].get("jit_p99_ms", 0.0), "bad": r["rx"].get("frames_bad", 0),
    }


def pct(b: float, r: float) -> float:
    return ((b - r) / r * 100.0) if r > 0 else 0.0


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--tag", default="iter5-shootout")
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--blood-uring", type=int, default=1)
    ap.add_argument(
        "--rust-io", choices=["auto", "uring", "epoll"], default=base.RUST_IO or None,
        help="Datapath of the Rust harness (default: the binary decides, i.e. auto)",
    )
    ap.add_argument("--only", default="", help="Comma-separated case keys to run")
    args = ap.parse_args()

    ips = base.load_ips()
    lon, fra, new = ips["lon-tx"], ips["fra-mid"], ips["new-rx"]
    only = {x.strip() for x in args.only.split(",") if x.strip()}
    bu = args.blood_uring
    base.RUST_IO = args.rust_io or ""

    # Ordered benchmark cases: (key, label, runner_fn(impl))
    cases = [
        ("s1_clean", "EU-Clean-160M-NoGSO", lambda impl: run_1hop_ext(lon, fra, "EU-Clean-160M-NoGSO", impl, impl, 160.0, 8, 30, 13, "immediate", 1, None, 9501, gso=0, blood_uring=bu)),
        ("s1_loss5", "EU-Loss5-Tight-NoGSO", lambda impl: run_1hop_ext(lon, fra, "EU-Loss5-Tight-NoGSO", impl, impl, 80.0, 8, 20, 13, "tsbpd", 1, "loss 5%", 9502, gso=0, blood_uring=bu)),
        ("s2_usuk5", "USUK-Loss5-1.5x-NoGSO", lambda impl: run_1hop_ext(lon, new, "USUK-Loss5-1.5x-NoGSO", impl, impl, 80.0, 8, 100, 65, "tsbpd", 1, "loss 5%", 9504, gso=0, blood_uring=bu)),
        ("s4_relay", "Relay2Hop-80M-2pct", lambda impl: run_2hop_ext(lon, fra, new, "Relay2Hop-80M-2pct", impl, 80.0, 8, "loss 2%", 1, gso=0, blood_uring=bu)),
        ("s6_gso160", "EU-Clean-160M-GSO", lambda impl: run_1hop_ext(lon, fra, "EU-Clean-160M-GSO", impl, impl, 160.0, 8, 30, 13, "immediate", 1, None, 9511, gso=1, blood_uring=bu)),
        ("s6_gso320", "EU-Clean-320M-GSO", lambda impl: run_1hop_ext(lon, fra, "EU-Clean-320M-GSO", impl, impl, 320.0, 6, 30, 13, "immediate", 1, None, 9512, gso=1, blood_uring=bu)),
        ("s6_usuk5g", "USUK-Loss5-GSO-RxIfb", lambda impl: run_1hop_ext(lon, new, "USUK-Loss5-GSO-RxIfb", impl, impl, 80.0, 8, 100, 65, "tsbpd", 1, "loss 5%", 9513, gso=1, rx_ingress_netem=True, blood_uring=bu)),
        ("s7_16cg", "16Contrib-160M-3%-GSO", lambda impl: run_swarm_ext(lon, [(fra, 9710, 16, 13, 60)], "16Contrib-160M-3%-GSO", impl, impl, 4, 10.0, 8, "loss 3%", 1, gso=1, rx_ingress_netem=True, blood_uring=bu)),
        ("s7_16cn", "16Contrib-160M-3%-NoGSO", lambda impl: run_swarm_ext(lon, [(fra, 9710, 16, 13, 60)], "16Contrib-160M-3%-NoGSO", impl, impl, 4, 10.0, 8, "loss 3%", 1, gso=0, rx_ingress_netem=True, blood_uring=bu)),
        ("s8_32dc", "DualCont-32Contrib-320M-5%", lambda impl: run_dual_contrib_ext(lon, new, fra, "DualCont-32Contrib-320M-5%", impl, 4, 16, 10.0, 8, "loss 5%", gso=1, blood_uring=bu)),
        ("s8_64aud", "Stress-64Aud-320M-5%-GSO", lambda impl: run_swarm_ext(lon, [(fra, 9710, 32, 13, 80), (new, 9720, 32, 65, 110)], "Stress-64Aud-320M-5%-GSO", impl, impl, 4, 5.0, 8, "loss 5%", 1, gso=1, rx_ingress_netem=True, blood_uring=bu)),
        ("s8_128aud", "Stress-128Aud-512M-GSO", lambda impl: run_swarm_ext(lon, [(fra, 9710, 64, 13, 80), (new, 9720, 64, 65, 110)], "Stress-128Aud-512M-GSO", impl, impl, 4, 4.0, 6, None, 1, gso=1, rx_ingress_netem=True, blood_uring=bu)),
    ]

    if only:
        cases = [c for c in cases if c[0] in only]

    print(f"=== INTERLEAVED SHOOTOUT ({args.tag}, reps={args.reps}, blood_uring={bu}) | lon={lon} fra={fra} new={new} ===", flush=True)
    all_records = []
    summaries = []

    for key, label, fn in cases:
        print(f"\n--- [{key}] {label} ({args.reps}x interleaved pairs) ---", flush=True)
        r_runs = []
        b_runs = []
        for rep in range(args.reps):
            order = ("rust", "blood") if rep % 2 == 0 else ("blood", "rust")
            for impl in order:
                rec = fn(impl)
                rec["rep"] = rep
                rec["key"] = key
                all_records.append(rec)
                if impl == "rust":
                    r_runs.append(extract_metrics(rec))
                else:
                    b_runs.append(extract_metrics(rec))

        def med(xs: list[float]) -> float:
            return statistics.median(xs)

        rm = {k: med([x[k] for x in r_runs]) for k in ("tx_cpu", "rx_cpu", "tot_cpu", "tx_rss", "rx_rss", "p99")}
        bm = {k: med([x[k] for x in b_runs]) for k in ("tx_cpu", "rx_cpu", "tot_cpu", "tx_rss", "rx_rss", "p99")}
        wins = sum(1 for b, r in zip(b_runs, r_runs) if b["tot_cpu"] < r["tot_cpu"])
        losses = sum(1 for b, r in zip(b_runs, r_runs) if b["tot_cpu"] > r["tot_cpu"])
        ties = args.reps - wins - losses
        summary = {
            "key": key, "label": label, "reps": args.reps,
            "rust_med": rm, "blood_med": bm,
            "delta_tot_pct": pct(bm["tot_cpu"], rm["tot_cpu"]),
            "delta_tx_pct": pct(bm["tx_cpu"], rm["tx_cpu"]),
            "delta_rx_pct": pct(bm["rx_cpu"], rm["rx_cpu"]),
            "delta_rx_rss_pct": pct(bm["rx_rss"], rm["rx_rss"]),
            "delta_tx_rss_pct": pct(bm["tx_rss"], rm["tx_rss"]),
            "paired_wlt": [wins, losses, ties],
            "rust_tot_range": [min(x["tot_cpu"] for x in r_runs), max(x["tot_cpu"] for x in r_runs)],
            "blood_tot_range": [min(x["tot_cpu"] for x in b_runs), max(x["tot_cpu"] for x in b_runs)],
        }
        summaries.append(summary)
        print(
            f"  => MEDIAN [{label}] Blood vs Rust: "
            f"tot {bm['tot_cpu']:.0f} vs {rm['tot_cpu']:.0f}ms ({summary['delta_tot_pct']:+.1f}%, W-L-T={wins}-{losses}-{ties}) | "
            f"TX {bm['tx_cpu']:.0f} vs {rm['tx_cpu']:.0f} ({summary['delta_tx_pct']:+.1f}%) | "
            f"RX {bm['rx_cpu']:.0f} vs {rm['rx_cpu']:.0f} ({summary['delta_rx_pct']:+.1f}%) | "
            f"RSS rx {bm['rx_rss']:.1f} vs {rm['rx_rss']:.1f}MB ({summary['delta_rx_rss_pct']:+.1f}%)",
            flush=True,
        )

    out_path = base.DATA_DIR / f"shootout-{args.tag}.json"
    out_path.write_text(json.dumps({
        "tag": args.tag,
        "reps": args.reps,
        "blood_uring": bu,
        "rust_io": args.rust_io or "auto",
        "timestamp": datetime.now(timezone.utc).isoformat(),
        "nodes": ips,
        "summaries": summaries,
        "raw_runs": all_records,
    }, indent=2))
    print(f"\n=== AGGREGATE SUMMARY ({args.tag}) ===")
    tot_r = sum(s["rust_med"]["tot_cpu"] for s in summaries)
    tot_b = sum(s["blood_med"]["tot_cpu"] for s in summaries)
    tx_r = sum(s["rust_med"]["tx_cpu"] for s in summaries)
    tx_b = sum(s["blood_med"]["tx_cpu"] for s in summaries)
    rx_r = sum(s["rust_med"]["rx_cpu"] for s in summaries)
    rx_b = sum(s["blood_med"]["rx_cpu"] for s in summaries)
    cat_wins = sum(1 for s in summaries if s["delta_tot_pct"] < 0)
    print(f"  Cases won by Blood (median tot CPU): {cat_wins}/{len(summaries)}")
    print(f"  Sum of medians TOT CPU: Blood={tot_b:.0f}ms vs Rust={tot_r:.0f}ms ({pct(tot_b, tot_r):+.2f}%)")
    print(f"  Sum of medians TX  CPU: Blood={tx_b:.0f}ms vs Rust={tx_r:.0f}ms ({pct(tx_b, tx_r):+.2f}%)")
    print(f"  Sum of medians RX  CPU: Blood={rx_b:.0f}ms vs Rust={rx_r:.0f}ms ({pct(rx_b, rx_r):+.2f}%)")
    print(f"  Saved raw JSON -> {out_path}", flush=True)


if __name__ == "__main__":
    main()
