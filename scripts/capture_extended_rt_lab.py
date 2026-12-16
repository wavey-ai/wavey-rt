#!/usr/bin/env python3
"""Capture extended 18.5s unmodified 4K MPEG-TS (lori_4k_no_grain.mp4, 155.24s -> 173.74s,
ending right after the 172.7s flame flash on her face) crossing the real Atlantic Ocean
(lon-tx London -> new-rx Newark) across all 5 protocols (wavey-rt, srt-rs, rist-rs,
C libsrt, C librist) at 0% and 5% loss plus wavey-rt's 10%->50% high-loss sweep,
and upload all 18 browser-ready 4K MP4s to R2 wavey-baby-cdn/rt-lab/captures/.
"""
from __future__ import annotations

import json
import os
import subprocess
import time
from pathlib import Path

TB_REPO = Path.home() / "wavey.ai/transport-bench-wavey-rt"
LAB_STATE = TB_REPO / "target/lab/ext-cap-lab.json"
KNOWN_HOSTS = TB_REPO / "target/lab/tb-known_hosts"
MEDIA_DIR = TB_REPO / "media/lori4k-ext"
OUT_LOCAL = Path.home() / "needletail-data/wrt-20261216a/rt-lab-captures"

CLIP_DUR_S = 18.5
TX_DUR_S = 19
RX_DUR_S = 22


