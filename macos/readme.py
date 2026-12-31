"""Refresh macOS README charts from a benchmark.py --compare orbstack JSON."""
import json
import sys
from html import escape
from pathlib import Path

WHITE, MUTED, MINT, CORAL = "#fff4ea", "#c9bdd4", "#a4dfce", "#f39885"
ENGINES = ("Roka", "OrbStack")
ASSETS = Path(__file__).resolve().parent.parent / "assets"


def chart(columns, footer, detail, mobile):
    columns_count = len(columns)
    if mobile:
        width, height, pad = 306 + columns_count * 354, 558, 39
        first, step = 210, 153
    else:
        width, height, pad = 264 + columns_count * 632, 514, 56
        first, step = 210, 108
    bottom = height - (117 if mobile else 124)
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

    for y in [123, bottom]:
        bar(pad, y, width - 2 * pad, 3, "#56475e")
    text(pad, 87, "Engine", MUTED)
    for i, engine in enumerate(ENGINES):
        text(pad, first + i * step, engine, MINT if not i else WHITE, 47 if mobile else 44)

    for index, (name, values) in enumerate(columns):
        x = (306 + index * 354) if mobile else (264 + index * 632)
        header_size = 43 if not mobile else max(26, min(43, int(354 / max(1, len(name)) / 0.56)))
        text(x, 87, name, size=header_size)
        if not mobile:
            bar(x - 2, 154, 2, bottom - 34 - 154, "#67576b")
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
                ratio = f"{value / values[0]:.1f}".removesuffix(".0")
                text(x + (300 if mobile else 562), y, ratio + "×", MUTED,
                     40 if mobile else 35, anchor="end")

    text(pad, height - 46, footer, MUTED, 39 if mobile else 32, 400)
    text(width - pad, height - 46, "Lower is better · Ratios vs Roka" if mobile else detail,
         MUTED, 39 if mobile else 32, 400, "end")
    return "\n".join(svg + ["</svg>", ""])


def pair(table, key):
    row = table[key]
    return [row["median"]["roka"], row["median"]["orbstack"]]


def refresh(data):
    if data.get("platform") != "macos-arm64" or data.get("suite") != "all":
        raise ValueError("Expected a complete macOS benchmark comparison")
    times = data["comparison"]["timing_ms"]
    memory = data["comparison"]["container_visible_used_mib"]
    suffix = "_fresh_mtime" if "cached_copy_4096_files_fresh_mtime" in times else ""
    speed = [
        ("First output", pair(times, "first_byte")),
        ("run --rm", pair(times, "run_rm")),
        ("exec", pair(times, "exec")),
        ("Four parallel runs", pair(times, "burst_4")),
    ]
    copy = [
        ("Cached COPY · 4 MiB file", pair(times, "cached_copy_4mib")),
        ("Cached COPY · 4,096 files", pair(times, "cached_copy_4096_files" + suffix)),
        ("Edit one of 4,096 files", pair(times, "edited_copy_4096_files" + suffix)),
    ]
    ram = [
        (f"{count} container" + ("" if count == "1" else "s"), pair(memory, count))
        for count in ("1", "10", "50")
    ]
    for name, columns, footer, detail in [
        ("speed", speed, "Warm median in ms", "20 samples per engine · Apple M1"),
        ("copy", copy, "Warm median in ms", "20 samples per engine · Apple M1"),
        ("memory", ram, "Container visible memory in MiB", "Median of 5 readings · Apple M1"),
    ]:
        for suffix, mobile in (("", False), ("-mobile", True)):
            (ASSETS / f"benchmark-macos-{name}{suffix}.svg").write_text(
                chart(columns, footer, detail, mobile))


if __name__ == "__main__":
    refresh(json.loads(Path(sys.argv[1]).read_text()))
