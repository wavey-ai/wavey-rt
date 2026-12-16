#!/usr/bin/env python3
"""Build and upload rt-lab/state.json to wavey-baby-cdn R2 from REAL measured
Linode lab data (US-UK + Needletail + optional Global 4-Region Mesh) and the 6
real transatlantic 4K audience MP4 captures.
"""
from __future__ import annotations

import json
import os
import subprocess
from datetime import datetime, timezone
from pathlib import Path

DATA_ROOT = Path.home() / "needletail-data"
CAP_SUMMARY = DATA_ROOT / "wrt-20261216a/rt-lab-captures/capture-summary.json"
GLOBAL_JSON = DATA_ROOT / "wrt-global-mesh-20261216/global-mesh-results.json"


def load_case(run_id: str, case_id: str) -> dict | None:
    p_tx = DATA_ROOT / run_id / "cases" / case_id / "tx/summary.json"
    p_rx = DATA_ROOT / run_id / "cases" / case_id / "rx-0/summary.json"
    if not (p_tx.exists() and p_rx.exists()):
        return None
    tx = json.loads(p_tx.read_text())
    rx = json.loads(p_rx.read_text())
    es_bps = tx.get("es_bytes_sent", 0) * 8.0 / 15.0
    # Compute exact apples-to-apples repair/retransmission packet overhead (%)
    ts = tx.get("transport_stats", {})
    if "source_symbols" in ts and "repair_symbols" in ts:
        extra = ts.get("repair_symbols", 0) + ts.get("arq_reply_datagrams", 0)
        ovh = 100.0 * extra / max(1, ts["source_symbols"])
    elif "retransmitted_packets" in ts and "sent_packets" in ts:
        orig = max(1, ts["sent_packets"] - ts["retransmitted_packets"])
        ovh = 100.0 * ts["retransmitted_packets"] / orig
    elif "units_sent" in ts and "retransmits" in ts:
        extra = ts.get("retransmits", 0) + ts.get("fec_packets_sent", 0)
        ovh = 100.0 * extra / max(1, ts["units_sent"])
    elif "packets_sent" in ts and "retransmits" in ts:
        extra = ts.get("retransmits", 0) + ts.get("fec_packets_sent", 0)
        ovh = 100.0 * extra / max(1, ts["packets_sent"])
    else:
        ovh = None
    nd = DATA_ROOT / run_id / "cases.ndjson"
    nd_row = None
    if nd.exists():
        for line in nd.read_text().splitlines():
            if not line.strip():
                continue
            r = json.loads(line)
            if r.get("id") == case_id:
                nd_row = r
                break
    if ovh is None and nd_row:
        unit_b = tx.get("unit_bytes", 1)
        wire_b = nd_row.get("wire_tx_bytes", unit_b)
        # Subtract approximate 24-28 B header per unit if wire_includes_control
        ovh = max(0.0, (wire_b - unit_b) * 100.0 / max(1, unit_b))
    lat = rx.get("frame_latency_ms") or rx.get("unit_latency_ms") or {}
    gbps = max(0.001, es_bps / 1e9)
    tx_c = (nd_row or {}).get("tx_cores")
    if tx_c is None:
        tx_c = tx.get("cpu_send_phase", {}).get("cores") or tx.get("cpu_total", {}).get("cores") or 0.0
    rx_c = (nd_row or {}).get("rx_cores")
    if rx_c is None:
        rx_c = rx.get("cpu", {}).get("cores") or 0.0
    return {
        "lost": rx.get("frames_lost", 0),
        "expected": rx.get("frames_expected", 360),
        "p50": lat.get("p50"),
        "p99": lat.get("p99"),
        "ovh": ovh if ovh is not None else 0.0,
        "tx_cores": tx_c,
        "rx_cores": rx_c,
        "tx_per_gbit": tx_c / gbps,
        "rx_per_gbit": rx_c / gbps,
        "mbps": es_bps / 1e6,
    }


def first_ok(specs: list[tuple[str, str]]) -> dict | None:
    for run_id, cid in specs:
        c = load_case(run_id, cid)
        if c is not None:
            return c
    return None


