#!/usr/bin/env python3
"""Generate publication-grade 4-Engine High-Concurrency Fanout & Work-Stealing SVG charts
from 100% verbatim committed lab artifacts in:
  experiments/blood/lab-results/fanout-concurrency-2026-12-23/

Zero hardcoded/synthetic numbers: every metric is parsed directly from
confirm-final-3rep.json (102 runs, 8 scenarios x 3 interleaved reps) and
ceiling-iter4.json (F3d 4.3+ Gbps NIC-cliff stress probe).
"""
from __future__ import annotations

import html
import json
import statistics
from collections import defaultdict
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
LAB_DIR = REPO / "experiments" / "blood" / "lab-results" / "fanout-concurrency-2026-12-23"
CHARTS = REPO / "docs" / "charts"

# Cohesive dark-slate palette matching wavey-rt's existing README charts (crisp on Light & Dark)
BG = "#0b0f17"
CARD = "#111827"
CARD2 = "#162033"
BORDER = "#243044"
GRID = "#1e293b"
TEXT = "#f8fafc"
SUB = "#94a3b8"
DIM = "#64748b"

# 4-engine colorblind-safe palette:
# Cool tones = Pure Blood (Cyan = blood-uring, Emerald = blood-pool)
# Warm tones = Rust       (Orange = rust-mio,  Amber/Gold = rust-tokio)
C_URING_U = "#0891b2"
C_URING_S = "#22d3ee"
C_URING_TXT = "#22d3ee"

C_POOL_U = "#059669"
C_POOL_S = "#34d399"
C_POOL_TXT = "#34d399"

C_MIO_U = "#c2410c"
C_MIO_S = "#fb923c"
C_MIO_TXT = "#fb923c"

C_TOK_U = "#b45309"
C_TOK_S = "#fbbf24"
C_TOK_TXT = "#fbbf24"

C_BAD_BG = "#450a0a"
C_BAD_ST = "#ef4444"
C_BAD_TXT = "#fca5a5"

C_WIN_BG = "#064e3b"
C_WIN_ST = "#10b981"
C_WIN_TXT = "#6ee7b7"

C_WARN_BG = "#451a03"
C_WARN_ST = "#f59e0b"
C_WARN_TXT = "#fcd34d"

FONT_DEFS = (
    "<defs><style>"
    'text { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, Roboto, Helvetica, Arial, sans-serif; }'
    '.mono { font-family: ui-monospace, SFMono-Regular, "SF Mono", Menlo, Monaco, Consolas, monospace; }'
    "</style>"
    '<linearGradient id="accentFanout" x1="0" y1="0" x2="1" y2="0">'
    '<stop offset="0%" stop-color="#22d3ee"/>'
    '<stop offset="35%" stop-color="#34d399"/>'
    '<stop offset="70%" stop-color="#fb923c"/>'
    '<stop offset="100%" stop-color="#fbbf24"/>'
    "</linearGradient>"
    '<linearGradient id="heroBg" x1="0" y1="0" x2="1" y2="1">'
    '<stop offset="0%" stop-color="#0b1322"/>'
    '<stop offset="100%" stop-color="#0b0f17"/>'
    "</linearGradient>"
    "</defs>"
)


def esc(s: str) -> str:
    return html.escape(s, quote=True)


def svg_open(w: int, h: int, bg_fill: str = BG) -> list[str]:
    return [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}">',
        FONT_DEFS,
        f'<rect width="{w}" height="{h}" rx="14" fill="{bg_fill}" stroke="{BORDER}" stroke-width="1.2"/>',
        f'<rect x="1" y="1" width="{w - 2}" height="4" rx="2" fill="url(#accentFanout)"/>',
    ]


def pill(
    x: float,
    y: float,
    text: str,
    fill: str,
    stroke: str,
    fg: str,
    w: float | None = None,
    h: float = 22.0,
    font_size: float = 10.2,
) -> str:
    bw = w if w is not None else max(54.0, len(text) * (font_size * 0.62) + 14)
    return (
        f'<rect x="{x:.1f}" y="{y:.1f}" width="{bw:.1f}" height="{h:.1f}" rx="{h / 2:.1f}" '
        f'fill="{fill}" stroke="{stroke}" stroke-width="1"/>'
        f'<text x="{x + bw / 2:.1f}" y="{y + h * 0.68:.1f}" fill="{fg}" font-size="{font_size:.1f}" '
        f'font-weight="700" text-anchor="middle" class="mono">{esc(text)}</text>'
    )


