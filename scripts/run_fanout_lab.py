#!/usr/bin/env python3
"""High-Concurrency Multi-Contributor -> Massive Audience Fanout & Work-Stealing Lab.

Saturates 5 server engines head-to-head on dedicated 8-core AMD EPYC Arch Linux Linodes:
  - rust-mio      (Rust mio thread-per-core sharded: contiguous, striped & split; split is the server's
                   default and, for uniform audiences, the same assignment as contiguous)
  - rust-uring    (Rust io_uring thread-per-core sharded: the rust-mio server with viewer feedback
                   through multishot receive (no epoll, no recvmmsg) and GSO trains built in the
                   ring's send arena, one unconnected socket per shard; contiguous, striped & split.
                   Serves through rust-mio's epoll path, and says so in its JSON line's "datapath",
                   where the kernel has no usable io_uring: such a run is reported under the engine
                   name "<engine>[epoll]", with a warning)
  - rust-tokio    (Rust tokio multi-threaded work-stealing async tasks + broadcast + exact timers)
  - blood-uring   (Pure Blood io_uring thread-per-core sharded + push_recvmsg_mshot + push_send_to_gso + UringWake)
  - blood-pool    (Pure Blood PoolTasks dynamic atomic chunk work-stealing + per-chunk fds + recvmmsg + send_to_gso)

Topology (3x g6-dedicated-8, 8 dedicated EPYC cores / 16 GB RAM each):
  - lon-tx  (gb-lon,     London):    contributors (4..16) + optional EU audience half (~12 ms RTT to Frankfurt)
  - fra-srv (eu-central, Frankfurt): fanout server under test (all 5 engines, 8 cores)
  - new-aud (us-east,    Newark):    transatlantic audience (~90 ms RTT to Frankfurt) + heterogeneous tc netem tiers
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

DATA_DIR = Path.home() / "needletail-data" / "wrt-fanout-20261223"
STATE_FILE = DATA_DIR / "lab-state.json"
SSH_KEY = str(Path.home() / ".ssh" / "id_ed25519_codex_linode")
KNOWN_HOSTS = str(DATA_DIR / "known_hosts")

RUST_BIN = "/root/wavey-rt/target/release/examples/fanout_bench"
# The tokio comparison server is a crate of its own, outside the workspace:
#   cargo build --release --manifest-path tools/fanout-tokio/Cargo.toml
RUST_TOKIO_BIN = "/root/wavey-rt/tools/fanout-tokio/target/release/fanout-tokio"
# The command lines of the lab's programs, for pgrep/pkill -f: every server
# (to wait for its end), and everything a hung run may have left behind. The
# brackets keep a pattern from matching the shell that carries it.
SERVERS_RE = "[f]anout_bench server-|[f]anout-tokio server-|[w]avey-rt-blood-fanout server-"
LEFTOVERS_RE = "[f]anout_bench|[f]anout-tokio|[w]avey-rt-blood-fanout"
BLOOD_BIN = "/root/wavey-rt-blood-fanout"
# The server binary of the engine rust-mio-base: an earlier build of
# fanout_bench, to compare a change with in the same interleaved run
# (--variant base=rust-mio-base). The peers are always RUST_BIN's.
RUST_BASE_BIN = os.environ.get("FANOUT_RUST_BASE_BIN", "/root/wavey-rt-base/target/release/examples/fanout_bench")
# Extra server-uring options for the rust-uring engines (default: none), to
# try its variants without a new engine name, e.g.
#   FANOUT_RUST_URING_ARGS="--uring-sock connected"   a connected socket per viewer
#   FANOUT_RUST_URING_ARGS="--hold-trains 1"          every train sent as soon as it is built
RUST_URING_EXTRA = os.environ.get("FANOUT_RUST_URING_ARGS", "").strip()
# Engines defined on the command line (--variant NAME=ENGINE:ARGS): a known
# engine with further server options, run beside the others in every scenario.
VARIANTS: dict[str, tuple[str, str]] = {}


def load_ips() -> dict[str, str]:
    st = json.loads(STATE_FILE.read_text())
    return {name: info["public_ipv4"] for name, info in st["nodes"].items()}


def ssh_cmd_base() -> list[str]:
    return [
        "ssh", "-i", SSH_KEY,
        "-o", "BatchMode=yes",
        "-o", "StrictHostKeyChecking=no",
        "-o", f"UserKnownHostsFile={KNOWN_HOSTS}",
        "-o", "ConnectTimeout=10",
        "-o", "ControlMaster=auto",
        "-o", "ControlPath=/tmp/wrt_fo_ssh_%r_%h_%p",
        "-o", "ControlPersist=600",
    ]


def ssh(ip: str, cmd: str, timeout: int = 120, check: bool = True) -> subprocess.CompletedProcess:
    full = f"ulimit -n 65536; {cmd}"
    res = subprocess.run(
        ssh_cmd_base() + [f"root@{ip}", full],
        capture_output=True, text=True, timeout=timeout,
    )
    if check and res.returncode != 0:
        raise RuntimeError(f"SSH {ip} rc={res.returncode}:\nCMD: {cmd}\nSTDOUT: {res.stdout}\nSTDERR: {res.stderr}")
    return res


def parse_json_line(text: str) -> dict:
    for line in reversed(text.splitlines()):
        s = line.strip()
        if s.startswith("{") and s.endswith("}"):
            try:
                return json.loads(s)
            except json.JSONDecodeError:
                pass
    return {"raw": text[-400:]}


def clear_netem(ips: list[str]) -> None:
    script = (
        "DEV=$(ip route show default | awk '{print $5; exit}'); "
        "tc qdisc del dev $DEV root 2>/dev/null || true; "
        "tc qdisc del dev $DEV ingress 2>/dev/null || true; "
        "tc qdisc del dev ifb0 root 2>/dev/null || true"
    )
    procs = [subprocess.Popen(ssh_cmd_base() + [f"root@{ip}", script], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) for ip in set(ips)]
    for p in procs:
        p.wait(timeout=15)


def set_ingress_tiers(rx_ip: str, src_ip: str, tiers: list[tuple[int, int, str]]) -> None:
    """Apply heterogeneous per-port-bitmask tc netem tiers on rx_ip ingress via ifb0.

    tiers: list of (dport_val_hex_int, dport_mask_hex_int, netem_expr), e.g.:
      [(0x5080, 0xffc0, "loss 5%"), (0x50c0, 0xffc0, "loss 10%")]
    Unmatched ports pass cleanly through prio band 1 (0% loss).

    Give the rate alone. With a correlation as a second number netem does not keep to the
    rate: "loss 5% 25%" loses 0.2%, 10% loses 1.7% and 15% loses 5%. The runs of 23 and
    25 December 2026 had that. netem on ifb0 also sees packets after Linux has joined them
    (UDP_GRO), and then drops several at a time.
    """
    if not tiers:
        return
    bands = len(tiers) + 1
    lines = [
        "set -e",
        "modprobe ifb numifbs=1 2>/dev/null || true",
        "ip link show ifb0 >/dev/null 2>&1 || ip link add ifb0 type ifb",
        "ip link set dev ifb0 up",
        "DEV=$(ip route show default | awk '{print $5; exit}')",
        "tc qdisc del dev $DEV ingress 2>/dev/null || true",
        "tc qdisc del dev ifb0 root 2>/dev/null || true",
        "tc qdisc add dev $DEV handle ffff: ingress",
        f"tc filter add dev $DEV parent ffff: protocol ip u32 match ip src {src_ip}/32 match ip protocol 17 0xff action mirred egress redirect dev ifb0",
        f"tc qdisc add dev ifb0 root handle 1: prio bands {bands} priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0",
        "tc qdisc add dev ifb0 parent 1:1 handle 10: pfifo limit 20000",
    ]
    for idx, (val, mask, expr) in enumerate(tiers, start=2):
        h = idx * 10
        lines.append(f"tc qdisc add dev ifb0 parent 1:{idx} handle {h}: netem {expr} limit 20000")
        lines.append(
            f"tc filter add dev ifb0 parent 1: protocol ip prio 1 u32 "
            f"match ip protocol 17 0xff match ip dport 0x{val:04x} 0x{mask:04x} flowid 1:{idx}"
        )
    ssh(rx_ip, "\n".join(lines), timeout=30)


def set_ingress_uniform(rx_ip: str, src_ip: str, netem_expr: str) -> None:
    lines = [
        "set -e",
        "modprobe ifb numifbs=1 2>/dev/null || true",
        "ip link show ifb0 >/dev/null 2>&1 || ip link add ifb0 type ifb",
        "ip link set dev ifb0 up",
        "DEV=$(ip route show default | awk '{print $5; exit}')",
        "tc qdisc del dev $DEV ingress 2>/dev/null || true",
        "tc qdisc del dev ifb0 root 2>/dev/null || true",
        "tc qdisc add dev $DEV handle ffff: ingress",
        f"tc filter add dev $DEV parent ffff: protocol ip u32 match ip src {src_ip}/32 match ip protocol 17 0xff action mirred egress redirect dev ifb0",
        f"tc qdisc add dev ifb0 root netem {netem_expr} limit 20000",
    ]
    ssh(rx_ip, "\n".join(lines), timeout=30)


def server_cmd_for(
    engine: str,
    contribs: int,
    aud_groups_arg: str,
    workers: int,
    secs: int,
    heavy_viewers: int = 0,
    ring_slots: int = 1024,
    mode: str = "immediate",
    fec: str = "adaptive",
    encrypt: int = 1,
    gso: int = 1,
    chunk_size: int = 8,
    contrib_rtt: int = 14,
    contrib_lat: int = 50,
) -> str:
    if engine in VARIANTS:
        base, extra = VARIANTS[engine]
        kw = dict(heavy_viewers=heavy_viewers, ring_slots=ring_slots, mode=mode, fec=fec, encrypt=encrypt, gso=gso,
                  chunk_size=chunk_size, contrib_rtt=contrib_rtt, contrib_lat=contrib_lat)
        return f"{server_cmd_for(base, contribs, aud_groups_arg, workers, secs, **kw)} {extra}".rstrip()
    common = (
        f"--listen-ip 0.0.0.0 --contrib-base 19000 --contribs {contribs} "
        f"--aud-groups {aud_groups_arg} --heavy-viewers {heavy_viewers} "
        f"--workers {workers} --secs {secs} --ring-slots {ring_slots} "
        f"--contrib-rtt-ms {contrib_rtt} --contrib-lat-ms {contrib_lat} "
        f"--mode {mode} --fec {fec} --encrypt {encrypt} --gso {gso}"
    )
    if engine == "rust-mio":
        return f"{RUST_BIN} server-mio --shard-mode contiguous {common}"
    if engine == "rust-mio-base":
        return f"{RUST_BASE_BIN} server-mio --shard-mode contiguous {common}"
    if engine == "rust-mio-striped":
        return f"{RUST_BIN} server-mio --shard-mode striped {common}"
    if engine == "rust-mio-split":
        return f"{RUST_BIN} server-mio --shard-mode split {common}"
    # No scenario lists these two: add them with --variant, e.g.
    # --variant 'dealt=rust-mio-dealt:--serve-stats 1'.
    if engine == "rust-mio-dealt":
        return f"{RUST_BIN} server-mio --shard-mode dealt {common}"
    # The work-stealing experiment, which is not in this tree: RUST_BASE_BIN
    # has to be a build of commit f98a783.
    if engine == "rust-mio-steal":
        return f"{RUST_BASE_BIN} server-mio --shard-mode steal {common}"
    if engine == "rust-uring":
        return f"{RUST_BIN} server-uring --shard-mode contiguous {common} {RUST_URING_EXTRA}".rstrip()
    if engine == "rust-uring-striped":
        return f"{RUST_BIN} server-uring --shard-mode striped {common} {RUST_URING_EXTRA}".rstrip()
    if engine == "rust-uring-split":
        return f"{RUST_BIN} server-uring --shard-mode split {common} {RUST_URING_EXTRA}".rstrip()
    if engine == "rust-tokio":
        return f"{RUST_TOKIO_BIN} server-tokio {common}"
    if engine == "blood-uring":
        return f"{BLOOD_BIN} server-uring --shard-mode contiguous {common}"
    if engine == "blood-uring-striped":
        return f"{BLOOD_BIN} server-uring --shard-mode striped {common}"
    if engine == "blood-pool":
        return f"BLOOD_THREADS={workers} {BLOOD_BIN} server-pool --chunk-size {chunk_size} {common}"
    raise ValueError(f"unknown engine: {engine}")


def server_problem(engine: str, srv_j: dict) -> str:
    """Why a run must not be read as a result of `engine`, or ""."""
    if not srv_j.get("role"):
        return f"the server printed no result: {srv_j.get('raw', '')!r}"
    base = VARIANTS.get(engine, (engine, ""))[0]
    if base.startswith("rust-uring") and srv_j.get("datapath") != "io_uring":
        return f"served through {srv_j.get('datapath', 'an unknown datapath')}, not io_uring"
    if srv_j.get("ring_errors", 0):
        return f"{srv_j['ring_errors']} failed io_uring_enter calls, ran {srv_j.get('wall_s')} s"
    return ""


def run_fanout_case(
    ips: dict[str, str],
    label: str,
    engine: str,
    contribs: int,
    aud_hosts: list[dict],
    fps: int,
    secs: int,
    frame_bytes: int,
    rate_mbps: float = 4.0,
    workers: int = 8,
    heavy_viewers: int = 0,
    heavy_mult: int = 1,
    ring_slots: int = 1024,
    mode: str = "immediate",
    fec: str = "adaptive",
    encrypt: int = 1,
    gso: int = 1,
    chunk_size: int = 8,
    contrib_netem: str | None = None,
    delay_stats: int = 1,
) -> dict:
    """Execute one full multi-region fanout benchmark run across all 3 Linodes.

    aud_hosts: list of dicts:
      {
        "node": "new-aud" | "lon-tx",
        "base_port": 20480,
        "viewers": 256,
        "viewer_offset": 0,
        "rtt_ms": 90,
        "lat_ms": 180,
        "churn_viewers": 0,
        "churn_ms": 250,
        "churn_align": 0,
        "tiers": [(0x5080, 0xffc0, "loss 5%"), ...],
        "aud_workers": 8,
      }
    """
    lon_ip = ips["lon-tx"]
    fra_ip = ips["fra-srv"]
    new_ip = ips["new-aud"]
    all_ips = [lon_ip, fra_ip, new_ip]
    clear_netem(all_ips)

    try:
        # Configure tc netem tiers on audience hosts and optional contributor loss on fra-srv
        if contrib_netem:
            set_ingress_uniform(fra_ip, lon_ip, contrib_netem)
        for ah in aud_hosts:
            if ah.get("tiers"):
                set_ingress_tiers(ips[ah["node"]], fra_ip, ah["tiers"])

        # Kill any lingering binaries across all nodes
        for ip in all_ips:
            ssh(ip, f"pkill -9 -f '{LEFTOVERS_RE}' 2>/dev/null || true; rm -f /tmp/fo_*.out", check=False)

        # Build --aud-groups string for server
        aud_groups_parts = []
        for ah in aud_hosts:
            hip = ips[ah["node"]]
            aud_groups_parts.append(f"{hip}:{ah['base_port']}:{ah['viewers']}:{ah['rtt_ms']}:{ah['lat_ms']}")
        aud_groups_arg = ",".join(aud_groups_parts)

        # Start aud-rx on each audience host
        for idx, ah in enumerate(aud_hosts):
            hip = ips[ah["node"]]
            aw = ah.get("aud_workers", 8)
            cmd = (
                f"nohup bash -c 'ulimit -n 65536; {RUST_BIN} aud-rx --listen-ip 0.0.0.0 "
                f"--base-port {ah['base_port']} --viewers {ah['viewers']} --viewer-offset {ah['viewer_offset']} "
                f"--contribs {contribs} --heavy-viewers {heavy_viewers} "
                f"--churn-viewers {ah.get('churn_viewers', 0)} --churn-ms {ah.get('churn_ms', 250)} "
                f"--churn-align {ah.get('churn_align', 0)} --delay-stats {delay_stats} "
                f"--fps {fps} --secs {secs} --wait-s {secs + 5} "
                f"--rtt-ms {ah['rtt_ms']} --latency-ms {ah['lat_ms']} --ring-slots {ring_slots} "
                f"--mode {mode} --fec {fec} --encrypt {encrypt} --workers {aw}' "
                f">/tmp/fo_aud_{idx}.out 2>&1 </dev/null &"
            )
            ssh(hip, cmd)

        # Start fanout server on fra-srv
        srv_secs = secs + 3
        srv_inner = server_cmd_for(
            engine=engine,
            contribs=contribs,
            aud_groups_arg=aud_groups_arg,
            workers=workers,
            secs=srv_secs,
            heavy_viewers=heavy_viewers,
            ring_slots=ring_slots,
            mode=mode,
            fec=fec,
            encrypt=encrypt,
            gso=gso,
            chunk_size=chunk_size,
        )
        ssh(fra_ip, f"nohup bash -c 'ulimit -n 65536; {srv_inner}' >/tmp/fo_srv.out 2>&1 </dev/null &")
        time.sleep(0.65)

        # Run contrib-tx on lon-tx synchronously
        tx_workers = min(4, max(1, contribs))
        tx_cmd = (
            f"{RUST_BIN} contrib-tx --dest-ip {fra_ip} --base-port 19000 "
            f"--contribs {contribs} --rate-mbps {rate_mbps} --heavy-viewers {heavy_viewers} --heavy-mult {heavy_mult} "
            f"--fps {fps} --secs {secs} "
            f"--rtt-ms 14 --latency-ms 50 --mode {mode} --fec {fec} "
            f"--encrypt {encrypt} --gso 1 --workers {tx_workers} --delay-stats {delay_stats}"
        )
        tx_res = ssh(lon_ip, tx_cmd, timeout=secs + 40, check=False)

        # Wait for fra-srv and all aud-rx processes to finish cleanly
        for _ in range(60):
            s_chk = ssh(fra_ip, f"pgrep -f '{SERVERS_RE}' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
            a_done = True
            for ah in aud_hosts:
                chk = ssh(ips[ah["node"]], "pgrep -f '[a]ud-rx' >/dev/null && echo RUN || echo DONE", check=False).stdout.strip()
                if chk != "DONE":
                    a_done = False
            if s_chk == "DONE" and a_done:
                break
            time.sleep(0.3)

        tx_j = parse_json_line(tx_res.stdout)
        srv_j = parse_json_line(ssh(fra_ip, "cat /tmp/fo_srv.out", check=False).stdout)
        aud_js = []
        for idx, ah in enumerate(aud_hosts):
            aj = parse_json_line(ssh(ips[ah["node"]], f"cat /tmp/fo_aud_{idx}.out", check=False).stdout)
            aj["node"] = ah["node"]
            aud_js.append(aj)

        # Aggregate audience telemetry
        tot_f = sum(a.get("frames_total", 0) for a in aud_js)
        ok_f = sum(a.get("frames_ok", 0) for a in aud_js)
        bad_f = sum(a.get("frames_bad", 0) for a in aud_js)
        st_bad = sum(a.get("steady_frames_bad", 0) for a in aud_js)
        st_tot = sum(a.get("steady_frames_total", 0) for a in aud_js)
        hv_ok = sum(a.get("heavy_frames_ok", 0) for a in aud_js)
        hv_tot = sum(a.get("heavy_frames_total", 0) for a in aud_js)
        bs = sum(a.get("bad_stamps", 0) for a in aud_js)
        fec_r = sum(a.get("pkts_fec_recovered", 0) for a in aud_js)
        joins = sum(a.get("churn_joins", 0) for a in aud_js)
        p99 = max((a.get("jit_p99_ms", 0.0) for a in aud_js), default=0.0)
        st_p99 = max((a.get("steady_jit_p99_ms", 0.0) for a in aud_js), default=0.0)
        hv_p99 = max((a.get("heavy_jit_p99_ms", 0.0) for a in aud_js), default=0.0)
        jn_p99 = max((a.get("churn_join_p99_ms", 0.0) for a in aud_js), default=0.0)
        aud_cpu = sum(a.get("cpu_ms", 0.0) for a in aud_js)

        # How far a viewer is behind the first viewer of its host to have the
        # same frame: the worst host's figures, over viewers that do not
        # re-key (None: there are no such viewers, or --delay-stats 0).
        # delay_*, in "audiences", has the offset between the clocks of two
        # hosts in it: compare engines by it, do not read it as a latency.
        measured = [a for a in aud_js if a.get("steady_frames_ok") and "last_p50_ms" in a]
        behind = {k: max((a[k] for a in measured), default=None) for k in ("behind_p50_ms", "behind_p95_ms", "last_p50_ms", "last_p95_ms")}
        last = f"{behind['last_p50_ms']:5.2f}ms" if measured else "-"

        problem = server_problem(engine, srv_j)
        # Whatever groups the results by engine must not mix these in.
        ran_as = f"{engine}[epoll]" if srv_j.get("impl") == "rust-uring" and srv_j.get("datapath") == "epoll" else engine

        wcpus = srv_j.get("per_worker_cpu_ms", [])
        skew = (max(wcpus) / max(min(wcpus), 0.1)) if wcpus and min(wcpus) > 0 else 0.0
        dlv_pct = (100.0 * ok_f / tot_f) if tot_f > 0 else 0.0

        print(
            f"  [{label:<24} {engine:<19}] "
            f"ok={ok_f}/{tot_f} ({dlv_pct:6.2f}%) bad={bad_f:<4} bs={bs} "
            f"out={srv_j.get('out_wire_mbps', 0):6.1f}M p99={p99:6.2f}ms last={last:>7} "
            f"srv_cpu={srv_j.get('cpu_ms', 0):6.0f}ms(u={srv_j.get('user_ms', 0):5.0f} s={srv_j.get('sys_ms', 0):5.0f}) "
            f"rss={srv_j.get('rss_mb', 0):5.1f}M skew={skew:4.2f}x "
            f"hs={srv_j.get('churn_handshakes', 0)}/{joins} aud_cpu={aud_cpu:5.0f}ms",
            flush=True,
        )
        if problem:
            print(f"  WARNING: this is not a {engine} result: {problem}", flush=True)
        return {
            "label": label,
            "engine": ran_as,
            "engine_requested": engine,
            "problem": problem,
            "contribs": contribs,
            "viewers": sum(a["viewers"] for a in aud_hosts),
            "workers": workers,
            "heavy_viewers": heavy_viewers,
            "heavy_mult": heavy_mult,
            "tx": tx_j,
            "server": srv_j,
            "audiences": aud_js,
            "summary": {
                "frames_ok": ok_f,
                "frames_total": tot_f,
                "frames_bad": bad_f,
                "delivery_pct": round(dlv_pct, 4),
                "steady_frames_bad": st_bad,
                "steady_frames_total": st_tot,
                "heavy_frames_ok": hv_ok,
                "heavy_frames_total": hv_tot,
                "bad_stamps": bs,
                "fec_recovered": fec_r,
                "jit_p99_ms": p99,
                "steady_jit_p99_ms": st_p99,
                "heavy_jit_p99_ms": hv_p99,
                "churn_joins": joins,
                "churn_join_p99_ms": jn_p99,
                "out_wire_mbps": srv_j.get("out_wire_mbps", 0.0),
                "srv_cpu_ms": srv_j.get("cpu_ms", 0.0),
                "srv_user_ms": srv_j.get("user_ms", 0.0),
                "srv_sys_ms": srv_j.get("sys_ms", 0.0),
                "srv_rss_mb": srv_j.get("rss_mb", 0.0),
                "srv_vol_ctx": srv_j.get("vol_ctx", 0),
                "srv_invol_ctx": srv_j.get("invol_ctx", 0),
                "worker_skew": round(skew, 3),
                "datapath": srv_j.get("datapath", ""),
                "uring_sock": srv_j.get("uring_sock", ""),
                "ring_errors": srv_j.get("ring_errors", 0),
                **behind,
                "aud_cpu_ms": aud_cpu,
            },
        }
    finally:
        clear_netem(all_ips)


def setup_nodes(ips: dict[str, str]) -> None:
    print("== Setting up Arch Linux build deps + kernel UDP tuning on all 3 nodes ==", flush=True)
    sysctl_cmd = """