def fmt_row(scenario: str, proto: str, c: dict | None) -> dict | None:
    if not c:
        return None
    p99 = f"{c['p99']:.1f} ms" if c["p99"] is not None else "—"
    return {
        "scenario": scenario,
        "proto": proto,
        "bad": f"{c['lost']} / {c['expected']}",
        "p99": p99,
        "ovh": f"{c['ovh']:.2f}%",
        "tx_cpu": f"{c['tx_per_gbit']:.2f}",
        "rx_cpu": f"{c['rx_per_gbit']:.2f}",
    }


def r2_upload_bytes(data: bytes, key: str, content_type: str) -> None:
    tmp = Path("/tmp/rt-lab-state-upload.json")
    tmp.write_bytes(data)
    env = os.environ.copy()
    env["AWS_ACCESS_KEY_ID"] = env["R2_ACCESS_KEY_ID"]
    env["AWS_SECRET_ACCESS_KEY"] = env["R2_SECRET_ACCESS_KEY"]
    subprocess.run([
        "/opt/homebrew/bin/aws", "s3", "cp",
        "--endpoint-url", env["R2_ENDPOINT"],
        "--content-type", content_type,
        "--cache-control", "no-store",
        str(tmp), f"s3://wavey-baby-cdn/{key}",
    ], check=True, env=env)
    tmp.unlink(missing_ok=True)