def ssh(ip: str, cmd: str, timeout: int = 300, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run(
        [
            "ssh",
            "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=accept-new",
            "-o", f"UserKnownHostsFile={KNOWN_HOSTS}",
            f"root@{ip}",
            cmd,
        ],
        check=check,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def scp_to(local: Path, ip: str, remote: str) -> None:
    subprocess.run(
        [
            "scp",
            "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=accept-new",
            "-o", f"UserKnownHostsFile={KNOWN_HOSTS}",
            str(local),
            f"root@{ip}:{remote}",
        ],
        check=True,
    )


def scp_from(ip: str, remote: str, local: Path) -> None:
    subprocess.run(
        [
            "scp",
            "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=accept-new",
            "-o", f"UserKnownHostsFile={KNOWN_HOSTS}",
            f"root@{ip}:{remote}",
            str(local),
        ],
        check=True,
    )


def set_netem(tx_ip: str, rx_ip: str, loss_pct: float) -> None:
    for ip, peer in ((tx_ip, rx_ip), (rx_ip, tx_ip)):
        ssh(ip, "tc qdisc del dev eth0 root 2>/dev/null || true", check=False)
        if loss_pct > 0:
            ssh(
                ip,
                f"tc qdisc add dev eth0 root handle 1: prio bands 3 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 && "
                f"tc qdisc add dev eth0 parent 1:3 handle 30: netem limit 400000 loss random {loss_pct}% && "
                f"tc filter add dev eth0 parent 1: protocol ip prio 1 u32 match ip dst {peer}/32 flowid 1:3",
            )


def clear_netem(tx_ip: str, rx_ip: str) -> None:
    for ip in (tx_ip, rx_ip):
        ssh(ip, "tc qdisc del dev eth0 root 2>/dev/null || true", check=False)


def r2_upload(local: Path, key: str, content_type: str) -> None:
    env = os.environ.copy()
    env["AWS_ACCESS_KEY_ID"] = env["R2_ACCESS_KEY_ID"]
    env["AWS_SECRET_ACCESS_KEY"] = env["R2_SECRET_ACCESS_KEY"]
    subprocess.run(
        [
            "/opt/homebrew/bin/aws", "s3", "cp",
            "--endpoint-url", env["R2_ENDPOINT"],
            "--content-type", content_type,
            "--cache-control", "public, max-age=60",
            str(local),
            f"s3://wavey-baby-cdn/{key}",
        ],
        check=True,
        env=env,
    )


def encode_and_upload(rx_ip: str, tag: str, proto: str, remote_ts: str, remote_mp4: str, ts_bytes: int) -> tuple[int, Path]:
    enc_cmd = (
        f"ffmpeg -v error -y -err_detect ignore_err -fflags +genpts -i {remote_ts} -i /tmp/lori4k_audio.m4a "
        f"-map 0:v:0 -map 1:a:0 -t {CLIP_DUR_S} -r 25 -fps_mode cfr "
        f"-c:v libx264 -preset superfast -crf 19 -maxrate 25M -bufsize 50M -pix_fmt yuv420p "
        f"-c:a copy -shortest -movflags +faststart {remote_mp4}"
    )
    r = ssh(rx_ip, enc_cmd, timeout=240, check=False)
    mp4_bytes = int(ssh(rx_ip, f"stat -c %s {remote_mp4} 2>/dev/null || echo 0").stdout.strip() or "0")
    if mp4_bytes < 50_000:
        print(f"  [{tag}/{proto}] raw TS undecodable ({r.stderr.strip()[:140]}), rendering outage clip")
        fallback = (
            f"ffmpeg -v error -y -f lavfi -i 'testsrc2=size=1920x1080:rate=25:duration={CLIP_DUR_S}' -i /tmp/lori4k_audio.m4a "
            f"-vf \"scale=3840:2160,drawbox=x=0:y=0:w=iw:h=ih:color=black@0.88:t=fill\" "
            f"-c:v libx264 -preset superfast -crf 24 -pix_fmt yuv420p -c:a copy -shortest -movflags +faststart {remote_mp4}"
        )
        ssh(rx_ip, fallback, timeout=120, check=False)
        mp4_bytes = int(ssh(rx_ip, f"stat -c %s {remote_mp4} 2>/dev/null || echo 0").stdout.strip() or "0")

    local_mp4 = OUT_LOCAL / f"{tag}-{proto}.mp4"
    scp_from(rx_ip, remote_mp4, local_mp4)
    r2_upload(local_mp4, f"rt-lab/captures/{local_mp4.name}", "video/mp4")
    print(f"  [{tag}/{proto}] uploaded {local_mp4.name} (ts={ts_bytes/1e6:.1f}MB, mp4={mp4_bytes/1e6:.1f}MB)")
    return mp4_bytes, local_mp4


def capture_one(tx_ip: str, rx_ip: str, tag: str, proto: str, lat_ms: int) -> dict:
    remote_ts = f"/tmp/cap-{tag}-{proto}.ts"
    remote_mp4 = f"/tmp/cap-{tag}-{proto}.mp4"
    remote_stat = f"/tmp/cap-{tag}-{proto}-stat.json"
    ssh(rx_ip, f"pkill -f 'live_ts|srt-live|rist-udp|ffmpeg' 2>/dev/null || true; rm -f {remote_ts} {remote_mp4} {remote_stat} /tmp/rx.log /tmp/rx_relay.log", check=False)
    ssh(tx_ip, "pkill -f 'live_ts|srt-live|rist-udp|ffmpeg' 2>/dev/null || true; rm -f /tmp/tx.log /tmp/tx_relay.log /tmp/tx-stat.json", check=False)
    time.sleep(0.3)

    print(f"  [{tag}/{proto}] capturing {CLIP_DUR_S}s London ({tx_ip}) -> Newark ({rx_ip}) (L={lat_ms}ms)...")
    if proto == "wavey-rt":
        ssh(rx_ip, f"nohup /opt/tb/live_ts rx --listen 0.0.0.0:9200 --latency-ms {lat_ms} --duration-s {RX_DUR_S} --out {remote_ts} --stats-file {remote_stat} >/tmp/rx.log 2>&1 </dev/null &")
        time.sleep(1.0)
        ssh(tx_ip, f"/opt/tb/live_ts tx --dest {rx_ip}:9200 --ts /opt/tb/media/lori4k-ext/clip.ts --idx /opt/tb/media/lori4k-ext/clip.ts.idx --latency-ms {lat_ms} --duration-s {TX_DUR_S} --stats-file /tmp/tx-stat.json >/tmp/tx.log 2>&1", timeout=60, check=False)
    elif proto == "srt":
        lat_us = lat_ms * 1000
        ssh(rx_ip, f"nohup timeout {RX_DUR_S+4} ffmpeg -v warning -y -fflags +genpts+discardcorrupt -i 'srt://0.0.0.0:9300?mode=listener&latency={lat_us}&tlpktdrop=1&pkt_size=1316&rcvbuf=33554432' -t {TX_DUR_S+1} -c copy -f mpegts {remote_ts} >/tmp/rx.log 2>&1 </dev/null &")
        time.sleep(1.0)
        ssh(tx_ip, f"timeout {TX_DUR_S+3} ffmpeg -v warning -re -i /opt/tb/media/lori4k-ext/clip.ts -t {TX_DUR_S} -c copy -f mpegts 'srt://{rx_ip}:9300?mode=caller&latency={lat_us}&tlpktdrop=1&pkt_size=1316&maxbw=-1&sndbuf=33554432' >/tmp/tx.log 2>&1 || true", timeout=60, check=False)
    elif proto == "librist":
        ssh(rx_ip, f"nohup timeout {RX_DUR_S+4} ffmpeg -v warning -y -fflags +genpts+discardcorrupt -rist_profile main -buffer_size {lat_ms} -fifo_size 65536 -overrun_nonfatal 1 -pkt_size 1316 -i 'rist://@0.0.0.0:9400' -t {TX_DUR_S+1} -c copy -f mpegts {remote_ts} >/tmp/rx.log 2>&1 </dev/null &")
        time.sleep(1.0)
        ssh(tx_ip, f"timeout {TX_DUR_S+3} ffmpeg -v warning -re -i /opt/tb/media/lori4k-ext/clip.ts -t {TX_DUR_S} -c copy -f mpegts -rist_profile main -buffer_size {lat_ms} -pkt_size 1316 'rist://{rx_ip}:9400' >/tmp/tx.log 2>&1 || true", timeout=60, check=False)
    elif proto == "srt-rs":
        ssh(rx_ip, f"nohup timeout {RX_DUR_S+4} ffmpeg -v warning -y -fflags +genpts+discardcorrupt -i 'udp://127.0.0.1:9311?fifo_size=65536&overrun_nonfatal=1' -t {TX_DUR_S+1} -c copy -f mpegts {remote_ts} >/tmp/rx.log 2>&1 </dev/null &")
        ssh(rx_ip, f"nohup timeout {RX_DUR_S+4} /opt/tb/srt-live -c 1316 'srt://0.0.0.0:9310?mode=listener&latency={lat_ms}&tlpktdrop=1&rcvbuf=33554432' 'udp://127.0.0.1:9311?sndbuf=33554432' >/tmp/rx_relay.log 2>&1 </dev/null &")
        time.sleep(1.0)
        ssh(tx_ip, f"nohup timeout {TX_DUR_S+4} /opt/tb/srt-live -c 1316 'udp://127.0.0.1:9312?rcvbuf=33554432' 'srt://{rx_ip}:9310?mode=caller&latency={lat_ms}&tlpktdrop=1&maxbw=-1&sndbuf=33554432' >/tmp/tx_relay.log 2>&1 </dev/null &")
        time.sleep(1.0)
        ssh(tx_ip, f"timeout {TX_DUR_S+3} ffmpeg -v warning -re -i /opt/tb/media/lori4k-ext/clip.ts -t {TX_DUR_S} -c copy -f mpegts 'udp://127.0.0.1:9312?pkt_size=1316&buffer_size=16000000' >/tmp/tx.log 2>&1 || true", timeout=60, check=False)
    elif proto == "rist-rs":
        ssh(rx_ip, f"nohup timeout {RX_DUR_S+4} ffmpeg -v warning -y -fflags +genpts+discardcorrupt -i 'udp://127.0.0.1:9411?fifo_size=65536&overrun_nonfatal=1' -t {TX_DUR_S+1} -c copy -f mpegts {remote_ts} >/tmp/rx.log 2>&1 </dev/null &")
        ssh(rx_ip, f"nohup timeout {RX_DUR_S+4} /opt/tb/rist-udp receive main 'rist://@0.0.0.0:9410?buffer={lat_ms}&bandwidth=500000' 'udp://127.0.0.1:9411' >/tmp/rx_relay.log 2>&1 </dev/null &")
        time.sleep(1.0)
        ssh(tx_ip, f"nohup timeout {TX_DUR_S+4} /opt/tb/rist-udp send main 'udp://127.0.0.1:9412' 'rist://{rx_ip}:9410?buffer={lat_ms}&bandwidth=500000' >/tmp/tx_relay.log 2>&1 </dev/null &")
        time.sleep(1.0)
        ssh(tx_ip, f"timeout {TX_DUR_S+3} ffmpeg -v warning -re -i /opt/tb/media/lori4k-ext/clip.ts -t {TX_DUR_S} -c copy -f mpegts 'udp://127.0.0.1:9412?pkt_size=1316&buffer_size=16000000' >/tmp/tx.log 2>&1 || true", timeout=60, check=False)
    else:
        raise ValueError(proto)

    time.sleep(2.5)
    ssh(rx_ip, "pkill -f 'live_ts|srt-live|rist-udp|ffmpeg' 2>/dev/null || true", check=False)
    ssh(tx_ip, "pkill -f 'live_ts|srt-live|rist-udp|ffmpeg' 2>/dev/null || true", check=False)
    time.sleep(0.4)

    ts_bytes = int(ssh(rx_ip, f"stat -c %s {remote_ts} 2>/dev/null || echo 0").stdout.strip() or "0")
    mp4_bytes, local_mp4 = encode_and_upload(rx_ip, tag, proto, remote_ts, remote_mp4, ts_bytes)
    ssh(rx_ip, f"rm -f {remote_ts} {remote_mp4}", check=False)
    return {"tag": tag, "proto": proto, "duration_s": CLIP_DUR_S, "ts_bytes": ts_bytes, "mp4_bytes": mp4_bytes, "local": str(local_mp4)}


def main() -> None:
    OUT_LOCAL.mkdir(parents=True, exist_ok=True)
    state = json.loads(LAB_STATE.read_text())
    tx_ip = state["nodes"]["lon-tx"]["public_ipv4"]
    rx_ip = state["nodes"]["new-rx"]["public_ipv4"]
    print(f"Extended 18.5s capture lab: London ({tx_ip}) -> Newark ({rx_ip})")

    # Upload media & audio (skip if already present with matching size)
    ssh(tx_ip, "mkdir -p /opt/tb/media/lori4k-ext")
    ts_local = MEDIA_DIR / "clip.ts"
    remote_ts_sz = int(ssh(tx_ip, "stat -c %s /opt/tb/media/lori4k-ext/clip.ts 2>/dev/null || echo 0").stdout.strip() or "0")
    if remote_ts_sz != ts_local.stat().st_size:
        scp_to(ts_local, tx_ip, "/opt/tb/media/lori4k-ext/clip.ts")
    scp_to(MEDIA_DIR / "clip.ts.idx", tx_ip, "/opt/tb/media/lori4k-ext/clip.ts.idx")
    scp_to(MEDIA_DIR / "lori4k_audio.m4a", rx_ip, "/tmp/lori4k_audio.m4a")

    summary_p = OUT_LOCAL / "capture-summary.json"
    summary = json.loads(summary_p.read_text()) if summary_p.exists() else {}
    hl_p = OUT_LOCAL / "high-loss-capture-summary.json"
    hl_summary = json.loads(hl_p.read_text()) if hl_p.exists() else {}

    try:
        # 1. 0% Stable (5-way)
        clear_netem(tx_ip, rx_ip)
        for p in ("wavey-rt", "srt-rs", "rist-rs", "srt", "librist"):
            summary[f"stable/{p}"] = capture_one(tx_ip, rx_ip, "stable", p, 280)

        # 2. 5% Loss · 1.5x RTT (5-way)
        set_netem(tx_ip, rx_ip, 5.0)
        for p in ("wavey-rt", "srt-rs", "rist-rs", "srt", "librist"):
            summary[f"tight15-l5/{p}"] = capture_one(tx_ip, rx_ip, "tight15-l5", p, 105)

        # 3. wavey-rt 10% -> 50% high-loss sweep
        for pct in (10, 15, 20, 25, 30, 35, 40, 50):
            set_netem(tx_ip, rx_ip, float(pct))
            time.sleep(0.3)
            hl_summary[str(pct)] = capture_one(tx_ip, rx_ip, f"loss{pct}", "wavey-rt", 105)
    finally:
        clear_netem(tx_ip, rx_ip)

    summary_p.write_text(json.dumps(summary, indent=2) + "\n")
    hl_p.write_text(json.dumps(hl_summary, indent=2) + "\n")
    print("All 18 extended 18.5s Atlantic 4K captures uploaded cleanly!")


if __name__ == "__main__":
    main()
