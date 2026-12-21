#!/usr/bin/env python3
"""Merge the Dec 21 fresh dedicated-CPU transatlantic WebRTC (LiveKit SFU) &
RTMP (MediaMTX) vs wavey-rt lossy-network lab into live R2 `rt-lab/state.json`
without disturbing any existing 152M 4K 5-protocol Atlantic captures.
"""
from __future__ import annotations

import json
import os
import subprocess
from datetime import datetime, timezone
from pathlib import Path

DATA_DIR = Path.home() / "needletail-data/wrt-webrtc-rtmp-20261221"
RESULTS_JSON = DATA_DIR / "results.json"

PROTO_LABEL = {
    "wavey-rt-imm":   "wavey-rt (Immediate)",
    "wavey-rt-tsbpd": "wavey-rt (TSBPD 105ms)",
    "webrtc-lk":      "WebRTC SFU (LiveKit)",
    "rtmp-cubic":     "RTMP (MediaMTX · Cubic)",
    "rtmp-bbr":       "RTMP (MediaMTX · BBR)",
}

USUK_FIBER_C_MS = 27.3


def aws_env() -> dict[str, str]:
    env = os.environ.copy()
    env["AWS_ACCESS_KEY_ID"] = env["R2_ACCESS_KEY_ID"]
    env["AWS_SECRET_ACCESS_KEY"] = env["R2_SECRET_ACCESS_KEY"]
    return env


def r2_get_json(key: str) -> dict:
    env = aws_env()
    r = subprocess.run(
        ["/opt/homebrew/bin/aws", "s3", "cp", "--endpoint-url", env["R2_ENDPOINT"], f"s3://wavey-baby-cdn/{key}", "-"],
        capture_output=True, text=True, env=env, check=True,
    )
    return json.loads(r.stdout)


def r2_put_json(key: str, obj: dict) -> None:
    tmp = Path("/tmp/rt-lab-state-merged.json")
    tmp.write_text(json.dumps(obj, indent=2) + "\n")
    env = aws_env()
    subprocess.run(
        [
            "/opt/homebrew/bin/aws", "s3", "cp",
            "--endpoint-url", env["R2_ENDPOINT"],
            "--content-type", "application/json; charset=utf-8",
            "--cache-control", "no-store",
            str(tmp), f"s3://wavey-baby-cdn/{key}",
        ],
        check=True, env=env,
    )
    tmp.unlink(missing_ok=True)


def main() -> None:
    state = r2_get_json("rt-lab/state.json")
    lab = json.loads(RESULTS_JSON.read_text())

    rung_ord = {"2160p25": 0, "1080p6": 1, "2160p100": 2}
    imp_ord = {"l0": 0, "l1": 1, "l2": 2, "l5": 3, "l10": 4, "l15": 5, "l20": 6, "l30": 7, "ge2": 8, "jit5": 9}
    proto_ord = {"wavey-rt-imm": 0, "wavey-rt-tsbpd": 1, "webrtc-lk": 2, "rtmp-cubic": 3, "rtmp-bbr": 4}

    cases = sorted(
        lab["cases"],
        key=lambda c: (rung_ord.get(c["rung"], 9), imp_ord.get(c["imp_id"], 99), proto_ord.get(c["proto"], 9)),
    )

    # Compact interactive structure for /rt-lab/ UI
    compact_cases = [
        {
            "case_id": c["case_id"],
            "rung": c["rung"],
            "rung_label": c["rung_label"],
            "imp_id": c["imp_id"],
            "imp_label": c["imp_label"],
            "proto": c["proto"],
            "proto_label": PROTO_LABEL.get(c["proto"], c["proto"]),
            "complete": c["scored_complete"],
            "expected": c["scored_expected"],
            "lost": c["scored_lost"],
            "delivery_pct": c["delivery_pct"],
            "p50_ms": c["p50_ms"],
            "p99_ms": c["p99_ms"],
            "max_stall_ms": c["max_stall_ms"],
            "freeze_count": c["freeze_count"],
            "overhead_pct": c["overhead_pct"],
            "srv_cpu_cores": c["srv_cpu_cores"],
            "rx_cpu_cores": c["rx_cpu_cores"],
        }
        for c in cases
    ]

    state["webrtc_rtmp_lab"] = {
        "run_id": lab.get("run_id"),
        "updated_at": lab.get("updated_at"),
        "rtt_ms": 71.0,
        "fiber_c_ms": USUK_FIBER_C_MS,
        "rungs": [
            {"id": "2160p25", "label": "4K @ 25 Mbit/s", "actual_mbps": 26.5},
            {"id": "1080p6", "label": "1080p @ 6 Mbit/s", "actual_mbps": 6.3},
            {"id": "2160p100", "label": "4K @ 100 Mbit/s", "actual_mbps": 104.4},
        ],
        "cases": compact_cases,
    }

    # Build clean benchmark rows for the Raw Intercontinental Lab Results table (wavey-rt first per scenario)
    new_rows = []
    for c in cases:
        p99 = c["p99_ms"]
        p99_str = f"{p99:.1f} ms" if p99 is not None else "—"
        infra_str = f"{max(0.0, p99 - USUK_FIBER_C_MS):.1f} ms" if p99 is not None else "—"
        sc_lbl = f"Lossy Lab · {c['rung_label']} · {c['imp_label']}"
        new_rows.append({
            "scenario": sc_lbl,
            "proto": PROTO_LABEL.get(c["proto"], c["proto"]),
            "bad": f"{c['scored_lost']} / {c['scored_expected']}",
            "proto_infra": infra_str,
            "p99": p99_str,
            "ovh": f"{c['overhead_pct']:.1f}%",
            "tx_cpu": f"{c['srv_cpu_cores']:.2f}c",
            "rx_cpu": f"{c['rx_cpu_cores']:.2f}c",
        })

    # Keep all non-Lossy-Lab existing rows, prepend the fresh Dec 21 WebRTC & RTMP vs wavey-rt rows cleanly
    existing = [r for r in state.get("benchmarks", []) if not str(r.get("scenario", "")).startswith("Lossy Lab ·")]
    state["benchmarks"] = new_rows + existing
    state["updated_at"] = datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    state["bench_meta"] = (
        "Real Linode dedicated bare-CPU measurements across London → Newark (71 ms RTT, 0.0% steal): "
        "wavey-rt vs LiveKit WebRTC SFU & MediaMTX RTMP (1080p 6M, 4K 25M, 4K 100M across 0%–30% loss, burst & jitter), "
        "plus 5-protocol 152M 4K Atlantic stress (0%–50% loss) and Global 4-Region Mesh."
    )

    r2_put_json("rt-lab/state.json", state)
    print(f"Published updated rt-lab/state.json ({len(compact_cases)} WebRTC/RTMP cases, {len(state['benchmarks'])} total benchmark rows)!")


if __name__ == "__main__":
    main()
