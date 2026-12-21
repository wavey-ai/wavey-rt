#!/usr/bin/env python3
"""Fresh real-hardware transatlantic comparison lab:
  wavey-rt (Immediate & TSBPD) vs Traditional Server-Served WebRTC (LiveKit SFU)
  vs Server-Served RTMP (MediaMTX TCP Cubic & BBR) under lossy networks.

All transports carry the exact same real zero-B-frame H.264 clips from
lori_4k_no_grain.mp4 across fresh dedicated-CPU Linode instances:
  lon-srv (London gb-lon, g6-dedicated-4) -> new-rx (Newark us-east, g6-dedicated-4)
under isolated Linux `tc netem` bidirectional impairments.

Every protocol is scored from the same NTP-synchronized wall-clock frame
schedule (25 fps, 15.0 s steady-state window = 375 expected frames) with
real interface byte counters, /proc CPU cores, TCP/WebRTC/RLNC stats, and
real playable H.264/MP4 captures.
"""
from __future__ import annotations

import base64
import csv
import json
import math
import os
import shlex
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

DATA_DIR = Path.home() / "needletail-data/wrt-webrtc-rtmp-20261221"
LAB_STATE = DATA_DIR / "lab-state.json"
SSH_KEY = Path.home() / ".ssh/id_ed25519_codex_linode"
KNOWN_HOSTS = DATA_DIR / "known_hosts"
RESULTS_DIR = DATA_DIR / "cases"
CAPTURES_DIR = DATA_DIR / "captures"

FPS = 25
SCORED_WINDOW_S = 15.0
EXPECTED_FRAMES = int(FPS * SCORED_WINDOW_S)  # 375 frames
WARMUP_SKIP_S = 2.5
TX_DURATION_S = 21.0
RX_DURATION_S = 22.0

LK_API_KEY = "devkey"
LK_API_SECRET = "secret_bench_livekit_wavey_rt_comparison_key_2026"

RUNGS = {
    "1080p6":   {"w": 1920, "h": 1080, "label": "1080p @ 6 Mbit/s",   "nom_mbps": 6.0},
    "2160p25":  {"w": 3840, "h": 2160, "label": "4K @ 25 Mbit/s",     "nom_mbps": 25.0},
    "2160p100": {"w": 3840, "h": 2160, "label": "4K @ 100 Mbit/s",    "nom_mbps": 100.0},
}


