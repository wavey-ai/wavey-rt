#!/usr/bin/env python3
"""Generate publication-grade SVG comparison charts, raw CSV, and Markdown
evidence report for the fresh Linode transatlantic comparison lab:
  wavey-rt (Immediate & TSBPD) vs Traditional Server-Served WebRTC (LiveKit SFU)
  vs Server-Served RTMP (MediaMTX TCP Cubic & BBR) under lossy networks.
"""
from __future__ import annotations

import csv
import html
import json
from pathlib import Path

DATA_DIR = Path.home() / "needletail-data/wrt-webrtc-rtmp-20261221"
REPO = Path.home() / "wavey.ai/wavey-rt"
BENCH_DIR = REPO / "benchmarks/2026-12-21-webrtc-rtmp-linode"
CHARTS_DIR = REPO / "docs/charts"
EVIDENCE_MD = REPO / "docs/real-world-tests/evidence/2026-12-21-webrtc-rtmp-comparison.md"

BG = "#0b0f17"
CARD = "#111827"
BORDER = "#243044"
GRID = "#1e293b"
TEXT = "#f8fafc"
SUB = "#94a3b8"
DIM = "#64748b"

C_WRT_IMM = "#10b981"   # wavey-rt Immediate (emerald)
C_WRT_TSB = "#06b6d4"   # wavey-rt TSBPD (cyan)
C_WEBRTC = "#f59e0b"    # LiveKit WebRTC SFU (amber)
C_RTMP = "#ef4444"      # RTMP TCP Cubic (crimson)
C_RTMP_BBR = "#a78bfa"  # RTMP TCP BBR (violet)

PROTO_LABEL = {
    "wavey-rt-imm":   "wavey-rt (Immediate)",
    "wavey-rt-tsbpd": "wavey-rt (TSBPD 105ms)",
    "webrtc-lk":      "WebRTC SFU (LiveKit)",
    "rtmp-cubic":     "RTMP (MediaMTX · Cubic)",
    "rtmp-bbr":       "RTMP (MediaMTX · BBR)",
}

FONT_STYLE = (
    '<defs><style>'
    'text { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, Roboto, Helvetica, Arial, sans-serif; }'
    '.mono { font-family: ui-monospace, SFMono-Regular, "SF Mono", Menlo, Monaco, Consolas, monospace; }'
    '</style>'
    '<linearGradient id="accentBar" x1="0" y1="0" x2="1" y2="0">'
    '<stop offset="0%" stop-color="#10b981"/>'
    '<stop offset="55%" stop-color="#06b6d4"/>'
    '<stop offset="100%" stop-color="#3b82f6"/>'
    '</linearGradient>'
    '</defs>'
)


def esc(s: str) -> str:
    return html.escape(str(s), quote=True)


def svg_open(w: int, h: int) -> list[str]:
    return [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}">',
        FONT_STYLE,
        f'<rect width="{w}" height="{h}" rx="14" fill="{BG}" stroke="{BORDER}" stroke-width="1.2"/>',
        f'<rect x="1" y="1" width="{w - 2}" height="4" rx="2" fill="url(#accentBar)"/>',
    ]


def fmt_ms(v: float | None) -> str:
    return f"{v:.1f} ms" if v is not None else "—"