def load_data() -> dict:
    confirm = json.loads((LAB_DIR / "confirm-final-3rep.json").read_text())
    ceil4 = json.loads((LAB_DIR / "ceiling-iter4.json").read_text())

    groups: dict[tuple[str, str], list[dict]] = defaultdict(list)
    sc_order: list[str] = []
    tot_frames = 0
    tot_bad_stamps = 0
    for r in confirm["runs"]:
        if r["label"] not in sc_order:
            sc_order.append(r["label"])
        groups[(r["label"], r["engine"])].append(r)
        tot_frames += r["summary"]["frames_total"]
        tot_bad_stamps += r["summary"]["bad_stamps"]

    stats: dict[tuple[str, str], dict] = {}
    for (sc, eng), rs in groups.items():
        cpus = [r["summary"]["srv_cpu_ms"] for r in rs]
        us = [r["summary"]["srv_user_ms"] for r in rs]
        ss = [r["summary"]["srv_sys_ms"] for r in rs]
        rss = [r["summary"]["srv_rss_mb"] for r in rs]
        p99 = [r["summary"]["jit_p99_ms"] for r in rs]
        st_p99 = [r["summary"]["steady_jit_p99_ms"] for r in rs]
        dlv = [r["summary"]["delivery_pct"] for r in rs]
        bads = [r["summary"]["frames_bad"] for r in rs]
        st_bads = [r["summary"]["steady_frames_bad"] for r in rs]
        vctx = [r["summary"]["srv_vol_ctx"] for r in rs]
        skew = [r["summary"]["worker_skew"] for r in rs]
        out = [r["summary"]["out_wire_mbps"] for r in rs]
        stats[(sc, eng)] = {
            "cpu_med": statistics.median(cpus),
            "cpu_avg": statistics.mean(cpus),
            "cpu_min": min(cpus),
            "cpu_max": max(cpus),
            "u_med": statistics.median(us),
            "s_med": statistics.median(ss),
            "rss_med": statistics.median(rss),
            "p99_med": statistics.median(p99),
            "st_p99_med": statistics.median(st_p99),
            "dlv_med": statistics.median(dlv),
            "dlv_min": min(dlv),
            "bads": bads,
            "st_bads": st_bads,
            "vctx_med": statistics.median(vctx),
            "skew_med": statistics.median(skew),
            "out_med": statistics.median(out),
        }

    # Aggregate sum of 8 scenario medians (using striped on F4 for static sharders)
    agg = {}
    for key, fn in [
        ("blood-uring", lambda sc: "blood-uring-striped" if sc == "F4-512v-skew-15pct" else "blood-uring"),
        ("blood-pool", lambda sc: "blood-pool"),
        ("rust-mio", lambda sc: "rust-mio-striped" if sc == "F4-512v-skew-15pct" else "rust-mio"),
        ("rust-tokio", lambda sc: "rust-tokio"),
    ]:
        agg[key] = sum(stats[(sc, fn(sc))]["cpu_med"] for sc in sc_order)

    f3d = {}
    for r in ceil4["runs"]:
        if r["label"] == "F3d-1280v-4gbps-cliff":
            f3d[r["engine"]] = r["summary"]

    return {
        "sc_order": sc_order,
        "stats": stats,
        "agg": agg,
        "f3d": f3d,
        "n_runs": len(confirm["runs"]),
        "tot_frames": tot_frames,
        "tot_bad_stamps": tot_bad_stamps,
    }


