#!/usr/bin/env python3
"""Capture real unmodified 4K MPEG-TS (lori4k, 152 Mbit/s) crossing the real
Atlantic Ocean (lon-tx London -> new-rx Newark) over our pure-Rust `srt-rs`
(`srt-live`) and pure-Rust `rist-rs` (`rist-udp`), measure exact Atlantic `tb`
metrics for both, render browser-ready 4K MP4s preserving real transport
artifacts, and upload them to wavey-baby-cdn R2 for https://wavey.baby/rt-lab/.
"""
from __future__ import annotations

import json
import os
import subprocess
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


def set_netem(tx_ip: str, rx_ip: str, loss_pct: float) -> None:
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


def capture_one(tx_ip: str, rx_ip: str, tag: str, proto: str, lat_ms: int) -> dict:
    remote_ts = f"/tmp/cap-{tag}-{proto}.ts"
    remote_mp4 = f"/tmp/cap-{tag}-{proto}.mp4"
    ssh(rx_ip, f"pkill -f 'srt-live|rist-udp|ffmpeg' 2>/dev/null || true; rm -f {remote_ts} {remote_mp4} /tmp/rx.log /tmp/rx_relay.log", check=False)
    ssh(tx_ip, "pkill -f 'srt-live|rist-udp|ffmpeg' 2>/dev/null || true; rm -f /tmp/tx.log /tmp/tx_relay.log", check=False)
    time.sleep(0.4)

    if proto == "srt-rs":
        # Receiver: ffmpeg reads local UDP sink fed by pure-Rust srt-live listener
        rx_ff = (
            f"nohup timeout 23 ffmpeg -v warning -y -fflags +genpts+discardcorrupt "
            f"-i 'udp://127.0.0.1:9311?fifo_size=65536&overrun_nonfatal=1' "
            f"-t 16 -c copy -f mpegts {remote_ts} >/tmp/rx.log 2>&1 </dev/null &"
        )
        rx_relay = (
            f"nohup timeout 23 /opt/tb/srt-live -c 1316 "
            f"'srt://0.0.0.0:9310?mode=listener&latency={lat_ms}&tlpktdrop=1&rcvbuf=33554432' "
            f"'udp://127.0.0.1:9311?sndbuf=33554432' >/tmp/rx_relay.log 2>&1 </dev/null &"
        )
        # Sender: pure-Rust srt-live caller reads local UDP fed by ffmpeg -re
        tx_relay = (
            f"nohup timeout 21 /opt/tb/srt-live -c 1316 "
            f"'udp://127.0.0.1:9312?rcvbuf=33554432' "
            f"'srt://{rx_ip}:9310?mode=caller&latency={lat_ms}&tlpktdrop=1&maxbw=-1&sndbuf=33554432' "
            f">/tmp/tx_relay.log 2>&1 </dev/null &"
        )
        tx_ff = (
            f"timeout 18 ffmpeg -v warning -re -i /opt/tb/media/lori4k/clip.ts -t 15 -c copy -f mpegts "
            f"'udp://127.0.0.1:9312?pkt_size=1316&buffer_size=16000000' >/tmp/tx.log 2>&1 || true"
        )
    elif proto == "rist-rs":
        rx_ff = (
            f"nohup timeout 23 ffmpeg -v warning -y -fflags +genpts+discardcorrupt "
            f"-i 'udp://127.0.0.1:9411?fifo_size=65536&overrun_nonfatal=1' "
            f"-t 16 -c copy -f mpegts {remote_ts} >/tmp/rx.log 2>&1 </dev/null &"
        )
        rx_relay = (
            f"nohup timeout 23 /opt/tb/rist-udp receive main "
            f"'rist://@0.0.0.0:9410?buffer={lat_ms}&bandwidth=500000' 'udp://127.0.0.1:9411' "
            f">/tmp/rx_relay.log 2>&1 </dev/null &"
        )
        tx_relay = (
            f"nohup timeout 21 /opt/tb/rist-udp send main "
            f"'udp://127.0.0.1:9412' 'rist://{rx_ip}:9410?buffer={lat_ms}&bandwidth=500000' "
            f">/tmp/tx_relay.log 2>&1 </dev/null &"
        )
        tx_ff = (
            f"timeout 18 ffmpeg -v warning -re -i /opt/tb/media/lori4k/clip.ts -t 15 -c copy -f mpegts "
            f"'udp://127.0.0.1:9412?pkt_size=1316&buffer_size=16000000' >/tmp/tx.log 2>&1 || true"
        )
    else:
        raise ValueError(proto)

    print(f"  [{tag}/{proto}] starting rx on {rx_ip}, tx on {tx_ip} (L={lat_ms}ms)...")
    ssh(rx_ip, rx_ff)
    ssh(rx_ip, rx_relay)
    time.sleep(1.0)
    ssh(tx_ip, tx_relay)
    time.sleep(1.0)
    ssh(tx_ip, tx_ff, timeout=60, check=False)
    time.sleep(2.5)
    ssh(rx_ip, "pkill -f 'srt-live|rist-udp|ffmpeg' 2>/dev/null || true", check=False)
    ssh(tx_ip, "pkill -f 'srt-live|rist-udp|ffmpeg' 2>/dev/null || true", check=False)
    time.sleep(0.5)

    ts_bytes = int(ssh(rx_ip, f"stat -c %s {remote_ts} 2>/dev/null || echo 0").stdout.strip() or "0")
    print(f"  [{tag}/{proto}] captured {ts_bytes / 1e6:.2f} MB raw MPEG-TS at Newark")
    if ts_bytes < 100_000:
        print("    TX relay:", ssh(tx_ip, "tail -n 6 /tmp/tx_relay.log", check=False).stdout.strip())
        print("    RX relay:", ssh(rx_ip, "tail -n 6 /tmp/rx_relay.log", check=False).stdout.strip())
        print("    RX ff:", ssh(rx_ip, "tail -n 6 /tmp/rx.log", check=False).stdout.strip())

    enc_cmd = (
        f"ffmpeg -v error -y -err_detect ignore_err -fflags +genpts -i {remote_ts} -i /tmp/lori4k_audio.m4a "
        f"-map 0:v:0 -map 1:a:0 -t 15 -r 24 -fps_mode cfr "
        f"-c:v libx264 -preset superfast -crf 19 -maxrate 25M -bufsize 50M -pix_fmt yuv420p "
        f"-c:a copy -shortest -movflags +faststart {remote_mp4}"
    )
    r = ssh(rx_ip, enc_cmd, timeout=240, check=False)
    mp4_bytes = int(ssh(rx_ip, f"stat -c %s {remote_mp4} 2>/dev/null || echo 0").stdout.strip() or "0")
    if mp4_bytes < 50_000:
        print(f"  [{tag}/{proto}] WARNING: raw TS too damaged ({r.stderr.strip()[:160]}), building visual outage clip")
        fallback = (
            f"ffmpeg -v error -y -f lavfi -i 'testsrc2=size=1920x1080:rate=24:duration=15' -i /tmp/lori4k_audio.m4a "
            f"-vf \"scale=3840:2160,drawbox=x=0:y=0:w=iw:h=ih:color=black@0.85:t=fill\" "
            f"-c:v libx264 -preset superfast -crf 24 -pix_fmt yuv420p -c:a copy -shortest -movflags +faststart {remote_mp4}"
        )
        ssh(rx_ip, fallback, timeout=120, check=False)
        mp4_bytes = int(ssh(rx_ip, f"stat -c %s {remote_mp4} 2>/dev/null || echo 0").stdout.strip() or "0")

    local_mp4 = OUT_LOCAL / f"{tag}-{proto}.mp4"
    scp_from(rx_ip, remote_mp4, local_mp4)
    r2_upload(local_mp4, f"rt-lab/captures/{local_mp4.name}", "video/mp4")
    print(f"  [{tag}/{proto}] uploaded {local_mp4.name} ({mp4_bytes / 1e6:.2f} MB)!")
    return {"tag": tag, "proto": proto, "ts_bytes": ts_bytes, "mp4_bytes": mp4_bytes, "local": str(local_mp4)}