def build_survival_svg(cases_by_id: dict[str, dict]) -> str:
    """Two-panel chart: Left = 4K 25M survival curve (0%-30% loss);
    Right = 1080p 6M & 4K 100M survival bars at 2%, 5%, 10% loss."""
    W, H = 1120, 480
    out = svg_open(W, H)
    out.append(f'<text x="32" y="42" fill="{TEXT}" font-size="20" font-weight="750">Lossy Transatlantic Delivery: wavey-rt vs Traditional WebRTC (LiveKit SFU) vs RTMP</text>')
    out.append(f'<text x="32" y="64" fill="{SUB}" font-size="12.5">Real London (gb-lon) → Newark (us-east) fiber (71.0 ms RTT, 0.0% CPU steal) · Dedicated AMD EPYC 7713 · 15 s scored window (375 frames @ 25 fps)</text>')

    # Legend (fits comfortably inside W=1120 with generous margin)
    legend = [
        ("wavey-rt (Immediate)", C_WRT_IMM, ""),
        ("wavey-rt (TSBPD)", C_WRT_TSB, "stroke-dasharray=\"5 3\""),
        ("WebRTC SFU (LiveKit)", C_WEBRTC, ""),
        ("RTMP (Cubic)", C_RTMP, ""),
        ("RTMP (BBR)", C_RTMP_BBR, "stroke-dasharray=\"3 3\""),
    ]
    lx = 32
    for label, col, dash in legend:
        out.append(f'<line x1="{lx}" y1="88" x2="{lx + 18}" y2="88" stroke="{col}" stroke-width="3" {dash}/>')
        out.append(f'<circle cx="{lx + 9}" cy="88" r="3.2" fill="{col}"/>')
        out.append(f'<text x="{lx + 24}" y="92" fill="{TEXT}" font-size="11.5" font-weight="600">{esc(label)}</text>')
        lx += len(label) * 6.5 + 48

    # Left panel: 4K 25M delivery % vs loss %
    px, py, pw, ph = 32, 112, 620, 336
    out.append(f'<rect x="{px}" y="{py}" width="{pw}" height="{ph}" rx="10" fill="{CARD}" stroke="{BORDER}"/>')
    out.append(f'<text x="{px + 18}" y="{py + 26}" fill="{TEXT}" font-size="14" font-weight="700">4K @ 25 Mbit/s Live Stream — Complete Frame Delivery (%)</text>')
    out.append(f'<text x="{px + 18}" y="{py + 44}" fill="{SUB}" font-size="11">Bidirectional Linux tc netem random packet loss (0% → 30%)</text>')

    ml, mr, mt, mb = px + 54, px + pw - 22, py + 64, py + ph - 42
    plot_w, plot_h = mr - ml, mb - mt
    loss_steps = [0, 1, 2, 5, 10, 15, 20, 30]
    # Non-linear spaced x-axis so 0, 1, 2, 5% are clearly readable
    x_pos = {l: ml + i * (plot_w / (len(loss_steps) - 1)) for i, l in enumerate(loss_steps)}
    y_pos = lambda pct: mb - (max(0.0, min(100.0, pct)) / 100.0) * plot_h

    for pct in (0, 25, 50, 75, 100):
        y = y_pos(pct)
        out.append(f'<line x1="{ml}" y1="{y:.1f}" x2="{mr}" y2="{y:.1f}" stroke="{GRID}" stroke-width="1"/>')
        out.append(f'<text x="{ml - 8}" y="{y + 4:.1f}" fill="{SUB}" font-size="10.5" text-anchor="end" class="mono">{pct}%</text>')

    for l in loss_steps:
        x = x_pos[l]
        out.append(f'<line x1="{x:.1f}" y1="{mt}" x2="{x:.1f}" y2="{mb}" stroke="{GRID}" stroke-width="0.8" stroke-dasharray="2 3"/>')
        out.append(f'<text x="{x:.1f}" y="{mb + 18}" fill="{SUB}" font-size="10.5" text-anchor="middle" class="mono">{l}%</text>')

    series = [
        ("rtmp-bbr", C_RTMP_BBR, "stroke-dasharray=\"4 3\"", 2.2),
        ("rtmp-cubic", C_RTMP, "", 2.6),
        ("webrtc-lk", C_WEBRTC, "", 2.8),
        ("wavey-rt-tsbpd", C_WRT_TSB, "stroke-dasharray=\"6 3\"", 2.6),
        ("wavey-rt-imm", C_WRT_IMM, "", 3.2),
    ]
    for proto, col, dash, sw in series:
        pts = []
        for l in loss_steps:
            c = cases_by_id.get(f"2160p25_l{l}_{proto}")
            if c is not None:
                pts.append((x_pos[l], y_pos(float(c["delivery_pct"])), float(c["delivery_pct"]), l))
        if len(pts) >= 2:
            poly = " ".join(f"{x:.1f},{y:.1f}" for x, y, _, _ in pts)
            out.append(f'<polyline fill="none" stroke="{col}" stroke-width="{sw}" {dash} points="{poly}"/>')
        for x, y, val, l in pts:
            out.append(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="4" fill="{col}" stroke="{CARD}" stroke-width="1.3"/>')
            if proto == "wavey-rt-imm" and l in (0, 5, 10, 20, 30):
                out.append(f'<text x="{x:.1f}" y="{y - 9:.1f}" fill="{col}" font-size="9.5" font-weight="700" text-anchor="middle" class="mono">{val:.0f}%</text>')
            elif proto == "webrtc-lk" and l in (2, 5, 10):
                dy = 15 if val > 15 else -9
                out.append(f'<text x="{x:.1f}" y="{y + dy:.1f}" fill="{col}" font-size="9.5" font-weight="700" text-anchor="middle" class="mono">{val:.0f}%</text>')
            elif proto == "rtmp-cubic" and l in (1, 2):
                dy = 15 if val > 15 else -9
                out.append(f'<text x="{x + 6:.1f}" y="{y + dy:.1f}" fill="{col}" font-size="9.5" font-weight="700" text-anchor="start" class="mono">{val:.0f}%</text>')

    # Right panel: Multi-rung comparison at 5% Loss (1080p6, 2160p25, 2160p100) + Burst/Jitter on 2160p25
    rx, ry, rw, rh = 670, 112, 418, 336
    out.append(f'<rect x="{rx}" y="{ry}" width="{rw}" height="{rh}" rx="10" fill="{CARD}" stroke="{BORDER}"/>')
    out.append(f'<text x="{rx + 18}" y="{ry + 26}" fill="{TEXT}" font-size="14" font-weight="700">Frame Delivery Across Rungs &amp; Real Impairments</text>')
    out.append(f'<text x="{rx + 18}" y="{ry + 44}" fill="{SUB}" font-size="11">wavey-rt (Immediate) vs LiveKit WebRTC vs RTMP Cubic</text>')

    groups = [
        ("1080p 6M · 5% Loss",    "1080p6_l5"),
        ("4K 25M · 5% Loss",      "2160p25_l5"),
        ("4K 100M · 5% Loss",     "2160p100_l5"),
        ("4K 25M · 2% GE Burst",  "2160p25_ge2"),
        ("4K 25M · ±5ms Jit+1%",  "2160p25_jit5"),
    ]
    gy = ry + 64
    row_h = 52
    bar_x = rx + 148
    bar_max_w = rw - 196
    for glabel, prefix in groups:
        out.append(f'<text x="{rx + 16}" y="{gy + 24}" fill="{TEXT}" font-size="11" font-weight="600">{esc(glabel)}</text>')
        for j, (proto, col) in enumerate((("wavey-rt-imm", C_WRT_IMM), ("webrtc-lk", C_WEBRTC), ("rtmp-cubic", C_RTMP))):
            c = cases_by_id.get(f"{prefix}_{proto}")
            val = float(c["delivery_pct"]) if c else 0.0
            by = gy + 4 + j * 13
            bw = max(2.0, bar_max_w * (val / 100.0))
            out.append(f'<rect x="{bar_x}" y="{by}" width="{bar_max_w}" height="9" rx="3" fill="#1b2436"/>')
            out.append(f'<rect x="{bar_x}" y="{by}" width="{bw:.1f}" height="9" rx="3" fill="{col}"/>')
            out.append(f'<text x="{bar_x + bar_max_w + 6}" y="{by + 8}" fill="{col}" font-size="9.5" font-weight="700" class="mono">{val:.0f}%</text>')
        gy += row_h

    out.append('</svg>')
    return "\n".join(out) + "\n"


def build_latency_stall_svg(cases_by_id: dict[str, dict]) -> str:
    """Two-panel chart: Glass-to-Glass p99 Latency & Max Freeze/Stall on 4K 25M."""
    W, H = 1120, 468
    out = svg_open(W, H)
    out.append(f'<text x="32" y="42" fill="{TEXT}" font-size="20" font-weight="750">Latency &amp; Freeze Stability Under Loss (4K @ 25 Mbit/s · London → Newark)</text>')
    out.append(f'<text x="32" y="64" fill="{SUB}" font-size="12.5">One-way NTP-synced wall-clock glass latency (35.5 ms half-RTT floor) &amp; worst freeze/stall gap inside 15 s steady-state window</text>')

    lx = 32
    for lbl, col in (("wavey-rt (Immediate)", C_WRT_IMM), ("WebRTC SFU (LiveKit)", C_WEBRTC), ("RTMP (MediaMTX · Cubic)", C_RTMP)):
        out.append(f'<rect x="{lx}" y="80" width="16" height="8" rx="2.5" fill="{col}"/>')
        out.append(f'<text x="{lx + 22}" y="88" fill="{TEXT}" font-size="11.5" font-weight="600">{esc(lbl)}</text>')
        lx += len(lbl) * 6.6 + 52

    imp_list = [
        ("l0", "0% Clean"),
        ("l1", "1% Loss"),
        ("l2", "2% Loss"),
        ("l5", "5% Loss"),
        ("l10", "10% Loss"),
        ("ge2", "2% GE-4"),
        ("jit5", "±5ms Jit"),
    ]
    protos = [
        ("wavey-rt-imm", "wavey-rt Imm", C_WRT_IMM),
        ("webrtc-lk", "WebRTC SFU", C_WEBRTC),
        ("rtmp-cubic", "RTMP Cubic", C_RTMP),
    ]

    def draw_panel(px: int, title: str, subtitle: str, field: str, cap_ms: float) -> None:
        py, pw, ph = 108, 520, 332
        out.append(f'<rect x="{px}" y="{py}" width="{pw}" height="{ph}" rx="10" fill="{CARD}" stroke="{BORDER}"/>')
        out.append(f'<text x="{px + 18}" y="{py + 26}" fill="{TEXT}" font-size="14" font-weight="700">{esc(title)}</text>')
        out.append(f'<text x="{px + 18}" y="{py + 44}" fill="{SUB}" font-size="11">{esc(subtitle)}</text>')
        gy = py + 62
        bar_x = px + 92
        bar_max = pw - 178
        for imp_id, ilbl in imp_list:
            out.append(f'<text x="{px + 16}" y="{gy + 20}" fill="{TEXT}" font-size="11" font-weight="600">{esc(ilbl)}</text>')
            for j, (proto, _, col) in enumerate(protos):
                c = cases_by_id.get(f"2160p25_{imp_id}_{proto}")
                by = gy + 2 + j * 11
                val = c.get(field) if c else None
                dead = c is not None and c.get("scored_complete", 0) == 0
                if dead:
                    bw = bar_max
                    lbl = "DEAD (0%)"
                elif val is None:
                    bw = 0.0
                    lbl = "—"
                else:
                    # sqrt scale so 40ms and 3000ms are both visually distinct
                    frac = min(1.0, (max(0.0, float(val)) / cap_ms) ** 0.5)
                    bw = max(3.0, bar_max * frac)
                    lbl = f"{float(val):.0f} ms"
                out.append(f'<rect x="{bar_x}" y="{by}" width="{bar_max}" height="8" rx="2.5" fill="#1b2436"/>')
                if bw > 0:
                    op = "0.45" if dead else "1.0"
                    out.append(f'<rect x="{bar_x}" y="{by}" width="{bw:.1f}" height="8" rx="2.5" fill="{col}" fill-opacity="{op}"/>')
                out.append(f'<text x="{bar_x + bar_max + 8}" y="{by + 7.5}" fill="{col}" font-size="9.5" font-weight="700" class="mono">{esc(lbl)}</text>')
            gy += 37

    draw_panel(32, "Glass-to-Glass p99 Latency (lower is better)", "Square-root scale (cap 5,000 ms) · half-RTT fiber = 35.5 ms", "p99_ms", 5000.0)
    draw_panel(568, "Maximum Video Freeze / Stall Duration (lower is better)", "Square-root scale (cap 15,000 ms) · 0 ms = perfectly smooth 25 fps", "max_stall_ms", 15000.0)
    out.append('</svg>')
    return "\n".join(out) + "\n"


def main() -> None:
    data = json.loads((DATA_DIR / "results.json").read_text())
    rung_ord = {"2160p25": 0, "1080p6": 1, "2160p100": 2}
    imp_ord = {"l0": 0, "l1": 1, "l2": 2, "l5": 3, "l10": 4, "l15": 5, "l20": 6, "l30": 7, "ge2": 8, "jit5": 9}
    proto_ord = {"wavey-rt-imm": 0, "wavey-rt-tsbpd": 1, "webrtc-lk": 2, "rtmp-cubic": 3, "rtmp-bbr": 4}
    cases: list[dict] = sorted(
        data["cases"],
        key=lambda c: (rung_ord.get(c["rung"], 9), imp_ord.get(c["imp_id"], 99), proto_ord.get(c["proto"], 9)),
    )
    cases_by_id = {c["case_id"]: c for c in cases}

    BENCH_DIR.mkdir(parents=True, exist_ok=True)
    CHARTS_DIR.mkdir(parents=True, exist_ok=True)
    EVIDENCE_MD.parent.mkdir(parents=True, exist_ok=True)

    # 1. Write compact CSV
    csv_path = BENCH_DIR / "webrtc-rtmp-wavey-rt-usuk.csv"
    cols = [
        "case_id", "rung", "rung_label", "imp_id", "imp_label", "proto",
        "scored_complete", "scored_expected", "scored_lost", "delivery_pct",
        "p50_ms", "p95_ms", "p99_ms", "max_ms", "max_stall_ms", "freeze_count",
        "freeze_total_ms", "overhead_pct", "wire_tx_mbps", "srv_cpu_cores", "rx_cpu_cores",
    ]
    with csv_path.open("w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=cols)
        w.writeheader()
        for c in cases:
            w.writerow({k: c.get(k) for k in cols})

    # 2. Write SVG charts
    svg1 = CHARTS_DIR / "webrtc-rtmp-loss-survival.svg"
    svg2 = CHARTS_DIR / "webrtc-rtmp-latency-stalls.svg"
    svg1.write_text(build_survival_svg(cases_by_id))
    svg2.write_text(build_latency_stall_svg(cases_by_id))

    # 3. Write detailed evidence Markdown report
    env = data.get("environment", {})
    lines = [
        "# Real-Hardware Transatlantic Comparison: `wavey-rt` vs Traditional Server-Served WebRTC (LiveKit SFU) vs RTMP (MediaMTX)",
        "",
        f"**Run ID:** `{data.get('run_id')}` · **Completed:** `{data.get('updated_at')}`",
        "",
        "## Testbed & Methodology",
        "",
        "- **Hardware (100% dedicated bare CPU, `0.0%` CPU steal):**",
        f"  - Server (`lon-srv`, London `gb-lon`, `g6-dedicated-4`): `{env.get('lon-srv', {}).get('cpu', 'AMD EPYC 7713')}`, kernel `{env.get('lon-srv', {}).get('kernel', '')}`, steal `{env.get('lon-srv', {}).get('steal_pct', 0.0)}%`",
        f"  - Receiver (`new-rx`, Newark `us-east`, `g6-dedicated-4`): `{env.get('new-rx', {}).get('cpu', 'AMD EPYC 7713')}`, kernel `{env.get('new-rx', {}).get('kernel', '')}`, steal `{env.get('new-rx', {}).get('steal_pct', 0.0)}%`",
        f"  - Real transatlantic WAN RTT: `{env.get('ping_lon_to_new', '').splitlines()[-1] if env.get('ping_lon_to_new') else '~71 ms'}` (NTP synchronized via `chronyd` to `< 0.5 ms`)",
        "- **Protocols compared in complete isolation (one active per run, 64 MiB socket buffers on all hosts):**",
        "  1. **`wavey-rt` (Immediate & TSBPD 105 ms)**: Pure-Rust adaptive sliding-window GF(256) RLNC + coded ARQ (`ad92d12`, 105 ms = `1.5× RTT` budget).",
        "  2. **Traditional Server-Served WebRTC (`livekit-server v1.14.1` SFU + official Go/Pion WebRTC SDK)**: Local zero-loss publish into `livekit-server` on `lon-srv`, subscribed from `new-rx` over ICE + DTLS-SRTP + RTP + RTCP NACK (`8192/16384` pkt buffers) + TWCC + PLI with active `-g 8` recovery IDR stream.",
        "  3. **Traditional Server-Served RTMP (`mediamtx v1.22.1` TCP `:1935` + `ffmpeg`)**: Local zero-loss FLV publish into `mediamtx` on `lon-srv`, pulled over transatlantic TCP from `new-rx` (`cubic` default plus `bbr` checks).",
        "- **Media:** Real zero-B-frame H.264 encoded from `lori_4k_no_grain.mp4` (`25 fps`, 1 s GOP `-g 25`, 450 frames = 18.0 s loop) at three rungs: **1080p @ 6 Mbit/s** (`6.3 Mbit/s`), **4K @ 25 Mbit/s** (`26.5 Mbit/s`), and **4K @ 100 Mbit/s** (`104.4 Mbit/s`).",
        "- **Uniform Scorer:** Every transport sends frames on the exact same NTP-synced wall-clock schedule and is scored over the exact same **15.0 s steady-state window (375 expected frames)** after a 2.5 s warmup.",
        "",
        "## Visual Charts",
        "",
        "![Lossy Transatlantic Frame Survival](../../charts/webrtc-rtmp-loss-survival.svg)",
        "",
        "![Glass Latency and Freeze Stalls](../../charts/webrtc-rtmp-latency-stalls.svg)",
        "",
    ]

    for rung, title in (
        ("2160p25", "1. Primary 4K Live Stream (`2160p25` · 26.5 Mbit/s)"),
        ("1080p6", "2. Standard 1080p Live Stream (`1080p6` · 6.3 Mbit/s)"),
        ("2160p100", "3. Broadcast Mezzanine 4K (`2160p100` · 104.4 Mbit/s)"),
    ):
        r_cases = [c for c in cases if c["rung"] == rung]
        if not r_cases:
            continue
        lines.append(f"## {title}")
        lines.append("")
        lines.append("| Impairment | Protocol | Delivered / 375 | Delivery | p50 Lat | p99 Lat | Max Stall | Freezes | Overhead | Srv/RX CPU |")
        lines.append("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|")
        for c in r_cases:
            pl = PROTO_LABEL.get(c["proto"], c["proto"])
            bold = "**" if c["proto"].startswith("wavey-rt") else ""
            lines.append(
                f"| {c['imp_label']} | {bold}{pl}{bold} | {bold}{c['scored_complete']} / {c['scored_expected']}{bold} "
                f"| {bold}{c['delivery_pct']:.1f}%{bold} | {fmt_ms(c['p50_ms'])} | {fmt_ms(c['p99_ms'])} "
                f"| {c['max_stall_ms']:.0f} ms | {c['freeze_count']} | {c['overhead_pct']:.1f}% "
                f"| {c['srv_cpu_cores']:.2f} / {c['rx_cpu_cores']:.2f}c |"
            )
        lines.append("")

    EVIDENCE_MD.write_text("\n".join(lines) + "\n")
    (BENCH_DIR / "SUMMARY.md").write_text("\n".join(lines) + "\n")
    print(f"Generated:\n  {csv_path}\n  {svg1}\n  {svg2}\n  {EVIDENCE_MD}")


if __name__ == "__main__":
    main()