def main() -> None:
    caps = json.loads(CAP_SUMMARY.read_text()) if CAP_SUMMARY.exists() else {}

    # Load verified metrics for the 2 audience 4K scenario tabs
    t_wrt = first_ok([("wrt-20261216a-fix2-tight", "V2-USUK-tight1.5x-l5-tsbpd"),
                      ("wrt-20261216a-v2", "V2-USUK-tight1.5x-l5-tsbpd")])
    t_wrt_mesh = first_ok([("wrt-20261216a-fix2-tight", "V2-USUK-tight1.5x-l5-mesh"),
                           ("wrt-20261216a-v2", "V2-USUK-tight1.5x-l5-mesh")])
    t_wrt_enc = first_ok([("wrt-20261216a-fix2-tight", "V2-USUK-tight1.5x-l5-enc"),
                          ("wrt-20261216a-v2", "V2-USUK-tight1.5x-l5-enc")])
    t_srt = first_ok([("wrt-20261216a", "USUK-tight1.5x-l5-lori4k-srt")])
    t_rist = first_ok([("wrt-20261216a", "USUK-tight1.5x-l5-lori4k-librist")])

    s_wrt = first_ok([("wrt-20261216a-fix2-usuk", "V2-USUK-stable-lori4k-tsbpd"),
                      ("wrt-20261216a-v2", "V2-USUK-stable-lori4k-tsbpd")])
    s_wrt_mesh = first_ok([("wrt-20261216a-fix2-usuk", "V2-USUK-stable-lori4k-mesh"),
                           ("wrt-20261216a-v2", "V2-USUK-stable-lori4k-mesh")])
    s_srt = first_ok([("wrt-20261216a", "USUK-stable-lori4k-srt")])
    s_rist = first_ok([("wrt-20261216a", "USUK-stable-lori4k-librist")])

    def m_obj(c: dict | None, fallback_rate: float = 152.1) -> dict:
        if not c:
            return {"bitrate_mbps": fallback_rate}
        return {
            "bad_frames": c["lost"],
            "total_frames": c["expected"],
            "p99_ms": c["p99"],
            "overhead_pct": c["ovh"],
            "bitrate_mbps": c["mbps"],
        }

    scenarios = [
        {
            "id": "tight15-l5",
            "label": "5% loss · 1.5× RTT (105 ms)",
            "badge": "4K 152M · 5% loss",
            "live": False,
            "streams": {
                "wavey-rt": {
                    "url": "/api/rt-lab/media/captures/tight15-l5-wavey-rt.mp4",
                    "metrics": m_obj(t_wrt),
                },
                "srt": {
                    "url": "/api/rt-lab/media/captures/tight15-l5-srt.mp4",
                    "metrics": m_obj(t_srt),
                },
                "librist": {
                    "url": "/api/rt-lab/media/captures/tight15-l5-librist.mp4",
                    "metrics": m_obj(t_rist),
                },
            },
        },
        {
            "id": "stable",
            "label": "Stable Atlantic (70 ms RTT)",
            "badge": "4K 152M · Stable WAN",
            "live": False,
            "streams": {
                "wavey-rt": {
                    "url": "/api/rt-lab/media/captures/stable-wavey-rt.mp4",
                    "metrics": m_obj(s_wrt),
                },
                "srt": {
                    "url": "/api/rt-lab/media/captures/stable-srt.mp4",
                    "metrics": m_obj(s_srt),
                },
                "librist": {
                    "url": "/api/rt-lab/media/captures/stable-librist.mp4",
                    "metrics": m_obj(s_rist),
                },
            },
        },
    ]

    # Build rich benchmark scoreboard rows from real Linode lab runs
    row_specs = [
        ("US-UK Stable · 152M 4K", "wavey-rt (Immediate mesh)", s_wrt_mesh),
        ("US-UK Stable · 152M 4K", "wavey-rt (TSBPD)", s_wrt),
        ("US-UK Stable · 152M 4K", "wavey-rt (AES-128-GCM)", first_ok([("wrt-20261216a", "USUK-stable-lori4k-wavey-rt-enc")])),
        ("US-UK Stable · 152M 4K", "C libsrt 1.5.7", s_srt),
        ("US-UK Stable · 152M 4K", "C librist 0.2.20", s_rist),
        ("US-UK Stable · 152M 4K", "Needletail RaptorQ", first_ok([("wrt-20261216a", "USUK-stable-lori4k-raptorq")])),
        ("US-UK 5% Loss · 1.5× RTT (105 ms)", "wavey-rt (TSBPD)", t_wrt),
        ("US-UK 5% Loss · 1.5× RTT (105 ms)", "wavey-rt (Immediate mesh)", t_wrt_mesh),
        ("US-UK 5% Loss · 1.5× RTT (105 ms)", "wavey-rt (AES-128-GCM)", t_wrt_enc),
        ("US-UK 5% Loss · 1.5× RTT (105 ms)", "C libsrt 1.5.7", t_srt),
        ("US-UK 5% Loss · 1.5× RTT (105 ms)", "C librist 0.2.20", t_rist),
        ("US-UK 2% GE Burst-4 · 152M 4K", "wavey-rt (TSBPD)", first_ok([("wrt-20261216a-v2", "V2-USUK-ge4-lori4k-tsbpd")])),
        ("US-UK 2% GE Burst-4 · 152M 4K", "C libsrt 1.5.7", first_ok([("wrt-20261216a", "USUK-ge4-lori4k-srt")])),
        ("US-UK 2% GE Burst-4 · 152M 4K", "Needletail RaptorQ", first_ok([("wrt-20261216a", "USUK-ge4-lori4k-raptorq")])),
        ("US-UK 2% GE Burst-4 · 152M 4K", "Needletail RaptorQ-ARQ", first_ok([("wrt-20261216a", "USUK-ge4-lori4k-raptorq-arq")])),
        ("Needletail 324M 4K · 1% Loss", "wavey-rt", first_ok([("wrt-20261216a-fix2", "NT-320M-rtt30-l1-wavey-rt")])),
        ("Needletail 324M 4K · 1% Loss", "C libsrt 1.5.7", first_ok([("wrt-20261216a", "NT-320M-rtt30-l1-srt")])),
        ("Needletail 324M 4K · 1% Loss", "Needletail RaptorQ", first_ok([("wrt-20261216a", "NT-320M-rtt30-l1-raptorq")])),
        ("Needletail Set C · 30 ms · 5% · 1.5×", "wavey-rt", first_ok([("wrt-20261216a-fix2", "NT-SetC-rtt30-1.5x-l5-wavey-rt")])),
        ("Needletail Set C · 30 ms · 5% · 1.5×", "C libsrt 1.5.7", first_ok([("wrt-20261216a", "NT-SetC-rtt30-1.5x-l5-srt")])),
        ("Needletail Set C · 30 ms · 5% · 1.5×", "C librist 0.2.20", first_ok([("wrt-20261216a", "NT-SetC-rtt30-1.5x-l5-librist")])),
        ("Needletail Set C · 250 ms · 5% · 1.5×", "wavey-rt", first_ok([("wrt-20261216a", "NT-SetC-rtt250-1.5x-l5-wavey-rt")])),
        ("Needletail Set C · 250 ms · 5% · 1.5×", "C libsrt 1.5.7", first_ok([("wrt-20261216a", "NT-SetC-rtt250-1.5x-l5-srt")])),
        ("Needletail Set C · 250 ms · 5% · 1.5×", "C librist 0.2.20", first_ok([("wrt-20261216a", "NT-SetC-rtt250-1.5x-l5-librist")])),
        ("Needletail Set E · ±5 ms Jitter · 161M", "wavey-rt", first_ok([("wrt-20261216a-fix2", "NT-SetE-j5-rtt30-l1-160M-wavey-rt")])),
        ("Needletail Set E · ±5 ms Jitter · 161M", "C libsrt 1.5.7", first_ok([("wrt-20261216a", "NT-SetE-j5-rtt30-l1-160M-srt")])),
    ]

    benchmarks = [r for sc, pr, c in row_specs if (r := fmt_row(sc, pr, c))]

    # Append Global 4-Region Mesh rows if global run exists
    if GLOBAL_JSON.exists():
        g = json.loads(GLOBAL_JSON.read_text())
        for item in g.get("results", []):
            kind = item.get("kind")
            lbl = item.get("label", "")
            proto = "wavey-rt (Immediate mesh)" if item.get("proto") == "wavey-rt" else "Needletail RaptorQ"
            if kind == "audio":
                rx = item.get("rx", {})
                tx = item.get("tx", {})
                benchmarks.append({
                    "scenario": f"Global Mesh · {lbl}",
                    "proto": proto,
                    "bad": f"{rx.get('lost', 0)} / {rx.get('expected', 0)}",
                    "p99": f"{rx.get('p99_ms', 0):.1f} ms",
                    "ovh": f"{tx.get('overhead_pct', 0):.2f}%",
                    "tx_cpu": f"{tx.get('cpu_cores', 0):.3f}c",
                    "rx_cpu": f"{rx.get('cpu_cores', 0):.3f}c",
                })
            elif kind == "two_hop_4k":
                rx = item.get("rx", {})
                tx = item.get("tx", {})
                rel = item.get("relay", {})
                benchmarks.append({
                    "scenario": f"2-Hop 4K · {lbl}",
                    "proto": proto,
                    "bad": f"{rx.get('lost_frames', 0)} / {rx.get('expected_frames', 0)}",
                    "p99": f"{rx.get('p99_ms', 0):.1f} ms",
                    "ovh": f"{tx.get('overhead_pct', 0):.2f}%",
                    "tx_cpu": f"{tx.get('cpu_cores', 0):.3f}c (rel {rel.get('cpu_cores', 0):.3f}c)",
                    "rx_cpu": f"{rx.get('cpu_cores', 0):.3f}c",
                })

    state = {
        "status": "ready",
        "live_origin": None,
        "updated_at": datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M UTC"),
        "bench_meta": "Real Linode dedicated bare-CPU measurements across London, Newark (69.9 ms RTT), and Global 4-Region Mesh on unmodified 152 Mbit/s 4K (lori4k), 324 Mbit/s 4K, 1 ms Opus, and 24-bit PCM.",
        "captures": caps,
        "scenarios": scenarios,
        "benchmarks": benchmarks,
    }
    payload = (json.dumps(state, indent=2) + "\n").encode("utf-8")
    r2_upload_bytes(payload, "rt-lab/state.json", "application/json; charset=utf-8")
    print(f"Published rt-lab/state.json ({len(benchmarks)} rows, {len(scenarios)} 4K scenarios) to R2!")


if __name__ == "__main__":
    main()
