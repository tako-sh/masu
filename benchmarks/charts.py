"""Shared README charts. Each workload has its own linear scale and Roka baseline."""
from html import escape

CREAM = "#ffe7c9"
TRACK = "#295854"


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
        text(pad, 65, unit, CREAM, 34)
        bar(pad, 92, width - 2 * pad, 2, "#41716b")
        for i, engine in enumerate(engines):
            text(pad, 167 + i * 118, engine, CREAM, 39)

    for index, (name, values) in enumerate(columns):
        if mobile:
            top = index * group
            if index:
                bar(pad, top + 6, width - 2 * pad, 2, "#41716b")
            text(pad, top + 54, name, size=32)
            text(width - pad, top + 54, unit, CREAM, 27, anchor="end")
        else:
            stride = (width - 272) // len(columns)
            x, span = 272 + index * stride, stride - pad
            text(x, 65, name, size=36)

        for i, engine in enumerate(engines):
            value = values[i]
            multiple = value / values[0]
            precision = 2 if 0.1 <= multiple < 2 else 1
            ratio = f"{multiple:.{precision}f}".rstrip("0").rstrip(".") + "×"
            if mobile:
                y = top + 108 + i * 58
                text(pad, y, engine, CREAM, 28)
                x, span, bar_y = 180, 262, y - 17
                text(562, y, f"{value:.1f}", CREAM, 29, anchor="end")
                text(width - pad, y, ratio, CREAM, 26, anchor="end")
            else:
                y = 151 + i * 118
                bar_y = y + 18
                text(x, y, f"{value:.1f}", CREAM, 40)
                text(x + span, y, ratio, CREAM, 34, anchor="end")
            bar(x, bar_y, span, 14, TRACK)
            bar(x, bar_y, span * value / max(values), 14, CREAM)
    return "\n".join(svg + ["</svg>", ""])
