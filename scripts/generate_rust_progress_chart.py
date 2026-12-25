#!/usr/bin/env python3
"""Draws docs/charts/rust-progress-fanout-cpu.svg, the first chart of the README, from
docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/runs.csv. Every number in it
is computed from that file: medians of the three runs of a case."""
import csv
import statistics
from collections import defaultdict
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
RUNS = REPO / "docs/real-world-tests/evidence/2026-12-25-rust-vs-blood/runs.csv"
OUT = REPO / "docs/charts/rust-progress-fanout-cpu.svg"

CASES = [
    ("F1-256v-hetero", "256 viewers"),
    ("F2-512v-2region-hetero", "512, two regions"),
    ("F4-512v-skew-15pct", "512, uneven, 15% loss"),
    ("F5-512v-pq-churn", "512, constant new keys"),
    ("F6-16c-512v-lossy-m2m", "512, 16 sources, loss"),
    ("F3a-1024v-hetero", "1,024 viewers"),
    ("F3d-1280v-4gbps-cliff", "1,280, at 4 Gbit/s"),
    ("F3b-1536v-hetero", "1,536 viewers"),
    ("F3c-2048v-hetero", "2,048 viewers"),
]
# Orange is Rust and cyan is Blood, as in the other charts; grey is what Rust was.
ENGINES = [
    ("orig", "Rust, 23 December", "#64748b"),
    ("blood-uring", "Blood (io_uring)", "#0891b2"),
    ("final-epoll", "Rust, 25 December", "#ea580c"),
]
W, LEFT, RIGHT, TOP = 1040, 250, 850, 150
BAR, GAP, ROW = 10, 2, 50
AXIS_MAX = 30  # seconds


def main() -> None:
    cpu = defaultdict(list)
    for r in csv.DictReader(RUNS.open()):
        if r["part"] == "fanout" and r["counts"] == "yes":
            cpu[r["case"], r["engine"]].append(float(r["cpu_ms"]) / 1000)
    med = {k: statistics.median(v) for k, v in cpu.items()}
    x = lambda s: LEFT + (RIGHT - LEFT) * s / AXIS_MAX
    bottom = TOP + ROW * len(CASES)
    height = bottom + 62
    o = []
    say = o.append
    label = ("CPU time of the fan-out server in nine cases, from 256 to 2,048 viewers: Rust on "
             "25 December used less than Blood and less than Rust on 23 December in every one")
    say(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {height}" width="{W}" height="{height}" '
        f'role="img" aria-label="{label}">')
    say('<style>text{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Inter,Roboto,Helvetica,Arial,sans-serif}'
        '.n{font-variant-numeric:tabular-nums}</style>')
    say(f'<rect width="{W}" height="{height}" rx="14" fill="#0b1322"/>')
    say('<text x="32" y="44" fill="#f8fafc" font-size="22" font-weight="700">'
        'Rust now serves viewers with less CPU than Blood</text>')
    say('<text x="32" y="70" fill="#94a3b8" font-size="14">CPU time of the server for one run, in seconds. Encrypted, '
        'over real networks between London, Frankfurt and Newark. Shorter is better.</text>')
    lx = 32
    for _, name, colour in ENGINES:
        say(f'<rect x="{lx}" y="92" width="14" height="14" rx="3" fill="{colour}"/>')
        say(f'<text x="{lx + 21}" y="104" fill="#e2e8f0" font-size="14">{name}</text>')
        lx += 50 + 7.1 * len(name)
    say(f'<text x="{W - 32}" y="{TOP - 30}" fill="#e2e8f0" font-size="13" text-anchor="end">Rust, 25 December,</text>')
    say(f'<text x="{W - 32}" y="{TOP - 13}" fill="#e2e8f0" font-size="13" text-anchor="end">against Blood</text>')
    for s in range(0, AXIS_MAX + 1, 5):
        say(f'<line x1="{x(s):.1f}" y1="{TOP}" x2="{x(s):.1f}" y2="{bottom}" stroke="#1e293b"/>')
        say(f'<text class="n" x="{x(s):.1f}" y="{bottom + 20}" fill="#94a3b8" font-size="12" text-anchor="middle">{s}</text>')
    for i, (case, name) in enumerate(CASES):
        y = TOP + ROW * i + (ROW - 3 * BAR - 2 * GAP) / 2
        say(f'<text x="{LEFT - 14}" y="{y + 21.5:.1f}" fill="#e2e8f0" font-size="14" text-anchor="end">{name}</text>')
        for k, (engine, who, colour) in enumerate(ENGINES):
            s, top = med[case, engine], y + k * (BAR + GAP)
            w = x(s) - LEFT
            say(f'<path d="M{LEFT} {top:.1f}h{w - 4:.1f}a4 4 0 0 1 4 4v{BAR - 8}a4 4 0 0 1 -4 4h-{w - 4:.1f}z" '
                f'fill="{colour}"><title>{name}: {who}, {s:.1f} s</title></path>')
        s = med[case, "final-epoll"]
        say(f'<text class="n" x="{x(s) + 7:.1f}" y="{y + 2 * (BAR + GAP) + 9.5:.1f}" fill="#f8fafc" font-size="12">{s:.1f}</text>')
        change = 100 * (s / med[case, "blood-uring"] - 1)
        shown = f"{change:+.0f}%".replace("-", "\u2212")
        say(f'<text class="n" x="{W - 32}" y="{y + 22:.1f}" fill="#f8fafc" font-size="15" font-weight="600" '
            f'text-anchor="end">{shown}</text>')
    say(f'<text x="32" y="{bottom + 46}" fill="#94a3b8" font-size="12">Medians of three runs, 25 December 2026, '
        '3 Linodes with 8 dedicated CPUs each (EPYC 9845). Rust waits with epoll, its default; percentages compare the medians.</text>')
    say("</svg>")
    OUT.write_text("\n".join(o) + "\n")
    for case, _ in CASES:
        print(case, *(f"{med[case, e]:.2f}" for e, _, _ in ENGINES))


if __name__ == "__main__":
    main()