def ssh(ip: str, cmd: str, timeout: int = 120, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run(
        [
            "ssh",
            "-i", str(SSH_KEY),
            "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=no",
            "-o", f"UserKnownHostsFile={KNOWN_HOSTS}",
            "-o", "ConnectTimeout=10",
            f"root@{ip}",
            cmd,
        ],
        check=check,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def scp_from(ip: str, remote: str, local: Path) -> None:
    local.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [
            "scp",
            "-i", str(SSH_KEY),
            "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=no",
            "-o", f"UserKnownHostsFile={KNOWN_HOSTS}",
            f"root@{ip}:{remote}",
            str(local),
        ],
        check=True,
        capture_output=True,
        text=True,
        timeout=120,
    )


def get_ipv6(ip: str) -> str | None:
    out = ssh(ip, "ip -6 -o addr show dev eth0 scope global | awk '{print $4}' | cut -d/ -f1 | head -n1", check=False).stdout.strip()
    return out or None


def set_netem(srv_ip: str, rx_ip: str, netem_expr: str | None, srv_v6: str | None = None, rx_v6: str | None = None) -> None:
    """Apply symmetric bidirectional tc netem strictly to peer IPv4 + IPv6 traffic (never SSH)."""
    for ip, peer_v4, peer_v6 in ((srv_ip, rx_ip, rx_v6), (rx_ip, srv_ip, srv_v6)):
        ssh(ip, "tc qdisc del dev eth0 root 2>/dev/null || true", check=False)
        if netem_expr:
            cmd = (
                f"tc qdisc add dev eth0 root handle 1: prio bands 3 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 && "
                f"tc qdisc add dev eth0 parent 1:3 handle 30: netem limit 400000 {netem_expr} && "
                f"tc filter add dev eth0 parent 1: protocol ip prio 1 u32 match ip dst {peer_v4}/32 flowid 1:3"
            )
            if peer_v6:
                cmd += f" && tc filter add dev eth0 parent 1: protocol ipv6 prio 2 u32 match ip6 dst {peer_v6}/128 flowid 1:3"
            ssh(ip, cmd)


def read_netem_drops(ip: str) -> int:
    out = ssh(ip, "tc -s qdisc show dev eth0 2>/dev/null | awk '/netem/{f=1} f && /dropped/{for(i=1;i<=NF;i++) if($i==\"dropped\"){gsub(/,/,\"\",$(i+1)); print $(i+1); exit}}'", check=False).stdout.strip()
    try:
        return int(out)
    except Exception:
        return 0


def clear_netem(srv_ip: str, rx_ip: str) -> None:
    for ip in (srv_ip, rx_ip):
        ssh(ip, "tc qdisc del dev eth0 root 2>/dev/null || true", check=False)


def set_tcp_cc(srv_ip: str, rx_ip: str, cc: str) -> None:
    for ip in (srv_ip, rx_ip):
        ssh(ip, f"sysctl -q -w net.ipv4.tcp_congestion_control={cc}", check=False)


def read_eth0_bytes(ip: str) -> tuple[int, int]:
    out = ssh(ip, "awk '/eth0:/{print $2, $10}' /proc/net/dev").stdout.strip()
    parts = out.split()
    return (int(parts[0]), int(parts[1])) if len(parts) == 2 else (0, 0)


def read_tcp_retrans(ip: str) -> tuple[int, int]:
    out = ssh(
        ip,
        "awk '/^Tcp:/{if(n==1){print $12, $13} n++}' /proc/net/snmp",
        check=False,
    ).stdout.strip()
    parts = out.split()
    return (int(parts[0]), int(parts[1])) if len(parts) == 2 else (0, 0)


def check_steal_and_clock(srv_ip: str, rx_ip: str) -> dict:
    info = {}
    for name, ip in (("lon-srv", srv_ip), ("new-rx", rx_ip)):
        steal_cmd = (
            "python3 -c 'import time\n"
            "def s():\n"
            "  p=[int(x) for x in open(\"/proc/stat\").readline().split()[1:]]\n"
            "  return sum(p), p[7] if len(p)>7 else 0\n"
            "t1,st1=s(); time.sleep(2.0); t2,st2=s()\n"
            "print(round(100.0*(st2-st1)/max(1,t2-t1), 3))'"
        )
        steal = float(ssh(ip, steal_cmd).stdout.strip() or "0")
        chrony = ssh(ip, "chronyc tracking 2>/dev/null | grep -E 'System time|Last offset|RMS offset' || true").stdout.strip()
        cpu = ssh(ip, "lscpu | awk -F: '/Model name/{gsub(/^ +/,\"\",$2); print $2; exit}'").stdout.strip()
        kern = ssh(ip, "uname -r").stdout.strip()
        info[name] = {"ip": ip, "steal_pct": steal, "chrony": chrony, "cpu": cpu, "kernel": kern}
    ping_out = ssh(srv_ip, f"ping -c 15 -i 0.1 {rx_ip} | tail -n 2").stdout.strip()
    info["ping_lon_to_new"] = ping_out
    return info


def setup_server_configs(srv_ip: str) -> None:
    lk_cfg = f"""port: 7880
rtc:
  tcp_port: 7881
  port_range_start: 50000
  port_range_end: 54999
  use_external_ip: false
  node_ip: {srv_ip}
  ips:
    includes:
      - {srv_ip}/32
keys:
  {LK_API_KEY}: {LK_API_SECRET}
turn:
  enabled: false
logging:
  level: warn
prometheus_port: 7889
region: london
"""
    mtx_cfg = """logLevel: warn
rtsp: no
hls: no
webrtc: no
srt: no
rtmp: yes
rtmpAddress: :1935
writeQueueSize: 8192
readTimeout: 20s
writeTimeout: 20s
paths:
  all_others: {}
"""
    ssh(srv_ip, f"cat >/opt/rtcmp/livekit.yaml <<'EOF'\n{lk_cfg}EOF\ncat >/opt/rtcmp/mediamtx.yml <<'EOF'\n{mtx_cfg}EOF")


def kill_all(srv_ip: str, rx_ip: str) -> None:
    for ip in (srv_ip, rx_ip):
        ssh(
            ip,
            "pkill -9 -f 'h264_bench|ntcmp-lk|livekit-server|mediamtx|ffmpeg' 2>/dev/null || true",
            check=False,
        )
    time.sleep(0.35)


def score_frames_csv(csv_path: Path, expected_frames: int = EXPECTED_FRAMES, window_s: float = SCORED_WINDOW_S, skip_s: float = WARMUP_SKIP_S) -> dict:
    """Identical frame-level scorer for wavey-rt, LiveKit WebRTC SFU, and MediaMTX RTMP."""
    rows = []
    if csv_path.exists():
        with csv_path.open() as f:
            reader = csv.DictReader(f)
            for r in reader:
                if r.get("kind") != "v":
                    continue
                try:
                    idx = int(r["index"])
                    lat_us = int(r["latency_us"])
                    comp_us = int(r["complete_unix_us"])
                    sz = int(r["bytes"])
                    key = int(r["key"])
                    rows.append((comp_us, idx, lat_us / 1000.0, sz, key))
                except Exception:
                    continue

    rows.sort(key=lambda x: x[0])
    if not rows:
        return {
            "total_frames_raw": 0,
            "scored_expected": expected_frames,
            "scored_complete": 0,
            "scored_lost": expected_frames,
            "delivery_pct": 0.0,
            "p50_ms": None,
            "p95_ms": None,
            "p99_ms": None,
            "max_ms": None,
            "max_stall_ms": window_s * 1000.0,
            "freeze_count": 1,
            "freeze_total_ms": window_s * 1000.0,
            "media_mbps": 0.0,
        }

    t0_us = rows[0][0]
    w_start = t0_us + int(skip_s * 1e6)
    w_end = w_start + int(window_s * 1e6)

    # Filter to scored 15.0s steady-state window and count recognised complete frames
    scored = [r for r in rows if w_start <= r[0] <= w_end and r[1] >= 0]
    # Deduplicate if any frame arrived twice (shouldn't happen, defensive)
    # Note: clip loops every 462 frames (> 375 frames in 15s window), so (idx) is unique inside 15s!
    seen_idx = set()
    uniq_scored = []
    for r in scored:
        if r[1] not in seen_idx:
            seen_idx.add(r[1])
            uniq_scored.append(r)

    complete = min(expected_frames, len(uniq_scored))
    lost = max(0, expected_frames - complete)
    lats = sorted(r[2] for r in uniq_scored)

    def q(arr: list[float], p: float) -> float | None:
        if not arr:
            return None
        return round(arr[min(len(arr) - 1, int(round((len(arr) - 1) * p)))], 2)

    frame_ms = 1000.0 / FPS
    freeze_thresh = max(3.0 * frame_ms, 150.0)
    max_stall_ms = 0.0
    freeze_count = 0
    freeze_total_ms = 0.0

    # Measure gaps between consecutive frames AND leading/trailing dead air inside [w_start, w_end]
    if not uniq_scored:
        max_stall_ms = window_s * 1000.0
        freeze_count = 1
        freeze_total_ms = window_s * 1000.0
    else:
        times = [r[0] for r in uniq_scored]
        # Leading silence if stream stalled before w_start
        lead_gap = (times[0] - w_start) / 1000.0
        if lead_gap > freeze_thresh:
            freeze_count += 1
            freeze_total_ms += lead_gap
            max_stall_ms = max(max_stall_ms, lead_gap)
        for a, b in zip(times, times[1:]):
            gap_ms = (b - a) / 1000.0
            stall = max(0.0, gap_ms - frame_ms)
            if stall > max_stall_ms:
                max_stall_ms = stall
            if gap_ms > freeze_thresh:
                freeze_count += 1
                freeze_total_ms += gap_ms
        # Trailing silence if stream died or froze before w_end
        tail_gap = (w_end - times[-1]) / 1000.0
        if tail_gap > freeze_thresh:
            freeze_count += 1
            freeze_total_ms += tail_gap
            max_stall_ms = max(max_stall_ms, tail_gap)

    media_bytes = sum(r[3] for r in uniq_scored)
    media_mbps = media_bytes * 8.0 / window_s / 1e6

    return {
        "total_frames_raw": len(rows),
        "scored_expected": expected_frames,
        "scored_complete": complete,
        "scored_lost": lost,
        "delivery_pct": round(100.0 * complete / expected_frames, 2),
        "p50_ms": q(lats, 0.50),
        "p95_ms": q(lats, 0.95),
        "p99_ms": q(lats, 0.99),
        "max_ms": q(lats, 1.00),
        "max_stall_ms": round(max_stall_ms, 1),
        "freeze_count": freeze_count,
        "freeze_total_ms": round(freeze_total_ms, 1),
        "media_mbps": round(media_mbps, 2),
    }


def run_wrapped_rx(rx_ip: str, sub_cmd: str, timeout: int = 90) -> float:
    """Run sub_cmd on rx_ip via base64-encoded bash script and return child CPU cores."""
    b64 = base64.b64encode(sub_cmd.encode("utf-8")).decode("ascii")
    py = (
        "import base64, os, subprocess, time\n"
        f"cmd = base64.b64decode({b64!r}).decode('utf-8')\n"
        "t0 = time.monotonic()\n"
        "p = subprocess.Popen(['bash', '-lc', cmd])\n"
        "p.wait()\n"
        "dt = max(0.001, time.monotonic() - t0)\n"
        "u = os.times()\n"
        "print(round((u.children_user + u.children_system) / dt, 4))\n"
    )
    py_b64 = base64.b64encode(py.encode("utf-8")).decode("ascii")
    out = ssh(
        rx_ip,
        f"python3 -c \"import base64; exec(base64.b64decode('{py_b64}').decode())\"",
        timeout=timeout,
        check=False,
    ).stdout.strip().splitlines()
    try:
        return float(out[-1]) if out else 0.0
    except Exception:
        return 0.0
def measure_remote_cpu_start(ip: str, pattern: str) -> str:
    py = (
        "import glob\n"
        f"pats = {pattern!r}\n"
        "tot = 0\n"
        "for p in glob.glob('/proc/[0-9]*/cmdline'):\n"
        "  try:\n"
        "    c = open(p, 'rb').read().decode('utf-8', 'ignore')\n"
        "    if any(k in c for k in pats):\n"
        "      pid = p.split('/')[2]\n"
        "      s = open(f'/proc/{pid}/stat').read()\n"
        "      f = s[s.rfind(')')+2:].split()\n"
        "      tot += int(f[11]) + int(f[12])\n"
        "  except Exception:\n"
        "    pass\n"
        "print(tot / 100.0)\n"
    )
    b64 = base64.b64encode(py.encode("utf-8")).decode("ascii")
    return f"python3 -c \"import base64; exec(base64.b64decode('{b64}').decode())\""


def run_case(
    srv_ip: str,
    rx_ip: str,
    rung: str,
    imp_id: str,
    imp_label: str,
    netem_expr: str | None,
    proto: str,
    capture_h264: bool = False,
    srv_v6: str | None = None,
    rx_v6: str | None = None,
) -> dict:
    case_id = f"{rung}_{imp_id}_{proto}"
    case_dir = RESULTS_DIR / case_id
    case_dir.mkdir(parents=True, exist_ok=True)
    rinfo = RUNGS[rung]
    w, h = rinfo["w"], rinfo["h"]

    kill_all(srv_ip, rx_ip)
    tcp_cc = "bbr" if proto == "rtmp-bbr" else "cubic"
    set_tcp_cc(srv_ip, rx_ip, tcp_cc)
    set_netem(srv_ip, rx_ip, netem_expr, srv_v6=srv_v6, rx_v6=rx_v6)
    time.sleep(0.25)

    ssh(srv_ip, "rm -rf /opt/rtcmp/work/* && mkdir -p /opt/rtcmp/work/run")
    ssh(rx_ip, "rm -rf /opt/rtcmp/work/* && mkdir -p /opt/rtcmp/work/run")

    dump_flag_rx = "/opt/rtcmp/work/run/rx.h264" if capture_h264 else ""

    # Snapshot OS interface & TCP counters right before run
    srv_rx0, srv_tx0 = read_eth0_bytes(srv_ip)
    rx_rx0, rx_tx0 = read_eth0_bytes(rx_ip)
    tcp_out0, tcp_ret0 = read_tcp_retrans(srv_ip)
    t_wall0 = time.monotonic()

    srv_cpu_cores = 0.0
    rx_cpu_cores = 0.0
    extra_meta: dict = {}

    if proto in ("wavey-rt-imm", "wavey-rt-tsbpd"):
        mode = "immediate" if proto == "wavey-rt-imm" else "tsbpd"
        dump_arg = f"--dump-h264 {dump_flag_rx}" if capture_h264 else ""
        rx_cmd = (
            f"nohup /opt/rtcmp/bin/h264_bench rx --listen 0.0.0.0:9200 "
            f"--mode {mode} --latency-ms 105 --fps {FPS} "
            f"--duration-s {RX_DURATION_S + 2} --skip-s {WARMUP_SKIP_S} "
            f"--frames /opt/rtcmp/work/run/frames.csv --out /opt/rtcmp/work/run/rx.json {dump_arg} "
            f">/opt/rtcmp/work/run/rx.log 2>&1 </dev/null &"
        )
        tx_cmd = (
            f"/opt/rtcmp/bin/h264_bench tx --dest {rx_ip}:9200 "
            f"--mode {mode} --latency-ms 105 --fps {FPS} "
            f"--h264 /opt/rtcmp/media/{rung}/video.h264 "
            f"--duration-s {TX_DURATION_S} --out /opt/rtcmp/work/run/tx.json "
            f">/opt/rtcmp/work/run/tx.log 2>&1"
        )
        ssh(rx_ip, rx_cmd)
        time.sleep(0.8)
        ssh(srv_ip, tx_cmd, timeout=60, check=False)
        time.sleep(2.5)
        ssh(rx_ip, "pkill -INT -f h264_bench 2>/dev/null || true", check=False)
        time.sleep(0.5)

        tx_txt = ssh(srv_ip, "cat /opt/rtcmp/work/run/tx.json 2>/dev/null || echo '{}'", check=False).stdout
        rx_txt = ssh(rx_ip, "cat /opt/rtcmp/work/run/rx.json 2>/dev/null || echo '{}'", check=False).stdout
        try:
            tx_j = json.loads(tx_txt)
        except Exception:
            tx_j = {}
        try:
            rx_j = json.loads(rx_txt)
        except Exception:
            rx_j = {}
        srv_cpu_cores = float(tx_j.get("tx_cpu_cores", 0.0))
        rx_cpu_cores = float(rx_j.get("rx_cpu_cores", 0.0))
        extra_meta = {"tx": tx_j, "rx": rx_j}

    elif proto == "webrtc-lk":
        # Start fresh LiveKit SFU server on lon-srv
        ssh(srv_ip, "nohup /opt/rtcmp/bin/livekit-server --config /opt/rtcmp/livekit.yaml >/opt/rtcmp/work/run/lk-srv.log 2>&1 </dev/null &")
        time.sleep(1.8)
        # Start local publisher into LiveKit SFU (zero-loss 127.0.0.1)
        pub_cmd = (
            f"nohup env LIVEKIT_API_KEY={LK_API_KEY} LIVEKIT_API_SECRET={LK_API_SECRET} "
            f"/opt/rtcmp/bin/ntcmp-lk pub --lane lk --url ws://127.0.0.1:7880 --room bench --identity pub "
            f"--clip /opt/rtcmp/media/{rung} --fps {FPS} --no-audio --width {w} --height {h} "
            f"--pace 2.5 --duration {TX_DURATION_S + 5} "
            f">/opt/rtcmp/work/run/pub.log 2>&1 </dev/null &"
        )
        ssh(srv_ip, pub_cmd)
        time.sleep(2.2)

        # Snapshot CPU ticks on lon-srv (livekit-server + ntcmp-lk pub)
        srv_cpu0 = float(ssh(srv_ip, measure_remote_cpu_start(srv_ip, ["livekit-server", "ntcmp-lk"])).stdout.strip() or "0")
        t_meas0 = time.monotonic()

        dump_arg = f"--dump-h264 {dump_flag_rx}" if capture_h264 else ""
        sub_cmd = (
            f"env LIVEKIT_API_KEY={LK_API_KEY} LIVEKIT_API_SECRET={LK_API_SECRET} "
            f"/opt/rtcmp/bin/ntcmp-lk sub --lane lk --url ws://{srv_ip}:7880 --room bench --identity sub "
            f"--index /opt/rtcmp/media/{rung}/index.json --no-audio "
            f"--duration {RX_DURATION_S} --skip-seconds {WARMUP_SKIP_S} "
            f"--frames /opt/rtcmp/work/run/frames.csv --report /opt/rtcmp/work/run/rx.json {dump_arg} "
            f">/opt/rtcmp/work/run/rx.log 2>&1 || true"
        )
        rx_cpu_cores = run_wrapped_rx(rx_ip, sub_cmd, timeout=90)

        dt_meas = max(0.001, time.monotonic() - t_meas0)
        srv_cpu1 = float(ssh(srv_ip, measure_remote_cpu_start(srv_ip, ["livekit-server", "ntcmp-lk"])).stdout.strip() or "0")
        srv_cpu_cores = round(max(0.0, srv_cpu1 - srv_cpu0) / dt_meas, 4)

        # Scrape LiveKit SFU Prometheus NACK/PLI/RTP/retransmit counters before stopping
        prom = ssh(
            srv_ip,
            "curl -fsS http://127.0.0.1:7889/metrics 2>/dev/null | grep -E '^livekit_(packet_bytes|packet_total|nack_total|pli_total|retransmit)' | head -n 60 || true",
            check=False,
        ).stdout.strip()
        pub_log = ssh(srv_ip, "tail -n 8 /opt/rtcmp/work/run/pub.log 2>/dev/null || true", check=False).stdout.strip()
        rx_log = ssh(rx_ip, "tail -n 15 /opt/rtcmp/work/run/rx.log 2>/dev/null || true", check=False).stdout.strip()
        rx_txt = ssh(rx_ip, "cat /opt/rtcmp/work/run/rx.json 2>/dev/null || echo '{}'", check=False).stdout
        try:
            rx_j = json.loads(rx_txt)
        except Exception:
            rx_j = {}
        extra_meta = {"rx": rx_j, "pub_log": pub_log, "rx_log": rx_log, "lk_prom_sample": prom[:2500]}

    elif proto in ("rtmp-cubic", "rtmp-bbr"):
        # Start fresh MediaMTX RTMP server on lon-srv
        ssh(srv_ip, "nohup /opt/rtcmp/bin/mediamtx /opt/rtcmp/mediamtx.yml >/opt/rtcmp/work/run/mtx.log 2>&1 </dev/null &")
        time.sleep(1.0)
        # Start zero-loss local RTMP publish paced on exact wall-clock frame schedule
        pub_cmd = (
            f"nohup bash -c '/opt/rtcmp/bin/ntcmp-lk flv --clip /opt/rtcmp/media/{rung} --fps {FPS} --no-audio --duration {TX_DURATION_S + 14} "
            f"| ffmpeg -v warning -probesize 32768 -analyzeduration 200000 -f flv -i pipe:0 -c copy -f flv rtmp://127.0.0.1:1935/live/stream' "
            f">/opt/rtcmp/work/run/pub.log 2>&1 </dev/null &"
        )
        ssh(srv_ip, pub_cmd)
        time.sleep(2.0)

        srv_cpu0 = float(ssh(srv_ip, measure_remote_cpu_start(srv_ip, ["mediamtx", "ntcmp-lk", "ffmpeg"])).stdout.strip() or "0")
        t_meas0 = time.monotonic()

        dump_arg = f"--dump-h264 {dump_flag_rx}" if capture_h264 else ""
        sub_cmd = (
            f"timeout {int(RX_DURATION_S + 4)} bash -c "
            f"'ffmpeg -v warning -probesize 32768 -analyzeduration 200000 -fflags nobuffer -flags low_delay -rw_timeout 12000000 "
            f"-i rtmp://{srv_ip}:1935/live/stream -c:v copy -f flv pipe:1 2>/opt/rtcmp/work/run/ff_rx.log "
            f"| /opt/rtcmp/bin/ntcmp-lk rtmp-sub --index /opt/rtcmp/media/{rung}/index.json "
            f"--duration {RX_DURATION_S} --skip-seconds {WARMUP_SKIP_S} "
            f"--frames /opt/rtcmp/work/run/frames.csv --report /opt/rtcmp/work/run/rx.json {dump_arg}' || true"
        )
        rx_cpu_cores = run_wrapped_rx(rx_ip, sub_cmd, timeout=90)

        dt_meas = max(0.001, time.monotonic() - t_meas0)
        srv_cpu1 = float(ssh(srv_ip, measure_remote_cpu_start(srv_ip, ["mediamtx", "ntcmp-lk", "ffmpeg"])).stdout.strip() or "0")
        srv_cpu_cores = round(max(0.0, srv_cpu1 - srv_cpu0) / dt_meas, 4)

        ff_log = ssh(rx_ip, "tail -n 5 /opt/rtcmp/work/run/ff_rx.log 2>/dev/null || true", check=False).stdout.strip()
        rx_txt = ssh(rx_ip, "cat /opt/rtcmp/work/run/rx.json 2>/dev/null || echo '{}'", check=False).stdout
        try:
            rx_j = json.loads(rx_txt)
        except Exception:
            rx_j = {}
        extra_meta = {"rx": rx_j, "ff_rx_log": ff_log, "tcp_cc": tcp_cc}

    else:
        raise ValueError(proto)

    # Snapshot interface, netem drop proof, & TCP deltas before killing daemons
    srv_rx1, srv_tx1 = read_eth0_bytes(srv_ip)
    rx_rx1, rx_tx1 = read_eth0_bytes(rx_ip)
    tcp_out1, tcp_ret1 = read_tcp_retrans(srv_ip)
    netem_srv_drops = read_netem_drops(srv_ip) if netem_expr else 0
    netem_rx_drops = read_netem_drops(rx_ip) if netem_expr else 0
    wall_s = round(time.monotonic() - t_wall0, 2)

    # Download frames.csv
    local_csv = case_dir / "frames.csv"
    has_csv = ssh(rx_ip, "test -s /opt/rtcmp/work/run/frames.csv && echo ok || echo no", check=False).stdout.strip()
    if has_csv == "ok":
        scp_from(rx_ip, "/opt/rtcmp/work/run/frames.csv", local_csv)

    # Optional visual capture -> encode real decoded MP4 on new-rx and download
    mp4_saved = None
    if capture_h264:
        h264_sz = int(ssh(rx_ip, f"stat -c %s {dump_flag_rx} 2>/dev/null || echo 0", check=False).stdout.strip() or "0")
        if h264_sz > 10_000:
            remote_mp4 = f"/opt/rtcmp/work/run/{case_id}.mp4"
            enc_cmd = (
                f"ffmpeg -v error -y -err_detect ignore_err -fflags +genpts -r {FPS} -i {dump_flag_rx} "
                f"-t 16 -c:v libx264 -preset ultrafast -crf 21 -pix_fmt yuv420p -movflags +faststart {remote_mp4}"
            )
            ssh(rx_ip, enc_cmd, timeout=180, check=False)
            mp4_sz = int(ssh(rx_ip, f"stat -c %s {remote_mp4} 2>/dev/null || echo 0", check=False).stdout.strip() or "0")
            if mp4_sz > 20_000:
                local_mp4 = CAPTURES_DIR / f"{case_id}.mp4"
                scp_from(rx_ip, remote_mp4, local_mp4)
                mp4_saved = str(local_mp4)

    kill_all(srv_ip, rx_ip)
    clear_netem(srv_ip, rx_ip)

    scored = score_frames_csv(local_csv)

    # Wire bytes & overhead
    wire_tx_bytes = max(0, srv_tx1 - srv_tx0)
    wire_rx_bytes = max(0, rx_rx1 - rx_rx0)
    tcp_out_d = max(0, tcp_out1 - tcp_out0)
    tcp_ret_d = max(0, tcp_ret1 - tcp_ret0)

    # Compute protocol overhead accurately (never inflated by missing frames)
    if proto.startswith("wavey-rt"):
        ovh_pct = float(extra_meta.get("tx", {}).get("overhead_pct", 0.0))
    elif proto.startswith("rtmp"):
        ovh_pct = round(100.0 * tcp_ret_d / max(1, tcp_out_d), 2)
    else:
        # WebRTC: parse LiveKit Prometheus outgoing retransmit vs initial bytes (exact NACK/RTX retransmit overhead)
        lk_init_b = 0.0
        lk_ret_b = 0.0
        for line in (extra_meta.get("lk_prom_sample") or "").splitlines():
            if line.startswith("livekit_packet_bytes") and 'direction="outgoing"' in line:
                try:
                    val = float(line.split()[-1])
                except Exception:
                    continue
                if 'transmission="initial"' in line:
                    lk_init_b += val
                elif 'transmission="retransmit"' in line:
                    lk_ret_b += val
        if lk_init_b > 0:
            ovh_pct = round(100.0 * lk_ret_b / lk_init_b, 2)
        else:
            ovh_pct = 0.0

    rec = {
        "case_id": case_id,
        "rung": rung,
        "rung_label": rinfo["label"],
        "imp_id": imp_id,
        "imp_label": imp_label,
        "netem": netem_expr or "clean",
        "netem_srv_drops": netem_srv_drops,
        "netem_rx_drops": netem_rx_drops,
        "proto": proto,
        "wall_s": wall_s,
        "wire_tx_mb": round(wire_tx_bytes / 1e6, 2),
        "wire_rx_mb": round(wire_rx_bytes / 1e6, 2),
        "wire_tx_mbps": round(wire_tx_bytes * 8.0 / max(1.0, RX_DURATION_S) / 1e6, 2),
        "overhead_pct": round(ovh_pct, 2),
        "tcp_retrans_segs": tcp_ret_d if proto.startswith("rtmp") else None,
        "srv_cpu_cores": round(srv_cpu_cores, 3),
        "rx_cpu_cores": round(rx_cpu_cores, 3),
        "mp4_capture": mp4_saved,
        **scored,
        "meta": extra_meta,
    }
    (case_dir / "summary.json").write_text(json.dumps(rec, indent=2) + "\n")

    p50_s = f"{rec['p50_ms']:.1f}" if rec["p50_ms"] is not None else "—"
    p99_s = f"{rec['p99_ms']:.1f}" if rec["p99_ms"] is not None else "—"
    print(
        f"  [{case_id:34s}] deliv={rec['scored_complete']:3d}/{rec['scored_expected']} "
        f"({rec['delivery_pct']:5.1f}%) p50={p50_s:>7s}ms p99={p99_s:>7s}ms "
        f"stall={rec['max_stall_ms']:>6.0f}ms frz={rec['freeze_count']:2d} "
        f"ovh={rec['overhead_pct']:>5.1f}% drp={rec['netem_srv_drops']:5d} cpu={rec['srv_cpu_cores']:.2f}/{rec['rx_cpu_cores']:.2f}c",
        flush=True,
    )
    return rec


def main() -> None:
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    CAPTURES_DIR.mkdir(parents=True, exist_ok=True)
    state = json.loads(LAB_STATE.read_text())
    srv_ip = state["nodes"]["lon-srv"]["public_ipv4"]
    rx_ip = state["nodes"]["new-rx"]["public_ipv4"]
    srv_v6 = get_ipv6(srv_ip)
    rx_v6 = get_ipv6(rx_ip)
    print(f"Fresh Transatlantic Lab: lon-srv ({srv_ip} / {srv_v6}, London) -> new-rx ({rx_ip} / {rx_v6}, Newark)", flush=True)

    env_info = check_steal_and_clock(srv_ip, rx_ip)
    print("Host check:", json.dumps(env_info, indent=2), flush=True)
    setup_server_configs(srv_ip)

    # Full experiment matrix
    plan: list[tuple[str, str, str, str | None, list[str], bool]] = [
        # (rung, imp_id, imp_label, netem_expr, protos, capture_h264)
        # --- Primary 4K @ 25 Mbit/s Live Streaming Rung ---
        ("2160p25", "l0",   "0% Clean WAN",       None,                                            ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk", "rtmp-cubic"], True),
        ("2160p25", "l1",   "1% Random Loss",     "loss random 1%",                                ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk", "rtmp-cubic", "rtmp-bbr"], False),
        ("2160p25", "l2",   "2% Random Loss",     "loss random 2%",                                ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk", "rtmp-cubic", "rtmp-bbr"], True),
        ("2160p25", "l5",   "5% Random Loss",     "loss random 5%",                                ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk", "rtmp-cubic", "rtmp-bbr"], True),
        ("2160p25", "l10",  "10% Random Loss",    "loss random 10%",                               ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk", "rtmp-cubic", "rtmp-bbr"], True),
        ("2160p25", "l15",  "15% Random Loss",    "loss random 15%",                               ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk", "rtmp-bbr"], False),
        ("2160p25", "l20",  "20% Random Loss",    "loss random 20%",                               ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk"], True),
        ("2160p25", "l30",  "30% Random Loss",    "loss random 30%",                               ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk"], False),
        ("2160p25", "ge2",  "2% GE Burst-4",      "loss gemodel 0.5% 25% 100% 0%",                 ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk", "rtmp-cubic"], False),
        ("2160p25", "jit5", "±5ms Jitter + 1%",   "delay 10ms 5ms distribution normal loss random 1%", ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk", "rtmp-cubic"], False),

        # --- Everyday 1080p @ 6 Mbit/s Live Streaming Rung ---
        ("1080p6",  "l0",   "0% Clean WAN",       None,                                           ["wavey-rt-imm", "webrtc-lk", "rtmp-cubic"], False),
        ("1080p6",  "l1",   "1% Random Loss",     "loss random 1%",                               ["wavey-rt-imm", "webrtc-lk", "rtmp-cubic"], False),
        ("1080p6",  "l2",   "2% Random Loss",     "loss random 2%",                               ["wavey-rt-imm", "webrtc-lk", "rtmp-cubic", "rtmp-bbr"], False),
        ("1080p6",  "l5",   "5% Random Loss",     "loss random 5%",                               ["wavey-rt-imm", "webrtc-lk", "rtmp-cubic", "rtmp-bbr"], False),
        ("1080p6",  "l10",  "10% Random Loss",    "loss random 10%",                              ["wavey-rt-imm", "webrtc-lk", "rtmp-cubic"], False),
        ("1080p6",  "l20",  "20% Random Loss",    "loss random 20%",                              ["wavey-rt-imm", "webrtc-lk"], False),
        ("1080p6",  "ge2",  "2% GE Burst-4",      "loss gemodel 0.5% 25% 100% 0%",                ["wavey-rt-imm", "webrtc-lk", "rtmp-cubic"], False),

        # --- Broadcast 4K @ 100 Mbit/s Mezzanine Rung ---
        ("2160p100", "l0",  "0% Clean WAN",       None,                                           ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk", "rtmp-cubic"], False),
        ("2160p100", "l1",  "1% Random Loss",     "loss random 1%",                               ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk", "rtmp-cubic"], False),
        ("2160p100", "l5",  "5% Random Loss",     "loss random 5%",                               ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk", "rtmp-cubic"], False),
        ("2160p100", "l10", "10% Random Loss",    "loss random 10%",                              ["wavey-rt-imm", "wavey-rt-tsbpd", "webrtc-lk"], False),
        ("2160p100", "l20", "20% Random Loss",    "loss random 20%",                              ["wavey-rt-imm", "wavey-rt-tsbpd"], False),
    ]

    only_filter = os.environ.get("ONLY_CASES", "").strip()
    all_results: list[dict] = []
    results_file = DATA_DIR / "results.json"
    if results_file.exists():
        try:
            prev = json.loads(results_file.read_text())
            if isinstance(prev, dict) and isinstance(prev.get("cases"), list):
                all_results = prev["cases"]
        except Exception:
            pass
    done_ids = {r["case_id"] for r in all_results}

    try:
        for rung, imp_id, imp_label, netem_expr, protos, do_cap in plan:
            print(f"\n=== {rung} ({RUNGS[rung]['label']}) · {imp_label} ===", flush=True)
            for proto in protos:
                cid = f"{rung}_{imp_id}_{proto}"
                if only_filter and only_filter not in cid:
                    continue
                if cid in done_ids and not os.environ.get("FORCE_RERUN"):
                    print(f"  [{cid:34s}] SKIP (already completed)", flush=True)
                    continue
                cap = do_cap and proto in ("wavey-rt-imm", "webrtc-lk", "rtmp-cubic")
                rec = run_case(srv_ip, rx_ip, rung, imp_id, imp_label, netem_expr, proto, capture_h264=cap, srv_v6=srv_v6, rx_v6=rx_v6)
                all_results = [r for r in all_results if r["case_id"] != cid]
                all_results.append(rec)
                done_ids.add(cid)
                # Persist incrementally after every single case
                payload = {
                    "run_id": "wrt-webrtc-rtmp-20261221",
                    "updated_at": datetime.now(timezone.utc).isoformat(),
                    "environment": env_info,
                    "cases": all_results,
                }
                results_file.write_text(json.dumps(payload, indent=2) + "\n")
    finally:
        kill_all(srv_ip, rx_ip)
        clear_netem(srv_ip, rx_ip)
        set_tcp_cc(srv_ip, rx_ip, "cubic")

    print(f"\nALL_CASES_DONE ({len(all_results)} total cases saved to {results_file})", flush=True)


if __name__ == "__main__":
    main()
