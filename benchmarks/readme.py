"""Refresh README charts from an all-suite benchmarks.json. No network calls."""
import json
import math
import re
import sys
from html import escape
from pathlib import Path

from compare import ENGINES

WHITE, MUTED, MINT, CORAL = "#fff4ea", "#c9bdd4", "#a4dfce", "#f39885"


def chart(columns, footer, detail, mobile):
    width, height = (1368, 711) if mobile else (2160, 612)
    pad = 39 if mobile else 56
    svg = [
        (f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
         f'viewBox="0 0 {width} {height}" font-family="Arial, Helvetica, sans-serif">'),
        ('<defs><radialGradient id="bg"><stop stop-color="#2b1930"/>'
         '<stop offset="1" stop-color="#170f20"/></radialGradient></defs>'),
        '<rect width="100%" height="100%" fill="url(#bg)"/>',
    ]

    def text(x, y, value, color=WHITE, size=44, weight=600, anchor="start"):
        svg.append(f'<text x="{x}" y="{y}" font-size="{size}" font-weight="{weight}" '
                   f'text-anchor="{anchor}" fill="{color}">{escape(value)}</text>')

    def bar(x, y, w, h, color):
        svg.append(f'<rect x="{x}" y="{y}" width="{w:.2f}" height="{h}" fill="{color}" rx="3"/>')

    bottom = height - (117 if mobile else 124)
    for y in [123, bottom]:
        bar(pad, y, width - 2 * pad, 3, "#56475e")
    text(pad, 87, "Engine", MUTED)
    first, step = (210, 153) if mobile else (210, 108)
    for i, engine in enumerate(ENGINES):
        text(pad, first + i * step, engine, MINT if not i else WHITE, 47 if mobile else 44)

    for index, (name, values) in enumerate(columns):
        x = 306 + index * 354 if mobile else 264 + index * 632
        text(x, 87, name, size=43)
        if not mobile:
            bar(x - 2, 154, 2, 300, "#67576b")
        for i, value in enumerate(values):
            y = first + i * step
            length = value / max(values) * (300 if mobile else 306)
            color = CORAL if i else MINT
            if mobile:
                bar(x, y + 22, 300, 18, "#453749")
                bar(x, y + 22, length, 18, color)
                label_x = x
            else:
                bar(x, y - 38, length, 48, color)
                label_x = round(x + length + 18)
            text(label_x, y, f"{value:.1f}", WHITE if i else MINT, 46 if mobile else 37)
            if i:
                ratio = f"{value/values[0]:.1f}".removesuffix(".0")
                text(x + (300 if mobile else 562), y, ratio + "×", MUTED,
                     40 if mobile else 35, anchor="end")

    text(pad, height - 46, footer, MUTED, 39 if mobile else 32, 400)
    text(width - pad, height - 46, "Lower is better · Ratios vs Roka" if mobile else detail,
         MUTED, 39 if mobile else 32, 400, "end")
    return "\n".join(svg + ["</svg>", ""])


def refresh(report):
    sha, run_id = report["commit"], report["run_id"]
    if (report["platform"] != "linux-amd64" or report["suite"] != "all" or not re.fullmatch("[0-9a-f]{40,64}", sha)
            or not str(run_id).isdigit()):
        raise ValueError("Expected a complete GitHub benchmark report")
    times = report["timing_ms"]
    ram = report["engine_pss_mib"]

    def column(metric, memory=False):
        values = []
        for engine in ENGINES:
            row = ram[metric][engine.lower()] if memory else times[metric][engine]
            value = row["median"]
            if not math.isfinite(value) or value <= 0:
                raise ValueError(f"Invalid {engine} {metric}")
            if memory:
                if len(row["vm_medians"]) != 3:
                    raise ValueError("Incomplete memory report")
            elif row["samples"] != 72:
                raise ValueError("Incomplete timing report")
            values.append(value)
        return values

    speed = [("Startup", column("startup")), ("run --rm", column("run-rm")), ("exec", column("exec"))]
    memory = [(f"{n} container" + ("" if n == "1" else "s"), column(n, True)) for n in ("1", "10", "50")]
    for group, measurements, label, detail in [
        ("speed", speed, "Warm median in ms", "72 samples per engine · 3 Linux VMs"),
        ("memory", memory, "Engine PSS in MiB", "3 Linux VMs per engine"),
    ]:
        for suffix in ("", "-mobile"):
            footer = label if suffix else label + " · Lower is better · Ratios vs Roka"
            Path(f"assets/benchmark-{group}{suffix}.svg").write_text(
                chart(measurements, footer, detail, bool(suffix)))

    print(f"[Run at `{sha[:7]}`](https://github.com/tako-sh/roka/actions/runs/{run_id})")


if __name__ == "__main__":
    refresh(json.loads(Path(sys.argv[1]).read_text()))
