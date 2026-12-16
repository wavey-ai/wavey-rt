#!/usr/bin/env python3
"""Run the Global 4-Region Intercontinental Mesh Benchmark on Linode:
  London (lon-tx) -> Newark (new-rx) -> Tokyo (tok-rx) [+ Sydney (syd-rx)]

Benchmarks `wavey-rt` (DeliveryMode::Immediate mesh_audio & mesh_video)
head-to-head against canonical Needletail `raptorq-datagram-fec` 0.1.6 across:
  1. 1 ms Opus Custom (80 B @ 1,000 pkt/s) on London->Newark, London->Tokyo, London->Sydney
  2. 2.5 ms Opus (160 B @ 400 pkt/s) on London->Tokyo
  3. 48 kHz 24-bit Stereo Lossless PCM (288 B @ 1,000 pkt/s = 2.304 Mbit/s)
  4. 2-Hop Intercontinental Cut-Through 4K Relay (London -> Newark -> Tokyo, 152 Mbit/s lori4k!)
"""
from __future__ import annotations

import json
import subprocess
import time
from datetime import datetime, timezone
from pathlib import Path

TB_REPO = Path.home() / "wavey.ai/transport-bench-wavey-rt"
LAB_STATE = TB_REPO / "target/lab/global-mesh-lab.json"
KNOWN_HOSTS = TB_REPO / "target/lab/tb-known_hosts"
OUT_DIR = Path.home() / "needletail-data/wrt-global-mesh-20261216"