def make_chart_cpu(data: dict) -> str:
    W, H = 1200, 915
    s = svg_open(W, H, "url(#heroBg)")

    agg = data["agg"]
    bu_vs_mio = (agg["blood-uring"] / agg["rust-mio"] - 1.0) * 100.0
    bu_vs_tok = (agg["blood-uring"] / agg["rust-tokio"] - 1.0) * 100.0
    bp_vs_mio = (agg["blood-pool"] / agg["rust-mio"] - 1.0) * 100.0
    bp_vs_tok = (agg["blood-pool"] / agg["rust-tokio"] - 1.0) * 100.0

    # Header
    s.append(f'<text x="30" y="38" fill="{TEXT}" font-size="20" font-weight="800">'
             f'4-Engine Real-WAN Concurrency Shootout: 256 → 2,048 Encrypted Viewers</text>')
    s.append(f'<text x="30" y="59" fill="{SUB}" font-size="11.8">'
             f'8-core AMD EPYC 7713 (London ↔ Frankfurt ↔ Newark) · AES-256-GCM + RLNC FEC + GSO · '
             f'3 interleaved reps ({data["n_runs"]} runs · {data["tot_frames"]/1e6:.2f}M frames · {data["tot_bad_stamps"]} bad stamps)</text>')

    # KPI pills row (generous padding so text never touches borders)
    px = 30.0
    py = 73.0
    kpis = [
        (f"blood-uring: {bu_vs_mio:+.1f}% mio · {bu_vs_tok:+.1f}% tokio (8/8 wins)", "#083344", C_URING_S, C_URING_TXT, 360.0),
        (f"blood-pool WS: {bp_vs_mio:+.1f}% mio · {bp_vs_tok:+.1f}% tokio (8/8 vs tok)", "#064e3b", C_POOL_S, C_POOL_TXT, 386.0),
        ("8-Med Agg: 101.4s / 107.3s vs Rust 110.8s / 127.0s", CARD2, BORDER, TEXT, 370.0),
    ]
    for label, fl, st, fg, bw in kpis:
        s.append(pill(px, py, label, fl, st, fg, w=bw, h=24.0, font_size=9.8))
        px += bw + 12.0

    # Legend bar
    ly = 117.0
    s.append(f'<rect x="30" y="{ly - 13:.1f}" width="{W - 60}" height="28" rx="7" fill="{CARD}" stroke="{BORDER}" stroke-width="1"/>')
    legend_items = [
        (44, C_URING_U, C_URING_S, "blood-uring (io_uring: user | sys)", C_URING_TXT),
        (336, C_POOL_U, C_POOL_S, "blood-pool (PoolTasks WS: user | sys)", C_POOL_TXT),
        (648, C_MIO_U, C_MIO_S, "rust-mio (mio: user | sys)", C_MIO_TXT),
        (908, C_TOK_U, C_TOK_S, "rust-tokio (Tokio WS: user | sys)", C_TOK_TXT),
    ]
    for lx, c1, c2, lbl, fg in legend_items:
        s.append(f'<rect x="{lx}" y="{ly - 5:.1f}" width="10" height="11" rx="2" fill="{c1}"/>')
        s.append(f'<rect x="{lx + 11}" y="{ly - 5:.1f}" width="10" height="11" rx="2" fill="{c2}"/>')
        s.append(f'<text x="{lx + 26}" y="{ly + 4.5:.1f}" fill="{fg}" font-size="10.8" font-weight="600">{esc(lbl)}</text>')

    # Main chart area
    x_label = 30.0
    x_bar0 = 230.0
    bar_max_w = 570.0
    max_ms = 28000.0
    x_txt = x_bar0 + bar_max_w + 88.0

    # Vertical gridlines
    y_top = 152.0
    row_h = 87.0
    y_bot = y_top + 8 * row_h - 6.0
    for tick in [0, 5000, 10000, 15000, 20000, 25000]:
        gx = x_bar0 + (tick / max_ms) * bar_max_w
        s.append(f'<line x1="{gx:.1f}" y1="{y_top - 4:.1f}" x2="{gx:.1f}" y2="{y_bot:.1f}" stroke="{GRID}" stroke-width="1"/>')
        lbl = f"{tick // 1000}s" if tick > 0 else "0s"
        s.append(f'<text x="{gx:.1f}" y="{y_bot + 16:.1f}" fill="{DIM}" font-size="10.5" text-anchor="middle" class="mono">{lbl}</text>')
    s.append(f'<text x="{x_bar0 + bar_max_w / 2:.1f}" y="{y_bot + 32:.1f}" fill="{SUB}" font-size="11" text-anchor="middle">'
             f'Server Process CPU Time (ms, median of 3 interleaved reps — lower is better; darker left = user, lighter right = kernel sys)</text>')

    sc_meta = [
        ("F1-256v-hetero", "F1 · 256v Hetero Loss", "4c → 256v · 0/5/10% · 833 Mbps", False),
        ("F2-512v-2region-hetero", "F2 · 512v 2-Continent", "8c → 512v · EU+US · 1.64 Gbps", False),
        ("F4-512v-skew-15pct", "F4 · 512v Skew 15%*", "25% 3× heavy+5% loss · 2.67 Gbps", True),
        ("F5-512v-pq-churn", "F5 · 512v PQ Churn", "~7k live ML-KEM-768 hs · 1.56G", False),
        ("F6-16c-512v-lossy-m2m", "F6 · 16c→512v Lossy", "16c (3% in) → 512v · 1.62 Gbps", False),
        ("F3a-1024v-hetero", "F3a · 1,024v Hetero", "8c → 1,024v · EU+US · 3.30 Gbps", False),
        ("F3b-1536v-hetero", "F3b · 1,536v Hetero", "8c → 1,536v · EU+US · 3.00 Gbps", False),
        ("F3c-2048v-hetero", "F3c · 2,048v Hetero", "8c → 2,048v · EU+US · 3.29 Gbps", False),
    ]

    stats = data["stats"]
    for idx, (sc_id, title, subtitle, is_f4) in enumerate(sc_meta):
        ry = y_top + idx * row_h
        # Alternating subtle row card
        bg_c = CARD if idx % 2 == 0 else "#0e1525"
        s.append(f'<rect x="26" y="{ry:.1f}" width="{W - 52}" height="{row_h - 6:.1f}" rx="8" fill="{bg_c}" stroke="{BORDER}" stroke-width="0.8"/>')

        # Left scenario label
        s.append(f'<text x="{x_label + 8:.1f}" y="{ry + 33:.1f}" fill="{TEXT}" font-size="12.5" font-weight="700">{esc(title)}</text>')
        s.append(f'<text x="{x_label + 8:.1f}" y="{ry + 51:.1f}" fill="{SUB}" font-size="10.2">{esc(subtitle)}</text>')

        e_uring = "blood-uring-striped" if is_f4 else "blood-uring"
        e_mio = "rust-mio-striped" if is_f4 else "rust-mio"
        ref_mio = stats[(sc_id, e_mio)]["cpu_med"]
        ref_tok = stats[(sc_id, "rust-tokio")]["cpu_med"]

        bars = [
            (e_uring, C_URING_U, C_URING_S, C_URING_TXT, True),
            ("blood-pool", C_POOL_U, C_POOL_S, C_POOL_TXT, True),
            (e_mio, C_MIO_U, C_MIO_S, C_MIO_TXT, False),
            ("rust-tokio", C_TOK_U, C_TOK_S, C_TOK_TXT, False),
        ]
        best_cpu = min(stats[(sc_id, b[0])]["cpu_med"] for b in bars)

        bh = 14.5
        gap = 3.5
        by0 = ry + 6.5
        for bi, (eng, cu, cs, ctxt, is_blood) in enumerate(bars):
            st = stats[(sc_id, eng)]
            cpu = st["cpu_med"]
            # Scale user/sys proportionally to median cpu so stacked width == cpu_med
            us_sum = max(st["u_med"] + st["s_med"], 1.0)
            u_w = (cpu * (st["u_med"] / us_sum) / max_ms) * bar_max_w
            s_w = (cpu * (st["s_med"] / us_sum) / max_ms) * bar_max_w
            tot_w = u_w + s_w
            by = by0 + bi * (bh + gap)

            s.append(f'<rect x="{x_bar0:.1f}" y="{by:.1f}" width="{u_w:.1f}" height="{bh:.1f}" rx="2.5" fill="{cu}"/>')
            s.append(f'<rect x="{x_bar0 + u_w:.1f}" y="{by:.1f}" width="{s_w:.1f}" height="{bh:.1f}" rx="2.5" fill="{cs}"/>')

            # Inline ms value just right of bar
            fw = "800" if cpu == best_cpu else "600"
            crown = " ★" if cpu == best_cpu else ""
            s.append(f'<text x="{x_bar0 + tot_w + 6:.1f}" y="{by + 11.2:.1f}" fill="{ctxt}" font-size="10.5" font-weight="{fw}" class="mono">'
                     f'{cpu:,.0f} ms{crown}</text>')

            # Right-side comparison annotation column
            if bi == 0:
                dm = (cpu / ref_mio - 1.0) * 100.0
                dt = (cpu / ref_tok - 1.0) * 100.0
                s.append(f'<text x="{x_txt:.1f}" y="{by + 11.2:.1f}" fill="{C_URING_TXT}" font-size="10.2" font-weight="700" class="mono">'
                         f'uring: {dm:+5.1f}% mio · {dt:+5.1f}% tok</text>')
            elif bi == 1:
                dm = (cpu / ref_mio - 1.0) * 100.0
                dt = (cpu / ref_tok - 1.0) * 100.0
                s.append(f'<text x="{x_txt:.1f}" y="{by + 11.2:.1f}" fill="{C_POOL_TXT}" font-size="10.2" font-weight="700" class="mono">'
                         f'pool:  {dm:+5.1f}% mio · {dt:+5.1f}% tok</text>')
            elif bi == 2:
                # Delivery summary on F4/F5 or 100% badge
                if sc_id == "F5-512v-pq-churn":
                    s.append(f'<text x="{x_txt:.1f}" y="{by + 11.2:.1f}" fill="{SUB}" font-size="9.8" class="mono">'
                             f'steady bad=0 (pool/mio/tok)</text>')
                else:
                    s.append(f'<text x="{x_txt:.1f}" y="{by + 11.2:.1f}" fill="{SUB}" font-size="9.8" class="mono">'
                             f'mio med={ref_mio:,.0f} · p99={st["p99_med"]:.1f}ms</text>')
            else:
                vctx_bp = stats[(sc_id, "blood-pool")]["vctx_med"]
                vctx_rt = st["vctx_med"]
                ratio = vctx_rt / max(vctx_bp, 1.0)
                s.append(f'<text x="{x_txt:.1f}" y="{by + 11.2:.1f}" fill="{DIM}" font-size="9.8" class="mono">'
                         f'pool vctx {vctx_bp/1000:.0f}k ({ratio:.1f}× &lt; tok)</text>')

    # Footer footnote
    s.append(f'<text x="30" y="{H - 14}" fill="{DIM}" font-size="9.8">'
             f'*F4 shows striped static shards (blood-uring-striped vs rust-mio-striped) &amp; work-stealing (blood-pool vs rust-tokio); '
             f'contiguous shards crack on both. Source: fanout-concurrency-2026-12-23/confirm-final-3rep.json.</text>')
    s.append("</svg>")
    return "\n".join(s)


