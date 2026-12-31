"""Shared README charts. Each workload has its own linear scale and Roka baseline."""
from html import escape

CREAM, CORAL, MINT = "#ffe7c9", "#ff9984", "#98e5c8"
MUTED, TRACK = "#acd1c9", "#295854"


def chart(columns, engines, unit, mobile):
    if mobile:
        width, pad = 720, 28
        group = 83 + 58 * len(engines)
        height = group * len(columns) + 18
    else:
        width, pad = 1800, 44
        height = 118 + 118 * len(engines)
    svg = [
        (f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
         f'viewBox="0 0 {width} {height}" font-family="Arial, Helvetica, sans-serif">'),
        ('<defs><linearGradient id="bg" x2="1" y2="0.25">'
         '<stop stop-color="#053238"/><stop offset="1" stop-color="#0b4542"/>'
         '</linearGradient></defs>'),
        '<rect width="100%" height="100%" rx="20" fill="url(#bg)"/>',
    ]

    def text(x, y, value, color=CREAM, size=36, weight=600, anchor="start"):
        svg.append(f'<text x="{x}" y="{y}" font-size="{size}" font-weight="{weight}" '
                   f'text-anchor="{anchor}" fill="{color}">{escape(value)}</text>')

    def bar(x, y, w, h, color):
        svg.append(f'<rect x="{x}" y="{y}" width="{w:.2f}" height="{h}" fill="{color}" rx="3"/>')

    if not mobile:
        text(pad, 65, unit, MUTED, 34)
        bar(pad, 92, width - 2 * pad, 2, "#41716b")
        for i, engine in enumerate(engines):
            text(pad, 167 + i * 118, engine, CORAL if i == 0 else CREAM, 39)

    for index, (name, values) in enumerate(columns):
        if mobile:
            top = index * group
            if index:
                bar(pad, top + 6, width - 2 * pad, 2, "#41716b")
            text(pad, top + 54, name, size=32)
            text(width - pad, top + 54, unit, MUTED, 27, anchor="end")
        else:
            stride = (width - 272) // len(columns)
            x, span = 272 + index * stride, stride - pad
            text(x, 65, name, size=36)

        for i, engine in enumerate(engines):
            value = values[i]
            color = CORAL if i == 0 else MINT
            label = CORAL if i == 0 else CREAM
            ratio = f"{value / values[0]:.1f}".removesuffix(".0") + "×"
            if mobile:
                y = top + 108 + i * 58
                text(pad, y, engine, label, 28)
                x, span, bar_y = 180, 262, y - 17
                text(562, y, f"{value:.1f}", label, 29, anchor="end")
                text(width - pad, y, ratio, color, 26, anchor="end")
            else:
                y = 151 + i * 118
                bar_y = y + 18
                text(x, y, f"{value:.1f}", label, 40)
                text(x + span, y, ratio, color, 34, anchor="end")
            bar(x, bar_y, span, 14, TRACK)
            bar(x, bar_y, span * value / max(values), 14, color)
    return "\n".join(svg + ["</svg>", ""])