set -e
sysctl -w net.core.rmem_max=67108864 net.core.wmem_max=67108864 \
          net.core.rmem_default=262144 net.core.wmem_default=262144 \
          net.core.netdev_max_backlog=250000 net.core.optmem_max=4194304 \
          net.ipv4.udp_mem="262144 524288 1048576" >/dev/null
uname -a
lscpu | grep -E "Model name|CPU\\(s\\):" | head -n 4
free -h | head -n 2
"""
    for name, ip in ips.items():
        print(f"-- {name} ({ip}) --", flush=True)
        out = ssh(ip, sysctl_cmd, timeout=60).stdout.strip()
        print(out, flush=True)

    # Install Rust + Clang + iproute2 + git + rsync on all 3 nodes in parallel
    pkg_cmd = """
set -e
pacman -Sy --noconfirm --needed base-devel clang lld llvm rustup iproute2 rsync git curl jq >/dev/null 2>&1
if ! rustc --version >/dev/null 2>&1; then
  rustup default stable >/dev/null 2>&1
fi
echo "RUST=$(rustc --version) CLANG=$(clang --version | head -n 1)"
"""
    procs = {}
    for name, ip in ips.items():
        procs[name] = subprocess.Popen(ssh_cmd_base() + [f"root@{ip}", pkg_cmd], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    for name, p in procs.items():
        out, err = p.communicate(timeout=300)
        if p.returncode != 0:
            raise RuntimeError(f"pkg install failed on {name}: {out}\n{err}")
        print(f"  {name}: {out.strip()}", flush=True)

    # Install blood toolchain on fra-srv (only fra-srv runs Blood servers)
    fra_ip = ips["fra-srv"]
    blood_inst = """