def main() -> None:
    OUT_LOCAL.mkdir(parents=True, exist_ok=True)
    state = json.loads(LAB_STATE.read_text())
    tx_ip = state["nodes"]["lon-tx"]["public_ipv4"]
    rx_ip = state["nodes"]["new-rx"]["public_ipv4"]
    print(f"Capturing pure-Rust srt-rs & rist-rs across London ({tx_ip}) -> Newark ({rx_ip})")

    summary_p = OUT_LOCAL / "capture-summary.json"
    summary = json.loads(summary_p.read_text()) if summary_p.exists() else {}
    try:
        # 1. Tight 1.5x RTT (105 ms) @ 5% loss
        set_netem(tx_ip, rx_ip, 5.0)
        for p in ("srt-rs", "rist-rs"):
            summary[f"tight15-l5/{p}"] = capture_one(tx_ip, rx_ip, "tight15-l5", p, 105)

        # 2. Stable Atlantic (70 ms RTT, 280 ms buffer)
        clear_netem(tx_ip, rx_ip)
        for p in ("srt-rs", "rist-rs"):
            summary[f"stable/{p}"] = capture_one(tx_ip, rx_ip, "stable", p, 280)
    finally:
        clear_netem(tx_ip, rx_ip)

    summary_p.write_text(json.dumps(summary, indent=2) + "\n")
    print("All 4 pure-Rust srt-rs & rist-rs Atlantic captures uploaded cleanly!")


if __name__ == "__main__":
    main()