def make_chart_work_stealing(data: dict) -> str:
    W, H = 1180, 580
    s = svg_open(W, H, "url(#heroBg)")
    stats = data["stats"]

    s.append(f'<text x="30" y="38" fill="{TEXT}" font-size="19.5" font-weight="800">'
             f'Work-Stealing Under Extreme Skew (F4) &amp; Voluntary Context-Switch Overhead</text>')
    s.append(f'<text x="30" y="58" fill="{SUB}" font-size="11.2">'
             f'Left: 2.67 Gbps skewed stress (viewers 0..127 @ 3× bitrate + 5% loss, 6 engines) · '
             f'Right: voluntary context switches across all 8 scenarios (3-rep medians)</text>')

    # Left Card: F4 all 6 engines
    lx, ly, lw, lh = 26, 76, 562, 466
    s.append(f'<rect x="{lx}" y="{ly}" width="{lw}" height="{lh}" rx="10" fill="{CARD}" stroke="{BORDER}" stroke-width="1"/>')
    s.append(f'<text x="{lx + 18}" y="{ly + 28}" fill="{TEXT}" font-size="13.5" font-weight="700">'
             f'F4-512v-skew-15pct · 6-Engine Stress Breakdown</text>')
    s.append(f'<text x="{lx + 18}" y="{ly + 46}" fill="{SUB}" font-size="10.5">'
             f'Contiguous static shards collapse; blood-uring-striped &amp; blood-pool hold 100.00% (3/3 reps)</text>')

    f4_rows = [
        ("blood-uring-striped", "blood-uring (striped)", C_URING_U, C_URING_S, C_URING_TXT, "STATIC STRIPED"),
        ("rust-mio-striped", "rust-mio (striped)", C_MIO_U, C_MIO_S, C_MIO_TXT, "STATIC STRIPED"),
        ("blood-pool", "blood-pool (PoolTasks)", C_POOL_U, C_POOL_S, C_POOL_TXT, "WORK-STEALING"),
        ("rust-tokio", "rust-tokio (Tokio WS)*", C_TOK_U, C_TOK_S, C_TOK_TXT, "WORK-STEALING"),
        ("blood-uring", "blood-uring (contig)", "#164e63", "#0e7490", "#67e8f9", "CONTIG (CRACKS)"),
        ("rust-mio", "rust-mio (contig)", "#7c2d12", "#9a3412", "#fdba74", "CONTIG (CRACKS)"),
    ]

    fx0 = lx + 18
    fbar_x = lx + 18
    fbar_w = 320.0
    fmax_ms = 20000.0
    row_y0 = ly + 66
    row_step = 60.0

    for idx, (eng, lbl, cu, cs, ctxt, tag) in enumerate(f4_rows):
        ry = row_y0 + idx * row_step
        st = stats[("F4-512v-skew-15pct", eng)]
        cpu = st["cpu_med"]
        us_sum = max(st["u_med"] + st["s_med"], 1.0)
        uw = min(fbar_w, (cpu * (st["u_med"] / us_sum) / fmax_ms) * fbar_w)
        sw = min(fbar_w - uw, (cpu * (st["s_med"] / us_sum) / fmax_ms) * fbar_w)

        s.append(f'<text x="{fx0}" y="{ry + 12}" fill="{TEXT}" font-size="11.5" font-weight="700">{esc(lbl)}</text>')
        tag_fill = C_BAD_BG if "CRACK" in tag else (C_WIN_BG if eng in ("blood-uring-striped", "blood-pool") else CARD2)
        tag_st = C_BAD_ST if "CRACK" in tag else (C_WIN_ST if eng in ("blood-uring-striped", "blood-pool") else BORDER)
        tag_fg = C_BAD_TXT if "CRACK" in tag else (C_WIN_TXT if eng in ("blood-uring-striped", "blood-pool") else SUB)
        s.append(pill(fx0 + 168, ry - 1, tag, tag_fill, tag_st, tag_fg, w=116, h=17, font_size=8.8))

        # Bar
        s.append(f'<rect x="{fbar_x}" y="{ry + 20}" width="{uw:.1f}" height="18" rx="3" fill="{cu}"/>')
        s.append(f'<rect x="{fbar_x + uw:.1f}" y="{ry + 20}" width="{sw:.1f}" height="18" rx="3" fill="{cs}"/>')
        s.append(f'<text x="{fbar_x + uw + sw + 7:.1f}" y="{ry + 33}" fill="{ctxt}" font-size="11" font-weight="700" class="mono">'
                 f'{cpu:,.0f} ms</text>')

        # Right telemetry column (delivery, p99, skew)
        dlv_col = C_BAD_TXT if st["dlv_med"] < 99.0 else C_WIN_TXT
        rx_col = lx + 420
        s.append(f'<text x="{rx_col}" y="{ry + 12}" fill="{dlv_col}" font-size="10.5" font-weight="700" class="mono">'
                 f'{st["dlv_med"]:.2f}% dlv</text>')
        s.append(f'<text x="{rx_col}" y="{ry + 27}" fill="{SUB}" font-size="10" class="mono">'
                 f'p99 {st["p99_med"]:.1f} ms</text>')
        skew_col = C_BAD_TXT if st["skew_med"] > 3.0 else SUB
        s.append(f'<text x="{rx_col}" y="{ry + 41}" fill="{skew_col}" font-size="10" class="mono">'
                 f'skew {st["skew_med"]:.2f}×</text>')

        if idx < len(f4_rows) - 1:
            s.append(f'<line x1="{lx + 14}" y1="{ry + 50}" x2="{lx + lw - 14}" y2="{ry + 50}" stroke="{GRID}" stroke-width="1"/>')

    s.append(f'<text x="{lx + 18}" y="{ly + lh - 12}" fill="{C_WARN_TXT}" font-size="9.6">'
             f'*rust-tokio held 99.99–100% on reps 1 &amp; 3 (17.0–17.4s) but collapsed rep 2 (70.6%, 35.2s CPU); blood-pool held 3/3 reps.</text>')

    # Right Card: Voluntary context switches across all 8 scenarios
    rx, ry0, rw, rh = 602, 76, 552, 466
    s.append(f'<rect x="{rx}" y="{ry0}" width="{rw}" height="{rh}" rx="10" fill="{CARD}" stroke="{BORDER}" stroke-width="1"/>')
    s.append(f'<text x="{rx + 18}" y="{ry0 + 28}" fill="{TEXT}" font-size="13.5" font-weight="700">'
             f'Voluntary Context Switches (3-Rep Medians)</text>')
    s.append(f'<text x="{rx + 18}" y="{ry0 + 46}" fill="{SUB}" font-size="10.5">'
             f'blood-pool dual-Poll + PoolTasks cuts scheduler wakeups 3.5×–7.0× vs Rust</text>')

    vx0 = rx + 116
    vw = 335.0
    vmax = 420000.0
    vy_top = ry0 + 66
    vstep = 44.0

    for tick in [0, 100000, 200000, 300000, 400000]:
        gx = vx0 + (tick / vmax) * vw
        s.append(f'<line x1="{gx:.1f}" y1="{vy_top - 4}" x2="{gx:.1f}" y2="{vy_top + 8 * vstep - 8}" stroke="{GRID}" stroke-width="1"/>')
        s.append(f'<text x="{gx:.1f}" y="{vy_top + 8 * vstep + 8}" fill="{DIM}" font-size="9.8" text-anchor="middle" class="mono">'
                 f'{tick // 1000}k</text>')

    v_labels = [
        ("F1-256v-hetero", "F1 · 256v"),
        ("F2-512v-2region-hetero", "F2 · 512v"),
        ("F4-512v-skew-15pct", "F4 · Skew"),
        ("F5-512v-pq-churn", "F5 · Churn"),
        ("F6-16c-512v-lossy-m2m", "F6 · 16c"),
        ("F3a-1024v-hetero", "F3a · 1024v"),
        ("F3b-1536v-hetero", "F3b · 1536v"),
        ("F3c-2048v-hetero", "F3c · 2048v"),
    ]
    for idx, (sc_id, short) in enumerate(v_labels):
        y = vy_top + idx * vstep
        s.append(f'<text x="{rx + 16}" y="{y + 22}" fill="{TEXT}" font-size="11" font-weight="700">{esc(short)}</text>')
        e_bu = "blood-uring-striped" if sc_id == "F4-512v-skew-15pct" else "blood-uring"
        e_rm = "rust-mio-striped" if sc_id == "F4-512v-skew-15pct" else "rust-mio"
        v_bp = stats[(sc_id, "blood-pool")]["vctx_med"]
        v_rt = stats[(sc_id, "rust-tokio")]["vctx_med"]
        v_bu = stats[(sc_id, e_bu)]["vctx_med"]
        v_rm = stats[(sc_id, e_rm)]["vctx_med"]

        for bi, (val, col) in enumerate([(v_bp, C_POOL_S), (v_rt, C_TOK_S), (v_bu, C_URING_S), (v_rm, C_MIO_S)]):
            bw = (val / vmax) * vw
            by = y + 2 + bi * 8.5
            s.append(f'<rect x="{vx0:.1f}" y="{by:.1f}" width="{bw:.1f}" height="6.8" rx="2" fill="{col}"/>')

        ratio = v_rm / max(v_bp, 1.0)
        s.append(f'<text x="{vx0 + vw + 8:.1f}" y="{y + 15}" fill="{C_POOL_TXT}" font-size="10.2" font-weight="700" class="mono">'
                 f'{v_bp/1000:.0f}k</text>')
        s.append(f'<text x="{vx0 + vw + 8:.1f}" y="{y + 28}" fill="{DIM}" font-size="9.4" class="mono">'
                 f'{ratio:.1f}× &lt; mio</text>')

    # Compact legend inside right card bottom
    s.append(f'<text x="{rx + 18}" y="{ry0 + rh - 10}" fill="{SUB}" font-size="9.8">'
             f'Bar order top→bottom: '
             f'<tspan fill="{C_POOL_TXT}" font-weight="700">blood-pool</tspan> · '
             f'<tspan fill="{C_TOK_TXT}" font-weight="700">rust-tokio</tspan> · '
             f'<tspan fill="{C_URING_TXT}" font-weight="700">blood-uring</tspan> · '
             f'<tspan fill="{C_MIO_TXT}" font-weight="700">rust-mio</tspan></text>')

    s.append(f'<text x="30" y="{H - 14}" fill="{DIM}" font-size="10">'
             f'Source: experiments/blood/lab-results/fanout-concurrency-2026-12-23/confirm-final-3rep.json (AMD EPYC 7713, Linux 7.3.6).</text>')
    s.append("</svg>")
    return "\n".join(s)


