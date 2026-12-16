#!/usr/bin/env python3
"""Capture real unmodified 152.1 Mbit/s 4K MPEG-TS (lori4k) crossing the real
Atlantic Ocean (lon-tx London -> new-rx Newark, 70 ms RTT, 105 ms 1.5x RTT
budget) over wavey-rt at escalating real Linux tc-netem packet loss levels
(10%, 15%, 20%, 25%, 30%, 35%, 40%, 50%) so https://wavey.baby/rt-lab/ can let
visitors interactively crank loss up and watch how far wavey-rt sustains 4K!
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from pathlib import Path

TB_REPO = Path.home() / "wavey.ai/transport-bench-wavey-rt"
LAB_STATE = TB_REPO / "target/lab/rust-cap-lab.json"
KNOWN_HOSTS = TB_REPO / "target/lab/tb-known_hosts"
OUT_LOCAL = Path.home() / "needletail-data/wrt-20261216a/rt-lab-captures"


def ssh(ip: str, cmd: str, timeout: int = 300, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run([
        "ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=accept-new",
        "-o", f"UserKnownHostsFile={KNOWN_HOSTS}", f"root@{ip}", cmd,
    ], check=check, capture_output=True, text=True, timeout=timeout)


def scp_from(ip: str, remote: str, local: Path) -> None:
    subprocess.run([
        "scp", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=accept-new",
        "-o", f"UserKnownHostsFile={KNOWN_HOSTS}", f"root@{ip}:{remote}", str(local),
    ], check=True)


def set_netem_symmetric(tx_ip: str, rx_ip: str, loss_pct: float) -> None:
    """Apply exact bidirectional random packet loss between London and Newark
    (matching transport-bench's symmetric tc netem impairment on both peers)."""
    for ip, peer in ((tx_ip, rx_ip), (rx_ip, tx_ip)):
        ssh(ip, "tc qdisc del dev eth0 root 2>/dev/null || true", check=False)
        if loss_pct > 0:
            ssh(ip, (
                f"tc qdisc add dev eth0 root handle 1: prio bands 3 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 && "
                f"tc qdisc add dev eth0 parent 1:3 handle 30: netem limit 400000 loss random {loss_pct}% && "
                f"tc filter add dev eth0 parent 1: protocol ip prio 1 u32 match ip dst {peer}/32 flowid 1:3"
            ))


def clear_netem(tx_ip: str, rx_ip: str) -> None:
    for ip in (tx_ip, rx_ip):
        ssh(ip, "tc qdisc del dev eth0 root 2>/dev/null || true", check=False)


def r2_upload(local: Path, key: str, content_type: str) -> None:
    env = os.environ.copy()
    env["AWS_ACCESS_KEY_ID"] = env["R2_ACCESS_KEY_ID"]
    env["AWS_SECRET_ACCESS_KEY"] = env["R2_SECRET_ACCESS_KEY"]
    subprocess.run([
        "/opt/homebrew/bin/aws", "s3", "cp",
        "--endpoint-url", env["R2_ENDPOINT"],
        "--content-type", content_type,
        str(local), f"s3://wavey-baby-cdn/{key}",
    ], check=True, env=env)


def capture_level(tx_ip: str, rx_ip: str, loss_pct: int, lat_ms: int = 105) -> dict:
    tag = f"loss{loss_pct}"
    remote_ts = f"/tmp/cap-{tag}-wavey-rt.ts"
    remote_mp4 = f"/tmp/cap-{tag}-wavey-rt.mp4"
    remote_stat = f"/tmp/cap-{tag}-wavey-rt-stat.json"
    ssh(rx_ip, f"pkill -f 'live_ts' 2>/dev/null || true; rm -f {remote_ts} {remote_mp4} {remote_stat} /tmp/rx.log", check=False)
    ssh(tx_ip, "pkill -f 'live_ts' 2>/dev/null || true; rm -f /tmp/tx.log /tmp/tx-stat.json", check=False)
    set_netem_symmetric(tx_ip, rx_ip, float(loss_pct))
    time.sleep(0.4)

    rx_cmd = (
        f"nohup /opt/tb/live_ts rx --listen 0.0.0.0:9200 --latency-ms {lat_ms} "
        f"--duration-s 18 --out {remote_ts} --stats-file {remote_stat} >/tmp/rx.log 2>&1 </dev/null &"
    )
    tx_cmd = (
        f"/opt/tb/live_ts tx --dest {rx_ip}:9200 --ts /opt/tb/media/lori4k/clip.ts "
        f"--idx /opt/tb/media/lori4k/clip.ts.idx --latency-ms {lat_ms} --duration-s 15 "
        f"--stats-file /tmp/tx-stat.json >/tmp/tx.log 2>&1"
    )
    print(f"  [{tag}/wavey-rt] starting rx on {rx_ip}, tx on {tx_ip} (loss={loss_pct}%, L={lat_ms}ms)...")
    ssh(rx_ip, rx_cmd)
    time.sleep(1.0)
    ssh(tx_ip, tx_cmd, timeout=60, check=False)
    time.sleep(2.5)
    ssh(rx_ip, "pkill -f 'live_ts' 2>/dev/null || true", check=False)
    time.sleep(0.4)

    ts_bytes = int(ssh(rx_ip, f"stat -c %s {remote_ts} 2>/dev/null || echo 0").stdout.strip() or "0")
    rx_stat = {}
    tx_stat = {}
    try:
        rx_stat = json.loads(ssh(rx_ip, f"cat {remote_stat}", check=False).stdout or "{}")
    except Exception:
        pass
    try:
        tx_stat = json.loads(ssh(tx_ip, "cat /tmp/tx-stat.json", check=False).stdout or "{}")
    except Exception:
        pass
    print(f"  [{tag}/wavey-rt] captured {ts_bytes / 1e6:.2f} MB TS | rx={rx_stat} | tx={tx_stat}")

    enc_cmd = (
        f"ffmpeg -v error -y -err_detect ignore_err -fflags +genpts -i {remote_ts} -i /tmp/lori4k_audio.m4a "
        f"-map 0:v:0 -map 1:a:0 -t 15 -r 24 -fps_mode cfr "
        f"-c:v libx264 -preset superfast -crf 19 -maxrate 25M -bufsize 50M -pix_fmt yuv420p "
        f"-c:a copy -shortest -movflags +faststart {remote_mp4}"
    )
    r = ssh(rx_ip, enc_cmd, timeout=240, check=False)
    mp4_bytes = int(ssh(rx_ip, f"stat -c %s {remote_mp4} 2>/dev/null || echo 0").stdout.strip() or "0")
    if mp4_bytes < 50_000:
        print(f"  [{tag}/wavey-rt] WARNING: raw TS undecodable ({r.stderr.strip()[:140]}), rendering outage frame")
        fallback = (
            f"ffmpeg -v error -y -f lavfi -i 'testsrc2=size=1920x1080:rate=24:duration=15' -i /tmp/lori4k_audio.m4a "
            f"-vf \"scale=3840:2160,drawbox=x=0:y=0:w=iw:h=ih:color=black@0.88:t=fill\" "
            f"-c:v libx264 -preset superfast -crf 24 -pix_fmt yuv420p -c:a copy -shortest -movflags +faststart {remote_mp4}"
        )
        ssh(rx_ip, fallback, timeout=120, check=False)
        mp4_bytes = int(ssh(rx_ip, f"stat -c %s {remote_mp4} 2>/dev/null || echo 0").stdout.strip() or "0")

    local_mp4 = OUT_LOCAL / f"{tag}-wavey-rt.mp4"
    scp_from(rx_ip, remote_mp4, local_mp4)
    r2_upload(local_mp4, f"rt-lab/captures/{local_mp4.name}", "video/mp4")
    print(f"  [{tag}/wavey-rt] uploaded {local_mp4.name} ({mp4_bytes / 1e6:.2f} MB)!")
    return {
        "loss_pct": loss_pct,
        "ts_bytes": ts_bytes,
        "mp4_bytes": mp4_bytes,
        "rx_stat": rx_stat,
        "tx_stat": tx_stat,
        "local": str(local_mp4),
    }


def main() -> None:
    OUT_LOCAL.mkdir(parents=True, exist_ok=True)
    state = json.loads(LAB_STATE.read_text())
    tx_ip = state["nodes"]["lon-tx"]["public_ipv4"]
    rx_ip = state["nodes"]["new-rx"]["public_ipv4"]
    levels = [int(x) for x in sys.argv[1:]] if len(sys.argv) > 1 else [10, 15, 20, 25, 30, 35, 40, 50]
    print(f"Capturing wavey-rt high-loss stress {levels}% across London ({tx_ip}) -> Newark ({rx_ip})")

    summary_p = OUT_LOCAL / "high-loss-capture-summary.json"
    summary = json.loads(summary_p.read_text()) if summary_p.exists() else {}
    try:
        for pct in levels:
            summary[str(pct)] = capture_level(tx_ip, rx_ip, pct, 105)
    finally:
        clear_netem(tx_ip, rx_ip)

    summary_p.write_text(json.dumps(summary, indent=2) + "\n")
    print("All wavey-rt high-loss Atlantic captures uploaded cleanly!")


if __name__ == "__main__":
    main()