set -e
export PATH="$HOME/.blood/bin:$PATH"
if ! command -v blood >/dev/null 2>&1; then
  curl -fsSL https://github.com/anomalyco/blood/raw/HEAD/tools/install/install.sh | sh >/dev/null 2>&1
fi
export PATH="$HOME/.blood/bin:$PATH"
blood --version
"""
    out = ssh(fra_ip, blood_inst, timeout=180).stdout.strip()
    print(f"  fra-srv blood: {out}", flush=True)


def sync_and_build(ips: dict[str, str]) -> None:
    print("== Syncing wavey-rt & blood stdlib and building native EPYC binaries ==", flush=True)
    wrt_src = "/Users/jamieb/wavey.ai/wavey-rt/"
    blood_src = "/Users/jamieb/wavey.ai/blood/std/"
    rsync_ssh = f"ssh -i {SSH_KEY} -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile={KNOWN_HOSTS}"

    # Sync wavey-rt to all 3 nodes in parallel
    rprocs = []
    for name, ip in ips.items():
        rprocs.append((name, subprocess.Popen([
            "rsync", "-az", "--delete",
            "--exclude", "target", "--exclude", ".git", "--exclude", "experiments/blood/.blood",
            "-e", rsync_ssh, wrt_src, f"root@{ip}:/root/wavey-rt/",
        ])))
    # Sync blood stdlib directly into /root/blood-repo/std (real dir, not symlink) and package.blood
    rprocs.append(("fra-blood-std", subprocess.Popen([
        "rsync", "-az", "--delete",
        "-e", rsync_ssh, blood_src, f"root@{ips['fra-srv']}:/root/blood-repo/std/",
    ])))
    rprocs.append(("fra-blood-pkg", subprocess.Popen([
        "rsync", "-az",
        "-e", rsync_ssh, "/Users/jamieb/wavey.ai/blood/package.blood", f"root@{ips['fra-srv']}:/root/blood-repo/package.blood",
    ])))
    for name, p in rprocs:
        if p.wait(timeout=180) != 0:
            raise RuntimeError(f"rsync failed for {name}")
    print("  rsync complete", flush=True)

    # Build Rust natively on all 3 nodes + Blood on fra-srv in parallel
    # (without default features, as tools/fanout-tokio builds: one crypto for both)
    rust_build = 'set -e; export PATH="$HOME/.cargo/bin:$PATH"; cd /root/wavey-rt && RUSTFLAGS="-C target-cpu=native" cargo build --release --no-default-features -p wavey-rt-mio --example fanout_bench && RUSTFLAGS="-C target-cpu=native" cargo build --release --manifest-path tools/fanout-tokio/Cargo.toml'
    blood_build = (
        'set -e; export PATH="$HOME/.blood/bin:$PATH"; '
        'printf \'Workspace {\n    members: ["std"]\n}\n\' > /root/blood-repo/workspace.blood; '
        'if [ ! -f /tmp/fo_std_store/sysroot.k2 ] || [ -n "$(find /root/blood-repo/std -newer /tmp/fo_std_store/sysroot.k2 -print -quit 2>/dev/null)" ]; then '
        '  rm -rf /tmp/fo_std_store && (cd /root/blood-repo && blood build --std-store /tmp/fo_std_store); '
        'fi; '
        '(cd /root/wavey-rt/experiments/blood && BLOOD_STD_STORE=/tmp/fo_std_store blood build --release --opt 3 --lto thin -o /root/wavey-rt-blood-fanout)'
    )
    bprocs = {}
    for name, ip in ips.items():
        cmd = f"{rust_build} && {blood_build}" if name == "fra-srv" else rust_build
        bprocs[name] = subprocess.Popen(ssh_cmd_base() + [f"root@{ip}", cmd], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    for name, p in bprocs.items():
        out, err = p.communicate(timeout=360)
        if p.returncode != 0:
            raise RuntimeError(f"build failed on {name}:\n{out}\n{err}")
        print(f"  {name}: build OK", flush=True)


def build_scenarios(ips: dict[str, str], phase: str) -> list[dict]:
    """Define the saturation & work-stealing shootout matrix."""
    if phase == "smoke":
        return [
            {
                "label": "S0-256v-clean-smoke",
                "engines": ["rust-mio", "rust-uring", "rust-tokio", "blood-uring", "blood-pool"],
                "reps": 1,
                "contribs": 4,
                "fps": 24,
                "secs": 6,
                "frame_bytes": 16000,
                "aud_hosts": [
                    {"node": "new-aud", "base_port": 20480, "viewers": 256, "viewer_offset": 0, "rtt_ms": 92, "lat_ms": 180, "aud_workers": 8},
                ],
            },
        ]

    if phase == "matrix":
        return [
            # F1: 4 contribs -> 256 heterogeneous viewers (~0.8 Gbps out): 50% clean / 25% 5% loss / 25% 10% loss
            {
                "label": "F1-256v-hetero",
                "engines": ["rust-mio", "rust-uring", "rust-tokio", "blood-uring", "blood-pool"],
                "reps": 2,
                "contribs": 4,
                "fps": 24,
                "secs": 8,
                "frame_bytes": 16000,
                "aud_hosts": [
                    {
                        "node": "new-aud", "base_port": 20480, "viewers": 256, "viewer_offset": 0,
                        "rtt_ms": 92, "lat_ms": 200, "aud_workers": 8,
                        "tiers": [
                            (0x5080, 0xffc0, "loss 5%"),
                            (0x50c0, 0xffc0, "loss 10%"),
                        ],
                    },
                ],
            },
            # F2: 8 contribs -> 512 multi-continent heterogeneous viewers (~1.6 Gbps out)
            #     256 in London (12 ms RTT: 128 clean + 64 @ 5% + 64 @ 10%)
            #     256 in Newark (92 ms RTT: 128 clean + 64 @ 5% + 64 @ 10%)
            {
                "label": "F2-512v-2region-hetero",
                "engines": ["rust-mio", "rust-uring", "rust-tokio", "blood-uring", "blood-pool"],
                "reps": 2,
                "contribs": 8,
                "fps": 24,
                "secs": 8,
                "frame_bytes": 16000,
                "aud_hosts": [
                    {
                        "node": "lon-tx", "base_port": 20480, "viewers": 256, "viewer_offset": 0,
                        "rtt_ms": 14, "lat_ms": 80, "aud_workers": 6,
                        "tiers": [
                            (0x5080, 0xffc0, "loss 5%"),
                            (0x50c0, 0xffc0, "loss 10%"),
                        ],
                    },
                    {
                        "node": "new-aud", "base_port": 20480, "viewers": 256, "viewer_offset": 256,
                        "rtt_ms": 92, "lat_ms": 200, "aud_workers": 8,
                        "tiers": [
                            (0x5080, 0xffc0, "loss 5%"),
                            (0x50c0, 0xffc0, "loss 10%"),
                        ],
                    },
                ],
            },
            # F4: SKEWED HEAVY-LOSS WORK-STEALING STRESS (8 contribs -> 512 viewers):
            #     Viewers 0..127 (all on contiguous block, 25% of viewers) get 3x bitrate + 15% real loss!
            #     Viewers 128..511 get 1x bitrate + 0% loss!
            #     Tests contiguous static vs striped static vs Tokio work-stealing vs Blood PoolTasks work-stealing!
            {
                "label": "F4-512v-skew-15pct",
                "engines": ["rust-mio", "rust-mio-striped", "rust-mio-split", "rust-uring", "rust-uring-striped", "rust-uring-split", "rust-tokio", "blood-uring", "blood-uring-striped", "blood-pool"],
                "reps": 2,
                "contribs": 8,
                "fps": 24,
                "secs": 8,
                "frame_bytes": 12000,
                "heavy_viewers": 128,
                "heavy_mult": 3,
                "aud_hosts": [
                    {
                        "node": "new-aud", "base_port": 20480, "viewers": 256, "viewer_offset": 0,
                        "rtt_ms": 92, "lat_ms": 220, "aud_workers": 8,
                        "tiers": [
                            (0x5000, 0xff80, "loss 15%"),  # viewers 0..127 = heavy + 15% loss!
                        ],
                    },
                    {
                        "node": "lon-tx", "base_port": 20480, "viewers": 256, "viewer_offset": 256,
                        "rtt_ms": 14, "lat_ms": 80, "aud_workers": 6,
                    },
                ],
            },
            # F5: LIVE POST-QUANTUM X25519+ML-KEM-768 CHURN STORM (4 contribs -> 512 viewers: 256 steady + 256 churning every 250 ms!)
            {
                "label": "F5-512v-pq-churn",
                "engines": ["rust-mio", "rust-uring", "rust-tokio", "blood-uring", "blood-pool"],
                "reps": 2,
                "contribs": 4,
                "fps": 24,
                "secs": 8,
                "frame_bytes": 12000,
                "aud_hosts": [
                    {
                        "node": "lon-tx", "base_port": 20480, "viewers": 256, "viewer_offset": 0,
                        "rtt_ms": 14, "lat_ms": 80, "aud_workers": 6,
                        "churn_viewers": 128, "churn_ms": 250,
                    },
                    {
                        "node": "new-aud", "base_port": 20480, "viewers": 256, "viewer_offset": 256,
                        "rtt_ms": 92, "lat_ms": 180, "aud_workers": 8,
                        "churn_viewers": 128, "churn_ms": 250,
                    },
                ],
            },
            # F5m: MASS RE-KEY: all 512 viewers ask for new keys in the same instant, every 2 s
            {
                "label": "F5m-512v-mass-rekey",
                "engines": ["rust-mio", "rust-uring", "rust-tokio", "blood-uring", "blood-pool"],
                "reps": 2,
                "contribs": 4,
                "fps": 24,
                "secs": 8,
                "frame_bytes": 12000,
                "aud_hosts": [
                    {
                        "node": "lon-tx", "base_port": 20480, "viewers": 256, "viewer_offset": 0,
                        "rtt_ms": 14, "lat_ms": 80, "aud_workers": 6,
                        "churn_viewers": 256, "churn_ms": 2000, "churn_align": 1,
                    },
                    {
                        "node": "new-aud", "base_port": 20480, "viewers": 256, "viewer_offset": 256,
                        "rtt_ms": 92, "lat_ms": 180, "aud_workers": 8,
                        "churn_viewers": 256, "churn_ms": 2000, "churn_align": 1,
                    },
                ],
            },
            # F6: MANY-TO-MANY SATURATION (16 lossy contributors @ 3% ingress loss -> 512 viewers across 2 continents!)
            {
                "label": "F6-16c-512v-lossy-m2m",
                "engines": ["rust-mio", "rust-uring", "rust-tokio", "blood-uring", "blood-pool"],
                "reps": 2,
                "contribs": 16,
                "fps": 24,
                "secs": 8,
                "frame_bytes": 16000,
                "contrib_netem": "loss 3%",
                "aud_hosts": [
                    {
                        "node": "lon-tx", "base_port": 20480, "viewers": 256, "viewer_offset": 0,
                        "rtt_ms": 14, "lat_ms": 90, "aud_workers": 6,
                        "tiers": [(0x5080, 0xff80, "loss 5%")],
                    },
                    {
                        "node": "new-aud", "base_port": 20480, "viewers": 256, "viewer_offset": 256,
                        "rtt_ms": 92, "lat_ms": 200, "aud_workers": 8,
                        "tiers": [(0x5080, 0xff80, "loss 5%")],
                    },
                ],
            },
        ]

    if phase == "ceiling":
        # Push to SATURATION CEILING: 1,024 -> 1,536 -> 2,048 encrypted viewers across London + Newark!
        return [
            {
                "label": "F3a-1024v-hetero",
                "engines": ["rust-mio", "rust-uring", "rust-tokio", "blood-uring", "blood-pool"],
                "reps": 2,
                "contribs": 8,
                "fps": 24,
                "secs": 8,
                "frame_bytes": 12000,
                "ring_slots": 512,
                "chunk_size": 16,
                "aud_hosts": [
                    {
                        "node": "lon-tx", "base_port": 20480, "viewers": 512, "viewer_offset": 0,
                        "rtt_ms": 14, "lat_ms": 90, "aud_workers": 6,
                        "tiers": [(0x5100, 0xff80, "loss 5%"), (0x5180, 0xff80, "loss 10%")],
                    },
                    {
                        "node": "new-aud", "base_port": 20480, "viewers": 512, "viewer_offset": 512,
                        "rtt_ms": 92, "lat_ms": 200, "aud_workers": 8,
                        "tiers": [(0x5100, 0xff80, "loss 5%"), (0x5180, 0xff80, "loss 10%")],
                    },
                ],
            },
            {
                "label": "F3b-1536v-hetero",
                "engines": ["rust-mio", "rust-uring", "rust-tokio", "blood-uring", "blood-pool"],
                "reps": 2,
                "contribs": 8,
                "fps": 24,
                "secs": 8,
                "frame_bytes": 7500,
                "rate_mbps": 2.5,
                "ring_slots": 512,
                "chunk_size": 16,
                "aud_hosts": [
                    {
                        "node": "lon-tx", "base_port": 20480, "viewers": 768, "viewer_offset": 0,
                        "rtt_ms": 14, "lat_ms": 90, "aud_workers": 6,
                        "tiers": [(0x5200, 0xff00, "loss 5%")],
                    },
                    {
                        "node": "new-aud", "base_port": 20480, "viewers": 768, "viewer_offset": 768,
                        "rtt_ms": 92, "lat_ms": 200, "aud_workers": 8,
                        "tiers": [(0x5200, 0xff00, "loss 5%")],
                    },
                ],
            },
            {
                "label": "F3c-2048v-hetero",
                "engines": ["rust-mio", "rust-uring", "rust-tokio", "blood-uring", "blood-pool"],
                "reps": 2,
                "contribs": 8,
                "fps": 24,
                "secs": 8,
                "frame_bytes": 6000,
                "rate_mbps": 2.0,
                "ring_slots": 512,
                "chunk_size": 32,
                "aud_hosts": [
                    {
                        "node": "lon-tx", "base_port": 20480, "viewers": 1024, "viewer_offset": 0,
                        "rtt_ms": 14, "lat_ms": 100, "aud_workers": 6,
                        "tiers": [(0x5200, 0xff00, "loss 5%"), (0x5300, 0xff00, "loss 10%")],
                    },
                    {
                        "node": "new-aud", "base_port": 20480, "viewers": 1024, "viewer_offset": 1024,
                        "rtt_ms": 92, "lat_ms": 220, "aud_workers": 8,
                        "tiers": [(0x5200, 0xff00, "loss 5%"), (0x5300, 0xff00, "loss 10%")],
                    },
                ],
            },
            {
                "label": "F3d-1280v-4gbps-cliff",
                "engines": ["rust-mio", "rust-uring", "rust-tokio", "blood-uring", "blood-pool"],
                "reps": 1,
                "contribs": 8,
                "fps": 24,
                "secs": 8,
                "frame_bytes": 12000,
                "ring_slots": 512,
                "chunk_size": 16,
                "aud_hosts": [
                    {
                        "node": "lon-tx", "base_port": 20480, "viewers": 640, "viewer_offset": 0,
                        "rtt_ms": 14, "lat_ms": 100, "aud_workers": 6,
                        "tiers": [(0x5200, 0xff80, "loss 5%")],
                    },
                    {
                        "node": "new-aud", "base_port": 20480, "viewers": 640, "viewer_offset": 640,
                        "rtt_ms": 92, "lat_ms": 220, "aud_workers": 8,
                        "tiers": [(0x5200, 0xff80, "loss 5%")],
                    },
                ],
            },
        ]

    if phase == "confirm":
        # Final 3-rep interleaved confirmation shootout across all key workloads (256v..2,048v)!
        ceil = build_scenarios(ips, "ceiling")
        cases = build_scenarios(ips, "matrix") + [ceil[0], ceil[1], ceil[2]]
        for c in cases:
            c["reps"] = 3
        return cases

    raise ValueError(f"unknown phase: {phase}")


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--phase", required=True, choices=["setup", "build", "smoke", "matrix", "ceiling", "confirm"])
    ap.add_argument("--out", default=None)
    ap.add_argument("--only", default=None, help="comma-separated label substrings to run")
    ap.add_argument("--engines", default=None, help="comma-separated engine filter")
    ap.add_argument("--reps", type=int, default=None)
    ap.add_argument("--variant", action="append", default=[], metavar="NAME=ENGINE:ARGS",
                    help="also run ENGINE with the further server options ARGS, as engine NAME, in every selected scenario "
                         "(repeatable), e.g. --variant 'uring-h1=rust-uring:--hold-trains 1'; "
                         "--engines, if given, must name it too")
    ap.add_argument("--delay-stats", type=int, default=1, choices=[0, 1],
                    help="have aud-rx report the frames' age and how far each viewer is behind the first (default 1)")
    args = ap.parse_args()
    for spec in args.variant:
        name, sep, rest = spec.partition("=")
        base, _, extra = rest.partition(":")
        if not (name and sep and base):
            ap.error(f"--variant {spec!r}: expected NAME=ENGINE:ARGS")
        VARIANTS[name] = (base, extra.strip())
    for name, (base, _) in VARIANTS.items():
        if base in VARIANTS:
            ap.error(f"--variant {name}: {base} is itself a variant")

    ips = load_ips()
    if args.phase == "setup":
        setup_nodes(ips)
        return
    if args.phase == "build":
        sync_and_build(ips)
        return

    scenarios = build_scenarios(ips, args.phase)
    only = [x.strip() for x in args.only.split(",")] if args.only else None
    eng_filter = [x.strip() for x in args.engines.split(",")] if args.engines else None

    results = []
    started = datetime.now(timezone.utc).isoformat()

    for sc in scenarios:
        if only and not any(tok in sc["label"] for tok in only):
            continue
        engines = [e for e in [*sc["engines"], *VARIANTS] if not eng_filter or e in eng_filter]
        reps = args.reps if args.reps is not None else sc["reps"]
        print(f"\n=== {sc['label']} (contribs={sc['contribs']}, viewers={sum(a['viewers'] for a in sc['aud_hosts'])}, reps={reps}) ===", flush=True)
        for rep in range(reps):
            # Interleave engine order across repetitions to cancel WAN drift
            order = engines if (rep % 2 == 0) else list(reversed(engines))
            print(f" -- rep {rep + 1}/{reps} order={order} --", flush=True)
            for eng in order:
                r = run_fanout_case(
                    ips=ips,
                    label=sc["label"],
                    engine=eng,
                    contribs=sc["contribs"],
                    aud_hosts=sc["aud_hosts"],
                    fps=sc["fps"],
                    secs=sc["secs"],
                    frame_bytes=sc["frame_bytes"],
                    rate_mbps=sc.get("rate_mbps", 4.0),
                    workers=sc.get("workers", 8),
                    heavy_viewers=sc.get("heavy_viewers", 0),
                    heavy_mult=sc.get("heavy_mult", 1),
                    ring_slots=sc.get("ring_slots", 1024),
                    chunk_size=sc.get("chunk_size", 8),
                    contrib_netem=sc.get("contrib_netem"),
                    delay_stats=args.delay_stats,
                )
                r["rep"] = rep + 1
                results.append(r)

    out_path = Path(args.out) if args.out else (DATA_DIR / f"fanout-{args.phase}-{int(time.time())}.json")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    payload = {
        "phase": args.phase,
        "started_utc": started,
        "finished_utc": datetime.now(timezone.utc).isoformat(),
        "ips": ips,
        "runs": results,
    }
    out_path.write_text(json.dumps(payload, indent=2))
    print(f"\nSaved verbatim results -> {out_path}", flush=True)
    bad = [r for r in results if r["problem"]]
    if bad:
        print(f"WARNING: {len(bad)} of {len(results)} runs are not results of the engine they were started as:", flush=True)
        for r in bad:
            print(f"  {r['label']} {r['engine_requested']} rep {r['rep']}: {r['problem']}", flush=True)


if __name__ == "__main__":
    main()