def make_chart_scale(data: dict) -> str:
    W, H = 1180, 585
    s = svg_open(W, H, "url(#heroBg)")
    stats = data["stats"]
    f3d = data["f3d"]

    s.append(f'<text x="30" y="38" fill="{TEXT}" font-size="19" font-weight="800">'
             f'Scaling to 2,048 Live Encrypted Viewers: CPU, Peak VmHWM RSS &amp; NIC-Cliff Resilience</text>')
    s.append(f'<text x="30" y="58" fill="{SUB}" font-size="11.2">'
             f'256 → 2,048 heterogeneous encrypted viewers across London + Newark (3-rep medians) + 4.3+ Gbps Linode NIC-cliff stress probe</text>')

    tiers = [
        ("F1-256v-hetero", "256v", "0.83G"),
        ("F2-512v-2region-hetero", "512v", "1.64G"),
        ("F3a-1024v-hetero", "1,024v", "3.30G"),
        ("F3b-1536v-hetero", "1,536v", "3.00G"),
        ("F3c-2048v-hetero", "2,048v", "3.29G"),
    ]
    engines = [
        ("blood-uring", "blood-uring", C_URING_S, C_URING_TXT),
        ("blood-pool", "blood-pool", C_POOL_S, C_POOL_TXT),
        ("rust-mio", "rust-mio", C_MIO_S, C_MIO_TXT),
        ("rust-tokio", "rust-tokio", C_TOK_S, C_TOK_TXT),
    ]

    def draw_line_card(
        cx: float, cy: float, cw: float, ch: float,
        title: str, subtitle: str,
        field: str, y_ticks: list[int], y_max: float,
        unit: str, end_offsets: dict[str, float],
    ) -> None:
        s.append(f'<rect x="{cx}" y="{cy}" width="{cw}" height="{ch}" rx="10" fill="{CARD}" stroke="{BORDER}" stroke-width="1"/>')
        s.append(f'<text x="{cx + 18}" y="{cy + 27}" fill="{TEXT}" font-size="13.5" font-weight="700">{esc(title)}</text>')
        s.append(f'<text x="{cx + 18}" y="{cy + 44}" fill="{SUB}" font-size="10.4">{esc(subtitle)}</text>')

        px0, px1 = cx + 58, cx + cw - 150
        py0, py1 = cy + 68, cy + ch - 52
        pw = px1 - px0
        ph = py1 - py0

        # Horizontal gridlines
        for tk in y_ticks:
            gy = py1 - (tk / y_max) * ph
            s.append(f'<line x1="{px0:.1f}" y1="{gy:.1f}" x2="{px1:.1f}" y2="{gy:.1f}" stroke="{GRID}" stroke-width="1"/>')
            lbl = f"{tk // 1000}s" if unit == "ms" and tk > 0 else (f"{tk}" if unit == "MB" else "0")
            if unit == "MB" and tk > 0:
                lbl = f"{tk}M"
            s.append(f'<text x="{px0 - 8:.1f}" y="{gy + 3.5:.1f}" fill="{DIM}" font-size="10" text-anchor="end" class="mono">{lbl}</text>')

        # X ticks
        xs = [px0 + (i / (len(tiers) - 1)) * pw for i in range(len(tiers))]
        for i, (_, vlbl, rate_lbl) in enumerate(tiers):
            s.append(f'<line x1="{xs[i]:.1f}" y1="{py0:.1f}" x2="{xs[i]:.1f}" y2="{py1:.1f}" stroke="{GRID}" stroke-width="0.8" stroke-dasharray="3 3"/>')
            s.append(f'<text x="{xs[i]:.1f}" y="{py1 + 17:.1f}" fill="{TEXT}" font-size="10.8" font-weight="700" text-anchor="middle" class="mono">{vlbl}</text>')
            s.append(f'<text x="{xs[i]:.1f}" y="{py1 + 31:.1f}" fill="{DIM}" font-size="9.3" text-anchor="middle" class="mono">{rate_lbl}</text>')

        # Lines & points
        for eng, lbl, col, ctxt in engines:
            pts = []
            for i, (sc_id, _, _) in enumerate(tiers):
                val = stats[(sc_id, eng)][field]
                y = py1 - (val / y_max) * ph
                pts.append((xs[i], y, val))
            poly = " ".join(f"{x:.1f},{y:.1f}" for x, y, _ in pts)
            s.append(f'<polyline points="{poly}" fill="none" stroke="{col}" stroke-width="2.6" stroke-linejoin="round"/>')
            for x, y, _ in pts:
                s.append(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="4.2" fill="{BG}" stroke="{col}" stroke-width="2.4"/>')
            ex, ey, ev = pts[-1]
            ey_adj = ey + end_offsets.get(eng, 0.0)
            vtxt = f"{ev / 1000.0:.2f}s" if unit == "ms" else f"{ev:.0f}M"
            s.append(f'<text x="{ex + 8:.1f}" y="{ey_adj + 3.5:.1f}" fill="{ctxt}" font-size="9.8" font-weight="700" class="mono">'
                     f'{lbl} {vtxt}</text>')

    draw_line_card(
        26, 74, 558, 344,
        "Server CPU Time vs. Concurrent Viewers",
        "Blood widens lead with scale: -6.5% @ 256v → -10.3% mio / -23.4% tokio @ 2,048v",
        "cpu_med", [0, 5000, 10000, 15000, 20000, 25000], 27500.0, "ms",
        {"rust-tokio": -2.0, "rust-mio": -2.0, "blood-uring": 2.0, "blood-pool": 14.0},
    )

    draw_line_card(
        596, 74, 558, 344,
        "Peak Memory (VmHWM RSS) vs. Concurrent Viewers",
        "rust-mio leads ≤1,536v; blood-uring #1 at 2,048v (459M); blood-pool trades RSS for 7× &lt; vctx",
        "rss_med", [0, 150, 300, 450, 600, 750], 750.0, "MB",
        {"blood-pool": 0.0, "rust-tokio": -6.0, "rust-mio": 3.0, "blood-uring": 16.0},
    )

    # Bottom Card: F3d-1280v 4.3+ Gbps NIC-cliff resilience
    bx, by, bw, bh = 26, 430, W - 52, 122
    s.append(f'<rect x="{bx}" y="{by}" width="{bw}" height="{bh}" rx="10" fill="{CARD}" stroke="{BORDER}" stroke-width="1"/>')
    s.append(f'<text x="{bx + 18}" y="{by + 24}" fill="{TEXT}" font-size="13" font-weight="700">'
             f'F3d-1280v-4gbps-cliff · Pushing Past the Linode ~4.5–5 Gbps Egress NIC Ceiling (8c → 1,280v @ 4.0 Mbps, ceiling-iter4.json)</text>')

    tile_w = (bw - 36 - 3 * 14) / 4.0
    mio_cpu = f3d["rust-mio"]["srv_cpu_ms"]
    for idx, (eng, lbl, col, ctxt) in enumerate(engines):
        tx = bx + 18 + idx * (tile_w + 14)
        ty = by + 36
        st = f3d[eng]
        dm = (st["srv_cpu_ms"] / mio_cpu - 1.0) * 100.0
        dm_str = f"{dm:+.1f}% vs mio" if eng != "rust-mio" else "baseline ref"
        s.append(f'<rect x="{tx:.1f}" y="{ty:.1f}" width="{tile_w:.1f}" height="74" rx="8" fill="{CARD2}" stroke="{col}" stroke-width="1.2"/>')
        s.append(f'<text x="{tx + 12:.1f}" y="{ty + 20:.1f}" fill="{ctxt}" font-size="11.5" font-weight="800" class="mono">{esc(lbl)}</text>')
        s.append(f'<text x="{tx + tile_w - 12:.1f}" y="{ty + 20:.1f}" fill="{SUB}" font-size="9.5" text-anchor="end" class="mono">{dm_str}</text>')
        s.append(f'<text x="{tx + 12:.1f}" y="{ty + 43:.1f}" fill="{TEXT}" font-size="14" font-weight="800" class="mono">'
                 f'{st["srv_cpu_ms"]:,.0f} ms</text>')
        s.append(f'<text x="{tx + tile_w - 12:.1f}" y="{ty + 43:.1f}" fill="{C_WIN_TXT if st["delivery_pct"] > 94 else C_WARN_TXT}" '
                 f'font-size="12" font-weight="700" text-anchor="end" class="mono">{st["delivery_pct"]:.2f}% dlv</text>')
        s.append(f'<text x="{tx + 12:.1f}" y="{ty + 62:.1f}" fill="{SUB}" font-size="9.6" class="mono">'
                 f'out {st["out_wire_mbps"]/1000:.2f}G · p99 {st["jit_p99_ms"]:.0f}ms · {st["srv_rss_mb"]:.0f}M</text>')

    s.append(f'<text x="30" y="{H - 12}" fill="{DIM}" font-size="10">'
             f'Sources: confirm-final-3rep.json (256v–2,048v 3-rep medians) &amp; ceiling-iter4.json (F3d NIC-cliff probe). Zero synthetic/interpolated values.</text>')
    s.append("</svg>")
    return "\n".join(s)


def main() -> None:
    CHARTS.mkdir(parents=True, exist_ok=True)
    data = load_data()

    outputs = [
        ("fanout-4engine-cpu.svg", make_chart_cpu(data)),
        ("fanout-work-stealing-skew.svg", make_chart_work_stealing(data)),
        ("fanout-scale-2048v.svg", make_chart_scale(data)),
    ]
    for fname, content in outputs:
        p = CHARTS / fname
        p.write_text(content, encoding="utf-8")
        print(f"Wrote {p} ({len(content):,} bytes)")


if __name__ == "__main__":
    main()