def ssh(ip: str, cmd: str, timeout: int = 180, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run([
        "ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=accept-new",
        "-o", f"UserKnownHostsFile={KNOWN_HOSTS}", f"root@{ip}", cmd,
    ], check=check, capture_output=True, text=True, timeout=timeout)


def set_netem(ip_a: str, ip_b: str, loss_spec: str | None) -> None:
    for ip, peer in ((ip_a, ip_b), (ip_b, ip_a)):
        ssh(ip, "tc qdisc del dev eth0 root 2>/dev/null || true", check=False)
        if loss_spec:
            ssh(ip, (
                f"tc qdisc add dev eth0 root handle 1: prio bands 3 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 && "
                f"tc qdisc add dev eth0 parent 1:3 handle 30: netem limit 400000 {loss_spec} && "
                f"tc filter add dev eth0 parent 1: protocol ip prio 1 u32 match ip dst {peer}/32 flowid 1:3"
            ))


def clear_all_netem(ips: list[str]) -> None:
    for ip in ips:
        ssh(ip, "tc qdisc del dev eth0 root 2>/dev/null || true", check=False)


def parse_last_json(text: str) -> dict:
    for line in reversed(text.splitlines()):
        line = line.strip()
        if line.startswith("{") and line.endswith("}"):
            try:
                return json.loads(line)
            except Exception:
                pass
    return {"raw": text[-400:]}


def run_audio_case(tx_ip: str, rx_ip: str, label: str, proto: str, profile: str,
                   loss_spec: str | None, rq_repair: int = 1, fec_ppm: int = 0,
                   port: int = 9500, dur_s: int = 12) -> dict:
    print(f"  [AUDIO] {label} ({proto}, {profile})...")
    set_netem(tx_ip, rx_ip, loss_spec)
    try:
        ssh(rx_ip, "pkill -f mesh_bench 2>/dev/null || true; rm -f /tmp/mb_rx.out", check=False)
        ssh(rx_ip, (
            f"nohup /opt/tb/mesh_bench audio-rx --proto {proto} --listen 0.0.0.0:{port} "
            f"--profile {profile} --duration-s {dur_s} --max-recovery-ms 30 --wait-s 8 "
            f">/tmp/mb_rx.out 2>&1 </dev/null &"
        ))
        time.sleep(0.8)
        tx_res = ssh(tx_ip, (
            f"/opt/tb/mesh_bench audio-tx --proto {proto} --dest {rx_ip}:{port} "
            f"--profile {profile} --duration-s {dur_s} --max-recovery-ms 30 "
            f"--rq-repair {rq_repair} --fec-ppm {fec_ppm}"
        ), timeout=dur_s + 30, check=False)
        time.sleep(2.5)
        rx_out = ssh(rx_ip, "cat /tmp/mb_rx.out", check=False).stdout
        tx_j = parse_last_json(tx_res.stdout)
        rx_j = parse_last_json(rx_out)
        print(
            f"    -> lost {rx_j.get('lost')}/{rx_j.get('expected')} ({rx_j.get('loss_pct', 0):.2f}%) "
            f"p50={rx_j.get('p50_ms', 0):.2f}ms p99={rx_j.get('p99_ms', 0):.2f}ms "
            f"ovh={tx_j.get('overhead_pct', 0):.2f}% tx_cpu={tx_j.get('cpu_cores', 0):.4f} rx_cpu={rx_j.get('cpu_cores', 0):.4f}"
        )
        return {"kind": "audio", "label": label, "proto": proto, "profile": profile,
                "loss": loss_spec or "clean", "tx": tx_j, "rx": rx_j}
    finally:
        clear_all_netem([tx_ip, rx_ip])


def run_two_hop_4k(lon_ip: str, new_ip: str, tok_ip: str, label: str, proto: str,
                   loss_spec: str | None, loss_ppm: int, dur_s: int = 12) -> dict:
    print(f"  [2-HOP 4K] {label} ({proto}, London -> Newark -> Tokyo)...")
    # Apply netem symmetrically on Hop 1 (lon<->new) AND Hop 2 (new<->tok)
    for ip in (lon_ip, new_ip, tok_ip):
        ssh(ip, "tc qdisc del dev eth0 root 2>/dev/null || true", check=False)
    if loss_spec:
        for a, b in ((lon_ip, new_ip), (new_ip, tok_ip)):
            for ip, peer in ((a, b), (b, a)):
                # Note: new_ip participates in both hops; install one prio root with two u32 filters!
                pass
        # Install cleanly per host:
        for ip, peers in ((lon_ip, [new_ip]), (new_ip, [lon_ip, tok_ip]), (tok_ip, [new_ip])):
            cmds = [
                "tc qdisc add dev eth0 root handle 1: prio bands 3 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0",
                f"tc qdisc add dev eth0 parent 1:3 handle 30: netem limit 400000 {loss_spec}",
            ]
            for peer in peers:
                cmds.append(f"tc filter add dev eth0 parent 1: protocol ip prio 1 u32 match ip dst {peer}/32 flowid 1:3")
            ssh(ip, " && ".join(cmds))

    try:
        for ip in (new_ip, tok_ip):
            ssh(ip, "pkill -f mesh_bench 2>/dev/null || true; rm -f /tmp/mb_relay.out /tmp/mb_rx.out", check=False)
        # 1. Start Tokyo Edge receiver
        ssh(tok_ip, (
            f"nohup /opt/tb/mesh_bench video-rx --proto {proto} --listen 0.0.0.0:9602 "
            f"--media /opt/tb/media/lori4k --duration-s {dur_s} --latency-ms 300 --wait-s 12 "
            f">/tmp/mb_rx.out 2>&1 </dev/null &"
        ))
        time.sleep(0.8)
        # 2. Start Newark Relay (receives from London on 9601, cut-through forwards to Tokyo 9602)
        ssh(new_ip, (
            f"nohup /opt/tb/mesh_bench relay4k --proto {proto} --listen 0.0.0.0:9601 "
            f"--dest {tok_ip}:9602 --latency-ms 300 --duration-s {dur_s + 6} --loss-ppm {loss_ppm} "
            f">/tmp/mb_relay.out 2>&1 </dev/null &"
        ))
        time.sleep(1.5)
        # 3. Start London Origin sender (152 Mbit/s real 4K lori4k!)
        tx_res = ssh(lon_ip, (
            f"/opt/tb/mesh_bench video-tx --proto {proto} --dest {new_ip}:9601 "
            f"--media /opt/tb/media/lori4k --duration-s {dur_s} --latency-ms 300 --loss-ppm {loss_ppm}"
        ), timeout=dur_s + 40, check=False)
        time.sleep(4.0)
        relay_out = ssh(new_ip, "cat /tmp/mb_relay.out", check=False).stdout
        rx_out = ssh(tok_ip, "cat /tmp/mb_rx.out", check=False).stdout
        tx_j = parse_last_json(tx_res.stdout)
        rel_j = parse_last_json(relay_out)
        rx_j = parse_last_json(rx_out)
        print(
            f"    -> lost {rx_j.get('lost_frames')}/{rx_j.get('expected_frames')} "
            f"p50={rx_j.get('p50_ms', 0):.1f}ms p99={rx_j.get('p99_ms', 0):.1f}ms "
            f"tx_cpu={tx_j.get('cpu_cores', 0):.3f} relay_cpu={rel_j.get('cpu_cores', 0):.3f} rx_cpu={rx_j.get('cpu_cores', 0):.3f}"
        )
        return {"kind": "two_hop_4k", "label": label, "proto": proto,
                "loss": loss_spec or "clean", "tx": tx_j, "relay": rel_j, "rx": rx_j}
    finally:
        clear_all_netem([lon_ip, new_ip, tok_ip])


def main() -> None:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    st = json.loads(LAB_STATE.read_text())
    nodes = st["nodes"]
    lon_ip = nodes["lon-tx"]["public_ipv4"]
    new_ip = nodes["new-rx"]["public_ipv4"]
    tok_ip = nodes["tok-rx"]["public_ipv4"]
    syd_ip = nodes.get("syd-rx", {}).get("public_ipv4")
    all_ips = [ip for ip in (lon_ip, new_ip, tok_ip, syd_ip) if ip]
    print(f"Global 4-Region Mesh: lon={lon_ip} new={new_ip} tok={tok_ip} syd={syd_ip}")

    # Measure real intercontinental RTTs first!
    rtts = {}
    for name, src, dst in [
        ("lon->new", lon_ip, new_ip),
        ("lon->tok", lon_ip, tok_ip),
        ("new->tok", new_ip, tok_ip),
        *( [("lon->syd", lon_ip, syd_ip)] if syd_ip else [] ),
    ]:
        p = ssh(src, f"ping -c 10 -i 0.2 {dst} | tail -1", check=False).stdout.strip()
        rtts[name] = p
        print(f"  RTT {name}: {p}")

    results = []
    # --- Part 1: Real Global Audio (1ms Opus, 2.5ms Opus, 48kHz 24-bit PCM) ---
    audio_plan = [
        ("Opus1ms-LonToNew-clean", lon_ip, new_ip, "opus-1ms", None, 0, 0),
        ("Opus1ms-LonToNew-1pct",  lon_ip, new_ip, "opus-1ms", "loss random 1%", 1, 0),
        ("Opus1ms-LonToTok-clean", lon_ip, tok_ip, "opus-1ms", None, 0, 0),
        ("Opus1ms-LonToTok-1pct",  lon_ip, tok_ip, "opus-1ms", "loss random 1%", 1, 0),
        ("Opus1ms-LonToTok-ge4",   lon_ip, tok_ip, "opus-1ms", "loss gemodel 0.5% 25% 100% 0%", 1, 0),
        ("Opus25ms-LonToTok-1pct", lon_ip, tok_ip, "opus-2.5ms", "loss random 1%", 1, 0),
        ("PCM24-LonToNew-1pct",    lon_ip, new_ip, "pcm-24b", "loss random 1%", 1, 0),
        ("PCM24-LonToTok-1pct",    lon_ip, tok_ip, "pcm-24b", "loss random 1%", 1, 0),
    ]
    if syd_ip:
        audio_plan.append(("Opus1ms-LonToSyd-clean", lon_ip, syd_ip, "opus-1ms", None, 0, 0))
        audio_plan.append(("Opus1ms-LonToSyd-1pct",  lon_ip, syd_ip, "opus-1ms", "loss random 1%", 1, 0))
        audio_plan.append(("PCM24-LonToSyd-1pct",    lon_ip, syd_ip, "pcm-24b", "loss random 1%", 1, 0))

    port = 9500
    for (lbl, src, dst, prof, lspec, rq_r, fppm) in audio_plan:
        for proto in ("wavey-rt", "raptorq"):
            port += 1
            results.append(run_audio_case(src, dst, lbl, proto, prof, lspec, rq_repair=rq_r, fec_ppm=fppm, port=port))

    # --- Part 2: Real 2-Hop Intercontinental Cut-Through 4K Relay (London -> Newark -> Tokyo) ---
    for (lbl, lspec, lppm) in [
        ("2Hop4K-LonNewTok-clean", None, 0),
        ("2Hop4K-LonNewTok-1pct-both", "loss random 1%", 10000),
        ("2Hop4K-LonNewTok-ge4-both", "loss gemodel 0.5% 25% 100% 0%", 20000),
    ]:
        for proto in ("wavey-rt", "raptorq"):
            results.append(run_two_hop_4k(lon_ip, new_ip, tok_ip, lbl, proto, lspec, lppm))

    out = {
        "timestamp": datetime.now(timezone.utc).isoformat(),
        "rtts": rtts,
        "nodes": nodes,
        "results": results,
    }
    (OUT_DIR / "global-mesh-results.json").write_text(json.dumps(out, indent=2) + "\n")
    print(f"Saved {len(results)} global intercontinental mesh results to {OUT_DIR / 'global-mesh-results.json'}")


if __name__ == "__main__":
    main()
